//! What may leave the PC in a log. Three layers:
//!
//! - [`Scrubbed`] is between a program and its log file: [`secrets`] takes out
//!   anything that looks like a sign-in, a ticket or a private server's code,
//!   whoever logged it.
//! - [`detail_allowed`] keeps other people's crates at `info`: some write
//!   passwords and session keys to their `debug` and `trace` messages.
//! - [`Redactor`] is for the diagnostics people send to others: it also takes out
//!   who they are (Windows and Roblox accounts, the PC's name, instance names).
//!
//! None of them replaces not logging a secret in the first place.

use std::borrow::Cow;
use std::io::{self, Write};

use crate::instance::strip_account_prefix;
use crate::roblox::COOKIE_MARK;

/// Stands in for a secret that was taken out.
pub const REMOVED: &str = "<removed>";

/// Names whose value is a secret, in lower case, and whether `name: value`
/// counts as well as `name=value` and `"name": value`.
const SECRET_KEYS: [(&str, bool); 12] = [
    (".roblosecurity", true),
    ("privateserverlinkcode", true),
    ("linkcode", true),
    ("accesscode", true),
    ("authenticationticket", true),
    ("rbx-authentication-ticket", true),
    ("gameinfo", true),
    ("x-csrf-token", true),
    ("?code", false),
    ("&code", false),
    // "password: access is denied" is an error, not a password.
    ("password", false),
    ("cookie", false),
];

/// Where a value ends: these never occur in the secrets above.
fn ends_value(c: char) -> bool {
    c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '"' | '\'' | '`' | '\\' | '&' | ',' | ';' | ')' | ']' | '}' | '<' | '>'
        )
}

/// `text` without what looks like a Roblox sign-in, a sign-in ticket, a private
/// server's code or a password; the text itself when there is none.
pub fn secrets(text: &str) -> Cow<'_, str> {
    // Same length and character boundaries as `text`.
    let lower = text.to_ascii_lowercase();
    let mut cuts: Vec<(usize, usize)> = Vec::new();
    let value_end = |from: usize| {
        text[from..]
            .find(ends_value)
            .map_or(text.len(), |at| from + at)
    };
    for (at, _) in text.match_indices(COOKIE_MARK) {
        cuts.push((at, value_end(at)));
    }
    for (key, colon) in SECRET_KEYS {
        for (at, _) in lower.match_indices(key) {
            if let Some(from) = value_after(&text[at + key.len()..], colon) {
                let from = at + key.len() + from;
                // A password may hold any character: quoted, up to its quote.
                let to = match text[..from].chars().next_back() {
                    Some('"') => quoted_end(text, from),
                    _ => value_end(from),
                };
                if to > from {
                    cuts.push((from, to));
                }
            }
        }
    }
    cut(text, cuts)
}

/// Where the value starts in `rest`, the text after a key; `None` if the key is
/// just a word there.
fn value_after(rest: &str, colon: bool) -> Option<usize> {
    let quotes = rest.len() - rest.trim_start_matches(['\\', '"', '\'']).len();
    let after = &rest[quotes..];
    let separator = after.chars().next()?;
    if !(separator == '=' || separator == ':' && (colon || quotes > 0)) {
        return None;
    }
    let value = after[1..].trim_start_matches([' ', '\\', '"', '\'']);
    Some(rest.len() - value.len())
}

/// The end of the quoted text that `from` is inside of.
fn quoted_end(text: &str, from: usize) -> usize {
    // Inside `\"...\"` the closing quote is escaped as well.
    let nested = text[..from].ends_with("\\\"");
    let mut escaped = false;
    for (at, c) in text[from..].char_indices() {
        match c {
            '\n' | '\r' => return from + at,
            '"' if !escaped || nested => return from + at - usize::from(escaped),
            '\\' => escaped = !escaped,
            _ => escaped = false,
        }
    }
    text.len()
}

/// `text` with each of `cuts` (byte ranges) written as [`REMOVED`].
fn cut(text: &str, mut cuts: Vec<(usize, usize)>) -> Cow<'_, str> {
    if cuts.is_empty() {
        return Cow::Borrowed(text);
    }
    cuts.sort_unstable();
    let mut out = String::with_capacity(text.len());
    let mut done = 0;
    for (from, to) in cuts {
        if from >= done {
            out.push_str(&text[done..from]);
            out.push_str(REMOVED);
        }
        done = done.max(to);
    }
    out.push_str(&text[done..]);
    Cow::Owned(out)
}

/// A log file that never gets what [`secrets`] takes out. Each write is taken to
/// be whole lines, as `tracing-subscriber` writes them.
pub struct Scrubbed<W>(pub W);

impl<W: Write> Write for Scrubbed<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match secrets(&String::from_utf8_lossy(bytes)) {
            Cow::Borrowed(_) => self.0.write_all(bytes)?,
            Cow::Owned(clean) => self.0.write_all(clean.as_bytes())?,
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

/// Whether a module (`tracing`'s target) may log `debug` and `trace` messages
/// when the log's filter asks for them: this program's own, and the graphics
/// decoding ones. Others stay at `info`: the RDP connector and its
/// authentication write the password and session keys to theirs.
pub fn detail_allowed(target: &str) -> bool {
    let root = target.split("::").next().unwrap_or(target);
    root == "nim"
        || root.starts_with("nim_")
        || root.starts_with("nexus_instance_manager")
        || matches!(root, "ironrdp_egfx" | "ironrdp_graphics")
}

/// What is wrong with a message that could not be read, without the values
/// `serde_json` quotes: the message may hold a password or a sign-in.
pub fn json_error(error: &serde_json::Error) -> String {
    let text = error.to_string();
    // What was expected is this program's own words; what came is not.
    let (came, expected) = match text.find(", expected ") {
        Some(at) => text.split_at(at),
        None => (text.as_str(), ""),
    };
    let known = came.starts_with("unknown ") || came.starts_with("missing field ");
    let mut out = String::new();
    let mut rest = came;
    while let Some(at) = rest.find(['"', '`']) {
        let quote = &rest[at..=at];
        out.push_str(&rest[..at]);
        // To the last such quote: the value may hold some itself.
        let Some(end) = rest[at + 1..].rfind(quote) else {
            rest = "";
            out.push('…');
            break;
        };
        let value = &rest[at + 1..=at + end];
        let name = known
            && value.len() <= 40
            && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_');
        out.push_str(quote);
        out.push_str(if name { value } else { "…" });
        out.push_str(quote);
        rest = &rest[at + end + 2..];
    }
    out.push_str(rest);
    out.push_str(expected);
    out
}

/// Takes who someone is out of the diagnostics they send: see the module's notes.
/// The same instance gets the same stand-in everywhere.
#[derive(Debug, Default)]
pub struct Redactor {
    /// Names, in lower case, and what is written instead; longest first.
    names: Vec<(String, String)>,
    instances: usize,
}

impl Redactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// A Windows user's name. Shorter than 3 characters it is only taken out of
    /// paths, or it would match all over.
    pub fn user(&mut self, name: &str) {
        // An instance's own account is named after it.
        match strip_account_prefix(name) {
            Some(instance) => self.instance(instance),
            None => self.name(name, "<user>"),
        }
    }

    /// The PC's name, or its domain's.
    pub fn computer(&mut self, name: &str) {
        self.name(name, "<pc>");
    }

    /// An instance: written as `instance-1`, `instance-2`, … in the order given.
    pub fn instance(&mut self, name: &str) {
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || self.names.iter().any(|(known, _)| *known == name) {
            return;
        }
        self.instances += 1;
        let stand_in = format!("instance-{}", self.instances);
        self.add(name, stand_in);
    }

    /// Learns the instances a log names in its `instance=` and `account=` fields
    /// (some may have been removed since).
    pub fn learn(&mut self, log: &str) {
        for line in log.lines() {
            for (key, account) in [("instance=", false), ("account=", true)] {
                for (at, _) in line.match_indices(key) {
                    let value = line[at + key.len()..]
                        .trim_start_matches("Some(")
                        .trim_start_matches('"');
                    let value = value.split(|c| !in_name(c)).next().unwrap_or("");
                    match strip_account_prefix(value) {
                        Some(name) => self.instance(name),
                        None if !account && crate::instance::validate_name(value).is_ok() => {
                            self.instance(value);
                        }
                        None => {}
                    }
                }
            }
        }
    }

    fn name(&mut self, name: &str, stand_in: &str) {
        let name = name.trim().to_lowercase();
        let windows_own = matches!(
            name.as_str(),
            "system" | "nt authority" | "workgroup" | "local service" | "network service"
        );
        if name.chars().count() < 3
            || windows_own
            || self.names.iter().any(|(known, _)| *known == name)
        {
            return;
        }
        self.add(name, stand_in.to_owned());
    }

    fn add(&mut self, name: String, stand_in: String) {
        self.names.push((name, stand_in));
        // "demo-10" before "demo-1", and "ann lee" before "ann".
        self.names
            .sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
    }

    /// A whole log. The time, level and module each entry starts with are kept.
    pub fn log(&self, log: &str) -> String {
        let mut out = String::with_capacity(log.len());
        for line in log.split_inclusive('\n') {
            let message = message_at(line);
            out.push_str(&line[..message]);
            out.push_str(&self.text(&line[message..]));
        }
        out
    }

    /// Every text in a JSON value; its keys are kept.
    pub fn json(&self, value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(text) => *text = self.text(text),
            serde_json::Value::Array(items) => items.iter_mut().for_each(|v| self.json(v)),
            serde_json::Value::Object(fields) => {
                fields.values_mut().for_each(|v| self.json(v));
            }
            _ => {}
        }
    }

    /// Any other text.
    pub fn text(&self, text: &str) -> String {
        let text = secrets(text);
        let text = page_titles(&text);
        let text = profile_folders(&text);
        let text = emails(&text);
        let text = sids(&text);
        let text = roblox_ids(&text);
        self.known_names(&text)
    }

    fn known_names(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        let mut before = None;
        'text: while let Some(c) = rest.chars().next() {
            // Names start at the start of a word ("nim-" goes before an
            // instance's in its account's).
            let starts = before.is_none_or(|b| !in_name(b)) || ends_in_prefix(&out);
            if starts {
                for (name, stand_in) in &self.names {
                    if let Some(length) = starts_with_ignoring_case(rest, name)
                        && !rest[length..].chars().next().is_some_and(in_name)
                    {
                        out.push_str(stand_in);
                        before = rest[..length].chars().next_back();
                        rest = &rest[length..];
                        continue 'text;
                    }
                }
            }
            out.push(c);
            before = Some(c);
            rest = &rest[c.len_utf8()..];
        }
        out
    }
}

/// Whether `c` can be part of a name, so a name next to it is another one.
fn in_name(c: char) -> bool {
    c.is_alphanumeric() || c == '-' || c == '_'
}

/// Whether what is written so far ends in the start of an instance's account
/// name, or of its secret's (`instance-`), as a word of its own.
fn ends_in_prefix(out: &str) -> bool {
    [
        crate::instance::ACCOUNT_PREFIX,
        crate::old_names::ACCOUNT_PREFIX,
        "instance-",
        "agent-",
        "setup-",
    ]
    .iter()
    .any(|prefix| {
        out.len() >= prefix.len()
            && out.is_char_boundary(out.len() - prefix.len())
            && out[out.len() - prefix.len()..].eq_ignore_ascii_case(prefix)
    })
}

/// How much of `text` is `name` (in lower case), if it starts with it.
fn starts_with_ignoring_case(text: &str, name: &str) -> Option<usize> {
    let mut wanted = name.chars();
    let mut length = 0;
    let mut chars = text.chars();
    loop {
        if wanted.as_str().is_empty() {
            return Some(length);
        }
        let c = chars.next()?;
        for lower in c.to_lowercase() {
            if wanted.next() != Some(lower) {
                return None;
            }
        }
        length += c.len_utf8();
    }
}

/// Where the message starts in a log line: after the time, level and module
/// (`2026-12-14T07:21:57.6Z  WARN nim_rdp::link: `); 0 for any other line.
fn message_at(line: &str) -> usize {
    let Some((stamp, rest)) = line.split_once(' ') else {
        return 0;
    };
    let is_stamp = stamp.len() >= 20
        && stamp.ends_with('Z')
        && stamp
            .bytes()
            .all(|b| b.is_ascii_digit() || b"-:.TZ".contains(&b));
    if !is_stamp {
        return 0;
    }
    let Some((level, after)) = rest.trim_start().split_once(' ') else {
        return 0;
    };
    if !matches!(level, "ERROR" | "WARN" | "INFO" | "DEBUG" | "TRACE") {
        return 0;
    }
    match after.split_once(": ") {
        Some((target, message))
            if target
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b':') =>
        {
            line.len() - message.len()
        }
        _ => line.len() - after.len(),
    }
}

/// The titles of the pages browsed, which older versions logged.
fn page_titles(text: &str) -> Cow<'_, str> {
    const PAGE: &str = "browser: page \"";
    match text.find(PAGE) {
        Some(at) => {
            let from = at + PAGE.len();
            cut(text, vec![(from, quoted_end(text, from))])
        }
        None => Cow::Borrowed(text),
    }
}

/// `C:\Users\<user>\...`, whoever's folder it is; instances' folders keep their
/// account's name, which [`Redactor::known_names`] takes care of.
fn profile_folders(text: &str) -> Cow<'_, str> {
    let lower = text.to_ascii_lowercase();
    let mut cuts = Vec::new();
    for (at, _) in lower.match_indices("users") {
        let slash = |c: char| c == '\\' || c == '/';
        if !text[..at].ends_with(slash) {
            continue;
        }
        let rest = &text[at + "users".len()..];
        let name_and_on = rest.trim_start_matches(slash);
        let from = text.len() - name_and_on.len();
        if name_and_on.len() == rest.len() {
            continue;
        }
        // User names may hold spaces: up to the next `\`, when there is one
        // before anything a path cannot hold.
        let stop = name_and_on
            .find(|c: char| slash(c) || c.is_control() || "\"<>|:*?,;".contains(c))
            .unwrap_or(name_and_on.len());
        let ended_by_slash = name_and_on[stop..].starts_with(slash);
        let length = if ended_by_slash {
            stop
        } else {
            name_and_on[..stop].find([' ', ')', '\'']).unwrap_or(stop)
        };
        let name = &name_and_on[..length];
        let shared = ["public", "default", "all users"]
            .iter()
            .any(|n| name.eq_ignore_ascii_case(n));
        if !name.is_empty() && !shared && strip_account_prefix(name).is_none() {
            cuts.push((from, from + length));
        }
    }
    cut(text, cuts)
}

/// Email addresses (a Windows user can be a Microsoft account).
fn emails(text: &str) -> Cow<'_, str> {
    let part = |c: char| c.is_alphanumeric() || "._%+-".contains(c);
    let mut cuts = Vec::new();
    for (at, _) in text.match_indices('@') {
        let before = text[..at].trim_end_matches(part).len();
        let after = &text[at + 1..];
        let domain = after.len() - after.trim_start_matches(part).len();
        let dotted = after[..domain].trim_end_matches('.').contains('.');
        if before < at && dotted {
            cuts.push((before, at + 1 + domain));
        }
    }
    cut(text, cuts)
}

/// The security identifiers of accounts. The built-in ones (`S-1-5-18`), the same
/// on every PC, are kept.
fn sids(text: &str) -> Cow<'_, str> {
    let lower = text.to_ascii_lowercase();
    let mut cuts = Vec::new();
    for start in ["s-1-5-21-", "s-1-12-1-"] {
        for (at, _) in lower.match_indices(start) {
            let rest = &text[at + start.len()..];
            let length = rest
                .find(|c: char| !c.is_ascii_digit() && c != '-')
                .unwrap_or(rest.len());
            cuts.push((at, at + start.len() + length));
        }
    }
    cut(text, cuts)
}

/// Roblox account ids, which lead to the account's public page.
fn roblox_ids(text: &str) -> Cow<'_, str> {
    let mut cuts = Vec::new();
    for key in [
        "roblox_user=",
        "user_id=",
        "user=",
        "Roblox account ",
        "WebView2-browser\\",
        "WebView2-browser\\\\",
        "secrets\\roblox\\",
        "secrets\\\\roblox\\\\",
        "label=\"roblox-",
    ] {
        for (at, _) in text.match_indices(key) {
            let from = at + key.len();
            let rest = &text[from..];
            let length = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if length > 0 {
                cuts.push((from, from + length));
            }
        }
    }
    cut(text, cuts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const COOKIE: &str = "_|WARNING:-DO-NOT-SHARE-THIS.--Sharing-this-will-allow-someone-to-log-in-as-you-and-to-steal-your-ROBUX-and-items.|_CAEaAhAB.F00D-secret_x";

    #[test]
    fn secrets_are_taken_out_wherever_they_are() {
        for text in [
            format!("cookie {COOKIE} refused"),
            format!(r#"invalid type: string "{COOKIE}", expected a map"#),
            format!("Cookie: .ROBLOSECURITY={COOKIE}; path=/"),
            r#"{"cookie":"F00D-secret_x","keep":1}"#.into(),
            r#"{\"password\":\"F00D-secret_x\",\"keep\":1}"#.into(),
            r#"{"password": "a \"quoted, F00D-secret_x", "keep":1}"#.into(),
            r#"password="two F00D-secret_x words" keep"#.into(),
            "password=F00D-secret_x keep".into(),
            r#"authenticationTicket":"F00D-secret_x""#.into(),
            "rbx-authentication-ticket: F00D-secret_x".into(),
            "roblox-player:1+launchmode:play+gameinfo:F00D-secret_x&launchtime".into(),
            "https://www.roblox.com/share?code=F00D-secret_x&type=Server".into(),
            "https://www.roblox.com/share?type=Server&code=F00D-secret_x".into(),
            "https://www.roblox.com/games/1/a?privateServerLinkCode=F00D-secret_x".into(),
            "roblox://placeId=1&linkCode=F00D-secret_x".into(),
        ] {
            let clean = secrets(&text);
            assert!(!clean.contains("F00D"), "{text} -> {clean}");
            assert!(!clean.contains("secret_x"), "{text} -> {clean}");
            assert!(clean.contains(REMOVED), "{text} -> {clean}");
            // What stands around it stays.
            assert_eq!(text.contains("keep"), clean.contains("keep"), "{clean}");
        }
    }

    #[test]
    fn ordinary_lines_are_left_alone() {
        for text in [
            "cannot read the stored password: Access is denied. (0x80070005)",
            "the installer ended with exit code: 5",
            "cookies=3 answered=true Roblox sign-in found on the page",
            "H.264 decode failed: The GPU device instance has been suspended. (0x887A0005)",
            "password changed instance=\"demo-1\" kept=true",
            "",
        ] {
            assert!(
                matches!(secrets(text), Cow::Borrowed(_)),
                "{text} -> {}",
                secrets(text)
            );
        }
    }

    #[test]
    fn the_log_file_never_gets_a_secret() {
        let mut log = Scrubbed(Vec::new());
        writeln!(log, "before").unwrap();
        log.write_all(format!("a {COOKIE} b\n").as_bytes()).unwrap();
        let written = String::from_utf8(log.0).unwrap();
        assert_eq!(written, format!("before\na {REMOVED} b\n"));
    }

    #[test]
    fn other_peoples_crates_do_not_log_details() {
        for target in [
            "nim_rdp::ironrdp_link",
            "nim_win::video",
            "nexus_instance_manager_service::serve",
            "ironrdp_egfx::client",
        ] {
            assert!(detail_allowed(target), "{target}");
        }
        for target in [
            "ironrdp_connector::connection",
            "sspi::ntlm",
            "ironrdp_session",
            "nimble::x",
            "ureq",
        ] {
            assert!(!detail_allowed(target), "{target}");
        }
    }

    #[test]
    fn unreadable_messages_are_described_without_their_values() {
        #[derive(Debug, serde::Deserialize)]
        #[allow(dead_code)]
        struct Message {
            password: u32,
        }
        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "snake_case")]
        enum Choice {
            Later,
        }
        let error = |text: &str| json_error(&serde_json::from_str::<Message>(text).unwrap_err());
        let shown = error(r#"{"password":"hunter2 \"and` more"}"#);
        assert!(
            !shown.contains("hunter2") && !shown.contains("more"),
            "{shown}"
        );
        assert!(shown.contains("expected u32"), "{shown}");
        assert!(!error(r#"{"password":12345.5}"#).contains("12345"));
        assert!(error("{}").contains("missing field `password`"));
        let error = |text: &str| json_error(&serde_json::from_str::<Choice>(text).unwrap_err());
        // What a newer version asks for is worth knowing; a value is not.
        assert!(error("\"new_kind\"").contains("`new_kind`"));
        assert!(!error("\"Hunter2-x\"").contains("Hunter2"));
    }

    fn redactor() -> Redactor {
        let mut r = Redactor::new();
        r.user("Alex");
        r.computer("DESKTOP-AB12");
        r.instance("demo-1");
        r.instance("demo-10");
        r.instance("service");
        r
    }

    #[test]
    fn people_are_taken_out_of_what_is_sent() {
        let r = redactor();
        for (text, clean) in [
            (
                r"C:\Users\Alex\AppData\x.log",
                r"C:\Users\<removed>\AppData\x.log",
            ),
            (r"C:\\Users\\Someone Else\\x", r"C:\\Users\\<removed>\\x"),
            (r"C:\Users\Al (code 5)", r"C:\Users\<removed> (code 5)"),
            (r"C:\Users\Public\x", r"C:\Users\Public\x"),
            (r"C:\Users\nim-demo-1\x", r"C:\Users\nim-instance-1\x"),
            (r"DESKTOP-ab12\alex signed in", r"<pc>\<user> signed in"),
            ("Alexs and balex stay", "Alexs and balex stay"),
            (
                "instance=\"demo-10\" and demo-1.",
                "instance=\"instance-2\" and instance-1.",
            ),
            ("account=nim-demo-10", "account=nim-instance-2"),
            ("me.too@example.co.uk wrote", "<removed> wrote"),
            (
                "S-1-5-21-1-22-333-1001 not S-1-5-18",
                "<removed> not S-1-5-18",
            ),
            ("roblox_user=123456 kept", "roblox_user=<removed> kept"),
            (
                "no saved sign-in for Roblox account 77",
                "no saved sign-in for Roblox account <removed>",
            ),
            (
                "browser: page \"Noob's \\\"home\\\" - Roblox\"",
                "browser: page \"<removed>\"",
            ),
        ] {
            assert_eq!(r.text(text), clean);
        }
    }

    #[test]
    fn a_log_keeps_its_times_levels_and_modules() {
        let r = redactor();
        let log = "2026-12-14T07:21:57.642501Z  WARN nexus_instance_manager_service::service: service lost instance=\"service\"\n    alex\n";
        assert_eq!(
            r.log(log),
            "2026-12-14T07:21:57.642501Z  WARN nexus_instance_manager_service::service: instance-3 lost instance=\"instance-3\"\n    <user>\n"
        );
    }

    #[test]
    fn instances_named_only_in_the_log_are_taken_out_too() {
        let mut r = Redactor::new();
        r.learn("x instance=\"gone\" y account=\"nim-older\"\nz account=\"Administrator\" instance=Some(\"third\")");
        assert_eq!(
            r.text("gone, nim-older, third, Administrator"),
            "instance-1, nim-instance-2, instance-3, Administrator"
        );
    }

    #[test]
    fn json_keeps_its_keys() {
        let mut value = serde_json::json!({ "service": ["alex", 5], "path": r"C:\Users\Bo\x" });
        redactor().json(&mut value);
        assert_eq!(
            value,
            serde_json::json!({ "service": ["<user>", 5], "path": r"C:\Users\<removed>\x" })
        );
    }
}
