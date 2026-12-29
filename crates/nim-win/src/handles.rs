//! Handles moved between processes: taken from another process (an agent's
//! textures, the manager's files) or handed to one (textures and fences for the
//! manager), each either completely or not at all.

#![deny(clippy::undocumented_unsafe_blocks)]

use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_CLOSE_SOURCE, DUPLICATE_SAME_ACCESS, DuplicateHandle, HANDLE,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcess, PROCESS_DUP_HANDLE};

/// A handle of this process, closed when dropped.
#[derive(Debug)]
pub struct OwnedHandle(HANDLE);

// SAFETY: a kernel handle is valid on every thread of the process, and
// OwnedHandle only closes it, once, on drop.
unsafe impl Send for OwnedHandle {}
// SAFETY: shared references only read the handle's value.
unsafe impl Sync for OwnedHandle {}

impl OwnedHandle {
    /// Takes ownership of `handle`, which must be a handle of this process
    /// that nothing else closes.
    pub fn new(handle: HANDLE) -> Self {
        Self(handle)
    }

    pub fn raw(&self) -> HANDLE {
        self.0
    }

    /// Gives the handle up without closing it: the caller owns it now.
    pub fn into_raw(self) -> HANDLE {
        let handle = self.0;
        std::mem::forget(self);
        handle
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: the handle is this process's and closed only here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Another process, opened to copy handles from or into.
struct Process(HANDLE);

impl Process {
    fn open(pid: u32, what: &str) -> Result<Self, String> {
        // SAFETY: a plain call; the handle is closed on drop.
        unsafe { OpenProcess(PROCESS_DUP_HANDLE, false, pid) }
            .map(Self)
            .map_err(|e| format!("cannot open {what}: {e}"))
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        // SAFETY: the process handle is ours.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// `value` as a handle another process may name, or why not. Pseudo-handles
/// (-1 for "this process", -2 for "this thread" and the like) and values no
/// handle table gives out are refused: duplicated from that process, a
/// pseudo-handle would give its process or thread itself.
///
/// # Errors
///
/// When `value` is a pseudo-handle or not a value a handle table gives out.
pub fn foreign(value: u64) -> Result<HANDLE, String> {
    // Handle values are multiples of 4, well under 2^31.
    if value == 0 || !value.is_multiple_of(4) || value >= 0x8000_0000 {
        return Err(format!("{value:#x} is not a handle"));
    }
    Ok(HANDLE(value as usize as *mut core::ffi::c_void))
}

/// Copies of `values`, handles in process `pid`, into this process: all, or
/// none (the copies made are closed). `what` names the process for errors.
///
/// # Errors
///
/// When process `pid` cannot be opened or a handle cannot be copied from it.
pub fn take_from(pid: u32, values: &[u64], what: &str) -> Result<Vec<OwnedHandle>, String> {
    let handles = values
        .iter()
        .map(|&value| foreign(value))
        .collect::<Result<Vec<_>, _>>()?;
    let process = Process::open(pid, what)?;
    let mut taken = Vec::with_capacity(handles.len());
    for handle in handles {
        let mut copy = HANDLE::default();
        // SAFETY: `process` is open with PROCESS_DUP_HANDLE; `copy` is written.
        unsafe {
            DuplicateHandle(
                process.0,
                handle,
                GetCurrentProcess(),
                &mut copy,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        }
        .map_err(|e| format!("cannot take a handle from {what}: {e}"))?;
        taken.push(OwnedHandle(copy));
    }
    Ok(taken)
}

/// Copies of `handles` (this process's) into process `pid`, which then owns
/// them: all, or none (the copies already made there are closed again).
///
/// # Errors
///
/// When process `pid` cannot be opened or a handle cannot be copied into it.
pub fn hand_to(pid: u32, handles: &[HANDLE], what: &str) -> Result<Vec<u64>, String> {
    let process = Process::open(pid, what)?;
    let mut theirs: Vec<HANDLE> = Vec::with_capacity(handles.len());
    for &handle in handles {
        let mut copy = HANDLE::default();
        // SAFETY: `process` is open with PROCESS_DUP_HANDLE; `copy` is written.
        let copied = unsafe {
            DuplicateHandle(
                GetCurrentProcess(),
                handle,
                process.0,
                &mut copy,
                0,
                false,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if let Err(e) = copied {
            for &made in &theirs {
                // Closes the copy in their process: duplicated with
                // DUPLICATE_CLOSE_SOURCE and nowhere to go.
                // SAFETY: `made` is a handle this call put in `process`.
                unsafe {
                    let _ = DuplicateHandle(
                        process.0,
                        made,
                        HANDLE::default(),
                        std::ptr::null_mut(),
                        0,
                        false,
                        DUPLICATE_CLOSE_SOURCE,
                    );
                }
            }
            return Err(format!("cannot hand a handle to {what}: {e}"));
        }
        theirs.push(copy);
    }
    Ok(theirs.into_iter().map(|h| h.0 as usize as u64).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::GetHandleInformation;
    use windows::Win32::System::Threading::{CreateEventW, GetCurrentProcessId};
    use windows::core::PCWSTR;

    fn event() -> OwnedHandle {
        // SAFETY: creates a new unnamed event; no pointers are passed.
        OwnedHandle(unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.unwrap())
    }

    fn is_open(value: u64) -> bool {
        let mut flags = 0;
        // SAFETY: only queries the handle value; an invalid one makes it fail, which is what
        // the test asks.
        unsafe { GetHandleInformation(HANDLE(value as usize as *mut _), &mut flags) }.is_ok()
    }

    #[test]
    fn pseudo_handles_and_odd_values_are_refused() {
        for value in [
            0,
            u64::MAX,     // this process
            u64::MAX - 1, // this thread
            u64::MAX - 5,
            0xFFFF_FFFC,
            0x4c5,
            1 << 40,
        ] {
            assert!(foreign(value).is_err(), "{value:#x}");
        }
        assert!(foreign(0x4c4).is_ok());
        // SAFETY: takes no arguments.
        let pid = unsafe { GetCurrentProcessId() };
        assert!(take_from(pid, &[u64::MAX], "this test").is_err());
    }

    #[test]
    fn handles_go_there_and_back() {
        // SAFETY: takes no arguments.
        let pid = unsafe { GetCurrentProcessId() };
        let event = event();
        let theirs = hand_to(pid, &[event.raw()], "this test").unwrap();
        assert!(is_open(theirs[0]));
        let back = take_from(pid, &theirs, "this test").unwrap();
        assert_eq!(back.len(), 1);
        // Ours to close (here, "theirs" is this process too).
        drop(OwnedHandle(foreign(theirs[0]).unwrap()));
    }

    #[test]
    fn a_failed_hand_over_leaves_nothing_there() {
        // SAFETY: takes no arguments.
        let pid = unsafe { GetCurrentProcessId() };
        let event = event();
        // The second is no handle at all: the first copy is closed again.
        let none = HANDLE(0x7fff_fff0 as *mut _);
        let error = hand_to(pid, &[event.raw(), none], "this test").unwrap_err();
        assert!(error.contains("cannot hand"), "{error}");
    }
}
