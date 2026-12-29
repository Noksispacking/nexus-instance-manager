//! The developer overlay: live numbers about the open instance's picture, from the
//! service's connection (what Windows sends and how fast it is decoded) and from the
//! manager (how often the picture changes, how long it takes to arrive and upload).

use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use eframe::egui;
use nim_core::protocol::LinkStats;

use crate::rate::Rate;

/// How often the service is asked for its numbers while the overlay is shown.
const ASK_EVERY: Duration = Duration::from_secs(1);

/// What the manager measured itself, over the last second.
pub struct Local {
    /// New pictures shown per second, and how old they were on arrival.
    pub shown_fps: usize,
    pub age_ms: Option<i64>,
    /// Average time to copy a picture into GPU memory, in microseconds.
    pub upload_us: Option<i64>,
    /// Window frames drawn per second.
    pub window_fps: usize,
    /// The most pictures per second the open view takes.
    pub cap_fps: u32,
    /// The size the picture is shown at, in screen pixels.
    pub shown_size: [f32; 2],
    /// Copied from the service's GPU textures, not from shared memory.
    pub from_gpu: bool,
}

#[derive(Default)]
pub struct Overlay {
    /// The instance the numbers are about.
    instance: String,
    /// The service's last two replies: rates come from their difference.
    previous: Option<LinkStats>,
    latest: Option<LinkStats>,
    error: Option<String>,
    pending: Option<Receiver<Result<LinkStats, String>>>,
    asked: Option<Instant>,
    uploads: Rate,
    window_frames: Rate,
}

impl Overlay {
    /// Starts over for another instance.
    fn follow(&mut self, instance: &str) {
        if self.instance != instance {
            *self = Self {
                instance: instance.to_owned(),
                ..Self::default()
            };
        }
    }

    /// Asks the service for `instance`'s numbers once a second, with `ask` (which
    /// runs the request off the window thread), and takes in its reply.
    pub fn poll(
        &mut self,
        instance: &str,
        ask: impl FnOnce(String) -> Receiver<Result<LinkStats, String>>,
    ) {
        self.follow(instance);
        if let Some(rx) = &self.pending
            && let Ok(reply) = rx.try_recv()
        {
            self.pending = None;
            match reply {
                Ok(stats) => {
                    self.previous = self.latest.take();
                    self.latest = Some(stats);
                    self.error = None;
                }
                Err(e) => self.error = Some(e),
            }
        }
        if self.pending.is_none() && self.asked.is_none_or(|at| at.elapsed() >= ASK_EVERY) {
            self.asked = Some(Instant::now());
            self.pending = Some(ask(instance.to_owned()));
        }
    }

    pub fn uploaded(&mut self, took: Duration) {
        self.uploads.add(
            Instant::now(),
            i64::try_from(took.as_micros()).unwrap_or(i64::MAX),
        );
    }

    pub fn window_frame(&mut self) {
        self.window_frames.add(Instant::now(), 0);
    }

    pub fn upload_us(&self) -> Option<i64> {
        self.uploads.age_ms(Instant::now())
    }

    pub fn window_fps(&self) -> usize {
        self.window_frames.per_second(Instant::now())
    }

    /// Draws the overlay over the top left of `picture`.
    pub fn show(&self, ctx: &egui::Context, picture: egui::Rect, local: &Local) {
        let lines = match (&self.latest, &self.error) {
            (_, Some(error)) => vec![("Service", error.clone())],
            (None, None) => vec![("Service", "asking…".to_owned())],
            (Some(latest), None) => rows(latest, self.previous.as_ref(), local),
        };
        egui::Area::new(egui::Id::unique("developer overlay"))
            .order(egui::Order::Tooltip)
            .fixed_pos(picture.min + egui::vec2(8.0, 8.0))
            .interactable(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(egui::Color32::from_black_alpha(190))
                    .corner_radius(crate::theme::RADIUS_SM)
                    .inner_margin(egui::Margin::symmetric(10, 8))
                    .show(ui, |ui| {
                        ui.set_max_width((picture.width() - 16.0).max(200.0));
                        egui::Grid::new("developer overlay rows")
                            .num_columns(2)
                            .spacing(egui::vec2(16.0, 2.0))
                            .show(ui, |ui| {
                                for (label, value) in lines {
                                    ui.label(text(label));
                                    ui.label(text(&value));
                                    ui.end_row();
                                }
                            });
                    });
            });
    }
}

fn text(s: &str) -> egui::RichText {
    egui::RichText::new(s)
        .monospace()
        .size(12.0)
        .color(egui::Color32::from_gray(235))
}

/// Per second between two replies, or `None` if there is no earlier one from the
/// same connection.
fn per_second(latest: u64, previous: Option<u64>, seconds: Option<f64>) -> Option<f64> {
    let (previous, seconds) = (previous?, seconds?);
    (latest >= previous).then(|| (latest - previous) as f64 / seconds)
}

/// The overlay's lines: label and value.
pub fn rows(
    latest: &LinkStats,
    previous: Option<&LinkStats>,
    local: &Local,
) -> Vec<(&'static str, String)> {
    if !latest.connected {
        return vec![("Connection", "not connected".to_owned())];
    }
    // Rates only between replies of the same connection.
    let previous =
        previous.filter(|p| p.connected && p.updates <= latest.updates && p.at_ms < latest.at_ms);
    let seconds = previous.map(|p| (latest.at_ms - p.at_ms) as f64 / 1000.0);
    let rate = |pick: fn(&LinkStats) -> u64| per_second(pick(latest), previous.map(pick), seconds);
    let or_dash = |value: Option<String>| value.unwrap_or_else(|| "…".to_owned());

    let pipeline = latest.graphics != "bitmaps";
    let server_frames = if pipeline {
        or_dash(rate(|s| s.server_frames).map(|f| format!("{f:.0} fps")))
    } else {
        "– (bitmap updates carry no frames)".to_owned()
    };
    let published = or_dash(
        rate(|s| s.pictures)
            .zip(rate(|s| s.forced))
            .map(|(p, f)| format!("{p:.0}/s ({f:.0}/s before the server paused)")),
    );
    let decode = or_dash(previous.map(|p| {
        let used = latest.decode_us.saturating_sub(p.decode_us) as f64;
        let core = seconds.map_or(0.0, |s| used / (s * 1_000_000.0) * 100.0);
        // With the capture agent the pictures come from the session's GPU, not
        // from decoding: its time a picture is what the view waits on.
        let captured = latest.agent_pictures.saturating_sub(p.agent_pictures);
        if captured > 0 {
            let capture = latest.agent_capture_us.saturating_sub(p.agent_capture_us) as f64;
            return format!(
                "{:.2} ms a picture (GPU capture), connection {core:.0}% of a core",
                capture / captured as f64 / 1000.0
            );
        }
        let pictures = latest.pictures.saturating_sub(p.pictures);
        if pictures == 0 {
            // Nothing published to divide by: the time a message instead.
            let updates = latest.updates.saturating_sub(p.updates);
            return if updates == 0 {
                format!("nothing to decode, {core:.0}% of a core")
            } else {
                format!(
                    "{:.1} ms a message, {core:.0}% of a core",
                    used / updates as f64 / 1000.0
                )
            };
        }
        format!(
            "{:.1} ms a picture, {core:.0}% of a core",
            used / pictures as f64 / 1000.0
        )
    }));
    let bandwidth = or_dash(
        rate(|s| s.bytes)
            .zip(rate(|s| s.updates))
            .map(|(b, u)| format!("{:.2} MB/s, {u:.0} messages/s", b / 1_000_000.0)),
    );
    let screen = f64::from(latest.width) * f64::from(latest.height);
    let changed =
        or_dash(rate(|s| s.pixels).map(|p| format!("{:.1} screens/s", p / screen.max(1.0))));
    let codecs = codec_shares(latest, previous);
    let graphics = match &latest.pipeline {
        Some(caps) => format!("{}, {caps}", latest.graphics),
        None => latest.graphics.clone(),
    };
    let reading = if latest.paced {
        format!("paced, a picture every {} ms", latest.picture_every_ms)
    } else {
        format!(
            "continuous, at most a picture every {} ms",
            latest.picture_every_ms
        )
    };
    let shown = local.shown_size;
    let scale = if latest.width == 0 {
        0.0
    } else {
        f64::from(shown[0]) / f64::from(latest.width) * 100.0
    };

    vec![
        ("Frames", format!("{} fps shown", local.shown_fps)),
        ("Max frames", format!("{} fps", local.cap_fps)),
        ("Server frames", server_frames),
        ("Published", published),
        ("Decode time", decode),
        (
            "Upload time",
            or_dash(
                local
                    .upload_us
                    .map(|us| format!("{:.2} ms a picture", us as f64 / 1000.0)),
            ),
        ),
        (
            "Latency",
            or_dash(local.age_ms.map(|ms| format!("{ms} ms service to manager"))),
        ),
        ("Connection", latest.transport.clone()),
        ("Graphics", graphics),
        ("Codecs", codecs),
        ("Bandwidth", bandwidth),
        ("Changed", changed),
        ("Reading", reading),
        (
            "Displays",
            format!(
                "{}x{} session, shown at {:.0}x{:.0} ({scale:.0}%)",
                latest.width, latest.height, shown[0], shown[1]
            ),
        ),
        ("Decoder", latest.decoder.clone()),
        (
            "Display path",
            if local.from_gpu {
                "the service's GPU texture, 1 copy on the GPU, area-averaging shader"
            } else {
                "shared memory, 1 copy to the GPU, area-averaging shader"
            }
            .to_owned(),
        ),
        ("Window", format!("{} frames/s", local.window_fps)),
    ]
}

/// The codecs of the updates between two replies, most used first, as shares.
fn codec_shares(latest: &LinkStats, previous: Option<&LinkStats>) -> String {
    if latest.graphics == "bitmaps" {
        return "bitmap updates".to_owned();
    }
    let mut counts: Vec<(&str, u64)> = latest
        .codecs
        .iter()
        .map(|(name, count)| {
            let before = previous
                .and_then(|p| p.codecs.iter().find(|(n, _)| n == name))
                .map_or(0, |(_, c)| *c);
            (name.as_str(), count.saturating_sub(before))
        })
        .filter(|(_, count)| *count > 0)
        .collect();
    let total: u64 = counts.iter().map(|(_, count)| count).sum();
    if total == 0 {
        return "none in the last second".to_owned();
    }
    counts.sort_by_key(|c| std::cmp::Reverse(c.1));
    counts
        .iter()
        .take(3)
        .map(|(name, count)| format!("{name} {:.0}%", *count as f64 / total as f64 * 100.0))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local() -> Local {
        Local {
            shown_fps: 30,
            age_ms: Some(2),
            upload_us: Some(1500),
            window_fps: 60,
            cap_fps: 60,
            shown_size: [960.0, 540.0],
            from_gpu: false,
        }
    }

    fn stats(at_ms: i64, scale: u64) -> LinkStats {
        LinkStats {
            at_ms,
            connected: true,
            updates: 100 * scale,
            bytes: 2_000_000 * scale,
            decode_us: 300_000 * scale,
            agent_pictures: 0,
            agent_capture_us: 0,
            pictures: 30 * scale,
            forced: 3 * scale,
            pixels: 1920 * 1080 * 20 * scale,
            server_frames: 30 * scale,
            width: 1920,
            height: 1080,
            picture_every_ms: 16,
            paced: false,
            graphics: "pipeline".into(),
            pipeline: Some("V8".into()),
            codecs: vec![
                ("Planar".into(), 10 * scale),
                ("ClearCodec".into(), 30 * scale),
            ],
            decoder: "CPU".into(),
            transport: "TCP".into(),
        }
    }

    fn value<'a>(rows: &'a [(&'static str, String)], label: &str) -> &'a str {
        rows.iter()
            .find(|(l, _)| *l == label)
            .map(|(_, v)| v.as_str())
            .unwrap_or_else(|| panic!("no {label} row"))
    }

    #[test]
    fn rates_come_from_two_replies_a_second_apart() {
        let rows = rows(&stats(2000, 2), Some(&stats(1000, 1)), &local());
        assert_eq!(value(&rows, "Frames"), "30 fps shown");
        assert_eq!(value(&rows, "Server frames"), "30 fps");
        assert_eq!(
            value(&rows, "Published"),
            "30/s (3/s before the server paused)"
        );
        assert_eq!(
            value(&rows, "Decode time"),
            "10.0 ms a picture, 30% of a core"
        );
        assert_eq!(value(&rows, "Bandwidth"), "2.00 MB/s, 100 messages/s");
        assert_eq!(value(&rows, "Changed"), "20.0 screens/s");
        assert_eq!(value(&rows, "Codecs"), "ClearCodec 75%, Planar 25%");
        assert_eq!(value(&rows, "Upload time"), "1.50 ms a picture");
        assert_eq!(value(&rows, "Graphics"), "pipeline, V8");
        assert_eq!(
            value(&rows, "Displays"),
            "1920x1080 session, shown at 960x540 (50%)"
        );
    }

    #[test]
    fn decode_time_with_the_capture_agent_or_no_pictures() {
        let (mut early, mut late) = (stats(1000, 1), stats(2000, 2));
        early.agent_pictures = 100;
        early.agent_capture_us = 40_000;
        late.agent_pictures = 130;
        late.agent_capture_us = 52_000;
        assert_eq!(
            value(&rows(&late, Some(&early), &local()), "Decode time"),
            "0.40 ms a picture (GPU capture), connection 30% of a core"
        );
        // The connection held to the hidden rate published nothing this second.
        let mut quiet = stats(2000, 2);
        quiet.pictures = 30;
        assert_eq!(
            value(
                &rows(&quiet, Some(&stats(1000, 1)), &local()),
                "Decode time"
            ),
            "3.0 ms a message, 30% of a core"
        );
    }

    #[test]
    fn no_rates_without_an_earlier_reply_from_the_same_connection() {
        let first = rows(&stats(1000, 1), None, &local());
        assert_eq!(value(&first, "Published"), "…");
        // A reconnection starts the counters again: no rate across it.
        let after = rows(&stats(2000, 1), Some(&stats(1000, 3)), &local());
        assert_eq!(value(&after, "Bandwidth"), "…");
        let mut down = stats(3000, 1);
        down.connected = false;
        assert_eq!(
            rows(&down, None, &local()),
            vec![("Connection", "not connected".to_owned())]
        );
    }

    #[test]
    fn bitmaps_have_no_frames_or_codec_split() {
        let mut latest = stats(2000, 2);
        latest.graphics = "bitmaps".into();
        latest.pipeline = None;
        let rows = rows(&latest, Some(&stats(1000, 1)), &local());
        assert!(value(&rows, "Server frames").starts_with('–'));
        assert_eq!(value(&rows, "Codecs"), "bitmap updates");
        assert_eq!(value(&rows, "Graphics"), "bitmaps");
    }
}
