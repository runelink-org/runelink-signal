use runelink_types::{
    message::MessageRef,
    reaction::{
        MessageReactions, ReactionChange, ReactionUsersPage, ReactionUsersQuery,
    },
    ws::{FederationWsReply, FederationWsRequest},
};

use super::{
    federation,
    messages::{MessageTarget, page_limit},
};
use crate::{
    auth::Session,
    config::Locality,
    error::{ApiError, ApiResult},
    queries,
    state::AppState,
};

/// The most users a page holds.
const MAX_PAGE_LIMIT: u32 = 100;

/// An emoji as it is stored. Some have several spellings, of which this gives
/// one.
fn parse_emoji(emoji: &str) -> ApiResult<&'static str> {
    emojis::get(emoji)
        .map(emojis::Emoji::as_str)
        .ok_or_else(|| {
            ApiError::BadRequest("A reaction must be one emoji".into())
        })
}

/// Like [`parse_emoji`], but also takes symbols that may be newer emoji than
/// this host knows, as Signal's apps can have those.
pub fn parse_any_emoji(emoji: &str) -> ApiResult<&str> {
    /// As many as the longest one has, a kiss of two people.
    const MAX_CHARS: usize = 10;
    // Where Unicode adds emoji, and the older symbols that new ones can be
    // joined with
    let is_symbol = |c| matches!(c, '\u{2190}'..='\u{27bf}' | '\u{2b00}'..='\u{2bff}' | '\u{1f000}'..='\u{1ffff}');
    // What joins them, and what makes an older symbol an emoji
    let is_part = |c| is_symbol(c) || matches!(c, '\u{200d}' | '\u{fe0f}');
    match parse_emoji(emoji) {
        Err(_)
            if emoji.starts_with(is_symbol)
                && emoji.chars().all(is_part)
                && emoji.chars().count() <= MAX_CHARS =>
        {
            Ok(emoji)
        }
        known => known,
    }
}

/// Add or remove the session user's reaction to a message.
pub async fn set(
    state: &AppState,
    session: &Session,
    target: MessageTarget<'_>,
    emoji: String,
    reacted: bool,
) -> ApiResult<MessageReactions> {
    match target {
        MessageTarget::Local(location) => {
            // Others could have reacted with a newer one in Signal
            let emoji = if reacted && state.config.signal.is_none() {
                parse_emoji(&emoji)?
            } else {
                parse_any_emoji(&emoji)?
            };
            let change = ReactionChange {
                user_ref: session.require_user_ref()?.clone(),
                emoji: emoji.into(),
                reacted,
            };
            state
                .actors
                .set_reaction(
                    location.text_channel_id,
                    location.message_id,
                    change,
                    session.authorization(),
                )
                .await
        }
        MessageTarget::Remote(message_ref) => federation::request!(
            state,
            &message_ref.host,
            Some(session),
            FederationWsRequest::ReactionsSet {
                message_id: message_ref.id,
                emoji,
                reacted,
            },
            FederationWsReply::ReactionsSet(reactions) => reactions
        ),
    }
}

/// Get a page of the users who reacted to a message with an emoji. Whoever can
/// read the message can.
pub async fn get_users(
    state: &AppState,
    session: &Session,
    message_ref: &MessageRef,
    emoji: String,
    page: ReactionUsersQuery,
) -> ApiResult<ReactionUsersPage> {
    match state.config.locality(&message_ref.host) {
        Locality::Local => {
            let limit = page_limit(page.limit, MAX_PAGE_LIMIT)?;
            queries::reactions::get_users(
                &*state.db_pool,
                message_ref.id,
                parse_any_emoji(&emoji)?,
                page.after.as_ref(),
                limit,
            )
            .await
        }
        Locality::Remote(host) => federation::request!(
            state,
            host,
            Some(session),
            FederationWsRequest::ReactionsGetUsers {
                message_id: message_ref.id,
                emoji,
                page,
            },
            FederationWsReply::ReactionsGetUsers(page) => page
        ),
    }
}

/// Auth requirements for reactions.
pub mod auth {
    use super::*;
    use crate::{
        auth::Requirement as Req, ops::messages::auth::owner_member,
        queries::messages::MessageLocation,
    };

    /// Members of the message's server or DM channel. A remote message's host
    /// checks this.
    pub fn set(target: &MessageTarget) -> Req {
        match target {
            MessageTarget::Local(location) => {
                owner_member(&location.host, location.owner).client_only()
            }
            MessageTarget::Remote(_) => Req::Client,
        }
    }

    pub mod federated {
        use super::*;

        pub fn set(location: &MessageLocation) -> Req {
            owner_member(&location.host, location.owner).federated_only()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reactions_are_any_emoji_but_no_text() {
        // The last ones are from a later Unicode version, as far as this knows
        for (emoji, stored) in [
            ("👍", "👍"),
            ("👍🏽", "👍🏽"),
            ("❤", "❤️"),
            ("🇨🇭", "🇨🇭"),
            ("\u{1faff}", "\u{1faff}"),
            ("🙂\u{200d}\u{1faff}", "🙂\u{200d}\u{1faff}"),
        ] {
            assert_eq!(parse_any_emoji(emoji).unwrap(), stored);
        }
        let long = "👍".repeat(11);
        for text in [
            "",
            "a",
            "1",
            " ",
            "ok👍",
            "漢",
            "\u{202e}👍",
            "\u{fe0f}",
            &long,
        ] {
            assert!(parse_any_emoji(text).is_err(), "{text}");
        }
    }
}
