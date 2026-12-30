//! `nexus-instance-manager-service uninstall --remove-instances`: everything NIM made for its
//! instances, after the service is removed. Only accounts listed in
//! instances.toml under NIM's own naming (`nim-<name>`) are touched.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nim_core::instance::{is_account_of, validate_name};
use nim_store::Instances;

use crate::platform::Platform;

const ADMINISTRATORS_ONLY_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// One instance to remove: its name and Windows account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doomed {
    pub name: String,
    pub account: String,
}

/// The instances in `list` to remove. Refuses the whole list if an entry's
/// account is not the NIM account of its name: nothing else is ever deleted.
pub fn plan(list: &Instances) -> Result<Vec<Doomed>, String> {
    list.instances
        .iter()
        .map(|i| {
            validate_name(&i.name).map_err(|e| format!("{:?} is not an instance name: {e}", i.name))?;
            if !is_account_of(&i.account, &i.name) {
                return Err(format!(
                    "instance {} names the account {:?}, which NIM did not make: nothing was removed",
                    i.name, i.account
                ));
            }
            Ok(Doomed {
                name: i.name.clone(),
                account: i.account.clone(),
            })
        })
        .collect()
}

/// The folders and files removed besides the accounts.
pub fn data_paths(data_dir: &Path, public_dir: &Path) -> Vec<PathBuf> {
    vec![
        // Instance passwords, Roblox sign-ins and their keys.
        data_dir.join("secrets"),
        data_dir.join("downloads"),
        data_dir.join("instances.toml"),
        public_dir.join(nim_win::paths::FOLDER),
        public_dir.join(nim_core::old_names::FOLDER),
    ]
}

/// Removes each instance's account (signed out first, its rights taken, its
/// sign-in list entry and search index entry dropped) and profile, then the
/// data paths. Goes on after a failure; returns what could not be removed. When
/// an account could not be, the data paths stay, so that it can be tried again.
/// `next` hears of each instance before it goes.
pub fn remove_all(
    platform: &dyn Platform,
    doomed: &[Doomed],
    paths: &[PathBuf],
    mut next: impl FnMut(&Doomed),
) -> Vec<String> {
    let mut left = Vec::new();
    for instance in doomed {
        next(instance);
        if let Err(e) = remove_account(platform, &instance.account) {
            left.push(format!("{} ({}): {e}", instance.name, instance.account));
        }
    }
    if !left.is_empty() {
        return left;
    }
    for path in paths {
        let removed = if path.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        match removed {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => left.push(format!("{}: {e}", path.display())),
        }
    }
    left
}

/// Lets administrators delete the secrets, which only SYSTEM may open. Best
/// effort: what stays closed shows up when it cannot be deleted.
pub fn open_secrets(platform: &dyn Platform, data_dir: &Path) {
    let secrets = data_dir.join("secrets");
    // The outer folder first: the others cannot be reached before it.
    for folder in [
        secrets.clone(),
        secrets.join("roblox"),
        secrets.join("keys"),
    ] {
        let _ = platform.secure_folder(&folder, ADMINISTRATORS_ONLY_SDDL);
    }
}

fn remove_account(platform: &dyn Platform, account: &str) -> Result<(), BoxError> {
    let Some(sid) = platform.account_sid(account) else {
        // Gone already; its sign-in list entry may be left.
        let _ = platform.show_on_sign_in(account);
        return Ok(());
    };
    crate::instances::sign_out(platform, account)?;
    platform.revoke_rights(account)?;
    platform.forget_profile(&sid);
    // Only an entry in a list, which means nothing once the account is gone: it does not
    // stop the removal.
    if let Err(e) = platform.forget_remote_desktop(&sid) {
        tracing::warn!("Remote Desktop access not taken back: {e}");
    }
    // Deleting the account also takes it out of its groups.
    platform.delete_account(account)?;
    let _ = platform.show_on_sign_in(account);
    crate::instances::delete_profile_with_retry(platform, &sid)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nim_store::InstanceConfig;

    fn entry(name: &str, account: &str) -> InstanceConfig {
        InstanceConfig {
            name: name.into(),
            account: account.into(),
            running: false,
            resolution: nim_core::view::NEW_INSTANCE_RESOLUTION,
            launcher: None,
            roblox_user: None,
            roblox_installed: false,
            roblox_signed_in: false,
            roblox_skipped: false,
            roblox_sign_in: false,
            windows_tuned: 0,
            roblox_tuned: 0,
        }
    }

    #[test]
    fn only_nim_accounts_are_planned() {
        let mut list = Instances::default();
        list.instances.push(entry("one", "nim-one"));
        list.instances.push(entry("two", "NIM-TWO"));
        assert_eq!(
            plan(&list).unwrap(),
            vec![
                Doomed {
                    name: "one".into(),
                    account: "nim-one".into()
                },
                Doomed {
                    name: "two".into(),
                    account: "NIM-TWO".into()
                },
            ]
        );
        for (name, account) in [
            ("three", "Administrator"),
            ("three", "nim-four"),
            ("Bad Name", "nim-Bad Name"),
        ] {
            let mut bad = list.clone();
            bad.instances.push(entry(name, account));
            assert!(plan(&bad).is_err(), "{name} {account}");
        }
    }

    #[test]
    fn data_paths_stay_in_nim_folders() {
        let paths = data_paths(
            Path::new(r"C:\ProgramData\nexus-instance-manager"),
            Path::new(r"C:\Users\Public"),
        );
        assert!(paths.iter().all(|p| {
            [nim_win::paths::FOLDER, nim_core::old_names::FOLDER]
                .iter()
                .any(|name| p.to_string_lossy().contains(name))
        }));
        assert!(!paths.contains(&PathBuf::from(
            r"C:\ProgramData\nexus-instance-manager\service.toml"
        )));
    }
}
