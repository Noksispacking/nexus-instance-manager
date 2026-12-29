//! Lets only a few instances sign in at the same time.
//!
//! Signing in is the expensive part of a start: Windows starts the session's
//! desktop and its packaged programs, which keeps `StateRepository` and other
//! services busy for a few seconds. Many at once add up to a long peak.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nim_core::stop::StopFlag;

/// Decides when a connection may be made.
pub trait Gate: Send + Sync {
    /// Waits until `key` may connect; calls `queued` once if it has to wait.
    /// Returns false if `stop` was set first.
    fn enter(&self, key: &str, stop: &StopFlag, queued: &mut dyn FnMut()) -> bool;
    /// `key`'s connection ended.
    fn leave(&self, key: &str);
}

/// The keys (instances) signed in to Windows now.
pub type SignedIn = Box<dyn Fn() -> Vec<String> + Send + Sync>;

/// How many sign in together, and how long each counts as signing in.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub at_once: usize,
    /// How long after signing in the session is still starting its programs.
    pub settle: Duration,
    /// The longest one sign-in holds up the others.
    pub at_most: Duration,
    /// How often a waiting one looks again.
    pub poll: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            at_once: 2,
            settle: Duration::from_secs(5),
            at_most: Duration::from_secs(30),
            poll: Duration::from_millis(500),
        }
    }
}

struct SigningIn {
    key: String,
    since: Instant,
    signed_in: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// In the order they came.
    waiting: VecDeque<String>,
    signing_in: Vec<SigningIn>,
}

/// First come, first served. One whose session is still there from before is
/// let straight through: connecting to it signs nothing in.
pub struct SignInQueue {
    signed_in: SignedIn,
    limits: Limits,
    state: Mutex<State>,
}

impl SignInQueue {
    pub fn new(signed_in: SignedIn, limits: Limits) -> Self {
        Self {
            signed_in,
            limits,
            state: Mutex::default(),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Lets `key` in if it is first in line and there is room.
    fn admit(&self, key: &str) -> bool {
        // Only the first in line asks Windows for its sessions.
        if self.state().waiting.front().is_none_or(|k| k != key) {
            return false;
        }
        let signed_in = (self.signed_in)();
        let now = Instant::now();
        let mut state = self.state();
        state.signing_in.retain_mut(|s| {
            if s.signed_in.is_none() && signed_in.contains(&s.key) {
                s.signed_in = Some(now);
            }
            let settled = s
                .signed_in
                .is_some_and(|at| now.duration_since(at) >= self.limits.settle);
            !settled && now.duration_since(s.since) < self.limits.at_most
        });
        if state.signing_in.len() >= self.limits.at_once {
            return false;
        }
        state.waiting.pop_front();
        state.signing_in.push(SigningIn {
            key: key.to_owned(),
            since: now,
            signed_in: None,
        });
        true
    }
}

impl Gate for SignInQueue {
    fn enter(&self, key: &str, stop: &StopFlag, queued: &mut dyn FnMut()) -> bool {
        if (self.signed_in)().iter().any(|k| k == key) {
            return !stop.is_set();
        }
        self.state().waiting.push_back(key.to_owned());
        let mut told = false;
        loop {
            if stop.is_set() {
                self.state().waiting.retain(|k| k != key);
                return false;
            }
            if self.admit(key) {
                return true;
            }
            if !told {
                told = true;
                queued();
            }
            stop.wait_timeout(self.limits.poll);
        }
    }

    fn leave(&self, key: &str) {
        self.state().signing_in.retain(|s| s.key != key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, mpsc};
    use std::thread;

    struct Bench {
        queue: Arc<SignInQueue>,
        sessions: Arc<Mutex<Vec<String>>>,
        entered: mpsc::Receiver<String>,
        tell: mpsc::Sender<String>,
    }

    const SOON: Duration = Duration::from_secs(5);
    const NOT_YET: Duration = Duration::from_millis(80);

    impl Bench {
        fn new(settle: Duration, at_most: Duration) -> Self {
            let sessions = Arc::new(Mutex::new(Vec::new()));
            let seen = sessions.clone();
            let (tell, entered) = mpsc::channel();
            let limits = Limits {
                at_once: 2,
                settle,
                at_most,
                poll: Duration::from_millis(2),
            };
            Self {
                queue: Arc::new(SignInQueue::new(
                    Box::new(move || seen.lock().unwrap().clone()),
                    limits,
                )),
                sessions,
                entered,
                tell,
            }
        }

        /// `key` asks to connect, on its own thread, and is in line on return
        /// unless it was let in.
        fn ask(&self, key: &'static str) -> (Arc<StopFlag>, thread::JoinHandle<bool>) {
            let stop = Arc::new(StopFlag::default());
            let (queue, tell, flag) = (self.queue.clone(), self.tell.clone(), stop.clone());
            let (placed, in_line) = mpsc::channel();
            let thread = thread::spawn(move || {
                let entered = queue.enter(key, &flag, &mut || placed.send(()).unwrap());
                if entered {
                    tell.send(key.to_owned()).unwrap();
                }
                entered
            });
            // Told it waits, or let in (the sender drops).
            let _ = in_line.recv_timeout(SOON);
            (stop, thread)
        }

        fn next(&self) -> String {
            self.entered.recv_timeout(SOON).unwrap()
        }

        fn nobody(&self) {
            assert!(self.entered.recv_timeout(NOT_YET).is_err());
        }

        fn sign_in(&self, key: &str) {
            self.sessions.lock().unwrap().push(key.into());
        }
    }

    #[test]
    fn two_at_a_time_in_order() {
        let bench = Bench::new(Duration::ZERO, SOON * 10);
        for key in ["a", "b", "c", "d"] {
            bench.ask(key);
        }
        assert_eq!([bench.next(), bench.next()], ["a", "b"]);
        bench.nobody();
        bench.sign_in("b");
        assert_eq!(bench.next(), "c");
        bench.nobody();
        bench.sign_in("a");
        assert_eq!(bench.next(), "d");
    }

    #[test]
    fn a_new_session_settles_first() {
        let settle = Duration::from_millis(200);
        let bench = Bench::new(settle, SOON * 10);
        for key in ["a", "b", "c"] {
            bench.ask(key);
        }
        assert_eq!([bench.next(), bench.next()], ["a", "b"]);
        let at = Instant::now();
        bench.sign_in("a");
        assert_eq!(bench.next(), "c");
        assert!(at.elapsed() >= settle);
    }

    #[test]
    fn an_existing_session_does_not_wait() {
        let bench = Bench::new(SOON, SOON * 10);
        bench.ask("a");
        bench.ask("b");
        assert_eq!([bench.next(), bench.next()], ["a", "b"]);
        bench.sign_in("c");
        bench.ask("c");
        assert_eq!(bench.next(), "c");
    }

    #[test]
    fn a_failed_connection_makes_room() {
        let bench = Bench::new(SOON, SOON * 10);
        for key in ["a", "b", "c"] {
            bench.ask(key);
        }
        assert_eq!([bench.next(), bench.next()], ["a", "b"]);
        bench.queue.leave("a");
        assert_eq!(bench.next(), "c");
    }

    #[test]
    fn a_sign_in_that_never_comes_does_not_block_the_rest() {
        let bench = Bench::new(SOON, Duration::from_millis(150));
        for key in ["a", "b", "c"] {
            bench.ask(key);
        }
        for key in ["a", "b", "c"] {
            assert_eq!(bench.next(), key);
        }
    }

    #[test]
    fn stopping_leaves_the_line() {
        let bench = Bench::new(SOON, SOON * 10);
        bench.ask("a");
        bench.ask("b");
        assert_eq!([bench.next(), bench.next()], ["a", "b"]);
        let (stop, waiting) = bench.ask("c");
        bench.ask("d");
        stop.signal();
        assert!(!waiting.join().unwrap());
        bench.queue.leave("a");
        assert_eq!(bench.next(), "d");
    }
}
