//! Tells the service what the window shows (`Request::SetView`), on one thread
//! of its own: the latest view wins, and views are sent in the order they were
//! made, so an older view never lands after a newer one. The latest is sent
//! again now and then, so a service that restarted learns it too.

use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Duration;

use nim_core::protocol::Request;

/// How often the current view is sent again when it does not change.
const RESEND_EVERY: Duration = Duration::from_secs(10);
/// The wait after a view could not be sent.
const RETRY_AFTER: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Latest {
    view: Option<Request>,
    closed: bool,
}

type Shared = Arc<(Mutex<Latest>, Condvar)>;

pub struct ViewSender {
    shared: Shared,
}

impl ViewSender {
    /// Sends to the NIM service.
    pub fn start() -> Self {
        #[cfg(windows)]
        {
            let mut client = None;
            Self::with(
                move |view| crate::service::send_view(&mut client, view),
                RESEND_EVERY,
                RETRY_AFTER,
            )
        }
        #[cfg(not(windows))]
        Self::with(|_| Ok(()), RESEND_EVERY, RETRY_AFTER)
    }

    fn with(
        mut send: impl FnMut(&Request) -> Result<(), String> + Send + 'static,
        resend_every: Duration,
        retry_after: Duration,
    ) -> Self {
        let shared: Shared = Arc::default();
        let worker = shared.clone();
        let spawned = thread::Builder::new()
            .name("view-sender".into())
            .spawn(move || {
                let (lock, changed) = &*worker;
                let mut sent: Option<Request> = None;
                loop {
                    let view = {
                        let latest = lock.lock().unwrap_or_else(|e| e.into_inner());
                        let (latest, _) = changed
                            .wait_timeout_while(latest, resend_every, |l| {
                                !l.closed && (l.view.is_none() || l.view == sent)
                            })
                            .unwrap_or_else(|e| e.into_inner());
                        if latest.closed {
                            return;
                        }
                        latest.view.clone()
                    };
                    let Some(view) = view else { continue };
                    match send(&view) {
                        Ok(()) => sent = Some(view),
                        Err(e) => {
                            tracing::debug!("cannot tell the service what is shown: {e}");
                            sent = None;
                            thread::sleep(retry_after);
                        }
                    }
                }
            });
        if let Err(e) = spawned {
            tracing::warn!("no thread to tell the service what is shown: {e}");
        }
        Self { shared }
    }

    /// `view` is what is shown now: sent unless it is what was sent last.
    pub fn show(&self, view: Request) {
        let (lock, changed) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).view = Some(view);
        changed.notify_all();
    }
}

impl Drop for ViewSender {
    fn drop(&mut self) {
        let (lock, changed) = &*self.shared;
        lock.lock().unwrap_or_else(|e| e.into_inner()).closed = true;
        changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Instant;

    fn view(focused: &str) -> Request {
        Request::SetView {
            preview_fps: 5,
            focused: Some(focused.into()),
            visible: None,
            open_fps: 60,
        }
    }

    fn focused(view: &Request) -> String {
        match view {
            Request::SetView { focused, .. } => focused.clone().unwrap_or_default(),
            _ => String::new(),
        }
    }

    #[test]
    fn the_latest_view_wins_and_views_arrive_in_order() {
        let (tx, rx) = mpsc::channel();
        let sender = ViewSender::with(
            move |view| {
                // A slow service: views pile up meanwhile.
                thread::sleep(Duration::from_millis(50));
                tx.send(focused(view)).unwrap();
                Ok(())
            },
            Duration::from_secs(60),
            Duration::from_millis(10),
        );
        for name in ["a", "b", "c", "d", "e"] {
            sender.show(view(name));
        }
        let mut got = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        while got.last().map(String::as_str) != Some("e") && Instant::now() < deadline {
            if let Ok(name) = rx.recv_timeout(Duration::from_millis(100)) {
                got.push(name);
            }
        }
        assert_eq!(got.last().map(String::as_str), Some("e"), "{got:?}");
        assert!(got.len() < 5, "older views were skipped: {got:?}");
        let mut sorted = got.clone();
        sorted.sort();
        assert_eq!(got, sorted, "never an older view after a newer one");
        // The same view again is not sent again (before the resend time).
        sender.show(view("e"));
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
    }

    #[test]
    fn the_view_is_sent_again_after_a_while_and_after_a_failure() {
        let (tx, rx) = mpsc::channel();
        let mut first = true;
        let sender = ViewSender::with(
            move |view| {
                tx.send(focused(view)).unwrap();
                if std::mem::take(&mut first) {
                    Err("service restarting".into())
                } else {
                    Ok(())
                }
            },
            Duration::from_millis(200),
            Duration::from_millis(10),
        );
        sender.show(view("a"));
        for _ in 0..3 {
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "a");
        }
        drop(sender);
    }
}
