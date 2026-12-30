//! Messages between the manager and the service: a little-endian `u32` length
//! followed by that many bytes of JSON.

// A length or count cut short here would frame the stream wrongly.
#![deny(clippy::cast_possible_truncation)]

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::clipboard::{CopiedFile, CopiedImage, OfferedFile};
use crate::history::{Event, Report};
use crate::host::{HostCheck, RdpPatchInfo};
use crate::input::InputEvent;
use crate::performance::{PerformanceSettings, PerformanceState, VideoDevices};
use crate::resources::ResourceSnapshot;
use crate::roblox::{InstanceRoblox, RobloxOptions, Secret, SignIn};
use crate::update::UpdateStatus;
use crate::view::Resolution;

// 26: BrowserSignIn is back (25 had replaced it with OpenBrowser).
// 27: the service answers only its installed programs (nexus-instance-manager.exe, nexus-instance-manager-service.exe).
// 28: new instances sign in to Roblox inside their own session (SignIn::InInstance);
//     AddInstance no longer carries a cookie.
// 29: Input replies InputQueued { pointer_held } and takes InputEvent::MouseDelta;
//     a protocol mismatch is answered with ProtocolMismatch; an unreadable request
//     with Error, keeping the connection; LinkStatus::Held;
//     InstanceActivity::Reconnecting.
// 30: VideoDevices loses encode_gpu and encode_on_cpu, GpuChoice loses can_encode
//     (NIM has no encoder).
// 31: EventKind::SignOutFailed; AddInstance may answer Done with a warning.
// 32: new Roblox sign-ins are back in the manager (SignIn::New carries the
//     cookie again; SignIn::InInstance, SetupState::SigningIn, FromSetup::SignInShown
//     and SignedIn and ToSetup are gone).
// 33: Request::Diagnose and Response::Diagnostics (the read-only host report).
// 34: Request::SetRdpPatch and HostChecks carry rdp_patch (NIM's TermWrap
//     Remote Desktop patch, which lets Home and other client editions host
//     several sessions).
// 35: HostChecks.rdp_patch is the full RdpPatchInfo (state, files, version,
//     previous ServiceDll, last attempt); SetRdpPatch replies Done with an
//     optional warning; EventKind::RdpPatch.
// 36: Request::SetConsoleAutoLogon: the service signs the console in as an
//     instance automatically at boot, its password in the LSA secret Winlogon
//     reads (nexus-instance-manager-service autologon).
// 37: InstancePassword (request and response) and ChangePassword: an instance's
//     Windows password, shown and changed in the manager; AddInstance carries an
//     optional password; InstanceActivity::ChangingPassword.
// 38: InputEvent::LockKeys: Caps, Num and Scroll Lock follow the PC's.
// 39: SignIn::Later: an instance with Roblox installed and no account signed in.
// 40: Request::RepairRdpPatch (an action, not a setting): NIM's Remote
//     Desktop patch (TermWrap) is always applied; the request installs or
//     repairs it at once and replies Done with an optional warning.
// 41: LinkStatus::Queued: an instance waits for its turn to sign in.
// 42: Request::DrawGpuScreen: OpenGpuScreen only hands the textures over; the frame
//     bus stops once the manager says it could open them.
// 43: UpdateStatus (request and response), CheckForUpdate, InstallUpdate and
//     SetAutomaticUpdates: the service updates NIM from its GitHub releases.
// 44: every Windows user may have a manager open: the service keeps what each shows
//     apart, by its process, and sets a frame signal of its own for each
//     (`framebus::frame_ready_name`).
// 45: Request::SetRdpPatch turns the Remote Desktop patch on or off; RdpPatchInfo has
//     `off` and `given_up`, PatchAttempt `failures` and `versions`.
// 46: ProcessUsage carries disk_rate and network_rate; ProcessRole::Browser.
// 47: RdpPatchInfo has `wrapper`; SetupState InstallerFailed and Skipped; RetrySetup
//     has `launcher`; Request::SkipSetup and FixHost.
//
// The gate is exact: a client and a service talk only at the same version, so any
// change to a request, a response or a type they carry bumps it. The test
// `golden_tags_match_this_version` lists every tag of this version and fails when
// they change without the list (and so, as a reminder, the version).
pub const PROTOCOL_VERSION: u32 = 47;
/// Longest window `Request::Report` accepts: the history keeps 30 days.
pub const MAX_REPORT_HOURS: u32 = 30 * 24;
/// Most events `Request::Events` returns.
pub const MAX_EVENTS: u32 = 500;
pub const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
/// Longest clipboard text shared with an instance, in characters: more is cut.
/// Escaped as JSON at worst six bytes each, it still fits one message.
pub const MAX_CLIPBOARD_CHARS: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Hello {
        protocol: u32,
        client: String,
    },
    Ping,
    ListInstances,
    /// Creates the instance's account. With `roblox`, the service also keeps the
    /// Roblox sign-in, starts the instance and, once its session is signed in,
    /// installs the launcher and signs Roblox in there (`InstanceStatus::roblox`).
    AddInstance {
        name: String,
        #[serde(default)]
        roblox: Option<NewRoblox>,
        /// Its screen size from the start (`Resolution::check`), so it need
        /// not reconnect to change it; `None`: `view::NEW_INSTANCE_RESOLUTION`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolution: Option<Resolution>,
        /// Its account's Windows password (`instance::validate_password`); `None`:
        /// the service generates one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<Secret>,
    },
    /// The launchers and saved Roblox accounts the Add instance window offers.
    RobloxOptions,
    /// Runs a failed or skipped Roblox setup again.
    RetrySetup {
        name: String,
        /// Install with this launcher (`LauncherInfo::id`) from now on; `None`: the
        /// instance's own.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        launcher: Option<String>,
    },
    /// Leaves Roblox out of the instance after its installer failed: it stays a plain
    /// Windows session until `RetrySetup`.
    SkipSetup {
        name: String,
    },
    RemoveInstance {
        name: String,
    },
    StartInstance {
        name: String,
    },
    StopInstance {
        name: String,
    },
    CheckHost,
    /// Soak report for the last `hours` (1 to `MAX_REPORT_HOURS`).
    Report {
        hours: u32,
    },
    /// The most recent events, newest first (at most `MAX_EVENTS`).
    Events {
        limit: u32,
    },
    /// Changes an instance's screen resolution; a running instance reconnects.
    SetResolution {
        name: String,
        resolution: Resolution,
    },
    /// What this manager shows (others say so for themselves): previews at `preview_fps`, and `focused` at up to
    /// `open_fps`. The service publishes frames only as often as that needs.
    /// Instances not in `visible` (on another page of the grid) get a picture only
    /// now and then; `None` means all are visible.
    SetView {
        preview_fps: u32,
        focused: Option<String>,
        #[serde(default)]
        visible: Option<Vec<String>>,
        #[serde(default = "default_open_fps")]
        open_fps: u32,
    },
    /// Keyboard and mouse for a running instance (at most `MAX_INPUT_BATCH` events),
    /// in order. Events that arrive while it is not connected are dropped.
    Input {
        name: String,
        events: Vec<InputEvent>,
    },
    /// Text from the PC's clipboard for a running instance's session to paste (at
    /// most `MAX_CLIPBOARD_CHARS`). Sent on the input connection, so it arrives
    /// before the keys that paste it.
    OfferClipboard {
        name: String,
        text: String,
    },
    /// Files and folders from the PC's clipboard for a running instance's session
    /// to paste (at most `clipboard::MAX_OFFERED_FILES`), on the input connection
    /// like `OfferClipboard`. The service reads the files through the handles.
    OfferFiles {
        name: String,
        files: Vec<OfferedFile>,
    },
    /// What an instance's session last copied: `Response::SessionClipboard`.
    SessionClipboard {
        name: String,
    },
    /// Part of a file the session copied: `Response::FileData`. `copy` is the
    /// count `Response::SessionClipboard` gave, `index` the file's place in its
    /// list; at most `clipboard::MAX_FILE_CHUNK` bytes.
    SessionFileData {
        name: String,
        copy: u64,
        index: u32,
        offset: u64,
        length: u32,
    },
    /// Part of the picture the session copied: `Response::FileData`. `copy` is
    /// the count `Response::SessionClipboard` gave; at most
    /// `clipboard::MAX_FILE_CHUNK` bytes.
    SessionImageData {
        name: String,
        copy: u64,
        offset: u64,
        length: u32,
    },
    /// Development only (`dev_tools` in `service.toml`): starts `program`, which
    /// the instance's account must be able to read, in the instance's session as
    /// that account.
    RunInSession {
        name: String,
        program: String,
        args: Vec<String>,
    },
    /// Development only (`dev_tools`): asks the server to stop sending `name`'s
    /// screen (RDP Suppress Output), or to send it again. Not kept across service
    /// restarts.
    SetOutput {
        name: String,
        suppressed: bool,
    },
    /// What `name`'s connection has received and decoded, for the manager's
    /// developer overlay.
    LinkStats {
        name: String,
    },
    /// Development only (`dev_tools`): reconnects `name` and saves the H.264 stream
    /// it receives for `seconds` (graphics `h264` only), from its first key frame,
    /// for testing decoders against real data.
    RecordStream {
        name: String,
        seconds: u32,
    },
    /// The Windows settings the service keeps (`Response::Performance`).
    Performance,
    /// Changes them: the service saves `settings` in `service.toml`, corrects
    /// Windows, and reconnects running instances so the change applies. Replies
    /// `Response::Performance`.
    SetPerformance {
        settings: PerformanceSettings,
    },
    /// Sets Roblox's frame cap in every instance (`[tuning] framerate_cap`,
    /// clamped to `tuning::ROBLOX_FPS_MIN..=ROBLOX_FPS_MAX`): saved in
    /// `service.toml`, and written into each instance's Roblox settings the next
    /// time Roblox is closed there. With `close_roblox`, Roblox is closed in
    /// every running instance now, so it applies at once. Replies `Response::Done`.
    SetRobloxFps {
        fps: u32,
        #[serde(default)]
        close_roblox: bool,
    },
    /// Chooses the GPU that decodes: saved in `service.toml`;
    /// running instances reconnect when the decoding GPU changes. Replies
    /// `Response::Performance`.
    SetVideoDevices {
        devices: VideoDevices,
    },
    /// The manager wants to draw `name`'s screen straight from the service's GPU
    /// textures (`gpu_compose`): the service copies the textures' handles into the
    /// asking process and replies `Response::GpuScreen`. The frame bus still gets
    /// every picture: the manager may not be able to open them.
    OpenGpuScreen {
        name: String,
    },
    /// The manager opened the textures `OpenGpuScreen` handed over (`generation`):
    /// the service presents each frame there and stops copying it to the frame bus,
    /// until the manager shows something else (`SetView`) or sends
    /// `CloseGpuScreen`. An error when either came first.
    DrawGpuScreen {
        name: String,
        generation: u32,
    },
    /// The manager no longer draws `name` from the GPU: the frame bus gets it again.
    CloseGpuScreen {
        name: String,
    },
    /// What NIM, Remote Desktop and the programs in instance sessions use now
    /// (`Response::Resources`), for the manager's Resources window.
    Resources,
    /// A Roblox sign-in for a browser on the manager's desktop, for `name`'s
    /// account: a new session of its own (Roblox's sign-in ticket), so signing
    /// out there, or Roblox replacing that cookie, leaves the instance signed in.
    /// Replies `Response::BrowserSignIn`. The only request that returns a cookie
    /// (`InstancePassword` returns the other kind of secret), and only on the
    /// manager's pipe, which no instance's account may use.
    BrowserSignIn {
        name: String,
    },
    /// Opens a private server in `name`'s session: `link` is a server's web link
    /// or deep link (`roblox::server_deep_link`), opened as the instance's account
    /// with the launcher installed there, which starts Roblox and joins it.
    JoinServer {
        name: String,
        link: String,
    },
    /// A read-only report of the Remote Desktop host: Windows, its Remote Desktop
    /// service files and services, the sessions, the host checks and findings
    /// (`diagnostics::DiagnosticReport`). Nothing is changed or fixed.
    Diagnose,
    /// Installs or repairs NIM's Remote Desktop patch (TermWrap, which lets
    /// client Windows editions including Home host several concurrent Remote
    /// Desktop sessions), also after NIM gave up on it. Replies `Response::Done`, with
    /// a warning when the repair only partly worked (no System Restore point, shim not
    /// loaded); `Error` when the patch is turned off.
    RepairRdpPatch,
    /// Repairs whatever the host checks call a problem and the service can fix, that patch
    /// included, whatever failed before. Not another program's wrapper: that takes
    /// `RepairRdpPatch`. Replies `Response::Done`; `CheckHost` says what is left.
    FixHost,
    /// Turns that patch on or off (`rdp_patch` in `service.toml`) and applies it or
    /// puts Windows' own Remote Desktop back at once. Without it instances cannot run
    /// on client editions of Windows. Replies as `RepairRdpPatch` does.
    SetRdpPatch {
        on: bool,
    },
    /// Signs the console in as an instance automatically at boot (saved as
    /// `console_autologon` in `service.toml`): the service reads the instance's
    /// stored password into the LSA secret Winlogon reads (`DefaultPassword`)
    /// and points Winlogon at the account; `None` puts Winlogon's values from
    /// before back and removes the secret. Replies `Response::Done`, or `Error`
    /// (with the setting put back) when it cannot.
    SetConsoleAutoLogon {
        instance: Option<String>,
    },
    /// The password of `name`'s Windows account, for the manager to show or copy
    /// when the person asks. Replies `Response::InstancePassword`.
    InstancePassword {
        name: String,
    },
    /// Changes the password of `name`'s Windows account and the stored copy the
    /// service signs in with, to `password` (`instance::validate_password`) or,
    /// with `None`, to a new generated one. A running session carries on. Replies
    /// `Response::Done`, with a warning when only part of it worked.
    ChangePassword {
        name: String,
        #[serde(default)]
        password: Option<Secret>,
    },
    /// What the service knows about updates. Replies `Response::UpdateStatus`.
    UpdateStatus,
    /// Looks for a new version on GitHub now, and downloads it. Replies
    /// `Response::Done` at once; `UpdateStatus` says how it goes.
    CheckForUpdate,
    /// Installs the downloaded update. The service and the manager close, and open
    /// again as the new version; running instances reconnect, which closes Roblox in
    /// every session. With `only_if_idle` it is refused while an instance or Roblox
    /// runs. Replies `Response::Done` once the installer has started.
    InstallUpdate {
        only_if_idle: bool,
    },
    /// Turns installing updates by themselves on or off (`automatic_updates` in
    /// `service.toml`). Replies `Response::Done`.
    SetAutomaticUpdates {
        on: bool,
    },
}

fn default_open_fps() -> u32 {
    crate::view::FOCUSED_FPS
}

/// The longest stream recording.
pub const MAX_RECORD_SECONDS: u32 = 120;

impl Request {
    /// The request's name, for logs and profiles.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Hello { .. } => "hello",
            Self::Ping => "ping",
            Self::ListInstances => "list_instances",
            Self::AddInstance { .. } => "add_instance",
            Self::RobloxOptions => "roblox_options",
            Self::RetrySetup { .. } => "retry_setup",
            Self::SkipSetup { .. } => "skip_setup",
            Self::RemoveInstance { .. } => "remove_instance",
            Self::StartInstance { .. } => "start_instance",
            Self::StopInstance { .. } => "stop_instance",
            Self::CheckHost => "check_host",
            Self::Report { .. } => "report",
            Self::Events { .. } => "events",
            Self::SetResolution { .. } => "set_resolution",
            Self::SetView { .. } => "set_view",
            Self::Input { .. } => "input",
            Self::OfferClipboard { .. } => "offer_clipboard",
            Self::SessionClipboard { .. } => "session_clipboard",
            Self::OfferFiles { .. } => "offer_files",
            Self::SessionFileData { .. } => "session_file_data",
            Self::SessionImageData { .. } => "session_image_data",
            Self::RunInSession { .. } => "run_in_session",
            Self::SetOutput { .. } => "set_output",
            Self::LinkStats { .. } => "link_stats",
            Self::RecordStream { .. } => "record_stream",
            Self::Performance => "performance",
            Self::SetPerformance { .. } => "set_performance",
            Self::SetRobloxFps { .. } => "set_roblox_fps",
            Self::SetVideoDevices { .. } => "set_video_devices",
            Self::OpenGpuScreen { .. } => "open_gpu_screen",
            Self::DrawGpuScreen { .. } => "draw_gpu_screen",
            Self::CloseGpuScreen { .. } => "close_gpu_screen",
            Self::Resources => "resources",
            Self::BrowserSignIn { .. } => "browser_sign_in",
            Self::JoinServer { .. } => "join_server",
            Self::Diagnose => "diagnose",
            Self::RepairRdpPatch => "repair_rdp_patch",
            Self::FixHost => "fix_host",
            Self::SetRdpPatch { .. } => "set_rdp_patch",
            Self::SetConsoleAutoLogon { .. } => "set_console_auto_logon",
            Self::InstancePassword { .. } => "instance_password",
            Self::ChangePassword { .. } => "change_password",
            Self::UpdateStatus => "update_status",
            Self::CheckForUpdate => "check_for_update",
            Self::InstallUpdate { .. } => "install_update",
            Self::SetAutomaticUpdates { .. } => "set_automatic_updates",
        }
    }
}

// Not `Eq`: `Resources` holds percentages.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Response {
    Hello(ServiceInfo),
    Pong,
    Instances {
        instances: Vec<InstanceStatus>,
    },
    HostChecks {
        checks: Vec<HostCheck>,
        /// NIM's Remote Desktop patch (TermWrap) as the host shows it.
        #[serde(default)]
        rdp_patch: RdpPatchInfo,
    },
    Report(Report),
    Events {
        events: Vec<Event>,
    },
    /// The text an instance's session copied last, and how many copies it made
    /// since its service started (0: none, `text` is `None`).
    SessionClipboard {
        copies: u64,
        text: Option<String>,
        /// With files copied: what they are, and `text` is `None`.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<CopiedFile>,
        /// With a picture copied (no text or files): what it is.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        image: Option<CopiedImage>,
    },
    /// Bytes of a file, as base64; none at its end.
    FileData {
        data: String,
    },
    Done {
        warning: Option<String>,
    },
    /// The answer to a `Request::Hello` at another version; the connection then
    /// closes. Both versions, so the client can say which side is out of date.
    ProtocolMismatch {
        service: u32,
        client: u32,
    },
    /// `Request::Input` was queued. `pointer_held`: a program in the session holds
    /// the pointer in place (a game's camera), so send `InputEvent::MouseDelta`
    /// instead of positions.
    InputQueued {
        pointer_held: bool,
    },
    Error {
        message: String,
    },
    LinkStats(LinkStats),
    /// A stream recording finished; it is in `path` (on the service's PC).
    Recording {
        path: String,
    },
    Performance(PerformanceState),
    GpuScreen(GpuScreen),
    RobloxOptions(RobloxOptions),
    Resources(ResourceSnapshot),
    /// See `Request::BrowserSignIn`.
    BrowserSignIn {
        cookie: crate::roblox::Secret,
        user: crate::roblox::RobloxUser,
    },
    /// See `Request::Diagnose`. Boxed: it is much larger than the other answers.
    Diagnostics(Box<crate::diagnostics::DiagnosticReport>),
    /// See `Request::InstancePassword`.
    InstancePassword {
        password: Secret,
    },
    UpdateStatus(UpdateStatus),
}

/// A new instance's Roblox: the launcher to install (an id from
/// `RobloxOptions::launchers`) and the account to sign in with, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewRoblox {
    pub launcher: String,
    pub sign_in: SignIn,
}

/// Where an instance's screen is on the GPU (`Request::OpenGpuScreen`): a ring of
/// RGBA8 textures the service presents into in turn, announced on the frame bus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuScreen {
    /// Which set of textures: a new one after the screen's size changes. The frame
    /// bus names the generation each picture is in.
    pub generation: u32,
    /// The GPU they are on (its LUID: high part, low part), to open them on the
    /// same one.
    pub adapter: (i32, u32),
    pub width: u32,
    pub height: u32,
    /// NT handles to the textures, already valid in the asking process, which
    /// owns them: one per slot.
    pub handles: Vec<u64>,
    /// NT handles to two shared GPU fences, owned like `handles`; `None` where the
    /// service's GPU has no fences (or for an agent's ring), and the service then
    /// waits for its GPU before announcing each picture. `ready` reaches each
    /// picture's frame-bus count once the picture is in its slot: the manager's
    /// GPU waits for it before copying. The manager's GPU signals `released` with
    /// the count of each picture it copied, after the copy, so the service never
    /// overwrites a slot still being copied.
    #[serde(default)]
    pub ready_fence: Option<u64>,
    #[serde(default)]
    pub released_fence: Option<u64>,
}

impl GpuScreen {
    /// Every handle the reply carries, textures and fences.
    pub fn all_handles(&self) -> impl Iterator<Item = u64> + '_ {
        self.handles
            .iter()
            .copied()
            .chain(self.ready_fence)
            .chain(self.released_fence)
    }
}

/// An instance's connection, as the developer overlay shows it. The counters run
/// from when the connection was made; the manager turns the difference between two
/// replies into rates.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkStats {
    /// The service's clock when this was read, in Unix milliseconds.
    pub at_ms: i64,
    pub connected: bool,
    /// Server messages decoded, and their bytes.
    pub updates: u64,
    pub bytes: u64,
    /// Time the connection thread spent decoding, in microseconds.
    pub decode_us: u64,
    /// Pictures the capture agent drew in the session, and the GPU time they took
    /// in microseconds (0 without an agent). The `serde(default)`s in this file are
    /// for hand-written JSON, not for other versions: the
    /// handshake refuses those.
    #[serde(default)]
    pub agent_pictures: u64,
    #[serde(default)]
    pub agent_capture_us: u64,
    /// Pictures published on the frame bus, and those published before the server
    /// paused (which may show an update half drawn).
    pub pictures: u64,
    pub forced: u64,
    /// Pixels the server's updates covered.
    pub pixels: u64,
    /// Frames the server ended (graphics pipeline only).
    pub server_frames: u64,
    pub width: u16,
    pub height: u16,
    /// Shortest time between pictures, and whether reading is paced.
    pub picture_every_ms: u64,
    pub paced: bool,
    /// `bitmaps`, `pipeline` or `h264`.
    pub graphics: String,
    /// The graphics pipeline version and flags the server agreed to.
    pub pipeline: Option<String>,
    /// Pipeline updates per codec.
    pub codecs: Vec<(String, u64)>,
    /// What decodes the screen.
    pub decoder: String,
    /// The connection: transport and TLS.
    pub transport: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceStatus {
    pub name: String,
    pub account: String,
    /// Whether the instance should be running.
    pub running: bool,
    pub link: LinkStatus,
    pub session: Option<SessionStatus>,
    #[serde(default)]
    pub resolution: Resolution,
    /// Its Roblox account and setup; `None` for an instance made without one.
    #[serde(default)]
    pub roblox: Option<InstanceRoblox>,
    /// The screen went silent and the connection did not answer the service's
    /// request for the whole screen again: it is stuck, not just unchanging.
    /// False while pictures arrive, or the screen is merely static.
    #[serde(default)]
    pub screen_unanswered: bool,
    /// What the service is doing to the instance right now; while it is, other
    /// starts, stops and removals of the instance are refused.
    #[serde(default)]
    pub activity: Option<InstanceActivity>,
}

/// A start, stop, restart or removal the service is carrying out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstanceActivity {
    Starting,
    Stopping,
    Restarting,
    Removing,
    /// A new connection to the same session (a resolution change, the freeze
    /// watch, new performance settings).
    Reconnecting,
    ChangingPassword,
}

impl InstanceActivity {
    /// The state as the manager shows it, e.g. "Stopping…".
    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "Starting…",
            Self::Stopping => "Stopping…",
            Self::Restarting => "Restarting…",
            Self::Removing => "Removing…",
            Self::Reconnecting => "Reconnecting…",
            Self::ChangingPassword => "Changing password…",
        }
    }

    /// The state in a sentence, e.g. "is being stopped".
    pub fn describe(self) -> &'static str {
        match self {
            Self::Starting => "is starting",
            Self::Stopping => "is being stopped",
            Self::Restarting => "is restarting",
            Self::Removing => "is being removed",
            Self::Reconnecting => "is reconnecting",
            Self::ChangingPassword => "is getting a new password",
        }
    }
}

/// The RDP connection that keeps the instance's session active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum LinkStatus {
    Stopped,
    /// Waiting for its turn: only a few instances sign in at once.
    Queued,
    Connecting,
    Connected,
    Retrying {
        attempt: u32,
        error: String,
    },
    /// Someone else took the session, or signed it out: NIM leaves it alone
    /// until the instance is started again (a reconnect closes Roblox in every
    /// session on the PC).
    Held {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionStatus {
    pub id: u32,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceInfo {
    pub protocol: u32,
    pub version: String,
    pub pid: u32,
}

pub fn write_message<W: Write, T: Serialize>(writer: &mut W, message: &T) -> io::Result<()> {
    let body = serde_json::to_vec(message).map_err(io::Error::other)?;
    let length = u32::try_from(body.len())
        .ok()
        .filter(|_| body.len() <= MAX_MESSAGE_BYTES)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "message too large"))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&length.to_le_bytes());
    frame.extend_from_slice(&body);
    writer.write_all(&frame)?;
    writer.flush()
}

pub fn read_message<R: Read, T: DeserializeOwned>(reader: &mut R) -> io::Result<T> {
    let body = read_frame(reader)?;
    serde_json::from_slice(&body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, crate::privacy::json_error(&e)))
}

/// One message's bytes, not yet parsed: whatever they hold, the stream is at the
/// start of the next message afterwards.
pub fn read_frame<R: Read>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "message too large",
        ));
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    Ok(body)
}

/// Per-connection state on the service side. The first request must be a
/// `Hello` with a matching protocol version.
#[derive(Debug, Default)]
pub struct Connection {
    greeted: bool,
}

pub struct Reply {
    pub response: Response,
    pub close: bool,
}

impl Connection {
    /// Whether the client said hello at this version.
    pub fn greeted(&self) -> bool {
        self.greeted
    }

    /// The reply to a message that is not a request this version knows (a newer
    /// client's, or garbage). Before the handshake the connection closes.
    pub fn unreadable(&self, error: &serde_json::Error) -> Reply {
        Reply {
            response: Response::Error {
                message: format!(
                    "the NIM service cannot read this request: {}",
                    crate::privacy::json_error(error)
                ),
            },
            close: !self.greeted,
        }
    }

    /// Handles the handshake and `Ping`. Returns `None` for requests the service
    /// itself must answer.
    pub fn gate(&mut self, request: &Request, info: &ServiceInfo) -> Option<Reply> {
        let reply = |response, close| Some(Reply { response, close });
        match (request, self.greeted) {
            (Request::Hello { protocol, .. }, _) if *protocol == info.protocol => {
                self.greeted = true;
                reply(Response::Hello(info.clone()), false)
            }
            (Request::Hello { protocol, .. }, _) => reply(
                Response::ProtocolMismatch {
                    service: info.protocol,
                    client: *protocol,
                },
                true,
            ),
            (_, false) => reply(
                Response::Error {
                    message: "the first request must be hello".into(),
                },
                true,
            ),
            (Request::Ping, true) => reply(Response::Pong, false),
            (_, true) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> ServiceInfo {
        ServiceInfo {
            protocol: PROTOCOL_VERSION,
            version: "0.1.0".into(),
            pid: 42,
        }
    }

    #[test]
    fn round_trips_messages() {
        let mut buffer = Vec::new();
        let request = Request::Hello {
            protocol: 1,
            client: "test".into(),
        };
        write_message(&mut buffer, &request).unwrap();
        write_message(&mut buffer, &Request::Ping).unwrap();
        let mut reader = buffer.as_slice();
        let status = LinkStatus::Retrying {
            attempt: 2,
            error: "refused".into(),
        };
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(
            json,
            r#"{"state":"retrying","attempt":2,"error":"refused"}"#
        );
        assert_eq!(read_message::<_, Request>(&mut reader).unwrap(), request);
        assert_eq!(
            read_message::<_, Request>(&mut reader).unwrap(),
            Request::Ping
        );
    }

    #[test]
    fn round_trips_link_stats() {
        let stats = LinkStats {
            at_ms: 5,
            connected: true,
            updates: 7,
            codecs: vec![("Planar".into(), 3)],
            pipeline: Some("V8".into()),
            ..LinkStats::default()
        };
        let mut buffer = Vec::new();
        write_message(&mut buffer, &Response::LinkStats(stats.clone())).unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(
            read_message::<_, Response>(&mut reader).unwrap(),
            Response::LinkStats(stats)
        );
        assert_eq!(Request::LinkStats { name: "a".into() }.kind(), "link_stats");
    }

    #[test]
    fn password_messages_round_trip_and_stay_out_of_debug_output() {
        let secret = || Secret::new("hunter2-hunter2".into());
        let requests = [
            Request::AddInstance {
                name: "a".into(),
                roblox: None,
                resolution: None,
                password: Some(secret()),
            },
            Request::ChangePassword {
                name: "a".into(),
                password: Some(secret()),
            },
        ];
        for request in requests {
            assert!(!format!("{request:?}").contains("hunter2"));
            let mut buffer = Vec::new();
            write_message(&mut buffer, &request).unwrap();
            assert_eq!(
                read_message::<_, Request>(&mut buffer.as_slice()).unwrap(),
                request
            );
        }
        let reply = Response::InstancePassword { password: secret() };
        assert!(!format!("{reply:?}").contains("hunter2"));
        // Left out, the service generates one.
        let request: Request =
            serde_json::from_str(r#"{"type":"add_instance","name":"a"}"#).unwrap();
        assert!(matches!(
            request,
            Request::AddInstance { password: None, .. }
        ));
    }

    #[test]
    fn round_trips_performance_messages() {
        let set = Request::SetPerformance {
            settings: PerformanceSettings {
                gpu_rendering: Some(false),
                ..PerformanceSettings::default()
            },
        };
        let reply = Response::Performance(PerformanceState {
            wanted: PerformanceSettings::default(),
            actual: vec![true, true, false, false, true],
            graphics: "h264".into(),
            problems: vec!["x".into()],
            restart_windows: true,
            video: VideoDevices {
                decode_gpu: Some("GPU A".into()),
            },
            roblox_fps: 60,
            gpus: vec![crate::performance::GpuChoice {
                name: "GPU A".into(),
                vendor: "NVIDIA".into(),
            }],
        });
        let mut buffer = Vec::new();
        write_message(&mut buffer, &set).unwrap();
        write_message(&mut buffer, &reply).unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(read_message::<_, Request>(&mut reader).unwrap(), set);
        assert_eq!(read_message::<_, Response>(&mut reader).unwrap(), reply);
        assert_eq!(set.kind(), "set_performance");
    }

    #[test]
    fn round_trips_gpu_screen_messages() {
        let open = Request::OpenGpuScreen { name: "a".into() };
        let reply = Response::GpuScreen(GpuScreen {
            generation: 3,
            adapter: (-1, 0x1234),
            width: 1366,
            height: 768,
            handles: vec![0x4c4, u64::MAX],
            ready_fence: Some(0x4c8),
            released_fence: Some(0x4cc),
        });
        let mut buffer = Vec::new();
        write_message(&mut buffer, &open).unwrap();
        write_message(&mut buffer, &reply).unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(read_message::<_, Request>(&mut reader).unwrap(), open);
        assert_eq!(read_message::<_, Response>(&mut reader).unwrap(), reply);
        assert_eq!(open.kind(), "open_gpu_screen");
        assert_eq!(
            reply_screen(&reply).all_handles().collect::<Vec<_>>(),
            [0x4c4, u64::MAX, 0x4c8, 0x4cc],
            "fences closed with the textures"
        );
    }

    fn reply_screen(reply: &Response) -> GpuScreen {
        match reply {
            Response::GpuScreen(screen) => screen.clone(),
            other => panic!("not a screen: {other:?}"),
        }
    }

    #[test]
    fn gpu_screens_without_fences_still_read() {
        // As a service without fences writes it.
        let json = r#"{"generation":1,"adapter":[0,1],"width":2,"height":2,"handles":[5]}"#;
        let screen: GpuScreen = serde_json::from_str(json).unwrap();
        assert_eq!((screen.ready_fence, screen.released_fence), (None, None));
        assert_eq!(screen.all_handles().collect::<Vec<_>>(), [5]);
    }

    #[test]
    fn round_trips_history_messages() {
        use crate::history::{EventKind, build_report};
        let event = Event::new(5, EventKind::Lost).instance("a").detail("reset");
        let report = build_report(&["a".into()], &[], std::slice::from_ref(&event), &[], 0, 10);
        let mut buffer = Vec::new();
        write_message(&mut buffer, &Request::Report { hours: 24 }).unwrap();
        write_message(&mut buffer, &Response::Report(report.clone())).unwrap();
        write_message(
            &mut buffer,
            &Response::Events {
                events: vec![event.clone()],
            },
        )
        .unwrap();
        let mut reader = buffer.as_slice();
        assert_eq!(
            read_message::<_, Request>(&mut reader).unwrap(),
            Request::Report { hours: 24 }
        );
        assert_eq!(
            read_message::<_, Response>(&mut reader).unwrap(),
            Response::Report(report)
        );
        assert_eq!(
            read_message::<_, Response>(&mut reader).unwrap(),
            Response::Events {
                events: vec![event]
            }
        );
    }

    #[test]
    fn rejects_oversized_frames() {
        let mut frame = u32::try_from(MAX_MESSAGE_BYTES + 1)
            .unwrap()
            .to_le_bytes()
            .to_vec();
        frame.extend_from_slice(b"{}");
        let err = read_message::<_, Request>(&mut frame.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn rejects_truncated_frames() {
        let mut buffer = Vec::new();
        write_message(&mut buffer, &Request::Ping).unwrap();
        buffer.pop();
        let err = read_message::<_, Request>(&mut buffer.as_slice()).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn requires_hello_first() {
        let mut connection = Connection::default();
        let reply = connection.gate(&Request::ListInstances, &info()).unwrap();
        assert!(reply.close);
        assert!(matches!(reply.response, Response::Error { .. }));
    }

    #[test]
    fn hello_then_ping_then_service_requests() {
        let mut connection = Connection::default();
        let hello = Request::Hello {
            protocol: PROTOCOL_VERSION,
            client: "test".into(),
        };
        let reply = connection.gate(&hello, &info()).unwrap();
        assert_eq!(reply.response, Response::Hello(info()));
        assert!(!reply.close);
        let reply = connection.gate(&Request::Ping, &info()).unwrap();
        assert_eq!(reply.response, Response::Pong);
        assert!(connection.gate(&Request::ListInstances, &info()).is_none());
    }

    #[test]
    fn refuses_other_protocol_versions() {
        let mut connection = Connection::default();
        let hello = Request::Hello {
            protocol: PROTOCOL_VERSION + 1,
            client: "test".into(),
        };
        let reply = connection.gate(&hello, &info()).unwrap();
        assert!(reply.close);
        assert_eq!(
            reply.response,
            Response::ProtocolMismatch {
                service: PROTOCOL_VERSION,
                client: PROTOCOL_VERSION + 1,
            }
        );
        let json = serde_json::to_string(&reply.response).unwrap();
        assert_eq!(
            json,
            format!(
                r#"{{"type":"protocol_mismatch","service":{},"client":{}}}"#,
                PROTOCOL_VERSION,
                PROTOCOL_VERSION + 1
            )
        );
    }

    #[test]
    fn unknown_requests_are_answered_not_dropped() {
        let mut buffer = Vec::new();
        write_message(
            &mut buffer,
            &serde_json::json!({ "type": "from_the_future", "x": 1 }),
        )
        .unwrap();
        write_message(&mut buffer, &Request::Ping).unwrap();
        let mut reader = buffer.as_slice();
        let frame = read_frame(&mut reader).unwrap();
        let error = serde_json::from_slice::<Request>(&frame).unwrap_err();

        let mut connection = Connection::default();
        assert!(connection.unreadable(&error).close);
        let hello = Request::Hello {
            protocol: PROTOCOL_VERSION,
            client: "test".into(),
        };
        connection.gate(&hello, &info()).unwrap();
        let reply = connection.unreadable(&error);
        assert!(!reply.close);
        assert!(matches!(reply.response, Response::Error { .. }));
        // The stream is still in step: the next message reads as itself.
        assert_eq!(
            read_message::<_, Request>(&mut reader).unwrap(),
            Request::Ping
        );
    }

    /// The tags serde knows for `T`, from the error naming the variants expected.
    fn tags<T: DeserializeOwned + std::fmt::Debug>() -> Vec<String> {
        let error = serde_json::from_str::<T>(r#"{"type":"\u0000"}"#).unwrap_err();
        let message = error.to_string();
        let list = message
            .split("expected one of ")
            .nth(1)
            .unwrap_or_else(|| panic!("no variant list in {message:?}"));
        list.split(',')
            .map(|tag| {
                tag.trim()
                    .split('`')
                    .nth(1)
                    .unwrap_or_else(|| panic!("odd tag in {message:?}"))
                    .to_owned()
            })
            .collect()
    }

    /// Every request and response tag of protocol 47. A change here is a change to
    /// the contract: bump `PROTOCOL_VERSION`, add a line to its history, and
    /// update this list with it.
    const GOLDEN_VERSION: u32 = 47;
    const GOLDEN_REQUESTS: &[&str] = &[
        "hello",
        "ping",
        "list_instances",
        "add_instance",
        "roblox_options",
        "retry_setup",
        "skip_setup",
        "remove_instance",
        "start_instance",
        "stop_instance",
        "check_host",
        "report",
        "events",
        "set_resolution",
        "set_view",
        "input",
        "offer_clipboard",
        "offer_files",
        "session_clipboard",
        "session_file_data",
        "session_image_data",
        "run_in_session",
        "set_output",
        "link_stats",
        "record_stream",
        "performance",
        "set_performance",
        "set_roblox_fps",
        "set_video_devices",
        "open_gpu_screen",
        "draw_gpu_screen",
        "close_gpu_screen",
        "resources",
        "browser_sign_in",
        "join_server",
        "diagnose",
        "repair_rdp_patch",
        "fix_host",
        "set_rdp_patch",
        "set_console_auto_logon",
        "instance_password",
        "change_password",
        "update_status",
        "check_for_update",
        "install_update",
        "set_automatic_updates",
    ];
    const GOLDEN_RESPONSES: &[&str] = &[
        "hello",
        "pong",
        "instances",
        "host_checks",
        "report",
        "events",
        "session_clipboard",
        "file_data",
        "done",
        "protocol_mismatch",
        "input_queued",
        "error",
        "link_stats",
        "recording",
        "performance",
        "gpu_screen",
        "roblox_options",
        "resources",
        "browser_sign_in",
        "diagnostics",
        "instance_password",
        "update_status",
    ];

    #[test]
    fn golden_tags_match_this_version() {
        assert_eq!(
            PROTOCOL_VERSION, GOLDEN_VERSION,
            "update the golden tag lists for the new version"
        );
        assert_eq!(tags::<Request>(), GOLDEN_REQUESTS);
        assert_eq!(tags::<Response>(), GOLDEN_RESPONSES);
    }
}
