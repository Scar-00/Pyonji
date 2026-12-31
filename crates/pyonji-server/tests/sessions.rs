//! A real server, real shells and real connections.
#![cfg(unix)]

use std::{
    net::TcpStream,
    ops::Range,
    path::Path,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use pyonji_protocol::{
    ClientMessage, Layout, PaneLayout, Program, SCROLLBACK, ServerMessage, SessionInfo, StateDir,
    TabLayout, TerminalColors,
    transport::{self, Reader, Writer},
};
use pyonji_server::Options;

struct Server {
    dir: tempfile::TempDir,
    thread: Option<JoinHandle<()>>,
}

impl Server {
    fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let state = StateDir::at(dir.path()).unwrap();
        let options = Options {
            listen: None,
            automatic: true,
        };
        let thread = thread::spawn(move || pyonji_server::run(&state, &options).unwrap());
        Self {
            dir,
            thread: Some(thread),
        }
    }

    fn state(&self) -> StateDir {
        StateDir::at(self.dir.path()).unwrap()
    }

    fn connect(&self) -> Client {
        let deadline = Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match pyonji_server::connect_local(&self.state()) {
                Ok(stream) => break stream,
                Err(error) => assert!(Instant::now() < deadline, "{error}"),
            }
            thread::sleep(Duration::from_millis(20));
        };
        Client::new(stream, &self.state())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        pyonji_server::stop(&self.state()).unwrap();
        self.thread.take().unwrap().join().unwrap();
    }
}

struct Client {
    reader: Reader,
    writer: Writer,
    sessions: Vec<SessionInfo>,
    revision: u64,
    layout: Layout,
    ids: Range<u64>,
}

impl Client {
    fn new(stream: TcpStream, state: &StateDir) -> Self {
        let (mut reader, mut writer) = transport::connect(stream, &state.key().unwrap()).unwrap();
        writer
            .write(&ClientMessage::Hello {
                colors: TerminalColors::DEFAULT,
            })
            .unwrap();
        let ServerMessage::Welcome {
            sessions,
            revision,
            layout,
            ids,
            ..
        } = reader.read().unwrap()
        else {
            panic!("expected a welcome");
        };
        Self {
            reader,
            writer,
            sessions,
            revision,
            layout,
            ids,
        }
    }

    fn send(&mut self, message: &ClientMessage) {
        self.writer.write(message).unwrap();
    }

    fn shell(&mut self) -> u64 {
        let id = self.ids.next().unwrap();
        self.send(&ClientMessage::Create {
            id,
            rows: 24,
            cols: 80,
            cwd: Some("/".into()),
            program: Program::Shell(Some("sh".into())),
            env: Some(vec![
                ("PATH".into(), std::env::var("PATH").unwrap()),
                ("PS1".into(), "$ ".into()),
                ("MARK".into(), "from-client".into()),
            ]),
        });
        id
    }

    fn run(&mut self, id: u64, line: &str) {
        self.send(&ClientMessage::Input {
            id,
            data: format!("{line}\r").into_bytes(),
        });
    }

    fn wait<T>(&mut self, mut found: impl FnMut(ServerMessage) -> Option<T>) -> T {
        loop {
            if let Some(value) = found(self.reader.read().unwrap()) {
                return value;
            }
        }
    }

    /// Follow a session the way the app does until it shows `text`.
    fn wait_for_text(&mut self, id: u64, vt: &mut vt100::Parser, text: &str) {
        self.wait(|message| {
            match message {
                ServerMessage::Output { id: from, data } if from == id => vt.process(&data),
                ServerMessage::Resync(info) if info.id == id => *vt = restore(&info),
                ServerMessage::Resized {
                    id: from,
                    rows,
                    cols,
                } if from == id => {
                    vt.screen_mut()
                        .set_size(rows.try_into().unwrap(), cols.try_into().unwrap());
                }
                _ => {}
            }
            vt.screen().contents().contains(text).then_some(())
        });
    }
}

fn restore(info: &SessionInfo) -> vt100::Parser {
    let mut vt = vt100::Parser::new(
        info.rows.try_into().unwrap(),
        info.cols.try_into().unwrap(),
        SCROLLBACK,
    );
    vt.process(&info.snapshot);
    vt
}

fn fresh() -> vt100::Parser {
    vt100::Parser::new(
        24.try_into().unwrap(),
        80.try_into().unwrap(),
        SCROLLBACK,
    )
}

fn single_tab(id: u64) -> Layout {
    Layout {
        current_tab: Some(0),
        tabs: vec![Some(TabLayout {
            root: PaneLayout::Leaf(id),
            active: id,
            focused: false,
        })],
    }
}

#[test]
fn sessions_and_layout_outlive_their_clients() {
    let server = Server::start();
    let mut client = server.connect();
    assert!(client.sessions.is_empty());
    let id = client.shell();
    client.send(&ClientMessage::SetLayout {
        base: client.revision,
        layout: single_tab(id),
    });
    client.send(&ClientMessage::Rename {
        id,
        name: Some("work".into()),
    });
    let mut vt = fresh();
    client.run(id, "echo $MARK-$((40+2)); cd /tmp");
    client.wait_for_text(id, &mut vt, "from-client-42");
    drop(client);

    let mut client = server.connect();
    assert_eq!(client.layout, single_tab(id));
    let [info] = &client.sessions[..] else {
        panic!("expected the session");
    };
    assert_eq!((info.id, info.name.as_deref()), (id, Some("work")));
    let mut vt = restore(info);
    assert!(vt.screen().contents().contains("from-client-42"));
    // The same shell, not a new one.
    client.run(id, "echo in:$PWD");
    client.wait_for_text(id, &mut vt, "in:/tmp");
}

#[test]
fn clients_share_a_session_and_the_latest_sizes_it() {
    let server = Server::start();
    let mut one = server.connect();
    let mut two = server.connect();
    let id = one.shell();
    let info = two.wait(|message| match message {
        ServerMessage::Created(info) => Some(info),
        _ => None,
    });
    let (mut first, mut second) = (fresh(), restore(&info));
    two.send(&ClientMessage::Resize {
        id,
        rows: 10,
        cols: 40,
    });
    two.run(id, "stty size");
    one.wait_for_text(id, &mut first, "10 40");
    two.wait_for_text(id, &mut second, "10 40");
    one.send(&ClientMessage::Resize {
        id,
        rows: 30,
        cols: 100,
    });
    one.run(id, "stty size; echo done-$((1+1))");
    one.wait_for_text(id, &mut first, "done-2");
    two.wait_for_text(id, &mut second, "done-2");
    assert!(first.screen().contents().contains("30 100"));
    assert_eq!(first.screen().contents(), second.screen().contents());

    // Session ids belong to whoever they were given to.
    two.send(&ClientMessage::Create {
        id: one.ids.start,
        rows: 24,
        cols: 80,
        cwd: None,
        program: Program::Shell(None),
        env: None,
    });
    one.send(&ClientMessage::Kill { id });
    let closed = two.wait(|message| match message {
        ServerMessage::Closed { id, .. } => Some(id),
        ServerMessage::Created(_) => panic!("created with a stolen id"),
        _ => None,
    });
    assert_eq!(closed, id);
}

#[test]
fn a_layout_change_that_missed_another_is_refused() {
    let server = Server::start();
    let mut one = server.connect();
    let mut two = server.connect();
    let (a, b) = (one.shell(), two.shell());
    let created = |message| match message {
        ServerMessage::Created(info) => Some(info.id),
        _ => None,
    };
    assert_eq!(two.wait(created), a);
    assert_eq!(one.wait(created), b);

    one.send(&ClientMessage::SetLayout {
        base: one.revision,
        layout: single_tab(a),
    });
    // A client's own changes don't make its next one stale.
    one.send(&ClientMessage::SetLayout {
        base: one.revision,
        layout: single_tab(b),
    });
    let layout = |message| match message {
        ServerMessage::Layout { revision, layout } => Some((revision, layout)),
        _ => None,
    };
    assert_eq!(two.wait(layout).1, single_tab(a));
    let (revision, current) = two.wait(layout);
    assert_eq!(current, single_tab(b));
    two.send(&ClientMessage::SetLayout {
        base: revision - 1,
        layout: single_tab(a),
    });
    assert_eq!(two.wait(layout), (revision, single_tab(b)));
}

#[test]
fn an_exiting_shell_leaves_the_layout() {
    let server = Server::start();
    let mut client = server.connect();
    let id = client.shell();
    client.send(&ClientMessage::SetLayout {
        base: client.revision,
        layout: single_tab(id),
    });
    client.run(id, "exit");
    client.wait(|message| match message {
        ServerMessage::Closed { id: closed, error } => {
            assert_eq!((closed, error), (id, None));
            Some(())
        }
        _ => None,
    });
    drop(client);
    let client = server.connect();
    assert!(client.sessions.is_empty());
    assert_eq!(client.layout.tabs, [None]);
}

#[test]
fn a_slow_client_ends_up_with_the_right_screen() {
    let server = Server::start();
    let mut client = server.connect();
    let id = client.shell();
    client.run(id, "seq 1 3000000; echo end-$((1+1))");
    // Longer than the server is willing to queue for.
    thread::sleep(Duration::from_secs(3));
    let mut vt = fresh();
    client.wait_for_text(id, &mut vt, "end-2");
    assert!(vt.screen().contents().contains("3000000"));
    vt.screen_mut().set_scrollback(1000);
    assert!(vt.screen().contents().contains("2999000"));
}

#[test]
fn only_one_server_runs_and_its_key_is_private() {
    let server = Server::start();
    _ = server.connect();
    let manual = Options::default();
    assert!(pyonji_server::run(&server.state(), &manual).is_err());
    let automatic = Options {
        automatic: true,
        ..manual
    };
    pyonji_server::run(&server.state(), &automatic).unwrap();
    for file in ["server.key", "server.json"] {
        assert_eq!(mode(&server.dir.path().join(file)), 0o600);
    }
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata().unwrap().permissions().mode() & 0o777
}
