//! Instance accounts' user profiles: made before the first sign-in, and their
//! registry hive opened for writing whether or not the account is signed in.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, ERROR_NOT_ALL_ASSIGNED, GetLastError, HANDLE, LUID,
};
use windows::Win32::Security::{
    AdjustTokenPrivileges, ImpersonateSelf, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
    RevertToSelf, SE_BACKUP_NAME, SE_PRIVILEGE_ENABLED, SE_RESTORE_NAME, SecurityImpersonation,
    TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_USERS, KEY_READ, RegCloseKey, RegLoadKeyW, RegOpenKeyExW, RegUnLoadKeyW,
};
use windows::Win32::System::Threading::{GetCurrentThread, OpenThreadToken};
use windows::Win32::UI::Shell::CreateProfile;
use windows::core::{Error, PCWSTR, Result};

use crate::{registry, wide, wide_path};

const PROFILE_LIST: &str = r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\ProfileList";

/// Makes the account's profile (folder and registry hive, copied from the
/// Default profile) so it can be set up before the account first signs in.
/// Returns its folder. Succeeds if the profile exists already.
///
/// # Errors
///
/// When Windows cannot create the profile (it needs administrator rights).
pub fn create(sid: &str, account: &str) -> Result<PathBuf> {
    let sid_w = wide(sid);
    let account_w = wide(account);
    let mut path = vec![0u16; 260];
    match unsafe {
        CreateProfile(
            PCWSTR(sid_w.as_ptr()),
            PCWSTR(account_w.as_ptr()),
            &mut path,
        )
    } {
        Ok(()) => {
            let end = path.iter().position(|&c| c == 0).unwrap_or(path.len());
            Ok(PathBuf::from(String::from_utf16_lossy(&path[..end])))
        }
        Err(e) if e.code() == ERROR_ALREADY_EXISTS.to_hresult() => {
            folder(sid).ok_or_else(|| Error::from(ERROR_ALREADY_EXISTS.to_hresult()))
        }
        Err(e) => Err(e),
    }
}

/// The account's profile folder, or `None` if it has none yet.
pub fn folder(sid: &str) -> Option<PathBuf> {
    registry::read_string(&format!(r"{PROFILE_LIST}\{sid}"), "ProfileImagePath")
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
}

/// While held, nothing else loads or unloads the account's hive, and callers
/// that sign the account in wait: see [`hold`].
pub struct HiveHold {
    sid: String,
    _lock: std::sync::MutexGuard<'static, ()>,
}

/// Each SID's lock. Leaked once per SID (instance accounts are few and the
/// service runs for days), so a guard can live as long as its holder needs.
fn lock_for(sid: &str) -> &'static Mutex<()> {
    static LOCKS: LazyLock<Mutex<HashMap<String, &'static Mutex<()>>>> =
        LazyLock::new(Mutex::default);
    let mut locks = LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks
        .entry(sid.to_ascii_uppercase())
        .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
}

/// Waits until no one else uses the account's hive, then keeps it for the
/// caller: for writing it ([`with_hive`]), and for starting a sign-in, which
/// must not happen while the hive is loaded offline (Windows would give the
/// session a temporary profile).
pub fn hold(sid: &str) -> HiveHold {
    HiveHold {
        sid: sid.to_owned(),
        _lock: lock_for(sid).lock().unwrap_or_else(|e| e.into_inner()),
    }
}

/// Runs `write` with the name of the account's hive under `HKEY_USERS`: its
/// SID while it is loaded (the account is signed in), otherwise its
/// `NTUSER.DAT` loaded for the call and unloaded after, also if `write`
/// panics. Errors with `ERROR_FILE_NOT_FOUND` when the account has no profile
/// yet.
///
/// # Errors
///
/// `ERROR_FILE_NOT_FOUND` when the account has no profile yet, or the error loading or
/// unloading the hive.
pub fn with_hive<T>(hold: &HiveHold, write: impl FnOnce(&str) -> T) -> Result<T> {
    let sid = hold.sid.as_str();
    if is_loaded(sid) {
        return Ok(write(sid));
    }
    let profile = folder(sid).ok_or_else(|| Error::from(ERROR_FILE_NOT_FOUND.to_hresult()))?;
    let hive = profile.join("NTUSER.DAT");
    let name = format!("NIM-{sid}");
    // Left loaded if the service stopped in the middle of a write.
    if is_loaded(&name) {
        let _ = with_privileges(|| unload(&name));
    }
    with_privileges(|| load(&name, &hive))?;
    let loaded = Loaded(name);
    let result = write(&loaded.0);
    loaded.unload()?;
    Ok(result)
}

/// A hive loaded by [`with_hive`]: unloaded when dropped, if not before.
struct Loaded(String);

/// Unloading fails while a key in the hive is still open, which a moment
/// usually ends.
const UNLOAD_TRIES: u32 = 5;
const UNLOAD_WAIT: Duration = Duration::from_millis(200);

impl Loaded {
    fn unload(self) -> Result<()> {
        let result = self.try_unload();
        std::mem::forget(self);
        result
    }

    fn try_unload(&self) -> Result<()> {
        let mut last = Ok(());
        for attempt in 0..UNLOAD_TRIES {
            if attempt > 0 {
                std::thread::sleep(UNLOAD_WAIT);
            }
            last = with_privileges(|| unload(&self.0));
            if last.is_ok() {
                break;
            }
        }
        last
    }
}

impl Drop for Loaded {
    fn drop(&mut self) {
        let _ = self.try_unload();
    }
}

fn is_loaded(sid: &str) -> bool {
    let sid = wide(sid);
    let mut key = HKEY::default();
    let opened =
        unsafe { RegOpenKeyExW(HKEY_USERS, PCWSTR(sid.as_ptr()), None, KEY_READ, &mut key) };
    if opened.is_ok() {
        unsafe {
            let _ = RegCloseKey(key);
        }
        true
    } else {
        false
    }
}

fn load(name: &str, hive: &Path) -> Result<()> {
    let name = wide(name);
    let hive = wide_path(hive);
    unsafe { RegLoadKeyW(HKEY_USERS, PCWSTR(name.as_ptr()), PCWSTR(hive.as_ptr())) }.ok()
}

fn unload(name: &str) -> Result<()> {
    let name = wide(name);
    unsafe { RegUnLoadKeyW(HKEY_USERS, PCWSTR(name.as_ptr())) }.ok()
}

/// Runs `call` on this thread with the backup and restore privileges on,
/// which loading another account's hive needs: the thread impersonates the
/// service itself with a token of its own, so the privileges are on only for
/// this call and only on this thread, never in the service's own token.
fn with_privileges<T>(call: impl FnOnce() -> Result<T>) -> Result<T> {
    unsafe { ImpersonateSelf(SecurityImpersonation)? };
    let _revert = Revert;
    let mut token = HANDLE::default();
    unsafe {
        OpenThreadToken(
            GetCurrentThread(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            true,
            &mut token,
        )?
    };
    let token = crate::handles::OwnedHandle::new(token);
    for name in [SE_BACKUP_NAME, SE_RESTORE_NAME] {
        let mut luid = LUID::default();
        unsafe { LookupPrivilegeValueW(PCWSTR::null(), name, &mut luid)? };
        let state = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        unsafe {
            let adjusted = AdjustTokenPrivileges(token.raw(), false, Some(&state), 0, None, None);
            // Succeeds without enabling a privilege the token does not hold.
            let missing = GetLastError() == ERROR_NOT_ALL_ASSIGNED;
            adjusted?;
            if missing {
                return Err(Error::from(ERROR_NOT_ALL_ASSIGNED.to_hresult()));
            }
        }
    }
    call()
}

/// Ends this thread's impersonation when dropped.
struct Revert;

impl Drop for Revert {
    fn drop(&mut self) {
        unsafe {
            let _ = RevertToSelf();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_holder_per_account_at_a_time() {
        let first = hold("S-1-5-21-1-2-3-1001");
        // Another account is not held up; the same one (any case) is.
        drop(hold("S-1-5-21-1-2-3-1002"));
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let _second = hold("s-1-5-21-1-2-3-1001");
            tx.send(()).unwrap();
        });
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        drop(first);
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the second holder gets the hive");
        waiter.join().unwrap();
    }

    #[test]
    fn privileges_are_scoped_to_the_call() {
        // Without the privileges (an ordinary test run), the call fails and
        // the thread is not left impersonating.
        let _ = with_privileges(|| Ok(()));
        let mut token = HANDLE::default();
        let opened = unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token) };
        assert!(opened.is_err(), "the thread still has a token of its own");
    }
}
