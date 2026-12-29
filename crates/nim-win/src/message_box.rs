//! Plain dialogs, for what happens before a program has a window of its own (the
//! manager is a windows-subsystem app with no console to print to).

/// Shows a modal error box with `title` and `text`, and waits until it is closed.
#[cfg(windows)]
pub fn show_error(title: &str, text: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    use windows::core::PCWSTR;

    let title = crate::wide(title);
    let text = crate::wide(text);
    unsafe {
        MessageBoxW(
            None,
            PCWSTR(text.as_ptr()),
            PCWSTR(title.as_ptr()),
            MB_OK | MB_ICONERROR,
        );
    }
}

/// Does nothing off Windows.
#[cfg(not(windows))]
pub fn show_error(_title: &str, _text: &str) {}

/// Shows a plain error with `text`, and asks whether to show `details` (the
/// technical cause) too: Yes shows them in a second box, No closes. Waits until
/// both are closed.
#[cfg(windows)]
pub fn show_error_with_details(title: &str, text: &str, details: &str) {
    use windows::Win32::UI::WindowsAndMessaging::{IDYES, MB_ICONERROR, MB_YESNO, MessageBoxW};
    use windows::core::PCWSTR;

    let wide_title = crate::wide(title);
    let question = crate::wide(&format!("{text}\n\nShow the technical details?"));
    let answer = unsafe {
        MessageBoxW(
            None,
            PCWSTR(question.as_ptr()),
            PCWSTR(wide_title.as_ptr()),
            MB_YESNO | MB_ICONERROR,
        )
    };
    if answer == IDYES {
        show_error(&format!("{title}: details"), details);
    }
}

/// Does nothing off Windows.
#[cfg(not(windows))]
pub fn show_error_with_details(_title: &str, _text: &str, _details: &str) {}

/// A message box shown on a thread of its own while the caller waits for something,
/// with OK (hide the box, keep waiting) and Cancel (stop waiting,
/// [`Notice::dismissed`]). The caller takes it away when the wait is over
/// ([`Notice::close`], or dropping it).
#[cfg(windows)]
pub struct Notice {
    thread: Option<std::thread::JoinHandle<()>>,
    /// The box's thread, to find its window by.
    thread_id: std::sync::Arc<std::sync::atomic::AtomicU32>,
    /// Set when the box is gone, closed by the person or by `close`.
    gone: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set when the person pressed Cancel (or closed the box, which is the same).
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// Set by `close`, so that is not taken for the person's answer.
    closing: bool,
}

#[cfg(windows)]
impl Notice {
    /// Shows an information box with `title` and `text`, and OK and Cancel.
    pub fn show(title: &str, text: &str) -> Self {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::WindowsAndMessaging::{
            IDCANCEL, MB_ICONINFORMATION, MB_OKCANCEL, MB_SETFOREGROUND, MessageBoxW,
        };
        use windows::core::PCWSTR;

        let thread_id = Arc::new(AtomicU32::new(0));
        let gone = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (title, text) = (crate::wide(title), crate::wide(text));
        let thread = {
            let (thread_id, gone, cancelled) = (thread_id.clone(), gone.clone(), cancelled.clone());
            std::thread::Builder::new()
                .name("notice".into())
                .spawn(move || {
                    thread_id.store(unsafe { GetCurrentThreadId() }, Ordering::Release);
                    let answer = unsafe {
                        MessageBoxW(
                            None,
                            PCWSTR(text.as_ptr()),
                            PCWSTR(title.as_ptr()),
                            MB_OKCANCEL | MB_ICONINFORMATION | MB_SETFOREGROUND,
                        )
                    };
                    cancelled.store(answer == IDCANCEL, Ordering::Release);
                    gone.store(true, Ordering::Release);
                })
                .ok()
        };
        if thread.is_none() {
            gone.store(true, Ordering::Release);
        }
        Self {
            thread,
            thread_id,
            gone,
            cancelled,
            closing: false,
        }
    }

    /// Whether the person pressed Cancel.
    pub fn dismissed(&self) -> bool {
        !self.closing && self.cancelled.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Takes the box away and waits until it is gone.
    pub fn close(mut self) {
        self.close_now();
    }

    fn close_now(&mut self) {
        use std::sync::atomic::Ordering;
        use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{EnumThreadWindows, PostMessageW, WM_CLOSE};
        use windows::core::BOOL;

        unsafe extern "system" fn close_window(window: HWND, _: LPARAM) -> BOOL {
            let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
            BOOL(1)
        }

        self.closing = true;
        let Some(thread) = self.thread.take() else {
            return;
        };
        // The box may not be up yet: ask until it has gone.
        while !self.gone.load(Ordering::Acquire) {
            let id = self.thread_id.load(Ordering::Acquire);
            if id != 0 {
                unsafe {
                    let _ = EnumThreadWindows(id, Some(close_window), LPARAM(0));
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let _ = thread.join();
    }
}

#[cfg(windows)]
impl Drop for Notice {
    fn drop(&mut self) {
        self.close_now();
    }
}
