//! What this host itself has to say, as its user `signal`.

use runelink_types::{
    UserRef,
    user::{NewUser, UserRole},
};

use super::Result;
use crate::{auth::Authorization, error::ApiError, queries, state::AppState};

pub(super) fn user_ref(state: &AppState) -> UserRef {
    UserRef::new("signal".into(), state.config.public_host().clone())
}

/// Create the user, which nobody can log in as, unless it exists.
pub(super) async fn create_user(state: &AppState) -> Result<()> {
    let user_ref = user_ref(state);
    match queries::users::get_by_ref(&*state.db_pool, user_ref.clone()).await {
        Ok(_) => return Ok(()),
        Err(ApiError::NotFound) => {}
        Err(error) => return Err(error.into()),
    }
    let new_user = NewUser {
        name: user_ref.name,
        host: user_ref.host,
        display_name: Some("Signal".into()),
        role: UserRole::User,
    };
    state
        .actors
        .create_user(new_user, None, Authorization::host())
        .await?;
    Ok(())
}
