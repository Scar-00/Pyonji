use std::{
    io::{Read as _, Write},
    net::IpAddr,
    path::Path,
};

use crate::terminal::SessionId;
use crate::profiling::Stamp;
use anyhow::{Context, Result};
use async_channel::Sender;
use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

#[derive(Debug, Clone)]
pub struct SshConnection {
    pub name: String,
    pub user_name: String,
    pub ip: IpAddr,
}

pub struct Pty {
    master: Box<dyn MasterPty>,
    writer: Sender<Vec<u8>>,
    killer: Box<dyn ChildKiller>,
    /// When the oldest input not yet followed by output was written, for the
    /// profiler's input-to-echo latency. Zero-sized without `profiling`.
    input_stamp: Option<Stamp>,
}

pub enum Event {
    Closed(SessionId),
    /// Output read from a session's PTY, stamped when it was read so the
    /// profiler can measure how long it waited for the UI thread.
    Data(SessionId, Vec<u8>, Stamp),
    ProgramChanged((SessionId, String)),
    ConfigChanged,
    LuaPrint(String),
}

impl Pty {
    pub fn new(
        rows: u16,
        cols: u16,
        tx: Sender<Event>,
        id: SessionId,
        path: Option<&Path>,
        shell: Option<String>
    ) -> Result<Self> {
        let system = native_pty_system();
        let pair = system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open pty pair")?;
        let shell = shell.map(|shell| which::which(shell).ok()).flatten();
        let shell = shell.map(|shell| shell.display().to_string());
        let program_name = shell.unwrap_or(Self::get_shell());
        let mut cmd = CommandBuilder::new(program_name);
        if let Some(path) = path {
            cmd.cwd(path);
        }
        Self::set_session_env(&mut cmd);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .context("failed to spawn cmd.exe")?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to take PTY writer")?;

        let killer = child.clone_killer();

        std::thread::spawn({
            let tx = tx.clone();
            move || {
                _ = child.wait();
                _ = tx.send_blocking(Event::Closed(id));
            }
        });

        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        _ = tx.send_blocking(Event::Closed(id));
                        break;
                    }
                    Ok(n) => {
                        profile_count!("pty.read.bytes", n);
                        profile_value!("pty.read.chunk_bytes", n);
                        let stamp = Stamp::now();
                        _ = tx.send_blocking(Event::Data(id, buf[..n].to_vec(), stamp));
                    }
                }
            }
        });

        Ok(Self {
            master: pair.master,
            writer: Self::spawn_writer(writer),
            killer,
            input_stamp: None,
        })
    }

    pub fn new_remote(
        rows: u16,
        cols: u16,
        tx: Sender<Event>,
        id: SessionId,
        ssh: &SshConnection,
    ) -> Result<Self> {
        let system = native_pty_system();
        let pair = system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open pty pair")?;

        let program_name = "ssh";
        let mut cmd = CommandBuilder::new(program_name);
        cmd.arg(format!("{}@{}", ssh.user_name, ssh.ip));
        Self::set_session_env(&mut cmd);

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .context("failed to spawn cmd.exe")?;
        drop(pair.slave);

        let mut reader = pair
            .master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = pair
            .master
            .take_writer()
            .context("failed to take PTY writer")?;

        let killer = child.clone_killer();

        std::thread::spawn({
            let tx = tx.clone();
            move || {
                _ = child.wait();
                _ = tx.send_blocking(Event::Closed(id));
            }
        });

        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        _ = tx.send_blocking(Event::Closed(id));
                        break;
                    }
                    Ok(n) => {
                        profile_count!("pty.read.bytes", n);
                        profile_value!("pty.read.chunk_bytes", n);
                        let stamp = Stamp::now();
                        _ = tx.send_blocking(Event::Data(id, buf[..n].to_vec(), stamp));
                    }
                }
            }
        });

        Ok(Self {
            master: pair.master,
            writer: Self::spawn_writer(writer),
            killer,
            input_stamp: None,
        })

        /*const SSH_SOCKET: Token = Token(0);
        const COMMAND_WAKER: Token = Token(1);

        let stream = TcpStream::connect(("192.168.178.20", 22))?;
        let readiness = stream.try_clone()?;
        readiness.set_nonblocking(true);
        let mut session = Session::new()?;
        session.set_tcp_stream(stream);
        session.handshake()?;

        if !session.authenticated() {
            anyhow::bail!("failed to auth session");
        }
        session.set_blocking(false);

        let mut channel = session.channel_session()?;

        channel.request_pty(
            "xterm-256color",
            None,
            Some((u32::from(cols), u32::from(rows), 0, 0)),
        )?;

        channel.handle_extended_data(ExtendedData::Merge)?;
        channel.shell()?;

        let mut mio_socket = MioTcpStream::from_std(readiness);
        let mut poll = Poll::new()?;

        poll.registry().register(
            &mut mio_socket,
            SSH_SOCKET,
            Interest::READABLE,
        )?;

        let waker = Arc::new(Waker::new(
            poll.registry(),
            COMMAND_WAKER,
        )?);


        let mut waiter = channel.clone();
        let mut reader = channel.clone();

        std::thread::spawn({
            let tx = tx.clone();
            move || {
                _ = dbg!(waiter.wait_eof());
                _ = dbg!(waiter.wait_close());
                println!("closed");
                _ = tx.send_event(Event::Closed(id));
            }
        });
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => {
                        _ = tx.send_event(Event::Closed(id));
                        break;
                    }
                    Ok(n) => {
                        println!("data = {:?}", str::from_utf8(&buf[..n]));
                        _ = tx.send_event(Event::Data(id, buf[..n].to_vec()));
                    }
                }
            }
        });*/
    }

    fn spawn_writer(mut writer: Box<dyn Write + Send>) -> Sender<Vec<u8>> {
        // Keep input ordered without dropping bytes when the PTY stops reading.
        let (tx, rx) = async_channel::unbounded::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(buf) = rx.recv_blocking() {
                if writer.write_all(&buf).is_err() {
                    break;
                }
            }
        });
        tx
    }

    /// Queue shared with keyboard input, so replies to terminal queries stay
    /// ordered with what the user types.
    pub fn writer(&self) -> Sender<Vec<u8>> {
        self.writer.clone()
    }

    pub fn add_bytes(&mut self, buf: impl AsRef<[u8]>) {
        self.input_stamp.get_or_insert_with(Stamp::now);
        _ = self.writer.force_send(buf.as_ref().to_vec());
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

    pub fn resize(&mut self, rows: u16, cols: u16) {
        _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        });
    }

    pub fn kill(&mut self) {
        _ = self.killer.kill();
    }

    /// Environment for a new session. `CommandBuilder` starts from Pyonji's
    /// own environment, which is what terminals do on Unix. On Windows it is
    /// rebuilt from the user's registered environment instead, as Explorer and
    /// Windows Terminal do. Sessions then don't inherit whatever launched
    /// Pyonji (a shell's `PWD`, which cmd never updates and Starship prefers
    /// over the real directory; `CARGO_*` from `cargo run`, ...), and they
    /// see variables changed since Pyonji started.
    fn set_session_env(cmd: &mut CommandBuilder) {
        #[cfg(windows)]
        match windows_env::user_environment() {
            Ok(vars) => {
                cmd.env_clear();
                for (key, value) in vars {
                    cmd.env(key, value);
                }
                windows_env::keep_inherited(cmd, |key| std::env::var_os(key));
            }
            Err(error) => {
                tracing::warn!(%error, "failed to load the user environment, inheriting Pyonji's");
            }
        }
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "pyonji");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
    }

    fn get_shell() -> String {
        fn from_env() -> Option<String> {
            use std::env;
            let shell = cfg_select! {
                unix => env::var_os("SHELL")?,
                windows => env::var_os("COMSPEC")?,
            };

            Path::new(&shell)
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        }
        from_env().unwrap_or_else(|| {
            cfg_select! {
                unix => "bash",
                windows => "cmd.exe",
            }
            .to_string()
        })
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
    use std::{
        io,
        sync::mpsc::{self, Receiver, Sender},
        time::Duration,
    };

    struct BlockingWriter {
        started: Sender<()>,
        release: Receiver<()>,
        finished: Sender<Vec<u8>>,
        bytes: Vec<u8>,
    }

    impl Write for BlockingWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if self.bytes.is_empty() {
                self.started.send(()).unwrap();
                self.release.recv().unwrap();
            }
            // Force write_all to retry partial writes.
            let len = buf.len().min(2);
            self.bytes.extend_from_slice(&buf[..len]);
            Ok(len)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for BlockingWriter {
        fn drop(&mut self) {
            let _ = self.finished.send(std::mem::take(&mut self.bytes));
        }
    }

    #[test]
    fn blocked_writer_preserves_queued_input_and_drains_on_close() {
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (finished_tx, finished_rx) = mpsc::channel();
        let tx = Pty::spawn_writer(Box::new(BlockingWriter {
            started: started_tx,
            release: release_rx,
            finished: finished_tx,
            bytes: Vec::new(),
        }));

        assert_eq!(tx.force_send(b"first".to_vec()).unwrap(), None);
        started_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Input must enqueue immediately even while the writer is blocked.
        assert_eq!(tx.force_send(b"second".to_vec()).unwrap(), None);
        assert_eq!(tx.force_send(b"third".to_vec()).unwrap(), None);
        for byte in 0..=u8::MAX {
            assert_eq!(tx.force_send(vec![byte]).unwrap(), None);
        }
        drop(tx);
        release_tx.send(()).unwrap();

        let mut expected = b"firstsecondthird".to_vec();
        expected.extend(0..=u8::MAX);
        assert_eq!(
            finished_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            expected
        );
    }

    struct FailingWriter(Sender<()>);

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for FailingWriter {
        fn drop(&mut self) {
            let _ = self.0.send(());
        }
    }

    #[test]
    fn sessions_advertise_pyonji_over_the_parent_terminal() {
        let mut cmd = CommandBuilder::new("shell");
        // Stand-ins for values inherited from a launching shell.
        cmd.env("TERM", "cygwin");
        cmd.env("TERM_PROGRAM", "WezTerm");
        Pty::set_session_env(&mut cmd);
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
        Pty::set_session_env(&mut cmd);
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

    #[test]
    fn writer_exits_on_write_error_while_sender_is_alive() {
        let (finished_tx, finished_rx) = mpsc::channel();
        let tx = Pty::spawn_writer(Box::new(FailingWriter(finished_tx)));

        tx.force_send(b"input".to_vec()).unwrap();
        finished_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        drop(tx);
    }
}
