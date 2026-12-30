//! Starts chats with contacts for the person.

use runelink_types::{
    UserRef,
    dm_channel::{DmChannel, NewDmChannel},
};

use super::{Aci, Error, Signal, conversations};
use crate::{
    error::{ApiError, ApiResult},
    queries::{self, signal::Chat},
    state::AppState,
};

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        match error {
            Error::Host(error) => error,
            Error::Cli(error) => {
                log::warn!("Couldn't use Signal for a request: {error}");
                ApiError::BadRequest(
                    "Signal can't be reached right now, so try again later"
                        .into(),
                )
            }
        }
    }
}

/// Start a chat, or find it if there already is one with the contact.
pub async fn create(
    state: &AppState,
    signal: &Signal,
    new_dm_channel: &NewDmChannel,
) -> ApiResult<DmChannel> {
    let NewDmChannel::OneToOne { user_ref } = new_dm_channel else {
        return Err(ApiError::BadRequest(
            "Signal groups can only be created in Signal".into(),
        ));
    };
    let aci = account(state, signal).await?;
    let chat = Chat::Contact(contact(state, user_ref).await?);
    let dm_channel = conversations::get(state, signal, aci, &chat).await?;
    dm_channel.ok_or(ApiError::NotFound)
}

/// The account to do something with, for the person it was linked for.
async fn account(state: &AppState, signal: &Signal) -> ApiResult<Aci> {
    let account = queries::signal::find_account(&state.db_pool).await?;
    let Some(account) = account.filter(|_| signal.is_connected()) else {
        return Err(ApiError::BadRequest(
            "This host can't use your Signal account right now".into(),
        ));
    };
    if !conversations::is_same_person(state, signal).await? {
        return Err(ApiError::AuthError(
            "This host is for someone else's Signal account".into(),
        ));
    }
    Ok(account.aci)
}

async fn contact(state: &AppState, user_ref: &UserRef) -> ApiResult<Aci> {
    let not_a_contact = || {
        ApiError::BadRequest(format!("{user_ref} isn't one of your contacts"))
    };
    if state.config.locality(&user_ref.host).is_remote() {
        return Err(not_a_contact());
    }
    let contact =
        Aci::parse_str(&user_ref.name).map_err(|_| not_a_contact())?;
    queries::users::get_by_ref(&*state.db_pool, user_ref.clone())
        .await
        .map_err(|error| match error {
            ApiError::NotFound => not_a_contact(),
            error => error,
        })?;
    Ok(contact)
}
