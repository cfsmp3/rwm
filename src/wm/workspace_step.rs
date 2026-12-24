//! The `workspace-step` module (i3 and sway): next and previous workspace
//! keys that can stop at the first and the last workspace instead of
//! wrapping around.
//!
//! A press arrives as a binding whose command is
//! `nop rwm workspace-step next|prev|next_on_output|prev_on_output`. The
//! window manager does nothing for it itself, but reports it to the daemon
//! as a binding event, one per press and in the order the presses reached
//! it. The daemon carries the presses out one at a time, in that order, each
//! from where the previous one left the focus, so presses that pile up while
//! the session is busy, the repeats of a held key and next and previous
//! presses mixed together all count once each.
//!
//! Every press reads the resource `wm.workspace.wrap`, so a changed value
//! applies to the next press without a reload: under i3 from the X resource
//! database, as `set_from_resource` reads it (the `RESOURCE_MANAGER`
//! property of the root window, or the files X falls back to), under sway
//! from trawl (`trawlcat`).
//!
//! - By default, and for every value other than `no` or `false` (blanks
//!   around it and letter case ignored), the window manager's own
//!   `workspace next|prev|next_on_output|prev_on_output` runs, which wraps
//!   around at the ends.
//! - With `no` or `false` the step stops at the ends. It follows the
//!   workspace list the window manager reports, in its order: for `next` and
//!   `prev`, the numbered workspaces (number 0 or more) by number, those
//!   sharing a number in the reported order, then every other workspace in
//!   the reported order; for `next_on_output` and `prev_on_output`, the
//!   workspaces on the focused workspace's output. Past the last (next) or
//!   before the first (prev) workspace nothing is sent to the window
//!   manager, so the focus, an empty focused workspace and
//!   `workspace_auto_back_and_forth` are left alone.

use std::process::Stdio;
use std::time::Duration;

use x11rb::resource_manager;

use super::ipc::{CommandClient, WorkspaceInfo as Workspace};
use super::tree::{NodeId, Tree};
use super::x::XConnection;

const LOG: &str = "workspace-step";
/// The resource that decides whether the steps wrap around.
pub const RESOURCE: &str = "wm.workspace.wrap";
/// The values of [`RESOURCE`] that make the steps stop at the ends.
const STOP_VALUES: &[&str] = &["no", "false"];
/// A resource lookup that takes longer than this counts as unset.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(2);
/// Single arguments that sway's `workspace` command reads as keywords even
/// when quoted (compared without regard to case), so it cannot switch to a
/// workspace of such a name. sway refuses to create workspaces named after
/// its other keywords (next, prev, current, number, ...).
const SWAY_KEYWORDS: &[&str] = &["output", "gaps", "--no-auto-back-and-forth"];

/// One of the four relative workspace steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Next,
    Prev,
    NextOnOutput,
    PrevOnOutput,
}

impl Direction {
    pub const ALL: [Direction; 4] = [
        Direction::Next,
        Direction::Prev,
        Direction::NextOnOutput,
        Direction::PrevOnOutput,
    ];

    /// The word the window manager's `workspace` command takes.
    pub fn word(self) -> &'static str {
        match self {
            Direction::Next => "next",
            Direction::Prev => "prev",
            Direction::NextOnOutput => "next_on_output",
            Direction::PrevOnOutput => "prev_on_output",
        }
    }

    pub fn parse(word: &str) -> Option<Direction> {
        Direction::ALL
            .into_iter()
            .find(|direction| direction.word() == word)
    }

    fn forward(self) -> bool {
        matches!(self, Direction::Next | Direction::NextOnOutput)
    }

    fn on_output(self) -> bool {
        matches!(self, Direction::NextOnOutput | Direction::PrevOnOutput)
    }
}

/// The presses a binding's command asks for: each
/// `nop rwm workspace-step <direction>` it holds, alone or among the
/// commands it chains.
pub fn binding_presses(command: &str) -> Vec<Direction> {
    command
        .split([';', ','])
        .filter_map(|part| {
            let words: Vec<&str> = part.split_whitespace().collect();
            match words[..] {
                [nop, "rwm", "workspace-step", direction] if nop.eq_ignore_ascii_case("nop") => {
                    Direction::parse(direction)
                }
                _ => None,
            }
        })
        .collect()
}

/// Whether a `wm.workspace.wrap` value keeps the window manager's own,
/// wrapping steps.
pub fn wraps(value: &str) -> bool {
    let value = value.trim_matches(super::is_py_space).to_lowercase();
    !STOP_VALUES.contains(&value.as_str())
}

/// `wm.workspace.wrap` in an X resource database, "" when unset. Only the
/// name is looked up, without a class, as `set_from_resource` does.
pub fn resource_in(database: &resource_manager::Database) -> String {
    database.get_string(RESOURCE, "").unwrap_or("").to_string()
}

/// `wm.workspace.wrap` as i3's `set_from_resource` reads it, "" when unset
/// or unreadable.
pub fn x_resource(x: Option<&XConnection>) -> String {
    let Some(x) = x else {
        log::warn!(target: LOG, "no X connection; cannot read {RESOURCE}");
        return String::new();
    };
    match resource_manager::new_from_default(x.conn()) {
        Ok(database) => resource_in(&database),
        Err(error) => {
            x.fail(&error);
            log::warn!(target: LOG, "cannot read {RESOURCE}: {error}");
            String::new()
        }
    }
}

/// `wm.workspace.wrap` as sway's `set_from_resource` reads it, from trawl;
/// "" when unset or unreadable.
pub async fn trawl_resource() -> String {
    let child = tokio::process::Command::new("trawlcat")
        .args([RESOURCE, ""])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(child) => child,
        Err(error) => {
            log::warn!(target: LOG, "cannot run trawlcat to read {RESOURCE}: {error}");
            return String::new();
        }
    };
    match tokio::time::timeout(LOOKUP_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).into_owned(),
        Ok(Err(error)) => {
            log::warn!(target: LOG, "cannot read {RESOURCE} from trawlcat: {error}");
            String::new()
        }
        Err(_) => {
            log::warn!(target: LOG, "trawlcat did not answer; {RESOURCE} counts as unset");
            String::new()
        }
    }
}

/// The workspace number, -1 for a named workspace.
fn number(workspace: &Workspace) -> i64 {
    workspace.num.filter(|num| *num >= 0).unwrap_or(-1)
}

/// The focused workspace's place in the order a direction walks, and that
/// order, from the reported workspace list; `None` without a focused
/// workspace.
fn visiting_order(
    workspaces: &[Workspace],
    direction: Direction,
) -> Option<(usize, Vec<&Workspace>)> {
    let focused = workspaces.iter().find(|workspace| workspace.focused)?;
    let order: Vec<&Workspace> = if direction.on_output() {
        workspaces
            .iter()
            .filter(|workspace| workspace.output == focused.output)
            .collect()
    } else {
        // A stable sort: workspaces sharing a number keep the reported order.
        let mut numbered: Vec<&Workspace> = workspaces
            .iter()
            .filter(|workspace| number(workspace) >= 0)
            .collect();
        numbered.sort_by_key(|workspace| number(workspace));
        numbered.extend(workspaces.iter().filter(|workspace| number(workspace) < 0));
        numbered
    };
    let at = order
        .iter()
        .position(|workspace| std::ptr::eq(*workspace, focused))?;
    Some((at, order))
}

/// The workspace a step that stops at the ends goes to; `None` at an end.
fn stop_target(workspaces: &[Workspace], direction: Direction) -> Option<&Workspace> {
    let (at, order) = visiting_order(workspaces, direction)?;
    let next = if direction.forward() {
        at.checked_add(1)?
    } else {
        at.checked_sub(1)?
    };
    order.get(next).copied()
}

/// A workspace name as one argument for the window manager's command
/// parser.
///
/// i3 unescapes `\"` and `\\` inside double quotes. sway keeps every
/// backslash (one before a quote keeps the quote too, and ends nothing),
/// removes the quotes and then replaces `$variables`: `$$` stands for `$`,
/// and a `$` right after a single backslash stays as it is. So for sway,
/// double quotes go between single quotes and everything else between
/// double quotes, in adjacent runs that sway joins into one argument.
pub fn quote_name(name: &str, sway: bool) -> String {
    if !sway {
        return format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""));
    }
    let chars: Vec<char> = name.chars().collect();
    let mut escaped = Vec::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        let after_one_backslash =
            i >= 1 && chars[i - 1] == '\\' && !(i >= 2 && chars[i - 2] == '\\');
        escaped.push(c);
        if c == '$' && !after_one_backslash {
            escaped.push('$');
        }
    }
    // Runs of anything but quotes and backslashes, a backslash taking the
    // character after it along (except a newline); a quote, or a backslash
    // that takes nothing along, makes a run of its own.
    let mut parts: Vec<String> = Vec::new();
    let mut run = String::new();
    let mut rest = escaped.into_iter().peekable();
    while let Some(c) = rest.next() {
        match c {
            '"' | '\\' => {
                if c == '\\' {
                    if let Some(&next) = rest.peek() {
                        if next != '\n' {
                            run.push(c);
                            run.push(next);
                            rest.next();
                            continue;
                        }
                    }
                }
                if !run.is_empty() {
                    parts.push(std::mem::take(&mut run));
                }
                parts.push(c.to_string());
            }
            _ => run.push(c),
        }
    }
    if !run.is_empty() {
        parts.push(run);
    }
    parts
        .iter()
        .map(|part| {
            if part == "\"" {
                "'\"'".to_string()
            } else {
                format!("\"{part}\"")
            }
        })
        .collect()
}

/// What a press that stops at the ends does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Nothing: the focused workspace is at the end, or there is none.
    Stay,
    /// Runs this command.
    Run(String),
    /// Focuses the container the workspace of this id would focus, found in
    /// the window tree (sway, for a hidden workspace named like a keyword).
    FocusInside { workspace: i64, name: String },
}

/// The plan for a step that stops at the ends.
///
/// `workspace --no-auto-back-and-forth <name>` everywhere, except for the
/// names sway's workspace command takes for keywords. There, the same
/// switch is made through what the workspace shows: its output when it is
/// visible, else the container it would focus (a hidden workspace always
/// holds one, since sway drops an empty workspace once it is left).
pub fn stop_plan(workspaces: &[Workspace], direction: Direction, sway: bool) -> Plan {
    let Some(target) = stop_target(workspaces, direction) else {
        return Plan::Stay;
    };
    let keyword = SWAY_KEYWORDS
        .iter()
        .any(|keyword| target.name.to_lowercase() == *keyword);
    if !(sway && keyword) {
        return Plan::Run(format!(
            "workspace --no-auto-back-and-forth {}",
            quote_name(&target.name, sway)
        ));
    }
    if target.visible {
        let output = target.output.as_deref().unwrap_or_default();
        return Plan::Run(format!("focus output {}", quote_name(output, sway)));
    }
    Plan::FocusInside {
        workspace: target.id,
        name: target.name.clone(),
    }
}

/// The container sway focuses on switching to a workspace: each node's
/// focus list followed from the workspace down. `None` if the workspace is
/// not in the tree or holds no container.
pub fn focus_inside(tree: &Tree, workspace: i64) -> Option<i64> {
    let start: NodeId = std::iter::once(Tree::ROOT)
        .chain(tree.all())
        .find(|id| tree.node(*id).id == workspace)?;
    let mut current = start;
    loop {
        let node = tree.node(current);
        let Some(first) = node.focus.first() else {
            break;
        };
        let child = node
            .nodes
            .iter()
            .chain(&node.floating_nodes)
            .copied()
            .find(|child| tree.node(*child).id == *first);
        match child {
            Some(child) => current = child,
            None => break,
        }
    }
    (current != start).then(|| tree.node(current).id)
}

/// The window manager's own step, which wraps around.
pub fn native_command(direction: Direction) -> String {
    format!("workspace {}", direction.word())
}

/// Carries out one press, given the value of `wm.workspace.wrap`.
pub async fn press(client: &CommandClient, direction: Direction, sway: bool, wrap: &str) {
    let command = if wraps(wrap) {
        native_command(direction)
    } else {
        let workspaces: Vec<Workspace> = match client.get_workspaces().await {
            Ok(workspaces) => workspaces,
            Err(error) => {
                log::warn!(target: LOG, "{}: cannot read the workspaces: {error}", direction.word());
                return;
            }
        };
        match stop_plan(&workspaces, direction, sway) {
            Plan::Stay => return,
            Plan::Run(command) => command,
            Plan::FocusInside { workspace, name } => {
                let tree = match client.get_tree().await {
                    Ok(tree) => tree,
                    Err(error) => {
                        log::warn!(target: LOG, "{}: cannot read the window tree: {error}", direction.word());
                        return;
                    }
                };
                match focus_inside(&tree, workspace) {
                    Some(id) => format!("[con_id={id}] focus"),
                    None => {
                        log::warn!(target: LOG, "cannot switch to workspace '{name}'");
                        return;
                    }
                }
            }
        }
    };
    match client.command(&command).await {
        Ok(outcomes) => {
            for outcome in outcomes.iter().filter(|outcome| !outcome.success) {
                log::warn!(
                    target: LOG,
                    "{command}: {}",
                    outcome.error.as_deref().unwrap_or("failed")
                );
            }
        }
        Err(error) => log::warn!(target: LOG, "{command}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wm::tree::tests::tree;

    #[test]
    fn stop_values() {
        for value in [
            "",
            "yes",
            "true",
            "off",
            "0",
            "nowrap",
            "falsehood",
            " YES ",
            "n o",
        ] {
            assert!(wraps(value), "{value:?} wraps");
        }
        for value in ["no", "false", " No ", "FALSE", "\tFaLsE\n"] {
            assert!(!wraps(value), "{value:?} stops");
        }
        // Quotes are part of the value, as set_from_resource keeps them.
        for value in ["\"no\"", "\"false\"", "'no'", "\"\""] {
            assert!(wraps(value), "{value:?} wraps");
        }
    }

    #[test]
    fn the_resource_is_read_as_set_from_resource_reads_it() {
        // Quotes are part of the value, wildcards match, the letter case of
        // the name counts.
        for (resources, value) in [
            ("wm.workspace.wrap: no\n", "no"),
            ("wm.workspace.wrap:\t  No\n", "No"),
            ("wm.workspace.wrap: \"no\"\n", "\"no\""),
            ("wm.workspace.wrap: \"false\"\n", "\"false\""),
            ("wm.workspace.wrap: 'no'\n", "'no'"),
            ("*.workspace.wrap: false\n", "false"),
            ("wm*wrap: no\n", "no"),
            ("Wm.Workspace.Wrap: no\n", ""),
            ("wm.workspace.other: no\n", ""),
            ("", ""),
        ] {
            let database = resource_manager::Database::new_from_data(resources.as_bytes());
            assert_eq!(resource_in(&database), value, "{resources:?}");
        }
    }

    /// Workspaces from (name, number, output); `focused` names the focused
    /// one.
    fn workspaces(focused: Option<&str>, specs: &[(&str, i64, &str)]) -> Vec<Workspace> {
        specs
            .iter()
            .enumerate()
            .map(|(i, (name, num, output))| Workspace {
                id: i as i64,
                num: Some(*num),
                name: name.to_string(),
                output: Some(output.to_string()),
                focused: Some(*name) == focused,
                visible: false,
            })
            .collect()
    }

    fn to(name: Option<&str>) -> Plan {
        match name {
            Some(name) => Plan::Run(format!("workspace --no-auto-back-and-forth \"{name}\"")),
            None => Plan::Stay,
        }
    }

    const LAYOUT: &[(&str, i64, &str)] = &[
        ("web", -1, "A"),
        ("2:b", 2, "A"),
        ("-1", -1, "A"),
        ("0", 0, "B"),
        ("1", 1, "B"),
        ("2:a", 2, "B"),
        ("mail", -1, "B"),
    ];

    #[test]
    fn next_and_prev_follow_numbers_then_the_reported_order() {
        // Numbered by number (ties in reported order), then the rest in
        // reported order.
        let order = ["0", "1", "2:b", "2:a", "web", "-1", "mail"];
        for (i, name) in order.iter().enumerate() {
            let list = workspaces(Some(name), LAYOUT);
            for sway in [false, true] {
                let prev = i.checked_sub(1).map(|at| order[at]);
                let next = order.get(i + 1).copied();
                assert_eq!(
                    stop_plan(&list, Direction::Prev, sway),
                    to(prev),
                    "prev from {name}"
                );
                assert_eq!(
                    stop_plan(&list, Direction::Next, sway),
                    to(next),
                    "next from {name}"
                );
            }
        }
    }

    #[test]
    fn on_output_steps_keep_the_outputs_reported_order() {
        for (focused, direction, target) in [
            ("0", Direction::NextOnOutput, Some("1")),
            ("0", Direction::PrevOnOutput, None),
            ("mail", Direction::NextOnOutput, None),
            ("mail", Direction::PrevOnOutput, Some("2:a")),
            ("web", Direction::PrevOnOutput, None),
            ("web", Direction::NextOnOutput, Some("2:b")),
            ("-1", Direction::NextOnOutput, None),
            ("2:b", Direction::PrevOnOutput, Some("web")),
        ] {
            assert_eq!(
                stop_plan(&workspaces(Some(focused), LAYOUT), direction, false),
                to(target),
                "{direction:?} from {focused}"
            );
        }
        for direction in [Direction::NextOnOutput, Direction::PrevOnOutput] {
            let list = workspaces(Some("only"), &[("only", -1, "A"), ("1", 1, "B")]);
            assert_eq!(
                stop_plan(&list, direction, false),
                Plan::Stay,
                "{direction:?}"
            );
        }
    }

    #[test]
    fn nothing_happens_without_a_focused_workspace() {
        let list = workspaces(None, &[("1", 1, "A"), ("2", 2, "A")]);
        for direction in Direction::ALL {
            assert_eq!(
                stop_plan(&list, direction, false),
                Plan::Stay,
                "{direction:?}"
            );
        }
    }

    #[test]
    fn a_missing_number_counts_as_unnumbered() {
        let list: Vec<Workspace> = serde_json::from_str(
            r#"[{"name":"x","output":"A","focused":true},{"name":"3","num":3,"output":"A"}]"#,
        )
        .unwrap();
        assert_eq!(stop_plan(&list, Direction::Prev, false), to(Some("3")));
    }

    #[test]
    fn names_are_quoted_for_each_parser() {
        // i3: \ and " escaped by a backslash. sway: backslashes kept, double
        // quotes in single quotes, $ doubled unless it follows a single
        // backslash.
        for (name, i3, sway) in [
            ("say \"hi\"", r#""say \"hi\"""#, r#""say "'"'"hi"'"'"#),
            (
                "it's $mod $$ws1",
                r#""it's $mod $$ws1""#,
                r#""it's $$mod $$$$ws1""#,
            ),
            (
                r"back\slash a;b, c",
                r#""back\\slash a;b, c""#,
                r#""back\slash a;b, c""#,
            ),
            (r#"x\"y"#, r#""x\\\"y""#, r#""x\"y""#),
            (r"x\$mod", r#""x\\$mod""#, r#""x\$mod""#),
            (r"x\\$mod", r#""x\\\\$mod""#, r#""x\\$$mod""#),
            (
                "<span foreground='#95E6CB'>α 日本</span>",
                "\"<span foreground='#95E6CB'>α 日本</span>\"",
                "\"<span foreground='#95E6CB'>α 日本</span>\"",
            ),
            ("end\\", r#""end\\""#, r#""end""\""#),
        ] {
            assert_eq!(quote_name(name, false), i3, "i3 {name:?}");
            assert_eq!(quote_name(name, true), sway, "sway {name:?}");
        }
    }

    #[test]
    fn sway_keyword_names_are_reached_another_way() {
        let layout = tree(
            r#"{"id":1,"type":"root","nodes":[{"id":2,"type":"output","name":"A","nodes":[
                {"id":10,"type":"workspace","name":"1","focus":[],"nodes":[]},
                {"id":11,"type":"workspace","name":"Gaps","focus":[21,20],
                 "nodes":[{"id":20,"type":"con","nodes":[]},
                          {"id":21,"type":"con","focus":[23,22],
                           "nodes":[{"id":22,"type":"con"},{"id":23,"type":"con"}]}]},
                {"id":12,"type":"workspace","name":"--no-auto-back-and-forth",
                 "focus":[30],"nodes":[],"floating_nodes":[{"id":30,"type":"floating_con"}]}]},
               {"id":3,"type":"output","name":"B","nodes":[
                {"id":13,"type":"workspace","name":"OUTPUT","focus":[],"nodes":[]}]}]}"#,
        );
        let list: Vec<Workspace> = serde_json::from_str(
            r#"[{"id":10,"name":"1","num":1,"output":"A","visible":true},
                {"id":11,"name":"Gaps","num":-1,"output":"A","visible":false},
                {"id":12,"name":"--no-auto-back-and-forth","num":-1,"output":"A","visible":false},
                {"id":13,"name":"OUTPUT","num":-1,"output":"B","visible":true}]"#,
        )
        .unwrap();
        let focus_on = |name: &str| -> Vec<Workspace> {
            list.iter()
                .map(|workspace| Workspace {
                    focused: workspace.name == name,
                    ..workspace.clone()
                })
                .collect()
        };
        let inside = |plan: Plan| match plan {
            Plan::FocusInside { workspace, .. } => {
                focus_inside(&layout, workspace).map(|id| format!("[con_id={id}] focus"))
            }
            Plan::Run(command) => Some(command),
            Plan::Stay => None,
        };
        for (focused, direction, sway, want) in [
            ("1", Direction::Next, true, "[con_id=23] focus"),
            ("Gaps", Direction::Next, true, "[con_id=30] focus"),
            (
                "--no-auto-back-and-forth",
                Direction::Next,
                true,
                "focus output \"B\"",
            ),
            ("OUTPUT", Direction::Prev, true, "[con_id=30] focus"),
            (
                "1",
                Direction::Next,
                false,
                "workspace --no-auto-back-and-forth \"Gaps\"",
            ),
            (
                "--no-auto-back-and-forth",
                Direction::Next,
                false,
                "workspace --no-auto-back-and-forth \"OUTPUT\"",
            ),
        ] {
            assert_eq!(
                inside(stop_plan(&focus_on(focused), direction, sway)).as_deref(),
                Some(want),
                "{direction:?} from {focused} (sway: {sway})"
            );
        }
        // A workspace that is not in the tree, or holds nothing.
        assert_eq!(focus_inside(&layout, 99), None);
        assert_eq!(focus_inside(&layout, 13), None);
    }

    #[test]
    fn only_the_module_bindings_count_as_presses() {
        for (command, presses) in [
            ("nop rwm workspace-step next", vec![Direction::Next]),
            (
                "nop  rwm   workspace-step   prev_on_output ",
                vec![Direction::PrevOnOutput],
            ),
            ("NOP rwm workspace-step prev", vec![Direction::Prev]),
            (
                "nop rwm workspace-step next; nop rwm workspace-step next_on_output",
                vec![Direction::Next, Direction::NextOnOutput],
            ),
            ("nop rwm workspace-step", vec![]),
            ("nop rwm workspace-step sideways", vec![]),
            ("nop rwm workspace-step next now", vec![]),
            ("exec rwm workspace-step next", vec![]),
            ("nop rwm focus", vec![]),
            ("workspace next", vec![]),
            ("", vec![]),
        ] {
            assert_eq!(binding_presses(command), presses, "{command:?}");
        }
    }

    #[test]
    fn a_press_runs_the_native_step_or_stops_at_the_ends() {
        let list = |focused: &str| {
            workspaces(
                Some(focused),
                &[("1", 1, "A"), ("2", 2, "A"), ("3", 3, "A")],
            )
        };
        let decide = |wrap: &str, focused: &str, direction: Direction, sway: bool| {
            if wraps(wrap) {
                Plan::Run(native_command(direction))
            } else {
                stop_plan(&list(focused), direction, sway)
            }
        };
        for sway in [false, true] {
            for (wrap, focused, direction, want) in [
                ("", "3", Direction::Next, Plan::Run("workspace next".into())),
                (
                    " yes ",
                    "1",
                    Direction::PrevOnOutput,
                    Plan::Run("workspace prev_on_output".into()),
                ),
                ("no", "3", Direction::Next, Plan::Stay),
                ("False", "3", Direction::Prev, to(Some("2"))),
                ("no", "1", Direction::PrevOnOutput, Plan::Stay),
            ] {
                assert_eq!(
                    decide(wrap, focused, direction, sway),
                    want,
                    "{wrap:?} {direction:?} from {focused}"
                );
            }
        }
    }
}
