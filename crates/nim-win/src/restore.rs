//! Windows System Restore checkpoints.

use std::fmt;

use windows::Win32::System::Restore::{
    BEGIN_SYSTEM_CHANGE, END_SYSTEM_CHANGE, MODIFY_SETTINGS, RESTOREPOINTINFO_EVENT_TYPE,
    RESTOREPOINTINFO_TYPE, RESTOREPOINTINFOW, SRSetRestorePointW, STATEMGRSTATUS,
};
use windows::core::{Error, s, w};

/// Why a checkpoint could not be made.
#[derive(Debug)]
pub struct RestoreError {
    message: String,
}

impl fmt::Display for RestoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RestoreError {}

fn describe(step: &str, error: Error, status: &STATEMGRSTATUS) -> RestoreError {
    // `STATEMGRSTATUS` is packet (1-byte aligned); copy the code out before use.
    let code = status.nStatus.0;
    RestoreError {
        message: format!(
            "System Restore {step} failed: {} (status {code})",
            error.message()
        ),
    }
}

/// Creates a System Restore checkpoint with `description`, of the kind Windows
/// makes when settings change (`MODIFY_SETTINGS`), and returns its sequence
/// number. Windows may keep a recent checkpoint instead of making another one
/// (one per 24 hours by default) and return that one's sequence number; it is
/// then an existing point, not a new one.
///
/// Needs System Protection turned on for the system drive; when it is off the
/// call fails. Callers should treat that as a warning, not as a reason to stop.
///
/// # Errors
///
/// When Windows refuses to begin or end the checkpoint.
pub fn create_restore_point(description: &str) -> Result<i64, RestoreError> {
    let begin = point(BEGIN_SYSTEM_CHANGE, description);
    let mut status = STATEMGRSTATUS::default();
    // SAFETY: `begin` and `status` are valid, properly aligned locals for the
    // duration of the call; the API only reads `begin` and writes `status`.
    if !unsafe { SRSetRestorePointW(&begin, &mut status) }.as_bool() {
        return Err(describe("begin", Error::from_thread(), &status));
    }
    let sequence = status.llSequenceNumber;
    let end = RESTOREPOINTINFOW {
        dwEventType: END_SYSTEM_CHANGE,
        dwRestorePtType: MODIFY_SETTINGS,
        llSequenceNumber: sequence,
        szDescription: [0; 256],
    };
    let mut status = STATEMGRSTATUS::default();
    // SAFETY: as above: both pointers name live, aligned locals and the call
    // only reads the one and writes the other.
    if !unsafe { SRSetRestorePointW(&end, &mut status) }.as_bool() {
        return Err(describe("end", Error::from_thread(), &status));
    }
    Ok(sequence)
}

/// Removes the System Restore checkpoint with sequence number `sequence`
/// (`SRRemoveRestorePoint`), e.g. an older checkpoint of the same kind when a
/// newer one is made.
///
/// # Errors
///
/// When `sequence` is not a valid checkpoint number or Windows refuses to
/// remove it.
pub fn remove_restore_point(sequence: i64) -> Result<(), RestoreError> {
    let Ok(sequence) = u32::try_from(sequence) else {
        return Err(RestoreError {
            message: format!("{sequence} is not a System Restore point number"),
        });
    };
    let remove = remover().map_err(|e| RestoreError {
        message: format!("System Restore is not available: {}", e.message()),
    })?;
    // SAFETY: a plain API call taking a number; it reads and writes no memory
    // of ours.
    let status = unsafe { remove(sequence) };
    if status == 0 {
        Ok(())
    } else {
        Err(RestoreError {
            message: format!(
                "removing System Restore point #{sequence} failed: {}",
                std::io::Error::from_raw_os_error(status as i32)
            ),
        })
    }
}

type Remove = unsafe extern "system" fn(u32) -> u32;

/// `SRRemoveRestorePoint`, looked up when it is needed: Windows Server has no
/// `srclient.dll`, and a program linked to it does not even start there.
fn remover() -> windows::core::Result<Remove> {
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    // SAFETY: loads Windows' own DLL, from System32 only. It is never unloaded,
    // so the function stays valid.
    unsafe {
        let library = LoadLibraryExW(w!("srclient.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
        let found =
            GetProcAddress(library, s!("SRRemoveRestorePoint")).ok_or_else(Error::from_thread)?;
        // SAFETY: the signature is the one Windows documents:
        // DWORD WINAPI SRRemoveRestorePoint(DWORD dwRPNum).
        Ok(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            Remove,
        >(found))
    }
}

fn point(event: RESTOREPOINTINFO_EVENT_TYPE, description: &str) -> RESTOREPOINTINFOW {
    let mut sz_description = [0u16; 256];
    for (slot, ch) in sz_description.iter_mut().zip(description.encode_utf16()) {
        *slot = ch;
    }
    RESTOREPOINTINFOW {
        dwEventType: event,
        dwRestorePtType: MODIFY_SETTINGS,
        llSequenceNumber: 0,
        szDescription: sz_description,
    }
}

// A `RESTOREPOINTINFO_TYPE` is named here so the type is in scope beside the
// constants above; the values themselves come from the API.
const _: RESTOREPOINTINFO_TYPE = MODIFY_SETTINGS;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pc_without_system_restore_gets_an_error() {
        // No restore point has this number; on Windows Server the DLL is missing.
        assert!(remove_restore_point(i64::from(u32::MAX)).is_err());
        assert!(remove_restore_point(-1).is_err());
    }
}
