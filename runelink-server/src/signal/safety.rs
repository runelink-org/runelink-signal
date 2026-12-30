//! Asks the person before going on with someone whose safety number changed.
//! That mostly means that they have a new phone, but it can also be someone
//! who took over their number or gets in between, so signal-cli neither sends
//! them anything nor passes on what they write until they are trusted again.

use super::{
    Aci, Result, Signal, cli::Error, conversations, markdown, messages, notices,
};
use crate::{
    queries::{self, signal::Chat},
    state::AppState,
};

/// What the person replies to a notice from here to go on.
pub(super) const CONFIRMATION: &str = "trust";

/// Tell the person about safety numbers that changed, each time in the chat
/// with that contact.
pub(super) async fn check(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
) -> Result<()> {
    let pool = &state.db_pool;
    for (contact, fingerprint) in signal.cli.untrusted(aci).await? {
        let told = queries::signal::find_new_key(pool, contact).await?;
        if told.as_ref() == Some(&fingerprint) {
            continue;
        }
        let chat = Chat::Contact(contact);
        let Some(dm_channel) =
            conversations::get(state, signal, aci, &chat).await?
        else {
            continue;
        };
        let name = messages::name(state, signal, aci, contact).await?;
        let notice = format!(
            "Your safety number with {} changed, so nothing is sent to them, \
             and what they write waits. They probably have a new phone or \
             installed Signal again, but it could also be someone else who \
             pretends to be them. Compare it with theirs in Signal on your \
             phone, or ask them in person. To go on, reply \"{CONFIRMATION}\" \
             to this message.",
            markdown::escape_name(&name)
        );
        let channel = dm_channel.text_channel_id;
        let notice = notices::post(state, channel, notice, None, None).await?;
        queries::signal::upsert_new_key(pool, contact, &fingerprint, notice)
            .await?;
    }
    Ok(())
}

/// Trust the next safety number that the person confirmed, unless it changed
/// again. Returns whether there was one.
pub(super) async fn trust_next(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
) -> Result<bool> {
    let pool = &state.db_pool;
    let Some(key) = queries::signal::next_confirmed_key(pool).await? else {
        return Ok(false);
    };
    let untrusted = signal.cli.untrusted(aci).await?;
    let current = untrusted
        .into_iter()
        .find(|(contact, _)| *contact == key.aci);
    let answer = match current {
        Some((_, current)) if current != key.fingerprint => {
            "It changed again since then, so see the next message about it."
        }
        // Someone who isn't untrusted was trusted on the phone
        Some(_) => match signal.cli.trust(aci, key.aci).await {
            Ok(()) => TRUSTED,
            Err(Error::Refused(_)) => "signal-cli couldn't trust it.",
            Err(error) => return Err(error.into()),
        },
        None => TRUSTED,
    };
    notices::post(
        state,
        key.text_channel_id,
        answer.into(),
        Some(key.message_id),
        None,
    )
    .await?;
    queries::signal::delete_new_key(pool, key.aci).await?;
    if answer != TRUSTED {
        check(state, signal, aci).await?;
    }
    Ok(true)
}

const TRUSTED: &str = "The new safety number is trusted, and what they wrote \
                       arrives now. Send again what wasn't sent.";
