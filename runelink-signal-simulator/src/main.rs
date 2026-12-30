//! Simulates signal-cli and Signal, to test and try the Signal adapter without
//! an account. See the README.

use std::{io, path::PathBuf};

use clap::{Parser, Subcommand};
use serde_json::Value;

mod commands;
mod daemon;
mod service;
mod shapes;
mod world;

const URL_VARIABLE: &str = "SIGNAL_SIMULATOR";

#[derive(Parser)]
struct Cli {
    /// Where the simulated Signal is
    #[arg(long, env = URL_VARIABLE, default_value = "http://127.0.0.1:7590")]
    simulator: String,
    #[arg(long, hide = true)]
    data_dir: Option<PathBuf>,
    #[arg(long, hide = true)]
    scrub_log: bool,
    #[arg(long, hide = true)]
    trust_new_identities: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Simulate Signal, with some people in it, until stopped
    Serve {
        #[arg(long, default_value_t = 7590)]
        port: u16,
    },
    /// Do something as someone in the simulated Signal
    Act {
        #[command(subcommand)]
        action: world::Action,
    },
    /// Show everyone, their groups, and their messages
    State,
    /// Stand in for signal-cli, with its arguments
    #[command(hide = true)]
    Daemon(daemon::DaemonArgs),
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let http = reqwest::Client::builder().no_proxy().build()?;
    match cli.command {
        Command::Serve { port } => service::serve(port).await?,
        Command::Act { action } => {
            let response = http
                .post(format!("{}/act", cli.simulator))
                .json(&action)
                .send()
                .await?;
            if !response.status().is_success() {
                return Err(response.text().await?.into());
            }
        }
        Command::State => {
            let state = http
                .get(format!("{}/state", cli.simulator))
                .send()
                .await?
                .json::<Value>()
                .await?;
            println!("{}", serde_json::to_string_pretty(&state)?);
        }
        Command::Daemon(args) => {
            let data_dir = cli
                .data_dir
                .ok_or_else(|| io::Error::other("--data-dir is missing"))?;
            let trust = cli.trust_new_identities.unwrap_or_default();
            daemon::run(cli.simulator, data_dir, trust, args).await?;
        }
    }
    Ok(())
}
