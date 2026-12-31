//! Where servers are, and what one leaves on disk to be found on its own
//! machine.

use std::{
    fs::{self, File, OpenOptions},
    io::Write as _,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::DEFAULT_PORT;

/// `address`, with a port even if it names none.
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

/// A running server, as it is reached from the same machine.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Running {
    /// Earlier releases always listened on this address, and didn't say so.
    #[serde(default = "loopback")]
    pub ip: IpAddr,
    pub port: u16,
    pub pid: u32,
}

fn loopback() -> IpAddr {
    Ipv4Addr::LOCALHOST.into()
}

impl Running {
    pub fn address(&self) -> SocketAddr {
        SocketAddr::new(self.ip, self.port)
    }
}

/// The directory where a user's server and app keep what they need to
/// remember.
#[derive(Clone, Debug)]
pub struct StateDir(PathBuf);

impl StateDir {
    pub const VARIABLE: &str = "PYONJI_STATE_DIR";

    /// The directory [`VARIABLE`](Self::VARIABLE) names, or the user's own
    /// data directory. Debug builds keep to themselves, so trying one never
    /// touches real sessions.
    pub fn open() -> Result<Self> {
        let path = match std::env::var_os(Self::VARIABLE) {
            Some(path) => PathBuf::from(path),
            None => dirs::data_local_dir()
                .context("this user has no data directory")?
                .join(if cfg!(debug_assertions) {
                    "pyonji-dev"
                } else {
                    "pyonji"
                }),
        };
        Self::at(path)
    }

    pub fn at(path: impl Into<PathBuf>) -> Result<Self> {
        let path = path.into();
        fs::create_dir_all(&path)
            .with_context(|| format!("failed to create {}", path.display()))?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn log_path(&self) -> PathBuf {
        self.0.join("server.log")
    }

    /// The server running now, once it can be connected to.
    pub fn running(&self) -> Option<Running> {
        let running = self.read("server.json")?;
        // One that crashed leaves the file behind, but not the lock.
        let is_there = self.lock().is_ok_and(|lock| lock.is_none());
        is_there.then_some(running)
    }

    pub fn set_running(&self, running: Running) -> Result<()> {
        self.write("server.json", &running)
    }

    pub fn clear_running(&self) {
        _ = fs::remove_file(self.0.join("server.json"));
    }

    /// What was last [written](Self::write) under this name, if it can still
    /// be made sense of.
    pub fn read<T: for<'a> Deserialize<'a>>(&self, name: &str) -> Option<T> {
        serde_json::from_str(&fs::read_to_string(self.0.join(name)).ok()?).ok()
    }

    /// Whoever reads the file finds all of it, or what was there before.
    pub fn write(&self, name: &str, contents: &impl Serialize) -> Result<()> {
        let path = self.0.join(name);
        let temporary = self.0.join(format!("{name}.new"));
        write_private(&temporary, serde_json::to_string(contents)?.as_bytes())
            .and_then(|()| fs::rename(&temporary, &path))
            .with_context(|| format!("failed to write {}", path.display()))
    }

    /// Held for as long as a server runs, so there is only ever one. `None`
    /// when another process has it.
    pub fn lock(&self) -> Result<Option<File>> {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(self.0.join("server.lock"))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}

/// Only this user may read it. On Windows the data directory already is
/// private to the user.
fn write_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options.open(path)?.write_all(contents)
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
