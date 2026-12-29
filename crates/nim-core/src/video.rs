//! How sessions send their screens, and the H.264 decoder interface the RDP
//! client uses so that the decoder itself can live with the other Windows code.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How the Remote Desktop server sends each session's screen. Set in
/// `service.toml`; the cheapest one depends on the PC, so measure each.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Graphics {
    /// Compressed bitmaps (RDP's original graphics), decoded on the CPU.
    #[default]
    Bitmaps,
    /// The graphics pipeline (MS-RDPEGFX) without H.264: its other codecs, decoded
    /// on the CPU, with frame acknowledgements pacing the server.
    Pipeline,
    /// The graphics pipeline with H.264, decoded by Windows' Media Foundation
    /// decoder on the GPU where it can. Falls back to `Pipeline` without it.
    H264,
}

impl Graphics {
    pub const ALL: [Self; 3] = [Self::Bitmaps, Self::Pipeline, Self::H264];

    /// The name used in `service.toml` and on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Self::Bitmaps => "bitmaps",
            Self::Pipeline => "pipeline",
            Self::H264 => "h264",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|g| g.name() == name)
    }
}

impl fmt::Display for Graphics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A decoded picture as YUV 4:2:0 planes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planes {
    /// The coded size, which may exceed the picture shown (rounded up to 16).
    pub width: u16,
    pub height: u16,
    /// `luma_stride × height` bytes.
    pub y: Vec<u8>,
    /// `chroma_stride × ⌈height / 2⌉` bytes each.
    pub u: Vec<u8>,
    pub v: Vec<u8>,
    pub luma_stride: usize,
    pub chroma_stride: usize,
}

impl Planes {
    /// Splits NV12 (a luma plane, then interleaved U and V at half resolution) as
    /// decoders hand it over, `pitch` bytes per row and `rows` luma rows apart
    /// from the chroma plane.
    pub fn from_nv12(
        data: &[u8],
        pitch: usize,
        rows: usize,
        width: u16,
        height: u16,
    ) -> Option<Self> {
        let (w, h) = (usize::from(width), usize::from(height));
        let (cw, ch) = (w.div_ceil(2), h.div_ceil(2));
        if w == 0
            || h == 0
            || pitch < w
            || rows < h
            || data.len() < pitch * rows + pitch * (ch - 1) + cw * 2
        {
            return None;
        }
        let mut y = Vec::with_capacity(w * h);
        for row in data.chunks(pitch).take(h) {
            y.extend_from_slice(&row[..w]);
        }
        let (mut u, mut v) = (Vec::with_capacity(cw * ch), Vec::with_capacity(cw * ch));
        for row in data[pitch * rows..].chunks(pitch).take(ch) {
            for pair in row[..cw * 2].as_chunks::<2>().0 {
                u.push(pair[0]);
                v.push(pair[1]);
            }
        }
        Some(Self {
            width,
            height,
            y,
            u,
            v,
            luma_stride: w,
            chroma_stride: cw,
        })
    }
}

/// Turns H.264 into pictures, one picture per call.
pub trait VideoDecoder: Send {
    /// Decodes one access unit (Annex B) into the picture it carries.
    fn decode(&mut self, data: &[u8]) -> Result<Planes, String>;

    /// Forgets the stream so far; the next call starts a new one.
    fn reset(&mut self) {}

    /// What decodes, for the developer overlay (for example the GPU or CPU).
    fn describe(&self) -> String {
        "H.264 decoder".into()
    }
}

/// Makes a decoder for each connection.
pub type DecoderFactory = Arc<dyn Fn() -> Result<Box<dyn VideoDecoder>, String> + Send + Sync>;

/// A rectangle with exclusive `right` and `bottom`, as MS-RDPEGFX's `RDPGFX_RECT16`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Rect {
    pub left: u16,
    pub top: u16,
    pub right: u16,
    pub bottom: u16,
}

impl Rect {
    pub fn width(&self) -> u16 {
        self.right.saturating_sub(self.left)
    }

    pub fn height(&self) -> u16 {
        self.bottom.saturating_sub(self.top)
    }

    /// The part inside a `width` by `height` surface, if any.
    pub fn clip(&self, width: u16, height: u16) -> Option<Rect> {
        let clipped = Rect {
            left: self.left,
            top: self.top,
            right: self.right.min(width),
            bottom: self.bottom.min(height),
        };
        (clipped.left < clipped.right && clipped.top < clipped.bottom).then_some(clipped)
    }

    /// The smallest rectangle holding both.
    pub fn union(&self, other: &Rect) -> Rect {
        Rect {
            left: self.left.min(other.left),
            top: self.top.min(other.top),
            right: self.right.max(other.right),
            bottom: self.bottom.max(other.bottom),
        }
    }
}

/// How an AVC444 auxiliary view packs its chroma samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Avc444Layout {
    V1,
    V2,
}

/// Pixels a [`SurfaceCompositor`] changed, read back: RGBA, `rect`'s size, tightly
/// packed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changed {
    pub surface: u16,
    pub rect: Rect,
    pub rgba: Vec<u8>,
}

/// Time spent in one part of a compositor's work: on the clock, and on this
/// thread's CPU (the rest of `wall` the thread was blocked or descheduled).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Phase {
    pub wall: Duration,
    pub cpu: Duration,
}

impl std::ops::AddAssign for Phase {
    fn add_assign(&mut self, other: Self) {
        self.wall += other.wall;
        self.cpu += other.cpu;
    }
}

/// Where a [`SurfaceCompositor`]'s time went since it was last asked, for
/// measuring. Wall and CPU time are the calling (connection) thread's.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CompositorTimes {
    /// Frame ends (`take_changes` calls).
    pub frames: u64,
    /// Handing access units to the decoder and taking its pictures.
    pub decode: Phase,
    /// Of `decode`: in the decoder's `ProcessInput`, and in its `ProcessOutput`.
    pub decode_input: Phase,
    pub decode_output: Phase,
    /// Recording the GPU work of every surface command (copies, kernels, uploads).
    pub compose: Phase,
    /// Waiting for the GPU at a frame's end: before presenting, or mapping the
    /// read-back.
    pub wait: Phase,
    /// Copying read-back pixels into system memory.
    pub copy: Phase,
    /// Frames presented to the manager, and frames read back.
    pub presented: u64,
    pub read_back: u64,
    pub read_back_bytes: u64,
    /// Pixels copied into the manager's shared textures by the pictures
    /// presented, and what copying each whole would have been.
    pub present_pixels: u64,
    pub present_full_pixels: u64,
    /// GPU timeline from a frame's first command to its last, before the wait,
    /// summed over `gpu_frames` frames whose timestamps were readable.
    pub gpu_span: Duration,
    pub gpu_frames: u64,
}

impl CompositorTimes {
    pub fn add(&mut self, o: &Self) {
        self.frames += o.frames;
        self.decode += o.decode;
        self.decode_input += o.decode_input;
        self.decode_output += o.decode_output;
        self.compose += o.compose;
        self.wait += o.wait;
        self.copy += o.copy;
        self.presented += o.presented;
        self.read_back += o.read_back;
        self.read_back_bytes += o.read_back_bytes;
        self.present_pixels += o.present_pixels;
        self.present_full_pixels += o.present_full_pixels;
        self.gpu_span += o.gpu_span;
        self.gpu_frames += o.gpu_frames;
    }
}

/// Composes the graphics pipeline's surfaces somewhere else, such as on the GPU:
/// H.264 is decoded there, and every other surface command applied to the same
/// pixels, so that the RDP client's own surfaces only take back what changed.
pub trait SurfaceCompositor: Send {
    /// What composes, for the developer overlay.
    fn describe(&self) -> String;
    /// ResetGraphics: every surface goes; the cache stays.
    fn reset(&mut self);
    /// The graphics output's size, after each `reset` that sets one.
    fn output(&mut self, _width: u16, _height: u16) {}
    /// MapSurfaceToOutput: surface `id`'s top left at (`x`, `y`) on the output.
    fn map_surface(&mut self, _id: u16, _x: u32, _y: u32) {}
    fn create_surface(&mut self, id: u16, width: u16, height: u16) -> Result<(), String>;
    fn delete_surface(&mut self, id: u16);
    /// An AVC420 update (no regions: the picture's top left goes to `destination`'s).
    fn avc420(
        &mut self,
        surface: u16,
        destination: Rect,
        regions: &[Rect],
        access_unit: &[u8],
    ) -> Result<(), String>;
    /// An AVC444 update: its main and auxiliary views, each an access unit and the
    /// rectangles it updates, in the order to decode.
    fn avc444(
        &mut self,
        surface: u16,
        layout: Avc444Layout,
        main: Option<(&[u8], &[Rect])>,
        auxiliary: Option<(&[u8], &[Rect])>,
    ) -> Result<(), String>;
    /// Pixels decoded elsewhere (RGBA, `rect`'s size, tightly packed).
    fn bitmap(&mut self, surface: u16, rect: Rect, rgba: &[u8]);
    fn solid_fill(&mut self, surface: u16, rgb: [u8; 3], rects: &[Rect]);
    fn surface_to_surface(&mut self, from: u16, to: u16, source: Rect, points: &[(u16, u16)]);
    fn surface_to_cache(&mut self, surface: u16, slot: u16, source: Rect);
    fn cache_to_surface(&mut self, slot: u16, surface: u16, points: &[(u16, u16)]);
    fn evict_cache_entry(&mut self, slot: u16);
    /// The frame's end: what H.264 and copies changed since the last call, read
    /// back (fills and bitmaps are left out: the RDP client applies those itself).
    /// While the manager draws the screen from the GPU, it presents the output
    /// there instead and reads nothing back; afterwards it reads everything back
    /// once.
    fn take_changes(&mut self) -> Result<Vec<Changed>, String>;
    /// As `take_changes` when not presenting, without waiting for the GPU: the
    /// first call starts reading back, and it hands back `None` until that is done,
    /// then what changed up to that first call.
    fn take_changes_nowait(&mut self) -> Result<Option<Vec<Changed>>, String> {
        self.take_changes().map(Some)
    }
    /// Whether `take_changes` presents to the manager now, rather than reading
    /// back: it is then needed at every frame's end.
    fn presenting(&self) -> bool {
        false
    }
    /// Whether `take_changes_nowait` presented to the manager since the last call,
    /// instead of reading back (a preview the manager draws from the GPU).
    fn take_presented(&mut self) -> bool {
        false
    }
    /// Where its time went since the last call, if it measures that.
    fn take_times(&mut self) -> Option<CompositorTimes> {
        None
    }
    /// What to wait on while `take_changes_nowait` hands back `None`: it wakes
    /// as soon as the GPU has done the read-back. `None`: sleep and ask again.
    fn gpu_wait(&self) -> Option<Arc<dyn GpuWait>> {
        None
    }
}

/// Waits, without spinning, until a compositor's GPU read-back is done or
/// `timeout` passes, whichever comes first.
pub trait GpuWait: Send + Sync {
    fn wait(&self, timeout: Duration);
}

/// Makes a compositor for each connection.
pub type CompositorFactory =
    Arc<dyn Fn() -> Result<Box<dyn SurfaceCompositor>, String> + Send + Sync>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_round_trip() {
        for graphics in Graphics::ALL {
            assert_eq!(Graphics::parse(graphics.name()), Some(graphics));
        }
        assert_eq!(Graphics::parse("gpu"), None);
        let parsed: Graphics = serde_json::from_str("\"h264\"").unwrap();
        assert_eq!(parsed, Graphics::H264);
    }

    #[test]
    fn splits_nv12() {
        // 4×2 picture, rows 6 bytes apart, chroma after 2 rows (no padding rows).
        let data = [
            1, 2, 3, 4, 0, 0, //
            5, 6, 7, 8, 0, 0, //
            10, 20, 11, 21, 0, 0,
        ];
        let planes = Planes::from_nv12(&data, 6, 2, 4, 2).unwrap();
        assert_eq!(planes.y, [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!((planes.u, planes.v), (vec![10, 11], vec![20, 21]));
        assert_eq!((planes.luma_stride, planes.chroma_stride), (4, 2));
        assert!(Planes::from_nv12(&data[..10], 6, 2, 4, 2).is_none());
    }

    #[test]
    fn clips_and_joins_rectangles() {
        let r = Rect {
            left: 10,
            top: 10,
            right: 30,
            bottom: 30,
        };
        assert_eq!(
            r.clip(20, 40),
            Some(Rect {
                left: 10,
                top: 10,
                right: 20,
                bottom: 30
            })
        );
        assert_eq!(r.clip(10, 40), None);
        let other = Rect {
            left: 0,
            top: 20,
            right: 15,
            bottom: 50,
        };
        assert_eq!(
            r.union(&other),
            Rect {
                left: 0,
                top: 10,
                right: 30,
                bottom: 50
            }
        );
    }
}
