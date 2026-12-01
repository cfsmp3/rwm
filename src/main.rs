//! rwm: Regolith's window-manager helpers for i3 and sway, as one program.
//!
//! The program is a set of subcommands (see [`cli`]). The window-manager
//! helpers live under [`wm`]: a resident daemon whose modules are switched on
//! by drop-in configuration files, and the short-lived commands that talk to
//! it. The clipboard history ([`clipboard`]) is one of those modules, with
//! its picker commands; [`emoji`] is the emoji picker.

mod cli;
mod clipboard;
mod emoji;
mod logging;
mod picker;
mod wm;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    ExitCode::from(cli::run(&args))
}
