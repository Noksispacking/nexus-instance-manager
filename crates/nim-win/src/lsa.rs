//! LSA private data ("secrets"): `LsaStorePrivateData` and
//! `LsaRetrievePrivateData`. Used for Winlogon's automatic-logon password
//! (`DefaultPassword`), which Windows reads before the registry's plaintext
//! `DefaultPassword` value.

use std::ffi::c_void;

use windows::Win32::Foundation::{NTSTATUS, STATUS_OBJECT_NAME_NOT_FOUND};
use windows::Win32::Security::Authentication::Identity::{
    LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING, LsaClose, LsaFreeMemory,
    LsaNtStatusToWinError, LsaOpenPolicy, LsaRetrievePrivateData, LsaStorePrivateData,
    POLICY_CREATE_SECRET, POLICY_GET_PRIVATE_INFORMATION,
};
use windows::core::PWSTR;

#[derive(Debug, thiserror::Error)]
pub enum LsaError {
    #[error("{call} failed with error {code}")]
    Failed { call: &'static str, code: u32 },
    #[error(transparent)]
    Win32(#[from] windows::core::Error),
}

struct Policy(LSA_HANDLE);

impl Drop for Policy {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by `LsaOpenPolicy` and is closed once.
        unsafe {
            let _ = LsaClose(self.0);
        }
    }
}

fn check(call: &'static str, status: NTSTATUS) -> Result<(), LsaError> {
    if status.0 >= 0 {
        Ok(())
    } else {
        Err(LsaError::Failed {
            call,
            code: unsafe { LsaNtStatusToWinError(status) },
        })
    }
}

fn open_policy(access: u32) -> Result<Policy, LsaError> {
    let attributes = LSA_OBJECT_ATTRIBUTES {
        Length: size_of::<LSA_OBJECT_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    let mut handle = LSA_HANDLE::default();
    // SAFETY: no system name; `attributes` and `handle` are valid locals for
    // the call, which only writes the handle.
    check("LsaOpenPolicy", unsafe {
        LsaOpenPolicy(None, &attributes, access, &mut handle)
    })?;
    Ok(Policy(handle))
}

/// `utf16` (which must have a trailing NUL if it is text) as an
/// `LSA_UNICODE_STRING`: the length leaves the NUL out.
fn lsa_text(utf16: &[u16]) -> LSA_UNICODE_STRING {
    let used = utf16.iter().position(|&c| c == 0).unwrap_or(utf16.len());
    LSA_UNICODE_STRING {
        Length: (used * 2) as u16,
        MaximumLength: (utf16.len() * 2) as u16,
        Buffer: PWSTR(utf16.as_ptr() as *mut u16),
    }
}

fn name_string(name: &str) -> Vec<u16> {
    let mut utf16: Vec<u16> = name.encode_utf16().collect();
    utf16.push(0);
    utf16
}

/// Stores `value` as the LSA secret `name`, replacing one that is there.
///
/// # Errors
///
/// When LSA cannot be opened or refuses the secret (it needs administrator or
/// SYSTEM rights).
pub fn store_secret(name: &str, value: &str) -> Result<(), LsaError> {
    let policy = open_policy((POLICY_CREATE_SECRET | POLICY_GET_PRIVATE_INFORMATION) as u32)?;
    let key = name_string(name);
    let key = lsa_text(&key);
    let mut buffer: Vec<u16> = value.encode_utf16().collect();
    buffer.push(0);
    let data = lsa_text(&buffer);
    // SAFETY: both strings point to live buffers that outlive the call, and
    // `data` has its trailing NUL (MaximumLength counts it).
    check("LsaStorePrivateData", unsafe {
        LsaStorePrivateData(policy.0, &key, Some(&data))
    })
}

/// Removes the LSA secret `name`. Succeeds if it is already gone.
///
/// # Errors
///
/// When LSA cannot be opened or refuses the change.
pub fn delete_secret(name: &str) -> Result<(), LsaError> {
    let policy = open_policy((POLICY_CREATE_SECRET | POLICY_GET_PRIVATE_INFORMATION) as u32)?;
    let key = name_string(name);
    let key = lsa_text(&key);
    // SAFETY: the name is a live local; `None` data clears the secret.
    let status = unsafe { LsaStorePrivateData(policy.0, &key, None) };
    if status == STATUS_OBJECT_NAME_NOT_FOUND {
        return Ok(());
    }
    check("LsaStorePrivateData", status)
}

/// The text of the LSA secret `name`, or `None` when it does not exist.
///
/// # Errors
///
/// When LSA cannot be opened or refuses to read the secret.
pub fn read_secret(name: &str) -> Result<Option<String>, LsaError> {
    // Reading only: no right to create or change secrets is asked for.
    let policy = open_policy(POLICY_GET_PRIVATE_INFORMATION as u32)?;
    let key = name_string(name);
    let key = lsa_text(&key);
    let mut buffer: *mut LSA_UNICODE_STRING = std::ptr::null_mut();
    // SAFETY: the name is a live local; LSA writes a pointer to its own
    // allocation into `buffer`.
    let status = unsafe { LsaRetrievePrivateData(policy.0, &key, &mut buffer) };
    if status == STATUS_OBJECT_NAME_NOT_FOUND {
        return Ok(None);
    }
    check("LsaRetrievePrivateData", status)?;
    if buffer.is_null() {
        return Ok(None);
    }
    // SAFETY: LSA allocated the structure and the text in one block that must
    // be freed with `LsaFreeMemory`; the text is copied out before freeing.
    let text = unsafe {
        let data = &*buffer;
        let utf16: &[u16] = if data.Buffer.is_null() {
            &[]
        } else {
            std::slice::from_raw_parts(data.Buffer.0, usize::from(data.Length) / 2)
        };
        let text = String::from_utf16_lossy(utf16);
        let _ = LsaFreeMemory(Some(buffer.cast::<c_void>().cast_const()));
        text
    };
    Ok(Some(text.trim_end_matches('\0').to_owned()))
}
