use std::collections::HashMap;

use runelink_types::{
    Host, UserRef,
    channel::TextChannelId,
    dm_channel::DmChannelId,
    message::{MessageId, MessageIdempotencyKey},
    read_position::MessagePosition,
};
use sqlx::{PgConnection, PgExecutor};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{db::DbPool, error::ApiResult};

/// The Signal account this host serves.
#[derive(Clone, Copy, Debug)]
pub struct Account {
    pub aci: Uuid,
    /// Whether the person was told that signal-cli lacks it.
    pub is_lost: bool,
}

/// Nothing until this host is first linked.
pub async fn find_account(pool: &DbPool) -> ApiResult<Option<Account>> {
    Ok(sqlx::query_as!(
        Account,
        r#"
        SELECT aci, lost_at IS NOT NULL AS "is_lost!" FROM signal_account
        "#
    )
    .fetch_optional(pool)
    .await?)
}

/// Store which account this host serves, and whose it is.
pub async fn insert_account(
    pool: &DbPool,
    aci: Uuid,
    user_ref: &UserRef,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_account (aci, user_name, user_host)
        VALUES ($1, $2, $3)
        "#,
        aci,
        &user_ref.name,
        user_ref.host.as_str(),
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The person whose account this host serves, once it was linked to one.
pub async fn find_user(pool: &DbPool) -> ApiResult<Option<UserRef>> {
    let user = sqlx::query!(
        r#"SELECT user_name, user_host AS "user_host: Host" FROM signal_account"#
    )
    .fetch_optional(pool)
    .await?;
    Ok(user.map(|user| UserRef::new(user.user_name, user.user_host)))
}

/// When the account of the person was created that this host serves, which is
/// this one unless another one was stored before.
pub async fn upsert_user_created_at(
    pool: &DbPool,
    created_at: OffsetDateTime,
) -> ApiResult<OffsetDateTime> {
    Ok(sqlx::query_scalar!(
        r#"
        UPDATE signal_account
        SET user_created_at = COALESCE(user_created_at, $1)
        RETURNING user_created_at AS "user_created_at!"
        "#,
        created_at,
    )
    .fetch_one(pool)
    .await?)
}

pub async fn set_lost(pool: &DbPool, lost: bool) -> ApiResult<()> {
    sqlx::query!(
        "UPDATE signal_account SET lost_at = CASE WHEN $1 THEN now() END",
        lost,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The DM channel for notices, chosen now if there is none. It may not exist
/// yet.
pub async fn upsert_notices_dm_channel(
    pool: &DbPool,
) -> ApiResult<DmChannelId> {
    Ok(sqlx::query_scalar!(
        r#"
        UPDATE signal_account
        SET notices_dm_channel_id = coalesce(notices_dm_channel_id, $1)
        RETURNING notices_dm_channel_id AS "id!: DmChannelId"
        "#,
        DmChannelId::new().as_uuid(),
    )
    .fetch_one(pool)
    .await?)
}

/// Someone's new key that the person was told about, and wants to trust.
pub struct ConfirmedKey {
    pub aci: Uuid,
    pub fingerprint: String,
    /// The notice that told them.
    pub message_id: MessageId,
    pub text_channel_id: TextChannelId,
}

/// The new key of someone that the person was told about last.
pub async fn find_new_key(
    pool: &DbPool,
    aci: Uuid,
) -> ApiResult<Option<String>> {
    Ok(sqlx::query_scalar!(
        "SELECT fingerprint FROM signal_new_keys WHERE aci = $1",
        aci,
    )
    .fetch_optional(pool)
    .await?)
}

pub async fn upsert_new_key(
    pool: &DbPool,
    aci: Uuid,
    fingerprint: &str,
    message_id: MessageId,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_new_keys (aci, fingerprint, message_id)
        VALUES ($1, $2, $3)
        ON CONFLICT (aci) DO UPDATE
        SET fingerprint = $2, message_id = $3, is_confirmed = FALSE
        "#,
        aci,
        fingerprint,
        message_id.as_uuid(),
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Returns whether the message is the latest notice about someone's key.
pub async fn confirm_new_key(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
) -> ApiResult<bool> {
    let result = sqlx::query!(
        "UPDATE signal_new_keys SET is_confirmed = TRUE WHERE message_id = $1",
        message_id.as_uuid(),
    )
    .execute(executor)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn next_confirmed_key(
    pool: &DbPool,
) -> ApiResult<Option<ConfirmedKey>> {
    Ok(sqlx::query_as!(
        ConfirmedKey,
        r#"
        SELECT aci, fingerprint, messages.id AS "message_id: MessageId",
            text_channel_id AS "text_channel_id: TextChannelId"
        FROM signal_new_keys
        JOIN messages ON messages.id = message_id
        WHERE is_confirmed
        LIMIT 1
        "#
    )
    .fetch_optional(pool)
    .await?)
}

pub async fn delete_new_key(pool: &DbPool, aci: Uuid) -> ApiResult<()> {
    sqlx::query!("DELETE FROM signal_new_keys WHERE aci = $1", aci)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn get_last_event_id(pool: &DbPool) -> ApiResult<Option<String>> {
    Ok(
        sqlx::query_scalar!("SELECT last_event_id FROM signal_account")
            .fetch_one(pool)
            .await?,
    )
}

pub async fn set_last_event_id(pool: &DbPool, id: &str) -> ApiResult<()> {
    sqlx::query!("UPDATE signal_account SET last_event_id = $1", id)
        .execute(pool)
        .await?;
    Ok(())
}

/// A chat in Signal.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Chat {
    /// With one contact, or with oneself.
    Contact(Uuid),
    Group(String),
}

impl Chat {
    fn columns(&self) -> (Option<Uuid>, Option<&str>) {
        match self {
            Self::Contact(aci) => (Some(*aci), None),
            Self::Group(id) => (None, Some(id)),
        }
    }

    /// The schema makes sure that there is always one.
    fn from_columns(
        contact_aci: Option<Uuid>,
        group_id: Option<String>,
    ) -> Option<Self> {
        contact_aci
            .map(Self::Contact)
            .or_else(|| group_id.map(Self::Group))
    }
}

/// The DM channel of a chat, chosen now if it has none. It may not exist yet.
pub async fn upsert_conversation(
    pool: &DbPool,
    chat: &Chat,
) -> ApiResult<DmChannelId> {
    let (contact_aci, group_id) = chat.columns();
    let id = sqlx::query_scalar!(
        r#"
        WITH inserted AS (
            INSERT INTO signal_conversations (
                dm_channel_id, contact_aci, group_id
            )
            VALUES ($1, $2, $3)
            ON CONFLICT DO NOTHING
            RETURNING dm_channel_id
        )
        SELECT dm_channel_id AS "dm_channel_id!: DmChannelId" FROM inserted
        UNION ALL
        SELECT dm_channel_id FROM signal_conversations
        WHERE contact_aci = $2 OR group_id = $3
        "#,
        DmChannelId::new().as_uuid(),
        contact_aci,
        group_id,
    )
    .fetch_one(pool)
    .await?;
    Ok(id)
}

/// What Signal says about sending in a DM channel's chat.
pub async fn update_conversation(
    pool: &DbPool,
    dm_channel_id: DmChannelId,
    refusal: Option<&str>,
    expires_in: i32,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE signal_conversations SET refusal = $2, expires_in = $3
        WHERE dm_channel_id = $1
        "#,
        dm_channel_id.as_uuid(),
        refusal,
        expires_in,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// The DM channels that this host has for chats.
pub async fn get_conversations(
    pool: &DbPool,
) -> ApiResult<HashMap<Chat, DmChannelId>> {
    let rows = sqlx::query!(
        r#"
        SELECT contact_aci, group_id,
            dm_channel_id AS "dm_channel_id: DmChannelId"
        FROM signal_conversations
        JOIN dm_channels ON id = dm_channel_id
        "#
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let chat = Chat::from_columns(row.contact_aci, row.group_id)?;
            Some((chat, row.dm_channel_id))
        })
        .collect())
}

/// How Signal names a message, or one version of an edited one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MessageKey {
    pub dm_channel_id: DmChannelId,
    pub author_aci: Uuid,
    /// In Unix milliseconds.
    pub sent_at: i64,
}

/// Names one version of a message by its author and the time it was sent, in
/// Unix milliseconds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    pub author: Uuid,
    pub sent_at: i64,
}

/// The message that a key names. The inner option is empty if it was deleted
/// before it arrived.
pub async fn find_message(
    pool: &DbPool,
    key: MessageKey,
) -> ApiResult<Option<Option<MessageId>>> {
    let row = sqlx::query!(
        r#"
        SELECT message_id AS "message_id: MessageId" FROM signal_messages
        WHERE dm_channel_id = $1 AND author_aci = $2 AND sent_at = $3
        "#,
        key.dm_channel_id.as_uuid(),
        key.author_aci,
        key.sent_at,
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|row| row.message_id))
}

/// Remember which message a key names, or that it was deleted.
pub async fn insert_message(
    executor: impl PgExecutor<'_>,
    key: MessageKey,
    message_id: Option<MessageId>,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_messages (
            dm_channel_id, author_aci, sent_at, message_id
        )
        VALUES ($1, $2, $3, $4)
        "#,
        key.dm_channel_id.as_uuid(),
        key.author_aci,
        key.sent_at,
        message_id.map(|id| id.as_uuid()),
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Forget which messages from before a time were deleted before they arrived.
pub async fn forget_deletions(pool: &DbPool, before: i64) -> ApiResult<()> {
    sqlx::query!(
        r#"
        DELETE FROM signal_messages WHERE message_id IS NULL AND sent_at < $1
        "#,
        before,
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// When the latest version of a message was sent.
pub async fn latest_version(
    pool: &DbPool,
    message_id: MessageId,
) -> ApiResult<Option<i64>> {
    Ok(sqlx::query_scalar!(
        "SELECT max(sent_at) FROM signal_messages WHERE message_id = $1",
        message_id.as_uuid(),
    )
    .fetch_one(pool)
    .await?)
}

pub async fn insert_expiration(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
    expires_at: OffsetDateTime,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_expirations (message_id, expires_at)
        VALUES ($1, $2)
        ON CONFLICT (message_id) DO NOTHING
        "#,
        message_id.as_uuid(),
        expires_at,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// When the next message disappears.
pub async fn next_expiration(
    pool: &DbPool,
) -> ApiResult<Option<OffsetDateTime>> {
    Ok(
        sqlx::query_scalar!("SELECT min(expires_at) FROM signal_expirations")
            .fetch_one(pool)
            .await?,
    )
}

/// The messages that should be gone by now, with their text channels.
pub async fn get_expired(
    pool: &DbPool,
) -> ApiResult<Vec<(MessageId, TextChannelId)>> {
    let rows = sqlx::query!(
        r#"
        SELECT id AS "id: MessageId",
            text_channel_id AS "text_channel_id: TextChannelId"
        FROM signal_expirations
        JOIN messages ON id = message_id
        WHERE expires_at <= now()
        "#
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.id, row.text_channel_id))
        .collect())
}

pub async fn delete_expiration(
    pool: &DbPool,
    message_id: MessageId,
) -> ApiResult<()> {
    sqlx::query!(
        "DELETE FROM signal_expirations WHERE message_id = $1",
        message_id.as_uuid(),
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// Where a message is.
pub struct Located {
    pub dm_channel_id: DmChannelId,
    pub text_channel_id: TextChannelId,
    pub message: MessagePosition,
}

/// Find messages by how Signal names one of their versions. The same name can
/// be in several chats, though that hardly happens.
pub async fn locate(pool: &DbPool, target: Target) -> ApiResult<Vec<Located>> {
    let rows = sqlx::query!(
        r#"
        SELECT dm_channel_id AS "dm_channel_id: DmChannelId",
            text_channel_id AS "text_channel_id: TextChannelId",
            id AS "id: MessageId",
            created_at
        FROM signal_messages
        JOIN messages ON id = message_id
        WHERE author_aci = $1 AND sent_at = $2
        "#,
        target.author,
        target.sent_at,
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| Located {
            dm_channel_id: row.dm_channel_id,
            text_channel_id: row.text_channel_id,
            message: MessagePosition {
                id: row.id,
                created_at: row.created_at,
            },
        })
        .collect())
}

/// Forget a chat, once nobody is in its DM channel anymore.
pub async fn delete_conversation(
    pool: &DbPool,
    dm_channel_id: DmChannelId,
) -> ApiResult<()> {
    sqlx::query!(
        "DELETE FROM signal_conversations WHERE dm_channel_id = $1",
        dm_channel_id.as_uuid(),
    )
    .execute(pool)
    .await?;
    Ok(())
}

/// What Signal says about sending in a DM channel's chat.
pub struct Conversation {
    /// Why nothing can be sent there.
    pub refusal: Option<String>,
    /// Whether another account got what was meant for the contact.
    pub is_stopped: bool,
}

pub async fn find_conversation(
    executor: impl PgExecutor<'_>,
    dm_channel_id: DmChannelId,
) -> ApiResult<Option<Conversation>> {
    Ok(sqlx::query_as!(
        Conversation,
        r#"
        SELECT is_stopped, CASE
            WHEN EXISTS (
                SELECT FROM signal_account WHERE lost_at IS NOT NULL
            )
            THEN 'This host can''t use your Signal account right now'
            ELSE refusal
        END AS refusal
        FROM signal_conversations
        WHERE dm_channel_id = $1
        "#,
        dm_channel_id.as_uuid(),
    )
    .fetch_optional(executor)
    .await?)
}

/// Never send anything to a chat again.
pub async fn stop_conversation(
    executor: impl PgExecutor<'_>,
    chat: &Chat,
) -> ApiResult<()> {
    let (contact_aci, group_id) = chat.columns();
    sqlx::query!(
        r#"
        UPDATE signal_conversations SET is_stopped = TRUE
        WHERE contact_aci = $1 OR group_id = $2
        "#,
        contact_aci,
        group_id,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Name a new message of the person by the first free time from `now` on.
pub async fn insert_own_message(
    executor: impl PgExecutor<'_>,
    dm_channel_id: DmChannelId,
    message_id: MessageId,
    now: i64,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_messages (
            dm_channel_id, author_aci, sent_at, message_id
        )
        SELECT $1, aci, time, $2
        FROM signal_account,
            generate_series($3::bigint, $3::bigint + 1000) AS time
        WHERE NOT EXISTS (
            SELECT FROM signal_messages
            WHERE dm_channel_id = $1 AND author_aci = aci AND sent_at = time
        )
        ORDER BY time
        LIMIT 1
        "#,
        dm_channel_id.as_uuid(),
        message_id.as_uuid(),
        now,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Remember when an edit of the person's message was sent.
pub async fn insert_own_version(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
    sent_at: i64,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_messages (
            dm_channel_id, author_aci, sent_at, message_id
        )
        SELECT dm_channel_id, author_aci, $2, message_id FROM signal_messages
        WHERE message_id = $1
        LIMIT 1
        ON CONFLICT DO NOTHING
        "#,
        message_id.as_uuid(),
        sent_at,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// How Signal names the versions of a message, the latest last. There are none
/// if Signal doesn't have it.
pub async fn get_versions(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
) -> ApiResult<Vec<Target>> {
    Ok(sqlx::query_as!(
        Target,
        r#"
        SELECT author_aci AS author, sent_at FROM signal_messages
        WHERE message_id = $1
        ORDER BY sent_at
        "#,
        message_id.as_uuid(),
    )
    .fetch_all(executor)
    .await?)
}

/// Remember that this host stores something else of a message than Signal has,
/// or files with it, so that an edit here must not be sent.
pub async fn set_rewritten(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
) -> ApiResult<()> {
    sqlx::query!(
        "UPDATE signal_messages SET is_rewritten = TRUE WHERE message_id = $1",
        message_id.as_uuid(),
    )
    .execute(executor)
    .await?;
    Ok(())
}

pub async fn is_rewritten(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
) -> ApiResult<bool> {
    Ok(sqlx::query_scalar!(
        r#"
        SELECT EXISTS (
            SELECT FROM signal_messages WHERE message_id = $1 AND is_rewritten
        ) AS "is_rewritten!"
        "#,
        message_id.as_uuid(),
    )
    .fetch_one(executor)
    .await?)
}

/// The chat that a text channel is for, if the person can write there.
pub async fn find_open_chat(
    pool: &DbPool,
    text_channel_id: TextChannelId,
) -> ApiResult<Option<Chat>> {
    let row = sqlx::query!(
        r#"
        SELECT contact_aci, group_id
        FROM signal_conversations
        JOIN dm_channels ON id = dm_channel_id
        WHERE text_channel_id = $1 AND refusal IS NULL AND NOT is_stopped
        "#,
        text_channel_id.as_uuid(),
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|row| Chat::from_columns(row.contact_aci, row.group_id)))
}

/// Forget how Signal names a message, once it surely wasn't sent, along with
/// what else was to be sent about it.
pub async fn forget_message(
    conn: &mut PgConnection,
    message_id: MessageId,
) -> ApiResult<()> {
    sqlx::query!(
        "DELETE FROM signal_outbox WHERE message_id = $1",
        message_id.as_uuid(),
    )
    .execute(&mut *conn)
    .await?;
    sqlx::query!(
        "DELETE FROM signal_messages WHERE message_id = $1",
        message_id.as_uuid(),
    )
    .execute(conn)
    .await?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum OutboxKind {
    Send,
    Edit,
    Delete,
    React,
    Unreact,
}

/// A change to a message that Signal hasn't been told yet.
#[derive(Debug)]
pub struct OutboxItem {
    /// Also keeps the notice about a failure from being repeated.
    pub id: MessageIdempotencyKey,
    pub kind: OutboxKind,
    pub message_id: MessageId,
    pub text_channel_id: TextChannelId,
    pub chat: Chat,
    /// The text, or the emoji of a reaction, unless it is a deletion.
    pub body: Option<String>,
    pub is_sending: bool,
    /// Whether it has waited for too long: an hour for a message, which may no
    /// longer be what the person wants to say, or a day for a change to one,
    /// as Signal's apps then ignore edits and deletions.
    pub is_expired: bool,
    /// After how many seconds messages in the chat disappear.
    pub expires_in: i32,
    /// Whether nothing is sent to the chat anymore.
    pub is_stopped: bool,
}

impl OutboxItem {
    pub fn is_reaction(&self) -> bool {
        matches!(self.kind, OutboxKind::React | OutboxKind::Unreact)
    }
}

pub async fn insert_outbox(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
    kind: OutboxKind,
    body: Option<&str>,
) -> ApiResult<()> {
    sqlx::query!(
        r#"
        INSERT INTO signal_outbox (id, message_id, kind, body)
        VALUES ($1, $2, $3, $4)
        "#,
        Uuid::new_v4(),
        message_id.as_uuid(),
        kind as _,
        body,
    )
    .execute(executor)
    .await?;
    Ok(())
}

/// Whether a message is still in the outbox and can be taken out again.
pub async fn is_unsent(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
) -> ApiResult<bool> {
    // Locked, so that sending it can't start until it is taken out
    let unsent = sqlx::query_scalar!(
        r#"
        SELECT id FROM signal_outbox
        WHERE message_id = $1 AND kind = 'send' AND NOT is_sending
        FOR UPDATE
        "#,
        message_id.as_uuid(),
    )
    .fetch_optional(executor)
    .await?;
    Ok(unsent.is_some())
}

/// Remember when the person changed their reaction to a message, and take
/// earlier changes out of the outbox, as this replaces them. Returns whether it
/// is the latest change.
pub async fn replace_reaction(
    executor: impl PgExecutor<'_>,
    message_id: MessageId,
    reacted_at: i64,
) -> ApiResult<bool> {
    Ok(sqlx::query_scalar!(
        r#"
        WITH updated AS (
            UPDATE signal_messages SET reacted_at = $2
            WHERE message_id = $1 AND NOT EXISTS (
                SELECT FROM signal_messages
                WHERE message_id = $1 AND reacted_at > $2
            )
            RETURNING message_id
        ), deleted AS (
            DELETE FROM signal_outbox
            WHERE message_id IN (SELECT message_id FROM updated)
                AND kind IN ('react', 'unreact') AND NOT is_sending
        )
        SELECT EXISTS (SELECT FROM updated) AS "is_latest!"
        "#,
        message_id.as_uuid(),
        reacted_at,
    )
    .fetch_one(executor)
    .await?)
}

/// The next one to send, or one that has waited for too long before that.
pub async fn next_in_outbox(pool: &DbPool) -> ApiResult<Option<OutboxItem>> {
    let row = sqlx::query!(
        r#"
        SELECT signal_outbox.id AS "id: MessageIdempotencyKey",
            signal_outbox.kind AS "kind: OutboxKind",
            signal_outbox.body,
            signal_outbox.is_sending,
            signal_outbox.created_at < now() - CASE signal_outbox.kind
                WHEN 'send' THEN interval '1 hour'
                ELSE interval '1 day'
            END AS "is_expired!",
            messages.id AS "message_id: MessageId",
            messages.text_channel_id AS "text_channel_id: TextChannelId",
            signal_conversations.contact_aci,
            signal_conversations.group_id,
            signal_conversations.expires_in,
            signal_conversations.is_stopped
        FROM signal_outbox
        JOIN messages ON messages.id = signal_outbox.message_id
        JOIN dm_channels
            ON dm_channels.text_channel_id = messages.text_channel_id
        JOIN signal_conversations
            ON signal_conversations.dm_channel_id = dm_channels.id
        ORDER BY "is_expired!" DESC, signal_outbox.position
        LIMIT 1
        "#
    )
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|row| {
        Some(OutboxItem {
            id: row.id,
            kind: row.kind,
            message_id: row.message_id,
            text_channel_id: row.text_channel_id,
            chat: Chat::from_columns(row.contact_aci, row.group_id)?,
            body: row.body,
            is_sending: row.is_sending,
            is_expired: row.is_expired,
            expires_in: row.expires_in,
            is_stopped: row.is_stopped,
        })
    }))
}

/// Returns whether that changed something, so not if it is gone.
pub async fn set_sending(
    pool: &DbPool,
    id: MessageIdempotencyKey,
    is_sending: bool,
) -> ApiResult<bool> {
    let result = sqlx::query!(
        r#"
        UPDATE signal_outbox SET is_sending = $2
        WHERE id = $1 AND is_sending <> $2
        "#,
        id.as_uuid(),
        is_sending,
    )
    .execute(pool)
    .await?;
    Ok(result.rows_affected() > 0)
}

pub async fn delete_from_outbox(
    executor: impl PgExecutor<'_>,
    id: MessageIdempotencyKey,
) -> ApiResult<()> {
    sqlx::query!("DELETE FROM signal_outbox WHERE id = $1", id.as_uuid())
        .execute(executor)
        .await?;
    Ok(())
}
