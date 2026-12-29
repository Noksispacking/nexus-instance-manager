//! Reads every log call in the source, so that a new one cannot name something
//! private without a decision here. What the log file keeps out by itself is in
//! `nim_core::privacy`; this is for what it could not tell from other text.

use std::fs;
use std::path::{Path, PathBuf};

/// Names of values that never go into a log, as whole words outside its text.
const PRIVATE: [&str; 17] = [
    "expose",
    "password",
    "passwords",
    "cookie",
    "cookies",
    "ticket",
    "csrf",
    "token",
    "secret",
    "link",
    "deep_link",
    "url",
    "uri",
    "title",
    "user_id",
    "roblox_user",
    "display_name",
];

/// Calls that do name one, and why that is fine: (file, part of the call).
const FINE: [(&str, &str); 4] = [
    // Only the host is logged.
    ("browser.rs", "host_of(&url)"),
    ("login.rs", "host_of(&url)"),
    // How many there are.
    ("login.rs", "cookies = values.len()"),
    // The launcher's public download on GitHub.
    ("roblox.rs", "url = found.url"),
];

fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The arguments of each log call in `source`, with the line it is on.
fn log_calls(source: &str) -> Vec<(usize, &str)> {
    let mut calls = Vec::new();
    for level in ["error!(", "warn!(", "info!(", "debug!(", "trace!("] {
        for (at, _) in source.match_indices(level) {
            let whole = !source[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_');
            if whole {
                let from = at + level.len();
                let line = source[..at].lines().count().max(1);
                calls.push((line, &source[from..from + length(&source[from..])]));
            }
        }
    }
    calls
}

/// Up to the parenthesis that closes the call.
fn length(rest: &str) -> usize {
    let (mut depth, mut in_text, mut escaped) = (1, false, false);
    for (at, c) in rest.char_indices() {
        match c {
            _ if escaped => escaped = false,
            '\\' if in_text => escaped = true,
            '"' => in_text = !in_text,
            '(' if !in_text => depth += 1,
            ')' if !in_text => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    rest.len()
}

/// The words of a call that are code: its text left out, but not what the text
/// takes in (`{name}`).
fn code(call: &str) -> String {
    let (mut out, mut in_text, mut in_braces) = (String::new(), false, false);
    let mut previous = ' ';
    for c in call.chars() {
        match c {
            '"' if previous != '\\' => {
                in_text = !in_text;
                in_braces = false;
                out.push(' ');
            }
            '{' if in_text => in_braces = previous != '{',
            // A format such as `:?` ends the name.
            '}' | ':' if in_text => {
                in_braces = false;
                out.push(' ');
            }
            _ if !in_text || in_braces => out.push(c),
            _ => {}
        }
        previous = c;
    }
    out
}

fn private_words(call: &str) -> Vec<&'static str> {
    let code = code(call);
    let words: Vec<&str> = code
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .collect();
    PRIVATE
        .into_iter()
        .filter(|private| words.contains(private))
        .collect()
}

#[test]
fn the_check_finds_what_it_is_for() {
    for call in [
        "\"x {password}\"",
        "\"x {title:?}\"",
        "password = %password, \"x\"",
        "\"x {}\", cookie.expose()",
        "?link, \"x\"",
    ] {
        assert!(!private_words(call).is_empty(), "{call}");
    }
    assert!(private_words("instance = name, \"password changed: {e}\"").is_empty());
}

#[test]
fn no_log_call_names_something_private() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for entry in fs::read_dir(crates).unwrap().flatten() {
        sources(&entry.path().join("src"), &mut files);
    }
    let (mut seen, mut bad) = (0, Vec::new());
    for file in &files {
        let source = fs::read_to_string(file).unwrap().replace("\r\n", "\n");
        // Tests may log what they check for.
        let source = source.split("#[cfg(test)]\nmod ").next().unwrap();
        for (line, call) in log_calls(source) {
            seen += 1;
            let words = private_words(call);
            let fine = FINE
                .iter()
                .any(|(name, part)| file.ends_with(name) && call.contains(part));
            if !words.is_empty() && !fine {
                bad.push(format!("{}:{line} logs {words:?}", file.display()));
            }
        }
    }
    assert!(seen > 200, "only {seen} log calls found in {crates:?}");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
