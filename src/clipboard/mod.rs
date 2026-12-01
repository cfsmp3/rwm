//! Clipboard history: the daemon's `clipboard` module and the
//! `rwm clipboard` commands.
//!
//! The module records copies to the clipboard (UTF-8 text, or PNG images)
//! in the history `regolith-clipboard` keeps (see [`history`]), and when the
//! application that made a copy goes away it takes the clipboard over and
//! keeps serving the same content. Under i3 it works on the daemon's X
//! connection ([`x11`]), under sway on a Wayland connection of its own with
//! the data-control protocol ([`wayland`]). It never polls and never starts
//! a process.
//!
//! The commands pick entries through ilia and put content back on the
//! clipboard, handing it to the daemon when the module is on, or leaving a
//! detached `rwm clipboard serve` process behind otherwise ([`command`]).

pub mod command;
pub mod history;
pub mod server;
pub mod sha256;
pub mod wayland;
pub mod x11;

use std::sync::{mpsc, Arc};

use history::History;

const LOG: &str = "clipboard";

/// The history size when the drop-ins set none.
pub const DEFAULT_HISTORY_SIZE: usize = 100;
/// Larger copies are neither recorded nor handed over.
pub const MAX_CONTENT: usize = 64 << 20;
/// A transfer to or from another client that makes no progress for this
/// long is given up: within 5 seconds of a stall, with room for a late
/// timer and a busy machine.
pub const TRANSFER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// Copies offering this type come from password managers: they are never
/// recorded, written anywhere or put back.
pub const PASSWORD_HINT: &str = "x-kde-passwordManagerHint";
pub const PNG_TYPE: &str = "image/png";
/// Text types whose content is UTF-8, in order of preference.
pub const TEXT_TYPES: &[&str] = &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"];
/// Latin-1 text, taken when no UTF-8 type is offered.
pub const LATIN1_TYPE: &str = "STRING";
/// The types text is served as.
pub const SERVED_TEXT_TYPES: &[&str] = &["UTF8_STRING", "text/plain;charset=utf-8", "text/plain"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    Png,
}

impl Kind {
    /// The suffix of the history's entry files.
    pub fn suffix(self) -> &'static str {
        match self {
            Kind::Text => "txt",
            Kind::Png => "png",
        }
    }

    pub fn from_suffix(suffix: &str) -> Option<Kind> {
        match suffix {
            "txt" => Some(Kind::Text),
            "png" => Some(Kind::Png),
            _ => None,
        }
    }

    pub fn of_entry(name: &str) -> Option<Kind> {
        Kind::from_suffix(name.rsplit_once('.')?.1)
    }

    /// The types content of this kind is served as.
    pub fn served_types(self) -> &'static [&'static str] {
        match self {
            Kind::Text => SERVED_TEXT_TYPES,
            Kind::Png => &[PNG_TYPE],
        }
    }
}

/// What the clipboard holds: UTF-8 text or a PNG image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Content {
    pub kind: Kind,
    pub data: Arc<[u8]>,
}

impl Content {
    pub fn new(kind: Kind, data: Vec<u8>) -> Content {
        Content {
            kind,
            data: data.into(),
        }
    }

    /// The name of its file in the history.
    pub fn entry_name(&self) -> String {
        format!("{}.{}", sha256::hex_digest(&self.data), self.kind.suffix())
    }
}

/// How to read a copy, from the types it offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Choice {
    /// Read it as this type.
    Read { kind: Kind, mime: String },
    /// A password manager's copy: leave it alone.
    Sensitive,
    /// Nothing the history keeps.
    Unsupported,
}

/// Decides how to read a copy offering `types`, preferring what
/// `regolith-clipboard` prefers: an image, then UTF-8 text, then Latin-1.
pub fn choose_type<S: AsRef<str>>(types: &[S]) -> Choice {
    let offers = |wanted: &str| types.iter().any(|t| t.as_ref() == wanted);
    if offers(PASSWORD_HINT) {
        return Choice::Sensitive;
    }
    let read = |kind, mime: &str| Choice::Read {
        kind,
        mime: mime.to_string(),
    };
    if offers(PNG_TYPE) {
        return read(Kind::Png, PNG_TYPE);
    }
    match TEXT_TYPES.iter().find(|t| offers(t)) {
        Some(mime) => read(Kind::Text, mime),
        None if offers(LATIN1_TYPE) => read(Kind::Text, LATIN1_TYPE),
        None => Choice::Unsupported,
    }
}

/// The content read as `mime`, as it is recorded: Latin-1 becomes UTF-8,
/// and an empty copy is nothing.
pub fn content_of(kind: Kind, mime: &str, data: Vec<u8>) -> Option<Content> {
    if data.is_empty() {
        return None;
    }
    let data = if mime == LATIN1_TYPE {
        data.iter()
            .map(|&byte| char::from(byte))
            .collect::<String>()
            .into_bytes()
    } else {
        data
    };
    Some(Content::new(kind, data))
}

/// What a copy turned out to be.
#[derive(Debug)]
pub enum Copied {
    Content(Content),
    Sensitive,
    /// Empty, of another type, or not readable.
    Nothing,
}

/// Writes to the history from a thread of its own, so that the daemon never
/// waits for another writer's lock.
pub struct HistoryWriter {
    queue: mpsc::Sender<(Content, usize)>,
}

impl HistoryWriter {
    pub fn start() -> std::io::Result<HistoryWriter> {
        let (queue, writes) = mpsc::channel::<(Content, usize)>();
        std::thread::Builder::new()
            .name("history".into())
            .spawn(move || {
                let history = History::open();
                for (content, size) in writes {
                    let result = history.lock().and_then(|locked| locked.add(&content, size));
                    if let Err(error) = result {
                        log::warn!(
                            target: LOG,
                            "cannot record a copy in {}: {error}",
                            history.dir().display()
                        );
                    }
                }
            })?;
        Ok(HistoryWriter { queue })
    }

    pub fn add(&self, content: Content, size: usize) {
        let _ = self.queue.send((content, size));
    }
}

/// What the module does with copies: it records them and remembers the
/// latest, to put it back when its owner goes away.
pub struct Recorder {
    writer: HistoryWriter,
    history_size: usize,
    /// The content to put back when its owner goes away.
    current: Option<Content>,
    /// The latest copy came from a password manager.
    sensitive: bool,
}

impl Recorder {
    pub fn new(history_size: usize) -> std::io::Result<Recorder> {
        Ok(Recorder {
            writer: HistoryWriter::start()?,
            history_size,
            current: None,
            sensitive: false,
        })
    }

    /// Applies from the next recorded copy.
    pub fn set_history_size(&mut self, size: usize) {
        self.history_size = size;
    }

    /// Another client announced a copy; what the clipboard held before is
    /// gone with it.
    pub fn announced(&mut self) {
        self.current = None;
        self.sensitive = false;
    }

    /// The announced copy has been read.
    pub fn copied(&mut self, copy: Copied) {
        match copy {
            Copied::Content(content) => {
                // The history commit is queued first: a log write held up
                // by the filesystem must not delay it.
                self.writer.add(content.clone(), self.history_size);
                log::info!(target: LOG, "recorded a copy ({} bytes)", content.data.len());
                self.current = Some(content);
            }
            Copied::Sensitive => {
                log::info!(target: LOG, "a password manager's copy; not recorded");
                self.sensitive = true;
            }
            Copied::Nothing => {}
        }
    }

    /// Content handed over by a command: a fresh copy, which the module now
    /// serves.
    pub fn handed_over(&mut self, content: Content) {
        self.announced();
        self.copied(Copied::Content(content));
    }

    /// The owner of the latest copy went away: what to serve in its place.
    pub fn owner_gone(&mut self) -> Option<Content> {
        if std::mem::take(&mut self.sensitive) {
            return None;
        }
        self.current.clone()
    }
}

/// The daemon's `clipboard` module.
pub enum Clipboard {
    /// On the daemon's X connection (i3).
    X11 {
        // Boxed: the X11 state is far larger than the Wayland handle.
        selection: Box<x11::Selection>,
        recorder: Recorder,
    },
    /// On a Wayland connection of its own, served by a task (sway).
    Wayland(wayland::Handle),
}

impl Clipboard {
    /// Starts recording on the daemon's X connection.
    pub fn start_x11(x: &crate::wm::x::XConnection, history_size: usize) -> Option<Clipboard> {
        let started = Recorder::new(history_size)
            .map_err(|error| format!("cannot start the history writer: {error}"))
            .and_then(|recorder| Ok((x11::Selection::new(x, true)?, recorder)));
        match started {
            Ok((mut selection, mut recorder)) => {
                selection.record_current(x, &mut recorder);
                Some(Clipboard::X11 {
                    selection: Box::new(selection),
                    recorder,
                })
            }
            Err(error) => {
                log::warn!(target: LOG, "{error}; the module stays off");
                None
            }
        }
    }

    /// Starts recording on a new Wayland connection.
    pub fn start_wayland(history_size: usize) -> Option<Clipboard> {
        let started = Recorder::new(history_size)
            .map_err(|error| format!("cannot start the history writer: {error}"))
            .and_then(|recorder| wayland::spawn(Some(recorder)));
        match started {
            Ok(handle) => Some(Clipboard::Wayland(handle)),
            Err(error) => {
                log::warn!(target: LOG, "{error}; the module stays off");
                None
            }
        }
    }

    pub fn set_history_size(&mut self, size: usize) {
        match self {
            Clipboard::X11 { recorder, .. } => recorder.set_history_size(size),
            Clipboard::Wayland(handle) => handle.set_history_size(size),
        }
    }

    /// Handles an X event.
    pub fn on_x_event(&mut self, x: &crate::wm::x::XConnection, event: &x11rb::protocol::Event) {
        if let Clipboard::X11 {
            selection,
            recorder,
        } = self
        {
            selection.on_event(x, event, Some(recorder));
        }
    }

    /// When the module next has to look at its transfers without an event.
    pub fn deadline(&self) -> Option<tokio::time::Instant> {
        match self {
            Clipboard::X11 { selection, .. } => selection.deadline(),
            Clipboard::Wayland(_) => None,
        }
    }

    pub fn on_deadline(&mut self, x: Option<&crate::wm::x::XConnection>) {
        if let (Clipboard::X11 { selection, .. }, Some(x)) = (self, x) {
            selection.on_deadline(x);
        }
    }

    /// Takes the clipboard over with content a command handed over, and
    /// records it as a fresh copy.
    pub fn hand_over(
        &mut self,
        x: Option<&crate::wm::x::XConnection>,
        content: Content,
        reply: tokio::sync::oneshot::Sender<Result<(), String>>,
    ) {
        match self {
            Clipboard::X11 {
                selection,
                recorder,
            } => {
                let result = match x {
                    Some(x) => selection.own(x, content.clone(), x11rb::CURRENT_TIME),
                    None => Err("no X connection".to_string()),
                };
                if result.is_ok() {
                    recorder.handed_over(content);
                }
                let _ = reply.send(result);
            }
            Clipboard::Wayland(handle) => handle.hand_over(content, reply),
        }
    }

    /// Resolves when the module has stopped by itself: its Wayland
    /// connection ended. Never on X11, whose connection the daemon watches.
    pub async fn stopped(&mut self) {
        match self {
            Clipboard::Wayland(handle) => handle.finished().await,
            Clipboard::X11 { .. } => std::future::pending().await,
        }
    }

    /// Switches the module off: it gives up the clipboard if it owns it.
    pub fn stop(self, x: Option<&crate::wm::x::XConnection>) {
        match self {
            Clipboard::X11 { selection, .. } => {
                if let Some(x) = x {
                    selection.release(x);
                }
            }
            // Dropping the handle ends the task and its connection.
            Clipboard::Wayland(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn types_are_chosen_like_regolith_clipboard() {
        let read = |kind, mime: &str| Choice::Read {
            kind,
            mime: mime.into(),
        };
        assert_eq!(
            choose_type(&["TARGETS", "UTF8_STRING", "text/plain", "STRING"]),
            read(Kind::Text, "UTF8_STRING")
        );
        assert_eq!(
            choose_type(&["text/plain", "text/plain;charset=utf-8"]),
            read(Kind::Text, "text/plain;charset=utf-8")
        );
        assert_eq!(
            choose_type(&["UTF8_STRING", "image/png"]),
            read(Kind::Png, "image/png")
        );
        assert_eq!(choose_type(&["STRING", "TEXT"]), read(Kind::Text, "STRING"));
        assert_eq!(
            choose_type(&["UTF8_STRING", PASSWORD_HINT]),
            Choice::Sensitive
        );
        assert_eq!(choose_type(&["text/html"]), Choice::Unsupported);
        assert_eq!(choose_type::<&str>(&[]), Choice::Unsupported);
    }

    #[test]
    fn latin1_becomes_utf8_and_empty_copies_are_nothing() {
        let content = content_of(Kind::Text, "STRING", vec![b'c', 0xe9]).unwrap();
        assert_eq!(&*content.data, "cé".as_bytes());
        let content = content_of(Kind::Text, "UTF8_STRING", vec![0xff]).unwrap();
        assert_eq!(&*content.data, &[0xff]);
        assert!(content_of(Kind::Text, "UTF8_STRING", Vec::new()).is_none());
    }

    #[test]
    fn entry_kinds_follow_the_suffix() {
        assert_eq!(Kind::of_entry("abc.txt"), Some(Kind::Text));
        assert_eq!(Kind::of_entry("abc.png"), Some(Kind::Png));
        assert_eq!(Kind::of_entry("abc"), None);
    }
}
