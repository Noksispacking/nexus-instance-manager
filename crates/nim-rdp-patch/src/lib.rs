//! NIM's Remote Desktop patch: TermWrap.
//!
//! Client Windows editions (Home, Pro, …) normally refuse to host a second
//! concurrent Remote Desktop session: the licence and policy checks in
//! `termsrv.dll` stop it. TermWrap (`TermWrap.dll`, with `Zydis.dll` beside it)
//! is a small shim that takes the place of `TermService`'s `ServiceDll`: it
//! loads the real `termsrv.dll`, removes the limits from its code in memory
//! (using Zydis to find and measure each instruction) and forwards the
//! service's two entry points to it. Nothing on disk is changed — the patch
//! lives only in the running `svchost` process, so Windows Update, `sfc` and
//! file signatures are untouched.
//!
//! This crate installs, checks and removes that shim. Both DLLs are built from
//! the TermWrap v0.7 sources and compiled into the crate (`payload/`), so no
//! extra files ship with the program.
//!
//! Windows only; on other platforms it exports nothing.

#[cfg(windows)]
mod imp;

#[cfg(windows)]
pub use imp::*;
