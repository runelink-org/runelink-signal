//! The contacts and groups that signal-cli lists.

use runelink_types::dm_channel::DmChannelRole;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Client, LOCAL_TIMEOUT, Result};
use crate::signal::Aci;

/// Someone whose Signal account is known, whether or not they are a contact.
#[derive(Debug, PartialEq, Eq)]
pub struct Contact {
    pub aci: Aci,
    /// What the person calls them.
    pub saved_name: Option<String>,
    /// What they call themselves, which can be anything.
    pub own_name: Option<String>,
    /// Whether the person has them as a contact.
    pub is_saved: bool,
    pub is_blocked: bool,
    /// After how many seconds messages disappear, or 0 if they don't.
    pub expires_in: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Group {
    pub id: String,
    pub title: String,
    pub members: Vec<Member>,
    /// Whether the person is still in it.
    pub is_member: bool,
    pub is_ended: bool,
    pub only_admins_send: bool,
    /// After how many seconds messages disappear, or 0 if they don't.
    pub expires_in: i32,
}

impl Group {
    pub fn role(&self, aci: Aci) -> Option<DmChannelRole> {
        let member = self.members.iter().find(|member| member.aci == aci)?;
        Some(member.role)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct Member {
    pub aci: Aci,
    pub role: DmChannelRole,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonContact {
    uuid: Option<Aci>,
    username: Option<String>,
    name: Option<String>,
    nick_name: Option<String>,
    /// What they are only called in Signal.
    nick_given_name: Option<String>,
    nick_family_name: Option<String>,
    is_hidden: bool,
    is_blocked: bool,
    message_expiration_time: i32,
    profile: Option<JsonProfile>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonProfile {
    given_name: Option<String>,
    family_name: Option<String>,
}

impl JsonContact {
    /// Accounts known only by their phone number have no ACI, and are left
    /// out.
    fn into_contact(self) -> Option<Contact> {
        let named =
            |name: Option<String>| name.filter(|name| !name.trim().is_empty());
        let full = |given: Option<String>, family: Option<String>| {
            let names = [given, family].into_iter().filter_map(named);
            named(Some(names.collect::<Vec<_>>().join(" ")))
        };
        let saved = full(self.nick_given_name, self.nick_family_name)
            .or(named(self.nick_name))
            .or(named(self.name));
        let is_saved = saved.is_some() && !self.is_hidden;
        let profile = self
            .profile
            .and_then(|profile| full(profile.given_name, profile.family_name));
        Some(Contact {
            aci: self.uuid?,
            saved_name: saved,
            own_name: profile.or(named(self.username)),
            is_saved,
            is_blocked: self.is_blocked,
            expires_in: self.message_expiration_time,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonGroup {
    id: String,
    name: Option<String>,
    is_member: bool,
    is_terminated: bool,
    message_expiration_time: i32,
    members: Vec<JsonMember>,
    permission_send_message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonMember {
    uuid: Option<Aci>,
    is_admin: bool,
}

impl From<JsonGroup> for Group {
    fn from(group: JsonGroup) -> Self {
        let members = group.members.into_iter().filter_map(|member| {
            Some(Member {
                aci: member.uuid?,
                role: if member.is_admin {
                    DmChannelRole::Admin
                } else {
                    DmChannelRole::Member
                },
            })
        });
        Self {
            id: group.id,
            title: group.name.unwrap_or_default(),
            members: members.collect(),
            is_member: group.is_member,
            is_ended: group.is_terminated,
            only_admins_send: group.permission_send_message.as_deref()
                == Some("ONLY_ADMINS"),
            expires_in: group.message_expiration_time,
        }
    }
}

impl Client {
    /// Everyone whose account signal-cli has seen.
    pub async fn contacts(&self, aci: Aci) -> Result<Vec<Contact>> {
        let params = json!({ "account": aci, "allRecipients": true });
        let contacts = self
            .call::<Vec<JsonContact>>("listContacts", params, LOCAL_TIMEOUT)
            .await?;
        Ok(contacts
            .into_iter()
            .filter_map(JsonContact::into_contact)
            .collect())
    }

    /// Everyone whose key changed and isn't trusted yet, with the new one.
    pub async fn untrusted(&self, aci: Aci) -> Result<Vec<(Aci, String)>> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Identity {
            uuid: Option<Aci>,
            fingerprint: String,
            trust_level: String,
        }
        let params = json!({ "account": aci });
        let identities = self
            .call::<Vec<Identity>>("listIdentities", params, LOCAL_TIMEOUT)
            .await?;
        Ok(identities
            .into_iter()
            .filter(|identity| identity.trust_level == "UNTRUSTED")
            .filter_map(|identity| Some((identity.uuid?, identity.fingerprint)))
            .filter(|(contact, _)| *contact != aci)
            .collect())
    }

    /// Trust the key that someone has now.
    pub async fn trust(&self, aci: Aci, contact: Aci) -> Result<()> {
        let params = json!({
            "account": aci,
            "recipient": contact,
            "trustAllKnownKeys": true,
        });
        self.call::<Value>("trust", params, LOCAL_TIMEOUT)
            .await
            .map(|_| ())
    }

    pub async fn groups(&self, aci: Aci) -> Result<Vec<Group>> {
        let params = json!({ "account": aci });
        let groups = self
            .call::<Vec<JsonGroup>>("listGroups", params, LOCAL_TIMEOUT)
            .await?;
        Ok(groups.into_iter().map(Group::from).collect())
    }
}
