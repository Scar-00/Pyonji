//! Keeping the window in step with the servers it is connected to.
//!
//! A tab can hold sessions of several machines, so there is a connection for
//! each machine. This one is no different, except that its server is started
//! if there is none, and that it is where sessions go unless told otherwise.

use std::collections::HashSet;

use gpui_tokio::Tokio;
use pyonji_protocol::{ClientMessage, ServerMessage};

use crate::{
    client::{Connection, Server, Update},
    layout::{self, KnownServer, Layout},
    terminal::HostId,
    *,
};

/// How long the layout may be ahead of what is written down, so that dragging
/// a divider doesn't write a file for every step.
const SAVE_DELAY: Duration = Duration::from_secs(1);

pub struct Workspace {
    /// Every machine there has been any reason to connect to, by [`HostId`].
    /// They stay, so that an id never comes to mean another machine.
    hosts: Vec<Host>,
    /// The layout as it was last written down, once it has been read.
    saved: Option<Layout>,
    /// Going to write down the current one.
    saving: Option<Task<()>>,
}

struct Host {
    server: Server,
    link: Option<Link>,
    /// What sessions are known there were numbered by.
    instance: Option<u64>,
    /// What to open once there is a connection.
    pending: Vec<Opening>,
    /// What its server was last told.
    colors: Option<TerminalColors>,
    watched: Option<Vec<u64>>,
}

/// A connection, or the attempts to make one. Ends when dropped.
struct Link {
    connection: Connection,
    state: LinkState,
    _updates: Task<()>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LinkState {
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
    pub server: &'a Server,
    pub instance: Option<u64>,
    pub connected: bool,
    /// Lost, rather than not connected to at all.
    pub lost: bool,
}

impl Default for Workspace {
    fn default() -> Self {
        Self {
            hosts: vec![Host::new(Server::at(Server::LOCAL))],
            saved: None,
            saving: None,
        }
    }
}

impl Host {
    fn new(server: Server) -> Self {
        Self {
            server,
            link: None,
            instance: None,
            pending: vec![],
            colors: None,
            watched: None,
        }
    }

    fn state(&self) -> Option<LinkState> {
        self.link.as_ref().map(|link| link.state)
    }

    fn set_state(&mut self, state: LinkState) {
        if let Some(link) = &mut self.link {
            link.state = state;
        }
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
        let server = &self.hosts.get(host.0 as usize)?.server;
        (!server.is_local()).then_some(&server.name)
    }

    /// The other machines the window has to do with.
    pub fn remotes(&self) -> impl Iterator<Item = Remote<'_>> {
        self.hosts.iter().zip(0..).filter_map(|(host, index)| {
            let state = host.state().filter(|_| !host.server.is_local())?;
            Some(Remote {
                host: HostId(index),
                server: &host.server,
                instance: host.instance,
                connected: state == LinkState::Up,
                lost: state == LinkState::Lost,
            })
        })
    }

    /// Which machine the session in front is on or what is being connected
    /// to, and whether that is in trouble.
    pub fn status(&self, active: Option<HostId>) -> (String, bool) {
        let waiting =
            |host: &&Host| host.state() != Some(LinkState::Up) && !host.pending.is_empty();
        if let Some(host) = self.hosts.iter().find(waiting) {
            return (format!("connecting to {}…", host.server.name), false);
        }
        let host = self.host(active.unwrap_or(HostId::LOCAL));
        let name = &host.server.name;
        match host.state() {
            Some(LinkState::Lost) => (format!("reconnecting to {name}…"), true),
            _ => (name.clone(), false),
        }
    }

    /// The machine a server is on. The same server may be known by another
    /// address, which its instance gives away.
    fn find(&self, server: &Server, instance: Option<u64>) -> Option<HostId> {
        let address = server.full_address();
        self.host_ids().find(|id| {
            let host = self.host(*id);
            host.server.full_address() == address
                || instance.is_some() && host.instance == instance
        })
    }

    fn add(&mut self, server: Server) -> HostId {
        self.hosts.push(Host::new(server));
        HostId(self.hosts.len() as u32 - 1)
    }
}

impl Pyonji {
    /// Bring back the tabs as they were, and connect to the machines they need
    /// as well as this one.
    pub fn restore(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(layout) = Layout::load() {
            self.workspace.hosts = layout
                .servers
                .into_iter()
                .map(|known| Host {
                    instance: known.instance,
                    ..Host::new(known.server)
                })
                .collect();
            self.tabs = layout.tabs;
            self.current_tab = layout
                .current_tab
                .filter(|tab| self.tabs.get(*tab).is_some_and(Option::is_some))
                .or_else(|| self.tabs.iter().position(Option::is_some))
                .or(Some(0));
        }
        self.workspace.saved = Some(self.layout());
        self.connect(HostId::LOCAL, window, cx);
        for id in self.placed_sessions() {
            if self.workspace.host(id.host).link.is_none() {
                self.connect(id.host, window, cx);
            }
            // Holds its place until its server tells about it.
            let host = self.workspace.host(id.host);
            if let Some(link) = &host.link {
                let (name, outgoing) = (&host.server.name, link.connection.outgoing.clone());
                let note = format!("Connecting to {name}…");
                self.session_manager.expect(id, outgoing, name, &note);
            }
        }
        self.note_pane_sizes(cx);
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
        let name = name.unwrap_or(Server::LOCAL);
        let configured = self.servers.iter().find(|server| server.name == name);
        let server = match configured {
            Some(server) if name != Server::LOCAL => server.clone(),
            _ if name.is_empty() || name.contains(char::is_whitespace) => {
                return Err(anyhow!(
                    "`{name}` is neither in the config's `servers` nor an address"
                ));
            }
            _ => Server::at(name),
        };
        self.open_on(server, None, What::NewSession, place, window, cx);
        Ok(())
    }

    /// Open something on `server`, connecting to it first if need be.
    pub fn open_on(
        &mut self,
        server: Server,
        instance: Option<u64>,
        what: What,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let host = match self.workspace.find(&server, instance) {
            Some(host) => {
                let known = self.workspace.host_mut(host);
                if known.state() != Some(LinkState::Up) && !known.server.is_local() {
                    // The address it was just found at is the better one.
                    known.server = server;
                }
                host
            }
            None => self.workspace.add(server),
        };
        let opening = Opening { what, place };
        if self.session_manager.is_connected(host) {
            self.open(host, opening, window, cx);
        } else {
            self.workspace.host_mut(host).pending.push(opening);
            // Anew even if it is being tried, which may be about to wait.
            self.connect(host, window, cx);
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
        layout::sessions(&self.tabs)
    }

    /// Make a new connection, dropping any there was.
    fn connect(&mut self, id: HostId, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.workspace.host_mut(id);
        let (connection, updates) = Connection::open(host.server.clone(), &Tokio::handle(cx));
        let updates = cx.spawn_in(window, async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                profile_value!("event.backlog", updates.len());
                let goes_on = this.update_in(cx, |this, window, cx| {
                    let goes_on = this.on_update(id, update, window, cx);
                    this.sync_workspace(cx);
                    cx.notify();
                    goes_on
                });
                if !goes_on.unwrap_or(false) {
                    return;
                }
            }
        });
        host.link = Some(Link {
            connection,
            state: LinkState::Connecting,
            _updates: updates,
        });
    }

    /// Tells whether the connection is still wanted.
    fn on_update(
        &mut self,
        host: HostId,
        update: Update,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        match update {
            Update::Message(message, stamp) => {
                stamp.record_since("event.data.queue_latency");
                self.on_message(host, message, window, cx);
                true
            }
            Update::Down(reason) => self.on_down(host, reason, window, cx),
        }
    }

    fn on_down(
        &mut self,
        id: HostId,
        reason: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let shown = self.is_shown(id);
        let host = self.workspace.host_mut(id);
        let name = &host.server.name;
        match host.state() {
            Some(LinkState::Up) => {
                let warning = format!("Lost the {name} server: {reason}. Reconnecting.");
                self.session_manager.disconnected(id);
                window.dispatch_action(Box::new(PushWarning::new(warning)), cx);
            }
            // Nothing here waits for it, so whoever wanted it may think again.
            Some(LinkState::Connecting) if !shown => {
                host.link = None;
                host.pending.clear();
                let error = PushError::new(reason).autohide(false);
                window.dispatch_action(Box::new(error), cx);
                self.open_something(window, cx);
                return false;
            }
            _ => {
                let note = format!("Trying again: {reason}");
                self.session_manager.note(id, &note);
                if !std::mem::take(&mut host.pending).is_empty() {
                    window.dispatch_action(Box::new(PushError::new(reason)), cx);
                }
            }
        }
        self.workspace.host_mut(id).set_state(LinkState::Lost);
        true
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
                self.detached_sessions.push(session(info.id));
                self.session_manager.add(host, info);
            }
            ServerMessage::Closed { id, error } => self.on_closed(session(id), error, window, cx),
            ServerMessage::Ids(ids) => self.session_manager.add_ids(host, ids),
            ServerMessage::Welcome {
                instance,
                sessions,
                ids,
                notice,
            } => {
                let colors = self.terminal_colors;
                let known = self.workspace.host_mut(host);
                let Some(link) = &mut known.link else {
                    return;
                };
                link.state = LinkState::Up;
                let outgoing = link.connection.outgoing.clone();
                // Before anything is started that may ask for them.
                _ = outgoing.send(ClientMessage::Colors(colors));
                known.colors = Some(colors);
                known.watched = None;
                let before = known.instance.replace(instance);
                // It numbers its sessions anew, so none is one shown here.
                let restarted = before.is_some_and(|before| before != instance);
                let there: HashSet<_> = sessions.iter().map(|info| session(info.id)).collect();
                self.session_manager.connected(host, outgoing, sessions, ids);
                if self.selection_drag.is_some_and(|session| session.host == host) {
                    self.selection_drag = None;
                }
                if restarted && self.is_shown(host) {
                    let name = &self.workspace.host(host).server.name;
                    let warning =
                        format!("The {name} server was restarted; its sessions are gone.");
                    window.dispatch_action(Box::new(PushWarning::new(warning)), cx);
                }
                self.drop_panes(host, |id| !restarted && there.contains(&id), cx);
                self.find_detached();
                if host == HostId::LOCAL {
                    self.follow_command_line(window, cx);
                    if let Some(notice) = notice {
                        window.dispatch_action(Box::new(PushWarning::new(notice)), cx);
                    }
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

    /// Open what the command line asks for, the first time there is something
    /// to open it on.
    fn follow_command_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.cli.path.take() {
            let slot = self.tabs.iter().position(Option::is_none);
            let opened = path
                .absolutize()
                .map_err(Into::into)
                .and_then(|path| self.create_session(Some(&path), slot, None, cx));
            match opened {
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
        // Without the machines added since that no tab has a session of.
        let sessions = self.placed_sessions();
        let used = sessions.iter().map(|id| id.host.0 as usize).max().unwrap_or(0);
        Layout {
            servers: self.workspace.hosts[..=used]
                .iter()
                .map(|host| KnownServer {
                    server: host.server.clone(),
                    instance: host.instance,
                })
                .collect(),
            current_tab: self.current_tab,
            tabs: self.tabs.clone(),
        }
    }

    /// Write down the layout if it has changed. Until it has been read there
    /// is only one to lose.
    pub fn save_layout(&mut self) {
        self.workspace.saving = None;
        let layout = self.layout();
        if self.workspace.saved.as_ref().is_some_and(|saved| *saved != layout) {
            layout.save().log();
            // Not over and over if it can't be.
            self.workspace.saved = Some(layout);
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

    /// Tell the servers what has changed here since they last knew, and see to
    /// it that the layout is saved.
    pub fn sync_workspace(&mut self, cx: &Context<Self>) {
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
        let saved = self.workspace.saved.as_ref();
        if self.workspace.saving.is_none() && saved.is_some_and(|saved| *saved != self.layout()) {
            self.workspace.saving = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SAVE_DELAY).await;
                _ = this.update(cx, |this, _| this.save_layout());
            }));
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
