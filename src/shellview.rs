//! A shell on screen: a small terminal inside ours.

use crate::k8s::shell::{Handle, ShellEvent};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    buffer::Buffer,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
};
use std::num::NonZeroU16;
use vt100::{Callbacks, Parser, Screen};

const SCROLLBACK: usize = 5_000;

/// Answers to what programs ask the terminal. Some wait for them.
#[derive(Default)]
struct Answers(Vec<u8>);

impl Callbacks for Answers {
    fn unhandled_csi(&mut self, s: &mut Screen, i1: Option<u8>, _: Option<u8>, params: &[&[u16]], c: char) {
        match (i1, c, params.first().and_then(|p| p.first())) {
            (None, 'n', Some(5)) => self.0.extend(b"\x1b[0n"),
            (None, 'n', Some(6)) => {
                let (row, col) = s.cursor_position();
                self.0.extend(format!("\x1b[{};{}R", row + 1, col + 1).bytes());
            }
            (None, 'c', None | Some(0)) => self.0.extend(b"\x1b[?6c"),
            _ => {}
        }
    }
}

pub struct ShellView {
    pub id: u64,
    pub title: String,
    /// What we are waiting for, until the first output.
    pub status: Option<String>,
    handle: Handle,
    parser: Parser<Answers>,
}

impl ShellView {
    pub fn new(id: u64, title: String, handle: Handle) -> Self {
        let (rows, cols) = (Parser::DEFAULT_ROWS, Parser::DEFAULT_COLS);
        let parser = Parser::new_with_callbacks(rows, cols, SCROLLBACK, Answers::default());
        ShellView { id, title, status: Some("Connecting…".into()), handle, parser }
    }

    /// Takes output or a status. The end of the shell is for the caller.
    pub fn on_event(&mut self, event: ShellEvent) {
        match event {
            ShellEvent::Status(s) => self.status = Some(s),
            ShellEvent::Output(bytes) => {
                self.status = None;
                self.parser.process(&bytes);
                let answers = std::mem::take(&mut self.parser.callbacks_mut().0);
                self.send(answers);
            }
            ShellEvent::Ended(_) => {}
        }
    }

    fn send(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.handle.input.send(bytes);
        }
    }

    pub fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::SHIFT) {
            let page = usize::from(self.parser.screen().size().0.get()).saturating_sub(1);
            match key.code {
                KeyCode::PageUp => return self.scroll(page as isize),
                KeyCode::PageDown => return self.scroll(-(page as isize)),
                _ => {}
            }
        }
        self.parser.screen_mut().set_scrollback(0);
        self.send(encode(key, self.parser.screen().application_cursor()));
    }

    pub fn on_paste(&mut self, text: &str) {
        // An escape in pasted text could end the paste early and run the rest.
        let text = text.replace('\x1b', "").replace("\r\n", "\r").replace('\n', "\r");
        self.parser.screen_mut().set_scrollback(0);
        self.send(match self.parser.screen().bracketed_paste() {
            true => format!("\x1b[200~{text}\x1b[201~").into_bytes(),
            false => text.into_bytes(),
        });
    }

    /// Up is positive. Full-screen programs get arrow keys, since they have no history.
    pub fn wheel(&mut self, lines: isize) {
        if self.parser.screen().alternate_screen() {
            let code = if lines > 0 { KeyCode::Up } else { KeyCode::Down };
            let key = encode(KeyEvent::from(code), self.parser.screen().application_cursor());
            return self.send(key.repeat(lines.unsigned_abs()));
        }
        self.scroll(lines);
    }

    fn scroll(&mut self, lines: isize) {
        let screen = self.parser.screen_mut();
        screen.set_scrollback(screen.scrollback().saturating_add_signed(lines));
    }

    /// Lines above the newest output, when scrolled back.
    pub fn scrolled(&self) -> usize {
        self.parser.screen().scrollback()
    }

    /// Draws it and says where the cursor goes, if it shows.
    pub fn draw(&mut self, buf: &mut Buffer, area: Rect) -> Option<Position> {
        let (rows, cols) = (NonZeroU16::new(area.height)?, NonZeroU16::new(area.width)?);
        if self.parser.screen().size() != (rows, cols) {
            self.parser.set_size(rows, cols);
        }
        self.handle
            .size
            .send_if_modified(|s| std::mem::replace(s, (area.height, area.width)) != (area.height, area.width));
        let screen = self.parser.screen();
        for (y, x) in (0..area.height).flat_map(|y| (0..area.width).map(move |x| (y, x))) {
            let Some(cell) = screen.cell(y, x) else { continue };
            // The second half of a wide character is covered by the first.
            if cell.is_wide_continuation() {
                continue;
            }
            let out = &mut buf[(area.x + x, area.y + y)];
            if cell.has_contents() {
                out.set_symbol(cell.contents());
            }
            let mut style = Style::new().fg(color(cell.fgcolor())).bg(color(cell.bgcolor()));
            for (on, m) in [
                (cell.bold(), Modifier::BOLD),
                (cell.dim(), Modifier::DIM),
                (cell.italic(), Modifier::ITALIC),
                (cell.underline(), Modifier::UNDERLINED),
                (cell.inverse(), Modifier::REVERSED),
            ] {
                if on {
                    style = style.add_modifier(m);
                }
            }
            out.set_style(style);
        }
        let (row, col) = screen.cursor_position();
        let shown = self.status.is_none() && !screen.hide_cursor() && screen.scrollback() == 0;
        shown.then(|| Position::new(area.x + col.min(area.width - 1), area.y + row.min(area.height - 1)))
    }
}

fn color(c: vt100::Color) -> Color {
    match c {
        vt100::Color::Default => Color::Reset,
        vt100::Color::Idx(i) => Color::Indexed(i),
        vt100::Color::Rgb(r, g, b) => Color::Rgb(r, g, b),
    }
}

/// The bytes a terminal sends for a key.
fn encode(key: KeyEvent, application: bool) -> Vec<u8> {
    let has = |m| key.modifiers.contains(m);
    let (shift, alt, ctrl) = (has(KeyModifiers::SHIFT), has(KeyModifiers::ALT), has(KeyModifiers::CONTROL));
    let modifier = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let letter = |c: char| match (modifier, application) {
        (1, true) => format!("\x1bO{c}"),
        (1, false) => format!("\x1b[{c}"),
        _ => format!("\x1b[1;{modifier}{c}"),
    };
    let tilde = |n: u8| if modifier == 1 { format!("\x1b[{n}~") } else { format!("\x1b[{n};{modifier}~") };
    let plain = |s: &str| if alt { format!("\x1b{s}") } else { s.into() };
    let text = match key.code {
        KeyCode::Char(c) if ctrl => {
            let byte = match c.to_ascii_lowercase() {
                c @ 'a'..='z' => c as u8 & 0x1f,
                ' ' | '@' | '2' => 0,
                '[' | '3' => 0x1b,
                // How control keys without a letter are reported to us.
                '\\' | '4' => 0x1c,
                ']' | '5' => 0x1d,
                '^' | '6' => 0x1e,
                '_' | '/' | '7' => 0x1f,
                '?' | '8' => 0x7f,
                _ => return vec![],
            };
            plain(&char::from(byte).to_string())
        }
        KeyCode::Char(c) => plain(&c.to_string()),
        KeyCode::Enter => plain("\r"),
        KeyCode::Backspace => plain(if ctrl { "\x08" } else { "\x7f" }),
        KeyCode::Tab => "\t".into(),
        KeyCode::BackTab => "\x1b[Z".into(),
        KeyCode::Esc => plain("\x1b"),
        KeyCode::Up => letter('A'),
        KeyCode::Down => letter('B'),
        KeyCode::Right => letter('C'),
        KeyCode::Left => letter('D'),
        KeyCode::Home => letter('H'),
        KeyCode::End => letter('F'),
        KeyCode::Insert => tilde(2),
        KeyCode::Delete => tilde(3),
        KeyCode::PageUp => tilde(5),
        KeyCode::PageDown => tilde(6),
        KeyCode::F(n @ 1..=4) if modifier == 1 => format!("\x1bO{}", char::from(b'O' + n)),
        KeyCode::F(n @ 1..=4) => format!("\x1b[1;{modifier}{}", char::from(b'O' + n)),
        KeyCode::F(n @ 5..=12) => tilde([15, 17, 18, 19, 20, 21, 23, 24][n as usize - 5]),
        _ => String::new(),
    };
    text.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{mpsc, watch};

    fn view() -> (ShellView, mpsc::UnboundedReceiver<Vec<u8>>) {
        let (input, rx) = mpsc::unbounded_channel();
        (ShellView::new(1, "t".into(), Handle { input, size: watch::channel((0, 0)).0 }), rx)
    }

    #[test]
    fn keys_become_terminal_bytes() {
        let k = |code, m| encode(KeyEvent::new(code, m), false);
        assert_eq!(k(KeyCode::Char('c'), KeyModifiers::CONTROL), b"\x03");
        assert_eq!(k(KeyCode::Char('5'), KeyModifiers::CONTROL), b"\x1d");
        assert_eq!(k(KeyCode::Char('b'), KeyModifiers::ALT), b"\x1bb");
        assert_eq!(k(KeyCode::Char('ñ'), KeyModifiers::NONE), "ñ".as_bytes());
        assert_eq!(k(KeyCode::Right, KeyModifiers::CONTROL), b"\x1b[1;5C");
        assert_eq!(encode(KeyEvent::from(KeyCode::Up), true), b"\x1bOA");
        assert_eq!(k(KeyCode::F(5), KeyModifiers::NONE), b"\x1b[15~");
        assert_eq!(k(KeyCode::F(1), KeyModifiers::NONE), b"\x1bOP");
    }

    #[test]
    fn draws_output_and_answers_questions() {
        let (mut v, mut sent) = view();
        let area = Rect::new(1, 1, 10, 3);
        let mut buf = Buffer::empty(Rect::new(0, 0, 12, 5));
        assert!(v.draw(&mut buf, area).is_none(), "nothing yet");
        v.on_event(ShellEvent::Output("\x1b[31mhi\x1b[0m 世\x1b[6n".into()));
        assert_eq!(v.draw(&mut buf, area), Some(Position::new(6, 1)));
        assert_eq!((buf[(1, 1)].symbol(), buf[(1, 1)].fg), ("h", Color::Indexed(1)));
        assert_eq!(buf[(4, 1)].symbol(), "世");
        assert_eq!(sent.try_recv().unwrap(), b"\x1b[1;6R");
    }

    #[test]
    fn pasted_text_cannot_escape() {
        let (mut v, mut sent) = view();
        v.on_event(ShellEvent::Output(b"\x1b[?2004h".into()));
        v.on_paste("a\x1b[201~\nrm x");
        assert_eq!(sent.try_recv().unwrap(), b"\x1b[200~a[201~\rrm x\x1b[201~");
    }

    #[test]
    fn scrolls_back_and_typing_returns() {
        let (mut v, _sent) = view();
        for i in 0..100 {
            v.on_event(ShellEvent::Output(format!("line {i}\r\n").into()));
        }
        v.wheel(3);
        assert_eq!(v.scrolled(), 3);
        v.on_key(KeyEvent::from(KeyCode::Char('x')));
        assert_eq!(v.scrolled(), 0);
        // Full-screen programs scroll themselves.
        v.on_event(ShellEvent::Output(b"\x1b[?1049h".into()));
        v.wheel(3);
        assert_eq!(v.scrolled(), 0);
    }
}
