//! The app's end of a connection to a server, on this machine or another.

use std::{
    io,
    net::{TcpStream, ToSocketAddrs as _},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use pyonji_protocol::{
    ClientMessage, ServerMessage, StateDir, TerminalColors,
    transport::{self, Closer, PING_INTERVAL, Reader, Writer},
};

use crate::profiling::Stamp;

/// Messages read but not yet handled. Once full the server is left waiting.
const MAX_PENDING: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a server started for this app gets to answer.
const START_TIMEOUT: Duration = Duration::from_secs(8);

/// A server on another machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteServer {
    pub name: String,
    /// A host or IP address, with a port unless it is the default one.
    pub address: String,
}

impl RemoteServer {
    /// A server known only by where it is.
    pub fn at(address: &str) -> Self {
        Self {
            name: address.into(),
            address: address.into(),
        }
    }

    pub fn full_address(&self) -> String {
        pyonji_server::with_default_port(&self.address)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// This machine's server, started if there is none, letting in other
    /// machines at `listen`.
    Local { listen: Option<String> },
    Remote(RemoteServer),
}

impl Target {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    pub fn name(&self) -> &str {
        match self {
            Self::Local { .. } => "local",
            Self::Remote(server) => &server.name,
        }
    }

    fn dial(&self) -> Result<(Reader, Writer)> {
        match self {
            Self::Local { listen } => dial_local(listen.as_deref()),
            Self::Remote(server) => dial_remote(server)
                .with_context(|| format!("can't connect to {}", server.name)),
        }
    }
}

fn dial_remote(server: &RemoteServer) -> Result<(Reader, Writer)> {
    let address = server.full_address();
    let mut failure = None;
    let mut refusal = None;
    for candidate in address
        .to_socket_addrs()
        .with_context(|| format!("can't find {address}"))?
    {
        match TcpStream::connect_timeout(&candidate, CONNECT_TIMEOUT) {
            Ok(stream) => match transport::connect(stream) {
                Ok(connection) => return Ok(connection),
                Err(error) => refusal = Some(error),
            },
            Err(error) => failure = Some(error),
        }
    }
    if let Some(error) = refusal {
        return Err(anyhow!(error).context(format!("no connection with {address}")));
    }
    let reason = failure.map_or_else(|| "it has no address".into(), |error| error.to_string());
    bail!(
        "nothing answers at {address} ({reason}). \
         Is `pyonji-server` running there?"
    )
}

fn dial_local(listen: Option<&str>) -> Result<(Reader, Writer)> {
    let state = StateDir::open()?;
    let deadline = Instant::now() + START_TIMEOUT;
    let mut started = false;
    loop {
        let error = match pyonji_server::connect_local(&state).and_then(transport::connect) {
            Ok(connection) => return Ok(connection),
            Err(error) if error.kind() == io::ErrorKind::Unsupported => {
                return Err(anyhow!(error).context(
                    "a server from another release is still running. \
                     `pyonji --stop-server` ends it and its sessions",
                ));
            }
            // Anything else may be a stranger on a port that a server which is
            // long gone used to have.
            Err(error) => error,
        };
        if !started {
            start_server(&state, listen).context("failed to start the server")?;
            started = true;
        }
        if Instant::now() > deadline {
            // Servers from before the current opening don't even say no.
            if let (Ok(None), Some(running)) = (state.lock(), state.running()) {
                bail!(
                    "a server that does not understand this Pyonji is still running, likely \
                     from another release. Ending process {} ends it and its sessions",
                    running.pid
                );
            }
            return Err(anyhow!(error).context(format!(
                "the server did not start; see {}",
                state.log_path().display()
            )));
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// Start this same program as a server that outlives it.
fn start_server(state: &StateDir, listen: Option<&str>) -> Result<()> {
    let mut exe = std::env::current_exe()?;
    // Linux says so when an update has replaced the file since.
    if let Some(path) = exe.to_str().and_then(|path| path.strip_suffix(" (deleted)")) {
        exe = path.into();
    }
    let mut child = pyonji_server::spawn(exe, state, listen)?;
    // Only so it leaves no zombie should it end first.
    thread::spawn(move || child.wait());
    Ok(())
}

pub enum Update {
    Message(ServerMessage, Stamp),
    /// The connection broke; it is being made again.
    Lost(String),
    /// There never was a connection, and nothing more will come.
    Failed(anyhow::Error),
}

/// Where messages for the server go. While there is no connection they go
/// nowhere: input meant for a screen that has since moved on is better lost
/// than delivered late.
pub type Outgoing = Sender<ClientMessage>;

/// Stays connected, reconnecting as needed, until dropped.
pub struct Connection {
    pub target: Target,
    pub outgoing: Outgoing,
    link: Arc<Link>,
}

#[derive(Default)]
struct Link {
    writer: Mutex<Option<Writer>>,
    closer: Mutex<Option<Closer>>,
    dropped: AtomicBool,
}

impl Link {
    fn set(&self, writer: Option<Writer>) {
        let closer = writer.as_ref().and_then(|writer| writer.closer().ok());
        *self.closer.lock().unwrap_or_else(PoisonError::into_inner) = closer;
        *self.writer.lock().unwrap_or_else(PoisonError::into_inner) = writer;
        // Dropped while connecting: nobody is left to close it.
        if self.dropped() {
            self.close();
        }
    }

    fn close(&self) {
        let closer = self.closer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(closer) = &*closer {
            closer.close();
        }
    }

    fn dropped(&self) -> bool {
        self.dropped.load(Ordering::SeqCst)
    }

    fn send(&self, message: &ClientMessage) {
        let mut writer = self.writer.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(open) = &mut *writer
            && open.write(message).is_err()
        {
            *writer = None;
            drop(writer);
            // The reading side notices and reconnects.
            self.close();
        }
    }
}

impl Connection {
    pub fn open(
        target: Target,
        colors: TerminalColors,
    ) -> (Self, async_channel::Receiver<Update>) {
        let (updates_tx, updates) = async_channel::bounded(MAX_PENDING);
        let (outgoing, messages) = crossbeam_channel::unbounded();
        let link = Arc::<Link>::default();
        thread::spawn({
            let link = link.clone();
            move || write_loop(&link, &messages)
        });
        thread::spawn({
            let (target, link) = (target.clone(), link.clone());
            move || read_loop(&target, colors, &link, &updates_tx)
        });
        let connection = Self {
            target,
            outgoing,
            link,
        };
        (connection, updates)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.link.dropped.store(true, Ordering::SeqCst);
        self.link.close();
    }
}

fn write_loop(link: &Link, messages: &Receiver<ClientMessage>) {
    while !link.dropped() {
        match messages.recv_timeout(PING_INTERVAL) {
            Ok(message) => link.send(&message),
            Err(RecvTimeoutError::Timeout) => link.send(&ClientMessage::Ping),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn read_loop(
    target: &Target,
    colors: TerminalColors,
    link: &Link,
    updates: &async_channel::Sender<Update>,
) {
    const FIRST_DELAY: Duration = Duration::from_millis(250);
    const LAST_DELAY: Duration = Duration::from_secs(5);
    let mut connected = false;
    let mut delay = FIRST_DELAY;
    while !link.dropped() {
        let dialed = target.dial().and_then(|(reader, mut writer)| {
            writer.write(&ClientMessage::Hello { colors })?;
            Ok((reader, writer))
        });
        match dialed {
            Ok((mut reader, writer)) => {
                link.set(Some(writer));
                connected = true;
                delay = FIRST_DELAY;
                let error = loop {
                    match reader.read::<ServerMessage>() {
                        Ok(message) => {
                            let update = Update::Message(message, Stamp::now());
                            if updates.send_blocking(update).is_err() {
                                return;
                            }
                        }
                        Err(error) => break error,
                    }
                };
                link.set(None);
                let reason = match error.kind() {
                    io::ErrorKind::UnexpectedEof => "the server went away".into(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                        "the server stopped answering".into()
                    }
                    _ => error.to_string(),
                };
                if link.dropped() || updates.send_blocking(Update::Lost(reason)).is_err() {
                    return;
                }
            }
            Err(error) if !connected => {
                _ = updates.send_blocking(Update::Failed(error));
                return;
            }
            Err(_) => {}
        }
        let until = Instant::now() + delay;
        while Instant::now() < until && !link.dropped() {
            thread::sleep(Duration::from_millis(50));
        }
        delay = (delay * 2).min(LAST_DELAY);
    }
}

/// Input for one session, as the bytes a terminal sends for it.
pub struct SessionInput {
    id: u64,
    outgoing: Outgoing,
    /// The size of the pane the session is shown in, and the size it is.
    /// They differ while another client has it at another size.
    wanted: (u16, u16),
    size: (u16, u16),
    /// When the oldest input not yet followed by output was sent, for the
    /// profiler's input-to-echo latency. Zero-sized without `profiling`.
    input_stamp: Option<Stamp>,
}

impl SessionInput {
    pub fn new(id: u64, outgoing: Outgoing, size: (u16, u16)) -> Self {
        Self {
            id,
            outgoing,
            wanted: size,
            size,
            input_stamp: None,
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn send(&self, message: ClientMessage) {
        _ = self.outgoing.send(message);
    }

    /// Note the room there is for the session without taking it over from
    /// a client that has it at another size.
    pub fn want(&mut self, rows: u16, cols: u16) {
        self.wanted = (rows, cols);
    }

    /// Bring the session to the wanted size. What is shown changes size only
    /// once the server sends it so.
    pub fn claim(&self) {
        if self.wanted != self.size {
            let (rows, cols) = self.wanted;
            self.send(ClientMessage::Resize {
                id: self.id,
                rows,
                cols,
            });
        }
    }

    pub fn resized(&mut self, rows: u16, cols: u16) {
        self.size = (rows, cols);
    }

    pub fn add_bytes(&mut self, buf: impl AsRef<[u8]>) {
        self.input_stamp.get_or_insert_with(Stamp::now);
        // Whoever types has the session at their size.
        self.claim();
        self.send(ClientMessage::Input {
            id: self.id,
            data: buf.as_ref().to_vec(),
        });
    }

    /// The stamp of the oldest input still waiting for output, cleared.
    pub fn take_input_stamp(&mut self) -> Option<Stamp> {
        self.input_stamp.take()
    }

    pub fn add_csi_key(&mut self, csi_param: Option<u8>, byte: u8) {
        if let Some(m) = csi_param {
            self.add_bytes(format!("\x1b[1;{}{}", m, byte as char).as_bytes());
        } else {
            self.add_bytes([0x1b, b'[', byte]);
        }
    }

    pub fn add_csi_tilde(&mut self, csi_param: Option<u8>, byte: u8) {
        if let Some(m) = csi_param {
            self.add_bytes(format!("\x1b[{byte};{m}~").as_bytes());
        } else {
            self.add_bytes(format!("\x1b[{byte}~").as_bytes());
        }
    }

    pub fn add_cursor_key(&mut self, csi_param: Option<u8>, byte: u8, app_cursor: bool) {
        if app_cursor && csi_param.is_none() {
            self.add_bytes([0x1b, b'O', byte]);
        } else {
            self.add_csi_key(csi_param, byte);
        }
    }
}
