use anyhow::{Context as _, Result};
use mlua::prelude::*;
use pyonji_protocol::{ClientMessage, Program, SCROLLBACK, SessionInfo};
use std::{
    collections::{HashMap, VecDeque},
    num::NonZero,
    ops::Range,
    path::Path,
};

use crate::{
    client::{Outgoing, SessionInput},
    terminal::TerminalSession,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(pub u64);

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl FromLua for SessionId {
    fn from_lua(value: LuaValue, lua: &Lua) -> LuaResult<Self> {
        Ok(Self(u64::from_lua(value, lua)?))
    }
}

/// Parsed from a command line, where a session is written as its bare number.
impl std::str::FromStr for SessionId {
    type Err = std::num::ParseIntError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.trim().parse()?))
    }
}

impl IntoLua for SessionId {
    fn into_lua(self, lua: &Lua) -> LuaResult<LuaValue> {
        self.0.into_lua(lua)
    }
}

/// With fewer ids than this left, more are asked for.
const MIN_IDS: usize = 16;

fn parser(rows: u16, cols: u16) -> vt100::Parser {
    vt100::Parser::new(nonzero(rows), nonzero(cols), SCROLLBACK)
}

fn nonzero(size: u16) -> NonZero<u16> {
    NonZero::new(size).unwrap_or(NonZero::<u16>::MIN)
}

/// Copies of the server's sessions, kept up to date by what it sends.
#[derive(Default)]
pub struct SessionManager {
    sessions: HashMap<SessionId, TerminalSession>,
    /// `None` while there is no connection.
    outgoing: Option<Outgoing>,
    /// Given to this client by the server to name new sessions with.
    ids: VecDeque<u64>,
}

impl SessionManager {
    /// Start over with what a server has.
    pub fn connected(&mut self, outgoing: Outgoing, sessions: Vec<SessionInfo>, ids: Range<u64>) {
        self.sessions.clear();
        self.outgoing = Some(outgoing);
        self.ids = ids.collect();
        for info in sessions {
            self.restore(info);
        }
    }

    pub fn disconnected(&mut self) {
        self.outgoing = None;
    }

    pub fn is_connected(&self) -> bool {
        self.outgoing.is_some()
    }

    pub fn send(&self, message: ClientMessage) {
        if let Some(outgoing) = &self.outgoing {
            _ = outgoing.send(message);
        }
    }

    pub fn add_ids(&mut self, ids: Range<u64>) {
        self.ids.extend(ids);
    }

    pub fn session_ids(&self) -> Vec<SessionId> {
        let mut ids: Vec<_> = self.sessions.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Take over a session as the server describes it.
    pub fn restore(&mut self, info: SessionInfo) {
        let Some(outgoing) = &self.outgoing else {
            return;
        };
        profile_scope!("vt.restore");
        let mut vt = parser(info.rows, info.cols);
        vt.process(&info.snapshot);
        let id = SessionId(info.id);
        let size = (info.rows, info.cols);
        match self.sessions.get_mut(&id) {
            Some(session) => {
                session.vt = vt;
                session.selection = None;
                session.input.resized(info.rows, info.cols);
            }
            None => {
                let input = SessionInput::new(info.id, outgoing.clone(), size);
                self.sessions.insert(id, TerminalSession::new(input, vt, info.title.clone()));
            }
        }
        if let Some(session) = self.sessions.get_mut(&id) {
            session.set_title(info.title);
            session.set_name(info.name);
        }
    }

    /// Usable at once; should the program fail to start, the server closes
    /// the session with the reason.
    pub fn create_session(
        &mut self,
        rows: u16,
        cols: u16,
        path: Option<&Path>,
        program: Program,
        env: Option<Vec<(String, String)>>,
    ) -> Result<SessionId> {
        let outgoing = self.outgoing.clone().context("not connected to a server")?;
        let id = self
            .ids
            .pop_front()
            .context("the server has yet to allow more sessions")?;
        if self.ids.len() < MIN_IDS {
            _ = outgoing.send(ClientMessage::ReserveIds);
        }
        let title = match program {
            Program::Shell(_) => "cmd",
            Program::Ssh { .. } => "ssh",
        };
        _ = outgoing.send(ClientMessage::Create {
            id,
            rows,
            cols,
            cwd: path.map(|path| path.to_string_lossy().into_owned()),
            program,
            env,
        });
        let input = SessionInput::new(id, outgoing, (rows, cols));
        let session = TerminalSession::new(input, parser(rows, cols), title.into());
        self.sessions.insert(SessionId(id), session);
        Ok(SessionId(id))
    }

    /// End a session and forget it.
    pub fn kill_session(&mut self, id: SessionId) {
        self.send(ClientMessage::Kill { id: id.0 });
        self.remove_session(id);
    }

    pub fn remove_session(&mut self, id: SessionId) {
        self.sessions.remove(&id);
    }

    pub fn update_session(&mut self, id: SessionId, data: &[u8]) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        // Grid coordinates stop referring to the selected text after output changes.
        // Clearing prevents Copy from silently copying a different command result.
        session.selection = None;
        if let Some(stamp) = session.input.take_input_stamp() {
            // First output after the user typed: the shell's echo.
            stamp.record_since("input.key_to_pty_output");
            session.input_stamp.set(Some(stamp));
        }
        profile_scope!("vt.process");
        profile_count!("vt.process.bytes", data.len());
        session.vt.process(data);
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

    /// The server resized a session.
    pub fn session_resized(&mut self, id: SessionId, rows: u16, cols: u16) {
        let Some(session) = self.sessions.get_mut(&id) else {
            return;
        };
        profile_scope!("vt.resize");
        session.selection = None;
        session.input.resized(rows, cols);
        session
            .vt
            .screen_mut()
            .set_size(nonzero(rows), nonzero(cols));
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }
}
