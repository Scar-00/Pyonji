pub mod manager;
mod selection;
use crate::profiling::Stamp;
use crate::client::SessionInput;
use pyonji_protocol::{ClientMessage, MouseMode, PaneLayout, Screen, SessionRef, TabLayout};
use gpui::{KeyDownEvent, Modifiers, MouseButton};
pub use manager::*;
pub use selection::Selection;
use std::cell::Cell;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanePathStep {
    First,
    Second,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PaneGeometry {
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

impl PaneGeometry {
    pub fn contains_global_cell(self, col: u16, row: u16) -> bool {
        let min_col = self.x.saturating_add(1);
        let min_row = self.y.saturating_add(1);
        let max_col = self.x.saturating_add(self.cols);
        let max_row = self.y.saturating_add(self.rows);
        col >= min_col && col <= max_col && row >= min_row && row <= max_row
    }

    pub fn local_cell(self, col: u16, row: u16) -> (u16, u16) {
        (col.saturating_sub(self.x), row.saturating_sub(self.y))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Divider {
    pub path: Vec<PanePathStep>,
    pub direction: SplitDirection,
    pub x: u16,
    pub y: u16,
    pub cols: u16,
    pub rows: u16,
}

pub enum Pane {
    Leaf {
        session: SessionId,
    },
    Split {
        direction: SplitDirection,
        ratio_per_mille: u16,
        first: Box<Self>,
        second: Box<Self>,
    },
}

impl Pane {
    pub fn new(session: SessionId) -> Self {
        Self::Leaf { session }
    }

    pub fn contains_session(&self, target: SessionId) -> bool {
        match self {
            Self::Leaf { session } => *session == target,
            Self::Split { first, second, .. } => {
                first.contains_session(target) || second.contains_session(target)
            }
        }
    }

    pub fn split(
        &mut self,
        target: SessionId,
        direction: SplitDirection,
        session: SessionId,
    ) -> bool {
        match self {
            Self::Leaf { session: current } if *current == target => {
                let existing = *current;
                *self = Self::Split {
                    direction,
                    ratio_per_mille: 500,
                    first: Box::new(Self::new(existing)),
                    second: Box::new(Self::new(session)),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.split(target, direction, session) || second.split(target, direction, session)
            }
        }
    }

    pub fn sessions(&self) -> Vec<SessionId> {
        let mut sessions = Vec::new();
        self.collect_sessions(&mut sessions);
        sessions
    }

    pub fn first_session(&self) -> SessionId {
        match self {
            Self::Leaf { session, .. } => *session,
            Self::Split { first, .. } => first.first_session(),
        }
    }

    pub fn remove_session(self, target: SessionId) -> Option<Self> {
        match self {
            Self::Leaf { session, .. } => (session != target).then_some(Self::Leaf { session }),
            Self::Split {
                direction,
                ratio_per_mille,
                first,
                second,
            } => match (first.remove_session(target), second.remove_session(target)) {
                (Some(first), Some(second)) => Some(Self::Split {
                    direction,
                    ratio_per_mille,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(remaining), None) | (None, Some(remaining)) => Some(remaining),
                (None, None) => None,
            },
        }
    }

    pub fn layout(
        &self,
        area: PaneGeometry,
        path: &mut Vec<PanePathStep>,
        panes: &mut Vec<(SessionId, PaneGeometry)>,
        dividers: &mut Vec<Divider>,
    ) {
        match self {
            Self::Leaf { session, .. } => panes.push((*session, area)),
            Self::Split {
                direction,
                ratio_per_mille,
                first,
                second,
            } => {
                let (first_area, second_area, _) =
                    split_geometry(area, *direction, *ratio_per_mille);
                dividers.push(match direction {
                    SplitDirection::Horizontal => Divider {
                        path: path.clone(),
                        direction: *direction,
                        x: area.x,
                        y: second_area.y - split_gutter(area, *direction),
                        cols: area.cols,
                        rows: 0,
                    },
                    SplitDirection::Vertical => Divider {
                        path: path.clone(),
                        direction: *direction,
                        x: second_area.x - split_gutter(area, *direction),
                        y: area.y,
                        cols: 0,
                        rows: area.rows,
                    },
                });
                path.push(PanePathStep::First);
                first.layout(first_area, path, panes, dividers);
                path.pop();
                path.push(PanePathStep::Second);
                second.layout(second_area, path, panes, dividers);
                path.pop();
            }
        }
    }

    pub fn resize_split_delta(
        &mut self,
        path: &[PanePathStep],
        area: PaneGeometry,
        direction: SplitDirection,
        delta_first: i16,
    ) -> bool {
        match self {
            Self::Leaf { .. } => false,
            Self::Split {
                direction: split_direction,
                ratio_per_mille,
                first,
                second,
            } => {
                let (first_area, second_area, first_size) =
                    split_geometry(area, *split_direction, *ratio_per_mille);
                if let Some((step, rest)) = path.split_first() {
                    return match step {
                        PanePathStep::First => {
                            first.resize_split_delta(rest, first_area, direction, delta_first)
                        }
                        PanePathStep::Second => {
                            second.resize_split_delta(rest, second_area, direction, delta_first)
                        }
                    };
                }
                if *split_direction != direction {
                    return false;
                }
                let total = split_axis_size(area, direction);
                let next = clamp_first_size(i32::from(first_size) + i32::from(delta_first), total);
                *ratio_per_mille = ratio_from_first_size(next, total);
                true
            }
        }
    }

    pub fn resize_split_by_position(
        &mut self,
        path: &[PanePathStep],
        area: PaneGeometry,
        direction: SplitDirection,
        position: f32,
    ) -> bool {
        match self {
            Self::Leaf { .. } => false,
            Self::Split {
                direction: split_direction,
                ratio_per_mille,
                first,
                second,
            } => {
                let (first_area, second_area, _) =
                    split_geometry(area, *split_direction, *ratio_per_mille);
                if let Some((step, rest)) = path.split_first() {
                    return match step {
                        PanePathStep::First => {
                            first.resize_split_by_position(rest, first_area, direction, position)
                        }
                        PanePathStep::Second => {
                            second.resize_split_by_position(rest, second_area, direction, position)
                        }
                    };
                }
                if *split_direction != direction {
                    return false;
                }
                let total = split_axis_size(area, direction);
                let offset = match direction {
                    SplitDirection::Horizontal => position - f32::from(area.y),
                    SplitDirection::Vertical => position - f32::from(area.x),
                };
                let next = clamp_first_size(offset.round() as i32, total);
                *ratio_per_mille = ratio_from_first_size(next, total);
                true
            }
        }
    }

    pub fn find_resize_target(
        &self,
        target: SessionId,
        direction: SplitDirection,
        path: &mut Vec<PanePathStep>,
    ) -> Option<Vec<PanePathStep>> {
        match self {
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => {
                if first.contains_session(target) {
                    path.push(PanePathStep::First);
                    let found = first.find_resize_target(target, direction, path);
                    path.pop();
                    if found.is_some() {
                        return found;
                    }
                }
                if second.contains_session(target) {
                    path.push(PanePathStep::Second);
                    let found = second.find_resize_target(target, direction, path);
                    path.pop();
                    if found.is_some() {
                        return found;
                    }
                }
                matches!(
                    self,
                    Self::Split {
                        direction: split_direction,
                        ..
                    } if *split_direction == direction
                        && (first.contains_session(target) || second.contains_session(target))
                )
                .then(|| path.clone())
            }
        }
    }

    fn to_layout(&self, name: &impl Fn(SessionId) -> SessionRef) -> PaneLayout {
        match self {
            Self::Leaf { session } => PaneLayout::Leaf(name(*session)),
            Self::Split {
                direction,
                ratio_per_mille,
                first,
                second,
            } => PaneLayout::Split {
                horizontal: *direction == SplitDirection::Horizontal,
                ratio_per_mille: *ratio_per_mille,
                first: Box::new(first.to_layout(name)),
                second: Box::new(second.to_layout(name)),
            },
        }
    }

    fn from_layout(layout: &PaneLayout, find: &mut impl FnMut(&SessionRef) -> SessionId) -> Self {
        match layout {
            PaneLayout::Leaf(session) => Self::new(find(session)),
            PaneLayout::Split {
                horizontal,
                ratio_per_mille,
                first,
                second,
            } => Self::Split {
                direction: if *horizontal {
                    SplitDirection::Horizontal
                } else {
                    SplitDirection::Vertical
                },
                ratio_per_mille: *ratio_per_mille,
                first: Box::new(Self::from_layout(first, find)),
                second: Box::new(Self::from_layout(second, find)),
            },
        }
    }

    fn collect_sessions(&self, sessions: &mut Vec<SessionId>) {
        match self {
            Self::Leaf { session, .. } => sessions.push(*session),
            Self::Split { first, second, .. } => {
                first.collect_sessions(sessions);
                second.collect_sessions(sessions);
            }
        }
    }
}

pub struct Tab {
    root: Option<Pane>,
    active_session: Option<SessionId>,
    /// Focus mode: the active pane fills the tab and the others wait behind
    /// it, keeping their place in the split tree for when it ends.
    focused: bool,
}

/// Transfer a session only after the destination has accepted it.
pub fn move_session_between_tabs(
    tabs: &mut [Option<Tab>],
    from: usize,
    to: usize,
    session: SessionId,
) -> bool {
    if from >= tabs.len()
        || to >= tabs.len()
        || !tabs[from]
            .as_ref()
            .is_some_and(|tab| tab.sessions().contains(&session))
    {
        return false;
    }
    if from == to {
        return true;
    }
    if let Some(destination) = tabs[to].as_mut() {
        if destination.sessions().contains(&session)
            || !destination.split_active(SplitDirection::Vertical, session)
        {
            return false;
        }
    } else {
        tabs[to] = Some(Tab::new(session));
    }
    let source = tabs[from].as_mut().expect("validated source tab");
    source.remove_session(session);
    if source.is_empty() {
        tabs[from] = None;
    }
    true
}

impl Tab {
    pub fn new(session: SessionId) -> Self {
        Self {
            root: Some(Pane::new(session)),
            active_session: Some(session),
            focused: false,
        }
    }

    /// With `name` telling what a session is called outside this app.
    pub fn to_layout(&self, name: &impl Fn(SessionId) -> SessionRef) -> Option<TabLayout> {
        Some(TabLayout {
            root: self.root.as_ref()?.to_layout(name),
            active: name(self.active_session?),
            focused: self.focused,
        })
    }

    pub fn from_layout(
        layout: &TabLayout,
        find: &mut impl FnMut(&SessionRef) -> SessionId,
    ) -> Self {
        let mut tab = Self {
            root: Some(Pane::from_layout(&layout.root, find)),
            active_session: Some(find(layout.root.first_session())),
            focused: false,
        };
        tab.set_active_session(find(&layout.active));
        tab.set_focused(layout.focused);
        tab
    }

    pub fn active_session(&self) -> Option<SessionId> {
        self.active_session
    }

    pub fn set_active_session(&mut self, session: SessionId) -> bool {
        let Some(root) = self.root.as_ref() else {
            return false;
        };
        if !root.contains_session(session) {
            return false;
        }
        self.active_session = Some(session);
        true
    }

    pub fn split_active(&mut self, direction: SplitDirection, session: SessionId) -> bool {
        let Some(active_session) = self.active_session else {
            return false;
        };
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        if !root.split(active_session, direction, session) {
            return false;
        }
        self.active_session = Some(session);
        // A new pane hidden behind the focused one would never be seen.
        self.focused = false;
        true
    }

    pub fn split_on(
        &mut self,
        target: SessionId,
        direction: SplitDirection,
        session: SessionId,
    ) -> bool {
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        if !root.split(target, direction, session) {
            return false;
        }
        self.active_session = Some(session);
        self.focused = false;
        true
    }

    pub fn focus_next(&mut self) -> Option<SessionId> {
        let sessions = self.sessions();
        let active = self.active_session?;
        if sessions.len() <= 1 {
            return Some(active);
        }
        let current = sessions
            .iter()
            .position(|session| *session == active)
            .unwrap_or(0);
        let next = sessions[(current + 1) % sessions.len()];
        self.active_session = Some(next);
        Some(next)
    }

    pub fn remove_session(&mut self, session: SessionId) -> bool {
        let Some(root) = self.root.as_ref() else {
            return false;
        };
        if !root.contains_session(session) {
            return false;
        }

        let root = self.root.take().unwrap();
        self.root = root.remove_session(session);
        self.active_session = match self.root.as_ref() {
            Some(root) if self.active_session == Some(session) => Some(root.first_session()),
            Some(_) => self.active_session,
            None => None,
        };
        // With one pane left there is nothing to hide.
        if matches!(self.root, None | Some(Pane::Leaf { .. })) {
            self.focused = false;
        }
        true
    }

    pub fn is_focused(&self) -> bool {
        self.focused
    }

    /// Enter or leave focus mode; returns whether it is on. A tab with a
    /// single pane has nothing to put in the background and stays as it is.
    pub fn toggle_focus(&mut self) -> bool {
        self.set_focused(!self.focused)
    }

    pub fn set_focused(&mut self, focused: bool) -> bool {
        let split = matches!(self.root, Some(Pane::Split { .. }));
        self.focused = focused && split && self.active_session.is_some();
        self.focused
    }

    pub fn is_empty(&self) -> bool {
        self.root.is_none()
    }

    pub fn sessions(&self) -> Vec<SessionId> {
        self.root.as_ref().map(Pane::sessions).unwrap_or_default()
    }

    pub fn layout(&self, area: PaneGeometry) -> Vec<(SessionId, PaneGeometry)> {
        if let Some(active) = self.active_session.filter(|_| self.focused) {
            return vec![(active, area)];
        }
        let mut panes = Vec::new();
        let mut dividers = Vec::new();
        if let Some(root) = self.root.as_ref() {
            root.layout(area, &mut Vec::new(), &mut panes, &mut dividers);
        }
        panes
    }

    pub fn dividers(&self, area: PaneGeometry) -> Vec<Divider> {
        if self.focused {
            return Vec::new();
        }
        let mut panes = Vec::new();
        let mut dividers = Vec::new();
        if let Some(root) = self.root.as_ref() {
            root.layout(area, &mut Vec::new(), &mut panes, &mut dividers);
        }
        dividers
    }

    pub fn resize_active_split(
        &mut self,
        area: PaneGeometry,
        direction: SplitDirection,
        delta_first: i16,
    ) -> bool {
        let Some(active_session) = self.active_session else {
            return false;
        };
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        let Some(path) = root.find_resize_target(active_session, direction, &mut Vec::new()) else {
            return false;
        };
        root.resize_split_delta(&path, area, direction, delta_first)
    }

    pub fn resize_split_by_position(
        &mut self,
        area: PaneGeometry,
        path: &[PanePathStep],
        direction: SplitDirection,
        position: f32,
    ) -> bool {
        let Some(root) = self.root.as_mut() else {
            return false;
        };
        root.resize_split_by_position(path, area, direction, position)
    }
}

fn split_geometry(
    area: PaneGeometry,
    direction: SplitDirection,
    ratio_per_mille: u16,
) -> (PaneGeometry, PaneGeometry, u16) {
    match direction {
        SplitDirection::Horizontal => {
            let gutter = split_gutter(area, direction);
            let usable = split_axis_size(area, direction);
            let first_rows = first_split_size(usable, ratio_per_mille);
            let second_rows = usable.saturating_sub(first_rows);
            (
                PaneGeometry {
                    rows: first_rows,
                    ..area
                },
                PaneGeometry {
                    y: area.y.saturating_add(first_rows + gutter),
                    rows: second_rows,
                    ..area
                },
                first_rows,
            )
        }
        SplitDirection::Vertical => {
            let gutter = split_gutter(area, direction);
            let usable = split_axis_size(area, direction);
            let first_cols = first_split_size(usable, ratio_per_mille);
            let second_cols = usable.saturating_sub(first_cols);
            (
                PaneGeometry {
                    cols: first_cols,
                    ..area
                },
                PaneGeometry {
                    x: area.x.saturating_add(first_cols + gutter),
                    cols: second_cols,
                    ..area
                },
                first_cols,
            )
        }
    }
}

/// Panes keep one cell between them for the divider, so text on either side
/// never runs into the line.
fn split_gutter(area: PaneGeometry, direction: SplitDirection) -> u16 {
    match direction {
        SplitDirection::Horizontal => u16::from(area.rows >= 3),
        SplitDirection::Vertical => u16::from(area.cols >= 3),
    }
}

fn split_axis_size(area: PaneGeometry, direction: SplitDirection) -> u16 {
    let gutter = split_gutter(area, direction);
    match direction {
        SplitDirection::Horizontal => area.rows - gutter,
        SplitDirection::Vertical => area.cols - gutter,
    }
}

fn first_split_size(total: u16, ratio_per_mille: u16) -> u16 {
    if total <= 1 {
        return total;
    }
    let size = ((u32::from(total) * u32::from(ratio_per_mille)) + 500) / 1000;
    clamp_first_size(size.cast_signed(), total)
}

fn clamp_first_size(size: i32, total: u16) -> u16 {
    if total <= 1 {
        return total;
    }
    size.clamp(1, i32::from(total) - 1) as u16
}

fn ratio_from_first_size(first_size: u16, total: u16) -> u16 {
    if total <= 1 {
        return 500;
    }
    (((u32::from(first_size) * 1000) + (u32::from(total) / 2)) / u32::from(total)).clamp(1, 999)
        as u16
}

pub struct TerminalSession {
    pub input: SessionInput,
    /// The cells on show and nothing more: the server has the terminal.
    pub screen: Screen,
    /// Scrolled back, or about to be.
    scrolled: bool,
    title: String,
    custom_title: Option<String>,
    pub mouse_pressed_button: Option<MouseButton>,
    pub last_mouse_cell: Option<(u16, u16)>,
    pub selection: Option<Selection>,
    pub input_stamp: Cell<Option<Stamp>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MouseAction {
    Press,
    Release,
    Motion,
}

/// Map `ctrl+<letter>` to the corresponding C0 control byte (`ctrl-a` -> 0x01).
fn control_key_byte(key: &str) -> Option<u8> {
    let bytes = key.as_bytes();
    if bytes.len() == 1 && bytes[0].is_ascii_lowercase() {
        Some(bytes[0] - b'a' + 1)
    } else {
        None
    }
}

/// xterm-style CSI modifier parameter: 1 + shift(1) + alt(2) + ctrl(4).
/// `None` when no relevant modifier is held, meaning the plain sequence.
fn csi_modifier(mods: &Modifiers) -> Option<u8> {
    if mods.control || mods.alt || mods.shift {
        Some(1 + u8::from(mods.shift) + 2 * u8::from(mods.alt) + 4 * u8::from(mods.control))
    } else {
        None
    }
}

impl TerminalSession {
    pub fn new(input: SessionInput, screen: Screen, title: String) -> Self {
        Self {
            input,
            screen,
            scrolled: false,
            title,
            custom_title: None,
            mouse_pressed_button: None,
            last_mouse_cell: None,
            selection: None,
            input_stamp: Cell::new(None),
        }
    }

    pub fn uses_local_scrollback(&self) -> bool {
        let status = &self.screen.status;
        !status.alternate_screen && status.mouse_mode == MouseMode::None
    }

    /// Go back to following the output. The view moves once the server says.
    pub fn reset_scrollback(&mut self) {
        if std::mem::take(&mut self.scrolled) {
            self.input.send(ClientMessage::ScrollToEnd {
                id: self.input.id(),
            });
        }
    }

    pub fn scroll_scrollback(&mut self, lines: i32) {
        if self.uses_local_scrollback() && lines != 0 {
            self.scrolled = true;
            self.input.send(ClientMessage::Scroll {
                id: self.input.id(),
                lines,
            });
        }
    }

    /// Ask for the selected text, if there is any.
    pub fn copy_selection(&self) {
        if let Some(selection) = &self.selection {
            let (start, end) = selection.range();
            self.input.send(ClientMessage::Copy {
                id: self.input.id(),
                revision: self.screen.status.revision,
                start,
                end,
            });
        }
    }

    /// Translate a GPUI key-down into pty bytes for the active session.
    /// Returns `true` when the keystroke was consumed and should not
    /// propagate further (caller should `prevent_default` + `stop_propagation`).
    pub fn handle_key_down(&mut self, event: &KeyDownEvent) -> bool {
        // Printable input belongs to the platform text handler. In particular,
        // AltGr must not become a Ctrl shortcut or an Alt-prefixed byte sequence.
        if uses_text_input(event) {
            return false;
        }
        let mods = &event.keystroke.modifiers;
        let key = event.keystroke.key.as_str();

        // Let OS-level shortcuts (cmd/super, fn) pass through to the platform.
        if mods.platform || mods.function {
            return false;
        }

        // `ctrl+<letter>` -> C0 control codes (e.g. `ctrl-c` -> ETX).
        // Key bindings (e.g. the command palette) dispatch before key-down
        // handlers and stop propagation, so bound strokes never reach here.
        // Other `ctrl` combinations fall through so `csi_modifier` below
        // still encodes the modifier (e.g. `ctrl-up` -> `\x1b[1;5A`).
        if mods.control && !mods.alt {
            if let Some(byte) = control_key_byte(key) {
                self.input.add_bytes([byte]);
                return true;
            }
            if key == "space" {
                // No text is produced for this chord; don't swallow it.
                return false;
            }
        }

        let csi = csi_modifier(mods);
        let app_cursor = self.screen.status.application_cursor;
        match key {
            "escape" => {
                self.input.add_bytes([0x1b]);
                true
            }
            "enter" => {
                self.input.add_bytes(b"\r");
                true
            }
            "backspace" => {
                self.input.add_bytes([0x7f]);
                true
            }
            "tab" => {
                if mods.shift {
                    self.input.add_bytes(b"\x1b[Z");
                } else {
                    self.input.add_bytes(b"\t");
                }
                true
            }
            "space" => {
                if mods.alt {
                    self.input.add_bytes([0x1b]);
                }
                self.input.add_bytes(b" ");
                true
            }
            "up" => {
                self.input.add_cursor_key(csi, b'A', app_cursor);
                true
            }
            "down" => {
                self.input.add_cursor_key(csi, b'B', app_cursor);
                true
            }
            "right" => {
                self.input.add_cursor_key(csi, b'C', app_cursor);
                true
            }
            "left" => {
                self.input.add_cursor_key(csi, b'D', app_cursor);
                true
            }
            "home" => {
                self.input.add_csi_key(csi, b'H');
                true
            }
            "end" => {
                self.input.add_csi_key(csi, b'F');
                true
            }
            "insert" => {
                self.input.add_csi_tilde(csi, 2);
                true
            }
            "delete" => {
                self.input.add_csi_tilde(csi, 3);
                true
            }
            "pageup" => {
                self.input.add_csi_tilde(csi, 5);
                true
            }
            "pagedown" => {
                self.input.add_csi_tilde(csi, 6);
                true
            }
            "f1" => {
                if let Some(m) = csi {
                    self.input.add_bytes(format!("\x1b[1;{m}P").as_bytes());
                } else {
                    self.input.add_bytes(b"\x1bOP");
                }
                true
            }
            "f2" => {
                if let Some(m) = csi {
                    self.input.add_bytes(format!("\x1b[1;{m}Q").as_bytes());
                } else {
                    self.input.add_bytes(b"\x1bOQ");
                }
                true
            }
            "f3" => {
                if let Some(m) = csi {
                    self.input.add_bytes(format!("\x1b[1;{m}R").as_bytes());
                } else {
                    self.input.add_bytes(b"\x1bOR");
                }
                true
            }
            "f4" => {
                if let Some(m) = csi {
                    self.input.add_bytes(format!("\x1b[1;{m}S").as_bytes());
                } else {
                    self.input.add_bytes(b"\x1bOS");
                }
                true
            }
            "f5" => {
                self.input.add_csi_tilde(csi, 15);
                true
            }
            "f6" => {
                self.input.add_csi_tilde(csi, 17);
                true
            }
            "f7" => {
                self.input.add_csi_tilde(csi, 18);
                true
            }
            "f8" => {
                self.input.add_csi_tilde(csi, 19);
                true
            }
            "f9" => {
                self.input.add_csi_tilde(csi, 20);
                true
            }
            "f10" => {
                self.input.add_csi_tilde(csi, 21);
                true
            }
            "f11" => {
                self.input.add_csi_tilde(csi, 23);
                true
            }
            "f12" => {
                self.input.add_csi_tilde(csi, 24);
                true
            }
            _ => {
                if let Some(text) = event.keystroke.key_char.as_deref() {
                    if mods.alt {
                        self.input.add_bytes([0x1b]);
                    }
                    self.input.add_bytes(text.as_bytes());
                    true
                } else {
                    // No text (e.g. IME composition in progress): leave it alone.
                    false
                }
            }
        }
    }

    pub fn handle_mouse_down(&mut self, button: MouseButton, mods: &Modifiers, col: u16, row: u16) {
        let mode = self.screen.status.mouse_mode;
        if mode == MouseMode::None {
            self.mouse_pressed_button = None;
            return;
        }
        self.mouse_pressed_button = Some(button);
        self.send_mouse_event(MouseAction::Press, Some(button), mods, col, row);
        self.last_mouse_cell = Some((col, row));
    }

    pub fn handle_mouse_up(&mut self, button: MouseButton, mods: &Modifiers, col: u16, row: u16) {
        let mode = self.screen.status.mouse_mode;
        if mode == MouseMode::None {
            self.mouse_pressed_button = None;
            return;
        }
        self.send_mouse_event(MouseAction::Release, Some(button), mods, col, row);
        self.mouse_pressed_button = None;
        self.last_mouse_cell = Some((col, row));
    }

    pub fn handle_mouse_move(&mut self, mods: &Modifiers, col: u16, row: u16) {
        let mode = self.screen.status.mouse_mode;
        if mode == MouseMode::None {
            return;
        }

        if self.last_mouse_cell == Some((col, row)) {
            return;
        }

        let button = match mode {
            MouseMode::ButtonMotion => {
                let Some(button) = self.mouse_pressed_button else {
                    return;
                };
                Some(button)
            }
            MouseMode::AnyMotion => self.mouse_pressed_button,
            _ => return,
        };

        self.send_mouse_event(MouseAction::Motion, button, mods, col, row);
        self.last_mouse_cell = Some((col, row));
    }

    pub fn handle_mouse_wheel(&mut self, lines: f32, mods: &Modifiers, col: u16, row: u16) {
        let mode = self.screen.status.mouse_mode;
        if mode == MouseMode::None || lines == 0.0 {
            return;
        }

        let mut button_code = if lines > 0.0 { 64u8 } else { 65u8 };
        if mods.shift {
            button_code += 4;
        }
        if mods.alt {
            button_code += 8;
        }
        if mods.control {
            button_code += 16;
        }
        self.send_mouse_sequence(button_code, false, col, row);
        self.last_mouse_cell = Some((col, row));
    }

    pub fn set_title(&mut self, title: String) {
        self.title = title;
    }

    /// An empty name drops the custom title and goes back to the shell's own.
    pub fn rename(&mut self, name: String) {
        self.custom_title = (!name.trim().is_empty()).then_some(name);
        self.input.send(ClientMessage::Rename {
            id: self.input.id(),
            name: self.custom_title.clone(),
        });
    }

    /// The name another client gave it.
    pub fn set_name(&mut self, name: Option<String>) {
        self.custom_title = name;
    }

    pub fn title(&self) -> &str {
        self.custom_title.as_deref().unwrap_or(&self.title)
    }

    fn send_mouse_event(
        &mut self,
        action: MouseAction,
        button: Option<MouseButton>,
        mods: &Modifiers,
        col: u16,
        row: u16,
    ) {
        let mode = self.screen.status.mouse_mode;
        match action {
            MouseAction::Press if mode == MouseMode::None => return,
            MouseAction::Release
                if !matches!(
                    mode,
                    MouseMode::PressRelease
                        | MouseMode::ButtonMotion
                        | MouseMode::AnyMotion
                ) =>
            {
                return;
            }
            MouseAction::Motion
                if !matches!(
                    mode,
                    MouseMode::ButtonMotion | MouseMode::AnyMotion
                ) =>
            {
                return;
            }
            _ => {}
        }

        let mut code = match action {
            MouseAction::Release => 3u8,
            MouseAction::Motion => {
                let base = match button {
                    Some(MouseButton::Left) => 0u8,
                    Some(MouseButton::Middle) => 1u8,
                    Some(MouseButton::Right) => 2u8,
                    _ => 3u8,
                };
                base + 32
            }
            MouseAction::Press => match button {
                Some(MouseButton::Left) => 0u8,
                Some(MouseButton::Middle) => 1u8,
                Some(MouseButton::Right) => 2u8,
                _ => return,
            },
        };

        if mods.shift {
            code += 4;
        }
        if mods.alt {
            code += 8;
        }
        if mods.control {
            code += 16;
        }

        self.send_mouse_sequence(code, action == MouseAction::Release, col, row);
    }

    fn send_mouse_sequence(&mut self, code: u8, release: bool, col: u16, row: u16) {
        if self.screen.status.mouse_sgr {
            let terminator = if release { 'm' } else { 'M' };
            let seq = format!("\x1b[<{code};{col};{row}{terminator}");
            self.input.add_bytes(seq.as_bytes());
            return;
        }
        let Some(cb) = code.checked_add(32) else {
            return;
        };
        let Some(cx) = u8::try_from(col).ok().and_then(|v| v.checked_add(32)) else {
            return;
        };
        let Some(cy) = u8::try_from(row).ok().and_then(|v| v.checked_add(32)) else {
            return;
        };
        self.input.add_bytes([0x1b, b'[', b'M', cb, cx, cy]);
    }
}

fn uses_text_input(event: &KeyDownEvent) -> bool {
    let mods = &event.keystroke.modifiers;
    event.prefer_character_input
        || (!mods.control
            && !mods.alt
            && !mods.platform
            && !mods.function
            && (event
                .keystroke
                .key_char
                .as_deref()
                .is_some_and(|text| !text.is_empty() && !text.chars().any(char::is_control))
                || event.keystroke.key == "space"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyonji_protocol::ServerRef;
    use gpui::Modifiers;

    #[test]
    fn printable_keys_use_platform_input_while_terminal_keys_keep_their_encoding() {
        let event = |key: &str, held| KeyDownEvent {
            keystroke: gpui::Keystroke::parse(key).unwrap().with_simulated_ime(),
            is_held: held,
            prefer_character_input: false,
        };
        for key in ["i", "m", "e", "shift-a", "space"] {
            assert!(uses_text_input(&event(key, false)), "{key}");
            assert!(uses_text_input(&event(key, true)), "repeat {key}");
        }
        for key in [
            "enter",
            "tab",
            "backspace",
            "escape",
            "up",
            "ctrl-c",
            "alt-x",
            "shift-tab",
        ] {
            assert!(!uses_text_input(&event(key, false)), "{key}");
        }
        let mut altgr = event("ctrl-alt-q", false);
        altgr.keystroke.key_char = Some("@".into());
        altgr.prefer_character_input = true;
        assert!(uses_text_input(&altgr));
    }

    fn session(id: u64) -> SessionId {
        id.to_string().parse().unwrap()
    }

    #[test]
    fn moving_a_session_removes_its_source_and_preserves_other_panes() {
        let first = session(1);
        let second = session(2);
        let third = session(3);
        let mut source = Tab::new(first);
        source.split_active(SplitDirection::Vertical, second);
        let mut tabs = [Some(source), Some(Tab::new(third))];

        assert!(move_session_between_tabs(&mut tabs, 0, 1, second));
        assert_eq!(tabs[0].as_ref().unwrap().sessions(), [first]);
        assert_eq!(tabs[1].as_ref().unwrap().sessions(), [third, second]);
        assert_eq!(tabs[1].as_ref().unwrap().active_session(), Some(second));

        assert!(move_session_between_tabs(&mut tabs, 0, 1, first));
        assert!(tabs[0].is_none());
        assert_eq!(tabs[1].as_ref().unwrap().sessions(), [third, second, first]);
    }

    #[test]
    fn moving_into_an_empty_tab_and_the_same_tab_never_duplicates_a_session() {
        let id = session(1);
        let mut tabs = [Some(Tab::new(id)), None];
        assert!(move_session_between_tabs(&mut tabs, 0, 0, id));
        assert_eq!(tabs[0].as_ref().unwrap().sessions(), [id]);
        assert!(move_session_between_tabs(&mut tabs, 0, 1, id));
        assert!(tabs[0].is_none());
        assert_eq!(tabs[1].as_ref().unwrap().sessions(), [id]);
    }

    #[test]
    fn focus_mode_fills_the_tab_with_the_active_pane() {
        let area = PaneGeometry { x: 0, y: 0, cols: 100, rows: 40 };
        let mut tab = Tab::new(session(1));
        assert!(!tab.toggle_focus(), "a lone pane has nothing to hide");
        tab.split_active(SplitDirection::Vertical, session(2));
        tab.split_active(SplitDirection::Horizontal, session(3));
        assert!(tab.toggle_focus());
        assert_eq!(tab.layout(area), [(session(3), area)]);
        assert!(tab.dividers(area).is_empty());

        // Moving focus keeps the mode and brings the next pane to the front.
        assert_eq!(tab.focus_next(), Some(session(1)));
        assert_eq!(tab.layout(area), [(session(1), area)]);

        // The background panes keep their place in the tree.
        assert!(!tab.toggle_focus());
        assert_eq!(tab.layout(area).len(), 3);

        // A new split, or losing all but one pane, ends focus mode.
        tab.toggle_focus();
        tab.split_active(SplitDirection::Vertical, session(4));
        assert!(!tab.is_focused());
        tab.toggle_focus();
        for id in [1, 2, 3] {
            tab.remove_session(session(id));
        }
        assert!(!tab.is_focused());
        assert_eq!(tab.layout(area), [(session(4), area)]);
    }

    #[test]
    fn a_tab_survives_the_trip_through_the_server() {
        let mut tab = Tab::new(session(1));
        assert!(tab.split_active(SplitDirection::Horizontal, session(2)));
        assert!(tab.split_active(SplitDirection::Vertical, session(3)));
        // Sessions of two machines may well have the same number.
        let elsewhere: SessionId = "1.2".parse().unwrap();
        assert!(tab.split_on(session(3), SplitDirection::Vertical, elsewhere));
        assert!(tab.set_active_session(session(2)));
        assert!(tab.toggle_focus());
        let name = |id: SessionId| SessionRef {
            server: (id.host != HostId::LOCAL).then(|| ServerRef {
                name: "pi".into(),
                address: "192.168.1.5".into(),
                instance: 7,
            }),
            id: id.id,
        };
        let layout = tab.to_layout(&name).unwrap();
        let restored = Tab::from_layout(&layout, &mut |session| SessionId {
            host: HostId(session.server.is_some().into()),
            id: session.id,
        });
        assert_eq!(restored.to_layout(&name), Some(layout));
        assert_eq!(restored.sessions(), tab.sessions());
        assert_eq!(restored.active_session(), Some(session(2)));
        assert!(restored.is_focused());
    }

    #[test]
    fn an_invalid_move_keeps_the_source_session() {
        let id = session(1);
        let mut tabs = [
            Some(Tab::new(id)),
            Some(Tab {
                root: None,
                active_session: None,
                focused: false,
            }),
        ];
        assert!(!move_session_between_tabs(&mut tabs, 0, 2, id));
        assert!(!move_session_between_tabs(&mut tabs, 0, 1, session(2)));
        assert!(!move_session_between_tabs(&mut tabs, 0, 1, id));
        assert_eq!(tabs[0].as_ref().unwrap().sessions(), [id]);
    }

    #[test]
    fn divider_drag_changes_the_geometry_used_for_session_resizing() {
        let mut tab = Tab::new(session(1));
        tab.split_active(SplitDirection::Vertical, session(2));
        let area = PaneGeometry {
            x: 0,
            y: 0,
            cols: 100,
            rows: 30,
        };
        assert!(tab.resize_split_by_position(area, &[], SplitDirection::Vertical, 70.0));
        let panes = tab.layout(area);
        assert_eq!(panes[0].1.cols, 70);
        assert_eq!(panes[1].1.cols, 29);
        assert_eq!(panes[1].1.x, 71);
    }

    #[test]
    fn ctrl_letters_map_to_c0_bytes() {
        assert_eq!(control_key_byte("a"), Some(0x01));
        assert_eq!(control_key_byte("c"), Some(0x03));
        assert_eq!(control_key_byte("z"), Some(0x1a));
        assert_eq!(control_key_byte("A"), None);
        assert_eq!(control_key_byte("space"), None);
        assert_eq!(control_key_byte("enter"), None);
        assert_eq!(control_key_byte(""), None);
    }

    #[test]
    fn csi_modifier_encodes_xterm_param() {
        let none = Modifiers::default();
        assert_eq!(csi_modifier(&none), None);
        assert_eq!(
            csi_modifier(&Modifiers {
                shift: true,
                ..Default::default()
            }),
            Some(2)
        );
        assert_eq!(
            csi_modifier(&Modifiers {
                alt: true,
                ..Default::default()
            }),
            Some(3)
        );
        assert_eq!(
            csi_modifier(&Modifiers {
                control: true,
                ..Default::default()
            }),
            Some(5)
        );
        assert_eq!(
            csi_modifier(&Modifiers {
                shift: true,
                control: true,
                ..Default::default()
            }),
            Some(6)
        );
        // Platform/fn keys alone never produce a CSI param.
        assert_eq!(
            csi_modifier(&Modifiers {
                platform: true,
                ..Default::default()
            }),
            None
        );
        assert_eq!(
            csi_modifier(&Modifiers {
                function: true,
                ..Default::default()
            }),
            None
        );
    }
}
