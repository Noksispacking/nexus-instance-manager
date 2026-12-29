//! Running a program with administrator rights from an unelevated one: Windows
//! shows its UAC prompt, and the caller waits for the program to finish.

use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, HWND};
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::UI::Shell::{
    SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{SW_HIDE, SW_SHOWNORMAL};
use windows::core::{PCWSTR, w};

use crate::{wide, wide_path};

/// Why an elevated program did not run to the end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ElevateError {
    /// The person answered No on the UAC prompt.
    Cancelled,
    Failed(String),
}

impl std::fmt::Display for ElevateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("the administrator prompt was cancelled"),
            Self::Failed(e) => f.write_str(e),
        }
    }
}

/// Starts `program` with `parameters` as administrator, in a window of its own,
/// and does not wait for it: for a program that goes on after this one ends.
///
/// # Errors
///
/// When the program cannot be started (the UAC prompt was declined, or it does not
/// exist).
pub fn start_elevated(program: &Path, parameters: &str) -> Result<(), ElevateError> {
    let file = wide_path(program);
    let parameters = wide(parameters);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOASYNC,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| start_error(program, &e))
}

fn start_error(program: &Path, e: &windows::core::Error) -> ElevateError {
    if e.code() == ERROR_CANCELLED.to_hresult() {
        ElevateError::Cancelled
    } else {
        ElevateError::Failed(format!("cannot start {}: {e}", program.display()))
    }
}

/// Runs `program` with `parameters` (one command-line string, each argument quoted
/// as needed) as administrator, with no window, and waits for it. `owner` is the
/// window the UAC prompt belongs to (a raw `HWND`), so it comes up in front of it.
/// Returns the program's exit code.
///
/// # Errors
///
/// When the program cannot be started (the UAC prompt was declined, or it does not
/// exist) or its exit code cannot be read.
pub fn run_elevated(
    program: &Path,
    parameters: &str,
    owner: Option<isize>,
) -> Result<u32, ElevateError> {
    let file = wide_path(program);
    let parameters = wide(parameters);
    let directory = program.parent().map(wide_path);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC,
        hwnd: HWND(owner.unwrap_or(0) as *mut _),
        lpVerb: w!("runas"),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: PCWSTR(parameters.as_ptr()),
        lpDirectory: directory
            .as_ref()
            .map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_HIDE.0,
        ..Default::default()
    };
    if let Err(e) = unsafe { ShellExecuteExW(&mut info) } {
        return Err(start_error(program, &e));
    }
    if info.hProcess.is_invalid() {
        return Err(ElevateError::Failed(format!(
            "{} started without a process to wait for",
            program.display()
        )));
    }
    let mut code = 0u32;
    let result = unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code)
    };
    unsafe {
        let _ = CloseHandle(info.hProcess);
    }
    result.map_err(|e| ElevateError::Failed(format!("cannot read its exit code: {e}")))?;
    Ok(code)
}
