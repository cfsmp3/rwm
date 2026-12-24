//! The `gestures` module (i3 only): touchpad swipes run window-manager
//! commands, as `bindgesture` does in sway.
//!
//! `rwm gestures` takes the swipe bindings with the grammar of the
//! `regolith-i3-touchpad-gestures` helper it replaces and hands them to the
//! daemon through a file next to the daemon's control socket: written first,
//! then announced, so the daemon finds them whichever of the two starts
//! first. The daemon holds a passive grab on XInput 2.4 swipe gestures over
//! the root window for all master devices, decides each completed swipe's
//! direction by the axis the fingers moved furthest along, and sends the
//! bound command over its command connection.
//!
//! The grab is owned through the display selection the Python helper used,
//! so starting the module where that helper runs makes it exit and release
//! its grab, and a helper started later takes the swipes over in turn.
//!
//! The module takes the selection and the grab only while at least one swipe
//! is bound to a command. Until `rwm gestures` has handed bindings over, it
//! leaves the swipes, and a helper that holds them, alone.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use x11rb::connection::{Connection as _, RequestConnection as _};
use x11rb::errors::ReplyOrIdError;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{
    self, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::{CURRENT_TIME, NONE};

use super::control::{self, Request, RequestError};
use super::ipc;
use super::is_py_space;
use super::runtime::{self, Instance};
use super::x::XConnection;
use crate::{cli, logging};

const LOG: &str = "gestures";
/// How long a takeover waits for the previous owner to release its grab.
const TAKEOVER_TIMEOUT: Duration = Duration::from_secs(3);
/// How long `rwm gestures` waits for the daemon.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(1);

const HELP: &str = "\
Usage: rwm gestures [--variable NAME=VALUE]... 'swipe:<fingers>:<direction>=<command>'...

Hands touchpad swipe bindings for i3 to the rwm daemon serving this window
manager, then exits. When a bound swipe completes, the daemon sends its command
to i3 over its own connection. A daemon that is not running yet picks the
bindings up when it starts. Each run replaces the previous bindings; run it
with exec_always, so that i3 hands them over again when it restarts.

Each swipe argument binds a swipe with 3 or more fingers in one direction
(left, right, up or down) to an i3 command, as
`bindgesture --exact swipe:<fingers>:<direction>` does in sway. The direction
is the axis the fingers moved furthest along; cancelled swipes are ignored.

The daemon's gestures module must be on ([gestures] enabled = true in a
drop-in). It takes the swipes only while at least one of them is bound to a
command. Swipes come from the X server (XInput 2.4 gesture events, Xorg 21.1
and later with the libinput driver), so no access to the input devices is
needed.

Options:
  --variable NAME=VALUE  replace $NAME in the commands with VALUE (longest
                         names first), for values i3 does not expand itself,
                         such as a set_from_resource default
  -h, --help             show this help
  -V, --version          show the version
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn parse(text: &str) -> Option<Direction> {
        match text {
            "left" => Some(Direction::Left),
            "right" => Some(Direction::Right),
            "up" => Some(Direction::Up),
            "down" => Some(Direction::Down),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Direction::Left => "left",
            Direction::Right => "right",
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }

    /// The direction of a swipe from its summed motion: the axis the fingers
    /// moved furthest along, vertical on a tie.
    pub fn of_motion(dx: f64, dy: f64) -> Option<Direction> {
        if dx == 0.0 && dy == 0.0 {
            None
        } else if dx.abs() > dy.abs() {
            Some(if dx > 0.0 {
                Direction::Right
            } else {
                Direction::Left
            })
        } else {
            Some(if dy > 0.0 {
                Direction::Down
            } else {
                Direction::Up
            })
        }
    }
}

/// Bound commands by finger count and direction.
pub type Bindings = HashMap<(u64, Direction), String>;

/// A string as Python's `repr` shows it, for messages worded like the
/// helper's.
fn py_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if (c as u32) < 0x20 || c as u32 == 0x7f => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `swipe:3:left=workspace next` -> `((3, Left), "workspace next")`.
fn parse_binding(arg: &str) -> Result<((u64, Direction), String), String> {
    let invalid = || {
        format!(
            "not a swipe binding: {} \
             (expected swipe:<fingers>:<left|right|up|down>=<command>)",
            py_repr(arg)
        )
    };
    let (gesture, command) = arg.split_once('=').ok_or_else(invalid)?;
    let parts: Vec<&str> = gesture.trim_matches(is_py_space).split(':').collect();
    let [kind, fingers, direction] = parts[..] else {
        return Err(invalid());
    };
    if kind != "swipe" || fingers.is_empty() || !fingers.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    // A count too large for u64 cannot match any touchpad either.
    let fingers = fingers.parse::<u64>().unwrap_or(u64::MAX);
    let direction = Direction::parse(direction).ok_or_else(invalid)?;
    if fingers < 3 {
        return Err(invalid());
    }
    Ok((
        (fingers, direction),
        command.trim_matches(is_py_space).to_string(),
    ))
}

/// Parses the arguments; returns the bindings with their variables
/// expanded.
fn parse_args(args: &[String]) -> Result<Bindings, String> {
    let mut bindings = Bindings::new();
    // In order of first appearance, as a Python dict keeps them.
    let mut variables: Vec<(String, String)> = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        if arg == "--variable" || arg.starts_with("--variable=") {
            let value = match arg.split_once('=') {
                Some((_, value)) => value.to_string(),
                None => args.next().cloned().unwrap_or_default(),
            };
            let (name, value) = match value.split_once('=') {
                Some((name, value)) if !name.is_empty() => (name.to_string(), value.to_string()),
                Some((_, value)) => return Err(not_a_variable(value)),
                None => return Err(not_a_variable("")),
            };
            match variables.iter_mut().find(|(known, _)| *known == name) {
                Some(entry) => entry.1 = value,
                None => variables.push((name, value)),
            }
        } else {
            let (gesture, command) = parse_binding(arg)?;
            bindings.insert(gesture, command);
        }
    }
    for command in bindings.values_mut() {
        *command = expand(command, &variables);
    }
    Ok(bindings)
}

pub(super) fn not_a_variable(value: &str) -> String {
    format!("not a variable: {} (expected NAME=VALUE)", py_repr(value))
}

/// Replaces `$NAME` with its value, longest names first (as i3 and sway do).
pub(super) fn expand(command: &str, variables: &[(String, String)]) -> String {
    let mut order: Vec<&(String, String)> = variables.iter().collect();
    order.sort_by_key(|(name, _)| std::cmp::Reverse(name.chars().count()));
    let mut command = command.to_string();
    for (name, value) in order {
        command = command.replace(&format!("${name}"), value);
    }
    command
}

/// The bindings as `rwm gestures` hands them to the daemon.
#[derive(Debug, Default, Serialize, Deserialize)]
struct BindingFile {
    bindings: Vec<FileBinding>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FileBinding {
    fingers: u64,
    direction: String,
    command: String,
}

impl BindingFile {
    fn from_bindings(bindings: &Bindings) -> BindingFile {
        let mut entries: Vec<FileBinding> = bindings
            .iter()
            .map(|((fingers, direction), command)| FileBinding {
                fingers: *fingers,
                direction: direction.as_str().to_string(),
                command: command.clone(),
            })
            .collect();
        entries.sort_by(|a, b| (a.fingers, &a.direction).cmp(&(b.fingers, &b.direction)));
        BindingFile { bindings: entries }
    }

    fn into_bindings(self) -> Bindings {
        self.bindings
            .into_iter()
            .filter_map(|binding| {
                let direction = Direction::parse(&binding.direction)?;
                Some(((binding.fingers, direction), binding.command))
            })
            .collect()
    }
}

/// Reads the bindings `rwm gestures` handed over, if any.
fn load_bindings(path: &Path) -> Bindings {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            log::info!(target: LOG, "no swipe bindings yet (rwm gestures has not run)");
            return Bindings::new();
        }
        Err(error) => {
            log::warn!(target: LOG, "cannot read {}: {error}", path.display());
            return Bindings::new();
        }
    };
    match serde_json::from_slice::<BindingFile>(&text) {
        Ok(file) => file.into_bindings(),
        Err(error) => {
            log::warn!(target: LOG, "cannot read {}: {error}", path.display());
            Bindings::new()
        }
    }
}

/// `rwm gestures`.
pub fn client_main(args: &[String]) -> u8 {
    if args.is_empty() {
        return cli::usage_error("gestures", "no swipe bindings given", HELP);
    }
    if let cli::Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    let bindings = match parse_args(args) {
        Ok(bindings) => bindings,
        Err(message) => {
            logging::eprint_lines("gestures", &message);
            return cli::USAGE_ERROR;
        }
    };
    let fail = |message: String| {
        logging::eprint_lines("gestures", &message);
        1
    };
    let socket = match ipc::find_socket() {
        Ok(socket) => socket,
        Err(error) => return fail(error),
    };
    let runtime_dir = match runtime::runtime_dir() {
        Ok(dir) => dir,
        Err(error) => return fail(error),
    };
    let instance = Instance::new(&runtime_dir, &socket);
    let file = instance.gestures_file();
    let contents = match serde_json::to_vec(&BindingFile::from_bindings(&bindings)) {
        Ok(contents) => contents,
        Err(error) => return fail(error.to_string()),
    };
    if let Err(error) = instance
        .create_dir()
        .and_then(|()| runtime::write_atomically(&file, &contents, 0o600))
    {
        return fail(format!("cannot write {}: {error}", file.display()));
    }
    match control::send(
        &instance.control_socket(),
        Request::Gestures,
        CLIENT_TIMEOUT,
    ) {
        // Without a daemon, the next one reads the file when it starts.
        Ok(()) | Err(RequestError::NoDaemon) => 0,
        Err(RequestError::Refused(message)) => fail(message),
        Err(RequestError::Failed(error)) => fail(format!("cannot reach the rwm daemon: {error}")),
    }
}

/// Where the module stands with the swipe grab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grab {
    /// Holding the grab.
    Held,
    /// Took the selection over; waiting for the previous owner to exit.
    Waiting {
        previous: xproto::Window,
        until: Instant,
    },
    /// Another program took the selection; swipes are its business.
    Yielded,
    /// No grab is possible (no XInput 2.4, or the grab is held elsewhere).
    Unavailable,
    /// No swipe is bound to a command: the module holds neither the
    /// selection nor the grab.
    Idle,
}

/// A swipe in progress: its finger count and summed motion.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Swipe {
    fingers: u64,
    dx: f64,
    dy: f64,
}

/// The running module.
pub struct Gestures {
    file: std::path::PathBuf,
    bindings: Bindings,
    /// The swipe whose begin event this module saw, until it ends.
    swipe: Option<Swipe>,
    selection: xproto::Atom,
    /// The window that owns the selection, while it does.
    window: Option<xproto::Window>,
    grab: Grab,
}

impl Gestures {
    pub fn start(x: &XConnection, instance: &Instance) -> Gestures {
        let mut gestures = Gestures {
            file: instance.gestures_file(),
            bindings: Bindings::new(),
            swipe: None,
            selection: NONE,
            window: None,
            grab: Grab::Idle,
        };
        gestures.bindings = load_bindings(&gestures.file);
        if any_bound(&gestures.bindings) {
            gestures.take_over(x);
        } else {
            log::info!(target: LOG, "no swipe is bound; leaving the touchpad swipes alone");
        }
        gestures
    }

    /// Reads the bindings again after `rwm gestures` ran, and takes the
    /// swipes back if another program had taken them. With no swipe bound
    /// to a command any more, lets go of them.
    pub fn reload_bindings(&mut self, x: &XConnection) {
        self.bindings = load_bindings(&self.file);
        log::info!(target: LOG, "{} swipe bindings", self.bindings.len());
        if !any_bound(&self.bindings) {
            if self.grab != Grab::Idle {
                log::info!(target: LOG, "no swipe is bound; letting go of the touchpad swipes");
                self.release(x);
                self.grab = Grab::Idle;
            }
            return;
        }
        if matches!(self.grab, Grab::Yielded | Grab::Unavailable | Grab::Idle) {
            self.take_over(x);
        }
    }

    /// When the module next has to look at the grab without an event.
    pub fn deadline(&self) -> Option<Instant> {
        match self.grab {
            Grab::Waiting { until, .. } => Some(until),
            _ => None,
        }
    }

    /// The takeover wait has run out: one last attempt.
    pub fn on_deadline(&mut self, x: &XConnection) {
        if let Grab::Waiting { .. } = self.grab {
            self.grab = if self.try_grab(x) {
                Grab::Held
            } else {
                log::warn!(target: LOG, "touchpad swipes are grabbed by another program");
                Grab::Unavailable
            };
        }
    }

    fn take_over(&mut self, x: &XConnection) {
        self.grab = match self.claim(x) {
            Ok(grab) => grab,
            // A refused request leaves the connection usable.
            Err(ReplyOrIdError::X11Error(error)) => {
                log::warn!(target: LOG, "cannot take the touchpad swipes: {error:?}");
                Grab::Unavailable
            }
            Err(error) => {
                x.fail(&error);
                Grab::Unavailable
            }
        };
    }

    /// Takes the selection and the grab.
    fn claim(&mut self, x: &XConnection) -> Result<Grab, ReplyOrIdError> {
        let conn = x.conn();
        if conn
            .extension_information(xinput::X11_EXTENSION_NAME)?
            .is_none()
        {
            log::warn!(target: LOG, "the X server has no XInput extension; no gestures");
            return Ok(Grab::Unavailable);
        }
        let version = conn.xinput_xi_query_version(2, 4)?.reply()?;
        if (version.major_version, version.minor_version) < (2, 4) {
            log::warn!(
                target: LOG,
                "the X server has XInput {}.{}; touchpad gestures need 2.4 (Xorg 21.1 or later)",
                version.major_version,
                version.minor_version
            );
            return Ok(Grab::Unavailable);
        }
        let name = format!("_REGOLITH_I3_TOUCHPAD_GESTURES_S{}", x.screen());
        self.selection = conn.intern_atom(false, name.as_bytes())?.reply()?.atom;
        let window = match self.window {
            Some(window) => window,
            None => {
                let window = conn.generate_id()?;
                conn.create_window(
                    x11rb::COPY_DEPTH_FROM_PARENT,
                    window,
                    x.root(),
                    -1,
                    -1,
                    1,
                    1,
                    0,
                    WindowClass::INPUT_OUTPUT,
                    x11rb::COPY_FROM_PARENT,
                    &CreateWindowAux::new().background_pixel(0).border_pixel(0),
                )?
                .check()?;
                self.window = Some(window);
                window
            }
        };
        let previous = conn.get_selection_owner(self.selection)?.reply()?.owner;
        let replaced = previous != NONE && previous != window;
        if replaced {
            // Its window goes when the previous owner exits, which also
            // releases its grab.
            let watch = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
            if conn
                .change_window_attributes(previous, &watch)?
                .check()
                .is_err()
            {
                log::info!(target: LOG, "the previous owner has already gone");
            }
        }
        conn.set_selection_owner(window, self.selection, CURRENT_TIME)?
            .check()?;
        if conn.get_selection_owner(self.selection)?.reply()?.owner != window {
            log::warn!(target: LOG, "could not take over from the running instance");
            return Ok(Grab::Unavailable);
        }
        if replaced {
            log::info!(target: LOG, "took over the touchpad swipes from a running instance");
        }
        if self.try_grab(x) {
            return Ok(Grab::Held);
        }
        if replaced {
            return Ok(Grab::Waiting {
                previous,
                until: Instant::now() + TAKEOVER_TIMEOUT,
            });
        }
        log::warn!(target: LOG, "touchpad swipes are grabbed by another program");
        Ok(Grab::Unavailable)
    }

    /// The passive grab on swipes over the root window, for all master
    /// devices and any modifiers.
    fn try_grab(&self, x: &XConnection) -> bool {
        let mask = swipe_mask();
        let result = x
            .conn()
            .xinput_xi_passive_grab_device(
                CURRENT_TIME,
                x.root(),
                NONE,
                0,
                xinput::Device::ALL_MASTER,
                xinput::GrabType::GESTURE_SWIPE_BEGIN,
                xinput::GrabMode22::ASYNC,
                xproto::GrabMode::ASYNC,
                xinput::GrabOwner::NO_OWNER,
                &mask,
                &[u32::from(xinput::ModifierMask::ANY)],
            )
            .map_err(|error| error.to_string())
            .and_then(|cookie| cookie.reply().map_err(|error| error.to_string()));
        match result {
            Ok(reply) => reply.modifiers.is_empty(),
            Err(error) => {
                log::info!(target: LOG, "cannot grab touchpad swipes: {error}");
                false
            }
        }
    }

    /// Handles one X event; returns the command a completed swipe is bound
    /// to.
    pub fn on_event(&mut self, x: &XConnection, event: &Event) -> Option<String> {
        if let Some((phase, dx, dy)) = swipe_phase(event) {
            if self.grab != Grab::Held {
                // Queued before another program took the swipes over, or
                // before this module held the grab: whatever swipe was under
                // way is not this module's.
                self.swipe = None;
                return None;
            }
            let done = track(&mut self.swipe, phase, dx, dy)?;
            return self.command_for(done);
        }
        match event {
            Event::SelectionClear(clear)
                if clear.selection == self.selection && Some(clear.owner) == self.window =>
            {
                log::warn!(target: LOG, "another program took over the touchpad swipes");
                self.release(x);
                self.grab = Grab::Yielded;
                None
            }
            Event::DestroyNotify(destroyed) => {
                if let Grab::Waiting { previous, .. } = self.grab {
                    if destroyed.window == previous && self.try_grab(x) {
                        self.grab = Grab::Held;
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// The command a completed swipe is bound to.
    fn command_for(&self, swipe: Swipe) -> Option<String> {
        let direction = Direction::of_motion(swipe.dx, swipe.dy)?;
        self.bindings
            .get(&(swipe.fingers, direction))
            .filter(|command| !command.is_empty())
            .cloned()
    }

    /// Lets go of the grab and the selection.
    fn release(&mut self, x: &XConnection) {
        self.swipe = None;
        let conn = x.conn();
        if self.grab == Grab::Held {
            let _ = conn.xinput_xi_passive_ungrab_device(
                x.root(),
                0,
                xinput::Device::ALL_MASTER,
                xinput::GrabType::GESTURE_SWIPE_BEGIN,
                &[u32::from(xinput::ModifierMask::ANY)],
            );
        }
        if let Some(window) = self.window.take() {
            let _ = conn.destroy_window(window);
        }
        let _ = conn.flush();
    }

    /// Switches the module off.
    pub fn stop(mut self, x: Option<&XConnection>) {
        if let Some(x) = x {
            self.release(x);
        }
    }
}

/// Whether any swipe is bound to a command.
fn any_bound(bindings: &Bindings) -> bool {
    bindings.values().any(|command| !command.is_empty())
}

/// Which swipe event arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// A swipe begins, with this many fingers.
    Begin(u64),
    Update,
    End {
        cancelled: bool,
    },
}

/// A swipe event's phase and motion; `None` for any other event.
fn swipe_phase(event: &Event) -> Option<(Phase, f64, f64)> {
    let (phase, swipe_dx, swipe_dy) = match event {
        Event::XinputGestureSwipeBegin(swipe) => (
            Phase::Begin(u64::from(swipe.detail)),
            swipe.delta_x,
            swipe.delta_y,
        ),
        Event::XinputGestureSwipeUpdate(swipe) => (Phase::Update, swipe.delta_x, swipe.delta_y),
        Event::XinputGestureSwipeEnd(swipe) => {
            let cancelled = u32::from(swipe.flags)
                & u32::from(xinput::GestureSwipeEventFlags::GESTURE_SWIPE_CANCELLED)
                != 0;
            (Phase::End { cancelled }, swipe.delta_x, swipe.delta_y)
        }
        _ => return None,
    };
    Some((phase, fixed(swipe_dx), fixed(swipe_dy)))
}

/// Adds one swipe event's motion to the swipe in progress; returns the swipe
/// a completed (not cancelled) end event finishes.
///
/// Update and end events without a begin event this module saw (the grab
/// became its own mid-swipe) belong to no swipe and are ignored, so they
/// cannot add to an earlier swipe's motion.
fn track(current: &mut Option<Swipe>, phase: Phase, dx: f64, dy: f64) -> Option<Swipe> {
    match phase {
        Phase::Begin(fingers) => {
            *current = Some(Swipe { fingers, dx, dy });
            None
        }
        Phase::Update => {
            if let Some(swipe) = current {
                swipe.dx += dx;
                swipe.dy += dy;
            }
            None
        }
        Phase::End { cancelled } => {
            let mut swipe = current.take()?;
            swipe.dx += dx;
            swipe.dy += dy;
            (!cancelled).then_some(swipe)
        }
    }
}

/// The event mask for swipe begin, update and end.
fn swipe_mask() -> [u32; 2] {
    let mut mask = [0u32; 2];
    for event in [
        xinput::GESTURE_SWIPE_BEGIN_EVENT,
        xinput::GESTURE_SWIPE_UPDATE_EVENT,
        xinput::GESTURE_SWIPE_END_EVENT,
    ] {
        let event = usize::from(event);
        mask[event / 32] |= 1 << (event % 32);
    }
    mask
}

fn fixed(value: xinput::Fp1616) -> f64 {
    f64::from(value) / 65536.0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn bindings_parse_and_expand_longest_names_first() {
        let bindings = parse_args(&strings(&[
            "--variable",
            "a=short",
            "--variable=ab=long",
            "swipe:3:left= workspace $ab $a ",
            "swipe:04:up=exec x",
            "swipe:3:left=workspace $ab $a",
        ]))
        .unwrap();
        assert_eq!(bindings[&(3, Direction::Left)], "workspace long short");
        assert_eq!(bindings[&(4, Direction::Up)], "exec x");
        assert_eq!(bindings.len(), 2);
    }

    #[test]
    fn bad_arguments_are_refused() {
        for bad in [
            "swipe:2:left=x",
            "swipe:3:sideways=x",
            "pinch:3:left=x",
            "swipe:3:left",
            "swipe:x:left=x",
            "swipe::left=x",
            "swipe:3:left:x=y",
        ] {
            let error = parse_args(&strings(&[bad])).unwrap_err();
            assert!(error.starts_with("not a swipe binding: "), "{bad}: {error}");
        }
        assert_eq!(
            parse_args(&strings(&["--variable"])).unwrap_err(),
            "not a variable: '' (expected NAME=VALUE)"
        );
        assert_eq!(
            parse_args(&strings(&["--variable", "=x"])).unwrap_err(),
            "not a variable: 'x' (expected NAME=VALUE)"
        );
    }

    #[test]
    fn errors_quote_like_python() {
        assert_eq!(py_repr("it's"), "\"it's\"");
        assert_eq!(py_repr("a\"b'c"), "'a\"b\\'c'");
        assert_eq!(py_repr("tab\there"), "'tab\\there'");
    }

    #[test]
    fn directions_follow_the_longer_axis() {
        assert_eq!(Direction::of_motion(0.0, 0.0), None);
        assert_eq!(Direction::of_motion(5.0, -4.0), Some(Direction::Right));
        assert_eq!(Direction::of_motion(-5.0, 4.0), Some(Direction::Left));
        assert_eq!(Direction::of_motion(3.0, 3.0), Some(Direction::Down));
        assert_eq!(Direction::of_motion(3.0, -3.0), Some(Direction::Up));
    }

    #[test]
    fn swipes_sum_their_motion_from_begin_to_end() {
        let mut current = None;
        assert_eq!(track(&mut current, Phase::Begin(3), 1.0, 0.0), None);
        assert_eq!(track(&mut current, Phase::Update, -4.0, 1.0), None);
        let done = track(&mut current, Phase::End { cancelled: false }, -1.0, 0.0);
        let expected = Swipe {
            fingers: 3,
            dx: -4.0,
            dy: 1.0,
        };
        assert_eq!(done, Some(expected));
        assert_eq!(current, None);

        track(&mut current, Phase::Begin(4), 0.0, 5.0);
        assert_eq!(
            track(&mut current, Phase::End { cancelled: true }, 0.0, 1.0),
            None
        );
        assert_eq!(current, None);
    }

    #[test]
    fn updates_and_ends_without_a_begin_are_ignored() {
        // The previous swipe ended; a swipe whose begin went to another
        // program must not add to it or run anything.
        let mut current = None;
        track(&mut current, Phase::Begin(3), 10.0, 0.0);
        track(&mut current, Phase::End { cancelled: false }, 0.0, 0.0);
        assert_eq!(track(&mut current, Phase::Update, 0.0, -50.0), None);
        assert_eq!(current, None);
        assert_eq!(
            track(&mut current, Phase::End { cancelled: false }, 0.0, -1.0),
            None
        );
        assert_eq!(current, None);
        // The next swipe starts from its own begin event.
        track(&mut current, Phase::Begin(4), 0.0, 2.0);
        let done = track(&mut current, Phase::End { cancelled: false }, 0.0, 1.0).unwrap();
        assert_eq!((done.fingers, done.dx, done.dy), (4, 0.0, 3.0));
    }

    #[test]
    fn only_a_command_counts_as_a_binding() {
        assert!(!any_bound(&Bindings::new()));
        let empty = parse_args(&strings(&["swipe:3:left=", "swipe:4:up=  "])).unwrap();
        assert_eq!(empty.len(), 2);
        assert!(!any_bound(&empty));
        let one = parse_args(&strings(&["swipe:3:left=", "swipe:3:right=workspace next"])).unwrap();
        assert!(any_bound(&one));
    }

    #[test]
    fn the_binding_file_round_trips() {
        let bindings = parse_args(&strings(&["swipe:3:left=a", "swipe:4:down=b"])).unwrap();
        let text = serde_json::to_vec(&BindingFile::from_bindings(&bindings)).unwrap();
        let back = serde_json::from_slice::<BindingFile>(&text)
            .unwrap()
            .into_bindings();
        assert_eq!(back, bindings);
    }

    #[test]
    fn the_mask_selects_the_swipe_events() {
        assert_eq!(swipe_mask(), [(1 << 30) | (1 << 31), 1]);
    }
}
