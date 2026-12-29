//! Spotting instances that cannot sign in because Remote Desktop Services is
//! stuck, and deciding when the service should restart it.
//!
//! The symptom: Windows starts session arbitration for each new connection but
//! never finishes it, and about 30 seconds later ends the connection with
//! "logged off by user" before the session is signed in. Restarting Remote
//! Desktop Services clears it.

use std::collections::HashMap;

/// A connection that ends sooner than this without a signed-in session counts
/// towards a stuck sign-in.
pub const STUCK_CONNECTION_MS: i64 = 90_000;
/// Short connections in a row, without a sign-in, before acting.
pub const STUCK_STREAK: u32 = 3;
/// Minimum time between two restarts of Remote Desktop Services.
pub const RESTART_GAP_MS: i64 = 15 * 60_000;
/// Restarts without any instance signing in afterwards before giving up.
pub const MAX_FRUITLESS_RESTARTS: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Nothing,
    /// Restart Remote Desktop Services; `instance` is the one that tipped it.
    Restart {
        instance: String,
    },
    /// Stuck, but not restarting. Reported once per stuck spell.
    Hold {
        instance: String,
        reason: String,
    },
}

#[derive(Default)]
struct Track {
    connected_at: Option<i64>,
    signed_in: bool,
    streak: u32,
    reported: bool,
}

#[derive(Default)]
pub struct SignInGuard {
    tracks: HashMap<String, Track>,
    last_restart_ms: Option<i64>,
    fruitless_restarts: u32,
}

impl SignInGuard {
    fn track(&mut self, name: &str) -> &mut Track {
        self.tracks.entry(name.to_owned()).or_default()
    }

    /// A connection for `name` came up.
    pub fn connected(&mut self, name: &str, at_ms: i64) {
        let track = self.track(name);
        track.connected_at = Some(at_ms);
        track.signed_in = false;
    }

    /// The instances that have a signed-in session right now.
    pub fn sessions(&mut self, signed_in: &[String]) {
        if !signed_in.is_empty() {
            self.fruitless_restarts = 0;
        }
        for name in signed_in {
            let track = self.track(name);
            track.signed_in = true;
            track.streak = 0;
            track.reported = false;
        }
    }

    /// A connection for `name` ended. `signed_in_now`: the instance has a signed-in
    /// session at this moment. `others_signed_in`: how many other instances do.
    pub fn ended(
        &mut self,
        name: &str,
        at_ms: i64,
        signed_in_now: bool,
        others_signed_in: usize,
    ) -> Decision {
        let track = self.track(name);
        let short = track
            .connected_at
            .take()
            .is_some_and(|start| at_ms - start < STUCK_CONNECTION_MS);
        if signed_in_now || track.signed_in || !short {
            track.streak = 0;
            track.reported = false;
            return Decision::Nothing;
        }
        track.streak += 1;
        if track.streak < STUCK_STREAK {
            return Decision::Nothing;
        }
        let hold = if others_signed_in > 0 {
            Some(format!(
                "Windows is not signing this instance in, but {others_signed_in} other \
                 instance{} signed in, and restarting Remote Desktop Services would \
                 interrupt {}. Stop the signed-in instances, or restart Remote Desktop \
                 Services yourself.",
                if others_signed_in == 1 {
                    " is"
                } else {
                    "s are"
                },
                if others_signed_in == 1 { "it" } else { "them" },
            ))
        } else if self.fruitless_restarts >= MAX_FRUITLESS_RESTARTS {
            Some(format!(
                "Windows is not signing this instance in, and {MAX_FRUITLESS_RESTARTS} \
                 restarts of Remote Desktop Services did not help. NIM will not restart it \
                 again until an instance signs in."
            ))
        } else {
            None
        };
        if let Some(reason) = hold {
            let track = self.track(name);
            if track.reported {
                return Decision::Nothing;
            }
            track.reported = true;
            return Decision::Hold {
                instance: name.to_owned(),
                reason,
            };
        }
        if self
            .last_restart_ms
            .is_some_and(|last| at_ms - last < RESTART_GAP_MS)
        {
            return Decision::Nothing;
        }
        self.last_restart_ms = Some(at_ms);
        self.fruitless_restarts += 1;
        for track in self.tracks.values_mut() {
            track.streak = 0;
            track.reported = false;
        }
        Decision::Restart {
            instance: name.to_owned(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: i64 = 1_000;
    const MIN: i64 = 60 * S;

    /// One connection of `name` that lasts `length` and ends without a sign-in.
    fn cycle(guard: &mut SignInGuard, name: &str, at: i64, length: i64, others: usize) -> Decision {
        guard.connected(name, at);
        guard.ended(name, at + length, false, others)
    }

    #[test]
    fn restarts_after_three_short_connections_without_sign_in() {
        let mut guard = SignInGuard::default();
        assert_eq!(cycle(&mut guard, "a", 0, 32 * S, 0), Decision::Nothing);
        assert_eq!(cycle(&mut guard, "a", 33 * S, 32 * S, 0), Decision::Nothing);
        assert_eq!(
            cycle(&mut guard, "a", 66 * S, 32 * S, 0),
            Decision::Restart {
                instance: "a".into()
            }
        );
        // Still stuck: the next restart waits for the gap (from 98 s), then happens
        // at the first stuck connection after it.
        for minute in 2..=16 {
            assert_eq!(
                cycle(&mut guard, "a", minute * MIN, 32 * S, 0),
                Decision::Nothing
            );
        }
        assert!(matches!(
            cycle(&mut guard, "a", 17 * MIN, 32 * S, 0),
            Decision::Restart { .. }
        ));
    }

    #[test]
    fn a_sign_in_or_a_long_connection_resets_the_streak() {
        let mut guard = SignInGuard::default();
        cycle(&mut guard, "a", 0, 32 * S, 0);
        cycle(&mut guard, "a", MIN, 32 * S, 0);
        // A connection that lasted, then dropped: an ordinary drop.
        assert_eq!(
            cycle(&mut guard, "a", 2 * MIN, 10 * MIN, 0),
            Decision::Nothing
        );
        cycle(&mut guard, "a", 13 * MIN, 32 * S, 0);
        cycle(&mut guard, "a", 14 * MIN, 32 * S, 0);
        // Signed in during this connection.
        guard.connected("a", 15 * MIN);
        guard.sessions(&["a".into()]);
        assert_eq!(
            guard.ended("a", 15 * MIN + 32 * S, false, 0),
            Decision::Nothing
        );
        // Still signed in when the connection drops.
        cycle(&mut guard, "a", 16 * MIN, 32 * S, 0);
        cycle(&mut guard, "a", 17 * MIN, 32 * S, 0);
        guard.connected("a", 18 * MIN);
        assert_eq!(
            guard.ended("a", 18 * MIN + 32 * S, true, 0),
            Decision::Nothing
        );
    }

    #[test]
    fn never_interrupts_signed_in_instances() {
        let mut guard = SignInGuard::default();
        cycle(&mut guard, "a", 0, 32 * S, 1);
        cycle(&mut guard, "a", MIN, 32 * S, 1);
        let Decision::Hold { instance, reason } = cycle(&mut guard, "a", 2 * MIN, 32 * S, 1) else {
            panic!("expected a hold");
        };
        assert_eq!(instance, "a");
        assert!(reason.contains("1 other instance is signed in"));
        // Reported once per stuck spell.
        assert_eq!(
            cycle(&mut guard, "a", 3 * MIN, 32 * S, 1),
            Decision::Nothing
        );
        // Once the others are gone, it restarts.
        assert!(matches!(
            cycle(&mut guard, "a", 4 * MIN, 32 * S, 0),
            Decision::Restart { .. }
        ));
    }

    #[test]
    fn gives_up_after_fruitless_restarts_until_a_sign_in() {
        let mut guard = SignInGuard::default();
        let mut at = 0;
        let mut restarts = 0;
        let mut holds = 0;
        for _ in 0..200 {
            match cycle(&mut guard, "a", at, 32 * S, 0) {
                Decision::Restart { .. } => restarts += 1,
                Decision::Hold { reason, .. } => {
                    holds += 1;
                    assert!(reason.contains("did not help"));
                }
                Decision::Nothing => {}
            }
            at += MIN;
        }
        assert_eq!((restarts, holds), (MAX_FRUITLESS_RESTARTS, 1));
        // Another instance signing in shows restarts can help again; a is still
        // stuck, so the next short connection restarts straight away.
        guard.sessions(&["b".into()]);
        assert!(matches!(
            cycle(&mut guard, "a", at, 32 * S, 0),
            Decision::Restart { .. }
        ));
    }

    #[test]
    fn instances_are_counted_separately_and_one_restart_serves_all() {
        let mut guard = SignInGuard::default();
        for (i, name) in ["a", "b", "c"].iter().enumerate() {
            cycle(&mut guard, name, i as i64 * S, 32 * S, 0);
            cycle(&mut guard, name, MIN + i as i64 * S, 32 * S, 0);
        }
        assert!(matches!(
            cycle(&mut guard, "a", 2 * MIN, 32 * S, 0),
            Decision::Restart { .. }
        ));
        // b's streak was reset by the restart, so it does not trigger another.
        assert_eq!(
            cycle(&mut guard, "b", 2 * MIN + S, 32 * S, 0),
            Decision::Nothing
        );
    }
}
