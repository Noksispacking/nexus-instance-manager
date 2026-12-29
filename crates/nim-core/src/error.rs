//! The error type shared by NIM crates.
//!
//! `use nim_core::error::{NimError, Result};` and `use nim_core::{NimError, Result};`
//! name the same items.

use std::fmt;
use std::io;

/// An error from a NIM operation.
#[derive(Debug)]
pub enum NimError {
    /// An I/O operation failed. The string says what was being done, such as
    /// "Failed to open C:\\path"; it may be empty when there is nothing to add.
    Io(io::Error, String),
    /// A file is not the binary that was expected, or lacks what was looked for.
    InvalidBinary(String),
    /// An operation cannot be done in the current state or with these arguments.
    InvalidOperation(String),
}

/// `std::result::Result` with [`NimError`] as its error.
pub type Result<T> = std::result::Result<T, NimError>;

impl NimError {
    /// An [`NimError::Io`] that says what was being done.
    pub fn io(error: io::Error, context: impl Into<String>) -> Self {
        Self::Io(error, context.into())
    }
}

impl fmt::Display for NimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error, context) if context.is_empty() => write!(f, "{error}"),
            Self::Io(error, context) => write!(f, "{context}: {error}"),
            Self::InvalidBinary(message) => write!(f, "invalid binary: {message}"),
            Self::InvalidOperation(message) => write!(f, "invalid operation: {message}"),
        }
    }
}

impl std::error::Error for NimError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error, _) => Some(error),
            Self::InvalidBinary(_) | Self::InvalidOperation(_) => None,
        }
    }
}

/// Lets `?` turn a bare `io::Error` into an [`NimError::Io`] with no context.
impl From<io::Error> for NimError {
    fn from(error: io::Error) -> Self {
        Self::Io(error, String::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::error::Error as _;

    #[test]
    fn io_display_includes_context_and_source() {
        let error = NimError::io(
            io::Error::new(io::ErrorKind::NotFound, "gone"),
            "Failed to open x",
        );
        assert_eq!(error.to_string(), "Failed to open x: gone");
        assert_eq!(error.source().unwrap().to_string(), "gone");
    }

    #[test]
    fn question_mark_converts_io_errors() {
        fn fails() -> Result<()> {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))?;
            Ok(())
        }
        let error = fails().unwrap_err();
        assert!(
            matches!(&error, NimError::Io(e, c) if e.kind() == io::ErrorKind::PermissionDenied && c.is_empty())
        );
        assert_eq!(error.to_string(), "denied");
    }

    #[test]
    fn message_variants_display() {
        assert_eq!(
            NimError::InvalidBinary("no match".into()).to_string(),
            "invalid binary: no match"
        );
        assert_eq!(
            NimError::InvalidOperation("too far".into()).to_string(),
            "invalid operation: too far"
        );
        assert!(NimError::InvalidOperation(String::new()).source().is_none());
    }

    #[test]
    fn crate_root_paths_name_the_same_items() {
        let error: crate::Result<()> = Err(crate::NimError::InvalidOperation("x".into()));
        let _: Result<()> = error;
    }
}
