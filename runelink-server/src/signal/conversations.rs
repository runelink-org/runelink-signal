//! Mirrors the person's contacts and groups. Signal decides who is in a group
//! and what it is called, so changes only ever go from there to here.

use std::collections::{HashMap, HashSet};

use runelink_types::{
    UserRef,
    dm_channel::{
        DmChannelContent, DmChannelId, DmChannelRole, DmChannelUpdate,
    },
    user::{NewUser, User, UserRole, UserUpdate},
};

use super::{
    Aci, Error, Result, Signal,
    cli::{Contact, Group},
    shorten,
};
use crate::{
    auth::Authorization,
    error::ApiError,
    ops,
    queries::{
        self,
        signal::Chat,
        users::{MAX_DISPLAY_NAME_CHARS, is_hidden, normalize_display_name},
    },
    state::AppState,
};

const MAX_TITLE_CHARS: usize = 200;

/// Bring this host's users and DM channels in line with the person's contacts
/// and groups.
pub(super) async fn sync(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
) -> Result<()> {
    if !is_same_person(state, signal).await? {
        signal.cli.stop();
        return Ok(());
    }
    let contacts = signal.cli.contacts(aci).await?;
    let groups = signal.cli.groups(aci).await?;
    let known = queries::signal::get_groups(&state.db_pool).await?;
    let in_groups = groups
        .iter()
        .flat_map(|group| group.members.iter().map(|member| member.aci))
        .collect::<HashSet<_>>();
    let names = contacts
        .iter()
        .map(|contact| (contact.aci, contact))
        .collect::<HashMap<_, _>>();
    // signal-cli also has everyone else that it ever saw, whom nobody here
    // needs until they write
    let wanted = contacts
        .iter()
        .filter(|contact| contact.is_saved)
        .map(|contact| contact.aci)
        .chain(in_groups)
        .filter(|contact| *contact != aci)
        .collect::<HashSet<_>>();
    let users = queries::users::get_all(&state.db_pool).await?;
    let users = users
        .into_iter()
        .filter(|user| state.config.locality(&user.host).is_local())
        .map(|user| (user.name.clone(), user))
        .collect::<HashMap<_, _>>();
    for contact in names.keys().chain(&wanted).collect::<HashSet<_>>() {
        let user = users.get(&user_name(*contact));
        if (user.is_some() || wanted.contains(contact)) && *contact != aci {
            let known = names.get(contact).copied();
            sync_user(state, *contact, known, user).await?;
        }
    }
    for group in &groups {
        let result = sync_group(state, signal, aci, group, &known).await;
        match result {
            Ok(()) => {}
            // One that this host can't have, such as with too many members
            Err(Error::Host(ApiError::BadRequest(reason))) => {
                log::error!("Skipping a Signal group: {reason}");
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Whether the person still has the account that this host was linked for.
/// Someone else can register their name once they deleted it, and must not get
/// into their chats.
async fn is_same_person(state: &AppState, signal: &Signal) -> Result<bool> {
    let user_ref = &signal.config.user;
    let user = match ops::users::get_by_ref(state, user_ref.clone()).await {
        Ok(user) => user,
        // Their home host may be down for a while
        Err(error) => {
            log::debug!("Couldn't look up {user_ref}: {error}");
            return Ok(true);
        }
    };
    let created_at = queries::signal::upsert_user_created_at(
        &state.db_pool,
        user.created_at,
    )
    .await?;
    if created_at == user.created_at {
        return Ok(true);
    }
    log::error!(
        "Stopping Signal, since {user_ref} is a new account and not the one \
         that this host was linked for. To use it with this one, start over \
         with a new database and data_dir."
    );
    // Which removes the earlier account from its chats
    state
        .actors
        .upsert_remote_user(user, Authorization::host())
        .await?;
    Ok(false)
}

/// A contact's user has their ID as its name, in the 32 hex digits that fit a
/// name. Phone numbers are private and can change, so they are never used.
fn user_name(aci: Aci) -> String {
    aci.simple().to_string()
}

pub(super) fn user_ref(state: &AppState, aci: Aci) -> UserRef {
    UserRef::new(user_name(aci), state.config.public_host().clone())
}

/// Create a contact's user, or give it their current name.
async fn sync_user(
    state: &AppState,
    aci: Aci,
    contact: Option<&Contact>,
    user: Option<&User>,
) -> Result<()> {
    let display_name = display_name(aci, contact);
    match user {
        None => {
            let new_user = NewUser {
                name: user_name(aci),
                host: state.config.public_host().clone(),
                display_name: Some(display_name),
                role: UserRole::User,
            };
            state
                .actors
                .create_user(new_user, None, Authorization::host())
                .await?;
        }
        Some(user) if user.display_name.as_ref() != Some(&display_name) => {
            let update = UserUpdate {
                display_name: Some(Some(display_name)),
                bio: None,
            };
            state
                .actors
                .update_home_user(user.as_ref(), update, Authorization::host())
                .await?;
        }
        Some(_) => {}
    }
    Ok(())
}

/// A name that this host accepts. Anyone can call themselves anything, so one
/// that the person didn't choose says so.
fn display_name(aci: Aci, contact: Option<&Contact>) -> String {
    let saved = contact.and_then(|contact| contact.saved_name.as_deref());
    let own = contact.and_then(|contact| contact.own_name.as_deref());
    let mark = if saved.is_some() { "" } else { " (unsaved)" };
    let name = saved
        .or(own)
        .unwrap_or_default()
        .chars()
        .filter(|c| !is_hidden(*c))
        .collect::<String>();
    let name = name
        .trim()
        .chars()
        .take(MAX_DISPLAY_NAME_CHARS - mark.len())
        .collect::<String>();
    match normalize_display_name(&name, MAX_DISPLAY_NAME_CHARS) {
        Ok(name) => name + mark,
        // People can have none, or one of only invisible characters
        Err(_) => format!("Signal user {}", &user_name(aci)[..4]),
    }
}

async fn sync_group(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    group: &Group,
    known: &HashMap<String, DmChannelId>,
) -> Result<()> {
    let known = known.get(&group.id).copied();
    // It has no members while signal-cli can't load its details
    if known.is_none() && !group.is_member || group.members.is_empty() {
        return Ok(());
    }
    let user = &signal.config.user;
    let mut members = group
        .members
        .iter()
        .map(|member| {
            let user_ref = if member.aci == aci {
                user.clone()
            } else {
                user_ref(state, member.aci)
            };
            let role = if member.is_admin {
                DmChannelRole::Admin
            } else {
                DmChannelRole::Member
            };
            (user_ref, role)
        })
        .collect::<HashMap<_, _>>();
    // They keep what they have after leaving, as in Signal
    members.entry(user.clone()).or_insert(DmChannelRole::Member);
    let title = title(&group.title);
    let dm_channel_id = match known {
        Some(dm_channel_id) => {
            ops::dm_channels::set_members(state, dm_channel_id, members)
                .await?;
            update_title(state, dm_channel_id, title).await?;
            dm_channel_id
        }
        None => {
            let chat = Chat::Group(group.id.clone());
            let dm_channel_id =
                queries::signal::upsert_conversation(&state.db_pool, &chat)
                    .await?;
            ops::dm_channels::create_with_members(
                state,
                None,
                dm_channel_id,
                DmChannelContent::Group { title },
                members.into_iter().collect(),
            )
            .await?;
            dm_channel_id
        }
    };
    let is_admin = group
        .members
        .iter()
        .any(|member| member.aci == aci && member.is_admin);
    let refusal = if !group.is_member {
        Some("You are no longer in this Signal group")
    } else if group.is_ended {
        Some("This Signal group has ended")
    } else if group.only_admins_send && !is_admin {
        Some("Only admins can send messages in this Signal group")
    } else {
        None
    };
    queries::signal::update_conversation(
        &state.db_pool,
        dm_channel_id,
        refusal,
        group.expires_in,
    )
    .await?;
    Ok(())
}

/// A group's title that this host accepts.
fn title(title: &str) -> Option<String> {
    let title = title.replace(char::is_control, " ");
    let title = title.replace(is_hidden, "");
    let title = shorten(title.trim().into(), MAX_TITLE_CHARS, "…");
    (!title.is_empty()).then_some(title)
}

async fn update_title(
    state: &AppState,
    dm_channel_id: DmChannelId,
    title: Option<String>,
) -> Result<()> {
    let dm_channel = queries::dm_channels::get_by_id(
        &*state.db_pool,
        state.config.public_host(),
        dm_channel_id,
    )
    .await?;
    if dm_channel.title() != title.as_deref() {
        let update = DmChannelUpdate {
            title: Some(title),
            expected_updated_at: dm_channel.updated_at,
        };
        state
            .actors
            .update_dm_channel(dm_channel_id, update, Authorization::host())
            .await?;
    }
    Ok(())
}
