//! Windows automatic logon (Winlogon), with the password kept in the LSA
//! secret `DefaultPassword` instead of the registry's plaintext
//! `DefaultPassword` value: Winlogon reads the LSA secret first, and falls
//! back to the registry only when there is none (Microsoft's documented way).

use crate::lsa::{self, LsaError};
use crate::registry;

/// Winlogon's own settings.
pub const WINLOGON_KEY: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon";
/// The LSA secret Winlogon reads for automatic logon.
pub const SECRET: &str = "DefaultPassword";

#[derive(Debug, thiserror::Error)]
pub enum AutoLogonError {
    #[error(transparent)]
    Lsa(#[from] LsaError),
    #[error(transparent)]
    Registry(#[from] windows::core::Error),
}

/// Winlogon's automatic-logon registry values. The password is separate: the
/// LSA secret [`SECRET`] (or, on an older setup, the plaintext
/// `default_password` value).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WinlogonValues {
    pub auto_admin_logon: Option<String>,
    pub default_user_name: Option<String>,
    pub default_domain_name: Option<String>,
    /// A plaintext password in the registry (older setups).
    pub default_password: Option<String>,
    /// When set, Windows allows this many automatic logons only.
    pub auto_logon_count: Option<u32>,
}

/// Reads Winlogon's automatic-logon values.
pub fn read() -> WinlogonValues {
    WinlogonValues {
        auto_admin_logon: registry::read_string(WINLOGON_KEY, "AutoAdminLogon"),
        default_user_name: registry::read_string(WINLOGON_KEY, "DefaultUserName"),
        default_domain_name: registry::read_string(WINLOGON_KEY, "DefaultDomainName"),
        default_password: registry::read_string(WINLOGON_KEY, "DefaultPassword"),
        auto_logon_count: registry::read_dword(WINLOGON_KEY, "AutoLogonCount"),
    }
}

fn put(name: &str, value: Option<&str>) -> windows::core::Result<()> {
    match value {
        Some(value) => registry::write_string(WINLOGON_KEY, name, value),
        None => registry::delete_value(WINLOGON_KEY, name),
    }
}

/// Writes `values` back to Winlogon's key; absent values are removed.
///
/// # Errors
///
/// When the registry cannot be written.
pub fn write(values: &WinlogonValues) -> windows::core::Result<()> {
    put("DefaultUserName", values.default_user_name.as_deref())?;
    put("DefaultDomainName", values.default_domain_name.as_deref())?;
    put("DefaultPassword", values.default_password.as_deref())?;
    match values.auto_logon_count {
        Some(count) => registry::write_dword(WINLOGON_KEY, "AutoLogonCount", count)?,
        None => registry::delete_value(WINLOGON_KEY, "AutoLogonCount")?,
    }
    put("AutoAdminLogon", values.auto_admin_logon.as_deref())
}

/// Arms automatic logon for `user` in `domain`: the password goes into the LSA
/// secret `DefaultPassword`, any plaintext `DefaultPassword` value is removed,
/// and `AutoAdminLogon` is switched on last (so Windows never sees the switch
/// without a password).
///
/// # Errors
///
/// When LSA or the registry refuses it (needs administrator or SYSTEM rights).
pub fn arm(user: &str, domain: &str, password: &str) -> Result<(), AutoLogonError> {
    // What the secret held before, to put back if the registry refuses later.
    let previous = lsa::read_secret(SECRET).ok().flatten();
    lsa::store_secret(SECRET, password)?;
    let written = (|| -> windows::core::Result<()> {
        registry::write_string(WINLOGON_KEY, "DefaultUserName", user)?;
        registry::write_string(WINLOGON_KEY, "DefaultDomainName", domain)?;
        registry::delete_value(WINLOGON_KEY, "DefaultPassword")?;
        registry::delete_value(WINLOGON_KEY, "AutoLogonCount")?;
        registry::write_string(WINLOGON_KEY, "AutoAdminLogon", "1")?;
        Ok(())
    })();
    if let Err(e) = written {
        // Put the secret back the way it was, so a failed arm changes nothing.
        match previous {
            Some(previous) => {
                let _ = lsa::store_secret(SECRET, &previous);
            }
            None => {
                let _ = lsa::delete_secret(SECRET);
            }
        }
        return Err(e.into());
    }
    Ok(())
}

/// Removes the automatic-logon password and puts `before` back.
///
/// # Errors
///
/// When LSA or the registry refuses it.
pub fn disarm(before: &WinlogonValues) -> Result<(), AutoLogonError> {
    // Winlogon's own values go back first: if removing the secret then fails,
    // the PC is not left with automatic logon on and no password to use.
    write(before)?;
    lsa::delete_secret(SECRET)?;
    Ok(())
}

/// What Windows sign-in is set to do now.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct State {
    pub values: WinlogonValues,
    /// `AutoAdminLogon` is `1`.
    pub enabled: bool,
    /// The LSA secret `DefaultPassword` is there.
    pub secret: bool,
}

/// Reads the automatic-logon state: Winlogon's values and whether the LSA
/// secret is set.
///
/// # Errors
///
/// When the LSA secret cannot be read.
pub fn state() -> Result<State, AutoLogonError> {
    let values = read();
    let enabled = values.auto_admin_logon.as_deref() == Some("1");
    let secret = lsa::read_secret(SECRET)?.is_some();
    Ok(State {
        values,
        enabled,
        secret,
    })
}
