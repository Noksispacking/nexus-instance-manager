//! User rights held in the Local Security Authority: who may sign in through Remote
//! Desktop, and who is refused.

use std::ffi::c_void;

use windows::Win32::Foundation::{NTSTATUS, STATUS_NO_MORE_ENTRIES, STATUS_OBJECT_NAME_NOT_FOUND};
use windows::Win32::Security::Authentication::Identity::{
    LSA_ENUMERATION_INFORMATION, LSA_HANDLE, LSA_OBJECT_ATTRIBUTES, LSA_UNICODE_STRING,
    LsaAddAccountRights, LsaClose, LsaEnumerateAccountsWithUserRight, LsaFreeMemory,
    LsaNtStatusToWinError, LsaOpenPolicy, LsaRemoveAccountRights, POLICY_CREATE_ACCOUNT,
    POLICY_LOOKUP_NAMES, POLICY_VIEW_LOCAL_INFORMATION,
};
use windows::Win32::Security::{LookupAccountSidW, PSID, SID_NAME_USE};
use windows::core::{PCWSTR, PWSTR};

/// Lets an account sign in through Remote Desktop.
pub const REMOTE_LOGON: &str = "SeRemoteInteractiveLogonRight";
/// Refuses an account sign-in through Remote Desktop; wins over [`REMOTE_LOGON`].
pub const DENY_REMOTE_LOGON: &str = "SeDenyRemoteInteractiveLogonRight";

#[derive(Debug, thiserror::Error)]
pub enum RightsError {
    #[error("there is no Windows account named {0}")]
    NoAccount(String),
    #[error("{call} failed with error {code}")]
    Failed { call: &'static str, code: u32 },
}

/// An account or group that holds a right.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// String SID, such as `S-1-5-32-555`.
    pub sid: String,
    /// `DOMAIN\name`, or the SID when it cannot be looked up.
    pub name: String,
}

struct Policy(LSA_HANDLE);

impl Drop for Policy {
    fn drop(&mut self) {
        unsafe {
            let _ = LsaClose(self.0);
        }
    }
}

fn check(call: &'static str, status: NTSTATUS) -> Result<(), RightsError> {
    if status.0 >= 0 {
        Ok(())
    } else {
        Err(RightsError::Failed {
            call,
            code: unsafe { LsaNtStatusToWinError(status) },
        })
    }
}

fn open_policy(access: i32) -> Result<Policy, RightsError> {
    let attributes = LSA_OBJECT_ATTRIBUTES {
        Length: size_of::<LSA_OBJECT_ATTRIBUTES>() as u32,
        ..Default::default()
    };
    let mut handle = LSA_HANDLE::default();
    check("LsaOpenPolicy", unsafe {
        LsaOpenPolicy(None, &attributes, access as u32, &mut handle)
    })?;
    Ok(Policy(handle))
}

/// An `LSA_UNICODE_STRING` over `text`, which must outlive it and has no trailing NUL.
fn lsa_string(text: &mut [u16]) -> LSA_UNICODE_STRING {
    let bytes = (text.len() * 2) as u16;
    LSA_UNICODE_STRING {
        Length: bytes,
        MaximumLength: bytes,
        Buffer: PWSTR(text.as_mut_ptr()),
    }
}

/// Grants `right` (such as [`REMOTE_LOGON`]) to a local account. Succeeds if it
/// already holds it.
///
/// # Errors
///
/// When the account cannot be looked up or LSA refuses the right (it needs
/// administrator rights).
pub fn grant(account: &str, right: &str) -> Result<(), RightsError> {
    let mut sid =
        crate::sid::of_account(account).ok_or_else(|| RightsError::NoAccount(account.into()))?;
    let policy = open_policy(POLICY_LOOKUP_NAMES | POLICY_CREATE_ACCOUNT)?;
    let mut right_w: Vec<u16> = right.encode_utf16().collect();
    let rights = [lsa_string(&mut right_w)];
    check("LsaAddAccountRights", unsafe {
        LsaAddAccountRights(policy.0, PSID(sid.as_mut_ptr().cast()), &rights)
    })
}

/// Takes every right from a local account, before it is deleted (LSA keeps
/// rights by SID, also after the account is gone). Succeeds if it holds none.
///
/// # Errors
///
/// When the account cannot be looked up or LSA refuses to remove its rights.
pub fn revoke_all(account: &str) -> Result<(), RightsError> {
    let mut sid =
        crate::sid::of_account(account).ok_or_else(|| RightsError::NoAccount(account.into()))?;
    let policy = open_policy(POLICY_LOOKUP_NAMES | POLICY_CREATE_ACCOUNT)?;
    // SAFETY: `sid` is a valid SID buffer that outlives the call.
    let status =
        unsafe { LsaRemoveAccountRights(policy.0, PSID(sid.as_mut_ptr().cast()), 1, None) };
    // "No such object": the account holds no rights.
    if status == STATUS_OBJECT_NAME_NOT_FOUND {
        return Ok(());
    }
    check("LsaRemoveAccountRights", status)
}

/// Every account and group that holds `right`. Empty when none does.
///
/// # Errors
///
/// When LSA cannot be opened or asked for the right's holders.
pub fn holders(right: &str) -> Result<Vec<Holder>, RightsError> {
    let policy = open_policy(POLICY_LOOKUP_NAMES | POLICY_VIEW_LOCAL_INFORMATION)?;
    let mut right_w: Vec<u16> = right.encode_utf16().collect();
    let right = lsa_string(&mut right_w);
    let mut buffer: *mut c_void = std::ptr::null_mut();
    let mut count = 0u32;
    let status = unsafe {
        LsaEnumerateAccountsWithUserRight(policy.0, Some(&right), &mut buffer, &mut count)
    };
    if no_holders(status) {
        if !buffer.is_null() {
            unsafe {
                let _ = LsaFreeMemory(Some(buffer.cast_const()));
            }
        }
        return Ok(Vec::new());
    }
    check("LsaEnumerateAccountsWithUserRight", status)?;
    let entries = unsafe {
        std::slice::from_raw_parts(
            buffer.cast::<LSA_ENUMERATION_INFORMATION>().cast_const(),
            count as usize,
        )
    };
    let holders = entries
        .iter()
        .filter_map(|entry| {
            let sid = unsafe { crate::sid::to_string(entry.Sid) }?;
            let name = unsafe { sid_to_name(entry.Sid) }.unwrap_or_else(|| sid.clone());
            Some(Holder { sid, name })
        })
        .collect();
    unsafe {
        let _ = LsaFreeMemory(Some(buffer.cast_const()));
    }
    Ok(holders)
}

/// Whether `LsaEnumerateAccountsWithUserRight` answered that no one holds the
/// right. Windows answers either "no more entries" (a warning status, so it
/// reads as a failure) or "no such object".
fn no_holders(status: NTSTATUS) -> bool {
    status == STATUS_NO_MORE_ENTRIES || status == STATUS_OBJECT_NAME_NOT_FOUND
}

unsafe fn sid_to_name(sid: PSID) -> Option<String> {
    let mut name = vec![0u16; 256];
    let mut domain = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain_len = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            sid,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    }
    .ok()?;
    let name = String::from_utf16_lossy(&name[..name_len as usize]);
    let domain = String::from_utf16_lossy(&domain[..domain_len as usize]);
    Some(if domain.is_empty() {
        name
    } else {
        format!("{domain}\\{name}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::{STATUS_ACCESS_DENIED, STATUS_SUCCESS};

    #[test]
    fn no_holders_statuses() {
        assert!(no_holders(STATUS_NO_MORE_ENTRIES));
        assert!(no_holders(STATUS_OBJECT_NAME_NOT_FOUND));
        assert!(!no_holders(STATUS_ACCESS_DENIED));
        assert!(!no_holders(STATUS_SUCCESS));
    }

    #[test]
    #[ignore = "reads the PC's LSA policy, which needs administrator rights"]
    fn reads_remote_logon_holders() {
        let denied = holders(DENY_REMOTE_LOGON).expect("deny holders");
        let allowed = holders(REMOTE_LOGON).expect("allow holders");
        println!("{DENY_REMOTE_LOGON}: {denied:?}");
        println!("{REMOTE_LOGON}: {allowed:?}");
    }
}
