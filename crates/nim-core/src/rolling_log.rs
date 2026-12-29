//! A log file kept to a size: past `max_bytes` it is moved to `name.1` (and
//! `name.1` to `name.2`, ...), keeping `files` files in all, the oldest dropped.
//! Another process may append to the same file (the manager's browser windows
//! do): each counts what it wrote itself, and the file is measured when opened.
//!
//! The service and the manager start a new log each time they start
//! (`open_run`): `nim-service-YYYYMMDD-HHMMSS.log` and
//! `nim-manager-YYYYMMDD-HHMMSS.log`, named for when they started (local
//! time), each kept to a size as above; the oldest runs' logs are removed at a
//! start.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Size of one log file before it rolls over.
pub const LOG_FILE_BYTES: u64 = 20 * 1024 * 1024;
/// Log files kept: the current one and four before it.
pub const LOG_FILES: usize = 5;

/// Start of the service's per-start log names: `nim-service-YYYYMMDD-HHMMSS.log`.
pub const SERVICE_LOG_PREFIX: &str = "nim-service";
/// Start of the manager's per-start log names: `nim-manager-YYYYMMDD-HHMMSS.log`.
pub const MANAGER_LOG_PREFIX: &str = "nim-manager";
/// Most runs whose logs are kept, the current one included.
pub const LOG_RUNS: usize = 20;
/// Most bytes the runs before the current one keep together; past it the
/// oldest go, so a service restarting over and over cannot fill the disk.
pub const LOG_RUNS_BYTES: u64 = 200 * 1024 * 1024;

pub struct RollingFile {
    path: PathBuf,
    max_bytes: u64,
    files: usize,
    file: File,
    size: u64,
}

impl RollingFile {
    /// Appends to `path`, rolling over at `max_bytes`; `files` is at least 1.
    pub fn open(path: &Path, max_bytes: u64, files: usize) -> io::Result<Self> {
        let file = append(path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path: path.to_owned(),
            max_bytes,
            files: files.max(1),
            file,
            size,
        })
    }

    /// `path` with `.n` added: the `n`th older file.
    fn older(&self, n: usize) -> PathBuf {
        older(&self.path, n)
    }

    fn roll(&mut self) -> io::Result<()> {
        let _ = fs::remove_file(self.older(self.files - 1));
        for n in (1..self.files - 1).rev() {
            let _ = fs::rename(self.older(n), self.older(n + 1));
        }
        let moved = if self.files > 1 {
            fs::rename(&self.path, self.older(1)).is_ok()
        } else {
            false
        };
        if moved {
            self.file = append(&self.path)?;
        } else {
            // It cannot be moved (or none are kept): it starts over instead,
            // so it stays within its size either way.
            self.file.set_len(0)?;
        }
        self.size = 0;
        Ok(())
    }
}

/// `path` with `.n` added: the `n`th older file.
fn older(path: &Path, n: usize) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(format!(".{n}"));
    PathBuf::from(name)
}

/// Starts a new run's log in `dir`: `prefix-STAMP.log`, or `prefix-STAMP-2.log`
/// (`-3`, ...) when that name is taken, never an existing file. It rolls over at
/// `max_bytes` into `files` files as `RollingFile::open` does. Older runs' logs
/// are removed first, keeping at most `keep_runs` runs with this one and
/// `keep_bytes` before it. Returns the file and its path.
pub fn open_run(
    dir: &Path,
    prefix: &str,
    stamp: &str,
    max_bytes: u64,
    files: usize,
    keep_runs: usize,
    keep_bytes: u64,
) -> io::Result<(RollingFile, PathBuf)> {
    fs::create_dir_all(dir)?;
    prune_runs(dir, prefix, keep_runs.saturating_sub(1), keep_bytes);
    for n in 1..=1000u32 {
        let name = if n == 1 {
            format!("{prefix}-{stamp}.log")
        } else {
            format!("{prefix}-{stamp}-{n}.log")
        };
        let path = dir.join(name);
        match OpenOptions::new().create_new(true).append(true).open(&path) {
            Ok(file) => {
                let log = RollingFile {
                    path: path.clone(),
                    max_bytes,
                    files: files.max(1),
                    file,
                    size: 0,
                };
                return Ok((log, path));
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!("every {prefix}-{stamp} log name is taken"),
    ))
}

/// Appends to the newest run's log in `dir`, for another process of the same
/// run (such as the manager's browser windows), or starts one with `open_run`
/// when there is none.
pub fn join_run(
    dir: &Path,
    prefix: &str,
    stamp: &str,
    max_bytes: u64,
    files: usize,
    keep_runs: usize,
    keep_bytes: u64,
) -> io::Result<(RollingFile, PathBuf)> {
    match newest_run(dir, prefix) {
        Some(path) => Ok((RollingFile::open(&path, max_bytes, files)?, path)),
        None => open_run(dir, prefix, stamp, max_bytes, files, keep_runs, keep_bytes),
    }
}

/// The newest run's log in `dir` (the one being written while the process runs).
pub fn newest_run(dir: &Path, prefix: &str) -> Option<PathBuf> {
    runs(dir, prefix).pop()
}

/// `YYYYMMDD-HHMMSS` for `local_ms`, milliseconds since 1970 in local time.
pub fn stamp(local_ms: i64) -> String {
    let secs = local_ms.div_euclid(1000);
    let (y, m, d) = civil_from_days(secs.div_euclid(86_400));
    let t = secs.rem_euclid(86_400);
    format!(
        "{y:04}{m:02}{d:02}-{:02}{:02}{:02}",
        t / 3600,
        t % 3600 / 60,
        t % 60
    )
}

/// Year, month and day of `days` since 1970-01-01 (Howard Hinnant's algorithm).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

/// Orders a run's log by its name, `prefix-STAMP.log` or `prefix-STAMP-N.log`;
/// `None` for any other file.
fn run_key(prefix: &str, name: &str) -> Option<(String, u32)> {
    let stem = name
        .strip_prefix(prefix)?
        .strip_prefix('-')?
        .strip_suffix(".log")?;
    let stamp = stem.get(..15)?;
    let n = match &stem[15..] {
        "" => 1,
        rest => rest.strip_prefix('-')?.parse().ok()?,
    };
    let ok = stamp.bytes().enumerate().all(|(i, b)| {
        if i == 8 {
            b == b'-'
        } else {
            b.is_ascii_digit()
        }
    });
    ok.then(|| (stamp.to_owned(), n))
}

/// The runs' logs in `dir` (each run's first file, not its rolled-over `.n`
/// files), oldest first.
pub fn runs(dir: &Path, prefix: &str) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut runs: Vec<((String, u32), PathBuf)> = entries
        .flatten()
        .filter_map(|e| {
            let key = run_key(prefix, e.file_name().to_str()?)?;
            Some((key, e.path()))
        })
        .collect();
    runs.sort();
    runs.into_iter().map(|(_, path)| path).collect()
}

/// Removes the oldest runs' logs (with their rolled-over `.n` files), keeping
/// the newest `keep_runs` within `keep_bytes` together. A file that cannot be
/// removed is left.
fn prune_runs(dir: &Path, prefix: &str, keep_runs: usize, keep_bytes: u64) {
    let mut used = 0u64;
    for (i, path) in runs(dir, prefix).iter().rev().enumerate() {
        let parts: Vec<PathBuf> = std::iter::once(path.clone())
            .chain((1..64).map(|n| older(path, n)))
            .filter(|p| p.exists())
            .collect();
        used += parts
            .iter()
            .map(|p| fs::metadata(p).map_or(0, |m| m.len()))
            .sum::<u64>();
        if i >= keep_runs || used > keep_bytes {
            for part in parts {
                let _ = fs::remove_file(part);
            }
        }
    }
}

fn append(path: &Path) -> io::Result<File> {
    OpenOptions::new().create(true).append(true).open(path)
}

impl Write for RollingFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.size > 0 && self.size + buf.len() as u64 > self.max_bytes {
            self.roll()?;
        }
        let written = self.file.write(buf)?;
        self.size += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nim-rolling-{test}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn files_roll_over_at_the_size_and_the_oldest_go() {
        let dir = folder("roll");
        let path = dir.join("service.log");
        let mut log = RollingFile::open(&path, 100, 3).unwrap();
        for i in 0..10 {
            log.write_all(format!("{i:0>59}\n").as_bytes()).unwrap();
        }
        let mut names: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["service.log", "service.log.1", "service.log.2"]);
        for name in &names {
            assert!(fs::metadata(dir.join(name)).unwrap().len() <= 100, "{name}");
        }
        // The newest line is in the current file, the one before in `.1`.
        assert!(
            fs::read_to_string(&path)
                .unwrap()
                .contains(&format!("{:0>59}", 9))
        );
        assert!(
            fs::read_to_string(dir.join("service.log.1"))
                .unwrap()
                .contains(&format!("{:0>59}", 8))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn stamps_are_local_dates_and_times() {
        assert_eq!(stamp(0), "19700101-000000");
        // 2026-12-20 06:38:07.5
        assert_eq!(stamp(1_797_748_687_500), "20261220-063807");
        // 2024-02-29 23:59:59
        assert_eq!(stamp(1_709_251_199_000), "20240229-235959");
    }

    #[test]
    fn each_run_gets_its_own_file_and_the_newest_is_found() {
        let dir = folder("runs");
        let (mut a, path_a) =
            open_run(&dir, "nim-service", "20261220-063807", 1000, 3, 10, 1 << 20).unwrap();
        a.write_all(b"first run\n").unwrap();
        // Started again within the same second: a new name, not the same file.
        let (mut b, path_b) =
            open_run(&dir, "nim-service", "20261220-063807", 1000, 3, 10, 1 << 20).unwrap();
        b.write_all(b"second run\n").unwrap();
        let (_, path_c) =
            open_run(&dir, "nim-service", "20261221-090000", 1000, 3, 10, 1 << 20).unwrap();
        assert_eq!(
            path_a.file_name().unwrap(),
            "nim-service-20261220-063807.log"
        );
        assert_eq!(
            path_b.file_name().unwrap(),
            "nim-service-20261220-063807-2.log"
        );
        assert_eq!(fs::read_to_string(&path_a).unwrap(), "first run\n");
        assert_eq!(fs::read_to_string(&path_b).unwrap(), "second run\n");
        assert_eq!(newest_run(&dir, "nim-service"), Some(path_c.clone()));
        // Another process of the run appends to the newest log.
        let (mut d, path_d) =
            join_run(&dir, "nim-service", "20261222-000000", 1000, 3, 10, 1 << 20).unwrap();
        d.write_all(b"joined\n").unwrap();
        assert_eq!(path_d, path_c);
        assert_eq!(fs::read_to_string(&path_c).unwrap(), "joined\n");
        fs::write(dir.join("service.log"), b"old").unwrap();
        assert_eq!(runs(&dir, "nim-service").len(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_runs_go_by_count_and_by_size() {
        let dir = folder("prune");
        for day in 1..=5 {
            let (mut log, _) = open_run(
                &dir,
                "nim-service",
                &format!("202612{day:02}-120000"),
                1000,
                3,
                3,
                1 << 20,
            )
            .unwrap();
            log.write_all(&[b'x'; 100]).unwrap();
        }
        fs::write(dir.join("nim-service-20261203-120000.log.1"), b"rolled").unwrap();
        fs::write(dir.join("manager.log"), b"not a run").unwrap();
        let names = |dir: &Path| {
            let mut n: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            n.sort();
            n
        };
        assert_eq!(
            names(&dir),
            [
                "manager.log",
                "nim-service-20261203-120000.log",
                "nim-service-20261203-120000.log.1",
                "nim-service-20261204-120000.log",
                "nim-service-20261205-120000.log",
            ]
        );
        // Only 150 bytes kept before the new run: one run of 100 fits.
        open_run(&dir, "nim-service", "20261206-120000", 1000, 3, 10, 150).unwrap();
        assert_eq!(
            names(&dir),
            [
                "manager.log",
                "nim-service-20261205-120000.log",
                "nim-service-20261206-120000.log",
            ]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_already_full_rolls_at_the_first_write() {
        let dir = folder("full");
        let path = dir.join("manager.log");
        fs::write(&path, vec![b'x'; 150]).unwrap();
        let mut log = RollingFile::open(&path, 100, 2).unwrap();
        log.write_all(b"new\n").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(fs::metadata(dir.join("manager.log.1")).unwrap().len(), 150);
        let _ = fs::remove_dir_all(&dir);
    }
}
