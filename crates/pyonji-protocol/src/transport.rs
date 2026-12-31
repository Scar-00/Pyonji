//! Encrypted, mutually authenticated messages over TCP.
//!
//! A Noise `NNpsk0` handshake proves both ends hold the same [`Key`] and
//! gives each connection fresh keys. Nothing is said to a peer without it,
//! and nothing a peer sends is acted on before it has proven it took part in
//! this handshake, so a recorded one can't be replayed.
//!
//! The handshake and the opening bytes after it stay the same in every
//! version, so mismatched versions can still name themselves and any version
//! can stop any other's server.

use std::{
    io::{self, BufReader, Write as _},
    net::{Shutdown, TcpStream},
    sync::Arc,
    time::Duration,
};

use serde::{Serialize, de::DeserializeOwned};
use snow::StatelessTransportState;

use crate::{Key, PROTOCOL_VERSION};

const PATTERN: &str = "Noise_NNpsk0_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"pyonji-1";
/// Noise's limit on one encrypted record, and the tag inside it.
const MAX_RECORD: usize = 65535;
const TAG: usize = 16;
/// Far beyond any real message; stops a broken peer from exhausting memory.
const MAX_FRAME: usize = 256 << 20;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(20);

/// Clients ping this often, and either end gives up on a peer that has been
/// silent for [`SILENCE_LIMIT`].
pub const PING_INTERVAL: Duration = Duration::from_secs(5);
pub const SILENCE_LIMIT: Duration = Duration::from_secs(20);

const OPEN_CONNECT: u8 = b'C';
const OPEN_STOP: u8 = b'S';
const REPLY_OK: u8 = b'O';
const REPLY_VERSION: u8 = b'V';

/// What a client that proved it holds the key wants.
pub enum Opening {
    Connect(Reader, Writer),
    /// Close every session and exit.
    Stop,
}

pub struct Reader {
    stream: BufReader<TcpStream>,
    state: Arc<StatelessTransportState>,
    nonce: u64,
    record: Vec<u8>,
    plain: Vec<u8>,
    taken: usize,
}

pub struct Writer {
    stream: TcpStream,
    state: Arc<StatelessTransportState>,
    nonce: u64,
    record: Vec<u8>,
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn builder(key: &Key) -> io::Result<snow::Builder<'_>> {
    snow::Builder::new(PATTERN.parse().map_err(invalid)?)
        .psk(0, key.bytes())
        .and_then(|builder| builder.prologue(PROLOGUE))
        .map_err(invalid)
}

fn write_record(stream: &mut TcpStream, record: &[u8]) -> io::Result<()> {
    let mut framed = Vec::with_capacity(record.len() + 2);
    framed.extend((record.len() as u16).to_be_bytes());
    framed.extend(record);
    stream.write_all(&framed)
}

fn read_record(stream: &mut impl io::Read, record: &mut Vec<u8>) -> io::Result<()> {
    let mut len = [0; 2];
    stream.read_exact(&mut len)?;
    record.resize(u16::from_be_bytes(len).into(), 0);
    stream.read_exact(record)
}

fn split(stream: TcpStream, state: StatelessTransportState) -> io::Result<(Reader, Writer)> {
    let state = Arc::new(state);
    Ok((
        Reader {
            stream: BufReader::with_capacity(MAX_RECORD, stream.try_clone()?),
            state: state.clone(),
            nonce: 0,
            record: vec![],
            plain: vec![],
            taken: 0,
        },
        Writer {
            stream,
            state,
            nonce: 0,
            record: vec![0; MAX_RECORD],
        },
    ))
}

fn prepare(stream: &TcpStream) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))
}

fn initiate(mut stream: TcpStream, key: &Key) -> io::Result<(Reader, Writer)> {
    prepare(&stream)?;
    let mut state = builder(key)?.build_initiator().map_err(invalid)?;
    let mut buffer = vec![0; MAX_RECORD];
    let len = state.write_message(&[], &mut buffer).map_err(invalid)?;
    write_record(&mut stream, &buffer[..len])?;
    let mut record = vec![];
    read_record(&mut stream, &mut record).map_err(|error| match error.kind() {
        // All a server says to a wrong key is goodbye.
        io::ErrorKind::UnexpectedEof | io::ErrorKind::ConnectionReset => io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the server refused the key",
        ),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => io::Error::new(
            io::ErrorKind::TimedOut,
            "it did not answer like a Pyonji server",
        ),
        _ => error,
    })?;
    state
        .read_message(&record, &mut buffer)
        .map_err(|_| invalid("it did not answer like a Pyonji server"))?;
    split(stream, state.into_stateless_transport_mode().map_err(invalid)?)
}

/// The client's side of a new connection.
pub fn connect(stream: TcpStream, key: &Key) -> io::Result<(Reader, Writer)> {
    let (mut reader, mut writer) = initiate(stream, key)?;
    let [high, low] = PROTOCOL_VERSION.to_be_bytes();
    writer.write_frame(&[OPEN_CONNECT, high, low])?;
    match reader.read_frame()?[..] {
        [REPLY_OK, ..] => {}
        [REPLY_VERSION, high, low] => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "the server speaks protocol {}, this Pyonji {PROTOCOL_VERSION}; \
                     both must run the same release",
                    u16::from_be_bytes([high, low])
                ),
            ));
        }
        _ => return Err(invalid("unknown reply")),
    }
    reader.stream.get_ref().set_read_timeout(Some(SILENCE_LIMIT))?;
    Ok((reader, writer))
}

/// Ask a server of any version to close every session and exit.
pub fn stop(stream: TcpStream, key: &Key) -> io::Result<()> {
    let (mut reader, mut writer) = initiate(stream, key)?;
    writer.write_frame(&[OPEN_STOP])?;
    match reader.read_frame()?.first() {
        Some(&REPLY_OK) => Ok(()),
        _ => Err(invalid("unknown reply")),
    }
}

/// The server's side of a new connection.
pub fn accept(mut stream: TcpStream, key: &Key) -> io::Result<Opening> {
    prepare(&stream)?;
    let mut state = builder(key)?.build_responder().map_err(invalid)?;
    let mut buffer = vec![0; MAX_RECORD];
    let mut record = vec![];
    read_record(&mut stream, &mut record)?;
    state
        .read_message(&record, &mut buffer)
        .map_err(|_| io::Error::new(io::ErrorKind::PermissionDenied, "wrong key"))?;
    let len = state.write_message(&[], &mut buffer).map_err(invalid)?;
    write_record(&mut stream, &buffer[..len])?;
    let (mut reader, mut writer) =
        split(stream, state.into_stateless_transport_mode().map_err(invalid)?)?;
    match reader.read_frame()?[..] {
        [OPEN_CONNECT, high, low] if u16::from_be_bytes([high, low]) == PROTOCOL_VERSION => {
            writer.write_frame(&[REPLY_OK])?;
            reader.stream.get_ref().set_read_timeout(Some(SILENCE_LIMIT))?;
            Ok(Opening::Connect(reader, writer))
        }
        [OPEN_CONNECT, ..] => {
            let [high, low] = PROTOCOL_VERSION.to_be_bytes();
            writer.write_frame(&[REPLY_VERSION, high, low])?;
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "the client runs another release",
            ))
        }
        [OPEN_STOP, ..] => {
            writer.write_frame(&[REPLY_OK])?;
            Ok(Opening::Stop)
        }
        _ => Err(invalid("unknown opening")),
    }
}

pub fn encode(message: &impl Serialize) -> Vec<u8> {
    postcard::to_stdvec(message).expect("messages hold nothing unserialisable")
}

impl Reader {
    fn read_plain(&mut self, mut out: &mut [u8]) -> io::Result<()> {
        while !out.is_empty() {
            if self.taken == self.plain.len() {
                read_record(&mut self.stream, &mut self.record)?;
                self.plain.resize(self.record.len(), 0);
                let len = self
                    .state
                    .read_message(self.nonce, &self.record, &mut self.plain)
                    .map_err(invalid)?;
                self.plain.truncate(len);
                self.nonce += 1;
                self.taken = 0;
            }
            let len = out.len().min(self.plain.len() - self.taken);
            out[..len].copy_from_slice(&self.plain[self.taken..self.taken + len]);
            self.taken += len;
            out = &mut out[len..];
        }
        Ok(())
    }

    fn read_frame(&mut self) -> io::Result<Vec<u8>> {
        let mut len = [0; 4];
        self.read_plain(&mut len)?;
        let len = u32::from_be_bytes(len) as usize;
        if len > MAX_FRAME {
            return Err(invalid("oversized message"));
        }
        let mut frame = vec![0; len];
        self.read_plain(&mut frame)?;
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
        let mut head = Vec::with_capacity(4 + frame.len().min(MAX_RECORD));
        head.extend((frame.len() as u32).to_be_bytes());
        // Small messages, which is most of them, fit in one record.
        let first = frame.len().min(MAX_RECORD - TAG - head.len());
        head.extend(&frame[..first]);
        self.write_plain(&head)?;
        frame[first..]
            .chunks(MAX_RECORD - TAG)
            .try_for_each(|chunk| self.write_plain(chunk))
    }

    fn write_plain(&mut self, plain: &[u8]) -> io::Result<()> {
        let len = self
            .state
            .write_message(self.nonce, plain, &mut self.record)
            .map_err(invalid)?;
        self.nonce += 1;
        write_record(&mut self.stream, &self.record[..len])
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

    fn pair(server: Key, client: &Key) -> (io::Result<Opening>, io::Result<(Reader, Writer)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let accepting = thread::spawn(move || accept(listener.accept().unwrap().0, &server));
        let connected = connect(TcpStream::connect(address).unwrap(), client);
        (accepting.join().unwrap(), connected)
    }

    #[test]
    fn messages_of_every_size_arrive_whole() {
        let key = Key::generate().unwrap();
        let (server, client) = pair(key.clone(), &key);
        let (Ok(Opening::Connect(mut reader, _writer)), Ok((_reader, mut writer))) =
            (server, client)
        else {
            panic!("no connection");
        };
        let sizes = [0, 1, 65_514, 65_515, 65_516, 65_519, 300_000];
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
    fn a_wrong_key_gets_nowhere() {
        let (server, client) = pair(Key::generate().unwrap(), &Key::generate().unwrap());
        assert!(server.is_err());
        let error = client.err().expect("refused");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
