//! Moves the person's read positions along with what they do on their phone.
//! Their home host keeps those, and only accepts moves forward.

use std::collections::BTreeSet;

use runelink_types::{
    channel::TextChannelOwner,
    read_position::{OwnedReadPosition, ReadPosition},
    ws::FederationWsUpdate,
};

use super::{Result, Signal};
use crate::{
    queries::{self, signal::Target},
    state::AppState,
};

/// The person read these messages, or sent them, on their phone.
pub(super) async fn read(
    state: &AppState,
    signal: &Signal,
    messages: &[Target],
) -> Result<()> {
    let mut read_positions = Vec::new();
    for message in messages {
        let located = queries::signal::locate(&state.db_pool, *message).await?;
        read_positions.extend(located.into_iter().map(|located| {
            OwnedReadPosition {
                owner: TextChannelOwner::DmChannel(located.dm_channel_id),
                channel_id: None,
                thread_id: None,
                read_position: ReadPosition::new(
                    state.config.local_ref(located.text_channel_id),
                    Some(located.message),
                ),
            }
        }));
    }
    if read_positions.is_empty() {
        return Ok(());
    }
    let user_ref = signal.config.user.clone();
    let home = BTreeSet::from([user_ref.host.clone()]);
    let update = FederationWsUpdate::ReadPositionsSeeded {
        user_ref,
        read_positions,
    };
    state
        .federation_ws_manager
        .send_update_to_hosts(&home, update)
        .await;
    Ok(())
}
