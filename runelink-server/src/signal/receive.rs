//! Applies what happens in Signal to this host, one event at a time.
//!
//! signal-cli keeps its latest events in memory, so an event's ID is stored
//! only after the event is applied, and events are read from there again after
//! any interruption. An event can therefore arrive twice, but is only lost if
//! signal-cli stops before this host has applied it.

use std::time::Duration;

use tokio::{
    sync::mpsc,
    time::{self, Instant, Interval, MissedTickBehavior},
};

use super::{
    Aci, Error, RETRY_DELAY, Result, Signal,
    cli::{self, Event, count_missed},
    conversations, files, markdown, messages, notices, reading, safety, typing,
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

const SKIPPED: &str = "Something from Signal couldn't be added here. Open \
                       Signal on your phone to see it.";

/// What the person is told if signal-cli lacks the account, which looks the
/// same whether Signal can't be reached or the phone removed it.
const LOST: &str = "This host can't use your Signal account, so nothing \
                    arrives here or is sent from here. Either it can't reach \
                    Signal, which should pass, or your phone no longer has it \
                    under Linked devices, from where Signal also removes what \
                    wasn't used for 45 days. If it is gone there, run \
                    `runelink-server link-signal` where the host runs. Your \
                    messages here are kept.";
const FOUND: &str = "This host can use your Signal account again.";

/// How long signal-cli may lack the account, such as while it can't reach
/// Signal, before the person is told.
const LOST_AFTER: Duration = Duration::from_secs(60);

const SYNC_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// signal-cli only asks for someone's new key after it tells that it doesn't
/// trust it.
const NEW_KEY_DELAY: Duration = Duration::from_secs(3);

/// Receives until this host stops, after what signal-cli had left.
pub(super) async fn run(
    state: &AppState,
    signal: &Signal,
    typing: &mpsc::UnboundedSender<typing::Change>,
) {
    let mut failed = None;
    let mut missing_since = None;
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
        let received =
            receive(state, signal, typing, &mut failed, &mut missing_since)
                .await;
        signal.set_connected(false);
        if let Err(error) = received {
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
    typing: &mpsc::UnboundedSender<typing::Change>,
    failed: &mut Option<(String, u32)>,
    missing_since: &mut Option<Instant>,
) -> Result<()> {
    let Some(aci) = find_account(state, signal, missing_since).await? else {
        return Ok(());
    };
    let mut last_event_id =
        queries::signal::get_last_event_id(&state.db_pool).await?;
    let mut events = signal.cli.events(aci, last_event_id.as_deref()).await?;
    // After connecting, so that changes from now on arrive as events
    sync(state, signal, aci).await?;
    log::info!("Receiving from Signal");
    signal.set_connected(true);
    let mut checks = interval(CHECK_INTERVAL);
    let mut syncs = interval(SYNC_INTERVAL);
    let mut sweeps = interval(files::SWEEP_INTERVAL);
    loop {
        tokio::select! {
            event = events.next() => {
                let (id, event) = event?;
                let missed = count_missed(last_event_id.as_deref(), &id);
                if matches!(event, Some(Event::Untrusted)) {
                    syncs.reset_after(NEW_KEY_DELAY);
                }
                if let Some(event) = event
                    && let Err(error) = apply(state, signal, aci, typing, event).await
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
                    notices::send_some(state, signal, SKIPPED).await?;
                }
                if missed > 0 {
                    log::error!("{missed} Signal events are lost");
                    let notice = format!(
                        "{missed} things from Signal didn't arrive here, such \
                         as messages, as there were too many at once. Open \
                         Signal on your phone to see them."
                    );
                    notices::send_some(state, signal, &notice).await?;
                }
                queries::signal::set_last_event_id(&state.db_pool, &id)
                    .await?;
                last_event_id = Some(id);
            }
            // In case a change came without an event
            _ = syncs.tick() => sync(state, signal, aci).await?,
            // By now, what was downloaded before connecting was received
            _ = sweeps.tick() => files::sweep(signal).await,
            _ = checks.tick() => {
                if find_account(state, signal, missing_since).await? != Some(aci) {
                    return Ok(());
                }
            }
        }
    }
}

/// Mirrors contacts and groups. If only some of that works, the rest is tried
/// again later.
async fn sync(state: &AppState, signal: &Signal, aci: Aci) -> Result<()> {
    let synced = match conversations::sync(state, signal, aci).await {
        Ok(()) => safety::check(state, signal, aci).await,
        failed => failed,
    };
    match synced {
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
/// host was linked to is used, whatever else signal-cli has. If it lacks that
/// for a while, the person is told.
async fn find_account(
    state: &AppState,
    signal: &Signal,
    missing_since: &mut Option<Instant>,
) -> Result<Option<Aci>> {
    let pool = &state.db_pool;
    let Some(account) = queries::signal::find_account(pool).await? else {
        return Ok(None);
    };
    if signal.cli.accounts().await?.contains(&account.aci) {
        *missing_since = None;
        if account.is_lost {
            notices::send(state, signal, FOUND).await?;
            queries::signal::set_lost(pool, false).await?;
        }
        return Ok(Some(account.aci));
    }
    // It may only have been left out because Signal couldn't be reached
    if signal.cli.has_account(account.aci).await? {
        signal.cli.restart();
        return Ok(None);
    }
    let since = missing_since.get_or_insert_with(Instant::now);
    if since.elapsed() > LOST_AFTER && !account.is_lost {
        notices::send(state, signal, LOST).await?;
        queries::signal::set_lost(pool, true).await?;
        log::error!("signal-cli can't use the Signal account");
    }
    Ok(None)
}

async fn apply(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    typing: &mpsc::UnboundedSender<typing::Change>,
    event: Event,
) -> Result<()> {
    match event {
        Event::RosterChanged => sync(state, signal, aci).await,
        // Checked with the next sync
        Event::Untrusted => Ok(()),
        Event::Unaddressed => notices::send_some(state, signal, SKIPPED).await,
        Event::Undecryptable(sender) => {
            let name = match sender {
                Some(sender) => {
                    messages::name(state, signal, aci, sender).await?
                }
                None => "someone".into(),
            };
            let notice = format!(
                "Something from {} couldn't be decrypted here. Open Signal on \
                 your phone to see it.",
                markdown::escape_name(&name)
            );
            notices::send_some(state, signal, &notice).await
        }
        Event::Message(message) => {
            let sent = Target {
                author: message.author,
                sent_at: message.sent_at,
            };
            let view_once = message.view_once.clone();
            messages::receive(state, signal, aci, message).await?;
            files::discard(signal, &view_once).await;
            // Writing there on the phone reads the chat, too
            if sent.author == aci {
                reading::read(state, signal, &[sent]).await?;
            } else {
                let _ = typing.send((sent.author, None));
            }
            Ok(())
        }
        Event::Reaction(reaction) => {
            messages::react(state, signal, aci, reaction).await
        }
        Event::Read(read) => reading::read(state, signal, &read).await,
        Event::Typing { chat, who, stopped } => {
            // Someone who only starts a chat by typing has none yet
            if let Some(dm_channel) = conversations::find(state, &chat).await? {
                let channel = (!stopped).then_some(dm_channel.text_channel_id);
                let _ = typing.send((who, channel));
            }
            Ok(())
        }
        Event::Edit {
            target_sent_at,
            message,
        } => {
            let view_once = message.view_once.clone();
            messages::edit(state, signal, aci, target_sent_at, message).await?;
            files::discard(signal, &view_once).await;
            Ok(())
        }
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
