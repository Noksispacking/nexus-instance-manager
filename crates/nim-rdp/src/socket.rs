//! The session socket's waits and error handling.
//!
//! The socket is non-blocking for the whole session, and the loop waits on it with
//! `WSAPoll` instead of a receive timeout. Windows says a socket whose send or
//! receive timed out is in an undefined state. A 10 ms receive timeout timed out
//! about a hundred times a second per instance, and now and then a read failed
//! with ERROR_IO_PENDING (os error 997), which ended the connection. A reconnect
//! closes Roblox in every session, so the session must not end on that.
//!
//! An error that only means "try again" is retried in place. One that means the
//! connection is gone (end of stream, reset, aborted, a TLS failure) ends it, and
//! so does a run of odd errors with no normal I/O in between.

use std::cell::{Cell, RefCell};
use std::io;
use std::net::TcpStream;
use std::time::Duration;

use tracing::warn;

/// Windows' ERROR_IO_PENDING (WSA_IO_PENDING): the call was left in progress.
const IO_PENDING: i32 = 997;
/// WSAENOBUFS: Winsock was briefly out of buffer space.
const NO_BUFFERS: i32 = 10055;
/// Odd errors in a row, with no normal read or write between them, after which
/// the connection counts as broken. The loop checks the socket at least every
/// 10 ms, so this is half a second or more of nothing but errors.
const ODD_ERRORS_AT_MOST: u32 = 50;

/// What to wait for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ready {
    Read,
    Write,
}

/// How an I/O error is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Nothing to read, or no room to write, yet: wait and try again.
    NotYet,
    /// An error Windows should not return here but that does not mean the
    /// connection is gone: try again, up to a point.
    Odd,
    /// The connection is gone.
    Fatal,
}

pub(crate) fn kind(error: &io::Error) -> Kind {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted => Kind::NotYet,
        _ => match error.raw_os_error() {
            Some(IO_PENDING | NO_BUFFERS) => Kind::Odd,
            _ => Kind::Fatal,
        },
    }
}

thread_local! {
    /// Odd errors since the last normal read or write, on this connection's
    /// thread (each instance's connection has a thread of its own).
    static ODD_IN_A_ROW: Cell<u32> = const { Cell::new(0) };
    /// The account the connection on this thread signs in as, for the log.
    static ACCOUNT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// Starts counting afresh, for a new connection signed in as `account`.
pub(crate) fn reset(account: &str) {
    ODD_IN_A_ROW.with(|c| c.set(0));
    ACCOUNT.with(|a| account.clone_into(&mut a.borrow_mut()));
}

/// A read or write went through normally.
pub(crate) fn went_through() {
    ODD_IN_A_ROW.with(|c| c.set(0));
}

/// Decides what a failed read or write (`doing`, such as "reading") means:
/// `Ok` to carry on and try again later, `Err` with the reason the connection
/// ended.
pub(crate) fn check(error: &io::Error, doing: &str) -> Result<(), String> {
    match kind(error) {
        Kind::NotYet => {
            went_through();
            Ok(())
        }
        Kind::Odd => {
            let in_a_row = ODD_IN_A_ROW.with(|c| {
                let n = c.get().saturating_add(1);
                c.set(n);
                n
            });
            if in_a_row > ODD_ERRORS_AT_MOST {
                return Err(format!(
                    "connection lost while {doing}: {error} ({in_a_row} times in a row)"
                ));
            }
            ACCOUNT.with(|account| {
                warn!(
                    account = account.borrow().as_str(),
                    doing, in_a_row, "connection kept after a socket error, trying again: {error}"
                );
            });
            Ok(())
        }
        Kind::Fatal => Err(lost(doing, error)),
    }
}

/// The reason a connection ended, naming what it was doing.
pub(crate) fn lost(doing: &str, error: &io::Error) -> String {
    format!("connection lost while {doing}: {error}")
}

/// Waits up to `timeout` for the socket to be readable or writable. True when it
/// is, or when an error or hang-up is waiting, which the next read or write
/// reports.
pub(crate) fn wait(socket: &TcpStream, ready: Ready, timeout: Duration) -> io::Result<bool> {
    // Rounded up: a wait shorter than a millisecond is not a busy loop.
    let millis = timeout.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32;
    poll(socket, ready, millis)
}

#[allow(unsafe_code)]
fn poll(socket: &TcpStream, ready: Ready, millis: i32) -> io::Result<bool> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        POLLRDNORM, POLLWRNORM, SOCKET, WSAPOLL_EVENT_FLAGS, WSAPOLLFD, WSAPoll,
    };
    let mut fd = WSAPOLLFD {
        fd: SOCKET(socket.as_raw_socket() as usize),
        events: match ready {
            Ready::Read => POLLRDNORM,
            Ready::Write => POLLWRNORM,
        },
        revents: WSAPOLL_EVENT_FLAGS(0),
    };
    // SAFETY: one valid WSAPOLLFD that outlives the call, for a socket that
    // `socket` keeps open.
    let n = unsafe { WSAPoll(&mut fd, 1, millis) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    // Any event counts, including POLLERR and POLLHUP: the read or write that
    // follows reports them.
    Ok(n > 0 && fd.revents.0 != 0)
}

/// Ends any read or write on `socket` that is waiting now, on any thread (it
/// fails), and shuts the connection: for giving up on a connection that is
/// still being set up. `socket` may be a copy of the one in use.
pub(crate) fn abandon(socket: &TcpStream) {
    cancel_waiting(socket);
    let _ = socket.shutdown(std::net::Shutdown::Both);
}

#[allow(unsafe_code)]
fn cancel_waiting(socket: &TcpStream) {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::IO::CancelIoEx;
    // SAFETY: the handle is the socket's, which `socket` keeps open; all of
    // this process's waiting I/O on it is cancelled, which its callers see
    // as a failed read or write.
    unsafe {
        let _ = CancelIoEx(HANDLE(socket.as_raw_socket() as usize as *mut _), None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_nonblocking(true).unwrap();
        (client, server)
    }

    #[test]
    fn sorts_errors() {
        assert_eq!(kind(&io::ErrorKind::WouldBlock.into()), Kind::NotYet);
        assert_eq!(kind(&io::ErrorKind::Interrupted.into()), Kind::NotYet);
        assert_eq!(kind(&io::Error::from_raw_os_error(997)), Kind::Odd);
        assert_eq!(kind(&io::Error::from_raw_os_error(10055)), Kind::Odd);
        // Reset, aborted, and timed out (with no timeout set, a dead peer).
        assert_eq!(kind(&io::Error::from_raw_os_error(10054)), Kind::Fatal);
        assert_eq!(kind(&io::Error::from_raw_os_error(10053)), Kind::Fatal);
        assert_eq!(kind(&io::Error::from_raw_os_error(10060)), Kind::Fatal);
        assert_eq!(kind(&io::ErrorKind::UnexpectedEof.into()), Kind::Fatal);
    }

    #[test]
    fn odd_errors_are_retried_until_too_many_in_a_row() {
        reset("test");
        let pending = io::Error::from_raw_os_error(997);
        for _ in 0..ODD_ERRORS_AT_MOST {
            assert!(check(&pending, "reading").is_ok());
        }
        let ended = check(&pending, "reading").unwrap_err();
        assert!(ended.contains("while reading"), "{ended}");
        // Normal I/O in between starts the count again.
        reset("test");
        for _ in 0..ODD_ERRORS_AT_MOST * 3 {
            assert!(check(&pending, "reading").is_ok());
            assert!(check(&io::ErrorKind::WouldBlock.into(), "reading").is_ok());
        }
    }

    #[test]
    fn fatal_errors_name_what_was_being_done() {
        let ended = check(&io::Error::from_raw_os_error(10054), "writing").unwrap_err();
        assert!(
            ended.starts_with("connection lost while writing: "),
            "{ended}"
        );
    }

    #[test]
    fn waits_for_data_without_a_receive_timeout() {
        let (client, mut server) = pair();
        let started = Instant::now();
        assert!(!wait(&client, Ready::Read, Duration::from_millis(20)).unwrap());
        assert!(started.elapsed() >= Duration::from_millis(15));
        let mut buf = [0u8; 8];
        assert_eq!(kind(&(&client).read(&mut buf).unwrap_err()), Kind::NotYet);
        server.write_all(b"hi").unwrap();
        assert!(wait(&client, Ready::Read, Duration::from_secs(5)).unwrap());
        assert_eq!((&client).read(&mut buf).unwrap(), 2);
        assert!(wait(&client, Ready::Write, Duration::ZERO).unwrap());
    }

    #[test]
    fn a_closed_peer_wakes_the_wait() {
        let (client, server) = pair();
        drop(server);
        assert!(wait(&client, Ready::Read, Duration::from_secs(5)).unwrap());
        let mut buf = [0u8; 8];
        // End of stream (or a reset): the read reports it.
        match (&client).read(&mut buf) {
            Ok(0) => {}
            Ok(n) => panic!("read {n} bytes from a closed peer"),
            Err(e) => assert_eq!(kind(&e), Kind::Fatal),
        }
    }
}
