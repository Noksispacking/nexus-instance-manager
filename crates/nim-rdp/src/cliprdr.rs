//! The RDP clipboard channel (MS-RDPECLIP), carrying text, and files and
//! folders, between the session and a `SharedClipboard`.
//!
//! IronRDP's channel calls the backend while it processes what the server sent,
//! where nothing can be sent back; the backend leaves what to do in `Todo`, and
//! the connection's loop does it with `Clipboard::run`.

use std::collections::{HashMap, VecDeque};
use std::os::windows::fs::FileExt;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ironrdp_cliprdr::backend::CliprdrBackend;
use ironrdp_cliprdr::pdu::{
    ClipboardFileAttributes, ClipboardFormat, ClipboardFormatId, ClipboardFormatName,
    ClipboardGeneralCapabilityFlags, FileContentsFlags, FileContentsRequest, FileContentsResponse,
    FileDescriptor, FormatDataRequest, FormatDataResponse, LockDataId, OwnedFormatDataResponse,
};
use ironrdp_cliprdr::{CliprdrClient, CliprdrSvcMessages};
use ironrdp_session::ActiveStage;
use nim_core::clipboard::{CopiedFile, MAX_IMAGE_BYTES};
use nim_core::protocol::MAX_CLIPBOARD_CHARS;
use tracing::{debug, info, warn};

use crate::clipboard::{FETCH_WAIT, LocalFile, Offer, SharedClipboard};

/// How often the channel's timers run (`CliprdrClient::drive_timeouts`).
const TIMERS_EVERY: Duration = Duration::from_secs(5);
/// How long after the channel was last used the connection reads the server at
/// once (`Clipboard::busy`), so a paste is not left waiting in the socket while
/// the screen is paced.
const BUSY_FOR: Duration = Duration::from_secs(3);
/// Most bytes of a file sent to the session at once.
const MAX_SERVED_CHUNK: u32 = 1024 * 1024;

#[derive(Debug)]
enum Todo {
    /// Tell the session what the PC offers (the first time, as the channel's start).
    Offer,
    /// The session pastes: send it the offered text in this format.
    Serve(ClipboardFormatId),
    /// The session copied text: fetch it.
    Fetch,
    /// The session copied files: fetch their list (in this format).
    FetchFiles(ClipboardFormatId),
    /// The session copied a picture: fetch it (in this format).
    FetchImage(ClipboardFormatId),
    /// The session pastes files: send it part of one.
    Contents(FileContentsRequest),
}

#[derive(Debug, Default)]
struct Shared {
    todo: Vec<Todo>,
    /// When the channel was last used, either way.
    used: Option<Instant>,
    /// Parts of the session's files asked for, by stream.
    streams: HashMap<u32, Stream>,
    /// What each unanswered request for the session's copy asked for, oldest
    /// first: the server answers them in order.
    asked: VecDeque<Asked>,
}

/// A part of one of the session's files, asked for.
#[derive(Debug)]
struct Stream {
    /// Who waits for it.
    reply: Sender<Result<Vec<u8>, String>>,
    /// The most bytes asked for: more is not passed on.
    length: u32,
    /// When it was asked for: after `FETCH_WAIT` its reader has given up, and
    /// it is forgotten.
    asked_at: Instant,
}

/// What a request for the session's copy asked for.
#[derive(Debug, Clone, Copy)]
enum Asked {
    Text,
    Files,
    Image(ClipboardFormatId),
}

#[derive(Debug)]
struct Backend {
    shared: Arc<Mutex<Shared>>,
    clipboard: Arc<SharedClipboardRef>,
    /// For the log.
    account: String,
}

/// `SharedClipboard` behind a `Debug` the backend trait needs.
struct SharedClipboardRef(Arc<SharedClipboard>);

impl std::fmt::Debug for SharedClipboardRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SharedClipboard")
    }
}

impl Backend {
    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn push(&self, todo: Todo) {
        if matches!(todo, Todo::Contents(_)) {
            debug!(
                account = self.account.as_str(),
                ?todo,
                "clipboard: the server asks"
            );
        } else {
            info!(
                account = self.account.as_str(),
                ?todo,
                "clipboard: the server asks"
            );
        }
        let mut shared = self.shared();
        shared.todo.push(todo);
        shared.used = Some(Instant::now());
    }
}

ironrdp_core::impl_as_any!(Backend);

impl CliprdrBackend for Backend {
    fn temporary_directory(&self) -> &str {
        // Files go by stream (FILECLIP_NO_FILE_PATHS); the channel still names one.
        "C:\\Windows\\Temp"
    }

    fn client_capabilities(&self) -> ClipboardGeneralCapabilityFlags {
        ClipboardGeneralCapabilityFlags::USE_LONG_FORMAT_NAMES
            | ClipboardGeneralCapabilityFlags::STREAM_FILECLIP_ENABLED
            | ClipboardGeneralCapabilityFlags::FILECLIP_NO_FILE_PATHS
            | ClipboardGeneralCapabilityFlags::HUGE_FILE_SUPPORT_ENABLED
    }

    fn on_ready(&mut self) {
        debug!("clipboard channel ready");
    }

    fn on_request_format_list(&mut self) {
        self.push(Todo::Offer);
    }

    fn on_process_negotiated_capabilities(&mut self, _: ClipboardGeneralCapabilityFlags) {}

    fn on_remote_copy(&mut self, available_formats: &[ClipboardFormat]) {
        // Parts of the session's last copy still awaited are not coming: the
        // file list they were from is gone. (Their readers time out by
        // themselves; late answers for them are dropped.)
        self.shared().streams.clear();
        let files = available_formats.iter().find(|f| {
            f.name
                .as_ref()
                .is_some_and(|n| n.value() == ClipboardFormatName::FILE_LIST.value())
        });
        if let Some(files) = files {
            self.push(Todo::FetchFiles(files.id()));
        } else if available_formats
            .iter()
            .any(|f| f.id() == ClipboardFormatId::CF_UNICODETEXT)
        {
            self.push(Todo::Fetch);
        } else if let Some(image) = [ClipboardFormatId::CF_DIB, ClipboardFormatId::CF_DIBV5]
            .into_iter()
            .find(|id| available_formats.iter().any(|f| f.id() == *id))
        {
            self.push(Todo::FetchImage(image));
        } else {
            self.clipboard.0.session_took_over();
        }
    }

    fn on_format_data_request(&mut self, request: FormatDataRequest) {
        self.push(Todo::Serve(request.format));
    }

    fn on_format_data_response(&mut self, response: FormatDataResponse<'_>) {
        let asked = self.shared().asked.pop_front();
        if response.is_error() {
            return;
        }
        info!(
            account = self.account.as_str(),
            bytes = response.data().len(),
            ?asked,
            "clipboard: the session's copy arrived"
        );
        if let Some(Asked::Image(format)) = asked {
            let data = response.data();
            // At least a BITMAPINFOHEADER.
            if data.len() < 40 {
                warn!("the session's copied picture is too short to be one");
                self.clipboard.0.session_took_over();
            } else if data.len() as u64 > MAX_IMAGE_BYTES {
                warn!(
                    bytes = data.len(),
                    "the session's copied picture is too large to share"
                );
                self.clipboard.0.session_took_over();
            } else {
                self.clipboard
                    .0
                    .session_copied_image(format.value(), data.to_vec());
            }
            return;
        }
        // Decoded only as far as is shared, however much the session sent.
        let text = session_text(response.data(), MAX_CLIPBOARD_CHARS);
        self.clipboard.0.session_copied(text);
    }

    fn on_remote_file_list(&mut self, files: &[FileDescriptor], _clip_data_id: Option<u32>) {
        let files: Vec<CopiedFile> = files
            .iter()
            .map(|f| CopiedFile {
                path: match &f.relative_path {
                    Some(dir) if !dir.is_empty() => format!("{dir}\\{}", f.name),
                    _ => f.name.clone(),
                },
                dir: f
                    .attributes
                    .is_some_and(|a| a.contains(ClipboardFileAttributes::DIRECTORY)),
                size: f.file_size,
            })
            .collect();
        info!(
            account = self.account.as_str(),
            files = files.len(),
            "clipboard: the session copied files"
        );
        {
            let mut shared = self.shared();
            shared.used = Some(Instant::now());
            if matches!(shared.asked.front(), Some(Asked::Files)) {
                shared.asked.pop_front();
            }
        }
        self.clipboard.0.session_copied_files(files);
    }

    fn on_file_contents_request(&mut self, request: FileContentsRequest) {
        self.push(Todo::Contents(request));
    }

    fn on_file_contents_response(&mut self, response: FileContentsResponse<'_>) {
        let mut shared = self.shared();
        shared.used = Some(Instant::now());
        if let Some(stream) = shared.streams.remove(&response.stream_id()) {
            let _ = stream.reply.send(if response.is_error() {
                Err("the instance could not read the file".into())
            } else {
                // The session's answer: never more than was asked for.
                let data = response.data();
                Ok(data[..data.len().min(stream.length as usize)].to_vec())
            });
        }
    }

    fn on_lock(&mut self, _: LockDataId) {}

    fn on_unlock(&mut self, _: LockDataId) {}
}

/// The connection's side of the channel.
pub(crate) struct Clipboard {
    shared: Arc<Mutex<Shared>>,
    clipboard: Arc<SharedClipboard>,
    /// The files last offered to the session, which its requests are about.
    serving: Option<Arc<Vec<LocalFile>>>,
    next_stream: u32,
    timers_at: Instant,
    account: String,
}

impl Clipboard {
    /// The channel to add to the connector, and what drives it once connected.
    pub(crate) fn new(clipboard: Arc<SharedClipboard>, account: &str) -> (CliprdrClient, Self) {
        let shared = Arc::new(Mutex::new(Shared::default()));
        // Offered before this connection is not news to the new session.
        clipboard.take_offer_change();
        let backend = Backend {
            shared: shared.clone(),
            clipboard: Arc::new(SharedClipboardRef(clipboard.clone())),
            account: account.to_owned(),
        };
        (
            CliprdrClient::new(Box::new(backend)),
            Self {
                shared,
                clipboard,
                serving: None,
                next_stream: 1,
                timers_at: Instant::now() + TIMERS_EVERY,
                account: account.to_owned(),
            },
        )
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn asked(&self, asked: Asked) {
        self.shared().asked.push_back(asked);
    }

    /// Whether the channel was used lately: the server is likely to answer soon.
    pub(crate) fn busy(&self) -> bool {
        let mut shared = self.shared();
        // A part the session never answered no longer counts (it would keep
        // the connection unpaced until it ends).
        shared
            .streams
            .retain(|_, stream| stream.asked_at.elapsed() < FETCH_WAIT);
        !shared.streams.is_empty() || shared.used.is_some_and(|at| at.elapsed() < BUSY_FOR)
    }

    /// Does what the channel asked for and what the PC offered since last time:
    /// frames to send to the server.
    pub(crate) fn run(&mut self, stage: &mut ActiveStage) -> Result<Vec<Vec<u8>>, String> {
        let mut todo = std::mem::take(&mut self.shared().todo);
        let fetches = self.clipboard.take_fetches();
        let Some(channel) = stage.get_svc_processor_mut::<CliprdrClient>() else {
            for fetch in fetches {
                let _ = fetch
                    .reply
                    .send(Err("the instance is not connected".into()));
            }
            return Ok(Vec::new());
        };
        // A new offer waits for the channel to be ready; the first one starts it.
        if channel.is_ready() && self.clipboard.take_offer_change() {
            todo.push(Todo::Offer);
        }
        let timers = Instant::now() >= self.timers_at;
        if todo.is_empty() && fetches.is_empty() && !timers {
            return Ok(Vec::new());
        }
        let quiet = todo.iter().all(|t| matches!(t, Todo::Contents(_)));
        if !todo.is_empty() && !quiet {
            info!(
                account = self.account.as_str(),
                ?todo,
                "clipboard: answering"
            );
        }
        if !todo.is_empty() || !fetches.is_empty() {
            self.shared.lock().unwrap_or_else(|e| e.into_inner()).used = Some(Instant::now());
        }
        let mut batches: Vec<CliprdrSvcMessages<ironrdp_cliprdr::Client>> = Vec::new();
        let failed = |e: ironrdp_pdu::PduError| format!("clipboard channel: {e}");
        for todo in todo {
            let messages = match todo {
                Todo::Offer => match self.clipboard.offered() {
                    Some(Offer::Files(files)) if channel.is_ready() => {
                        let descriptors = files.iter().map(descriptor).collect();
                        self.serving = Some(files);
                        match channel.initiate_file_copy(descriptors) {
                            Ok(messages) => messages,
                            Err(e) => {
                                warn!(
                                    account = self.account.as_str(),
                                    "the session cannot take files: {e}"
                                );
                                self.serving = None;
                                continue;
                            }
                        }
                    }
                    offer => {
                        if matches!(offer, Some(Offer::Files(_))) {
                            // Files only once the channel is up: this starts it.
                            self.clipboard.offer_again();
                        }
                        self.serving = None;
                        let formats: Vec<ClipboardFormat> = match offer {
                            Some(Offer::Text(_)) => {
                                vec![ClipboardFormat::new(ClipboardFormatId::CF_UNICODETEXT)]
                            }
                            _ => Vec::new(),
                        };
                        channel.initiate_copy(&formats).map_err(failed)?
                    }
                },
                Todo::Serve(format) => {
                    let response = match self.clipboard.offered() {
                        Some(Offer::Text(text)) if format == ClipboardFormatId::CF_UNICODETEXT => {
                            OwnedFormatDataResponse::new_unicode_string(&text)
                        }
                        _ => OwnedFormatDataResponse::new_error(),
                    };
                    channel.submit_format_data(response).map_err(failed)?
                }
                // Noted before asking: a request the channel refuses is answered
                // (as failed) while it is made.
                Todo::Fetch => {
                    self.asked(Asked::Text);
                    channel
                        .initiate_paste(ClipboardFormatId::CF_UNICODETEXT)
                        .map_err(failed)?
                }
                Todo::FetchFiles(format) => {
                    self.asked(Asked::Files);
                    channel.initiate_paste(format).map_err(failed)?
                }
                Todo::FetchImage(format) => {
                    self.asked(Asked::Image(format));
                    channel.initiate_paste(format).map_err(failed)?
                }
                Todo::Contents(request) => {
                    let response = contents(self.serving.as_deref(), &request);
                    channel.submit_file_contents(response).map_err(failed)?
                }
            };
            batches.push(messages);
        }
        for fetch in fetches {
            let stream_id = self.next_stream;
            self.next_stream = self.next_stream.wrapping_add(1).max(1);
            let request = FileContentsRequest {
                stream_id,
                index: fetch.index as i32,
                flags: FileContentsFlags::RANGE,
                position: fetch.offset,
                requested_size: fetch.length,
                data_id: None,
            };
            self.shared
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .streams
                .insert(
                    stream_id,
                    Stream {
                        reply: fetch.reply,
                        length: fetch.length,
                        asked_at: Instant::now(),
                    },
                );
            match channel.request_file_contents(request) {
                Ok(messages) => batches.push(messages),
                Err(e) => {
                    // The backend was told (a failed response) and answered it.
                    debug!(
                        account = self.account.as_str(),
                        "file part not asked for: {e}"
                    );
                }
            }
        }
        if timers {
            self.timers_at = Instant::now() + TIMERS_EVERY;
            batches.push(channel.drive_timeouts().map_err(failed)?);
        }
        batches
            .into_iter()
            .map(|messages| {
                stage
                    .process_svc_processor_messages(messages)
                    .map_err(|e| format!("clipboard channel: {}", e.report()))
            })
            .collect()
    }
}

/// How the session sees an offered file or folder.
fn descriptor(file: &LocalFile) -> FileDescriptor {
    let (dir, name) = match file.path.rsplit_once('\\') {
        Some((dir, name)) => (Some(dir), name),
        None => (None, file.path.as_str()),
    };
    let mut descriptor = FileDescriptor::new(name).with_attributes(if file.dir {
        ClipboardFileAttributes::DIRECTORY
    } else {
        ClipboardFileAttributes::ARCHIVE
    });
    if !file.dir {
        descriptor = descriptor.with_file_size(file.size);
    }
    if let Some(modified) = file.modified {
        descriptor = descriptor.with_last_write_time(modified);
    }
    if let Some(dir) = dir {
        descriptor = descriptor.with_relative_path(dir);
    }
    descriptor
}

/// The session's CF_UNICODETEXT `data` (UTF-16, little-endian), up to its end
/// mark and at most `max_chars` characters; only that much is decoded.
fn session_text(data: &[u8], max_chars: usize) -> String {
    let units = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair));
    char::decode_utf16(units)
        .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER))
        .take_while(|&c| c != '\0')
        .take(max_chars)
        .collect()
}

/// The answer to the session's request for part of an offered file.
fn contents(
    serving: Option<&Vec<LocalFile>>,
    request: &FileContentsRequest,
) -> FileContentsResponse<'static> {
    let stream_id = request.stream_id;
    let Some(file) = serving
        .and_then(|files| files.get(usize::try_from(request.index).ok()?))
        .and_then(|f| f.file.as_ref())
    else {
        return FileContentsResponse::new_error(stream_id);
    };
    if request.flags.contains(FileContentsFlags::SIZE) {
        return match file.metadata() {
            Ok(metadata) => FileContentsResponse::new_size_response(stream_id, metadata.len()),
            Err(_) => FileContentsResponse::new_error(stream_id),
        };
    }
    let mut data = vec![0u8; request.requested_size.min(MAX_SERVED_CHUNK) as usize];
    let mut filled = 0;
    while filled < data.len() {
        let Some(at) = request.position.checked_add(filled as u64) else {
            return FileContentsResponse::new_error(stream_id);
        };
        match file.seek_read(&mut data[filled..], at) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return FileContentsResponse::new_error(stream_id),
        }
    }
    data.truncate(filled);
    FileContentsResponse::new_data_response(stream_id, data)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16(text: &str) -> Vec<u8> {
        text.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    #[test]
    fn an_unanswered_file_part_stops_counting_as_busy() {
        let (_channel, clipboard) = Clipboard::new(Arc::new(SharedClipboard::default()), "a");
        let (reply, _waiting) = std::sync::mpsc::channel();
        let long_ago = Instant::now()
            .checked_sub(FETCH_WAIT + Duration::from_secs(1))
            .expect("the clock goes back that far");
        clipboard.shared().streams.insert(
            7,
            Stream {
                reply,
                length: 16,
                asked_at: long_ago,
            },
        );
        assert!(!clipboard.busy(), "a part asked for long ago");
        assert!(clipboard.shared().streams.is_empty(), "and it is forgotten");
        let (reply, _waiting) = std::sync::mpsc::channel();
        clipboard.shared().streams.insert(
            8,
            Stream {
                reply,
                length: 16,
                asked_at: Instant::now(),
            },
        );
        assert!(clipboard.busy(), "a part just asked for");
    }

    #[test]
    fn session_text_stops_at_its_end_mark_and_the_limit() {
        assert_eq!(session_text(&utf16("hello\0junk"), 100), "hello");
        assert_eq!(session_text(&utf16("h\u{1F600}llo"), 100), "h\u{1F600}llo");
        assert_eq!(session_text(&utf16(&"x".repeat(1000)), 10), "x".repeat(10));
        // An odd trailing byte and a lone surrogate do not stop it.
        let mut data = utf16("ab");
        data.extend_from_slice(&0xD800u16.to_le_bytes());
        data.extend_from_slice(&utf16("c"));
        data.push(0x41);
        assert_eq!(session_text(&data, 100), "ab\u{FFFD}c");
    }
}
