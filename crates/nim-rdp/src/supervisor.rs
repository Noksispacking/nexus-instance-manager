//! Keeps one connection per instance alive, reconnecting with exponential backoff.
//!
//! Every new connection closes Roblox in every session on the PC, so the rules
//! are strict: the wait doubles from `BASE_DELAY` to `MAX_DELAY` and only goes
//! back to the start after a connection stayed up `STABLE_AFTER`; a connection
//! someone else took, or a session someone signed out, is held (see
//! `LinkError::holds`) instead of taken back. Otherwise it retries for ever, at
//! the longest wait.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nim_core::stop::StopFlag;
use tracing::{info, warn};

use crate::gate::Gate;
use crate::{Link, LinkError, Target};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkState {
    /// Waiting for its turn to sign in (see `gate`).
    Queued,
    Connecting,
    Connected,
    Retrying {
        attempt: u32,
        error: String,
    },
    /// Ended and not reconnected (see `LinkError::holds`): starting the instance
    /// again connects it.
    Held {
        reason: String,
    },
}

/// What happened to a connection, for the history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkEvent<'a> {
    Connected,
    /// An established connection ended.
    Lost {
        error: &'a str,
    },
    /// An attempt failed before the session was active.
    Failed {
        attempt: u32,
        error: &'a str,
    },
    /// An established connection ended and is not reconnected: someone else
    /// took the session, or signed it out.
    Held {
        error: &'a str,
    },
}

/// Called on the connection's own thread; must not wait on the supervisor.
pub type Observer = Arc<dyn Fn(&str, LinkEvent<'_>) + Send + Sync>;

/// Builds the target for each attempt, so secrets are read only when needed.
pub type TargetSource = Box<dyn FnMut() -> Result<Target, LinkError> + Send>;

/// Who has an instance's session, when its connection ended as if someone had
/// taken it or signed it out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionUse {
    /// Still signed in, with nobody connected to it.
    Free,
    /// Someone is connected to it.
    InUse,
    /// Signed out.
    Gone,
}

/// Looks at an instance's session; `None` when Windows cannot say now. Called on
/// the connection's own thread; must not wait on the supervisor.
pub type SessionLook = Arc<dyn Fn(&str) -> Option<SessionUse> + Send + Sync>;

struct Entry {
    stop: Arc<StopFlag>,
    state: Arc<Mutex<LinkState>>,
    /// `None` while `stop` waits for it: the entry stays, marked stopping, so no
    /// `start` makes a second connection for the key before the first is gone.
    thread: Option<JoinHandle<()>>,
}

impl Entry {
    fn running(&self) -> bool {
        self.thread
            .as_ref()
            .is_none_or(|thread| !thread.is_finished())
    }
}

pub struct Supervisor {
    link: Arc<dyn Link>,
    base_delay: Duration,
    max_delay: Duration,
    stable_after: Duration,
    observer: Option<Observer>,
    gate: Option<Arc<dyn Gate>>,
    look: Option<SessionLook>,
    look_after: Duration,
    entries: Mutex<HashMap<String, Entry>>,
}

impl Supervisor {
    pub fn new(link: Arc<dyn Link>) -> Self {
        Self::with_backoff(link, BASE_DELAY, MAX_DELAY)
    }

    pub fn with_backoff(link: Arc<dyn Link>, base_delay: Duration, max_delay: Duration) -> Self {
        Self {
            link,
            base_delay,
            max_delay,
            stable_after: STABLE_AFTER,
            observer: None,
            gate: None,
            look: None,
            look_after: LOOK_AFTER,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// How long a connection must stay up for the backoff to start over.
    pub fn with_stable_after(mut self, stable_after: Duration) -> Self {
        self.stable_after = stable_after;
        self
    }

    /// Reports connects, drops and failed attempts to `observer`.
    pub fn with_observer(mut self, observer: Observer) -> Self {
        self.observer = Some(observer);
        self
    }

    /// Asks `gate` before each connection.
    pub fn with_gate(mut self, gate: Arc<dyn Gate>) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Asks `look` before leaving alone a connection that ended as taken or signed
    /// out. While Remote Desktop Services restarts, Windows gives those reasons for
    /// sessions that are still signed in and that nobody took: those are
    /// reconnected. Without a look, all are left alone.
    pub fn with_session_look(mut self, look: SessionLook) -> Self {
        self.look = Some(look);
        self
    }

    /// How long to wait before that look.
    pub fn with_look_after(mut self, look_after: Duration) -> Self {
        self.look_after = look_after;
        self
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts holding a connection for `key`. Does nothing if one is already
    /// running, or still being stopped.
    pub fn start(&self, key: &str, target: TargetSource) {
        let mut entries = self.entries();
        if entries.get(key).is_some_and(Entry::running) {
            return;
        }
        let stop = Arc::new(StopFlag::default());
        let state = Arc::new(Mutex::new(LinkState::Connecting));
        let worker = Worker {
            key: key.to_owned(),
            link: self.link.clone(),
            target,
            stop: stop.clone(),
            state: state.clone(),
            base_delay: self.base_delay,
            max_delay: self.max_delay,
            stable_after: self.stable_after,
            observer: self.observer.clone(),
            gate: self.gate.clone(),
            look: self.look.clone(),
            look_after: self.look_after,
        };
        let thread = thread::Builder::new()
            .name(format!("link-{key}"))
            .spawn(move || worker.run())
            .expect("spawning a thread");
        entries.insert(
            key.to_owned(),
            Entry {
                stop,
                state,
                thread: Some(thread),
            },
        );
    }

    /// Disconnects `key` and waits for its thread. Returns false if it was not
    /// running (or another `stop` already waits for it).
    pub fn stop(&self, key: &str) -> bool {
        let thread = {
            let mut entries = self.entries();
            let Some(entry) = entries.get_mut(key) else {
                return false;
            };
            entry.stop.signal();
            entry.thread.take()
        };
        let Some(thread) = thread else {
            return false;
        };
        let _ = thread.join();
        self.forget_stopped(key);
        true
    }

    pub fn stop_all(&self) {
        let threads: Vec<(String, JoinHandle<()>)> = {
            let mut entries = self.entries();
            entries
                .iter_mut()
                .filter_map(|(key, entry)| {
                    entry.stop.signal();
                    Some((key.clone(), entry.thread.take()?))
                })
                .collect()
        };
        for (key, thread) in threads {
            let _ = thread.join();
            self.forget_stopped(&key);
        }
    }

    /// Removes `key`'s entry once its thread is joined, if it is still the one
    /// being stopped.
    fn forget_stopped(&self, key: &str) {
        let mut entries = self.entries();
        if entries.get(key).is_some_and(|e| e.thread.is_none()) {
            entries.remove(key);
        }
    }

    /// `None` once `stop` was called for it.
    pub fn state(&self, key: &str) -> Option<LinkState> {
        self.entries()
            .get(key)
            .filter(|e| e.thread.is_some())
            .map(|e| e.state.lock().unwrap_or_else(|e| e.into_inner()).clone())
    }
}

/// The first wait after a connection ended; it doubles with each attempt in a row.
const BASE_DELAY: Duration = Duration::from_secs(1);
/// The longest wait: from there on, one attempt a minute, for ever.
const MAX_DELAY: Duration = Duration::from_secs(60);
/// A connection that stays up this long starts the backoff over. One that drops
/// sooner (a DWM crash loop, a session that signs straight out) keeps backing
/// off, so no failure can reconnect every second.
const STABLE_AFTER: Duration = Duration::from_secs(120);
/// How long after a connection ended as taken or signed out its session is looked at:
/// long enough for a real sign-out to finish.
const LOOK_AFTER: Duration = Duration::from_secs(10);
/// How many more times to look, each a tenth of that apart, while Windows cannot say.
const LOOKS_MORE: u32 = 20;

/// `base`, doubled for each attempt after the first, capped at `max`.
fn backoff(base: Duration, max: Duration, attempt: u32) -> Duration {
    let factor = 1u32 << attempt.saturating_sub(1).min(16);
    base.saturating_mul(factor).min(max)
}

struct Worker {
    key: String,
    link: Arc<dyn Link>,
    target: TargetSource,
    stop: Arc<StopFlag>,
    state: Arc<Mutex<LinkState>>,
    base_delay: Duration,
    max_delay: Duration,
    stable_after: Duration,
    observer: Option<Observer>,
    gate: Option<Arc<dyn Gate>>,
    look: Option<SessionLook>,
    look_after: Duration,
}

impl Worker {
    fn notify(&self, event: LinkEvent<'_>) {
        if let Some(observer) = &self.observer {
            observer(&self.key, event);
        }
    }

    fn set(&self, state: LinkState) {
        *self.state.lock().unwrap_or_else(|e| e.into_inner()) = state;
    }

    fn delay(&self, attempt: u32) -> Duration {
        backoff(self.base_delay, self.max_delay, attempt)
    }

    /// Whether the session is still signed in and nobody uses it, some time after its
    /// connection ended as taken or signed out. `false` as well when Windows does
    /// not say, or `stop` was set.
    fn still_free(&self) -> bool {
        let Some(look) = &self.look else {
            return false;
        };
        let mut wait = self.look_after;
        for _ in 0..=LOOKS_MORE {
            if self.stop.wait_timeout(wait) {
                return false;
            }
            if let Some(session) = look(&self.key) {
                info!(
                    instance = self.key.as_str(),
                    ?session,
                    "looked at the session Windows said was taken or signed out"
                );
                return session == SessionUse::Free;
            }
            wait = self.look_after / 10;
        }
        false
    }

    fn run(mut self) {
        let mut attempt = 0u32;
        while !self.stop.is_set() {
            self.set(LinkState::Connecting);
            if let Some(gate) = &self.gate {
                let mut queued = || {
                    info!(
                        instance = self.key.as_str(),
                        "waiting for its turn to sign in"
                    );
                    self.set(LinkState::Queued);
                };
                if !gate.enter(&self.key, &self.stop, &mut queued) {
                    break;
                }
                self.set(LinkState::Connecting);
            }
            let mut was_connected = false;
            let mut connected_at: Option<Instant> = None;
            let result = match (self.target)() {
                Ok(target) => {
                    let link = self.link.clone();
                    let stop = self.stop.clone();
                    let state = self.state.clone();
                    let key = self.key.clone();
                    let observer = self.observer.clone();
                    let mut connected = || {
                        was_connected = true;
                        connected_at = Some(Instant::now());
                        *state.lock().unwrap_or_else(|e| e.into_inner()) = LinkState::Connected;
                        info!(instance = key.as_str(), "connected");
                        if let Some(observer) = &observer {
                            observer(&key, LinkEvent::Connected);
                        }
                    };
                    catch_unwind(AssertUnwindSafe(|| {
                        link.run(&target, &stop, &mut connected)
                    }))
                    .unwrap_or(Err(LinkError::Panicked))
                }
                Err(e) => Err(e),
            };
            if let Some(gate) = &self.gate {
                gate.leave(&self.key);
            }
            if self.stop.is_set() {
                break;
            }
            let error = result
                .err()
                .unwrap_or_else(|| LinkError::Transport("the connection ended".into()));
            let message = error.to_string();
            let holds = was_connected && error.holds();
            if holds && self.look.is_some() {
                self.set(LinkState::Retrying {
                    attempt: attempt.saturating_add(1),
                    error: message.clone(),
                });
            }
            if holds && !self.still_free() {
                if self.stop.is_set() {
                    break;
                }
                warn!(
                    instance = self.key.as_str(),
                    "connection ended and is not taken back: {message}"
                );
                self.notify(LinkEvent::Held { error: &message });
                self.set(LinkState::Held { reason: message });
                // The thread ends; starting the instance again makes a new one.
                return;
            }
            // Only a connection that stayed up starts the backoff over.
            if connected_at.is_some_and(|at| at.elapsed() >= self.stable_after) {
                attempt = 0;
            }
            attempt = attempt.saturating_add(1);
            if was_connected {
                self.notify(LinkEvent::Lost { error: &message });
            } else {
                self.notify(LinkEvent::Failed {
                    attempt,
                    error: &message,
                });
            }
            let delay = self.delay(attempt);
            warn!(
                instance = self.key.as_str(),
                attempt,
                ?delay,
                "connection lost: {message}"
            );
            self.set(LinkState::Retrying {
                attempt,
                error: message,
            });
            if self.stop.wait_timeout(delay) {
                break;
            }
        }
        info!(instance = self.key.as_str(), "disconnected");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Ended;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Instant;

    fn target() -> TargetSource {
        Box::new(|| {
            Ok(Target {
                host: "127.0.0.2".into(),
                port: 3389,
                username: "nim-test".into(),
                domain: None,
                password: zeroize::Zeroizing::new("secret".into()),
                width: 1920,
                height: 1080,
                frames: None,
                input: None,
                clipboard: None,
                graphics: crate::Graphics::default(),
                output: None,
                meter: None,
                tap: None,
            })
        })
    }

    fn wait_for(supervisor: &Supervisor, key: &str, check: impl Fn(&LinkState) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if supervisor.state(key).as_ref().is_some_and(&check) {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("state never matched: {:?}", supervisor.state(key));
    }

    struct Holds;
    impl Link for Holds {
        fn run(
            &self,
            _: &Target,
            stop: &StopFlag,
            connected: &mut dyn FnMut(),
        ) -> Result<(), LinkError> {
            connected();
            stop.wait();
            Ok(())
        }
    }

    /// Holds until stopped, then takes a while to let go; counts its runs.
    struct SlowToStop(AtomicU32);
    impl Link for SlowToStop {
        fn run(
            &self,
            _: &Target,
            stop: &StopFlag,
            connected: &mut dyn FnMut(),
        ) -> Result<(), LinkError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            connected();
            stop.wait();
            thread::sleep(Duration::from_millis(300));
            Ok(())
        }
    }

    #[test]
    fn a_start_while_stopping_makes_no_second_connection() {
        let link = Arc::new(SlowToStop(AtomicU32::new(0)));
        let supervisor = Arc::new(Supervisor::new(link.clone()));
        supervisor.start("a", target());
        wait_for(&supervisor, "a", |s| *s == LinkState::Connected);
        let stopping = {
            let supervisor = supervisor.clone();
            thread::spawn(move || supervisor.stop("a"))
        };
        thread::sleep(Duration::from_millis(100));
        // While the first is still letting go.
        supervisor.start("a", target());
        assert!(supervisor.state("a").is_none(), "stopping shows as stopped");
        assert!(stopping.join().unwrap());
        assert_eq!(link.0.load(Ordering::SeqCst), 1, "one connection only");
        assert!(supervisor.state("a").is_none());
        // Once stopped, it starts again.
        supervisor.start("a", target());
        wait_for(&supervisor, "a", |s| *s == LinkState::Connected);
        assert_eq!(link.0.load(Ordering::SeqCst), 2);
        supervisor.stop_all();
        assert!(supervisor.state("a").is_none());
    }

    struct Fails(AtomicU32);
    impl Link for Fails {
        fn run(&self, _: &Target, _: &StopFlag, _: &mut dyn FnMut()) -> Result<(), LinkError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(LinkError::Setup("refused".into()))
        }
    }

    struct Panics;
    impl Link for Panics {
        fn run(&self, _: &Target, _: &StopFlag, _: &mut dyn FnMut()) -> Result<(), LinkError> {
            panic!("boom");
        }
    }

    fn fast(link: Arc<dyn Link>) -> Supervisor {
        Supervisor::with_backoff(link, Duration::from_millis(1), Duration::from_millis(4))
    }

    #[test]
    fn connects_and_stops() {
        let supervisor = fast(Arc::new(Holds));
        supervisor.start("a", target());
        wait_for(&supervisor, "a", |s| *s == LinkState::Connected);
        assert!(supervisor.stop("a"));
        assert_eq!(supervisor.state("a"), None);
        assert!(!supervisor.stop("a"));
    }

    #[test]
    fn retries_with_growing_attempts() {
        let link = Arc::new(Fails(AtomicU32::new(0)));
        let supervisor = fast(link.clone());
        supervisor.start("a", target());
        wait_for(
            &supervisor,
            "a",
            |s| matches!(s, LinkState::Retrying { attempt, error } if *attempt >= 3 && error == "refused"),
        );
        supervisor.stop_all();
        assert!(link.0.load(Ordering::SeqCst) >= 3);
    }

    #[test]
    fn survives_panics() {
        let supervisor = fast(Arc::new(Panics));
        supervisor.start("a", target());
        wait_for(
            &supervisor,
            "a",
            |s| matches!(s, LinkState::Retrying { error, .. } if error.contains("panicked")),
        );
        supervisor.stop("a");
    }

    #[test]
    fn reports_target_errors() {
        let supervisor = fast(Arc::new(Holds));
        supervisor.start(
            "a",
            Box::new(|| Err(LinkError::Setup("no password stored".into()))),
        );
        wait_for(
            &supervisor,
            "a",
            |s| matches!(s, LinkState::Retrying { error, .. } if error == "no password stored"),
        );
        supervisor.stop("a");
    }

    #[test]
    fn waits_for_its_turn_and_can_be_stopped_meanwhile() {
        use crate::gate::{Limits, SignInQueue};
        let limits = Limits {
            poll: Duration::from_millis(2),
            ..Limits::default()
        };
        let queue = SignInQueue::new(Box::new(Vec::new), limits);
        let supervisor = fast(Arc::new(Holds)).with_gate(Arc::new(queue));
        for key in ["a", "b"] {
            supervisor.start(key, target());
            wait_for(&supervisor, key, |s| *s == LinkState::Connected);
        }
        for key in ["c", "d"] {
            supervisor.start(key, target());
            wait_for(&supervisor, key, |s| *s == LinkState::Queued);
        }
        assert!(supervisor.stop("c"));
        assert!(supervisor.stop("a"));
        wait_for(&supervisor, "d", |s| *s == LinkState::Connected);
        supervisor.stop_all();
    }

    #[test]
    fn start_is_idempotent() {
        let supervisor = fast(Arc::new(Holds));
        supervisor.start("a", target());
        supervisor.start("a", target());
        wait_for(&supervisor, "a", |s| *s == LinkState::Connected);
        supervisor.stop_all();
    }

    #[test]
    fn backoff_doubles_from_one_second_up_to_a_minute() {
        let delays: Vec<u64> = (1..=9)
            .map(|a| backoff(BASE_DELAY, MAX_DELAY, a).as_secs())
            .collect();
        assert_eq!(delays, [1, 2, 4, 8, 16, 32, 60, 60, 60]);
    }

    #[test]
    fn backoff_survives_huge_attempts() {
        let d = backoff(Duration::from_secs(2), Duration::from_secs(60), u32::MAX);
        assert_eq!(d, Duration::from_secs(60));
        assert_eq!(
            backoff(Duration::from_secs(2), Duration::from_secs(60), 0).as_secs(),
            2
        );
    }

    /// Connects, then ends straight away with `error`, every time; counts runs.
    struct DropsAtOnce(AtomicU32, LinkError);
    impl Link for DropsAtOnce {
        fn run(
            &self,
            _: &Target,
            _: &StopFlag,
            connected: &mut dyn FnMut(),
        ) -> Result<(), LinkError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            connected();
            Err(self.1.clone())
        }
    }

    fn dwm_crash() -> LinkError {
        LinkError::Ended {
            why: Ended::DwmCrash,
            detail: "the DWM process terminated".into(),
        }
    }

    #[test]
    fn short_lived_connections_keep_backing_off() {
        // Any error, not only a DWM crash: a connection that drops before it was
        // stable does not start the backoff over.
        for error in [dwm_crash(), LinkError::Transport("reset".into())] {
            let link = Arc::new(DropsAtOnce(AtomicU32::new(0), error));
            let supervisor = fast(link.clone());
            supervisor.start("a", target());
            wait_for(
                &supervisor,
                "a",
                |s| matches!(s, LinkState::Retrying { attempt, .. } if *attempt >= 4),
            );
            supervisor.stop("a");
            assert!(link.0.load(Ordering::SeqCst) >= 4);
        }
    }

    #[test]
    fn stable_connections_start_the_backoff_over() {
        let link = Arc::new(DropsAtOnce(
            AtomicU32::new(0),
            LinkError::Transport("reset".into()),
        ));
        let supervisor = fast(link.clone()).with_stable_after(Duration::ZERO);
        supervisor.start("a", target());
        while link.0.load(Ordering::SeqCst) < 5 {
            thread::sleep(Duration::from_millis(1));
        }
        // Every drop came after a "stable" connection: always the first attempt.
        wait_for(&supervisor, "a", |s| {
            matches!(s, LinkState::Retrying { .. })
        });
        assert!(matches!(
            supervisor.state("a"),
            Some(
                LinkState::Retrying { attempt: 1, .. }
                    | LinkState::Connecting
                    | LinkState::Connected
            )
        ));
        supervisor.stop("a");
    }

    #[test]
    fn a_taken_or_signed_out_session_is_held_not_reconnected() {
        for why in [Ended::OtherConnection, Ended::LoggedOff] {
            let seen = Arc::new(Mutex::new(Vec::<String>::new()));
            let observer: Observer = {
                let seen = seen.clone();
                Arc::new(move |_, event| {
                    if let LinkEvent::Held { error } = event {
                        seen.lock().unwrap().push(error.to_owned());
                    }
                })
            };
            let error = LinkError::Ended {
                why,
                detail: "taken".into(),
            };
            let link = Arc::new(DropsAtOnce(AtomicU32::new(0), error));
            let supervisor = fast(link.clone()).with_observer(observer);
            supervisor.start("a", target());
            wait_for(&supervisor, "a", |s| matches!(s, LinkState::Held { .. }));
            thread::sleep(Duration::from_millis(50));
            assert_eq!(link.0.load(Ordering::SeqCst), 1, "{why:?} reconnected");
            assert_eq!(
                *seen.lock().unwrap(),
                ["the server ended the connection: taken"]
            );
            // Starting it again connects it again.
            supervisor.start("a", target());
            wait_for(&supervisor, "a", |s| matches!(s, LinkState::Held { .. }));
            while link.0.load(Ordering::SeqCst) < 2 {
                thread::sleep(Duration::from_millis(1));
            }
            supervisor.stop("a");
        }
    }

    fn signed_out() -> LinkError {
        LinkError::Ended {
            why: Ended::LoggedOff,
            detail: "logged off".into(),
        }
    }

    #[test]
    fn a_session_nobody_took_or_signed_out_is_reconnected() {
        for why in [Ended::OtherConnection, Ended::LoggedOff] {
            let error = LinkError::Ended {
                why,
                detail: "said so".into(),
            };
            let link = Arc::new(DropsAtOnce(AtomicU32::new(0), error));
            // Windows cannot say at first, as while Remote Desktop Services starts.
            let looks = AtomicU32::new(0);
            let supervisor = fast(link.clone())
                .with_look_after(Duration::from_millis(10))
                .with_session_look(Arc::new(move |_| {
                    (looks.fetch_add(1, Ordering::SeqCst) >= 2).then_some(SessionUse::Free)
                }));
            supervisor.start("a", target());
            // Still backing off: no reason reconnects it for ever at full speed.
            wait_for(
                &supervisor,
                "a",
                |s| matches!(s, LinkState::Retrying { attempt, .. } if *attempt >= 3),
            );
            supervisor.stop("a");
            assert!(link.0.load(Ordering::SeqCst) >= 2, "{why:?} left alone");
        }
    }

    #[test]
    fn a_session_in_use_signed_out_or_unknown_is_left_alone() {
        for session in [Some(SessionUse::InUse), Some(SessionUse::Gone), None] {
            let link = Arc::new(DropsAtOnce(AtomicU32::new(0), signed_out()));
            let supervisor = fast(link.clone())
                .with_look_after(Duration::from_millis(10))
                .with_session_look(Arc::new(move |_| session));
            supervisor.start("a", target());
            wait_for(&supervisor, "a", |s| matches!(s, LinkState::Held { .. }));
            thread::sleep(Duration::from_millis(50));
            assert_eq!(link.0.load(Ordering::SeqCst), 1, "{session:?} reconnected");
        }
    }

    #[test]
    fn stopping_does_not_wait_for_the_look() {
        let link = Arc::new(DropsAtOnce(AtomicU32::new(0), signed_out()));
        let supervisor = fast(link.clone())
            .with_look_after(Duration::from_secs(60))
            .with_session_look(Arc::new(|_| Some(SessionUse::Free)));
        supervisor.start("a", target());
        wait_for(&supervisor, "a", |s| {
            matches!(s, LinkState::Retrying { .. })
        });
        let started = Instant::now();
        assert!(supervisor.stop("a"));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(link.0.load(Ordering::SeqCst), 1);
    }

    /// Connects, then drops after the first connection; later attempts fail.
    struct DropsOnce(AtomicU32);
    impl Link for DropsOnce {
        fn run(
            &self,
            _: &Target,
            _: &StopFlag,
            connected: &mut dyn FnMut(),
        ) -> Result<(), LinkError> {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                connected();
                Err(LinkError::Transport("reset".into()))
            } else {
                Err(LinkError::Setup("refused".into()))
            }
        }
    }

    #[test]
    fn observer_sees_connect_drop_and_failures() {
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let observer: Observer = {
            let seen = seen.clone();
            Arc::new(move |key, event| {
                let text = match event {
                    LinkEvent::Connected => format!("{key} connected"),
                    LinkEvent::Lost { error } => format!("{key} lost {error}"),
                    LinkEvent::Failed { attempt, error } => {
                        format!("{key} failed {attempt} {error}")
                    }
                    LinkEvent::Held { error } => format!("{key} held {error}"),
                };
                seen.lock().unwrap().push(text);
            })
        };
        let supervisor = fast(Arc::new(DropsOnce(AtomicU32::new(0)))).with_observer(observer);
        supervisor.start("a", target());
        wait_for(
            &supervisor,
            "a",
            |s| matches!(s, LinkState::Retrying { attempt, .. } if *attempt >= 3),
        );
        supervisor.stop("a");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], "a connected");
        assert_eq!(seen[1], "a lost reset");
        assert_eq!(seen[2], "a failed 2 refused");
    }
}
