//! Keeps the window at 60 redraws a second. Without it, anything that moves in the
//! window (a hover fading in, the mouse crossing it) redraws all of it at the
//! display's own rate, which is 240 Hz on some.

use std::time::{Duration, Instant};

/// Between redraws: 60 a second, as many as the open instance has pictures.
const EVERY: Duration = Duration::from_nanos(1_000_000_000 / 60);

#[derive(Default)]
pub struct RedrawCap {
    /// The egui frame last let through: a frame can take several passes.
    frame: Option<u64>,
    /// When the next redraw may start.
    next: Option<Instant>,
}

impl RedrawCap {
    /// How long to wait before drawing `frame`, asked for at `now`. `at_once`: it
    /// may not wait, as while an instance is controlled, whose input is sent from
    /// the frame.
    pub fn wait(&mut self, frame: u64, now: Instant, at_once: bool) -> Duration {
        if self.frame.replace(frame) == Some(frame) {
            return Duration::ZERO;
        }
        let start = match self.next {
            Some(next) if !at_once => {
                // A wait that ran a little long is made up for in the next one, so
                // the rate stays 60 and not a bit under.
                if now.saturating_duration_since(next) < EVERY / 4 {
                    next
                } else {
                    now
                }
            }
            _ => now,
        };
        self.next = Some(start + EVERY);
        start.saturating_duration_since(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Redraws in one second when another is asked for `gap` after each.
    fn redraws(gap: Duration, late: Duration, at_once: bool) -> u32 {
        let mut cap = RedrawCap::default();
        let begin = Instant::now();
        let mut now = begin;
        let mut count = 0;
        while now < begin + Duration::from_secs(1) {
            let wait = cap.wait(u64::from(count), now, at_once);
            if !wait.is_zero() {
                now += wait + late;
            }
            count += 1;
            now += gap;
        }
        count
    }

    #[test]
    fn a_240_hz_display_gets_60_redraws() {
        let gap = Duration::from_micros(4_167);
        let count = redraws(gap, Duration::ZERO, false);
        assert!((59..=61).contains(&count), "{count}");
        // Also when each wait runs half a millisecond long.
        let count = redraws(gap, Duration::from_micros(500), false);
        assert!((59..=61).contains(&count), "{count}");
    }

    #[test]
    fn slower_redraws_never_wait() {
        let mut cap = RedrawCap::default();
        let mut now = Instant::now();
        for frame in 0..100 {
            assert_eq!(cap.wait(frame, now, false), Duration::ZERO);
            now += Duration::from_millis(33);
        }
    }

    #[test]
    fn controlling_an_instance_never_waits() {
        let count = redraws(Duration::from_micros(4_167), Duration::ZERO, true);
        assert!((240..=241).contains(&count), "{count}");
    }

    #[test]
    fn more_passes_of_one_frame_do_not_wait() {
        let mut cap = RedrawCap::default();
        let now = Instant::now();
        assert_eq!(cap.wait(1, now, false), Duration::ZERO);
        assert_eq!(cap.wait(1, now, false), Duration::ZERO);
        assert_eq!(cap.wait(2, now, false), EVERY);
    }
}
