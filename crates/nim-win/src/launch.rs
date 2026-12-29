//! Starts a program in a signed-in user's session, as that user, on their
//! desktop. Only the service (LocalSystem) can do this; NIM uses it for
//! development tools that must run inside an instance's session.

use std::path::Path;
use std::ptr;

use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows::Win32::System::RemoteDesktop::WTSQueryUserToken;
use windows::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows::core::{PCWSTR, PWSTR, Result};

use crate::cmdline::command_line;
use crate::{wide, wide_path};

/// Starts `program` with `args` in session `session` as its signed-in user, with
/// that user's environment, in the program's folder. Returns the process id.
///
/// # Errors
///
/// When the session has no signed-in user or the process cannot be started as that user
/// (it needs the service's rights).
pub fn run_as_session_user(session: u32, program: &Path, args: &[String]) -> Result<u32> {
    let mut token = HANDLE::default();
    unsafe { WTSQueryUserToken(session, &mut token)? };
    let result = start(token, program, args);
    unsafe {
        let _ = CloseHandle(token);
    }
    result
}

fn start(token: HANDLE, program: &Path, args: &[String]) -> Result<u32> {
    let mut environment = ptr::null_mut();
    unsafe { CreateEnvironmentBlock(&mut environment, Some(token), false)? };
    let application = wide_path(program);
    let mut line = wide(&command_line(&program.to_string_lossy(), args));
    let folder = program.parent().map(wide_path);
    let mut desktop = wide(r"winsta0\default");
    let startup = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop.as_mut_ptr()),
        ..Default::default()
    };
    let mut process = PROCESS_INFORMATION::default();
    let started = unsafe {
        CreateProcessAsUserW(
            Some(token),
            PCWSTR(application.as_ptr()),
            Some(PWSTR(line.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_UNICODE_ENVIRONMENT | CREATE_NEW_CONSOLE,
            Some(environment.cast_const()),
            folder
                .as_ref()
                .map_or(PCWSTR::null(), |f| PCWSTR(f.as_ptr())),
            &startup,
            &mut process,
        )
    };
    unsafe {
        let _ = DestroyEnvironmentBlock(environment);
    }
    started?;
    unsafe {
        let _ = CloseHandle(process.hThread);
        let _ = CloseHandle(process.hProcess);
    }
    Ok(process.dwProcessId)
}
