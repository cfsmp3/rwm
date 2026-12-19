//! External screens over DDC/CI, through ddcutil.
//!
//! Screens are addressed by I2C bus number: choosing a screen any other way
//! makes ddcutil scan every bus first. Each screen has a worker that runs
//! one ddcutil command at a time (see [`Screen`]).

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;

use super::sysfs::{i2c_bus_of_path, Connector, Output};
use super::system::System;
use super::{percent, stepped, Direction, Report, LOG};

/// ddcutil can take seconds per command, more on a busy bus.
pub const DDCUTIL_TIMEOUT: Duration = Duration::from_secs(60);

/// A valid display in `ddcutil detect --brief` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Display {
    pub number: u32,
    pub bus: u32,
    pub model: String,
    pub serial: String,
    /// `card1-DP-1`, from ddcutil 2.x.
    pub connector: Option<String>,
}

/// The valid displays in `ddcutil detect --brief` output.
///
/// `Invalid display` blocks (laptop panels, screens without DDC/CI) and
/// displays without an I2C bus (USB) are left out.
pub fn parse_detect(text: &str) -> Vec<Display> {
    struct Block {
        number: u32,
        bus: Option<u32>,
        model: String,
        serial: String,
        connector: Option<String>,
    }
    let mut blocks: Vec<Block> = Vec::new();
    let mut in_display = false;
    for line in text.lines() {
        if line.starts_with(|c: char| !c.is_whitespace()) {
            let number = line
                .trim()
                .strip_prefix("Display ")
                .filter(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|n| n.parse().ok());
            in_display = number.is_some();
            if let Some(number) = number {
                blocks.push(Block {
                    number,
                    bus: None,
                    model: String::new(),
                    serial: String::new(),
                    connector: None,
                });
            }
            continue;
        }
        let Some(block) = blocks.last_mut().filter(|_| in_display) else {
            continue;
        };
        let (key, value) = line.trim().split_once(':').unwrap_or((line.trim(), ""));
        let value = value.trim();
        match key {
            "I2C bus" => block.bus = i2c_bus_of_path(value),
            "DRM connector" if !value.is_empty() => block.connector = Some(value.to_string()),
            // mfg:model:serial; a model name may itself hold a colon
            "Monitor" if value.matches(':').count() >= 2 => {
                let (_, model_serial) = value.split_once(':').unwrap_or_default();
                let (model, serial) = model_serial.rsplit_once(':').unwrap_or_default();
                block.model = model.trim().to_string();
                block.serial = serial.trim().to_string();
            }
            _ => {}
        }
    }
    blocks
        .into_iter()
        .filter_map(|block| {
            Some(Display {
                number: block.number,
                bus: block.bus?,
                model: block.model,
                serial: block.serial,
                connector: block.connector,
            })
        })
        .collect()
}

/// The display of an output's connector, if exactly one matches: by the
/// connector ddcutil names, or the connector's I2C buses, or else the model
/// and serial number (the connector's EDID, or the window manager's).
pub fn display_for<'a>(
    connector: Option<&Connector>,
    output: &Output,
    displays: &'a [Display],
) -> Option<&'a Display> {
    let same: Vec<&Display> = match connector {
        Some(connector) => {
            if let Some(display) = displays
                .iter()
                .find(|d| d.connector.as_deref() == Some(connector.name.as_str()))
            {
                return Some(display);
            }
            displays
                .iter()
                .filter(|d| d.connector.is_none() && connector.buses.contains(&d.bus))
                .collect()
        }
        // Not in /sys/class/drm: the name of the connector ddcutil found.
        None if output.edid.is_none() => displays
            .iter()
            .filter(|d| {
                d.connector
                    .as_deref()
                    .is_some_and(|name| Connector::named(name).has_name(&output.name))
            })
            .collect(),
        None => Vec::new(),
    };
    if let [one] = same.as_slice() {
        return Some(one);
    }
    let mut identities = Vec::new();
    if let Some(identity) = connector.and_then(|c| c.identity.as_ref()) {
        identities.push((identity.model.clone(), identity.serial.clone()));
    }
    identities.extend(output.model_and_serial());
    let same: Vec<&Display> = displays
        .iter()
        .filter(|d| {
            !d.model.is_empty()
                && identities
                    .iter()
                    .any(|(model, serial)| *model == d.model && *serial == d.serial)
        })
        .collect();
    match same.as_slice() {
        [one] => Some(one),
        _ => None,
    }
}

/// (current, maximum) from `ddcutil getvcp 10 --brief`.
pub fn parse_getvcp(text: &str) -> Option<(u32, u32)> {
    text.lines().find_map(|line| {
        let words: Vec<&str> = line.split(' ').collect();
        match words.as_slice() {
            ["VCP", "10", "C", current, maximum] => {
                let current: u32 = digits(current)?;
                let maximum: u32 = digits(maximum)?;
                (maximum > 0).then_some((current, maximum))
            }
            _ => None,
        }
    })
}

fn digits(text: &str) -> Option<u32> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// A press waiting for the screen's value.
struct Waiting {
    direction: Direction,
    step: u32,
    report: Report,
}

/// What the worker of a screen knows.
#[derive(Default)]
struct State {
    /// Presses of a change whose starting value is not read yet.
    waiting: Vec<Waiting>,
    /// The target of a change, once its starting value is known.
    target: Option<u32>,
    maximum: u32,
    /// Read since the last detect.
    probed: bool,
    /// Its first read after a detect failed: no brightness control.
    skipped: bool,
    /// Not found by the last detect.
    gone: bool,
}

struct Shared {
    bus: u32,
    state: RefCell<State>,
    wake: Notify,
    system: Rc<dyn System>,
    /// Set after a command failed twice: read the connectors and detect the
    /// screens again at the next press.
    look_again: Rc<Cell<bool>>,
}

/// An external screen, by I2C bus, driven one command at a time.
///
/// A change starts with a press that finds the screen idle: the screen's
/// value is read (so changes made with its own buttons count), the presses
/// that came meanwhile are applied in order, and the target is written.
/// Presses during the write move the target, and when the write ends one
/// more write carries the newest target. The change ends when the screen
/// has the newest target, or when a command failed twice.
pub struct Screen {
    shared: Rc<Shared>,
    worker: Option<JoinHandle<()>>,
}

impl Screen {
    pub fn start(bus: u32, system: Rc<dyn System>, look_again: Rc<Cell<bool>>) -> Screen {
        let shared = Rc::new(Shared {
            bus,
            state: RefCell::default(),
            wake: Notify::new(),
            system,
            look_again,
        });
        let worker = tokio::task::spawn_local(drive(shared.clone()));
        Screen {
            shared,
            worker: Some(worker),
        }
    }

    pub fn bus(&self) -> u32 {
        self.shared.bus
    }

    /// Found again by a fresh detect.
    pub fn found(&self) {
        let mut state = self.shared.state.borrow_mut();
        state.probed = false;
        state.skipped = false;
    }

    /// Gone after a fresh detect: no more commands once the running one
    /// ends.
    pub fn retire(mut self) {
        let waiting = {
            let mut state = self.shared.state.borrow_mut();
            state.gone = true;
            std::mem::take(&mut state.waiting)
        };
        drop(waiting);
        self.shared.wake.notify_one();
        // Left to finish its command.
        self.worker = None;
    }

    pub fn press(&self, direction: Direction, step: u32, report: Report) {
        let mut state = self.shared.state.borrow_mut();
        let level = if state.gone || state.skipped {
            None
        } else if let Some(target) = state.target {
            let target = stepped(target, direction, step, state.maximum);
            state.target = Some(target);
            Some(percent(target, state.maximum))
        } else {
            state.waiting.push(Waiting {
                direction,
                step,
                report,
            });
            self.shared.wake.notify_one();
            return;
        };
        let _ = report.send(level);
    }

    /// Whether the worker has nothing to do.
    #[cfg(test)]
    pub fn idle(&self) -> bool {
        let state = self.shared.state.borrow();
        state.waiting.is_empty() && state.target.is_none()
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

async fn ddcutil(shared: &Shared, args: &[&str]) -> Result<String, String> {
    let mut argv = vec![
        "ddcutil".to_string(),
        "--bus".to_string(),
        shared.bus.to_string(),
    ];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    let output = shared.system.run(argv, DDCUTIL_TIMEOUT).await;
    if output.success() {
        Ok(output.stdout)
    } else {
        Err(output.message())
    }
}

async fn drive(shared: Rc<Shared>) {
    loop {
        loop {
            {
                let state = shared.state.borrow();
                if state.gone {
                    return;
                }
                if !state.waiting.is_empty() {
                    break;
                }
            }
            shared.wake.notified().await;
        }
        let probe = {
            let mut state = shared.state.borrow_mut();
            !std::mem::replace(&mut state.probed, true)
        };
        let Some((current, maximum)) = read(&shared, probe).await else {
            let waiting = {
                let mut state = shared.state.borrow_mut();
                state.skipped |= probe;
                std::mem::take(&mut state.waiting)
            };
            for press in waiting {
                let _ = press.report.send(None);
            }
            continue;
        };
        let reports = {
            let mut state = shared.state.borrow_mut();
            if state.gone {
                return;
            }
            state.maximum = maximum;
            let mut target = current;
            let mut reports = Vec::new();
            for press in std::mem::take(&mut state.waiting) {
                target = stepped(target, press.direction, press.step, maximum);
                reports.push((press.report, percent(target, maximum)));
            }
            state.target = Some(target);
            reports
        };
        for (report, level) in reports {
            let _ = report.send(Some(level));
        }
        write_target(&shared, current).await;
    }
}

/// (current, maximum), or `None` after one try (the first read after a
/// detect) or two.
async fn read(shared: &Shared, probe: bool) -> Option<(u32, u32)> {
    let mut error = String::new();
    for _ in 0..if probe { 1 } else { 2 } {
        match ddcutil(shared, &["getvcp", "10", "--brief"]).await {
            Ok(text) => match parse_getvcp(&text) {
                Some(value) => return Some(value),
                None => error = format!("unexpected answer: {}", text.trim()),
            },
            Err(message) => error = message,
        }
    }
    if probe {
        log::info!(
            target: LOG,
            "the screen on I2C bus {} has no brightness control: {error}",
            shared.bus
        );
    } else {
        failed(shared, "read", &error);
    }
    None
}

/// Writes the newest target until the screen has it (`value` now).
async fn write_target(shared: &Shared, mut value: u32) {
    let mut failed_once = false;
    loop {
        {
            let mut state = shared.state.borrow_mut();
            if state.gone {
                return;
            }
            match state.target {
                Some(target) if target == value && !failed_once => {
                    state.target = None;
                    return;
                }
                Some(target) => value = target,
                None => return,
            }
        }
        let result = ddcutil(shared, &["setvcp", "10", &value.to_string()]).await;
        match result {
            Ok(_) => failed_once = false,
            Err(error) if failed_once => {
                shared.state.borrow_mut().target = None;
                failed(shared, "set", &error);
                return;
            }
            Err(_) => failed_once = true,
        }
    }
}

fn failed(shared: &Shared, what: &str, error: &str) {
    let error = if error.is_empty() {
        "ddcutil failed"
    } else {
        error
    };
    log::warn!(
        target: LOG,
        "cannot {what} the brightness of the screen on I2C bus {}: {error}",
        shared.bus
    );
    shared.look_again.set(true);
}

#[cfg(test)]
pub use tests::DETECT;

#[cfg(test)]
mod tests {
    use super::*;

    pub const DETECT: &str = "\
Display 2
   I2C bus:          /dev/i2c-6
   DRM connector:    card1-HDMI-A-1
   drm_connector_id: 102
   Monitor:          GSM:LG HDR 4K:205NTAB1C123

Invalid display
   I2C bus:          /dev/i2c-2
   DRM connector:    card1-eDP-1
   drm_connector_id: 92
   Monitor:          BOE:NV140FHM-N4A:LAPTOP0001

Display 1
   I2C bus:          /dev/i2c-4
   DRM connector:    card1-DP-1
   drm_connector_id: 101
   Monitor:          DEL:DELL U2415:7MT0186

";

    fn display(
        number: u32,
        bus: u32,
        model: &str,
        serial: &str,
        connector: Option<&str>,
    ) -> Display {
        Display {
            number,
            bus,
            model: model.into(),
            serial: serial.into(),
            connector: connector.map(String::from),
        }
    }

    #[test]
    fn detect_output_gives_the_valid_displays() {
        assert_eq!(
            parse_detect(DETECT),
            vec![
                display(2, 6, "LG HDR 4K", "205NTAB1C123", Some("card1-HDMI-A-1")),
                display(1, 4, "DELL U2415", "7MT0186", Some("card1-DP-1")),
            ]
        );
        // ddcutil 1.x: no DRM connector line; a model with a colon; a USB
        // display has no I2C bus.
        let old = "\
Display 1
   I2C bus:  /dev/i2c-4
   EDID synopsis:
      Mfg id:               DEL
   Monitor:             DEL:DELL: U2415:7MT0186
   VCP version:         2.1

Display 2
   USB bus:device:      3:4
   Monitor:             APP:Studio Display:X1

Invalid display
   I2C bus:  /dev/i2c-2
   Monitor:             BOE:NV140FHM-N4A:LAPTOP0001
";
        assert_eq!(
            parse_detect(old),
            vec![display(1, 4, "DELL: U2415", "7MT0186", None)]
        );
        assert_eq!(parse_detect("No displays found.\n"), vec![]);
    }

    #[test]
    fn getvcp_output_gives_the_value_and_the_maximum() {
        assert_eq!(parse_getvcp("VCP 10 C 40 100\n"), Some((40, 100)));
        assert_eq!(parse_getvcp("VCP 10 C 128 255"), Some((128, 255)));
        assert_eq!(parse_getvcp("VCP 10 ERR\n"), None);
        assert_eq!(parse_getvcp("VCP 10 C 5 0\n"), None);
        assert_eq!(parse_getvcp("VCP 10 SNC x01\n"), None);
        assert_eq!(parse_getvcp(""), None);
    }

    #[test]
    fn displays_are_found_by_connector_bus_or_identity() {
        let displays = parse_detect(DETECT);
        let dp1 = Connector::new("card1-DP-1", Vec::new(), [4].into_iter().collect(), None);
        // ddcutil 2.x: by the connector it names
        assert_eq!(
            display_for(Some(&dp1), &Output::named("DP-1"), &displays).map(|d| d.bus),
            Some(4)
        );
        // ddcutil 1.x: by the connector's buses
        let old: Vec<Display> = displays
            .iter()
            .cloned()
            .map(|d| Display {
                connector: None,
                ..d
            })
            .collect();
        let hdmi = Connector::new(
            "card1-HDMI-A-1",
            Vec::new(),
            [6, 7].into_iter().collect(),
            None,
        );
        assert_eq!(
            display_for(Some(&hdmi), &Output::named("HDMI-A-1"), &old).map(|d| d.bus),
            Some(6)
        );
        // No connector: the name of the one ddcutil names, or the model and
        // serial number the window manager reports.
        assert_eq!(
            display_for(None, &Output::named("HDMI-1"), &displays).map(|d| d.bus),
            Some(6)
        );
        let lg = Output {
            model: Some("LG HDR 4K".into()),
            serial: Some("205NTAB1C123".into()),
            ..Output::named("X11-2")
        };
        assert_eq!(display_for(None, &lg, &old).map(|d| d.bus), Some(6));
        assert_eq!(display_for(None, &Output::named("DP-2"), &displays), None);
    }
}
