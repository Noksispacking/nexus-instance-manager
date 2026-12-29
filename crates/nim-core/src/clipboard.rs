//! Files on the clipboard shared between the PC and an instance's session.

use serde::{Deserialize, Serialize};

/// Most files and folders offered at once; more are left out. A list must also
/// fit one message: see `files_that_fit`.
pub const MAX_OFFERED_FILES: usize = 10_000;
/// Bytes of JSON a list of files may take in one message: the message limit, less
/// room for the rest of the message (the instance's name, the other fields).
pub const FILE_LIST_BYTES: usize = crate::protocol::MAX_MESSAGE_BYTES - 16 * 1024;
/// Longest path of a file offered, relative to what was copied, in characters
/// (the clipboard channel's limit).
pub const MAX_FILE_PATH_CHARS: usize = 259;
/// Most bytes `Request::SessionFileData` returns at once: base64 in JSON, it fits
/// one message.
pub const MAX_FILE_CHUNK: u32 = 512 * 1024;
/// Largest picture a session's copy may hold, in bytes: bigger ones stay in the
/// session.
pub const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;
/// Clipboard formats a session's picture comes in: a device-independent bitmap.
pub const CF_DIB: u32 = 8;
pub const CF_DIBV5: u32 = 17;

/// A file or folder the PC offers a session (`Request::OfferFiles`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OfferedFile {
    /// Relative to the folder it was copied from, parts separated by `\`.
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Last written, as a Windows FILETIME.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified: Option<u64>,
    /// For a file: the manager's handle to it, opened for reading. The service
    /// takes a copy while it handles the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handle: Option<u64>,
}

/// A file or folder a session copied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopiedFile {
    /// Relative to the folder it was copied from, parts separated by `\`.
    pub path: String,
    pub dir: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// A picture a session copied: a device-independent bitmap of `size` bytes, in
/// clipboard format `format` (`CF_DIB` or `CF_DIBV5`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopiedImage {
    pub format: u32,
    pub size: u64,
}

/// How many of `files`, from the first, fit `FILE_LIST_BYTES` as a JSON list.
/// The rest are left out, so the message that carries them can be sent.
/// `text`, cut to at most `protocol::MAX_CLIPBOARD_CHARS` characters (on a
/// character boundary), as both ends of the clipboard share it.
pub fn cut_text(mut text: String) -> String {
    if let Some((end, _)) = text
        .char_indices()
        .nth(crate::protocol::MAX_CLIPBOARD_CHARS)
    {
        text.truncate(end);
    }
    text
}

pub fn files_that_fit<T: Serialize>(files: &[T]) -> usize {
    let mut used = 2; // `[` and `]`
    for (index, file) in files.iter().enumerate() {
        // Its JSON and a comma.
        let size = serde_json::to_vec(file).map_or(usize::MAX, |json| json.len() + 1);
        if size > FILE_LIST_BYTES - used {
            return index;
        }
        used += size;
    }
    files.len()
}

/// Whether `path` is a relative path the clipboard can carry, which names
/// nothing outside the folder it is put in, and only files Windows makes as
/// named: no device names (`CON`, `NUL`, `COM1`, ...), no names ending in a dot
/// or a space (Windows drops those), none of `<>"|?*` or control characters.
pub fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && path.chars().count() <= MAX_FILE_PATH_CHARS
        && path.split('\\').all(valid_name)
}

/// One part of a path: see `valid_relative_path`.
fn valid_name(name: &str) -> bool {
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
        "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    // A device name stays one with an extension ("NUL.txt") or trailing
    // spaces; superscript digits count too ("COM¹").
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.replace(['¹', '²', '³'], "1");
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.ends_with(['.', ' '])
        && !name.contains(|c: char| c.is_control() || "<>\"|?*/:".contains(c))
        && !RESERVED.iter().any(|r| r.eq_ignore_ascii_case(&stem))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{MAX_CLIPBOARD_CHARS, Request, Response, write_message};

    #[test]
    fn text_is_cut_on_a_character_boundary() {
        assert_eq!(cut_text("short".into()), "short");
        let exact = "a".repeat(MAX_CLIPBOARD_CHARS);
        assert_eq!(cut_text(exact.clone()), exact);
        let cut = cut_text("é".repeat(MAX_CLIPBOARD_CHARS + 3));
        assert_eq!(cut.chars().count(), MAX_CLIPBOARD_CHARS);
        assert!(cut.chars().all(|c| c == 'é'));
    }

    /// The longest path there can be, in the widest characters: four bytes each.
    fn widest_path() -> String {
        "\u{1F600}".repeat(MAX_FILE_PATH_CHARS)
    }

    #[test]
    fn the_most_files_offered_fit_one_message() {
        let files: Vec<OfferedFile> = (0..MAX_OFFERED_FILES)
            .map(|_| OfferedFile {
                path: widest_path(),
                dir: false,
                size: u64::MAX,
                modified: Some(u64::MAX),
                handle: Some(u64::MAX),
            })
            .collect();
        let fit = files_that_fit(&files);
        assert!(fit > 0 && fit < files.len());
        let request = Request::OfferFiles {
            name: "n".repeat(256),
            files: files[..fit].to_vec(),
        };
        write_message(&mut Vec::new(), &request).expect("fits one message");
        // Without the cut it would not have.
        let request = Request::OfferFiles {
            name: "n".into(),
            files,
        };
        assert!(write_message(&mut Vec::new(), &request).is_err());
    }

    #[test]
    fn the_most_files_a_session_copies_fit_one_message() {
        let files: Vec<CopiedFile> = (0..MAX_OFFERED_FILES)
            .map(|_| CopiedFile {
                path: widest_path(),
                dir: false,
                size: Some(u64::MAX),
            })
            .collect();
        let fit = files_that_fit(&files);
        let reply = Response::SessionClipboard {
            copies: u64::MAX,
            text: None,
            files: files[..fit].to_vec(),
            image: None,
        };
        write_message(&mut Vec::new(), &reply).expect("fits one message");
    }

    #[test]
    fn short_lists_are_kept_whole() {
        let files = vec![
            CopiedFile {
                path: "a.txt".into(),
                dir: false,
                size: Some(1),
            };
            100
        ];
        assert_eq!(files_that_fit(&files), 100);
    }

    #[test]
    fn relative_paths() {
        assert!(valid_relative_path("a.txt"));
        assert!(valid_relative_path("folder\\sub\\a.txt"));
        assert!(!valid_relative_path(""));
        assert!(!valid_relative_path("C:\\a.txt"));
        assert!(!valid_relative_path("\\a.txt"));
        assert!(!valid_relative_path("a\\..\\..\\b"));
        assert!(!valid_relative_path("a/b"));
        assert!(!valid_relative_path(&"x".repeat(MAX_FILE_PATH_CHARS + 1)));
        // Names Windows would not make as given, or that name devices.
        for bad in [
            "CON",
            "nul.txt",
            "folder\\COM1",
            "LPT9.tar.gz",
            "aux ",
            "COM\u{b9}",
            "a.",
            "a ",
            "folder.\\a",
            "a?b",
            "a*b",
            "a<b",
            "a>b",
            "a|b",
            "a\"b",
            "a\tb",
        ] {
            assert!(!valid_relative_path(bad), "{bad:?}");
        }
        for good in [
            "CONFIG.SYS",
            "console.log",
            "COM10",
            ".gitignore",
            "nul-not\\a b.txt",
        ] {
            assert!(valid_relative_path(good), "{good:?}");
        }
    }
}
