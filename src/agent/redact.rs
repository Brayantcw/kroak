//! Hides what looks like a credential. This is a safety net and can't catch everything.

use regex_lite::Regex;
use std::sync::LazyLock;

const HIDDEN: &str = "<hidden>";

static NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)(pass(word|wd|phrase)?|pwd|secret|token|api_?-?key|access_?-?key|private_?-?key|credential|auth)s?$",
    )
    .unwrap()
});

static VALUES: LazyLock<[(Regex, &str); 5]> = LazyLock::new(|| {
    let r = |s| Regex::new(s).unwrap();
    [
        // user:password@host
        (r(r"(://[^/\s:@]*:)[^/\s@]+@"), "$1<hidden>@"),
        (r(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}"), "$1 <hidden>"),
        // JSON web tokens, and keys of well-known services
        (r(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.?[A-Za-z0-9_-]*"), HIDDEN),
        (
            r(r"\b(AKIA[0-9A-Z]{16}|gh[pousr]_[A-Za-z0-9]{20,}|sk-[A-Za-z0-9_-]{20,}|xox[abp]-[A-Za-z0-9-]{10,})"),
            HIDDEN,
        ),
        // password=…, "api_key": "…"
        (
            r(
                r#"(?i)((?:pass(?:word|wd|phrase)?|pwd|secret|token|api[_-]?key|access[_-]?key|private[_-]?key|credentials?)["']?\s*[=:]\s*)("[^"]*"|'[^']*'|[^\s,;&}"']+)"#,
            ),
            "$1<hidden>",
        ),
    ]
});

pub fn line(text: &str) -> String {
    VALUES.iter().fold(text.to_string(), |t, (re, to)| re.replace_all(&t, *to).into_owned())
}

/// The value of a setting, such as an environment variable.
pub fn value(name: &str, value: &str) -> String {
    if NAME.is_match(name) && !value.is_empty() { HIDDEN.into() } else { line(value) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_hidden() {
        for (text, secret) in [
            ("connecting to postgres://app:hunter2@db:5432/shop", "hunter2"),
            ("login failed password=hunter2 for app", "hunter2"),
            (r#"{"user":"a","api_key":"hunter2","x":1}"#, "hunter2"),
            ("Authorization: Bearer abcdefgh12345678", "abcdefgh"),
            ("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc-DEF", "eyJzdWIi"),
            ("key AKIAABCDEFGHIJKLMNOP used", "AKIAABCD"),
        ] {
            let safe = line(text);
            assert!(!safe.contains(secret) && safe.contains(HIDDEN), "{safe}");
        }
        assert_eq!(value("DB_PASSWORD", "x"), HIDDEN);
        assert_eq!(value("GITHUB_TOKEN", "x"), HIDDEN);
    }

    #[test]
    fn useful_text_survives() {
        for text in ["required variable DATABASE_URL is not set", "GET /tokens 200 in 3ms", "http://api:8080/health"] {
            assert_eq!(line(text), text);
        }
        assert_eq!(value("CACHE_HOST", "redis"), "redis");
    }
}
