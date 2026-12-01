//! The `focus` module (i3 and sway): toggles between the two most recently
//! focused windows, as `i3-swap-focus` does.
//!
//! The module keeps a focus history, most recent first. A toggle focuses the
//! first window in it that is not focused now, not marked `ignore_focus`
//! and, with `stay_in_workspace`, on the workspace that was focused when the
//! toggle arrived. A toggle arrives as a binding whose command is
//! `nop rwm focus`, as `SIGUSR1` to the process named in
//! `$XDG_RUNTIME_DIR/swap_focus.pid`, or from `rwm focus`.
//!
//! Window closes need care: a window may be closing when a toggle is decided,
//! with nothing in the window manager's state to tell. A toggle therefore
//! waits for window events to settle first, and then keeps watching the
//! window it left and the window it went to until [`PRESS_BUDGET`] after it
//! arrived, deciding again when one of them closes (see [`watch_press`]).
//!
//! X11 windows keep their window id across an in-place i3 restart, so the
//! history survives it; windows focused while the daemon was not listening
//! are caught up from the window manager's own focus record (see
//! [`State::sync_with_tree`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Duration;

use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::control::{self, Request, RequestError};
use super::ipc::{self, CommandClient};
use super::runtime::{self, Instance};
use super::tree::{Node, NodeId, RawNode, Tree};
use crate::cli::{self, Common};
use crate::logging;

const LOG: &str = "focus";
const IGNORE_MARK: &str = "ignore_focus";
/// The window events that can change the window manager's focus order.
const ORDER_CHANGES: &[&str] = &["new", "focus", "close", "move", "floating"];
/// While window events keep arriving, a toggle first waits until none has
/// arrived for `QUIET_DELAY`, but never longer than `SETTLE_LIMIT` after it
/// arrived, so that a window that has just closed is usually out of the way.
const QUIET_DELAY: Duration = Duration::from_millis(100);
const SETTLE_LIMIT: Duration = Duration::from_millis(400);
/// No focus change for a toggle starts later than this after it arrived.
const PRESS_BUDGET: Duration = Duration::from_millis(800);
/// How long a toggle that failed waits for its connection to be reported
/// gone before it gives up; if it is, the toggle runs on the next one.
const DISCONNECT_GRACE: Duration = Duration::from_secs(1);
/// How long `rwm focus` waits for the daemon.
const CLIENT_TIMEOUT: Duration = Duration::from_millis(900);
/// How many closes are remembered (see [`State::note_close`]).
const CLOSES_KEPT: usize = 256;

pub const PID_FILE: &str = "swap_focus.pid";

const HELP: &str = "\
Usage: rwm focus

Asks the rwm daemon serving this window manager to focus the previously
focused window. Fails when no daemon with the focus module enabled serves it.
";

/// `rwm focus`.
pub fn client_main(args: &[String]) -> u8 {
    if let Common::Done = cli::common_options(args, HELP) {
        return 0;
    }
    if let Some(arg) = args.first() {
        return cli::usage_error("focus", &format!("unexpected argument '{arg}'"), HELP);
    }
    let fail = |message: String| {
        logging::eprint_lines("focus", &message);
        1
    };
    let socket = match ipc::find_socket() {
        Ok(socket) => socket,
        Err(error) => return fail(error),
    };
    let runtime_dir = match runtime::runtime_dir() {
        Ok(dir) => dir,
        Err(error) => return fail(error),
    };
    let instance = Instance::new(&runtime_dir, &socket);
    match control::send(&instance.control_socket(), Request::Focus, CLIENT_TIMEOUT) {
        Ok(()) => 0,
        Err(RequestError::NoDaemon) => fail(format!(
            "no rwm daemon is running for the window manager at {}",
            socket.display()
        )),
        Err(RequestError::Refused(message)) => fail(message),
        Err(RequestError::Failed(error)) => fail(format!("cannot reach the rwm daemon: {error}")),
    }
}

/// Whether a binding's command is a focus toggle: `nop rwm focus`, alone or
/// as one of the commands it chains.
pub fn is_toggle_binding(command: &str) -> bool {
    command
        .split([';', ','])
        .any(|part| part.split_whitespace().eq(["nop", "rwm", "focus"]))
}

/// A window, identified in a way that survives an in-place i3 restart: X11
/// windows by window id (i3 gives every container a new id when it
/// restarts), native Wayland windows by container id (sway never restarts
/// in place).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Window(u64),
    Con(i64),
}

impl Key {
    fn of(node: &Node) -> Key {
        match node.x_window() {
            Some(window) => Key::Window(window),
            None => Key::Con(node.id),
        }
    }

    fn of_raw(node: &RawNode) -> Key {
        match node.x_window() {
            Some(window) => Key::Window(window),
            None => Key::Con(node.id),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Focus,
    Close,
    Move,
}

/// One workspace, followed through renames. Within a connection a workspace
/// keeps its id; an in-place i3 restart gives it a new id but keeps its
/// name, so a reference from an earlier connection matches by name.
#[derive(Debug)]
struct WorkspaceData {
    connection: u64,
    id: i64,
    name: String,
}

#[derive(Debug, Clone)]
struct WorkspaceRef(Rc<RefCell<WorkspaceData>>);

impl WorkspaceRef {
    fn matches(&self, connection: u64, workspace: Option<&Node>) -> bool {
        let Some(workspace) = workspace else {
            return false;
        };
        let data = self.0.borrow();
        if data.connection == connection {
            workspace.id == data.id
        } else {
            workspace.name == data.name
        }
    }
}

/// Set once a connection has gone away.
#[derive(Default)]
struct Gone {
    flag: Cell<bool>,
    notify: Notify,
}

impl Gone {
    fn set(&self) {
        self.flag.set(true);
        self.notify.notify_waiters();
    }

    async fn wait(&self) {
        let notified = self.notify.notified();
        if !self.flag.get() {
            notified.await;
        }
    }
}

/// A connection to the window manager as the module sees it.
#[derive(Clone)]
pub struct Link {
    /// Tells connections apart (see [`WorkspaceRef`]).
    generation: u64,
    client: Rc<CommandClient>,
    gone: Rc<Gone>,
}

impl Link {
    pub fn new(generation: u64, client: Rc<CommandClient>) -> Link {
        Link {
            generation,
            client,
            gone: Rc::default(),
        }
    }
}

/// What a toggle knew when it arrived.
struct Arrival {
    start: Instant,
    workspace: Option<WorkspaceRef>,
    marked: HashSet<Key>,
}

#[derive(Default)]
struct State {
    /// The focus history, most recent first.
    window_stack: Vec<Key>,
    /// The window manager's focus record (see [`Tree::focus_record`]) as
    /// last seen; it outlives a connection, so that the next one can tell
    /// which windows were focused while nobody was listening. Events update
    /// it at once, and a fresh copy replaces it after each burst of events.
    seen_record: Vec<Key>,
    /// Focus, close and move events handled since the copy of the record
    /// being fetched was asked for; the copy may or may not include them.
    recent_events: Vec<(Change, Key, bool)>,
    /// Windows moved since the last fresh copy of the record. A move can put
    /// a window at the head of a focus list without focusing it, so these
    /// are never taken as focused in between.
    moved_keys: HashSet<Key>,
    stay_in_workspace: bool,
    focused_workspace: Option<WorkspaceRef>,
    workspace_refs: Vec<Weak<RefCell<WorkspaceData>>>,
    marked_keys: HashSet<Key>,
    /// Every close bumps `close_count` and records the window in
    /// `closed_at`.
    close_count: u64,
    closed_at: HashMap<Key, u64>,
    /// Toggles that have arrived but not started.
    presses_waiting: usize,
    last_event: Option<Instant>,
    link: Option<Link>,
}

impl State {
    fn remember(&mut self, key: Key) {
        self.forget(key);
        self.window_stack.insert(0, key);
    }

    fn forget(&mut self, key: Key) {
        self.window_stack.retain(|k| *k != key);
    }

    fn workspace_ref(&mut self, connection: u64, workspace: &Node) -> WorkspaceRef {
        let data = Rc::new(RefCell::new(WorkspaceData {
            connection,
            id: workspace.id,
            name: workspace.name.clone(),
        }));
        self.workspace_refs.retain(|weak| weak.strong_count() > 0);
        self.workspace_refs.push(Rc::downgrade(&data));
        WorkspaceRef(data)
    }

    /// Brings `seen_record` up to date with one window event: a focus moves
    /// the window to the front of every focus list above it, a close drops
    /// it from them all. A move changes the record in a way only the next
    /// fresh copy shows.
    fn note_event(&mut self, change: Change, key: Key) {
        if change == Change::Move {
            self.moved_keys.insert(key);
            return;
        }
        self.moved_keys.remove(&key);
        self.seen_record.retain(|k| *k != key);
        if change == Change::Focus {
            self.seen_record.insert(0, key);
        }
    }

    /// Applies events again after a copy of the record that may predate
    /// them; applying an event twice changes nothing.
    fn replay_events(&mut self, events: &[(Change, Key, bool)]) {
        for &(change, key, marked) in events {
            self.note_event(change, key);
            match change {
                Change::Close => self.forget(key),
                Change::Focus if !marked => self.remember(key),
                _ => {}
            }
        }
    }

    fn note_close(&mut self, key: Key) {
        self.close_count += 1;
        self.closed_at.insert(key, self.close_count);
        if self.closed_at.len() > CLOSES_KEPT {
            let horizon = self.close_count.saturating_sub(CLOSES_KEPT as u64 / 2);
            self.closed_at.retain(|_, count| *count >= horizon);
        }
    }

    fn closed_since(&self, key: Option<Key>, since: u64) -> bool {
        key.is_some_and(|key| self.closed_at.get(&key).copied().unwrap_or(0) > since)
    }

    /// Drops windows that are gone and catches up with the focus record.
    /// `prior` is the record as last seen before this connection: windows it
    /// shows were focused while nobody was listening move to the front, most
    /// recent first.
    fn sync_with_tree(&mut self, tree: &Tree, prior: &[Key]) {
        let windows = windows_by_key(tree);
        self.window_stack.retain(|key| windows.contains_key(key));
        let mut seen = HashMap::new();
        for (place, key) in prior.iter().enumerate() {
            if !self.moved_keys.contains(key) {
                seen.insert(*key, place);
            }
        }
        for key in focused_since(tree, Tree::ROOT, &seen).into_iter().rev() {
            let marked = windows
                .get(&key)
                .is_some_and(|&id| tree.node(id).has_mark(IGNORE_MARK));
            if !marked && !self.moved_keys.contains(&key) {
                self.remember(key);
            }
        }
        self.seen_record = record_keys(tree);
        self.moved_keys.clear();
        let events = self.recent_events.clone();
        self.replay_events(&events);
        self.marked_keys = windows
            .iter()
            .filter(|(_, &id)| tree.node(id).has_mark(IGNORE_MARK))
            .map(|(key, _)| *key)
            .collect();
    }

    fn note_workspace(&mut self, connection: u64, tree: &Tree) {
        if let Some(workspace) = tree.find_focused().and_then(|id| tree.workspace(id)) {
            self.focused_workspace = Some(self.workspace_ref(connection, tree.node(workspace)));
        }
    }
}

fn windows_by_key(tree: &Tree) -> HashMap<Key, NodeId> {
    tree.all()
        .into_iter()
        .filter(|&id| tree.node(id).is_window())
        .map(|id| (Key::of(tree.node(id)), id))
        .collect()
}

fn record_keys(tree: &Tree) -> Vec<Key> {
    tree.focus_record(Tree::ROOT)
        .into_iter()
        .map(|id| Key::of(tree.node(id)))
        .collect()
}

/// The windows below `id` focused since the record in `seen` (window ->
/// place in the record), most recent first.
///
/// Each container lists its children most recently focused first, so the
/// children focused since then are the ones ahead of the longest tail of its
/// list still in the earlier order, and each was focused after the one
/// behind it. Children holding only windows new since then never had focus
/// if they sit behind that tail.
fn focused_since(tree: &Tree, id: NodeId, seen: &HashMap<Key, usize>) -> Vec<Key> {
    struct Branch {
        child: NodeId,
        keys: Vec<Key>,
        place: Option<usize>,
    }
    let mut branches = Vec::new();
    for child in tree.focus_children(id) {
        let keys: Vec<Key> = if tree.node(child).is_window() {
            vec![Key::of(tree.node(child))]
        } else {
            tree.focus_record(child)
                .into_iter()
                .map(|window| Key::of(tree.node(window)))
                .collect()
        };
        if !keys.is_empty() {
            let place = keys.iter().filter_map(|key| seen.get(key).copied()).min();
            branches.push(Branch { child, keys, place });
        }
    }
    let mut cut = branches
        .iter()
        .rposition(|branch| branch.place.is_some())
        .unwrap_or(branches.len());
    while 0 < cut && cut < branches.len() {
        match (branches[cut - 1].place, branches[cut].place) {
            (Some(before), Some(after)) if before < after => cut -= 1,
            _ => break,
        }
    }
    let mut focused = Vec::new();
    for (index, branch) in branches.iter().enumerate() {
        let head = if index < cut {
            Some(branch.keys[0])
        } else {
            None
        };
        focused.extend(head);
        if !tree.node(branch.child).is_window() && (index < cut || branch.place.is_some()) {
            focused.extend(
                focused_since(tree, branch.child, seen)
                    .into_iter()
                    .filter(|key| Some(*key) != head),
            );
        }
    }
    focused
}

/// The windows the manager may focus when `window`, focused, closes: the
/// most recently focused window sharing the nearest enclosing container,
/// looking no further than its workspace. The first is where focus lands;
/// should it close first, the next one, and so on.
fn manager_landings(tree: &Tree, window: NodeId) -> Vec<Key> {
    let mut landings = Vec::new();
    let mut node = window;
    while tree.node(node).kind != "workspace" {
        let Some(parent) = tree.node(node).parent else {
            break;
        };
        for child in tree.focus_children(parent) {
            if tree.node(child).id == tree.node(node).id {
                continue;
            }
            if tree.node(child).is_window() {
                landings.push(Key::of(tree.node(child)));
            } else {
                landings.extend(
                    tree.focus_record(child)
                        .into_iter()
                        .map(|id| Key::of(tree.node(id))),
                );
            }
        }
        if tree.node(parent).kind == "workspace" {
            break;
        }
        node = parent;
    }
    landings
}

struct Shared {
    state: RefCell<State>,
    /// A window event changed the focus order; the record is fetched anew.
    record_changed: Notify,
    close_signal: Notify,
    press_arrived: Notify,
    connected: Notify,
    /// Toggles run one at a time.
    press_lock: Mutex<()>,
    /// The toggles under way or waiting for their turn.
    presses: RefCell<Vec<JoinHandle<()>>>,
    /// Set when the module is switched off; its tasks may linger a moment.
    stopped: Cell<bool>,
}

impl Shared {
    async fn wait_connected(&self) -> Link {
        loop {
            let notified = self.connected.notified();
            if let Some(link) = self.state.borrow().link.clone() {
                return link;
            }
            notified.await;
        }
    }

    /// Waits until no window event has arrived for [`QUIET_DELAY`], but no
    /// longer than [`SETTLE_LIMIT`] after `start` or past `deadline`.
    async fn settle(&self, start: Instant, deadline: Instant) {
        let limit = (start + SETTLE_LIMIT).min(deadline);
        loop {
            let Some(last_event) = self.state.borrow().last_event else {
                return;
            };
            let until = (last_event + QUIET_DELAY).min(limit);
            if until <= Instant::now() {
                return;
            }
            tokio::time::sleep_until(until).await;
        }
    }

    /// The first window in the history a toggle may go to.
    fn choose_target(
        &self,
        link: &Link,
        tree: &Tree,
        workspace: Option<&WorkspaceRef>,
        exclude: &HashSet<Key>,
        marked: &HashSet<Key>,
    ) -> Option<NodeId> {
        let current = tree
            .find_focused()
            .filter(|&id| tree.node(id).is_window())
            .map(|id| Key::of(tree.node(id)));
        let windows = windows_by_key(tree);
        let mut state = self.state.borrow_mut();
        for key in state.window_stack.clone() {
            if Some(key) == current || exclude.contains(&key) {
                continue;
            }
            let Some(&id) = windows.get(&key) else {
                state.forget(key);
                continue;
            };
            if marked.contains(&key) || tree.node(id).has_mark(IGNORE_MARK) {
                continue;
            }
            if state.stay_in_workspace {
                let on = tree.workspace(id).map(|ws| tree.node(ws));
                if !workspace.is_some_and(|ws| ws.matches(link.generation, on)) {
                    continue;
                }
            }
            return Some(id);
        }
        None
    }

    /// Focuses the first eligible window not yet tried; returns its key. A
    /// window that vanishes before it takes focus is passed over while there
    /// is time left.
    async fn focus_next(
        &self,
        link: &Link,
        mut tree: Tree,
        workspace: Option<&WorkspaceRef>,
        tried: &mut HashSet<Key>,
        marked: &HashSet<Key>,
        deadline: Instant,
    ) -> std::io::Result<Option<Key>> {
        loop {
            let Some(target) = self.choose_target(link, &tree, workspace, tried, marked) else {
                return Ok(None);
            };
            let key = Key::of(tree.node(target));
            tried.insert(key);
            let replies = link
                .client
                .command(&format!("[con_id={}] focus", tree.node(target).id))
                .await?;
            if replies.first().is_some_and(|reply| reply.success) {
                return Ok(Some(key));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            self.settle(Instant::now(), deadline).await;
            tree = link.client.get_tree().await?;
        }
    }

    /// Waits for a window to close after close number `since`; false when
    /// the deadline passes, the connection goes or another toggle arrives.
    async fn wait_for_close(&self, since: u64, deadline: Instant, gone: &Gone) -> bool {
        loop {
            let closed = self.close_signal.notified();
            let arrived = self.press_arrived.notified();
            let lost = gone.notify.notified();
            {
                let state = self.state.borrow();
                if state.close_count > since {
                    return true;
                }
                if Instant::now() >= deadline || gone.flag.get() || state.presses_waiting > 0 {
                    return false;
                }
            }
            tokio::select! {
                _ = closed => {}
                _ = arrived => {}
                _ = lost => {}
                _ = tokio::time::sleep_until(deadline) => {}
            }
        }
    }

    /// One toggle on `link`.
    async fn swap_focus(
        &self,
        link: &Link,
        start: Instant,
        workspace: Option<WorkspaceRef>,
        marked: &HashSet<Key>,
    ) -> std::io::Result<()> {
        let deadline = start + PRESS_BUDGET;
        self.settle(start, deadline).await;
        let since = self.state.borrow().close_count;
        let tree = link.client.get_tree().await?;
        let focused = tree.find_focused();
        // A toggle that arrived while the window manager could not be
        // reached keeps to the workspace focused once it answers again.
        let workspace = workspace.or_else(|| {
            let ws = focused.and_then(|id| tree.workspace(id))?;
            Some(
                self.state
                    .borrow_mut()
                    .workspace_ref(link.generation, tree.node(ws)),
            )
        });
        let origin = focused.filter(|&id| tree.node(id).is_window());
        let landings = origin.map_or_else(Vec::new, |id| manager_landings(&tree, id));
        let origin = origin.map(|id| Key::of(tree.node(id)));
        let mut tried = HashSet::new();
        let held = self
            .focus_next(link, tree, workspace.as_ref(), &mut tried, marked, deadline)
            .await?;
        let Some(held) = held else {
            // No window qualified, and none will once the windows of this
            // picture close.
            return Ok(());
        };
        let watch = WatchedPress {
            link,
            deadline,
            workspace: workspace.as_ref(),
            marked,
            landings,
        };
        // The toggle has been carried out; a failure only loses its
        // correction.
        let _ = self.watch_press(watch, tried, origin, held, since).await;
        Ok(())
    }

    /// Keeps a toggle right while the windows it depends on may still close.
    ///
    /// `origin` held focus when the toggle was decided and `held` is where
    /// it went. When `origin` closes, the toggle is decided again from the
    /// picture that follows: without the toggle the manager would have moved
    /// focus to its landing (the first of `landings` not closed since the
    /// toggle was decided), and the toggle would then have gone to the first
    /// eligible window other than the landing. That is `held` itself unless
    /// `held` is the landing, in which case the toggle moves on to the next
    /// eligible window; otherwise the landing goes behind `held` in the
    /// history. When `held` closes, the toggle moves on down the history.
    async fn watch_press(
        &self,
        watch: WatchedPress<'_>,
        mut tried: HashSet<Key>,
        mut origin: Option<Key>,
        held: Key,
        mut since: u64,
    ) -> std::io::Result<()> {
        let decided = since;
        let mut held = Some(held);
        while let Some(current_held) = held {
            if !self
                .wait_for_close(since, watch.deadline, &watch.link.gone)
                .await
            {
                break;
            }
            {
                let state = self.state.borrow();
                if !state.closed_since(origin, since)
                    && !state.closed_since(Some(current_held), since)
                {
                    drop(state);
                    since = self.state.borrow().close_count;
                    continue;
                }
            }
            // Lets the manager finish reacting before looking again.
            self.settle(Instant::now(), watch.deadline).await;
            let (origin_gone, held_gone) = {
                let state = self.state.borrow();
                (
                    state.closed_since(origin, since),
                    state.closed_since(Some(current_held), since),
                )
            };
            since = self.state.borrow().close_count;
            if origin_gone {
                origin = None;
            }
            let tree = watch.link.client.get_tree().await?;
            if !held_gone {
                let focused = tree
                    .find_focused()
                    .filter(|&id| tree.node(id).is_window())
                    .map(|id| Key::of(tree.node(id)));
                if focused != Some(current_held) {
                    // Focus has moved on since; the toggle was overtaken.
                    return Ok(());
                }
                let landing = {
                    let state = self.state.borrow();
                    watch
                        .landings
                        .iter()
                        .copied()
                        .find(|key| state.closed_at.get(key).copied().unwrap_or(0) <= decided)
                };
                if landing != Some(current_held) {
                    if let Some(landing) = landing {
                        place_behind(
                            &mut self.state.borrow_mut().window_stack,
                            landing,
                            current_held,
                        );
                    }
                    continue;
                }
            }
            held = self
                .focus_next(
                    watch.link,
                    tree,
                    watch.workspace,
                    &mut tried,
                    watch.marked,
                    watch.deadline,
                )
                .await?;
        }
        Ok(())
    }
}

/// What [`Shared::watch_press`] keeps fixed for one toggle.
struct WatchedPress<'a> {
    link: &'a Link,
    deadline: Instant,
    workspace: Option<&'a WorkspaceRef>,
    marked: &'a HashSet<Key>,
    landings: Vec<Key>,
}

/// Moves `key` to just behind `front` in the history.
fn place_behind(stack: &mut Vec<Key>, key: Key, front: Key) {
    if key == front || !stack.contains(&key) {
        return;
    }
    stack.retain(|k| *k != key);
    let at = stack
        .iter()
        .position(|k| *k == front)
        .map_or(0, |at| at + 1);
    stack.insert(at, key);
}

/// Carries out one toggle, on the next connection if the current one goes
/// away under it.
async fn run_press(shared: Rc<Shared>, arrival: Option<Arrival>) {
    let _turn = shared.press_lock.lock().await;
    shared.state.borrow_mut().presses_waiting -= 1;
    let (mut start, workspace, marked) = match arrival {
        Some(arrival) => (Some(arrival.start), arrival.workspace, arrival.marked),
        None => (None, None, HashSet::new()),
    };
    loop {
        // A toggle that arrives while the window manager cannot be reached
        // (i3 is restarting) is carried out once it answers again.
        let link = shared.wait_connected().await;
        let begin = *start.get_or_insert_with(Instant::now);
        if shared
            .swap_focus(&link, begin, workspace.clone(), &marked)
            .await
            .is_ok()
        {
            return;
        }
        if tokio::time::timeout(DISCONNECT_GRACE, link.gone.wait())
            .await
            .is_err()
        {
            return;
        }
        start = None;
    }
}

/// Keeps `seen_record` up to date for as long as `link` lasts: a fresh copy
/// is fetched after every burst of window events, so the copy an in-place
/// restart leaves behind is never older than a few milliseconds.
async fn track_record(shared: Rc<Shared>, link: Link) {
    loop {
        shared.record_changed.notified().await;
        shared.state.borrow_mut().recent_events.clear();
        let Ok(tree) = link.client.get_tree().await else {
            return;
        };
        let mut state = shared.state.borrow_mut();
        state.seen_record = record_keys(&tree);
        state.moved_keys.clear();
        for (change, key, _) in state.recent_events.clone() {
            state.note_event(change, key);
        }
    }
}

/// `$XDG_RUNTIME_DIR/swap_focus.pid`, naming the daemon while the module is
/// on, so that `pkill -USR1 -F` in existing configurations keeps working.
struct PidFile {
    path: PathBuf,
    contents: String,
}

impl PidFile {
    fn create(runtime_dir: &Path) -> Option<PidFile> {
        let path = runtime_dir.join(PID_FILE);
        let contents = std::process::id().to_string();
        match runtime::write_atomically(&path, contents.as_bytes(), 0o644) {
            Ok(()) => Some(PidFile { path, contents }),
            Err(error) => {
                log::warn!(target: LOG, "cannot write {}: {error}", path.display());
                None
            }
        }
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        // Only while it still names this daemon.
        if std::fs::read_to_string(&self.path).is_ok_and(|text| text.trim() == self.contents) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// A toggle has arrived: notes what the toggle needs as of now and queues it.
fn press(shared: &Rc<Shared>) {
    let arrival = {
        let mut state = shared.state.borrow_mut();
        state.presses_waiting += 1;
        state.link.as_ref().map(|_| Arrival {
            start: Instant::now(),
            workspace: state.focused_workspace.clone(),
            marked: state.marked_keys.clone(),
        })
    };
    shared.press_arrived.notify_waiters();
    let mut presses = shared.presses.borrow_mut();
    presses.retain(|press| !press.is_finished());
    presses.push(tokio::task::spawn_local(run_press(shared.clone(), arrival)));
}

/// Requests toggles from outside the daemon's main loop (signals, the
/// control socket), so that a toggle is noted the moment it arrives even
/// while the main loop waits on the window manager. It does nothing once the
/// module is off.
#[derive(Clone)]
pub struct Trigger(Weak<Shared>);

impl Trigger {
    /// Requests a toggle; false when the module is off.
    pub fn press(&self) -> bool {
        match self.0.upgrade().filter(|shared| !shared.stopped.get()) {
            Some(shared) => {
                press(&shared);
                true
            }
            None => false,
        }
    }
}

/// The running module.
pub struct Focus {
    shared: Rc<Shared>,
    tracker: Option<JoinHandle<()>>,
    _pid_file: Option<PidFile>,
}

impl Focus {
    pub fn start(stay_in_workspace: bool, runtime_dir: &Path) -> Focus {
        let state = State {
            stay_in_workspace,
            ..State::default()
        };
        Focus {
            shared: Rc::new(Shared {
                state: RefCell::new(state),
                record_changed: Notify::new(),
                close_signal: Notify::new(),
                press_arrived: Notify::new(),
                connected: Notify::new(),
                press_lock: Mutex::new(()),
                presses: RefCell::default(),
                stopped: Cell::new(false),
            }),
            tracker: None,
            _pid_file: PidFile::create(runtime_dir),
        }
    }

    pub fn trigger(&self) -> Trigger {
        Trigger(Rc::downgrade(&self.shared))
    }

    pub fn set_stay_in_workspace(&self, value: bool) {
        self.shared.state.borrow_mut().stay_in_workspace = value;
    }

    /// Starts on a (new) connection: catches up with the tree.
    pub async fn attach(&mut self, link: Link) -> std::io::Result<()> {
        let prior = {
            let mut state = self.shared.state.borrow_mut();
            state.recent_events.clear();
            state.seen_record.clone()
        };
        let tree = match link.client.get_tree().await {
            Ok(tree) => Some(tree),
            // The connection works but the tree does not decode (for
            // example, nested deeper than the JSON reader allows): go on
            // from the events; a toggle reads the tree again.
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                log::warn!(target: LOG, "cannot read the window tree: {error}");
                None
            }
            Err(error) => return Err(error),
        };
        {
            let mut state = self.shared.state.borrow_mut();
            if let Some(tree) = &tree {
                state.sync_with_tree(tree, &prior);
                state.note_workspace(link.generation, tree);
            }
            state.link = Some(link.clone());
        }
        self.shared.connected.notify_waiters();
        if let Some(tracker) = self.tracker.replace(tokio::task::spawn_local(track_record(
            self.shared.clone(),
            link,
        ))) {
            tracker.abort();
        }
        Ok(())
    }

    /// The connection has gone away.
    pub fn detach(&mut self) {
        if let Some(link) = self.shared.state.borrow_mut().link.take() {
            link.gone.set();
        }
        if let Some(tracker) = self.tracker.take() {
            tracker.abort();
        }
    }

    pub fn on_window(&self, change: &str, container: &RawNode) {
        let key = Key::of_raw(container);
        let marked = container.marks.iter().any(|mark| mark == IGNORE_MARK);
        let mut state = self.shared.state.borrow_mut();
        if marked && change != "close" {
            state.marked_keys.insert(key);
        } else {
            state.marked_keys.remove(&key);
        }
        if !ORDER_CHANGES.contains(&change) {
            // Title, mark, urgency and fullscreen changes leave the focus
            // order alone and can arrive many times a second.
            return;
        }
        state.last_event = Some(Instant::now());
        self.shared.record_changed.notify_one();
        match change {
            "focus" => {
                state.recent_events.push((Change::Focus, key, marked));
                state.note_event(Change::Focus, key);
                if !marked {
                    state.remember(key);
                }
            }
            "close" => {
                state.recent_events.push((Change::Close, key, marked));
                state.note_event(Change::Close, key);
                state.forget(key);
                state.note_close(key);
                self.shared.close_signal.notify_waiters();
            }
            "move" | "floating" => {
                state.recent_events.push((Change::Move, key, marked));
                state.note_event(Change::Move, key);
            }
            _ => {}
        }
    }

    pub fn on_workspace(&self, change: &str, current: Option<&RawNode>) {
        let Some(current) = current else {
            return;
        };
        let mut state = self.shared.state.borrow_mut();
        let Some(generation) = state.link.as_ref().map(|link| link.generation) else {
            return;
        };
        match change {
            "focus" => {
                let data = Rc::new(RefCell::new(WorkspaceData {
                    connection: generation,
                    id: current.id,
                    name: current.name.clone().unwrap_or_default(),
                }));
                state.workspace_refs.retain(|weak| weak.strong_count() > 0);
                state.workspace_refs.push(Rc::downgrade(&data));
                state.focused_workspace = Some(WorkspaceRef(data));
            }
            "rename" => {
                for data in state.workspace_refs.iter().filter_map(Weak::upgrade) {
                    let mut data = data.borrow_mut();
                    if data.connection == generation && data.id == current.id {
                        data.name = current.name.clone().unwrap_or_default();
                    }
                }
            }
            _ => {}
        }
    }

    /// A toggle has arrived (a binding event, in event order).
    pub fn press(&self) {
        press(&self.shared);
    }
}

impl Drop for Focus {
    fn drop(&mut self) {
        self.shared.stopped.set(true);
        self.detach();
        for press in self.shared.presses.borrow_mut().drain(..) {
            press.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tree::tests::tree;
    use super::*;

    #[test]
    fn toggle_bindings_are_recognised() {
        assert!(is_toggle_binding("nop rwm focus"));
        assert!(is_toggle_binding("  nop   rwm focus "));
        assert!(is_toggle_binding("exec foo; nop rwm focus"));
        assert!(!is_toggle_binding("nop rwm focus now"));
        assert!(!is_toggle_binding("exec rwm focus"));
    }

    /// Two workspaces: 1 holds windows 10 and 11 side by side (11 focused
    /// most recently), 2 holds window 20.
    fn sample(focus_on_1: &[i64], root_focus: i64) -> Tree {
        tree(&format!(
            r#"{{"id":1,"type":"root","focus":[2],"nodes":[
                {{"id":2,"type":"output","name":"X","focus":[3],"nodes":[
                  {{"id":3,"type":"con","name":"content","focus":[{root_focus}],"nodes":[
                    {{"id":4,"type":"workspace","name":"1","focus":{focus:?},"nodes":[
                      {{"id":10,"type":"con","window":100}},
                      {{"id":11,"type":"con","window":110}}]}},
                    {{"id":5,"type":"workspace","name":"2","focus":[20],"nodes":[
                      {{"id":20,"type":"con","window":200}}]}}]}}]}}]}}"#,
            focus = focus_on_1,
        ))
    }

    #[test]
    fn the_focus_record_follows_focus_lists() {
        let tree = sample(&[11, 10], 4);
        assert_eq!(
            record_keys(&tree),
            vec![Key::Window(110), Key::Window(100), Key::Window(200)]
        );
    }

    #[test]
    fn windows_focused_while_away_are_found() {
        // Before: 100, then 110, then 200 had focus. Since then 100 was
        // focused again (workspace 1 is in front, 10 heads its list).
        let seen: HashMap<Key, usize> = [Key::Window(200), Key::Window(110), Key::Window(100)]
            .into_iter()
            .enumerate()
            .map(|(place, key)| (key, place))
            .collect();
        let tree = sample(&[10, 11], 4);
        assert_eq!(
            focused_since(&tree, Tree::ROOT, &seen),
            vec![Key::Window(100)]
        );
        // Nothing changed: nothing was focused since.
        let tree = sample(&[11, 10], 5);
        let seen: HashMap<Key, usize> = record_keys(&tree)
            .into_iter()
            .enumerate()
            .map(|(place, key)| (key, place))
            .collect();
        assert!(focused_since(&tree, Tree::ROOT, &seen).is_empty());
    }

    #[test]
    fn landings_stay_on_the_workspace() {
        let tree = sample(&[11, 10], 4);
        let window = tree
            .all()
            .into_iter()
            .find(|&id| tree.node(id).id == 11)
            .unwrap();
        assert_eq!(manager_landings(&tree, window), vec![Key::Window(100)]);
    }

    #[test]
    fn place_behind_moves_one_key() {
        let mut stack = vec![Key::Con(1), Key::Con(2), Key::Con(3)];
        place_behind(&mut stack, Key::Con(3), Key::Con(1));
        assert_eq!(stack, vec![Key::Con(1), Key::Con(3), Key::Con(2)]);
        place_behind(&mut stack, Key::Con(1), Key::Con(9));
        assert_eq!(stack, vec![Key::Con(1), Key::Con(3), Key::Con(2)]);
    }

    #[test]
    fn sync_puts_windows_focused_while_away_first() {
        let mut state = State {
            window_stack: vec![
                Key::Window(200),
                Key::Window(110),
                Key::Window(100),
                Key::Window(999),
            ],
            ..State::default()
        };
        let prior = vec![Key::Window(200), Key::Window(110), Key::Window(100)];
        let tree = sample(&[10, 11], 4);
        state.sync_with_tree(&tree, &prior);
        assert_eq!(
            state.window_stack,
            vec![Key::Window(100), Key::Window(200), Key::Window(110)]
        );
        assert_eq!(state.seen_record, record_keys(&tree));
    }
}
