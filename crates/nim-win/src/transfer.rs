//! Moving files and clipboard contents between the PC and instances.
//!
//! Files another process opened are taken over by handle: the service reads files
//! the manager's user offers without opening any path itself, so it can read
//! nothing that user could not.

#![deny(clippy::undocumented_unsafe_blocks)]

use std::fs::File;
use std::os::windows::io::FromRawHandle;

use windows::Win32::Storage::FileSystem::{FILE_TYPE_DISK, GetFileType};

/// Copies of `handles`, open in process `pid`, each of a file on disk.
///
/// # Errors
///
/// When a handle cannot be copied from process `pid`, or one is not of a file on disk.
pub fn files_from_process(pid: u32, handles: &[u64]) -> Result<Vec<File>, String> {
    let taken = crate::handles::take_from(pid, handles, "the manager's process")?;
    // All checked before any becomes a `File`: on an error the rest close.
    for handle in &taken {
        // SAFETY: a plain query of a handle this process owns.
        if unsafe { GetFileType(handle.raw()) } != FILE_TYPE_DISK {
            return Err("a handle offered is not a file".into());
        }
    }
    Ok(taken
        .into_iter()
        // SAFETY: each is a file handle this process owns, given to the `File`.
        .map(|handle| unsafe { File::from_raw_handle(handle.into_raw().0) })
        .collect())
}

#[link(name = "user32")]
unsafe extern "system" {
    fn GetClipboardSequenceNumber() -> u32;
}

/// A number that changes whenever anything is put on this session's clipboard.
pub fn clipboard_sequence() -> u32 {
    // SAFETY: takes no arguments and touches no memory of ours.
    unsafe { GetClipboardSequenceNumber() }
}

/// Puts `data`, a device-independent bitmap in clipboard format `format`
/// (`CF_DIB` or `CF_DIBV5`), on this session's clipboard in place of what it
/// held; Windows offers it in the other bitmap formats too.
///
/// # Errors
///
/// When the clipboard cannot be opened (another program holds it) or the bitmap cannot
/// be put on it.
pub fn set_clipboard_bitmap(format: u32, data: &[u8]) -> Result<(), String> {
    use std::time::Duration;

    use windows::Win32::Foundation::{GlobalFree, HANDLE};
    use windows::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
    };
    use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};

    /// Another program may hold the clipboard open for a moment.
    const TRIES: u32 = 10;
    const RETRY_AFTER: Duration = Duration::from_millis(20);

    // SAFETY: the memory is ours from GlobalAlloc until SetClipboardData takes it; `data.len()`
    // bytes are copied into a block of that size while it is locked, and every path that does
    // not hand it over frees it.
    unsafe {
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len())
            .map_err(|e| format!("cannot allocate {} bytes: {e}", data.len()))?;
        let at = GlobalLock(memory);
        if at.is_null() {
            let _ = GlobalFree(Some(memory));
            return Err("cannot lock the picture's memory".into());
        }
        std::ptr::copy_nonoverlapping(data.as_ptr(), at.cast::<u8>(), data.len());
        // Fails "successfully" when the lock count reaches zero.
        let _ = GlobalUnlock(memory);
        let mut opened = OpenClipboard(None);
        for _ in 1..TRIES {
            if opened.is_ok() {
                break;
            }
            std::thread::sleep(RETRY_AFTER);
            opened = OpenClipboard(None);
        }
        if let Err(e) = opened {
            let _ = GlobalFree(Some(memory));
            return Err(format!("cannot open the clipboard: {e}"));
        }
        let result = EmptyClipboard()
            .and_then(|()| SetClipboardData(format, Some(HANDLE(memory.0))))
            .map(|_| ())
            .map_err(|e| format!("cannot put the picture on the clipboard: {e}"));
        if result.is_err() {
            // The clipboard owns the memory only once it took it.
            let _ = GlobalFree(Some(memory));
        }
        let _ = CloseClipboard();
        result
    }
}
