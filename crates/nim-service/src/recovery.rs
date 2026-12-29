//! Clears stuck sign-ins by restarting Remote Desktop Services. See
//! `nim_core::recovery` for when; this module does it and records it.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use nim_core::history::{Event, EventKind};
use nim_core::instance::instance_from_account;
use nim_core::recovery::{Decision, SignInGuard};
use nim_rdp::supervisor::LinkEvent;
use nim_win::{scm, sessions};
use tracing::{info, warn};

use crate::history::{Recorder, now_ms};

const REMOTE_DESKTOP_SERVICES: &str = "TermService";
const STEP_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Recovery {
    guard: Mutex<SignInGuard>,
    recorder: Arc<Recorder>,
    restarting: AtomicBool,
}

/// Instances with a signed-in session right now.
pub fn signed_in_instances() -> Vec<String> {
    sessions::list()
        .unwrap_or_default()
        .iter()
        .filter_map(|s| instance_from_account(&s.user))
        .collect()
}

/// Sessions of `instance`'s account left behind by earlier connections: down or
/// disconnected while the account also has an active session. Never returns a
/// session of another account, and nothing when there is no active session,
/// because then the disconnected one is the instance's own desktop.
fn stale_sessions(instance: &str, sessions: &[(u32, &str, Option<String>)]) -> Vec<u32> {
    let mine = || {
        sessions
            .iter()
            .filter(|(_, _, owner)| owner.as_deref() == Some(instance))
    };
    if !mine().any(|(_, state, _)| *state == "Active") {
        return Vec::new();
    }
    mine()
        .filter(|(_, state, _)| matches!(*state, "Down" | "Disconnected"))
        .map(|(id, _, _)| *id)
        .collect()
}

/// Signs out `instance`'s leftover sessions, off the connection's thread
/// because signing out waits for the session to end.
fn clear_stale_sessions(instance: &str) {
    let instance = instance.to_owned();
    let _ = thread::Builder::new()
        .name("stale-sessions".into())
        .spawn(move || {
            let listed: Vec<(u32, &str, Option<String>)> = sessions::list()
                .unwrap_or_default()
                .into_iter()
                .map(|s| (s.id, s.state, instance_from_account(&s.user)))
                .collect();
            let stale = stale_sessions(&instance, &listed);
            if stale.is_empty() {
                return;
            }
            let cleared = stale
                .iter()
                .filter(|id| match sessions::log_off(**id) {
                    Ok(()) => true,
                    Err(e) => {
                        warn!(
                            instance = instance.as_str(),
                            session = **id,
                            "cannot sign out a leftover session: {e}"
                        );
                        false
                    }
                })
                .count();
            info!(
                instance = instance.as_str(),
                cleared,
                found = stale.len(),
                "signed out leftover sessions"
            );
        });
}

impl Recovery {
    pub fn new(recorder: Arc<Recorder>) -> Arc<Self> {
        Arc::new(Self {
            guard: Mutex::new(SignInGuard::default()),
            recorder,
            restarting: AtomicBool::new(false),
        })
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, SignInGuard> {
        self.guard.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Called from each connection's thread.
    pub fn link(self: &Arc<Self>, name: &str, event: LinkEvent<'_>) {
        match event {
            LinkEvent::Connected => {
                self.guard().connected(name, now_ms());
                clear_stale_sessions(name);
            }
            LinkEvent::Lost { .. } => {
                let signed_in = signed_in_instances();
                let me = signed_in.iter().any(|n| n == name);
                let others = signed_in.iter().filter(|n| *n != name).count();
                let decision = self.guard().ended(name, now_ms(), me, others);
                self.act(decision);
            }
            // Left alone on purpose: nothing to recover.
            LinkEvent::Failed { .. } | LinkEvent::Held { .. } => {}
        }
    }

    /// Called by the session watcher with the instances that are signed in.
    pub fn sessions(&self, signed_in: &[String]) {
        self.guard().sessions(signed_in);
    }

    fn act(self: &Arc<Self>, decision: Decision) {
        match decision {
            Decision::Nothing => {}
            Decision::Hold { instance, reason } => {
                warn!(instance = instance.as_str(), "{reason}");
                self.recorder
                    .instance(&instance, EventKind::SignInStuck, Some(&reason));
            }
            Decision::Restart { instance } => {
                if self.restarting.swap(true, Ordering::SeqCst) {
                    return;
                }
                warn!(
                    instance = instance.as_str(),
                    "sign-in is stuck; restarting Remote Desktop Services"
                );
                self.recorder.instance(
                    &instance,
                    EventKind::SignInStuck,
                    Some("Windows keeps ending the connection before signing the session in; restarting Remote Desktop Services"),
                );
                let this = self.clone();
                // Off the connection's thread: the restart ends every connection.
                let _ = thread::Builder::new()
                    .name("rds-restart".into())
                    .spawn(move || {
                        let detail = match scm::restart_with_dependents(
                            REMOTE_DESKTOP_SERVICES,
                            STEP_TIMEOUT,
                        ) {
                            Ok(()) => {
                                info!("restarted Remote Desktop Services");
                                "done".to_owned()
                            }
                            Err(e) => {
                                warn!("cannot restart Remote Desktop Services: {e}");
                                format!("failed: {e}")
                            }
                        };
                        this.recorder
                            .record(Event::new(now_ms(), EventKind::RdsRestarted).detail(detail));
                        this.restarting.store(false, Ordering::SeqCst);
                    });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::stale_sessions;

    fn s(id: u32, state: &'static str, owner: Option<&str>) -> (u32, &'static str, Option<String>) {
        (id, state, owner.map(str::to_owned))
    }

    #[test]
    fn clears_down_and_disconnected_sessions_beside_an_active_one() {
        let list = [
            s(5, "Active", Some("demo-3")),
            s(3, "Disconnected", Some("demo-3")),
            s(200, "Down", Some("demo-3")),
            s(4, "Disconnected", Some("demo-5")),
            s(1, "Active", None),
            s(2, "Disconnected", None),
        ];
        assert_eq!(stale_sessions("demo-3", &list), [3, 200]);
    }

    #[test]
    fn keeps_the_only_session_when_none_is_active() {
        let list = [s(3, "Disconnected", Some("demo-3")), s(1, "Active", None)];
        assert!(stale_sessions("demo-3", &list).is_empty());
    }

    #[test]
    fn never_touches_other_accounts() {
        let list = [
            s(5, "Active", Some("demo-3")),
            s(4, "Disconnected", Some("demo-5")),
            s(2, "Down", None),
        ];
        assert!(stale_sessions("demo-3", &list).is_empty());
    }
}
