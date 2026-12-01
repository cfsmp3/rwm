//! The `workspace-memory` module (i3 only): workspaces go back to their
//! monitor when it returns.
//!
//! When an output goes away (the monitor sleeps, the laptop is undocked),
//! i3 moves its workspaces to another output, and when it comes back i3 only
//! moves back the workspaces the configuration assigns to it. This module
//! gives i3 sway's behaviour:
//!
//! - Monitors are identified by their EDID (see [`super::edid`]), with the
//!   connector name as the fallback.
//! - Every workspace remembers the monitors it lived on, most preferred
//!   first. A workspace that i3 moves off a vanished monitor adds its new
//!   monitor at the end of its list; a workspace the user moves between
//!   present monitors puts the new monitor first.
//! - When a monitor appears, every workspace whose most preferred present
//!   monitor is the new one moves to it. Then each monitor shows the
//!   workspace it showed before the monitor left, and the focus goes back to
//!   where it was.
//! - Workspaces assigned to outputs in the i3 configuration are left to i3.
//!
//! Each update compares the whole layout with the previous one, so the order
//! and number of the events i3 sends while it handles a change do not matter.

use std::collections::{HashMap, HashSet};
use std::io;

use super::edid::monitor_identities;
use super::ipc::CommandClient;
use super::is_py_space;
use super::tree::Tree;
use super::x::XConnection;

const LOG: &str = "workspace-memory";

/// What holds the focus, in a form that survives an i3 restart.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Focus {
    Window(u64),
    Workspace(String),
}

/// A small map that keeps insertion order, as the layout's tables need.
#[derive(Debug, Clone)]
struct Ordered<V> {
    entries: Vec<(String, V)>,
}

impl<V> Default for Ordered<V> {
    fn default() -> Self {
        Ordered {
            entries: Vec::new(),
        }
    }
}

impl<V> Ordered<V> {
    fn get(&self, key: &str) -> Option<&V> {
        self.entries.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    fn contains(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Sets a value; a new key goes last, an existing one keeps its place.
    fn insert(&mut self, key: String, value: V) {
        match self.entries.iter_mut().find(|(k, _)| *k == key) {
            Some(entry) => entry.1 = value,
            None => self.entries.push((key, value)),
        }
    }

    fn remove(&mut self, key: &str) -> Option<V> {
        let at = self.entries.iter().position(|(k, _)| k == key)?;
        Some(self.entries.remove(at).1)
    }

    fn iter(&self) -> impl Iterator<Item = (&String, &V)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }

    fn keys(&self) -> impl Iterator<Item = &String> {
        self.entries.iter().map(|(k, _)| k)
    }

    fn values_mut(&mut self) -> impl Iterator<Item = &mut V> {
        self.entries.iter_mut().map(|(_, v)| v)
    }
}

/// The part of the i3 tree the module cares about, keyed by monitor
/// identity rather than output name.
#[derive(Debug, Clone, Default)]
struct Layout {
    /// monitor -> output name
    outputs: Ordered<String>,
    /// workspace name -> monitor
    placement: Ordered<String>,
    /// monitor -> visible workspace name
    visible: Ordered<String>,
    /// workspace name -> container id
    ids: Ordered<i64>,
    /// workspace name -> workspace number
    nums: HashMap<String, Option<i64>>,
    focus: Option<Focus>,
}

impl Layout {
    fn new(tree: &Tree, identities: &HashMap<String, String>) -> Layout {
        let mut layout = Layout::default();
        for &output in &tree.node(Tree::ROOT).nodes {
            let output = tree.node(output);
            // Skips the internal __i3 output.
            let Some(monitor) = identities
                .get(&output.name)
                .filter(|_| output.kind == "output")
            else {
                continue;
            };
            layout.outputs.insert(monitor.clone(), output.name.clone());
            for &content in &output.nodes {
                let content = tree.node(content);
                if content.kind != "con" {
                    continue; // docks
                }
                for &workspace in &content.nodes {
                    let workspace = tree.node(workspace);
                    let name = workspace.name.clone();
                    layout.placement.insert(name.clone(), monitor.clone());
                    layout.ids.insert(name.clone(), workspace.id);
                    layout.nums.insert(name.clone(), workspace.num);
                    if content.focus.first() == Some(&workspace.id) {
                        layout.visible.insert(monitor.clone(), name);
                    }
                }
            }
        }
        layout.focus =
            tree.find_focused()
                .and_then(|focused| match tree.node(focused).x_window() {
                    Some(window) => Some(Focus::Window(window)),
                    None => tree
                        .workspace(focused)
                        .map(|workspace| Focus::Workspace(tree.node(workspace).name.clone())),
                });
        layout
    }

    fn rename(&mut self, old: &str, new: &str) {
        if let Some(monitor) = self.placement.remove(old) {
            self.placement.insert(new.to_string(), monitor);
        }
        if let Some(id) = self.ids.remove(old) {
            self.ids.insert(new.to_string(), id);
        }
        if let Some(num) = self.nums.remove(old) {
            self.nums.insert(new.to_string(), num);
        }
        for name in self.visible.values_mut() {
            if name == old {
                *name = new.to_string();
            }
        }
        if self.focus == Some(Focus::Workspace(old.to_string())) {
            self.focus = Some(Focus::Workspace(new.to_string()));
        }
    }
}

/// Where every workspace belongs, learned from the changes i3 reports.
#[derive(Default)]
pub struct WorkspaceMemory {
    /// workspace name -> the monitors it lived on, most preferred first
    homes: HashMap<String, Vec<String>>,
    /// monitor -> what every monitor showed just before that monitor left
    departures: HashMap<String, Ordered<String>>,
    /// The focus just before the first monitor went away, until the monitors
    /// come back or the user focuses something else: i3 does not keep the
    /// focus where it was when it moves the workspaces of a vanished output.
    focus_before: Option<Focus>,
    layout: Option<Layout>,
    /// output name -> monitor identity
    identities: HashMap<String, String>,
}

impl WorkspaceMemory {
    pub fn new() -> WorkspaceMemory {
        WorkspaceMemory::default()
    }

    /// Continues on a new connection after an i3 restart, which gives every
    /// container a new id.
    pub fn attach(&mut self) {
        if let Some(layout) = &mut self.layout {
            layout.ids = Ordered::default();
        }
    }

    /// Brings the memory up to date with i3 and restores what returned.
    /// `refresh_identities` reads the EDIDs again (after an output event).
    pub async fn update(
        &mut self,
        i3: &CommandClient,
        x: Option<&XConnection>,
        refresh_identities: bool,
    ) {
        if let Err(error) = self.try_update(i3, x, refresh_identities).await {
            // The next event compares against the last layout read in full.
            log::warn!(target: LOG, "cannot update the workspace memory: {error}");
        }
    }

    async fn try_update(
        &mut self,
        i3: &CommandClient,
        x: Option<&XConnection>,
        refresh_identities: bool,
    ) -> io::Result<()> {
        let tree = i3.get_tree().await?;
        let mut names: Vec<String> = tree
            .node(Tree::ROOT)
            .nodes
            .iter()
            .map(|&output| tree.node(output))
            .filter(|output| output.kind == "output" && !output.name.starts_with("__"))
            .map(|output| output.name.clone())
            .collect();
        names.sort();
        let mut known: Vec<&String> = self.identities.keys().collect();
        known.sort();
        if refresh_identities || names.iter().ne(known) {
            self.identities = monitor_identities(x, &names);
        }
        let mut current = Layout::new(&tree, &self.identities);

        let Some(mut previous) = self.layout.take() else {
            for (name, monitor) in current.placement.iter() {
                self.homes.insert(name.clone(), vec![monitor.clone()]);
            }
            self.layout = Some(current);
            return Ok(());
        };

        self.follow_renames(&mut previous, &current);
        let left: Vec<String> = previous
            .outputs
            .keys()
            .filter(|monitor| !current.outputs.contains(monitor))
            .cloned()
            .collect();
        let arrived: Vec<String> = current
            .outputs
            .keys()
            .filter(|monitor| !previous.outputs.contains(monitor))
            .cloned()
            .collect();
        for monitor in &left {
            log::info!(
                target: LOG,
                "monitor {monitor} ({}) left",
                previous.outputs.get(monitor).map_or("", String::as_str)
            );
            self.departures
                .insert(monitor.clone(), previous.visible.clone());
        }
        if !left.is_empty() && self.focus_before.is_none() {
            self.focus_before = previous.focus.clone();
        } else if left.is_empty() && arrived.is_empty() && current.focus != previous.focus {
            self.focus_before = None; // the user has moved on
        }
        self.learn(&previous, &current);
        if !arrived.is_empty() {
            for monitor in &arrived {
                log::info!(
                    target: LOG,
                    "monitor {monitor} ({}) arrived",
                    current.outputs.get(monitor).map_or("", String::as_str)
                );
            }
            if let Err(error) = self.restore(i3, &mut current, &arrived).await {
                self.layout = Some(previous);
                return Err(error);
            }
        }
        self.layout = Some(current);
        Ok(())
    }

    /// Carries what is known about a workspace over to its new name.
    fn follow_renames(&mut self, previous: &mut Layout, current: &Layout) {
        let old_names: HashMap<i64, String> = previous
            .ids
            .iter()
            .map(|(name, id)| (*id, name.clone()))
            .collect();
        for (name, id) in current.ids.iter() {
            let Some(old) = old_names.get(id) else {
                continue;
            };
            if old == name {
                continue;
            }
            previous.rename(old, name);
            if let Some(homes) = self.homes.remove(old) {
                self.homes.insert(name.clone(), homes);
            }
            for visible in self.departures.values_mut() {
                for workspace in visible.values_mut() {
                    if workspace == old {
                        *workspace = name.clone();
                    }
                }
            }
            if self.focus_before == Some(Focus::Workspace(old.clone())) {
                self.focus_before = Some(Focus::Workspace(name.clone()));
            }
        }
    }

    fn learn(&mut self, previous: &Layout, current: &Layout) {
        for (name, monitor) in current.placement.iter() {
            let before = previous.placement.get(name);
            match (before, self.homes.get_mut(name)) {
                (Some(before), Some(homes)) => {
                    if monitor == before {
                        continue;
                    }
                    if current.outputs.contains(before) {
                        // Its monitor is still here, so the user moved it.
                        log::info!(target: LOG, "workspace {name} now belongs to {monitor}");
                        homes.retain(|home| home != monitor);
                        homes.insert(0, monitor.clone());
                    } else if !homes.contains(monitor) {
                        // i3 moved it off a monitor that went away.
                        homes.push(monitor.clone());
                    }
                }
                _ => {
                    // New, or created again after i3 closed it: it belongs
                    // where it was created.
                    self.homes.insert(name.clone(), vec![monitor.clone()]);
                }
            }
        }
        // Forgets the workspaces i3 has closed.
        self.homes
            .retain(|name, _| current.placement.contains(name));
    }

    /// The most preferred present monitor of a workspace.
    fn target(&self, name: &str, current: &Layout) -> Option<&String> {
        self.homes
            .get(name)?
            .iter()
            .find(|monitor| current.outputs.contains(monitor))
    }

    async fn restore(
        &mut self,
        i3: &CommandClient,
        current: &mut Layout,
        arrived: &[String],
    ) -> io::Result<()> {
        let assigned = assigned_workspaces(&i3.get_config().await?);
        let mut moves: Vec<(String, String)> = Vec::new();
        for (name, monitor) in current.placement.iter() {
            let num = current.nums.get(name).copied().flatten();
            if is_assigned(name, num, &assigned) {
                continue; // i3 places it by itself
            }
            if let Some(home) = self.target(name, current) {
                if arrived.contains(home) && home != monitor {
                    moves.push((name.clone(), home.clone()));
                }
            }
        }
        // What every monitor showed just before the returning ones left.
        let views: Vec<Ordered<String>> = arrived
            .iter()
            .filter_map(|monitor| self.departures.remove(monitor))
            .collect();
        if moves.is_empty() && views.is_empty() {
            return Ok(()); // a monitor never seen before
        }
        let focus = self.focus_before.take().or_else(|| current.focus.clone());

        let visible_before = current.visible.clone();
        for (name, home) in &moves {
            let output = current.outputs.get(home).cloned().unwrap_or_default();
            log::info!(target: LOG, "moving workspace {name} back to {home} ({output})");
            let id = current.ids.get(name).copied().unwrap_or_default();
            if command(
                i3,
                &format!("[con_id={id}] move workspace to output \"{output}\""),
            )
            .await
            {
                // Recorded as done, so it is not taken for the user's move.
                current.placement.insert(name.clone(), home.clone());
            }
        }

        // Shows again what each monitor showed before the monitor left.
        let moved: HashSet<&String> = moves.iter().map(|(name, _)| name).collect();
        let mut show: Ordered<String> = Ordered::default();
        for monitor in current.outputs.keys() {
            let mut wanted = views.iter().find_map(|view| view.get(monitor)).cloned();
            if arrived.contains(monitor) {
                let shown_here = wanted
                    .as_ref()
                    .is_some_and(|name| current.placement.get(name) == Some(monitor));
                if !shown_here {
                    // What it showed is gone or lives elsewhere now: show a
                    // returned workspace rather than the empty one i3 made.
                    wanted = moves
                        .iter()
                        .find(|(name, home)| {
                            home == monitor && current.placement.get(name) == Some(monitor)
                        })
                        .map(|(name, _)| name.clone());
                }
            } else if !visible_before
                .get(monitor)
                .is_some_and(|name| moved.contains(name))
            {
                // A monitor that stayed only gets its old workspace back if
                // the one it shows is leaving; anything else the user chose
                // while the monitor was away.
                continue;
            }
            if let Some(wanted) = wanted {
                if current.placement.get(&wanted) == Some(monitor) {
                    show.insert(monitor.clone(), wanted);
                }
            }
        }
        for (_, name) in show.iter() {
            let id = current.ids.get(name).copied().unwrap_or_default();
            command(i3, &format!("[con_id={id}] focus")).await;
        }

        // Finally gives the focus back.
        match focus {
            Some(Focus::Window(window)) => {
                command(i3, &format!("[id={window}] focus")).await;
            }
            Some(Focus::Workspace(name)) => {
                if let Some(id) = current.ids.get(&name) {
                    command(i3, &format!("[con_id={id}] focus")).await;
                }
            }
            None => {}
        }
        Ok(())
    }
}

/// Runs a command; logs and returns false when it fails.
async fn command(i3: &CommandClient, payload: &str) -> bool {
    match i3.command(payload).await {
        Err(error) => {
            log::warn!(target: LOG, "i3 command failed: {payload}: {error}");
            false
        }
        Ok(replies) => {
            let ok = replies.iter().all(|reply| reply.success);
            if !ok {
                let errors: Vec<&str> = replies
                    .iter()
                    .map(|reply| reply.error.as_deref().unwrap_or(""))
                    .collect();
                log::warn!(target: LOG, "i3 command failed: {payload}: {}", errors.join("; "));
            }
            ok
        }
    }
}

/// The workspace names assigned to outputs in the i3 configuration, from the
/// files i3 loaded after variable substitution (so `set $ws ...` names and
/// included files count).
fn assigned_workspaces(config: &serde_json::Value) -> HashSet<String> {
    let text_of = |value: Option<&serde_json::Value>| {
        value
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    let mut texts: Vec<String> = config
        .get("included_configs")
        .and_then(serde_json::Value::as_array)
        .map(|files| {
            files
                .iter()
                .map(|file| {
                    let replaced = text_of(file.get("variable_replaced_contents"));
                    if replaced.is_empty() {
                        text_of(file.get("raw_contents"))
                    } else {
                        replaced
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    if texts.is_empty() {
        texts.push(text_of(config.get("config")));
    }
    let mut names = HashSet::new();
    for text in texts {
        for line in split_lines(&text.replace("\\\n", " ")) {
            let words = tokenize(line.trim_matches(is_py_space));
            // workspace <name> output <output> [<output> ...]
            if words.len() >= 4 && words[0] == "workspace" && words[2] == "output" {
                names.insert(words[1].clone());
            }
        }
    }
    names
}

/// Whether i3 places this workspace by itself: an assignment names it, or,
/// when the assignment is all digits, its number.
fn is_assigned(name: &str, num: Option<i64>, assigned: &HashSet<String>) -> bool {
    assigned.iter().any(|other| {
        other == name
            || (!other.is_empty()
                && other.bytes().all(|b| b.is_ascii_digit())
                && num.is_some_and(|num| other.parse::<i128>().ok() == Some(i128::from(num))))
    })
}

/// Splits text at line boundaries as Python's `str.splitlines` does.
fn split_lines(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let boundary = matches!(
            c,
            '\n' | '\r'
                | '\u{b}'
                | '\u{c}'
                | '\u{1c}'
                | '\u{1d}'
                | '\u{1e}'
                | '\u{85}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if !boundary {
            continue;
        }
        lines.push(&text[start..at]);
        let mut end = at + c.len_utf8();
        if c == '\r' {
            if let Some((next, '\n')) = chars.peek().copied() {
                chars.next();
                end = next + 1;
            }
        }
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

/// Splits an i3 configuration line into words, honouring "quoted strings"
/// with backslash escapes.
fn tokenize(line: &str) -> Vec<String> {
    let chars: Vec<char> = line.chars().collect();
    let mut words = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if is_py_space(chars[i]) {
            i += 1;
            continue;
        }
        if chars[i] == '"' {
            if let Some((word, end)) = quoted(&chars, i + 1) {
                words.push(word);
                i = end;
                continue;
            }
        }
        let start = i;
        while i < chars.len() && !is_py_space(chars[i]) {
            i += 1;
        }
        words.push(chars[start..i].iter().collect());
    }
    words
}

/// Reads a quoted string whose opening quote is just before `start`;
/// returns it unescaped and the index after the closing quote.
fn quoted(chars: &[char], start: usize) -> Option<(String, usize)> {
    let mut word = String::new();
    let mut i = start;
    while i < chars.len() {
        match chars[i] {
            '"' => return Some((word, i + 1)),
            '\\' if i + 1 < chars.len() && chars[i + 1] != '\n' => {
                word.push(chars[i + 1]);
                i += 2;
            }
            '\\' => return None,
            c => {
                word.push(c);
                i += 1;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_honours_quotes() {
        assert_eq!(
            tokenize(r#"workspace "1: web" output "HDMI \"1\"" DP-1"#),
            vec!["workspace", "1: web", "output", "HDMI \"1\"", "DP-1"]
        );
        assert_eq!(tokenize(r#"a"b c" "d"#), vec!["a\"b", "c\"", "\"d"]);
    }

    #[test]
    fn assignments_are_found_in_loaded_files() {
        let config = serde_json::json!({
            "config": "workspace 9 output X\n",
            "included_configs": [
                {"raw_contents": "workspace $ws1 output DP-1\n",
                 "variable_replaced_contents": "workspace 1 output DP-1\n"},
                {"raw_contents": "workspace \"2: mail\" \\\n output HDMI-1 DP-1\nworkspace 3 gaps 4\n"}
            ]
        });
        let names = assigned_workspaces(&config);
        assert_eq!(
            names,
            HashSet::from(["1".to_string(), "2: mail".to_string()])
        );
        let fallback = assigned_workspaces(&serde_json::json!({"config": "workspace 9 output X"}));
        assert!(fallback.contains("9"));
    }

    #[test]
    fn numbered_assignments_cover_named_workspaces() {
        let assigned = HashSet::from(["1".to_string(), "web".to_string()]);
        assert!(is_assigned("1: web", Some(1), &assigned));
        assert!(is_assigned("web", None, &assigned));
        assert!(!is_assigned("2", Some(2), &assigned));
    }

    #[test]
    fn lines_split_like_python() {
        assert_eq!(
            split_lines("a\r\nb\rc\u{2028}d\n"),
            vec!["a", "b", "c", "d"]
        );
        assert_eq!(split_lines(""), Vec::<&str>::new());
    }

    /// An output's name, its workspaces (name, container id) and the id of
    /// the visible one.
    type OutputSpec<'a> = (&'a str, &'a [(&'a str, i64)], i64);

    fn layout_tree(outputs: &[OutputSpec]) -> Tree {
        let outputs: Vec<serde_json::Value> = outputs
            .iter()
            .map(|(name, workspaces, visible)| {
                let workspaces: Vec<serde_json::Value> = workspaces
                    .iter()
                    .map(|(ws, id)| serde_json::json!({"id": id, "type": "workspace", "name": ws, "num": ws.parse::<i64>().unwrap_or(-1)}))
                    .collect();
                serde_json::json!({"type": "output", "name": name, "nodes": [
                    {"type": "con", "name": "content", "focus": [visible], "nodes": workspaces}
                ]})
            })
            .collect();
        Tree::new(
            serde_json::from_value(serde_json::json!({"type": "root", "nodes": outputs})).unwrap(),
        )
    }

    #[test]
    fn layouts_follow_identities_and_visibility() {
        let tree = layout_tree(&[
            ("DP-1", &[("1", 11), ("2", 12)], 12),
            ("__i3", &[("__i3_scratch", 9)], 9),
        ]);
        let identities = HashMap::from([("DP-1".to_string(), "output:DP-1".to_string())]);
        let layout = Layout::new(&tree, &identities);
        assert_eq!(layout.placement.get("1"), Some(&"output:DP-1".to_string()));
        assert_eq!(layout.visible.get("output:DP-1"), Some(&"2".to_string()));
        assert!(!layout.placement.contains("__i3_scratch"));
    }

    #[test]
    fn displaced_workspaces_remember_their_monitor() {
        let mut memory = WorkspaceMemory::new();
        let identities = HashMap::from([
            ("A".to_string(), "mon-a".to_string()),
            ("B".to_string(), "mon-b".to_string()),
        ]);
        let before = Layout::new(
            &layout_tree(&[("A", &[("1", 1)], 1), ("B", &[("2", 2)], 2)]),
            &identities,
        );
        for (name, monitor) in before.placement.iter() {
            memory.homes.insert(name.clone(), vec![monitor.clone()]);
        }
        // B leaves: i3 moves workspace 2 to A.
        let after = Layout::new(
            &layout_tree(&[("A", &[("1", 1), ("2", 2)], 1)]),
            &identities,
        );
        memory.learn(&before, &after);
        assert_eq!(
            memory.homes["2"],
            vec!["mon-b".to_string(), "mon-a".to_string()]
        );
        // B is back and the user moves workspace 1 to it, then back to A.
        let both = Layout::new(
            &layout_tree(&[("A", &[("2", 2)], 2), ("B", &[("1", 1)], 1)]),
            &identities,
        );
        memory.learn(&after, &both);
        assert_eq!(
            memory.homes["1"],
            vec!["mon-b".to_string(), "mon-a".to_string()]
        );
        let moved = Layout::new(
            &layout_tree(&[("A", &[("1", 1), ("2", 2)], 2), ("B", &[("3", 3)], 3)]),
            &identities,
        );
        memory.learn(&both, &moved);
        assert_eq!(
            memory.homes["1"],
            vec!["mon-a".to_string(), "mon-b".to_string()]
        );
        assert_eq!(memory.homes["3"], vec!["mon-b".to_string()]);
    }
}
