//! Media Foundation's start-up, shared by everything that decodes or lists
//! transforms with it.

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

/// Media Foundation started: shut down (once per start, as Media Foundation
/// counts them) when dropped. Hold it in a struct after what it made, so
/// those are released first.
///
/// The thread that starts it joins the multithreaded COM apartment and stays
/// in it: what is made may be used and dropped on other threads, so there is
/// no one thread to leave it on. A thread already in a single-threaded
/// apartment stays there, and the calls that need the other report it.
#[derive(Debug)]
pub(crate) struct Runtime(());

impl Runtime {
    pub(crate) fn start() -> Result<Self, String> {
        // SAFETY: plain calls; each successful start is matched by `drop`.
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            MFStartup(MF_VERSION, MFSTARTUP_LITE)
                .map_err(|e| format!("Media Foundation is not available: {e}"))?;
        }
        Ok(Self(()))
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        // SAFETY: matches the start in `start`.
        unsafe {
            let _ = MFShutdown();
        }
    }
}
