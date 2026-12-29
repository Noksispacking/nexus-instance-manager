//! How instance accounts are tuned for running Roblox: the Windows settings
//! written into each account's registry hive, and the Roblox and Corestrap
//! settings files `nexus-instance-manager-setup` writes in its session. `[tuning]` in
//! `service.toml` turns each part off or changes its values.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// `[tuning]` in `service.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tuning {
    /// Writes [`WINDOWS_USER_SETTINGS`] into each instance account's hive: black
    /// desktop with no icons, no animations or transparency, no OneDrive,
    /// Widgets, Copilot, suggestions, notifications, Game Bar or web search.
    pub windows: bool,
    /// Writes Roblox's settings file, the FastFlags and Corestrap's settings in
    /// each instance's session.
    pub roblox: bool,
    /// Roblox's Maximum Frame Rate in every instance, from the manager's
    /// Settings page ([`ROBLOX_FPS_MIN`]..=[`ROBLOX_FPS_MAX`]). Windows shows
    /// remote sessions at 30 frames a second unless `DWMFRAMEINTERVAL` is
    /// changed, and at most every 15 ms (about 66) with it, so more is wasted.
    pub framerate_cap: u32,
    /// Roblox's graphics quality, 1 (lowest) to 10.
    pub graphics_quality: u8,
    /// Roblox's master volume at zero.
    pub mute: bool,
    /// Roblox's Reduced Motion setting.
    pub reduced_motion: bool,
    /// Local FastFlags (`ClientAppSettings.json`). Roblox only honours its
    /// allowlist; others are ignored. Replaces the defaults when given.
    pub fast_flags: BTreeMap<String, FlagValue>,
    /// Values merged into Corestrap's `Settings.json`. Replaces the defaults
    /// when given.
    pub corestrap: BTreeMap<String, FlagValue>,
}

impl Default for Tuning {
    fn default() -> Self {
        Self {
            windows: true,
            roblox: true,
            framerate_cap: DEFAULT_ROBLOX_FPS,
            graphics_quality: 1,
            mute: true,
            reduced_motion: true,
            fast_flags: default_fast_flags(),
            corestrap: default_corestrap(),
        }
    }
}

/// The lowest Roblox frame cap the Settings page offers.
pub const ROBLOX_FPS_MIN: u32 = 15;
/// The highest: Roblox itself caps there whatever its settings say.
pub const ROBLOX_FPS_MAX: u32 = 240;
/// The default: one Roblox frame per 60 Hz frame. Above about 66 Windows drops
/// frames anyway (`DWMFRAMEINTERVAL` 15 ms), and between 60 and 66 the open view
/// shows uneven frames.
pub const DEFAULT_ROBLOX_FPS: u32 = 60;

/// A FastFlag or Corestrap setting value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum FlagValue {
    Bool(bool),
    Int(i64),
    Text(String),
}

impl FlagValue {
    fn to_json(&self) -> serde_json::Value {
        match self {
            Self::Bool(b) => (*b).into(),
            Self::Int(i) => (*i).into(),
            Self::Text(t) => t.as_str().into(),
        }
    }
}

/// Allowlisted flags that save graphics memory and work per client: low
/// textures, no MSAA, no voxel lighting updates, no grass motion, nearer
/// level-of-detail switching, plain sky.
pub fn default_fast_flags() -> BTreeMap<String, FlagValue> {
    [
        ("DFFlagTextureQualityOverrideEnabled", FlagValue::Bool(true)),
        ("DFIntTextureQualityOverride", FlagValue::Int(1)),
        ("FIntDebugForceMSAASamples", FlagValue::Int(1)),
        ("DFFlagDebugPauseVoxelizer", FlagValue::Bool(true)),
        ("FIntGrassMovementReducedMotionFactor", FlagValue::Int(0)),
        (
            "DFIntCSGLevelOfDetailSwitchingDistance",
            FlagValue::Int(250),
        ),
        (
            "DFIntCSGLevelOfDetailSwitchingDistanceL12",
            FlagValue::Int(500),
        ),
        (
            "DFIntCSGLevelOfDetailSwitchingDistanceL23",
            FlagValue::Int(750),
        ),
        (
            "DFIntCSGLevelOfDetailSwitchingDistanceL34",
            FlagValue::Int(1000),
        ),
        ("FFlagDebugSkyGray", FlagValue::Bool(true)),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v))
    .collect()
}

/// NIM installs the latest Corestrap itself and twenty clients need no
/// Discord presence, activity tracking, news or analytics.
pub fn default_corestrap() -> BTreeMap<String, FlagValue> {
    [
        ("CheckForUpdates", false),
        ("BackgroundUpdatesEnabled", false),
        ("EnableAnalytics", false),
        ("UseDiscordRichPresence", false),
        ("EnableActivityTracking", false),
        ("ShowNewsfeed", false),
        ("ConfirmLaunches", false),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), FlagValue::Bool(v)))
    .collect()
}

impl Tuning {
    /// What `nexus-instance-manager-setup` writes for an instance using `launcher`; `None` when
    /// the Roblox part is off.
    pub fn roblox_files(&self, launcher: &str) -> Option<RobloxFiles> {
        if !self.roblox {
            return None;
        }
        let quality = self.graphics_quality.clamp(1, 10).to_string();
        let mut basic = vec![
            BasicSetting::new("int", "FramerateCap", self.framerate_cap.to_string()),
            BasicSetting::new("token", "SavedQualityLevel", quality.clone()),
            BasicSetting::new("int", "GraphicsQualityLevel", quality),
            BasicSetting::new("bool", "ReducedMotion", self.reduced_motion.to_string()),
        ];
        if self.mute {
            basic.push(BasicSetting::new("float", "MasterVolume", "0".into()));
        }
        let corestrap = launcher == CORESTRAP;
        Some(RobloxFiles {
            basic_settings: basic,
            fast_flags: json_text(&self.fast_flags),
            fast_flags_in: if corestrap {
                FlagsFolder::Corestrap
            } else {
                FlagsFolder::RobloxVersions
            },
            corestrap_settings: corestrap.then(|| json_text(&self.corestrap)),
        })
    }

    /// Changes whenever what [`roblox_files`](Self::roblox_files) writes changes,
    /// so instances set up before are tuned again. Never zero.
    pub fn roblox_fingerprint(&self, launcher: &str) -> u32 {
        match self.roblox_files(launcher) {
            Some(files) => fingerprint(&format!("{files:?}")),
            None => 0,
        }
    }
}

/// The launcher id whose settings live in `%LOCALAPPDATA%\Corestrap`.
pub const CORESTRAP: &str = "corestrap";

fn json_text(values: &BTreeMap<String, FlagValue>) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(k, v)| (k.clone(), v.to_json().to_string()))
        .collect()
}

/// FNV-1a over `text`, never zero (zero means "not tuned").
pub fn fingerprint(text: &str) -> u32 {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in text.bytes() {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash.max(1)
}

/// Sent to `nexus-instance-manager-setup` in [`SetupJob`](crate::roblox::SetupJob).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RobloxFiles {
    /// Values in `%LOCALAPPDATA%\Roblox\GlobalBasicSettings_13.xml`.
    pub basic_settings: Vec<BasicSetting>,
    /// FastFlag name to JSON value text, merged into `ClientAppSettings.json`.
    pub fast_flags: BTreeMap<String, String>,
    pub fast_flags_in: FlagsFolder,
    /// Name to JSON value text, merged into Corestrap's `Settings.json`.
    pub corestrap_settings: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlagsFolder {
    /// `%LOCALAPPDATA%\Corestrap\Modifications\ClientSettings`, which Corestrap
    /// copies into each Roblox version it starts.
    Corestrap,
    /// `ClientSettings` in each `%LOCALAPPDATA%\Roblox\Versions\*` with a
    /// `RobloxPlayerBeta.exe`; a Roblox update needs them written again.
    RobloxVersions,
}

/// One `<kind name="name">value</kind>` property of `UserGameSettings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BasicSetting {
    pub kind: String,
    pub name: String,
    pub value: String,
}

impl BasicSetting {
    fn new(kind: &str, name: &str, value: String) -> Self {
        Self {
            kind: kind.into(),
            name: name.into(),
            value,
        }
    }
}

/// `GlobalBasicSettings_13.xml` with `settings` in place: each property's value
/// replaced, or the property added to `UserGameSettings`. Without a file yet,
/// one holding only `settings`, which Roblox fills in with its defaults.
pub fn patch_basic_settings(
    existing: Option<&str>,
    settings: &[BasicSetting],
) -> Result<String, String> {
    let mut text = match existing {
        Some(text) if !text.trim().is_empty() => text.to_owned(),
        _ => EMPTY_BASIC_SETTINGS.to_owned(),
    };
    for setting in settings {
        let open = format!("<{} name=\"{}\">", setting.kind, setting.name);
        let close = format!("</{}>", setting.kind);
        let line = format!("{open}{}{close}", setting.value);
        if let Some(start) = text.find(&open) {
            let end = text[start..]
                .find(&close)
                .ok_or_else(|| format!("{} has no end in the settings file", setting.name))?;
            text.replace_range(start..start + end + close.len(), &line);
        } else {
            let at = properties_end(&text)
                .ok_or("the settings file has no UserGameSettings properties")?;
            text.insert_str(at, &format!("\t{line}\n\t\t"));
        }
    }
    Ok(text)
}

/// Where the `UserGameSettings` item's `</Properties>` starts.
fn properties_end(text: &str) -> Option<usize> {
    let item = text.find("class=\"UserGameSettings\"")?;
    text[item..].find("</Properties>").map(|i| item + i)
}

const EMPTY_BASIC_SETTINGS: &str = "<roblox xmlns:xmime=\"http://www.w3.org/2005/05/xmlmime\" xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\" xsi:noNamespaceSchemaLocation=\"http://www.roblox.com/roblox.xsd\" version=\"4\">\n\t<External>null</External>\n\t<External>nil</External>\n\t<Item class=\"UserGameSettings\" referent=\"RBX00000000000000000000000000000000\">\n\t\t<Properties>\n\t\t</Properties>\n\t</Item>\n</roblox>\n";

/// A JSON object file with `values` (name to JSON value text) set, other
/// entries kept.
pub fn merge_json(
    existing: Option<&str>,
    values: &BTreeMap<String, String>,
) -> Result<String, String> {
    let mut object = match existing {
        Some(text) if !text.trim().is_empty() => {
            match serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')) {
                Ok(serde_json::Value::Object(map)) => map,
                Ok(_) => return Err("it is not a JSON object".into()),
                Err(e) => return Err(format!("it is not valid JSON: {e}")),
            }
        }
        _ => serde_json::Map::new(),
    };
    for (name, value) in values {
        let value: serde_json::Value =
            serde_json::from_str(value).map_err(|e| format!("{name}: {e}"))?;
        object.insert(name.clone(), value);
    }
    serde_json::to_string_pretty(&serde_json::Value::Object(object)).map_err(|e| e.to_string())
}

/// Windows programs ended in instance sessions while `[tuning] windows` is on.
/// Each one takes memory, also on the graphics card, that Roblox can use. These
/// stay ended once stopped (or come back rarely); the Start menu and Search are
/// left alone because Explorer starts them again at once. OneDrive is here as
/// well as in [`WINDOWS_USER_SETTINGS`] because it can put its startup entry back.
pub const SESSION_PROGRAMS_TO_END: &[&str] = &[
    "PhoneExperienceHost.exe",
    "CrossDeviceResume.exe",
    "Widgets.exe",
    "TabTip.exe",
    "OneDrive.exe",
    "OneDriveLauncher.exe",
    "OneDriveSetup.exe",
    "OneDrive.Sync.Service.exe",
];

/// A value written under an instance account's `HKEY_USERS\<SID>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserValue {
    Dword(&'static str, &'static str, u32),
    Text(&'static str, &'static str, &'static str),
    Binary(&'static str, &'static str, &'static [u8]),
    /// Removed if present.
    Delete(&'static str, &'static str),
}

const ADVANCED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced";
const DESKTOP: &str = r"Control Panel\Desktop";
const CDM: &str = r"Software\Microsoft\Windows\CurrentVersion\ContentDeliveryManager";
const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const STARTUP_APPROVED: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// Startup turned off under [`STARTUP_APPROVED`], as Task Manager writes it: an
/// odd first byte, then when it was turned off (left at zero).
const STARTUP_OFF: &[u8] = &[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
const SEARCH: &str = r"Software\Microsoft\Windows\CurrentVersion\Search";
const SEARCH_SETTINGS: &str = r"Software\Microsoft\Windows\CurrentVersion\SearchSettings";
const POLICY_EXPLORER: &str = r"Software\Policies\Microsoft\Windows\Explorer";

/// The Windows settings for an instance account, applied before its first
/// sign-in where possible. Each is what the Settings app or a user Group Policy
/// would write.
pub const WINDOWS_USER_SETTINGS: &[UserValue] = {
    use UserValue::{Binary, Delete, Dword, Text};
    &[
        // Black desktop, no icons (item 4).
        Text(DESKTOP, "Wallpaper", ""),
        Text(r"Control Panel\Colors", "Background", "0 0 0"),
        Dword(ADVANCED, "HideIcons", 1),
        // Visual effects: "Adjust for best performance" (item 4).
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\VisualEffects",
            "VisualFXSetting",
            2,
        ),
        Binary(
            DESKTOP,
            "UserPreferencesMask",
            &[0x90, 0x12, 0x03, 0x80, 0x10, 0x00, 0x00, 0x00],
        ),
        Text(DESKTOP, "DragFullWindows", "0"),
        Text(DESKTOP, "MenuShowDelay", "0"),
        Text(r"Control Panel\Desktop\WindowMetrics", "MinAnimate", "0"),
        Dword(ADVANCED, "TaskbarAnimations", 0),
        Dword(ADVANCED, "ListviewAlphaSelect", 0),
        Dword(ADVANCED, "ListviewShadow", 0),
        Dword(r"Software\Microsoft\Windows\DWM", "EnableAeroPeek", 0),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize",
            "EnableTransparency",
            0,
        ),
        // Per-session background load (item 3).
        Delete(RUN, "OneDriveSetup"),
        Delete(RUN, "OneDrive"),
        // OneDrive adds its entry again when it runs; Explorer then skips it.
        Binary(STARTUP_APPROVED, "OneDriveSetup", STARTUP_OFF),
        Binary(STARTUP_APPROVED, "OneDrive", STARTUP_OFF),
        Delete(RUN, "com.squirrel.Teams.Teams"),
        Dword(ADVANCED, "TaskbarDa", 0),
        Dword(ADVANCED, "ShowCopilotButton", 0),
        Dword(
            r"Software\Policies\Microsoft\Windows\WindowsCopilot",
            "TurnOffWindowsCopilot",
            1,
        ),
        Dword(SEARCH, "SearchboxTaskbarMode", 0),
        Dword(CDM, "ContentDeliveryAllowed", 0),
        Dword(CDM, "OemPreInstalledAppsEnabled", 0),
        Dword(CDM, "PreInstalledAppsEnabled", 0),
        Dword(CDM, "PreInstalledAppsEverEnabled", 0),
        Dword(CDM, "SilentInstalledAppsEnabled", 0),
        Dword(CDM, "SystemPaneSuggestionsEnabled", 0),
        Dword(CDM, "SoftLandingEnabled", 0),
        Dword(CDM, "RotatingLockScreenEnabled", 0),
        Dword(CDM, "RotatingLockScreenOverlayEnabled", 0),
        Dword(CDM, "SubscribedContent-310093Enabled", 0),
        Dword(CDM, "SubscribedContent-338387Enabled", 0),
        Dword(CDM, "SubscribedContent-338388Enabled", 0),
        Dword(CDM, "SubscribedContent-338389Enabled", 0),
        Dword(CDM, "SubscribedContent-353694Enabled", 0),
        Dword(CDM, "SubscribedContent-353696Enabled", 0),
        Dword(CDM, "SubscribedContent-353698Enabled", 0),
        Dword(
            r"Software\Policies\Microsoft\Windows\CloudContent",
            "DisableWindowsSpotlightFeatures",
            1,
        ),
        Dword(
            r"Software\Policies\Microsoft\Windows\CloudContent",
            "DisableTailoredExperiencesWithDiagnosticData",
            1,
        ),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications",
            "GlobalUserDisabled",
            1,
        ),
        Dword(SEARCH, "BackgroundAppGlobalToggle", 0),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\UserProfileEngagement",
            "ScoobeSystemSettingEnabled",
            0,
        ),
        Dword(
            r"Software\Policies\Microsoft\Edge",
            "StartupBoostEnabled",
            0,
        ),
        Dword(
            r"Software\Policies\Microsoft\Edge",
            "BackgroundModeEnabled",
            0,
        ),
        Dword(
            r"Software\Policies\Microsoft\Edge",
            "HideFirstRunExperience",
            1,
        ),
        // Notifications (item 5).
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\PushNotifications",
            "ToastEnabled",
            0,
        ),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\Notifications\Settings",
            "NOC_GLOBAL_SETTING_TOASTS_ENABLED",
            0,
        ),
        Dword(
            r"Software\Policies\Microsoft\Windows\CurrentVersion\PushNotifications",
            "NoToastApplicationNotification",
            1,
        ),
        // Game Bar and Game DVR; Game Mode is left alone (item 6).
        Dword(r"System\GameConfigStore", "GameDVR_Enabled", 0),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\GameDVR",
            "AppCaptureEnabled",
            0,
        ),
        Dword(
            r"Software\Microsoft\GameBar",
            "UseNexusForGameBarEnabled",
            0,
        ),
        Dword(r"Software\Microsoft\GameBar", "ShowStartupPanel", 0),
        // Search: no web results or history (item 10).
        Dword(SEARCH, "BingSearchEnabled", 0),
        Dword(SEARCH_SETTINGS, "IsDynamicSearchBoxEnabled", 0),
        Dword(SEARCH_SETTINGS, "IsDeviceSearchHistoryEnabled", 0),
        Dword(SEARCH_SETTINGS, "IsMSACloudSearchEnabled", 0),
        Dword(SEARCH_SETTINGS, "IsAADCloudSearchEnabled", 0),
        Dword(POLICY_EXPLORER, "DisableSearchBoxSuggestions", 1),
        // Privacy: no "Choose privacy settings" screen at first sign-in, and
        // every choice it offers for the account answered no.
        Dword(
            r"Software\Policies\Microsoft\Windows\OOBE",
            "DisablePrivacyExperience",
            1,
        ),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\AdvertisingInfo",
            "Enabled",
            0,
        ),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\Privacy",
            "TailoredExperiencesWithDiagnosticDataEnabled",
            0,
        ),
        Dword(
            r"Software\Microsoft\Speech_OneCore\Settings\OnlineSpeechPrivacy",
            "HasAccepted",
            0,
        ),
        Dword(
            r"Software\Microsoft\InputPersonalization",
            "RestrictImplicitInkCollection",
            1,
        ),
        Dword(
            r"Software\Microsoft\InputPersonalization",
            "RestrictImplicitTextCollection",
            1,
        ),
        Dword(
            r"Software\Microsoft\InputPersonalization\TrainedDataStore",
            "HarvestContacts",
            0,
        ),
        Dword(
            r"Software\Microsoft\Personalization\Settings",
            "AcceptedPrivacyPolicy",
            0,
        ),
        Dword(r"Software\Microsoft\Siuf\Rules", "NumberOfSIUFInPeriod", 0),
        Dword(
            r"Software\Microsoft\Windows\CurrentVersion\Explorer",
            "ShowRecommendations",
            0,
        ),
        Dword(ADVANCED, "Start_TrackProgs", 0),
        Dword(ADVANCED, "Start_TrackDocs", 0),
        Dword(ADVANCED, "Start_IrisRecommendations", 0),
        Text(
            r"Control Panel\International\User Profile",
            "HttpAcceptLanguageOptOut",
            "1",
        ),
        // App permissions in Settings > Privacy & security, all off. Screen
        // capture is left alone.
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\location",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\webcam",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\microphone",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\userNotificationListener",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\userAccountInformation",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\contacts",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\appointments",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\phoneCall",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\phoneCallHistory",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\email",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\userDataTasks",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\chat",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\radios",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\bluetoothSync",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\appDiagnostics",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\documentsLibrary",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\picturesLibrary",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\videosLibrary",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\broadFileSystemAccess",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\cellularData",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\gazeInput",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\activity",
            "Value",
            "Deny",
        ),
        Text(
            r"Software\Microsoft\Windows\CurrentVersion\CapabilityAccessManager\ConsentStore\humanPresence",
            "Value",
            "Deny",
        ),
    ]
};

/// Changes when [`WINDOWS_USER_SETTINGS`] does, so accounts tuned before get
/// the new list.
pub fn windows_fingerprint() -> u32 {
    fingerprint(&format!("{WINDOWS_USER_SETTINGS:?}"))
}

/// The Windows Search policy key whose values name paths not to index.
pub const NO_INDEX_KEY: &str =
    r"SOFTWARE\Policies\Microsoft\Windows\Windows Search\PreventIndexingCertainPaths";

/// The value under [`NO_INDEX_KEY`] that keeps `profile` out of the index.
pub fn no_index_entry(profile: &str) -> String {
    format!("file:///{}\\*", profile.trim_end_matches('\\'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> RobloxFiles {
        Tuning::default().roblox_files(CORESTRAP).unwrap()
    }

    #[test]
    fn writes_a_settings_file_when_there_is_none() {
        let text = patch_basic_settings(None, &files().basic_settings).unwrap();
        assert!(text.contains("<int name=\"FramerateCap\">60</int>"));
        assert!(text.contains("<token name=\"SavedQualityLevel\">1</token>"));
        assert!(text.contains("<float name=\"MasterVolume\">0</float>"));
        assert!(text.contains("<bool name=\"ReducedMotion\">true</bool>"));
        let at = |s: &str| text.find(s).unwrap();
        assert!(at("FramerateCap") < at("</Properties>"));
    }

    #[test]
    fn patches_an_existing_settings_file() {
        let existing = "<roblox version=\"4\">\n\t<Item class=\"UserGameSettings\" referent=\"RBXabc\">\n\t\t<Properties>\n\t\t\t<int name=\"FramerateCap\">-1</int>\n\t\t\t<string name=\"Other\">kept</string>\n\t\t</Properties>\n\t</Item>\n</roblox>\n";
        let text = patch_basic_settings(Some(existing), &files().basic_settings).unwrap();
        assert!(text.contains("<int name=\"FramerateCap\">60</int>"));
        assert!(!text.contains(">-1<"));
        assert!(text.contains("<string name=\"Other\">kept</string>"));
        assert!(text.contains("referent=\"RBXabc\""));
        assert_eq!(text.matches("FramerateCap").count(), 1);
        // Patching again changes nothing.
        assert_eq!(
            patch_basic_settings(Some(&text), &files().basic_settings).unwrap(),
            text
        );
    }

    #[test]
    fn refuses_a_settings_file_it_does_not_understand() {
        assert!(patch_basic_settings(Some("garbage"), &files().basic_settings).is_err());
    }

    #[test]
    fn merges_json_keeping_other_entries() {
        let flags = files().fast_flags;
        let text = merge_json(
            Some("{\"Mine\": \"x\", \"DFIntTextureQualityOverride\": 3}"),
            &flags,
        )
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["Mine"], "x");
        assert_eq!(value["DFIntTextureQualityOverride"], 1);
        assert_eq!(value["DFFlagDebugPauseVoxelizer"], true);
        assert!(merge_json(Some("[1]"), &flags).is_err());
        assert!(merge_json(Some("\u{feff}{}"), &flags).is_ok());
        assert!(merge_json(None, &flags).is_ok());
    }

    #[test]
    fn corestrap_settings_only_for_corestrap() {
        let tuning = Tuning::default();
        assert_eq!(files().fast_flags_in, FlagsFolder::Corestrap);
        assert!(files().corestrap_settings.unwrap()["CheckForUpdates"] == "false");
        let roblox = tuning.roblox_files("roblox").unwrap();
        assert_eq!(roblox.fast_flags_in, FlagsFolder::RobloxVersions);
        assert!(roblox.corestrap_settings.is_none());
    }

    #[test]
    fn fingerprints_follow_the_settings() {
        let tuning = Tuning::default();
        let before = tuning.roblox_fingerprint(CORESTRAP);
        assert_ne!(before, 0);
        let capped = Tuning {
            framerate_cap: DEFAULT_ROBLOX_FPS + 30,
            ..Tuning::default()
        };
        assert_ne!(capped.roblox_fingerprint(CORESTRAP), before);
        let off = Tuning {
            roblox: false,
            ..Tuning::default()
        };
        assert_eq!(off.roblox_fingerprint(CORESTRAP), 0);
        assert_ne!(windows_fingerprint(), 0);
    }

    #[test]
    fn onedrive_stays_off() {
        for name in ["OneDrive", "OneDriveSetup"] {
            assert!(WINDOWS_USER_SETTINGS.contains(&UserValue::Delete(RUN, name)));
            assert!(WINDOWS_USER_SETTINGS.contains(&UserValue::Binary(
                STARTUP_APPROVED,
                name,
                STARTUP_OFF
            )));
            let program = format!("{name}.exe");
            assert!(SESSION_PROGRAMS_TO_END.contains(&program.as_str()));
        }
    }

    #[test]
    fn reads_from_toml() {
        let tuning: Tuning = toml::from_str(
            "framerate_cap = 60\n[fast_flags]\nFFlagDebugGraphicsPreferD3D11 = true\nDFIntTextureQualityOverride = 2\n",
        )
        .unwrap();
        assert_eq!(tuning.framerate_cap, 60);
        assert!(tuning.windows);
        assert_eq!(tuning.fast_flags.len(), 2);
        assert_eq!(
            tuning.fast_flags["DFIntTextureQualityOverride"],
            FlagValue::Int(2)
        );
        assert_eq!(tuning.corestrap, default_corestrap());
    }

    #[test]
    fn index_entries_name_the_profile() {
        assert_eq!(
            no_index_entry(r"C:\Users\nim-a\"),
            r"file:///C:\Users\nim-a\*"
        );
    }
}
