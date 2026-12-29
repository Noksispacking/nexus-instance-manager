//! Development only: records an instance's H.264 stream to a file, from its first
//! key frame, so decoders can be tested on real data (`nexus-instance-manager-service record`).
//! Beside it, the whole graphics channel from the new connection's start
//! (`nim_core::gfx`), so compositors can be tested on the same session.

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nim_core::{gfx, h264};
use nim_rdp::StreamTap;
use tracing::{info, warn};

/// How long a recording waits for a key frame before giving up.
const KEY_FRAME_WAIT: Duration = Duration::from_secs(30);
/// How often [`Tap::wait`] checks whether the recording is over.
const CHECK_EVERY: Duration = Duration::from_millis(100);

struct Recording {
    path: PathBuf,
    out: BufWriter<File>,
    seconds: u32,
    armed_at: Instant,
    /// Set at the first key frame; the recording ends `seconds` after it.
    until: Option<Instant>,
    units: u64,
    graphics: Graphics,
}

/// The graphics channel's recording: from the first channel that starts after the
/// recording does (the instance reconnects), and only that one.
struct Graphics {
    path: PathBuf,
    out: BufWriter<File>,
    /// When the channel started; `None` before it has.
    started: Option<Instant>,
    /// A second channel started, or writing failed: nothing more is added.
    closed: bool,
    messages: u64,
}

impl Recording {
    /// Why the recording is over at `now`, if it is.
    fn over(&self, now: Instant) -> Option<&'static str> {
        match self.until {
            Some(until) if now >= until => Some("time is up"),
            None if now.duration_since(self.armed_at) >= KEY_FRAME_WAIT => {
                Some("no key frame arrived")
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct State {
    recording: Option<Recording>,
    /// How the last recording ended: access units saved, or what went wrong.
    ended: Option<Result<u64, String>>,
}

#[derive(Default)]
pub struct Tap(Mutex<State>);

impl Tap {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts recording into a new file at `path`.
    pub fn start(&self, path: &Path, seconds: u32) -> std::io::Result<()> {
        let mut state = self.lock();
        if state.recording.is_some() {
            return Err(std::io::Error::other(
                "this instance is already being recorded",
            ));
        }
        let mut out = BufWriter::new(File::create(path)?);
        h264::write_header(&mut out)?;
        out.flush()?;
        let graphics_path = gfx::path_beside(path);
        let mut graphics = BufWriter::new(File::create(&graphics_path)?);
        gfx::write_header(&mut graphics)?;
        graphics.flush()?;
        *state = State {
            recording: Some(Recording {
                path: path.to_owned(),
                out,
                seconds,
                armed_at: Instant::now(),
                until: None,
                units: 0,
                graphics: Graphics {
                    path: graphics_path,
                    out: graphics,
                    started: None,
                    closed: false,
                    messages: 0,
                },
            }),
            ended: None,
        };
        Ok(())
    }

    /// Waits until the recording ends, whether or not the screen keeps changing:
    /// the number of access units saved, or why none were.
    pub fn wait(&self) -> Result<u64, String> {
        loop {
            {
                let mut state = self.lock();
                if let Some(why) = state
                    .recording
                    .as_ref()
                    .and_then(|r| r.over(Instant::now()))
                {
                    Self::finish(&mut state, why);
                }
                if state.recording.is_none() {
                    return state
                        .ended
                        .take()
                        .unwrap_or_else(|| Err("the recording was stopped".into()));
                }
            }
            std::thread::sleep(CHECK_EVERY);
        }
    }

    fn finish(state: &mut State, why: &str) {
        let Some(Recording {
            path,
            mut out,
            units,
            mut graphics,
            ..
        }) = state.recording.take()
        else {
            return;
        };
        match graphics.out.flush() {
            Ok(()) => info!(
                path = %graphics.path.display(),
                messages = graphics.messages,
                "graphics channel recording ended"
            ),
            Err(e) => warn!(
                path = %graphics.path.display(),
                "cannot write the graphics channel recording: {e}"
            ),
        }
        state.ended = Some(match out.flush() {
            Ok(()) if units == 0 => {
                warn!(path = %path.display(), why, "stream recording ended empty");
                Err(format!("nothing was recorded: {why}"))
            }
            Ok(()) => {
                info!(path = %path.display(), units, why, "stream recording ended");
                Ok(units)
            }
            Err(e) => {
                warn!(path = %path.display(), "stream recording failed: {e}");
                Err(format!("cannot write the recording: {e}"))
            }
        });
    }
}

impl StreamTap for Tap {
    fn access_unit(&self, data: &[u8]) {
        let mut state = self.lock();
        let now = Instant::now();
        let Some(recording) = state.recording.as_mut() else {
            return;
        };
        if recording.until.is_none() && h264::is_key_frame(data) {
            recording.until = Some(now + Duration::from_secs(recording.seconds.into()));
        }
        if let Some(why) = recording.over(now) {
            Self::finish(&mut state, why);
            return;
        }
        if recording.until.is_none() {
            return; // still waiting for a key frame
        }
        // Flushed each time, so the file on disk always ends with a whole unit.
        if let Err(e) =
            h264::write_access_unit(&mut recording.out, data).and_then(|()| recording.out.flush())
        {
            warn!(path = %recording.path.display(), "cannot write the recording: {e}");
            state.recording = None;
            state.ended = Some(Err(format!("cannot write the recording: {e}")));
            return;
        }
        recording.units += 1;
    }

    fn graphics_started(&self) {
        let mut state = self.lock();
        let Some(recording) = state.recording.as_mut() else {
            return;
        };
        let graphics = &mut recording.graphics;
        if graphics.started.is_some() {
            graphics.closed = true;
        } else {
            graphics.started = Some(Instant::now());
        }
    }

    fn graphics(&self, data: &[u8]) {
        let mut state = self.lock();
        let Some(recording) = state.recording.as_mut() else {
            return;
        };
        let graphics = &mut recording.graphics;
        let Some(started) = graphics.started.filter(|_| !graphics.closed) else {
            return;
        };
        let at_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        if let Err(e) = gfx::write_message(&mut graphics.out, at_us, data) {
            warn!(path = %graphics.path.display(), "cannot write the graphics channel recording: {e}");
            graphics.closed = true;
            return;
        }
        graphics.messages += 1;
    }
}

/// Each instance's tap.
#[derive(Default)]
pub struct Taps(Mutex<HashMap<String, Arc<Tap>>>);

impl Taps {
    pub fn tap(&self, instance: &str) -> Arc<Tap> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(instance.to_owned())
            .or_default()
            .clone()
    }

    pub fn remove(&self, instance: &str) {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(instance);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_from_the_first_key_frame() {
        let dir = std::env::temp_dir().join(format!("nim-tap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.h264s");
        let tap = Tap::default();
        tap.access_unit(&[0, 0, 1, 0x65]); // not recording: ignored
        tap.start(&path, 60).unwrap();
        assert!(tap.start(&path, 60).is_err(), "one recording at a time");
        tap.access_unit(&[0, 0, 1, 0x41, 1]); // before a key frame: skipped
        tap.access_unit(&[0, 0, 1, 0x65, 2]);
        tap.access_unit(&[0, 0, 1, 0x41, 3]);
        // Complete on disk while still recording.
        let units = h264::read_stream(File::open(&path).unwrap()).unwrap();
        assert_eq!(units.len(), 2);
        // The deadline passes with no further units: wait still ends it.
        tap.lock().recording.as_mut().unwrap().until = Some(Instant::now());
        assert_eq!(tap.wait(), Ok(2));
        tap.access_unit(&[0, 0, 1, 0x41, 4]); // after the end: ignored
        let units = h264::read_stream(File::open(&path).unwrap()).unwrap();
        assert_eq!(units, vec![vec![0, 0, 1, 0x65, 2], vec![0, 0, 1, 0x41, 3]]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn gives_up_without_a_key_frame() {
        let dir = std::env::temp_dir().join(format!("nim-tap-nokey-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tap = Tap::default();
        tap.start(&dir.join("b.h264s"), 10).unwrap();
        tap.access_unit(&[0, 0, 1, 0x41, 1]);
        tap.lock().recording.as_mut().unwrap().armed_at =
            Instant::now().checked_sub(KEY_FRAME_WAIT).unwrap();
        assert!(tap.wait().unwrap_err().contains("no key frame"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn records_one_graphics_channel_from_its_start() {
        let dir = std::env::temp_dir().join(format!("nim-tap-gfx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("c.h264s");
        let tap = Tap::default();
        tap.start(&path, 60).unwrap();
        tap.graphics(&[1]); // the old connection's channel: skipped
        tap.graphics_started();
        tap.graphics(&[2, 3]);
        tap.access_unit(&[0, 0, 1, 0x65, 2]);
        tap.graphics(&[4]);
        tap.graphics_started(); // a second channel: the recording stops there
        tap.graphics(&[5]);
        tap.lock().recording.as_mut().unwrap().until = Some(Instant::now());
        assert_eq!(tap.wait(), Ok(1));
        let messages = gfx::read_messages(File::open(gfx::path_beside(&path)).unwrap()).unwrap();
        let data: Vec<_> = messages.into_iter().map(|m| m.data).collect();
        assert_eq!(data, vec![vec![2, 3], vec![4]]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
