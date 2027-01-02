//! Reactions to the messages of a channel actor, which sends the changes to
//! them in batches.

use std::{collections::HashMap, future, time::Duration};

use runelink_types::{
    channel::{TextChannelId, TextChannelOwner, TextChannelRef},
    message::MessageId,
    reaction::{
        MessageReactions, MessageReactionsUpdate, ReactionChange,
        ReactionsUpdate,
    },
    ws::{ClientWsUpdate, FederationWsUpdate},
};
use time::OffsetDateTime;
use tokio::time::{Instant, sleep_until};

use super::{ActorCtx, OwnerState, Update, begin_checked};
use crate::{auth::Authorization, error::ApiResult, queries, signal};

/// How often a text channel's changed reactions are sent at most. The first
/// change after a pause is sent at once.
const SEND_INTERVAL: Duration = Duration::from_millis(500);

/// Changes to reactions that no one was told of yet, by message, with the
/// latest one of each user and emoji.
#[derive(Default)]
pub(super) struct ChangedReactions {
    messages: HashMap<MessageId, Vec<ReactionChange>>,
    /// When to send them, if there are any.
    due_at: Option<Instant>,
    sent_at: Option<Instant>,
}

impl ChangedReactions {
    pub fn add(&mut self, message_id: MessageId, change: ReactionChange) {
        let changes = self.messages.entry(message_id).or_default();
        changes.retain(|earlier| {
            earlier.user_ref != change.user_ref || earlier.emoji != change.emoji
        });
        changes.push(change);
        let now = Instant::now();
        self.due_at.get_or_insert(match self.sent_at {
            Some(sent_at) => now.max(sent_at + SEND_INTERVAL),
            None => now,
        });
    }

    /// Waits until there are changes to send.
    pub async fn due(&self) {
        match self.due_at {
            Some(due_at) => sleep_until(due_at).await,
            None => future::pending().await,
        }
    }

    /// Sends the current reactions to the messages that changed.
    pub async fn send(
        &mut self,
        ctx: &ActorCtx,
        owner: TextChannelOwner,
        text_channel_id: TextChannelId,
        state: &OwnerState,
    ) {
        let mut reactions = match self.load(ctx).await {
            Ok(reactions) => reactions,
            Err(error) => {
                log::warn!("Changed reactions are sent later: {error}");
                self.due_at = Some(Instant::now() + SEND_INTERVAL);
                return;
            }
        };
        self.due_at = None;
        self.sent_at = Some(Instant::now());
        // Messages that were deleted since have none
        let messages: Vec<_> = self
            .messages
            .drain()
            .filter_map(|(message_id, changes)| {
                Some(MessageReactionsUpdate {
                    message_id,
                    reactions: reactions.remove(&message_id)?,
                    changes,
                })
            })
            .collect();
        if messages.is_empty() {
            return;
        }
        let update = ReactionsUpdate {
            text_channel_ref: TextChannelRef::new(
                ctx.config.public_host().clone(),
                text_channel_id,
            ),
            messages,
        };
        let update = Update {
            client: ClientWsUpdate::ReactionsUpdated(update.clone()),
            federation: FederationWsUpdate::ReactionsUpdated { owner, update },
        };
        ctx.fanout(&state.targets(&ctx.config), vec![update]).await;
    }

    async fn load(
        &self,
        ctx: &ActorCtx,
    ) -> ApiResult<HashMap<MessageId, MessageReactions>> {
        let ids: Vec<_> = self.messages.keys().map(|id| id.as_uuid()).collect();
        let mut conn = ctx.db_pool.acquire().await?;
        queries::reactions::get(&mut conn, &ids, None).await
    }
}

/// Add or remove a user's reaction. Returns the message's reactions, and what
/// changed.
pub(super) async fn set(
    ctx: &ActorCtx,
    owner: TextChannelOwner,
    text_channel_id: TextChannelId,
    state: &OwnerState,
    auth: &Authorization,
    message_id: MessageId,
    change: &ReactionChange,
) -> ApiResult<(MessageReactions, Vec<ReactionChange>)> {
    let mut tx = begin_checked(ctx, owner, state, auth).await?;
    let now = crate::db::now();
    let ids = [message_id.as_uuid()];
    let signal = match owner {
        TextChannelOwner::DmChannel(id) => {
            ctx.config.signal.as_ref().map(|signal| (signal, id))
        }
        TextChannelOwner::Server(_) => None,
    };
    let mut changes = Vec::new();
    // In Signal, each person has one reaction to a message, which another one
    // replaces. Whichever one Signal says is gone, none is left.
    if signal.is_some() && (change.reacted || auth.is_host()) {
        let user = Some(&change.user_ref);
        let reactions = queries::reactions::get(&mut tx, &ids, user).await?;
        let own = reactions.into_values().flat_map(|reactions| reactions.own);
        changes.extend(own.filter(|emoji| *emoji != change.emoji).map(
            |emoji| ReactionChange {
                emoji,
                reacted: false,
                ..change.clone()
            },
        ));
    }
    changes.push(change.clone());
    let mut changed = Vec::new();
    for change in changes {
        let is_change = queries::reactions::set(
            &mut tx,
            text_channel_id,
            message_id,
            &change,
            now,
        )
        .await?;
        if is_change {
            changed.push(change);
        }
    }
    // Reacting the same way again sends it again, in case that failed
    let outbox = signal
        .filter(|_| !auth.is_host() && (change.reacted || !changed.is_empty()));
    if let Some((_, dm_channel_id)) = outbox {
        signal::record_reaction(&mut tx, dm_channel_id, message_id, change)
            .await?;
    }
    let reactions =
        queries::reactions::get(&mut tx, &ids, Some(&change.user_ref))
            .await?
            .remove(&message_id)
            // Removing one from a message that never had any
            .unwrap_or(MessageReactions {
                counts: Vec::new(),
                own: Vec::new(),
                // Before any real change
                updated_at: OffsetDateTime::UNIX_EPOCH,
            });
    tx.commit().await?;
    if let Some((signal, _)) = outbox {
        signal.outbox.notify_one();
    }
    Ok((reactions, changed))
}
