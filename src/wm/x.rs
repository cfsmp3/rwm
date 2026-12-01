//! The daemon's X connection, used under i3 only.
//!
//! x11rb's connection is blocking; requests are short and local, so they are
//! made directly. Events are read without blocking whenever the socket
//! becomes readable. tokio learns that through a duplicate of the
//! connection's descriptor, which is only ever waited on, never read.

use std::cell::Cell;
use std::ffi::OsString;
use std::io;
use std::os::fd::AsFd;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;

use tokio::io::Interest;
use tokio::net::UnixStream;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, Window};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

const LOG: &str = "x11";

pub struct XConnection {
    /// The duplicate descriptor that tokio watches. Any socket type works
    /// for waiting, so a TCP display is fine as well.
    readiness: UnixStream,
    conn: RustConnection,
    screen: usize,
    broken: Cell<bool>,
}

impl XConnection {
    /// Connects to `$DISPLAY`.
    pub fn open() -> Result<XConnection, String> {
        let (conn, screen) =
            x11rb::connect(None).map_err(|error| format!("cannot open the X display: {error}"))?;
        let readiness = conn
            .stream()
            .as_fd()
            .try_clone_to_owned()
            .map(std::os::unix::net::UnixStream::from)
            .and_then(|stream| {
                stream.set_nonblocking(true)?;
                UnixStream::from_std(stream)
            })
            .map_err(|error| format!("cannot watch the X connection: {error}"))?;
        Ok(XConnection {
            readiness,
            conn,
            screen,
            broken: Cell::new(false),
        })
    }

    pub fn conn(&self) -> &RustConnection {
        &self.conn
    }

    pub fn screen(&self) -> usize {
        self.screen
    }

    pub fn root(&self) -> Window {
        self.conn.setup().roots[self.screen].root
    }

    /// Waits until the socket has data to read.
    pub async fn readable(&self) {
        if let Err(error) = self.readiness.readable().await {
            self.fail(&error);
            return std::future::pending().await;
        }
        // Clears tokio's readiness without reading: x11rb reads the data
        // afterwards, and data arriving later makes the socket ready again.
        let _ = self.readiness.try_io(Interest::READABLE, || {
            Err::<(), _>(io::Error::from(io::ErrorKind::WouldBlock))
        });
    }

    /// The next event already received, without blocking.
    pub fn poll_event(&self) -> Option<Event> {
        if self.broken.get() {
            return None;
        }
        match self.conn.poll_for_event() {
            Ok(event) => event,
            Err(error) => {
                self.fail(&error);
                None
            }
        }
    }

    /// Notes that the connection failed; the daemon drops it.
    pub fn fail(&self, error: &dyn std::fmt::Display) {
        if !self.broken.replace(true) {
            log::warn!(target: LOG, "lost the X connection: {error}");
        }
    }

    pub fn is_broken(&self) -> bool {
        self.broken.get()
    }
}

/// The IPC socket path i3 publishes on the X root window (what
/// `i3 --get-socketpath` prints), read over a connection of its own.
pub fn socket_path_from_root() -> Result<PathBuf, String> {
    let (conn, screen) =
        x11rb::connect(None).map_err(|error| format!("cannot open the X display: {error}"))?;
    let root = conn.setup().roots[screen].root;
    let failed = |error: &dyn std::fmt::Display| format!("cannot read I3_SOCKET_PATH: {error}");
    let atom = conn
        .intern_atom(true, b"I3_SOCKET_PATH")
        .map_err(|e| failed(&e))?
        .reply()
        .map_err(|e| failed(&e))?
        .atom;
    if atom == x11rb::NONE {
        return Err("the X root window names no i3 socket".into());
    }
    let reply = conn
        .get_property(false, root, atom, AtomEnum::ANY, 0, 1024)
        .map_err(|e| failed(&e))?
        .reply()
        .map_err(|e| failed(&e))?;
    if reply.value.is_empty() {
        return Err("the X root window names no i3 socket".into());
    }
    Ok(PathBuf::from(OsString::from_vec(reply.value)))
}
