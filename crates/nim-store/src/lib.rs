//! Desired state, stored as TOML, and observed history, stored in SQLite.

mod config_store;
pub mod history;

pub use config_store::{ConfigStore, Loaded};

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: io::Error },
    #[error("{path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("cannot serialize settings: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("history database: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("{0}")]
    Schema(String),
}

/// The service's own settings, written by `nexus-instance-manager-service install`.
///
/// Keys this version does not know (from a newer version, or a retired
/// experiment) are not an error: [`ConfigStore`] reports them and keeps them
/// when it writes the file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServiceConfig {
    /// SID of the Windows user who installed NIM. Every person on the PC may use it
    /// (`nim_core::security::may_use_service`), this one from the start.
    pub allowed_user_sid: String,
    /// SIDs of the other Windows users who have opened the manager, added by the
    /// service: they may read the data folder (its logs) and the shared frames.
    pub users: Vec<String>,
    /// `tracing` filter, for example `info` or `nexus_instance_manager_service=debug`.
    pub log_level: String,
    /// How sessions send their screens: `bitmaps`, `pipeline` or `h264`
    /// (the default).
    pub graphics: nim_core::video::Graphics,
    /// Allows `nexus-instance-manager-service run-in`, which starts programs inside instance
    /// sessions. For development; off unless set.
    pub dev_tools: bool,
    /// The Windows settings the service keeps sessions fast with; set from the
    /// manager's Settings page.
    pub performance: nim_core::performance::PerformanceSettings,
    /// With the graphics pipeline, an open instance shown at 30 fps acknowledges
    /// frames only 30 times a second, so Windows encodes (and the service decodes)
    /// about half as many. On unless set to `false`.
    pub pace_frame_acks: bool,
    /// With `h264`, decodes and composes H.264 on the GPU, reading back only
    /// what changed. On unless set to `false`.
    pub gpu_compose: bool,
    /// With `gpu_compose`, every connection on a GPU shares one Direct3D 11
    /// device, Media Foundation device manager and set of kernels (each keeps its
    /// own decoder). On unless set to `false`, which gives each connection a
    /// device of its own, for a driver that misbehaves with many decoders on one.
    pub shared_gpu_device: bool,
    /// The GPU that decodes and composes H.264; set from the Settings page.
    pub video: nim_core::performance::VideoDevices,
    /// Captures each instance's screen inside its session, on the GPU
    /// (`nexus-instance-manager-agent`), instead of through Remote Desktop's encoder. On
    /// unless set to `false`. (NIM's Remote Desktop patch, TermWrap, is always
    /// applied and is no longer a setting here.)
    pub capture_agent: bool,
    /// The instance whose account the console signs in as automatically at boot
    /// (`nexus-instance-manager-service autologon <instance>`), the password kept in the LSA
    /// secret Winlogon reads (`DefaultPassword`). Empty (`None` in memory): no
    /// automatic logon. Written as `""` when off, so clearing it sticks (an
    /// omitted key would be kept from the old file as if it were unknown).
    #[serde(
        default,
        serialize_with = "serialize_console_autologon",
        deserialize_with = "deserialize_console_autologon"
    )]
    pub console_autologon: Option<String>,
    /// With `gpu_compose`, copies every picture whole into the textures the
    /// manager draws from, instead of only what changed. For comparing; off
    /// unless set.
    pub full_present: bool,
    /// How instance accounts are tuned for Roblox (`[tuning]`).
    pub tuning: nim_core::tuning::Tuning,
    /// The launchers a new instance can be set up with, in the order offered.
    #[serde(rename = "launcher")]
    pub launchers: Vec<LauncherConfig>,
    /// Programs outside `%ProgramFiles%\nexus-instance-manager` the service answers on its pipe
    /// anyway, by full path. For development (a manager run from `target`, say);
    /// empty unless set. Anyone who can change such a program
    /// can then use the service, so list only programs in folders you control.
    pub trusted_clients: Vec<std::path::PathBuf>,
    /// Installs new versions from GitHub by itself, while no instance and no Roblox
    /// runs; off, they are only downloaded and offered. Set from the Settings page; on
    /// unless set to `false`.
    pub automatic_updates: bool,
    /// Keeps NIM's Remote Desktop patch (TermWrap) applied. Off, Windows' own Remote
    /// Desktop is put back, and instances cannot run on editions that need the patch.
    /// On unless set to `false`.
    pub rdp_patch: bool,
}

/// A launcher the service installs in new instances. Edit `service.toml` to add
/// one or follow a rename.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherConfig {
    /// What instances record; keep it when renaming.
    pub id: String,
    /// What the manager shows.
    pub name: String,
    /// GitHub `owner/repo` whose release `version` holds the installer; empty
    /// for Roblox's own installer.
    #[serde(default)]
    pub github: String,
    /// For a GitHub launcher: the release tag to install, e.g. `v2.12.0`. Only
    /// this release is downloaded; without one the launcher is refused.
    #[serde(default)]
    pub version: String,
    /// For a GitHub launcher: the installer's SHA-256 (hex). A download with any
    /// other checksum is refused; without one the launcher is refused.
    #[serde(default)]
    pub sha256: String,
    /// The release file to download: the first whose name ends with this.
    #[serde(default = "default_asset_suffix")]
    pub asset_suffix: String,
    /// What the installer is started with.
    #[serde(default)]
    pub args: Vec<String>,
    /// Files under the instance account's `%LOCALAPPDATA%` that must exist once
    /// the installer has finished; a `*` part matches any one folder name.
    #[serde(default)]
    pub installed: Vec<String>,
}

fn default_asset_suffix() -> String {
    ".exe".into()
}

fn serialize_console_autologon<S>(value: &Option<String>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(value.as_deref().unwrap_or(""))
}

fn deserialize_console_autologon<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let text = String::deserialize(deserializer)?;
    Ok((!text.is_empty()).then_some(text))
}

/// The Corestrap release new configurations pin, and its installer's SHA-256
/// (as GitHub publishes it for `Corestrap-v2.12.0.exe`).
pub const CORESTRAP_VERSION: &str = "v2.12.0";
pub const CORESTRAP_SHA256: &str =
    "e49268780d06f5a8ae465cfcc02de386c318c9bb5700ba9a178a5130a1b79ada";

/// Roblox's own installer first (the default for new instances), then Corestrap
/// (opt-in), pinned to one release and checksum. Corestrap installs itself and
/// Roblox silently with `-player -quiet -nolaunch` and does not start Roblox.
pub fn default_launchers() -> Vec<LauncherConfig> {
    vec![
        LauncherConfig {
            id: "roblox".into(),
            name: "Roblox".into(),
            github: String::new(),
            version: String::new(),
            sha256: String::new(),
            asset_suffix: default_asset_suffix(),
            args: Vec::new(),
            installed: vec![r"Roblox\Versions\*\RobloxPlayerBeta.exe".into()],
        },
        corestrap(),
    ]
}

fn corestrap() -> LauncherConfig {
    LauncherConfig {
        id: "corestrap".into(),
        name: "Corestrap".into(),
        github: "selvoxel/corestrap".into(),
        version: CORESTRAP_VERSION.into(),
        sha256: CORESTRAP_SHA256.into(),
        asset_suffix: default_asset_suffix(),
        args: corestrap_args(),
        installed: vec![
            r"Corestrap\Corestrap.exe".into(),
            r"Corestrap\Versions\*\RobloxPlayerBeta.exe".into(),
        ],
    }
}

fn corestrap_args() -> Vec<String> {
    ["-player", "-quiet", "-nolaunch"]
        .map(String::from)
        .to_vec()
}

/// Brings launchers that earlier versions wrote into `service.toml` up to date:
/// drops Bloxstrap, which is no longer offered, gives Corestrap the arguments
/// that install Roblox too, the files to check and, where it had none, the
/// pinned release and checksum, and offers Roblox's own installer first.
pub fn update_launchers(launchers: &mut Vec<LauncherConfig>) -> bool {
    let before = launchers.clone();
    launchers.retain(|l| !(l.id == "bloxstrap" && l.github == "bloxstraplabs/bloxstrap"));
    let defaults = default_launchers();
    for launcher in launchers.iter_mut() {
        if launcher.id == "corestrap" && launcher.args == ["-quiet", "-nolaunch"] {
            launcher.args = corestrap_args();
        }
        if launcher.github == "selvoxel/corestrap"
            && launcher.version.is_empty()
            && launcher.sha256.is_empty()
        {
            launcher.version = CORESTRAP_VERSION.into();
            launcher.sha256 = CORESTRAP_SHA256.into();
        }
        if launcher.installed.is_empty()
            && let Some(default) = defaults
                .iter()
                .find(|d| d.id == launcher.id && d.github == launcher.github)
        {
            launcher.installed = default.installed.clone();
        }
    }
    // Earlier defaults offered Corestrap first; Roblox's installer is the
    // default now. Instances keep the launcher they were made with.
    if launchers.len() == 2 && launchers[0].id == "corestrap" && launchers[1].id == "roblox" {
        launchers.swap(0, 1);
    }
    *launchers != before
}

impl ServiceConfig {
    /// The SIDs of every Windows user known to use NIM.
    pub fn all_users(&self) -> Vec<String> {
        let mut all = vec![self.allowed_user_sid.clone()];
        all.extend(self.users.iter().cloned());
        all.retain(|sid| !sid.is_empty());
        all
    }

    /// Makes `sid` the user who installed NIM; the one before stays a user.
    pub fn installed_by(&mut self, sid: &str) {
        let before = std::mem::replace(&mut self.allowed_user_sid, sid.to_owned());
        self.add_user(&before);
        self.users.retain(|user| user != sid);
    }

    /// Adds `sid` to the users, unless it is one.
    pub fn add_user(&mut self, sid: &str) {
        if !sid.is_empty() && !self.all_users().iter().any(|user| user == sid) {
            self.users.push(sid.to_owned());
        }
    }
}

impl Default for ServiceConfig {
    fn default() -> Self {
        Self {
            allowed_user_sid: String::new(),
            users: Vec::new(),
            log_level: "info".into(),
            graphics: nim_core::video::Graphics::H264,
            dev_tools: false,
            performance: nim_core::performance::PerformanceSettings::default(),
            pace_frame_acks: true,
            gpu_compose: true,
            shared_gpu_device: true,
            video: nim_core::performance::VideoDevices::default(),
            capture_agent: true,
            console_autologon: None,
            full_present: false,
            tuning: nim_core::tuning::Tuning::default(),
            launchers: default_launchers(),
            trusted_clients: Vec::new(),
            automatic_updates: true,
            rdp_patch: true,
        }
    }
}

impl ServiceConfig {
    /// Reads the file; changes nothing. Keys it does not know are ignored
    /// (see [`ConfigStore::load`] for which).
    pub fn load(path: &Path) -> Result<Self, StoreError> {
        load(path)
    }
}

/// Desired instances, written by the service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instances {
    #[serde(default, rename = "instance")]
    pub instances: Vec<InstanceConfig>,
    /// The Roblox accounts whose sign-in the service keeps (in `secrets\\roblox`).
    #[serde(default, rename = "roblox_account")]
    pub roblox_accounts: Vec<nim_core::roblox::RobloxUser>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstanceConfig {
    pub name: String,
    pub account: String,
    /// Whether the service keeps the instance's session connected.
    #[serde(default)]
    pub running: bool,
    /// The session's screen size; 1920 × 1080 for instances made before it was a setting.
    #[serde(default)]
    pub resolution: nim_core::view::Resolution,
    /// The launcher installed in the session (a `LauncherConfig::id`); `None` for
    /// an instance made without Roblox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<String>,
    /// The Roblox account it signs in with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roblox_user: Option<u64>,
    /// Whether the launcher was installed in the instance's session.
    #[serde(default)]
    pub roblox_installed: bool,
    /// Whether Roblox's saved sign-in was written there.
    #[serde(default)]
    pub roblox_signed_in: bool,
    /// Whether the person left Roblox out after its installer failed: nothing is
    /// installed until they ask for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub roblox_skipped: bool,
    /// Read only, from protocols 28 to 31: the instance was added to sign in to
    /// Roblox inside its session, which NIM no longer does. Such an instance has
    /// a launcher and no account; it is never written again.
    #[serde(default, skip_serializing)]
    pub roblox_sign_in: bool,
    /// The Windows settings last written into the account's hive
    /// (`tuning::windows_fingerprint`); zero: none yet.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub windows_tuned: u32,
    /// The Roblox settings files last written in the session
    /// (`Tuning::roblox_fingerprint`); zero: none yet.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub roblox_tuned: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl Instances {
    /// Loads the file, or returns an empty list if it does not exist yet.
    pub fn load_or_default(path: &Path) -> Result<Self, StoreError> {
        if path.exists() {
            load(path)
        } else {
            Ok(Self::default())
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), StoreError> {
        let text = toml::to_string_pretty(self)?;
        write_atomically(path, &text).map_err(|source| StoreError::Io {
            path: path.to_owned(),
            source,
        })
    }

    pub fn find(&self, name: &str) -> Option<&InstanceConfig> {
        self.instances.iter().find(|i| i.name == name)
    }

    pub fn find_mut(&mut self, name: &str) -> Option<&mut InstanceConfig> {
        self.instances.iter_mut().find(|i| i.name == name)
    }

    pub fn roblox_account(&self, id: u64) -> Option<&nim_core::roblox::RobloxUser> {
        self.roblox_accounts.iter().find(|a| a.id == id)
    }
}

fn load<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, StoreError> {
    let text = fs::read_to_string(path).map_err(|source| StoreError::Io {
        path: path.to_owned(),
        source,
    })?;
    toml::from_str(&text).map_err(|source| StoreError::Parse {
        path: path.to_owned(),
        source,
    })
}

/// Writes `text` to a temporary file of its own beside `path` (named for this
/// process and write, so two writers never share one), flushes it to the disk,
/// then renames it over `path`: a reader sees the old file or the new one,
/// whole, even after a power cut.
pub(crate) fn write_atomically(path: &Path, text: &str) -> io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = path.with_file_name(format!(
        "{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let written = (|| {
        let mut file = fs::File::create(&temporary)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nim-store-{name}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn saves_and_loads() {
        let path = temp_dir("roundtrip").join("service.toml");
        let config = ServiceConfig {
            allowed_user_sid: "S-1-5-21-1-2-3-1001".into(),
            users: vec!["S-1-5-21-1-2-3-1002".into()],
            log_level: "debug".into(),
            graphics: nim_core::video::Graphics::H264,
            dev_tools: true,
            performance: nim_core::performance::PerformanceSettings {
                gpu_rendering: Some(true),
                sixty_fps: Some(false),
                ..Default::default()
            },
            pace_frame_acks: false,
            gpu_compose: true,
            shared_gpu_device: false,
            capture_agent: true,
            console_autologon: Some("alpha".into()),
            full_present: true,
            trusted_clients: vec![r"C:\dev\nexus-instance-manager.exe".into()],
            automatic_updates: false,
            rdp_patch: false,
            video: nim_core::performance::VideoDevices {
                decode_gpu: Some("NVIDIA GeForce RTX 4060".into()),
            },
            launchers: vec![LauncherConfig {
                id: "corestrap".into(),
                name: "Corestrap 2".into(),
                github: "someone/corestrap2".into(),
                version: "v1".into(),
                sha256: "00".repeat(32),
                asset_suffix: "-x64.exe".into(),
                args: vec!["-quiet".into()],
                installed: vec![r"Corestrap2\\Corestrap2.exe".into()],
            }],
            tuning: nim_core::tuning::Tuning {
                framerate_cap: 60,
                windows: false,
                ..Default::default()
            },
        };
        let store = ConfigStore::new(path.clone());
        store.update(|c| *c = config.clone()).unwrap();
        assert_eq!(ServiceConfig::load(&path).unwrap(), config);
        store.update(|_| ()).unwrap();
        let leftovers: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    #[test]
    fn users_are_kept_once_whoever_installs() {
        let mut config = ServiceConfig::default();
        config.installed_by("S-1-5-21-1");
        assert_eq!(config.all_users(), ["S-1-5-21-1"]);
        config.add_user("S-1-5-21-2");
        config.add_user("S-1-5-21-2");
        config.add_user("S-1-5-21-1");
        assert_eq!(config.all_users(), ["S-1-5-21-1", "S-1-5-21-2"]);
        // Installed again by the other one: both stay.
        config.installed_by("S-1-5-21-2");
        assert_eq!(config.all_users(), ["S-1-5-21-2", "S-1-5-21-1"]);
        config.installed_by("S-1-5-21-2");
        assert_eq!(config.all_users(), ["S-1-5-21-2", "S-1-5-21-1"]);
    }

    /// The product's defaults (ARCH-8, Q22 B): every key a new service.toml
    /// leaves out.
    #[test]
    fn product_defaults() {
        let config = ServiceConfig::default();
        assert_eq!(config.allowed_user_sid, "");
        assert_eq!(config.log_level, "info");
        assert_eq!(config.graphics, nim_core::video::Graphics::H264);
        assert!(!config.dev_tools);
        assert_eq!(
            config.performance,
            nim_core::performance::PerformanceSettings::default()
        );
        assert!(config.pace_frame_acks);
        assert!(config.gpu_compose);
        assert!(config.shared_gpu_device);
        assert_eq!(config.video, nim_core::performance::VideoDevices::default());
        assert!(config.capture_agent);
        assert!(!config.full_present);
        assert_eq!(config.tuning, nim_core::tuning::Tuning::default());
        assert_eq!(config.launchers, default_launchers());
        assert!(config.trusted_clients.is_empty());
    }

    #[test]
    fn fills_missing_fields_with_defaults() {
        let path = temp_dir("defaults").join("service.toml");
        fs::write(&path, "allowed_user_sid = \"S-1-5-18\"\n").unwrap();
        let config = ServiceConfig::load(&path).unwrap();
        assert_eq!(config.log_level, "info");
        assert_eq!(config.graphics, nim_core::video::Graphics::H264);
        assert!(config.pace_frame_acks);
        assert!(config.gpu_compose);
        assert!(config.capture_agent);
        assert!(config.shared_gpu_device);
        assert_eq!(
            config.performance,
            nim_core::performance::PerformanceSettings::default()
        );
        assert_eq!(config.launchers, default_launchers());
        assert_eq!(config.launchers[0].id, "roblox");
        assert_eq!(config.launchers[1].github, "selvoxel/corestrap");
        assert_eq!(config.launchers[1].version, CORESTRAP_VERSION);
        assert_eq!(config.launchers[1].sha256, CORESTRAP_SHA256);
    }

    #[test]
    fn old_launchers_are_brought_up_to_date() {
        let path = temp_dir("old-launchers").join("service.toml");
        fs::write(
            &path,
            "[[launcher]]\nid = \"corestrap\"\nname = \"Corestrap\"\ngithub = \"selvoxel/corestrap\"\nargs = [\"-quiet\", \"-nolaunch\"]\n\n\
             [[launcher]]\nid = \"bloxstrap\"\nname = \"Bloxstrap\"\ngithub = \"bloxstraplabs/bloxstrap\"\nargs = [\"-quiet\", \"-nolaunch\"]\n\n\
             [[launcher]]\nid = \"roblox\"\nname = \"Roblox\"\n",
        )
        .unwrap();
        // Reading alone changes nothing.
        let mut config = ServiceConfig::load(&path).unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("bloxstrap"));
        assert!(update_launchers(&mut config.launchers));
        assert_eq!(config.launchers, default_launchers());
        // The service's start writes them back, so the next load changes nothing.
        let store = ConfigStore::new(path.clone());
        let loaded = store.load_at_start().unwrap();
        assert_eq!(loaded.config.launchers, default_launchers());
        assert_eq!(
            ServiceConfig::load(&path).unwrap().launchers,
            default_launchers()
        );
        assert!(!fs::read_to_string(&path).unwrap().contains("bloxstrap"));
    }

    #[test]
    fn launchers_are_edited_in_the_file() {
        let path = temp_dir("launchers").join("service.toml");
        fs::write(
            &path,
            "[[launcher]]\nid = \"corestrap\"\nname = \"Renamed\"\ngithub = \"new/repo\"\n",
        )
        .unwrap();
        let config = ServiceConfig::load(&path).unwrap();
        assert_eq!(config.launchers.len(), 1);
        assert_eq!(config.launchers[0].name, "Renamed");
        assert_eq!(config.launchers[0].asset_suffix, ".exe");
        assert!(config.launchers[0].args.is_empty());
    }

    #[test]
    fn unknown_fields_are_reported_and_kept() {
        let path = temp_dir("unknown").join("service.toml");
        fs::write(
            &path,
            "colour = \"blue\"\nlog_level = \"debug\"\n\n[tuning]\nshade = 3\n\n\
             [[launcher]]\nid = \"roblox\"\nname = \"Roblox\"\ngithub = \"\"\nfuture = true\n",
        )
        .unwrap();
        let store = ConfigStore::new(path.clone());
        let loaded = store.load().unwrap();
        assert_eq!(loaded.config.log_level, "debug");
        assert_eq!(
            loaded.unknown,
            ["colour", "launcher[roblox].future", "tuning.shade"]
        );
        // Kept through a change to a known key.
        store.update(|c| c.dev_tools = true).unwrap();
        let loaded = store.load().unwrap();
        assert!(loaded.config.dev_tools);
        assert_eq!(
            loaded.unknown,
            ["colour", "launcher[roblox].future", "tuning.shade"]
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("colour = \"blue\""), "{text}");
    }

    #[test]
    fn reports_missing_file() {
        let path = temp_dir("missing").join("absent.toml");
        assert!(matches!(
            ServiceConfig::load(&path),
            Err(StoreError::Io { .. })
        ));
    }

    #[test]
    fn older_instance_entries_load_as_stopped() {
        let path = temp_dir("older").join("instances.toml");
        fs::write(&path, "[[instance]]\nname = \"a\"\naccount = \"nim-a\"\n").unwrap();
        let loaded = Instances::load_or_default(&path).unwrap();
        assert!(!loaded.find("a").unwrap().running);
    }

    #[test]
    fn an_instance_added_to_sign_in_inside_it_still_loads() {
        let path = temp_dir("in-instance").join("instances.toml");
        fs::write(
            &path,
            "[[instance]]\nname = \"a\"\naccount = \"nim-a\"\nlauncher = \"roblox\"\n\
             roblox_sign_in = true\n",
        )
        .unwrap();
        let loaded = Instances::load_or_default(&path).unwrap();
        let a = loaded.find("a").unwrap();
        assert!(a.roblox_sign_in && a.roblox_user.is_none());
        loaded.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("roblox_sign_in"), "{text}");
    }

    #[test]
    fn instances_round_trip() {
        let path = temp_dir("instances").join("instances.toml");
        assert_eq!(
            Instances::load_or_default(&path).unwrap(),
            Instances::default()
        );
        let instances = Instances {
            instances: vec![InstanceConfig {
                name: "demo-1".into(),
                account: "nim-demo-1".into(),
                running: true,
                resolution: nim_core::view::Resolution::new(1366, 768),
                launcher: Some("corestrap".into()),
                roblox_user: Some(42),
                roblox_installed: true,
                roblox_signed_in: true,
                roblox_skipped: true,
                roblox_sign_in: false,
                windows_tuned: 7,
                roblox_tuned: 9,
            }],
            roblox_accounts: vec![nim_core::roblox::RobloxUser {
                id: 42,
                name: "bob".into(),
                display_name: "Bobby".into(),
            }],
        };
        instances.save(&path).unwrap();
        let loaded = Instances::load_or_default(&path).unwrap();
        assert_eq!(loaded, instances);
        assert_eq!(loaded.find("demo-1").unwrap().account, "nim-demo-1");
        assert!(loaded.find("other").is_none());
        assert!(fs::read_to_string(&path).unwrap().contains("[[instance]]"));
        assert_eq!(loaded.roblox_account(42).unwrap().name, "bob");
    }

    #[test]
    fn instances_without_a_resolution_get_the_default() {
        let dir = temp_dir("old-instances");
        let path = dir.join("instances.toml");
        fs::write(
            &path,
            "[[instance]]\nname = \"a\"\naccount = \"nim-a\"\nrunning = true\n",
        )
        .unwrap();
        let loaded = Instances::load_or_default(&path).unwrap();
        let a = loaded.find("a").unwrap();
        assert_eq!(a.resolution, nim_core::view::DEFAULT_RESOLUTION);
        assert_eq!((a.launcher.as_deref(), a.roblox_user), (None, None));
        assert!(!a.roblox_installed && !a.roblox_signed_in);
    }
}
