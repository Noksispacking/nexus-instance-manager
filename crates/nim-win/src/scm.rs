//! Installing, removing and running the Windows service.

use std::ffi::c_void;
use std::sync::{Arc, OnceLock};
use std::thread::sleep;
use std::time::{Duration, Instant};

use nim_core::stop::{StopFlag, Wake};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_INSUFFICIENT_BUFFER, ERROR_MORE_DATA,
    ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_CANNOT_ACCEPT_CTRL, ERROR_SERVICE_DOES_NOT_EXIST,
    ERROR_SERVICE_EXISTS, ERROR_SERVICE_NOT_ACTIVE, ERROR_SERVICE_SPECIFIC_ERROR, ERROR_TIMEOUT,
    NO_ERROR,
};
use windows::Win32::System::Services::{
    ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
    CreateServiceW, DeleteService, ENUM_SERVICE_STATE, ENUM_SERVICE_STATUSW, ENUM_SERVICE_TYPE,
    EnumDependentServicesW, OpenSCManagerW, OpenServiceW, QUERY_SERVICE_CONFIGW,
    QueryServiceConfig2W, QueryServiceConfigW, QueryServiceStatus, QueryServiceStatusEx,
    RegisterServiceCtrlHandlerExW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_CONNECT,
    SC_MANAGER_CREATE_SERVICE, SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SESSIONCHANGE,
    SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ACTIVE, SERVICE_AUTO_START,
    SERVICE_BOOT_START, SERVICE_CHANGE_CONFIG, SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
    SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS,
    SERVICE_CONFIG_FAILURE_ACTIONS_FLAG, SERVICE_CONTINUE_PENDING, SERVICE_CONTROL_INTERROGATE,
    SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
    SERVICE_DELAYED_AUTO_START_INFO, SERVICE_DEMAND_START, SERVICE_DESCRIPTIONW, SERVICE_DISABLED,
    SERVICE_ENUMERATE_DEPENDENTS, SERVICE_ERROR, SERVICE_ERROR_NORMAL,
    SERVICE_FAILURE_ACTIONS_FLAG, SERVICE_FAILURE_ACTIONSW, SERVICE_NO_CHANGE,
    SERVICE_PAUSE_PENDING, SERVICE_PAUSED, SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS,
    SERVICE_RUNNING, SERVICE_START, SERVICE_START_PENDING, SERVICE_START_TYPE, SERVICE_STATE_ALL,
    SERVICE_STATUS, SERVICE_STATUS_CURRENT_STATE, SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS,
    SERVICE_STOP, SERVICE_STOP_PENDING, SERVICE_STOPPED, SERVICE_SYSTEM_START,
    SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SetServiceStatus, StartServiceCtrlDispatcherW,
    StartServiceW,
};
use windows::core::{Error, PCWSTR, PWSTR, Result};

use crate::wide;

/// `DELETE` standard access right.
const DELETE: u32 = 0x0001_0000;

struct ScHandle(SC_HANDLE);

impl Drop for ScHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseServiceHandle(self.0);
        }
    }
}

fn open_manager(access: u32) -> Result<ScHandle> {
    Ok(ScHandle(unsafe {
        OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), access)?
    }))
}

fn open_service(manager: &ScHandle, name: &str, access: u32) -> Result<ScHandle> {
    let name = wide(name);
    Ok(ScHandle(unsafe {
        OpenServiceW(manager.0, PCWSTR(name.as_ptr()), access)?
    }))
}

pub struct ServiceSpec<'a> {
    pub name: &'a str,
    pub display_name: &'a str,
    pub description: &'a str,
    /// Full command line, with the executable path quoted.
    pub command_line: &'a str,
}

/// What `install` did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Installed {
    /// The service was created and started.
    Created,
    /// It existed and was stopped; it now runs `spec`'s command line.
    Started,
    /// It was running and was restarted, to run another program or as asked.
    Restarted,
    /// It was already running `spec`'s command line, and was left running.
    AlreadyRunning,
}

/// Creates an auto-start service running as LocalSystem, then starts it. If the
/// service exists, points it at `spec`'s command line and makes sure it runs: a
/// running service is restarted only when its command line changed or `restart`.
///
/// # Errors
///
/// When the service control manager refuses to create, change or start the service (it
/// needs administrator rights).
pub fn install(spec: &ServiceSpec, restart: bool) -> Result<Installed> {
    let manager = open_manager(SC_MANAGER_CREATE_SERVICE)?;
    let name = wide(spec.name);
    let display = wide(spec.display_name);
    let command = wide(spec.command_line);
    let created = unsafe {
        CreateServiceW(
            manager.0,
            PCWSTR(name.as_ptr()),
            PCWSTR(display.as_ptr()),
            SERVICE_CHANGE_CONFIG | SERVICE_START,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            PCWSTR(command.as_ptr()),
            PCWSTR::null(),
            None,
            PCWSTR::null(),
            PCWSTR::null(),
            PCWSTR::null(),
        )
    };
    let service = match created {
        Ok(handle) => ScHandle(handle),
        Err(e) if e.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
            return update(&manager, spec, restart);
        }
        Err(e) => return Err(e),
    };
    describe(&service, spec)?;
    unsafe { StartServiceW(service.0, None)? };
    Ok(Installed::Created)
}

/// The existing service: its command line, description and recovery as `spec`
/// says, and running.
fn update(manager: &ScHandle, spec: &ServiceSpec, restart: bool) -> Result<Installed> {
    let service = open_service(
        manager,
        spec.name,
        SERVICE_CHANGE_CONFIG
            | SERVICE_QUERY_CONFIG
            | SERVICE_QUERY_STATUS
            | SERVICE_START
            | SERVICE_STOP,
    )?;
    let changed = command_line(&service)?.is_none_or(|current| current != spec.command_line);
    if changed {
        let command = wide(spec.command_line);
        let display = wide(spec.display_name);
        unsafe {
            ChangeServiceConfigW(
                service.0,
                ENUM_SERVICE_TYPE(SERVICE_NO_CHANGE),
                SERVICE_START_TYPE(SERVICE_NO_CHANGE),
                SERVICE_ERROR(SERVICE_NO_CHANGE),
                PCWSTR(command.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR::null(),
                PCWSTR(display.as_ptr()),
            )?;
        }
    }
    describe(&service, spec)?;
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service.0, &mut status)? };
    let running = status.dwCurrentState != SERVICE_STOPPED;
    let timeout = Duration::from_secs(30);
    if running && !(changed || restart) {
        return Ok(Installed::AlreadyRunning);
    }
    if running {
        stop_and_wait(manager, spec.name, timeout)?;
    }
    start_and_wait(manager, spec.name, timeout)?;
    Ok(if running {
        Installed::Restarted
    } else {
        Installed::Started
    })
}

fn describe(service: &ScHandle, spec: &ServiceSpec) -> Result<()> {
    let mut text = wide(spec.description);
    let description = SERVICE_DESCRIPTIONW {
        lpDescription: PWSTR(text.as_mut_ptr()),
    };
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DESCRIPTION,
            Some((&description as *const SERVICE_DESCRIPTIONW).cast()),
        )?;
    }
    restart_on_failure(service)
}

/// Reads the service's configuration and hands it to `read`; `None` when the service
/// control manager returns none.
fn with_config<T>(
    service: &ScHandle,
    read: impl FnOnce(&QUERY_SERVICE_CONFIGW, *const u16) -> T,
) -> Result<Option<T>> {
    let mut needed = 0u32;
    match unsafe { QueryServiceConfigW(service.0, None, 0, &mut needed) } {
        Ok(()) => return Ok(None),
        Err(e) if e.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {}
        Err(e) => return Err(e),
    }
    // u64 elements keep the buffer aligned for QUERY_SERVICE_CONFIGW.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    unsafe {
        QueryServiceConfigW(
            service.0,
            Some(buffer.as_mut_ptr().cast::<QUERY_SERVICE_CONFIGW>()),
            (buffer.len() * 8) as u32,
            &mut needed,
        )?;
        // The strings the structure points to are inside the buffer; `end` bounds them.
        let end = buffer.as_ptr().add(buffer.len()).cast::<u16>();
        Ok(Some(read(
            &*buffer.as_ptr().cast::<QUERY_SERVICE_CONFIGW>(),
            end,
        )))
    }
}

/// The command line a service runs, if it can be read.
fn command_line(service: &ScHandle) -> Result<Option<String>> {
    Ok(with_config(service, |config, _| {
        // SAFETY: the string is NUL-terminated inside the config buffer.
        unsafe { optional_string(config.lpBinaryPathName) }
    })?
    .flatten())
}

/// # Safety
/// `text` is null or a NUL-terminated UTF-16 string.
unsafe fn optional_string(text: PWSTR) -> Option<String> {
    if text.is_null() {
        return None;
    }
    // SAFETY: as the caller promises.
    unsafe { text.to_string() }.ok().filter(|t| !t.is_empty())
}

/// The strings of a `REG_MULTI_SZ`-style list (each NUL-terminated, an empty one
/// ends it), never reading at or past `end`.
///
/// # Safety
/// `list` is null or points into a buffer of UTF-16 units that ends at `end`.
unsafe fn multi_string(list: PWSTR, end: *const u16) -> Vec<String> {
    let mut strings = Vec::new();
    if list.is_null() {
        return strings;
    }
    let mut current = Vec::new();
    let mut p = list.0.cast_const();
    while p < end {
        // SAFETY: `p` is inside the buffer, below `end`.
        let unit = unsafe { p.read_unaligned() };
        if unit == 0 {
            if current.is_empty() {
                break;
            }
            strings.push(String::from_utf16_lossy(&current));
            current.clear();
        } else {
            current.push(unit);
        }
        // SAFETY: at most one past the last unit read, which is still `<= end`.
        p = unsafe { p.add(1) };
    }
    strings
}

/// Whether a service runs, as far as anyone may ask.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunState {
    Stopped,
    Starting,
    Running,
    Stopping,
}

fn run_state(state: SERVICE_STATUS_CURRENT_STATE) -> RunState {
    match state {
        SERVICE_RUNNING => RunState::Running,
        SERVICE_START_PENDING | SERVICE_CONTINUE_PENDING => RunState::Starting,
        SERVICE_STOP_PENDING | SERVICE_PAUSE_PENDING | SERVICE_PAUSED => RunState::Stopping,
        _ => RunState::Stopped,
    }
}

/// A service as the service control manager knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceInfo {
    pub state: RunState,
    /// Its command line, when this process may read it.
    pub command_line: Option<String>,
}

/// [`query`] for NIM's service, or for the one of a version from before its name
/// changed when only that is installed.
///
/// # Errors
///
/// When the service control manager cannot be opened or the service queried.
pub fn query_installed() -> Result<Option<ServiceInfo>> {
    match query(nim_core::SERVICE_NAME)? {
        None => query(nim_core::old_names::SERVICE),
        found => Ok(found),
    }
}

/// `name`'s state and command line; `None` when there is no such service. Needs no
/// administrator rights: by default every signed-in user may ask.
///
/// # Errors
///
/// When the service control manager cannot be opened or the service queried.
pub fn query(name: &str) -> Result<Option<ServiceInfo>> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    let service = match open_service(&manager, name, SERVICE_QUERY_STATUS) {
        Ok(service) => service,
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service.0, &mut status)? };
    let state = run_state(status.dwCurrentState);
    let command_line = open_service(&manager, name, SERVICE_QUERY_CONFIG)
        .ok()
        .and_then(|service| command_line(&service).ok().flatten());
    Ok(Some(ServiceInfo {
        state,
        command_line,
    }))
}

/// Restarts the service 5 seconds after each crash, and after it stops on its
/// own with an error (a non-crash failure, see `ServiceBody`); the failure count
/// resets daily.
fn restart_on_failure(service: &ScHandle) -> Result<()> {
    let mut actions = [SC_ACTION {
        Type: SC_ACTION_RESTART,
        Delay: 5_000,
    }; 3];
    let failure = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 24 * 60 * 60,
        lpRebootMsg: PWSTR::null(),
        lpCommand: PWSTR::null(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: `failure` and the actions it points to outlive the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS,
            Some((&failure as *const SERVICE_FAILURE_ACTIONSW).cast()),
        )?;
    }
    let flag = SERVICE_FAILURE_ACTIONS_FLAG {
        fFailureActionsOnNonCrashFailures: true.into(),
    };
    // SAFETY: `flag` outlives the call.
    unsafe {
        ChangeServiceConfig2W(
            service.0,
            SERVICE_CONFIG_FAILURE_ACTIONS_FLAG,
            Some((&flag as *const SERVICE_FAILURE_ACTIONS_FLAG).cast()),
        )
    }
}

/// Stops the service (waiting up to `timeout`) and deletes it. Succeeds if it
/// does not exist. A service that does not stop in time is not deleted.
///
/// # Errors
///
/// When the service cannot be stopped within `timeout` or deleted.
pub fn uninstall(name: &str, timeout: Duration) -> Result<()> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    let access = SERVICE_STOP | SERVICE_QUERY_STATUS | DELETE;
    let service = match open_service(&manager, name, access) {
        Ok(service) => service,
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => return Ok(()),
        Err(e) => return Err(e),
    };
    let mut status = SERVICE_STATUS::default();
    let deadline = Instant::now() + timeout;
    let mut asked = false;
    loop {
        unsafe { QueryServiceStatus(service.0, &mut status)? };
        if status.dwCurrentState == SERVICE_STOPPED {
            break;
        }
        // A service that is still starting takes no stop yet.
        if !asked && status.dwCurrentState != SERVICE_START_PENDING {
            match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } {
                Ok(()) => asked = true,
                Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => break,
                // It may be stopping by itself.
                Err(e) if e.code() == ERROR_SERVICE_CANNOT_ACCEPT_CTRL.to_hresult() => {}
                Err(e) => return Err(e),
            }
        }
        if Instant::now() >= deadline {
            return Err(Error::from(ERROR_TIMEOUT.to_hresult()));
        }
        sleep(Duration::from_millis(200));
    }
    unsafe { DeleteService(service.0) }
}

/// Stops the service and waits until it has. Returns whether it was running;
/// `false` if it does not exist.
///
/// # Errors
///
/// When it cannot be stopped in time.
pub fn stop(name: &str, timeout: Duration) -> Result<bool> {
    if !is_running(name) {
        return Ok(false);
    }
    stop_and_wait(&open_manager(SC_MANAGER_CONNECT)?, name, timeout)?;
    Ok(true)
}

/// Whether the service is running. `false` if it does not exist.
pub fn is_running(name: &str) -> bool {
    let Ok(manager) = open_manager(SC_MANAGER_CONNECT) else {
        return false;
    };
    let Ok(service) = open_service(&manager, name, SERVICE_QUERY_STATUS) else {
        return false;
    };
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service.0, &mut status) }.is_ok()
        && status.dwCurrentState == SERVICE_RUNNING
}

/// The process a running service is in; `None` if it is not running or cannot be
/// read.
pub fn process_id(name: &str) -> Option<u32> {
    let manager = open_manager(SC_MANAGER_CONNECT).ok()?;
    let service = open_service(&manager, name, SERVICE_QUERY_STATUS).ok()?;
    let mut buffer = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
    let mut needed = 0u32;
    unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            Some(&mut buffer),
            &mut needed,
        )
        .ok()?;
    }
    // The buffer is exactly one SERVICE_STATUS_PROCESS; read it without assuming
    // the byte array's alignment.
    let status = unsafe {
        buffer
            .as_ptr()
            .cast::<SERVICE_STATUS_PROCESS>()
            .read_unaligned()
    };
    (status.dwCurrentState == SERVICE_RUNNING && status.dwProcessId != 0)
        .then_some(status.dwProcessId)
}

/// Starts a service. Succeeds if it is already running.
///
/// # Errors
///
/// When the service does not exist or cannot be started.
pub fn start(name: &str) -> Result<()> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    let service = open_service(&manager, name, SERVICE_START)?;
    match unsafe { StartServiceW(service.0, None) } {
        Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Ok(()),
        other => other,
    }
}

/// Restarts a service. Running services that depend on it are stopped first and
/// started again afterwards. Each step waits up to `timeout`.
///
/// # Errors
///
/// When a service cannot be stopped or started within `timeout`.
pub fn restart_with_dependents(name: &str, timeout: Duration) -> Result<()> {
    restart_and_start(name, &[], timeout)
}

/// As [`restart_with_dependents`], but leaves `name` running when `keep` says so once
/// the services that depend on it have stopped, which can take a while: Windows may
/// have started it again meanwhile. Returns whether it was restarted.
///
/// # Errors
///
/// When a service cannot be stopped or started within `timeout`.
pub fn restart_unless(name: &str, timeout: Duration, keep: &dyn Fn() -> bool) -> Result<bool> {
    restart(name, &[], timeout, keep)
}

/// The running services that depend on `name`, in the order Windows stops them.
///
/// # Errors
///
/// When the service control manager cannot be opened or the service queried.
pub fn running_dependents(name: &str) -> Result<Vec<String>> {
    dependents_in(&open_manager(SC_MANAGER_CONNECT)?, name, SERVICE_ACTIVE)
}

/// As [`restart_with_dependents`], and also starts the dependents in `also`: those an
/// earlier restart that failed has stopped already.
///
/// # Errors
///
/// When a service cannot be stopped or started in time.
pub fn restart_and_start(name: &str, also: &[String], timeout: Duration) -> Result<()> {
    restart(name, also, timeout, &|| false).map(|_| ())
}

fn restart(
    name: &str,
    also: &[String],
    timeout: Duration,
    keep: &dyn Fn() -> bool,
) -> Result<bool> {
    let manager = open_manager(SC_MANAGER_CONNECT)?;
    // Windows lists dependents in the order they must be stopped.
    let mut dependents = dependents_in(&manager, name, SERVICE_ACTIVE)?;
    for dependent in &dependents {
        stop_and_wait(&manager, dependent, timeout)?;
    }
    for dependent in also {
        if !dependents.contains(dependent) {
            dependents.push(dependent.clone());
        }
    }
    let kept = keep();
    if !kept {
        stop_and_wait(&manager, name, timeout)?;
    }
    start_and_wait(&manager, name, timeout)?;
    let mut result = Ok(!kept);
    for dependent in dependents.iter().rev() {
        if let Err(e) = start_and_wait(&manager, dependent, timeout)
            && result.is_ok()
        {
            result = Err(e);
        }
    }
    result
}

/// The services that depend on `name` and are in `state` (`SERVICE_ACTIVE`,
/// `SERVICE_STATE_ALL`), in the order Windows stops them.
fn dependents_in(manager: &ScHandle, name: &str, state: ENUM_SERVICE_STATE) -> Result<Vec<String>> {
    let service = open_service(manager, name, SERVICE_ENUMERATE_DEPENDENTS)?;
    let (mut needed, mut count) = (0u32, 0u32);
    match unsafe { EnumDependentServicesW(service.0, state, None, 0, &mut needed, &mut count) } {
        Ok(()) => return Ok(Vec::new()),
        Err(e) if e.code() == ERROR_MORE_DATA.to_hresult() => {}
        Err(e) => return Err(e),
    }
    // u64 elements keep the buffer aligned for ENUM_SERVICE_STATUSW.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8)];
    unsafe {
        EnumDependentServicesW(
            service.0,
            state,
            Some(buffer.as_mut_ptr().cast::<ENUM_SERVICE_STATUSW>()),
            (buffer.len() * 8) as u32,
            &mut needed,
            &mut count,
        )?;
    }
    // The entries sit at the start of the buffer; their strings point into the rest of it.
    let entries = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<ENUM_SERVICE_STATUSW>(),
            count as usize,
        )
    };
    Ok(entries
        .iter()
        .filter_map(|entry| unsafe { entry.lpServiceName.to_string() }.ok())
        .collect())
}

fn wait_for(
    service: &ScHandle,
    name: &str,
    state: SERVICE_STATUS_CURRENT_STATE,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    let mut status = SERVICE_STATUS::default();
    loop {
        unsafe { QueryServiceStatus(service.0, &mut status)? };
        if status.dwCurrentState == state {
            return Ok(());
        }
        // It was starting, and ended: waiting longer brings nothing.
        if state == SERVICE_RUNNING && status.dwCurrentState == SERVICE_STOPPED {
            return Err(Error::new(
                ERROR_SERVICE_NOT_ACTIVE.to_hresult(),
                format!(
                    "{name} stopped while it was starting (exit code {})",
                    status.dwWin32ExitCode
                ),
            ));
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                ERROR_TIMEOUT.to_hresult(),
                format!("{name} did not reach state {} in time", state.0),
            ));
        }
        sleep(Duration::from_millis(250));
    }
}

fn stop_and_wait(manager: &ScHandle, name: &str, timeout: Duration) -> Result<()> {
    let service = open_service(manager, name, SERVICE_STOP | SERVICE_QUERY_STATUS)?;
    let mut status = SERVICE_STATUS::default();
    unsafe { QueryServiceStatus(service.0, &mut status)? };
    // One that is stopping already refuses to be told again.
    if status.dwCurrentState != SERVICE_STOP_PENDING {
        match unsafe { ControlService(service.0, SERVICE_CONTROL_STOP, &mut status) } {
            Ok(()) => {}
            Err(e) if e.code() == ERROR_SERVICE_NOT_ACTIVE.to_hresult() => return Ok(()),
            Err(e) => return Err(e),
        }
    }
    wait_for(&service, name, SERVICE_STOPPED, timeout)
}

fn start_and_wait(manager: &ScHandle, name: &str, timeout: Duration) -> Result<()> {
    let service = open_service(manager, name, SERVICE_START | SERVICE_QUERY_STATUS)?;
    match unsafe { StartServiceW(service.0, None) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => {}
        Err(e) => return Err(e),
    }
    wait_for(&service, name, SERVICE_RUNNING, timeout)
}

/// The service's work: returns when `stop` is set, or with `Err(code)` when it
/// cannot go on. It calls [`running`] once it has started; until then the
/// service shows as starting. The code is reported as the service-specific exit code, so
/// the Service Control Manager counts the stop a failure and applies the
/// restart actions (`restart_on_failure`).
pub type ServiceBody = fn(Arc<StopFlag>) -> std::result::Result<(), u32>;

static NAME: OnceLock<Vec<u16>> = OnceLock::new();
static BODY: OnceLock<ServiceBody> = OnceLock::new();
static STOP: OnceLock<Arc<StopFlag>> = OnceLock::new();
static STATUS: OnceLock<usize> = OnceLock::new();
static SESSION_CHANGES: OnceLock<Arc<Wake>> = OnceLock::new();

/// Notified whenever Windows reports a session change (sign-in, sign-out, connect,
/// disconnect, lock, unlock) to the running service.
pub fn session_changes() -> Arc<Wake> {
    SESSION_CHANGES.get_or_init(Arc::default).clone()
}

/// Hands the process to the service control manager. Returns when the service has stopped.
/// Fails if the process was not started by the service control manager.
///
/// # Errors
///
/// When the process was not started by the service control manager, or it refuses the
/// handler.
pub fn run(name: &str, body: ServiceBody) -> Result<()> {
    let name = NAME.get_or_init(|| wide(name));
    let _ = BODY.set(body);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: PWSTR(name.as_ptr() as *mut u16),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW::default(),
    ];
    unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) }
}

/// Counts up while a start or stop is pending, as the Service Control Manager
/// expects of a service that is making progress.
static CHECKPOINT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The state last reported. Reports are made under its lock, so the starting
/// reporter (`service_main`) never reports "starting" after "running".
static REPORTED: std::sync::Mutex<Option<SERVICE_STATUS_CURRENT_STATE>> =
    std::sync::Mutex::new(None);

/// What a running service accepts.
const RUNNING_ACCEPTS: u32 =
    SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE;

/// Tells the Service Control Manager the service has started: called by the
/// service body once it serves. Does nothing outside a service, or after a stop
/// was asked for.
pub fn running() {
    let reported = *REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    if reported == Some(SERVICE_START_PENDING) {
        report(SERVICE_RUNNING, RUNNING_ACCEPTS);
    }
}

fn report(state: SERVICE_STATUS_CURRENT_STATE, accepted: u32) {
    report_exit(state, accepted, None);
}

/// `report`, with the service-specific exit code of a failure.
fn report_exit(state: SERVICE_STATUS_CURRENT_STATE, accepted: u32, failure: Option<u32>) {
    let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
    report_locked(&mut reported, state, accepted, failure);
}

fn report_locked(
    reported: &mut Option<SERVICE_STATUS_CURRENT_STATE>,
    state: SERVICE_STATUS_CURRENT_STATE,
    accepted: u32,
    failure: Option<u32>,
) {
    use std::sync::atomic::Ordering;

    let Some(&handle) = STATUS.get() else {
        return;
    };
    *reported = Some(state);
    let pending = state != SERVICE_RUNNING && state != SERVICE_STOPPED;
    let checkpoint = if pending {
        CHECKPOINT.fetch_add(1, Ordering::Relaxed) + 1
    } else {
        CHECKPOINT.store(0, Ordering::Relaxed);
        0
    };
    let status = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: accepted,
        dwWin32ExitCode: if failure.is_some() {
            ERROR_SERVICE_SPECIFIC_ERROR.0
        } else {
            NO_ERROR.0
        },
        dwServiceSpecificExitCode: failure.unwrap_or(0),
        dwCheckPoint: checkpoint,
        dwWaitHint: if state == SERVICE_RUNNING || state == SERVICE_STOPPED {
            0
        } else {
            10_000
        },
    };
    unsafe {
        let _ = SetServiceStatus(SERVICE_STATUS_HANDLE(handle as *mut c_void), &status);
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
    let (Some(name), Some(body)) = (NAME.get(), BODY.get()) else {
        return;
    };
    let stop = STOP.get_or_init(|| Arc::new(StopFlag::default())).clone();
    let registered = unsafe {
        RegisterServiceCtrlHandlerExW(PCWSTR(name.as_ptr()), Some(control_handler), None)
    };
    let Ok(handle) = registered else {
        return;
    };
    let _ = STATUS.set(handle.0 as usize);
    report(SERVICE_START_PENDING, 0);
    // Until the body calls `running`: progress every few seconds, so a slow
    // start (a busy disk, many instances) is not taken for a hung one.
    let _ = std::thread::Builder::new()
        .name("start-pending".into())
        .spawn(|| {
            loop {
                sleep(START_PROGRESS_EVERY);
                let mut reported = REPORTED.lock().unwrap_or_else(|e| e.into_inner());
                if *reported != Some(SERVICE_START_PENDING) {
                    return;
                }
                report_locked(&mut reported, SERVICE_START_PENDING, 0, None);
            }
        });
    let failure = body(stop).err();
    report_exit(SERVICE_STOPPED, 0, failure);
}

/// How often a starting service reports progress; well under the wait hint.
const START_PROGRESS_EVERY: Duration = Duration::from_secs(2);

/// Writes `message` to the Application event log under `source`: for what the
/// service cannot log to its own file (no data folder, no log file). Without
/// a registered message file the viewer prefixes a note, then shows the text.
pub fn event_log(source: &str, message: &str, error: bool) {
    use windows::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_WARNING_TYPE, RegisterEventSourceW,
        ReportEventW,
    };
    let source = wide(source);
    let text = wide(message);
    // SAFETY: both strings are NUL-terminated and outlive the calls; the
    // handle is closed here.
    unsafe {
        let Ok(log) = RegisterEventSourceW(PCWSTR::null(), PCWSTR(source.as_ptr())) else {
            return;
        };
        let kind = if error {
            EVENTLOG_ERROR_TYPE
        } else {
            EVENTLOG_WARNING_TYPE
        };
        let _ = ReportEventW(
            log,
            kind,
            0,
            1,
            None,
            0,
            Some(&[PCWSTR(text.as_ptr())]),
            None,
        );
        let _ = DeregisterEventSource(log);
    }
}

unsafe extern "system" fn control_handler(
    control: u32,
    _event_type: u32,
    _event_data: *mut c_void,
    _context: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            if let Some(stop) = STOP.get() {
                stop.signal();
            }
            NO_ERROR.0
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            session_changes().notify();
            NO_ERROR.0
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR.0,
        _ => ERROR_CALL_NOT_IMPLEMENTED.0,
    }
}

/// The DLL a shared-process (`svchost.exe`) service loads, from its `Parameters`
/// key, with environment variables expanded. `None` when it has none or it cannot be
/// read.
pub fn service_dll(name: &str) -> Option<String> {
    crate::registry::read_string(
        &format!(r"SYSTEM\CurrentControlSet\Services\{name}\Parameters"),
        "ServiceDll",
    )
}

/// Why a service could not be inspected, or one part of it could not be read.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ScmError {
    #[error("there is no service named {0}")]
    NotFound(String),
    /// This process may not ask; the NIM service (LocalSystem) may.
    #[error("{call} was refused: access denied")]
    AccessDenied { call: &'static str },
    #[error("{call} failed: {source}")]
    Failed {
        call: &'static str,
        source: windows::core::Error,
    },
}

impl ScmError {
    fn from_call(call: &'static str) -> impl Fn(Error) -> Self {
        move |source| {
            if source.code() == ERROR_ACCESS_DENIED.to_hresult() {
                Self::AccessDenied { call }
            } else {
                Self::Failed { call, source }
            }
        }
    }
}

/// How a service starts (`dwStartType`, refined by the delayed-start flag).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartType {
    Boot,
    System,
    Automatic,
    /// Automatic, after the other automatic services ("Automatic (Delayed Start)").
    AutomaticDelayed,
    Manual,
    Disabled,
    Other(u32),
}

/// A service's stored configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceConfig {
    pub display_name: Option<String>,
    /// `SERVICE_WIN32_SHARE_PROCESS` (0x20) for services that run in `svchost.exe`.
    pub service_type: u32,
    pub start: StartType,
    /// `dwErrorControl`: what Windows does when the service fails to start.
    pub error_control: u32,
    /// The command line, such as `%SystemRoot%\System32\svchost.exe -k NetworkService`.
    pub binary_path: Option<String>,
    pub load_order_group: Option<String>,
    /// The account it runs as, such as `NT Authority\NetworkService`.
    pub account: Option<String>,
    /// Services it needs, and load-order groups prefixed with `+`.
    pub dependencies: Vec<String>,
}

/// A service's current state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceStatus {
    pub state: RunState,
    /// `dwCurrentState` as Windows gave it (1 stopped ... 7 paused).
    pub raw_state: u32,
    pub process_id: Option<u32>,
    /// `dwWin32ExitCode`; 1066 means see `service_exit_code`.
    pub win32_exit_code: u32,
    pub service_exit_code: u32,
}

/// Everything the service control manager says about one service. Each part is read
/// on its own, so one refused query does not hide the others.
#[derive(Debug, Clone)]
pub struct ServiceDetails {
    pub name: String,
    pub status: std::result::Result<ServiceStatus, ScmError>,
    pub config: std::result::Result<ServiceConfig, ScmError>,
    /// Installed services that depend on this one, running or not.
    pub dependents: std::result::Result<Vec<String>, ScmError>,
}

/// Reads `name`'s status, configuration and dependents, without changing anything.
/// A normal user may read most services; the NIM service may read all of them.
///
/// # Errors
///
/// [`ScmError::NotFound`] when no such service is installed, and an error when the
/// service control manager cannot be opened or the service cannot be opened even to
/// read its status. Parts that cannot be read are errors inside [`ServiceDetails`].
pub fn inspect(name: &str) -> std::result::Result<ServiceDetails, ScmError> {
    let manager =
        open_manager(SC_MANAGER_CONNECT).map_err(ScmError::from_call("OpenSCManagerW"))?;
    let status = match open_service(&manager, name, SERVICE_QUERY_STATUS) {
        Ok(service) => status_of(&service),
        Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => {
            return Err(ScmError::NotFound(name.to_string()));
        }
        Err(e) => Err(ScmError::from_call("OpenServiceW")(e)),
    };
    let config = open_service(&manager, name, SERVICE_QUERY_CONFIG)
        .map_err(ScmError::from_call("OpenServiceW"))
        .and_then(|service| config_of(&service));
    let dependents = dependents_in(&manager, name, SERVICE_STATE_ALL)
        .map_err(ScmError::from_call("EnumDependentServicesW"));
    Ok(ServiceDetails {
        name: name.to_string(),
        status,
        config,
        dependents,
    })
}

fn status_of(service: &ScHandle) -> std::result::Result<ServiceStatus, ScmError> {
    let mut buffer = [0u8; size_of::<SERVICE_STATUS_PROCESS>()];
    let mut needed = 0u32;
    // SAFETY: the buffer is exactly one SERVICE_STATUS_PROCESS long.
    unsafe {
        QueryServiceStatusEx(
            service.0,
            SC_STATUS_PROCESS_INFO,
            Some(&mut buffer),
            &mut needed,
        )
    }
    .map_err(ScmError::from_call("QueryServiceStatusEx"))?;
    // SAFETY: Windows filled the buffer with one SERVICE_STATUS_PROCESS; it is read
    // without assuming the byte array's alignment.
    let status = unsafe {
        buffer
            .as_ptr()
            .cast::<SERVICE_STATUS_PROCESS>()
            .read_unaligned()
    };
    Ok(ServiceStatus {
        state: run_state(status.dwCurrentState),
        raw_state: status.dwCurrentState.0,
        process_id: (status.dwProcessId != 0).then_some(status.dwProcessId),
        win32_exit_code: status.dwWin32ExitCode,
        service_exit_code: status.dwServiceSpecificExitCode,
    })
}

fn config_of(service: &ScHandle) -> std::result::Result<ServiceConfig, ScmError> {
    let config = with_config(service, |c, end| {
        // SAFETY: every string is NUL-terminated inside the config buffer, which
        // ends at `end`.
        unsafe {
            ServiceConfig {
                display_name: optional_string(c.lpDisplayName),
                service_type: c.dwServiceType.0,
                start: match c.dwStartType {
                    SERVICE_BOOT_START => StartType::Boot,
                    SERVICE_SYSTEM_START => StartType::System,
                    SERVICE_AUTO_START => StartType::Automatic,
                    SERVICE_DEMAND_START => StartType::Manual,
                    SERVICE_DISABLED => StartType::Disabled,
                    other => StartType::Other(other.0),
                },
                error_control: c.dwErrorControl.0,
                binary_path: optional_string(c.lpBinaryPathName),
                load_order_group: optional_string(c.lpLoadOrderGroup),
                account: optional_string(c.lpServiceStartName),
                dependencies: multi_string(c.lpDependencies, end),
            }
        }
    })
    .map_err(ScmError::from_call("QueryServiceConfigW"))?
    .ok_or(ScmError::Failed {
        call: "QueryServiceConfigW",
        source: Error::empty(),
    })?;
    if config.start == StartType::Automatic && delayed_start(service) == Some(true) {
        return Ok(ServiceConfig {
            start: StartType::AutomaticDelayed,
            ..config
        });
    }
    Ok(config)
}

/// The delayed-start flag; `None` when it cannot be read.
fn delayed_start(service: &ScHandle) -> Option<bool> {
    let mut buffer = [0u8; size_of::<SERVICE_DELAYED_AUTO_START_INFO>()];
    let mut needed = 0u32;
    // SAFETY: the buffer is exactly one SERVICE_DELAYED_AUTO_START_INFO long.
    unsafe {
        QueryServiceConfig2W(
            service.0,
            SERVICE_CONFIG_DELAYED_AUTO_START_INFO,
            Some(&mut buffer),
            &mut needed,
        )
    }
    .ok()?;
    // SAFETY: Windows filled the buffer with one SERVICE_DELAYED_AUTO_START_INFO.
    let info = unsafe {
        buffer
            .as_ptr()
            .cast::<SERVICE_DELAYED_AUTO_START_INFO>()
            .read_unaligned()
    };
    Some(info.fDelayedAutostart.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspects_the_remote_desktop_service() {
        let details = inspect("TermService").expect("TermService is installed");
        let status = details.status.expect("any user may read a status");
        let config = details
            .config
            .expect("any user may read TermService's configuration");
        assert!(
            config
                .binary_path
                .as_ref()
                .is_some_and(|p| p.to_ascii_lowercase().contains("svchost"))
        );
        assert!(!config.dependencies.is_empty(), "{config:?}");
        if status.state == RunState::Running {
            assert!(status.process_id.is_some());
        }
    }

    #[test]
    fn missing_service_is_not_found() {
        assert!(matches!(
            inspect("NimNoSuchService-7f3a"),
            Err(ScmError::NotFound(_))
        ));
    }
}
