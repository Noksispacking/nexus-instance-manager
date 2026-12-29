//! Takes over an installation from before NIM's names changed: its folders, programs,
//! Windows service, Start menu shortcut and entry in Installed apps
//! (`nim_core::old_names` has them). Part of `nexus-instance-manager-service install`.
//! Each step does nothing when there is nothing (left) to move, so an install that
//! failed halfway can be run again.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use nim_core::old_names;
use nim_win::{paths, process, scm};

type BoxError = Box<dyn std::error::Error>;

/// Longer than the service may be busy restarting Remote Desktop Services.
const STOP_WITHIN: Duration = Duration::from_secs(60);

/// Moves the data folder. The service is stopped for it, and stays stopped: the
/// install starts it from its new folder. Returns whether there was one to move.
///
/// # Errors
///
/// When it cannot be moved; the old service then runs again, as before.
pub fn take_over_data() -> Result<bool, BoxError> {
    let (old, new) = (paths::old_service_data_dir()?, paths::service_data_dir()?);
    if !needs_moving(&old, &new)? {
        return Ok(false);
    }
    let was_running = scm::stop(old_names::SERVICE, STOP_WITHIN)
        .map_err(|e| format!("cannot stop the service to move its data: {e}"))?;
    // The old manager and capture agents may hold files in there open.
    if let Ok(programs) = paths::old_install_dir() {
        let _ = process::end_running_from(&programs, None);
    }
    if let Err(e) = move_folder(&old, &new) {
        if was_running {
            let _ = scm::start(old_names::SERVICE);
        }
        return Err(format!(
            "cannot move {} to {}: {e}. Close any program using that folder and try again",
            old.display(),
            new.display()
        )
        .into());
    }
    Ok(true)
}

/// Whether `old` holds an installation's data and `new` does not yet.
///
/// # Errors
///
/// When both do: neither may be thrown away.
fn needs_moving(old: &Path, new: &Path) -> Result<bool, BoxError> {
    let has_data = |folder: &Path| {
        ["service.toml", "instances.toml", "secrets"]
            .iter()
            .any(|name| folder.join(name).exists())
    };
    match (has_data(old), has_data(new)) {
        (true, true) => Err(format!(
            "both {} and {} hold NIM's settings: move the one you do not want elsewhere",
            old.display(),
            new.display()
        )
        .into()),
        (had, _) => Ok(had),
    }
}

/// Renames `old` to `new`, trying for a few seconds: files of a program that just
/// ended stay in use for a moment. An empty `new` is replaced.
fn move_folder(old: &Path, new: &Path) -> io::Result<()> {
    let mut tries = 0;
    loop {
        // Only ever deletes an empty folder.
        let _ = std::fs::remove_dir(new);
        match std::fs::rename(old, new) {
            Err(_) if tries < 40 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

/// Stops and deletes the service under its old name: two services cannot run the same
/// instances. The install makes the new one right after.
///
/// # Errors
///
/// When it cannot be stopped or deleted.
pub fn remove_old_service() -> Result<(), BoxError> {
    scm::uninstall(old_names::SERVICE, STOP_WITHIN)
        .map_err(|e| format!("cannot remove the service of the version before: {e}").into())
}

/// Points the Remote Desktop patch at the new programs folder, so that the old one
/// can go. If it fails, the service repairs the patch when it starts.
pub fn take_over_patch() {
    let Ok(old) = paths::old_install_dir() else {
        return;
    };
    if let Err(e) = nim_rdp_patch::move_from(&old) {
        println!("Could not move the Remote Desktop patch yet; the service will repair it: {e}");
    }
}

/// Deletes the old programs folder, once the service runs from the new one. What is still in use (the
/// Remote Desktop patch, until Remote Desktop Services restarts) goes when Windows
/// next starts.
pub fn clean_up() {
    let Ok(old) = paths::old_install_dir() else {
        return;
    };
    if !old.join(old_names::PROGRAMS[0]).exists() {
        return;
    }
    let patch_moved = !nim_rdp_patch::status()
        .service_dll
        .is_some_and(|dll| Path::new(&dll).starts_with(&old));
    if !patch_moved {
        println!(
            "Kept {}: Remote Desktop Services still uses it.",
            old.display()
        );
        return;
    }
    let _ = process::end_running_from(&old, None);
    let mut left = Vec::new();
    delete_what_goes(&old, &mut left);
    for path in &left {
        let _ = paths::delete_on_restart(path);
    }
    if !left.is_empty() {
        println!("{} is deleted when Windows next starts.", old.display());
    }
}

/// Deletes the programs' old names from the programs folder, once the service runs
/// under its new one. An old manager still open is closed: it cannot talk to the new
/// service.
pub fn clean_up_old_names() {
    let Ok(folder) = paths::install_dir() else {
        return;
    };
    let old: Vec<PathBuf> = old_names::PROGRAMS
        .iter()
        .map(|name| folder.join(name))
        .filter(|path| path.exists())
        .collect();
    if old.is_empty() {
        return;
    }
    let _ = process::end_running(&old);
    for path in &old {
        if !delete_soon(path) {
            let _ = paths::delete_on_restart(path);
            println!("{} is deleted when Windows next starts.", path.display());
        }
    }
}

/// Deletes a program, trying for a few seconds: one that just ended stays in use
/// for a moment.
fn delete_soon(path: &Path) -> bool {
    for _ in 0..20 {
        if std::fs::remove_file(path).is_ok() || !path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// Deletes `folder` and what is in it. What cannot be deleted is added to `left`,
/// a folder after its contents: the order in which Windows can delete them later.
fn delete_what_goes(folder: &Path, left: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
        let path = entry.path();
        // Not followed: a link's own type is neither.
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            delete_what_goes(&path, left);
        } else if std::fs::remove_file(&path).is_err() {
            left.push(path);
        }
    }
    if std::fs::remove_dir(folder).is_err() {
        left.push(folder.to_owned());
    }
}

/// Gives an old Start menu shortcut its new name and points it at the new manager.
/// The installer makes the new one itself; an install from the zip or build.ps1 does
/// not.
///
/// # Errors
///
/// When it cannot be renamed or changed.
pub fn update_shortcut() -> Result<(), BoxError> {
    let (old, shortcut) = (
        paths::old_start_menu_shortcut()?,
        paths::start_menu_shortcut()?,
    );
    if !old.is_file() {
        return Ok(());
    }
    if shortcut.is_file() {
        std::fs::remove_file(&old)?;
    } else {
        std::fs::rename(&old, &shortcut)?;
    }
    let folder = paths::install_dir()?;
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference = 'Stop'; \
             $s = (New-Object -ComObject WScript.Shell).CreateShortcut($env:NIM_SHORTCUT); \
             $s.TargetPath = $env:NIM_MANAGER; $s.WorkingDirectory = $env:NIM_FOLDER; \
             $s.Description = 'Nexus Instance Manager'; $s.Save()",
        ])
        .env("NIM_SHORTCUT", &shortcut)
        .env("NIM_MANAGER", folder.join(paths::MANAGER_EXE))
        .env("NIM_FOLDER", &folder)
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("nim-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn data_is_moved_once_with_everything_in_it() {
        let folder = Folder::new("move");
        let (old, new) = (folder.0.join("old"), folder.0.join("new"));
        assert!(!needs_moving(&old, &new).unwrap(), "nothing installed");
        std::fs::create_dir_all(old.join("secrets").join("keys")).unwrap();
        std::fs::write(old.join("service.toml"), "a").unwrap();
        std::fs::write(old.join("secrets").join("keys").join("one.key"), "k").unwrap();
        std::fs::create_dir_all(&new).unwrap();
        assert!(needs_moving(&old, &new).unwrap());
        move_folder(&old, &new).unwrap();
        assert!(!old.exists());
        assert_eq!(
            std::fs::read(new.join("secrets").join("keys").join("one.key")).unwrap(),
            b"k"
        );
        assert!(!needs_moving(&old, &new).unwrap(), "already moved");
    }

    #[test]
    fn two_sets_of_data_are_never_merged() {
        let folder = Folder::new("both");
        let (old, new) = (folder.0.join("old"), folder.0.join("new"));
        for side in [&old, &new] {
            std::fs::create_dir_all(side).unwrap();
            std::fs::write(side.join("service.toml"), "a").unwrap();
        }
        assert!(needs_moving(&old, &new).is_err());
    }

    #[test]
    fn the_old_programs_go() {
        let folder = Folder::new("programs");
        let old = folder.0.join("old");
        std::fs::create_dir_all(old.join("sub")).unwrap();
        std::fs::write(old.join("sub").join("a"), "a").unwrap();
        std::fs::write(old.join("b"), "b").unwrap();
        let mut left = Vec::new();
        delete_what_goes(&old, &mut left);
        assert!(left.is_empty(), "{left:?}");
        assert!(!old.exists());
    }
}
