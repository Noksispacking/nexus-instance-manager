//! The setup wizard, a window over the blurred manager with the Nexus logo and its
//! steps down the side: from a fresh copy of NIM to instances with Roblox signed in. It checks the PC, installs the service (one UAC prompt),
//! shows what the service fixed in Windows, then plans several instances at once,
//! asks which Windows passwords they get (generated ones unless the person chooses
//! their own) and signs each into its own Roblox account on Roblox's page, one after
//! another, creating each as soon as its sign-in is in.
//!
//! The manager opens it by itself when the service is not installed, and the first
//! time it finds no instances. Closed part way, it goes on behind (`Wizard::behind`).

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, RichText};
use nim_core::SERVICE_NAME;
use nim_core::host::{CheckLevel, HostCheck};
use nim_core::instance::{MAX_NAME_LEN, PASSWORD_POLICY, validate_name};
use nim_core::protocol::{InstanceStatus, LinkStatus, NewRoblox, Request, ServiceInfo};
use nim_core::roblox::{REFUSED, RobloxOptions, Secret, SetupState, SignIn};
use nim_core::view::NEW_INSTANCE_RESOLUTION;
use nim_win::pc::PcFacts;
use nim_win::scm::{self, RunState};

use crate::backdrop::Backdrop;
use crate::kit::{self, Icon, Kind, Tone};
use crate::login::{self, Login};
use crate::passwords;
use crate::resolution::Picker;
use crate::{Pending, spawn};
use crate::{logo, theme};

/// The window's size, in points, where the manager has room for it.
const SIZE: egui::Vec2 = egui::vec2(980.0, 690.0);
/// What stays free around it.
const AROUND: f32 = 24.0;
/// The same while the instances are made: Roblox's sign-in page gets all the room.
const AROUND_MAKING: f32 = 12.0;
/// The side panel, and in a window too narrow for that.
const RAIL: f32 = 216.0;
const RAIL_NARROW: f32 = 172.0;
/// One step in the side panel.
const STEP_ROW: f32 = 34.0;
/// How long it takes to fade in, in seconds.
const FADE_IN: f32 = 0.16;
/// Back and the next action, under the page.
const FOOTER: f32 = 50.0;
/// How often the service's state is read while the Service step is shown.
const PROBE_EVERY: Duration = Duration::from_secs(2);
/// How long a service that runs may take to answer before the step says so.
const CONNECT_GRACE: Duration = Duration::from_secs(15);
/// Repaints while signing in, to look for the sign-in.
const LOOK_EVERY: Duration = Duration::from_millis(400);
/// Sign-ins Roblox refuses that are taken from the page again before the error
/// is shown (as in the Add instance window).
const REFUSALS_AT_MOST: u32 = 3;
/// The most instances planned in one go; more can be added by running it again.
const MOST_AT_ONCE: usize = 30;
const DEFAULT_PREFIX: &str = "roblox";

/// Rough costs of one instance with Roblox running at NIM's tuned settings:
/// the session and Remote Desktop's share of RAM
/// and graphics memory, and processes using the graphics card.
const RAM_PER_INSTANCE: f64 = 3.0;
const RAM_KEPT: f64 = 6.0;
const VRAM_PER_INSTANCE: f64 = 0.8;
const VRAM_KEPT: f64 = 1.5;
const DISK_PER_INSTANCE: f64 = 3.0;
const DISK_KEPT: f64 = 10.0;
/// NVIDIA's driver takes about 110 processes on a card; the desktop uses about 40
/// and each instance about 10.
const NVIDIA_CLIENTS_FREE: usize = 70;
const NVIDIA_CLIENTS_PER_INSTANCE: usize = 10;

const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
const WEBVIEW2_URL: &str = "https://developer.microsoft.com/microsoft-edge/webview2/";

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    Welcome,
    Pc,
    Service,
    Windows,
    Plan,
    Passwords,
    Create,
    Done,
}

impl Step {
    const ALL: [Self; 8] = [
        Self::Welcome,
        Self::Pc,
        Self::Service,
        Self::Windows,
        Self::Plan,
        Self::Passwords,
        Self::Create,
        Self::Done,
    ];

    fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Pc => "Check this PC",
            Self::Service => "Install the service",
            Self::Windows => "Prepare Windows",
            Self::Plan => "Plan instances",
            Self::Passwords => "Choose passwords",
            Self::Create => "Sign in and create",
            Self::Done => "Finish",
        }
    }

    /// A word for it in the row of steps.
    fn word(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome",
            Self::Pc => "This PC",
            Self::Service => "Service",
            Self::Windows => "Windows",
            Self::Plan => "Plan",
            Self::Passwords => "Passwords",
            Self::Create => "Sign in",
            Self::Done => "Finish",
        }
    }

    fn back(self) -> Self {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[i.saturating_sub(1)]
    }

    fn next(self) -> Self {
        let i = Self::ALL.iter().position(|s| *s == self).unwrap_or(0);
        Self::ALL[(i + 1).min(Self::ALL.len() - 1)]
    }
}

/// What the manager knows, handed in each frame.
pub struct State<'a> {
    pub service: &'a Result<ServiceInfo, String>,
    /// The manager has asked the service at least once.
    pub loaded: bool,
    pub instances: &'a [InstanceStatus],
    pub checks: &'a [HostCheck],
    /// The DLL of another program's Remote Desktop wrapper that is in use.
    pub wrapper: Option<&'a str>,
    /// Setup was never finished or put off: it can be, from the welcome.
    pub first_run: bool,
}

/// What the wizard wants done after a frame.
pub enum Outcome {
    Open,
    /// Ask the service for its state now (after a change).
    Refresh,
    /// Something that makes or reconnects sessions was asked for: the manager
    /// checks for Roblox (asking when it runs) and calls `Wizard::proceed`.
    Confirm(Ask),
    /// What was chosen for an instance whose Roblox installer failed.
    Act(crate::fleet::Act),
    /// The window was closed part way: what is under way goes on behind.
    Hide,
    /// Finished, or put off.
    Close,
}

/// What the wizard needs the manager to check before going on.
#[derive(Debug, Clone)]
pub enum Ask {
    /// Create this many instances (sessions).
    Create { count: usize },
    /// Install, start, repair or re-allow the service: it restarts, and
    /// running instances reconnect. `action` is the button's label.
    Service { action: String },
}

/// What the wizard does once the manager lets it.
#[derive(Debug, Clone, Copy)]
enum Asked {
    Create,
    /// Install the service.
    Service(Install),
}

/// The service as the service control manager knows it.
#[derive(Clone)]
struct Probe {
    service: Result<Option<scm::ServiceInfo>, String>,
    /// `nexus-instance-manager-service.exe` next to this manager, if it is there.
    exe: Option<PathBuf>,
}

impl Probe {
    fn read() -> Self {
        let exe = std::env::current_exe()
            .ok()
            .and_then(|e| {
                e.parent()
                    .map(|d| d.join("nexus-instance-manager-service.exe"))
            })
            .filter(|e| e.exists());
        Self {
            service: scm::query_installed().map_err(|e| e.to_string()),
            exe,
        }
    }

    /// Whether the installed service runs the copy next to this manager: it runs
    /// from `%ProgramFiles%\nexus-instance-manager`, and the program there is the one next to the
    /// manager (`nexus-instance-manager-service install` copies it, keeping its size and time).
    /// `None` when either is unknown.
    fn runs_ours(&self) -> Option<bool> {
        let installed = PathBuf::from(self.installed_exe()?);
        let exe = self.exe.as_ref()?;
        let protected = nim_win::paths::install_dir().ok()?;
        if !installed
            .parent()
            .is_some_and(|folder| nim_win::paths::same_folder(folder, &protected))
        {
            return Some(false);
        }
        let (ours, theirs) = (
            std::fs::metadata(exe).ok()?,
            std::fs::metadata(&installed).ok()?,
        );
        Some(ours.len() == theirs.len() && ours.modified().ok() == theirs.modified().ok())
    }

    /// The program the installed service runs, from its command line.
    fn installed_exe(&self) -> Option<String> {
        let command = self.service.as_ref().ok()?.as_ref()?.command_line.clone()?;
        let command = command.trim();
        Some(match command.strip_prefix('"') {
            Some(rest) => rest.split('"').next().unwrap_or(rest).to_owned(),
            None => command.split(' ').next().unwrap_or(command).to_owned(),
        })
    }
}

/// Whether the service is installed; for deciding to open the wizard. One from before
/// its name changed does not count: this manager cannot talk to it.
pub fn service_installed() -> Option<bool> {
    scm::query(SERVICE_NAME).ok().map(|s| s.is_some())
}

/// Whether a step lets setup go on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    Open,
    /// It is being looked at or fixed.
    Working,
    /// A problem to fix first; `anyway` once trying again did not fix it.
    Blocked {
        anyway: bool,
    },
}

fn gate(problem: bool, working: bool, tried: bool) -> Gate {
    match (working, problem) {
        (true, _) => Gate::Working,
        (false, false) => Gate::Open,
        (false, true) => Gate::Blocked { anyway: tried },
    }
}

/// What came of asking the service to fix Windows.
struct Fixed {
    error: Option<String>,
    /// Whether a problem is left.
    blocked: bool,
}

fn has_problem(checks: &[HostCheck]) -> bool {
    checks.iter().any(|c| c.level == CheckLevel::Problem)
}

/// What the person chose where setup is blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choose {
    Nothing,
    TryAgain,
    GoOn,
}

/// Why setup does not go on, with Try again (when `retry`) and, once that has not
/// helped, Continue anyway.
fn blocked_callout(
    ui: &mut egui::Ui,
    gate: Gate,
    text: &str,
    error: Option<&str>,
    retry: bool,
) -> Choose {
    let mut choice = Choose::Nothing;
    let anyway = match gate {
        Gate::Open => return choice,
        Gate::Working => {
            kit::loading(ui, "Checking…");
            return choice;
        }
        Gate::Blocked { anyway } => anyway,
    };
    let title = if anyway {
        "This is still not fixed"
    } else {
        "Fix this before you continue"
    };
    kit::callout(ui, Tone::Danger, title, |ui| {
        ui.label(RichText::new(text).color(theme::TEXT_BODY));
        if let Some(e) = error {
            ui.label(RichText::new(e).color(theme::DANGER));
        }
        ui.add_space(theme::SPACE_2);
        ui.horizontal_wrapped(|ui| {
            if retry && kit::button(ui, Kind::Primary, Some(Icon::Refresh), "Try again").clicked() {
                choice = Choose::TryAgain;
            }
            if anyway && kit::button(ui, Kind::Ghost, None, "Continue anyway").clicked() {
                tracing::warn!("setup: the person continues with a problem left");
                choice = Choose::GoOn;
            }
        });
    });
    choice
}

/// How to install the service.
#[derive(Debug, Clone, Copy)]
struct Install {
    restart: bool,
    /// The person goes on without the System Restore point of a first install.
    without_restore_point: bool,
}

/// Windows made no System Restore point: why, and what the person can do. Returns
/// `Some(true)` to install without one, `Some(false)` to try again.
fn restore_point_callout(ui: &mut egui::Ui, error: &str) -> Option<bool> {
    use std::os::windows::process::CommandExt as _;
    let mut choice = None;
    let title = "Windows could not make a restore point";
    kit::callout(ui, Tone::Warning, title, |ui| {
        ui.label(RichText::new(error).color(theme::TEXT_BODY));
        ui.add_space(theme::SPACE_2);
        ui.horizontal_wrapped(|ui| {
            if kit::button(ui, Kind::Primary, None, "Continue")
                .on_hover_text("Tries to make the restore point again, then installs")
                .clicked()
            {
                choice = Some(false);
            }
            if kit::button(ui, Kind::Secondary, None, "Open System Protection").clicked()
                && let Err(e) = std::process::Command::new("cmd")
                    .args(["/c", "start", "", "SystemPropertiesProtection.exe"])
                    .creation_flags(0x0800_0000)
                    .spawn()
            {
                tracing::warn!("cannot open System Protection: {e}");
            }
            if kit::button(ui, Kind::Ghost, None, "Continue anyway")
                .on_hover_text("Installs without a restore point")
                .clicked()
            {
                choice = Some(true);
            }
        });
    });
    choice
}

/// Installs (or repairs, or starts) the service from the copy next to this
/// manager, for this Windows user first, through one UAC prompt.
fn install_service(install: Install, owner: Option<isize>) -> Result<(), String> {
    let Install {
        restart,
        without_restore_point,
    } = install;
    let exe = Probe::read()
        .exe
        .ok_or("nexus-instance-manager-service.exe is not in the manager's folder")?;
    let sid = nim_win::security::current_user_sid().map_err(|e| e.to_string())?;
    let result = std::env::temp_dir().join(format!("nim-install-{}.txt", std::process::id()));
    let _ = std::fs::remove_file(&result);
    let mut parameters = format!("install --user {sid} --result \"{}\"", result.display());
    if restart {
        parameters.push_str(" --restart");
    }
    if without_restore_point {
        tracing::warn!("installing without a System Restore point, as the person chose");
        parameters.push_str(" --restore-point-made");
    }
    tracing::info!(exe = %exe.display(), restart, "installing the service (elevated)");
    let code = nim_win::elevate::run_elevated(&exe, &parameters, owner).map_err(|e| match e {
        nim_win::elevate::ElevateError::Cancelled => {
            "Windows asked for permission and it was not given. Try again and choose Yes."
                .to_owned()
        }
        other => other.to_string(),
    })?;
    let written = std::fs::read_to_string(&result).ok();
    let _ = std::fs::remove_file(&result);
    match (code, written) {
        (0, _) => {
            tracing::info!("service installed");
            Ok(())
        }
        (_, Some(text)) => Err(text
            .strip_prefix("error: ")
            .unwrap_or(&text)
            .trim()
            .to_owned()),
        (code, None) => Err(format!(
            "nexus-instance-manager-service install failed (exit code {code})"
        )),
    }
}

/// How long the PC waits before sleeping on mains power, in seconds (0: never);
/// `None` if it cannot be read.
fn sleep_after() -> Option<u32> {
    powercfg_index("STANDBYIDLE")
}

fn powercfg_index(setting: &str) -> Option<u32> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = std::process::Command::new("powercfg")
        .args(["/query", "SCHEME_CURRENT", "SUB_SLEEP", setting])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    // Minimum, maximum, increment, then the AC and DC values: the words around
    // them are translated, the numbers are not.
    let numbers: Vec<u32> = text
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("0x"))
        .filter_map(|hex| u32::from_str_radix(hex, 16).ok())
        .collect();
    numbers.get(3).copied()
}

/// Sets the PC never to sleep or hibernate on mains power.
fn keep_awake() -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    for what in ["standby-timeout-ac", "hibernate-timeout-ac"] {
        let status = std::process::Command::new("powercfg")
            .args(["/change", what, "0"])
            .creation_flags(CREATE_NO_WINDOW)
            .status()
            .map_err(|e| format!("cannot run powercfg: {e}"))?;
        if !status.success() {
            return Err(format!("powercfg /change {what} 0 failed ({status})"));
        }
    }
    tracing::info!("sleep and hibernation on mains power turned off");
    Ok(())
}

/// About how many instances fit.
fn room_for(pc: &PcFacts) -> Option<usize> {
    if pc.memory == 0 {
        return None;
    }
    let ram = pc.memory as f64 / GIB;
    let mut room = ((ram - RAM_KEPT) / RAM_PER_INSTANCE).floor().max(0.0) as usize;
    if let Some(gpu) = pc.gpus.iter().max_by_key(|g| g.vram)
        && gpu.vram > 0
    {
        let vram = gpu.vram as f64 / GIB;
        let by_vram = ((vram - VRAM_KEPT) / VRAM_PER_INSTANCE).floor().max(0.0) as usize;
        room = room.min(by_vram);
        if gpu.is_nvidia() {
            room = room.min(NVIDIA_CLIENTS_FREE / NVIDIA_CLIENTS_PER_INSTANCE);
        }
    }
    Some(room)
}

fn gib(bytes: u64) -> String {
    format!("{:.0} GB", bytes as f64 / GIB)
}

/// The Roblox account an instance gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// Sign in on Roblox's page.
    SignIn,
    Saved(u64),
    /// The sign-in was skipped: Roblox is installed, without an account.
    Later,
    /// A Windows session without Roblox.
    Nothing,
}

/// Which Windows passwords the planned instances get.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasswordMode {
    /// The service generates one for each.
    Automatic,
    /// One chosen password for all of them.
    Shared,
    /// One chosen for each; generated where none is typed.
    Each,
}

/// One instance being made.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RowState {
    Waiting,
    SigningIn,
    Creating,
    Starting,
    Done,
    /// It failed, and the person went on without it.
    LeftOut,
    Failed(String),
}

struct Row {
    name: String,
    choice: Choice,
    /// The Windows password chosen for it; `None`: the service generates one.
    password: Option<Secret>,
    state: RowState,
    /// A warning from the service.
    warning: Option<String>,
}

struct Plan {
    count: usize,
    prefix: String,
    /// The prefix and count `names` were made for.
    made_for: Option<(String, usize)>,
    names: Vec<String>,
    accounts: Vec<Choice>,
    launcher: Option<String>,
    resolution: Picker,
    password_mode: PasswordMode,
    shared_password: Secret,
    /// For `PasswordMode::Each`, in step with `names`.
    own_passwords: Vec<Secret>,
    show_passwords: bool,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            count: 1,
            prefix: DEFAULT_PREFIX.into(),
            made_for: None,
            names: Vec::new(),
            accounts: Vec::new(),
            launcher: None,
            resolution: Picker::new(NEW_INSTANCE_RESOLUTION),
            password_mode: PasswordMode::Automatic,
            shared_password: Secret::default(),
            own_passwords: Vec::new(),
            show_passwords: false,
        }
    }
}

impl Plan {
    /// Names `prefix-1`, `prefix-2`, … skipping ones taken, when the prefix or
    /// count changed; names typed over are kept otherwise.
    fn refresh_names(&mut self, existing: &[String]) {
        let key = (self.prefix.clone(), self.count);
        if self.made_for.as_ref() == Some(&key) && self.names.len() == self.count {
            return;
        }
        let prefix_changed = self
            .made_for
            .as_ref()
            .is_none_or(|(p, _)| *p != self.prefix);
        if prefix_changed {
            self.names.clear();
        }
        self.names.truncate(self.count);
        let mut n = 1;
        while self.names.len() < self.count {
            let name = format!("{}-{n}", self.prefix);
            n += 1;
            if existing.contains(&name) || self.names.contains(&name) {
                continue;
            }
            self.names.push(name);
        }
        self.accounts.resize(self.count, Choice::SignIn);
        self.own_passwords.resize(self.count, Secret::default());
        self.made_for = Some(key);
    }

    /// Why the plan cannot be made, if it cannot.
    fn problem(&self, existing: &[String]) -> Option<String> {
        if self.count == 0 {
            return Some("Plan at least one instance.".into());
        }
        for (i, name) in self.names.iter().enumerate() {
            if let Err(reason) = validate_name(name) {
                return Some(format!("{name}: {reason}"));
            }
            if existing.contains(name) {
                return Some(format!("There is already an instance named {name}."));
            }
            if self.names[..i].contains(name) {
                return Some(format!("{name} is planned twice."));
            }
        }
        let needs_launcher = self.accounts.iter().any(|c| *c != Choice::Nothing);
        if needs_launcher && self.launcher.is_none() {
            return Some("Choose what to install.".into());
        }
        self.resolution
            .resolution()
            .err()
            .map(|why| format!("Resolution: {why}"))
    }

    /// The password chosen for instance `i`; `None`: the service generates one.
    fn password(&self, i: usize) -> Option<Secret> {
        match self.password_mode {
            PasswordMode::Automatic => None,
            PasswordMode::Shared => Some(self.shared_password.clone()),
            PasswordMode::Each => self
                .own_passwords
                .get(i)
                .filter(|p| !p.expose().is_empty())
                .cloned(),
        }
    }

    /// Why the chosen passwords cannot be used, if they cannot.
    fn password_problem(&self) -> Option<String> {
        if self.password_mode == PasswordMode::Shared {
            return passwords::problem(&self.shared_password);
        }
        self.names.iter().enumerate().find_map(|(i, name)| {
            let problem = passwords::problem(&self.password(i)?)?;
            Some(format!("{name}: {problem}"))
        })
    }
}

pub struct Wizard {
    step: Step,
    /// Since it was last opened over the window.
    backdrop: Option<Backdrop>,

    pc: Option<PcFacts>,
    pc_rx: Option<Receiver<PcFacts>>,
    /// Sleep on mains power, in seconds; `Some(None)`: could not be read.
    sleep: Option<Option<u32>>,
    sleep_rx: Option<Receiver<Option<u32>>>,
    awake_rx: Option<Pending<()>>,
    awake_error: Option<String>,
    /// The service is fixing what blocks this step, and what came of the last time.
    fix_rx: Option<Receiver<Fixed>>,
    fix_error: Option<String>,
    /// Trying to fix Windows did not get rid of every problem: the person may go on.
    fix_failed: bool,
    /// The same for what is missing on this PC.
    pc_failed: bool,
    /// The PC is being looked at again because the person asked.
    pc_again: bool,

    probe: Option<Probe>,
    probe_rx: Option<Receiver<Probe>>,
    probed_at: Option<Instant>,
    /// When the service was first seen running without the manager reaching it.
    running_since: Option<Instant>,
    install_rx: Option<Pending<()>>,
    install_error: Option<String>,

    options: Option<Result<RobloxOptions, String>>,
    options_rx: Option<Pending<RobloxOptions>>,
    plan: Plan,

    rows: Vec<Row>,
    login: Option<Box<Login>>,
    login_error: Option<String>,
    /// The page holds an account already handed over: clear it before the next.
    login_used: bool,
    sending: Option<(usize, Pending<Option<String>>)>,
    refused: u32,
    /// Creating the instance failed: nothing is taken from the page until the person
    /// says to try again. Without that the same sign-in would only fail again.
    halted: bool,
    /// How many of `used` were handed over before the sign-in sent last.
    used_before: usize,
    /// Sign-in values already handed to the service, never sent twice.
    used: Vec<String>,
    note: Option<(String, Color32)>,

    /// Waiting for the manager's go-ahead (`Outcome::Confirm`).
    asked: Option<Asked>,
    /// The go-ahead came: `asked` runs on the next frame.
    approved: bool,
    /// Opened plainly: it moves to the first step that needs attention once the
    /// service's state is known.
    resume: bool,
    /// The furthest step reached, so earlier ones can be gone back to.
    reached: Step,
}

impl Wizard {
    pub fn open(ctx: &egui::Context) -> Self {
        tracing::info!("setup wizard opened");
        Self {
            step: Step::Welcome,
            backdrop: None,
            pc: None,
            pc_rx: Some(spawn(ctx, nim_win::pc::facts)),
            sleep: None,
            sleep_rx: Some(spawn(ctx, sleep_after)),
            awake_rx: None,
            awake_error: None,
            fix_rx: None,
            fix_error: None,
            fix_failed: false,
            pc_failed: false,
            pc_again: false,
            probe: None,
            probe_rx: Some(spawn(ctx, Probe::read)),
            probed_at: Some(Instant::now()),
            running_since: None,
            install_rx: None,
            install_error: None,
            options: None,
            options_rx: None,
            plan: Plan::default(),
            rows: Vec::new(),
            login: None,
            login_error: None,
            login_used: false,
            sending: None,
            refused: 0,
            halted: false,
            used_before: 0,
            used: Vec::new(),
            note: None,
            asked: None,
            approved: false,
            resume: true,
            reached: Step::Welcome,
        }
    }

    /// Gets ready to be opened over the window as it looks now.
    pub fn cover(&mut self, ctx: &egui::Context) {
        self.backdrop = Some(Backdrop::capture(ctx));
    }

    /// Goes on with what `Outcome::Confirm` asked about.
    pub fn proceed(&mut self) {
        if self.asked.is_some() {
            self.approved = true;
        }
    }

    /// Opened from the command line: `--setup`, or `--setup=<step>` (welcome, pc,
    /// service, windows, plan) to start at a step.
    pub fn from_args(ctx: &egui::Context) -> Option<Self> {
        let arg = std::env::args().find(|a| a == "--setup" || a.starts_with("--setup="))?;
        let mut wizard = Self::open(ctx);
        wizard.resume = false;
        wizard.step = match arg.strip_prefix("--setup=") {
            Some("pc") => Step::Pc,
            Some("service") => Step::Service,
            Some("windows") => Step::Windows,
            Some("plan") => Step::Plan,
            _ => Step::Welcome,
        };
        Some(wizard)
    }

    /// Opened straight at planning instances, for a PC that is already set up.
    pub fn open_at_instances(ctx: &egui::Context) -> Self {
        let mut wizard = Self::open(ctx);
        wizard.resume = false;
        wizard.step = Step::Plan;
        wizard.reached = Step::Plan;
        wizard
    }

    /// Whether a change is under way that closing would cut short.
    fn busy(&self) -> bool {
        self.install_rx.is_some() || self.fix_rx.is_some() || self.sending.is_some()
    }

    /// Whether instances are being made, or a change is under way: what it does
    /// goes on while its window is closed.
    pub fn running(&self) -> bool {
        self.busy() || (self.step == Step::Create && !self.all_settled())
    }

    /// What is under way, in a word or two for the sidebar.
    pub fn progress(&self) -> Option<&'static str> {
        self.running().then(|| {
            if self.signing_in() {
                "Sign in"
            } else {
                "Setting up"
            }
        })
    }

    /// Whether there is something to come back to: a plan, or instances being
    /// made. Otherwise it starts afresh the next time.
    pub fn keeps(&self) -> bool {
        self.running() || matches!(self.step, Step::Plan | Step::Passwords | Step::Create)
    }

    /// Shows Roblox's sign-in page or hides it. It is a window of its own over
    /// this one, so it would cover another page, a dialog, or what is shown while
    /// an instance is created.
    pub fn show_login(&mut self, visible: bool) {
        let visible = visible && self.signing_in();
        if let Some(login) = &mut self.login {
            login.show(visible);
        }
    }

    /// Goes on with what is under way while its window is closed.
    pub fn behind(&mut self, ctx: &egui::Context) -> Outcome {
        let mut outcome = self.receive(ctx);
        if self.step == Step::Create {
            if self.receive_sent(ctx) {
                outcome = Outcome::Refresh;
            }
            self.advance(ctx);
            if self.all_settled() {
                self.login = None;
            }
        }
        outcome
    }

    /// The wizard's window, over the manager.
    pub fn show<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ctx: &egui::Context,
        window: &W,
        state: &State<'_>,
    ) -> Outcome {
        let mut outcome = self.receive(ctx);
        // Run again on a PC that is set up: straight to the first step that
        // needs something, once the service's state is known.
        if self.resume && state.loaded {
            self.resume = false;
            let step = first_needed(state);
            self.reached = self.reached.max(step);
            if step != self.step {
                self.go(step, ctx, state);
            }
        }
        // The sign-in page is a window of its own over this one: only while it is
        // the step shown.
        if self.step != Step::Create || self.all_settled() {
            self.login = None;
        }
        // The manager is captured before anything covers it.
        let ready = self.backdrop.as_mut().is_none_or(|b| b.ready(ctx));
        let shown = ctx.animate_bool_with_time(egui::Id::unique("setup-shown"), ready, FADE_IN);
        if !ready {
            return outcome;
        }
        let dim = self.backdrop.as_ref().map_or_else(
            || Color32::from_black_alpha(160),
            |backdrop| backdrop.paint(ctx, shown),
        );
        let room = ctx.content_rect().size();
        let size = if self.making() {
            room - egui::Vec2::splat(AROUND_MAKING * 2.0)
        } else {
            SIZE.min(room - egui::Vec2::splat(AROUND * 2.0))
        };
        let mut hide = false;
        let modal = egui::Modal::new(egui::Id::unique("setup-wizard"))
            .frame(theme::dialog_frame(0))
            .backdrop_color(dim)
            .show(ctx, |ui| {
                ui.multiply_opacity(shown);
                let (whole, _) = ui.allocate_exact_size(size, egui::Sense::hover());
                let rail = if size.x >= 900.0 { RAIL } else { RAIL_NARROW };
                let (side, page) = whole.split_left_right_at_x(whole.left() + rail);
                self.rail(&mut inside(ui, side, 18.0), side, state);
                let mut ui = inside(ui, page, theme::SPACE_5);
                hide = self.heading(&mut ui);
                self.page(&mut ui, window, state)
            });
        // A click beside it does nothing: too easy to do by mistake. Esc closes it
        // unless something is under way.
        let escape = !self.running()
            && modal.is_top_modal
            && !modal.any_popup_open
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape));
        if let Some(o) = modal.inner {
            outcome = o;
        } else if hide || escape {
            outcome = Outcome::Hide;
        }
        outcome
    }

    fn receive(&mut self, ctx: &egui::Context) -> Outcome {
        let mut outcome = Outcome::Open;
        if let Some(rx) = &self.pc_rx
            && let Ok(facts) = rx.try_recv()
        {
            tracing::info!(?facts, "setup: PC facts");
            if std::mem::take(&mut self.pc_again) {
                self.pc_failed = facts.webview2.is_none();
            }
            self.pc = Some(facts);
            self.pc_rx = None;
        }
        if let Some(rx) = &self.sleep_rx
            && let Ok(sleep) = rx.try_recv()
        {
            self.sleep = Some(sleep);
            self.sleep_rx = None;
        }
        if let Some(rx) = &self.awake_rx
            && let Ok(result) = rx.try_recv()
        {
            self.awake_rx = None;
            match result {
                Ok(()) => {
                    self.awake_error = None;
                    self.sleep_rx = Some(spawn(ctx, sleep_after));
                }
                Err(e) => self.awake_error = Some(e),
            }
        }
        if let Some(rx) = &self.fix_rx
            && let Ok(fixed) = rx.try_recv()
        {
            self.fix_rx = None;
            self.fix_failed = fixed.blocked;
            self.fix_error = fixed.error;
            outcome = Outcome::Refresh;
        }
        if let Some(rx) = &self.probe_rx
            && let Ok(probe) = rx.try_recv()
        {
            self.probe = Some(probe);
            self.probe_rx = None;
        }
        if let Some(rx) = &self.install_rx
            && let Ok(result) = rx.try_recv()
        {
            self.install_rx = None;
            self.running_since = None;
            match result {
                Ok(()) => self.install_error = None,
                Err(e) => {
                    tracing::warn!("setup: installing the service failed: {e}");
                    self.install_error = Some(e);
                }
            }
            self.probe_rx = Some(spawn(ctx, Probe::read));
            self.probed_at = Some(Instant::now());
            outcome = Outcome::Refresh;
        }
        if let Some(rx) = &self.options_rx
            && let Ok(result) = rx.try_recv()
        {
            self.options_rx = None;
            if let Ok(options) = &result
                && self.plan.launcher.is_none()
            {
                self.plan.launcher = options.launchers.first().map(|l| l.id.clone());
            }
            self.options = Some(result);
        }
        // The service's state, every few seconds while it matters.
        let watching = matches!(self.step, Step::Service | Step::Welcome | Step::Pc);
        if watching
            && self.probe_rx.is_none()
            && self.install_rx.is_none()
            && self.probed_at.is_none_or(|at| at.elapsed() >= PROBE_EVERY)
        {
            self.probe_rx = Some(spawn(ctx, Probe::read));
            self.probed_at = Some(Instant::now());
        }
        if watching {
            ctx.request_repaint_after(PROBE_EVERY);
        }
        outcome
    }

    // -----------------------------------------------------------------------
    // Frame: the steps down the side, the page, and what comes next under it.
    // -----------------------------------------------------------------------

    /// The side panel: the logo, and the steps with how far setup is. A step already
    /// reached can be clicked to go back to it, unless instances are being made.
    fn rail(&mut self, ui: &mut egui::Ui, panel: egui::Rect, state: &State<'_>) {
        const MARK: f32 = 20.0;
        let corner = egui::CornerRadius {
            nw: theme::RADIUS_LG,
            sw: theme::RADIUS_LG,
            ..egui::CornerRadius::ZERO
        };
        ui.painter().rect_filled(panel, corner, theme::RAIL);
        ui.painter().vline(
            panel.right(),
            panel.y_range(),
            egui::Stroke::new(1.0, theme::BORDER),
        );
        ui.spacing_mut().item_spacing.y = 0.0;
        ui.add_space(theme::SPACE_1);
        logo::wordmark(ui, 128.0);
        ui.add_space(theme::SPACE_1);
        ui.label(kit::muted("Instance Manager").size(12.0));
        ui.add_space(theme::SPACE_5);

        let locked = self.running();
        let width = ui.available_width();
        let font = egui::FontId::proportional(13.0);
        // The whole titles, where every one of them fits.
        let whole = Step::ALL.iter().all(|step| {
            let title = ui.painter().layout_no_wrap(
                step.title().to_owned(),
                theme::semibold(13.0),
                theme::TEXT,
            );
            title.size().x + MARK + theme::SPACE_3 <= width
        });
        let mut clicked = None;
        for (i, step) in Step::ALL.into_iter().enumerate() {
            let current = step == self.step;
            let done = step < self.step;
            let reachable = !locked
                && !current
                && step <= self.reached
                && step != Step::Create
                && !(step == Step::Done && self.rows.is_empty());
            let sense = if reachable {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            };
            let (row, mut response) = ui.allocate_exact_size(egui::vec2(width, STEP_ROW), sense);
            response.widget_info(|| {
                egui::WidgetInfo::selected(egui::Role::Button, reachable, current, step.title())
            });
            let painter = ui.painter();
            let mark = egui::Rect::from_center_size(
                egui::pos2(row.left() + MARK / 2.0, row.center().y),
                egui::Vec2::splat(MARK),
            );
            let lit = reachable && (response.hovered() || response.has_focus());
            if step != Step::Done {
                painter.vline(
                    mark.center().x,
                    mark.bottom() + 3.0..=mark.top() + STEP_ROW - 3.0,
                    egui::Stroke::new(
                        1.5,
                        if done {
                            theme::ACCENT
                        } else {
                            theme::SURFACE_3
                        },
                    ),
                );
            }
            if current {
                painter.circle_filled(mark.center(), MARK / 2.0, theme::ACCENT);
            } else if done {
                painter.circle_filled(mark.center(), MARK / 2.0, theme::tint(theme::ACCENT, 60));
            } else {
                painter.circle_stroke(
                    mark.center(),
                    MARK / 2.0 - 0.5,
                    egui::Stroke::new(1.0, theme::BORDER_STRONG),
                );
            }
            if done {
                kit::paint_icon(painter, mark.shrink(4.0), Icon::Check, theme::ACCENT_TEXT);
            } else {
                painter.text(
                    mark.center(),
                    egui::Align2::CENTER_CENTER,
                    i + 1,
                    theme::semibold(11.0),
                    if current {
                        theme::TEXT
                    } else {
                        theme::TEXT_MUTED
                    },
                );
            }
            painter.text(
                egui::pos2(mark.right() + theme::SPACE_3 - 2.0, row.center().y),
                egui::Align2::LEFT_CENTER,
                if whole { step.title() } else { step.word() },
                if current {
                    theme::semibold(13.0)
                } else {
                    font.clone()
                },
                if current || lit {
                    theme::TEXT
                } else if done || reachable {
                    theme::TEXT_BODY
                } else {
                    theme::TEXT_MUTED
                },
            );
            if reachable {
                response = response
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Go to {}", step.title()));
                if response.clicked() {
                    clicked = Some(step);
                }
            }
        }
        // The logo's X in what is left, running off the corner.
        let left = panel.bottom() - ui.cursor().top();
        if left > 110.0 {
            let across = panel.width() * 0.95;
            let centre = panel.right_bottom() - egui::vec2(panel.width() * 0.36, across * 0.42);
            let mut art = ui.new_child(egui::UiBuilder::new().max_rect(panel));
            art.set_clip_rect(egui::Rect::from_min_max(
                egui::pos2(panel.left(), panel.bottom() - left),
                panel.max,
            ));
            logo::paint_x(&art, centre, across, 0.3);
        }
        if let Some(step) = clicked {
            self.go(step, ui.ctx(), state);
        }
    }

    /// Which step it is, and the window's close button: `true` when pressed.
    fn heading(&self, ui: &mut egui::Ui) -> bool {
        let number = Step::ALL.iter().position(|s| *s == self.step).unwrap_or(0) + 1;
        let mut close = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.label(kit::muted(format!("Step {number} of {}", Step::ALL.len())).size(12.0));
                ui.label(
                    RichText::new(self.step.title())
                        .font(theme::semibold(20.0))
                        .color(theme::TEXT),
                );
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                let hint = if self.running() {
                    "Close: setup goes on in the background"
                } else {
                    "Close"
                };
                close = kit::icon_button(ui, Icon::Close, hint).clicked();
            });
        });
        ui.add_space(theme::SPACE_2);
        close
    }

    /// The step's page; its footer holds Back and the next action.
    fn page<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ui: &mut egui::Ui,
        window: &W,
        state: &State<'_>,
    ) -> Option<Outcome> {
        // Nothing to go back or on to while the instances are made.
        let footer = !self.making();
        let body = ui.available_height() - if footer { FOOTER } else { 0.0 };
        let mut outcome = None;
        if self.approved {
            self.approved = false;
            match self.asked.take() {
                Some(Asked::Create) => self.start_run(state),
                Some(Asked::Service(install)) => {
                    let owner = owner_window(window);
                    self.install_error = None;
                    self.install_rx =
                        Some(spawn(ui.ctx(), move || install_service(install, owner)));
                }
                None => {}
            }
        }
        let mut next = false;
        let mut can_next = true;
        let mut next_label = "Continue".to_owned();
        let mut back_allowed = self.step != Step::Welcome && self.step != Step::Done;
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), body),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_min_height(body);
                ui.set_max_height(body);
                match self.step {
                    Step::Welcome => {
                        next_label = "Start setup".into();
                        Self::welcome(ui);
                    }
                    Step::Pc => {
                        let (gate, anyway) = self.pc_page(ui);
                        can_next = gate == Gate::Open;
                        next = anyway;
                    }
                    Step::Service => {
                        if let Some(o) = self.service_page(ui, window, state) {
                            outcome = Some(o);
                        }
                        can_next = state.service.is_ok() && self.install_rx.is_none();
                    }
                    Step::Windows => {
                        let (gate, anyway) = self.windows_page(ui, state);
                        can_next = state.service.is_ok() && gate == Gate::Open;
                        next = anyway && state.service.is_ok();
                    }
                    Step::Plan => {
                        can_next = self.plan_page(ui, state);
                    }
                    Step::Passwords => {
                        can_next = self.passwords_page(ui, state);
                        next_label = match self.plan.count {
                            1 => "Create 1 instance".to_owned(),
                            n => format!("Create {n} instances"),
                        };
                    }
                    Step::Create => {
                        if let Some(o) = self.create_page(ui, window) {
                            outcome = Some(o);
                        }
                        let settled = self.all_settled();
                        can_next = settled;
                        back_allowed = settled;
                        next_label = "Finish".into();
                    }
                    Step::Done => {
                        next_label = "Show the instances".into();
                        if let Some(act) = self.done_page(ui, state) {
                            outcome = Some(Outcome::Act(act));
                        }
                    }
                }
            },
        );
        if !footer {
            return outcome;
        }
        kit::divider(ui);
        ui.add_space(theme::SPACE_3);
        ui.horizontal(|ui| {
            if back_allowed
                && kit::button(ui, Kind::Secondary, Some(Icon::ChevronLeft), "Back").clicked()
            {
                self.go(self.step.back(), ui.ctx(), state);
            }
            if self.step == Step::Welcome
                && state.first_run
                && kit::button(ui, Kind::Secondary, None, "Not now").clicked()
            {
                outcome = Some(Outcome::Close);
            }
            if self.step == Step::Done
                && kit::button(ui, Kind::Secondary, Some(Icon::Plus), "Add more instances")
                    .clicked()
            {
                self.rows.clear();
                self.plan = Plan {
                    launcher: self.plan.launcher.clone(),
                    resolution: self.plan.resolution.clone(),
                    ..Plan::default()
                };
                self.go(Step::Plan, ui.ctx(), state);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let icon = if self.step == Step::Done {
                    Icon::Check
                } else {
                    Icon::ChevronRight
                };
                if kit::button_enabled(ui, can_next, Kind::Primary, Some(icon), &next_label)
                    .clicked()
                {
                    next = true;
                }
            });
        });
        if next {
            match self.step {
                Step::Done => outcome = Some(Outcome::Close),
                Step::Passwords => {
                    if self.problem(state).is_none() {
                        self.asked = Some(Asked::Create);
                        outcome = Some(Outcome::Confirm(Ask::Create {
                            count: self.plan.count,
                        }));
                    }
                }
                _ => self.go(self.step.next(), ui.ctx(), state),
            }
        }
        outcome
    }

    fn go(&mut self, step: Step, ctx: &egui::Context, state: &State<'_>) {
        if step == Step::Plan && self.options.as_ref().is_none_or(|o| o.is_err()) {
            self.options = None;
            self.options_rx = Some(spawn(ctx, crate::service::roblox_options));
        }
        if step == Step::Plan {
            let existing: Vec<String> = state.instances.iter().map(|i| i.name.clone()).collect();
            // Named like the instances already here ("demo-3" after "demo-2").
            if self.plan.made_for.is_none()
                && self.plan.prefix == DEFAULT_PREFIX
                && let Some(prefix) = crate::add::common_prefix(&existing)
            {
                self.plan.prefix = prefix;
            }
            self.plan.refresh_names(&existing);
        }
        tracing::info!(step = ?step, "setup: step");
        self.step = step;
        self.reached = self.reached.max(step);
    }

    // -----------------------------------------------------------------------
    // Welcome.
    // -----------------------------------------------------------------------

    fn welcome(ui: &mut egui::Ui) {
        for (icon, title) in [
            (Icon::Pc, "Get this PC ready"),
            (Icon::Overview, "Make the instances"),
            (Icon::Open, "Open one and play"),
        ] {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(rect, theme::RADIUS, theme::SURFACE_3);
                kit::paint_icon(
                    ui.painter(),
                    egui::Rect::from_center_size(rect.center(), egui::Vec2::splat(17.0)),
                    icon,
                    theme::ACCENT_TEXT,
                );
                ui.add_space(theme::SPACE_3);
                ui.label(kit::strong(title));
            });
            ui.add_space(theme::SPACE_4);
        }
    }

    // -----------------------------------------------------------------------
    // Check this PC.
    // -----------------------------------------------------------------------

    /// Returns whether setup can go on, and whether the person goes on anyway.
    fn pc_page(&mut self, ui: &mut egui::Ui) -> (Gate, bool) {
        let Some(pc) = &self.pc else {
            kit::loading(ui, "Looking at this PC…");
            return (Gate::Working, false);
        };
        let gate = gate(pc.webview2.is_none(), self.pc_again, self.pc_failed);
        let mut choice = Choose::Nothing;
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show(ui, |ui| {
                let windows = if pc.display_version.is_empty() {
                    format!("{} (build {})", pc.windows_name(), pc.build)
                } else {
                    format!("{} {} (build {})", pc.windows_name(), pc.display_version, pc.build)
                };
                check_row(ui, Tone::Success, "Windows", &windows, "");
                if pc.build != 0 && pc.build < 17_763 {
                    check_row(ui, Tone::Warning, "Windows version", &format!("build {}", pc.build), "NIM is tested on Windows 10 1809 and later, and Windows 11.");
                }
                let room = room_for(pc);
                let memory = gib(pc.memory);
                match room {
                    Some(0) => check_row(ui, Tone::Warning, "Memory", &memory, "Little room for instances: each one with Roblox takes about 3 GB."),
                    _ => check_row(ui, Tone::Success, "Memory", &memory, ""),
                }
                match pc.gpus.iter().max_by_key(|g| g.vram) {
                    Some(gpu) => {
                        check_row(ui, Tone::Success, "Graphics", &format!("{} ({})", gpu.name, gib(gpu.vram)), "");
                    }
                    None => check_row(ui, Tone::Warning, "Graphics", "no graphics card found", "Instances would draw with the processor, which is slow."),
                }
                if pc.media_foundation {
                    check_row(ui, Tone::Success, "Video decoding", "Media Foundation", "");
                } else {
                    check_row(ui, Tone::Warning, "Video decoding", "Media Foundation missing", "This looks like an \"N\" edition: install the Media Feature Pack (Settings > Apps > Optional features) for the H.264 graphics mode. The default mode works without it.");
                }
                match &pc.webview2 {
                    Some(version) => check_row(ui, Tone::Success, "WebView2", version, ""),
                    None => {
                        check_row(ui, Tone::Danger, "WebView2", "not installed", "The Roblox sign-in page needs Microsoft's WebView2 Runtime.");
                        ui.horizontal(|ui| {
                            ui.add_space(26.0);
                            ui.hyperlink_to("Download the WebView2 Runtime", WEBVIEW2_URL);
                        });
                    }
                }
                let disk = format!("{} free on {}", gib(pc.disk_free), pc.system_drive);
                let low = (pc.disk_free as f64 / GIB) < DISK_KEPT + DISK_PER_INSTANCE * 2.0;
                check_row(
                    ui,
                    if low { Tone::Warning } else { Tone::Success },
                    "Disk",
                    &disk,
                    if low { "Low Disk Space: Please free up some disk space to ensure Nexus operates normally." } else { "" },
                );
                ui.add_space(theme::SPACE_3);
                choice = blocked_callout(
                    ui,
                    gate,
                    "Install the WebView2 Runtime with the link above, then try again. Without \
                     it, Roblox's sign-in page cannot open.",
                    None,
                    true,
                );
            });
        if choice == Choose::TryAgain {
            self.pc_again = true;
            self.pc_rx = Some(spawn(ui.ctx(), nim_win::pc::facts));
        }
        (gate, choice == Choose::GoOn)
    }

    // -----------------------------------------------------------------------
    // Install the service.
    // -----------------------------------------------------------------------

    fn service_page<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ui: &mut egui::Ui,
        window: &W,
        state: &State<'_>,
    ) -> Option<Outcome> {
        let mut install = None;
        if self.install_rx.is_some() {
            kit::loading(
                ui,
                "Waiting for Windows: choose Yes on the permission prompt. Installing…",
            );
        } else if let Some(probe) = self.probe.clone() {
            install = self.service_state(ui, &probe, state);
        } else {
            kit::loading(ui, "Looking for the service…");
        }
        let no_restore_point = self
            .install_error
            .as_ref()
            .filter(|e| e.starts_with(nim_core::host::NO_RESTORE_POINT));
        if let Some(error) = no_restore_point {
            ui.add_space(theme::SPACE_3);
            if let Some(without) = restore_point_callout(ui, error) {
                self.asked = Some(Asked::Service(Install {
                    restart: false,
                    without_restore_point: without,
                }));
                return Some(Outcome::Confirm(Ask::Service {
                    action: "Install the service".to_owned(),
                }));
            }
        } else if let Some(error) = &self.install_error {
            ui.add_space(theme::SPACE_3);
            kit::callout(
                ui,
                Tone::Danger,
                "The service could not be installed",
                |ui| {
                    ui.label(RichText::new(error).color(theme::TEXT_BODY));
                },
            );
        }
        let _ = window;
        if let Some((restart, action)) = install {
            self.asked = Some(Asked::Service(Install {
                restart,
                without_restore_point: false,
            }));
            return Some(Outcome::Confirm(Ask::Service {
                action: action.to_owned(),
            }));
        }
        None
    }

    /// The service's state and what can be done about it; `Some((restart,
    /// action))` when the person asks to install, start or repair it.
    fn service_state(
        &mut self,
        ui: &mut egui::Ui,
        probe: &Probe,
        state: &State<'_>,
    ) -> Option<(bool, &'static str)> {
        let mut install = None;
        let reconnects = "Instances you already have reconnect.";
        match &probe.service {
            Err(e) => {
                kit::callout(
                    ui,
                    Tone::Danger,
                    "Cannot ask Windows about the service",
                    |ui| {
                        ui.label(RichText::new(e).color(theme::TEXT_BODY));
                    },
                );
            }
            Ok(None) => {
                self.running_since = None;
                if probe.exe.is_none() {
                    kit::callout(
                        ui,
                        Tone::Danger,
                        "nexus-instance-manager-service.exe is missing",
                        |ui| {
                            ui.label(
                            RichText::new(
                                "It must be in the same folder as this manager (nexus-instance-manager.exe), with \
                                 nexus-instance-manager-setup.exe and nexus-instance-manager-agent.exe. Unpack the whole NIM folder \
                                 and open the manager from there.",
                            )
                            .color(theme::TEXT_BODY),
                        );
                        },
                    );
                    return None;
                }
                status_line(ui, Tone::Neutral, "Not installed yet");
                ui.add_space(theme::SPACE_3);
                if kit::button(ui, Kind::Primary, Some(Icon::Plus), "Install the service").clicked()
                {
                    install = Some((false, "Install the service"));
                }
            }
            Ok(Some(info)) => {
                let ours = probe.runs_ours();
                match info.state {
                    RunState::Running => {
                        let since = *self.running_since.get_or_insert_with(Instant::now);
                        match state.service {
                            Ok(service) => {
                                status_line(
                                    ui,
                                    Tone::Success,
                                    &format!("Running, version {}", service.version),
                                );
                                ui.add_space(theme::SPACE_3);
                                check_row(
                                    ui,
                                    Tone::Success,
                                    "Installed",
                                    &probe.installed_exe().unwrap_or_else(|| {
                                        "nexus-instance-manager-service.exe".to_owned()
                                    }),
                                    "",
                                );
                                check_row(
                                    ui,
                                    Tone::Success,
                                    "Answering this manager",
                                    &format!("process {}", service.pid),
                                    "",
                                );
                                check_row(
                                    ui,
                                    Tone::Success,
                                    "Instances",
                                    &format!(
                                        "{} of {} running",
                                        state.instances.iter().filter(|i| i.running).count(),
                                        state.instances.len()
                                    ),
                                    "",
                                );
                            }
                            Err(e) if e.contains("not allowed") => {
                                status_line(
                                    ui,
                                    Tone::Danger,
                                    "Running, but not for this Windows account",
                                );
                                ui.add_space(theme::SPACE_2);
                                ui.label(kit::muted("Open the manager outside the instance."));
                            }
                            Err(e) if since.elapsed() >= CONNECT_GRACE && state.loaded => {
                                status_line(
                                    ui,
                                    Tone::Danger,
                                    "Running, but not answering the manager",
                                );
                                ui.add_space(theme::SPACE_2);
                                ui.label(RichText::new(e).color(theme::TEXT_BODY));
                                ui.add_space(theme::SPACE_2);
                                ui.label(kit::muted(reconnects));
                                ui.add_space(theme::SPACE_3);
                                if kit::button(
                                    ui,
                                    Kind::Primary,
                                    Some(Icon::Refresh),
                                    "Repair the service",
                                )
                                .clicked()
                                {
                                    install = Some((true, "Repair the service"));
                                }
                            }
                            Err(_) => kit::loading(ui, "Running; connecting to it…"),
                        }
                        if ours == Some(false) && install.is_none() {
                            ui.add_space(theme::SPACE_4);
                            kit::callout(
                                ui,
                                Tone::Warning,
                                "The service runs another copy of NIM",
                                |ui| {
                                    ui.label(
                                    RichText::new(format!(
                                        "It runs {}, which is not the copy next to this manager. The \
                                         manager and service should come from the same copy: this \
                                         installs the copy next to the manager again. {reconnects}",
                                        probe.installed_exe().unwrap_or_default()
                                    ))
                                    .color(theme::TEXT_BODY),
                                );
                                    ui.add_space(theme::SPACE_2);
                                    if kit::button(ui, Kind::Secondary, None, "Use this copy")
                                        .clicked()
                                    {
                                        install = Some((false, "Use this copy of the service"));
                                    }
                                },
                            );
                        }
                    }
                    RunState::Starting => kit::loading(ui, "Starting…"),
                    RunState::Stopping => kit::loading(ui, "Stopping…"),
                    RunState::Stopped => {
                        self.running_since = None;
                        status_line(ui, Tone::Warning, "Installed, but stopped");
                        ui.add_space(theme::SPACE_3);
                        if kit::button(ui, Kind::Primary, Some(Icon::Play), "Start the service")
                            .clicked()
                        {
                            install = Some((false, "Start the service"));
                        }
                    }
                }
            }
        }
        install
    }

    // -----------------------------------------------------------------------
    // Prepare Windows.
    // -----------------------------------------------------------------------

    /// Returns whether setup can go on, and whether the person goes on anyway.
    fn windows_page(&mut self, ui: &mut egui::Ui, state: &State<'_>) -> (Gate, bool) {
        let gate = if state.checks.is_empty() {
            Gate::Working
        } else {
            gate(
                has_problem(state.checks),
                self.fix_rx.is_some(),
                self.fix_failed,
            )
        };
        let mut choice = Choose::Nothing;
        // The Remote Desktop patch shows in the checks below ("Several Remote Desktop sessions at once").
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show(ui, |ui| {
                if state.checks.is_empty() {
                    kit::loading(ui, "Asking the service…");
                }
                if let Some(dll) = state.wrapper {
                    self.wrapper_callout(ui, dll);
                    ui.add_space(theme::SPACE_3);
                }
                for check in state.checks {
                    // The callout says it, and more.
                    if state.wrapper.is_some() && check.id == nim_core::host::CONCURRENT_SESSIONS {
                        continue;
                    }
                    let tone = match check.level {
                        CheckLevel::Ok => Tone::Success,
                        CheckLevel::Advice => Tone::Warning,
                        CheckLevel::Problem => Tone::Danger,
                    };
                    let (value, note) = if check.level == CheckLevel::Ok {
                        (check.detail.as_str(), "")
                    } else {
                        ("", check.detail.as_str())
                    };
                    check_row(ui, tone, &check.title, value, note);
                }
                ui.add_space(theme::SPACE_2);
                match self.sleep {
                    None => kit::loading(ui, "Reading the sleep setting…"),
                    Some(Some(0)) => {
                        check_row(ui, Tone::Success, "Sleep", "never, when plugged in", "")
                    }
                    Some(Some(seconds)) => {
                        check_row(
                            ui,
                            Tone::Warning,
                            "Sleep",
                            &format!("after {} minutes", seconds / 60),
                            "A sleeping PC stops every instance.",
                        );
                        ui.horizontal(|ui| {
                            ui.add_space(26.0);
                            let busy = self.awake_rx.is_some();
                            if kit::button_enabled(
                                ui,
                                !busy,
                                Kind::Secondary,
                                None,
                                "Keep this PC awake",
                            )
                            .clicked()
                            {
                                self.awake_rx = Some(spawn(ui.ctx(), keep_awake));
                            }
                            if busy {
                                ui.spinner();
                            }
                        });
                        if let Some(e) = &self.awake_error {
                            ui.horizontal(|ui| {
                                ui.add_space(26.0);
                                ui.label(RichText::new(e).color(theme::DANGER));
                            });
                        }
                    }
                    Some(None) => {}
                }
                ui.add_space(theme::SPACE_3);
                // A wrapper has a button of its own: it is only replaced once closed.
                let more = state.checks.iter().any(|c| {
                    c.level == CheckLevel::Problem
                        && (state.wrapper.is_none() || c.id != nim_core::host::CONCURRENT_SESSIONS)
                });
                choice = blocked_callout(
                    ui,
                    gate,
                    "Instances cannot sign in until the problems above are fixed. Settings \
                     set by Group Policy are changed in gpedit.msc. If a fix does not help, \
                     restart the PC.",
                    self.fix_error.as_deref(),
                    more,
                );
            });
        if choice == Choose::TryAgain {
            self.fix(ui.ctx(), nim_core::protocol::Request::FixHost);
        }
        (gate, choice == Choose::GoOn)
    }

    /// Asks the service to fix what blocks setup, then what is left.
    fn fix(&mut self, ctx: &egui::Context, request: nim_core::protocol::Request) {
        self.fix_error = None;
        self.fix_rx = Some(spawn(ctx, move || {
            let error = crate::service::change(request).err();
            // Unknown counts as blocked: the person can still go on then.
            let blocked = crate::service::snapshot(true)
                .ok()
                .and_then(|s| s.checks)
                .is_none_or(|checks| has_problem(&checks));
            tracing::info!(blocked, "setup: tried to fix Windows");
            Fixed { error, blocked }
        }));
    }

    /// Another program's Remote Desktop wrapper is in use: what to close, and NIM's
    /// patch in its place once the person goes on.
    fn wrapper_callout(&mut self, ui: &mut egui::Ui, dll: &str) {
        let title = format!("{} is in use", nim_core::host::wrapper_name(dll));
        kit::callout(ui, Tone::Danger, &title, |ui| {
            ui.label(
                RichText::new(format!(
                    "It changes Remote Desktop in the same way as NIM ({dll}), and the two \
                     cannot run together. Close all Remote Desktop sessions, and close or \
                     uninstall the wrapper. Then continue: NIM's own patch takes its place \
                     and Remote Desktop restarts.",
                ))
                .color(theme::TEXT_BODY),
            );
            ui.add_space(theme::SPACE_2);
            if self.fix_rx.is_some() {
                kit::loading(ui, "Working on it. This can take a few minutes…");
            } else {
                let label = if self.fix_failed {
                    "Try again"
                } else {
                    "I closed them, continue"
                };
                if kit::button(ui, Kind::Primary, None, label).clicked() {
                    self.fix(ui.ctx(), nim_core::protocol::Request::RepairRdpPatch);
                }
            }
        });
    }

    // -----------------------------------------------------------------------
    // Plan instances.
    // -----------------------------------------------------------------------

    /// Returns whether the plan can be made.
    fn plan_page(&mut self, ui: &mut egui::Ui, state: &State<'_>) -> bool {
        let existing: Vec<String> = state.instances.iter().map(|i| i.name.clone()).collect();
        if self.options.is_none() && self.options_rx.is_none() {
            self.options_rx = Some(spawn(ui.ctx(), crate::service::roblox_options));
        }
        let options = match &self.options {
            None => {
                kit::loading(ui, "Asking the service…");
                return false;
            }
            Some(Err(e)) => {
                kit::callout(ui, Tone::Danger, "Cannot plan instances now", |ui| {
                    ui.label(RichText::new(e).color(theme::TEXT_BODY));
                });
                return false;
            }
            Some(Ok(options)) => options.clone(),
        };
        self.plan.refresh_names(&existing);
        let full = ui.available_width();
        // The count needs little, so that the lists fit their longest entry.
        const COUNT: f32 = 96.0;
        let column = (full - theme::SPACE_3 * 3.0 - COUNT) / 3.0;
        ui.horizontal_top(|ui| {
            ui.spacing_mut().item_spacing.x = theme::SPACE_3;
            ui.vertical(|ui| {
                ui.set_width(COUNT);
                kit::field_label(ui, "How many");
                ui.horizontal(|ui| {
                    let can_less = self.plan.count > 1;
                    if kit::icon_button_enabled(ui, can_less, Icon::Minus, "One fewer").clicked() {
                        self.plan.count -= 1;
                    }
                    ui.label(
                        RichText::new(self.plan.count.to_string())
                            .font(theme::semibold(18.0))
                            .color(theme::TEXT),
                    );
                    let can_more = self.plan.count < MOST_AT_ONCE;
                    if kit::icon_button_enabled(ui, can_more, Icon::Plus, "One more").clicked() {
                        self.plan.count += 1;
                    }
                });
            });
            ui.vertical(|ui| {
                ui.set_width(column);
                kit::field_label(ui, "Names start with");
                ui.add(
                    egui::TextEdit::singleline(&mut self.plan.prefix)
                        .desired_width(column)
                        .char_limit(MAX_NAME_LEN - 3)
                        .margin(egui::Margin::symmetric(10, 7)),
                );
                self.plan.prefix = self.plan.prefix.to_ascii_lowercase();
            });
            ui.vertical(|ui| {
                ui.set_width(column);
                kit::field_label(ui, "Install");
                let shown = options
                    .launchers
                    .iter()
                    .find(|l| Some(&l.id) == self.plan.launcher.as_ref())
                    .map_or("—", |l| l.name.as_str());
                kit::combo("setup-launcher")
                    .selected_text(RichText::new(shown).color(theme::TEXT))
                    .width(column)
                    .show_ui(ui, |ui| {
                        for launcher in &options.launchers {
                            ui.selectable_value(
                                &mut self.plan.launcher,
                                Some(launcher.id.clone()),
                                &launcher.name,
                            );
                        }
                    });
            });
            ui.vertical(|ui| {
                ui.set_width(column);
                kit::field_label(ui, "Resolution");
                self.plan
                    .resolution
                    .show(ui, "setup-resolution", column)
                    .on_hover_text("What Windows and Roblox draw at. Smaller is cheaper; change it later per instance.");
            });
        });
        self.plan.refresh_names(&existing);
        ui.add_space(theme::SPACE_4);
        ui.horizontal(|ui| {
            kit::field_label(ui, "Roblox accounts");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::button(ui, Kind::Secondary, None, "Set all to no Roblox").clicked() {
                    self.plan.accounts.fill(Choice::Nothing);
                }
                if kit::button(ui, Kind::Secondary, None, "Set all to new sign-ins").clicked() {
                    self.plan.accounts.fill(Choice::SignIn);
                }
            });
        });
        ui.add_space(theme::SPACE_1);
        let list_height = (ui.available_height() - 110.0).max(120.0);
        egui::ScrollArea::vertical()
            .max_height(list_height)
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for i in 0..self.plan.count {
                    ui.horizontal(|ui| {
                        ui.label(kit::muted(format!("{:>2}", i + 1)).monospace());
                        ui.add(
                            egui::TextEdit::singleline(&mut self.plan.names[i])
                                .desired_width(180.0)
                                .char_limit(MAX_NAME_LEN)
                                .margin(egui::Margin::symmetric(10, 6)),
                        );
                        self.plan.names[i] = self.plan.names[i].to_ascii_lowercase();
                        let choice = &mut self.plan.accounts[i];
                        let shown = choice_label(*choice, &options);
                        kit::combo(("setup-account", i))
                            .selected_text(RichText::new(shown).color(theme::TEXT))
                            .width(ui.available_width() - 8.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    choice,
                                    Choice::SignIn,
                                    "Sign in to an account…",
                                );
                                for account in &options.accounts {
                                    ui.selectable_value(
                                        choice,
                                        Choice::Saved(account.id),
                                        format!("{} (saved)", account.label()),
                                    );
                                }
                                ui.selectable_value(
                                    choice,
                                    Choice::Nothing,
                                    "No Roblox: just a Windows session",
                                );
                            });
                    });
                    ui.add_space(2.0);
                }
            });
        // Several instances on one account: Roblox lets it play in one place only.
        let mut saved: Vec<u64> = self
            .plan
            .accounts
            .iter()
            .filter_map(|c| match c {
                Choice::Saved(id) => Some(*id),
                _ => None,
            })
            .collect();
        let before = saved.len();
        saved.sort_unstable();
        saved.dedup();
        ui.add_space(theme::SPACE_2);
        if saved.len() < before {
            ui.label(
                RichText::new(
                    "Some instances share a saved account: Roblox lets an account play in one \
                     place at a time.",
                )
                .color(theme::WARNING),
            );
        }
        if !options.template_ready {
            ui.label(
                RichText::new(
                    "Roblox will be installed but not signed in: the service has no template \
                     of Roblox's saved sign-in (see Troubleshooting in the README).",
                )
                .color(theme::WARNING),
            );
        }
        if let Some(pc) = &self.pc {
            let free = pc.disk_free as f64 / GIB;
            let needed = DISK_KEPT + DISK_PER_INSTANCE * self.plan.count as f64;
            if free < needed {
                ui.label(
                    RichText::new(format!(
                        "{:.0} GB free on {}: about {:.0} GB is needed for {} instances.",
                        free, pc.system_drive, needed, self.plan.count
                    ))
                    .color(theme::WARNING),
                );
            }
        }
        let problem = self.plan.problem(&existing);
        if let Some(problem) = &problem {
            ui.label(RichText::new(problem).color(theme::WARNING));
        }
        problem.is_none()
    }

    /// Why the instances cannot be created as planned, if they cannot.
    fn problem(&self, state: &State<'_>) -> Option<String> {
        let existing: Vec<String> = state.instances.iter().map(|i| i.name.clone()).collect();
        self.plan
            .problem(&existing)
            .or_else(|| self.plan.password_problem())
    }

    // -----------------------------------------------------------------------
    // Choose passwords.
    // -----------------------------------------------------------------------

    /// Returns whether the instances can be created.
    fn passwords_page(&mut self, ui: &mut egui::Ui, state: &State<'_>) -> bool {
        let plan = &mut self.plan;
        for (mode, label) in [
            (PasswordMode::Automatic, passwords::automatic_label()),
            (
                PasswordMode::Shared,
                "One password for all of them".to_owned(),
            ),
            (PasswordMode::Each, "A password for each".to_owned()),
        ] {
            ui.radio_value(&mut plan.password_mode, mode, label);
            ui.add_space(theme::SPACE_1);
        }
        ui.add_space(theme::SPACE_3);
        match plan.password_mode {
            PasswordMode::Automatic => {}
            PasswordMode::Shared => {
                kit::field_label(ui, "Password");
                passwords::field(
                    ui,
                    &mut plan.shared_password,
                    &mut plan.show_passwords,
                    300.0,
                    "",
                );
            }
            PasswordMode::Each => {
                let height = (ui.available_height() - 60.0).max(120.0);
                egui::ScrollArea::vertical()
                    .max_height(height)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for (name, password) in plan.names.iter().zip(&mut plan.own_passwords) {
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(150.0, 30.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.set_width(150.0);
                                        ui.label(kit::strong(name));
                                    },
                                );
                                passwords::field(
                                    ui,
                                    password,
                                    &mut plan.show_passwords,
                                    300.0,
                                    "Automatic",
                                );
                            });
                            ui.add_space(2.0);
                        }
                    });
            }
        }
        let problem = self.problem(state);
        if let Some(problem) = &problem {
            ui.add_space(theme::SPACE_2);
            ui.label(RichText::new(problem).color(theme::WARNING));
        }
        problem.is_none()
    }

    fn start_run(&mut self, state: &State<'_>) {
        if self.problem(state).is_some() {
            return;
        }
        self.rows = self
            .plan
            .names
            .iter()
            .zip(&self.plan.accounts)
            .enumerate()
            .map(|(i, (name, choice))| Row {
                name: name.clone(),
                choice: *choice,
                password: self.plan.password(i),
                state: RowState::Waiting,
                warning: None,
            })
            .collect();
        tracing::info!(count = self.rows.len(), "setup: creating instances");
        self.refused = 0;
        self.note = None;
        self.step = Step::Create;
        self.reached = self.reached.max(Step::Create);
    }

    // -----------------------------------------------------------------------
    // Sign in and create.
    // -----------------------------------------------------------------------

    fn all_settled(&self) -> bool {
        self.sending.is_none()
            && self.rows.iter().all(|r| {
                matches!(
                    r.state,
                    RowState::Done | RowState::LeftOut | RowState::Failed(_)
                )
            })
    }

    /// Whether the instances are being made, sign-ins included.
    fn making(&self) -> bool {
        self.step == Step::Create && !self.all_settled()
    }

    fn create_page<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ui: &mut egui::Ui,
        window: &W,
    ) -> Option<Outcome> {
        let ctx = ui.ctx().clone();
        let mut outcome = None;
        if self.receive_sent(&ctx) {
            outcome = Some(Outcome::Refresh);
        }
        self.advance(&ctx);
        // The instances and how far each has got.
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
            for row in &self.rows {
                let (text, tone, pulse) = match &row.state {
                    RowState::Waiting => (format!("{} · waiting", row.name), Tone::Neutral, false),
                    RowState::SigningIn => (format!("{} · sign in", row.name), Tone::Accent, true),
                    RowState::Creating => (format!("{} · creating", row.name), Tone::Info, true),
                    RowState::Starting => (format!("{} · starting", row.name), Tone::Info, true),
                    RowState::Done if row.choice == Choice::Later => (
                        format!("{} · created, no account", row.name),
                        Tone::Success,
                        false,
                    ),
                    RowState::Done => (format!("{} · created", row.name), Tone::Success, false),
                    RowState::LeftOut => (format!("{} · left out", row.name), Tone::Neutral, false),
                    RowState::Failed(_) => (format!("{} · failed", row.name), Tone::Danger, false),
                };
                let pill = kit::status(ui, &text, tone, pulse);
                if let RowState::Failed(e) = &row.state {
                    pill.on_hover_text(e);
                } else if let Some(w) = &row.warning {
                    pill.on_hover_text(w);
                }
            }
        });
        ui.add_space(theme::SPACE_3);
        // Failures, with a way to try again.
        let mut retry = None;
        let mut leave_out = None;
        for (i, row) in self.rows.iter().enumerate() {
            if let RowState::Failed(e) = &row.state {
                ui.horizontal_wrapped(|ui| {
                    ui.label(RichText::new(format!("{}: {e}", row.name)).color(theme::DANGER));
                    if self.sending.is_none() && !self.signing_in() {
                        if kit::button(ui, Kind::Secondary, Some(Icon::Refresh), "Try again")
                            .clicked()
                        {
                            retry = Some(i);
                        }
                        if kit::button(ui, Kind::Ghost, None, "Leave out").clicked() {
                            leave_out = Some(i);
                        }
                    }
                });
            }
        }
        if let Some(i) = retry {
            self.rows[i].state = RowState::Waiting;
            self.refused = 0;
        }
        if let Some(i) = leave_out {
            self.rows[i].state = RowState::LeftOut;
        }
        if let Some(i) = self
            .rows
            .iter()
            .position(|r| r.state == RowState::SigningIn)
        {
            self.sign_in_page(ui, window, i);
        } else if self.all_settled() {
            let made = self
                .rows
                .iter()
                .filter(|r| r.state == RowState::Done)
                .count();
            ui.add_space(theme::SPACE_4);
            kit::callout(
                ui,
                if made == self.rows.len() {
                    Tone::Success
                } else {
                    Tone::Warning
                },
                &format!("{made} of {} instances created", self.rows.len()),
                |_| {},
            );
        } else {
            ui.add_space(theme::SPACE_4);
            // What the sign-in page's note says, while that page is hidden.
            let what = self.note.as_ref().map(|(text, _)| text.as_str());
            kit::loading(ui, what.unwrap_or("Creating the instances…"));
        }
        ctx.request_repaint_after(LOOK_EVERY);
        outcome
    }

    fn signing_in(&self) -> bool {
        self.rows.iter().any(|r| r.state == RowState::SigningIn)
    }

    /// Starts the next instance once nothing is being sent.
    fn advance(&mut self, ctx: &egui::Context) {
        if self.sending.is_some() || self.signing_in() {
            return;
        }
        let Some(i) = self.rows.iter().position(|r| r.state == RowState::Waiting) else {
            return;
        };
        match self.rows[i].choice {
            Choice::SignIn => {
                self.rows[i].state = RowState::SigningIn;
                self.halted = false;
                self.refused = 0;
                self.note = None;
                if self.login_used
                    && let Some(login) = &mut self.login
                {
                    login.next_account();
                    self.login_used = false;
                }
            }
            Choice::Saved(user_id) => self.send_add(ctx, i, Some(SignIn::Saved { user_id })),
            Choice::Later => self.send_add(ctx, i, Some(SignIn::Later)),
            Choice::Nothing => self.send_add(ctx, i, None),
        }
    }

    /// Creates instance `i` without waiting for a sign-in: Roblox is installed there
    /// and left signed out.
    fn skip_sign_in(&mut self, ctx: &egui::Context, i: usize) {
        self.rows[i].choice = Choice::Later;
        self.note = None;
        // Whatever the page signed in to is not used: the next one starts clean.
        self.login_used = true;
        self.send_add(ctx, i, Some(SignIn::Later));
    }

    fn send_add(&mut self, ctx: &egui::Context, i: usize, sign_in: Option<SignIn>) {
        let row = &mut self.rows[i];
        let roblox = match (sign_in, &self.plan.launcher) {
            (Some(sign_in), Some(launcher)) => Some(NewRoblox {
                launcher: launcher.clone(),
                sign_in,
            }),
            _ => None,
        };
        let request = Request::AddInstance {
            name: row.name.clone(),
            roblox,
            resolution: self.plan.resolution.resolution().ok(),
            password: row.password.clone(),
        };
        row.state = RowState::Creating;
        self.sending = Some((i, spawn(ctx, move || crate::service::change(request))));
    }

    /// Takes the service's answer; `true` when an instance was created or started.
    fn receive_sent(&mut self, ctx: &egui::Context) -> bool {
        let Some((i, rx)) = &self.sending else {
            return false;
        };
        let i = *i;
        let Ok(result) = rx.try_recv() else {
            return false;
        };
        self.sending = None;
        let row = &mut self.rows[i];
        match (&row.state, result) {
            (RowState::Starting, Ok(_)) => {
                row.state = RowState::Done;
                true
            }
            (RowState::Creating, Ok(warning)) => {
                tracing::info!(instance = row.name.as_str(), "setup: instance created");
                row.warning = warning;
                if row.choice == Choice::SignIn {
                    self.login_used = true;
                    self.note = None;
                }
                if row.choice == Choice::Nothing {
                    // Instances with Roblox start by themselves; this one is asked to.
                    row.state = RowState::Starting;
                    let request = Request::StartInstance {
                        name: row.name.clone(),
                    };
                    // Through `spawn`, so the window is woken when it is answered.
                    self.sending = Some((i, spawn(ctx, move || crate::service::change(request))));
                } else {
                    row.state = RowState::Done;
                }
                true
            }
            // Windows refused the chosen password: signing in again would not help.
            (RowState::Creating, Err(e))
                if row.password.is_some() && e.contains(PASSWORD_POLICY) =>
            {
                tracing::warn!(instance = row.name.as_str(), "setup: {e}");
                row.password = None;
                self.login_used |= row.choice == Choice::SignIn;
                row.state = RowState::Failed(format!(
                    "{e}. Try again gives it an automatic password instead"
                ));
                false
            }
            (_, Err(e)) if row.choice == Choice::SignIn && row.state == RowState::Creating => {
                if e.contains(REFUSED) && self.refused + 1 < REFUSALS_AT_MOST {
                    self.refused += 1;
                    tracing::warn!(
                        refused = self.refused,
                        "setup: Roblox refused the sign-in; looking again"
                    );
                    self.note = Some((
                        "Roblox did not accept that sign-in yet. Finish signing in on the page; \
                         NIM tries again once it shows you signed in."
                            .into(),
                        theme::WARNING,
                    ));
                    row.state = RowState::SigningIn;
                    if let Some(login) = &mut self.login {
                        login.start_over();
                    }
                } else {
                    tracing::warn!(instance = row.name.as_str(), "setup: adding failed: {e}");
                    self.note = Some((
                        format!(
                            "{e}. Try again, or skip it to create the instance without an account."
                        ),
                        theme::DANGER,
                    ));
                    self.halted = true;
                    row.state = RowState::SigningIn;
                }
                false
            }
            (_, Err(e)) => {
                tracing::warn!(instance = row.name.as_str(), "setup: failed: {e}");
                row.state = RowState::Failed(e);
                false
            }
            (_, Ok(_)) => false,
        }
    }

    /// After a failure that was not Roblox's refusal, say: takes the page's sign-in once
    /// more, the same one included.
    fn try_sign_in_again(&mut self) {
        self.halted = false;
        self.refused = 0;
        self.note = None;
        self.used.truncate(self.used_before);
        if let Some(login) = &mut self.login {
            login.start_over();
        }
    }

    fn sign_in_page<W: raw_window_handle::HasWindowHandle>(
        &mut self,
        ui: &mut egui::Ui,
        window: &W,
        i: usize,
    ) {
        let ctx = ui.ctx().clone();
        let total = self
            .rows
            .iter()
            .filter(|r| matches!(r.choice, Choice::SignIn | Choice::Later))
            .count();
        let number = self.rows[..=i]
            .iter()
            .filter(|r| matches!(r.choice, Choice::SignIn | Choice::Later))
            .count();
        let name = self.rows[i].name.clone();
        let mut skip = false;
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("Sign in to Roblox for {name}"))
                    .font(theme::semibold(14.0))
                    .color(theme::TEXT),
            );
            if total > 1 {
                kit::badge(ui, &format!("account {number} of {total}"), Tone::Accent);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if kit::button_enabled(
                    ui,
                    self.sending.is_none(),
                    Kind::Secondary,
                    None,
                    "Skip this one",
                )
                .on_hover_text(
                    "Creates this instance with Roblox installed, but no account signed in. \
                     You can sign in to Roblox inside it later.",
                )
                .clicked()
                {
                    skip = true;
                }
            });
        });
        let mut again = false;
        if let Some((text, colour)) = &self.note {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(*colour, text.as_str());
                again = self.halted
                    && kit::button(ui, Kind::Secondary, Some(Icon::Refresh), "Try again").clicked();
            });
        }
        if again {
            self.try_sign_in_again();
        }
        ui.add_space(theme::SPACE_1);
        if skip {
            self.skip_sign_in(&ctx, i);
            return;
        }
        let size = egui::vec2(ui.available_width(), ui.available_height() - 14.0)
            .max(egui::vec2(320.0, 240.0));
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        ui.painter()
            .rect_filled(rect.expand(1.0), theme::RADIUS, theme::WELL);
        ui.painter().rect_stroke(
            rect.expand(1.0),
            theme::RADIUS,
            egui::Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Outside,
        );
        let ppp = ctx.pixels_per_point();
        let pixels = egui::Rect::from_min_max(
            (rect.min.to_vec2() * ppp).to_pos2(),
            (rect.max.to_vec2() * ppp).to_pos2(),
        );
        if let Some(error) = &self.login_error {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                error,
                egui::FontId::proportional(14.0),
                theme::DANGER,
            );
            return;
        }
        if self.login.is_none() {
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "Opening Roblox's sign-in page…",
                egui::FontId::proportional(14.0),
                theme::TEXT_MUTED,
            );
            match Login::open(window, pixels, &ctx) {
                Ok(login) => {
                    self.login = Some(Box::new(login));
                    self.login_used = false;
                }
                Err(e) => {
                    tracing::warn!("{e}");
                    self.login_error = Some(e);
                }
            }
            return;
        }
        let Some(login) = &mut self.login else {
            return;
        };
        login.place(pixels);
        login::show_trouble(ui, rect, login);
        if self.sending.is_some() || self.halted {
            return;
        }
        let Some(cookies) = login.sign_in() else {
            return;
        };
        // Still the account handed over before (the page not cleared yet).
        let fresh: Vec<Secret> = cookies
            .into_iter()
            .filter(|c| !self.used.iter().any(|u| u == c.expose()))
            .collect();
        if fresh.is_empty() {
            login.start_over();
            return;
        }
        tracing::info!(
            instance = name.as_str(),
            "setup: signed in to Roblox; creating the instance"
        );
        self.used_before = self.used.len();
        self.used
            .extend(fresh.iter().map(|c| c.expose().to_owned()));
        self.note = Some((
            "Checking the sign-in with Roblox and creating the instance…".into(),
            theme::TEXT_MUTED,
        ));
        let mut fresh = fresh;
        let cookie = fresh.remove(0);
        self.send_add(
            &ctx,
            i,
            Some(SignIn::New {
                cookie,
                alternatives: fresh,
            }),
        );
    }

    // -----------------------------------------------------------------------
    // Finish.
    // -----------------------------------------------------------------------

    fn done_page(&self, ui: &mut egui::Ui, state: &State<'_>) -> Option<crate::fleet::Act> {
        let names: Vec<&str> = self
            .rows
            .iter()
            .filter(|r| r.state == RowState::Done)
            .map(|r| r.name.as_str())
            .collect();
        let mine: Vec<&InstanceStatus> = state
            .instances
            .iter()
            .filter(|i| names.is_empty() || names.contains(&i.name.as_str()))
            .collect();
        let ready = mine.iter().filter(|i| instance_ready(i)).count();
        if mine.is_empty() {
            ui.label(kit::muted("NIM is set up."));
            return None;
        }
        let all = ready == mine.len();
        let mut act = None;
        ui.label(
            RichText::new(if all {
                "Everything is ready."
            } else {
                "The instances are signing in and installing Roblox."
            })
            .color(theme::TEXT_BODY),
        );
        ui.add_space(theme::SPACE_4);
        egui::ScrollArea::vertical()
            .auto_shrink([false, true])
            .show(ui, |ui| {
                for instance in mine {
                    ui.horizontal(|ui| {
                        let (text, tone, pulse) = instance_phase(instance);
                        ui.allocate_ui_with_layout(
                            egui::vec2(180.0, 24.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.label(kit::strong(&instance.name));
                            },
                        );
                        kit::status(ui, &text, tone, pulse);
                        if let Some(user) = instance.roblox.as_ref().and_then(|r| r.user.as_ref()) {
                            ui.label(kit::muted(user.label()));
                        } else if instance.roblox.is_some() {
                            ui.label(kit::muted("no account"));
                        }
                    });
                    act = crate::fleet::installer_warning(ui, instance, false).or(act.take());
                    ui.add_space(theme::SPACE_1);
                }
            });
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        act
    }
}

/// The first step that needs the person, for a wizard opened plainly: the
/// welcome on a fresh PC, the service when it does not answer, Windows when a
/// host check is a problem, else planning more instances.
fn first_needed(state: &State<'_>) -> Step {
    match state.service {
        Err(_) if state.instances.is_empty() => Step::Welcome,
        Err(_) => Step::Service,
        Ok(_) if state.checks.iter().any(|c| c.level == CheckLevel::Problem) => Step::Windows,
        Ok(_) if state.instances.is_empty() => Step::Welcome,
        Ok(_) => Step::Plan,
    }
}

fn instance_ready(instance: &InstanceStatus) -> bool {
    let connected = instance.link == LinkStatus::Connected;
    let roblox = instance.roblox.as_ref().is_none_or(|r| {
        matches!(
            r.setup,
            SetupState::Ready | SetupState::NoTemplate | SetupState::Skipped
        )
    });
    connected && roblox
}

/// An instance's state in the wizard, in the words and sentence case the other
/// screens use for the same state.
fn instance_phase(instance: &InstanceStatus) -> (String, Tone, bool) {
    let sentence = |text: String| {
        let mut chars = text.chars();
        chars.next().map_or_else(String::new, |first| {
            first.to_uppercase().chain(chars).collect()
        })
    };
    if let Some(roblox) = &instance.roblox {
        match &roblox.setup {
            SetupState::Failed { error } => {
                return (format!("Setup failed: {error}"), Tone::Danger, false);
            }
            SetupState::InstallerFailed { .. } => {
                return ("Installer failed".into(), Tone::Danger, false);
            }
            SetupState::Downloading | SetupState::Installing => {
                return (sentence(roblox.setup.label()), Tone::Info, true);
            }
            _ => {}
        }
    }
    if let Some(activity) = instance.activity {
        return (activity.label().into(), Tone::Info, true);
    }
    match &instance.link {
        LinkStatus::Stopped => ("Stopped".into(), Tone::Neutral, false),
        LinkStatus::Queued => ("Waiting to sign in…".into(), Tone::Info, true),
        LinkStatus::Connecting => ("Connecting…".into(), Tone::Info, true),
        LinkStatus::Retrying { attempt, .. } => {
            (format!("Retrying ({attempt})"), Tone::Warning, true)
        }
        LinkStatus::Held { .. } => ("Not connected".into(), Tone::Warning, false),
        LinkStatus::Connected => match instance.roblox.as_ref().map(|r| &r.setup) {
            Some(SetupState::Waiting) => ("Signing in…".into(), Tone::Info, true),
            Some(SetupState::NoTemplate) => ("Not signed in".into(), Tone::Warning, false),
            Some(SetupState::Ready) => ("Ready".into(), Tone::Success, false),
            Some(SetupState::Skipped) => ("Without Roblox".into(), Tone::Neutral, false),
            None => ("Running".into(), Tone::Success, false),
            Some(other) => (sentence(other.label()), Tone::Info, true),
        },
    }
}

fn choice_label(choice: Choice, options: &RobloxOptions) -> String {
    match choice {
        Choice::SignIn => "Sign in to an account…".into(),
        Choice::Later => "Roblox, without an account".into(),
        Choice::Nothing => "No Roblox: just a Windows session".into(),
        Choice::Saved(id) => options
            .accounts
            .iter()
            .find(|a| a.id == id)
            .map_or_else(|| id.to_string(), |a| format!("{} (saved)", a.label())),
    }
}

/// A part of the window to draw in: `rect`, with `margin` left free around it.
fn inside(ui: &mut egui::Ui, rect: egui::Rect, margin: f32) -> egui::Ui {
    ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect.shrink(margin))
            .layout(egui::Layout::top_down(egui::Align::Min)),
    )
}

/// A check of the PC, with a line under it.
fn check_row(ui: &mut egui::Ui, tone: Tone, title: &str, value: &str, note: &str) {
    kit::check_row(ui, tone, title, value, note, 0.0, |_| {});
    ui.add_space(theme::SPACE_1);
    kit::divider(ui);
    ui.add_space(theme::SPACE_1);
}

fn status_line(ui: &mut egui::Ui, tone: Tone, text: &str) {
    ui.horizontal(|ui| {
        kit::dot(ui, tone);
        ui.label(kit::strong(text));
    });
}

/// The manager window's handle, for the UAC prompt to belong to.
pub fn owner_window<W: raw_window_handle::HasWindowHandle>(window: &W) -> Option<isize> {
    match window.window_handle().ok()?.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_problem_blocks_setup_until_it_was_tried_again() {
        // The first time: only Try again.
        assert_eq!(gate(true, false, false), Gate::Blocked { anyway: false });
        assert_eq!(gate(true, true, false), Gate::Working);
        // Tried, and still there.
        assert_eq!(gate(true, false, true), Gate::Blocked { anyway: true });
        // Fixed, whatever came before.
        assert_eq!(gate(false, false, true), Gate::Open);
        // Not while a fix is under way.
        assert_eq!(gate(false, true, true), Gate::Working);
    }

    #[test]
    fn what_a_fix_leaves_decides_whether_to_go_on_anyway() {
        let ctx = egui::Context::default();
        let mut wizard = Wizard::open(&ctx);
        for blocked in [true, false] {
            let (tx, rx) = std::sync::mpsc::channel();
            wizard.fix_rx = Some(rx);
            assert!(wizard.busy());
            tx.send(Fixed {
                error: blocked.then(|| "TermService stopped".to_owned()),
                blocked,
            })
            .unwrap();
            assert!(matches!(wizard.receive(&ctx), Outcome::Refresh));
            assert_eq!(wizard.fix_failed, blocked);
            assert_eq!(wizard.fix_error.is_some(), blocked);
        }
    }

    #[test]
    fn only_problems_block() {
        let check = |level| HostCheck {
            id: "x".into(),
            title: "x".into(),
            level,
            detail: String::new(),
            fixable: false,
        };
        assert!(!has_problem(&[
            check(CheckLevel::Ok),
            check(CheckLevel::Advice)
        ]));
        assert!(has_problem(&[
            check(CheckLevel::Ok),
            check(CheckLevel::Problem)
        ]));
    }

    #[test]
    fn names_skip_taken_ones_and_keep_edits() {
        let mut plan = Plan {
            count: 3,
            ..Plan::default()
        };
        plan.refresh_names(&["roblox-2".to_owned()]);
        assert_eq!(plan.names, ["roblox-1", "roblox-3", "roblox-4"]);
        assert_eq!(plan.accounts, [Choice::SignIn; 3]);
        plan.names[0] = "main".into();
        plan.count = 4;
        plan.refresh_names(&[]);
        assert_eq!(plan.names[0], "main", "an edit survives a new count");
        assert_eq!(plan.names.len(), 4);
        plan.prefix = "demo".into();
        plan.refresh_names(&[]);
        assert_eq!(plan.names, ["demo-1", "demo-2", "demo-3", "demo-4"]);
    }

    #[test]
    fn plans_with_bad_or_taken_names_are_refused() {
        let mut plan = Plan {
            count: 2,
            launcher: Some("corestrap".into()),
            ..Plan::default()
        };
        plan.refresh_names(&[]);
        assert_eq!(plan.problem(&[]), None);
        assert!(plan.problem(&["roblox-1".into()]).is_some());
        plan.names[1] = "roblox-1".into();
        assert!(plan.problem(&[]).is_some(), "twice in one plan");
        plan.names[1] = "Bad".into();
        assert!(plan.problem(&[]).is_some());
        plan.names[1] = "ok-2".into();
        plan.launcher = None;
        assert!(plan.problem(&[]).is_some(), "Roblox needs a launcher");
        plan.accounts.fill(Choice::Nothing);
        assert_eq!(plan.problem(&[]), None, "no launcher needed without Roblox");
    }

    #[test]
    fn a_skipped_sign_in_still_creates_the_instance() {
        let ctx = egui::Context::default();
        let mut wizard = Wizard::open(&ctx);
        wizard.plan.launcher = Some("roblox".into());
        wizard.step = Step::Create;
        for name in ["roblox-1", "roblox-2"] {
            wizard.rows.push(Row {
                name: name.into(),
                choice: Choice::SignIn,
                password: None,
                state: RowState::Waiting,
                warning: None,
            });
        }
        wizard.advance(&ctx);
        assert_eq!(wizard.rows[0].state, RowState::SigningIn);
        let answer = |wizard: &mut Wizard, result| {
            let (tx, rx) = std::sync::mpsc::channel();
            wizard.sending = Some((0, rx));
            tx.send(result).unwrap();
            wizard.receive_sent(&ctx)
        };

        wizard.skip_sign_in(&ctx, 0);
        assert_eq!(wizard.rows[0].state, RowState::Creating);
        assert!(wizard.sending.is_some(), "the service is asked to make it");

        // Failing, it can be tried again as it is: there is no sign-in to repeat.
        assert!(!answer(&mut wizard, Err("no".into())));
        assert!(matches!(wizard.rows[0].state, RowState::Failed(_)));
        wizard.rows[0].state = RowState::Creating;
        assert!(answer(&mut wizard, Ok(None)));
        assert_eq!(wizard.rows[0].state, RowState::Done);

        wizard.advance(&ctx);
        assert_eq!(wizard.rows[1].state, RowState::SigningIn, "then the next");
    }

    /// Windows Home users' logs show the same sign-in sent up to 207 times, about once
    /// a second, each add failing with this.
    #[test]
    fn a_failed_add_waits_for_the_person() {
        let ctx = egui::Context::default();
        let mut wizard = Wizard::open(&ctx);
        wizard.step = Step::Create;
        wizard.rows.push(Row {
            name: "roblox-1".into(),
            choice: Choice::SignIn,
            password: None,
            state: RowState::Creating,
            warning: None,
        });
        wizard.used = vec!["earlier".into(), "this one".into()];
        wizard.used_before = 1;
        let (tx, rx) = std::sync::mpsc::channel();
        wizard.sending = Some((0, rx));
        tx.send(Err(
            "No mapping between account names and security IDs was done. (0x80070534)".into(),
        ))
        .unwrap();

        assert!(!wizard.receive_sent(&ctx));

        assert!(wizard.halted, "nothing is sent again by itself");
        assert!(wizard.sending.is_none());
        wizard.try_sign_in_again();
        assert!(!wizard.halted);
        assert_eq!(wizard.used, ["earlier"], "the same sign-in may go again");
    }

    #[test]
    fn passwords_are_automatic_unless_chosen() {
        let secret = |text: &str| Secret::new(text.to_owned());
        let mut plan = Plan {
            count: 2,
            ..Plan::default()
        };
        plan.refresh_names(&[]);
        assert_eq!(plan.password(0), None);
        assert_eq!(plan.password_problem(), None);

        plan.password_mode = PasswordMode::Shared;
        assert!(plan.password_problem().is_some(), "nothing typed yet");
        plan.shared_password = secret("long enough");
        assert_eq!(plan.password_problem(), None);
        assert_eq!(plan.password(1), Some(secret("long enough")));

        plan.password_mode = PasswordMode::Each;
        plan.own_passwords[1] = secret("short");
        assert_eq!(plan.password(0), None, "left empty: automatic");
        assert!(plan.password_problem().unwrap().starts_with("roblox-2"));
        plan.own_passwords[1] = secret("its own one");
        assert_eq!(plan.password_problem(), None);
        assert_eq!(plan.password(1), Some(secret("its own one")));
    }

    #[test]
    fn room_is_set_by_the_tightest_resource() {
        let mut pc = PcFacts {
            memory: (32.0 * GIB) as u64,
            ..PcFacts::default()
        };
        assert_eq!(room_for(&pc), Some(8));
        pc.gpus.push(nim_win::pc::Gpu {
            name: "card".into(),
            vram: (4.0 * GIB) as u64,
            vendor: 0x1002,
        });
        assert_eq!(room_for(&pc), Some(3));
        pc.gpus[0].vram = (16.0 * GIB) as u64;
        pc.gpus[0].vendor = 0x10DE;
        assert_eq!(room_for(&pc), Some(7));
    }
}
