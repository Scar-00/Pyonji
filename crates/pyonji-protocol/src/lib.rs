//! What Pyonji's app and server say to each other, and how.
//!
//! The server owns the PTYs, the state of every screen and the tab layout.
//! A client holds the cells it shows and is sent what changes about them;
//! scrolling back and copying text are asked of the server.

pub mod color;
pub mod endpoint;
pub mod layout;
pub mod message;
pub mod screen;
pub mod transport;

pub use color::{Color, TerminalColors};
pub use endpoint::{Key, StateDir};
pub use layout::{Layout, PaneLayout, TabLayout};
pub use message::{ClientMessage, Program, ServerMessage, SessionInfo, Spot};
pub use screen::{Cell, CellColor, CursorShape, MouseMode, Screen, Style, Update};

/// Raised whenever a message changes shape. Both ends must match.
pub const PROTOCOL_VERSION: u16 = 2;

/// The port a server is reached on when an address names none.
pub const DEFAULT_PORT: u16 = 7717;
