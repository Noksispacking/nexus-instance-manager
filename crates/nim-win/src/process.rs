//! The current process's own resource use.

use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};
use windows::core::Result;

pub struct Usage {
    pub working_set: u64,
    /// Commit charge: memory the process has allocated for itself.
    pub private_bytes: u64,
    pub handles: u32,
}

/// # Errors
///
/// When Windows cannot report the process's memory or handle count.
pub fn current() -> Result<Usage> {
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    let mut handles = 0u32;
    unsafe {
        // GetCurrentProcess returns a pseudo-handle that needs no closing.
        let process = GetCurrentProcess();
        GetProcessMemoryInfo(
            process,
            (&mut counters as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
            counters.cb,
        )?;
        GetProcessHandleCount(process, &mut handles)?;
    }
    Ok(Usage {
        working_set: counters.WorkingSetSize as u64,
        private_bytes: counters.PrivateUsage as u64,
        handles,
    })
}

/// The full path of the program process `pid` runs, as Windows has it
/// (`QueryFullProcessImageNameW`).
///
/// # Errors
///
/// When process `pid` cannot be opened (it ended, or this process lacks rights) or its
/// path read.
pub fn image_path(pid: u32) -> Result<std::path::PathBuf> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    use windows::core::PWSTR;
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut buffer = vec![0u16; 32_768];
        let mut len = buffer.len() as u32;
        let result = QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_WIN32,
            PWSTR(buffer.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(process);
        result?;
        Ok(std::path::PathBuf::from(String::from_utf16_lossy(
            &buffer[..len as usize],
        )))
    }
}

/// A process, kept open: its id is not another's while this lives.
pub struct Running(crate::handles::OwnedHandle);

impl Running {
    /// # Errors
    ///
    /// When process `pid` ended, or this process may not open it.
    pub fn open(pid: u32) -> Result<Self> {
        use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE};
        // SAFETY: a plain call; `OwnedHandle` closes the handle.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid)? };
        Ok(Self(crate::handles::OwnedHandle::new(handle)))
    }

    /// Whether it has ended, or ends within `wait`.
    pub fn ended(&self, wait: std::time::Duration) -> bool {
        use windows::Win32::Foundation::WAIT_OBJECT_0;
        use windows::Win32::System::Threading::WaitForSingleObject;
        let ms = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: the handle is open while `self` lives.
        unsafe { WaitForSingleObject(self.0.raw(), ms) == WAIT_OBJECT_0 }
    }
}

/// Ends every process but this one and `except` whose program is directly in
/// `folder`, and returns how many it ended. One that cannot be read or ended is
/// passed over.
///
/// # Errors
///
/// When the processes cannot be listed.
pub fn end_running_from(folder: &std::path::Path, except: Option<u32>) -> Result<usize> {
    end_where(except, |exe| {
        exe.parent()
            .is_some_and(|parent| crate::paths::same_folder(parent, folder))
    })
}

/// Ends every process but this one that runs one of `programs` (full paths), and
/// returns how many it ended. One that cannot be read or ended is passed over.
///
/// # Errors
///
/// When the processes cannot be listed.
pub fn end_running(programs: &[std::path::PathBuf]) -> Result<usize> {
    end_where(None, |exe| {
        programs
            .iter()
            .any(|program| crate::paths::same_folder(program, exe))
    })
}

fn end_where(except: Option<u32>, wanted: impl Fn(&std::path::Path) -> bool) -> Result<usize> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
    enable_debug_privilege();
    let mut pids = Vec::new();
    // SAFETY: `entry` has its size set as the calls need, and the snapshot
    // handle is closed once, here.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
        while more {
            pids.push(entry.th32ProcessID);
            more = Process32NextW(snapshot, &mut entry).is_ok();
        }
        let _ = CloseHandle(snapshot);
    }
    let mut ended = 0;
    for pid in pids {
        let there = pid != std::process::id()
            && Some(pid) != except
            && image_path(pid).is_ok_and(|exe| wanted(&exe));
        if !there {
            continue;
        }
        // SAFETY: the handle is opened here and closed once.
        unsafe {
            if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                if TerminateProcess(process, 1).is_ok() {
                    ended += 1;
                }
                let _ = CloseHandle(process);
            }
        }
    }
    Ok(ended)
}

/// Gives this process `SeDebugPrivilege`, so it can list the modules of a
/// service running as another account (as an elevated administrator can).
/// Best effort: when the token does not hold the privilege, the later call just
/// fails with access denied.
fn enable_debug_privilege() {
    use windows::Win32::Foundation::{CloseHandle, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::w;
    let mut token = windows::Win32::Foundation::HANDLE::default();
    // SAFETY: `token` is a valid local receiving the handle OpenProcessToken
    // opens on this process; it is closed before returning.
    unsafe {
        if OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return;
        }
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(None, w!("SeDebugPrivilege"), &mut luid).is_ok() {
            let privileges = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: `privileges` is a built TOKEN_PRIVILEGES with one entry,
            // which is exactly the buffer length given.
            let _ = AdjustTokenPrivileges(
                token,
                false,
                Some(&privileges),
                size_of::<TOKEN_PRIVILEGES>() as u32,
                None,
                None,
            );
        }
        let _ = CloseHandle(token);
    }
}

/// The file names of the DLLs and programs loaded in process `pid`, lowercased
/// (such as `termsrv.dll`).
///
/// # Errors
///
/// When the process cannot be read (it ended, or this process lacks rights).
pub fn module_names(pid: u32) -> Result<Vec<String>> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, MODULEENTRY32W, Module32FirstW, Module32NextW, TH32CS_SNAPMODULE,
        TH32CS_SNAPMODULE32,
    };
    enable_debug_privilege();
    let snapshot =
        unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPMODULE | TH32CS_SNAPMODULE32, pid)? };
    let mut names = Vec::new();
    let mut entry = MODULEENTRY32W {
        dwSize: size_of::<MODULEENTRY32W>() as u32,
        ..Default::default()
    };
    let mut more = unsafe { Module32FirstW(snapshot, &mut entry) };
    while more.is_ok() {
        let len = entry
            .szModule
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(entry.szModule.len());
        names.push(String::from_utf16_lossy(&entry.szModule[..len]).to_lowercase());
        more = unsafe { Module32NextW(snapshot, &mut entry) };
    }
    let _ = unsafe { CloseHandle(snapshot) };
    Ok(names)
}

#[cfg(test)]
mod tests {
    #[test]
    fn module_names_include_this_program() {
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_string_lossy().to_lowercase();
        assert!(
            super::module_names(std::process::id())
                .unwrap()
                .contains(&name)
        );
    }

    #[test]
    fn image_path_names_this_program() {
        let found = super::image_path(std::process::id()).unwrap();
        let exe = std::env::current_exe().unwrap();
        assert!(
            found
                .to_string_lossy()
                .eq_ignore_ascii_case(&exe.to_string_lossy())
        );
    }
}
