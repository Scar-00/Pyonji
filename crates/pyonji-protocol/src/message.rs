use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{Layout, TerminalColors};

/// What a new session runs.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Program {
    /// A shell by name or path; the server's default when there is none, or
    /// it isn't installed there.
    Shell(Option<String>),
    /// The server's own `ssh` client.
    Ssh { user: String, host: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMessage {
    /// Always first; answered with [`ServerMessage::Welcome`].
    Hello { colors: TerminalColors },
    /// Start a session under an id the server reserved for this client, so
    /// the client can use the id without waiting for an answer.
    Create {
        id: u64,
        rows: u16,
        cols: u16,
        cwd: Option<String>,
        program: Program,
        /// The client's environment, replacing the server's. Only sent to a
        /// server on the same machine, which may have been started long ago
        /// from another login.
        env: Option<Vec<(String, String)>>,
    },
    Input {
        id: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// The size this client has room for. It takes effect at once, since
    /// resizing is something a person does; see [`ServerMessage::Resized`].
    Resize { id: u64, rows: u16, cols: u16 },
    /// `None` goes back to the title the program sets.
    Rename { id: u64, name: Option<String> },
    Kill { id: u64 },
    /// The layout as changed by this client. `base` is the last revision the
    /// server sent it; a change based on anything older than another client's
    /// change is refused, and answered with the current layout.
    SetLayout { base: u64, layout: Layout },
    /// What the server answers programs asking for the terminal's colours.
    Colors(TerminalColors),
    /// Ask for more session ids.
    ReserveIds,
    /// Keeps the connection known to be alive in both directions.
    Ping,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: u64,
    pub rows: u16,
    pub cols: u16,
    pub title: String,
    pub name: Option<String>,
    /// Output that puts a fresh terminal of this size into the session's
    /// state, scrollback included.
    #[serde(with = "serde_bytes")]
    pub snapshot: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMessage {
    /// Everything the server has. Replaces whatever the client knew.
    Welcome {
        host: String,
        sessions: Vec<SessionInfo>,
        revision: u64,
        layout: Layout,
        ids: Range<u64>,
        /// Something the person should know, such as a port in use.
        notice: Option<String>,
    },
    /// Another client started a session.
    Created(SessionInfo),
    Output {
        id: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
    },
    /// The session's size changed at this point in its output. Clients resize
    /// their copy only on this, so every copy stays identical.
    Resized { id: u64, rows: u16, cols: u16 },
    Title { id: u64, title: String },
    Renamed { id: u64, name: Option<String> },
    /// The session ended, or could not start.
    Closed { id: u64, error: Option<String> },
    /// The client fell behind and output was dropped; start over from here.
    Resync(SessionInfo),
    Layout { revision: u64, layout: Layout },
    Ids(Range<u64>),
    Pong,
}
