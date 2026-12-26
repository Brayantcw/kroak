//! The settings file. It is only written when a key is changed inside the app,
//! one line at a time, so comments and order survive.

use crate::{
    keys::{ACTIONS, Key, Keymap, find},
    yaml,
};
use serde_json::Value;
use std::path::{Path, PathBuf};

const TEMPLATE: &str = "\
# kroak settings. Everything here is optional.

# Select text with the mouse to copy it. Set to false to leave the mouse to your terminal.
copy-on-select: true

# The temporary pod for shells on nodes.
node-shell:
  image: busybox:1.37
  namespace: default

# Your own keys. :keys in kroak lists every name.
#   one key:    shell: x
#   more keys:  down: [j, ctrl+n]
#   none:       delete: []
# Also possible: shift+x, ctrl+x, alt+x, f1 to f12, space, tab, delete.
keys:
";

#[derive(Clone, PartialEq, Debug)]
pub struct Config {
    pub keys: Keymap,
    changes: Vec<(usize, Vec<Key>)>,
    pub copy_on_select: bool,
    pub node_image: String,
    pub node_namespace: String,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            keys: Keymap::default(),
            changes: vec![],
            copy_on_select: true,
            node_image: "busybox:1.37".into(),
            node_namespace: "default".into(),
        }
    }
}

pub fn path() -> Option<PathBuf> {
    let dir = |name| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
    let base = dir("XDG_CONFIG_HOME").or_else(|| Some(dir("HOME")?.join(".config")))?;
    Some(base.join("kroak").join("config.yaml"))
}

/// The settings, and what is wrong with the file. Whatever can be used, is.
pub fn load(path: &Path) -> (Config, Vec<String>) {
    match std::fs::read_to_string(path) {
        Ok(text) => read(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Config::default(), vec![]),
        Err(e) => (Config::default(), vec![e.to_string()]),
    }
}

/// Makes sure there is a file to edit.
pub fn create(path: &Path) -> std::io::Result<()> {
    if path.exists() {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, TEMPLATE)
}

fn read(text: &str) -> (Config, Vec<String>) {
    let mut config = Config::default();
    let mut problems = vec![];
    // Nothing but comments is fine too.
    if text.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with('#')) {
        return (config, problems);
    }
    let settings = match yaml::parse(text) {
        Ok(Value::Object(o)) => o,
        Ok(_) => return (config, vec!["it should be a list of settings, like 'keys:'".into()]),
        Err(e) => return (config, vec![e.to_string().lines().next().unwrap_or_default().into()]),
    };
    for (name, value) in settings {
        match (name.as_str(), value) {
            (_, Value::Null) => {}
            ("copy-on-select", Value::Bool(on)) => config.copy_on_select = on,
            ("node-shell", Value::Object(o)) => {
                for (name, value) in o {
                    match (name.as_str(), value) {
                        ("image", Value::String(s)) => config.node_image = s,
                        ("namespace", Value::String(s)) => config.node_namespace = s,
                        _ => problems.push(format!("node-shell: {name} is not a setting, or has a wrong value")),
                    }
                }
            }
            ("keys", Value::Object(keys)) => {
                for (id, value) in keys {
                    match (find(&id), read_keys(&value)) {
                        (None, _) => problems.push(format!("there is no action called {id}, see :keys")),
                        (_, Err(e)) => problems.push(format!("{id}: {e}")),
                        (Some(i), Ok(keys)) => config.changes.push((i, keys)),
                    }
                }
            }
            _ => problems.push(format!("{name} is not a setting, or has a wrong value")),
        }
    }
    let (keys, clashes) = Keymap::with(&config.changes);
    config.keys = keys;
    problems.extend(clashes.into_iter().map(|(changed, other, key)| {
        format!("{key} is already used by {}, so {} keeps its default", ACTIONS[other].id, ACTIONS[changed].id)
    }));
    (config, problems)
}

fn read_keys(value: &Value) -> Result<Vec<Key>, String> {
    match value {
        Value::String(s) => Ok(vec![Key::parse(s)?]),
        Value::Number(n) => Ok(vec![Key::parse(&n.to_string())?]),
        Value::Array(all) => all.iter().map(read_keys).collect::<Result<Vec<_>, _>>().map(|k| k.concat()),
        _ => Err("needs a key, like x or ctrl+x".into()),
    }
}

/// Binds an action to one key in the file, or back to its default.
pub fn save_key(path: &Path, action: usize, key: Option<Key>) -> Result<Config, String> {
    let key = key.filter(|k| *k != Keymap::default_key(action));
    if let Some(key) = &key {
        key.check()?;
    }
    create(path).map_err(|e| format!("can't create {}: {e}", path.display()))?;
    let text = std::fs::read_to_string(path).map_err(|e| format!("can't read {}: {e}", path.display()))?;
    let (text, config) = change(&text, action, key)?;
    std::fs::write(path, text).map_err(|e| format!("can't write {}: {e}", path.display()))?;
    Ok(config)
}

fn change(text: &str, action: usize, key: Option<Key>) -> Result<(String, Config), String> {
    let (before, problems) = read(text);
    if let Some(p) = problems.first() {
        return Err(format!("fix the config file first: {p}"));
    }
    let mut want: Vec<_> = before.changes.iter().filter(|(i, _)| *i != action).cloned().collect();
    want.extend(key.map(|k| (action, vec![k])));
    let (keys, clashes) = Keymap::with(&want);
    if let Some((changed, other, key)) = clashes.first() {
        let user = ACTIONS[if *changed == action { *other } else { *changed }].id;
        return Err(format!("{key} is already used by {user}; change that one first"));
    }

    let id = ACTIONS[action].id;
    let line = key.map(|k| format!("{id}: {}", Value::from(k.to_string())));
    let mut lines: Vec<String> = text.lines().map(String::from).collect();
    let is_entry = |l: &str| !l.trim().is_empty() && !l.trim_start().starts_with('#');
    match lines.iter().position(|l| l.starts_with("keys:")) {
        None => lines.extend(line.map(|l| ["keys:".into(), format!("  {l}")]).into_iter().flatten()),
        Some(top) => {
            let inside = |l: &String| !is_entry(l) || l.starts_with([' ', '\t']);
            let end = top + 1 + lines[top + 1..].iter().take_while(|l| inside(l)).count();
            let entries = || (top + 1..end).filter(|i| is_entry(&lines[*i]));
            let indent = entries().next().map_or("  ".into(), |i| {
                let l = &lines[i];
                l[..l.len() - l.trim_start().len()].to_string()
            });
            let old = entries().find(|i| lines[*i].trim_start().split(':').next() == Some(id));
            match (old, line) {
                (Some(i), Some(l)) => lines[i] = format!("{indent}{l}"),
                (Some(i), None) => drop(lines.remove(i)),
                (None, Some(l)) => lines.insert(top + 1, format!("{indent}{l}")),
                (None, None) => {}
            }
        }
    }
    let text = lines.join("\n") + "\n";
    // Some valid files are written in ways this can't change, so make sure it worked.
    let (after, problems) = read(&text);
    if !problems.is_empty()
        || (Config { keys, changes: vec![], ..before }) != (Config { changes: vec![], ..after.clone() })
    {
        return Err(format!("can't change {id} automatically; edit the config file instead"));
    }
    Ok((text, after))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(id: &str) -> usize {
        find(id).unwrap()
    }

    fn k(text: &str) -> Option<Key> {
        Some(Key::parse(text).unwrap())
    }

    #[test]
    fn template_is_the_default() {
        assert_eq!(read(TEMPLATE), (Config::default(), vec![]));
        assert_eq!(read("# nothing\n"), (Config::default(), vec![]));
    }

    #[test]
    fn reads_what_it_can() {
        let (c, problems) =
            read("keys:\n  shell: x\n  top: 1\n  down: [j, ctrl+n]\n  delete: []\n  nope: a\n  up: esc\ncolor: red\n");
        assert_eq!(c.keys.keys(at("shell")), "x");
        assert_eq!(c.keys.keys(at("top")), "1");
        assert_eq!(c.keys.keys(at("down")), "j, ctrl+n");
        assert_eq!(c.keys.keys(at("delete")), "");
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(read("keys: [").1.len(), 1);
    }

    #[test]
    fn changes_keep_comments() {
        let (text, c) = change(TEMPLATE, at("shell"), k("x")).unwrap();
        assert_eq!(text, format!("{TEMPLATE}  shell: \"x\"\n"));
        assert_eq!(c.keys.keys(at("shell")), "x");
        let mine = "keys:\n    # mine\n    shell: x # because\n\n    logs: ctrl+l\ncopy-on-select: false\n";
        assert!(change(mine, at("shell"), k(":")).is_err());
        let (text, _) = change(mine, at("shell"), k("z")).unwrap();
        assert_eq!(text, "keys:\n    # mine\n    shell: \"z\"\n\n    logs: ctrl+l\ncopy-on-select: false\n");
        let (text, c) = change(&text, at("logs"), None).unwrap();
        assert_eq!(text, "keys:\n    # mine\n    shell: \"z\"\n\ncopy-on-select: false\n");
        assert!(!c.copy_on_select);
    }

    #[test]
    fn refuses_what_it_cannot_change() {
        for text in ["keys: {shell: x}\n", "keys:\n  shell:\n    - x\n    - z\n", "keys: [\n"] {
            assert!(change(text, at("shell"), k("t")).is_err(), "{text}");
        }
        let e = change("", at("describe"), k("l")).unwrap_err();
        assert_eq!(e, "l is already used by logs; change that one first");
    }
}
