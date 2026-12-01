//! Log lines on stderr: `rwm: <component>: <message>`.
//!
//! Each component logs with its name as the `log` target, for example
//! `log::warn!(target: "config", ...)`. A message that spans several lines
//! is written as several log lines, each with the prefix.

use std::io::{self, Write};

use log::{LevelFilter, Log, Metadata, Record};

struct Logger;

impl Log for Logger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        metadata.level() <= log::max_level()
    }

    fn log(&self, record: &Record) {
        if self.enabled(record.metadata()) {
            eprint_lines(record.target(), &record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static LOGGER: Logger = Logger;

/// Installs the logger: warnings and errors only, or informational messages
/// as well when `verbose` is set.
pub fn init(verbose: bool) {
    // Only fails when a logger is already installed, which leaves that one.
    let _ = log::set_logger(&LOGGER);
    log::set_max_level(if verbose {
        LevelFilter::Info
    } else {
        LevelFilter::Warn
    });
}

/// Writes `message` to stderr as `rwm: <component>: <line>`, one such line
/// for every line of the message.
pub fn eprint_lines(component: &str, message: &str) {
    // A closed stderr must not take the program down.
    let _ = write_lines(&mut io::stderr().lock(), component, message);
}

fn write_lines(out: &mut impl Write, component: &str, message: &str) -> io::Result<()> {
    let mut lines = message.lines().peekable();
    if lines.peek().is_none() {
        return writeln!(out, "rwm: {component}: ");
    }
    for line in lines {
        writeln!(out, "rwm: {component}: {line}")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(component: &str, message: &str) -> String {
        let mut out = Vec::new();
        write_lines(&mut out, component, message).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_single_line_gets_one_prefix() {
        assert_eq!(written("focus", "toggled"), "rwm: focus: toggled\n");
        assert_eq!(written("focus", ""), "rwm: focus: \n");
    }

    #[test]
    fn every_line_of_a_multi_line_message_is_prefixed() {
        assert_eq!(
            written(
                "config",
                "a.toml: cannot parse: line 1\n  |\n1 | [focus\r\n^; skipped\n"
            ),
            "rwm: config: a.toml: cannot parse: line 1\n\
             rwm: config:   |\n\
             rwm: config: 1 | [focus\n\
             rwm: config: ^; skipped\n"
        );
    }
}
