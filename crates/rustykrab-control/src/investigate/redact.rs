//! Secrets taken out of text before it is copied anywhere a worker reads.
//!
//! The daemon log is the case that matters: until the fix in
//! `rustykrab-channels/src/telegram.rs` it logged the Bot API URL of every
//! failed `getUpdates`, and that URL carries the bot token
//! (`https://api.telegram.org/bot<id>:<token>/getUpdates`). Logs written
//! before the fix still hold it, and an investigation bundle copies log
//! lines into a directory an agent CLI is pointed at.
//!
//! [`redact`] is a fixed, ordered set of scanners, no model and no
//! configuration, so the same line always redacts the same way:
//!
//! 1. a Bot API path, `/bot<digits>:<token>`, and a bare token of that
//!    shape;
//! 2. a `Bearer <credential>` or `Basic <credential>` header value;
//! 3. a key with a known prefix (`sk-`, `sk_live_`, `ghp_`, `github_pat_`,
//!    `xoxb-`, `AKIA`, ...);
//! 4. the value of a `token=`, `api_key=`, `password:`, `"secret": "..."`
//!    style pair, and of a variable or field named `..._KEY`, `..._TOKEN`,
//!    `..._SECRET` or `..._PASSWORD`, in snake, kebab or camel case. A value
//!    in quotes also goes after a type, an index, `:=` or a call's comma; a
//!    bare one after a flag, a header's name or an XML tag;
//! 5. a PEM or PGP private key, a JSON web token, a Slack webhook, a URL's password,
//!    a password given to `curl -u`, `docker login -p` and the like, and one
//!    told in prose (`the API key is ...`);
//! 6. the values this process itself holds in such variables, wherever they
//!    appear and whatever surrounds them.
//!
//! Each match becomes `<redacted>` with what identifies its kind kept (the
//! `/bot` path prefix, the `Bearer` word, the key's prefix, the pair's
//! name), so a reader still sees that a credential was there. It errs
//! toward redacting: a long opaque value after `secret:` goes even when it
//! was not a secret. What nothing nearby names and no shape gives away, a
//! hex string assigned to `x`, stays.
//!
//! [`redact_file`] does the same for lines of a file that must stay usable:
//! in source code it leaves bare words, which are types and variables.

use serde_json::Value;

/// How much text past a cut is read, in bytes: more than any secret spans.
const PAST_CUT: usize = 64 * 1024;

/// The first `max` characters of a longer `text`; `None` when all of it
/// fits.
///
/// For text that is redacted later. A cut can go through a secret and leave
/// a part that no longer says what it is. Then this is the start of the
/// redacted text instead; anywhere else it is the text as written. With a
/// private key in the text it is always the redacted text: a line of a key is
/// known only while it stands alone, and callers put words around what is
/// kept.
pub fn start_of(text: &str, max: usize) -> Option<String> {
    let (cut, _) = text.char_indices().nth(max)?;
    let mut end = text.len().min(cut + PAST_CUT);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let (kept, clean) = (&text[..cut], redact(&text[..end]).text);
    let same = clean.starts_with(&redact(kept).text) && key_marks(&text[..end]).is_empty();
    Some(if same {
        kept.to_string()
    } else {
        clean.chars().take(max).collect()
    })
}

/// The last `max` characters of a longer `text`, by the rule of
/// [`start_of`]: a cut can also leave a value without the name before it
/// that says it is a secret.
pub fn end_of(text: &str, max: usize) -> Option<String> {
    let skip = text.chars().count().checked_sub(max).filter(|n| *n > 0)?;
    let (cut, _) = text.char_indices().nth(skip)?;
    let mut from = cut.saturating_sub(PAST_CUT);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let (kept, clean) = (&text[cut..], redact(&text[from..]).text);
    let same = clean.ends_with(&redact(kept).text) && key_marks(&text[from..]).is_empty();
    Some(if same {
        kept.to_string()
    } else {
        let skip = clean.chars().count().saturating_sub(max);
        clean.chars().skip(skip).collect()
    })
}

/// Longest `blocked` or `error` detail a worker's report keeps.
pub const DETAIL_MAX: usize = 600;

/// Cut the details of a report to [`DETAIL_MAX`], with a marker. Cut rather
/// than refused: a model cannot count characters, and the run log keeps the
/// whole of it.
pub fn cut_details(report: &mut rustykrab_core::work::ResultReport) {
    let blocked = report.blocked.as_mut().map(|b| &mut b.detail);
    let error = report.error.as_mut().map(|e| &mut e.detail);
    for detail in blocked.into_iter().chain(error) {
        // One over is a detail that was cut before.
        if detail.chars().count() > DETAIL_MAX + 1 {
            if let Some(kept) = start_of(detail, DETAIL_MAX) {
                *detail = format!("{kept}…");
            }
        }
    }
}

/// What replaces a secret.
pub const REDACTED: &str = "<redacted>";

/// Text with its secrets replaced, and how many were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redacted {
    pub text: String,
    pub count: usize,
}

/// `text` with every recognised secret replaced by [`REDACTED`].
pub fn redact(text: &str) -> Redacted {
    // The key passes come last: one that takes a stretch of another secret
    // leaves a rest nothing knows.
    let mut clean = run_passes(text, &SHAPES);
    clean.count += take_own_secrets(&mut clean.text);
    let keys = run_passes(&clean.text, &[key_runs, |text| key_blocks(text, true)]);
    Redacted {
        count: clean.count + keys.count,
        text: keys.text,
    }
}

type Pass = fn(&str) -> (String, usize);

/// Every pass but the ones for private keys.
const SHAPES: [Pass; 11] = [
    bot_tokens,
    auth_schemes,
    prefixed_keys,
    named_values,
    suffixed_values,
    written_values,
    bare_values,
    login_flags,
    told_values,
    web_tokens,
    url_passwords,
];

fn run_passes(text: &str, passes: &[Pass]) -> Redacted {
    let mut count = 0;
    let mut text = text.to_string();
    for pass in passes {
        let (next, n) = pass(&text);
        text = next;
        count += n;
    }
    Redacted { text, count }
}

fn take_own_secrets(text: &mut String) -> usize {
    let mut count = 0;
    for value in own_secrets() {
        let n = text.matches(value.as_str()).count();
        if n > 0 {
            *text = text.replace(value.as_str(), REDACTED);
            count += n;
        }
    }
    count
}

/// [`redact`] without [`key_runs`], which is not for files.
fn redact_settings(text: &str) -> Redacted {
    let mut clean = run_passes(text, &SHAPES[..9]);
    let rest = run_passes(&clean.text, &[private_keys, web_tokens, url_passwords]);
    clean.count += rest.count;
    clean.text = rest.text;
    clean.count += take_own_secrets(&mut clean.text);
    clean
}

/// [`redact`] on every string in `value`, in place. A field whose name says
/// its value is a secret loses it whatever it looks like.
pub fn redact_value(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact(text).text,
        Value::Array(all) => all.iter_mut().for_each(redact_value),
        Value::Object(all) => {
            for (name, v) in all.iter_mut() {
                redact_value(v);
                // `{"password": "..."}`, where only the name tells.
                if let Some(text) = v.as_str().filter(|t| t.len() <= 500) {
                    if redact(&format!("{name}: {}", Value::from(text))).count > 0 {
                        *v = REDACTED.into();
                    }
                }
            }
        }
        _ => {}
    }
}

/// The secrets in lines of the file `name`, for a copy that must stay usable
/// as that file. No line is added or removed.
///
/// A settings file gets all of [`redact`]. In source code a bare word after
/// `token:` is a type or a variable, so there only what is written out goes:
/// a quoted string, or a bare value no identifier looks like.
pub fn redact_file(name: &str, text: &str) -> Redacted {
    if !is_code(name) {
        let (whole, n) = settings_lines(text);
        let mut clean = redact_settings(&whole);
        clean.count += n;
        return clean;
    }
    let mut count = 0;
    let mut out = text.to_string();
    for pass in [
        private_keys,
        bot_tokens,
        prefixed_keys,
        web_tokens,
        url_passwords,
        code_credentials,
        written_values,
        bare_values,
        login_flags,
    ] {
        let (next, n) = pass(&out);
        out = next;
        count += n;
    }
    let prose = [".md", ".mdx", ".rst"]
        .iter()
        .any(|end| name.ends_with(end));
    if prose {
        let (next, n) = told_values(&out);
        out = next;
        count += n;
    }
    for value in own_secrets() {
        count += out.matches(value.as_str()).count();
        out = out.replace(value.as_str(), REDACTED);
    }
    Redacted { text: out, count }
}

/// Endings of files whose bare words are types and variables. Any other
/// file is taken for settings, where a bare word is a value.
const CODE: &[&str] = &[
    "rs", "ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts", "vue", "svelte", "astro", "py",
    "pyi", "ipynb", "go", "java", "kt", "kts", "scala", "groovy", "gradle", "swift", "m", "mm",
    "c", "h", "cc", "cpp", "cxx", "hpp", "cs", "fs", "vb", "rb", "erb", "php", "pl", "pm", "lua",
    "dart", "ex", "exs", "erl", "hs", "ml", "clj", "cljs", "zig", "nim", "r", "jl", "sql",
    "graphql", "gql", "proto", "html", "htm", "css", "scss", "less", "tf", "hcl", "nix", "md",
    "mdx", "rst", "diff", "patch",
];

fn is_code(name: &str) -> bool {
    name.rsplit('/')
        .next()
        .and_then(|file| file.rsplit_once('.'))
        .is_some_and(|(_, end)| CODE.iter().any(|c| end.eq_ignore_ascii_case(c)))
}

fn has_digit(value: &[u8]) -> bool {
    value.iter().any(u8::is_ascii_digit)
}

/// A long opaque credential after `Bearer ` or `Basic `.
fn code_credentials(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        let from = [&b"bearer "[..], &b"basic "[..]].iter().find_map(|s| {
            bytes[i..]
                .get(..s.len())
                .filter(|b| b.eq_ignore_ascii_case(s))
                .map(|_| s.len())
        })?;
        let len = run(bytes, i + from, credential_char);
        (len >= 16 && has_digit(&bytes[i + from..i + from + len])).then_some((from, len))
    })
}

/// How sure a name is that its value is a secret.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Naming {
    /// A password: any words may be one.
    Password,
    /// A token, a secret, or a key that opens something.
    Secret,
    /// Some other key, such as `cache_key`, which may be a path or a label.
    Key,
}

/// What the name of a variable, field, flag or header says of its value.
/// `clientSecret`, `client-secret` and `CLIENT_SECRET` are one name.
fn naming(name: &str) -> Option<Naming> {
    const PARTS: [&[u8]; 8] = [
        b"pass", b"pwd", b"token", b"secret", b"key", b"cred", b"auth", b"cookie",
    ];
    let has = |part: &[u8]| {
        let mut windows = name.as_bytes().windows(part.len());
        windows.any(|w| w.eq_ignore_ascii_case(part))
    };
    if !PARTS.into_iter().any(has) {
        return None;
    }
    let mut plain = String::with_capacity(name.len() + 4);
    let mut lower = false;
    for c in name.chars() {
        if c.is_ascii_uppercase() && lower {
            plain.push('_');
        }
        lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        plain.push(if c == '-' {
            '_'
        } else {
            c.to_ascii_lowercase()
        });
    }
    let plain = plain.trim_matches('_');
    let ends = |ends: &[&str]| ends.iter().any(|e| plain.ends_with(e));
    if ends(&[
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "_pwd",
        "_pass",
    ]) || plain == "pwd"
    {
        return Some(Naming::Password);
    }
    if ends(&[
        "apikey",
        "authtoken",
        "accesstoken",
        "_token",
        "_secret",
        "_secret_key_base",
        "bearer_auth",
        "_credential",
        "_credentials",
        "_key_data",
    ]) || matches!(
        plain,
        "token" | "secret" | "authorization" | "cookie" | "secret_key_base" | "pass"
    ) {
        return Some(Naming::Secret);
    }
    if plain == "auth" {
        return Some(Naming::Key);
    }
    let of = plain.strip_suffix("_key")?;
    let opens = [
        "api",
        "access",
        "secret",
        "private",
        "master",
        "signing",
        "encryption",
        "auth",
        "service",
        "account",
        "license",
        "webhook",
        "hmac",
        "deploy",
    ];
    let last = of.rsplit('_').next().unwrap_or_default();
    match last {
        "public" => None,
        last if opens.contains(&last) => Some(Naming::Secret),
        _ => Some(Naming::Key),
    }
}

/// Words and paths, as people write them: `reports/2026/summary.csv`,
/// `folio.sidebar.v2`, `config_value_2`.
fn readable(value: &str) -> bool {
    let mut parts = 0;
    value
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .all(|part| {
            parts += 1;
            let word = part.trim_end_matches(|c: char| c.is_ascii_digit());
            part.len() - word.len() <= if word.is_empty() { 6 } else { 2 }
                && word.bytes().all(|c| c.is_ascii_alphabetic())
                && word.len() <= 20
        })
        && parts > 1
}

/// Words that stand where a secret would: a type, a setting, a name.
fn stands_in(value: &str) -> bool {
    const WORDS: &[&str] = &[
        "string",
        "number",
        "integer",
        "boolean",
        "object",
        "null",
        "none",
        "undefined",
        "unknown",
        "required",
        "optional",
        "enabled",
        "disabled",
        "default",
        "password",
        "passwd",
        "passphrase",
        "secret",
        "secrets",
        "token",
        "bearer",
        "basic",
        "cookie",
        "authorization",
        "redacted",
        "option",
        "result",
        "session",
        "include",
        "inherit",
    ];
    let bare = value.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    WORDS.iter().any(|w| bare.eq_ignore_ascii_case(w))
}

/// Whether `value` is filled in when it is used: `${TOKEN}`,
/// `Bearer {{ token }}`. Not when a secret is written out beside that.
fn is_template(value: &str) -> bool {
    let marks = ["${", "{{", "#{", "$(", "%s"];
    let variable = value
        .strip_prefix('$')
        .is_some_and(|v| v.bytes().all(word_char));
    let filled = variable
        || marks.iter().any(|m| value.contains(m))
        || (value.contains('{') && value.contains('}'));
    filled
        && !value
            .split(|c: char| !(c.is_ascii() && credential_char(c as u8)))
            .any(random)
}

/// Whether a value written out in quotes after such a name is a secret.
fn written_secret(name: &str, naming: Naming, value: &str) -> bool {
    if value.len() < 6
        || value.contains(REDACTED)
        || is_template(value)
        || value.starts_with('<')
        || stands_in(value)
    {
        return false;
    }
    // The name of a secret is not one: `api_key: "OPENAI_API_KEY"`.
    let named = |v: &str| v.bytes().all(|c| word_char(c) || c == b'-') && self::naming(v).is_some();
    let digit = has_digit(value.as_bytes());
    let spaces = value.contains(char::is_whitespace);
    match naming {
        Naming::Password if spaces => {
            // A passphrase, or a label or message about one.
            const SAYS: &[&str] = &[
                "a",
                "an",
                "the",
                "is",
                "are",
                "your",
                "you",
                "must",
                "be",
                "at",
                "to",
                "for",
                "please",
                "enter",
                "new",
                "required",
                "invalid",
                "incorrect",
                "wrong",
                "forgot",
                "password",
                "passwords",
                "passphrase",
                "characters",
                "not",
            ];
            !value
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| SAYS.iter().any(|s| w.eq_ignore_ascii_case(s)))
        }
        Naming::Password => !(named(value) && !digit && value.contains(['_', '-'])),
        Naming::Secret if spaces => {
            value.contains('=') && name.to_ascii_lowercase().contains("cookie")
        }
        Naming::Secret => {
            let known = SECRET_NAMES.iter().any(|n| name.eq_ignore_ascii_case(n));
            !named(value) && (known || (digit && value.len() >= 8) || random(value))
        }
        Naming::Key => !spaces && value.len() >= 8 && digit && !readable(value) && !named(value),
    }
}

/// A long value no identifier looks like.
fn random(value: &str) -> bool {
    let digits = value.bytes().filter(u8::is_ascii_digit).count();
    let upper = value.bytes().filter(u8::is_ascii_uppercase).count();
    let lower = value.bytes().filter(u8::is_ascii_lowercase).count();
    value.len() >= 16
        && !readable(value)
        && !value.contains("::")
        && !value.contains("//")
        && ((digits >= 3 && digits * 12 >= value.len())
            || (value.len() >= 24 && upper >= 4 && lower >= 4 && !value.contains(['.', '_', '/'])))
}

/// The name that starts at `i`, when nothing before it belongs to it.
fn name_at(bytes: &[u8], i: usize) -> Option<&str> {
    let part = |c: u8| word_char(c) || c == b'-';
    // Checked first: inside a character of several bytes there is no name,
    // and `bytes` cannot be cut there.
    if !part(bytes[i]) || (i > 0 && part(bytes[i - 1])) {
        return None;
    }
    std::str::from_utf8(&bytes[i..i + run(bytes, i, part)]).ok()
}

/// [`naming`] of the name at `i`, which may be the end of a longer one:
/// `service.api.key`, `the API key`.
fn naming_at(bytes: &[u8], i: usize, name: &str) -> Option<Naming> {
    if !name.eq_ignore_ascii_case("key") {
        return naming(name);
    }
    let before = bytes[..i]
        .strip_suffix(b".")
        .or(bytes[..i].strip_suffix(b" "))?;
    [
        "api",
        "access",
        "secret",
        "private",
        "encryption",
        "signing",
        "license",
    ]
    .iter()
    .any(|w| {
        let at = before.len().checked_sub(w.len());
        at.is_some_and(|at| {
            before[at..].eq_ignore_ascii_case(w.as_bytes())
                && (at == 0 || !word_char(before[at - 1]))
        })
    })
    .then_some(Naming::Secret)
}

/// Where the line holding `i` starts, when that is near: a line may be a
/// whole minified file, and looking back through it for every name in it
/// would take the square of its length.
fn line_start(bytes: &[u8], i: usize) -> Option<usize> {
    let from = i.saturating_sub(NEAR);
    match bytes[from..i].iter().rposition(|c| *c == b'\n') {
        Some(n) => Some(from + n + 1),
        None => (from == 0).then_some(0),
    }
}

/// How much of a long value is looked at to tell whether it is a secret.
const JUDGED: usize = 512;

/// How far from a name anything that belongs to it is looked for.
const NEAR: usize = 200;

/// The length of the run from `from` that `keep` accepts, at most [`NEAR`].
fn near(bytes: &[u8], from: usize, keep: impl Fn(u8) -> bool) -> usize {
    run(&bytes[..bytes.len().min(from + NEAR)], from, keep)
}

/// Skip spaces, and one line break where a value may follow on the next line.
fn blank(bytes: &[u8], at: usize) -> usize {
    let spaces = |at: usize| at + run(bytes, at, |c| matches!(c, b' ' | b'\t' | b'\r'));
    let at = spaces(at);
    match bytes.get(at) {
        Some(b'\n') => spaces(at + 1),
        _ => at,
    }
}

/// Where the value given to a name ending at `at` begins, past whatever a
/// language puts between them: `=`, `:`, `:=`, `=>`, a type, the bracket of
/// an index, the comma of a call, `value:` of a name and value pair.
fn value_after(bytes: &[u8], mut at: usize) -> Option<usize> {
    let quotes = run(bytes, at, |c| matches!(c, b'"' | b'\'' | b'`' | b'\\'));
    at += quotes;
    if quotes == 0 && bytes.get(at) == Some(&b'[') {
        // C's `API_KEY[] =`, `API_KEY[64] =`.
        let size = near(bytes, at + 1, |c| c.is_ascii_digit());
        at += if bytes.get(at + 1 + size) == Some(&b']') {
            size + 1
        } else {
            0
        };
    }
    at += run(bytes, at, |c| matches!(c, b']' | b'?' | b'!'));
    if quotes > 0 && bytes.get(at) == Some(&b')') {
        // What is used when a lookup finds nothing: `var("API_KEY")
        // .unwrap_or("...")`, `getenv("API_KEY") or "..."`.
        let rest = &bytes[at + 1..];
        let mut from = run(rest, 0, |c| c.is_ascii_whitespace());
        let word = near(rest, from, |c| {
            word_char(c) || matches!(c, b'.' | b'|' | b'?')
        });
        let falls_back = [
            &b".unwrap_or"[..],
            b".unwrap_or_else",
            b".or",
            b".or_else",
            b".getOrElse",
            b".orElse",
            b"or",
            b"||",
            b"??",
        ];
        if !falls_back.contains(&&rest[from..from + word]) {
            return None;
        }
        from += word;
        from += run(rest, from, |c| matches!(c, b'(' | b' ' | b'|' | b'_'));
        return Some(at + 1 + from);
    }
    if quotes > 0 {
        // `"api_key".to_string(), "..."`.
        for call in [&b".to_string()"[..], b".into()", b".to_owned()"] {
            at += if bytes[at..].starts_with(call) {
                call.len()
            } else {
                0
            };
        }
    }
    let gap = run(bytes, at, |c| c == b' ');
    let rest = &bytes[at + gap..];
    let sign = [
        &b":="[..],
        b"=>",
        b"===",
        b"==",
        b"!==",
        b"!=",
        b"||=",
        b"??=",
        b"||",
        b"??",
        b"=",
    ]
    .into_iter()
    .find(|s| rest.starts_with(s));
    if let Some(sign) = sign {
        return Some(blank(bytes, at + gap + sign.len()));
    }
    if quotes == 0 && gap > 0 {
        // Go's `APIKey string = "..."`, C#'s `ApiKey { get; set; } = "..."`.
        let kind = near(rest, 0, |c| word_char(c) || b"*[]. {;}".contains(&c));
        let words = rest[..kind].split(|c| *c == b' ').filter(|w| !w.is_empty());
        let accessors = rest.starts_with(b"{ get");
        if (words.count() == 1 || accessors)
            && rest.get(kind) == Some(&b'=')
            && rest.get(kind + 1) != Some(&b'=')
        {
            return Some(blank(bytes, at + gap + kind + 1));
        }
    }
    // `- name: API_KEY`, then `value: ...`, on one line or two.
    let mut pair = blank(bytes, at + gap + usize::from(rest.first() == Some(&b',')));
    pair += run(bytes, pair, |c| matches!(c, b'"' | b'\''));
    let word = run(bytes, pair, word_char);
    if bytes[pair..pair + word].eq_ignore_ascii_case(b"value") {
        pair += word;
        pair += run(bytes, pair, |c| matches!(c, b'"' | b'\'' | b' '));
        if matches!(bytes.get(pair), Some(b':' | b'=')) {
            return Some(blank(bytes, pair + 1));
        }
    }
    match rest.first() {
        Some(b',') if quotes > 0 => Some(blank(bytes, at + gap + 1)),
        Some(b':') if rest.get(1) != Some(&b':') => {
            let from = at + gap + 1;
            // `api_key: &str = "..."`: the value is after the type.
            let kind = |c: u8| word_char(c) || b" &'<>[]|.:?,".contains(&c);
            let end = from + near(bytes, from, kind);
            let typed = end > from
                && bytes.get(end) == Some(&b'=')
                && !matches!(bytes.get(end + 1), Some(b'=' | b'>'));
            if typed {
                return Some(blank(bytes, end + 1));
            }
            let value = blank(bytes, from);
            // YAML's `password: |`, the value on the next line.
            let block = run(bytes, value, |c| matches!(c, b'|' | b'>' | b'-' | b'+'));
            Some(if block > 0 && bytes.get(value + block) == Some(&b'\n') {
                blank(bytes, value + block)
            } else {
                value
            })
        }
        _ => None,
    }
}

/// Pass: a secret written out in quotes, however the language gives it its
/// name. The quotes stay.
fn written_values(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        let name = name_at(bytes, i)?;
        let naming = naming_at(bytes, i, name)?;
        let end = i + name.len();
        // SQL's `PASSWORD '...'`.
        let gap = run(bytes, end, |c| c == b' ');
        let sql = naming == Naming::Password && gap > 0 && bytes.get(end + gap) == Some(&b'\'');
        // C's `#define API_KEY "..."`.
        let define = gap > 0
            && bytes.get(end + gap) == Some(&b'"')
            && bytes[..i].trim_ascii_end().ends_with(b"#define");
        // A builder's `.password("...")`, or `bearer_auth("...")`.
        let call = bytes[end..].starts_with(b"(\"") || bytes[end..].starts_with(b"('");
        let direct = if sql || define {
            end + gap
        } else if call {
            end + 1
        } else {
            value_after(bytes, end)?
        };
        // After a comma there may be the next name of a list, in a call the
        // name of what to look up, and beside `==` or `||` any word.
        let between = &bytes[end..direct];
        let listed = call
            || between.contains(&b',')
            || between.contains(&b')')
            || [&b"=="[..], b"!=", b"||", b"??"]
                .iter()
                .any(|s| between.windows(2).any(|w| w == *s));
        let judged = |(at, len): (usize, usize), listed: bool| {
            let value = std::str::from_utf8(&bytes[at..at + len]).ok()?;
            // `Authorization: 'Token ...'`: the scheme's word stays.
            let scheme = value.split_once(' ').filter(|(word, rest)| {
                name.to_ascii_lowercase().ends_with("authorization")
                    && word.bytes().all(|c| c.is_ascii_alphabetic())
                    && rest.len() >= 8
                    && has_digit(rest.as_bytes())
                    && rest.bytes().all(credential_char)
            });
            if let Some((word, rest)) = scheme {
                return Some((at + word.len() + 1 - i, rest.len()));
            }
            let digit = has_digit(value.as_bytes()) && (!call || naming == Naming::Password);
            let sure = !listed || digit || random(value);
            (sure && written_secret(name, naming, value)).then_some((at - i, len))
        };
        if let Some(found) = quoted_at(bytes, direct).and_then(|v| judged(v, listed)) {
            return Some(found);
        }
        // `config.key ?? "..."`, then `default="..."`.
        [fallback_at(bytes, direct), default_at(bytes, end, direct)]
            .into_iter()
            .flatten()
            .find_map(|at| judged(quoted_at(bytes, at)?, true))
    })
}

/// Where the text in quotes at `at` is, past what wraps it, and its length.
fn quoted_at(bytes: &[u8], mut at: usize) -> Option<(usize, usize)> {
    // What wraps it: `Some(`, `String::from(`, `Buffer.from(`. A call
    // that looks something up has a name in the quotes, not a value.
    for _ in 0..3 {
        let call = near(bytes, at, |c| word_char(c) || b":.!&[]".contains(&c));
        if bytes.get(at + call) != Some(&b'(') {
            break;
        }
        let called = String::from_utf8_lossy(&bytes[at..at + call]).to_ascii_lowercase();
        let looks_up = [
            "env", "get", "var", "read", "load", "fetch", "find", "header",
        ];
        if looks_up.iter().any(|w| called.contains(w)) {
            return None;
        }
        at = blank(bytes, at + call + 1);
        // A closure's `||`.
        at += run(bytes, at, |c| matches!(c, b'|' | b' '));
    }
    // `b"..."`, `r#"..."#`, `@"..."`, and quotes escaped inside quotes.
    let marks = run(bytes, at, |c| b"rbfuRBFUL@#&\\".contains(&c));
    if marks <= 4 {
        at += marks;
    }
    let quote = *bytes.get(at).filter(|c| b"\"'`".contains(c))?;
    let quotes = bytes[at..]
        .iter()
        .take(3)
        .take_while(|c| **c == quote)
        .count();
    at += match quotes {
        2 => return None,
        n => n,
    };
    if quotes == 3 {
        at = blank(bytes, at);
    }
    let mut len = run(bytes, at, |c| c != quote && c != b'\n');
    if quotes < 3 && bytes.get(at + len) != Some(&quote) {
        return None;
    }
    len -= bytes[at..at + len]
        .iter()
        .rev()
        .take_while(|c| **c == b'\\')
        .count();
    Some((at, len))
}

/// Where what is used instead begins, when a lookup stands at `at`:
/// `process.env.API_KEY ?? "..."`, `config.key || "..."`.
fn fallback_at(bytes: &[u8], at: usize) -> Option<usize> {
    let looked_up = near(bytes, at, |c| {
        word_char(c) || matches!(c, b'.' | b'?' | b'!')
    });
    let sign = blank(bytes, at + looked_up);
    let rest = &bytes[sign..];
    let len = [&b"??"[..], b"||", b"or "]
        .iter()
        .find(|s| rest.starts_with(s))?
        .len();
    (looked_up > 0 && sign > at + looked_up).then(|| blank(bytes, sign + len))
}

/// Where a default for the name ending at `end` begins, in the call the name
/// is an argument of (`("--api-key", default="...")`), or the one that is
/// its value at `at` (`field(default="...")`, `z.string().default("...")`).
fn default_at(bytes: &[u8], end: usize, at: usize) -> Option<usize> {
    let argument = matches!(bytes.get(end), Some(b'"' | b'\''));
    let from = if argument { end + 1 } else { at };
    let window = &bytes[..bytes.len().min(from + NEAR)];
    let (mut depth, mut i) = (0, from);
    while i < window.len() {
        match window[i] {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' if depth == 0 => return None,
            b')' | b']' | b'}' => depth -= 1,
            b',' | b'\n' | b';' if depth == 0 && !argument => return None,
            b'd' if window[i..].starts_with(b"default") && !word_char(window[i - 1]) => {
                let mut to = i + b"default".len();
                to += if window[to..].starts_with(b"_value") {
                    6
                } else {
                    0
                };
                to += run(window, to, |c| c == b' ');
                if matches!(window.get(to), Some(b'=' | b':' | b'(')) {
                    to = blank(window, to + 1);
                    if matches!(window.get(to), Some(b'"' | b'\'' | b'`')) {
                        return Some(to);
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Pass: a bare value that is safe to take even from source code, where it is
/// a comment, a shell line or a document's example: `API_KEY=... ./run`, `--password=...`,
/// `X-Api-Key: ...`, and anything no identifier looks like.
fn bare_values(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        // A flag's dashes are not its name.
        let dashes = bytes[i..].starts_with(b"--")
            && (i == 0 || !(word_char(bytes[i - 1]) || bytes[i - 1] == b'-'));
        let start = i + if dashes { 2 } else { 0 };
        let name = match dashes {
            true => std::str::from_utf8(
                &bytes[start..start + run(bytes, start, |c| word_char(c) || c == b'-')],
            )
            .ok()?,
            false => name_at(bytes, i)?,
        };
        let naming = naming_at(bytes, start, name)?;
        let after = start + name.len();
        let variable = !name.bytes().any(|c| c.is_ascii_lowercase());
        let tight = bytes.get(after) == Some(&b'=') && bytes.get(after + 1) != Some(&b'=');
        let header = name.contains('-') && bytes.get(after) == Some(&b':');
        // `.netrc`: `login app password ...`, on one line or several.
        let login = naming == Naming::Password
            && name == "password"
            && bytes[i.saturating_sub(NEAR)..i]
                .split(|c| c.is_ascii_whitespace())
                .filter(|w| !w.is_empty())
                .rev()
                .nth(1)
                == Some(b"login");
        let line = line_start(bytes, i).unwrap_or(i.saturating_sub(NEAR));
        // `"Server=x;Password=...;"`: a pair written inside a quoted string.
        let inside = tight
            && b"\"'`"
                .iter()
                .any(|q| bytes[line..i].iter().filter(|c| *c == q).count() % 2 == 1);
        // `aws configure set aws_secret_access_key ...`.
        let configured = bytes.get(after) == Some(&b' ')
            && bytes[line..i]
                .windows(b"aws configure set ".len())
                .any(|w| w == b"aws configure set ");
        let spaced = (dashes || variable || login || configured) && bytes.get(after) == Some(&b' ');
        let element = bytes.get(after) == Some(&b'>') && i > 0 && bytes[i - 1] == b'<';
        let mut at = match value_after(bytes, after) {
            Some(at) => at,
            None if spaced || element => after + 1,
            None => return None,
        };
        at += run(bytes, at, |c| c == b'\\');
        if configured {
            at += run(bytes, at, |c| matches!(c, b'"' | b'\''));
        }
        // `Authorization: Token ...`.
        if name.eq_ignore_ascii_case("authorization")
            && bytes[at..]
                .get(..6)
                .is_some_and(|w| w.eq_ignore_ascii_case(b"token "))
        {
            at += 6;
        }
        let block = bytes[after..at].contains(&b'\n') && bytes[after..at].contains(&b':');
        // Judged by its start, so a run of names without a break costs little.
        let len = run(&bytes[..bytes.len().min(at + JUDGED)], at, credential_char);
        let value = std::str::from_utf8(&bytes[at..at + len]).ok()?;
        // Code goes on where a value ends: a call, an index, a path.
        let goes_on = matches!(
            bytes.get(at + len),
            Some(b'(' | b'[' | b'{' | b'!' | b'<' | b'$')
        );
        if (goes_on && !element)
            || value.contains("::")
            || stands_in(value)
            || self::naming(value).is_some()
        {
            return None;
        }
        let digit = has_digit(value.as_bytes());
        let set = (tight && (variable || dashes))
            || inside
            || configured
            || (spaced && (dashes || login))
            || header
            || element
            || (block && bytes[after..at].iter().any(|c| matches!(c, b'|' | b'>')));
        // `password = hunter22`, the whole of a line someone printed.
        let digits = value.bytes().filter(u8::is_ascii_digit).count();
        let alone = naming == Naming::Password
            && (i == 0 || bytes[i - 1] == b'\n')
            && matches!(bytes.get(at + len), None | Some(b'\n' | b'\r'))
            && digits >= 2
            && !value.contains(['_', '.', '/']);
        let set = set || alone;
        let short = match naming {
            Naming::Password => {
                len >= 6 && (digit || (tight && variable) || (inside && !value.contains('_')))
            }
            // AWS secrets are 40 characters and may have no digit.
            Naming::Secret if configured => len >= 16,
            Naming::Secret => len >= 8 && digit,
            Naming::Key => len >= 8 && digit && !readable(value),
        };
        (random(value) || (set && short)).then(|| (at - i, run(bytes, at, credential_char)))
    })
}

/// Pass: a password given to a command: `curl -u user:password`,
/// `docker login -p ...`, `sshpass -p ...`, `mysql -p...`,
/// `gh secret set NAME --body ...`, and SQL's
/// `IDENTIFIED BY '...'`.
fn login_flags(text: &str) -> (String, usize) {
    let password = |c: u8| {
        c.is_ascii_graphic() && !matches!(c, b'"' | b'\'' | b'`' | b'$' | b'{' | b'<' | b'/' | b':')
    };
    replace_at(text, |bytes, i| {
        let starts = |word: &[u8]| {
            bytes[i..]
                .get(..word.len())
                .is_some_and(|b| b.eq_ignore_ascii_case(word))
        };
        if starts(b"identified by '") {
            let at = i + b"identified by '".len();
            let len = run(bytes, at, |c| c != b'\'' && c != b'\n');
            let value = std::str::from_utf8(&bytes[at..at + len]).ok()?;
            let written = bytes.get(at + len) == Some(&b'\'') && !stands_in(value);
            return (written && len >= 6 && !is_template(value)).then_some((at - i, len));
        }
        if bytes[i..].starts_with(b" -p") {
            let line = line_start(bytes, i).unwrap_or(i.saturating_sub(NEAR));
            let has = |word: &[u8]| bytes[line..i].windows(word.len()).any(|w| w == word);
            let mut at = i + 3;
            // `mysql -p name` asks for the password and opens `name`.
            let joined = ["mysql ", "mysqldump ", "mysqladmin ", "mariadb "]
                .iter()
                .any(|c| has(c.as_bytes()));
            if has(b"docker login") || has(b"podman login") || has(b"sshpass") {
                at += run(bytes, at, |c| c == b' ');
            } else if !joined {
                return None;
            }
            at += run(bytes, at, |c| matches!(c, b'"' | b'\''));
            let len = run(bytes, at, password);
            return (len >= 6).then_some((at - i, len));
        }
        // `gh secret set NAME --body ...`, whatever the name says.
        let body = [&b" --body"[..], b" -b"]
            .into_iter()
            .find(|f| bytes[i..].starts_with(f));
        if let Some(flag) = body {
            let line = line_start(bytes, i).unwrap_or(i.saturating_sub(NEAR));
            const SET: &[u8] = b"gh secret set ";
            if !bytes[line..i].windows(SET.len()).any(|w| w == SET) {
                return None;
            }
            let mut at = i + flag.len();
            at += run(bytes, at, |c| matches!(c, b' ' | b'='));
            let quote = bytes.get(at).copied().filter(|c| matches!(c, b'"' | b'\''));
            let len = match quote {
                Some(q) => {
                    at += 1;
                    run(bytes, at, |c| c != q && c != b'\n')
                }
                None => run(bytes, at, |c| c.is_ascii_graphic()),
            };
            let value = std::str::from_utf8(&bytes[at..at + len]).ok()?;
            let given = !value.starts_with('$') && !is_template(value) && !stands_in(value);
            return (len >= 6 && given).then_some((at - i, len));
        }
        let flag = [&b" -u "[..], b" --user "]
            .into_iter()
            .find(|f| bytes[i..].starts_with(f))?;
        let mut at = i + flag.len();
        at += run(bytes, at, |c| matches!(c, b'"' | b'\''));
        at += near(bytes, at, |c| token_char(c) || matches!(c, b'.' | b'@'));
        if bytes.get(at) != Some(&b':') {
            return None;
        }
        at += 1;
        let len = run(bytes, at, password);
        (len >= 6).then_some((at - i, len))
    })
}

/// Pass: a secret told in prose: `API key: ...`, `the password is ...`,
/// `**Token:** ...`, ``the password `...` ``, a table row, the value bare or in
/// backticks.
fn told_values(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        let name = name_at(bytes, i)?;
        let naming = naming_at(bytes, i, name)?;
        let after = i + name.len();
        let mark = |c: u8| matches!(c, b'*' | b'_' | b':' | b' ' | b'`');
        let mut at = after + near(bytes, after, mark);
        let told = [&b"is "[..], b"was "]
            .into_iter()
            .find(|w| bytes[at..].starts_with(w) && bytes[at - 1] == b' ');
        if let Some(word) = told {
            at += word.len();
            at += near(bytes, at, mark);
        } else if !bytes[after..at].contains(&b':') {
            let line = line_start(bytes, i)?;
            let row = bytes[line..i].trim_ascii_start().starts_with(b"|");
            if row && bytes.get(at) == Some(&b'|') {
                // The next cell of a table: `| API_KEY | ... |`.
                at += 1;
                at += near(bytes, at, mark);
            } else if !bytes[after..at].ends_with(b" `") {
                // ``the API key `...` `` is left.
                return None;
            }
        }
        let part =
            |c: u8| credential_char(c) || matches!(c, b'!' | b'@' | b'#' | b'%' | b'^' | b'&');
        let len = run(&bytes[..bytes.len().min(at + JUDGED)], at, part);
        let value = std::str::from_utf8(&bytes[at..at + len])
            .ok()?
            .trim_end_matches(['.', ':', '!']);
        let ends = !matches!(
            bytes.get(at + len),
            Some(b'(' | b'[' | b'{' | b'<' | b'$' | b'*')
        );
        let digits = value.bytes().filter(u8::is_ascii_digit).count();
        let mixed = value.bytes().any(|c| c.is_ascii_uppercase());
        let password = naming == Naming::Password
            && value.len() >= 8
            && (digits >= 2 || (digits == 1 && mixed))
            && value.bytes().any(|c| c.is_ascii_alphabetic())
            && !value.contains(['_', '/', '.', '=', ':']);
        let len = match len {
            JUDGED => run(bytes, at, part),
            _ => value.len(),
        };
        (ends && (password || random(value))).then_some((at - i, len))
    })
}

/// Pass: a secret that is the bare rest of a settings line, spaces and all:
/// `password = ...`, `passphrase: several words`.
fn settings_lines(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        let name = name_at(bytes, i)?;
        let naming = naming(name).filter(|n| *n != Naming::Key)?;
        let start = line_start(bytes, i)?;
        let before = std::str::from_utf8(&bytes[start..i]).ok()?.trim();
        if !matches!(before, "" | "-" | "export") {
            return None;
        }
        let mut at = i + name.len();
        at += run(bytes, at, |c| c == b' ');
        if !matches!(bytes.get(at), Some(b'=' | b':')) {
            return None;
        }
        at += 1;
        at += run(bytes, at, |c| c == b' ');
        let line = std::str::from_utf8(&bytes[at..at + run(bytes, at, |c| c != b'\n')]).ok()?;
        let value = line.split(" #").next().unwrap_or(line).trim_end();
        let bare = !value.starts_with(['"', '\'', '|', '>', '&', '*', '!', '$', '%', '[', '(']);
        // `token = secrets.token_urlsafe(32)` in a file that is code after all.
        let called = naming == Naming::Secret && value.contains(['(', '[']);
        (bare && !called && written_secret(name, naming, value)).then_some((at - i, value.len()))
    })
}

/// Characters a token is made of.
fn token_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')
}

/// Characters a header credential or an opaque value is made of.
fn credential_char(c: u8) -> bool {
    token_char(c) || matches!(c, b'.' | b'~' | b'+' | b'/' | b'=' | b':')
}

fn word_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The length of the run of bytes from `from` that `keep` accepts.
fn run(bytes: &[u8], from: usize, keep: impl Fn(u8) -> bool) -> usize {
    bytes[from..].iter().take_while(|b| keep(**b)).count()
}

/// A Telegram bot token at `at`: `<6 or more digits>:<30 or more token
/// characters>`. Returns its length.
fn bot_token_at(bytes: &[u8], at: usize) -> Option<usize> {
    let digits = run(bytes, at, |c| c.is_ascii_digit());
    if digits < 6 || bytes.get(at + digits) != Some(&b':') {
        return None;
    }
    let secret = run(bytes, at + digits + 1, token_char);
    (secret >= 30).then_some(digits + 1 + secret)
}

/// Pass 1: `/bot<id>:<token>` in a URL, and a bare `<id>:<token>`.
fn bot_tokens(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let after_bot = i >= 3 && bytes[i - 3..i].eq_ignore_ascii_case(b"bot");
        let starts_word = i == 0 || !word_char(bytes[i - 1]);
        if bytes[i].is_ascii_digit() && (after_bot || starts_word) {
            if let Some(len) = bot_token_at(bytes, i) {
                out.push_str(&text[copied..i]);
                out.push_str(REDACTED);
                count += 1;
                i += len;
                copied = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    (out, count)
}

/// Pass 2: the credential after `Bearer ` or `Basic `.
fn auth_schemes(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let scheme = [&b"bearer"[..], &b"basic"[..]].into_iter().find(|s| {
            bytes.len() >= i + s.len()
                && bytes[i..i + s.len()].eq_ignore_ascii_case(s)
                && (i == 0 || !word_char(bytes[i - 1]))
        });
        if let Some(scheme) = scheme {
            let mut value = i + scheme.len();
            let spaces = run(bytes, value, |c| c == b' ');
            value += spaces;
            let len = run(bytes, value, credential_char);
            if spaces >= 1 && len >= 8 {
                out.push_str(&text[copied..value]);
                out.push_str(REDACTED);
                count += 1;
                i = value + len;
                copied = i;
                continue;
            }
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    (out, count)
}

/// Key prefixes that are secrets by themselves, and how many token
/// characters must follow for the match to count.
const KEY_PREFIXES: [(&str, usize); 18] = [
    ("sk-", 16),
    ("sk_live_", 12),
    ("sk_test_", 12),
    ("rk_live_", 12),
    ("ghp_", 20),
    ("gho_", 20),
    ("ghs_", 20),
    ("ghu_", 20),
    ("github_pat_", 20),
    ("xoxb-", 16),
    ("xoxp-", 16),
    ("xoxa-", 16),
    ("xapp-", 16),
    ("AKIA", 16),
    ("AIza", 30),
    ("glpat-", 16),
    ("npm_", 30),
    ("hf_", 30),
];

/// Pass 3: a key recognisable by its prefix. The prefix stays.
fn prefixed_keys(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || !(word_char(bytes[i - 1]) || bytes[i - 1] == b'-');
        let hit = boundary
            .then(|| {
                KEY_PREFIXES.iter().find_map(|(prefix, min)| {
                    let p = prefix.as_bytes();
                    if bytes.len() < i + p.len() || &bytes[i..i + p.len()] != p {
                        return None;
                    }
                    let len = run(bytes, i + p.len(), token_char);
                    (len >= *min).then_some((p.len(), len))
                })
            })
            .flatten();
        if let Some((prefix, len)) = hit {
            out.push_str(&text[copied..i + prefix]);
            out.push_str(REDACTED);
            count += 1;
            i += prefix + len;
            copied = i;
            continue;
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    (out, count)
}

/// Names whose value is a secret wherever they appear as `name=value`,
/// `name: value` or `"name": "value"`.
const SECRET_NAMES: [&str; 16] = [
    "access_token",
    "refresh_token",
    "auth_token",
    "bot_token",
    "id_token",
    "token",
    "api_key",
    "api-key",
    "apikey",
    "x-api-key",
    "client_secret",
    "secret",
    "password",
    "passwd",
    "authorization",
    "cookie",
];

/// Pass 4: the value of a named secret. The name and separator stay.
fn named_values(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || !(word_char(bytes[i - 1]) || bytes[i - 1] == b'-');
        let name = boundary
            .then(|| {
                SECRET_NAMES.iter().find(|n| {
                    let n = n.as_bytes();
                    bytes.len() > i + n.len() && bytes[i..i + n.len()].eq_ignore_ascii_case(n)
                })
            })
            .flatten();
        if let Some(name) = name {
            // name, an optional closing quote, `=` or `:`, optional spaces,
            // an optional opening quote, then the value.
            let mut at = i + name.len();
            if matches!(bytes.get(at), Some(b'"' | b'\'')) {
                at += 1;
            }
            if matches!(bytes.get(at), Some(b'=' | b':')) {
                at += 1;
                at += run(bytes, at, |c| c == b' ');
                let quote = bytes.get(at).copied().filter(|c| matches!(c, b'"' | b'\''));
                if quote.is_some() {
                    at += 1;
                }
                let len = match quote {
                    // Up to its closing quote on this line. Without one it
                    // is no quoted value, and must not swallow what follows.
                    Some(q) => {
                        let end = run(bytes, at, |c| c != q && c != b'\n');
                        match bytes.get(at + end) == Some(&q) {
                            true => end,
                            false => run(bytes, at, credential_char),
                        }
                    }
                    None => run(bytes, at, credential_char),
                };
                let value = &text[at..at + len];
                // `Authorization: Bearer <redacted>`: the scheme word is not
                // the secret, and pass 2 already took what followed it.
                let scheme =
                    value.eq_ignore_ascii_case("bearer") || value.eq_ignore_ascii_case("basic");
                // `token: refresh on 401`, `token: Secret::new(`: prose, code.
                let next = &bytes[at + len..];
                let words = value.bytes().all(|c| c.is_ascii_lowercase())
                    && next.first() == Some(&b' ')
                    && next.get(1).is_some_and(|c| word_char(*c))
                    && !name.starts_with("pass");
                // `apiKey: process.env.API_KEY ?? "..."`: taking the lookup
                // would hide the name of what follows it.
                let looked_up = value.contains('.')
                    && value.rsplit('.').next().and_then(naming).is_some()
                    || fallback_at(bytes, at).is_some();
                let code = looked_up
                    || value.contains("::")
                    || (!has_digit(value.as_bytes())
                        && matches!(next.first(), Some(b'(' | b'<' | b'[')));
                if len >= 6
                    && !(quote.is_none() && (words || code))
                    && !scheme
                    && !stands_in(value)
                    && !is_template(value)
                    && !value.contains(REDACTED)
                {
                    out.push_str(&text[copied..at]);
                    out.push_str(REDACTED);
                    count += 1;
                    i = at + len;
                    copied = i;
                    continue;
                }
            }
        }
        i += 1;
    }
    out.push_str(&text[copied..]);
    (out, count)
}

/// Pass 6: the body of a PEM or PGP private key, line for line, also when code puts
/// it together from strings.
fn private_keys(text: &str) -> (String, usize) {
    key_blocks(text, false)
}

/// `taken`: parts of these lines can be [`REDACTED`] already, by `key_runs`.
fn key_blocks(text: &str, taken: bool) -> (String, usize) {
    // Where the first mark in `text` ends, a PGP block's included.
    let mark = |text: &str| {
        let ends =
            ["PRIVATE KEY-----", "PRIVATE KEY BLOCK-----"].map(|m| Some(text.find(m)? + m.len()));
        ends.into_iter().flatten().min()
    };
    if mark(text).is_none() {
        return (text.to_string(), 0);
    }
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut inside = false;
    // Where in `out` the lines that may be the rest of a key begin: a program
    // that shortens long output can have cut the opening mark away.
    let mut maybe: Option<usize> = None;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        let closes = body.contains("-----END ") && mark(body).is_some();
        if let (true, false, false, Some(from)) =
            (closes, inside, body.contains("-----BEGIN "), maybe)
        {
            let lines = out[from..].split_inclusive('\n').count();
            out.truncate(from);
            out.push_str(&format!("{REDACTED}\n").repeat(lines));
            count += 1;
        }
        let whole = body.trim();
        let key = whole.len() >= 16 && !inside && whole.bytes().all(credential_char);
        maybe = key.then(|| maybe.unwrap_or(out.len()));
        // The part of the line that may be key: after the opening mark,
        // before the closing one.
        let opens = body
            .find("-----BEGIN ")
            .and_then(|at| Some(at + mark(&body[at..])?));
        if opens.is_none() && !inside {
            out.push_str(line);
            continue;
        }
        let start = opens.unwrap_or(0);
        let end = body[start..].find("-----END ").map(|n| start + n);
        count += usize::from(opens.is_some());
        let part = &body[start..end.unwrap_or(body.len())];
        let (key, cut_short) = key_in(part, taken);
        out.push_str(&body[..start]);
        match key {
            Some((from, to)) => {
                out.push_str(&part[..from]);
                out.push_str(REDACTED);
                out.push_str(&part[to..]);
            }
            None => out.push_str(part),
        }
        out.push_str(&line[start + part.len()..]);
        inside = end.is_none() && !cut_short;
    }
    (out, count)
}

/// Where the marks around a private key end in `text`, also those that lost
/// their first letters.
fn key_marks(text: &str) -> Vec<usize> {
    let ends = ["KEY-----", "KEY BLOCK-----"];
    let all = ends.into_iter().flat_map(|end| text.match_indices(end));
    all.filter(|(at, _)| !text[..*at].ends_with("PUBLIC "))
        .map(|(at, end)| at + end.len())
        .collect()
}

/// Before the next pass: the lines of a key near one of its marks, also when they do not stand alone. Another program can have shortened the key,
/// and a caller can have put words on its lines. Not for files, where the next
/// worker needs what looks like a key and is none.
fn key_runs(text: &str) -> (String, usize) {
    /// More than the longest key in use, in bytes.
    const NEAR: usize = 8 * 1024;
    /// Shorter than a full line of any key.
    const LINE: usize = 40;
    let mut marks = key_marks(text);
    if marks.is_empty() {
        return (text.to_string(), 0);
    }
    marks.sort_unstable();
    let near = |at: usize| {
        let next = marks.partition_point(|mark| *mark < at);
        let around = marks[next.saturating_sub(1)..].iter().take(2);
        around.into_iter().any(|mark| mark.abs_diff(at) <= NEAR)
    };
    let bytes = text.as_bytes();
    let base64 = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'/');
    // Every run of key characters, and whether it is a line of a key.
    let mut runs: Vec<(usize, usize, bool)> = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let mut from = i;
        while i < bytes.len() && base64(bytes[i]) {
            i += 1;
        }
        // The `n` of an escaped line break is not part of the run.
        if from < i && text[..from].ends_with('\\') && matches!(bytes[from], b'n' | b'r') {
            from += 1;
        }
        if from < i {
            // Padding, not the `=` of `NAME=value`.
            let pad = bytes[i..].iter().take_while(|c| **c == b'=').count();
            if !bytes.get(i + pad).is_some_and(u8::is_ascii_alphanumeric) {
                i += pad;
            }
            let run = &text[from..i];
            let has = |kind: fn(&u8) -> bool| run.bytes().any(|c| kind(&c));
            let line = run.len() >= LINE
                && has(u8::is_ascii_uppercase)
                && has(u8::is_ascii_lowercase)
                && has(u8::is_ascii_digit)
                && near(from)
                && !is_public(text, from);
            runs.push((from, i, line));
        }
        i += 1;
    }
    // The short first or last line of a key, next to a line of it.
    let part = |(from, to, _): (usize, usize, bool)| {
        let run = &bytes[from..to];
        (4..LINE).contains(&run.len())
            // Not a name: `PORT=`, `sha512-`. A mark may follow, though.
            && (!text[to..].starts_with(['=', '-', '_', ':', '@'])
                || text[to..].starts_with("-----"))
            && run.iter().any(u8::is_ascii_alphabetic)
            && (run.iter().any(|c| !c.is_ascii_alphabetic())
                || run[1..].iter().any(u8::is_ascii_uppercase))
    };
    let joined = |a: (usize, usize, bool), b: (usize, usize, bool)| {
        let between = text[a.1..b.0].replace("\\n", "").replace("\\r", "");
        between
            .chars()
            .all(|c| c.is_whitespace() || "\\\"'`+".contains(c))
    };
    for i in 1..runs.len() {
        if runs[i - 1].2 && !runs[i].2 {
            runs[i].2 = part(runs[i]) && joined(runs[i - 1], runs[i]);
        }
    }
    for i in (1..runs.len()).rev() {
        if runs[i].2 && !runs[i - 1].2 {
            runs[i - 1].2 = part(runs[i - 1]) && joined(runs[i - 1], runs[i]);
        }
    }
    let mut out = String::with_capacity(text.len());
    let (mut count, mut copied) = (0, 0);
    for (from, to, _) in runs.into_iter().filter(|run| run.2) {
        out.push_str(&text[copied..from]);
        out.push_str(REDACTED);
        count += 1;
        copied = to;
    }
    out.push_str(&text[copied..]);
    (out, count)
}

/// Whether the long run at `at` is one anybody may read: a checksum, an SSH
/// public key, or a line of a certificate or a PEM public key.
fn is_public(text: &str, at: usize) -> bool {
    let mut from = at.saturating_sub(8 * 1024);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let before = &text[from..at];
    let word = before
        .rsplit(|c: char| c.is_whitespace() || "\"'`,=(".contains(c))
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let checksum = ["sha256", "sha384", "sha512"];
    if checksum.iter().any(|name| word.starts_with(name)) {
        return true;
    }
    if text[at..].starts_with("AAAA") {
        let kind = before.split_whitespace().next_back().unwrap_or("");
        return ["ssh-", "ecdsa-", "sk-"].iter().any(|k| kind.contains(k));
    }
    // Its block has to close: after one cut short, a key can follow.
    let label = |mark: &str, at: usize| {
        let name = text[at..].strip_prefix(mark)?.split("-----").next()?;
        (name.ends_with("CERTIFICATE") || name.ends_with("PUBLIC KEY")).then_some(name)
    };
    let opened = before.rfind("-----BEGIN ").map(|n| from + n);
    let next = text[at..].find("-----").map(|n| at + n);
    let (Some(opened), Some(next)) = (opened, next) else {
        return false;
    };
    label("-----BEGIN ", opened).is_some_and(|name| label("-----END ", next) == Some(name))
}

/// Where the key material is in `part` of a line inside a key, without the
/// quotes, line breaks and operators around it; and whether the line shows
/// that the key was cut short.
fn key_in(part: &str, taken: bool) -> (Option<(usize, usize)>, bool) {
    let around = |c: char| c.is_whitespace() || "\"'`+,;()[]\\.…".contains(c);
    let mut from = part.len() - part.trim_start_matches(around).len();
    // An escaped break in front: `\nMIIE...`.
    while part[..from].ends_with('\\') && part[from..].starts_with(['n', 'r']) {
        from += 1;
        from += part[from..].len() - part[from..].trim_start_matches(around).len();
    }
    let mut to = from + part[from..].trim_end_matches(around).len();
    while part[from..to].ends_with("\\n") || part[from..to].ends_with("\\r") {
        to -= 2;
        to = from + part[from..to].trim_end_matches(around).len();
    }
    let core = &part[from..to];
    if core.is_empty() {
        return (None, false);
    }
    // Breaks escaped inside a key written on one line.
    let rest = match taken {
        true => core.replace(REDACTED, ""),
        false => core.to_string(),
    };
    if rest.bytes().all(|c| credential_char(c) || c == b'\\') {
        return (Some((from, to)), false);
    }
    // `Proc-Type: 4,ENCRYPTED` belongs to a key; other text does not.
    (None, !core.contains(": "))
}

/// Replace each match `find` reports at a byte: the offset of the secret
/// from there, and its length.
fn replace_at(
    text: &str,
    find: impl Fn(&[u8], usize) -> Option<(usize, usize)>,
) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let (mut count, mut copied, mut i) = (0, 0, 0);
    while i < bytes.len() {
        if let Some((from, len)) = find(bytes, i) {
            out.push_str(&text[copied..i + from]);
            out.push_str(REDACTED);
            count += 1;
            i += from + len;
            copied = i;
        } else {
            i += 1;
        }
    }
    out.push_str(&text[copied..]);
    (out, count)
}

/// Pass 7: a JSON web token, three dotted parts that start as `{"` encodes,
/// and the path of a Slack webhook, which is all it takes to post.
fn web_tokens(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        const HOOK: &[u8] = b"hooks.slack.com/services/";
        if bytes[i..].starts_with(HOOK) {
            let len = run(bytes, i + HOOK.len(), |c| token_char(c) || c == b'/');
            return (len >= 20).then_some((HOOK.len(), len));
        }
        if !bytes[i..].starts_with(b"eyJ") || (i > 0 && word_char(bytes[i - 1])) {
            return None;
        }
        let len = run(bytes, i, |c| token_char(c) || c == b'.');
        let dots = bytes[i..i + len].iter().filter(|c| **c == b'.').count();
        (len >= 30 && dots >= 2).then_some((0, len))
    })
}

/// Pass 8: the password of `scheme://user:password@host`.
fn url_passwords(text: &str) -> (String, usize) {
    replace_at(text, |bytes, i| {
        if !bytes[i..].starts_with(b"://") {
            return None;
        }
        let part = |c: u8| {
            c.is_ascii_graphic() && !matches!(c, b'/' | b'@' | b'"' | b'\'' | b'<' | b'{' | b'$')
        };
        let user = bytes[i + 3..]
            .iter()
            .take_while(|c| part(**c) && **c != b':')
            .count();
        let at = 3 + user + 1;
        if bytes.get(i + at - 1) != Some(&b':') {
            return None;
        }
        let len = bytes[i + at..].iter().take_while(|c| part(**c)).count();
        (len >= 3 && bytes.get(i + at + len) == Some(&b'@')).then_some((at, len))
    })
}

/// What the name of a variable that holds a secret ends in.
const SECRET_SUFFIXES: [&str; 5] = ["_key", "_token", "_secret", "_password", "_passwd"];

fn secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_SUFFIXES.iter().any(|s| name.ends_with(s))
}

/// The secrets in this process's own environment, longest first. The daemon
/// gets its master key and tokens this way, and a hex key has no shape that
/// tells it from a hash.
fn own_secrets() -> &'static [String] {
    static OWN: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    OWN.get_or_init(|| secrets_of(std::env::vars_os()))
}

fn secrets_of(vars: impl Iterator<Item = (std::ffi::OsString, std::ffi::OsString)>) -> Vec<String> {
    let mut out: Vec<String> = vars
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, value)| secret_name(name) && value.len() >= 16 && !value.contains('/'))
        .map(|(_, value)| value)
        .collect();
    out.sort_by_key(|v| std::cmp::Reverse(v.len()));
    out.dedup();
    out
}

/// Pass 5: the value of `SOME_KEY=`, `"some_token": "..."` or a property
/// list's `<key>SOME_KEY</key><string>...`. Short or digitless values are
/// kept unless the name is written as an environment variable, so a
/// `cache_key: String` in code stays readable.
fn suffixed_values(text: &str) -> (String, usize) {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut count = 0;
    let mut copied = 0;
    let mut i = 0;
    while i < bytes.len() {
        let len = run(bytes, i, word_char);
        if len == 0 {
            i += 1;
            continue;
        }
        let name = &text[i..i + len];
        i += len;
        if !secret_name(name) {
            continue;
        }
        let mut at = i;
        if text[at..].starts_with("</key>") {
            at += "</key>".len();
            at += run(bytes, at, |c| c.is_ascii_whitespace());
            if !text[at..].starts_with("<string>") {
                continue;
            }
            at += "<string>".len();
        } else {
            // Quotes may be escaped: JSON inside JSON.
            let quoting = |c: u8| matches!(c, b'"' | b'\'' | b'\\');
            at += run(bytes, at, quoting);
            at += run(bytes, at, |c| c == b' ');
            if !matches!(bytes.get(at), Some(b'=' | b':')) {
                continue;
            }
            at += 1;
            at += run(bytes, at, |c| c == b' ');
            at += run(bytes, at, quoting);
        }
        let len = run(bytes, at, credential_char);
        let value = &text[at..at + len];
        let variable = !name.bytes().any(|c| c.is_ascii_lowercase());
        // `DB_PASSWORD=changeme` is one without a digit.
        let password = variable && name.contains("PASSW");
        let opaque = (password || value.bytes().any(|c| c.is_ascii_digit()))
            && !value.contains("::")
            && !value.starts_with('=')
            && (password || !readable(value));
        if opaque && len >= if variable { 8 } else { 16 } {
            out.push_str(&text[copied..at]);
            out.push_str(REDACTED);
            count += 1;
            i = at + len;
            copied = i;
        }
    }
    out.push_str(&text[copied..]);
    (out, count)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Wherever a cut falls in or around a secret, no part of its value is
    /// left once the text is redacted.
    #[test]
    fn a_cut_through_a_secret_leaves_none_of_it() {
        const MAX: usize = 160;
        let value = "aB3dE5fG7hJ9kL2m".repeat(2);
        let parts: Vec<&str> = (0..=value.len() - 4).map(|i| &value[i..i + 4]).collect();
        let gone = |text: String| {
            for text in [
                text.clone(),
                format!("exit 3: {text}"),
                text.split_whitespace().collect::<Vec<_>>().join(" "),
                format!("Every rung is spent (3): {text}. How should it go on?"),
                format!("{}...", start_of(&text, MAX / 2).unwrap_or(text)),
            ] {
                let left = redact(&text).text;
                assert!(!parts.iter().any(|p| left.contains(p)), "{text}\n{left}");
            }
        };
        for secret in [
            format!("used ghp_{value} now"),
            format!("open postgres://bob:{value}@db.example/x now"),
            format!("deploy --token {value} --prod"),
            format!("{{\"password\": \"{value}\", \"n\": 1}}"),
            format!("Authorization: Bearer {value} sent"),
            format!("API_TOKEN={value} make"),
            format!("GET /x?access_token={value}&n=1"),
            format!("-----BEGIN PRIVATE KEY-----\n{value}\n{value}\n-----END PRIVATE KEY-----"),
            format!("\n-----BEGIN PRIVATE KEY-----\n{value}{value}\n-----END PRIVATE KEY-----\n"),
            format!(
                "\"-----BEGIN PRIVATE KEY-----\\n{value}\\n{value}\\n-----END PRIVATE KEY-----\""
            ),
        ] {
            for at in 0..=secret.len() {
                for fill in ["w ", "語"] {
                    let fill = |n: usize| fill.repeat(n).chars().take(n).collect::<String>();
                    let text = format!("{} {secret} {}", fill(MAX - at), fill(MAX));
                    let kept = start_of(&text, MAX).unwrap();
                    gone(format!("{kept}..."));
                    gone(format!("{kept}…"));
                    gone(kept);
                    let text = format!("{} {secret} {}", fill(MAX), fill(MAX - at));
                    gone(format!("...{}", end_of(&text, MAX).unwrap()));
                }
            }
        }
        // The start of a long key is out of the kept part.
        let key = format!(
            "-----BEGIN PRIVATE KEY-----\n{}-----END PRIVATE KEY-----",
            format!("{value}\n").repeat(40)
        );
        gone(end_of(&key, MAX).unwrap());
    }

    /// A key another program shortened, in the words callers put around it.
    #[test]
    fn a_key_with_a_mark_missing_goes_whatever_shares_its_line() {
        let line = "aB3dE5fG7hJ9kL2m".repeat(4);
        let last = "Zq8vLw3nRt6yXc5=";
        let (begin, end) = (
            "-----BEGIN RSA PRIVATE KEY-----",
            "-----END RSA PRIVATE KEY-----",
        );
        for key in [
            format!("{begin}\n{line}"),
            format!("{begin}\n{line}\n{line}\n{last}"),
            format!("{begin}\\n{line}\\n{last}"),
            format!("{begin}\nProc-Type: 4,ENCRYPTED\n\n{line}\n{last}"),
            format!("{begin}\\nProc-Type: 4,ENCRYPTED\\n\\n{line}\\n{last}\\n{end}"),
            format!("{line}\n{end}"),
            format!("{last}\n{line}\n{line}\n{end}"),
            format!("{line}\\n{last}\\n{end}"),
            format!("PRIVATE KEY-----\n{line}\n{last}"),
            format!("{begin}\\\\n{line}\\\\n{last}"),
            format!("-----BEGIN CERTIFICATE-----\n{line}\n{line}\n{last}\n{end}"),
            format!("-----BEGIN CERTIFICATE-----\nx\n-----END CERTIFICATE-----\n{line}\n{end}"),
        ] {
            for text in [
                key.clone(),
                format!("exit 3: {key}"),
                format!("Every rung is spent (3): {key}…. How should it go on?"),
                format!("x: {} refused", key.replace('\n', " ")),
            ] {
                let left = redact(&text).text;
                assert!(!left.contains("aB3d") && !left.contains("Zq8v"), "{left}");
                assert_eq!(redact(&left).text, left);
                // A mangled certificate on one line takes the line's rest.
                if key.contains("CERTIFICATE") {
                    continue;
                }
                for word in ["exit 3", "How should it go on?", "refused"] {
                    assert_eq!(text.contains(word), left.contains(word), "{left}");
                }
            }
        }
        // What is no key stays, right beside one.
        let key = format!("{begin}\n{line}\n{last}\n{end}");
        let open = "0Pq1Rs2Tu3Vw".repeat(5);
        for public in [
            format!("-----BEGIN CERTIFICATE-----\n{open}\n{open}\n-----END CERTIFICATE-----"),
            format!("-----BEGIN PUBLIC KEY-----\n{open}\n-----END PUBLIC KEY-----"),
            format!("integrity: sha512-{open}=="),
            format!("ssh-ed25519 AAAA{open} me@host"),
            "PORT=8080\nHOST=web1".to_string(),
            "[\"a\", 12345, true]".to_string(),
        ] {
            for text in [format!("{key}\n{public}"), format!("{public}\n{key}")] {
                let left = redact(&text).text;
                assert!(left.contains(&public), "{left}");
                assert!(!left.contains("aB3d") && !left.contains("Zq8v"), "{left}");
            }
        }
        // Also before a key that lost its opening mark.
        for public in [
            format!("sha512-{open}=="),
            format!("ssh-ed25519 AAAA{open}"),
        ] {
            let left = redact(&format!("{public}\n{line}\n{end}")).text;
            assert!(left.contains(&public) && !left.contains("aB3d"), "{left}");
        }
        // After a key cut short, where a short last line would be.
        let left = redact(&format!("{begin}\n{line}\nsha512-{open}== listed")).text;
        assert!(left.contains(&format!("sha512-{open}==")), "{left}");
        // A last line that looks like a word, inside a key.
        let left = redact(&format!("{begin}\n{line}\nabcdefgh\n{end}")).text;
        assert!(!left.contains("abcdefgh"), "{left}");
        let left = redact(&format!("API_TOKEN={open}\nPORT=8080\nHOST=web1\n{key}")).text;
        assert!(left.contains("\nPORT=8080\nHOST=web1\n"), "{left}");
        for text in [
            format!("-----BEGIN PUBLIC KEY-----\n{line}\n-----END PUBLIC KEY-----"),
            format!("integrity sha512-{line}"),
            format!("{begin} {} {line}", "w ".repeat(5_000)),
        ] {
            assert!(redact(&text).text.contains(&line), "{text}");
        }
    }

    /// A key pass must not take a stretch out of another secret.
    #[test]
    fn a_secret_beside_a_private_key_goes_whole() {
        let run = "aB3dE5fG7hJ9kL2m".repeat(3);
        for value in [
            format!("Qx7Zq8v_{run}-Zq8vRt6y"),
            format!("Zq8v-{run}_Zq8v-{run}"),
            format!("Zq8vRt6y.{run}_Zq8v"),
        ] {
            for secret in [
                format!("deploy --token {value} --prod"),
                format!("Authorization: Bearer {value}"),
                format!("open postgres://bob:{value}@db.example/x"),
                format!("{{\"password\": \"{value}\"}}"),
                format!("password: {value}"),
                format!("API_TOKEN={value} make"),
                format!("curl -u bob:{value} https://host.example"),
                format!("GET /x?access_token={value}&n=1"),
                format!("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.{run}_Zq8v-{run}"),
            ] {
                let alone = redact(&secret).text;
                for text in [
                    format!("{secret}\nnot a -----BEGIN PRIVATE KEY----- here"),
                    format!("a -----BEGIN PRIVATE KEY----- here\\n{secret}"),
                    format!(
                        "-----BEGIN PRIVATE KEY-----\n{run}\n-----END PRIVATE KEY-----\n{secret}"
                    ),
                ] {
                    let left = redact(&text).text;
                    assert!(left.contains(&alone), "{alone}\n{left}");
                }
            }
        }
    }

    /// The next worker applies these as patches.
    #[test]
    fn a_file_keeps_what_only_looks_like_a_key() {
        let run = "aB3dE5fG7hJ9kL2m".repeat(4);
        let key = "-----BEGIN PRIVATE KEY-----\nshort1\n-----END PRIVATE KEY-----";
        for name in ["a.yaml", "a.txt", "a.json", "a.env", "a.rs"] {
            let text = format!("{key}\ncert: sum-{run}\nPORT=8080\n");
            let left = redact_file(name, &text).text;
            assert!(left.contains(&run) && left.contains("PORT=8080"), "{left}");
        }
    }

    #[test]
    fn a_cut_that_meets_no_secret_keeps_the_text_as_written() {
        assert_eq!(start_of("short", 5), None);
        assert_eq!(end_of("short", 5), None);
        assert_eq!(start_of("one two", 5).unwrap(), "one t");
        assert_eq!(end_of("one two", 5).unwrap(), "e two");
        assert_eq!(start_of("日曜日は何時に開く", 4).unwrap(), "日曜日は");
        assert_eq!(end_of("日曜日は何時に開く", 4).unwrap(), "時に開く");
        // A whole secret inside the cut stays, for the later redaction.
        let text = format!("--token {} {}", "0f1e2d3c".repeat(4), "w ".repeat(100));
        assert_eq!(start_of(&text, 100).unwrap(), text[..100]);
    }

    #[test]
    fn every_string_of_a_json_value_is_redacted_and_a_named_one_goes_whole() {
        let mut value = serde_json::json!({
            "runs": [{"evidence": "deploy --token 0f1e2d3c0f1e2d3c0f1e2d3c0f1e2d3c", "n": 3}],
            "password": "correct horse",
            "path": "/data/run-logs/a.jsonl",
        });
        redact_value(&mut value);
        assert_eq!(
            value,
            serde_json::json!({
                "runs": [{"evidence": "deploy --token <redacted>", "n": 3}],
                "password": "<redacted>",
                "path": "/data/run-logs/a.jsonl",
            })
        );
    }

    /// The daemon's own settings, as a service file, a shell line, a process
    /// listing and a JSON dump inside a JSON string write them.
    #[test]
    fn the_value_of_a_variable_named_as_a_secret_goes() {
        let hex = "0f1e2d3c".repeat(8);
        for (line, want) in [
            (
                format!("RUSTYKRAB_MASTER_KEY={hex} run"),
                "RUSTYKRAB_MASTER_KEY=<redacted> run".to_string(),
            ),
            (
                format!(r#"{{"RUSTYKRAB_AUTH_TOKEN": "{hex}"}}"#),
                r#"{"RUSTYKRAB_AUTH_TOKEN": "<redacted>"}"#.into(),
            ),
            (
                format!(r#"{{\"RUSTYKRAB_AUTH_TOKEN\":\"{hex}\"}}"#),
                r#"{\"RUSTYKRAB_AUTH_TOKEN\":\"<redacted>\"}"#.into(),
            ),
            (
                format!("<key>RUSTYKRAB_MASTER_KEY</key>\n  <string>{hex}</string>"),
                "<key>RUSTYKRAB_MASTER_KEY</key>\n  <string><redacted></string>".into(),
            ),
            (
                "DB_PASSWORD=changeme".into(),
                "DB_PASSWORD=<redacted>".into(),
            ),
            (
                format!("aws_secret_access_key = {hex}"),
                "aws_secret_access_key = <redacted>".into(),
            ),
            (
                format!("let api_key = \"{hex}\";"),
                "let api_key = \"<redacted>\";".into(),
            ),
            (
                "at postgres://app:s3cret@db:5432/x".into(),
                "at postgres://app:<redacted>@db:5432/x".into(),
            ),
            (
                format!(
                    "jwt {}{}",
                    "eyJ", "hbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.abc_def-123"
                ),
                "jwt <redacted>".into(),
            ),
            (
                format!(
                    "-----BEGIN RSA {0}\nMIIEabc+/\nzz9=\n-----END RSA {0}\nafter",
                    "PRIVATE KEY-----"
                ),
                format!(
                    "-----BEGIN RSA {0}\n<redacted>\n<redacted>\n-----END RSA {0}\nafter",
                    "PRIVATE KEY-----"
                ),
            ),
            (
                format!("{}{}", "glpat-", "abcdefghij0123456789"),
                "glpat-<redacted>".into(),
            ),
        ] {
            assert_eq!(redact(&line).text, want, "{line}");
        }
        for plain in [
            "cache_key: String,",
            "let sort_key = 3;",
            "primary_key: crate::store::v2::Identifier",
            "MAX_TOKEN=100",
            "if api_key == other_key_number_123456 {",
            "http://localhost:8080/a@b",
            "https://example.com:443/path",
            "const LINK_TOKEN: &str = NAME;",
        ] {
            assert_eq!(redact(plain).text, plain, "{plain}");
        }
    }

    /// Code has to build after it is redacted.
    #[test]
    fn code_keeps_its_types_and_variables() {
        let hex = "0f1e2d3c".repeat(4);
        let code = "pub password: String,\n    token: Option<String>,\ntoken: string;\n\
             let api_key = config_value_from_env_v2(c);\nlet t = \"token=\";\n\
             authorization: basic_authentication_v2,\npassword: \"\",\n";
        assert_eq!(redact_file("src/a.rs", code).text, code);
        for (line, want) in [
            (
                format!("let api_key = \"{hex}\";"),
                "let api_key = \"<redacted>\";",
            ),
            (
                format!("export SERVICE_API_KEY={hex}"),
                "export SERVICE_API_KEY=<redacted>",
            ),
            (format!("  secret: {hex}"), "  secret: <redacted>"),
            ("DB_PASSWORD=changeme".into(), "DB_PASSWORD=<redacted>"),
            (
                format!("h(\"Authorization\", \"Bearer {hex}\")"),
                "h(\"Authorization\", \"Bearer <redacted>\")",
            ),
        ] {
            assert_eq!(redact_file("src/a.rs", &line).text, want, "{line}");
        }
        let key = format!(
            "let t = \"token=\n\";\n-----BEGIN {0}\nMIIEabc1\n-----END {0}\n",
            "PRIVATE KEY-----"
        );
        let got = redact_file("src/a.rs", &key).text;
        assert!(!got.contains("MIIEabc1"), "{got}");
        assert_eq!(got.lines().count(), key.lines().count());
    }

    /// However a language or a settings file writes it down.
    #[test]
    fn a_secret_written_into_any_kind_of_file_goes() {
        let hex = "0f1e2d3c".repeat(4);
        for (file, line) in [
            ("a.rs", "let api_key = \"@\";"),
            ("a.rs", "const API_KEY: &str = \"@\";"),
            ("a.rs", "let auth_token: String = \"@\".into();"),
            ("a.rs", "let auth_token = Some(String::from(\"@\"));"),
            ("a.rs", "req.header(\"X-Api-Key\", \"@\")"),
            ("a.rs", "    api_key:\n        \"@\","),
            ("a.rs", "// run with SERVICE_API_KEY=@ ./cmd"),
            ("a.rs", "let line = \"SERVICE_API_KEY=@\";"),
            ("a.rs", "let body = \"{\\\"token\\\":\\\"@\\\"}\";"),
            ("a.ts", "const apiKey: string = \"@\";"),
            ("a.ts", "  clientSecret: '@',"),
            ("a.ts", "const token = `@`;"),
            ("a.py", "login(password=\"@\")"),
            ("a.py", "os.environ[\"SERVICE_API_KEY\"] = \"@\""),
            ("a.py", "os.getenv(\"SERVICE_API_KEY\", \"@\")"),
            ("a.py", "SECRET_KEY = b\"@\""),
            ("a.go", "secretKey := \"@\""),
            ("a.sql", "-- PASSWORD=@"),
            ("a.md", "curl -H 'X-Api-Key: @' https://api.example.com"),
            ("a.md", "    mysql --password=@ db"),
            (".env", "SERVICE_API_KEY=@ # prod"),
            (".env", "SERVICE_API_KEY=@\r"),
            (".env", "export SERVICE_TOKEN=@;"),
            ("run.sh", "DEPLOY_TOKEN=@ ./deploy.sh"),
            ("run.sh", "curl -H \"X-Api-Key: @\" https://api.example.com"),
            ("Dockerfile", "ENV SERVICE_TOKEN=@"),
            ("compose.yml", "      - SERVICE_SECRET=@"),
            ("compose.yml", "- name: SERVICE_API_KEY\n  value: \"@\""),
            ("a.toml", "client_secret = \"@\""),
            ("a.rs", "client.bearer_auth(\"@\")"),
            ("a.rs", "login.password(\"@\")"),
            (
                "a.rs",
                "map.insert(\"api_key\".to_string(), \"@\".to_string());",
            ),
            ("a.c", "#define API_KEY \"@\""),
            ("a.ts", "process.env[\"API_KEY\"] ||= \"@\""),
            ("a.xml", "<password>@</password>"),
            (".netrc", "machine x login app password @"),
            ("run.sh", "curl -u app:@ https://api.example.com"),
            ("run.sh", "docker login -u app -p @ registry.example.com"),
            ("run.sh", "sshpass -p '@' ssh app"),
            ("run.sh", "mysql -u app -p@ db"),
            (
                "run.sh",
                "curl -H 'Authorization: Token @' https://api.example.com",
            ),
            ("a.sql", "CREATE USER app IDENTIFIED BY '@';"),
            ("a.go", "const APIKey string = \"@\""),
            ("a.go", "var jwtSecret = []byte(\"@\")"),
            ("a.ts", "const k = process.env.API_KEY || \"@\";"),
            ("a.ts", "const k = process.env.API_KEY ?? \"@\";"),
            ("a.ts", "auth: { user: 'app', pass: '@' }"),
            ("a.rs", "env::var(\"API_KEY\").unwrap_or(\"@\".into())"),
            (
                "a.rs",
                "static SECRET: LazyLock<String> = LazyLock::new(|| \"@\".into());",
            ),
            ("a.py", "KEY = os.getenv(\"API_KEY\") or \"@\""),
            ("a.py", "API_TOKEN = (\n    \"@\"\n)"),
            ("a.py", "SECRET = \"\"\"\n@\n\"\"\""),
            ("a.c", "static const char API_KEY[] = \"@\";"),
            ("a.cs", "public string ApiKey { get; set; } = \"@\";"),
            ("config.json", "\"ghcr.io\": { \"auth\": \"@\" }"),
            ("kubeconfig", "    client-key-data: @"),
            (".netrc", "machine x\n  login app\n  password @"),
            ("a.yml", "password: |\n  @"),
            ("a.properties", "service.api.key=@"),
            ("a.md", "The API key is @."),
            ("a.md", "- **Password:** @"),
            ("a.md", "- **API token**: `@`"),
            ("a.txt", "https://hooks.slack.com/services/T0000/B0000/@"),
            ("a.cs", "\"Server=x;Database=y;User Id=sa;Password=@;\""),
            ("a.py", "connect(\"host=x user=y password=@ dbname=z\")"),
            ("a.ts", "Authorization: 'Token @',"),
            ("a.ts", "apiKey: process.env.API_KEY ?? '@',"),
            ("a.ts", "apiKey: process.env.API_KEY || '@',"),
            ("a.ts", "apiKey: config.key ?? '@',"),
            ("a.ts", "password: process.env.DB_PASSWORD || \"@\""),
            (
                "a.py",
                "p.add_argument(\"--api-key\", type=str, default=\"@\")",
            ),
            ("a.py", "SECRET_KEY = config(\"SECRET_KEY\", default=\"@\")"),
            ("a.py", "api_key: str = field(default=\"@\")"),
            ("a.ts", "API_KEY: z.string().default(\"@\"),"),
            (
                "a.rs",
                "#[arg(long, env = \"API_KEY\", default_value = \"@\")]",
            ),
            ("a.md", "Use the API key `@` for tests."),
            ("a.md", "Log in with password `@`."),
            ("a.md", "| API_KEY | @ |"),
            ("a.md", "| `API_KEY` | `@` |"),
            ("run.sh", "aws configure set aws_secret_access_key @"),
            ("run.sh", "gh secret set API_KEY --body \"@\""),
            ("a.asc", "-----BEGIN PGP #\n\n@\n=aB3d\n-----END PGP #"),
        ] {
            let line = line
                .replace('@', &hex)
                .replace("PGP #", "PGP PRIVATE KEY BLOCK-----");
            let got = redact_file(file, &line).text;
            assert!(
                !got.contains(&hex) && got.contains(REDACTED),
                "{file}: {got}"
            );
            assert_eq!(got.lines().count(), line.lines().count(), "{got}");
        }
        for (file, line, want) in [
            ("a.yml", "  password: hunter22", "  password: <redacted>"),
            (
                "a.yml",
                "password: correct horse staple # x",
                "password: <redacted> # x",
            ),
            (
                "a.yml",
                "password: \"correct horse staple\"",
                "password: \"<redacted>\"",
            ),
            ("a.ts", "password: 'swordfish',", "password: '<redacted>',"),
            ("a.ini", "password = hunter22", "password = <redacted>"),
            (
                "run.sh",
                "mysql --password=hunter22 db",
                "mysql --password=<redacted> db",
            ),
            (
                "a.sql",
                "CREATE USER app PASSWORD 'hunter22';",
                "CREATE USER app PASSWORD '<redacted>';",
            ),
            (
                "a.env",
                "DB_PASSWORD=\"Pa$$w0rd1\"",
                "DB_PASSWORD=\"<redacted>\"",
            ),
        ] {
            assert_eq!(redact_file(file, line).text, want);
        }
        let pieces =
            "K = ('-----BEGIN #\\n'\n     'MIIEabc1\\n' +\n     'zz9=\\n-----END #')\nafter()\n"
                .replace('#', "PRIVATE KEY-----");
        let got = redact_file("a.py", &pieces).text;
        assert!(!got.contains("MIIE") && !got.contains("zz9"), "{got}");
        assert!(got.ends_with("')\nafter()\n"), "{got}");
    }

    /// The same shapes in what an agent printed or typed.
    #[test]
    fn a_secret_in_a_transcript_goes_however_it_is_written() {
        for (line, want) in [
            ("password = hunter22", "password = <redacted>"),
            ("mysql --password=hunter22", "mysql --password=<redacted>"),
            (
                "const apiKey: string = \"a1b2c3d4\";",
                "const apiKey: string = \"<redacted>\";",
            ),
            (
                "os.environ[\"X_TOKEN\"] = \"a1b2c3d4\"",
                "os.environ[\"X_TOKEN\"] = \"<redacted>\"",
            ),
        ] {
            assert_eq!(redact(line).text, want);
        }
        let code = "token = secrets.token_urlsafe(32)\napi_key = config.api_key\npassword = form.password2";
        assert_eq!(redact(code).text, code);
    }

    /// A key whose opening mark was cut away by whoever shortened the output.
    #[test]
    fn the_rest_of_a_cut_private_key_goes() {
        let line = "MIIEpAIBAAKCAQEA0f1e2d3c4b5a69780f1e2d3c4b5a6978";
        let text = format!("failed:\n{line}\n{line}\n-----END RSA PRIVATE KEY-----\nend\n");
        assert_eq!(
            redact(&text).text,
            "failed:\n<redacted>\n<redacted>\n-----END RSA PRIVATE KEY-----\nend\n"
        );
    }

    /// One line may be a whole minified file.
    #[test]
    fn a_long_line_of_names_is_read_in_time() {
        for unit in [
            "\"token\":1,",
            "token:",
            "password token ",
            "token = ",
            "login password ",
            "`token` ",
        ] {
            let text = unit.repeat(40_000 / unit.len());
            let began = std::time::Instant::now();
            redact(&text);
            redact_file("a.rs", &text);
            redact_file("a.env", &text);
            assert!(
                began.elapsed().as_secs() < 10,
                "{unit}: {:?}",
                began.elapsed()
            );
        }
    }

    /// What only names a secret, or stands where one would.
    #[test]
    fn a_file_keeps_what_is_no_secret() {
        for (file, line) in [
            (
                "a.rs",
                "let secret = Secret::from_env(\"APP_SECRET_NAME_2\");",
            ),
            (
                "a.rs",
                "let refresh_token = resp.json::<Tok2>()?.refresh_token;",
            ),
            (
                "a.rs",
                "    token: session.access_token_v2_from_store_or_env,",
            ),
            (
                "a.rs",
                "match key { \"token\" => self.token = value, _ => {} }",
            ),
            (
                "a.rs",
                "const TOKENS: [&str; 2] = [\"access_token\", \"refresh_token\"];",
            ),
            ("a.py", "api_key = os.environ[\"SERVICE_API_KEY\"]"),
            (
                "a.py",
                "def f(token: str = \"\", *, api_key: str | None = None) -> str:",
            ),
            ("a.py", "CACHE_KEY = f\"{prefix}:v2:{name}\""),
            ("a.py", "S3_KEY = \"reports/2026/12/summary.csv\""),
            ("a.ts", "const STORAGE_KEY = \"folio.sidebar.v2\";"),
            ("a.ts", "const token = req.headers[\"x-api-key\"] ?? \"\";"),
            ("a.ts", "password: \"Must be at least 8 characters\","),
            (
                "a.ts",
                "<input type=\"password\" name=\"password\" autocomplete=\"current-password\">",
            ),
            (
                "a.sql",
                "password_hash VARCHAR(255) NOT NULL, api_key CHAR(64)",
            ),
            ("a.yml", "token: ${{ secrets.DEPLOY_TOKEN_2 }}"),
            ("a.yml", "api_key: \"{{ vault_api_key_2 }}\""),
            ("a.yml", "password: string"),
            ("a.rs", "let key = store.get_token(\"app_token_2\");"),
            ("run.sh", "docker run -u 1000:1000 app"),
            ("run.sh", "docker run -p 8080:8080 app"),
            ("run.sh", "mysql -u app -p database_2"),
            ("a.ts", "const name = token || \"anonymous\";"),
            ("a.ts", "token: config.accessToken,"),
            ("a.py", "p.add_argument(\"--api-key\")\np.add_argument(\"--mode\", default=\"fast2026mode\")"),
            ("a.ts", "API_KEY: z.string(), MODE: z.string().default(\"fast2026mode\"),"),
            ("a.py", "log(\"password=%s\", mask(password))"),
            ("a.md", "| `token` | string | The session token |"),
            ("a.md", "The API key `OPENAI_API_KEY` is read once."),
            ("run.sh", "gh secret set API_KEY --body \"$API_KEY\""),
            ("run.sh", "gh pr create --body \"Adds the export\""),
            ("a.ts", "case 'token': return tokenColors[theme2];"),
            ("a.ts", "export const TOKEN_KEY = \"app.auth.token.v2\";"),
            (
                "a.ts",
                "throw new Error(\"Invalid token: expected 3 segments\");",
            ),
            ("a.yml", "token: Secret::from_env("),
            ("a.txt", "Fix token: refresh on 401 instead of 403"),
            ("a.md", "The password is checked by verify_v2, see above."),
            (
                "a.rs",
                "for key in [\"app_password\", \"api_key\", \"credential_ref\"] {",
            ),
            (
                "run.sh",
                "curl -H \"X-Api-Key: $KEY\" --token \"$API_TOKEN\"",
            ),
            ("run.sh", "PASSWORD=$(op read \"op://x/y/z2\")"),
            ("run.sh", "API_KEY=${API_KEY:-}"),
        ] {
            assert_eq!(redact_file(file, line).text, line, "{file}");
        }
    }

    /// Text in any language, at every place a name or a value may be.
    #[test]
    fn text_that_is_not_ascii_is_read_in_every_kind_of_file() {
        let hex = "0f1e2d3c".repeat(4);
        for around in ["é", "—", "漢字", "🔑", "\u{a0}", "e\u{301}"] {
            for file in ["a.rs", "a.env"] {
                let plain =
                    format!("// caf{around}\n{around} token{around}: {around}\n\"{around}\"\n");
                assert_eq!(redact_file(file, &plain).text, plain);
                let line = format!("{around}let api_key = \"{hex}\"; // {around}");
                let want = format!("{around}let api_key = \"<redacted>\"; // {around}");
                assert_eq!(redact_file(file, &line).text, want);
            }
            let phrase = format!("password: \"swordfish{around}\"");
            assert_eq!(
                redact_file("a.rs", &phrase).text,
                "password: \"<redacted>\""
            );
            // Cut anywhere, it is read without a panic.
            let long = format!("{around}token{around}=\"{around}API_KEY: {around}={hex}{around}");
            for (at, _) in long.char_indices() {
                for file in ["a.rs", "a.env"] {
                    redact_file(file, &long[at..]);
                    redact_file(file, &long[..at]);
                }
            }
        }
    }

    #[test]
    fn a_quote_that_never_closes_takes_only_its_own_line() {
        let text = "grep -rn 'token: \"' src\nthe finding\nsay \"hi\"";
        assert_eq!(redact(text).text, text);
    }

    #[test]
    fn only_long_values_of_secret_variables_are_taken_from_the_environment() {
        let vars = [
            ("RUSTYKRAB_MASTER_KEY", "aaaabbbbccccddddeeee"),
            ("SHORT_KEY", "abc"),
            ("KEY_FILE_KEY", "/etc/keys/aaaabbbbcccc"),
            ("HOME", "aaaabbbbccccddddffff"),
        ];
        let got = secrets_of(vars.iter().map(|(k, v)| (k.into(), v.into())));
        assert_eq!(got, ["aaaabbbbccccddddeeee"]);
    }

    /// A fake token in the shape of a real one.
    const FAKE: &str = "7000000001:AAFakeFakeFakeFakeFakeFakeFakeFake_0";

    #[test]
    fn the_getupdates_error_line_loses_its_bot_token() {
        let line = format!(
            "2026-10-13T17:10:36.123456Z ERROR rustykrab_channels::telegram: Telegram getUpdates \
             network error: error sending request for url \
             (https://api.telegram.org/bot{FAKE}/getUpdates?timeout=30) consecutive_errors=1 \
             delay_secs=2"
        );
        let r = redact(&line);
        assert_eq!(r.count, 1);
        assert!(!r.text.contains("AAFake"), "{}", r.text);
        assert!(!r.text.contains("7000000001"), "{}", r.text);
        assert!(
            r.text
                .contains("https://api.telegram.org/bot<redacted>/getUpdates?timeout=30"),
            "{}",
            r.text
        );
        // Everything else on the line is kept.
        assert!(r.text.starts_with("2026-10-13T17:10:36.123456Z ERROR"));
        assert!(r.text.ends_with("consecutive_errors=1 delay_secs=2"));
    }

    #[test]
    fn a_bare_bot_token_goes_too() {
        let r = redact(&format!("TELEGRAM_BOT_TOKEN is {FAKE}."));
        assert_eq!(r.text, "TELEGRAM_BOT_TOKEN is <redacted>.");
        // A time, a port or a ratio is not a token.
        for plain in [
            "at 17:10:36 on port 127.0.0.1:65031",
            "run 123456:abc ended",
            "spent 1000000:1 tokens",
        ] {
            assert_eq!(redact(plain).text, plain);
        }
    }

    #[test]
    fn bearer_and_basic_credentials_are_redacted() {
        let r = redact("Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.e30.abc123_-xyz and more");
        assert_eq!(r.text, "Authorization: Bearer <redacted> and more");
        let r = redact("sent header authorization=Basic dXNlcjpwYXNzd29yZA==");
        assert_eq!(r.text, "sent header authorization=Basic <redacted>");
        assert_eq!(r.count, 1);
        // The word alone, or a short word after it, is prose.
        for plain in ["the bearer of news", "Bearer token missing", "basic setup"] {
            assert_eq!(redact(plain).text, plain, "{plain}");
        }
    }

    #[test]
    fn prefixed_keys_keep_only_their_prefix() {
        // Each fake key is put together at run time, so the source holds
        // no literal a secret scanner would take for a real one.
        let fake = |prefix: &str, body: &str| format!("{prefix}{body}");
        for (secret, kept) in [
            (
                fake("sk-", "ant-api03-AbCdEfGhIjKlMnOpQrStUvWx"),
                "sk-<redacted>",
            ),
            (fake("sk-", "proj-0123456789abcdefghij"), "sk-<redacted>"),
            (fake("sk_live_", "0123456789abcdef"), "sk_live_<redacted>"),
            (
                fake("ghp_", "0123456789abcdefghijABCDEFGHIJ012345"),
                "ghp_<redacted>",
            ),
            (
                fake("github_pat_", "11AAAAAAA0abcdefghijklmn_opqrstuv"),
                "github_pat_<redacted>",
            ),
            (
                fake("xoxb-", "1234567890-abcdefghijklmnop"),
                "xoxb-<redacted>",
            ),
            (fake("AKIA", "IOSFODNN7EXAMPLE"), "AKIA<redacted>"),
        ] {
            let r = redact(&format!("key {secret} used"));
            assert_eq!(r.text, format!("key {kept} used"), "{secret}");
            assert_eq!(r.count, 1, "{secret}");
        }
        // Words that merely start the same way are left alone.
        for plain in [
            "task-list",
            "risk-free-rate",
            "sk-1",
            "desk-0123456789abcdefghij",
        ] {
            assert_eq!(redact(plain).text, plain, "{plain}");
        }
    }

    #[test]
    fn named_values_are_redacted_and_their_names_kept() {
        for (line, want) in [
            (
                "GET /hook?token=abcdef123456&chat=7",
                "GET /hook?token=<redacted>&chat=7",
            ),
            (
                r#"body {"api_key": "live-0123456789", "user": "geoff"}"#,
                r#"body {"api_key": "<redacted>", "user": "geoff"}"#,
            ),
            ("password: hunter2hunter2", "password: <redacted>"),
            ("X-Api-Key: 0123456789abcdef", "X-Api-Key: <redacted>"),
            ("client_secret='s3cr3t-value'", "client_secret='<redacted>'"),
        ] {
            assert_eq!(redact(line).text, want, "{line}");
        }
        // A count of tokens, or a name with no value, is not a secret.
        for plain in [
            "3 iterations, 0 completion reminders, 1000 tokens, 1500 ms",
            "tokens=1000 wall_ms=1500",
            "the token: none",
            "token_budget=60000",
        ] {
            assert_eq!(redact(plain).text, plain, "{plain}");
        }
    }

    #[test]
    fn one_line_with_several_secrets_counts_each() {
        let key = format!("{}{}", "sk-", "ant-api03-AbCdEfGhIjKlMnOpQrStUvWx");
        let r = redact(&format!(
            "url (https://api.telegram.org/bot{FAKE}/sendMessage) Authorization: Bearer \
             abcdefgh12345678 key {key}"
        ));
        assert_eq!(r.count, 3, "{}", r.text);
        for leaked in ["AAFake", "abcdefgh12345678", "AbCdEfGh"] {
            assert!(!r.text.contains(leaked), "{}", r.text);
        }
    }

    #[test]
    fn text_without_secrets_is_unchanged_and_non_ascii_survives() {
        let line = "2026-10-13T17:10:36Z  WARN rustykrab_control: item café-☕ verification failed";
        let r = redact(line);
        assert_eq!(r.text, line);
        assert_eq!(r.count, 0);
        let r = redact(&format!("naïve ☕ bot{FAKE} ☕"));
        assert_eq!(r.text, "naïve ☕ bot<redacted> ☕");
    }
}
