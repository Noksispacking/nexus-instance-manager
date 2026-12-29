//! Security descriptors (SDDL) for NIM's pipe, data folder and shared frames.

use crate::instance::strip_account_prefix;

/// Rights a client gets on a pipe: FILE_GENERIC_READ | FILE_WRITE_DATA.
/// Deliberately excludes FILE_CREATE_PIPE_INSTANCE (part of GENERIC_WRITE), so the
/// user cannot create server instances of the pipe.
pub const PIPE_CLIENT_ACCESS: u32 = 0x0012_008B;

/// FILE_GENERIC_READ | FILE_EXECUTE.
const FOLDER_READ_ACCESS: u32 = 0x0012_00A9;

/// The manager's pipe: SYSTEM gets full control; every local user may connect, read
/// and write. Instance accounts are local users too, so the service also checks who
/// each client is ([`may_use_service`]).
pub const MANAGER_PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;0x0012008b;;;BU)";

/// Whether the Windows user `sid`, whose account is named `account` (without its
/// domain; `None` if Windows could not say), may use the service: SYSTEM and every
/// person on this PC, but no instance's account, whose programs must not control the
/// service that runs them.
///
/// # Errors
///
/// Why not, for the person and the log.
pub fn may_use_service(sid: &str, account: Option<&str>) -> Result<(), &'static str> {
    if sid == SYSTEM_SID {
        return Ok(());
    }
    // Local, domain and Microsoft accounts; Microsoft Entra ones.
    if validate_sid(sid).is_none()
        || !(sid.starts_with("S-1-5-21-") || sid.starts_with("S-1-12-1-"))
    {
        return Err("this Windows account is not a person's, so it cannot use the NIM service");
    }
    match account {
        None => Err("the NIM service cannot tell which Windows user this is"),
        Some(name) if strip_account_prefix(name).is_some() => Err(INSTANCE_ACCOUNT_REFUSED),
        Some(_) => Ok(()),
    }
}

/// What a manager opened inside an instance is told.
pub const INSTANCE_ACCOUNT_REFUSED: &str =
    "this Windows user is not allowed to use the NIM service: it is an instance's account";

/// LocalSystem.
pub const SYSTEM_SID: &str = "S-1-5-18";

/// The Administrators group, which owns what an elevated program makes.
pub const ADMINISTRATORS_SID: &str = "S-1-5-32-544";

/// SYSTEM only, for the secrets folder.
pub const SECRETS_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)";

/// Launcher downloads: SYSTEM and Administrators get full control; every local
/// user (instance accounts included) may read and run them, but not change them.
pub const DOWNLOADS_FOLDER_SDDL: &str =
    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x001200a9;;;BU)";

/// Downloaded updates, which the service runs as SYSTEM: SYSTEM and Administrators only.
pub const UPDATES_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";

/// The installed programs (`%ProgramFiles%\nexus-instance-manager`): SYSTEM and Administrators
/// get full control; every local user may read and run them, but not change
/// them, so nothing running unelevated can replace what the service starts.
pub const PROGRAM_FOLDER_SDDL: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x001200a9;;;BU)";

/// Returns `sid` if it is a well-formed string SID such as `S-1-5-21-1-2-3-1001`.
pub fn validate_sid(sid: &str) -> Option<&str> {
    let rest = sid.strip_prefix("S-")?;
    let parts: Vec<&str> = rest.split('-').collect();
    let well_formed = parts.len() >= 3
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
    well_formed.then_some(sid)
}

/// SYSTEM gets full control; `user_sid` may connect, read and write.
pub fn pipe_sddl(user_sid: &str) -> Option<String> {
    let sid = validate_sid(user_sid)?;
    Some(format!(
        "D:P(A;;GA;;;SY)(A;;0x{PIPE_CLIENT_ACCESS:08x};;;{sid})"
    ))
}

/// Shared frames: SYSTEM gets full control; `users` (SIDs; one that is not valid is
/// left out) may only open and read them.
pub fn frame_sddl<S: AsRef<str>>(users: &[S]) -> String {
    format!("D:P(A;;GA;;;SY){}", entries(users, "", "GR"))
}

/// An entry for each valid SID of `users`, allowing `rights`.
fn entries<S: AsRef<str>>(users: &[S], flags: &str, rights: &str) -> String {
    users
        .iter()
        .filter_map(|user| validate_sid(user.as_ref()))
        .map(|sid| format!("(A;{flags};{rights};;;{sid})"))
        .collect()
}

/// The signal that a shared frame changed: SYSTEM gets full control; `user_sid` may
/// only wait for it (`SYNCHRONIZE`), not set or reset it.
pub fn frame_ready_sddl(user_sid: &str) -> Option<String> {
    let sid = validate_sid(user_sid)?;
    Some(format!("D:P(A;;GA;;;SY)(A;;0x{SYNCHRONIZE:08x};;;{sid})"))
}

/// `SYNCHRONIZE`: the right to wait on an object.
const SYNCHRONIZE: u32 = 0x0010_0000;

/// SYSTEM and Administrators get full control; `users` (SIDs; one that is not valid
/// is left out) may read (for logs). Not every local user: instance accounts must
/// not. Inherited by everything created below the folder.
pub fn data_folder_sddl<S: AsRef<str>>(users: &[S]) -> String {
    let read = format!("0x{FOLDER_READ_ACCESS:08x}");
    format!(
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA){}",
        entries(users, "OICI", &read)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_read_only_for_the_users() {
        assert_eq!(
            frame_sddl(&["S-1-5-21-1-2-3-1001", "S-1-5-21-1-2-3-1002"]),
            "D:P(A;;GA;;;SY)(A;;GR;;;S-1-5-21-1-2-3-1001)(A;;GR;;;S-1-5-21-1-2-3-1002)"
        );
        // Injected or empty: left out.
        assert_eq!(
            frame_sddl(&["S-1-5-21-1)(A;;GA;;;WD", ""]),
            "D:P(A;;GA;;;SY)"
        );
    }

    #[test]
    fn people_may_use_the_service_and_instances_may_not() {
        let person = "S-1-5-21-1-2-3-1001";
        assert_eq!(may_use_service(person, Some("Alex")), Ok(()));
        assert_eq!(may_use_service("S-1-12-1-1-2-3-4", Some("Ana")), Ok(()));
        assert_eq!(may_use_service(SYSTEM_SID, None), Ok(()));
        for account in ["nim-demo-1", "NIM-DEMO-1", "nim-not a valid name"] {
            assert_eq!(
                may_use_service(person, Some(account)),
                Err(INSTANCE_ACCOUNT_REFUSED),
                "{account}"
            );
        }
        let old = format!("{}demo-1", crate::old_names::ACCOUNT_PREFIX);
        assert!(may_use_service(person, Some(&old)).is_err());
        assert!(may_use_service(person, None).is_err(), "nobody knows who");
        // Everyone, a service, a virtual account, junk.
        for sid in ["S-1-1-0", "S-1-5-19", "S-1-5-80-1-2-3-4-5", "S-1-5-21-1)("] {
            assert!(may_use_service(sid, Some("x")).is_err(), "{sid}");
        }
    }

    #[test]
    fn the_user_may_only_wait_for_frame_signals() {
        assert_eq!(
            frame_ready_sddl("S-1-5-21-1-2-3-1001").as_deref(),
            Some("D:P(A;;GA;;;SY)(A;;0x00100000;;;S-1-5-21-1-2-3-1001)")
        );
        assert_eq!(frame_ready_sddl("S-1-5-21-1)(A;;GA;;;WD"), None);
    }

    #[test]
    fn accepts_real_sids() {
        assert!(validate_sid("S-1-5-18").is_some());
        assert!(validate_sid("S-1-5-21-3623811015-3361044348-30300820-1013").is_some());
    }

    #[test]
    fn rejects_injection_and_junk() {
        for bad in [
            "",
            "S-1",
            "S-1-5-",
            "s-1-5-18",
            "S-1-5-18)(A;;GA;;;WD",
            "S-1-5-x",
        ] {
            assert!(validate_sid(bad).is_none(), "{bad}");
            assert!(pipe_sddl(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn builds_descriptors() {
        assert_eq!(
            pipe_sddl("S-1-5-21-1-2-3-1001").unwrap(),
            "D:P(A;;GA;;;SY)(A;;0x0012008b;;;S-1-5-21-1-2-3-1001)"
        );
        assert_eq!(
            MANAGER_PIPE_SDDL,
            format!("D:P(A;;GA;;;SY)(A;;0x{PIPE_CLIENT_ACCESS:08x};;;BU)")
        );
        assert_eq!(
            data_folder_sddl(&["S-1-5-21-1-2-3-1001"]),
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x001200a9;;;S-1-5-21-1-2-3-1001)"
        );
    }
}
