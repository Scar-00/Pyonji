//! What is in which tab, kept on this machine from one start of the app to the
//! next. The sessions are on servers, which know nothing of it.

use pyonji_protocol::StateDir;
use serde::{Deserialize, Serialize};

use crate::{
    client::Server,
    terminal::{HostId, SessionId, Tab},
};

const FILE: &str = "layout.json";

pub type Tabs = [Option<Tab>; 9];

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    /// The machines the sessions are on, by [`HostId`].
    pub servers: Vec<KnownServer>,
    pub current_tab: Option<usize>,
    pub tabs: Tabs,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KnownServer {
    pub server: Server,
    /// Tells whether it still is the one that numbered its sessions.
    pub instance: Option<u64>,
}

pub fn sessions(tabs: &Tabs) -> Vec<SessionId> {
    tabs.iter().flatten().flat_map(Tab::sessions).collect()
}

impl Layout {
    /// The last one saved, if there is one that makes sense.
    pub fn load() -> Option<Self> {
        StateDir::open().ok()?.read(FILE).filter(Self::is_sound)
    }

    fn is_sound(&self) -> bool {
        let known = |id: &SessionId| (id.host.0 as usize) < self.servers.len();
        let own = self.servers.get(HostId::LOCAL.0 as usize);
        own.is_some_and(|known| known.server.is_local())
            && sessions(&self.tabs).iter().all(known)
            && self.tabs.iter().flatten().all(Tab::is_sound)
    }

    pub fn save(&self) -> anyhow::Result<()> {
        StateDir::open()?.write(FILE, self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::SplitDirection;

    fn layout() -> Layout {
        let id = |id: &str| id.parse::<SessionId>().unwrap();
        let mut tab = Tab::new(id("1"));
        assert!(tab.split_active(SplitDirection::Horizontal, id("2")));
        // Sessions of two machines may well have the same number.
        assert!(tab.split_active(SplitDirection::Vertical, id("1.2")));
        assert!(tab.set_active_session(id("2")));
        assert!(tab.toggle_focus());
        let known = |address, instance| KnownServer {
            server: Server::at(address),
            instance: Some(instance),
        };
        let mut tabs = Tabs::default();
        tabs[3] = Some(tab);
        Layout {
            servers: vec![known(Server::LOCAL, u64::MAX), known("192.168.1.5", 7)],
            current_tab: Some(3),
            tabs,
        }
    }

    #[test]
    fn a_layout_survives_being_saved() {
        let layout = layout();
        let saved = serde_json::to_string(&layout).unwrap();
        let read: Layout = serde_json::from_str(&saved).unwrap();
        assert_eq!(read, layout);
        assert!(read.is_sound());
    }

    #[test]
    fn a_layout_that_makes_no_sense_is_not_used() {
        let mut unknown = layout();
        unknown.servers.pop();
        assert!(!unknown.is_sound(), "a session on no known machine");
        let mut empty = layout();
        empty.servers.clear();
        assert!(!empty.is_sound());
        let mut elsewhere = layout();
        elsewhere.servers.swap(0, 1);
        assert!(!elsewhere.is_sound(), "this machine is not the first");
    }
}
