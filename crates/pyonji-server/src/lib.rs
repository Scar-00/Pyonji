//! Keeps sessions running whether or not an app is showing them, and lets
//! any number of apps connect, from this machine or another.

mod outbox;
mod pty;
mod replies;
mod snapshot;
mod state;

use std::{
    fs::File,
    io,
    net::{Ipv4Addr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, bail};
use pyonji_protocol::{
    ClientMessage, DEFAULT_PORT, Key, StateDir,
    endpoint::Running,
    transport::{self, Opening, Reader, Writer},
};
use state::Shared;

/// How long a server nobody needs stays around.
const IDLE_LIMIT: Duration = Duration::from_secs(15);
/// Connections that may be proving they hold the key at any one time.
const MAX_UNPROVEN: usize = 32;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// Where to accept clients from other machines, if at all.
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
    let key = state_dir.key()?;
    let shared = Shared::default();

    let remote = options.listen.as_deref().map(|address| {
        let address = with_default_port(address);
        TcpListener::bind(&address).with_context(|| format!("can't listen on {address}"))
    });
    let remote = match remote.transpose() {
        Ok(remote) => remote,
        Err(error) if options.automatic => {
            eprintln!("{error:#}");
            shared.lock().notice = Some(format!("Other machines can't connect: {error:#}"));
            None
        }
        Err(error) => return Err(error),
    };
    let stays = !options.automatic || remote.is_some();
    if let Some(remote) = remote {
        eprintln!("listening on {}", remote.local_addr()?);
        let (shared, key) = (shared.clone(), key.clone());
        thread::spawn(move || serve(&remote, &shared, &key));
    }

    let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    state_dir.set_running(Running {
        port: local.local_addr()?.port(),
        pid: std::process::id(),
    })?;
    thread::spawn({
        let shared = shared.clone();
        move || serve(&local, &shared, &key)
    });

    let mut needed = Instant::now();
    while !shared.stopped(Duration::from_secs(1)) {
        if stays || shared.lock().in_use() {
            needed = Instant::now();
        } else if needed.elapsed() > IDLE_LIMIT {
            break;
        }
    }
    state_dir.clear_running();
    shared.close_everything();
    Ok(())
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
pub fn connect_local(state_dir: &StateDir) -> io::Result<TcpStream> {
    let running = state_dir
        .running()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no server is running"))?;
    TcpStream::connect_timeout(
        &(Ipv4Addr::LOCALHOST, running.port).into(),
        Duration::from_secs(2),
    )
}

/// Start `exe`, which must run a server when told `--server`, in the
/// background. It outlives the process that started it.
pub fn spawn(exe: PathBuf, state: &StateDir, listen: Option<&str>) -> Result<Child> {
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
        .stdout(Stdio::null())
        .stderr(File::create(state.log_path())?);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    Ok(command.spawn()?)
}

/// Stop this machine's server, whatever version it is. Closes its sessions.
pub fn stop(state_dir: &StateDir) -> Result<()> {
    transport::stop(connect_local(state_dir)?, &state_dir.key()?)?;
    Ok(())
}

fn serve(listener: &TcpListener, shared: &Shared, key: &Key) {
    let unproven = Arc::new(AtomicUsize::new(0));
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(error) => {
                eprintln!("failed to accept a connection: {error}");
                thread::sleep(Duration::from_millis(200));
                continue;
            }
        };
        // Strangers can't tie up more than a few threads.
        if unproven.fetch_add(1, Ordering::Relaxed) >= MAX_UNPROVEN {
            unproven.fetch_sub(1, Ordering::Relaxed);
            continue;
        }
        let (shared, key, unproven) = (shared.clone(), key.clone(), unproven.clone());
        thread::spawn(move || {
            let peer = stream.peer_addr();
            let opening = transport::accept(stream, &key);
            unproven.fetch_sub(1, Ordering::Relaxed);
            match opening {
                Ok(Opening::Connect(reader, writer)) => {
                    if let Err(error) = attend(&shared, reader, writer) {
                        eprintln!("lost client {peer:?}: {error}");
                    }
                }
                Ok(Opening::Stop) => shared.stop(),
                Err(error) => eprintln!("turned away {peer:?}: {error}"),
            }
        });
    }
}

/// Serve one client until it leaves.
fn attend(shared: &Shared, mut reader: Reader, writer: Writer) -> io::Result<()> {
    let ClientMessage::Hello { colors } = reader.read()? else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the client did not say hello",
        ));
    };
    let client = shared.join(colors, writer)?;
    let result = loop {
        match reader.read::<ClientMessage>() {
            Ok(message) => shared.handle(client, message),
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break Ok(()),
            Err(error) => break Err(error),
        }
    };
    shared.leave(client);
    result
}

#[cfg(test)]
mod tests {
    use super::with_default_port;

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
}
