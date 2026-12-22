//! The two rows of keys at the bottom, and the `?` screen.
//!
//! The first row is about the selected object, the second about the page. Only
//! keys that do something right now are listed, and a toggle is labelled with
//! what pressing it will do.

use super::theme::{FROG, WATER};
use crate::{
    app::{App, Check, Link, Mode, Page},
    k8s::kinds::Kind,
    keys::Keymap,
    maps::Measure,
};
use ratatui::{
    style::{Color, Style, Stylize},
    text::{Line, Span},
};

pub struct Hint {
    /// Names of actions in braces stand for their keys.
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
    let keys = &app.config.keys;
    [line(&what, caption, first, width, keys), line("view", caption, second, width, keys)]
}

fn line(what: &str, caption: usize, hints: Vec<Hint>, width: usize, keys: &Keymap) -> Line<'static> {
    let stays = hints.last().is_some_and(|h| h.key == HELP_KEY);
    let mut hints: Vec<_> = hints.into_iter().filter_map(|h| Some((keys.text(h.key)?, h.label, h.on))).collect();
    if hints.is_empty() {
        return Line::default();
    }
    let size = |h: &(String, &str, bool)| h.0.chars().count() + h.1.chars().count() + 5;
    let last = if stays { hints.pop() } else { None };
    let mut used = caption + 1 + last.as_ref().map_or(0, size);
    // The first ones matter most, so stop at the first that doesn't fit.
    let shown = hints.into_iter().take_while(|h| {
        used += size(h);
        used <= width
    });
    let mut line = Line::from(format!(" {what:<caption$}").dim());
    for (key, label, on) in shown.collect::<Vec<_>>().into_iter().chain(last) {
        line.push_span(cap(&key, on));
        line.push_span(format!(" {label}  "));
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
            ("offline".into(), vec![hint("{reload}", "try again")])
        }
        Some(Page::Doc(d)) => {
            let secret = !d.describe && d.subject.kind == Kind::Secrets;
            let all = [
                when(write, hint("{edit}", "edit")),
                when(secret, hint("{reveal}", if d.reveal { "hide values" } else { "show values" })),
                when(
                    !d.describe,
                    hint(
                        "{managed-fields}",
                        if d.managed_fields { "hide managed fields" } else { "show managed fields" },
                    ),
                ),
                Some(hint("{reload}", "reload")),
                when(!d.search.is_empty(), hint("{next-match}", "next match")),
                when(!d.search.is_empty(), hint("{previous-match}", "previous match")),
            ];
            (name(d.subject.kind), all.into_iter().flatten().collect())
        }
        Some(Page::Logs(l)) => (
            "logs".into(),
            vec![
                hint("{log-follow}", if l.follow { "pause" } else { "follow" }),
                hint("{log-wrap}", if l.wrap { "don't wrap" } else { "wrap lines" }),
                hint("{log-times}", if l.timestamps { "hide times" } else { "show times" }),
                hint("{log-previous}", if l.target.previous { "current run" } else { "previous run" }),
            ],
        ),
        Some(Page::Shell(s)) => {
            let scroll = if s.scrolled() > 0 { "scroll (looking back)" } else { "scroll" };
            ("shell".into(), vec![hint("{leave-shell}", "leave"), hint("shift+pgup", scroll), hint("drag", "copy")])
        }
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
            let all = [Some(hint("enter", "open")), Some(hint("{describe}", "describe")), Some(hint("{yaml}", "YAML"))];
            let more = [when(write, hint("{edit}", "edit")), when(write, hint("{port-forward}", "forward port"))];
            let related = [Some(hint("{related}", "related"))];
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
        Forwards => return vec![hint("{delete}", "stop")],
        Custom(i) if i.plural == "customresourcedefinitions" => "its objects",
        Keys => {
            return vec![
                hint("enter", "change"),
                hint("{edit}", "edit the config file"),
                hint("{delete}", "back to default"),
            ];
        }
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
        when(runs, hint("{logs}", "logs")),
        when(enter != "describe", hint("{describe}", "describe")),
        Some(hint("{yaml}", "YAML")),
        when(write, hint("{edit}", "edit")),
        when(write && (inside || kind == Nodes), hint("{shell}", "shell")),
        when(write && table && matches!(kind, Deployments | StatefulSets | ReplicaSets), hint("{scale}", "scale")),
        when(write && table && workload, hint("{restart}", "restart")),
        when(write && (runs || inside), hint("{port-forward}", "forward port")),
        when(kind != Relations, hint("{related}", "related")),
        when(inside, hint("{previous-logs}", "previous logs")),
        when(write && table && !matches!(kind, Containers | Relations), hint("{delete}", "delete")),
    ];
    all.into_iter().flatten().collect()
}

/// A short word for the kind, as the caption of the first row.
fn name(kind: Kind) -> String {
    let word = match kind {
        Kind::Containers => "container".into(),
        Kind::Contexts => "context".into(),
        Kind::Forwards => "forward".into(),
        Kind::Keys => "key".into(),
        Kind::Relations => "related".into(),
        kind => kind.info().api_kind.to_lowercase(),
    };
    if word.len() > 11 { "object".into() } else { word }
}

/// Moving around, and what the page shows.
fn second(app: &App) -> Vec<Hint> {
    if !matches!(app.mode, Mode::Normal) || matches!(app.pages.last(), Some(Page::Review(_) | Page::Shell(_))) {
        return vec![];
    }
    let mut all = vec![hint("{command}", "go to…")];
    let filter = match app.pages.last() {
        Some(Page::Table(v)) => &v.filter,
        Some(Page::Logs(l)) => &l.filter,
        Some(Page::Cluster(m)) => &m.filter,
        Some(Page::Services(m)) => &m.filter,
        _ => "",
    };
    all.push(hint("{filter}", if matches!(app.pages.last(), Some(Page::Doc(_))) { "search" } else { "filter" }));
    if !filter.is_empty() {
        all.push(hint("esc", "clear filter"));
    } else if app.pages.len() > 1 {
        all.push(hint("esc", "back"));
    }
    match app.pages.last() {
        Some(Page::Cluster(m)) => {
            let sorts = m.list;
            let on = |by| m.measure == by && (!sorts || m.worst_first);
            for (key, label, by) in [
                ("{nodes-by-cpu}", "CPU", Measure::Cpu),
                ("{nodes-by-memory}", "memory", Measure::Memory),
                ("{nodes-by-pods}", "pods", Measure::Pods),
            ] {
                all.push(Hint { key, label, on: on(by) });
            }
            if m.live && m.measure != Measure::Pods {
                all.push(hint("{nodes-requested}", if m.requested() { "by used" } else { "by requested" }));
            }
            let label = match (m.worst_first, sorts) {
                (true, _) => "sort by name",
                (false, true) => "fullest first",
                (false, false) => "worst first",
            };
            all.push(hint("{nodes-fullest}", label));
        }
        Some(Page::Services(m)) => {
            all.push(hint("← →", "ingress, service, workload"));
            if m.ns.is_some() {
                all.push(hint("{all-namespaces}", "all namespaces"));
            }
        }
        Some(Page::Table(v)) => {
            let info = v.scope.kind.info();
            if info.namespaced && v.scope.ns.is_some() && v.from.is_none() {
                all.push(hint("{all-namespaces}", "all namespaces"));
            }
            all.push(hint("{sort-previous} {sort-next}", "sort"));
            if info.columns.iter().any(|c| c.starts_with('+')) {
                all.push(hint("{more-columns}", if v.wide { "fewer columns" } else { "more columns" }));
            }
        }
        _ => {}
    }
    all.push(hint(HELP_KEY, "all keys"));
    all
}

const HELP_KEY: &str = "{help}";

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
                (":map :svcmap", "cluster and service map"),
                (":usage", "node usage"),
                (":pf  {port-forwards}", "port-forwards"),
                (":keys", "change these keys"),
                ("{all-namespaces}", "all namespaces"),
                ("enter", "go deeper"),
                ("esc", "clear filter, go back"),
                (":q ctrl+c", "quit"),
            ],
        ),
        (
            "Move and copy",
            &[
                ("↑ ↓  {down} {up}", "one line"),
                ("{page-down}/{page-up}", "one screen"),
                ("{top} {bottom}", "top, bottom"),
                ("{reload}", "reload"),
                ("drag", "copy what you select"),
                ("double-click", "copy a word"),
            ],
        ),
    ],
    &[
        (
            "Selected object",
            &[
                ("{logs}  {previous-logs}", "logs, previous logs"),
                ("{describe}  {yaml}", "describe, YAML"),
                ("{edit}", "edit, diff before saving"),
                ("{shell}", "shell in a pod or node"),
                ("{scale}  {restart}", "scale, restart a workload"),
                ("{port-forward}", "forward a port"),
                ("{related}", "everything related"),
                ("{delete}", "delete"),
            ],
        ),
        (
            "Find and sort",
            &[
                ("/web !test", "with web, without test"),
                ("/-l app=web", "by label"),
                ("{sort-name} {sort-age}", "sort by name, age"),
                ("{sort-status} {sort-ready}", "status, ready"),
                ("{sort-cpu} {sort-memory}", "CPU, memory"),
                ("{sort-restarts} {sort-node}", "restarts, node"),
                ("{sort-previous}  {sort-next}", "previous, next column"),
                ("{more-columns}", "more columns"),
            ],
        ),
    ],
];

pub fn help(keys: &Keymap) -> Vec<Line<'static>> {
    const KEY: usize = 14;
    const TEXT: usize = 25;
    let column = |sections: &'static [Section]| -> Vec<[Span<'static>; 2]> {
        let mut rows = vec![];
        for (title, entries) in sections {
            if !rows.is_empty() {
                rows.push(["".into(), " ".repeat(KEY + TEXT).into()]);
            }
            rows.push([format!(" {title:<w$}", w = KEY + TEXT - 1).bold(), "".into()]);
            rows.extend(entries.iter().filter_map(|(k, d)| {
                let k = short(&keys.text(k)?);
                // Long keys of your own take the space from the text.
                let text = TEXT.saturating_sub((k.chars().count() + 2).saturating_sub(KEY));
                Some([format!(" {k:<w$} ", w = KEY - 2).fg(WATER), format!("{:<text$}", clip(d, text)).into()])
            }));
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

/// `ctrl+f/ctrl+b` reads better as `ctrl+f/b`, and `shift+n shift+a` as `shift+n/a`.
fn short(keys: &str) -> String {
    for prefix in ["shift+", "ctrl+"] {
        if let Some((a, b)) = keys.split_once([' ', '/'])
            && let (Some(a), Some(b)) = (a.strip_prefix(prefix), b.strip_prefix(prefix))
        {
            return format!("{prefix}{a}/{b}");
        }
    }
    keys.into()
}

fn clip(text: &str, max: usize) -> &str {
    text.char_indices().nth(max).map_or(text, |(i, _)| &text[..i])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn help_fits_a_small_terminal() {
        let lines = help(&Keymap::default());
        assert!(lines.len() <= 22, "{}", lines.len());
        for l in &lines {
            assert_eq!(l.width(), 78, "{l}");
        }
        let text = lines.iter().map(Line::to_string).collect::<Vec<_>>().join("\n");
        assert!(text.contains("ctrl+f/b") && text.contains("shift+n/a"), "{text}");
        // Every name in braces must exist.
        assert!(!text.contains('{'), "{text}");
        assert_eq!(lines.len(), 1 + HELP[0].iter().map(|(_, e)| e.len() + 1).sum::<usize>());
    }

    #[test]
    fn the_last_hint_always_stays() {
        let all = || vec![hint("enter", "pods"), hint("d", "describe"), hint(HELP_KEY, "all keys")];
        assert_eq!(
            line("pod", 4, all(), 80, &Keymap::default()).to_string(),
            " pod  enter  pods   d  describe   ?  all keys  "
        );
        assert_eq!(line("pod", 4, all(), 20, &Keymap::default()).to_string(), " pod  ?  all keys  ");
    }
}
