//! The daemon's control socket.
//!
//! A command connects, sends one request line and reads one reply line:
//! `ok`, or `error <message>`. A request line `clipboard <txt|png> <length>`
//! is followed by that many bytes of content; `brightness up|down [STEP]`
//! asks for a press of a brightness key. Only processes of the daemon's
//! own user are served (the socket sits in a private directory as well).

use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

use super::brightness;
use crate::clipboard::{Content, Kind, MAX_CONTENT, TRANSFER_TIMEOUT};

const LOG: &str = "control";
/// The longest request line accepted.
const MAX_LINE: u64 = 256;
/// How long a client may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// A focus toggle (`rwm focus`).
    Focus,
    /// New swipe bindings are in the gestures file (`rwm gestures`).
    Gestures,
    /// Content to put on the clipboard (`rwm clipboard`, `rwm emoji`).
    Clipboard(Content),
    /// A press of a brightness key (`rwm brightness`).
    Brightness(brightness::Request),
}

/// A request line: a whole request, or the header of the content that
/// follows.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    Request(Request),
    Clipboard(Kind, usize),
}

impl Request {
    fn line(&self) -> String {
        match self {
            Request::Focus => "focus".into(),
            Request::Gestures => "gestures".into(),
            Request::Clipboard(content) => {
                format!("clipboard {} {}", content.kind.suffix(), content.data.len())
            }
            Request::Brightness(request) => format!("brightness {}", request.words()),
        }
    }

    fn payload(&self) -> &[u8] {
        match self {
            Request::Clipboard(content) => &content.data,
            _ => &[],
        }
    }
}

impl Line {
    fn parse(line: &str) -> Option<Line> {
        match line.trim_end_matches(['\r', '\n']) {
            "focus" => Some(Line::Request(Request::Focus)),
            "gestures" => Some(Line::Request(Request::Gestures)),
            other if other.starts_with("brightness ") => {
                let words: Vec<&str> = other.split(' ').skip(1).collect();
                brightness::Request::parse(&words).map(|r| Line::Request(Request::Brightness(r)))
            }
            other => {
                let mut words = other.strip_prefix("clipboard ")?.split(' ');
                let kind = Kind::from_suffix(words.next()?)?;
                let length = words.next()?.parse().ok()?;
                match words.next() {
                    None if length <= MAX_CONTENT => Some(Line::Clipboard(kind, length)),
                    _ => None,
                }
            }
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
    let mut reader = tokio::io::BufReader::new(reader);
    let read = tokio::time::timeout(
        REQUEST_TIMEOUT,
        (&mut reader).take(MAX_LINE).read_line(&mut line),
    )
    .await;
    if !matches!(read, Ok(Ok(_))) {
        return;
    }
    let request = match Line::parse(&line) {
        Some(Line::Request(request)) => Some(request),
        Some(Line::Clipboard(kind, length)) => {
            let mut data = vec![0; length];
            match tokio::time::timeout(TRANSFER_TIMEOUT, reader.read_exact(&mut data)).await {
                Ok(Ok(_)) => Some(Request::Clipboard(Content::new(kind, data))),
                _ => return,
            }
        }
        None => None,
    };
    let reply = match request {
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
        // Content may take a while to go through.
        stream.set_write_timeout(Some(timeout.max(TRANSFER_TIMEOUT)))?;
        (&stream).write_all(format!("{}\n", request.line()).as_bytes())?;
        (&stream).write_all(request.payload())?;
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
        assert_eq!(Line::parse("focus\n"), Some(Line::Request(Request::Focus)));
        assert_eq!(
            Line::parse("gestures\r\n"),
            Some(Line::Request(Request::Gestures))
        );
        assert_eq!(Line::parse("restart\n"), None);
        assert_eq!(
            Line::parse("clipboard png 12\n"),
            Some(Line::Clipboard(Kind::Png, 12))
        );
        assert_eq!(Line::parse("clipboard gif 12\n"), None);
        assert_eq!(Line::parse("clipboard txt 12 3\n"), None);
        assert_eq!(
            Line::parse(&format!("clipboard txt {}\n", MAX_CONTENT + 1)),
            None
        );
        let up = brightness::Request::parse(&["up"]).unwrap();
        let down = brightness::Request::parse(&["down", "10"]).unwrap();
        assert_eq!(
            Line::parse("brightness up\n"),
            Some(Line::Request(Request::Brightness(up)))
        );
        assert_eq!(
            Line::parse("brightness down 10\n"),
            Some(Line::Request(Request::Brightness(down)))
        );
        assert_eq!(Request::Brightness(down).line(), "brightness down 10");
        assert_eq!(Line::parse("brightness sideways\n"), None);
        assert_eq!(Line::parse("brightness up 0\n"), None);
        let request = Request::Clipboard(Content::new(Kind::Text, b"hello".to_vec()));
        assert_eq!(request.line(), "clipboard txt 5");
        assert_eq!(request.payload(), b"hello");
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
