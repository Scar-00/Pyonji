//! What Pyonji's app and server say to each other, and how.
//!
//! A server owns PTYs, the state of their screens and a tab layout.
//! A client may be connected to several servers at once, one of which keeps
//! its layout. It holds the cells it shows and is sent what changes about them;
//! scrolling back and copying text are asked of the server.

pub mod color;
pub mod endpoint;
pub mod layout;
pub mod message;
pub mod screen;
pub mod transport;

pub use color::{Color, TerminalColors};
pub use endpoint::StateDir;
pub use layout::{Layout, PaneLayout, ServerRef, SessionRef, TabLayout};
pub use message::{ClientMessage, Program, ServerMessage, SessionInfo, Spot};
pub use screen::{Cell, CellColor, CursorShape, MouseMode, Screen, Style, Update};

/// Raised whenever a message changes shape. Both ends must match.
pub const PROTOCOL_VERSION: u16 = 4;

/// The port a server is reached on when an address names none.
pub const DEFAULT_PORT: u16 = 7717;
