//! The clipboard on X11: the `CLIPBOARD` selection.
//!
//! Owner changes are reported by XFixes, so nothing is polled. A copy is
//! read by converting the selection to `TARGETS` and then to the chosen
//! type, into a property of the module's own window (a different one than
//! the last reading's); large content arrives through the incremental
//! (`INCR`) protocol. Content the module owns is
//! served the same way, incrementally when it is larger than one request
//! carries. Every step waits for an event, never for another client, and a
//! transfer that makes no progress for [`TRANSFER_TIMEOUT`] is given up.

use x11rb::connection::{Connection, RequestConnection as _};
use x11rb::protocol::xfixes::{self, ConnectionExt as _, SelectionEvent, SelectionEventMask};
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
    PropMode, Property, SelectionNotifyEvent, SelectionRequestEvent, Timestamp, Window,
    WindowClass, SELECTION_NOTIFY_EVENT,
};
use x11rb::protocol::Event;
use x11rb::wrapper::ConnectionExt as _;
use x11rb::{COPY_DEPTH_FROM_PARENT, COPY_FROM_PARENT, CURRENT_TIME, NONE};

use tokio::time::Instant;

use super::{
    choose_type, content_of, Choice, Content, Copied, Kind, Recorder, LATIN1_TYPE, MAX_CONTENT,
    TRANSFER_TIMEOUT,
};
use crate::wm::x::XConnection;

const LOG: &str = "clipboard";
/// The bytes of a ChangeProperty request before its data.
const CHANGE_PROPERTY_HEADER: usize = 24;

x11rb::atom_manager! {
    Atoms: AtomsCookie {
        CLIPBOARD,
        TARGETS,
        TIMESTAMP,
        INCR,
        UTF8_STRING,
        TEXT_PLAIN_UTF8: b"text/plain;charset=utf-8",
        TEXT_PLAIN: b"text/plain",
        IMAGE_PNG: b"image/png",
        PASSWORD_HINT: b"x-kde-passwordManagerHint",
        // The properties of the module's window that conversions go to, in
        // turn (see `Selection::next_property`).
        RWM_SELECTION_0: b"_RWM_SELECTION_0",
        RWM_SELECTION_1: b"_RWM_SELECTION_1",
        RWM_SELECTION_2: b"_RWM_SELECTION_2",
        RWM_SELECTION_3: b"_RWM_SELECTION_3",
    }
}

impl Atoms {
    /// The name of a target the module knows, for [`choose_type`].
    fn name(&self, atom: Atom) -> Option<&'static str> {
        [
            (self.UTF8_STRING, "UTF8_STRING"),
            (self.TEXT_PLAIN_UTF8, "text/plain;charset=utf-8"),
            (self.TEXT_PLAIN, "text/plain"),
            (self.IMAGE_PNG, super::PNG_TYPE),
            (self.PASSWORD_HINT, super::PASSWORD_HINT),
            (AtomEnum::STRING.into(), LATIN1_TYPE),
        ]
        .into_iter()
        .find(|(known, _)| *known == atom)
        .map(|(_, name)| name)
    }

    fn of_type(&self, name: &str) -> Atom {
        match name {
            "UTF8_STRING" => self.UTF8_STRING,
            "text/plain;charset=utf-8" => self.TEXT_PLAIN_UTF8,
            "text/plain" => self.TEXT_PLAIN,
            super::PNG_TYPE => self.IMAGE_PNG,
            _ => AtomEnum::STRING.into(),
        }
    }

    /// The targets content of this kind is served as.
    fn served(&self, kind: Kind) -> Vec<Atom> {
        kind.served_types()
            .iter()
            .map(|name| self.of_type(name))
            .collect()
    }
}

/// A conversion of the selection in progress.
struct Reading {
    /// `TARGETS`, then the chosen type.
    target: Atom,
    time: Timestamp,
    /// The property of the module's window the owner answers in.
    property: Atom,
    /// What the chosen type holds, and its name; `None` while asking for
    /// the targets.
    kind: Option<(Kind, String)>,
    /// The content so far of an incremental transfer.
    incremental: Option<Vec<u8>>,
    deadline: Instant,
}

/// The clipboard as the module owns it.
struct Owned {
    content: Content,
    /// When the module became the owner, as the server tells it; 0 until
    /// the server has reported it.
    since: Timestamp,
}

/// An incremental transfer to a requestor.
struct Sending {
    requestor: Window,
    property: Atom,
    target: Atom,
    data: std::sync::Arc<[u8]>,
    /// How much has been written.
    offset: usize,
    deadline: Instant,
}

/// What an event meant to the owner of the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Unchanged,
    /// Another client took the clipboard over.
    Lost,
}

pub struct Selection {
    atoms: Atoms,
    window: Window,
    /// The most a single ChangeProperty carries; larger content goes
    /// incrementally.
    chunk: usize,
    reading: Option<Reading>,
    /// Which of the conversion properties the last reading used.
    turn: usize,
    owned: Option<Owned>,
    sending: Vec<Sending>,
}

impl Selection {
    /// Creates the module's window. With `record`, every owner change is
    /// reported; otherwise only new owners, which is all a server needs.
    pub fn new(x: &XConnection, record: bool) -> Result<Selection, String> {
        let failed = |error: &dyn std::fmt::Display| format!("cannot watch the clipboard: {error}");
        let conn = x.conn();
        if conn
            .extension_information(xfixes::X11_EXTENSION_NAME)
            .map_err(|e| failed(&e))?
            .is_none()
        {
            return Err("the X server has no XFixes extension".into());
        }
        conn.xfixes_query_version(5, 0)
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?;
        let atoms = Atoms::new(conn)
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?;
        let window = conn.generate_id().map_err(|e| failed(&e))?;
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            x.root(),
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_ONLY,
            COPY_FROM_PARENT,
            &CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE),
        )
        .map_err(|e| failed(&e))?
        .check()
        .map_err(|e| failed(&e))?;
        let mask = if record {
            SelectionEventMask::SET_SELECTION_OWNER
                | SelectionEventMask::SELECTION_WINDOW_DESTROY
                | SelectionEventMask::SELECTION_CLIENT_CLOSE
        } else {
            SelectionEventMask::SET_SELECTION_OWNER
        };
        conn.xfixes_select_selection_input(window, atoms.CLIPBOARD, mask)
            .map_err(|e| failed(&e))?
            .check()
            .map_err(|e| failed(&e))?;
        let request_bytes = usize::from(conn.setup().maximum_request_length) * 4;
        Ok(Selection {
            atoms,
            window,
            chunk: request_bytes
                .saturating_sub(CHANGE_PROPERTY_HEADER)
                .max(1024),
            reading: None,
            turn: 0,
            owned: None,
            sending: Vec::new(),
        })
    }

    /// The property a new reading goes to. An owner whose reading was
    /// abandoned may still answer, or go on with an incremental transfer
    /// each time its property is deleted, so consecutive readings use
    /// different properties.
    fn next_property(&mut self) -> Atom {
        let atoms = &self.atoms;
        let properties = [
            atoms.RWM_SELECTION_0,
            atoms.RWM_SELECTION_1,
            atoms.RWM_SELECTION_2,
            atoms.RWM_SELECTION_3,
        ];
        self.turn = (self.turn + 1) % properties.len();
        properties[self.turn]
    }

    /// Records what the clipboard holds now.
    pub fn record_current(&mut self, x: &XConnection, recorder: &mut Recorder) {
        let owner = x
            .conn()
            .get_selection_owner(self.atoms.CLIPBOARD)
            .map_err(|error| error.to_string())
            .and_then(|cookie| cookie.reply().map_err(|error| error.to_string()));
        match owner {
            Ok(reply) if reply.owner != NONE && reply.owner != self.window => {
                recorder.announced();
                self.read_targets(x, CURRENT_TIME);
                let _ = x.conn().flush();
            }
            Ok(_) => {}
            Err(error) => x.fail(&error),
        }
    }

    /// Becomes the owner of the clipboard as of `time`, serving `content`.
    /// The server ignores the request when another client has owned the
    /// clipboard since `time`.
    pub fn own(
        &mut self,
        x: &XConnection,
        content: Content,
        time: Timestamp,
    ) -> Result<(), String> {
        let conn = x.conn();
        let failed = |error: &dyn std::fmt::Display| format!("cannot own the clipboard: {error}");
        // Whatever was being read is replaced.
        self.reading = None;
        conn.set_selection_owner(self.window, self.atoms.CLIPBOARD, time)
            .map_err(|e| failed(&e))?;
        let owner = conn
            .get_selection_owner(self.atoms.CLIPBOARD)
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?
            .owner;
        if owner != self.window {
            return Err("cannot own the clipboard: another client holds it".into());
        }
        log::info!(target: LOG, "serving the clipboard ({} bytes)", content.data.len());
        self.owned = Some(Owned { content, since: 0 });
        Ok(())
    }

    /// Gives the clipboard up, if the module owns it, and stops watching.
    pub fn release(self, x: &XConnection) {
        let conn = x.conn();
        // Destroying the window ends its ownership, if it still has it,
        // without touching another client's.
        let _ = conn.destroy_window(self.window);
        for sending in &self.sending {
            stop_watching(x, sending.requestor);
        }
        let _ = conn.flush();
    }

    /// Whether a transfer to a requestor is under way.
    pub fn transferring(&self) -> bool {
        !self.sending.is_empty()
    }

    /// When the next transfer runs out of time.
    pub fn deadline(&self) -> Option<Instant> {
        let reading = self.reading.as_ref().map(|reading| reading.deadline);
        let sending = self.sending.iter().map(|sending| sending.deadline);
        reading.into_iter().chain(sending).min()
    }

    /// Gives up the transfers that ran out of time.
    pub fn on_deadline(&mut self, x: &XConnection) {
        let now = Instant::now();
        if self.reading.as_ref().is_some_and(|r| r.deadline <= now) {
            log::info!(target: LOG, "the clipboard owner does not answer; the copy is not recorded");
            self.reading = None;
        }
        let (expired, kept): (Vec<Sending>, Vec<Sending>) = std::mem::take(&mut self.sending)
            .into_iter()
            .partition(|sending| sending.deadline <= now);
        self.sending = kept;
        for sending in expired {
            log::info!(
                target: LOG,
                "gave up a transfer to window 0x{:x}, which stopped reading",
                sending.requestor
            );
            self.forget_requestor(x, sending.requestor);
        }
        let _ = x.conn().flush();
    }

    /// Handles an X event; `recorder` is there when copies are recorded.
    pub fn on_event(
        &mut self,
        x: &XConnection,
        event: &Event,
        recorder: Option<&mut Recorder>,
    ) -> Status {
        let atoms = self.atoms;
        let status = match event {
            Event::XfixesSelectionNotify(notify)
                if notify.window == self.window && notify.selection == atoms.CLIPBOARD =>
            {
                self.on_owner_change(x, notify, recorder)
            }
            Event::SelectionNotify(notify)
                if notify.requestor == self.window && notify.selection == atoms.CLIPBOARD =>
            {
                if let Some(recorder) = recorder {
                    self.on_converted(x, notify, recorder);
                }
                Status::Unchanged
            }
            Event::PropertyNotify(notify) => {
                if notify.window == self.window
                    && self.reading.as_ref().map(|reading| reading.property) == Some(notify.atom)
                    && notify.state == Property::NEW_VALUE
                {
                    if let Some(recorder) = recorder {
                        self.on_chunk(x, recorder);
                    }
                } else if notify.state == Property::DELETE {
                    self.on_chunk_taken(x, notify.window, notify.atom);
                }
                Status::Unchanged
            }
            Event::SelectionRequest(request)
                if request.owner == self.window && request.selection == atoms.CLIPBOARD =>
            {
                self.on_request(x, request);
                Status::Unchanged
            }
            Event::SelectionClear(clear)
                if clear.owner == self.window && clear.selection == atoms.CLIPBOARD =>
            {
                if self.ownership_unreported() {
                    Status::Unchanged // About an earlier ownership.
                } else {
                    self.lose()
                }
            }
            _ => Status::Unchanged,
        };
        let _ = x.conn().flush();
        status
    }

    /// Whether the module owns the clipboard and the server has not
    /// reported that yet. The server reports owner changes in order, so
    /// until then every owner change and SelectionClear that arrives
    /// happened before the module took the clipboard.
    fn ownership_unreported(&self) -> bool {
        self.owned.as_ref().is_some_and(|owned| owned.since == 0)
    }

    fn lose(&mut self) -> Status {
        if self.owned.take().is_some() {
            log::info!(target: LOG, "another client took the clipboard over");
            Status::Lost
        } else {
            Status::Unchanged
        }
    }

    fn on_owner_change(
        &mut self,
        x: &XConnection,
        notify: &xfixes::SelectionNotifyEvent,
        recorder: Option<&mut Recorder>,
    ) -> Status {
        let new_owner = notify.subtype == SelectionEvent::SET_SELECTION_OWNER;
        if new_owner && notify.owner == self.window {
            if let Some(owned) = &mut self.owned {
                owned.since = notify.selection_timestamp;
            }
            return Status::Unchanged;
        }
        if (!new_owner && self.owned.is_some()) || self.ownership_unreported() {
            // Either only the module's own window could have gone, and it
            // has not, or the change came before the module's ownership.
            return Status::Unchanged;
        }
        // Another client, or nobody, has the clipboard now.
        let status = self.lose();
        self.reading = None;
        let Some(recorder) = recorder else {
            return status;
        };
        if new_owner && notify.owner != NONE {
            recorder.announced();
            self.read_targets(x, notify.timestamp);
        } else if let Some(content) = recorder.owner_gone() {
            self.keep(x, content, notify.timestamp);
        }
        status
    }

    /// Owns the clipboard with the content of an owner that went away at
    /// `time`, unless another client has copied since.
    fn keep(&mut self, x: &XConnection, content: Content, time: Timestamp) {
        let owner = x
            .conn()
            .get_selection_owner(self.atoms.CLIPBOARD)
            .map_err(|error| error.to_string())
            .and_then(|cookie| cookie.reply().map_err(|error| error.to_string()));
        match owner {
            // Its announcement is on its way.
            Ok(reply) if reply.owner != NONE => {}
            Ok(_) => {
                log::info!(target: LOG, "the clipboard owner went away; keeping its content");
                // As of just before the owner went, so that a copy made
                // since wins: the server refuses an ownership older than
                // the last change, but takes one from the same millisecond.
                if let Err(error) = self.own(x, content, time.saturating_sub(1).max(1)) {
                    log::info!(target: LOG, "{error}");
                }
            }
            Err(error) => x.fail(&error),
        }
    }

    /// Starts a reading: asks the owner for the targets it offers.
    fn read_targets(&mut self, x: &XConnection, time: Timestamp) {
        let property = self.next_property();
        self.convert(x, self.atoms.TARGETS, time, None, property);
    }

    /// Asks the owner for the selection as `target`, into `property`.
    fn convert(
        &mut self,
        x: &XConnection,
        target: Atom,
        time: Timestamp,
        kind: Option<(Kind, String)>,
        property: Atom,
    ) {
        let conn = x.conn();
        let sent = conn.delete_property(self.window, property).and_then(|_| {
            conn.convert_selection(self.window, self.atoms.CLIPBOARD, target, property, time)
        });
        match sent {
            Ok(_) => {
                self.reading = Some(Reading {
                    target,
                    time,
                    property,
                    kind,
                    incremental: None,
                    deadline: Instant::now() + TRANSFER_TIMEOUT,
                })
            }
            Err(error) => x.fail(&error),
        }
    }

    fn on_converted(
        &mut self,
        x: &XConnection,
        notify: &SelectionNotifyEvent,
        recorder: &mut Recorder,
    ) {
        let Some(reading) = &self.reading else {
            return;
        };
        // Some owners answer with CurrentTime instead of the request's time.
        if notify.target != reading.target
            || (notify.time != reading.time && notify.time != 0)
            || (notify.property != NONE && notify.property != reading.property)
        {
            return; // The answer to an abandoned conversion.
        }
        if notify.property == NONE {
            self.finish(recorder, Copied::Nothing);
            return;
        }
        let (time, reading_property, kind) = (reading.time, reading.property, reading.kind.clone());
        let property = match self.take_property(x, reading_property) {
            Ok(property) => property,
            Err(error) => {
                log::info!(target: LOG, "cannot read the copy: {error}");
                self.finish(recorder, Copied::Nothing);
                return;
            }
        };
        match kind {
            None => {
                let types: Vec<&str> = property
                    .value32()
                    .into_iter()
                    .flatten()
                    .filter_map(|atom| self.atoms.name(atom))
                    .collect();
                match choose_type(&types) {
                    Choice::Read { kind, mime } => {
                        let target = self.atoms.of_type(&mime);
                        self.convert(x, target, time, Some((kind, mime)), reading_property);
                    }
                    Choice::Sensitive => self.finish(recorder, Copied::Sensitive),
                    Choice::Unsupported => self.finish(recorder, Copied::Nothing),
                }
            }
            Some((kind, mime)) => {
                if property.type_ == self.atoms.INCR {
                    // Taking (deleting) the announcement asked for the first
                    // chunk.
                    if let Some(reading) = &mut self.reading {
                        reading.incremental = Some(Vec::new());
                        reading.deadline = Instant::now() + TRANSFER_TIMEOUT;
                    }
                } else {
                    let copied = content_of(kind, &mime, property.value)
                        .map_or(Copied::Nothing, Copied::Content);
                    self.finish(recorder, copied);
                }
            }
        }
    }

    /// A chunk of an incremental transfer has arrived.
    fn on_chunk(&mut self, x: &XConnection, recorder: &mut Recorder) {
        let Some(Reading {
            kind: Some((kind, mime)),
            incremental: Some(_),
            property,
            ..
        }) = &self.reading
        else {
            return;
        };
        let (kind, mime, property) = (*kind, mime.clone(), *property);
        let chunk = match self.take_property(x, property) {
            Ok(property) => property.value,
            Err(error) => {
                log::info!(target: LOG, "cannot read the copy: {error}");
                self.finish(recorder, Copied::Nothing);
                return;
            }
        };
        let Some(reading) = &mut self.reading else {
            return;
        };
        let Some(data) = &mut reading.incremental else {
            return;
        };
        if chunk.is_empty() {
            let data = std::mem::take(data);
            let copied = content_of(kind, &mime, data).map_or(Copied::Nothing, Copied::Content);
            self.finish(recorder, copied);
        } else if data.len() + chunk.len() > MAX_CONTENT {
            log::warn!(target: LOG, "a copy is larger than {MAX_CONTENT} bytes; not recorded");
            self.finish(recorder, Copied::Nothing);
        } else {
            data.extend_from_slice(&chunk);
            reading.deadline = Instant::now() + TRANSFER_TIMEOUT;
        }
    }

    fn finish(&mut self, recorder: &mut Recorder, copied: Copied) {
        self.reading = None;
        recorder.copied(copied);
    }

    /// Reads and deletes a conversion property of the module's window.
    fn take_property(
        &self,
        x: &XConnection,
        property: Atom,
    ) -> Result<x11rb::protocol::xproto::GetPropertyReply, String> {
        let conn = x.conn();
        let longs = u32::try_from(MAX_CONTENT / 4).unwrap_or(u32::MAX);
        let reply = conn
            .get_property(true, self.window, property, AtomEnum::ANY, 0, longs)
            .map_err(|error| error.to_string())?
            .reply()
            .map_err(|error| error.to_string())?;
        if reply.bytes_after > 0 {
            let _ = conn.delete_property(self.window, property);
            return Err(format!("larger than {MAX_CONTENT} bytes"));
        }
        Ok(reply)
    }

    /// Answers a request for the content the module owns.
    fn on_request(&mut self, x: &XConnection, request: &SelectionRequestEvent) {
        // Obsolete clients name no property: the target is the property.
        let property = if request.property == NONE {
            request.target
        } else {
            request.property
        };
        let served = self.serve(x, request, property);
        let notify = SelectionNotifyEvent {
            response_type: SELECTION_NOTIFY_EVENT,
            sequence: 0,
            time: request.time,
            requestor: request.requestor,
            selection: request.selection,
            target: request.target,
            property: if served { property } else { NONE },
        };
        if let Ok(cookie) =
            x.conn()
                .send_event(false, request.requestor, EventMask::NO_EVENT, notify)
        {
            cookie.ignore_error();
        }
    }

    /// Writes the requested target to the requestor's property; false when
    /// it cannot be served.
    fn serve(&mut self, x: &XConnection, request: &SelectionRequestEvent, property: Atom) -> bool {
        let Some(owned) = &self.owned else {
            return false;
        };
        let conn = x.conn();
        let atoms = self.atoms;
        let served = atoms.served(owned.content.kind);
        let requestor = request.requestor;
        let written = if request.target == atoms.TARGETS {
            let mut targets = vec![atoms.TARGETS, atoms.TIMESTAMP];
            targets.extend(served);
            conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                AtomEnum::ATOM,
                &targets,
            )
        } else if request.target == atoms.TIMESTAMP {
            conn.change_property32(
                PropMode::REPLACE,
                requestor,
                property,
                AtomEnum::INTEGER,
                &[owned.since],
            )
        } else if served.contains(&request.target) {
            let data = owned.content.data.clone();
            if data.len() <= self.chunk {
                conn.change_property8(
                    PropMode::REPLACE,
                    requestor,
                    property,
                    request.target,
                    &data,
                )
            } else {
                return self.start_sending(x, request, property, data);
            }
        } else {
            return false;
        };
        match written {
            Ok(cookie) => {
                cookie.ignore_error();
                true
            }
            Err(error) => {
                x.fail(&error);
                false
            }
        }
    }

    /// Announces an incremental transfer; the chunks follow as the
    /// requestor deletes the property.
    fn start_sending(
        &mut self,
        x: &XConnection,
        request: &SelectionRequestEvent,
        property: Atom,
        data: std::sync::Arc<[u8]>,
    ) -> bool {
        let conn = x.conn();
        let watch = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
        let length = u32::try_from(data.len()).unwrap_or(u32::MAX);
        let sent = conn
            .change_window_attributes(request.requestor, &watch)
            .map(|cookie| cookie.ignore_error())
            .and_then(|()| {
                conn.change_property32(
                    PropMode::REPLACE,
                    request.requestor,
                    property,
                    self.atoms.INCR,
                    &[length],
                )
            });
        match sent {
            Ok(cookie) => cookie.ignore_error(),
            Err(error) => {
                x.fail(&error);
                return false;
            }
        }
        self.sending.push(Sending {
            requestor: request.requestor,
            property,
            target: request.target,
            data,
            offset: 0,
            deadline: Instant::now() + TRANSFER_TIMEOUT,
        });
        true
    }

    /// A requestor deleted a property: the next chunk of a transfer to it is
    /// wanted.
    fn on_chunk_taken(&mut self, x: &XConnection, window: Window, property: Atom) {
        let Some(index) = self
            .sending
            .iter()
            .position(|s| s.requestor == window && s.property == property)
        else {
            return;
        };
        let sending = &mut self.sending[index];
        let end = (sending.offset + self.chunk).min(sending.data.len());
        let chunk = &sending.data[sending.offset..end];
        let written =
            x.conn()
                .change_property8(PropMode::REPLACE, window, property, sending.target, chunk);
        match written {
            Ok(cookie) => cookie.ignore_error(),
            Err(error) => {
                x.fail(&error);
                return;
            }
        }
        if chunk.is_empty() {
            // The empty chunk ends the transfer.
            self.sending.remove(index);
            self.forget_requestor(x, window);
        } else {
            sending.offset = end;
            sending.deadline = Instant::now() + TRANSFER_TIMEOUT;
        }
    }

    /// Stops watching a requestor's properties once no transfer to it is
    /// left.
    fn forget_requestor(&self, x: &XConnection, window: Window) {
        if !self.sending.iter().any(|s| s.requestor == window) {
            stop_watching(x, window);
        }
    }
}

fn stop_watching(x: &XConnection, window: Window) {
    let none = ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT);
    if let Ok(cookie) = x.conn().change_window_attributes(window, &none) {
        cookie.ignore_error();
    }
}
