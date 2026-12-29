//! The Windows users who use NIM: every person on the PC may, and no instance's account
//! (`nim_core::security::may_use_service`). The pipe lets every local user connect, so
//! each connection is checked here: once before anything is read from it, by the client's
//! process, so that an instance cannot fill the pipe with connections; and again by the
//! user Windows says is at the other end, which a process id cannot get wrong.
//!
//! What a user may read without asking the service (its logs, the shared frames) is
//! allowed for each by name, the first time they connect, and remembered in
//! `service.toml`: allowing every local user would let instances read it too.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use nim_core::security::{SYSTEM_SID, data_folder_sddl, may_use_service};
use nim_store::{ConfigStore, ServiceConfig};
use nim_win::pipe::PipeStream;
use nim_win::security::{SecurityDescriptor, process_user_sid};
use tracing::{info, warn};

use crate::frames::Frames;

pub struct Users {
    /// The service's data folder.
    folder: PathBuf,
    store: Arc<ConfigStore>,
    frames: Arc<Frames>,
    /// Those who may read the folder and the frames.
    known: Mutex<Vec<String>>,
}

impl Users {
    pub fn new(
        folder: PathBuf,
        store: Arc<ConfigStore>,
        frames: Arc<Frames>,
        config: &ServiceConfig,
    ) -> Self {
        Self {
            folder,
            store,
            frames,
            known: Mutex::new(config.all_users()),
        }
    }

    /// `Err` with the reason when process `pid`'s user may not use the service. Reads
    /// nothing from the pipe.
    pub fn check_process(&self, pid: Option<u32>) -> Result<(), String> {
        let pid = pid.ok_or("the client's process is unknown")?;
        let sid = process_user_sid(pid)
            .map_err(|e| format!("cannot tell which user process {pid} runs as: {e}"))?;
        check(&sid)
    }

    /// The SID of the user at the other end of `stream`, from which something was read,
    /// who may read what the service shares from now on.
    ///
    /// # Errors
    ///
    /// The reason when they may not use the service.
    pub fn admit(&self, stream: &PipeStream) -> Result<String, String> {
        let sid = stream
            .client_user_sid()
            .map_err(|e| format!("cannot tell which user is connecting: {e}"))?;
        check(&sid)?;
        if sid != SYSTEM_SID {
            self.remember(&sid);
        }
        Ok(sid)
    }

    fn remember(&self, sid: &str) {
        let mut known = self.known.lock().unwrap_or_else(|e| e.into_inner());
        if known.iter().any(|user| user == sid) {
            return;
        }
        known.push(sid.to_owned());
        info!(users = known.len(), "a new Windows user opened the manager");
        self.frames.allow(&known);
        // Neither stops them: they only do without the service's logs, or are new again
        // when the service next starts.
        if let Err(e) = self.store.update(|config| config.add_user(sid)) {
            warn!("cannot save the new user: {e}");
        }
        let shared = SecurityDescriptor::from_sddl(&data_folder_sddl(&known))
            .and_then(|descriptor| descriptor.apply_to_path(&self.folder));
        if let Err(e) = shared {
            warn!("the new user cannot read the service's logs: {e}");
        }
    }
}

fn check(sid: &str) -> Result<(), String> {
    may_use_service(sid, nim_win::sid::account_name(sid).as_deref()).map_err(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_user_is_remembered_once() {
        let folder = std::env::temp_dir().join(format!("nim-users-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let store = Arc::new(ConfigStore::new(folder.join("service.toml")));
        let me = nim_win::security::current_user_sid().unwrap();
        // This test's own user keeps the right to delete the folder: it owns it.
        store.update(|c| c.installed_by(&me)).unwrap();
        let config = store.load().unwrap().config;
        let frames = Arc::new(Frames::new(&config.all_users()));
        let users = Users::new(folder.clone(), store.clone(), frames, &config);
        users.remember(&me);
        assert_eq!(store.load().unwrap().config.all_users(), [me.as_str()]);
        for _ in 0..2 {
            users.remember("S-1-5-21-1-2-3-1002");
        }
        assert_eq!(
            store.load().unwrap().config.all_users(),
            [me.as_str(), "S-1-5-21-1-2-3-1002"]
        );
        let _ = std::fs::remove_dir_all(&folder);
    }
}
