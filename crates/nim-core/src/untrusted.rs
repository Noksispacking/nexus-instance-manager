//! Text and messages from processes in an instance's session (the capture agent,
//! `nexus-instance-manager-setup`), which run as the instance's user: anything there may write to
//! them. What they send is bounded before it is logged, and logged at a bounded
//! rate, so they cannot fill the service's log.

use std::time::{Duration, Instant};

/// The most characters of one instance-supplied text the service logs or keeps.
pub const MAX_TEXT_CHARS: usize = 256;

/// `text` fit for one log line: at most `MAX_TEXT_CHARS` characters (cut with
/// "…"), control characters (line breaks included, which could forge lines)
/// written as spaces.
pub fn log_text(text: &str) -> String {
    let mut out: String = text
        .chars()
        .take(MAX_TEXT_CHARS)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.chars().nth(MAX_TEXT_CHARS).is_some() {
        out.push('…');
    }
    out
}

/// Lets at most `burst` events through per `window`; counts the rest, so the
/// next one through can say how many were left out.
#[derive(Debug)]
pub struct RateLimit {
    burst: u32,
    window: Duration,
    started: Option<Instant>,
    passed: u32,
    held_back: u32,
}

impl RateLimit {
    pub fn new(burst: u32, window: Duration) -> Self {
        Self {
            burst,
            window,
            started: None,
            passed: 0,
            held_back: 0,
        }
    }

    /// `Some(left out since the last one through)` if the event at `now` may
    /// pass; `None` if it is held back.
    pub fn allow(&mut self, now: Instant) -> Option<u32> {
        if self
            .started
            .is_none_or(|started| now.duration_since(started) >= self.window)
        {
            self.started = Some(now);
            self.passed = 0;
        }
        if self.passed < self.burst {
            self.passed += 1;
            Some(std::mem::take(&mut self.held_back))
        } else {
            self.held_back = self.held_back.saturating_add(1);
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_and_line_breaks_are_cut_and_flattened() {
        assert_eq!(log_text("installing\nfake line"), "installing fake line");
        let long = "x".repeat(10_000);
        let logged = log_text(&long);
        assert_eq!(logged.chars().count(), MAX_TEXT_CHARS + 1);
        assert!(logged.ends_with('…'));
        assert_eq!(
            log_text(&"é".repeat(MAX_TEXT_CHARS)).chars().count(),
            MAX_TEXT_CHARS
        );
    }

    #[test]
    fn a_burst_passes_then_the_rest_waits_for_the_next_window() {
        let start = Instant::now();
        let mut limit = RateLimit::new(3, Duration::from_secs(10));
        for _ in 0..3 {
            assert_eq!(limit.allow(start), Some(0));
        }
        for _ in 0..5 {
            assert_eq!(limit.allow(start + Duration::from_secs(1)), None);
        }
        assert_eq!(limit.allow(start + Duration::from_secs(10)), Some(5));
        assert_eq!(limit.allow(start + Duration::from_secs(11)), Some(0));
    }
}
