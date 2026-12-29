//! Sends keyboard and mouse to the service on a background thread, over one pipe
//! connection kept open, so the window never waits for it.
//!
//! The same thread shares the clipboard with the open instance: it offers the
//! PC's clipboard (text, or files and folders) before the keys that paste it,
//! and, while the instance is open, puts whatever its session copies (text,
//! files and folders, or a picture) on the PC's clipboard: any change to the
//! session's clipboard, not only a Ctrl+C sent from here.

use std::collections::HashMap;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use nim_core::input::InputEvent;

enum Message {
    Input(String, Vec<InputEvent>),
    /// Offer whatever the PC's clipboard holds, unless the instance has it.
    Offer(String),
    /// Watch this instance's copies (the open one), or none.
    Watch(Option<String>),
}

/// Per instance: whether its session holds the pointer in place, as the service
/// said when it last took input for it.
type PointerHeld = Arc<Mutex<HashMap<String, bool>>>;

pub struct InputSender {
    tx: Sender<Message>,
    watching: Option<String>,
    pointer_held: PointerHeld,
}

impl InputSender {
    pub fn start() -> Self {
        let (tx, rx) = mpsc::channel();
        let pointer_held = PointerHeld::default();
        let held = pointer_held.clone();
        let _ = thread::Builder::new()
            .name("input".into())
            .spawn(move || imp::run(&rx, &held));
        Self {
            tx,
            watching: None,
            pointer_held,
        }
    }

    /// Whether `instance`'s session holds its pointer in place (a game's camera),
    /// as of the last input sent to it.
    pub fn pointer_held(&self, instance: &str) -> bool {
        self.pointer_held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(instance)
            .copied()
            .unwrap_or(false)
    }

    pub fn send(&self, instance: &str, events: Vec<InputEvent>) {
        if !events.is_empty() {
            let _ = self.tx.send(Message::Input(instance.to_owned(), events));
        }
    }

    /// Lets `instance` paste what is on the PC's clipboard, before any keys sent
    /// after this.
    pub fn offer_clipboard(&self, instance: &str) {
        let _ = self.tx.send(Message::Offer(instance.to_owned()));
    }

    /// Copies made in `instance` (the open one) go to the PC's clipboard.
    pub fn watch_clipboard(&mut self, instance: Option<&str>) {
        if self.watching.as_deref() != instance {
            self.watching = instance.map(str::to_owned);
            let _ = self.tx.send(Message::Watch(self.watching.clone()));
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::mpsc::{Receiver, RecvTimeoutError};
    use std::time::{Duration, Instant};

    use nim_core::clipboard::cut_text;
    use nim_core::input::{InputEvent, MAX_INPUT_BATCH};
    use nim_core::protocol::{Request, Response};
    use nim_win::client::{Client, ClientError};

    use super::{Message, PointerHeld};
    use crate::clipfiles::{self, Downloads, Known};

    /// How often the open instance is asked whether it copied something.
    const COPIES_EVERY: Duration = Duration::from_millis(150);

    /// The open instance, and how many copies it had made when last asked
    /// (`None`: not asked yet, so what it copied before is left alone).
    struct Watch {
        name: String,
        copies: Option<u64>,
    }

    #[derive(Default)]
    struct Connection {
        client: Option<Client>,
        /// Instances whose input was cut off by a lost connection, key-ups
        /// perhaps among it: released first once the service is reached again.
        release: std::collections::HashSet<String>,
    }

    impl Connection {
        /// `request`'s reply; `None` if the service could not be reached or
        /// refused it.
        fn call(&mut self, request: &Request, what: &str) -> Option<Response> {
            if self.client.is_none() {
                self.client = Client::connect("nim-app input").ok();
            }
            let connected = self.client.as_mut()?;
            match connected.call(request) {
                Ok(response) => Some(response),
                // The instance stopped meanwhile, say; the connection is fine.
                Err(ClientError::Refused(message)) => {
                    tracing::debug!("{what} refused: {message}");
                    None
                }
                Err(e) => {
                    tracing::warn!("input connection lost: {e}");
                    self.client = None;
                    None
                }
            }
        }
    }

    pub fn run(rx: &Receiver<Message>, pointer_held: &PointerHeld) {
        let mut connection = Connection::default();
        let mut watch: Option<Watch> = None;
        let known = Known::default();
        let downloads = Downloads::default();
        let mut ask_at = Instant::now();
        loop {
            let first = if watch.is_some() {
                match rx.recv_timeout(ask_at.saturating_duration_since(Instant::now())) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(message) => Some(message),
                    Err(_) => return,
                }
            };
            // Whatever else is waiting goes in the same requests, still in order.
            let mut batch: Vec<Message> = first.into_iter().collect();
            for message in rx.try_iter() {
                match (batch.last_mut(), message) {
                    (Some(Message::Input(last, queued)), Message::Input(instance, events))
                        if *last == instance =>
                    {
                        queued.extend(events);
                    }
                    (_, message) => batch.push(message),
                }
            }
            for message in batch {
                match message {
                    Message::Input(instance, events) => {
                        send_input(&mut connection, pointer_held, instance, &events);
                    }
                    Message::Offer(instance) => {
                        offer(&mut connection, &known, instance);
                    }
                    Message::Watch(name) => {
                        watch = name.map(|name| Watch { name, copies: None });
                        ask_at = Instant::now();
                    }
                }
            }
            if let Some(watch) = &mut watch
                && Instant::now() >= ask_at
            {
                ask_at = Instant::now() + COPIES_EVERY;
                let request = Request::SessionClipboard {
                    name: watch.name.clone(),
                };
                if let Some(Response::SessionClipboard {
                    copies,
                    text,
                    files,
                    image,
                }) = connection.call(&request, "clipboard")
                {
                    if watch.copies.is_some_and(|seen| seen != copies) {
                        if !files.is_empty() {
                            downloads.start(&watch.name, copies, files, known.clone());
                        } else if let Some(text) = text {
                            downloads.cancel();
                            write_clipboard(text);
                            known.set(&watch.name);
                        } else if let Some(image) = image {
                            downloads.start_image(&watch.name, copies, image, known.clone());
                        }
                    }
                    watch.copies = Some(copies);
                }
            }
        }
    }

    /// Offers `instance` the PC's clipboard: files and folders, or text.
    fn offer(connection: &mut Connection, known: &Known, instance: String) {
        if known.has(&instance) {
            return;
        }
        if let Some(paths) = clipfiles::on_clipboard() {
            let (files, open) = clipfiles::collect(&paths);
            if files.is_empty() {
                return;
            }
            let count = files.len();
            let request = Request::OfferFiles {
                name: instance.clone(),
                files,
            };
            if connection.call(&request, "clipboard files").is_some() {
                tracing::info!(instance = instance.as_str(), files = count, "files offered");
                known.set(&instance);
            }
            // The service took its copies of the files while answering.
            drop(open);
            return;
        }
        let Some(text) = read_clipboard() else {
            return;
        };
        let request = Request::OfferClipboard {
            name: instance.clone(),
            text: cut_text(text),
        };
        if connection.call(&request, "clipboard").is_some() {
            known.set(&instance);
        }
    }

    fn send_input(
        connection: &mut Connection,
        pointer_held: &PointerHeld,
        instance: String,
        events: &[InputEvent],
    ) {
        let _span = tracing::trace_span!("send input", events = events.len()).entered();
        if connection.release.contains(&instance) {
            let release = Request::Input {
                name: instance.clone(),
                events: vec![InputEvent::ReleaseAll],
            };
            if connection.call(&release, "input").is_none() && connection.client.is_none() {
                // Still not reachable: these are lost too, and released later.
                return;
            }
            connection.release.remove(&instance);
        }
        for chunk in events.chunks(MAX_INPUT_BATCH) {
            let request = Request::Input {
                name: instance.clone(),
                events: chunk.to_vec(),
            };
            match connection.call(&request, "input") {
                Some(Response::InputQueued { pointer_held: held }) => {
                    pointer_held
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(instance.clone(), held);
                }
                Some(_) => {}
                None if connection.client.is_none() => {
                    // The rest of the batch is dropped: a key-up in it would
                    // leave a key held in the session.
                    connection.release.insert(instance);
                    break;
                }
                None => {}
            }
        }
    }

    fn read_clipboard() -> Option<String> {
        arboard::Clipboard::new()
            .and_then(|mut c| c.get_text())
            .ok()
            .filter(|t| !t.is_empty())
    }

    fn write_clipboard(text: String) {
        if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text)) {
            tracing::warn!("cannot put the instance's copy on the clipboard: {e}");
        }
    }
}

#[cfg(not(windows))]
mod imp {
    use std::sync::mpsc::Receiver;

    use super::{Message, PointerHeld};

    pub fn run(rx: &Receiver<Message>, _: &PointerHeld) {
        while rx.recv().is_ok() {}
    }
}
