//! Drawing the cluster map and the service map.

use super::theme::{self, CORAL, FIREFLY, WATER};
use crate::{
    k8s::kinds::Kind,
    maps::{Backend, ClusterMap, Flow, Load, Measure, ServiceMap, Stage, Tile},
    store::{Cell, Health, pressure, write_age, write_cpu, write_mem},
};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::{Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
};

/// Same as the cursor row of a table; it also works without colour.
fn cursor() -> Style {
    Style::reset().add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

/// Keeps `cursor` on screen by moving `offset`, both in lines.
fn scroll(offset: &mut usize, cursor: usize, height: usize, len: usize) {
    *offset = (*offset).clamp((cursor + 1).saturating_sub(height), cursor).min(len.saturating_sub(height));
}

fn cpu(n: u32) -> String {
    let mut s = String::new();
    write_cpu(&mut s, n);
    s
}

fn mem(n: u32) -> String {
    let mut s = String::new();
    write_mem(&mut s, n);
    s
}

fn plural(n: usize, one: &str) -> String {
    format!("{n} {one}{}", if n == 1 { "" } else { "s" })
}

// ---- Cluster map ----

const CHIP: usize = 4;
const BAR: usize = 10;

/// How much each tile says: as much as fits without scrolling.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Size {
    Bar,
    Name,
    Chip,
}

/// Returns the height of the grid, for paging.
pub fn cluster(f: &mut Frame, area: Rect, m: &mut ClusterMap) -> usize {
    let details = if area.height >= 11 { 5 } else { 0 };
    let [top, _, grid, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(details),
    ])
    .areas(area);
    f.render_widget(summary(m, true), top);

    let (width, height) = (grid.width as usize, (grid.height as usize).max(1));
    let name = m.tiles.iter().map(|t| t.row.name.chars().count()).max().unwrap_or(0).min(40);
    let mut layout = (Size::Chip, CHIP);
    for (size, w) in [(Size::Bar, name + BAR + CHIP + 4), (Size::Name, name + CHIP + 3)] {
        if width / w > 0 && m.tiles.len().div_ceil(width / w) <= height {
            layout = (size, w);
            break;
        }
    }
    let (size, tile_width) = layout;
    m.columns = (width / tile_width).max(1);
    scroll(&mut m.offset, m.cursor / m.columns, height, m.tiles.len().div_ceil(m.columns));

    let first = m.offset * m.columns;
    let requested = m.requested();
    for (i, t) in m.tiles.iter().enumerate().skip(first).take(height * m.columns) {
        let at = i - first;
        let x = grid.x + (at % m.columns * tile_width) as u16;
        let y = grid.y + (at / m.columns) as u16;
        let area = Rect::new(x, y, tile_width as u16, 1).intersection(grid);
        tile(f.buffer_mut(), area, t, size, name, m.measure, requested, i == m.cursor);
    }
    if let (Some(t), true) = (m.tiles.get(m.cursor), details > 0) {
        node(f, bottom, t);
    }
    height
}

fn summary(m: &ClusterMap, loads: bool) -> Line<'static> {
    let t = &m.total;
    let mut s = vec![Span::from(format!(" {}", plural(m.nodes, "node"))).bold()];
    if m.not_ready > 0 {
        s.push(format!("  ✕ {} not ready", m.not_ready).fg(CORAL));
    }
    for (name, load) in [("CPU", t.cpu), ("MEM", t.mem)].into_iter().filter(|_| loads) {
        s.push(format!("   {name} ").dim());
        if let Some(p) = load.percent(false) {
            s.push(format!("{p}% used, ").into());
        }
        s.push(format!("{}% requested", load.percent(true).unwrap_or(0)).into());
    }
    s.push(format!("   {}", plural(t.pods as usize, "pod")).into());
    if t.failing > 0 {
        s.push(format!("  ✕ {} failing", t.failing).fg(CORAL));
    }
    if t.waiting > 0 {
        s.push(format!("  ! {} not ready", t.waiting).fg(FIREFLY));
    }
    if m.unplaced > 0 {
        s.push(format!("  ! {} without a node", m.unplaced).fg(FIREFLY));
    }
    Line::from(s)
}

#[allow(clippy::too_many_arguments)]
fn tile(
    buf: &mut Buffer,
    area: Rect,
    t: &Tile,
    size: Size,
    name_width: usize,
    measure: Measure,
    requested: bool,
    selected: bool,
) {
    let (value, health) = t.value(measure, requested);
    let color = if t.ready() { theme::status(health).1 } else { CORAL };
    let text = match value {
        _ if !t.ready() => " ✕ ".into(),
        Some(v) => format!("{:>3}", v.min(999)),
        None => "  ?".into(),
    };
    let mut x = area.x;
    let mut put = |text: &str, width: usize, style: Style| {
        let left = area.right().saturating_sub(x) as usize;
        buf.set_stringn(x, area.y, text, width.min(left), style);
        x = x.saturating_add(width as u16);
    };
    if size != Size::Chip {
        put(" ", 1, Style::new());
        put(&t.row.name, name_width + 1, if selected { cursor() } else { Style::new().fg(WATER) });
    }
    if size == Size::Bar {
        let full = match (value, measure) {
            (Some(v), Measure::Cpu | Measure::Memory) if t.ready() => (v as usize * BAR).div_ceil(100).min(BAR),
            _ => 0,
        };
        put(&"█".repeat(full), full, Style::new().fg(color));
        put(&"░".repeat(BAR - full), BAR - full + 1, Style::new().dim());
    }
    let chip = match (value.is_some() || !t.ready(), selected && size == Size::Chip) {
        (_, true) => cursor(),
        (true, _) => Style::new().bg(color).fg(Color::Black),
        (false, _) => Style::new().dim(),
    };
    put(&text, CHIP - 1, chip);
}

/// What the selected node is up to.
fn node(f: &mut Frame, area: Rect, t: &Tile) {
    let text = |name| match Kind::Nodes.column(name).map(|c| &t.row.cells[c]) {
        Some(Cell::Text(s)) => s.to_string(),
        _ => String::new(),
    };
    let (symbol, color) = theme::status(t.row.health);
    let mut pods = vec!["  pods ".dim(), t.totals.pods.to_string().into()];
    if t.totals.failing > 0 {
        pods.push(format!("  ✕ {} failing", t.totals.failing).fg(CORAL));
    }
    if t.totals.waiting > 0 {
        pods.push(format!("  ! {} not ready", t.totals.waiting).fg(FIREFLY));
    }
    let lines = [
        Line::from("─".repeat(area.width as usize)).dim(),
        Line::from(vec![
            "  ".into(),
            t.row.name.to_string().fg(WATER).bold(),
            format!("  {symbol}{}", text("STATUS")).fg(color),
            format!("  {}  {}", text("ROLES"), text("VERSION")).dim(),
        ]),
        load("CPU", &t.totals.cpu, cpu),
        load("MEM", &t.totals.mem, mem),
        Line::from(pods),
    ];
    for (line, row) in lines.into_iter().zip(area.rows()) {
        f.render_widget(line, row);
    }
}

/// One resource with its amounts spelled out.
fn load(name: &str, l: &Load, amount: fn(u32) -> String) -> Line<'static> {
    const WIDTH: usize = 30;
    let mut s = vec![format!("  {name}  ").dim()];
    s.extend(bar(l, WIDTH).map(|(text, style)| Span::styled(text, style)));
    if let (Some(used), Some(p)) = (l.used, l.percent(false)) {
        s.push(format!("  used {} ({p}%)", amount(used)).into());
    }
    s.push(format!("  requested {} ({}%)", amount(l.requested), l.percent(true).unwrap_or(0)).into());
    s.push(format!("  of {}", amount(l.of)).dim());
    Line::from(s)
}

// ---- Usage ----

/// Writes texts side by side, each cut to its width.
fn cells(buf: &mut Buffer, area: Rect, y: u16, parts: &[(&str, usize, Style)]) {
    let mut x = area.x as usize + 1;
    for (text, width, style) in parts {
        let w = (*width).min((area.right() as usize).saturating_sub(x));
        // Columns that don't apply have no width.
        if w == 0 {
            continue;
        }
        buf.set_stringn(x as u16, y, text, w, *style);
        if text.chars().count() > w && w > 1 {
            buf.set_stringn((x + w - 1) as u16, y, "…", 1, *style);
        }
        x += width;
    }
}

/// `█` used, `▒` requested beyond that, `░` free.
fn bar(l: &Load, width: usize) -> [(String, Style); 3] {
    let cells = |p: Option<u32>| (p.unwrap_or(0) as usize * width).div_ceil(100).min(width);
    let used = cells(l.percent(false));
    let requested = cells(l.percent(true)).saturating_sub(used);
    let color = theme::status(pressure(l.percent(false).unwrap_or(0))).1;
    [
        ("█".repeat(used), Style::new().fg(color)),
        ("▒".repeat(requested), Style::new().fg(WATER)),
        ("░".repeat(width - used - requested), Style::new().dim()),
    ]
}

/// One line per node: what it has, what its pods reserve, and what they use.
pub fn usage(f: &mut Frame, area: Rect, m: &mut ClusterMap, now: i64) -> usize {
    let mut kinds = Line::default();
    for (what, n) in m.capacity.iter().chain(&m.types) {
        kinds.push_span(format!(" {n} ×").dim());
        kinds.push_span(format!(" {what}  "));
    }
    let mut top = vec![];
    if area.height >= 9 {
        top = vec![summary(m, false), load("CPU", &m.total.cpu, cpu), load("MEM", &m.total.mem, mem)];
        if !kinds.spans.is_empty() {
            top.push(kinds);
        }
        top.push(Line::default());
    }
    let [head, body] = Layout::vertical([Constraint::Length(top.len() as u16), Constraint::Min(1)]).areas(area);
    for (line, row) in top.into_iter().zip(head.rows()) {
        f.render_widget(line, row);
    }

    let height = (body.height as usize).saturating_sub(1).max(1);
    m.columns = 1;
    scroll(&mut m.offset, m.cursor, height, m.tiles.len());

    let column = |t: &Tile, name: &str| match Kind::Nodes.column(name).map(|c| &t.row.cells[c]) {
        Some(Cell::Text(s)) => s.to_string(),
        Some(Cell::Num(n)) if *n > 0 => n.to_string(),
        _ => String::new(),
    };
    // As wide as the longest text, or gone if no node has any.
    let fit = |name: &str, max: usize| {
        let longest = m.tiles.iter().map(|t| column(t, name).chars().count()).max().unwrap_or(0);
        if longest == 0 { 0 } else { longest.clamp(name.len(), max) + 2 }
    };
    const PERCENT: usize = 6;
    const PODS: usize = 9;
    let name = m.tiles.iter().map(|t| t.row.name.chars().count()).max().unwrap_or(0).clamp(4, 44) + 4;
    let (kind, capacity, zone) = (fit("TYPE", 16), fit("CAPACITY", 10), fit("ZONE", 16));
    let fixed = name + 4 * PERCENT + PODS + kind + capacity + zone + 8;
    let width = ((body.width as usize).saturating_sub(fixed) / 2).clamp(6, 26);

    let buf = f.buffer_mut();
    let dim = Style::new().dim();
    let sorted = |by: Measure, requested: Option<bool>| {
        let on = m.worst_first && m.measure == by && requested.is_none_or(|r| r == m.requested());
        if on { Style::new().bold() } else { dim }
    };
    let titles = [
        ("  NODE", name, if m.worst_first { dim } else { Style::new().bold() }),
        ("CPU", width, dim),
        ("  REQ", PERCENT, sorted(Measure::Cpu, Some(true))),
        ("  USE", PERCENT + 1, sorted(Measure::Cpu, Some(false))),
        ("MEM", width, dim),
        ("  REQ", PERCENT, sorted(Measure::Memory, Some(true))),
        ("  USE", PERCENT + 1, sorted(Measure::Memory, Some(false))),
        ("PODS", PODS, sorted(Measure::Pods, None)),
        ("TYPE", kind, dim),
        ("CAPACITY", capacity, dim),
        ("ZONE", zone, dim),
        ("AGE", 6, dim),
    ];
    cells(buf, body, body.y, &titles);
    for (i, t) in m.tiles.iter().enumerate().skip(m.offset).take(height) {
        let y = body.y + 1 + (i - m.offset) as u16;
        if y >= body.bottom() {
            break;
        }
        let (symbol, color) = theme::status(t.row.health);
        let selected = i == m.cursor;
        let percent = |l: &Load, requested| l.percent(requested).map_or("    -".into(), |p| format!("{p:>4}%"));
        let loads = [&t.totals.cpu, &t.totals.mem].map(|l| (bar(l, width), percent(l, true), percent(l, false), l));
        let limit = column(t, "PODS/A");
        let pods = if limit.is_empty() { t.totals.pods.to_string() } else { format!("{}/{limit}", t.totals.pods) };
        let pods_color = match t.value(Measure::Pods, false).1 {
            Health::Good => Style::new(),
            h => Style::new().fg(theme::status(h).1),
        };
        let texts = [column(t, "TYPE"), column(t, "CAPACITY"), column(t, "ZONE")];
        let mut age = String::new();
        write_age(&mut age, t.row.created, now);

        let row_name = t.row.name.chars().take(name - 4).collect::<String>();
        let mut parts = vec![
            (symbol, 2, Style::new().fg(color)),
            (row_name.as_str(), row_name.chars().count(), if selected { cursor() } else { Style::new().fg(WATER) }),
            ("", name - 2 - row_name.chars().count(), dim),
        ];
        for (bar, requested, used, l) in &loads {
            parts.extend(bar.iter().map(|(s, style)| (s.as_str(), s.chars().count(), *style)));
            parts.push((requested, PERCENT, Style::new()));
            let level = l.percent(false).map_or(Health::Normal, pressure);
            let style = if level == Health::Good { Style::new() } else { Style::new().fg(theme::status(level).1) };
            parts.push((used, PERCENT + 1, if level == Health::Normal { dim } else { style }));
        }
        let spot = if texts[1] == "spot" { Style::new().fg(FIREFLY) } else { Style::new() };
        parts.extend([
            (pods.as_str(), PODS, pods_color),
            (&texts[0], kind, Style::new()),
            (&texts[1], capacity, spot),
            (&texts[2], zone, dim),
            (&age, 6, dim),
        ]);
        cells(buf, body, y, &parts);
    }
    height
}

// ---- Service map ----

const ARROW: &str = " → ";

pub fn services(f: &mut Frame, area: Rect, m: &mut ServiceMap) -> usize {
    let height = (area.height as usize).saturating_sub(1).max(1);
    scroll(&mut m.offset, m.cursor, height, m.lines.len());

    let all = m.ns.is_none();
    let longest = |f: &dyn Fn(&Flow) -> usize| m.lines.iter().map(f).max().unwrap_or(0);
    let len = |s: &str| s.chars().count();
    let total = area.width as usize;
    // Each stage gets what it needs, up to its share of the width.
    let ns = if all { longest(&|l| len(&l.ns)).clamp(9, 9.max(total / 6)) + 2 } else { 0 };
    let room = total.saturating_sub(ns + 1);
    let share = |need: usize, title: &str, percent: usize| need.clamp(len(title), len(title).max(room * percent / 100));
    let widths = [
        share(longest(&|l| l.route.as_ref().map_or(0, |r| len(&r.text))), "INGRESS", 30),
        share(longest(&|l| len(l.service.name()) + 2), "SERVICE", 24),
        share(longest(&|l| l.work.as_ref().map_or(0, |w| len(&w.owner))), "WORKLOAD", 26),
    ];

    let buf = f.buffer_mut();
    let mut line = |y: u16, parts: &[(&str, usize, Style)]| cells(buf, area, y, parts);
    let dim = Style::new().dim();
    line(
        area.y,
        &[
            (if all { "NAMESPACE" } else { "" }, ns, dim),
            ("INGRESS", widths[0] + 3, dim),
            ("SERVICE", widths[1] + 3, dim),
            ("WORKLOAD", widths[2] + 3, dim),
            ("PODS", 40, dim),
        ],
    );
    for (i, l) in m.lines.iter().enumerate().skip(m.offset).take(height) {
        let y = area.y + 1 + (i - m.offset) as u16;
        let here = i == m.cursor;
        let style = |stage: Stage, normal: Style| if here && m.stage == stage { cursor() } else { normal };
        let show_service = l.first || (here && m.stage == Stage::Service);
        let (service, color) = match &l.service {
            _ if !show_service => (String::new(), WATER),
            Backend::Found(r) => (r.name.to_string(), WATER),
            Backend::Missing(n) => (format!("✕ {n}"), CORAL),
        };
        let mut parts = vec![
            (if l.first { &*l.ns } else { "" }, ns, dim),
            (l.route.as_ref().map_or("", |r| &r.text), widths[0], style(Stage::Ingress, Style::new())),
            (if l.route.is_some() { ARROW } else { "" }, 3, dim),
            (service.as_str(), widths[1], style(Stage::Service, Style::new().fg(color).bold())),
            (if l.work.is_some() || l.note.is_some() { ARROW } else { "" }, 3, dim),
        ];
        let (pods, used);
        if let Some(w) = &l.work {
            const SQUARES: u32 = 10;
            let owner = if w.owner.is_empty() { "unmanaged pods" } else { &*w.owner };
            parts.push((owner, widths[2], style(Stage::Workload, Style::new())));
            let (symbol, color) = theme::status(w.health());
            // One square per pod, or scaled down when there are many.
            let shown = w.total.min(SQUARES);
            let up = (w.ready * shown).checked_div(w.total).unwrap_or(0);
            let squares = "■".repeat(up as usize) + &"□".repeat((shown - up) as usize);
            pods = format!("{symbol}{squares} {}/{}", w.ready, w.total);
            parts.push((ARROW, 3, dim));
            parts.push((&pods, len(&pods), Style::new().fg(color)));
            if let Some(u) = w.used {
                used = format!("  {} {}", cpu(u.cpu), mem(u.mem));
                parts.push((&used, len(&used), dim));
            }
        } else if let Some((note, health)) = l.note {
            let (symbol, color) = theme::status(health);
            pods = format!("{symbol}{note}");
            parts.push((&pods, len(&pods), if health == Health::Normal { dim } else { Style::new().fg(color) }));
        }
        line(y, &parts);
    }
    height
}
