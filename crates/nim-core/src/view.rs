//! How instances are shown: their screen resolution and preview frame rates.

use serde::{Deserialize, Serialize};

/// The size of an instance's Windows session, which is what Roblox renders at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Resolution {
    pub width: u16,
    pub height: u16,
}

impl Resolution {
    pub const fn new(width: u16, height: u16) -> Self {
        Self { width, height }
    }

    /// Whether an instance can have this size, offered or custom: `Err` says why
    /// not, for the person who typed it.
    pub fn check(self) -> Result<(), String> {
        let (min, max) = (MIN_RESOLUTION, MAX_RESOLUTION);
        if !(min.width..=max.width).contains(&self.width) {
            return Err(format!(
                "The width must be from {} to {}.",
                min.width, max.width
            ));
        }
        if !(min.height..=max.height).contains(&self.height) {
            return Err(format!(
                "The height must be from {} to {}.",
                min.height, max.height
            ));
        }
        // H.264 pictures share their colour between 2 × 2 pixels.
        if !self.width.is_multiple_of(2) || !self.height.is_multiple_of(2) {
            return Err("The width and height must be even numbers.".into());
        }
        Ok(())
    }

    /// One of the offered resolutions.
    pub fn is_standard(self) -> bool {
        RESOLUTIONS.contains(&self)
    }

    pub fn label(self) -> String {
        format!("{} × {}", self.width, self.height)
    }
}

impl Default for Resolution {
    fn default() -> Self {
        DEFAULT_RESOLUTION
    }
}

/// Standard resolutions from the smallest offered (1366 × 768) up to the frame
/// bus's maximum (1920 × 1080).
pub const RESOLUTIONS: [Resolution; 6] = [
    Resolution::new(1366, 768),
    Resolution::new(1440, 900),
    Resolution::new(1536, 864),
    Resolution::new(1600, 900),
    Resolution::new(1680, 1050),
    Resolution::new(1920, 1080),
];
/// The resolution of instances saved before it was a setting.
pub const DEFAULT_RESOLUTION: Resolution = Resolution::new(1920, 1080);
/// The resolution a newly added instance starts at; it can be changed later.
pub const NEW_INSTANCE_RESOLUTION: Resolution = Resolution::new(1366, 768);
/// The smallest custom resolution: the smallest screen Windows itself offers.
pub const MIN_RESOLUTION: Resolution = Resolution::new(640, 480);
/// The largest resolution, custom ones included; shared frames are made this big.
pub const MAX_RESOLUTION: Resolution = Resolution::new(1920, 1080);

/// Frame rates offered for the live previews.
pub const PREVIEW_FPS_CHOICES: [u32; 6] = [1, 2, 5, 10, 15, 30];
pub const DEFAULT_PREVIEW_FPS: u32 = 2;
/// The most pictures per second of the instance opened from its preview, by
/// default: as many as the session sends, up to a 60 Hz display's. Each is
/// published once the server's update is complete, so the open view follows the
/// session's own rate.
pub const FOCUSED_FPS: u32 = 60;
/// Caps offered for the open instance. The server still sends, and the service
/// still decodes, every frame (H.264 needs them all); the cap limits what is
/// published and drawn.
pub const OPEN_FPS_CHOICES: [u32; 2] = [30, 60];
/// How often an instance that is not on screen (another page of the grid) gets a
/// new picture, so it is not far behind when shown.
pub const HIDDEN_PICTURE_MS: u64 = 5_000;
pub const MAX_FPS: u32 = 60;

/// Milliseconds between frames at `fps` (clamped to 1..=`MAX_FPS`).
pub fn frame_interval_ms(fps: u32) -> u64 {
    1000 / u64::from(fps.clamp(1, MAX_FPS))
}

/// How big the live previews are: a fraction of the largest resolution, in screen
/// pixels: 240 × 135, 320 × 180 or 960 × 540. Every instance's preview is made at
/// that size.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewSize {
    #[default]
    Small,
    Medium,
    Large,
}

impl PreviewSize {
    pub const ALL: [Self; 3] = [Self::Small, Self::Medium, Self::Large];

    /// The resolution is divided by this.
    pub fn divisor(self) -> usize {
        match self {
            Self::Small => 8,
            Self::Medium => 6,
            Self::Large => 2,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Small => "Small (1/8)",
            Self::Medium => "Medium (1/6)",
            Self::Large => "Large (1/2)",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolutions_run_from_the_minimum_to_the_maximum() {
        assert!(RESOLUTIONS.contains(&Resolution::new(1366, 768)));
        assert_eq!(RESOLUTIONS[0], Resolution::new(1366, 768));
        assert_eq!(*RESOLUTIONS.last().unwrap(), MAX_RESOLUTION);
        assert!(RESOLUTIONS.windows(2).all(|w| {
            u32::from(w[0].width) * u32::from(w[0].height)
                < u32::from(w[1].width) * u32::from(w[1].height)
        }));
        assert!(DEFAULT_RESOLUTION.is_standard());
        assert!(NEW_INSTANCE_RESOLUTION.is_standard());
        assert!(!Resolution::new(1280, 720).is_standard());
        assert_eq!(Resolution::new(1366, 768).label(), "1366 × 768");
    }

    #[test]
    fn custom_resolutions_stay_within_the_limits() {
        for offered in RESOLUTIONS {
            assert_eq!(offered.check(), Ok(()));
        }
        for (width, height) in [(640, 480), (800, 600), (1280, 720), (1920, 480)] {
            assert_eq!(Resolution::new(width, height).check(), Ok(()));
        }
        for (width, height, why) in [
            (638, 480, "width"),
            (1922, 1080, "width"),
            (640, 478, "height"),
            (1080, 1920, "height"),
            (801, 600, "even"),
            (800, 601, "even"),
            (0, 0, "width"),
        ] {
            let error = Resolution::new(width, height).check().unwrap_err();
            assert!(error.contains(why), "{width} × {height}: {error}");
        }
    }

    #[test]
    fn frame_intervals() {
        assert_eq!(frame_interval_ms(2), 500);
        assert_eq!(frame_interval_ms(30), 33);
        assert_eq!(frame_interval_ms(0), 1000);
        assert_eq!(frame_interval_ms(1000), 16);
        assert!(PREVIEW_FPS_CHOICES.contains(&DEFAULT_PREVIEW_FPS));
    }

    #[test]
    fn preview_sizes() {
        let sizes: Vec<usize> = PreviewSize::ALL
            .iter()
            .map(|s| 1920 / s.divisor())
            .collect();
        assert_eq!(sizes, [240, 320, 960]);
        assert_eq!(PreviewSize::default(), PreviewSize::Small);
        assert_eq!(
            serde_json::to_string(&PreviewSize::Large).unwrap(),
            "\"large\""
        );
    }

    #[test]
    fn missing_resolution_means_the_default() {
        #[derive(Deserialize)]
        struct Config {
            #[serde(default)]
            resolution: Resolution,
        }
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.resolution, DEFAULT_RESOLUTION);
    }
}
