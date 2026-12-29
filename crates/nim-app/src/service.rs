//! The manager's link to `nexus-instance-manager-service`.

use nim_core::history::{Event, Report};
use nim_core::host::{HostCheck, RdpPatchInfo};
use nim_core::performance::{PerformanceSettings, PerformanceState, VideoDevices};
use nim_core::protocol::{InstanceStatus, ServiceInfo};

pub struct Snapshot {
    pub info: ServiceInfo,
    pub instances: Vec<InstanceStatus>,
    /// The host checks, when they were asked for (`snapshot`'s `with_checks`).
    pub checks: Option<Vec<HostCheck>>,
    /// NIM's Remote Desktop patch (TermWrap) as the host shows it, with the
    /// checks.
    pub rdp_patch: Option<RdpPatchInfo>,
    /// The Windows settings the service keeps; `None` if it could not say.
    pub performance: Option<PerformanceState>,
    /// What it knows about new versions; `None` if it could not say.
    pub update: Option<nim_core::update::UpdateStatus>,
}

pub struct HistoryView {
    pub report: Report,
    /// Newest first.
    pub events: Vec<Event>,
}

#[cfg(windows)]
mod imp {
    use std::time::Duration;

    use nim_core::protocol::{LinkStats, Request, Response};
    use nim_win::client::{Client, ClientError};
    use nim_win::gpu_import::OwnedGpuScreen;

    use super::{HistoryView, PerformanceSettings, PerformanceState, Snapshot, VideoDevices};

    /// The manager shows the last day.
    const HISTORY_HOURS: u32 = 24;
    const RECENT_EVENTS: u32 = 100;
    /// How long a question waits for its answer before the manager says the
    /// service is not answering (and lets it be asked again).
    const READ_WITHIN: Duration = Duration::from_secs(20);
    /// How long a change may take: adding or removing an instance makes or
    /// deletes a Windows account and its profile.
    const CHANGE_WITHIN: Duration = Duration::from_secs(300);

    /// How long the diagnostic report may take: it reads and checks the
    /// signatures of Windows' Remote Desktop files.
    const DIAGNOSE_WITHIN: Duration = Duration::from_secs(60);

    const UNEXPECTED: &str = "unexpected reply from the NIM service";

    fn connect() -> Result<Client, String> {
        Client::connect("nim-app").map_err(describe)
    }

    /// What the person is told. A refusal is the service's own words; a
    /// version mismatch is caught when connecting, so nothing here blames an
    /// older service.
    fn describe(error: ClientError) -> String {
        match error {
            ClientError::Refused(message) => message,
            other => other.to_string(),
        }
    }

    /// `request` on `client`, its reply picked out by `pick` (`None`: not the
    /// reply expected), waiting at most `within`.
    fn expect<T>(
        client: &mut Client,
        request: &Request,
        within: Duration,
        pick: impl FnOnce(Response) -> Option<T>,
    ) -> Result<T, String> {
        let response = client.call_within(request, within).map_err(describe)?;
        pick(response).ok_or_else(|| UNEXPECTED.to_string())
    }

    /// `expect` on a connection of its own.
    fn call_expect<T>(
        request: &Request,
        within: Duration,
        pick: impl FnOnce(Response) -> Option<T>,
    ) -> Result<T, String> {
        expect(&mut connect()?, request, within, pick)
    }

    /// Tells the service what is shown (`view`, a `Request::SetView`). The view
    /// worker's own connection (`crate::view_sender`) calls it.
    pub fn send_view(client: &mut Option<Client>, view: &Request) -> Result<(), String> {
        if client.is_none() {
            *client = Some(connect()?);
        }
        let connected = client.as_mut().ok_or("not connected")?;
        let sent = expect(connected, view, READ_WITHIN, |r| {
            matches!(r, Response::Done { .. }).then_some(())
        });
        if sent.is_err() {
            // A connection that failed once is not used again.
            *client = None;
        }
        sent
    }

    /// The service's state: its instances, settings and, `with_checks`, the host
    /// checks (which make the service look the host over, so they are asked for
    /// less often).
    pub fn snapshot(with_checks: bool) -> Result<Snapshot, String> {
        let mut client = connect()?;
        let instances = expect(
            &mut client,
            &Request::ListInstances,
            READ_WITHIN,
            |r| match r {
                Response::Instances { instances } => Some(instances),
                _ => None,
            },
        )?;
        let (checks, rdp_patch) = if with_checks {
            let (checks, rdp_patch) =
                expect(&mut client, &Request::CheckHost, READ_WITHIN, |r| match r {
                    Response::HostChecks { checks, rdp_patch } => Some((checks, rdp_patch)),
                    _ => None,
                })?;
            (Some(checks), Some(rdp_patch))
        } else {
            (None, None)
        };
        let performance = expect(
            &mut client,
            &Request::Performance,
            READ_WITHIN,
            |r| match r {
                Response::Performance(state) => Some(state),
                _ => None,
            },
        )
        .inspect_err(|e| tracing::warn!("cannot read the performance settings: {e}"))
        .ok();
        let update = expect(
            &mut client,
            &Request::UpdateStatus,
            READ_WITHIN,
            |r| match r {
                Response::UpdateStatus(status) => Some(status),
                _ => None,
            },
        )
        .inspect_err(|e| tracing::warn!("cannot read the update status: {e}"))
        .ok();
        Ok(Snapshot {
            info: client.info.clone(),
            instances,
            checks,
            rdp_patch,
            performance,
            update,
        })
    }

    /// Chooses the GPU that decodes; running instances reconnect
    /// when the decoding GPU changes.
    pub fn set_video_devices(devices: VideoDevices) -> Result<PerformanceState, String> {
        let request = Request::SetVideoDevices {
            devices: devices.clone(),
        };
        let state = call_expect(&request, CHANGE_WITHIN, |r| match r {
            Response::Performance(state) => Some(state),
            _ => None,
        })?;
        tracing::info!(?devices, "video devices changed");
        Ok(state)
    }

    /// Changes the Windows settings the service keeps; running instances
    /// reconnect to use them.
    pub fn set_performance(settings: PerformanceSettings) -> Result<PerformanceState, String> {
        let state = call_expect(
            &Request::SetPerformance { settings },
            CHANGE_WITHIN,
            |r| match r {
                Response::Performance(state) => Some(state),
                _ => None,
            },
        )?;
        tracing::info!(?settings, "performance settings changed");
        Ok(state)
    }

    /// The service's report on this PC's Remote Desktop host, for the exported
    /// diagnostics.
    pub fn diagnose() -> Result<nim_core::diagnostics::DiagnosticReport, String> {
        call_expect(&Request::Diagnose, DIAGNOSE_WITHIN, |r| match r {
            Response::Diagnostics(report) => Some(*report),
            _ => None,
        })
    }

    pub fn history() -> Result<HistoryView, String> {
        let mut client = connect()?;
        let report = expect(
            &mut client,
            &Request::Report {
                hours: HISTORY_HOURS,
            },
            READ_WITHIN,
            |r| match r {
                Response::Report(report) => Some(report),
                _ => None,
            },
        )?;
        let events = expect(
            &mut client,
            &Request::Events {
                limit: RECENT_EVENTS,
            },
            READ_WITHIN,
            |r| match r {
                Response::Events { events } => Some(events),
                _ => None,
            },
        )?;
        Ok(HistoryView { report, events })
    }

    /// What `name`'s connection has received and decoded, for the overlay.
    pub fn link_stats(name: String) -> Result<LinkStats, String> {
        call_expect(&Request::LinkStats { name }, READ_WITHIN, |r| match r {
            Response::LinkStats(stats) => Some(stats),
            _ => None,
        })
    }

    /// Asks for `name`'s screen textures, to draw it from the GPU.
    /// Owned at once: the handles close if the reply is never opened.
    pub fn open_gpu_screen(name: String) -> Result<OwnedGpuScreen, String> {
        call_expect(&Request::OpenGpuScreen { name }, READ_WITHIN, |r| match r {
            Response::GpuScreen(screen) => Some(OwnedGpuScreen::new(screen)),
            _ => None,
        })
    }

    /// Tells the service that `name`'s textures `generation` are open here: it
    /// presents into them, and the frame bus stops.
    pub fn draw_gpu_screen(name: String, generation: u32) -> Result<(), String> {
        call_expect(
            &Request::DrawGpuScreen { name, generation },
            READ_WITHIN,
            |r| matches!(r, Response::Done { .. }).then_some(()),
        )
    }

    /// A Roblox session of its own for a browser signed in as `name`'s account.
    pub fn browser_sign_in(
        name: String,
    ) -> Result<(nim_core::roblox::Secret, nim_core::roblox::RobloxUser), String> {
        call_expect(
            &Request::BrowserSignIn { name },
            CHANGE_WITHIN,
            |r| match r {
                Response::BrowserSignIn { cookie, user } => Some((cookie, user)),
                _ => None,
            },
        )
    }

    /// The password of `name`'s Windows account.
    pub fn instance_password(name: String) -> Result<nim_core::roblox::Secret, String> {
        call_expect(
            &Request::InstancePassword { name },
            READ_WITHIN,
            |r| match r {
                Response::InstancePassword { password } => Some(password),
                _ => None,
            },
        )
    }

    /// The launchers and saved Roblox accounts the Add instance window offers.
    pub fn roblox_options() -> Result<nim_core::roblox::RobloxOptions, String> {
        call_expect(&Request::RobloxOptions, READ_WITHIN, |r| match r {
            Response::RobloxOptions(options) => Some(options),
            _ => None,
        })
    }

    /// What NIM and everything it runs uses now, for the Resources window.
    pub fn resources() -> Result<nim_core::resources::ResourceSnapshot, String> {
        call_expect(&Request::Resources, READ_WITHIN, |r| match r {
            Response::Resources(snapshot) => Some(snapshot),
            _ => None,
        })
        .map_err(|e| format!("cannot read resource use: {e}"))
    }

    /// Sends a change. Only its kind is logged: requests can carry a private
    /// server's link, a password or a name the user typed.
    pub fn change(request: Request) -> Result<Option<String>, String> {
        let result = call_expect(&request, CHANGE_WITHIN, |r| match r {
            Response::Done { warning } => Some(warning),
            _ => None,
        });
        match &result {
            Ok(_) => tracing::info!(request = request.kind(), "done"),
            Err(e) => tracing::warn!(request = request.kind(), "failed: {e}"),
        }
        result
    }
}

#[cfg(not(windows))]
mod imp {
    use nim_core::protocol::{LinkStats, Request};
    use nim_win::gpu_import::OwnedGpuScreen;

    use super::{HistoryView, PerformanceSettings, PerformanceState, Snapshot, VideoDevices};

    pub fn open_gpu_screen(_name: String) -> Result<OwnedGpuScreen, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn draw_gpu_screen(_name: String, _generation: u32) -> Result<(), String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn set_performance(_settings: PerformanceSettings) -> Result<PerformanceState, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn set_video_devices(_devices: VideoDevices) -> Result<PerformanceState, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn snapshot(_with_checks: bool) -> Result<Snapshot, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn diagnose() -> Result<nim_core::diagnostics::DiagnosticReport, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn history() -> Result<HistoryView, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn change(_request: Request) -> Result<Option<String>, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn roblox_options() -> Result<nim_core::roblox::RobloxOptions, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn browser_sign_in(
        _name: String,
    ) -> Result<(nim_core::roblox::Secret, nim_core::roblox::RobloxUser), String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn instance_password(_name: String) -> Result<nim_core::roblox::Secret, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn link_stats(_name: String) -> Result<LinkStats, String> {
        Err("NIM runs on Windows only".into())
    }

    pub fn resources() -> Result<nim_core::resources::ResourceSnapshot, String> {
        Err("NIM runs on Windows only".into())
    }
}

#[cfg(windows)]
pub use imp::send_view;
pub use imp::{
    browser_sign_in, change, diagnose, draw_gpu_screen, history, instance_password, link_stats,
    open_gpu_screen, resources, roblox_options, set_performance, set_video_devices, snapshot,
};

/// Held for the life of the manager.
#[cfg(windows)]
pub struct Guard(#[allow(dead_code)] Option<nim_win::single_instance::InstanceLock>);

#[cfg(not(windows))]
pub struct Guard;

/// Keeps the manager to one process per session. A second launch brings the
/// running window to the front and gets `None`.
#[cfg(windows)]
pub fn single_instance(lock: &str, title: &str) -> Option<Guard> {
    match nim_win::single_instance::acquire(lock) {
        Ok(Some(lock)) => Some(Guard(Some(lock))),
        Ok(None) => {
            tracing::info!("manager already running; focusing it");
            nim_win::single_instance::focus_window(title);
            None
        }
        Err(e) => {
            tracing::warn!("cannot check for another manager, starting anyway: {e}");
            Some(Guard(None))
        }
    }
}

/// The installed service in `folder`, under its name from before the programs were
/// renamed if only that is there.
#[cfg(windows)]
fn installed_service(folder: &std::path::Path) -> std::path::PathBuf {
    use nim_win::paths::{INSTALLED_PROGRAMS, renamed_program};
    renamed_program(
        folder,
        INSTALLED_PROGRAMS[0],
        nim_core::old_names::PROGRAMS[0],
    )
}

/// Where NIM is installed: a version from before its folders were renamed is
/// still in the old one.
#[cfg(windows)]
fn installed_folder() -> Option<std::path::PathBuf> {
    use nim_win::paths;
    let folder = paths::install_dir().ok()?;
    let old = paths::old_install_dir().ok()?;
    Some(
        if !installed_service(&folder).is_file() && installed_service(&old).is_file() {
            old
        } else {
            folder
        },
    )
}

/// The installed manager (`%ProgramFiles%\nexus-instance-manager\nexus-instance-manager.exe`), when this copy is
/// another one and the service refuses it (it answers only its installed
/// programs, unless `trusted_clients` lists this one); `refusal` is the
/// service's answer, when one is at hand, else the service is asked.
#[cfg(windows)]
pub fn installed_manager_instead(refusal: Option<&str>) -> Option<std::path::PathBuf> {
    let folder = installed_folder()?;
    let installed = nim_win::paths::renamed_program(
        &folder,
        nim_win::paths::MANAGER_EXE,
        nim_core::old_names::MANAGER_EXE,
    );
    let this = std::env::current_exe().ok()?;
    if this
        .parent()
        .is_some_and(|p| nim_win::paths::same_folder(p, &folder))
        || !installed.is_file()
        || is_update_copy()
    {
        return None;
    }
    let refused = match refusal {
        Some(message) => message.contains(nim_core::UNTRUSTED_CLIENT),
        None => matches!(
            nim_win::client::Client::connect("nim-app probe"),
            Err(nim_win::client::ClientError::Refused(message))
                if message.contains(nim_core::UNTRUSTED_CLIENT)
        ),
    };
    refused.then_some(installed)
}

#[cfg(not(windows))]
pub fn installed_manager_instead(_refusal: Option<&str>) -> Option<std::path::PathBuf> {
    None
}

/// Whether this copy is an unzipped update: its folder holds an
/// `nexus-instance-manager-service.exe` other than the installed one (another size or time),
/// and the installed version is not newer. NIM updates itself, so an old unzipped
/// copy must not offer to put its own version back.
/// Such a copy keeps its own manager open so the setup wizard can install it
/// ("Use this copy"), instead of handing over to the installed manager.
#[cfg(windows)]
pub fn is_update_copy() -> bool {
    let Some(folder) = installed_folder() else {
        return false;
    };
    let Some(here) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(std::path::Path::to_path_buf))
    else {
        return false;
    };
    if nim_win::paths::same_folder(&here, &folder) {
        return false;
    }
    // Under the entry the installer and `nexus-instance-manager-service install` write.
    let version = nim_win::registry::read_string(nim_core::INSTALLED_APP_KEY, "DisplayVersion");
    if version.is_some_and(|v| nim_core::update::is_newer(&v, nim_core::VERSION)) {
        return false;
    }
    let sibling = here.join(nim_win::paths::INSTALLED_PROGRAMS[0]);
    let installed = installed_service(&folder);
    let (Ok(sibling), Ok(installed)) = (std::fs::metadata(&sibling), std::fs::metadata(&installed))
    else {
        return false;
    };
    !(sibling.len() == installed.len() && sibling.modified().ok() == installed.modified().ok())
}

#[cfg(not(windows))]
pub fn is_update_copy() -> bool {
    false
}

#[cfg(not(windows))]
pub fn single_instance(_lock: &str, _title: &str) -> Option<Guard> {
    Some(Guard)
}

/// For a manager started by the one before it: waits up to `wait` for that one to
/// exit and release the lock, then falls back to `single_instance`.
#[cfg(windows)]
pub fn single_instance_after_relaunch(
    lock: &str,
    title: &str,
    wait: std::time::Duration,
) -> Option<Guard> {
    let deadline = std::time::Instant::now() + wait;
    while std::time::Instant::now() < deadline {
        match nim_win::single_instance::acquire(lock) {
            Ok(Some(lock)) => {
                tracing::info!("relaunched manager took over");
                return Some(Guard(Some(lock)));
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    tracing::warn!("the previous manager did not exit in time");
    single_instance(lock, title)
}

#[cfg(not(windows))]
pub fn single_instance_after_relaunch(
    lock: &str,
    title: &str,
    _wait: std::time::Duration,
) -> Option<Guard> {
    single_instance(lock, title)
}

#[cfg(windows)]
static LOG_FILTER: std::sync::OnceLock<
    tracing_subscriber::reload::Handle<tracing_subscriber::EnvFilter, tracing_subscriber::Registry>,
> = std::sync::OnceLock::new();

/// Sets what the manager records in its log, as a `tracing` filter such as
/// `info` or `info,nim=debug`. Not kept: the next start records `info` again.
#[cfg(windows)]
pub fn set_log_filter(filter: &str) -> Result<(), String> {
    let handle = LOG_FILTER.get().ok_or("the manager's log is not open")?;
    let filter = tracing_subscriber::EnvFilter::try_new(filter).map_err(|e| e.to_string())?;
    handle.reload(filter).map_err(|e| e.to_string())
}

#[cfg(not(windows))]
pub fn set_log_filter(_filter: &str) -> Result<(), String> {
    Err("the manager's log is only kept on Windows".into())
}

/// Logs to `%LOCALAPPDATA%\nexus-instance-manager\logs\nim-manager-YYYYMMDD-HHMMSS.log`: a new
/// file each time the manager starts (`fresh`); its browser windows and a
/// relaunch add to the newest instead.
#[cfg(windows)]
pub fn init_logging(fresh: bool) {
    let Ok(dir) = nim_win::paths::user_data_dir().map(|d| d.join("logs")) else {
        return;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    use nim_core::rolling_log::{
        self, LOG_FILE_BYTES, LOG_FILES, LOG_RUNS, LOG_RUNS_BYTES, MANAGER_LOG_PREFIX,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let local = now + nim_win::local_time::offset_ms(now).unwrap_or(0);
    let open = if fresh {
        rolling_log::open_run
    } else {
        rolling_log::join_run
    };
    let Ok((file, _)) = open(
        &dir,
        MANAGER_LOG_PREFIX,
        &rolling_log::stamp(local),
        LOG_FILE_BYTES,
        LOG_FILES,
        LOG_RUNS,
        LOG_RUNS_BYTES,
    ) else {
        return;
    };
    use nim_core::privacy::Scrubbed;
    use tracing_subscriber::filter::FilterExt as _;
    use tracing_subscriber::prelude::*;

    // Behind a reload handle, so the event viewer can record more detail on request.
    let (filter, handle) =
        tracing_subscriber::reload::Layer::new(tracing_subscriber::EnvFilter::new("info"));
    let _ = LOG_FILTER.set(handle);
    let private_details = tracing_subscriber::filter::filter_fn(|meta| {
        *meta.level() <= tracing::Level::INFO || nim_core::privacy::detail_allowed(meta.target())
    });
    let log = tracing_subscriber::fmt::layer()
        .with_writer(std::sync::Mutex::new(Scrubbed(file)))
        .with_ansi(false)
        .with_filter(filter.and(private_details));
    let subscriber = tracing_subscriber::registry().with(log);
    #[cfg(feature = "tracy")]
    let subscriber = subscriber.with(crate::profiling::layer());
    let _ = subscriber.try_init();
}

#[cfg(not(windows))]
pub fn init_logging(_fresh: bool) {}
