//! Keeps `nexus-instance-manager-agent` running in each running instance's session and
//! relays what it says: its textures go to `Frames` (and from there to the
//! manager), each finished picture is announced on the instance's frame bus, and
//! each answer tells it how often the manager shows the screen.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nim_core::agent::{FromAgent, ToAgent, pipe_name};
use nim_core::protocol::{read_message, write_message};
use nim_core::security::pipe_sddl;
use nim_core::stop::StopFlag;
use nim_rdp::LinkMeter;
use nim_win::gpu_compose::SharedScreen;
use nim_win::pipe::{PipeServer, PipeStream};
use nim_win::{accounts, launch, pipe};
use tracing::{info, warn};

use crate::frames::Frames;
use crate::instances::InstanceManager;
use crate::stuck::StuckWatch;

/// How often sessions are checked for an agent to start.
const CHECK_EVERY: Duration = Duration::from_secs(2);
/// How long a started agent has to connect.
const CONNECT_WITHIN: Duration = Duration::from_secs(10);
/// Between starts in one session; doubled each time an agent ends soon after
/// starting, up to `RETRY_AT_MOST`.
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_AT_MOST: Duration = Duration::from_secs(120);
/// The same when one was stuck, however long it ran: started again at once the first
/// time, then after these, since each try costs the manager a picture that stands
/// still until it is found stuck again.
const RETRY_STUCK_FIRST: Duration = Duration::from_secs(60);
const RETRY_STUCK: Duration = Duration::from_secs(30 * 60);
/// An agent that ran this long was fine: the next start is not delayed.
const RAN_WELL: Duration = Duration::from_secs(60);

pub const PROGRAM: &str = "nexus-instance-manager-agent.exe";

/// One instance's agent, as last started.
struct Agent {
    session: u32,
    running: Arc<AtomicBool>,
    started: Instant,
    /// Before the next start.
    retry: Duration,
    /// It ended because it was stuck (`stuck.rs`).
    stuck: Arc<AtomicBool>,
}

/// How long after its start an agent that ended may be followed by the next, given
/// this one's `retry` and how long ago it started; `stuck`: why it ended.
fn next_retry(retry: Duration, started: Duration, stuck: bool) -> Duration {
    if stuck && started < RETRY_STUCK + retry {
        (retry * 2).clamp(RETRY_STUCK_FIRST, RETRY_STUCK)
    } else if started < RAN_WELL + retry {
        (retry * 2).min(RETRY_AT_MOST.max(retry))
    } else {
        RETRY_FIRST
    }
}

/// Starts and watches the agents until `stop`.
pub fn run(stop: &StopFlag, instances: &InstanceManager, frames: &Arc<Frames>) {
    let program = match crate::serve::installed_program(PROGRAM) {
        Ok(program) => program,
        Err(e) => {
            warn!("capture agents off: {e}");
            return;
        }
    };
    if !program.is_file() {
        warn!(
            program = %program.display(),
            "capture agents off: the agent is not next to the service"
        );
        return;
    }
    info!(program = %program.display(), "capture agents on");
    let mut agents: HashMap<String, Agent> = HashMap::new();
    let mut start = 0u64;
    while !stop.wait_timeout(CHECK_EVERY) {
        let Ok(list) = instances.list() else {
            continue;
        };
        for instance in list.into_iter().filter(|i| i.running) {
            let Some(session) = instance.session.filter(|s| s.state == "Active") else {
                continue;
            };
            let retry = match agents.get(&instance.name) {
                Some(agent) if agent.session == session.id => {
                    if agent.running.load(Ordering::Relaxed)
                        || agent.started.elapsed() < agent.retry
                    {
                        continue;
                    }
                    next_retry(
                        agent.retry,
                        agent.started.elapsed(),
                        agent.stuck.load(Ordering::Relaxed),
                    )
                }
                _ => RETRY_FIRST,
            };
            start += 1;
            let running = Arc::new(AtomicBool::new(true));
            let stuck = Arc::new(AtomicBool::new(false));
            agents.insert(
                instance.name.clone(),
                Agent {
                    session: session.id,
                    running: running.clone(),
                    started: Instant::now(),
                    retry,
                    stuck: stuck.clone(),
                },
            );
            let job = Job {
                instance: instance.name.clone(),
                account: instance.account.clone(),
                session: session.id,
                pipe: pipe_name(&instance.name, start),
                program: program.clone(),
                frames: frames.clone(),
                meter: instances.meter(&instance.name),
                stuck,
            };
            let spawned = thread::Builder::new()
                .name(format!("agent-{}", instance.name))
                .spawn(move || {
                    if let Err(e) = job.serve() {
                        warn!(instance = job.instance, "capture agent: {e}");
                    }
                    job.frames.agent_screen(&job.instance, None);
                    running.store(false, Ordering::Relaxed);
                });
            if let Err(e) = spawned {
                warn!(instance = instance.name, "cannot start a thread: {e}");
            }
        }
    }
}

struct Job {
    instance: String,
    account: String,
    session: u32,
    pipe: String,
    program: PathBuf,
    frames: Arc<Frames>,
    /// The instance's counters for the developer overlay.
    meter: Arc<LinkMeter>,
    stuck: Arc<AtomicBool>,
}

impl Job {
    /// Starts the agent and relays for it until it ends.
    fn serve(&self) -> Result<(), String> {
        let sid = accounts::sid(&self.account)
            .ok_or_else(|| format!("no SID for account {}", self.account))?;
        let sddl = pipe_sddl(&sid).ok_or("unexpected SID format")?;
        let mut server =
            PipeServer::new(&self.pipe, &sddl).map_err(|e| format!("agent pipe: {e}"))?;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name(format!("agent-pipe-{}", self.instance))
            .spawn(move || {
                let _ = tx.send(server.accept());
            })
            .map_err(|e| e.to_string())?;
        let pid = launch::run_as_session_user(
            self.session,
            &self.program,
            &["--pipe".to_string(), self.pipe.clone()],
        );
        let pid = match pid {
            Ok(pid) => pid,
            Err(e) => {
                pipe::wake(&self.pipe);
                return Err(format!("cannot start it in session {}: {e}", self.session));
            }
        };
        let stream = match rx.recv_timeout(CONNECT_WITHIN) {
            Ok(Ok(stream)) => stream,
            Ok(Err(e)) => return Err(format!("agent pipe: {e}")),
            Err(_) => {
                pipe::wake(&self.pipe);
                return Err(format!("it did not connect within {CONNECT_WITHIN:?}"));
            }
        };
        if stream.client_pid() != Some(pid) {
            return Err("another process connected to its pipe".into());
        }
        info!(
            instance = self.instance,
            session = self.session,
            pid,
            "capture agent started"
        );
        self.relay(stream, pid)
    }

    fn relay(&self, mut stream: PipeStream, pid: u32) -> Result<(), String> {
        let mut slots = 0usize;
        let mut screen_pixels = 0u64;
        let mut watch = StuckWatch::default();
        let mut asked = false;
        let mut unavailable: Option<String> = None;
        let mut reasons = nim_core::untrusted::RateLimit::new(5, Duration::from_secs(60));
        loop {
            let message: FromAgent = match read_message(&mut stream) {
                Ok(message) => message,
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    info!(instance = self.instance, "capture agent ended");
                    return Ok(());
                }
                Err(e) => return Err(format!("reading from it: {e}")),
            };
            match message {
                FromAgent::Screen {
                    width,
                    height,
                    adapter,
                    handles,
                } => {
                    let (Ok(w), Ok(h)) = (u16::try_from(width), u16::try_from(height)) else {
                        return Err(format!("a {width}x{height} screen"));
                    };
                    let screen = SharedScreen::adopt(pid, &handles, w, h, adapter)?;
                    info!(
                        instance = self.instance,
                        generation = screen.generation,
                        width,
                        height,
                        adapter = format!("{:08X}:{:08X}", adapter.0, adapter.1),
                        "capture agent textures"
                    );
                    slots = handles.len();
                    screen_pixels = u64::from(width) * u64::from(height);
                    watch.picture();
                    unavailable = None;
                    self.frames.agent_screen(&self.instance, Some(screen));
                }
                FromAgent::Presented { slot, capture_us } => {
                    let slot = slot as usize;
                    if slot >= slots {
                        return Err(format!("a picture in slot {slot} of {slots}"));
                    }
                    watch.picture();
                    self.meter.agent_picture(Duration::from_micros(capture_us));
                    self.frames.agent_presented(&self.instance, slot);
                }
                FromAgent::Idle {
                    timeouts,
                    pointer_only,
                    restarts,
                } => {
                    if let Some(silent) = watch.nothing_new(
                        Instant::now(),
                        asked && slots > 0,
                        self.meter.changed_pixels(),
                        screen_pixels,
                    ) {
                        // Closing the pipe ends it, and the connection's pictures
                        // are used until the next one starts.
                        self.stuck.store(true, Ordering::Relaxed);
                        warn!(
                            instance = self.instance,
                            silent_s = silent.as_secs(),
                            timeouts,
                            pointer_only,
                            restarts,
                            "capture agent stuck: it gets no new pictures although the screen \
                             changes; the connection's pictures are used, and it is started again"
                        );
                        return Ok(());
                    }
                }
                FromAgent::Unavailable { reason } => {
                    // The agent runs as the instance's user: its text is cut
                    // to a line, and a reason that keeps changing is logged
                    // at a bounded rate.
                    let reason = nim_core::untrusted::log_text(&reason);
                    if unavailable.as_deref() != Some(reason.as_str())
                        && let Some(left_out) = reasons.allow(Instant::now())
                    {
                        warn!(
                            instance = self.instance,
                            left_out, "capture agent cannot capture: {reason}"
                        );
                    }
                    unavailable = Some(reason);
                    slots = 0;
                    self.frames.agent_screen(&self.instance, None);
                }
            }
            let interval_ms = if slots == 0 {
                0
            } else {
                self.frames.agent_pace_ms(&self.instance)
            };
            asked = interval_ms != 0;
            // Windows leaves the freeze watch's refreshes unanswered while an
            // agent holds the screen, shown by the manager or not (hidden:
            // `interval_ms` 0), so every message counts as a sign of life.
            self.meter
                .agent_spoke(slots > 0, self.frames.agent_drawable(&self.instance));
            let pace = ToAgent::Pace { interval_ms };
            write_message(&mut stream, &pace).map_err(|e| format!("writing to it: {e}"))?;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{RAN_WELL, RETRY_AT_MOST, RETRY_FIRST, RETRY_STUCK, next_retry};

    #[test]
    fn a_stuck_agent_is_tried_less_and_less_often() {
        let day = Duration::from_secs(24 * 60 * 60);
        // One that ends soon after starting, and one that ran well.
        assert_eq!(next_retry(RETRY_FIRST, RETRY_FIRST, false), RETRY_FIRST * 2);
        assert_eq!(
            next_retry(RETRY_AT_MOST, RETRY_AT_MOST, false),
            RETRY_AT_MOST
        );
        assert_eq!(next_retry(RETRY_AT_MOST, day, false), RETRY_FIRST);
        // Stuck again after running for minutes: still doubled, up to its own limit.
        let mut retry = RETRY_FIRST;
        for _ in 0..12 {
            let next = next_retry(retry, retry + RAN_WELL * 2, true);
            assert!(next > retry || next == RETRY_STUCK);
            retry = next;
        }
        assert_eq!(retry, RETRY_STUCK);
        assert_eq!(
            next_retry(retry, day, true),
            RETRY_FIRST,
            "it ran well for long"
        );
    }
}
