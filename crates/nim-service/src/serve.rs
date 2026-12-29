//! The service itself, as the Service Control Manager runs it: logging, the
//! instances and their connections, the frozen-picture watch, and the pipe
//! the manager talks to, with its client check.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::dispatch::{Parts, dispatch};
use crate::history::Recorder;
use crate::instances::InstanceManager;
use crate::users::Users;
use nim_core::privacy::Scrubbed;
use nim_core::protocol::{
    Connection, PROTOCOL_VERSION, Request, Response, ServiceInfo, read_frame, write_message,
};
use nim_core::stop::StopFlag;
use nim_core::video::Graphics;
use nim_core::{PIPE_NAME, SERVICE_NAME, VERSION, security};
use nim_store::{ConfigStore, ServiceConfig};
use nim_win::pipe::{PipeServer, PipeStream};
use nim_win::{paths, pipe, scm};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::FilterExt as _;

type BoxError = Box<dyn std::error::Error>;

const HOST_CHECK_EVERY: Duration = Duration::from_secs(10 * 60);

pub(crate) fn config_path(dir: &Path) -> PathBuf {
    dir.join("service.toml")
}

/// `name` in the service's own folder, which must be the protected install
/// folder: the programs the service starts as SYSTEM or in instance sessions
/// (nexus-instance-manager-setup.exe, nexus-instance-manager-agent.exe) come only from there.
pub fn installed_program(name: &str) -> Result<PathBuf, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot find the service's folder: {e}"))?;
    let folder = exe.parent().ok_or("the service has no folder")?;
    let installed = paths::install_dir().map_err(|e| e.to_string())?;
    if !paths::same_folder(folder, &installed) {
        return Err(format!(
            "the service runs from {}, not from {}: install it again with `nexus-instance-manager-service install` \
             from an elevated prompt",
            folder.display(),
            installed.display()
        ));
    }
    Ok(folder.join(name))
}

/// The RDP client's graphics setting for `mode`; with `gpu_compose`, H.264 is
/// composed on the GPU where it can be.
fn rdp_graphics(mode: Graphics, pace_acks: bool, gpu_compose: bool) -> nim_rdp::Graphics {
    match mode {
        Graphics::Bitmaps => nim_rdp::Graphics::Bitmaps,
        Graphics::Pipeline => nim_rdp::Graphics::Pipeline {
            h264: None,
            gpu: None,
            pace_acks,
        },
        Graphics::H264 => nim_rdp::Graphics::Pipeline {
            pace_acks,
            h264: Some(Arc::new(|| {
                let decoder =
                    nim_win::video::MediaFoundationH264::on(crate::performance::decode_adapter())?;
                match decoder.not_on_gpu() {
                    None => info!(gpu = true, "H.264 decoder ready"),
                    Some(why) => warn!(
                        gpu = false,
                        "H.264 decoder ready, but on the CPU: the GPU's cannot be used: {why}"
                    ),
                }
                Ok(Box::new(decoder) as Box<dyn nim_core::video::VideoDecoder>)
            })),
            // Each instance's connection gets its own presenter (`InstanceManager`).
            gpu: gpu_compose.then(|| gpu_compositor(None)),
        },
    }
}

/// The GPU devices connections share, one per GPU (`shared_gpu_device`).
static GPU_HUB: std::sync::LazyLock<nim_win::gpu_video::GpuHub> =
    std::sync::LazyLock::new(Default::default);

/// `shared_gpu_device` in `service.toml`, set as the service starts.
static SHARE_GPU: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

/// Makes a GPU compositor for each connection, presenting to `presenter` if given.
/// Every connection on a GPU shares its device, unless `shared_gpu_device` is off.
pub(crate) fn gpu_compositor(
    presenter: Option<Arc<dyn nim_win::gpu_compose::Presenter>>,
) -> nim_core::video::CompositorFactory {
    Arc::new(move || {
        if let Some(presenter) = &presenter {
            presenter.connecting();
        }
        let adapter = crate::performance::decode_adapter();
        let gpu = if SHARE_GPU.load(std::sync::atomic::Ordering::Relaxed) {
            let (gpu, made) = GPU_HUB.get(adapter)?;
            if let Some(made) = made {
                info!("{made}");
            }
            gpu
        } else {
            Arc::new(nim_win::gpu_video::SharedGpu::new(adapter)?)
        };
        let mut compositor = nim_win::gpu_compose::GpuCompositor::on(gpu)?;
        if let Some(presenter) = &presenter {
            compositor = compositor.with_presenter(presenter.clone());
        }
        Ok(Box::new(compositor) as Box<dyn nim_core::video::SurfaceCompositor>)
    })
}

pub(crate) fn run() -> Result<(), BoxError> {
    scm::run(SERVICE_NAME, service_body).map_err(|e| {
        format!(
            "{e}\nThis command is used by Windows to start the service; use `nexus-instance-manager-service install`."
        )
    })?;
    Ok(())
}

/// Why the service stopped on its own, as its service-specific exit code: the
/// Service Control Manager then counts it a failure and restarts the service
/// (see `scm::install`), and the System event log shows the code.
mod exit {
    /// No data folder (`%ProgramData%\nexus-instance-manager`).
    pub const NO_DATA_FOLDER: u32 = 1;
    /// `service.toml` (and its backup) cannot be read.
    pub const SETTINGS: u32 = 2;
    /// Starting or serving failed; this run's service log says why.
    pub const SERVE: u32 = 3;
}

fn service_body(stop: Arc<StopFlag>) -> Result<(), u32> {
    let dir = match paths::service_data_dir() {
        Ok(dir) => dir,
        Err(e) => {
            scm::event_log(
                SERVICE_NAME,
                &format!(
                    "NIM cannot find its data folder (%ProgramData%\\nexus-instance-manager): {e}"
                ),
                true,
            );
            return Err(exit::NO_DATA_FOLDER);
        }
    };

    let store = Arc::new(ConfigStore::new(config_path(&dir)));
    let loaded = store.load_at_start();

    let level = loaded
        .as_ref()
        .map(|l| l.config.log_level.clone())
        .unwrap_or_else(|_| "info".into());

    let logs = dir.join("logs");
    let logging = init_logging(&logs, &level);
    log_panics();
    log_pc();

    if let Err(e) = &logging {
        scm::event_log(
            SERVICE_NAME,
            &format!("NIM cannot write its log in {}: {e}", logs.display()),
            false,
        );
    }

    let fatal = |message: String| {
        error!("{message}");
        if logging.is_err() {
            scm::event_log(SERVICE_NAME, &message, true);
        }
    };

    let loaded = match loaded {
        Ok(loaded) => loaded,
        Err(e) => {
            fatal(format!("cannot load settings: {e}"));
            return Err(exit::SETTINGS);
        }
    };

    if let Some(why) = &loaded.recovered_from {
        warn!(
            backup = %store.backup_path().display(),
            "service.toml recovered from backup: {why}"
        );
    }

    for key in &loaded.unknown {
        warn!(key = key.as_str(), "Unknown service.toml setting ignored");
    }

    serve(&stop, &loaded.config, &store, &dir).map_err(|e| {
        fatal(format!("service failed: {e}"));
        exit::SERVE
    })
}

/// However `serve` ends, early on an error included: stops its workers,
/// records the stop and disconnects every instance (without signing it out).
struct Stopping<'a> {
    stop: &'a StopFlag,
    recorder: &'a Recorder,
    instances: &'a InstanceManager,
}

impl Drop for Stopping<'_> {
    fn drop(&mut self) {
        self.stop.signal();
        info!("service stopping");
        self.recorder.service_stopping();
        self.instances.disconnect_all();
    }
}

/// Logs to a new file in `dir` each time the service starts,
/// `nim-service-YYYYMMDD-HHMMSS.log` (local time), kept to `LOG_FILES` files of
/// `LOG_FILE_BYTES`; the oldest runs' logs are removed past `LOG_RUNS` runs or
/// `LOG_RUNS_BYTES`. `Err` when the file cannot be created.
fn init_logging(dir: &Path, level: &str) -> std::io::Result<()> {
    use nim_core::rolling_log::{
        self, LOG_FILE_BYTES, LOG_FILES, LOG_RUNS, LOG_RUNS_BYTES, SERVICE_LOG_PREFIX,
    };
    let now = crate::history::now_ms();
    let local = now + nim_win::local_time::offset_ms(now).unwrap_or(0);
    let (file, _) = rolling_log::open_run(
        dir,
        SERVICE_LOG_PREFIX,
        &rolling_log::stamp(local),
        LOG_FILE_BYTES,
        LOG_FILES,
        LOG_RUNS,
        LOG_RUNS_BYTES,
    )?;
    use tracing_subscriber::prelude::*;

    let subscriber = tracing_subscriber::registry().with(log_layer(file, level));
    #[cfg(feature = "tracy")]
    let subscriber = subscriber.with(crate::profiling::layer());
    let _ = subscriber.try_init();
    Ok(())
}

/// What is logged, by the filter `level`, and how: with nothing private in it.
fn log_layer<S, W>(file: W, level: &str) -> impl tracing_subscriber::Layer<S>
where
    S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
    W: io::Write + Send + 'static,
{
    use tracing_subscriber::Layer as _;

    let level = nim_core::old_names::log_filter(level, env!("CARGO_CRATE_NAME"));
    let filter = EnvFilter::try_new(&level).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt::layer()
        .with_writer(Mutex::new(Scrubbed(file)))
        .with_ansi(false)
        .with_filter(filter.and(private_details()))
}

/// Keeps other people's crates at `info`, whatever `log_level` asks for: see
/// `nim_core::privacy::detail_allowed`.
fn private_details<S>() -> impl tracing_subscriber::layer::Filter<S> {
    tracing_subscriber::filter::filter_fn(|meta| {
        *meta.level() <= tracing::Level::INFO || nim_core::privacy::detail_allowed(meta.target())
    })
}

/// Writes panics to the log: a service has no console to print them to, and a
/// connection's is caught (`nim_rdp::supervisor`), leaving only that there was one.
fn log_panics() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = thread::current();
        error!(thread = thread.name().unwrap_or("unnamed"), "{info}");
        default(info);
    }));
}

/// Logs which Windows and GPUs this PC has, on a thread of its own: a graphics
/// driver that is slow to answer must not hold up the start.
fn log_pc() {
    let _ = thread::Builder::new().name("pc-summary".into()).spawn(|| {
        for line in nim_win::pc::summary() {
            info!("this PC: {line}");
        }
    });
}

/// Watches running instances' screens (see `crate::freeze`): probes silent ones,
/// leaves static ones alone, and reconnects or restarts only those that do not
/// answer, or whose DWM keeps crashing.
fn watch_frozen(stop: &StopFlag, instances: &InstanceManager) {
    use crate::freeze::{
        CHECK_EVERY, CRASH_WINDOW, FreezeWatch, HEALTH_EVERY, Verdict, broken, unhealthy,
    };
    let mut watch = FreezeWatch::default();
    let mut looked_at = std::time::Instant::now();
    // Instances left alone although they did not answer: the log says it once.
    let mut warned = std::collections::HashSet::new();
    while !stop.wait_timeout(CHECK_EVERY) {
        let seen = instances.activity();
        let now = std::time::Instant::now();
        for (name, verdict) in watch.check(now, &seen) {
            match verdict {
                Verdict::Probe(silent) => {
                    info!(
                        instance = name,
                        silent_s = silent.as_secs(),
                        "screen silent: asking for the whole screen again to see whether the \
                         session answers"
                    );
                    instances.request_refresh(&name);
                }
                Verdict::Static(silent) => {
                    let health = instances.health(&name);
                    info!(
                        instance = name,
                        silent_s = silent.as_secs(),
                        roblox = ?health.roblox,
                        "screen static: the session answered at once, its screen just is not \
                         changing; left alone"
                    );
                }
                Verdict::Unresponsive(silent) => {
                    let health = instances.health(&name);
                    let looked = format!("{health:?}");
                    let Some((cause, restart)) = unhealthy(&health) else {
                        if warned.insert(name.clone()) {
                            warn!(
                                instance = name,
                                silent_s = silent.as_secs(),
                                looked,
                                "no answer to a refresh, but the instance looks healthy: left \
                                 alone; the manager offers to restart it"
                            );
                        }
                        watch.leave(&name, silent);
                        continue;
                    };
                    let why = format!("no answer for {} s: {cause} ({looked})", silent.as_secs());
                    recover(&mut watch, instances, &name, now, &why, restart);
                }
                Verdict::CrashLoop(crashes) => {
                    let why = format!(
                        "the session's DWM crashed {crashes} times in {} min",
                        CRASH_WINDOW.as_secs() / 60
                    );
                    warn!(instance = name, "crash loop: {why}; restarting");
                    if let Err(e) = instances.restart(&name, &why) {
                        warn!(
                            instance = name,
                            "cannot restart the crash-looping instance: {e}"
                        );
                    }
                }
                Verdict::GivenUp => given_up(&name),
            }
        }
        // What an agent's messages would hide: a session that broke.
        if now.saturating_duration_since(looked_at) >= HEALTH_EVERY {
            looked_at = now;
            for (name, s) in seen.iter().filter(|(_, s)| s.connected) {
                let cause = broken(&instances.health(name));
                if watch.condition(now, name, s.updates, cause.is_some())
                    && let Some(cause) = cause
                {
                    recover(&mut watch, instances, name, now, &cause, true);
                }
            }
        }
        let unanswered = watch.unanswered();
        warned.retain(|name| unanswered.contains(name));
        instances.set_unanswered(unanswered);
    }
}

fn given_up(name: &str) {
    use crate::freeze::{RESTART_WINDOW, RESTARTS_AT_MOST};
    warn!(
        instance = name,
        "unhealthy again, after {RESTARTS_AT_MOST} reconnects or restarts in {} min: left as it is",
        RESTART_WINDOW.as_secs() / 60
    );
}

/// Restarts `name`, which is unhealthy, or gives it a new connection first, within
/// the watch's limits.
fn recover(
    watch: &mut crate::freeze::FreezeWatch,
    instances: &InstanceManager,
    name: &str,
    now: std::time::Instant,
    why: &str,
    restart: bool,
) {
    use crate::freeze::{Action, RESTART_WINDOW};
    match watch.act_on(now, name) {
        Action::Go => {}
        Action::GiveUp => return given_up(name),
        Action::Wait => return,
    }
    // A reconnect that did not help, or a broken session: sign it out.
    let restart = restart || watch.acted_within(name, now, RESTART_WINDOW);
    warn!(
        instance = name,
        "unhealthy: {why}; {}; Windows starts a session for it, which closes Roblox in every session on this PC",
        if restart {
            "restarting"
        } else {
            "reconnecting"
        }
    );
    let done = if restart {
        instances.restart(name, why)
    } else {
        instances.reconnect(name, why)
    };
    if let Err(e) = done {
        warn!(instance = name, "cannot recover the instance: {e}");
    }
}

fn serve(
    stop: &Arc<StopFlag>,
    config: &ServiceConfig,
    store: &Arc<ConfigStore>,
    dir: &Path,
) -> Result<(), BoxError> {
    SHARE_GPU.store(
        config.shared_gpu_device,
        std::sync::atomic::Ordering::Relaxed,
    );
    let recorder = Arc::new(Recorder::open(&dir.join("history.db")));
    recorder.service_started();
    let recovery = crate::recovery::Recovery::new(recorder.clone());
    let frames = Arc::new(crate::frames::Frames::new(&config.all_users()));
    nim_win::gpu_compose::set_full_present(config.full_present);
    if config.full_present {
        info!("full_present: pictures are copied whole into the manager's textures");
    }
    let roblox = Arc::new(
        crate::roblox::Roblox::open(dir, config.launchers.clone(), config.tuning.clone())
            .map_err(|e| e.to_string())?,
    );
    let instances = Arc::new(
        InstanceManager::open(
            dir,
            nim_rdp::default_link(),
            recorder.clone(),
            recovery.clone(),
            crate::instances::Wiring {
                frames: frames.clone(),
                inputs: Arc::new(crate::input::Inputs::default()),
                outputs: Arc::new(crate::output::Outputs::default()),
                graphics: rdp_graphics(config.graphics, config.pace_frame_acks, config.gpu_compose),
                roblox: roblox.clone(),
            },
        )
        .map_err(|e| e.to_string())?,
    );
    let _stopping = Stopping {
        stop,
        recorder: &recorder,
        instances: &instances,
    };
    // Before anything connects: a service that cannot serve its pipe connects
    // nothing.
    let mut server = PipeServer::new(PIPE_NAME, security::MANAGER_PIPE_SDDL)?;
    let users = Arc::new(Users::new(
        dir.to_owned(),
        store.clone(),
        frames.clone(),
        config,
    ));
    let clients = Arc::new(Clients {
        install_dir: paths::install_dir()?,
        trusted: config.trusted_clients.clone(),
    });
    crate::host::set_patch_on(config.rdp_patch);
    // Keep TermWrap in place, patching again if it was undone, or take it out if it is
    // turned off.
    // Before anything connects, so no instance loses its session to the restart.
    crate::host::ensure_rdp_patch(true, Some(&recorder));
    crate::host::fix_all(Some(&recorder));
    // Before the instances sign in: a session starts Widgets as it opens.
    if let Err(e) = crate::host_before::sync_widgets(dir, config.tuning.windows) {
        warn!("cannot change the Widgets setting: {e}");
    }
    if let Err(e) = crate::host::sync_console_autologon() {
        warn!("automatic logon: {e}");
    }
    // Before the instances connect, so their connections use the settings.
    let performance = Arc::new(crate::performance::Performance::new(
        store.clone(),
        config.performance,
        config.video.clone(),
    ));
    performance.correct();
    let updates = Arc::new(crate::update::Updates::open(
        dir,
        store.clone(),
        config.automatic_updates,
    ));
    let update_first = updates.due_at_start();
    // Ends with the service: a stop during resuming connects nothing more. An update
    // about to install would only disconnect them again.
    let _resuming = if update_first {
        None
    } else {
        instances.resume(stop.clone())
    };
    crate::watch::spawn(stop, &recorder, &recovery);
    {
        let stop = stop.clone();
        let instances = instances.clone();
        thread::Builder::new()
            .name("freeze-watch".into())
            .spawn(move || watch_frozen(&stop, &instances))?;
    }
    {
        let stop = stop.clone();
        let instances = instances.clone();
        let roblox = roblox.clone();
        thread::Builder::new()
            .name("roblox-setup".into())
            .spawn(move || crate::roblox::run(&stop, &instances, &roblox))?;
    }
    if config.capture_agent {
        let stop = stop.clone();
        let instances = instances.clone();
        let frames = frames.clone();
        thread::Builder::new()
            .name("capture-agents".into())
            .spawn(move || crate::agents::run(&stop, &instances, &frames))?;
    }
    {
        let stop = stop.clone();
        let performance = performance.clone();
        let host_recorder = recorder.clone();
        thread::spawn(move || {
            while !stop.wait_timeout(HOST_CHECK_EVERY) {
                crate::host::fix_all(Some(&host_recorder));
                // Connections pick a correction up when they next connect.
                performance.correct();
            }
        });
    }
    {
        // Fast path for the Remote Desktop patch: a reverted ServiceDll is
        // repaired at once, other undoings within seconds, not ten minutes.
        let stop = stop.clone();
        let heal_recorder = recorder.clone();
        thread::Builder::new()
            .name("rdp-patch-heal".into())
            .spawn(move || crate::host::heal_rdp_patch(&stop, Some(&heal_recorder)))?;
    }
    let info = Arc::new(ServiceInfo {
        protocol: PROTOCOL_VERSION,
        version: VERSION.into(),
        pid: std::process::id(),
    });
    {
        let stop = stop.clone();
        thread::spawn(move || {
            stop.wait();
            pipe::wake(PIPE_NAME);
        });
    }
    for program in &clients.trusted {
        warn!(program = %program.display(), "trusted_clients: answered from outside the install folder");
    }
    info!(version = VERSION, pipe = PIPE_NAME, "service started");
    // Only now: the pipe answers, the workers run.
    scm::running();
    // Its installer stops the service, which Windows allows only from here on.
    crate::update::spawn(&updates, stop, &instances, update_first)?;
    while !stop.is_set() {
        match server.accept() {
            Ok(stream) => {
                if stop.is_set() {
                    break;
                }
                let mut parts = Parts {
                    client_pid: stream.client_pid(),
                    client_user: String::new(),
                    users: users.clone(),
                    clients: clients.clone(),
                    info: info.clone(),
                    instances: instances.clone(),
                    recorder: recorder.clone(),
                    frames: frames.clone(),
                    performance: performance.clone(),
                    roblox: roblox.clone(),
                    config: store.clone(),
                    updates: updates.clone(),
                    dev_tools: config.dev_tools,
                };
                thread::spawn(move || {
                    // The pipe is closed after this, so a client is not kept waiting.
                    if handle(stream, &mut parts) {
                        parts.frames.hung_up(parts.client_pid);
                    }
                });
            }
            Err(e) => {
                error!("cannot accept a connection: {e}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
    crate::resources::close();
    Ok(())
}

/// How long a refused client has to send its first request and read the answer.
const REFUSED_CLIENT_WAIT: Duration = Duration::from_secs(5);

/// What [`crate::clients::allowed`] checks connections against.
pub(crate) struct Clients {
    install_dir: PathBuf,
    trusted: Vec<PathBuf>,
}

impl Clients {
    /// `Err` with the reason when `pid`'s program may not use the pipe.
    fn check(&self, pid: Option<u32>) -> Result<(), String> {
        let pid = pid.ok_or("the client's process is unknown")?;
        let image = nim_win::process::image_path(pid)
            .map_err(|e| format!("cannot read process {pid}'s program: {e}"))?;
        if crate::clients::allowed(&image, &self.install_dir, &self.trusted) {
            return Ok(());
        }
        Err(format!(
            "{}: {} is not in {}. Use the manager there, or install this build with \
             `nexus-instance-manager-service install` from an elevated prompt",
            nim_core::UNTRUSTED_CLIENT,
            image.display(),
            self.install_dir.display()
        ))
    }
}

/// Answers a connection until it ends; whether a manager said on it what it shows.
fn handle(mut stream: PipeStream, parts: &mut Parts) -> bool {
    let pid = parts.client_pid;
    // Told why without waiting for its request: an instance's program holds no
    // connection.
    if let Err(message) = parts.users.check_process(pid) {
        warn!(?pid, "refused a connection: {message}");
        let _ = write_message(&mut stream, &Response::Error { message });
        return false;
    }
    if let Err(message) = parts.clients.check(pid) {
        warn!(?pid, "refused a connection: {message}");
        // Answer the first request, so the client can say why, then hang up;
        // a client that sends nothing does not keep the instance.
        let deadline = stream.deadline(REFUSED_CLIENT_WAIT);
        if read_frame(&mut stream).is_ok() {
            let _ = write_message(&mut stream, &Response::Error { message });
        }
        drop(deadline);
        return false;
    }
    let mut connection = Connection::default();
    let mut admitted = false;
    let mut viewer = false;
    loop {
        let frame = match read_frame(&mut stream) {
            Ok(frame) => frame,
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => {
                warn!(?pid, "unreadable message: {e}");
                break;
            }
        };
        // Windows tells who sent it only once something was read.
        if !admitted {
            match parts.users.admit(&stream) {
                Ok(user) => parts.client_user = user,
                Err(message) => {
                    warn!(?pid, "refused a connection: {message}");
                    let _ = write_message(&mut stream, &Response::Error { message });
                    break;
                }
            }
            admitted = true;
        }
        // A request this version does not know is answered, not dropped: the
        // frame was read whole, so the connection is still in step.
        let request: Request = match serde_json::from_slice(&frame) {
            Ok(request) => request,
            Err(e) => {
                warn!(
                    ?pid,
                    "unreadable request: {}",
                    nim_core::privacy::json_error(&e)
                );
                let reply = connection.unreadable(&e);
                if write_message(&mut stream, &reply.response).is_err() || reply.close {
                    break;
                }
                continue;
            }
        };
        if let Request::Hello { protocol, client } = &request {
            info!(?pid, protocol, client = client.as_str(), "client connected");
        }
        viewer |= matches!(request, Request::SetView { .. });
        let (response, close) = match connection.gate(&request, &parts.info) {
            Some(reply) => (reply.response, reply.close),
            None => (dispatch(&request, parts), false),
        };
        if let Err(e) = write_message(&mut stream, &response) {
            warn!(?pid, "cannot reply: {e}");
            break;
        }
        if close {
            break;
        }
    }
    viewer
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    /// A log file in memory.
    #[derive(Clone, Default)]
    struct Memory(Arc<Mutex<Vec<u8>>>);

    impl io::Write for Memory {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What `log` leaves in the service's log at `level`.
    fn logged(level: &str, log: impl FnOnce()) -> String {
        let memory = Memory::default();
        let subscriber = tracing_subscriber::registry().with(log_layer(memory.clone(), level));
        tracing::subscriber::with_default(subscriber, log);
        let bytes = memory.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn a_secret_that_is_logged_does_not_reach_the_log() {
        let text = logged("info", || {
            let cookie = format!("{}|_F00D", nim_core::roblox::COOKIE_MARK);
            warn!(instance = "a", password = "hunter2 F00D", "x {cookie}");
            info!("roblox://placeId=1&linkCode=F00D");
        });
        assert!(text.contains("instance=\"a\""), "{text}");
        assert!(
            !text.contains("F00D") && !text.contains("hunter2"),
            "{text}"
        );
        assert_eq!(text.lines().count(), 2, "{text}");
    }

    #[test]
    fn no_level_lets_other_crates_log_their_details() {
        for level in ["trace", "info,sspi=trace,ironrdp_connector=debug"] {
            let text = logged(level, || {
                tracing::debug!(target: "ironrdp_connector::connection", "F00D");
                tracing::trace!(target: "sspi::ntlm", "F00D");
                info!(target: "sspi::ntlm", "kept");
            });
            assert!(!text.contains("F00D"), "{level}: {text}");
            assert!(text.contains("kept"), "{level}: {text}");
        }
        let ours = logged("trace", || {
            tracing::debug!(target: "nim_rdp::supervisor", "ours");
        });
        assert!(ours.contains("ours"), "{ours}");
    }

    /// The only test here that sets the process's panic hook.
    #[test]
    fn a_panic_is_logged_with_its_message_and_place() {
        let text = logged("info", || {
            log_panics();
            let _ = std::panic::catch_unwind(|| panic!("the decoder broke"));
            let _ = std::panic::take_hook();
        });
        assert!(text.contains("ERROR"), "{text}");
        assert!(text.contains("the decoder broke"), "{text}");
        assert!(text.contains("serve.rs:"), "{text}");
    }
}
