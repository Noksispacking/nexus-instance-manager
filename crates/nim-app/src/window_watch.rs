//! How much of the manager's window can be seen, and how often it asks for
//! pictures because of it: at the chosen rates while the window is in use, fewer
//! previews behind another window, and next to nothing while nobody can see it.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use eframe::egui;
use nim_win::window_cover::Shown;

/// The most previews per second behind another window.
const BEHIND_FPS: u32 = 5;
/// Pictures per second asked for while the window cannot be seen: none are drawn,
/// but the capture agents stay ready, so the window is up to date again within half
/// a second.
const HIDDEN_FPS: u32 = 2;
/// How often the window is looked at.
#[cfg(windows)]
const LOOK_EVERY: std::time::Duration = std::time::Duration::from_millis(100);
/// Looks in a row that must find the window hidden: a window dragged across it, or
/// Alt+Tab, does not count.
#[cfg_attr(not(windows), allow(dead_code))]
const HIDDEN_LOOKS: u32 = 3;

/// The preview rate to ask for when `chosen` is the setting.
pub fn preview_fps(shown: Shown, chosen: u32) -> u32 {
    match shown {
        Shown::Front => chosen,
        Shown::Behind => chosen.min(BEHIND_FPS),
        Shown::Hidden => chosen.min(HIDDEN_FPS),
    }
}

/// The open instance's rate when `chosen` is the setting. Not slowed behind another
/// window: it may be watched on a second display.
pub fn open_fps(shown: Shown, chosen: u32) -> u32 {
    match shown {
        Shown::Front | Shown::Behind => chosen,
        Shown::Hidden => chosen.min(HIDDEN_FPS),
    }
}

/// Turns single looks into what counts: hidden only after `HIDDEN_LOOKS` in a row,
/// everything else at once.
#[derive(Default)]
#[cfg_attr(not(windows), allow(dead_code))]
struct Steady {
    shown: Shown,
    hidden: u32,
}

#[cfg_attr(not(windows), allow(dead_code))]
impl Steady {
    fn saw(&mut self, shown: Shown) -> Shown {
        if shown == Shown::Hidden {
            self.hidden += 1;
            if self.hidden >= HIDDEN_LOOKS {
                self.shown = Shown::Hidden;
            }
        } else {
            self.hidden = 0;
            self.shown = shown;
        }
        self.shown
    }
}

/// Looks at the window on a thread of its own, and wakes it when what can be seen
/// of it changes.
pub struct WindowWatch {
    shown: Arc<AtomicU8>,
}

impl WindowWatch {
    /// `window`: the window's handle. Without one it always counts as in front.
    pub fn start(ctx: &egui::Context, window: Option<isize>) -> Self {
        let shown = Arc::new(AtomicU8::new(Shown::Front as u8));
        #[cfg(windows)]
        if let Some(window) = window {
            let (shown, ctx) = (shown.clone(), ctx.clone());
            let spawned = std::thread::Builder::new()
                .name("window-watch".into())
                .spawn(move || {
                    let mut steady = Steady::default();
                    while let Some(now) = nim_win::window_cover::look(window) {
                        let now = steady.saw(now) as u8;
                        if shown.swap(now, Ordering::Relaxed) != now {
                            ctx.request_repaint();
                        }
                        std::thread::sleep(LOOK_EVERY);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!("no thread to tell whether the window can be seen: {e}");
            }
        }
        #[cfg(not(windows))]
        let _ = (ctx, window);
        Self { shown }
    }

    pub fn now(&self) -> Shown {
        match self.shown.load(Ordering::Relaxed) {
            n if n == Shown::Hidden as u8 => Shown::Hidden,
            n if n == Shown::Behind as u8 => Shown::Behind,
            _ => Shown::Front,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_follow_what_can_be_seen() {
        assert_eq!(preview_fps(Shown::Front, 30), 30);
        assert_eq!(preview_fps(Shown::Behind, 30), BEHIND_FPS);
        assert_eq!(preview_fps(Shown::Hidden, 30), HIDDEN_FPS);
        assert_eq!(open_fps(Shown::Front, 60), 60);
        assert_eq!(open_fps(Shown::Behind, 60), 60);
        assert_eq!(open_fps(Shown::Hidden, 60), HIDDEN_FPS);
    }

    #[test]
    fn a_slower_setting_is_never_sped_up() {
        for shown in [Shown::Front, Shown::Behind, Shown::Hidden] {
            assert_eq!(preview_fps(shown, 1), 1);
        }
    }

    #[test]
    fn hidden_counts_after_a_few_looks_and_seen_at_once() {
        let mut steady = Steady::default();
        assert_eq!(steady.saw(Shown::Behind), Shown::Behind);
        for _ in 1..HIDDEN_LOOKS {
            assert_eq!(steady.saw(Shown::Hidden), Shown::Behind);
        }
        assert_eq!(steady.saw(Shown::Hidden), Shown::Hidden);
        assert_eq!(steady.saw(Shown::Behind), Shown::Behind);
        // Counted from the start again.
        assert_eq!(steady.saw(Shown::Hidden), Shown::Behind);
        assert_eq!(steady.saw(Shown::Front), Shown::Front);
    }
}
