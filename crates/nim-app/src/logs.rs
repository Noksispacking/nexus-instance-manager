//! The event viewer's data: the service's and the manager's log files, followed
//! as they grow, and the service's history events. Reading only: the files are
//! opened shared, so neither writer is disturbed.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Duration;

use eframe::egui;
use nim_core::history::{Event, EventKind};
use nim_core::rolling_log::{MANAGER_LOG_PREFIX, SERVICE_LOG_PREFIX};

/// How much of each log is read when the viewer opens, from its end.
const SERVICE_BACKLOG: u64 = 8 * 1024 * 1024;
const MANAGER_BACKLOG: u64 = 2 * 1024 * 1024;
/// How often a log is checked for new lines.
const POLL: Duration = Duration::from_millis(400);
/// The most read at once, so a large backlog arrives in parts.
const CHUNK: u64 = 4 * 1024 * 1024;
/// Entries kept; past this the oldest go.
const MAX_ENTRIES: usize = 120_000;
const TRIM_TO: usize = 100_000;

/// How serious an entry is, most serious first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub const ALL: [Self; 5] = [
        Self::Error,
        Self::Warn,
        Self::Info,
        Self::Debug,
        Self::Trace,
    ];

    fn parse(text: &str) -> Option<Self> {
        Some(match text {
            "ERROR" => Self::Error,
            "WARN" => Self::Warn,
            "INFO" => Self::Info,
            "DEBUG" => Self::Debug,
            "TRACE" => Self::Trace,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Error => "Error",
            Self::Warn => "Warning",
            Self::Info => "Info",
            Self::Debug => "Debug",
            Self::Trace => "Trace",
        }
    }

    pub fn short(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }

    /// The level's name after a count, as in `3 errors`.
    pub fn plural(self) -> &'static str {
        match self {
            Self::Error => "errors",
            Self::Warn => "warnings",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }

    /// The verbosity choice that shows this level and everything more serious.
    pub fn verbosity(self) -> &'static str {
        match self {
            Self::Error => "Errors only",
            Self::Warn => "Warnings and errors",
            Self::Info => "Info and above",
            Self::Debug => "Debug and above",
            Self::Trace => "Everything (trace)",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Where an entry came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Source {
    Service,
    Manager,
    /// The service's record of starts, connections and sessions.
    History,
}

impl Source {
    pub const ALL: [Self; 3] = [Self::Service, Self::Manager, Self::History];

    pub fn label(self) -> &'static str {
        match self {
            Self::Service => "Service",
            Self::Manager => "Manager",
            Self::History => "History",
        }
    }

    pub fn about(self) -> &'static str {
        match self {
            Self::Service => {
                "nim-service-….log, written by the NIM service: a new file each time it starts"
            }
            Self::Manager => {
                "nim-manager-….log, written by this app: a new file each time it starts"
            }
            Self::History => "Connections and sessions the service recorded since it last started",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// One line (or one multi-line record) of a log, or one history event.
#[derive(Debug, Clone)]
pub struct Entry {
    pub seq: u64,
    /// Milliseconds since the Unix epoch, UTC.
    pub at_ms: i64,
    pub level: Level,
    pub source: Source,
    /// The module that logged it, such as `nexus_instance_manager_service::service`.
    pub target: String,
    pub message: String,
    /// The instance it is about, from its `instance=` or `account=` field.
    pub instance: Option<String>,
    /// Lowercase text the search looks in.
    haystack: String,
}

impl Entry {
    fn new(at_ms: i64, level: Level, source: Source, target: &str, message: &str) -> Self {
        Self {
            seq: 0,
            at_ms,
            level,
            source,
            target: target.to_owned(),
            message: message.to_owned(),
            instance: None,
            haystack: String::new(),
        }
    }

    /// Fills in what is derived from the text, once the text is complete.
    fn finish(mut self) -> Self {
        if self.instance.is_none() {
            self.instance = field(&self.message, "instance").or_else(|| {
                field(&self.message, "account").map(|a| {
                    nim_core::instance::strip_account_prefix(&a)
                        .map(str::to_owned)
                        .unwrap_or(a)
                })
            });
        }
        self.haystack = format!(
            "{} {} {} {}",
            self.target,
            self.message,
            self.source.label(),
            self.level.label()
        )
        .to_lowercase();
        self
    }

    /// The target without the crate path, such as `service` for `nexus_instance_manager_service::service`.
    pub fn component(&self) -> &str {
        component(&self.target)
    }
}

/// The last part of a target path.
pub fn component(target: &str) -> &str {
    target.rsplit("::").next().unwrap_or(target)
}

/// The value of `key=...` in a log message, without quotes.
fn field(message: &str, key: &str) -> Option<String> {
    let mut rest = message;
    while let Some(at) = rest.find(key) {
        let before_ok = at == 0 || rest.as_bytes()[at - 1] == b' ';
        let after = &rest[at + key.len()..];
        if before_ok && let Some(value) = after.strip_prefix('=') {
            let value = if let Some(quoted) = value.strip_prefix('"') {
                quoted.split('"').next().unwrap_or("")
            } else {
                value.split(' ').next().unwrap_or("")
            };
            let value = value
                .strip_prefix("Some(\"")
                .and_then(|v| v.strip_suffix("\")"))
                .unwrap_or(value);
            if !value.is_empty() && value != "None" {
                return Some(value.to_owned());
            }
            return None;
        }
        rest = &rest[at + key.len()..];
    }
    None
}

/// `2026-12-14T07:21:57.642501Z` to Unix milliseconds.
fn parse_stamp(stamp: &str) -> Option<i64> {
    let b = stamp.as_bytes();
    if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' {
        return None;
    }
    let num = |range: std::ops::Range<usize>| stamp.get(range)?.parse::<i64>().ok();
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut millis = 0;
    if b[19] == b'.' {
        let digits: String = stamp[20..]
            .chars()
            .take_while(char::is_ascii_digit)
            .chain("000".chars())
            .take(3)
            .collect();
        millis = digits.parse().ok()?;
    }
    let days = days_from_civil(year, month, day);
    Some(((days * 86_400 + hour * 3600 + minute * 60 + second) * 1000) + millis)
}

/// A proleptic Gregorian date to days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// One `tracing` line: `<time>  <LEVEL> <target>: <message>`.
fn parse_line(line: &str, source: Source) -> Option<Entry> {
    let (stamp, rest) = line.split_once(' ')?;
    let at_ms = parse_stamp(stamp)?;
    let (level, rest) = rest.trim_start().split_once(' ')?;
    let level = Level::parse(level)?;
    let rest = rest.trim_start();
    let (target, message) = match rest.split_once(": ") {
        Some((target, message)) if !target.contains(' ') || target.contains('{') => {
            (target, message)
        }
        _ => ("", rest),
    };
    Some(Entry::new(at_ms, level, source, target, message))
}

/// `00:00:00.000`, UTC.
/// `at_ms` moved to this PC's local time, for showing; UTC where Windows
/// cannot say.
pub fn local(at_ms: i64) -> i64 {
    #[cfg(windows)]
    {
        at_ms + nim_win::local_time::offset_ms(at_ms).unwrap_or(0)
    }
    #[cfg(not(windows))]
    {
        at_ms
    }
}

/// `at_ms` in full, in UTC, for hover text: `2026-12-05 20:27:02.575 UTC`.
pub fn utc_full(at_ms: i64) -> String {
    let date = nim_core::history::utc(at_ms);
    format!("{} {} UTC", date.get(..10).unwrap_or(""), clock(at_ms))
}

pub fn clock(at_ms: i64) -> String {
    let of_day = at_ms.rem_euclid(86_400_000);
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        of_day / 3_600_000,
        of_day / 60_000 % 60,
        of_day / 1000 % 60,
        of_day % 1000
    )
}

/// The time of an entry for the list, in this PC's local time: the clock
/// alone today, with the date (`12-05 20:27:02.575`) on other days.
pub fn when(at_ms: i64, now_ms: i64) -> String {
    when_in(local(at_ms), local(now_ms))
}

/// As `when`, to the second.
pub fn when_short(at_ms: i64, now_ms: i64) -> String {
    let mut text = when(at_ms, now_ms);
    text.truncate(text.len() - ".000".len());
    text
}

/// As `when`, for times already moved to the zone they are shown in.
fn when_in(at_ms: i64, now_ms: i64) -> String {
    let day = at_ms.div_euclid(86_400_000);
    if day == now_ms.div_euclid(86_400_000) {
        clock(at_ms)
    } else {
        let date = nim_core::history::utc(at_ms);
        format!("{} {}", date.get(5..10).unwrap_or(""), clock(at_ms))
    }
}

/// How a followed log is doing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileState {
    Waiting,
    /// Reading what the log already holds.
    Reading,
    Live,
    Failed(String),
}

enum Update {
    Entries(Vec<Entry>),
    State(Source, FileState),
    /// A new run's log took over: what came from the one before goes.
    Restarted(Source),
    /// The file now being read.
    Opened(Source, PathBuf),
}

/// Where a followed log is: the newest of a process's logs in a folder (the
/// service and the manager start a new one each time they start), by their
/// names' start.
#[derive(Debug, Clone)]
struct Locate {
    dir: PathBuf,
    prefix: &'static str,
}

impl Locate {
    /// The file to read now.
    fn current(&self) -> Result<PathBuf, String> {
        nim_core::rolling_log::newest_run(&self.dir, self.prefix)
            .ok_or_else(|| format!("No {}-….log in {} yet", self.prefix, self.dir.display()))
    }
}

/// The logs the viewer follows.
#[cfg(windows)]
fn log_files() -> [(Source, Result<Locate, String>, u64); 2] {
    let service = nim_win::paths::service_data_dir()
        .map(|d| Locate {
            dir: d.join("logs"),
            prefix: SERVICE_LOG_PREFIX,
        })
        .map_err(|e| e.to_string());
    let manager = nim_win::paths::user_data_dir()
        .map(|d| Locate {
            dir: d.join("logs"),
            prefix: MANAGER_LOG_PREFIX,
        })
        .map_err(|e| e.to_string());
    [
        (Source::Service, service, SERVICE_BACKLOG),
        (Source::Manager, manager, MANAGER_BACKLOG),
    ]
}

/// Off Windows (development builds only) the logs are looked for in `NIM_LOG_DIR`.
#[cfg(not(windows))]
fn log_files() -> [(Source, Result<Locate, String>, u64); 2] {
    let dir = std::env::var_os("NIM_LOG_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| "NIM_LOG_DIR is not set".to_owned());
    [
        (
            Source::Service,
            dir.clone().map(|dir| Locate {
                dir,
                prefix: SERVICE_LOG_PREFIX,
            }),
            SERVICE_BACKLOG,
        ),
        (
            Source::Manager,
            dir.map(|dir| Locate {
                dir,
                prefix: MANAGER_LOG_PREFIX,
            }),
            MANAGER_BACKLOG,
        ),
    ]
}

/// The logs of the runs before the current one, newest first, for the
/// service and this app.
pub fn earlier_runs() -> [Vec<PathBuf>; 2] {
    log_files().map(|(_, locate, _)| {
        let Ok(locate) = locate else {
            return Vec::new();
        };
        let mut runs = nim_core::rolling_log::runs(&locate.dir, locate.prefix);
        runs.pop();
        runs.reverse();
        runs
    })
}

/// The newest `count` runs' logs of the service and of this app, newest first,
/// each with `service` or `manager`.
pub fn newest_runs(count: usize) -> Vec<(&'static str, PathBuf)> {
    log_files()
        .into_iter()
        .filter_map(|(source, locate, _)| Some((source, locate.ok()?)))
        .flat_map(|(source, locate)| {
            let folder = match source {
                Source::Service => "service",
                _ => "manager",
            };
            nim_core::rolling_log::runs(&locate.dir, locate.prefix)
                .into_iter()
                .rev()
                .take(count)
                .map(move |path| (folder, path))
        })
        .collect()
}

/// Shows `path` selected in Explorer.
#[cfg(windows)]
pub fn reveal(path: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    // Explorer reads `/select,"path"` itself, not as quoted by `arg`.
    let _ = std::process::Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn();
}

#[cfg(not(windows))]
pub fn reveal(_path: &std::path::Path) {}

/// Follows one log file on its own thread until the viewer is gone.
fn follow(
    source: Source,
    locate: Result<Locate, String>,
    backlog: u64,
    tx: mpsc::Sender<Update>,
    ctx: egui::Context,
) {
    let locate = match locate {
        Ok(locate) => locate,
        Err(e) => {
            let _ = tx.send(Update::State(source, FileState::Failed(e)));
            return;
        }
    };
    let mut last_error = None;
    let mut opened: Option<PathBuf> = None;
    loop {
        let found = locate.current().and_then(|path| match File::open(&path) {
            Ok(file) => Ok((path, file)),
            Err(e) => Err(format!("Can't open {}: {e}", path.display())),
        });
        match found {
            Ok((path, file)) => {
                last_error = None;
                // A file not read before (the first, or the service's log of a
                // new start) from `backlog` before its end; the same file again
                // only from where it is now.
                let from = if opened.as_ref() == Some(&path) {
                    0
                } else {
                    backlog
                };
                if opened.as_ref().is_some_and(|before| *before != path) {
                    // Started again: only the new run's log is shown.
                    if tx.send(Update::Restarted(source)).is_err() {
                        return;
                    }
                }
                opened = Some(path.clone());
                if tx.send(Update::Opened(source, path.clone())).is_err() {
                    return;
                }
                let superseded = || matches!(locate.current(), Ok(newest) if newest != path);
                if !read(file, source, from, &tx, &ctx, &superseded) {
                    return;
                }
            }
            Err(text) => {
                if last_error.as_ref() != Some(&text) {
                    if tx
                        .send(Update::State(source, FileState::Failed(text.clone())))
                        .is_err()
                    {
                        return;
                    }
                    ctx.request_repaint();
                    last_error = Some(text);
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }
}

/// Reads `file` from `backlog` bytes before its end and then as it grows.
/// Returns false once the viewer is gone, true when the file should be opened
/// again: also when, caught up, `superseded` says a newer file has started.
fn read(
    mut file: File,
    source: Source,
    backlog: u64,
    tx: &mpsc::Sender<Update>,
    ctx: &egui::Context,
    superseded: &dyn Fn() -> bool,
) -> bool {
    let Ok(len) = file.metadata().map(|m| m.len()) else {
        return true;
    };
    let mut pos = len.saturating_sub(backlog);
    // Started mid-file: the first line is only part of one.
    let mut skip_partial = pos > 0;
    let mut carry: Vec<u8> = Vec::new();
    let mut pending: Option<Entry> = None;
    let mut last = (0, Level::Info);
    let mut live = false;
    let mut idle_polls = 0u32;
    if tx.send(Update::State(source, FileState::Reading)).is_err() {
        return false;
    }
    loop {
        let Ok(len) = file.metadata().map(|m| m.len()) else {
            return true;
        };
        if len < pos {
            // Emptied or replaced: start again from its beginning.
            pos = 0;
            carry.clear();
            skip_partial = false;
        }
        let mut out = Vec::new();
        let caught_up;
        if len > pos {
            let want = (len - pos).min(CHUNK);
            let mut buf = Vec::with_capacity(want as usize);
            if file.seek(SeekFrom::Start(pos)).is_err()
                || (&mut file).take(want).read_to_end(&mut buf).is_err()
            {
                return true;
            }
            pos += buf.len() as u64;
            caught_up = pos >= len || buf.is_empty();
            carry.extend_from_slice(&buf);
            if skip_partial {
                match carry.iter().position(|&b| b == b'\n') {
                    Some(i) => {
                        carry.drain(..=i);
                        skip_partial = false;
                    }
                    None => carry.clear(),
                }
            }
            if let Some(end) = carry.iter().rposition(|&b| b == b'\n') {
                let complete: Vec<u8> = carry.drain(..=end).collect();
                for line in String::from_utf8_lossy(&complete).lines() {
                    let line = line.trim_end_matches('\r');
                    if line.trim().is_empty() {
                        continue;
                    }
                    match parse_line(line, source) {
                        Some(entry) => {
                            last = (entry.at_ms, entry.level);
                            if let Some(done) = pending.replace(entry) {
                                out.push(done.finish());
                            }
                        }
                        // A record's further lines, such as an error's causes.
                        None => match &mut pending {
                            Some(entry) => {
                                entry.message.push('\n');
                                entry.message.push_str(line);
                            }
                            None => {
                                pending = Some(Entry::new(last.0, last.1, source, "", line));
                            }
                        },
                    }
                }
            }
        } else {
            caught_up = true;
            // Nothing more came: the last record is complete.
            if let Some(done) = pending.take() {
                out.push(done.finish());
            }
        }
        if !out.is_empty() {
            if tx.send(Update::Entries(out)).is_err() {
                return false;
            }
            ctx.request_repaint();
        }
        if caught_up {
            // Caught up with the end of the file: live from now on. The last
            // record may still be held (`pending`) for lines that continue it;
            // waiting for it to complete kept a busy log "Reading" for good, as
            // a log written to all the time is never quiet when looked at.
            if !live {
                live = true;
                if tx.send(Update::State(source, FileState::Live)).is_err() {
                    return false;
                }
                ctx.request_repaint();
            }
            // Every few seconds, with nothing held back: has the service
            // started again, writing a new file?
            idle_polls = idle_polls.wrapping_add(1);
            if pending.is_none() && idle_polls.is_multiple_of(5) && superseded() {
                return true;
            }
            std::thread::sleep(POLL);
        }
    }
}

/// What the viewer shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    /// The least serious level shown.
    pub verbosity: Level,
    pub sources: [bool; 3],
    pub query: String,
    /// Only this target, from the index.
    pub target: Option<String>,
    /// Only entries about this instance, from the index.
    pub instance: Option<String>,
}

impl Default for Filter {
    fn default() -> Self {
        Self {
            verbosity: Level::Info,
            sources: [true; 3],
            query: String::new(),
            target: None,
            instance: None,
        }
    }
}

/// The query's words: each must be found, except those starting with `-`,
/// which must not be.
struct Terms(Vec<(bool, String)>);

impl Terms {
    fn new(query: &str) -> Self {
        Self(
            query
                .split_whitespace()
                .filter_map(|word| {
                    let word = word.to_lowercase();
                    match word.strip_prefix('-') {
                        Some("") => None,
                        Some(rest) => Some((false, rest.to_owned())),
                        None => Some((true, word)),
                    }
                })
                .collect(),
        )
    }
}

impl Filter {
    fn matches(&self, terms: &Terms, entry: &Entry) -> bool {
        entry.level <= self.verbosity
            && self.sources[entry.source.index()]
            && self.target.as_ref().is_none_or(|t| *t == entry.target)
            && self
                .instance
                .as_ref()
                .is_none_or(|i| entry.instance.as_ref() == Some(i))
            && terms
                .0
                .iter()
                .all(|(want, word)| entry.haystack.contains(word.as_str()) == *want)
    }
}

/// The viewer's entries and its view of them.
pub struct Log {
    feed: Option<mpsc::Receiver<Update>>,
    entries: Vec<Entry>,
    /// Entries that came while paused.
    held: Vec<Entry>,
    paused: bool,
    next_seq: u64,
    pub files: [FileState; 2],
    /// The file each log is read from now (the current run's).
    pub current: [Option<PathBuf>; 2],
    /// Entries kept per source.
    pub per_source: [usize; 3],
    /// `earlier_runs`, and when it was listed.
    earlier: Option<(std::time::Instant, [Vec<PathBuf>; 2])>,
    history_seen: HashSet<(i64, Option<String>, EventKind, Option<String>)>,
    /// When the service last started: history from before it is not shown.
    history_since: i64,
    pub filter: Filter,
    applied: Option<Filter>,
    /// Indexes into `entries` of those the filter lets through, in order.
    shown: Vec<usize>,
    /// Entries per level, of all kept.
    pub counts: [usize; 5],
    /// Entries per target and per instance, for the index.
    pub targets: HashMap<String, usize>,
    pub instances: HashMap<String, usize>,
    pub selected: Option<u64>,
    /// The manager's own recording level, as last chosen.
    pub manager_level: Level,
}

impl Default for Log {
    fn default() -> Self {
        Self {
            feed: None,
            entries: Vec::new(),
            held: Vec::new(),
            paused: false,
            next_seq: 0,
            files: [FileState::Waiting, FileState::Waiting],
            current: [None, None],
            per_source: [0; 3],
            earlier: None,
            history_seen: HashSet::new(),
            history_since: i64::MIN,
            filter: Filter::default(),
            applied: None,
            shown: Vec::new(),
            counts: [0; 5],
            targets: HashMap::new(),
            instances: HashMap::new(),
            selected: None,
            manager_level: Level::Info,
        }
    }
}

impl Log {
    /// Starts following the logs, the first time the viewer is opened.
    pub fn start(&mut self, ctx: &egui::Context) {
        if self.feed.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        for (source, path, backlog) in log_files() {
            let tx = tx.clone();
            let ctx = ctx.clone();
            let name = format!("log-{}", source.label().to_lowercase());
            let _ = std::thread::Builder::new()
                .name(name)
                .spawn(move || follow(source, path, backlog, tx, ctx));
        }
        self.feed = Some(rx);
    }

    /// Takes in what the followers read.
    pub fn pump(&mut self) {
        let Some(feed) = &self.feed else {
            return;
        };
        let updates: Vec<Update> = feed.try_iter().collect();
        for update in updates {
            match update {
                Update::Entries(entries) => self.take(entries),
                Update::State(source, state) => self.files[source.index()] = state,
                Update::Restarted(source) => self.forget(source),
                Update::Opened(source, path) => {
                    self.current[source.index()] = Some(path);
                    // A new run: list the earlier ones again.
                    self.earlier = None;
                }
            }
        }
    }

    /// Drops every entry from `source`, as its process started a new log.
    fn forget(&mut self, source: Source) {
        let (gone, kept): (Vec<Entry>, Vec<Entry>) = std::mem::take(&mut self.entries)
            .into_iter()
            .partition(|e| e.source == source);
        self.entries = kept;
        for entry in &gone {
            self.count(entry, -1);
        }
        self.held.retain(|e| e.source != source);
        if self
            .selected
            .is_some_and(|seq| gone.iter().any(|e| e.seq == seq))
        {
            self.selected = None;
        }
        self.applied = None;
    }

    /// Adds the history events not seen yet, of the service's current run
    /// only: from its latest start on. When it has started again, the earlier
    /// run's events go. (Without a start among `events`, the service started
    /// before them all, so they are all of this run.)
    pub fn add_history(&mut self, events: &[Event]) {
        let started = events
            .iter()
            .filter(|e| e.kind == EventKind::ServiceStarted)
            .map(|e| e.at_ms)
            .max();
        if let Some(started) = started
            && started > self.history_since
        {
            self.history_since = started;
            self.forget(Source::History);
            self.history_seen.clear();
        }
        let mut batch = Vec::new();
        for event in events {
            if event.at_ms < self.history_since {
                continue;
            }
            let key = (
                event.at_ms,
                event.instance.clone(),
                event.kind,
                event.detail.clone(),
            );
            if !self.history_seen.insert(key) {
                continue;
            }
            let level = match event.kind {
                EventKind::ServiceCrashed => Level::Error,
                EventKind::Lost
                | EventKind::Failed
                | EventKind::SignInStuck
                | EventKind::RdsRestarted
                | EventKind::SignOutFailed => Level::Warn,
                _ => Level::Info,
            };
            let mut entry = Entry::new(
                event.at_ms,
                level,
                Source::History,
                "history",
                &event.describe(),
            );
            entry.instance = event.instance.clone();
            batch.push(entry.finish());
        }
        if !batch.is_empty() {
            batch.sort_by_key(|e| e.at_ms);
            self.take(batch);
        }
    }

    fn take(&mut self, mut batch: Vec<Entry>) {
        for entry in &mut batch {
            entry.seq = self.next_seq;
            self.next_seq += 1;
        }
        if self.paused {
            self.held.append(&mut batch);
            if self.held.len() > MAX_ENTRIES {
                let extra = self.held.len() - TRIM_TO;
                self.held.drain(..extra);
            }
        } else {
            self.insert(batch);
        }
    }

    /// Puts a batch (in time order) in place, keeping the entries in time order
    /// and the view up to date without filtering everything again.
    fn insert(&mut self, batch: Vec<Entry>) {
        let Some(first) = batch.first() else {
            return;
        };
        let at = self.entries.partition_point(|e| e.at_ms <= first.at_ms);
        for entry in &batch {
            self.count(entry, 1);
        }
        self.entries.extend(batch);
        if at < self.entries.len() {
            self.entries[at..].sort_by_key(|e| e.at_ms);
        }
        if self.entries.len() > MAX_ENTRIES {
            let extra = self.entries.len() - TRIM_TO;
            for entry in self.entries.drain(..extra).collect::<Vec<_>>() {
                self.count(&entry, -1);
            }
            self.applied = None;
            return;
        }
        if let Some(filter) = &self.applied {
            let keep = self.shown.partition_point(|&i| i < at);
            self.shown.truncate(keep);
            let terms = Terms::new(&filter.query);
            for (i, entry) in self.entries.iter().enumerate().skip(at) {
                if filter.matches(&terms, entry) {
                    self.shown.push(i);
                }
            }
        }
    }

    fn count(&mut self, entry: &Entry, by: isize) {
        let bump = |n: &mut usize| *n = n.saturating_add_signed(by);
        bump(&mut self.counts[entry.level.index()]);
        bump(&mut self.per_source[entry.source.index()]);
        if !entry.target.is_empty() {
            bump(self.targets.entry(entry.target.clone()).or_default());
        }
        if let Some(instance) = &entry.instance {
            bump(self.instances.entry(instance.clone()).or_default());
        }
        if by < 0 {
            self.targets.retain(|_, n| *n > 0);
            self.instances.retain(|_, n| *n > 0);
        }
    }

    /// Filters again if the filter changed.
    pub fn refresh(&mut self) {
        if self.applied.as_ref() == Some(&self.filter) {
            return;
        }
        let terms = Terms::new(&self.filter.query);
        self.shown = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| self.filter.matches(&terms, e))
            .map(|(i, _)| i)
            .collect();
        self.applied = Some(self.filter.clone());
    }

    /// The earlier runs' logs (`earlier_runs`), listed again every few seconds.
    pub fn earlier_runs(&mut self) -> &[Vec<PathBuf>; 2] {
        const RELIST: std::time::Duration = std::time::Duration::from_secs(5);
        if self
            .earlier
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= RELIST)
        {
            self.earlier = Some((std::time::Instant::now(), earlier_runs()));
        }
        &self.earlier.as_ref().expect("listed above").1
    }

    /// Shows only `source`, or every source when `None`.
    pub fn show_only(&mut self, source: Option<Source>) {
        for s in Source::ALL {
            self.filter.sources[s.index()] = source.is_none_or(|only| only == s);
        }
    }

    /// What is shown: `Some(Some(source))` for one source alone, `Some(None)`
    /// for all of them, `None` for another mix.
    pub fn showing(&self) -> Option<Option<Source>> {
        let on: Vec<Source> = Source::ALL
            .into_iter()
            .filter(|s| self.filter.sources[s.index()])
            .collect();
        match on.as_slice() {
            [only] => Some(Some(*only)),
            all if all.len() == Source::ALL.len() => Some(None),
            _ => None,
        }
    }

    pub fn paused(&self) -> bool {
        self.paused
    }

    /// Entries that came in while paused.
    pub fn held(&self) -> usize {
        self.held.len()
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
        if !paused {
            let mut held = std::mem::take(&mut self.held);
            held.sort_by_key(|e| e.at_ms);
            self.insert(held);
        }
    }

    pub fn total(&self) -> usize {
        self.entries.len()
    }

    pub fn shown(&self) -> usize {
        self.shown.len()
    }

    /// The `row`th shown entry.
    pub fn row(&self, row: usize) -> Option<&Entry> {
        self.shown.get(row).and_then(|&i| self.entries.get(i))
    }

    pub fn selected_entry(&self) -> Option<&Entry> {
        let seq = self.selected?;
        self.entries.iter().rev().find(|e| e.seq == seq)
    }

    /// The oldest entry kept.
    pub fn since(&self) -> Option<i64> {
        self.entries.first().map(|e| e.at_ms)
    }

    /// Whether the logs are still being read for the first time.
    pub fn reading(&self) -> bool {
        self.files
            .iter()
            .any(|s| matches!(s, FileState::Waiting | FileState::Reading))
    }

    /// How many of the logs are being read, for the footer ("Reading 1 of 2").
    pub fn read_progress(&self) -> (usize, usize) {
        let done = self
            .files
            .iter()
            .filter(|s| matches!(s, FileState::Live | FileState::Failed(_)))
            .count();
        (done, self.files.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_shows_only_the_current_run() {
        let lost = |at| Event::new(at, EventKind::Lost);
        let mut log = Log::default();
        log.add_history(&[
            lost(1_000),
            Event::new(2_000, EventKind::ServiceStarted),
            lost(3_000),
        ]);
        let shown = |log: &Log| -> Vec<i64> {
            log.entries
                .iter()
                .filter(|e| e.source == Source::History)
                .map(|e| e.at_ms)
                .collect()
        };
        assert_eq!(shown(&log), [2_000, 3_000]);
        // Read again, with what came since: nothing twice.
        log.add_history(&[
            lost(1_000),
            Event::new(2_000, EventKind::ServiceStarted),
            lost(3_000),
            lost(4_000),
        ]);
        assert_eq!(shown(&log), [2_000, 3_000, 4_000]);
        // The service started again: the run before goes.
        log.add_history(&[
            lost(3_000),
            lost(4_000),
            Event::new(5_000, EventKind::ServiceStarted),
        ]);
        assert_eq!(shown(&log), [5_000]);
        assert_eq!(log.per_source[Source::History as usize], 1);
    }

    #[test]
    fn one_log_or_all_of_them_is_shown() {
        let mut log = Log::default();
        assert_eq!(log.showing(), Some(None));
        log.show_only(Some(Source::Service));
        assert_eq!(log.showing(), Some(Some(Source::Service)));
        assert_eq!(log.filter.sources, [true, false, false]);
        log.filter.sources[Source::History as usize] = true;
        assert_eq!(log.showing(), None);
        log.show_only(None);
        assert_eq!(log.showing(), Some(None));
    }

    #[test]
    fn times_show_the_date_only_on_other_days() {
        // 2026-12-05 20:27:02.575 and the same day, then the next day.
        let at = 1_796_502_422_575;
        assert_eq!(when_in(at, at + 1000), "20:27:02.575");
        assert_eq!(when_in(at, at + 86_400_000), "12-05 20:27:02.575");
        assert_eq!(utc_full(at), "2026-12-05 20:27:02.575 UTC");
    }

    #[cfg(windows)]
    #[test]
    fn local_time_is_within_a_day_of_utc() {
        let at = 1_796_502_422_575;
        let offset = local(at) - at;
        assert!(offset.abs() <= 14 * 3_600_000, "offset {offset} ms");
        assert_eq!(offset % 60_000, 0);
    }

    #[test]
    fn reads_a_tracing_line() {
        let line = "2026-12-14T07:21:59.475891Z  INFO nexus_instance_manager_service::service: client connected pid=Some(42196) protocol=20 client=\"nim-app\"";
        let entry = parse_line(line, Source::Service).unwrap().finish();
        assert_eq!(entry.level, Level::Info);
        assert_eq!(entry.target, "nexus_instance_manager_service::service");
        assert_eq!(entry.component(), "service");
        assert!(entry.message.starts_with("client connected"));
        assert_eq!(clock(entry.at_ms), "07:21:59.475");
        assert_eq!(
            nim_core::history::utc(entry.at_ms),
            "2026-12-14 07:21:59 UTC"
        );
        let warn = parse_line(
            "2026-12-14T07:21:57.642501Z  WARN nim_rdp::ironrdp_link: slow account=\"nim-demo-soak\" x=1",
            Source::Service,
        )
        .unwrap()
        .finish();
        assert_eq!(warn.level, Level::Warn);
        assert_eq!(warn.instance.as_deref(), Some("demo-soak"));
        assert!(parse_line("    caused by: x", Source::Service).is_none());
    }

    #[test]
    fn searches_words_and_leaves_out_minus_words() {
        let entry = parse_line(
            "2026-12-14T07:21:57.642501Z ERROR nim::gpu: copy failed instance=\"a\"",
            Source::Manager,
        )
        .unwrap()
        .finish();
        let filter = Filter::default();
        assert!(filter.matches(&Terms::new("COPY gpu"), &entry));
        assert!(!filter.matches(&Terms::new("copy -failed"), &entry));
        assert!(filter.matches(&Terms::new("error"), &entry));
        let errors_only = Filter {
            verbosity: Level::Error,
            ..Filter::default()
        };
        assert!(errors_only.matches(&Terms::new(""), &entry));
    }

    #[test]
    fn keeps_entries_in_time_order() {
        let mut log = Log::default();
        let at = |ms, source| {
            let mut e = Entry::new(ms, Level::Info, source, "t", "m");
            e = e.finish();
            e
        };
        log.refresh();
        log.take(vec![at(10, Source::Service), at(30, Source::Service)]);
        log.take(vec![at(20, Source::Manager)]);
        let times: Vec<i64> = (0..log.shown())
            .map(|r| log.row(r).unwrap().at_ms)
            .collect();
        assert_eq!(times, [10, 20, 30]);
    }
}
