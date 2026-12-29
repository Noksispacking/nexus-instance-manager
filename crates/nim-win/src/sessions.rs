//! Interactive sessions on this PC.

use std::ffi::c_void;
use std::ptr;

use windows::Win32::System::RemoteDesktop::{
    WTS_CONNECTSTATE_CLASS, WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFO_1W, WTSActive,
    WTSClientProtocolType, WTSConnectQuery, WTSConnected, WTSDisconnected, WTSDown,
    WTSEnumerateSessionsExW, WTSFreeMemory, WTSFreeMemoryExW, WTSINFOW, WTSIdle, WTSInit,
    WTSListen, WTSLogoffSession, WTSQuerySessionInformationW, WTSReset, WTSSessionInfo, WTSShadow,
    WTSTypeSessionInfoLevel1,
};
use windows::core::{PWSTR, Result};

pub struct Session {
    pub id: u32,
    pub state: &'static str,
    pub user: String,
    /// When the user signed in, in Unix milliseconds. Session ids are reused, so
    /// id and logon time together identify one session.
    pub logon_ms: Option<i64>,
}

/// 100-ns intervals between 1601-01-01 and 1970-01-01.
const FILETIME_UNIX_EPOCH: i64 = 116_444_736_000_000_000;

fn logon_ms(id: u32) -> Option<i64> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            id,
            WTSSessionInfo,
            &mut buffer,
            &mut bytes,
        )
        .ok()?;
    }
    if buffer.is_null() {
        return None;
    }
    let logon = if bytes as usize >= size_of::<WTSINFOW>() {
        // The buffer holds one WTSINFOW, allocated by WTS with suitable alignment.
        unsafe { (*buffer.0.cast::<WTSINFOW>()).LogonTime }
    } else {
        0
    };
    unsafe { WTSFreeMemory(buffer.0.cast::<c_void>()) };
    (logon > FILETIME_UNIX_EPOCH).then(|| (logon - FILETIME_UNIX_EPOCH) / 10_000)
}

const STATES: [(WTS_CONNECTSTATE_CLASS, &str); 10] = [
    (WTSActive, "Active"),
    (WTSConnected, "Connected"),
    (WTSConnectQuery, "Connecting"),
    (WTSShadow, "Shadow"),
    (WTSDisconnected, "Disconnected"),
    (WTSIdle, "Idle"),
    (WTSListen, "Listen"),
    (WTSReset, "Reset"),
    (WTSDown, "Down"),
    (WTSInit, "Init"),
];

/// How a session's client is connected (`WTSClientProtocolType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// The PC's own screen, or no client (the services session, listeners).
    Console,
    /// Remote Desktop.
    Rdp,
    /// Another value, as Windows gave it.
    Other(u16),
}

/// A session as the session manager lists it, signed in or not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDetails {
    pub id: u32,
    /// `Active`, `Disconnected`, `Listen`, ...; `Unknown` for a state this code
    /// does not name.
    pub state: &'static str,
    /// The window station, such as `Services`, `Console` or `RDP-Tcp#3`.
    pub station: String,
    /// Empty when nobody is signed in.
    pub user: String,
    pub domain: String,
    /// When the user signed in, in Unix milliseconds.
    pub logon_ms: Option<i64>,
    /// `None` when Windows did not say.
    pub protocol: Option<Protocol>,
}

/// The session manager's list, without the per-session queries.
fn enumerate() -> Result<Vec<SessionDetails>> {
    let mut level = 1u32;
    let mut info: *mut WTS_SESSION_INFO_1W = ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        WTSEnumerateSessionsExW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            &mut level,
            0,
            &mut info,
            &mut count,
        )?;
    }
    if info.is_null() {
        return Ok(Vec::new());
    }
    let entries = unsafe { std::slice::from_raw_parts(info, count as usize) };
    let sessions = entries
        .iter()
        .map(|s| SessionDetails {
            id: s.SessionId,
            state: STATES
                .iter()
                .find(|(state, _)| *state == s.State)
                .map_or("Unknown", |(_, name)| name),
            station: unsafe { to_string(s.pSessionName) },
            user: unsafe { to_string(s.pUserName) },
            domain: unsafe { to_string(s.pDomainName) },
            logon_ms: None,
            protocol: None,
        })
        .collect::<Vec<_>>();
    unsafe {
        let _ = WTSFreeMemoryExW(WTSTypeSessionInfoLevel1, info as *const c_void, count);
    }
    Ok(sessions)
}

/// Sessions with a signed-in user.
///
/// # Errors
///
/// When the session manager cannot list the sessions.
pub fn list() -> Result<Vec<Session>> {
    Ok(enumerate()?
        .into_iter()
        .filter(|s| !s.user.is_empty())
        .map(|s| Session {
            id: s.id,
            state: s.state,
            logon_ms: logon_ms(s.id),
            user: s.user,
        })
        .collect())
}

/// Every session: the services session (0), the console whether or not anyone is
/// signed in, listeners, and every Remote Desktop session. Read only; it finds
/// sessions and never creates or changes one.
///
/// # Errors
///
/// When the session manager cannot list the sessions. A detail that cannot be read
/// for one session (its logon time or protocol) is `None` instead.
pub fn list_all() -> Result<Vec<SessionDetails>> {
    Ok(enumerate()?
        .into_iter()
        .map(|mut s| {
            s.logon_ms = logon_ms(s.id);
            s.protocol = protocol(s.id);
            s
        })
        .collect())
}

fn protocol(id: u32) -> Option<Protocol> {
    let mut buffer = PWSTR::null();
    let mut bytes = 0u32;
    unsafe {
        WTSQuerySessionInformationW(
            Some(WTS_CURRENT_SERVER_HANDLE),
            id,
            WTSClientProtocolType,
            &mut buffer,
            &mut bytes,
        )
        .ok()?;
    }
    if buffer.is_null() {
        return None;
    }
    let value = if bytes as usize >= size_of::<u16>() {
        // The buffer holds one USHORT, allocated by WTS with suitable alignment.
        Some(unsafe { buffer.0.cast::<u16>().read() })
    } else {
        None
    };
    unsafe { WTSFreeMemory(buffer.0.cast::<c_void>()) };
    value.map(|v| match v {
        0 => Protocol::Console,
        2 => Protocol::Rdp,
        other => Protocol::Other(other),
    })
}

/// Every process on the PC: its id, session and image name. Uses the session manager's
/// list: no process is opened.
fn processes() -> Result<Vec<(u32, u32, String)>> {
    use windows::Win32::Foundation::ERROR_BAD_LENGTH;
    use windows::Win32::System::RemoteDesktop::{WTS_PROCESS_INFOW, WTSEnumerateProcessesW};

    let mut info: *mut WTS_PROCESS_INFOW = ptr::null_mut();
    let mut count = 0u32;
    // It fails when programs start while it makes the list: soon after, it works.
    let mut tries = 5;
    loop {
        let listed = unsafe {
            WTSEnumerateProcessesW(Some(WTS_CURRENT_SERVER_HANDLE), 0, 1, &mut info, &mut count)
        };
        match listed {
            Err(e) if tries > 1 && e.code() == ERROR_BAD_LENGTH.to_hresult() => {
                tries -= 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            listed => break listed?,
        }
    }
    if info.is_null() {
        return Ok(Vec::new());
    }
    let entries = unsafe { std::slice::from_raw_parts(info, count as usize) };
    let processes = entries
        .iter()
        .map(|p| {
            (p.ProcessId, p.SessionId, unsafe {
                to_string(p.pProcessName)
            })
        })
        .collect();
    unsafe { WTSFreeMemory(info.cast::<c_void>()) };
    Ok(processes)
}

/// The image names of the processes in session `id`, such as `dwm.exe`. Uses
/// the session manager's list: no process is opened.
///
/// # Errors
///
/// When the session manager cannot list the processes.
pub fn process_names(id: u32) -> Result<Vec<String>> {
    Ok(processes()?
        .into_iter()
        .filter(|&(_, session, _)| session == id)
        .map(|(_, _, name)| name)
        .collect())
}

/// Ends the processes in session `id` whose image name is one of `names`
/// (case ignored), and returns the names of those it ended.
///
/// # Errors
///
/// When the processes cannot be listed; one that cannot be ended is left out of the
/// result.
pub fn end_processes(id: u32, names: &[&str]) -> Result<Vec<String>> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    let targets = processes()?.into_iter().filter(|(_, session, name)| {
        *session == id && id != 0 && names.iter().any(|n| n.eq_ignore_ascii_case(name))
    });
    let mut ended = Vec::new();
    for (pid, _, name) in targets {
        let Ok(process) = (unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }) else {
            continue;
        };
        if unsafe { TerminateProcess(process, 1) }.is_ok() {
            ended.push(name);
        }
        unsafe {
            let _ = CloseHandle(process);
        }
    }
    Ok(ended)
}

/// Signs the session out and waits until it has ended.
///
/// # Errors
///
/// When Windows refuses to sign the session out.
pub fn log_off(id: u32) -> Result<()> {
    unsafe { WTSLogoffSession(Some(WTS_CURRENT_SERVER_HANDLE), id, true) }
}

unsafe fn to_string(p: PWSTR) -> String {
    if p.is_null() {
        String::new()
    } else {
        unsafe { String::from_utf16_lossy(p.as_wide()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_the_services_session() {
        let all = list_all().unwrap();
        let services = all.iter().find(|s| s.id == 0).expect("session 0");
        assert!(services.user.is_empty(), "{services:?}");
        assert_eq!(services.protocol, Some(Protocol::Console), "{services:?}");
        // `list` is `list_all` with a user, so it is never longer.
        let signed_in = list().unwrap();
        assert!(signed_in.len() <= all.len());
        assert!(signed_in.iter().all(|s| all.iter().any(|a| a.id == s.id)));
    }
}
