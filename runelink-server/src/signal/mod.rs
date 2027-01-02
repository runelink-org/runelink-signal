//! Connects this host to one person's Signal account.
//!
//! [`cli`] runs signal-cli and is the only part that knows about it, so that
//! something else could take its place. The rest works with this host's own
//! types and stores everything in its database:
//!
//! - [`conversations`] mirrors the person's contacts and groups.
//! - [`link`](mod@link) links the account.
//! - [`changes`] starts chats and changes groups in Signal.
//! - [`receive`] applies what happens in Signal, in order, for which
//!   [`messages`] has the messages, and [`reading`] what was read on the phone.
//! - [`outbox`] sends what the person does here.
//! - [`files`] moves files between signal-cli and this host's storage.
//! - [`typing`] passes on who is typing, both ways.
//! - [`notices`] is what this host itself tells the person, and [`safety`]
//!   asks them about safety numbers that changed.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::future::join_all;
#[cfg(unix)]
use tokio::signal::unix;
use tokio::{
    sync::{Notify, mpsc},
    task::JoinHandle,
    time::{self, Instant},
};
use uuid::Uuid;

use crate::{db::DbPool, error::ApiError, queries, state::AppState};

pub mod changes;
pub mod cli;
mod config;
mod conversations;
mod files;
mod link;
mod markdown;
mod messages;
mod notices;
mod outbox;
mod reading;
mod receive;
mod safety;
mod typing;

pub use config::{RawSignalConfig, SignalConfig};
pub use link::link;
pub use messages::Import;
pub use outbox::{record, record_reaction, replace_reactions};

/// How long to wait before trying again after something failed.
const RETRY_DELAY: Duration = Duration::from_secs(2);

/// How long to wait for signal-cli and its last events when this host stops.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

/// A connection to Signal, shared by everything that uses it.
#[derive(Debug)]
pub struct Signal {
    pub config: SignalConfig,
    cli: cli::Client,
    /// Whether signal-cli has the account, and what happens in Signal arrives.
    connected: AtomicBool,
    /// Held while chats are created, which must not happen twice at once.
    creating: tokio::sync::Mutex<()>,
    /// Told when a new message will disappear.
    expirations: Notify,
    /// When the person was told things that others can cause.
    told: Mutex<Vec<Instant>>,
    /// Told when the person started or stopped typing.
    pub typing: Notify,
}

impl Signal {
    pub fn new(config: SignalConfig) -> reqwest::Result<Self> {
        Ok(Self {
            cli: cli::Client::new(config.cli.port)?,
            connected: AtomicBool::new(false),
            creating: tokio::sync::Mutex::default(),
            expirations: Notify::new(),
            told: Mutex::default(),
            typing: Notify::new(),
            config,
        })
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    fn set_connected(&self, connected: bool) {
        self.connected.store(connected, Ordering::Relaxed);
        self.config.outbox.notify_one();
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

/// Check that the config still names the person whose account this host was
/// linked to, as someone else would otherwise get into their conversations.
pub async fn check_user(
    pool: &DbPool,
    config: &SignalConfig,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    match queries::signal::find_user(pool).await? {
        Some(user) if user != config.user => Err(format!(
            "This host was linked to the Signal account of {user}, so \
             signal.user can't be {} now. For someone else, start over with a \
             new database and data_dir.",
            config.user
        )
        .into()),
        _ => Ok(()),
    }
}

/// Cuts off a text that is too long, and ends it with a note about that.
fn shorten(text: String, max_chars: usize, note: &str) -> String {
    if text.chars().count() <= max_chars {
        return text;
    }
    let kept = max_chars - note.chars().count();
    text.chars().take(kept).chain(note.chars()).collect()
}

/// Runs signal-cli and keeps this host in step with it, for as long as the
/// host runs.
pub async fn run(state: AppState, signal: Arc<Signal>) {
    while let Err(error) = notices::create_user(&state).await {
        log::error!("Couldn't create the user for notices: {error}");
        tokio::time::sleep(RETRY_DELAY).await;
    }
    let (typing, typing_changes) = mpsc::unbounded_channel();
    // Until signal-cli is stopped for good, and what it still had is applied
    tokio::select! {
        _ = async {
            tokio::join!(
                cli::run_process(&signal.config.cli, &signal.cli),
                receive::run(&state, &signal, &typing),
            )
        } => {}
        _ = async {
            tokio::join!(
                outbox::run(&state, &signal),
                messages::expire(&state, &signal),
                typing::show(&state, typing_changes),
                typing::tell(&state, &signal),
            )
        } => {}
    }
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
