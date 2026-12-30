//! `nexus-instance-manager-setup`: runs once in a new instance's session, as its account, started
//! by the service. Writes Roblox's saved sign-in (`RobloxCookies.dat`, sealed with
//! this account's DPAPI key, which is why it runs here), then runs the launcher's
//! installer, closes the Roblox that installer opened, then writes Roblox's and the launcher's settings files (frame rate
//! cap, graphics quality, FastFlags; see `nim_core::tuning`), and tells the
//! service on the pipe named by `--pipe` how it went. No window, no console; it
//! never starts Roblox, nor closes one the person opened.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let pipe = match (args.next().as_deref(), args.next()) {
        (Some("--pipe"), Some(pipe)) => pipe,
        _ => return ExitCode::FAILURE,
    };
    match setup::run(&pipe) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("nexus-instance-manager-setup runs on Windows only");
    ExitCode::FAILURE
}

#[cfg(windows)]
mod setup {
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::thread;
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use nim_core::protocol::{read_message, write_message};
    use nim_core::roblox::{
        COOKIE_MARK, CookieOuter, FromSetup, INSTALL_TIMEOUT_SECS, Install, ROBLOX_OPEN, SetupJob,
        SignInFile,
    };
    use nim_core::tuning::{FlagsFolder, RobloxFiles, merge_json, patch_basic_settings};
    use nim_win::pipe::{self, PipeStream};
    use nim_win::process::Family;
    use nim_win::secrets;
    use zeroize::Zeroizing;

    const PLAYER: &str = "RobloxPlayerBeta.exe";
    /// How long after the installer Roblox may still open.
    const OPENS_WITHIN: Duration = Duration::from_secs(15);
    /// How long it is watched for once closed: it may start itself again.
    const STAYS_CLOSED: Duration = Duration::from_secs(3);

    pub fn run(name: &str) -> io::Result<()> {
        let mut pipe = connect(name)?;
        let job: SetupJob = read_message(&mut pipe)?;
        let outcome = work(&mut pipe, job);
        let reply = match outcome {
            Ok(()) => FromSetup::Done,
            Err(Failure::Installer(code)) => FromSetup::InstallerFailed { code },
            Err(Failure::Other(error)) => FromSetup::Failed { error },
        };
        write_message(&mut pipe, &reply)
    }

    /// Why the work stopped.
    #[derive(Debug, PartialEq, Eq)]
    enum Failure {
        /// The installer did not succeed: its exit code, or `None` when it never ended.
        Installer(Option<u32>),
        Other(String),
    }

    impl From<String> for Failure {
        fn from(error: String) -> Self {
            Self::Other(error)
        }
    }

    fn work(pipe: &mut PipeStream, job: SetupJob) -> Result<(), Failure> {
        // First, so Roblox finds itself signed in when the launcher starts it.
        if let Some(sign_in) = &job.sign_in {
            tell(pipe, "writing Roblox's saved sign-in");
            write_sign_in_at(&cookies_path()?, sign_in)?;
        }
        if let Some(install) = &job.install {
            // Everything the installer starts belongs to it.
            let family = Family::of_this_process();
            tell(pipe, &format!("running {}", install.installer));
            run_installer(install)?;
            tell(pipe, "installer finished; checking what it installed");
            check_installed(&install.installed)?;
            match family {
                Ok(family) => {
                    // Corestrap is told not to open it.
                    let opens = if install.args.iter().any(|a| a == "-nolaunch") {
                        Duration::ZERO
                    } else {
                        OPENS_WITHIN
                    };
                    let closed =
                        close_opened(opens, STAYS_CLOSED, || family.end(PLAYER).unwrap_or(0));
                    tell(
                        pipe,
                        if closed {
                            "closed the Roblox the installer opened"
                        } else {
                            "the installer opened no Roblox to close"
                        },
                    );
                }
                Err(e) => tell(pipe, &format!("cannot tell what the installer opens: {e}")),
            }
            if let Some(sign_in) = &job.sign_in {
                let path = cookies_path()?;
                if !holds_sign_in(&path, sign_in) {
                    tell(pipe, "Roblox dropped its saved sign-in; writing it again");
                    write_sign_in_at(&path, sign_in)?;
                }
            }
        }
        drop(job.sign_in);
        if let Some(files) = &job.tune {
            tell(pipe, "writing Roblox's settings");
            if roblox_running() {
                return Err(ROBLOX_OPEN.to_owned().into());
            }
            tune_in(&local_app_data()?, files)?;
        }
        Ok(())
    }

    /// Closes the Roblox an installer opens as it finishes, which would sit there on
    /// its sign-in page: `end` ends what there is of it and says how many. Waits up to
    /// `opens` for one, then until none came back for `stays`. Whether there was one.
    fn close_opened(opens: Duration, stays: Duration, mut end: impl FnMut() -> usize) -> bool {
        let mut closed = false;
        let mut until = Instant::now() + opens;
        loop {
            if end() > 0 {
                closed = true;
                until = Instant::now() + stays;
            } else if Instant::now() >= until {
                return closed;
            }
            thread::sleep(Duration::from_millis(100).min(stays));
        }
    }

    fn local_app_data() -> Result<PathBuf, String> {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .ok_or_else(|| "%LOCALAPPDATA% is not set".into())
    }

    /// Writes Roblox's settings file, the FastFlags and Corestrap's settings
    /// under `local` (`%LOCALAPPDATA%`), keeping whatever else they hold.
    fn tune_in(local: &Path, files: &RobloxFiles) -> Result<(), String> {
        let basic = local.join("Roblox").join("GlobalBasicSettings_13.xml");
        let existing = read_optional(&basic)?;
        let text = patch_basic_settings(existing.as_deref(), &files.basic_settings)
            .map_err(|e| format!("{}: {e}", basic.display()))?;
        write_file(&basic, &text)?;

        let flag_files = match files.fast_flags_in {
            FlagsFolder::Corestrap => vec![
                local
                    .join("Corestrap")
                    .join("Modifications")
                    .join("ClientSettings")
                    .join("ClientAppSettings.json"),
            ],
            FlagsFolder::RobloxVersions => roblox_versions(&local.join("Roblox").join("Versions"))
                .into_iter()
                .map(|v| v.join("ClientSettings").join("ClientAppSettings.json"))
                .collect(),
        };
        for path in flag_files {
            merge_into(&path, &files.fast_flags)?;
        }
        if let Some(settings) = &files.corestrap_settings {
            merge_into(&local.join("Corestrap").join("Settings.json"), settings)?;
        }
        Ok(())
    }

    /// Whether this account has Roblox open. Unknown counts as not.
    fn roblox_running() -> bool {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
            (Ok(domain), Ok(name)) => format!("{domain}\\{name}"),
            _ => return false,
        };
        Command::new("tasklist")
            .args([
                "/FI",
                "IMAGENAME eq RobloxPlayerBeta.exe",
                "/FI",
                &format!("USERNAME eq {user}"),
                "/FO",
                "CSV",
                "/NH",
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .is_ok_and(|out| {
                String::from_utf8_lossy(&out.stdout)
                    .to_ascii_lowercase()
                    .contains("robloxplayerbeta.exe")
            })
    }

    /// Folders under `versions` holding a `RobloxPlayerBeta.exe`.
    fn roblox_versions(versions: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(versions) else {
            return Vec::new();
        };
        entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.join("RobloxPlayerBeta.exe").is_file())
            .collect()
    }

    fn merge_into(
        path: &Path,
        values: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        let existing = read_optional(path)?;
        let text = merge_json(existing.as_deref(), values)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        write_file(path, &text)
    }

    fn read_optional(path: &Path) -> Result<Option<String>, String> {
        match fs::read_to_string(path) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    /// Through a temporary file, so a reader never sees half a file.
    fn write_file(path: &Path, text: &str) -> Result<(), String> {
        let folder = path.parent().ok_or("no folder")?;
        fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        let temp = path.with_extension("nim-tmp");
        fs::write(&temp, text).map_err(|e| format!("{}: {e}", temp.display()))?;
        fs::rename(&temp, path).map_err(|e| format!("{}: {e}", path.display()))
    }

    fn tell(pipe: &mut PipeStream, step: &str) {
        let _ = write_message(pipe, &FromSetup::Progress { step: step.into() });
    }

    /// `%LOCALAPPDATA%\Roblox\LocalStorage\RobloxCookies.dat`.
    fn cookies_path() -> Result<PathBuf, String> {
        let local = std::env::var_os("LOCALAPPDATA").ok_or("%LOCALAPPDATA% is not set")?;
        Ok(PathBuf::from(local)
            .join("Roblox")
            .join("LocalStorage")
            .join("RobloxCookies.dat"))
    }

    /// Seals the sign-in with this account's (or the PC's) DPAPI key, writes it
    /// to `path` (Roblox's `RobloxCookies.dat`) and checks it opens again.
    fn write_sign_in_at(path: &Path, sign_in: &SignInFile) -> Result<(), String> {
        let plain = sign_in.inner.expose().as_bytes();
        let sealed = secrets::protect_with(plain, sign_in.local_machine)
            .map_err(|e| format!("sealing the sign-in: {e}"))?;
        let bytes = match &sign_in.outer {
            CookieOuter::Json { json, field } => {
                let mut json = json.clone();
                json[field.as_str()] = serde_json::Value::String(BASE64.encode(&sealed));
                serde_json::to_vec(&json).map_err(|e| e.to_string())?
            }
            CookieOuter::Raw(_) => sealed,
        };
        let folder = path.parent().ok_or("no folder")?;
        fs::create_dir_all(folder).map_err(|e| format!("{}: {e}", folder.display()))?;
        // Older versions kept the replaced file beside it: a sign-in left on
        // disk. None is made now, and one left behind is deleted.
        let _ = fs::remove_file(path.with_extension("dat.nim-bak"));
        let temp = path.with_extension("dat.nim-tmp");
        fs::write(&temp, &bytes).map_err(|e| format!("{}: {e}", temp.display()))?;
        fs::rename(&temp, path).map_err(|e| format!("{}: {e}", path.display()))?;
        // Check it opens again as this account.
        if open_sign_in(path, sign_in)?.as_slice() != plain {
            return Err("the saved sign-in read back differently".into());
        }
        Ok(())
    }

    /// Whether `path` still holds a sign-in. Roblox may have added to it, so any does.
    fn holds_sign_in(path: &Path, sign_in: &SignInFile) -> bool {
        open_sign_in(path, sign_in).is_ok_and(|plain| {
            plain
                .windows(COOKIE_MARK.len())
                .any(|part| part == COOKIE_MARK.as_bytes())
        })
    }

    /// What `path`, laid out as `sign_in`, holds for this account.
    fn open_sign_in(path: &Path, sign_in: &SignInFile) -> Result<Zeroizing<Vec<u8>>, String> {
        let written = fs::read(path).map_err(|e| e.to_string())?;
        let sealed = match &sign_in.outer {
            CookieOuter::Json { field, .. } => {
                let json: serde_json::Value =
                    serde_json::from_slice(&written).map_err(|e| e.to_string())?;
                let text = json[field.as_str()]
                    .as_str()
                    .ok_or("written file has no data")?;
                BASE64.decode(text).map_err(|e| e.to_string())?
            }
            CookieOuter::Raw(_) => written,
        };
        secrets::unprotect(&sealed).map_err(|e| format!("reading it back: {e}"))
    }

    fn run_installer(install: &Install) -> Result<(), Failure> {
        let mut child = Command::new(&install.installer)
            .args(&install.args)
            .spawn()
            .map_err(|e| format!("cannot start {}: {e}", install.installer))?;
        let deadline = Instant::now() + Duration::from_secs(INSTALL_TIMEOUT_SECS);
        loop {
            match child.try_wait().map_err(|e| e.to_string())? {
                Some(status) if status.success() => return Ok(()),
                Some(status) => {
                    return Err(Failure::Installer(status.code().map(|code| code as u32)));
                }
                None if Instant::now() > deadline => {
                    let _ = child.kill();
                    return Err(Failure::Installer(None));
                }
                None => thread::sleep(Duration::from_millis(500)),
            }
        }
    }

    /// Waits until every file in `installed` exists under `%LOCALAPPDATA%`: an
    /// installer may hand the work to another process and exit first.
    fn check_installed(installed: &[String]) -> Result<(), String> {
        if installed.is_empty() {
            return Ok(());
        }
        let local =
            PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("%LOCALAPPDATA% is not set")?);
        let deadline = Instant::now() + Duration::from_secs(5 * 60);
        loop {
            let missing = installed.iter().find(|p| !exists(&local, p));
            match missing {
                None => return Ok(()),
                Some(p) if Instant::now() > deadline => {
                    return Err(format!(
                        "the installer finished but %LOCALAPPDATA%\\{p} is not there"
                    ));
                }
                Some(_) => thread::sleep(Duration::from_secs(2)),
            }
        }
    }

    /// Whether `pattern` (relative, `*` standing for one folder or file name)
    /// names a file under `base`.
    fn exists(base: &Path, pattern: &str) -> bool {
        let parts: Vec<&str> = pattern
            .split(['\\', '/'])
            .filter(|p| !p.is_empty())
            .collect();
        matches(base, &parts)
    }

    fn matches(base: &Path, parts: &[&str]) -> bool {
        let Some((first, rest)) = parts.split_first() else {
            return base.is_file();
        };
        if *first == "*" {
            let Ok(entries) = fs::read_dir(base) else {
                return false;
            };
            entries.flatten().any(|entry| matches(&entry.path(), rest))
        } else {
            matches(&base.join(first), rest)
        }
    }

    /// The service makes the pipe as it starts this program: it may not be there yet.
    fn connect(name: &str) -> io::Result<PipeStream> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match pipe::connect(name, 2_000) {
                Ok(stream) => return Ok(stream),
                Err(pipe::ConnectError::NotRunning) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => return Err(io::Error::other(e)),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use nim_core::roblox::{RawMarker, Secret};
        use nim_core::tuning::BasicSetting;
        use std::collections::BTreeMap;

        struct Folder(PathBuf);

        impl Folder {
            fn new(name: &str) -> Self {
                let path = std::env::temp_dir().join(format!(
                    "nim-setup-test-{name}-{}-{:?}",
                    std::process::id(),
                    thread::current().id()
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

        fn touch(path: &Path) {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"x").unwrap();
        }

        /// Not a test: the program `an_installer_that_crashes` runs. It ends as
        /// Roblox's installer did on people's PCs, with a real 0xC0000409.
        #[test]
        #[ignore = "ends the test program: run by an_installer_that_crashes_is_reported"]
        fn crash_like_robloxs_installer() {
            // Only when it is run alone, on purpose.
            if std::env::args().any(|a| a == "setup::tests::crash_like_robloxs_installer") {
                std::process::abort();
            }
        }

        #[test]
        fn an_installer_that_crashes_is_reported() {
            let install = Install {
                installer: std::env::current_exe().unwrap().display().to_string(),
                args: [
                    "--ignored",
                    "--exact",
                    "setup::tests::crash_like_robloxs_installer",
                ]
                .map(String::from)
                .to_vec(),
                installed: Vec::new(),
            };
            assert_eq!(
                run_installer(&install),
                Err(Failure::Installer(Some(0xC000_0409)))
            );
        }

        #[test]
        fn an_installer_that_fails_gives_its_exit_code() {
            let install = Install {
                installer: "cmd.exe".into(),
                args: ["/c", "exit 3"].map(String::from).to_vec(),
                installed: Vec::new(),
            };
            assert_eq!(run_installer(&install), Err(Failure::Installer(Some(3))));
        }

        #[test]
        fn installed_files_are_found_with_wildcard_folders() {
            let folder = Folder::new("exists");
            let base = &folder.0;
            touch(&base.join(r"Roblox\Versions\version-1\RobloxPlayerBeta.exe"));
            assert!(exists(base, r"Roblox\Versions\*\RobloxPlayerBeta.exe"));
            assert!(exists(base, "Roblox/Versions/*/RobloxPlayerBeta.exe"));
            assert!(exists(
                base,
                r"Roblox\Versions\version-1\RobloxPlayerBeta.exe"
            ));
            assert!(!exists(base, r"Roblox\Versions\*\RobloxStudio.exe"));
            // A folder is not a file.
            assert!(!exists(base, r"Roblox\Versions\*"));
            assert!(!exists(base, r"Corestrap\*\Corestrap.exe"));
            assert!(matches(
                &base.join(r"Roblox\Versions\version-1\RobloxPlayerBeta.exe"),
                &[]
            ));
        }

        #[test]
        fn roblox_versions_are_folders_with_the_player() {
            let folder = Folder::new("versions");
            touch(&folder.0.join(r"version-a\RobloxPlayerBeta.exe"));
            touch(&folder.0.join(r"version-b\RobloxStudioBeta.exe"));
            assert_eq!(roblox_versions(&folder.0), vec![folder.0.join("version-a")]);
            assert!(roblox_versions(&folder.0.join("none")).is_empty());
        }

        fn sign_in(outer: CookieOuter) -> SignInFile {
            SignInFile {
                inner: Secret::new(format!("{{\"cookie\":\"{COOKIE_MARK}abc\"}}")),
                outer,
                local_machine: false,
            }
        }

        #[test]
        fn a_raw_sign_in_is_sealed_for_this_account() {
            let folder = Folder::new("raw");
            let path = folder.0.join(r"LocalStorage\RobloxCookies.dat");
            let file = sign_in(CookieOuter::Raw(RawMarker::Raw));
            write_sign_in_at(&path, &file).unwrap();
            let sealed = fs::read(&path).unwrap();
            assert!(!String::from_utf8_lossy(&sealed).contains(COOKIE_MARK));
            let opened = secrets::unprotect(&sealed).unwrap();
            assert_eq!(opened.as_slice(), file.inner.expose().as_bytes());
            assert!(!path.with_extension("dat.nim-tmp").exists());
        }

        #[test]
        fn a_sign_in_roblox_dropped_is_noticed() {
            let folder = Folder::new("dropped");
            let path = folder.0.join("RobloxCookies.dat");
            let file = sign_in(CookieOuter::Raw(RawMarker::Raw));
            assert!(!holds_sign_in(&path, &file), "no file");
            write_sign_in_at(&path, &file).unwrap();
            assert!(holds_sign_in(&path, &file));
            let signed_out = SignInFile {
                inner: Secret::new("{}".to_owned()),
                ..file.clone()
            };
            write_sign_in_at(&path, &signed_out).unwrap();
            assert!(!holds_sign_in(&path, &file));
        }

        #[test]
        fn roblox_is_closed_when_it_opens_and_when_it_comes_back() {
            let (opens, stays) = (Duration::from_secs(5), Duration::from_millis(50));
            // Opens a moment after the installer, and once more after it was closed.
            let mut looks = [0, 0, 1, 1].into_iter();
            assert!(close_opened(opens, stays, || looks.next().unwrap_or(0)));
            assert!(looks.next().is_none());
            // Never opens.
            assert!(!close_opened(stays, stays, || 0));
        }

        #[test]
        fn a_json_sign_in_keeps_its_other_fields() {
            let folder = Folder::new("json");
            let path = folder.0.join("RobloxCookies.dat");
            // One left by an older version: a sign-in on disk, deleted now.
            touch(&path.with_extension("dat.nim-bak"));
            let json = serde_json::json!({ "CookiesVersion": "1", "CookiesData": "" });
            let file = sign_in(CookieOuter::Json {
                json,
                field: "CookiesData".into(),
            });
            write_sign_in_at(&path, &file).unwrap();
            let written: serde_json::Value =
                serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(written["CookiesVersion"], "1");
            let sealed = BASE64
                .decode(written["CookiesData"].as_str().unwrap())
                .unwrap();
            let opened = secrets::unprotect(&sealed).unwrap();
            assert_eq!(opened.as_slice(), file.inner.expose().as_bytes());
            assert!(!path.with_extension("dat.nim-bak").exists());
        }

        #[test]
        fn tuning_writes_every_file_and_keeps_the_rest() {
            let folder = Folder::new("tune");
            let local = &folder.0;
            touch(&local.join(r"Roblox\Versions\version-1\RobloxPlayerBeta.exe"));
            let flags =
                local.join(r"Roblox\Versions\version-1\ClientSettings\ClientAppSettings.json");
            fs::create_dir_all(flags.parent().unwrap()).unwrap();
            fs::write(&flags, r#"{"FFlagKept": "True"}"#).unwrap();
            let files = RobloxFiles {
                basic_settings: vec![BasicSetting {
                    kind: "int".into(),
                    name: "FramerateCap".into(),
                    value: "60".into(),
                }],
                fast_flags: BTreeMap::from([("DFIntTaskSchedulerTargetFps".into(), "60".into())]),
                fast_flags_in: FlagsFolder::RobloxVersions,
                corestrap_settings: Some(BTreeMap::from([("Theme".into(), "\"Dark\"".into())])),
            };
            tune_in(local, &files).unwrap();

            let basic =
                fs::read_to_string(local.join(r"Roblox\GlobalBasicSettings_13.xml")).unwrap();
            assert!(
                basic.contains(r#"<int name="FramerateCap">60</int>"#),
                "{basic}"
            );
            let flags: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&flags).unwrap()).unwrap();
            assert_eq!(flags["FFlagKept"], "True");
            assert_eq!(flags["DFIntTaskSchedulerTargetFps"], 60);
            let corestrap: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(local.join(r"Corestrap\Settings.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(corestrap["Theme"], "Dark");
            assert!(
                read_optional(&local.join("missing.json"))
                    .unwrap()
                    .is_none()
            );
        }
    }
}
