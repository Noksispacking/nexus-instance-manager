//! The System Restore point made before NIM is first installed. Without one, the
//! install stops before it changes anything.
//!
//! An update makes none: it replaces NIM's own programs, and every new restore point
//! takes room from the older ones, the one from before NIM among them.

use std::process::Command;

use nim_win::{paths, scm};

type BoxError = Box<dyn std::error::Error>;

/// The installer runs the same script (installer/nexus-instance-manager.iss).
const SCRIPT: &str = include_str!("../../../installer/restore-point.ps1");

/// Whether this is a first install: no version of NIM's service is there yet.
///
/// # Errors
///
/// When Windows cannot say which services there are.
pub fn is_first_install() -> Result<bool, BoxError> {
    Ok(scm::query_installed()?.is_none())
}

/// Makes the restore point, turning System Protection on for the Windows drive if it
/// is off. Returns what was done.
///
/// # Errors
///
/// When there is no new restore point: the install must not go on.
pub fn create() -> Result<String, BoxError> {
    let powershell = paths::windows_dir()?
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    // As a command, not a file: an execution policy cannot refuse it.
    let output = Command::new(powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            // UTF-8, or Windows' own words for an error come out garbled.
            "try { [Console]::OutputEncoding = [Text.Encoding]::UTF8 } catch { }; \
             & ([scriptblock]::Create($env:NIM_SCRIPT))",
        ])
        .env("NIM_SCRIPT", SCRIPT)
        .output()
        .map_err(|e| refusal(&format!("cannot start PowerShell: {e}")))?;
    let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() {
        return Ok(said);
    }
    let why = if said.is_empty() {
        String::from_utf8_lossy(&output.stderr).trim().to_owned()
    } else {
        said
    };
    Err(refusal(&why).into())
}

fn refusal(why: &str) -> String {
    format!(
        "Nothing was installed, because Windows could not make a System Restore point first: \
         {}. Search Start for \"Create a restore point\", turn protection on for the Windows \
         drive, and try again",
        why.trim_end_matches('.')
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_refusal_says_why_and_what_to_do() {
        let text = refusal("The service is disabled.");
        assert!(
            text.contains("first: The service is disabled. Search"),
            "{text}"
        );
        assert!(text.contains("Nothing was installed"), "{text}");
    }

    #[test]
    fn the_installer_makes_it_before_it_changes_anything() {
        let script = include_str!("../../../installer/nexus-instance-manager.iss");
        let prepare = script.split("function PrepareToInstall").nth(1).unwrap();
        let at = |text: &str| prepare.find(text).unwrap_or_else(|| panic!("{text}"));
        assert!(at("MakeRestorePoint") < at("InstallRuntime"));
        assert!(at("MakeRestorePoint") < at("StopPrograms"));
        assert!(script.contains("--restore-point-made"));
    }
}
