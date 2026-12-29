//! How fast the open instance's picture really changes, and how far behind the
//! session it is: shown above the picture, so smoothness is measured, not guessed.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The span the rate and the delay are averaged over.
const WINDOW: Duration = Duration::from_secs(1);

#[derive(Default)]
pub struct Rate {
    /// When each recent picture arrived, and how old it was then (milliseconds
    /// from the service publishing it to the manager receiving it).
    pictures: VecDeque<(Instant, i64)>,
}

impl Rate {
    pub fn add(&mut self, arrived: Instant, age_ms: i64) {
        self.pictures.push_back((arrived, age_ms.max(0)));
        self.forget(arrived);
    }

    fn forget(&mut self, now: Instant) {
        while self
            .pictures
            .front()
            .is_some_and(|(at, _)| now.saturating_duration_since(*at) > WINDOW)
        {
            self.pictures.pop_front();
        }
    }

    fn recent(&self, now: Instant) -> impl Iterator<Item = i64> + '_ {
        self.pictures
            .iter()
            .filter(move |(at, _)| now.saturating_duration_since(*at) <= WINDOW)
            .map(|(_, age)| *age)
    }

    /// New pictures in the last second.
    pub fn per_second(&self, now: Instant) -> usize {
        self.recent(now).count()
    }

    /// Their average age on arrival, if any arrived in the last second.
    pub fn age_ms(&self, now: Instant) -> Option<i64> {
        let count = i64::try_from(self.per_second(now))
            .ok()
            .filter(|&n| n > 0)?;
        Some(self.recent(now).sum::<i64>() / count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_and_averages_the_last_second() {
        let start = Instant::now();
        let mut rate = Rate::default();
        assert_eq!(rate.per_second(start), 0);
        assert_eq!(rate.age_ms(start), None);
        for i in 0..30u64 {
            rate.add(start + Duration::from_millis(i * 33), 10 + (i % 3) as i64);
        }
        let now = start + Duration::from_millis(29 * 33);
        assert_eq!(rate.per_second(now), 30);
        assert_eq!(rate.age_ms(now), Some(11));
        // Half a second later only those from the last second are counted.
        let later = now + Duration::from_millis(500);
        assert_eq!(rate.per_second(later), 16);
        assert_eq!(rate.per_second(later + WINDOW), 0);
        // A clock difference never makes a picture younger than new.
        rate.add(later + WINDOW, -5);
        assert_eq!(rate.age_ms(later + WINDOW), Some(0));
    }
}
