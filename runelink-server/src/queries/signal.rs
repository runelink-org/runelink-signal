use std::collections::HashMap;

use runelink_types::{
    Host, UserRef, channel::TextChannelId, dm_channel::DmChannelId,
    message::MessageId, read_position::MessagePosition,
};
use sqlx::PgExecutor;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{db::DbPool, error::ApiResult};

/// The Signal account this host serves, once it was linked to one.
pub async fn find_account(pool: &DbPool) -> ApiResult<Option<Uuid>> {
    Ok(sqlx::query_scalar!("SELECT aci FROM signal_account")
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
            let chat = match (row.contact_aci, row.group_id) {
                (Some(aci), _) => Chat::Contact(aci),
                (None, Some(id)) => Chat::Group(id),
                (None, None) => return None,
            };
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
