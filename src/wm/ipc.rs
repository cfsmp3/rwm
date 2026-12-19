//! The i3 IPC protocol, which sway speaks as well.
//!
//! A message is the magic string `i3-ipc`, the payload length and the message
//! type (both 32-bit, native byte order), then the payload. Replies carry the
//! type of the request; events have the high bit of the type set.
//!
//! The daemon keeps two connections: an [`EventStream`] that subscribes once
//! and only receives events, and a [`CommandClient`] for requests. Both are
//! served by a task of their own, so a caller that gives up on a request
//! (because its task was cancelled) never leaves a reply behind for the next
//! caller.

use std::io;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::tree::{RawNode, Tree};

const MAGIC: &[u8; 6] = b"i3-ipc";
const HEADER_LEN: usize = MAGIC.len() + 8;
/// Larger payloads are taken as a corrupt stream.
const MAX_PAYLOAD: usize = 64 << 20;
const EVENT_BIT: u32 = 1 << 31;

const RUN_COMMAND: u32 = 0;
const GET_WORKSPACES: u32 = 1;
const SUBSCRIBE: u32 = 2;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const GET_VERSION: u32 = 7;
const GET_CONFIG: u32 = 9;

const EVENT_WORKSPACE: u32 = 0;
const EVENT_OUTPUT: u32 = 1;
const EVENT_WINDOW: u32 = 3;
const EVENT_BINDING: u32 = 5;
const EVENT_SHUTDOWN: u32 = 6;

/// The events the daemon subscribes to.
pub const SUBSCRIPTIONS: &[&str] = &["workspace", "output", "window", "binding", "shutdown"];

/// Finds the window manager's IPC socket: `I3SOCK`, then `SWAYSOCK`, then
/// the path i3 publishes on the X root window.
pub fn find_socket() -> Result<PathBuf, String> {
    for variable in ["I3SOCK", "SWAYSOCK"] {
        if let Some(path) = std::env::var_os(variable).filter(|path| !path.is_empty()) {
            return Ok(PathBuf::from(path));
        }
    }
    super::x::socket_path_from_root().map_err(|error| {
        format!(
            "cannot find the window manager's IPC socket: I3SOCK and SWAYSOCK are not set, \
             and {error}"
        )
    })
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.into())
}

/// Decodes a reply. A reply that does not decode is reported as
/// [`io::ErrorKind::InvalidData`]: the connection itself is still good.
fn decode<T: serde::de::DeserializeOwned>(reply: &[u8]) -> io::Result<T> {
    serde_json::from_slice(reply).map_err(|error| invalid(format!("unreadable reply: {error}")))
}

fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionReset,
        "the connection to the window manager is closed",
    )
}

pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: u32,
    payload: &[u8],
) -> io::Result<()> {
    let length = u32::try_from(payload.len()).map_err(|_| invalid("message too long"))?;
    let mut buffer = Vec::with_capacity(HEADER_LEN + payload.len());
    buffer.extend_from_slice(MAGIC);
    buffer.extend_from_slice(&length.to_ne_bytes());
    buffer.extend_from_slice(&kind.to_ne_bytes());
    buffer.extend_from_slice(payload);
    writer.write_all(&buffer).await
}

/// Reads one message; returns its type and payload.
pub async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; HEADER_LEN];
    reader.read_exact(&mut header).await?;
    if &header[..MAGIC.len()] != MAGIC {
        return Err(invalid("not an i3 IPC message"));
    }
    let word = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap());
    let length = word(MAGIC.len()) as usize;
    let kind = word(MAGIC.len() + 4);
    if length > MAX_PAYLOAD {
        return Err(invalid(format!("message of {length} bytes")));
    }
    let mut payload = vec![0u8; length];
    reader.read_exact(&mut payload).await?;
    Ok((kind, payload))
}

/// One window-manager event, reduced to what the modules read.
#[derive(Debug)]
pub enum Event {
    Workspace {
        change: String,
        current: Option<RawNode>,
    },
    Output,
    Window {
        change: String,
        container: RawNode,
    },
    Binding {
        command: String,
    },
    Shutdown {
        change: String,
    },
    Other,
}

impl Event {
    fn parse(kind: u32, payload: &[u8]) -> serde_json::Result<Event> {
        #[derive(Deserialize)]
        struct Workspace {
            change: String,
            #[serde(default)]
            current: Option<RawNode>,
        }
        #[derive(Deserialize)]
        struct Window {
            change: String,
            container: RawNode,
        }
        #[derive(Deserialize)]
        struct Binding {
            binding: BindingInfo,
        }
        #[derive(Deserialize)]
        struct BindingInfo {
            #[serde(default)]
            command: String,
        }
        #[derive(Deserialize)]
        struct Shutdown {
            change: String,
        }
        Ok(match kind & !EVENT_BIT {
            EVENT_WORKSPACE => {
                let event: Workspace = serde_json::from_slice(payload)?;
                Event::Workspace {
                    change: event.change,
                    current: event.current,
                }
            }
            EVENT_OUTPUT => Event::Output,
            EVENT_WINDOW => {
                let event: Window = serde_json::from_slice(payload)?;
                Event::Window {
                    change: event.change,
                    container: event.container,
                }
            }
            EVENT_BINDING => {
                let event: Binding = serde_json::from_slice(payload)?;
                Event::Binding {
                    command: event.binding.command,
                }
            }
            EVENT_SHUTDOWN => {
                let event: Shutdown = serde_json::from_slice(payload)?;
                Event::Shutdown {
                    change: event.change,
                }
            }
            _ => Event::Other,
        })
    }
}

#[derive(Debug, Deserialize)]
struct Success {
    success: bool,
}

/// The connection that holds the event subscription.
pub struct EventStream {
    events: mpsc::UnboundedReceiver<Event>,
    reader: JoinHandle<()>,
}

impl EventStream {
    /// Connects and subscribes to `events`.
    pub async fn subscribe(path: &Path, events: &[&str]) -> io::Result<EventStream> {
        let mut stream = UnixStream::connect(path).await?;
        let payload = serde_json::to_vec(events).map_err(io::Error::other)?;
        write_message(&mut stream, SUBSCRIBE, &payload).await?;
        loop {
            let (kind, reply) = read_message(&mut stream).await?;
            if kind & EVENT_BIT != 0 {
                continue;
            }
            let reply: Success = serde_json::from_slice(&reply).map_err(io::Error::other)?;
            if !reply.success {
                return Err(io::Error::other(
                    "the window manager refused the subscription",
                ));
            }
            break;
        }
        let (sender, receiver) = mpsc::unbounded_channel();
        let reader = tokio::task::spawn_local(async move {
            while let Ok((kind, payload)) = read_message(&mut stream).await {
                if kind & EVENT_BIT == 0 {
                    continue;
                }
                let event = Event::parse(kind, &payload).unwrap_or_else(|error| {
                    log::warn!(target: "ipc", "cannot read an event: {error}");
                    Event::Other
                });
                if sender.send(event).is_err() {
                    break;
                }
            }
        });
        Ok(EventStream {
            events: receiver,
            reader,
        })
    }

    /// The next event; `None` once the connection has ended.
    pub async fn next(&mut self) -> Option<Event> {
        self.events.recv().await
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

type Request = (u32, Vec<u8>, oneshot::Sender<io::Result<Vec<u8>>>);

/// The connection for requests, shared by every module.
pub struct CommandClient {
    requests: mpsc::UnboundedSender<Request>,
    peer_pid: Option<i32>,
}

/// The reply to one command of a `RUN_COMMAND` request.
#[derive(Debug, Deserialize)]
pub struct Outcome {
    pub success: bool,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct Version {
    #[serde(default)]
    pub variant: Option<String>,
    #[serde(default)]
    pub human_readable: String,
}

/// One output of a `GET_OUTPUTS` reply. Only sway marks the focused output
/// and reports the model and serial number.
#[derive(Debug, Clone, Deserialize)]
pub struct OutputInfo {
    pub name: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub serial: Option<String>,
}

/// One workspace of a `GET_WORKSPACES` reply.
#[derive(Debug, Clone, Deserialize)]
pub struct WorkspaceInfo {
    #[serde(default)]
    pub output: Option<String>,
    #[serde(default)]
    pub focused: bool,
}

impl CommandClient {
    pub async fn connect(path: &Path) -> io::Result<CommandClient> {
        let mut stream = UnixStream::connect(path).await?;
        let peer_pid = stream
            .peer_cred()
            .ok()
            .and_then(|credentials| credentials.pid())
            .filter(|pid| *pid > 0);
        let (requests, mut queue) = mpsc::unbounded_channel::<Request>();
        tokio::task::spawn_local(async move {
            while let Some((kind, payload, reply)) = queue.recv().await {
                let result = exchange(&mut stream, kind, &payload).await;
                let failed = result.is_err();
                let _ = reply.send(result);
                if failed {
                    break;
                }
            }
        });
        Ok(CommandClient { requests, peer_pid })
    }

    /// Completes once the connection has failed and serves no more requests.
    pub async fn closed(&self) {
        self.requests.closed().await
    }

    /// The process id of the window manager, when the kernel tells it.
    pub fn peer_pid(&self) -> Option<i32> {
        self.peer_pid
    }

    async fn request(&self, kind: u32, payload: Vec<u8>) -> io::Result<Vec<u8>> {
        let (reply, answer) = oneshot::channel();
        self.requests
            .send((kind, payload, reply))
            .map_err(|_| closed())?;
        answer.await.map_err(|_| closed())?
    }

    pub async fn get_tree(&self) -> io::Result<Tree> {
        let reply = self.request(GET_TREE, Vec::new()).await?;
        let raw: RawNode = decode(&reply)?;
        Ok(Tree::new(raw))
    }

    pub async fn command(&self, command: &str) -> io::Result<Vec<Outcome>> {
        let reply = self
            .request(RUN_COMMAND, command.as_bytes().to_vec())
            .await?;
        decode(&reply)
    }

    pub async fn get_outputs(&self) -> io::Result<Vec<OutputInfo>> {
        let reply = self.request(GET_OUTPUTS, Vec::new()).await?;
        decode(&reply)
    }

    pub async fn get_workspaces(&self) -> io::Result<Vec<WorkspaceInfo>> {
        let reply = self.request(GET_WORKSPACES, Vec::new()).await?;
        decode(&reply)
    }

    pub async fn get_version(&self) -> io::Result<Version> {
        let reply = self.request(GET_VERSION, Vec::new()).await?;
        decode(&reply)
    }

    pub async fn get_config(&self) -> io::Result<serde_json::Value> {
        let reply = self.request(GET_CONFIG, Vec::new()).await?;
        decode(&reply)
    }
}

async fn exchange(stream: &mut UnixStream, kind: u32, payload: &[u8]) -> io::Result<Vec<u8>> {
    write_message(stream, kind, payload).await?;
    loop {
        let (reply_kind, reply) = read_message(stream).await?;
        if reply_kind & EVENT_BIT != 0 {
            continue;
        }
        if reply_kind != kind {
            return Err(invalid(format!(
                "reply of type {reply_kind} to a request of type {kind}"
            )));
        }
        return Ok(reply);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn messages_round_trip() {
        let mut buffer = Vec::new();
        write_message(&mut buffer, GET_TREE, b"{}").await.unwrap();
        assert_eq!(&buffer[..6], b"i3-ipc");
        let (kind, payload) = read_message(&mut buffer.as_slice()).await.unwrap();
        assert_eq!(kind, GET_TREE);
        assert_eq!(payload, b"{}");
    }

    #[tokio::test]
    async fn garbage_is_refused() {
        let error = read_message(&mut &b"x3-ipc\0\0\0\0\0\0\0\0"[..])
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn undecodable_replies_are_invalid_data() {
        // A tree nested deeper than the JSON reader allows.
        let deep = format!("{}{}", r#"{"nodes":["#.repeat(100), "]}".repeat(100));
        let error = decode::<RawNode>(deep.as_bytes()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let error = decode::<Version>(b"not json").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn events_parse() {
        let event = Event::parse(
            EVENT_BIT | EVENT_BINDING,
            br#"{"change":"run","binding":{"command":"nop rwm focus"}}"#,
        )
        .unwrap();
        assert!(matches!(event, Event::Binding { command } if command == "nop rwm focus"));
        let event = Event::parse(
            EVENT_BIT | EVENT_WORKSPACE,
            br#"{"change":"reload","current":null,"old":null}"#,
        )
        .unwrap();
        assert!(matches!(event, Event::Workspace { change, current: None } if change == "reload"));
    }

    #[test]
    fn outputs_and_workspaces_decode() {
        // sway: focused, make, model and serial; i3: none of them.
        let outputs: Vec<OutputInfo> = decode(
            br#"[{"name":"eDP-1","active":true,"focused":true,"model":"0x08DF","serial":null},
                {"name":"xroot-0","active":false,"primary":false,"rect":{}}]"#,
        )
        .unwrap();
        assert!(outputs[0].active && outputs[0].focused);
        assert_eq!(outputs[0].model.as_deref(), Some("0x08DF"));
        assert_eq!(outputs[0].serial, None);
        assert!(!outputs[1].active && !outputs[1].focused);
        let workspaces: Vec<WorkspaceInfo> =
            decode(br#"[{"num":1,"name":"1","focused":true,"output":"DP-1"}]"#).unwrap();
        assert!(workspaces[0].focused);
        assert_eq!(workspaces[0].output.as_deref(), Some("DP-1"));
    }
}
