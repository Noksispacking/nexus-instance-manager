//! Tells when an instance's capture agent is stuck: it answers, but gets no new
//! picture although the screen changes. Seen 2026-12-27: Desktop Duplication gave
//! nothing for hours while Remote Desktop went on sending changes, and the manager
//! showed the last picture all that time, since the connection's own pictures are
//! left out while an agent delivers.
//!
//! What the connection receives is the second opinion. It runs behind the agent (its
//! pictures are held to one every few seconds then), so a change that arrives just
//! after the agent's last picture says nothing; several, spread out, do. A still
//! screen brings none, however long it lasts.

use std::time::{Duration, Instant};

/// Without a picture from the agent for at least this long.
const QUIET: Duration = Duration::from_secs(10);
/// With at least this many changes from the connection meanwhile.
const CHANGES: u32 = 3;
/// Changes closer together than this count as one.
const APART: Duration = Duration::from_secs(2);

#[derive(Default)]
pub struct StuckWatch {
    /// Since the agent's last picture, or since it was asked for pictures.
    quiet: Option<Quiet>,
}

struct Quiet {
    since: Instant,
    /// The connection's count of changed pixels when last looked at.
    pixels: u64,
    /// Pixels changed since `since`.
    changed: u64,
    changes: u32,
    last_change: Option<Instant>,
}

impl StuckWatch {
    /// The agent drew a picture, or starts afresh.
    pub fn picture(&mut self) {
        self.quiet = None;
    }

    /// The agent has nothing new. `asked`: it is to capture now. `pixels`: how many
    /// the connection saw change so far. `screen`: the pixels of a whole screen.
    /// Returns how long it has been without a picture once it is stuck.
    pub fn nothing_new(
        &mut self,
        now: Instant,
        asked: bool,
        pixels: u64,
        screen: u64,
    ) -> Option<Duration> {
        if !asked {
            self.quiet = None;
            return None;
        }
        let quiet = self.quiet.get_or_insert(Quiet {
            since: now,
            pixels,
            changed: 0,
            changes: 0,
            last_change: None,
        });
        if pixels < quiet.pixels {
            // A new connection counts from zero, and sends the whole screen first.
            self.quiet = None;
            return None;
        }
        if pixels > quiet.pixels {
            quiet.changed += pixels - quiet.pixels;
            quiet.pixels = pixels;
            if quiet
                .last_change
                .is_none_or(|at| now.saturating_duration_since(at) >= APART)
            {
                quiet.changes += 1;
                quiet.last_change = Some(now);
            }
        }
        let silent = now.saturating_duration_since(quiet.since);
        // A whole screen's worth: not a few pixels sent again.
        (silent >= QUIET && quiet.changes >= CHANGES && quiet.changed >= screen).then_some(silent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCREEN: u64 = 1366 * 768;

    /// Looks four times a second for `seconds`, as an idle agent speaks; the
    /// connection changes `area` every `every` seconds. When it was found stuck.
    fn watch(
        watch: &mut StuckWatch,
        start: Instant,
        seconds: u64,
        every: u64,
        area: u64,
    ) -> Option<Duration> {
        (0..seconds * 4).find_map(|i| {
            let at = Duration::from_millis(i * 250);
            let pixels = at.as_secs() / every * area;
            watch.nothing_new(start + at, true, pixels, SCREEN)
        })
    }

    #[test]
    fn a_changing_screen_without_pictures_is_stuck() {
        // As in the log: the connection's picture every 5 s.
        let found = watch(&mut StuckWatch::default(), Instant::now(), 60, 5, SCREEN);
        assert_eq!(found, Some(Duration::from_secs(15)));
        // Pictures at the preview rate do not make it hasty.
        let found = watch(&mut StuckWatch::default(), Instant::now(), 60, 1, SCREEN);
        assert_eq!(found, Some(QUIET));
    }

    #[test]
    fn a_still_screen_is_not_stuck() {
        let start = Instant::now();
        assert_eq!(watch(&mut StuckWatch::default(), start, 3600, 5, 0), None);
        // A few pixels sent again.
        assert_eq!(watch(&mut StuckWatch::default(), start, 3600, 5, 100), None);
    }

    #[test]
    fn late_changes_after_the_last_picture_are_not_enough() {
        let (mut w, start) = (StuckWatch::default(), Instant::now());
        for s in 0..600 {
            let pixels = (s / 5).min(2) * SCREEN;
            let at = start + Duration::from_secs(s);
            assert_eq!(w.nothing_new(at, true, pixels, SCREEN), None);
        }
    }

    #[test]
    fn pictures_and_not_being_asked_start_over() {
        let (mut w, start) = (StuckWatch::default(), Instant::now());
        for s in 0..600 {
            let at = start + Duration::from_secs(s);
            if s % 9 == 0 {
                w.picture();
            }
            assert_eq!(w.nothing_new(at, true, s * SCREEN, SCREEN), None);
        }
        for s in 600..1200 {
            let at = start + Duration::from_secs(s);
            assert_eq!(w.nothing_new(at, false, s * SCREEN, SCREEN), None);
        }
    }

    #[test]
    fn a_new_connection_starts_over() {
        let (mut w, start) = (StuckWatch::default(), Instant::now());
        for s in 0..9 {
            w.nothing_new(start + Duration::from_secs(s), true, s * SCREEN, SCREEN);
        }
        let at = start + Duration::from_secs(12);
        assert_eq!(w.nothing_new(at, true, SCREEN, SCREEN), None);
        assert_eq!(
            w.nothing_new(at + Duration::from_secs(1), true, 9 * SCREEN, SCREEN),
            None
        );
    }
}
