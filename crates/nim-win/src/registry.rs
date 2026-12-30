//! Registry values: `HKEY_LOCAL_MACHINE` DWORDs and strings, and values under an
//! account's hive in `HKEY_USERS`.

use std::time::Duration;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, HANDLE, WAIT_OBJECT_0, WIN32_ERROR,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, HKEY_USERS, KEY_NOTIFY, KEY_SET_VALUE, REG_BINARY,
    REG_DWORD, REG_EXPAND_SZ, REG_NOTIFY_CHANGE_LAST_SET, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE, RRF_RT_REG_BINARY, RRF_RT_REG_DWORD, RRF_RT_REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteKeyValueW, RegDeleteTreeW, RegGetValueW, RegNotifyChangeKeyValue,
    RegOpenKeyExW, RegSetValueExW,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{PCWSTR, Result};

use crate::wide;

/// Reads a DWORD, or `None` if the key or value does not exist.
pub fn read_dword(key: &str, value: &str) -> Option<u32> {
    let key = wide(key);
    let value = wide(value);
    let mut data = 0u32;
    let mut bytes = size_of::<u32>() as u32;
    unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&mut data as *mut u32).cast()),
            Some(&mut bytes as *mut u32),
        )
    }
    .is_ok()
    .then_some(data)
}

/// Reads a string (a `REG_EXPAND_SZ` expanded), or `None` if the key or value
/// does not exist.
pub fn read_string(key: &str, value: &str) -> Option<String> {
    read_string_in(HKEY_LOCAL_MACHINE, key, value)
}

/// As `read_string`, under `HKEY_CURRENT_USER`.
pub fn read_current_user_string(key: &str, value: &str) -> Option<String> {
    read_string_in(HKEY_CURRENT_USER, key, value)
}

fn read_string_in(base: HKEY, key: &str, value: &str) -> Option<String> {
    let key = wide(key);
    let value = wide(value);
    let mut bytes = 0u32;
    unsafe {
        RegGetValueW(
            base,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes as *mut u32),
        )
        .ok()
        .ok()?;
        // Expanding can need more room than the size first given.
        let mut data = vec![0u16; bytes as usize / 2 + 260];
        let mut bytes = (data.len() * 2) as u32;
        RegGetValueW(
            base,
            PCWSTR(key.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(data.as_mut_ptr().cast()),
            Some(&mut bytes as *mut u32),
        )
        .ok()
        .ok()?;
        let end = data.iter().position(|&c| c == 0).unwrap_or(data.len());
        Some(String::from_utf16_lossy(&data[..end]))
    }
}

/// Reads binary data, or `None` if the key or value does not exist.
///
/// # Errors
///
/// When it exists but cannot be read.
pub(crate) fn read_binary_in(base: HKEY, key: &str, value: &str) -> Result<Option<Vec<u8>>> {
    let key = wide(key);
    let value = wide(value);
    let mut data: Vec<u8> = Vec::new();
    loop {
        let mut bytes = data.len() as u32;
        // SAFETY: the names are NUL-terminated, and `bytes` is the size of `data`; with
        // none, Windows only says how much there is.
        let status = unsafe {
            RegGetValueW(
                base,
                PCWSTR(key.as_ptr()),
                PCWSTR(value.as_ptr()),
                RRF_RT_REG_BINARY,
                None,
                (!data.is_empty()).then_some(data.as_mut_ptr().cast()),
                Some(&mut bytes as *mut u32),
            )
        };
        if status == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if status != ERROR_MORE_DATA {
            status.ok()?;
            if bytes as usize <= data.len() {
                data.truncate(bytes as usize);
                return Ok(Some(data));
            }
        }
        // Grown, or changed since its size was asked.
        data = vec![0u8; bytes as usize];
    }
}

/// Writes a DWORD, creating the key if needed.
///
/// # Errors
///
/// When the key cannot be created or the value written.
pub fn write_dword(key: &str, value: &str, data: u32) -> Result<()> {
    set(
        HKEY_LOCAL_MACHINE,
        key,
        value,
        REG_DWORD,
        &data.to_le_bytes(),
    )
}

/// Writes a string, creating the key if needed.
///
/// # Errors
///
/// When the key cannot be created or the value written.
pub fn write_string(key: &str, value: &str, data: &str) -> Result<()> {
    set(HKEY_LOCAL_MACHINE, key, value, REG_SZ, &string_bytes(data))
}

/// Writes a string that may contain environment variables (`%SystemRoot%`, …),
/// as Windows' own service settings do (`ServiceDll` is a `REG_EXPAND_SZ`).
///
/// # Errors
///
/// When the key cannot be created or the value written.
pub fn write_expand_string(key: &str, value: &str, data: &str) -> Result<()> {
    set(
        HKEY_LOCAL_MACHINE,
        key,
        value,
        REG_EXPAND_SZ,
        &string_bytes(data),
    )
}

/// Deletes a value. Succeeds if it does not exist.
///
/// # Errors
///
/// When the value exists but cannot be deleted.
pub fn delete_value(key: &str, value: &str) -> Result<()> {
    delete(HKEY_LOCAL_MACHINE, key, value)
}

/// Deletes a key with everything in it. Succeeds if it does not exist.
///
/// # Errors
///
/// When the key exists but cannot be deleted.
pub fn delete_key(key: &str) -> Result<()> {
    delete_tree(HKEY_LOCAL_MACHINE, key)
}

/// A value under `HKEY_USERS\<root>`, where `root` is a loaded hive's name.
#[derive(Debug, Clone, Copy)]
pub enum UserData<'a> {
    Dword(u32),
    Text(&'a str),
    Binary(&'a [u8]),
}

/// Writes `HKEY_USERS\<root>\<key>\<value>`, creating the key if needed.
///
/// # Errors
///
/// When the key cannot be created or the value written.
pub fn write_user(root: &str, key: &str, value: &str, data: UserData<'_>) -> Result<()> {
    let key = format!(r"{root}\{key}");
    match data {
        UserData::Dword(d) => set(HKEY_USERS, &key, value, REG_DWORD, &d.to_le_bytes()),
        UserData::Text(t) => set(HKEY_USERS, &key, value, REG_SZ, &string_bytes(t)),
        UserData::Binary(b) => set(HKEY_USERS, &key, value, REG_BINARY, b),
    }
}

/// Deletes `HKEY_USERS\<root>\<key>\<value>`. Succeeds if it does not exist.
///
/// # Errors
///
/// When the value exists but cannot be deleted.
pub fn delete_user(root: &str, key: &str, value: &str) -> Result<()> {
    delete(HKEY_USERS, &format!(r"{root}\{key}"), value)
}

/// Watches a key's values without polling: `RegNotifyChangeKeyValue` with an
/// event, re-armed after each change. Used for `TermService`'s `ServiceDll`,
/// so a reverted Remote Desktop patch is repaired at once.
pub struct KeyWatch {
    key: HKEY,
    event: HANDLE,
}

impl KeyWatch {
    /// Watches a key under `HKEY_LOCAL_MACHINE` for value changes.
    ///
    /// # Errors
    ///
    /// When the key does not exist or cannot be opened for notifications.
    pub fn open(key: &str) -> Result<Self> {
        Self::open_in(HKEY_LOCAL_MACHINE, key)
    }

    fn open_in(base: HKEY, key: &str) -> Result<Self> {
        let key = wide(key);
        let mut handle = HKEY::default();
        // SAFETY: `handle` is a valid local the call writes once; the key name
        // outlives the call.
        unsafe { RegOpenKeyExW(base, PCWSTR(key.as_ptr()), None, KEY_NOTIFY, &mut handle) }.ok()?;
        // SAFETY: no security attributes or name; a plain auto-reset event.
        let event = match unsafe { CreateEventW(None, false, false, PCWSTR::null()) } {
            Ok(event) => event,
            Err(e) => {
                // SAFETY: `handle` was opened above and is closed once.
                let _ = unsafe { RegCloseKey(handle) };
                return Err(e);
            }
        };
        let watch = Self { key: handle, event };
        watch.arm()?;
        Ok(watch)
    }

    fn arm(&self) -> Result<()> {
        // SAFETY: `key` and `event` are open handles for as long as `self`
        // lives; the watch is one-shot and asynchronous, so the call returns
        // at once and marks the event on the next change.
        unsafe {
            RegNotifyChangeKeyValue(
                self.key,
                false,
                REG_NOTIFY_CHANGE_LAST_SET,
                Some(self.event),
                true,
            )
        }
        .ok()
    }

    /// Waits up to `timeout` for a value under the key to change. Returns
    /// `true` when one did (the watch then arms itself again), `false` on
    /// timeout or if Windows refuses the next watch.
    pub fn wait(&self, timeout: Duration) -> bool {
        let millis = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: `event` is a live auto-reset event handle from `CreateEventW`.
        let waited = unsafe { WaitForSingleObject(self.event, millis) };
        if waited != WAIT_OBJECT_0 {
            return false;
        }
        self.arm().is_ok()
    }
}

impl Drop for KeyWatch {
    fn drop(&mut self) {
        // SAFETY: both handles were opened in `open_in` and are closed once.
        unsafe {
            let _ = CloseHandle(self.event);
            let _ = RegCloseKey(self.key);
        }
    }
}

fn string_bytes(text: &str) -> Vec<u8> {
    wide(text).iter().flat_map(|c| c.to_le_bytes()).collect()
}

pub(crate) fn set(
    base: HKEY,
    key: &str,
    value: &str,
    kind: REG_VALUE_TYPE,
    data: &[u8],
) -> Result<()> {
    let key = wide(key);
    let value = wide(value);
    let mut handle = HKEY::default();
    unsafe {
        RegCreateKeyExW(
            base,
            PCWSTR(key.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut handle,
            None,
        )
        .ok()?;
        let result = RegSetValueExW(handle, PCWSTR(value.as_ptr()), None, kind, Some(data)).ok();
        let _ = RegCloseKey(handle);
        result
    }
}

pub(crate) fn delete(base: HKEY, key: &str, value: &str) -> Result<()> {
    let key = wide(key);
    let value = wide(value);
    let status: WIN32_ERROR =
        unsafe { RegDeleteKeyValueW(base, PCWSTR(key.as_ptr()), PCWSTR(value.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        status.ok()
    }
}

pub(crate) fn delete_tree(base: HKEY, key: &str) -> Result<()> {
    let key = wide(key);
    let status: WIN32_ERROR = unsafe { RegDeleteTreeW(base, PCWSTR(key.as_ptr())) };
    if status == ERROR_FILE_NOT_FOUND {
        Ok(())
    } else {
        status.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_watch_notices_a_value_change() {
        let key = format!(r"Software\NIM-watch-test-{}", std::process::id());
        set(
            HKEY_CURRENT_USER,
            &key,
            "Probe",
            REG_DWORD,
            &0u32.to_le_bytes(),
        )
        .unwrap();
        let watch = KeyWatch::open_in(HKEY_CURRENT_USER, &key).unwrap();
        let writer_key = key.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            set(
                HKEY_CURRENT_USER,
                &writer_key,
                "Probe",
                REG_DWORD,
                &1u32.to_le_bytes(),
            )
            .unwrap();
        });
        assert!(watch.wait(Duration::from_secs(5)), "the change was noticed");
        writer.join().unwrap();
        assert!(
            !watch.wait(Duration::from_millis(50)),
            "nothing else changed"
        );
        let key_w = wide(&key);
        // SAFETY: an open scratch key under HKCU, removed once.
        unsafe {
            let _ = windows::Win32::System::Registry::RegDeleteTreeW(
                HKEY_CURRENT_USER,
                PCWSTR(key_w.as_ptr()),
            );
        }
    }

    #[test]
    fn delete_tree_takes_the_key_and_is_fine_without_it() {
        let key = format!(r"Software\NIM-delete-test-{}", std::process::id());
        let inner = format!(r"{key}\Inner");
        set(
            HKEY_CURRENT_USER,
            &inner,
            "Probe",
            REG_SZ,
            &string_bytes("x"),
        )
        .unwrap();
        assert!(read_current_user_string(&inner, "Probe").is_some());
        delete_tree(HKEY_CURRENT_USER, &key).unwrap();
        assert!(read_current_user_string(&inner, "Probe").is_none());
        delete_tree(HKEY_CURRENT_USER, &key).unwrap();
    }
}
