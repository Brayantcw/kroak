//! The brand's look. Every colour has one job, and a symbol always sits beside
//! a status colour, so status reads without colour too.
//!
//! The interface uses the 16 named colours, which follow the user's terminal
//! theme. Only the frog uses exact ones.

use crate::store::Health;
use ratatui::{buffer::Buffer, layout::Rect, style::Color};
use std::{io::IsTerminal, sync::LazyLock};

pub const NAME: &str = "kroak";
pub const TAGLINE: &str = "A friendly Rust CLI for Kubernetes.";

/// Success, running, the prompt.
pub const FROG: Color = Color::Green;
/// Warnings, pending.
pub const FIREFLY: Color = Color::Yellow;
/// Errors, crashes.
pub const CORAL: Color = Color::Red;
/// Names, links, info.
pub const WATER: Color = Color::Cyan;
// Hints, ages and table headers are the default colour, dimmed. Other text has no colour at all.

/// <https://no-color.org>
pub static COLOR: LazyLock<bool> = LazyLock::new(|| std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty()));

/// Symbol and colour for a status.
pub fn status(h: Health) -> (&'static str, Color) {
    match h {
        Health::Normal => ("", Color::Reset),
        Health::Good => ("✓ ", FROG),
        Health::Warn => ("! ", FIREFLY),
        Health::Bad => ("✕ ", CORAL),
        Health::Done => ("✓ ", Color::Reset),
    }
}

/// Removes every colour, keeping bold, dim and reverse.
pub fn strip(buf: &mut Buffer) {
    for cell in &mut buf.content {
        cell.fg = Color::Reset;
        cell.bg = Color::Reset;
    }
}

/// Pixel art, one letter per pixel. Two rows of pixels fit in one row of text.
pub struct Sprite(&'static [&'static str]);

pub const READY: Sprite = Sprite(&[
    "...kkkk....kkkk...",
    "..klllgk..kglllk..",
    ".klwwwwgkkgwwwwlk.",
    ".kgwwkwgkkgwwkwgk.",
    ".kgwkkwggggwkkwgk.",
    ".kgwwwwggggwwwwgk.",
    "kggggggggggggggggk",
    "kgccggggggggggccgk",
    "kgcckggggggggkccgk",
    "kggggkkkkkkkkggggk",
    ".kdggggggggggggdk.",
    "..kddggggggggddk..",
    ".kkggbbbbbbbbggkk.",
    "kggkgbbbbbbbbgkggk",
    "kgggkgbbbbbbgkgggk",
    "kgggkdgbbbbgdkgggk",
    ".kdggkddddddkggdk.",
    "kggkggkkkkkkggkggk",
    "kkkkkkk....kkkkkkk",
]);

/// Faces only: they leave room for the message.
pub const WAITING: Sprite = Sprite(&[
    "...kkkk....kkkk...",
    "..klllgk..kglllk..",
    ".klgggggkkggggglk.",
    ".kggggggkkggggggk.",
    ".kkkkkkggggkkkkkk.",
    ".kgwkkwggggwkkwgk.",
    "kggggggggggggggggk",
    "kgccggggggggggccgk",
    "kgccggggggggggccgk",
    "kgggggkkkkkkgggggk",
    ".kdggggggggggggdk.",
    "..kkkkkkkkkkkkkk..",
]);

pub const CRASHED: Sprite = Sprite(&[
    "...kkkk....kkkk...",
    "..klllgk..kglllk..",
    ".klkggkgkkgkggklk.",
    ".kggkkggkkggkkggk.",
    ".kggkkggggggkkggk.",
    ".kgkggkggggkggkgk.",
    "kggggggggggggggggk",
    "kgccggggggggggccgk",
    "kgccggkkkkkkggccgk",
    "kggggkggggggkggggk",
    ".kdggggggggggggdk.",
    "..kkkkkkkkkkkkkk..",
]);

/// The exact brand colour of a pixel, or the nearest of the 256 where that is all the terminal has.
fn pixel(c: u8, exact: bool) -> Option<Color> {
    let (rgb, index) = match c {
        b'k' => (0x10271D, 234),
        b'l' => (0xA5E887, 156),
        b'g' => (0x6CCB5F, 77),
        b'd' => (0x3F9A4B, 71),
        b'w' => (0xFFFFFF, 231),
        b'c' => (0xFF8A75, 209),
        b'b' => (0xEEF6D8, 230),
        _ => return None,
    };
    Some(if exact { Color::from_u32(rgb) } else { Color::Indexed(index) })
}

impl Sprite {
    pub const WIDTH: u16 = 18;

    pub fn height(&self) -> u16 {
        self.0.len().div_ceil(2) as u16
    }

    /// Each text row as (character, foreground, background).
    fn cells(&self) -> impl Iterator<Item = Vec<(char, Color, Color)>> {
        static EXACT: LazyLock<bool> =
            LazyLock::new(|| matches!(std::env::var("COLORTERM").as_deref(), Ok("truecolor" | "24bit")));
        self.0.chunks(2).map(|rows| {
            let at = |row: usize, x: usize| rows.get(row).and_then(|r| pixel(r.as_bytes()[x], *EXACT));
            (0..Self::WIDTH as usize)
                .map(|x| match (at(0, x), at(1, x)) {
                    (None, None) => (' ', Color::Reset, Color::Reset),
                    (Some(top), None) => ('▀', top, Color::Reset),
                    (None, Some(bottom)) => ('▄', bottom, Color::Reset),
                    (Some(top), Some(bottom)) => ('▀', top, bottom),
                })
                .collect()
        })
    }

    pub fn draw(&self, buf: &mut Buffer, area: Rect) {
        for (row, y) in self.cells().zip(area.top()..area.bottom()) {
            for ((ch, fg, bg), x) in row.into_iter().zip(area.left()..area.right()) {
                buf[(x, y)].set_char(ch).set_fg(fg).set_bg(bg);
            }
        }
    }
}

/// `--version`: the frog for people, one plain line for pipes, CI and NO_COLOR.
pub fn print_version() {
    use crossterm::style::{Color as C, ResetColor, SetBackgroundColor, SetForegroundColor};
    let ansi = |c| match c {
        Color::Rgb(r, g, b) => C::Rgb { r, g, b },
        Color::Indexed(i) => C::AnsiValue(i),
        _ => C::Reset,
    };
    let version = format!("{NAME} {}", env!("CARGO_PKG_VERSION"));
    if !*COLOR || !std::io::stdout().is_terminal() || std::env::var_os("CI").is_some() {
        return println!("{version}");
    }
    println!();
    for (i, row) in READY.cells().enumerate() {
        let art: String = (row.into_iter())
            .map(|(ch, fg, bg)| format!("{}{}{ch}", SetForegroundColor(ansi(fg)), SetBackgroundColor(ansi(bg))))
            .collect();
        let text = match i {
            4 => version.as_str(),
            5 => TAGLINE,
            _ => "",
        };
        println!("  {art}{ResetColor}   {text}");
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sprites_are_well_formed() {
        for s in [READY, WAITING, CRASHED] {
            for row in s.0 {
                assert_eq!(row.len(), Sprite::WIDTH as usize, "{row}");
                assert!(row.bytes().all(|c| c == b'.' || pixel(c, true).is_some()), "{row}");
            }
        }
    }
}
