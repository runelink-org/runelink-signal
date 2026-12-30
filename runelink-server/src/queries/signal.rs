use uuid::Uuid;

use crate::{db::DbPool, error::ApiResult};

/// The Signal account this host serves, once it was linked to one.
pub async fn find_account(pool: &DbPool) -> ApiResult<Option<Uuid>> {
    Ok(sqlx::query_scalar!("SELECT aci FROM signal_account")
        .fetch_optional(pool)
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
