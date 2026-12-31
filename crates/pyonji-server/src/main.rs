use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand};
use pyonji_protocol::StateDir;
use pyonji_server::Options;

/// Keeps Pyonji's sessions running and lets apps connect to them.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Accept apps at this address instead of the config's `server_listen`,
    /// or 0.0.0.0 without one. Anyone on the local network or Tailscale who
    /// can reach it can run commands as this user; `127.0.0.1` keeps to this
    /// machine.
    #[arg(long, value_name = "ADDRESS")]
    listen: Option<String>,
    /// Take the shell and where it starts from this file instead of the
    /// installed app's config.
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Close every session and stop the running server.
    Stop,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let state_dir = StateDir::open()?;
    match cli.command {
        None => pyonji_server::run(
            &state_dir,
            &Options {
                config: cli.config,
                listen: cli.listen,
                automatic: false,
            },
        ),
        Some(Command::Stop) => pyonji_server::stop(&state_dir),
    }
}
