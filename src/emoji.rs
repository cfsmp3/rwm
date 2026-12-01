//! `rwm emoji`: picks an emoji in ilia's text list and puts it on the
//! clipboard.
//!
//! The list has every fully-qualified emoji of the Unicode `emoji-test.txt`,
//! skin-tone variants included, in the file's order, with its name. Emojis
//! picked before come first, most recently picked first; they are kept in
//! `$XDG_STATE_HOME/regolith/emoji-recent`, one per line as upper-case
//! hexadecimal code points, the file `regolith-emoji` keeps.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::cli::{self, Common};
use crate::clipboard::{command, Content, Kind};
use crate::wm::is_py_space;
use crate::{logging, picker};

const LOG: &str = "emoji";
const EMOJI_TEST: &str = "/usr/share/unicode/emoji/emoji-test.txt";

const HELP: &str = "\
Usage: rwm emoji [ILIA-ARGS...]

Picks an emoji in ilia's text list and puts it on the clipboard. The list
has every fully-qualified emoji of /usr/share/unicode/emoji/emoji-test.txt
(package unicode-data); emojis picked before come first, most recent first,
as kept in $XDG_STATE_HOME/regolith/emoji-recent.

ILIA-ARGS are passed on to ilia after -p textlist -l Emoji -i face-smile-big;
the keybinding passes the look's stylesheet with -t.

The emoji goes to the clipboard the way rwm clipboard copy puts text there.
";

/// `rwm emoji`.
pub fn main(args: &[String]) -> u8 {
    if let Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    logging::init(false);
    let emojis = match std::fs::read_to_string(EMOJI_TEST) {
        Ok(text) => parse_emoji_test(&text),
        Err(error) => {
            logging::eprint_lines(
                LOG,
                &format!("cannot read the emoji list {EMOJI_TEST}: {error}"),
            );
            return 1;
        }
    };
    let names: HashMap<&str, &str> = emojis
        .iter()
        .map(|(emoji, name)| (emoji.as_str(), name.as_str()))
        .collect();
    let recent_file = recent_path();
    let mut recent: Vec<String> = Vec::new();
    for emoji in load_recent(&recent_file) {
        if names.contains_key(emoji.as_str()) && !recent.contains(&emoji) {
            recent.push(emoji);
        }
    }
    let picked: HashSet<&str> = recent.iter().map(String::as_str).collect();
    let order: Vec<&str> = recent
        .iter()
        .map(String::as_str)
        .chain(
            emojis
                .iter()
                .map(|(emoji, _)| emoji.as_str())
                .filter(|emoji| !picked.contains(emoji)),
        )
        .collect();
    let rows: Vec<String> = order
        .iter()
        .map(|emoji| format!("{emoji} {}", names[emoji]))
        .collect();
    let Some(answer) = picker::choose(LOG, &rows, "Emoji", "face-smile-big", args) else {
        return 0;
    };
    let Some(position) = rows.iter().position(|row| *row == answer) else {
        return 0;
    };
    let emoji = order[position].to_string();
    let mut saved = vec![emoji.clone()];
    saved.extend(recent.into_iter().filter(|other| *other != emoji));
    if let Err(error) = save_recent(&recent_file, &saved) {
        log::warn!(target: LOG, "cannot save {}: {error}", recent_file.display());
    }
    command::put_back(Content::new(Kind::Text, emoji.into_bytes()))
}

/// `(emoji, name)` of each fully-qualified emoji, in the file's order. Lines
/// look like `1F468 200D 1F467 ; fully-qualified # 👨‍👧 E4.0 family: man, girl`.
fn parse_emoji_test(text: &str) -> Vec<(String, String)> {
    let mut emojis = Vec::new();
    for line in text.lines() {
        let line = line.trim_matches(is_py_space);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (fields, comment) = line.split_once('#').unwrap_or((line, ""));
        let (codepoints, status) = fields.split_once(';').unwrap_or((fields, ""));
        if status.trim_matches(is_py_space) != "fully-qualified" {
            continue;
        }
        let Some(emoji) = parse_codepoints(codepoints) else {
            continue;
        };
        // The comment holds the emoji, the version it came with, and the
        // name.
        let after_emoji = skip_word(comment);
        let name = if after_emoji.is_empty() {
            ""
        } else {
            skip_word(after_emoji).trim_end_matches(is_py_space)
        };
        emojis.push((emoji, name.to_string()));
    }
    emojis
}

/// What follows the first word of `text` and the whitespace after it.
fn skip_word(text: &str) -> &str {
    let text = text.trim_start_matches(is_py_space);
    let rest = text.find(is_py_space).map_or("", |end| &text[end..]);
    rest.trim_start_matches(is_py_space)
}

/// Space-separated hexadecimal code points; `None` if any does not parse.
fn parse_codepoints(text: &str) -> Option<String> {
    text.split(is_py_space)
        .filter(|part| !part.is_empty())
        .map(|part| {
            let digits = part
                .strip_prefix("0x")
                .or_else(|| part.strip_prefix("0X"))
                .unwrap_or(part);
            u32::from_str_radix(digits, 16)
                .ok()
                .and_then(char::from_u32)
        })
        .collect()
}

fn recent_path() -> PathBuf {
    picker::state_dir().join("emoji-recent")
}

/// The emojis in the recent file, most recent first; lines that do not
/// parse are skipped, and a file that is not ASCII is ignored.
fn load_recent(path: &Path) -> Vec<String> {
    let Ok(bytes) = std::fs::read(path) else {
        return Vec::new();
    };
    let Ok(text) = String::from_utf8(bytes) else {
        return Vec::new();
    };
    if !text.is_ascii() {
        return Vec::new();
    }
    text.split(['\n', '\r', '\u{0b}', '\u{0c}', '\u{1c}', '\u{1d}', '\u{1e}'])
        .filter_map(parse_codepoints)
        .filter(|emoji| !emoji.is_empty())
        .collect()
}

/// Upper-case hexadecimal code points, at least four digits each.
fn as_codepoints(emoji: &str) -> String {
    emoji
        .chars()
        .map(|c| format!("{:04X}", u32::from(c)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn save_recent(path: &Path, recent: &[String]) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
            .create(dir)?;
    }
    let mut text = String::new();
    for emoji in recent {
        text.push_str(&as_codepoints(emoji));
        text.push('\n');
    }
    crate::wm::runtime::write_atomically(path, text.as_bytes(), 0o600)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
# group: Smileys & Emotion
1F600                                                  ; fully-qualified     # 😀 E1.0 grinning face
263A FE0F                                              ; fully-qualified     # ☺️ E0.6 smiling face
263A                                                   ; unqualified         # ☺ E0.6 smiling face
1F44B 1F3FB                                            ; fully-qualified     # 👋🏻 E1.0 waving hand: light skin tone
1F9D1 200D 1F4BB                                       ; fully-qualified     # 🧑‍💻 E12.1 technologist
";

    #[test]
    fn fully_qualified_rows_are_listed_in_file_order() {
        let emojis = parse_emoji_test(SAMPLE);
        let rows: Vec<String> = emojis.iter().map(|(e, n)| format!("{e} {n}")).collect();
        assert_eq!(
            rows,
            [
                "😀 grinning face",
                "☺\u{fe0f} smiling face",
                "👋🏻 waving hand: light skin tone",
                "🧑\u{200d}💻 technologist",
            ]
        );
    }

    #[test]
    fn recent_lines_round_trip() {
        assert_eq!(as_codepoints("☺\u{fe0f}"), "263A FE0F");
        assert_eq!(as_codepoints("©"), "00A9");
        let dir = std::env::temp_dir().join(format!("rwm-emoji-{}", std::process::id()));
        let path = dir.join("regolith").join("emoji-recent");
        save_recent(&path, &["😀".into(), "👋🏻".into()]).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "1F600\n1F44B 1F3FB\n"
        );
        std::fs::write(&path, "1F600\nnot hex\n\n1f44b 1F3FB\r\n110000\n").unwrap();
        assert_eq!(load_recent(&path), ["😀", "👋🏻"]);
        std::fs::write(&path, "1F600\n☺\n").unwrap();
        assert!(load_recent(&path).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
