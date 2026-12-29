//! Read-only inspection of Windows binaries and x86 code, for NIM's diagnostics.
//!
//! - [`pe`]: the structure of a PE32 or PE32+ image (headers, sections, data
//!   directories, imports, exports, version resource), from a byte buffer or a file.
//! - [`version`]: the `VS_VERSIONINFO` resource, parsed from its bytes.
//! - [`hash`]: SHA-256 of a buffer or a stream.
//! - [`summary`]: a file's inspection in the terms of NIM's diagnostic report
//!   (`nim_core::diagnostics::BinarySummary`).
//! - [`decode`] (feature `decode`): x86 instruction decoding of bytes the caller
//!   supplies. It knows nothing about PE files.
//!
//! Every input is treated as untrusted: parsing never panics, never reads outside
//! the given bytes, and reports structural problems as errors or as
//! [`pe::Part::Malformed`]. Nothing here loads, maps or runs a binary, and nothing
//! changes a file.

#[cfg(feature = "decode")]
pub mod decode;
pub mod hash;
pub mod pe;
pub mod summary;
pub mod version;

#[cfg(test)]
mod testpe;

pub use hash::Sha256;
pub use pe::{FileReport, InspectError, Limits, PeError, PeReport, inspect, inspect_file};
