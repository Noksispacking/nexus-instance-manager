//! `service.toml`, read and changed safely: one change at a time, in this
//! process and across processes (the service and `nexus-instance-manager-service` commands), each
//! written whole and flushed, with the last good file kept as a backup, and
//! keys this version does not know kept as they were. Keys earlier versions
//! wrote that no version reads any more ([`RETIRED`]) are neither reported nor
//! kept: the next write drops them.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use toml::{Table, Value};

use crate::{ServiceConfig, StoreError, update_launchers, write_atomically};

/// Keys earlier versions wrote that mean nothing now, as paths like those in
/// [`Loaded::unknown`].
const RETIRED: &[&str] = &[
    // NIM has no encoder (protocol 30).
    "video.encode_gpu",
    "video.encode_on_cpu",
];

/// The settings as read, with what the file holds that this version ignores.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Loaded {
    pub config: ServiceConfig,
    /// Keys this version does not know, as paths such as `tuning.shade` or
    /// `launcher[corestrap].future`, sorted. Kept when the file is written.
    /// Retired keys are not among them.
    pub unknown: Vec<String>,
    /// The file could not be read, and this is why: the settings came from
    /// the backup instead (only from [`ConfigStore::load_at_start`]).
    pub recovered_from: Option<String>,
}

/// `service.toml`, changed one writer at a time.
#[derive(Debug)]
pub struct ConfigStore {
    path: PathBuf,
    /// Writers in this process, one at a time.
    writing: Mutex<()>,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            writing: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The last good file, kept beside it.
    pub fn backup_path(&self) -> PathBuf {
        with_suffix(&self.path, ".bak")
    }

    fn lock_path(&self) -> PathBuf {
        with_suffix(&self.path, ".lock")
    }

    /// Reads the file; changes nothing.
    pub fn load(&self) -> Result<Loaded, StoreError> {
        read(&self.path).map(|(loaded, _)| loaded)
    }

    /// Reads the file as the service starts: if it cannot be read (cut short by
    /// a power cut, say), the backup is used instead and `recovered_from` says
    /// why; launchers that earlier versions wrote are brought up to date and
    /// written back, and so is a file that holds retired keys, without them.
    pub fn load_at_start(&self) -> Result<Loaded, StoreError> {
        let (mut loaded, retired) = match read(&self.path) {
            Ok(read) => read,
            Err(error @ StoreError::Parse { .. }) => match read(&self.backup_path()) {
                Ok((mut loaded, retired)) => {
                    loaded.recovered_from = Some(error.to_string());
                    // The damaged file is kept aside, then replaced by the backup.
                    let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
                    let _ = fs::copy(&self.path, with_suffix(&self.path, ".damaged"));
                    if let Ok(text) = fs::read_to_string(self.backup_path()) {
                        let _ = write_atomically(&self.path, &text);
                    }
                    (loaded, retired)
                }
                Err(_) => return Err(error),
            },
            Err(error) => return Err(error),
        };
        let mut launchers = loaded.config.launchers.clone();
        if update_launchers(&mut launchers) {
            loaded.config.launchers = launchers.clone();
            // Kept in memory even if the file cannot be written.
            let _ = self.update(|c| c.launchers = launchers);
        } else if retired {
            // Rewritten as it is, which drops them.
            let _ = self.update(|_| ());
        }
        Ok(loaded)
    }

    /// Reads the file (or the defaults, if there is none), lets `change` change
    /// it, and writes it back, keeping unknown keys and the old file as the
    /// backup. Nobody else changes it meanwhile, in this process or another.
    pub fn update<R>(&self, change: impl FnOnce(&mut ServiceConfig) -> R) -> Result<R, StoreError> {
        let io_error = |source| StoreError::Io {
            path: self.path.clone(),
            source,
        };
        let _writing = self.writing.lock().unwrap_or_else(|e| e.into_inner());
        // Other processes: an exclusive lock on a file of its own, released
        // when it closes. Not on the settings file, which is replaced.
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.lock_path())
            .map_err(io_error)?;
        lock.lock().map_err(io_error)?;

        let (mut config, original) = match fs::read_to_string(&self.path) {
            Ok(text) => {
                let config: ServiceConfig =
                    toml::from_str(&text).map_err(|source| StoreError::Parse {
                        path: self.path.clone(),
                        source,
                    })?;
                let original: Table = toml::from_str(&text).unwrap_or_default();
                // It reads: it is the last good one.
                let _ = fs::copy(&self.path, self.backup_path());
                (config, original)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                (ServiceConfig::default(), Table::new())
            }
            Err(e) => return Err(io_error(e)),
        };
        let result = change(&mut config);
        let text = to_text(&config, &original)?;
        write_atomically(&self.path, &text).map_err(io_error)?;
        Ok(result)
    }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(suffix);
    path.with_file_name(name)
}

/// The settings, and whether the file holds retired keys.
fn read(path: &Path) -> Result<(Loaded, bool), StoreError> {
    let text = fs::read_to_string(path).map_err(|source| StoreError::Io {
        path: path.to_owned(),
        source,
    })?;
    let parse_error = |source| StoreError::Parse {
        path: path.to_owned(),
        source,
    };
    let config: ServiceConfig = toml::from_str(&text).map_err(parse_error)?;
    let original: Table = toml::from_str(&text).map_err(parse_error)?;
    let known = as_table(&config)?;
    let mut unknown = Vec::new();
    unknown_keys(&original, &known, "", &mut unknown);
    let before = unknown.len();
    unknown.retain(|key| !RETIRED.contains(&key.as_str()));
    let retired = unknown.len() != before;
    unknown.sort();
    Ok((
        Loaded {
            config,
            unknown,
            recovered_from: None,
        },
        retired,
    ))
}

fn as_table(config: &ServiceConfig) -> Result<Table, StoreError> {
    match Value::try_from(config)? {
        Value::Table(table) => Ok(table),
        _ => Ok(Table::new()),
    }
}

/// `config` as TOML, with the keys of `original` it does not have added back,
/// retired keys apart.
fn to_text(config: &ServiceConfig, original: &Table) -> Result<String, StoreError> {
    let mut original = original.clone();
    for key in RETIRED {
        remove_path(&mut original, key);
    }
    let original = &original;
    let mut written = as_table(config)?;
    let mut unknown = Vec::new();
    unknown_keys(original, &written, "", &mut unknown);
    if unknown.is_empty() {
        // The struct's own order, which reads better than sorted keys.
        return Ok(toml::to_string_pretty(config)?);
    }
    keep_unknown(&mut written, original);
    Ok(toml::to_string_pretty(&written)?)
}

/// The array entries of `a` and `b` that are the same entry: by `id` where
/// they have one, else by position.
fn pairs<'a>(a: &'a [Value], b: &'a [Value]) -> Vec<(usize, &'a Value, Option<usize>)> {
    let id = |v: &Value| v.get("id").and_then(Value::as_str).map(str::to_owned);
    a.iter()
        .enumerate()
        .map(|(index, item)| {
            let other = match id(item) {
                Some(key) => b.iter().position(|o| id(o).as_deref() == Some(&key)),
                None => (index < b.len()).then_some(index),
            };
            (index, item, other)
        })
        .collect()
}

/// Adds to `out` the keys of `original` that `known` lacks.
fn unknown_keys(original: &Table, known: &Table, prefix: &str, out: &mut Vec<String>) {
    for (key, value) in original {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match (value, known.get(key)) {
            (_, None) => out.push(path),
            (Value::Table(inner), Some(Value::Table(known))) => {
                unknown_keys(inner, known, &path, out);
            }
            (Value::Array(items), Some(Value::Array(known))) => {
                for (index, item, other) in pairs(items, known) {
                    if let (Value::Table(item), Some(Value::Table(known))) =
                        (item, other.and_then(|o| known.get(o)))
                    {
                        let name = item
                            .get("id")
                            .and_then(Value::as_str)
                            .map_or_else(|| index.to_string(), str::to_owned);
                        unknown_keys(item, known, &format!("{path}[{name}]"), out);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Removes a dotted key such as `video.encode_gpu` (tables only), if it is there.
fn remove_path(table: &mut Table, path: &str) {
    match path.split_once('.') {
        None => {
            table.remove(path);
        }
        Some((head, rest)) => {
            if let Some(Value::Table(inner)) = table.get_mut(head) {
                remove_path(inner, rest);
            }
        }
    }
}

/// Copies into `written` the keys of `original` it lacks.
fn keep_unknown(written: &mut Table, original: &Table) {
    for (key, value) in original {
        match (value, written.get_mut(key)) {
            (_, None) => {
                written.insert(key.clone(), value.clone());
            }
            (Value::Table(inner), Some(Value::Table(target))) => keep_unknown(target, inner),
            (Value::Array(items), Some(Value::Array(targets))) => {
                let found: Vec<(usize, usize)> = pairs(targets, items)
                    .into_iter()
                    .filter_map(|(index, _, other)| other.map(|o| (index, o)))
                    .collect();
                for (target, source) in found {
                    if let (Some(Value::Table(target)), Some(Value::Table(source))) =
                        (targets.get_mut(target), items.get(source))
                    {
                        keep_unknown(target, source);
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn folder(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("nim-config-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn concurrent_changes_are_all_kept() {
        let path = folder("concurrent").join("service.toml");
        let store = Arc::new(ConfigStore::new(path.clone()));
        store.update(|c| c.trusted_clients.clear()).unwrap();
        let threads: Vec<_> = (0..16)
            .map(|i| {
                let store = store.clone();
                std::thread::spawn(move || {
                    for j in 0..5 {
                        store
                            .update(|c| {
                                c.trusted_clients.push(format!("client-{i}-{j}").into());
                            })
                            .unwrap();
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        // A second store on the same file stands for another process.
        let other = ConfigStore::new(path.clone());
        other.update(|c| c.dev_tools = true).unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.config.trusted_clients.len(), 80);
        assert!(loaded.config.dev_tools);
    }

    #[test]
    fn a_damaged_file_starts_from_the_backup() {
        let dir = folder("damaged");
        let path = dir.join("service.toml");
        let store = ConfigStore::new(path.clone());
        store.update(|c| c.log_level = "debug".into()).unwrap();
        // The backup is the file before the last change.
        store.update(|c| c.dev_tools = true).unwrap();
        fs::write(&path, "log_level = \"debug\"\ndev_tools = tr").unwrap();
        let loaded = store.load_at_start().unwrap();
        assert!(loaded.recovered_from.is_some());
        assert_eq!(loaded.config.log_level, "debug");
        // Written back whole; the damaged one kept aside.
        assert!(store.load().is_ok());
        assert!(dir.join("service.toml.damaged").exists());
    }

    #[test]
    fn retired_keys_are_not_reported_and_are_dropped() {
        let path = folder("retired").join("service.toml");
        fs::write(
            &path,
            "log_level = \"debug\"\n\n[video]\ndecode_gpu = \"GPU A\"\n\
             encode_gpu = \"GPU A\"\nencode_on_cpu = false\nshade = 3\n",
        )
        .unwrap();
        let store = ConfigStore::new(path.clone());
        let loaded = store.load().unwrap();
        assert_eq!(loaded.unknown, ["video.shade"]);
        // Starting rewrites the file without them; other keys stay.
        let loaded = store.load_at_start().unwrap();
        assert_eq!(loaded.unknown, ["video.shade"]);
        assert_eq!(loaded.config.video.decode_gpu.as_deref(), Some("GPU A"));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("encode_gpu"), "{text}");
        assert!(!text.contains("encode_on_cpu"), "{text}");
        assert!(text.contains("shade = 3"), "{text}");
        assert!(text.contains("decode_gpu = \"GPU A\""), "{text}");
    }

    #[test]
    fn a_missing_file_is_made_from_the_defaults() {
        let path = folder("missing").join("service.toml");
        let store = ConfigStore::new(path.clone());
        assert!(matches!(store.load(), Err(StoreError::Io { .. })));
        store
            .update(|c| c.allowed_user_sid = "S-1-5-18".into())
            .unwrap();
        let loaded = store.load().unwrap();
        assert_eq!(loaded.config.allowed_user_sid, "S-1-5-18");
        assert!(loaded.unknown.is_empty());
    }
}
