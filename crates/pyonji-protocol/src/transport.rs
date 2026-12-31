//! Messages over plain TCP.
//!
//! There is no encryption and no authentication: whoever can reach a server
//! can use it. Which addresses that is, is for the server to decide.
//!
//! The opening exchange stays the same in every version, so mismatched
//! versions can still name themselves and any version can stop any other's
//! server.

use std::{
    io::{self, BufReader, Read as _, Write as _},
    net::{Shutdown, TcpStream},
    time::Duration,
};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::PROTOCOL_VERSION;

/// Starts both sides' first bytes. A web page can make a browser send
/// requests to servers near it, but not ones that start like this.
const MAGIC: [u8; 6] = *b"PYONJI";
/// Far beyond any real message; stops a broken peer from exhausting memory.
const MAX_FRAME: usize = 256 << 20;
const OPENING_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);

/// Clients ping this often, and either end gives up on a peer that has been
/// silent for [`SILENCE_LIMIT`].
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
pub const SILENCE_LIMIT: Duration = Duration::from_secs(20);

const OPEN_CONNECT: u8 = b'C';
const OPEN_PROBE: u8 = b'P';
const OPEN_STOP: u8 = b'S';
const REPLY_OK: u8 = b'O';
const REPLY_VERSION: u8 = b'V';
const REPLY_REFUSED: u8 = b'R';

/// What a client wants.
pub enum Opening {
    Connect(Reader, Writer),
    /// Only to know who is there. Answered already.
    Probe,
    /// Close every session and exit.
    Stop,
}

/// Who a server is, for telling apart the ones that are found.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    /// The same at every address the server is reached at.
    pub id: u64,
    pub host: String,
}

pub struct Reader(BufReader<TcpStream>);

pub struct Writer {
    stream: TcpStream,
    buffer: Vec<u8>,
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn start(stream: TcpStream, timeout: Duration) -> io::Result<(Reader, Writer)> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let reader = Reader(BufReader::with_capacity(64 << 10, stream.try_clone()?));
    let buffer = vec![];
    Ok((reader, Writer { stream, buffer }))
}

/// Say what is wanted, or answer that, along with this side's version.
fn say(writer: &mut Writer, what: u8) -> io::Result<()> {
    let [high, low] = PROTOCOL_VERSION.to_be_bytes();
    let mut opening = MAGIC.to_vec();
    opening.extend([what, high, low]);
    writer.stream.write_all(&opening)
}

/// The other side's half of [`say`], and its version.
fn hear(reader: &mut Reader) -> io::Result<(u8, u16)> {
    let mut magic = MAGIC;
    reader.0.read_exact(&mut magic)?;
    if magic != MAGIC {
        return Err(invalid("it does not speak like Pyonji"));
    }
    let mut rest = [0; 3];
    reader.0.read_exact(&mut rest)?;
    let [what, high, low] = rest;
    Ok((what, u16::from_be_bytes([high, low])))
}

fn ask(stream: TcpStream, what: u8, timeout: Duration) -> io::Result<(Reader, Writer, u16)> {
    let (mut reader, mut writer) = start(stream, timeout)?;
    say(&mut writer, what)?;
    let (reply, version) = hear(&mut reader).map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "it hung up. Servers only answer the local network and Tailscale, \
             and must run the same release",
        ),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(
            io::ErrorKind::TimedOut,
            "it did not answer like a Pyonji server",
        ),
        _ => error,
    })?;
    match reply {
        REPLY_OK => Ok((reader, writer, version)),
        REPLY_VERSION => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "the server speaks protocol {version}, this Pyonji {PROTOCOL_VERSION}; \
                 both must run the same release"
            ),
        )),
        REPLY_REFUSED => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "only the server's own machine may do that",
        )),
        _ => Err(invalid("unknown reply")),
    }
}

/// The client's side of a new connection.
pub fn connect(stream: TcpStream) -> io::Result<(Reader, Writer)> {
    let (reader, writer, _) = ask(stream, OPEN_CONNECT, OPENING_TIMEOUT)?;
    reader.0.get_ref().set_read_timeout(Some(SILENCE_LIMIT))?;
    Ok((reader, writer))
}

/// Who is at the other end, and the protocol version it speaks.
pub fn probe(stream: TcpStream, timeout: Duration) -> io::Result<(Identity, u16)> {
    let (mut reader, _writer, version) = ask(stream, OPEN_PROBE, timeout)?;
    Ok((reader.read()?, version))
}

/// Ask a server of any version to close every session and exit.
pub fn stop(stream: TcpStream) -> io::Result<()> {
    ask(stream, OPEN_STOP, OPENING_TIMEOUT).map(|_| ())
}

/// The server's side of a new connection. Only a client that is `local` may
/// stop it.
pub fn accept(stream: TcpStream, identity: &Identity, local: bool) -> io::Result<Opening> {
    let (mut reader, mut writer) = start(stream, OPENING_TIMEOUT)?;
    match hear(&mut reader)? {
        (OPEN_CONNECT, PROTOCOL_VERSION) => {
            say(&mut writer, REPLY_OK)?;
            reader.0.get_ref().set_read_timeout(Some(SILENCE_LIMIT))?;
            Ok(Opening::Connect(reader, writer))
        }
        (OPEN_CONNECT, version) => {
            say(&mut writer, REPLY_VERSION)?;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("the client speaks protocol {version}"),
            ))
        }
        (OPEN_PROBE, _) => {
            say(&mut writer, REPLY_OK)?;
            writer.write(identity)?;
            Ok(Opening::Probe)
        }
        (OPEN_STOP, _) if local => {
            say(&mut writer, REPLY_OK)?;
            Ok(Opening::Stop)
        }
        (OPEN_STOP, _) => {
            say(&mut writer, REPLY_REFUSED)?;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "another machine asked the server to stop",
            ))
        }
        _ => Err(invalid("unknown opening")),
    }
}

pub fn encode(message: &impl Serialize) -> Vec<u8> {
    postcard::to_stdvec(message).expect("messages hold nothing unserialisable")
}

impl Reader {
    fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        let mut len = [0; 4];
        self.0.read_exact(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_FRAME {
            return Err(invalid("oversized message"));
        }
        // Grows with what arrives rather than with what was announced.
        let mut frame = vec![];
        (&mut self.0).take(len as u64).read_to_end(&mut frame)?;
        if frame.len() < len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(frame)
    }

    /// Fails with a timeout once the peer has been silent too long.
    pub fn read<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        postcard::from_bytes(&self.read_frame()?).map_err(invalid)
    }
}

impl Writer {
    /// Sends an [`encode`]d message.
    pub fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        // In one piece, so a small message is a single packet.
        self.buffer.clear();
        self.buffer.extend((frame.len() as u32).to_be_bytes());
        self.buffer.extend(frame);
        self.stream.write_all(&self.buffer)
    }

    pub fn write(&mut self, message: &impl Serialize) -> io::Result<()> {
        self.write_frame(&encode(message))
    }

    /// A handle that can [`close`](Closer::close) the connection while
    /// others are blocked on it.
    pub fn closer(&self) -> io::Result<Closer> {
        Ok(Closer(self.stream.try_clone()?))
    }
}

pub struct Closer(TcpStream);

impl Closer {
    pub fn close(&self) {
        _ = self.0.shutdown(Shutdown::Both);
    }
}

#[cfg(test)]
mod tests {
    use std::{net::TcpListener, thread};

    use super::*;

    fn identity() -> Identity {
        Identity {
            id: 7,
            host: "pi".into(),
        }
    }

    fn with_server<T>(
        local: bool,
        client: impl FnOnce(TcpStream) -> T,
    ) -> (io::Result<Opening>, T) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let accepting =
            thread::spawn(move || accept(listener.accept().unwrap().0, &identity(), local));
        let result = client(TcpStream::connect(address).unwrap());
        (accepting.join().unwrap(), result)
    }

    #[test]
    fn messages_of_every_size_arrive_whole() {
        let (Ok(Opening::Connect(mut reader, _writer)), Ok((_reader, mut writer))) =
            with_server(false, connect)
        else {
            panic!("no connection");
        };
        let sizes = [0, 1, 65_535, 65_536, 300_000];
        let sending = thread::spawn(move || {
            for size in sizes {
                writer.write(&vec![7u8; size]).unwrap();
            }
        });
        for size in sizes {
            assert_eq!(reader.read::<Vec<u8>>().unwrap(), vec![7u8; size]);
        }
        sending.join().unwrap();
    }

    #[test]
    fn a_probe_says_who_is_there() {
        let (opening, found) = with_server(false, |stream| probe(stream, Duration::from_secs(5)));
        assert!(matches!(opening, Ok(Opening::Probe)));
        assert_eq!(found.unwrap(), (identity(), PROTOCOL_VERSION));
    }

    #[test]
    fn only_the_same_machine_can_stop_a_server() {
        let (opening, stopped) = with_server(true, stop);
        assert!(matches!(opening, Ok(Opening::Stop)) && stopped.is_ok());
        let (opening, stopped) = with_server(false, stop);
        assert!(opening.is_err());
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn a_browser_gets_nowhere() {
        let (opening, ()) = with_server(true, |mut stream| {
            stream.write_all(b"POST / HTTP/1.1\r\n\r\n").unwrap();
        });
        assert!(opening.is_err());
    }
}
