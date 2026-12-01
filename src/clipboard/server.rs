//! `rwm clipboard serve`: owns the clipboard with what standard input holds
//! until another client claims it or the display connection ends.
//!
//! The commands start it, detached, when no daemon with the `clipboard`
//! module serves the session; it tells them on standard output whether it
//! got the clipboard (`ready`, or `error <message>`), and then lets go of
//! standard output.

use std::io::{Read, Write};

use tokio::time::Instant;

use super::{wayland, x11, Content, Kind, MAX_CONTENT};
use crate::wm::x::XConnection;

const LOG: &str = "clipboard";

/// Which clipboard a command serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Session {
    /// The Wayland clipboard of `$WAYLAND_DISPLAY`.
    Wayland,
    /// The `CLIPBOARD` selection of `$DISPLAY`.
    X11,
}

impl Session {
    pub fn current() -> Result<Session, String> {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        if set("WAYLAND_DISPLAY") {
            Ok(Session::Wayland)
        } else if set("DISPLAY") {
            Ok(Session::X11)
        } else {
            Err("no display: neither WAYLAND_DISPLAY nor DISPLAY is set".into())
        }
    }
}

/// Runs the server; returns the exit status.
pub fn run(kind: Kind) -> u8 {
    let mut data = Vec::new();
    if let Err(error) = std::io::stdin()
        .take(MAX_CONTENT as u64 + 1)
        .read_to_end(&mut data)
    {
        return fail(&format!("cannot read standard input: {error}"));
    }
    if data.len() > MAX_CONTENT {
        return fail(&format!("the content is larger than {MAX_CONTENT} bytes"));
    }
    if data.is_empty() {
        return fail("standard input is empty: nothing to serve");
    }
    let content = Content::new(kind, data);
    let session = match Session::current() {
        Ok(session) => session,
        Err(error) => return fail(&error),
    };
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => return fail(&format!("cannot start: {error}")),
    };
    let local = tokio::task::LocalSet::new();
    let result = match session {
        Session::Wayland => local.block_on(&runtime, serve_wayland(content)),
        Session::X11 => local.block_on(&runtime, serve_x11(content)),
    };
    match result {
        Ok(()) => 0,
        Err(error) => fail(&error),
    }
}

/// Reports a failure to start, on standard output for the command that
/// started the server and in the log.
fn fail(message: &str) -> u8 {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "error {message}");
    let _ = stdout.flush();
    log::error!(target: LOG, "{message}");
    1
}

/// Tells the command that started the server that it owns the clipboard,
/// then lets go of standard output, so no reader waits on it any longer.
fn report_ready() {
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "ready");
    let _ = stdout.flush();
    if let Ok(null) = std::fs::File::options().write(true).open("/dev/null") {
        let _ = nix::unistd::dup2_stdout(null);
    }
}

async fn serve_wayland(content: Content) -> Result<(), String> {
    let mut handle = wayland::spawn(None)?;
    let (reply, answer) = tokio::sync::oneshot::channel();
    handle.hand_over(content, reply);
    answer
        .await
        .unwrap_or_else(|_| Err("the Wayland connection ended".into()))?;
    report_ready();
    handle.finished().await;
    Ok(())
}

async fn serve_x11(content: Content) -> Result<(), String> {
    let x = XConnection::open()?;
    let mut selection = x11::Selection::new(&x, false)?;
    selection.own(&x, content, x11rb::CURRENT_TIME)?;
    report_ready();
    let mut lost = false;
    loop {
        while let Some(event) = x.poll_event() {
            if selection.on_event(&x, &event, None) == x11::Status::Lost {
                lost = true;
            }
        }
        if x.is_broken() || (lost && !selection.transferring()) {
            return Ok(());
        }
        let deadline = selection.deadline();
        tokio::select! {
            () = x.readable() => {}
            () = sleep_until(deadline) => selection.on_deadline(&x),
        }
    }
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
