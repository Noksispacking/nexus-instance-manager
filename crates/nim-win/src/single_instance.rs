//! One process per session, enforced with a named mutex.

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE,
};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, IsIconic, IsWindowVisible, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::PCWSTR;

use crate::wide;

/// Held for the life of the process.
pub struct InstanceLock(HANDLE);

// The handle is only closed on drop.
unsafe impl Send for InstanceLock {}

impl Drop for InstanceLock {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Claims `name` in this session's namespace. Returns `None` if another process
/// already holds it (including one running elevated).
///
/// # Errors
///
/// When the mutex cannot be created for another reason than that it exists.
pub fn acquire(name: &str) -> windows::core::Result<Option<InstanceLock>> {
    let name = wide(&format!("Local\\{name}"));
    match unsafe { CreateMutexW(None, true, PCWSTR(name.as_ptr())) } {
        Ok(handle) => {
            if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
                unsafe {
                    let _ = CloseHandle(handle);
                }
                Ok(None)
            } else {
                Ok(Some(InstanceLock(handle)))
            }
        }
        Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => Ok(None),
        Err(e) => Err(e),
    }
}

/// Restores and activates the top-level window with this exact title, if any.
pub fn focus_window(title: &str) -> bool {
    let title = wide(title);
    let Ok(window) = (unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }) else {
        return false;
    };
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        SetForegroundWindow(window).as_bool()
    }
}

/// Whether a top-level window with this exact title is on screen, or minimised.
pub fn window_shown(title: &str) -> bool {
    let title = wide(title);
    unsafe {
        FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr()))
            .is_ok_and(|window| IsWindowVisible(window).as_bool())
    }
}
