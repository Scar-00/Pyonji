use anyhow::Result;
use clap::{Parser, Subcommand};
use pyonji_protocol::StateDir;
use pyonji_server::Options;

/// Keeps Pyonji's sessions running and lets apps connect to them.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Accept apps on other machines at this address. Anyone on the local
    /// network or Tailscale who can reach it can run commands as this user;
    /// `127.0.0.1` keeps to this machine.
    #[arg(long, value_name = "ADDRESS", default_value = "0.0.0.0")]
    listen: String,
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
                listen: Some(cli.listen),
                automatic: false,
            },
        ),
        Some(Command::Stop) => pyonji_server::stop(&state_dir),
    }
}
