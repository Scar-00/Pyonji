//! Keeping the window in step with the server it is connected to.

use pyonji_protocol::{ClientMessage, Layout, ServerMessage, SessionInfo};

use crate::{
    client::{Connection, RemoteServer, Target, Update},
    *,
};

/// The server whose sessions the window shows.
#[derive(Default)]
pub struct Workspace {
    current: Option<Link>,
    /// Being connected to; takes over once it answers.
    next: Option<Link>,
    links: u64,
    /// The last revision of the layout the server sent, and the layout both
    /// sides are known to agree on. Whatever differs from it is news.
    revision: u64,
    layout: Layout,
    colors: Option<TerminalColors>,
    /// Lost and reconnecting.
    lost: bool,
}

struct Link {
    id: u64,
    connection: Connection,
}

impl Workspace {
    fn target(&self) -> Option<&Target> {
        Some(&self.current.as_ref()?.connection.target)
    }

    /// The remote server the window is connected to, if it isn't this
    /// machine's own.
    pub fn remote(&self) -> Option<&RemoteServer> {
        match self.target()? {
            Target::Local { .. } => None,
            Target::Remote(server) => Some(server),
        }
    }

    pub fn remote_name(&self) -> Option<&str> {
        Some(&self.remote()?.name)
    }

    pub fn is_local(&self) -> bool {
        self.target().is_none_or(Target::is_local)
    }

    /// What the status bar says about the connection, and whether it is
    /// trouble. Nothing while all is as usual.
    pub fn status(&self) -> Option<(String, bool)> {
        if let Some(next) = &self.next
            && !(self.current.is_none() && next.connection.target.is_local())
        {
            return Some((
                format!("connecting to {}…", next.connection.target.name()),
                false,
            ));
        }
        if self.lost {
            let name = self.target().map_or("local", Target::name);
            return Some((format!("reconnecting to {name}…"), true));
        }
        self.remote_name().map(|name| (name.into(), false))
    }
}

impl Pyonji {
    /// Show the sessions of the configured server called `name`, or else of
    /// the one at that address. Without a name, this machine's.
    pub fn connect(
        &mut self,
        name: Option<&str>,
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
        self.connect_to(server, window, cx);
        Ok(())
    }

    /// Show the sessions of `server`, or of this machine when there is none.
    pub fn connect_to(
        &mut self,
        server: Option<RemoteServer>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = match server {
            None => Target::Local {
                listen: self.server_listen.clone(),
            },
            Some(server) => Target::Remote(server),
        };
        if self.workspace.target() == Some(&target) && !self.workspace.lost {
            self.workspace.next = None;
            cx.notify();
            return;
        }
        self.workspace.links += 1;
        let id = self.workspace.links;
        let (connection, updates) = Connection::open(target, self.terminal_colors);
        self.workspace.next = Some(Link { id, connection });
        // Ends with the connection, which ends when its link is dropped.
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(update) = updates.recv().await {
                profile_value!("event.backlog", updates.len());
                let handled =
                    this.update_in(cx, |this, window, cx| this.on_update(id, update, window, cx));
                if handled.is_err() {
                    return;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_update(&mut self, link: u64, update: Update, window: &mut Window, cx: &mut Context<Self>) {
        if self.workspace.next.as_ref().is_some_and(|next| next.id == link) {
            match update {
                Update::Message(message @ ServerMessage::Welcome { .. }, _) => {
                    self.workspace.current = self.workspace.next.take();
                    self.on_welcome(message, false, window, cx);
                    self.sync_workspace();
                }
                Update::Message(..) | Update::Lost(_) => {}
                Update::Failed(error) => {
                    let was_remote = self
                        .workspace
                        .next
                        .take()
                        .is_some_and(|next| !next.connection.target.is_local());
                    let error = PushError::new(format!("{error:#}")).autohide(false);
                    window.dispatch_action(Box::new(error), cx);
                    if was_remote && self.workspace.current.is_none() {
                        self.connect_to(None, window, cx);
                    }
                }
            }
            cx.notify();
            return;
        }
        if self.workspace.current.as_ref().is_none_or(|current| current.id != link) {
            return;
        }
        match update {
            Update::Message(message, stamp) => {
                stamp.record_since("event.data.queue_latency");
                self.on_message(message, window, cx);
                self.sync_workspace();
            }
            Update::Lost(reason) => {
                self.workspace.lost = true;
                self.session_manager.disconnected();
                let name = self.workspace.target().map_or("local", Target::name);
                let warning = format!("Lost the {name} server: {reason}. Reconnecting.");
                window.dispatch_action(Box::new(PushWarning::new(warning)), cx);
            }
            Update::Failed(_) => {}
        }
        cx.notify();
    }

    fn on_message(&mut self, message: ServerMessage, window: &mut Window, cx: &mut Context<Self>) {
        match message {
            ServerMessage::Draw { id, update } => {
                profile_scope!("event.data.handle");
                let id = SessionId(id);
                let scrolled = self.session_manager.draw(id, &update);
                self.session_manager.send(ClientMessage::Drawn);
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
                if let Some(session) = self.session_manager.session_mut(SessionId(id)) {
                    session.set_title(title);
                }
            }
            ServerMessage::Renamed { id, name } => {
                if let Some(session) = self.session_manager.session_mut(SessionId(id)) {
                    session.set_name(name);
                }
            }
            ServerMessage::Created(info) => {
                // Detached until the layout that places it arrives.
                self.detached_sessions.push(SessionId(info.id));
                self.session_manager.add(info);
            }
            ServerMessage::Closed { id, error } => self.on_closed(SessionId(id), error, window, cx),
            ServerMessage::Layout { revision, layout } => {
                self.workspace.revision = revision;
                self.apply_layout(&layout, true, cx);
            }
            ServerMessage::Ids(ids) => self.session_manager.add_ids(ids),
            ServerMessage::Pong => {}
            // The connection was lost and made again.
            message @ ServerMessage::Welcome { .. } => self.on_welcome(message, true, window, cx),
        }
    }

    fn on_closed(
        &mut self,
        id: SessionId,
        error: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let closed = self.close_session(id, cx);
        if let Some(error) = error {
            window.dispatch_action(Box::new(PushError::new(error)), cx);
        } else if closed && self.session_manager.is_empty() {
            if self.workspace.is_local() {
                cx.quit();
            } else {
                self.connect_to(None, window, cx);
            }
        }
    }

    /// Show what the server has. `again` when this window was already
    /// showing it, and so has its own idea of what is in front.
    fn on_welcome(
        &mut self,
        message: ServerMessage,
        again: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ServerMessage::Welcome {
            sessions,
            revision,
            layout,
            ids,
            notice,
            ..
        } = message
        else {
            return;
        };
        let Some(link) = &self.workspace.current else {
            return;
        };
        let sessions: Vec<SessionInfo> = sessions;
        let lost_all = again && sessions.is_empty() && !self.session_manager.is_empty();
        self.session_manager
            .connected(link.connection.outgoing.clone(), sessions, ids);
        self.selection_drag = None;
        self.workspace.lost = false;
        self.workspace.revision = revision;
        self.workspace.colors = None;
        self.apply_layout(&layout, again, cx);
        // Kept as the server has it, so a tab opened below counts as news.
        self.workspace.layout = self.layout();
        if let Some(notice) = notice {
            window.dispatch_action(Box::new(PushWarning::new(notice)), cx);
        }
        if lost_all {
            let warning = PushWarning::new("The server was restarted; its sessions are gone.");
            window.dispatch_action(Box::new(warning), cx);
        }

        // A directory on the command line is one on this machine.
        let path = if self.workspace.is_local() {
            self.cli.path.take()
        } else {
            None
        };
        let empty = self.tabs.iter().all(Option::is_none);
        if path.is_some() || empty {
            let slot = self.tabs.iter().position(Option::is_none);
            let created = self.create_session(path.as_deref(), slot, None, cx);
            match created {
                Ok(_) => self.current_tab = slot.or(self.current_tab),
                Err(error) => window.dispatch_action(Box::new(PushError::new(error)), cx),
            }
        }
        if let Some(tab) = self.current_tab {
            self.resize_tab(tab, cx);
        }
    }

    fn layout(&self) -> Layout {
        Layout {
            current_tab: self.current_tab,
            tabs: self
                .tabs
                .iter()
                .map(|tab| tab.as_ref().and_then(TerminalTab::to_layout))
                .collect(),
        }
    }

    /// Arrange the sessions as the server says. With `keep_view` whatever is
    /// in front here stays there, so that someone changing tabs or panes in
    /// another window doesn't change them in this one.
    fn apply_layout(&mut self, layout: &Layout, keep_view: bool, cx: &mut Context<Self>) {
        let mut layout = layout.clone();
        layout.retain(|id| self.session_manager.session(SessionId(id)).is_some());
        for (index, slot) in self.tabs.iter_mut().enumerate() {
            let before = slot.take();
            let Some(tab) = layout.tabs.get(index).and_then(Option::as_ref) else {
                continue;
            };
            let mut tab = TerminalTab::from_layout(tab);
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
        let placed: Vec<_> = self
            .tabs
            .iter()
            .flatten()
            .flat_map(TerminalTab::sessions)
            .collect();
        self.detached_sessions = self.session_manager.session_ids();
        self.detached_sessions.retain(|id| !placed.contains(id));
        self.workspace.layout = self.layout();
        self.wheel_remainder = 0.0;

        let terminal = self.terminal.read(cx);
        for (id, geometry) in self.tab_layouts(terminal.rows, terminal.cols) {
            self.session_manager.resize_session(
                id,
                geometry.rows.max(1),
                geometry.cols.max(1),
                false,
            );
        }
    }

    /// Tell the server what has changed here since it last knew.
    pub fn sync_workspace(&mut self) {
        if !self.session_manager.is_connected() {
            return;
        }
        if self.workspace.colors != Some(self.terminal_colors) {
            self.workspace.colors = Some(self.terminal_colors);
            self.session_manager
                .send(ClientMessage::Colors(self.terminal_colors));
        }
        let layout = self.layout();
        if self.workspace.layout != layout {
            self.workspace.layout.clone_from(&layout);
            self.session_manager.send(ClientMessage::SetLayout {
                base: self.workspace.revision,
                layout,
            });
        }
    }

    /// Browsing for something to open shows this machine's files, which are
    /// no use to a session on another.
    pub fn open_opener(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(name) = self.workspace.remote_name() {
            let warning = format!("Can't browse files on {name}; use its shell instead.");
            window.dispatch_action(Box::new(PushWarning::new(warning)), cx);
            return;
        }
        self.overlay
            .update(cx, |this, cx| this.open(OverlayScreen::Opener, window, cx));
    }
}
