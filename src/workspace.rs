//! Keeping the window in step with the servers it is connected to.
//!
//! A tab can hold sessions of several machines, so there is a connection for
//! each machine. The layout, which says what is in which tab wherever it
//! runs, is kept by the server of this machine.

use std::collections::{HashMap, HashSet};

use gpui_tokio::Tokio;
use pyonji_protocol::{ClientMessage, Layout, ServerMessage, ServerRef, SessionRef};

use crate::{
    client::{Connection, RemoteServer, Target, Update},
    terminal::HostId,
    *,
};

pub struct Workspace {
    /// Every machine there has been any reason to connect to, by [`HostId`].
    /// They stay, so that an id never comes to mean another machine.
    hosts: Vec<Host>,
    links: u64,
    /// The last revision of the layout the local server sent, and the layout
    /// both sides are known to agree on. Whatever differs from it is news.
    revision: u64,
    layout: Layout,
}

#[derive(Default)]
struct Host {
    /// `None` for this machine.
    server: Option<RemoteServer>,
    connection: Option<Connection>,
    /// Tells updates of this connection from ones of those before it.
    link: u64,
    state: HostState,
    /// What sessions are known there were numbered by.
    instance: Option<u64>,
    /// What to open once there is a connection.
    pending: Vec<Opening>,
    /// What its server was last told.
    colors: Option<TerminalColors>,
    watched: Option<Vec<u64>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum HostState {
    #[default]
    Idle,
    Connecting,
    Up,
    /// Lost or out of reach, and tried again and again.
    Lost,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    NewSession,
    /// The session its server calls this.
    Attach(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    /// A tab of its own, as long as there is one free.
    Tab,
    /// Next to what is in the current tab.
    Split,
}

#[derive(Clone, Copy)]
struct Opening {
    what: What,
    place: Place,
}

/// A machine to pick from, as far as the window knows it.
pub struct Remote<'a> {
    pub host: HostId,
    pub server: &'a RemoteServer,
    pub instance: Option<u64>,
    pub connected: bool,
    /// Lost, rather than not connected to at all.
    pub lost: bool,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            hosts: vec![Host::default()],
            links: 0,
            revision: 0,
            layout: Layout::default(),
        }
    }
}

impl Host {
    fn name(&self) -> &str {
        self.server.as_ref().map_or("local", |server| &server.name)
    }
}

impl Workspace {
    fn host(&self, id: HostId) -> &Host {
        &self.hosts[id.0 as usize]
    }

    fn host_mut(&mut self, id: HostId) -> &mut Host {
        &mut self.hosts[id.0 as usize]
    }

    fn host_ids(&self) -> impl Iterator<Item = HostId> + use<> {
        (0..self.hosts.len() as u32).map(HostId)
    }

    /// The name of a machine, unless it is this one.
    pub fn remote_name(&self, host: HostId) -> Option<&str> {
        let host = self.hosts.get(host.0 as usize)?;
        Some(&host.server.as_ref()?.name)
    }

    /// The other machines the window has to do with.
    pub fn remotes(&self) -> impl Iterator<Item = Remote<'_>> {
        self.hosts.iter().zip(0..).filter_map(|(host, index)| {
            host.connection.as_ref()?;
            Some(Remote {
                host: HostId(index),
                server: host.server.as_ref()?,
                instance: host.instance,
                connected: host.state == HostState::Up,
                lost: host.state == HostState::Lost,
            })
        })
    }

    /// Which machine the session in front is on or what is being connected
    /// to, and whether that is in trouble.
    pub fn status(&self, active: Option<HostId>) -> (String, bool) {
        let waiting = |host: &&Host| host.state != HostState::Up && !host.pending.is_empty();
        if let Some(host) = self.hosts.iter().find(waiting) {
            return (format!("connecting to {}…", host.name()), false);
        }
        let host = self.host(active.unwrap_or(HostId::LOCAL));
        match host.state {
            HostState::Lost => (format!("reconnecting to {}…", host.name()), true),
            _ => (host.name().into(), false),
        }
    }

    /// The machine a server is on. The same server may be known by another
    /// address, which its instance gives away.
    fn find(&self, server: &RemoteServer, instance: Option<u64>) -> Option<HostId> {
        let address = server.full_address();
        self.host_ids().find(|id| {
            let host = self.host(*id);
            host.server.as_ref().is_some_and(|known| {
                known.full_address() == address || instance.is_some() && host.instance == instance
            })
        })
    }

    fn add(&mut self, server: RemoteServer) -> HostId {
        self.hosts.push(Host {
            server: Some(server),
            ..Host::default()
        });
        HostId(self.hosts.len() as u32 - 1)
    }

    /// What the layout calls a session.
    fn session_ref(&self, session: SessionId) -> SessionRef {
        let host = self.host(session.host);
        SessionRef {
            server: host.server.as_ref().map(|server| ServerRef {
                name: server.name.clone(),
                address: server.address.clone(),
                instance: host.instance.unwrap_or_default(),
            }),
            id: session.id,
        }
    }
}

impl Pyonji {
    /// Connect to the server that keeps this machine's sessions and the
    /// layout.
    pub fn connect_local(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect(HostId::LOCAL, false, window, cx);
    }

    /// Open something on the server called `name` in the config, or else the
    /// one at that address. Without a name, on this machine.
    pub fn open_on_named(
        &mut self,
        name: Option<&str>,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let server = name
            .filter(|name| *name != "local")
            .map(|name| {
                let configured = self.servers.iter().find(|server| server.name == name);
                match configured {
                    Some(server) => Ok(server.clone()),
                    None if name.is_empty() || name.contains(char::is_whitespace) => Err(anyhow!(
                        "`{name}` is neither in the config's `servers` nor an address"
                    )),
                    None => Ok(RemoteServer::at(name)),
                }
            })
            .transpose()?;
        self.open_on(server, None, What::NewSession, place, window, cx);
        Ok(())
    }

    /// Open something on `server`, or on this machine when there is none,
    /// connecting to it first if need be.
    pub fn open_on(
        &mut self,
        server: Option<RemoteServer>,
        instance: Option<u64>,
        what: What,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = match server {
            None => HostId::LOCAL,
            Some(server) => match self.workspace.find(&server, instance) {
                Some(host) => {
                    if !self.session_manager.is_connected(host) {
                        // The address it was just found at is the better one.
                        self.workspace.host_mut(host).server = Some(server);
                    }
                    host
                }
                None => self.workspace.add(server),
            },
        };
        let opening = Opening { what, place };
        if self.session_manager.is_connected(host) {
            self.open(host, opening, window, cx);
        } else {
            self.workspace.host_mut(host).pending.push(opening);
            // Anew even if it is being tried, which may be about to wait.
            self.connect(host, self.is_shown(host), window, cx);
        }
        cx.notify();
    }

    fn open(
        &mut self,
        host: HostId,
        Opening { what, place }: Opening,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.current_tab.unwrap_or(0);
        let slot = match place {
            Place::Tab if self.tabs[current].is_some() => self
                .tabs
                .iter()
                .position(Option::is_none)
                .unwrap_or(current),
            _ => current,
        };
        let opened = match what {
            What::NewSession => self
                .start_shell(host, None, cx)
                .and_then(|id| self.place_session(id, slot, None, cx))
                .map(|_| self.current_tab = Some(slot)),
            What::Attach(id) => {
                let id = SessionId { host, id };
                let owner = self.tabs.iter().position(|tab| {
                    tab.as_ref().is_some_and(|tab| tab.sessions().contains(&id))
                });
                let shown = match owner {
                    Some(owner) if place == Place::Tab => {
                        self.current_tab = Some(owner);
                        self.set_active_session(id);
                        self.resize_tab(owner, cx);
                        true
                    }
                    _ => self.attach_session(id, Some(slot), cx),
                };
                shown.then_some(()).context("that session has ended")
            }
        };
        if let Err(error) = opened {
            window.dispatch_action(Box::new(PushError::new(format!("{error:#}"))), cx);
        }
        self.wheel_remainder = 0.0;
    }

    /// Whether any tab shows a session of `host`.
    fn is_shown(&self, host: HostId) -> bool {
        self.placed_sessions().iter().any(|id| id.host == host)
    }

    fn placed_sessions(&self) -> Vec<SessionId> {
        self.tabs
            .iter()
            .flatten()
            .flat_map(TerminalTab::sessions)
            .collect()
    }

    /// Make a new connection, dropping any there was. A `patient` one is
    /// tried until it succeeds.
    fn connect(
        &mut self,
        id: HostId,
        patient: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.workspace.links += 1;
        let link = self.workspace.links;
        let target = match &self.workspace.host(id).server {
            None => Target::Local {
                listen: self.server_listen.clone(),
            },
            Some(server) => Target::Remote(server.clone()),
        };
        let (connection, updates) = Connection::open(
            target,
            self.terminal_colors,
            patient,
            &Tokio::handle(cx),
        );
        let host = self.workspace.host_mut(id);
        host.connection = Some(connection);
        host.link = link;
        host.state = HostState::Connecting;
        // Ends with the connection, which ends when it is dropped.
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                profile_value!("event.backlog", updates.len());
                let handled = this.update_in(cx, |this, window, cx| {
                    if this.workspace.host(id).link == link {
                        this.on_update(id, update, window, cx);
                        this.sync_workspace();
                        cx.notify();
                    }
                });
                if handled.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    fn on_update(
        &mut self,
        host: HostId,
        update: Update,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match update {
            Update::Message(message, stamp) => {
                stamp.record_since("event.data.queue_latency");
                self.on_message(host, message, window, cx);
            }
            Update::Lost(reason) => {
                self.workspace.host_mut(host).state = HostState::Lost;
                self.session_manager.disconnected(host);
                let name = self.workspace.host(host).name();
                let warning = format!("Lost the {name} server: {reason}. Reconnecting.");
                window.dispatch_action(Box::new(PushWarning::new(warning)), cx);
            }
            Update::Waiting(reason) => {
                let state = self.workspace.host_mut(host);
                state.state = HostState::Lost;
                let asked_for = !std::mem::take(&mut state.pending).is_empty();
                let name = self.workspace.host(host).name();
                let note = format!("Can't reach {name}, trying again. {reason}");
                self.session_manager.note(host, &note);
                if asked_for {
                    window.dispatch_action(Box::new(PushError::new(reason)), cx);
                }
            }
            Update::Failed(error) => {
                let state = self.workspace.host_mut(host);
                state.connection = None;
                state.state = HostState::Idle;
                state.pending.clear();
                if self.is_shown(host) {
                    self.connect(host, true, window, cx);
                }
                let error = PushError::new(format!("{error:#}")).autohide(false);
                window.dispatch_action(Box::new(error), cx);
                self.open_something(window, cx);
            }
        }
    }

    fn on_message(
        &mut self,
        host: HostId,
        message: ServerMessage,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = |id| SessionId { host, id };
        match message {
            ServerMessage::Draw { id, update } => {
                profile_scope!("event.data.handle");
                let id = session(id);
                let scrolled = self.session_manager.draw(id, &update);
                self.session_manager.send(host, ClientMessage::Drawn);
                if scrolled && self.selection_drag == Some(id) {
                    // Other text is under the pointer now.
                    self.extend_selection(window.mouse_position(), cx);
                }
                profile_count!("event.data.notify");
            }
            ServerMessage::Copied { text } => {
                if !text.is_empty() {
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                }
            }
            ServerMessage::Title { id, title } => {
                if let Some(session) = self.session_manager.session_mut(session(id)) {
                    session.set_title(title);
                }
            }
            ServerMessage::Renamed { id, name } => {
                if let Some(session) = self.session_manager.session_mut(session(id)) {
                    session.set_name(name);
                }
            }
            ServerMessage::Created(info) => {
                let id = session(info.id);
                self.session_manager.add(host, info);
                // The layout that places it may come sooner or later.
                if self.placed_sessions().contains(&id) {
                    self.note_pane_sizes(cx);
                } else {
                    self.detached_sessions.push(id);
                }
            }
            ServerMessage::Closed { id, error } => self.on_closed(session(id), error, window, cx),
            ServerMessage::Layout { revision, layout } if host == HostId::LOCAL => {
                self.workspace.revision = revision;
                self.apply_layout(&layout, true, window, cx);
            }
            // Another machine's layout is its own business.
            ServerMessage::Layout { .. } => {}
            ServerMessage::Ids(ids) => self.session_manager.add_ids(host, ids),
            ServerMessage::Welcome {
                instance,
                sessions,
                revision,
                layout,
                ids,
                notice,
            } => {
                let state = self.workspace.host_mut(host);
                let Some(connection) = &state.connection else {
                    return;
                };
                let outgoing = connection.outgoing.clone();
                let before = state.instance.replace(instance);
                state.state = HostState::Up;
                state.colors = None;
                state.watched = None;
                let restarted = before.is_some_and(|before| before != instance);
                let lost_panes = restarted && self.is_shown(host);
                if restarted {
                    // It numbers its sessions anew, so none is one shown here.
                    self.drop_panes(host, |_| false, cx);
                }
                self.session_manager.connected(host, outgoing, sessions, ids);
                if self.selection_drag.is_some_and(|session| session.host == host) {
                    self.selection_drag = None;
                }
                if host == HostId::LOCAL {
                    self.workspace.revision = revision;
                    self.apply_layout(&layout, before.is_some(), window, cx);
                    if before.is_none() {
                        self.follow_command_line(window, cx);
                    }
                    if let Some(notice) = notice {
                        window.dispatch_action(Box::new(PushWarning::new(notice)), cx);
                    }
                } else {
                    let there: HashSet<_> =
                        self.session_manager.session_ids().into_iter().collect();
                    self.drop_panes(host, |id| there.contains(&id), cx);
                }
                self.find_detached();
                if lost_panes {
                    let name = self.workspace.host(host).name();
                    let warning =
                        format!("The {name} server was restarted; its sessions are gone.");
                    window.dispatch_action(Box::new(PushWarning::new(warning)), cx);
                }
                for opening in std::mem::take(&mut self.workspace.host_mut(host).pending) {
                    self.open(host, opening, window, cx);
                }
                self.open_something(window, cx);
                self.note_pane_sizes(cx);
                if let Some(tab) = self.current_tab {
                    self.resize_tab(tab, cx);
                }
            }
        }
    }

    fn on_closed(
        &mut self,
        id: SessionId,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.placed_sessions().contains(&id);
        self.close_session(id, cx);
        if let Some(error) = error {
            window.dispatch_action(Box::new(PushError::new(error)), cx);
        } else if shown
            && self.tabs.iter().all(Option::is_none)
            && !self.session_manager.has_sessions_on(HostId::LOCAL)
        {
            cx.quit();
        }
    }

    /// Open what the command line asks for, once there is a layout to put it
    /// in.
    fn follow_command_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.cli.path.take() {
            let slot = self.tabs.iter().position(Option::is_none);
            match self.create_session(Some(&path), slot, None, cx) {
                Ok(_) => self.current_tab = slot.or(self.current_tab),
                Err(error) => window.dispatch_action(Box::new(PushError::new(error)), cx),
            }
        }
        if let Some(name) = self.cli.connect.take()
            && let Err(error) = self.open_on_named(Some(&name), Place::Tab, window, cx)
        {
            window.dispatch_action(Box::new(PushError::new(error)), cx);
        }
    }

    /// Start a shell here if there would be nothing to see otherwise.
    fn open_something(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expecting = self.workspace.hosts.iter().any(|host| !host.pending.is_empty());
        if expecting
            || self.tabs.iter().any(Option::is_some)
            || !self.session_manager.is_connected(HostId::LOCAL)
        {
            return;
        }
        let opening = Opening {
            what: What::NewSession,
            place: Place::Tab,
        };
        self.open(HostId::LOCAL, opening, window, cx);
    }

    /// Take the sessions of `host` that aren't to be kept out of the tabs.
    fn drop_panes(
        &mut self,
        host: HostId,
        keep: impl Fn(SessionId) -> bool,
        cx: &mut Context<Self>,
    ) {
        for slot in &mut self.tabs {
            let Some(tab) = slot else { continue };
            for id in tab.sessions() {
                if id.host == host && !keep(id) {
                    tab.remove_session(id);
                }
            }
            if tab.is_empty() {
                *slot = None;
            }
        }
        if let Some(current) = self.current_tab
            && self.tabs[current].is_none()
        {
            self.switch_to_previous_live_tab_or_stay(current, cx);
        }
    }

    fn find_detached(&mut self) {
        let placed = self.placed_sessions();
        self.detached_sessions = self.session_manager.session_ids();
        self.detached_sessions.retain(|id| !placed.contains(id));
    }

    fn layout(&self) -> Layout {
        let name = |session| self.workspace.session_ref(session);
        Layout {
            current_tab: self.current_tab,
            tabs: self
                .tabs
                .iter()
                .map(|tab| tab.as_ref().and_then(|tab| tab.to_layout(&name)))
                .collect(),
        }
    }

    /// The session a layout means, unless it is known to be gone. Machines
    /// not heard of before are added.
    fn resolve(&mut self, session: &SessionRef) -> Option<SessionId> {
        let Some(server) = &session.server else {
            let id = SessionId {
                host: HostId::LOCAL,
                id: session.id,
            };
            return self.session_manager.session(id).map(|_| id);
        };
        let remote = RemoteServer {
            name: server.name.clone(),
            address: server.address.clone(),
        };
        let host = match self.workspace.find(&remote, Some(server.instance)) {
            Some(host) => host,
            None => self.workspace.add(remote),
        };
        let connected = self.session_manager.is_connected(host);
        let known = self.workspace.host_mut(host);
        if connected && known.instance != Some(server.instance) {
            return None;
        }
        known.instance = Some(server.instance);
        Some(SessionId {
            host,
            id: session.id,
        })
    }

    /// Arrange the sessions as the layout says, connecting to the machines it
    /// needs. With `keep_view` whatever is in front here stays there, so that
    /// someone changing tabs or panes in another window doesn't change them in
    /// this one.
    fn apply_layout(
        &mut self,
        layout: &Layout,
        keep_view: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut layout = layout.clone();
        let mut ids = HashMap::new();
        for tab in layout.tabs.iter().flatten() {
            for session in tab.root.sessions() {
                if let Some(id) = self.resolve(session) {
                    ids.insert(session.clone(), id);
                }
            }
        }
        layout.retain(|session| ids.contains_key(session));
        for (index, slot) in self.tabs.iter_mut().enumerate() {
            let before = slot.take();
            let Some(tab) = layout.tabs.get(index).and_then(Option::as_ref) else {
                continue;
            };
            let mut tab = TerminalTab::from_layout(tab, &mut |session| ids[session]);
            if keep_view
                && let Some(before) = before
                && before
                    .active_session()
                    .is_some_and(|active| tab.set_active_session(active))
            {
                tab.set_focused(before.is_focused());
            }
            *slot = Some(tab);
        }
        let shown = |index: &usize| self.tabs.get(*index).is_some_and(Option::is_some);
        self.current_tab = self
            .current_tab
            .filter(|index| keep_view && shown(index))
            .or(layout.current_tab.filter(shown))
            .or_else(|| self.tabs.iter().position(Option::is_some))
            .or(Some(0));
        for id in self.placed_sessions() {
            if self.session_manager.session(id).is_none() {
                self.expect(id, window, cx);
            }
        }
        self.find_detached();
        self.workspace.layout = self.layout();
        self.wheel_remainder = 0.0;
        self.note_pane_sizes(cx);
    }

    /// Hold the place of a session on another machine until that tells about
    /// it.
    fn expect(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.host(id.host).connection.is_none() {
            self.connect(id.host, true, window, cx);
        }
        let host = self.workspace.host(id.host);
        if let Some(connection) = &host.connection {
            let (name, outgoing) = (host.name(), connection.outgoing.clone());
            let note = format!("Connecting to {name}…");
            self.session_manager.expect(id, outgoing, name, &note);
        }
    }

    /// Have the sessions in front know the size of their panes, without
    /// taking them over from a window that shows them at another.
    fn note_pane_sizes(&mut self, cx: &Context<Self>) {
        let terminal = self.terminal.read(cx);
        if !terminal.is_measured() {
            return;
        }
        for (id, geometry) in self.tab_layouts(terminal.rows, terminal.cols) {
            self.session_manager.resize_session(
                id,
                geometry.rows.max(1),
                geometry.cols.max(1),
                false,
            );
        }
    }

    /// Tell the servers what has changed here since they last knew.
    pub fn sync_workspace(&mut self) {
        let placed = self.placed_sessions();
        for id in self.workspace.host_ids() {
            if !self.session_manager.is_connected(id) {
                continue;
            }
            let host = self.workspace.host_mut(id);
            if host.colors != Some(self.terminal_colors) {
                host.colors = Some(self.terminal_colors);
                self.session_manager
                    .send(id, ClientMessage::Colors(self.terminal_colors));
            }
            // Those in tabs behind the current one too, so that switching to
            // them shows them as they are at once.
            let mut shown: Vec<_> = placed
                .iter()
                .filter(|session| session.host == id)
                .map(|session| session.id)
                .collect();
            shown.sort_unstable();
            if host.watched.as_ref() != Some(&shown) {
                self.session_manager
                    .send(id, ClientMessage::Watch(shown.clone()));
                host.watched = Some(shown);
            }
        }
        if !self.session_manager.is_connected(HostId::LOCAL) {
            return;
        }
        let layout = self.layout();
        if self.workspace.layout != layout {
            self.workspace.layout.clone_from(&layout);
            self.session_manager.send(
                HostId::LOCAL,
                ClientMessage::SetLayout {
                    base: self.workspace.revision,
                    layout,
                },
            );
        }
    }

    /// End a session. One whose server is out of reach is only forgotten.
    pub fn end_session(&mut self, id: SessionId, cx: &mut Context<Self>) -> bool {
        self.session_manager
            .send(id.host, ClientMessage::Kill { id: id.id });
        self.close_session(id, cx)
    }

    /// The other machine the session in front is on.
    pub fn active_remote(&self) -> Option<&str> {
        self.workspace.remote_name(self.active_session()?.host)
    }
}
