//! `nexus-instance-manager-service uninstall`: takes NIM off the PC, and its entry in Windows'
//! Installed apps list, which opens the manager's uninstall wizard (`--uninstall`). The
//! wizard runs `uninstall --wizard` and shows what it reports.
//!
//! The service goes first: while it runs, it puts the Remote Desktop patch back
//! as soon as it is undone. The programs go last, and only once Windows no
//! longer needs any of them, so a failed uninstall can be run again.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use nim_core::uninstall::{Event, Options, Outcome, Plan, Step};
use nim_core::{INSTALLED_APP_KEY, SERVICE_DISPLAY_NAME, SERVICE_NAME, old_names};
use nim_store::{ConfigStore, Instances, ServiceConfig};
use nim_win::security::current_user_sid;
use nim_win::{paths, process, profiles, registry, scm};

use crate::cli::require_elevation;
use crate::platform::Windows;
use crate::serve::config_path;
use crate::teardown::{self, Doomed};

type BoxError = Box<dyn std::error::Error>;

const USAGE: &str = "usage: nexus-instance-manager-service uninstall [--all | --remove-instances \
                     --remove-settings --remove-history --restore-windows]";
/// Longer than the service may be busy restarting Remote Desktop Services.
const STOP_WITHIN: Duration = Duration::from_secs(60);
const PATCH_WITHIN: Duration = Duration::from_secs(30);

/// What `uninstall` was asked to do.
#[derive(Debug, PartialEq, Eq)]
enum Command {
    /// Asks on the command line, and says there how it goes.
    Remove(Options),
    /// For the wizard, process `pid`, which has asked already: reports as
    /// [`Event`]s.
    Wizard { pid: u32, options: Options },
    /// Prints the [`Plan`]; changes nothing.
    Plan,
}

impl Command {
    fn from_args(args: &[&str]) -> Option<Self> {
        match args {
            ["--plan"] => Some(Self::Plan),
            ["--wizard", pid, options @ ..] => Some(Self::Wizard {
                pid: pid.parse().ok()?,
                options: Options::from_args(options)?,
            }),
            options => Options::from_args(options).map(Self::Remove),
        }
    }
}

pub fn run(args: &[String]) -> Result<(), BoxError> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let command = Command::from_args(&args).ok_or(USAGE)?;
    require_elevation()?;
    match command {
        Command::Remove(options) => run_here(options),
        Command::Wizard { pid, options } => run_for_wizard(pid, options),
        Command::Plan => {
            let data = paths::service_data_dir()?;
            let plan = Plan {
                instances: instances(&data)
                    .map(|doomed| doomed.into_iter().map(|d| d.name).collect())
                    .map_err(|e| e.to_string()),
                data: data.display().to_string(),
            };
            println!("{}", serde_json::to_string(&plan)?);
            Ok(())
        }
    }
}

fn run_here(options: Options) -> Result<(), BoxError> {
    let data = paths::service_data_dir()?;
    let config = load_config(&data);
    // Read and asked before anything changes.
    let doomed = doomed(options, &data)?;
    if options.deletes_data() && !confirm(options, &doomed, &data, &config)? {
        println!("Nothing was changed.");
        return Ok(());
    }
    let outcome = remove(
        options,
        &doomed,
        &data,
        &config,
        None,
        &mut |event| match event {
            Event::Step(step) => println!("{}...", step.title(options)),
            Event::Detail(text) => println!("  {text}"),
            Event::Finished(_) | Event::Failed(_) => {}
        },
    )?;
    println!("{}", summary(&outcome, options, &data));
    if outcome.complete() {
        Ok(())
    } else {
        Err("NIM was not removed completely".into())
    }
}

fn run_for_wizard(pid: u32, options: Options) -> Result<(), BoxError> {
    // The uninstall goes on even when nobody listens any more.
    let mut report = |event: Event| {
        if let Ok(line) = serde_json::to_string(&event) {
            let mut out = std::io::stdout().lock();
            let _ = writeln!(out, "{line}").and_then(|()| out.flush());
        }
    };
    let removed = (|| {
        let data = paths::service_data_dir()?;
        let config = load_config(&data);
        let doomed = doomed(options, &data)?;
        remove(options, &doomed, &data, &config, Some(pid), &mut report)
    })();
    match removed {
        Ok(outcome) => {
            report(Event::Finished(outcome));
            Ok(())
        }
        Err(e) => {
            report(Event::Failed(e.to_string()));
            Err(e)
        }
    }
}

/// The instances to remove, or only to sign out when they are kept.
fn doomed(options: Options, data: &Path) -> Result<Vec<Doomed>, BoxError> {
    match instances(data) {
        Err(e) if options.instances => Err(e),
        list => Ok(list.unwrap_or_default()),
    }
}

fn load_config(data: &Path) -> ServiceConfig {
    ConfigStore::new(config_path(data))
        .load()
        .map(|loaded| loaded.config)
        .unwrap_or_default()
}

fn instances(data: &Path) -> Result<Vec<Doomed>, BoxError> {
    let list = Instances::load_or_default(&data.join("instances.toml"))?;
    Ok(teardown::plan(&list)?)
}

fn public_dir() -> PathBuf {
    PathBuf::from(std::env::var("PUBLIC").unwrap_or_else(|_| r"C:\Users\Public".into()))
}

/// The manager's folders of everyone who uses NIM, and of whoever runs this:
/// `Roaming` holds its settings, `Local` its logs and downloads.
fn manager_folders(config: &ServiceConfig, options: Options) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    for sid in config
        .all_users()
        .into_iter()
        .chain(current_user_sid().ok())
    {
        let Some(profile) = profiles::folder(&sid) else {
            continue;
        };
        for (part, wanted) in [("Local", options.history), ("Roaming", options.settings)] {
            if wanted {
                for name in [paths::FOLDER, old_names::FOLDER] {
                    folders.push(profile.join("AppData").join(part).join(name));
                }
            }
        }
    }
    folders.sort();
    folders.dedup();
    folders
}

/// Whether a file or folder in the service's data folder goes with `options`.
fn data_goes(name: &str, options: Options) -> bool {
    let name = name.to_lowercase();
    let is = |names: &[&str]| names.iter().any(|start| name.starts_with(start));
    if is(&["instances.toml", "secrets", "downloads"]) {
        options.instances
    } else if is(&["history.db", "logs", "captures", "rdp-patch.json"]) {
        options.history
    } else if is(&[crate::host_before::FILE]) {
        // Until they are put back: installing NIM again would take its own values for
        // the ones from before it. Then it is out of date.
        options.windows
    } else {
        options.settings
    }
}

/// Deletes what `options` ask for in the service's data folder, and the folder
/// once it is empty. Returns what could not be deleted.
fn delete_data(data: &Path, options: Options) -> Vec<String> {
    let entries = match std::fs::read_dir(data) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(e) => return vec![format!("{}: {e}", data.display())],
    };
    let left = entries
        .flatten()
        .filter(|entry| data_goes(&entry.file_name().to_string_lossy(), options))
        .filter_map(|entry| {
            let path = entry.path();
            let e = delete(&path).err()?;
            Some(format!("{}: {e}", path.display()))
        })
        .collect();
    // Fails while something is kept in it.
    let _ = std::fs::remove_dir(data);
    left
}

/// Lists what is deleted and asks for `yes` on the command line.
fn confirm(
    options: Options,
    doomed: &[Doomed],
    data: &Path,
    config: &ServiceConfig,
) -> Result<bool, BoxError> {
    println!(
        "This removes the Nexus Instance Manager service and programs, and deletes, for good:"
    );
    let mut paths = Vec::new();
    if options.instances {
        if doomed.is_empty() {
            println!("  (no instances are listed)");
        }
        for instance in doomed {
            println!(
                "  instance {}: Windows account {}, its rights and its profile folder, with \
                 Roblox and everything else in it",
                instance.name, instance.account
            );
        }
        paths = teardown::data_paths(data, &public_dir());
    }
    if options.settings {
        println!("  the settings in {}", data.display());
    }
    if options.history {
        println!("  the history and logs in {}", data.display());
    }
    paths.extend(manager_folders(config, options));
    for path in paths {
        println!("  {}", path.display());
    }
    if options.windows {
        println!("The Windows settings NIM changed are put back.");
    }
    print!("Type yes to go ahead: ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(answer.trim() == "yes")
}

/// Removes NIM, telling `report` how far it is. `wizard`: the process that shows
/// it, which goes on running. An error means that nothing was removed.
fn remove(
    options: Options,
    doomed: &[Doomed],
    data: &Path,
    config: &ServiceConfig,
    wizard: Option<u32>,
    report: &mut dyn FnMut(Event),
) -> Result<Outcome, BoxError> {
    let mut outcome = Outcome::default();
    // A folder cannot be deleted while it is a program's current one.
    let windows = paths::windows_dir()?;
    std::env::set_current_dir(&windows)?;

    report(Event::Step(Step::Service));
    scm::uninstall(SERVICE_NAME, STOP_WITHIN)
        .map_err(|e| format!("cannot stop and remove {SERVICE_DISPLAY_NAME}: {e}"))?;

    report(Event::Step(Step::RemoteDesktop));
    // Before the instance accounts go: it needs their record.
    if let Err(e) = crate::host::turn_off_console_autologon() {
        outcome
            .blocked
            .push(format!("Console automatic logon is still set: {e}"));
    }
    match nim_rdp_patch::disable(PATCH_WITHIN) {
        Ok(()) => {
            nim_rdp_patch::forget_previous_service_dll();
        }
        Err(e) => outcome.blocked.push(format!(
            "The Remote Desktop patch (TermWrap) could not be undone: {e}"
        )),
    }

    if !options.instances {
        report(Event::Step(Step::Instances));
        for (i, instance) in doomed.iter().enumerate() {
            report(position(instance, i + 1, doomed.len()));
            if let Err(e) = crate::instances::sign_out(&Windows, &instance.account) {
                outcome
                    .notes
                    .push(format!("Could not sign {} out: {e}", instance.name));
            }
        }
    } else if outcome.blocked.is_empty() {
        report(Event::Step(Step::Instances));
        teardown::open_secrets(&Windows, data);
        let paths = teardown::data_paths(data, &public_dir());
        let mut number = 0;
        let failed = teardown::remove_all(&Windows, doomed, &paths, |instance| {
            number += 1;
            report(position(instance, number, doomed.len()));
        });
        outcome.blocked.extend(failed);
    }
    if !outcome.blocked.is_empty() {
        return Ok(outcome);
    }

    let mut restored = false;
    if options.windows {
        report(Event::Step(Step::Windows));
        let (all_back, notes) = crate::host_before::restore(data, config);
        outcome.notes.extend(notes);
        // Its record stays with what is not back.
        restored = all_back;
    }
    report(Event::Step(Step::Files));
    let programs = paths::install_dir()?;
    // The manager, and capture agents still in a session.
    let _ = process::end_running_from(&programs, wizard);
    leave_folder(&programs, &windows, wizard);
    let data_options = Options {
        windows: restored,
        ..options
    };
    outcome.left.extend(delete_data(data, data_options));
    let mut folders = vec![programs];
    folders.extend(manager_folders(config, options));
    for folder in folders {
        if let Err(e) = delete(&folder) {
            outcome.left.push(format!("{}: {e}", folder.display()));
        }
    }
    if let Ok(shortcut) = paths::start_menu_shortcut() {
        let _ = std::fs::remove_file(shortcut);
    }
    if let Err(e) = registry::delete_key(INSTALLED_APP_KEY) {
        outcome
            .left
            .push(format!("NIM's entry in Installed apps: {e}"));
    }
    let _ = registry::delete_key(paths::UPDATE_PROGRESS_KEY);
    Ok(outcome)
}

/// Which instance is being worked on.
fn position(instance: &Doomed, number: usize, count: usize) -> Event {
    Event::Detail(format!("{} ({number} of {count})", instance.name))
}

/// Moves this program, and the `wizard` that shows how it goes, from `programs`
/// to Windows' Temp folder, where Windows deletes them at the next restart: a
/// running program can be moved but not deleted. If that fails, the folder is
/// reported as not deleted.
fn leave_folder(programs: &Path, windows: &Path, wizard: Option<u32>) {
    for pid in std::iter::once(std::process::id()).chain(wizard) {
        let Ok(exe) = process::image_path(pid) else {
            continue;
        };
        if !exe
            .parent()
            .is_some_and(|folder| paths::same_folder(folder, programs))
        {
            continue;
        }
        let away = windows
            .join("Temp")
            .join(format!("nim-uninstall-{pid}.exe"));
        if std::fs::rename(&exe, &away).is_ok() {
            let _ = paths::delete_on_restart(&away);
        }
    }
}

/// Deletes the file or folder at `path`, trying for a few seconds: the files of a
/// program that just ended stay in use for a moment. Succeeds if there is none.
fn delete(path: &Path) -> std::io::Result<()> {
    let mut tries = 0;
    loop {
        let deleted = if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        match deleted {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !path.exists() => {
                return Ok(());
            }
            Err(_) if tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(250));
            }
            other => return other,
        }
    }
}

/// How it went, for the command line.
fn summary(outcome: &Outcome, options: Options, data: &Path) -> String {
    let mut text = if !outcome.blocked.is_empty() {
        format!(
            "NIM is only partly removed. Its service is gone, but these need another try:\n{}\n\n\
             The programs are still there: restart Windows, then uninstall NIM again.",
            outcome.blocked.join("\n")
        )
    } else {
        let kept: Vec<&str> = [
            (options.instances, "instances"),
            (options.settings, "settings"),
            (options.history, "history and logs"),
        ]
        .into_iter()
        .filter_map(|(removed, what)| (!removed).then_some(what))
        .collect();
        if kept.is_empty() {
            "Nexus Instance Manager is removed from this PC.".to_owned()
        } else {
            format!(
                "Nexus Instance Manager is removed from this PC. Kept in {}, for when it is \
                 installed again: {}.",
                data.display(),
                kept.join(", ")
            )
        }
    };
    if !outcome.left.is_empty() {
        text += &format!(
            "\n\nNot deleted; delete them yourself:\n{}",
            outcome.left.join("\n")
        );
    }
    if !outcome.notes.is_empty() {
        text += &format!("\n\n{}", outcome.notes.join("\n"));
    }
    text
}

/// Whether Windows' Installed apps list has NIM.
pub fn is_in_installed_apps() -> bool {
    registry::read_string(INSTALLED_APP_KEY, "UninstallString").is_some()
}

/// Removes the entry of a version from before the names changed.
pub fn forget_old_entry() {
    let _ = registry::delete_key(old_names::APP_KEY);
}

/// Adds NIM to Windows' Installed apps list, or updates its entry: for an install from
/// the zip or build.ps1. The installer writes the same values
/// itself ([Registry] in installer/nexus-instance-manager.iss): change both together.
pub fn list_in_installed_apps() -> Result<(), BoxError> {
    let programs = paths::install_dir()?;
    let at = |name: &str| programs.join(name).display().to_string();
    for (name, data) in [
        ("DisplayName", "Nexus Instance Manager".to_owned()),
        ("DisplayVersion", env!("CARGO_PKG_VERSION").to_owned()),
        ("Publisher", "Nexus Instance Manager".to_owned()),
        ("DisplayIcon", at(paths::MANAGER_EXE)),
        ("InstallLocation", programs.display().to_string()),
        (
            "UninstallString",
            format!("\"{}\" --uninstall", at(paths::MANAGER_EXE)),
        ),
    ] {
        registry::write_string(INSTALLED_APP_KEY, name, &data)?;
    }
    let bytes: u64 = paths::INSTALLED_PROGRAMS
        .iter()
        .filter_map(|name| std::fs::metadata(programs.join(name)).ok())
        .map(|file| file.len())
        .sum();
    let kilobytes = u32::try_from(bytes / 1024).unwrap_or(u32::MAX);
    for (name, data) in [
        ("EstimatedSize", kilobytes),
        ("NoModify", 1),
        ("NoRepair", 1),
    ] {
        registry::write_dword(INSTALLED_APP_KEY, name, data)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_installer_writes_the_same_entry() {
        let script = include_str!("../../../installer/nexus-instance-manager.iss");
        let key = INSTALLED_APP_KEY.strip_prefix(r"SOFTWARE\").unwrap();
        assert!(script.contains(key), "{key}");
        for name in [
            "DisplayName",
            "DisplayVersion",
            "Publisher",
            "DisplayIcon",
            "InstallLocation",
            "UninstallString",
            "EstimatedSize",
            "NoModify",
            "NoRepair",
        ] {
            assert!(script.contains(&format!("ValueName: \"{name}\"")), "{name}");
        }
        for program in paths::INSTALLED_PROGRAMS {
            let source = format!("Source: \"{{#SourceFolder}}\\{program}\"; DestDir: \"{{app}}\"");
            assert!(script.contains(&source), "{program}");
        }
    }

    #[test]
    fn a_blocked_uninstall_says_to_try_again() {
        let data = Path::new(r"C:\ProgramData\nexus-instance-manager");
        let outcome = Outcome {
            blocked: vec!["one: in use".into()],
            ..Outcome::default()
        };
        let text = summary(&outcome, Options::EVERYTHING, data);
        assert!(
            text.contains("one: in use") && text.contains("again"),
            "{text}"
        );
        assert!(!text.contains("removed from this PC"), "{text}");
        let text = summary(&Outcome::default(), Options::default(), data);
        assert!(
            text.contains(r"C:\ProgramData\nexus-instance-manager") && text.contains("instances"),
            "{text}"
        );
    }

    /// A data folder with one of everything in it.
    fn data_folder(test: &str) -> PathBuf {
        let data =
            std::env::temp_dir().join(format!("nim-uninstall-{test}-{}", std::process::id()));
        for folder in ["secrets", "downloads", "logs", "captures"] {
            std::fs::create_dir_all(data.join(folder).join("inner")).unwrap();
            std::fs::write(data.join(folder).join("inner").join("file"), b"x").unwrap();
        }
        for file in [
            "instances.toml",
            "service.toml",
            "service.toml.bak",
            "history.db",
            "history.db-wal",
            "host-before.json",
        ] {
            std::fs::write(data.join(file), b"x").unwrap();
        }
        data
    }

    fn names_in(folder: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn only_what_was_chosen_is_deleted() {
        let data = data_folder("chosen");
        let all = names_in(&data);
        assert!(delete_data(&data, Options::default()).is_empty());
        assert_eq!(names_in(&data), all);

        let options = Options {
            settings: true,
            history: true,
            ..Options::default()
        };
        assert!(delete_data(&data, options).is_empty());
        // The record of Windows' settings stays while they are not put back.
        assert_eq!(
            names_in(&data),
            ["downloads", "host-before.json", "instances.toml", "secrets"]
        );

        assert!(delete_data(&data, Options::EVERYTHING).is_empty());
        assert!(!data.exists());
        assert!(delete_data(&data, Options::EVERYTHING).is_empty());
    }

    #[test]
    fn instances_can_go_alone() {
        let data = data_folder("instances");
        let options = Options {
            instances: true,
            windows: true,
            ..Options::default()
        };
        assert!(delete_data(&data, options).is_empty());
        assert_eq!(
            names_in(&data),
            [
                "captures",
                "history.db",
                "history.db-wal",
                "logs",
                "service.toml",
                "service.toml.bak"
            ]
        );
        std::fs::remove_dir_all(&data).unwrap();
    }

    #[test]
    fn unknown_options_change_nothing() {
        for args in [
            &["--everything"][..],
            &["--all", "--ask"],
            &["--wizard"],
            &["--wizard", "--all"],
            &["--plan", "--all"],
        ] {
            assert_eq!(Command::from_args(args), None, "{args:?}");
        }
        assert_eq!(
            Command::from_args(&["--wizard", "7", "--remove-history"]),
            Some(Command::Wizard {
                pid: 7,
                options: Options {
                    history: true,
                    ..Options::default()
                }
            })
        );
    }
}
