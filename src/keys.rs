//! Which key does what. The rest of the app only knows the default keys: a
//! pressed key is translated to the default one of the action it is bound to.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::fmt;

/// Where an action works, as a set of pages.
type Pages = u8;
pub const TABLE: Pages = 1;
pub const NODES: Pages = 2;
pub const SERVICES: Pages = 4;
pub const DOC: Pages = 8;
pub const LOGS: Pages = 16;
pub const SHELL: Pages = 32;
const LISTS: Pages = TABLE | NODES | SERVICES;
const ALL: Pages = LISTS | DOC | LOGS;

/// What must be selected, for keys that mean different things on different objects.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Row {
    Any,
    Scalable,
    HasShell,
}

pub struct Action {
    pub id: &'static str,
    pages: Pages,
    row: Row,
    default: Key,
    pub does: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Key {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
}

const fn key(c: char) -> Key {
    Key { code: KeyCode::Char(c), ctrl: false, alt: false }
}

const fn ctrl(c: char) -> Key {
    Key { code: KeyCode::Char(c), ctrl: true, alt: false }
}

const fn action(id: &'static str, pages: Pages, default: Key, does: &'static str) -> Action {
    Action { id, pages, row: Row::Any, default, does }
}

pub const ACTIONS: &[Action] = &[
    action("command", ALL, key(':'), "go to a resource or view"),
    action("filter", ALL, key('/'), "filter or search"),
    action("help", ALL, key('?'), "show all keys"),
    action("back", ALL, key('q'), "go back (esc always works too)"),
    action("down", ALL, key('j'), "one line down (arrows always work too)"),
    action("up", ALL, key('k'), "one line up"),
    action("page-down", ALL, ctrl('f'), "one screen down"),
    action("page-up", ALL, ctrl('b'), "one screen up"),
    action("top", ALL, key('g'), "first line"),
    action("bottom", ALL, key('G'), "last line"),
    action("reload", LISTS | DOC, ctrl('r'), "load again"),
    action("all-namespaces", TABLE | SERVICES, key('0'), "show all namespaces"),
    action("logs", TABLE | SERVICES, key('l'), "logs"),
    action("previous-logs", TABLE, key('p'), "logs of the previous run"),
    action("describe", LISTS, key('d'), "describe"),
    action("yaml", LISTS, key('y'), "YAML"),
    action("edit", LISTS | DOC, key('e'), "edit"),
    Action { row: Row::HasShell, ..action("shell", TABLE | NODES, key('s'), "shell in a pod or on a node") },
    Action { row: Row::Scalable, ..action("scale", TABLE, key('s'), "scale a workload") },
    action("restart", TABLE, key('r'), "restart a workload"),
    action("port-forward", LISTS, key('F'), "forward a port"),
    action("port-forwards", LISTS, key('f'), "list port-forwards"),
    action("related", LISTS, key('J'), "everything related"),
    action("delete", TABLE, ctrl('d'), "delete, or stop a port-forward"),
    action("more-columns", TABLE, ctrl('w'), "show more or fewer columns"),
    action("sort-previous", TABLE, key('<'), "sort by the previous column"),
    action("sort-next", TABLE, key('>'), "sort by the next column"),
    action("sort-name", TABLE, key('N'), "sort by name"),
    action("sort-age", TABLE, key('A'), "sort by age"),
    action("sort-namespace", TABLE, key('P'), "sort by namespace"),
    action("sort-status", TABLE, key('S'), "sort by status"),
    action("sort-ready", TABLE, key('R'), "sort by ready"),
    action("sort-restarts", TABLE, key('T'), "sort by restarts"),
    action("sort-cpu", TABLE, key('C'), "sort by CPU"),
    action("sort-memory", TABLE, key('M'), "sort by memory"),
    action("sort-node", TABLE, key('O'), "sort by node"),
    action("sort-ip", TABLE, key('I'), "sort by IP"),
    action("nodes-by-cpu", NODES, key('c'), "node views: by CPU"),
    action("nodes-by-memory", NODES, key('m'), "node views: by memory"),
    action("nodes-by-pods", NODES, key('p'), "node views: by pods"),
    action("nodes-requested", NODES, key('r'), "node views: requested or used"),
    action("nodes-fullest", NODES, key('w'), "node views: fullest first or by name"),
    action("log-follow", LOGS, key('s'), "logs: follow or pause"),
    action("log-wrap", LOGS, key('w'), "logs: wrap long lines"),
    action("log-times", LOGS, key('t'), "logs: show times"),
    action("log-previous", LOGS, key('p'), "logs: previous or current run"),
    action("next-match", DOC, key('n'), "next search match"),
    action("previous-match", DOC, key('N'), "previous search match"),
    action("managed-fields", DOC, key('m'), "YAML: show managed fields"),
    action("reveal", DOC, key('x'), "YAML: show secret values"),
    action("leave-shell", SHELL, ctrl('q'), "leave a shell"),
];

pub fn find(id: &str) -> Option<usize> {
    ACTIONS.iter().position(|a| a.id == id)
}

/// Both could be meant by the same key press.
fn overlap(a: &Action, b: &Action) -> bool {
    a.pages & b.pages != 0 && (a.row == Row::Any || b.row == Row::Any || a.row == b.row)
}

impl Key {
    pub fn from_event(e: KeyEvent) -> Key {
        let (ctrl, alt) = (e.modifiers.contains(KeyModifiers::CONTROL), e.modifiers.contains(KeyModifiers::ALT));
        let code = match e.code {
            // How terminals report control keys without a letter.
            KeyCode::Char(c @ '4'..='7') if ctrl => KeyCode::Char(['\\', ']', '^', '_'][c as usize - '4' as usize]),
            KeyCode::Char(c) if ctrl => KeyCode::Char(c.to_ascii_lowercase()),
            KeyCode::Char(c) if e.modifiers.contains(KeyModifiers::SHIFT) && c.is_ascii() => {
                KeyCode::Char(c.to_ascii_uppercase())
            }
            code => code,
        };
        Key { code, ctrl, alt }
    }

    pub fn parse(text: &str) -> Result<Key, String> {
        let (mut ctrl, mut alt, mut shift) = (false, false, false);
        let mut rest = text.trim();
        loop {
            let lower = rest.to_lowercase();
            // Only a prefix if a key follows, so that "+" and "ctrl++" work.
            let strip = |names: &[&str]| {
                names.iter().find(|n| lower.starts_with(**n) && lower.len() > n.len()).map(|n| n.len())
            };
            if let Some(n) = strip(&["ctrl+", "ctrl-", "control+"]) {
                (ctrl, rest) = (true, &rest[n..]);
            } else if let Some(n) = strip(&["alt+", "alt-", "option+"]) {
                (alt, rest) = (true, &rest[n..]);
            } else if let Some(n) = strip(&["shift+", "shift-"]) {
                (shift, rest) = (true, &rest[n..]);
            } else {
                break;
            }
        }
        let mut chars = rest.chars();
        let code = match (chars.next(), chars.next()) {
            (Some(c), None) if ctrl => KeyCode::Char(c.to_ascii_lowercase()),
            (Some(c), None) if shift => KeyCode::Char(c.to_ascii_uppercase()),
            (Some(c), None) => KeyCode::Char(c),
            _ => match rest.to_lowercase().as_str() {
                "space" => KeyCode::Char(' '),
                "tab" => KeyCode::Tab,
                "backspace" => KeyCode::Backspace,
                "delete" => KeyCode::Delete,
                "insert" => KeyCode::Insert,
                name => match name.strip_prefix('f').and_then(|n| n.parse().ok()) {
                    Some(n @ 1..=12) => KeyCode::F(n),
                    _ => return Err(format!("'{text}' is not a key")),
                },
            },
        };
        let key = Key { code, ctrl, alt };
        key.check().map(|()| key)
    }

    /// Some keys always do the same, so that nobody gets stuck.
    pub fn check(&self) -> Result<(), String> {
        let fixed = matches!(
            self.code,
            KeyCode::Esc | KeyCode::Enter | KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right
        );
        let named = matches!(
            self.code,
            KeyCode::Char(_)
                | KeyCode::Tab
                | KeyCode::Backspace
                | KeyCode::Delete
                | KeyCode::Insert
                | KeyCode::F(1..=12)
        );
        match fixed || *self == ctrl('c') || !named {
            true => Err("that key can't be changed".into()),
            false => Ok(()),
        }
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(if self.ctrl { "ctrl+" } else { "" })?;
        f.write_str(if self.alt { "alt+" } else { "" })?;
        match self.code {
            KeyCode::Char(' ') => f.write_str("space"),
            KeyCode::Char(c) if c.is_ascii_uppercase() => write!(f, "shift+{}", c.to_ascii_lowercase()),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::F(n) => write!(f, "f{n}"),
            code => write!(f, "{}", format!("{code:?}").to_lowercase()),
        }
    }
}

/// The keys of every action, in the order of `ACTIONS`.
#[derive(Clone, PartialEq, Debug)]
pub struct Keymap(Vec<Vec<Key>>);

impl Default for Keymap {
    fn default() -> Self {
        Keymap(ACTIONS.iter().map(|a| vec![a.default]).collect())
    }
}

impl Keymap {
    /// The defaults with some changes. Changes that clash are left out and
    /// listed: the action, the other one, and the key both want.
    pub fn with(changes: &[(usize, Vec<Key>)]) -> (Self, Vec<(usize, usize, Key)>) {
        let mut map = Self::default();
        for (i, keys) in changes {
            map.0[*i] = keys.clone();
        }
        let mut clashes = vec![];
        while let Some(clash) = map.clash() {
            map.0[clash.0] = vec![ACTIONS[clash.0].default];
            clashes.push(clash);
        }
        (map, clashes)
    }

    /// A changed action whose key also means something else on the same page.
    fn clash(&self) -> Option<(usize, usize, Key)> {
        let changed = (0..ACTIONS.len()).rev().filter(|i| self.is_changed(*i));
        changed.into_iter().find_map(|i| {
            let shared = |j: usize| self.0[i].iter().find(|k| self.0[j].contains(k)).copied();
            let mut others = (0..ACTIONS.len()).filter(|j| *j != i && overlap(&ACTIONS[i], &ACTIONS[*j]));
            others.find_map(|j| shared(j).map(|k| (i, j, k)))
        })
    }

    pub fn is_changed(&self, i: usize) -> bool {
        self.0[i] != [ACTIONS[i].default]
    }

    /// The key the app should act on. `None` if this one does nothing here.
    pub fn translate(&self, pressed: Key, page: Pages, row: Row) -> Option<Key> {
        let here = |a: &Action| a.pages & page != 0 && (a.row == Row::Any || a.row == row);
        let mut active = ACTIONS.iter().zip(&self.0).filter(|(a, _)| here(a));
        if let Some((a, _)) = active.clone().find(|(_, keys)| keys.contains(&pressed)) {
            return Some(a.default);
        }
        // Its action moved to another key.
        (!active.any(|(a, _)| a.default == pressed)).then_some(pressed)
    }

    pub fn leaves_shell(&self, pressed: Key) -> bool {
        let keys = &self.0[find("leave-shell").expect("it is in the list")];
        // Someone who unset it must still get out.
        keys.contains(&pressed) || keys.is_empty() && pressed == ctrl('q')
    }

    pub fn keys(&self, i: usize) -> String {
        self.0[i].iter().map(Key::to_string).collect::<Vec<_>>().join(", ")
    }

    pub fn default_key(i: usize) -> Key {
        ACTIONS[i].default
    }

    /// Fills in the keys of actions, as in `{logs} {yaml}`. `None` if one has no key.
    pub fn text(&self, template: &str) -> Option<String> {
        let mut out = String::new();
        let mut rest = template;
        while let Some((before, after)) = rest.split_once('{') {
            let (id, after) = after.split_once('}')?;
            out.push_str(before);
            out.push_str(&self.0[find(id)?].first()?.to_string());
            rest = after;
        }
        Some(out + rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(id: &str, key: &str) -> (usize, Vec<Key>) {
        (find(id).unwrap(), vec![Key::parse(key).unwrap()])
    }

    #[test]
    fn keys_read_back_as_written() {
        for text in
            ["a", "shift+a", "ctrl+d", "alt+x", "f5", "space", "tab", "+", "ctrl++", "?", "ctrl+]", "ñ", "delete"]
        {
            assert_eq!(Key::parse(text).unwrap().to_string(), text);
        }
        assert_eq!(Key::parse("J"), Key::parse("shift+j"));
        assert_eq!(Key::parse("Ctrl-D"), Key::parse("ctrl+d"));
        for bad in ["", "esc", "enter", "up", "ctrl+c", "f13", "nope"] {
            assert!(Key::parse(bad).is_err(), "{bad}");
        }
        for a in ACTIONS {
            assert_eq!(Key::parse(&a.default.to_string()), Ok(a.default), "{}", a.id);
        }
    }

    #[test]
    fn defaults_do_not_clash() {
        for (i, a) in ACTIONS.iter().enumerate() {
            for b in &ACTIONS[i + 1..] {
                assert!(a.id != b.id && !(overlap(a, b) && a.default == b.default), "{} {}", a.id, b.id);
            }
        }
    }

    #[test]
    fn moved_keys_move_and_the_old_ones_stop() {
        let (map, problems) = Keymap::with(&[change("shell", "t")]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(map.translate(key('t'), TABLE, Row::HasShell), Some(key('s')));
        assert_eq!(map.translate(key('s'), TABLE, Row::HasShell), None);
        // Scaling shares the default key, and stays where it was.
        assert_eq!(map.translate(key('s'), TABLE, Row::Scalable), Some(key('s')));
        assert_eq!(map.translate(key('t'), TABLE, Row::Scalable), Some(key('t')));
        assert_eq!(map.translate(key('t'), LOGS, Row::Any), Some(key('t')));
        assert_eq!(map.text("{shell} {related}").unwrap(), "t shift+j");
    }

    #[test]
    fn swapping_works_and_clashes_are_reported() {
        let (map, problems) = Keymap::with(&[change("describe", "y"), change("yaml", "d")]);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(map.translate(key('y'), TABLE, Row::Any), Some(key('d')));
        let (map, problems) = Keymap::with(&[change("describe", "l")]);
        assert_eq!(problems, [(find("describe").unwrap(), find("logs").unwrap(), key('l'))]);
        assert_eq!(map, Keymap::default());
    }
}
