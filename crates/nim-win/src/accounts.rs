//! Local Windows accounts for instances.

use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_NONE_MAPPED};
use windows::Win32::NetworkManagement::NetManagement::{
    LOCALGROUP_MEMBERS_INFO_3, NERR_Success, NERR_UserExists, NERR_UserNotFound, NetApiBufferFree,
    NetLocalGroupAddMembers, NetUserAdd, NetUserChangePassword, NetUserDel, NetUserGetInfo,
    NetUserSetInfo, UF_DONT_EXPIRE_PASSWD, UF_PASSWD_CANT_CHANGE, UF_SCRIPT, USER_ACCOUNT_FLAGS,
    USER_INFO_1, USER_INFO_1003, USER_INFO_1008, USER_PRIV_USER,
};
use windows::Win32::Security::{
    CreateWellKnownSid, LookupAccountSidW, PSID, SID_NAME_USE, WELL_KNOWN_SID_TYPE,
    WinBuiltinRemoteDesktopUsersSid,
};
use windows::Win32::UI::Shell::DeleteProfileW;
use windows::core::{PCWSTR, PWSTR};
use zeroize::Zeroizing;

use crate::{registry, wide};

const SUCCESS: u32 = NERR_Success;
const USER_EXISTS: u32 = NERR_UserExists;
const USER_NOT_FOUND: u32 = NERR_UserNotFound;
/// `ERROR_MEMBER_IN_ALIAS`: the account is already in the group.
const ERROR_MEMBER_IN_ALIAS: u32 = 1378;
/// `NERR_PasswordTooShort`: the password does not meet the password policy.
const NERR_PASSWORD_TOO_SHORT: u32 = 2245;

#[derive(Debug, thiserror::Error)]
pub enum AccountError {
    #[error("a Windows account named {0} already exists")]
    Exists(String),
    #[error(
        "the password does not meet this PC's {}",
        nim_core::instance::PASSWORD_POLICY
    )]
    PasswordPolicy,
    #[error("{call} failed with error {code}")]
    Failed { call: &'static str, code: u32 },
    #[error(transparent)]
    Win32(#[from] windows::core::Error),
}

/// Creates a standard local account whose password never expires and cannot be
/// changed by the account itself.
///
/// # Errors
///
/// When Windows refuses to create the account, for example because it exists already or
/// the process is not an administrator.
pub fn create(name: &str, password: &str, comment: &str) -> Result<(), AccountError> {
    let mut name_w = wide(name);
    let mut password_w = wide(password);
    let mut comment_w = wide(comment);
    let info = USER_INFO_1 {
        usri1_name: PWSTR(name_w.as_mut_ptr()),
        usri1_password: PWSTR(password_w.as_mut_ptr()),
        usri1_password_age: 0,
        usri1_priv: USER_PRIV_USER,
        usri1_home_dir: PWSTR::null(),
        usri1_comment: PWSTR(comment_w.as_mut_ptr()),
        usri1_flags: UF_SCRIPT | UF_DONT_EXPIRE_PASSWD | UF_PASSWD_CANT_CHANGE,
        usri1_script_path: PWSTR::null(),
    };
    let status = unsafe {
        NetUserAdd(
            PCWSTR::null(),
            1,
            (&info as *const USER_INFO_1).cast(),
            None,
        )
    };
    password_w.fill(0);
    match status {
        SUCCESS => Ok(()),
        USER_EXISTS => Err(AccountError::Exists(name.into())),
        NERR_PASSWORD_TOO_SHORT => Err(AccountError::PasswordPolicy),
        code => Err(AccountError::Failed {
            call: "NetUserAdd",
            code,
        }),
    }
}

/// Changes the account's password from `old` to `new`, as the account's own user
/// would: Windows keeps what the account has encrypted with its password (DPAPI:
/// Roblox's saved sign-in, browser passwords) readable. Accounts made by
/// [`create`] may not change their password, so that is allowed for the call.
///
/// # Errors
///
/// When `old` is not the account's password, or Windows refuses `new` or the change.
pub fn change_password(name: &str, old: &str, new: &str) -> Result<(), AccountError> {
    let flags = flags(name)?;
    let locked = flags.contains(UF_PASSWD_CANT_CHANGE);
    if locked {
        set_flags(name, flags & !UF_PASSWD_CANT_CHANGE)?;
    }
    // This PC by name: without one, Windows looks the account up in the domain
    // of a PC that is in one.
    let server = std::env::var("COMPUTERNAME")
        .ok()
        .map(|pc| wide(&format!(r"\\{pc}")));
    let server = server
        .as_ref()
        .map_or(PCWSTR::null(), |s| PCWSTR(s.as_ptr()));
    let name_w = wide(name);
    let old_w = Zeroizing::new(wide(old));
    let new_w = Zeroizing::new(wide(new));
    // SAFETY: every string is NUL-terminated and outlives the call.
    let status = unsafe {
        NetUserChangePassword(
            server,
            PCWSTR(name_w.as_ptr()),
            PCWSTR(old_w.as_ptr()),
            PCWSTR(new_w.as_ptr()),
        )
    };
    if locked {
        // Whatever came of the change. A flag not put back does not undo it, and
        // only lets the account change its own password.
        let _ = set_flags(name, flags);
    }
    password_status("NetUserChangePassword", status)
}

/// Sets the account's password without the old one, as an administrator's reset
/// does. What the account has encrypted with its password (DPAPI) can no longer
/// be opened: for when [`change_password`] cannot be used.
///
/// # Errors
///
/// When Windows refuses the password or the change.
pub fn reset_password(name: &str, new: &str) -> Result<(), AccountError> {
    let name_w = wide(name);
    let mut new_w = Zeroizing::new(wide(new));
    let info = USER_INFO_1003 {
        usri1003_password: PWSTR(new_w.as_mut_ptr()),
    };
    // SAFETY: level 1003 takes a `USER_INFO_1003`; its string outlives the call.
    let status = unsafe {
        NetUserSetInfo(
            PCWSTR::null(),
            PCWSTR(name_w.as_ptr()),
            1003,
            (&raw const info).cast(),
            None,
        )
    };
    password_status("NetUserSetInfo", status)
}

fn password_status(call: &'static str, status: u32) -> Result<(), AccountError> {
    match status {
        SUCCESS => Ok(()),
        NERR_PASSWORD_TOO_SHORT => Err(AccountError::PasswordPolicy),
        code => Err(AccountError::Failed { call, code }),
    }
}

/// The account's flags (`UF_*`).
fn flags(name: &str) -> Result<USER_ACCOUNT_FLAGS, AccountError> {
    let name_w = wide(name);
    let mut buffer = std::ptr::null_mut();
    // SAFETY: Windows allocates `buffer`, a `USER_INFO_1` at level 1, on success.
    let status = unsafe { NetUserGetInfo(PCWSTR::null(), PCWSTR(name_w.as_ptr()), 1, &mut buffer) };
    if status != SUCCESS || buffer.is_null() {
        return Err(AccountError::Failed {
            call: "NetUserGetInfo",
            code: status,
        });
    }
    // SAFETY: as above; read before it is freed, once.
    unsafe {
        let flags = (*buffer.cast::<USER_INFO_1>()).usri1_flags;
        NetApiBufferFree(Some(buffer.cast_const().cast()));
        Ok(flags)
    }
}

fn set_flags(name: &str, flags: USER_ACCOUNT_FLAGS) -> Result<(), AccountError> {
    let name_w = wide(name);
    let info = USER_INFO_1008 {
        usri1008_flags: flags,
    };
    // SAFETY: level 1008 takes a `USER_INFO_1008`.
    let status = unsafe {
        NetUserSetInfo(
            PCWSTR::null(),
            PCWSTR(name_w.as_ptr()),
            1008,
            (&raw const info).cast(),
            None,
        )
    };
    match status {
        SUCCESS => Ok(()),
        code => Err(AccountError::Failed {
            call: "NetUserSetInfo",
            code,
        }),
    }
}

/// Whether an account could be added to a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Membership {
    /// It is in the group now.
    Member,
    /// This edition of Windows does not have the group.
    NoGroup,
}

/// Adds the account to the built-in Remote Desktop Users group, whatever its
/// localised name. Windows Home does not have it.
///
/// # Errors
///
/// When the group's name cannot be looked up, for any reason but that there is no such
/// group, or Windows refuses the membership.
pub fn join_remote_desktop_users(name: &str) -> Result<Membership, AccountError> {
    join(name, WinBuiltinRemoteDesktopUsersSid)
}

fn join(name: &str, group: WELL_KNOWN_SID_TYPE) -> Result<Membership, AccountError> {
    let Some(group) = group_name(group)? else {
        return Ok(Membership::NoGroup);
    };
    let group = wide(&group);
    let mut member = wide(name);
    let info = LOCALGROUP_MEMBERS_INFO_3 {
        lgrmi3_domainandname: PWSTR(member.as_mut_ptr()),
    };
    let status = unsafe {
        NetLocalGroupAddMembers(
            PCWSTR::null(),
            PCWSTR(group.as_ptr()),
            3,
            (&info as *const LOCALGROUP_MEMBERS_INFO_3).cast(),
            1,
        )
    };
    match status {
        SUCCESS | ERROR_MEMBER_IN_ALIAS => Ok(Membership::Member),
        code => Err(AccountError::Failed {
            call: "NetLocalGroupAddMembers",
            code,
        }),
    }
}

/// Deletes the account. Succeeds if it does not exist.
///
/// # Errors
///
/// When Windows refuses to delete an account that exists.
pub fn delete(name: &str) -> Result<(), AccountError> {
    let name_w = wide(name);
    match unsafe { NetUserDel(PCWSTR::null(), PCWSTR(name_w.as_ptr())) } {
        SUCCESS | USER_NOT_FOUND => Ok(()),
        code => Err(AccountError::Failed {
            call: "NetUserDel",
            code,
        }),
    }
}

const SIGN_IN_LIST: &str =
    r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon\SpecialAccounts\UserList";

/// Hides the account from the sign-in and user-switching screens. Remote Desktop
/// sign-in is unaffected.
///
/// # Errors
///
/// When the registry value cannot be written (it needs administrator rights).
pub fn hide_from_sign_in(name: &str) -> windows::core::Result<()> {
    registry::write_dword(SIGN_IN_LIST, name, 0)
}

/// Undoes [`hide_from_sign_in`]. Succeeds if the entry does not exist.
///
/// # Errors
///
/// When the registry value exists but cannot be deleted.
pub fn show_on_sign_in(name: &str) -> windows::core::Result<()> {
    registry::delete_value(SIGN_IN_LIST, name)
}

/// String SID of a local account, or `None` if it does not exist.
pub fn sid(name: &str) -> Option<String> {
    let mut sid = crate::sid::of_account(name)?;
    // SAFETY: `sid` holds the SID just looked up.
    unsafe { crate::sid::to_string(PSID(sid.as_mut_ptr().cast())) }
}

/// Deletes the account's profile folder and registry entry. Succeeds if there is none.
///
/// # Errors
///
/// When Windows refuses to delete a profile that exists, for example one still in use.
pub fn delete_profile(sid: &str) -> windows::core::Result<()> {
    let sid_w = wide(sid);
    match unsafe { DeleteProfileW(PCWSTR(sid_w.as_ptr()), PCWSTR::null(), PCWSTR::null()) } {
        Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => Ok(()),
        other => other,
    }
}

/// The name a built-in group has on this PC; `None` when this PC does not have it.
fn group_name(group: WELL_KNOWN_SID_TYPE) -> windows::core::Result<Option<String>> {
    let mut sid = vec![0u8; 68];
    let mut sid_len = sid.len() as u32;
    unsafe {
        CreateWellKnownSid(
            group,
            None,
            Some(PSID(sid.as_mut_ptr().cast())),
            &mut sid_len,
        )?;
    }
    let mut name = vec![0u16; 256];
    let mut domain = vec![0u16; 256];
    let mut name_len = name.len() as u32;
    let mut domain_len = domain.len() as u32;
    let mut kind = SID_NAME_USE::default();
    let found = unsafe {
        LookupAccountSidW(
            PCWSTR::null(),
            PSID(sid.as_mut_ptr().cast()),
            Some(PWSTR(name.as_mut_ptr())),
            &mut name_len,
            Some(PWSTR(domain.as_mut_ptr())),
            &mut domain_len,
            &mut kind,
        )
    };
    match found {
        Ok(()) => Ok(Some(String::from_utf16_lossy(&name[..name_len as usize]))),
        Err(e) if e.code() == ERROR_NONE_MAPPED.to_hresult() => Ok(None),
        Err(e) => Err(e),
    }
}

/// A real Windows account for tests, deleted when dropped.
#[cfg(test)]
pub(crate) mod test_account {
    pub(crate) struct Account(pub(crate) &'static str);

    impl Account {
        pub(crate) fn new(name: &'static str) -> Self {
            let _ = super::delete(name);
            super::create(name, "First-pass-1!", "NIM test").unwrap();
            Self(name)
        }
    }

    impl Drop for Account {
        fn drop(&mut self) {
            let _ = super::delete(self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Security::{WinBuiltinAccountOperatorsSid, WinBuiltinUsersSid};

    /// Account Operators exists on domain controllers only, so looking it up fails here
    /// as Remote Desktop Users does on Windows Home: 0x80070534, "No mapping between
    /// account names and security IDs was done". That stopped every add there.
    #[test]
    fn a_built_in_group_this_windows_lacks_is_no_error() {
        assert_eq!(group_name(WinBuiltinAccountOperatorsSid).unwrap(), None);
        assert_eq!(
            join("nobody", WinBuiltinAccountOperatorsSid).unwrap(),
            Membership::NoGroup
        );
        assert!(group_name(WinBuiltinUsersSid).unwrap().is_some());
    }

    /// Makes and deletes a real account, so it needs an elevated prompt:
    /// `cargo test -p nim-win real_account -- --ignored`.
    #[test]
    #[ignore = "makes a Windows account; run elevated"]
    fn passwords_of_a_real_account_change() {
        const NAME: &str = "nim-pwtest";
        struct Account;
        impl Drop for Account {
            fn drop(&mut self) {
                let _ = delete(NAME);
            }
        }
        create(NAME, "First-pass-1!", "NIM test").unwrap();
        let _account = Account;
        let before = flags(NAME).unwrap();
        assert!(change_password(NAME, "not the password", "Second-pass-2!").is_err());
        change_password(NAME, "First-pass-1!", "Second-pass-2!").unwrap();
        assert_eq!(flags(NAME).unwrap(), before, "the flags are put back");
        // Only the current password can be changed from.
        assert!(change_password(NAME, "First-pass-1!", "Third-pass-3!").is_err());
        reset_password(NAME, "Third-pass-3!").unwrap();
        change_password(NAME, "Third-pass-3!", "Fourth-pass-4!").unwrap();
    }
}
