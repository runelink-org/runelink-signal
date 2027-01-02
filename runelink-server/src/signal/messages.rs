//! Applies messages from Signal, along with their edits, deletions, and
//! reactions.
//!
//! Signal names a message by its author and the time it was sent. Storing that
//! along with the message is what keeps one that arrives twice from appearing
//! twice, and lets later edits, deletions, reactions, and replies find it.

use std::collections::HashMap;

use runelink_types::{
    Message as StoredMessage, UserRef,
    dm_channel::{DmChannel, DmChannelRole},
    message::{MessageContent, MessageId, MessageUpdate, NewMessage},
    reaction::ReactionChange,
};
use sqlx::PgConnection;
use time::{Duration, OffsetDateTime};

use super::{
    Aci, Result, Signal,
    cli::{Message, Reaction, Text},
    conversations::{self, user_ref},
    files, markdown, shorten,
};
use crate::{
    auth::Authorization,
    error::{ApiError, ApiResult},
    ops,
    queries::{
        self,
        signal::{Chat, MessageKey},
    },
    state::AppState,
};

const MAX_BODY_CHARS: usize = 10_000;

/// How long after a deletion the message can still arrive.
const LATE_FOR: Duration = Duration::days(2);

const CUT_OFF: &str = "\n[Cut off: open Signal to read all of it]";

/// Where a change to a message came from, which is stored along with it.
#[derive(Debug)]
pub struct Import {
    /// How Signal names the message from now on.
    keys: Vec<MessageKey>,
    /// Whether it is stored with something else than Signal has, or with files.
    is_rewritten: bool,
    expires_at: Option<OffsetDateTime>,
}

impl Import {
    fn new(keys: Vec<MessageKey>, message: &Message, body: &str) -> Self {
        // Counted from arrival, since when it was read isn't known
        let expires_at = (message.expires_in > 0).then(|| {
            OffsetDateTime::now_utc()
                + Duration::seconds(message.expires_in.into())
        });
        Self {
            keys,
            is_rewritten: body != message.text.body
                || !message.files.is_empty(),
            expires_at,
        }
    }

    pub async fn store(
        &self,
        conn: &mut PgConnection,
        message_id: MessageId,
    ) -> ApiResult<()> {
        for key in &self.keys {
            queries::signal::insert_message(&mut *conn, *key, Some(message_id))
                .await?;
        }
        if self.is_rewritten {
            queries::signal::set_rewritten(&mut *conn, message_id).await?;
        }
        if let Some(expires_at) = self.expires_at {
            queries::signal::insert_expiration(conn, message_id, expires_at)
                .await?;
        }
        Ok(())
    }
}

pub(super) async fn receive(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    message: Message,
) -> Result<()> {
    let Some(dm_channel) =
        conversations::get(state, signal, aci, &message.chat).await?
    else {
        return Ok(());
    };
    let key = MessageKey {
        dm_channel_id: dm_channel.id,
        author_aci: message.author,
        sent_at: message.sent_at,
    };
    if queries::signal::find_message(&state.db_pool, key)
        .await?
        .is_none()
    {
        create(state, signal, aci, &dm_channel, vec![key], message).await?;
    }
    Ok(())
}

pub(super) async fn edit(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    target_sent_at: i64,
    message: Message,
) -> Result<()> {
    if target_sent_at == message.sent_at
        || !may_write(signal, aci, &message.chat, message.author).await?
    {
        log::warn!("Skipping a Signal edit that isn't allowed");
        return Ok(());
    }
    let Some(dm_channel) =
        conversations::get(state, signal, aci, &message.chat).await?
    else {
        return Ok(());
    };
    let key = MessageKey {
        dm_channel_id: dm_channel.id,
        author_aci: message.author,
        sent_at: message.sent_at,
    };
    let target = MessageKey {
        sent_at: target_sent_at,
        ..key
    };
    let pool = &state.db_pool;
    let edited = queries::signal::find_message(pool, target).await?;
    if let Some(known) = queries::signal::find_message(pool, key).await? {
        // An earlier version that arrives late still names the message
        if edited.is_none() {
            queries::signal::insert_message(&**pool, target, known).await?;
        }
        return Ok(());
    }
    match edited {
        // Either it was sent before this host had the account, or it arrives
        // later, and is then already there
        None => {
            let keys = vec![target, key];
            create(state, signal, aci, &dm_channel, keys, message).await
        }
        Some(None) => {
            Ok(queries::signal::insert_message(&**pool, key, None).await?)
        }
        Some(Some(message_id)) => {
            update(state, aci, signal, &dm_channel, message_id, key, message)
                .await
        }
    }
}

/// Whether someone may write in a chat. signal-cli checks that for messages,
/// but not for edits.
async fn may_write(
    signal: &Signal,
    aci: Aci,
    chat: &Chat,
    author: Aci,
) -> Result<bool> {
    let Chat::Group(id) = chat else {
        return Ok(true);
    };
    if author == aci {
        return Ok(true);
    }
    let groups = signal.cli.groups(aci).await?;
    let group = groups.iter().find(|group| group.id == *id);
    Ok(
        match group.and_then(|group| Some((group, group.role(author)?))) {
            Some((_, DmChannelRole::Admin)) => true,
            Some((group, DmChannelRole::Member)) => !group.only_admins_send,
            None => false,
        },
    )
}

pub(super) async fn delete(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    chat: Chat,
    by: Aci,
    author: Aci,
    target_sent_at: i64,
) -> Result<()> {
    // Without a chat, there is nothing to delete
    let Some(dm_channel) = conversations::find(state, &chat).await? else {
        return Ok(());
    };
    if by != author {
        let role = queries::dm_channels::find_role(
            &*state.db_pool,
            dm_channel.id,
            &user(state, signal, aci, by),
        )
        .await?;
        if role != Some(DmChannelRole::Admin) {
            log::warn!("Someone who isn't an admin tried to delete a message");
            return Ok(());
        }
    }
    let target = MessageKey {
        dm_channel_id: dm_channel.id,
        author_aci: author,
        sent_at: target_sent_at,
    };
    match queries::signal::find_message(&state.db_pool, target).await? {
        Some(Some(message_id)) => {
            state
                .actors
                .delete_message(
                    dm_channel.text_channel_id,
                    message_id,
                    Authorization::host(),
                )
                .await?;
        }
        Some(None) => {}
        // Remembered for a while in case it arrives later
        None => {
            let now = OffsetDateTime::now_utc();
            let oldest = (now - LATE_FOR).unix_timestamp() * 1000;
            if target_sent_at >= oldest {
                let pool = &*state.db_pool;
                queries::signal::forget_deletions(pool, oldest).await?;
                queries::signal::insert_message(pool, target, None).await?;
            }
        }
    }
    Ok(())
}

/// Apply a reaction, unless this host doesn't have the message, such as one
/// from before it had the account.
pub(super) async fn react(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    reaction: Reaction,
) -> Result<()> {
    let Reaction {
        chat, by, target, ..
    } = reaction;
    let Some(dm_channel) = conversations::find(state, &chat).await? else {
        return Ok(());
    };
    let key = MessageKey {
        dm_channel_id: dm_channel.id,
        author_aci: target.author,
        sent_at: target.sent_at,
    };
    let pool = &state.db_pool;
    let Some(Some(message_id)) =
        queries::signal::find_message(pool, key).await?
    else {
        return Ok(());
    };
    if by == aci {
        // One from here can get to Signal before this gets here. If this is the
        // later one, Signal then keeps the wrong one, which is rare.
        let mut conn = pool.acquire().await.map_err(ApiError::from)?;
        let is_latest = queries::signal::replace_reaction(
            &mut conn,
            message_id,
            reaction.sent_at,
        )
        .await?;
        if !is_latest {
            return Ok(());
        }
    } else {
        conversations::create_user(state, signal, aci, by).await?;
    }
    let emoji = ops::reactions::parse_any_emoji(&reaction.emoji);
    let mut change = ReactionChange {
        user_ref: user(state, signal, aci, by),
        reacted: !reaction.is_removal && emoji.is_ok(),
        emoji: emoji.unwrap_or_default().into(),
    };
    let set = async |change| {
        state
            .actors
            .set_reaction(
                dm_channel.text_channel_id,
                message_id,
                change,
                Authorization::host(),
            )
            .await
    };
    let mut result = set(change.clone()).await;
    if change.reacted && matches!(result, Err(ApiError::Conflict(_))) {
        // There are too many different ones, but their earlier one is gone
        change.reacted = false;
        result = set(change).await;
    }
    match result {
        // It was deleted
        Err(ApiError::Conflict(_)) => Ok(()),
        result => Ok(result.map(drop)?),
    }
}

async fn create(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    dm_channel: &DmChannel,
    keys: Vec<MessageKey>,
    message: Message,
) -> Result<()> {
    if message.author != aci {
        conversations::create_user(state, signal, aci, message.author).await?;
    }
    let author = user(state, signal, aci, message.author);
    let text_channel_id = dm_channel.text_channel_id;
    let (attachments, missing) =
        files::import(state, signal, text_channel_id, &author, &message.files)
            .await;
    let (reply_to, body) =
        content(state, signal, aci, dm_channel, &message, missing).await?;
    let import = Import::new(keys, &message, &body);
    let expires = import.expires_at.is_some();
    let sent_at = i128::from(message.sent_at.max(0)) * 1_000_000;
    let now = OffsetDateTime::now_utc();
    // Not past now, as other people's clocks aren't trusted
    let sent_at = OffsetDateTime::from_unix_timestamp_nanos(sent_at)
        .map_or(now, |sent_at| sent_at.min(now));
    let new_message = NewMessage {
        author,
        body,
        reply_to,
        metadata: None,
        attachments,
        idempotency_key: None,
        profile_id: None,
        displayed_created_at: Some(sent_at),
    };
    state
        .actors
        .import_message(text_channel_id, new_message, import)
        .await?;
    if expires {
        signal.expirations.notify_one();
    }
    Ok(())
}

async fn update(
    state: &AppState,
    aci: Aci,
    signal: &Signal,
    dm_channel: &DmChannel,
    message_id: MessageId,
    key: MessageKey,
    message: Message,
) -> Result<()> {
    let pool = &state.db_pool;
    // An edit has the files again, but doesn't change them
    let stored = find(state, message_id).await?.attachments.len();
    let missing = message.files.iter().skip(stored);
    let missing = missing.map(|file| file.placeholder).collect();
    let (_, body) =
        content(state, signal, aci, dm_channel, &message, missing).await?;
    let latest = queries::signal::latest_version(pool, message_id).await?;
    loop {
        let stored = find(state, message_id).await?;
        let is_deleted =
            matches!(stored.content, MessageContent::Deleted { .. });
        // An older edit that arrives late changes nothing
        if is_deleted || latest.is_some_and(|latest| latest > key.sent_at) {
            let id = Some(message_id);
            queries::signal::insert_message(&**pool, key, id).await?;
            return Ok(());
        }
        let update = MessageUpdate {
            body: Some(body.clone()),
            metadata: None,
            attachments: None,
            expected_updated_at: stored.updated_at,
        };
        let edited = state
            .actors
            .import_edit(
                dm_channel.text_channel_id,
                message_id,
                update,
                Import::new(vec![key], &message, &body),
            )
            .await;
        match edited {
            // It changed here in between
            Err(ApiError::Conflict(_)) => {}
            edited => {
                edited?;
                signal.expirations.notify_one();
                return Ok(());
            }
        }
    }
}

async fn find(
    state: &AppState,
    message_id: MessageId,
) -> ApiResult<StoredMessage> {
    let mut conn = state.db_pool.acquire().await?;
    let host = state.config.public_host();
    queries::messages::get_by_id(&mut *conn, host, message_id).await
}

/// Which message it replies to, and its text, in which a quote of a message
/// that this host doesn't have comes first, and lines for what is `missing`
/// last.
async fn content(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    dm_channel: &DmChannel,
    message: &Message,
    missing: Vec<&'static str>,
) -> Result<(Option<MessageId>, String)> {
    let mut mentioned = message.text.mentioned().collect::<Vec<_>>();
    let mut reply_to = None;
    if let Some(quote) = &message.quote {
        let key = MessageKey {
            dm_channel_id: dm_channel.id,
            author_aci: quote.author,
            sent_at: quote.sent_at,
        };
        reply_to = queries::signal::find_message(&state.db_pool, key)
            .await?
            .flatten();
        mentioned.push(quote.author);
        mentioned.extend(quote.text.mentioned());
    }
    let names = names(state, signal, aci, mentioned).await?;
    let text = |text: &Text, is_own: bool| {
        // PostgreSQL has no text with this character
        text.with_names(&names, is_own).replace('\0', "")
    };
    let mut lines = vec![text(&message.text, message.author == aci)];
    lines.retain(|text| !text.trim().is_empty());
    let placeholders = message.placeholders.iter().chain(&missing);
    lines.extend(placeholders.map(|line| line.to_string()));
    let mut body = lines.join("\n");
    if let Some(quote) = &message.quote
        && reply_to.is_none()
    {
        let author = names.get(&quote.author).map_or("Someone", |name| name);
        // Whoever replies can quote anything
        let quoted = format!(
            "[Original message not found]\n{}: {}",
            markdown::escape_name(author),
            text(&quote.text, false)
        );
        let quoted = quoted
            .lines()
            .map(|line| format!("> {line}\n"))
            .collect::<String>();
        body = format!("{quoted}\n{body}");
    }
    Ok((reply_to, shorten(body, MAX_BODY_CHARS, CUT_OFF)))
}

pub(super) async fn name(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    person: Aci,
) -> Result<String> {
    let mut names = names(state, signal, aci, vec![person]).await?;
    Ok(names.remove(&person).unwrap_or_else(|| "someone".into()))
}

async fn names(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    people: Vec<Aci>,
) -> Result<HashMap<Aci, String>> {
    let mut names = HashMap::new();
    for person in people {
        let user_ref = user(state, signal, aci, person);
        match queries::users::get_by_ref(&*state.db_pool, user_ref).await {
            Ok(user) => {
                names.insert(person, user.display_name.unwrap_or(user.name));
            }
            Err(ApiError::NotFound) => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(names)
}

/// The user who stands for an account here, which is the person's own for
/// theirs.
pub(super) fn user(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    author: Aci,
) -> UserRef {
    if author == aci {
        signal.config.user.clone()
    } else {
        user_ref(state, author)
    }
}

/// Deletes disappearing messages once it is time, for as long as the host
/// runs.
pub(super) async fn expire(state: &AppState, signal: &Signal) {
    loop {
        let wait = match delete_expired(state).await {
            Ok(Some(next)) => {
                let wait = next - OffsetDateTime::now_utc();
                wait.try_into().unwrap_or(std::time::Duration::ZERO)
            }
            Ok(None) => std::time::Duration::MAX,
            Err(error) => {
                log::error!("Couldn't delete disappearing messages: {error}");
                super::RETRY_DELAY
            }
        };
        let _ = tokio::time::timeout(wait, signal.expirations.notified()).await;
    }
}

/// Returns when the next one disappears.
async fn delete_expired(state: &AppState) -> ApiResult<Option<OffsetDateTime>> {
    for (message_id, text_channel_id) in
        queries::signal::get_expired(&state.db_pool).await?
    {
        state
            .actors
            .delete_message(text_channel_id, message_id, Authorization::host())
            .await?;
        queries::signal::delete_expiration(&state.db_pool, message_id).await?;
    }
    queries::signal::next_expiration(&state.db_pool).await
}
