//! RDP connections that keep instance sessions active, and the supervisor that
//! reconnects them.

use std::sync::Arc;
use std::time::Duration;

use nim_core::input::InputEvent;
use nim_core::stop::StopFlag;
use nim_core::video::{CompositorFactory, DecoderFactory};

pub mod clipboard;
mod cliprdr;
pub mod gate;
mod ironrdp_link;
pub mod meter;
pub mod pointer_lock;
mod socket;
pub mod supervisor;

pub use clipboard::{Copied, SharedClipboard};
pub use meter::LinkMeter;

/// A changed area of the screen; `right` and `bottom` are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Dirty {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

impl Dirty {
    pub fn union(self, other: Self) -> Self {
        Self {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// Receives the instance's screen as it changes. Called on the connection's thread.
pub trait FrameSink: Send + Sync {
    /// `image` holds `width × height` RGBA pixels in rows `stride` bytes apart;
    /// `dirty` covers everything that changed since the previous call.
    fn frame(&self, image: &[u8], stride: usize, width: u16, height: u16, dirty: Dirty);

    /// The shortest time between two calls to `frame`; asked before each one, so it
    /// can change while connected.
    fn interval(&self) -> Duration;
}

/// Keyboard and mouse waiting to go into the session.
pub trait InputSource: Send + Sync {
    /// Everything queued since the last call, oldest first.
    fn take(&self) -> Vec<InputEvent>;

    /// Whether a program in the session holds the pointer in place (see
    /// `pointer_lock`), so the manager should send movement, not positions.
    fn set_pointer_held(&self, _held: bool) {}
}

/// Sees each H.264 access unit the connection receives, before it is decoded. For
/// recording real streams to test decoders with.
pub trait StreamTap: Send + Sync {
    fn access_unit(&self, data: &[u8]);
    /// A new graphics channel started.
    fn graphics_started(&self) {}
    /// One decompressed message the graphics channel received (see `nim_core::gfx`).
    fn graphics(&self, _data: &[u8]) {}
}

/// Whether the server should stop sending the screen (RDP Suppress Output). Asked
/// before each read, so it can change while connected. For testing what a session
/// does without a client taking its screen.
pub trait OutputSwitch: Send + Sync {
    fn suppressed(&self) -> bool;
}

/// How to ask the server to send the screen.
#[derive(Clone, Default)]
pub enum Graphics {
    /// Compressed bitmaps.
    #[default]
    Bitmaps,
    /// The graphics pipeline; with H.264 when given a decoder.
    Pipeline {
        h264: Option<DecoderFactory>,
        /// Composes the surfaces, H.264 included, somewhere else (on the GPU), when
        /// given and it can be made; `h264` then only takes over if it fails.
        gpu: Option<CompositorFactory>,
        /// Whether a screen shown at 30 fps acknowledges frames only as fast as
        /// it shows them, so the server encodes fewer (see `ironrdp_link`).
        pace_acks: bool,
    },
}

impl Graphics {
    /// How the overlay and logs name the mode.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Bitmaps => "bitmaps",
            Self::Pipeline { h264: None, .. } => "pipeline",
            Self::Pipeline {
                h264: Some(_),
                gpu: Some(_),
                ..
            } => "pipeline with H.264, composed on the GPU",
            Self::Pipeline { h264: Some(_), .. } => "pipeline with H.264",
        }
    }
}

/// Where and as whom to connect.
#[derive(Clone)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub domain: Option<String>,
    /// Wiped when dropped. IronRDP takes a plain copy for the connection.
    pub password: zeroize::Zeroizing<String>,
    pub width: u16,
    pub height: u16,
    /// Where to send the screen, if anywhere.
    pub frames: Option<Arc<dyn FrameSink>>,
    /// Where keyboard and mouse input comes from, if anywhere.
    pub input: Option<Arc<dyn InputSource>>,
    /// The clipboard shared with the session, if any.
    pub clipboard: Option<Arc<SharedClipboard>>,
    pub graphics: Graphics,
    /// Whether to suppress the server's screen updates, if anything says so.
    pub output: Option<Arc<dyn OutputSwitch>>,
    /// Where to count what the connection receives and decodes, if anywhere.
    pub meter: Option<Arc<LinkMeter>>,
    /// What sees the H.264 stream, if anything.
    pub tap: Option<Arc<dyn StreamTap>>,
}

impl std::fmt::Debug for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Target")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("domain", &self.domain)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("frames", &self.frames.is_some())
            .field("input", &self.input.is_some())
            .field("clipboard", &self.clipboard.is_some())
            .field("graphics", &self.graphics.label())
            .field("output", &self.output.is_some())
            .finish_non_exhaustive()
    }
}

/// Why a connection ended, as the supervisor tells it apart: which ends to try
/// again, and which to leave alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// The connection could not be made: the server, TLS, signing in, or what to
    /// connect with (a stored password that cannot be read).
    Setup(String),
    /// The network connection broke.
    Transport(String),
    /// The server ended the connection on purpose; `detail` says why, as it did.
    Ended { why: Ended, detail: String },
    /// The session kept sending what this client cannot handle.
    Protocol(String),
    /// The connection code panicked.
    Panicked,
}

/// Why the server ended a connection, where it matters what to do next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ended {
    /// The session's desktop compositor (DWM) crashed.
    DwmCrash,
    /// Another connection took the session: someone signed in to the instance's
    /// account with Remote Desktop.
    OtherConnection,
    /// The session was signed out, by its user or by an administrator.
    LoggedOff,
    /// Any other reason.
    Other,
}

impl LinkError {
    /// Whether to leave the session alone rather than reconnect: reconnecting
    /// would take it back from whoever took it, or sign in a session someone
    /// signed out, and every new connection closes Roblox in every session.
    pub fn holds(&self) -> bool {
        matches!(
            self,
            Self::Ended {
                why: Ended::OtherConnection | Ended::LoggedOff,
                ..
            }
        )
    }

    pub fn is_dwm_crash(&self) -> bool {
        matches!(
            self,
            Self::Ended {
                why: Ended::DwmCrash,
                ..
            }
        )
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Setup(message) | Self::Transport(message) | Self::Protocol(message) => {
                f.write_str(message)
            }
            Self::Ended { detail, .. } => write!(f, "the server ended the connection: {detail}"),
            Self::Panicked => f.write_str("the connection code panicked"),
        }
    }
}

impl std::error::Error for LinkError {}

/// One way of holding a session open.
pub trait Link: Send + Sync + 'static {
    /// Connects and keeps the connection until `stop` is set (then disconnects cleanly
    /// and returns `Ok`) or the connection ends (returns `Err`). Calls `connected`
    /// once the session is active.
    fn run(
        &self,
        target: &Target,
        stop: &StopFlag,
        connected: &mut dyn FnMut(),
    ) -> Result<(), LinkError>;
}

/// The IronRDP client.
pub fn default_link() -> Arc<dyn Link> {
    Arc::new(ironrdp_link::IronRdpLink)
}
