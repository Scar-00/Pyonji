//! Where a server keeps its key and says how to reach it.

use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{self, Write as _},
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

/// The secret both ends must hold. Whoever has it can run commands as the
/// server's user.
#[derive(Clone, PartialEq, Eq)]
pub struct Key([u8; 32]);

impl Key {
    pub fn generate() -> Result<Self> {
        let mut key = [0; 32];
        getrandom::fill(&mut key).context("no randomness for a key")?;
        Ok(Self(key))
    }

    pub fn bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl FromStr for Key {
    type Err = anyhow::Error;

    fn from_str(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.len() != 64 || !text.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("a server key is 64 hexadecimal digits");
        }
        let mut key = [0; 32];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16)?;
        }
        Ok(Self(key))
    }
}

/// How to reach the running server from the same machine.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Running {
    pub port: u16,
    pub pid: u32,
}

/// The directory a machine's server and its local clients share.
#[derive(Clone, Debug)]
pub struct StateDir(PathBuf);

impl StateDir {
    /// `PYONJI_STATE_DIR`, or the user's own data directory. Debug builds
    /// keep to themselves, so trying one never touches real sessions.
    pub fn open() -> Result<Self> {
        let path = match std::env::var_os("PYONJI_STATE_DIR") {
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

    /// The machine's key, made on first use.
    pub fn key(&self) -> Result<Key> {
        let path = self.0.join("server.key");
        match fs::read_to_string(&path) {
            Ok(text) => {
                return text
                    .parse()
                    .with_context(|| format!("{} is damaged", path.display()));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        }
        // Written aside and linked into place: whoever loses the race to make
        // the key reads the winner's, and nobody sees half a key.
        let key = Key::generate()?;
        let temporary = self.0.join(format!("server.key.{}", std::process::id()));
        write_private(&temporary, key.to_string().as_bytes())?;
        let linked = fs::hard_link(&temporary, &path);
        _ = fs::remove_file(&temporary);
        match linked {
            Ok(()) => Ok(key),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                fs::read_to_string(&path)?.parse()
            }
            Err(error) => {
                Err(error).with_context(|| format!("failed to write {}", path.display()))
            }
        }
    }

    pub fn running(&self) -> Option<Running> {
        serde_json::from_str(&fs::read_to_string(self.0.join("server.json")).ok()?).ok()
    }

    pub fn set_running(&self, running: Running) -> Result<()> {
        let temporary = self.0.join("server.json.new");
        write_private(&temporary, serde_json::to_string(&running)?.as_bytes())?;
        fs::rename(temporary, self.0.join("server.json"))?;
        Ok(())
    }

    pub fn clear_running(&self) {
        _ = fs::remove_file(self.0.join("server.json"));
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
fn write_private(path: &Path, contents: &[u8]) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    options
        .open(path)
        .and_then(|mut file| file.write_all(contents))
        .with_context(|| format!("failed to write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_survive_being_written_down() {
        let key = Key::generate().unwrap();
        assert_eq!(key.to_string().parse::<Key>().unwrap(), key);
        assert_eq!(format!("{key:?}"), "Key(..)");
        assert!("abc".parse::<Key>().is_err());
        assert!("zz".repeat(32).parse::<Key>().is_err());
    }
}
