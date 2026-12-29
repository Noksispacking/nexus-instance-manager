//! The `VS_VERSIONINFO` resource (`RT_VERSION`): a binary file and product version,
//! and a table of text values such as `CompanyName` and `FileDescription`.
//!
//! Parsed from the resource's bytes, so it works on any platform and on a file
//! that Windows would refuse to load. Layout:
//! <https://learn.microsoft.com/en-us/windows/win32/menurc/vs-versioninfo>.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::pe::PeError;

/// `VS_FIXEDFILEINFO.dwSignature`.
const FIXED_SIGNATURE: u32 = 0xFEEF_04BD;
/// Size of `VS_FIXEDFILEINFO`: thirteen `DWORD`s.
const FIXED_SIZE: usize = 52;
/// Nesting deeper than `VS_VERSIONINFO > StringFileInfo > StringTable > String`
/// is not part of the format; stop there.
const MAX_DEPTH: usize = 4;
/// Text values kept, at most; real files have about a dozen.
const MAX_STRINGS: usize = 64;

/// A version such as `10.0.26100.1882`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FourPart(pub u16, pub u16, pub u16, pub u16);

impl FourPart {
    /// From the `MS` and `LS` halves `VS_FIXEDFILEINFO` stores.
    pub fn from_halves(ms: u32, ls: u32) -> Self {
        Self(
            (ms >> 16) as u16,
            (ms & 0xffff) as u16,
            (ls >> 16) as u16,
            (ls & 0xffff) as u16,
        )
    }
}

impl fmt::Display for FourPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}.{}", self.0, self.1, self.2, self.3)
    }
}

/// What a version resource says about its file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    /// From `VS_FIXEDFILEINFO`; `None` when the resource has no fixed part.
    pub file_version: Option<FourPart>,
    pub product_version: Option<FourPart>,
    /// `dwFileFlags & dwFileFlagsMask`: `VS_FF_DEBUG` 0x1, `VS_FF_PRERELEASE` 0x2,
    /// `VS_FF_PATCHED` 0x4, `VS_FF_PRIVATEBUILD` 0x8, `VS_FF_SPECIALBUILD` 0x20.
    pub file_flags: u32,
    /// `dwFileOS`, such as `VOS_NT_WINDOWS32` (0x40004).
    pub file_os: u32,
    /// `dwFileType`: 1 application, 2 DLL, 3 driver, ...
    pub file_type: u32,
    /// The first string table's values in file order, such as
    /// `("CompanyName", "Microsoft Corporation")`.
    pub strings: Vec<(String, String)>,
    /// The first string table's language and code page, such as `040904B0`.
    pub string_table: Option<String>,
}

impl VersionInfo {
    /// The value of the text entry `key` (case ignored), if there is one.
    pub fn string(&self, key: &str) -> Option<&str> {
        self.strings
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(key))
            .map(|(_, v)| v.as_str())
    }
}

/// One node of the resource: `wLength`, `wValueLength`, `wType`, `szKey`, its
/// value, then its children.
struct Block<'a> {
    key: String,
    /// 1 = text, 0 = binary.
    text: bool,
    value: &'a [u8],
    children: &'a [u8],
}

fn read_u16(data: &[u8], at: usize) -> Option<u16> {
    data.get(at..at.checked_add(2)?)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
}

fn read_u32(data: &[u8], at: usize) -> Option<u32> {
    data.get(at..at.checked_add(4)?)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn align4(n: usize) -> usize {
    n.saturating_add(3) & !3
}

/// A NUL-terminated UTF-16 string starting at `at`; the text and the offset just
/// past its terminator.
fn wide_string(data: &[u8], at: usize) -> Result<(String, usize), PeError> {
    let mut units = Vec::new();
    let mut pos = at;
    loop {
        let unit = read_u16(data, pos)
            .ok_or_else(|| PeError::Malformed("version resource key has no terminator".into()))?;
        pos += 2;
        if unit == 0 {
            return Ok((String::from_utf16_lossy(&units), pos));
        }
        units.push(unit);
    }
}

/// The block at the start of `data`, which is cut to the block's `wLength`.
fn block(data: &[u8]) -> Result<Block<'_>, PeError> {
    let length = read_u16(data, 0).ok_or(PeError::Truncated {
        what: "version resource block",
    })? as usize;
    if length < 6 || length > data.len() {
        return Err(PeError::Malformed(format!(
            "version resource block of {length} bytes in {} available",
            data.len()
        )));
    }
    let data = &data[..length];
    let value_length = read_u16(data, 2).unwrap_or(0) as usize;
    let text = read_u16(data, 4).unwrap_or(0) == 1;
    let (key, after_key) = wide_string(data, 6)?;
    let value_start = align4(after_key).min(length);
    // Text values count UTF-16 units, binary ones bytes. Some linkers get the
    // count wrong, so never trust it past the block's end.
    let value_bytes = if text { value_length * 2 } else { value_length };
    let value_end = value_start.saturating_add(value_bytes).min(length);
    let children_start = align4(value_end).min(length);
    Ok(Block {
        key,
        text,
        value: &data[value_start..value_end],
        children: &data[children_start..],
    })
}

/// The blocks laid end to end in `data`, each 4-byte aligned. Stops at the first
/// one that does not parse.
fn children(data: &[u8]) -> impl Iterator<Item = Block<'_>> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        let rest = data.get(pos..).filter(|r| r.len() >= 6)?;
        let length = read_u16(rest, 0)? as usize;
        let child = block(rest).ok()?;
        pos = align4(pos + length.max(1));
        Some(child)
    })
}

fn text_value(block: &Block<'_>) -> String {
    let units: Vec<u16> = block
        .value
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}

/// Parses a `VS_VERSIONINFO` resource.
///
/// # Errors
///
/// [`PeError::Truncated`] or [`PeError::Malformed`] when the root block or its key
/// cannot be read, or the key is not `VS_VERSION_INFO`. A malformed fixed part or
/// string table is left out rather than failing the whole resource.
pub fn parse_version_resource(bytes: &[u8]) -> Result<VersionInfo, PeError> {
    let root = block(bytes)?;
    if root.key != "VS_VERSION_INFO" {
        return Err(PeError::Malformed(format!(
            "version resource key is {:?}, not VS_VERSION_INFO",
            root.key
        )));
    }
    let mut info = VersionInfo::default();
    if root.value.len() >= FIXED_SIZE && read_u32(root.value, 0) == Some(FIXED_SIGNATURE) {
        let dword = |i: usize| read_u32(root.value, i * 4).unwrap_or(0);
        info.file_version = Some(FourPart::from_halves(dword(2), dword(3)));
        info.product_version = Some(FourPart::from_halves(dword(4), dword(5)));
        info.file_flags = dword(7) & dword(6);
        info.file_os = dword(8);
        info.file_type = dword(9);
    }
    collect_strings(root.children, 1, &mut info);
    Ok(info)
}

/// Finds the first `StringFileInfo > StringTable` and keeps its values.
fn collect_strings(data: &[u8], depth: usize, info: &mut VersionInfo) {
    if depth > MAX_DEPTH {
        return;
    }
    for child in children(data) {
        if child.key != "StringFileInfo" {
            continue;
        }
        if let Some(table) = children(child.children).next() {
            info.string_table = Some(table.key.clone());
            info.strings = children(table.children)
                .filter(|s| s.text || !s.value.is_empty())
                .take(MAX_STRINGS)
                .map(|s| {
                    let value = text_value(&s);
                    (s.key, value)
                })
                .collect();
        }
        return;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testpe::version_resource;

    fn sample() -> Vec<u8> {
        version_resource(
            (10, 0, 26100, 1882),
            (10, 0, 26100, 1883),
            &[
                ("CompanyName", "Microsoft Corporation"),
                ("FileDescription", "Remote Desktop Services"),
                ("OriginalFilename", "termsrv.dll"),
            ],
        )
    }

    #[test]
    fn reads_fixed_versions_and_strings() {
        let info = parse_version_resource(&sample()).unwrap();
        assert_eq!(info.file_version.unwrap().to_string(), "10.0.26100.1882");
        assert_eq!(info.product_version.unwrap().to_string(), "10.0.26100.1883");
        assert_eq!(info.file_type, 2);
        assert_eq!(info.string_table.as_deref(), Some("040904B0"));
        assert_eq!(info.string("companyname"), Some("Microsoft Corporation"));
        assert_eq!(info.string("OriginalFilename"), Some("termsrv.dll"));
        assert_eq!(info.strings.len(), 3);
    }

    #[test]
    fn every_truncation_is_an_error_or_partial_never_a_panic() {
        let full = sample();
        for len in 0..full.len() {
            let _ = parse_version_resource(&full[..len]);
        }
    }

    #[test]
    fn rejects_wrong_root_key() {
        let mut bytes = sample();
        // "VS_VERSION_INFO" starts at offset 6; change its first letter.
        bytes[6] = b'X';
        assert!(matches!(
            parse_version_resource(&bytes),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn rejects_length_past_end() {
        let mut bytes = sample();
        let too_long = (bytes.len() + 10) as u16;
        bytes[..2].copy_from_slice(&too_long.to_le_bytes());
        assert!(matches!(
            parse_version_resource(&bytes),
            Err(PeError::Malformed(_))
        ));
    }

    #[test]
    fn bad_fixed_signature_keeps_strings() {
        let mut bytes = sample();
        // The fixed part starts after the 6-byte header and the 32-byte key (incl.
        // terminator), aligned to 4: offset 40.
        bytes[40] ^= 0xff;
        let info = parse_version_resource(&bytes).unwrap();
        assert_eq!(info.file_version, None);
        assert_eq!(info.string("CompanyName"), Some("Microsoft Corporation"));
    }
}
