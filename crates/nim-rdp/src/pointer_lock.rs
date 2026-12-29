//! Tells when a program in the session holds the pointer in one place, as Roblox
//! does in shift lock, first person or while the right button turns the camera:
//! it puts the pointer back on the same spot after every move (`SetCursorPos`),
//! and the server reports each of those jumps ([MS-RDPBCGR] 2.2.9.1.2.1.4,
//! Fast-Path Pointer Position Update). While held, the manager confines its own
//! cursor and sends movement instead of positions, so the camera turns as it
//! would on a local PC.
//!
//! Held: three jumps back to within `NEAR` pixels of one spot inside `WITHIN`.
//! Free again: movement went in for `RELEASE_AFTER` and the pointer was never put
//! back, which is the program letting go (Roblox's menu, shift lock off).

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Jumps back to the same spot that make the pointer held.
const JUMPS: usize = 3;
/// How recent those jumps must be.
const WITHIN: Duration = Duration::from_secs(1);
/// How far apart, in session pixels, jumps to "the same spot" may land.
const NEAR: u16 = 3;
/// Movement unanswered by a jump for this long lets go. Longer than a slow frame
/// of a game, shorter than a user notices the cursor stuck.
const RELEASE_AFTER: Duration = Duration::from_millis(750);

#[derive(Debug, Default)]
pub struct PointerLock {
    /// Jumps the server reported lately, oldest first.
    jumps: VecDeque<(Instant, (u16, u16))>,
    /// Where the pointer is held, while it is.
    held_at: Option<(u16, u16)>,
    /// The position this connection sent last.
    sent: Option<(u16, u16)>,
    /// While held: when the first movement since the last jump went in.
    unanswered_since: Option<Instant>,
}

impl PointerLock {
    /// Where the session holds its pointer, if it does.
    pub fn held_at(&self) -> Option<(u16, u16)> {
        self.held_at
    }

    pub fn held(&self) -> bool {
        self.held_at.is_some()
    }

    /// This connection moved the pointer to `at`.
    pub fn sent_position(&mut self, at: (u16, u16), now: Instant) {
        self.sent = Some(at);
        self.moved(now);
    }

    /// This connection moved the pointer by an amount, not to a position.
    pub fn sent_movement(&mut self, now: Instant) {
        self.sent = None;
        self.moved(now);
    }

    fn moved(&mut self, now: Instant) {
        if self.held() {
            self.unanswered_since.get_or_insert(now);
        }
    }

    /// The server says the pointer is at `at`. Returns whether that made it held.
    pub fn server_moved(&mut self, at: (u16, u16), now: Instant) -> bool {
        // Put back where it is held: the session answered, even when this
        // connection last sent a spot next to it (a small movement as positions).
        let back = self.held_at.is_some_and(|held| near(held, at, NEAR));
        // Otherwise, only where this connection put it: not the session's doing.
        if !back && self.sent.is_some_and(|sent| near(sent, at, 1)) {
            return false;
        }
        self.unanswered_since = None;
        while self
            .jumps
            .front()
            .is_some_and(|(when, _)| now.saturating_duration_since(*when) > WITHIN)
        {
            self.jumps.pop_front();
        }
        self.jumps.push_back((now, at));
        if self.jumps.len() > 16 {
            self.jumps.pop_front();
        }
        if let Some(held) = &mut self.held_at {
            // Games may move the spot they hold, with the window.
            *held = at;
            return false;
        }
        let same = self
            .jumps
            .iter()
            .filter(|(_, spot)| near(*spot, at, NEAR))
            .count();
        if same >= JUMPS {
            self.held_at = Some(at);
            return true;
        }
        false
    }

    /// Lets go when movement has gone unanswered too long. Returns whether it did.
    pub fn check(&mut self, now: Instant) -> bool {
        if self
            .unanswered_since
            .is_some_and(|since| now.saturating_duration_since(since) >= RELEASE_AFTER)
        {
            self.release();
            return true;
        }
        false
    }

    /// Forgets everything: a new connection, say.
    pub fn release(&mut self) {
        self.held_at = None;
        self.unanswered_since = None;
        self.jumps.clear();
    }
}

fn near(a: (u16, u16), b: (u16, u16), by: u16) -> bool {
    a.0.abs_diff(b.0) <= by && a.1.abs_diff(b.1) <= by
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(start: Instant, ms: u64) -> Instant {
        start + Duration::from_millis(ms)
    }

    #[test]
    fn three_jumps_back_to_one_spot_hold_the_pointer() {
        let t = Instant::now();
        let mut lock = PointerLock::default();
        lock.sent_position((500, 300), t);
        assert!(!lock.server_moved((400, 300), ms(t, 10)));
        lock.sent_position((410, 305), ms(t, 20));
        assert!(!lock.server_moved((400, 300), ms(t, 30)));
        lock.sent_position((390, 290), ms(t, 40));
        assert!(lock.server_moved((401, 299), ms(t, 50)));
        assert_eq!(lock.held_at(), Some((401, 299)));
    }

    #[test]
    fn scattered_or_slow_jumps_do_not() {
        let t = Instant::now();
        let mut lock = PointerLock::default();
        assert!(!lock.server_moved((100, 100), t));
        assert!(!lock.server_moved((300, 100), ms(t, 10)));
        assert!(!lock.server_moved((100, 400), ms(t, 20)));
        assert!(!lock.held());
        let mut lock = PointerLock::default();
        assert!(!lock.server_moved((100, 100), t));
        assert!(!lock.server_moved((100, 100), ms(t, 1500)));
        assert!(!lock.server_moved((100, 100), ms(t, 3000)));
        assert!(!lock.held());
    }

    #[test]
    fn reports_of_its_own_moves_are_not_jumps() {
        let t = Instant::now();
        let mut lock = PointerLock::default();
        for i in 0..5 {
            lock.sent_position((200, 200), ms(t, i * 10));
            assert!(!lock.server_moved((200, 200), ms(t, i * 10 + 5)));
        }
        assert!(!lock.held());
    }

    #[test]
    fn unanswered_movement_lets_go() {
        let t = Instant::now();
        let mut lock = PointerLock::default();
        for i in 0..3 {
            lock.sent_movement(ms(t, i * 16));
            lock.server_moved((640, 360), ms(t, i * 16 + 8));
        }
        assert!(lock.held());
        // Still: nothing sent, nothing owed.
        assert!(!lock.check(ms(t, 5000)));
        lock.sent_movement(ms(t, 5000));
        assert!(!lock.check(ms(t, 5500)));
        lock.server_moved((640, 360), ms(t, 5510));
        assert!(!lock.check(ms(t, 6000)));
        lock.sent_movement(ms(t, 6000));
        lock.sent_movement(ms(t, 6400));
        assert!(lock.check(ms(t, 6800)));
        assert!(!lock.held());
    }

    #[test]
    fn being_put_back_next_to_a_small_move_answers_it() {
        let t = Instant::now();
        let mut lock = PointerLock::default();
        for i in 0..3 {
            lock.sent_movement(ms(t, i * 16));
            lock.server_moved((640, 360), ms(t, i * 16 + 8));
        }
        assert!(lock.held());
        // One pixel moves as positions, each put back on the held spot.
        for i in 0..100 {
            let at = ms(t, 100 + i * 16);
            lock.sent_position((641, 360), at);
            lock.server_moved((640, 360), at + Duration::from_millis(8));
            assert!(!lock.check(at + Duration::from_millis(10)), "let go at {i}");
        }
        assert!(lock.held());
    }
}
