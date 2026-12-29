//! Keeps Windows at the performance settings in `service.toml`.

use std::sync::{Arc, Mutex};

use nim_core::performance::{PerformanceSettings, PerformanceState, VideoDevices};
use nim_store::ConfigStore;
use tracing::info;

/// The GPU that decodes, by name, read by each connection as it is made.
static DECODE_GPU: Mutex<Option<String>> = Mutex::new(None);

/// The GPU new connections decode on (its LUID), or `None` for the default one.
pub fn decode_adapter() -> Option<nim_win::adapters::LUID> {
    let name = DECODE_GPU.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let found = nim_win::adapters::find_gpu(name.as_deref());
    if name.is_some() && found.is_none() {
        tracing::warn!(gpu = ?name, "the chosen decoding GPU is not there; using the default");
    }
    found
}

struct Inner {
    wanted: PerformanceSettings,
    video: VideoDevices,
    problems: Vec<String>,
    /// A setting that applies after Windows restarts changed since the service
    /// started.
    restart_windows: bool,
}

pub struct Performance {
    config: Arc<ConfigStore>,
    inner: Mutex<Inner>,
}

impl Performance {
    pub fn new(config: Arc<ConfigStore>, wanted: PerformanceSettings, video: VideoDevices) -> Self {
        *DECODE_GPU.lock().unwrap_or_else(|e| e.into_inner()) = video.decode_gpu.clone();
        Self {
            config,
            inner: Mutex::new(Inner {
                wanted,
                video,
                problems: Vec::new(),
                restart_windows: false,
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Corrects Windows. Returns whether a setting that connections read when
    /// they are made changed, so running instances should reconnect.
    pub fn correct(&self) -> bool {
        let mut inner = self.lock();
        let corrected = crate::host::correct_performance(&inner.wanted);
        if corrected.changed.iter().any(|s| s.needs_restart()) {
            inner.restart_windows = true;
        }
        inner.problems = corrected.problems;
        corrected.changed.iter().any(|s| !s.needs_restart())
    }

    /// Saves `wanted` in `service.toml` and corrects Windows to it; returns as
    /// [`Performance::correct`].
    pub fn set(&self, wanted: PerformanceSettings) -> Result<bool, String> {
        {
            let mut inner = self.lock();
            self.config
                .update(|c| c.performance = wanted)
                .map_err(|e| format!("cannot save the settings: {e}"))?;
            inner.wanted = wanted;
        }
        info!(?wanted, "performance settings changed");
        Ok(self.correct())
    }

    /// Saves the video device choice in `service.toml`. Returns whether the
    /// decoding GPU changed, so running instances should reconnect.
    pub fn set_video(&self, video: VideoDevices) -> Result<bool, String> {
        let mut inner = self.lock();
        self.config
            .update(|c| c.video = video.clone())
            .map_err(|e| format!("cannot save the settings: {e}"))?;
        let decode_changed = inner.video.decode_gpu != video.decode_gpu;
        *DECODE_GPU.lock().unwrap_or_else(|e| e.into_inner()) = video.decode_gpu.clone();
        info!(?video, "video devices changed");
        inner.video = video;
        Ok(decode_changed)
    }

    pub fn state(&self, graphics: &str) -> PerformanceState {
        let inner = self.lock();
        PerformanceState {
            wanted: inner.wanted,
            actual: crate::host::performance_now(),
            graphics: graphics.to_owned(),
            problems: inner.problems.clone(),
            restart_windows: inner.restart_windows,
            video: inner.video.clone(),
            gpus: nim_win::adapters::gpu_choices(),
            // Filled in by the caller, which holds the Roblox tuning.
            roblox_fps: 0,
        }
    }
}
