//! Pick the server whose sessions the window shows: this machine's, one from
//! the config, one found nearby, or one at an address typed in.

use std::ops::Range;

use crate::{
    Next, Prev, Pyonji, Submit,
    assets::PyonjiAsset,
    client::RemoteServer,
    discover::{self, Found, Via},
    ui::{
        PyTheme as _,
        components::{
            PyInteractive as _, PyStyled as _, SearchField, counter, editable_combo_box,
            enter_mark, footer_status, hint, panel_footer, panel_header,
        },
    },
    util,
};
use gpui::{prelude::*, *};
use gpui_base::{Button, actions::Cancel, h_flex, v_flex};
use gpui_component::{
    Icon, IconName, WindowExt,
    input::{InputEvent, InputState},
};

const CONTEXT: &str = "ServersView";
const PLACEHOLDER: &str = "Find a server, or type an address…";
const ROW_HEIGHT: f32 = 48.0;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", Next, Some(CONTEXT)),
        KeyBinding::new("up", Prev, Some(CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CONTEXT)),
        KeyBinding::new("escape", Cancel, Some(CONTEXT)),
    ]);
}

#[derive(Clone, PartialEq)]
struct Entry {
    /// `None` is this machine.
    server: Option<RemoteServer>,
    detail: SharedString,
    icon: Glyph,
    /// The server the window already shows.
    current: bool,
    compatible: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Glyph {
    Here,
    There,
    Typed,
}

impl Entry {
    fn title(&self) -> String {
        match (&self.server, self.icon) {
            (None, _) => "This machine".into(),
            (Some(server), Glyph::Typed) => format!("Connect to {}", server.address),
            (Some(server), _) => server.name.clone(),
        }
    }

    /// Tells entries apart while others come and go around them.
    fn key(&self) -> String {
        self.server
            .as_ref()
            .map(RemoteServer::full_address)
            .unwrap_or_default()
    }

    fn matches(&self, query: &str) -> bool {
        self.title().to_lowercase().contains(query)
            || self
                .server
                .as_ref()
                .is_some_and(|server| server.address.to_lowercase().contains(query))
    }
}

pub struct ServersView {
    pyonji: WeakEntity<Pyonji>,
    focus_handle: FocusHandle,
    /// The [`Entry::key`] of what was picked; until something is, the first
    /// server there is any point in connecting to.
    selected: Option<String>,
    search_input: Entity<InputState>,
    scroll_handle: UniformListScrollHandle,
    found: Vec<Found>,
    /// Looks for servers until it is done or dropped.
    search: Option<Task<()>>,
    error: Option<&'static str>,
    /// The height this view last measured for itself; see `fit_height`.
    fit: Pixels,
}

impl ServersView {
    pub fn new(py: &WeakEntity<Pyonji>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx).placeholder(PLACEHOLDER));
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
            if this.focus_handle.is_focused(window) {
                window.focus(&this.search_input.focus_handle(cx), cx);
            }
        })
        .detach();
        Self {
            pyonji: py.clone(),
            focus_handle,
            selected: None,
            search_input,
            scroll_handle: UniformListScrollHandle::new(),
            found: vec![],
            search: None,
            error: None,
            fit: px(520.),
        }
    }

    /// Start over, looking for servers anew.
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_search(window, cx);
        self.found.clear();
        let results = discover::search();
        self.search = Some(cx.spawn(async move |this, cx| {
            while let Ok(found) = results.recv().await {
                if this.update(cx, |this, cx| this.add(found, cx)).is_err() {
                    return;
                }
            }
            _ = this.update(cx, |this, cx| {
                this.search = None;
                cx.notify();
            });
        }));
    }

    fn add(&mut self, found: Found, cx: &mut Context<Self>) {
        let known = self
            .found
            .iter_mut()
            .find(|known| known.identity.id == found.identity.id);
        match known {
            // At home both ways lead to it, and the direct one is quicker.
            Some(known) if known.via == Via::Tailscale => *known = found,
            Some(_) => {}
            None => self.found.push(found),
        }
        cx.notify();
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

    /// Everything known, whatever is typed.
    fn known(&self, cx: &App) -> Vec<Entry> {
        let py = util::read!(self.pyonji, cx);
        let current = py.workspace.remote().map(RemoteServer::full_address);
        let mut entries = vec![Entry {
            server: None,
            detail: "local".into(),
            icon: Glyph::Here,
            current: py.workspace.is_local(),
            compatible: true,
        }];
        entries.extend(py.servers.iter().map(|server| Entry {
            detail: format!("{} · from the config", server.address).into(),
            icon: Glyph::There,
            current: current.as_ref() == Some(&server.full_address()),
            server: Some(server.clone()),
            compatible: true,
        }));
        for found in &self.found {
            let server = RemoteServer {
                name: found.identity.host.clone(),
                address: found.address.to_string(),
            };
            let address = server.full_address();
            if py
                .servers
                .iter()
                .any(|known| known.full_address() == address)
            {
                continue;
            }
            let via = match found.via {
                Via::LocalNetwork => "local network",
                Via::Tailscale => "Tailscale",
            };
            entries.push(Entry {
                detail: format!("{} · {via}", server.address).into(),
                icon: Glyph::There,
                current: current.as_ref() == Some(&address),
                server: Some(server),
                compatible: found.compatible,
            });
        }
        // One that was typed in, or that is no longer to be found.
        if let Some(server) = py.workspace.remote()
            && !entries.iter().any(|entry| entry.current)
        {
            entries.push(Entry {
                detail: server.address.clone().into(),
                icon: Glyph::There,
                current: true,
                server: Some(server.clone()),
                compatible: true,
            });
        }
        entries
    }

    fn visible(&self, known: &[Entry], cx: &App) -> Vec<Entry> {
        let query = self.search_input.read(cx).value().trim().to_string();
        let lower = query.to_lowercase();
        let mut entries: Vec<_> = known
            .iter()
            .filter(|entry| entry.matches(&lower))
            .cloned()
            .collect();
        let typed = RemoteServer::at(&query);
        let is_known = entries.iter().any(|entry| {
            entry.key() == typed.full_address() || entry.title().to_lowercase() == lower
        });
        if !query.is_empty() && !query.contains(char::is_whitespace) && !is_known {
            entries.push(Entry {
                server: Some(typed),
                detail: "the address typed above".into(),
                icon: Glyph::Typed,
                current: false,
                compatible: true,
            });
        }
        entries
    }

    fn selection(&self, entries: &[Entry]) -> Option<usize> {
        self.selected
            .as_ref()
            .and_then(|key| entries.iter().position(|entry| entry.key() == *key))
            .or_else(|| {
                entries
                    .iter()
                    .position(|entry| !entry.current && entry.compatible)
            })
            .or(if entries.is_empty() { None } else { Some(0) })
    }

    fn navigate(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let entries = self.visible(&self.known(cx), cx);
        let Some(index) = self.selection(&entries) else {
            return;
        };
        let next = if backwards {
            index.saturating_sub(1)
        } else {
            (index + 1).min(entries.len() - 1)
        };
        self.selected = Some(entries[next].key());
        self.scroll_handle
            .scroll_to_item(next, ScrollStrategy::Nearest);
        self.error = None;
        cx.notify();
    }

    fn activate(&mut self, entry: &Entry, window: &mut Window, cx: &mut Context<Self>) {
        if !entry.compatible {
            self.selected = Some(entry.key());
            self.error = Some("It runs another release of Pyonji; both must run the same one.");
            cx.notify();
            return;
        }
        let server = entry.server.clone();
        _ = self
            .pyonji
            .update(cx, |py, cx| py.connect_to(server, window, cx));
        window.close_dialog(cx);
    }

    fn on_submit(&mut self, _: &Submit, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.visible(&self.known(cx), cx);
        if let Some(index) = self.selection(&entries) {
            self.activate(&entries[index], window, cx);
        }
    }

    fn on_cancel(&mut self, _: &Cancel, window: &mut Window, cx: &mut Context<Self>) {
        if self.search_input.read(cx).value().is_empty() {
            window.close_dialog(cx);
        } else {
            self.clear_search(window, cx);
        }
    }

    /// The height measured at the last render. The dialog is built while the
    /// app is mid-update, when this view can't read the app to measure itself.
    pub fn fit_height(&self) -> Pixels {
        self.fit
    }

    /// Re-measure, and redraw the window once if the dialog has to change size.
    fn update_fit(&mut self, rows: usize, window: &mut Window, cx: &mut App) {
        // Header (title and search), rows with the list's padding, footer, and
        // the dialog's padding and border.
        let fit = px(100.0 + rows.max(1) as f32 * ROW_HEIGHT + 16.0 + 40.0 + 10.0);
        if fit != self.fit {
            self.fit = fit;
            // Refresh is ignored during draw, so it has to wait for its end.
            window.defer(cx, |window, _| window.refresh());
        }
    }

    fn render_row(&self, entry: &Entry, selected: bool, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let icon = match entry.icon {
            Glyph::Here => Icon::new(PyonjiAsset::Terminal),
            Glyph::There => Icon::new(IconName::Globe),
            Glyph::Typed => Icon::new(IconName::ArrowRight),
        };
        let clicked = entry.clone();
        Button::new(format!("server-{}", entry.key()))
            .accessibility_label(format!("{}, {}", entry.title(), entry.detail))
            .role(gpui::accesskit::Role::ListBoxOption)
            .aria_selected(selected)
            .focusable(false)
            .tab_stop(false)
            .when(selected, |row| row.aria_active_descendant())
            .w_full()
            .h(px(ROW_HEIGHT))
            .list_row(selected, cx)
            .child(
                h_flex()
                    .size_full()
                    .items_center()
                    .gap_3()
                    .px_4()
                    .child(icon.size_4().flex_shrink_0().text_color(if selected {
                        theme.accent
                    } else {
                        theme.text_muted
                    }))
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .truncate()
                                    .mono(cx)
                                    .text_size(px(14.))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(if entry.compatible {
                                        theme.text
                                    } else {
                                        theme.text_disabled
                                    })
                                    .child(entry.title()),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_3()
                                    .mono(cx)
                                    .text_size(px(11.))
                                    .text_color(theme.text_muted)
                                    .child(entry.detail.clone())
                                    .when(!entry.compatible, |this| {
                                        this.child("·").child(
                                            div().text_color(theme.warning).child("other release"),
                                        )
                                    })
                                    .when(entry.current, |this| {
                                        this.child("·")
                                            .child(div().text_color(theme.accent).child("current"))
                                    }),
                            ),
                    )
                    .child(enter_mark(
                        selected && !entry.current && entry.compatible,
                        cx,
                    )),
            )
            .on_click(cx.listener(move |this, _, window, cx| this.activate(&clicked, window, cx)))
    }

    fn render_footer(&self, entries: &[Entry], cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let selected = self.selection(entries).map(|index| &entries[index]);
        let (status, color) = match self.error {
            Some(error) => (error, theme.error),
            None if self.search.is_some() => (
                "Looking on the local network and Tailscale…",
                theme.text_muted,
            ),
            None if self.found.is_empty() => (
                "Found none. Run pyonji-server on the other machine.",
                theme.text_muted,
            ),
            None => ("", theme.text_muted),
        };
        let clears = !self.search_input.read(cx).value().is_empty();
        panel_footer(cx)
            .child(footer_status(status, color))
            .when(entries.len() > 1, |this| {
                this.child(hint("↑↓", "choose", cx))
            })
            .when(
                selected.is_some_and(|entry| !entry.current && entry.compatible),
                |this| this.child(hint("⏎", "connect", cx)),
            )
            .child(hint("esc", if clears { "clear" } else { "close" }, cx))
    }
}

impl Render for ServersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let known = self.known(cx);
        let entries = self.visible(&known, cx);
        let selected = self.selection(&entries);
        self.update_fit(entries.len(), window, cx);
        let theme = cx.theme();
        let shown = entries
            .iter()
            .filter(|entry| entry.icon != Glyph::Typed)
            .count();
        let header = panel_header()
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
                            .child("Servers"),
                    )
                    .child(counter(shown, known.len(), "server", cx)),
            )
            .child(SearchField::new(&self.search_input).mono(cx));
        let footer = self.render_footer(&entries, cx);
        let rows = entries.len();
        let list = uniform_list(
            "servers-list",
            rows,
            cx.processor(move |this, range: Range<usize>, _, cx| {
                range
                    .map(|index| {
                        this.render_row(&entries[index], Some(index) == selected, cx)
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.scroll_handle)
        .size_full();
        v_flex()
            .id("servers-view")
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
            .child(
                editable_combo_box(
                    "server-search-results",
                    "Servers",
                    PLACEHOLDER,
                    &self.search_input,
                    true,
                    cx,
                )
                .size_full()
                .min_h_0()
                .child(header)
                .child(
                    v_flex()
                        .id("server-results-list")
                        .role(gpui::accesskit::Role::ListBox)
                        .aria_label("Matching servers")
                        .flex_1()
                        .min_h_0()
                        .py_2()
                        .child(list),
                )
                .child(footer),
            )
    }
}

impl Focusable for ServersView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}
