//! The daemon's control socket.
//!
//! A command connects, sends one request line and reads one reply line:
//! `ok`, or `error <message>`. Only processes of the daemon's own user are
//! served (the socket sits in a private directory as well).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

const LOG: &str = "control";
/// The longest request line accepted.
const MAX_LINE: u64 = 256;
/// How long a client may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// A focus toggle (`rwm focus`).
    Focus,
    /// New swipe bindings are in the gestures file (`rwm gestures`).
    Gestures,
}

impl Request {
    fn as_str(self) -> &'static str {
        match self {
            Request::Focus => "focus",
            Request::Gestures => "gestures",
        }
    }

    fn parse(line: &str) -> Option<Request> {
        match line.trim_end_matches(['\r', '\n']) {
            "focus" => Some(Request::Focus),
            "gestures" => Some(Request::Gestures),
            _ => None,
        }
    }
}

pub type Reply = Result<(), String>;

/// A request on its way to the daemon's main loop, with the way back.
pub type Pending = (Request, oneshot::Sender<Reply>);

/// Listens on `path` (replacing a socket left behind by an earlier daemon)
/// and forwards every request to `requests`.
pub fn serve(path: &Path, requests: mpsc::UnboundedSender<Pending>) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    tokio::task::spawn_local(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    tokio::task::spawn_local(handle(stream, requests.clone()));
                }
                Err(error) => {
                    log::warn!(target: LOG, "cannot accept a connection: {error}");
                    // Out of descriptors, most likely: let a moment pass.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    });
    Ok(())
}

async fn handle(stream: UnixStream, requests: mpsc::UnboundedSender<Pending>) {
    let own_user = stream
        .peer_cred()
        .is_ok_and(|credentials| credentials.uid() == nix::unistd::getuid().as_raw());
    if !own_user {
        return;
    }
    let (reader, mut writer) = stream.into_split();
    let mut line = String::new();
    let mut reader = tokio::io::BufReader::new(tokio::io::AsyncReadExt::take(reader, MAX_LINE));
    let read = tokio::time::timeout(REQUEST_TIMEOUT, reader.read_line(&mut line)).await;
    if !matches!(read, Ok(Ok(_))) {
        return;
    }
    let reply = match Request::parse(&line) {
        Some(request) => {
            let (reply, answer) = oneshot::channel();
            if requests.send((request, reply)).is_err() {
                return;
            }
            answer
                .await
                .unwrap_or_else(|_| Err("the daemon is exiting".into()))
        }
        None => Err("unknown request".into()),
    };
    let text = match reply {
        Ok(()) => "ok\n".to_string(),
        Err(message) => format!("error {message}\n"),
    };
    let _ = writer.write_all(text.as_bytes()).await;
}

/// Why a request did not get an `ok`.
#[derive(Debug)]
pub enum RequestError {
    /// No daemon listens on the socket.
    NoDaemon,
    /// The daemon refused the request.
    Refused(String),
    /// Anything else, such as a timeout.
    Failed(io::Error),
}

/// Sends `request` to the daemon listening on `path` and waits up to
/// `timeout` for its reply.
pub fn send(path: &Path, request: Request, timeout: Duration) -> Result<(), RequestError> {
    let stream = StdUnixStream::connect(path).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => RequestError::NoDaemon,
        _ => RequestError::Failed(error),
    })?;
    let exchange = || -> io::Result<String> {
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        (&stream).write_all(format!("{}\n", request.as_str()).as_bytes())?;
        let mut line = String::new();
        BufReader::new(&stream)
            .take(MAX_LINE)
            .read_line(&mut line)?;
        Ok(line)
    };
    let line = exchange().map_err(RequestError::Failed)?;
    let line = line.trim_end_matches('\n');
    if line == "ok" {
        Ok(())
    } else if let Some(message) = line.strip_prefix("error ") {
        Err(RequestError::Refused(message.to_string()))
    } else if line.is_empty() {
        Err(RequestError::Failed(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "the daemon closed the connection without a reply",
        )))
    } else {
        Err(RequestError::Failed(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("unexpected reply {line:?}"),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_parse() {
        assert_eq!(Request::parse("focus\n"), Some(Request::Focus));
        assert_eq!(Request::parse("gestures\r\n"), Some(Request::Gestures));
        assert_eq!(Request::parse("restart\n"), None);
    }

    #[test]
    fn a_missing_daemon_is_reported() {
        let path = std::env::temp_dir().join(format!("rwm-no-daemon-{}.sock", std::process::id()));
        assert!(matches!(
            send(&path, Request::Focus, Duration::from_millis(100)),
            Err(RequestError::NoDaemon)
        ));
    }
}
