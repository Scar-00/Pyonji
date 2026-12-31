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
    ClientMessage, Layout, PaneLayout, Program, Screen, ServerMessage, SessionInfo, Spot, StateDir,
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

    /// Follow a session the way the app does until it looks as wanted.
    fn wait_for(&mut self, id: u64, screen: &mut Screen, wanted: impl Fn(&Screen) -> bool) {
        while !wanted(screen) {
            if let ServerMessage::Draw { id: from, update } = self.reader.read().unwrap() {
                self.send(&ClientMessage::Drawn);
                if from == id {
                    screen.apply(&update);
                }
            }
        }
    }

    fn wait_for_text(&mut self, id: u64, screen: &mut Screen, text: &str) {
        self.wait_for(id, screen, |screen| contents(screen).contains(text));
    }
}

fn contents(screen: &Screen) -> String {
    let mut text = String::new();
    for row in 0..screen.size().0 {
        for cell in screen.row_cells(row).unwrap() {
            text.push_str(match cell.contents() {
                "" => " ",
                text => text,
            });
        }
        text.push('\n');
    }
    text
}

/// The shell waits for its next line.
fn settled(screen: &Screen) -> bool {
    contents(screen).trim_end().ends_with('$')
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
    let mut screen = Screen::default();
    client.run(id, "echo $MARK-$((40+2)); cd /tmp");
    client.wait_for_text(id, &mut screen, "from-client-42");
    drop(client);

    let mut client = server.connect();
    assert_eq!(client.layout, single_tab(id));
    let [info] = &client.sessions[..] else {
        panic!("expected the session");
    };
    assert_eq!((info.id, info.name.as_deref()), (id, Some("work")));
    let mut screen = Screen::default();
    client.wait_for_text(id, &mut screen, "from-client-42");
    // The same shell, not a new one.
    client.run(id, "echo in:$PWD");
    client.wait_for_text(id, &mut screen, "in:/tmp");
}

#[test]
fn clients_share_a_session_and_the_latest_sizes_it() {
    let server = Server::start();
    let mut one = server.connect();
    let mut two = server.connect();
    let id = one.shell();
    let created = two.wait(|message| match message {
        ServerMessage::Created(info) => Some(info.id),
        _ => None,
    });
    assert_eq!(created, id);
    let (mut first, mut second) = (Screen::default(), Screen::default());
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
    assert_eq!(first.size(), (30, 100));
    assert!(contents(&first).contains("30 100"));
    one.wait_for(id, &mut first, settled);
    two.wait_for(id, &mut second, settled);
    assert_eq!(first, second);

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
fn a_slow_client_skips_to_the_newest_output() {
    let server = Server::start();
    let mut client = server.connect();
    let id = client.shell();
    client.run(id, "seq 1 3000000; echo end-$((1+1))");
    thread::sleep(Duration::from_secs(3));
    let mut screen = Screen::default();
    let mut drawn = 0;
    while !contents(&screen).contains("end-2") {
        if let ServerMessage::Draw { update, .. } = client.reader.read().unwrap() {
            client.send(&ClientMessage::Drawn);
            screen.apply(&update);
            drawn += 1;
        }
    }
    assert!(contents(&screen).contains("3000000"));
    assert!(drawn < 100_000, "{drawn} updates");
}

#[test]
fn each_client_scrolls_and_copies_on_its_own() {
    let server = Server::start();
    let mut one = server.connect();
    let mut two = server.connect();
    let id = one.shell();
    let (mut first, mut second) = (Screen::default(), Screen::default());
    one.run(id, "seq 1 5000; echo end-$((1+1))");
    one.wait_for_text(id, &mut first, "end-2");
    one.wait_for(id, &mut first, settled);
    two.wait_for_text(id, &mut second, "end-2");

    one.send(&ClientMessage::Scroll { id, lines: 100 });
    one.wait_for(id, &mut first, |screen| screen.status.scrollback == 100);
    let before = contents(&first);
    let line = |screen: &Screen| contents(screen).lines().next().unwrap().trim().to_owned();
    let top = line(&first);
    assert!((4850..4950).contains(&top.parse::<u32>().unwrap()), "{top}");
    one.send(&ClientMessage::Copy {
        id,
        revision: first.status.revision,
        start: Spot { row: -100, col: 0 },
        end: Spot { row: -99, col: 9 },
    });
    let copied = one.wait(|message| match message {
        ServerMessage::Copied { text } => Some(text),
        _ => None,
    });
    assert_eq!(copied, format!("{top}\n{}", top.parse::<u32>().unwrap() + 1));

    // More output moves the end away, not the text being read.
    two.run(id, "seq 1 50; echo more-$((1+1))");
    two.wait_for_text(id, &mut second, "more-2");
    assert_eq!(second.status.scrollback, 0);
    one.wait_for(id, &mut first, |screen| screen.status.scrollback > 150);
    assert_eq!(contents(&first), before);

    one.send(&ClientMessage::Scroll {
        id,
        lines: i32::MAX,
    });
    one.wait_for(id, &mut first, |screen| screen.status.scrollback == 2000);
    one.send(&ClientMessage::ScrollToEnd { id });
    one.wait_for_text(id, &mut first, "more-2");
    assert_eq!(first.status.scrollback, 0);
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
