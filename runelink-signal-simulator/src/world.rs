//! The simulated Signal: people, their groups, and their messages, as seen from
//! one person's account, whose handle is `me`.
//!
//! The person's phone is always there. What happens reaches their linked
//! device, which is signal-cli, through a queue, as it does in Signal.

use std::collections::{BTreeMap, VecDeque};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use clap::{Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use uuid::Uuid;

use crate::shapes;

pub const ME: &str = "me";

pub type Result<T> = std::result::Result<T, String>;

/// Something done by hand or by a test. People are named by their handles, such
/// as `ben`, groups by their titles, and messages by their text.
#[derive(Debug, Serialize, Deserialize, Subcommand)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Send a message, to the person unless another chat is named
    Say {
        from: String,
        text: String,
        /// A group's title or, for messages from `me`, a contact's handle
        #[arg(long)]
        #[serde(default)]
        to: Option<String>,
        /// The text of a message to reply to
        #[arg(long)]
        #[serde(default)]
        quote: Option<String>,
        /// Attach something made up of this content type, such as `image/png`
        #[arg(long)]
        #[serde(default)]
        attach: Vec<String>,
        #[arg(long)]
        #[serde(default)]
        view_once: bool,
        /// Mention someone, for whom the text has a `@`
        #[arg(long)]
        #[serde(default)]
        mention: Option<String>,
    },
    /// Edit one's latest message with the old text
    Edit {
        from: String,
        old: String,
        new: String,
    },
    /// Delete the latest message with the text for everyone, also someone
    /// else's in a group that one is an admin of
    Delete {
        from: String,
        text: String,
    },
    /// React to the latest message with the text, in place of one's earlier
    /// reaction
    React {
        from: String,
        text: String,
        emoji: String,
        /// Take the reaction back instead
        #[arg(long)]
        #[serde(default)]
        remove: bool,
    },
    /// Start or stop typing
    Typing {
        from: String,
        #[arg(long)]
        #[serde(default)]
        to: Option<String>,
        #[arg(long)]
        #[serde(default)]
        stop: bool,
    },
    /// Read a message, and with it those before it, on the phone
    Read {
        text: String,
    },
    /// Make later messages disappear, or not with 0 seconds
    Timer {
        from: String,
        seconds: u32,
        #[arg(long)]
        #[serde(default)]
        to: Option<String>,
    },
    /// Send something that the linked device can't decrypt
    Garble {
        from: String,
    },
    AddPerson {
        handle: String,
        name: String,
    },
    /// Give a contact another name on the phone
    NameContact {
        who: String,
        name: String,
        /// Only change it in Signal, not in the phone's contacts
        #[arg(long)]
        #[serde(default)]
        nickname: bool,
    },
    RenameGroup {
        group: String,
        title: String,
    },
    AddMember {
        group: String,
        who: String,
    },
    RemoveMember {
        group: String,
        who: String,
    },
    SetAdmin {
        group: String,
        who: String,
        #[arg(action = clap::ArgAction::Set)]
        admin: bool,
    },
    /// Only let a group's admins send messages, or everyone again
    Announcements {
        group: String,
        #[arg(action = clap::ArgAction::Set)]
        on: bool,
    },
    /// Give someone a new phone, which changes the safety number
    ChangeSafetyNumber {
        who: String,
    },
    /// Delete someone's account, whose number a stranger then registers with
    TakeNumber {
        who: String,
        stranger: String,
        name: String,
    },
    /// Block someone on the phone
    Block {
        who: String,
    },
    /// Deliver an event as given, in signal-cli's JSON
    Raw {
        event: String,
    },
    /// Scan the code that is waiting to be scanned
    ApproveLink,
    /// Remove the linked device on the phone
    Unlink,
    /// Make something go wrong
    Fault {
        fault: Fault,
    },
}

#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[value(rename_all = "snake_case")]
pub enum Fault {
    /// signal-cli stops now
    Crash,
    /// signal-cli stops when it is next asked to send, before it does
    CrashBeforeSend,
    /// signal-cli stops when it is next asked to send, after it did
    CrashAfterSend,
    /// The next send takes five seconds
    SlowSend,
    /// Signal limits the next send
    RateLimit,
    /// The next send can't reach Signal
    NetworkFailure,
    /// The next recipient has no account anymore
    Unregistered,
    /// The next send only reaches some of a group
    PartialSend,
    /// signal-cli closes its event streams now
    DropEvents,
    /// The next event arrives twice
    DuplicateEvent,
    /// Events are held up until they are released
    HoldEvents,
    /// Held events arrive
    ReleaseEvents,
    /// Held events arrive with the latest first
    ReleaseEventsReversed,
    /// signal-cli can't download what comes with the next message
    LoseFiles,
    /// signal-cli can't reach Signal from now on
    Offline,
    /// signal-cli can reach Signal again
    Online,
    /// signal-cli can't load what groups are like from now on
    HideGroups,
}

#[derive(Clone, Debug, Serialize)]
pub struct Person {
    pub handle: String,
    pub aci: Uuid,
    /// None once signal-cli noticed that it is someone else's.
    pub number: Option<String>,
    /// Whether signal-cli only knows the number of theirs.
    pub hides_aci: bool,
    pub is_registered: bool,
    pub is_blocked: bool,
    /// The name they gave themselves.
    pub profile_name: String,
    /// The name the person gave them, if they are a contact.
    pub contact_name: Option<String>,
    /// The name the person gave them only in Signal.
    pub nickname: Option<String>,
    /// Counts the phones they had, each with its own safety number.
    pub phones: u32,
    /// The phone whose key signal-cli knows, which it learns of when either
    /// one writes.
    pub known_phone: u32,
    pub is_trusted: bool,
    /// The timer of the one-to-one chat with them.
    pub expires_in: u32,
    /// When signal-cli first saw the key that it knows.
    #[serde(skip)]
    pub key_added_at: i64,
    /// When signal-cli lists that key. It only asks for it once it has told of
    /// a message that it couldn't trust.
    #[serde(skip)]
    pub key_listed_at: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct Group {
    pub id: String,
    pub title: String,
    pub revision: i64,
    /// Members' handles, and whether they are admins.
    pub members: BTreeMap<String, bool>,
    pub only_admins_send: bool,
    pub expires_in: u32,
}

impl Group {
    pub fn new(title: &str, members: &[(&str, bool)]) -> Self {
        // Group IDs are 32 bytes, which signal-cli shows in Base64
        let id = [Uuid::new_v4(), Uuid::new_v4()].map(Uuid::into_bytes);
        Self {
            id: STANDARD.encode(id.concat()),
            title: title.into(),
            revision: 0,
            members: members
                .iter()
                .map(|(handle, is_admin)| ((*handle).into(), *is_admin))
                .collect(),
            only_admins_send: false,
            expires_in: 0,
        }
    }
}

/// Where a message is: a one-to-one chat of the person, named by the other
/// one's handle, or a group, named by its ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Chat {
    With(String),
    Group(String),
}

#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub chat: Chat,
    pub from: String,
    /// The times that it and its edits were sent, which name it.
    pub sent_at: Vec<i64>,
    pub text: String,
    pub deleted: bool,
    pub expires_in: u32,
    /// The text that it quotes.
    pub quotes: Option<String>,
    pub attachments: Vec<Attachment>,
    pub view_once: bool,
    /// The emoji that each person reacted with, by their handles.
    pub reactions: BTreeMap<String, String>,
    #[serde(skip)]
    pub quote: Option<Quote>,
    #[serde(skip)]
    pub mention: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Attachment {
    /// What signal-cli stores it as.
    pub id: String,
    pub content_type: String,
    /// Photos have none.
    pub name: Option<String>,
    pub size: u64,
    /// What is in it, if that is text.
    pub text: Option<String>,
}

/// What signal-cli can't download has an ID that starts with this.
pub const LOST: &str = "lost";

/// Something made up that is supposed to be of a content type.
pub fn made_up_file(content_type: &str) -> Vec<u8> {
    match content_type {
        "image/png" => include_bytes!("photo.png").into(),
        _ => format!("A made-up {content_type}").into(),
    }
}

impl Attachment {
    fn made_up(content_type: String, is_lost: bool) -> Self {
        let subtype = content_type.split('/').next_back().unwrap_or_default();
        // As forwarded files do, the same ones share a download
        let id = content_type.replace('/', "-");
        let id = format!("{}{id}.{subtype}", if is_lost { LOST } else { "" });
        let is_document = content_type.starts_with("application/");
        let file = made_up_file(&content_type);
        Self {
            id,
            name: is_document.then(|| format!("Document.{subtype}")),
            size: file.len() as u64,
            text: String::from_utf8(file).ok(),
            content_type,
        }
    }
}

impl Message {
    /// Replace someone's reaction, or remove it.
    pub fn react(&mut self, from: &str, emoji: Option<String>) {
        match emoji {
            Some(emoji) => self.reactions.insert(from.into(), emoji),
            None => self.reactions.remove(from),
        };
    }
}

#[derive(Clone, Debug)]
pub struct Quote {
    pub sent_at: i64,
    pub author: String,
    pub text: String,
}

/// A code to link a device with, and the device once the phone scanned it.
#[derive(Debug)]
pub struct Link {
    pub uri: String,
    pub device: Option<u32>,
}

/// Something for the linked device.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Delivery {
    pub id: u64,
    pub envelope: Value,
}

/// What signal-cli's process is told to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Order {
    Crash,
    DropEvents,
}

#[derive(Debug, Default)]
pub struct World {
    pub people: Vec<Person>,
    pub groups: Vec<Group>,
    pub messages: Vec<Message>,
    /// The linked device's number, while there is one.
    pub device: Option<u32>,
    pub last_device: u32,
    pub links: Vec<Link>,
    pub queue: VecDeque<Delivery>,
    pub held: Option<Vec<Value>>,
    /// What signal-cli keeps until it trusts the key of who sent it.
    pub untrusted: Vec<Value>,
    pub is_offline: bool,
    pub hides_groups: bool,
    pub orders: Vec<Order>,
    pub send_faults: VecDeque<Fault>,
    /// Whom the linked device tells that the person is typing.
    pub typing: Vec<Chat>,
    duplicates_next: bool,
    loses_next_files: bool,
    last_delivery: u64,
    last_time: i64,
}

impl World {
    /// The person, some contacts, and two groups.
    pub fn with_people() -> Self {
        let mut world = Self::default();
        world.add_person(ME, "Alex Example");
        for (handle, name) in [
            ("ben", "Ben Sample"),
            ("cara", "Cara Mock"),
            ("dan", "Dan Placeholder"),
        ] {
            world.add_person(handle, name);
            world.person_mut(handle).unwrap().contact_name = Some(name.into());
        }
        // In a group with the person, but not a contact
        world.add_person("eve", "Eve Fixture");
        world.add_group("Climbing", &["ben", ME, "cara", "eve"]);
        world.add_group("Book club", &[ME, "dan"]);
        world
    }

    fn add_person(&mut self, handle: &str, name: &str) {
        let number = 100 + self.people.len();
        self.people.push(Person {
            handle: handle.into(),
            aci: Uuid::new_v4(),
            // In a range that is reserved for fiction
            number: Some(format!("+12025550{number}")),
            hides_aci: false,
            is_registered: true,
            is_blocked: false,
            profile_name: name.into(),
            contact_name: None,
            nickname: None,
            phones: 1,
            known_phone: 1,
            is_trusted: true,
            expires_in: 0,
            key_added_at: self.last_time,
            key_listed_at: 0,
        });
    }

    fn add_group(&mut self, title: &str, members: &[&str]) {
        let members = members
            .iter()
            .enumerate()
            .map(|(index, handle)| (*handle, index == 0))
            .collect::<Vec<_>>();
        self.groups.push(Group::new(title, &members));
    }

    /// Now, but later than every time given before.
    pub fn now(&mut self) -> i64 {
        let now = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
        self.last_time = (now as i64).max(self.last_time + 1);
        self.last_time
    }

    pub fn person(&self, handle: &str) -> Result<&Person> {
        self.people
            .iter()
            .find(|person| person.handle == handle)
            .ok_or_else(|| format!("There is no {handle}"))
    }

    pub fn person_mut(&mut self, handle: &str) -> Result<&mut Person> {
        self.people
            .iter_mut()
            .find(|person| person.handle == handle)
            .ok_or_else(|| format!("There is no {handle}"))
    }

    pub fn person_by_aci(&self, aci: &str) -> Option<&Person> {
        let aci = Uuid::parse_str(aci).ok()?;
        self.people.iter().find(|person| person.aci == aci)
    }

    pub fn group_by_id(&self, id: &str) -> Option<&Group> {
        self.groups.iter().find(|group| group.id == id)
    }

    fn group_index(&self, title: &str) -> Result<usize> {
        self.groups
            .iter()
            .position(|group| group.title == title)
            .ok_or_else(|| format!("There is no group {title}"))
    }

    /// The chat that `from` writes in, which is with the person by default.
    fn chat(&self, from: &str, to: Option<&str>) -> Result<Chat> {
        self.person(from)?;
        let Some(to) = to else {
            return Ok(Chat::With(from.into()));
        };
        if let Ok(index) = self.group_index(to) {
            let group = &self.groups[index];
            if !group.members.contains_key(from) {
                return Err(format!("{from} isn't in {to}"));
            }
            return Ok(Chat::Group(group.id.clone()));
        }
        self.person(to)?;
        match (from, to) {
            (ME, to) => Ok(Chat::With(to.into())),
            (from, ME) => Ok(Chat::With(from.into())),
            _ => Err("Only chats with the person are simulated".into()),
        }
    }

    pub fn expires_in(&self, chat: &Chat) -> u32 {
        match chat {
            Chat::With(handle) => {
                self.person(handle).map_or(0, |person| person.expires_in)
            }
            Chat::Group(id) => {
                self.group_by_id(id).map_or(0, |group| group.expires_in)
            }
        }
    }

    /// The latest message with this text.
    fn message_index(&self, text: &str) -> Result<usize> {
        self.messages
            .iter()
            .rposition(|message| message.text == text && !message.deleted)
            .ok_or_else(|| "There is no such message".into())
    }

    /// The message that someone sent at some time, or edited then.
    pub fn sent_at(&self, from: &str, sent_at: i64) -> Option<usize> {
        self.messages.iter().position(|message| {
            message.from == from && message.sent_at.contains(&sent_at)
        })
    }

    /// Whether the person sees what happens in a chat.
    fn reaches_me(&self, chat: &Chat) -> bool {
        match chat {
            Chat::With(_) => true,
            Chat::Group(id) => self
                .group_by_id(id)
                .is_some_and(|group| group.members.contains_key(ME)),
        }
    }

    /// Whether signal-cli trusts someone's key, after it has seen the current
    /// one. It trusts the first one.
    pub fn sees_trusted_key(&mut self, handle: &str) -> bool {
        let now = self.now();
        let Ok(person) = self.person_mut(handle) else {
            return true;
        };
        if person.known_phone != person.phones {
            person.known_phone = person.phones;
            person.is_trusted = false;
            person.key_added_at = now;
        }
        person.is_trusted
    }

    /// Deliver what signal-cli kept from someone whose key it trusts now.
    pub fn release_untrusted(&mut self) {
        for envelope in std::mem::take(&mut self.untrusted) {
            self.deliver(envelope);
        }
    }

    /// Send an envelope to the linked device, if there is one.
    pub fn deliver(&mut self, mut envelope: Value) {
        if self.device.is_none() {
            return;
        }
        let content = &envelope["envelope"];
        let sender = content["sourceUuid"]
            .as_str()
            .and_then(|aci| self.person_by_aci(aci))
            .map(|person| (person.handle.clone(), person.is_blocked));
        let is_message = ["dataMessage", "editMessage"]
            .iter()
            .any(|kind| content.get(kind).is_some());
        if let Some((handle, is_blocked)) = sender
            && is_message
        {
            if is_blocked {
                return;
            }
            let knows_key = self
                .person(&handle)
                .is_ok_and(|person| person.known_phone == person.phones);
            if !self.sees_trusted_key(&handle) {
                let now = self.now();
                if !knows_key && let Ok(person) = self.person_mut(&handle) {
                    person.key_listed_at = now + 1000;
                }
                let notice = shapes::untrusted(self, &handle, now);
                self.untrusted
                    .push(std::mem::replace(&mut envelope, notice));
            }
        }
        let copies = if std::mem::take(&mut self.duplicates_next) {
            2
        } else {
            1
        };
        for _ in 0..copies {
            match &mut self.held {
                Some(held) => held.push(envelope.clone()),
                None => self.enqueue(envelope.clone()),
            }
        }
    }

    fn enqueue(&mut self, envelope: Value) {
        self.last_delivery += 1;
        self.queue.push_back(Delivery {
            id: self.last_delivery,
            envelope,
        });
    }

    /// Tell the linked device that a group changed.
    pub fn announce_group(&mut self, index: usize, by: &str) {
        self.groups[index].revision += 1;
        let now = self.now();
        let chat = Chat::Group(self.groups[index].id.clone());
        let data = shapes::group_update(&self.groups[index], now);
        self.deliver(shapes::data_envelope(self, by, &chat, now, data));
    }

    /// Unlink the device, whose queue is gone with it.
    fn unlink(&mut self) {
        self.device = None;
        self.queue.clear();
        self.held = None;
        self.untrusted.clear();
    }

    pub fn act(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Say {
                from,
                text,
                to,
                quote,
                attach,
                view_once,
                mention,
            } => {
                let quote = match quote {
                    Some(text) => {
                        let quoted =
                            &self.messages[self.message_index(&text)?];
                        Some(Quote {
                            sent_at: *quoted.sent_at.last().unwrap(),
                            author: quoted.from.clone(),
                            text,
                        })
                    }
                    None => None,
                };
                if let Some(handle) = &mention {
                    self.person(handle)?;
                }
                let chat = self.chat(&from, to.as_deref())?;
                let is_lost = std::mem::take(&mut self.loses_next_files);
                self.say(Message {
                    expires_in: self.expires_in(&chat),
                    chat,
                    from,
                    sent_at: Vec::new(),
                    text,
                    deleted: false,
                    quotes: quote.as_ref().map(|quote| quote.text.clone()),
                    quote,
                    attachments: attach
                        .into_iter()
                        .map(|kind| Attachment::made_up(kind, is_lost))
                        .collect(),
                    view_once,
                    reactions: BTreeMap::new(),
                    mention,
                });
            }
            Action::Edit { from, old, new } => {
                let index = self.message_index(&old)?;
                if self.messages[index].from != from {
                    return Err(format!("{from} didn't write that"));
                }
                let now = self.now();
                let target = *self.messages[index].sent_at.last().unwrap();
                let message = &mut self.messages[index];
                message.text = new;
                message.sent_at.push(now);
                let message = message.clone();
                if self.reaches_me(&message.chat) {
                    self.deliver(shapes::edit_envelope(self, &message, target));
                }
            }
            Action::Delete { from, text } => {
                let index = self.message_index(&text)?;
                let message = self.messages[index].clone();
                let is_admin = matches!(
                    &message.chat,
                    Chat::Group(id) if self.group_by_id(id).is_some_and(
                        |group| group.members.get(&from) == Some(&true)
                    )
                );
                if message.from != from && !is_admin {
                    return Err(format!("{from} can't delete that"));
                }
                self.messages[index].deleted = true;
                let now = self.now();
                let data = shapes::delete(self, &message, &from, now);
                if self.reaches_me(&message.chat) {
                    self.deliver(shapes::data_envelope(
                        self,
                        &from,
                        &message.chat,
                        now,
                        data,
                    ));
                }
            }
            Action::React {
                from,
                text,
                emoji,
                remove,
            } => {
                self.person(&from)?;
                let index = self.message_index(&text)?;
                let message = self.messages[index].clone();
                self.messages[index]
                    .react(&from, (!remove).then(|| emoji.clone()));
                if self.reaches_me(&message.chat) {
                    let now = self.now();
                    let data =
                        shapes::reaction(self, &message, &emoji, remove, now);
                    self.deliver(shapes::data_envelope(
                        self,
                        &from,
                        &message.chat,
                        now,
                        data,
                    ));
                }
            }
            Action::Typing { from, to, stop } => {
                let chat = self.chat(&from, to.as_deref())?;
                let now = self.now();
                self.deliver(shapes::typing(self, &from, &chat, now, stop));
            }
            Action::Read { text } => {
                let index = self.message_index(&text)?;
                let message = self.messages[index].clone();
                let now = self.now();
                self.deliver(shapes::read_on_phone(self, &message, now));
            }
            Action::Timer { from, seconds, to } => {
                let chat = self.chat(&from, to.as_deref())?;
                let now = self.now();
                match &chat {
                    Chat::With(handle) => {
                        self.person_mut(handle)?.expires_in = seconds;
                        let data = shapes::timer(seconds, now);
                        self.deliver(shapes::data_envelope(
                            self, &from, &chat, now, data,
                        ));
                    }
                    Chat::Group(id) => {
                        let index = self
                            .groups
                            .iter()
                            .position(|group| group.id == *id)
                            .unwrap();
                        self.groups[index].expires_in = seconds;
                        self.announce_group(index, &from);
                    }
                }
            }
            Action::Garble { from } => {
                self.person(&from)?;
                let now = self.now();
                self.deliver(shapes::undecryptable(self, &from, now));
            }
            Action::AddPerson { handle, name } => {
                if self.person(&handle).is_ok() {
                    return Err(format!("There already is a {handle}"));
                }
                self.add_person(&handle, &name);
            }
            Action::NameContact {
                who,
                name,
                nickname,
            } => {
                let person = self.person_mut(&who)?;
                if nickname {
                    person.nickname = Some(name);
                } else {
                    person.contact_name = Some(name);
                }
                let now = self.now();
                self.deliver(shapes::contacts_changed(self, now));
            }
            Action::RenameGroup { group, title } => {
                let index = self.group_index(&group)?;
                self.groups[index].title = title;
                self.announce_change(index);
            }
            Action::AddMember { group, who } => {
                self.person(&who)?;
                let index = self.group_index(&group)?;
                self.groups[index].members.insert(who, false);
                self.announce_change(index);
            }
            Action::RemoveMember { group, who } => {
                let index = self.group_index(&group)?;
                if self.groups[index].members.remove(&who).is_none() {
                    return Err(format!("{who} isn't in {group}"));
                }
                self.announce_change(index);
            }
            Action::SetAdmin { group, who, admin } => {
                let index = self.group_index(&group)?;
                let Some(is_admin) = self.groups[index].members.get_mut(&who)
                else {
                    return Err(format!("{who} isn't in {group}"));
                };
                *is_admin = admin;
                self.announce_change(index);
            }
            Action::Announcements { group, on } => {
                let index = self.group_index(&group)?;
                self.groups[index].only_admins_send = on;
                self.announce_change(index);
            }
            Action::ChangeSafetyNumber { who } => {
                self.person_mut(&who)?.phones += 1;
            }
            Action::TakeNumber {
                who,
                stranger,
                name,
            } => {
                if self.person(&stranger).is_ok() {
                    return Err(format!("There already is a {stranger}"));
                }
                let person = self.person_mut(&who)?;
                person.is_registered = false;
                let number = person.number.clone();
                self.add_person(&stranger, &name);
                let stranger = self.person_mut(&stranger)?;
                stranger.number = number;
                stranger.hides_aci = true;
            }
            Action::Block { who } => {
                self.person_mut(&who)?.is_blocked = true;
                let now = self.now();
                self.deliver(shapes::contacts_changed(self, now));
            }
            Action::Raw { event } => {
                let event = serde_json::from_str(&event)
                    .map_err(|error| error.to_string())?;
                self.deliver(event);
            }
            Action::ApproveLink => {
                if self.device.is_some() {
                    return Err("There already is a linked device".into());
                }
                let link = self
                    .links
                    .iter_mut()
                    .rfind(|link| link.device.is_none())
                    .ok_or("No code is waiting to be scanned")?;
                self.last_device += 1;
                // The phone itself is device 1
                let device = self.last_device + 1;
                link.device = Some(device);
                self.device = Some(device);
            }
            Action::Unlink => {
                if self.device.is_none() {
                    return Err("There is no linked device".into());
                }
                self.unlink();
            }
            Action::Fault { fault } => match fault {
                Fault::Crash => self.orders.push(Order::Crash),
                Fault::DropEvents => self.orders.push(Order::DropEvents),
                Fault::DuplicateEvent => self.duplicates_next = true,
                Fault::HoldEvents => {
                    self.held.get_or_insert_default();
                }
                Fault::ReleaseEvents | Fault::ReleaseEventsReversed => {
                    let mut held = self.held.take().unwrap_or_default();
                    if fault == Fault::ReleaseEventsReversed {
                        held.reverse();
                    }
                    for envelope in held {
                        self.enqueue(envelope);
                    }
                }
                Fault::LoseFiles => self.loses_next_files = true,
                Fault::Offline => self.is_offline = true,
                Fault::Online => self.is_offline = false,
                Fault::HideGroups => self.hides_groups = true,
                fault => self.send_faults.push_back(fault),
            },
        }
        Ok(())
    }

    /// Have someone other than the person, if there is one, tell of a change
    /// to a group. Those who were removed are told too.
    fn announce_change(&mut self, index: usize) {
        let group = &self.groups[index];
        let by = group
            .members
            .iter()
            .filter(|(handle, _)| *handle != ME)
            .max_by_key(|(_, is_admin)| **is_admin)
            .map_or(ME, |(handle, _)| handle.as_str())
            .to_string();
        self.announce_group(index, &by);
    }

    /// Send a message that isn't from the linked device.
    fn say(&mut self, mut message: Message) {
        let now = self.now();
        message.sent_at.push(now);
        self.messages.push(message.clone());
        if self.reaches_me(&message.chat) {
            let data = shapes::message(self, &message);
            self.deliver(shapes::data_envelope(
                self,
                &message.from,
                &message.chat,
                now,
                data,
            ));
        }
    }
}
