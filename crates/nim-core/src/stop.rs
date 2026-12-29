use std::sync::{Condvar, Mutex};
use std::time::Duration;

/// A one-way stop signal shared between the service control handler and workers.
#[derive(Debug, Default)]
pub struct StopFlag {
    stopped: Mutex<bool>,
    changed: Condvar,
}

impl StopFlag {
    pub fn signal(&self) {
        *self.stopped.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.changed.notify_all();
    }

    pub fn is_set(&self) -> bool {
        *self.stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits up to `timeout`. Returns true if the flag is set.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        let (stopped, _) = self
            .changed
            .wait_timeout_while(stopped, timeout, |stopped| !*stopped)
            .unwrap_or_else(|e| e.into_inner());
        *stopped
    }

    pub fn wait(&self) {
        let mut stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped {
            stopped = self
                .changed
                .wait(stopped)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// A wake-up for a worker that otherwise polls: `notify` cuts the current wait short.
/// Notifications made while nobody waits are kept until the next wait.
#[derive(Debug, Default)]
pub struct Wake {
    pending: Mutex<bool>,
    changed: Condvar,
}

impl Wake {
    pub fn notify(&self) {
        *self.pending.lock().unwrap_or_else(|e| e.into_inner()) = true;
        self.changed.notify_all();
    }

    /// Waits up to `timeout`. Returns true if woken by `notify`.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        let (mut pending, _) = self
            .changed
            .wait_timeout_while(pending, timeout, |pending| !*pending)
            .unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn wakes_waiters() {
        let flag = Arc::new(StopFlag::default());
        let waiter = {
            let flag = flag.clone();
            std::thread::spawn(move || flag.wait())
        };
        assert!(!flag.is_set());
        flag.signal();
        waiter.join().unwrap();
        assert!(flag.is_set());
    }

    #[test]
    fn wait_timeout_reports_state() {
        let flag = StopFlag::default();
        assert!(!flag.wait_timeout(Duration::from_millis(10)));
        flag.signal();
        assert!(flag.wait_timeout(Duration::from_secs(5)));
    }

    #[test]
    fn wake_keeps_one_pending_notification() {
        let wake = Wake::default();
        assert!(!wake.wait_timeout(Duration::from_millis(5)));
        wake.notify();
        wake.notify();
        assert!(wake.wait_timeout(Duration::from_secs(5)));
        assert!(!wake.wait_timeout(Duration::from_millis(5)));
    }
}
