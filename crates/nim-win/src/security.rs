#![deny(clippy::undocumented_unsafe_blocks)]

use std::ffi::c_void;
use std::path::Path;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, GetSecurityInfo,
    SDDL_REVISION_1, SE_FILE_OBJECT, SE_KERNEL_OBJECT, SetNamedSecurityInfoW,
};
use windows::Win32::Security::{
    ACL, DACL_SECURITY_INFORMATION, EqualSid, GetSecurityDescriptorDacl, GetTokenInformation,
    OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    SetKernelObjectSecurity, TOKEN_ELEVATION, TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY,
    TOKEN_USER, TokenElevation, TokenOwner, TokenUser,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, OpenProcess, OpenProcessToken, OpenThreadToken,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::core::{BOOL, Error, PCWSTR, Result};

use crate::{wide, wide_path};

/// A self-relative security descriptor parsed from SDDL, freed on drop.
pub struct SecurityDescriptor(PSECURITY_DESCRIPTOR);

// SAFETY: the descriptor is heap memory owned by this value, freed once on
// drop and never written after it is made.
unsafe impl Send for SecurityDescriptor {}
// SAFETY: as above: shared references only read it.
unsafe impl Sync for SecurityDescriptor {}

impl SecurityDescriptor {
    /// # Errors
    ///
    /// When `sddl` is not a valid security descriptor.
    pub fn from_sddl(sddl: &str) -> Result<Self> {
        let text = wide(sddl);
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: `text` is a NUL-terminated wide string that outlives the call; `descriptor`
        // is written with memory this value then owns.
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR(text.as_ptr()),
                SDDL_REVISION_1,
                &mut descriptor,
                None,
            )?;
        }
        Ok(Self(descriptor))
    }

    /// The whole descriptor, as the registry keeps one.
    pub(crate) fn as_bytes(&self) -> &[u8] {
        // SAFETY: `self.0` is a valid self-relative descriptor of that length, alive as
        // long as `self`.
        unsafe {
            std::slice::from_raw_parts(
                self.0.0.cast(),
                windows::Win32::Security::GetSecurityDescriptorLength(self.0) as usize,
            )
        }
    }

    pub(crate) fn as_ptr(&self) -> *mut c_void {
        self.0.0
    }

    /// Replaces the DACL of kernel object `handle` (which needs `WRITE_DAC`) with this
    /// descriptor's. Handles others have open already keep their rights.
    ///
    /// # Errors
    ///
    /// When Windows refuses to set it.
    pub fn apply_to_object(&self, handle: HANDLE) -> Result<()> {
        // SAFETY: `self.0` is a valid descriptor, alive for the call.
        unsafe { SetKernelObjectSecurity(handle, DACL_SECURITY_INFORMATION, self.0) }
    }

    /// Replaces the DACL of `path` with this descriptor's DACL, blocks inheritance
    /// from the parent, and propagates inheritable entries to existing children.
    ///
    /// # Errors
    ///
    /// When the descriptor has no DACL or Windows refuses to set it on `path`.
    pub fn apply_to_path(&self, path: &Path) -> Result<()> {
        let mut present = BOOL(0);
        let mut defaulted = BOOL(0);
        let mut dacl: *mut ACL = std::ptr::null_mut();
        // SAFETY: `self.0` is a valid descriptor; the DACL pointer written points into it and
        // lives as long as `self`.
        unsafe {
            GetSecurityDescriptorDacl(self.0, &mut present, &mut dacl, &mut defaulted)?;
        }
        if !present.as_bool() || dacl.is_null() {
            return Err(Error::from_hresult(
                windows::Win32::Foundation::E_INVALIDARG,
            ));
        }
        let name = wide_path(path);
        // SAFETY: `name` is NUL-terminated and `dacl` points into `self`, both alive for the
        // call.
        let status = unsafe {
            SetNamedSecurityInfoW(
                PCWSTR(name.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                None,
                None,
                Some(dacl),
                None,
            )
        };
        status.ok()
    }
}

impl Drop for SecurityDescriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW and freed
        // only here.
        unsafe {
            LocalFree(Some(HLOCAL(self.0.0)));
        }
    }
}

struct Token(HANDLE);

impl Token {
    fn current() -> Result<Self> {
        let mut handle = HANDLE::default();
        // SAFETY: the pseudo handle of this process is always valid; `handle` is written.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut handle)? };
        Ok(Self(handle))
    }
}

impl Drop for Token {
    fn drop(&mut self) {
        // SAFETY: the token was opened by `Token::current` and is closed only here.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Whether kernel object `handle` is owned by this process's user or by the
/// owner it gives new objects (for a service: SYSTEM or Administrators). An
/// object another user made, which this process merely opened or joined, is not.
///
/// # Errors
///
/// When the owner of `handle` or this process's token cannot be read.
pub fn owned_by_this_process(handle: HANDLE) -> Result<bool> {
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `owner` points into `descriptor`, which is freed below.
    let status = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            Some(&mut descriptor),
        )
    };
    status.ok()?;
    let token = Token::current()?;
    let ours = [TokenUser, TokenOwner].into_iter().any(|class| {
        token_sid(&token, class).is_ok_and(|mut buffer| {
            // Both start with the SID pointer.
            let sid = if class == TokenUser {
                // SAFETY: token_sid filled `buffer`, a u64-aligned buffer, with a TOKEN_USER
                // for this class.
                unsafe { (*(buffer.as_mut_ptr() as *const TOKEN_USER)).User.Sid }
            } else {
                // SAFETY: token_sid filled `buffer`, a u64-aligned buffer, with a TOKEN_OWNER
                // for this class.
                unsafe { (*(buffer.as_mut_ptr() as *const TOKEN_OWNER)).Owner }
            };
            // SAFETY: both SIDs are valid while their buffers live.
            unsafe { EqualSid(owner, sid) }.is_ok()
        })
    });
    // SAFETY: allocated by GetSecurityInfo.
    unsafe {
        LocalFree(Some(HLOCAL(descriptor.0)));
    }
    Ok(ours)
}

/// String SID of the owner of the file or folder at `path`, who may change who has access
/// to it whatever its access list says. Follows links.
///
/// # Errors
///
/// When there is nothing at `path` or its owner cannot be read.
pub fn owner_of_path(path: &Path) -> Result<String> {
    let name = wide_path(path);
    let mut owner = PSID::default();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: `name` is NUL-terminated and alive for the call; `owner` points into
    // `descriptor`, which is freed below.
    let status = unsafe {
        GetNamedSecurityInfoW(
            PCWSTR(name.as_ptr()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            None,
            None,
            &mut descriptor,
        )
    };
    status.ok()?;
    // SAFETY: the owner is valid while `descriptor` lives.
    let sid = unsafe { crate::sid::to_string(owner) }.ok_or_else(Error::from_thread);
    // SAFETY: allocated by GetNamedSecurityInfoW and freed only here, after its last use.
    unsafe {
        LocalFree(Some(HLOCAL(descriptor.0)));
    }
    sid
}

/// The token's `class` information (a structure that holds a SID), in an
/// aligned buffer.
fn token_sid(token: &Token, class: TOKEN_INFORMATION_CLASS) -> Result<Vec<u64>> {
    let mut needed = 0u32;
    // SAFETY: a size probe.
    unsafe {
        let _ = GetTokenInformation(token.0, class, None, 0, &mut needed);
    }
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    // SAFETY: the buffer is at least `needed` bytes.
    unsafe {
        GetTokenInformation(
            token.0,
            class,
            Some(buffer.as_mut_ptr().cast()),
            needed,
            &mut needed,
        )?;
    }
    Ok(buffer)
}

/// String SID of the user this process runs as, such as `S-1-5-21-...-1001`.
///
/// # Errors
///
/// When this process's token cannot be read.
pub fn current_user_sid() -> Result<String> {
    user_sid(&Token::current()?)
}

/// String SID of the user process `pid` runs as.
///
/// # Errors
///
/// When process `pid` ended, or this process may not read its token.
pub fn process_user_sid(pid: u32) -> Result<String> {
    // SAFETY: plain calls; the process handle is closed once, here, and the token by
    // `Token`.
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid)?;
        let mut token = HANDLE::default();
        let opened = OpenProcessToken(process, TOKEN_QUERY, &mut token);
        let _ = CloseHandle(process);
        opened?;
        user_sid(&Token(token))
    }
}

/// String SID of the user this thread impersonates.
pub(crate) fn impersonated_user_sid() -> Result<String> {
    let mut token = HANDLE::default();
    // SAFETY: the pseudo handle of this thread is always valid; `token` is written.
    // Opened as the process itself: the impersonated user may not open its own.
    unsafe { OpenThreadToken(GetCurrentThread(), TOKEN_QUERY, true, &mut token)? };
    user_sid(&Token(token))
}

fn user_sid(token: &Token) -> Result<String> {
    let buffer = token_sid(token, TokenUser)?;
    // SAFETY: token_sid filled `buffer`, u64-aligned, with a TOKEN_USER, whose SID points
    // into the same buffer.
    unsafe {
        let user = &*(buffer.as_ptr() as *const TOKEN_USER);
        crate::sid::to_string(user.User.Sid).ok_or_else(Error::from_thread)
    }
}

pub fn is_elevated() -> bool {
    let Ok(token) = Token::current() else {
        return false;
    };
    let mut elevation = TOKEN_ELEVATION::default();
    let mut bytes = 0u32;
    // SAFETY: `elevation` is a TOKEN_ELEVATION and its size is passed.
    let queried = unsafe {
        GetTokenInformation(
            token.0,
            TokenElevation,
            Some((&mut elevation as *mut TOKEN_ELEVATION).cast()),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut bytes,
        )
    };
    queried.is_ok() && elevation.TokenIsElevated != 0
}
