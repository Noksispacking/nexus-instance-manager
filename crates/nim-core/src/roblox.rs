//! Roblox sign-in per instance: the accounts NIM keeps, the launchers it installs,
//! how far each instance's setup has got, and what the service and `nexus-instance-manager-setup`
//! (running in an instance's session) say to each other.
//!
//! A `.ROBLOSECURITY` cookie is the whole account: it only ever travels as a
//! [`Secret`], whose `Debug` never shows it. The saved cookies stay in the
//! service; the one request that returns a cookie (`Request::BrowserSignIn`)
//! returns a separate session made for a browser.

use std::fmt;

use serde::{Deserialize, Serialize};

/// What the service says when Roblox refuses a sign-in; the manager watches for it
/// to take the page's cookies again.
pub const REFUSED: &str = "Roblox did not accept the sign-in";

/// Every `.ROBLOSECURITY` value starts with this warning.
pub const COOKIE_MARK: &str = "_|WARNING:-DO-NOT-SHARE-THIS.";
/// The cookie's name.
pub const COOKIE_NAME: &str = ".ROBLOSECURITY";
/// Where Roblox's sign-in page is.
pub const LOGIN_URL: &str = "https://www.roblox.com/login";
/// The cookies of this address include `.ROBLOSECURITY`.
pub const COOKIE_URL: &str = "https://www.roblox.com";

/// Text that must not show up in logs or `Debug` output.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    /// The text itself, for a field it is typed in.
    pub fn edit(&mut self) -> &mut String {
        &mut self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret({} chars)", self.0.len())
    }
}

impl Drop for Secret {
    /// Wipes the value before freeing it (copies made while the string grew
    /// are not reached).
    fn drop(&mut self) {
        zeroize::Zeroize::zeroize(&mut self.0);
    }
}

/// Whether `value` looks like a `.ROBLOSECURITY` value.
pub fn is_cookie(value: &str) -> bool {
    value.starts_with(COOKIE_MARK)
        && value.len() < 8 * 1024
        && value.bytes().all(|b| b.is_ascii_graphic())
}

/// A Roblox account NIM keeps the sign-in of.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RobloxUser {
    pub id: u64,
    /// The unique user name.
    pub name: String,
    pub display_name: String,
}

impl RobloxUser {
    /// "Display (@name)", or "@name" when they are the same.
    pub fn label(&self) -> String {
        if self.display_name.is_empty() || self.display_name == self.name {
            format!("@{}", self.name)
        } else {
            format!("{} (@{})", self.display_name, self.name)
        }
    }
}

/// Which Roblox account a new instance signs in with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SignIn {
    /// Just signed in on Roblox's page in the manager: the service checks the
    /// cookie with Roblox and keeps it. `alternatives` are other `.ROBLOSECURITY`
    /// values the page had (another domain), tried in turn if Roblox refuses it.
    New {
        cookie: Secret,
        #[serde(default)]
        alternatives: Vec<Secret>,
    },
    /// An account the service already keeps.
    Saved { user_id: u64 },
    /// No account: Roblox is installed and left signed out, for the person to sign
    /// in to inside the instance.
    Later,
}

/// A launcher the manager offers (`service.toml` lists them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LauncherInfo {
    pub id: String,
    pub name: String,
}

/// What the manager needs to offer the Add instance window.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RobloxOptions {
    pub launchers: Vec<LauncherInfo>,
    pub accounts: Vec<RobloxUser>,
    /// Whether the service has the layout of Roblox's saved sign-in
    /// (`nexus-instance-manager-service roblox-template`); without it, instances are installed but
    /// not signed in.
    pub template_ready: bool,
}

/// How far an instance's Roblox setup has got.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SetupState {
    /// Waiting for the instance's session to sign in.
    Waiting,
    Downloading,
    /// `nexus-instance-manager-setup` is running in the session.
    Installing,
    Ready,
    /// Installed, but Roblox is not signed in: the service has no template of
    /// Roblox's saved sign-in yet.
    NoTemplate,
    Failed {
        error: String,
    },
    /// The launcher's installer crashed, failed or never ended. The person tries
    /// again, uses Corestrap instead or leaves Roblox out.
    InstallerFailed {
        error: String,
        /// Whether Corestrap can be used instead.
        corestrap: bool,
    },
    /// The person left Roblox out: a plain Windows session until they set it up.
    Skipped,
}

impl SetupState {
    pub fn label(&self) -> String {
        match self {
            Self::Waiting => "waiting for the session".into(),
            Self::Downloading => "downloading…".into(),
            Self::Installing => "installing and signing in…".into(),
            Self::Ready => "ready".into(),
            Self::NoTemplate => "installed, not signed in".into(),
            Self::Failed { error } | Self::InstallerFailed { error, .. } => {
                format!("setup failed: {error}")
            }
            Self::Skipped => "Roblox not installed".into(),
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self, Self::Waiting | Self::Downloading | Self::Installing)
    }
}

/// An instance's Roblox account and setup, as the manager shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceRoblox {
    pub user: Option<RobloxUser>,
    pub launcher: String,
    pub setup: SetupState,
}

/// The layout of Roblox's saved sign-in (`RobloxCookies.dat`), learnt from an
/// instance where someone signed in by hand, with the cookie left out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookieTemplate {
    /// The file around the sealed data: JSON with the data in `field`, or the
    /// sealed data alone (`Raw`).
    pub outer: CookieOuter,
    /// Whether Roblox seals it for the whole machine instead of the account.
    #[serde(default)]
    pub local_machine: bool,
    /// The opened text, with [`TEMPLATE_COOKIE`] where the cookie goes.
    pub inner: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CookieOuter {
    Json {
        json: serde_json::Value,
        field: String,
    },
    Raw(RawMarker),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RawMarker {
    Raw,
}

/// Stands for the cookie in a template's text.
pub const TEMPLATE_COOKIE: &str = "{{ROBLOSECURITY}}";
/// Stands for the sealed data in a template's JSON layout.
pub const TEMPLATE_DATA: &str = "{{DATA}}";
/// Stands for the cookie's expiry (Unix seconds, a year from when it is written).
pub const TEMPLATE_EXPIRES: &str = "{{EXPIRES}}";

impl CookieTemplate {
    /// The layout Roblox uses for `RobloxCookies.dat`: JSON whose `CookiesData` is
    /// the base64 of the text sealed with DPAPI for the account (no entropy), and
    /// the text is a libcurl (Netscape) cookie file. A template put in place with
    /// `nexus-instance-manager-service roblox-template` replaces it.
    pub fn built_in() -> Self {
        Self {
            outer: CookieOuter::Json {
                json: serde_json::json!({ "CookiesVersion": "1", "CookiesData": TEMPLATE_DATA }),
                field: "CookiesData".into(),
            },
            local_machine: false,
            inner: format!(
                "# Netscape HTTP Cookie File\n\
                 # https://curl.se/docs/http-cookies.html\n\
                 # This file was generated by libcurl! Edit at your own risk.\n\
                 \n\
                 #HttpOnly_.roblox.com\tTRUE\t/\tTRUE\t{TEMPLATE_EXPIRES}\t{COOKIE_NAME}\t{TEMPLATE_COOKIE}\n"
            ),
        }
    }

    /// Reads a template and checks it holds no cookie and one place for it.
    pub fn parse(text: &str) -> Result<Self, String> {
        let template: Self =
            serde_json::from_str(text).map_err(|e| format!("not a sign-in template: {e}"))?;
        if template.inner.contains(COOKIE_MARK) {
            return Err("the template contains a cookie: make it without one".into());
        }
        if template.inner.matches(TEMPLATE_COOKIE).count() != 1 {
            return Err(format!(
                "the template must have exactly one {TEMPLATE_COOKIE}"
            ));
        }
        if let CookieOuter::Json { json, field } = &template.outer
            && json.get(field).and_then(|v| v.as_str()) != Some(TEMPLATE_DATA)
        {
            return Err(format!(
                "the template's field {field} must be {TEMPLATE_DATA}"
            ));
        }
        Ok(template)
    }

    /// The text to seal, with `cookie` in place.
    pub fn fill(&self, cookie: &Secret) -> Secret {
        let expires = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
            + 365 * 24 * 60 * 60;
        Secret::new(
            self.inner
                .replace(TEMPLATE_EXPIRES, &expires.to_string())
                .replace(TEMPLATE_COOKIE, cookie.expose()),
        )
    }
}

/// The pipe the service makes for one run of `nexus-instance-manager-setup` in an instance's session.
pub fn setup_pipe_name(instance: &str, run: u64) -> String {
    format!(r"\\.\pipe\nim-setup-{instance}-{run}")
}

/// From the service to `nexus-instance-manager-setup`, once, after it connects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetupJob {
    /// Roblox's saved sign-in to write first, so Roblox finds it signed in when
    /// the launcher starts it; `None` without a template.
    pub sign_in: Option<SignInFile>,
    /// The launcher's installer, which the instance's account can read, and its
    /// arguments; `None` when it is installed already.
    pub install: Option<Install>,
    /// Roblox's and the launcher's settings files to write after installing;
    /// `None` when tuning is off or done already.
    #[serde(default)]
    pub tune: Option<crate::tuning::RobloxFiles>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Install {
    pub installer: String,
    pub args: Vec<String>,
    /// Files under `%LOCALAPPDATA%` that must exist afterwards (`*` matches one
    /// folder name), so an installer that exits early is caught.
    #[serde(default)]
    pub installed: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInFile {
    /// The text to seal for the account, cookie included.
    pub inner: Secret,
    pub outer: CookieOuter,
    pub local_machine: bool,
}

/// From `nexus-instance-manager-setup`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromSetup {
    Progress {
        step: String,
    },
    Done,
    Failed {
        error: String,
    },
    /// The installer ran and did not succeed. `code` is its exit code, when it ended.
    InstallerFailed {
        code: Option<u32>,
    },
}

/// The id of the launcher that can stand in for one whose installer fails.
pub const CORESTRAP: &str = "corestrap";

/// Whether an exit code is Windows ending a program that crashed: an NTSTATUS error,
/// such as 0xC0000409 (`STATUS_STACK_BUFFER_OVERRUN`, a program's own emergency stop).
pub fn is_crash(code: u32) -> bool {
    (0xC000_0000..0xD000_0000).contains(&code)
}

/// What the person reads when the installer failed; `module` is the file it crashed
/// in, when Windows noted it.
pub fn installer_error(code: Option<u32>, module: Option<&str>) -> String {
    match code {
        Some(code) if is_crash(code) => {
            let place = module.map_or_else(String::new, |m| format!(" in {m}"));
            format!("the installer crashed{place} (0x{code:08X})")
        }
        Some(code) => format!("the installer ended with exit code {code}"),
        None => format!(
            "the installer was still running after {} minutes",
            INSTALL_TIMEOUT_SECS / 60
        ),
    }
}

/// The file `program` crashed in, from the newest matching "Application Error" event in
/// `xml` (`wevtutil qe Application /f:xml`). The event's data are, in order: program,
/// its version and time, module, its version and time, exception code, …
pub fn crash_module(xml: &str, program: &str) -> Option<String> {
    xml.split("<Event ").skip(1).find_map(|event| {
        let data: Vec<&str> = event
            .split("<Data")
            .skip(1)
            .filter_map(|part| part.split_once('>')?.1.split_once("</Data>").map(|d| d.0))
            .collect();
        let module = data.get(3)?.trim();
        (data.first()?.trim().eq_ignore_ascii_case(program) && !module.is_empty())
            .then(|| crate::untrusted::log_text(module))
    })
}

/// What the service makes of one message from `nexus-instance-manager-setup`.
#[derive(Debug, PartialEq, Eq)]
pub enum SetupStep {
    /// A step to log, already bounded (`untrusted::log_text`), with the count
    /// of steps left out before it; `None`: too many, not logged.
    Progress(Option<(String, u32)>),
    Done,
    /// The run failed: the helper's error, bounded.
    Failed(String),
    /// The installer did, with this exit code.
    InstallerFailed(Option<u32>),
}

/// One setup run as the service sees it. `nexus-instance-manager-setup` runs as the instance's
/// user, so any process of that user may be the one talking: what it says is
/// only logged, bounded and rate-limited. No sign-in comes this way: new
/// Roblox sign-ins happen in the manager's setup wizard and Add instance window
/// (`SignIn::New`), never inside the instance.
#[derive(Debug)]
pub struct SetupConversation {
    progress: crate::untrusted::RateLimit,
}

impl Default for SetupConversation {
    fn default() -> Self {
        Self::new()
    }
}

impl SetupConversation {
    pub fn new() -> Self {
        Self {
            progress: crate::untrusted::RateLimit::new(30, std::time::Duration::from_secs(60)),
        }
    }

    /// `message`, received at `now`.
    pub fn receive(&mut self, message: FromSetup, now: std::time::Instant) -> SetupStep {
        use crate::untrusted::log_text;
        match message {
            FromSetup::Progress { step } => SetupStep::Progress(
                self.progress
                    .allow(now)
                    .map(|left_out| (log_text(&step), left_out)),
            ),
            FromSetup::Done => SetupStep::Done,
            FromSetup::Failed { error } => SetupStep::Failed(log_text(&error)),
            FromSetup::InstallerFailed { code } => SetupStep::InstallerFailed(code),
        }
    }
}

/// The installer runs at most this long.
pub const INSTALL_TIMEOUT_SECS: u64 = 15 * 60;

/// `nexus-instance-manager-setup`'s error when Roblox is open in the session: Roblox saves its
/// settings file as it closes, over what was written, so the service tries
/// again later.
pub const ROBLOX_OPEN: &str =
    "Roblox is open in the session; its settings are written once it is closed";

/// The most characters a private server link can have. Shared links have about
/// 100; one with a game's name in it can have several hundred.
pub const MAX_LINK_CHARS: usize = 2048;

/// The `roblox://` deep link that joins the private server `link` points to, for
/// the instance's session to open. Takes a server's web link, as Roblox shares
/// it (`https://www.roblox.com/share?code=…&type=Server`, or
/// `https://www.roblox.com/games/<place>/…?privateServerLinkCode=…`), or a
/// `roblox://` deep link as it is.
pub fn server_deep_link(link: &str) -> Result<String, String> {
    let link = link.trim();
    if link.is_empty() {
        return Err("no link".into());
    }
    let lower = link.to_ascii_lowercase();
    if lower.starts_with("roblox://") {
        // Opened as it is, so it must not carry anything a command line would read.
        if link.len() > MAX_LINK_CHARS || !link.chars().all(|c| c.is_ascii_graphic() && c != '"') {
            return Err("that roblox:// link has characters a deep link cannot have".into());
        }
        return Ok(link.to_string());
    }
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .map(|r| &link[link.len() - r.len()..])
        .ok_or("not a Roblox link: it should start with https://www.roblox.com/")?;
    let (host, path_and_query) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
    let host = host.to_ascii_lowercase();
    if !matches!(
        host.as_str(),
        "www.roblox.com" | "roblox.com" | "web.roblox.com" | "m.roblox.com"
    ) {
        return Err(format!("not a Roblox link ({host})"));
    }
    let path_and_query = path_and_query.split('#').next().unwrap_or_default();
    let (path, query) = path_and_query
        .split_once('?')
        .unwrap_or((path_and_query, ""));
    let param = |key: &str| {
        query.split('&').find_map(|pair| {
            let (k, v) = pair.split_once('=')?;
            k.eq_ignore_ascii_case(key).then_some(v)
        })
    };
    let code = |value: Option<&str>, what: &str| -> Result<String, String> {
        let value = value.ok_or_else(|| format!("the link has no {what}"))?;
        if value.is_empty()
            || value.len() > 200
            || !value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            return Err(format!("the link's {what} is not valid"));
        }
        Ok(value.to_string())
    };
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [share, ..] if share.eq_ignore_ascii_case("share") => {
            if let Some(kind) = param("type")
                && !kind.eq_ignore_ascii_case("server")
            {
                return Err(format!(
                    "that share link is for a {kind}, not a private server"
                ));
            }
            let code = code(param("code"), "share code")?;
            Ok(format!(
                "roblox://navigation/share_links?code={code}&type=Server"
            ))
        }
        [games, place, ..] if games.eq_ignore_ascii_case("games") => {
            if place.is_empty() || !place.chars().all(|c| c.is_ascii_digit()) {
                return Err("the link has no game id".into());
            }
            let code = code(
                param("privateServerLinkCode"),
                "private server code (privateServerLinkCode)",
            )?;
            Ok(format!("roblox://placeId={place}&linkCode={code}"))
        }
        _ => Err(
            "not a private server link: copy it from the server's Share or Copy link button".into(),
        ),
    }
}

/// The page of the private server `link` points to, for a browser to open. Takes
/// what [`server_deep_link`] takes; a `roblox://` link must name a server.
pub fn server_web_link(link: &str) -> Result<String, String> {
    let deep = server_deep_link(link)?;
    let link = link.trim();
    if !link.to_ascii_lowercase().starts_with("roblox://") {
        // Checked above: Roblox's own site, with a path.
        let rest = link.split_once("://").map_or(link, |(_, rest)| rest);
        let path = rest.split('#').next().unwrap_or_default();
        let path = path.find('/').map_or("", |at| &path[at..]);
        return Ok(format!("https://www.roblox.com{path}"));
    }
    let param = |key: &str| {
        deep["roblox://".len()..]
            .split(['?', '&'])
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| k.trim_start_matches('/').eq_ignore_ascii_case(key))
            .map(|(_, v)| v)
            .filter(|v| {
                !v.is_empty()
                    && v.chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
    };
    if let (Some(place), Some(code)) = (param("placeId"), param("linkCode")) {
        return Ok(format!(
            "https://www.roblox.com/games/{place}?privateServerLinkCode={code}"
        ));
    }
    match (param("code"), param("type")) {
        (Some(code), Some(kind)) if kind.eq_ignore_ascii_case("server") => Ok(format!(
            "https://www.roblox.com/share?code={code}&type=Server"
        )),
        _ => Err(
            "that link only works in an instance: paste the server's web link \
             (https://www.roblox.com/…) instead"
                .into(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn an_installer_crash_is_told_from_a_failure() {
        assert_eq!(
            installer_error(Some(0xC000_0409), Some("ucrtbase.dll")),
            "the installer crashed in ucrtbase.dll (0xC0000409)"
        );
        assert_eq!(
            installer_error(Some(0xC000_0005), None),
            "the installer crashed (0xC0000005)"
        );
        assert_eq!(
            installer_error(Some(1), None),
            "the installer ended with exit code 1"
        );
        assert!(installer_error(None, None).contains("still running after 15 minutes"));
    }

    #[test]
    fn the_crashed_module_is_read_from_windows_events() {
        let event = |program: &str, module: &str| {
            format!(
                "<Event xmlns='http://schemas.microsoft.com/win/2004/08/events/event'><System>\
                 <Provider Name='Application Error'/><EventID>1000</EventID></System><EventData>\
                 <Data Name='AppName'>{program}</Data><Data Name='AppVersion'>1.0.0.0</Data>\
                 <Data Name='AppTimeStamp'>65000000</Data><Data Name='ModuleName'>{module}</Data>\
                 <Data Name='ExceptionCode'>c0000409</Data></EventData></Event>"
            )
        };
        let xml = event("other.exe", "a.dll")
            + &event("RobloxPlayerInstaller.exe", "ucrtbase.dll")
            + &event("RobloxPlayerInstaller.exe", "older.dll");
        assert_eq!(
            crash_module(&xml, "robloxplayerinstaller.exe").as_deref(),
            Some("ucrtbase.dll")
        );
        // Windows 10 names none of the data.
        let plain = xml
            .replace(" Name='AppName'", "")
            .replace(" Name='ModuleName'", "");
        assert_eq!(crash_module(&plain, "other.exe").as_deref(), Some("a.dll"));
        assert_eq!(crash_module(&xml, "missing.exe"), None);
        assert_eq!(crash_module("", "other.exe"), None);
        assert_eq!(crash_module("<Event ><Data>", "other.exe"), None);
    }

    #[test]
    fn server_pages() {
        for (link, page) in [
            (
                " http://roblox.com/games/920587237/Adopt-Me?privateServerLinkCode=01_a#x ",
                "https://www.roblox.com/games/920587237/Adopt-Me?privateServerLinkCode=01_a",
            ),
            (
                "https://www.roblox.com/share?code=ab12&type=Server",
                "https://www.roblox.com/share?code=ab12&type=Server",
            ),
            (
                "roblox://placeId=12&linkCode=34",
                "https://www.roblox.com/games/12?privateServerLinkCode=34",
            ),
            (
                "roblox://navigation/share_links?code=ab12&type=Server",
                "https://www.roblox.com/share?code=ab12&type=Server",
            ),
        ] {
            assert_eq!(server_web_link(link).as_deref(), Ok(page));
        }
        // No server in it, or not Roblox's.
        assert!(server_web_link("roblox://placeId=12").is_err());
        assert!(server_web_link("roblox://placeId=12&linkCode=3/4").is_err());
        assert!(server_web_link("https://www.roblox.com@evil.example/games/1/a").is_err());
        assert!(server_web_link("https://evil.example/share?code=a&type=Server").is_err());
    }

    #[test]
    fn a_sign_in_from_the_instance_is_not_part_of_the_protocol() {
        // The setup program runs as the instance's user: whatever that user runs could
        // write to the pipe. A sign-in message must not even parse.
        let message = format!(r#"{{"type":"signed_in","cookies":["{COOKIE_MARK}abc"]}}"#);
        assert!(serde_json::from_str::<FromSetup>(&message).is_err());
        assert!(serde_json::from_str::<FromSetup>(r#"{"type":"sign_in_shown"}"#).is_err());
        assert!(serde_json::from_str::<FromSetup>(r#"{"type":"done"}"#).is_ok());
    }

    #[test]
    fn progress_and_errors_are_bounded_and_rate_limited() {
        let now = Instant::now();
        let mut run = SetupConversation::new();
        let long = "y".repeat(5000);
        let SetupStep::Progress(Some((step, 0))) =
            run.receive(FromSetup::Progress { step: long.clone() }, now)
        else {
            panic!("the first step is logged");
        };
        assert!(step.chars().count() <= crate::untrusted::MAX_TEXT_CHARS + 1);
        let logged = (0..1000)
            .filter(|_| {
                matches!(
                    run.receive(FromSetup::Progress { step: "s".into() }, now),
                    SetupStep::Progress(Some(_))
                )
            })
            .count();
        assert!(logged < 100, "{logged} steps logged in one go");
        let SetupStep::Failed(error) = run.receive(FromSetup::Failed { error: long }, now) else {
            panic!("a failure");
        };
        assert!(error.chars().count() <= crate::untrusted::MAX_TEXT_CHARS + 1);
    }

    #[test]
    fn secrets_stay_out_of_debug() {
        let secret = Secret::new(format!("{COOKIE_MARK}abc"));
        let shown = format!(
            "{:?}",
            SignIn::New {
                cookie: secret.clone(),
                alternatives: vec![secret],
            }
        );
        assert!(!shown.contains("WARNING"));
        assert!(shown.contains("chars"));
    }

    #[test]
    fn cookies_are_recognised() {
        assert!(is_cookie(&format!("{COOKIE_MARK}|_ABCDEF0123")));
        assert!(!is_cookie("abc"));
        assert!(!is_cookie(&format!("{COOKIE_MARK} spaced")));
    }

    #[test]
    fn templates_are_checked_and_filled() {
        let text = serde_json::json!({
            "from_account": "nim-a",
            "outer": { "json": { "CookiesVersion": "1", "CookiesData": TEMPLATE_DATA }, "field": "CookiesData" },
            "local_machine": false,
            "inner": format!("a\t{COOKIE_NAME}\t{TEMPLATE_COOKIE}\nb"),
        })
        .to_string();
        let template = CookieTemplate::parse(&text).unwrap();
        let filled = template.fill(&Secret::new(format!("{COOKIE_MARK}x")));
        assert_eq!(
            filled.expose(),
            format!("a\t{COOKIE_NAME}\t{COOKIE_MARK}x\nb")
        );

        let raw = serde_json::json!({ "outer": "raw", "inner": TEMPLATE_COOKIE }).to_string();
        assert!(matches!(
            CookieTemplate::parse(&raw).unwrap().outer,
            CookieOuter::Raw(RawMarker::Raw)
        ));

        let leaked = serde_json::json!({ "outer": "raw", "inner": format!("{COOKIE_MARK}x {TEMPLATE_COOKIE}") }).to_string();
        assert!(CookieTemplate::parse(&leaked).is_err());
        let none = serde_json::json!({ "outer": "raw", "inner": "x" }).to_string();
        assert!(CookieTemplate::parse(&none).is_err());
    }

    #[test]
    fn the_built_in_template_is_valid() {
        let template = CookieTemplate::built_in();
        let text = serde_json::to_string(&template).unwrap();
        assert_eq!(CookieTemplate::parse(&text).unwrap(), template);
        let filled = template.fill(&Secret::new(format!("{COOKIE_MARK}x")));
        let line = filled.expose().lines().last().unwrap().to_string();
        let fields: Vec<_> = line.split('\t').collect();
        assert_eq!(fields.len(), 7);
        assert_eq!(fields[0], "#HttpOnly_.roblox.com");
        assert!(fields[4].parse::<u64>().unwrap() > 1_700_000_000);
        assert_eq!(fields[5], COOKIE_NAME);
        assert_eq!(fields[6], format!("{COOKIE_MARK}x"));
    }

    #[test]
    fn labels() {
        let user = RobloxUser {
            id: 1,
            name: "bob".into(),
            display_name: "Bobby".into(),
        };
        assert_eq!(user.label(), "Bobby (@bob)");
        let same = RobloxUser {
            id: 1,
            name: "bob".into(),
            display_name: "bob".into(),
        };
        assert_eq!(same.label(), "@bob");
    }

    #[test]
    fn server_links() {
        assert_eq!(
            server_deep_link("https://www.roblox.com/share?code=abc123DEF&type=Server").unwrap(),
            "roblox://navigation/share_links?code=abc123DEF&type=Server"
        );
        assert_eq!(
            server_deep_link(
                " https://www.roblox.com/games/920587237/Adopt-Me?privateServerLinkCode=0123456789 "
            )
            .unwrap(),
            "roblox://placeId=920587237&linkCode=0123456789"
        );
        assert_eq!(
            server_deep_link("roblox://placeId=1&linkCode=2").unwrap(),
            "roblox://placeId=1&linkCode=2"
        );
        assert!(server_deep_link("roblox://placeId=1 & calc").is_err());
        assert!(server_deep_link("https://www.roblox.com/games/1/x").is_err());
        assert!(server_deep_link("https://www.roblox.com/share?code=x&type=Profile").is_err());
        assert!(server_deep_link("https://evil.example/share?code=x&type=Server").is_err());
        assert!(server_deep_link("https://www.roblox.com/share?code=a\"b&type=Server").is_err());
        assert!(server_deep_link("").is_err());
    }
}
