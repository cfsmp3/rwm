//! The `floating-fit` module (i3 and sway): floating windows stay inside the
//! screen they are on.
//!
//! Regolith lets a floating window be as large as it asks to be
//! (`floating_maximum_size -1 x -1`), so on a small or scaled screen a dialog
//! can open with its title bar above the top edge and its buttons under the
//! bar, and a window left on a larger monitor can end up off screen when the
//! layout changes. `floating_maximum_size` cannot fix that: it is one size for
//! every output, ignores bars and isn't applied again when a window moves.
//!
//! The usable area of a window is the rectangle the window manager reports
//! for its workspace: the output minus bars, in layout pixels. A floating
//! window is fitted to it when it opens floating or is floated, when it lands
//! on another output, and when its usable area shrinks (the output went away,
//! or changed resolution or scale). Fitting looks at the frame, the window
//! with its border and title bar:
//!
//! - on each axis where the frame is larger than the cap (`max_size`, the
//!   whole usable area by default), it is shrunk to the cap, rounded down to
//!   the window's size increments;
//! - a window whose minimum size does not fit keeps it on that axis, flush
//!   with the start of the usable area, so its title bar stays on screen;
//! - a window that was shrunk, or that stuck out of the usable area, is
//!   centred in it.
//!
//! Windows that already fit stay exactly where the window manager put them,
//! and nothing happens again until the next of those events, so a window the
//! user moves or enlarges afterwards stays as it is. For a moment after a fit,
//! while bars claim their space on a new output, a window whose usable area
//! changes again is fitted again from the size it had. Tiled and fullscreen
//! windows, windows on the scratchpad and X11 windows with a user-specified
//! size (`USSize`, such as `xterm -geometry`) are never touched.
//!
//! The minimum size and the size increments of an X11 or Xwayland window
//! come from its `WM_NORMAL_HINTS`: under i3 over the daemon's X connection,
//! under sway over a connection to Xwayland opened when such a window first
//! needs fitting. sway reports no minimum size for native Wayland windows and
//! its `resize` command does not apply one, so after shrinking such a window
//! the module looks at the size the client commits for a moment and places
//! the window again by that size.
//!
//! Everything goes through the daemon's IPC connections: the window,
//! workspace and output events it already receives, and `GET_TREE`,
//! `GET_WORKSPACES` and `RUN_COMMAND` on its command connection.

use std::collections::HashMap;
use std::io;
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;
use x11rb::errors::ReplyError;
use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

use super::ipc::{CommandClient, Event};
use super::x::XConnection;

const LOG: &str = "floating-fit";

/// The default cap: the whole usable area.
pub const DEFAULT_MAX_SIZE: MaxSize = MaxSize {
    width: Side::Percent(100),
    height: Side::Percent(100),
};

/// The window manager applies an output change over more than one event
/// (i3 replaces a RandR monitor in two steps, sway moves workspaces off a
/// disabled output after announcing it), so the layout is compared again a
/// little later, at these times after the last output event.
const OUTPUT_RECHECKS_MS: &[u64] = &[150, 300, 500, 750, 1000, 1300, 1600, 2000, 2500];
/// How long after a fit a window is fitted again when its usable area
/// changes.
const REFIT_TIME: Duration = Duration::from_millis(2500);
/// When, after shrinking a native Wayland window, to look at the size its
/// client committed.
const SETTLE_CHECKS_MS: &[u64] = &[50, 100, 200, 350, 550, 800, 1000];
/// How many times a window is fitted again when its client answers an older
/// configure.
const FIT_ATTEMPTS: u32 = 2;

// WM_SIZE_HINTS flags (ICCCM 4.1.2.3).
const US_SIZE: u32 = 1 << 1;
const P_MIN_SIZE: u32 = 1 << 4;
const P_RESIZE_INC: u32 = 1 << 6;
const P_BASE_SIZE: u32 = 1 << 8;

/// One side of the cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Pixels(i64),
    /// A whole percentage of the usable area.
    Percent(i64),
}

/// The cap on a floating window's frame: `<w> x <h>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaxSize {
    pub width: Side,
    pub height: Side,
}

impl MaxSize {
    /// `<w> x <h>`, each side a positive pixel count or a positive whole
    /// percentage (`90%`), blanks allowed around the parts.
    pub fn parse(text: &str) -> Option<MaxSize> {
        let (width, height) = text.split_once(['x', 'X'])?;
        Some(MaxSize {
            width: parse_side(width)?,
            height: parse_side(height)?,
        })
    }

    /// The cap in pixels for a usable area: percentages are of the area,
    /// and the cap is never larger than the area.
    fn resolve(&self, area: &Rect) -> (i64, i64) {
        let resolve = |side: Side, length: i64| match side {
            Side::Pixels(pixels) => pixels.min(length),
            Side::Percent(percent) => (length.saturating_mul(percent) / 100).min(length),
        };
        (
            resolve(self.width, area.width),
            resolve(self.height, area.height),
        )
    }
}

fn parse_side(text: &str) -> Option<Side> {
    let text = text.trim();
    let (digits, percent) = match text.strip_suffix('%') {
        Some(digits) => (digits.trim_end(), true),
        None => (text, false),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let value = digits.parse::<i64>().ok().filter(|value| *value > 0)?;
    Some(if percent {
        Side::Percent(value)
    } else {
        Side::Pixels(value)
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct Rect {
    pub x: i64,
    pub y: i64,
    pub width: i64,
    pub height: i64,
}

impl Rect {
    fn size(&self) -> (i64, i64) {
        (self.width, self.height)
    }

    fn contains(&self, other: &Rect) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }
}

/// What fitting needs from a window's size hints, per axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SizeHints {
    minimum: (i64, i64),
    base: (i64, i64),
    increment: (i64, i64),
    /// The user chose the size (`USSize`): the window is left alone.
    user_size: bool,
}

impl Default for SizeHints {
    fn default() -> SizeHints {
        SizeHints {
            minimum: (0, 0),
            base: (0, 0),
            increment: (1, 1),
            user_size: false,
        }
    }
}

impl SizeHints {
    /// From the raw `WM_NORMAL_HINTS` values: flags, x, y, width, height,
    /// minimum, maximum, increments, aspects, base size and gravity. Short
    /// (pre-ICCCM) properties are padded with zeroes.
    fn from_values(values: &[u32]) -> SizeHints {
        let value = |at: usize| i64::from(values.get(at).copied().unwrap_or(0) as i32).max(0);
        let flags = values.first().copied().unwrap_or(0);
        let mut hints = SizeHints {
            user_size: flags & US_SIZE != 0,
            ..SizeHints::default()
        };
        if flags & P_MIN_SIZE != 0 {
            hints.minimum = (value(5), value(6));
        }
        if flags & P_BASE_SIZE != 0 {
            hints.base = (value(15), value(16));
            if flags & P_MIN_SIZE == 0 {
                // ICCCM: the base size stands in for a missing minimum...
                hints.minimum = hints.base;
            }
        } else if flags & P_MIN_SIZE != 0 {
            // ...and the minimum for a missing base size.
            hints.base = hints.minimum;
        }
        if flags & P_RESIZE_INC != 0 {
            hints.increment = (value(9).max(1), value(10).max(1));
        }
        hints
    }
}

/// Where a frame of `size` goes: flush with the start of the area on an
/// axis where it is larger than the cap (its minimum size won), centred on
/// the others.
fn placement(size: (i64, i64), cap: (i64, i64), area: &Rect) -> (i64, i64) {
    let place = |length: i64, limit: i64, start: i64, span: i64| {
        if length > limit {
            start
        } else {
            start + (span - length).div_euclid(2)
        }
    };
    (
        place(size.0, cap.0, area.x, area.width),
        place(size.1, cap.1, area.y, area.height),
    )
}

/// The frame a floating window gets, or `None` when it is to be left alone.
/// `frame` is the window with its decorations and `client` the window's own
/// size. With `force`, a window that fits is fitted all the same (it is
/// being fitted again from an earlier size).
fn plan_fit(
    frame: &Rect,
    client: (i64, i64),
    area: &Rect,
    cap: (i64, i64),
    hints: &SizeHints,
    force: bool,
) -> Option<Rect> {
    if hints.user_size {
        return None;
    }
    let frame_size = frame.size();
    if !force && area.contains(frame) && frame_size.0 <= cap.0 && frame_size.1 <= cap.1 {
        return None;
    }
    let axis = |frame: i64, client: i64, cap: i64, minimum: i64, base: i64, step: i64| {
        let decoration = frame - client;
        if minimum + decoration > cap {
            if minimum > 0 {
                minimum + decoration
            } else {
                frame
            }
        } else if frame > cap {
            let mut room = cap - decoration;
            if step > 1 && room > base {
                room = base + (room - base) / step * step;
            }
            room.max(minimum) + decoration
        } else {
            frame
        }
    };
    let size = (
        axis(
            frame_size.0,
            client.0,
            cap.0,
            hints.minimum.0,
            hints.base.0,
            hints.increment.0,
        ),
        axis(
            frame_size.1,
            client.1,
            cap.1,
            hints.minimum.1,
            hints.base.1,
            hints.increment.1,
        ),
    );
    let (x, y) = placement(size, cap, area);
    let target = Rect {
        x,
        y,
        width: size.0,
        height: size.1,
    };
    (target != *frame).then_some(target)
}

/// A container in a `GET_TREE` reply, with what fitting reads.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Node {
    id: Option<i64>,
    #[serde(rename = "type")]
    kind: String,
    name: Option<String>,
    rect: Rect,
    window_rect: Rect,
    deco_rect: Rect,
    geometry: Rect,
    window: Option<u64>,
    /// sway only.
    shell: Option<String>,
    fullscreen_mode: i64,
    nodes: Vec<Node>,
    floating_nodes: Vec<Node>,
}

/// A workspace in a `GET_WORKSPACES` reply.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Workspace {
    name: String,
    output: String,
    rect: Rect,
}

/// A floating window on a regular workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Window {
    id: i64,
    /// With the title bar.
    frame: Rect,
    /// The window's own size.
    client: (i64, i64),
    output: String,
    /// The usable area of its workspace.
    area: Rect,
    fullscreen: bool,
    /// The X11 window, for i3 and Xwayland windows.
    x11: Option<u32>,
    /// A native Wayland window.
    wayland: bool,
    /// sway: the size the window first mapped (or was floated) with.
    natural: (i64, i64),
}

impl Window {
    fn new(con: &Node, leaf: &Node, id: i64, output: &str, area: Rect) -> Window {
        let mut frame = con.rect;
        if leaf.shell.is_some() {
            // sway leaves the title bar out of the rect; the commands place
            // and size the whole frame.
            frame.y -= leaf.deco_rect.height;
            frame.height += leaf.deco_rect.height;
        }
        let xwayland = leaf.shell.as_deref() == Some("xwayland");
        let x11 = (leaf.shell.is_none() || xwayland)
            .then_some(leaf.window)
            .flatten()
            .and_then(|window| u32::try_from(window).ok())
            .filter(|window| *window != 0);
        Window {
            id,
            frame,
            client: leaf.window_rect.size(),
            output: output.to_string(),
            area,
            fullscreen: leaf.fullscreen_mode != 0 || con.fullscreen_mode != 0,
            x11,
            wayland: leaf.shell.is_some() && !xwayland,
            natural: leaf.geometry.size(),
        }
    }
}

/// The containers at the bottom of a floating container.
fn leaves<'a>(node: &'a Node, out: &mut Vec<&'a Node>) {
    if node.nodes.is_empty() && node.floating_nodes.is_empty() {
        out.push(node);
    }
    for child in node.nodes.iter().chain(&node.floating_nodes) {
        leaves(child, out);
    }
}

/// The floating windows on regular workspaces, by container id.
fn floating_windows(tree: &Node, workspaces: &[Workspace]) -> HashMap<i64, Window> {
    let areas: HashMap<(&str, &str), Rect> = workspaces
        .iter()
        .map(|ws| ((ws.output.as_str(), ws.name.as_str()), ws.rect))
        .collect();
    let mut found = HashMap::new();
    fn walk<'a>(
        node: &'a Node,
        output: Option<&'a str>,
        areas: &HashMap<(&str, &str), Rect>,
        found: &mut HashMap<i64, Window>,
    ) {
        let mut output = output;
        if node.kind == "output" {
            match node.name.as_deref() {
                // The scratchpad lives on the __i3 output.
                Some(name) if !name.starts_with("__") => output = Some(name),
                _ => return,
            }
        }
        if node.kind == "workspace" {
            let Some(name) = node.name.as_deref().filter(|name| !name.starts_with("__")) else {
                return;
            };
            let out = output.unwrap_or_default();
            let area = areas.get(&(out, name)).copied().unwrap_or(node.rect);
            for con in &node.floating_nodes {
                let mut bottom = Vec::new();
                leaves(con, &mut bottom);
                if let [leaf] = bottom[..] {
                    if let Some(id) = leaf.id {
                        found.insert(id, Window::new(con, leaf, id, out, area));
                    }
                }
            }
        }
        for child in &node.nodes {
            walk(child, output, areas, found);
        }
    }
    walk(tree, None, &areas, &mut found);
    found
}

/// What a window looked like before it was last fitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Original {
    frame_size: (i64, i64),
    client: (i64, i64),
    hints: SizeHints,
}

/// A window fitted a moment ago.
#[derive(Debug, Clone, Copy)]
struct Recent {
    until: Instant,
    area: Rect,
    original: Original,
}

/// A native Wayland window being watched after a fit.
#[derive(Debug, Clone, Copy)]
struct Settle {
    id: i64,
    target: Rect,
    cap: (i64, i64),
    attempts: u32,
    fitted_at: Instant,
    /// The next of [`SETTLE_CHECKS_MS`].
    check: usize,
}

impl Settle {
    fn due(&self) -> Option<Instant> {
        SETTLE_CHECKS_MS
            .get(self.check)
            .map(|ms| self.fitted_at + Duration::from_millis(*ms))
    }
}

/// The running module.
pub struct FloatingFit {
    sway: bool,
    max_size: MaxSize,
    /// Where each floating window was when the layout was last seen: its
    /// output and usable area.
    known: HashMap<i64, (String, Rect)>,
    recent: HashMap<i64, Recent>,
    settles: Vec<Settle>,
    /// When to compare the layout again after an output change.
    rechecks: Vec<Instant>,
    /// sway: the connection to Xwayland for size hints, once one is needed.
    xwayland: Option<RustConnection>,
}

impl FloatingFit {
    pub fn new(sway: bool, max_size: MaxSize) -> FloatingFit {
        FloatingFit {
            sway,
            max_size,
            known: HashMap::new(),
            recent: HashMap::new(),
            settles: Vec::new(),
            rechecks: Vec::new(),
            xwayland: None,
        }
    }

    pub fn set_max_size(&mut self, max_size: MaxSize) {
        self.max_size = max_size;
    }

    /// On a new connection (at start, or after an i3 restart, which gives
    /// every container a new id): notes where the windows are.
    pub async fn attach(&mut self, client: &CommandClient, x: Option<&XConnection>) {
        self.known.clear();
        self.recent.clear();
        self.settles.clear();
        self.rechecks.clear();
        self.check_layout(client, x).await;
    }

    /// Handles one window-manager event.
    pub async fn on_event(
        &mut self,
        client: &CommandClient,
        x: Option<&XConnection>,
        event: &Event,
    ) {
        match event {
            Event::Window { change, container } => match change.as_str() {
                "new" | "floating" => self.fit_by_id(client, x, container.id).await,
                "move" => self.check_layout(client, x).await,
                "close" => {
                    self.known.remove(&container.id);
                    self.recent.remove(&container.id);
                    self.settles.retain(|settle| settle.id != container.id);
                }
                _ => {}
            },
            Event::Workspace { change, .. } if change == "move" => {
                self.check_layout(client, x).await
            }
            Event::Output => {
                self.check_layout(client, x).await;
                let now = Instant::now();
                self.rechecks = OUTPUT_RECHECKS_MS
                    .iter()
                    .map(|ms| now + Duration::from_millis(*ms))
                    .collect();
            }
            _ => {}
        }
    }

    /// When the module next has something to do without an event.
    pub fn deadline(&self) -> Option<Instant> {
        self.rechecks
            .iter()
            .copied()
            .chain(self.settles.iter().filter_map(Settle::due))
            .min()
    }

    pub async fn on_deadline(&mut self, client: &CommandClient, x: Option<&XConnection>) {
        let now = Instant::now();
        let before = self.rechecks.len();
        self.rechecks.retain(|when| *when > now);
        if self.rechecks.len() != before {
            self.check_layout(client, x).await;
        }
        let (due, waiting): (Vec<Settle>, Vec<Settle>) = std::mem::take(&mut self.settles)
            .into_iter()
            .partition(|settle| settle.due().is_some_and(|when| when <= now));
        self.settles = waiting;
        for settle in due {
            self.settle(client, x, settle).await;
        }
    }

    /// The floating windows now.
    async fn windows(&self, client: &CommandClient) -> io::Result<HashMap<i64, Window>> {
        let tree: Node = client.get_tree_as().await?;
        let workspaces: Vec<Workspace> = client.get_workspaces_as().await?;
        Ok(floating_windows(&tree, &workspaces))
    }

    async fn windows_or_log(&self, client: &CommandClient) -> Option<HashMap<i64, Window>> {
        match self.windows(client).await {
            Ok(windows) => Some(windows),
            Err(error) => {
                log::warn!(target: LOG, "cannot read the layout: {error}");
                None
            }
        }
    }

    /// A window opened floating or was floated.
    async fn fit_by_id(&mut self, client: &CommandClient, x: Option<&XConnection>, id: i64) {
        let Some(windows) = self.windows_or_log(client).await else {
            return;
        };
        let Some(window) = windows.get(&id) else {
            // Tiled, or gone.
            self.known.remove(&id);
            return;
        };
        let fitted = self.fit(client, x, window, FIT_ATTEMPTS, None).await;
        let window = if fitted {
            self.windows_or_log(client)
                .await
                .and_then(|mut windows| windows.remove(&id))
                .unwrap_or_else(|| window.clone())
        } else {
            window.clone()
        };
        self.known.insert(id, (window.output, window.area));
    }

    /// Fits a window; with `original`, again from the size it had before it
    /// was last fitted. Returns whether a command was sent.
    async fn fit(
        &mut self,
        client: &CommandClient,
        x: Option<&XConnection>,
        window: &Window,
        attempts: u32,
        original: Option<Original>,
    ) -> bool {
        if window.fullscreen {
            return false;
        }
        let force = original.is_some();
        let original = match original {
            Some(original) => original,
            None => Original {
                frame_size: window.frame.size(),
                client: window.client,
                hints: match window.x11 {
                    Some(id) => self.size_hints(x, id),
                    None => SizeHints::default(),
                },
            },
        };
        let frame = Rect {
            width: original.frame_size.0,
            height: original.frame_size.1,
            ..window.frame
        };
        let cap = self.max_size.resolve(&window.area);
        let Some(target) = plan_fit(
            &frame,
            original.client,
            &window.area,
            cap,
            &original.hints,
            force,
        ) else {
            return false;
        };
        if target == window.frame {
            return false;
        }
        let now = Instant::now();
        self.recent.insert(
            window.id,
            Recent {
                until: now + REFIT_TIME,
                area: window.area,
                original,
            },
        );
        let mut command = format!("[con_id={}] ", window.id);
        let resized = target.size() != window.frame.size();
        if resized {
            command += &format!("resize set {} px {} px, ", target.width, target.height);
        }
        command += &self.move_command(target.x, target.y);
        log::info!(target: LOG, "fitting {}: {command}", window.id);
        run(client, &command).await;
        if window.wayland {
            self.settles.retain(|settle| settle.id != window.id);
            self.settles.push(Settle {
                id: window.id,
                target,
                cap,
                attempts,
                fitted_at: now,
                check: 0,
            });
        }
        true
    }

    /// Looks at a native Wayland window after a fit. sway resizes the frame
    /// to whatever size the client commits, keeping its top-left corner; any
    /// other move means somebody else moved the window, and it is left
    /// alone. A client still at the size it mapped with answered an older
    /// configure (it was floated a moment before), so it is fitted again; a
    /// client that kept another size (its own minimum) is placed with it.
    async fn settle(&mut self, client: &CommandClient, x: Option<&XConnection>, settle: Settle) {
        let Some(mut windows) = self.windows_or_log(client).await else {
            return;
        };
        let Some(window) = windows.remove(&settle.id) else {
            return;
        };
        if window.fullscreen
            || (window.frame.x, window.frame.y) != (settle.target.x, settle.target.y)
        {
            return;
        }
        let size = window.frame.size();
        if size == settle.target.size() {
            self.settles.push(Settle {
                check: settle.check + 1,
                ..settle
            });
            return;
        }
        if settle.attempts > 1 && window.client == window.natural {
            self.fit(client, x, &window, settle.attempts - 1, None)
                .await;
            return;
        }
        let (px, py) = placement(size, settle.cap, &window.area);
        if (px, py) != (settle.target.x, settle.target.y) {
            let command = format!("[con_id={}] {}", settle.id, self.move_command(px, py));
            log::info!(target: LOG, "placing {} by the size it took: {command}", settle.id);
            run(client, &command).await;
        }
    }

    /// Fits the windows that landed on another output, or whose usable area
    /// shrank, since the layout was last seen; fits the windows fitted a
    /// moment ago again if their usable area changed since.
    async fn check_layout(&mut self, client: &CommandClient, x: Option<&XConnection>) {
        let Some(windows) = self.windows_or_log(client).await else {
            return;
        };
        let now = Instant::now();
        self.recent
            .retain(|id, recent| recent.until > now && windows.contains_key(id));
        let mut fitted = false;
        let mut ids: Vec<&i64> = windows.keys().collect();
        ids.sort();
        for id in ids {
            let window = &windows[id];
            if let Some(recent) = self.recent.get(id).copied() {
                if window.area != recent.area {
                    fitted |= self
                        .fit(client, x, window, FIT_ATTEMPTS, Some(recent.original))
                        .await;
                    if let Some(entry) = self.recent.get_mut(id) {
                        entry.area = window.area;
                    }
                }
                continue;
            }
            let Some((output, area)) = self.known.get(id) else {
                continue;
            };
            if window.output != *output
                || window.area.width < area.width
                || window.area.height < area.height
            {
                fitted |= self.fit(client, x, window, FIT_ATTEMPTS, None).await;
            }
        }
        let windows = if fitted {
            match self.windows_or_log(client).await {
                Some(windows) => windows,
                None => windows,
            }
        } else {
            windows
        };
        self.known = windows
            .into_iter()
            .map(|(id, window)| (id, (window.output, window.area)))
            .collect();
    }

    /// Absolute layout coordinates in both window managers: sway's plain
    /// `move position` is relative to the workspace.
    fn move_command(&self, x: i64, y: i64) -> String {
        if self.sway {
            format!("move absolute position {x} px {y} px")
        } else {
            format!("move position {x} px {y} px")
        }
    }

    /// The size hints of an X11 window: over the daemon's connection under
    /// i3, over a connection to Xwayland of the module's own under sway.
    fn size_hints(&mut self, x: Option<&XConnection>, window: u32) -> SizeHints {
        if !self.sway {
            let Some(x) = x else {
                return SizeHints::default();
            };
            return match read_size_hints(x.conn(), window) {
                Ok(hints) => hints,
                Err(ReplyError::X11Error(_)) => SizeHints::default(),
                Err(error) => {
                    x.fail(&error);
                    SizeHints::default()
                }
            };
        }
        for _attempt in 0..2 {
            if self.xwayland.is_none() {
                match x11rb::connect(None) {
                    Ok((conn, _)) => self.xwayland = Some(conn),
                    Err(error) => {
                        log::info!(target: LOG, "cannot reach Xwayland for size hints: {error}");
                        return SizeHints::default();
                    }
                }
            }
            let Some(conn) = &self.xwayland else {
                break;
            };
            match read_size_hints(conn, window) {
                Ok(hints) => return hints,
                // The window has gone.
                Err(ReplyError::X11Error(_)) => return SizeHints::default(),
                // Xwayland went away (it exits when its last client does);
                // try a new connection once.
                Err(_) => self.xwayland = None,
            }
        }
        SizeHints::default()
    }
}

fn read_size_hints(
    conn: &impl x11rb::connection::Connection,
    window: u32,
) -> Result<SizeHints, ReplyError> {
    let reply = conn
        .get_property(
            false,
            window,
            AtomEnum::WM_NORMAL_HINTS,
            AtomEnum::WM_SIZE_HINTS,
            0,
            18,
        )?
        .reply()?;
    let Some(values) = reply.value32() else {
        return Ok(SizeHints::default());
    };
    let values: Vec<u32> = values.collect();
    // The connection may be idle for a long time; nothing is left queued.
    let _ = conn.flush();
    Ok(SizeHints::from_values(&values))
}

async fn run(client: &CommandClient, command: &str) {
    match client.command(command).await {
        Ok(replies) => {
            if let Some(reply) = replies.iter().find(|reply| !reply.success) {
                log::warn!(
                    target: LOG,
                    "{command}: {}",
                    reply.error.as_deref().unwrap_or("failed")
                );
            }
        }
        Err(error) => log::warn!(target: LOG, "{command}: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i64, y: i64, width: i64, height: i64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 1280,
        height: 777,
    };

    #[test]
    fn max_sizes_parse() {
        assert_eq!(MaxSize::parse("100% x 100%"), Some(DEFAULT_MAX_SIZE));
        assert_eq!(
            MaxSize::parse(" 90%X800 "),
            Some(MaxSize {
                width: Side::Percent(90),
                height: Side::Pixels(800)
            })
        );
        assert_eq!(
            MaxSize::parse("1024 x 70 %"),
            Some(MaxSize {
                width: Side::Pixels(1024),
                height: Side::Percent(70)
            })
        );
        for bad in [
            "",
            "none",
            "100%",
            "0 x 10",
            "10 x 0%",
            "-5 x 10",
            "1.5 x 2",
            "10 x 10 x 10",
            "10 by 10",
            "%x%",
            "٣ x 4",
        ] {
            assert_eq!(MaxSize::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn the_cap_never_exceeds_the_area() {
        let cap = |text: &str| MaxSize::parse(text).unwrap().resolve(&AREA);
        assert_eq!(cap("100% x 100%"), (1280, 777));
        assert_eq!(cap("50% x 10%"), (640, 77));
        assert_eq!(cap("5000 x 300"), (1280, 300));
        assert_eq!(cap("200% x 200%"), (1280, 777));
    }

    #[test]
    fn size_hints_follow_icccm() {
        // flags: PMinSize | PResizeInc, min 200x100, inc 10x20.
        let mut values = vec![0u32; 18];
        values[0] = P_MIN_SIZE | P_RESIZE_INC;
        values[5] = 200;
        values[6] = 100;
        values[9] = 10;
        values[10] = 20;
        let hints = SizeHints::from_values(&values);
        assert_eq!(hints.minimum, (200, 100));
        assert_eq!(hints.base, (200, 100));
        assert_eq!(hints.increment, (10, 20));
        assert!(!hints.user_size);
        // PBaseSize alone stands in for the minimum.
        let mut values = vec![0u32; 18];
        values[0] = P_BASE_SIZE | US_SIZE;
        values[15] = 30;
        values[16] = 40;
        let hints = SizeHints::from_values(&values);
        assert_eq!((hints.minimum, hints.base), ((30, 40), (30, 40)));
        assert!(hints.user_size);
        // Short and negative values.
        let hints = SizeHints::from_values(&[P_MIN_SIZE | P_RESIZE_INC, 0, 0, 0, 0, u32::MAX]);
        assert_eq!(hints.minimum, (0, 0));
        assert_eq!(hints.increment, (1, 1));
        assert_eq!(SizeHints::from_values(&[]), SizeHints::default());
    }

    #[test]
    fn an_oversized_window_is_shrunk_and_centred() {
        // A 1600x1100 dialog with a 4 px border and a 24 px title bar.
        let frame = rect(-162, -174, 1604, 1124);
        let target = plan_fit(
            &frame,
            (1600, 1100),
            &AREA,
            (1280, 777),
            &SizeHints::default(),
            false,
        );
        assert_eq!(target, Some(rect(0, 0, 1280, 777)));
    }

    #[test]
    fn a_window_that_fits_is_left_alone() {
        let frame = rect(338, 176, 604, 424);
        let hints = SizeHints::default();
        assert_eq!(
            plan_fit(&frame, (600, 400), &AREA, (1280, 777), &hints, false),
            None
        );
        // Forced, it goes where it is already: nothing to do either.
        assert_eq!(
            plan_fit(&frame, (600, 400), &AREA, (1280, 777), &hints, true),
            None
        );
        // Forced from an earlier, larger size, it is shrunk again.
        let earlier = rect(338, 176, 1604, 1124);
        assert_eq!(
            plan_fit(&earlier, (1600, 1100), &AREA, (1280, 777), &hints, true),
            Some(rect(0, 0, 1280, 777))
        );
    }

    #[test]
    fn a_window_sticking_out_is_centred_at_its_size() {
        // Left on a larger monitor: fits in size, not in position.
        let frame = rect(2000, 900, 604, 424);
        let target = plan_fit(
            &frame,
            (600, 400),
            &AREA,
            (1280, 777),
            &SizeHints::default(),
            false,
        );
        assert_eq!(target, Some(rect(338, 176, 604, 424)));
    }

    #[test]
    fn increments_round_down_and_minimums_win() {
        let frame = rect(0, 0, 2004, 1024);
        let hints = SizeHints {
            minimum: (100, 900),
            base: (4, 900),
            increment: (7, 1),
            user_size: false,
        };
        let target = plan_fit(&frame, (2000, 1000), &AREA, (1280, 777), &hints, false).unwrap();
        // Width: room 1276, base 4 + (1272 / 7) * 7 = 1271, + 4 decoration.
        assert_eq!(target.width, 1275);
        // Height: the minimum 900 + 24 doesn't fit: kept, flush with the top.
        assert_eq!(target.height, 924);
        assert_eq!(target.y, 0);
        assert_eq!(target.x, (1280 - 1275) / 2);
    }

    #[test]
    fn user_sized_windows_are_never_touched() {
        let hints = SizeHints {
            user_size: true,
            ..SizeHints::default()
        };
        let frame = rect(-100, -100, 3000, 3000);
        assert_eq!(
            plan_fit(&frame, (2996, 2976), &AREA, (1280, 777), &hints, true),
            None
        );
    }

    #[test]
    fn a_smaller_cap_applies() {
        let cap = MaxSize::parse("50% x 50%").unwrap().resolve(&AREA);
        let frame = rect(100, 100, 1004, 524);
        let target = plan_fit(
            &frame,
            (1000, 500),
            &AREA,
            cap,
            &SizeHints::default(),
            false,
        );
        assert_eq!(target, Some(rect(320, 194, 640, 388)));
    }

    const I3_TREE: &str = r#"{
      "id": 1, "type": "root", "rect": {"x":0,"y":0,"width":1280,"height":800},
      "nodes": [
        {"id": 2, "type": "output", "name": "__i3", "nodes": [
          {"id": 3, "type": "con", "name": "content", "nodes": [
            {"id": 4, "type": "workspace", "name": "__i3_scratch", "floating_nodes": [
              {"id": 5, "type": "floating_con", "rect": {"x":0,"y":0,"width":10,"height":10},
               "nodes": [{"id": 6, "type": "con", "window": 77,
                          "window_rect": {"x":2,"y":0,"width":6,"height":8}}]}
            ]}
          ]}
        ]},
        {"id": 10, "type": "output", "name": "Virtual-1", "nodes": [
          {"id": 11, "type": "con", "name": "content", "nodes": [
            {"id": 12, "type": "workspace", "name": "1",
             "rect": {"x":0,"y":0,"width":1280,"height":800},
             "nodes": [{"id": 13, "type": "con", "window": 88}],
             "floating_nodes": [
              {"id": 14, "type": "floating_con",
               "rect": {"x":-162,"y":-174,"width":1604,"height":1124},
               "nodes": [{"id": 15, "type": "con", "window": 99, "fullscreen_mode": 0,
                          "window_rect": {"x":2,"y":22,"width":1600,"height":1100},
                          "geometry": {"x":0,"y":0,"width":1600,"height":1100}}]},
              {"id": 16, "type": "floating_con", "rect": {"x":0,"y":0,"width":10,"height":10},
               "nodes": [{"id": 17, "type": "con", "nodes": [
                 {"id": 18, "type": "con", "window": 1}, {"id": 19, "type": "con", "window": 2}
               ]}]}
             ]}
          ]}
        ]}
      ]
    }"#;

    #[test]
    fn floating_windows_are_found_on_regular_workspaces() {
        let tree: Node = serde_json::from_str(I3_TREE).unwrap();
        let workspaces: Vec<Workspace> = serde_json::from_str(
            r#"[{"name":"1","output":"Virtual-1","visible":true,
                 "rect":{"x":0,"y":23,"width":1280,"height":777}}]"#,
        )
        .unwrap();
        let windows = floating_windows(&tree, &workspaces);
        // Not the scratchpad window, not the tiled one, not the floating
        // container holding two windows.
        assert_eq!(windows.keys().collect::<Vec<_>>(), vec![&15]);
        let window = &windows[&15];
        assert_eq!(window.frame, rect(-162, -174, 1604, 1124));
        assert_eq!(window.client, (1600, 1100));
        assert_eq!(window.area, rect(0, 23, 1280, 777));
        assert_eq!(window.output, "Virtual-1");
        assert_eq!(window.x11, Some(99));
        assert!(!window.wayland && !window.fullscreen);
    }

    #[test]
    fn sway_frames_include_the_title_bar() {
        let tree: Node = serde_json::from_str(
            r#"{"id":1,"type":"root","nodes":[{"id":3,"type":"output","name":"HEADLESS-1",
                "nodes":[{"id":4,"type":"workspace","name":"1",
                  "rect":{"x":0,"y":23,"width":1280,"height":777},
                  "floating_nodes":[
                    {"id":5,"type":"floating_con","shell":"xdg_shell","window":null,
                     "rect":{"x":-162,"y":-148,"width":1604,"height":1104},
                     "deco_rect":{"x":0,"y":-23,"width":1604,"height":23},
                     "window_rect":{"x":2,"y":0,"width":1600,"height":1100},
                     "geometry":{"x":0,"y":0,"width":1600,"height":1100}},
                    {"id":6,"type":"floating_con","shell":"xwayland","window":4194307,
                     "rect":{"x":10,"y":50,"width":604,"height":404},
                     "deco_rect":{"x":0,"y":-23,"width":604,"height":23},
                     "window_rect":{"x":2,"y":0,"width":600,"height":400},
                     "fullscreen_mode":1}
                  ]}]}]}"#,
        )
        .unwrap();
        let windows = floating_windows(&tree, &[]);
        let native = &windows[&5];
        assert_eq!(native.frame, rect(-162, -171, 1604, 1127));
        assert!(native.wayland);
        assert_eq!(native.x11, None);
        assert_eq!(native.natural, (1600, 1100));
        // Without GET_WORKSPACES, the workspace's own rect.
        assert_eq!(native.area, rect(0, 23, 1280, 777));
        let xwayland = &windows[&6];
        assert!(!xwayland.wayland);
        assert_eq!(xwayland.x11, Some(4194307));
        assert!(xwayland.fullscreen);
    }

    #[test]
    fn placement_centres_or_goes_flush() {
        assert_eq!(placement((604, 424), (1280, 777), &AREA), (338, 176));
        assert_eq!(placement((1300, 424), (1280, 777), &AREA), (0, 176));
        let offset = rect(1280, 23, 1920, 1057);
        assert_eq!(placement((1920, 1057), (1920, 1057), &offset), (1280, 23));
    }

    #[test]
    fn deadlines_come_from_rechecks_and_settles() {
        let mut module = FloatingFit::new(false, DEFAULT_MAX_SIZE);
        assert_eq!(module.deadline(), None);
        let now = Instant::now();
        module.rechecks = vec![now + Duration::from_secs(2), now + Duration::from_secs(1)];
        module.settles.push(Settle {
            id: 1,
            target: AREA,
            cap: (1280, 777),
            attempts: 2,
            fitted_at: now,
            check: 0,
        });
        assert_eq!(module.deadline(), Some(now + Duration::from_millis(50)));
        module.settles[0].check = SETTLE_CHECKS_MS.len();
        assert_eq!(module.deadline(), Some(now + Duration::from_secs(1)));
        assert_eq!(module.move_command(1, 2), "move position 1 px 2 px");
        module.sway = true;
        assert_eq!(
            module.move_command(1, 2),
            "move absolute position 1 px 2 px"
        );
    }
}
