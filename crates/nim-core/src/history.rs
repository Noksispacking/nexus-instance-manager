//! Observed history: what happened to the service and each instance, and the soak
//! report built from it. Storage lives in `nim-store`; everything here is pure.

use std::collections::HashMap;
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

/// Fraction of the window an instance must have been running for a soak verdict.
pub const MIN_COVERAGE: f64 = 0.99;
/// Minimum share of running time with the connection up, in percent.
pub const MIN_AVAILABILITY: f64 = 99.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    ServiceStarted,
    ServiceStopping,
    /// The previous run ended without stopping. Recorded when the service next
    /// starts, timed at the previous run's last sign of life.
    ServiceCrashed,
    /// The instance should be running (started by the user, or resumed by the service).
    Started,
    /// The instance should not be running.
    Stopped,
    Connected,
    /// An established connection ended.
    Lost,
    /// A connection attempt failed before the session was active.
    Failed,
    SessionOn,
    SessionChanged,
    SessionOff,
    /// Windows keeps ending the instance's connections before signing it in.
    SignInStuck,
    /// The service restarted Remote Desktop Services to clear a stuck sign-in.
    RdsRestarted,
    /// A restart could not sign the session out; the instance was started anyway.
    SignOutFailed,
    /// NIM's Remote Desktop patch (TermWrap) was installed, repaired or removed.
    RdpPatch,
}

impl EventKind {
    /// The name stored in the database; the same as the JSON form.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ServiceStarted => "service_started",
            Self::ServiceStopping => "service_stopping",
            Self::ServiceCrashed => "service_crashed",
            Self::Started => "started",
            Self::Stopped => "stopped",
            Self::Connected => "connected",
            Self::Lost => "lost",
            Self::Failed => "failed",
            Self::SessionOn => "session_on",
            Self::SessionChanged => "session_changed",
            Self::SessionOff => "session_off",
            Self::SignInStuck => "sign_in_stuck",
            Self::RdsRestarted => "rds_restarted",
            Self::SignOutFailed => "sign_out_failed",
            Self::RdpPatch => "rdp_patch",
        }
    }

    /// The kind named `text`, as serde reads it: every variant, without a
    /// second list to keep in step.
    pub fn parse(text: &str) -> Option<Self> {
        use serde::de::IntoDeserializer;
        let text: serde::de::value::StrDeserializer<'_, serde::de::value::Error> =
            text.into_deserializer();
        Self::deserialize(text).ok()
    }

    fn label(self) -> &'static str {
        match self {
            Self::ServiceStarted => "service started",
            Self::ServiceStopping => "service stopping",
            Self::ServiceCrashed => {
                "service ended without stopping (crash, power loss or forced restart)"
            }
            Self::Started => "started",
            Self::Stopped => "stopped",
            Self::Connected => "connected",
            Self::Lost => "connection lost",
            Self::Failed => "connection attempt failed",
            Self::SessionOn => "session signed in",
            Self::SessionChanged => "session state changed",
            Self::SessionOff => "session ended",
            Self::SignInStuck => "sign-in stuck",
            Self::RdsRestarted => "restarted Remote Desktop Services",
            Self::SignOutFailed => "sign-out failed during a restart",
            Self::RdpPatch => "Remote Desktop patch",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// Milliseconds since the Unix epoch, UTC.
    pub at_ms: i64,
    /// `None` for service-wide events.
    pub instance: Option<String>,
    pub kind: EventKind,
    pub session: Option<u32>,
    /// Sign-in time of the session, in Unix milliseconds. With `session` it
    /// identifies one session, because Windows reuses session ids.
    #[serde(default)]
    pub logon_ms: Option<i64>,
    pub detail: Option<String>,
}

impl Event {
    pub fn new(at_ms: i64, kind: EventKind) -> Self {
        Self {
            at_ms,
            instance: None,
            kind,
            session: None,
            logon_ms: None,
            detail: None,
        }
    }

    pub fn instance(mut self, name: &str) -> Self {
        self.instance = Some(name.to_owned());
        self
    }

    pub fn session(mut self, id: Option<u32>) -> Self {
        self.session = id;
        self
    }

    pub fn logon(mut self, logon_ms: Option<i64>) -> Self {
        self.logon_ms = logon_ms;
        self
    }

    pub fn detail(mut self, text: impl Into<String>) -> Self {
        self.detail = Some(text.into());
        self
    }

    /// One line for people, without the time or instance name.
    pub fn describe(&self) -> String {
        let mut text = self.kind.label().to_owned();
        if let Some(id) = self.session {
            let _ = write!(text, " (session {id})");
        }
        if let Some(detail) = &self.detail {
            let _ = write!(text, ": {detail}");
        }
        text
    }
}

/// A signed-in session of an instance account, as Windows lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeenSession {
    pub instance: String,
    pub id: u32,
    pub logon_ms: Option<i64>,
    pub state: String,
}

/// What was last seen of an instance's session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KnownSession {
    pub id: u32,
    pub logon_ms: Option<i64>,
    /// Empty when loaded from the history rather than seen by this run.
    pub state: String,
}

impl KnownSession {
    /// Whether `id` and `logon_ms` name another session than this one.
    fn differs(&self, id: u32, logon_ms: Option<i64>) -> bool {
        self.id != id || matches!((self.logon_ms, logon_ms), (Some(a), Some(b)) if a != b)
    }
}

pub type KnownSessions = HashMap<String, KnownSession>;

/// Compares the sessions Windows lists now with `known`, returns the events that
/// explain the difference and updates `known`.
pub fn session_events(
    known: &mut KnownSessions,
    current: &[SeenSession],
    at_ms: i64,
) -> Vec<Event> {
    let mut events = Vec::new();
    let mut next = KnownSessions::new();
    for seen in current {
        if next.contains_key(&seen.instance) {
            continue;
        }
        let event = |kind, id, logon| {
            Event::new(at_ms, kind)
                .instance(&seen.instance)
                .session(Some(id))
                .logon(logon)
        };
        let on = || event(EventKind::SessionOn, seen.id, seen.logon_ms).detail(&seen.state);
        match known.get(&seen.instance) {
            None => events.push(on()),
            Some(old) if old.differs(seen.id, seen.logon_ms) => {
                events.push(event(EventKind::SessionOff, old.id, old.logon_ms));
                events.push(on());
            }
            Some(old) if !old.state.is_empty() && old.state != seen.state => events.push(
                event(EventKind::SessionChanged, seen.id, seen.logon_ms)
                    .detail(format!("{} -> {}", old.state, seen.state)),
            ),
            Some(_) => {}
        }
        next.insert(
            seen.instance.clone(),
            KnownSession {
                id: seen.id,
                logon_ms: seen.logon_ms,
                state: seen.state.clone(),
            },
        );
    }
    let mut gone: Vec<(&String, &KnownSession)> = known
        .iter()
        .filter(|(instance, _)| !next.contains_key(*instance))
        .collect();
    gone.sort_by(|a, b| a.0.cmp(b.0));
    for (instance, old) in gone {
        events.push(
            Event::new(at_ms, EventKind::SessionOff)
                .instance(instance)
                .session(Some(old.id))
                .logon(old.logon_ms),
        );
    }
    *known = next;
    events
}

/// The service process's own resource use at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub at_ms: i64,
    pub working_set: u64,
    pub private_bytes: u64,
    pub handles: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub from_ms: i64,
    pub to_ms: i64,
    pub instances: Vec<InstanceReport>,
    pub service: ServiceReport,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceReport {
    pub name: String,
    /// Time in the window the instance was meant to be running.
    pub running_ms: i64,
    /// Running time with the connection up and the Windows session signed in.
    pub connected_ms: i64,
    /// Sessions Windows signed in while the instance was running.
    #[serde(default)]
    pub sign_ins: u32,
    /// Established connections that ended while the instance was running.
    pub drops: u32,
    pub longest_outage_ms: i64,
    /// Sessions that ended while the instance was running. Anything inside them,
    /// such as Roblox, would have been closed.
    pub sessions_lost: u32,
    pub running_now: bool,
    /// Connected and signed in at the end of the window.
    pub connected_now: bool,
    pub last_error: Option<String>,
    /// When the latest run began, if it began inside the window: the figures
    /// count from then.
    #[serde(default)]
    pub run_from_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceReport {
    pub starts: u32,
    pub crashes: u32,
    /// Restarts of Remote Desktop Services to clear a stuck sign-in.
    #[serde(default)]
    pub rds_restarts: u32,
    pub first: Option<Usage>,
    pub last: Option<Usage>,
    pub peak_private_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Pass,
    Fail(Vec<String>),
    /// The instance was not running for long enough to judge.
    Incomplete(String),
}

impl InstanceReport {
    /// Percentage of running time with the connection up.
    pub fn availability(&self) -> Option<f64> {
        (self.running_ms > 0).then(|| self.connected_ms as f64 * 100.0 / self.running_ms as f64)
    }

    pub fn verdict(&self, window_ms: i64) -> Verdict {
        if (self.running_ms as f64) < window_ms as f64 * MIN_COVERAGE {
            return Verdict::Incomplete(format!(
                "ran for {} of {}",
                duration(self.running_ms),
                duration(window_ms)
            ));
        }
        let mut reasons = Vec::new();
        if self.sign_ins == 0 && self.connected_ms == 0 {
            reasons.push("Windows never signed the session in".into());
        }
        if self.sessions_lost > 0 {
            reasons.push(format!("session ended {}", times(self.sessions_lost)));
        }
        if let Some(availability) = self.availability()
            && availability < MIN_AVAILABILITY
        {
            reasons.push(format!("connected only {availability:.2}% of the time"));
        }
        if !self.connected_now {
            reasons.push("not connected at the end".into());
        }
        if reasons.is_empty() {
            Verdict::Pass
        } else {
            Verdict::Fail(reasons)
        }
    }
}

impl Report {
    pub fn window_ms(&self) -> i64 {
        self.to_ms - self.from_ms
    }

    /// Every instance passed and the service never crashed.
    pub fn passed(&self) -> bool {
        !self.instances.is_empty()
            && self.service.crashes == 0
            && self
                .instances
                .iter()
                .all(|i| i.verdict(self.window_ms()) == Verdict::Pass)
    }
}

#[derive(Default)]
struct Track {
    report: InstanceReport,
    connected: bool,
    /// The signed-in session, if any: id and sign-in time.
    session: Option<(u32, Option<i64>)>,
    outage_from: Option<i64>,
}

impl Track {
    /// The instance is usable: connected, and Windows has signed the session in.
    fn up(&self) -> bool {
        self.connected && self.session.is_some()
    }

    /// Forgets the figures counted so far, for a run that begins at `at`.
    fn restart(&mut self, at: i64) {
        self.report = InstanceReport {
            name: std::mem::take(&mut self.report.name),
            run_from_ms: Some(at),
            ..InstanceReport::default()
        };
        self.outage_from = None;
    }

    /// Opens or closes the current outage after a state change at `at`.
    fn settle(&mut self, at: i64, from_ms: i64, counting: bool) {
        let down = self.report.running_now && !self.up();
        match (down, self.outage_from) {
            (true, None) => self.outage_from = Some(at),
            (false, Some(start)) => {
                self.outage_from = None;
                if counting {
                    let length = at - start.max(from_ms);
                    self.report.longest_outage_ms = self.report.longest_outage_ms.max(length);
                }
            }
            _ => {}
        }
    }

    fn note_session(&mut self, id: u32, logon_ms: Option<i64>, counting: bool) {
        let previous = self.session.replace((id, logon_ms));
        if !counting || !self.report.running_now {
            return;
        }
        match previous {
            None => self.report.sign_ins += 1,
            Some((old_id, old_logon)) => {
                let other =
                    old_id != id || matches!((old_logon, logon_ms), (Some(a), Some(b)) if a != b);
                if other {
                    self.report.sessions_lost += 1;
                    self.report.sign_ins += 1;
                }
            }
        }
    }
}

struct Builder {
    tracks: HashMap<String, Track>,
    service: ServiceReport,
    from_ms: i64,
}

impl Builder {
    fn advance(&mut self, from: i64, to: i64) {
        let elapsed = to - from;
        if elapsed <= 0 {
            return;
        }
        for track in self.tracks.values_mut() {
            if track.report.running_now {
                track.report.running_ms += elapsed;
                if track.up() {
                    track.report.connected_ms += elapsed;
                }
            }
        }
    }

    fn apply(&mut self, event: &Event, at: i64, counting: bool) {
        let from_ms = self.from_ms;
        let Some(name) = &event.instance else {
            match event.kind {
                EventKind::ServiceStarted if counting => self.service.starts += 1,
                EventKind::RdsRestarted if counting => self.service.rds_restarts += 1,
                EventKind::ServiceStopping | EventKind::ServiceCrashed => {
                    let crashed = event.kind == EventKind::ServiceCrashed;
                    if crashed && counting {
                        self.service.crashes += 1;
                    }
                    for track in self.tracks.values_mut() {
                        if crashed && counting && track.up() && track.report.running_now {
                            track.report.drops += 1;
                        }
                        track.connected = false;
                        track.settle(at, from_ms, counting);
                    }
                }
                _ => {}
            }
            return;
        };
        let Some(track) = self.tracks.get_mut(name) else {
            return;
        };
        match event.kind {
            EventKind::Started => {
                // Starting a stopped instance begins a new run, and the report
                // covers only its latest run. A resume after the service restarts
                // finds it still running and keeps the figures.
                if counting && !track.report.running_now {
                    track.restart(at);
                }
                track.report.running_now = true;
            }
            EventKind::Stopped => {
                track.report.running_now = false;
                track.connected = false;
            }
            EventKind::Connected => track.connected = true,
            EventKind::Lost => {
                if counting && track.up() && track.report.running_now {
                    track.report.drops += 1;
                }
                track.connected = false;
                if counting {
                    track.report.last_error.clone_from(&event.detail);
                }
            }
            EventKind::Failed => {
                if counting {
                    track.report.last_error.clone_from(&event.detail);
                }
            }
            EventKind::SessionOn => {
                if let Some(id) = event.session {
                    track.note_session(id, event.logon_ms, counting);
                }
            }
            EventKind::SessionOff => {
                if counting && track.report.running_now && track.session.is_some() {
                    track.report.sessions_lost += 1;
                }
                track.session = None;
            }
            _ => {}
        }
        track.settle(at, from_ms, counting);
    }
}

/// Builds the report for `names` over `from_ms..to_ms`.
///
/// `prior` holds events before the window that set the starting state (the latest
/// of each kind per instance is enough); `events` holds the window's events. Both
/// must be in time order.
pub fn build_report(
    names: &[String],
    prior: &[Event],
    events: &[Event],
    samples: &[Usage],
    from_ms: i64,
    to_ms: i64,
) -> Report {
    let mut builder = Builder {
        tracks: names
            .iter()
            .map(|name| {
                let track = Track {
                    report: InstanceReport {
                        name: name.clone(),
                        ..InstanceReport::default()
                    },
                    ..Track::default()
                };
                (name.clone(), track)
            })
            .collect(),
        service: ServiceReport::default(),
        from_ms,
    };
    for event in prior {
        builder.apply(event, event.at_ms, false);
    }
    let mut now = from_ms;
    for event in events {
        let at = event.at_ms.clamp(from_ms, to_ms).max(now);
        builder.advance(now, at);
        now = at;
        builder.apply(event, at, true);
    }
    builder.advance(now, to_ms);

    let mut service = builder.service;
    service.first = samples.first().copied();
    service.last = samples.last().copied();
    service.peak_private_bytes = samples.iter().map(|s| s.private_bytes).max().unwrap_or(0);
    let instances = names
        .iter()
        .filter_map(|name| builder.tracks.remove(name))
        .map(|mut track| {
            if let Some(start) = track.outage_from {
                let length = to_ms - start.max(from_ms);
                track.report.longest_outage_ms = track.report.longest_outage_ms.max(length);
            }
            track.report.connected_now = track.up() && track.report.running_now;
            track.report
        })
        .collect();
    Report {
        from_ms,
        to_ms,
        instances,
        service,
    }
}

/// The report as plain text, for `nexus-instance-manager-service report`.
pub fn render_text(report: &Report) -> String {
    let window = report.window_ms();
    let mut out = String::new();
    let _ = writeln!(out, "NIM soak report");
    let _ = writeln!(
        out,
        "Window: {} to {} ({})",
        utc(report.from_ms),
        utc(report.to_ms),
        duration(window)
    );
    let _ = writeln!(out);
    if report.instances.is_empty() {
        let _ = writeln!(out, "No instances.");
    }
    let mut passed = 0;
    for instance in &report.instances {
        let verdict = match instance.verdict(window) {
            Verdict::Pass => {
                passed += 1;
                "PASS".to_owned()
            }
            Verdict::Fail(reasons) => format!("FAIL: {}", reasons.join("; ")),
            Verdict::Incomplete(reason) => format!("INCOMPLETE: {reason}"),
        };
        let _ = writeln!(out, "{}  {verdict}", instance.name);
        let _ = writeln!(out, "  {}", summary(instance));
        if let Some(error) = &instance.last_error {
            let _ = writeln!(out, "  last error: {error}");
        }
    }
    let service = &report.service;
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Service: {} {}, {} {}",
        service.starts,
        plural(service.starts, "start", "starts"),
        service.crashes,
        plural(service.crashes, "crash", "crashes")
    );
    if service.rds_restarts > 0 {
        let _ = writeln!(
            out,
            "  restarted Remote Desktop Services {} to clear stuck sign-ins",
            times(service.rds_restarts)
        );
    }
    if let (Some(first), Some(last)) = (service.first, service.last) {
        let _ = writeln!(
            out,
            "  private memory {} -> {} (peak {}), working set {} -> {}, handles {} -> {}",
            bytes(first.private_bytes),
            bytes(last.private_bytes),
            bytes(service.peak_private_bytes),
            bytes(first.working_set),
            bytes(last.working_set),
            first.handles,
            last.handles
        );
    }
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "Result: {} ({passed} of {} instances passed{})",
        if report.passed() {
            "PASS"
        } else {
            "NOT PASSED"
        },
        report.instances.len(),
        if service.crashes > 0 {
            ", service crashed"
        } else {
            ""
        }
    );
    out
}

/// One line of figures for an instance.
pub fn summary(instance: &InstanceReport) -> String {
    let Some(availability) = instance.availability() else {
        return "not running in this window".into();
    };
    format!(
        "signed in and connected {availability:.2}% of {} running, {} {}, {} {}, longest outage {}, {} {} lost, {}",
        duration(instance.running_ms),
        instance.sign_ins,
        plural(instance.sign_ins, "sign-in", "sign-ins"),
        instance.drops,
        plural(instance.drops, "drop", "drops"),
        duration(instance.longest_outage_ms),
        instance.sessions_lost,
        plural(instance.sessions_lost, "session", "sessions"),
        if instance.connected_now {
            "signed in now"
        } else if instance.running_now {
            "not signed in now"
        } else {
            "stopped now"
        }
    )
}

fn plural(n: u32, one: &'static str, many: &'static str) -> &'static str {
    if n == 1 { one } else { many }
}

fn times(n: u32) -> String {
    format!("{n} {}", plural(n, "time", "times"))
}

/// `1d 2h`, `3h 4m`, `5m 6s`, `7s`.
pub fn duration(ms: i64) -> String {
    let seconds = ms.max(0) / 1000;
    let (days, hours, minutes, secs) = (
        seconds / 86_400,
        seconds / 3600 % 24,
        seconds / 60 % 60,
        seconds % 60,
    );
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {minutes}m")
    } else if minutes > 0 {
        format!("{minutes}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

/// How long before `now_ms` the moment `at_ms` was.
pub fn ago(now_ms: i64, at_ms: i64) -> String {
    let elapsed = now_ms - at_ms;
    if elapsed < 10_000 {
        "just now".into()
    } else {
        format!("{} ago", duration(elapsed))
    }
}

pub fn bytes(n: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if n as f64 >= 1024.0 * MIB {
        format!("{:.2} GB", n as f64 / (1024.0 * MIB))
    } else {
        format!("{:.1} MB", n as f64 / MIB)
    }
}

/// `2026-11-26 04:05:06 UTC`.
pub fn utc(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let days = seconds.div_euclid(86_400);
    let of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        of_day / 3600,
        of_day / 60 % 60,
        of_day % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;

    fn on(at: i64, name: &str, kind: EventKind) -> Event {
        Event::new(at, kind).instance(name)
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    /// Windows signed in session `id` at `logon`.
    fn signed_in(at: i64, name: &str, id: u32, logon: i64) -> Event {
        on(at, name, EventKind::SessionOn)
            .session(Some(id))
            .logon(Some(logon))
            .detail("Active")
    }

    /// Started an hour before the window, connected and signed in to session 2.
    fn up_before(name: &str) -> Vec<Event> {
        vec![
            on(-HOUR, name, EventKind::Started),
            on(-HOUR, name, EventKind::Connected),
            signed_in(-HOUR + 2_000, name, 2, -HOUR + 1_000),
        ]
    }

    fn day(prior: &[Event], events: &[Event]) -> Report {
        build_report(&names(&["a"]), prior, events, &[], 0, 24 * HOUR)
    }

    /// Every kind. A kind missing here is caught by `every_kind_is_listed`.
    const ALL: [EventKind; 15] = [
        EventKind::ServiceStarted,
        EventKind::ServiceStopping,
        EventKind::ServiceCrashed,
        EventKind::Started,
        EventKind::Stopped,
        EventKind::Connected,
        EventKind::Lost,
        EventKind::Failed,
        EventKind::SessionOn,
        EventKind::SessionChanged,
        EventKind::SessionOff,
        EventKind::SignInStuck,
        EventKind::RdsRestarted,
        EventKind::SignOutFailed,
        EventKind::RdpPatch,
    ];

    #[test]
    fn every_kind_is_listed() {
        // Fails to compile when a kind is added: add it here and to `ALL`.
        let position = |kind: EventKind| match kind {
            EventKind::ServiceStarted => 0,
            EventKind::ServiceStopping => 1,
            EventKind::ServiceCrashed => 2,
            EventKind::Started => 3,
            EventKind::Stopped => 4,
            EventKind::Connected => 5,
            EventKind::Lost => 6,
            EventKind::Failed => 7,
            EventKind::SessionOn => 8,
            EventKind::SessionChanged => 9,
            EventKind::SessionOff => 10,
            EventKind::SignInStuck => 11,
            EventKind::RdsRestarted => 12,
            EventKind::SignOutFailed => 13,
            EventKind::RdpPatch => 14,
        };
        for (i, kind) in ALL.into_iter().enumerate() {
            assert_eq!(position(kind), i);
        }
    }

    #[test]
    fn kinds_round_trip_and_match_json() {
        for kind in ALL {
            assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
            assert_eq!(
                serde_json::to_string(&kind).unwrap(),
                format!("\"{}\"", kind.as_str())
            );
        }
        assert_eq!(EventKind::parse("nonsense"), None);
    }

    #[test]
    fn events_without_logon_time_still_parse() {
        let json =
            r#"{"at_ms":1,"instance":null,"kind":"service_started","session":null,"detail":null}"#;
        let event: Event = serde_json::from_str(json).unwrap();
        assert_eq!(event.logon_ms, None);
    }

    #[test]
    fn describes_events() {
        let event = on(0, "a", EventKind::SessionChanged)
            .session(Some(3))
            .detail("Active -> Disconnected");
        assert_eq!(
            event.describe(),
            "session state changed (session 3): Active -> Disconnected"
        );
        assert_eq!(on(0, "a", EventKind::Connected).describe(), "connected");
    }

    #[test]
    fn steady_session_passes() {
        let report = day(&up_before("a"), &[]);
        let a = &report.instances[0];
        assert_eq!(a.running_ms, 24 * HOUR);
        assert_eq!(a.connected_ms, 24 * HOUR);
        assert_eq!((a.drops, a.sessions_lost, a.longest_outage_ms), (0, 0, 0));
        assert!(a.connected_now);
        assert_eq!(a.verdict(report.window_ms()), Verdict::Pass);
        assert!(report.passed());
    }

    #[test]
    fn drops_that_rejoin_the_same_session_pass() {
        let events = [
            on(HOUR, "a", EventKind::Lost).detail("reset"),
            on(HOUR + 1_000, "a", EventKind::Failed).detail("refused"),
            on(HOUR + 30_000, "a", EventKind::Connected),
            on(2 * HOUR, "a", EventKind::Lost).detail("reset"),
            on(2 * HOUR + 10_000, "a", EventKind::Connected),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!(a.drops, 2);
        assert_eq!(a.longest_outage_ms, 30_000);
        assert_eq!(a.connected_ms, 24 * HOUR - 40_000);
        assert_eq!(a.last_error.as_deref(), Some("reset"));
        assert_eq!(a.sessions_lost, 0);
        assert_eq!(a.verdict(report.window_ms()), Verdict::Pass);
    }

    #[test]
    fn connections_without_a_signed_in_session_do_not_count() {
        // The server ends each connection about 32 seconds in, before Windows signs
        // the session in; the client reconnects a second later.
        let mut events = vec![on(0, "a", EventKind::Started)];
        let mut at = 1_000;
        while at < 24 * HOUR - 40_000 {
            events.push(on(at, "a", EventKind::Connected));
            events.push(on(at + 32_000, "a", EventKind::Lost).detail("logging off"));
            at += 33_000;
        }
        events.push(on(at, "a", EventKind::Connected));
        let report = day(&[], &events);
        let a = &report.instances[0];
        assert_eq!(a.connected_ms, 0);
        assert_eq!(a.sign_ins, 0);
        assert_eq!(a.drops, 0, "nothing usable was dropped");
        assert!(!a.connected_now);
        let Verdict::Fail(reasons) = a.verdict(report.window_ms()) else {
            panic!("expected a failure");
        };
        assert!(reasons[0].contains("never signed the session in"));
    }

    #[test]
    fn a_reused_session_id_with_a_new_sign_in_is_a_lost_session() {
        let events = [
            on(HOUR, "a", EventKind::Lost),
            on(HOUR + 2_000, "a", EventKind::Connected),
            signed_in(HOUR + 5_000, "a", 2, HOUR + 3_000),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!((a.sessions_lost, a.sign_ins, a.drops), (1, 1, 1));
        // Without a session-ended event in between, the old session counts as up
        // again once the link is back.
        assert_eq!(a.longest_outage_ms, 2_000);
        assert!(
            matches!(a.verdict(report.window_ms()), Verdict::Fail(r) if r[0].contains("session ended 1 time"))
        );
        assert!(!report.passed());
    }

    #[test]
    fn session_off_while_running_is_counted_once() {
        let events = [
            on(HOUR, "a", EventKind::SessionOff).session(Some(2)),
            on(HOUR, "a", EventKind::Lost),
            on(HOUR + 2_000, "a", EventKind::Connected),
            signed_in(HOUR + 3_000, "a", 5, HOUR + 2_500),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!((a.sessions_lost, a.sign_ins), (1, 1));
        assert_eq!(a.longest_outage_ms, 3_000);
    }

    #[test]
    fn stopping_is_not_a_loss() {
        let events = [
            on(HOUR, "a", EventKind::Stopped),
            on(HOUR, "a", EventKind::SessionOff).session(Some(2)),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!((a.drops, a.sessions_lost), (0, 0));
        assert_eq!(a.running_ms, HOUR);
        assert!(!a.running_now && !a.connected_now);
        assert!(matches!(
            a.verdict(report.window_ms()),
            Verdict::Incomplete(_)
        ));
    }

    #[test]
    fn starting_again_counts_from_the_new_run() {
        let events = [
            on(HOUR, "a", EventKind::Lost).detail("gone"),
            on(2 * HOUR, "a", EventKind::Stopped),
            on(2 * HOUR, "a", EventKind::SessionOff).session(Some(2)),
            on(3 * HOUR, "a", EventKind::Started),
            on(3 * HOUR, "a", EventKind::Connected),
            signed_in(3 * HOUR + 1_000, "a", 3, 3 * HOUR + 500),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!(a.run_from_ms, Some(3 * HOUR));
        assert_eq!(a.running_ms, 21 * HOUR);
        assert_eq!(a.connected_ms, 21 * HOUR - 1_000);
        assert_eq!((a.drops, a.sessions_lost, a.sign_ins), (0, 0, 1));
        assert_eq!(a.longest_outage_ms, 1_000);
        assert_eq!(a.last_error, None);
        assert!(a.connected_now);
    }

    #[test]
    fn service_crash_drops_the_link_but_keeps_the_session() {
        let events = [
            Event::new(HOUR, EventKind::ServiceCrashed),
            Event::new(HOUR + 60_000, EventKind::ServiceStarted),
            on(HOUR + 60_000, "a", EventKind::Started).detail("resumed"),
            signed_in(HOUR + 61_000, "a", 2, -HOUR + 1_000),
            on(HOUR + 65_000, "a", EventKind::Connected),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!((report.service.crashes, report.service.starts), (1, 1));
        assert_eq!((a.drops, a.sessions_lost), (1, 0));
        assert_eq!(a.longest_outage_ms, 65_000);
        assert_eq!(a.verdict(report.window_ms()), Verdict::Pass);
        assert!(!report.passed(), "a crash fails the soak");
    }

    #[test]
    fn a_restart_of_windows_loses_the_session() {
        // The service stops at shutdown; after boot the watcher finds the session gone.
        let events = [
            Event::new(HOUR, EventKind::ServiceStopping),
            Event::new(2 * HOUR, EventKind::ServiceStarted),
            on(2 * HOUR, "a", EventKind::Started).detail("resumed"),
            on(2 * HOUR + 1_000, "a", EventKind::SessionOff).session(Some(2)),
            on(2 * HOUR + 2_000, "a", EventKind::Connected),
            signed_in(2 * HOUR + 9_000, "a", 2, 2 * HOUR + 5_000),
        ];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!(a.sessions_lost, 1);
        assert_eq!(a.longest_outage_ms, HOUR + 9_000);
    }

    #[test]
    fn outage_still_open_at_the_end() {
        let events = [on(23 * HOUR, "a", EventKind::Lost).detail("gone")];
        let report = day(&up_before("a"), &events);
        let a = &report.instances[0];
        assert_eq!(a.longest_outage_ms, HOUR);
        assert!(!a.connected_now);
        let Verdict::Fail(reasons) = a.verdict(report.window_ms()) else {
            panic!("expected a failure");
        };
        assert!(reasons.iter().any(|r| r.contains("connected only")));
        assert!(
            reasons
                .iter()
                .any(|r| r.contains("not connected at the end"))
        );
    }

    #[test]
    fn outage_from_before_the_window_is_clipped() {
        let prior = [
            on(-HOUR, "a", EventKind::Started),
            on(-HOUR, "a", EventKind::Failed),
        ];
        let events = [
            on(MIN, "a", EventKind::Connected),
            signed_in(MIN, "a", 2, MIN),
        ];
        let report = build_report(&names(&["a"]), &prior, &events, &[], 0, HOUR);
        let a = &report.instances[0];
        assert_eq!(a.longest_outage_ms, MIN);
        assert_eq!((a.drops, a.sign_ins), (0, 1));
    }

    #[test]
    fn unknown_instances_are_ignored_and_order_is_kept() {
        let events = [on(0, "gone", EventKind::Started)];
        let report = build_report(&names(&["b", "a"]), &[], &events, &[], 0, HOUR);
        let order: Vec<&str> = report.instances.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(order, ["b", "a"]);
        assert_eq!(summary(&report.instances[0]), "not running in this window");
        assert!(!report.passed());
    }

    #[test]
    fn counts_remote_desktop_restarts() {
        let events = [
            on(HOUR, "a", EventKind::SignInStuck).detail("restarting"),
            Event::new(HOUR, EventKind::RdsRestarted).detail("done"),
        ];
        let report = day(&up_before("a"), &events);
        assert_eq!(report.service.rds_restarts, 1);
        assert!(render_text(&report).contains("restarted Remote Desktop Services 1 time"));
    }

    #[test]
    fn service_usage_figures() {
        let usage = |at, private_bytes, handles| Usage {
            at_ms: at,
            working_set: 1,
            private_bytes,
            handles,
        };
        let samples = [usage(0, 10, 100), usage(1, 30, 120), usage(2, 20, 110)];
        let report = build_report(&[], &[], &[], &samples, 0, HOUR);
        assert_eq!(report.service.first.unwrap().handles, 100);
        assert_eq!(report.service.last.unwrap().handles, 110);
        assert_eq!(report.service.peak_private_bytes, 30);
    }

    #[test]
    fn renders_text() {
        let samples = [Usage {
            at_ms: 0,
            working_set: 20 * 1024 * 1024,
            private_bytes: 12 * 1024 * 1024,
            handles: 200,
        }];
        let report = build_report(&names(&["a"]), &up_before("a"), &[], &samples, 0, 24 * HOUR);
        let text = render_text(&report);
        assert!(
            text.contains("Window: 1970-01-01 00:00:00 UTC to 1970-01-02 00:00:00 UTC (1d 0h)")
        );
        assert!(text.contains("a  PASS"));
        assert!(
            text.contains("signed in and connected 100.00% of 1d 0h running, 0 sign-ins, 0 drops")
        );
        assert!(text.contains("signed in now"));
        assert!(text.contains("private memory 12.0 MB -> 12.0 MB"));
        assert!(text.contains("Result: PASS (1 of 1 instances passed)"));
    }

    fn seen(instance: &str, id: u32, logon: i64, state: &str) -> SeenSession {
        SeenSession {
            instance: instance.into(),
            id,
            logon_ms: Some(logon),
            state: state.into(),
        }
    }

    fn kinds(events: &[Event]) -> Vec<(EventKind, &str, Option<u32>)> {
        events
            .iter()
            .map(|e| (e.kind, e.instance.as_deref().unwrap(), e.session))
            .collect()
    }

    #[test]
    fn session_diffs() {
        let mut known = KnownSessions::new();
        let first = [seen("a", 2, 10, "Active"), seen("b", 3, 11, "Active")];
        let events = session_events(&mut known, &first, 1);
        assert_eq!(
            kinds(&events),
            [
                (EventKind::SessionOn, "a", Some(2)),
                (EventKind::SessionOn, "b", Some(3))
            ]
        );
        assert_eq!(events[0].logon_ms, Some(10));
        assert!(session_events(&mut known, &first, 2).is_empty());

        // a disconnects; b's id 3 is reused by a new sign-in.
        let second = [seen("a", 2, 10, "Disconnected"), seen("b", 3, 20, "Active")];
        let events = session_events(&mut known, &second, 3);
        assert_eq!(
            kinds(&events),
            [
                (EventKind::SessionChanged, "a", Some(2)),
                (EventKind::SessionOff, "b", Some(3)),
                (EventKind::SessionOn, "b", Some(3))
            ]
        );
        assert_eq!(events[0].detail.as_deref(), Some("Active -> Disconnected"));
        assert_eq!(
            (events[1].logon_ms, events[2].logon_ms),
            (Some(11), Some(20))
        );

        let third = [seen("b", 3, 20, "Active"), seen("b", 9, 30, "Active")];
        let events = session_events(&mut known, &third, 4);
        assert_eq!(kinds(&events), [(EventKind::SessionOff, "a", Some(2))]);
        assert_eq!(known.len(), 1);
    }

    #[test]
    fn sessions_loaded_from_history_are_adopted_quietly() {
        let mut known = KnownSessions::from([(
            "a".to_string(),
            KnownSession {
                id: 2,
                logon_ms: Some(10),
                state: String::new(),
            },
        )]);
        assert!(session_events(&mut known, &[seen("a", 2, 10, "Active")], 1).is_empty());
        assert_eq!(known["a"].state, "Active");
    }

    #[test]
    fn formats_durations_and_dates() {
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(59_999), "59s");
        assert_eq!(duration(5 * MIN + 6_000), "5m 6s");
        assert_eq!(duration(3 * HOUR + 4 * MIN), "3h 4m");
        assert_eq!(duration(26 * HOUR), "1d 2h");
        assert_eq!(ago(10_000, 5_000), "just now");
        assert_eq!(ago(2 * MIN, 0), "2m 0s ago");
        assert_eq!(utc(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(utc(951_782_400_000), "2000-02-29 00:00:00 UTC");
        assert_eq!(utc(1_795_667_106_000), "2026-11-26 04:25:06 UTC");
        assert_eq!(bytes(1536 * 1024), "1.5 MB");
        assert_eq!(bytes(3 * 1024 * 1024 * 1024), "3.00 GB");
    }
}
