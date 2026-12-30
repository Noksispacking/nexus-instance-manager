//! Updates NIM from its GitHub releases (`nim_core::update`).
//!
//! When the manager asks, as it opens or for its button, the service looks for a newer
//! release, downloads its installer into a folder only
//! SYSTEM and administrators can change, and checks it against the SHA-256 GitHub
//! publishes for it. Installing runs that installer unattended, as the person's own
//! download would: it stops this service, replaces the programs and starts the new
//! service, which opens the manager again if it was open.
//!
//! Instances reconnect when the service restarts, and a new session closes Roblox in
//! every session. So an update installs by itself only while no instance and no Roblox
//! runs: with the manager closed, from the manager when nobody is using it, or as the
//! service starts, before it connects the instances. Otherwise the manager offers it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use nim_core::security::UPDATES_FOLDER_SDDL;
use nim_core::stop::StopFlag;
use nim_core::update::{
    GitHubRelease, INSTALLER, REPOSITORY, Release, UpdateState, UpdateStatus, is_newer, newest,
};
use nim_core::{VERSION, security};
use nim_store::ConfigStore;
use nim_win::security::SecurityDescriptor;
use nim_win::{launch, paths, resources};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::history::now_ms;
use crate::http;
use crate::instances::InstanceManager;

/// How often a downloaded update looks whether it can install.
const IDLE_EVERY: Duration = Duration::from_secs(30);
/// The largest installer downloaded.
const MAX_INSTALLER: u64 = 400 * 1024 * 1024;
/// The manager is not opened again when the update took longer: the PC was restarted
/// in between, say.
const REOPEN_WITHIN_MS: i64 = 30 * 60 * 1000;
/// Roblox's game client, which closes whenever Windows makes a session.
const ROBLOX: &[&str] = &["RobloxPlayerBeta.exe"];
/// How long the installer has until it stops this service.
const INSTALL_WITHIN: Duration = Duration::from_secs(10 * 60);
/// What is kept about the downloaded update, beside it.
const KEPT_FILE: &str = "update.json";
/// The installer's own log.
const INSTALL_LOG: &str = "install.log";

/// The downloaded update, across service restarts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Kept {
    version: String,
    sha256: String,
    /// Its installer was started.
    #[serde(default)]
    tried: Option<Tried>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Tried {
    at_ms: i64,
    /// The sessions the manager was open in, until it is open again there: each Windows
    /// user may have one open.
    #[serde(default, deserialize_with = "sessions")]
    reopen_in: Vec<u32>,
}

/// Before protocol 44, `reopen_in` was one session, or none (`null`).
fn sessions<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<u32>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Sessions {
        All(Vec<u32>),
        One(Option<u32>),
    }
    Ok(match Sessions::deserialize(from)? {
        Sessions::All(all) => all,
        Sessions::One(one) => one.into_iter().collect(),
    })
}

/// What the kept update means to the version that now runs.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// This is that version, or a newer one.
    Done,
    Failed,
    Ready,
}

impl Kept {
    fn seen_by(&self, running: &str) -> Found {
        if !is_newer(&self.version, running) {
            Found::Done
        } else if self.tried.is_some() {
            Found::Failed
        } else {
            Found::Ready
        }
    }
}

pub struct Updates {
    folder: PathBuf,
    config: Arc<ConfigStore>,
    http: ureq::Agent,
    /// GitHub's list of releases.
    releases_url: String,
    /// How the address of every installer must start.
    downloads_url: String,
    status: Mutex<UpdateStatus>,
    /// Held while the downloaded update is replaced or started.
    working: Mutex<()>,
    check_now: Sender<()>,
    asked: Mutex<Option<Receiver<()>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl Updates {
    /// Takes up what an earlier run downloaded or installed.
    pub fn open(data_dir: &Path, config: Arc<ConfigStore>, automatic: bool) -> Self {
        let updates = Self::at(
            data_dir.join("updates"),
            config,
            automatic,
            format!("https://api.github.com/repos/{REPOSITORY}/releases?per_page=20"),
            format!("https://github.com/{REPOSITORY}/releases/download/"),
        );
        updates.take_up(VERSION);
        updates
    }

    fn at(
        folder: PathBuf,
        config: Arc<ConfigStore>,
        automatic: bool,
        releases_url: String,
        downloads_url: String,
    ) -> Self {
        let (check_now, asked) = channel();
        Self {
            folder,
            config,
            http: http::agent(),
            releases_url,
            downloads_url,
            status: Mutex::new(UpdateStatus {
                automatic,
                ..UpdateStatus::default()
            }),
            working: Mutex::default(),
            check_now,
            asked: Mutex::new(Some(asked)),
        }
    }

    pub fn status(&self) -> UpdateStatus {
        locked(&self.status).clone()
    }

    fn set_state(&self, state: UpdateState) {
        locked(&self.status).state = state;
    }

    /// Looks for a new version soon, on the updates thread.
    pub fn check_soon(&self) {
        let _ = self.check_now.send(());
    }

    pub fn set_automatic(&self, on: bool) -> Result<(), String> {
        self.config
            .update(|c| c.automatic_updates = on)
            .map_err(|e| format!("cannot save the settings: {e}"))?;
        locked(&self.status).automatic = on;
        info!(on, "automatic updates changed");
        Ok(())
    }

    fn installer(&self) -> PathBuf {
        self.folder.join(INSTALLER)
    }

    fn kept(&self) -> Option<Kept> {
        let text = fs::read(self.folder.join(KEPT_FILE)).ok()?;
        serde_json::from_slice(&text).ok()
    }

    fn keep(&self, kept: &Kept) -> Result<(), String> {
        let text = serde_json::to_vec(kept).map_err(|e| e.to_string())?;
        fs::write(self.folder.join(KEPT_FILE), text)
            .map_err(|e| format!("cannot write in {}: {e}", self.folder.display()))
    }

    /// Deletes the downloaded update.
    fn forget(&self) {
        let _ = fs::remove_file(self.folder.join(KEPT_FILE));
        let _ = fs::remove_file(self.installer());
    }

    fn take_up(&self, running: &str) {
        let Some(kept) = self.kept() else {
            return;
        };
        match kept.seen_by(running) {
            Found::Done => {
                if kept.tried.is_some() {
                    info!(version = running, "updated");
                }
                let _ = fs::remove_file(self.installer());
                if kept.tried.as_ref().is_none_or(|t| t.reopen_in.is_empty()) {
                    let _ = fs::remove_file(self.folder.join(KEPT_FILE));
                }
            }
            Found::Failed => {
                warn!(
                    version = kept.version,
                    "the update was not installed: see {}",
                    self.folder.join(INSTALL_LOG).display()
                );
                self.set_state(UpdateState::Failed {
                    version: kept.version,
                    error: "Its installer did not finish.".into(),
                });
            }
            Found::Ready if self.installer().is_file() => {
                self.set_state(UpdateState::Ready {
                    version: kept.version,
                });
            }
            Found::Ready => {}
        }
    }

    /// Opens the manager again where the installer closed it, once.
    fn reopen_manager(&self) {
        let Some(mut kept) = self.kept() else {
            return;
        };
        let Some(tried) = &mut kept.tried else {
            return;
        };
        let (at, sessions) = (tried.at_ms, std::mem::take(&mut tried.reopen_in));
        if sessions.is_empty() {
            return;
        }
        // First: a manager that cannot be opened is not tried at every start.
        if let Err(e) = self.keep(&kept) {
            warn!("{e}");
            return;
        }
        if !(0..=REOPEN_WITHIN_MS).contains(&(now_ms() - at)) {
            return;
        }
        let manager = match crate::serve::installed_program(paths::MANAGER_EXE) {
            Ok(manager) => manager,
            Err(e) => {
                warn!("cannot open the manager again: {e}");
                return;
            }
        };
        for session in sessions {
            match launch::run_as_session_user(session, &manager, &[]) {
                Ok(pid) => info!(session, pid, "opened the manager again after the update"),
                Err(e) => warn!(session, "cannot open the manager again: {e}"),
            }
        }
    }

    /// Deletes the program that showed the last update, once its window is closed.
    fn remove_window(&self) {
        // The installer is about to start it.
        if matches!(self.status().state, UpdateState::Installing { .. }) {
            return;
        }
        if let Ok(window) = crate::serve::installed_program(paths::UPDATE_WINDOW_EXE) {
            let _ = fs::remove_file(window);
        }
    }

    /// The newest release for this version, if there is one.
    fn find(&self) -> Result<Option<Release>, String> {
        let mut response = self
            .http
            .get(&self.releases_url)
            .header("Accept", "application/vnd.github+json")
            .call()
            .map_err(|e| format!("cannot reach GitHub: {e}"))?;
        if response.status().as_u16() != 200 {
            return Err(format!(
                "GitHub answered {} for the list of releases",
                response.status()
            ));
        }
        let releases: Vec<GitHubRelease> = response
            .body_mut()
            .read_json()
            .map_err(|e| format!("unexpected answer from GitHub: {e}"))?;
        let Some(release) = newest(&releases, VERSION) else {
            return Ok(None);
        };
        if !release.url.starts_with(&self.downloads_url) {
            return Err(format!("unexpected download address {}", release.url));
        }
        Ok(Some(release))
    }

    /// Downloads `release`'s installer in place of any earlier one.
    fn fetch(&self, release: &Release) -> Result<(), String> {
        let version = release.version.to_string();
        info!(version, "downloading the update");
        self.forget();
        let part = self.folder.join("download.part");
        let sha256 = http::download(&self.http, &release.url, &part, MAX_INSTALLER)?;
        if sha256 != release.sha256 {
            let _ = fs::remove_file(&part);
            return Err(format!(
                "the installer of {version} has SHA-256 {sha256}, not the published {}: refused",
                release.sha256
            ));
        }
        fs::rename(&part, self.installer()).map_err(|e| e.to_string())?;
        self.keep(&Kept {
            version,
            sha256,
            tried: None,
        })
    }

    /// Looks for a new version, and downloads it.
    fn check(&self) {
        let _working = locked(&self.working);
        let before = self.status().state;
        let known = match &before {
            UpdateState::Installing { .. } => return,
            UpdateState::Ready { version } | UpdateState::Failed { version, .. } => {
                Some(version.clone())
            }
            _ => {
                self.set_state(UpdateState::Checking);
                None
            }
        };
        let found = self.find();
        {
            let mut status = locked(&self.status);
            if found.is_ok() {
                status.checked_at_ms = Some(now_ms());
            }
            status.problem = None;
        }
        let result = match found {
            Ok(Some(release)) if known.as_deref() != Some(&release.version.to_string()) => {
                let version = release.version.to_string();
                self.set_state(UpdateState::Downloading {
                    version: version.clone(),
                });
                match self.fetch(&release) {
                    Ok(()) => {
                        info!(version, "the update is ready to install");
                        self.set_state(UpdateState::Ready { version });
                        return;
                    }
                    // What was downloaded before is gone too.
                    Err(e) => {
                        self.set_state(UpdateState::Current);
                        Err(e)
                    }
                }
            }
            // The downloaded version was taken off GitHub: it must not install any more.
            Ok(None) if known.is_some() => {
                info!(version = known, "the downloaded update was withdrawn");
                self.forget();
                self.set_state(UpdateState::Current);
                Ok(())
            }
            other => {
                self.set_state(before);
                other.map(drop)
            }
        };
        if let Err(e) = result {
            warn!("looking for updates: {e}");
            locked(&self.status).problem = Some(e);
        }
    }

    /// Starts the downloaded installer. From then on Windows may stop this service at
    /// any moment.
    fn start_installer(&self) -> Result<(String, Child), String> {
        let _working = locked(&self.working);
        let (UpdateState::Ready { version } | UpdateState::Failed { version, .. }) =
            self.status().state
        else {
            return Err("no update is ready to install".into());
        };
        let mut kept = self
            .kept()
            .filter(|k| k.version == version)
            .ok_or("the downloaded update is gone")?;
        if http::sha256_file(&self.installer())? != kept.sha256 {
            self.set_state(UpdateState::Current);
            return Err("the downloaded update was damaged: check for updates again".into());
        }
        let user = self
            .config
            .load()
            .map_err(|e| e.to_string())?
            .config
            .allowed_user_sid;
        let user = security::validate_sid(&user)
            .ok_or("allowed_user_sid in service.toml is not a valid SID")?;
        kept.tried = Some(Tried {
            at_ms: now_ms(),
            reopen_in: resources::sessions_running(&[paths::MANAGER_EXE]).unwrap_or_default(),
        });
        self.keep(&kept)?;
        let child = Command::new(self.installer())
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
            .arg(format!("/ALLOWEDUSER={user}"))
            .arg(format!("/LOG={}", self.folder.join(INSTALL_LOG).display()))
            // It unpacks itself there: not where other programs can write.
            .env("TEMP", &self.folder)
            .env("TMP", &self.folder)
            .current_dir(&self.folder)
            .spawn()
            .map_err(|e| format!("cannot start the installer: {e}"));
        let child = match child {
            Ok(child) => child,
            Err(e) => {
                self.set_state(UpdateState::Failed {
                    version,
                    error: e.clone(),
                });
                return Err(e);
            }
        };
        info!(version, "installing the update");
        self.set_state(UpdateState::Installing {
            version: version.clone(),
        });
        Ok((version, child))
    }

    /// Waits for the installer, which stops this service before it replaces anything:
    /// that it ends, or hangs, while the service still runs means it gave up.
    fn wait_for(&self, version: String, mut child: Child) {
        let deadline = Instant::now() + INSTALL_WITHIN;
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_secs(1)),
                _ => {
                    let _ = child.kill();
                    break None;
                }
            }
        };
        warn!(
            version,
            ?code,
            "the update's installer gave up: see {}",
            self.folder.join(INSTALL_LOG).display()
        );
        self.set_state(UpdateState::Failed {
            version,
            error: match code {
                Some(code) => format!("Its installer ended with exit code {code}."),
                None => "Its installer did not finish.".into(),
            },
        });
    }

    /// Installs the update by itself. Returns only if that did not work, and then it is
    /// not tried again by itself.
    fn install_alone(&self) {
        match self.start_installer() {
            Ok((version, child)) => self.wait_for(version, child),
            Err(error) => {
                warn!("cannot install the update: {error}");
                let mut status = locked(&self.status);
                if let UpdateState::Ready { version } = &status.state {
                    let version = version.clone();
                    status.state = UpdateState::Failed { version, error };
                }
            }
        }
    }

    /// `Request::InstallUpdate`.
    pub fn install(
        self: &Arc<Self>,
        only_if_idle: bool,
        instances: &InstanceManager,
    ) -> Result<(), String> {
        if only_if_idle && !(self.may_install_alone() && idle(instances)) {
            return Err("an instance or Roblox is running".into());
        }
        let (version, child) = self.start_installer()?;
        let this = self.clone();
        thread::spawn(move || this.wait_for(version, child));
        Ok(())
    }

    /// Whether a downloaded update that was not tried yet may install by itself.
    fn may_install_alone(&self) -> bool {
        let status = locked(&self.status);
        status.automatic && matches!(status.state, UpdateState::Ready { .. })
    }

    /// Whether to install as the service starts, before it connects the instances:
    /// their sessions are not there yet, or closing already.
    pub fn due_at_start(&self) -> bool {
        self.may_install_alone() && !roblox_runs()
    }

    /// The updates thread. `at_start`: `due_at_start` said yes and nothing was
    /// connected; if the installer gives up, the instances are.
    fn run(&self, stop: &Arc<StopFlag>, instances: &Arc<InstanceManager>, at_start: bool) {
        let Some(asked) = locked(&self.asked).take() else {
            return;
        };
        self.reopen_manager();
        if at_start {
            self.install_alone();
            if !stop.is_set() {
                let _ = instances.resume(stop.clone());
            }
        }
        loop {
            let asked = match asked.recv_timeout(IDLE_EVERY) {
                Ok(()) => true,
                Err(RecvTimeoutError::Timeout) => false,
                Err(RecvTimeoutError::Disconnected) => return,
            };
            if stop.is_set() {
                return;
            }
            self.remove_window();
            if asked {
                self.check();
            }
            // An open manager asks itself, when nobody is using it.
            if self.may_install_alone() && idle(instances) && !manager_open() {
                self.install_alone();
            }
        }
    }
}

/// Starts the updates thread; `at_start` is what `due_at_start` said.
pub fn spawn(
    updates: &Arc<Updates>,
    stop: &Arc<StopFlag>,
    instances: &Arc<InstanceManager>,
    at_start: bool,
) -> std::io::Result<()> {
    if let Err(e) = secure(&updates.folder) {
        warn!("no updates: cannot make {}: {e}", updates.folder.display());
        locked(&updates.status).problem = Some(format!("cannot make the updates folder: {e}"));
        if at_start {
            let _ = instances.resume(stop.clone());
        }
        return Ok(());
    }
    let (updates, stop, instances) = (updates.clone(), stop.clone(), instances.clone());
    thread::Builder::new()
        .name("updates".into())
        .spawn(move || updates.run(&stop, &instances, at_start))
        .map(drop)
}

/// Makes the folder the installer runs from, for SYSTEM and administrators only.
fn secure(folder: &Path) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(folder)?;
    SecurityDescriptor::from_sddl(UPDATES_FOLDER_SDDL)?.apply_to_path(folder)?;
    Ok(())
}

/// Whether nothing runs that an update would close: no instance, and no Roblox.
fn idle(instances: &InstanceManager) -> bool {
    let quiet = instances
        .list()
        .is_ok_and(|all| all.iter().all(|i| !i.running && i.activity.is_none()));
    quiet && !roblox_runs()
}

/// Also when Windows cannot say.
fn roblox_runs() -> bool {
    resources::sessions_running(ROBLOX).map_or(true, |sessions| !sessions.is_empty())
}

fn manager_open() -> bool {
    resources::sessions_running(&[paths::MANAGER_EXE]).map_or(true, |sessions| !sessions.is_empty())
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;

    use super::*;

    const NEW: &str = "99.0.0";
    const BODY: &[u8] = b"an installer";

    fn sha256(bytes: &[u8]) -> String {
        use sha2::Digest;
        sha2::Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// A GitHub with one release, whose installer is `BODY`; answers `requests` times.
    fn github(digest: &str, requests: usize) -> (String, thread::JoinHandle<Vec<String>>) {
        let list = serde_json::json!([{
            "tag_name": format!("v{NEW}"),
            "assets": [{
                "name": INSTALLER,
                "browser_download_url": format!("BASE/download/{INSTALLER}"),
                "size": BODY.len(),
                "digest": format!("sha256:{digest}"),
            }],
        }])
        .to_string();
        github_with(list, requests)
    }

    /// The same with this list of releases, where `BASE` is its own address.
    fn github_with(list: String, requests: usize) -> (String, thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let list = list.replace("BASE", &base);
        let served = thread::spawn(move || {
            let mut paths = Vec::new();
            for _ in 0..requests {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
                let first = lines.next().unwrap().unwrap();
                while !lines.next().unwrap().unwrap().is_empty() {}
                let path = first.split(' ').nth(1).unwrap().to_owned();
                let body = if path == "/releases" {
                    list.as_bytes()
                } else {
                    BODY
                };
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
                paths.push(path);
            }
            paths
        });
        (base, served)
    }

    fn updates(name: &str, base: &str) -> Updates {
        let folder = std::env::temp_dir().join(format!("nim-update-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&folder);
        fs::create_dir_all(&folder).unwrap();
        let config = Arc::new(ConfigStore::new(folder.join("service.toml")));
        Updates::at(
            folder,
            config,
            true,
            format!("{base}/releases"),
            format!("{base}/download/"),
        )
    }

    fn ready() -> UpdateState {
        UpdateState::Ready {
            version: NEW.into(),
        }
    }

    #[test]
    fn downloads_a_new_version_once_and_finds_it_again() {
        let (base, served) = github(&sha256(BODY), 3);
        let updates = updates("download", &base);
        updates.check();
        assert_eq!(updates.status().state, ready());
        assert!(updates.status().checked_at_ms.is_some());
        assert!(updates.may_install_alone());
        assert_eq!(fs::read(updates.installer()).unwrap(), BODY);
        // Known already: only the list is asked for.
        updates.check();
        assert_eq!(updates.status().state, ready());
        assert_eq!(served.join().unwrap().len(), 3);
        // The service started again.
        updates.set_state(UpdateState::Current);
        updates.take_up(VERSION);
        assert_eq!(updates.status().state, ready());
        fs::remove_dir_all(&updates.folder).unwrap();
    }

    #[test]
    fn a_withdrawn_version_is_not_installed() {
        let (base, served) = github_with("[]".into(), 1);
        let updates = updates("withdrawn", &base);
        fs::write(updates.installer(), BODY).unwrap();
        updates
            .keep(&Kept {
                version: NEW.into(),
                sha256: sha256(BODY),
                tried: None,
            })
            .unwrap();
        updates.take_up(VERSION);
        assert_eq!(updates.status().state, ready());
        updates.check();
        served.join().unwrap();
        assert_eq!(updates.status().state, UpdateState::Current);
        assert!(!updates.installer().exists() && updates.kept().is_none());
        assert!(!updates.may_install_alone());
        fs::remove_dir_all(&updates.folder).unwrap();
    }

    #[test]
    fn refuses_an_installer_that_is_not_the_published_one() {
        let (base, served) = github(&sha256(b"another"), 2);
        let updates = updates("refuse", &base);
        updates.check();
        served.join().unwrap();
        let status = updates.status();
        assert_eq!(status.state, UpdateState::Current);
        assert!(status.problem.unwrap().contains("refused"));
        assert!(!updates.installer().exists() && updates.kept().is_none());
        assert!(updates.start_installer().is_err());
        fs::remove_dir_all(&updates.folder).unwrap();
    }

    #[test]
    fn refuses_a_download_from_elsewhere() {
        let (base, served) = github(&sha256(BODY), 1);
        let mut updates = updates("elsewhere", &base);
        updates.downloads_url = "https://github.com/".into();
        updates.check();
        served.join().unwrap();
        assert!(updates.status().problem.unwrap().contains("address"));
        fs::remove_dir_all(&updates.folder).unwrap();
    }

    #[test]
    fn a_failed_update_is_not_tried_again_by_itself() {
        let updates = updates("failed", "http://127.0.0.1:9");
        let kept = Kept {
            version: NEW.into(),
            sha256: sha256(BODY),
            tried: Some(Tried {
                at_ms: 1,
                reopen_in: Vec::new(),
            }),
        };
        fs::write(updates.installer(), BODY).unwrap();
        updates.keep(&kept).unwrap();
        updates.take_up(VERSION);
        assert!(matches!(updates.status().state, UpdateState::Failed { .. }));
        assert!(!updates.may_install_alone() && !updates.due_at_start());
        // The new version, once it runs, clears up.
        updates.set_state(UpdateState::Current);
        updates.take_up(NEW);
        assert_eq!(updates.status().state, UpdateState::Current);
        assert!(!updates.installer().exists() && updates.kept().is_none());
        fs::remove_dir_all(&updates.folder).unwrap();
    }

    #[test]
    fn the_sessions_to_open_again_are_read_from_older_versions_too() {
        let read = |reopen_in: &str| {
            let text = format!(r#"{{"at_ms": 1{reopen_in}}}"#);
            serde_json::from_str::<Tried>(&text).unwrap().reopen_in
        };
        assert_eq!(read(r#", "reopen_in": 2"#), [2]);
        assert_eq!(read(r#", "reopen_in": [2, 5]"#), [2, 5]);
        assert!(read(r#", "reopen_in": null"#).is_empty());
        assert!(read("").is_empty());
    }

    #[test]
    fn a_damaged_download_is_not_started() {
        let updates = updates("damaged", "http://127.0.0.1:9");
        fs::write(updates.installer(), b"cut sho").unwrap();
        updates
            .keep(&Kept {
                version: NEW.into(),
                sha256: sha256(BODY),
                tried: None,
            })
            .unwrap();
        updates.take_up(VERSION);
        assert_eq!(updates.status().state, ready());
        assert!(updates.start_installer().unwrap_err().contains("damaged"));
        assert_eq!(updates.status().state, UpdateState::Current);
        fs::remove_dir_all(&updates.folder).unwrap();
    }
}
