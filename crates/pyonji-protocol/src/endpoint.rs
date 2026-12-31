//! Where a server says how to reach it from its own machine.

use std::{
    fs::{self, File, OpenOptions},
    io::Write as _,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::Layout;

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

    /// The layout as the last server left it. Only its panes showing sessions
    /// of other machines still mean anything.
    pub fn saved_layout(&self) -> Option<Layout> {
        serde_json::from_str(&fs::read_to_string(self.0.join("layout.json")).ok()?).ok()
    }

    pub fn save_layout(&self, layout: &Layout) -> Result<()> {
        let temporary = self.0.join("layout.json.new");
        write_private(&temporary, serde_json::to_string(layout)?.as_bytes())?;
        fs::rename(temporary, self.0.join("layout.json"))?;
        Ok(())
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
