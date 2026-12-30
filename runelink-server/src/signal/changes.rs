//! Starts chats and changes groups in Signal for the person. Signal decides, so
//! a change is made there first, and this host then follows it as it follows
//! all others.

use runelink_types::{
    UserRef,
    dm_channel::{DmChannel, DmChannelRole, NewDmChannel},
};

use super::{
    Aci, Error, Signal,
    cli::{self, Group, GroupUpdate},
    conversations,
};
use crate::{
    auth::Authorization,
    error::{ApiError, ApiResult},
    queries::{self, signal::Chat},
    state::AppState,
};

impl From<Error> for ApiError {
    fn from(error: Error) -> Self {
        let error = match error {
            Error::Host(error) => return error,
            Error::Cli(error) => error,
        };
        log::warn!("Couldn't change something in Signal: {error}");
        ApiError::BadRequest(
            match error {
                cli::Error::Refused(error) if error.is_refusal() => {
                    "Signal refused this, so try it on your phone"
                }
                cli::Error::Unreachable(_) => {
                    "Signal can't be reached right now, so try again later"
                }
                _ => {
                    "Signal may not have made this change, so check on your \
                     phone"
                }
            }
            .into(),
        )
    }
}

/// Start a chat, or find it if there already is one with the contact.
pub async fn create(
    state: &AppState,
    signal: &Signal,
    new_dm_channel: &NewDmChannel,
) -> ApiResult<DmChannel> {
    let aci = account(state, signal).await?;
    let chat = match new_dm_channel {
        NewDmChannel::OneToOne { user_ref } => {
            Chat::Contact(contact(state, user_ref).await?)
        }
        NewDmChannel::Group { title, user_refs } => {
            let title = check_title(title.as_deref().unwrap_or_default())?;
            let mut members = Vec::new();
            for user_ref in user_refs {
                if *user_ref != signal.config.user {
                    members.push(contact(state, user_ref).await?);
                }
            }
            let id = signal
                .cli
                .create_group(aci, title, &members)
                .await
                .map_err(Error::from)?;
            Chat::Group(id)
        }
    };
    match (conversations::get(state, signal, aci, &chat).await, chat) {
        (Ok(Some(dm_channel)), _) => Ok(dm_channel),
        (Err(error), Chat::Contact(_)) => Err(error.into()),
        (created, _) => {
            log::error!("Couldn't mirror a new group: {created:?}");
            Err(shows_later())
        }
    }
}

/// So that nobody tries again what already worked.
fn shows_later() -> ApiError {
    ApiError::BadRequest(
        "Signal made this change, which shows up here later".into(),
    )
}

fn check_title(title: &str) -> ApiResult<&str> {
    match title.trim() {
        "" => Err(ApiError::BadRequest("Signal groups need a title".into())),
        title => Ok(title),
    }
}

/// Change a group's title.
pub async fn rename(
    state: &AppState,
    signal: &Signal,
    group: &DmChannel,
    title: &str,
) -> ApiResult<()> {
    let update = GroupUpdate {
        name: Some(check_title(title)?.into()),
        ..Default::default()
    };
    let (aci, group) = find_group(state, signal, group).await?;
    change(state, signal, aci, &group.id, update).await
}

/// Add a member to a group.
pub async fn add_member(
    state: &AppState,
    signal: &Signal,
    group: &DmChannel,
    user_ref: &UserRef,
    role: DmChannelRole,
) -> ApiResult<()> {
    let person = person(state, signal, user_ref).await?;
    let (aci, group) = find_group(state, signal, group).await?;
    if group.role(person).is_some() {
        return Err(ApiError::Conflict(format!(
            "{user_ref} is already a member of the Signal group"
        )));
    }
    let update = GroupUpdate {
        member: vec![person],
        admin: match role {
            DmChannelRole::Admin => vec![person],
            DmChannelRole::Member => Vec::new(),
        },
        ..Default::default()
    };
    change(state, signal, aci, &group.id, update).await?;
    let groups = signal.cli.groups(aci).await.map_err(Error::from)?;
    let is_member = groups
        .iter()
        .find(|changed| changed.id == group.id)
        .is_some_and(|changed| changed.role(person).is_some());
    if !is_member {
        return Err(ApiError::BadRequest(
            "They were invited, and join once they accept".into(),
        ));
    }
    Ok(())
}

/// Change the role of a group's member.
pub async fn set_role(
    state: &AppState,
    signal: &Signal,
    group: &DmChannel,
    user_ref: &UserRef,
    role: DmChannelRole,
) -> ApiResult<()> {
    let person = person(state, signal, user_ref).await?;
    let (aci, group) = find_group(state, signal, group).await?;
    let mut update = GroupUpdate::default();
    match (group.role(person), role) {
        // signal-cli would add them
        (None, _) => return Err(ApiError::NotFound),
        (Some(current), role) if current == role => return Ok(()),
        (_, DmChannelRole::Admin) => update.admin.push(person),
        (_, DmChannelRole::Member) => update.remove_admin.push(person),
    }
    change(state, signal, aci, &group.id, update).await
}

/// Remove a member from a group, or leave it, which also deletes it here.
pub async fn remove_member(
    state: &AppState,
    signal: &Signal,
    dm_channel: &DmChannel,
    user_ref: &UserRef,
) -> ApiResult<()> {
    let person = person(state, signal, user_ref).await?;
    let (aci, group) = find_group(state, signal, dm_channel).await?;
    if person != aci {
        if group.role(person).is_none() {
            return Err(ApiError::NotFound);
        }
        let update = GroupUpdate {
            remove_member: vec![person],
            ..Default::default()
        };
        return change(state, signal, aci, &group.id, update).await;
    }
    // They may have left on their phone before
    if group.is_member {
        let has_other_admin = group.members.iter().any(|member| {
            member.aci != aci && member.role == DmChannelRole::Admin
        });
        if group.members.len() > 1
            && group.role(aci) == Some(DmChannelRole::Admin)
            && !has_other_admin
        {
            return Err(ApiError::BadRequest(
                "You are this Signal group's only admin, so make someone else \
                 an admin before you leave"
                    .into(),
            ));
        }
        signal
            .cli
            .quit_group(aci, &group.id)
            .await
            .map_err(Error::from)?;
    }
    // The person first, so that they don't see the others go
    let pool = &state.db_pool;
    let members =
        queries::dm_channels::get_members(&**pool, dm_channel.id).await?;
    let others = members
        .iter()
        .map(|member| member.user.as_ref())
        .filter(|member| member != user_ref);
    for user_ref in std::iter::once(user_ref.clone()).chain(others) {
        state
            .actors
            .delete_dm_membership(
                dm_channel.id,
                user_ref.clone(),
                Authorization::host(),
            )
            .await?;
        state.presence.left(user_ref);
    }
    queries::signal::delete_conversation(pool, dm_channel.id).await
}

/// Change a group in Signal, and then here.
async fn change(
    state: &AppState,
    signal: &Signal,
    aci: Aci,
    group_id: &str,
    update: GroupUpdate,
) -> ApiResult<()> {
    signal
        .cli
        .update_group(aci, group_id, update)
        .await
        .map_err(Error::from)?;
    conversations::sync(state, signal, aci)
        .await
        .map_err(|error| {
            log::error!("Couldn't mirror a group that was changed: {error}");
            shows_later()
        })
}

/// The account to change something with, for the person it was linked for.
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

/// A group as Signal has it now, which can be ahead of this host.
async fn find_group(
    state: &AppState,
    signal: &Signal,
    group: &DmChannel,
) -> ApiResult<(Aci, Group)> {
    let aci = account(state, signal).await?;
    let pool = &state.db_pool;
    let known = queries::signal::get_conversations(pool).await?;
    let groups = signal.cli.groups(aci).await.map_err(Error::from)?;
    groups
        .into_iter()
        .find(|listed| {
            let id = known.get(&Chat::Group(listed.id.clone()));
            id == Some(&group.id)
        })
        // Or else signal-cli can't load its details
        .filter(|group| !group.members.is_empty())
        .map(|group| (aci, group))
        .ok_or_else(|| {
            ApiError::BadRequest(
                "Signal doesn't know this group right now, so try again later"
                    .into(),
            )
        })
}

/// The account of the person or one of their contacts.
async fn person(
    state: &AppState,
    signal: &Signal,
    user_ref: &UserRef,
) -> ApiResult<Aci> {
    if *user_ref == signal.config.user {
        return account(state, signal).await;
    }
    contact(state, user_ref).await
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
