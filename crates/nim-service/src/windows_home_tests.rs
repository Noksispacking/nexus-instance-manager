//! Signing in over Remote Desktop as Windows Home does it: an account that is not in
//! Remote Desktop Users, on a real PC with real Remote Desktop Services. Changes who may
//! use Remote Desktop there, so CI runs it on a machine it throws away:
//! `cargo test -p nim-service windows_home -- --ignored`, elevated.

use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use nim_core::stop::StopFlag;
use nim_rdp::{Graphics, Target};
use nim_win::{accounts, listener, rights, sessions};

const NAME: &str = "nim-hometest";
const PASSWORD: &str = "First-pass-1!";

struct Account(String);

impl Account {
    fn new() -> Self {
        let _ = accounts::delete(NAME);
        accounts::create(NAME, PASSWORD, "NIM test").unwrap();
        // As NIM does for every instance.
        rights::grant(NAME, rights::REMOTE_LOGON).unwrap();
        Self(accounts::sid(NAME).unwrap())
    }
}

impl Drop for Account {
    fn drop(&mut self) {
        for session in sessions::list().unwrap_or_default() {
            if session.user.eq_ignore_ascii_case(NAME) {
                let _ = sessions::log_off(session.id);
            }
        }
        let _ = rights::revoke_all(NAME);
        let _ = listener::forget(&self.0);
        let _ = accounts::delete(NAME);
    }
}

/// Whether the account gets a session of its own within `wait`; what happened, if not.
fn signs_in(wait: Duration) -> Result<(), String> {
    let target = Target {
        host: "127.0.0.1".into(),
        port: crate::host::rdp_port(),
        username: NAME.into(),
        domain: std::env::var("COMPUTERNAME").ok(),
        password: PASSWORD.to_owned().into(),
        width: 1280,
        height: 720,
        frames: None,
        input: None,
        clipboard: None,
        graphics: Graphics::Bitmaps,
        output: None,
        meter: None,
        tap: None,
    };
    let stop = Arc::new(StopFlag::default());
    let ended = Arc::new(Mutex::new(None));
    let connection = thread::spawn({
        let (stop, ended) = (stop.clone(), ended.clone());
        move || {
            let result = nim_rdp::default_link().run(&target, &stop, &mut || {});
            *ended.lock().unwrap() = Some(format!("{result:?}"));
        }
    });
    let deadline = Instant::now() + wait;
    let result = loop {
        let there = sessions::list()
            .unwrap()
            .iter()
            .any(|s| s.user.eq_ignore_ascii_case(NAME) && s.state == "Active");
        if there {
            // Refused accounts can show up for a moment.
            thread::sleep(Duration::from_secs(5));
            let ended = ended.lock().unwrap().clone();
            break ended.map_or(Ok(()), Err);
        }
        if let Some(why) = ended.lock().unwrap().clone() {
            break Err(why);
        }
        if Instant::now() >= deadline {
            break Err("no session in time".into());
        }
        thread::sleep(Duration::from_millis(250));
    };
    stop.signal();
    let _ = connection.join();
    result
}

#[test]
#[ignore = "signs in to this PC over Remote Desktop with a new account; run elevated"]
fn windows_home_needs_the_account_on_the_connection_itself() {
    let account = Account::new();

    // The sign-in right alone: what skipping the missing group would leave.
    let refused = signs_in(Duration::from_secs(60));
    println!("without the group or access of its own: {refused:?}");
    assert!(refused.is_err(), "the right alone was enough");

    assert!(listener::allow(&account.0).unwrap());
    let allowed = signs_in(Duration::from_secs(120));
    println!("with access of its own: {allowed:?}");
    allowed.expect("signed in without the group");
}
