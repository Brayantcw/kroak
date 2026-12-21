//! Log streaming. One supervisor watches the matching pods and follows each
//! container, picking up new pods and restarts as they happen.

use super::{
    client::explain,
    kinds::{Kind, Pod},
};
use futures::{AsyncBufRead, AsyncBufReadExt, StreamExt};
use k8s_openapi::{api::core::v1, jiff::Timestamp};
use kube::{
    Api, Client, ResourceExt,
    api::LogParams,
    runtime::{WatchStreamExt, watcher},
};
use std::{collections::HashSet, pin::pin, time::Duration};
use tokio::{sync::mpsc::Sender, task::JoinSet, time::sleep};

/// Each stream is a connection to the API server and a kubelet, so keep it reasonable.
const MAX_STREAMS: usize = 100;
/// Longer lines are split.
const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
pub struct Line {
    pub source: u32,
    /// Unix nanoseconds.
    pub time: i64,
    pub text: Box<str>,
}

pub enum LogEvent {
    /// A new source; ids count up from zero.
    Source {
        pod: String,
        container: String,
    },
    Lines(Vec<Line>),
    Note(String),
}

/// Which pods (and optionally which container) to read.
#[derive(Clone)]
pub struct Target {
    pub ns: String,
    pub labels: Option<String>,
    pub fields: Option<String>,
    pub container: Option<String>,
    pub previous: bool,
}

#[derive(Clone)]
pub struct Output {
    pub id: u64,
    pub tx: Sender<(u64, LogEvent)>,
}

impl Output {
    /// False once the UI is gone. Waits while the UI is busy, which slows the
    /// stream down instead of filling memory.
    async fn send(&self, e: LogEvent) -> bool {
        self.tx.send((self.id, e)).await.is_ok()
    }
}

pub async fn run(client: Client, target: Target, out: Output) {
    let pods: Api<Pod> = Api::namespaced_with(client.clone(), &target.ns, &Kind::Pods.resource());
    let logs: Api<v1::Pod> = Api::namespaced(client, &target.ns);
    let mut config = watcher::Config::default().page_size(500);
    if let Some(l) = &target.labels {
        config = config.labels(l);
    }
    if let Some(f) = &target.fields {
        config = config.fields(f);
    }
    // One pod gets a long history; many pods share the budget.
    let tail = if target.labels.is_none() { 2000 } else { 200 };
    let mut events = pin!(watcher(pods, config).default_backoff());
    let mut streams = JoinSet::new();
    let mut seen = HashSet::new();
    let (mut sources, mut listed, mut warned) = (0, false, false);
    while let Some(event) = events.next().await {
        let pod = match event {
            Ok(watcher::Event::InitApply(p) | watcher::Event::Apply(p)) => p,
            Ok(watcher::Event::InitDone) => {
                if sources == 0 && !listed {
                    let text = if target.previous { "No previous container run" } else { "Waiting for containers…" };
                    out.send(LogEvent::Note(text.into())).await;
                }
                listed = true;
                continue;
            }
            Ok(_) => continue,
            Err(e) => {
                out.send(LogEvent::Note(explain(&e))).await;
                continue;
            }
        };
        let (name, uid) = (pod.name_any(), pod.uid().unwrap_or_default());
        for (container, run, started) in pod.container_runs() {
            let wanted = target.container.as_deref().is_none_or(|c| c == container);
            let available = if target.previous { run > 0 } else { started };
            if !wanted || !available || seen.contains(&(uid.clone(), container.clone(), run)) {
                continue;
            }
            while streams.try_join_next().is_some() {}
            if streams.len() >= MAX_STREAMS {
                if !warned {
                    out.send(LogEvent::Note(format!("Showing the first {MAX_STREAMS} containers only"))).await;
                    warned = true;
                }
                continue;
            }
            // A restart seen live is read from its first line.
            let restarted = seen.iter().any(|(u, c, _)| *u == uid && *c == container);
            seen.insert((uid.clone(), container.clone(), run));
            if !out.send(LogEvent::Source { pod: name.clone(), container: container.clone() }).await {
                return;
            }
            let params = LogParams {
                container: Some(container),
                follow: !target.previous,
                previous: target.previous,
                timestamps: true,
                tail_lines: (!restarted).then_some(tail),
                ..Default::default()
            };
            streams.spawn(follow(logs.clone(), name.clone(), run, params, sources, out.clone()));
            sources += 1;
        }
    }
}

/// Reads one container run to its end, reconnecting if the stream breaks early.
async fn follow(api: Api<v1::Pod>, pod: String, run: i64, mut params: LogParams, source: u32, out: Output) {
    let mut last = 0;
    let mut failures = 0;
    loop {
        match api.log_stream(&pod, &params).await {
            Ok(stream) => {
                failures = 0;
                if !read(pin!(stream), source, &mut last, &out).await {
                    return;
                }
            }
            Err(e) => {
                failures += 1;
                if failures == 1 || failures == 5 {
                    out.send(LogEvent::Note(format!("{pod}: {}", explain(&e)))).await;
                }
                if failures == 5 {
                    return;
                }
            }
        }
        if params.previous {
            return;
        }
        sleep(Duration::from_secs(1 << failures)).await;
        // Did the container stop, or only the connection?
        match api.get_opt(&pod).await {
            Ok(None) => return,
            Ok(Some(p)) => {
                let status = p.status.unwrap_or_default();
                let all = [status.container_statuses, status.init_container_statuses];
                let running = all.into_iter().flatten().flatten().any(|c| {
                    Some(&c.name) == params.container.as_ref()
                        && c.restart_count as i64 == run
                        && c.state.is_some_and(|s| s.running.is_some())
                });
                if !running && failures == 0 {
                    return;
                }
            }
            Err(_) => {}
        }
        if last > 0 {
            params.tail_lines = None;
            params.since_time = Timestamp::from_nanosecond(last as i128).ok();
        }
    }
}

/// Sends whatever has arrived as one batch. Returns false if the UI is gone.
async fn read(mut stream: impl AsyncBufRead + Unpin, source: u32, last: &mut i64, out: &Output) -> bool {
    // After a reconnect the server repeats lines from the same second.
    let resume = *last;
    let mut pending: Vec<u8> = vec![];
    let mut split = false;
    loop {
        let (n, ended) = match stream.fill_buf().await {
            Ok(chunk) => {
                pending.extend_from_slice(chunk);
                (chunk.len(), chunk.is_empty())
            }
            Err(_) => (0, true),
        };
        stream.consume_unpin(n);
        let mut lines = vec![];
        let mut start = 0;
        let mut add = |bytes: &[u8], split: bool| {
            let text = String::from_utf8_lossy(bytes);
            let (time, text) = match text.split_once(' ') {
                Some((t, rest)) if !split => match t.parse::<Timestamp>() {
                    Ok(t) => (t.as_nanosecond() as i64, rest),
                    Err(_) => (*last, &*text),
                },
                _ => (*last, &*text),
            };
            if time > resume || resume == 0 {
                *last = time;
                lines.push(Line { source, time, text: clean(text).into() });
            }
        };
        while let Some(i) = pending[start..].iter().position(|b| *b == b'\n') {
            add(&pending[start..start + i], split);
            split = false;
            start += i + 1;
        }
        if pending.len() - start > MAX_LINE || (ended && pending.len() > start) {
            add(&pending[start..], split);
            split = true;
            start = pending.len();
        }
        pending.drain(..start);
        if !lines.is_empty() && !out.send(LogEvent::Lines(lines)).await {
            return false;
        }
        if ended {
            return true;
        }
    }
}

/// Removes colour codes and control characters, which would corrupt the screen.
fn clean(text: &str) -> String {
    if !text.contains(|c: char| c.is_control()) {
        return text.into();
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\t' => out.push_str("    "),
            '\x1b' if chars.peek() == Some(&'[') => {
                chars.next();
                // Parameters, then one final byte.
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn lines(text: &str, mut last: i64) -> Vec<Line> {
        let (tx, mut rx) = tokio::sync::mpsc::channel(8);
        let reader = futures::io::Cursor::new(text.as_bytes().to_vec());
        read(reader, 3, &mut last, &Output { id: 1, tx }).await;
        let mut all = vec![];
        while let Some((_, LogEvent::Lines(l))) = rx.recv().await {
            all.extend(l);
        }
        all
    }

    #[tokio::test]
    async fn parses_times_and_strips_colours() {
        let l = lines("1970-01-01T00:00:01.5Z \x1b[31mred\x1b[0m\tx\r\n1970-01-01T00:00:02Z\nlast one", 0).await;
        assert_eq!(l[0], Line { source: 3, time: 1_500_000_000, text: "red    x".into() });
        assert_eq!(&*l.last().unwrap().text, "last one");
    }

    #[tokio::test]
    async fn reconnect_skips_repeated_lines() {
        let l = lines("1970-01-01T00:00:01Z old\n1970-01-01T00:00:02Z new\n", 1_000_000_000).await;
        assert_eq!(l.iter().map(|l| &*l.text).collect::<Vec<_>>(), ["new"]);
    }

    #[tokio::test]
    async fn very_long_lines_are_split() {
        let l = lines(&format!("1970-01-01T00:00:01Z {}\n1970-01-01T00:00:02Z b\n", "a".repeat(200_000)), 0).await;
        assert_eq!(l.iter().map(|l| l.text.len()).sum::<usize>(), 200_001);
    }
}
