//! What the clipboard and emoji pickers share: ilia's text list as the
//! chooser, and the per-user state directory.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

/// `$XDG_STATE_HOME/regolith`, or `~/.local/state/regolith` when
/// `XDG_STATE_HOME` is unset, empty or relative.
pub fn state_dir() -> PathBuf {
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|base| base.is_absolute())
        .unwrap_or_else(|| home_dir().join(".local").join("state"));
    base.join("regolith")
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            nix::unistd::User::from_uid(nix::unistd::getuid())
                .ok()
                .flatten()
                .map(|user| user.dir)
        })
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// Shows `rows` in ilia's text list as
/// `ilia -p textlist -l <label> -i <icon> <ilia_args...>` and returns the
/// row printed back, or `None` when nothing was chosen. `component` names
/// the caller in log lines.
pub fn choose(
    component: &str,
    rows: &[String],
    label: &str,
    icon: &str,
    ilia_args: &[String],
) -> Option<String> {
    let mut child = match Command::new("ilia")
        .args(["-p", "textlist", "-l", label, "-i", icon])
        .args(ilia_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(error) => {
            log::warn!(target: component, "cannot run ilia: {error}");
            return None;
        }
    };
    let mut text = String::with_capacity(rows.iter().map(|row| row.len() + 1).sum());
    for row in rows {
        text.push_str(row);
        text.push('\n');
    }
    // Rows are written from a thread of their own while the answer is read:
    // the list may not fit in the pipe, and ilia may exit as soon as the user
    // chooses, before reading every row (the write then fails, which is
    // fine). The thread is not waited for.
    if let Some(mut stdin) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
    }
    let mut answer = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        if let Err(error) = stdout.read_to_end(&mut answer) {
            log::warn!(target: component, "cannot read ilia's answer: {error}");
            answer.clear();
        }
    }
    let _ = child.wait();
    let answer = String::from_utf8_lossy(&answer);
    let answer = answer.trim_end_matches('\n');
    (!answer.is_empty()).then(|| answer.to_string())
}
