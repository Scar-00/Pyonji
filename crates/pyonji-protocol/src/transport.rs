//! Messages over plain TCP.
//!
//! There is no encryption and no authentication: whoever can reach a server
//! can use it. Which addresses that is, is for the server to decide.
//!
//! The opening exchange stays the same in every version, so mismatched
//! versions can still name themselves and any version can stop any other's
//! server.

use std::{io, time::Duration};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use socket2::{SockRef, TcpKeepalive};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::{
        TcpStream, lookup_host,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    time::timeout,
};

use crate::{PROTOCOL_VERSION, SessionInfo};

/// Starts both sides' first bytes. A web page can make a browser send
/// requests to servers near it, but not ones that start like this.
const MAGIC: [u8; 6] = *b"PYONJI";
/// Far beyond any real message; stops a broken peer from exhausting memory.
const MAX_FRAME: usize = 256 << 20;
const OPENING_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the other machine may be out of reach, or take nothing of what it
/// is sent, before the connection is given up.
const SILENCE_LIMIT: Duration = Duration::from_secs(20);
/// How long a connection is quiet before the system checks that the other
/// machine is still there, and how often it then does.
const KEEPALIVE_AFTER: Duration = Duration::from_secs(10);
const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);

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

pub struct Reader(BufReader<OwnedReadHalf>);

pub struct Writer {
    stream: OwnedWriteHalf,
    buffer: Vec<u8>,
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn timed_out(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, message)
}

fn start(stream: TcpStream) -> io::Result<(Reader, Writer)> {
    stream.set_nodelay(true)?;
    keep_alive(&stream);
    let (reader, stream) = stream.into_split();
    let reader = Reader(BufReader::with_capacity(64 << 10, reader));
    let buffer = vec![];
    Ok((reader, Writer { stream, buffer }))
}

/// Have the system notice when the other machine is gone, so that neither
/// side has to wake up for a connection nothing happens on.
fn keep_alive(stream: &TcpStream) {
    let socket = SockRef::from(stream);
    let probes = TcpKeepalive::new()
        .with_time(KEEPALIVE_AFTER)
        .with_interval(KEEPALIVE_INTERVAL)
        .with_retries(2);
    // Should a system not know these, its own, slower ones apply.
    _ = socket.set_tcp_keepalive(&probes);
    // Those only cover silence. Elsewhere data nobody acknowledges is given
    // up on about as soon by default, but on Linux it takes a quarter hour.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        _ = socket.set_tcp_user_timeout(Some(SILENCE_LIMIT));
    }
}

/// Say what is wanted, or answer that, along with this side's version.
async fn say(writer: &mut Writer, what: u8) -> io::Result<()> {
    let [high, low] = PROTOCOL_VERSION.to_be_bytes();
    let mut opening = MAGIC.to_vec();
    opening.extend([what, high, low]);
    writer.stream.write_all(&opening).await
}

/// The other side's half of [`say`], and its version.
async fn hear(reader: &mut Reader) -> io::Result<(u8, u16)> {
    let mut magic = MAGIC;
    reader.0.read_exact(&mut magic).await?;
    if magic != MAGIC {
        return Err(invalid("it does not speak like Pyonji"));
    }
    let what = reader.0.read_u8().await?;
    Ok((what, reader.0.read_u16().await?))
}

async fn ask(stream: TcpStream, what: u8) -> io::Result<(Reader, Writer, u16)> {
    let (mut reader, mut writer) = start(stream)?;
    say(&mut writer, what).await?;
    let (reply, version) = hear(&mut reader).await.map_err(|error| match error.kind() {
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "it hung up. Servers only answer the local network and Tailscale, \
             and must run the same release",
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

/// Connect to `address` and `open` the connection, at the first of the places
/// a name may stand for where that works.
pub async fn reach<T, F>(
    address: &str,
    limit: Duration,
    open: impl Fn(TcpStream) -> F,
) -> io::Result<T>
where
    F: Future<Output = io::Result<T>>,
{
    let describe = |what, error: io::Error| {
        io::Error::new(error.kind(), format!("{what} {address} ({error})"))
    };
    let places = lookup_host(address)
        .await
        .map_err(|error| describe("can't find", error))?;
    let mut failure = io::Error::new(
        io::ErrorKind::NotFound,
        format!("{address} stands for no address"),
    );
    let mut refused = false;
    for place in places {
        let connecting = timeout(limit, TcpStream::connect(place)).await;
        match connecting.unwrap_or_else(|_| Err(timed_out("it did not answer"))) {
            Ok(stream) => match open(stream).await {
                Ok(opened) => return Ok(opened),
                Err(error) => {
                    failure = error;
                    refused = true;
                }
            },
            // What a server had to say matters more than where there is none.
            Err(error) if !refused => failure = describe("nothing answers at", error),
            Err(_) => {}
        }
    }
    Err(failure)
}

async fn within<T>(
    limit: Duration,
    exchange: impl Future<Output = io::Result<T>>,
) -> io::Result<T> {
    timeout(limit, exchange)
        .await
        .unwrap_or_else(|_| Err(timed_out("it did not answer like a Pyonji server")))
}

/// The client's side of a new connection.
pub async fn connect(stream: TcpStream) -> io::Result<(Reader, Writer)> {
    let (reader, writer, _) = within(OPENING_TIMEOUT, ask(stream, OPEN_CONNECT)).await?;
    Ok((reader, writer))
}

/// Who is at the other end and what sessions it has, unless it speaks another
/// version of the protocol.
pub async fn probe(
    stream: TcpStream,
    limit: Duration,
) -> io::Result<(Identity, Option<Vec<SessionInfo>>)> {
    within(limit, async {
        let (mut reader, _writer, version) = ask(stream, OPEN_PROBE).await?;
        let identity = reader.read().await?;
        let sessions = if version == PROTOCOL_VERSION {
            Some(reader.read().await?)
        } else {
            None
        };
        Ok((identity, sessions))
    })
    .await
}

/// Ask a server of any version to close every session and exit.
pub async fn stop(stream: TcpStream) -> io::Result<()> {
    within(OPENING_TIMEOUT, ask(stream, OPEN_STOP)).await?;
    Ok(())
}

/// The server's side of a new connection. Only a client on the same machine
/// `may_stop` it.
pub async fn accept(
    stream: TcpStream,
    identity: &Identity,
    sessions: impl FnOnce() -> Vec<SessionInfo>,
    may_stop: bool,
) -> io::Result<Opening> {
    within(OPENING_TIMEOUT, async {
        let (mut reader, mut writer) = start(stream)?;
        match hear(&mut reader).await? {
            (OPEN_CONNECT, PROTOCOL_VERSION) => {
                say(&mut writer, REPLY_OK).await?;
                Ok(Opening::Connect(reader, writer))
            }
            (OPEN_CONNECT, version) => {
                say(&mut writer, REPLY_VERSION).await?;
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("the client speaks protocol {version}"),
                ))
            }
            (OPEN_PROBE, _) => {
                say(&mut writer, REPLY_OK).await?;
                writer.write(identity).await?;
                writer.write(&sessions()).await?;
                Ok(Opening::Probe)
            }
            (OPEN_STOP, _) if may_stop => {
                say(&mut writer, REPLY_OK).await?;
                Ok(Opening::Stop)
            }
            (OPEN_STOP, _) => {
                say(&mut writer, REPLY_REFUSED).await?;
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "another machine asked the server to stop",
                ))
            }
            _ => Err(invalid("unknown opening")),
        }
    })
    .await
}

pub fn encode(message: &impl Serialize) -> Vec<u8> {
    postcard::to_stdvec(message).expect("messages hold nothing unserialisable")
}

impl Reader {
    async fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        let len = self.0.read_u32().await? as usize;
        if len > MAX_FRAME {
            return Err(invalid("oversized message"));
        }
        // Grows with what arrives rather than with what was announced.
        let mut frame = vec![];
        (&mut self.0)
            .take(len as u64)
            .read_to_end(&mut frame)
            .await?;
        if frame.len() < len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(frame)
    }

    /// Waits for as long as it takes. Once given up halfway, the connection
    /// is of no more use.
    pub async fn read<T: DeserializeOwned>(&mut self) -> io::Result<T> {
        postcard::from_bytes(&self.read_frame().await?).map_err(invalid)
    }
}

impl Writer {
    /// Sends an [`encode`]d message.
    pub async fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        // In one piece, so a small message is a single packet.
        self.buffer.clear();
        self.buffer.extend((frame.len() as u32).to_be_bytes());
        self.buffer.extend(frame);
        let mut rest = &self.buffer[..];
        while !rest.is_empty() {
            // However large it is, as long as it gets anywhere.
            let written = timeout(SILENCE_LIMIT, self.stream.write(rest))
                .await
                .map_err(|_| timed_out("the other side takes nothing any more"))??;
            if written == 0 {
                return Err(io::ErrorKind::WriteZero.into());
            }
            rest = &rest[written..];
        }
        Ok(())
    }

    pub async fn write(&mut self, message: &impl Serialize) -> io::Result<()> {
        self.write_frame(&encode(message)).await
    }
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    fn identity() -> Identity {
        Identity {
            id: 7,
            host: "pi".into(),
        }
    }

    async fn with_server<T>(
        may_stop: bool,
        client: impl AsyncFnOnce(TcpStream) -> T,
    ) -> (io::Result<Opening>, T) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::join!(
            async {
                let stream = listener.accept().await.unwrap().0;
                accept(stream, &identity(), Vec::new, may_stop).await
            },
            async { client(TcpStream::connect(address).await.unwrap()).await }
        )
    }

    #[tokio::test]
    async fn messages_of_every_size_arrive_whole() {
        let (Ok(Opening::Connect(mut reader, _writer)), Ok((_reader, mut writer))) =
            with_server(false, connect).await
        else {
            panic!("no connection");
        };
        let sizes = [0, 1, 65_535, 65_536, 300_000];
        tokio::join!(
            async {
                for size in sizes {
                    writer.write(&vec![7u8; size]).await.unwrap();
                }
            },
            async {
                for size in sizes {
                    assert_eq!(reader.read::<Vec<u8>>().await.unwrap(), vec![7u8; size]);
                }
            }
        );
    }

    #[tokio::test]
    async fn a_probe_says_who_is_there() {
        let (opening, found) = with_server(false, async |stream| {
            probe(stream, Duration::from_secs(5)).await
        })
        .await;
        assert!(matches!(opening, Ok(Opening::Probe)));
        assert_eq!(found.unwrap(), (identity(), Some(vec![])));
    }

    #[tokio::test]
    async fn only_those_who_may_can_stop_a_server() {
        let (opening, stopped) = with_server(true, stop).await;
        assert!(matches!(opening, Ok(Opening::Stop)) && stopped.is_ok());
        let (opening, stopped) = with_server(false, stop).await;
        assert!(opening.is_err());
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn what_a_server_answers_is_told_rather_than_where_there_is_none() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let limit = Duration::from_secs(5);
        let refuse = |_| async { Err::<(), _>(invalid("no")) };
        let error = reach(&address, limit, refuse).await.unwrap_err();
        assert_eq!(error.to_string(), "no");
        drop(listener);
        let error = reach(&address, limit, refuse).await.unwrap_err();
        assert!(error.to_string().starts_with("nothing answers at"), "{error}");
    }

    #[tokio::test]
    async fn a_browser_gets_nowhere() {
        let (opening, ()) = with_server(true, async |mut stream: TcpStream| {
            stream.write_all(b"POST / HTTP/1.1\r\n\r\n").await.unwrap();
        })
        .await;
        assert!(opening.is_err());
    }
}
