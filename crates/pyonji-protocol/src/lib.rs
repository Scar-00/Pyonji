//! What Pyonji's app and server say to each other, and how.
//!
//! The server owns the PTYs, the state of every screen and the tab layout.
//! A client keeps a copy of each screen, fed by the same output in the same
//! order, so drawing, scrolling and selecting never wait for the network.

pub mod color;
pub mod endpoint;
pub mod layout;
pub mod message;
pub mod transport;

pub use color::{Color, TerminalColors};
pub use endpoint::{Key, StateDir};
pub use layout::{Layout, PaneLayout, TabLayout};
pub use message::{ClientMessage, Program, ServerMessage, SessionInfo};

/// Raised whenever a message changes shape. Both ends must match.
pub const PROTOCOL_VERSION: u16 = 1;

/// The port a server is reached on when an address names none.
pub const DEFAULT_PORT: u16 = 7717;

/// Lines of history kept per session, on the server and in every client.
/// Both must agree, or a resize would reflow them differently.
pub const SCROLLBACK: usize = 2000;
