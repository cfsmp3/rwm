//! The window manager's layout tree.
//!
//! [`RawNode`] is a container as the IPC replies and events carry it; fields
//! that only one of i3 and sway reports are optional. [`Tree`] flattens a
//! `GET_TREE` reply into an arena so that a container's parent can be
//! reached, as the modules need it.

use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct RawNode {
    pub id: i64,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub num: Option<i64>,
    pub window: Option<u64>,
    pub pid: Option<i64>,
    pub app_id: Option<String>,
    pub marks: Vec<String>,
    pub focused: bool,
    pub focus: Vec<i64>,
    pub nodes: Vec<RawNode>,
    pub floating_nodes: Vec<RawNode>,
}

impl RawNode {
    /// The X11 window id, if the container holds an X11 window.
    pub fn x_window(&self) -> Option<u64> {
        self.window.filter(|window| *window != 0)
    }
}

/// An index into a [`Tree`].
pub type NodeId = usize;

#[derive(Debug)]
pub struct Node {
    pub id: i64,
    pub name: String,
    pub kind: String,
    pub num: Option<i64>,
    pub window: Option<u64>,
    pub pid: Option<i64>,
    pub app_id: Option<String>,
    pub marks: Vec<String>,
    pub focused: bool,
    pub focus: Vec<i64>,
    pub nodes: Vec<NodeId>,
    pub floating_nodes: Vec<NodeId>,
    pub parent: Option<NodeId>,
}

impl Node {
    /// The X11 window id, if the container holds an X11 window.
    pub fn x_window(&self) -> Option<u64> {
        self.window.filter(|window| *window != 0)
    }

    /// Whether the container is a window rather than a split container.
    pub fn is_window(&self) -> bool {
        matches!(self.kind.as_str(), "con" | "floating_con")
            && (self.x_window().is_some()
                || self.pid.is_some_and(|pid| pid != 0)
                || self.app_id.as_deref().is_some_and(|id| !id.is_empty()))
    }

    pub fn has_mark(&self, mark: &str) -> bool {
        self.marks.iter().any(|m| m == mark)
    }
}

#[derive(Debug)]
pub struct Tree {
    nodes: Vec<Node>,
}

impl Tree {
    pub fn new(root: RawNode) -> Tree {
        let mut tree = Tree { nodes: Vec::new() };
        tree.add(root, None);
        tree
    }

    fn add(&mut self, raw: RawNode, parent: Option<NodeId>) -> NodeId {
        let index = self.nodes.len();
        self.nodes.push(Node {
            id: raw.id,
            name: raw.name.unwrap_or_default(),
            kind: raw.kind,
            num: raw.num,
            window: raw.window,
            pid: raw.pid,
            app_id: raw.app_id,
            marks: raw.marks,
            focused: raw.focused,
            focus: raw.focus,
            nodes: Vec::new(),
            floating_nodes: Vec::new(),
            parent,
        });
        let nodes: Vec<NodeId> = raw
            .nodes
            .into_iter()
            .map(|child| self.add(child, Some(index)))
            .collect();
        let floating: Vec<NodeId> = raw
            .floating_nodes
            .into_iter()
            .map(|child| self.add(child, Some(index)))
            .collect();
        self.nodes[index].nodes = nodes;
        self.nodes[index].floating_nodes = floating;
        index
    }

    pub const ROOT: NodeId = 0;

    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id]
    }

    /// Every container below `id`, breadth first, tiling children before
    /// floating ones (the order i3ipc iterates a container in).
    pub fn descendants(&self, id: NodeId) -> Vec<NodeId> {
        let mut order = Vec::new();
        let mut queue = std::collections::VecDeque::new();
        let node = self.node(id);
        queue.extend(node.nodes.iter().chain(&node.floating_nodes).copied());
        while let Some(next) = queue.pop_front() {
            order.push(next);
            let node = self.node(next);
            queue.extend(node.nodes.iter().chain(&node.floating_nodes).copied());
        }
        order
    }

    /// Every container in the tree, in [`Tree::descendants`] order.
    pub fn all(&self) -> Vec<NodeId> {
        self.descendants(Self::ROOT)
    }

    /// The focused container.
    pub fn find_focused(&self) -> Option<NodeId> {
        self.all().into_iter().find(|id| self.node(*id).focused)
    }

    /// The workspace a container is on (the container itself if it is one).
    pub fn workspace(&self, id: NodeId) -> Option<NodeId> {
        let mut current = Some(id);
        while let Some(index) = current {
            if self.node(index).kind == "workspace" {
                return Some(index);
            }
            current = self.node(index).parent;
        }
        None
    }

    /// The children of a container, the one that last held focus first.
    pub fn focus_children(&self, id: NodeId) -> Vec<NodeId> {
        let node = self.node(id);
        let mut rest: Vec<NodeId> = node
            .nodes
            .iter()
            .chain(&node.floating_nodes)
            .copied()
            .collect();
        let mut order = Vec::with_capacity(rest.len());
        for con_id in &node.focus {
            if let Some(at) = rest
                .iter()
                .position(|child| self.node(*child).id == *con_id)
            {
                order.push(rest.remove(at));
            }
        }
        order.extend(rest);
        order
    }

    /// The windows below a container, most recently focused first: the
    /// window manager's own record of the focus order.
    pub fn focus_record(&self, id: NodeId) -> Vec<NodeId> {
        let mut windows = Vec::new();
        self.collect_focus_record(id, &mut windows);
        windows
    }

    fn collect_focus_record(&self, id: NodeId, windows: &mut Vec<NodeId>) {
        for child in self.focus_children(id) {
            if self.node(child).is_window() {
                windows.push(child);
            } else {
                self.collect_focus_record(child, windows);
            }
        }
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Builds a tree from JSON written in the i3 reply format.
    pub fn tree(json: &str) -> Tree {
        Tree::new(serde_json::from_str(json).unwrap())
    }

    #[test]
    fn focus_children_follow_the_focus_list() {
        let tree = tree(
            r#"{"id":1,"type":"root","focus":[3],"nodes":[
                {"id":2,"type":"con","window":20},
                {"id":3,"type":"con","window":30}],
               "floating_nodes":[{"id":4,"type":"floating_con","window":40}]}"#,
        );
        let ids: Vec<i64> = tree
            .focus_children(Tree::ROOT)
            .into_iter()
            .map(|n| tree.node(n).id)
            .collect();
        assert_eq!(ids, vec![3, 2, 4]);
    }

    #[test]
    fn workspace_and_focused() {
        let tree = tree(
            r#"{"id":1,"type":"root","nodes":[{"id":2,"type":"workspace","name":"1",
                "nodes":[{"id":3,"type":"con","window":30,"focused":true}]}]}"#,
        );
        let focused = tree.find_focused().unwrap();
        assert_eq!(tree.node(focused).id, 3);
        assert_eq!(tree.node(tree.workspace(focused).unwrap()).name, "1");
        assert_eq!(tree.workspace(Tree::ROOT), None);
    }
}
