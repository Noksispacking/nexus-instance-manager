//! The Windows calls an instance's lifecycle makes (accounts, sessions,
//! profiles), behind a trait so starting, stopping and removing instances can be
//! tested without Windows privileges.

use std::path::Path;

use nim_win::security::SecurityDescriptor;
use nim_win::sessions::Session;
use nim_win::{accounts, listener, rights, sessions};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// What `InstanceManager` asks of Windows to make, run and delete instances.
pub trait Platform: Send + Sync {
    /// Sets `path`'s access to `sddl`.
    fn secure_folder(&self, path: &Path, sddl: &str) -> Result<(), BoxError>;
    /// The PC's sessions.
    fn sessions(&self) -> Result<Vec<Session>, BoxError>;
    /// The sessions Roblox is open in; none when Windows cannot say.
    fn roblox_sessions(&self) -> Vec<u32>;
    /// Signs session `id` out and waits for it to end.
    fn log_off(&self, id: u32) -> Result<(), BoxError>;
    fn create_account(&self, name: &str, password: &str, comment: &str) -> Result<(), BoxError>;
    /// Changes the account's password, from `old` when it is known. `false`:
    /// Windows would only reset it, so what the account has encrypted with its
    /// old password can no longer be opened there.
    fn set_password(&self, name: &str, old: Option<&str>, new: &str) -> Result<bool, BoxError>;
    fn delete_account(&self, name: &str) -> Result<(), BoxError>;
    /// The account's SID, if it exists.
    fn account_sid(&self, name: &str) -> Option<String>;
    /// Lets the account use the PC's Remote Desktop connection: through Remote
    /// Desktop Users, or by itself where Windows does not have that group (Home).
    fn allow_remote_desktop(&self, name: &str) -> Result<(), BoxError>;
    /// Undoes what [`Self::allow_remote_desktop`] gave the account `sid` by itself.
    fn forget_remote_desktop(&self, sid: &str) -> Result<(), BoxError>;
    /// Grants the account the right to sign in over Remote Desktop.
    fn grant_remote_logon(&self, name: &str) -> Result<(), BoxError>;
    /// Takes every user right from the account, before it is deleted.
    fn revoke_rights(&self, name: &str) -> Result<(), BoxError>;
    fn hide_from_sign_in(&self, name: &str) -> Result<(), BoxError>;
    fn show_on_sign_in(&self, name: &str) -> Result<(), BoxError>;
    /// Deletes the profile (folder and registry entries) of the account `sid`.
    fn delete_profile(&self, sid: &str) -> Result<(), BoxError>;
    /// Forgets what the service recorded about `sid`'s profile folder.
    fn forget_profile(&self, sid: &str);
    /// Repairs the PC's Remote Desktop settings before an instance connects.
    fn prepare_host(&self);
    /// Why no instance may connect now; `None` when they may.
    fn sessions_refused(&self) -> Option<String>;
    /// How many of `programs` more programs the graphics card that sessions use
    /// has room for; `None` when that cannot be told.
    fn graphics_room(&self, programs: usize) -> Option<usize>;
}

/// The real Windows calls.
pub struct Windows;

impl Platform for Windows {
    fn secure_folder(&self, path: &Path, sddl: &str) -> Result<(), BoxError> {
        SecurityDescriptor::from_sddl(sddl)?.apply_to_path(path)?;
        Ok(())
    }

    fn sessions(&self) -> Result<Vec<Session>, BoxError> {
        Ok(sessions::list()?)
    }

    fn roblox_sessions(&self) -> Vec<u32> {
        nim_win::resources::sessions_running(&["RobloxPlayerBeta.exe"]).unwrap_or_default()
    }

    fn log_off(&self, id: u32) -> Result<(), BoxError> {
        Ok(sessions::log_off(id)?)
    }

    fn create_account(&self, name: &str, password: &str, comment: &str) -> Result<(), BoxError> {
        Ok(accounts::create(name, password, comment)?)
    }

    fn set_password(&self, name: &str, old: Option<&str>, new: &str) -> Result<bool, BoxError> {
        if let Some(old) = old {
            match accounts::change_password(name, old, new) {
                Ok(()) => return Ok(true),
                // Not the account's password any more, say. The reset refuses a
                // password against the policy too.
                Err(e) => tracing::warn!(account = name, "password not changed, resetting it: {e}"),
            }
        }
        accounts::reset_password(name, new)?;
        Ok(false)
    }

    fn delete_account(&self, name: &str) -> Result<(), BoxError> {
        Ok(accounts::delete(name)?)
    }

    fn account_sid(&self, name: &str) -> Option<String> {
        accounts::sid(name)
    }

    fn allow_remote_desktop(&self, name: &str) -> Result<(), BoxError> {
        if accounts::join_remote_desktop_users(name)? == accounts::Membership::NoGroup {
            let sid = accounts::sid(name).ok_or_else(|| format!("no SID for account {name}"))?;
            if listener::allow(&sid)? {
                tracing::info!(
                    account = name,
                    "this Windows has no Remote Desktop Users group: allowed the account itself"
                );
            }
        }
        Ok(())
    }

    fn forget_remote_desktop(&self, sid: &str) -> Result<(), BoxError> {
        if listener::forget(sid)? {
            tracing::info!("took an account off the Remote Desktop connection's access list");
        }
        Ok(())
    }

    fn grant_remote_logon(&self, name: &str) -> Result<(), BoxError> {
        Ok(rights::grant(name, rights::REMOTE_LOGON)?)
    }

    fn revoke_rights(&self, name: &str) -> Result<(), BoxError> {
        Ok(rights::revoke_all(name)?)
    }

    fn hide_from_sign_in(&self, name: &str) -> Result<(), BoxError> {
        Ok(accounts::hide_from_sign_in(name)?)
    }

    fn show_on_sign_in(&self, name: &str) -> Result<(), BoxError> {
        Ok(accounts::show_on_sign_in(name)?)
    }

    fn delete_profile(&self, sid: &str) -> Result<(), BoxError> {
        Ok(accounts::delete_profile(sid)?)
    }

    fn forget_profile(&self, sid: &str) {
        crate::tuning::forget_profile(sid);
    }

    fn prepare_host(&self) {
        crate::host::fix_all(None);
    }

    fn sessions_refused(&self) -> Option<String> {
        crate::host::sessions_refused()
    }

    fn graphics_room(&self, programs: usize) -> Option<usize> {
        // With GPU rendering off, sessions do not use the card.
        if !crate::host::sessions_use_gpu() {
            return Some(programs);
        }
        crate::room::check(programs)
    }
}
