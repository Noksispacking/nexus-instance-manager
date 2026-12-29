//! A key of its own for each account's secret: an instance's Windows password
//! (`instance-<name>`) and a Roblox account's saved sign-in (`roblox-<id>`).
//!
//! Each secret is sealed with DPAPI for SYSTEM, as before, and with DPAPI's
//! optional entropy made of its label and 32 random bytes kept in a file of its
//! own under `secrets\keys` (itself sealed for SYSTEM). So opening one needs both
//! its file and its key file: a copy of one secret file, a backup of the vault
//! without the keys, or a file moved to another account's name opens nothing,
//! and deleting an account's key makes its secret unreadable for good.
//!
//! What it does not do: anyone who runs as SYSTEM or as an administrator on this
//! PC (or holds SYSTEM's DPAPI keys) can open the key files and so every secret,
//! exactly as the service itself does (an administrator by taking ownership of
//! the folder). The keys sit beside the secrets, in a folder only SYSTEM can
//! open (`SECRETS_FOLDER_SDDL`).

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use nim_core::old_names;
use nim_win::secrets::{self, Zeroizing};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const KEY_BYTES: usize = 32;
/// Tells this use of DPAPI's entropy apart from any other.
const PURPOSE: &[u8] = b"nim-secret-v1";

#[derive(Debug, Clone)]
pub struct Keys {
    dir: PathBuf,
    /// Making a key and sealing again with it, one at a time: two threads
    /// sealing for one label would otherwise each make a key, and the secret
    /// sealed with the one that lost could never be opened.
    sealing: Arc<Mutex<()>>,
}

impl Keys {
    /// Keys in `dir` (made if missing; it takes its access from its parent).
    pub fn open(dir: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir,
            sealing: Arc::default(),
        })
    }

    fn sealing(&self) -> std::sync::MutexGuard<'_, ()> {
        self.sealing.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn path(&self, label: &str) -> Result<PathBuf, BoxError> {
        let plain = !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !plain {
            return Err(format!("not a key name: {label:?}").into());
        }
        Ok(self.dir.join(format!("{label}.key")))
    }

    /// The key for `label`, if it has one.
    fn key(&self, label: &str) -> Result<Option<Zeroizing<Vec<u8>>>, BoxError> {
        let sealed = match fs::read(self.path(label)?) {
            Ok(sealed) => sealed,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let key = secrets::unprotect(&sealed)?;
        if key.len() != KEY_BYTES {
            return Err(format!("the key for {label} is damaged").into());
        }
        Ok(Some(key))
    }

    /// Seals `plain` for `label`, making its key first if it has none.
    #[cfg(test)]
    pub fn seal(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, BoxError> {
        let _sealing = self.sealing();
        self.seal_locked(label, plain)
    }

    fn seal_locked(&self, label: &str, plain: &[u8]) -> Result<Vec<u8>, BoxError> {
        let key = match self.key(label)? {
            Some(key) => key,
            None => {
                let key = secrets::random_bytes(KEY_BYTES)?;
                write_atomically(&self.path(label)?, &secrets::protect(&key)?)?;
                key
            }
        };
        Ok(secrets::protect_with_entropy(
            plain,
            &entropy(PURPOSE, label, &key),
        )?)
    }

    /// Opens what [`seal`](Self::seal) made for `label`. A secret from before
    /// keys (sealed for SYSTEM alone) opens too; `true` then says to seal it again.
    /// So does one from before NIM's names changed.
    /// That includes one whose key was made but which was not written back
    /// sealed with it (the service stopped in between, or the write failed).
    pub fn open_secret(
        &self,
        label: &str,
        sealed: &[u8],
    ) -> Result<(Zeroizing<Vec<u8>>, bool), BoxError> {
        match self.key(label)? {
            Some(key) => {
                let open = |purpose| {
                    secrets::unprotect_with_entropy(sealed, &entropy(purpose, label, &key))
                };
                match open(PURPOSE) {
                    Ok(plain) => Ok((plain, false)),
                    Err(error) => {
                        match open(old_names::SECRET_PURPOSE)
                            .or_else(|_| secrets::unprotect(sealed))
                        {
                            Ok(plain) => Ok((plain, true)),
                            Err(_) => Err(error.into()),
                        }
                    }
                }
            }
            None => Ok((secrets::unprotect(sealed)?, true)),
        }
    }

    /// Reads and opens the secret in `file`; one from before keys is sealed
    /// again with a key of its own and written back.
    pub fn read(&self, label: &str, file: &Path) -> Result<Zeroizing<Vec<u8>>, BoxError> {
        let sealed = fs::read(file)?;
        let (plain, old) = self.open_secret(label, &sealed)?;
        if old {
            let _sealing = self.sealing();
            match self.seal_locked(label, &plain) {
                Ok(sealed) => {
                    if let Err(e) = write_atomically(file, &sealed) {
                        tracing::warn!(label, "cannot seal the secret with its own key: {e}");
                    } else {
                        tracing::info!(label, "secret sealed with a key of its own");
                    }
                }
                Err(e) => tracing::warn!(label, "cannot make the secret's key: {e}"),
            }
        }
        Ok(plain)
    }

    /// Seals `plain` for `label` into `file`.
    pub fn write(&self, label: &str, file: &Path, plain: &[u8]) -> Result<(), BoxError> {
        let _sealing = self.sealing();
        write_atomically(file, &self.seal_locked(label, plain)?)?;
        Ok(())
    }

    /// Deletes `label`'s key, so its secret can no longer be opened.
    pub fn forget(&self, label: &str) {
        if let Ok(path) = self.path(label) {
            match fs::remove_file(path) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => tracing::warn!(label, "cannot delete the key: {e}"),
            }
        }
    }
}

fn entropy(purpose: &[u8], label: &str, key: &[u8]) -> Vec<u8> {
    let mut entropy = Vec::with_capacity(purpose.len() + label.len() + key.len() + 2);
    entropy.extend_from_slice(purpose);
    entropy.push(0);
    entropy.extend_from_slice(label.as_bytes());
    entropy.push(0);
    entropy.extend_from_slice(key);
    entropy
}

/// Writes through a temporary file of its own (named for this process and
/// write), flushed to the disk before it replaces `path`.
fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_owned();
    name.push(format!(
        ".{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let temp = path.with_file_name(name);
    let written = (|| {
        let mut file = fs::File::create(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written
}

/// An opened secret as text, wiped when dropped; `None` (and the bytes
/// wiped) if it is not UTF-8.
pub fn into_text(mut plain: Zeroizing<Vec<u8>>) -> Option<Zeroizing<String>> {
    match String::from_utf8(std::mem::take(&mut *plain)) {
        Ok(text) => Some(Zeroizing::new(text)),
        Err(e) => {
            zeroize::Zeroize::zeroize(&mut e.into_bytes());
            None
        }
    }
}

/// The label of an instance's Windows password.
pub fn instance(name: &str) -> String {
    format!("instance-{name}")
}

/// The label of a Roblox account's saved sign-in.
pub fn roblox(user_id: u64) -> String {
    format!("roblox-{user_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);

    impl Folder {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nim-keys-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn each_secret_needs_its_own_key() {
        let folder = Folder::new("own");
        let keys = Keys::open(folder.0.join("keys")).unwrap();
        let (a, b) = (folder.0.join("a.bin"), folder.0.join("b.bin"));
        keys.write(&instance("a"), &a, b"password a").unwrap();
        keys.write(&instance("b"), &b, b"password b").unwrap();
        assert_eq!(
            keys.read(&instance("a"), &a).unwrap().as_slice(),
            b"password a"
        );
        // Neither SYSTEM's key alone nor another account's key opens it.
        let sealed = fs::read(&a).unwrap();
        assert!(secrets::unprotect(&sealed).is_err());
        assert!(keys.open_secret(&instance("b"), &sealed).is_err());
        // Without its key it is gone for good.
        keys.forget(&instance("a"));
        assert!(keys.open_secret(&instance("a"), &sealed).is_err());
    }

    #[test]
    fn old_secrets_are_sealed_again_with_a_key() {
        let folder = Folder::new("old");
        let keys = Keys::open(folder.0.join("keys")).unwrap();
        let file = folder.0.join("123.bin");
        fs::write(&file, secrets::protect(b"cookie").unwrap()).unwrap();
        assert_eq!(
            keys.read(&roblox(123), &file).unwrap().as_slice(),
            b"cookie"
        );
        // Written back with its own key: SYSTEM's alone no longer opens it.
        let sealed = fs::read(&file).unwrap();
        assert!(secrets::unprotect(&sealed).is_err());
        assert_eq!(
            keys.read(&roblox(123), &file).unwrap().as_slice(),
            b"cookie"
        );
    }

    /// One sealed by a version from before NIM's names changed.
    #[test]
    fn secrets_sealed_under_the_old_name_are_sealed_again() {
        let folder = Folder::new("old-name");
        let keys = Keys::open(folder.0.join("keys")).unwrap();
        let (label, file) = (instance("a"), folder.0.join("a.bin"));
        keys.write(&label, &file, b"new").unwrap();
        let key = keys.key(&label).unwrap().unwrap();
        let old = entropy(old_names::SECRET_PURPOSE, &label, &key);
        let sealed = secrets::protect_with_entropy(b"password", &old).unwrap();
        fs::write(&file, &sealed).unwrap();
        assert!(keys.open_secret(&label, &sealed).unwrap().1);
        assert_eq!(keys.read(&label, &file).unwrap().as_slice(), b"password");
        let again = fs::read(&file).unwrap();
        assert!(!keys.open_secret(&label, &again).unwrap().1);
    }

    /// The secret's file cannot be written back after its key was made: it
    /// still opens, and is sealed with the key on a later read.
    #[test]
    fn a_migration_cut_short_loses_nothing() {
        let folder = Folder::new("cut-short");
        let keys = Keys::open(folder.0.join("keys")).unwrap();
        let file = folder.0.join("instance.bin");
        fs::write(&file, secrets::protect(b"windows password").unwrap()).unwrap();
        // Read-only: the rename over it fails, after the key was made.
        let mut permissions = fs::metadata(&file).unwrap().permissions();
        permissions.set_readonly(true);
        fs::set_permissions(&file, permissions.clone()).unwrap();
        assert_eq!(
            keys.read(&instance("a"), &file).unwrap().as_slice(),
            b"windows password"
        );
        assert!(keys.key(&instance("a")).unwrap().is_some());
        // Still the old seal, beside a key: it opens all the same.
        assert!(secrets::unprotect(&fs::read(&file).unwrap()).is_ok());
        assert_eq!(
            keys.read(&instance("a"), &file).unwrap().as_slice(),
            b"windows password"
        );
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        fs::set_permissions(&file, permissions).unwrap();
        // Writable again: the next read seals it with its key.
        assert_eq!(
            keys.read(&instance("a"), &file).unwrap().as_slice(),
            b"windows password"
        );
        assert!(secrets::unprotect(&fs::read(&file).unwrap()).is_err());
        assert_eq!(
            keys.read(&instance("a"), &file).unwrap().as_slice(),
            b"windows password"
        );
        let leftovers = fs::read_dir(&folder.0)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn sealing_one_label_from_many_threads_makes_one_key() {
        let folder = Folder::new("threads");
        let keys = Keys::open(folder.0.join("keys")).unwrap();
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let keys = keys.clone();
                let file = folder.0.join(format!("{i}.bin"));
                std::thread::spawn(move || {
                    keys.write(&roblox(7), &file, format!("cookie {i}").as_bytes())
                        .unwrap();
                    file
                })
            })
            .collect();
        for (i, thread) in threads.into_iter().enumerate() {
            let file = thread.join().unwrap();
            assert_eq!(
                keys.read(&roblox(7), &file).unwrap().as_slice(),
                format!("cookie {i}").as_bytes()
            );
        }
    }

    #[test]
    fn key_names_are_plain() {
        let folder = Folder::new("names");
        let keys = Keys::open(folder.0.join("keys")).unwrap();
        assert!(keys.seal("../x", b"x").is_err());
        assert!(keys.seal("", b"x").is_err());
        assert!(keys.seal("roblox-1", b"x").is_ok());
    }
}
