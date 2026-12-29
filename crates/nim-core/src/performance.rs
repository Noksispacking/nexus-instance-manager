//! The Windows settings that decide how fast and how well sessions reach NIM.
//!
//! The service keeps them at the values in `service.toml` (`[performance]`): it
//! checks and corrects them when it starts, every few minutes after, and when the
//! manager's Settings page changes them. Each is a Group Policy value (what
//! gpedit writes under Remote Desktop Session Host → Remote Session Environment),
//! except the frame rate cap:
//!
//! | Setting | Registry value | On | Off |
//! |---|---|---|---|
//! | Full-screen H.264 4:4:4 ("Prioritize H.264/AVC 444 graphics mode") | `AVC444ModePreferred` | 1 | 0 |
//! | Hardware H.264 encoding ("Configure H.264/AVC hardware encoding") | `AVCHardwareEncodePreferred` | 1 | 0 |
//! | High image quality ("Configure image quality for RemoteFX Adaptive Graphics") | `ImageQuality` | 2 (High) | 3 (Medium) |
//! | GPU rendering in sessions ("Use hardware graphics adapters for all Remote Desktop Services sessions") | `bEnumerateHWBeforeSW`, with `fEnableWddmDriver` = 1 and `DisableWddmDriver` removed | 1; removed on a client PC with several graphics cards | 0 |
//! | 60 fps sessions (`WinStations`, Microsoft KB 2885213) | `DWMFRAMEINTERVAL` | 15 | removed (30 fps) |
//!
//! The policy values apply to connections made after they change, so instances
//! reconnect; the frame rate cap applies after Windows restarts.

use serde::{Deserialize, Serialize};

pub const POLICY_KEY: &str = r"SOFTWARE\Policies\Microsoft\Windows NT\Terminal Services";
pub const WINSTATIONS_KEY: &str = r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations";
/// "Use WDDM graphics display driver for Remote Desktop Connections": 0 makes
/// sessions use the old XDDM display driver, which cannot render on the
/// graphics card. Kept on with GPU rendering; absent is Windows' own on.
pub const WDDM_DRIVER: &str = "fEnableWddmDriver";
/// A legacy override (any value) some guides write to force the XDDM display
/// driver. Removed with GPU rendering.
pub const DISABLE_WDDM_DRIVER: &str = "DisableWddmDriver";

/// What the service keeps Windows at. `None` leaves Windows' own value alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PerformanceSettings {
    /// The whole screen as H.264 4:4:4, instead of Windows switching between
    /// codecs (coarse first passes in motion). Microsoft documents hardware
    /// encoding as working together with it.
    pub full_screen_h264: Option<bool>,
    /// The graphics card encodes H.264; Windows falls back to the CPU when its
    /// encoders are all in use.
    pub hardware_encoding: Option<bool>,
    /// High instead of Medium encoding quality.
    pub high_quality: Option<bool>,
    /// Sessions' programs (Roblox) render on the graphics card instead of
    /// Windows' software renderer (the Microsoft Basic Render Driver). On by
    /// default; also keeps the WDDM display driver for Remote Desktop on.
    pub gpu_rendering: Option<bool>,
    /// Sessions at up to 60 frames a second instead of Windows' 30.
    pub sixty_fps: Option<bool>,
}

impl Default for PerformanceSettings {
    /// The recommended settings.
    fn default() -> Self {
        Self {
            full_screen_h264: Some(true),
            hardware_encoding: Some(true),
            high_quality: Some(true),
            gpu_rendering: Some(true),
            sixty_fps: Some(true),
        }
    }
}

/// One managed setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Setting {
    FullScreenH264,
    HardwareEncoding,
    HighQuality,
    GpuRendering,
    SixtyFps,
}

impl Setting {
    pub const ALL: [Self; 5] = [
        Self::FullScreenH264,
        Self::HardwareEncoding,
        Self::HighQuality,
        Self::GpuRendering,
        Self::SixtyFps,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::SixtyFps => WINSTATIONS_KEY,
            _ => POLICY_KEY,
        }
    }

    pub fn value_name(self) -> &'static str {
        match self {
            Self::FullScreenH264 => "AVC444ModePreferred",
            Self::HardwareEncoding => "AVCHardwareEncodePreferred",
            Self::HighQuality => "ImageQuality",
            Self::GpuRendering => "bEnumerateHWBeforeSW",
            Self::SixtyFps => "DWMFRAMEINTERVAL",
        }
    }

    /// The registry data for on or off; `None`: the value is removed.
    /// `several_cards`: this is a client edition of Windows with more than one
    /// graphics card. There `bEnumerateHWBeforeSW` = 1 also spreads sessions over
    /// the cards, and sessions use a graphics card without it.
    pub fn data(self, on: bool, several_cards: bool) -> Option<u32> {
        match (self, on) {
            (Self::GpuRendering, true) if several_cards => None,
            (Self::HighQuality, true) => Some(2),
            (Self::HighQuality, false) => Some(3),
            (Self::SixtyFps, true) => Some(15),
            (Self::SixtyFps, false) => None,
            (_, on) => Some(u32::from(on)),
        }
    }

    /// Whether registry data means on. A missing value is Windows' default.
    /// `several_cards` as for [`Setting::data`].
    pub fn is_on(self, data: Option<u32>, several_cards: bool) -> bool {
        match self {
            Self::GpuRendering if several_cards => data != Some(0),
            Self::HighQuality => matches!(data, Some(1 | 2)), // Lossless or High
            Self::SixtyFps => data.is_some_and(|d| d > 0 && d <= 15),
            _ => data.is_some_and(|d| d != 0),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::FullScreenH264 => "Full-screen H.264, full colour (4:4:4)",
            Self::HardwareEncoding => "Hardware H.264 encoding",
            Self::HighQuality => "High image quality",
            Self::GpuRendering => "GPU rendering in sessions",
            Self::SixtyFps => "60 fps sessions",
        }
    }

    pub fn help(self) -> &'static str {
        match self {
            Self::FullScreenH264 => {
                "Windows encodes the whole screen as H.264 with full colour, instead of \
                 switching codecs, which shows as blurry patches in motion. Each frame \
                 arrives as two H.264 pictures to decode."
            }
            Self::HardwareEncoding => {
                "The graphics card encodes each session's H.264 instead of the CPU. When \
                 its encoders are all in use, Windows encodes the rest on the CPU."
            }
            Self::HighQuality => {
                "Windows' encoding quality: High instead of Medium. More data to send and \
                 decode."
            }
            Self::GpuRendering => {
                "Programs in the sessions (Roblox) render on the graphics card instead of \
                 Windows' software renderer (the Microsoft Basic Render Driver), all on the \
                 same card when the PC has several. NIM also \
                 keeps the WDDM display driver for Remote Desktop connections on \
                 (fEnableWddmDriver) and removes a legacy DisableWddmDriver override."
            }
            Self::SixtyFps => {
                "Windows sends sessions at up to 60 frames a second instead of 30. Takes \
                 effect after Windows restarts."
            }
        }
    }

    /// Whether a change applies only after Windows restarts.
    pub fn needs_restart(self) -> bool {
        self == Self::SixtyFps
    }

    pub fn wanted(self, settings: &PerformanceSettings) -> Option<bool> {
        match self {
            Self::FullScreenH264 => settings.full_screen_h264,
            Self::HardwareEncoding => settings.hardware_encoding,
            Self::HighQuality => settings.high_quality,
            Self::GpuRendering => settings.gpu_rendering,
            Self::SixtyFps => settings.sixty_fps,
        }
    }

    pub fn set(self, settings: &mut PerformanceSettings, on: Option<bool>) {
        let field = match self {
            Self::FullScreenH264 => &mut settings.full_screen_h264,
            Self::HardwareEncoding => &mut settings.hardware_encoding,
            Self::HighQuality => &mut settings.high_quality,
            Self::GpuRendering => &mut settings.gpu_rendering,
            Self::SixtyFps => &mut settings.sixty_fps,
        };
        *field = on;
    }
}

/// A registry write that brings Windows to the wanted value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Correction {
    pub setting: Setting,
    /// `None`: remove the value.
    pub data: Option<u32>,
}

/// The writes needed, given how to read the current data of a setting.
pub fn corrections(
    settings: &PerformanceSettings,
    several_cards: bool,
    current: impl Fn(Setting) -> Option<u32>,
) -> Vec<Correction> {
    Setting::ALL
        .into_iter()
        .filter_map(|setting| {
            let on = setting.wanted(settings)?;
            let data = setting.data(on, several_cards);
            (current(setting) != data).then_some(Correction { setting, data })
        })
        .collect()
}

/// A registry write beside the session settings: the WDDM display-driver
/// policy that goes with GPU rendering in sessions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Companion {
    pub name: &'static str,
    /// `None`: remove the value.
    pub data: Option<u32>,
}

/// The writes needed so sessions can render on the graphics card when GPU
/// rendering is on: Windows' WDDM display driver stays enabled
/// (`fEnableWddmDriver` = 1) and a legacy `DisableWddmDriver` override is
/// removed. Empty when GPU rendering is off or left to Windows: Windows' own
/// values then stand.
pub fn graphics_corrections(
    settings: &PerformanceSettings,
    current: impl Fn(&str) -> Option<u32>,
) -> Vec<Companion> {
    if settings.gpu_rendering != Some(true) {
        return Vec::new();
    }
    let mut writes = Vec::new();
    if current(WDDM_DRIVER) != Some(1) {
        writes.push(Companion {
            name: WDDM_DRIVER,
            data: Some(1),
        });
    }
    if current(DISABLE_WDDM_DRIVER).is_some() {
        writes.push(Companion {
            name: DISABLE_WDDM_DRIVER,
            data: None,
        });
    }
    writes
}

/// Which GPU decodes sessions' screens. GPUs are named as Windows lists them; a
/// name no GPU has any more falls back to automatic. (The `encode_gpu` and
/// `encode_on_cpu` keys older versions wrote are retired: the service drops
/// them from service.toml when it starts.)
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoDevices {
    /// The GPU that decodes and composes H.264; `None`: the highest-performance GPU.
    pub decode_gpu: Option<String>,
}

/// A GPU the Settings page offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuChoice {
    pub name: String,
    /// NVIDIA, AMD, Intel...
    pub vendor: String,
}

/// The service's report for the Settings page.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerformanceState {
    /// What the service keeps Windows at.
    pub wanted: PerformanceSettings,
    /// What Windows has now, per setting in `Setting::ALL` order.
    pub actual: Vec<bool>,
    /// NIM's graphics mode: `bitmaps`, `pipeline` or `h264`.
    pub graphics: String,
    /// Writes that failed, or values Windows does not keep.
    pub problems: Vec<String>,
    /// A setting changed that applies after Windows restarts.
    pub restart_windows: bool,
    /// The video devices the service uses.
    #[serde(default)]
    pub video: VideoDevices,
    /// The GPUs there are to choose from.
    #[serde(default)]
    pub gpus: Vec<GpuChoice>,
    /// Roblox's frame cap in every instance (`[tuning] framerate_cap`); zero
    /// from a service that does not say.
    #[serde(default)]
    pub roblox_fps: u32,
}

impl PerformanceState {
    /// Whether Windows has `setting` on now.
    pub fn is_on(&self, setting: Setting) -> bool {
        Setting::ALL
            .iter()
            .position(|s| *s == setting)
            .and_then(|i| self.actual.get(i).copied())
            .unwrap_or(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_matches_group_policy_and_the_kb() {
        assert_eq!(Setting::FullScreenH264.data(true, false), Some(1));
        assert_eq!(Setting::FullScreenH264.data(false, false), Some(0));
        assert_eq!(Setting::HighQuality.data(true, false), Some(2));
        assert_eq!(Setting::HighQuality.data(false, false), Some(3));
        assert_eq!(Setting::SixtyFps.data(true, false), Some(15));
        assert_eq!(Setting::SixtyFps.data(false, false), None);
        for setting in Setting::ALL {
            for on in [true, false] {
                for several in [true, false] {
                    let data = setting.data(on, several);
                    assert_eq!(setting.is_on(data, several), on, "{setting:?} {on}");
                }
            }
        }
        assert!(
            !Setting::HighQuality.is_on(None, false),
            "not set is Medium"
        );
        assert!(!Setting::SixtyFps.is_on(None, false), "not set is 30 fps");
    }

    #[test]
    fn corrects_only_what_differs_and_leaves_unchosen_alone() {
        let wanted = PerformanceSettings::default();
        let current = |setting: Setting| match setting {
            Setting::FullScreenH264 => Some(1),
            Setting::HardwareEncoding => None,
            Setting::HighQuality => Some(3),
            Setting::GpuRendering => Some(0),
            Setting::SixtyFps => Some(15),
        };
        assert_eq!(
            corrections(&wanted, false, current),
            vec![
                Correction {
                    setting: Setting::HardwareEncoding,
                    data: Some(1)
                },
                Correction {
                    setting: Setting::HighQuality,
                    data: Some(2)
                },
                Correction {
                    setting: Setting::GpuRendering,
                    data: Some(1)
                },
            ]
        );
        let off = PerformanceSettings {
            sixty_fps: Some(false),
            ..wanted
        };
        assert!(corrections(&off, false, current).contains(&Correction {
            setting: Setting::SixtyFps,
            data: None
        }));
    }

    #[test]
    fn several_cards_are_not_spread_over() {
        let wanted = PerformanceSettings::default();
        let with = |value: Option<u32>| {
            corrections(&wanted, true, |s| match s {
                Setting::GpuRendering => value,
                s => s.data(true, true),
            })
        };
        let removed = Correction {
            setting: Setting::GpuRendering,
            data: None,
        };
        assert_eq!(with(Some(1)), vec![removed]);
        assert_eq!(with(Some(0)), vec![removed]);
        assert!(with(None).is_empty());
        assert_eq!(Setting::GpuRendering.data(false, true), Some(0));
    }

    #[test]
    fn settings_round_trip_through_toml_with_defaults() {
        let parsed: PerformanceSettings = toml::from_str("gpu_rendering = true").unwrap();
        assert_eq!(parsed.gpu_rendering, Some(true));
        assert_eq!(parsed.full_screen_h264, Some(true), "missing: recommended");
        let text = toml::to_string(&PerformanceSettings::default()).unwrap();
        assert!(
            text.contains("gpu_rendering = true"),
            "recommended, written"
        );
        let off = PerformanceSettings {
            gpu_rendering: None,
            ..PerformanceSettings::default()
        };
        let text = toml::to_string(&off).unwrap();
        assert!(!text.contains("gpu_rendering"), "left alone is not written");
        assert_eq!(
            toml::from_str::<PerformanceSettings>(&text).unwrap(),
            PerformanceSettings::default()
        );
    }

    #[test]
    fn gpu_rendering_keeps_the_wddm_display_driver_on() {
        let wanted = PerformanceSettings::default();
        let current = |name: &str| match name {
            WDDM_DRIVER => Some(0),
            DISABLE_WDDM_DRIVER => Some(1),
            _ => None,
        };
        assert_eq!(
            graphics_corrections(&wanted, current),
            vec![
                Companion {
                    name: WDDM_DRIVER,
                    data: Some(1)
                },
                Companion {
                    name: DISABLE_WDDM_DRIVER,
                    data: None
                },
            ]
        );
        // Already right: nothing to write.
        let fine = |name: &str| (name == WDDM_DRIVER).then_some(1);
        assert!(graphics_corrections(&wanted, fine).is_empty());
        // Off or left to Windows: Windows' values stand.
        for gpu_rendering in [None, Some(false)] {
            let off = PerformanceSettings {
                gpu_rendering,
                ..wanted
            };
            assert!(graphics_corrections(&off, current).is_empty());
        }
    }

    #[test]
    fn state_reads_by_setting() {
        let state = PerformanceState {
            actual: vec![true, false, true, false, true],
            ..PerformanceState::default()
        };
        assert!(state.is_on(Setting::FullScreenH264));
        assert!(!state.is_on(Setting::GpuRendering));
        assert!(state.is_on(Setting::SixtyFps));
    }
}
