//! `rwm clipboard`: the history picker and the commands that put content
//! back on the clipboard.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use super::history::History;
use super::server::{self, Session};
use super::{Content, Kind, MAX_CONTENT};
use crate::cli::{self, Common};
use crate::wm::control::{self, Request, RequestError};
use crate::wm::{ipc, runtime};
use crate::{logging, picker};

const LOG: &str = "clipboard";
/// How long putting content back may take in all: the commands return
/// within a second of ilia's answer.
const PUT_BACK_TIMEOUT: Duration = Duration::from_millis(900);
/// How long the daemon may take to answer a hand-over; a detached server
/// gets the rest.
const HANDOVER_TIMEOUT: Duration = Duration::from_millis(400);
const CLEAR_ROW: &str = "Clear the clipboard history";

const HELP: &str = "\
Usage: rwm clipboard pick|delete|clear [ILIA-ARGS...]
       rwm clipboard copy
       rwm clipboard serve txt|png

Clipboard history, picked through ilia's text list. The history lives in
$XDG_STATE_HOME/regolith/clipboard (~/.local/state/regolith/clipboard by
default), shared with regolith-clipboard; the daemon's clipboard module
records it.

Actions:
  pick     choose an entry and put it back on the clipboard
  delete   choose an entry and remove it from the history
  clear    remove every entry, after a confirmation
  copy     put standard input (UTF-8 text) on the clipboard
  serve    own the clipboard with standard input until another client
           claims it; the other actions start it, detached, when no daemon
           records the clipboard

ILIA-ARGS are passed on to ilia after -p textlist -l <label> -i <icon>; the
keybindings pass the look's stylesheet with -t.

Content put back goes to the rwm daemon of this window manager when its
clipboard module is on, and is recorded there as a copy; otherwise a
detached rwm process serves it, and the history is left alone.
";

/// `rwm clipboard`.
pub fn main(args: &[String]) -> u8 {
    if let Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    logging::init(false);
    let Some(action) = args.first() else {
        eprint!("{HELP}");
        return cli::USAGE_ERROR;
    };
    let rest = &args[1..];
    match action.as_str() {
        "pick" => pick(rest),
        "delete" => delete(rest),
        "clear" => clear(rest),
        "copy" => match rest.first() {
            None => copy(),
            Some(arg) => cli::usage_error(LOG, &format!("unexpected argument '{arg}'"), HELP),
        },
        "serve" => match rest {
            [kind] => match Kind::from_suffix(kind) {
                Some(kind) => server::run(kind),
                None => cli::usage_error(LOG, &format!("unknown content type '{kind}'"), HELP),
            },
            _ => cli::usage_error(LOG, "serve takes the content type, txt or png", HELP),
        },
        other => cli::usage_error(LOG, &format!("unknown action '{other}'"), HELP),
    }
}

/// Lets the user choose an entry; returns its name.
fn choose_entry(
    history: &History,
    label: &str,
    icon: &str,
    ilia_args: &[String],
) -> Option<String> {
    let names = history.entries();
    let rows: Vec<String> = names
        .iter()
        .enumerate()
        .map(|(number, name)| format!("{}: {}", number + 1, history.describe(name)))
        .collect();
    let answer = picker::choose(LOG, &rows, label, icon, ilia_args)?;
    let position = rows.iter().position(|row| *row == answer)?;
    Some(names[position].clone())
}

fn pick(ilia_args: &[String]) -> u8 {
    let history = History::open();
    let Some(name) = choose_entry(&history, "Clipboard History", "edit-paste", ilia_args) else {
        return 0;
    };
    let content = match history.lock() {
        Ok(locked) => {
            let Some(content) = history.read(&name) else {
                return 0; // Removed meanwhile.
            };
            if let Err(error) = locked.raise(&name) {
                warn_history(&history, &error);
            }
            content
        }
        Err(error) => {
            warn_history(&history, &error);
            return 1;
        }
    };
    put_back(content)
}

fn delete(ilia_args: &[String]) -> u8 {
    let history = History::open();
    let label = "Delete from Clipboard History";
    let Some(name) = choose_entry(&history, label, "edit-delete", ilia_args) else {
        return 0;
    };
    match history.lock().and_then(|locked| locked.delete(&name)) {
        Ok(()) => 0,
        Err(error) => {
            warn_history(&history, &error);
            1
        }
    }
}

fn clear(ilia_args: &[String]) -> u8 {
    let rows = [CLEAR_ROW.to_string()];
    let answer = picker::choose(
        LOG,
        &rows,
        "Clear Clipboard History",
        "edit-clear",
        ilia_args,
    );
    if answer.as_deref() != Some(CLEAR_ROW) {
        return 0;
    }
    let history = History::open();
    match history.lock().and_then(|locked| locked.clear()) {
        Ok(()) => 0,
        Err(error) => {
            warn_history(&history, &error);
            1
        }
    }
}

fn copy() -> u8 {
    let mut data = Vec::new();
    if let Err(error) = std::io::stdin()
        .take(MAX_CONTENT as u64 + 1)
        .read_to_end(&mut data)
    {
        log::error!(target: LOG, "copy: cannot read standard input: {error}");
        return 1;
    }
    if data.len() > MAX_CONTENT {
        log::error!(target: LOG, "copy: standard input is larger than {MAX_CONTENT} bytes");
        return 1;
    }
    if data.is_empty() {
        return 0;
    }
    put_back(Content::new(Kind::Text, data))
}

fn warn_history(history: &History, error: &std::io::Error) {
    log::warn!(target: LOG, "cannot update the history in {}: {error}", history.dir().display());
}

/// Puts `content` on the clipboard of this session: through the daemon when
/// its clipboard module is on, or else through a detached server. Returns
/// the exit status.
pub fn put_back(content: Content) -> u8 {
    let deadline = Instant::now() + PUT_BACK_TIMEOUT;
    match hand_over(&content) {
        Ok(true) => return 0,
        Ok(false) => {}
        Err(error) => log::warn!(target: LOG, "{error}; serving the clipboard without it"),
    }
    match serve_detached(&content, deadline) {
        Ok(()) => 0,
        Err(error) => {
            log::error!(target: LOG, "cannot put the content on the clipboard: {error}");
            1
        }
    }
}

/// Hands `content` to the daemon serving this window manager; false when
/// there is none, or its clipboard module is off.
fn hand_over(content: &Content) -> Result<bool, String> {
    let (Ok(socket), Ok(runtime_dir)) = (ipc::find_socket(), runtime::runtime_dir()) else {
        return Ok(false);
    };
    let instance = runtime::Instance::new(&runtime_dir, &socket);
    let request = Request::Clipboard(content.clone());
    match control::send(&instance.control_socket(), request, HANDOVER_TIMEOUT) {
        Ok(()) => Ok(true),
        Err(RequestError::NoDaemon | RequestError::Refused(_)) => Ok(false),
        Err(RequestError::Failed(error)) => Err(format!("cannot reach the rwm daemon: {error}")),
    }
}

/// Starts `rwm clipboard serve` detached and waits, until `deadline`, for
/// it to own the clipboard.
fn serve_detached(content: &Content, deadline: Instant) -> Result<(), String> {
    Session::current()?;
    let program =
        std::env::current_exe().map_err(|error| format!("cannot find the rwm program: {error}"))?;
    let mut child = Command::new(program)
        .args(["clipboard", "serve", content.kind.suffix()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .current_dir("/")
        // Out of the caller's process group, so that signals meant for the
        // caller's job leave it alone.
        .process_group(0)
        .spawn()
        .map_err(|error| format!("cannot start rwm clipboard serve: {error}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(&content.data)
            .map_err(|error| format!("cannot hand the content to rwm clipboard serve: {error}"))?;
    }
    let Some(stdout) = child.stdout.take() else {
        return Err("rwm clipboard serve has no output".into());
    };
    let (sender, answer) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).take(4096).read_line(&mut line);
        let _ = sender.send(line);
    });
    let line = answer
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| "rwm clipboard serve did not take the clipboard in time".to_string())?;
    match line.trim_end().split_once(' ') {
        _ if line.trim_end() == "ready" => Ok(()),
        Some(("error", message)) => {
            let _ = child.wait();
            Err(message.to_string())
        }
        _ => {
            let _ = child.wait();
            Err("rwm clipboard serve exited without taking the clipboard".into())
        }
    }
}
