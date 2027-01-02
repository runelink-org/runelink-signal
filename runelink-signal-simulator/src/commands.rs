//! signal-cli's commands, as the linked device runs them. Only those that the
//! adapter uses are here, and wrong parameters are refused, so that a mistake
//! doesn't pass unnoticed.

use std::{collections::BTreeMap, fs, path::PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use crate::{
    shapes,
    world::{
        Attachment, Chat, Fault, Group, ME, Message, Person, Quote, World,
    },
};

const USER_ERROR: i64 = -1;
const IO_ERROR: i64 = -3;
const UNTRUSTED_KEY_ERROR: i64 = -4;
const RATE_LIMIT_ERROR: i64 = -5;
const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;

#[derive(Debug, Serialize, Deserialize)]
pub struct Failure {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

impl Failure {
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn user(message: impl Into<String>) -> Self {
        Self::new(USER_ERROR, message)
    }
}

/// What came of a command, and what signal-cli does before it says so.
#[derive(Debug, Serialize, Deserialize)]
pub struct Outcome {
    pub result: Result<Value, Failure>,
    #[serde(default)]
    pub crashes: bool,
    #[serde(default)]
    pub delay_ms: u64,
}

type CommandResult = Result<Value, Failure>;

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, Failure> {
    serde_json::from_value(params)
        .map_err(|error| Failure::new(INVALID_PARAMS, error.to_string()))
}

/// Whom something is sent to.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Target {
    #[serde(default)]
    recipient: Vec<String>,
    group_id: Option<String>,
    #[serde(default)]
    note_to_self: bool,
}

impl World {
    /// Run a command for the linked device.
    pub fn run(&mut self, method: &str, params: Value) -> Outcome {
        let sends = matches!(
            method,
            "send"
                | "remoteDelete"
                | "sendReaction"
                | "updateGroup"
                | "quitGroup"
        );
        let fault = if !sends {
            None
        } else if self.is_offline {
            Some(Fault::NetworkFailure)
        } else {
            self.send_faults.pop_front()
        };
        if fault == Some(Fault::CrashBeforeSend) {
            return Outcome {
                result: Ok(Value::Null),
                crashes: true,
                delay_ms: 0,
            };
        }
        Outcome {
            result: self.command(method, params, fault),
            crashes: fault == Some(Fault::CrashAfterSend),
            delay_ms: if fault == Some(Fault::SlowSend) {
                5000
            } else {
                0
            },
        }
    }

    fn command(
        &mut self,
        method: &str,
        params: Value,
        fault: Option<Fault>,
    ) -> CommandResult {
        match method {
            "listContacts" => {
                let contacts = self
                    .people
                    .iter()
                    .filter(|person| person.handle != ME)
                    .map(shapes::contact)
                    .collect();
                Ok(Value::Array(contacts))
            }
            "listGroups" => {
                let groups = self
                    .groups
                    .iter()
                    .map(|group| shapes::group(self, group))
                    .collect();
                Ok(Value::Array(groups))
            }
            "listIdentities" => {
                let now = self.now();
                let identity = |person| shapes::identity(person, now);
                Ok(self.people.iter().map(identity).collect())
            }
            "send" => self.send(parse(params)?, fault),
            "remoteDelete" => self.remote_delete(parse(params)?, fault),
            "sendReaction" => self.send_reaction(parse(params)?, fault),
            "trust" => self.trust(parse(params)?),
            "sendTyping" => self.send_typing(parse(params)?),
            "updateGroup" => self.update_group(parse(params)?, fault),
            "quitGroup" => self.quit_group(parse(params)?, fault),
            _ => Err(Failure::new(METHOD_NOT_FOUND, "Method not implemented")),
        }
    }

    fn chat_of(&self, target: &Target) -> Result<Chat, Failure> {
        match (target.recipient.as_slice(), &target.group_id) {
            ([], None) if target.note_to_self => Ok(Chat::With(ME.into())),
            ([aci], None) if !target.note_to_self => self
                .person_by_aci(aci)
                .map(|person| Chat::With(person.handle.clone()))
                .ok_or_else(|| {
                    Failure::user(format!("The user {aci} is not registered."))
                }),
            ([], Some(id)) if !target.note_to_self => {
                let group = self.group_by_id(id).ok_or_else(|| {
                    Failure::user(format!("Group not found: {id}"))
                })?;
                match group.members.get(ME) {
                    None => Err(Failure::user(format!(
                        "User is not a member in group: {} ({id})",
                        group.title
                    ))),
                    Some(_) => Ok(Chat::Group(id.clone())),
                }
            }
            _ => Err(Failure::user("Expected exactly one recipient")),
        }
    }

    fn check_may_send(&self, chat: &Chat) -> Result<(), Failure> {
        if let Chat::Group(id) = chat
            && let Some(group) = self.group_by_id(id)
            && group.only_admins_send
            && group.members.get(ME) != Some(&true)
        {
            return Err(Failure::user(format!(
                "User is not allowed to send message to group: {} ({id})",
                group.title
            )));
        }
        Ok(())
    }

    /// Who gets what is sent to a chat, other than the person.
    fn recipients(&self, chat: &Chat) -> Vec<&Person> {
        match chat {
            Chat::With(handle) => self.person(handle).into_iter().collect(),
            Chat::Group(id) => self
                .group_by_id(id)
                .into_iter()
                .flat_map(|group| group.members.keys())
                .filter(|handle| *handle != ME)
                .filter_map(|handle| self.person(handle).ok())
                .collect(),
        }
    }

    /// The chat that something for this one ends up in. signal-cli looks an
    /// account up again by its number if it is gone, and then writes to
    /// whoever has the number now.
    fn redirected(&mut self, chat: Chat) -> Chat {
        let Chat::With(handle) = &chat else {
            return chat;
        };
        let gone = match self.person_mut(handle) {
            Ok(person) if !person.is_registered => person.number.take(),
            _ => None,
        };
        gone.and_then(|number| {
            self.people.iter().find(|person| {
                person.is_registered && person.number.as_ref() == Some(&number)
            })
        })
        .map_or(chat, |person| Chat::With(person.handle.clone()))
    }

    /// The result of sending at `sent_at` to a chat, and whether anyone got it.
    fn sent(
        &mut self,
        chat: &Chat,
        sent_at: i64,
        fault: Option<Fault>,
    ) -> (CommandResult, bool) {
        let failure = match fault {
            Some(Fault::RateLimit) => Some("RATE_LIMIT_FAILURE"),
            Some(Fault::NetworkFailure | Fault::PartialSend) => {
                Some("NETWORK_FAILURE")
            }
            Some(Fault::Unregistered) => Some("UNREGISTERED_FAILURE"),
            _ => None,
        };
        let recipients = self
            .recipients(chat)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let results = recipients
            .iter()
            .enumerate()
            .map(|(index, person)| {
                let failure = if !person.is_registered {
                    Some("UNREGISTERED_FAILURE")
                } else if !self.sees_trusted_key(&person.handle) {
                    Some("IDENTITY_FAILURE")
                } else {
                    failure.filter(|_| {
                        fault != Some(Fault::PartialSend) || index == 0
                    })
                };
                let mut result = json!({
                    "recipientAddress": {
                        "uuid": (!person.hides_aci).then_some(person.aci),
                        "number": person.number,
                        "username": null,
                    },
                    "type": failure.unwrap_or("SUCCESS"),
                });
                if let Chat::Group(id) = chat {
                    result["groupId"] = json!(id);
                }
                if failure == Some("RATE_LIMIT_FAILURE") {
                    result["retryAfterSeconds"] = json!(60);
                }
                result
            })
            .collect::<Vec<_>>();
        let reached = results.iter().any(|result| result["type"] == "SUCCESS");
        let result = json!({ "timestamp": sent_at, "results": results });
        // Nobody else in the group counts as success in signal-cli
        if reached || recipients.is_empty() {
            return (Ok(result), true);
        }
        let all_failed_with = |kind: &str| {
            let results = result["results"].as_array().into_iter().flatten();
            results.into_iter().all(|result| result["type"] == kind)
        };
        let (code, message) = if all_failed_with("IDENTITY_FAILURE") {
            (
                UNTRUSTED_KEY_ERROR,
                "Failed to send message due to untrusted identities",
            )
        } else if all_failed_with("RATE_LIMIT_FAILURE") {
            (
                RATE_LIMIT_ERROR,
                "Failed to send message due to rate limiting",
            )
        } else {
            (USER_ERROR, "Failed to send message")
        };
        let failure = Failure {
            data: Some(json!({ "response": result })),
            ..Failure::new(code, message)
        };
        (Err(failure), false)
    }

    fn send(&mut self, params: Send, fault: Option<Fault>) -> CommandResult {
        let chat = self.chat_of(&params.target)?;
        self.check_may_send(&chat)?;
        let chat = self.redirected(chat);
        let now = self.now();
        let sent_at = match (params.timestamp, params.edit_timestamp) {
            (Some(_), Some(_)) => {
                return Err(Failure::user(
                    "A message timestamp cannot be combined with editing a \
                     message",
                ));
            }
            (Some(timestamp), None) if timestamp <= 0 || timestamp >= now => {
                return Err(Failure::user("Invalid timestamp"));
            }
            (timestamp, _) => timestamp.unwrap_or(now),
        };
        if params.message.is_empty() && params.attachments.is_empty() {
            return Err(Failure::user("Message is empty"));
        }
        let attachments = params
            .attachments
            .iter()
            .map(read_attachment)
            .collect::<Result<_, _>>()?;
        let (result, reached) = self.sent(&chat, sent_at, fault);
        if !reached {
            return result;
        }
        if let Some(target) = params.edit_timestamp {
            // People's apps ignore edits of what they don't have
            if let Some(index) = self.sent_at(ME, target) {
                self.messages[index].text = params.message;
                self.messages[index].sent_at.push(sent_at);
            }
            return result;
        }
        let quote = match (params.quote_timestamp, params.quote_author) {
            (Some(sent_at), Some(author)) => Some(Quote {
                sent_at,
                author: self
                    .person_by_aci(&author)
                    .ok_or_else(|| Failure::user("Unknown quote author"))?
                    .handle
                    .clone(),
                text: params.quote_message.unwrap_or_default(),
            }),
            (None, None) => None,
            _ => return Err(Failure::user("Incomplete quote")),
        };
        self.messages.push(Message {
            expires_in: self.expires_in(&chat),
            chat,
            from: ME.into(),
            sent_at: vec![sent_at],
            text: params.message,
            deleted: false,
            quotes: quote.as_ref().map(|quote| quote.text.clone()),
            quote,
            attachments,
            view_once: false,
            reactions: BTreeMap::new(),
            mention: None,
        });
        result
    }

    fn remote_delete(
        &mut self,
        params: RemoteDelete,
        fault: Option<Fault>,
    ) -> CommandResult {
        let chat = self.chat_of(&params.target)?;
        let chat = self.redirected(chat);
        let now = self.now();
        let (result, reached) = self.sent(&chat, now, fault);
        if reached
            && let Some(index) = self.sent_at(ME, params.target_timestamp)
        {
            self.messages[index].deleted = true;
        }
        result
    }

    fn send_reaction(
        &mut self,
        params: SendReaction,
        fault: Option<Fault>,
    ) -> CommandResult {
        let chat = self.chat_of(&params.target)?;
        self.check_may_send(&chat)?;
        let author = self
            .person_by_aci(&params.target_author)
            .ok_or_else(|| Failure::user("Unknown target author"))?
            .handle
            .clone();
        let chat = self.redirected(chat);
        let now = self.now();
        let (result, reached) = self.sent(&chat, now, fault);
        // People's apps ignore reactions to what they don't have
        if reached
            && let Some(index) = self.sent_at(&author, params.target_timestamp)
            && self.messages[index].chat == chat
            && !self.messages[index].deleted
        {
            let emoji = (!params.remove).then_some(params.emoji);
            self.messages[index].react(ME, emoji);
        }
        result
    }

    /// Trust the key that is known, as nothing else is simulated.
    fn trust(&mut self, params: Trust) -> CommandResult {
        if !params.trust_all_known_keys {
            return Err(Failure::user(
                "You need to specify the fingerprint/safety number you have \
                 verified with -v SAFETY_NUMBER",
            ));
        }
        let handle = self
            .person_by_aci(&params.recipient)
            .ok_or_else(|| {
                Failure::user(
                    "Failed to set the trust for this number, make sure the \
                     number is correct.",
                )
            })?
            .handle
            .clone();
        if let Ok(person) = self.person_mut(&handle) {
            person.is_trusted = true;
        }
        self.release_untrusted();
        Ok(json!({}))
    }

    fn send_typing(&mut self, params: Typing) -> CommandResult {
        let chat = self.chat_of(&params.target)?;
        self.typing.retain(|typing| *typing != chat);
        if !params.stop {
            self.typing.push(chat);
        }
        Ok(json!({}))
    }

    fn update_group(
        &mut self,
        params: UpdateGroup,
        fault: Option<Fault>,
    ) -> CommandResult {
        let mut handles = BTreeMap::new();
        for aci in [
            &params.member,
            &params.remove_member,
            &params.admin,
            &params.remove_admin,
        ]
        .into_iter()
        .flatten()
        {
            let person = self.person_by_aci(aci).ok_or_else(|| {
                Failure::user(format!("The user {aci} is not registered."))
            })?;
            handles.insert(aci.clone(), person.handle.clone());
        }
        let handle = |aci: &String| handles[aci].clone();
        if fault == Some(Fault::NetworkFailure) {
            return Err(Failure::new(
                IO_ERROR,
                "Failed to send message: timeout (SocketTimeoutException)",
            ));
        }
        let (index, is_new) = match &params.group_id {
            Some(id) => {
                let chat = self.chat_of(&Target {
                    recipient: Vec::new(),
                    group_id: Some(id.clone()),
                    note_to_self: false,
                })?;
                let Chat::Group(id) = chat else {
                    unreachable!("a group ID names a group");
                };
                let index = self.groups.iter().position(|g| g.id == id);
                (index.expect("the group was just found"), false)
            }
            None => {
                let title = params.name.as_deref().unwrap_or_default();
                self.groups.push(Group::new(title, &[(ME, true)]));
                (self.groups.len() - 1, true)
            }
        };
        let is_admin = self.groups[index].members.get(ME) == Some(&true);
        let needs_admin = !params.remove_member.is_empty()
            || !params.admin.is_empty()
            || !params.remove_admin.is_empty();
        if needs_admin && !is_admin {
            return Err(Failure::new(
                -32603,
                "Failed to send message: 403 (AuthorizationFailedException)",
            ));
        }
        let group = &mut self.groups[index];
        if let Some(name) = params.name {
            group.title = name;
        }
        for aci in &params.member {
            group.members.entry(handle(aci)).or_insert(false);
        }
        for aci in &params.remove_member {
            group.members.remove(&handle(aci));
        }
        for (acis, is_admin) in
            [(&params.admin, true), (&params.remove_admin, false)]
        {
            for aci in acis {
                if let Some(member) = group.members.get_mut(&handle(aci)) {
                    *member = is_admin;
                }
            }
        }
        group.revision += 1;
        let id = group.id.clone();
        let now = self.now();
        let (result, _) = self.sent(&Chat::Group(id.clone()), now, None);
        let mut result = result?;
        if is_new {
            result["groupId"] = json!(id);
        }
        Ok(result)
    }

    fn quit_group(
        &mut self,
        params: QuitGroup,
        fault: Option<Fault>,
    ) -> CommandResult {
        let chat = self.chat_of(&Target {
            recipient: Vec::new(),
            group_id: Some(params.group_id.clone()),
            note_to_self: false,
        })?;
        let index = self
            .groups
            .iter()
            .position(|group| group.id == params.group_id)
            .expect("the group was just found");
        let members = &self.groups[index].members;
        let is_last_admin = members.get(ME) == Some(&true)
            && members.values().filter(|is_admin| **is_admin).count() == 1
            && members.len() > 1;
        if is_last_admin {
            return Err(Failure::user(
                "You need to specify a new admin with --admin: User is the \
                 last admin in group",
            ));
        }
        let now = self.now();
        let (result, _) = self.sent(&chat, now, fault);
        self.groups[index].members.remove(ME);
        self.groups[index].revision += 1;
        result
    }
}

/// signal-cli names a file by its path, and guesses what it is from that.
fn read_attachment(path: &PathBuf) -> Result<Attachment, Failure> {
    let file = fs::read(path).map_err(|error| {
        let path = path.display();
        Failure::new(
            INTERNAL_ERROR,
            format!("{path}: {error} (AttachmentInvalidException)"),
        )
    })?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    Ok(Attachment {
        id: String::new(),
        content_type: String::new(),
        name: Some(name.into()),
        size: file.len() as u64,
        text: String::from_utf8(file).ok(),
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Send {
    #[serde(flatten)]
    target: Target,
    message: String,
    #[serde(default)]
    attachments: Vec<PathBuf>,
    timestamp: Option<i64>,
    edit_timestamp: Option<i64>,
    quote_timestamp: Option<i64>,
    quote_author: Option<String>,
    quote_message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteDelete {
    #[serde(flatten)]
    target: Target,
    target_timestamp: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendReaction {
    #[serde(flatten)]
    target: Target,
    emoji: String,
    target_author: String,
    target_timestamp: i64,
    #[serde(default)]
    remove: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Trust {
    recipient: String,
    #[serde(default)]
    trust_all_known_keys: bool,
}

#[derive(Deserialize)]
struct Typing {
    #[serde(flatten)]
    target: Target,
    #[serde(default)]
    stop: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateGroup {
    group_id: Option<String>,
    name: Option<String>,
    #[serde(default)]
    member: Vec<String>,
    #[serde(default)]
    remove_member: Vec<String>,
    #[serde(default)]
    admin: Vec<String>,
    #[serde(default)]
    remove_admin: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct QuitGroup {
    group_id: String,
}
