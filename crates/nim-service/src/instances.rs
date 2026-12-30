//! Instance lifecycle: Windows account, stored password and desired-state entry.
//!
//! # States and who may change them
//!
//! An instance is *stopped* or *running* (`InstanceConfig::running`, saved, so
//! the service resumes running ones when it starts). A running instance has a
//! connection in the supervisor that is connecting, connected, retrying, or
//! held (someone else took the session; see `nim_rdp::LinkError::holds`).
//!
//! Every change to an instance, and every new connection to its session, runs
//! under its *claim* (`InstanceManager::claim`), one at a time per instance:
//!
//! | Change                          | Claim as       | From → to                       |
//! |---------------------------------|----------------|---------------------------------|
//! | `add`                           | `Starting`     | (none) → stopped (then `start`) |
//! | `start`                         | `Starting`     | stopped/running → running       |
//! | `stop`                          | `Stopping`     | running → stopped               |
//! | `restart`                       | `Restarting`   | running → running (new session) |
//! | `remove`                        | `Removing`     | any → (none)                    |
//! | `reconnect`, `set_resolution`, `record_stream`, `reconnect_running` | `Reconnecting` | running → running (same session) |
//! | `change_password`               | `ChangingPassword` | any → the same              |
//! | `resume` (service start)        | `Starting`     | running → running               |
//!
//! A change re-reads the instance under its claim, so one queued behind a stop
//! or a removal finds it stopped or gone and does nothing: no connection is made
//! for an instance that is no longer running. `connect` takes the claim, so a
//! connection cannot be made without one. Slow work (joining a link's thread,
//! signing out, creating accounts) runs with the `instances` list unlocked:
//! input and listing lock it too.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use std::sync::Arc;

use nim_core::history::EventKind;
use nim_core::input::{InputEvent, MAX_INPUT_BATCH};
use nim_core::instance::{
    RDP_HOST, account_name, generate_password, instance_from_account, validate_name,
    validate_password,
};
use nim_core::protocol::{
    InstanceActivity, InstanceStatus, LinkStats, LinkStatus, NewRoblox, SessionStatus,
};
use nim_core::roblox::{InstanceRoblox, RobloxOptions, Secret, SetupState, SignIn};
use nim_core::security::SECRETS_FOLDER_SDDL;
use nim_core::stop::StopFlag;
use nim_core::tuning::windows_fingerprint;
use nim_core::view::Resolution;
use nim_rdp::LinkError;
use nim_rdp::gate::{Limits, SignInQueue};
use nim_rdp::supervisor::{LinkState, Observer, SessionLook, SessionUse, Supervisor, TargetSource};
use nim_rdp::{Link, LinkMeter, Target};
use nim_store::{InstanceConfig, Instances};
use nim_win::secrets::{self, Zeroizing};
use nim_win::sessions;
use tracing::{info, warn};

use crate::frames::Frames;
use crate::history::Recorder;
use crate::input::Inputs;
use crate::output::Outputs;
use crate::platform::Platform;
use crate::recovery::Recovery;
use crate::roblox::{Pending, Roblox};
use crate::tap::Taps;

/// Between instances resumed as the service starts.
const RESUME_GAP: Duration = Duration::from_secs(5);
/// The longest resuming waits for one instance's connection before the next.
const RESUME_WAIT: Duration = Duration::from_secs(30);

/// The programs an instance has on the graphics card: Roblox, the Windows
/// desktop, the capture agent and what Windows runs in every session.
const INSTANCE_PROGRAMS: usize = 10;
/// How much more room than needed is looked for, so the next few starts need no
/// check of their own.
const ROOM_AHEAD: usize = 3 * INSTANCE_PROGRAMS;
/// How long room found that way is relied on.
const ROOM_LASTS: Duration = Duration::from_secs(60);

/// Room on the graphics card found by the last check and not given out yet.
struct SpareRoom {
    found: Instant,
    programs: usize,
}

/// What an instance's session and connection look like, as `InstanceManager::health`
/// found them.
#[derive(Debug)]
pub struct Health {
    /// Whether Windows could list the sessions; if not, `session` tells nothing.
    pub sessions_known: bool,
    /// Its session's id and state, if it has one.
    pub session: Option<(u32, &'static str)>,
    /// Whether the session's DWM runs; `None` if it could not be told.
    pub dwm: Option<bool>,
    /// Whether Roblox runs in the session; `None` if it could not be told.
    pub roblox: Option<bool>,
    pub acks: nim_rdp::meter::AckState,
    pub agent: nim_rdp::meter::AgentState,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

pub struct InstanceManager {
    config_path: PathBuf,
    secrets_dir: PathBuf,
    /// Each instance's own key for its password (`keys::instance`).
    keys: crate::keys::Keys,
    instances: Mutex<Instances>,
    supervisor: Supervisor,
    recorder: Arc<Recorder>,
    frames: Arc<Frames>,
    inputs: Arc<Inputs>,
    outputs: Arc<Outputs>,
    graphics: nim_rdp::Graphics,
    /// What each instance's connection receives and decodes, for the overlay.
    meters: Mutex<HashMap<String, Arc<LinkMeter>>>,
    /// Development: recorders of each instance's H.264 stream.
    taps: Taps,
    /// Roblox sign-ins, launcher downloads and each instance's setup.
    roblox: Arc<Roblox>,
    /// When each account's Windows settings were last tried, so one that fails
    /// is tried again only now and then.
    windows_tries: Mutex<HashMap<String, Instant>>,
    /// Instances whose screen the freeze watch found stuck (see
    /// `FreezeWatch::unanswered`), for the manager's warning.
    unanswered: Mutex<Vec<String>>,
    /// Accounts, sessions and profiles: Windows, or a fake in tests.
    platform: Arc<dyn Platform>,
    /// The instances being started, stopped, restarted or removed. Slow work
    /// (signing out, deleting accounts and profiles) runs without `instances`
    /// locked; this refuses a second start, stop or removal of the same
    /// instance meanwhile.
    busy: Mutex<HashMap<String, InstanceActivity>>,
    /// Held while the graphics card's room is checked and until the instance
    /// that was let in connects, so each check counts the starts before it.
    room: Mutex<Option<SpareRoom>>,
}

/// Limits how many instances sign in at once. Runs on the connections' threads,
/// so it does not lock the instance list.
fn sign_in_queue(platform: Arc<dyn Platform>) -> SignInQueue {
    let signed_in = move || {
        platform
            .sessions()
            .unwrap_or_default()
            .iter()
            .filter(|s| matches!(s.state, "Active" | "Disconnected"))
            .filter_map(|s| instance_from_account(&s.user))
            .collect()
    };
    SignInQueue::new(Box::new(signed_in), Limits::default())
}

/// Who has `name`'s session, of the PC's `sessions`.
fn session_use(name: &str, sessions: &[sessions::Session]) -> SessionUse {
    let mine = || {
        sessions
            .iter()
            .filter(|s| instance_from_account(&s.user).as_deref() == Some(name))
    };
    if mine().any(|s| s.state == "Active") {
        SessionUse::InUse
    } else if mine().any(|s| s.state == "Disconnected") {
        SessionUse::Free
    } else {
        SessionUse::Gone
    }
}

/// Looks at instances' sessions for the supervisor. Runs on the connections'
/// threads, so it does not lock the instance list.
fn session_look(platform: Arc<dyn Platform>) -> SessionLook {
    Arc::new(move |name| Some(session_use(name, &platform.sessions().ok()?)))
}

/// Marks an instance busy until dropped (see `InstanceManager::claim`).
struct Claim<'a> {
    busy: &'a Mutex<HashMap<String, InstanceActivity>>,
    name: String,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.name);
    }
}

/// How long after a failed try an account's Windows settings are tried again.
const RETRY_TUNING: Duration = Duration::from_secs(5 * 60);

/// What each instance's connection is wired to.
pub struct Wiring {
    pub frames: Arc<Frames>,
    pub inputs: Arc<Inputs>,
    pub outputs: Arc<Outputs>,
    pub graphics: nim_rdp::Graphics,
    pub roblox: Arc<Roblox>,
}

impl InstanceManager {
    pub fn open(
        data_dir: &Path,
        link: Arc<dyn Link>,
        recorder: Arc<Recorder>,
        recovery: Arc<Recovery>,
        wiring: Wiring,
    ) -> Result<Self, BoxError> {
        Self::open_with(
            data_dir,
            link,
            recorder,
            recovery,
            wiring,
            Arc::new(crate::platform::Windows),
        )
    }

    /// `open`, with `platform` making the Windows calls.
    pub fn open_with(
        data_dir: &Path,
        link: Arc<dyn Link>,
        recorder: Arc<Recorder>,
        recovery: Arc<Recovery>,
        wiring: Wiring,
        platform: Arc<dyn Platform>,
    ) -> Result<Self, BoxError> {
        let Wiring {
            frames,
            inputs,
            outputs,
            graphics,
            roblox,
        } = wiring;
        let secrets_dir = data_dir.join("secrets");
        fs::create_dir_all(&secrets_dir)?;
        platform.secure_folder(&secrets_dir, SECRETS_FOLDER_SDDL)?;
        let keys = crate::keys::Keys::open(secrets_dir.join("keys"))?;
        let config_path = data_dir.join("instances.toml");
        let instances = Instances::load_or_default(&config_path)?;
        // Runs on each connection's thread, so it must not lock `instances`.
        let observer: Observer = {
            let recorder = recorder.clone();
            Arc::new(move |name, event| {
                recorder.link(name, event);
                recovery.link(name, event);
            })
        };
        Ok(Self {
            config_path,
            secrets_dir,
            keys,
            instances: Mutex::new(instances),
            supervisor: Supervisor::new(link)
                .with_observer(observer)
                .with_gate(Arc::new(sign_in_queue(platform.clone())))
                .with_session_look(session_look(platform.clone())),
            recorder,
            frames,
            inputs,
            outputs,
            graphics,
            meters: Mutex::new(HashMap::new()),
            taps: Taps::default(),
            roblox,
            windows_tries: Mutex::default(),
            unanswered: Mutex::default(),
            platform,
            busy: Mutex::default(),
            room: Mutex::default(),
        })
    }

    /// Reconnects `name` and records its H.264 stream for `seconds` from the new
    /// connection's first key frame (see `Request::RecordStream`). Returns the file.
    pub fn record_stream(&self, name: &str, seconds: u32) -> Result<PathBuf, BoxError> {
        if !matches!(
            self.graphics,
            nim_rdp::Graphics::Pipeline { h264: Some(_), .. }
        ) {
            return Err("only H.264 streams are recorded: set the graphics mode to h264 (nexus-instance-manager-service graphics h264) and restart the service".into());
        }
        // Held until the new connection is made: nothing stops it meanwhile.
        let claim = self.claim(name, InstanceActivity::Reconnecting)?;
        if !self.lock().find(name).is_some_and(|i| i.running) {
            return Err(format!("{name} is not running").into());
        }
        // Only the open instance is read at the full rate; a preview's connection
        // is read rarely, which slows the server down to a few pictures a second.
        if !self.frames.is_open(name) {
            return Err(format!(
                "open {name} in the manager first: only the open instance runs at the full frame rate"
            )
            .into());
        }
        let folder = self
            .config_path
            .parent()
            .unwrap_or(Path::new("."))
            .join("captures");
        fs::create_dir_all(&folder)?;
        let path = folder.join(format!("{name}-{}.h264s", crate::history::now_ms()));
        let tap = self.taps.tap(name);
        tap.start(&path, seconds)?;
        // A new connection starts with a key frame.
        self.reconnect_claimed(&claim)?;
        drop(claim);
        info!(instance = name, path = %path.display(), seconds, "recording the H.264 stream");
        // Replies once the file is complete (this client's own thread waits).
        tap.wait()?;
        Ok(path)
    }

    /// `name`'s meter, created the first time.
    pub(crate) fn meter(&self, name: &str) -> Arc<LinkMeter> {
        self.meters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(name.to_owned())
            .or_default()
            .clone()
    }

    /// What `name`'s connection has received and decoded (see `Request::LinkStats`).
    pub fn link_stats(&self, name: &str, at_ms: i64) -> Result<LinkStats, BoxError> {
        if self.lock().find(name).is_none() {
            return Err(format!("no instance named {name}").into());
        }
        Ok(self.meter(name).snapshot(at_ms))
    }

    fn secret_path(&self, name: &str) -> PathBuf {
        secret_path(&self.secrets_dir, name)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Instances> {
        self.instances.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Changes `name`'s entry and saves the list.
    fn update(&self, name: &str, change: impl FnOnce(&mut InstanceConfig)) -> Result<(), BoxError> {
        let mut instances = self.lock();
        let mut updated = instances.clone();
        let instance = updated
            .find_mut(name)
            .ok_or_else(|| format!("there is no instance named {name}"))?;
        change(instance);
        updated.save(&self.config_path)?;
        *instances = updated;
        Ok(())
    }

    /// Writes the Windows settings into `name`'s account (making its profile
    /// first if it has none) when they are out of date and `[tuning] windows`
    /// is on. Settings Explorer reads at sign-in apply from the next sign-in.
    /// Tunes `name`'s account unless it is signing in now: a running
    /// instance that is not signed in yet is left for later, since loading
    /// its hive offline then would give its session a temporary profile.
    fn tune_windows(&self, name: &str) {
        let Some(account) = self.lock().find(name).map(|i| i.account.clone()) else {
            return;
        };
        let Some(sid) = self.platform.account_sid(&account) else {
            warn!(instance = name, "cannot tune the account: no SID");
            return;
        };
        let hold = nim_win::profiles::hold(&sid);
        // Checked with the hive held: a start waits for the hold before it
        // marks the instance running and signs it in.
        let running = self.lock().find(name).is_some_and(|i| i.running);
        if running && !self.signed_in(&account) {
            return;
        }
        self.tune_windows_held(name, &sid, &hold);
    }

    fn signed_in(&self, account: &str) -> bool {
        self.platform
            .sessions()
            .is_ok_and(|list| list.iter().any(|s| s.user.eq_ignore_ascii_case(account)))
    }

    fn tune_windows_held(&self, name: &str, sid: &str, hold: &nim_win::profiles::HiveHold) {
        let wanted = windows_fingerprint();
        let Some(instance) = self.lock().find(name).cloned() else {
            return;
        };
        if !self.roblox.tuning().windows || instance.windows_tuned == wanted {
            return;
        }
        self.windows_tries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(name.to_owned(), Instant::now());
        match crate::tuning::apply_windows(name, &instance.account, sid, hold) {
            Ok(()) => {
                if let Err(e) = self.update(name, |i| i.windows_tuned = wanted) {
                    warn!(instance = name, "cannot record the account's tuning: {e}");
                }
            }
            Err(e) => warn!(
                instance = name,
                "cannot tune the account's Windows settings: {e}"
            ),
        }
    }

    /// Ends the Windows programs in `SESSION_PROGRAMS_TO_END` in running
    /// instances' sessions, when `[tuning] windows` is on. Only instance
    /// sessions are touched; the console and other users' sessions never are.
    pub fn end_extra_programs(&self) {
        if !self.roblox.tuning().windows {
            return;
        }
        let accounts: Vec<(String, String)> = self
            .lock()
            .instances
            .iter()
            .filter(|i| i.running)
            .map(|i| (i.name.clone(), i.account.clone()))
            .collect();
        if accounts.is_empty() {
            return;
        }
        let Ok(list) = self.platform.sessions() else {
            return;
        };
        for (name, account) in accounts {
            let Some(session) = list
                .iter()
                .find(|s| s.user.eq_ignore_ascii_case(&account) && s.state == "Active")
            else {
                continue;
            };
            match sessions::end_processes(session.id, nim_core::tuning::SESSION_PROGRAMS_TO_END) {
                Ok(ended) if !ended.is_empty() => {
                    info!(
                        instance = name,
                        "ended Windows programs: {}",
                        ended.join(", ")
                    );
                }
                Ok(_) => {}
                Err(e) => warn!(instance = name, "cannot list the session's programs: {e}"),
            }
        }
    }

    /// Refuses to sign `name` in when the graphics card has no room for it:
    /// Windows would put its programs on another card or the CPU. Counts what
    /// the instances started before it will still open. The caller holds `room`
    /// and passes what is in it.
    fn check_room(&self, name: &str, spare: &mut Option<SpareRoom>) -> Result<(), BoxError> {
        if let Some(spare) = spare
            && spare.found.elapsed() < ROOM_LASTS
            && spare.programs >= INSTANCE_PROGRAMS
        {
            spare.programs -= INSTANCE_PROGRAMS;
            return Ok(());
        }
        let sessions = self.platform.sessions()?;
        let roblox = self.platform.roblox_sessions();
        let others: Vec<InstanceConfig> = self
            .lock()
            .instances
            .iter()
            .filter(|i| i.running && i.name != name)
            .cloned()
            .collect();
        let coming: usize = others
            .iter()
            .map(|i| {
                let session = sessions
                    .iter()
                    .find(|s| s.user.eq_ignore_ascii_case(&i.account));
                match (session, self.supervisor.state(&i.name)) {
                    // Roblox is still to open there.
                    (Some(s), _) => usize::from(i.launcher.is_some() && !roblox.contains(&s.id)),
                    // Not resumed yet: checked at its own turn.
                    (None, None) => 0,
                    (None, Some(_)) => INSTANCE_PROGRAMS,
                }
            })
            .sum();
        let needed = coming + INSTANCE_PROGRAMS;
        *spare = None;
        // Unknown room is no reason to refuse.
        let Some(room) = self.platform.graphics_room(needed + ROOM_AHEAD) else {
            return Ok(());
        };
        if let Some(programs) = room.checked_sub(needed) {
            *spare = Some(SpareRoom {
                found: Instant::now(),
                programs,
            });
            return Ok(());
        }
        Err(format!(
            "{name} was not started: the graphics card has no room for another instance now, so \
             Roblox would not run on it. Stop an instance, or close programs you don't need \
             (browsers, chat apps, games), then start it again"
        )
        .into())
    }

    /// Closes Roblox in every running instance's session, so settings waiting
    /// for it to close are written at once. Returns the instances it closed in.
    /// Only instance sessions are touched; the console and other users'
    /// sessions never are.
    pub fn close_roblox(&self) -> Vec<String> {
        let accounts: Vec<(String, String)> = self
            .lock()
            .instances
            .iter()
            .filter(|i| i.running)
            .map(|i| (i.name.clone(), i.account.clone()))
            .collect();
        let Ok(list) = self.platform.sessions() else {
            return Vec::new();
        };
        let mut closed = Vec::new();
        for (name, account) in accounts {
            let Some(session) = list
                .iter()
                .find(|s| s.user.eq_ignore_ascii_case(&account) && s.state == "Active")
            else {
                continue;
            };
            match sessions::end_processes(session.id, &["RobloxPlayerBeta.exe"]) {
                Ok(ended) if !ended.is_empty() => {
                    info!(instance = name, "closed Roblox for new settings");
                    self.roblox.undefer(&name);
                    closed.push(name);
                }
                Ok(_) => self.roblox.undefer(&name),
                Err(e) => warn!(instance = name, "cannot list the session's programs: {e}"),
            }
        }
        closed
    }

    /// Tunes the accounts whose Windows settings are out of date: stopped ones,
    /// and running ones whose session is signed in. One signing in right now is
    /// left for later, as its hive cannot be opened by the service and by
    /// Windows at the same time.
    pub fn tune_pending_windows(&self) {
        if !self.roblox.tuning().windows {
            return;
        }
        let wanted = windows_fingerprint();
        let due: Vec<_> = self
            .lock()
            .instances
            .iter()
            .filter(|i| i.windows_tuned != wanted)
            .map(|i| (i.name.clone(), i.account.clone(), i.running))
            .collect();
        if due.is_empty() {
            return;
        }
        let Ok(sessions) = self.platform.sessions() else {
            return;
        };
        for (name, account, running) in due {
            let tried = self
                .windows_tries
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&name)
                .is_some_and(|at| at.elapsed() < RETRY_TUNING);
            let signed_in = sessions.iter().any(|s| {
                s.user.eq_ignore_ascii_case(&account)
                    && matches!(s.state, "Active" | "Disconnected")
            });
            if tried || (running && !signed_in) {
                continue;
            }
            self.tune_windows(&name);
        }
    }

    /// The names of the running instances, read with the list locked briefly.
    fn running_names(&self) -> Vec<String> {
        self.lock()
            .instances
            .iter()
            .filter(|i| i.running)
            .map(|i| i.name.clone())
            .collect()
    }

    /// Reconnects the instances that were running when the service last stopped,
    /// until `stop` is set. Returns the thread doing it.
    pub fn resume(self: &Arc<Self>, stop: Arc<StopFlag>) -> Option<thread::JoinHandle<()>> {
        let wanted = self.running_names();
        if wanted.is_empty() {
            return None;
        }
        let this = self.clone();
        let spawned = thread::Builder::new()
            .name("resume".into())
            .spawn(move || this.resume_each(&wanted, &stop, RESUME_GAP, RESUME_WAIT));
        match spawned {
            Ok(thread) => Some(thread),
            Err(e) => {
                warn!("cannot start the resume thread: {e}");
                None
            }
        }
    }

    /// One at a time, each once the last is up: every connection starts a
    /// short-lived session, and every new session loads the GPU. Each is checked
    /// again under its claim: one stopped or removed meanwhile is skipped.
    fn resume_each(&self, wanted: &[String], stop: &StopFlag, gap: Duration, wait: Duration) {
        let mut first = true;
        for name in wanted {
            if !first && stop.wait_timeout(gap) {
                return;
            }
            if stop.is_set() {
                return;
            }
            first = false;
            let resumed = match self.claim(name, InstanceActivity::Starting) {
                // Not "reconnect": the supervisor has no connection for it yet.
                Ok(claim) => self.resume_claimed(&claim),
                // Being started, stopped or removed right now: that wins.
                Err(e) => {
                    info!(instance = name.as_str(), "not resumed: {e}");
                    false
                }
            };
            if !resumed {
                continue;
            }
            self.recorder.instance(
                name,
                EventKind::Started,
                Some("resumed after service start"),
            );
            let meter = self.meter(name);
            let started = Instant::now();
            while !meter.is_connected() && started.elapsed() < wait {
                if stop.wait_timeout(Duration::from_millis(250)) {
                    return;
                }
            }
        }
    }

    /// Connects a running instance as the service starts. One that has to sign in
    /// and finds no room on the graphics card is marked stopped instead.
    fn resume_claimed(&self, claim: &Claim<'_>) -> bool {
        let name = claim.name.as_str();
        let mut room = self.room.lock().unwrap_or_else(|e| e.into_inner());
        let signs_in = self.account(name).is_ok_and(|a| !self.signed_in(&a));
        if signs_in && let Err(e) = self.check_room(name, &mut room) {
            warn!("{e}");
            self.recorder
                .instance(name, EventKind::Failed, Some(&e.to_string()));
            let mut instances = self.lock();
            if let Err(e) = self.set_running(&mut instances, name, false) {
                warn!(instance = name, "cannot mark it stopped: {e}");
            }
            return false;
        }
        self.reconnect_claimed(claim).unwrap_or(false)
    }

    /// Reconnects every running instance, for settings the server reads when a
    /// connection is made. Returns how many reconnect. One being started,
    /// stopped or removed right now is left to that.
    pub fn reconnect_running(&self) -> usize {
        let mut count = 0;
        for name in self.running_names() {
            let done = self
                .claim(&name, InstanceActivity::Reconnecting)
                .and_then(|claim| self.reconnect_claimed(&claim));
            match done {
                Ok(true) => count += 1,
                Ok(false) => {}
                Err(e) => info!(instance = name.as_str(), "not reconnected: {e}"),
            }
        }
        count
    }

    /// Under `claim`: drops the instance's connection and makes a new one to its
    /// session, if it is still running. Returns whether it was.
    fn reconnect_claimed(&self, claim: &Claim<'_>) -> Result<bool, BoxError> {
        let name = claim.name.as_str();
        let (running, account, resolution) = {
            let instances = self.lock();
            let instance = instances
                .find(name)
                .ok_or_else(|| format!("there is no instance named {name}"))?;
            (
                instance.running,
                instance.account.clone(),
                instance.resolution,
            )
        };
        if !running {
            return Ok(false);
        }
        self.supervisor.stop(name);
        self.connect(claim, &account, resolution);
        Ok(true)
    }

    /// The graphics setting for `name`'s connection: one composing on the GPU
    /// presents to `name`'s presenter.
    fn graphics_for(&self, name: &str) -> nim_rdp::Graphics {
        match &self.graphics {
            nim_rdp::Graphics::Pipeline {
                h264,
                gpu: Some(_),
                pace_acks,
            } => nim_rdp::Graphics::Pipeline {
                h264: h264.clone(),
                gpu: Some(crate::serve::gpu_compositor(Some(
                    self.frames.presenter(name),
                ))),
                pace_acks: *pace_acks,
            },
            other => other.clone(),
        }
    }

    /// The graphics mode connections use, as the overlay names it.
    pub fn graphics_label(&self) -> &'static str {
        self.graphics.label()
    }

    /// Disconnects every instance without signing it out, so sessions keep running
    /// and are picked up again when the service restarts.
    pub fn disconnect_all(&self) {
        self.supervisor.stop_all();
    }

    /// Makes `claim`'s instance's connection. Only under its claim (see the
    /// module doc), with the list unlocked.
    fn connect(&self, claim: &Claim<'_>, account: &str, resolution: Resolution) {
        let name = claim.name.as_str();
        if let Err(e) = self.platform.allow_remote_desktop(account) {
            warn!(
                instance = name,
                "cannot let the account use Remote Desktop: {e}"
            );
        }
        if let Err(e) = self.platform.grant_remote_logon(account) {
            warn!(
                instance = name,
                "cannot grant the account Remote Desktop sign-in: {e}"
            );
        }
        if let Err(e) = self.platform.hide_from_sign_in(account) {
            warn!(instance = name, "cannot hide the account: {e}");
        }
        let secret = self.secret_path(name);
        let keys = self.keys.clone();
        let label = crate::keys::instance(name);
        let account = account.to_owned();
        let domain = std::env::var("COMPUTERNAME").ok();
        let frames = self.frames.sink(name);
        let input: Arc<dyn nim_rdp::InputSource> = self.inputs.queue(name);
        let clipboard = self.inputs.clipboard(name);
        let graphics = self.graphics_for(name);
        let output: Arc<dyn nim_rdp::OutputSwitch> = self.outputs.switch(name);
        let meter = self.meter(name);
        let tap: Arc<dyn nim_rdp::StreamTap> = self.taps.tap(name);
        let platform = self.platform.clone();
        let target: TargetSource = Box::new(move || {
            // Asked before each connection, and not at the start: the patch can go while
            // an instance runs, and come back while it waits.
            if let Some(why) = platform.sessions_refused() {
                return Err(LinkError::Setup(why));
            }
            let plain = keys
                .read(&label, &secret)
                .map_err(|e| LinkError::Setup(format!("cannot read the stored password: {e}")))?;
            let password = crate::keys::into_text(plain)
                .ok_or_else(|| LinkError::Setup("the stored password is corrupt".into()))?;
            Ok(Target {
                host: RDP_HOST.into(),
                port: crate::host::rdp_port(),
                username: account.clone(),
                domain: domain.clone(),
                password,
                width: resolution.width,
                height: resolution.height,
                frames: frames.clone(),
                input: Some(input.clone()),
                clipboard: Some(clipboard.clone()),
                graphics: graphics.clone(),
                output: Some(output.clone()),
                meter: Some(meter.clone()),
                tap: Some(tap.clone()),
            })
        });
        self.supervisor.start(name, target);
    }

    fn set_running(
        &self,
        instances: &mut Instances,
        name: &str,
        running: bool,
    ) -> Result<(), BoxError> {
        let mut updated = instances.clone();
        if let Some(instance) = updated.instances.iter_mut().find(|i| i.name == name) {
            instance.running = running;
        }
        updated.save(&self.config_path)?;
        *instances = updated;
        Ok(())
    }

    /// Changes `name`'s screen size. A running instance reconnects at the new size;
    /// its session, and everything in it, carries on.
    pub fn set_resolution(&self, name: &str, resolution: Resolution) -> Result<(), BoxError> {
        resolution.check()?;
        let mut instances = self.lock();
        let mut updated = instances.clone();
        let instance = updated
            .instances
            .iter_mut()
            .find(|i| i.name == name)
            .ok_or_else(|| format!("there is no instance named {name}"))?;
        if instance.resolution == resolution {
            return Ok(());
        }
        instance.resolution = resolution;
        let running = instance.running;
        updated.save(&self.config_path)?;
        *instances = updated;
        drop(instances);
        if running {
            // A start under way connects at the new size anyway; a stop or a
            // removal makes it moot.
            match self.claim(name, InstanceActivity::Reconnecting) {
                Ok(claim) => {
                    self.reconnect_claimed(&claim)?;
                }
                Err(e) => info!(instance = name, "not reconnected at the new size: {e}"),
            }
        }
        info!(
            instance = name,
            resolution = resolution.label().as_str(),
            "resolution changed"
        );
        Ok(())
    }

    /// Marks `name` busy with `activity` until the returned claim drops.
    /// Refuses if a start, stop, restart or removal of it is under way.
    fn claim(&self, name: &str, activity: InstanceActivity) -> Result<Claim<'_>, BoxError> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(current) = busy.get(name) {
            return Err(format!(
                "{name} is busy: it {}; try again when that is done",
                current.describe()
            )
            .into());
        }
        busy.insert(name.to_owned(), activity);
        Ok(Claim {
            busy: &self.busy,
            name: name.to_owned(),
        })
    }

    /// What is being done to `name` right now, if anything.
    #[cfg(test)]
    pub fn doing(&self, name: &str) -> Option<InstanceActivity> {
        self.busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .copied()
    }

    /// Opens the instance's session and keeps it connected, now and after restarts.
    pub fn start(&self, name: &str) -> Result<(), BoxError> {
        let claim = self.claim(name, InstanceActivity::Starting)?;
        self.start_claimed(&claim, true)
    }

    /// `needs_room`: refuses when the graphics card has no room for it. A restart
    /// takes the place the instance just left.
    fn start_claimed(&self, claim: &Claim<'_>, needs_room: bool) -> Result<(), BoxError> {
        let name = claim.name.as_str();
        let account = self
            .lock()
            .find(name)
            .map(|i| i.account.clone())
            .ok_or_else(|| format!("there is no instance named {name}"))?;
        // Held until the instance is marked running: no hive of the account
        // is loaded offline while it signs in (that gives a temporary profile).
        let sid = self.platform.account_sid(&account);
        let hold = sid.as_deref().map(nim_win::profiles::hold);
        // Tuned before it signs in, so the session starts with the settings.
        if let (Some(sid), Some(hold)) = (&sid, &hold)
            && !self.signed_in(&account)
        {
            self.tune_windows_held(name, sid, hold);
        }
        let mut room = self.room.lock().unwrap_or_else(|e| e.into_inner());
        if needs_room && !self.signed_in(&account) {
            self.check_room(name, &mut room)?;
        }
        self.platform.prepare_host();
        let resolution = {
            let mut instances = self.lock();
            let resolution = instances
                .find(name)
                .ok_or_else(|| format!("there is no instance named {name}"))?
                .resolution;
            self.set_running(&mut instances, name, true)?;
            resolution
        };
        drop(hold);
        self.recorder.instance(name, EventKind::Started, None);
        self.roblox.instance_started(name);
        self.connect(claim, &account, resolution);
        info!(instance = name, "started");
        Ok(())
    }

    /// The running instances' connections, for the frozen-session watch.
    pub fn activity(&self) -> Vec<(String, crate::freeze::Seen)> {
        use nim_rdp::OutputSwitch;
        let running: Vec<String> = self
            .lock()
            .instances
            .iter()
            .filter(|i| i.running)
            .map(|i| i.name.clone())
            .collect();
        running
            .into_iter()
            .map(|name| {
                let meter = self.meter(&name);
                let seen = crate::freeze::Seen {
                    connected: meter.is_connected(),
                    updates: meter.signs_of_life(),
                    suppressed: self.outputs.switch(&name).suppressed(),
                    dwm_crashes: meter.dwm_crashes(),
                };
                (name, seen)
            })
            .collect()
    }

    /// Which instances' screens the freeze watch finds stuck now.
    pub fn set_unanswered(&self, names: Vec<String>) {
        *self.unanswered.lock().unwrap_or_else(|e| e.into_inner()) = names;
    }

    /// Asks `name`'s connection for the whole screen again (the freeze watch's probe).
    pub fn request_refresh(&self, name: &str) {
        self.meter(name).request_refresh();
    }

    /// What `name`'s session and connection look like now, for deciding what a
    /// silent screen means. Only lists processes; none is opened.
    pub fn health(&self, name: &str) -> Health {
        let account = self.lock().find(name).map(|i| i.account.clone());
        let sessions = self.platform.sessions().ok();
        let sessions_known = account.is_some() && sessions.is_some();
        // The active one, should an old one be left beside it.
        let session = account.and_then(|account| {
            sessions?
                .into_iter()
                .filter(|s| s.user.eq_ignore_ascii_case(&account))
                .max_by_key(|s| s.state == "Active")
        });
        let processes = session
            .as_ref()
            .and_then(|s| sessions::process_names(s.id).ok());
        let has = |exe: &str| {
            processes
                .as_ref()
                .map(|list| list.iter().any(|p| p.eq_ignore_ascii_case(exe)))
        };
        Health {
            sessions_known,
            session: session.as_ref().map(|s| (s.id, s.state)),
            dwm: has("dwm.exe"),
            roblox: has("RobloxPlayerBeta.exe"),
            acks: self.meter(name).ack_state(),
            agent: self.meter(name).agent_state(),
        }
    }

    /// Drops `name`'s connection and makes a new one to the same session; the
    /// session and its programs carry on.
    pub fn reconnect(&self, name: &str, why: &str) -> Result<(), BoxError> {
        let claim = self.claim(name, InstanceActivity::Reconnecting)?;
        if !self.reconnect_claimed(&claim)? {
            return Err(format!("{name} is not running").into());
        }
        info!(instance = name, "reconnected: {why}");
        Ok(())
    }

    /// Stops and starts `name`: its session is signed out and signed in afresh.
    /// A sign-out that fails is recorded and the start goes ahead, so the
    /// instance is never left stopped (and unwatched) by a restart.
    pub fn restart(&self, name: &str, why: &str) -> Result<(), BoxError> {
        let claim = self.claim(name, InstanceActivity::Restarting)?;
        if let Err(e) = self.stop_claimed(name) {
            warn!(
                instance = name,
                "restart: sign-out failed, starting anyway: {e}"
            );
            self.recorder
                .instance(name, EventKind::SignOutFailed, Some(&e.to_string()));
        }
        self.start_claimed(&claim, false)?;
        info!(instance = name, "restarted: {why}");
        Ok(())
    }

    /// Disconnects the instance and signs its session out.
    pub fn stop(&self, name: &str) -> Result<(), BoxError> {
        let _claim = self.claim(name, InstanceActivity::Stopping)?;
        self.stop_claimed(name)
    }

    /// Marks `name` stopped, then disconnects and signs it out with the list
    /// unlocked: signing out can take seconds.
    fn stop_claimed(&self, name: &str) -> Result<(), BoxError> {
        let account = {
            let mut instances = self.lock();
            let account = instances
                .find(name)
                .ok_or_else(|| format!("there is no instance named {name}"))?
                .account
                .clone();
            self.set_running(&mut instances, name, false)?;
            account
        };
        self.recorder.instance(name, EventKind::Stopped, None);
        self.supervisor.stop(name);
        sign_out(self.platform.as_ref(), &account)?;
        info!(instance = name, "stopped");
        Ok(())
    }

    /// Queues keyboard and mouse for a running instance. Returns whether its session
    /// holds the pointer in place (see `nim_rdp::pointer_lock`).
    pub fn input(&self, name: &str, events: &[InputEvent]) -> Result<bool, BoxError> {
        if events.len() > MAX_INPUT_BATCH {
            return Err(format!("more than {MAX_INPUT_BATCH} input events at once").into());
        }
        let running = self.lock().find(name).is_some_and(|i| i.running);
        if !running {
            return Err(format!("{name} is not running").into());
        }
        Ok(self.inputs.send(name, events))
    }

    /// Offers `text` to a running instance's session to paste.
    pub fn offer_clipboard(&self, name: &str, text: &str) -> Result<(), BoxError> {
        let running = self.lock().find(name).is_some_and(|i| i.running);
        if !running {
            return Err(format!("{name} is not running").into());
        }
        self.inputs.clipboard(name).offer(text.to_owned());
        Ok(())
    }

    /// Offers files and folders to a running instance's session to paste.
    pub fn offer_files(
        &self,
        name: &str,
        files: Vec<nim_rdp::clipboard::LocalFile>,
    ) -> Result<(), BoxError> {
        let running = self.lock().find(name).is_some_and(|i| i.running);
        if !running {
            return Err(format!("{name} is not running").into());
        }
        self.inputs.clipboard(name).offer_files(files);
        Ok(())
    }

    /// How many copies `name`'s session made, and the last: text, files, or a
    /// picture.
    pub fn session_clipboard(&self, name: &str) -> Result<nim_rdp::Copied, BoxError> {
        if self.lock().find(name).is_none() {
            return Err(format!("there is no instance named {name}").into());
        }
        Ok(self.inputs.clipboard(name).copied())
    }

    /// Part of a file `name`'s session copied (see `SharedClipboard::fetch`).
    pub fn session_file_data(
        &self,
        name: &str,
        copy: u64,
        index: u32,
        offset: u64,
        length: u32,
    ) -> Result<Vec<u8>, BoxError> {
        let running = self.lock().find(name).is_some_and(|i| i.running);
        if !running {
            return Err(format!("{name} is not running").into());
        }
        let length = length.min(nim_core::clipboard::MAX_FILE_CHUNK);
        Ok(self
            .inputs
            .clipboard(name)
            .fetch(copy, index, offset, length)?)
    }

    /// Part of the picture `name`'s session copied (see
    /// `SharedClipboard::image_data`).
    pub fn session_image_data(
        &self,
        name: &str,
        copy: u64,
        offset: u64,
        length: u32,
    ) -> Result<Vec<u8>, BoxError> {
        if self.lock().find(name).is_none() {
            return Err(format!("there is no instance named {name}").into());
        }
        let length = length.min(nim_core::clipboard::MAX_FILE_CHUNK);
        Ok(self
            .inputs
            .clipboard(name)
            .image_data(copy, offset, length)?)
    }

    pub fn names(&self) -> Vec<String> {
        self.lock()
            .instances
            .iter()
            .map(|i| i.name.clone())
            .collect()
    }

    pub fn list(&self) -> Result<Vec<InstanceStatus>, BoxError> {
        let template_ready = self.roblox.template_ready();
        let unanswered = self
            .unanswered
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let instances = self.lock();
        let sessions = self.platform.sessions()?;
        Ok(instances
            .instances
            .iter()
            .map(|i| InstanceStatus {
                name: i.name.clone(),
                account: i.account.clone(),
                running: i.running,
                link: match self.supervisor.state(&i.name) {
                    None => LinkStatus::Stopped,
                    Some(LinkState::Queued) => LinkStatus::Queued,
                    Some(LinkState::Connecting) => LinkStatus::Connecting,
                    Some(LinkState::Connected) => LinkStatus::Connected,
                    Some(LinkState::Retrying { attempt, error }) => {
                        LinkStatus::Retrying { attempt, error }
                    }
                    Some(LinkState::Held { reason }) => LinkStatus::Held { reason },
                },
                session: sessions
                    .iter()
                    .find(|s| s.user.eq_ignore_ascii_case(&i.account))
                    .map(|s| SessionStatus {
                        id: s.id,
                        state: s.state.into(),
                    }),
                resolution: i.resolution,
                roblox: i.launcher.as_ref().map(|launcher| InstanceRoblox {
                    user: i
                        .roblox_user
                        .and_then(|id| instances.roblox_account(id))
                        .cloned(),
                    launcher: self
                        .roblox
                        .launcher(launcher)
                        .map_or_else(|| launcher.clone(), |l| l.name.clone()),
                    setup: self.roblox.state(&i.name).unwrap_or(
                        if i.roblox_sign_in && i.roblox_user.is_none() {
                            // Added to sign in inside it (protocols 28 to 31), and never did.
                            SetupState::Failed {
                                error: "added to sign in to Roblox inside the instance, which \
                                        NIM no longer does: remove it and add it again"
                                    .into(),
                            }
                        } else if i.roblox_skipped {
                            SetupState::Skipped
                        } else if i.roblox_installed
                            && (i.roblox_signed_in || i.roblox_user.is_none())
                        {
                            SetupState::Ready
                        } else if i.roblox_installed && !template_ready {
                            SetupState::NoTemplate
                        } else {
                            SetupState::Waiting
                        },
                    ),
                }),
                screen_unanswered: unanswered.contains(&i.name),
                activity: busy.get(&i.name).copied(),
            })
            .collect())
    }

    /// What the Add instance window offers (see `Request::RobloxOptions`).
    pub fn roblox_options(&self) -> RobloxOptions {
        RobloxOptions {
            launchers: self.roblox.launchers(),
            accounts: self.lock().roblox_accounts.clone(),
            template_ready: self.roblox.template_ready(),
        }
    }

    /// Running instances whose Roblox still needs installing, signing in now
    /// that there is a template, or its settings files written (again), with
    /// their session signed in and no setup running or failed.
    pub fn pending_setups(&self) -> Vec<Pending> {
        let template_ready = self.roblox.template_ready();
        let tuning = self.roblox.tuning();
        let wanted: Vec<_> = self
            .lock()
            .instances
            .iter()
            .filter(|i| i.running && !i.roblox_skipped)
            .filter_map(|i| {
                let launcher = i.launcher.clone()?;
                // Added to sign in inside it (protocols 28 to 31): shown as failed.
                if i.roblox_sign_in && i.roblox_user.is_none() {
                    return None;
                }
                let user_id = i.roblox_user;
                // Without an account there is no sign-in to write.
                let sign_in = user_id.is_some() && !(i.roblox_installed && i.roblox_signed_in);
                let print = tuning.roblox_fingerprint(&launcher);
                let tune = (print != 0 && i.roblox_tuned != print)
                    .then(|| tuning.roblox_files(&launcher).map(|files| (files, print)))
                    .flatten();
                let needed = !i.roblox_installed || (sign_in && template_ready) || tune.is_some();
                needed.then(|| Pending {
                    name: i.name.clone(),
                    account: i.account.clone(),
                    session: 0,
                    launcher,
                    user_id,
                    install: !i.roblox_installed,
                    sign_in,
                    signed_in_before: i.roblox_signed_in,
                    tune,
                })
            })
            .filter(|p| {
                let idle = matches!(self.roblox.state(&p.name), None | Some(SetupState::Waiting));
                // Settings files only: retried with Roblox closed, and once
                // Ready again.
                let only_tuning = !p.install && !(p.sign_in && template_ready);
                if only_tuning {
                    !self.roblox.deferred(&p.name)
                        && matches!(
                            self.roblox.state(&p.name),
                            None | Some(
                                SetupState::Waiting | SetupState::Ready | SetupState::NoTemplate
                            )
                        )
                } else {
                    idle
                }
            })
            .collect();
        if wanted.is_empty() {
            return Vec::new();
        }
        let Ok(sessions) = self.platform.sessions() else {
            return Vec::new();
        };
        // Where Roblox is open, settings files alone wait without a run: it
        // could only find Roblox open, and would show as installing meanwhile.
        let roblox_open = self.platform.roblox_sessions();
        wanted
            .into_iter()
            .filter_map(|mut pending| {
                let session = sessions.iter().find(|s| {
                    s.user.eq_ignore_ascii_case(&pending.account) && s.state == "Active"
                })?;
                pending.session = session.id;
                let only_tuning = !pending.install && !(pending.sign_in && template_ready);
                (!only_tuning || !roblox_open.contains(&session.id)).then_some(pending)
            })
            .collect()
    }

    /// Records a finished setup: the launcher is installed (`installed`, or it
    /// already was), whether Roblox was signed in, and the fingerprint of the
    /// settings files written (`tuned`; zero: none).
    pub fn mark_set_up(&self, name: &str, installed: bool, signed_in: bool, tuned: u32) {
        let mut instances = self.lock();
        let mut updated = instances.clone();
        let Some(instance) = updated.find_mut(name) else {
            return;
        };
        instance.roblox_installed |= installed;
        instance.roblox_signed_in |= signed_in;
        if tuned != 0 {
            instance.roblox_tuned = tuned;
        }
        match updated.save(&self.config_path) {
            Ok(()) => *instances = updated,
            Err(e) => warn!(instance = name, "cannot record the Roblox setup: {e}"),
        }
    }

    /// A new Roblox session for `name`'s account, for a browser on the manager's
    /// desktop (see `Request::BrowserSignIn`).
    pub fn browser_sign_in(
        &self,
        name: &str,
    ) -> Result<(nim_core::roblox::Secret, nim_core::roblox::RobloxUser), BoxError> {
        let (user_id, user) = {
            let instances = self.lock();
            let instance = instances
                .find(name)
                .ok_or_else(|| format!("there is no instance named {name}"))?;
            let user_id = instance
                .roblox_user
                .ok_or_else(|| format!("{name} has no Roblox account"))?;
            (user_id, instances.roblox_account(user_id).cloned())
        };
        let user = user.ok_or_else(|| format!("no saved Roblox account {user_id}"))?;
        let cookie = self.roblox.browser_session(user_id)?;
        Ok((cookie, user))
    }

    /// Leaves Roblox out of `name` after its installer failed: nothing is installed
    /// there, on later starts either, until [`Self::retry_setup`].
    pub fn skip_setup(&self, name: &str) -> Result<(), BoxError> {
        // Between setup runs only: one that ends now would mark it installed.
        if self.roblox.state(name).is_some_and(|s| s.busy()) {
            return Err(format!("{name}'s setup is running").into());
        }
        {
            let mut instances = self.lock();
            let mut updated = instances.clone();
            let instance = updated
                .find_mut(name)
                .ok_or_else(|| format!("there is no instance named {name}"))?;
            if instance.launcher.is_none() || instance.roblox_installed {
                return Err(format!("{name} has no Roblox setup to skip").into());
            }
            instance.roblox_skipped = true;
            updated.save(&self.config_path)?;
            *instances = updated;
        }
        self.roblox.clear_state(name);
        info!(instance = name, "Roblox left out by the person");
        Ok(())
    }

    /// Sets Roblox up again: installs the launcher (`launcher` instead of its own from
    /// now on, when given) and writes the sign-in anew.
    pub fn retry_setup(&self, name: &str, launcher: Option<&str>) -> Result<(), BoxError> {
        let instance = self
            .lock()
            .find(name)
            .cloned()
            .ok_or_else(|| format!("there is no instance named {name}"))?;
        if instance.launcher.is_none() {
            return Err(format!("{name} has no Roblox to set up").into());
        }
        if !instance.running {
            return Err(format!("start {name} first: Roblox is set up inside its session").into());
        }
        if self.roblox.state(name).is_some_and(|s| s.busy()) {
            return Err(format!("{name}'s setup is already running").into());
        }
        if let Some(launcher) = launcher
            && self.roblox.launcher(launcher).is_none()
        {
            return Err(format!("there is no launcher {launcher} in service.toml").into());
        }
        {
            let mut instances = self.lock();
            let mut updated = instances.clone();
            if let Some(instance) = updated.find_mut(name) {
                instance.roblox_installed = false;
                instance.roblox_signed_in = false;
                instance.roblox_skipped = false;
                instance.roblox_tuned = 0;
                if let Some(launcher) = launcher {
                    instance.launcher = Some(launcher.to_owned());
                }
            }
            updated.save(&self.config_path)?;
            *instances = updated;
        }
        self.roblox.clear_state(name);
        Ok(())
    }

    /// Asks the server to stop (or resume) sending `name`'s screen (see
    /// `Request::SetOutput`).
    pub fn set_output(&self, name: &str, suppressed: bool) -> Result<(), BoxError> {
        if self.lock().find(name).is_none() {
            return Err(format!("no instance named {name}").into());
        }
        self.outputs.set(name, suppressed);
        info!(instance = name, suppressed, "screen output switched");
        Ok(())
    }

    /// Opens the private server `link` points to in `name`'s session, as its
    /// account: Windows hands the `roblox://` deep link to the launcher installed
    /// there, which starts Roblox and joins the server.
    pub fn join_server(&self, name: &str, link: &str) -> Result<(), BoxError> {
        let deep_link = nim_core::roblox::server_deep_link(link)?;
        let account = self
            .lock()
            .find(name)
            .map(|i| i.account.clone())
            .ok_or_else(|| format!("no instance named {name}"))?;
        let session = self
            .platform
            .sessions()?
            .into_iter()
            .find(|s| s.user.eq_ignore_ascii_case(&account))
            .ok_or_else(|| format!("{name} has no signed-in session: start it first"))?;
        let windows = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        let opener = Path::new(&windows).join("System32").join("rundll32.exe");
        let pid = nim_win::launch::run_as_session_user(
            session.id,
            &opener,
            &["url.dll,FileProtocolHandler".to_string(), deep_link],
        )?;
        info!(
            instance = name,
            session = session.id,
            pid,
            "opened a private server in the session"
        );
        Ok(())
    }

    /// Starts `program` in `name`'s session as its account (see `Request::RunInSession`).
    pub fn run_in_session(
        &self,
        name: &str,
        program: &str,
        args: &[String],
    ) -> Result<u32, BoxError> {
        let path = Path::new(program);
        if !path.is_absolute() || !path.is_file() {
            return Err(format!("{program} is not a program file").into());
        }
        let account = self
            .lock()
            .find(name)
            .map(|i| i.account.clone())
            .ok_or_else(|| format!("no instance named {name}"))?;
        let session = self
            .platform
            .sessions()?
            .into_iter()
            .find(|s| s.user.eq_ignore_ascii_case(&account))
            .ok_or_else(|| format!("{name} has no signed-in session"))?;
        let pid = nim_win::launch::run_as_session_user(session.id, path, args)?;
        info!(
            instance = name,
            session = session.id,
            pid,
            program,
            "started a program in the session"
        );
        Ok(pid)
    }

    /// The instance's Windows account.
    fn account(&self, name: &str) -> Result<String, BoxError> {
        self.lock()
            .find(name)
            .map(|i| i.account.clone())
            .ok_or_else(|| format!("there is no instance named {name}").into())
    }

    fn stored_password(&self, name: &str) -> Result<Zeroizing<String>, BoxError> {
        let plain = self
            .keys
            .read(&crate::keys::instance(name), &self.secret_path(name))
            .map_err(|e| format!("cannot read the stored password: {e}"))?;
        crate::keys::into_text(plain).ok_or_else(|| "the stored password is corrupt".into())
    }

    /// The password of the instance's Windows account, for the manager to show.
    pub fn password(&self, name: &str) -> Result<Secret, BoxError> {
        self.account(name)?;
        let mut password = self.stored_password(name)?;
        info!(instance = name, "password given to the manager");
        Ok(Secret::new(std::mem::take(&mut *password)))
    }

    /// Gives the instance's Windows account `password`, or a generated one, and
    /// stores it. The session, if there is one, carries on; the next connection
    /// signs in with the new password. Returns a warning for what did not come
    /// along.
    pub fn change_password(
        &self,
        name: &str,
        password: Option<&Secret>,
    ) -> Result<Option<String>, BoxError> {
        let new = new_password(password)?;
        let _claim = self.claim(name, InstanceActivity::ChangingPassword)?;
        let account = self.account(name)?;
        let old = self
            .stored_password(name)
            .inspect_err(|e| warn!(instance = name, "{e}; the password is reset"))
            .ok();
        let kept = self.replace_password(name, &account, old.as_ref(), &new)?;
        info!(instance = name, kept, "password changed");
        let mut warnings = Vec::new();
        if !kept {
            warnings.push(format!(
                "Windows had to reset the password, so sign-ins saved inside {name} may be \
                 lost. If Roblox asks to sign in there, use Set up Roblox again in its menu"
            ));
        }
        if let Err(e) = crate::host::console_autologon_password_changed(name) {
            warn!(instance = name, "automatic logon after a new password: {e}");
            warnings.push(format!(
                "the console's automatic logon still has the old password: {e}"
            ));
        }
        Ok((!warnings.is_empty()).then(|| warnings.join("; ")))
    }

    /// Changes the password in Windows, then the stored one; if that cannot be
    /// written, Windows gets `old` back, so the two never differ. Returns
    /// `Platform::set_password`'s answer.
    fn replace_password(
        &self,
        name: &str,
        account: &str,
        old: Option<&Zeroizing<String>>,
        new: &str,
    ) -> Result<bool, BoxError> {
        let old = old.map(|old| old.as_str());
        let kept = self.platform.set_password(account, old, new)?;
        let Err(e) = self.keys.write(
            &crate::keys::instance(name),
            &self.secret_path(name),
            new.as_bytes(),
        ) else {
            return Ok(kept);
        };
        warn!(instance = name, "cannot store the new password: {e}");
        let back = match old {
            Some(old) => self.platform.set_password(account, Some(new), old),
            None => Err("the old password is not known".into()),
        };
        Err(match back {
            Ok(_) => format!("cannot store the new password, so the old one was kept: {e}"),
            Err(back) => format!(
                "cannot store the new password ({e}) or put the old one back ({back}): \
                 {name} cannot sign in until its password is changed again"
            ),
        }
        .into())
    }

    /// Creates the instance and, with Roblox, starts it. Its account gets
    /// `password`, or a generated one. Returns a warning when it was created but
    /// could not be started.
    pub fn add(
        &self,
        name: &str,
        roblox: Option<&NewRoblox>,
        resolution: Option<Resolution>,
        password: Option<&Secret>,
    ) -> Result<Option<String>, BoxError> {
        validate_name(name)?;
        let password = new_password(password)?;
        if let Some(resolution) = resolution {
            resolution.check()?;
        }
        if self.lock().find(name).is_some() {
            return Err(format!("an instance named {name} already exists").into());
        }
        // Before anything is created: a sign-in Roblox refuses leaves nothing behind.
        let roblox = match roblox {
            Some(choice) => {
                let launcher = self
                    .roblox
                    .launcher(&choice.launcher)
                    .ok_or_else(|| format!("there is no launcher {}", choice.launcher))?
                    .id
                    .clone();
                let user = match &choice.sign_in {
                    SignIn::Later => None,
                    SignIn::New {
                        cookie,
                        alternatives,
                    } => {
                        let (user, keep) = self
                            .roblox
                            .check_any(std::iter::once(cookie).chain(alternatives))?;
                        self.roblox.keep(user.id, &keep)?;
                        info!(instance = name, "Roblox sign-in kept");
                        Some(user)
                    }
                    SignIn::Saved { user_id } => Some(
                        self.lock()
                            .roblox_account(*user_id)
                            .cloned()
                            .ok_or_else(|| format!("no saved Roblox account {user_id}"))?,
                    ),
                };
                Some((launcher, user))
            }
            None => None,
        };
        // Reserves the name: the account is made with the list unlocked.
        let claim = self.claim(name, InstanceActivity::Starting)?;
        if self.lock().find(name).is_some() {
            return Err(format!("an instance named {name} already exists").into());
        }
        let account = account_name(name);
        self.platform
            .create_account(&account, &password, &format!("NIM instance {name}"))?;
        let result = (|| -> Result<(), BoxError> {
            self.platform.allow_remote_desktop(&account)?;
            self.platform.hide_from_sign_in(&account)?;
            self.keys.write(
                &crate::keys::instance(name),
                &self.secret_path(name),
                password.as_bytes(),
            )?;
            let mut instances = self.lock();
            if instances.find(name).is_some() {
                return Err(format!("an instance named {name} already exists").into());
            }
            let mut updated = instances.clone();
            updated.instances.push(InstanceConfig {
                name: name.into(),
                account: account.clone(),
                running: false,
                resolution: resolution.unwrap_or(nim_core::view::NEW_INSTANCE_RESOLUTION),
                launcher: roblox.as_ref().map(|(launcher, _)| launcher.clone()),
                roblox_user: roblox
                    .as_ref()
                    .and_then(|(_, user)| user.as_ref())
                    .map(|user| user.id),
                roblox_installed: false,
                roblox_signed_in: false,
                roblox_skipped: false,
                roblox_sign_in: false,
                windows_tuned: 0,
                roblox_tuned: 0,
            });
            if let Some((_, Some(user))) = &roblox {
                updated.roblox_accounts.retain(|a| a.id != user.id);
                updated.roblox_accounts.push(user.clone());
            }
            updated.save(&self.config_path)?;
            *instances = updated;
            Ok(())
        })();
        drop(password);
        if let Err(e) = result {
            warn!(instance = name, "add failed, rolling back: {e}");
            let _ = fs::remove_file(self.secret_path(name));
            self.keys.forget(&crate::keys::instance(name));
            let _ = self.platform.show_on_sign_in(&account);
            if let Some(sid) = self.platform.account_sid(&account) {
                let _ = self.platform.forget_remote_desktop(&sid);
            }
            let _ = self.platform.delete_account(&account);
            return Err(e);
        }
        drop(claim);
        info!(
            instance = name,
            account = account.as_str(),
            "instance added"
        );
        self.tune_windows(name);
        if roblox.is_some() {
            // Its session signs in, then `roblox::run` sets Roblox up there.
            self.roblox.set_state(name, SetupState::Waiting);
            if let Err(e) = self.start(name) {
                warn!(instance = name, "added, but could not start: {e}");
                self.roblox.clear_state(name);
                return Ok(Some(format!(
                    "{name} was added but could not be started: {e}. Start it from its page."
                )));
            }
        }
        Ok(None)
    }

    /// Signs out the instance's session, then deletes its account, profile, stored
    /// password and entry. Returns a warning for parts that could not be removed.
    /// The list is locked only to mark the instance stopped and to drop its
    /// entry at the end: signing out and deleting the profile take seconds.
    pub fn remove(&self, name: &str) -> Result<Option<String>, BoxError> {
        let _claim = self.claim(name, InstanceActivity::Removing)?;
        // Stopped first, so nothing reconnects it or sets Roblox up meanwhile.
        let instance = {
            let mut instances = self.lock();
            let Some(instance) = instances.find(name).cloned() else {
                return Err(format!("there is no instance named {name}").into());
            };
            if instance.running {
                self.set_running(&mut instances, name, false)?;
            }
            instance
        };
        self.recorder
            .instance(name, EventKind::Stopped, Some("removed"));
        self.supervisor.stop(name);
        self.frames.remove(name);
        self.inputs.remove(name);
        self.outputs.remove(name);
        self.meters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        self.taps.remove(name);
        self.roblox.clear_state(name);
        sign_out(self.platform.as_ref(), &instance.account)?;

        let sid = self.platform.account_sid(&instance.account);
        self.platform.delete_account(&instance.account)?;
        if let Err(e) = self.platform.show_on_sign_in(&instance.account) {
            warn!(instance = name, "sign-in list entry not removed: {e}");
        }
        let mut warning = None;
        if let Some(sid) = &sid {
            self.platform.forget_profile(sid);
            if let Err(e) = self.platform.forget_remote_desktop(sid) {
                warn!(instance = name, "Remote Desktop access not taken back: {e}");
            }
        }
        self.windows_tries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        if let Some(sid) = sid
            && let Err(e) = delete_profile_with_retry(self.platform.as_ref(), &sid)
        {
            warn!(instance = name, "profile not deleted: {e}");
            warning = Some(format!(
                "the account was removed but its profile folder was not ({e}); delete it under System Properties > Advanced > User Profiles"
            ));
        }
        match fs::remove_file(self.secret_path(name)) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.keys.forget(&crate::keys::instance(name));
        {
            let mut instances = self.lock();
            let mut updated = instances.clone();
            updated.instances.retain(|i| i.name != name);
            updated.save(&self.config_path)?;
            *instances = updated;
        }
        crate::host::console_autologon_instance_removed(name);
        info!(instance = name, "instance removed");
        Ok(warning)
    }
}

/// `chosen`, checked, or a generated password.
fn new_password(chosen: Option<&Secret>) -> Result<Zeroizing<String>, BoxError> {
    if let Some(chosen) = chosen {
        validate_password(chosen.expose()).map_err(|e| format!("password: {e}"))?;
        return Ok(Zeroizing::new(chosen.expose().to_owned()));
    }
    let random = secrets::random_bytes(512)?;
    let mut bytes = random.iter().copied().cycle();
    Ok(Zeroizing::new(generate_password(|| {
        bytes.next().unwrap_or(0)
    })))
}

fn secret_path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.bin"))
}

/// Signs out every session of `account` and waits for each to end.
pub(crate) fn sign_out(platform: &dyn Platform, account: &str) -> Result<(), BoxError> {
    for session in platform
        .sessions()?
        .iter()
        .filter(|s| s.user.eq_ignore_ascii_case(account))
    {
        platform.log_off(session.id)?;
    }
    Ok(())
}

/// The profile stays loaded for a moment after sign-out, so retry briefly.
pub(crate) fn delete_profile_with_retry(platform: &dyn Platform, sid: &str) -> Result<(), String> {
    let mut last = Ok(());
    for _ in 0..10 {
        last = platform.delete_profile(sid).map_err(|e| e.to_string());
        if last.is_ok() {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    last
}

#[cfg(test)]
#[path = "instances_tests.rs"]
mod tests;
#[cfg(test)]
#[path = "windows_home_tests.rs"]
mod windows_home_tests;
