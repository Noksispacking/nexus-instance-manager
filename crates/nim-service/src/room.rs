//! Finds out whether the graphics card has room for more programs, by trying: a
//! few copies of this program each open the card, say whether they could, and
//! exit. Windows has no way to ask.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use nim_win::gpu_video::{Admission, admit};
use tracing::{info, warn};

/// The command that makes this program one of the copies.
pub const HOLD_COMMAND: &str = "hold-graphics-card";
const HELD: &str = "held";
const FULL: &str = "full";
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// The longest the copies get to answer, all together.
const ANSWER_WITHIN: Duration = Duration::from_secs(10);

/// One of the copies: opens the graphics card, says whether it could, and keeps
/// it until its input closes.
pub fn hold() {
    let admission = admit();
    let answer = match &admission {
        Admission::Admitted(_) => HELD.to_owned(),
        Admission::Full(_) => FULL.to_owned(),
        Admission::Failed(e) => format!("failed: {e}"),
    };
    let mut out = std::io::stdout();
    let _ = writeln!(out, "{answer}").and_then(|()| out.flush());
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
    drop(admission);
}

/// How many of `programs` more programs the graphics card has room for now;
/// `None` when that cannot be found out.
pub fn check(programs: usize) -> Option<usize> {
    let started = Instant::now();
    let mut copies = Copies::default();
    let (tell, answers) = mpsc::channel();
    for _ in 0..programs {
        if let Err(e) = copies.add(&tell) {
            warn!("cannot check the graphics card's room: {e}");
            return None;
        }
    }
    drop(tell);
    let mut room = 0;
    for _ in 0..programs {
        let left = ANSWER_WITHIN.saturating_sub(started.elapsed());
        match answers.recv_timeout(left).as_deref() {
            Ok(HELD) => room += 1,
            Ok(FULL) => {}
            Ok(other) => {
                warn!("cannot check the graphics card's room: {other}");
                return None;
            }
            Err(e) => {
                warn!(programs, room, "cannot check the graphics card's room: {e}");
                return None;
            }
        }
    }
    info!(programs, room, took = ?started.elapsed(), "checked the graphics card's room");
    Some(room)
}

/// The running copies, ended when dropped.
#[derive(Default)]
struct Copies(Vec<Child>);

impl Copies {
    /// Starts one, whose answer goes to `tell`.
    fn add(&mut self, tell: &mpsc::Sender<String>) -> std::io::Result<()> {
        let mut child = Command::new(std::env::current_exe()?)
            .arg(HOLD_COMMAND)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()?;
        let out = child.stdout.take();
        self.0.push(child);
        let tell = tell.clone();
        std::thread::Builder::new()
            .name("graphics-room".into())
            .spawn(move || {
                let mut answer = String::new();
                if let Some(out) = out {
                    let _ = BufReader::new(out).read_line(&mut answer);
                }
                let _ = tell.send(answer.trim_end().to_owned());
            })?;
        Ok(())
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        // All first, so the card is free again as soon as possible.
        for child in &mut self.0 {
            let _ = child.kill();
        }
        for child in &mut self.0 {
            let _ = child.wait();
        }
    }
}
