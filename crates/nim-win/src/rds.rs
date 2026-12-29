//! Read-only facts about the PC's Remote Desktop host: which processes listen on a
//! TCP port, which DLL the Remote Desktop service loads, and that file's version.
//! Nothing here changes the system.

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, MIB_TCP6ROW_OWNER_PID, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_LISTENER,
};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::core::{PCWSTR, w};

use crate::wide_path;

/// `AF_INET` and `AF_INET6`.
const IPV4: u32 = 2;
const IPV6: u32 = 23;

/// The Remote Desktop service.
const TERM_SERVICE: &str = "TermService";

/// Process ids of everything listening on TCP `port`, IPv4 and IPv6, without
/// repeats. Empty when nothing listens.
///
/// # Errors
///
/// When Windows cannot list the TCP listeners.
pub fn tcp_listeners(port: u16) -> windows::core::Result<Vec<u32>> {
    let mut pids = Vec::new();
    for family in [IPV4, IPV6] {
        let table = listener_table(family)?;
        if table.len() < 4 {
            continue;
        }
        let count = u32::from_ne_bytes(table[..4].try_into().unwrap_or_default()) as usize;
        // The rows start after the count, aligned for their u32 fields.
        let rows = &table[4..];
        for i in 0..count {
            let (local_port, pid) = if family == IPV4 {
                let size = size_of::<MIB_TCPROW_OWNER_PID>();
                let Some(bytes) = rows.get(i * size..(i + 1) * size) else {
                    break;
                };
                let row = unsafe {
                    bytes
                        .as_ptr()
                        .cast::<MIB_TCPROW_OWNER_PID>()
                        .read_unaligned()
                };
                (row.dwLocalPort, row.dwOwningPid)
            } else {
                let size = size_of::<MIB_TCP6ROW_OWNER_PID>();
                let Some(bytes) = rows.get(i * size..(i + 1) * size) else {
                    break;
                };
                let row = unsafe {
                    bytes
                        .as_ptr()
                        .cast::<MIB_TCP6ROW_OWNER_PID>()
                        .read_unaligned()
                };
                (row.dwLocalPort, row.dwOwningPid)
            };
            // The port is in network byte order in the low 16 bits.
            if u16::from_be(local_port as u16) == port && !pids.contains(&pid) {
                pids.push(pid);
            }
        }
    }
    Ok(pids)
}

fn listener_table(family: u32) -> windows::core::Result<Vec<u8>> {
    let mut size = 0u32;
    let mut table: Vec<u8> = Vec::new();
    // The table can grow between the size query and the read; try a few times.
    for _ in 0..4 {
        let pointer = (!table.is_empty()).then(|| table.as_mut_ptr().cast::<c_void>());
        let status = unsafe {
            GetExtendedTcpTable(
                pointer,
                &mut size,
                false,
                family,
                TCP_TABLE_OWNER_PID_LISTENER,
                0,
            )
        };
        if status == NO_ERROR.0 && !table.is_empty() {
            table.truncate(size as usize);
            return Ok(table);
        }
        if status != NO_ERROR.0 && status != ERROR_INSUFFICIENT_BUFFER.0 {
            return Err(windows::core::Error::from_hresult(
                windows::Win32::Foundation::WIN32_ERROR(status).to_hresult(),
            ));
        }
        table = vec![0u8; size as usize + 256];
        size = table.len() as u32;
    }
    Err(ERROR_INSUFFICIENT_BUFFER.into())
}

/// The DLL the Remote Desktop service (`TermService`) loads, as configured, with
/// environment variables expanded. `None` if it cannot be read.
pub fn service_dll() -> Option<String> {
    crate::scm::service_dll(TERM_SERVICE)
}

/// Windows' own Remote Desktop service DLL: `%SystemRoot%\System32\termsrv.dll`.
pub fn windows_service_dll() -> Option<String> {
    let root = std::env::var("SystemRoot").ok()?;
    Some(format!(r"{root}\System32\termsrv.dll"))
}

/// A file's version from its version resource, such as `10.0.26100.1882`. `None`
/// if it has none or cannot be read.
pub fn file_version(path: &Path) -> Option<String> {
    let path_w = wide_path(path);
    let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(path_w.as_ptr()), None) };
    if size == 0 {
        return None;
    }
    let mut data = vec![0u8; size as usize];
    unsafe {
        GetFileVersionInfoW(
            PCWSTR(path_w.as_ptr()),
            None,
            size,
            data.as_mut_ptr().cast(),
        )
    }
    .ok()?;
    let mut info: *mut c_void = std::ptr::null_mut();
    let mut len = 0u32;
    let found = unsafe { VerQueryValueW(data.as_ptr().cast(), w!("\\"), &mut info, &mut len) };
    if !found.as_bool() || info.is_null() || (len as usize) < size_of::<VS_FIXEDFILEINFO>() {
        return None;
    }
    let fixed = unsafe { info.cast::<VS_FIXEDFILEINFO>().read_unaligned() };
    Some(format!(
        "{}.{}.{}.{}",
        fixed.dwFileVersionMS >> 16,
        fixed.dwFileVersionMS & 0xffff,
        fixed.dwFileVersionLS >> 16,
        fixed.dwFileVersionLS & 0xffff
    ))
}
