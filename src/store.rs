//! Compact in-memory rows. Full objects are never kept: each one is reduced to
//! a `Row` in its watch task and dropped, which keeps big clusters cheap.

use std::{cmp::Ordering, collections::HashMap, fmt::Write, sync::Arc};

#[derive(Clone, Debug, PartialEq)]
pub enum Cell {
    Text(Arc<str>),
    Num(i64),
    /// ready / wanted
    Ratio(u32, u32),
    /// Unix seconds, shown as an age. 0 means unknown.
    Time(i64),
    /// A requested or available amount. 0 means not set.
    Cpu(u32),
    Mem(u32),
    // What is in use, alone or as a share of an amount. Filled in by `Row::set_used`.
    CpuUsed(Option<u32>),
    MemUsed(Option<u32>),
    CpuShare(Option<u32>, u32),
    MemShare(Option<u32>, u32),
}

/// CPU in thousandths of a core, memory in MiB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Used {
    pub cpu: u32,
    pub mem: u32,
}

pub fn percent(used: u32, of: u32) -> Option<u32> {
    (of > 0).then(|| (used as u64 * 100 / of as u64).min(999) as u32)
}

/// How worrying a percentage of a node's capacity is.
pub fn pressure(percent: u32) -> Health {
    match percent {
        90.. => Health::Bad,
        70.. => Health::Warn,
        _ => Health::Good,
    }
}

pub fn write_cpu(out: &mut String, milli: u32) {
    let _ = if milli < 10_000 { write!(out, "{milli}m") } else { write!(out, "{:.1}", milli as f64 / 1000.0) };
}

pub fn write_mem(out: &mut String, mib: u32) {
    let gib = mib as f64 / 1024.0;
    let _ = match mib {
        0..10_240 => write!(out, "{mib}Mi"),
        10_240..10_485_760 => write!(out, "{gib:.1}Gi"),
        _ => write!(out, "{:.1}Ti", gib / 1024.0),
    };
}

impl Cell {
    pub fn write(&self, out: &mut String, now: i64) {
        match self {
            Cell::Text(s) => out.push_str(s),
            Cell::Num(n) => drop(write!(out, "{n}")),
            Cell::Ratio(a, b) => drop(write!(out, "{a}/{b}")),
            Cell::Time(t) => write_age(out, *t, now),
            Cell::Cpu(0) | Cell::Mem(0) | Cell::CpuUsed(None) | Cell::MemUsed(None) => out.push('-'),
            Cell::Cpu(n) | Cell::CpuUsed(Some(n)) => write_cpu(out, *n),
            Cell::Mem(n) | Cell::MemUsed(Some(n)) => write_mem(out, *n),
            Cell::CpuShare(..) | Cell::MemShare(..) => match self.share() {
                Some(p) => drop(write!(out, "{p}%")),
                None => out.push('-'),
            },
        }
    }

    /// The percentage shown by a share.
    pub fn share(&self) -> Option<u32> {
        match self {
            Cell::CpuShare(used, of) | Cell::MemShare(used, of) => percent((*used)?, *of),
            _ => None,
        }
    }

    fn compare(&self, other: &Cell) -> Ordering {
        match (self, other) {
            (Cell::Text(a), Cell::Text(b)) => a.cmp(b),
            (Cell::Num(a), Cell::Num(b)) => a.cmp(b),
            // Least ready first, then by size.
            (Cell::Ratio(a, b), Cell::Ratio(c, d)) => {
                let (l, r) = (*a as u64 * (*d).max(1) as u64, *c as u64 * (*b).max(1) as u64);
                l.cmp(&r).then(b.cmp(d))
            }
            // Sorted as an age: the youngest comes first.
            (Cell::Time(a), Cell::Time(b)) => b.cmp(a),
            (Cell::Cpu(a), Cell::Cpu(b)) | (Cell::Mem(a), Cell::Mem(b)) => a.cmp(b),
            (Cell::CpuUsed(a), Cell::CpuUsed(b)) | (Cell::MemUsed(a), Cell::MemUsed(b)) => a.cmp(b),
            (Cell::CpuShare(..), Cell::CpuShare(..)) | (Cell::MemShare(..), Cell::MemShare(..)) => {
                self.share().cmp(&other.share())
            }
            _ => Ordering::Equal,
        }
    }
}

/// Same rounding as `kubectl get`.
pub fn write_age(out: &mut String, then: i64, now: i64) {
    if then == 0 {
        return out.push('-');
    }
    let s = (now - then).max(0);
    let (m, h, d) = (s / 60, s / 3600, s / 86400);
    let _ = if s < 120 {
        write!(out, "{s}s")
    } else if m < 10 {
        write!(out, "{m}m{}s", s % 60)
    } else if h < 3 {
        write!(out, "{m}m")
    } else if h < 8 {
        write!(out, "{h}h{}m", m % 60)
    } else if h < 48 {
        write!(out, "{h}h")
    } else if d < 8 {
        write!(out, "{d}d{}h", h % 24)
    } else if d < 730 {
        write!(out, "{d}d")
    } else {
        write!(out, "{}y{}d", d / 365, d % 365)
    };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Health {
    Normal,
    Good,
    Warn,
    Bad,
    Done,
}

#[derive(Clone, Debug)]
pub struct Row {
    pub uid: Option<Box<str>>,
    /// Pod phase, independent of the displayed container status.
    pub terminal: bool,
    pub ns: Arc<str>,
    pub name: Arc<str>,
    pub created: i64,
    pub cells: Box<[Cell]>,
    pub health: Health,
    /// What Enter follows: a pod selector, or a UID for owner lookups.
    /// For an ingress, its routes: one `service<tab>host/path` per line.
    pub target: Option<Box<str>>,
    /// A pod's labels as `a=b,c=d`, to match against service selectors.
    pub labels: Option<Arc<str>>,
}

pub type Key = (Arc<str>, Arc<str>);

impl Row {
    pub fn key(&self) -> Key {
        (self.ns.clone(), self.name.clone())
    }

    fn set_used(&mut self, used: Option<&Used>) {
        let (cpu, mem) = (used.map(|u| u.cpu), used.map(|u| u.mem));
        for c in &mut self.cells {
            match c {
                Cell::CpuUsed(v) | Cell::CpuShare(v, _) => *v = cpu,
                Cell::MemUsed(v) | Cell::MemShare(v, _) => *v = mem,
                _ => {}
            }
        }
    }

    pub fn used(&self) -> Option<Used> {
        let cpu = self.cells.iter().find_map(|c| if let Cell::CpuUsed(v) = c { *v } else { None })?;
        let mem = self.cells.iter().find_map(|c| if let Cell::MemUsed(v) = c { *v } else { None })?;
        Some(Used { cpu, mem })
    }
}

#[derive(Debug)]
pub enum Op {
    /// A full listing begins; current rows stay visible until it ends.
    Begin,
    Put(Row),
    Delete(Key),
    /// The listing ended: rows it didn't mention are gone.
    Synced,
}

#[derive(Default)]
pub struct Table {
    rows: HashMap<Key, (Arc<Row>, u32)>,
    /// Kept apart from the rows, because the two arrive in any order.
    used: HashMap<Key, Used>,
    epoch: u32,
    pub synced: bool,
    /// Bumped on each change, so views know when to rebuild.
    pub version: u64,
}

impl Table {
    pub fn apply(&mut self, ops: Vec<Op>) {
        self.version += 1;
        for op in ops {
            match op {
                Op::Begin => self.epoch += 1,
                Op::Put(mut row) => {
                    let key = row.key();
                    if !self.used.is_empty() {
                        row.set_used(self.used.get(&key));
                    }
                    self.rows.insert(key, (Arc::new(row), self.epoch));
                }
                Op::Delete(key) => drop(self.rows.remove(&key)),
                Op::Synced => {
                    let epoch = self.epoch;
                    self.rows.retain(|_, (_, e)| *e == epoch);
                    self.synced = true;
                }
            }
        }
    }

    pub fn set_used(&mut self, used: HashMap<Key, Used>) {
        self.version += 1;
        self.used = used;
        for (key, (row, _)) in &mut self.rows {
            Arc::make_mut(row).set_used(self.used.get(key));
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn rows(&self) -> impl Iterator<Item = &Arc<Row>> {
        self.rows.values().map(|(r, _)| r)
    }

    /// Rows that pass `filter`, in `sort` order.
    pub fn select(&self, filter: &Filter, sort: Sort) -> Vec<Arc<Row>> {
        let mut rows: Vec<_> = self.rows.values().filter(|(r, _)| filter.matches(r)).map(|(r, _)| r.clone()).collect();
        rows.sort_unstable_by(|a, b| {
            let by_name = || a.ns.cmp(&b.ns).then_with(|| a.name.cmp(&b.name));
            let ord = match sort.by {
                SortBy::Namespace => Ordering::Equal,
                SortBy::Name => a.name.cmp(&b.name),
                SortBy::Age => b.created.cmp(&a.created),
                SortBy::Cell(i) => a.cells[i].compare(&b.cells[i]),
            };
            let ord = if sort.by == SortBy::Namespace { by_name() } else { ord };
            (if sort.desc { ord.reverse() } else { ord }).then_with(by_name)
        });
        rows
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortBy {
    Namespace,
    Name,
    Cell(usize),
    Age,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sort {
    pub by: SortBy,
    pub desc: bool,
}

/// Space-separated terms that must all match; `!term` must not.
#[derive(Default)]
pub struct Filter(Vec<(bool, String)>);

impl Filter {
    pub fn parse(text: &str) -> Self {
        Filter(
            text.split_whitespace()
                .map(|t| match t.strip_prefix('!') {
                    Some(t) => (false, t.to_lowercase()),
                    None => (true, t.to_lowercase()),
                })
                .filter(|(_, t)| !t.is_empty())
                .collect(),
        )
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn matches_text(&self, text: &str) -> bool {
        self.0.iter().all(|(want, term)| contains(text, term) == *want)
    }

    pub fn matches(&self, row: &Row) -> bool {
        self.0.iter().all(|(want, term)| {
            let hit = contains(&row.name, term)
                || contains(&row.ns, term)
                || row.cells.iter().any(|c| matches!(c, Cell::Text(s) if contains(s, term)));
            hit == *want
        })
    }
}

/// Case-insensitive (ASCII) search without allocating; `needle` is lowercase.
pub fn contains(hay: &str, needle: &str) -> bool {
    let (h, n) = (hay.as_bytes(), needle.as_bytes());
    n.is_empty() || h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
}

/// Shares repeated strings (node names, namespaces, statuses) between rows.
#[derive(Default)]
pub struct Interner(std::collections::HashSet<Arc<str>>);

impl Interner {
    pub fn get(&mut self, s: &str) -> Arc<str> {
        if let Some(a) = self.0.get(s) {
            return a.clone();
        }
        // Bounded, so unique strings from a long-lived watch can't pile up.
        if self.0.len() > 20_000 {
            self.0.clear();
        }
        let a: Arc<str> = s.into();
        self.0.insert(a.clone());
        a
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub fn row(ns: &str, name: &str, restarts: i64) -> Row {
        Row {
            uid: None,
            terminal: false,
            ns: ns.into(),
            name: name.into(),
            created: 0,
            cells: Box::new([Cell::Num(restarts), Cell::Text("Running".into())]),
            health: Health::Good,
            target: None,
            labels: None,
        }
    }
    fn names(t: &Table, f: &str, by: SortBy, desc: bool) -> Vec<String> {
        t.select(&Filter::parse(f), Sort { by, desc }).iter().map(|r| r.name.to_string()).collect()
    }

    #[test]
    fn relist_drops_only_missing_rows() {
        let mut t = Table::default();
        t.apply(vec![Op::Begin, Op::Put(row("a", "x", 0)), Op::Put(row("a", "y", 0)), Op::Synced]);
        t.apply(vec![Op::Begin, Op::Put(row("a", "y", 1))]);
        assert_eq!(t.len(), 2, "old rows stay during a relist");
        t.apply(vec![Op::Synced]);
        assert_eq!(names(&t, "", SortBy::Name, false), ["y"]);
    }

    #[test]
    fn filter_and_sort() {
        let mut t = Table::default();
        t.apply(vec![Op::Put(row("prod", "api", 9)), Op::Put(row("prod", "web", 10)), Op::Put(row("dev", "api", 0))]);
        assert_eq!(names(&t, "", SortBy::Cell(0), true), ["web", "api", "api"]);
        assert_eq!(names(&t, "PROD !web", SortBy::Name, false), ["api"]);
        assert_eq!(names(&t, "running dev", SortBy::Name, false), ["api"]);
        assert!(names(&t, "nope", SortBy::Name, false).is_empty());
    }

    #[test]
    fn usage_and_rows_arrive_in_any_order() {
        let node = |name: &str| {
            let cells = [Cell::CpuUsed(None), Cell::CpuShare(None, 4000), Cell::MemUsed(None), Cell::MemShare(None, 0)];
            Op::Put(Row { cells: cells.into(), ..row("", name, 0) })
        };
        let mut t = Table::default();
        t.apply(vec![node("a")]);
        let used = Used { cpu: 1000, mem: 20480 };
        t.set_used(["a", "b"].map(|n| (("".into(), n.into()), used)).into());
        t.apply(vec![node("b"), node("c")]);
        let text = |r: &Arc<Row>| {
            let mut s = String::new();
            r.cells.iter().for_each(|c| {
                c.write(&mut s, 0);
                s.push(' ');
            });
            s
        };
        let rows = t.select(&Filter::default(), Sort { by: SortBy::Cell(1), desc: true });
        assert_eq!(
            rows.iter().map(text).collect::<Vec<_>>(),
            ["1000m 25% 20.0Gi - ", "1000m 25% 20.0Gi - ", "- - - - "]
        );
        assert_eq!((rows[0].used(), rows[2].used()), (Some(used), None));
    }

    #[test]
    fn ages_match_kubectl() {
        let age = |s: i64| {
            let mut o = String::new();
            write_age(&mut o, 1, 1 + s);
            o
        };
        for (s, want) in [
            (90, "90s"),
            (185, "3m5s"),
            (3600, "60m"),
            (4 * 3600 + 60, "4h1m"),
            (30 * 3600, "30h"),
            (3 * 86400, "3d0h"),
            (100 * 86400, "100d"),
        ] {
            assert_eq!(age(s), want);
        }
    }
}
