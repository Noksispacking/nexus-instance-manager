//! A blocking IronRDP client tuned for loopback: TCP only, LAN connection type, no
//! bulk compression, and no Suppress Output, so the session keeps rendering.
//!
//! Once signed in, the socket is non-blocking and the loop waits on it with
//! `WSAPoll` (see `socket`): no receive timeouts, and a passing socket error is
//! tried again rather than ending the connection, since every reconnect closes
//! Roblox in all sessions.
//!
//! A screen read continuously (the open instance, fast previews) is published as
//! soon as a whole frame is in: with the graphics pipeline, at every frame the
//! server ends; with bitmap updates, which mark no frames, once the server has
//! stopped sending. Not at a fixed time, which would publish an update half drawn
//! (tearing) and beat against the session's own frame rate.
//!
//! Screens shown only as previews are paced: the connection is read just before
//! each preview is due and left unread in between. The server cannot send while
//! the small receive buffer is full, so it merges the changes it holds back into
//! its next update instead of encoding and sending every frame; neither side
//! spends time on frames nobody sees. The session itself keeps rendering.
//!
//! A screen read continuously but shown at 30 fps (the open instance, capped) is
//! paced by the graphics pipeline's frame acknowledgements instead: each frame's
//! `FrameAcknowledge` is held and one is released per picture interval. Windows
//! skips frames a client has not acknowledged yet (MS-RDPEGFX 3.2.1.2; the
//! "Frames Skipped/Second (Insufficient Client Resources)" counter), so it encodes
//! about 30 frames a second instead of 60, and the service decodes as many.

use std::io::{self, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ironrdp_blocking::Framed;
use ironrdp_connector::connection_activation::ConnectionActivationFactory;
use ironrdp_connector::sspi::generator::NetworkRequest;
use ironrdp_connector::sspi::network_client::NetworkClient;
use ironrdp_connector::{
    ClientConnector, Config, ConnectionOutcome, ConnectionResult, Credentials, DesktopSize,
    ServerName,
};
use ironrdp_graphics::image_processing::PixelFormat;
use ironrdp_pdu::gcc::{ConnectionType, KeyboardType};
use ironrdp_pdu::input::MouseRelPdu;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};
use ironrdp_pdu::input::mouse_rel::PointerRelFlags;
use ironrdp_pdu::rdp::capability_sets::{InputFlags, MajorPlatformType, RailSupportLevel};
use ironrdp_pdu::rdp::client_info::{PerformanceFlags, TimezoneInfo};
use ironrdp_session::image::DecodedImage;
use ironrdp_session::{ActiveStage, ActiveStageBuilder, ActiveStageOutput};
use nim_core::stop::StopFlag;
use rustls::pki_types::ServerName as TlsServerName;
use tracing::{debug, info, warn};

use crate::cliprdr::Clipboard;
use crate::meter::Codec;
use crate::pointer_lock::PointerLock;
use crate::socket::{self, Ready};
use crate::{
    Dirty, Ended, FrameSink, Graphics, InputSource, Link, LinkError, LinkMeter, StreamTap, Target,
};
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::client::{
    BitmapUpdate, GraphicsPipelineClient, GraphicsPipelineHandler, SurfaceAccelerator,
};
use ironrdp_egfx::decode::{DecoderError, DecoderResult, H264Decoder, Yuv420Frame};
use ironrdp_egfx::pdu::{
    CacheToSurfacePdu, Codec1Type, SolidFillPdu, SurfaceToCachePdu, SurfaceToSurfacePdu,
};
use ironrdp_input::{Database, MousePosition, Operation, Scancode, WheelRotations};
use ironrdp_pdu::geometry::ExclusiveRectangle;
use nim_core::input::{InputEvent, LockKeys, MouseButton};
use nim_core::video::{
    Avc444Layout, CompositorTimes, GpuWait, Rect, SurfaceCompositor, VideoDecoder,
};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(20);
/// How often the session loop wakes to check for a stop request.
/// Also the longest a screen change waits for the frame sink once updates stop
/// arriving, and the longest input waits to be sent.
const POLL: Duration = Duration::from_millis(10);
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
/// Screens published at least this far apart are paced (2–10 fps previews, and
/// instances off screen).
const PACE_FROM: Duration = Duration::from_millis(100);
/// How long before a paced picture is due reading resumes: time to take in what
/// the server held back and the update that follows.
const DRAIN: Duration = Duration::from_millis(30);
/// The longest a change on a continuously read screen waits for the server to
/// pause before it is published anyway, for a server that never pauses.
const HOLD_AT_MOST: Duration = Duration::from_millis(33);
/// Screens published at least this far apart hold their frame acknowledgements
/// back (30 fps or slower; not 60): one goes per picture, so Windows renders and
/// encodes about as many frames as are shown. Paced screens too, which are also
/// read only shortly before each picture: reading rarely alone left Windows
/// encoding at its full rate.
const ACK_PACE_FROM: Duration = Duration::from_millis(25);
/// Acknowledgements held at most. More means the server does not wait for them, so
/// the surplus is sent at once rather than held further.
const ACKS_HELD_AT_MOST: usize = 4;
/// How often each connection logs what it decoded.
const STATS_EVERY: Duration = Duration::from_secs(60);
/// The socket's receive buffer. Small, so that an unread connection soon stops the
/// server; ample on loopback, where it refills in microseconds.
const RECEIVE_BUFFER: usize = 128 * 1024;

type TlsStream = rustls::StreamOwned<rustls::ClientConnection, TcpStream>;

pub struct IronRdpLink;

impl Link for IronRdpLink {
    fn run(
        &self,
        target: &Target,
        stop: &StopFlag,
        connected: &mut dyn FnMut(),
    ) -> Result<(), LinkError> {
        // However the connection ends (a panic included), the session no longer
        // holds the pointer as far as the manager is concerned.
        let _let_go = LetGoOfPointer(target.input.as_deref());
        let (result, framed, decoder, deferred, clipboard) = {
            let _span = tracing::trace_span!("connect", user = target.username.as_str()).entered();
            connect(target, stop).map_err(LinkError::Setup)?
        };
        let sources = Sources {
            frames: target.frames.as_deref(),
            input: target.input.as_deref(),
            account: &target.username,
            graphics: target.graphics.label(),
            output: target.output.as_deref(),
            meter: target.meter.as_deref(),
            pace_acks: matches!(
                target.graphics,
                Graphics::Pipeline {
                    pace_acks: true,
                    ..
                }
            ),
        };
        if let Some(meter) = sources.meter {
            meter.connected(
                sources.graphics,
                &decoder,
                &transport(target, &framed),
                (result.desktop_size.width, result.desktop_size.height),
            );
        }
        let held = hold(
            result, framed, stop, &sources, deferred, clipboard, connected,
        );
        if let Some(meter) = sources.meter {
            meter.disconnected();
            if held.as_ref().is_err_and(LinkError::is_dwm_crash) {
                meter.dwm_crashed();
            }
        }
        held
    }
}

/// Clears "the session holds the pointer" when dropped.
struct LetGoOfPointer<'a>(Option<&'a dyn InputSource>);

impl Drop for LetGoOfPointer<'_> {
    fn drop(&mut self) {
        if let Some(input) = self.0 {
            input.set_pointer_held(false);
        }
    }
}

fn config(target: &Target) -> Config {
    Config {
        desktop_size: DesktopSize {
            width: target.width,
            height: target.height,
        },
        monitor_layout: None,
        desktop_scale_factor: 0,
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        // Movement by an amount, for a game holding the pointer in place (see
        // `pointer_lock`), where the server supports it (Windows 11 24H2 and
        // Server 2025 on); positions otherwise. Announces RDP 10.12.
        relative_mouse_input: true,
        enable_tls: true,
        enable_credssp: true,
        enable_standard_rdp_security: false,
        credentials: Credentials::UsernamePassword {
            username: target.username.clone(),
            password: target.password.to_string(),
        },
        domain: target.domain.clone(),
        client_build: 0,
        client_name: "nim".into(),
        keyboard_type: KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_functional_keys_count: 12,
        keyboard_layout: 0,
        connection_type: ConnectionType::Lan,
        ime_file_name: String::new(),
        bitmap: None,
        dig_product_id: String::new(),
        client_dir: String::new(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        platform: MajorPlatformType::WINDOWS,
        hardware_id: None,
        request_data: None,
        // Sign in with the supplied credentials instead of showing the Windows sign-in screen.
        autologon: true,
        enable_audio_playback: false,
        enable_audio_capture: false,
        // A black desktop with no wallpaper, window contents dragged as an
        // outline, no menu animations, no cursor shadow and no font smoothing:
        // less for the session to draw and for Remote Desktop to encode.
        performance_flags: PerformanceFlags::DISABLE_WALLPAPER
            | PerformanceFlags::DISABLE_FULLWINDOWDRAG
            | PerformanceFlags::DISABLE_MENUANIMATIONS
            | PerformanceFlags::DISABLE_CURSOR_SHADOW,
        license_cache: None,
        timezone_info: TimezoneInfo::default(),
        compression_type: None,
        // Pointer updates, for where the session puts its pointer (see
        // `pointer_lock`); the pointer is not drawn, the PC's own shows instead.
        enable_server_pointer: true,
        pointer_software_rendering: false,
        multitransport_flags: None,
        support_dyn_vc_gfx_protocol: matches!(target.graphics, Graphics::Pipeline { .. }),
    }
}

/// The connection as the developer overlay describes it: transport and TLS.
fn transport(target: &Target, framed: &Framed<TlsStream>) -> String {
    let (stream, _) = framed.get_inner();
    let tls = match (
        stream.conn.protocol_version(),
        stream.conn.negotiated_cipher_suite(),
    ) {
        (Some(version), Some(suite)) => format!("{version:?} {:?}", suite.suite()),
        _ => "TLS".into(),
    };
    format!(
        "RDP over TCP to {}:{}, {tls}, CredSSP",
        target.host, target.port
    )
}

/// What decodes the screen, for the developer overlay.
fn decoder_description(graphics: &Graphics, h264: Option<&str>) -> String {
    let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    match (graphics, h264) {
        (Graphics::Bitmaps, _) => {
            "CPU: IronRDP bitmap codecs (NIM's copy), connection thread".into()
        }
        (Graphics::Pipeline { .. }, None) => {
            format!("CPU: IronRDP progressive, ClearCodec, planar (NIM's copy), {threads} threads")
        }
        (Graphics::Pipeline { .. }, Some(h264)) => {
            format!("{h264}; other codecs on the CPU, {threads} threads")
        }
    }
}

/// What `connect` made: the connection, a description of its decoder, and, with
/// a GPU compositor, the flag it sets while it holds back changes, and with a
/// shared clipboard, what drives its channel.
type Connected = (
    ConnectionResult,
    Framed<TlsStream>,
    String,
    Option<Arc<Held>>,
    Option<Clipboard>,
);

/// Connects and signs in. Also returns what decodes the screen, for the overlay.
fn connect(target: &Target, stop: &StopFlag) -> Result<Connected, String> {
    let address = (target.host.as_str(), target.port)
        .to_socket_addrs()
        .map_err(|e| format!("cannot resolve {}: {e}", target.host))?
        .next()
        .ok_or_else(|| format!("cannot resolve {}", target.host))?;
    if stop.is_set() {
        return Err(STOPPED_DURING_SETUP.into());
    }
    let tcp =
        open(address).map_err(|e| format!("cannot reach Remote Desktop at {address}: {e}"))?;
    tcp.set_nodelay(true).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let client_address = tcp.local_addr().map_err(|e| e.to_string())?;
    let watch = tcp.try_clone().ok();
    let connected = watched(watch, stop, || handshake(target, tcp, client_address));
    match connected {
        Err(_) if stop.is_set() => Err(STOPPED_DURING_SETUP.into()),
        other => other,
    }
}

/// Everything after the socket is open: X.224, TLS, CredSSP, capabilities.
fn handshake(
    target: &Target,
    tcp: TcpStream,
    client_address: std::net::SocketAddr,
) -> Result<Connected, String> {
    let mut framed = Framed::new(tcp);
    let mut connector = ClientConnector::new(config(target), client_address);
    let clipboard = target.clipboard.clone().map(|shared| {
        let (channel, clipboard) = Clipboard::new(shared, &target.username);
        connector.attach_static_channel(channel);
        clipboard
    });
    let mut h264_description = None;
    let mut deferred = None;
    if let Graphics::Pipeline { h264, gpu, .. } = &target.graphics {
        let decoder = h264.as_ref().and_then(|make| match make() {
            Ok(decoder) => {
                h264_description = Some(decoder.describe());
                Some(Box::new(Avc {
                    decoder,
                    tap: target.tap.clone(),
                }) as Box<dyn H264Decoder>)
            }
            Err(e) => {
                warn!(
                    account = target.username.as_str(),
                    "no H.264 decoder, so the pipeline's other codecs are used: {e}"
                );
                None
            }
        });
        let handler = Pipeline {
            meter: target.meter.clone(),
        };
        let has_decoder = decoder.is_some();
        let mut pipeline = GraphicsPipelineClient::new(Box::new(handler), decoder)
            .with_log_name(target.username.as_str());
        if let Some(tap) = &target.tap {
            pipeline = pipeline.with_tap(Box::new(GraphicsTapTo(tap.clone())));
        }
        // Only with an H.264 decoder: the server sends H.264 only then, and the
        // decoder takes over if the GPU fails.
        if let Some(make) = gpu.as_ref().filter(|_| has_decoder) {
            match make() {
                Ok(compositor) => {
                    let gpu = compositor.describe();
                    h264_description = h264_description.map(|cpu| format!("{gpu} (else {cpu})"));
                    let accelerate = Accelerate::new(
                        compositor,
                        target.tap.clone(),
                        target.meter.clone(),
                        target.username.clone(),
                    );
                    deferred = Some(accelerate.pending.clone());
                    pipeline = pipeline.with_accelerator(Box::new(accelerate));
                }
                Err(e) => warn!(
                    account = target.username.as_str(),
                    "H.264 is composed on the CPU: no GPU compositor: {e}"
                ),
            }
        }
        connector =
            connector.with_static_channel(DrdynvcClient::new().with_dynamic_channel(pipeline));
    }
    let should_upgrade = ironrdp_blocking::connect_begin(&mut framed, &mut connector)
        .map_err(|e| format!("connection setup failed: {}", e.report()))?;
    let (tls, server_public_key) = tls_upgrade(framed.into_inner_no_leftover(), &target.host)?;
    let upgraded = ironrdp_blocking::mark_as_upgraded(should_upgrade, &mut connector);
    let mut framed = Framed::new(tls);
    let outcome = ironrdp_blocking::connect_finalize(
        upgraded,
        connector,
        &mut framed,
        &mut NoNetwork,
        ServerName::new(target.host.clone()),
        server_public_key,
        None,
    )
    .map_err(|e| format!("sign-in failed: {}", e.report()))?;
    let decoder = decoder_description(&target.graphics, h264_description.as_deref());
    match outcome {
        ConnectionOutcome::Connected(result) => Ok((result, framed, decoder, deferred, clipboard)),
        ConnectionOutcome::Redirected(_) => Err("the server redirected the connection".into()),
    }
}

/// Why `connect` failed when the link was stopped during it.
const STOPPED_DURING_SETUP: &str = "stopped while connecting";

/// Runs `handshake`, the blocking part of connecting; a stop during it shuts
/// `socket` (a copy of the handshake's), so it ends at once and not after a read times out.
fn watched<T>(socket: Option<TcpStream>, stop: &StopFlag, handshake: impl FnOnce() -> T) -> T {
    use std::sync::atomic::{AtomicBool, Ordering};
    // Without a copy of the socket there is nothing to shut: the read timeout
    // still ends the handshake.
    let Some(socket) = socket else {
        return handshake();
    };
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::Acquire) {
                if stop.wait_timeout(HANDSHAKE_STOP_POLL) {
                    if !done.load(Ordering::Acquire) {
                        crate::socket::abandon(&socket);
                    }
                    return;
                }
            }
        });
        let result = handshake();
        done.store(true, Ordering::Release);
        result
    })
}

/// How often the handshake's watcher looks for `done` between stop checks.
const HANDSHAKE_STOP_POLL: Duration = Duration::from_millis(100);

/// Connects with a small receive buffer, set before connecting so the window the
/// server sees never exceeds it.
fn open(address: std::net::SocketAddr) -> io::Result<TcpStream> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(
        Domain::for_address(address),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    socket.set_recv_buffer_size(RECEIVE_BUFFER)?;
    socket.connect_timeout(&address.into(), CONNECT_TIMEOUT)?;
    Ok(socket.into())
}

/// Logs what the graphics pipeline agreed on, and counts its codecs and frames for
/// the developer overlay; IronRDP does the rest.
struct Pipeline {
    meter: Option<Arc<LinkMeter>>,
}

impl GraphicsPipelineHandler for Pipeline {
    fn on_capabilities_confirmed(&mut self, caps: &ironrdp_egfx::pdu::CapabilitySet) {
        info!(?caps, "graphics pipeline ready");
        if let Some(meter) = &self.meter {
            meter.pipeline(format!("{caps:?}"));
        }
    }

    fn on_bitmap_updated(&mut self, update: &ironrdp_egfx::client::BitmapUpdate) {
        if let Some(meter) = &self.meter {
            meter.codec(match update.codec_id {
                Codec1Type::Uncompressed => Codec::Uncompressed,
                Codec1Type::RemoteFx => Codec::RemoteFx,
                Codec1Type::ClearCodec => Codec::ClearCodec,
                Codec1Type::Planar => Codec::Planar,
                Codec1Type::Avc420 => Codec::Avc420,
                Codec1Type::Alpha => Codec::Alpha,
                Codec1Type::Avc444 => Codec::Avc444,
                Codec1Type::Avc444v2 => Codec::Avc444v2,
            });
        }
    }

    fn on_frame_complete(&mut self, _frame_id: u32) {
        if let Some(meter) = &self.meter {
            meter.server_frame();
        }
    }
}

/// NIM's H.264 decoder, as IronRDP's graphics pipeline wants it: YUV planes,
/// which IronRDP converts to RGB itself, as MS-RDPEGFX specifies.
struct Avc {
    decoder: Box<dyn VideoDecoder>,
    /// Sees each access unit first, when recording.
    tap: Option<Arc<dyn StreamTap>>,
}

impl H264Decoder for Avc {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<ironrdp_egfx::decode::DecodedFrame> {
        Ok(self.decode_yuv420(data)?.to_rgba())
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let _span = tracing::trace_span!("h264", bytes = data.len()).entered();
        if let Some(tap) = &self.tap {
            tap.access_unit(data);
        }
        let planes = self.decoder.decode(data).map_err(DecoderError::msg)?;
        Yuv420Frame::new(
            planes.width,
            planes.height,
            planes.y,
            planes.luma_stride,
            planes.u,
            planes.v,
            planes.chroma_stride,
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }
}

/// H.264 updates in a row an [`Accelerate`] may fail before H.264 goes back to the
/// CPU decoder. A few fail while the decoder starts, before its first picture.
const GPU_FAILURES_AT_MOST: u32 = 30;

/// NIM's surface compositor (see [`SurfaceCompositor`]), as IronRDP's graphics
/// pipeline wants it. Hands back what H.264 changed at each frame's end, so the
/// pipeline's own surfaces, and the frame bus, stay current.
struct Accelerate {
    compositor: Box<dyn SurfaceCompositor>,
    /// Sees each access unit first, when recording.
    tap: Option<Arc<dyn StreamTap>>,
    meter: Option<Arc<LinkMeter>>,
    /// For the log.
    account: String,
    /// H.264 updates failed in a row.
    failures: u32,
    /// Set once it gave up: H.264 then goes to the CPU decoder.
    stopped: bool,
    /// The compositor's time since `times_since`, logged every `TIMES_EVERY`.
    times: CompositorTimes,
    times_since: Instant,
    /// Frame ends since `times_since`.
    frames: u64,
    /// What it holds back on the GPU, shared with the connection, which calls
    /// `flush_accelerator` when it wants the picture.
    pending: Arc<Held>,
}

/// Changes a GPU compositor holds back instead of reading them back at each frame's
/// end.
#[derive(Default)]
struct Held {
    /// Frames ended since the last read-back started.
    changed: AtomicBool,
    /// A read-back is under way on the GPU.
    reading: AtomicBool,
    /// The last flush presented a picture to the manager (a preview drawn from
    /// the GPU) instead of reading back: it counts as published.
    presented: AtomicBool,
    /// Woken as soon as a read-back is done; `None`: the connection sleeps
    /// `GPU_POLL` between checks.
    waiter: Option<Arc<dyn GpuWait>>,
}

impl Held {
    fn any(&self) -> bool {
        self.changed.load(Ordering::Relaxed) || self.reading.load(Ordering::Relaxed)
    }
}

/// How often the connection checks on a read-back the GPU is doing.
const GPU_POLL: Duration = Duration::from_micros(250);

/// How often each connection logs where its compositor's time went.
const TIMES_EVERY: Duration = Duration::from_secs(10);

impl Accelerate {
    fn new(
        compositor: Box<dyn SurfaceCompositor>,
        tap: Option<Arc<dyn StreamTap>>,
        meter: Option<Arc<LinkMeter>>,
        account: String,
    ) -> Self {
        info!(account, "H.264 composed on the GPU");
        Self {
            tap,
            meter,
            account,
            failures: 0,
            stopped: false,
            times: CompositorTimes::default(),
            times_since: Instant::now(),
            frames: 0,
            pending: Arc::new(Held {
                waiter: compositor.gpu_wait(),
                ..Held::default()
            }),
            compositor,
        }
    }

    /// What changed since the last read-back, from the GPU; with `wait` false,
    /// only once the GPU has done the read-back (until then nothing).
    fn read_back(&mut self, wait: bool) -> Vec<BitmapUpdate> {
        let _span = tracing::trace_span!("gpu_read_back").entered();
        let changes = if wait {
            self.pending.changed.store(false, Ordering::Relaxed);
            self.compositor.take_changes().map(Some)
        } else {
            if !self.pending.reading.load(Ordering::Relaxed) {
                self.pending.changed.store(false, Ordering::Relaxed);
                self.pending.reading.store(true, Ordering::Relaxed);
            }
            self.compositor.take_changes_nowait()
        };
        let changes = match changes {
            Ok(None) => return Vec::new(),
            Ok(Some(changes)) => Ok(changes),
            Err(e) => Err(e),
        };
        self.pending.reading.store(false, Ordering::Relaxed);
        if self.compositor.take_presented() {
            self.pending.presented.store(true, Ordering::Relaxed);
        }
        let updates = match changes {
            Ok(changes) => changes
                .into_iter()
                .map(|c| {
                    let rect = ExclusiveRectangle {
                        left: c.rect.left,
                        top: c.rect.top,
                        right: c.rect.right,
                        bottom: c.rect.bottom,
                    };
                    BitmapUpdate::new(c.surface, rect, Codec1Type::Avc420, c.rgba)
                })
                .collect(),
            Err(e) => {
                self.stop(&format!("cannot read the picture back: {e}"));
                Vec::new()
            }
        };
        self.note_times();
        updates
    }

    /// Adds the compositor's latest times; logs them when due.
    fn note_times(&mut self) {
        if let Some(t) = self.compositor.take_times() {
            self.times.add(&t);
        }
        let span = self.times_since.elapsed();
        if span < TIMES_EVERY {
            return;
        }
        let mut t = std::mem::take(&mut self.times);
        // Per server frame, read back or not.
        t.frames = std::mem::take(&mut self.frames);
        self.times_since = Instant::now();
        let frames = t.frames.max(1) as f64;
        let ms = |d: Duration| format!("{:.3}", d.as_secs_f64() * 1000.0 / frames);
        let core = |d: Duration| format!("{:.1}", d.as_secs_f64() / span.as_secs_f64() * 100.0);
        let cpu = t.decode.cpu + t.compose.cpu + t.wait.cpu + t.copy.cpu;
        let wall = t.decode.wall + t.compose.wall + t.wait.wall + t.copy.wall;
        info!(
            account = self.account,
            frames_per_s = format!("{:.1}", t.frames as f64 / span.as_secs_f64()),
            presented = t.presented,
            read_back = t.read_back,
            read_back_mib_per_s = format!(
                "{:.1}",
                t.read_back_bytes as f64 / 1048576.0 / span.as_secs_f64()
            ),
            // Of what presenting every picture whole would copy.
            present_copied_percent = format!(
                "{:.1}",
                t.present_pixels as f64 * 100.0 / t.present_full_pixels.max(1) as f64
            ),
            decode_ms = ms(t.decode.wall),
            decode_cpu_ms = ms(t.decode.cpu),
            decode_in_ms = ms(t.decode_input.wall),
            decode_out_ms = ms(t.decode_output.wall),
            compose_ms = ms(t.compose.wall),
            compose_cpu_ms = ms(t.compose.cpu),
            wait_ms = ms(t.wait.wall),
            wait_cpu_ms = ms(t.wait.cpu),
            copy_ms = ms(t.copy.wall),
            copy_cpu_ms = ms(t.copy.cpu),
            gpu_span_ms = format!(
                "{:.3}",
                t.gpu_span.as_secs_f64() * 1000.0 / t.gpu_frames.max(1) as f64
            ),
            thread_wall_percent = core(wall),
            thread_cpu_percent = core(cpu),
            "compositor times"
        );
    }

    fn counted(&mut self, codec: Codec, result: Result<(), String>) -> Result<(), String> {
        if let Some(meter) = &self.meter {
            meter.codec(codec);
        }
        match &result {
            Ok(()) => self.failures = 0,
            Err(e) => {
                self.failures += 1;
                if self.failures >= GPU_FAILURES_AT_MOST {
                    self.stop(e);
                }
            }
        }
        result
    }

    fn stop(&mut self, why: &str) {
        if !self.stopped {
            warn!(
                account = self.account,
                "the GPU compositor stopped, H.264 goes to the CPU decoder: {why}"
            );
            self.stopped = true;
        }
    }

    fn tap(&self, access_unit: &[u8]) {
        if let Some(tap) = &self.tap {
            tap.access_unit(access_unit);
        }
    }
}

fn gpu_rect(r: &ExclusiveRectangle) -> Rect {
    Rect {
        left: r.left,
        top: r.top,
        right: r.right,
        bottom: r.bottom,
    }
}

fn gpu_rects(rs: &[ExclusiveRectangle]) -> Vec<Rect> {
    rs.iter().map(gpu_rect).collect()
}

impl SurfaceAccelerator for Accelerate {
    fn active(&self) -> bool {
        !self.stopped
    }

    fn reset(&mut self) {
        self.compositor.reset();
    }

    fn output(&mut self, width: u16, height: u16) {
        self.compositor.output(width, height);
    }

    fn map_surface(&mut self, surface_id: u16, x: u32, y: u32) {
        self.compositor.map_surface(surface_id, x, y);
    }

    fn create_surface(&mut self, surface_id: u16, width: u16, height: u16) {
        if let Err(e) = self.compositor.create_surface(surface_id, width, height) {
            self.stop(&format!("cannot make a {width}x{height} surface: {e}"));
        }
    }

    fn delete_surface(&mut self, surface_id: u16) {
        self.compositor.delete_surface(surface_id);
    }

    fn avc420(
        &mut self,
        surface_id: u16,
        destination: &ExclusiveRectangle,
        regions: &[ExclusiveRectangle],
        access_unit: &[u8],
    ) -> Result<(), String> {
        let _span = tracing::trace_span!("h264", bytes = access_unit.len()).entered();
        self.tap(access_unit);
        let result = self.compositor.avc420(
            surface_id,
            gpu_rect(destination),
            &gpu_rects(regions),
            access_unit,
        );
        self.counted(Codec::Avc420Gpu, result)
    }

    fn avc444(
        &mut self,
        surface_id: u16,
        v2: bool,
        main: Option<(&[u8], &[ExclusiveRectangle])>,
        auxiliary: Option<(&[u8], &[ExclusiveRectangle])>,
    ) -> Result<(), String> {
        let bytes = main.map_or(0, |(u, _)| u.len()) + auxiliary.map_or(0, |(u, _)| u.len());
        let _span = tracing::trace_span!("h264", bytes).entered();
        for (unit, _) in main.iter().chain(auxiliary.iter()) {
            self.tap(unit);
        }
        let main_rects = main.map(|(_, r)| gpu_rects(r));
        let aux_rects = auxiliary.map(|(_, r)| gpu_rects(r));
        let layout = if v2 {
            Avc444Layout::V2
        } else {
            Avc444Layout::V1
        };
        let result = self.compositor.avc444(
            surface_id,
            layout,
            main.map(|(unit, _)| unit).zip(main_rects.as_deref()),
            auxiliary.map(|(unit, _)| unit).zip(aux_rects.as_deref()),
        );
        self.counted(
            if v2 {
                Codec::Avc444v2Gpu
            } else {
                Codec::Avc444Gpu
            },
            result,
        )
    }

    fn bitmap(&mut self, update: &BitmapUpdate) {
        let r = gpu_rect(&update.destination_rectangle);
        let r = Rect {
            right: r.left.saturating_add(update.width),
            bottom: r.top.saturating_add(update.height),
            ..r
        };
        self.compositor.bitmap(update.surface_id, r, &update.data);
    }

    fn solid_fill(&mut self, pdu: &SolidFillPdu) {
        let c = &pdu.fill_pixel;
        self.compositor
            .solid_fill(pdu.surface_id, [c.r, c.g, c.b], &gpu_rects(&pdu.rectangles));
    }

    fn surface_to_surface(&mut self, pdu: &SurfaceToSurfacePdu) {
        let points: Vec<_> = pdu.destination_points.iter().map(|p| (p.x, p.y)).collect();
        self.compositor.surface_to_surface(
            pdu.source_surface_id,
            pdu.destination_surface_id,
            gpu_rect(&pdu.source_rectangle),
            &points,
        );
    }

    fn surface_to_cache(&mut self, pdu: &SurfaceToCachePdu) {
        self.compositor.surface_to_cache(
            pdu.surface_id,
            pdu.cache_slot,
            gpu_rect(&pdu.source_rectangle),
        );
    }

    fn cache_to_surface(&mut self, pdu: &CacheToSurfacePdu) {
        let points: Vec<_> = pdu.destination_points.iter().map(|p| (p.x, p.y)).collect();
        self.compositor
            .cache_to_surface(pdu.cache_slot, pdu.surface_id, &points);
    }

    fn evict_cache_entry(&mut self, cache_slot: u16) {
        self.compositor.evict_cache_entry(cache_slot);
    }

    fn end_frame(&mut self, _frame_id: u32) -> Vec<BitmapUpdate> {
        // Stopped, its surfaces fall behind: the pipeline's own are current.
        if self.stopped {
            return Vec::new();
        }
        self.frames += 1;
        // Presenting to the manager happens at every frame's end. Otherwise the
        // changes stay on the GPU until the connection wants a picture
        // (`flush`): the server sends more frames than are published.
        if self.compositor.presenting() {
            return self.read_back(true);
        }
        self.pending.changed.store(true, Ordering::Relaxed);
        self.note_times();
        Vec::new()
    }

    fn flush(&mut self) -> Vec<BitmapUpdate> {
        // Also once stopped: what it composed before is current.
        if !self.pending.any() {
            return Vec::new();
        }
        self.read_back(false)
    }
}

/// Passes the graphics channel on to a [`StreamTap`], for recording.
struct GraphicsTapTo(Arc<dyn StreamTap>);

impl ironrdp_egfx::client::GraphicsTap for GraphicsTapTo {
    fn started(&mut self) {
        self.0.graphics_started();
    }

    fn messages(&mut self, decompressed: &[u8]) {
        self.0.graphics(decompressed);
    }
}

/// Where the screen goes and input comes from.
struct Sources<'a> {
    frames: Option<&'a dyn FrameSink>,
    input: Option<&'a dyn InputSource>,
    /// For the log.
    account: &'a str,
    graphics: &'static str,
    output: Option<&'a dyn crate::OutputSwitch>,
    meter: Option<&'a LinkMeter>,
    /// Whether 30 fps screens pace the graphics pipeline's frame acknowledgements.
    pace_acks: bool,
}

/// What one connection decoded, logged every minute so the cost of each instance,
/// and whether pacing works, can be read from the service log.
struct Stats {
    since: Instant,
    updates: u64,
    bytes: u64,
    decoding: Duration,
    published: u64,
    /// Published because the server did not pause within `HOLD_AT_MOST`: those
    /// pictures may show an update half drawn.
    forced: u64,
    /// Pixels the server's updates covered, counted per update: divided by the
    /// screen's size, how many whole screens' worth it sent.
    pixels: u64,
    /// Graphics pipeline frames acknowledged: about the frames the server sent.
    acks: u64,
    /// Acknowledgements sent early because too many were held.
    acks_early: u64,
    /// Messages from the server dropped because the client could not handle them.
    dropped: u64,
}

impl Stats {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            updates: 0,
            bytes: 0,
            decoding: Duration::ZERO,
            published: 0,
            forced: 0,
            pixels: 0,
            acks: 0,
            acks_early: 0,
            dropped: 0,
        }
    }

    fn log_if_due(
        &mut self,
        sources: &Sources<'_>,
        interval: Option<Duration>,
        screen: u64,
        acks_paced: bool,
    ) {
        let span = self.since.elapsed();
        if span < STATS_EVERY {
            return;
        }
        let seconds = span.as_secs_f64();
        info!(
            account = sources.account,
            graphics = sources.graphics,
            picture_every_ms = interval.map_or(0, |i| i.as_millis() as u64),
            paced = interval.is_some_and(|i| i >= PACE_FROM),
            updates_per_s = format!("{:.1}", self.updates as f64 / seconds),
            kib_per_s = format!("{:.0}", self.bytes as f64 / 1024.0 / seconds),
            // Time spent decoding over time passed: the share of one CPU core.
            decode_core_percent = format!("{:.1}", self.decoding.as_secs_f64() / seconds * 100.0),
            pictures_per_s = format!("{:.1}", self.published as f64 / seconds),
            forced_per_s = format!("{:.1}", self.forced as f64 / seconds),
            // Whole screens' worth of pixels sent per second: a full-screen video
            // at 30 fps needs 30; less means the server sends only part of each frame.
            screens_per_s = format!("{:.1}", self.pixels as f64 / screen.max(1) as f64 / seconds),
            // Graphics pipeline frames acknowledged a second, and whether they are
            // held to the picture interval; `acks_early_per_s` above 0 while paced
            // means the server does not wait for them.
            acks_paced,
            acks_per_s = format!("{:.1}", self.acks as f64 / seconds),
            acks_early_per_s = format!("{:.1}", self.acks_early as f64 / seconds),
            dropped = self.dropped,
            "screen stats"
        );
        *self = Self::new();
    }
}

fn operation(event: InputEvent) -> Option<Operation> {
    let button = |button| match button {
        MouseButton::Left => ironrdp_input::MouseButton::Left,
        MouseButton::Right => ironrdp_input::MouseButton::Right,
        MouseButton::Middle => ironrdp_input::MouseButton::Middle,
        MouseButton::X1 => ironrdp_input::MouseButton::X1,
        MouseButton::X2 => ironrdp_input::MouseButton::X2,
    };
    Some(match event {
        InputEvent::MouseMove { x, y } => Operation::MouseMove(MousePosition { x, y }),
        // `send_input` handles it.
        InputEvent::MouseDelta { .. } => return None,
        InputEvent::MouseButton {
            button: b,
            down: true,
        } => Operation::MouseButtonPressed(button(b)),
        InputEvent::MouseButton {
            button: b,
            down: false,
        } => Operation::MouseButtonReleased(button(b)),
        InputEvent::Wheel { vertical, units } => Operation::WheelRotations(WheelRotations {
            is_vertical: vertical,
            rotation_units: units,
        }),
        InputEvent::Key {
            scancode,
            down: true,
        } => Operation::KeyPressed(Scancode::from_u16(scancode)),
        InputEvent::Key {
            scancode,
            down: false,
        } => Operation::KeyReleased(Scancode::from_u16(scancode)),
        // `send_input` handles them.
        InputEvent::LockKeys(_) | InputEvent::ReleaseAll => return None,
    })
}

/// The session's pointer and how to move it.
struct Pointer {
    lock: PointerLock,
    /// Whether the server takes movement by an amount (`MouseDelta` as is).
    relative: bool,
}

/// Sets the session's lock keys to `locks`, unless `sent` says they are already.
/// The server lets go of every key when told, so those in `keys` go down again.
fn sync_locks(
    locks: LockKeys,
    sent: &mut Option<LockKeys>,
    keys: &Database,
) -> Vec<FastPathInputEvent> {
    if sent.replace(locks) == Some(locks) {
        return Vec::new();
    }
    let mut events = vec![ironrdp_input::synchronize_event(
        locks.scroll,
        locks.num,
        locks.caps,
        false,
    )];
    // Bits from 256 on are the extended keys.
    events.extend(keys.keyboard_state().iter_ones().map(|key| {
        let flags = if key >= 256 {
            KeyboardFlags::EXTENDED
        } else {
            KeyboardFlags::empty()
        };
        FastPathInputEvent::KeyboardEvent(flags, (key % 256) as u8)
    }));
    events
}

/// Sends queued keyboard and mouse input into the session, in order.
fn send_input(
    events: Vec<InputEvent>,
    keys: &mut Database,
    locks_sent: &mut Option<LockKeys>,
    pointer: &mut Pointer,
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
    framed: &mut Framed<TlsStream>,
) -> Result<(), LinkError> {
    let mut fastpath = Vec::new();
    let now = Instant::now();
    // As positions, each movement goes from where the session holds the pointer:
    // movements apart would land on nearly one spot and most of the motion would
    // be lost.
    let events = if pointer.relative {
        events
    } else {
        merge_movements(events)
    };
    for event in events {
        match event {
            InputEvent::MouseDelta { dx, dy } if pointer.relative => {
                fastpath.push(FastPathInputEvent::MouseEventRel(MouseRelPdu {
                    flags: PointerRelFlags::MOVE,
                    x_delta: dx,
                    y_delta: dy,
                }));
                pointer.lock.sent_movement(now);
            }
            // No movement by an amount: from where the session holds the pointer
            // (each move apart, as it puts the pointer back after each), else from
            // where it was sent last.
            InputEvent::MouseDelta { dx, dy } => {
                let from = pointer.lock.held_at().unwrap_or_else(|| {
                    let at = keys.mouse_position();
                    (at.x, at.y)
                });
                let step = |from: u16, by: i16, size: u16| {
                    (i32::from(from) + i32::from(by)).clamp(0, i32::from(size.max(1)) - 1) as u16
                };
                let to = (
                    step(from.0, dx, image.width()),
                    step(from.1, dy, image.height()),
                );
                fastpath
                    .extend(keys.apply([Operation::MouseMove(MousePosition { x: to.0, y: to.1 })]));
                pointer.lock.sent_position(to, now);
            }
            InputEvent::MouseMove { x, y } => {
                fastpath.extend(keys.apply([Operation::MouseMove(MousePosition { x, y })]));
                pointer.lock.sent_position((x, y), now);
            }
            InputEvent::LockKeys(locks) => fastpath.extend(sync_locks(locks, locks_sent, keys)),
            InputEvent::ReleaseAll => {
                fastpath.extend(keys.release_all());
                // A program there may change them before the keyboard comes back.
                *locks_sent = None;
            }
            event => fastpath.extend(keys.apply(operation(event))),
        }
    }
    if fastpath.is_empty() {
        return Ok(());
    }
    let outputs = stage
        .process_fastpath_input(image, &fastpath)
        .map_err(|e| LinkError::Protocol(format!("cannot send input: {}", e.report())))?;
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            write(framed, &frame)?;
        }
    }
    Ok(())
}

/// Joins movements by an amount that follow each other into one.
fn merge_movements(events: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut merged: Vec<InputEvent> = Vec::with_capacity(events.len());
    for event in events {
        if let InputEvent::MouseDelta { dx, dy } = event
            && let Some(InputEvent::MouseDelta { dx: x, dy: y }) = merged.last_mut()
        {
            *x = x.saturating_add(dx);
            *y = y.saturating_add(dy);
            continue;
        }
        merged.push(event);
    }
    merged
}

/// Keeps the session active: decodes updates and answers the server until stopped.
fn hold(
    result: ConnectionResult,
    mut framed: Framed<TlsStream>,
    stop: &StopFlag,
    sources: &Sources<'_>,
    deferred: Option<Arc<Held>>,
    mut clipboard: Option<Clipboard>,
    connected: &mut dyn FnMut(),
) -> Result<(), LinkError> {
    let frames = sources.frames;
    let input_flags = result.input_flags;
    let activation = result.activation_factory.clone();
    let mut image = DecodedImage::new(
        PixelFormat::RgbA32,
        result.desktop_size.width,
        result.desktop_size.height,
    );
    let mut stage = ActiveStageBuilder {
        static_channels: result.static_channels,
        user_channel_id: result.user_channel_id,
        io_channel_id: result.io_channel_id,
        message_channel_id: result.message_channel_id,
        share_id: result.share_id,
        compression_type: result.compression_type,
        enable_server_pointer: result.enable_server_pointer,
        pointer_software_rendering: result.pointer_software_rendering,
    }
    .build();
    // Non-blocking from here on, waited on with WSAPoll: no receive timeouts,
    // after which Windows leaves a socket in an undefined state (see `socket`).
    let sock = &framed.get_inner().0.sock;
    sock.set_read_timeout(None)
        .map_err(|e| LinkError::Transport(e.to_string()))?;
    sock.set_nonblocking(true)
        .map_err(|e| LinkError::Transport(e.to_string()))?;
    socket::reset(sources.account);
    connected();

    let mut dirty: Option<Dirty> = None;
    // When the oldest change not yet published arrived.
    let mut changed_at: Option<Instant> = None;
    // Everything the server sent so far is decoded: the update in flight is complete.
    let mut drained = false;
    // The graphics pipeline only hands over whole frames (it composites at each
    // EndFrame), so any change is ready to publish; bitmap updates carry no frame
    // boundaries, so there a change waits for the server to pause.
    let whole_frames = !matches!(sources.graphics, "bitmaps");
    let mut published = Instant::now();
    let mut stats = Stats::new();
    // The server sends the screen until told otherwise.
    let mut suppressed = false;
    // Keys and buttons this connection has sent down. Input queued while it was
    // not connected is stale.
    let mut keys = Database::new();
    // The lock keys as this connection last set them.
    let mut locks_sent = None;
    if let Some(input) = sources.input {
        input.take();
        input.set_pointer_held(false);
    }
    let mut pointer = Pointer {
        lock: PointerLock::default(),
        relative: input_flags.contains(InputFlags::MOUSE_RELATIVE),
    };
    info!(
        relative = pointer.relative,
        "pointer movement goes in {}",
        if pointer.relative {
            "by amounts"
        } else {
            "as positions"
        }
    );
    let mut acks = AckPacer::new();
    let mut bad = BadMessages::default();
    let mut pending_message = None;
    loop {
        if stop.is_set() {
            return shut_down(&mut stage, &mut framed, &mut image);
        }
        // Before the input: a paste's keys come after the text it pastes.
        if let Some(shared) = &mut clipboard {
            match shared.run(&mut stage) {
                Ok(frames) => {
                    for frame in frames {
                        write(&mut framed, &frame)?;
                    }
                }
                // The clipboard is not worth the connection: it goes, the picture stays.
                Err(e) => {
                    warn!(
                        account = sources.account,
                        "clipboard sharing stopped for this connection: {e}"
                    );
                    clipboard = None;
                }
            }
        }
        if let Some(input) = sources.input {
            let events = input.take();
            if !events.is_empty() {
                let _span = tracing::trace_span!("input", events = events.len()).entered();
                send_input(
                    events,
                    &mut keys,
                    &mut locks_sent,
                    &mut pointer,
                    &mut stage,
                    &mut image,
                    &mut framed,
                )?;
            }
            if pointer.lock.check(Instant::now()) {
                info!("the session let go of the pointer");
                input.set_pointer_held(false);
            }
        }
        let interval = frames.map(FrameSink::interval);
        if let Some(meter) = sources.meter {
            meter.pacing(interval, interval.is_some_and(|i| i >= PACE_FROM));
        }
        stats.log_if_due(
            sources,
            interval,
            u64::from(image.width()) * u64::from(image.height()),
            acks.holding,
        );
        // The freeze watch heard nothing for a while: release what is held and ask
        // for the whole screen, which a live server sends even if nothing changed.
        let refresh = sources.meter.is_some_and(|m| m.take_refresh());
        // While the clipboard is in use, nothing waits: the server's next message
        // may be a paste the session is blocked on.
        let clipboard_busy = clipboard.as_ref().is_some_and(Clipboard::busy);
        if whole_frames {
            let pace = sources.pace_acks
                && !clipboard_busy
                && interval.is_some_and(|i| i >= ACK_PACE_FROM);
            let before = stats.acks;
            let held_before = acks.held;
            acks.run(
                &mut stage,
                &mut framed,
                if refresh {
                    None
                } else {
                    pace.then_some(interval).flatten()
                },
                &mut stats,
                sources.account,
            )?;
            if let Some(meter) = sources.meter {
                meter.acks(acks.held, stats.acks - before);
            }
            if refresh && held_before > 0 {
                info!(
                    account = sources.account,
                    released = held_before,
                    "refresh: frame acknowledgements that were held went at once"
                );
            }
        }
        if refresh {
            refresh_screen(&stage, &mut framed, image.width(), image.height())?;
            info!(
                account = sources.account,
                suppressed, "refresh: the whole screen asked for again (Refresh Rect)"
            );
        }
        let want = sources.output.is_some_and(|o| o.suppressed());
        if want != suppressed {
            suppress_output(&stage, &mut framed, want, image.width(), image.height())?;
            info!(
                account = sources.account,
                suppressed = want,
                "Suppress Output sent"
            );
            suppressed = want;
        }
        let paced = interval.is_some_and(|i| i >= PACE_FROM);
        let held_too_long = changed_at.is_some_and(|at| at.elapsed() >= HOLD_AT_MOST);
        // The GPU compositor holds frames back until a picture is due: read back
        // once, now, what all of them changed.
        if let Some(interval) = interval
            && frames.is_some()
            && published.elapsed() >= interval
            && deferred.as_ref().is_some_and(|d| d.any())
        {
            let started = Instant::now();
            if let Some(area) = flush_gpu(&mut stage, &mut image)? {
                // What the held-back frames changed together, counted once.
                let pixels = u64::from(area.right.saturating_sub(area.left))
                    * u64::from(area.bottom.saturating_sub(area.top));
                stats.pixels += pixels;
                if let Some(meter) = sources.meter {
                    meter.changed(pixels);
                }
                dirty = Some(dirty.map_or(area, |d| d.union(area)));
                changed_at.get_or_insert_with(Instant::now);
            }
            stats.decoding += started.elapsed();
            // Presented straight to the manager: the next is due an interval on.
            if deferred
                .as_ref()
                .is_some_and(|d| d.presented.swap(false, Ordering::Relaxed))
            {
                stats.published += 1;
                if let Some(meter) = sources.meter {
                    meter.published(false);
                }
                published = Instant::now();
            }
        }
        if let (Some(interval), Some(area)) = (interval, dirty)
            && published.elapsed() >= interval
            && (paced || drained || whole_frames || held_too_long)
            && let Some(sink) = frames
        {
            let _span = tracing::trace_span!(
                "publish",
                width = area.right - area.left,
                height = area.bottom - area.top
            )
            .entered();
            sink.frame(
                image.data(),
                image.stride(),
                image.width(),
                image.height(),
                area,
            );
            stats.published += 1;
            let forced = !paced && !drained && !whole_frames && held_too_long;
            if forced {
                stats.forced += 1;
            }
            if let Some(meter) = sources.meter {
                meter.published(forced);
            }
            dirty = None;
            changed_at = None;
            drained = false;
            published = Instant::now();
        }
        // A paced screen is left unread until shortly before its next picture is
        // due. One whose screen stopped changing is read throughout: nothing arrives
        // to decode, and its next change is published as soon as it does.
        if let Some(interval) = interval.filter(|i| *i >= PACE_FROM && !clipboard_busy) {
            let resume = published + (interval - DRAIN);
            let now = Instant::now();
            if now < resume {
                std::thread::sleep((resume - now).min(POLL));
                continue;
            }
        }
        // With a change waiting, take only what has already arrived, to learn when
        // the server pauses.
        let waiting = dirty.is_some() && !paced && interval.is_some();
        // While the GPU reads back a picture, check on it often rather than wait
        // for the server.
        let gpu_reading = deferred
            .as_ref()
            .is_some_and(|d| d.reading.load(Ordering::Relaxed));
        if gpu_reading {
            match read_now(&mut framed)? {
                Some(next) => {
                    // Handled below, as any message.
                    pending_message = Some(next);
                }
                None => {
                    // Back as soon as the GPU is done, or to read the socket.
                    match deferred.as_ref().and_then(|d| d.waiter.as_ref()) {
                        Some(waiter) => waiter.wait(GPU_POLL),
                        None => std::thread::sleep(GPU_POLL),
                    }
                    continue;
                }
            }
        }
        let next = if let Some(next) = pending_message.take() {
            Some(next)
        } else if waiting && !drained {
            read_now(&mut framed)?
        } else {
            read(&mut framed)?
        };
        let Some((action, payload)) = next else {
            if waiting && let Some(interval) = interval {
                drained = true;
                // Complete but not yet due: wait for it to be, without reading on.
                let mut due = published + interval;
                // Not past the next acknowledgement either.
                if let Some(next) = acks.due() {
                    due = due.min(next);
                }
                let now = Instant::now();
                if now < due {
                    // No longer than `POLL`, so queued input waits no longer.
                    std::thread::sleep((due - now).min(POLL));
                }
            }
            continue;
        };
        drained = false;
        let _span = tracing::trace_span!("decode", bytes = payload.len()).entered();
        let started = Instant::now();
        let outputs = match stage.process(&mut image, action, &payload, framed.last_read_at()) {
            Ok(outputs) => {
                bad.ok();
                outputs
            }
            // One message this client cannot handle (a channel's, an update's)
            // is dropped; only a run of them ends the connection.
            Err(e) => {
                bad.failed(&format!("{}", e.report()), sources.account)?;
                stats.dropped += 1;
                continue;
            }
        };
        let decoding = started.elapsed();
        stats.updates += 1;
        stats.bytes += payload.len() as u64;
        stats.decoding += decoding;
        if let Some(meter) = sources.meter {
            meter.update(payload.len(), decoding);
        }
        for output in outputs {
            match output {
                ActiveStageOutput::ResponseFrame(frame) => write(&mut framed, &frame)?,
                ActiveStageOutput::GraphicsUpdate(rect) => {
                    let area = Dirty {
                        left: rect.left,
                        top: rect.top,
                        right: rect.right.saturating_add(1),
                        bottom: rect.bottom.saturating_add(1),
                    };
                    let pixels = u64::from(area.right.saturating_sub(area.left))
                        * u64::from(area.bottom.saturating_sub(area.top));
                    stats.pixels += pixels;
                    if let Some(meter) = sources.meter {
                        meter.changed(pixels);
                    }
                    dirty = Some(dirty.map_or(area, |d| d.union(area)));
                    changed_at.get_or_insert_with(Instant::now);
                }
                ActiveStageOutput::Terminate(reason) => {
                    return Err(LinkError::Ended {
                        why: ended(&reason),
                        detail: reason.to_string(),
                    });
                }
                // The server runs the connection's last steps again (a resolution
                // change, a session moved between consoles): answered in place, so
                // the session stays connected.
                ActiveStageOutput::DeactivateAll => {
                    info!(
                        account = sources.account,
                        "the server reactivates the connection"
                    );
                    reactivate(&mut stage, &mut framed, &activation, &mut image, stop)?;
                    dirty = Some(Dirty {
                        left: 0,
                        top: 0,
                        right: image.width(),
                        bottom: image.height(),
                    });
                    changed_at.get_or_insert_with(Instant::now);
                    info!(
                        account = sources.account,
                        width = image.width(),
                        height = image.height(),
                        "connection reactivated"
                    );
                }
                ActiveStageOutput::ServerRedirection(_) => {
                    return Err(LinkError::Protocol(
                        "the server redirected the connection".into(),
                    ));
                }
                // The session's program put its pointer here (or it is where it
                // was sent: `PointerLock` tells).
                ActiveStageOutput::PointerPosition { x, y } => {
                    // Buttons and positions go from here on.
                    let _ = keys.apply([Operation::MouseMove(MousePosition { x, y })]);
                    if pointer.lock.server_moved((x, y), Instant::now()) {
                        info!(x, y, "the session holds the pointer");
                        if let Some(input) = sources.input {
                            input.set_pointer_held(true);
                        }
                    }
                }
                // Its shape: the PC's own cursor shows instead.
                ActiveStageOutput::PointerDefault
                | ActiveStageOutput::PointerHidden
                | ActiveStageOutput::PointerBitmap(_) => {}
                other => debug!(?other, "ignored session output"),
            }
        }
    }
}

/// Messages in a row this client could not handle before the connection counts
/// as broken. One alone is dropped: a channel's message the client cannot read
/// is no reason to reconnect, which closes Roblox in every session.
const BAD_MESSAGES_IN_A_ROW: u32 = 20;
/// How often a dropped message is logged as a warning.
const BAD_MESSAGE_WARN_EVERY: Duration = Duration::from_secs(10);

/// Counts messages the session could not process.
#[derive(Debug, Default)]
struct BadMessages {
    in_a_row: u32,
    warned: Option<Instant>,
    since_warned: u64,
}

impl BadMessages {
    fn ok(&mut self) {
        self.in_a_row = 0;
    }

    /// One more message failed with `error`: dropped, unless too many in a row
    /// failed.
    fn failed(&mut self, error: &str, account: &str) -> Result<(), LinkError> {
        self.in_a_row += 1;
        self.since_warned += 1;
        if self.in_a_row >= BAD_MESSAGES_IN_A_ROW {
            return Err(LinkError::Protocol(format!(
                "{} messages in a row the client cannot handle, the last: {error}",
                self.in_a_row
            )));
        }
        let now = Instant::now();
        if self
            .warned
            .is_none_or(|at| now.saturating_duration_since(at) >= BAD_MESSAGE_WARN_EVERY)
        {
            warn!(
                account,
                dropped = self.since_warned,
                "a message from the server was dropped: {error}"
            );
            self.warned = Some(now);
            self.since_warned = 0;
        } else {
            debug!(account, "a message from the server was dropped: {error}");
        }
        Ok(())
    }
}

/// What a server's reason for ending the connection means for reconnecting.
fn ended(reason: &ironrdp_session::GracefulDisconnectReason) -> Ended {
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode as Code};
    use ironrdp_session::GracefulDisconnectReason;

    let GracefulDisconnectReason::Other(text) = reason else {
        return Ended::Other;
    };
    // The session crate passes the server's error info on as its description
    // only; the descriptions come from the same crate, so they match exactly.
    let is = |code| *text == ErrorInfo::ProtocolIndependentCode(code).description();
    if is(Code::ServerDwmCrash) {
        Ended::DwmCrash
    } else if is(Code::DisconnectedByOtherconnection) {
        Ended::OtherConnection
    } else if is(Code::LogoffByUser) || is(Code::RpcInitiatedLogoff) {
        Ended::LoggedOff
    } else {
        Ended::Other
    }
}

/// How long the server may take over a Deactivation-Reactivation Sequence.
const REACTIVATION_TIMEOUT: Duration = Duration::from_secs(30);

/// Runs the Deactivation-Reactivation Sequence ([MS-RDPBCGR] 1.3.1.3) after a
/// Deactivate All, and sets `stage` and `image` up for what the server chose.
fn reactivate(
    stage: &mut ActiveStage,
    framed: &mut Framed<TlsStream>,
    activation: &ConnectionActivationFactory,
    image: &mut DecodedImage,
    stop: &StopFlag,
) -> Result<(), LinkError> {
    use ironrdp_connector::Sequence as _;
    use ironrdp_connector::connection_activation::ConnectionActivationState;
    use ironrdp_pdu::ironrdp_core::WriteBuf;

    let failed = |e: ironrdp_connector::ConnectorError| {
        LinkError::Protocol(format!("reactivation failed: {}", e.report()))
    };
    let mut sequence = activation.create();
    let mut buffer = WriteBuf::new();
    let deadline = Instant::now() + REACTIVATION_TIMEOUT;
    loop {
        match sequence.connection_activation_state() {
            ConnectionActivationState::Finalized {
                desktop_size,
                share_id,
                static_channel_chunk_size,
                enable_server_pointer,
                pointer_software_rendering,
                window_support_level,
                ..
            } => {
                if !stage.reactivate(
                    activation.io_channel_id(),
                    activation.user_channel_id(),
                    share_id,
                    enable_server_pointer,
                    pointer_software_rendering,
                    static_channel_chunk_size,
                ) {
                    return Err(LinkError::Protocol(format!(
                        "reactivation failed: the server's channel chunk size {static_channel_chunk_size} is invalid"
                    )));
                }
                stage.set_window_support_level(window_support_level);
                if (desktop_size.width, desktop_size.height) != (image.width(), image.height()) {
                    *image = DecodedImage::new(
                        PixelFormat::RgbA32,
                        desktop_size.width,
                        desktop_size.height,
                    );
                }
                return Ok(());
            }
            ConnectionActivationState::Redirected { .. } => {
                return Err(LinkError::Protocol(
                    "the server redirected the connection".into(),
                ));
            }
            _ => {}
        }
        if stop.is_set() {
            return Err(LinkError::Transport("stopped during a reactivation".into()));
        }
        buffer.clear();
        let written = if sequence.next_pdu_hint().is_some() {
            if Instant::now() >= deadline {
                return Err(LinkError::Protocol(format!(
                    "reactivation failed: the server took more than {} s",
                    REACTIVATION_TIMEOUT.as_secs()
                )));
            }
            let Some((action, pdu)) = read(framed)? else {
                continue;
            };
            // The sequence reads slow-path PDUs only; a screen update sent
            // meanwhile is for the old activation.
            if action != ironrdp_pdu::Action::X224 {
                debug!("screen update dropped during a reactivation");
                continue;
            }
            sequence
                .step(&pdu, framed.last_read_at(), &mut buffer)
                .map_err(failed)?
        } else {
            sequence.step_no_input(&mut buffer).map_err(failed)?
        };
        if let Some(length) = written.size() {
            write(framed, &buffer[..length])?;
        }
    }
}

/// Reads back what the GPU compositor held back and paints it into `image`: the
/// area changed, if any.
fn flush_gpu(
    stage: &mut ActiveStage,
    image: &mut DecodedImage,
) -> Result<Option<Dirty>, LinkError> {
    let Some(mut gfx) = stage.get_dvc_mut::<GraphicsPipelineClient>() else {
        return Ok(None);
    };
    let pipeline = gfx.processor_mut();
    if !pipeline.flush_accelerator() {
        return Ok(None);
    }
    let composited = ironrdp_session::composite_graphics_pipeline(pipeline, image)
        .map_err(|e| LinkError::Protocol(format!("cannot paint the picture: {}", e.report())))?;
    if composited.reset {
        return Ok(Some(Dirty {
            left: 0,
            top: 0,
            right: image.width(),
            bottom: image.height(),
        }));
    }
    Ok(composited.region.map(|r| Dirty {
        left: r.left,
        top: r.top,
        right: r.right.saturating_add(1),
        bottom: r.bottom.saturating_add(1),
    }))
}

/// Holds the graphics pipeline's frame acknowledgements back and releases them one
/// per picture interval, so the server sends frames no faster than they are shown.
struct AckPacer {
    /// Whether acknowledgements are held.
    holding: bool,
    /// When the next held acknowledgement may go.
    next: Instant,
    /// Acknowledgements held, as of the last check.
    held: usize,
}

impl AckPacer {
    fn new() -> Self {
        Self {
            holding: false,
            next: Instant::now(),
            held: 0,
        }
    }

    /// When an acknowledgement is next due, if one is held.
    fn due(&self) -> Option<Instant> {
        (self.holding && self.held > 0).then_some(self.next)
    }

    /// Holds acknowledgements while `interval` is set and releases what is due;
    /// with `None`, releases all and stops holding.
    fn run(
        &mut self,
        stage: &mut ActiveStage,
        framed: &mut Framed<TlsStream>,
        interval: Option<Duration>,
        stats: &mut Stats,
        account: &str,
    ) -> Result<(), LinkError> {
        // Not before the server opens the graphics pipeline.
        let Some(mut gfx) = stage.get_dvc_mut::<GraphicsPipelineClient>() else {
            return Ok(());
        };
        let channel_id = gfx.channel_id();
        let pipeline = gfx.processor_mut();
        let hold = interval.is_some();
        if hold != self.holding {
            pipeline.set_hold_acks(hold);
            self.holding = hold;
            self.next = Instant::now();
            info!(account, held = hold, "frame acknowledgements paced");
        }
        let held = pipeline.held_acks();
        let now = Instant::now();
        let (count, early) = match interval {
            None => (held, 0),
            Some(interval) => {
                let early = held.saturating_sub(ACKS_HELD_AT_MOST);
                if held > early && now >= self.next {
                    // Not in a burst after a pause: at most one per interval from now.
                    self.next = (self.next + interval).max(now);
                    (early + 1, early)
                } else {
                    (early, early)
                }
            }
        };
        self.held = held - count;
        if count == 0 {
            return Ok(());
        }
        let messages = pipeline.release_acks(count);
        stats.acks += count as u64;
        stats.acks_early += early as u64;
        let messages = ironrdp_dvc::encode_dvc_messages(
            channel_id,
            messages,
            ironrdp_svc::ChannelFlags::empty(),
        )
        .map_err(|e| LinkError::Protocol(format!("cannot encode frame acknowledgements: {e}")))?;
        let frame = stage
            .process_svc_processor_messages(
                ironrdp_svc::SvcProcessorMessages::<DrdynvcClient>::new(messages),
            )
            .map_err(|e| {
                LinkError::Protocol(format!(
                    "cannot send frame acknowledgements: {}",
                    e.report()
                ))
            })?;
        write(framed, &frame)
    }
}

/// Asks the server to stop sending the screen (`suppress`), or to send it again
/// (it then sends the whole screen once).
fn suppress_output(
    stage: &ActiveStage,
    framed: &mut Framed<TlsStream>,
    suppress: bool,
    width: u16,
    height: u16,
) -> Result<(), LinkError> {
    use ironrdp_pdu::geometry::InclusiveRectangle;
    use ironrdp_pdu::ironrdp_core::WriteBuf;
    use ironrdp_pdu::rdp::headers::ShareDataPdu;
    use ironrdp_pdu::rdp::suppress_output::SuppressOutputPdu;

    let desktop_rect = (!suppress).then(|| InclusiveRectangle {
        left: 0,
        top: 0,
        right: width.saturating_sub(1),
        bottom: height.saturating_sub(1),
    });
    let mut frame = WriteBuf::new();
    stage
        .encode_static(
            &mut frame,
            ShareDataPdu::SuppressOutput(SuppressOutputPdu { desktop_rect }),
        )
        .map_err(|e| {
            LinkError::Protocol(format!("cannot encode Suppress Output: {}", e.report()))
        })?;
    write(framed, &frame.into_inner())
}

/// Asks the server to send the whole screen again (MS-RDPBCGR 2.2.11.2.1, Refresh
/// Rect). A session that is alive answers even when nothing on it changed.
fn refresh_screen(
    stage: &ActiveStage,
    framed: &mut Framed<TlsStream>,
    width: u16,
    height: u16,
) -> Result<(), LinkError> {
    use ironrdp_pdu::geometry::InclusiveRectangle;
    use ironrdp_pdu::ironrdp_core::WriteBuf;
    use ironrdp_pdu::rdp::headers::ShareDataPdu;
    use ironrdp_pdu::rdp::refresh_rectangle::RefreshRectanglePdu;

    let mut frame = WriteBuf::new();
    stage
        .encode_static(
            &mut frame,
            ShareDataPdu::RefreshRectangle(RefreshRectanglePdu {
                areas_to_refresh: vec![InclusiveRectangle {
                    left: 0,
                    top: 0,
                    right: width.saturating_sub(1),
                    bottom: height.saturating_sub(1),
                }],
            }),
        )
        .map_err(|e| LinkError::Protocol(format!("cannot encode Refresh Rect: {}", e.report())))?;
    write(framed, &frame.into_inner())
}

type Pdu = (ironrdp_pdu::Action, bytes::BytesMut);

/// Reads one PDU, or `None` if nothing arrived within the poll interval.
fn read(framed: &mut Framed<TlsStream>) -> Result<Option<Pdu>, LinkError> {
    if let Some(pdu) = read_now(framed)? {
        return Ok(Some(pdu));
    }
    let ready = socket::wait(&framed.get_inner().0.sock, Ready::Read, POLL)
        .map_err(|e| LinkError::Transport(socket::lost("waiting to read", &e)))?;
    if !ready {
        return Ok(None);
    }
    read_now(framed)
}

/// Reads one PDU if it has already arrived, without waiting for the network.
/// A PDU cut short stays in the buffers and is finished by a later read.
fn read_now(framed: &mut Framed<TlsStream>) -> Result<Option<Pdu>, LinkError> {
    match framed.read_pdu() {
        Ok(pdu) => {
            socket::went_through();
            Ok(Some(pdu))
        }
        Err(e) => socket::check(&e, "reading")
            .map(|()| None)
            .map_err(LinkError::Transport),
    }
}

/// The longest a write waits for the server to take data before the connection
/// counts as gone.
const WRITE_STALL: Duration = Duration::from_secs(20);

fn write(framed: &mut Framed<TlsStream>, frame: &[u8]) -> Result<(), LinkError> {
    let tls = framed.get_inner_mut().0;
    let mut rest = frame;
    while !rest.is_empty() {
        // Encrypts into rustls's buffer; no I/O.
        let taken = tls
            .conn
            .writer()
            .write(rest)
            .map_err(|e| LinkError::Transport(socket::lost("writing", &e)))?;
        if taken == 0 && !tls.conn.wants_write() {
            return Err(LinkError::Transport(
                "connection lost while writing: TLS takes no more data".into(),
            ));
        }
        rest = &rest[taken..];
        if taken == 0 {
            send_pending(tls)?;
        }
    }
    send_pending(tls)
}

/// Hands all encrypted data waiting to the socket, waiting while its send
/// buffer is full.
fn send_pending(tls: &mut TlsStream) -> Result<(), LinkError> {
    let deadline = Instant::now() + WRITE_STALL;
    while tls.conn.wants_write() {
        match tls.conn.write_tls(&mut tls.sock) {
            Ok(0) => {
                return Err(LinkError::Transport(
                    "connection lost while writing: the socket took nothing".into(),
                ));
            }
            Ok(_) => socket::went_through(),
            Err(e) => {
                socket::check(&e, "writing").map_err(LinkError::Transport)?;
                if Instant::now() >= deadline {
                    return Err(LinkError::Transport(format!(
                        "connection lost while writing: the server took nothing for {} s",
                        WRITE_STALL.as_secs()
                    )));
                }
                socket::wait(&tls.sock, Ready::Write, POLL)
                    .map_err(|e| LinkError::Transport(socket::lost("waiting to write", &e)))?;
            }
        }
    }
    Ok(())
}

/// Sends the shutdown request, then waits briefly for the server to close.
fn shut_down(
    stage: &mut ActiveStage,
    framed: &mut Framed<TlsStream>,
    image: &mut DecodedImage,
) -> Result<(), LinkError> {
    let outputs = stage
        .graceful_shutdown()
        .map_err(|e| LinkError::Protocol(format!("shutdown error: {}", e.report())))?;
    for output in outputs {
        if let ActiveStageOutput::ResponseFrame(frame) = output {
            write(framed, &frame)?;
        }
    }
    let deadline = Instant::now() + SHUTDOWN_GRACE;
    while Instant::now() < deadline {
        let Ok(Some((action, payload))) = read(framed) else {
            break;
        };
        let Ok(outputs) = stage.process(image, action, &payload, framed.last_read_at()) else {
            break;
        };
        if outputs
            .iter()
            .any(|o| matches!(o, ActiveStageOutput::Terminate(_)))
        {
            break;
        }
    }
    Ok(())
}

/// The session runs on this PC, so the server certificate is the local Remote
/// Desktop certificate and is not checked against a CA. CredSSP binds the
/// credentials to this certificate's public key.
fn tls_upgrade(tcp: TcpStream, host: &str) -> Result<(TlsStream, Vec<u8>), String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(LocalServer(provider)))
        .with_no_client_auth();
    config.resumption = rustls::client::Resumption::disabled();
    let name = TlsServerName::try_from(host.to_owned()).map_err(|e| e.to_string())?;
    let client =
        rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    let mut stream = rustls::StreamOwned::new(client, tcp);
    stream
        .flush()
        .map_err(|e| format!("TLS handshake failed: {e}"))?;
    let certificate = stream
        .conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .ok_or("the server sent no TLS certificate")?;
    let key = server_public_key(certificate)?;
    Ok((stream, key))
}

fn server_public_key(certificate: &[u8]) -> Result<Vec<u8>, String> {
    use x509_cert::der::Decode as _;
    let certificate = x509_cert::Certificate::from_der(certificate)
        .map_err(|e| format!("bad certificate: {e}"))?;
    certificate
        .tbs_certificate()
        .subject_public_key_info()
        .subject_public_key
        .as_bytes()
        .map(|bytes| bytes.to_vec())
        .ok_or_else(|| "bad certificate public key".into())
}

/// Accepts the local server's certificate but still verifies handshake signatures.
#[derive(Debug)]
struct LocalServer(Arc<rustls::crypto::CryptoProvider>);

impl rustls::client::danger::ServerCertVerifier for LocalServer {
    fn verify_server_cert(
        &self,
        _: &rustls::pki_types::CertificateDer<'_>,
        _: &[rustls::pki_types::CertificateDer<'_>],
        _: &TlsServerName<'_>,
        _: &[u8],
        _: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Local accounts authenticate with NTLM, which never contacts a KDC.
struct NoNetwork;

impl NetworkClient for NoNetwork {
    fn send(&self, request: &NetworkRequest) -> ironrdp_connector::sspi::Result<Vec<u8>> {
        Err(ironrdp_connector::sspi::Error::new(
            ironrdp_connector::sspi::ErrorKind::NoAuthenticatingAuthority,
            format!("no network client for {}", request.url),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A self-signed P-256 certificate made with openssl for this test; CredSSP
    /// needs the public key's bytes as they are in the certificate.
    #[test]
    fn reads_the_servers_public_key() {
        let certificate = include_bytes!("testdata/self-signed-p256.der");
        let key = server_public_key(certificate).unwrap();
        assert_eq!(key.len(), 65);
        assert_eq!(key[0], 0x04, "uncompressed point");
        assert_eq!(&key[1..5], &[0xe0, 0x0b, 0x25, 0xe0]);
        assert_eq!(&key[61..], &[0x7d, 0xbf, 0xdd, 0xbd]);
        assert!(server_public_key(&certificate[..100]).is_err());
    }

    #[test]
    fn a_stop_ends_a_handshake_waiting_on_a_silent_server() {
        use std::io::Read as _;
        use std::time::Instant;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        // Accepted and never answered.
        let _server = listener.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let stop = Arc::new(StopFlag::default());
        let signal = stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            signal.signal();
        });
        let started = Instant::now();
        let watch = tcp.try_clone().ok();
        let read = watched(watch, &stop, || tcp.read(&mut [0u8; 16]));
        assert!(!matches!(read, Ok(n) if n > 0), "{read:?}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_finished_handshake_leaves_the_socket_open() {
        use std::io::{Read as _, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut tcp = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let stop = StopFlag::default();
        let watch = tcp.try_clone().ok();
        watched(watch, &stop, || ());
        // A stop after it touches nothing.
        stop.signal();
        server.write_all(b"ok").unwrap();
        let mut reply = [0u8; 2];
        tcp.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"ok");
    }
    use ironrdp_pdu::rdp::server_error_info::{ErrorInfo, ProtocolIndependentCode as Code};
    use ironrdp_session::GracefulDisconnectReason;

    #[test]
    fn lock_keys_are_set_once_and_keep_held_keys_down() {
        use ironrdp_pdu::input::fast_path::SynchronizeFlags;
        let mut keys = Database::new();
        for scancode in [0x11, 0xE048] {
            let _ = keys.apply([Operation::KeyPressed(Scancode::from_u16(scancode))]);
        }
        let caps = LockKeys {
            caps: true,
            ..LockKeys::default()
        };
        let mut sent = None;
        assert_eq!(
            sync_locks(caps, &mut sent, &keys),
            [
                FastPathInputEvent::SyncEvent(SynchronizeFlags::CAPS_LOCK),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::empty(), 0x11),
                FastPathInputEvent::KeyboardEvent(KeyboardFlags::EXTENDED, 0x48),
            ]
        );
        assert!(sync_locks(caps, &mut sent, &keys).is_empty());
        assert_eq!(
            sync_locks(LockKeys::default(), &mut sent, &Database::new()),
            [FastPathInputEvent::SyncEvent(SynchronizeFlags::empty())]
        );
    }

    #[test]
    fn movements_in_a_row_become_one() {
        let events = vec![
            InputEvent::MouseDelta { dx: 1, dy: 0 },
            InputEvent::MouseDelta { dx: 1, dy: -2 },
            InputEvent::MouseDelta {
                dx: i16::MAX,
                dy: 0,
            },
            InputEvent::Key {
                scancode: 0x1e,
                down: true,
            },
            InputEvent::MouseDelta { dx: -1, dy: 1 },
        ];
        assert_eq!(
            merge_movements(events),
            [
                InputEvent::MouseDelta {
                    dx: i16::MAX,
                    dy: -2
                },
                InputEvent::Key {
                    scancode: 0x1e,
                    down: true
                },
                InputEvent::MouseDelta { dx: -1, dy: 1 },
            ]
        );
    }

    fn server_said(code: Code) -> Ended {
        ended(&GracefulDisconnectReason::Other(
            ErrorInfo::ProtocolIndependentCode(code).description(),
        ))
    }

    #[test]
    fn the_servers_reasons_are_told_apart() {
        assert_eq!(server_said(Code::ServerDwmCrash), Ended::DwmCrash);
        assert_eq!(
            server_said(Code::DisconnectedByOtherconnection),
            Ended::OtherConnection
        );
        assert_eq!(server_said(Code::LogoffByUser), Ended::LoggedOff);
        assert_eq!(server_said(Code::RpcInitiatedLogoff), Ended::LoggedOff);
        assert_eq!(server_said(Code::IdleTimeout), Ended::Other);
        assert_eq!(
            ended(&GracefulDisconnectReason::ServerInitiated),
            Ended::Other
        );
        assert_eq!(
            ended(&GracefulDisconnectReason::Other("anything".into())),
            Ended::Other
        );
    }

    #[test]
    fn single_bad_messages_are_dropped_a_run_of_them_ends_the_connection() {
        let mut bad = BadMessages::default();
        for _ in 0..100 {
            for _ in 0..BAD_MESSAGES_IN_A_ROW - 1 {
                bad.failed("bad", "test").unwrap();
            }
            bad.ok();
        }
        for _ in 0..BAD_MESSAGES_IN_A_ROW - 1 {
            bad.failed("bad", "test").unwrap();
        }
        let error = bad.failed("bad", "test").unwrap_err();
        assert!(matches!(error, LinkError::Protocol(_)), "{error:?}");
        assert!(!error.holds());
    }

    /// A malformed message is an error from the session crate, which `hold`
    /// drops (see `BadMessages`), not a panic.
    #[test]
    fn a_malformed_message_is_an_error_not_a_panic() {
        let mut stage = ActiveStageBuilder {
            static_channels: ironrdp_svc::StaticChannelSet::new(),
            user_channel_id: 1002,
            io_channel_id: 1003,
            message_channel_id: None,
            share_id: 0x0001_03ea,
            compression_type: None,
            enable_server_pointer: false,
            pointer_software_rendering: false,
        }
        .build();
        let mut image = DecodedImage::new(PixelFormat::RgbA32, 64, 64);
        for (action, payload) in [
            (
                ironrdp_pdu::Action::FastPath,
                &[0x00, 0x05, 0xff, 0xff, 0xff][..],
            ),
            (
                ironrdp_pdu::Action::X224,
                &[
                    0x03, 0x00, 0x00, 0x0b, 0x02, 0xf0, 0x80, 0x68, 0x00, 0x01, 0x03,
                ][..],
            ),
        ] {
            let result = stage.process(&mut image, action, payload, None);
            assert!(result.is_err(), "{action:?} accepted: {result:?}");
        }
    }
}
