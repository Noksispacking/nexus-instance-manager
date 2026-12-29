//! Files and folders on the clipboard shared with an instance: those copied on
//! the PC are offered to it by handle, and those copied in its session are
//! downloaded into `%LOCALAPPDATA%\nexus-instance-manager\clipboard` and put on the PC's clipboard.
//! A picture copied in the session is put on the PC's clipboard as it is.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::UNIX_EPOCH;

use nim_core::clipboard::{
    CopiedFile, CopiedImage, MAX_FILE_CHUNK, MAX_IMAGE_BYTES, MAX_OFFERED_FILES, OfferedFile,
    valid_relative_path,
};
use nim_core::protocol::{Request, Response};
use nim_win::client::Client;

/// Most bytes downloaded for one copy made in a session.
const MAX_DOWNLOAD_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Copies kept downloaded per instance (the PC's clipboard may still name one).
const DOWNLOADS_KEPT: usize = 3;
/// Downloads older than this are deleted when the manager starts.
const DOWNLOADS_KEPT_FOR: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// Where the copies made in sessions are downloaded, a folder per instance.
fn downloads_root() -> Result<PathBuf, String> {
    nim_win::paths::user_data_dir()
        .map(|dir| dir.join("clipboard"))
        .map_err(|e| e.to_string())
}

/// Deletes the downloads of an instance that was removed.
pub fn forget_instance(instance: &str) {
    // One plain folder name, nothing that leads elsewhere.
    if !valid_relative_path(instance) || instance.contains('\\') {
        return;
    }
    if let Ok(root) = downloads_root() {
        let folder = root.join(instance);
        if folder.exists()
            && let Err(e) = fs::remove_dir_all(&folder)
        {
            tracing::warn!(instance, "cannot delete its clipboard downloads: {e}");
        }
    }
}

/// Deletes downloads older than a week, and instance folders left empty: on a
/// thread of its own, at start.
pub fn prune_stale() {
    let _ = thread::Builder::new()
        .name("clipboard-prune".into())
        .spawn(|| {
            if let Ok(root) = downloads_root() {
                let now = std::time::SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default();
                prune_older_than(&root, now, DOWNLOADS_KEPT_FOR);
            }
        });
}

/// `prune_stale` in `root` at `now` (since the Unix epoch). Download folders are
/// named `<milliseconds>-<copy>`; one named otherwise is not NIM's and stays.
fn prune_older_than(root: &Path, now: std::time::Duration, max_age: std::time::Duration) {
    let Ok(instances) = fs::read_dir(root) else {
        return;
    };
    let oldest = now.saturating_sub(max_age).as_millis();
    for instance in instances.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Ok(downloads) = fs::read_dir(&instance) else {
            continue;
        };
        for download in downloads.flatten() {
            let made = download
                .file_name()
                .to_str()
                .and_then(|name| name.split_once('-'))
                .and_then(|(millis, _)| millis.parse::<u128>().ok());
            if made.is_some_and(|made| made < oldest) {
                let _ = fs::remove_dir_all(download.path());
            }
        }
        // Only if empty.
        let _ = fs::remove_dir(&instance);
    }
}

/// The PC's clipboard as last offered to, or written from, each instance, by its
/// sequence number: offering it again would change nothing.
#[derive(Clone, Default)]
pub struct Known(Arc<Mutex<HashMap<String, u32>>>);

impl Known {
    /// Whether `instance` already has the PC's clipboard as it is now.
    pub fn has(&self, instance: &str) -> bool {
        let now = nim_win::transfer::clipboard_sequence();
        self.lock().get(instance) == Some(&now)
    }

    /// `instance` has the PC's clipboard as it is now.
    pub fn set(&self, instance: &str) {
        let now = nim_win::transfer::clipboard_sequence();
        self.lock().insert(instance.to_owned(), now);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, u32>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The files and folders on the PC's clipboard, if that is what it holds.
pub fn on_clipboard() -> Option<Vec<PathBuf>> {
    arboard::Clipboard::new()
        .ok()?
        .get()
        .file_list()
        .ok()
        .filter(|files| !files.is_empty())
}

/// `paths` and everything in the folders among them, opened: what to offer, and
/// the files to keep open until the service took its copies.
pub fn collect(paths: &[PathBuf]) -> (Vec<OfferedFile>, Vec<File>) {
    let mut offered = Vec::new();
    let mut open = Vec::new();
    for path in paths {
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        add(path, name.to_owned(), &mut offered, &mut open);
    }
    // The list must fit one message; the rest is left out, like past
    // MAX_OFFERED_FILES.
    let fit = nim_core::clipboard::files_that_fit(&offered);
    if fit < offered.len() {
        tracing::warn!(
            files = offered.len(),
            offered = fit,
            "too many files on the clipboard for one message: offering the first ones"
        );
        offered.truncate(fit);
    }
    (offered, open)
}

fn add(path: &Path, relative: String, offered: &mut Vec<OfferedFile>, open: &mut Vec<File>) {
    if offered.len() >= MAX_OFFERED_FILES || !valid_relative_path(&relative) {
        return;
    }
    // Links are not followed: a folder linking to its parent would never end.
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    let modified = metadata.modified().ok().and_then(|t| {
        let since = t.duration_since(UNIX_EPOCH).ok()?;
        Some(since.as_nanos() as u64 / 100 + 116_444_736_000_000_000)
    });
    if metadata.is_dir() {
        offered.push(OfferedFile {
            path: relative.clone(),
            dir: true,
            size: 0,
            modified,
            handle: None,
        });
        let Ok(entries) = fs::read_dir(path) else {
            return;
        };
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                add(&entry.path(), format!("{relative}\\{name}"), offered, open);
            }
        }
    } else if metadata.is_file() {
        let Ok(file) = File::open(path) else {
            return;
        };
        offered.push(OfferedFile {
            path: relative,
            dir: false,
            size: metadata.len(),
            modified,
            handle: Some(file.as_raw_handle() as usize as u64),
        });
        open.push(file);
    }
}

/// Downloads what sessions copy, one copy at a time: a newer one cancels the last.
#[derive(Default)]
pub struct Downloads {
    latest: Arc<AtomicU64>,
}

impl Downloads {
    /// Downloads the files copy number `copy` of `instance` holds, then puts them on
    /// the PC's clipboard.
    pub fn start(&self, instance: &str, copy: u64, files: Vec<CopiedFile>, known: Known) {
        let ticket = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let latest = self.latest.clone();
        let instance = instance.to_owned();
        let _ = thread::Builder::new()
            .name("clipboard files".into())
            .spawn(move || {
                let current = || latest.load(Ordering::SeqCst) == ticket;
                match download(&instance, copy, &files, &current) {
                    Ok(Some(top)) if current() => {
                        match arboard::Clipboard::new().and_then(|mut c| c.set().file_list(&top)) {
                            Ok(()) => {
                                known.set(&instance);
                                tracing::info!(
                                    instance = instance.as_str(),
                                    files = files.len(),
                                    "the instance's copied files are on the clipboard"
                                );
                            }
                            Err(e) => tracing::warn!(
                                "cannot put the instance's copied files on the clipboard: {e}"
                            ),
                        }
                    }
                    Ok(_) => {}
                    Err(e) => tracing::warn!(
                        instance = instance.as_str(),
                        "cannot download the instance's copied files: {e}"
                    ),
                }
            });
    }
}

impl Downloads {
    /// Drops the download under way: a newer copy came.
    pub fn cancel(&self) {
        self.latest.fetch_add(1, Ordering::SeqCst);
    }

    /// Reads the picture copy number `copy` of `instance` holds, then puts it on
    /// the PC's clipboard.
    pub fn start_image(&self, instance: &str, copy: u64, image: CopiedImage, known: Known) {
        let ticket = self.latest.fetch_add(1, Ordering::SeqCst) + 1;
        let latest = self.latest.clone();
        let instance = instance.to_owned();
        let _ = thread::Builder::new()
            .name("clipboard picture".into())
            .spawn(move || {
                let current = || latest.load(Ordering::SeqCst) == ticket;
                let written =
                    download_image(&instance, copy, image, &current).and_then(|data| match data {
                        Some(data) if current() => {
                            nim_win::transfer::set_clipboard_bitmap(image.format, &data)
                                .map(|()| true)
                        }
                        _ => Ok(false),
                    });
                match written {
                    Ok(true) => {
                        known.set(&instance);
                        tracing::info!(
                            instance = instance.as_str(),
                            bytes = image.size,
                            "the instance's copied picture is on the clipboard"
                        );
                    }
                    Ok(false) => {}
                    Err(e) => tracing::warn!(
                        instance = instance.as_str(),
                        "cannot put the instance's copied picture on the clipboard: {e}"
                    ),
                }
            });
    }
}

/// The picture copy number `copy` of `instance` holds, or `None` if a newer copy
/// came first.
fn download_image(
    instance: &str,
    copy: u64,
    image: CopiedImage,
    current: &dyn Fn() -> bool,
) -> Result<Option<Vec<u8>>, String> {
    if image.size > MAX_IMAGE_BYTES {
        return Err(format!("{} bytes is more than the limit", image.size));
    }
    let mut client = Client::connect("nim-app clipboard").map_err(|e| e.to_string())?;
    let mut data = Vec::with_capacity(image.size as usize);
    while (data.len() as u64) < image.size {
        if !current() {
            return Ok(None);
        }
        let wanted = (image.size - data.len() as u64).min(u64::from(MAX_FILE_CHUNK)) as u32;
        let request = Request::SessionImageData {
            name: instance.to_owned(),
            copy,
            offset: data.len() as u64,
            length: wanted,
        };
        let part = match client.call(&request).map_err(|e| e.to_string())? {
            Response::FileData { data } => {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .map_err(|e| e.to_string())?
            }
            other => return Err(format!("unexpected reply {other:?}")),
        };
        if part.is_empty() {
            return Err("the picture ended early".into());
        }
        data.extend_from_slice(&part);
    }
    Ok(Some(data))
}

/// Downloads `files` into a folder of their own: the paths of what was copied
/// (the top of each), or `None` if a newer copy came first.
fn download(
    instance: &str,
    copy: u64,
    files: &[CopiedFile],
    current: &dyn Fn() -> bool,
) -> Result<Option<Vec<PathBuf>>, String> {
    if files.len() > MAX_OFFERED_FILES {
        return Err(format!(
            "{} files is more than the {MAX_OFFERED_FILES} limit",
            files.len()
        ));
    }
    if let Some(bad) = files.iter().find(|f| !valid_relative_path(&f.path)) {
        return Err(format!("unsafe path {:?}", bad.path));
    }
    let total: u64 = files.iter().filter_map(|f| f.size).sum();
    if total > MAX_DOWNLOAD_BYTES {
        return Err(format!(
            "{} GB is more than the {} GB limit",
            total / (1024 * 1024 * 1024),
            MAX_DOWNLOAD_BYTES / (1024 * 1024 * 1024)
        ));
    }
    let base = downloads_root()?.join(instance);
    let folder = base.join(format!(
        "{}-{copy}",
        std::time::SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default()
    ));
    fs::create_dir_all(&folder).map_err(|e| format!("cannot make {}: {e}", folder.display()))?;
    prune(&base, &folder);
    let mut client = Client::connect("nim-app clipboard").map_err(|e| e.to_string())?;
    let mut top = Vec::new();
    // What arrived, against the limit: a file of no stated size is read until
    // the instance sends nothing more.
    let mut received = 0u64;
    for (index, file) in files.iter().enumerate() {
        let path = folder.join(&file.path);
        let first = file.path.split('\\').next().unwrap_or(&file.path);
        let first = folder.join(first);
        if !top.contains(&first) {
            top.push(first);
        }
        if file.dir {
            fs::create_dir_all(&path)
                .map_err(|e| format!("cannot make {}: {e}", path.display()))?;
            continue;
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let mut out =
            File::create(&path).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        let mut offset = 0u64;
        loop {
            if !current() {
                return Ok(None);
            }
            let wanted = file.size.map_or(MAX_FILE_CHUNK, |size| {
                (size.saturating_sub(offset)).min(u64::from(MAX_FILE_CHUNK)) as u32
            });
            if wanted == 0 {
                break;
            }
            let request = Request::SessionFileData {
                name: instance.to_owned(),
                copy,
                index: index as u32,
                offset,
                length: wanted,
            };
            let data = match client.call(&request).map_err(|e| e.to_string())? {
                Response::FileData { data } => {
                    use base64::Engine as _;
                    base64::engine::general_purpose::STANDARD
                        .decode(data)
                        .map_err(|e| e.to_string())?
                }
                other => return Err(format!("unexpected reply {other:?}")),
            };
            if data.is_empty() {
                break;
            }
            if data.len() > wanted as usize {
                return Err(format!(
                    "the instance sent {} bytes of {:?} for {wanted} asked",
                    data.len(),
                    file.path
                ));
            }
            received += data.len() as u64;
            if received > MAX_DOWNLOAD_BYTES {
                return Err(format!(
                    "more than the {} GB limit arrived",
                    MAX_DOWNLOAD_BYTES / (1024 * 1024 * 1024)
                ));
            }
            out.write_all(&data)
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            offset += data.len() as u64;
        }
    }
    Ok(Some(top))
}

/// Removes all but the newest downloads of an instance, `keep` included.
fn prune(base: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    let mut folders: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p != keep)
        .collect();
    // Named by time first: sorted by name is oldest first.
    folders.sort();
    let extra = folders.len().saturating_sub(DOWNLOADS_KEPT - 1);
    for old in folders.into_iter().take(extra) {
        let _ = fs::remove_dir_all(old);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn downloads_older_than_a_week_go_and_empty_folders_with_them() {
        let root = std::env::temp_dir().join(format!("nim-clip-prune-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let day = Duration::from_secs(24 * 60 * 60);
        let now = Duration::from_secs(1_800_000_000);
        let made = |days_ago: u64| (now - day * days_ago as u32).as_millis();
        let old = root.join("a").join(format!("{}-1", made(8)));
        let recent = root.join("a").join(format!("{}-2", made(1)));
        let other = root.join("a").join("notes");
        let only_old = root.join("b").join(format!("{}-1", made(30)));
        for folder in [&old, &recent, &other, &only_old] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(old.join("file.txt"), "x").unwrap();
        prune_older_than(&root, now, DOWNLOADS_KEPT_FOR);
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(other.exists(), "not NIM's");
        assert!(!root.join("b").exists(), "left empty");
        let _ = fs::remove_dir_all(&root);
    }
}
