//! Applies what happens in Signal to this host, one event at a time.
//!
//! signal-cli keeps its latest events in memory, so an event's ID is stored
//! only after the event is applied, and events are read from there again after
//! any interruption. An event can therefore arrive twice, but is only lost if
//! signal-cli stops before this host has applied it.

use std::time::Duration;

use tokio::time::{self, Instant, Interval, MissedTickBehavior};

use super::{
    Aci, Error, RETRY_DELAY, Result, Signal,
    cli::{self, Event, count_missed},
    conversations, messages, reading,
};
use crate::{
    ops,
    queries::{self, signal::Target},
    state::AppState,
};

/// How often to check that signal-cli still has the account, since it doesn't
/// tell when the phone removes it.
const CHECK_INTERVAL: Duration = Duration::from_secs(15);

/// How often to try applying an event while nothing seems to be down.
const MAX_ATTEMPTS: u32 = 3;

/// How long to wait before checking again whether something is still down.
const OUTAGE_DELAY: Duration = Duration::from_secs(15);

const SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Receives until this host stops, after what signal-cli had left.
pub(super) async fn run(state: &AppState, signal: &Signal) {
    let mut failed = None;
    while !signal.cli.is_stopping() {
        signal.cli.wait_until_up().await;
        // Signal keeps new messages meanwhile, and signal-cli only the latest
        if !is_healthy(state, signal).await {
            log::warn!(
                "Waiting for the database and {} before receiving from Signal",
                signal.config.user.host
            );
            time::sleep(OUTAGE_DELAY).await;
            continue;
        }
        if let Err(error) = receive(state, signal, &mut failed).await {
            log::warn!("Stopped receiving from Signal: {error}");
        }
        time::sleep(RETRY_DELAY).await;
    }
}

/// Whether what every chat needs is there: the database and the person's home
/// host.
async fn is_healthy(state: &AppState, signal: &Signal) -> bool {
    let user_ref = signal.config.user.clone();
    queries::signal::find_account(&state.db_pool).await.is_ok()
        && ops::users::get_by_ref(state, user_ref).await.is_ok()
}

/// Receives events until something fails or the account is gone. The event that
/// couldn't be applied last is kept with how often that failed.
async fn receive(
    state: &AppState,
    signal: &Signal,
    failed: &mut Option<(String, u32)>,
) -> Result<()> {
    let Some(aci) = find_account(state, signal).await? else {
        return Ok(());
    };
    let mut last_event_id =
        queries::signal::get_last_event_id(&state.db_pool).await?;
    let mut events = signal.cli.events(aci, last_event_id.as_deref()).await?;
    // After connecting, so that changes from now on arrive as events
    sync(state, signal, aci).await?;
    log::info!("Receiving from Signal");
    let mut checks = interval(CHECK_INTERVAL);
    let mut syncs = interval(SYNC_INTERVAL);
    loop {
        tokio::select! {
            event = events.next() => {
                let (id, event) = event?;
                let missed = count_missed(last_event_id.as_deref(), &id);
                if missed > 0 {
                    log::error!(
                        "{missed} Signal events are lost, since signal-cli \
                         only keeps the latest"
                    );
                }
                if let Some(event) = event
                    && let Err(error) = apply(state, signal, aci, event).await
                {
                    let attempts = match failed.take() {
                        Some((last, attempts)) if last == id => attempts + 1,
                        _ => 1,
                    };
                    // Later ones wait for it, but not forever for one that
                    // can't be applied, which anyone could send
                    if attempts < MAX_ATTEMPTS
                        || is_outage(state, signal, &error).await
                    {
                        *failed = Some((id, attempts));
                        return Err(error);
                    }
                    log::error!("Skipping a Signal event: {error}");
                }
                queries::signal::set_last_event_id(&state.db_pool, &id)
                    .await?;
                last_event_id = Some(id);
            }
            // In case a change came without an event
            _ = syncs.tick() => {
                sync(state, signal, aci).await?;
            }
            _ = checks.tick() => {
                if find_account(state, signal).await? != Some(aci) {
                    return Ok(());
                }
            }
        }
    }
}

/// Mirrors contacts and groups. If only some of that works, the rest is tried
/// again later.
async fn sync(state: &AppState, signal: &Signal, aci: Aci) -> Result<()> {
    match conversations::sync(state, signal, aci).await {
        Err(error) if !is_outage(state, signal, &error).await => {
            log::error!("Couldn't mirror all contacts and groups: {error}");
            Ok(())
        }
        result => result,
    }
}

/// Whether something failed because something is down, rather than because it
/// can't work.
async fn is_outage(state: &AppState, signal: &Signal, error: &Error) -> bool {
    matches!(
        error,
        Error::Cli(cli::Error::Unreachable(_) | cli::Error::Interrupted(_))
    ) || !is_healthy(state, signal).await
}

/// Ticks after each period, but not at once.
fn interval(period: Duration) -> Interval {
    let mut interval = time::interval_at(Instant::now() + period, period);
    interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
    interval
}

/// The account to receive for, if signal-cli has it. Only the one that this
/// host was linked to is used, whatever else signal-cli has.
async fn find_account(
    state: &AppState,
    signal: &Signal,
) -> Result<Option<Aci>> {
    let Some(aci) = queries::signal::find_account(&state.db_pool).await? else {
        return Ok(None);
    };
    if signal.cli.accounts().await?.contains(&aci) {
        return Ok(Some(aci));
    }
    // It may only have been left out because Signal couldn't be reached
    if signal.cli.has_account(aci).await? {
        signal.cli.restart();
    }
    Ok(None)
}

async fn apply(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    event: Event,
) -> Result<()> {
    match event {
        Event::RosterChanged => sync(state, signal, aci).await,
        Event::Message(message) => {
            let sent = Target {
                author: message.author,
                sent_at: message.sent_at,
            };
            messages::receive(state, signal, aci, message).await?;
            // Writing there on the phone reads the chat, too
            if sent.author == aci {
                reading::read(state, signal, &[sent]).await?;
            }
            Ok(())
        }
        Event::Read(read) => reading::read(state, signal, &read).await,
        Event::Edit {
            target_sent_at,
            message,
        } => messages::edit(state, signal, aci, target_sent_at, message).await,
        Event::Delete {
            chat,
            by,
            author,
            target_sent_at,
        } => {
            messages::delete(
                state,
                signal,
                aci,
                chat,
                by,
                author,
                target_sent_at,
            )
            .await
        }
    }
}
