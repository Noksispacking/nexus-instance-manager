//! Live counters of one instance's connection, read by the manager's developer
//! overlay. The connection thread adds to them as it goes; reading them takes a
//! snapshot without stopping it.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use nim_core::protocol::LinkStats;

/// Descriptions that change only when the connection does.
#[derive(Default)]
struct Info {
    graphics: String,
    pipeline: Option<String>,
    decoder: String,
    transport: String,
}

/// What a picture came from, for the overlay's codec counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    /// IronRDP reports RemoteFX progressive tiles as uncompressed, once decoded.
    Uncompressed,
    RemoteFx,
    ClearCodec,
    Planar,
    Avc420,
    Alpha,
    Avc444,
    Avc444v2,
    /// Decoded and composed on the GPU (`gpu_compose`).
    Avc420Gpu,
    Avc444Gpu,
    Avc444v2Gpu,
}

impl Codec {
    const ALL: [Self; 11] = [
        Self::Uncompressed,
        Self::RemoteFx,
        Self::ClearCodec,
        Self::Planar,
        Self::Avc420,
        Self::Alpha,
        Self::Avc444,
        Self::Avc444v2,
        Self::Avc420Gpu,
        Self::Avc444Gpu,
        Self::Avc444v2Gpu,
    ];

    /// As the overlay shows it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Uncompressed => "progressive or uncompressed",
            Self::RemoteFx => "RemoteFx",
            Self::ClearCodec => "ClearCodec",
            Self::Planar => "Planar",
            Self::Avc420 => "Avc420",
            Self::Alpha => "Alpha",
            Self::Avc444 => "Avc444",
            Self::Avc444v2 => "Avc444v2",
            Self::Avc420Gpu => "Avc420 (GPU)",
            Self::Avc444Gpu => "Avc444 (GPU)",
            Self::Avc444v2Gpu => "Avc444v2 (GPU)",
        }
    }
}

#[derive(Default)]
pub struct LinkMeter {
    connected: AtomicBool,
    updates: AtomicU64,
    bytes: AtomicU64,
    decode_us: AtomicU64,
    agent_pictures: AtomicU64,
    agent_capture_us: AtomicU64,
    /// Times the capture agent was heard from while the manager can draw its
    /// pictures, shown or not.
    agent_heard: AtomicU64,
    /// Whether the capture agent said anything on this connection, even that it
    /// cannot capture.
    agent_seen: AtomicBool,
    /// When the capture agent, able to capture, was last heard from, in ms since
    /// `EPOCH`; 0 for never on this connection.
    agent_well_ms: AtomicU64,
    pictures: AtomicU64,
    forced: AtomicU64,
    pixels: AtomicU64,
    server_frames: AtomicU64,
    width: AtomicU32,
    height: AtomicU32,
    picture_every_ms: AtomicU64,
    paced: AtomicBool,
    /// Connections Windows ended because the session's DWM crashed, since the
    /// service started; not reset by a new connection.
    dwm_crashes: AtomicU64,
    /// The freeze watch asked for the whole screen again (Refresh Rect).
    refresh: AtomicBool,
    /// Graphics pipeline frame acknowledgements held back now.
    held_acks: AtomicU32,
    /// When an acknowledgement last went, in ms since `EPOCH`; 0 for never on this
    /// connection.
    last_ack_ms: AtomicU64,
    /// Pictures per codec, in `Codec::ALL` order: counted on every update
    /// without a lock or an allocation.
    codecs: [AtomicU64; Codec::ALL.len()],
    info: Mutex<Info>,
}

/// What a connection's frame acknowledgements look like now, for the freeze watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AckState {
    /// Acknowledgements held back, not yet sent.
    pub held: u32,
    /// Since one was last sent; `None` if none was on this connection.
    pub since_last: Option<Duration>,
}

/// How the session's capture agent is, for the freeze watch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentState {
    /// Not heard from on this connection: it tells nothing.
    Unknown,
    /// Able to capture, and heard from within `AGENT_QUIET`.
    Well,
    /// It spoke on this connection, and now is silent or cannot capture.
    Failing,
}

/// The capture agent speaks several times a second; silent this long, it is not well.
pub const AGENT_QUIET: Duration = Duration::from_secs(5);

/// Reference point for the meters' timestamps.
static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);

fn now_ms() -> u64 {
    // Never 0, which means "never".
    EPOCH.elapsed().as_millis() as u64 + 1
}

impl LinkMeter {
    fn info(&self) -> std::sync::MutexGuard<'_, Info> {
        self.info.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A new connection: counters from zero.
    pub fn connected(&self, graphics: &str, decoder: &str, transport: &str, size: (u16, u16)) {
        for counter in [
            &self.updates,
            &self.bytes,
            &self.decode_us,
            &self.agent_pictures,
            &self.agent_capture_us,
            &self.agent_heard,
            &self.pictures,
            &self.forced,
            &self.pixels,
            &self.server_frames,
        ]
        .into_iter()
        .chain(&self.codecs)
        {
            counter.store(0, Ordering::Relaxed);
        }
        self.held_acks.store(0, Ordering::Relaxed);
        self.last_ack_ms.store(0, Ordering::Relaxed);
        self.agent_seen.store(false, Ordering::Relaxed);
        self.agent_well_ms.store(0, Ordering::Relaxed);
        self.refresh.store(false, Ordering::Relaxed);
        self.width.store(size.0.into(), Ordering::Relaxed);
        self.height.store(size.1.into(), Ordering::Relaxed);
        *self.info() = Info {
            graphics: graphics.to_owned(),
            pipeline: None,
            decoder: decoder.to_owned(),
            transport: transport.to_owned(),
        };
        self.connected.store(true, Ordering::Relaxed);
    }

    pub fn disconnected(&self) {
        self.connected.store(false, Ordering::Relaxed);
    }

    /// Whether a connection is up now.
    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// A connection ended because the session's DWM crashed.
    pub fn dwm_crashed(&self) {
        self.dwm_crashes.fetch_add(1, Ordering::Relaxed);
    }

    /// Connections ended by a DWM crash since the service started.
    pub fn dwm_crashes(&self) -> u64 {
        self.dwm_crashes.load(Ordering::Relaxed)
    }

    /// Asks the connection for the whole screen again: a server that is alive
    /// answers with a picture even when nothing on it changed.
    pub fn request_refresh(&self) {
        self.refresh.store(true, Ordering::Relaxed);
    }

    /// For the connection: whether a refresh was asked for since it last looked.
    pub fn take_refresh(&self) -> bool {
        self.refresh.swap(false, Ordering::Relaxed)
    }

    /// For the connection: `held` acknowledgements are held back now, after
    /// `sent` more went.
    pub fn acks(&self, held: usize, sent: u64) {
        self.held_acks
            .store(u32::try_from(held).unwrap_or(u32::MAX), Ordering::Relaxed);
        if sent > 0 {
            self.last_ack_ms.store(now_ms(), Ordering::Relaxed);
        }
    }

    /// The connection's frame acknowledgements now.
    pub fn ack_state(&self) -> AckState {
        let last = self.last_ack_ms.load(Ordering::Relaxed);
        AckState {
            held: self.held_acks.load(Ordering::Relaxed),
            since_last: (last != 0).then(|| Duration::from_millis(now_ms().saturating_sub(last))),
        }
    }

    /// Server messages decoded on this connection so far.
    pub fn updates(&self) -> u64 {
        self.updates.load(Ordering::Relaxed)
    }

    /// Signs of life on this connection so far: server messages, and the capture
    /// agent's while the manager can draw its pictures. For the freeze watch.
    pub fn signs_of_life(&self) -> u64 {
        self.updates() + self.agent_heard.load(Ordering::Relaxed)
    }

    /// The capture agent said something. `captures`: it is able to capture the
    /// screen. `drawable`: the manager can draw its pictures, whether or not it
    /// shows the instance now; only then does the agent stand in for the
    /// connection, whose own pictures are used otherwise.
    pub fn agent_spoke(&self, captures: bool, drawable: bool) {
        self.agent_seen.store(true, Ordering::Relaxed);
        if captures {
            self.agent_well_ms.store(now_ms(), Ordering::Relaxed);
            if drawable {
                self.agent_heard.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// How the session's capture agent is now.
    pub fn agent_state(&self) -> AgentState {
        let well = self.agent_well_ms.load(Ordering::Relaxed);
        if !self.agent_seen.load(Ordering::Relaxed) {
            AgentState::Unknown
        } else if well != 0 && now_ms().saturating_sub(well) < AGENT_QUIET.as_millis() as u64 {
            AgentState::Well
        } else {
            AgentState::Failing
        }
    }

    /// One server message decoded.
    pub fn update(&self, bytes: usize, decoding: Duration) {
        self.updates.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
        self.decode_us
            .fetch_add(decoding.as_micros() as u64, Ordering::Relaxed);
    }

    /// The capture agent drew a picture, which took `capture`.
    pub fn agent_picture(&self, capture: Duration) {
        self.agent_pictures.fetch_add(1, Ordering::Relaxed);
        self.agent_capture_us
            .fetch_add(capture.as_micros() as u64, Ordering::Relaxed);
    }

    pub fn changed(&self, pixels: u64) {
        self.pixels.fetch_add(pixels, Ordering::Relaxed);
    }

    /// Pixels the server's updates changed on this connection so far.
    pub fn changed_pixels(&self) -> u64 {
        self.pixels.load(Ordering::Relaxed)
    }

    pub fn published(&self, forced: bool) {
        self.pictures.fetch_add(1, Ordering::Relaxed);
        if forced {
            self.forced.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn pacing(&self, interval: Option<Duration>, paced: bool) {
        self.picture_every_ms.store(
            interval.map_or(0, |i| i.as_millis() as u64),
            Ordering::Relaxed,
        );
        self.paced.store(paced, Ordering::Relaxed);
    }

    pub fn pipeline(&self, description: String) {
        self.info().pipeline = Some(description);
    }

    pub fn codec(&self, codec: Codec) {
        self.codecs[codec as usize].fetch_add(1, Ordering::Relaxed);
    }

    /// The codecs seen on this connection and how often, by name.
    fn codec_counts(&self) -> Vec<(String, u64)> {
        let mut counts: Vec<(String, u64)> = Codec::ALL
            .iter()
            .zip(&self.codecs)
            .map(|(codec, count)| (codec.name().to_owned(), count.load(Ordering::Relaxed)))
            .filter(|(_, count)| *count > 0)
            .collect();
        counts.sort();
        counts
    }

    pub fn server_frame(&self) {
        self.server_frames.fetch_add(1, Ordering::Relaxed);
    }

    pub fn snapshot(&self, at_ms: i64) -> LinkStats {
        let info = self.info();
        LinkStats {
            at_ms,
            connected: self.connected.load(Ordering::Relaxed),
            updates: self.updates.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            decode_us: self.decode_us.load(Ordering::Relaxed),
            agent_pictures: self.agent_pictures.load(Ordering::Relaxed),
            agent_capture_us: self.agent_capture_us.load(Ordering::Relaxed),
            pictures: self.pictures.load(Ordering::Relaxed),
            forced: self.forced.load(Ordering::Relaxed),
            pixels: self.pixels.load(Ordering::Relaxed),
            server_frames: self.server_frames.load(Ordering::Relaxed),
            width: u16::try_from(self.width.load(Ordering::Relaxed)).unwrap_or(u16::MAX),
            height: u16::try_from(self.height.load(Ordering::Relaxed)).unwrap_or(u16::MAX),
            picture_every_ms: self.picture_every_ms.load(Ordering::Relaxed),
            paced: self.paced.load(Ordering::Relaxed),
            graphics: info.graphics.clone(),
            pipeline: info.pipeline.clone(),
            codecs: self.codec_counts(),
            decoder: info.decoder.clone(),
            transport: info.transport.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codecs_are_in_order_and_each_once() {
        for (i, codec) in Codec::ALL.iter().enumerate() {
            assert_eq!(*codec as usize, i, "{codec:?}");
        }
        let mut names: Vec<_> = Codec::ALL.iter().map(|c| c.name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Codec::ALL.len());
    }

    #[test]
    fn the_capture_agent_is_a_sign_of_life_but_no_server_message() {
        let meter = LinkMeter::default();
        meter.connected("pipeline", "CPU", "TCP", (1366, 768));
        meter.update(100, Duration::ZERO);
        assert_eq!(meter.agent_state(), AgentState::Unknown);
        meter.agent_spoke(true, true);
        meter.agent_spoke(true, true);
        assert_eq!((meter.updates(), meter.signs_of_life()), (1, 3));
        assert_eq!(meter.agent_state(), AgentState::Well);
        meter.connected("pipeline", "CPU", "TCP", (1366, 768));
        assert_eq!(meter.signs_of_life(), 0, "counted per connection");
        assert_eq!(meter.agent_state(), AgentState::Unknown);
    }

    #[test]
    fn an_agent_that_cannot_stand_in_is_no_sign_of_life() {
        let meter = LinkMeter::default();
        meter.connected("pipeline", "CPU", "TCP", (1366, 768));
        // Its pictures refused (another GPU): well, but the connection draws.
        meter.agent_spoke(true, false);
        assert_eq!(meter.signs_of_life(), 0);
        assert_eq!(meter.agent_state(), AgentState::Well);
        // Not able to capture.
        meter.connected("pipeline", "CPU", "TCP", (1366, 768));
        meter.agent_spoke(false, true);
        assert_eq!(meter.signs_of_life(), 0);
        assert_eq!(meter.agent_state(), AgentState::Failing);
    }

    #[test]
    fn counts_from_each_connection() {
        let meter = LinkMeter::default();
        assert!(!meter.snapshot(0).connected);
        meter.connected("pipeline", "CPU", "TCP", (1920, 1080));
        meter.update(100, Duration::from_micros(250));
        meter.update(50, Duration::from_micros(50));
        meter.published(false);
        meter.published(true);
        meter.codec(Codec::Planar);
        meter.codec(Codec::Planar);
        meter.codec(Codec::ClearCodec);
        meter.server_frame();
        meter.pipeline("V8".into());
        let stats = meter.snapshot(9);
        assert_eq!(
            (stats.at_ms, stats.updates, stats.bytes, stats.decode_us),
            (9, 2, 150, 300)
        );
        assert_eq!(
            (stats.pictures, stats.forced, stats.server_frames),
            (2, 1, 1)
        );
        assert_eq!(
            stats.codecs,
            vec![("ClearCodec".into(), 1), ("Planar".into(), 2)]
        );
        assert_eq!((stats.width, stats.height), (1920, 1080));
        assert_eq!(stats.pipeline.as_deref(), Some("V8"));

        meter.disconnected();
        meter.connected("bitmaps", "CPU", "TCP", (1366, 768));
        let stats = meter.snapshot(10);
        assert!(stats.connected);
        assert_eq!((stats.updates, stats.pictures), (0, 0));
        assert!(stats.codecs.is_empty() && stats.pipeline.is_none());
        assert_eq!(stats.graphics, "bitmaps");
    }
}
