//! Export diagnostics: one zip in Downloads with what someone else needs to find
//! out why something fails on this PC (both programs' logs, the PC's graphics and
//! video parts, the service's report on the Remote Desktop host), made to be sent
//! on: who the person is, and anything secret, is taken out of every file first
//! (`nim_core::privacy`). Copy logs puts copies of the current logs on the
//! clipboard as files, with the same taken out.

use std::fs::File;
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use nim_core::diagnostics::DiagnosticReport;
use nim_core::privacy::Redactor;
use nim_core::rolling_log::{self, LOG_FILES};

use crate::logs;

/// The newest runs whose logs go in, of the service and of the manager each: a
/// crash is in the log of the run before.
const RUNS: usize = 3;
/// Of a longer run's log, the start (what the PC and its decoder are) and the end.
const RUN_START: u64 = 1024 * 1024;
const RUN_END: u64 = 7 * 1024 * 1024;
/// Of its middle, only the lines that tell what went wrong (`tells`), the newest up to
/// this much.
const RUN_MIDDLE: usize = 4 * 1024 * 1024;

const ABOUT: &str = "\
Diagnostics of Nexus Instance Manager, made with Activity > Export diagnostics.

pc.txt          Windows, the graphics cards with their drivers, and the video
                decoders and encoders Windows has
diagnose.json   the Remote Desktop host: Windows' files, services, sessions, checks
service\\        the newest logs of the service
manager\\        the newest logs of the manager

Taken out before saving: passwords, Roblox sign-ins, private server codes, Roblox
account ids, the names of Windows users and of this PC, and email addresses.
Instances are called instance-1, instance-2, ... in the manager's order; higher
numbers are instances that are only in the logs.
";

/// What goes into the zip, as read.
struct Parts {
    versions: String,
    pc: String,
    report: Result<DiagnosticReport, String>,
    /// Each log's name in the zip, and its text.
    logs: Vec<(String, Result<String, String>)>,
}

/// Collects everything, writes the zip and returns where it is. Takes a few
/// seconds: not for the window's thread. `instances` in the manager's order.
pub fn export(instances: &[String], service: &str) -> Result<PathBuf, String> {
    let parts = Parts {
        versions: format!("Manager {}, service {service}\n", env!("CARGO_PKG_VERSION")),
        pc: pc(),
        report: crate::service::diagnose(),
        logs: logs::newest_runs(RUNS)
            .into_iter()
            .map(|(folder, path)| {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                (format!("{folder}/{name}"), read_run(&path))
            })
            .collect(),
    };
    let files = redacted(parts, redactor(instances));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    let name = format!(
        "nexus-diagnostics-{}.zip",
        rolling_log::stamp(logs::local(now))
    );
    let path = folder()?.join(name);
    let zip = zipped(&files).map_err(|e| format!("cannot make the zip: {e}"))?;
    std::fs::write(&path, zip).map_err(|e| format!("cannot save {}: {e}", path.display()))?;
    tracing::info!(files = files.len(), "diagnostics exported");
    Ok(path)
}

/// The logs put on the clipboard.
pub struct Copied {
    /// The files' names.
    pub names: Vec<String>,
    /// What could not be read, and why.
    pub missing: Vec<String>,
}

/// Puts the service's and the manager's current logs, not those of earlier runs, on
/// the clipboard as a file each. Not for the window's thread.
pub fn copy_logs(instances: &[String]) -> Result<Copied, String> {
    let mut redactor = redactor(instances);
    // The service knows who is signed in; without it the logs matter all the more.
    if let Ok(report) = crate::service::diagnose() {
        learn_people(&mut redactor, &report);
    }
    let logs = logs::newest_runs(1)
        .into_iter()
        .map(|(_, path)| {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            (name.into_owned(), read_run(&path))
        })
        .collect();
    let (files, missing) = redacted_logs(logs, redactor)?;
    let paths = write_copies(&std::env::temp_dir().join("nexus-copied-logs"), &files)
        .map_err(|e| format!("cannot write the copies: {e}"))?;
    files_to_clipboard(&paths)?;
    tracing::info!(files = paths.len(), "logs copied");
    Ok(Copied {
        names: files.into_iter().map(|(name, _)| name).collect(),
        missing,
    })
}

/// A file's name and its text.
type NamedText = (String, String);

/// The logs that could be read, by name, with nothing private left in them, and what
/// could not. An error if there are none.
fn redacted_logs(
    logs: Vec<(String, Result<String, String>)>,
    mut redactor: Redactor,
) -> Result<(Vec<NamedText>, Vec<String>), String> {
    // From every log before any is written: one can name another's instances.
    for text in logs.iter().filter_map(|(_, log)| log.as_ref().ok()) {
        redactor.learn(text);
    }
    let (mut files, mut missing) = (Vec::new(), Vec::new());
    for (name, log) in logs {
        match log {
            Ok(text) => files.push((name, redactor.log(&text))),
            Err(e) => missing.push(format!("{name}: {e}")),
        }
    }
    match (files.is_empty(), missing.is_empty()) {
        (true, true) => Err("there are no logs yet".into()),
        (true, false) => Err(format!("cannot read {}", missing.join("; "))),
        _ => Ok((files, missing)),
    }
}

/// Writes `files` into `dir`, in place of the copies made before. They stay there:
/// what is on the clipboard is only where they are.
fn write_copies(dir: &Path, files: &[NamedText]) -> std::io::Result<Vec<PathBuf>> {
    std::fs::create_dir_all(dir)?;
    for old in std::fs::read_dir(dir)?.flatten() {
        // One still being pasted somewhere stays until the next time.
        let _ = std::fs::remove_file(old.path());
    }
    let mut paths = Vec::new();
    for (name, text) in files {
        let path = dir.join(name);
        std::fs::write(&path, text)?;
        paths.push(path);
    }
    Ok(paths)
}

#[cfg(windows)]
fn files_to_clipboard(paths: &[PathBuf]) -> Result<(), String> {
    arboard::Clipboard::new()
        .and_then(|mut clipboard| clipboard.set().file_list(paths))
        .map_err(|e| format!("cannot write to the clipboard: {e}"))
}

#[cfg(not(windows))]
fn files_to_clipboard(_paths: &[PathBuf]) -> Result<(), String> {
    Err("NIM runs on Windows only".into())
}

#[cfg(windows)]
fn folder() -> Result<PathBuf, String> {
    nim_win::paths::downloads_dir().map_err(|e| format!("cannot find the Downloads folder: {e}"))
}

#[cfg(not(windows))]
fn folder() -> Result<PathBuf, String> {
    Ok(std::env::temp_dir())
}

#[cfg(windows)]
fn pc() -> String {
    format!(
        "{}\n\n{}",
        nim_win::pc::summary().join("\n"),
        nim_win::codecs::probe()
    )
}

#[cfg(not(windows))]
fn pc() -> String {
    "not on Windows".into()
}

/// Knows the people and the PC by what Windows calls them.
fn redactor(instances: &[String]) -> Redactor {
    let mut redactor = Redactor::new();
    for name in instances {
        redactor.instance(name);
    }
    for variable in ["COMPUTERNAME", "USERDOMAIN"] {
        if let Ok(name) = std::env::var(variable) {
            redactor.computer(&name);
        }
    }
    if let Ok(name) = std::env::var("USERNAME") {
        redactor.user(&name);
    }
    // The PC's other users, by their folders.
    let profiles = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .and_then(|own| std::fs::read_dir(own.parent()?).ok());
    for profile in profiles.into_iter().flatten().flatten() {
        let name = profile.file_name().to_string_lossy().into_owned();
        let folder = profile.file_type().is_ok_and(|t| t.is_dir());
        if folder && !["Public", "Default"].contains(&name.as_str()) {
            redactor.user(&name);
        }
    }
    redactor
}

/// Learns the Windows users and PCs in the service's report.
fn learn_people(redactor: &mut Redactor, report: &DiagnosticReport) {
    for session in report.sessions.ok().into_iter().flatten() {
        redactor.user(&session.user);
        redactor.computer(&session.domain);
    }
}

/// The files of the zip, by name, with nothing private left in them.
fn redacted(parts: Parts, mut redactor: Redactor) -> Vec<(String, String)> {
    if let Ok(report) = &parts.report {
        learn_people(&mut redactor, report);
    }
    for text in parts.logs.iter().filter_map(|(_, log)| log.as_ref().ok()) {
        redactor.learn(text);
    }
    let mut missing = String::new();
    let mut files = vec![("pc.txt".to_owned(), redactor.text(&parts.pc))];
    let report = parts.report.and_then(|report| {
        let mut json = serde_json::to_value(&report).map_err(|e| e.to_string())?;
        redactor.json(&mut json);
        serde_json::to_string_pretty(&json).map_err(|e| e.to_string())
    });
    match report {
        Ok(json) => files.push(("diagnose.json".into(), json)),
        Err(e) => missing.push_str(&format!("diagnose.json: {}\n", redactor.text(&e))),
    }
    for (name, log) in parts.logs {
        match log {
            Ok(text) => files.push((name, redactor.log(&text))),
            Err(e) => missing.push_str(&format!("{name}: {}\n", redactor.text(&e))),
        }
    }
    let mut about = format!("{ABOUT}\n{}", parts.versions);
    if !missing.is_empty() {
        about.push_str("\nCould not be read:\n");
        about.push_str(&missing);
    }
    files.insert(0, ("about.txt".into(), about));
    files
}

/// A run's log, put together from the files it rolled over into, oldest first;
/// of a long one the start, the end, and what went wrong in between.
fn read_run(path: &Path) -> Result<String, String> {
    read_parts(path, RUN_START, RUN_END, RUN_MIDDLE).map_err(|e| e.to_string())
}

/// Whether a log line belongs in the zip wherever it is: warnings, errors, and what
/// happened to connections, instances and Remote Desktop Services.
fn tells(line: &str) -> bool {
    // `<time>  LEVEL target: message`; a line of several goes by its first.
    let mut words = line.split_whitespace().skip(1);
    match words.next() {
        Some("WARN" | "ERROR") => true,
        Some("INFO") => words.next().is_some_and(|target| {
            [
                "nim_rdp::supervisor:",
                "nim_rdp_patch::imp:",
                "nexus_instance_manager_service::host:",
                "nexus_instance_manager_service::instances:",
                "nexus_instance_manager_service::recovery:",
            ]
            .contains(&target)
        }),
        _ => false,
    }
}

/// The newest of `text`'s lines that `tells` picks, `most` bytes at most, and whether
/// there were more.
fn telling_lines(text: &str, most: usize) -> (String, bool) {
    let mut kept = Vec::new();
    let mut size = 0;
    let mut more = false;
    for line in text.split_inclusive('\n').rev().filter(|line| tells(line)) {
        if size + line.len() > most {
            more = true;
            break;
        }
        size += line.len();
        kept.push(line);
    }
    kept.reverse();
    (kept.concat(), more)
}

fn read_parts(path: &Path, start: u64, end: u64, middle: usize) -> std::io::Result<String> {
    let mut files = Vec::new();
    for n in (1..LOG_FILES).rev() {
        let mut older = path.as_os_str().to_owned();
        older.push(format!(".{n}"));
        if let Ok(file) = File::open(PathBuf::from(older)) {
            files.push(file);
        }
    }
    files.push(File::open(path)?);
    let mut sizes = Vec::new();
    for file in &files {
        sizes.push(file.metadata()?.len());
    }
    let total: u64 = sizes.iter().sum();
    if total <= start + end {
        return Ok(lossy(&read_range(&mut files, &sizes, 0, total)?));
    }
    // Whole lines only: half of one could hide what has to be taken out.
    let text = lossy(&read_range(&mut files, &sizes, 0, total)?);
    let (start, end) = (start as usize, end as usize);
    let first = text[..text.floor_char_boundary(start)]
        .rfind('\n')
        .map_or(0, |at| at + 1);
    let end = text
        .ceil_char_boundary(text.len().saturating_sub(end))
        .max(first);
    let last = text[end..].find('\n').map_or(text.len(), |at| end + at + 1);
    let (telling, more) = telling_lines(&text[first..last], middle);
    let and_older = if more { ", the newest of them" } else { "" };
    let note = if telling.is_empty() {
        "[... the middle is left out ...]\n".to_owned()
    } else {
        format!(
            "[... of the middle, only warnings, errors and connection events{and_older} ...]\n\
             {telling}[... from here on, everything again ...]\n"
        )
    };
    Ok(format!("{}{note}{}", &text[..first], &text[last..]))
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Bytes `from..to` of `files` read as one.
fn read_range(files: &mut [File], sizes: &[u64], from: u64, to: u64) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut at = 0;
    for (file, &size) in files.iter_mut().zip(sizes) {
        let (begin, stop) = (from.max(at), to.min(at + size));
        if begin < stop {
            file.seek(SeekFrom::Start(begin - at))?;
            file.take(stop - begin).read_to_end(&mut out)?;
        }
        at += size;
    }
    Ok(out)
}

fn zipped(files: &[(String, String)]) -> zip::result::ZipResult<Vec<u8>> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    for (name, text) in files {
        zip.start_file(name.as_str(), zip::write::SimpleFileOptions::default())?;
        zip.write_all(text.as_bytes())?;
    }
    Ok(zip.finish()?.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use nim_core::diagnostics::{Probe, SessionInfo};

    /// Everything private that the parts below hold.
    const PRIVATE: [&str; 9] = [
        "Alex",
        "DESKTOP-7Q",
        "F00D",
        "hunter2",
        "123456789",
        "S-1-5-21-",
        "my-alt",
        "Best Friend",
        "example.com",
    ];

    fn files_name(file: &zip::read::ZipFile<'_, impl Read>) -> String {
        file.name().unwrap().into_owned()
    }

    fn session(user: &str) -> SessionInfo {
        SessionInfo {
            id: 1,
            state: "active".into(),
            station: String::new(),
            user: user.into(),
            domain: "DESKTOP-7Q".into(),
            protocol: None,
            logon_ms: None,
        }
    }

    fn report() -> DiagnosticReport {
        // From JSON, so that a new field with a default does not break this test.
        let mut report: DiagnosticReport = serde_json::from_value(serde_json::json!({
            "schema": 1, "generated_ms": 0, "nim_version": "1",
            "os": { "status": "missing" },
            "binaries": [], "services": [],
            "sessions": { "status": "missing" }, "sessions_total": 2,
            "session_capability": {
                "product_type": null, "edition": null, "has_remote_desktop_host": null,
                "active": 1, "disconnected": 1, "signed_in": 2
            },
            "host_checks": [],
            "findings": [{
                "id": "x", "severity": "info", "title": "t",
                "detail": r"C:\Users\Alex\x belongs to alex (S-1-5-21-1-2-3-1001)"
            }]
        }))
        .unwrap();
        report.sessions = Probe::Ok(vec![session("Alex"), session("nim-my-alt")]);
        report
    }

    fn log() -> String {
        [
            r#"2026-12-14T07:21:57.6Z  INFO nexus_instance_manager_service::serve: this PC: GPU NVIDIA GeForce RTX 4060 (NVIDIA), driver 32.0.15.9999"#,
            r#"2026-12-14T07:21:58.6Z  WARN nim_rdp::ironrdp_link: H.264 is composed on the CPU: no GPU compositor: 0x887A0005 account="nim-my-alt""#,
            r#"2026-12-14T07:21:59.6Z  INFO nexus_instance_manager::browser: browser opened instance="my-alt" user=123456789 pid=4"#,
            r#"2026-12-14T07:21:59.7Z  INFO nexus_instance_manager::browser: browser: page "Best Friend - Roblox""#,
            r#"2026-12-14T07:22:00.6Z ERROR nim_win::x: C:\Users\Alex\a: alex@example.com on DESKTOP-7Q"#,
            r#"2026-12-14T07:22:01.6Z ERROR x: password="hunter2" https://www.roblox.com/share?code=F00D&type=Server"#,
            r#"2026-12-14T07:22:02.6Z ERROR x: .ROBLOSECURITY=_|WARNING:-DO-NOT-SHARE-THIS.--x|_F00D"#,
        ]
        .join("\n")
    }

    #[test]
    fn nothing_private_is_in_the_zip_and_the_errors_are() {
        let parts = Parts {
            versions: "Manager 1, service 1\n".into(),
            pc: "GPUs\n  NVIDIA GeForce RTX 4060".into(),
            report: Ok(report()),
            logs: vec![
                ("service/a.log".into(), Ok(log())),
                (
                    "manager/b.log".into(),
                    Err(r"cannot open C:\Users\Alex\b.log".into()),
                ),
            ],
        };
        let zip = zipped(&redacted(parts, Redactor::new())).unwrap();
        let mut zip = zip::ZipArchive::new(Cursor::new(zip)).unwrap();
        let mut all = String::new();
        let mut names = Vec::new();
        for i in 0..zip.len() {
            let mut file = zip.by_index(i).unwrap();
            names.push(files_name(&file));
            file.read_to_string(&mut all).unwrap();
        }
        assert_eq!(
            names,
            ["about.txt", "pc.txt", "diagnose.json", "service/a.log"]
        );
        for private in PRIVATE {
            assert!(
                !all.to_lowercase().contains(&private.to_lowercase()),
                "{private} is in {all}"
            );
        }
        for kept in [
            "RTX 4060 (NVIDIA), driver 32.0.15.9999",
            "0x887A0005 account=\"nim-instance-1\"",
            "browser opened instance=\"instance-1\"",
            "manager/b.log: cannot open",
            "\"user\": \"nim-instance-1\"",
        ] {
            assert!(all.contains(kept), "{kept} is not in {all}");
        }
    }

    #[test]
    fn copied_logs_are_a_file_each_and_hold_nothing_private() {
        let mut redactor = Redactor::new();
        learn_people(&mut redactor, &report());
        let logs = vec![
            ("s.log".to_owned(), Ok(log())),
            ("m.log".to_owned(), Ok("my-alt opened\n".to_owned())),
        ];
        let (files, missing) = redacted_logs(logs, redactor).unwrap();
        assert!(missing.is_empty());
        let dir = std::env::temp_dir().join(format!("nim-copied-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("before.log"), "x").unwrap();
        let paths = write_copies(&dir, &files).unwrap();
        assert_eq!(paths, [dir.join("s.log"), dir.join("m.log")]);
        assert!(!dir.join("before.log").exists());
        let service = std::fs::read_to_string(&paths[0]).unwrap();
        assert!(service.starts_with("2026-12-14T07:21:57.6Z"));
        assert_eq!(service.lines().count(), log().lines().count());
        for private in PRIVATE {
            assert!(
                !service.to_lowercase().contains(&private.to_lowercase()),
                "{private} is in {service}"
            );
        }
        // The service's log told which instance this is.
        let manager = std::fs::read_to_string(&paths[1]).unwrap();
        assert_eq!(manager, "instance-1 opened\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_log_that_cannot_be_read_does_not_keep_the_other_from_being_copied() {
        let gone = || ("m.log".to_owned(), Err("gone".to_owned()));
        let logs = vec![("s.log".to_owned(), Ok("x\n".to_owned())), gone()];
        let (files, missing) = redacted_logs(logs, Redactor::new()).unwrap();
        assert_eq!(files, [("s.log".to_owned(), "x\n".to_owned())]);
        assert_eq!(missing, ["m.log: gone"]);
        assert!(redacted_logs(vec![gone()], Redactor::new()).is_err());
        assert!(redacted_logs(Vec::new(), Redactor::new()).is_err());
    }

    #[test]
    fn a_long_run_keeps_its_start_and_its_end() {
        let dir = std::env::temp_dir().join(format!("nim-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nim-service-x.log");
        std::fs::write(dir.join("nim-service-x.log.1"), "one\ntwo\nthree\n").unwrap();
        std::fs::write(&path, "four\nfive\nsix\n").unwrap();
        assert_eq!(
            read_parts(&path, 100, 100, 100).unwrap(),
            "one\ntwo\nthree\nfour\nfive\nsix\n"
        );
        assert_eq!(
            read_parts(&path, 6, 7, 100).unwrap(),
            "one\n[... the middle is left out ...]\nsix\n"
        );
        assert!(read_parts(&dir.join("none.log"), 6, 7, 100).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_middle_keeps_what_went_wrong() {
        let warn = "2026-12-30T15:42:51Z  WARN nim_rdp::supervisor: connection lost\n";
        let connected = "2026-12-30T15:42:58Z  INFO nim_rdp::supervisor: connected\n";
        let noise = "2026-12-30T15:42:59Z  INFO nim_rdp::ironrdp_link: compositor WARN\n";
        let dir = std::env::temp_dir().join(format!("nim-export-middle-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("nim-service-x.log");
        std::fs::write(
            &path,
            format!("one\n{noise}{warn}{noise}{connected}{noise}six\n"),
        )
        .unwrap();
        assert_eq!(
            read_parts(&path, 6, 7, 1000).unwrap(),
            format!(
                "one\n[... of the middle, only warnings, errors and connection events ...]\n\
                 {warn}{connected}[... from here on, everything again ...]\nsix\n"
            )
        );
        // Too many: the newest stay.
        assert_eq!(
            read_parts(&path, 6, 7, connected.len()).unwrap(),
            format!(
                "one\n[... of the middle, only warnings, errors and connection events, the \
                 newest of them ...]\n{connected}[... from here on, everything again ...]\nsix\n"
            )
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
