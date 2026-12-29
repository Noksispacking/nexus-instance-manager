//! Whether anything of a window can be seen: in front, behind another window but
//! at least partly in view, or not at all. Windows tells a program that draws with
//! Direct3D's flip model nothing when its window is covered, so this looks.

/// How much of a window the person can see.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Shown {
    /// The window in use.
    #[default]
    Front,
    /// Another window is in use, but some of this one is in view, or may be.
    Behind,
    /// Minimised, on another virtual desktop, or fully covered.
    Hidden,
}

/// A rectangle on the desktop, in physical pixels; `right` and `bottom` are just
/// past it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Area {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

impl Area {
    pub const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn is_empty(self) -> bool {
        self.right <= self.left || self.bottom <= self.top
    }

    /// Adds what is left of this with `cover` taken away to `out`: up to four parts.
    fn without(self, cover: Self, out: &mut Vec<Self>) {
        let top = self.top.max(cover.top);
        let bottom = self.bottom.min(cover.bottom);
        if top >= bottom || cover.left >= self.right || cover.right <= self.left {
            out.push(self);
            return;
        }
        let parts = [
            Self::new(self.left, self.top, self.right, top),
            Self::new(self.left, bottom, self.right, self.bottom),
            Self::new(self.left, top, cover.left, bottom),
            Self::new(cover.right, top, self.right, bottom),
        ];
        out.extend(parts.into_iter().filter(|part| !part.is_empty()));
    }
}

/// Whether `covers` together leave nothing of `window` in view. An empty `window`
/// is not covered: its place is not known.
pub fn covered(window: Area, covers: &[Area]) -> bool {
    if window.is_empty() {
        return false;
    }
    let mut left = vec![window];
    let mut next = Vec::new();
    for cover in covers.iter().filter(|c| !c.is_empty()) {
        for part in left.drain(..) {
            part.without(*cover, &mut next);
        }
        std::mem::swap(&mut left, &mut next);
        if left.is_empty() {
            return true;
        }
    }
    false
}

/// How much of the window `handle` can be seen now; `None` when it is gone. When it
/// cannot be told, the window counts as in view.
#[cfg(windows)]
pub fn look(handle: isize) -> Option<Shown> {
    imp::look(handle)
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{HWND, LPARAM, RECT};
    use windows::Win32::Graphics::Dwm::{
        DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DWMWINDOWATTRIBUTE, DwmGetWindowAttribute,
    };
    use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, RGN_ERROR};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GA_ROOTOWNER, GWL_EXSTYLE, GetAncestor, GetForegroundWindow,
        GetWindowLongPtrW, IsIconic, IsWindow, IsWindowVisible, WS_EX_LAYERED,
        WS_EX_NOREDIRECTIONBITMAP, WS_EX_TRANSPARENT,
    };
    use windows::core::BOOL;

    use super::{Area, Shown, covered};

    /// `attribute` of `window`, where Windows gives it as a `T`.
    fn attribute<T: Default>(window: HWND, attribute: DWMWINDOWATTRIBUTE) -> Option<T> {
        let mut value = T::default();
        // SAFETY: `value` is as big as the size given, and outlives the call. Only
        // used with plain integers and RECT, for which any bytes are valid.
        unsafe {
            DwmGetWindowAttribute(
                window,
                attribute,
                (&raw mut value).cast::<c_void>(),
                size_of::<T>() as u32,
            )
        }
        .ok()
        .map(|()| value)
    }

    fn cloaked(window: HWND) -> bool {
        attribute::<u32>(window, DWMWA_CLOAKED).is_some_and(|why| why != 0)
    }

    /// Where `window` is drawn, without the invisible borders it is resized by.
    fn area(window: HWND) -> Option<Area> {
        attribute::<RECT>(window, DWMWA_EXTENDED_FRAME_BOUNDS)
            .map(|r| Area::new(r.left, r.top, r.right, r.bottom))
    }

    /// Whether nothing shows through `window`. Windows that may be see-through or
    /// not rectangular, as overlays are, count as not covering anything.
    fn covers(window: HWND) -> bool {
        let mut region = RECT::default();
        let see_through = WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0 | WS_EX_NOREDIRECTIONBITMAP.0;
        // SAFETY: plain calls that take any window handle, also of a window that is
        // gone; the RECT outlives the call that writes it.
        unsafe {
            IsWindowVisible(window).as_bool()
                && !IsIconic(window).as_bool()
                && GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & see_through == 0
                && GetWindowRgnBox(window, &raw mut region) == RGN_ERROR
                && !cloaked(window)
        }
    }

    struct Above {
        window: HWND,
        areas: Vec<Area>,
        /// `window` was reached: `areas` holds everything above it.
        reached: bool,
    }

    /// Called with each top-level window, from the topmost down.
    unsafe extern "system" fn above(window: HWND, state: LPARAM) -> BOOL {
        // SAFETY: `look` passes an `Above` that outlives `EnumWindows`, which calls
        // this on its own thread, one window at a time.
        let state = unsafe { &mut *(state.0 as *mut Above) };
        if window == state.window {
            state.reached = true;
            return BOOL(0);
        }
        if covers(window)
            && let Some(area) = area(window)
        {
            state.areas.push(area);
        }
        BOOL(1)
    }

    pub fn look(handle: isize) -> Option<Shown> {
        let window = HWND(handle as *mut c_void);
        // SAFETY: plain calls that take any window handle.
        unsafe {
            if !IsWindow(Some(window)).as_bool() {
                return None;
            }
            if IsIconic(window).as_bool() {
                return Some(Shown::Hidden);
            }
            let front = GetForegroundWindow();
            // A window it owns, such as a file dialog, counts as itself.
            if !front.is_invalid() && GetAncestor(front, GA_ROOTOWNER) == window {
                return Some(Shown::Front);
            }
        }
        if cloaked(window) {
            return Some(Shown::Hidden);
        }
        let Some(place) = area(window) else {
            return Some(Shown::Behind);
        };
        let mut state = Above {
            window,
            areas: Vec::new(),
            reached: false,
        };
        // SAFETY: `state` outlives the call. It fails when `above` stops it early.
        unsafe {
            let _ = EnumWindows(Some(above), LPARAM(&raw mut state as isize));
        }
        if state.reached && covered(place, &state.areas) {
            Some(Shown::Hidden)
        } else {
            Some(Shown::Behind)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Area = Area::new(100, 100, 500, 400);

    #[test]
    fn one_window_over_all_of_it_covers_it() {
        assert!(covered(WINDOW, &[WINDOW]));
        assert!(covered(WINDOW, &[Area::new(0, 0, 1920, 1080)]));
    }

    #[test]
    fn a_strip_left_in_view_is_not_covered() {
        assert!(!covered(WINDOW, &[]));
        for cover in [
            Area::new(101, 100, 500, 400),
            Area::new(100, 101, 500, 400),
            Area::new(100, 100, 499, 400),
            Area::new(100, 100, 500, 399),
            // Elsewhere, only touching, and over the middle.
            Area::new(600, 100, 900, 400),
            Area::new(500, 100, 900, 400),
            Area::new(200, 200, 300, 300),
        ] {
            assert!(!covered(WINDOW, &[cover]), "{cover:?}");
        }
    }

    #[test]
    fn several_windows_cover_it_together() {
        let left = Area::new(0, 0, 300, 1080);
        let right = Area::new(300, 0, 1920, 1080);
        assert!(covered(WINDOW, &[left, right]));
        assert!(covered(WINDOW, &[right, left]));
        // With a gap between them, and with that gap filled.
        let further = Area::new(301, 0, 1920, 1080);
        assert!(!covered(WINDOW, &[left, further]));
        assert!(covered(
            WINDOW,
            &[left, further, Area::new(290, 90, 310, 410)]
        ));
    }

    #[test]
    fn screens_left_of_the_main_one_work_too() {
        let window = Area::new(-1900, -50, -900, 700);
        assert!(covered(window, &[Area::new(-1920, -60, 0, 1080)]));
        assert!(!covered(window, &[Area::new(-1920, 0, 0, 1080)]));
    }

    #[test]
    fn empty_areas_cover_nothing_and_are_never_covered() {
        assert!(!covered(WINDOW, &[Area::new(300, 0, 300, 1080)]));
        assert!(!covered(Area::new(0, 0, 0, 0), &[WINDOW]));
    }
}
