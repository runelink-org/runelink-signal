//! What signal-cli's events say, as `org.asamk.signal.json` writes them.

use std::collections::HashMap;

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    queries::signal::{Chat, Target},
    signal::{Aci, markdown},
};

/// The most bytes of text that fit in a message itself. Longer text is attached
/// too, and signal-cli then gives all of it, unless it couldn't download that.
const MAX_TEXT_BYTES: usize = 2048;

/// The character that stands for a mention in a message's text.
const MENTION: char = '\u{fffc}';

const UNTRUSTED: &str = "UntrustedIdentityException";

/// Something that happened in Signal.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The person's contacts or groups may have changed.
    RosterChanged,
    /// Something is from someone whose key signal-cli doesn't trust. It keeps
    /// that until it does.
    Untrusted,
    /// Something couldn't be decrypted, which is from this account if
    /// signal-cli can tell.
    Undecryptable(Option<Aci>),
    /// The person's phone sent something to an account that signal-cli doesn't
    /// know.
    Unaddressed,
    Message(Message),
    Edit {
        /// When the version that it replaces was sent.
        target_sent_at: i64,
        message: Message,
    },
    Delete {
        chat: Chat,
        by: Aci,
        /// Who wrote the message, which is someone else if a group's admin
        /// deletes it.
        author: Aci,
        target_sent_at: i64,
    },
    Reaction(Reaction),
    /// The person read these on their phone.
    Read(Vec<Target>),
    Typing {
        chat: Chat,
        who: Aci,
        /// Whether they stopped.
        stopped: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Reaction {
    pub chat: Chat,
    pub by: Aci,
    pub target: Target,
    pub emoji: String,
    /// Whether it is taken back, rather than replacing an earlier one.
    pub is_removal: bool,
    /// In Unix milliseconds.
    pub sent_at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Message {
    pub chat: Chat,
    pub author: Aci,
    /// In Unix milliseconds, which names the message along with its author.
    pub sent_at: i64,
    pub text: Text,
    /// Lines that stand for what can only be seen in Signal.
    pub placeholders: Vec<&'static str>,
    pub files: Vec<File>,
    /// The IDs of view-once media, which signal-cli downloaded too.
    pub view_once: Vec<String>,
    pub quote: Option<Quote>,
    /// After how many seconds it disappears, or 0 if it doesn't.
    pub expires_in: i32,
}

/// A file that came with a message.
#[derive(Debug, PartialEq, Eq)]
pub struct File {
    /// What signal-cli stores it as.
    pub id: Option<String>,
    /// What the sender calls it, or what it is.
    pub name: String,
    pub content_type: String,
    /// The line that stands for it if it can't be shown.
    pub placeholder: &'static str,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Quote {
    pub author: Aci,
    pub sent_at: i64,
    pub text: Text,
}

/// Text in which mentions still need names.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Text {
    pub body: String,
    mentions: Vec<Mention>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Mention {
    uuid: Option<Aci>,
    /// Where the character that stands for it is, in UTF-16 units.
    start: usize,
    length: usize,
}

impl Text {
    pub fn mentioned(&self) -> impl Iterator<Item = Aci> {
        self.mentions.iter().filter_map(|mention| mention.uuid)
    }

    /// The text with the names of those it mentions, escaped so that it shows
    /// as it is. What the person wrote themselves isn't, as they can edit it
    /// here.
    pub fn with_names(
        &self,
        names: &HashMap<Aci, String>,
        is_own: bool,
    ) -> String {
        let units = self.body.encode_utf16().collect::<Vec<_>>();
        let part = |start: usize, end: usize| {
            String::from_utf16_lossy(&units[start..end]).replace(MENTION, "")
        };
        let mut mentions = self.mentions.iter().collect::<Vec<_>>();
        mentions.sort_by_key(|mention| mention.start);
        let mut body = String::new();
        let mut mentioned = Vec::new();
        let mut at = 0;
        for mention in mentions {
            let end = mention.start.saturating_add(mention.length);
            if mention.start < at || end > units.len() {
                continue;
            }
            body.push_str(&part(at, mention.start));
            body.push(MENTION);
            let name = mention.uuid.and_then(|aci| names.get(&aci));
            mentioned.push(name.map_or("someone", String::as_str));
            at = end;
        }
        body.push_str(&part(at, units.len()));
        if !is_own {
            body = markdown::escape(&body);
        }
        let mut parts = body.split(MENTION);
        let mut text = parts.next().unwrap_or_default().to_string();
        for (part, name) in parts.zip(mentioned) {
            text.push('@');
            text.push_str(&markdown::escape_name(name));
            text.push_str(part);
        }
        text
    }
}

#[derive(Deserialize)]
struct Received {
    envelope: Option<Envelope>,
    /// Why the envelope has no content.
    exception: Option<Exception>,
}

#[derive(Deserialize)]
struct Exception {
    /// The name of its Java class.
    #[serde(rename = "type")]
    kind: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    source_uuid: Option<Aci>,
    data_message: Option<DataMessage>,
    edit_message: Option<EditMessage>,
    sync_message: Option<SyncMessage>,
    typing_message: Option<TypingMessage>,
}

/// What the person's phone or another device of theirs did.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncMessage {
    sent_message: Option<SentMessage>,
    #[serde(default)]
    read_messages: Vec<ReadMessage>,
    /// Which of the phone's lists changed.
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReadMessage {
    sender_uuid: Option<Aci>,
    timestamp: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TypingMessage {
    action: String,
    /// Missing in one-to-one chats.
    group_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SentMessage {
    /// Missing in groups.
    destination_uuid: Option<Aci>,
    edit_message: Option<EditMessage>,
    /// A [`DataMessage`], which is left out for edits.
    #[serde(flatten)]
    data_message: Map<String, Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct EditMessage {
    target_sent_timestamp: i64,
    data_message: DataMessage,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DataMessage {
    timestamp: i64,
    message: Option<String>,
    expires_in_seconds: Option<i32>,
    #[serde(default)]
    is_expiration_update: bool,
    #[serde(default)]
    view_once: bool,
    quote: Option<JsonQuote>,
    #[serde(default)]
    mentions: Vec<Mention>,
    #[serde(default)]
    attachments: Vec<Attachment>,
    sticker: Option<Present>,
    payment: Option<Present>,
    #[serde(default)]
    contacts: Vec<Present>,
    poll_create: Option<Present>,
    reaction: Option<JsonReaction>,
    remote_delete: Option<RemoteDelete>,
    admin_delete: Option<AdminDelete>,
    group_info: Option<GroupInfo>,
}

/// Something of which only its presence matters.
#[derive(Deserialize)]
struct Present {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonQuote {
    id: i64,
    author_uuid: Option<Aci>,
    text: Option<String>,
    #[serde(default)]
    mentions: Vec<Mention>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Attachment {
    id: Option<String>,
    filename: Option<String>,
    content_type: Option<String>,
    #[serde(default)]
    is_voice_note: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct JsonReaction {
    emoji: String,
    target_author_uuid: Option<Aci>,
    target_sent_timestamp: i64,
    is_remove: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RemoteDelete {
    target_timestamp: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AdminDelete {
    target_author_uuid: Option<Aci>,
    target_timestamp: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupInfo {
    group_id: String,
    #[serde(rename = "type")]
    kind: String,
}

/// What an event says, or nothing if it isn't understood or has no use here,
/// such as calls. It is for the account with this ID.
pub(super) fn parse(data: &str, own: Aci) -> Option<Event> {
    match serde_json::from_str::<Received>(data) {
        Ok(received) => {
            let envelope = received.envelope?;
            match received.exception {
                Some(exception) if exception.kind == UNTRUSTED => {
                    Some(Event::Untrusted)
                }
                Some(_) => Some(Event::Undecryptable(envelope.source_uuid)),
                None => envelope.into_event(own),
            }
        }
        Err(error) => {
            log_skipped(&error);
            None
        }
    }
}

fn log_skipped(error: &serde_json::Error) {
    // The message itself could quote what someone wrote
    log::warn!(
        "Skipping a Signal event that isn't understood ({:?} error at column \
         {})",
        error.classify(),
        error.column()
    );
}

impl Envelope {
    fn into_event(self, own: Aci) -> Option<Event> {
        let source = self.source_uuid?;
        if let Some(typing) = self.typing_message {
            return Some(Event::Typing {
                chat: typing
                    .group_id
                    .map_or(Chat::Contact(source), Chat::Group),
                who: source,
                stopped: typing.action == "STOPPED",
            });
        }
        let Some(sync) = self.sync_message else {
            return match self.edit_message {
                Some(edit) => edit.into_event(source, Some(source)),
                None => self.data_message?.into_event(source, Some(source)),
            };
        };
        if source != own {
            log::warn!("Skipping a Signal event that isn't from the phone");
            return None;
        }
        if sync.kind.is_some() {
            return Some(Event::RosterChanged);
        }
        if !sync.read_messages.is_empty() {
            let read = sync.read_messages.into_iter().filter_map(|read| {
                Some(Target {
                    author: read.sender_uuid?,
                    sent_at: read.timestamp,
                })
            });
            return Some(Event::Read(read.collect()));
        }
        let sent = sync.sent_message?;
        let other = sent.destination_uuid;
        if let Some(edit) = sent.edit_message {
            return edit.into_event(source, other);
        }
        let data = Value::Object(sent.data_message);
        serde_json::from_value::<DataMessage>(data)
            .inspect_err(log_skipped)
            .ok()?
            .into_event(source, other)
    }
}

impl EditMessage {
    fn into_event(self, source: Aci, other: Option<Aci>) -> Option<Event> {
        let Some(chat) = self.data_message.chat(other) else {
            return Some(Event::Unaddressed);
        };
        Some(Event::Edit {
            target_sent_at: self.target_sent_timestamp,
            message: self.data_message.into_message(chat, source)?,
        })
    }
}

impl DataMessage {
    /// `other` is who a one-to-one chat is with. signal-cli may only know their
    /// phone number, and then there is no telling whose chat it is.
    fn chat(&self, other: Option<Aci>) -> Option<Chat> {
        match &self.group_info {
            Some(group) => Some(Chat::Group(group.group_id.clone())),
            None => other.map(Chat::Contact),
        }
    }

    fn into_event(self, source: Aci, other: Option<Aci>) -> Option<Event> {
        let is_group_update =
            self.group_info.as_ref().is_some_and(|g| g.kind == "UPDATE");
        if is_group_update || self.is_expiration_update {
            return Some(Event::RosterChanged);
        }
        let Some(chat) = self.chat(other) else {
            return Some(Event::Unaddressed);
        };
        if let Some(reaction) = self.reaction {
            return Some(Event::Reaction(Reaction {
                chat,
                by: source,
                target: Target {
                    author: reaction.target_author_uuid?,
                    sent_at: reaction.target_sent_timestamp,
                },
                emoji: reaction.emoji,
                is_removal: reaction.is_remove,
                sent_at: self.timestamp,
            }));
        }
        if let Some(delete) = self.remote_delete {
            return Some(Event::Delete {
                chat,
                by: source,
                author: source,
                target_sent_at: delete.target_timestamp,
            });
        }
        if let Some(delete) = self.admin_delete {
            return Some(Event::Delete {
                chat,
                by: source,
                author: delete.target_author_uuid?,
                target_sent_at: delete.target_timestamp,
            });
        }
        self.into_message(chat, source).map(Event::Message)
    }

    /// Nothing if there is nothing to show, such as for a call in a group.
    fn into_message(self, chat: Chat, author: Aci) -> Option<Message> {
        let placeholders = self.placeholders();
        let body = self.message.unwrap_or_default();
        let attachments = self.attachments.into_iter();
        let (files, view_once) = if self.view_once {
            (Vec::new(), attachments.filter_map(|it| it.id).collect())
        } else {
            let files = attachments.filter_map(Attachment::into_file);
            (files.collect::<Vec<_>>(), Vec::new())
        };
        if body.trim().is_empty() && placeholders.is_empty() && files.is_empty()
        {
            return None;
        }
        Some(Message {
            chat,
            author,
            sent_at: self.timestamp,
            text: Text {
                body,
                mentions: self.mentions,
            },
            placeholders,
            files,
            view_once,
            quote: self.quote.and_then(|quote| {
                Some(Quote {
                    author: quote.author_uuid?,
                    sent_at: quote.id,
                    text: Text {
                        body: quote.text.unwrap_or_default(),
                        mentions: quote.mentions,
                    },
                })
            }),
            expires_in: self.expires_in_seconds.unwrap_or(0),
        })
    }

    fn placeholders(&self) -> Vec<&'static str> {
        let is_cut = self.attachments.iter().any(Attachment::is_long_text)
            && self
                .message
                .as_ref()
                .is_none_or(|it| it.len() <= MAX_TEXT_BYTES);
        let lines = [
            (
                self.view_once,
                "[View-once media: open Signal on your phone to view it]",
            ),
            (
                is_cut,
                "[This message is longer: open Signal to read all of it]",
            ),
            (self.sticker.is_some(), "[Sticker: open Signal to view it]"),
            (self.payment.is_some(), "[Payment: open Signal to view it]"),
            (
                !self.contacts.is_empty(),
                "[Contact: open Signal to view it]",
            ),
            (self.poll_create.is_some(), "[Poll: open Signal to view it]"),
        ];
        lines
            .into_iter()
            .filter_map(|(is_there, line)| is_there.then_some(line))
            .collect()
    }
}

impl Attachment {
    /// Whether it has all of a text that is too long for the message itself.
    fn is_long_text(&self) -> bool {
        self.content_type.as_deref() == Some("text/x-signal-plain")
    }

    fn into_file(self) -> Option<File> {
        if self.is_long_text() {
            return None;
        }
        let content_type = self.content_type.unwrap_or_default();
        let kind = content_type.split('/').next().unwrap_or_default();
        let (kind_name, placeholder) = match kind {
            "image" => ("photo", "[Photo: open Signal to view it]"),
            "video" => ("video", "[Video: open Signal to view it]"),
            "audio" if self.is_voice_note => {
                ("voice message", "[Voice message: open Signal to play it]")
            }
            "audio" => ("audio", "[Audio: open Signal to play it]"),
            _ => ("file", "[File: open Signal to view it]"),
        };
        // Photos have no name, but signal-cli knows what theirs should end in
        let id = self.id;
        let name = self.filename.filter(|it| !it.is_empty());
        let name = name.unwrap_or_else(|| {
            let end = id.as_deref().and_then(|id| id.rsplit_once('.'));
            end.map_or(kind_name.into(), |(_, end)| {
                format!("{kind_name}.{end}")
            })
        });
        Some(File {
            id,
            name,
            content_type,
            placeholder,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_get_names_wherever_they_are() {
        let [ben, cara] = [Aci::new_v4(), Aci::new_v4()];
        let mention = |uuid, start| Mention {
            uuid: Some(uuid),
            start,
            length: 1,
        };
        let text = Text {
            // The emoji takes two UTF-16 units
            body: "🙂 \u{fffc} *and* \u{fffc}, \u{fffc}\u{fffc}".into(),
            mentions: vec![
                mention(ben, 3),
                mention(cara, 11),
                mention(Aci::new_v4(), 14),
                // Past the end
                mention(ben, 16),
            ],
        };
        let names = HashMap::from([
            (ben, "Ben Sample".to_string()),
            (cara, "Cara|".to_string()),
        ]);
        assert_eq!(
            text.with_names(&names, false),
            r"🙂 @Ben Sample \*and\* @Cara\|, @someone"
        );
    }
}
