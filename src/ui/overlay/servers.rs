//! Open a session on any machine: this one, one from the config, one found
//! nearby, or one at an address typed in. Sessions other machines already have
//! are listed below them.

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
    workspace::{Place, What},
};
use gpui::{prelude::*, *};
use gpui_base::{Button, actions::Cancel, h_flex, v_flex};
use gpui_tokio::Tokio;
use gpui_component::{
    Icon, IconName, WindowExt,
    input::{InputEvent, InputState},
};

actions!([OpenInSplit]);

const CONTEXT: &str = "ServersView";
const PLACEHOLDER: &str = "Find a server, or type an address…";
const ROW_HEIGHT: f32 = 48.0;

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("down", Next, Some(CONTEXT)),
        KeyBinding::new("up", Prev, Some(CONTEXT)),
        KeyBinding::new("enter", Submit, Some(CONTEXT)),
        KeyBinding::new("shift-enter", OpenInSplit, Some(CONTEXT)),
        KeyBinding::new("escape", Cancel, Some(CONTEXT)),
    ]);
}

#[derive(Clone)]
struct Entry {
    kind: Kind,
    /// `None` is this machine.
    server: Option<RemoteServer>,
    instance: Option<u64>,
    title: String,
    detail: String,
    note: Option<Note>,
    /// A session already in a tab, to go to rather than open.
    placed: bool,
    compatible: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A new session on the machine.
    Machine,
    /// The same, at the address typed in.
    Typed,
    /// A session the machine above it already has.
    Session(u64),
}

#[derive(Clone, Copy)]
enum Note {
    Good(&'static str),
    Bad(&'static str),
}

impl Entry {
    /// Tells entries apart while others come and go around them.
    fn key(&self) -> String {
        let address = self.server.as_ref().map(RemoteServer::full_address);
        let address = address.unwrap_or_default();
        match self.kind {
            Kind::Session(id) => format!("{address}/{id}"),
            _ => address,
        }
    }

    fn matches(&self, query: &str) -> bool {
        let address = self.server.as_ref().map(|server| &server.address);
        self.title.to_lowercase().contains(query)
            || address.is_some_and(|address| address.to_lowercase().contains(query))
    }

    fn what(&self) -> What {
        match self.kind {
            Kind::Session(id) => What::Attach(id),
            _ => What::NewSession,
        }
    }
}

/// A machine and the sessions to list below it.
struct Machine {
    entry: Entry,
    /// Only those of other machines: this one's have a list of their own.
    sessions: Vec<Entry>,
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
    /// Other addresses of servers in `found`.
    aliases: Vec<String>,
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
            aliases: vec![],
            search: None,
            error: None,
            fit: px(520.),
        }
    }

    /// Start over, looking for servers anew.
    pub fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.clear_search(window, cx);
        self.found.clear();
        self.aliases.clear();
        let pyonji = self.pyonji.clone();
        let runtime = Tokio::handle(cx);
        self.search = Some(cx.spawn(async move |this, cx| {
            // Only now, as the app may have been what opened this.
            let configured = pyonji.read_with(cx, |py, _| {
                py.servers.iter().map(RemoteServer::full_address).collect()
            });
            let results = discover::search(configured.unwrap_or_default(), &runtime);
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
        let address = |found: &Found| pyonji_server::with_default_port(&found.address);
        match known {
            // At home both ways lead to it, and the direct one is quicker. The
            // config knows best.
            Some(known) if rank(found.via) < rank(known.via) => {
                self.aliases.push(address(known));
                *known = found;
            }
            Some(_) => self.aliases.push(address(&found)),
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
    fn known(&self, cx: &App) -> Vec<Machine> {
        let py = util::read!(self.pyonji, cx);
        let here = Entry {
            kind: Kind::Machine,
            server: None,
            instance: None,
            title: "This machine".into(),
            detail: "new session here".into(),
            note: None,
            placed: false,
            compatible: true,
        };
        let mut machines = vec![Machine {
            entry: here,
            sessions: vec![],
        }];

        // Those the window is connected to, whose sessions it knows best.
        for remote in py.workspace.remotes() {
            let note = if remote.connected {
                Some(Note::Good("connected"))
            } else if remote.lost {
                Some(Note::Bad("out of reach"))
            } else {
                None
            };
            let sessions = py.session_manager.session_ids().into_iter().filter_map(|id| {
                if id.host != remote.host || !remote.connected {
                    return None;
                }
                let title = py.session_manager.session(id)?.title().to_string();
                let tab = py.tabs.iter().position(|tab| {
                    tab.as_ref().is_some_and(|tab| tab.sessions().contains(&id))
                });
                Some(Self::session(remote.server, remote.instance, id.id, title, tab))
            });
            machines.push(Machine {
                sessions: sessions.collect(),
                entry: Self::machine(remote.server.clone(), remote.instance, note),
            });
        }

        // Then those that were found, or are only named in the config.
        for found in &self.found {
            let server = RemoteServer {
                name: found.identity.host.clone(),
                address: found.address.clone(),
            };
            // By the name the config gives it, if that is where it is.
            let configured = py
                .servers
                .iter()
                .find(|known| known.full_address() == server.full_address());
            let server = configured.unwrap_or(&server);
            let instance = Some(found.identity.id);
            let known = machines.iter_mut().find(|machine| {
                let entry = &machine.entry;
                entry.instance == instance
                    || entry.server.as_ref().map(RemoteServer::full_address)
                        == Some(server.full_address())
            });
            let sessions = found.sessions.iter().flatten().map(|info| {
                let title = info.name.as_ref().unwrap_or(&info.title).clone();
                Self::session(server, instance, info.id, title, None)
            });
            match known {
                None => {
                    let note = found
                        .sessions
                        .is_none()
                        .then_some(Note::Bad("other release"));
                    let mut entry = Self::machine(server.clone(), instance, note);
                    entry.compatible = found.sessions.is_some();
                    entry.detail += match found.via {
                        Via::Config => "",
                        Via::LocalNetwork => " · local network",
                        Via::Tailscale => " · Tailscale",
                    };
                    machines.push(Machine {
                        entry,
                        sessions: sessions.collect(),
                    });
                }
                // Out of reach where it used to be, but not here.
                Some(known) if matches!(known.entry.note, Some(Note::Bad(_))) => {
                    known.sessions = sessions.collect();
                    known.entry = Self::machine(server.clone(), instance, None);
                }
                Some(_) => {}
            }
        }
        for server in &py.servers {
            let address = server.full_address();
            let listed = machines.iter().any(|machine| {
                let known = machine.entry.server.as_ref();
                known.is_some_and(|known| known.full_address() == address)
            }) || self.is_elsewhere(&address);
            if !listed {
                machines.push(Machine {
                    entry: Self::machine(server.clone(), None, None),
                    sessions: vec![],
                });
            }
        }
        machines
    }

    /// Whether the server at `address` is listed by another one it has.
    fn is_elsewhere(&self, address: &str) -> bool {
        self.aliases.iter().any(|alias| alias == address)
    }

    fn machine(server: RemoteServer, instance: Option<u64>, note: Option<Note>) -> Entry {
        Entry {
            kind: Kind::Machine,
            title: server.name.clone(),
            detail: server.address.clone(),
            server: Some(server),
            instance,
            note,
            placed: false,
            compatible: true,
        }
    }

    fn session(
        server: &RemoteServer,
        instance: Option<u64>,
        id: u64,
        title: String,
        tab: Option<usize>,
    ) -> Entry {
        Entry {
            kind: Kind::Session(id),
            server: Some(server.clone()),
            instance,
            title,
            detail: match tab {
                Some(tab) => format!("running · tab {}", tab + 1),
                None => "running".into(),
            },
            note: None,
            placed: tab.is_some(),
            compatible: true,
        }
    }

    /// The rows to show. A machine that matches brings its sessions along,
    /// and a session that matches its machine.
    fn visible(&self, known: Vec<Machine>, cx: &App) -> Vec<Entry> {
        let query = self.search_input.read(cx).value().trim().to_string();
        let lower = query.to_lowercase();
        let typed = RemoteServer::at(&query);
        let mut entries = vec![];
        let mut is_known = false;
        for Machine { entry, sessions } in known {
            is_known |= entry.key() == typed.full_address() || entry.title.to_lowercase() == lower;
            if entry.matches(&lower) {
                entries.push(entry);
                entries.extend(sessions);
            } else {
                let sessions: Vec<_> = sessions
                    .into_iter()
                    .filter(|session| session.matches(&lower))
                    .collect();
                if !sessions.is_empty() {
                    entries.push(entry);
                    entries.extend(sessions);
                }
            }
        }
        if !query.is_empty() && !query.contains(char::is_whitespace) && !is_known {
            entries.push(Entry {
                kind: Kind::Typed,
                title: format!("Connect to {query}"),
                detail: "new session at the address typed above".into(),
                server: Some(typed),
                instance: None,
                note: None,
                placed: false,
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
                    .position(|entry| entry.server.is_some() && entry.compatible)
            })
            .or(if entries.is_empty() { None } else { Some(0) })
    }

    fn navigate(&mut self, backwards: bool, cx: &mut Context<Self>) {
        let entries = self.visible(self.known(cx), cx);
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

    fn activate(
        &mut self,
        entry: &Entry,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !entry.compatible {
            self.selected = Some(entry.key());
            self.error = Some("It runs another release of Pyonji; both must run the same one.");
            cx.notify();
            return;
        }
        let server = entry.server.clone();
        // First, so that focus goes to what opens.
        window.close_dialog(cx);
        _ = self.pyonji.update(cx, |py, cx| {
            py.open_on(server, entry.instance, entry.what(), place, window, cx);
        });
    }

    fn open_selected(&mut self, place: Place, window: &mut Window, cx: &mut Context<Self>) {
        let entries = self.visible(self.known(cx), cx);
        if let Some(index) = self.selection(&entries) {
            self.activate(&entries[index], place, window, cx);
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
        let icon = match (entry.kind, &entry.server) {
            (Kind::Machine, Some(_)) => Icon::new(IconName::Globe),
            (Kind::Typed, _) => Icon::new(IconName::ArrowRight),
            _ => Icon::new(PyonjiAsset::Terminal),
        };
        let nested = matches!(entry.kind, Kind::Session(_));
        let clicked = entry.clone();
        Button::new(format!("server-{}", entry.key()))
            .accessibility_label(format!("{}, {}", entry.title, entry.detail))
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
                    .when(nested, |row| row.pl_10())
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
                                    .child(entry.title.clone()),
                            )
                            .child(
                                h_flex()
                                    .items_center()
                                    .gap_3()
                                    .mono(cx)
                                    .text_size(px(11.))
                                    .text_color(theme.text_muted)
                                    .child(entry.detail.clone())
                                    .when_some(entry.note, |this, note| {
                                        let (text, color) = match note {
                                            Note::Good(text) => (text, theme.accent),
                                            Note::Bad(text) => (text, theme.warning),
                                        };
                                        this.child("·").child(div().text_color(color).child(text))
                                    }),
                            ),
                    )
                    .child(enter_mark(
                        selected && entry.compatible,
                        cx,
                    )),
            )
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                let place = if event.modifiers().shift {
                    Place::Split
                } else {
                    Place::Tab
                };
                this.activate(&clicked, place, window, cx);
            }))
    }

    fn render_footer(&self, entries: &[Entry], cx: &Context<Self>) -> impl IntoElement + use<> {
        let theme = cx.theme();
        let selected = self.selection(entries).map(|index| &entries[index]);
        let (status, color) = match self.error {
            Some(error) => (error, theme.error),
            None if self.search.is_some() => (
                "Looking nearby…",
                theme.text_muted,
            ),
            None if self.found.is_empty() => (
                "Found none. Run pyonji-server on another machine.",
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
            .when_some(selected.filter(|entry| entry.compatible), |this, entry| {
                let enter = if entry.placed { "go to" } else { "new tab" };
                this.child(hint("⏎", enter, cx))
                    .child(hint("shift ⏎", "split", cx))
            })
            .child(hint("esc", if clears { "clear" } else { "close" }, cx))
    }
}

/// The lower, the better a way to a server that was found several ways.
fn rank(via: Via) -> u8 {
    match via {
        Via::Config => 0,
        Via::LocalNetwork => 1,
        Via::Tailscale => 2,
    }
}

impl Render for ServersView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let known = self.known(cx);
        let total = known.len();
        let entries = self.visible(known, cx);
        let selected = self.selection(&entries);
        self.update_fit(entries.len(), window, cx);
        let theme = cx.theme();
        let shown = entries
            .iter()
            .filter(|entry| entry.kind == Kind::Machine)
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
                            .child("Machines"),
                    )
                    .child(counter(shown, total, "machine", cx)),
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
            .on_action(cx.listener(|this, _: &Submit, window, cx| {
                this.open_selected(Place::Tab, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenInSplit, window, cx| {
                this.open_selected(Place::Split, window, cx);
            }))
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
