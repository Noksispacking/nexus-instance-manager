//! `nexus-instance-manager-agent`: runs in an instance's session, as its account, started by the
//! service. Captures the session's desktop on the GPU into shared
//! textures and tells the service, on the pipe named by `--pipe`, which textures
//! and when each picture is ready. No window, no console; it ends when the
//! service's pipe closes.

#![cfg_attr(windows, windows_subsystem = "windows")]

use std::process::ExitCode;

#[cfg(windows)]
fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let pipe = match (args.next().as_deref(), args.next()) {
        (Some("--pipe"), Some(pipe)) => pipe,
        _ => return ExitCode::FAILURE,
    };
    match agent::run(&pipe) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(not(windows))]
fn main() -> ExitCode {
    eprintln!("nexus-instance-manager-agent runs on Windows only");
    ExitCode::FAILURE
}

#[cfg(windows)]
mod agent {
    use std::io;
    use std::thread;
    use std::time::{Duration, Instant};

    use nim_core::agent::{FromAgent, IDLE_ASK_MS, ToAgent};
    use nim_core::protocol::{read_message, write_message};
    use nim_win::capture::{Capture, Grab};
    use nim_win::pipe::{self, PipeStream};

    /// How long to wait before trying to capture again after it failed.
    const RETRY: Duration = Duration::from_secs(1);

    struct Service {
        pipe: PipeStream,
        /// Between pictures, as the service last said; zero: none for now.
        interval: Duration,
        told_at: Instant,
    }

    /// What the looks since the last picture found.
    #[derive(Default)]
    struct Looks {
        timeouts: u32,
        pointer_only: u32,
        restarts: u32,
    }

    impl Looks {
        fn idle(&self) -> FromAgent {
            FromAgent::Idle {
                timeouts: self.timeouts,
                pointer_only: self.pointer_only,
                restarts: self.restarts,
            }
        }
    }

    impl Service {
        /// Sends `message` and takes the pace from the answer. An error means the
        /// service is gone.
        fn tell(&mut self, message: &FromAgent) -> io::Result<()> {
            write_message(&mut self.pipe, message)?;
            let ToAgent::Pace { interval_ms } = read_message(&mut self.pipe)?;
            self.interval = Duration::from_millis(interval_ms);
            self.told_at = Instant::now();
            Ok(())
        }

        fn idle_for(&self) -> Duration {
            self.told_at.elapsed()
        }
    }

    pub fn run(pipe: &str) -> io::Result<()> {
        let pipe = connect(pipe)?;
        let mut service = Service {
            pipe,
            interval: Duration::ZERO,
            told_at: Instant::now(),
        };
        let idle_ask = Duration::from_millis(IDLE_ASK_MS.into());
        loop {
            let mut capture = match Capture::new() {
                Ok(capture) => capture,
                Err(reason) => {
                    service.tell(&FromAgent::Unavailable { reason })?;
                    thread::sleep(RETRY);
                    continue;
                }
            };
            service.tell(&screen(&capture))?;
            let mut last = Instant::now()
                .checked_sub(Duration::from_secs(1))
                .unwrap_or_else(Instant::now);
            let mut looks = Looks::default();
            loop {
                if service.interval.is_zero() {
                    // Nothing shows the screen: look again later.
                    thread::sleep(idle_ask);
                    looks = Looks::default();
                    service.tell(&looks.idle())?;
                    continue;
                }
                // A little early rather than a frame late: the desktop's own
                // pictures come at about the same rate.
                let due = last + service.interval - service.interval / 8;
                let now = Instant::now();
                if now < due {
                    thread::sleep(due - now);
                }
                match capture.grab(IDLE_ASK_MS) {
                    Ok(Grab::New { slot, took }) => {
                        last = Instant::now();
                        looks = Looks::default();
                        service.tell(&FromAgent::Presented {
                            slot: slot as u32,
                            capture_us: u64::try_from(took.as_micros()).unwrap_or(u64::MAX),
                        })?;
                    }
                    Ok(nothing @ (Grab::Unchanged | Grab::PointerOnly | Grab::Restarted)) => {
                        let count = match nothing {
                            Grab::PointerOnly => &mut looks.pointer_only,
                            Grab::Restarted => &mut looks.restarts,
                            _ => &mut looks.timeouts,
                        };
                        *count = count.saturating_add(1);
                        if service.idle_for() >= idle_ask {
                            service.tell(&looks.idle())?;
                        }
                    }
                    Ok(Grab::Resized) => service.tell(&screen(&capture))?,
                    Err(reason) => {
                        service.tell(&FromAgent::Unavailable { reason })?;
                        thread::sleep(RETRY);
                        break;
                    }
                }
            }
        }
    }

    /// The service makes the pipe as it starts the agent: it may not be there yet.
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

    fn screen(capture: &Capture) -> FromAgent {
        let ring = capture.ring();
        FromAgent::Screen {
            width: ring.width,
            height: ring.height,
            adapter: ring.adapter,
            handles: ring.handles,
        }
    }
}
