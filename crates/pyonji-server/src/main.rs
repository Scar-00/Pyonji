use anyhow::Result;
use clap::{Parser, Subcommand};
use pyonji_protocol::StateDir;
use pyonji_server::Options;

/// Keeps Pyonji's sessions running and lets apps connect to them.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Accept apps on other machines at this address, such as `0.0.0.0` or
    /// `192.168.1.5:7717`. They need the key.
    #[arg(long, value_name = "ADDRESS")]
    listen: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Print the key an app needs to connect to this machine.
    Key,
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
                listen: cli.listen,
                automatic: false,
            },
        ),
        Some(Command::Key) => {
            println!("{}", state_dir.key()?);
            Ok(())
        }
        Some(Command::Stop) => pyonji_server::stop(&state_dir),
    }
}
