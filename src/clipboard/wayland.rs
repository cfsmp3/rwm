//! The clipboard on Wayland, through the data-control protocol: the staging
//! `ext-data-control-v1`, or `wlr-data-control-unstable-v1` on compositors
//! that only have that one.
//!
//! The module runs as a task with a Wayland connection of its own. The
//! compositor announces every new selection, so nothing is polled. Content
//! is read from, and served to, other clients through the pipes the protocol
//! hands over, each in a task of its own: a client that stops reading or
//! writing holds up nothing else, and its transfer is given up after
//! [`TRANSFER_TIMEOUT`] without progress.

use std::collections::HashMap;
use std::io;
use std::os::fd::{AsFd, OwnedFd};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt, Interest};
use tokio::net::unix::pipe;
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_callback::{self, WlCallback};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::{self, WlSeat};
use wayland_client::{event_created_child, Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::ext::data_control::v1::client::{
    ext_data_control_device_v1 as ext_device, ext_data_control_manager_v1 as ext_manager,
    ext_data_control_offer_v1 as ext_offer, ext_data_control_source_v1 as ext_source,
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1 as wlr_device, zwlr_data_control_manager_v1 as wlr_manager,
    zwlr_data_control_offer_v1 as wlr_offer, zwlr_data_control_source_v1 as wlr_source,
};

use super::{
    choose_type, content_of, Choice, Content, Copied, Kind, Recorder, MAX_CONTENT, TRANSFER_TIMEOUT,
};

const LOG: &str = "clipboard";

pub type Reply = Result<(), String>;

enum Command {
    /// Take the clipboard over with this content; answer once the compositor
    /// has made it the selection.
    HandOver(Content, oneshot::Sender<Reply>),
    HistorySize(usize),
}

/// The running module. Dropping it ends the task, which closes the
/// connection and so gives up the clipboard.
pub struct Handle {
    commands: mpsc::UnboundedSender<Command>,
    task: JoinHandle<()>,
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Handle {
    pub fn set_history_size(&self, size: usize) {
        let _ = self.commands.send(Command::HistorySize(size));
    }

    pub fn hand_over(&self, content: Content, reply: oneshot::Sender<Reply>) {
        if let Err(mpsc::error::SendError(Command::HandOver(_, reply))) =
            self.commands.send(Command::HandOver(content, reply))
        {
            let _ = reply.send(Err("the clipboard module has stopped".into()));
        }
    }

    /// Waits for the task to end: without a recorder, once another client
    /// has taken the clipboard over and the transfers under way are done.
    pub async fn finished(&mut self) {
        let _ = (&mut self.task).await;
    }
}

/// Connects to the compositor and starts the task. With a recorder, copies
/// are recorded and kept when their owner goes away; without one, the task
/// only serves what it is handed and ends when that is replaced.
pub fn spawn(recorder: Option<Recorder>) -> Result<Handle, String> {
    let wayland = Wayland::connect(recorder)?;
    let (commands, receiver) = mpsc::unbounded_channel();
    let task = tokio::task::spawn_local(wayland.run(receiver));
    Ok(Handle { commands, task })
}

// The two protocols have the same shape: the objects of either are wrapped
// in one enum each.

enum Manager {
    Ext(ext_manager::ExtDataControlManagerV1),
    Wlr(wlr_manager::ZwlrDataControlManagerV1),
}

enum Device {
    Ext(ext_device::ExtDataControlDeviceV1),
    Wlr(wlr_device::ZwlrDataControlDeviceV1),
}

#[derive(Clone)]
enum Source {
    Ext(ext_source::ExtDataControlSourceV1),
    Wlr(wlr_source::ZwlrDataControlSourceV1),
}

enum Offer {
    Ext(ext_offer::ExtDataControlOfferV1),
    Wlr(wlr_offer::ZwlrDataControlOfferV1),
}

impl Manager {
    fn create_source(&self, qh: &QueueHandle<State>) -> Source {
        match self {
            Manager::Ext(manager) => Source::Ext(manager.create_data_source(qh, ())),
            Manager::Wlr(manager) => Source::Wlr(manager.create_data_source(qh, ())),
        }
    }

    fn get_device(&self, seat: &WlSeat, qh: &QueueHandle<State>) -> Device {
        match self {
            Manager::Ext(manager) => Device::Ext(manager.get_data_device(seat, qh, ())),
            Manager::Wlr(manager) => Device::Wlr(manager.get_data_device(seat, qh, ())),
        }
    }
}

impl Device {
    fn set_selection(&self, source: &Source) {
        match (self, source) {
            (Device::Ext(device), Source::Ext(source)) => device.set_selection(Some(source)),
            (Device::Wlr(device), Source::Wlr(source)) => device.set_selection(Some(source)),
            _ => unreachable!("sources come from the device's own manager"),
        }
    }
}

impl Source {
    fn id(&self) -> ObjectId {
        match self {
            Source::Ext(source) => source.id(),
            Source::Wlr(source) => source.id(),
        }
    }

    fn offer(&self, mime: &str) {
        match self {
            Source::Ext(source) => source.offer(mime.to_string()),
            Source::Wlr(source) => source.offer(mime.to_string()),
        }
    }

    fn destroy(&self) {
        match self {
            Source::Ext(source) => source.destroy(),
            Source::Wlr(source) => source.destroy(),
        }
    }
}

impl Offer {
    fn id(&self) -> ObjectId {
        match self {
            Offer::Ext(offer) => offer.id(),
            Offer::Wlr(offer) => offer.id(),
        }
    }

    fn receive(&self, mime: &str, fd: std::os::fd::BorrowedFd<'_>) {
        match self {
            Offer::Ext(offer) => offer.receive(mime.to_string(), fd),
            Offer::Wlr(offer) => offer.receive(mime.to_string(), fd),
        }
    }

    fn destroy(&self) {
        match self {
            Offer::Ext(offer) => offer.destroy(),
            Offer::Wlr(offer) => offer.destroy(),
        }
    }
}

/// What the compositor said, handled once the queue is dispatched.
enum Happening {
    /// A new selection, or none.
    Selection(Option<Offer>),
    /// A client wants the content of a source.
    Send {
        source: ObjectId,
        mime: String,
        fd: OwnedFd,
    },
    /// A source is no longer the selection.
    Cancelled(Source),
    /// The data device is gone with its seat.
    Finished,
    /// The compositor has handled every request before this sync.
    Synced(u64),
}

/// The state the protocol objects' events are dispatched to.
#[derive(Default)]
struct State {
    /// The types each offer announced so far.
    offers: HashMap<ObjectId, Vec<String>>,
    happenings: Vec<Happening>,
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlCallback, u64> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        id: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.happenings.push(Happening::Synced(*id));
        }
    }
}

macro_rules! data_control_dispatch {
    ($variant:ident, $manager:ident::$manager_type:ident, $device:ident::$device_type:ident,
     $source:ident::$source_type:ident, $offer:ident::$offer_type:ident) => {
        impl Dispatch<$manager::$manager_type, ()> for State {
            fn event(
                _: &mut Self,
                _: &$manager::$manager_type,
                _: $manager::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        }

        impl Dispatch<$device::$device_type, ()> for State {
            fn event(
                state: &mut Self,
                _: &$device::$device_type,
                event: $device::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $device::Event::DataOffer { id } => {
                        state.offers.insert(id.id(), Vec::new());
                    }
                    $device::Event::Selection { id } => state
                        .happenings
                        .push(Happening::Selection(id.map(Offer::$variant))),
                    // The primary selection is never a source.
                    $device::Event::PrimarySelection { id: Some(offer) } => {
                        state.offers.remove(&offer.id());
                        offer.destroy();
                    }
                    $device::Event::Finished => state.happenings.push(Happening::Finished),
                    _ => {}
                }
            }

            event_created_child!(State, $device::$device_type, [
                $device::EVT_DATA_OFFER_OPCODE => ($offer::$offer_type, ()),
            ]);
        }

        impl Dispatch<$offer::$offer_type, ()> for State {
            fn event(
                state: &mut Self,
                offer: &$offer::$offer_type,
                event: $offer::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                if let $offer::Event::Offer { mime_type } = event {
                    if let Some(types) = state.offers.get_mut(&offer.id()) {
                        types.push(mime_type);
                    }
                }
            }
        }

        impl Dispatch<$source::$source_type, ()> for State {
            fn event(
                state: &mut Self,
                source: &$source::$source_type,
                event: $source::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
                match event {
                    $source::Event::Send { mime_type, fd } => state.happenings.push(Happening::Send {
                        source: source.id(),
                        mime: mime_type,
                        fd,
                    }),
                    $source::Event::Cancelled => state
                        .happenings
                        .push(Happening::Cancelled(Source::$variant(source.clone()))),
                    _ => {}
                }
            }
        }
    };
}

data_control_dispatch!(
    Ext,
    ext_manager::ExtDataControlManagerV1,
    ext_device::ExtDataControlDeviceV1,
    ext_source::ExtDataControlSourceV1,
    ext_offer::ExtDataControlOfferV1
);
data_control_dispatch!(
    Wlr,
    wlr_manager::ZwlrDataControlManagerV1,
    wlr_device::ZwlrDataControlDeviceV1,
    wlr_source::ZwlrDataControlSourceV1,
    wlr_offer::ZwlrDataControlOfferV1
);

/// A copy read from a pipe: its serial, how to record it and what came.
type ReadResult = (u64, Kind, String, io::Result<Vec<u8>>);

struct Wayland {
    conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    /// A duplicate of the connection's socket, only waited on.
    readiness: UnixStream,
    manager: Manager,
    device: Device,
    recorder: Option<Recorder>,
    /// The source the module serves, while it is the selection.
    source: Option<(Source, Content)>,
    /// The latest selection offer, destroyed when the next one comes.
    offer: Option<Offer>,
    /// Counts selections, so that a read finishing late is recognised.
    serial: u64,
    /// The serial of the read under way.
    reading: Option<u64>,
    /// The selection went empty while its content was being read.
    gone_while_reading: bool,
    reads: (
        mpsc::UnboundedSender<ReadResult>,
        mpsc::UnboundedReceiver<ReadResult>,
    ),
    /// Hand-overs waiting for the compositor to have made them the
    /// selection.
    syncs: HashMap<u64, oneshot::Sender<Reply>>,
    next_sync: u64,
    /// Transfers to readers under way.
    writes: Vec<JoinHandle<()>>,
}

impl Wayland {
    fn connect(recorder: Option<Recorder>) -> Result<Wayland, String> {
        let conn = Connection::connect_to_env()
            .map_err(|error| format!("cannot connect to the Wayland display: {error}"))?;
        let (globals, queue) = registry_queue_init::<State>(&conn)
            .map_err(|error| format!("cannot list the Wayland globals: {error}"))?;
        let qh = queue.handle();
        let seat: WlSeat = globals
            .bind(&qh, 1..=1, ())
            .map_err(|error| format!("no Wayland seat: {error}"))?;
        let manager = match globals.bind(&qh, 1..=1, ()) {
            Ok(manager) => Manager::Ext(manager),
            Err(_) => Manager::Wlr(globals.bind(&qh, 1..=1, ()).map_err(|_| {
                "the compositor offers no data-control protocol \
                 (ext-data-control-v1 or wlr-data-control-unstable-v1)"
                    .to_string()
            })?),
        };
        let device = manager.get_device(&seat, &qh);
        let readiness = conn
            .backend()
            .poll_fd()
            .try_clone_to_owned()
            .map(std::os::unix::net::UnixStream::from)
            .and_then(|stream| {
                stream.set_nonblocking(true)?;
                UnixStream::from_std(stream)
            })
            .map_err(|error| format!("cannot watch the Wayland connection: {error}"))?;
        conn.flush()
            .map_err(|error| format!("cannot talk to the compositor: {error}"))?;
        Ok(Wayland {
            conn,
            queue,
            qh,
            state: State::default(),
            readiness,
            manager,
            device,
            recorder,
            source: None,
            offer: None,
            serial: 0,
            reading: None,
            gone_while_reading: false,
            reads: mpsc::unbounded_channel(),
            syncs: HashMap::new(),
            next_sync: 0,
            writes: Vec::new(),
        })
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        let serving_only = self.recorder.is_none();
        loop {
            match self.dispatch() {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => {
                    log::warn!(target: LOG, "lost the Wayland connection: {error}");
                    break;
                }
            }
            if serving_only && self.source.is_none() && self.syncs.is_empty() && self.next_sync > 0
            {
                // Another client took the clipboard over.
                break;
            }
            tokio::select! {
                ready = self.readiness.readable() => {
                    if let Err(error) = ready.and_then(|()| self.read_events()) {
                        log::warn!(target: LOG, "lost the Wayland connection: {error}");
                        break;
                    }
                }
                command = commands.recv() => match command {
                    Some(Command::HandOver(content, reply)) => self.own(content, Some(reply)),
                    Some(Command::HistorySize(size)) => {
                        if let Some(recorder) = &mut self.recorder {
                            recorder.set_history_size(size);
                        }
                    }
                    None => break,
                },
                Some(read) = self.reads.1.recv() => self.on_read(read),
            }
        }
        if serving_only {
            for write in std::mem::take(&mut self.writes) {
                let _ = write.await;
            }
        }
    }

    /// Reads what the socket holds; tokio is told the socket is drained
    /// only when it is.
    fn read_events(&mut self) -> io::Result<()> {
        let queue = &self.queue;
        let result = self.readiness.try_io(Interest::READABLE, || {
            let Some(guard) = queue.prepare_read() else {
                return Ok(()); // Events are queued already.
            };
            match guard.read() {
                Ok(_) => Ok(()),
                Err(WaylandError::Io(error)) => Err(error),
                Err(error) => Err(io::Error::other(error)),
            }
        });
        match result {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            other => other,
        }
    }

    /// Dispatches the queued events and acts on them; false once the data
    /// device is gone.
    fn dispatch(&mut self) -> Result<bool, String> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|error| error.to_string())?;
        let mut alive = true;
        let happenings = std::mem::take(&mut self.state.happenings);
        // Only the last selection of a batch is current: the ones before it
        // were replaced by the time the module sees them. Acting on one could
        // undo the newer copy, for example keeping the content of a selection
        // that went empty when the next owner has already copied.
        let current = happenings
            .iter()
            .rposition(|happening| matches!(happening, Happening::Selection(_)));
        for (index, happening) in happenings.into_iter().enumerate() {
            match happening {
                Happening::Selection(offer) if Some(index) == current => self.on_selection(offer),
                Happening::Selection(offer) => self.discard_offer(offer),
                Happening::Send { source, mime, fd } => self.on_send(&source, &mime, fd),
                Happening::Cancelled(source) => {
                    if self
                        .source
                        .as_ref()
                        .is_some_and(|(own, _)| own.id() == source.id())
                    {
                        log::info!(target: LOG, "another client took the clipboard over");
                        self.source = None;
                    }
                    source.destroy();
                }
                Happening::Finished => {
                    log::warn!(target: LOG, "the seat's data device is gone");
                    alive = false;
                }
                Happening::Synced(id) => {
                    if let Some(reply) = self.syncs.remove(&id) {
                        let _ = reply.send(Ok(()));
                    }
                }
            }
        }
        self.flush()?;
        Ok(alive)
    }

    fn flush(&self) -> Result<(), String> {
        match self.conn.flush() {
            // The socket is full; the rest goes with the next flush.
            Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => Ok(()),
            other => other.map_err(|error| error.to_string()),
        }
    }

    /// Destroys a selection that was replaced before the module handled it.
    fn discard_offer(&mut self, offer: Option<Offer>) {
        if let Some(offer) = offer {
            self.state.offers.remove(&offer.id());
            offer.destroy();
        }
    }

    fn on_selection(&mut self, offer: Option<Offer>) {
        if let Some(previous) = self.offer.take() {
            previous.destroy();
        }
        let types = offer
            .as_ref()
            .and_then(|offer| self.state.offers.remove(&offer.id()))
            .unwrap_or_default();
        // The module's own source is announced back while it is the
        // selection: any other selection would have cancelled it first, and
        // only the last selection of a batch gets here.
        if self.source.is_some() || self.recorder.is_none() {
            self.offer = offer;
            return;
        }
        let Some(offer) = offer else {
            if self.reading.is_some() {
                // Its content may still be in the pipe: decide once read.
                self.gone_while_reading = true;
            } else {
                self.owner_gone();
            }
            return;
        };
        self.serial += 1;
        self.reading = None;
        self.gone_while_reading = false;
        let choice = choose_type(&types);
        if let Choice::Read { kind, mime } = &choice {
            self.start_read(&offer, *kind, mime.clone());
        }
        if let Some(recorder) = &mut self.recorder {
            recorder.announced();
            match choice {
                Choice::Read { .. } => {}
                Choice::Sensitive => recorder.copied(Copied::Sensitive),
                Choice::Unsupported => recorder.copied(Copied::Nothing),
            }
        }
        self.offer = Some(offer);
    }

    /// Reads the offer as `mime` in a task of its own.
    fn start_read(&mut self, offer: &Offer, kind: Kind, mime: String) {
        let (sender, receiver) = match pipe::pipe() {
            Ok(pipe) => pipe,
            Err(error) => {
                log::warn!(target: LOG, "cannot read a copy: {error}");
                return;
            }
        };
        let write_end = match sender.into_blocking_fd() {
            Ok(fd) => fd,
            Err(error) => {
                log::warn!(target: LOG, "cannot read a copy: {error}");
                return;
            }
        };
        offer.receive(&mime, write_end.as_fd());
        // The compositor has its own copy once the request is sent; the
        // read ends when the owner closes its end.
        if let Err(error) = self.flush() {
            log::warn!(target: LOG, "cannot read a copy: {error}");
            return;
        }
        drop(write_end);
        let serial = self.serial;
        self.reading = Some(serial);
        let results = self.reads.0.clone();
        tokio::task::spawn_local(async move {
            let data = read_pipe(receiver).await;
            let _ = results.send((serial, kind, mime, data));
        });
    }

    fn on_read(&mut self, (serial, kind, mime, data): ReadResult) {
        if self.reading != Some(serial) {
            return; // Replaced meanwhile.
        }
        self.reading = None;
        let copied = match data {
            Ok(data) => content_of(kind, &mime, data).map_or(Copied::Nothing, Copied::Content),
            Err(error) => {
                log::info!(target: LOG, "cannot read the copy: {error}");
                Copied::Nothing
            }
        };
        if let Some(recorder) = &mut self.recorder {
            recorder.copied(copied);
        }
        if std::mem::take(&mut self.gone_while_reading) {
            self.owner_gone();
        }
        let _ = self.flush();
    }

    /// The selection's owner went away: serve its content in its place.
    fn owner_gone(&mut self) {
        let content = self.recorder.as_mut().and_then(Recorder::owner_gone);
        if let Some(content) = content {
            log::info!(target: LOG, "the clipboard owner went away; keeping its content");
            self.own(content, None);
        }
    }

    /// Makes a new source with `content` the selection.
    fn own(&mut self, content: Content, reply: Option<oneshot::Sender<Reply>>) {
        let source = self.manager.create_source(&self.qh);
        for mime in content.kind.served_types() {
            source.offer(mime);
        }
        self.device.set_selection(&source);
        if let Some((previous, _)) = self.source.take() {
            previous.destroy();
        }
        log::info!(target: LOG, "serving the clipboard ({} bytes)", content.data.len());
        if reply.is_some() {
            if let Some(recorder) = &mut self.recorder {
                recorder.handed_over(content.clone());
            }
        }
        self.source = Some((source, content));
        // Whatever was being read is replaced.
        self.reading = None;
        self.gone_while_reading = false;
        if let Some(reply) = reply {
            self.next_sync += 1;
            self.conn.display().sync(&self.qh, self.next_sync);
            self.syncs.insert(self.next_sync, reply);
        }
        if let Err(error) = self.flush() {
            log::warn!(target: LOG, "cannot own the clipboard: {error}");
        }
    }

    /// A client asked for the content of a source.
    fn on_send(&mut self, source: &ObjectId, mime: &str, fd: OwnedFd) {
        let Some((own, content)) = &self.source else {
            return;
        };
        if own.id() != *source || !content.kind.served_types().contains(&mime) {
            return; // Closing the descriptor tells the reader there is nothing.
        }
        let data = content.data.clone();
        self.writes.retain(|write| !write.is_finished());
        self.writes
            .push(tokio::task::spawn_local(write_pipe(fd, data)));
    }
}

/// Reads a pipe to its end.
async fn read_pipe(mut receiver: pipe::Receiver) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    loop {
        data.reserve(64 * 1024);
        let read = tokio::time::timeout(TRANSFER_TIMEOUT, receiver.read_buf(&mut data))
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the owner stopped writing"))??;
        if read == 0 {
            data.shrink_to_fit();
            return Ok(data);
        }
        if data.len() > MAX_CONTENT {
            return Err(io::Error::other(format!("larger than {MAX_CONTENT} bytes")));
        }
    }
}

/// Writes `data` to a reader's pipe and closes it.
async fn write_pipe(fd: OwnedFd, data: Arc<[u8]>) {
    let mut sender = match pipe::Sender::from_owned_fd(fd) {
        Ok(sender) => sender,
        Err(error) => {
            log::info!(target: LOG, "cannot serve a reader: {error}");
            return;
        }
    };
    let mut written = 0;
    while written < data.len() {
        match tokio::time::timeout(TRANSFER_TIMEOUT, sender.write(&data[written..])).await {
            Ok(Ok(count)) => written += count,
            // The reader closed its end.
            Ok(Err(_)) => return,
            Err(_) => {
                log::info!(target: LOG, "gave up a transfer to a reader that stopped reading");
                return;
            }
        }
    }
}
