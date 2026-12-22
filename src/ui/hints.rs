//! The two rows of keys at the bottom, and the `?` screen.
//!
//! The first row is about the selected object, the second about the page. Only
//! keys that do something right now are listed, and a toggle is labelled with
//! what pressing it will do.

use super::theme::{FROG, WATER};
use crate::{
    app::{App, Check, Link, Mode, Page},
    k8s::kinds::Kind,
    maps::Measure,
};
use ratatui::{
    style::{Color, Style, Stylize},
    text::{Line, Span},
};

pub struct Hint {
    key: &'static str,
    label: &'static str,
    /// The choice that is active now, among several.
    on: bool,
}

const fn hint(key: &'static str, label: &'static str) -> Hint {
    Hint { key, label, on: false }
}

/// A key drawn like a keycap. It stays apart from its label without colour too.
fn cap(key: &str, on: bool) -> Span<'static> {
    let style =
        if on { Style::new().fg(Color::Black).bg(FROG) } else { Style::new().fg(Color::White).bg(Color::DarkGray) };
    Span::styled(format!(" {key} "), style.bold())
}

/// Keys with labels, for dialogs.
pub fn keys(all: &[(&'static str, &'static str)]) -> Line<'static> {
    let spans = all.iter().flat_map(|(key, label)| [" ".into(), cap(key, false), format!(" {label} ").into()]);
    Line::from_iter(spans)
}

/// Both rows, cut to `width`. What doesn't fit is left out from the end, but
/// the way to the full list always stays.
pub fn rows(app: &App, width: usize) -> [Line<'static>; 2] {
    let (what, first) = first(app);
    let second = second(app);
    let caption = what.len().max("view".len()) + 1;
    [line(&what, caption, first, width), line("view", caption, second, width)]
}

fn line(what: &str, caption: usize, hints: Vec<Hint>, width: usize) -> Line<'static> {
    if hints.is_empty() {
        return Line::default();
    }
    let size = |h: &Hint| h.key.chars().count() + h.label.chars().count() + 5;
    let last = hints.last().filter(|h| h.key == "?").map_or(0, size);
    let mut used = caption + 1 + last;
    let mut line = Line::from(format!(" {what:<caption$}").dim());
    let n = hints.len();
    for (i, h) in hints.into_iter().enumerate() {
        let is_last = last > 0 && i + 1 == n;
        if !is_last {
            if used + size(&h) > width {
                // Later ones matter less, so don't fill the gap with a shorter one.
                used = width;
                continue;
            }
            used += size(&h);
        }
        line.push_span(cap(h.key, h.on));
        line.push_span(format!(" {}  ", h.label));
    }
    line
}

/// What the selected object can do.
fn first(app: &App) -> (String, Vec<Hint>) {
    let none = |hints| (String::new(), hints);
    match &app.mode {
        Mode::Command(_) => {
            return none(vec![hint("enter", "open"), hint("tab", "complete"), hint("esc", "cancel")]);
        }
        Mode::Search(_) => {
            let doc = matches!(app.pages.last(), Some(Page::Doc(_)));
            // Only the server can filter by label, and only for tables it lists.
            let labels = matches!(app.pages.last(), Some(Page::Table(v)) if !v.scope.kind.is_local());
            let all = [
                Some(hint("enter", "keep")),
                Some(hint("esc", "clear")),
                (!doc).then_some(hint("!word", "leave out")),
                labels.then_some(hint("-l app=web", "by label")),
            ];
            return none(all.into_iter().flatten().collect());
        }
        Mode::Normal => {}
        // Dialogs say themselves what can be pressed.
        _ => return none(vec![]),
    }
    let write = !app.read_only;
    let when = |yes: bool, h: Hint| yes.then_some(h);
    match app.pages.last() {
        _ if matches!(app.link, Link::Down(_)) && !app.shows_local() => {
            ("offline".into(), vec![hint("ctrl+r", "try again")])
        }
        Some(Page::Doc(d)) => {
            let secret = !d.describe && d.subject.kind == Kind::Secrets;
            let all = [
                when(write, hint("e", "edit")),
                when(secret, hint("x", if d.reveal { "hide values" } else { "show values" })),
                when(
                    !d.describe,
                    hint("m", if d.managed_fields { "hide managed fields" } else { "show managed fields" }),
                ),
                Some(hint("ctrl+r", "reload")),
                when(!d.search.is_empty(), hint("n", "next match")),
                when(!d.search.is_empty(), hint("shift+n", "previous match")),
            ];
            (name(d.subject.kind), all.into_iter().flatten().collect())
        }
        Some(Page::Logs(l)) => (
            "logs".into(),
            vec![
                hint("s", if l.follow { "pause" } else { "follow" }),
                hint("w", if l.wrap { "don't wrap" } else { "wrap lines" }),
                hint("t", if l.timestamps { "hide times" } else { "show times" }),
                hint("p", if l.target.previous { "current run" } else { "previous run" }),
            ],
        ),
        Some(Page::Review(r)) => {
            let hints = match r.check {
                Check::Passed => {
                    vec![hint("y", "save to the cluster"), hint("e", "edit again"), hint("esc", "discard")]
                }
                Check::Failed(_) => vec![hint("e", "edit again"), hint("esc", "discard")],
                Check::Running => vec![hint("esc", "discard")],
                Check::Saving => vec![],
            };
            ("edit".into(), hints)
        }
        Some(Page::Services(m)) if m.workload().is_some() => {
            let all = [Some(hint("enter", "open")), Some(hint("d", "describe")), Some(hint("y", "YAML"))];
            let more = [when(write, hint("e", "edit")), when(write, hint("shift+f", "forward port"))];
            let related = [Some(hint("shift+j", "related"))];
            ("workload".into(), all.into_iter().chain(more).chain(related).flatten().collect())
        }
        Some(_) => match app.current_row() {
            Some((kind, _)) => (name(kind), object(kind, write, matches!(app.pages.last(), Some(Page::Table(_))))),
            None => none(vec![]),
        },
        None => none(vec![]),
    }
}

/// `table` pages can do more than maps.
fn object(kind: Kind, write: bool, table: bool) -> Vec<Hint> {
    use Kind::*;
    let enter = match kind {
        Pods => "containers",
        Containers => "logs",
        Services | Deployments | ReplicaSets | StatefulSets | DaemonSets | Jobs | Nodes => "pods",
        CronJobs => "jobs",
        Contexts => "connect",
        Namespaces => "its pods",
        Relations => "go to it",
        Forwards => return vec![hint("ctrl+d", "stop")],
        Custom(i) if i.plural == "customresourcedefinitions" => "its objects",
        _ => "describe",
    };
    if kind == Contexts {
        return vec![hint("enter", enter)];
    }
    let when = |yes: bool, h: Hint| yes.then_some(h);
    let workload = matches!(kind, Deployments | StatefulSets | DaemonSets);
    let runs = matches!(kind, Pods | Services | ReplicaSets | Jobs) || workload;
    let inside = matches!(kind, Pods | Containers);
    let all = [
        Some(hint("enter", enter)),
        when(runs, hint("l", "logs")),
        when(enter != "describe", hint("d", "describe")),
        Some(hint("y", "YAML")),
        when(write, hint("e", "edit")),
        when(write && inside, hint("s", "shell")),
        when(write && table && matches!(kind, Deployments | StatefulSets | ReplicaSets), hint("s", "scale")),
        when(write && table && workload, hint("r", "restart")),
        when(write && (runs || inside), hint("shift+f", "forward port")),
        when(kind != Relations, hint("shift+j", "related")),
        when(inside, hint("p", "previous logs")),
        when(write && table && !matches!(kind, Containers | Relations), hint("ctrl+d", "delete")),
    ];
    all.into_iter().flatten().collect()
}

/// A short word for the kind, as the caption of the first row.
fn name(kind: Kind) -> String {
    let word = match kind {
        Kind::Containers => "container".into(),
        Kind::Contexts => "context".into(),
        Kind::Forwards => "forward".into(),
        Kind::Relations => "related".into(),
        kind => kind.info().api_kind.to_lowercase(),
    };
    if word.len() > 11 { "object".into() } else { word }
}

/// Moving around, and what the page shows.
fn second(app: &App) -> Vec<Hint> {
    if !matches!(app.mode, Mode::Normal) || matches!(app.pages.last(), Some(Page::Review(_))) {
        return vec![];
    }
    let mut all = vec![hint(":", "go to…")];
    let filter = match app.pages.last() {
        Some(Page::Table(v)) => &v.filter,
        Some(Page::Logs(l)) => &l.filter,
        Some(Page::Cluster(m)) => &m.filter,
        Some(Page::Services(m)) => &m.filter,
        _ => "",
    };
    all.push(hint("/", if matches!(app.pages.last(), Some(Page::Doc(_))) { "search" } else { "filter" }));
    if !filter.is_empty() {
        all.push(hint("esc", "clear filter"));
    } else if app.pages.len() > 1 {
        all.push(hint("esc", "back"));
    }
    match app.pages.last() {
        Some(Page::Cluster(m)) => {
            let sorts = m.list;
            let on = |by| m.measure == by && (!sorts || m.worst_first);
            for (key, label, by) in
                [("c", "CPU", Measure::Cpu), ("m", "memory", Measure::Memory), ("p", "pods", Measure::Pods)]
            {
                all.push(Hint { key, label, on: on(by) });
            }
            if m.live && m.measure != Measure::Pods {
                all.push(hint("r", if m.requested() { "by used" } else { "by requested" }));
            }
            let label = match (m.worst_first, sorts) {
                (true, _) => "sort by name",
                (false, true) => "fullest first",
                (false, false) => "worst first",
            };
            all.push(hint("w", label));
        }
        Some(Page::Services(m)) => {
            all.push(hint("← →", "ingress, service, workload"));
            if m.ns.is_some() {
                all.push(hint("0", "all namespaces"));
            }
        }
        Some(Page::Table(v)) => {
            let info = v.scope.kind.info();
            if info.namespaced && v.scope.ns.is_some() && v.from.is_none() {
                all.push(hint("0", "all namespaces"));
            }
            all.push(hint("< >", "sort"));
            if info.columns.iter().any(|c| c.starts_with('+')) {
                all.push(hint("ctrl+w", if v.wide { "fewer columns" } else { "more columns" }));
            }
        }
        _ => {}
    }
    all.push(hint("?", "all keys"));
    all
}

type Section = (&'static str, &'static [(&'static str, &'static str)]);

/// Two columns of groups, so that it fits on a small terminal.
const HELP: [&[Section]; 2] = [
    &[
        (
            "Go to",
            &[
                (":pods :svc", "any resource"),
                (":pods shop", "in one namespace"),
                (":ctx :ns", "contexts, namespaces"),
                (":map", "cluster map"),
                (":usage", "node usage"),
                (":svcmap", "service map"),
                (":pf  f", "port-forwards"),
                ("0", "all namespaces"),
                ("enter", "go deeper"),
                ("esc", "clear filter, go back"),
                (":q ctrl+c", "quit"),
            ],
        ),
        (
            "Move",
            &[("↑ ↓  j k", "one line"), ("ctrl+f/b", "one screen"), ("g shift+g", "top, bottom"), ("ctrl+r", "reload")],
        ),
    ],
    &[
        (
            "Selected object",
            &[
                ("l  p", "logs, previous logs"),
                ("d  y", "describe, YAML"),
                ("e", "edit, diff before saving"),
                ("s", "scale, or open a shell"),
                ("r", "restart"),
                ("shift+f", "forward a port"),
                ("shift+j", "everything related"),
                ("ctrl+d", "delete"),
            ],
        ),
        (
            "Find and sort",
            &[
                ("/web !test", "with web, without test"),
                ("/-l app=web", "by label"),
                ("shift+n/a/p", "name, age, namespace"),
                ("shift+s/r/t", "status, ready, restarts"),
                ("shift+c/m/o", "CPU, memory, node"),
                ("<  >", "previous, next column"),
                ("ctrl+w", "more columns"),
            ],
        ),
    ],
];

pub fn help() -> Vec<Line<'static>> {
    const KEY: usize = 13;
    const TEXT: usize = 25;
    let column = |sections: &'static [Section]| -> Vec<[Span<'static>; 2]> {
        let mut rows = vec![];
        for (title, keys) in sections {
            if !rows.is_empty() {
                rows.push(["".into(), " ".repeat(KEY + TEXT).into()]);
            }
            rows.push([format!(" {title:<w$}", w = KEY + TEXT - 1).bold(), "".into()]);
            rows.extend(
                keys.iter().map(|(k, d)| [format!(" {k:<w$}", w = KEY - 1).fg(WATER), format!("{d:<TEXT$}").into()]),
            );
        }
        rows
    };
    let [left, right] = HELP.map(column);
    let n = left.len().max(right.len());
    let mut left = left.into_iter();
    let mut right = right.into_iter();
    let blank = || ["".into(), " ".repeat(KEY + TEXT).into()];
    (0..n)
        .map(|_| {
            Line::from_iter(left.next().unwrap_or_else(blank).into_iter().chain(right.next().unwrap_or_else(blank)))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_fits_a_small_terminal() {
        let lines = help();
        assert!(lines.len() <= 22, "{}", lines.len());
        for l in &lines {
            assert!(l.width() <= 78, "{l}");
        }
        for (key, text) in HELP.iter().flat_map(|c| c.iter()).flat_map(|(_, keys)| keys.iter()) {
            assert!(key.chars().count() <= 11 && text.len() <= 25, "{key} {text}");
        }
    }

    #[test]
    fn the_last_hint_always_stays() {
        let all = || vec![hint("enter", "pods"), hint("d", "describe"), hint("?", "all keys")];
        assert_eq!(line("pod", 4, all(), 80).to_string(), " pod  enter  pods   d  describe   ?  all keys  ");
        assert_eq!(line("pod", 4, all(), 20).to_string(), " pod  ?  all keys  ");
    }
}
