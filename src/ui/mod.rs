//! Drawing. Only visible rows are formatted, whatever the size of the list.

mod maps;
pub mod theme;

use crate::app::{App, Check, DocView, Link, Mode, Page, Review, TableView};
use crate::k8s::{actions::Action, kinds::Kind, watch::Scope};
use crate::logview::LogView;
use crate::maps::{ClusterMap, Measure};
use crate::store::{Health, SortBy, contains, pressure, write_age};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Paragraph, Widget, Wrap},
};
use std::time::Duration;
use theme::{CORAL, FIREFLY, FROG, Sprite, WATER};

const GAP: usize = 2;
/// Connecting is usually instant; a picture that flashes by is worse than none.
const SPLASH_AFTER: Duration = Duration::from_millis(400);

pub fn draw(f: &mut Frame, app: &mut App, now: i64) {
    let [top, body, bottom] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(3), Constraint::Length(1)]).areas(f.area());
    f.render_widget(status_line(app), top);

    let block = Block::bordered().border_type(BorderType::Rounded).border_style(Style::new().dim());
    let inner = block.inner(body);
    app.height = inner.height as usize;
    let title = title(app);
    f.render_widget(block.title_style(Style::new().not_dim()).title(title), body);

    let local = matches!(app.pages.last(), Some(Page::Table(v)) if v.scope.kind.info().version.is_empty());
    if let Link::Down(e) = &app.link
        && !local
    {
        let title = format!("Can't reach {}", if app.context.is_empty() { "a cluster" } else { &app.context });
        problem(f, inner, &title, e, "ctrl-r to retry, or :ctx to choose another context");
    } else if matches!(app.link, Link::Connecting) && !local {
        if app.link_since.elapsed() > SPLASH_AFTER {
            let text = vec![Line::from(format!("Connecting to {}…", app.context)), Line::default()];
            picture(f, inner, &theme::WAITING, text);
        }
    } else {
        let App { pages, watches, .. } = app;
        match pages.last_mut() {
            Some(Page::Table(v)) => {
                let watch = watches.get(&v.scope);
                app.height = app.height.saturating_sub(1);
                let error = watch.and_then(|w| w.error.as_deref());
                if let (true, Some(e)) = (v.rows.is_empty(), error) {
                    let title = format!("Can't list {}", v.scope.kind.info().title);
                    problem(f, inner, &title, e, "try a namespace, like :pods my-namespace, or ctrl-r to retry");
                } else if v.rows.is_empty() {
                    f.render_widget(empty(watch.is_some_and(|w| w.table.synced), &v.filter), inner);
                } else {
                    table(f.buffer_mut(), inner, v, now);
                }
            }
            Some(Page::Doc(d)) => doc(f, inner, d),
            Some(Page::Logs(l)) => logs(f, inner, l),
            Some(Page::Review(r)) => review(f, inner, r),
            Some(Page::Cluster(m)) => {
                let nodes = watches.get(&ClusterMap::scopes()[0]);
                match nodes.and_then(|w| w.error.as_deref()) {
                    Some(e) if m.nodes == 0 => {
                        problem(f, inner, "Can't list nodes", e, "try :svcmap for one namespace")
                    }
                    _ if m.tiles.is_empty() => {
                        f.render_widget(empty(nodes.is_some_and(|w| w.table.synced), &m.filter), inner)
                    }
                    _ => app.height = maps::cluster(f, inner, m),
                }
            }
            Some(Page::Services(m)) => {
                let services = watches.get(&m.scopes()[0]);
                match services.and_then(|w| w.error.as_deref()) {
                    Some(e) if m.services == 0 => {
                        problem(f, inner, "Can't list services", e, "try a namespace, like :svcmap my-namespace")
                    }
                    _ if m.lines.is_empty() => {
                        f.render_widget(empty(services.is_some_and(|w| w.table.synced), &m.filter), inner)
                    }
                    _ => app.height = maps::services(f, inner, m),
                }
            }
            None => {}
        }
    }
    f.render_widget(prompt(app), bottom);
    match &app.mode {
        Mode::Help => help(f),
        Mode::Confirm { .. } | Mode::Scale(..) => question(f, app),
        _ => {}
    }
    if !*theme::COLOR {
        theme::strip(f.buffer_mut());
    }
}

/// Why there is nothing to see.
fn empty(synced: bool, filter: &str) -> Span<'static> {
    match synced {
        false => "Loading…".dim(),
        true if filter.is_empty() => "Nothing here".dim(),
        true => "No match. Esc clears the filter".dim(),
    }
}

/// What went wrong, why, and what to do next.
fn problem(f: &mut Frame, area: Rect, title: &str, why: &str, next: &str) {
    let text = vec![
        Line::from(format!("✕ {title}")).fg(CORAL).bold(),
        Line::from(format!("  {why}")),
        Line::default(),
        Line::from(vec!["  Next: ".dim(), next.fg(WATER)]),
    ];
    picture(f, area, &theme::CRASHED, text);
}

/// A frog beside some text. The frog steps aside when space is short or colour is off.
fn picture(f: &mut Frame, area: Rect, frog: &Sprite, text: Vec<Line>) {
    let mut text_area = area;
    if *theme::COLOR && area.width >= 70 && area.height > frog.height() {
        let [_, left, _, right] = Layout::horizontal([
            Constraint::Length(2),
            Constraint::Length(Sprite::WIDTH),
            Constraint::Length(3),
            Constraint::Min(0),
        ])
        .areas(area);
        let top = area.y + 1;
        frog.draw(f.buffer_mut(), Rect { y: top, height: frog.height(), ..left });
        text_area = Rect { y: top + 1, height: area.bottom() - top - 1, ..right };
    }
    f.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), text_area);
}

fn status_line(app: &App) -> Line<'_> {
    let (state, color) = match &app.link {
        Link::Connecting => ("! connecting…", FIREFLY),
        Link::Up(..) if app.stalled => ("✕ NOT RESPONDING: data may be old", CORAL),
        Link::Up(_, version) => (version.as_str(), FROG),
        Link::Down(_) => ("✕ offline", CORAL),
    };
    Line::from(vec![
        format!(" {} ", theme::NAME).fg(Color::Black).bg(FROG).bold(),
        "  ctx ".dim(),
        app.context.as_str().bold(),
        "  ns ".dim(),
        app.ns.as_deref().unwrap_or("all").bold(),
        "  ".into(),
        Span::from(state).fg(color),
        if app.read_only { "  read-only".fg(FIREFLY) } else { "".into() },
    ])
}

fn title(app: &App) -> Line<'static> {
    let mut s = vec![Span::from(" ")];
    match app.pages.last() {
        Some(Page::Table(v)) => {
            let info = v.scope.kind.info();
            s.push(info.title.fg(WATER).bold());
            if info.namespaced {
                s.push(format!("({})", v.scope.ns.as_deref().unwrap_or("all")).into());
            }
            if let Some(from) = &v.from {
                s.push(format!(" ← {from}").fg(WATER));
            }
            if let Some(w) = app.watches.get(&v.scope) {
                let total = w.table.len();
                s.push(match v.filter.is_empty() {
                    true => format!(" [{total}]").into(),
                    false => format!(" [{}/{total}]", v.rows.len()).into(),
                });
                if !w.table.synced && total > 0 {
                    s.push(" loading…".fg(FIREFLY));
                }
                if let Some(e) = w.error.as_ref().filter(|_| total > 0) {
                    s.push(format!(" ✕ stale: {e}").fg(CORAL));
                }
                if let Some(e) = &w.no_usage {
                    s.push(format!(" ({e})").dim());
                }
            }
            if !v.filter.is_empty() {
                s.push(format!(" /{}", v.filter).fg(WATER));
            }
        }
        Some(Page::Doc(d)) => {
            s.push(if d.describe { "describe" } else { "yaml" }.fg(WATER).bold());
            s.push(format!(" {}", d.subject).into());
            if !d.lines.is_empty() {
                s.push(format!(" [{}/{}]", d.offset + 1, d.lines.len()).dim());
            }
            if !d.search.is_empty() {
                s.push(format!(" /{}", d.search).fg(WATER));
            }
        }
        Some(Page::Logs(l)) => {
            s.push(if l.target.previous { "previous logs" } else { "logs" }.fg(WATER).bold());
            s.push(format!(" {}", l.title).into());
            let (shown, total) = (l.buffer.len(), l.buffer.total());
            let count = if shown == total { format!(" [{total}]") } else { format!(" [{shown}/{total}]") };
            s.push(count.dim());
            if l.sources.len() > 1 {
                s.push(format!(" {} containers", l.sources.len()).dim());
            }
            if l.buffer.dropped() > 0 {
                s.push(format!(" {} older lines dropped", l.buffer.dropped()).fg(FIREFLY));
            }
            s.push(if l.follow { " following".fg(FROG) } else { " ! paused".fg(FIREFLY) });
            if !l.filter.is_empty() {
                s.push(format!(" /{}", l.filter).fg(WATER));
            }
            if let Some(n) = &l.note {
                s.push(format!(" {n}").fg(WATER));
            }
        }
        Some(Page::Review(r)) => {
            s.push("review changes".fg(WATER).bold());
            s.push(format!(" {}", r.edit.subject).into());
        }
        Some(Page::Cluster(m)) => {
            s.push("cluster map".fg(WATER).bold());
            s.push(match (m.measure, m.requested()) {
                (Measure::Cpu, false) => " % of CPU used".into(),
                (Measure::Cpu, true) => " % of CPU requested".into(),
                (Measure::Memory, false) => " % of memory used".into(),
                (Measure::Memory, true) => " % of memory requested".into(),
                (Measure::Pods, _) => " pods that aren't healthy".into(),
            });
            if m.worst_first {
                s.push(", worst first".into());
            }
            page_state(app, &ClusterMap::scopes(), &m.filter, m.tiles.len(), &mut s);
        }
        Some(Page::Services(m)) => {
            s.push("service map".fg(WATER).bold());
            s.push(format!("({}) [{}]", m.ns.as_deref().unwrap_or("all"), m.services).into());
            if m.broken > 0 {
                s.push(format!(" ✕ {} without ready pods", m.broken).fg(CORAL));
            }
            page_state(app, &m.scopes(), &m.filter, m.lines.len(), &mut s);
        }
        None => {}
    }
    s.push(" ".into());
    Line::from(s)
}

/// What a map is missing, and its filter.
fn page_state(app: &App, scopes: &[Scope], filter: &str, shown: usize, s: &mut Vec<Span<'static>>) {
    let watches = || scopes.iter().filter_map(|x| app.watches.get(x).map(|w| (x.kind.info().title, w)));
    if shown > 0 && watches().any(|(_, w)| !w.table.synced && w.error.is_none()) {
        s.push(" loading…".fg(FIREFLY));
    }
    // With nothing to show, the page itself says why.
    for (title, e) in watches().filter_map(|(t, w)| Some((t, w.error.as_ref()?))).filter(|_| shown > 0) {
        s.push(format!(" ✕ {title}: {e}").fg(CORAL));
    }
    if let Some(e) = watches().find_map(|(_, w)| w.no_usage.as_ref()) {
        s.push(format!(" ({e})").dim());
    }
    if !filter.is_empty() {
        s.push(format!(" /{filter}").fg(WATER));
    }
}

fn prompt(app: &App) -> Line<'_> {
    match &app.mode {
        Mode::Command(t) => {
            let rest = app.complete(t).map_or("", |c| &c[t.len()..]);
            return Line::from(vec![":".fg(FROG).bold(), t.as_str().into(), "█".fg(FROG), rest.dim()]);
        }
        Mode::Search(t) => {
            return Line::from(vec!["/".fg(FROG).bold(), t.as_str().into(), "█".fg(FROG)]);
        }
        _ => {}
    }
    if let Some((text, health, _)) = &app.flash {
        let (symbol, color) = theme::status(*health);
        return Line::from(format!(" {symbol}{text}")).fg(color);
    }
    let keys = match app.pages.last() {
        Some(Page::Doc(d)) => match (d.describe, d.subject.kind, d.reveal) {
            (true, ..) => "/ search  n/N next/prev  e edit  ctrl-r reload  esc back  ? help",
            (_, Kind::Secrets, false) => "/ search  n/N next/prev  x reveal values  e edit  esc back  ? help",
            (_, Kind::Secrets, true) => "/ search  n/N next/prev  x hide values  e edit  esc back  ? help",
            _ => "/ search  n/N next/prev  m managed fields  e edit  esc back  ? help",
        },
        Some(Page::Logs(_)) => "/ filter  s follow  w wrap  t timestamps  p previous run  esc back  ? help",
        Some(Page::Review(r)) => match r.check {
            Check::Passed => "y save to the cluster  e edit again  esc discard",
            Check::Failed(_) => "e edit again  esc discard",
            Check::Running => "checking with the server…  esc discard",
            Check::Saving => "saving…",
        },
        Some(Page::Cluster(_)) => {
            "enter pods  c CPU  m memory  p pods  r used/requested  w worst first  d describe  ? help"
        }
        Some(Page::Services(_)) => "arrows move  enter open  l logs  d describe  J relations  / filter  ? help",
        Some(Page::Table(v)) => match v.scope.kind {
            Kind::Pods => "enter containers  l logs  d describe  y yaml  e edit  s shell  J relations  ? help",
            Kind::Containers => "enter logs  p previous logs  s shell  d describe  esc back  ? help",
            Kind::Deployments | Kind::StatefulSets => {
                "enter pods  l logs  d describe  e edit  s scale  r restart  J relations  ? help"
            }
            Kind::Contexts => "enter switch  esc back  ? help",
            Kind::Relations => "enter go there  d describe  y yaml  esc back  ? help",
            _ => ": resource  / filter  enter open  d describe  y yaml  e edit  J relations  ? help",
        },
        None => "",
    };
    Line::from(format!(" {keys}")).dim()
}

/// A yes/no or a number, in the middle of the screen.
fn question(f: &mut Frame, app: &App) {
    let mut lines = vec![Line::default()];
    let danger = match &app.mode {
        Mode::Confirm { subject, action, typed } => {
            let verb = if *action == Action::Delete { "Delete" } else { "Restart all pods of" };
            lines.push(Line::from(vec![format!(" {verb} ").into(), subject.to_string().bold(), " ?".into()]));
            lines.push(Line::from(format!(" in context {}", app.context)).dim());
            lines.push(Line::default());
            let answer = match typed {
                None => Line::from(vec![" y".bold(), " yes   ".into(), "n".bold(), " no".into()]),
                Some(t) => {
                    lines.push(Line::from(" Everything inside it is deleted too.").fg(CORAL));
                    Line::from(vec![" Type its name to confirm: ".into(), t.as_str().bold(), "█".fg(FROG)])
                }
            };
            lines.push(answer);
            *action == Action::Delete
        }
        Mode::Scale(subject, text) => {
            lines.push(Line::from(vec![" Scale ".into(), subject.to_string().bold()]));
            lines.push(Line::from(format!(" in context {}", app.context)).dim());
            lines.push(Line::default());
            lines.push(Line::from(vec![" Replicas: ".into(), text.as_str().bold(), "█".fg(FROG)]));
            false
        }
        _ => return,
    };
    let width = lines.iter().map(Line::width).max().unwrap_or(0) as u16 + 4;
    let border = Style::new().fg(if danger { CORAL } else { WATER });
    popup(f, lines, width.max(40), Block::bordered().border_type(BorderType::Rounded).border_style(border));
}

fn popup(f: &mut Frame, lines: Vec<Line>, width: u16, block: Block) {
    let screen = f.area();
    let (w, h) = (width.min(screen.width), (lines.len() as u16 + 2).min(screen.height));
    let area = Rect::new((screen.width - w) / 2, (screen.height - h) / 2, w, h);
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn table(buf: &mut Buffer, area: Rect, v: &mut TableView, now: i64) {
    let height = (area.height as usize).saturating_sub(1);
    if height == 0 {
        return;
    }
    if v.cursor < v.offset {
        v.offset = v.cursor;
    } else if v.cursor >= v.offset + height {
        v.offset = v.cursor + 1 - height;
    }
    v.offset = v.offset.min(v.rows.len().saturating_sub(height));

    let mut cols: Vec<(SortBy, &str)> = vec![];
    if v.shows_namespace() {
        cols.push((SortBy::Namespace, "NAMESPACE"));
    }
    cols.push((SortBy::Name, "NAME"));
    cols.extend(v.columns().into_iter().map(|(i, c)| (SortBy::Cell(i), c)));
    if !v.scope.kind.info().version.is_empty() {
        cols.push((SortBy::Age, "AGE"));
    }

    // The column that carries the status symbol and colour.
    let status = (["STATUS", "STATE", "READY", "COMPLETIONS", "REPLICAS", "TYPE", "SUSPEND"].iter())
        .find_map(|name| cols.iter().position(|(_, c)| c == name))
        .or(cols.iter().position(|(_, c)| *c == "NAME"));

    let visible: Vec<Vec<String>> = (v.rows.iter().skip(v.offset).take(height))
        .map(|r| {
            let cell = |(i, (by, _)): (usize, &(SortBy, &str))| {
                let mut s = String::new();
                if Some(i) == status {
                    s.push_str(theme::status(r.health).0);
                }
                match by {
                    SortBy::Namespace => s.push_str(&r.ns),
                    SortBy::Name => s.push_str(&r.name),
                    SortBy::Cell(i) => r.cells[*i].write(&mut s, now),
                    SortBy::Age => write_age(&mut s, r.created, now),
                }
                if s.contains(char::is_control) { s.replace(char::is_control, " ") } else { s }
            };
            cols.iter().enumerate().map(cell).collect()
        })
        .collect();

    if v.widths.len() != cols.len() {
        v.widths = cols.iter().map(|(_, c)| c.len() + 1).collect();
    }
    for row in &visible {
        for (w, s) in v.widths.iter_mut().zip(row) {
            *w = (*w).max(s.chars().count());
        }
    }
    let name = cols.iter().position(|(by, _)| *by == SortBy::Name);
    let widths = fit(&v.widths, area.width as usize, &[name, status]);

    let line = |buf: &mut Buffer, y: u16, cells: &[String], style: &dyn Fn(usize) -> Style| {
        let mut x = area.x as usize;
        for (i, (text, w)) in cells.iter().zip(&widths).enumerate() {
            let left = (area.right() as usize).saturating_sub(x);
            if left == 0 {
                break;
            }
            let w = (*w).min(left);
            buf.set_stringn(x as u16, y, text, w, style(i));
            if text.chars().count() > w && w > 1 {
                buf.set_stringn((x + w - 1) as u16, y, "…", 1, style(i));
            }
            x += w + GAP;
        }
    };

    let header: Vec<String> = (cols.iter())
        .map(|(by, c)| match *by == v.sort.by {
            true => format!("{c}{}", if v.sort.desc { '↓' } else { '↑' }),
            false => c.to_string(),
        })
        .collect();
    line(buf, area.y, &header, &|i| {
        if cols[i].0 == v.sort.by { Style::new().bold() } else { Style::new().dim() }
    });
    for (n, cells) in visible.iter().enumerate() {
        let i = v.offset + n;
        let y = area.y + 1 + n as u16;
        let health = v.rows[i].health;
        line(buf, y, cells, &|c| match cols[c].0 {
            // On the cursor row, plain text stays readable when reversed.
            _ if i == v.cursor => Style::new(),
            _ if Some(c) == status && health == Health::Done => Style::new().dim(),
            _ if Some(c) == status && health != Health::Normal => Style::new().fg(theme::status(health).1).bold(),
            SortBy::Name => Style::new().fg(WATER),
            SortBy::Age => Style::new().dim(),
            SortBy::Cell(n) => match v.rows[i].cells[n].share().map(pressure) {
                Some(h @ (Health::Warn | Health::Bad)) => Style::new().fg(theme::status(h).1),
                _ => Style::new(),
            },
            _ => Style::new(),
        });
        if i == v.cursor {
            let on = Style::new().add_modifier(Modifier::REVERSED | Modifier::BOLD);
            buf.set_style(Rect { y, height: 1, ..area }, on);
        }
    }
}

/// Shrinks the widest columns until everything fits. Columns in `keep`, the
/// name and status, count half: they are what people look for.
fn fit(widths: &[usize], total: usize, keep: &[Option<usize>]) -> Vec<usize> {
    let mut w = widths.to_vec();
    let room = total.saturating_sub(GAP * w.len().saturating_sub(1));
    while w.iter().sum::<usize>() > room {
        let weight = |(i, w): &(usize, &mut usize)| if keep.contains(&Some(*i)) { **w / 2 } else { **w };
        match w.iter_mut().enumerate().max_by_key(weight) {
            Some((_, m)) if *m > 6 => *m -= 1,
            _ => break,
        }
    }
    w
}

/// `text` without its first `n` characters.
fn skip_chars(text: &str, n: usize) -> &str {
    text.char_indices().nth(n).map_or("", |(i, _)| &text[i..])
}

fn doc(f: &mut Frame, area: Rect, d: &DocView) {
    if let Some(e) = &d.error {
        return f.render_widget(Paragraph::new(e.as_str()).fg(CORAL).wrap(Default::default()), area);
    }
    if !d.loaded {
        return f.render_widget("Loading…".dim(), area);
    }
    let needle = d.search.to_lowercase();
    for (line, row) in d.lines.iter().skip(d.offset).zip(area.rows()) {
        // Highlight from the full line, then scroll, so colours don't change sideways.
        let mut left = line.len() - skip_chars(line, d.hoffset).len();
        let spans = highlight(line).into_iter().filter_map(|(s, style)| {
            let cut = left.min(s.len());
            left -= cut;
            (cut < s.len()).then(|| Span::styled(&s[cut..], style))
        });
        Line::from_iter(spans).render(row, f.buffer_mut());
        if !needle.is_empty() && contains(line, &needle) {
            f.buffer_mut().set_style(row, Style::new().bold().underlined());
        }
    }
}

fn review(f: &mut Frame, area: Rect, r: &Review) {
    let [top, body] = Layout::vertical([Constraint::Length(3), Constraint::Min(0)]).areas(area);
    let status = match &r.check {
        Check::Running => Line::from("Checking with the server…").dim(),
        Check::Passed => Line::from("✓ The server accepts this change. Nothing is saved yet.").fg(FROG),
        Check::Saving => Line::from("Saving…").dim(),
        Check::Failed(e) => Line::from(format!("✕ {e}")).fg(CORAL),
    };
    f.render_widget(Paragraph::new(status).wrap(Default::default()), top);
    for (line, row) in r.lines.iter().skip(r.offset).zip(body.rows()) {
        let color = match line.as_bytes().first() {
            Some(b'+') => FROG,
            Some(b'-') => CORAL,
            Some(b'@') => WATER,
            _ => Color::Reset,
        };
        f.render_widget(Span::from(line.as_str()).fg(color), row);
    }
}

fn logs(f: &mut Frame, area: Rect, l: &mut LogView) {
    // Told apart from each other, and never the colours of a warning or an error.
    const COLORS: [Color; 6] =
        [Color::Cyan, Color::Magenta, Color::Green, Color::Blue, Color::LightCyan, Color::LightMagenta];
    if l.buffer.len() == 0 {
        let text = if l.filter.is_empty() { "No log lines yet" } else { "No match. Esc clears the filter" };
        return f.render_widget(text.dim(), area);
    }
    let (width, height) = (area.width as usize, area.height as usize);
    let one_pod = l.sources.windows(2).all(|w| w[0].0 == w[1].0);
    let one_name = l.sources.windows(2).all(|w| w[0].1 == w[1].1);
    let label = |source: u32| {
        let Some((pod, container)) = l.sources.get(source as usize) else { return String::new() };
        match (one_pod, one_name) {
            (true, true) => String::new(),
            (true, false) => format!("{container} "),
            (false, true) => format!("{pod} "),
            (false, false) => format!("{pod}/{container} "),
        }
    };
    let prefix = |i: usize| {
        let line = l.buffer.get(i)?;
        let time = if l.timestamps {
            let t = jiff::Timestamp::from_nanosecond(line.time as i128).unwrap_or_default();
            t.strftime("%m-%d %H:%M:%S%.3f ").to_string()
        } else {
            String::new()
        };
        Some((time, label(line.source), line))
    };
    let rows_of = |i: usize| match prefix(i) {
        Some((t, p, line)) if l.wrap && width > 0 => {
            (t.len() + p.len() + line.text.chars().count()).max(1).div_ceil(width)
        }
        _ => 1,
    };
    let len = l.buffer.len();
    let (mut top, mut skip) = (l.top.min(len - 1), 0);
    if l.follow {
        // Fill the screen upwards from the newest line.
        let mut used = 0;
        top = len;
        while top > 0 && used < height {
            top -= 1;
            used += rows_of(top);
        }
        skip = used.saturating_sub(height);
    }
    // Stands for "dimmed", which is a modifier and not a colour.
    const TIME: Color = Color::DarkGray;
    let paint = |s: Span<'static>, c: Color| if c == TIME { s.dim() } else { s.fg(c) };
    let mut y = 0;
    for i in top..len {
        if y >= height {
            break;
        }
        let Some((time, pod, line)) = prefix(i) else { break };
        let text = if l.wrap { &*line.text } else { skip_chars(&line.text, l.hoffset) };
        let parts = [
            (time.as_str(), TIME),
            (pod.as_str(), COLORS[line.source as usize % COLORS.len()]),
            (text, level_color(&line.text)),
        ];
        if !l.wrap {
            let spans = parts.map(|(s, c)| paint(Span::from(s.to_string()), c));
            f.render_widget(Line::from_iter(spans), Rect { y: area.y + y as u16, height: 1, ..area });
            y += 1;
            continue;
        }
        // Wrap by character, like a terminal: logs have few good places to break.
        let mut chars = parts.iter().flat_map(|(s, c)| s.chars().map(move |ch| (ch, *c))).peekable();
        loop {
            let mut spans: Vec<(String, Color)> = vec![];
            for (ch, c) in chars.by_ref().take(width) {
                match spans.last_mut() {
                    Some((s, last)) if *last == c => s.push(ch),
                    _ => spans.push((ch.into(), c)),
                }
            }
            if skip > 0 {
                skip -= 1;
            } else if y < height {
                let line = Line::from_iter(spans.into_iter().map(|(s, c)| paint(s.into(), c)));
                f.render_widget(line, Rect { y: area.y + y as u16, height: 1, ..area });
                y += 1;
            }
            if chars.peek().is_none() {
                break;
            }
        }
    }
    l.top = top;
}

/// Colours a line by its log level, looking only near the start, where levels are written.
fn level_color(text: &str) -> Color {
    let end = text.char_indices().nth(160).map_or(text.len(), |(i, _)| i);
    let words = text[..end].split(|c: char| !c.is_ascii_alphanumeric());
    for w in words {
        match w {
            "ERROR" | "ERR" | "FATAL" | "CRITICAL" | "PANIC" | "panic" | "error" | "fatal" => return CORAL,
            "WARN" | "WARNING" | "warn" | "warning" => return FIREFLY,
            "INFO" | "DEBUG" | "TRACE" | "info" | "debug" | "trace" => return Color::Reset,
            _ => {}
        }
    }
    Color::Reset
}

fn highlight(line: &str) -> Vec<(&str, Style)> {
    let start = line.len() - line.trim_start_matches([' ', '-']).len();
    let (indent, rest) = line.split_at(start);
    let key_end = match rest.find(": ") {
        Some(i) => Some(i + 1),
        None => rest.ends_with(':').then_some(rest.len()),
    };
    let is_key = |k: &str| !k.contains(' ') || k.starts_with(['"', '\'']);
    let mut out = vec![(indent, Style::new().dim())];
    let value = match key_end {
        Some(i) if is_key(&rest[..i]) => {
            out.push((&rest[..i], Style::new().fg(WATER)));
            &rest[i..]
        }
        _ => rest,
    };
    let comment = value.trim_start().starts_with('#');
    out.push((value, if comment { Style::new().dim() } else { Style::new() }));
    out
}

fn help(f: &mut Frame) {
    const KEYS: &[(&str, &str)] = &[
        (":pods, :svc, :no …", "open a resource (tab completes)"),
        (":pods kube-system", "open it in a namespace, or 'all'"),
        (":ctx, :ns", "contexts, namespaces"),
        (":map", "every node, by CPU, memory or failing pods"),
        (":svcmap", "ingress, service, workload, pods"),
        ("/text !not", "filter; all words must match"),
        ("/-l app=web", "filter by label on the server"),
        ("enter", "go deeper: service, pods, containers, logs"),
        ("shift-j", "everything related to this object"),
        ("d, y", "describe, YAML"),
        ("l, p", "logs, logs of the previous run"),
        ("e", "edit, with a diff before saving"),
        ("s", "scale a workload, or open a shell in a pod"),
        ("r", "restart a workload"),
        ("ctrl-d", "delete"),
        ("esc, q", "clear filter, then go back"),
        ("0", "all namespaces"),
        ("j k g G ctrl-f ctrl-b", "move"),
        ("shift-n/a/p/s/r/t/o", "sort by name, age, namespace, status,"),
        ("", "ready, restarts, node (again to reverse)"),
        ("shift-c, shift-m", "sort by CPU, memory"),
        ("< >", "sort by previous/next column"),
        ("ctrl-w", "more columns"),
        ("ctrl-r", "reload"),
        (":q, ctrl-c", "quit"),
    ];
    let lines = KEYS.iter().map(|(k, d)| Line::from(vec![format!(" {k:<24}").fg(WATER), (*d).into()]));
    let block = Block::bordered().border_type(BorderType::Rounded).title(" keys (any key closes) ");
    popup(f, lines.collect(), 70, block);
}
