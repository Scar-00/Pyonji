use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    num::NonZeroU16,
    ops::Range,
    path::PathBuf,
    process::Command,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use pyonji_protocol::{
    ClientMessage, Layout, Program, Screen, ServerMessage, SessionInfo, SessionRef,
    TerminalColors,
    transport::{Writer, encode},
};
use tokio::sync::Notify;

use crate::{
    outbox::{Frame, Next, Outbox},
    pty::{Pty, Spec},
    replies::Replies,
    view,
};

/// Session ids handed to a client at a time.
const IDS: u64 = 64;
/// Lines of history kept per session.
const SCROLLBACK: usize = 2000;

struct Session {
    pty: Pty,
    vt: vt100::Parser<Replies>,
    /// Where the screen begins, counting every line there ever was.
    top: u64,
    /// Raised by anything that may give a line other text.
    revision: u64,
    title: String,
    name: Option<String>,
}

struct Client {
    outbox: Arc<Outbox>,
    ids: BTreeSet<u64>,
    /// The sessions it wants drawn.
    watched: BTreeSet<u64>,
    /// The newest revision of the layout this client didn't make itself.
    /// Changes based on an older one would undo someone else's.
    foreign_revision: u64,
    /// The line at the top of its view of each session it has scrolled back.
    scrolled: BTreeMap<u64, u64>,
}

#[derive(Default)]
pub struct State {
    clients: BTreeMap<u64, Client>,
    sessions: BTreeMap<u64, Session>,
    next_client: u64,
    next_session: u64,
    revision: u64,
    layout: Layout,
    /// The layout has changed since it was last written down.
    unsaved: bool,
    colors: Option<TerminalColors>,
    /// Told to every client that connects.
    pub notice: Option<String>,
    pub stopping: bool,
    /// Something [`run`](crate::run) looks after has changed: whether there
    /// is anyone or anything here, the layout, or `stopping`.
    changed: Arc<Notify>,
}

/// The server's state, and every way it changes.
///
/// Whatever a client is told is queued while the state is locked, so all of
/// them see changes in the order they happened.
#[derive(Clone, Default)]
pub struct Shared(Arc<Mutex<State>>);

fn size(rows: u16, cols: u16) -> (NonZeroU16, NonZeroU16) {
    (
        NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
        NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
    )
}

impl Session {
    fn info(&self, id: u64) -> SessionInfo {
        let screen = self.vt.screen();
        let (rows, cols) = screen.size();
        SessionInfo {
            id,
            rows: rows.get(),
            cols: cols.get(),
            title: self.title.clone(),
            name: self.name.clone(),
        }
    }

    /// Something was printed. Tells whether the history started over, which
    /// a reset does without saying so.
    fn advance(&mut self) -> bool {
        self.revision += 1;
        let before = self.top;
        let screen = self.vt.screen();
        // Without a history of its own the alternate screen moves nothing.
        if !screen.alternate_screen() {
            self.top = self.vt.callbacks().forgotten + screen.scrollback_len() as u64;
        }
        self.top < before
    }
}

impl State {
    fn scroll_all_to_end(&mut self, session: u64) {
        for client in self.clients.values_mut() {
            client.scrolled.remove(&session);
        }
    }

    fn redraw(&self, session: u64) {
        for client in self.clients.values() {
            if client.watched.contains(&session) {
                client.outbox.redraw(session);
            }
        }
    }

    /// A session as a client sees it now.
    fn capture(&mut self, client: u64, id: u64) -> Option<Screen> {
        let session = self.sessions.get_mut(&id)?;
        let scrolled = &mut self.clients.get_mut(&client)?.scrolled;
        let back = scrolled.get(&id).map_or(0, |line| session.top - line);
        Some(view::capture(
            session.vt.screen_mut(),
            back as usize,
            session.revision,
        ))
    }

    fn scroll(&mut self, client: u64, id: u64, lines: i32) {
        let (Some(session), Some(client)) =
            (self.sessions.get(&id), self.clients.get_mut(&client))
        else {
            return;
        };
        let screen = session.vt.screen();
        if screen.alternate_screen() {
            return;
        }
        // What it had scrolled to may have been forgotten since.
        let history = screen.scrollback_len() as u64;
        let back = client.scrolled.get(&id).map_or(0, |line| session.top - line);
        let back = back
            .min(history)
            .saturating_add_signed(lines.into())
            .min(history);
        if back == 0 {
            client.scrolled.remove(&id);
        } else {
            client.scrolled.insert(id, session.top - back);
        }
        client.outbox.redraw(id);
    }

    pub fn in_use(&self) -> bool {
        !self.clients.is_empty() || !self.sessions.is_empty()
    }

    fn broadcast(&self, message: &ServerMessage, except: Option<u64>) {
        let frame: Frame = Arc::new(encode(message));
        for (id, client) in &self.clients {
            if Some(*id) != except {
                client.outbox.push(frame.clone());
            }
        }
    }

    fn reserve_ids(&mut self, client: u64) -> Range<u64> {
        let ids = self.next_session..self.next_session + IDS;
        self.next_session = ids.end;
        if let Some(client) = self.clients.get_mut(&client) {
            client.ids.extend(ids.clone());
        }
        ids
    }

    fn set_layout(&mut self, author: u64, base: u64, mut layout: Layout) {
        let Some(client) = self.clients.get(&author) else {
            return;
        };
        if base < client.foreign_revision {
            client.outbox.push(Arc::new(encode(&ServerMessage::Layout {
                revision: self.revision,
                layout: self.layout.clone(),
            })));
            return;
        }
        // Only the clients know what other machines have.
        layout.retain(|session| {
            session.server.is_some() || self.sessions.contains_key(&session.id)
        });
        if layout == self.layout {
            return;
        }
        self.revision += 1;
        self.layout = layout;
        self.touch_layout();
        for (id, client) in &mut self.clients {
            if *id != author {
                client.foreign_revision = self.revision;
            }
        }
        self.broadcast(
            &ServerMessage::Layout {
                revision: self.revision,
                layout: self.layout.clone(),
            },
            Some(author),
        );
    }

    /// Take over what still holds of a layout from before this server.
    pub fn restore_layout(&mut self, mut layout: Layout) {
        layout.retain(|session| session.server.is_some());
        self.layout = layout;
    }

    fn touch_layout(&mut self) {
        self.unsaved = true;
        self.changed.notify_one();
    }

    pub fn is_unsaved(&self) -> bool {
        self.unsaved
    }

    pub fn unsaved_layout(&mut self) -> Option<Layout> {
        std::mem::take(&mut self.unsaved).then(|| self.layout.clone())
    }

    fn session_infos(&self) -> Vec<SessionInfo> {
        self.sessions
            .iter()
            .map(|(id, session)| session.info(*id))
            .collect()
    }

    /// The caller drops what this returns after letting go of the state:
    /// closing a Windows pseudoconsole waits for its output to be read, and
    /// whoever reads it waits for the state.
    #[must_use]
    fn close(&mut self, id: u64, error: Option<String>) -> Option<Session> {
        let session = self.sessions.remove(&id);
        self.scroll_all_to_end(id);
        if session.is_some() || error.is_some() {
            // Clients take it out of their own layout the same way.
            self.layout.retain(|other| *other != SessionRef::local(id));
            self.touch_layout();
            self.broadcast(&ServerMessage::Closed { id, error }, None);
        }
        session
    }
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn stop(&self) {
        let mut state = self.lock();
        state.stopping = true;
        state.changed.notify_one();
    }

    /// Resolves once something has [changed](State::changed) since the last
    /// time it did.
    pub async fn changed(&self) {
        let changed = self.lock().changed.clone();
        changed.notified().await;
    }

    pub fn close_everything(&self) {
        let mut state = self.lock();
        for session in state.sessions.values_mut() {
            session.pty.kill();
        }
    }

    pub fn sessions(&self) -> Vec<SessionInfo> {
        self.lock().session_infos()
    }

    /// Add a client. The first thing in its outbox is everything it needs to
    /// know.
    pub fn join(&self, instance: u64, colors: TerminalColors) -> (u64, Arc<Outbox>) {
        let outbox = Arc::<Outbox>::default();
        let mut state = self.lock();
        let id = state.next_client;
        state.next_client += 1;
        state.colors = Some(colors);
        let revision = state.revision;
        state.clients.insert(
            id,
            Client {
                outbox: outbox.clone(),
                ids: BTreeSet::new(),
                watched: BTreeSet::new(),
                foreign_revision: revision,
                scrolled: BTreeMap::new(),
            },
        );
        let ids = state.reserve_ids(id);
        outbox.push(Arc::new(encode(&ServerMessage::Welcome {
            instance,
            sessions: state.session_infos(),
            revision,
            layout: state.layout.clone(),
            ids,
            notice: state.notice.clone(),
        })));
        state.changed.notify_one();
        (id, outbox)
    }

    /// Keep sending a client what is in its outbox. Ends only when that fails.
    pub async fn send_to(
        &self,
        client: u64,
        outbox: &Outbox,
        writer: &mut Writer,
    ) -> io::Result<()> {
        // What the client shows, once it has drawn all it was sent.
        let mut shown = HashMap::<u64, Screen>::new();
        loop {
            match outbox.next().await {
                Next::Send(frame) => writer.write_frame(&frame).await?,
                Next::Draw(sessions) => {
                    for id in sessions {
                        // Only looking happens under the lock, so programs
                        // don't wait while it is compared and sent.
                        let screen = self.lock().capture(client, id);
                        let Some(screen) = screen else {
                            shown.remove(&id);
                            continue;
                        };
                        if let Some(update) = screen.diff(shown.get(&id)) {
                            let frame = encode(&ServerMessage::Draw { id, update });
                            outbox.sent_drawing(frame.len());
                            writer.write_frame(&frame).await?;
                            shown.insert(id, screen);
                        }
                    }
                }
            }
        }
    }

    pub fn leave(&self, client: u64) {
        let mut state = self.lock();
        state.clients.remove(&client);
        state.changed.notify_one();
    }

    pub fn handle(&self, client: u64, message: ClientMessage) {
        let mut state = self.lock();
        let state = &mut *state;
        match message {
            ClientMessage::Hello { colors } | ClientMessage::Colors(colors) => {
                state.colors = Some(colors);
            }
            ClientMessage::Create {
                id,
                rows,
                cols,
                cwd,
                program,
                env,
            } => {
                // Only ids given to this client, and each only once.
                let reserved = state
                    .clients
                    .get_mut(&client)
                    .is_some_and(|client| {
                        client.ids.remove(&id) && client.watched.insert(id)
                    });
                if reserved {
                    self.create(state, client, id, (rows, cols), cwd, &program, env.as_deref());
                }
            }
            ClientMessage::Input { id, data } => {
                if let Some(session) = state.sessions.get(&id) {
                    session.pty.write(data);
                }
            }
            ClientMessage::Resize { id, rows, cols } => {
                let Some(session) = state.sessions.get_mut(&id) else {
                    return;
                };
                let (rows, cols) = size(rows, cols);
                if session.vt.screen().size() == (rows, cols) {
                    return;
                }
                session.vt.screen_mut().set_size(rows, cols);
                session.pty.resize(rows.get(), cols.get());
                // Lines may have been wrapped anew, so none is where it was.
                session.advance();
                state.scroll_all_to_end(id);
                state.redraw(id);
            }
            ClientMessage::Scroll { id, lines } => state.scroll(client, id, lines),
            ClientMessage::ScrollToEnd { id } => {
                if let Some(client) = state.clients.get_mut(&client)
                    && client.scrolled.remove(&id).is_some()
                {
                    client.outbox.redraw(id);
                }
            }
            ClientMessage::Copy {
                id,
                revision,
                start,
                end,
            } => {
                if let (Some(session), Some(client)) =
                    (state.sessions.get(&id), state.clients.get(&client))
                    && session.revision == revision
                {
                    let text = view::text(session.vt.screen().clone(), start, end);
                    client
                        .outbox
                        .push(Arc::new(encode(&ServerMessage::Copied { text })));
                }
            }
            ClientMessage::Watch(sessions) => {
                let Some(client) = state.clients.get_mut(&client) else {
                    return;
                };
                let watched = BTreeSet::from_iter(sessions);
                for session in watched.difference(&client.watched) {
                    client.outbox.redraw(*session);
                }
                client.watched = watched;
            }
            ClientMessage::Drawn => {
                if let Some(client) = state.clients.get(&client) {
                    client.outbox.drawn();
                }
            }
            ClientMessage::Rename { id, name } => {
                if let Some(session) = state.sessions.get_mut(&id) {
                    session.name.clone_from(&name);
                    state.broadcast(&ServerMessage::Renamed { id, name }, Some(client));
                }
            }
            ClientMessage::Kill { id } => {
                // Closed for everyone at once: a program may take its time to
                // leave after being hung up on, or not leave at all.
                if let Some(mut session) = state.close(id, None) {
                    session.pty.kill();
                    tokio::task::spawn_blocking(move || drop(session));
                }
            }
            ClientMessage::SetLayout { base, layout } => state.set_layout(client, base, layout),
            ClientMessage::ReserveIds => {
                let ids = state.reserve_ids(client);
                if let Some(client) = state.clients.get(&client) {
                    client.outbox.push(Arc::new(encode(&ServerMessage::Ids(ids))));
                }
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn create(
        &self,
        state: &mut State,
        client: u64,
        id: u64,
        (rows, cols): (u16, u16),
        cwd: Option<String>,
        program: &Program,
        env: Option<&[(String, String)]>,
    ) {
        let (rows, cols) = size(rows, cols);
        let cwd = cwd.map(PathBuf::from);
        let spec = Spec {
            rows: rows.get(),
            cols: cols.get(),
            cwd: cwd.as_deref(),
            program,
            env,
        };
        let (printing, exiting) = (self.clone(), self.clone());
        // Both wait for the state, so not before the session is in it.
        let pty = Pty::spawn(
            &spec,
            move |data| printing.output(id, data),
            move || drop(exiting.lock_and_close(id)),
        );
        let pty = match pty {
            Ok(pty) => pty,
            Err(error) => {
                _ = state.close(id, Some(format!("{error:#}")));
                return;
            }
        };
        let colors = state.colors.unwrap_or(TerminalColors::DEFAULT);
        let replies = Replies::new(pty.writer(), colors);
        let session = Session {
            vt: vt100::Parser::new_with_callbacks(rows, cols, SCROLLBACK, replies),
            pty,
            top: 0,
            revision: 0,
            title: match program {
                Program::Shell(_) => "cmd".into(),
                Program::Ssh { .. } => "ssh".into(),
            },
            name: None,
        };
        let info = session.info(id);
        state.sessions.insert(id, session);
        state.broadcast(&ServerMessage::Created(info), Some(client));
        state.redraw(id);
    }

    fn lock_and_close(&self, id: u64) -> Option<Session> {
        self.lock().close(id, None)
    }

    fn output(&self, id: u64, data: &[u8]) {
        let mut state = self.lock();
        let colors = state.colors;
        let Some(session) = state.sessions.get_mut(&id) else {
            return;
        };
        if let Some(colors) = colors {
            session.vt.callbacks_mut().colors = colors;
        }
        session.vt.process(data);
        let restarted = session.advance();
        let title = session.vt.callbacks_mut().title.take();
        let title = title.filter(|title| *title != session.title);
        if let Some(title) = &title {
            session.title.clone_from(title);
        }
        if restarted {
            state.scroll_all_to_end(id);
        }
        state.redraw(id);
        if let Some(title) = title {
            state.broadcast(&ServerMessage::Title { id, title }, None);
        }
    }
}

pub fn host_name() -> String {
    let from_env = |key| std::env::var(key).ok().filter(|name| !name.is_empty());
    from_env("HOSTNAME")
        .or_else(|| from_env("COMPUTERNAME"))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        // macOS has neither.
        .or_else(|| String::from_utf8(Command::new("hostname").output().ok()?.stdout).ok())
        .map_or_else(|| "server".into(), |name| name.trim().into())
}
