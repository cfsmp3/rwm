//! The built-in panel, through brightnessctl, or logind when brightnessctl
//! may not write the backlight.

use std::rc::Rc;
use std::time::Duration;

use tokio::sync::mpsc;

use super::system::System;
use super::{Direction, Report, WarnOnce, LOG};

const TIMEOUT: Duration = Duration::from_secs(10);

/// A backlight as `brightnessctl -m` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backlight {
    pub device: String,
    pub class: String,
    pub value: u32,
    /// The level in percent.
    pub level: u32,
}

/// The backlight in `brightnessctl -m` output: device, class, value, level
/// and maximum.
pub fn parse_brightnessctl(text: &str) -> Option<Backlight> {
    let fields: Vec<&str> = text.trim().split(',').collect();
    let [device, class, value, level, _maximum] = fields.as_slice() else {
        return None;
    };
    let number = |text: &str| {
        (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
            .then(|| text.parse().ok())
            .flatten()
    };
    Some(Backlight {
        device: device.to_string(),
        class: class.to_string(),
        value: number(value)?,
        level: number(level.strip_suffix('%')?)?,
    })
}

/// One press for the panel.
pub struct PanelPress {
    pub direction: Direction,
    pub step: u32,
    /// The connector's own backlight device, when it has one.
    pub device: Option<String>,
    pub report: Report,
}

/// Steps the panel, one press after the other; returns the queue.
pub fn start(system: Rc<dyn System>) -> (mpsc::UnboundedSender<PanelPress>, super::Task) {
    let (sender, mut presses) = mpsc::unbounded_channel::<PanelPress>();
    let task = tokio::task::spawn_local(async move {
        let mut warned = WarnOnce::default();
        while let Some(press) = presses.recv().await {
            let level = step(&*system, &mut warned, &press).await;
            let _ = press.report.send(level);
        }
    });
    (sender, super::Task(task))
}

/// Steps the panel (its device, or the first backlight); returns its new
/// level, or `None` when nothing changed.
pub async fn step(system: &dyn System, warned: &mut WarnOnce, press: &PanelPress) -> Option<u32> {
    if !system.installed("brightnessctl") {
        warned.warn(
            "brightnessctl",
            "brightnessctl is not installed; the built-in panel can't be changed",
        );
        return None;
    }
    let change = format!(
        "{}%{}",
        press.step,
        match press.direction {
            Direction::Up => "+",
            Direction::Down => "-",
        }
    );
    // Never an LED: the class names the backlights only.
    let mut which = vec!["--class=backlight".to_string()];
    if let Some(device) = &press.device {
        which.push(format!("--device={device}"));
    }
    let command = |pretend: bool| {
        let mut argv = vec!["brightnessctl".to_string(), "-m".to_string()];
        if pretend {
            argv.push("--pretend".to_string());
        }
        argv.extend(which.iter().cloned());
        argv.extend(["set".to_string(), change.clone()]);
        argv
    };
    // With -m, set prints the device as "info" does. It fails when there
    // is no backlight device.
    let output = system.run(command(false), TIMEOUT).await;
    if output.success() {
        return parse_brightnessctl(&output.stdout).map(|backlight| backlight.level);
    }
    // brightnessctl writes the backlight itself and fails when the user may
    // not (not in the video group, as on Ubuntu). The value it would set
    // (--pretend) then goes through logind, as in GNOME.
    let output = system.run(command(true), TIMEOUT).await;
    let backlight = output
        .success()
        .then(|| parse_brightnessctl(&output.stdout))
        .flatten()?;
    set_through_logind(system, &backlight)
        .await
        .then_some(backlight.level)
}

/// Sets a backlight with logind's `Session.SetBrightness`.
async fn set_through_logind(system: &dyn System, backlight: &Backlight) -> bool {
    let argv: Vec<String> = [
        "busctl",
        "call",
        "--timeout=5",
        "--allow-interactive-authorization=no",
        "org.freedesktop.login1",
        "/org/freedesktop/login1/session/auto",
        "org.freedesktop.login1.Session",
        "SetBrightness",
        "ssu",
        &backlight.class,
        &backlight.device,
        &backlight.value.to_string(),
    ]
    .iter()
    .map(|arg| arg.to_string())
    .collect();
    let output = system.run(argv, TIMEOUT).await;
    if !output.success() {
        log::warn!(
            target: LOG,
            "cannot set the brightness of the built-in panel: {}",
            output.message()
        );
    }
    output.success()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wm::brightness::system::tests::Fake;

    #[test]
    fn brightnessctl_output_gives_the_device_and_the_level() {
        assert_eq!(
            parse_brightnessctl("intel_backlight,backlight,515,55%,937\n"),
            Some(Backlight {
                device: "intel_backlight".into(),
                class: "backlight".into(),
                value: 515,
                level: 55
            })
        );
        assert_eq!(
            parse_brightnessctl("intel_backlight,backlight,515,55,937"),
            None
        );
        assert_eq!(parse_brightnessctl(""), None);
    }

    async fn panel_step(
        fake: &Fake,
        direction: Direction,
        device: Option<&str>,
    ) -> (Option<u32>, Vec<String>) {
        let (report, _level) = tokio::sync::oneshot::channel();
        let press = PanelPress {
            direction,
            step: 5,
            device: device.map(String::from),
            report,
        };
        let level = step(fake, &mut WarnOnce::default(), &press).await;
        (level, fake.take_calls())
    }

    #[tokio::test]
    async fn the_panel_goes_through_brightnessctl_or_logind() {
        let fake = Fake::default();
        assert_eq!(
            panel_step(&fake, Direction::Up, None).await,
            (
                Some(55),
                vec!["brightnessctl -m --class=backlight set 5%+".to_string()]
            )
        );
        assert_eq!(
            panel_step(&fake, Direction::Up, Some("intel_backlight"))
                .await
                .1,
            vec!["brightnessctl -m --class=backlight --device=intel_backlight set 5%+"]
        );
        // The user may not write the backlight: brightnessctl's value goes
        // through logind.
        fake.backlight_writable.set(false);
        assert_eq!(
            panel_step(&fake, Direction::Down, None).await,
            (
                Some(55),
                vec![
                    "brightnessctl -m --class=backlight set 5%-".to_string(),
                    "brightnessctl -m --pretend --class=backlight set 5%-".to_string(),
                    "busctl call --timeout=5 --allow-interactive-authorization=no \
                     org.freedesktop.login1 /org/freedesktop/login1/session/auto \
                     org.freedesktop.login1.Session SetBrightness ssu backlight \
                     intel_backlight 515"
                        .to_string(),
                ]
            )
        );
        // No backlight device: nothing is set.
        fake.has_backlight.set(false);
        let (level, calls) = panel_step(&fake, Direction::Up, None).await;
        assert_eq!(level, None);
        assert!(calls.iter().all(|call| call.starts_with("brightnessctl")));
        // Without brightnessctl the panel is left alone.
        fake.has_backlight.set(true);
        fake.missing.borrow_mut().insert("brightnessctl".into());
        assert_eq!(panel_step(&fake, Direction::Up, None).await, (None, vec![]));
    }
}
