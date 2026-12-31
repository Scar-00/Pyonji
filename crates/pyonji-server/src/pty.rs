//! A program running on a pseudo-terminal.

use std::path::Path;

use anyhow::{Context, Result};
use async_channel::Sender;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};
use pyonji_protocol::Program;

pub struct Pty {
    master: Box<dyn MasterPty + Send>,
    writer: Sender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    _io: io::Tasks,
}

pub struct Spec<'a> {
    pub rows: u16,
    pub cols: u16,
    pub cwd: Option<&'a Path>,
    pub program: &'a Program,
    /// Replaces the environment inherited from the server.
    pub env: Option<&'a [(String, String)]>,
}

impl Pty {
    /// `output` gets what the program prints and `exit` is called when it is
    /// over, possibly twice. Neither is called before this returns, unless
    /// from another thread.
    pub fn spawn(
        spec: &Spec<'_>,
        output: impl FnMut(&[u8]) + Send + 'static,
        exit: impl Fn() + Clone + Send + 'static,
    ) -> Result<Self> {
        let pair = native_pty_system()
            .openpty(Self::size(spec.rows, spec.cols))
            .context("failed to open pty pair")?;

        let mut cmd = match spec.program {
            Program::Shell(shell) => {
                let shell = shell.as_ref().and_then(|shell| which::which(shell).ok());
                match shell {
                    Some(shell) => CommandBuilder::new(shell),
                    None => CommandBuilder::new(Self::default_shell(spec.env)),
                }
            }
            Program::Ssh { user, host } => {
                let mut cmd = CommandBuilder::new("ssh");
                cmd.arg("--");
                cmd.arg(format!("{user}@{host}"));
                cmd
            }
        };
        if let Some(path) = spec.cwd {
            cmd.cwd(path);
        }
        Self::set_session_env(&mut cmd, spec.env);

        let name = cmd.get_argv()[0].to_string_lossy().into_owned();
        let child = pair
            .slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to start {name}"))?;
        drop(pair.slave);

        let killer = child.clone_killer();
        // Keeps input in order without dropping any when the program doesn't
        // read it.
        let (writer, input) = async_channel::unbounded();
        let io = io::start(&*pair.master, child, input, output, exit)?;

        Ok(Self {
            master: pair.master,
            writer,
            killer,
            _io: io,
        })
    }

    fn size(rows: u16, cols: u16) -> PtySize {
        PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }
    }

    /// Queue shared with what clients type, so replies to terminal queries
    /// stay ordered with it.
    pub fn writer(&self) -> Sender<Vec<u8>> {
        self.writer.clone()
    }

    pub fn write(&self, data: Vec<u8>) {
        _ = self.writer.force_send(data);
    }

    pub fn resize(&self, rows: u16, cols: u16) {
        _ = self.master.resize(Self::size(rows, cols));
    }

    pub fn kill(&mut self) {
        _ = self.killer.kill();
    }

    /// Environment for a new session: the client's, if it sent one, or the
    /// server's own, which is what terminals do on Unix. On Windows it is
    /// rebuilt from the user's registered environment instead, as Explorer and
    /// Windows Terminal do. Sessions then don't inherit whatever launched
    /// Pyonji (a shell's `PWD`, which cmd never updates and Starship prefers
    /// over the real directory; `CARGO_*` from `cargo run`, ...), and they
    /// see variables changed since the server started.
    fn set_session_env(cmd: &mut CommandBuilder, env: Option<&[(String, String)]>) {
        if let Some(env) = env {
            cmd.env_clear();
            for (key, value) in env {
                cmd.env(key, value);
            }
        }
        #[cfg(windows)]
        match windows_env::user_environment() {
            Ok(vars) => {
                cmd.env_clear();
                for (key, value) in vars {
                    cmd.env(key, value);
                }
                windows_env::keep_inherited(cmd, |key| match env {
                    Some(env) => env
                        .iter()
                        .find(|(name, _)| name == key)
                        .map(|(_, value)| value.into()),
                    None => std::env::var_os(key),
                });
            }
            Err(error) => {
                eprintln!("failed to load the user environment, inheriting the server's: {error:#}");
            }
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "pyonji");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
    }

    fn default_shell(env: Option<&[(String, String)]>) -> String {
        let (variable, fallback) = if cfg!(windows) {
            ("COMSPEC", "cmd.exe")
        } else {
            ("SHELL", "bash")
        };
        let shell = match env {
            Some(env) => env
                .iter()
                .find(|(key, _)| key == variable)
                .map(|(_, value)| value.clone()),
            None => std::env::var(variable).ok(),
        };
        shell
            .as_deref()
            .and_then(|shell| Path::new(shell).file_name())
            .map_or_else(|| fallback.into(), |name| name.to_string_lossy().into_owned())
    }
}

/// Everything a terminal waits for, without a thread for any of it.
#[cfg(unix)]
mod io {
    use std::{
        fs::File,
        io::{self, Read as _, Write as _},
        os::fd::{AsRawFd as _, BorrowedFd},
        sync::Arc,
    };

    use anyhow::{Context as _, Result};
    use async_channel::Receiver;
    use portable_pty::{Child, MasterPty};
    use tokio::{
        io::unix::AsyncFd,
        signal::unix::{Signal, SignalKind, signal},
        task::{AbortHandle, coop::consume_budget},
    };

    /// Reading and writing end with this, which lets go of the terminal and
    /// so hangs up on whatever still runs on it.
    pub struct Tasks([AbortHandle; 2]);

    impl Drop for Tasks {
        fn drop(&mut self) {
            for task in &self.0 {
                task.abort();
            }
        }
    }

    pub fn start(
        master: &dyn MasterPty,
        child: Box<dyn Child + Send + Sync>,
        input: Receiver<Vec<u8>>,
        output: impl FnMut(&[u8]) + Send + 'static,
        exit: impl Fn() + Clone + Send + 'static,
    ) -> Result<Tasks> {
        // Before the first look at the child, so its end can't be missed.
        let ended = signal(SignalKind::child()).context("failed to watch for programs ending")?;
        tokio::spawn(wait(child, ended, exit.clone()));
        let master = Arc::new(open(master).context("failed to open the PTY")?);
        let reading = tokio::spawn({
            let master = master.clone();
            async move {
                read(&master, output).await;
                exit();
            }
        });
        let writing = tokio::spawn(async move { _ = write(&master, input).await });
        Ok(Tasks([reading.abort_handle(), writing.abort_handle()]))
    }

    fn open(master: &dyn MasterPty) -> io::Result<AsyncFd<File>> {
        let fd = master.as_raw_fd().ok_or(io::ErrorKind::Unsupported)?;
        // SAFETY: `master` keeps it open for the duration of this call.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        // SAFETY: only gets and sets the flags of a descriptor that is open.
        unsafe {
            let flags = libc::fcntl(fd.as_raw_fd(), libc::F_GETFL);
            if flags == -1
                || libc::fcntl(fd.as_raw_fd(), libc::F_SETFL, flags | libc::O_NONBLOCK) == -1
            {
                return Err(io::Error::last_os_error());
            }
        }
        register(File::from(fd))
    }

    pub(super) fn register(file: File) -> io::Result<AsyncFd<File>> {
        // SAFETY: a file keeps the one descriptor it owns for as long as it
        // lives, and the result only ever lends it out.
        Ok(unsafe { AsyncFd::register(file) }?)
    }

    /// Also collects the child, so none is left behind as a zombie.
    async fn wait(mut child: Box<dyn Child + Send + Sync>, mut ended: Signal, exit: impl Fn()) {
        // The signal comes for any child, and once for several.
        while matches!(child.try_wait(), Ok(None)) {
            ended.recv().await;
        }
        exit();
    }

    /// Until the last program on the terminal is gone.
    async fn read(master: &AsyncFd<File>, mut output: impl FnMut(&[u8])) {
        let mut buffer = vec![0; 32 << 10];
        loop {
            let Ok(mut ready) = master.readable().await else {
                return;
            };
            match ready.try_io(|master| master.get_ref().read(&mut buffer)) {
                Ok(Ok(0)) => return,
                Ok(Ok(len)) => output(&buffer[..len]),
                Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                // Linux says so once no program has it open any more.
                Ok(Err(_)) => return,
                Err(_would_block) => {}
            }
            // Others get their turn however much there is to read.
            consume_budget().await;
        }
    }

    pub(super) async fn write(
        master: &AsyncFd<File>,
        input: Receiver<Vec<u8>>,
    ) -> io::Result<()> {
        while let Ok(data) = input.recv().await {
            let mut rest = &data[..];
            while !rest.is_empty() {
                let mut ready = master.writable().await?;
                match ready.try_io(|master| master.get_ref().write(rest)) {
                    Ok(Ok(len)) => rest = &rest[len..],
                    Ok(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {}
                    Ok(Err(error)) => return Err(error),
                    Err(_would_block) => {}
                }
            }
        }
        Ok(())
    }
}

/// Windows only offers its pseudoconsoles and processes to threads that wait
/// for them. They sleep until there is something.
#[cfg(windows)]
mod io {
    use std::{
        io::{Read as _, Write},
        thread,
    };

    use anyhow::{Context as _, Result};
    use async_channel::Receiver;
    use portable_pty::{Child, MasterPty};

    /// The threads end by themselves once the terminal is closed.
    pub struct Tasks;

    pub fn start(
        master: &dyn MasterPty,
        mut child: Box<dyn Child + Send + Sync>,
        input: Receiver<Vec<u8>>,
        mut output: impl FnMut(&[u8]) + Send + 'static,
        exit: impl Fn() + Clone + Send + 'static,
    ) -> Result<Tasks> {
        let mut reader = master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = master.take_writer().context("failed to take PTY writer")?;
        thread::spawn({
            let exit = exit.clone();
            move || {
                _ = child.wait();
                exit();
            }
        });
        thread::spawn(move || {
            let mut buffer = vec![0; 32 << 10];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break exit(),
                    Ok(len) => output(&buffer[..len]),
                }
            }
        });
        spawn_writer(writer, input);
        Ok(Tasks)
    }

    pub(super) fn spawn_writer(mut writer: Box<dyn Write + Send>, input: Receiver<Vec<u8>>) {
        thread::spawn(move || {
            while let Ok(data) = input.recv_blocking() {
                if writer.write_all(&data).is_err() {
                    break;
                }
            }
        });
    }
}

#[cfg(windows)]
mod windows_env {
    use std::{ffi::OsString, os::windows::ffi::OsStringExt};

    use anyhow::{Context, Result};
    use portable_pty::CommandBuilder;
    use windows_sys::Win32::{
        Foundation::{CloseHandle, HANDLE},
        Security::{TOKEN_DUPLICATE, TOKEN_IMPERSONATE, TOKEN_QUERY},
        System::{
            Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock},
            Threading::{GetCurrentProcess, OpenProcessToken},
        },
    };

    /// Variables that only exist in the process that launched Pyonji but
    /// that sessions need: an SSH agent started by Git Bash or a password
    /// manager is reachable only through these, and `ssh` (including the
    /// one remote sessions run) can't authenticate with it otherwise.
    const INHERITED: [&str; 2] = ["SSH_AUTH_SOCK", "SSH_AGENT_PID"];

    /// Copy the [`INHERITED`] variables that `lookup` finds into `cmd`.
    pub fn keep_inherited(cmd: &mut CommandBuilder, lookup: impl Fn(&str) -> Option<OsString>) {
        for key in INHERITED {
            if let Some(value) = lookup(key) {
                cmd.env(key, value);
            }
        }
    }

    /// The current user's environment as Windows assembles it at logon:
    /// system and user variables from the registry, without anything the
    /// running process inherited or set.
    pub fn user_environment() -> Result<Vec<(OsString, OsString)>> {
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: the pseudo-handle from GetCurrentProcess needs no closing,
        // and `token` is a valid out pointer.
        let opened = unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_IMPERSONATE,
                &mut token,
            )
        };
        if opened == 0 {
            return Err(std::io::Error::last_os_error())
                .context("failed to open the process token");
        }

        let mut block = std::ptr::null_mut();
        // SAFETY: `token` is open with the access CreateEnvironmentBlock
        // requires, and `block` is a valid out pointer.
        let created = unsafe { CreateEnvironmentBlock(&mut block, token, 0) };
        let error = std::io::Error::last_os_error();
        // SAFETY: `token` was opened above and is not used afterwards.
        unsafe { CloseHandle(token) };
        if created == 0 {
            return Err(error).context("failed to create the user environment block");
        }

        // SAFETY: CreateEnvironmentBlock returns a Unicode block, which is
        // released once and only after parsing copied it out.
        let vars = unsafe { parse_block(block.cast()) };
        unsafe { DestroyEnvironmentBlock(block) };
        Ok(vars)
    }

    /// Split a block of NUL-terminated UTF-16 `KEY=value` strings, ended by an
    /// empty string. Hidden `=C:=C:\dir` entries (per-drive directories) are
    /// skipped.
    ///
    /// # Safety
    ///
    /// `block` must point to a valid, double-NUL-terminated environment block.
    pub unsafe fn parse_block(block: *const u16) -> Vec<(OsString, OsString)> {
        let mut vars = Vec::new();
        let mut entry = block;
        loop {
            // SAFETY: every entry, including the final empty one, is
            // NUL-terminated within the block.
            let len = (0..).take_while(|&i| unsafe { *entry.add(i) } != 0).count();
            if len == 0 {
                break;
            }
            // SAFETY: the `len` units before the terminator were just read.
            let wide = unsafe { std::slice::from_raw_parts(entry, len) };
            if let Some(eq) = wide.iter().position(|&c| c == u16::from(b'='))
                && eq > 0
            {
                vars.push((
                    OsString::from_wide(&wide[..eq]),
                    OsString::from_wide(&wide[eq + 1..]),
                ));
            }
            // SAFETY: skips the entry and its terminator, staying in the block.
            entry = unsafe { entry.add(len + 1) };
        }
        vars
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A terminal nobody is reading what is written to.
    #[cfg(unix)]
    fn full_pipe() -> (tokio::io::unix::AsyncFd<std::fs::File>, std::fs::File) {
        use std::os::fd::OwnedFd;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        (io::register(OwnedFd::from(ours).into()).unwrap(), OwnedFd::from(theirs).into())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn input_waits_in_order_for_a_program_that_reads_late() {
        use std::io::Read as _;
        let (terminal, mut program) = full_pipe();
        let (tx, rx) = async_channel::unbounded();
        let writing = tokio::spawn(async move { io::write(&terminal, rx).await });
        // More than fits in between.
        let first = vec![b'x'; 4 << 20];
        tx.force_send(first.clone()).unwrap();
        tokio::task::yield_now().await;
        // Input must enqueue immediately even while the writer waits.
        for byte in 0..=u8::MAX {
            tx.force_send(vec![byte]).unwrap();
        }
        assert!(!writing.is_finished());
        drop(tx);
        let received = tokio::task::spawn_blocking(move || {
            let mut received = vec![];
            program.read_to_end(&mut received).unwrap();
            received
        });
        writing.await.unwrap().unwrap();
        let expected = [first, (0..=u8::MAX).collect()].concat();
        assert!(received.await.unwrap() == expected);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn writing_ends_with_the_terminal() {
        let (terminal, program) = full_pipe();
        let (tx, rx) = async_channel::unbounded();
        drop(program);
        tx.force_send(b"input".to_vec()).unwrap();
        assert!(io::write(&terminal, rx).await.is_err());
    }

    #[test]
    fn sessions_advertise_pyonji_over_the_parent_terminal() {
        let mut cmd = CommandBuilder::new("shell");
        // Stand-ins for values inherited from a launching shell.
        cmd.env("TERM", "cygwin");
        cmd.env("TERM_PROGRAM", "WezTerm");
        Pty::set_session_env(&mut cmd, None);
        assert_eq!(cmd.get_env("TERM"), Some("xterm-256color".as_ref()));
        assert_eq!(cmd.get_env("COLORTERM"), Some("truecolor".as_ref()));
        assert_eq!(cmd.get_env("TERM_PROGRAM"), Some("pyonji".as_ref()));
    }

    #[cfg(windows)]
    #[test]
    fn windows_sessions_drop_what_the_launching_process_set() {
        // Cargo sets this for the test process only; a launching shell's
        // `PWD` arrives the same way.
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let mut cmd = CommandBuilder::new("cmd.exe");
        cmd.env("PWD", "C:/somewhere/else");
        Pty::set_session_env(&mut cmd, None);
        assert_eq!(cmd.get_env("CARGO_MANIFEST_DIR"), None);
        assert_eq!(cmd.get_env("PWD"), None);
        assert!(cmd.get_env("SystemRoot").is_some());
        assert!(cmd.get_env("Path").is_some());
    }

    #[cfg(windows)]
    #[test]
    fn windows_sessions_keep_the_launching_ssh_agent() {
        let mut cmd = CommandBuilder::new("ssh");
        cmd.env_clear();
        windows_env::keep_inherited(&mut cmd, |key| match key {
            "SSH_AUTH_SOCK" => Some("/tmp/ssh-agent.sock".into()),
            "SSH_AGENT_PID" => Some("1234".into()),
            "PWD" => Some("C:/somewhere/else".into()),
            _ => None,
        });
        assert_eq!(
            cmd.get_env("SSH_AUTH_SOCK"),
            Some("/tmp/ssh-agent.sock".as_ref())
        );
        assert_eq!(cmd.get_env("SSH_AGENT_PID"), Some("1234".as_ref()));
        assert_eq!(cmd.get_env("PWD"), None);
    }

    #[cfg(windows)]
    #[test]
    fn environment_blocks_split_into_pairs_and_skip_drive_directories() {
        let block: Vec<u16> = "=C:=C:\\dev\0Path=C:\\bin;D:\\x\0EMPTY=\0A=b=c\0\0"
            .encode_utf16()
            .collect();
        // SAFETY: the block above is double-NUL-terminated.
        let vars = unsafe { windows_env::parse_block(block.as_ptr()) };
        let vars: Vec<_> = vars
            .iter()
            .map(|(k, v)| (k.to_str().unwrap(), v.to_str().unwrap()))
            .collect();
        assert_eq!(
            vars,
            [("Path", "C:\\bin;D:\\x"), ("EMPTY", ""), ("A", "b=c")]
        );
    }
}
