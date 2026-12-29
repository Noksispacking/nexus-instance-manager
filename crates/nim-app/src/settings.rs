//! The manager's own settings, kept per Windows user in
//! `%APPDATA%\\nexus-instance-manager\\manager.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use nim_core::view::{
    DEFAULT_PREVIEW_FPS, FOCUSED_FPS, OPEN_FPS_CHOICES, PREVIEW_FPS_CHOICES, PreviewSize,
    Resolution,
};
use serde::{Deserialize, Serialize};

// Not `Eq`: `extra` may hold floats.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Frames per second of the live previews.
    pub preview_fps: u32,
    pub preview_size: PreviewSize,
    /// The most pictures per second of the open instance.
    pub open_fps: u32,
    /// Live numbers over the open instance (the developer overlay).
    pub developer_overlay: bool,
    /// The previews are blurred and not refreshed (0 fps); an instance opened
    /// from its preview still shows live.
    pub hide_previews: bool,
    /// The instances' names in the order the person dragged them into; empty
    /// until they do. Instances not named here follow, in the service's order.
    pub instance_order: Vec<String>,
    /// The setup wizard was finished or skipped once, so it no longer opens by
    /// itself when there are no instances (it still does without the service).
    pub setup_done: bool,
    /// Which saved private server (by its name in `servers`) each instance joins,
    /// by instance name. Kept after the table of values, as TOML needs.
    pub instance_servers: BTreeMap<String, String>,
    /// A new screen size for an instance, kept until it next starts from the
    /// manager (chosen while Roblox ran, so as not to reconnect it then), by
    /// instance name.
    pub pending_resolutions: BTreeMap<String, Resolution>,
    /// Private servers saved by name, in the order they were added.
    pub servers: Vec<SavedServer>,
    /// The file could not be read, so it is not written over until the person
    /// chooses to (`LoadProblem`).
    #[serde(skip)]
    pub read_only: bool,
    /// Keys this version does not know (a newer manager's, say): kept as they were
    /// when the file is written again, instead of being dropped.
    #[serde(flatten)]
    pub extra: toml::Table,
}

/// What was wrong with `manager.toml` when it was read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadProblem {
    /// It could not be read at all (locked, no permission): the defaults are
    /// used and the file is left alone.
    Unreadable { error: String },
    /// It is not valid TOML: a copy was kept at `backup`, the defaults are used,
    /// and the file is left alone until reset.
    Broken {
        error: String,
        backup: Option<PathBuf>,
    },
    /// Some values were of the wrong kind and were replaced by their defaults;
    /// the rest (servers, order) was kept. The original was copied to `backup`.
    Repaired {
        fields: Vec<String>,
        backup: Option<PathBuf>,
    },
}

impl LoadProblem {
    /// One line on what happened, for the notice in the window.
    pub fn summary(&self) -> String {
        match self {
            Self::Unreadable { error } => format!(
                "The manager's settings file could not be read ({error}). Defaults are \
                 used for now, and nothing is saved over the file."
            ),
            Self::Broken { error, backup } => format!(
                "The manager's settings file is damaged ({error}). Defaults are used for \
                 now, and nothing is saved over the file until you reset it.{}",
                backup_note(backup.as_deref())
            ),
            Self::Repaired { fields, backup } => format!(
                "Some of the manager's settings could not be read ({}) and were set back \
                 to their defaults; the rest was kept.{}",
                fields.join(", "),
                backup_note(backup.as_deref())
            ),
        }
    }

    /// The defaults are in use and saving is held back.
    pub fn blocks_saving(&self) -> bool {
        !matches!(self, Self::Repaired { .. })
    }
}

fn backup_note(backup: Option<&Path>) -> String {
    backup.map_or_else(String::new, |b| {
        format!(" A copy of the file is at {}.", b.display())
    })
}

/// A private server an instance can be sent to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedServer {
    pub name: String,
    /// Its web link (`https://www.roblox.com/share?code=…`) or deep link.
    pub link: String,
}

impl Settings {
    /// The saved server `instance` joins, if one is chosen and still saved.
    pub fn server_for(&self, instance: &str) -> Option<&SavedServer> {
        let name = self.instance_servers.get(instance)?;
        self.servers.iter().find(|s| &s.name == name)
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            preview_fps: DEFAULT_PREVIEW_FPS,
            preview_size: PreviewSize::default(),
            open_fps: FOCUSED_FPS,
            developer_overlay: false,
            hide_previews: false,
            instance_order: Vec::new(),
            setup_done: false,
            instance_servers: BTreeMap::new(),
            pending_resolutions: BTreeMap::new(),
            servers: Vec::new(),
            read_only: false,
            extra: toml::Table::new(),
        }
    }
}

pub fn path() -> Option<PathBuf> {
    in_folder("nexus-instance-manager")
}

/// `%APPDATA%\<folder>\manager.toml`.
fn in_folder(folder: &str) -> Option<PathBuf> {
    Some(
        PathBuf::from(std::env::var_os("APPDATA")?)
            .join(folder)
            .join("manager.toml"),
    )
}

/// Copies the settings from NIM's folder of before it was renamed, unless there
/// are some at `path` already. The old file stays, for an older version still
/// installed.
fn take_over(old: &Path, path: &Path) -> io::Result<()> {
    if path.exists() || !old.exists() {
        return Ok(());
    }
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    // Renamed into place, so that no half-written file is ever read.
    let part = path.with_extension(format!("{}.part", std::process::id()));
    fs::copy(old, &part)?;
    fs::rename(&part, path)
}

impl Settings {
    /// The saved settings, or the defaults if there are none; with what was
    /// wrong with the file, if anything was. A damaged file is never written
    /// over by the defaults: see `LoadProblem`.
    pub fn load() -> (Self, Option<LoadProblem>) {
        match path() {
            Some(path) => {
                if let Some(old) = in_folder(nim_core::old_names::FOLDER)
                    && let Err(e) = take_over(&old, &path)
                {
                    tracing::warn!("cannot copy the settings from {}: {e}", old.display());
                }
                Self::load_from(&path)
            }
            None => (Self::default(), None),
        }
    }

    pub fn load_from(path: &Path) -> (Self, Option<LoadProblem>) {
        let text = match fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return (Self::default(), None),
            Err(e) => {
                tracing::warn!("cannot read {}: {e}", path.display());
                let settings = Self {
                    read_only: true,
                    ..Self::default()
                };
                return (
                    settings,
                    Some(LoadProblem::Unreadable {
                        error: e.to_string(),
                    }),
                );
            }
        };
        let (settings, problem) = Self::parse(&text);
        let problem = problem.map(|problem| {
            let backup = keep_copy(path);
            tracing::warn!("{} could not be read whole: {problem:?}", path.display());
            match problem {
                Parsed::Broken(error) => LoadProblem::Broken { error, backup },
                Parsed::Repaired(fields) => LoadProblem::Repaired { fields, backup },
            }
        });
        let read_only = problem.as_ref().is_some_and(LoadProblem::blocks_saving);
        (
            Self {
                read_only,
                ..settings.checked()
            },
            problem,
        )
    }

    /// Reads `text`, keeping every value that can be read: a value of the
    /// wrong kind falls back to its default without losing the others.
    fn parse(text: &str) -> (Self, Option<Parsed>) {
        if let Ok(settings) = toml::from_str::<Self>(text) {
            return (settings, None);
        }
        let table: toml::Table = match toml::from_str(text) {
            Ok(table) => table,
            Err(e) => {
                let error = e.message().to_owned();
                return (Self::default(), Some(Parsed::Broken(error)));
            }
        };
        let mut kept = toml::Table::new();
        let mut dropped = Vec::new();
        for (key, value) in table {
            let mut tried = kept.clone();
            tried.insert(key.clone(), value);
            if Self::deserialize(tried.clone()).is_ok() {
                kept = tried;
            } else {
                dropped.push(key);
            }
        }
        let settings = Self::deserialize(kept).unwrap_or_default();
        (settings, Some(Parsed::Repaired(dropped)))
    }

    /// Replaces values that are not offered with the defaults.
    fn checked(mut self) -> Self {
        if !PREVIEW_FPS_CHOICES.contains(&self.preview_fps) {
            self.preview_fps = DEFAULT_PREVIEW_FPS;
        }
        if !OPEN_FPS_CHOICES.contains(&self.open_fps) {
            self.open_fps = FOCUSED_FPS;
        }
        self
    }

    /// Forgets what is kept for an instance that is gone.
    pub fn forget_instance(&mut self, name: &str) {
        self.instance_order.retain(|n| n != name);
        self.instance_servers.remove(name);
        self.pending_resolutions.remove(name);
    }

    pub fn save(&self) {
        if self.read_only {
            tracing::info!("not saving the manager's settings: the file could not be read");
            return;
        }
        let Some(path) = path() else {
            return;
        };
        if let Err(e) = self.save_to(&path) {
            tracing::warn!("cannot save {}: {e}", path.display());
        }
    }

    #[cfg(test)]
    fn save_to_unless_read_only(&self, path: &Path) {
        if !self.read_only {
            self.save_to(path).unwrap();
        }
    }

    /// Writes the settings to a file beside `path` and then moves it over
    /// `path`, so a crash part way leaves the old file whole.
    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self).map_err(io::Error::other)?;
        let temporary = path.with_extension("toml.tmp");
        fs::write(&temporary, text)?;
        fs::rename(&temporary, path)
    }
}

#[derive(Debug)]
enum Parsed {
    /// Not TOML at all.
    Broken(String),
    /// TOML, with these keys unreadable.
    Repaired(Vec<String>),
}

/// Copies `path` to `manager.toml.broken-<seconds>` beside it; the copy's path.
fn keep_copy(path: &Path) -> Option<PathBuf> {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let name = format!("{}.broken-{seconds}", path.file_name()?.to_string_lossy());
    let backup = path.with_file_name(name);
    match fs::copy(path, &backup) {
        Ok(_) => Some(backup),
        Err(e) => {
            tracing::warn!("cannot copy {} aside: {e}", path.display());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_or_unoffered_values_fall_back() {
        let parsed: Settings = toml::from_str("preview_fps = 7\nfuture = 1").unwrap_or_default();
        assert_eq!(parsed.checked().preview_fps, DEFAULT_PREVIEW_FPS);
        let parsed: Settings = toml::from_str("preview_fps = 10").unwrap();
        assert_eq!(parsed.preview_size, PreviewSize::Small);
        assert_eq!(parsed.checked().preview_fps, 10);
        let parsed: Settings = toml::from_str("preview_size = \"large\"").unwrap();
        assert_eq!(parsed.preview_size, PreviewSize::Large);
        assert!(!parsed.developer_overlay, "off unless turned on");
        let parsed: Settings = toml::from_str("developer_overlay = true").unwrap();
        assert!(parsed.developer_overlay);
        assert_eq!(parsed.open_fps, 60, "full rate unless capped");
        let parsed: Settings = toml::from_str("open_fps = 30").unwrap();
        assert_eq!(parsed.checked().open_fps, 30);
        let parsed: Settings = toml::from_str("open_fps = 45").unwrap();
        assert_eq!(parsed.checked().open_fps, 60);
        assert!(
            Settings::default().instance_order.is_empty(),
            "no order unless dragged"
        );
        let parsed: Settings = toml::from_str("instance_order = [\"b\", \"a\"]").unwrap();
        assert_eq!(parsed.instance_order, ["b", "a"]);
    }

    #[test]
    fn servers_are_saved_and_read_back() {
        let mut settings = Settings::default();
        settings.servers.push(SavedServer {
            name: "server1".into(),
            link: "https://www.roblox.com/share?code=a&type=Server".into(),
        });
        settings
            .instance_servers
            .insert("demo-1".into(), "server1".into());
        settings
            .instance_servers
            .insert("demo-2".into(), "gone".into());
        let text = toml::to_string_pretty(&settings).unwrap();
        let read: Settings = toml::from_str(&text).unwrap();
        assert_eq!(read, settings);
        assert_eq!(read.server_for("demo-1").unwrap().name, "server1");
        assert!(read.server_for("demo-2").is_none(), "deleted server");
        assert!(read.server_for("demo-3").is_none(), "none chosen");
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nim-settings-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join("manager.toml")
    }

    fn backups(path: &Path) -> Vec<PathBuf> {
        fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.to_string_lossy().contains(".broken-"))
            .collect()
    }

    #[test]
    fn a_missing_file_gives_the_defaults_without_a_problem() {
        let path = scratch("missing");
        let (settings, problem) = Settings::load_from(&path);
        assert_eq!(settings, Settings::default());
        assert!(problem.is_none());
        assert!(!settings.read_only);
    }

    #[test]
    fn a_broken_file_is_copied_aside_and_never_written_over() {
        let path = scratch("broken");
        let original = "preview_fps = 5\n[[servers]\nname = \"a\"";
        fs::write(&path, original).unwrap();
        let (settings, problem) = Settings::load_from(&path);
        assert!(matches!(
            problem,
            Some(LoadProblem::Broken {
                backup: Some(_),
                ..
            })
        ));
        assert!(settings.read_only, "saving is held back");
        settings.save_to_unless_read_only(&path);
        assert_eq!(fs::read_to_string(&path).unwrap(), original, "left alone");
        let copies = backups(&path);
        assert_eq!(copies.len(), 1);
        assert_eq!(fs::read_to_string(&copies[0]).unwrap(), original);
    }

    #[test]
    fn values_of_the_wrong_kind_fall_back_and_the_rest_is_kept() {
        let path = scratch("repaired");
        fs::write(
            &path,
            "preview_fps = \"fast\"\ninstance_order = [\"b\", \"a\"]\n\
             [instance_servers]\nb = \"s\"\n[[servers]]\nname = \"s\"\nlink = \"x\"\n",
        )
        .unwrap();
        let (settings, problem) = Settings::load_from(&path);
        match problem {
            Some(LoadProblem::Repaired { fields, backup }) => {
                assert_eq!(fields, ["preview_fps"]);
                assert!(backup.is_some());
            }
            other => panic!("expected a repair, got {other:?}"),
        }
        assert_eq!(settings.preview_fps, DEFAULT_PREVIEW_FPS);
        assert_eq!(settings.instance_order, ["b", "a"]);
        assert_eq!(settings.servers.len(), 1);
        assert_eq!(settings.server_for("b").unwrap().link, "x");
        assert!(!settings.read_only, "a repaired file can be saved");
    }

    #[test]
    fn saving_replaces_the_file_whole() {
        let path = scratch("save");
        let mut settings = Settings::default();
        settings
            .pending_resolutions
            .insert("a".into(), Resolution::new(1366, 768));
        settings.save_to(&path).unwrap();
        assert!(!path.with_extension("toml.tmp").exists());
        let (read, problem) = Settings::load_from(&path);
        assert!(problem.is_none());
        assert_eq!(read, settings);
    }

    #[test]
    fn unknown_keys_are_kept_when_saving() {
        let path = scratch("unknown");
        fs::write(
            &path,
            "preview_fps = 10\nfuture_ratio = 1.5\n\
             [[servers]]\nname = \"s\"\nlink = \"x\"\n\
             [future_table]\ndepth = 3\n",
        )
        .unwrap();
        let (mut settings, problem) = Settings::load_from(&path);
        assert!(problem.is_none(), "unknown keys are not a problem");
        assert_eq!(settings.preview_fps, 10);
        settings.developer_overlay = true;
        settings.save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let table: toml::Table = toml::from_str(&text).unwrap();
        assert_eq!(table["future_ratio"].as_float(), Some(1.5));
        assert_eq!(table["future_table"]["depth"].as_integer(), Some(3));
        assert_eq!(table["developer_overlay"].as_bool(), Some(true));
        let (read, problem) = Settings::load_from(&path);
        assert!(problem.is_none());
        assert_eq!(read, settings);
    }

    #[test]
    fn settings_from_the_old_folder_are_copied_once() {
        let old = scratch("take-over-old");
        let new = scratch("take-over-new").with_file_name("copied.toml");
        let _ = fs::remove_file(&new);
        take_over(&old.with_file_name("none.toml"), &new).unwrap();
        assert!(!new.exists(), "nothing to copy");
        fs::write(&old, "preview_fps = 10\n").unwrap();
        take_over(&old, &new).unwrap();
        assert_eq!(fs::read_to_string(&new).unwrap(), "preview_fps = 10\n");
        fs::write(&old, "preview_fps = 20\n").unwrap();
        take_over(&old, &new).unwrap();
        assert_eq!(
            fs::read_to_string(&new).unwrap(),
            "preview_fps = 10\n",
            "the new settings are never written over"
        );
        assert!(old.exists());
    }

    #[test]
    fn forgetting_an_instance_drops_everything_kept_for_it() {
        let mut settings = Settings {
            instance_order: vec!["a".into(), "b".into()],
            ..Settings::default()
        };
        settings.instance_servers.insert("a".into(), "s".into());
        settings
            .pending_resolutions
            .insert("a".into(), Resolution::new(1366, 768));
        settings.forget_instance("a");
        assert_eq!(settings.instance_order, ["b"]);
        assert!(settings.instance_servers.is_empty());
        assert!(settings.pending_resolutions.is_empty());
    }
}
