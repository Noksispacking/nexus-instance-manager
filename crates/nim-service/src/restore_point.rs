//! The System Restore point made before NIM is first installed. Without one, the
//! install stops before it changes anything, unless the person goes on without.
//!
//! An update makes none: it replaces NIM's own programs, and every new restore point
//! takes room from the older ones, the one from before NIM among them.

use std::process::Command;

use nim_core::host::{NO_RESTORE_POINT, TURN_PROTECTION_ON};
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

/// The script's exit code when System Protection is off for the Windows drive.
const PROTECTION_OFF: i32 = 3;

/// Makes the restore point. Returns what was done. The script itself stops waiting for
/// Windows after five minutes.
///
/// # Errors
///
/// When there is no new restore point: the install must not go on by itself.
pub fn create() -> Result<String, BoxError> {
    run(SCRIPT)
}

fn run(script: &str) -> Result<String, BoxError> {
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
        .env("NIM_SCRIPT", script)
        .output()
        .map_err(|e| refusal(&format!("cannot start PowerShell: {e}"), false))?;
    let said = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() {
        return Ok(said);
    }
    let why = if said.is_empty() {
        String::from_utf8_lossy(&output.stderr).trim().to_owned()
    } else {
        said
    };
    let off = output.status.code() == Some(PROTECTION_OFF);
    Err(refusal(&why, off).into())
}

fn refusal(why: &str, protection_off: bool) -> String {
    let why = why.trim_end_matches('.');
    if protection_off {
        format!("{NO_RESTORE_POINT}: {why}. {TURN_PROTECTION_ON}. Then try again")
    } else {
        format!("{NO_RESTORE_POINT}: {why}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the real script with `stubs` in the place of Windows' own commands, so that
    /// it neither looks at this PC's settings nor makes a restore point.
    fn run_with(stubs: &str) -> Result<String, String> {
        let marker = "# (test stand-ins)";
        assert!(SCRIPT.contains(marker));
        let defaults = "function Test-Server { $false }
            function Test-Protection { $true }
            $script:points = @()
            function Get-ComputerRestorePoint { $script:points }
            function Checkpoint-Computer {
                param($Description, $RestorePointType)
                $script:points += [pscustomobject]@{ SequenceNumber = 8; Description = $Description }
            }
";
        let script = SCRIPT
            .replace(marker, &format!("{defaults}{stubs}"))
            .replace("$Limit = 300", "$Limit = 20")
            // Not this PC's settings: a key that is not there.
            .replace(
                r"$Settings = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\SystemRestore'",
                r"$Settings = 'HKCU:\Software\NimTest\Missing'",
            );
        assert!(script.contains("$Limit = 20") && script.contains("NimTest"));
        run(&script).map_err(|e| e.to_string())
    }

    #[test]
    fn a_restore_point_is_made_and_named() {
        assert_eq!(run_with("").unwrap(), "System Restore point #8 was made.");
    }

    #[test]
    fn windows_server_needs_none() {
        let said = run_with("function Test-Server { $true }").unwrap();
        assert!(said.contains("Windows Server"), "{said}");
    }

    #[test]
    fn protection_that_is_off_says_how_to_turn_it_on() {
        // Nothing is tried, and it is not turned on behind the person's back.
        let error = run_with(
            "function Test-Protection { $false }
             function Checkpoint-Computer { throw 'tried anyway' }",
        )
        .unwrap_err();
        assert!(error.starts_with(NO_RESTORE_POINT), "{error}");
        assert!(error.contains("System Protection is off"), "{error}");
        assert!(error.contains(TURN_PROTECTION_ON), "{error}");
        assert!(!SCRIPT.contains("Enable-ComputerRestore"));
    }

    #[test]
    fn protection_is_read_for_the_windows_drive_alone() {
        let c = r"'\\?\Volume{0a1b}\:(C%3A)'";
        let d = r"'\\?\Volume{2c3d}\:(D%3A)'";
        let cases = [
            (format!("1 @({c}) 'C'"), "True"),
            (format!("1 @({d}, {c}) 'c'"), "True"),
            (format!("$null @({c}) 'C'"), "True"),
            // On for another drive only, or listed while everything is off.
            (format!("1 @({d}) 'C'"), "False"),
            (format!("0 @({c}) 'C'"), "False"),
            // Never listed: the older value says it.
            ("1 $null 'C'".to_owned(), "True"),
            ("$null $null 'C'".to_owned(), "False"),
        ];
        let calls: Vec<String> = cases
            .iter()
            .map(|(values, _)| format!("(Test-Listed {values})"))
            .collect();
        let error = run_with(&format!(
            "function Checkpoint-Computer {{ throw (@({}) -join ' ') }}",
            calls.join(", ")
        ))
        .unwrap_err();
        let expected: Vec<&str> = cases.iter().map(|(_, on)| *on).collect();
        assert!(error.ends_with(&expected.join(" ")), "{error}");
    }

    #[test]
    fn windows_own_reason_is_kept() {
        let error = run_with("function Checkpoint-Computer { throw 'The service is disabled.' }")
            .unwrap_err();
        assert_eq!(
            error,
            format!("{NO_RESTORE_POINT}: The service is disabled")
        );
    }

    #[test]
    fn an_error_without_words_still_says_something() {
        let error = run_with("function Checkpoint-Computer { throw ' ' }").unwrap_err();
        assert!(error.contains("Windows gave no reason"), "{error}");
    }

    #[test]
    fn a_command_that_never_ends_is_given_up_on() {
        let started = std::time::Instant::now();
        let error =
            run_with("function Checkpoint-Computer { Start-Sleep -Seconds 600 }").unwrap_err();
        assert!(error.contains("did not finish"), "{error}");
        assert!(started.elapsed() < std::time::Duration::from_secs(60));
    }

    #[test]
    fn a_success_without_a_restore_point_is_a_failure() {
        let error = run_with("function Checkpoint-Computer { }").unwrap_err();
        assert!(error.contains("is not there"), "{error}");
    }

    #[test]
    fn the_installer_makes_it_before_it_changes_anything() {
        let script = include_str!("../../../installer/nexus-instance-manager.iss");
        let prepare = script.split("function PrepareToInstall").nth(1).unwrap();
        let at = |text: &str| prepare.find(text).unwrap_or_else(|| panic!("{text}"));
        assert!(at("RestorePointOrGoOn") < at("InstallRuntime"));
        assert!(at("RestorePointOrGoOn") < at("StopPrograms"));
        assert!(script.contains("--restore-point-made"));
        // A 32-bit Setup would open the 32-bit one, without the System Protection tab.
        assert!(script.lines().any(|line| line == "SetupArchitecture=x64"));
        assert!(script.contains(r"{sys}\SystemPropertiesProtection.exe"));
    }
}
