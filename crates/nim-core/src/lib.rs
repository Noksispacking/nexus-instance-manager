//! Platform-neutral types shared by every NIM component.

pub mod agent;
pub mod clipboard;
pub mod diagnostics;
pub mod error;
pub mod gfx;
pub mod h264;
pub mod history;
pub mod host;
pub mod input;
pub mod instance;
pub mod listener;
pub mod old_names;
pub mod performance;
pub mod privacy;
pub mod protocol;
pub mod recovery;
pub mod resources;
pub mod roblox;
pub mod rolling_log;
pub mod security;
pub mod stop;
pub mod thumbnail;
pub mod tuning;
pub mod uninstall;
pub mod untrusted;
pub mod update;
pub mod video;
pub mod view;

pub use error::{NimError, Result};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const SERVICE_NAME: &str = "NexusInstanceManager";
pub const SERVICE_DISPLAY_NAME: &str = "Nexus Instance Manager";
pub const SERVICE_DESCRIPTION: &str =
    "Runs Nexus Instance Manager's instances: their accounts, sessions and secrets.";
pub const PIPE_NAME: &str = r"\\.\pipe\nexus-instance-manager";

/// Nexus Instance Manager's entry in Windows' Installed apps list, under HKLM. The
/// installer writes it too (`AppKey` in installer/nexus-instance-manager.iss).
pub const INSTALLED_APP_KEY: &str =
    r"SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\NexusInstanceManager";

/// How the service's refusal of a program outside its install folder starts,
/// so the manager can tell it apart and open the installed copy instead.
pub const UNTRUSTED_CLIENT: &str =
    "only the installed Nexus Instance Manager programs may use the service";
/// Title of the manager window, also used to find it from a second launch.
pub const MANAGER_TITLE: &str = "Nexus Instance Manager";
/// Per-session lock that keeps the manager to one process.
pub const MANAGER_LOCK: &str = "NexusInstanceManager.Manager";
