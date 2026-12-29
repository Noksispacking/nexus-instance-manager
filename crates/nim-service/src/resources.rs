//! `Request::Resources`: what NIM, Remote Desktop and each instance's session use.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nim_core::resources::ResourceSnapshot;
use nim_win::resources::Sampler;

use crate::instances::InstanceManager;

/// One sampler for every connection: CPU and GPU use are averages since the last
/// reading, whoever asked for it. Opened on the first request, so the service
/// keeps no GPU counters open until the Resources window is first shown.
static SAMPLER: Mutex<Option<Sampler>> = Mutex::new(None);

/// When it was last read. Locked apart from `SAMPLER`, never both at once.
static LAST_READ: Mutex<Option<Instant>> = Mutex::new(None);
/// A thread is waiting for the readings to stop.
static WATCHED: AtomicBool = AtomicBool::new(false);
/// Without a reading for this long, the sampler rests: Windows no longer reports
/// each packet to it.
const REST_AFTER: Duration = Duration::from_secs(30);

/// Notes a reading, and has the sampler rest once they stop.
fn keep_awake() {
    *LAST_READ.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    if WATCHED.swap(true, Ordering::SeqCst) {
        return;
    }
    let watch = || {
        loop {
            std::thread::sleep(REST_AFTER / 6);
            let last = *LAST_READ.lock().unwrap_or_else(|e| e.into_inner());
            if last.is_none_or(|at| at.elapsed() >= REST_AFTER) {
                break;
            }
        }
        // Before resting: a reading from here on starts another watch.
        WATCHED.store(false, Ordering::SeqCst);
        if let Some(sampler) = &mut *SAMPLER.lock().unwrap_or_else(|e| e.into_inner()) {
            sampler.rest();
        }
    };
    let spawned = std::thread::Builder::new()
        .name("resources-rest".into())
        .spawn(watch);
    if spawned.is_err() {
        WATCHED.store(false, Ordering::SeqCst);
    }
}

/// The service stops: ends the network trace, which Windows would otherwise keep
/// running without it.
pub fn close() {
    *SAMPLER.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn read(instances: &InstanceManager) -> ResourceSnapshot {
    keep_awake();
    let mut problems = Vec::new();
    let sessions: HashMap<u32, String> = match instances.list() {
        Ok(list) => list
            .into_iter()
            .filter_map(|i| i.session.map(|s| (s.id, i.name)))
            .collect(),
        Err(e) => {
            problems.push(format!("cannot list instance sessions: {e}"));
            HashMap::new()
        }
    };
    let mut sampler = SAMPLER
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut snapshot = sampler
        .get_or_insert_with(Sampler::new)
        .sample(&sessions, crate::history::now_ms());
    snapshot.problems.extend(problems);
    snapshot
}
