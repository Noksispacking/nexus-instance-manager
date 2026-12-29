//! Secrets encrypted with DPAPI for the account the process runs as (SYSTEM in the
//! service), and random bytes from the system RNG.

use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom, CRYPT_INTEGER_BLOB,
    CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};
use windows::core::{PCWSTR, Result};
use zeroize::Zeroize;
pub use zeroize::Zeroizing;

/// Random bytes, wiped when dropped (they usually become a password or key).
///
/// # Errors
///
/// When Windows' random number generator fails.
pub fn random_bytes(len: usize) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(vec![0u8; len]);
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.ok()?;
    Ok(bytes)
}

fn blob(data: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr() as *mut u8,
    }
}

/// Copies DPAPI's output out, wipes DPAPI's copy and frees it.
unsafe fn take(output: CRYPT_INTEGER_BLOB) -> Zeroizing<Vec<u8>> {
    // SAFETY: DPAPI allocated `cbData` bytes at `pbData` with LocalAlloc for
    // the caller, who frees them once.
    unsafe {
        let allocated = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
        let data = Zeroizing::new(allocated.to_vec());
        allocated.zeroize();
        LocalFree(Some(HLOCAL(output.pbData.cast())));
        data
    }
}

/// # Errors
///
/// When DPAPI cannot seal the data.
pub fn protect(plain: &[u8]) -> Result<Vec<u8>> {
    protect_with(plain, false)
}

/// With `local_machine`, any account on this PC can open it; otherwise only the
/// account the process runs as.
///
/// # Errors
///
/// When DPAPI cannot seal the data.
pub fn protect_with(plain: &[u8], local_machine: bool) -> Result<Vec<u8>> {
    seal(plain, None, local_machine)
}

/// The opened secret, wiped when dropped.
///
/// # Errors
///
/// When DPAPI cannot open the data: damaged, or sealed for another account or PC.
pub fn unprotect(sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    open(sealed, None)
}

/// [`protect`] with DPAPI's optional entropy: opening it needs the same bytes
/// as well as the account's key.
///
/// # Errors
///
/// When DPAPI cannot seal the data.
pub fn protect_with_entropy(plain: &[u8], entropy: &[u8]) -> Result<Vec<u8>> {
    seal(plain, Some(entropy), false)
}

/// Opens what [`protect_with_entropy`] sealed with `entropy`.
///
/// # Errors
///
/// When DPAPI cannot open the data: damaged, sealed for another account or PC, or with
/// other entropy.
pub fn unprotect_with_entropy(sealed: &[u8], entropy: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    open(sealed, Some(entropy))
}

fn seal(plain: &[u8], entropy: Option<&[u8]>, local_machine: bool) -> Result<Vec<u8>> {
    let input = blob(plain);
    let entropy = entropy.map(blob);
    let mut output = CRYPT_INTEGER_BLOB::default();
    let mut flags = CRYPTPROTECT_UI_FORBIDDEN;
    if local_machine {
        flags |= CRYPTPROTECT_LOCAL_MACHINE;
    }
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            entropy.as_ref().map(std::ptr::from_ref),
            None,
            None,
            flags,
            &mut output,
        )?;
        // Sealed data is not secret: the plain `Vec` is handed out.
        Ok(std::mem::take(&mut *take(output)))
    }
}

fn open(sealed: &[u8], entropy: Option<&[u8]>) -> Result<Zeroizing<Vec<u8>>> {
    let input = blob(sealed);
    let entropy = entropy.map(blob);
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            entropy.as_ref().map(std::ptr::from_ref),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
        Ok(take(output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entropy_is_needed_to_open() {
        let sealed = protect_with_entropy(b"secret", b"key one").unwrap();
        assert_eq!(
            *unprotect_with_entropy(&sealed, b"key one").unwrap(),
            b"secret"
        );
        assert!(unprotect_with_entropy(&sealed, b"key two").is_err());
        assert!(unprotect(&sealed).is_err());
        let plain = protect(b"secret").unwrap();
        assert_eq!(*unprotect(&plain).unwrap(), b"secret");
    }
}
