//! Keeps sessions running whether or not an app is showing them, and lets
//! any number of apps connect, from this machine or another.

mod listen;
mod outbox;
mod pty;
mod replies;
mod settings;
mod state;
pub mod view;

use std::{
    fs::File,
    hash::{BuildHasher as _, RandomState},
    io::{self, Write as _},
    num::NonZero,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use pyonji_protocol::{
    StateDir,
    endpoint::Running,
    transport::{self, Identity},
};
use settings::Config;
use state::Shared;
use tokio::{runtime, time::sleep};

/// How long a server nobody needs stays around.
const IDLE_LIMIT: Duration = Duration::from_secs(15);
/// Enough that one busy session doesn't hold up the others.
const MAX_WORKERS: usize = 4;

#[derive(Clone, Debug, Default)]
pub struct Options {
    /// The config file, if not where an installed app keeps it.
    pub config: Option<PathBuf>,
    /// Where to accept clients, rather than where the config says. Only ones
    /// on the local network or Tailscale are.
    pub listen: Option<String>,
    /// Started by an app rather than a person: exit once there are neither
    /// sessions nor clients, unless other machines may come to need it.
    pub automatic: bool,
}

/// Run until stopped. With `automatic`, returns at once if there already is
/// a server.
pub fn run(state_dir: &StateDir, options: &Options) -> Result<()> {
    let Some(_lock) = lock(state_dir)? else {
        if options.automatic {
            return Ok(());
        }
        bail!(
            "a server is already running for {}; `pyonji-server stop` ends it",
            state_dir.path().display()
        );
    };
    // Of one that crashed.
    state_dir.clear_running();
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

/// An app holds the lock for a moment to see whether there is a server, which
/// is not to be taken for one.
fn lock(state_dir: &StateDir) -> Result<Option<File>> {
    for _ in 0..5 {
        if let Some(lock) = state_dir.lock()? {
            return Ok(Some(lock));
        }
        thread::sleep(Duration::from_millis(5));
    }
    Ok(None)
}

async fn serve(state_dir: &StateDir, options: &Options) -> Result<()> {
    let shared = Shared::default();
    let config = Config::new(options.config.clone());
    let identity = Arc::new(Identity {
        // Differs with each hasher, which is random enough to tell servers apart.
        id: RandomState::new().hash_one(std::process::id()),
        host: state::host_name(),
    });

    let configured = config.settings().await.listen;
    // A person who starts one means it for other machines.
    let everywhere = (!options.automatic).then(|| "0.0.0.0".to_owned());
    let address = options.listen.clone().or(configured).or(everywhere);
    let listener = match listen::bind(address.as_deref()).await {
        Err(error) if options.automatic => {
            eprintln!("{error:#}");
            shared.lock().notice = Some(format!("Other machines can't connect: {error:#}"));
            listen::bind(None).await?
        }
        listener => listener?,
    };
    let address = listener.local_addr()?;
    eprintln!("listening on {address}");
    let own = listen::own_address(address);
    state_dir.set_running(Running {
        ip: own.ip(),
        port: own.port(),
        pid: std::process::id(),
    })?;
    tokio::spawn(listen::accept(listener, shared.clone(), identity, config));
    if options.automatic {
        // For the app that started this, which may be gone already.
        _ = writeln!(io::stdout(), "ready");
    }

    let stays = !options.automatic || !address.ip().is_loopback();
    until_done(&shared, stays).await;
    state_dir.clear_running();
    shared.close_everything();
    Ok(())
}

/// Until the server is stopped or, unless it `stays`, no longer needed.
async fn until_done(shared: &Shared, stays: bool) {
    loop {
        let idle = {
            let state = shared.lock();
            if state.stopping {
                return;
            }
            !stays && !state.in_use()
        };
        tokio::select! {
            () = shared.changed() => {}
            () = sleep(IDLE_LIMIT), if idle => return,
        }
    }
}

/// How to start `exe`, which must run a server when told `--server`, in the
/// background. It outlives the process that starts it, and writes a line once
/// it can be connected to, or none if another server is there already.
pub fn command(exe: &Path, state: &StateDir, config: &Path) -> Result<Command> {
    let mut command = Command::new(exe);
    command
        .arg("--server")
        .arg("--config")
        .arg(std::path::absolute(config)?)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(File::create(state.log_path())?);
    // Not to keep the directory the app happened to start in busy.
    if let Some(home) = dirs::home_dir() {
        command.current_dir(home);
    }
    if std::env::var_os(StateDir::VARIABLE).is_some() {
        // It may be relative to that directory.
        command.env(StateDir::VARIABLE, std::path::absolute(state.path())?);
    }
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
    let running = state_dir.running().context("no server is running")?;
    let address = running.address().to_string();
    let runtime = runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    runtime.block_on(transport::reach(
        &address,
        Duration::from_secs(2),
        transport::stop,
    ))?;
    Ok(())
}
