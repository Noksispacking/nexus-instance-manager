//! Development only: whether each instance's connection asks the server to stop
//! sending its screen (RDP Suppress Output), to test what the session does then.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use nim_rdp::OutputSwitch;

#[derive(Default)]
pub struct Switch(AtomicBool);

impl OutputSwitch for Switch {
    fn suppressed(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct Outputs {
    switches: Mutex<HashMap<String, Arc<Switch>>>,
}

impl Outputs {
    /// `instance`'s switch, created (off) the first time.
    pub fn switch(&self, instance: &str) -> Arc<Switch> {
        self.switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(instance.to_owned())
            .or_default()
            .clone()
    }

    pub fn set(&self, instance: &str, suppressed: bool) {
        self.switch(instance).0.store(suppressed, Ordering::Relaxed);
    }

    pub fn remove(&self, instance: &str) {
        self.switches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance);
    }
}
