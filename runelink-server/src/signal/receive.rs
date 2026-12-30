//! Applies what happens in Signal to this host, one event at a time.
//!
//! signal-cli keeps its latest events in memory, so an event's ID is stored
//! only after the event is applied, and events are read from there again after
//! any interruption. An event can therefore arrive twice, but is only lost if
//! signal-cli stops before this host has applied it.

use std::time::Duration;

use tokio::time::{self, Instant, Interval, MissedTickBehavior};

use super::{
    Aci, RETRY_DELAY, Result, Signal,
    cli::{Event, count_missed},
    conversations,
};
use crate::{queries, state::AppState};

/// How often to check that signal-cli still has the account, since it doesn't
/// tell when the phone removes it.
const CHECK_INTERVAL: Duration = Duration::from_secs(15);

const SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Receives until this host stops, after what signal-cli had left.
pub(super) async fn run(state: &AppState, signal: &Signal) {
    while !signal.cli.is_stopping() {
        signal.cli.wait_until_up().await;
        if let Err(error) = receive(state, signal).await {
            log::warn!("Stopped receiving from Signal: {error}");
        }
        time::sleep(RETRY_DELAY).await;
    }
}

/// Receives events until something fails or the account is gone.
async fn receive(state: &AppState, signal: &Signal) -> Result<()> {
    let Some(aci) = find_account(state, signal).await? else {
        return Ok(());
    };
    let mut last_event_id =
        queries::signal::get_last_event_id(&state.db_pool).await?;
    let mut events = signal.cli.events(aci, last_event_id.as_deref()).await?;
    // After connecting, so that changes from now on arrive as events
    conversations::sync(state, signal, aci).await?;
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
                if let Some(event) = event {
                    apply(state, signal, aci, event).await?;
                }
                queries::signal::set_last_event_id(&state.db_pool, &id)
                    .await?;
                last_event_id = Some(id);
            }
            // In case a change came without an event
            _ = syncs.tick() => {
                conversations::sync(state, signal, aci).await?;
            }
            _ = checks.tick() => {
                if find_account(state, signal).await? != Some(aci) {
                    return Ok(());
                }
            }
        }
    }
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
        queries::signal::set_missing(&state.db_pool, false).await?;
        return Ok(Some(aci));
    }
    // It may only have been left out because Signal couldn't be reached
    if signal.cli.has_account(aci).await? {
        signal.cli.restart();
        return Ok(None);
    }
    queries::signal::set_missing(&state.db_pool, true).await?;
    Ok(None)
}

async fn apply(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    event: Event,
) -> Result<()> {
    match event {
        Event::RosterChanged => conversations::sync(state, signal, aci).await,
    }
}
