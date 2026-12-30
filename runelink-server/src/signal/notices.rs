//! What this host itself has to say, as its user `signal`.

use std::time::Duration;

use runelink_types::{
    Host, UserRef,
    channel::TextChannelId,
    message::{MessageId, MessageIdempotencyKey, NewMessage},
    user::User,
};
use tokio::time::Instant;

use super::{Result, Signal, conversations};
use crate::{auth::Authorization, error::ApiError, queries, state::AppState};

const NAME: &str = "signal";

/// How many notices the person gets in an hour about what others can cause.
const MAX_HOURLY: usize = 10;

pub(super) fn user_ref(state: &AppState) -> UserRef {
    UserRef::new(NAME.into(), state.config.public_host().clone())
}

/// Whether someone on this host is the user who tells the person things.
pub(super) fn is_author(user: &User, host: &Host) -> bool {
    user.name == NAME && user.host == *host
}

/// Create the user, which nobody can log in as, unless it exists.
pub(super) async fn create_user(state: &AppState) -> Result<()> {
    let pool = &*state.db_pool;
    let user = match queries::users::get_by_ref(pool, user_ref(state)).await {
        Ok(user) => Some(user),
        Err(ApiError::NotFound) => None,
        Err(error) => return Err(error.into()),
    };
    let display_name = "Signal".into();
    conversations::sync_user(state, NAME.into(), display_name, user.as_ref())
        .await
}

/// Tell the person something in their DM channel with the user.
pub(super) async fn send(
    state: &AppState,
    signal: &Signal,
    body: &str,
) -> Result<()> {
    let id = queries::signal::upsert_notices_dm_channel(&state.db_pool).await?;
    let author = user_ref(state);
    let dm_channel =
        conversations::get_or_create(state, signal, id, author).await?;
    post(state, dm_channel.text_channel_id, body.into(), None, None).await?;
    Ok(())
}

/// Tell the person something that others can cause over and over, unless they
/// were told a lot already.
pub(super) async fn send_some(
    state: &AppState,
    signal: &Signal,
    body: &str,
) -> Result<()> {
    {
        let mut told =
            signal.told.lock().unwrap_or_else(|told| told.into_inner());
        told.retain(|at| at.elapsed() < Duration::from_secs(60 * 60));
        if told.len() == MAX_HOURLY {
            return Ok(());
        }
        told.push(Instant::now());
    }
    send(state, signal, body).await
}

/// Tell the person something in any chat, once for each key.
pub(super) async fn post(
    state: &AppState,
    text_channel_id: TextChannelId,
    body: String,
    reply_to: Option<MessageId>,
    idempotency_key: Option<MessageIdempotencyKey>,
) -> Result<MessageId> {
    let notice = NewMessage {
        author: user_ref(state),
        body,
        reply_to,
        metadata: None,
        attachments: Vec::new(),
        idempotency_key,
        profile_id: None,
        displayed_created_at: None,
    };
    let created = state
        .actors
        .create_message(text_channel_id, notice, Authorization::host())
        .await;
    match created {
        Ok(notice) => Ok(notice.id),
        Err(ApiError::DuplicateMessage(notice)) => Ok(notice.id),
        Err(error) => Err(error.into()),
    }
}
