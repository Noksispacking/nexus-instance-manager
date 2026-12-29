//! What NIM's names on a PC were before its first public release. They are used only to
//! recognise an installation of such a version, so that `nexus-instance-manager-service
//! install` can take it over and `uninstall` can remove what is left of it. Nothing
//! new is made under these names, and nothing else in the source uses them.

/// The programs, data and user folders (`paths::FOLDER` now).
pub const FOLDER: &str = "HVDI";
/// The Windows service ([`SERVICE_NAME`](crate::SERVICE_NAME) now).
pub const SERVICE: &str = "HvdiService";
/// The programs, in the order of `paths::INSTALLED_PROGRAMS`.
pub const PROGRAMS: [&str; 4] = [
    "hvdi-service.exe",
    "hvdi-setup.exe",
    "hvdi-agent.exe",
    MANAGER_EXE,
];
/// The manager (`paths::MANAGER_EXE` now).
pub const MANAGER_EXE: &str = "hvdi.exe";
/// The Start menu shortcut.
pub const SHORTCUT: &str = "HVDI.lnk";
/// The entry in Windows' Installed apps list.
pub const APP_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\HVDI";
/// Start of the instances' Windows accounts
/// ([`ACCOUNT_PREFIX`](crate::instance::ACCOUNT_PREFIX) now). Instances made then
/// keep their account.
pub const ACCOUNT_PREFIX: &str = "hvdi-";
/// Told the service's secrets apart; secrets sealed with it are sealed again.
pub const SECRET_PURPOSE: &[u8] = b"hvdi-secret-v1";
/// The registry value that keeps the `ServiceDll` from before the Remote Desktop patch.
pub const PREVIOUS_SERVICE_DLL: &str = "ServiceDll.hvdi-before";
/// The description of the Remote Desktop patch's System Restore point.
pub const RESTORE_POINT: &str = "HVDI: Remote Desktop patch (TermWrap)";

/// `level`, a log filter from service.toml, with this version's module names.
pub fn log_filter(level: &str, service: &str) -> String {
    level
        .replace("hvdi_service", service)
        .replace("hvdi", "nim")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_filter_of_an_old_version_still_works() {
        assert_eq!(
            log_filter("info,hvdi_service=debug,hvdi_rdp=trace", "new"),
            "info,new=debug,nim_rdp=trace"
        );
        assert_eq!(
            log_filter("info,nim_win=debug", "new"),
            "info,nim_win=debug"
        );
    }
}
