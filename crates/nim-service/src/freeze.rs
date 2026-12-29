//! Watches running instances' screens and acts only when a session is really
//! stuck.
//!
//! Silence alone is not a freeze: Windows sends a Remote Desktop client nothing
//! while nothing on the screen changes (an idle desktop, a minimized or paused
//! game). So after `FROZEN_AFTER` of silence the watch first asks the connection
//! for the whole screen again (a probe, Refresh Rect). A live session answers at
//! once, even if nothing changed: then the screen is static and is left alone,
//! and the next probe waits longer each time (up to `PROBE_AT_MOST`). Only a
//! session that does not answer within `PROBE_WAIT` is unresponsive; the service
//! then looks at it (`unhealthy`: session state, DWM, held frame acknowledgements,
//! capture agent). One that is unhealthy is reconnected or restarted. One that
//! looks healthy is left alone: the manager warns and offers to restart it, since
//! a silent connection alone was wrong too often.
//!
//! While a capture agent holds an instance's screen, Windows leaves
//! these probes unanswered although the session is fine, whether or not the
//! manager shows the instance (seen 2026-12-22: healthy instances restarted every
//! few minutes). The agent reports several times a second even when nothing
//! changes, so its messages count as updates too.
//!
//! An agent's messages say nothing of the session's state or its DWM, so those are
//! looked at every `HEALTH_EVERY` whatever arrives: a session that was well and has
//! been broken for `BROKEN_FOR` is restarted without any probe.
//!
//! Both cost more than they seem: Windows starts a short-lived session for every
//! Remote Desktop connection, and Roblox closes in every session on the PC when
//! one starts (seen 2026-12-14). So actions on one instance are spaced out
//! (`ACTION_BACKOFF`, doubling) and capped (`RESTARTS_AT_MOST` in
//! `RESTART_WINDOW`, then "left as it is").
//!
//! Also restarts instances whose session's DWM keeps crashing: Windows then ends
//! each connection soon after it starts ("The DWM process running in the remote
//! session terminated unexpectedly"), and the session never recovers by itself.
//! Such a loop also held the graphics driver, so that no program on the PC could
//! open the GPU until the session was signed out. Both kinds of action share one
//! limit.

use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

use nim_rdp::meter::AgentState;

use crate::instances::Health;

/// Silence this long gets a probe.
pub const FROZEN_AFTER: Duration = Duration::from_secs(10);
/// A static screen is probed again after at most this much more silence.
pub const PROBE_AT_MOST: Duration = Duration::from_secs(5 * 60);
/// How long a probe has to be answered.
pub const PROBE_WAIT: Duration = Duration::from_secs(6);
/// Not probed this long after connecting: the server sends the first screen.
pub const STARTUP_GRACE: Duration = Duration::from_secs(30);
/// After acting on an unresponsive instance, the next action on it waits at least
/// this long, doubling with each action within `RESTART_WINDOW`.
pub const ACTION_BACKOFF: Duration = Duration::from_secs(2 * 60);
/// At most this many actions on one instance within `RESTART_WINDOW`; then it is
/// left as it is (and the log says so), so a session that freezes every time is
/// not restarted forever.
pub const RESTARTS_AT_MOST: usize = 3;
pub const RESTART_WINDOW: Duration = Duration::from_secs(30 * 60);
/// This many DWM crashes of one session within `CRASH_WINDOW` count as a loop.
pub const CRASHES_TO_RESTART: usize = 3;
pub const CRASH_WINDOW: Duration = Duration::from_secs(5 * 60);
/// An unresponsive instance left alone is probed again after this much longer.
pub const LEFT_ALONE_FOR: Duration = Duration::from_secs(60);
/// How often each connected instance's session and DWM are looked at.
pub const HEALTH_EVERY: Duration = Duration::from_secs(6);
/// A session broken this long is restarted: DWM comes back by itself sooner.
pub const BROKEN_FOR: Duration = Duration::from_secs(12);
/// How often the watch looks.
pub const CHECK_EVERY: Duration = Duration::from_secs(2);

/// One running instance's connection, as the watch sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Seen {
    pub connected: bool,
    /// Signs of life on this connection so far: server messages, and the capture
    /// agent's while it draws the screen (`LinkMeter::signs_of_life`).
    pub updates: u64,
    /// The server was asked not to send the screen: silence is expected.
    pub suppressed: bool,
    /// Connections ended by a crash of the session's DWM, ever (only goes up).
    pub dwm_crashes: u64,
}

struct Track {
    updates: u64,
    changed_at: Instant,
    connected_at: Instant,
    /// A probe asked at this time, not answered yet.
    probe: Option<Instant>,
    /// Silence that gets the next probe.
    probe_after: Duration,
}

/// What the watch decided about an instance.
#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Silent this long: ask the connection for the whole screen.
    Probe(Duration),
    /// The probe was answered after this long of silence: the session is alive
    /// and its screen just does not change. Left alone.
    Static(Duration),
    /// Silent this long, and a probe went unanswered: look at the session, and
    /// reconnect or restart it if it is `unhealthy` (`act_on`), else `leave` it.
    Unresponsive(Duration),
    /// Restart it: its DWM crashed this many times within `CRASH_WINDOW`.
    CrashLoop(usize),
    /// Unresponsive or crash-looping, but acted on `RESTARTS_AT_MOST` times
    /// recently: left alone.
    GivenUp,
}

/// An instance's DWM crashes, as the watch has counted them.
struct Crashes {
    /// `Seen::dwm_crashes` when last looked at.
    seen: u64,
    /// When the watch saw each crash within `CRASH_WINDOW`.
    at: VecDeque<Instant>,
}

/// Whether a watched session is broken.
struct Condition {
    /// The connection's update count then: fewer means a new connection.
    updates: u64,
    /// It was seen well on this connection. Until then it may be signing in.
    was_well: bool,
    broken_since: Option<Instant>,
}

/// What to do about an unhealthy instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Go,
    /// Acted on `RESTARTS_AT_MOST` times recently; said once.
    GiveUp,
    /// Acted on just before, or given up already.
    Wait,
}

/// What is wrong with a session by itself, connection aside: only a restart helps.
/// What could not be told is not held against it.
pub fn broken(health: &Health) -> Option<String> {
    match health.session {
        None if health.sessions_known => return Some("its session is gone".into()),
        Some((_, state)) if !matches!(state, "Active" | "Connected") => {
            return Some(format!("its session is {state}"));
        }
        _ => {}
    }
    (health.dwm == Some(false)).then(|| "the session's DWM is not running".into())
}

/// What is wrong with an instance whose connection did not answer, and whether it
/// needs a restart (sign-out and sign-in) rather than a new connection; `None` if
/// everything else about it looks healthy.
pub fn unhealthy(health: &Health) -> Option<(String, bool)> {
    if let Some(cause) = broken(health) {
        return Some((cause, true));
    }
    if health.acks.held > 0
        && health
            .acks
            .since_last
            .is_none_or(|since| since > Duration::from_secs(5))
    {
        return Some((
            format!(
                "the server waits for {} unacknowledged frames (none acknowledged for a while)",
                health.acks.held
            ),
            false,
        ));
    }
    (health.agent == AgentState::Failing).then(|| {
        (
            "neither the connection nor the capture agent in the session answers".into(),
            false,
        )
    })
}

#[derive(Default)]
pub struct FreezeWatch {
    conditions: HashMap<String, Condition>,
    tracks: HashMap<String, Track>,
    crashes: HashMap<String, Crashes>,
    restarts: HashMap<String, VecDeque<Instant>>,
    /// Instances already reported as given up, so the log says it once.
    given_up: HashMap<String, Instant>,
    /// Instances whose last probe went unanswered, with their update count then:
    /// until the connection receives anything again (or ends), their screen is
    /// stuck rather than static.
    unanswered: HashMap<String, u64>,
}

impl FreezeWatch {
    /// Looks at the running instances' connections at `now`: what to do about
    /// each, if anything.
    pub fn check(&mut self, now: Instant, seen: &[(String, Seen)]) -> Vec<(String, Verdict)> {
        self.tracks.retain(|name, _| {
            seen.iter()
                .any(|(n, s)| n == name && s.connected && !s.suppressed)
        });
        self.crashes
            .retain(|name, _| seen.iter().any(|(n, _)| n == name));
        self.conditions.retain(|name, condition| {
            seen.iter()
                .any(|(n, s)| n == name && s.connected && s.updates >= condition.updates)
        });
        self.unanswered.retain(|name, updates| {
            seen.iter()
                .any(|(n, s)| n == name && s.connected && !s.suppressed && s.updates == *updates)
        });
        let mut verdicts = Vec::new();
        for (name, s) in seen {
            if let Some(crashes) = self.crash_loop(now, name, s) {
                if let Some(verdict) = self.act(now, name, Verdict::CrashLoop(crashes), false) {
                    verdicts.push((name.clone(), verdict));
                }
                continue;
            }
            if !s.connected || s.suppressed {
                continue;
            }
            let track = self.tracks.entry(name.clone()).or_insert(Track {
                updates: s.updates,
                changed_at: now,
                connected_at: now,
                probe: None,
                probe_after: FROZEN_AFTER,
            });
            if s.updates != track.updates {
                // Counters start from zero on a new connection: a change either way.
                if s.updates < track.updates {
                    track.connected_at = now;
                    track.probe_after = FROZEN_AFTER;
                }
                track.updates = s.updates;
                match track.probe.take() {
                    Some(asked) => {
                        // Alive; its screen was still. Probe less often while it stays so.
                        let silent = asked.saturating_duration_since(track.changed_at);
                        track.probe_after = (track.probe_after * 2).min(PROBE_AT_MOST);
                        verdicts.push((name.clone(), Verdict::Static(silent)));
                    }
                    None => {
                        if now.saturating_duration_since(track.changed_at) < FROZEN_AFTER {
                            // Changing on its own: back to probing soon after it stops.
                            track.probe_after = FROZEN_AFTER;
                        }
                    }
                }
                track.changed_at = now;
                continue;
            }
            let silent = now.saturating_duration_since(track.changed_at);
            if let Some(asked) = track.probe {
                if now.saturating_duration_since(asked) < PROBE_WAIT {
                    continue;
                }
                track.probe = None;
                self.unanswered.insert(name.clone(), s.updates);
                verdicts.push((name.clone(), Verdict::Unresponsive(silent)));
                continue;
            }
            if silent < track.probe_after
                || now.saturating_duration_since(track.connected_at) < STARTUP_GRACE
            {
                continue;
            }
            track.probe = Some(now);
            verdicts.push((name.clone(), Verdict::Probe(silent)));
        }
        verdicts
    }

    /// Whether to act on `name`, which is unhealthy, now; counts it if so.
    pub fn act_on(&mut self, now: Instant, name: &str) -> Action {
        // The verdict only comes back when it may go ahead.
        match self.act(now, name, Verdict::Unresponsive(Duration::ZERO), true) {
            Some(Verdict::GivenUp) => Action::GiveUp,
            Some(_) => Action::Go,
            None => Action::Wait,
        }
    }

    /// `name` did not answer but looks healthy: probed again only after
    /// `LEFT_ALONE_FOR`.
    pub fn leave(&mut self, name: &str, silent: Duration) {
        if let Some(track) = self.tracks.get_mut(name) {
            track.probe_after = silent + LEFT_ALONE_FOR;
        }
    }

    /// Takes note of whether the session of `name`, connected with `updates`, is
    /// `broken` now; true once it was well and has been broken for `BROKEN_FOR`.
    pub fn condition(&mut self, now: Instant, name: &str, updates: u64, broken: bool) -> bool {
        let condition = self.conditions.entry(name.to_owned()).or_insert(Condition {
            updates,
            was_well: false,
            broken_since: None,
        });
        condition.updates = updates;
        if !broken {
            condition.was_well = true;
            condition.broken_since = None;
            return false;
        }
        let since = *condition.broken_since.get_or_insert(now);
        condition.was_well && now.saturating_duration_since(since) >= BROKEN_FOR
    }

    /// Counts `name`'s new DWM crashes; `Some(n)` once `n` of them, at least
    /// `CRASHES_TO_RESTART`, fell within `CRASH_WINDOW`. The first look only
    /// takes the count as it is.
    fn crash_loop(&mut self, now: Instant, name: &str, s: &Seen) -> Option<usize> {
        let crashes = self.crashes.entry(name.to_owned()).or_insert(Crashes {
            seen: s.dwm_crashes,
            at: VecDeque::new(),
        });
        let new = s.dwm_crashes.saturating_sub(crashes.seen);
        crashes.seen = s.dwm_crashes;
        for _ in 0..new.min(CRASHES_TO_RESTART as u64) {
            crashes.at.push_back(now);
        }
        while crashes
            .at
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= CRASH_WINDOW)
        {
            crashes.at.pop_front();
        }
        (crashes.at.len() >= CRASHES_TO_RESTART).then_some(crashes.at.len())
    }

    /// `action` if `name` has not been acted on `RESTARTS_AT_MOST` times within
    /// `RESTART_WINDOW` (and, with `backoff`, not within the backoff since the
    /// last action); otherwise `GivenUp` the first time, then nothing.
    fn act(&mut self, now: Instant, name: &str, action: Verdict, backoff: bool) -> Option<Verdict> {
        let restarts = self.restarts.entry(name.to_owned()).or_default();
        while restarts
            .front()
            .is_some_and(|at| now.saturating_duration_since(*at) >= RESTART_WINDOW)
        {
            restarts.pop_front();
        }
        if restarts.len() >= RESTARTS_AT_MOST {
            if self.given_up.contains_key(name) {
                return None;
            }
            self.given_up.insert(name.to_owned(), now);
            return Some(Verdict::GivenUp);
        }
        if backoff && let Some(last) = restarts.back() {
            let wait = ACTION_BACKOFF * (1u32 << (restarts.len() - 1).min(8));
            if now.saturating_duration_since(*last) < wait {
                return None;
            }
        }
        restarts.push_back(now);
        self.given_up.remove(name);
        // Watched afresh once it reconnects; its crashes so far are dealt with.
        self.tracks.remove(name);
        self.conditions.remove(name);
        if let Some(crashes) = self.crashes.get_mut(name) {
            crashes.at.clear();
        }
        Some(action)
    }

    /// Instances whose screen is stuck: their last probe went unanswered and
    /// their connection has received nothing since.
    pub fn unanswered(&self) -> Vec<String> {
        self.unanswered.keys().cloned().collect()
    }

    /// Whether `name` was acted on within `within` before `now`.
    pub fn acted_within(&self, name: &str, now: Instant, within: Duration) -> bool {
        self.restarts
            .get(name)
            .and_then(|r| r.iter().rev().nth(1))
            .is_some_and(|at| now.saturating_duration_since(*at) < within)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seen(updates: u64) -> Seen {
        Seen {
            connected: true,
            updates,
            suppressed: false,
            dwm_crashes: 0,
        }
    }

    fn one(name: &str, s: Seen) -> Vec<(String, Seen)> {
        vec![(name.to_owned(), s)]
    }

    #[test]
    fn a_busy_session_is_left_alone() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        for i in 0..200u64 {
            let now = start + Duration::from_secs(i);
            assert!(watch.check(now, &one("a", seen(i))).is_empty());
        }
    }

    #[test]
    fn silence_gets_a_probe_and_an_answer_means_static() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        watch.check(start, &one("a", seen(1)));
        // Within the start-up grace: not probed.
        assert!(
            watch
                .check(start + Duration::from_secs(20), &one("a", seen(1)))
                .is_empty()
        );
        watch.check(start + Duration::from_secs(40), &one("a", seen(2)));
        assert!(
            watch
                .check(start + Duration::from_secs(49), &one("a", seen(2)))
                .is_empty()
        );
        assert_eq!(
            watch.check(start + Duration::from_secs(50), &one("a", seen(2))),
            vec![("a".to_owned(), Verdict::Probe(Duration::from_secs(10)))]
        );
        // Answered: static, never restarted.
        assert_eq!(
            watch.check(start + Duration::from_secs(51), &one("a", seen(3))),
            vec![("a".to_owned(), Verdict::Static(Duration::from_secs(10)))]
        );
        // The next probe waits twice as long.
        assert!(
            watch
                .check(start + Duration::from_secs(61), &one("a", seen(3)))
                .is_empty()
        );
        assert_eq!(
            watch.check(start + Duration::from_secs(71), &one("a", seen(3))),
            vec![("a".to_owned(), Verdict::Probe(Duration::from_secs(20)))]
        );
    }

    /// The server never answers while the agent captures; once the agent goes
    /// quiet too, the session is probed as any other.
    #[test]
    fn an_agent_that_reports_keeps_its_session_from_being_probed() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        for i in 0..600u64 {
            let now = start + Duration::from_secs(2 * i);
            assert!(watch.check(now, &one("a", seen(8 * i))).is_empty());
        }
        let quiet = start + Duration::from_secs(2 * 599);
        assert_eq!(
            watch.check(quiet + FROZEN_AFTER, &one("a", seen(8 * 599))),
            vec![("a".to_owned(), Verdict::Probe(FROZEN_AFTER))]
        );
    }

    #[test]
    fn a_static_screen_is_never_acted_on() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        let mut updates = 1;
        for i in 0..20_000u64 {
            let now = start + Duration::from_secs(i);
            for (_, verdict) in watch.check(now, &one("a", seen(updates))) {
                match verdict {
                    // The refresh is answered a second later.
                    Verdict::Probe(_) => updates += 1,
                    Verdict::Static(_) => {}
                    other => panic!("acted on a static screen: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn only_an_unanswered_probe_marks_the_screen_stuck() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        watch.check(start, &one("a", seen(1)));
        let probe = start + STARTUP_GRACE;
        watch.check(probe, &one("a", seen(1)));
        // Silent but asked: not stuck yet.
        assert!(watch.unanswered().is_empty());
        // Answered: static, not stuck.
        watch.check(probe + Duration::from_secs(1), &one("a", seen(2)));
        assert!(watch.unanswered().is_empty());
        // The next probe goes unanswered: stuck, and stays so while silent.
        let probe = probe + Duration::from_secs(1) + FROZEN_AFTER * 2;
        watch.check(probe, &one("a", seen(2)));
        watch.check(probe + PROBE_WAIT, &one("a", seen(2)));
        assert_eq!(watch.unanswered(), ["a"]);
        watch.check(probe + PROBE_WAIT * 2, &one("a", seen(2)));
        assert_eq!(watch.unanswered(), ["a"]);
        // Anything received (or a new connection) clears it.
        watch.check(probe + PROBE_WAIT * 3, &one("a", seen(3)));
        assert!(watch.unanswered().is_empty());
        // So does the connection ending.
        let mut watch = FreezeWatch::default();
        watch.check(start, &one("a", seen(1)));
        watch.check(start + STARTUP_GRACE, &one("a", seen(1)));
        watch.check(start + STARTUP_GRACE + PROBE_WAIT, &one("a", seen(1)));
        assert_eq!(watch.unanswered(), ["a"]);
        let mut gone = seen(1);
        gone.connected = false;
        watch.check(start + STARTUP_GRACE + PROBE_WAIT * 2, &one("a", gone));
        assert!(watch.unanswered().is_empty());
    }

    #[test]
    fn an_unanswered_probe_is_unresponsive() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        watch.check(start, &one("a", seen(1)));
        let probe = start + STARTUP_GRACE;
        assert!(matches!(
            watch.check(probe, &one("a", seen(1)))[..],
            [(_, Verdict::Probe(_))]
        ));
        assert!(
            watch
                .check(
                    probe + PROBE_WAIT - Duration::from_secs(1),
                    &one("a", seen(1))
                )
                .is_empty()
        );
        assert_eq!(
            watch.check(probe + PROBE_WAIT, &one("a", seen(1))),
            vec![(
                "a".to_owned(),
                Verdict::Unresponsive(STARTUP_GRACE + PROBE_WAIT)
            )]
        );
    }

    fn well() -> Health {
        Health {
            sessions_known: true,
            session: Some((16, "Active")),
            dwm: Some(true),
            roblox: Some(true),
            acks: nim_rdp::meter::AckState {
                held: 0,
                since_last: Some(Duration::from_secs(17)),
            },
            agent: AgentState::Well,
        }
    }

    /// A hidden instance as on 2026-12-22, when it was restarted three times: the
    /// connection silent and its refreshes unanswered, only the agent speaking.
    #[test]
    fn a_hidden_instance_whose_agent_speaks_is_never_probed() {
        let meter = nim_rdp::LinkMeter::default();
        meter.connected("pipeline", "GPU", "TCP", (1366, 768));
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        for i in 0..1800u32 {
            for _ in 0..8 {
                meter.agent_spoke(true, true);
            }
            let seen = one("a", seen(meter.signs_of_life()));
            assert!(watch.check(start + CHECK_EVERY * i, &seen).is_empty());
        }
    }

    #[test]
    fn an_instance_that_looks_healthy_is_not_acted_on() {
        assert_eq!(unhealthy(&well()), None);
        // Nothing known is nothing wrong.
        let unknown = Health {
            sessions_known: false,
            session: None,
            dwm: None,
            roblox: None,
            agent: AgentState::Unknown,
            ..well()
        };
        assert_eq!(unhealthy(&unknown), None);
        assert_eq!(broken(&unknown), None);
    }

    #[test]
    fn an_unhealthy_instance_is_acted_on() {
        let restarts = |health: Health| unhealthy(&health).map(|(_, restart)| restart);
        let gone = Health {
            session: None,
            dwm: None,
            ..well()
        };
        assert_eq!(restarts(gone), Some(true));
        let disconnected = Health {
            session: Some((16, "Disconnected")),
            ..well()
        };
        assert_eq!(restarts(disconnected), Some(true));
        let no_dwm = Health {
            dwm: Some(false),
            ..well()
        };
        assert_eq!(restarts(no_dwm), Some(true));
        let agent_silent = Health {
            agent: AgentState::Failing,
            ..well()
        };
        assert_eq!(restarts(agent_silent), Some(false));
        let mut held = well();
        held.acks.held = 2;
        assert_eq!(restarts(held), Some(false));
    }

    /// Seen well, then broken: restarted, though its agent still speaks.
    #[test]
    fn a_session_that_breaks_is_restarted_without_a_probe() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        assert!(!watch.condition(start, "a", 1, false));
        // A short spell is not enough.
        assert!(!watch.condition(start + HEALTH_EVERY, "a", 2, true));
        assert!(!watch.condition(start + HEALTH_EVERY * 2, "a", 3, false));
        let broke = start + HEALTH_EVERY * 3;
        assert!(!watch.condition(broke, "a", 4, true));
        assert!(!watch.condition(broke + HEALTH_EVERY, "a", 5, true));
        assert!(watch.condition(broke + BROKEN_FOR, "a", 6, true));
        assert_eq!(watch.act_on(broke + BROKEN_FOR, "a"), Action::Go);
        // Its next connection starts afresh.
        assert!(!watch.condition(broke + BROKEN_FOR * 3, "a", 1, true));
    }

    #[test]
    fn a_session_still_signing_in_is_not_broken() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        for i in 0..50 {
            assert!(!watch.condition(start + HEALTH_EVERY * i, "a", 1, true));
        }
        // Well on the last connection says nothing of a new one.
        let mut watch = FreezeWatch::default();
        watch.condition(start, "a", 50, false);
        watch.check(start + CHECK_EVERY, &one("a", seen(2)));
        for i in 1..50 {
            assert!(!watch.condition(start + HEALTH_EVERY * i, "a", 2, true));
        }
    }

    #[test]
    fn one_left_alone_is_probed_less_and_never_used_up() {
        let mut watch = FreezeWatch::default();
        let mut now = Instant::now();
        let mut probes = 0;
        for _ in 0..1800 {
            now += CHECK_EVERY;
            for (_, verdict) in watch.check(now, &one("a", seen(1))) {
                match verdict {
                    Verdict::Probe(_) => probes += 1,
                    Verdict::Unresponsive(silent) => watch.leave("a", silent),
                    other => panic!("acted on: {other:?}"),
                }
            }
        }
        assert!((50..=60).contains(&probes), "{probes} probes in an hour");
        assert_eq!(watch.unanswered(), ["a"], "the manager keeps warning");
        // Turning unhealthy, it is still acted on.
        assert_eq!(watch.act_on(now, "a"), Action::Go);
    }

    /// Drives `a` silent and unhealthy until the watch acts or gives up.
    fn until_acted(watch: &mut FreezeWatch, now: &mut Instant) -> Action {
        watch.check(*now, &one("a", seen(1)));
        loop {
            *now += CHECK_EVERY;
            for (_, verdict) in watch.check(*now, &one("a", seen(1))) {
                if matches!(verdict, Verdict::Unresponsive(_)) {
                    let action = watch.act_on(*now, "a");
                    if action != Action::Wait {
                        return action;
                    }
                }
            }
        }
    }

    #[test]
    fn actions_back_off_then_give_up_and_say_so_once() {
        let mut watch = FreezeWatch::default();
        let mut now = Instant::now();
        let first = now;
        assert_eq!(until_acted(&mut watch, &mut now), Action::Go);
        let at1 = now;
        assert_eq!(until_acted(&mut watch, &mut now), Action::Go);
        assert!(now.duration_since(at1) >= ACTION_BACKOFF);
        let at2 = now;
        assert_eq!(until_acted(&mut watch, &mut now), Action::Go);
        assert!(now.duration_since(at2) >= ACTION_BACKOFF * 2);
        assert!(now.duration_since(first) < RESTART_WINDOW);
        assert_eq!(until_acted(&mut watch, &mut now), Action::GiveUp);
        for _ in 0..100 {
            now += CHECK_EVERY;
            assert_eq!(watch.act_on(now, "a"), Action::Wait);
        }
    }

    #[test]
    fn suppressed_or_disconnected_sessions_are_not_watched() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        let quiet = Seen {
            suppressed: true,
            ..seen(1)
        };
        let down = Seen {
            connected: false,
            ..seen(1)
        };
        for i in 0..300u64 {
            let now = start + Duration::from_secs(i);
            assert!(watch.check(now, &one("a", quiet)).is_empty());
            assert!(watch.check(now, &one("b", down)).is_empty());
        }
    }

    fn crashed(n: u64) -> Seen {
        Seen {
            connected: false,
            dwm_crashes: n,
            ..seen(0)
        }
    }

    #[test]
    fn crashes_before_the_watch_started_do_not_count() {
        let mut watch = FreezeWatch::default();
        let now = Instant::now();
        assert!(watch.check(now, &one("a", crashed(300))).is_empty());
        assert!(
            watch
                .check(now + Duration::from_secs(2), &one("a", crashed(301)))
                .is_empty()
        );
    }

    #[test]
    fn three_dwm_crashes_within_the_window_restart_it_once() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        watch.check(start, &one("a", crashed(0)));
        assert!(
            watch
                .check(start + Duration::from_secs(10), &one("a", crashed(1)))
                .is_empty()
        );
        assert!(
            watch
                .check(start + Duration::from_secs(40), &one("a", crashed(2)))
                .is_empty()
        );
        assert_eq!(
            watch.check(start + Duration::from_secs(90), &one("a", crashed(3))),
            vec![("a".to_owned(), Verdict::CrashLoop(3))]
        );
        // Dealt with: not restarted again until it crashes three more times.
        assert!(
            watch
                .check(start + Duration::from_secs(92), &one("a", crashed(3)))
                .is_empty()
        );
    }

    #[test]
    fn crashes_spread_out_are_not_a_loop() {
        let mut watch = FreezeWatch::default();
        let start = Instant::now();
        watch.check(start, &one("a", crashed(0)));
        for i in 1..10u64 {
            let now = start + CRASH_WINDOW / 2 * u32::try_from(i).unwrap();
            assert!(watch.check(now, &one("a", crashed(i))).is_empty());
        }
    }

    #[test]
    fn crash_loops_share_the_restart_limit_with_freezes() {
        let mut watch = FreezeWatch::default();
        let mut now = Instant::now();
        let mut count = 0;
        watch.check(now, &one("a", crashed(count)));
        for _ in 0..RESTARTS_AT_MOST {
            now += Duration::from_secs(60);
            count += 3;
            assert!(matches!(
                watch.check(now, &one("a", crashed(count)))[..],
                [(_, Verdict::CrashLoop(3))]
            ));
        }
        now += Duration::from_secs(60);
        count += 3;
        assert_eq!(
            watch.check(now, &one("a", crashed(count))),
            vec![("a".to_owned(), Verdict::GivenUp)]
        );
        // Said once; restarts again once the window has passed.
        now += Duration::from_secs(2);
        count += 3;
        assert!(watch.check(now, &one("a", crashed(count))).is_empty());
        now += RESTART_WINDOW;
        count += 3;
        assert!(matches!(
            watch.check(now, &one("a", crashed(count)))[..],
            [(_, Verdict::CrashLoop(3))]
        ));
    }
}
