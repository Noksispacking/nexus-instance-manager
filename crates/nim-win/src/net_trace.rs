//! How many bytes each process sends and receives, from the events of Windows'
//! `Microsoft-Windows-Kernel-Network` provider (Event Tracing for Windows). It needs
//! administrator or service rights. Runs only while a [`NetworkTrace`] lives.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use nim_core::resources::network_event;
use windows::Win32::Foundation::{ERROR_SUCCESS, WIN32_ERROR};
use windows::Win32::System::Diagnostics::Etw::{
    CONTROLTRACE_HANDLE, CloseTrace, ControlTraceW, EVENT_CONTROL_CODE_ENABLE_PROVIDER,
    EVENT_RECORD, EVENT_TRACE_CONTROL_STOP, EVENT_TRACE_LOGFILEW, EVENT_TRACE_PROPERTIES,
    EVENT_TRACE_REAL_TIME_MODE, EnableTraceEx2, OpenTraceW, PROCESS_TRACE_MODE_EVENT_RECORD,
    PROCESS_TRACE_MODE_REAL_TIME, PROCESSTRACE_HANDLE, ProcessTrace, StartTraceW,
    TRACE_LEVEL_INFORMATION, WNODE_FLAG_TRACED_GUID,
};
use windows::core::{GUID, PCWSTR, PWSTR};

use crate::wide;

/// The session's name: one at a time on the PC.
const SESSION: &str = "Nexus Instance Manager network use";
/// `Microsoft-Windows-Kernel-Network`, and its keywords for IPv4 and IPv6.
const PROVIDER: GUID = GUID::from_u128(0x7dd42a49_5329_4832_8dfd_43d979153a88);
const IPV4_AND_IPV6: u64 = 0x10 | 0x20;
/// Room for the session's name behind its properties, in UTF-16 units.
const NAME_ROOM: usize = 64;

type Bytes = Mutex<HashMap<u32, u64>>;

/// A running trace.
pub struct NetworkTrace {
    session: CONTROLTRACE_HANDLE,
    trace: PROCESSTRACE_HANDLE,
    reader: Option<JoinHandle<()>>,
    /// Bytes since last taken, by process. The callback reads it through a pointer,
    /// so it is dropped after `reader` has ended.
    bytes: Arc<Bytes>,
    taken: Instant,
}

/// The session's properties, with the room Windows wants for its name after them.
#[repr(C)]
struct Properties {
    head: EVENT_TRACE_PROPERTIES,
    name: [u16; NAME_ROOM],
}

fn properties() -> Properties {
    let mut head = EVENT_TRACE_PROPERTIES::default();
    head.Wnode.BufferSize = size_of::<Properties>() as u32;
    head.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
    head.Wnode.ClientContext = 1; // time from the performance counter
    head.BufferSize = 64; // KB
    head.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
    head.FlushTimer = 1; // second: the least
    head.LoggerNameOffset = std::mem::offset_of!(Properties, name) as u32;
    Properties {
        head,
        name: [0; NAME_ROOM],
    }
}

fn check(what: &str, status: WIN32_ERROR) -> Result<(), String> {
    if status == ERROR_SUCCESS {
        return Ok(());
    }
    Err(format!(
        "{what}: {}",
        windows::core::Error::from(status.to_hresult())
    ))
}

/// Stops the session, by its handle or (with none) its name.
fn stop(session: CONTROLTRACE_HANDLE) {
    let name = wide(SESSION);
    let mut properties = properties();
    // SAFETY: `properties` has the room its sizes say, and both outlive the call.
    unsafe {
        let _ = ControlTraceW(
            session,
            PCWSTR(name.as_ptr()),
            (&raw mut properties).cast(),
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

impl NetworkTrace {
    /// Starts counting.
    pub fn start() -> Result<Self, String> {
        // Left over from a service that did not end properly: sessions outlive
        // the process that started them.
        stop(CONTROLTRACE_HANDLE::default());
        let mut name = wide(SESSION);
        let mut session = CONTROLTRACE_HANDLE::default();
        let mut properties = properties();
        // SAFETY: as in `stop`; `session` receives the handle.
        check("starting the trace", unsafe {
            StartTraceW(
                &mut session,
                PCWSTR(name.as_ptr()),
                (&raw mut properties).cast(),
            )
        })?;
        // SAFETY: `session` was just started, and `PROVIDER` is a constant.
        let enabled = check("turning network events on", unsafe {
            EnableTraceEx2(
                session,
                &PROVIDER,
                EVENT_CONTROL_CODE_ENABLE_PROVIDER.0,
                TRACE_LEVEL_INFORMATION as u8,
                IPV4_AND_IPV6,
                0,
                0,
                None,
            )
        });
        if let Err(e) = enabled {
            stop(session);
            return Err(e);
        }
        let bytes: Arc<Bytes> = Arc::default();
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(name.as_mut_ptr()),
            Context: Arc::as_ptr(&bytes).cast_mut().cast::<c_void>(),
            ..Default::default()
        };
        log.Anonymous1.ProcessTraceMode =
            PROCESS_TRACE_MODE_REAL_TIME | PROCESS_TRACE_MODE_EVENT_RECORD;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        // SAFETY: `log` and the name it points at outlive the call. `Context` stays
        // valid until the reader has ended (see `drop`).
        let trace = unsafe { OpenTraceW(&mut log) };
        if trace.Value == u64::MAX {
            let e = windows::core::Error::from_thread();
            stop(session);
            return Err(format!("reading the trace: {e}"));
        }
        let reader = std::thread::Builder::new()
            .name("network-trace".into())
            .spawn(move || {
                // SAFETY: `trace` is open; it is closed only after this returns, or
                // to make it return.
                let _ = unsafe { ProcessTrace(&[trace], None, None) };
            });
        let mut started = Self {
            session,
            trace,
            reader: None,
            bytes,
            taken: Instant::now(),
        };
        // Without the thread, dropping `started` stops the session.
        started.reader = Some(reader.map_err(|e| format!("cannot start a thread: {e}"))?);
        Ok(started)
    }

    /// Bytes a second each process sent and received since the last call, or since
    /// the start.
    pub fn rates(&mut self) -> HashMap<u32, u64> {
        let bytes = std::mem::take(&mut *self.bytes.lock().unwrap_or_else(|e| e.into_inner()));
        let now = Instant::now();
        let seconds = now.duration_since(self.taken).as_secs_f64().max(0.001);
        self.taken = now;
        bytes
            .into_iter()
            .map(|(pid, bytes)| (pid, (bytes as f64 / seconds) as u64))
            .collect()
    }
}

impl Drop for NetworkTrace {
    fn drop(&mut self) {
        stop(self.session);
        // SAFETY: opened in `start` and closed once, here.
        unsafe {
            let _ = CloseTrace(self.trace);
        }
        // `ProcessTrace` returns once the session has stopped; then nothing uses
        // `bytes` any more.
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
    }
}

/// One event, on the reader's thread.
unsafe extern "system" fn on_event(event: *mut EVENT_RECORD) {
    // SAFETY: Windows passes a valid record, whose `UserData` holds
    // `UserDataLength` bytes, and the `Context` given in `start`, which lives until
    // the reader has ended.
    let (event, bytes) = unsafe {
        let event = &*event;
        (event, &*event.UserContext.cast_const().cast::<Bytes>())
    };
    if event.EventHeader.ProviderId != PROVIDER || event.UserData.is_null() {
        return;
    }
    // SAFETY: as above.
    let data = unsafe {
        std::slice::from_raw_parts(
            event.UserData.cast_const().cast::<u8>(),
            event.UserDataLength.into(),
        )
    };
    if let Some((pid, size)) = network_event(event.EventHeader.EventDescriptor.Id, data) {
        *bytes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(pid)
            .or_default() += u64::from(size);
    }
}
