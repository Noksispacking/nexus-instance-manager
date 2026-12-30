//! Start, stop, restart and remove with a fake `Platform`: no Windows accounts,
//! sessions or privileges are touched.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use nim_core::stop::StopFlag;
use nim_core::tuning::Tuning;
use nim_win::sessions::Session;

use super::*;
use crate::platform::Platform;

/// Accounts and sessions kept in memory, with each call recorded.
#[derive(Default)]
struct Fake {
    state: Mutex<FakeState>,
    /// While set, `delete_profile` waits for a message (or the sender to drop).
    profile_gate: Mutex<Option<mpsc::Receiver<()>>>,
    /// Told when `delete_profile` starts waiting at the gate.
    profile_waiting: Mutex<Option<mpsc::Sender<()>>>,
}

#[derive(Default)]
struct FakeState {
    accounts: BTreeSet<String>,
    /// (session id, account)
    sessions: Vec<(u32, String)>,
    profiles: BTreeSet<String>,
    calls: Vec<String>,
    /// Each account's password, as Windows would have it.
    passwords: HashMap<String, String>,
    /// While set, Windows refuses new passwords.
    password_fails: bool,
    /// While set, signing a session out fails.
    log_off_fails: bool,
    /// Sessions Roblox is open in.
    roblox_open: Vec<u32>,
    /// How many more programs the graphics card takes, if that can be told.
    card_room: Option<usize>,
    /// Each number of programs room was asked for.
    room_asked: Vec<usize>,
    /// Why no instance may connect.
    refused: Option<String>,
    /// While set, Windows refuses to let accounts use Remote Desktop.
    remote_desktop_fails: bool,
}

impl Fake {
    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        self.state.lock().unwrap()
    }

    fn record(&self, call: String) {
        self.state().calls.push(call);
    }

    fn sign_in(&self, account: &str, id: u32) {
        self.state().sessions.push((id, account.to_owned()));
    }

    fn calls(&self) -> Vec<String> {
        self.state().calls.clone()
    }
}

fn sid_of(account: &str) -> String {
    format!("S-1-5-21-{account}")
}

type Error = Box<dyn std::error::Error + Send + Sync>;

impl Platform for Fake {
    fn secure_folder(&self, _: &Path, _: &str) -> Result<(), Error> {
        Ok(())
    }

    fn sessions(&self) -> Result<Vec<Session>, Error> {
        Ok(self
            .state()
            .sessions
            .iter()
            .map(|(id, user)| Session {
                id: *id,
                state: "Active",
                user: user.clone(),
                logon_ms: None,
            })
            .collect())
    }

    fn roblox_sessions(&self) -> Vec<u32> {
        self.state().roblox_open.clone()
    }

    fn log_off(&self, id: u32) -> Result<(), Error> {
        let mut state = self.state();
        if state.log_off_fails {
            state.calls.push(format!("log_off {id} failed"));
            return Err("cannot sign out".into());
        }
        state.sessions.retain(|(s, _)| *s != id);
        state.calls.push(format!("log_off {id}"));
        Ok(())
    }

    fn create_account(&self, name: &str, password: &str, _: &str) -> Result<(), Error> {
        let mut state = self.state();
        state.passwords.insert(name.into(), password.into());
        state.accounts.insert(name.to_owned());
        state.profiles.insert(sid_of(name));
        state.calls.push(format!("create {name}"));
        Ok(())
    }

    fn set_password(&self, name: &str, old: Option<&str>, new: &str) -> Result<bool, Error> {
        let mut state = self.state();
        if state.password_fails {
            return Err("refused".into());
        }
        let known = old.is_some() && state.passwords.get(name).map(String::as_str) == old;
        state.passwords.insert(name.into(), new.into());
        Ok(known)
    }

    fn delete_account(&self, name: &str) -> Result<(), Error> {
        let mut state = self.state();
        if !state.accounts.remove(name) {
            return Err(format!("no account {name}").into());
        }
        state.calls.push(format!("delete {name}"));
        Ok(())
    }

    fn account_sid(&self, name: &str) -> Option<String> {
        self.state().accounts.contains(name).then(|| sid_of(name))
    }

    fn allow_remote_desktop(&self, name: &str) -> Result<(), Error> {
        if self.state().remote_desktop_fails {
            return Err("refused".into());
        }
        self.record(format!("allow_rdp {name}"));
        Ok(())
    }

    fn forget_remote_desktop(&self, sid: &str) -> Result<(), Error> {
        self.record(format!("forget_rdp {sid}"));
        Ok(())
    }

    fn grant_remote_logon(&self, name: &str) -> Result<(), Error> {
        self.record(format!("grant {name}"));
        Ok(())
    }

    fn revoke_rights(&self, name: &str) -> Result<(), Error> {
        self.record(format!("revoke {name}"));
        Ok(())
    }

    fn hide_from_sign_in(&self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    fn show_on_sign_in(&self, _: &str) -> Result<(), Error> {
        Ok(())
    }

    fn delete_profile(&self, sid: &str) -> Result<(), Error> {
        let gate = self.profile_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            if let Some(waiting) = self.profile_waiting.lock().unwrap().take() {
                let _ = waiting.send(());
            }
            let _ = gate.recv();
        }
        let mut state = self.state();
        state.profiles.remove(sid);
        state.calls.push(format!("delete_profile {sid}"));
        Ok(())
    }

    fn forget_profile(&self, _: &str) {}

    fn prepare_host(&self) {
        self.record("prepare_host".into());
    }

    fn sessions_refused(&self) -> Option<String> {
        self.state().refused.clone()
    }

    fn graphics_room(&self, programs: usize) -> Option<usize> {
        let mut state = self.state();
        state.room_asked.push(programs);
        state.card_room.map(|room| room.min(programs))
    }
}

/// A connection that is never made: the fake accounts have no stored password,
/// so the supervisor keeps retrying until it is stopped.
struct NoLink;

impl Link for NoLink {
    fn run(&self, _: &nim_rdp::Target, _: &StopFlag, _: &mut dyn FnMut()) -> Result<(), LinkError> {
        Err(LinkError::Setup("no connection in tests".into()))
    }
}

/// A fresh data folder, removed when dropped.
struct Folder(PathBuf);

impl Folder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let path = std::env::temp_dir().join(format!(
            "nim-instances-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A manager over `fake` with the instances `names` (stopped, with accounts
/// `nim-<name>` and a stored password file).
fn manager(folder: &Folder, fake: &Arc<Fake>, names: &[&str]) -> InstanceManager {
    let dir = &folder.0;
    let mut list = Instances::default();
    fs::create_dir_all(dir.join("secrets")).unwrap();
    for name in names {
        let account = account_name(name);
        fake.state().accounts.insert(account.clone());
        fake.state().profiles.insert(sid_of(&account));
        fs::write(secret_path(&dir.join("secrets"), name), b"sealed").unwrap();
        list.instances.push(InstanceConfig {
            name: (*name).into(),
            account,
            running: false,
            resolution: nim_core::view::NEW_INSTANCE_RESOLUTION,
            launcher: None,
            roblox_user: None,
            roblox_installed: false,
            roblox_signed_in: false,
            roblox_skipped: false,
            roblox_sign_in: false,
            windows_tuned: 0,
            roblox_tuned: 0,
        });
    }
    list.save(&dir.join("instances.toml")).unwrap();
    let recorder = Arc::new(Recorder::open(&dir.join("history.db")));
    let recovery = Recovery::new(recorder.clone());
    let tuning = Tuning {
        windows: false,
        ..Tuning::default()
    };
    let roblox = Arc::new(Roblox::unsecured(dir, tuning).unwrap());
    InstanceManager::open_with(
        dir,
        Arc::new(NoLink),
        recorder,
        recovery,
        Wiring {
            frames: Arc::new(Frames::new(&[])),
            inputs: Arc::new(Inputs::default()),
            outputs: Arc::new(Outputs::default()),
            graphics: nim_rdp::Graphics::Bitmaps,
            roblox,
        },
        fake.clone(),
    )
    .unwrap()
}

fn saved(folder: &Folder) -> Instances {
    Instances::load_or_default(&folder.0.join("instances.toml")).unwrap()
}

#[test]
fn start_marks_running_and_connects() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);

    manager.start("one").unwrap();

    assert!(saved(&folder).find("one").unwrap().running);
    assert!(manager.supervisor.state("one").is_some());
    let calls = fake.calls();
    assert!(calls.contains(&"prepare_host".to_string()));
    assert!(calls.contains(&"allow_rdp nim-one".to_string()));
    assert!(calls.contains(&"grant nim-one".to_string()));
    assert_eq!(manager.doing("one"), None);
    manager.disconnect_all();
}

#[test]
fn a_full_graphics_card_refuses_a_start_but_not_a_restart() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one", "two"]);
    // Enough for one instance, not for two.
    fake.state().card_room = Some(INSTANCE_PROGRAMS + 5);
    manager.start("one").unwrap();

    let error = manager.start("two").unwrap_err().to_string();

    assert!(error.contains("graphics card"), "{error}");
    assert!(!saved(&folder).find("two").unwrap().running);
    assert!(manager.supervisor.state("two").is_none());
    // The second start counts what the first will still open.
    let asked = fake.state().room_asked.clone();
    assert_eq!(asked[1], asked[0] + INSTANCE_PROGRAMS);

    fake.sign_in("nim-one", 7);
    manager.restart("one", "test").unwrap();
    assert!(saved(&folder).find("one").unwrap().running);
    // Its session is still there: connecting to it opens nothing new.
    fake.sign_in("nim-two", 8);
    manager.start("two").unwrap();
    manager.disconnect_all();
}

#[test]
fn room_found_ahead_serves_the_next_starts() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let names = ["a", "b", "c", "d", "e"];
    let manager = manager(&folder, &fake, &names);
    fake.state().card_room = Some(1000);
    for name in names {
        manager.start(name).unwrap();
    }
    // The first check covers four starts; the fifth looks again.
    assert_eq!(fake.state().room_asked.len(), 2);
    manager.disconnect_all();
}

#[test]
fn nothing_connects_without_the_remote_desktop_patch() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    fake.state().refused = Some("the patch is off".into());
    manager.start("one").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let said = match manager.supervisor.state("one") {
            Some(LinkState::Retrying { error, .. }) => error,
            other => format!("{other:?}"),
        };
        if said.contains("the patch is off") {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{said}");
        std::thread::sleep(Duration::from_millis(10));
    }
    manager.disconnect_all();
}

#[test]
fn start_of_a_missing_instance_fails() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &[]);
    assert!(manager.start("ghost").is_err());
    assert_eq!(manager.doing("ghost"), None);
}

#[test]
fn stop_disconnects_and_signs_out_only_its_sessions() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one", "two"]);
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 3);
    fake.sign_in("nim-two", 4);

    manager.stop("one").unwrap();

    assert!(!saved(&folder).find("one").unwrap().running);
    assert!(manager.supervisor.state("one").is_none());
    let calls = fake.calls();
    assert!(calls.contains(&"log_off 3".to_string()));
    assert!(!calls.contains(&"log_off 4".to_string()));
    assert_eq!(fake.state().sessions, vec![(4, "nim-two".to_string())]);
}

#[test]
fn restart_signs_out_then_connects_again() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 7);

    manager.restart("one", "test").unwrap();

    let calls = fake.calls();
    let logged_off = calls.iter().position(|c| c == "log_off 7").unwrap();
    let reconnected = calls
        .iter()
        .rposition(|c| c == "allow_rdp nim-one")
        .unwrap();
    assert!(logged_off < reconnected);
    assert!(saved(&folder).find("one").unwrap().running);
    assert!(manager.supervisor.state("one").is_some());
    assert_eq!(manager.doing("one"), None);
    manager.disconnect_all();
}

/// A restart whose sign-out fails still starts the instance, and says so in
/// the history.
#[test]
fn restart_starts_even_if_sign_out_fails() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 7);
    fake.state().log_off_fails = true;

    manager.restart("one", "test").unwrap();

    assert!(fake.calls().contains(&"log_off 7 failed".to_string()));
    assert!(saved(&folder).find("one").unwrap().running);
    assert!(manager.supervisor.state("one").is_some());
    assert_eq!(manager.doing("one"), None);
    let kinds: Vec<EventKind> = manager
        .recorder
        .recent(100)
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&EventKind::SignOutFailed), "{kinds:?}");
    manager.disconnect_all();
}

/// A setup that failed is tried again once the instance starts; one that
/// was running when it restarted no longer counts, and clears its state when
/// it ends so the next check sets the instance up afresh.
#[test]
fn starting_resets_a_failed_or_interrupted_setup() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    let roblox = manager.roblox.clone();

    roblox.set_state(
        "one",
        SetupState::Failed {
            error: "ended without finishing".into(),
        },
    );
    manager.start("one").unwrap();
    assert_eq!(roblox.state("one"), None);

    // Run 1 is installing when the instance restarts.
    roblox.begin("one", 1, SetupState::Installing);
    manager.restart("one", "test").unwrap();
    assert_eq!(roblox.state("one"), Some(SetupState::Installing));
    roblox.report("one", 1, SetupState::Downloading);
    assert_eq!(roblox.state("one"), Some(SetupState::Installing));
    roblox.report(
        "one",
        1,
        SetupState::Failed {
            error: "session ended".into(),
        },
    );
    assert_eq!(roblox.state("one"), None);

    // Run 2 replaces it; a late report of run 1 is dropped.
    roblox.begin("one", 2, SetupState::Downloading);
    roblox.report(
        "one",
        1,
        SetupState::Failed {
            error: "late".into(),
        },
    );
    assert_eq!(roblox.state("one"), Some(SetupState::Downloading));
    roblox.report("one", 2, SetupState::Ready);
    assert_eq!(roblox.state("one"), Some(SetupState::Ready));
    manager.disconnect_all();
}

/// The person opened Roblox while it was set up, so the settings files of a new
/// instance have to wait. The install and the sign-in still count: the instance is
/// ready, and only the settings files are left once Roblox closes.
#[test]
fn roblox_open_after_installing_does_not_undo_the_sign_in() {
    use crate::roblox::{SetUp, finish};

    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    let roblox = manager.roblox.clone();
    {
        let mut instances = manager.lock();
        let one = instances.find_mut("one").unwrap();
        one.launcher = Some("roblox".into());
        one.roblox_user = Some(7);
    }
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 3);

    let pending = manager.pending_setups().remove(0);
    assert!(pending.install && pending.sign_in && pending.tune.is_some());
    let print = pending.tune.as_ref().unwrap().1;
    fake.state().roblox_open = vec![3];
    roblox.begin("one", 1, SetupState::Installing);
    let open = SetUp {
        signed_in: true,
        roblox_open: true,
    };
    finish(&manager, &roblox, &pending, 1, Ok(open));

    assert_eq!(roblox.state("one"), Some(SetupState::Ready));
    let one = saved(&folder).find("one").unwrap().clone();
    assert!(one.roblox_installed && one.roblox_signed_in);
    assert_eq!(one.roblox_tuned, 0);

    // Nothing runs while Roblox is open, a restart included.
    roblox.undefer("one");
    assert!(manager.pending_setups().is_empty());
    manager.restart("one", "test").unwrap();
    fake.sign_in("nim-one", 3);
    assert!(manager.pending_setups().is_empty());

    // Closed: the settings files alone.
    fake.state().roblox_open.clear();
    let pending = manager.pending_setups().remove(0);
    assert!(!pending.install && !pending.sign_in && pending.tune.is_some());
    roblox.begin("one", 2, SetupState::Installing);
    let closed = SetUp {
        signed_in: false,
        roblox_open: false,
    };
    finish(&manager, &roblox, &pending, 2, Ok(closed));
    assert_eq!(roblox.state("one"), Some(SetupState::Ready));
    assert_eq!(saved(&folder).find("one").unwrap().roblox_tuned, print);
    assert!(manager.pending_setups().is_empty());
    manager.disconnect_all();
}

/// An instance added without an account still gets Roblox: installed and its
/// settings written once, with no sign-in tried, then or later.
#[test]
fn an_instance_added_to_sign_in_later_gets_roblox_installed() {
    use crate::roblox::{SetUp, finish};

    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &[]);
    let roblox = manager.roblox.clone();
    let launcher = roblox.launchers().remove(0).id;
    let choice = NewRoblox {
        launcher: launcher.clone(),
        sign_in: SignIn::Later,
    };
    manager.add("one", Some(&choice), None, None).unwrap();
    let one = saved(&folder).find("one").unwrap().clone();
    assert!(one.running, "started, as with an account");
    assert_eq!((one.launcher, one.roblox_user), (Some(launcher), None));
    fake.sign_in("nim-one", 3);

    let pending = manager.pending_setups().remove(0);
    assert!(pending.install && !pending.sign_in && pending.user_id.is_none());
    roblox.begin("one", 1, SetupState::Installing);
    let done = SetUp {
        signed_in: false,
        roblox_open: false,
    };
    finish(&manager, &roblox, &pending, 1, Ok(done));
    assert_eq!(roblox.state("one"), Some(SetupState::Ready));
    assert!(saved(&folder).find("one").unwrap().roblox_installed);
    assert!(manager.pending_setups().is_empty());

    // Nor after the service has restarted, with nothing remembered.
    roblox.clear_state("one");
    assert!(manager.pending_setups().is_empty());
    manager.disconnect_all();
}

/// A setup that did fail still says so, and is not recorded as done.
#[test]
fn a_failed_setup_is_not_recorded() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    let roblox = manager.roblox.clone();
    {
        let mut instances = manager.lock();
        let one = instances.find_mut("one").unwrap();
        one.launcher = Some("roblox".into());
        one.roblox_user = Some(7);
    }
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 3);
    let pending = manager.pending_setups().remove(0);
    roblox.begin("one", 1, SetupState::Installing);
    let failed = Err("no launcher".to_owned().into());
    crate::roblox::finish(&manager, &roblox, &pending, 1, failed);
    assert!(matches!(
        roblox.state("one"),
        Some(SetupState::Failed { .. })
    ));
    assert!(!saved(&folder).find("one").unwrap().roblox_installed);
    manager.disconnect_all();
}

/// Roblox's installer crashed: the person is offered Corestrap, can leave Roblox out for
/// good, and can still set it up later.
#[test]
fn a_crashed_installer_can_be_skipped_replaced_and_retried() {
    use crate::roblox::{SetUpError, finish};

    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    let roblox = manager.roblox.clone();
    manager.lock().find_mut("one").unwrap().launcher = Some("roblox".into());
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 3);
    let crash = |run| {
        let pending = manager.pending_setups().remove(0);
        assert!(pending.install);
        roblox.begin("one", run, SetupState::Installing);
        // Not while it runs.
        assert!(manager.skip_setup("one").is_err());
        let failed = Err(SetUpError::Installer("the installer crashed".into()));
        finish(&manager, &roblox, &pending, run, failed);
        pending.launcher
    };
    let shown = || {
        let list = manager.list().unwrap();
        list[0].roblox.as_ref().unwrap().setup.clone()
    };

    assert_eq!(crash(1), "roblox");
    assert!(matches!(
        shown(),
        SetupState::InstallerFailed {
            corestrap: true,
            ..
        }
    ));
    assert!(manager.pending_setups().is_empty(), "not again by itself");

    // Left out: also after a restart of the instance and of the service.
    manager.skip_setup("one").unwrap();
    assert_eq!(shown(), SetupState::Skipped);
    manager.restart("one", "test").unwrap();
    fake.sign_in("nim-one", 3);
    roblox.clear_state("one");
    assert!(manager.pending_setups().is_empty());
    assert!(saved(&folder).find("one").unwrap().roblox_skipped);

    // Set up later after all, with Corestrap.
    assert!(manager.retry_setup("one", Some("nonsense")).is_err());
    manager.retry_setup("one", Some("corestrap")).unwrap();
    assert!(!saved(&folder).find("one").unwrap().roblox_skipped);
    assert_eq!(crash(2), "corestrap");
    assert!(matches!(
        shown(),
        SetupState::InstallerFailed {
            corestrap: false,
            ..
        }
    ));
    manager.retry_setup("one", None).unwrap();
    assert_eq!(manager.pending_setups()[0].launcher, "corestrap");
    manager.disconnect_all();
}

#[test]
fn remove_deletes_account_profile_password_and_entry() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one", "two"]);
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 5);

    let warning = manager.remove("one").unwrap();

    assert_eq!(warning, None);
    let state = fake.state();
    assert!(!state.accounts.contains("nim-one"));
    assert!(state.accounts.contains("nim-two"));
    assert!(!state.profiles.contains(&sid_of("nim-one")));
    assert!(state.sessions.is_empty());
    drop(state);
    assert!(!secret_path(&folder.0.join("secrets"), "one").exists());
    assert!(secret_path(&folder.0.join("secrets"), "two").exists());
    assert!(saved(&folder).find("one").is_none());
    assert!(saved(&folder).find("two").is_some());
    assert_eq!(manager.names(), vec!["two".to_string()]);
    assert!(manager.supervisor.state("one").is_none());
}

/// While a removal waits on the profile, the list stays usable and a second
/// start, stop or removal of the same instance is refused.
#[test]
fn remove_does_not_hold_the_list_and_refuses_overlaps() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = Arc::new(manager(&folder, &fake, &["one", "two"]));
    let (release, gate) = mpsc::channel();
    let (waiting_tx, waiting) = mpsc::channel();
    *fake.profile_gate.lock().unwrap() = Some(gate);
    *fake.profile_waiting.lock().unwrap() = Some(waiting_tx);

    let removing = {
        let manager = manager.clone();
        thread::spawn(move || manager.remove("one"))
    };
    waiting
        .recv_timeout(Duration::from_secs(10))
        .expect("the removal reaches the profile");

    // The list is not locked: these would hang otherwise.
    assert_eq!(manager.names(), vec!["one".to_string(), "two".to_string()]);
    let status = manager.list().unwrap();
    let one = status.iter().find(|i| i.name == "one").unwrap();
    assert_eq!(one.activity, Some(InstanceActivity::Removing));
    assert!(!one.running);
    assert_eq!(
        status.iter().find(|i| i.name == "two").unwrap().activity,
        None
    );
    // Another instance is not held up.
    manager.start("two").unwrap();
    manager.stop("two").unwrap();
    // The same one is refused, whatever is asked.
    for refused in [
        manager.start("one").map(|_| ()),
        manager.stop("one").map(|_| ()),
        manager.restart("one", "test").map(|_| ()),
        manager.remove("one").map(|_| ()),
    ] {
        let error = refused.unwrap_err().to_string();
        assert!(error.contains("busy"), "{error}");
    }

    release.send(()).unwrap();
    assert_eq!(removing.join().unwrap().unwrap(), None);
    assert_eq!(manager.doing("one"), None);
    assert_eq!(manager.names(), vec!["two".to_string()]);
}

fn secret(text: &str) -> Secret {
    Secret::new(text.to_owned())
}

#[test]
fn a_chosen_password_is_used_shown_and_changed() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &[]);
    let windows = || fake.state().passwords["nim-one"].clone();

    let short = manager.add("one", None, None, Some(&secret("short")));
    assert!(short.unwrap_err().to_string().contains("password"));
    assert!(fake.state().accounts.is_empty(), "nothing was made");

    manager
        .add("one", None, None, Some(&secret("chosen-one")))
        .unwrap();
    assert_eq!(windows(), "chosen-one");
    assert_eq!(manager.password("one").unwrap().expose(), "chosen-one");

    let warning = manager
        .change_password("one", Some(&secret("chosen-two")))
        .unwrap();
    assert_eq!(warning, None);
    assert_eq!(windows(), "chosen-two");
    assert_eq!(manager.password("one").unwrap().expose(), "chosen-two");

    // Without one, a new password is generated.
    manager.change_password("one", None).unwrap();
    let generated = manager.password("one").unwrap();
    assert_eq!(generated.expose().len(), nim_core::instance::PASSWORD_LEN);
    assert_eq!(windows(), generated.expose());
    assert_eq!(manager.doing("one"), None);
}

#[test]
fn a_refused_password_change_leaves_the_old_one() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &[]);
    manager
        .add("one", None, None, Some(&secret("chosen-one")))
        .unwrap();

    assert!(
        manager
            .change_password("one", Some(&secret("short")))
            .is_err()
    );
    fake.state().password_fails = true;
    assert!(
        manager
            .change_password("one", Some(&secret("chosen-two")))
            .is_err()
    );

    assert_eq!(manager.password("one").unwrap().expose(), "chosen-one");
    assert_eq!(manager.doing("one"), None);
    assert!(manager.password("ghost").is_err());
    assert!(manager.change_password("ghost", None).is_err());
}

/// The new password cannot be stored: Windows gets the old one back, so the
/// service can still sign in.
#[test]
fn a_password_that_cannot_be_stored_is_put_back() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &[]);
    manager
        .add("one", None, None, Some(&secret("chosen-one")))
        .unwrap();
    // Read while its key is there, then the key file is damaged under it.
    let old = Zeroizing::new("chosen-one".to_owned());
    fs::write(
        folder
            .0
            .join("secrets")
            .join("keys")
            .join("instance-one.key"),
        b"damaged",
    )
    .unwrap();

    let error = manager
        .replace_password("one", "nim-one", Some(&old), "chosen-two")
        .unwrap_err()
        .to_string();

    assert!(error.contains("kept"), "{error}");
    assert_eq!(fake.state().passwords["nim-one"], "chosen-one");
}

/// A stored password that no longer opens is replaced, with a warning.
#[test]
fn changing_an_unreadable_password_repairs_the_instance() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    assert!(manager.password("one").is_err());

    let warning = manager
        .change_password("one", Some(&secret("chosen-one")))
        .unwrap();

    assert!(warning.unwrap().contains("Set up Roblox again"));
    assert_eq!(manager.password("one").unwrap().expose(), "chosen-one");
}

/// `fake`'s next profile deletion waits at a gate: returns the gate's release and
/// a receiver told once a deletion waits there.
fn gate_profiles(fake: &Fake) -> (mpsc::Sender<()>, mpsc::Receiver<()>) {
    let (release, gate) = mpsc::channel();
    let (waiting_tx, waiting) = mpsc::channel();
    *fake.profile_gate.lock().unwrap() = Some(gate);
    *fake.profile_waiting.lock().unwrap() = Some(waiting_tx);
    (release, waiting)
}

const NO_WAIT: Duration = Duration::from_millis(1);

#[test]
fn resuming_skips_an_instance_being_removed_and_one_removed() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = Arc::new(manager(&folder, &fake, &["one", "two"]));
    manager.start("one").unwrap();
    manager.start("two").unwrap();
    // As after a service restart: running, with no connections.
    manager.disconnect_all();
    let stop = StopFlag::default();

    let (release, waiting) = gate_profiles(&fake);
    let removing = {
        let manager = manager.clone();
        thread::spawn(move || manager.remove("one"))
    };
    waiting
        .recv_timeout(Duration::from_secs(10))
        .expect("the removal reaches the profile");
    let wanted = ["one".to_string(), "two".to_string()];
    manager.resume_each(&wanted, &stop, NO_WAIT, NO_WAIT);
    assert!(
        manager.supervisor.state("one").is_none(),
        "the instance being removed was connected"
    );
    assert!(manager.supervisor.state("two").is_some());

    release.send(()).unwrap();
    assert_eq!(removing.join().unwrap().unwrap(), None);
    // Once removed, it is gone for resuming too.
    manager.resume_each(&wanted[..1], &stop, NO_WAIT, NO_WAIT);
    assert!(manager.supervisor.state("one").is_none());
    assert_eq!(manager.names(), vec!["two".to_string()]);
    manager.disconnect_all();
}

#[test]
fn resuming_stops_with_the_service_and_skips_stopped_instances() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one", "two"]);
    manager.start("one").unwrap();
    manager.start("two").unwrap();
    manager.disconnect_all();
    manager.stop("one").unwrap();
    let wanted = ["one".to_string(), "two".to_string()];

    let stop = StopFlag::default();
    stop.signal();
    manager.resume_each(&wanted, &stop, NO_WAIT, NO_WAIT);
    assert!(
        manager.supervisor.state("two").is_none(),
        "resumed after stop"
    );

    let stop = StopFlag::default();
    manager.resume_each(&wanted, &stop, NO_WAIT, NO_WAIT);
    assert!(
        manager.supervisor.state("one").is_none(),
        "stopped, yet resumed"
    );
    assert!(manager.supervisor.state("two").is_some());
    manager.disconnect_all();
}

#[test]
fn a_reconnect_waits_for_a_stop_and_then_finds_nothing_to_do() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = Arc::new(manager(&folder, &fake, &["one", "two"]));
    manager.start("one").unwrap();
    manager.start("two").unwrap();

    // While it is being stopped, nothing reconnects it.
    let stopping = manager.claim("one", InstanceActivity::Stopping).unwrap();
    let error = manager.reconnect("one", "test").unwrap_err().to_string();
    assert!(error.contains("busy"), "{error}");
    assert_eq!(manager.reconnect_running(), 1, "only the other one");
    manager
        .set_resolution("one", nim_core::view::Resolution::new(1024, 700))
        .unwrap();
    // A size no session can have is refused, and the last one kept.
    for (width, height) in [(320, 200), (2560, 1440), (1025, 700)] {
        assert!(
            manager
                .set_resolution("one", nim_core::view::Resolution::new(width, height))
                .is_err()
        );
    }
    drop(stopping);

    manager.stop("one").unwrap();
    assert!(manager.supervisor.state("one").is_none());
    // Queued behind the stop: finds it stopped and makes no connection.
    let error = manager.reconnect("one", "test").unwrap_err().to_string();
    assert!(error.contains("not running"), "{error}");
    assert_eq!(manager.reconnect_running(), 1);
    assert!(manager.supervisor.state("one").is_none());
    assert!(!saved(&folder).find("one").unwrap().running);
    // The new size was kept for the next start.
    assert_eq!(
        saved(&folder).find("one").unwrap().resolution,
        nim_core::view::Resolution::new(1024, 700)
    );
    assert_eq!(manager.doing("one"), None);
    manager.disconnect_all();
}

#[test]
fn a_failed_stop_frees_the_instance() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one"]);
    assert!(manager.stop("ghost").is_err());
    // A failure releases the claim too.
    manager.start("one").unwrap();
    manager.stop("one").unwrap();
    assert_eq!(manager.doing("one"), None);
}

/// `uninstall --remove-instances`: each listed account is signed out, its
/// rights taken and it and its profile deleted; other accounts are untouched.
#[test]
fn teardown_removes_listed_accounts_and_data() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &["one", "two"]);
    manager.start("one").unwrap();
    fake.sign_in("nim-one", 3);
    manager.disconnect_all();
    fake.state().accounts.insert("someone".into());
    let doomed = crate::teardown::plan(&saved(&folder)).unwrap();
    let public = folder.0.join("public");
    for name in [nim_win::paths::FOLDER, nim_core::old_names::FOLDER] {
        fs::create_dir_all(public.join(name).join("run")).unwrap();
    }
    let paths = crate::teardown::data_paths(&folder.0, &public);

    let left = crate::teardown::remove_all(fake.as_ref(), &doomed, &paths, |_| {});

    assert!(left.is_empty(), "{left:?}");
    let calls = fake.calls();
    let position = |c: &str| calls.iter().position(|x| x == c).unwrap();
    assert!(position("log_off 3") < position("revoke nim-one"));
    assert!(position("revoke nim-one") < position("delete nim-one"));
    position("forget_rdp S-1-5-21-nim-one");
    let state = fake.state();
    assert_eq!(
        state.accounts.iter().collect::<Vec<_>>(),
        vec!["someone"],
        "only NIM's accounts are deleted"
    );
    assert!(state.profiles.is_empty());
    drop(state);
    assert!(!folder.0.join("secrets").exists());
    assert!(!folder.0.join("instances.toml").exists());
    assert!(!public.join(nim_win::paths::FOLDER).exists());
    assert!(!public.join(nim_core::old_names::FOLDER).exists());
    assert!(public.exists());
}

/// On Windows Home an account is on the Remote Desktop connection's own access list,
/// which deleting the account does not clear.
#[test]
fn remote_desktop_access_goes_with_the_instance() {
    let folder = Folder::new();
    let fake = Arc::new(Fake::default());
    let manager = manager(&folder, &fake, &[]);
    manager.add("one", None, None, None).unwrap();
    assert!(fake.calls().contains(&"allow_rdp nim-one".to_string()));
    manager.remove("one").unwrap();
    let forgot = "forget_rdp S-1-5-21-nim-one".to_string();
    assert!(fake.calls().contains(&forgot));

    // A failed add leaves nothing either.
    fake.state().calls.clear();
    fake.state().remote_desktop_fails = true;
    assert!(manager.add("one", None, None, None).is_err());
    assert!(fake.calls().contains(&forgot));
    assert!(fake.state().accounts.is_empty());
    assert!(saved(&folder).find("one").is_none());
}

#[test]
fn whose_session_it_is() {
    let session = |state, user: &str| Session {
        id: 1,
        state,
        user: user.to_owned(),
        logon_ms: None,
    };
    let mine = |state| session(state, "nim-demo-1");
    let other = || session("Active", "nim-demo-2");
    assert_eq!(
        session_use("demo-1", &[other(), mine("Disconnected")]),
        SessionUse::Free
    );
    assert_eq!(
        session_use("demo-1", &[mine("Disconnected"), mine("Active")]),
        SessionUse::InUse
    );
    assert_eq!(
        session_use("demo-1", &[other(), mine("Down")]),
        SessionUse::Gone
    );
    assert_eq!(session_use("demo-1", &[]), SessionUse::Gone);
}
