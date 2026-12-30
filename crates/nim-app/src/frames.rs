//! Live pictures of the running instances. On the GPU path this thread only waits
//! for the service's frame signals and wakes the window; the window copies what
//! changed straight into GPU memory. Without the GPU, previews are still shrunk
//! here so the window never waits for them. The open instance is never copied here.

use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use nim_core::stop::StopFlag;
use nim_core::view::{DEFAULT_PREVIEW_FPS, PreviewSize};

/// A preview of an instance's screen.
pub struct Picture {
    pub instance: String,
    /// The whole screen shrunk to this many pixels, alpha opaque.
    pub size: [usize; 2],
    /// The screen it shows, in pixels: the instance's resolution.
    pub screen: [usize; 2],
    /// RGBA, rows packed.
    pub rgba: Vec<u8>,
    /// When the service published it, in Unix milliseconds.
    pub written_at_ms: i64,
}

/// What to read.
#[derive(Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub struct GridView {
    /// Instances to preview.
    pub instances: Vec<String>,
    pub preview_fps: u32,
    /// Previews are the screen divided by this.
    pub preview_divisor: usize,
    /// The instance shown large, if any.
    pub focused: Option<String>,
    /// Shrink previews on this thread (no GPU, or the software rasterizer).
    pub cpu_shrink: bool,
}

type Wanted = GridView;

pub struct Grid {
    wanted: Arc<Mutex<Wanted>>,
    pictures: Receiver<Picture>,
    stop: Arc<StopFlag>,
}

impl Grid {
    /// Starts the reader thread; `repaint` is called when new pictures are ready.
    pub fn start(repaint: impl Fn() + Send + 'static) -> Self {
        let wanted = Arc::new(Mutex::new(Wanted {
            instances: Vec::new(),
            preview_fps: DEFAULT_PREVIEW_FPS,
            preview_divisor: PreviewSize::default().divisor(),
            focused: None,
            cpu_shrink: true,
        }));
        let stop = Arc::new(StopFlag::default());
        let (tx, rx) = mpsc::channel();
        {
            let (wanted, stop) = (wanted.clone(), stop.clone());
            let _ = thread::Builder::new()
                .name("grid".into())
                .spawn(move || imp::run(&wanted, &stop, &tx, &repaint));
        }
        Self {
            wanted,
            pictures: rx,
            stop,
        }
    }

    pub fn show(&self, view: GridView) {
        *self.wanted.lock().unwrap_or_else(|e| e.into_inner()) = view;
    }

    /// Pictures that arrived since the last call.
    pub fn take(&self) -> Vec<Picture> {
        self.pictures.try_iter().collect()
    }
}

impl Drop for Grid {
    fn drop(&mut self) {
        self.stop.signal();
    }
}

/// How often to retry opening a frame that is not there yet.
const REOPEN_EVERY: Duration = Duration::from_secs(2);

/// The open instance's shared frame, which the window thread copies straight into
/// the GPU's upload memory: one copy from the service's frame to the GPU.
pub struct OpenFrame {
    name: String,
    shared: Option<imp::Shared>,
    tried: Option<Instant>,
}

impl OpenFrame {
    pub fn new(name: &str) -> Self {
        Self {
            name: name.to_owned(),
            shared: None,
            tried: None,
        }
    }

    /// The frame's reader, opened if it is not yet (retried every 2 seconds while
    /// the instance has none). `None` off Windows.
    pub fn reader(&mut self) -> Option<&nim_win::framebus::Reader> {
        if self.shared.is_none() && self.tried.is_none_or(|at| at.elapsed() >= REOPEN_EVERY) {
            self.tried = Some(Instant::now());
            self.shared = imp::Shared::open(&self.name);
        }
        self.shared.as_ref().map(imp::Shared::reader)
    }
}

#[cfg(windows)]
mod imp {
    use std::collections::HashMap;
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;
    use std::time::{Duration, Instant};

    use nim_core::stop::StopFlag;
    use nim_core::thumbnail::{resize, shrink};
    use nim_core::view::{MAX_RESOLUTION, frame_interval_ms};
    use nim_win::framebus::{FrameInfo, FrameSignal, SharedReader, frame_name, frame_ready_name};

    use super::{Picture, REOPEN_EVERY, Wanted};

    /// The longest a wait for the open instance's next picture lasts, so stopping
    /// and changes of view are noticed.
    const WAIT_AT_MOST: Duration = Duration::from_millis(50);
    /// How often the window checks the open instance's frame when the service
    /// gives no signal (an older service).
    const POLL_OPEN: Duration = Duration::from_millis(5);

    #[derive(Default)]
    struct Source {
        reader: Option<SharedReader>,
        /// Set by the service when the frame changes.
        ready: Option<FrameSignal>,
        tried: Option<Instant>,
        /// This reader's copy of the frame, kept up to date a changed part at a time.
        frame: Vec<u8>,
        last: Option<FrameInfo>,
        due: Option<Instant>,
        /// The divisor the last preview was made with; a change remakes it whole.
        made_for: Option<usize>,
    }

    impl Source {
        fn open(&mut self, name: &str) {
            if self.reader.is_none() && self.tried.is_none_or(|at| at.elapsed() >= REOPEN_EVERY) {
                self.tried = Some(Instant::now());
                self.reader = SharedReader::open(&frame_name(name));
                self.ready = self
                    .reader
                    .as_ref()
                    .and_then(|_| FrameSignal::open(&frame_ready_name(name, std::process::id())));
            }
        }

        /// The frame-changed signal only: the window reads the frame itself.
        fn open_ready(&mut self, name: &str) {
            if self.ready.is_none() && self.tried.is_none_or(|at| at.elapsed() >= REOPEN_EVERY) {
                self.tried = Some(Instant::now());
                self.ready = FrameSignal::open(&frame_ready_name(name, std::process::id()));
            }
        }
    }

    pub fn run(wanted: &Mutex<Wanted>, stop: &StopFlag, out: &Sender<Picture>, repaint: &dyn Fn()) {
        let mut sources: HashMap<String, Source> = HashMap::new();
        // When the window was last woken for the previews drawn on the GPU.
        let mut previews_repainted = Instant::now();
        loop {
            let view = wanted.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let preview = Duration::from_millis(frame_interval_ms(view.preview_fps));
            sources.retain(|name, _| view.instances.contains(name));
            let mut changed = false;
            let now = Instant::now();
            for name in &view.instances {
                let source = sources.entry(name.clone()).or_default();
                // The open instance is only watched here, for its signal: the
                // window reads it.
                if view.focused.as_deref() == Some(name.as_str()) {
                    source.open_ready(name);
                    continue;
                }
                if !view.cpu_shrink {
                    source.open_ready(name);
                    continue;
                }
                source.open(name);
                if source.due.is_some_and(|due| now < due) {
                    continue;
                }
                source.due = Some(now + preview);
                let Some(reader) = &source.reader else {
                    continue;
                };
                let span = tracing::trace_span!("read frame", instance = name.as_str());
                let _guard = span.enter();
                let remake = source.made_for != Some(view.preview_divisor);
                let info = match reader.reader().update(source.last, &mut source.frame) {
                    Some((info, _)) => {
                        source.last = Some(info);
                        info
                    }
                    // Nothing new, but the preview is wanted at another size: remake
                    // it from the copy already here.
                    None => match source.last {
                        Some(info) if remake => info,
                        _ => continue,
                    },
                };
                source.made_for = Some(view.preview_divisor);
                let _span = tracing::trace_span!("shrink").entered();
                // Made at the grid cell's size, which is the largest resolution's
                // preview, so every instance fills its cell, stretched if its shape
                // differs (`preview_size` draws unusual ones in shape again). Full HD at 1/2, 1/6 or 1/8 is an
                // integer factor: block-average that, which is far cheaper than
                // area averaging.
                let divisor = view.preview_divisor.max(1);
                let width = info.width as usize;
                let height = info.height as usize;
                let (rgba, size) = if width == usize::from(MAX_RESOLUTION.width)
                    && height == usize::from(MAX_RESOLUTION.height)
                {
                    shrink(&source.frame, width, height, divisor)
                } else {
                    resize(
                        &source.frame,
                        width,
                        height,
                        usize::from(MAX_RESOLUTION.width) / divisor,
                        usize::from(MAX_RESOLUTION.height) / divisor,
                    )
                };
                if size[0] == 0 {
                    continue;
                }
                let picture = Picture {
                    instance: name.clone(),
                    size,
                    screen: [width, height],
                    rgba,
                    written_at_ms: info.written_at_ms,
                };
                if out.send(picture).is_err() {
                    return;
                }
                changed = true;
            }
            if changed {
                repaint();
            }
            // Until the next preview is due, or the open instance publishes.
            let now = Instant::now();
            let next_preview = sources
                .iter()
                .filter(|(name, _)| view.focused.as_deref() != Some(name.as_str()))
                .filter_map(|(_, source)| source.due)
                .min()
                .map_or(preview, |due| due.saturating_duration_since(now))
                .min(Duration::from_millis(250));
            let open = view
                .focused
                .as_ref()
                .and_then(|name| sources.get(name))
                // The open instance's reader is opened only on the CPU path; its
                // signal is what the window waits on.
                .filter(|source| source.ready.is_some() || source.reader.is_some());
            match open {
                Some(Source {
                    ready: Some(ready), ..
                }) => {
                    if ready.wait(next_preview.min(WAIT_AT_MOST)) {
                        repaint();
                    }
                    if stop.is_set() {
                        return;
                    }
                }
                Some(_) => {
                    if stop.wait_timeout(next_preview.min(POLL_OPEN)) {
                        return;
                    }
                    repaint();
                }
                None if !view.cpu_shrink => {
                    let ready: Vec<_> = sources
                        .iter()
                        .filter(|(name, _)| view.focused.as_deref() != Some(name.as_str()))
                        .filter_map(|(_, source)| source.ready.as_ref())
                        .collect();
                    // Only a preview on screen that published wakes the window:
                    // with none (no instances, or nothing moved) the window
                    // stays idle.
                    if !FrameSignal::wait_any(&ready, next_preview) {
                        if stop.is_set() {
                            return;
                        }
                        continue;
                    }
                    // Each instance signals at its own moment, and a repaint
                    // rebuilds the whole window: wake it once per preview
                    // interval for all of them. Signals that come in meanwhile
                    // stay set and are taken by the next wait.
                    let due = previews_repainted + preview;
                    let now = Instant::now();
                    if now < due && stop.wait_timeout(due - now) {
                        return;
                    }
                    repaint();
                    previews_repainted = Instant::now();
                    if stop.is_set() {
                        return;
                    }
                }
                None => {
                    if stop.wait_timeout(next_preview) {
                        return;
                    }
                }
            }
        }
    }

    /// The open instance's shared frame, opened by the window thread.
    pub struct Shared(SharedReader);

    impl Shared {
        pub fn open(name: &str) -> Option<Self> {
            SharedReader::open(&frame_name(name)).map(Self)
        }

        pub fn reader(&self) -> &nim_win::framebus::Reader {
            self.0.reader()
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::Mutex;
    use std::sync::mpsc::Sender;

    use nim_core::stop::StopFlag;

    use super::{Picture, Wanted};

    pub fn run(_: &Mutex<Wanted>, _: &StopFlag, _: &Sender<Picture>, _: &dyn Fn()) {}

    /// No shared frames off Windows.
    pub enum Shared {}

    impl Shared {
        pub fn open(_: &str) -> Option<Self> {
            None
        }

        pub fn reader(&self) -> &nim_win::framebus::Reader {
            match *self {}
        }
    }
}
