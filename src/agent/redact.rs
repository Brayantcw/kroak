//! Makes text from the cluster safe to pass on: without credentials, as far as they can be
//! recognised, and without characters that hide or reorder what is shown.

use regex_lite::{Captures, Regex};
use std::sync::LazyLock;

const HIDDEN: &str = "<hidden>";
/// Longer texts are cut after this many characters.
const MAX_TEXT: usize = 400;

fn regex(s: &str) -> Regex {
    Regex::new(s).unwrap()
}

/// Names of settings that hold a credential.
static NAME: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)password|passwd|passphrase|passcode|pwd|secret|token|credential|authorization|cookie|connection_?string|(api|access|private|account|auth|signing|encryption|master|shared)[_-]?key|(^|[_.-])(pass|pw|pat|dsn|salt|jwt|[a-z0-9]+[_-]key)([_.-]?[0-9]+)?$",
    )
});
/// Only for variables: in a sentence, "auth: failed" says something else.
static AUTH: LazyLock<Regex> = LazyLock::new(|| regex(r"(?i)(^|_)auth(_|$)"));
/// They describe a credential, and don't hold it.
static ABOUT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)(file|path|dir|name|url|uri|host|port|enabled|mode|type|ttl|expiry|expiration|seconds|timeout|issuer|algorithm|endpoint|namespace|version)$",
    )
});

/// `name=`, `"name": "`, or `--name `, up to where the value starts.
static SETTING: LazyLock<Regex> =
    LazyLock::new(|| regex(r#"--([A-Za-z][\w-]*)(?:=|\s+|\\*["'],\s*)|([A-Za-z_][\w.-]*)\\*["']?\s*(?:=>|[=:])\s*"#));

static URL: LazyLock<Regex> = LazyLock::new(|| regex(r"(://[^/\s:@]*:)(\S+)@"));
static PORT: LazyLock<Regex> = LazyLock::new(|| regex(r#"^[0-9]{1,5}([/?#"',;)\]]|$)"#));

static VALUES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    vec![
        (regex(r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY.*?(-----END [A-Z ]*-----|$)"), HIDDEN),
        // The middle of a key, when its first line is not in sight.
        (regex(r"(?m)^\s*[A-Za-z0-9+/]{60,}={0,2}\s*$"), HIDDEN),
        (regex(r"(://)[^/\s:@]{16,}@"), "$1<hidden>@"),
        (regex(r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}"), "$1 <hidden>"),
        // JSON web tokens, and keys of well-known services
        (regex(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.?[A-Za-z0-9_-]*"), HIDDEN),
        (
            regex(
                r"\b(A(KI|SI)A[0-9A-Z]{16}|gh[pousr]_[A-Za-z0-9]{20,}|github_pat_\w{20,}|glpat-[\w-]{16,}|sk-[\w-]{20,}|[srp]k_(live|test)_\w{8,}|npm_\w{20,}|hf_\w{20,}|dckr_pat_[\w-]{16,}|AIza[\w-]{30,}|xox[a-z]-[\w-]{10,}|hvs\.[\w-]{20,}|SG\.[\w-]{16,}\.[\w-]{16,})",
            ),
            HIDDEN,
        ),
        (regex(r"(hooks\.slack\.com/services/)\S+"), "$1<hidden>"),
        // Signed links
        (regex(r"(?i)([?&](?:sig|x-amz-signature|x-amz-credential|x-amz-security-token)=)[^&\s]+"), "$1<hidden>"),
        (regex(r"(\b(?:mysql|mariadb)[\w-]*\b[^\n]*?\s-p)[^\s-]\S*"), "$1<hidden>"),
        (regex(r"(\bsshpass\s+-p\s*|\bredis-cli\b[^\n]*?\s-a\s+|\bcurl\b[^\n]*?\s(?:-u|--user)\s*)\S+"), "$1<hidden>"),
    ]
});

/// Colours and other commands to a terminal.
static ESCAPES: LazyLock<Regex> =
    LazyLock::new(|| regex(r"\x1b\[[0-?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)?|\x1b"));

/// Without what a reader can't see, or would see in the wrong order.
fn visible(text: &str) -> String {
    let hidden = |c: char| {
        c.is_control() && c != '\n' && c != '\t'
            || matches!(c, '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}'
                | '\u{feff}' | '\u{e0000}'..='\u{e007f}')
    };
    ESCAPES.replace_all(text, "").replace(hidden, "")
}

fn is_secret(name: &str) -> bool {
    let Some(m) = NAME.find(name) else { return false };
    // `token-service` is a workload, `x-auth-token` is a token.
    (!name.contains('-') || m.end() == name.len() || NAME.find_iter(name).any(|m| m.end() == name.len()))
        && !ABOUT.is_match(name)
}

/// How much of the text belongs to the value it starts with.
fn value_len(text: &str, whole_line: bool) -> usize {
    let escapes = text.len() - text.trim_start_matches('\\').len();
    if let Some(quote) = text[escapes..].chars().next().filter(|c| matches!(c, '"' | '\'')) {
        let mut before = 0;
        for (i, c) in text.char_indices().skip(escapes + 1) {
            // A quote with more backslashes than the first one is part of the value.
            if c == quote && before <= escapes {
                return i + 1;
            }
            before = if c == '\\' { before + 1 } else { 0 };
        }
        return text.len();
    }
    let end =
        |c: char| if whole_line { matches!(c, '\n' | '"' | '\'') } else { c.is_whitespace() || ";&}\"'".contains(c) };
    text.find(end).unwrap_or(text.len())
}

/// Hides the values of settings with a telling name.
fn settings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    while let Some(m) = SETTING.captures_at(text, done) {
        let all = m.get(0).unwrap();
        let flag = m.get(1).is_some();
        let name = m.get(1).or(m.get(2)).unwrap();
        out.push_str(&text[done..all.end()]);
        done = all.end();
        // `Deployment shop/password: …` is the name of an object.
        let path = !flag && text[..name.start()].ends_with('/') && all.as_str().trim_end().ends_with(':');
        if path || !is_secret(name.as_str()) {
            continue;
        }
        let lower = name.as_str().to_lowercase();
        let len = value_len(&text[done..], lower.ends_with("authorization") || lower.ends_with("cookie"));
        let value = &text[done..done + len];
        let plain = value.trim_matches(['"', '\'', '\\', ',']);
        let known = ["", "true", "false", "null", "none", "nil"].contains(&plain.to_lowercase().as_str())
            // Our own words for where a value comes from.
            || ["<hidden", "<secret", "<configMap", "<configmap", "<field", "<resourceField"].iter().any(|p| plain.starts_with(p))
            // An object, whose own settings are looked at next.
            || value.starts_with(['{', '['])
            // `--password-stdin`, or a flag followed by the next one
            || flag && value.starts_with('-')
            // Language models count them.
            || lower.ends_with("tokens") && plain.chars().all(|c| c.is_ascii_digit());
        if !known {
            out.push_str(HIDDEN);
            done += len;
        }
    }
    out.push_str(&text[done..]);
    out
}

pub fn line(text: &str) -> String {
    let text = visible(text);
    let text = VALUES.iter().fold(text, |t, (re, to)| re.replace_all(&t, *to).into_owned());
    let url = |c: &Captures| if PORT.is_match(&c[2]) { c[0].to_string() } else { format!("{}{HIDDEN}@", &c[1]) };
    settings(&URL.replace_all(&text, url))
}

/// The value of a setting, such as an environment variable.
pub fn value(name: &str, value: &str) -> String {
    let secret = is_secret(&name.replace('-', "_")) || AUTH.is_match(name) && !ABOUT.is_match(name);
    if secret && !value.is_empty() { HIDDEN.into() } else { line(value) }
}

pub fn cut(text: &str) -> String {
    match text.char_indices().nth(MAX_TEXT) {
        Some((i, _)) => format!("{}…", &text[..i]),
        None => text.into(),
    }
}

/// For text of any length. Credentials go first, since half of one is hard to recognise.
pub fn short(text: &str) -> String {
    let end = text.char_indices().nth(20 * MAX_TEXT).map_or(text.len(), |(i, _)| i);
    cut(&line(&text[..end]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credentials_are_hidden() {
        for text in [
            "connecting to postgres://app:HUNTER2@db:5432/shop",
            "amqp://app:HUN/TER2@mq and amqp://app:x@HUNTER2@mq",
            "https://HUNTER2abcdefghijk@sentry.example/1",
            "login failed password=HUNTER2 for app",
            "error: password=HUNTER2",
            "password=abc,HUNTER2",
            r#"password="ab\"HUNTER2" x"#,
            r#"{"user":"a","api_key":"HUNTER2","x":1}"#,
            r#"{"log":"{\"password\":\"HUNTER2\",\"a\":1}"}"#,
            r#"password=\"HUNTER2"#,
            "SECRET_KEY_BASE=HUNTER2",
            "{:db_password => 'HUNTER2'}",
            "mysql --password HUNTER2 ping",
            r#"["--password","HUNTER2"]"#,
            "mysqladmin -uroot -pHUNTER2 ping",
            "redis-cli -h x -a HUNTER2 ping",
            "curl -u admin:HUNTER2 http://x",
            "Authorization: Bearer HUNTER2abcdef",
            "Authorization: token HUNTER2",
            "curl -H 'Authorization: ApiKey a HUNTER2' http://x",
            "Cookie: a=b; session=HUNTER2",
            "AccountName=a;AccountKey=HUNTER2==;x",
            "https://a.blob/x?sv=1&sig=HUNTER2&se=2",
            "https://hooks.slack.com/services/T0/B0/HUNTER2",
            "jwt eyJhbGciOiJIUzI1NiJ9.HUNTER2.abc-DEF",
            "-----BEGIN RSA PRIVATE KEY-----\nabc\nHUNTER2\n-----END RSA PRIVATE KEY-----",
            "pass\u{200b}word=HUNTER2",
            "\u{1b}[31mpass\u{1b}[0mword=HUNTER2",
        ] {
            let safe = line(text);
            assert!(!safe.contains("HUNTER2") && safe.contains(HIDDEN), "{text} became {safe}");
            assert_eq!(line(&safe), safe, "a second pass changes nothing");
        }
        // Put together here, so that no scanner takes them for real ones.
        for (start, rest) in [
            ("AKIA", 16),
            ("ASIA", 16),
            ("ghp_", 36),
            ("github_pat_", 30),
            ("glpat-", 20),
            ("sk_live_", 24),
            ("npm_", 36),
            ("AIza", 35),
            ("xoxb-", 20),
        ] {
            let key = format!("{start}{}", "A1B2C3D4".repeat(5).split_at(rest).0);
            assert_eq!(line(&format!("using {key} now")), "using <hidden> now");
        }
    }

    #[test]
    fn variables_are_hidden_by_name() {
        for name in [
            "DB_PASSWORD",
            "DB_PASSWORD_PROD",
            "GITHUB_TOKEN",
            "TOKEN_1",
            "SECRET_KEY",
            "DJANGO_SECRET_KEY",
            "STRIPE_KEY",
            "ENCRYPTION_KEY",
            "CONNECTION_STRING",
            "SENTRY_DSN",
            "COOKIE",
            "AUTH_HEADER",
            "BASIC_AUTH",
            "PGPASSWORD",
            "apiKey",
            "db-password-prod",
            "VAULT_SECRET_ID",
        ] {
            assert_eq!(value(name, "x"), HIDDEN, "{name}");
        }
        for name in [
            "CACHE_HOST",
            "TOKEN_URL",
            "DB_PASSWORD_FILE",
            "SECRET_NAME",
            "AUTH_ENABLED",
            "COMPASS_SIZE",
            "KEYSPACE",
            "AUTHOR",
        ] {
            assert_eq!(value(name, "x"), "x", "{name}");
        }
    }

    #[test]
    fn useful_text_survives() {
        for text in [
            "required variable DATABASE_URL is not set",
            "GET /tokens 200 in 3ms",
            "http://api:8080/health?mail=a@b",
            "Deployment shop/token-service: BackOff: Back-off restarting",
            "image: token-service:1.2.3",
            "Secret shop/password: not found",
            "DB_PASSWORD=<secretKey db password>",
            "pod.automountServiceAccountToken: true -> false",
            "auth: failed to reach http://auth:8080",
            "max_tokens=4096",
            r#"secret "tls" not found"#,
            r#"[{"serviceAccountToken":{"expirationSeconds":3607,"path":"token"}}]"#,
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert_eq!(line(text), text);
        }
    }

    #[test]
    fn nothing_invisible_and_nothing_endless() {
        assert_eq!(line("a\u{202e}b\u{9b}c\u{1b}]0;title\u{7}d\u{e0041}é"), "abcdé");
        assert_eq!(short(&"é".repeat(9000)).chars().count(), MAX_TEXT + 1);
        let hostile = "password=".repeat(60_000) + &"\\".repeat(100_000);
        let start = std::time::Instant::now();
        line(&hostile);
        assert!(start.elapsed().as_secs() < 20, "{:?}", start.elapsed());
    }
}
