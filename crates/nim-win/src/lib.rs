//! The only NIM crate with `unsafe` code: Win32 calls, and the shared-memory frame
//! bus. Everything it exports is safe to call. `framebus`, `cmdline` and `cursor`
//! build on other platforms, so their memory handling can be tested anywhere;
//! `message_box` and `keyboard` have stubs there, and `window_cover` its geometry.
//!
//! Every `unsafe` block in the modules that share memory or handles with other
//! processes (`pipe`, `security`, `framebus`, `gpu_import`, `gpu_compose`,
//! `gpu_fence`, `transfer`, `handles`) says why it is sound in a `SAFETY:`
//! comment; clippy refuses one without.
#![allow(unsafe_code)]
// Every public call that can fail says when, in a `# Errors` section.
#![warn(clippy::missing_errors_doc)]

pub mod cmdline;
pub mod cursor;
pub mod framebus;
#[cfg(feature = "gpu")]
pub mod gpu_import;
pub mod keyboard;
pub mod message_box;
pub mod window_cover;

#[cfg(windows)]
pub mod accounts;
#[cfg(windows)]
pub mod adapters;
#[cfg(windows)]
pub mod autologon;
#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod client;
#[cfg(windows)]
pub mod codecs;
#[cfg(windows)]
pub mod elevate;
#[cfg(windows)]
pub mod gpu_compose;
#[cfg(windows)]
pub mod gpu_fence;
#[cfg(windows)]
pub mod gpu_video;
#[cfg(windows)]
pub mod handles;
#[cfg(windows)]
pub mod launch;
#[cfg(windows)]
pub mod listener;
#[cfg(windows)]
pub mod local_time;
#[cfg(windows)]
pub mod lsa;
#[cfg(windows)]
mod media_foundation;
#[cfg(windows)]
mod net_trace;
#[cfg(windows)]
pub mod paths;
#[cfg(windows)]
pub mod pc;
#[cfg(windows)]
pub mod pipe;
#[cfg(windows)]
pub mod process;
#[cfg(windows)]
pub mod profiles;
#[cfg(windows)]
pub mod rds;
#[cfg(windows)]
pub mod registry;
#[cfg(windows)]
pub mod resources;
#[cfg(windows)]
pub mod restore;
#[cfg(windows)]
pub mod rights;
#[cfg(windows)]
pub mod scm;
#[cfg(windows)]
pub mod secrets;
#[cfg(windows)]
pub mod security;
#[cfg(windows)]
pub mod sessions;
#[cfg(windows)]
pub mod sid;
#[cfg(windows)]
pub mod signature;
#[cfg(windows)]
pub mod single_instance;
#[cfg(windows)]
pub mod transfer;
#[cfg(windows)]
pub mod video;
#[cfg(windows)]
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn wide_path(path: &std::path::Path) -> Vec<u16> {
    wide(&path.to_string_lossy())
}
