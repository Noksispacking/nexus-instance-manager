//! Writes the Windows settings that tune an instance account for Roblox
//! (`nim_core::tuning::WINDOWS_USER_SETTINGS`) into its registry hive, and
//! keeps its profile out of the search index.

use nim_core::tuning::{NO_INDEX_KEY, UserValue, WINDOWS_USER_SETTINGS, no_index_entry};
use nim_win::profiles;
use nim_win::registry::{self, UserData};
use tracing::{info, warn};

/// Machine-wide, but only ever seen by accounts signing in for the first time:
/// no "Hi" animation, and no "Choose privacy settings for your device" screen
/// (the account's own answers are all no, see `WINDOWS_USER_SETTINGS`).
pub(crate) const FIRST_SIGN_IN: [(&str, &str); 2] = [
    (
        r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System",
        "EnableFirstLogonAnimation",
    ),
    (
        r"SOFTWARE\Policies\Microsoft\Windows\OOBE",
        "DisablePrivacyExperience",
    ),
];

/// The Widgets policy. Windows only has it for the whole PC: written for one
/// account it does nothing, and Widgets keeps coming back in every session.
pub(crate) const WIDGETS: (&str, &str) =
    (r"SOFTWARE\Policies\Microsoft\Dsh", "AllowNewsAndInterests");
/// What NIM sets it to: Widgets off.
pub(crate) const WIDGETS_OFF: u32 = 0;

/// Makes the account's profile if it has none, then writes the settings into
/// its hive, which `hold` keeps for this call. Values Windows refuses are
/// logged and skipped; an error means nothing could be written.
pub fn apply_windows(
    instance: &str,
    account: &str,
    sid: &str,
    hold: &profiles::HiveHold,
) -> Result<(), String> {
    if profiles::folder(sid).is_none() {
        let folder = profiles::create(sid, account)
            .map_err(|e| format!("cannot make the account's profile: {e}"))?;
        info!(instance, folder = %folder.display(), "profile made before first sign-in");
    }
    let refused = profiles::with_hive(hold, |root| {
        WINDOWS_USER_SETTINGS
            .iter()
            .filter_map(|setting| {
                write(root, setting)
                    .err()
                    .map(|e| format!("{setting:?}: {e}"))
            })
            .collect::<Vec<_>>()
    })
    .map_err(|e| format!("cannot open the account's registry: {e}"))?;
    for refusal in &refused {
        warn!(instance, "Windows setting not written: {refusal}");
    }
    if let Some(folder) = profiles::folder(sid) {
        let entry = no_index_entry(&folder.to_string_lossy());
        if let Err(e) = registry::write_string(NO_INDEX_KEY, &entry, &entry) {
            warn!(
                instance,
                "cannot keep the profile out of the search index: {e}"
            );
        }
    }
    for ((key, value), wanted) in FIRST_SIGN_IN.into_iter().zip([0, 1]) {
        if registry::read_dword(key, value) != Some(wanted)
            && let Err(e) = registry::write_dword(key, value, wanted)
        {
            warn!("cannot set {value} for first sign-ins: {e}");
        }
    }
    info!(
        instance,
        written = WINDOWS_USER_SETTINGS.len() - refused.len(),
        refused = refused.len(),
        "Windows settings tuned for Roblox"
    );
    Ok(())
}

fn write(root: &str, setting: &UserValue) -> Result<(), String> {
    let written = match *setting {
        UserValue::Dword(key, name, data) => {
            registry::write_user(root, key, name, UserData::Dword(data))
        }
        UserValue::Text(key, name, data) => {
            registry::write_user(root, key, name, UserData::Text(data))
        }
        UserValue::Binary(key, name, data) => {
            registry::write_user(root, key, name, UserData::Binary(data))
        }
        UserValue::Delete(key, name) => registry::delete_user(root, key, name),
    };
    written.map_err(|e| e.to_string())
}

/// Before the account's profile is deleted: drops its search index entry.
pub fn forget_profile(sid: &str) {
    if let Some(folder) = profiles::folder(sid) {
        let entry = no_index_entry(&folder.to_string_lossy());
        let _ = registry::delete_value(NO_INDEX_KEY, &entry);
    }
}
