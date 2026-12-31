//! Find a running session and bring it back into the workspace.

use std::ops::Range;

use crate::{
    Next, Prev, Pyonji, Submit,
    assets::PyonjiAsset,
    terminal::SessionId,
    ui::{
        PyTheme as _,
        components::{
            EmptyState, PyInteractive as _, PyStyled as _, SearchField, counter,
            editable_combo_box, enter_mark, footer_status, hint, panel_footer, panel_header,
        },
    },
    util,
};
use gpui::{prelude::*, *};
use gpui_base::{Button, actions::Cancel, h_flex, v_flex};
use gpui_component::{
    Icon, WindowExt,
    input::{InputEvent, InputState},
};

const CONTEXT: &str = "SessionsView";
const ROW_HEIGHT: f32 = 48.0;

#[derive(Action, Clone, PartialEq)]
#[action(no_json)]
struct AttachToTab(usize);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", Next, Some(CONTEXT)),
        KeyBinding::new("up", Prev, Some(CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CONTEXT)),
        KeyBinding::new("escape", Cancel, Some(CONTEXT)),
    ]);
    cx.bind_keys(
        (0..9).map(|tab| {
            KeyBinding::new(&format!("alt-{}", tab + 1), AttachToTab(tab), Some(CONTEXT))
        }),
    );
}

#[derive(Clone)]
struct Entry {
    id: SessionId,
    title: String,
    /// The other machine it is on.
    machine: Option<String>,
    tab: Option<usize>,
    /// The session taking input now, so switching to it would do nothing.
    current: bool,
}

pub struct SessionsView {
    pyonji: WeakEntity<Pyonji>,
    detached_only: bool,
    focus_handle: FocusHandle,
    selected: Option<SessionId>,
    search_input: Entity<InputState>,
    scroll_handle: UniformListScrollHandle,
    error: Option<&'static str>,
    /// The height this view last measured for itself; see `fit_height`.
    fit: gpui::Pixels,
}

impl SessionsView {
    pub fn new(
        py: &WeakEntity<Pyonji>,
        detached_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search_input =
            cx.new(|cx| InputState::new(window, cx).placeholder("Find by name or session ID…"));
        cx.subscribe(&search_input, |this, _, event, cx| {
            if matches!(event, InputEvent::Change) {
                this.selected = None;
                this.error = None;
                this.scroll_handle
                    .scroll_to_item(0, ScrollStrategy::Nearest);
                cx.notify();
            }
        })
        .detach();
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, |this, window, cx| {
            if this.focus_handle.is_focused(window) && !this.entries(cx).is_empty() {
                window.focus(&this.search_input.focus_handle(cx), cx);
            }
        })
        .detach();
        Self {
            pyonji: py.clone(),
            detached_only,
            focus_handle,
            selected: None,
            search_input,
            scroll_handle: UniformListScrollHandle::new(),
            error: None,
            fit: gpui::px(520.),
        }
    }

    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_search(window, cx);
    }

    fn clear_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.search_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.selected = None;
        self.error = None;
        self.scroll_handle
            .scroll_to_item(0, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn entries(&self, cx: &App) -> Vec<Entry> {
        let py = util::read!(self.pyonji, cx);
        let machine = |id: SessionId| py.workspace.remote_name(id.host).map(str::to_owned);
        let mut entries = py
            .detached_sessions
            .iter()
            .filter_map(|id| {
                let session = py.session_manager.session(*id)?;
                Some(Entry {
                    id: *id,
                    title: session.title().to_string(),
                    machine: machine(*id),
                    tab: None,
                    current: false,
                })
            })
            .collect::<Vec<_>>();
        if !self.detached_only {
            let active = py.active_session();
            for (index, tab) in py.tabs.iter().enumerate() {
                let Some(tab) = tab else { continue };
                entries.extend(tab.sessions().into_iter().filter_map(|id| {
                    let session = py.session_manager.session(id)?;
                    Some(Entry {
                        id,
                        title: session.title().to_string(),
                        machine: machine(id),
                        tab: Some(index),
                        current: Some(id) == active,
                    })
                }));
            }
        }
        entries
    }

    fn visible(&self, cx: &App) -> Vec<Entry> {
        let query = self.search_input.read(cx).value().trim().to_lowercase();
        self.entries(cx)
            .into_iter()
            .filter(|entry| {
                query.is_empty()
                    || entry.title.to_lowercase().contains(&query)
                    || entry.id.to_string().contains(&query)
                    || entry
                        .machine
                        .as_ref()
                        .is_some_and(|machine| machine.to_lowercase().contains(&query))
            })
            .collect()
    }

    fn navigate(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let entries = self.visible(cx);
        let index = self
            .selected
            .and_then(|id| entries.iter().position(|entry| entry.id == id));
        let next = match (entries.len(), index, backwards) {
            (0, _, _) => None,
            (_, Some(index), true) => Some(index.saturating_sub(1)),
            (len, Some(index), false) => Some((index + 1).min(len - 1)),
            (len, None, true) => Some(len - 1),
            (_, None, false) => Some(0),
        };
        self.selected = next.map(|index| entries[index].id);
        if let Some(index) = next {
            self.scroll_handle
                .scroll_to_item(index, ScrollStrategy::Nearest);
        }
        self.error = None;
        cx.notify();
    }

    fn activate(
        &mut self,
        id: SessionId,
        destination: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Resolve ownership on activation: a session can close or move while
        // the dialog is open, and its old tab may now be empty.
        let activated =
            self.pyonji
                .update(cx, |py, cx| {
                    if py.session_manager.session(id).is_none() {
                        return false;
                    }
                    if py.detached_sessions.contains(&id) {
                        return py.attach_session(id, destination, cx);
                    }
                    let owner = py.tabs.iter().position(|tab| {
                        tab.as_ref().is_some_and(|tab| tab.sessions().contains(&id))
                    });
                    let Some(owner) = owner else { return false };
                    py.tabs[owner].as_mut().unwrap().set_active_session(id);
                    py.switch_tab(owner, cx)
                })
                .unwrap_or(false);
        if activated {
            window.close_dialog(cx);
        } else {
            self.error = Some("This session is no longer available. Choose another session.");
            cx.notify();
        }
    }

    fn on_submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(id) = self.selected {
            self.activate(id, None, window, cx);
        }
    }

    fn on_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_input.read(cx).value().is_empty() {
            window.close_dialog(cx);
        } else {
            self.clear_search(window, cx);
            window.focus(&self.search_input.focus_handle(cx), cx);
        }
    }

    /// The height measured at the last render. The dialog is built while the
    /// app is mid-update, when this view can't read the app to measure itself.
    pub fn fit_height(&self) -> gpui::Pixels {
        self.fit
    }

    /// Re-measure, and redraw the window once if the dialog has to change size.
    fn update_fit(&mut self, window: &mut Window, cx: &mut App) {
        let fit = self.measure(cx);
        if fit != self.fit {
            self.fit = fit;
            // Refresh is ignored during draw. Schedule it after this frame so
            // a dialog with no focused/blinking input still takes its new size.
            window.defer(cx, |window, _| window.refresh());
        }
    }

    /// How tall the sessions list needs to be for the sessions it shows, so a
    /// couple of sessions don't sit in a mostly empty dialog. The dialog caps it.
    fn measure(&self, cx: &App) -> Pixels {
        let total = self.entries(cx).len();
        let rows = self.visible(cx).len();
        let list = if rows == 0 {
            // The empty state's icon, heading and detail.
            150.0
        } else {
            rows as f32 * ROW_HEIGHT + 8.0
        };
        // Header (title and search), footer, and the dialog's padding and border.
        let header = if total == 0 { 56.0 } else { 100.0 };
        px(header + list + 40.0 + 10.0)
    }

    fn render_header(&self, shown: usize, total: usize, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        panel_header()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .gap_3()
                    .child(
                        div()
                            .truncate()
                            .text_size(px(16.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.text)
                            .child(if self.detached_only {
                                "Detached sessions"
                            } else {
                                "Sessions"
                            }),
                    )
                    // With nothing to count, the empty state already says so.
                    .when(total > 0, |this| {
                        this.child(counter(shown, total, "session", cx))
                    }),
            )
            .when(total > 0, |header| {
                header.child(SearchField::new(&self.search_input).mono(cx))
            })
    }

    fn render_row(&self, entry: &Entry, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let selected = self.selected == Some(entry.id);
        let id = entry.id;
        Button::new(format!("session-{id}"))
            .accessibility_label(format!(
                "{} session {id}: {}",
                if entry.tab.is_none() {
                    "Attach"
                } else {
                    "Switch to"
                },
                entry.title
            ))
            .role(gpui::accesskit::Role::ListBoxOption)
            .aria_selected(selected)
            .focusable(false)
            .tab_stop(false)
            .when(selected, |row| row.aria_active_descendant())
            .w_full()
            .h(px(ROW_HEIGHT))
            .list_row(selected, cx)
            .focus_visible(|style| style.border_color(theme.focus_ring).bg(theme.selected))
            .child(
                h_flex()
                    .size_full()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .child(
                        Icon::new(PyonjiAsset::Terminal)
                            .size_4()
                            .flex_shrink_0()
                            .text_color(if selected {
                                theme.accent
                            } else {
                                theme.text_muted
                            }),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                // The title is whatever the terminal set it
                                // to, so it reads in the terminal's face.
                                div()
                                    .truncate()
                                    .mono(cx)
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.text)
                                    .child(entry.title.clone()),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_3()
                                    .text_size(px(11.))
                                    .text_color(theme.text_muted)
                                    // Identifiers in mono, like the other overlays.
                                    .font_family(
                                        gpui_component::ActiveTheme::theme(&**cx)
                                            .mono_font_family
                                            .clone(),
                                    )
                                    .child(format!("ID {id}"))
                                    .when_some(entry.machine.clone(), |this, machine| {
                                        this.child("·").child(format!("on {machine}"))
                                    })
                                    .child("·")
                                    .when(!self.detached_only || entry.tab.is_some(), |this| {
                                        this.child(
                                            div()
                                                .text_color(if entry.tab.is_none() {
                                                    theme.accent
                                                } else {
                                                    theme.text_muted
                                                })
                                                .child(
                                                    entry
                                                        .tab
                                                        .map(|tab| format!("Tab {}", tab + 1))
                                                        .unwrap_or_else(|| "Detached".into()),
                                                ),
                                        )
                                    })
                                    .when(entry.current, |this| {
                                        this.child("·")
                                            .child(div().text_color(theme.accent).child("current"))
                                    }),
                            ),
                    )
                    // Enter on the session already in front does nothing.
                    .child(enter_mark(selected && !entry.current, cx)),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.activate(id, None, window, cx)))
    }

    fn render_list(&self, entries: Vec<Entry>, total: usize, cx: &Context<Self>) -> AnyElement {
        if entries.is_empty() {
            let heading = if total > 0 {
                "No matching sessions"
            } else if self.detached_only {
                "No detached sessions"
            } else {
                "No running sessions"
            };
            let detail = if total > 0 {
                "Try another name or session ID."
            } else if self.detached_only {
                "Detach a session from the palette to keep it running outside your tabs."
            } else {
                "Open a tab to start a new session."
            };
            return EmptyState::new(heading)
                .nothing(
                    if total > 0 {
                        gpui_component::IconName::Search
                    } else {
                        gpui_component::IconName::Inbox
                    },
                    cx,
                )
                .detail(detail)
                .into_any_element();
        }
        v_flex()
            .id("session-results-list")
            .role(gpui::accesskit::Role::ListBox)
            .aria_label("Matching sessions")
            .flex_1()
            .min_h_0()
            .py_2()
            .child(
                uniform_list(
                    "sessions-list",
                    entries.len(),
                    cx.processor(move |this, range: Range<usize>, _, cx| {
                        entries[range]
                            .iter()
                            .map(|entry| this.render_row(entry, cx).into_any_element())
                            .collect()
                    }),
                )
                .track_scroll(&self.scroll_handle)
                .size_full(),
            )
            .into_any_element()
    }

    fn render_footer(&self, entries: &[Entry], cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let entry = self
            .selected
            .and_then(|id| entries.iter().find(|entry| entry.id == id));
        let attach = entry.is_some_and(|entry| entry.tab.is_none());
        let current = entry.is_some_and(|entry| entry.current);
        let py = util::read!(self.pyonji, cx);
        // Enter on the session already in front does nothing, so it promises
        // nothing.
        let destination = entry
            .filter(|entry| !entry.current)
            .and_then(|entry| entry.tab.or(py.current_tab));
        // What enter will do, in the slot the palette uses for a command's
        // usage, so both screens answer "what happens now" in the same place.
        let (status, color) = match (self.error, destination) {
            (Some(error), _) => (error.to_string(), theme.error),
            (None, Some(tab)) => (
                format!(
                    "{} tab {}",
                    if attach { "Attach to" } else { "Switch to" },
                    tab + 1
                ),
                theme.text_muted,
            ),
            (None, None) if current => ("Already in front".into(), theme.text_muted),
            (None, None) => (String::new(), theme.text_muted),
        };
        panel_footer(cx)
            .child(footer_status(status, color))
            .when(entry.is_some() && entries.len() > 1, |this| {
                this.child(hint("↑↓", "choose", cx))
            })
            .when(destination.is_some(), |this| {
                this.child(hint("⏎", if attach { "attach" } else { "switch" }, cx))
            })
            .when(attach, |this| {
                this.child(hint("alt 1–9", "attach to tab", cx))
            })
            .child(hint(
                "esc",
                if self.search_input.read(cx).value().is_empty() {
                    "close"
                } else {
                    "clear search"
                },
                cx,
            ))
    }

    fn on_attach_to_tab(
        &mut self,
        action: &AttachToTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(id) = self.selected
            && util::read!(self.pyonji, cx).detached_sessions.contains(&id)
        {
            self.activate(id, Some(action.0), window, cx);
        }
    }
}

impl Render for SessionsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_fit(window, cx);
        let all = self.entries(cx);
        let total = all.len();
        let entries = self.visible(cx);
        if !self
            .selected
            .is_some_and(|id| entries.iter().any(|entry| entry.id == id))
        {
            self.selected = entries.first().map(|entry| entry.id);
            if self.selected.is_some() {
                self.scroll_handle
                    .scroll_to_item(0, ScrollStrategy::Nearest);
            }
        }
        v_flex()
            .id("sessions-view")
            .key_context(CONTEXT)
            .tab_group()
            .track_focus(&self.focus_handle)
            .size_full()
            .overflow_hidden()
            .rounded_lg()
            .on_action(cx.listener(|this, _: &Next, _, cx| this.navigate(false, cx)))
            .on_action(cx.listener(|this, _: &Prev, _, cx| this.navigate(true, cx)))
            .on_action(cx.listener(Self::on_submit))
            .on_action(cx.listener(Self::on_cancel))
            .on_action(cx.listener(Self::on_attach_to_tab))
            .child(
                editable_combo_box(
                    "session-search-results",
                    "Sessions",
                    "Find by name or session ID…",
                    &self.search_input,
                    true,
                    cx,
                )
                .size_full()
                .min_h_0()
                .child(self.render_header(entries.len(), total, cx))
                .child(self.render_list(entries.clone(), total, cx))
                .child(self.render_footer(&entries, cx)),
            )
    }
}

impl Focusable for SessionsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
