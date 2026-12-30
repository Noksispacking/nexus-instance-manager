//! Roblox sign-in per instance: the vault of Roblox sign-ins (sealed with DPAPI for
//! SYSTEM, like instance passwords), the launcher downloads, and the setup that
//! runs `nexus-instance-manager-setup` in a new instance's session to install the launcher and write
//! Roblox's saved sign-in.
//!
//! Saved cookies never leave the service except to `nexus-instance-manager-setup`, over a pipe only
//! the instance's account may open, and are never logged. A browser gets a
//! session of its own instead ([`Roblox::browser_session`]).

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::Duration;

use nim_core::protocol::{read_message, write_message};
use nim_core::roblox::{
    COOKIE_NAME, CORESTRAP, CookieTemplate, FromSetup, Install, LauncherInfo, REFUSED, ROBLOX_OPEN,
    RobloxUser, Secret, SetupConversation, SetupJob, SetupState, SetupStep, SignInFile,
    crash_module, installer_error, is_cookie, is_crash, setup_pipe_name,
};
use nim_core::security::{DOWNLOADS_FOLDER_SDDL, SECRETS_FOLDER_SDDL, pipe_sddl};
use nim_core::stop::StopFlag;
use nim_core::tuning::{RobloxFiles, Tuning};
use nim_store::LauncherConfig;
use nim_win::pipe::PipeServer;
use nim_win::security::SecurityDescriptor;
use nim_win::{accounts, launch, pipe};
use serde::Deserialize;
use tracing::{info, warn};

use crate::http;
use crate::instances::InstanceManager;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// The helper the service starts in a session, next to the service.
pub const SETUP_PROGRAM: &str = "nexus-instance-manager-setup.exe";
/// The layout of Roblox's saved sign-in, in the service's folder.
pub const TEMPLATE_FILE: &str = "roblox-template.json";
/// How often instances are checked for setup work.
const CHECK_EVERY: Duration = Duration::from_secs(3);
/// How long a started helper has to connect.
const CONNECT_WITHIN: Duration = Duration::from_secs(15);
/// The largest installer downloaded.
const MAX_DOWNLOAD: u64 = 400 * 1024 * 1024;
/// How long to wait before writing an instance's settings files again when
/// Roblox was open.
const ROBLOX_OPEN_RETRY: std::time::Duration = Duration::from_secs(60);

const AUTHENTICATED_URL: &str = "https://users.roblox.com/v1/users/authenticated";
/// Makes a one-time sign-in ticket from a signed-in cookie (what Roblox's site
/// does to start the player).
const TICKET_URL: &str = "https://auth.roblox.com/v1/authentication-ticket";
/// Turns a ticket into a new session: a new `.ROBLOSECURITY`.
const REDEEM_URL: &str = "https://auth.roblox.com/v1/authentication-ticket/redeem";
const ROBLOX_VERSION_URL: &str =
    "https://clientsettingscdn.roblox.com/v2/client-version/WindowsPlayer";

/// A setup state set outside any run.
const NO_RUN: u64 = 0;
/// The run of a state whose run no longer counts.
const ABANDONED: u64 = u64::MAX;

pub struct Roblox {
    vault: PathBuf,
    /// Each account's own key (`keys::roblox`).
    keys: crate::keys::Keys,
    downloads: PathBuf,
    template_path: PathBuf,
    launchers: Vec<LauncherConfig>,
    /// What instance accounts are tuned with (`[tuning]`); the frame cap
    /// changes from the Settings page.
    tuning: RwLock<Tuning>,
    http: ureq::Agent,
    /// Each instance's setup, while one runs or after it failed, with the run
    /// that set it ([`NO_RUN`]: none; [`ABANDONED`]: a run whose result no
    /// longer counts).
    states: Mutex<HashMap<String, (u64, SetupState)>>,
    /// Instances whose settings files wait for Roblox to close, and since when.
    deferred: Mutex<HashMap<String, std::time::Instant>>,
    /// One download at a time, so two new instances share one.
    downloading: Mutex<()>,
}

impl Roblox {
    pub fn open(
        data_dir: &Path,
        launchers: Vec<LauncherConfig>,
        tuning: Tuning,
    ) -> Result<Self, BoxError> {
        Self::open_in(data_dir, launchers, tuning, true)
    }

    /// For tests: its folders keep the access they inherit.
    #[cfg(test)]
    pub(crate) fn unsecured(data_dir: &Path, tuning: Tuning) -> Result<Self, BoxError> {
        Self::open_in(data_dir, nim_store::default_launchers(), tuning, false)
    }

    fn open_in(
        data_dir: &Path,
        launchers: Vec<LauncherConfig>,
        tuning: Tuning,
        secure: bool,
    ) -> Result<Self, BoxError> {
        let vault = data_dir.join("secrets").join("roblox");
        fs::create_dir_all(&vault)?;
        let downloads = data_dir.join("downloads");
        fs::create_dir_all(&downloads)?;
        let keys_dir = data_dir.join("secrets").join("keys");
        let keys = crate::keys::Keys::open(keys_dir.clone())?;
        if secure {
            SecurityDescriptor::from_sddl(SECRETS_FOLDER_SDDL)?.apply_to_path(&vault)?;
            SecurityDescriptor::from_sddl(SECRETS_FOLDER_SDDL)?.apply_to_path(&keys_dir)?;
            SecurityDescriptor::from_sddl(DOWNLOADS_FOLDER_SDDL)?.apply_to_path(&downloads)?;
        }
        Ok(Self {
            vault,
            keys,
            downloads,
            template_path: data_dir.join(TEMPLATE_FILE),
            launchers,
            tuning: RwLock::new(tuning),
            http: http::agent(),
            states: Mutex::default(),
            deferred: Mutex::default(),
            downloading: Mutex::default(),
        })
    }

    pub fn launchers(&self) -> Vec<LauncherInfo> {
        self.launchers
            .iter()
            .map(|l| LauncherInfo {
                id: l.id.clone(),
                name: l.name.clone(),
            })
            .collect()
    }

    pub fn tuning(&self) -> Tuning {
        self.tuning
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Roblox's frame cap from now on (already saved in `service.toml`). Its
    /// fingerprint changes, so every instance's settings are written again,
    /// each as soon as Roblox is closed there; none waits out an earlier
    /// "Roblox is open" retry delay.
    pub fn set_framerate_cap(&self, fps: u32) {
        self.tuning
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .framerate_cap = fps;
        self.deferred_lock().clear();
    }

    /// Lets `name`'s settings files be written at the next check, as Roblox was
    /// just closed there.
    pub fn undefer(&self, name: &str) {
        self.deferred_lock().remove(name);
    }

    pub fn launcher(&self, id: &str) -> Option<&LauncherConfig> {
        self.launchers.iter().find(|l| l.id == id)
    }

    /// The layout of Roblox's saved sign-in: the one `nexus-instance-manager-service roblox-template`
    /// put in place, or the built-in one. Read each time, so importing one needs
    /// no restart.
    pub fn template(&self) -> Result<Option<CookieTemplate>, String> {
        match fs::read_to_string(&self.template_path) {
            Ok(text) => CookieTemplate::parse(&text).map(Some),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Some(CookieTemplate::built_in())),
            Err(e) => Err(format!("{}: {e}", self.template_path.display())),
        }
    }

    pub fn template_ready(&self) -> bool {
        matches!(self.template(), Ok(Some(_)))
    }

    /// Asks Roblox whose `cookie` it is. Returns the account and the cookie to
    /// keep, which Roblox may have replaced (`Set-Cookie`).
    pub fn check(&self, cookie: &Secret) -> Result<(RobloxUser, Secret), String> {
        if !is_cookie(cookie.expose()) {
            return Err("that is not a Roblox sign-in cookie".into());
        }
        let header = Secret::new(format!("{COOKIE_NAME}={}", cookie.expose()));
        let mut response = self
            .http
            .get(AUTHENTICATED_URL)
            .header("Cookie", header.expose())
            .header("Accept", "application/json")
            .call()
            .map_err(|e| format!("cannot reach Roblox: {e}"))?;
        match response.status().as_u16() {
            200 => {}
            status @ (401 | 403) => {
                return Err(format!(
                    "{REFUSED} ({status}): it was signed out or has expired; sign in again"
                ));
            }
            code => return Err(format!("Roblox answered {code} when checking the sign-in")),
        }
        let rotated = response
            .headers()
            .get_all("set-cookie")
            .iter()
            .filter_map(|v| v.to_str().ok())
            .find_map(rotated_cookie);
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Authenticated {
            id: u64,
            name: String,
            display_name: String,
        }
        let user: Authenticated = response
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer from Roblox: {e}"))?;
        let user = RobloxUser {
            id: user.id,
            name: user.name,
            display_name: user.display_name,
        };
        let keep = rotated.unwrap_or_else(|| cookie.clone());
        Ok((user, keep))
    }

    /// [`check`](Self::check) for each cookie in turn: the first Roblox accepts.
    pub fn check_any<'a>(
        &self,
        cookies: impl IntoIterator<Item = &'a Secret>,
    ) -> Result<(RobloxUser, Secret), String> {
        let mut first_error = None;
        let mut tried = 0;
        for cookie in cookies {
            tried += 1;
            match self.check(cookie) {
                Ok(found) => {
                    if tried > 1 {
                        info!(
                            tried,
                            "Roblox accepted a later sign-in cookie from the page"
                        );
                    }
                    return Ok(found);
                }
                Err(e) => {
                    warn!(candidate = tried, "Roblox sign-in check failed: {e}");
                    first_error.get_or_insert(e);
                }
            }
        }
        Err(first_error.unwrap_or_else(|| "no sign-in cookie was given".into()))
    }

    fn vault_path(&self, user_id: u64) -> PathBuf {
        self.vault.join(format!("{user_id}.bin"))
    }

    /// Seals `cookie` for SYSTEM, with the account's own key, in the vault.
    pub fn keep(&self, user_id: u64, cookie: &Secret) -> Result<(), BoxError> {
        self.keys.write(
            &crate::keys::roblox(user_id),
            &self.vault_path(user_id),
            cookie.expose().as_bytes(),
        )
    }

    fn sealed_cookie(&self, user_id: u64) -> Result<Secret, String> {
        let path = self.vault_path(user_id);
        if !path.is_file() {
            return Err("there is no saved sign-in for this Roblox account".into());
        }
        let plain = self
            .keys
            .read(&crate::keys::roblox(user_id), &path)
            .map_err(|e| format!("cannot open the saved sign-in of this Roblox account: {e}"))?;
        crate::keys::into_text(plain)
            .map(|mut text| Secret::new(std::mem::take(&mut *text)))
            .ok_or_else(|| "the saved sign-in is damaged".into())
    }

    /// The account's cookie, checked with Roblox; a replacement Roblox sends is
    /// kept.
    pub fn fresh_cookie(&self, user_id: u64) -> Result<Secret, String> {
        let cookie = self.sealed_cookie(user_id)?;
        let (user, keep) = self.check(&cookie)?;
        if user.id != user_id {
            return Err("the saved sign-in belongs to another Roblox account".into());
        }
        if keep != cookie
            && let Err(e) = self.keep(user_id, &keep)
        {
            warn!("cannot keep Roblox's new sign-in cookie: {e}");
        }
        Ok(keep)
    }

    /// A new Roblox session for `user_id`, for a browser: a sign-in ticket made
    /// with the saved cookie, redeemed for a cookie of its own. Signing out in the
    /// browser ends only that session, and the saved cookie never leaves.
    pub fn browser_session(&self, user_id: u64) -> Result<Secret, String> {
        let cookie = self.fresh_cookie(user_id)?;
        let header = Secret::new(format!("{COOKIE_NAME}={}", cookie.expose()));
        let ask = |csrf: Option<&str>| {
            let mut request = self
                .http
                .post(TICKET_URL)
                .header("Cookie", header.expose())
                .header("Referer", "https://www.roblox.com/")
                .header("Origin", "https://www.roblox.com")
                .header("Content-Type", "application/json");
            if let Some(token) = csrf {
                request = request.header("X-CSRF-TOKEN", token);
            }
            request.send("{}")
        };
        let mut response = ask(None).map_err(|e| format!("cannot reach Roblox: {e}"))?;
        // The first answer is a 403 that carries the token to ask with.
        if response.status().as_u16() == 403
            && let Some(token) = csrf_token(&response)
        {
            response = ask(Some(&token)).map_err(|e| format!("cannot reach Roblox: {e}"))?;
        }
        let status = response.status().as_u16();
        if status != 200 {
            return Err(format!(
                "Roblox answered {status} when asked for a browser sign-in ticket"
            ));
        }
        if let Some(rotated) = set_cookie(&response)
            && rotated != cookie
            && let Err(e) = self.keep(user_id, &rotated)
        {
            warn!("cannot keep Roblox's new sign-in cookie: {e}");
        }
        let ticket = response
            .headers()
            .get("rbx-authentication-ticket")
            .and_then(|v| v.to_str().ok())
            .filter(|t| !t.is_empty())
            .map(|t| Secret::new(t.to_owned()))
            .ok_or("Roblox gave no sign-in ticket")?;
        let body =
            Secret::new(serde_json::json!({ "authenticationTicket": ticket.expose() }).to_string());
        let redeem = |csrf: Option<&str>| {
            let mut request = self
                .http
                .post(REDEEM_URL)
                .header("RBXAuthenticationNegotiation", "1")
                .header("Content-Type", "application/json")
                .header("Referer", "https://www.roblox.com/");
            if let Some(token) = csrf {
                request = request.header("X-CSRF-TOKEN", token);
            }
            request.send(body.expose())
        };
        let mut response = redeem(None).map_err(|e| format!("cannot reach Roblox: {e}"))?;
        if response.status().as_u16() == 403
            && set_cookie(&response).is_none()
            && let Some(token) = csrf_token(&response)
        {
            response = redeem(Some(&token)).map_err(|e| format!("cannot reach Roblox: {e}"))?;
        }
        let status = response.status().as_u16();
        let session = set_cookie(&response).ok_or_else(|| {
            format!("Roblox answered {status} and no sign-in when the ticket was redeemed")
        })?;
        if session == cookie {
            return Err("Roblox gave back the saved sign-in instead of a new one".into());
        }
        info!("browser sign-in made (a session of its own)");
        Ok(session)
    }

    pub fn state(&self, name: &str) -> Option<SetupState> {
        self.lock().get(name).map(|(_, state)| state.clone())
    }

    /// Sets `name`'s state outside any setup run.
    pub fn set_state(&self, name: &str, state: SetupState) {
        self.lock().insert(name.to_owned(), (NO_RUN, state));
    }

    /// Setup run `run` begins for `name`: only its own reports count from now.
    pub(crate) fn begin(&self, name: &str, run: u64, state: SetupState) {
        self.lock().insert(name.to_owned(), (run, state));
    }

    /// What setup run `run` reports for `name`: taken only while it is the
    /// instance's current run. A run given up on by [`Self::instance_started`]
    /// clears the state when it ends, so the next check sets the instance up
    /// afresh; any other stale report is dropped.
    pub(crate) fn report(&self, name: &str, run: u64, state: SetupState) {
        let mut states = self.lock();
        match states.get(name).map(|(current, _)| *current) {
            Some(current) if current == run => {
                states.insert(name.to_owned(), (run, state));
            }
            Some(ABANDONED) if !state.busy() => {
                states.remove(name);
            }
            _ => {}
        }
    }

    /// `name` was (re)started: a setup that failed is tried again, and one
    /// still running (its session is being replaced) no longer counts.
    pub fn instance_started(&self, name: &str) {
        let mut states = self.lock();
        match states.get_mut(name) {
            Some((_, SetupState::Failed { .. } | SetupState::InstallerFailed { .. })) => {
                states.remove(name);
            }
            Some((run, state)) if state.busy() && *run != NO_RUN => *run = ABANDONED,
            _ => {}
        }
    }

    pub fn clear_state(&self, name: &str) {
        self.lock().remove(name);
        self.deferred_lock().remove(name);
    }

    /// Whether `name`'s settings files wait for Roblox to close.
    pub fn deferred(&self, name: &str) -> bool {
        self.deferred_lock()
            .get(name)
            .is_some_and(|at| at.elapsed() < ROBLOX_OPEN_RETRY)
    }

    fn defer(&self, name: &str) {
        self.deferred_lock()
            .insert(name.to_owned(), std::time::Instant::now());
    }

    fn deferred_lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, std::time::Instant>> {
        self.deferred.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, (u64, SetupState)>> {
        self.states.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The launcher's installer, downloaded once per version into a folder every
    /// account can read: Roblox's current one, or a GitHub launcher's pinned
    /// release, which must match its pinned SHA-256.
    /// The installer for `launcher`: downloaded, or the copy from before if it
    /// still checks out. Roblox's own installer must carry a valid signature
    /// by Roblox Corporation; a launcher from GitHub must match its pin.
    pub fn installer(&self, launcher: &LauncherConfig) -> Result<PathBuf, String> {
        let path = self.fetch_installer(launcher)?;
        if launcher.github.is_empty() {
            check_roblox_signature(&path)?;
        }
        Ok(path)
    }

    fn fetch_installer(&self, launcher: &LauncherConfig) -> Result<PathBuf, String> {
        let _one = self.downloading.lock().unwrap_or_else(|e| e.into_inner());
        let found = if launcher.github.is_empty() {
            self.latest_roblox()?
        } else {
            let pin = pin(launcher)?;
            self.pinned_release(
                &launcher.github,
                &launcher.version,
                &launcher.asset_suffix,
                &pin,
            )?
        };
        let folder = self.downloads.join(&launcher.id).join(&found.version);
        let path = folder.join(&found.file);
        if fs::metadata(&path).is_ok_and(|m| found.size.is_none_or(|size| m.len() == size)) {
            match &found.sha256 {
                None => return Ok(path),
                // Checked before every use: the pin may have changed.
                Some(expected)
                    if http::sha256_file(&path).is_ok_and(|d| d.eq_ignore_ascii_case(expected)) =>
                {
                    return Ok(path);
                }
                Some(_) => {
                    warn!(
                        launcher = launcher.id,
                        path = %path.display(),
                        "the downloaded installer does not match its pinned checksum: downloading again"
                    );
                    let _ = fs::remove_file(&path);
                }
            }
        }
        fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
        info!(
            launcher = launcher.id,
            version = found.version,
            url = found.url,
            "downloading"
        );
        let part = path.with_extension("part");
        let digest = http::download(&self.http, &found.url, &part, MAX_DOWNLOAD)?;
        if let Some(expected) = &found.sha256
            && !expected.eq_ignore_ascii_case(&digest)
        {
            let _ = fs::remove_file(&part);
            return Err(format!(
                "{} has SHA-256 {digest}, not the pinned {expected}: refused",
                found.file
            ));
        }
        fs::rename(&part, &path).map_err(|e| e.to_string())?;
        info!(launcher = launcher.id, path = %path.display(), "downloaded");
        Ok(path)
    }

    /// Saves `url` to `path`; returns its SHA-256 in hex.
    /// Release `tag` of `repo`: its file ending in `suffix`, which must hash to
    /// `pin` (checked against GitHub's published digest now and the download
    /// later).
    fn pinned_release(
        &self,
        repo: &str,
        tag: &str,
        suffix: &str,
        pin: &str,
    ) -> Result<Found, String> {
        #[derive(Deserialize)]
        struct Release {
            tag_name: String,
            assets: Vec<Asset>,
        }
        #[derive(Deserialize)]
        struct Asset {
            name: String,
            browser_download_url: String,
            size: u64,
            #[serde(default)]
            digest: Option<String>,
        }
        let tag = safe_name(tag)?;
        let url = format!("https://api.github.com/repos/{repo}/releases/tags/{tag}");
        let mut response = self
            .http
            .get(&url)
            .header("Accept", "application/vnd.github+json")
            .call()
            .map_err(|e| format!("cannot reach GitHub: {e}"))?;
        if response.status().as_u16() != 200 {
            return Err(format!(
                "GitHub answered {} for {repo}'s release {tag}",
                response.status()
            ));
        }
        let release: Release = response
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
        let suffix = suffix.to_ascii_lowercase();
        let asset = release
            .assets
            .into_iter()
            .find(|a| a.name.to_ascii_lowercase().ends_with(&suffix))
            .ok_or_else(|| format!("{repo} {} has no file ending in {suffix}", release.tag_name))?;
        if release.tag_name != tag {
            return Err(format!(
                "GitHub returned release {} for {tag}",
                release.tag_name
            ));
        }
        if let Some(published) = asset
            .digest
            .as_deref()
            .and_then(|d| d.strip_prefix("sha256:"))
            && !published.eq_ignore_ascii_case(pin)
        {
            return Err(format!(
                "{repo} {tag}'s {} is published with SHA-256 {published}, not the pinned {pin}: refused",
                asset.name
            ));
        }
        Ok(Found {
            version: tag,
            file: safe_name(&asset.name)?,
            url: asset.browser_download_url,
            size: Some(asset.size),
            sha256: Some(pin.to_owned()),
        })
    }

    fn latest_roblox(&self) -> Result<Found, String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct ClientVersion {
            client_version_upload: String,
        }
        let mut response = self
            .http
            .get(ROBLOX_VERSION_URL)
            .call()
            .map_err(|e| format!("cannot reach Roblox: {e}"))?;
        if response.status().as_u16() != 200 {
            return Err(format!(
                "Roblox answered {} for its current version",
                response.status()
            ));
        }
        let version: ClientVersion = response
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer from Roblox: {e}"))?;
        let version = safe_name(&version.client_version_upload)?;
        Ok(Found {
            url: format!("https://setup.rbxcdn.com/{version}-RobloxPlayerInstaller.exe"),
            version,
            file: "RobloxPlayerInstaller.exe".into(),
            size: None,
            sha256: None,
        })
    }
}

/// Who signs Roblox's installer.
const ROBLOX_SIGNER: &str = "Roblox Corporation";

/// Refuses an installer Windows does not trust or that Roblox did not sign;
/// the file is deleted so the next try downloads it again.
fn check_roblox_signature(path: &Path) -> Result<(), String> {
    let refused = match nim_win::signature::verified_signer(path) {
        Ok(signer) if is_roblox_signer(&signer) => return Ok(()),
        Ok(signer) => format!("it is signed by {signer:?}, not {ROBLOX_SIGNER}"),
        Err(e) => e,
    };
    warn!(path = %path.display(), "Roblox installer refused: {refused}");
    let _ = fs::remove_file(path);
    Err(format!(
        "the downloaded Roblox installer was not run: {refused}. Nothing was installed; \
         it is downloaded again on the next try"
    ))
}

fn is_roblox_signer(signer: &str) -> bool {
    signer.trim().eq_ignore_ascii_case(ROBLOX_SIGNER)
}

/// A download: where it is, and where it goes.
struct Found {
    version: String,
    file: String,
    url: String,
    size: Option<u64>,
    sha256: Option<String>,
}

/// A version or file name used as a path part: letters, digits, `.`, `-`, `_`.
fn safe_name(name: &str) -> Result<String, String> {
    let ok = !name.is_empty()
        && name.len() <= 100
        && !name.starts_with('.')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'));
    if ok {
        Ok(name.to_owned())
    } else {
        Err(format!("unexpected name {name:?}"))
    }
}

/// The new cookie in a `Set-Cookie` header, if it sets `.ROBLOSECURITY`.
fn rotated_cookie(header: &str) -> Option<Secret> {
    let value = header
        .trim_start()
        .strip_prefix(COOKIE_NAME)?
        .strip_prefix('=')?
        .split(';')
        .next()?
        .trim();
    is_cookie(value).then(|| Secret::new(value.to_owned()))
}

/// Roblox's CSRF token in an answer.
fn csrf_token<B>(response: &ureq::http::Response<B>) -> Option<String> {
    response
        .headers()
        .get("x-csrf-token")
        .and_then(|v| v.to_str().ok())
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
}

/// The `.ROBLOSECURITY` an answer sets, if any.
fn set_cookie<B>(response: &ureq::http::Response<B>) -> Option<Secret> {
    response
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(rotated_cookie)
}

/// One instance that needs setting up.
pub struct Pending {
    pub name: String,
    pub account: String,
    pub session: u32,
    pub launcher: String,
    /// The account to sign in with; `None`: Roblox is left signed out.
    pub user_id: Option<u64>,
    /// Whether to run the installer.
    pub install: bool,
    /// Whether to write Roblox's saved sign-in.
    pub sign_in: bool,
    /// Whether it was signed in before this setup.
    pub signed_in_before: bool,
    /// Settings files to write, and their fingerprint to record.
    pub tune: Option<(RobloxFiles, u32)>,
}

/// Sets up new instances as their sessions sign in, and tunes accounts whose
/// settings are out of date, until `stop`.
pub fn run(stop: &StopFlag, instances: &Arc<InstanceManager>, roblox: &Arc<Roblox>) {
    let program = match crate::serve::installed_program(SETUP_PROGRAM) {
        Ok(program) => program,
        Err(e) => {
            warn!("Roblox setup off: {e}");
            return;
        }
    };
    let runs = AtomicU64::new(0);
    while !stop.wait_timeout(CHECK_EVERY) {
        instances.tune_pending_windows();
        instances.end_extra_programs();
        for pending in instances.pending_setups() {
            let run = runs.fetch_add(1, Ordering::Relaxed) + 1;
            roblox.begin(
                &pending.name,
                run,
                if pending.install {
                    SetupState::Downloading
                } else {
                    SetupState::Installing
                },
            );
            let name = pending.name.clone();
            let (manager, vault, program) = (instances.clone(), roblox.clone(), program.clone());
            let spawned = thread::Builder::new()
                .name(format!("setup-{name}"))
                .spawn(move || {
                    let result = set_up(&vault, &program, &pending, run);
                    finish(&manager, &vault, &pending, run, result);
                });
            if let Err(e) = spawned {
                roblox.report(
                    &name,
                    run,
                    SetupState::Failed {
                        error: e.to_string(),
                    },
                );
            }
        }
    }
}

/// What a setup run that did not fail got done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SetUp {
    /// Whether Roblox's saved sign-in was written.
    pub signed_in: bool,
    /// Whether Roblox was open, so its settings files are still to be written.
    /// The Roblox an installer opens is closed before, so this one is the person's;
    /// the sign-in and the install before it are done.
    pub roblox_open: bool,
}

/// Why a setup run failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetUpError {
    /// The launcher's installer: the person can use another or do without.
    Installer(String),
    Other(String),
}

impl From<String> for SetUpError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

/// Records what run `run` did for `pending` and reports its state. Settings
/// files that wait for Roblox to close do not make the setup failed: it would
/// install and sign in again each time the instance starts.
pub(crate) fn finish(
    instances: &InstanceManager,
    roblox: &Roblox,
    pending: &Pending,
    run: u64,
    result: Result<SetUp, SetUpError>,
) {
    let name = &pending.name;
    match result {
        Ok(done) => {
            let tuned = match &pending.tune {
                Some((_, print)) if !done.roblox_open => *print,
                _ => 0,
            };
            if done.roblox_open {
                roblox.defer(name);
            }
            instances.mark_set_up(name, pending.install, done.signed_in, tuned);
            roblox.report(
                name,
                run,
                if done.signed_in || pending.signed_in_before || pending.user_id.is_none() {
                    SetupState::Ready
                } else {
                    SetupState::NoTemplate
                },
            );
            info!(
                instance = name,
                signed_in = done.signed_in,
                settings_wait_for_roblox_to_close = done.roblox_open,
                "Roblox set up"
            );
        }
        Err(SetUpError::Installer(error)) => {
            warn!(
                instance = name,
                launcher = pending.launcher,
                "Roblox's installer failed: {error}"
            );
            let corestrap = pending.launcher != CORESTRAP && roblox.launcher(CORESTRAP).is_some();
            roblox.report(name, run, SetupState::InstallerFailed { error, corestrap });
        }
        Err(SetUpError::Other(error)) => {
            warn!(instance = name, "Roblox setup failed: {error}");
            roblox.report(name, run, SetupState::Failed { error });
        }
    }
}

/// Downloads what is needed and runs `nexus-instance-manager-setup` in the session.
fn set_up(
    roblox: &Roblox,
    program: &Path,
    pending: &Pending,
    run: u64,
) -> Result<SetUp, SetUpError> {
    if !program.is_file() {
        return Err(format!("{SETUP_PROGRAM} is not next to the service").into());
    }
    let launcher = roblox
        .launcher(&pending.launcher)
        .ok_or_else(|| format!("no launcher {} in service.toml", pending.launcher))?;
    let install = if pending.install {
        let installer = roblox.installer(launcher)?;
        Some(Install {
            installer: installer.display().to_string(),
            args: launcher.args.clone(),
            installed: launcher.installed.clone(),
        })
    } else {
        None
    };
    let template = if pending.sign_in {
        roblox.template()?
    } else {
        None
    };
    let sign_in = match template.zip(pending.user_id) {
        Some((template, user_id)) => {
            let cookie = roblox.fresh_cookie(user_id)?;
            Some(SignInFile {
                inner: template.fill(&cookie),
                outer: template.outer,
                local_machine: template.local_machine,
            })
        }
        None => None,
    };
    let installer = install.as_ref().map(|i| PathBuf::from(&i.installer));
    let signed_in = sign_in.is_some();
    roblox.report(&pending.name, run, SetupState::Installing);
    let tune = pending.tune.as_ref().map(|(files, _)| files.clone());
    let result = run_helper(
        program,
        pending,
        run,
        SetupJob {
            sign_in,
            install,
            tune,
        },
    );
    // The settings files are the helper's last step: all before them is done.
    let roblox_open = match result {
        Ok(()) => false,
        Err(HelperError::Installer(code)) => {
            let module = code
                .filter(|&code| is_crash(code))
                .and_then(|_| find_crash_module(installer.as_deref()?));
            return Err(SetUpError::Installer(installer_error(
                code,
                module.as_deref(),
            )));
        }
        Err(HelperError::Other(error)) if error == ROBLOX_OPEN => true,
        Err(HelperError::Other(error)) => return Err(error.into()),
    };
    Ok(SetUp {
        signed_in,
        roblox_open,
    })
}

/// The file `installer` crashed in, from Windows' own record of the crash, which it
/// writes a moment later. `None` when there is none.
fn find_crash_module(installer: &Path) -> Option<String> {
    use std::os::windows::process::CommandExt as _;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let program = installer.file_name()?.to_str()?;
    let query = "*[System[Provider[@Name='Application Error'] and EventID=1000 and \
                 TimeCreated[timediff(@SystemTime) <= 120000]]]";
    for _ in 0..5 {
        thread::sleep(Duration::from_secs(1));
        let events = std::process::Command::new("wevtutil.exe")
            .args(["qe", "Application", "/rd:true", "/c:10", "/f:xml"])
            .arg(format!("/q:{query}"))
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        if let Some(module) = crash_module(&String::from_utf8_lossy(&events.stdout), program) {
            return Some(module);
        }
    }
    None
}

/// Why `nexus-instance-manager-setup` did not get through.
enum HelperError {
    /// The installer failed, with this exit code.
    Installer(Option<u32>),
    Other(String),
}

impl From<String> for HelperError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

fn run_helper(
    program: &Path,
    pending: &Pending,
    run: u64,
    job: SetupJob,
) -> Result<(), HelperError> {
    let pipe_name = setup_pipe_name(&pending.name, run);
    let sid = accounts::sid(&pending.account)
        .ok_or_else(|| format!("no SID for account {}", pending.account))?;
    let sddl = pipe_sddl(&sid).ok_or_else(|| "unexpected SID format".to_owned())?;
    let mut server = PipeServer::new(&pipe_name, &sddl).map_err(|e| format!("setup pipe: {e}"))?;
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name(format!("setup-pipe-{}", pending.name))
        .spawn(move || {
            let _ = tx.send(server.accept());
        })
        .map_err(|e| e.to_string())?;
    let pid = match launch::run_as_session_user(
        pending.session,
        program,
        &["--pipe".to_string(), pipe_name.clone()],
    ) {
        Ok(pid) => pid,
        Err(e) => {
            pipe::wake(&pipe_name);
            return Err(format!("cannot start {SETUP_PROGRAM} in the session: {e}").into());
        }
    };
    let mut stream = match rx.recv_timeout(CONNECT_WITHIN) {
        Ok(Ok(stream)) => stream,
        Ok(Err(e)) => return Err(format!("setup pipe: {e}").into()),
        Err(_) => {
            pipe::wake(&pipe_name);
            return Err(
                format!("{SETUP_PROGRAM} did not connect within {CONNECT_WITHIN:?}").into(),
            );
        }
    };
    if stream.client_pid() != Some(pid) {
        return Err("another process connected to the setup pipe"
            .to_owned()
            .into());
    }
    info!(
        instance = pending.name,
        pid,
        install = job.install.is_some(),
        sign_in = job.sign_in.is_some(),
        tune = job.tune.is_some(),
        "setup started"
    );
    write_message(&mut stream, &job).map_err(|e| format!("writing to {SETUP_PROGRAM}: {e}"))?;
    let mut conversation = SetupConversation::new();
    drop(job);
    // The helper times its installer out by itself; this read ends when it exits.
    loop {
        let step = match read_message::<_, FromSetup>(&mut stream) {
            Ok(message) => conversation.receive(message, std::time::Instant::now()),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err(format!("{SETUP_PROGRAM} ended without finishing").into());
            }
            Err(e) => return Err(format!("reading from {SETUP_PROGRAM}: {e}").into()),
        };
        match step {
            SetupStep::Progress(None) => {}
            SetupStep::Progress(Some((step, 0))) => {
                info!(instance = pending.name, "setup: {step}");
            }
            SetupStep::Progress(Some((step, left_out))) => {
                info!(
                    instance = pending.name,
                    "setup: {step} ({left_out} steps not logged)"
                );
            }
            SetupStep::Done => return Ok(()),
            SetupStep::Failed(error) => return Err(error.into()),
            SetupStep::InstallerFailed(code) => return Err(HelperError::Installer(code)),
        }
    }
}

/// `nexus-instance-manager-service roblox-template <file>`: checks a template of
/// Roblox's saved sign-in and puts it where the service reads it.
pub fn import_template(data_dir: &Path, file: &Path) -> Result<PathBuf, String> {
    let text = fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    CookieTemplate::parse(&text)?;
    let path = data_dir.join(TEMPLATE_FILE);
    fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(path)
}

/// A GitHub launcher's pinned SHA-256, lower-case; refuses a launcher without
/// a release and a well-formed checksum.
fn pin(launcher: &LauncherConfig) -> Result<String, String> {
    if launcher.version.trim().is_empty() {
        return Err(format!(
            "{} has no pinned release: set version and sha256 in its [[launcher]] entry in service.toml",
            launcher.name
        ));
    }
    let sha = launcher.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "{} has no valid pinned SHA-256: set sha256 (64 hex digits) in its [[launcher]] entry in service.toml",
            launcher.name
        ));
    }
    Ok(sha)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nim_core::roblox::COOKIE_MARK;

    #[test]
    fn only_roblox_signs_its_installer() {
        assert!(is_roblox_signer("Roblox Corporation"));
        assert!(is_roblox_signer("roblox corporation "));
        assert!(!is_roblox_signer("Roblox Corporation Ltd"));
        assert!(!is_roblox_signer("Microsoft Corporation"));
        assert!(!is_roblox_signer(""));
    }

    #[test]
    fn an_unsigned_installer_is_refused_and_deleted() {
        let file =
            std::env::temp_dir().join(format!("nim-fake-installer-{}.exe", std::process::id()));
        fs::write(&file, b"MZ not Roblox").unwrap();
        let error = check_roblox_signature(&file).unwrap_err();
        assert!(error.contains("not run"), "{error}");
        assert!(!file.exists());
    }

    fn launcher(version: &str, sha256: &str) -> LauncherConfig {
        LauncherConfig {
            version: version.into(),
            sha256: sha256.into(),
            ..nim_store::default_launchers()
                .into_iter()
                .find(|l| l.id == "corestrap")
                .unwrap()
        }
    }

    #[test]
    fn github_launchers_need_a_pin() {
        let sha = "E49268780D06F5A8AE465CFCC02DE386C318C9BB5700BA9A178A5130A1B79ADA";
        assert_eq!(
            pin(&launcher("v2.12.0", sha)).unwrap(),
            sha.to_ascii_lowercase()
        );
        assert!(pin(&launcher("", sha)).is_err());
        assert!(pin(&launcher("v2.12.0", "")).is_err());
        assert!(pin(&launcher("v2.12.0", "abc")).is_err());
        assert!(pin(&launcher("v2.12.0", &"g".repeat(64))).is_err());
    }

    #[test]
    fn the_default_corestrap_pin_is_well_formed() {
        let corestrap = launcher(nim_store::CORESTRAP_VERSION, nim_store::CORESTRAP_SHA256);
        assert!(pin(&corestrap).is_ok());
    }

    #[test]
    fn files_are_hashed() {
        let path = std::env::temp_dir().join(format!("nim-sha-{}", std::process::id()));
        fs::write(&path, b"abc").unwrap();
        assert_eq!(
            http::sha256_file(&path).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn rotated_cookies_are_read_from_set_cookie() {
        let header = format!(
            "{COOKIE_NAME}={COOKIE_MARK}|_NEW; domain=.roblox.com; path=/; secure; HttpOnly"
        );
        assert_eq!(
            rotated_cookie(&header).unwrap().expose(),
            format!("{COOKIE_MARK}|_NEW")
        );
        assert!(rotated_cookie("RBXEventTrackerV2=abc; path=/").is_none());
        assert!(rotated_cookie(&format!("{COOKIE_NAME}=; expires=Thu, 01 Jan 1970")).is_none());
    }

    #[test]
    fn path_parts_are_plain_names() {
        assert!(safe_name("v2.11.4").is_ok());
        assert!(safe_name("Corestrap-v2.12.0.exe").is_ok());
        assert!(safe_name("version-1a2b3c").is_ok());
        assert!(safe_name("..").is_err());
        assert!(safe_name("a/b").is_err());
        assert!(safe_name(r"a\b").is_err());
        assert!(safe_name("").is_err());
    }
}
