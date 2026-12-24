//! `rwm daemon`: the resident process.
//!
//! One daemon runs per window-manager socket. It holds one event
//! subscription and one command connection to the window manager, shared by
//! every module, and under i3 an X connection while a module that needs one
//! is on; under sway the clipboard module holds a Wayland connection of its
//! own. It sleeps until the window manager, the display, its control socket
//! or a signal has something for it.
//!
//! Modules are switched on and off by the drop-in configuration, read at
//! start and again on every window-manager reload. With no module on, the
//! daemon exits.
//!
//! An in-place i3 restart closes every IPC connection; the daemon reconnects
//! to the same socket for as long as the i3 process lives, and the modules
//! carry their state over. When the window manager exits (i3 announces it,
//! sway just closes the socket), the daemon exits too.

use std::cell::RefCell;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::config::{self, Config};
use super::control::{self, Request};
use super::focus::{self, Focus, Link, Trigger};
use super::gestures::Gestures;
use super::hide_pointer::HidePointer;
use super::ipc::{self, CommandClient, Event, EventStream};
use super::runtime::{self, Instance};
use super::workspace_memory::WorkspaceMemory;
use super::x::XConnection;
use crate::cli::{self, Common};
use crate::clipboard::{Clipboard, Content};
use crate::logging;

const LOG: &str = "daemon";
/// How long to wait between attempts to reach a restarting i3.
const RECONNECT_INTERVAL: Duration = Duration::from_millis(50);
/// How long one attempt may take: a connection made to the old socket while
/// i3 re-executes is accepted and then reset.
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(1);
/// Only when the window manager's process cannot be watched: how long to
/// keep trying after i3 announced a restart, and after a disconnect it did
/// not announce.
const RESTART_TIMEOUT: Duration = Duration::from_secs(10);
const DISCONNECT_GRACE: Duration = Duration::from_secs(1);
/// The clipboard module starts over at most once in this long after its
/// Wayland connection ends.
const CLIPBOARD_RESTART_INTERVAL: Duration = Duration::from_secs(10);

const HELP: &str = "\
Usage: rwm daemon [--verbose]

Runs the resident window-manager helper for the i3 or sway instance named by
I3SOCK or SWAYSOCK (or, failing those, by the X root window). Modules are
switched on by TOML drop-ins in /usr/share/regolith/rwm/conf.d,
/etc/regolith/rwm/conf.d, $XDG_RUNTIME_DIR/regolith/rwm/<i3|sway>/conf.d and
$XDG_CONFIG_HOME/regolith/rwm/conf.d, read again on every window-manager
reload:

  [focus]             enabled, stay_in_workspace
  [workspace-memory]  enabled (i3 only)
  [gestures]          enabled (i3 only)
  [hide-pointer]      enabled (i3 only)
  [clipboard]         enabled, history_size

Options:
  --verbose      also log informational messages
  -h, --help     show this help
  -V, --version  show the version
";

/// `rwm daemon`.
pub fn main(args: &[String]) -> u8 {
    if let Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    let mut verbose = false;
    for arg in args {
        match arg.as_str() {
            "--verbose" => verbose = true,
            other => return cli::usage_error("daemon", &format!("unknown option '{other}'"), HELP),
        }
    }
    logging::init(verbose);
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            log::error!(target: LOG, "cannot start: {error}");
            return 1;
        }
    };
    tokio::task::LocalSet::new().block_on(&runtime, run())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wm {
    I3,
    Sway,
}

impl std::fmt::Display for Wm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Wm::I3 => "i3",
            Wm::Sway => "sway",
        })
    }
}

/// Both connections to the window manager.
struct Connection {
    client: Rc<CommandClient>,
    events: EventStream,
}

async fn connect(socket: &Path) -> io::Result<Connection> {
    // Subscribed before anything is read, so no change goes unseen.
    let events = EventStream::subscribe(socket, ipc::SUBSCRIPTIONS).await?;
    let client = Rc::new(CommandClient::connect(socket).await?);
    Ok(Connection { client, events })
}

/// Whether a process is still running; a zombie counts as gone.
fn process_alive(pid: i32) -> bool {
    if let Err(nix::errno::Errno::ESRCH) =
        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None)
    {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // The state follows the command name, which is in parentheses.
        Ok(stat) => !matches!(
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next()),
            Some("Z" | "X")
        ),
        Err(_) => true,
    }
}

/// Removes the control socket when the daemon ends.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Waiting for a restarting i3.
struct Reconnect {
    attempt: Option<JoinHandle<io::Result<Connection>>>,
    next_try: Instant,
    /// `None`: for as long as the window manager's process lives.
    give_up: Option<Instant>,
}

enum Step {
    Due,
    Finished(io::Result<Connection>),
}

async fn reconnect_step(reconnect: &mut Option<Reconnect>) -> Step {
    let Some(reconnect) = reconnect else {
        return std::future::pending().await;
    };
    match &mut reconnect.attempt {
        Some(attempt) => Step::Finished(
            attempt
                .await
                .unwrap_or_else(|error| Err(io::Error::other(error))),
        ),
        None => {
            tokio::time::sleep_until(reconnect.next_try).await;
            Step::Due
        }
    }
}

async fn next_event(events: &mut Option<EventStream>) -> Option<Event> {
    match events {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

async fn commands_closed(client: Option<&CommandClient>) {
    match client {
        Some(client) => client.closed().await,
        None => std::future::pending().await,
    }
}

async fn x_readable(x: Option<&XConnection>) {
    match x {
        Some(x) => x.readable().await,
        None => std::future::pending().await,
    }
}

async fn clipboard_stopped(clipboard: Option<&mut Clipboard>) {
    match clipboard {
        Some(clipboard) => clipboard.stopped().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Sends a swipe's command over the command connection.
fn run_gesture_command(client: Option<&Rc<CommandClient>>, command: String) {
    let Some(client) = client.cloned() else {
        log::warn!(target: "gestures", "not connected to the window manager; dropped: {command}");
        return;
    };
    tokio::task::spawn_local(async move {
        match client.command(&command).await {
            Ok(replies) => {
                if let Some(reply) = replies.iter().find(|reply| !reply.success) {
                    log::warn!(
                        target: "gestures",
                        "command failed: {command}: {}",
                        reply.error.as_deref().unwrap_or("")
                    );
                }
            }
            Err(error) => log::warn!(target: "gestures", "command failed: {command}: {error}"),
        }
    });
}

struct Daemon {
    wm: Wm,
    socket: PathBuf,
    runtime_dir: PathBuf,
    instance: Instance,
    /// The window manager's process, when the kernel reports it.
    wm_pid: Option<i32>,
    /// Counts connections, so that modules can tell them apart.
    generation: u64,
    /// `None` while the window manager cannot be reached.
    client: Option<Rc<CommandClient>>,
    /// The configuration in force.
    config: Config,
    focus: Option<Focus>,
    workspace_memory: Option<WorkspaceMemory>,
    gestures: Option<Gestures>,
    hide_pointer: Option<HidePointer>,
    clipboard: Option<Clipboard>,
    /// When the clipboard module last started over after its Wayland
    /// connection ended.
    clipboard_restarted: Option<Instant>,
    x: Option<XConnection>,
    /// Where signals and the control socket send toggles while focus is on.
    presses: PressSlot,
    /// A module found the command connection unusable; reconnect.
    link_failed: bool,
}

/// The focus module's [`Trigger`], shared with the tasks that receive
/// SIGUSR1 and control requests.
type PressSlot = Rc<RefCell<Option<Trigger>>>;

/// Requests a toggle through the slot; false when focus is off.
fn press(slot: &PressSlot) -> bool {
    let trigger = slot.borrow().clone();
    trigger.is_some_and(|trigger| trigger.press())
}

/// Why the connection to the window manager is being given up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lost {
    /// The event stream ended: the window manager closed it.
    Events,
    /// The command connection failed while the event stream stayed up.
    Commands,
}

impl Daemon {
    /// Reads the drop-ins, with the session's directory for this window
    /// manager.
    fn load_config(&self) -> Config {
        Config::load(Some(&config::session_dir(
            &self.runtime_dir,
            &self.wm.to_string(),
        )))
    }

    /// Whether any module is on for this window manager.
    fn any_module_on(&self) -> bool {
        self.config.focus.enabled
            || self.config.clipboard.enabled
            || (self.wm == Wm::I3
                && (self.config.workspace_memory
                    || self.config.gestures
                    || self.config.hide_pointer))
    }

    /// Whether the modules switched on need the X connection.
    fn wants_x(&self) -> bool {
        self.wm == Wm::I3
            && (self.config.workspace_memory
                || self.config.gestures
                || self.config.hide_pointer
                || self.config.clipboard.enabled)
    }

    fn link(&self) -> Option<Link> {
        self.client
            .as_ref()
            .map(|client| Link::new(self.generation, client.clone()))
    }

    /// Opens the X connection if a module wants it and it is not open (or
    /// has failed), and starts the gestures, hide-pointer and clipboard
    /// modules on it if they are on: the gesture grab, the hidden pointer and
    /// the clipboard selection live and die with the connection.
    fn ensure_x(&mut self) {
        if self.x.as_ref().is_some_and(XConnection::is_broken) {
            self.drop_x();
        }
        if self.x.is_none() {
            match XConnection::open() {
                Ok(x) => self.x = Some(x),
                Err(error) => log::warn!(target: LOG, "{error}"),
            }
        }
        if self.wm == Wm::I3 && self.config.gestures && self.gestures.is_none() {
            if let Some(x) = &self.x {
                self.gestures = Some(Gestures::start(x, &self.instance));
                log::info!(target: "gestures", "on");
            }
        }
        if self.wm == Wm::I3 && self.config.hide_pointer && self.hide_pointer.is_none() {
            if let Some(x) = &self.x {
                self.hide_pointer = Some(HidePointer::start(x, &self.instance));
                log::info!(target: "hide-pointer", "on");
            }
        }
        if self.wm == Wm::I3 && self.config.clipboard.enabled && self.clipboard.is_none() {
            if let Some(x) = &self.x {
                self.clipboard = Clipboard::start_x11(x, self.config.clipboard.history_size);
                if self.clipboard.is_some() {
                    log::info!(target: "clipboard", "on");
                }
            }
        }
    }

    /// Forgets the X connection and the modules that live on it.
    fn drop_x(&mut self) {
        self.x = None;
        self.gestures = None;
        self.hide_pointer = None;
        self.clipboard = None;
    }

    /// Switches modules on and off to match `config`.
    async fn apply_config(&mut self, config: Config) {
        let previous = std::mem::replace(&mut self.config, config.clone());
        if self.wm == Wm::Sway {
            if config.workspace_memory && !previous.workspace_memory {
                log::warn!(target: "workspace-memory", "not available under sway; it stays off");
            }
            if config.gestures && !previous.gestures {
                log::warn!(target: "gestures", "not available under sway; it stays off");
            }
            // Not a warning: a package that switches it on for i3 may be
            // installed next to the sway session, which hides the pointer
            // itself (seat hide_cursor).
            if config.hide_pointer && !previous.hide_pointer {
                log::info!(target: "hide-pointer", "i3 only; sway has seat hide_cursor");
            }
        }
        let want_memory = self.wm == Wm::I3 && config.workspace_memory;
        let want_gestures = self.wm == Wm::I3 && config.gestures;
        let want_hide_pointer = self.wm == Wm::I3 && config.hide_pointer;

        match (&self.focus, config.focus.enabled) {
            (None, true) => {
                let mut module = Focus::start(config.focus.stay_in_workspace, &self.runtime_dir);
                // The pid file is written already: accept toggles at once;
                // they wait for the window tree.
                *self.presses.borrow_mut() = Some(module.trigger());
                if let Some(link) = self.link() {
                    if let Err(error) = module.attach(link).await {
                        log::warn!(target: "focus", "cannot read the window tree: {error}");
                        self.link_failed = true;
                    }
                }
                self.focus = Some(module);
                log::info!(target: "focus", "on");
            }
            (Some(module), true) => module.set_stay_in_workspace(config.focus.stay_in_workspace),
            (Some(_), false) => {
                *self.presses.borrow_mut() = None;
                self.focus = None;
                log::info!(target: "focus", "off");
            }
            (None, false) => {}
        }

        if self.wants_x() {
            self.ensure_x();
        }

        match (&self.workspace_memory, want_memory) {
            (None, true) => {
                let mut module = WorkspaceMemory::new();
                if let Some(client) = &self.client {
                    module.update(client, self.x.as_ref(), true).await;
                }
                self.workspace_memory = Some(module);
                log::info!(target: "workspace-memory", "on");
            }
            (Some(_), false) => {
                self.workspace_memory = None;
                log::info!(target: "workspace-memory", "off");
            }
            _ => {}
        }

        // ensure_x() has started the gestures module if it is on.
        match (self.gestures.take(), want_gestures) {
            (None, true) => log::warn!(target: "gestures", "no X connection; no gestures"),
            (Some(module), false) => {
                module.stop(self.x.as_ref());
                log::info!(target: "gestures", "off");
            }
            (module, _) => self.gestures = module,
        }

        // ensure_x() has started the hide-pointer module if it is on.
        match (self.hide_pointer.take(), want_hide_pointer) {
            (None, true) => log::warn!(target: "hide-pointer", "no X connection; nothing hidden"),
            (Some(module), false) => {
                module.stop(self.x.as_ref());
                log::info!(target: "hide-pointer", "off");
            }
            (module, _) => self.hide_pointer = module,
        }

        // Under i3, ensure_x() has started the clipboard module if it is on
        // and the X connection is open.
        let history_size = config.clipboard.history_size;
        match (&mut self.clipboard, config.clipboard.enabled) {
            (None, true) => match self.wm {
                Wm::I3 if self.x.is_none() => {
                    log::warn!(target: "clipboard", "no X connection; no clipboard history");
                }
                // start_x11() failed and said why.
                Wm::I3 => {}
                Wm::Sway => {
                    self.clipboard = Clipboard::start_wayland(history_size);
                    if self.clipboard.is_some() {
                        log::info!(target: "clipboard", "on");
                    }
                }
            },
            (Some(module), true) => module.set_history_size(history_size),
            (Some(_), false) => {
                if let Some(module) = self.clipboard.take() {
                    module.stop(self.x.as_ref());
                }
                log::info!(target: "clipboard", "off");
            }
            (None, false) => {}
        }

        if !self.wants_x() && self.x.take().is_some() {
            log::info!(target: LOG, "closed the X connection");
        }
    }

    /// Handles the X events already received.
    fn drain_x(&mut self) {
        let Some(x) = &self.x else {
            return;
        };
        while let Some(event) = x.poll_event() {
            if let Some(gestures) = &mut self.gestures {
                if let Some(command) = gestures.on_event(x, &event) {
                    run_gesture_command(self.client.as_ref(), command);
                }
            }
            if let Some(hide_pointer) = &mut self.hide_pointer {
                hide_pointer.on_event(x, &event);
            }
            if let Some(clipboard) = &mut self.clipboard {
                clipboard.on_x_event(x, &event);
            }
        }
        if x.is_broken() {
            // The grab, the hidden pointer and the clipboard went with the
            // connection: start over on a new one.
            self.drop_x();
            // ensure_x() starts the modules on it again.
            if self.wants_x() {
                self.ensure_x();
            }
        }
    }

    /// The clipboard module's Wayland connection ended under it: start over
    /// on a new one, unless that was just tried.
    fn on_clipboard_stopped(&mut self) {
        self.clipboard = None;
        let now = Instant::now();
        if self
            .clipboard_restarted
            .is_some_and(|last| now < last + CLIPBOARD_RESTART_INTERVAL)
        {
            log::warn!(
                target: "clipboard",
                "the Wayland connection ended again; the module stays off until a reload"
            );
            return;
        }
        log::info!(target: "clipboard", "the Wayland connection ended; starting over");
        self.clipboard_restarted = Some(now);
        self.clipboard = Clipboard::start_wayland(self.config.clipboard.history_size);
    }

    /// A command handed content over for the clipboard.
    fn on_hand_over(&mut self, content: Content, reply: oneshot::Sender<control::Reply>) {
        match &mut self.clipboard {
            Some(clipboard) => clipboard.hand_over(self.x.as_ref(), content, reply),
            None => {
                let _ = reply.send(Err("the clipboard module is not enabled".into()));
            }
        }
    }

    async fn update_memory(&mut self, refresh_identities: bool) {
        if self.workspace_memory.is_none() {
            return;
        }
        if refresh_identities {
            self.ensure_x();
        }
        if let (Some(module), Some(client)) = (&mut self.workspace_memory, &self.client) {
            module
                .update(client, self.x.as_ref(), refresh_identities)
                .await;
        }
    }

    /// Handles one window-manager event; returns an exit status to leave
    /// with.
    async fn on_event(&mut self, event: Event, shutdown: &mut Option<String>) -> Option<u8> {
        match event {
            Event::Window { change, container } => {
                if let Some(focus) = &self.focus {
                    focus.on_window(&change, &container);
                }
                if change == "focus" {
                    self.update_memory(false).await;
                }
            }
            Event::Workspace { change, current } => {
                if let Some(focus) = &self.focus {
                    focus.on_workspace(&change, current.as_ref());
                }
                self.update_memory(false).await;
                if change == "reload" {
                    log::info!(target: LOG, "the window manager reloaded; reading the drop-ins again");
                    self.apply_config(self.load_config()).await;
                    if !self.any_module_on() {
                        log::warn!(target: LOG, "no module is enabled any more; exiting");
                        return Some(0);
                    }
                }
            }
            Event::Output => self.update_memory(true).await,
            Event::Binding { command } => {
                if focus::is_toggle_binding(&command) {
                    match &mut self.focus {
                        Some(focus) => focus.press(),
                        None => log::info!(target: "focus", "toggle ignored: the module is off"),
                    }
                }
            }
            Event::Shutdown { change } => {
                if change == "exit" {
                    log::info!(target: LOG, "the window manager is exiting");
                    return Some(0);
                }
                *shutdown = Some(change);
            }
            Event::Other => {}
        }
        None
    }

    /// `rwm gestures` handed over new bindings.
    fn on_new_bindings(&mut self) {
        if let (Some(gestures), Some(x)) = (&mut self.gestures, &self.x) {
            gestures.reload_bindings(x);
        }
        // Otherwise the bindings wait in their file until the module is
        // switched on.
    }

    /// `rwm hide-pointer` handed over new settings.
    fn on_new_hide_pointer_settings(&mut self) {
        if let (Some(module), Some(x)) = (&mut self.hide_pointer, &self.x) {
            module.reload_settings(x);
        }
        // Otherwise the settings wait in their file until the module is
        // switched on.
    }

    /// The connection has ended; returns an exit status if the window
    /// manager has gone, or how to wait for it.
    fn on_lost(&mut self, cause: Lost, shutdown: Option<&str>) -> Result<Reconnect, u8> {
        if let Some(focus) = &mut self.focus {
            focus.detach();
        }
        self.client = None;
        self.link_failed = false;
        if cause == Lost::Events && self.wm == Wm::Sway {
            // sway closes the socket when it exits; it never restarts.
            log::info!(target: LOG, "sway closed the connection");
            return Err(0);
        }
        if let Some(pid) = self.wm_pid {
            if !process_alive(pid) {
                log::info!(target: LOG, "{} has exited", self.wm);
                return Err(0);
            }
        }
        match cause {
            Lost::Events => log::info!(target: LOG, "i3 is restarting; reconnecting"),
            Lost::Commands => {
                log::warn!(target: LOG, "the command connection failed; reconnecting")
            }
        }
        let give_up = match (self.wm_pid, shutdown) {
            (Some(_), _) => None,
            (None, Some("restart")) => Some(Instant::now() + RESTART_TIMEOUT),
            (None, _) => Some(Instant::now() + DISCONNECT_GRACE),
        };
        Ok(Reconnect {
            attempt: None,
            next_try: Instant::now(),
            give_up,
        })
    }

    /// Back on a new connection after an i3 restart.
    async fn on_reconnected(&mut self, client: Rc<CommandClient>) {
        self.generation += 1;
        self.client = Some(client);
        log::info!(target: LOG, "reconnected to i3");
        let link = self.link();
        if let (Some(focus), Some(link)) = (&mut self.focus, link) {
            if let Err(error) = focus.attach(link).await {
                log::warn!(target: "focus", "cannot read the window tree: {error}");
                self.link_failed = true;
            }
        }
        if let Some(module) = &mut self.workspace_memory {
            module.attach();
        }
        self.update_memory(true).await;
        // i3 read its configuration again; so do the modules.
        self.apply_config(self.load_config()).await;
    }
}

async fn run() -> u8 {
    // With every module off there is nothing to serve: end before looking
    // for the window manager or opening anything, so this works even when
    // none is reachable. The session's directory is read once the window
    // manager is known.
    if !Config::load(None).any_enabled() {
        log::warn!(target: LOG, "no module is enabled; exiting");
        return 0;
    }
    let socket = match ipc::find_socket() {
        Ok(socket) => socket,
        Err(error) => {
            log::error!(target: LOG, "{error}");
            return 1;
        }
    };
    let runtime_dir = match runtime::runtime_dir() {
        Ok(dir) => dir,
        Err(error) => {
            log::error!(target: LOG, "{error}");
            return 1;
        }
    };
    let instance = Instance::new(&runtime_dir, &socket);
    if let Err(error) = instance.create_dir() {
        log::error!(target: LOG, "cannot create the runtime directory: {error}");
        return 1;
    }
    let _lock = match instance.lock() {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            log::info!(
                target: LOG,
                "another rwm daemon already serves {}; leaving it be",
                socket.display()
            );
            return 0;
        }
        Err(error) => {
            log::error!(target: LOG, "cannot take the daemon lock: {error}");
            return 1;
        }
    };

    // Before any module can publish the process id.
    let signals = [
        SignalKind::user_defined1(),
        SignalKind::terminate(),
        SignalKind::interrupt(),
        SignalKind::hangup(),
    ]
    .map(signal);
    let [Ok(mut press_signal), Ok(mut term_signal), Ok(mut int_signal), Ok(mut hup_signal)] =
        signals
    else {
        log::error!(target: LOG, "cannot handle signals");
        return 1;
    };

    // Toggles from SIGUSR1 and the control socket are taken in tasks of
    // their own, so they are noted when they arrive even while the main
    // loop waits on the window manager.
    let presses: PressSlot = Rc::default();
    let slot = presses.clone();
    tokio::task::spawn_local(async move {
        while press_signal.recv().await.is_some() {
            if !press(&slot) {
                log::info!(target: "focus", "SIGUSR1 ignored: the module is off");
            }
        }
    });
    let (requests, mut pending) = mpsc::unbounded_channel::<control::Pending>();
    let (new_bindings, mut bindings_ready) = mpsc::unbounded_channel();
    let (new_hide_pointer, mut hide_pointer_ready) = mpsc::unbounded_channel();
    let (hand_overs, mut handed_over) = mpsc::unbounded_channel();
    let slot = presses.clone();
    tokio::task::spawn_local(async move {
        while let Some((request, reply)) = pending.recv().await {
            let answer = match request {
                Request::Focus if press(&slot) => Ok(()),
                Request::Focus => Err("the focus module is not enabled".into()),
                Request::Gestures => {
                    // The bindings are in their file already.
                    let _ = new_bindings.send(());
                    Ok(())
                }
                Request::HidePointer => {
                    // The settings are in their file already.
                    let _ = new_hide_pointer.send(());
                    Ok(())
                }
                Request::Clipboard(content) => {
                    // The main loop answers, once the module owns the
                    // clipboard.
                    let _ = hand_overs.send((content, reply));
                    continue;
                }
            };
            let _ = reply.send(answer);
        }
    });
    if let Err(error) = control::serve(&instance.control_socket(), requests) {
        log::error!(
            target: LOG,
            "cannot listen on {}: {error}",
            instance.control_socket().display()
        );
        return 1;
    }
    let _control_socket = RemoveOnDrop(instance.control_socket());

    let connection = match connect(&socket).await {
        Ok(connection) => connection,
        Err(error) => {
            log::error!(
                target: LOG,
                "cannot connect to the window manager at {}: {error}",
                socket.display()
            );
            return 1;
        }
    };
    let version = match connection.client.get_version().await {
        Ok(version) => version,
        Err(error) => {
            log::error!(target: LOG, "the window manager does not answer: {error}");
            return 1;
        }
    };
    let wm = match version.variant.as_deref() {
        Some("sway") => Wm::Sway,
        _ => Wm::I3,
    };
    log::info!(
        target: LOG,
        "serving {wm} {} at {}",
        version.human_readable,
        socket.display()
    );

    let mut daemon = Daemon {
        wm,
        socket,
        runtime_dir,
        instance,
        wm_pid: connection.client.peer_pid(),
        generation: 1,
        client: Some(connection.client),
        config: Config::default(),
        focus: None,
        workspace_memory: None,
        gestures: None,
        hide_pointer: None,
        clipboard: None,
        clipboard_restarted: None,
        x: None,
        presses,
        link_failed: false,
    };
    let mut events = Some(connection.events);
    // Read again, now with the session's directory for this window manager.
    let config = daemon.load_config();
    daemon.apply_config(config).await;
    // Only modules this window manager cannot host were on.
    if !daemon.any_module_on() {
        log::warn!(target: LOG, "no module is enabled; exiting");
        return 0;
    }

    let mut shutdown: Option<String> = None;
    let mut reconnect: Option<Reconnect> = None;
    loop {
        daemon.drain_x();
        if daemon.link_failed && reconnect.is_none() {
            events = None;
            match daemon.on_lost(Lost::Commands, None) {
                Ok(wait) => reconnect = Some(wait),
                Err(status) => return status,
            }
        }
        let gestures_deadline = daemon.gestures.as_ref().and_then(Gestures::deadline);
        let hide_pointer_deadline = daemon.hide_pointer.as_ref().and_then(HidePointer::deadline);
        let clipboard_deadline = daemon.clipboard.as_ref().and_then(Clipboard::deadline);
        // One value per loop turn, consumed at once: boxing the event would
        // only add an allocation per event.
        #[allow(clippy::large_enum_variant)]
        enum Input {
            Event(Event),
            Lost(Lost),
            X,
            NewBindings,
            NewHidePointerSettings,
            HandOver(Content, oneshot::Sender<control::Reply>),
            Terminate(&'static str),
            GesturesDeadline,
            HidePointerDeadline,
            ClipboardDeadline,
            ClipboardStopped,
            Reconnect(Step),
        }
        let input = tokio::select! {
            event = next_event(&mut events) => match event {
                Some(event) => Input::Event(event),
                None => Input::Lost(Lost::Events),
            },
            () = commands_closed(daemon.client.as_deref()) => Input::Lost(Lost::Commands),
            () = x_readable(daemon.x.as_ref()) => Input::X,
            Some(()) = bindings_ready.recv() => Input::NewBindings,
            Some(()) = hide_pointer_ready.recv() => Input::NewHidePointerSettings,
            Some((content, reply)) = handed_over.recv() => Input::HandOver(content, reply),
            _ = term_signal.recv() => Input::Terminate("SIGTERM"),
            _ = int_signal.recv() => Input::Terminate("SIGINT"),
            _ = hup_signal.recv() => Input::Terminate("SIGHUP"),
            () = sleep_until(gestures_deadline) => Input::GesturesDeadline,
            () = sleep_until(hide_pointer_deadline) => Input::HidePointerDeadline,
            () = sleep_until(clipboard_deadline) => Input::ClipboardDeadline,
            () = clipboard_stopped(daemon.clipboard.as_mut()) => Input::ClipboardStopped,
            step = reconnect_step(&mut reconnect) => Input::Reconnect(step),
        };
        match input {
            Input::Event(event) => {
                if let Some(status) = daemon.on_event(event, &mut shutdown).await {
                    return status;
                }
            }
            Input::Lost(cause) => {
                events = None;
                match daemon.on_lost(cause, shutdown.take().as_deref()) {
                    Ok(wait) => reconnect = Some(wait),
                    Err(status) => return status,
                }
            }
            Input::X => {}
            Input::NewBindings => daemon.on_new_bindings(),
            Input::NewHidePointerSettings => daemon.on_new_hide_pointer_settings(),
            Input::HandOver(content, reply) => daemon.on_hand_over(content, reply),
            Input::Terminate(name) => {
                log::info!(target: LOG, "{name}; exiting");
                return 0;
            }
            Input::GesturesDeadline => {
                if let (Some(gestures), Some(x)) = (&mut daemon.gestures, &daemon.x) {
                    gestures.on_deadline(x);
                }
            }
            Input::HidePointerDeadline => {
                if let (Some(module), Some(x)) = (&mut daemon.hide_pointer, &daemon.x) {
                    module.on_deadline(x);
                }
            }
            Input::ClipboardDeadline => {
                if let Some(clipboard) = &mut daemon.clipboard {
                    clipboard.on_deadline(daemon.x.as_ref());
                }
            }
            Input::ClipboardStopped => daemon.on_clipboard_stopped(),
            Input::Reconnect(Step::Due) => {
                let Some(wait) = &mut reconnect else {
                    continue;
                };
                if daemon.wm_pid.is_some_and(|pid| !process_alive(pid))
                    || wait.give_up.is_some_and(|limit| Instant::now() >= limit)
                {
                    log::info!(target: LOG, "i3 has exited");
                    return 0;
                }
                let socket = daemon.socket.clone();
                wait.attempt = Some(tokio::task::spawn_local(async move {
                    tokio::time::timeout(ATTEMPT_TIMEOUT, connect(&socket))
                        .await
                        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
                }));
            }
            Input::Reconnect(Step::Finished(result)) => {
                let Some(wait) = &mut reconnect else {
                    continue;
                };
                wait.attempt = None;
                let connection = result.and_then(|connection| {
                    let pid = connection.client.peer_pid();
                    if daemon.wm_pid.is_some() && pid != daemon.wm_pid {
                        Err(io::Error::other("another process answers on the socket"))
                    } else {
                        Ok(connection)
                    }
                });
                match connection {
                    Ok(connection) => {
                        reconnect = None;
                        events = Some(connection.events);
                        daemon.on_reconnected(connection.client).await;
                        if !daemon.any_module_on() {
                            log::warn!(target: LOG, "no module is enabled any more; exiting");
                            return 0;
                        }
                    }
                    Err(error) => {
                        log::info!(target: LOG, "i3 does not answer yet: {error}");
                        wait.next_try = Instant::now() + RECONNECT_INTERVAL;
                    }
                }
            }
        }
    }
}
