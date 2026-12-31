//! The app's end of a connection to a server.

use std::{io, time::Duration};

use anyhow::{Context as _, Result, bail};
use pyonji_protocol::{
    ClientMessage, ServerMessage, StateDir,
    endpoint::with_default_port,
    transport::{self, Reader, Writer},
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::AsyncReadExt as _,
    process::Command,
    runtime::Handle,
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    task::AbortHandle,
    time::{Instant, sleep, timeout},
};

use crate::{config, profiling::Stamp};

/// Messages read but not yet handled. Once full the server is left waiting.
const MAX_PENDING: usize = 256;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a server started for this app gets to answer.
const START_TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Server {
    pub name: String,
    /// A host or IP address, with a port unless it is the default one.
    pub address: String,
}

impl Server {
    /// Both the name and the address of this machine's own server. Where that
    /// listens is found out each time it is connected to.
    pub const LOCAL: &str = "local";

    /// A server known only by where it is.
    pub fn at(address: &str) -> Self {
        Self {
            name: address.into(),
            address: address.into(),
        }
    }

    pub fn is_local(&self) -> bool {
        self.address == Self::LOCAL
    }

    pub fn full_address(&self) -> String {
        with_default_port(&self.address)
    }

    async fn dial(&self) -> Result<(Reader, Writer)> {
        let address = if self.is_local() {
            local_address().await?
        } else {
            self.full_address()
        };
        let connected = transport::reach(&address, CONNECT_TIMEOUT, transport::connect).await;
        connected.map_err(|error| {
            let hint = match error.kind() {
                io::ErrorKind::Unsupported if self.is_local() => {
                    ". `pyonji --stop-server` ends the old one and its sessions"
                }
                io::ErrorKind::ConnectionRefused => ". Is `pyonji-server` running there?",
                _ => "",
            };
            anyhow::anyhow!("can't connect to {}: {error}{hint}", self.name)
        })
    }
}

/// Where this machine's server is, once there is one.
async fn local_address() -> Result<String> {
    let state = StateDir::open()?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        if let Some(running) = state.running() {
            return Ok(running.address().to_string());
        }
        if Instant::now() > deadline {
            let log = state.log_path();
            bail!("the server did not start; see {}", log.display());
        }
        start_server(&state)
            .await
            .context("failed to start the server")?;
        if state.running().is_none() {
            // Another one is just starting, or about to be gone.
            sleep(Duration::from_millis(50)).await;
        }
    }
}

/// Start this same program as a server that outlives it, and wait until it can
/// be connected to.
async fn start_server(state: &StateDir) -> Result<()> {
    let mut exe = std::env::current_exe()?;
    // Linux says so when an update has replaced the file since.
    if let Some(path) = exe.to_str().and_then(|path| path.strip_suffix(" (deleted)")) {
        exe = path.into();
    }
    let config = config::util::config_path().context("failed to get config path")?;
    // Once dropped it goes on running, and is still collected when it ends.
    let mut child = Command::from(pyonji_server::command(&exe, state, &config)?).spawn()?;
    if let Some(mut stdout) = child.stdout.take() {
        // It says something when it is up, and closes this if it won't be.
        _ = timeout(START_TIMEOUT, stdout.read_u8()).await;
    }
    Ok(())
}

pub enum Update {
    Message(ServerMessage, Stamp),
    /// There is no connection, for this reason. It is tried again and again.
    Down(String),
}

/// Where messages for the server go. While there is no connection they go
/// nowhere: input meant for a screen that has since moved on is better lost
/// than delivered late.
pub type Outgoing = UnboundedSender<ClientMessage>;

/// Stays connected to a server, reconnecting as needed, until dropped.
pub struct Connection {
    pub outgoing: Outgoing,
    task: AbortHandle,
}

impl Connection {
    pub fn open(server: Server, runtime: &Handle) -> (Self, async_channel::Receiver<Update>) {
        let (updates_tx, updates) = async_channel::bounded(MAX_PENDING);
        let (outgoing, messages) = unbounded_channel();
        let task = runtime.spawn(async move {
            // Fails once nobody wants the updates any more.
            _ = stay_connected(&server, messages, &updates_tx).await;
        });
        let task = task.abort_handle();
        (Self { outgoing, task }, updates)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn stay_connected(
    server: &Server,
    mut messages: UnboundedReceiver<ClientMessage>,
    updates: &async_channel::Sender<Update>,
) -> Result<(), async_channel::SendError<Update>> {
    const FIRST_DELAY: Duration = Duration::from_millis(250);
    const LAST_DELAY: Duration = Duration::from_secs(5);
    let mut delay = FIRST_DELAY;
    loop {
        let reason = match server.dial().await {
            Ok((mut reader, mut writer)) => {
                delay = FIRST_DELAY;
                // Meant for the connection before this one.
                while messages.try_recv().is_ok() {}
                let error = tokio::select! {
                    error = receive(&mut reader, updates) => error?,
                    error = send(&mut writer, &mut messages) => error,
                };
                match error.kind() {
                    io::ErrorKind::UnexpectedEof => "the server went away".into(),
                    io::ErrorKind::TimedOut => "the server stopped answering".into(),
                    _ => error.to_string(),
                }
            }
            Err(error) => format!("{error:#}"),
        };
        updates.send(Update::Down(reason)).await?;
        sleep(delay).await;
        delay = (delay * 2).min(LAST_DELAY);
    }
}

/// Until the connection breaks, which is what the error returned says.
async fn receive(
    reader: &mut Reader,
    updates: &async_channel::Sender<Update>,
) -> Result<io::Error, async_channel::SendError<Update>> {
    loop {
        match reader.read::<ServerMessage>().await {
            Ok(message) => updates.send(Update::Message(message, Stamp::now())).await?,
            Err(error) => return Ok(error),
        }
    }
}

async fn send(writer: &mut Writer, messages: &mut UnboundedReceiver<ClientMessage>) -> io::Error {
    while let Some(message) = messages.recv().await {
        if let Err(error) = writer.write(&message).await {
            return error;
        }
    }
    // Everyone who could send something is gone, but not the window.
    std::future::pending().await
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
