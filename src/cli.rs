//! Command-line dispatch.
//!
//! Every subcommand is one entry in [`COMMANDS`]: a name, a one-line summary
//! for the usage text and the function that runs it with the arguments that
//! follow its name. Nothing here knows about window managers, so commands for
//! other parts of Regolith can be added next to the existing ones.

use crate::{clipboard, emoji, logging, wm};

/// The exit status for command-line mistakes.
pub const USAGE_ERROR: u8 = 2;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// One subcommand.
pub struct Command {
    pub name: &'static str,
    pub summary: &'static str,
    /// Runs the command with the arguments after its name; returns the exit
    /// status.
    pub run: fn(&[String]) -> u8,
}

pub const COMMANDS: &[Command] = &[
    Command {
        name: "daemon",
        summary: "run the resident window-manager helper daemon",
        run: wm::daemon::main,
    },
    Command {
        name: "focus",
        summary: "ask the daemon to focus the previously focused window",
        run: wm::focus::client_main,
    },
    Command {
        name: "gestures",
        summary: "hand touchpad swipe bindings to the daemon",
        run: wm::gestures::client_main,
    },
    Command {
        name: "hide-pointer",
        summary: "hand the pointer-hiding settings for i3 to the daemon",
        run: wm::hide_pointer::client_main,
    },
    Command {
        name: "clipboard",
        summary: "clipboard history through ilia: pick, delete, clear; copy stdin",
        run: clipboard::command::main,
    },
    Command {
        name: "emoji",
        summary: "pick an emoji through ilia and put it on the clipboard",
        run: emoji::main,
    },
];

pub fn usage() -> String {
    let mut text = String::from(
        "Usage: rwm <command> [<args>...]\n\
         \x20      rwm --help | --version\n\
         \n\
         Regolith window-manager helpers for i3 and sway.\n\
         \n\
         Commands:\n",
    );
    let width = COMMANDS.iter().map(|c| c.name.len()).max().unwrap_or(0);
    for command in COMMANDS {
        text.push_str(&format!(
            "  {:width$}   {}\n",
            command.name, command.summary
        ));
    }
    text.push_str("\nRun 'rwm <command> --help' for the options of a command.\n");
    text
}

pub fn print_version() {
    println!("rwm {VERSION}");
}

/// Runs the command line `rwm <args>`; returns the exit status.
pub fn run(args: &[String]) -> u8 {
    let Some(first) = args.first() else {
        eprint!("{}", usage());
        return USAGE_ERROR;
    };
    match first.as_str() {
        "-h" | "--help" => {
            print!("{}", usage());
            0
        }
        "-V" | "--version" => {
            print_version();
            0
        }
        name => match COMMANDS.iter().find(|command| command.name == name) {
            Some(command) => (command.run)(&args[1..]),
            None => {
                eprintln!("rwm: unknown command '{name}'");
                eprint!("{}", usage());
                USAGE_ERROR
            }
        },
    }
}

/// What a subcommand's own `--help` / `--version` handling decided.
pub enum Common {
    /// The arguments asked for help or the version, which has been printed;
    /// exit with status 0.
    Done,
    /// Go on with the command.
    Continue,
}

/// Handles `--help` and `--version` as a subcommand's first argument.
pub fn common_options(args: &[String], help: &str) -> Common {
    match args.first().map(String::as_str) {
        Some("-h" | "--help") => {
            print!("{help}");
            Common::Done
        }
        Some("-V" | "--version") => {
            print_version();
            Common::Done
        }
        _ => Common::Continue,
    }
}

/// Reports a command-line mistake for `command`; returns the exit status.
pub fn usage_error(command: &str, message: &str, help: &str) -> u8 {
    logging::eprint_lines(command, message);
    eprint!("{help}");
    USAGE_ERROR
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn unknown_commands_are_usage_errors() {
        assert_eq!(run(&strings(&["frobnicate"])), USAGE_ERROR);
        assert_eq!(run(&strings(&[])), USAGE_ERROR);
        assert_eq!(run(&strings(&["--bogus"])), USAGE_ERROR);
    }

    #[test]
    fn usage_lists_every_command() {
        let text = usage();
        for command in COMMANDS {
            assert!(text.contains(command.name), "{} missing", command.name);
        }
    }
}
