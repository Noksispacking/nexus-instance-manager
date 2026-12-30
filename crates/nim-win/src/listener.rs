//! Which accounts may use the PC's Remote Desktop connection (the `RDP-Tcp`
//! listener), for editions of Windows without the Remote Desktop Users group.
//! See `nim_core::listener`.
//!
//! The list is the `Security` value of the listener's registry key, or `DefaultSecurity`
//! beside the listeners while it has none of its own. It is written there, whole:
//! on Windows Home, accounts allowed with `WTSSetListenerSecurityW` were still refused
//! ("CredSSP: access denied"), and allowed this way they sign in at once.
#![deny(clippy::undocumented_unsafe_blocks)]

use std::sync::Mutex;

use nim_core::listener;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertSecurityDescriptorToStringSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, GetSecurityDescriptorLength,
    IsValidSecurityDescriptor, OBJECT_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, SACL_SECURITY_INFORMATION,
};
use windows::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE, REG_BINARY};
use windows::core::PWSTR;

use crate::registry;
use crate::security::SecurityDescriptor;

/// All of a descriptor.
const PARTS: OBJECT_SECURITY_INFORMATION = OBJECT_SECURITY_INFORMATION(
    OWNER_SECURITY_INFORMATION.0
        | GROUP_SECURITY_INFORMATION.0
        | DACL_SECURITY_INFORMATION.0
        | SACL_SECURITY_INFORMATION.0,
);
const WINSTATIONS: &str = r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations";
const LISTENER: &str = "RDP-Tcp";
const OWN: &str = "Security";
const DEFAULT: &str = "DefaultSecurity";

/// One change at a time: each reads the list, and writes all of it back.
static CHANGING: Mutex<()> = Mutex::new(());

#[derive(Debug, thiserror::Error)]
pub enum ListenerError {
    #[error("cannot {step} who may use the Remote Desktop connection: {source}")]
    Win32 {
        step: &'static str,
        source: windows::core::Error,
    },
    #[error("{0}")]
    List(String),
}

fn failed(step: &'static str) -> impl FnOnce(windows::core::Error) -> ListenerError {
    move |source| ListenerError::Win32 { step, source }
}

/// Lets the account `sid` sign in and connect. Returns whether anything changed.
///
/// # Errors
///
/// When the access list cannot be read or changed (it needs administrator rights).
pub fn allow(sid: &str) -> Result<bool, ListenerError> {
    WINDOWS.allow(sid)
}

/// Takes the account `sid` off the access list, also once the account is gone.
/// Returns whether it was on it.
///
/// # Errors
///
/// As [`allow`].
pub fn forget(sid: &str) -> Result<bool, ListenerError> {
    WINDOWS.forget(sid)
}

/// The listener's security descriptor as SDDL.
///
/// # Errors
///
/// As [`allow`].
pub fn access_list() -> Result<String, ListenerError> {
    WINDOWS.read().map(|list| list.current)
}

/// Where the lists are; the tests have a key of their own.
struct Place<'a> {
    base: HKEY,
    key: &'a str,
}

const WINDOWS: Place<'static> = Place {
    base: HKEY_LOCAL_MACHINE,
    key: WINSTATIONS,
};

struct Lists {
    /// The one that counts now.
    current: String,
    default: Option<String>,
}

impl Place<'_> {
    fn allow(&self, sid: &str) -> Result<bool, ListenerError> {
        let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
        let lists = self.read()?;
        let owned = listener::owned(&lists.current, lists.default.as_deref().unwrap_or(""));
        let allowed = listener::allow(&owned, sid)
            .map_err(ListenerError::List)?
            .unwrap_or(owned);
        if allowed == lists.current {
            return Ok(false);
        }
        self.write(&allowed)?;
        Ok(true)
    }

    fn forget(&self, sid: &str) -> Result<bool, ListenerError> {
        let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
        let lists = self.read()?;
        let Some(left) = listener::forget(&lists.current, sid).map_err(ListenerError::List)? else {
            return Ok(false);
        };
        if lists.default.as_ref() == Some(&left) {
            // As it was before the first account.
            registry::delete(self.base, &self.own_key(), OWN).map_err(failed("change"))?;
        } else {
            self.write(&left)?;
        }
        Ok(true)
    }

    fn own_key(&self) -> String {
        format!(r"{}\{LISTENER}", self.key)
    }

    fn read(&self) -> Result<Lists, ListenerError> {
        let value = |key: &str, name| -> Result<Option<String>, ListenerError> {
            registry::read_binary_in(self.base, key, name)
                .map_err(failed("read"))?
                .filter(|bytes| !bytes.is_empty())
                .map(|bytes| to_sddl(&bytes))
                .transpose()
        };
        let default = value(self.key, DEFAULT)?;
        let current = value(&self.own_key(), OWN)?
            .or_else(|| default.clone())
            .ok_or_else(|| {
                ListenerError::List(
                    "Windows has no list of who may use the Remote Desktop connection".into(),
                )
            })?;
        Ok(Lists { current, default })
    }

    fn write(&self, sddl: &str) -> Result<(), ListenerError> {
        let descriptor = SecurityDescriptor::from_sddl(sddl).map_err(failed("write"))?;
        registry::set(
            self.base,
            &self.own_key(),
            OWN,
            REG_BINARY,
            descriptor.as_bytes(),
        )
        .map_err(failed("change"))
    }
}

/// The text of a self-relative security descriptor.
fn to_sddl(bytes: &[u8]) -> Result<String, ListenerError> {
    const HEADER: usize = 20;
    const SELF_RELATIVE: u16 = 0x8000;
    let damaged =
        || ListenerError::List("the list of who may use Remote Desktop is damaged".to_owned());
    if bytes.len() < HEADER || u16::from_le_bytes([bytes[2], bytes[3]]) & SELF_RELATIVE == 0 {
        return Err(damaged());
    }
    // Aligned for a security descriptor, with room for a part that says it is longer.
    let mut buffer = vec![0u64; bytes.len().div_ceil(8) + 8192];
    // SAFETY: `buffer` is larger than `bytes`, and they do not overlap.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer.as_mut_ptr().cast(), bytes.len());
    }
    let descriptor = PSECURITY_DESCRIPTOR(buffer.as_mut_ptr().cast());
    let parts_inside = [4, 8, 12, 16].iter().all(|&at| {
        let offset = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        (offset as usize) < bytes.len()
    });
    // SAFETY: every part starts inside `bytes`, and none is longer than the 64 KiB that
    // `buffer` has after them.
    let valid = parts_inside
        && unsafe {
            IsValidSecurityDescriptor(descriptor).as_bool()
                && GetSecurityDescriptorLength(descriptor) as usize <= bytes.len()
        };
    if !valid {
        return Err(damaged());
    }
    let mut text = PWSTR::null();
    // SAFETY: `descriptor` is valid, as checked; `text` is freed here, once.
    unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            PARTS,
            &mut text,
            None,
        )
        .map_err(failed("read"))?;
        let sddl = String::from_utf16_lossy(text.as_wide());
        LocalFree(Some(HLOCAL(text.0.cast())));
        Ok(sddl)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accounts::{self, test_account::Account};
    use windows::Win32::System::Registry::HKEY_CURRENT_USER;

    const ONE: &str = "S-1-5-21-1-2-3-1001";
    const TWO: &str = "S-1-5-21-1-2-3-1002";

    /// A key like Windows' own, with its default list, for one test.
    struct Scratch(String);

    impl Scratch {
        fn new(name: &str) -> Self {
            let key = format!(r"Software\NIM-{name}-{}", std::process::id());
            let default = SecurityDescriptor::from_sddl(
                "O:SYG:SYD:(A;;0xf03bf;;;SY)(A;;0xf03bf;;;BA)(A;;0x1a1;;;S-1-5-32-555)\
                 S:NO_ACCESS_CONTROL",
            )
            .unwrap();
            registry::set(
                HKEY_CURRENT_USER,
                &key,
                DEFAULT,
                REG_BINARY,
                default.as_bytes(),
            )
            .unwrap();
            Self(key)
        }

        fn place(&self) -> Place<'_> {
            Place {
                base: HKEY_CURRENT_USER,
                key: &self.0,
            }
        }

        fn own(&self) -> Option<Vec<u8>> {
            registry::read_binary_in(HKEY_CURRENT_USER, &self.place().own_key(), OWN).unwrap()
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = registry::delete_tree(HKEY_CURRENT_USER, &self.0);
        }
    }

    #[test]
    fn accounts_are_written_to_the_listener_and_taken_off() {
        let scratch = Scratch::new("listener-list");
        let place = scratch.place();
        let default = place.read().unwrap().current;
        assert!(scratch.own().is_none());

        assert!(place.allow(ONE).unwrap());
        assert!(!place.allow(ONE).unwrap(), "allowed only once");
        assert!(place.allow(TWO).unwrap());
        let list = place.read().unwrap().current;
        println!("{list}");
        assert!(list.starts_with("O:SYG:SY"), "the owner is kept: {list}");
        // As Windows writes them here: it has short names for some groups.
        let before = default.split_once("S:").unwrap().0;
        for part in [before, ONE, TWO] {
            assert!(list.contains(part), "{part}: {list}");
        }

        assert!(place.forget(ONE).unwrap());
        assert!(!place.forget(ONE).unwrap());
        assert!(place.read().unwrap().current.contains(TWO));
        assert!(place.forget(TWO).unwrap());
        assert_eq!(place.read().unwrap().current, default);
        assert!(scratch.own().is_none(), "back to Windows' default");
    }

    #[test]
    fn a_list_without_an_owner_is_repaired() {
        let scratch = Scratch::new("listener-owner");
        let place = scratch.place();
        // The account is on it already, but Windows refuses everyone by it.
        place
            .write(&format!("D:(A;;0xf03bf;;;SY)(A;;0x1a1;;;{ONE})"))
            .unwrap();
        assert!(place.allow(ONE).unwrap());
        assert!(place.read().unwrap().current.starts_with("O:SYG:SY"));
        assert!(!place.allow(ONE).unwrap());
    }

    #[test]
    fn a_damaged_list_is_refused_and_left() {
        let scratch = Scratch::new("listener-damaged");
        let place = scratch.place();
        for bytes in [&[1u8, 2, 3][..], &[0xff; 40]] {
            registry::set(HKEY_CURRENT_USER, &place.own_key(), OWN, REG_BINARY, bytes).unwrap();
            assert!(place.allow(ONE).is_err());
            assert_eq!(scratch.own().as_deref(), Some(bytes));
        }
    }

    /// What an instance's account gets on Windows Home, on a real account:
    /// `cargo test -p nim-win windows_home -- --ignored`.
    #[test]
    #[ignore = "makes a Windows account and changes who may use Remote Desktop; run elevated"]
    fn windows_home_accounts_are_allowed_by_themselves() {
        let account = Account::new("nim-listener");
        let sid = accounts::sid(account.0).unwrap();
        let before = access_list().unwrap();
        println!("before: {before}");
        assert!(allow(&sid).unwrap());
        let allowed = access_list().unwrap();
        println!("allowed: {allowed}");
        assert!(allowed.contains(&sid));
        assert!(!allow(&sid).unwrap(), "allowed only once");
        // As when an instance is removed: its account goes first.
        drop(account);
        assert!(forget(&sid).unwrap());
        assert_eq!(access_list().unwrap(), before, "all else is as it was");
        assert!(!forget(&sid).unwrap());
    }
}
