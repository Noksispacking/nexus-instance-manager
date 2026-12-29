//! Which lock keys are on at this PC. All off on other platforms.

use nim_core::input::LockKeys;

/// The lock keys as of the last keyboard message the calling thread took, so call
/// it on the window's own thread.
pub fn lock_keys() -> LockKeys {
    #[cfg(windows)]
    return imp::lock_keys();
    #[cfg(not(windows))]
    LockKeys::default()
}

#[cfg(windows)]
mod imp {
    use nim_core::input::LockKeys;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetKeyState, VIRTUAL_KEY, VK_CAPITAL, VK_NUMLOCK, VK_SCROLL,
    };

    pub fn lock_keys() -> LockKeys {
        // The low bit is the toggle; the high one says whether the key is down.
        // SAFETY: a plain call, valid for any virtual key.
        let on = |key: VIRTUAL_KEY| unsafe { GetKeyState(i32::from(key.0)) } & 1 != 0;
        LockKeys {
            caps: on(VK_CAPITAL),
            num: on(VK_NUMLOCK),
            scroll: on(VK_SCROLL),
        }
    }
}
