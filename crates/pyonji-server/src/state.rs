use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    num::NonZeroU16,
    ops::Range,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use pyonji_protocol::{
    ClientMessage, Layout, Program, SCROLLBACK, ServerMessage, SessionInfo, TerminalColors,
    transport::{Writer, encode},
};

use crate::{
    outbox::{Frame, Next, Outbox},
    pty::{Pty, Spec},
    replies::Replies,
    snapshot::{Tail, snapshot},
};

/// Session ids handed to a client at a time.
const IDS: u64 = 64;

struct Session {
    pty: Pty,
    vt: vt100::Parser<Replies>,
    tail: Tail,
    title: String,
    name: Option<String>,
}

struct Client {
    outbox: Arc<Outbox>,
    ids: BTreeSet<u64>,
    /// The newest revision of the layout this client didn't make itself.
    /// Changes based on an older one would undo someone else's.
    foreign_revision: u64,
}

#[derive(Default)]
pub struct State {
    clients: BTreeMap<u64, Client>,
    sessions: BTreeMap<u64, Session>,
    next_client: u64,
    next_session: u64,
    revision: u64,
    layout: Layout,
    colors: Option<TerminalColors>,
    /// Told to every client that connects.
    pub notice: Option<String>,
    stopping: bool,
}

/// The server's state, and every way it changes.
///
/// Whatever a client is told is queued while the state is locked, so all of
/// them see changes in the order they happened.
#[derive(Clone, Default)]
pub struct Shared(Arc<(Mutex<State>, Condvar)>);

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
            snapshot: snapshot(screen, self.tail.bytes()),
        }
    }
}

impl State {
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
        layout.retain(|id| self.sessions.contains_key(&id));
        if layout == self.layout {
            return;
        }
        self.revision += 1;
        self.layout = layout;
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

    /// The caller drops what this returns after letting go of the state:
    /// closing a Windows pseudoconsole waits for its output to be read, and
    /// whoever reads it waits for the state.
    #[must_use]
    fn close(&mut self, id: u64, error: Option<String>) -> Option<Session> {
        let session = self.sessions.remove(&id);
        if session.is_some() || error.is_some() {
            // Clients take it out of their own layout the same way.
            self.layout.retain(|other| other != id);
            self.broadcast(&ServerMessage::Closed { id, error }, None);
        }
        session
    }
}

impl Shared {
    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn stop(&self) {
        self.lock().stopping = true;
        self.0.1.notify_all();
    }

    /// Waits up to `timeout` for someone to stop the server.
    pub fn stopped(&self, timeout: Duration) -> bool {
        let (state, _) = self
            .0
            .1
            .wait_timeout_while(self.lock(), timeout, |state| !state.stopping)
            .unwrap_or_else(PoisonError::into_inner);
        state.stopping
    }

    pub fn close_everything(&self) {
        let mut state = self.lock();
        for session in state.sessions.values_mut() {
            session.pty.kill();
        }
    }

    /// Add a client and start sending to it, beginning with everything it
    /// needs to know.
    pub fn join(&self, colors: TerminalColors, writer: Writer) -> io::Result<u64> {
        let outbox = Arc::<Outbox>::default();
        let closer = writer.closer()?;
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
                foreign_revision: revision,
            },
        );
        let ids = state.reserve_ids(id);
        outbox.push(Arc::new(encode(&ServerMessage::Welcome {
            host: host_name(),
            sessions: state
                .sessions
                .iter()
                .map(|(id, session)| session.info(*id))
                .collect(),
            revision,
            layout: state.layout.clone(),
            ids,
            notice: state.notice.clone(),
        })));
        drop(state);

        let shared = self.clone();
        thread::spawn(move || {
            shared.send_to(&outbox, writer);
            // Wakes the thread reading from the client, which tidies up.
            closer.close();
        });
        Ok(id)
    }

    fn send_to(&self, outbox: &Outbox, mut writer: Writer) {
        loop {
            match outbox.next() {
                Next::Send(frame) => {
                    if writer.write_frame(&frame).is_err() {
                        return;
                    }
                }
                Next::Resync(sessions) => {
                    for id in sessions {
                        // Nothing may be printed between taking the snapshot
                        // and queueing it.
                        let state = self.lock();
                        let snapshot = state.sessions.get(&id).map(|session| {
                            Arc::new(encode(&ServerMessage::Resync(session.info(id))))
                        });
                        outbox.resync(id, snapshot);
                    }
                }
                Next::Closed => return,
            }
        }
    }

    pub fn leave(&self, client: u64) {
        if let Some(client) = self.lock().clients.remove(&client) {
            client.outbox.close();
        }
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
                    .is_some_and(|client| client.ids.remove(&id));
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
                let (rows, cols) = (rows.get(), cols.get());
                session.pty.resize(rows, cols);
                state.broadcast(&ServerMessage::Resized { id, rows, cols }, None);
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
                    thread::spawn(move || drop(session));
                }
            }
            ClientMessage::SetLayout { base, layout } => state.set_layout(client, base, layout),
            ClientMessage::ReserveIds => {
                let ids = state.reserve_ids(client);
                if let Some(client) = state.clients.get(&client) {
                    client.outbox.push(Arc::new(encode(&ServerMessage::Ids(ids))));
                }
            }
            ClientMessage::Ping => {
                if let Some(client) = state.clients.get(&client) {
                    client.outbox.push(Arc::new(encode(&ServerMessage::Pong)));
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
            tail: Tail::default(),
            title: match program {
                Program::Shell(_) => "cmd".into(),
                Program::Ssh { .. } => "ssh".into(),
            },
            name: None,
        };
        let info = session.info(id);
        state.sessions.insert(id, session);
        state.broadcast(&ServerMessage::Created(info), Some(client));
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
        session.tail.advance(data);
        let title = session.vt.callbacks_mut().title.take();
        let title = title.filter(|title| *title != session.title);
        if let Some(title) = &title {
            session.title.clone_from(title);
        }
        let frame: Frame = Arc::new(encode(&ServerMessage::Output {
            id,
            data: data.to_vec(),
        }));
        for client in state.clients.values() {
            client.outbox.push_output(id, frame.clone());
        }
        if let Some(title) = title {
            state.broadcast(&ServerMessage::Title { id, title }, None);
        }
    }
}

fn host_name() -> String {
    let from_env = |key| std::env::var(key).ok().filter(|name| !name.is_empty());
    from_env("HOSTNAME")
        .or_else(|| from_env("COMPUTERNAME"))
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map_or_else(|| "server".into(), |name| name.trim().into())
}
