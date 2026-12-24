//! The window-manager helpers: the daemon, its modules and the commands
//! that talk to it.

pub mod config;
pub mod control;
pub mod daemon;
pub mod edid;
pub mod focus;
pub mod gestures;
pub mod ipc;
pub mod runtime;
pub mod tree;
pub mod workspace_memory;
pub mod workspace_step;
pub mod x;

/// Whitespace as Python's `str.isspace` sees it, for parsing done the way
/// the Python helpers did it.
pub fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}
