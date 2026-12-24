//! The `hide-pointer` module (i3 only): the pointer goes away while you type
//! and when it is not used for a while, as `seat * hide_cursor` and
//! `hide_cursor when-typing` do in sway.
//!
//! The settings come from `rwm hide-pointer`, which takes the values of the
//! sway session's Xresources as i3 resolves them with `set_from_resource`, and
//! hands them to the daemon through a file next to the daemon's control
//! socket, as `rwm gestures` does with its bindings: written first, then
//! announced, so the daemon finds them whichever of the two starts first.
//!
//! The module works on the daemon's X connection. It selects XInput 2 raw
//! key, button and motion events on the root window, which the X server sends
//! whatever window has the focus and whatever is grabbed, and hides the
//! pointer with XFixes over the desktop and every window. It doesn't move the
//! pointer or change the focus. XFixes ties the hiding to the connection, so
//! a daemon that exits or loses its X connection leaves the pointer visible.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::time::Instant;
use x11rb::connection::RequestConnection as _;
use x11rb::errors::ReplyError;
use x11rb::protocol::xfixes::{self, ConnectionExt as _};
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::ConnectionExt as _;
use x11rb::protocol::Event;

use super::control::{self, Request, RequestError};
use super::gestures::{expand, not_a_variable};
use super::ipc;
use super::runtime::{self, Instance};
use super::x::XConnection;
use crate::{cli, logging};

const LOG: &str = "hide-pointer";
/// How long `rwm hide-pointer` waits for the daemon.
const CLIENT_TIMEOUT: Duration = Duration::from_secs(1);
/// sway's defaults and limits for `hide_cursor`, in milliseconds.
pub const DEFAULT_TIMEOUT_MS: u64 = 5000;
const MIN_TIMEOUT_MS: u64 = 100;
/// The words sway takes for "on" (`parse_boolean`), in any case.
const ON_WORDS: &[&str] = &["1", "yes", "on", "true", "enable", "enabled", "active"];
/// trawld and xrdb drop the blanks around a value; a file read without xrdb
/// keeps them.
const BLANKS: &[char] = &[' ', '\t'];

const HELP: &str = "\
Usage: rwm hide-pointer [--variable NAME=VALUE]... [--timeout MS] [--when-typing VALUE]
                        [--replaced-by PROGRAM]

Hands the settings of the pointer hiding for i3 to the rwm daemon serving this
window manager, then exits. A daemon that is not running yet picks them up when
it starts. Each run replaces the previous settings; run it with exec_always, so
that i3 hands them over again when it restarts.

The daemon hides the pointer as soon as a key is pressed, and when the pointer
has not been used for a while. Moving it, pressing a button or turning the
wheel shows it again and starts the delay over. Keys neither postpone nor
hasten the idle hiding. The values follow sway's hide_cursor rules, so the
sway session's Xresources can be passed as they are:

  --timeout MS         the idle delay in milliseconds (5000 by default): an
                       optional sign and digits; 0 never hides an idle
                       pointer, values under 100 mean 100, and anything else
                       turns the idle hiding off
  --when-typing VALUE  1, yes, on, true, enable, enabled or active (in any
                       case) hide the pointer on key presses, anything else
                       doesn't; on by default
  --replaced-by PROGRAM
                       another pointer hider runs instead (any value but
                       empty or true), and the daemon hides nothing
  --variable NAME=VALUE
                       replace $NAME in the other values with VALUE (longest
                       names first), for values i3 does not expand itself,
                       such as a set_from_resource default
  -h, --help           show this help
  -V, --version        show the version

The daemon's hide-pointer module must be on ([hide-pointer] enabled = true in
a drop-in). It needs XFixes 4.0 and XInput 2.1 from the X server.
";

/// What the module does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// The idle delay; `None` never hides an idle pointer.
    pub idle_ms: Option<u64>,
    /// Whether a key press hides the pointer.
    pub when_typing: bool,
    /// Another program hides the pointer; this module hides nothing.
    pub replaced: bool,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            idle_ms: Some(DEFAULT_TIMEOUT_MS),
            when_typing: true,
            replaced: false,
        }
    }
}

impl Settings {
    /// Whether there is anything to hide.
    fn active(&self) -> bool {
        !self.replaced && (self.idle_ms.is_some() || self.when_typing)
    }
}

/// The idle delay for a `hide_cursor` value: `None` for 0 and for anything
/// that is not an integer.
pub fn parse_timeout(value: &str) -> Option<u64> {
    let value = value.trim_matches(BLANKS);
    let (negative, digits) = match value.as_bytes().first() {
        Some(b'-') => (true, &value[1..]),
        Some(b'+') => (false, &value[1..]),
        _ => (false, value),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if digits.bytes().all(|b| b == b'0') {
        return None;
    }
    if negative {
        return Some(MIN_TIMEOUT_MS);
    }
    // Too many digits for u64 is still a delay nobody waits out.
    let delay = digits.parse::<u64>().unwrap_or(u64::MAX);
    Some(delay.max(MIN_TIMEOUT_MS))
}

/// Whether a `hide_cursor when-typing` value means on.
pub fn parse_typing(value: &str) -> bool {
    let value = value.trim_matches(BLANKS).to_ascii_lowercase();
    ON_WORDS.contains(&value.as_str())
}

/// Whether a `--replaced-by` value names another pointer hider.
fn names_a_program(value: &str) -> bool {
    let value = value.trim_matches(BLANKS);
    !value.is_empty() && value != "true"
}

/// Parses the arguments of `rwm hide-pointer`.
fn parse_args(args: &[String]) -> Result<Settings, String> {
    let mut values: Vec<(&str, String)> = Vec::new();
    // In order of first appearance, as `rwm gestures` keeps them.
    let mut variables: Vec<(String, String)> = Vec::new();
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (option, inline) = match arg.split_once('=') {
            Some((option, value)) if option.starts_with("--") => (option, Some(value.to_string())),
            _ => (arg.as_str(), None),
        };
        let option = match option {
            "--timeout" => "--timeout",
            "--when-typing" => "--when-typing",
            "--replaced-by" => "--replaced-by",
            "--variable" => "--variable",
            _ => return Err(format!("unknown argument '{arg}'")),
        };
        let Some(value) = inline.or_else(|| args.next().cloned()) else {
            return Err(format!("{option} needs a value"));
        };
        if option != "--variable" {
            values.push((option, value));
            continue;
        }
        let (name, value) = match value.split_once('=') {
            Some((name, value)) if !name.is_empty() => (name.to_string(), value.to_string()),
            Some((_, value)) => return Err(not_a_variable(value)),
            None => return Err(not_a_variable("")),
        };
        match variables.iter_mut().find(|(known, _)| *known == name) {
            Some(entry) => entry.1 = value,
            None => variables.push((name, value)),
        }
    }
    let mut settings = Settings::default();
    for (option, value) in values {
        let value = expand(&value, &variables);
        match option {
            "--timeout" => settings.idle_ms = parse_timeout(&value),
            "--when-typing" => settings.when_typing = parse_typing(&value),
            _ => settings.replaced = names_a_program(&value),
        }
    }
    Ok(settings)
}

/// Reads the settings `rwm hide-pointer` handed over; the defaults if it
/// has not run.
fn load_settings(path: &Path) -> Settings {
    let text = match std::fs::read(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            log::info!(target: LOG, "no settings handed over (rwm hide-pointer has not run); using the defaults");
            return Settings::default();
        }
        Err(error) => {
            log::warn!(target: LOG, "cannot read {}: {error}; using the defaults", path.display());
            return Settings::default();
        }
    };
    serde_json::from_slice(&text).unwrap_or_else(|error| {
        log::warn!(target: LOG, "cannot read {}: {error}; using the defaults", path.display());
        Settings::default()
    })
}

/// `rwm hide-pointer`.
pub fn client_main(args: &[String]) -> u8 {
    if let cli::Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    let settings = match parse_args(args) {
        Ok(settings) => settings,
        Err(message) => return cli::usage_error("hide-pointer", &message, HELP),
    };
    let fail = |message: String| {
        logging::eprint_lines("hide-pointer", &message);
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
    let file = instance.hide_pointer_file();
    let contents = match serde_json::to_vec(&settings) {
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
        Request::HidePointer,
        CLIENT_TIMEOUT,
    ) {
        // Without a daemon, the next one reads the file when it starts.
        Ok(()) | Err(RequestError::NoDaemon) => 0,
        Err(RequestError::Refused(message)) => fail(message),
        Err(RequestError::Failed(error)) => fail(format!("cannot reach the rwm daemon: {error}")),
    }
}

/// An input event, as the module sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    Key,
    /// A button press or a wheel click.
    Button,
    Motion,
}

/// While the pointer is shown and moving, motion events are not needed one
/// by one: the first one restarts the idle delay, and the module stops
/// listening for motion until a short pause has passed, then asks the X
/// server whether the pointer moved meanwhile. A mouse sends hundreds of
/// motion events a second; this way the daemon wakes a few times a second
/// while the pointer moves, and the idle hiding comes at most one pause late,
/// never early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pause {
    /// Listening for motion.
    Listening,
    /// Not listening for motion until then.
    Until(Instant),
    /// The pointer is shown and never hidden when idle: motion matters again
    /// only once a key has hidden it.
    UntilHidden,
}

const RAW_KEY_PRESS: u32 = 1 << xinput::RAW_KEY_PRESS_EVENT;
const RAW_BUTTON_PRESS: u32 = 1 << xinput::RAW_BUTTON_PRESS_EVENT;
const RAW_MOTION: u32 = 1 << xinput::RAW_MOTION_EVENT;

/// The longest pause, and the share of the idle delay it may take.
const MAX_PAUSE: Duration = Duration::from_millis(250);
const PAUSE_SHARE: u32 = 2;

/// The hiding state, apart from the X connection, so that its rules can be
/// tested on their own.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hider {
    settings: Settings,
    hidden: bool,
    last_activity: Instant,
    pause: Pause,
}

/// What to tell the X server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Hide,
    Show,
}

impl Hider {
    fn new(settings: Settings, now: Instant) -> Hider {
        Hider {
            settings,
            hidden: false,
            last_activity: now,
            pause: Pause::Listening,
        }
    }

    fn idle(&self) -> Option<Duration> {
        self.settings.idle_ms.map(Duration::from_millis)
    }

    fn on_input(&mut self, input: Input, now: Instant) -> Option<Change> {
        match input {
            Input::Motion | Input::Button => {
                self.last_activity = now;
                let change = std::mem::take(&mut self.hidden).then_some(Change::Show);
                if input == Input::Motion {
                    self.pause = match self.idle() {
                        Some(idle) => Pause::Until(now + (idle / PAUSE_SHARE).min(MAX_PAUSE)),
                        None => Pause::UntilHidden,
                    };
                }
                change
            }
            Input::Key if self.settings.when_typing && !self.hidden => Some(self.hide()),
            Input::Key => None,
        }
    }

    fn hide(&mut self) -> Change {
        self.hidden = true;
        // The first motion shows it again.
        self.pause = Pause::Listening;
        Change::Hide
    }

    /// Whether motion events are wanted now.
    fn wants_motion(&self) -> bool {
        self.pause == Pause::Listening
    }

    /// When the idle delay runs out (while the pointer is shown), or the
    /// pause ends, whichever comes first.
    fn deadline(&self) -> Option<Instant> {
        let idle = if self.hidden {
            None
        } else {
            // A delay too long to add never runs out.
            self.idle()
                .and_then(|idle| self.last_activity.checked_add(idle))
        };
        let pause = match self.pause {
            Pause::Until(until) => Some(until),
            _ => None,
        };
        idle.into_iter().chain(pause).min()
    }

    /// Whether the pause is over.
    fn pause_due(&self, now: Instant) -> bool {
        matches!(self.pause, Pause::Until(until) if now >= until)
    }

    /// The pause is over; `moved` tells whether the pointer moved during it.
    fn resume(&mut self, moved: bool, now: Instant) {
        if moved {
            self.last_activity = now;
        }
        self.pause = Pause::Listening;
    }

    fn on_deadline(&mut self, now: Instant) -> Option<Change> {
        if self.hidden || self.pause_due(now) {
            return None;
        }
        let due = self
            .idle()
            .and_then(|idle| self.last_activity.checked_add(idle))
            .is_some_and(|deadline| now >= deadline);
        due.then(|| self.hide())
    }
}

/// The running module.
pub struct HidePointer {
    file: PathBuf,
    hider: Hider,
    /// The raw events selected (`XIEventMask` bits).
    selection: u32,
    /// Where the pointer was when the module stopped listening for motion.
    paused_at: Option<(i16, i16)>,
    /// XFixes 4.0 and XInput 2.1 are there.
    available: bool,
}

impl HidePointer {
    pub fn start(x: &XConnection, instance: &Instance) -> HidePointer {
        let mut module = HidePointer {
            file: instance.hide_pointer_file(),
            hider: Hider::new(Settings::default(), Instant::now()),
            selection: 0,
            paused_at: None,
            available: false,
        };
        module.available = match check_extensions(x) {
            Ok(None) => true,
            Ok(Some(missing)) => {
                log::warn!(target: LOG, "the X server has no {missing}; the pointer can't be hidden");
                false
            }
            Err(error) => {
                log::warn!(target: LOG, "cannot query the X extensions: {error}");
                false
            }
        };
        module.apply(x, load_settings(&module.file));
        module
    }

    /// Reads the settings again after `rwm hide-pointer` ran.
    pub fn reload_settings(&mut self, x: &XConnection) {
        let settings = load_settings(&self.file);
        log::info!(target: LOG, "settings: {settings:?}");
        self.apply(x, settings);
    }

    /// Starts over with `settings`: the pointer shown, the delay from now.
    fn apply(&mut self, x: &XConnection, settings: Settings) {
        self.show(x);
        self.hider = Hider::new(settings, Instant::now());
        if !settings.active() {
            log::info!(target: LOG, "nothing to hide with these settings");
        }
        self.sync_selection(x);
    }

    /// The raw events the hiding needs now: buttons always, keys only
    /// while a key can hide the pointer, motion only while listening for it.
    fn wanted(&self) -> u32 {
        if !self.available || !self.hider.settings.active() {
            return 0;
        }
        let mut want = RAW_BUTTON_PRESS;
        if self.hider.settings.when_typing && !self.hider.hidden {
            want |= RAW_KEY_PRESS;
        }
        if self.hider.wants_motion() {
            want |= RAW_MOTION;
        }
        want
    }

    /// Selects the raw events the hiding needs now.
    fn sync_selection(&mut self, x: &XConnection) {
        let want = self.wanted();
        if want == self.selection {
            return;
        }
        if self.selection & RAW_MOTION != 0 && want & RAW_MOTION == 0 {
            self.paused_at = self.pointer_position(x);
        }
        let masks = [xinput::EventMask {
            deviceid: xinput::Device::ALL_MASTER.into(),
            mask: vec![xinput::XIEventMask::from(want)],
        }];
        // The first selection is checked; later ones only change the mask
        // and go out unchecked, without a round trip.
        let first = self.selection == 0 && want != 0;
        let result = x
            .conn()
            .xinput_xi_select_events(x.root(), &masks)
            .map_err(ReplyError::from)
            .and_then(|cookie| {
                if first {
                    cookie.check()
                } else {
                    cookie.ignore_error();
                    x11rb::connection::Connection::flush(x.conn()).map_err(ReplyError::from)
                }
            });
        match result {
            Ok(()) => self.selection = want,
            Err(ReplyError::X11Error(error)) => {
                log::warn!(target: LOG, "cannot select the input events: {error:?}");
                self.available = false;
                self.selection = 0;
            }
            Err(error) => x.fail(&error),
        }
    }

    fn pointer_position(&self, x: &XConnection) -> Option<(i16, i16)> {
        match x
            .conn()
            .query_pointer(x.root())
            .map(|cookie| cookie.reply())
        {
            Ok(Ok(reply)) => Some((reply.root_x, reply.root_y)),
            Ok(Err(ReplyError::X11Error(_))) => None,
            Ok(Err(error)) => {
                x.fail(&error);
                None
            }
            Err(error) => {
                x.fail(&error);
                None
            }
        }
    }

    fn change(&mut self, x: &XConnection, change: Option<Change>) {
        let result = match change {
            Some(Change::Hide) => x.conn().xfixes_hide_cursor(x.root()),
            Some(Change::Show) => x.conn().xfixes_show_cursor(x.root()),
            None => return,
        };
        // The requests go out with the next flush, which follows at once.
        match result.map(|_| x11rb::connection::Connection::flush(x.conn())) {
            Ok(Ok(())) => {}
            Ok(Err(error)) | Err(error) => x.fail(&error),
        }
    }

    fn show(&mut self, x: &XConnection) {
        if self.hider.hidden {
            self.hider.hidden = false;
            self.change(x, Some(Change::Show));
        }
    }

    /// Handles one X event.
    pub fn on_event(&mut self, x: &XConnection, event: &Event) {
        let (input, bit) = match event {
            Event::XinputRawKeyPress(_) => (Input::Key, RAW_KEY_PRESS),
            Event::XinputRawButtonPress(_) => (Input::Button, RAW_BUTTON_PRESS),
            Event::XinputRawMotion(_) => (Input::Motion, RAW_MOTION),
            _ => return,
        };
        // Queued before the module stopped listening for it: a key while
        // hidden changes nothing, and a pause has noted the motion already.
        if self.selection & bit == 0 {
            return;
        }
        let change = self.hider.on_input(input, Instant::now());
        self.change(x, change);
        self.sync_selection(x);
    }

    /// When the module next has to act without an event.
    pub fn deadline(&self) -> Option<Instant> {
        if self.selection == 0 {
            return None;
        }
        self.hider.deadline()
    }

    /// The idle delay or a pause has run out.
    pub fn on_deadline(&mut self, x: &XConnection) {
        let now = Instant::now();
        if self.hider.pause_due(now) {
            let position = self.pointer_position(x);
            let moved = position.is_none() || position != self.paused_at;
            self.hider.resume(moved, now);
        }
        let change = self.hider.on_deadline(now);
        self.change(x, change);
        self.sync_selection(x);
    }

    /// Switches the module off: the pointer shown, the events deselected.
    pub fn stop(mut self, x: Option<&XConnection>) {
        if let Some(x) = x {
            self.show(x);
            self.available = false;
            self.sync_selection(x);
        }
    }
}

/// `None` when XFixes 4.0 and XInput 2.1 are there, or the one missing.
fn check_extensions(x: &XConnection) -> Result<Option<&'static str>, ReplyError> {
    let conn = x.conn();
    if conn
        .extension_information(xfixes::X11_EXTENSION_NAME)?
        .is_none()
        || conn.xfixes_query_version(4, 0)?.reply()?.major_version < 4
    {
        return Ok(Some("XFixes 4.0"));
    }
    if conn
        .extension_information(xinput::X11_EXTENSION_NAME)?
        .is_none()
    {
        return Ok(Some("XInput 2.1"));
    }
    // The same version the gestures module asks for on this connection:
    // the X server refuses a lower one once a version was announced. 2.1 is
    // enough for raw events whatever is grabbed.
    let version = conn.xinput_xi_query_version(2, 4)?.reply()?;
    if (version.major_version, version.minor_version) < (2, 1) {
        return Ok(Some("XInput 2.1"));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn the_raw_event_bits_match_the_masks() {
        assert_eq!(
            xinput::XIEventMask::from(RAW_KEY_PRESS),
            xinput::XIEventMask::RAW_KEY_PRESS
        );
        assert_eq!(
            xinput::XIEventMask::from(RAW_BUTTON_PRESS),
            xinput::XIEventMask::RAW_BUTTON_PRESS
        );
        assert_eq!(
            xinput::XIEventMask::from(RAW_MOTION),
            xinput::XIEventMask::RAW_MOTION
        );
    }

    #[test]
    fn timeouts_follow_sway() {
        assert_eq!(parse_timeout("5000"), Some(5000));
        assert_eq!(parse_timeout(" +2000\t"), Some(2000));
        assert_eq!(parse_timeout("0"), None);
        assert_eq!(parse_timeout("-0"), None);
        assert_eq!(parse_timeout("000"), None);
        assert_eq!(parse_timeout("20"), Some(100));
        assert_eq!(parse_timeout("-5"), Some(100));
        assert_eq!(parse_timeout("99999999999999999999999"), Some(u64::MAX));
        for bad in ["", " ", "abc", "1.5", "1e3", "+", "-", "12 34", "٣٠٠"] {
            assert_eq!(parse_timeout(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn typing_takes_sways_words_in_any_case() {
        for on in ["1", "yes", "ON", "True", "enable", "Enabled", " active "] {
            assert!(parse_typing(on), "{on:?}");
        }
        for off in ["", "0", "no", "disable", "off", "false", "y", "enabl"] {
            assert!(!parse_typing(off), "{off:?}");
        }
    }

    #[test]
    fn arguments_parse_with_sways_defaults() {
        assert_eq!(parse_args(&[]).unwrap(), Settings::default());
        let settings = parse_args(&strings(&[
            "--timeout",
            "2000",
            "--when-typing=disable",
            "--replaced-by",
            "true",
        ]))
        .unwrap();
        assert_eq!(
            settings,
            Settings {
                idle_ms: Some(2000),
                when_typing: false,
                replaced: false
            }
        );
        let replaced = parse_args(&strings(&["--replaced-by=/usr/bin/unclutter -b"])).unwrap();
        assert!(replaced.replaced);
        assert!(!replaced.active());
        let colon = parse_args(&strings(&["--replaced-by", ":"])).unwrap();
        assert!(colon.replaced);
        let empty = parse_args(&strings(&["--replaced-by", " "])).unwrap();
        assert!(!empty.replaced);
        let nothing = parse_args(&strings(&["--timeout", "0", "--when-typing", "off"])).unwrap();
        assert!(!nothing.active());
        // i3 leaves a variable in a set_from_resource default alone.
        let fallback = parse_args(&strings(&[
            "--timeout",
            "$wm.hide_cursor.timout",
            "--variable",
            "wm.hide_cursor.timout=1500",
            "--variable=wm.hide_cursor=9",
        ]))
        .unwrap();
        assert_eq!(fallback.idle_ms, Some(1500));
        assert!(parse_args(&strings(&["--variable", "=3"])).is_err());
        assert!(parse_args(&strings(&["--variable", "x"])).is_err());
        assert!(parse_args(&strings(&["--timeout"])).is_err());
        assert!(parse_args(&strings(&["--colour", "red"])).is_err());
        assert!(parse_args(&strings(&["5000"])).is_err());
    }

    #[test]
    fn the_settings_file_round_trips() {
        let settings = Settings {
            idle_ms: None,
            when_typing: true,
            replaced: false,
        };
        let text = serde_json::to_vec(&settings).unwrap();
        assert_eq!(serde_json::from_slice::<Settings>(&text).unwrap(), settings);
        let dir = std::env::temp_dir().join(format!("rwm-hide-pointer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings");
        assert_eq!(load_settings(&file), Settings::default());
        std::fs::write(&file, b"not json").unwrap();
        assert_eq!(load_settings(&file), Settings::default());
        std::fs::write(&file, &text).unwrap();
        assert_eq!(load_settings(&file), settings);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_key_hides_and_the_pointer_shows() {
        let start = Instant::now();
        let mut hider = Hider::new(Settings::default(), start);
        assert_eq!(hider.on_input(Input::Key, start), Some(Change::Hide));
        // Repeats and further keys change nothing.
        assert_eq!(hider.on_input(Input::Key, start), None);
        assert_eq!(hider.deadline(), None);
        assert!(hider.wants_motion());
        let later = start + Duration::from_millis(300);
        assert_eq!(hider.on_input(Input::Motion, later), Some(Change::Show));
        // Then a pause in listening for motion.
        assert!(!hider.wants_motion());
        assert_eq!(hider.deadline(), Some(later + MAX_PAUSE));
        assert_eq!(hider.on_input(Input::Key, later), Some(Change::Hide));
        assert!(hider.wants_motion());
        assert_eq!(hider.on_input(Input::Button, later), Some(Change::Show));
        assert_eq!(hider.on_input(Input::Button, later), None);
        assert_eq!(hider.deadline(), Some(later + Duration::from_millis(5000)));
    }

    #[test]
    fn the_idle_delay_counts_from_pointer_use_only() {
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        let settings = Settings {
            idle_ms: Some(2000),
            when_typing: false,
            replaced: false,
        };
        let mut hider = Hider::new(settings, start);
        // Keys neither hide nor postpone.
        assert_eq!(hider.on_input(Input::Key, ms(1500)), None);
        assert_eq!(hider.deadline(), Some(ms(2000)));
        assert_eq!(hider.on_deadline(ms(1999)), None);
        assert_eq!(hider.on_deadline(ms(2000)), Some(Change::Hide));
        // A key doesn't bring an idle-hidden pointer back.
        assert_eq!(hider.on_input(Input::Key, ms(2500)), None);
        assert!(hider.hidden);
        assert_eq!(hider.on_input(Input::Button, ms(3000)), Some(Change::Show));
        assert_eq!(hider.deadline(), Some(ms(5000)));
    }

    #[test]
    fn motion_pauses_and_the_idle_hiding_is_never_early() {
        let start = Instant::now();
        let ms = |ms| start + Duration::from_millis(ms);
        let settings = Settings {
            idle_ms: Some(2000),
            when_typing: true,
            replaced: false,
        };
        let mut hider = Hider::new(settings, start);
        assert_eq!(hider.on_input(Input::Motion, ms(0)), None);
        assert!(!hider.wants_motion());
        assert_eq!(hider.deadline(), Some(ms(250)));
        assert!(!hider.pause_due(ms(249)));
        // The pointer kept moving during the pause: the delay starts over
        // from the end of the pause.
        assert!(hider.pause_due(ms(250)));
        hider.resume(true, ms(250));
        assert!(hider.wants_motion());
        assert_eq!(hider.deadline(), Some(ms(2250)));
        assert_eq!(hider.on_input(Input::Motion, ms(400)), None);
        // It stopped during this pause: the delay counts from the motion.
        hider.resume(false, ms(650));
        assert_eq!(hider.deadline(), Some(ms(2400)));
        assert_eq!(hider.on_deadline(ms(2400)), Some(Change::Hide));
        assert!(hider.wants_motion());
        // A short delay makes a short pause.
        let quick = Settings {
            idle_ms: Some(100),
            ..settings
        };
        let mut hider = Hider::new(quick, start);
        hider.on_input(Input::Motion, ms(0));
        assert_eq!(hider.deadline(), Some(ms(50)));
        // With no idle hiding, motion matters again only once hidden.
        let no_idle = Settings {
            idle_ms: None,
            ..settings
        };
        let mut hider = Hider::new(no_idle, start);
        hider.on_input(Input::Motion, ms(0));
        assert!(!hider.wants_motion());
        assert_eq!(hider.deadline(), None);
        assert_eq!(hider.on_input(Input::Key, ms(10)), Some(Change::Hide));
        assert!(hider.wants_motion());
    }

    #[test]
    fn no_idle_hiding_without_a_delay() {
        let start = Instant::now();
        let settings = Settings {
            idle_ms: None,
            ..Settings::default()
        };
        let hider = Hider::new(settings, start);
        assert_eq!(hider.deadline(), None);
        let mut hider = hider;
        assert_eq!(hider.on_deadline(start + Duration::from_secs(3600)), None);
        // A delay too long for a timer runs out never, or ages from now.
        let huge = Settings {
            idle_ms: Some(u64::MAX),
            ..Settings::default()
        };
        let mut hider = Hider::new(huge, start);
        assert!(hider
            .deadline()
            .is_none_or(|deadline| deadline > start + Duration::from_secs(86400 * 365)));
        assert_eq!(hider.on_deadline(start + Duration::from_secs(3600)), None);
    }
}
