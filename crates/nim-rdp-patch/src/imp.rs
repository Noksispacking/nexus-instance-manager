//! Installing, checking and removing the TermWrap ServiceDll shim.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use nim_core::error::{NimError, Result};
use nim_core::old_names;
use nim_win::{paths, process, rds, registry, restore, scm};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

/// TermWrap's version (its `ProductVersion` resource).
pub const TERMWRAP_VERSION: &str = "v0.7";
/// The shim DLL that replaces `termsrv.dll` as `TermService`'s `ServiceDll`.
pub const TERMWRAP_DLL: &str = "TermWrap.dll";
/// The disassembler `TermWrap.dll` imports; it must sit beside it.
pub const ZYDIS_DLL: &str = "Zydis.dll";
/// SHA-256 of the TermWrap v0.7 build in `payload/`.
pub const TERMWRAP_SHA256: &str =
    "c7daf1d00a52e0a3c6421a43a32ab02fbffc4d40da4cc96a60c81503819ff7f8";
/// SHA-256 of the Zydis build in `payload/`.
pub const ZYDIS_SHA256: &str = "ac49c789c90f0cc6b3356d87f60285c7d9f39e3de2dd13f6b0a1b29f02a0ab0f";

/// What is written into `%ProgramFiles%\nexus-instance-manager` when the patch is turned on.
const PAYLOAD: [(&str, &[u8], &str); 2] = [
    (
        TERMWRAP_DLL,
        include_bytes!("../payload/TermWrap.dll"),
        TERMWRAP_SHA256,
    ),
    (
        ZYDIS_DLL,
        include_bytes!("../payload/Zydis.dll"),
        ZYDIS_SHA256,
    ),
];

const SERVICE: &str = "TermService";
/// How long the restarted service must keep running with TermWrap to count as working.
const SETTLE: Duration = Duration::from_secs(3);
/// `TermService`'s `Parameters` key, where `ServiceDll` is set.
const PARAMETERS: &str = r"SYSTEM\CurrentControlSet\Services\TermService\Parameters";
/// Where the `ServiceDll` value before NIM's is kept, for inspection.
const PREVIOUS_VALUE: &str = "ServiceDll.nim-before";
/// The scheduled task RDP Wrapper's updater runs; it puts `rdpwrap.dll` back
/// as `ServiceDll`, which would displace TermWrap.
const WRAPPER_TASK: &str = "RDP Wrapper Autoupdate";
/// What the person does when another wrapper is in the way.
const CLOSE_WRAPPERS: &str = "Close all Remote Desktop sessions and other Remote Desktop wrappers \
    (such as RDPWrapKit or RDP Wrapper), then try again";
/// `ERROR_SHARING_VIOLATION`, `ERROR_LOCK_VIOLATION` and `ERROR_USER_MAPPED_FILE`:
/// another program has the file open or loaded.
const IN_USE: [i32; 3] = [32, 33, 1224];
/// The System Restore point's description.
const RESTORE_POINT: &str = "NIM: Remote Desktop patch (TermWrap)";

/// What `TermService` currently loads as its `ServiceDll`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Windows' own `termsrv.dll`.
    WindowsOwn,
    /// NIM's TermWrap.
    Ours {
        /// `TermWrap.dll` is loaded in the running `TermService` process.
        loaded: bool,
        /// Both DLLs are in place with the expected contents.
        files_ok: bool,
    },
    /// Some other DLL: RDP Wrapper's `rdpwrap.dll`, RDPWrapKit's own TermWrap, …
    /// Only the person replaces it (`enable`).
    Foreign,
    /// `ServiceDll` could not be read.
    Unknown,
}

impl State {
    /// Whether `ServiceDll` is NIM's TermWrap, loaded or not.
    pub fn is_ours(self) -> bool {
        matches!(self, State::Ours { .. })
    }
}

/// The Remote Desktop patch's state on this PC. Read only.
#[derive(Debug, Clone)]
pub struct Status {
    pub state: State,
    /// The configured `ServiceDll`, with `%…%` expanded; `None` if unreadable.
    pub service_dll: Option<String>,
    /// The folder NIM's programs live in (`%ProgramFiles%\nexus-instance-manager`), where the
    /// two DLLs are written.
    pub payload_dir: PathBuf,
    /// The path `TermWrap.dll` is (or would be) loaded from.
    pub termwrap_path: PathBuf,
    /// `TermWrap.dll` is loaded in the running `TermService` process.
    pub loaded: bool,
    /// Both DLLs in `payload_dir` have the expected contents.
    pub files_ok: bool,
}

/// What `enable` or `ensure` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Something was changed (files written, `ServiceDll` switched, service
    /// restarted). `false`: TermWrap was already active.
    pub changed: bool,
    /// The sequence number of the System Restore point made before patching,
    /// when one was made.
    pub restore_point: Option<i64>,
    /// Why no System Restore point was made, when Windows refused one (System
    /// Protection may be off for the system drive). Patching went on.
    pub restore_point_error: Option<String>,
    /// `TermWrap.dll` is loaded in `TermService` after the change.
    pub loaded: bool,
}

/// Reads the patch's state. Only reads: the registry, the two files in
/// `%ProgramFiles%\nexus-instance-manager` and the module list of the running `TermService`.
pub fn status() -> Status {
    let payload_dir = paths::install_dir()
        .unwrap_or_else(|_| PathBuf::from(r"C:\Program Files\nexus-instance-manager"));
    let termwrap_path = payload_dir.join(TERMWRAP_DLL);
    let service_dll = scm::service_dll(SERVICE);
    let loaded = service_loaded();
    let files = files_ok(&payload_dir, loaded);
    let mut state = classify(
        service_dll.as_deref(),
        &termwrap_path,
        rds::windows_service_dll().as_deref(),
        loaded,
        files,
    );
    // NIM's own from before its folder was renamed: the service moves it.
    if state == State::Foreign
        && let (Some(dll), Ok(old)) = (&service_dll, paths::old_install_dir())
        && same_path(dll, &old.join(TERMWRAP_DLL).to_string_lossy())
    {
        state = State::Ours {
            loaded: false,
            files_ok: files,
        };
    }
    Status {
        state,
        service_dll,
        payload_dir,
        termwrap_path,
        loaded,
        files_ok: files,
    }
}

/// Brings the patch up unless it is already active: what the service calls when
/// it starts, while the patch is on. An active TermWrap is left
/// alone (nothing is restarted); anything else — Windows' own `termsrv.dll`,
/// another wrapper, missing files or an unloaded shim — is patched or repaired. The
/// caller asks the person before it replaces another wrapper.
///
/// # Errors
///
/// When the files cannot be written, the registry cannot be changed or
/// `TermService` cannot be restarted.
pub fn ensure(timeout: Duration) -> Result<Report> {
    match status().state {
        State::Ours {
            loaded: true,
            files_ok: true,
        } => Ok(Report {
            changed: false,
            restore_point: None,
            restore_point_error: None,
            loaded: true,
        }),
        _ => enable(timeout),
    }
}

/// Points `TermService`'s `ServiceDll` at NIM's TermWrap and restarts it.
///
/// Before the `ServiceDll` is changed it makes a System Restore point (best
/// effort: patching goes on if Windows refuses), remembers the previous
/// `ServiceDll` in `ServiceDll.nim-before`, and turns off RDP Wrapper's
/// autoupdate task when the pc had RDP Wrapper. When NIM's TermWrap is already
/// configured the files are rewritten only where they differ and the service is
/// restarted only when the shim is not loaded.
///
/// If `TermService` does not run with TermWrap, Windows' own `termsrv.dll` is put back
/// and the service restarted once more, so that Remote Desktop itself keeps working.
///
/// # Errors
///
/// When the files cannot be written, the registry cannot be changed or
/// `TermService` does not run with TermWrap. It says whether Windows' own is back.
pub fn enable(timeout: Duration) -> Result<Report> {
    let before = status();
    if let State::Ours {
        loaded: true,
        files_ok: true,
    } = before.state
    {
        return Ok(Report {
            changed: false,
            restore_point: None,
            restore_point_error: None,
            loaded: true,
        });
    }
    std::fs::create_dir_all(&before.payload_dir)
        .map_err(|e| NimError::io(e, format!("cannot create {}", before.payload_dir.display())))?;
    let mut restore_point = None;
    let mut restore_point_error = None;
    let switching = !before.state.is_ours();
    if switching {
        let earlier = earlier_restore_points();
        match restore::create_restore_point(RESTORE_POINT) {
            Ok(sequence) => {
                // Windows may keep a recent restore point instead of making a
                // new one (one per 24 hours by default) and return its sequence
                // number: never remove that one, and only call it created when
                // it was not one of NIM's earlier points.
                if earlier.contains(&sequence) {
                    info!(
                        sequence,
                        "Windows kept its recent System Restore point for the patch"
                    );
                } else {
                    info!(
                        sequence,
                        "created a System Restore point before patching Remote Desktop"
                    );
                }
                restore_point = Some(sequence);
                remove_restore_points(&superseded(&earlier, sequence));
            }
            Err(e) => {
                warn!(
                    "no System Restore point before patching Remote Desktop (patching anyway): {e}"
                );
                restore_point_error = Some(format!(
                    "{e}; System Protection may be turned off for the system drive"
                ));
            }
        }
        if let Some(previous) = &before.service_dll
            && previous_service_dll().is_none()
        {
            let _ = registry::write_expand_string(PARAMETERS, PREVIOUS_VALUE, previous);
        }
        if before
            .service_dll
            .as_deref()
            .is_some_and(|dll| dll.to_ascii_lowercase().contains("rdpwrap"))
        {
            disable_wrapper_autoupdate();
        }
    }
    if let Err(e) = write_payload(&before.payload_dir) {
        // Already configured, but its files are gone (an antivirus program, say): the
        // service could not start with it again.
        return Err(if switching {
            e
        } else {
            put_back(&e.to_string(), &[], timeout)
        });
    }
    let text = before
        .termwrap_path
        .to_str()
        .ok_or_else(|| {
            NimError::InvalidOperation(format!(
                "{} is not valid UTF-8",
                before.termwrap_path.display()
            ))
        })?
        .to_owned();
    registry::write_expand_string(PARAMETERS, "ServiceDll", &text).map_err(|e| {
        NimError::InvalidOperation(format!("cannot write TermService's ServiceDll: {e}"))
    })?;
    registry::write_dword(PARAMETERS, "ServiceDllUnloadOnStop", 1).map_err(|e| {
        NimError::InvalidOperation(format!("cannot write ServiceDllUnloadOnStop: {e}"))
    })?;
    let dependents = scm::running_dependents(SERVICE).unwrap_or_default();
    // Only when nothing had to be changed: after a crash Windows starts the service
    // again by itself, with TermWrap. Stopping that one would end the connections
    // instances have made to it since.
    let only_unloaded = matches!(
        before.state,
        State::Ours {
            loaded: false,
            files_ok: true
        }
    );
    let restarted = restart(timeout, &|| only_unloaded && service_loaded());
    let loaded = wait_loaded() && stays_loaded();
    if !loaded {
        let state = scm::query(SERVICE).ok().flatten().map(|info| info.state);
        if must_put_back(restarted.is_ok(), state) {
            let mut why = match restarted {
                Err(e) => e.to_string(),
                Ok(()) => format!("{SERVICE} stopped soon after it started"),
            };
            if let Some(dll) = other_termwrap() {
                why += &format!("; {dll} is still loaded. {CLOSE_WRAPPERS}");
            }
            return Err(put_back(&why, &dependents, timeout));
        }
    } else if let Err(e) = restarted {
        // The service itself is fine: one that depends on it is not.
        warn!("Remote Desktop patch (TermWrap): {e}");
    }
    if !loaded {
        warn!(
            dll = %before.termwrap_path.display(),
            "TermWrap is configured but not loaded in {SERVICE}"
        );
    }
    info!(
        path = %before.termwrap_path.display(),
        loaded,
        "Remote Desktop patch (TermWrap) applied"
    );
    Ok(Report {
        changed: true,
        restore_point,
        restore_point_error,
        loaded,
    })
}

/// Points `ServiceDll` at the TermWrap in `%ProgramFiles%\nexus-instance-manager` when it
/// names the one in `old`, NIM's folder before it was renamed. `TermService` is
/// not restarted: it keeps the DLL it has loaded, the same one, until it next
/// starts. Returns whether anything was changed.
///
/// # Errors
///
/// When the files cannot be written or the registry cannot be changed.
pub fn move_from(old: &Path) -> Result<bool> {
    let now = status();
    let theirs = old.join(TERMWRAP_DLL);
    if !now
        .service_dll
        .as_deref()
        .is_some_and(|dll| same_path(dll, &theirs.to_string_lossy()))
    {
        return Ok(false);
    }
    write_payload(&now.payload_dir)?;
    registry::write_expand_string(
        PARAMETERS,
        "ServiceDll",
        &now.termwrap_path.to_string_lossy(),
    )
    .map_err(|e| {
        NimError::InvalidOperation(format!("cannot write TermService's ServiceDll: {e}"))
    })?;
    Ok(true)
}

/// Whether Windows' own `termsrv.dll` has to come back, when TermWrap is not loaded
/// after a restart. Not while the service is still starting: a PC that has just been
/// turned on can be slow. Pure, for tests.
fn must_put_back(restarted: bool, state: Option<scm::RunState>) -> bool {
    match state {
        Some(scm::RunState::Starting) => false,
        Some(scm::RunState::Running) => !restarted,
        _ => true,
    }
}

/// Undoes a patch that `TermService` does not run with, for the reason `why`. Returns
/// the error to report.
fn put_back(why: &str, dependents: &[String], timeout: Duration) -> NimError {
    warn!(
        "the Remote Desktop patch (TermWrap) does not work here, putting Windows' own back: {why}"
    );
    let done =
        write_windows_own().and_then(|own| restart_surely(dependents, timeout).map(|()| own));
    NimError::InvalidOperation(match done {
        Ok(own) => {
            info!(service_dll = %own, "Remote Desktop runs with Windows' own file again");
            format!("{why}; Remote Desktop runs without the patch again")
        }
        Err(e) => format!(
            "{why}; Windows' own file was to be put back, but Remote Desktop does not run \
             with it either ({e}): restart Windows"
        ),
    })
}

/// Restarts `TermService` with Windows' own file, which must not stay stopped: tried
/// twice, since the first can run out of time while the service is still stopping.
fn restart_surely(dependents: &[String], timeout: Duration) -> Result<()> {
    scm::restart_and_start(SERVICE, dependents, timeout)
        .or_else(|e| {
            warn!("cannot restart {SERVICE}, trying once more: {e}");
            scm::restart_and_start(SERVICE, dependents, timeout)
        })
        .map_err(|e| NimError::InvalidOperation(format!("cannot restart {SERVICE}: {e}")))
}

/// Points `ServiceDll` at Windows' own `termsrv.dll`, and returns its path.
fn write_windows_own() -> Result<String> {
    let own = rds::windows_service_dll()
        .ok_or_else(|| NimError::InvalidOperation("SystemRoot is not set".into()))?;
    registry::write_expand_string(PARAMETERS, "ServiceDll", &own).map_err(|e| {
        NimError::InvalidOperation(format!("cannot write TermService's ServiceDll: {e}"))
    })?;
    Ok(own)
}

/// Whether `TermService` runs, or starts next, without any patch: Windows' own
/// `termsrv.dll` is set, or NIM's TermWrap is but is not loaded. Another program's
/// wrapper counts as a patch.
pub fn is_unpatched() -> bool {
    let Some(dll) = scm::service_dll(SERVICE) else {
        return false;
    };
    if rds::windows_service_dll().is_some_and(|own| same_path(&dll, &own)) {
        return true;
    }
    paths::install_dir().is_ok_and(|dir| same_path(&dll, &dir.join(TERMWRAP_DLL).to_string_lossy()))
        && !service_loaded()
}

/// Points `ServiceDll` back at Windows' own `termsrv.dll` and restarts
/// `TermService`. The DLLs in `%ProgramFiles%\nexus-instance-manager` are left where they are.
/// Does nothing when `ServiceDll` is not NIM's TermWrap.
///
/// # Errors
///
/// When the registry cannot be changed or `TermService` cannot be restarted.
pub fn disable(timeout: Duration) -> Result<()> {
    if !status().state.is_ours() {
        return Ok(());
    }
    let own = write_windows_own()?;
    let dependents = scm::running_dependents(SERVICE).unwrap_or_default();
    restart_surely(&dependents, timeout)?;
    info!(service_dll = %own, "Remote Desktop patch (TermWrap) removed");
    Ok(())
}

/// The `ServiceDll` from before the patch, if one was noted (also by a version from
/// before NIM's names changed).
pub fn previous_service_dll() -> Option<String> {
    [PREVIOUS_VALUE, old_names::PREVIOUS_SERVICE_DLL]
        .into_iter()
        .find_map(|name| registry::read_string(PARAMETERS, name))
}

/// Deletes the note [`previous_service_dll`] reads.
pub fn forget_previous_service_dll() {
    for name in [PREVIOUS_VALUE, old_names::PREVIOUS_SERVICE_DLL] {
        let _ = registry::delete_value(PARAMETERS, name);
    }
}

/// Which state `service_dll` means. Pure, for tests.
fn classify(
    service_dll: Option<&str>,
    termwrap_path: &Path,
    windows_own: Option<&str>,
    loaded: bool,
    files_ok: bool,
) -> State {
    match service_dll {
        None => State::Unknown,
        Some(dll) if same_path(dll, &termwrap_path.to_string_lossy()) => {
            State::Ours { loaded, files_ok }
        }
        Some(dll) if windows_own.is_some_and(|own| same_path(dll, own)) => State::WindowsOwn,
        Some(_) => State::Foreign,
    }
}

/// Whether two Windows paths name the same file, ignoring case, `/` vs `\` and a
/// trailing separator.
pub fn same_path(a: &str, b: &str) -> bool {
    let norm = |p: &str| {
        p.trim()
            .trim_end_matches(['\\', '/'])
            .replace('/', "\\")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// What a payload file on disk is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnDisk {
    Expected,
    /// Missing, unreadable or another file.
    Other,
    /// Another program keeps it from being read.
    InUse,
}

/// Compares the file at `path` with the `len` bytes whose SHA-256 is `sha`.
fn on_disk(path: &Path, len: usize, sha: &str) -> OnDisk {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if is_in_use(&e) => return OnDisk::InUse,
        Err(_) => return OnDisk::Other,
    };
    if data.len() == len && format!("{:x}", Sha256::digest(&data)) == sha {
        OnDisk::Expected
    } else {
        OnDisk::Other
    }
}

fn is_in_use(e: &std::io::Error) -> bool {
    e.raw_os_error().is_some_and(|code| IN_USE.contains(&code))
}

/// Both payload DLLs are in `dir` with the expected contents. While NIM's shim is
/// `loaded`, a file that another program keeps from being read counts as well: the
/// patch works, and repairing it would only end every session.
fn files_ok(dir: &Path, loaded: bool) -> bool {
    PAYLOAD.iter().all(
        |(name, bytes, sha)| match on_disk(&dir.join(name), bytes.len(), sha) {
            OnDisk::Expected => true,
            OnDisk::InUse => loaded,
            OnDisk::Other => false,
        },
    )
}

/// The paths of every `TermWrap.dll` loaded in the running `TermService` process.
fn loaded_termwraps() -> Vec<String> {
    scm::process_id(SERVICE)
        .and_then(|pid| process::module_paths(pid).ok())
        .map(termwraps)
        .unwrap_or_default()
}

fn termwraps(modules: Vec<String>) -> Vec<String> {
    modules
        .into_iter()
        .filter(|path| {
            path.rsplit('\\')
                .next()
                .is_some_and(|name| name.eq_ignore_ascii_case(TERMWRAP_DLL))
        })
        .collect()
}

/// The folders NIM's own shim may be loaded from: the old one until `TermService`
/// restarts after a move (`move_from`).
fn own_folders() -> Vec<PathBuf> {
    [paths::install_dir(), paths::old_install_dir()]
        .into_iter()
        .flatten()
        .collect()
}

/// Whether `dll` is the shim in one of `folders`. By its whole path: RDPWrapKit's
/// has the same name.
fn is_own(dll: &str, folders: &[PathBuf]) -> bool {
    folders
        .iter()
        .any(|folder| same_path(dll, &folder.join(TERMWRAP_DLL).to_string_lossy()))
}

/// Whether NIM's `TermWrap.dll` is loaded in the running `TermService` process.
fn service_loaded() -> bool {
    let folders = own_folders();
    loaded_termwraps().iter().any(|dll| is_own(dll, &folders))
}

/// Another program's `TermWrap.dll` that `TermService` still has loaded.
fn other_termwrap() -> Option<String> {
    let folders = own_folders();
    loaded_termwraps()
        .into_iter()
        .find(|dll| !is_own(dll, &folders))
}

/// Writes the payload DLLs into `dir`, replacing only what differs. A loaded DLL
/// cannot be overwritten in place, so an old copy is renamed aside first.
fn write_payload(dir: &Path) -> Result<()> {
    for (name, bytes, sha) in PAYLOAD {
        let path = dir.join(name);
        match on_disk(&path, bytes.len(), sha) {
            OnDisk::Expected => continue,
            OnDisk::InUse => return Err(in_use(&path)),
            OnDisk::Other => {}
        }
        if path.exists() {
            // One set aside earlier can itself still be loaded.
            for n in 0..10 {
                let old = dir.join(format!("{name}.{n}.old"));
                if std::fs::rename(&path, &old).is_ok() {
                    break;
                }
            }
        }
        std::fs::write(&path, bytes).map_err(|e| {
            if is_in_use(&e) {
                in_use(&path)
            } else {
                NimError::io(e, format!("cannot write {}", path.display()))
            }
        })?;
    }
    if !files_ok(dir, false) {
        return Err(NimError::InvalidOperation(format!(
            "the TermWrap files in {} are not the expected ones",
            dir.display()
        )));
    }
    Ok(())
}

fn in_use(path: &Path) -> NimError {
    NimError::InvalidOperation(format!(
        "another program is using {}. {CLOSE_WRAPPERS}",
        path.display()
    ))
}

/// Restarts `TermService`, unless `keep` says that it runs as it should by the time it
/// would be stopped.
fn restart(timeout: Duration, keep: &dyn Fn() -> bool) -> Result<()> {
    scm::restart_unless(SERVICE, timeout, keep)
        .map(|restarted| {
            if !restarted {
                info!("{SERVICE} already runs with TermWrap again; not restarted");
            }
        })
        .map_err(|e| NimError::InvalidOperation(format!("cannot restart {SERVICE}: {e}")))
}

/// Waits up to ten seconds for `TermWrap.dll` to show up in the restarted
/// service's process.
fn wait_loaded() -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if service_loaded() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
}

/// Whether TermWrap is still loaded after [`SETTLE`]: a service that crashes with it
/// can reach running first.
fn stays_loaded() -> bool {
    std::thread::sleep(SETTLE);
    service_loaded()
}

/// The sequence numbers of the System Restore points NIM's patch made earlier
/// (they carry the same description). Empty when there are none, or when they
/// cannot be listed.
fn earlier_restore_points() -> Vec<i64> {
    let script = format!(
        "Get-ComputerRestorePoint -ErrorAction SilentlyContinue | Where-Object {{ $_.Description -in '{RESTORE_POINT}', '{}' }} | ForEach-Object {{ $_.SequenceNumber }}",
        old_names::RESTORE_POINT
    );
    let output = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .output();
    match output {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.trim().parse::<i64>().ok())
            .collect(),
        Ok(out) => {
            warn!(
                "cannot list earlier System Restore points of NIM's Remote Desktop patch: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            Vec::new()
        }
        Err(e) => {
            warn!("cannot run powershell.exe to list earlier System Restore points: {e}");
            Vec::new()
        }
    }
}

/// Which of the `earlier` restore points are not needed beside the new one: all but the
/// oldest, which holds the PC as it was before NIM first changed it.
fn superseded(earlier: &[i64], new: i64) -> Vec<i64> {
    let oldest = earlier.iter().min().copied();
    earlier
        .iter()
        .copied()
        .filter(|&s| s != new && Some(s) != oldest)
        .collect()
}

/// Removes System Restore points of earlier installs of the patch. Best effort: each
/// failure is logged.
fn remove_restore_points(sequences: &[i64]) {
    for &sequence in sequences {
        match restore::remove_restore_point(sequence) {
            Ok(()) => info!(
                sequence,
                "removed an earlier System Restore point of NIM's Remote Desktop patch"
            ),
            Err(e) => warn!("{e}"),
        }
    }
}

/// Best effort: stops RDP Wrapper's scheduled task from putting `rdpwrap.dll`
/// back as `ServiceDll`.
fn disable_wrapper_autoupdate() {
    let queried = Command::new("schtasks.exe")
        .args(["/Query", "/TN", WRAPPER_TASK])
        .output();
    match queried {
        Ok(out) if out.status.success() => {
            let changed = Command::new("schtasks.exe")
                .args(["/Change", "/TN", WRAPPER_TASK, "/Disable"])
                .output();
            match changed {
                Ok(done) if done.status.success() => {
                    info!(
                        task = WRAPPER_TASK,
                        "disabled RDP Wrapper's autoupdate task"
                    )
                }
                Ok(done) => warn!(
                    task = WRAPPER_TASK,
                    "cannot disable RDP Wrapper's autoupdate task: {}",
                    String::from_utf8_lossy(&done.stderr).trim()
                ),
                Err(e) => warn!("cannot run schtasks: {e}"),
            }
        }
        Ok(_) => {}
        Err(e) => warn!("cannot run schtasks: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_matches_its_pinned_hashes() {
        for (name, bytes, sha) in PAYLOAD {
            let mut hasher = Sha256::new();
            hasher.update(bytes);
            assert_eq!(format!("{:x}", hasher.finalize()), sha, "{name}");
        }
    }

    #[test]
    fn the_first_restore_point_is_kept() {
        assert_eq!(superseded(&[], 7), [0i64; 0]);
        assert_eq!(superseded(&[5], 7), [0i64; 0]);
        assert_eq!(superseded(&[6, 5, 4], 7), [6, 5]);
        // Windows kept a recent one instead of making another.
        assert_eq!(superseded(&[4, 5, 6], 6), [5]);
    }

    #[test]
    fn windows_own_comes_back_unless_the_service_may_still_start() {
        use scm::RunState::{Running, Starting, Stopped, Stopping};
        for (restarted, state, back) in [
            (false, Some(Stopped), true),
            (false, Some(Stopping), true),
            (false, None, true),
            // Could not be stopped: the old one still runs, without TermWrap.
            (false, Some(Running), true),
            (false, Some(Starting), false),
            (true, Some(Stopped), true),
            (true, Some(Running), false),
        ] {
            assert_eq!(
                must_put_back(restarted, state),
                back,
                "{restarted} {state:?}"
            );
        }
    }

    #[test]
    fn classify_recognises_ours_windows_own_and_foreign() {
        let ours = Path::new(r"C:\Program Files\nexus-instance-manager\TermWrap.dll");
        let own = Some(r"C:\Windows\System32\termsrv.dll");
        assert_eq!(
            classify(
                Some(r"c:\program files\nexus-instance-manager\termwrap.dll"),
                ours,
                own,
                true,
                true
            ),
            State::Ours {
                loaded: true,
                files_ok: true
            }
        );
        assert_eq!(
            classify(
                Some(r"C:\Windows\System32\TERMSRV.dll"),
                ours,
                own,
                false,
                true
            ),
            State::WindowsOwn
        );
        assert_eq!(
            classify(
                Some(r"C:\Program Files\RDP Wrapper\rdpwrap.dll"),
                ours,
                own,
                false,
                true
            ),
            State::Foreign
        );
        assert_eq!(classify(None, ours, own, false, false), State::Unknown);
    }

    #[test]
    fn ours_without_loaded_shim_or_files_is_not_ok() {
        assert!(
            State::Ours {
                loaded: false,
                files_ok: true
            }
            .is_ours()
        );
        assert!(!State::WindowsOwn.is_ours());
        assert!(!State::Foreign.is_ours());
    }

    #[test]
    fn paths_compare_ignoring_case_and_separators() {
        assert!(same_path(
            r"C:\Program Files\nexus-instance-manager\TermWrap.dll",
            "c:/program files/nexus-instance-manager/termwrap.dll"
        ));
        assert!(!same_path(
            r"C:\Windows\System32\termsrv.dll",
            r"C:\Program Files\nexus-instance-manager\TermWrap.dll"
        ));
    }
    /// An empty folder of this test's own, removed at the end.
    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("nim-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Another program that keeps a file to itself, as a wrapper does.
    struct Holder(std::process::Child);

    impl Holder {
        fn of(path: &Path) -> Self {
            use std::io::{BufRead, BufReader};
            let script = format!(
                "$f = [IO.File]::Open('{}', 'Open', 'Read', 'None'); 'held'; Start-Sleep 60",
                path.display()
            );
            let mut child = Command::new("powershell.exe")
                .args(["-NoProfile", "-NonInteractive", "-Command", &script])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            let mut line = String::new();
            BufReader::new(child.stdout.take().unwrap())
                .read_line(&mut line)
                .unwrap();
            assert_eq!(line.trim(), "held");
            Self(child)
        }
    }

    impl Drop for Holder {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_dll_another_program_holds_asks_to_close_wrappers() {
        let folder = Folder::new("held-dll");
        let dll = folder.0.join(TERMWRAP_DLL);
        std::fs::write(&dll, b"another wrapper's").unwrap();
        let holder = Holder::of(&dll);
        let error = write_payload(&folder.0).unwrap_err().to_string();
        assert!(error.contains("another program is using"), "{error}");
        assert!(error.contains(CLOSE_WRAPPERS), "{error}");
        // Try again, once it is closed.
        drop(holder);
        write_payload(&folder.0).unwrap();
        assert!(files_ok(&folder.0, false));
    }

    #[test]
    fn a_working_patch_is_left_alone_while_its_file_is_held() {
        let folder = Folder::new("held-own-dll");
        write_payload(&folder.0).unwrap();
        let _holder = Holder::of(&folder.0.join(TERMWRAP_DLL));
        assert!(files_ok(&folder.0, true));
        assert!(!files_ok(&folder.0, false));
    }

    #[test]
    fn a_termwrap_loaded_from_another_folder_is_not_nims() {
        // Any DLL will do: only where it is loaded from counts.
        let theirs = Folder::new("rdpwrapkit");
        let dll = theirs.0.join(TERMWRAP_DLL);
        let system = PathBuf::from(std::env::var_os("SystemRoot").unwrap());
        std::fs::copy(system.join(r"System32\version.dll"), &dll).unwrap();
        // The program with the DLL loaded, as TermService has it: this copy of
        // PowerShell, which ends with the test.
        use std::io::{BufRead, BufReader};
        let script = format!(
            "Add-Type -Namespace W -Name K -MemberDefinition '[DllImport(\"kernel32\", \
             CharSet=CharSet.Unicode)] public static extern IntPtr LoadLibrary(string p);'; \
             if ([W.K]::LoadLibrary('{}') -ne 0) {{ 'held' }}; Start-Sleep 60",
            dll.display()
        );
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let loader = Holder(child);
        assert_eq!(line.trim(), "held");
        let loaded = termwraps(process::module_paths(loader.0.id()).unwrap());
        assert_eq!(loaded.len(), 1, "{loaded:?}");
        let nims = [PathBuf::from(r"C:\Program Files\nexus-instance-manager")];
        assert!(!is_own(&loaded[0], &nims));
        // Its folder can still be written to: the loaded file is set aside.
        write_payload(&theirs.0).unwrap();
        assert!(files_ok(&theirs.0, false));
        drop(loader);
    }
}
