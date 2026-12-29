//! Keyboard and mouse from the manager, queued per instance until its connection
//! sends them into the session; and the clipboard each session shares.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nim_core::input::InputEvent;
use nim_rdp::{InputSource, SharedClipboard};

/// More than this waiting means the connection is not draining; the oldest go.
const MAX_QUEUED: usize = 4096;

#[derive(Default)]
pub struct InputQueue {
    events: Mutex<Vec<InputEvent>>,
    /// Whether the session holds its pointer in place, as its connection says.
    pointer_held: AtomicBool,
}

impl InputQueue {
    pub fn pointer_held(&self) -> bool {
        self.pointer_held.load(Ordering::Relaxed)
    }

    fn push(&self, events: &[InputEvent]) {
        let mut queue = self.events.lock().unwrap_or_else(|e| e.into_inner());
        queue.extend_from_slice(events);
        if queue.len() > MAX_QUEUED {
            let excess = queue.len() - MAX_QUEUED;
            queue.drain(..excess);
        }
    }
}

impl InputSource for InputQueue {
    fn take(&self) -> Vec<InputEvent> {
        std::mem::take(&mut *self.events.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn set_pointer_held(&self, held: bool) {
        self.pointer_held.store(held, Ordering::Relaxed);
    }
}

#[derive(Default)]
pub struct Inputs {
    queues: Mutex<HashMap<String, Arc<InputQueue>>>,
    clipboards: Mutex<HashMap<String, Arc<SharedClipboard>>>,
}

impl Inputs {
    /// `instance`'s queue, created the first time.
    pub fn queue(&self, instance: &str) -> Arc<InputQueue> {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(instance.to_owned())
            .or_default()
            .clone()
    }

    /// `instance`'s shared clipboard, created the first time.
    pub fn clipboard(&self, instance: &str) -> Arc<SharedClipboard> {
        self.clipboards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(instance.to_owned())
            .or_default()
            .clone()
    }

    /// Queues `events`; returns whether the session holds its pointer in place.
    pub fn send(&self, instance: &str, events: &[InputEvent]) -> bool {
        let queue = self.queue(instance);
        queue.push(events);
        queue.pointer_held()
    }

    pub fn remove(&self, instance: &str) {
        self.queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance);
        self.clipboards
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance);
    }
}
