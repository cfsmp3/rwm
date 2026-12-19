//! What the module reads and runs on the system: programs, the kernel's
//! connectors and the X server's EDIDs. The tests replace it.

use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::time::Duration;

use super::sysfs::{self, Connector, XEdids};
use super::LOG;
use crate::wm::edid;
use crate::wm::x::XConnection;

/// How a command ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandOutput {
    /// The exit status; `None` when it could not run or was killed.
    pub status: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl CommandOutput {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }

    /// What it said about its failure.
    pub fn message(&self) -> String {
        let stderr = self.stderr.trim();
        if stderr.is_empty() {
            self.stdout.trim().to_string()
        } else {
            stderr.to_string()
        }
    }

    fn failure(message: String) -> CommandOutput {
        CommandOutput {
            status: None,
            stdout: String::new(),
            stderr: message,
        }
    }
}

pub type CommandFuture = Pin<Box<dyn Future<Output = CommandOutput>>>;

pub trait System {
    /// Runs `argv` without input; kills it after `timeout`.
    fn run(&self, argv: Vec<String>, timeout: Duration) -> CommandFuture;
    /// Whether `program` is installed (on `PATH`).
    fn installed(&self, program: &str) -> bool;
    /// The kernel's display connectors.
    fn connectors(&self) -> Vec<Connector>;
    /// The EDIDs the X server reports for the named outputs.
    fn x_edids(&self, names: &[String]) -> XEdids;
}

/// The real system.
pub struct Host;

impl System for Host {
    fn run(&self, argv: Vec<String>, timeout: Duration) -> CommandFuture {
        Box::pin(async move {
            let Some((program, args)) = argv.split_first() else {
                return CommandOutput::failure("no command".into());
            };
            let child = tokio::process::Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .spawn();
            let child = match child {
                Ok(child) => child,
                Err(error) => {
                    return CommandOutput::failure(format!("cannot run {program}: {error}"))
                }
            };
            match tokio::time::timeout(timeout, child.wait_with_output()).await {
                Ok(Ok(output)) => CommandOutput {
                    status: output.status.code(),
                    stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                    stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                },
                Ok(Err(error)) => CommandOutput::failure(format!("{program} failed: {error}")),
                Err(_) => CommandOutput::failure(format!(
                    "{program} did not finish within {} s",
                    timeout.as_secs()
                )),
            }
        })
    }

    fn installed(&self, program: &str) -> bool {
        let Some(path) = std::env::var_os("PATH") else {
            return false;
        };
        std::env::split_paths(&path).any(|dir| is_executable(&dir.join(program)))
    }

    fn connectors(&self) -> Vec<Connector> {
        sysfs::read_connectors(
            &PathBuf::from(sysfs::DRM_CLASS),
            &PathBuf::from(sysfs::BACKLIGHT_CLASS),
        )
    }

    fn x_edids(&self, names: &[String]) -> XEdids {
        let result = XConnection::open().and_then(|x| edid::output_edids(&x, names));
        result.unwrap_or_else(|error| {
            log::info!(target: LOG, "cannot read the outputs' EDIDs, using their names: {error}");
            XEdids::new()
        })
    }
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
pub mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::{BTreeMap, HashSet};
    use std::rc::Rc;

    use tokio::sync::Semaphore;

    use super::*;

    /// A system with stand-ins for ddcutil, brightnessctl, busctl and the
    /// OSD that log every command.
    pub struct Fake {
        pub calls: RefCell<Vec<String>>,
        /// The DDC/CI brightness (value, maximum) of each I2C bus.
        pub values: RefCell<BTreeMap<u32, (u32, u32)>>,
        pub detect: RefCell<String>,
        pub connectors: RefCell<Vec<Connector>>,
        pub x_edids: RefCell<XEdids>,
        pub missing: RefCell<HashSet<String>>,
        pub has_backlight: Cell<bool>,
        pub backlight_writable: Cell<bool>,
        /// Buses whose ddcutil commands fail.
        pub failing: RefCell<HashSet<u32>>,
        /// When set, every ddcutil command waits for a permit.
        pub gate: RefCell<Option<Rc<Semaphore>>>,
    }

    impl Default for Fake {
        fn default() -> Fake {
            Fake {
                calls: RefCell::default(),
                values: RefCell::new([(4, (40, 100)), (6, (128, 255)), (9, (10, 50))].into()),
                detect: RefCell::default(),
                connectors: RefCell::default(),
                x_edids: RefCell::default(),
                missing: RefCell::default(),
                has_backlight: Cell::new(true),
                backlight_writable: Cell::new(true),
                failing: RefCell::default(),
                gate: RefCell::default(),
            }
        }
    }

    impl Fake {
        pub fn take_calls(&self) -> Vec<String> {
            std::mem::take(&mut *self.calls.borrow_mut())
        }

        fn answer(&self, argv: &[String]) -> CommandOutput {
            let ok = |stdout: String| CommandOutput {
                status: Some(0),
                stdout,
                stderr: String::new(),
            };
            let fail = |stderr: &str| CommandOutput {
                status: Some(1),
                stdout: String::new(),
                stderr: stderr.into(),
            };
            let words: Vec<&str> = argv.iter().map(String::as_str).collect();
            match words.as_slice() {
                ["brightnessctl", rest @ ..] => {
                    if !self.has_backlight.get() {
                        fail("Device '' not found.")
                    } else if !self.backlight_writable.get() && !rest.contains(&"--pretend") {
                        fail("Can't modify brightness: Permission denied")
                    } else {
                        ok("intel_backlight,backlight,515,55%,937\n".into())
                    }
                }
                ["busctl", ..] | ["avizo-client", ..] => ok(String::new()),
                ["ddcutil", "detect", "--brief"] => ok(self.detect.borrow().clone()),
                ["ddcutil", "--bus", bus, command @ ..] => {
                    let bus: u32 = bus.parse().unwrap();
                    if self.failing.borrow().contains(&bus) {
                        return fail("DDC communication failed");
                    }
                    let mut values = self.values.borrow_mut();
                    let Some((value, maximum)) = values.get(&bus).copied() else {
                        return fail("No monitor detected on bus");
                    };
                    match command {
                        ["getvcp", "10", "--brief"] => ok(format!("VCP 10 C {value} {maximum}\n")),
                        ["setvcp", "10", new] => {
                            values.insert(bus, (new.parse().unwrap(), maximum));
                            ok(String::new())
                        }
                        _ => fail("unexpected"),
                    }
                }
                _ => fail("unexpected"),
            }
        }
    }

    impl System for Fake {
        fn run(&self, argv: Vec<String>, _timeout: Duration) -> CommandFuture {
            self.calls.borrow_mut().push(argv.join(" "));
            let output = self.answer(&argv);
            let gate = self.gate.borrow().clone().filter(|_| argv[0] == "ddcutil");
            Box::pin(async move {
                if let Some(gate) = gate {
                    gate.acquire().await.unwrap().forget();
                }
                output
            })
        }

        fn installed(&self, program: &str) -> bool {
            !self.missing.borrow().contains(program)
        }

        fn connectors(&self) -> Vec<Connector> {
            self.connectors.borrow().clone()
        }

        fn x_edids(&self, _names: &[String]) -> XEdids {
            self.x_edids.borrow().clone()
        }
    }

    #[tokio::test]
    async fn the_host_runs_commands() {
        let output = Host
            .run(
                vec![
                    "sh".into(),
                    "-c".into(),
                    "echo out; echo err >&2; exit 3".into(),
                ],
                Duration::from_secs(10),
            )
            .await;
        assert_eq!(output.status, Some(3));
        assert_eq!(output.stdout, "out\n");
        assert_eq!(output.message(), "err");
        let output = Host
            .run(vec!["rwm-no-such-program".into()], Duration::from_secs(10))
            .await;
        assert!(!output.success());
        assert!(output
            .message()
            .starts_with("cannot run rwm-no-such-program"));
        let output = Host
            .run(vec!["sleep".into(), "5".into()], Duration::from_millis(50))
            .await;
        assert_eq!(output.status, None);
        assert!(Host.installed("sh"));
        assert!(!Host.installed("rwm-no-such-program"));
    }
}
