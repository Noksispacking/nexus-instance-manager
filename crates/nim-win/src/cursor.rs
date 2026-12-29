//! Holds the PC's cursor on one spot of the screen, for a game in an instance that
//! holds its own pointer in place (see the manager's open view). Does nothing on
//! other platforms.

/// Keeps the cursor on the screen pixel `(x, y)` (physical pixels), or lets it
/// go with `None`. Windows lets go by itself when another window is activated,
/// so while holding call this again each frame.
pub fn hold(at: Option<(i32, i32)>) {
    #[cfg(windows)]
    imp::hold(at);
    #[cfg(not(windows))]
    let _ = at;
}

#[cfg(windows)]
mod imp {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{ClipCursor, GetClipCursor, SetCursorPos};

    pub fn hold(at: Option<(i32, i32)>) {
        let Some((x, y)) = at else {
            // SAFETY: no rectangle frees the cursor.
            let _ = unsafe { ClipCursor(None) };
            return;
        };
        let wanted = RECT {
            left: x,
            top: y,
            right: x + 1,
            bottom: y + 1,
        };
        let mut now = RECT::default();
        // SAFETY: `now` is a valid RECT to write.
        let held = unsafe { GetClipCursor(&raw mut now) }.is_ok() && now == wanted;
        if held {
            return;
        }
        // SAFETY: plain calls; `wanted` outlives `ClipCursor`.
        unsafe {
            let _ = SetCursorPos(x, y);
            let _ = ClipCursor(Some(&raw const wanted));
        }
    }
}
