use std::collections::HashMap;

use runelink_types::{Host, UserRef, dm_channel::DmChannelId};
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

/// Note whether signal-cli lacks the account, keeping since when it does.
pub async fn set_missing(pool: &DbPool, missing: bool) -> ApiResult<()> {
    sqlx::query!(
        r#"
        UPDATE signal_account
        SET missing_since = CASE WHEN $1 THEN now() END
        WHERE (missing_since IS NOT NULL) <> $1
        "#,
        missing,
    )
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
    #[expect(dead_code, reason = "only their messages create these")]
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

/// The DM channels of the groups that this host has.
pub async fn get_groups(
    pool: &DbPool,
) -> ApiResult<HashMap<String, DmChannelId>> {
    let rows = sqlx::query!(
        r#"
        SELECT group_id AS "group_id!",
            dm_channel_id AS "dm_channel_id: DmChannelId"
        FROM signal_conversations
        JOIN dm_channels ON id = dm_channel_id
        WHERE group_id IS NOT NULL
        "#
    )
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|row| (row.group_id, row.dm_channel_id))
        .collect())
}
