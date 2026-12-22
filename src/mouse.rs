//! Selecting text with the mouse, and the clipboard.

use base64::{Engine, prelude::BASE64_STANDARD};
use crossterm::{Command, queue};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Modifier, Style},
    text::Span,
};
use std::{
    io::Write,
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, time::timeout};

const DOUBLE_CLICK: Duration = Duration::from_millis(400);

/// Reports clicks, drags and the wheel. Unlike crossterm's own command, this
/// leaves out plain movement, which would wake us up for nothing.
pub struct Capture(pub bool);

impl Command for Capture {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str(if self.0 { "\x1b[?1000h\x1b[?1002h\x1b[?1006h" } else { "\x1b[?1006l\x1b[?1002l\x1b[?1000l" })
    }
}

/// Text being selected. What was on screen when it began is kept, so that
/// changes don't move it away.
pub struct Selection {
    from: Position,
    to: Position,
    /// A selection stays inside the box it began in.
    area: Rect,
    pub screen: Option<Buffer>,
}

impl Selection {
    pub fn new(at: Position, area: Rect) -> Self {
        Selection { from: at, to: at, area, screen: None }
    }

    pub fn drag(&mut self, to: Position) {
        let clamp = |v: u16, from: u16, to: u16| v.clamp(from, to.saturating_sub(1).max(from));
        self.to =
            Position::new(clamp(to.x, self.area.x, self.area.right()), clamp(to.y, self.area.y, self.area.bottom()));
    }

    /// False for a click.
    pub fn is_drag(&self) -> bool {
        self.from != self.to
    }

    /// Rows with their first and last column, as text flows.
    fn spans(&self) -> impl Iterator<Item = (u16, u16, u16)> + use<> {
        let key = |p: Position| (p.y, p.x);
        let (a, b) = if key(self.from) <= key(self.to) { (self.from, self.to) } else { (self.to, self.from) };
        let area = self.area;
        (a.y..=b.y).map(move |y| {
            (y, if y == a.y { a.x } else { area.x }, if y == b.y { b.x } else { area.right().saturating_sub(1) })
        })
    }

    pub fn draw(&self, buf: &mut Buffer) {
        let Some(screen) = &self.screen else { return };
        if screen.area != buf.area {
            return;
        }
        buf.clone_from(screen);
        if self.is_drag() {
            for (y, from, to) in self.spans() {
                for x in from..=to {
                    let cell = &mut buf[(x, y)];
                    // Reversed text is turned back, so the selection shows there too.
                    let on = cell.modifier.contains(Modifier::REVERSED);
                    let style = Style::new();
                    cell.set_style(match on {
                        true => style.remove_modifier(Modifier::REVERSED),
                        false => style.add_modifier(Modifier::REVERSED),
                    });
                }
            }
        }
    }

    pub fn text(&self) -> String {
        let Some(buf) = &self.screen else { return String::new() };
        let lines: Vec<String> = self.spans().map(|(y, from, to)| row_text(buf, y, from, to)).collect();
        lines.join("\n").trim_end().into()
    }

    /// The word under a click.
    pub fn word(&self) -> String {
        let Some(buf) = &self.screen else { return String::new() };
        let Position { x, y } = self.from;
        let blank = |x: u16| buf[(x, y)].symbol().trim().is_empty();
        if blank(x) {
            return String::new();
        }
        let from = (self.area.x..x).rev().take_while(|x| !blank(*x)).last().unwrap_or(x);
        let to = (x + 1..self.area.right()).take_while(|x| !blank(*x)).last().unwrap_or(x);
        row_text(buf, y, from, to)
    }
}

fn row_text(buf: &Buffer, y: u16, from: u16, to: u16) -> String {
    let mut line = String::new();
    let mut x = from;
    while x <= to {
        let symbol = buf[(x, y)].symbol();
        line.push_str(symbol);
        // A wide character covers the next cell.
        x += Span::raw(symbol).width().max(1) as u16;
    }
    line.trim_end().into()
}

/// Notices the second of two quick clicks.
#[derive(Default)]
pub struct Clicks(Option<(Position, Instant)>);

impl Clicks {
    pub fn is_double(&mut self, at: Position) -> bool {
        let double = self.0.take().is_some_and(|(p, t)| p == at && t.elapsed() < DOUBLE_CLICK);
        if !double {
            self.0 = Some((at, Instant::now()));
        }
        double
    }
}

/// Copies with a program of this computer. False if there is none that works,
/// as over SSH, where only the terminal can reach the right clipboard.
pub async fn copy(text: &str) -> bool {
    let set = |name| std::env::var_os(name).is_some_and(|v| !v.is_empty());
    let remote = set("SSH_CONNECTION") || set("SSH_TTY");
    let mut programs: Vec<&[&str]> = vec![];
    if !remote && cfg!(target_os = "macos") {
        programs.push(&["pbcopy"]);
    }
    if !remote && set("WAYLAND_DISPLAY") {
        programs.push(&["wl-copy"]);
    }
    if !remote && set("DISPLAY") {
        programs.extend([&["xclip", "-selection", "clipboard"] as &[&str], &["xsel", "-ib"]]);
    }
    if set("TMUX") {
        // It ignores our escape sequence by default. -w passes the text on to its own terminal.
        programs.push(&["tmux", "load-buffer", "-w", "-"]);
    }
    for program in programs {
        if matches!(timeout(Duration::from_secs(2), feed(program, text)).await, Ok(Ok(true))) {
            return true;
        }
    }
    false
}

async fn feed(program: &[&str], text: &str) -> std::io::Result<bool> {
    let mut command = tokio::process::Command::new(program[0]);
    // pbcopy goes by the locale, and mangles accents without one.
    command.args(&program[1..]).env("LC_CTYPE", "UTF-8");
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(text.as_bytes()).await?;
    }
    Ok(child.wait().await?.success())
}

/// Asks the terminal to copy. Most do; some need it allowed in their settings.
pub fn copy_by_terminal(text: &str) {
    let mut out = std::io::stdout();
    let _ = queue!(out, crossterm::style::Print(format!("\x1b]52;c;{}\x07", BASE64_STANDARD.encode(text))));
    let _ = out.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(from: (u16, u16), to: (u16, u16)) -> Selection {
        let mut buf = Buffer::with_lines(["│pod-a  Running │", "│世界-b  Error  │", "│              │"]);
        buf.set_style(Rect::new(1, 0, 14, 1), Style::new().add_modifier(Modifier::REVERSED));
        let mut s = Selection::new(from.into(), Rect::new(1, 0, 14, 3));
        s.screen = Some(buf);
        s.drag(to.into());
        s
    }

    #[test]
    fn copies_text_without_the_frame() {
        assert_eq!(select((8, 0), (6, 1)).text(), "Running\n世界-b");
        assert_eq!(select((6, 1), (8, 0)).text(), "Running\n世界-b", "backwards");
        assert_eq!(select((1, 0), (40, 40)).text(), "pod-a  Running\n世界-b  Error");
    }

    #[test]
    fn double_click_takes_a_word() {
        assert_eq!(select((3, 0), (3, 0)).word(), "pod-a");
        assert_eq!(select((9, 1), (9, 1)).word(), "Error");
        assert_eq!(select((7, 0), (7, 0)).word(), "");
        let mut clicks = Clicks::default();
        let at = Position::new(1, 1);
        assert_eq!([(); 3].map(|()| clicks.is_double(at)), [false, true, false]);
    }

    #[test]
    fn selection_shows_on_reversed_rows() {
        let s = select((2, 0), (3, 1));
        let mut buf = Buffer::empty(s.screen.as_ref().unwrap().area);
        s.draw(&mut buf);
        let reversed = |x, y| buf[(x, y)].modifier.contains(Modifier::REVERSED);
        assert!(reversed(1, 0) && !reversed(2, 0) && reversed(1, 1) && !reversed(6, 1));
    }
}
