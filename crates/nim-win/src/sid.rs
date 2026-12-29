//! Security identifiers: looked up by account name, and written as strings
//! (`S-1-5-21-...`).

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{ConvertSidToStringSidW, ConvertStringSidToSidW};
use windows::Win32::Security::{LookupAccountNameW, LookupAccountSidW, PSID, SID_NAME_USE};
use windows::core::{PCWSTR, PWSTR};

use crate::wide;

/// The SID of account `name` as bytes, or `None` if there is no such account.
pub fn of_account(name: &str) -> Option<Vec<u8>> {
    let name_w = wide(name);
    let mut sid_len = 0u32;
    let mut domain_len = 0u32;
    let mut kind = SID_NAME_USE::default();
    // SAFETY: a size probe: no buffers are passed.
    let probe = unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_w.as_ptr()),
            None,
            &mut sid_len,
            None,
            &mut domain_len,
            &mut kind,
        )
    };
    match probe {
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        _ => return None,
    }
    let mut sid = vec![0u8; sid_len as usize];
    let mut domain = vec![0u16; domain_len as usize];
    // SAFETY: the buffers are of the sizes the probe asked for.
    unsafe {
        LookupAccountNameW(
            PCWSTR::null(),
            PCWSTR(name_w.as_ptr()),
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    }
    .ok()?;
    Some(sid)
}

/// `sid` as a string, such as `S-1-5-21-...-1001`.
///
/// # Safety
/// `sid` must point to a valid SID.
pub unsafe fn to_string(sid: PSID) -> Option<String> {
    let mut text = PWSTR::null();
    // SAFETY: `sid` is valid (the caller's promise); `text` is freed here.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text).ok()?;
        let value = String::from_utf16_lossy(text.as_wide());
        LocalFree(Some(HLOCAL(text.0.cast())));
        Some(value)
    }
}

/// The name, without its domain, of the account whose SID is `sid`
/// (`S-1-5-21-...-1001`); `None` if Windows knows no such account.
pub fn account_name(sid: &str) -> Option<String> {
    let text = wide(sid);
    let mut parsed = PSID::default();
    // SAFETY: `text` is NUL-terminated; `parsed` is freed below.
    unsafe { ConvertStringSidToSidW(PCWSTR(text.as_ptr()), &mut parsed) }.ok()?;
    // An account's or a domain's name has at most 256 characters.
    let mut name = [0u16; 257];
    let mut domain = [0u16; 257];
    let (mut name_len, mut domain_len) = (257u32, 257u32);
    let mut kind = SID_NAME_USE::default();
    // SAFETY: `parsed` is a valid SID, and each buffer is as long as its length says.
    let found = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            parsed,
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    };
    // SAFETY: allocated by ConvertStringSidToSidW, and freed only here.
    unsafe {
        LocalFree(Some(HLOCAL(parsed.0)));
    }
    found.ok()?;
    Some(String::from_utf16_lossy(name.get(..name_len as usize)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_is_found_and_written() {
        let mut sid = of_account("SYSTEM").expect("SYSTEM");
        let text = unsafe { to_string(PSID(sid.as_mut_ptr().cast())) };
        assert_eq!(text.as_deref(), Some("S-1-5-18"));
        assert!(of_account("no-such-account-nim-test").is_none());
        let name = account_name("S-1-5-18").expect("SYSTEM's name");
        assert_eq!(of_account(&name), of_account("SYSTEM"));
        assert!(account_name("S-1-5-21-1-2-3-4").is_none());
        assert!(account_name("nonsense").is_none());
    }
}
