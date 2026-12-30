//! Mirrors the person's contacts and groups. Signal decides who is in a group
//! and what it is called, so changes only ever go from there to here.

use std::collections::{HashMap, HashSet};

use runelink_types::{
    UserRef,
    dm_channel::{
        DmChannel, DmChannelContent, DmChannelId, DmChannelRole,
        DmChannelUpdate,
    },
    user::{NewUser, User, UserRole, UserUpdate},
};

use super::{
    Aci, Result, Signal,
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
        users::{MAX_DISPLAY_NAME_CHARS, normalize_display_name},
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
        return Ok(());
    }
    let _creating = signal.creating.lock().await;
    let contacts = signal.cli.contacts(aci).await?;
    let groups = signal.cli.groups(aci).await?;
    let known = queries::signal::get_conversations(&state.db_pool).await?;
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
            let name = display_name(*contact, names.get(contact).copied());
            sync_user(state, user_name(*contact), name, user).await?;
        }
    }
    for contact in &contacts {
        if let Some(id) = known.get(&Chat::Contact(contact.aci)) {
            queries::signal::update_conversation(
                &state.db_pool,
                *id,
                contact_refusal(contact),
                contact.expires_in,
            )
            .await?;
        }
    }
    // One that fails doesn't hold up the others
    let mut failure = None;
    for group in &groups {
        if let Err(error) = sync_group(state, signal, aci, group, &known).await
        {
            failure = failure.or(Some(error));
        }
    }
    failure.map_or(Ok(()), Err)
}

/// Whether the person still has the account that this host was linked for,
/// which otherwise stops using Signal.
/// Someone else can register their name once they deleted it, and must not get
/// into their chats.
pub(super) async fn is_same_person(
    state: &AppState,
    signal: &Signal,
) -> Result<bool> {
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
    signal.cli.stop();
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

/// Create one of this host's users, or give it its current name.
pub(super) async fn sync_user(
    state: &AppState,
    name: String,
    display_name: String,
    user: Option<&User>,
) -> Result<()> {
    match user {
        None => {
            let new_user = NewUser {
                name,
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

/// Whether names can't have a character, as it breaks lines or shows nothing.
fn is_hidden(c: char) -> bool {
    normalize_display_name(&format!("x{c}x"), 3).is_err()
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

/// Create a contact's user if this host doesn't have them yet, such as when
/// they already left the group again that they wrote in.
pub(super) async fn create_user(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    contact: Aci,
) -> Result<()> {
    let user_ref = user_ref(state, contact);
    match queries::users::get_by_ref(&*state.db_pool, user_ref).await {
        Ok(_) => return Ok(()),
        Err(ApiError::NotFound) => {}
        Err(error) => return Err(error.into()),
    }
    let name = if contact == aci {
        "Note to Self".into()
    } else {
        let contacts = signal.cli.contacts(aci).await?;
        display_name(contact, contacts.iter().find(|it| it.aci == contact))
    };
    sync_user(state, user_name(contact), name, None).await
}

/// The DM channel of a chat, if this host has one.
pub(super) async fn find(
    state: &AppState,
    chat: &Chat,
) -> Result<Option<DmChannel>> {
    let pool = &state.db_pool;
    let known = queries::signal::get_conversations(pool).await?;
    let Some(id) = known.get(chat) else {
        return Ok(None);
    };
    let host = state.config.public_host();
    let dm_channel =
        queries::dm_channels::get_by_id(&**pool, host, *id).await?;
    Ok(Some(dm_channel))
}

/// The DM channel of a chat, created now if it is a new one. There is none for
/// a group that the person isn't in.
pub(super) async fn get(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    chat: &Chat,
) -> Result<Option<DmChannel>> {
    if let Some(dm_channel) = find(state, chat).await? {
        return Ok(Some(dm_channel));
    }
    match chat {
        Chat::Contact(contact) => {
            if !is_same_person(state, signal).await? {
                return Ok(None);
            }
            create_one_to_one(state, signal, aci, *contact)
                .await
                .map(Some)
        }
        // A new one
        Chat::Group(_) => {
            let synced = sync(state, signal, aci).await;
            let dm_channel = find(state, chat).await?;
            if dm_channel.is_none() {
                // Another group may have failed instead
                synced?;
                log::warn!("Skipping something from an unknown Signal group");
            }
            Ok(dm_channel)
        }
    }
}

async fn create_one_to_one(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    contact: Aci,
) -> Result<DmChannel> {
    create_user(state, signal, aci, contact).await?;
    let chat = Chat::Contact(contact);
    let id =
        queries::signal::upsert_conversation(&state.db_pool, &chat).await?;
    let user_ref = user_ref(state, contact);
    let dm_channel = get_or_create(state, signal, id, user_ref).await?;
    let contacts = signal.cli.contacts(aci).await?;
    let known = contacts.iter().find(|known| known.aci == contact);
    queries::signal::update_conversation(
        &state.db_pool,
        id,
        known.and_then(contact_refusal),
        known.map_or(0, |known| known.expires_in),
    )
    .await?;
    Ok(dm_channel)
}

/// The DM channel in which the person talks to one of this host's users,
/// created now unless it exists.
pub(super) async fn get_or_create(
    state: &AppState,
    signal: &Signal,
    id: DmChannelId,
    user_ref: UserRef,
) -> Result<DmChannel> {
    let _creating = signal.creating.lock().await;
    let pool = &*state.db_pool;
    let host = state.config.public_host();
    match queries::dm_channels::get_by_id(pool, host, id).await {
        Err(ApiError::NotFound) => {}
        dm_channel => return Ok(dm_channel?),
    }
    let user_refs = [signal.config.user.clone(), user_ref];
    let members = user_refs
        .iter()
        .map(|user_ref| (user_ref.clone(), DmChannelRole::Member))
        .collect();
    let content = DmChannelContent::OneToOne { user_refs };
    Ok(
        ops::dm_channels::create_with_members(
            state, None, id, content, members,
        )
        .await?,
    )
}

fn contact_refusal(contact: &Contact) -> Option<&'static str> {
    contact
        .is_blocked
        .then_some("You blocked this contact in Signal")
}

async fn sync_group(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    group: &Group,
    known: &HashMap<Chat, DmChannelId>,
) -> Result<()> {
    let chat = Chat::Group(group.id.clone());
    let known = known.get(&chat).copied();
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
            (user_ref, member.role)
        })
        .collect::<HashMap<_, _>>();
    // They keep what they have after leaving, as in Signal
    members.entry(user.clone()).or_insert(DmChannelRole::Member);
    let title = title(&group.title);
    let dm_channel_id = match known {
        Some(dm_channel_id) => {
            let changed =
                ops::dm_channels::set_members(state, dm_channel_id, members);
            match changed.await {
                Err(ApiError::BadRequest(reason)) => {
                    log::error!("Keeping a Signal group's members: {reason}");
                }
                changed => changed?,
            }
            update_title(state, dm_channel_id, title).await?;
            dm_channel_id
        }
        None if members.len() > state.config.max_group_dm_members => {
            log::error!("Skipping a Signal group with too many members");
            return Ok(());
        }
        None => {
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
    let refusal = if !group.is_member {
        Some("You are no longer in this Signal group")
    } else if group.is_ended {
        Some("This Signal group has ended")
    } else if group.only_admins_send
        && group.role(aci) != Some(DmChannelRole::Admin)
    {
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
