//! Authenticode: whether a file's signature is valid and trusted on this PC,
//! and who signed it. A file is signed either inside itself (embedded) or by a
//! signed catalog that lists its hash, as most of Windows' own files are.

use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::{HANDLE, HWND};
use windows::Win32::Security::Cryptography::Catalog::{
    CATALOG_INFO, CryptCATAdminAcquireContext2, CryptCATAdminCalcHashFromFileHandle2,
    CryptCATAdminEnumCatalogFromHash, CryptCATAdminReleaseCatalogContext,
    CryptCATAdminReleaseContext, CryptCATCatalogInfoFromContext,
};
use windows::Win32::Security::Cryptography::CertGetNameStringW;
use windows::Win32::Security::Cryptography::{
    BCRYPT_SHA256_ALGORITHM, CERT_NAME_SIMPLE_DISPLAY_TYPE,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_CATALOG_INFO, WINTRUST_DATA, WINTRUST_DATA_0,
    WINTRUST_FILE_INFO, WTD_CHOICE_CATALOG, WTD_CHOICE_FILE, WTD_REVOKE_NONE,
    WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE, WTHelperGetProvSignerFromChain,
    WTHelperProvDataFromStateData, WinVerifyTrust,
};
use windows::core::PCWSTR;

use crate::wide_path;

/// The display name of the certificate that signed `file`, once Windows has
/// checked the signature and that it chains to a root this PC trusts.
/// Revocation is not checked (it needs the network at every call); the
/// signer's name is what callers compare.
///
/// # Errors
///
/// When the file is not signed, its signature is not valid or not trusted, or the
/// signer's name cannot be read.
pub fn verified_signer(file: &Path) -> Result<String, String> {
    let path = wide_path(file);
    let mut info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path.as_ptr()),
        hFile: HANDLE::default(),
        pgKnownSubject: std::ptr::null_mut(),
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: WINTRUST_DATA_0 {
            pFile: &raw mut info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data` and `info` (and the path they point to) outlive both
    // calls; the state the first call keeps is released by the second.
    let status =
        unsafe { WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast()) };
    let signer = if status == 0 {
        // SAFETY: the state data is valid until it is closed below; the
        // signer and its chain belong to it, and are only read.
        unsafe { signer_name(data.hWVTStateData) }
    } else {
        Err(format!(
            "its signature is missing or not trusted ({})",
            windows::core::Error::from_hresult(windows::core::HRESULT(status))
        ))
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closing releases the state kept by the verify call.
    unsafe {
        WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast());
    }
    signer
}

/// How a file's trusted signature was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signature {
    /// Signed inside the file, by `signer`.
    Embedded { signer: String },
    /// Listed by hash in the system catalog `catalog`, which `signer` signed.
    Catalog { catalog: PathBuf, signer: String },
}

impl Signature {
    pub fn signer(&self) -> &str {
        match self {
            Self::Embedded { signer } | Self::Catalog { signer, .. } => signer,
        }
    }
}

/// Checks `file`'s embedded signature, then the system catalogs. Read only;
/// revocation is not checked, as in [`verified_signer`].
///
/// # Errors
///
/// When neither finds a valid, trusted signature: both reasons, in one message.
pub fn verify(file: &Path) -> Result<Signature, String> {
    let embedded = match verified_signer(file) {
        Ok(signer) => return Ok(Signature::Embedded { signer }),
        Err(e) => e,
    };
    match catalog_signer(file) {
        Ok((catalog, signer)) => Ok(Signature::Catalog { catalog, signer }),
        Err(catalog) => Err(format!("embedded: {embedded}; catalog: {catalog}")),
    }
}

/// Releases a catalog administrator context, and the catalog it found, on drop.
struct CatalogAdmin {
    admin: isize,
    catalog: isize,
}

impl Drop for CatalogAdmin {
    fn drop(&mut self) {
        // SAFETY: both handles came from the CryptCATAdmin calls below and are
        // released once, the catalog before the context it belongs to.
        unsafe {
            if self.catalog != 0 {
                let _ = CryptCATAdminReleaseCatalogContext(self.admin, self.catalog, 0);
            }
            let _ = CryptCATAdminReleaseContext(self.admin, 0);
        }
    }
}

/// The catalog that lists `file`'s hash and the display name of its signer, once
/// Windows has verified the catalog's signature and that `file` is the member it
/// lists. SHA-256 catalogs are searched first, then SHA-1 ones.
///
/// # Errors
///
/// When the file cannot be read or hashed, no catalog lists it, or the catalog's
/// signature is not valid or not trusted.
pub fn catalog_signer(file: &Path) -> Result<(PathBuf, String), String> {
    let opened = std::fs::File::open(file).map_err(|e| format!("cannot open it: {e}"))?;
    let handle = HANDLE(opened.as_raw_handle());
    let mut last = String::from("no catalog lists it");
    for algorithm in [BCRYPT_SHA256_ALGORITHM, PCWSTR::null()] {
        match catalog_with(file, handle, algorithm) {
            Ok(found) => return Ok(found),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn catalog_with(
    file: &Path,
    handle: HANDLE,
    algorithm: PCWSTR,
) -> Result<(PathBuf, String), String> {
    let mut admin = CatalogAdmin {
        admin: 0,
        catalog: 0,
    };
    // SAFETY: `admin.admin` is a valid out-parameter; `algorithm` is a static string
    // or null (SHA-1).
    unsafe { CryptCATAdminAcquireContext2(&raw mut admin.admin, None, algorithm, None, None) }
        .map_err(|e| format!("cannot open the catalog database: {e}"))?;
    let mut size = 0u32;
    // SAFETY: `handle` is an open file; the first call only asks for the size.
    unsafe { CryptCATAdminCalcHashFromFileHandle2(admin.admin, handle, &raw mut size, None, None) }
        .map_err(|e| format!("cannot hash it: {e}"))?;
    let mut hash = vec![0u8; size as usize];
    // SAFETY: `hash` holds `size` bytes, as Windows asked.
    unsafe {
        CryptCATAdminCalcHashFromFileHandle2(
            admin.admin,
            handle,
            &raw mut size,
            Some(hash.as_mut_ptr()),
            None,
        )
    }
    .map_err(|e| format!("cannot hash it: {e}"))?;
    hash.truncate(size as usize);
    // SAFETY: `hash` is the file's hash for this context.
    admin.catalog = unsafe { CryptCATAdminEnumCatalogFromHash(admin.admin, &hash, None, None) };
    if admin.catalog == 0 {
        return Err("no catalog lists it".into());
    }
    let mut info = CATALOG_INFO {
        cbStruct: size_of::<CATALOG_INFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a valid CATALOG_INFO with its size set.
    unsafe { CryptCATCatalogInfoFromContext(admin.catalog, &raw mut info, 0) }
        .map_err(|e| format!("cannot read the catalog's path: {e}"))?;
    let end = info
        .wszCatalogFile
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(info.wszCatalogFile.len());
    let catalog = PathBuf::from(String::from_utf16_lossy(&info.wszCatalogFile[..end]));

    // The member tag is the hash in upper-case hex.
    let tag: String = hash.iter().map(|b| format!("{b:02X}")).collect();
    let tag = crate::wide(&tag);
    let member = wide_path(file);
    let catalog_path = wide_path(&catalog);
    let mut member_info = WINTRUST_CATALOG_INFO {
        cbStruct: size_of::<WINTRUST_CATALOG_INFO>() as u32,
        dwCatalogVersion: 0,
        pcwszCatalogFilePath: PCWSTR(catalog_path.as_ptr()),
        pcwszMemberTag: PCWSTR(tag.as_ptr()),
        pcwszMemberFilePath: PCWSTR(member.as_ptr()),
        hMemberFile: handle,
        pbCalculatedFileHash: hash.as_mut_ptr(),
        cbCalculatedFileHash: hash.len() as u32,
        pcCatalogContext: std::ptr::null_mut(),
        hCatAdmin: admin.admin,
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_CATALOG,
        Anonymous: WINTRUST_DATA_0 {
            pCatalog: &raw mut member_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    // SAFETY: `data`, `member_info` and every buffer they point to (paths, tag,
    // hash) outlive both calls; the state the first call keeps is released by the
    // second.
    let status =
        unsafe { WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast()) };
    let signer = if status == 0 {
        // SAFETY: the state data is valid until it is closed below.
        unsafe { signer_name(data.hWVTStateData) }
    } else {
        Err(format!(
            "the catalog's signature is not trusted ({})",
            windows::core::Error::from_hresult(windows::core::HRESULT(status))
        ))
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    // SAFETY: as above; closing releases the state kept by the verify call.
    unsafe {
        WinVerifyTrust(HWND::default(), &raw mut action, (&raw mut data).cast());
    }
    signer.map(|signer| (catalog, signer))
}

/// # Safety
/// `state` is the state data of a successful verification, not yet closed.
unsafe fn signer_name(state: HANDLE) -> Result<String, String> {
    unsafe {
        let provider = WTHelperProvDataFromStateData(state);
        if provider.is_null() {
            return Err("no signature data".into());
        }
        let signer = WTHelperGetProvSignerFromChain(provider, 0, false, 0);
        if signer.is_null() || (*signer).csCertChain == 0 || (*signer).pasCertChain.is_null() {
            return Err("no signing certificate".into());
        }
        let cert = (*(*signer).pasCertChain).pCert;
        if cert.is_null() {
            return Err("no signing certificate".into());
        }
        let mut name = [0u16; 256];
        let written = CertGetNameStringW(
            cert,
            CERT_NAME_SIMPLE_DISPLAY_TYPE,
            0,
            None,
            Some(&mut name),
        );
        let end = (written as usize).saturating_sub(1).min(name.len());
        Ok(String::from_utf16_lossy(&name[..end]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_files_are_signed_by_microsoft() {
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let notepad = Path::new(&windows).join("System32").join("notepad.exe");
        // Catalog-signed system files have no embedded signature; take any
        // embedded one.
        let signed = [
            Path::new(&windows).join("explorer.exe"),
            notepad,
            Path::new(&windows)
                .join("System32")
                .join("WindowsPowerShell\\v1.0\\powershell.exe"),
        ]
        .into_iter()
        .find_map(|file| verified_signer(&file).ok());
        if let Some(signer) = signed {
            assert!(signer.contains("Microsoft"), "{signer}");
        }
    }

    #[test]
    fn windows_own_remote_desktop_dll_is_catalog_signed() {
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let termsrv = Path::new(&windows).join("System32").join("termsrv.dll");
        match verify(&termsrv).expect("termsrv.dll has a trusted signature") {
            Signature::Catalog { catalog, signer } => {
                assert!(signer.contains("Microsoft"), "{signer}");
                assert!(
                    catalog.extension().is_some_and(|e| e == "cat"),
                    "{catalog:?}"
                );
            }
            Signature::Embedded { signer } => assert!(signer.contains("Microsoft"), "{signer}"),
        }
    }

    #[test]
    fn unsigned_files_are_refused() {
        let file = std::env::temp_dir().join(format!("nim-unsigned-{}.exe", std::process::id()));
        std::fs::write(&file, b"MZ not a program").unwrap();
        assert!(verified_signer(&file).is_err());
        assert!(verify(&file).is_err());
        let _ = std::fs::remove_file(&file);
    }
}
