//! The `brightness` module (i3 and sway): the brightness keys step the
//! screen that has the focus, and only that one.
//!
//! A press arrives as a binding whose command is `nop rwm brightness up` or
//! `nop rwm brightness down`, optionally followed by the step in percent
//! (the configured `step` otherwise), or from `rwm brightness`. No process
//! starts per press.
//!
//! - **Which screen:** at each press the module asks the window manager
//!   which output has the focus: sway marks it in `GET_OUTPUTS`; in i3 it is
//!   the output of the focused workspace.
//! - **Finding it:** the output is matched to one of the kernel's
//!   connectors in `/sys/class/drm` (see [`sysfs`]): by name under sway,
//!   and under i3 by the EDID the X server reports for the output, or by
//!   name (in the kernel's, modesetting's or intel's form) when there is
//!   none.
//! - **Built-in panel** (an eDP, LVDS or DSI connector, or one with a
//!   backlight device): brightnessctl steps its backlight, or logind when
//!   the user may not write it (see [`panel`]). LEDs are never touched.
//! - **External screen:** the display `ddcutil detect` lists for that
//!   connector, stepped over DDC/CI by the step's share of its own range
//!   (see [`ddc`]), one ddcutil command at a time per screen; presses during
//!   a command only move that screen's target.
//! - **Neither:** nothing changes, nothing shows, and one line is logged
//!   for that output.
//!
//! `ddcutil detect` takes seconds: it runs at the first press on an external
//! screen, and again only at the first press after the window manager's set
//! of active outputs changed or a screen failed twice in a row. The
//! connectors (and under i3 the EDIDs) are read again at the same times.
//!
//! After every press the new level shows in the session's OSD: avizo under
//! sway, GNOME Flashback's (`org.gnome.Shell.ShowOSD`) under i3.

mod ddc;
mod panel;
mod sysfs;
mod system;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::rc::Rc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use self::ddc::{display_for, parse_detect, Display, Screen, DDCUTIL_TIMEOUT};
use self::panel::PanelPress;
use self::sysfs::{connector_for, is_panel_name, Connector, Output, XEdids};
use self::system::{Host, System};
use super::config::BrightnessConfig;
use super::control::{self, Request as ControlRequest, RequestError};
use super::daemon::Wm;
use super::ipc::{self, CommandClient, OutputInfo, WorkspaceInfo};
use super::runtime::{self, Instance};
use crate::cli::{self, Common};
use crate::logging;

const LOG: &str = "brightness";
/// The percentage of a screen's range one press changes by default.
pub const DEFAULT_STEP: u32 = 5;
/// How long a press waits for the window manager: to be reached again
/// after an i3 restart, and to answer.
const WM_TIMEOUT: Duration = Duration::from_secs(2);
/// How long `rwm brightness` waits for the daemon.
const CLIENT_TIMEOUT: Duration = Duration::from_millis(900);
const OSD_TIMEOUT: Duration = Duration::from_secs(10);
const BRIGHTNESS_ICON: &str = "display-brightness-symbolic";

const HELP: &str = "\
Usage: rwm brightness up|down [STEP]

Asks the rwm daemon serving this window manager to brighten or dim the screen
that has the focus by STEP percent of its range (the brightness module's step,
5 by default): the built-in panel through its backlight, an external screen
over DDC/CI. Fails when no daemon with the brightness module enabled serves
the window manager. Bindings use 'nop rwm brightness up|down [STEP]' instead,
which starts no process.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
}

impl Direction {
    fn parse(word: &str) -> Option<Direction> {
        match word {
            "up" => Some(Direction::Up),
            "down" => Some(Direction::Down),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Direction::Up => "up",
            Direction::Down => "down",
        }
    }
}

/// A press: a direction and, when the binding or command names one, a step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    pub direction: Direction,
    pub step: Option<u32>,
}

impl Request {
    /// `up|down [STEP]`; `None` unless the words are exactly that, with a
    /// step from 1 to 100.
    pub fn parse(words: &[&str]) -> Option<Request> {
        let (direction, step) = match words {
            [direction] => (direction, None),
            [direction, step] => (direction, Some(parse_step(step)?)),
            _ => return None,
        };
        Some(Request {
            direction: Direction::parse(direction)?,
            step,
        })
    }

    /// The words [`Request::parse`] reads.
    pub fn words(&self) -> String {
        match self.step {
            Some(step) => format!("{} {step}", self.direction.as_str()),
            None => self.direction.as_str().to_string(),
        }
    }
}

fn parse_step(word: &str) -> Option<u32> {
    if word.is_empty() || !word.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    word.parse().ok().filter(|step| (1..=100).contains(step))
}

/// The presses a binding's command asks for: `nop rwm brightness up|down
/// [STEP]`, alone or among the commands it chains. A step that is not a
/// whole percentage from 1 to 100 is logged and the configured one used.
pub fn binding_requests(command: &str) -> Vec<Request> {
    command
        .split([';', ','])
        .filter_map(|part| {
            let words: Vec<&str> = part.split_whitespace().collect();
            let ["nop", "rwm", "brightness", rest @ ..] = words.as_slice() else {
                return None;
            };
            if let Some(request) = Request::parse(rest) {
                return Some(request);
            }
            match rest {
                [direction, step] => {
                    let direction = Direction::parse(direction)?;
                    log::warn!(
                        target: LOG,
                        "the step must be a whole percentage from 1 to 100, not '{step}'; \
                         using the configured step"
                    );
                    Some(Request {
                        direction,
                        step: None,
                    })
                }
                _ => {
                    log::warn!(target: LOG, "not a brightness binding: {}", part.trim());
                    None
                }
            }
        })
        .collect()
}

/// `rwm brightness`.
pub fn client_main(args: &[String]) -> u8 {
    if let Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let Some(request) = Request::parse(&words) else {
        return cli::usage_error(
            "brightness",
            "expected up or down, and a step from 1 to 100",
            HELP,
        );
    };
    let fail = |message: String| {
        logging::eprint_lines("brightness", &message);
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
    match control::send(
        &instance.control_socket(),
        ControlRequest::Brightness(request),
        CLIENT_TIMEOUT,
    ) {
        Ok(()) => 0,
        Err(RequestError::NoDaemon) => fail(format!(
            "no rwm daemon is running for the window manager at {}",
            socket.display()
        )),
        Err(RequestError::Refused(message)) => fail(message),
        Err(RequestError::Failed(error)) => fail(format!("cannot reach the rwm daemon: {error}")),
    }
}

// ------------------------------------------------------------------ levels

fn round_half_up(numerator: u64, denominator: u64) -> u64 {
    (2 * numerator + denominator) / (2 * denominator)
}

/// A screen's raw change for one press: `step` percent of its range, an
/// exact half rounded up, at least 1.
pub fn raw_step(step: u32, maximum: u32) -> u32 {
    let change = round_half_up(u64::from(step) * u64::from(maximum), 100);
    u32::try_from(change).unwrap_or(u32::MAX).max(1)
}

/// A raw value in percent of the range.
pub fn percent(value: u32, maximum: u32) -> u32 {
    let level = round_half_up(100 * u64::from(value), u64::from(maximum.max(1)));
    u32::try_from(level).unwrap_or(u32::MAX)
}

/// `value` after one press, clamped to the range.
pub fn stepped(value: u32, direction: Direction, step: u32, maximum: u32) -> u32 {
    let change = raw_step(step, maximum);
    match direction {
        Direction::Up => value.saturating_add(change),
        Direction::Down => value.saturating_sub(change),
    }
    .min(maximum)
}

/// avizo's image for a level, with the thresholds of its lightctl.
fn avizo_image(level: u32) -> &'static str {
    match level {
        0..=33 => "brightness_low",
        34..=66 => "brightness_medium",
        _ => "brightness_high",
    }
}

// ------------------------------------------------------------------ pieces

/// Where a press's level goes: the new level of the screen it changed, or
/// `None` when it changed nothing (a dropped sender counts as `None`).
pub type Report = oneshot::Sender<Option<u32>>;

/// A task that ends with its owner.
struct Task(JoinHandle<()>);

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Logs each message once.
#[derive(Default)]
struct WarnOnce(HashSet<String>);

impl WarnOnce {
    fn warn(&mut self, key: &str, message: &str) {
        if self.0.insert(key.to_string()) {
            log::warn!(target: LOG, "{message}");
        }
    }
}

/// One press, with what the window manager said when it was taken.
#[derive(Debug, Clone)]
struct Press {
    direction: Direction,
    step: u32,
    /// The output that had the focus; `None` if the window manager did not
    /// tell.
    focused: Option<Output>,
    /// The names of the active outputs; `None` if the window manager did
    /// not answer.
    outputs: Option<BTreeSet<String>>,
}

/// The focused output and the active outputs, from the window manager's
/// outputs and, under i3, its workspaces.
fn focus_from_ipc(
    outputs: Vec<OutputInfo>,
    workspaces: Option<Vec<WorkspaceInfo>>,
) -> (Option<Output>, BTreeSet<String>) {
    let outputs: Vec<OutputInfo> = outputs.into_iter().filter(|o| o.active).collect();
    let names = outputs.iter().map(|o| o.name.clone()).collect();
    let as_output = |o: &OutputInfo| Output {
        name: o.name.clone(),
        model: o.model.clone(),
        serial: o.serial.clone(),
        edid: None,
    };
    let focused = match workspaces {
        // sway marks the focused output.
        None => outputs.iter().find(|o| o.focused).map(as_output),
        // i3 doesn't: the focused workspace names it.
        Some(workspaces) => workspaces
            .into_iter()
            .find(|w| w.focused)
            .and_then(|w| w.output)
            .map(|name| {
                outputs
                    .iter()
                    .find(|o| o.name == name)
                    .map(as_output)
                    .unwrap_or_else(|| Output::named(&name))
            }),
    };
    (focused, names)
}

/// Asks the window manager which output has the focus.
async fn query_focus(
    client: Option<Rc<CommandClient>>,
    wm: Wm,
) -> (Option<Output>, Option<BTreeSet<String>>) {
    let Some(client) = client else {
        return (None, None);
    };
    let ask = async {
        let outputs = client.get_outputs().await?;
        let workspaces = match wm {
            Wm::Sway => None,
            Wm::I3 => Some(client.get_workspaces().await?),
        };
        Ok::<_, std::io::Error>(focus_from_ipc(outputs, workspaces))
    };
    match tokio::time::timeout(WM_TIMEOUT, ask).await {
        Ok(Ok((focused, names))) => (focused, Some(names)),
        Ok(Err(error)) => {
            log::info!(target: LOG, "cannot ask the window manager for the focus: {error}");
            (None, None)
        }
        Err(_) => (None, None),
    }
}

// ---------------------------------------------------------------- dispatch

/// What a press steps.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Target {
    /// The panel, through its backlight device when known.
    Panel(Option<String>),
    /// The external screen on this I2C bus.
    Screen(u32),
    Nothing,
}

/// Hands each press to the screen that had the focus.
struct Dispatcher {
    system: Rc<dyn System>,
    wm: Wm,
    settings: Rc<RefCell<BrightnessConfig>>,
    /// The active outputs at the last look.
    outputs: Option<BTreeSet<String>>,
    /// Read at the first press after a change.
    connectors: Option<Vec<Connector>>,
    x_edids: XEdids,
    /// `ddcutil detect`, when first needed after a change.
    displays: Option<Vec<Display>>,
    screens: BTreeMap<u32, Screen>,
    look_again: Rc<Cell<bool>>,
    panel: mpsc::UnboundedSender<PanelPress>,
    _panel_task: Task,
    warned: WarnOnce,
}

impl Dispatcher {
    fn new(
        system: Rc<dyn System>,
        wm: Wm,
        settings: Rc<RefCell<BrightnessConfig>>,
        look_again: Rc<Cell<bool>>,
    ) -> Dispatcher {
        let (panel, panel_task) = panel::start(system.clone());
        Dispatcher {
            system,
            wm,
            settings,
            outputs: None,
            connectors: None,
            x_edids: XEdids::new(),
            displays: None,
            screens: BTreeMap::new(),
            look_again,
            panel,
            _panel_task: panel_task,
            warned: WarnOnce::default(),
        }
    }

    /// Hands a press to its target; returns the target.
    async fn dispatch(&mut self, press: Press, report: Report) -> Target {
        let target = self.target(&press).await;
        if let Some(output) = &press.focused {
            log::info!(
                target: LOG,
                "{} on {}: {}",
                press.direction.as_str(),
                output.name,
                match &target {
                    Target::Panel(Some(device)) => format!("the built-in panel ({device})"),
                    Target::Panel(None) => "the built-in panel".to_string(),
                    Target::Screen(bus) => format!("the screen on I2C bus {bus}"),
                    Target::Nothing => "nothing to change".to_string(),
                }
            );
        }
        match &target {
            Target::Panel(device) => {
                let _ = self.panel.send(PanelPress {
                    direction: press.direction,
                    step: press.step,
                    device: device.clone(),
                    report,
                });
            }
            Target::Screen(bus) => match self.screens.get(bus) {
                Some(screen) => screen.press(press.direction, press.step, report),
                None => drop(report),
            },
            Target::Nothing => drop(report),
        }
        target
    }

    async fn target(&mut self, press: &Press) -> Target {
        if self.look_again.replace(false)
            || (press.outputs.is_some() && press.outputs != self.outputs)
        {
            if press.outputs.is_some() {
                self.outputs = press.outputs.clone();
            }
            self.connectors = None;
            self.displays = None;
        }
        let Some(output) = &press.focused else {
            self.warned
                .warn("focus", "cannot tell which screen has the focus");
            return Target::Nothing;
        };
        if self.connectors.is_none() {
            self.connectors = Some(self.system.connectors());
            self.x_edids = match self.wm {
                Wm::Sway => XEdids::new(),
                Wm::I3 => {
                    let mut names: Vec<String> = self.outputs.iter().flatten().cloned().collect();
                    if !names.contains(&output.name) {
                        names.push(output.name.clone());
                    }
                    self.system.x_edids(&names)
                }
            };
        }
        let connectors = self.connectors.as_deref().unwrap_or_default();
        let output = output.clone().with_x_edid(self.x_edids.get(&output.name));
        let connector = connector_for(&output, connectors);
        let is_panel = match connector {
            Some(connector) => connector.is_panel(),
            None => is_panel_name(&output.name),
        };
        if is_panel {
            return Target::Panel(connector.and_then(|c| c.backlight.clone()));
        }
        let connector = connector.cloned();
        if self.displays.is_none() {
            self.detect().await;
        }
        let displays = self.displays.as_deref().unwrap_or_default();
        let display = display_for(connector.as_ref(), &output, displays);
        match display {
            Some(display) if self.screens.contains_key(&display.bus) => Target::Screen(display.bus),
            // Excluded.
            Some(_) => Target::Nothing,
            None => {
                self.warned.warn(
                    &format!("unsupported {}", output.name),
                    &format!(
                        "{} has no backlight and no screen that answers DDC/CI; \
                         the brightness keys leave it alone",
                        output.name
                    ),
                );
                Target::Nothing
            }
        }
    }

    /// Runs `ddcutil detect`, and starts a worker for each screen found
    /// that is not excluded.
    async fn detect(&mut self) {
        let text = if !self.system.installed("ddcutil") {
            self.warned.warn(
                "ddcutil",
                "ddcutil is not installed; external screens can't be changed",
            );
            String::new()
        } else {
            let argv = ["ddcutil", "detect", "--brief"].map(String::from).to_vec();
            let output = self.system.run(argv, DDCUTIL_TIMEOUT).await;
            if output.success() {
                output.stdout
            } else {
                let message = output.message();
                self.warned.warn(
                    &format!("detect {message}"),
                    &format!("cannot look for external screens: {message}"),
                );
                String::new()
            }
        };
        let displays = parse_detect(&text);
        let exclude = self.settings.borrow().ddc_exclude.clone();
        let mut screens = BTreeMap::new();
        for display in &displays {
            if exclude
                .iter()
                .any(|entry| *entry == display.model || *entry == display.serial)
            {
                log::info!(
                    target: LOG,
                    "the screen on I2C bus {} ({}) is excluded",
                    display.bus,
                    display.model
                );
                continue;
            }
            let screen = self.screens.remove(&display.bus).unwrap_or_else(|| {
                Screen::start(display.bus, self.system.clone(), self.look_again.clone())
            });
            screen.found();
            screens.insert(screen.bus(), screen);
        }
        for (_, screen) in std::mem::take(&mut self.screens) {
            screen.retire();
        }
        self.screens = screens;
        self.displays = Some(displays);
    }
}

// --------------------------------------------------------------------- osd

/// Shows `level` in the session's OSD.
async fn show_level(system: &dyn System, wm: Wm, level: u32, warned: &mut WarnOnce) {
    let fraction = format!("{:.2}", f64::from(level) / 100.0);
    let argv: Vec<String> = match wm {
        Wm::Sway => vec![
            "avizo-client".into(),
            format!("--image-resource={}", avizo_image(level)),
            format!("--progress={fraction}"),
        ],
        // GNOME Flashback's OSD; not started if it isn't running.
        Wm::I3 => [
            "busctl",
            "--user",
            "call",
            "--auto-start=no",
            "--timeout=5",
            "org.gnome.Shell",
            "/org/gnome/Shell",
            "org.gnome.Shell",
            "ShowOSD",
            "a{sv}",
            "2",
            "icon",
            "s",
            BRIGHTNESS_ICON,
            "level",
            "d",
            &fraction,
        ]
        .map(String::from)
        .to_vec(),
    };
    let output = system.run(argv, OSD_TIMEOUT).await;
    if !output.success() {
        let message = output.message();
        warned.warn(
            &format!("osd {message}"),
            &format!("cannot show the brightness OSD: {message}"),
        );
    }
}

// ------------------------------------------------------------------ module

/// Requests presses from outside the daemon's main loop (the control
/// socket). It does nothing once the module is off.
#[derive(Clone)]
pub struct Trigger(mpsc::UnboundedSender<Request>);

impl Trigger {
    /// Requests a press; false when the module is off.
    pub fn press(&self, request: Request) -> bool {
        self.0.send(request).is_ok()
    }
}

/// The running module.
pub struct Brightness {
    requests: mpsc::UnboundedSender<Request>,
    client: watch::Sender<Option<Rc<CommandClient>>>,
    settings: Rc<RefCell<BrightnessConfig>>,
    look_again: Rc<Cell<bool>>,
    _tasks: [Task; 3],
}

impl Brightness {
    pub fn start(wm: Wm, config: &BrightnessConfig, client: Option<Rc<CommandClient>>) -> Self {
        Brightness::start_on(Rc::new(Host), wm, config, client)
    }

    fn start_on(
        system: Rc<dyn System>,
        wm: Wm,
        config: &BrightnessConfig,
        client: Option<Rc<CommandClient>>,
    ) -> Self {
        let settings = Rc::new(RefCell::new(config.clone()));
        let look_again = Rc::new(Cell::new(false));
        let (client_sender, client_receiver) = watch::channel(client);
        let (requests, mut arrivals) = mpsc::unbounded_channel::<Request>();
        let (presses, mut taken) = mpsc::unbounded_channel::<(Press, Report)>();
        let (levels, mut shown) = mpsc::unbounded_channel::<oneshot::Receiver<Option<u32>>>();

        // Notes the focused output of each press, in the order of the
        // presses, while earlier ones may still wait for ddcutil.
        let step_settings = settings.clone();
        let taker =
            tokio::task::spawn_local(async move {
                let mut client = client_receiver;
                while let Some(request) = arrivals.recv().await {
                    let current =
                        match tokio::time::timeout(WM_TIMEOUT, client.wait_for(Option::is_some))
                            .await
                        {
                            Ok(Ok(current)) => current.clone(),
                            _ => None,
                        };
                    let (focused, outputs) = query_focus(current, wm).await;
                    let press = Press {
                        direction: request.direction,
                        step: request.step.unwrap_or(step_settings.borrow().step),
                        focused,
                        outputs,
                    };
                    let (report, level) = oneshot::channel();
                    let _ = levels.send(level);
                    let _ = presses.send((press, report));
                }
            });

        let mut dispatcher =
            Dispatcher::new(system.clone(), wm, settings.clone(), look_again.clone());
        let dispatch = tokio::task::spawn_local(async move {
            while let Some((press, report)) = taken.recv().await {
                dispatcher.dispatch(press, report).await;
            }
        });

        // Shows the level of each press, in the order of the presses.
        let indicator = tokio::task::spawn_local(async move {
            let mut warned = WarnOnce::default();
            while let Some(level) = shown.recv().await {
                if let Ok(Some(level)) = level.await {
                    show_level(&*system, wm, level, &mut warned).await;
                }
            }
        });

        Brightness {
            requests,
            client: client_sender,
            settings,
            look_again,
            _tasks: [Task(taker), Task(dispatch), Task(indicator)],
        }
    }

    /// Applies a changed configuration; a changed opt-out list takes effect
    /// with a fresh detect at the next press.
    pub fn configure(&self, config: &BrightnessConfig) {
        let mut settings = self.settings.borrow_mut();
        if settings.ddc_exclude != config.ddc_exclude {
            self.look_again.set(true);
        }
        *settings = config.clone();
    }

    /// The connection to the window manager, `None` while it restarts.
    pub fn set_client(&self, client: Option<Rc<CommandClient>>) {
        self.client.send_replace(client);
    }

    pub fn press(&self, request: Request) {
        let _ = self.requests.send(request);
    }

    pub fn trigger(&self) -> Trigger {
        Trigger(self.requests.clone())
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::sysfs::laptop;
    use super::system::tests::Fake;
    use super::*;
    use crate::wm::edid::sample_edid;

    #[test]
    fn steps_and_levels_round_as_documented() {
        assert_eq!(raw_step(5, 100), 5);
        // 2.5 rounds up, 2.25 down
        assert_eq!(raw_step(5, 50), 3);
        assert_eq!(raw_step(5, 45), 2);
        // at least 1
        assert_eq!(raw_step(5, 3), 1);
        assert_eq!(raw_step(100, 255), 255);
        assert_eq!(percent(65, 200), 33);
        // 33.5 % shows as 34 %
        assert_eq!(percent(67, 200), 34);
        assert_eq!(percent(113, 255), 44);
        // clamped to the range
        assert_eq!(stepped(98, Direction::Up, 5, 100), 100);
        assert_eq!(stepped(3, Direction::Down, 5, 100), 0);
        assert_eq!(stepped(128, Direction::Down, 5, 255), 115);
        assert_eq!(avizo_image(33), "brightness_low");
        assert_eq!(avizo_image(34), "brightness_medium");
        assert_eq!(avizo_image(66), "brightness_medium");
        assert_eq!(avizo_image(67), "brightness_high");
    }

    #[test]
    fn bindings_and_requests_parse() {
        let up = Request {
            direction: Direction::Up,
            step: None,
        };
        let down_10 = Request {
            direction: Direction::Down,
            step: Some(10),
        };
        assert_eq!(binding_requests("nop rwm brightness up"), vec![up]);
        assert_eq!(
            binding_requests("  nop  rwm brightness down 10 "),
            vec![down_10]
        );
        assert_eq!(
            binding_requests("exec foo; nop rwm brightness up, nop rwm focus"),
            vec![up]
        );
        // A bad step falls back to the configured one.
        assert_eq!(binding_requests("nop rwm brightness up 0"), vec![up]);
        assert_eq!(binding_requests("nop rwm brightness up 5%"), vec![up]);
        for command in [
            "nop rwm brightness",
            "nop rwm brightness sideways",
            "nop rwm brightness up 5 6",
            "exec rwm brightness up",
            "nop rwm focus",
        ] {
            assert_eq!(binding_requests(command), vec![], "{command}");
        }
        assert_eq!(Request::parse(&["down", "10"]), Some(down_10));
        assert_eq!(Request::parse(&["up", "101"]), None);
        assert_eq!(Request::parse(&[]), None);
        assert_eq!(down_10.words(), "down 10");
        assert_eq!(up.words(), "up");
    }

    fn output(name: &str, active: bool, focused: bool) -> OutputInfo {
        OutputInfo {
            name: name.into(),
            active,
            focused,
            model: None,
            serial: None,
        }
    }

    #[test]
    fn the_focused_output_comes_from_the_window_manager() {
        // i3: the focused workspace names the output.
        let outputs = vec![
            output("xroot-0", false, false),
            output("eDP-1", true, false),
            output("DP-1", true, false),
        ];
        let workspaces = vec![
            WorkspaceInfo {
                output: Some("eDP-1".into()),
                focused: false,
            },
            WorkspaceInfo {
                output: Some("DP-1".into()),
                focused: true,
            },
        ];
        let names: BTreeSet<String> = ["eDP-1", "DP-1"].map(String::from).into();
        assert_eq!(
            focus_from_ipc(outputs.clone(), Some(workspaces)),
            (Some(Output::named("DP-1")), names.clone())
        );
        // sway marks it, with its model and serial.
        let mut outputs = outputs;
        outputs[1].focused = true;
        outputs[1].model = Some("NV140FHM-N4A".into());
        assert_eq!(
            focus_from_ipc(outputs.clone(), None),
            (
                Some(Output {
                    model: Some("NV140FHM-N4A".into()),
                    ..Output::named("eDP-1")
                }),
                names
            )
        );
        outputs[1].focused = false;
        assert_eq!(focus_from_ipc(outputs, None).0, None);
    }

    const ALL: &[&str] = &["eDP-1", "DP-1", "HDMI-A-1", "DP-2"];

    /// The module's dispatcher on a [`Fake`] system with the laptop of
    /// [`laptop`].
    struct World {
        fake: Rc<Fake>,
        dispatcher: Dispatcher,
        _sysfs: sysfs::SysfsScratch,
    }

    impl World {
        fn new(name: &str, wm: Wm, detect: &str, exclude: &[&str]) -> World {
            let (scratch, drm, backlights) = laptop(name);
            let fake = Rc::new(Fake::default());
            *fake.connectors.borrow_mut() = sysfs::read_connectors(&drm, &backlights);
            *fake.detect.borrow_mut() = detect.to_string();
            let settings = BrightnessConfig {
                enabled: true,
                step: 5,
                ddc_exclude: exclude.iter().map(|e| e.to_string()).collect(),
            };
            let dispatcher = Dispatcher::new(
                fake.clone(),
                wm,
                Rc::new(RefCell::new(settings)),
                Rc::new(Cell::new(false)),
            );
            World {
                fake,
                dispatcher,
                _sysfs: scratch,
            }
        }

        /// Presses with `focused` focused; returns what was stepped, the
        /// level shown and the commands run.
        async fn press_on(
            &mut self,
            focused: Output,
            direction: Direction,
            outputs: &[&str],
        ) -> (Target, Option<u32>, Vec<String>) {
            let press = Press {
                direction,
                step: 5,
                focused: Some(focused),
                outputs: Some(outputs.iter().map(|o| o.to_string()).collect()),
            };
            let (report, level) = oneshot::channel();
            let target = self.dispatcher.dispatch(press, report).await;
            let level = level.await.ok().flatten();
            if let Target::Screen(bus) = target {
                // The screen's write.
                for _ in 0..1000 {
                    if self.dispatcher.screens[&bus].idle() {
                        break;
                    }
                    tokio::task::yield_now().await;
                }
            }
            (target, level, self.fake.take_calls())
        }

        async fn press(
            &mut self,
            name: &str,
            direction: Direction,
        ) -> (Target, Option<u32>, Vec<String>) {
            self.press_on(Output::named(name), direction, ALL).await
        }
    }

    fn calls(list: &[&str]) -> Vec<String> {
        list.iter().map(|call| call.to_string()).collect()
    }

    const PANEL_SET: &str = "brightnessctl -m --class=backlight --device=intel_backlight set 5%";

    /// The detect output of [`ddc::DETECT`] and a screen only ddcutil
    /// names.
    fn detect_2x() -> String {
        format!(
            "{}Display 3\n   I2C bus:          /dev/i2c-9\n   DRM connector:    card1-DP-3\n   \
             Monitor:          SAM:Odyssey G7:HNAT400123\n",
            ddc::DETECT
        )
    }

    fn detect_1x() -> String {
        detect_2x()
            .lines()
            .filter(|line| !line.contains("DRM connector") && !line.contains("drm_connector_id"))
            .map(|line| format!("{line}\n"))
            .collect()
    }

    fn local<F: std::future::Future>(future: F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, future)
    }

    #[test]
    fn a_press_steps_only_the_focused_screen() {
        local(async {
            let mut w = World::new("focused", Wm::Sway, &detect_2x(), &[]);
            assert_eq!(
                w.press("eDP-1", Direction::Up).await,
                (
                    Target::Panel(Some("intel_backlight".into())),
                    Some(55),
                    calls(&[&format!("{PANEL_SET}+")])
                ),
                "focused panel: only its backlight changes, ddcutil is not run"
            );
            assert_eq!(
                w.press("DP-1", Direction::Up).await,
                (
                    Target::Screen(4),
                    Some(45),
                    calls(&[
                        "ddcutil detect --brief",
                        "ddcutil --bus 4 getvcp 10 --brief",
                        "ddcutil --bus 4 setvcp 10 45"
                    ])
                ),
                "focused external screen: only it changes, after one detect"
            );
            assert_eq!(
                w.press("HDMI-A-1", Direction::Down).await,
                (
                    Target::Screen(6),
                    Some(45),
                    calls(&[
                        "ddcutil --bus 6 getvcp 10 --brief",
                        "ddcutil --bus 6 setvcp 10 115"
                    ])
                ),
                "the other external screen changes alone"
            );
            assert_eq!(
                w.press("DP-1", Direction::Up).await,
                (
                    Target::Screen(4),
                    Some(50),
                    calls(&[
                        "ddcutil --bus 4 getvcp 10 --brief",
                        "ddcutil --bus 4 setvcp 10 50"
                    ])
                )
            );
            assert_eq!(
                *w.fake.values.borrow(),
                [(4, (50, 100)), (6, (115, 255)), (9, (10, 50))].into(),
                "the screens kept their own levels"
            );
            assert_eq!(
                w.press("DP-2", Direction::Up).await,
                (Target::Nothing, None, vec![]),
                "a screen without backlight or DDC/CI: nothing changes or shows"
            );
            assert_eq!(
                w.press("eDP-1", Direction::Down).await.2,
                calls(&[&format!("{PANEL_SET}-")]),
                "the panel after an external screen: still no ddcutil"
            );
            assert_eq!(
                w.press_on(Output::named("DP-3"), Direction::Up, &["eDP-1", "DP-3"])
                    .await,
                (
                    Target::Screen(9),
                    Some(26),
                    calls(&[
                        "ddcutil detect --brief",
                        "ddcutil --bus 9 getvcp 10 --brief",
                        "ddcutil --bus 9 setvcp 10 13"
                    ])
                ),
                "new outputs look again; a connector only ddcutil names is found by name"
            );
            assert_eq!(
                w.press_on(Output::named("eDP"), Direction::Up, &["eDP"])
                    .await,
                (
                    Target::Panel(None),
                    Some(55),
                    calls(&["brightnessctl -m --class=backlight set 5%+"])
                ),
                "an unknown output named like a panel steps the first backlight"
            );
            let press = Press {
                direction: Direction::Up,
                step: 5,
                focused: None,
                outputs: None,
            };
            assert_eq!(w.dispatcher.target(&press).await, Target::Nothing);
        });
    }

    #[test]
    fn ddcutil_1x_exclusions_and_identities() {
        local(async {
            let mut w = World::new("old", Wm::Sway, &detect_1x(), &[]);
            assert_eq!(w.press("DP-1", Direction::Up).await.0, Target::Screen(4));
            assert_eq!(
                w.press("HDMI-A-1", Direction::Up).await.0,
                Target::Screen(6)
            );

            let mut w = World::new("exclude", Wm::Sway, &detect_2x(), &["DELL U2415"]);
            assert_eq!(
                w.press("DP-1", Direction::Up).await,
                (Target::Nothing, None, calls(&["ddcutil detect --brief"])),
                "an excluded screen gets no command"
            );

            let mut w = World::new("identity", Wm::Sway, &detect_2x(), &[]);
            let lg = Output {
                model: Some("LG HDR 4K".into()),
                serial: Some("205NTAB1C123".into()),
                ..Output::named("X11-2")
            };
            let (target, level, _) = w.press_on(lg, Direction::Up, ALL).await;
            assert_eq!((target, level), (Target::Screen(6), Some(55)));
        });
    }

    #[test]
    fn i3_finds_outputs_by_their_edid() {
        local(async {
            // nvidia's X driver: DP-0 is the Dell and DP-1 the LG, while the
            // kernel names the Dell's connector DP-1.
            let mut w = World::new("nvidia", Wm::I3, &detect_2x(), &[]);
            *w.fake.x_edids.borrow_mut() = [
                ("DP-0", sample_edid("DEL", "DELL U2415", "7MT0186")),
                ("DP-1", sample_edid("GSM", "LG HDR 4K", "205NTAB1C123")),
                ("eDP-1-1", sample_edid("BOE", "NV140FHM-N4A", "LAPTOP0001")),
            ]
            .map(|(name, edid)| (name.to_string(), edid))
            .into();
            let outputs = ["DP-0", "DP-1", "eDP-1-1"];
            let mut got = Vec::new();
            for name in outputs {
                let (target, level, _) = w
                    .press_on(Output::named(name), Direction::Up, &outputs)
                    .await;
                got.push((target, level));
            }
            assert_eq!(
                got,
                vec![
                    (Target::Screen(4), Some(45)),
                    (Target::Screen(6), Some(55)),
                    (Target::Panel(Some("intel_backlight".into())), Some(55)),
                ]
            );

            // Without /sys/class/drm, the EDID's model and serial find the
            // screen in ddcutil's list.
            let mut w = World::new("no-sysfs", Wm::I3, &detect_1x(), &[]);
            w.fake.connectors.borrow_mut().clear();
            *w.fake.x_edids.borrow_mut() = [(
                "DP-1".to_string(),
                sample_edid("GSM", "LG HDR 4K", "205NTAB1C123"),
            )]
            .into();
            let (target, level, _) = w
                .press_on(Output::named("DP-1"), Direction::Up, &["DP-1"])
                .await;
            assert_eq!((target, level), (Target::Screen(6), Some(55)));
        });
    }

    #[test]
    fn presses_during_a_command_coalesce_into_one_write() {
        local(async {
            let mut w = World::new("coalesce", Wm::Sway, &detect_2x(), &[]);
            let gate = Rc::new(tokio::sync::Semaphore::new(0));
            *w.fake.gate.borrow_mut() = Some(gate.clone());
            let press = |direction| Press {
                direction,
                step: 5,
                focused: Some(Output::named("DP-1")),
                outputs: Some(ALL.iter().map(|o| o.to_string()).collect()),
            };
            // The detect runs first.
            gate.add_permits(1);
            let mut levels = Vec::new();
            for _ in 0..3 {
                let (report, level) = oneshot::channel();
                w.dispatcher.dispatch(press(Direction::Up), report).await;
                levels.push(level);
            }
            // Three presses while getvcp runs: one read, one write.
            gate.add_permits(2);
            let mut got = Vec::new();
            for level in levels {
                got.push(level.await.unwrap());
            }
            assert_eq!(got, vec![Some(45), Some(50), Some(55)]);
            while !w.dispatcher.screens[&4].idle() {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                w.fake.take_calls(),
                calls(&[
                    "ddcutil detect --brief",
                    "ddcutil --bus 4 getvcp 10 --brief",
                    "ddcutil --bus 4 setvcp 10 55"
                ])
            );

            // Presses while setvcp runs move the target; one more write
            // carries the newest.
            let (report, first) = oneshot::channel();
            w.dispatcher.dispatch(press(Direction::Down), report).await;
            gate.add_permits(1); // getvcp
            assert_eq!(first.await.unwrap(), Some(50));
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            let mut later = Vec::new();
            for _ in 0..2 {
                let (report, level) = oneshot::channel();
                w.dispatcher.dispatch(press(Direction::Down), report).await;
                later.push(level.await.unwrap());
            }
            assert_eq!(later, vec![Some(45), Some(40)]);
            gate.add_permits(2);
            while !w.dispatcher.screens[&4].idle() {
                tokio::task::yield_now().await;
            }
            assert_eq!(
                w.fake.take_calls(),
                calls(&[
                    "ddcutil --bus 4 getvcp 10 --brief",
                    "ddcutil --bus 4 setvcp 10 50",
                    "ddcutil --bus 4 setvcp 10 40"
                ])
            );
            assert_eq!(w.fake.values.borrow()[&4], (40, 100));
        });
    }

    #[test]
    fn failures_are_retried_once_then_detect_runs_again() {
        local(async {
            let mut w = World::new("failures", Wm::Sway, &detect_2x(), &[]);
            assert_eq!(w.press("DP-1", Direction::Up).await.1, Some(45));
            w.fake.failing.borrow_mut().insert(4);
            assert_eq!(
                w.press("DP-1", Direction::Up).await,
                (
                    Target::Screen(4),
                    None,
                    calls(&[
                        "ddcutil --bus 4 getvcp 10 --brief",
                        "ddcutil --bus 4 getvcp 10 --brief"
                    ])
                ),
                "a failed read is tried once more"
            );
            w.fake.failing.borrow_mut().clear();
            assert_eq!(
                w.press("DP-1", Direction::Up).await.2,
                calls(&[
                    "ddcutil detect --brief",
                    "ddcutil --bus 4 getvcp 10 --brief",
                    "ddcutil --bus 4 setvcp 10 50"
                ]),
                "two failures in a row: detect again at the next press"
            );
            // A screen whose first read after a detect fails is skipped
            // until the next detect.
            let mut w = World::new("skip", Wm::Sway, &detect_2x(), &[]);
            w.fake.failing.borrow_mut().insert(6);
            assert_eq!(
                w.press("HDMI-A-1", Direction::Up).await.2,
                calls(&[
                    "ddcutil detect --brief",
                    "ddcutil --bus 6 getvcp 10 --brief"
                ])
            );
            w.fake.failing.borrow_mut().clear();
            assert_eq!(
                w.press("HDMI-A-1", Direction::Up).await,
                (Target::Screen(6), None, vec![])
            );
        });
    }

    #[test]
    fn without_ddcutil_external_screens_are_left_alone() {
        local(async {
            let mut w = World::new("no-ddcutil", Wm::Sway, &detect_2x(), &[]);
            w.fake.missing.borrow_mut().insert("ddcutil".into());
            assert_eq!(
                w.press("DP-1", Direction::Up).await,
                (Target::Nothing, None, vec![])
            );
            assert_eq!(w.press("eDP-1", Direction::Up).await.1, Some(55));
        });
    }

    /// A window manager on a socket that answers `GET_OUTPUTS` with sway's
    /// outputs, the focus on `focused`.
    async fn fake_sway(name: &str, focused: Rc<RefCell<String>>) -> (PathBuf, Rc<CommandClient>) {
        let path =
            std::env::temp_dir().join(format!("rwm-brightness-{name}-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        tokio::task::spawn_local(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            while let Ok((kind, _)) = ipc::read_message(&mut stream).await {
                let outputs: Vec<serde_json::Value> = ALL
                    .iter()
                    .map(|name| {
                        serde_json::json!({
                            "name": name, "active": true,
                            "focused": *name == focused.borrow().as_str(),
                        })
                    })
                    .collect();
                let reply = serde_json::to_vec(&outputs).unwrap();
                ipc::write_message(&mut stream, kind, &reply).await.unwrap();
            }
        });
        let client = Rc::new(CommandClient::connect(&path).await.unwrap());
        (path, client)
    }

    #[test]
    fn the_module_takes_presses_in_order_and_shows_their_levels() {
        local(async {
            let (_scratch, drm, backlights) = laptop("module");
            let fake = Rc::new(Fake::default());
            *fake.connectors.borrow_mut() = sysfs::read_connectors(&drm, &backlights);
            *fake.detect.borrow_mut() = detect_2x();
            let config = BrightnessConfig {
                enabled: true,
                step: 5,
                ddc_exclude: vec![],
            };
            let focused = Rc::new(RefCell::new("DP-1".to_string()));
            let (path, client) = fake_sway("module", focused.clone()).await;
            let module = Brightness::start_on(fake.clone(), Wm::Sway, &config, Some(client));
            let up = Request {
                direction: Direction::Up,
                step: None,
            };
            let osd = || {
                fake.calls
                    .borrow()
                    .iter()
                    .filter(|c| c.starts_with("avizo-client"))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            let wait_for_osd = |count: usize| async move {
                for _ in 0..500 {
                    if osd().len() >= count {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            };
            // Three presses on the Dell, the last from `rwm brightness` with
            // its own step.
            module.press(up);
            module.press(up);
            assert!(module.trigger().press(Request {
                direction: Direction::Up,
                step: Some(10),
            }));
            wait_for_osd(3).await;
            assert_eq!(
                osd(),
                calls(&[
                    "avizo-client --image-resource=brightness_medium --progress=0.45",
                    "avizo-client --image-resource=brightness_medium --progress=0.50",
                    "avizo-client --image-resource=brightness_medium --progress=0.60",
                ])
            );
            // The focus moves to the panel; a new step from the drop-ins.
            *focused.borrow_mut() = "eDP-1".to_string();
            module.configure(&BrightnessConfig {
                step: 10,
                ..config.clone()
            });
            module.press(up);
            wait_for_osd(4).await;
            let ran: Vec<String> = fake
                .take_calls()
                .into_iter()
                .filter(|c| !c.starts_with("avizo-client"))
                .collect();
            // The stand-in answers at once, so each press finds the screen
            // idle and starts from its value.
            assert_eq!(
                ran,
                calls(&[
                    "ddcutil detect --brief",
                    "ddcutil --bus 4 getvcp 10 --brief",
                    "ddcutil --bus 4 setvcp 10 45",
                    "ddcutil --bus 4 getvcp 10 --brief",
                    "ddcutil --bus 4 setvcp 10 50",
                    "ddcutil --bus 4 getvcp 10 --brief",
                    "ddcutil --bus 4 setvcp 10 60",
                    "brightnessctl -m --class=backlight --device=intel_backlight set 10%+",
                ])
            );
            // While the window manager restarts, a press waits for it.
            module.set_client(None);
            module.press(up);
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert!(fake.take_calls().is_empty());
            let (path2, client) = fake_sway("module-2", focused.clone()).await;
            module.set_client(Some(client));
            for _ in 0..500 {
                if !fake.calls.borrow().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            assert_eq!(
                fake.take_calls().first().map(String::as_str),
                Some("brightnessctl -m --class=backlight --device=intel_backlight set 10%+")
            );
            let trigger = module.trigger();
            drop(module);
            // The trigger does nothing once the module's tasks have ended.
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(!trigger.press(up));
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(path2);
        });
    }

    #[test]
    fn the_osd_shows_the_level() {
        local(async {
            let fake = Fake::default();
            let mut warned = WarnOnce::default();
            show_level(&fake, Wm::Sway, 55, &mut warned).await;
            show_level(&fake, Wm::I3, 5, &mut warned).await;
            assert_eq!(
                fake.take_calls(),
                calls(&[
                    "avizo-client --image-resource=brightness_medium --progress=0.55",
                    "busctl --user call --auto-start=no --timeout=5 org.gnome.Shell \
                     /org/gnome/Shell org.gnome.Shell ShowOSD a{sv} 2 icon s \
                     display-brightness-symbolic level d 0.05"
                ])
            );
        });
    }
}
