//! Reads and repairs the PC's Remote Desktop configuration.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nim_core::host::{
    self, Account, CONCURRENT_SESSIONS, HostCheck, HostFacts, NLA, PASSWORD_PROMPT, PatchAttempt,
    REMOTE_DESKTOP, RdpPatchInfo, SECURITY_LAYER, SERVICE, Setting,
};
use nim_core::performance::{self, PerformanceSettings, Setting as Performance};
use nim_store::ConfigStore;
use nim_win::autologon::{self, WinlogonValues};
use nim_win::secrets::Zeroizing;
use nim_win::{paths, pc, rds, registry, rights, scm};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

pub(crate) const TERMINAL_SERVER: &str = r"SYSTEM\CurrentControlSet\Control\Terminal Server";
pub(crate) const RDP_TCP: &str =
    r"SYSTEM\CurrentControlSet\Control\Terminal Server\WinStations\RDP-Tcp";
const POLICY: &str = performance::POLICY_KEY;
const TERM_SERVICE: &str = "TermService";
const DEFAULT_RDP_PORT: u16 = 3389;
/// `TermService`'s `Parameters` key: `ServiceDll` and the value NIM keeps the
/// one before its own in.
const PARAMETERS: &str = r"SYSTEM\CurrentControlSet\Services\TermService\Parameters";
/// File in `%ProgramData%\nexus-instance-manager` holding the last install, repair or removal of
/// the Remote Desktop patch.
const PATCH_ATTEMPT_FILE: &str = "rdp-patch.json";
/// File in `%ProgramData%\nexus-instance-manager` recording the console automatic logon NIM set
/// and Winlogon's values before it.
const AUTOLOGON_FILE: &str = "autologon.json";
/// After the first failed try, the service waits this long before trying again.
const FIRST_BACKOFF_MS: i64 = 5 * 60 * 1000;
/// After every later one.
const REPAIR_BACKOFF_MS: i64 = 30 * 60 * 1000;
/// This many repairs by itself within [`REPAIRS_WITHIN`] mean that the patch does not
/// hold here: Remote Desktop crashes with it, or something else keeps undoing it.
const REPAIRS_AT_MOST: usize = 3;
const REPAIRS_WITHIN: Duration = Duration::from_secs(30 * 60);
/// Serialises changes to NIM's Remote Desktop patch: the healing thread and
/// the periodic host check can both find it inactive at the same moment.
static PATCH_LOCK: Mutex<()> = Mutex::new(());
/// `rdp_patch` in `service.toml`.
static PATCH_ON: AtomicBool = AtomicBool::new(true);
/// When the service repaired the patch by itself, in [`REPAIRS_WITHIN`].
static REPAIRS: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
/// How often the patch watcher looks at the host when no `ServiceDll` change
/// woke it (a change wakes it at once).
const RDP_PATCH_POLL: Duration = Duration::from_secs(10);

fn setting(local_key: &str, value: &str) -> Setting {
    Setting {
        local: registry::read_dword(local_key, value),
        policy: registry::read_dword(POLICY, value),
    }
}

/// What the checks need to know. `instances` is how many instances there are.
pub fn facts(instances: usize) -> HostFacts {
    let port = rdp_port();
    let service_dll = rds::service_dll();
    HostFacts {
        connections_denied: setting(TERMINAL_SERVER, "fDenyTSConnections"),
        security_layer: setting(RDP_TCP, "SecurityLayer"),
        nla: setting(RDP_TCP, "UserAuthentication"),
        prompt_for_password: setting(RDP_TCP, "fPromptForPassword"),
        service_running: scm::is_running(TERM_SERVICE),
        idle_limit: registry::read_dword(POLICY, "MaxIdleTime"),
        disconnected_limit: registry::read_dword(POLICY, "MaxDisconnectionTime"),
        connection_limit: registry::read_dword(POLICY, "MaxConnectionTime"),
        single_session: setting(TERMINAL_SERVER, "fSingleSessionPerUser"),
        max_connections: setting(RDP_TCP, "MaxInstanceCount"),
        instances,
        remote_logon_denied: rights::holders(rights::DENY_REMOTE_LOGON)
            .map_err(|e| warn!("cannot read who is refused Remote Desktop sign-in: {e}"))
            .ok()
            .map(|holders| {
                holders
                    .into_iter()
                    .map(|h| Account {
                        sid: h.sid,
                        name: h.name,
                    })
                    .collect()
            }),
        service_installed: scm::query(TERM_SERVICE).is_ok_and(|info| info.is_some()),
        port,
        service_process: scm::process_id(TERM_SERVICE),
        listeners: rds::tcp_listeners(port)
            .map_err(|e| warn!("cannot read the TCP listeners: {e}"))
            .ok(),
        service_dll_version: service_dll
            .as_deref()
            .and_then(|dll| rds::file_version(Path::new(dll))),
        service_dll,
        windows_service_dll: rds::windows_service_dll(),
        rdp_patch: rdp_patch_info(),
        gpus: nim_win::adapters::hardware()
            .into_iter()
            .map(|gpu| gpu.name)
            .collect(),
        gpu_rendering: registry::read_dword(POLICY, "bEnumerateHWBeforeSW"),
        wddm_driver: registry::read_dword(POLICY, performance::WDDM_DRIVER),
        disable_wddm_driver: registry::read_dword(POLICY, performance::DISABLE_WDDM_DRIVER),
    }
}

/// Whether this edition needs a patch (or another RDP wrapper) for several
/// sessions at once: client editions (Home, Pro, …) do; Windows Server does not.
fn edition_needs_patch() -> bool {
    !matches!(
        pc::os_identity().product_type,
        pc::ProductType::Server | pc::ProductType::DomainController
    )
}

/// Where the last patch attempt is kept.
fn patch_attempt_path() -> Option<std::path::PathBuf> {
    paths::service_data_dir()
        .ok()
        .map(|dir| dir.join(PATCH_ATTEMPT_FILE))
}

/// The last install, repair or removal of the Remote Desktop patch, as saved by
/// the service or a repair request from the manager. `None` when there is none.
pub fn last_patch_attempt() -> Option<PatchAttempt> {
    let data = std::fs::read(patch_attempt_path()?).ok()?;
    serde_json::from_slice(&data).ok()
}

fn save_patch_attempt(attempt: &PatchAttempt) {
    let Some(path) = patch_attempt_path() else {
        return;
    };
    match serde_json::to_vec_pretty(attempt) {
        Ok(data) => {
            if let Err(e) = std::fs::write(&path, data) {
                warn!(
                    "cannot save the Remote Desktop patch's last result in {}: {e}",
                    path.display()
                );
            }
        }
        Err(e) => warn!("cannot save the Remote Desktop patch's last result: {e}"),
    }
}

fn record_patch_event(
    recorder: Option<&crate::history::Recorder>,
    attempt: &PatchAttempt,
    message: &str,
) {
    if let Some(recorder) = recorder {
        recorder.record(
            nim_core::history::Event::new(attempt.at_ms, nim_core::history::EventKind::RdpPatch)
                .detail(message),
        );
    }
}

/// What NIM's Remote Desktop patch (TermWrap) shows now: the configured
/// `ServiceDll`, the two files, the loaded shim and the last change with its
/// System Restore point or failure.
pub fn rdp_patch_info() -> RdpPatchInfo {
    let status = nim_rdp_patch::status();
    let last = last_patch_attempt();
    RdpPatchInfo {
        ours: status.state.is_ours(),
        files_ok: status.files_ok,
        loaded: status.loaded,
        service_dll: status.service_dll.clone(),
        previous_dll: nim_rdp_patch::previous_service_dll(),
        version: nim_rdp_patch::TERMWRAP_VERSION.to_owned(),
        needs_patch: edition_needs_patch(),
        off: !patch_on(),
        given_up: last.as_ref().is_some_and(|l| l.given_up(&patch_versions())),
        last,
        wrapper: (status.state == nim_rdp_patch::State::Foreign)
            .then_some(status.service_dll)
            .flatten(),
    }
}

/// How long `TermService` (and the services that depend on it) may take to
/// stop and start around the patch.
const RESTART_TIMEOUT: Duration = Duration::from_secs(30);

fn patch_on() -> bool {
    PATCH_ON.load(Ordering::Relaxed)
}

/// `rdp_patch` as the service starts, before anything looks at the patch.
pub fn set_patch_on(on: bool) {
    PATCH_ON.store(on, Ordering::Relaxed);
}

/// The versions a failure of the patch counts for: with another NIM or another
/// `termsrv.dll`, it may work.
fn patch_versions() -> String {
    let windows = rds::windows_service_dll()
        .and_then(|dll| rds::file_version(Path::new(&dll)))
        .unwrap_or_default();
    format!("{} {windows}", nim_core::VERSION)
}

/// Turns the patch on, or off: Windows' own Remote Desktop is then back at once.
/// Returns a warning as [`apply_rdp_patch`] does.
///
/// # Errors
///
/// When the setting cannot be saved, or Remote Desktop cannot be changed: the setting
/// is saved then.
pub fn turn_rdp_patch(
    on: bool,
    store: &ConfigStore,
    recorder: Option<&crate::history::Recorder>,
) -> Result<Option<String>, String> {
    store
        .update(|config| config.rdp_patch = on)
        .map_err(|e| format!("cannot save the settings: {e}"))?;
    set_patch_on(on);
    info!(on, "Remote Desktop patch turned on or off");
    if on {
        repair_rdp_patch(recorder)
    } else {
        remove_rdp_patch(recorder).map(|()| None)
    }
}

/// The person asks for the patch: tried whatever failed before, and in the place of
/// another program's wrapper.
///
/// # Errors
///
/// When it is turned off, or as [`apply_rdp_patch`].
pub fn repair_rdp_patch(
    recorder: Option<&crate::history::Recorder>,
) -> Result<Option<String>, String> {
    if !patch_on() {
        return Err("the Remote Desktop patch is turned off: turn it on first".into());
    }
    let _one_at_a_time = lock_patch();
    locked_repairs().clear();
    apply_rdp_patch(recorder)
}

/// Puts Windows' own Remote Desktop back while the patch is turned off.
fn remove_rdp_patch(recorder: Option<&crate::history::Recorder>) -> Result<(), String> {
    let _one_at_a_time = lock_patch();
    if patch_on() || !nim_rdp_patch::status().state.is_ours() {
        return Ok(());
    }
    let removed = nim_rdp_patch::disable(RESTART_TIMEOUT).map_err(|e| e.to_string());
    let attempt = PatchAttempt {
        at_ms: crate::history::now_ms(),
        action: "removed".into(),
        ok: removed.is_ok(),
        restore_point: None,
        loaded: None,
        detail: removed.as_ref().err().cloned(),
        failures: 0,
        versions: patch_versions(),
    };
    save_patch_attempt(&attempt);
    match &removed {
        Ok(()) => record_patch_event(recorder, &attempt, "TermWrap removed: it is turned off"),
        Err(e) => {
            warn!("cannot remove the Remote Desktop patch: {e}");
            record_patch_event(
                recorder,
                &attempt,
                &format!("could not remove TermWrap: {e}"),
            );
        }
    }
    removed
}

/// Held by whoever looks at the patch to change it: the healing thread, the host check
/// and the person can all want to at once.
fn lock_patch() -> std::sync::MutexGuard<'static, ()> {
    PATCH_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn locked_repairs() -> std::sync::MutexGuard<'static, Vec<Instant>> {
    REPAIRS.lock().unwrap_or_else(|e| e.into_inner())
}

/// Notes a repair at `now`. `false`: there were too many lately, so not this one.
fn may_repair(repairs: &mut Vec<Instant>, now: Instant) -> bool {
    repairs.retain(|&at| now.duration_since(at) < REPAIRS_WITHIN);
    if repairs.len() >= REPAIRS_AT_MOST {
        return false;
    }
    repairs.push(now);
    true
}

/// Leaves Remote Desktop unpatched until the person asks again, or NIM or Windows is
/// updated. The caller holds the patch lock.
fn give_up_on_patch(recorder: Option<&crate::history::Recorder>) {
    let mut detail = format!(
        "it stopped working {REPAIRS_AT_MOST} times within {} minutes",
        REPAIRS_WITHIN.as_secs() / 60
    );
    if let Err(e) = nim_rdp_patch::disable(RESTART_TIMEOUT) {
        detail += &format!("; Remote Desktop could not be restarted without it: {e}");
    }
    let attempt = PatchAttempt {
        at_ms: crate::history::now_ms(),
        action: "failed".into(),
        ok: false,
        restore_point: None,
        loaded: None,
        detail: Some(detail.clone()),
        failures: host::PATCH_TRIES,
        versions: patch_versions(),
    };
    save_patch_attempt(&attempt);
    let summary = format!("gave up on NIM's Remote Desktop patch (TermWrap): {detail}");
    record_patch_event(recorder, &attempt, &summary);
    warn!("{summary}");
}

/// Why no instance may connect now; `None` when they may. On an edition of Windows
/// that needs the patch, a connection without it would take the PC away from whoever
/// is using it: Windows then allows one session only.
pub fn sessions_refused() -> Option<String> {
    if !edition_needs_patch() || !nim_rdp_patch::is_unpatched() {
        return None;
    }
    Some(if patch_on() {
        "Windows allows only one session now, because the Remote Desktop patch is not active: \
         see This PC > Checks"
            .into()
    } else {
        "instances need the Remote Desktop patch, which is turned off in This PC > Checks".into()
    })
}

/// Keeps NIM's Remote Desktop patch (TermWrap) in place while the service
/// runs, unless it is turned off (then it is removed), NIM gave up on it or another
/// program's wrapper is in use. When the service starts (`force`) and
/// TermWrap is not active, it is installed or repaired (an active TermWrap is
/// left alone and nothing is restarted); later checks wait after a failed try.
pub fn ensure_rdp_patch(force: bool, recorder: Option<&crate::history::Recorder>) {
    if !patch_on() {
        let _ = remove_rdp_patch(recorder);
        return;
    }
    // Before looking: another thread may be repairing it now.
    let _one_at_a_time = lock_patch();
    let status = nim_rdp_patch::status();
    if matches!(
        status.state,
        nim_rdp_patch::State::Ours {
            loaded: true,
            files_ok: true
        }
    ) {
        // It works after all: failures count only in a row.
        if let Some(last) = last_patch_attempt()
            && last.failures > 0
        {
            save_patch_attempt(&PatchAttempt {
                failures: 0,
                ..last
            });
        }
        return;
    }
    if left_to_the_person(&status, recorder) || !patch_repair_due(force) {
        return;
    }
    if !may_repair(&mut locked_repairs(), Instant::now()) {
        give_up_on_patch(recorder);
        return;
    }
    let _ = apply_rdp_patch(recorder);
}

/// Whether another program's wrapper is in use. NIM does not replace it by itself:
/// that ends the sessions open through it. The checks ask the person to
/// (`RdpPatchInfo::wrapper`). Logged once for each wrapper.
fn left_to_the_person(
    status: &nim_rdp_patch::Status,
    recorder: Option<&crate::history::Recorder>,
) -> bool {
    static WARNED: Mutex<Option<String>> = Mutex::new(None);
    let mut warned = WARNED.lock().unwrap_or_else(|e| e.into_inner());
    let dll = match (&status.state, &status.service_dll) {
        (nim_rdp_patch::State::Foreign, Some(dll)) => dll,
        _ => {
            *warned = None;
            return false;
        }
    };
    if warned.as_ref() != Some(dll) {
        let message = host::wrapper_warning(dll);
        warn!("another Remote Desktop wrapper is in use: {message}");
        if let Some(recorder) = recorder {
            recorder.record(
                nim_core::history::Event::new(
                    crate::history::now_ms(),
                    nim_core::history::EventKind::RdpPatch,
                )
                .detail(&message),
            );
        }
        *warned = Some(dll.clone());
    }
    true
}

/// Whether a failed repair is due to be tried again: never within the backoff
/// after a failure unless `force`, so a host Windows refuses to patch is not restarted
/// every few seconds, and never once NIM gave up.
fn patch_repair_due(force: bool) -> bool {
    last_patch_attempt().is_none_or(|last| {
        !last.given_up(&patch_versions()) && (force || !waits(&last, crate::history::now_ms()))
    })
}

/// Whether a failed try is too recent to be followed by another.
fn waits(last: &PatchAttempt, now_ms: i64) -> bool {
    let backoff = if last.failures <= 1 {
        FIRST_BACKOFF_MS
    } else {
        REPAIR_BACKOFF_MS
    };
    // Also when the clock was set back since.
    !last.ok && (0..backoff).contains(&(now_ms - last.at_ms))
}

/// Watches for NIM's Remote Desktop patch being undone and repairs it at once:
/// a rewritten `ServiceDll` wakes it through the registry, and TermWrap files
/// missing or not loaded are looked at every [`RDP_PATCH_POLL`]. This is the
/// fast path beside the ten-minute host check; a failed repair still waits its turn.
/// Does nothing while the patch is turned off. Ends when `stop` is set.
pub fn heal_rdp_patch(
    stop: &nim_core::stop::StopFlag,
    recorder: Option<&crate::history::Recorder>,
) {
    let watch = nim_win::registry::KeyWatch::open(PARAMETERS);
    if let Err(e) = &watch {
        warn!(
            "cannot watch TermService's ServiceDll for changes ({e}); checking every {} s \
             instead",
            RDP_PATCH_POLL.as_secs()
        );
    }
    while !stop.is_set() {
        let changed = match &watch {
            Ok(watch) => watch.wait(RDP_PATCH_POLL),
            Err(_) => {
                std::thread::sleep(RDP_PATCH_POLL);
                false
            }
        };
        if stop.is_set() {
            break;
        }
        // During the backoff after a failed repair, wait quietly: the 10 s
        // poll would otherwise log and hash the payloads every time.
        if !patch_on() || !patch_repair_due(false) {
            continue;
        }
        let status = nim_rdp_patch::status();
        if matches!(
            status.state,
            nim_rdp_patch::State::Ours {
                loaded: true,
                files_ok: true
            }
        ) {
            continue;
        }
        if left_to_the_person(&status, recorder) {
            continue;
        }
        info!(
            service_dll_changed = changed,
            "NIM's Remote Desktop patch is no longer active; repairing it now"
        );
        ensure_rdp_patch(false, recorder);
    }
}

/// Winlogon's automatic-logon values before NIM's, kept in `autologon.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct WinlogonBefore {
    auto_admin_logon: Option<String>,
    default_user_name: Option<String>,
    default_domain_name: Option<String>,
    /// The registry's plaintext `DefaultPassword` before NIM's, sealed with
    /// DPAPI for SYSTEM: `autologon.json` is readable by the allowed user, so
    /// the password must not sit there in plain text.
    default_password_sealed: Option<Vec<u8>>,
    auto_logon_count: Option<u32>,
}

impl WinlogonBefore {
    /// Captures Winlogon's values, sealing a plaintext password.
    fn capture(values: WinlogonValues) -> Self {
        let default_password_sealed = values.default_password.as_deref().and_then(|plain| {
            match nim_win::secrets::protect(plain.as_bytes()) {
                Ok(sealed) => Some(sealed),
                Err(e) => {
                    warn!("cannot seal Winlogon's existing DefaultPassword: {e}");
                    None
                }
            }
        });
        Self {
            auto_admin_logon: values.auto_admin_logon,
            default_user_name: values.default_user_name,
            default_domain_name: values.default_domain_name,
            default_password_sealed,
            auto_logon_count: values.auto_logon_count,
        }
    }

    /// The values to give back to Winlogon.
    fn values(&self) -> WinlogonValues {
        let default_password = self.default_password_sealed.as_deref().and_then(|sealed| {
            match nim_win::secrets::unprotect(sealed) {
                Ok(bytes) => Some(String::from_utf8_lossy(bytes.as_slice()).into_owned()),
                Err(e) => {
                    warn!("cannot open Winlogon's sealed DefaultPassword: {e}");
                    None
                }
            }
        });
        WinlogonValues {
            auto_admin_logon: self.auto_admin_logon.clone(),
            default_user_name: self.default_user_name.clone(),
            default_domain_name: self.default_domain_name.clone(),
            default_password,
            auto_logon_count: self.auto_logon_count,
        }
    }
}

/// The console automatic logon NIM set: its instance and Winlogon's values
/// before it.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AutoLogonRecord {
    instance: String,
    before: WinlogonBefore,
}

fn autologon_path() -> Option<std::path::PathBuf> {
    paths::service_data_dir()
        .ok()
        .map(|dir| dir.join(AUTOLOGON_FILE))
}

fn read_autologon_record() -> Option<AutoLogonRecord> {
    let data = std::fs::read(autologon_path()?).ok()?;
    serde_json::from_slice(&data).ok()
}

fn save_autologon_record(record: &AutoLogonRecord) -> Result<(), String> {
    let path = autologon_path().ok_or("cannot find NIM's data folder")?;
    let data = serde_json::to_vec_pretty(record)
        .map_err(|e| format!("cannot encode the automatic logon record: {e}"))?;
    let temp = path.with_extension("json.tmp");
    std::fs::write(&temp, data).map_err(|e| format!("cannot write {}: {e}", temp.display()))?;
    std::fs::rename(&temp, &path).map_err(|e| format!("cannot replace {}: {e}", path.display()))?;
    Ok(())
}

fn remove_autologon_record() {
    if let Some(path) = autologon_path()
        && let Err(e) = std::fs::remove_file(&path)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        warn!(
            "cannot remove the automatic logon record in {}: {e}",
            path.display()
        );
    }
}

/// Instance `name`'s Windows account and stored password, from NIM's data.
fn instance_login(name: &str) -> Result<(String, Zeroizing<String>), String> {
    let dir =
        paths::service_data_dir().map_err(|e| format!("cannot find NIM's data folder: {e}"))?;
    let instances = nim_store::Instances::load_or_default(&dir.join("instances.toml"))
        .map_err(|e| format!("cannot read the instances: {e}"))?;
    let instance = instances
        .find(name)
        .ok_or_else(|| format!("there is no instance named {name}"))?;
    let keys = crate::keys::Keys::open(dir.join("secrets").join("keys"))
        .map_err(|e| format!("cannot open the secret keys: {e}"))?;
    let plain = keys
        .read(
            &crate::keys::instance(name),
            &dir.join("secrets").join(format!("{name}.bin")),
        )
        .map_err(|e| format!("cannot read {name}'s stored password: {e}"))?;
    let password = crate::keys::into_text(plain)
        .ok_or_else(|| format!("{name}'s stored password is corrupt"))?;
    Ok((instance.account.clone(), password))
}

/// Applies `console_autologon` in `service.toml`: the chosen instance's account
/// signs in on the console automatically at boot, its password kept in the LSA
/// secret `DefaultPassword` (Winlogon reads it before the registry's plaintext
/// value, which NIM removes). `None` puts Winlogon's values from before back.
/// Called at service start, by `nexus-instance-manager-service autologon`, and when the chosen
/// instance is removed.
pub fn sync_console_autologon() -> Result<(), String> {
    let dir =
        paths::service_data_dir().map_err(|e| format!("cannot find NIM's data folder: {e}"))?;
    let wanted = ConfigStore::new(crate::serve::config_path(&dir))
        .load()
        .map_err(|e| format!("cannot read service.toml: {e}"))?
        .config
        .console_autologon
        .filter(|name| !name.is_empty());
    let record = read_autologon_record();
    match (wanted, record) {
        (Some(name), record) => {
            let (account, password) = match instance_login(&name) {
                Ok(login) => login,
                Err(e) => {
                    // The chosen instance is gone: turn automatic logon off.
                    if let Some(record) = record {
                        autologon::disarm(&record.before.values()).map_err(|e| {
                            format!("cannot put Winlogon's automatic logon back: {e}")
                        })?;
                        remove_autologon_record();
                    }
                    return Err(e);
                }
            };
            if !record
                .as_ref()
                .is_some_and(|record| record.instance == name)
            {
                // First time, or another instance: put back what was there
                // before and remember Windows' current values.
                if let Some(record) = record {
                    autologon::disarm(&record.before.values()).map_err(|e| {
                        format!(
                            "cannot put Winlogon's automatic logon back from {}: {e}",
                            record.instance
                        )
                    })?;
                }
                let before = WinlogonBefore::capture(autologon::read());
                save_autologon_record(&AutoLogonRecord {
                    instance: name.clone(),
                    before,
                })
                .map_err(|e| format!("cannot save the automatic logon record: {e}"))?;
            }
            let domain = std::env::var("COMPUTERNAME").unwrap_or_else(|_| ".".into());
            autologon::arm(&account, &domain, &password)
                .map_err(|e| format!("cannot configure automatic logon: {e}"))?;
            info!(
                instance = %name,
                account = %account,
                "automatic logon configured: the console signs in as this instance; its \
                 password is in the LSA secret"
            );
            Ok(())
        }
        (None, Some(record)) => {
            autologon::disarm(&record.before.values())
                .map_err(|e| format!("cannot put Winlogon's automatic logon back: {e}"))?;
            remove_autologon_record();
            info!(
                instance = %record.instance,
                "automatic logon turned off; Winlogon's values put back"
            );
            Ok(())
        }
        (None, None) => Ok(()),
    }
}

/// Turns the console automatic logon off before uninstall: clears
/// `console_autologon` in `service.toml` and puts Winlogon's values from
/// before back, taking the LSA secret with them.
///
/// # Errors
///
/// When the settings cannot be read or written or Winlogon cannot be restored.
pub fn turn_off_console_autologon() -> Result<(), String> {
    let dir =
        paths::service_data_dir().map_err(|e| format!("cannot find NIM's data folder: {e}"))?;
    let store = ConfigStore::new(crate::serve::config_path(&dir));
    let configured = store
        .load()
        .map_err(|e| format!("cannot read the settings: {e}"))?
        .config
        .console_autologon
        .is_some_and(|name| !name.is_empty());
    if configured {
        store
            .update(|config| config.console_autologon = None)
            .map_err(|e| format!("cannot clear console_autologon: {e}"))?;
    }
    if configured || read_autologon_record().is_some() {
        sync_console_autologon()?;
    }
    Ok(())
}

/// The instance `name` has a new password: if the console signs in as it, the LSA
/// secret gets that password too.
pub fn console_autologon_password_changed(name: &str) -> Result<(), String> {
    if read_autologon_record().is_some_and(|record| record.instance == name) {
        sync_console_autologon()?;
    }
    Ok(())
}

/// The instance `name` was removed: if the console signed in as it, turn that
/// off and clear `console_autologon` in `service.toml`.
pub fn console_autologon_instance_removed(name: &str) {
    let Ok(dir) = paths::service_data_dir() else {
        return;
    };
    let store = ConfigStore::new(crate::serve::config_path(&dir));
    let configured = store
        .load()
        .is_ok_and(|loaded| loaded.config.console_autologon.as_deref() == Some(name));
    let recorded = read_autologon_record().is_some_and(|record| record.instance == name);
    if !configured && !recorded {
        return;
    }
    if configured
        && let Err(e) = store.update(|config| {
            if config.console_autologon.as_deref() == Some(name) {
                config.console_autologon = None;
            }
        })
    {
        warn!(instance = name, "cannot clear console_autologon: {e}");
    }
    if let Err(e) = sync_console_autologon() {
        warn!(
            instance = name,
            "automatic logon after removing the instance: {e}"
        );
    }
}

/// Installs or repairs NIM's Remote Desktop patch (TermWrap): `ServiceDll` points at TermWrap and the service keeps it in place.
/// Records the result (`rdp-patch.json` and a history event) and returns a
/// warning when the repair only partly worked (no System Restore point, shim
/// not loaded). Running instances reconnect after the restart of `TermService`.
fn apply_rdp_patch(recorder: Option<&crate::history::Recorder>) -> Result<Option<String>, String> {
    // Turned off while this waited.
    if !patch_on() {
        return Ok(None);
    }
    let now = crate::history::now_ms();
    let versions = patch_versions();
    let failures = PatchAttempt::failures_after(last_patch_attempt().as_ref(), &versions);
    let before = nim_rdp_patch::status();
    match nim_rdp_patch::ensure(RESTART_TIMEOUT) {
        Ok(report) => {
            if !report.changed {
                return Ok(None);
            }
            // What only partly worked, for the check and the last-attempt
            // detail; the restore point has a field of its own.
            let mut notes = Vec::new();
            let mut summary_parts = Vec::new();
            if let Some(sequence) = report.restore_point {
                summary_parts.push(format!("System Restore point #{sequence}"));
            }
            if let Some(e) = &report.restore_point_error {
                let note = format!("no System Restore point ({e})");
                summary_parts.push(note.clone());
                notes.push(note);
            }
            if !report.loaded {
                let note = "TermWrap is not loaded in Remote Desktop Services".to_owned();
                summary_parts.push(note.clone());
                notes.push(note);
            }
            let action = if before.state.is_ours() {
                "repaired"
            } else {
                "applied"
            };
            let summary = format!(
                "TermWrap {} {action}{}",
                nim_rdp_patch::TERMWRAP_VERSION,
                if summary_parts.is_empty() {
                    String::new()
                } else {
                    format!("; {}", summary_parts.join("; "))
                }
            );
            let attempt = PatchAttempt {
                at_ms: now,
                action: action.into(),
                ok: report.loaded,
                restore_point: report.restore_point,
                loaded: Some(report.loaded),
                detail: (!notes.is_empty()).then(|| notes.join("; ")),
                failures: if report.loaded { 0 } else { failures },
                versions,
            };
            save_patch_attempt(&attempt);
            record_patch_event(recorder, &attempt, &summary);
            info!(
                loaded = report.loaded,
                restore_point = report.restore_point,
                "{summary}"
            );
            leave_if_given_up(&attempt);
            Ok(attempt.detail.map(|_| format!("{summary}.")))
        }
        Err(e) => {
            let message = e.to_string();
            let summary =
                format!("could not install NIM's Remote Desktop patch (TermWrap): {message}");
            let attempt = PatchAttempt {
                at_ms: now,
                action: "failed".into(),
                ok: false,
                restore_point: None,
                loaded: None,
                detail: Some(message.clone()),
                failures,
                versions,
            };
            save_patch_attempt(&attempt);
            record_patch_event(recorder, &attempt, &summary);
            warn!("{summary}");
            leave_if_given_up(&attempt);
            Err(message)
        }
    }
}

/// After the last failed try, no TermWrap that does not load stays configured.
fn leave_if_given_up(attempt: &PatchAttempt) {
    if attempt.given_up(&attempt.versions)
        && nim_rdp_patch::status().state.is_ours()
        && let Err(e) = nim_rdp_patch::disable(RESTART_TIMEOUT)
    {
        warn!("cannot restart Remote Desktop without the patch: {e}");
    }
}

pub fn checks(instances: usize) -> Vec<HostCheck> {
    host::evaluate(&facts(instances))
}

/// The port the local Remote Desktop listener uses.
pub fn rdp_port() -> u16 {
    registry::read_dword(RDP_TCP, "PortNumber")
        .and_then(|port| u16::try_from(port).ok())
        .filter(|&port| port != 0)
        .unwrap_or(DEFAULT_RDP_PORT)
}

/// The person asks for every problem to be fixed: the patch first, whatever failed
/// before, unless another program's wrapper is in its place.
///
/// # Errors
///
/// As [`repair_rdp_patch`]; the other fixes are made all the same.
pub fn fix_now(recorder: Option<&crate::history::Recorder>) -> Result<Option<String>, String> {
    let facts = facts(0);
    let unpatched = host::evaluate(&facts)
        .iter()
        .any(|c| c.id == CONCURRENT_SESSIONS && c.level == host::CheckLevel::Problem);
    let patched = if unpatched && facts.rdp_patch.wrapper.is_none() {
        repair_rdp_patch(recorder)
    } else {
        Ok(None)
    };
    // The patch is not tried twice: a failure has to wait here.
    fix_all(recorder);
    patched
}

/// Applies every fix that is currently possible. Settings enforced by Group Policy
/// are left alone. Each change and each failure is logged.
pub fn fix_all(recorder: Option<&crate::history::Recorder>) {
    let facts = facts(0);
    log_service_files(&facts);
    for check in host::evaluate(&facts).into_iter().filter(|c| c.fixable) {
        let result = match check.id.as_str() {
            REMOTE_DESKTOP => registry::write_dword(TERMINAL_SERVER, "fDenyTSConnections", 0),
            SERVICE => scm::start(TERM_SERVICE),
            SECURITY_LAYER => registry::write_dword(RDP_TCP, "SecurityLayer", 2),
            NLA => registry::write_dword(RDP_TCP, "UserAuthentication", 1),
            PASSWORD_PROMPT => registry::write_dword(RDP_TCP, "fPromptForPassword", 0),
            // Restarts TermService: kept out of the loop above so it is not
            // logged as a plain setting fix (and has its own backoff).
            CONCURRENT_SESSIONS => {
                ensure_rdp_patch(false, recorder);
                continue;
            }
            _ => continue,
        };
        match result {
            Ok(()) => info!(
                check = check.id.as_str(),
                "fixed host setting: {}", check.detail
            ),
            Err(e) => warn!(check = check.id.as_str(), "cannot fix host setting: {e}"),
        }
    }
}

/// Logs which DLL the Remote Desktop service loads, and its version, when the service
/// starts and whenever either changes (a Windows update, say). Read only.
fn log_service_files(facts: &HostFacts) {
    static LAST: Mutex<Option<(Option<String>, Option<String>)>> = Mutex::new(None);
    let now = (facts.service_dll.clone(), facts.service_dll_version.clone());
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_ref() == Some(&now) {
        return;
    }
    let windows_own = match (&facts.service_dll, &facts.windows_service_dll) {
        (Some(dll), Some(own)) => dll.eq_ignore_ascii_case(own),
        _ => false,
    };
    info!(
        dll = now.0.as_deref().unwrap_or("unknown"),
        version = now.1.as_deref().unwrap_or("unknown"),
        windows_own,
        "Remote Desktop service files"
    );
    *last = Some(now);
}

/// Whether this is a client edition of Windows with more than one graphics card
/// (see `Setting::data`).
pub fn several_cards() -> bool {
    use nim_win::adapters::Vendor;
    // Copies count: Windows may spread sessions over them too.
    let cards = nim_win::adapters::hardware_and_copies()
        .into_iter()
        .filter(|a| a.vendor != Vendor::Microsoft)
        .count();
    // The editions that need the patch are the client ones.
    cards > 1 && edition_needs_patch()
}

/// Whether sessions render on a graphics card, as Windows is set now.
pub fn sessions_use_gpu() -> bool {
    read_setting(Performance::GpuRendering) != Some(0)
}

fn read_setting(setting: Performance) -> Option<u32> {
    registry::read_dword(setting.key(), setting.value_name())
}

/// Whether Windows has each setting on now, in `Performance::ALL` order.
pub fn performance_now() -> Vec<bool> {
    let several_cards = several_cards();
    Performance::ALL
        .into_iter()
        .map(|setting| setting.is_on(read_setting(setting), several_cards))
        .collect()
}

/// What correcting the performance settings did.
#[derive(Debug, Default)]
pub struct Corrected {
    pub changed: Vec<Performance>,
    pub problems: Vec<String>,
}

/// Brings Windows to `wanted`, writing only the values that differ, then checks
/// that Windows kept them.
pub fn correct_performance(wanted: &PerformanceSettings) -> Corrected {
    let mut corrected = Corrected::default();
    let several_cards = several_cards();
    // Writes Windows refused, so the verification below does not blame Group
    // Policy for them as well.
    let mut failed_settings: Vec<Performance> = Vec::new();
    let mut failed_companions: Vec<&'static str> = Vec::new();
    for correction in performance::corrections(wanted, several_cards, read_setting) {
        let setting = correction.setting;
        let (key, name) = (setting.key(), setting.value_name());
        let result = match correction.data {
            Some(data) => registry::write_dword(key, name, data),
            None => registry::delete_value(key, name),
        };
        match result {
            Ok(()) => {
                info!(
                    setting = name,
                    data = ?correction.data,
                    "performance setting corrected: {}",
                    setting.label()
                );
                corrected.changed.push(setting);
            }
            Err(e) => {
                warn!(setting = name, "cannot set {}: {e}", setting.label());
                failed_settings.push(setting);
                corrected
                    .problems
                    .push(format!("Cannot set {}: {e}", setting.label()));
            }
        }
    }
    // The WDDM display-driver policy that goes with GPU rendering.
    for companion in
        performance::graphics_corrections(wanted, |name| registry::read_dword(POLICY, name))
    {
        let result = match companion.data {
            Some(data) => registry::write_dword(POLICY, companion.name, data),
            None => registry::delete_value(POLICY, companion.name),
        };
        match result {
            Ok(()) => {
                info!(
                    setting = companion.name,
                    data = ?companion.data,
                    "performance setting corrected: WDDM display driver for sessions"
                );
                if !corrected.changed.contains(&Performance::GpuRendering) {
                    corrected.changed.push(Performance::GpuRendering);
                }
            }
            Err(e) => {
                warn!(
                    setting = companion.name,
                    "cannot set {}: {e}", companion.name
                );
                failed_companions.push(companion.name);
                corrected
                    .problems
                    .push(format!("Cannot set {}: {e}", companion.name));
            }
        }
    }
    for correction in performance::corrections(wanted, several_cards, read_setting) {
        if corrected.changed.contains(&correction.setting)
            && !failed_settings.contains(&correction.setting)
        {
            corrected.problems.push(format!(
                "Windows did not keep {}; Group Policy may set it",
                correction.setting.label()
            ));
        }
    }
    for companion in
        performance::graphics_corrections(wanted, |name| registry::read_dword(POLICY, name))
    {
        if !failed_companions.contains(&companion.name) {
            corrected.problems.push(format!(
                "Windows did not keep {}; Group Policy may set it",
                companion.name
            ));
        }
    }
    corrected
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_patch_that_keeps_breaking_is_not_repaired_for_ever() {
        let start = Instant::now();
        let mut repairs = Vec::new();
        for n in 0..REPAIRS_AT_MOST {
            assert!(may_repair(&mut repairs, start), "{n}");
        }
        assert!(!may_repair(&mut repairs, start));
        assert!(may_repair(&mut repairs, start + REPAIRS_WITHIN));
    }

    #[test]
    fn a_failed_try_waits_longer_the_second_time() {
        let failed = |failures| PatchAttempt {
            at_ms: 1_000,
            action: "failed".into(),
            ok: false,
            restore_point: None,
            loaded: None,
            detail: None,
            failures,
            versions: String::new(),
        };
        assert!(waits(&failed(1), 1_000 + FIRST_BACKOFF_MS - 1));
        assert!(!waits(&failed(1), 1_000 + FIRST_BACKOFF_MS));
        assert!(waits(&failed(2), 1_000 + FIRST_BACKOFF_MS));
        assert!(!waits(&failed(2), 1_000 + REPAIR_BACKOFF_MS));
        assert!(!waits(&failed(2), 0), "the clock was set back");
        let worked = PatchAttempt {
            ok: true,
            ..failed(0)
        };
        assert!(!waits(&worked, 1_001));
    }
}
