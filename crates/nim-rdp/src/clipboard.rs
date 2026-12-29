//! The clipboard an instance's session shares with the manager's PC: text, and
//! files and folders.

use std::fs::File;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use nim_core::clipboard::{CopiedFile, CopiedImage, cut_text};
#[cfg(test)]
use nim_core::protocol::MAX_CLIPBOARD_CHARS;

/// A file or folder offered to the session.
#[derive(Debug)]
pub struct LocalFile {
    /// Relative to the folder it was copied from, parts separated by `\`.
    pub path: String,
    pub dir: bool,
    pub size: u64,
    /// Last written, as a Windows FILETIME.
    pub modified: Option<u64>,
    /// Open for reading; `None` for a folder.
    pub file: Option<File>,
}

/// What the session gets when it pastes.
#[derive(Debug, Clone)]
pub(crate) enum Offer {
    Text(String),
    Files(Arc<Vec<LocalFile>>),
}

/// Part of a file the session copied, asked for by the manager.
pub(crate) struct Fetch {
    pub index: u32,
    pub offset: u64,
    pub length: u32,
    pub reply: Sender<Result<Vec<u8>, String>>,
}

/// What the session copied last, as the manager sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Copied {
    /// How many copies the session made so far (0: none).
    pub copies: u64,
    pub text: Option<String>,
    pub files: Vec<CopiedFile>,
    pub image: Option<CopiedImage>,
}

/// Text or files the PC offers the session, and what the session copied. The
/// connection carries both over the RDP clipboard channel.
#[derive(Default)]
pub struct SharedClipboard(Mutex<State>);

#[derive(Default)]
struct State {
    offer: Option<Offer>,
    /// `offer` changed since the connection last told the session.
    offer_changed: bool,
    /// What the session copied last, counted by `copies`.
    copied_text: Option<String>,
    copied_files: Vec<CopiedFile>,
    /// A picture the session copied: its clipboard format and bytes (a DIB).
    copied_image: Option<(u32, Arc<Vec<u8>>)>,
    copies: u64,
    /// Parts of the copied files waiting to be asked of the session.
    fetches: Vec<Fetch>,
}

/// How long the manager waits for part of a file the session copied.
pub(crate) const FETCH_WAIT: Duration = Duration::from_secs(30);

impl SharedClipboard {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Offers `text` to the session's next paste. The text it already has (its own
    /// last copy, or the last offer) changes nothing.
    pub fn offer(&self, text: String) {
        let text = cut_text(text);
        let mut state = self.state();
        if !matches!(&state.offer, Some(Offer::Text(t)) if *t == text) {
            state.offer = Some(Offer::Text(text));
            state.offer_changed = true;
        }
    }

    /// Offers files and folders to the session's next paste.
    pub fn offer_files(&self, files: Vec<LocalFile>) {
        let mut state = self.state();
        state.offer = Some(Offer::Files(Arc::new(files)));
        state.offer_changed = true;
    }

    /// How many copies the session made so far, and the last: text, files, or a
    /// picture.
    pub fn copied(&self) -> Copied {
        let state = self.state();
        Copied {
            copies: state.copies,
            text: state.copied_text.clone(),
            files: state.copied_files.clone(),
            image: state
                .copied_image
                .as_ref()
                .map(|(format, data)| CopiedImage {
                    format: *format,
                    size: data.len() as u64,
                }),
        }
    }

    /// `length` bytes from `offset` of the picture the session's copy number
    /// `copy` holds; fewer at its end.
    pub fn image_data(&self, copy: u64, offset: u64, length: u32) -> Result<Vec<u8>, String> {
        let state = self.state();
        let Some((_, data)) = state.copied_image.as_ref().filter(|_| state.copies == copy) else {
            return Err("the instance copied something else meanwhile".into());
        };
        let start = usize::try_from(offset)
            .unwrap_or(usize::MAX)
            .min(data.len());
        let end = start.saturating_add(length as usize).min(data.len());
        Ok(data[start..end].to_vec())
    }

    /// `length` bytes from `offset` of file `index` of the session's copy number
    /// `copy`; fewer at its end.
    pub fn fetch(
        &self,
        copy: u64,
        index: u32,
        offset: u64,
        length: u32,
    ) -> Result<Vec<u8>, String> {
        let (reply, answer) = mpsc::channel();
        {
            let mut state = self.state();
            if state.copies != copy || state.copied_files.is_empty() {
                return Err("the instance copied something else meanwhile".into());
            }
            if state.copied_files.get(index as usize).is_none_or(|f| f.dir) {
                return Err("there is no such file in the instance's copy".into());
            }
            state.fetches.push(Fetch {
                index,
                offset,
                length,
                reply,
            });
        }
        answer
            .recv_timeout(FETCH_WAIT)
            .map_err(|_| "the instance did not send the file".to_owned())?
    }

    /// The offer to tell the session about, if it changed since the last call.
    pub(crate) fn take_offer_change(&self) -> bool {
        std::mem::take(&mut self.state().offer_changed)
    }

    /// Tell the session again next time.
    pub(crate) fn offer_again(&self) {
        self.state().offer_changed = true;
    }

    pub(crate) fn offered(&self) -> Option<Offer> {
        self.state().offer.clone()
    }

    pub(crate) fn take_fetches(&self) -> Vec<Fetch> {
        std::mem::take(&mut self.state().fetches)
    }

    /// The session copied `text`: the session's next paste is that text too.
    pub(crate) fn session_copied(&self, text: String) {
        let text = cut_text(text);
        let mut state = self.state();
        state.offer = Some(Offer::Text(text.clone()));
        state.offer_changed = false;
        state.copied_text = Some(text);
        state.copied_files.clear();
        state.copied_image = None;
        state.copies += 1;
    }

    /// The session copied files and folders.
    pub(crate) fn session_copied_files(&self, files: Vec<CopiedFile>) {
        let mut state = self.state();
        state.offer = None;
        state.offer_changed = false;
        state.copied_text = None;
        state.copied_files = files;
        state.copied_image = None;
        state.copies += 1;
    }

    /// The session copied a picture: `data`, a device-independent bitmap in
    /// clipboard format `format`.
    pub(crate) fn session_copied_image(&self, format: u32, data: Vec<u8>) {
        let mut state = self.state();
        state.offer = None;
        state.offer_changed = false;
        state.copied_text = None;
        state.copied_files.clear();
        state.copied_image = Some((format, Arc::new(data)));
        state.copies += 1;
    }

    /// The session copied something else: its next paste is not ours.
    pub(crate) fn session_took_over(&self) {
        let mut state = self.state();
        state.offer = None;
        state.offer_changed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offered_text(clip: &SharedClipboard) -> Option<String> {
        match clip.offered() {
            Some(Offer::Text(text)) => Some(text),
            _ => None,
        }
    }

    #[test]
    fn an_offer_is_announced_once() {
        let clip = SharedClipboard::default();
        clip.offer("a".into());
        assert!(clip.take_offer_change());
        assert!(!clip.take_offer_change());
        clip.offer("a".into());
        assert!(!clip.take_offer_change());
        assert_eq!(offered_text(&clip).as_deref(), Some("a"));
    }

    #[test]
    fn the_sessions_copy_is_not_offered_back() {
        let clip = SharedClipboard::default();
        assert_eq!(clip.copied(), Copied::default());
        clip.session_copied("b".into());
        assert_eq!(
            clip.copied(),
            Copied {
                copies: 1,
                text: Some("b".into()),
                ..Copied::default()
            }
        );
        // The manager puts it on the PC's clipboard and later offers it back.
        clip.offer("b".into());
        assert!(!clip.take_offer_change());
    }

    #[test]
    fn a_copied_picture_is_read_in_parts() {
        let clip = SharedClipboard::default();
        clip.session_copied("t".into());
        clip.session_copied_image(8, b"0123456789".to_vec());
        let copied = clip.copied();
        assert_eq!(copied.copies, 2);
        assert_eq!(copied.text, None);
        assert_eq!(
            copied.image,
            Some(CopiedImage {
                format: 8,
                size: 10
            })
        );
        assert_eq!(clip.image_data(2, 0, 4).unwrap(), b"0123");
        assert_eq!(clip.image_data(2, 8, 4).unwrap(), b"89");
        assert!(clip.image_data(2, 20, 4).unwrap().is_empty());
        assert!(clip.image_data(1, 0, 4).is_err());
        // A later copy replaces it.
        clip.session_copied("u".into());
        assert_eq!(clip.copied().image, None);
        assert!(clip.image_data(3, 0, 4).is_err());
    }

    #[test]
    fn long_text_is_cut() {
        let clip = SharedClipboard::default();
        clip.offer("é".repeat(MAX_CLIPBOARD_CHARS + 5));
        assert_eq!(
            offered_text(&clip).unwrap().chars().count(),
            MAX_CLIPBOARD_CHARS
        );
    }

    #[test]
    fn fetches_only_from_the_current_copy() {
        let clip = Arc::new(SharedClipboard::default());
        clip.session_copied_files(vec![
            CopiedFile {
                path: "d".into(),
                dir: true,
                size: None,
            },
            CopiedFile {
                path: "d\\f.txt".into(),
                dir: false,
                size: Some(3),
            },
        ]);
        assert!(clip.fetch(2, 1, 0, 3).is_err());
        assert!(clip.fetch(1, 0, 0, 3).is_err());
        let answering = clip.clone();
        let reply = std::thread::spawn(move || answering.fetch(1, 1, 0, 3));
        let fetch = loop {
            if let Some(fetch) = clip.take_fetches().pop() {
                break fetch;
            }
            std::thread::sleep(Duration::from_millis(1));
        };
        assert_eq!((fetch.index, fetch.offset, fetch.length), (1, 0, 3));
        fetch.reply.send(Ok(b"abc".to_vec())).unwrap();
        assert_eq!(reply.join().unwrap().unwrap(), b"abc");
    }
}
