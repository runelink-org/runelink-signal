//! Sends what the person does here to Signal.
//!
//! The channel actor stores what to send along with the change itself, so that
//! neither exists without the other, and nobody waits for Signal. This then
//! sends it, one at a time and in order. Nothing is sent again unless it surely
//! wasn't sent, since a message that arrives twice can't be explained to
//! others, while the person can be told about one that may be missing.

use runelink_types::{
    dm_channel::DmChannelId,
    message::{Message, MessageId},
    reaction::ReactionChange,
};
use sqlx::PgConnection;
use time::{Duration, OffsetDateTime};
use tokio::time::{sleep, timeout};

use super::{
    Aci, RETRY_DELAY, Result, Signal,
    cli::{NewText, Outcome, Version},
    files, notices, safety,
};
use crate::{
    error::{ApiError, ApiResult},
    queries::{
        self,
        signal::{OutboxItem, OutboxKind},
    },
    state::AppState,
};

/// For how long, and how often, Signal's apps accept changes to a message.
const MAX_CHANGE_AGE: Duration = Duration::DAY;
const MAX_VERSIONS: usize = 11;

/// The largest file that Signal's apps take. All files of a message together
/// can't be larger either, as other messages wait while it is sent.
const MAX_TOTAL_FILE_BYTES: u64 = 100 * 1024 * 1024;

const STOPPED: &str = "someone else may have this contact's phone number now";

/// How often to look for something to send without being told.
const CHECK_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

fn refuse<T>(reason: impl Into<String>) -> ApiResult<T> {
    Err(ApiError::BadRequest(reason.into()))
}

/// Refuse to send anything in a DM channel whose chat can't get it.
async fn check_conversation(
    conn: &mut PgConnection,
    dm_channel_id: DmChannelId,
) -> ApiResult<()> {
    let Some(conversation) =
        queries::signal::find_conversation(conn, dm_channel_id).await?
    else {
        return refuse("Nobody reads messages in this DM channel");
    };
    if let Some(refusal) = conversation.refusal {
        return refuse(refusal);
    }
    if conversation.is_stopped {
        return refuse(format!("Nothing is sent here, since {STOPPED}"));
    }
    Ok(())
}

/// A change to someone's reaction to a message, after the removals of their
/// other ones. In Signal, each person has one reaction to a message, which
/// another one replaces. Whichever one it says is gone, none is left.
pub async fn replace_reactions(
    conn: &mut PgConnection,
    message_id: MessageId,
    change: &ReactionChange,
) -> ApiResult<Vec<ReactionChange>> {
    let user = Some(&change.user_ref);
    let ids = [message_id.as_uuid()];
    let reactions = queries::reactions::get(conn, &ids, user).await?;
    let own = reactions.into_values().flat_map(|reactions| reactions.own);
    let others = own.filter(|emoji| *emoji != change.emoji);
    Ok(others
        .map(|emoji| ReactionChange {
            emoji,
            reacted: false,
            ..change.clone()
        })
        .chain([change.clone()])
        .collect())
}

/// Store what to tell Signal about a reaction that the person just added or
/// removed in a DM channel, or refuse it.
pub async fn record_reaction(
    conn: &mut PgConnection,
    dm_channel_id: DmChannelId,
    message_id: MessageId,
    change: &ReactionChange,
) -> ApiResult<()> {
    check_conversation(conn, dm_channel_id).await?;
    let versions =
        queries::signal::get_versions(&mut *conn, message_id).await?;
    if versions.is_empty() {
        // Such as if sending it failed after the person reacted
        if !change.reacted {
            return Ok(());
        }
        return refuse("Signal doesn't have this message");
    }
    let now = unix_millis(OffsetDateTime::now_utc());
    queries::signal::replace_reaction(&mut *conn, message_id, now).await?;
    let kind = if change.reacted {
        OutboxKind::React
    } else {
        OutboxKind::Unreact
    };
    queries::signal::insert_outbox(conn, message_id, kind, Some(&change.emoji))
        .await
}

/// Store what to tell Signal about a change that the person just made to a
/// message in a DM channel, or refuse it.
pub async fn record(
    conn: &mut PgConnection,
    dm_channel_id: DmChannelId,
    kind: OutboxKind,
    message: &Message,
) -> ApiResult<()> {
    check_conversation(conn, dm_channel_id).await?;
    if kind == OutboxKind::Send
        && (message.profile.is_some() || message.displayed_created_at.is_some())
    {
        return refuse(
            "Signal shows your own name and when you sent it, so a message \
             can't have others here",
        );
    }
    let has_files = !message.attachments.is_empty();
    if kind == OutboxKind::Send
        && message.attachments.iter().map(|it| it.size).sum::<u64>()
            > MAX_TOTAL_FILE_BYTES
    {
        return refuse(
            "A message in Signal can only have files of up to 100 MiB in total",
        );
    }
    if kind == OutboxKind::Send && replies_to_notice(message) {
        // Only for this host, so Signal never gets it
        let is_confirmation = message.content.body().is_some_and(|body| {
            body.trim().eq_ignore_ascii_case(safety::CONFIRMATION)
        });
        if let Some(notice) = message.reply_to
            && is_confirmation
            && queries::signal::confirm_new_key(&mut *conn, notice).await?
        {
            return Ok(());
        }
        return refuse(
            "Nobody gets replies to these. Only reply \"trust\" to the latest \
             message about a safety number that changed.",
        );
    }
    if kind == OutboxKind::Send {
        let now = unix_millis(OffsetDateTime::now_utc());
        queries::signal::insert_own_message(
            &mut *conn,
            dm_channel_id,
            message.id,
            now,
        )
        .await?;
        if has_files {
            queries::signal::set_rewritten(&mut *conn, message.id).await?;
        }
    } else {
        if kind == OutboxKind::Delete
            && queries::signal::is_unsent(&mut *conn, message.id).await?
        {
            return queries::signal::forget_message(conn, message.id).await;
        }
        let versions =
            queries::signal::get_versions(&mut *conn, message.id).await?;
        // Not when it arrived here, which can be much later
        let oldest = OffsetDateTime::now_utc() - MAX_CHANGE_AGE;
        let is_recent = versions
            .first()
            .is_some_and(|first| first.sent_at > unix_millis(oldest));
        match kind {
            // Only this host has it, such as if sending it failed
            OutboxKind::Delete if versions.is_empty() => return Ok(()),
            _ if versions.is_empty() => {
                return refuse(
                    "This message wasn't sent, so send a new one instead",
                );
            }
            OutboxKind::Delete if !is_recent => {
                return refuse(
                    "Signal only deletes messages for everyone within a day",
                );
            }
            OutboxKind::Edit if !is_recent => {
                return refuse("Signal only allows edits within a day");
            }
            OutboxKind::Edit if versions.len() >= MAX_VERSIONS => {
                return refuse("Signal only allows ten edits of a message");
            }
            // The edit can add files or remove them all
            OutboxKind::Edit
                if has_files
                    || queries::signal::is_rewritten(
                        &mut *conn, message.id,
                    )
                    .await? =>
            {
                return refuse(
                    "Messages with files, or with something that this host \
                     added, such as names, can only be edited on your phone",
                );
            }
            _ => {}
        }
    }
    let body = match kind {
        OutboxKind::Delete => None,
        _ => message.content.body(),
    };
    queries::signal::insert_outbox(conn, message.id, kind, body).await
}

fn replies_to_notice(message: &Message) -> bool {
    message
        .reply_preview
        .as_ref()
        .and_then(|replied| replied.author.as_ref())
        .is_some_and(|author| notices::is_author(author, &message.host))
}

/// Sends what is in the outbox, for as long as the host runs.
pub(super) async fn run(state: &AppState, signal: &Signal) {
    loop {
        files::clear_outgoing(signal);
        match send_next(state, signal).await {
            Ok(true) => {}
            // A request that was dropped halfway tells nobody, and nor does
            // a message that waited for too long
            Ok(false) => {
                let _ =
                    timeout(CHECK_INTERVAL, signal.config.outbox.notified())
                        .await;
            }
            Err(error) => {
                log::warn!("Couldn't send to Signal: {error}");
                sleep(RETRY_DELAY).await;
            }
        }
    }
}

/// Returns whether there was anything to send.
async fn send_next(state: &AppState, signal: &Signal) -> Result<bool> {
    let pool = &state.db_pool;
    let Some(account) = queries::signal::find_account(pool).await? else {
        return Ok(false);
    };
    // Before what is to be sent then
    if signal.is_connected()
        && safety::trust_next(state, signal, account.aci).await?
    {
        return Ok(true);
    }
    let Some(item) = queries::signal::next_in_outbox(pool).await? else {
        return Ok(false);
    };
    // Nothing else sends, so it was interrupted
    if item.is_sending {
        finish(state, signal, &item, Outcome::Unknown).await?;
        return Ok(true);
    }
    let refusal = if item.is_expired {
        Some(match item.kind {
            OutboxKind::Send => {
                "it waited for over an hour, so send it again if you still \
                 want to"
            }
            _ => "it waited for over a day, so make it on your phone",
        })
    } else {
        item.is_stopped.then_some(STOPPED)
    };
    if let Some(reason) = refusal {
        finish(state, signal, &item, Outcome::Refused(reason)).await?;
        return Ok(true);
    }
    // signal-cli may not have loaded the account, and then must not be asked to
    // use it
    if !signal.is_connected() {
        return Ok(false);
    }
    // It may have been cancelled in between
    if !queries::signal::set_sending(pool, item.id, true).await? {
        return Ok(true);
    }
    match send(state, signal, account.aci, &item).await {
        Ok(outcome) => {
            let is_clean = matches!(outcome, Outcome::Sent { missed: 0, .. });
            finish(state, signal, &item, outcome).await?;
            // If that is why, or else checked again later
            if !is_clean
                && let Err(error) =
                    safety::check(state, signal, account.aci).await
            {
                log::warn!("Couldn't check safety numbers: {error}");
            }
        }
        // Nothing was sent, as only getting there failed
        Err(error) => {
            queries::signal::set_sending(pool, item.id, false).await?;
            return Err(error);
        }
    }
    Ok(true)
}

/// Fails only if nothing was sent.
async fn send(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    item: &OutboxItem,
) -> Result<Outcome> {
    let mut conn = state.db_pool.acquire().await.map_err(ApiError::from)?;
    let versions =
        queries::signal::get_versions(&mut *conn, item.message_id).await?;
    let Some(latest) = versions.last().copied() else {
        return Ok(Outcome::Refused("it changes a message that wasn't sent"));
    };
    let Some(text) = &item.body else {
        drop(conn);
        return Ok(signal.cli.delete(aci, &item.chat, latest.sent_at).await?);
    };
    if item.is_reaction() {
        drop(conn);
        let remove = item.kind == OutboxKind::Unreact;
        let reacted = signal
            .cli
            .react(aci, &item.chat, latest, text, remove)
            .await;
        return Ok(reacted?);
    }
    let host = state.config.public_host();
    let message =
        queries::messages::get_by_id(&mut *conn, host, item.message_id).await?;
    let mut quote = None;
    if let Some(quoted_id) = message.reply_to {
        // Nothing if Signal doesn't have it
        let versions =
            queries::signal::get_versions(&mut *conn, quoted_id).await?;
        quote = versions.last().copied();
    }
    drop(conn);
    let attachments = &message.attachments;
    // Trying again would keep others waiting
    let Ok(files) = files::export(state, signal, attachments).await else {
        return Ok(Outcome::Refused("its files couldn't be read"));
    };
    let version = match item.kind {
        OutboxKind::Send => {
            // signal-cli only takes times in the past, and it was now
            let wait =
                latest.sent_at + 1 - unix_millis(OffsetDateTime::now_utc());
            if let Ok(wait @ 1..) = u64::try_from(wait) {
                let wait = std::time::Duration::from_millis(wait);
                sleep(wait).await;
            }
            Version::First {
                sent_at: latest.sent_at,
            }
        }
        _ => Version::Next {
            replaces: latest.sent_at,
        },
    };
    let new = NewText {
        chat: &item.chat,
        text,
        files: &files,
        file_bytes: attachments.iter().map(|it| it.size).sum(),
        quote,
        version,
    };
    Ok(signal.cli.send(aci, new).await?)
}

/// Tell the person if something went wrong, and forget what was to be sent.
async fn finish(
    state: &AppState,
    signal: &Signal,
    item: &OutboxItem,
    outcome: Outcome,
) -> Result<()> {
    let subject = match item.kind {
        OutboxKind::Send => "This message",
        OutboxKind::Edit => "The edit of this message",
        OutboxKind::Delete => "The deletion of this message",
        OutboxKind::React => "Your reaction to this message",
        OutboxKind::Unreact => "The removal of your reaction to this message",
    };
    let notice = match &outcome {
        Outcome::Sent { missed: 0, .. } => None,
        // Not worth a message each time
        Outcome::Sent { .. } if item.is_reaction() => None,
        Outcome::Sent { missed, total, .. } => Some(format!(
            "{subject} didn't reach {missed} of {total} people."
        )),
        Outcome::Refused(reason) => {
            Some(format!("{subject} wasn't sent: {reason}."))
        }
        Outcome::Misdirected => Some(format!(
            "{subject} may have gone to another Signal account that has this \
             contact's phone number now. That may be someone else, so nothing \
             more is sent here. If it is them, write to their new account."
        )),
        Outcome::Unknown => Some(format!(
            "{subject} may not have been sent. Check on your phone before you \
             try again."
        )),
    };
    if let Some(body) = notice {
        // With a key, so that one that was interrupted here isn't repeated
        notices::post(
            state,
            item.text_channel_id,
            body,
            Some(item.message_id),
            Some(item.id),
        )
        .await?;
    }
    let mut tx = state.db_pool.begin().await.map_err(ApiError::from)?;
    match (item.kind, outcome) {
        (OutboxKind::Send, Outcome::Refused(_)) => {
            queries::signal::forget_message(&mut tx, item.message_id).await?;
        }
        (_, Outcome::Misdirected) => {
            queries::signal::stop_conversation(&mut *tx, &item.chat).await?;
        }
        (OutboxKind::Edit, Outcome::Sent { sent_at, .. }) => {
            queries::signal::insert_own_version(
                &mut *tx,
                item.message_id,
                sent_at,
            )
            .await?;
        }
        _ => {}
    }
    let expires = item.kind == OutboxKind::Send && item.expires_in > 0;
    if expires {
        let expires_at = OffsetDateTime::now_utc()
            + Duration::seconds(item.expires_in.into());
        queries::signal::insert_expiration(
            &mut *tx,
            item.message_id,
            expires_at,
        )
        .await?;
    }
    queries::signal::delete_from_outbox(&mut *tx, item.id).await?;
    tx.commit().await.map_err(ApiError::from)?;
    if expires {
        signal.expirations.notify_one();
    }
    Ok(())
}

fn unix_millis(time: OffsetDateTime) -> i64 {
    // Fits for hundreds of millions of years
    (time.unix_timestamp_nanos() / 1_000_000) as i64
}
