use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::{Layout, TerminalColors, Update};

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
    /// resizing is something a person does.
    Resize { id: u64, rows: u16, cols: u16 },
    /// Scroll this client's view of a session back by some lines, or
    /// forward if negative. The view then stays with that text.
    Scroll { id: u64, lines: i32 },
    /// Follow the session's output again.
    ScrollToEnd { id: u64 },
    /// Ask for the text from `start` through `end`, answered with
    /// [`ServerMessage::Copied`] unless `revision` is no longer current.
    Copy {
        id: u64,
        revision: u64,
        start: Spot,
        end: Spot,
    },
    /// The sessions to send [`ServerMessage::Draw`]s for from now on, which
    /// are none at first but those the client creates.
    Watch(Vec<u64>),
    /// A [`ServerMessage::Draw`] has been dealt with. The server sends only
    /// so many ahead of these.
    Drawn,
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
}

/// A cell of a session. Rows count from the top of the screen as it is when
/// not scrolled back; those in the history are negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Spot {
    pub row: i64,
    pub col: u16,
}

/// What there is to know about a session but its screen, which follows in a
/// [`ServerMessage::Draw`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: u64,
    pub rows: u16,
    pub cols: u16,
    pub title: String,
    pub name: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerMessage {
    /// Everything the server has. Replaces whatever the client knew.
    Welcome {
        /// See [`ServerRef::instance`](crate::ServerRef::instance).
        instance: u64,
        sessions: Vec<SessionInfo>,
        revision: u64,
        layout: Layout,
        ids: Range<u64>,
        /// Something the person should know, such as a port in use.
        notice: Option<String>,
    },
    /// Another client started a session.
    Created(SessionInfo),
    /// What changed about a session's screen since the last one of these.
    /// Output that comes faster than it can be shown is skipped over.
    Draw { id: u64, update: Update },
    Copied { text: String },
    Title { id: u64, title: String },
    Renamed { id: u64, name: Option<String> },
    /// The session ended, or could not start.
    Closed { id: u64, error: Option<String> },
    Layout { revision: u64, layout: Layout },
    Ids(Range<u64>),
}
