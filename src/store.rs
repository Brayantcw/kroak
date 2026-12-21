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
}

impl Cell {
    pub fn write(&self, out: &mut String, now: i64) {
        match self {
            Cell::Text(s) => out.push_str(s),
            Cell::Num(n) => drop(write!(out, "{n}")),
            Cell::Ratio(a, b) => drop(write!(out, "{a}/{b}")),
            Cell::Time(t) => write_age(out, *t, now),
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
    pub ns: Arc<str>,
    pub name: Arc<str>,
    pub created: i64,
    pub cells: Box<[Cell]>,
    pub health: Health,
    /// What Enter follows: a pod selector, or a UID for owner lookups.
    pub target: Option<Box<str>>,
}

pub type Key = (Arc<str>, Arc<str>);

impl Row {
    pub fn key(&self) -> Key {
        (self.ns.clone(), self.name.clone())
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
                Op::Put(row) => drop(self.rows.insert(row.key(), (Arc::new(row), self.epoch))),
                Op::Delete(key) => drop(self.rows.remove(&key)),
                Op::Synced => {
                    let epoch = self.epoch;
                    self.rows.retain(|_, (_, e)| *e == epoch);
                    self.synced = true;
                }
            }
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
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

    fn matches(&self, row: &Row) -> bool {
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
            ns: ns.into(),
            name: name.into(),
            created: 0,
            cells: Box::new([Cell::Num(restarts), Cell::Text("Running".into())]),
            health: Health::Good,
            target: None,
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
