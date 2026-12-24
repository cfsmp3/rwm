//! Per-user runtime files.
//!
//! Everything the daemon shares with the short-lived commands lives in
//! `$XDG_RUNTIME_DIR/rwm/`, named after the window manager's socket so that
//! daemons serving different window-manager instances never meet:
//! `<key>.lock` keeps one daemon per socket, `<key>.sock` is its control
//! socket, `<key>.gestures` holds the swipe bindings `rwm gestures` handed
//! over and `<key>.hide-pointer` the settings `rwm hide-pointer` handed
//! over. The focus module's `swap_focus.pid` sits in `$XDG_RUNTIME_DIR`
//! itself, where existing configurations look for it.

use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};

/// Finds the runtime directory: `XDG_RUNTIME_DIR`, or `/run/user/<uid>` when
/// it is unset.
pub fn runtime_dir() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("XDG_RUNTIME_DIR").filter(|path| !path.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_dir() {
            return Ok(path);
        }
        return Err(format!(
            "XDG_RUNTIME_DIR {} is not a directory",
            path.display()
        ));
    }
    let path = PathBuf::from(format!("/run/user/{}", nix::unistd::getuid()));
    if path.is_dir() {
        return Ok(path);
    }
    Err(format!(
        "XDG_RUNTIME_DIR is not set and {} does not exist",
        path.display()
    ))
}

/// The runtime files of the daemon for one window-manager socket.
#[derive(Debug, Clone)]
pub struct Instance {
    dir: PathBuf,
    key: String,
}

impl Instance {
    pub fn new(runtime_dir: &Path, wm_socket: &Path) -> Instance {
        Instance {
            dir: runtime_dir.join("rwm"),
            key: format!("{:016x}", fnv1a(wm_socket.as_os_str().as_bytes())),
        }
    }

    /// Creates the private directory the files live in.
    pub fn create_dir(&self) -> io::Result<()> {
        match std::fs::DirBuilder::new().mode(0o700).create(&self.dir) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => Err(error),
            _ => Ok(()),
        }
    }

    fn path(&self, suffix: &str) -> PathBuf {
        self.dir.join(format!("{}.{suffix}", self.key))
    }

    pub fn control_socket(&self) -> PathBuf {
        self.path("sock")
    }

    pub fn gestures_file(&self) -> PathBuf {
        self.path("gestures")
    }

    pub fn hide_pointer_file(&self) -> PathBuf {
        self.path("hide-pointer")
    }

    /// Takes the daemon lock; `None` when another daemon holds it.
    pub fn lock(&self) -> io::Result<Option<Flock<File>>> {
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.path("lock"))?;
        match Flock::lock(file, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => Ok(Some(lock)),
            Err((_, nix::errno::Errno::EWOULDBLOCK)) => Ok(None),
            Err((_, errno)) => Err(errno.into()),
        }
    }
}

/// Writes `contents` to `path` through a temporary file and a rename, so a
/// reader sees either the old or the new contents.
pub fn write_atomically(path: &Path, contents: &[u8], mode: u32) -> io::Result<()> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.tmp", std::process::id()));
    let temporary = path.with_file_name(name);
    let result = (|| {
        let mut file = File::options()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(mode)
            .open(&temporary)?;
        io::Write::write_all(&mut file, contents)?;
        std::fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// 64-bit FNV-1a: a short, stable name for a socket path.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnv1a_matches_the_reference_values() {
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a(b"a"), 0xaf63_dc4c_8601_ec8c);
    }

    #[test]
    fn instances_differ_per_socket() {
        let runtime = Path::new("/run/user/1000");
        let one = Instance::new(runtime, Path::new("/run/user/1000/i3/ipc-socket.1"));
        let two = Instance::new(runtime, Path::new("/run/user/1000/i3/ipc-socket.2"));
        assert_ne!(one.control_socket(), two.control_socket());
        assert!(one.control_socket().starts_with("/run/user/1000/rwm"));
    }

    #[test]
    fn a_second_lock_is_refused() {
        let dir = std::env::temp_dir().join(format!("rwm-lock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let instance = Instance::new(&dir, Path::new("/socket"));
        instance.create_dir().unwrap();
        let first = instance.lock().unwrap();
        assert!(first.is_some());
        assert!(instance.lock().unwrap().is_none());
        drop(first);
        assert!(instance.lock().unwrap().is_some());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
