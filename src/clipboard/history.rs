//! The clipboard history on disk, in the layout `regolith-clipboard` uses,
//! so that either program reads and updates what the other wrote.
//!
//! The history lives in `$XDG_STATE_HOME/regolith/clipboard/` (mode 0700).
//! Each entry is a file named after the SHA-256 of its content, with a
//! `.txt` or `.png` suffix; `index` lists the entry names, most recent first,
//! one per line. Writers hold an exclusive `flock` on `lock` while they work.
//! Every time the index is written, the files it does not list are removed,
//! so removed content does not stay behind on disk.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use nix::fcntl::{Flock, FlockArg};

use super::{Content, Kind};
use crate::picker;

/// How much of a text entry is read to describe it.
const PREVIEW_BYTES: u64 = 64 * 1024;
/// How many characters of a text entry's first line its row shows.
const PREVIEW_CHARS: usize = 80;
const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

pub struct History {
    dir: PathBuf,
}

/// The history's lock, held while it lives.
pub struct Locked<'a> {
    history: &'a History,
    _lock: Flock<File>,
}

impl History {
    /// The history of this user.
    pub fn open() -> History {
        History::at(picker::state_dir().join("clipboard"))
    }

    pub fn at(dir: PathBuf) -> History {
        History { dir }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Creates the private directory if needed and takes the lock, waiting
    /// for other writers.
    pub fn lock(&self) -> io::Result<Locked<'_>> {
        match std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.dir)
        {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        std::fs::set_permissions(&self.dir, std::fs::Permissions::from_mode(0o700))?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.path("lock"))?;
        let lock = Flock::lock(file, FlockArg::LockExclusive).map_err(|(_, errno)| errno)?;
        Ok(Locked {
            history: self,
            _lock: lock,
        })
    }

    /// The entries, most recent first: the names the index lists, once
    /// each, whose files exist.
    pub fn entries(&self) -> Vec<String> {
        let index = std::fs::read(self.path("index")).unwrap_or_default();
        let mut seen = HashSet::new();
        String::from_utf8_lossy(&index)
            .split(crate::wm::is_py_space)
            .filter(|name| is_entry_name(name) && self.path(name).is_file())
            .filter(|name| seen.insert(name.to_string()))
            .map(str::to_string)
            .collect()
    }

    /// An entry's content.
    pub fn read(&self, name: &str) -> Option<Content> {
        let kind = Kind::of_entry(name)?;
        let data = std::fs::read(self.path(name)).ok()?;
        Some(Content::new(kind, data))
    }

    /// The row that stands for an entry in the picker: the first non-blank
    /// line of a text, or an image's dimensions and size.
    pub fn describe(&self, name: &str) -> String {
        let path = self.path(name);
        match Kind::of_entry(name) {
            Some(Kind::Png) => {
                let dimensions = png_dimensions(&path)
                    .map_or_else(|| "?x?".to_string(), |(w, h)| format!("{w}x{h}"));
                let size = std::fs::metadata(&path)
                    .map_or_else(|_| "?".to_string(), |meta| human_size(meta.len()));
                format!("[image {dimensions}, {size}]")
            }
            _ => {
                let mut head = Vec::new();
                match File::open(&path) {
                    Ok(file) => {
                        if file.take(PREVIEW_BYTES).read_to_end(&mut head).is_err() {
                            return String::new();
                        }
                    }
                    Err(_) => return String::new(),
                }
                describe_text(&String::from_utf8_lossy(&head))
            }
        }
    }
}

impl Locked<'_> {
    /// Adds `content` at the top (or moves it there), keeping at most `size`
    /// entries; returns its entry name.
    pub fn add(&self, content: &Content, size: usize) -> io::Result<String> {
        let name = content.entry_name();
        let path = self.history.path(&name);
        if !path.is_file() {
            write_private(&path, &content.data)?;
        }
        let mut names = vec![name.clone()];
        names.extend(self.history.entries().into_iter().filter(|n| *n != name));
        names.truncate(size.max(1));
        self.commit(&names)?;
        Ok(name)
    }

    /// Moves an entry to the top.
    pub fn raise(&self, name: &str) -> io::Result<()> {
        let mut names = self.history.entries();
        if let Some(position) = names.iter().position(|n| n == name) {
            let name = names.remove(position);
            names.insert(0, name);
            self.commit(&names)?;
        }
        Ok(())
    }

    pub fn delete(&self, name: &str) -> io::Result<()> {
        let names: Vec<String> = self
            .history
            .entries()
            .into_iter()
            .filter(|n| n != name)
            .collect();
        self.commit(&names)
    }

    pub fn clear(&self) -> io::Result<()> {
        self.commit(&[])
    }

    /// Writes the index, then removes every file it does not list.
    fn commit(&self, names: &[String]) -> io::Result<()> {
        let mut index = String::new();
        for name in names {
            index.push_str(name);
            index.push('\n');
        }
        write_private(&self.history.path("index"), index.as_bytes())?;
        let keep: HashSet<&str> = names
            .iter()
            .map(String::as_str)
            .chain(["index", "lock"])
            .collect();
        for entry in std::fs::read_dir(&self.history.dir)?.flatten() {
            let name = entry.file_name();
            if !keep.contains(name.to_string_lossy().as_ref()) {
                let path = entry.path();
                if !path.is_dir() || path.is_symlink() {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        Ok(())
    }
}

/// Replaces `path` with `data` through a temporary file in the same
/// directory, readable by the user only.
fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    crate::wm::runtime::write_atomically(path, data, 0o600)
}

/// `<64 hexadecimal digits>.txt` or `.png`.
fn is_entry_name(name: &str) -> bool {
    match name.split_once('.') {
        Some((digest, "txt" | "png")) => {
            digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }
        _ => false,
    }
}

/// The first non-blank line, cut at [`PREVIEW_CHARS`] characters.
pub fn describe_text(text: &str) -> String {
    let Some(first) = py_lines(text).find(|line| !line.chars().all(crate::wm::is_py_space)) else {
        return "[blank text]".to_string();
    };
    match first.char_indices().nth(PREVIEW_CHARS) {
        Some((cut, _)) => format!("{}…", &first[..cut]),
        None => first.to_string(),
    }
}

/// The lines of `text` as Python's `str.splitlines` splits them.
fn py_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let Some((at, c)) = rest.char_indices().find(|(_, c)| is_line_break(*c)) else {
            return Some(std::mem::take(&mut rest));
        };
        let line = &rest[..at];
        let mut next = at + c.len_utf8();
        if c == '\r' && rest[next..].starts_with('\n') {
            next += 1;
        }
        rest = &rest[next..];
        Some(line)
    })
}

fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// The width and height in a PNG file's header.
fn png_dimensions(path: &Path) -> Option<(u32, u32)> {
    let mut head = [0u8; 24];
    File::open(path).ok()?.read_exact(&mut head).ok()?;
    if &head[..8] != PNG_SIGNATURE || &head[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(head[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(head[20..24].try_into().ok()?);
    Some((width, height))
}

/// A size as `regolith-clipboard` writes it: bytes, whole KB, or MB with
/// one decimal, rounded half to even as Python's formatting does.
pub fn human_size(count: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if count < KIB {
        format!("{count} bytes")
    } else if count < MIB {
        format!("{} KB", round_half_even(count, KIB))
    } else {
        let tenths = round_half_even(count.saturating_mul(10), MIB);
        format!("{}.{} MB", tenths / 10, tenths % 10)
    }
}

/// `value / divisor` rounded to the nearest integer, ties to even.
fn round_half_even(value: u64, divisor: u64) -> u64 {
    let (quotient, remainder) = (value / divisor, value % divisor);
    let twice = remainder * 2;
    if twice > divisor || (twice == divisor && quotient % 2 == 1) {
        quotient + 1
    } else {
        quotient
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("rwm-history-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            Scratch(dir)
        }

        fn history(&self) -> History {
            History::at(self.0.join("clipboard"))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn text(value: &str) -> Content {
        Content::new(Kind::Text, value.as_bytes().to_vec())
    }

    #[test]
    fn entries_are_named_by_digest_and_listed_newest_first() {
        let scratch = Scratch::new("add");
        let history = scratch.history();
        let locked = history.lock().unwrap();
        let one = locked.add(&text("one"), 100).unwrap();
        let two = locked.add(&text("two"), 100).unwrap();
        assert_eq!(
            one,
            "7692c3ad3540bb803c020b3aee66cd8887123234ea0c6e7143c0add73ff431ed.txt"
        );
        assert_eq!(history.entries(), vec![two.clone(), one.clone()]);
        // Copying again moves the entry to the top.
        locked.add(&text("one"), 100).unwrap();
        assert_eq!(history.entries(), vec![one.clone(), two.clone()]);
        let index = std::fs::read_to_string(history.dir().join("index")).unwrap();
        assert_eq!(index, format!("{one}\n{two}\n"));
        let mode = std::fs::metadata(history.dir())
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700);
    }

    #[test]
    fn trimming_deleting_and_clearing_remove_the_files() {
        let scratch = Scratch::new("erase");
        let history = scratch.history();
        let locked = history.lock().unwrap();
        let names: Vec<String> = ["a", "b", "c"]
            .iter()
            .map(|value| locked.add(&text(value), 2).unwrap())
            .collect();
        assert_eq!(history.entries(), vec![names[2].clone(), names[1].clone()]);
        assert!(!history.dir().join(&names[0]).exists());
        std::fs::write(history.dir().join("stray"), "left behind").unwrap();
        locked.delete(&names[1]).unwrap();
        assert_eq!(history.entries(), vec![names[2].clone()]);
        assert!(!history.dir().join(&names[1]).exists());
        assert!(!history.dir().join("stray").exists());
        locked.raise(&names[2]).unwrap();
        locked.clear().unwrap();
        assert!(history.entries().is_empty());
        let mut left: Vec<String> = std::fs::read_dir(history.dir())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, ["index", "lock"]);
    }

    #[test]
    fn the_index_is_read_leniently() {
        let scratch = Scratch::new("index");
        let history = scratch.history();
        let locked = history.lock().unwrap();
        let name = locked.add(&text("kept"), 100).unwrap();
        let missing = format!("{}.txt", "0".repeat(64));
        std::fs::write(
            history.dir().join("index"),
            format!("{name} junk {missing}\n{name}\n../index\n"),
        )
        .unwrap();
        assert_eq!(history.entries(), vec![name]);
    }

    #[test]
    fn rows_describe_entries() {
        assert_eq!(describe_text("\n  \n first line\nsecond"), " first line");
        assert_eq!(describe_text(" \t\r\n"), "[blank text]");
        assert_eq!(describe_text(""), "[blank text]");
        assert_eq!(describe_text("a\u{2028}b"), "a");
        assert_eq!(describe_text("\u{1f}\nx"), "x");
        let long = "é".repeat(81);
        assert_eq!(describe_text(&long), format!("{}…", "é".repeat(80)));
        assert_eq!(describe_text(&"x".repeat(80)), "x".repeat(80));
    }

    #[test]
    fn sizes_are_written_like_regolith_clipboard() {
        assert_eq!(human_size(0), "0 bytes");
        assert_eq!(human_size(1023), "1023 bytes");
        assert_eq!(human_size(1024), "1 KB");
        assert_eq!(human_size(1536), "2 KB");
        assert_eq!(human_size(2560), "2 KB");
        assert_eq!(human_size(65536), "64 KB");
        assert_eq!(human_size(1024 * 1024 - 1), "1024 KB");
        assert_eq!(human_size(1024 * 1024), "1.0 MB");
        assert_eq!(human_size(1024 * 1024 * 5 / 4), "1.2 MB");
        assert_eq!(human_size(1024 * 1024 * 7 / 4), "1.8 MB");
    }

    #[test]
    fn png_rows_show_the_header_dimensions() {
        let scratch = Scratch::new("png");
        let history = scratch.history();
        let locked = history.lock().unwrap();
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend_from_slice(&[0, 0, 0, 13]);
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&640u32.to_be_bytes());
        png.extend_from_slice(&480u32.to_be_bytes());
        png.resize(2000, 0);
        let name = locked
            .add(&Content::new(Kind::Png, png.clone()), 100)
            .unwrap();
        assert!(name.ends_with(".png"));
        assert_eq!(history.describe(&name), "[image 640x480, 2 KB]");
        let broken = locked
            .add(&Content::new(Kind::Png, b"not a png".to_vec()), 100)
            .unwrap();
        assert_eq!(history.describe(&broken), "[image ?x?, 9 bytes]");
    }
}
