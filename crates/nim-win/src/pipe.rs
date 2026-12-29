#![deny(clippy::undocumented_unsafe_blocks)]

use std::io::{self, Read, Write};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_FILE_NOT_FOUND, ERROR_PIPE_BUSY,
    ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Security::{RevertToSelf, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_NONE,
    OPEN_EXISTING, PIPE_ACCESS_DUPLEX, ReadFile, SECURITY_IDENTIFICATION, SECURITY_SQOS_PRESENT,
    WriteFile,
};
use windows::Win32::System::IO::CancelIoEx;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, GetNamedPipeClientProcessId, GetNamedPipeServerSessionId,
    ImpersonateNamedPipeClient, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
    PIPE_WAIT, WaitNamedPipeW,
};
use windows::core::PCWSTR;

use crate::security::SecurityDescriptor;
use crate::wide;

const BUFFER_BYTES: u32 = 64 * 1024;

/// One connected end of a named pipe.
pub struct PipeStream {
    handle: HANDLE,
}

// SAFETY: a pipe handle may be used from any thread; the stream owns it, and
// `&mut self` keeps each stream to one thread at a time.
unsafe impl Send for PipeStream {}

impl PipeStream {
    /// Process ID of the connected client (server side only).
    pub fn client_pid(&self) -> Option<u32> {
        let mut pid = 0u32;
        // SAFETY: `self.handle` is the open pipe this stream owns; `pid` is a local it writes.
        unsafe { GetNamedPipeClientProcessId(self.handle, &mut pid) }
            .ok()
            .map(|_| pid)
    }

    /// String SID of the client's Windows user, from its end of the pipe (server side
    /// only). Windows allows it only once something was read from the pipe.
    ///
    /// # Errors
    ///
    /// When nothing was read yet, or the client lets nobody tell who it is.
    pub fn client_user_sid(&self) -> windows::core::Result<String> {
        // SAFETY: `self.handle` is the open pipe this stream owns.
        unsafe { ImpersonateNamedPipeClient(self.handle)? };
        let sid = crate::security::impersonated_user_sid();
        // SAFETY: plain call. It has no reason to fail, but the thread must not carry on
        // as the client.
        if let Err(e) = unsafe { RevertToSelf() } {
            panic!("cannot stop impersonating a client: {e}");
        }
        sid
    }

    fn server_session(&self) -> Option<u32> {
        let mut session = 0u32;
        // SAFETY: `self.handle` is the open pipe this stream owns; `session` is a local it
        // writes.
        unsafe { GetNamedPipeServerSessionId(self.handle, &mut session) }
            .ok()
            .map(|_| session)
    }
}

impl Read for PipeStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut read = 0u32;
        let chunk = buf.len().min(u32::MAX as usize);
        // SAFETY: reads at most `chunk` bytes into `buf`, which is that long; synchronous, so
        // nothing writes after the call returns.
        match unsafe { ReadFile(self.handle, Some(&mut buf[..chunk]), Some(&mut read), None) } {
            Ok(()) => Ok(read as usize),
            Err(e) if e.code() == ERROR_BROKEN_PIPE.to_hresult() => Ok(0),
            Err(e) => Err(io::Error::other(e)),
        }
    }
}

impl Write for PipeStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut written = 0u32;
        let chunk = buf.len().min(u32::MAX as usize);
        // SAFETY: writes at most `chunk` bytes from `buf`, which is that long; synchronous.
        unsafe { WriteFile(self.handle, Some(&buf[..chunk]), Some(&mut written), None) }
            .map_err(io::Error::other)?;
        Ok(written as usize)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for PipeStream {
    fn drop(&mut self) {
        // Only closed: each connection has an instance of its own, never reused,
        // so it need not be disconnected, and what the client has not read yet
        // stays readable until it does. (Flushing first would wait, without
        // end, for a client that never reads.)
        // SAFETY: the stream owns the handle and this is its only close.
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl PipeStream {
    /// Ends a read or write on this stream that is still waiting after `after`,
    /// unless the returned guard is dropped first. Drop the guard before the
    /// stream.
    pub fn deadline(&self, after: std::time::Duration) -> Deadline {
        let armed = std::sync::Arc::new((std::sync::Mutex::new(true), std::sync::Condvar::new()));
        let handle = self.handle.0 as usize;
        let timer = armed.clone();
        let _ = std::thread::Builder::new()
            .name("pipe-deadline".into())
            .spawn(move || {
                let (lock, woken) = &*timer;
                let guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let (guard, _) = woken
                    .wait_timeout_while(guard, after, |armed| *armed)
                    .unwrap_or_else(|e| e.into_inner());
                if *guard {
                    // Under the lock: the guard (and so the stream) is still alive.
                    // SAFETY: `handle` is still open: the guard, and so the stream, is alive
                    // while the lock is held.
                    unsafe {
                        let _ = CancelIoEx(HANDLE(handle as *mut _), None);
                    }
                }
            });
        Deadline(armed)
    }
}

/// See [`PipeStream::deadline`]: disarms it when dropped.
pub struct Deadline(std::sync::Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);

impl Drop for Deadline {
    fn drop(&mut self) {
        let (lock, woken) = &*self.0;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = false;
        woken.notify_all();
    }
}

/// The most instances of one pipe name at once: connections being served and
/// the one listening. A client past that waits (`ERROR_PIPE_BUSY`). Each open manager
/// keeps a few, and several Windows users may have one open.
pub const MAX_INSTANCES: u32 = 64;

/// Creates pipe instances with a fixed security descriptor and waits for clients.
///
/// One instance is always listening once the first is made: the next one is made
/// before a connected one is handed out, so the name never goes free for another
/// process to take. Each instance made is checked to be this process's: one made
/// while another process holds the name joins that process's pipe, under its
/// security, and is refused.
pub struct PipeServer {
    name: Vec<u16>,
    descriptor: SecurityDescriptor,
    /// The instance waiting for the next client.
    listening: Option<PipeStream>,
    /// Whether no instance of ours may exist: the next is made only as the
    /// first instance of the name.
    first: bool,
}

impl PipeServer {
    /// Makes the first instance at once: fails if another process holds the name.
    ///
    /// # Errors
    ///
    /// When `sddl` is not valid or the pipe cannot be created, also when another
    /// process holds the name.
    pub fn new(name: &str, sddl: &str) -> windows::core::Result<Self> {
        let mut server = Self {
            name: wide(name),
            descriptor: SecurityDescriptor::from_sddl(sddl)?,
            listening: None,
            first: true,
        };
        server.listening = Some(server.create()?);
        Ok(server)
    }

    /// A new instance, not connected yet.
    fn create(&mut self) -> windows::core::Result<PipeStream> {
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.descriptor.as_ptr(),
            bInheritHandle: false.into(),
        };
        let mut mode = PIPE_ACCESS_DUPLEX;
        if self.first {
            mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
        }
        // SAFETY: `self.name` is a NUL-terminated wide string that outlives the call; the
        // security attributes, if any, live until it returns.
        let handle = unsafe {
            CreateNamedPipeW(
                PCWSTR(self.name.as_ptr()),
                mode,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                MAX_INSTANCES,
                BUFFER_BYTES,
                BUFFER_BYTES,
                0,
                Some(&attributes),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_thread());
        }
        let stream = PipeStream { handle };
        if !crate::security::owned_by_this_process(handle)? {
            // Not connected: dropping it only closes it.
            return Err(windows::core::Error::new(
                ERROR_ACCESS_DENIED.to_hresult(),
                "another process holds this pipe's name",
            ));
        }
        self.first = false;
        Ok(stream)
    }

    /// Blocks until a client connects. The first instance is created with
    /// FILE_FLAG_FIRST_PIPE_INSTANCE, so this fails if another process already
    /// owns the name.
    ///
    /// # Errors
    ///
    /// When the next instance cannot be created or the wait for a client fails.
    pub fn accept(&mut self) -> windows::core::Result<PipeStream> {
        let stream = match self.listening.take() {
            Some(stream) => stream,
            None => self.create()?,
        };
        // SAFETY: `stream.handle` is a pipe this listener made; the call is synchronous (no
        // OVERLAPPED).
        let connected = match unsafe { ConnectNamedPipe(stream.handle, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => Ok(()),
            Err(e) => Err(e),
        };
        match connected {
            Ok(()) => {
                // The next listener before this one is handed out; if none can be
                // made (all instances busy), the next `accept` makes it.
                self.listening = self.create().ok();
                Ok(stream)
            }
            Err(e) => {
                // Make the next one while this one still holds the name.
                self.listening = self.create().ok();
                drop(stream);
                Err(e)
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("the NIM service is not running")]
    NotRunning,
    #[error("this Windows user is not allowed to use the NIM service")]
    AccessDenied,
    #[error("the NIM service is busy")]
    Busy,
    #[error("the pipe is not served from session 0, so it is not the NIM service")]
    Impostor,
    #[error("cannot reach the NIM service: {0}")]
    Other(windows::core::Error),
}

/// Connects to a pipe served by a session-0 process (a service). Identification-level
/// impersonation only, so the server cannot act as the caller.
///
/// # Errors
///
/// `NotRunning` when there is no such pipe, `Busy` when no instance is free within
/// `wait_ms`, `AccessDenied` when the pipe refuses this user, `Impostor` when its
/// server is not a session-0 process, and `Other` for any other failure.
pub fn connect(name: &str, wait_ms: u32) -> Result<PipeStream, ConnectError> {
    let name = wide(name);
    for _ in 0..3 {
        // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
        let opened = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                nim_core::security::PIPE_CLIENT_ACCESS,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(SECURITY_SQOS_PRESENT.0 | SECURITY_IDENTIFICATION.0),
                None,
            )
        };
        match opened {
            Ok(handle) => {
                let stream = PipeStream { handle };
                return match stream.server_session() {
                    Some(0) => Ok(stream),
                    _ => Err(ConnectError::Impostor),
                };
            }
            Err(e) if e.code() == ERROR_PIPE_BUSY.to_hresult() => {
                // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
                if !unsafe { WaitNamedPipeW(PCWSTR(name.as_ptr()), wait_ms) }.as_bool() {
                    return Err(ConnectError::Busy);
                }
            }
            Err(e) if e.code() == ERROR_FILE_NOT_FOUND.to_hresult() => {
                return Err(ConnectError::NotRunning);
            }
            Err(e) if e.code() == ERROR_ACCESS_DENIED.to_hresult() => {
                return Err(ConnectError::AccessDenied);
            }
            Err(e) => return Err(ConnectError::Other(e)),
        }
    }
    Err(ConnectError::Busy)
}

/// Opens and immediately closes a connection, so a server blocked in `accept` returns.
pub fn wake(name: &str) {
    let name = wide(name);
    // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
    let opened = unsafe {
        CreateFileW(
            PCWSTR(name.as_ptr()),
            nim_core::security::PIPE_CLIENT_ACCESS,
            FILE_SHARE_NONE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
    };
    if let Ok(handle) = opened {
        // SAFETY: `handle` was just opened here and is closed once.
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    /// Anyone on this PC, for tests only.
    const OPEN: &str = "D:(A;;GA;;;WD)";

    fn name(test: &str) -> String {
        format!(r"\\.\pipe\nim-test-{test}-{}", std::process::id())
    }

    /// A server accepting on its own thread; its accepted streams come back.
    fn serve(name: &str, count: usize) -> mpsc::Receiver<PipeStream> {
        let mut server = PipeServer::new(name, OPEN).unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for _ in 0..count {
                let _ = tx.send(server.accept().unwrap());
            }
            // Kept listening until the test ends.
            std::thread::sleep(Duration::from_secs(30));
        });
        rx
    }

    #[test]
    fn a_second_server_cannot_take_the_name() {
        let name = name("taken");
        let _first = PipeServer::new(&name, OPEN).unwrap();
        assert!(PipeServer::new(&name, OPEN).is_err());
    }

    #[test]
    fn the_last_reply_survives_the_server_closing() {
        let name = name("last-reply");
        let accepted = serve(&name, 1);
        let mut client = connect_any(&name);
        let mut server = accepted.recv().unwrap();
        server.write_all(b"goodbye").unwrap();
        drop(server);
        // As `Client::connect` does when it is refused; whether it can does not matter.
        let _ = client.write_all(b"hello");
        let mut reply = Vec::new();
        client.read_to_end(&mut reply).unwrap();
        assert_eq!(reply, b"goodbye");
    }

    #[test]
    fn another_client_finds_a_listener_while_one_is_served() {
        let name = name("listener");
        let accepted = serve(&name, 2);
        let _one = connect_any(&name);
        let _served = accepted.recv().unwrap();
        // Without waiting: an instance is already listening.
        let _two = connect_any(&name);
        assert!(accepted.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn the_server_learns_who_the_client_is() {
        let name = name("who");
        let accepted = serve(&name, 1);
        let mut client = connect_any(&name);
        let mut server = accepted.recv().unwrap();
        client.write_all(b"x").unwrap();
        server.read_exact(&mut [0u8; 1]).unwrap();
        let me = crate::security::current_user_sid().unwrap();
        assert_eq!(server.client_user_sid().unwrap(), me);
        let pid = server.client_pid().unwrap();
        assert_eq!(crate::security::process_user_sid(pid).unwrap(), me);
    }

    #[test]
    fn a_deadline_ends_a_read_from_a_silent_client() {
        let name = name("deadline");
        let accepted = serve(&name, 1);
        let _client = connect_any(&name);
        let mut server = accepted.recv().unwrap();
        let started = Instant::now();
        let deadline = server.deadline(Duration::from_millis(200));
        let mut byte = [0u8; 1];
        assert!(server.read(&mut byte).is_err());
        drop(deadline);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_disarmed_deadline_ends_nothing() {
        let name = name("disarmed");
        let accepted = serve(&name, 1);
        let mut client = connect_any(&name);
        let mut server = accepted.recv().unwrap();
        drop(server.deadline(Duration::from_millis(50)));
        std::thread::sleep(Duration::from_millis(200));
        client.write_all(b"x").unwrap();
        let mut byte = [0u8; 1];
        assert_eq!(server.read(&mut byte).unwrap(), 1);
    }

    /// The client end, without the session-0 check (tests run in a user session).
    fn connect_any(name: &str) -> PipeStream {
        let name = wide(name);
        // SAFETY: `name` is a NUL-terminated wide string that outlives the call.
        let handle = unsafe {
            CreateFileW(
                PCWSTR(name.as_ptr()),
                nim_core::security::PIPE_CLIENT_ACCESS,
                FILE_SHARE_NONE,
                None,
                OPEN_EXISTING,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                None,
            )
        }
        .unwrap();
        PipeStream { handle }
    }
}
