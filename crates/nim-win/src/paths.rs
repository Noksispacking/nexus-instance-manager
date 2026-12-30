use std::path::PathBuf;

use nim_core::old_names;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{
    FOLDERID_CommonPrograms, FOLDERID_Downloads, FOLDERID_LocalAppData, FOLDERID_ProgramData,
    FOLDERID_ProgramFiles, FOLDERID_Windows, KF_FLAG_DEFAULT, SHGetKnownFolderPath,
};
use windows::core::{GUID, Result};

/// The name of NIM's folders: programs, data and each user's files.
pub const FOLDER: &str = "nexus-instance-manager";

fn known_folder(id: &GUID) -> Result<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let path = String::from_utf16_lossy(raw.as_wide());
        CoTaskMemFree(Some(raw.0 as *const _));
        Ok(PathBuf::from(path))
    }
}

/// `%ProgramData%\nexus-instance-manager`: the service's settings, instances, history, logs,
/// secrets and downloads.
///
/// # Errors
///
/// When Windows does not give the ProgramData folder.
pub fn service_data_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramData)?.join(FOLDER))
}

/// `%ProgramFiles%\nexus-instance-manager`: the installed service, setup helper and capture
/// agent, which only administrators can change. The service runs from here and
/// starts the others only from here.
///
/// # Errors
///
/// When Windows does not give the Program Files folder.
pub fn install_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join(FOLDER))
}

/// [`service_data_dir`] before the folders were renamed.
///
/// # Errors
///
/// When Windows does not give the ProgramData folder.
pub fn old_service_data_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramData)?.join(old_names::FOLDER))
}

/// [`install_dir`] before the folders were renamed.
///
/// # Errors
///
/// When Windows does not give the Program Files folder.
pub fn old_install_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_ProgramFiles)?.join(old_names::FOLDER))
}

/// The programs the installer, or `nexus-instance-manager-service install`, puts into [`install_dir`].
/// The service comes first; the manager is there because the service answers
/// only programs from this folder on its pipe.
pub const INSTALLED_PROGRAMS: [&str; 4] = [
    "nexus-instance-manager-service.exe",
    "nexus-instance-manager-setup.exe",
    "nexus-instance-manager-agent.exe",
    "nexus-instance-manager.exe",
];

/// The installed manager.
pub const MANAGER_EXE: &str = "nexus-instance-manager.exe";

/// The manager's copy that shows an update (nim-app's `update_window.rs`), which the
/// installer puts into [`install_dir`] for that long. Another name: the installer ends
/// every `MANAGER_EXE`.
pub const UPDATE_WINDOW_EXE: &str = "nexus-update.exe";

/// Where the installer writes how far an update is, under `HKEY_LOCAL_MACHINE`:
/// `ProgressKey` in installer/nexus-instance-manager.iss.
pub const UPDATE_PROGRESS_KEY: &str = r"SOFTWARE\NexusInstanceManager\Update";

/// `new` in `folder`, or `old` there when only that exists: an installation from
/// before the programs were renamed.
pub fn renamed_program(folder: &std::path::Path, new: &str, old: &str) -> PathBuf {
    let (new, old) = (folder.join(new), folder.join(old));
    if !new.is_file() && old.is_file() {
        old
    } else {
        new
    }
}

/// Whether `a` and `b` name the same folder, ignoring case and a trailing `\`.
pub fn same_folder(a: &std::path::Path, b: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| {
        p.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// `%LOCALAPPDATA%\nexus-instance-manager`: the manager's own files.
///
/// # Errors
///
/// When Windows does not give the local AppData folder.
pub fn user_data_dir() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_LocalAppData)?.join(FOLDER))
}

/// The user's Downloads folder, wherever they moved it.
///
/// # Errors
///
/// When Windows does not give it.
pub fn downloads_dir() -> Result<PathBuf> {
    known_folder(&FOLDERID_Downloads)
}

/// The Start menu shortcut the installer makes for all users.
///
/// # Errors
///
/// When Windows does not give the common Start menu folder.
pub fn start_menu_shortcut() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_CommonPrograms)?.join("Nexus Instance Manager.lnk"))
}

/// [`start_menu_shortcut`] before the names changed.
///
/// # Errors
///
/// When Windows does not give the common Start menu folder.
pub fn old_start_menu_shortcut() -> Result<PathBuf> {
    Ok(known_folder(&FOLDERID_CommonPrograms)?.join(old_names::SHORTCUT))
}

/// The Windows folder.
///
/// # Errors
///
/// When Windows does not give it.
pub fn windows_dir() -> Result<PathBuf> {
    known_folder(&FOLDERID_Windows)
}

/// Has Windows delete the file `path` when it next starts: for a program that is
/// still running.
///
/// # Errors
///
/// When Windows refuses (it needs administrator rights).
pub fn delete_on_restart(path: &std::path::Path) -> Result<()> {
    use windows::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
    use windows::core::PCWSTR;
    let path = crate::wide_path(path);
    unsafe {
        MoveFileExW(
            PCWSTR(path.as_ptr()),
            PCWSTR::null(),
            MOVEFILE_DELAY_UNTIL_REBOOT,
        )
    }
}
