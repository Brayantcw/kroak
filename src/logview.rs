//! The log buffer and its view. Lines from many containers are kept in time
//! order, within a fixed budget, with the filter applied as they arrive.

use crate::{
    k8s::logs::{Line, LogEvent, Target},
    store::Filter,
};
use std::collections::{HashMap, VecDeque};
use tokio::task::JoinHandle;

const MAX_LINES: usize = 200_000;
const MAX_BYTES: usize = 64 << 20;
/// How far back a late line may be placed.
const REORDER: usize = 20_000;

pub struct Source {
    pub pod: String,
    pub container: String,
    retained: usize,
    finished: bool,
}

#[derive(Default)]
pub struct Buffer {
    pub sources: HashMap<u64, Source>,
    lines: VecDeque<Line>,
    /// Sequence number of `lines[0]`.
    first: u64,
    bytes: usize,
    filter: Filter,
    /// Sequence numbers of matching lines, when filtering.
    hits: VecDeque<u64>,
}

impl Buffer {
    fn finish(&mut self, id: u64) {
        if let Some(source) = self.sources.get_mut(&id) {
            source.finished = true;
            if source.retained == 0 {
                self.sources.remove(&id);
            }
        }
    }

    /// Adds lines and returns how many visible ones were dropped to make room.
    fn push(&mut self, mut batch: Vec<Line>) -> usize {
        batch.sort_by_key(|l| l.time);
        let Some(earliest) = batch.first().map(|l| l.time) else { return 0 };
        for line in &batch {
            self.bytes += line.text.len();
            if let Some(source) = self.sources.get_mut(&line.source) {
                source.retained += 1;
            }
        }
        let len = self.lines.len();
        let newer = self.lines.iter().rev().take(REORDER).take_while(|l| l.time > earliest).count();
        let start = len - newer;
        if newer == 0 {
            self.lines.extend(batch);
        } else {
            let mut old = self.lines.split_off(start).into_iter().peekable();
            for line in batch {
                while let Some(l) = old.next_if(|l| l.time <= line.time) {
                    self.lines.push_back(l);
                }
                self.lines.push_back(line);
            }
            self.lines.extend(old);
        }
        self.scan(start);
        self.evict(MAX_LINES, MAX_BYTES)
    }

    fn evict(&mut self, max_lines: usize, max_bytes: usize) -> usize {
        let before = self.len();
        while self.lines.len() > max_lines || self.bytes > max_bytes {
            let Some(l) = self.lines.pop_front() else { break };
            self.bytes -= l.text.len();
            if let Some(source) = self.sources.get_mut(&l.source) {
                source.retained -= 1;
                if source.finished && source.retained == 0 {
                    self.sources.remove(&l.source);
                }
            }
            self.first += 1;
        }
        while self.hits.front().is_some_and(|s| *s < self.first) {
            self.hits.pop_front();
        }
        before - self.len()
    }

    /// Refreshes matches from line index `start` on.
    fn scan(&mut self, start: usize) {
        if self.filter.is_empty() {
            return;
        }
        while self.hits.back().is_some_and(|s| *s >= self.first + start as u64) {
            self.hits.pop_back();
        }
        for (i, l) in self.lines.iter().enumerate().skip(start) {
            if self.filter.matches_text(&l.text) {
                self.hits.push_back(self.first + i as u64);
            }
        }
    }

    fn set_filter(&mut self, text: &str) {
        self.filter = Filter::parse(text);
        self.hits.clear();
        self.scan(0);
    }

    /// Visible lines.
    pub fn len(&self) -> usize {
        if self.filter.is_empty() { self.lines.len() } else { self.hits.len() }
    }

    pub fn total(&self) -> usize {
        self.lines.len()
    }

    pub fn dropped(&self) -> u64 {
        self.first
    }

    pub fn get(&self, i: usize) -> Option<&Line> {
        match self.filter.is_empty() {
            true => self.lines.get(i),
            false => self.lines.get((self.hits.get(i)? - self.first) as usize),
        }
    }
}

pub struct LogView {
    pub id: u64,
    pub title: String,
    pub target: Target,
    pub buffer: Buffer,
    pub note: Option<String>,
    pub filter: String,
    /// Stick to the newest line.
    pub follow: bool,
    pub top: usize,
    pub hoffset: usize,
    pub wrap: bool,
    pub timestamps: bool,
    pub task: JoinHandle<()>,
}

impl Drop for LogView {
    fn drop(&mut self) {
        // Stops the supervisor, and every stream with it.
        self.task.abort();
    }
}

impl LogView {
    pub fn new(id: u64, title: String, target: Target, task: JoinHandle<()>) -> Self {
        LogView {
            id,
            title,
            target,
            task,
            buffer: Buffer::default(),
            note: None,
            filter: String::new(),
            follow: true,
            top: 0,
            hoffset: 0,
            wrap: false,
            timestamps: false,
        }
    }

    pub fn on_event(&mut self, e: LogEvent) {
        match e {
            LogEvent::Source { id, pod, container } => {
                self.buffer.sources.insert(id, Source { pod, container, retained: 0, finished: false });
            }
            LogEvent::Finished(id) => self.buffer.finish(id),
            LogEvent::Lines(lines) => {
                let dropped = self.buffer.push(lines);
                // Keep the same lines on screen while reading history.
                self.top = self.top.saturating_sub(dropped);
            }
            LogEvent::Note(n) => self.note = Some(n),
        }
    }

    pub fn set_filter(&mut self, text: &str) {
        self.filter = text.into();
        self.buffer.set_filter(text);
        self.follow = true;
    }

    /// Scrolls so that line `top` is first. Reaching the end resumes following.
    pub fn scroll_to(&mut self, top: usize, height: usize) {
        let last = self.buffer.len().saturating_sub(height);
        self.top = top.min(last);
        self.follow = top >= last;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(time: i64, text: &str) -> Line {
        Line { source: 0, time, text: text.into() }
    }
    fn shown(b: &Buffer) -> Vec<String> {
        (0..b.len()).map(|i| b.get(i).unwrap().text.to_string()).collect()
    }

    #[test]
    fn late_lines_are_placed_by_time() {
        let mut b = Buffer::default();
        b.push(vec![line(1, "a1"), line(5, "a5")]);
        b.set_filter("a");
        b.push(vec![line(2, "b2"), line(3, "a3"), line(6, "a6")]);
        assert_eq!(shown(&b), ["a1", "a3", "a5", "a6"]);
        b.set_filter("");
        assert_eq!(shown(&b), ["a1", "b2", "a3", "a5", "a6"]);
    }

    #[test]
    fn labels_live_until_both_stream_and_history_are_gone() {
        let mut b = Buffer::default();
        for id in 0..3 {
            b.sources
                .insert(id, Source { pod: id.to_string(), container: "main".into(), retained: 0, finished: false });
        }
        b.push(vec![line(1, "old"), Line { source: 1, ..line(3, "new") }, line(2, "middle")]);
        b.finish(0);
        b.finish(2);
        b.set_filter("new");
        b.evict(2, MAX_BYTES);
        assert_eq!(b.sources.len(), 2);
        assert_eq!(b.sources[&0].pod, "0");
        b.evict(0, MAX_BYTES);
        assert_eq!(b.sources.len(), 1);
        b.finish(1);
        assert!(b.sources.is_empty());
    }

    #[test]
    fn eviction_keeps_filter_consistent() {
        let mut b = Buffer::default();
        b.set_filter("x");
        b.push((0..10).map(|i| line(i, if i % 2 == 0 { "x" } else { "y" })).collect());
        assert_eq!(b.evict(3, MAX_BYTES), 4);
        assert_eq!((b.len(), b.total(), b.dropped(), b.bytes), (1, 3, 7, 3));
        assert_eq!(shown(&b), ["x"]);
    }
}
