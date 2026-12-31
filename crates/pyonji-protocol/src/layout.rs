//! Which sessions sit in which tabs and panes, as stored by the server.

use serde::{Deserialize, Serialize};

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
    pub active: u64,
    pub focused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PaneLayout {
    Leaf(u64),
    Split {
        /// Stacked, rather than side by side.
        horizontal: bool,
        ratio_per_mille: u16,
        first: Box<Self>,
        second: Box<Self>,
    },
}

impl PaneLayout {
    pub fn first_session(&self) -> u64 {
        match self {
            Self::Leaf(id) => *id,
            Self::Split { first, .. } => first.first_session(),
        }
    }

    pub fn contains(&self, id: u64) -> bool {
        match self {
            Self::Leaf(leaf) => *leaf == id,
            Self::Split { first, second, .. } => first.contains(id) || second.contains(id),
        }
    }

    fn retain(self, alive: &impl Fn(u64) -> bool) -> Option<Self> {
        match self {
            Self::Leaf(id) => alive(id).then_some(Self::Leaf(id)),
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
    pub fn retain(&mut self, alive: impl Fn(u64) -> bool) {
        for slot in &mut self.tabs {
            let Some(tab) = slot.take() else { continue };
            let Some(root) = tab.root.retain(&alive) else {
                continue;
            };
            let active = if root.contains(tab.active) {
                tab.active
            } else {
                root.first_session()
            };
            let focused = tab.focused && matches!(root, PaneLayout::Split { .. });
            *slot = Some(TabLayout {
                root,
                active,
                focused,
            });
        }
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
                        first: Box::new(PaneLayout::Leaf(1)),
                        second: Box::new(PaneLayout::Leaf(2)),
                    },
                    active: 2,
                    focused: true,
                }),
                Some(TabLayout {
                    root: PaneLayout::Leaf(3),
                    active: 3,
                    focused: false,
                }),
            ],
        };
        layout.retain(|id| id == 1);
        assert_eq!(
            layout.tabs,
            [
                Some(TabLayout {
                    root: PaneLayout::Leaf(1),
                    active: 1,
                    focused: false,
                }),
                None
            ]
        );
    }
}
