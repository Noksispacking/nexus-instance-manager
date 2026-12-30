//! `nexus-instance-manager-service`'s command line: install and uninstall, the settings it
//! shows and sets in service.toml, the reports, and the development commands
//! that ask the running service over its pipe.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use nim_core::protocol::{MAX_EVENTS, MAX_RECORD_SECONDS, MAX_REPORT_HOURS, Request, Response};
use nim_core::video::Graphics;
use nim_core::{SERVICE_DESCRIPTION, SERVICE_DISPLAY_NAME, SERVICE_NAME, security};
use nim_store::{ConfigStore, ServiceConfig};
use nim_win::security::{SecurityDescriptor, current_user_sid, is_elevated};
use nim_win::{paths, scm};

use crate::serve::{config_path, run};

type BoxError = Box<dyn std::error::Error>;

const USAGE: &str = "\
usage: nexus-instance-manager-service <command>

    --version   print this program's version

commands:
    install [--user <SID>] [--restart] [--result <file>] [--restore-point-made]
                copy nexus-instance-manager-service.exe, nexus-instance-manager-setup.exe, nexus-instance-manager-agent.exe and nexus-instance-manager.exe from
                this program's folder into %ProgramFiles%\\nexus-instance-manager (only administrators may
                change it), then register and start the service from there, noting the
                current Windows user or the one given as its first user (elevated;
                every other person on the PC may use it too). An existing service is
                pointed there and started; it is restarted only if it ran another
                program, a program changed, or --restart. --result writes ok or the
                error to <file>, for the manager's setup wizard. A first install makes a
                System Restore point before anything else, and stops if Windows makes
                none (System Protection may be off); --restore-point-made says that the
                installer just made it, or that the person goes on without one
    uninstall [--all | --remove-instances --remove-settings --remove-history
               --restore-windows]
                stop and remove the service, undo the Remote Desktop patch and the
                console automatic logon, and delete the programs; everything else is
                kept (elevated). Asks before it deletes more. Windows' Installed apps
                opens the same as a wizard (nexus-instance-manager.exe --uninstall).
                --remove-instances also deletes every instance: its nim-* Windows
                account, rights and profile, the stored passwords, Roblox sign-ins and
                keys, the downloads, instances.toml and %PUBLIC%\\nexus-instance-manager.
                --remove-settings also deletes the service's and the manager's settings.
                --remove-history also deletes the history, the logs and the manager's
                copies of files from instances.
                --restore-windows also puts the Windows settings NIM changed back.
                --all does all of these
    diagnose    print the running service's read-only diagnostic report of the Remote
                Desktop host as JSON: Windows, termsrv.dll (structure, version, hash,
                signature), the Remote Desktop services, the sessions, the host checks
                and findings. Nothing is changed
    report [h]  print the soak report for the last h hours (default 24)
    events [h]  print the events of the last h hours, oldest first (default 24)
    graphics [mode]
                show or set how sessions send their screens: bitmaps, pipeline or h264
                (the default; setting it needs an elevated prompt and a service restart)
    autologon [<instance>|off|status]
                sign the console in as an instance automatically at boot, its
                password kept in the LSA secret Winlogon reads (DefaultPassword)
                instead of the registry in plain text; off puts Winlogon's values
                back; status shows what Windows is set to do (through the service;
                status sees the LSA secret only from an elevated prompt)
    dev-tools [on|off]
                show or set whether run-in is allowed (setting it needs an elevated
                prompt and a service restart)
    trusted-clients [add|remove <exe>]
                list, or (elevated, then restart the service) add or remove, programs
                outside %ProgramFiles%\\nexus-instance-manager the service answers on its pipe; for
                development, such as a manager run from target\\release
    gpu-compose [on|off]
                show or set whether H.264 is decoded and composed on the GPU (with
                graphics h264; setting it needs an elevated prompt and a service restart)
    capture-agent [on|off]
                show or set whether each instance's screen is captured on the GPU
                inside its session (nexus-instance-manager-agent.exe, installed with the service), instead of
                through Remote Desktop's encoder (needs an elevated prompt and a
                service restart)
    rdp-patch [on|off]
                show or set whether the Remote Desktop patch (TermWrap) is kept applied;
                off puts Windows' own Remote Desktop back, and instances then cannot run
                on editions that need the patch (setting it needs an elevated prompt and
                a service restart; the manager's This PC > Checks needs neither)
    suppress <instance> on|off
                development: ask Windows to stop (on) or resume (off) sending the
                instance's screen over RDP (needs dev-tools on; not kept across restarts)
    run-in <instance> <program> [args...]
                development: copy a program to %PUBLIC%\\nexus-instance-manager\\run and start it inside the
                instance's session as its account (needs dev_tools = true in service.toml)
    record <instance> [seconds]
                development: reconnect the instance and save the H.264 stream it receives
                for that long (default 10) from its first key frame, under
                %ProgramData%\\nexus-instance-manager\\captures (needs dev-tools on and graphics h264)
    roblox-template <file>
                use a template of Roblox's saved sign-in, so new instances open Roblox signed in
                (elevated; no restart needed)
    video-backends
                list the GPUs and the Media Foundation video decoders and encoders
                Windows offers for H.264, HEVC and AV1
    run         entry point used by the Service Control Manager";

pub fn main() -> ExitCode {
    if matches!(
        std::env::args().nth(1).as_deref(),
        Some("--version" | "-V" | "version")
    ) {
        println!(
            "nexus-instance-manager-service {}",
            env!("CARGO_PKG_VERSION")
        );
        return ExitCode::SUCCESS;
    }
    let result = match std::env::args().nth(1).as_deref() {
        Some("install") => install_command(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("uninstall") => crate::uninstall::run(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("diagnose") => diagnose(),
        Some("report") => report(std::env::args().nth(2).as_deref()),
        Some("events") => events(std::env::args().nth(2).as_deref()),
        Some("graphics") => graphics(std::env::args().nth(2).as_deref()),
        Some("autologon") => autologon(std::env::args().nth(2).as_deref()),
        Some("dev-tools") => dev_tools(std::env::args().nth(2).as_deref()),
        Some("trusted-clients") => trusted_clients(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("gpu-compose") => gpu_compose(std::env::args().nth(2).as_deref()),
        Some("capture-agent") => capture_agent(std::env::args().nth(2).as_deref()),
        Some("rdp-patch") => rdp_patch(std::env::args().nth(2).as_deref()),
        Some("suppress") => suppress(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("run-in") => run_in(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("record") => record(&std::env::args().skip(2).collect::<Vec<_>>()),
        Some("roblox-template") => roblox_template(std::env::args().nth(2).as_deref()),
        Some("video-backends") => {
            print!("{}", nim_win::codecs::probe());
            print_session_graphics();
            Ok(())
        }
        // Not in the usage text: only `room::check` starts it.
        Some(crate::room::HOLD_COMMAND) => {
            crate::room::hold();
            Ok(())
        }
        Some("run") => run(),
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// `nexus-instance-manager-service roblox-template <file>`.
fn roblox_template(file: Option<&str>) -> Result<(), BoxError> {
    let file = file
        .ok_or("usage: nexus-instance-manager-service roblox-template <template-<account>.json>")?;
    require_elevation()?;
    let path = crate::roblox::import_template(&paths::service_data_dir()?, Path::new(file))?;
    println!(
        "Template in place: {}\nInstances set up from now on open Roblox signed in; running instances that are installed but not signed in are signed in within a few seconds.",
        path.display()
    );
    Ok(())
}

/// `nexus-instance-manager-service autologon [<instance>|off|status]`: saves `console_autologon`
/// in `service.toml` and applies it now through the service (which writes the
/// LSA secret and Winlogon's key). The password itself is never printed.
fn autologon(mode: Option<&str>) -> Result<(), BoxError> {
    let dir = paths::service_data_dir()?;
    let store = ConfigStore::new(config_path(&dir));
    match mode {
        Some("status") | None => {}
        Some("off") => set_console_autologon(None)?,
        Some(name) => set_console_autologon(Some(name.to_owned()))?,
    }
    print_autologon(&store);
    Ok(())
}

fn set_console_autologon(instance: Option<String>) -> Result<(), BoxError> {
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service autologon")?;
    match client.call(&Request::SetConsoleAutoLogon { instance })? {
        Response::Done { warning } => {
            if let Some(warning) = warning {
                println!("{warning}");
            }
            Ok(())
        }
        Response::Error { message } => Err(message.into()),
        _ => Err("unexpected reply from the NIM service".into()),
    }
}

fn print_autologon(store: &ConfigStore) {
    let configured = store
        .load()
        .ok()
        .and_then(|loaded| loaded.config.console_autologon);
    println!(
        "Console automatic logon: {}",
        match &configured {
            Some(name) => format!("on, as instance {name}"),
            None => "off".into(),
        }
    );
    // Winlogon's registry values are readable by anyone; the secret needs
    // administrator or SYSTEM rights (an unelevated prompt sees an error).
    let values = nim_win::autologon::read();
    println!(
        "AutoAdminLogon: {}",
        if values.auto_admin_logon.as_deref() == Some("1") {
            "1"
        } else {
            "not on"
        }
    );
    if let Some(user) = &values.default_user_name {
        println!("DefaultUserName: {user}");
    }
    if let Some(domain) = &values.default_domain_name {
        println!("DefaultDomainName: {domain}");
    }
    let secret = match nim_win::lsa::read_secret(nim_win::autologon::SECRET) {
        Ok(Some(_)) => "set".to_owned(),
        Ok(None) => "not set".to_owned(),
        Err(e) => format!("could not be read ({e}); run elevated"),
    };
    println!("LSA secret {}: {secret}", nim_win::autologon::SECRET);
    println!(
        "DefaultPassword in the registry: {}",
        match &values.default_password {
            Some(_) => "set (plain text)",
            None => "not set",
        }
    );
}

/// The policy values that decide whether sessions render on the graphics card
/// (`nexus-instance-manager-service video-backends`, after the GPUs and codecs).
fn print_session_graphics() {
    let key = nim_core::performance::POLICY_KEY;
    let gpu_rendering = nim_win::registry::read_dword(key, "bEnumerateHWBeforeSW");
    let wddm = nim_win::registry::read_dword(key, nim_core::performance::WDDM_DRIVER);
    let disable = nim_win::registry::read_dword(key, nim_core::performance::DISABLE_WDDM_DRIVER);
    let on_off = |value: Option<u32>, dflt: &str| match value {
        Some(1) => "on (1)".to_owned(),
        Some(0) => "off (0)".to_owned(),
        Some(other) => format!("set ({other})"),
        None => format!("not set ({dflt})"),
    };
    println!("\nSession graphics");
    println!(
        "  GPU rendering in sessions (bEnumerateHWBeforeSW): {}",
        on_off(gpu_rendering, "Windows chooses the card")
    );
    println!(
        "  WDDM display driver (fEnableWddmDriver): {}",
        on_off(wddm, "on")
    );
    println!(
        "  DisableWddmDriver override: {}",
        match disable {
            Some(value) => format!("set ({value})"),
            None => "not set".into(),
        }
    );
}

pub(crate) fn require_elevation() -> Result<(), BoxError> {
    if is_elevated() {
        Ok(())
    } else {
        Err("run this from an elevated prompt".into())
    }
}

/// `nexus-instance-manager-service install [--user <SID>] [--restart] [--result <file>]
/// [--restore-point-made]`.
fn install_command(args: &[String]) -> Result<(), BoxError> {
    let mut user = None;
    let mut restart = false;
    let mut restore_point_made = false;
    let mut result_file = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--user" => user = Some(args.next().ok_or("--user needs a SID")?.clone()),
            "--restart" => restart = true,
            "--restore-point-made" => restore_point_made = true,
            "--result" => {
                result_file = Some(PathBuf::from(args.next().ok_or("--result needs a file")?))
            }
            other => return Err(format!("unknown install option {other}").into()),
        }
    }
    let result = install(user, restart, restore_point_made);
    if let Some(file) = result_file {
        let text = match &result {
            Ok(()) => "ok".to_string(),
            Err(e) => format!("error: {e}"),
        };
        if let Err(e) = std::fs::write(&file, text) {
            eprintln!("cannot write {}: {e}", file.display());
        }
    }
    result
}

fn install(user: Option<String>, restart: bool, restore_point_made: bool) -> Result<(), BoxError> {
    require_elevation()?;
    let sid = match user {
        Some(sid) if is_sid(&sid) => sid,
        Some(sid) => return Err(format!("{sid} is not a SID").into()),
        None => current_user_sid()?,
    };
    let first_install = crate::restore_point::is_first_install()?;
    if first_install {
        for folder in [paths::service_data_dir()?, paths::old_service_data_dir()?] {
            check_data_folder(&folder)?;
        }
    }
    // Before anything changes; without one the install ends here.
    if !restore_point_made && first_install {
        println!("Making a System Restore point...");
        println!("{}", crate::restore_point::create()?);
    }
    // First, so that nothing else has changed if a program is missing.
    let Programs {
        service: exe,
        copied,
        in_place,
    } = install_programs()?;
    if crate::moved::take_over_data()? {
        println!("Moved the settings and instances from the old folder.");
    }
    let dir = paths::service_data_dir()?;
    std::fs::create_dir_all(dir.join("logs"))?;
    // An install over an existing one keeps its settings, and everyone who uses NIM.
    let store = ConfigStore::new(config_path(&dir));
    let mut config = store.load().map(|l| l.config).unwrap_or_default();
    config.installed_by(&sid);
    // Before anything is written there: until then every local user may.
    SecurityDescriptor::from_sddl(&security::data_folder_sddl(&config.all_users()))?
        .apply_to_path(&dir)?;
    let existed = store.path().exists();
    // The settings may be left from an install whose changes to Windows were put back.
    if (!existed || first_install)
        && let Err(e) = crate::host_before::save(&dir, &config)
    {
        println!("Could not note the Windows settings as they are, for uninstalling: {e}");
    }
    store.update(|config| config.installed_by(&sid))?;

    crate::moved::take_over_patch();
    // Before the service starts: if it cannot, NIM can still be uninstalled. The
    // installer, which put the programs in place, has written the entry itself.
    if !(in_place && crate::uninstall::is_in_installed_apps())
        && let Err(e) = crate::uninstall::list_in_installed_apps()
    {
        println!("Could not add Nexus Instance Manager to Windows' Installed apps: {e}");
    }
    crate::uninstall::forget_old_entry();
    crate::moved::remove_old_service()?;
    let command_line = format!("\"{}\" run", exe.display());
    let outcome = scm::install(
        &scm::ServiceSpec {
            name: SERVICE_NAME,
            display_name: SERVICE_DISPLAY_NAME,
            description: SERVICE_DESCRIPTION,
            command_line: &command_line,
        },
        // New programs run only once it restarts.
        restart || copied,
    )?;
    crate::moved::clean_up();
    crate::moved::clean_up_old_names();
    if let Err(e) = crate::moved::update_shortcut() {
        println!("Could not update the Start menu shortcut: {e}");
    }
    let what = match outcome {
        scm::Installed::Created => "Installed and started",
        scm::Installed::Started => "Updated and started",
        scm::Installed::Restarted => "Updated and restarted",
        scm::Installed::AlreadyRunning => "Already running",
    };
    println!("{what}: {SERVICE_DISPLAY_NAME}.");
    println!(
        "Programs: {}{}",
        exe.parent().unwrap_or(Path::new("")).display(),
        if copied { " (updated)" } else { "" }
    );
    println!("Installed for: {sid} (every other person on this PC may use it too)");
    println!("Settings and logs: {}", dir.display());
    Ok(())
}

/// Refuses a data folder that was there before NIM's first install, unless an
/// administrator made it (an earlier installation, say). Every local user may make
/// folders in ProgramData, and whoever owns one can change who may write in it: the
/// service would take its settings, and the updates it runs as SYSTEM, from them.
fn check_data_folder(folder: &Path) -> Result<(), BoxError> {
    let link = match std::fs::symlink_metadata(folder) {
        Ok(found) => found.file_type().is_symlink(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("cannot check {}: {e}", folder.display()).into()),
    };
    let owner = nim_win::security::owner_of_path(folder)
        .map_err(|e| format!("cannot tell who owns {}: {e}", folder.display()))?;
    if !link && may_own_data(&owner, &current_user_sid()?) {
        return Ok(());
    }
    Err(format!(
        "{} was there already, and not made by an administrator. Look at what is in it, \
         delete or rename it, and install again",
        folder.display()
    )
    .into())
}

/// Whether `owner` is SYSTEM, the Administrators or `installing`, the elevated user who
/// installs NIM.
fn may_own_data(owner: &str, installing: &str) -> bool {
    [
        security::SYSTEM_SID,
        security::ADMINISTRATORS_SID,
        installing,
    ]
    .contains(&owner)
}

/// What `install_programs` found or did.
struct Programs {
    /// The installed service.
    service: PathBuf,
    /// A program the service runs changed.
    copied: bool,
    /// This program runs from the installed folder: the programs were there already,
    /// put there by the installer or an earlier install.
    in_place: bool,
}

/// Copies the programs in `paths::INSTALLED_PROGRAMS` (nexus-instance-manager-service.exe,
/// nexus-instance-manager-setup.exe, nexus-instance-manager-agent.exe and nexus-instance-manager.exe) from this program's folder into `%ProgramFiles%\nexus-instance-manager`, which only administrators can
/// change, so the service (running as SYSTEM) never runs a program an
/// unelevated user could replace. Run from that folder, as the installer does once it has
/// put the programs there, it copies nothing.
fn install_programs() -> Result<Programs, BoxError> {
    let exe = std::env::current_exe()?;
    let source = exe.parent().ok_or("this program has no folder")?;
    let target = paths::install_dir()?;
    std::fs::create_dir_all(&target)?;
    SecurityDescriptor::from_sddl(security::PROGRAM_FOLDER_SDDL)?.apply_to_path(&target)?;
    let service = target.join(paths::INSTALLED_PROGRAMS[0]);
    remove_old_copies(&target);
    if paths::same_folder(source, &target) {
        return Ok(Programs {
            service,
            copied: false,
            in_place: true,
        });
    }
    for name in paths::INSTALLED_PROGRAMS {
        if !source.join(name).is_file() {
            return Err(format!(
                "{name} is missing from {}: nexus-instance-manager-service.exe, nexus-instance-manager-setup.exe, nexus-instance-manager-agent.exe \
                 and nexus-instance-manager.exe must be in one folder",
                source.display()
            )
            .into());
        }
    }
    let mut changed = false;
    for name in paths::INSTALLED_PROGRAMS {
        let (from, to) = (source.join(name), target.join(name));
        if same_file(&from, &to) {
            continue;
        }
        if to.exists() {
            // A running program cannot be overwritten, but it can be renamed;
            // the old copy is deleted by the next install.
            set_aside(&to)?;
        }
        std::fs::copy(&from, &to)?;
        // A new manager needs no service restart.
        changed |= name != paths::MANAGER_EXE;
    }
    Ok(Programs {
        service,
        copied: changed,
        in_place: false,
    })
}

/// Whether `a` and `b` have the same size and time of last change (a copy keeps
/// the time).
fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => {
            a.len() == b.len()
                && a.modified().ok().is_some()
                && a.modified().ok() == b.modified().ok()
        }
        _ => false,
    }
}

/// Renames `path` to a free `<name>.<n>.old` beside it.
fn set_aside(path: &Path) -> Result<(), BoxError> {
    let name = path
        .file_name()
        .ok_or("no file name")?
        .to_string_lossy()
        .into_owned();
    for n in 0..100 {
        let old = path.with_file_name(format!("{name}.{n}.old"));
        if !old.exists() {
            std::fs::rename(path, &old)?;
            return Ok(());
        }
    }
    Err(format!("cannot set {} aside: too many old copies", path.display()).into())
}

/// Deletes the `.old` copies earlier installs set aside, where nothing runs them.
fn remove_old_copies(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().ends_with(".old") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// A string SID such as `S-1-5-21-…-1001`.
fn is_sid(text: &str) -> bool {
    text.strip_prefix("S-1-").is_some_and(|rest| {
        !rest.is_empty()
            && rest
                .split('-')
                .all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
    })
}

fn parse_hours(hours: Option<&str>) -> Result<u32, BoxError> {
    match hours {
        None => Ok(24),
        Some(text) => Ok(text
            .parse::<u32>()
            .ok()
            .filter(|h| (1..=MAX_REPORT_HOURS).contains(h))
            .ok_or(format!(
                "hours must be a whole number from 1 to {MAX_REPORT_HOURS}"
            ))?),
    }
}

/// `nexus-instance-manager-service diagnose`: asks the running service, which can read what a
/// normal user may not.
fn diagnose() -> Result<(), BoxError> {
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service diagnose")?;
    match client.call(&Request::Diagnose)? {
        Response::Diagnostics(report) => {
            println!("{}", serde_json::to_string_pretty(&report)?);
            Ok(())
        }
        _ => Err("unexpected reply from the NIM service".into()),
    }
}

fn report(hours: Option<&str>) -> Result<(), BoxError> {
    let hours = parse_hours(hours)?;
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service report")?;
    match client.call(&Request::Report { hours })? {
        Response::Report(report) => {
            print!("{}", nim_core::history::render_text(&report));
            Ok(())
        }
        _ => Err("unexpected reply from the NIM service".into()),
    }
}

fn events(hours: Option<&str>) -> Result<(), BoxError> {
    use nim_core::history::utc;
    let hours = parse_hours(hours)?;
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service events")?;
    let Response::Events { events } = client.call(&Request::Events { limit: MAX_EVENTS })? else {
        return Err("unexpected reply from the NIM service".into());
    };
    let since = crate::history::now_ms() - i64::from(hours) * 3_600_000;
    let shown: Vec<_> = events.iter().rev().filter(|e| e.at_ms >= since).collect();
    if events.len() == MAX_EVENTS as usize && shown.len() == events.len() {
        println!("(only the newest {MAX_EVENTS} events are kept in this list)");
    }
    for event in shown {
        println!(
            "{}  {:<15}  {}",
            utc(event.at_ms),
            event.instance.as_deref().unwrap_or("service"),
            event.describe()
        );
    }
    Ok(())
}

fn graphics(mode: Option<&str>) -> Result<(), BoxError> {
    let store = ConfigStore::new(config_path(&paths::service_data_dir()?));
    let config = store.load()?.config;
    let Some(mode) = mode else {
        println!("{}", config.graphics);
        return Ok(());
    };
    let names: Vec<&str> = Graphics::ALL.iter().map(|g| g.name()).collect();
    let graphics = Graphics::parse(mode)
        .ok_or_else(|| format!("graphics must be one of: {}", names.join(", ")))?;
    require_elevation()?;
    store.update(|c| c.graphics = graphics)?;
    println!(
        "Graphics set to {graphics}. Restart the service to use it: Restart-Service {SERVICE_NAME}"
    );
    Ok(())
}

fn suppress(args: &[String]) -> Result<(), BoxError> {
    let suppressed = match args {
        [_, on] if on == "on" => true,
        [_, off] if off == "off" => false,
        _ => return Err("usage: nexus-instance-manager-service suppress <instance> on|off".into()),
    };
    let name = &args[0];
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service suppress")?;
    match client.call(&Request::SetOutput {
        name: name.clone(),
        suppressed,
    })? {
        Response::Done { .. } => {
            println!(
                "{name}: Windows was asked to {} sending its screen.",
                if suppressed { "stop" } else { "resume" }
            );
            Ok(())
        }
        Response::Error { message } => Err(message.into()),
        _ => Err("unexpected reply from the NIM service".into()),
    }
}

fn dev_tools(setting: Option<&str>) -> Result<(), BoxError> {
    toggle(
        "dev-tools",
        "Development tools",
        setting,
        |c| &mut c.dev_tools,
        |_, _| "",
    )
}

fn rdp_patch(setting: Option<&str>) -> Result<(), BoxError> {
    toggle(
        "rdp-patch",
        "Remote Desktop patch",
        setting,
        |c| &mut c.rdp_patch,
        |_, _| "",
    )
}

fn trusted_clients(args: &[String]) -> Result<(), BoxError> {
    let store = ConfigStore::new(config_path(&paths::service_data_dir()?));
    let config = store.load()?.config;
    match args {
        [] => {
            if config.trusted_clients.is_empty() {
                println!(
                    "None: only programs in {} are answered.",
                    paths::install_dir()?.display()
                );
            }
            for program in &config.trusted_clients {
                println!("{}", program.display());
            }
            return Ok(());
        }
        [verb, program] if verb == "add" => {
            let program = std::path::absolute(program)?;
            if !program.is_file() {
                return Err(format!("{} is not a file", program.display()).into());
            }
            require_elevation()?;
            store.update(|c| {
                if !c
                    .trusted_clients
                    .iter()
                    .any(|p| paths::same_folder(p, &program))
                {
                    c.trusted_clients.push(program);
                }
            })?;
        }
        [verb, program] if verb == "remove" => {
            require_elevation()?;
            let program = std::path::absolute(program)?;
            store.update(|c| {
                c.trusted_clients
                    .retain(|p| !paths::same_folder(p, &program));
            })?;
        }
        _ => return Err("trusted-clients takes nothing, add <exe> or remove <exe>".into()),
    }
    println!("Saved. Restart the service to apply: Restart-Service {SERVICE_NAME}");
    Ok(())
}

fn gpu_compose(setting: Option<&str>) -> Result<(), BoxError> {
    toggle(
        "gpu-compose",
        "GPU composing",
        setting,
        |c| &mut c.gpu_compose,
        |config, on| {
            if on && config.graphics != Graphics::H264 {
                " It only applies with graphics h264."
            } else {
                ""
            }
        },
    )
}

fn capture_agent(setting: Option<&str>) -> Result<(), BoxError> {
    toggle(
        "capture-agent",
        "In-session capture",
        setting,
        |c| &mut c.capture_agent,
        |_, _| "",
    )
}

/// `nexus-instance-manager-service <command> [on|off]`: prints a service.toml switch, or sets it
/// (elevated) for the service's next start and says so as "<what> on." plus
/// `note`'s words about the settings it was saved with.
fn toggle(
    command: &str,
    what: &str,
    setting: Option<&str>,
    field: fn(&mut ServiceConfig) -> &mut bool,
    note: fn(&ServiceConfig, bool) -> &'static str,
) -> Result<(), BoxError> {
    let store = ConfigStore::new(config_path(&paths::service_data_dir()?));
    let mut config = store.load()?.config;
    let label = |on: bool| if on { "on" } else { "off" };
    let on = match setting {
        None => {
            println!("{}", label(*field(&mut config)));
            return Ok(());
        }
        Some("on") => true,
        Some("off") => false,
        Some(_) => return Err(format!("{command} takes on or off").into()),
    };
    require_elevation()?;
    store.update(|c| *field(c) = on)?;
    let note = note(&config, on);
    println!(
        "{what} {}. Restart the service to apply: Restart-Service {SERVICE_NAME}{note}",
        label(on)
    );
    Ok(())
}

/// Records an instance's H.264 stream (development only); returns when the file
/// is complete.
fn record(args: &[String]) -> Result<(), BoxError> {
    let usage = "usage: nexus-instance-manager-service record <instance> [seconds]";
    let name = args.first().ok_or(usage)?;
    let seconds: u32 = match args.get(1) {
        Some(text) => text.parse().map_err(|_| usage)?,
        None => 10,
    };
    let seconds = seconds.clamp(1, MAX_RECORD_SECONDS);
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service record")?;
    println!(
        "{name} reconnects and its stream is recorded for {seconds} s from its first key frame.\nShow the scene to record now (keep {name} open in the manager)…"
    );
    match client.call(&Request::RecordStream {
        name: name.clone(),
        seconds,
    })? {
        Response::Recording { path } => {
            let graphics = nim_core::gfx::path_beside(std::path::Path::new(&path));
            println!("Done:\n  {path}\n  {}", graphics.display());
            Ok(())
        }
        Response::Error { message } => Err(message.into()),
        _ => Err("unexpected reply from the NIM service".into()),
    }
}

/// Copies `program` where every account can read it, then asks the service to
/// start it in the instance's session. Programs in the Windows, Program Files and
/// Public folders are started where they are: every account can read them, and
/// most (explorer.exe, browsers, Python) only work beside their own files.
fn run_in(args: &[String]) -> Result<(), BoxError> {
    let [name, program, rest @ ..] = args else {
        return Err(
            "usage: nexus-instance-manager-service run-in <instance> <program> [args...]".into(),
        );
    };
    let source = std::fs::canonicalize(program)?;
    let installed = ["SystemRoot", "ProgramFiles", "ProgramFiles(x86)", "PUBLIC"]
        .into_iter()
        .filter_map(|var| std::fs::canonicalize(std::env::var(var).ok()?).ok())
        .any(|root| source.starts_with(root));
    let copy = if installed {
        // Not `source`: a canonical path starts with \\?\, which some programs
        // don't expect in their command line.
        std::path::absolute(program)?
    } else {
        let file = source.file_name().ok_or("the program has no file name")?;
        let public = std::env::var("PUBLIC").unwrap_or_else(|_| r"C:\Users\Public".into());
        let folder = PathBuf::from(public).join(paths::FOLDER).join("run");
        std::fs::create_dir_all(&folder)?;
        let copy = folder.join(file);
        std::fs::copy(&source, &copy)?;
        copy
    };
    let mut client = nim_win::client::Client::connect("nexus-instance-manager-service run-in")?;
    match client.call(&Request::RunInSession {
        name: name.clone(),
        program: copy.to_string_lossy().into_owned(),
        args: rest.to_vec(),
    })? {
        Response::Done { warning } => {
            println!(
                "{} in {name}'s session ({}).",
                copy.display(),
                warning.as_deref().unwrap_or("started")
            );
            Ok(())
        }
        Response::Error { message } => Err(message.into()),
        _ => Err("unexpected reply from the NIM service".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_administrators_data_folder_is_taken_over() {
        let me = "S-1-5-21-1-2-3-1001";
        for owner in [security::SYSTEM_SID, security::ADMINISTRATORS_SID, me] {
            assert!(may_own_data(owner, me), "{owner}");
        }
        assert!(!may_own_data("S-1-5-21-1-2-3-1002", me));
        assert!(!may_own_data("", me));
    }

    #[test]
    fn a_folder_this_user_made_or_none_is_accepted() {
        let folder = std::env::temp_dir().join(format!("nim-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        assert!(check_data_folder(&folder).is_ok(), "nothing there");
        std::fs::create_dir(&folder).unwrap();
        let checked = check_data_folder(&folder).map_err(|e| e.to_string());
        std::fs::remove_dir(&folder).unwrap();
        assert_eq!(checked, Ok(()));
    }
}
