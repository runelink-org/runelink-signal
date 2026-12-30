//! The JSON that signal-cli 0.14.11 gives out, from `org.asamk.signal.json`
//! and its list commands. Fields that are always null here are still included
//! where signal-cli includes them.

use serde_json::{Value, json};

use crate::world::{Chat, Group, ME, Message, Person, World};

/// The character that stands for a mention in a message's text.
const MENTION: char = '\u{FFFC}';

fn person<'a>(world: &'a World, handle: &str) -> &'a Person {
    world.person(handle).expect("handles are checked first")
}

fn name(person: &Person) -> &str {
    person
        .contact_name
        .as_deref()
        .unwrap_or(&person.profile_name)
}

fn envelope(world: &World, from: &str, sent_at: i64, content: Value) -> Value {
    let person = person(world, from);
    let mut envelope = json!({
        "source": person.number,
        "sourceNumber": person.number,
        "sourceUuid": person.aci,
        "sourceName": name(person),
        "sourceDevice": 1,
        "timestamp": sent_at,
        "serverReceivedTimestamp": sent_at,
        "serverDeliveredTimestamp": sent_at,
        "isUnidentifiedSender": from != ME,
    });
    merge(&mut envelope, content);
    json!({ "account": person_number(world), "envelope": envelope })
}

fn person_number(world: &World) -> Option<&str> {
    person(world, ME).number.as_deref()
}

fn merge(target: &mut Value, more: Value) {
    let (Value::Object(target), Value::Object(more)) = (target, more) else {
        unreachable!("only objects are merged");
    };
    target.extend(more);
}

/// Something sent to a chat: a data message or, when the phone sent it, the
/// copy that the person's other devices get.
pub fn data_envelope(
    world: &World,
    from: &str,
    chat: &Chat,
    sent_at: i64,
    mut data: Value,
) -> Value {
    add_group(world, chat, &mut data);
    let content = if from == ME {
        merge(&mut data, destination(world, chat));
        json!({ "syncMessage": { "sentMessage": data } })
    } else {
        json!({ "dataMessage": data })
    };
    envelope(world, from, sent_at, content)
}

fn add_group(world: &World, chat: &Chat, data: &mut Value) {
    if let Chat::Group(id) = chat
        && data.get("groupInfo").is_none()
        && let Some(group) = world.group_by_id(id)
    {
        merge(data, group_info(group, "DELIVER"));
    }
}

fn group_info(group: &Group, kind: &str) -> Value {
    json!({
        "groupInfo": {
            "groupId": group.id,
            "groupName": group.title,
            "revision": group.revision,
            "type": kind,
        }
    })
}

fn destination(world: &World, chat: &Chat) -> Value {
    let person = match chat {
        Chat::With(handle) => Some(person(world, handle)),
        Chat::Group(_) => None,
    };
    json!({
        "destination": person.map(|person| &person.number),
        "destinationNumber": person.map(|person| &person.number),
        "destinationUuid": person.map(|person| person.aci),
    })
}

pub fn message(world: &World, message: &Message) -> Value {
    let mut text = message.text.clone();
    let mut data = json!({});
    if let Some(handle) = &message.mention
        && let Some(at) = text.find('@')
    {
        text.replace_range(at..=at, &MENTION.to_string());
        let mentioned = person(world, handle);
        // In UTF-16 units, as in Java
        let start = text[..at].encode_utf16().count();
        merge(
            &mut data,
            json!({
                "mentions": [{
                    "name": mentioned.number,
                    "number": mentioned.number,
                    "uuid": mentioned.aci,
                    "start": start,
                    "length": 1,
                }]
            }),
        );
    }
    merge(
        &mut data,
        json!({
            "timestamp": message.sent_at.last(),
            "message": (!text.is_empty()).then_some(text),
            "expiresInSeconds": message.expires_in,
            "isExpirationUpdate": false,
            "viewOnce": message.view_once,
        }),
    );
    if let Some(quote) = &message.quote {
        let author = person(world, &quote.author);
        merge(
            &mut data,
            json!({
                "quote": {
                    "id": quote.sent_at,
                    "author": author.number,
                    "authorNumber": author.number,
                    "authorUuid": author.aci,
                    "text": quote.text,
                    "attachments": [],
                }
            }),
        );
    }
    if !message.attachments.is_empty() {
        let attachments = message
            .attachments
            .iter()
            .map(|content_type| {
                json!({
                    "contentType": content_type,
                    "filename": null,
                    "id": "simulated",
                    "size": 1024,
                    "width": null,
                    "height": null,
                    "caption": null,
                    "uploadTimestamp": message.sent_at[0],
                    "isVoiceNote": content_type.starts_with("audio/"),
                })
            })
            .collect::<Vec<_>>();
        merge(&mut data, json!({ "attachments": attachments }));
    }
    if message.is_sticker {
        merge(
            &mut data,
            json!({ "sticker": { "packId": "00", "stickerId": 1 } }),
        );
    }
    data
}

pub fn edit_envelope(world: &World, edited: &Message, target: i64) -> Value {
    let mut data = message(world, edited);
    add_group(world, &edited.chat, &mut data);
    let sent_at = *edited.sent_at.last().unwrap();
    let edit = json!({
        "editMessage": {
            "targetSentTimestamp": target,
            "dataMessage": data,
        }
    });
    let content = if edited.from == ME {
        let mut sent = destination(world, &edited.chat);
        merge(&mut sent, edit);
        json!({ "syncMessage": { "sentMessage": sent } })
    } else {
        edit
    };
    envelope(world, &edited.from, sent_at, content)
}

pub fn delete(
    world: &World,
    message: &Message,
    from: &str,
    sent_at: i64,
) -> Value {
    let target = message.sent_at.last();
    let mut data = json!({
        "timestamp": sent_at,
        "message": null,
        "expiresInSeconds": 0,
    });
    merge(
        &mut data,
        if message.from == from {
            json!({
                "remoteDelete": {
                    "targetTimestamp": target,
                    "timestamp": target,
                }
            })
        } else {
            let author = person(world, &message.from);
            json!({
                "adminDelete": {
                    "targetAuthor": author.number,
                    "targetAuthorNumber": author.number,
                    "targetAuthorUuid": author.aci,
                    "targetTimestamp": target,
                    "targetSentTimestamp": target,
                }
            })
        },
    );
    data
}

pub fn reaction(
    world: &World,
    message: &Message,
    emoji: &str,
    sent_at: i64,
) -> Value {
    let author = person(world, &message.from);
    json!({
        "timestamp": sent_at,
        "message": null,
        "expiresInSeconds": 0,
        "reaction": {
            "emoji": emoji,
            "targetAuthor": author.number,
            "targetAuthorNumber": author.number,
            "targetAuthorUuid": author.aci,
            "targetSentTimestamp": message.sent_at.last(),
            "isRemove": false,
        }
    })
}

pub fn timer(seconds: u32, sent_at: i64) -> Value {
    json!({
        "timestamp": sent_at,
        "message": null,
        "expiresInSeconds": seconds,
        "isExpirationUpdate": true,
    })
}

pub fn group_update(group: &Group, sent_at: i64) -> Value {
    let mut data = json!({
        "timestamp": sent_at,
        "message": null,
        "expiresInSeconds": group.expires_in,
    });
    merge(&mut data, group_info(group, "UPDATE"));
    data
}

pub fn typing(
    world: &World,
    from: &str,
    chat: &Chat,
    sent_at: i64,
    stop: bool,
) -> Value {
    let mut typing = json!({
        "action": if stop { "STOPPED" } else { "STARTED" },
        "timestamp": sent_at,
    });
    if let Chat::Group(id) = chat {
        merge(&mut typing, json!({ "groupId": id }));
    }
    envelope(world, from, sent_at, json!({ "typingMessage": typing }))
}

pub fn read_on_phone(world: &World, message: &Message, sent_at: i64) -> Value {
    let author = person(world, &message.from);
    let content = json!({
        "syncMessage": {
            "readMessages": [{
                "sender": author.number,
                "senderNumber": author.number,
                "senderUuid": author.aci,
                "timestamp": message.sent_at.last(),
            }]
        }
    });
    envelope(world, ME, sent_at, content)
}

pub fn contacts_changed(world: &World, sent_at: i64) -> Value {
    let content = json!({ "syncMessage": { "type": "CONTACTS_SYNC" } });
    envelope(world, ME, sent_at, content)
}

/// Something that signal-cli couldn't decrypt, which it still tells about.
pub fn undecryptable(world: &World, from: &str, sent_at: i64) -> Value {
    let kind = "ProtocolInvalidMessageException";
    exception(world, from, sent_at, "invalid message", kind)
}

/// Something that signal-cli keeps until it trusts the sender's new key.
pub fn untrusted(world: &World, from: &str, sent_at: i64) -> Value {
    let kind = "UntrustedIdentityException";
    exception(world, from, sent_at, "Untrusted identity", kind)
}

fn exception(
    world: &World,
    from: &str,
    sent_at: i64,
    message: &str,
    kind: &str,
) -> Value {
    let mut event = envelope(world, from, sent_at, json!({}));
    merge(
        &mut event,
        json!({ "exception": { "message": message, "type": kind } }),
    );
    event
}

pub fn contact(person: &Person) -> Value {
    let (given_name, family_name) = person
        .profile_name
        .split_once(' ')
        .unwrap_or((&person.profile_name, ""));
    json!({
        "number": person.number,
        "uuid": person.aci,
        "username": null,
        "name": person.contact_name.as_deref().unwrap_or_default(),
        "givenName": person.contact_name,
        "familyName": null,
        "nickName": null,
        "nickGivenName": person.nickname,
        "nickFamilyName": null,
        "note": null,
        "color": null,
        "isArchived": false,
        "isBlocked": person.is_blocked,
        "isHidden": false,
        "messageExpirationTime": person.expires_in,
        "profileSharing": true,
        "unregistered": person.number.is_none(),
        "profile": {
            "lastUpdateTimestamp": 0,
            "givenName": given_name,
            "familyName": family_name,
            "about": null,
            "aboutEmoji": null,
            "hasAvatar": false,
            "mobileCoinAddress": null,
            "badges": [],
        },
    })
}

pub fn group(world: &World, group: &Group) -> Value {
    let address = |handle: &String| {
        let person = person(world, handle);
        json!({ "number": person.number, "uuid": person.aci })
    };
    let members = group
        .members
        .iter()
        .map(|(handle, is_admin)| {
            let mut member = address(handle);
            merge(&mut member, json!({ "isAdmin": is_admin }));
            member
        })
        .collect::<Vec<_>>();
    let admins = group
        .members
        .iter()
        .filter(|(_, is_admin)| **is_admin)
        .map(|(handle, _)| address(handle))
        .collect::<Vec<_>>();
    let mut listed = json!({
        "id": group.id,
        "name": group.title,
        "description": null,
        "isMember": group.members.contains_key(ME),
        "isBlocked": false,
        "messageExpirationTime": group.expires_in,
        "members": members,
        "pendingMembers": [],
        "requestingMembers": [],
        "admins": admins,
        "banned": [],
        "permissionAddMember": "EVERY_MEMBER",
        "permissionEditDetails": "EVERY_MEMBER",
        "permissionSendMessage": if group.only_admins_send {
            "ONLY_ADMINS"
        } else {
            "EVERY_MEMBER"
        },
        "groupInviteLink": null,
        "isTerminated": false,
    });
    if world.hides_groups {
        let unknown = json!({
            "name": null, "isMember": false, "members": [], "admins": [],
        });
        merge(&mut listed, unknown);
    }
    listed
}

/// signal-cli only keeps the key of someone's current phone.
pub fn identity(person: &Person, now: i64) -> Value {
    let is_listed = person.key_listed_at <= now;
    let phone = person.known_phone - u32::from(!is_listed);
    json!({
        "number": person.number,
        "uuid": person.aci,
        "fingerprint": format!("05 {} {:02}", person.aci.simple(), phone),
        "safetyNumber": format!("{phone:060}"),
        "scannableSafetyNumber": null,
        "trustLevel": if person.is_trusted || !is_listed {
            "TRUSTED_UNVERIFIED"
        } else {
            "UNTRUSTED"
        },
        "addedTimestamp": person.key_added_at,
    })
}
