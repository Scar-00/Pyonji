//! Keeps sessions running whether or not an app is showing them, and lets
//! any number of apps connect, from this machine or another.

mod outbox;
mod pty;
mod replies;
pub mod view;
mod state;

use std::{
    fs::File,
    hash::{BuildHasher as _, RandomState},
    io::{self, Write as _},
    net::{IpAddr, Ipv4Addr},
    num::NonZero,
    path::PathBuf,
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use pyonji_protocol::{
    ClientMessage, DEFAULT_PORT, StateDir,
    endpoint::Running,
    transport::{self, Identity, Opening, Reader, Writer},
};
use state::Shared;
use tokio::{
    net::{TcpListener, TcpStream},
    runtime,
    sync::Semaphore,
    time::{Instant, sleep, sleep_until, timeout},
};

/// How long a server nobody needs stays around.
const IDLE_LIMIT: Duration = Duration::from_secs(15);
/// How long the layout may be ahead of what is written down, so that dragging
/// a divider doesn't write a file for every step.
const SAVE_DELAY: Duration = Duration::from_secs(1);
/// Connections that may be yet to say what they want at any one time.
const MAX_OPENING: usize = 32;
/// How long a client gets to say hello.
const HELLO_LIMIT: Duration = Duration::from_secs(5);
/// Enough that one busy session doesn't hold up the others.
const MAX_WORKERS: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Where to accept clients from other machines, if at all. Only ones on
    /// the local network or Tailscale are.
    pub listen: Option<String>,
    /// Started by an app rather than a person: exit once there are neither
    /// sessions nor clients, and carry on if `listen` can't be had.
    pub automatic: bool,
}

/// Run until stopped. With `automatic`, returns at once if there already is
/// a server.
pub fn run(state_dir: &StateDir, options: &Options) -> Result<()> {
    let Some(_lock) = state_dir.lock()? else {
        if options.automatic {
            return Ok(());
        }
        bail!(
            "a server is already running for {}; `pyonji-server stop` ends it",
            state_dir.path().display()
        );
    };
    #[cfg(unix)]
    if options.automatic {
        // Leave the terminal the app may have been started from, or closing
        // that would take the server and its sessions with it.
        // SAFETY: takes no arguments and only affects this process. It fails
        // when there is nothing to leave.
        unsafe { libc::setsid() };
    }
    let workers = thread::available_parallelism().map_or(1, NonZero::get);
    let runtime = runtime::Builder::new_multi_thread()
        .worker_threads(workers.min(MAX_WORKERS))
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(state_dir, options));
    // Not waiting for a pseudoconsole that takes its time to close.
    runtime.shutdown_background();
    result
}

async fn serve(state_dir: &StateDir, options: &Options) -> Result<()> {
    let shared = Shared::default();
    // The sessions on other machines may well have outlived the last server.
    if let Some(layout) = state_dir.saved_layout() {
        shared.lock().restore_layout(layout);
    }
    let identity = Arc::new(Identity {
        // Differs with each hasher, which is random enough to tell servers apart.
        id: RandomState::new().hash_one(std::process::id()),
        host: state::host_name(),
    });

    let remote = match &options.listen {
        None => None,
        Some(address) => {
            let address = with_default_port(address);
            let bound = TcpListener::bind(&address).await;
            match bound.with_context(|| format!("can't listen on {address}")) {
                Ok(remote) => Some(remote),
                Err(error) if options.automatic => {
                    eprintln!("{error:#}");
                    let notice = format!("Other machines can't connect: {error:#}");
                    shared.lock().notice = Some(notice);
                    None
                }
                Err(error) => return Err(error),
            }
        }
    };
    let stays = !options.automatic || remote.is_some();
    if let Some(remote) = remote {
        eprintln!("listening on {}", remote.local_addr()?);
        tokio::spawn(accept(remote, shared.clone(), identity.clone(), false));
    }

    let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    state_dir.set_running(Running {
        port: local.local_addr()?.port(),
        pid: std::process::id(),
    })?;
    tokio::spawn(accept(local, shared.clone(), identity, true));
    if options.automatic {
        // For the app that started this, which may be gone already.
        _ = writeln!(io::stdout(), "ready");
    }

    look_after(state_dir, &shared, stays).await;
    save_layout(state_dir, &shared);
    state_dir.clear_running();
    shared.close_everything();
    Ok(())
}

/// Until the server is stopped or, unless it `stays`, no longer needed.
async fn look_after(state_dir: &StateDir, shared: &Shared, stays: bool) {
    let mut save_at = None;
    let mut leave_at = None;
    loop {
        {
            let state = shared.lock();
            if state.stopping {
                return;
            }
            if state.is_unsaved() {
                save_at.get_or_insert_with(|| Instant::now() + SAVE_DELAY);
            }
            if stays || state.in_use() {
                leave_at = None;
            } else {
                leave_at.get_or_insert_with(|| Instant::now() + IDLE_LIMIT);
            }
        }
        tokio::select! {
            () = shared.changed() => {}
            () = until(save_at) => {
                save_layout(state_dir, shared);
                save_at = None;
            }
            () = until(leave_at) => return,
        }
    }
}

/// Never, if there is no such time.
async fn until(time: Option<Instant>) {
    match time {
        Some(time) => sleep_until(time).await,
        None => std::future::pending().await,
    }
}

fn save_layout(state_dir: &StateDir, shared: &Shared) {
    let layout = shared.lock().unsaved_layout();
    if let Some(layout) = layout
        && let Err(error) = state_dir.save_layout(&layout)
    {
        eprintln!("{error:#}");
    }
}

pub fn with_default_port(address: &str) -> String {
    let has_port = address
        .rsplit_once(':')
        .is_some_and(|(host, port)| {
            port.parse::<u16>().is_ok() && (!host.contains(':') || host.ends_with(']'))
        });
    if has_port {
        address.into()
    } else if address.contains(':') && !address.starts_with('[') {
        format!("[{address}]:{DEFAULT_PORT}")
    } else {
        format!("{address}:{DEFAULT_PORT}")
    }
}

/// Connect to this machine's running server, if there is one.
pub async fn connect_local(state_dir: &StateDir) -> io::Result<TcpStream> {
    let running = state_dir
        .running()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no server is running"))?;
    let connecting = TcpStream::connect((Ipv4Addr::LOCALHOST, running.port));
    timeout(Duration::from_secs(2), connecting).await?
}

/// How to start `exe`, which must run a server when told `--server`, in the
/// background. It outlives the process that starts it, and writes a line once
/// it can be connected to, or none if another server is there already.
pub fn command(exe: PathBuf, state: &StateDir, listen: Option<&str>) -> Result<Command> {
    let mut command = Command::new(exe);
    command.arg("--server");
    if let Some(listen) = listen {
        command.args(["--listen", listen]);
    }
    // Not to keep the directory the app happened to start in busy.
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    command
        .env("PYONJI_STATE_DIR", std::path::absolute(state.path())?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(File::create(state.log_path())?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    Ok(command)
}

/// Stop this machine's server, whatever version it is. Closes its sessions.
pub fn stop(state_dir: &StateDir) -> Result<()> {
    let runtime = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(async { transport::stop(connect_local(state_dir).await?).await })?;
    Ok(())
}

/// Whether `address` is on this machine, its local network or Tailscale. All
/// that keeps a server from strangers, should its port be open to the internet.
fn is_near(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(ip) => {
            // Tailscale hands out 100.64.0.0/10.
            let tailscale = matches!(ip.octets(), [100, 64..=127, ..]);
            ip.is_loopback() || ip.is_private() || ip.is_link_local() || tailscale
        }
        // Tailscale's are unique local addresses.
        IpAddr::V6(ip) => {
            ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local()
        }
    }
}

async fn accept(listener: TcpListener, shared: Shared, identity: Arc<Identity>, local: bool) {
    let opening = Arc::new(Semaphore::new(MAX_OPENING));
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                eprintln!("failed to accept a connection: {error}");
                // Likely out of descriptors, and that not over at once.
                sleep(Duration::from_millis(200)).await;
                continue;
            }
        };
        if !is_near(peer.ip()) {
            eprintln!("turned away {peer}: not on the local network or Tailscale");
            continue;
        }
        // Strangers can't have more than a few connections open.
        let Ok(permit) = opening.clone().try_acquire_owned() else {
            continue;
        };
        let (shared, identity) = (shared.clone(), identity.clone());
        tokio::spawn(async move {
            let opened =
                transport::accept(stream, &identity, || shared.sessions(), local).await;
            drop(permit);
            match opened {
                Ok(Opening::Connect(reader, writer)) => {
                    if let Err(error) = attend(&shared, identity.id, reader, writer).await {
                        eprintln!("lost client {peer}: {error}");
                    }
                }
                Ok(Opening::Probe) => {}
                Ok(Opening::Stop) => shared.stop(),
                Err(error) => eprintln!("turned away {peer}: {error}"),
            }
        });
    }
}

/// Serve one client until it leaves.
async fn attend(
    shared: &Shared,
    instance: u64,
    mut reader: Reader,
    mut writer: Writer,
) -> io::Result<()> {
    let ClientMessage::Hello { colors } = timeout(HELLO_LIMIT, reader.read()).await?? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the client did not say hello",
        ));
    };
    let (client, outbox) = shared.join(instance, colors);
    let receive = async {
        loop {
            match reader.read().await {
                Ok(message) => shared.handle(client, message),
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(error) => return Err(error),
            }
        }
    };
    // The connection is over as soon as either way of it is.
    let result = tokio::select! {
        result = receive => result,
        result = shared.send_to(client, &outbox, &mut writer) => result,
    };
    shared.leave(client);
    result
}

#[cfg(test)]
mod tests {
    use super::{is_near, with_default_port};

    #[test]
    fn addresses_get_a_port_only_when_they_lack_one() {
        for (given, expected) in [
            ("pi", "pi:7717"),
            ("pi:80", "pi:80"),
            ("0.0.0.0", "0.0.0.0:7717"),
            ("fe80::1", "[fe80::1]:7717"),
            ("[::]", "[::]:7717"),
            ("[::1]:80", "[::1]:80"),
        ] {
            assert_eq!(with_default_port(given), expected);
        }
    }

    #[test]
    fn only_near_addresses_are_served() {
        for near in [
            "127.0.0.1",
            "192.168.178.22",
            "10.1.2.3",
            "172.16.0.1",
            "100.82.24.95",
            "::1",
            "fe80::1",
            "fd7a:115c:a1e0::1",
            "::ffff:192.168.1.2",
        ] {
            assert!(is_near(near.parse().unwrap()), "{near}");
        }
        for far in ["8.8.8.8", "100.128.0.1", "172.32.0.1", "2001:db8::1", "::ffff:8.8.8.8"] {
            assert!(!is_near(far.parse().unwrap()), "{far}");
        }
    }
}
