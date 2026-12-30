//! Connects this host to one person's Signal account.
//!
//! [`cli`] runs signal-cli and is the only part that knows about it, so that
//! something else could take its place. The rest works with this host's own
//! types and stores everything in its database:
//!
//! - [`receive`] applies what happens in Signal, in order.

use std::{sync::Arc, time::Duration};

use futures_util::future::join_all;
use runelink_types::UserRef;
#[cfg(unix)]
use tokio::signal::unix;
use tokio::{task::JoinHandle, time};
use uuid::Uuid;

use crate::{error::ApiError, state::AppState};

pub mod cli;
mod receive;

/// How long to wait before trying again after something failed.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long to wait for signal-cli and its last events when this host stops.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// How this host connects to Signal.
#[derive(Clone, Debug)]
pub struct SignalConfig {
    /// The person whose Signal account it is, on their home host.
    pub user: UserRef,
    pub cli: cli::Config,
}

/// A connection to Signal, shared by everything that uses it.
#[derive(Debug)]
pub struct Signal {
    pub config: SignalConfig,
    cli: cli::Client,
}

impl Signal {
    pub fn new(config: SignalConfig) -> reqwest::Result<Self> {
        Ok(Self {
            cli: cli::Client::new(config.cli.port)?,
            config,
        })
    }
}

/// An account's ID, which Signal calls an ACI.
pub type Aci = Uuid;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("{0}")]
    Cli(#[from] cli::Error),
    #[error("{0}")]
    Host(#[from] ApiError),
}

type Result<T> = std::result::Result<T, Error>;

/// Runs signal-cli and keeps this host in step with it, for as long as the
/// host runs.
pub async fn run(state: AppState, signal: Arc<Signal>) {
    tokio::join!(
        cli::run_process(&signal.config.cli, &signal.cli),
        receive::run(&state, &signal),
    );
}

/// Once this process is asked to stop, stops signal-cli first, which would
/// otherwise go on without it, and then applies what that still had.
pub async fn stop_with_process(running: Vec<(Arc<Signal>, JoinHandle<()>)>) {
    #[cfg(unix)]
    let asked = async {
        match unix::signal(unix::SignalKind::terminate()) {
            Ok(mut terminations) => _ = terminations.recv().await,
            Err(_) => std::future::pending().await,
        }
    };
    #[cfg(not(unix))]
    let asked = std::future::pending::<()>();
    tokio::select! {
        () = asked => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    log::info!("Stopping signal-cli");
    for (signal, _) in &running {
        signal.cli.stop();
    }
    let runs = running.into_iter().map(|(_, run)| run);
    let _ = time::timeout(STOP_TIMEOUT, join_all(runs)).await;
    std::process::exit(0);
}
