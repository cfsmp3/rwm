//! Drop-in configuration.
//!
//! Files named `*.toml` are read from four directories, in this order:
//! the packages' `/usr/share/regolith/rwm/conf.d`, the administrator's
//! `/etc/regolith/rwm/conf.d`, the session's
//! `$XDG_RUNTIME_DIR/regolith/rwm/<wm>/conf.d` (`<wm>` is `i3` or `sway`;
//! written for the current login by the session itself) and the user's
//! `$XDG_CONFIG_HOME/regolith/rwm/conf.d` (`~/.config` when `XDG_CONFIG_HOME`
//! is unset). A file in a later directory replaces the file of the same name
//! in an earlier one; the remaining files are applied in name order, so a
//! value set in a later file wins.
//!
//! Every module has a table with an `enabled` switch and its options:
//!
//! ```toml
//! [focus]
//! enabled = true
//! stay_in_workspace = false
//!
//! [workspace-memory]
//! enabled = true
//!
//! [gestures]
//! enabled = true
//!
//! [clipboard]
//! enabled = true
//! history_size = 100
//!
//! [brightness]
//! enabled = true
//! step = 5
//! ddc_exclude = ["DELL U2415", "7MT0186"]
//! ```
//!
//! With no files, every module is off.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::brightness::DEFAULT_STEP;
use crate::clipboard::DEFAULT_HISTORY_SIZE;

const LOG: &str = "config";

pub const SYSTEM_DIRS: &[&str] = &["/usr/share/regolith/rwm/conf.d", "/etc/regolith/rwm/conf.d"];
const USER_DIR: &str = "regolith/rwm/conf.d";
/// The module tables.
const MODULES: &[&str] = &[
    "focus",
    "workspace-memory",
    "gestures",
    "clipboard",
    "brightness",
];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Config {
    pub focus: FocusConfig,
    pub workspace_memory: bool,
    pub gestures: bool,
    pub clipboard: ClipboardConfig,
    pub brightness: BrightnessConfig,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrightnessConfig {
    pub enabled: bool,
    /// The percentage of a screen's range one press changes, when the
    /// binding names none.
    pub step: u32,
    /// Model names and serial numbers of screens never changed over DDC/CI.
    pub ddc_exclude: Vec<String>,
}

impl Default for BrightnessConfig {
    fn default() -> BrightnessConfig {
        BrightnessConfig {
            enabled: false,
            step: DEFAULT_STEP,
            ddc_exclude: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardConfig {
    pub enabled: bool,
    /// How many entries the history keeps.
    pub history_size: usize,
}

impl Default for ClipboardConfig {
    fn default() -> ClipboardConfig {
        ClipboardConfig {
            enabled: false,
            history_size: DEFAULT_HISTORY_SIZE,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusConfig {
    pub enabled: bool,
    pub stay_in_workspace: bool,
}

/// The session's drop-in directory for window manager `wm` (`i3` or
/// `sway`), under the runtime directory.
pub fn session_dir(runtime_dir: &Path, wm: &str) -> PathBuf {
    runtime_dir.join("regolith/rwm").join(wm).join("conf.d")
}

/// The configuration directories, lowest precedence first; `session` is
/// the session's directory, once the window manager is known.
pub fn directories(session: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = SYSTEM_DIRS.iter().map(PathBuf::from).collect();
    dirs.extend(session.map(Path::to_path_buf));
    if let Some(base) = user_config_home() {
        dirs.push(base.join(USER_DIR));
    }
    dirs
}

fn user_config_home() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME").filter(|dir| !dir.is_empty()) {
        return Some(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            nix::unistd::User::from_uid(nix::unistd::getuid())
                .ok()
                .flatten()
                .map(|user| user.dir)
        })?;
    Some(home.join(".config"))
}

impl Config {
    /// Reads the drop-ins from the standard directories, with the
    /// session's directory `session` when it is known.
    pub fn load(session: Option<&Path>) -> Config {
        Config::load_from(&directories(session))
    }

    /// Reads the drop-ins from `dirs`, lowest precedence first.
    pub fn load_from(dirs: &[PathBuf]) -> Config {
        let mut config = Config::default();
        for path in drop_ins(dirs) {
            match std::fs::read_to_string(&path) {
                Ok(text) => config.apply(&path, &text),
                Err(error) => {
                    log::warn!(target: LOG, "{}: cannot read: {error}; skipped", path.display())
                }
            }
        }
        config
    }

    /// Whether any module is switched on, whichever window manager runs.
    pub fn any_enabled(&self) -> bool {
        self.focus.enabled
            || self.workspace_memory
            || self.gestures
            || self.clipboard.enabled
            || self.brightness.enabled
    }

    /// Applies one file's contents; problems are logged with its path.
    fn apply(&mut self, path: &Path, text: &str) {
        let file = path.display();
        let table: toml::Table = match text.parse() {
            Ok(table) => table,
            Err(error) => {
                // The parser's report spans several lines; the logger
                // prefixes each of them.
                let error = error.to_string();
                log::warn!(target: LOG, "{file}: cannot parse: {}; skipped", error.trim());
                return;
            }
        };
        for (name, value) in &table {
            let Some(section) = value.as_table() else {
                log::warn!(target: LOG, "{file}: unknown key '{name}'; ignored");
                continue;
            };
            if !MODULES.contains(&name.as_str()) {
                log::warn!(target: LOG, "{file}: unknown table [{name}]; ignored");
                continue;
            }
            for (key, value) in section {
                if (name.as_str(), key.as_str()) == ("clipboard", "history_size") {
                    self.clipboard.history_size = history_size(value).unwrap_or_else(|| {
                        log::warn!(
                            target: LOG,
                            "{file}: [clipboard] history_size must be an integer greater than \
                             zero; using {DEFAULT_HISTORY_SIZE}"
                        );
                        DEFAULT_HISTORY_SIZE
                    });
                    continue;
                }
                match (name.as_str(), key.as_str()) {
                    ("brightness", "step") => {
                        self.brightness.step = step(value).unwrap_or_else(|| {
                            log::warn!(
                                target: LOG,
                                "{file}: [brightness] step must be an integer from 1 to 100;                                  using {DEFAULT_STEP}"
                            );
                            DEFAULT_STEP
                        });
                        continue;
                    }
                    ("brightness", "ddc_exclude") => {
                        match string_list(value) {
                            Some(list) => self.brightness.ddc_exclude = list,
                            None => log::warn!(
                                target: LOG,
                                "{file}: [brightness] ddc_exclude must be a list of strings; ignored"
                            ),
                        }
                        continue;
                    }
                    _ => {}
                }
                let target = match (name.as_str(), key.as_str()) {
                    ("focus", "enabled") => &mut self.focus.enabled,
                    ("focus", "stay_in_workspace") => &mut self.focus.stay_in_workspace,
                    ("workspace-memory", "enabled") => &mut self.workspace_memory,
                    ("gestures", "enabled") => &mut self.gestures,
                    ("clipboard", "enabled") => &mut self.clipboard.enabled,
                    ("brightness", "enabled") => &mut self.brightness.enabled,
                    _ => {
                        log::warn!(target: LOG, "{file}: unknown key '{key}' in [{name}]; ignored");
                        continue;
                    }
                };
                match value.as_bool() {
                    Some(value) => *target = value,
                    None => log::warn!(
                        target: LOG,
                        "{file}: [{name}] {key} must be true or false; ignored"
                    ),
                }
            }
        }
    }
}

/// A history size: an integer greater than zero.
fn history_size(value: &toml::Value) -> Option<usize> {
    value
        .as_integer()
        .and_then(|size| usize::try_from(size).ok())
        .filter(|size| *size > 0)
}

/// A brightness step: a whole percentage from 1 to 100.
fn step(value: &toml::Value) -> Option<u32> {
    value
        .as_integer()
        .and_then(|step| u32::try_from(step).ok())
        .filter(|step| (1..=100).contains(step))
}

/// A list of strings, without blanks around them or empty entries.
fn string_list(value: &toml::Value) -> Option<Vec<String>> {
    value
        .as_array()?
        .iter()
        .map(|entry| entry.as_str().map(str::trim))
        .filter(|entry| entry != &Some(""))
        .map(|entry| entry.map(String::from))
        .collect()
}

/// The drop-in files that apply, in the order they are applied.
fn drop_ins(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut files: BTreeMap<OsString, PathBuf> = BTreeMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let text = name.to_string_lossy();
            if text.starts_with('.') || !text.ends_with(".toml") {
                continue;
            }
            let path = entry.path();
            // Any entry but a directory replaces the file of the same name
            // in an earlier directory, so a link to /dev/null masks it.
            if !path.is_dir() {
                files.insert(name, path);
            }
        }
    }
    files.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("rwm-config-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }

        fn layer(&self, layer: &str, files: &[(&str, &str)]) -> PathBuf {
            let dir = self.0.join(layer);
            std::fs::create_dir_all(&dir).unwrap();
            for (name, text) in files {
                std::fs::write(dir.join(name), text).unwrap();
            }
            dir
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn nothing_is_on_without_drop_ins() {
        let scratch = Scratch::new("empty");
        let dirs = vec![scratch.0.join("missing")];
        let config = Config::load_from(&dirs);
        assert_eq!(config, Config::default());
        assert!(!config.any_enabled());
    }

    #[test]
    fn any_enabled_counts_every_module() {
        let off = Config::load_from(&[]);
        assert!(!off.any_enabled());
        // Options alone switch nothing on.
        let mut config = off.clone();
        config.focus.stay_in_workspace = true;
        assert!(!config.any_enabled());
        let switches: [fn(&mut Config); 5] = [
            |config| config.focus.enabled = true,
            |config| config.workspace_memory = true,
            |config| config.gestures = true,
            |config| config.clipboard.enabled = true,
            |config| config.brightness.enabled = true,
        ];
        for set in switches {
            let mut config = off.clone();
            set(&mut config);
            assert!(config.any_enabled());
        }
    }

    #[test]
    fn later_layers_replace_files_and_later_names_win() {
        let scratch = Scratch::new("layers");
        let system = scratch.layer(
            "system",
            &[
                ("50-focus.toml", "[focus]\nenabled = true\n"),
                ("60-gestures.toml", "[gestures]\nenabled = true\n"),
            ],
        );
        let user = scratch.layer(
            "user",
            &[
                ("60-gestures.toml", "[workspace-memory]\nenabled = true\n"),
                ("70-focus.toml", "[focus]\nstay_in_workspace = true\n"),
                ("10-off.toml", "[focus]\nenabled = false\n"),
                ("ignored.conf", "[gestures]\nenabled = true\n"),
            ],
        );
        let config = Config::load_from(&[system, user]);
        assert_eq!(
            config,
            Config {
                focus: FocusConfig {
                    enabled: true,
                    stay_in_workspace: true
                },
                workspace_memory: true,
                gestures: false,
                clipboard: ClipboardConfig::default(),
                brightness: BrightnessConfig::default(),
            }
        );
    }

    #[test]
    fn the_session_directory_sits_between_the_system_and_the_user() {
        let scratch = Scratch::new("session");
        let runtime = scratch.0.join("run");
        let session = session_dir(&runtime, "i3");
        assert_eq!(session, runtime.join("regolith/rwm/i3/conf.d"));
        let dirs = directories(Some(&session));
        let system: Vec<PathBuf> = SYSTEM_DIRS.iter().map(PathBuf::from).collect();
        assert_eq!(dirs[..2], system[..]);
        assert_eq!(dirs[2], session);
        assert_eq!(dirs.len(), 4);
        assert!(dirs[3].ends_with(USER_DIR));
        assert_eq!(directories(None).len(), 3);

        // An empty session file switches a package's file off; the user's
        // file of the same name switches it back on.
        let system = scratch.layer(
            "system",
            &[
                ("40_focus.toml", "[focus]\nenabled = true\n"),
                ("40_memory.toml", "[workspace-memory]\nenabled = true\n"),
            ],
        );
        let session = scratch.layer(
            "run/regolith/rwm/i3/conf.d",
            &[("40_focus.toml", ""), ("40_memory.toml", "")],
        );
        let user = scratch.layer(
            "user",
            &[("40_memory.toml", "[workspace-memory]\nenabled = true\n")],
        );
        let config = Config::load_from(&[system.clone(), session.clone()]);
        assert!(!config.any_enabled());
        let config = Config::load_from(&[system, session, user]);
        assert!(!config.focus.enabled);
        assert!(config.workspace_memory);
    }

    #[test]
    fn a_link_to_dev_null_masks_a_file() {
        let scratch = Scratch::new("mask");
        let system = scratch.layer("system", &[("50-focus.toml", "[focus]\nenabled = true\n")]);
        let user = scratch.layer("user", &[]);
        std::os::unix::fs::symlink("/dev/null", user.join("50-focus.toml")).unwrap();
        assert_eq!(Config::load_from(&[system, user]), Config::default());
    }

    #[test]
    fn bad_files_and_values_are_skipped() {
        let scratch = Scratch::new("bad");
        let dir = scratch.layer(
            "conf.d",
            &[
                ("10-broken.toml", "[focus\nenabled = true\n"),
                (
                    "20-mixed.toml",
                    "top = 1\n[focus]\nenabled = true\ncolour = \"red\"\n[other]\nx = 1\n\
                     [gestures]\nenabled = \"yes\"\n[workspace-memory]\nenabled = true\n",
                ),
            ],
        );
        let config = Config::load_from(&[dir]);
        assert!(config.focus.enabled);
        assert!(config.workspace_memory);
        assert!(!config.gestures);
    }

    #[test]
    fn the_clipboard_table_and_its_history_size() {
        let scratch = Scratch::new("clipboard");
        let dir = scratch.layer(
            "conf.d",
            &[
                (
                    "10-on.toml",
                    "[clipboard]\nenabled = true\nhistory_size = 20\n",
                ),
                ("20-size.toml", "[clipboard]\nhistory_size = 30\n"),
            ],
        );
        let config = Config::load_from(&[dir]);
        assert_eq!(
            config.clipboard,
            ClipboardConfig {
                enabled: true,
                history_size: 30
            }
        );
        for (number, bad) in ["0", "-3", "\"50\"", "2.5", "true"].iter().enumerate() {
            let dir = scratch.layer(
                &format!("bad-{number}"),
                &[
                    (
                        "10-on.toml",
                        "[clipboard]\nenabled = true\nhistory_size = 20\n",
                    ),
                    (
                        "20-bad.toml",
                        &format!("[clipboard]\nhistory_size = {bad}\n"),
                    ),
                ],
            );
            let config = Config::load_from(&[dir]);
            assert!(config.clipboard.enabled);
            assert_eq!(config.clipboard.history_size, DEFAULT_HISTORY_SIZE, "{bad}");
        }
    }

    #[test]
    fn the_brightness_table() {
        let scratch = Scratch::new("brightness");
        let dir = scratch.layer(
            "conf.d",
            &[
                ("65-on.toml", "[brightness]\nenabled = true\n"),
                (
                    "90-mine.toml",
                    "[brightness]\nstep = 10\nddc_exclude = [\" DELL U2415 \", \"\", \"7MT0186\"]\n",
                ),
            ],
        );
        let config = Config::load_from(&[dir]);
        assert!(config.any_enabled());
        assert_eq!(
            config.brightness,
            BrightnessConfig {
                enabled: true,
                step: 10,
                ddc_exclude: vec!["DELL U2415".into(), "7MT0186".into()],
            }
        );
        // Off by default, with a 5 % step.
        assert_eq!(Config::load_from(&[]).brightness.step, 5);
        assert!(!Config::load_from(&[]).brightness.enabled);
        for (number, bad) in ["0", "101", "-5", "\"5\"", "2.5"].iter().enumerate() {
            let dir = scratch.layer(
                &format!("bad-{number}"),
                &[("10.toml", &format!("[brightness]\nstep = {bad}\n"))],
            );
            assert_eq!(
                Config::load_from(&[dir]).brightness.step,
                DEFAULT_STEP,
                "{bad}"
            );
        }
        let dir = scratch.layer(
            "bad-list",
            &[
                ("10.toml", "[brightness]\nddc_exclude = [\"A\"]\n"),
                ("20.toml", "[brightness]\nddc_exclude = [\"B\", 3]\n"),
                ("30.toml", "[brightness]\nddc_exclude = \"C\"\n"),
            ],
        );
        assert_eq!(
            Config::load_from(&[dir]).brightness.ddc_exclude,
            vec!["A".to_string()]
        );
    }
}
