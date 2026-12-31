//! Which sessions sit in which tabs and panes.
//!
//! The server of the machine a window is on keeps the layout, including the
//! panes that show sessions of other machines. Those machines know nothing
//! of it.

use serde::{Deserialize, Serialize};

/// A server on another machine than the one that keeps the layout.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ServerRef {
    pub name: String,
    pub address: String,
    /// Differs each time the server is started. It numbers its sessions anew
    /// then, so ids from before mean nothing any more.
    pub instance: u64,
}

/// A session on any machine.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SessionRef {
    /// `None` for the server that keeps the layout.
    pub server: Option<ServerRef>,
    pub id: u64,
}

impl SessionRef {
    pub fn local(id: u64) -> Self {
        Self { server: None, id }
    }
}

/// Sessions no tab names are detached.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Layout {
    /// The tab the last client to change the layout was looking at. Clients
    /// already connected keep their own.
    pub current_tab: Option<usize>,
    pub tabs: Vec<Option<TabLayout>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabLayout {
    pub root: PaneLayout,
    pub active: SessionRef,
    pub focused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneLayout {
    Leaf(SessionRef),
    Split {
        /// Stacked, rather than side by side.
        horizontal: bool,
        ratio_per_mille: u16,
        first: Box<Self>,
        second: Box<Self>,
    },
}

impl PaneLayout {
    pub fn first_session(&self) -> &SessionRef {
        match self {
            Self::Leaf(session) => session,
            Self::Split { first, .. } => first.first_session(),
        }
    }

    pub fn sessions(&self) -> Vec<&SessionRef> {
        match self {
            Self::Leaf(session) => vec![session],
            Self::Split { first, second, .. } => {
                let mut sessions = first.sessions();
                sessions.extend(second.sessions());
                sessions
            }
        }
    }

    pub fn contains(&self, session: &SessionRef) -> bool {
        match self {
            Self::Leaf(leaf) => leaf == session,
            Self::Split { first, second, .. } => {
                first.contains(session) || second.contains(session)
            }
        }
    }

    fn retain(self, alive: &impl Fn(&SessionRef) -> bool) -> Option<Self> {
        match self {
            Self::Leaf(session) => alive(&session).then_some(Self::Leaf(session)),
            Self::Split {
                horizontal,
                ratio_per_mille,
                first,
                second,
            } => match (first.retain(alive), second.retain(alive)) {
                (Some(first), Some(second)) => Some(Self::Split {
                    horizontal,
                    ratio_per_mille,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (one, other) => one.or(other),
            },
        }
    }
}

impl Layout {
    /// Drops every session `alive` denies, collapsing the splits they leave,
    /// the way the app does when a session closes.
    pub fn retain(&mut self, alive: impl Fn(&SessionRef) -> bool) {
        for slot in &mut self.tabs {
            let Some(tab) = slot.take() else { continue };
            let Some(root) = tab.root.retain(&alive) else {
                continue;
            };
            let active = if root.contains(&tab.active) {
                tab.active
            } else {
                root.first_session().clone()
            };
            let focused = tab.focused && matches!(root, PaneLayout::Split { .. });
            *slot = Some(TabLayout {
                root,
                active,
                focused,
            });
        }
    }

    pub fn is_empty(&self) -> bool {
        self.tabs.iter().all(Option::is_none)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_sessions_collapses_splits_and_empties_tabs() {
        let mut layout = Layout {
            current_tab: Some(0),
            tabs: vec![
                Some(TabLayout {
                    root: PaneLayout::Split {
                        horizontal: true,
                        ratio_per_mille: 300,
                        first: Box::new(PaneLayout::Leaf(SessionRef::local(1))),
                        second: Box::new(PaneLayout::Leaf(SessionRef::local(2))),
                    },
                    active: SessionRef::local(2),
                    focused: true,
                }),
                Some(TabLayout {
                    root: PaneLayout::Leaf(SessionRef::local(3)),
                    active: SessionRef::local(3),
                    focused: false,
                }),
            ],
        };
        layout.retain(|session| session.id == 1);
        assert_eq!(
            layout.tabs,
            [
                Some(TabLayout {
                    root: PaneLayout::Leaf(SessionRef::local(1)),
                    active: SessionRef::local(1),
                    focused: false,
                }),
                None
            ]
        );
    }
}
