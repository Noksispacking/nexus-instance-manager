//! Background recording: instance sessions as Windows sees them, and the
//! service's own resource use.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use nim_core::history::{SeenSession, session_events};
use nim_core::instance::instance_from_account;
use nim_core::stop::StopFlag;
use nim_win::{scm, sessions};
use tracing::warn;

use crate::history::{Recorder, now_ms};
use crate::recovery::Recovery;

/// Sessions are re-read on every change Windows reports, and at least this often.
const SESSION_POLL: Duration = Duration::from_secs(30);
const USAGE_EVERY: Duration = Duration::from_secs(5 * 60);
const PRUNE_EVERY: u32 = 24 * 12;

pub fn spawn(stop: &Arc<StopFlag>, recorder: &Arc<Recorder>, recovery: &Arc<Recovery>) {
    {
        let (stop, recorder, recovery) = (stop.clone(), recorder.clone(), recovery.clone());
        let _ = thread::Builder::new()
            .name("session-watch".into())
            .spawn(move || watch_sessions(&stop, &recorder, &recovery));
    }
    let (stop, recorder) = (stop.clone(), recorder.clone());
    let _ = thread::Builder::new().name("usage".into()).spawn(move || {
        let mut samples = 0u32;
        loop {
            recorder.usage();
            samples += 1;
            if samples.is_multiple_of(PRUNE_EVERY) {
                recorder.prune();
            }
            if stop.wait_timeout(USAGE_EVERY) {
                break;
            }
        }
    });
}

fn watch_sessions(stop: &StopFlag, recorder: &Recorder, recovery: &Recovery) {
    let changes = scm::session_changes();
    // Start from what the last run saw, so sessions that ended while the service
    // was not running (a restart of Windows, say) are recorded as ended.
    let mut known = recorder.known_sessions();
    while !stop.is_set() {
        let span = tracing::trace_span!("session poll");
        let guard = span.enter();
        match sessions::list() {
            Ok(list) => {
                let seen: Vec<SeenSession> = list
                    .iter()
                    .filter_map(|s| {
                        Some(SeenSession {
                            instance: instance_from_account(&s.user)?,
                            id: s.id,
                            logon_ms: s.logon_ms,
                            state: s.state.to_owned(),
                        })
                    })
                    .collect();
                let signed_in: Vec<String> = seen.iter().map(|s| s.instance.clone()).collect();
                recovery.sessions(&signed_in);
                for event in session_events(&mut known, &seen, now_ms()) {
                    recorder.record(event);
                }
            }
            Err(e) => warn!("cannot list sessions: {e}"),
        }
        drop(guard);
        changes.wait_timeout(SESSION_POLL);
    }
}
