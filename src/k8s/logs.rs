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
use std::{
    collections::HashMap,
    pin::pin,
    sync::{Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::{mpsc::Sender, oneshot},
    task::JoinSet,
    time::sleep,
};

/// Each stream is a connection to the API server and a kubelet, so keep it reasonable.
const MAX_STREAMS: usize = 100;
/// Longer lines are split.
const MAX_LINE: usize = 64 * 1024;

#[derive(Debug, PartialEq)]
pub struct Line {
    pub source: u64,
    /// Unix nanoseconds.
    pub time: i64,
    pub text: Box<str>,
}

pub enum LogEvent {
    /// A new source; ids count up from zero.
    Source {
        id: u64,
        pod: String,
        container: String,
    },
    Finished(u64),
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

#[derive(Default)]
struct PodRuns {
    uid: String,
    listed: bool,
    // Dropping a sender cancels the follower, including during backoff.
    runs: HashMap<String, (i64, Arc<oneshot::Sender<()>>)>,
}

#[derive(Default)]
struct Registry(HashMap<String, PodRuns>);

impl Registry {
    fn apply(&mut self, name: String, uid: String) -> &mut PodRuns {
        let pod = self.0.entry(name).or_default();
        if pod.uid != uid {
            *pod = PodRuns { uid, ..Default::default() };
        }
        pod.listed = true;
        pod
    }

    fn delete(&mut self, name: &str, uid: Option<&str>) {
        if self.0.get(name).is_some_and(|pod| Some(pod.uid.as_str()) == uid) {
            self.0.remove(name);
        }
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
    let mut slots: Vec<Weak<oneshot::Sender<()>>> = Vec::new();
    let mut seen = Registry::default();
    let (mut sources, mut listed, mut warned) = (0, false, false);
    while let Some(event) = events.next().await {
        let pod = match event {
            Ok(watcher::Event::InitApply(p) | watcher::Event::Apply(p)) => p,
            Ok(watcher::Event::Init) => {
                seen.0.values_mut().for_each(|p| p.listed = false);
                continue;
            }
            Ok(watcher::Event::InitDone) => {
                seen.0.retain(|_, p| p.listed);
                if sources == 0 && !listed {
                    let text = if target.previous { "No previous container run" } else { "Waiting for containers…" };
                    out.send(LogEvent::Note(text.into())).await;
                }
                listed = true;
                continue;
            }
            Ok(watcher::Event::Delete(p)) => {
                seen.delete(&p.name_any(), p.uid().as_deref());
                continue;
            }
            Err(e) => {
                out.send(LogEvent::Note(explain(&e))).await;
                continue;
            }
        };
        let Some(uid) = pod.uid() else { continue };
        let name = pod.name_any();
        let state = seen.apply(name.clone(), uid);
        for (container, run, started) in pod.container_runs() {
            let wanted = target.container.as_deref().is_none_or(|c| c == container);
            let available = if target.previous { run > 0 } else { started };
            if !wanted || !available || state.runs.get(&container).is_some_and(|(n, _)| *n == run) {
                continue;
            }
            let restarted = state.runs.remove(&container).is_some();
            while streams.try_join_next().is_some() {}
            if slots.len() >= MAX_STREAMS {
                slots.retain(|slot| slot.upgrade().is_some_and(|tx| !tx.is_closed()));
            }
            if slots.len() >= MAX_STREAMS {
                if !warned {
                    out.send(LogEvent::Note(format!("Showing the first {MAX_STREAMS} containers only"))).await;
                    warned = true;
                }
                continue;
            }
            // A cancelled follower may still be sending its final event.
            if streams.len() >= MAX_STREAMS {
                streams.join_next().await;
            }
            let (cancel, cancelled) = oneshot::channel();
            let cancel = Arc::new(cancel);
            slots.push(Arc::downgrade(&cancel));
            state.runs.insert(container.clone(), (run, cancel));
            if !out.send(LogEvent::Source { id: sources, pod: name.clone(), container: container.clone() }).await {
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
            let follower = follow(logs.clone(), name.clone(), state.uid.clone(), run, params, sources, out.clone());
            let output = out.clone();
            streams.spawn(async move {
                tokio::select! {
                    biased;
                    _ = cancelled => {}
                    _ = follower => {}
                }
                output.send(LogEvent::Finished(sources)).await;
            });
            sources += 1;
        }
    }
}

/// Reads one container run to its end, reconnecting if the stream breaks early.
async fn follow(
    api: Api<v1::Pod>,
    pod: String,
    uid: String,
    run: i64,
    mut params: LogParams,
    source: u64,
    out: Output,
) {
    let mut last = 0;
    let mut failures = 0;
    loop {
        match api.log_stream(&pod, &params).await {
            Ok(stream) => {
                let before = last;
                if !read(pin!(stream), source, &mut last, &out).await {
                    return;
                }
                if params.previous {
                    return;
                }
                if last != before {
                    failures = 0;
                }
            }
            Err(e) => {
                let permanent = matches!(&e, kube::Error::Api(s) if matches!(s.code, 401 | 403 | 404));
                if failures == 0 || permanent {
                    out.send(LogEvent::Note(format!("{pod}: {}", explain(&e)))).await;
                }
                if permanent || params.previous {
                    return;
                }
            }
        }
        loop {
            sleep(Duration::from_secs(1 << failures) + Duration::from_millis(source * 37 % 500)).await;
            failures = (failures + 1).min(5);
            match api.get_opt(&pod).await {
                Ok(Some(p)) if same_run(&p, &uid, params.container.as_deref(), run) => break,
                Ok(_) => return,
                Err(e) if matches!(&e, kube::Error::Api(s) if matches!(s.code, 401 | 403)) => {
                    out.send(LogEvent::Note(format!("{pod}: {}", explain(&e)))).await;
                    return;
                }
                Err(_) => continue,
            }
        }

        if last > 0 {
            params.tail_lines = None;
            params.since_time = Timestamp::from_nanosecond(last as i128).ok();
        }
    }
}

fn same_run(pod: &v1::Pod, uid: &str, container: Option<&str>, run: i64) -> bool {
    if pod.metadata.uid.as_deref() != Some(uid) {
        return false;
    }
    let Some(status) = &pod.status else { return false };
    let all = [&status.container_statuses, &status.init_container_statuses];
    all.into_iter().flatten().flatten().any(|c| {
        Some(c.name.as_str()) == container
            && i64::from(c.restart_count) == run
            && c.state.as_ref().is_some_and(|s| s.running.is_some() || s.waiting.is_some())
    })
}

/// Sends whatever has arrived as one batch. Returns false if the UI is gone.
async fn read(mut stream: impl AsyncBufRead + Unpin, source: u64, last: &mut i64, out: &Output) -> bool {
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

    #[test]
    fn replacement_cancels_only_the_old_follower() {
        let mut registry = Registry::default();
        let (tx, mut rx) = oneshot::channel();
        registry.apply("web".into(), "old".into()).runs.insert("main".into(), (0, Arc::new(tx)));
        registry.apply("web".into(), "old".into());
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
        registry.apply("web".into(), "new".into());
        assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
        registry.delete("web", Some("old"));
        assert_eq!(registry.0["web"].uid, "new");
        registry.delete("web", Some("new"));
        assert!(registry.0.is_empty());
    }

    #[test]
    fn reconnect_requires_the_same_pod_and_container_run() {
        let mut pod = v1::Pod::default();
        pod.metadata.uid = Some("new".into());
        pod.status = Some(v1::PodStatus {
            container_statuses: Some(vec![v1::ContainerStatus {
                name: "main".into(),
                restart_count: 2,
                state: Some(v1::ContainerState { running: Some(Default::default()), ..Default::default() }),
                ..Default::default()
            }]),
            ..Default::default()
        });
        assert!(same_run(&pod, "new", Some("main"), 2));
        assert!(!same_run(&pod, "old", Some("main"), 2));
        assert!(!same_run(&pod, "new", Some("main"), 1));
    }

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
