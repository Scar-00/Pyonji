use anyhow::{Context as _, Result};
use mlua::prelude::*;
use pyonji_protocol::{Cell, ClientMessage, Program, Screen, SessionInfo, Style, Update};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ops::Range,
    path::Path,
};

use crate::{
    client::{Outgoing, SessionInput},
    terminal::TerminalSession,
};

/// A machine sessions are on, for as long as this app runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HostId(pub u32);

impl HostId {
    /// The machine the app runs on.
    pub const LOCAL: Self = Self(0);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId {
    pub host: HostId,
    /// What the server of that machine calls it.
    pub id: u64,
}

impl SessionId {
    /// Where the host begins in the one number Lua sees. This machine's
    /// sessions are simply their own number there.
    const HOST_SHIFT: u32 = 40;
}

/// Written `3` for a session on this machine and `1.3` for one on another.
impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host != HostId::LOCAL {
            write!(f, "{}.", self.host.0)?;
        }
        write!(f, "{}", self.id)
    }
}

impl FromLua for SessionId {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        let number = u64::from_lua(value, lua)?;
        Ok(Self {
            host: HostId((number >> Self::HOST_SHIFT) as u32),
            id: number & ((1 << Self::HOST_SHIFT) - 1),
        })
    }
}

/// Parsed from a command line, the way it is displayed.
impl std::str::FromStr for SessionId {
    type Err = std::num::ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (host, id) = s.trim().split_once('.').unwrap_or(("0", s.trim()));
        Ok(Self {
            host: HostId(host.parse()?),
            id: id.parse()?,
        })
    }
}

impl IntoLua for SessionId {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        (u64::from(self.host.0) << Self::HOST_SHIFT | self.id).into_lua(lua)
    }
}

/// With fewer ids than this left, more are asked for.
const MIN_IDS: usize = 16;

/// A server this client is connected to.
struct Peer {
    outgoing: Outgoing,
    /// Given to this client by the server to name new sessions with.
    ids: VecDeque<u64>,
}

/// The sessions of every server, as far as this client shows them.
#[derive(Default)]
pub struct SessionManager {
    sessions: HashMap<SessionId, TerminalSession>,
    /// Only those there is a connection with now.
    peers: HashMap<HostId, Peer>,
    /// Sessions known only from the layout, until their server tells more.
    awaited: HashSet<SessionId>,
}

impl SessionManager {
    /// Start over with what a server has.
    pub fn connected(
        &mut self,
        host: HostId,
        outgoing: Outgoing,
        sessions: Vec<SessionInfo>,
        ids: Range<u64>,
    ) {
        self.sessions.retain(|id, _| id.host != host);
        self.awaited.retain(|id| id.host != host);
        let ids = ids.collect();
        self.peers.insert(host, Peer { outgoing, ids });
        for info in sessions {
            self.add(host, info);
        }
    }

    pub fn disconnected(&mut self, host: HostId) {
        self.peers.remove(&host);
    }

    pub fn is_connected(&self, host: HostId) -> bool {
        self.peers.contains_key(&host)
    }

    pub fn send(&self, host: HostId, message: ClientMessage) {
        if let Some(peer) = self.peers.get(&host) {
            _ = peer.outgoing.send(message);
        }
    }

    pub fn add_ids(&mut self, host: HostId, ids: Range<u64>) {
        if let Some(peer) = self.peers.get_mut(&host) {
            peer.ids.extend(ids);
        }
    }

    pub fn session_ids(&self) -> Vec<SessionId> {
        let mut ids: Vec<_> = self.sessions.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Take over a session a server has. What it shows follows.
    pub fn add(&mut self, host: HostId, info: SessionInfo) {
        let Some(peer) = self.peers.get(&host) else {
            return;
        };
        let input = SessionInput::new(info.id, peer.outgoing.clone(), (info.rows, info.cols));
        let screen = Screen::blank(info.rows, info.cols);
        let mut session = TerminalSession::new(input, screen, info.title);
        session.set_name(info.name);
        let id = SessionId { host, id: info.id };
        self.awaited.remove(&id);
        self.sessions.insert(id, session);
    }

    /// Hold the place of a session whose server has yet to say it exists,
    /// showing `note` in the meantime.
    pub fn expect(&mut self, id: SessionId, outgoing: Outgoing, title: &str, note: &str) {
        let screen = note_screen(note);
        let input = SessionInput::new(id.id, outgoing, screen.size());
        let session = TerminalSession::new(input, screen, title.into());
        self.sessions.insert(id, session);
        self.awaited.insert(id);
    }

    /// Change what the sessions still expected of a server show.
    pub fn note(&mut self, host: HostId, note: &str) {
        for id in self.awaited.iter().filter(|id| id.host == host) {
            if let Some(session) = self.sessions.get_mut(id) {
                session.screen = note_screen(note);
            }
        }
    }

    /// Usable at once; should the program fail to start, the server closes
    /// the session with the reason.
    pub fn create_session(
        &mut self,
        host: HostId,
        rows: u16,
        cols: u16,
        path: Option<&Path>,
        program: Program,
        env: Option<Vec<(String, String)>>,
    ) -> Result<SessionId> {
        let peer = self
            .peers
            .get_mut(&host)
            .context("not connected to the server")?;
        let id = peer
            .ids
            .pop_front()
            .context("the server has yet to allow more sessions")?;
        if peer.ids.len() < MIN_IDS {
            _ = peer.outgoing.send(ClientMessage::ReserveIds);
        }
        let title = match program {
            Program::Shell(_) => "cmd",
            Program::Ssh { .. } => "ssh",
        };
        _ = peer.outgoing.send(ClientMessage::Create {
            id,
            rows,
            cols,
            cwd: path.map(|path| path.to_string_lossy().into_owned()),
            program,
            env,
        });
        let input = SessionInput::new(id, peer.outgoing.clone(), (rows, cols));
        let session = TerminalSession::new(input, Screen::blank(rows, cols), title.into());
        let id = SessionId { host, id };
        self.sessions.insert(id, session);
        Ok(id)
    }

    /// End a session and forget it.
    pub fn kill_session(&mut self, id: SessionId) {
        self.send(id.host, ClientMessage::Kill { id: id.id });
        self.remove_session(id);
    }

    pub fn remove_session(&mut self, id: SessionId) {
        self.sessions.remove(&id);
        self.awaited.remove(&id);
    }

    /// Bring what is shown of a session up to date. Tells whether its view
    /// has scrolled.
    pub fn draw(&mut self, id: SessionId, update: &Update) -> bool {
        let Some(session) = self.sessions.get_mut(&id) else {
            return false;
        };
        let before = session.screen.status;
        if update.status.revision != before.revision {
            // Lines no longer refer to the selected text once something was
            // printed. Clearing prevents Copy from silently copying a
            // different command result.
            session.selection = None;
            if let Some(stamp) = session.input.take_input_stamp() {
                // First output after the user typed: the shell's echo.
                stamp.record_since("input.key_to_pty_output");
                session.input_stamp.set(Some(stamp));
            }
        }
        profile_scope!("screen.apply");
        session.screen.apply(update);
        session.input.resized(update.rows, update.cols);
        update.status.scrollback != before.scrollback
    }

    pub fn send_text(&mut self, id: SessionId, text: &str) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        session.input.add_bytes(text.as_bytes());
    }

    pub fn session(&self, id: SessionId) -> Option<&TerminalSession> {
        self.sessions.get(&id)
    }

    pub fn session_mut(&mut self, id: SessionId) -> Option<&mut TerminalSession> {
        self.sessions.get_mut(&id)
    }

    /// Have a session take the size of the pane it is shown in. Without
    /// `claim` that waits until someone uses it here; see [`SessionInput`].
    pub fn resize_session(&mut self, id: SessionId, rows: u16, cols: u16, claim: bool) {
        if let Some(session) = self.sessions.get_mut(&id) {
            session.input.want(rows, cols);
            if claim {
                session.input.claim();
            }
        }
    }

    pub fn has_sessions_on(&self, host: HostId) -> bool {
        self.sessions.keys().any(|id| id.host == host)
    }
}

/// A screen saying `note`, wrapped to what a small pane has room for.
fn note_screen(note: &str) -> Screen {
    const COLS: usize = 34;
    let mut lines = vec![String::new()];
    for word in note.split_whitespace() {
        let line = lines.last_mut().unwrap();
        if line.is_empty() || line.chars().count() + word.chars().count() < COLS {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        } else {
            lines.push(word.into());
        }
    }
    let mut screen = Screen::blank(lines.len() as u16, COLS as u16);
    screen.status.cursor_hidden = true;
    let style = Style {
        flags: Style::DIM,
        ..Style::default()
    };
    for (row, line) in lines.iter().enumerate() {
        let cells = screen.row_cells_mut(row as u16).into_iter().flatten();
        for (cell, char) in cells.zip(line.chars()) {
            *cell = Cell::new(char.encode_utf8(&mut [0; 4]), style);
        }
    }
    screen
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_say_which_machine_they_are_on() {
        let here: SessionId = "3".parse().unwrap();
        let there: SessionId = "2.3".parse().unwrap();
        assert_eq!((here.host, here.id), (HostId::LOCAL, 3));
        assert_eq!((there.host, there.id), (HostId(2), 3));
        assert!("2.".parse::<SessionId>().is_err());
        let lua = Lua::new();
        for id in [here, there] {
            assert_eq!(id.to_string().parse::<SessionId>().unwrap(), id);
            let value = id.into_lua(&lua).unwrap();
            assert_eq!(SessionId::from_lua(value, &lua).unwrap(), id);
        }
    }

    #[test]
    fn notes_wrap_between_words() {
        let screen = note_screen(&"word ".repeat(30));
        let row = |row| -> String {
            let cells = screen.row_cells(row).unwrap().iter();
            cells.map(|cell| cell.contents()).collect()
        };
        assert_eq!(row(0), "word".repeat(7));
        assert_eq!(screen.size().0, 5);
    }
}
