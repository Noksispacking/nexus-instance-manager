//! Which programs the service answers on its pipe.
//!
//! The pipe already answers only SYSTEM and the people on this PC, not the instances'
//! accounts (`users.rs`). On top of that, each connection's process must run a program
//! from the protected install folder (`%ProgramFiles%\nexus-instance-manager`, which only
//! administrators can change): the manager, or `nexus-instance-manager-service.exe` itself for
//! `report` and the other commands. Programs listed in `trusted_clients` in
//! `service.toml` (which only administrators can change either) are answered too,
//! for development.
//!
//! This stops another program running as a user from simply opening the pipe.
//! It does not stop one that runs code inside the manager (any program of the
//! same user can), so it narrows the way in rather than closing it.

use std::path::{Path, PathBuf};

/// The programs in the install folder that may connect, by their name before
/// the first `.`: so `nexus-instance-manager.exe`, and `nexus-instance-manager.exe.3.old`, a copy an install set aside
/// while it ran.
const CLIENTS: [&str; 2] = ["nexus-instance-manager", "nexus-instance-manager-service"];

/// Whether a process running `image` may use the pipe.
pub fn allowed(image: &Path, install_dir: &Path, trusted: &[PathBuf]) -> bool {
    let named = |a: &Path, b: &Path| nim_win::paths::same_folder(a, b);
    if trusted.iter().any(|t| named(t, image)) {
        return true;
    }
    let in_folder = image
        .parent()
        .is_some_and(|folder| named(folder, install_dir));
    let stem = image
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('.').next())
        .map(str::to_ascii_lowercase);
    in_folder && stem.is_some_and(|stem| CLIENTS.contains(&stem.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIR: &str = r"C:\Program Files\nexus-instance-manager";

    fn ok(image: &str, trusted: &[&str]) -> bool {
        let trusted: Vec<PathBuf> = trusted.iter().map(PathBuf::from).collect();
        allowed(Path::new(image), Path::new(DIR), &trusted)
    }

    #[test]
    fn installed_manager_and_service_are_answered() {
        assert!(ok(
            r"C:\Program Files\nexus-instance-manager\nexus-instance-manager.exe",
            &[]
        ));
        assert!(ok(
            r"c:\program files\nexus-instance-manager\NEXUS-INSTANCE-MANAGER.EXE",
            &[]
        ));
        assert!(ok(
            r"C:\Program Files\nexus-instance-manager\nexus-instance-manager-service.exe",
            &[]
        ));
        // Set aside by an install while it ran.
        assert!(ok(
            r"C:\Program Files\nexus-instance-manager\nexus-instance-manager.exe.2.old",
            &[]
        ));
    }

    #[test]
    fn other_programs_are_refused() {
        assert!(!ok(
            r"C:\Users\me\rust\nexus-instance-manager\target\release\nexus-instance-manager.exe",
            &[]
        ));
        assert!(!ok(
            r"C:\Program Files\nexus-instance-manager\nexus-instance-manager-setup.exe",
            &[]
        ));
        assert!(!ok(
            r"C:\Program Files\nexus-instance-manager\sub\nexus-instance-manager.exe",
            &[]
        ));
        assert!(!ok(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe",
            &[]
        ));
        assert!(!ok(
            r"C:\Program Files\nexus-instance-manager-evil\nexus-instance-manager.exe",
            &[]
        ));
    }

    #[test]
    fn trusted_programs_are_answered_by_full_path() {
        let tool = r"C:\dev\nexus-instance-manager\target\release\tool.exe";
        assert!(ok(tool, &[tool]));
        assert!(ok(&tool.to_uppercase(), &[tool]));
        assert!(!ok(r"C:\dev\other\tool.exe", &[tool]));
    }
}
