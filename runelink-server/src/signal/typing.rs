//! Passes on who is typing, both ways.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use runelink_types::{UserRef, channel::TextChannelId, presence::UserTyping};
use tokio::{
    sync::mpsc,
    time::{Instant, sleep_until, timeout},
};

use super::{Aci, Result, Signal, conversations::user_ref};
use crate::{
    error::ApiResult,
    queries::{self, signal::Chat},
    state::AppState,
};

/// Signal's apps say every ten seconds that someone still types, and assume
/// that they stopped after fifteen without that.
const HEARTBEAT: Duration = Duration::from_secs(10);
const TIMEOUT: Duration = Duration::from_secs(15);

/// A contact started typing in a text channel, or stopped.
pub(super) type Change = (Aci, Option<TextChannelId>);

/// Show which contacts are typing, for as long as the host runs.
pub(super) async fn show(
    state: &AppState,
    mut changes: mpsc::UnboundedReceiver<Change>,
) {
    let mut typing = HashMap::<Aci, Instant>::new();
    loop {
        let next = typing.iter().min_by_key(|(_, ends)| **ends);
        let next = next.map(|(contact, ends)| (*contact, *ends));
        let (contact, channel) = tokio::select! {
            change = changes.recv() => match change {
                Some(change) => change,
                None => return,
            },
            contact = async {
                match next {
                    Some((contact, ends)) => {
                        sleep_until(ends).await;
                        contact
                    }
                    None => std::future::pending().await,
                }
            } => (contact, None),
        };
        let was_typing = match channel {
            Some(_) => typing.insert(contact, Instant::now() + TIMEOUT),
            None => typing.remove(&contact),
        };
        // Said for them, as nobody can be connected as a contact
        if channel.is_some() || was_typing.is_some() {
            state.presence.home_typing_updated(UserTyping {
                user_ref: user_ref(state, contact),
                text_channel_ids: channel.into_iter().collect(),
            });
        }
    }
}

/// Tell Signal where the person is typing, for as long as the host runs.
pub(super) async fn tell(state: &AppState, signal: &Signal) {
    let mut told = HashSet::new();
    loop {
        // Asked again on every heartbeat, rather than trusting that each stop
        // arrives, since the person's home host can go away
        if told.is_empty() {
            signal.typing.notified().await;
        } else {
            let _ = timeout(HEARTBEAT, signal.typing.notified()).await;
        }
        let typing = typing_in(state, &signal.config.user)
            .await
            .unwrap_or_default();
        for (channel, stop) in told
            .difference(&typing)
            .map(|channel| (*channel, true))
            .chain(typing.iter().map(|channel| (*channel, false)))
        {
            // Only a hint, so it isn't worth trying again
            if let Err(error) = send(state, signal, channel, stop).await {
                log::debug!("Couldn't tell Signal about typing: {error}");
            }
        }
        told = typing;
    }
}

/// The chats that the person is typing in, as their home host last said.
async fn typing_in(
    state: &AppState,
    user: &UserRef,
) -> ApiResult<HashSet<TextChannelId>> {
    let snapshot = state.presence.typing_snapshot(user.host.clone()).await?;
    Ok(snapshot
        .channels
        .into_iter()
        .filter(|channel| channel.typing.user_refs.contains(user))
        .map(|channel| channel.typing.text_channel_ref.id)
        .collect())
}

async fn send(
    state: &AppState,
    signal: &Signal,
    channel: TextChannelId,
    stop: bool,
) -> Result<()> {
    if !signal.is_connected() {
        return Ok(());
    }
    let pool = &state.db_pool;
    let account = queries::signal::find_account(pool).await?;
    let chat = queries::signal::find_open_chat(pool, channel).await?;
    let (Some(account), Some(chat)) = (account, chat) else {
        return Ok(());
    };
    // Nobody else sees it
    if chat == Chat::Contact(account.aci) {
        return Ok(());
    }
    Ok(signal.cli.send_typing(account.aci, &chat, stop).await?)
}
