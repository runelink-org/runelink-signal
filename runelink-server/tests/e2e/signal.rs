//! Tests of the Signal adapter, with a simulated signal-cli and Signal. See
//! `runelink-signal-simulator`.

use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use runelink_client::requests;
use runelink_types::{
    ClientWsReply, ClientWsRequest, DmChannel, Message, MessageUpdate,
    NewMessage, UserRef,
    dm_channel::{
        DmChannelMember, DmChannelMembershipUpdate, DmChannelRole,
        DmChannelUpdate, NewDmChannel, NewDmChannelMembership,
    },
    presence::ChannelTyping,
};
use serde_json::{Value, json};
use tokio::time::{self, Instant};

use crate::{
    TIMEOUT,
    assets::start_bucket,
    host::{TestHost, free_port},
    reactions::set_reaction,
    user::{TestUser, http_client},
};

mod safety;

/// The simulated Signal, in which the person is called `me`.
struct Signal {
    url: String,
    http: reqwest::Client,
    process: Child,
}

impl Signal {
    async fn start() -> Self {
        let port = free_port();
        let process = Command::new(simulator())
            .args(["serve", "--port", &port.to_string()])
            .stdout(Stdio::null())
            .spawn()
            .expect("`make test-e2e` builds the simulator");
        let signal = Self {
            url: format!("http://127.0.0.1:{port}"),
            http: reqwest::Client::builder().no_proxy().build().unwrap(),
            process,
        };
        wait_for("the simulator", async || {
            let state = format!("{}/state", signal.url);
            signal.http.get(state).send().await.ok()
        })
        .await;
        signal
    }

    /// Does something as someone in Signal.
    async fn act(&self, action: Value) {
        let response = self
            .http
            .post(format!("{}/act", self.url))
            .json(&action)
            .send()
            .await
            .unwrap();
        let status = response.status();
        let error = response.text().await.unwrap();
        assert!(status.is_success(), "{action}: {error}");
    }

    async fn say(&self, from: &str, text: &str) {
        self.act(json!({ "action": "say", "from": from, "text": text }))
            .await;
    }

    async fn fault(&self, fault: &str) {
        self.act(json!({ "action": "fault", "fault": fault })).await;
    }

    async fn state(&self) -> Value {
        let state = format!("{}/state", self.url);
        let response = self.http.get(state).send().await.unwrap();
        response.json().await.unwrap()
    }

    /// The messages with this text that Signal has.
    async fn messages(&self, text: &str) -> Vec<Value> {
        let state = self.state().await;
        let messages = state["messages"].as_array().unwrap();
        messages
            .iter()
            .filter(|message| message["text"] == text)
            .cloned()
            .collect()
    }

    /// Waits until Signal has a message with this text.
    async fn wait_for_message(&self, text: &str) -> Value {
        wait_for(&format!("{text} in Signal"), async || {
            self.messages(text).await.pop()
        })
        .await
    }

    async fn react(&self, from: &str, text: &str, emoji: &str, remove: bool) {
        self.act(json!({
            "action": "react", "from": from, "text": text, "emoji": emoji,
            "remove": remove,
        }))
        .await;
    }

    /// Waits until the person's reaction to a message is this one.
    async fn wait_for_reaction(&self, text: &str, emoji: Option<&str>) {
        wait_for(&format!("the reaction {emoji:?} in Signal"), async || {
            let message = self.messages(text).await.pop()?;
            (message["reactions"]["me"].as_str() == emoji).then_some(())
        })
        .await
    }

    async fn group(&self, title: &str) -> Value {
        let state = self.state().await;
        let mut groups = state["groups"].as_array().unwrap().iter();
        groups
            .find(|group| group["title"] == title)
            .cloned()
            .unwrap_or_default()
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        // The simulated signal-cli stops along with it
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// Someone whose home host is an ordinary one, and a host for their Signal
/// account.
struct Setup {
    me: TestUser,
    // Stopped before Signal is
    adapter: TestHost,
    home: TestHost,
    signal: Signal,
    /// Where signal-cli is.
    port: u16,
}

impl Setup {
    async fn new() -> Self {
        let setup = Self::new_unlinked().await;
        setup.link().await;
        setup.chat("Climbing").await;
        setup
    }

    async fn new_unlinked() -> Self {
        let signal = Signal::start().await;
        let home = TestHost::start().await;
        let me = TestUser::sign_up(&home, "alex").await;
        let port = free_port();
        let adapter =
            TestHost::start_for_signal(&me.user_ref, port, &signal.url).await;
        Self {
            me,
            adapter,
            home,
            signal,
            port,
        }
    }

    /// Links the account as people do, from the terminal and with the phone.
    async fn link(&self) {
        // Or else both would start signal-cli at once
        wait_for("signal-cli", async || {
            let log = self.adapter.log();
            log.contains("signal-cli is running").then_some(())
        })
        .await;
        let mut link = self.adapter.command();
        let mut link = link.arg("link-signal").spawn().unwrap();
        wait_for("a code to scan", async || {
            self.signal.state().await["code_to_scan"].as_str().map(drop)
        })
        .await;
        self.signal.act(json!({ "action": "approve_link" })).await;
        let status =
            wait_for("linking", async || link.try_wait().unwrap()).await;
        assert!(status.success());
    }

    fn signal_dir(&self) -> PathBuf {
        self.adapter.dir().join("signal-cli")
    }

    /// The name, content type, and text of each file of a message.
    async fn files(&self, message: &Message) -> Vec<(String, String, String)> {
        let ids = message.attachments.iter().map(|asset| asset.id).collect();
        let host = &self.adapter.host;
        let urls = self.me.asset_urls(host, ids, false).await.unwrap();
        let mut files = Vec::new();
        for asset in &message.attachments {
            let url = urls.iter().find(|url| url.asset_id == asset.id);
            let response = http_client().get(&url.unwrap().url).send().await;
            let text = response.unwrap().text().await.unwrap();
            let (name, kind) = (asset.name.clone(), &asset.content_type);
            files.push((name, kind.clone(), text));
        }
        files
    }

    /// Waits for the group with this title, or for the one-to-one chat with
    /// the contact with this name.
    async fn chat(&self, name: &str) -> DmChannel {
        wait_for(&format!("the chat {name}"), async || {
            for membership in self.me.dm_channels().await {
                let dm_channel = membership.dm_channel;
                if dm_channel.title() == Some(name) {
                    return Some(dm_channel);
                }
                if dm_channel.title().is_none() {
                    let members = self.members(&dm_channel).await;
                    if members.iter().any(|member| {
                        member.user.display_name.as_deref() == Some(name)
                    }) {
                        return Some(dm_channel);
                    }
                }
            }
            None
        })
        .await
    }

    /// Waits until changes reach Signal, which is shortly after its chats show
    /// up.
    async fn wait_until_connected(&self) {
        wait_for("Signal to take changes", async || {
            let new_dm_channel = NewDmChannel::Group {
                title: None,
                user_refs: Vec::new(),
            };
            let refused = self
                .me
                .request(ClientWsRequest::DmChannelsCreate {
                    new_dm_channel,
                    target_host: Some(self.adapter.host.clone()),
                })
                .await
                .unwrap_err();
            format!("{refused:?}")
                .contains("need a title")
                .then_some(())
        })
        .await
    }

    async fn members(&self, chat: &DmChannel) -> Vec<DmChannelMember> {
        request!(
            self.me,
            ClientWsRequest::DmMembershipsGetMembersByDmChannel {
                dm_channel_ref: chat.to_ref(),
            },
            ClientWsReply::DmMembershipsGetMembersByDmChannel(members)
                => members
        )
    }

    /// The names and roles of a group's members, in order.
    async fn roster(&self, chat: &DmChannel) -> Vec<(String, DmChannelRole)> {
        let mut roster = self
            .members(chat)
            .await
            .into_iter()
            .map(|member| {
                let user = member.user;
                (user.display_name.unwrap_or(user.name), member.role)
            })
            .collect::<Vec<_>>();
        roster.sort_by(|a, b| a.0.cmp(&b.0));
        roster
    }

    async fn contact(&self, chat: &DmChannel, name: &str) -> UserRef {
        let members = self.members(chat).await;
        let mut users = members.into_iter().map(|member| member.user);
        users
            .find(|user| user.display_name.as_deref() == Some(name))
            .unwrap()
            .into()
    }

    /// A chat's messages, newest first, or none while its host is away.
    async fn messages(&self, chat: &DmChannel) -> Option<Vec<Message>> {
        let request = ClientWsRequest::MessagesGetByTextChannel {
            text_channel_ref: chat.text_channel_ref(),
            page: Default::default(),
            allow_deferred_asset_urls: false,
        };
        match self.me.request(request).await.ok()? {
            ClientWsReply::MessagesGetByTextChannel(page) => {
                Some(page.content.messages)
            }
            reply => panic!("unexpected reply: {reply:?}"),
        }
    }

    /// The texts in a chat, oldest first, without deleted ones.
    async fn texts(&self, chat: &DmChannel) -> Vec<String> {
        let messages = self.me.messages(&chat.text_channel_ref()).await;
        let texts = messages
            .iter()
            .rev()
            .filter_map(|message| message.content.body().map(String::from));
        texts.collect()
    }

    /// Waits until a chat has exactly these texts, oldest first.
    async fn wait_for_texts(&self, chat: &DmChannel, expected: &[&str]) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            let texts = self.texts(chat).await;
            if texts == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "expected {expected:?}, but got {texts:?}"
            );
            time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Waits for the message with this text.
    async fn wait_for_message(&self, chat: &DmChannel, text: &str) -> Message {
        wait_for(&format!("{text:?}"), async || {
            let messages = self.me.messages(&chat.text_channel_ref()).await;
            messages
                .into_iter()
                .find(|message| message.content.body() == Some(text))
        })
        .await
    }

    /// Waits until a message has exactly these emoji with this many reactions,
    /// and the person's own.
    async fn wait_for_reactions(
        &self,
        chat: &DmChannel,
        text: &str,
        counts: &[(&str, u32)],
        own: &[&str],
    ) {
        wait_for(&format!("the reactions {counts:?}"), async || {
            let message = self.wait_for_message(chat, text).await;
            let reactions = message.reactions?;
            let stored = reactions.counts.iter();
            let stored = stored.map(|c| (c.emoji.as_str(), c.count));
            (stored.eq(counts.iter().copied()) && reactions.own == own)
                .then_some(())
        })
        .await
    }

    async fn send(&self, chat: &DmChannel, text: &str) -> Message {
        self.me.send(&chat.text_channel_ref(), text).await
    }

    async fn reply(&self, to: &Message, text: &str) -> Message {
        let new_message = NewMessage {
            reply_to: Some(to.id),
            ..self.new_message(text)
        };
        request!(
            self.me,
            ClientWsRequest::MessagesCreate {
                text_channel_ref: to.text_channel_ref(),
                new_message,
                mark_read: false,
            },
            ClientWsReply::MessagesCreate(message) => message
        )
    }

    fn new_message(&self, text: &str) -> NewMessage {
        NewMessage {
            author: self.me.user_ref.clone(),
            body: text.into(),
            reply_to: None,
            metadata: None,
            attachments: Vec::new(),
            idempotency_key: None,
            profile_id: None,
            displayed_created_at: None,
        }
    }

    /// Whether sending in a chat is refused.
    async fn is_refused(&self, chat: &DmChannel) -> bool {
        let request = ClientWsRequest::MessagesCreate {
            text_channel_ref: chat.text_channel_ref(),
            new_message: self.new_message("Anyone?"),
            mark_read: false,
        };
        self.me.request(request).await.is_err()
    }

    async fn edit(&self, message: &Message, text: &str) -> Message {
        let message_update = MessageUpdate {
            body: Some(text.into()),
            metadata: None,
            attachments: None,
            expected_updated_at: message.updated_at,
        };
        request!(
            self.me,
            ClientWsRequest::MessagesUpdate {
                message_ref: message.to_ref(),
                message_update,
            },
            ClientWsReply::MessagesUpdate(message) => message
        )
    }

    async fn delete(&self, message: &Message) {
        request!(
            self.me,
            ClientWsRequest::MessagesDelete {
                message_ref: message.to_ref(),
            },
            ClientWsReply::MessagesDelete(_) => ()
        );
    }
}

impl TestHost {
    async fn start_for_signal(
        user_ref: &UserRef,
        port: u16,
        simulator_url: &str,
    ) -> Self {
        Self::start_with(
            |_, dir| {
                let command = simulator();
                format!(
                    "[hosts.signal]\n\
                     user = \"{user_ref}\"\n\
                     command = {command:?}\n\
                     data_dir = {:?}\n\
                     port = {port}\n",
                    dir.join("signal-cli")
                )
            },
            vec![("SIGNAL_SIMULATOR".into(), simulator_url.into())],
        )
        .await
    }
}

fn simulator() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_runelink-server"))
        .with_file_name("signal-simulator")
}

async fn wait_for<T>(
    what: &str,
    mut check: impl AsyncFnMut() -> Option<T>,
) -> T {
    time::timeout(TIMEOUT, async {
        loop {
            if let Some(found) = check().await {
                return found;
            }
            time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("waited too long for {what}"))
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_groups_are_mirrored() {
    use DmChannelRole::{Admin, Member};

    let setup = Setup::new().await;
    let climbing = setup.chat("Climbing").await;
    let member = |name: &str, role| (name.to_string(), role);
    let mut roster = vec![
        member("Ben Sample", Admin),
        member("Cara Mock", Member),
        // Not a contact, so she chose that name herself
        member("Eve Fixture (unsaved)", Member),
        member("alex", Member),
    ];
    assert_eq!(setup.roster(&climbing).await, roster);

    // Nobody else learns who the contacts are, such as without logging in
    let ben = setup.contact(&climbing, "Ben Sample").await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let home = setup.home.host.api_url(false);
    requests::users::fetch_by_ref(&client, &home, None, ben)
        .await
        .unwrap_err();

    // Changes in Signal show up here
    let signal = &setup.signal;
    let group = "Climbing";
    for action in [
        json!({ "action": "set_admin", "group": group, "who": "cara", "admin": true }),
        json!({ "action": "remove_member", "group": group, "who": "eve" }),
        json!({ "action": "add_member", "group": group, "who": "dan" }),
        json!({ "action": "name_contact", "who": "ben", "name": "Ben\u{ad}ny", "nickname": true }),
        json!({ "action": "rename_group", "group": group, "title": "Bouldering" }),
    ] {
        signal.act(action).await;
    }
    let renamed = setup.chat("Bouldering").await;
    assert_eq!(renamed.id, climbing.id);
    roster[0].0 = "Benny".into();
    roster[1].1 = Admin;
    roster[2] = member("Dan Placeholder", Member);
    wait_for("the new roster", async || {
        (setup.roster(&climbing).await == roster).then_some(())
    })
    .await;

    signal
        .act(json!({
            "action": "rename_group", "group": "Bouldering",
            "title": "B".repeat(300),
        }))
        .await;
    setup.chat(&format!("{}…", "B".repeat(199))).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_arrive() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.say("ben", "Hi there").await;
    let ben = setup.chat("Ben Sample").await;
    setup.wait_for_texts(&ben, &["Hi there"]).await;

    signal
        .act(json!({
            "action": "say", "from": "me", "to": "ben",
            "text": "Hi from my phone", "quote": "Hi there",
        }))
        .await;
    let mine = setup.wait_for_message(&ben, "Hi from my phone").await;
    let hi = setup.wait_for_message(&ben, "Hi there").await;
    assert_eq!(
        mine.author.map(UserRef::from),
        Some(setup.me.user_ref.clone())
    );
    assert_eq!(mine.reply_to, Some(hi.id));

    signal
        .act(json!({
            "action": "edit", "from": "ben", "old": "Hi there", "new": "Hello",
        }))
        .await;
    setup
        .wait_for_texts(&ben, &["Hello", "Hi from my phone"])
        .await;
    // The edit gave it another time, which names it from now on
    signal
        .act(json!({ "action": "delete", "from": "ben", "text": "Hello" }))
        .await;
    setup.wait_for_texts(&ben, &["Hi from my phone"]).await;

    // Only what can be shown is stored
    let climbing = setup.chat("Climbing").await;
    for message in [
        json!({ "text": "Yes!", "attach": ["text/x-signal-plain"] }),
        json!({ "text": "Thanks @", "mention": "cara" }),
    ] {
        let mut action =
            json!({ "action": "say", "from": "eve", "to": "Climbing" });
        action
            .as_object_mut()
            .unwrap()
            .extend(message.as_object().unwrap().clone());
        signal.act(action).await;
    }
    setup
        .wait_for_texts(
            &climbing,
            &[
                "Yes!\n[This message is longer: open Signal to read all of it]",
                "Thanks @Cara Mock",
            ],
        )
        .await;
    // An admin deletes someone else's
    signal
        .act(json!({
            "action": "delete", "from": "ben", "text": "Thanks @",
        }))
        .await;
    wait_for("the deletion", async || {
        (setup.texts(&climbing).await.len() == 2).then_some(())
    })
    .await;

    signal.say("ben", &"a".repeat(11_000)).await;
    let texts = wait_for("the long text", async || {
        let texts = setup.texts(&ben).await;
        (texts.len() == 2).then_some(texts)
    })
    .await;
    assert_eq!(texts[1].len(), 10_000);
    assert!(texts[1].ends_with("[Cut off: open Signal to read all of it]"));
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_disappear() {
    let setup = Setup::new().await;
    setup
        .signal
        .act(json!({ "action": "timer", "from": "ben", "seconds": 2 }))
        .await;
    setup.signal.say("ben", "Burn after reading").await;
    let ben = setup.chat("Ben Sample").await;
    let secret = setup.wait_for_message(&ben, "Burn after reading").await;
    setup.wait_for_texts(&ben, &[]).await;

    // So do those that are sent here
    let mine = setup.send(&ben, "This too").await;
    setup.signal.wait_for_message("This too").await;
    setup.wait_for_texts(&ben, &[]).await;
    let ids = setup.me.messages(&ben.text_channel_ref()).await;
    let ids = ids.iter().map(|message| message.id).collect::<Vec<_>>();
    assert_eq!(ids, [mine.id, secret.id]);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_arrive_once_whatever_fails() {
    let mut setup = Setup::new().await;
    let signal = &setup.signal;
    signal.fault("duplicate_event").await;
    signal.say("ben", "One").await;
    let ben = setup.chat("Ben Sample").await;
    setup.wait_for_texts(&ben, &["One"]).await;

    signal.fault("drop_events").await;
    signal.say("ben", "Two").await;
    setup.wait_for_texts(&ben, &["One", "Two"]).await;

    // An edit and a deletion that arrive before what they are about
    signal.fault("hold_events").await;
    signal.say("ben", "Tree").await;
    signal.say("ben", "Oops").await;
    signal
        .act(json!({
            "action": "edit", "from": "ben", "old": "Tree", "new": "Three",
        }))
        .await;
    signal
        .act(json!({ "action": "delete", "from": "ben", "text": "Oops" }))
        .await;
    signal.fault("release_events_reversed").await;
    signal.say("ben", "Four").await;
    setup
        .wait_for_texts(&ben, &["One", "Two", "Three", "Four"])
        .await;

    signal.fault("crash").await;
    signal.say("ben", "Five").await;
    setup.wait_for_message(&ben, "Five").await;

    // signal-cli outlives the host, and gives it what it missed
    setup.adapter.kill();
    setup.signal.say("ben", "Six").await;
    setup.adapter.run().await;
    let expected = ["One", "Two", "Three", "Four", "Five", "Six"];
    wait_for("the last message", async || {
        let messages = setup.messages(&ben).await?;
        let texts = messages.iter().rev();
        let texts = texts.filter_map(|message| message.content.body());
        texts.eq(expected).then_some(())
    })
    .await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn chats_are_read_on_the_phone() {
    let setup = Setup::new().await;
    setup.signal.say("ben", "Hi").await;
    let channel = setup.chat("Ben Sample").await.text_channel_ref();
    let unread = async |expected| {
        wait_for(&format!("{expected} unread messages"), async || {
            let positions = setup.me.read_positions().await;
            let position = positions
                .into_iter()
                .find(|position| position.text_channel_ref == channel)?;
            (position.unread_count == expected).then_some(())
        })
        .await;
    };
    unread(1).await;
    setup
        .signal
        .act(json!({ "action": "read", "text": "Hi" }))
        .await;
    unread(0).await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn messages_are_sent_to_signal() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    let hi = setup.wait_for_message(&ben, "Hi").await;

    let reply = setup.reply(&hi, "Helo").await;
    let sent = signal.wait_for_message("Helo").await;
    assert_eq!(sent["chat"], json!({ "with": "ben" }));
    assert_eq!(sent["quotes"], "");
    let edited = setup.edit(&reply, "Hello").await;
    let edited_twice = setup.edit(&edited, "Hello!").await;
    let sent = signal.wait_for_message("Hello!").await;
    assert_eq!(sent["sent_at"].as_array().unwrap().len(), 3);
    setup.delete(&edited_twice).await;
    wait_for("the deletion", async || {
        let messages = signal.messages("Hello!").await;
        (messages[0]["deleted"] == true).then_some(())
    })
    .await;

    // They are found again when others answer them
    let climbing = setup.chat("Climbing").await;
    let question = setup.send(&climbing, "Tomorrow?").await;
    signal.wait_for_message("Tomorrow?").await;
    signal
        .act(json!({
            "action": "say", "from": "cara", "to": "Climbing", "text": "Yes",
            "quote": "Tomorrow?",
        }))
        .await;
    let answer = setup.wait_for_message(&climbing, "Yes").await;
    assert_eq!(answer.reply_to, Some(question.id));

    signal
        .act(json!({
            "action": "announcements", "group": "Climbing", "on": true,
        }))
        .await;
    wait_for("the refusal", async || {
        setup.is_refused(&climbing).await.then_some(())
    })
    .await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn failures_to_send_to_signal_are_told() {
    const NOT_SENT: &str = "This message may not have been sent. Check on \
                            your phone before you try again.";

    let mut setup = Setup::new().await;
    setup.signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    setup.wait_for_texts(&ben, &["Hi"]).await;
    for (fault, notice, sent) in [
        (
            "rate_limit",
            "This message wasn't sent: Signal limits how much can be sent, so \
             try again later.",
            0,
        ),
        (
            "unregistered",
            "This message wasn't sent: they no longer have a Signal account.",
            0,
        ),
        ("network_failure", NOT_SENT, 0),
        ("crash_before_send", NOT_SENT, 0),
        // Not sent again, although nobody told that it was sent
        ("crash_after_send", NOT_SENT, 1),
    ] {
        setup.signal.fault(fault).await;
        let message = setup.send(&ben, fault).await;
        let told = wait_for(&format!("the notice about {fault}"), async || {
            let messages = setup.me.messages(&ben.text_channel_ref()).await;
            messages
                .into_iter()
                .find(|notice| notice.reply_to == Some(message.id))
        })
        .await;
        assert_eq!(told.content.body(), Some(notice));
        assert_eq!(told.author.unwrap().name, "signal");
        // Once signal-cli is back
        let next = format!("after {fault}");
        setup.send(&ben, &next).await;
        setup.signal.wait_for_message(&next).await;
        assert_eq!(setup.signal.messages(fault).await.len(), sent);
    }

    // Stopping in the middle of sending is no different
    setup.signal.fault("slow_send").await;
    let message = setup.send(&ben, "Slow").await;
    setup.signal.wait_for_message("Slow").await;
    setup.adapter.kill();
    setup.adapter.run().await;
    wait_for("the notice", async || {
        let messages = setup.messages(&ben).await?;
        messages
            .into_iter()
            .find(|notice| notice.reply_to == Some(message.id))
    })
    .await;
    assert_eq!(setup.signal.messages("Slow").await.len(), 1);

    let climbing = setup.chat("Climbing").await;
    setup.signal.fault("partial_send").await;
    setup.send(&climbing, "Hi all").await;
    setup
        .wait_for_message(&climbing, "This message didn't reach 1 of 3 people.")
        .await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn the_person_is_told_when_signal_needs_attention() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal
        .act(json!({ "action": "garble", "from": "ben" }))
        .await;
    let notices = setup.chat("Signal").await;
    let wait_for_notice = async |text: &str| {
        wait_for(text, async || {
            let texts = setup.texts(&notices).await;
            texts
                .iter()
                .any(|notice| notice.contains(text))
                .then_some(())
        })
        .await;
    };
    wait_for_notice("Something from Ben Sample couldn't be decrypted").await;
    // Those who hide who they are until it is decrypted
    let event = json!({
        "envelope": { "sourceUuid": null, "timestamp": 1 },
        "exception": { "type": "ProtocolInvalidMessageException" },
    });
    signal
        .act(json!({ "action": "raw", "event": event.to_string() }))
        .await;
    wait_for_notice("Something from someone couldn't be decrypted").await;

    signal.act(json!({ "action": "unlink" })).await;
    // Only sure after a while
    time::sleep(Duration::from_secs(60)).await;
    wait_for_notice("This host can't use your Signal account").await;
    let climbing = setup.chat("Climbing").await;
    wait_for("the refusal", async || {
        setup.is_refused(&climbing).await.then_some(())
    })
    .await;

    setup.link().await;
    wait_for_notice("This host can use your Signal account again").await;
    setup.send(&climbing, "Back again").await;
    signal.wait_for_message("Back again").await;
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn chats_are_started_with_contacts() {
    let setup = Setup::new().await;
    let climbing = setup.chat("Climbing").await;
    let cara = setup.contact(&climbing, "Cara Mock").await;
    // Only this host can reach her
    let home = &setup.me.user_ref.host;
    setup.me.create_dm(&cara, home).await.unwrap_err();
    let start = async || {
        let reply = setup.me.create_dm(&cara, &setup.adapter.host).await;
        match reply.ok()? {
            ClientWsReply::DmChannelsCreate(chat) => Some(chat),
            reply => panic!("unexpected reply: {reply:?}"),
        }
    };
    // Works shortly after the groups show up
    let chat = wait_for("the chat", start).await;
    assert_eq!(start().await.unwrap().id, chat.id);
    setup.send(&chat, "Hi Cara").await;
    let sent = setup.signal.wait_for_message("Hi Cara").await;
    assert_eq!(sent["chat"], json!({ "with": "cara" }));
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn typing_is_passed_on() {
    let mut setup = Setup::new().await;
    setup.signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    let hi = setup.wait_for_message(&ben, "Hi").await;
    let channel = ben.text_channel_ref();
    let ben_ref = hi.author.map(UserRef::from).unwrap();
    for (stop, expected) in [(false, vec![ben_ref]), (true, Vec::new())] {
        setup
            .signal
            .act(json!({ "action": "typing", "from": "ben", "stop": stop }))
            .await;
        let typing = setup.me.next_typing().await;
        let ChannelTyping {
            text_channel_ref,
            user_refs,
        } = typing;
        assert_eq!(text_channel_ref, channel);
        assert_eq!(user_refs, expected);
    }

    for (channels, expected) in [
        (vec![channel.clone()], json!([{ "with": "ben" }])),
        (vec![], json!([])),
    ] {
        request!(
            setup.me,
            ClientWsRequest::PresenceTypingUpdate {
                text_channel_refs: channels,
            },
            ClientWsReply::PresenceTypingUpdate => ()
        );
        wait_for("the typing in Signal", async || {
            let state = setup.signal.state().await;
            (state["typing_in"] == expected).then_some(())
        })
        .await;
    }
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn groups_are_changed_in_signal() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    setup.wait_until_connected().await;
    let climbing = setup.chat("Climbing").await;
    let cara = setup.contact(&climbing, "Cara Mock").await;
    let ben = setup.contact(&climbing, "Ben Sample").await;

    let group = request!(
        setup.me,
        ClientWsRequest::DmChannelsCreate {
            new_dm_channel: NewDmChannel::Group {
                title: Some("Trip".into()),
                user_refs: vec![cara.clone()],
            },
            target_host: Some(setup.adapter.host.clone()),
        },
        ClientWsReply::DmChannelsCreate(group) => group
    );
    let members = signal.group("Trip").await["members"].clone();
    assert_eq!(members, json!({ "cara": false, "me": true }));

    request!(
        setup.me,
        ClientWsRequest::DmMembershipsCreate {
            new_membership: NewDmChannelMembership {
                dm_channel_ref: group.to_ref(),
                user_ref: ben.clone(),
                role: DmChannelRole::Member,
            },
        },
        ClientWsReply::DmMembershipsCreate(_) => ()
    );
    request!(
        setup.me,
        ClientWsRequest::DmMembershipsUpdate {
            dm_channel_ref: group.to_ref(),
            user_ref: ben.clone(),
            membership_update: DmChannelMembershipUpdate {
                role: DmChannelRole::Admin,
            },
        },
        ClientWsReply::DmMembershipsUpdate(_) => ()
    );
    request!(
        setup.me,
        ClientWsRequest::DmMembershipsDelete {
            dm_channel_ref: group.to_ref(),
            user_ref: cara,
        },
        ClientWsReply::DmMembershipsDelete => ()
    );
    let renamed = request!(
        setup.me,
        ClientWsRequest::DmChannelsUpdate {
            dm_channel_ref: group.to_ref(),
            dm_channel_update: DmChannelUpdate {
                title: Some(Some("Road trip".into())),
                expected_updated_at: group.updated_at,
            },
        },
        ClientWsReply::DmChannelsUpdate(group) => group
    );
    assert_eq!(renamed.title(), Some("Road trip"));
    let members = signal.group("Road trip").await["members"].clone();
    assert_eq!(members, json!({ "ben": true, "me": true }));

    request!(
        setup.me,
        ClientWsRequest::DmMembershipsDelete {
            dm_channel_ref: group.to_ref(),
            user_ref: setup.me.user_ref.clone(),
        },
        ClientWsReply::DmMembershipsDelete => ()
    );
    let members = signal.group("Road trip").await["members"].clone();
    assert_eq!(members, json!({ "ben": true }));
    let dm_channels = setup.me.dm_channels().await;
    assert!(dm_channels.iter().all(|dm| dm.dm_channel.id != group.id));
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_reactions_go_both_ways() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    let climbing = setup.chat("Climbing").await;
    signal
        .act(json!({
            "action": "say", "from": "ben", "to": "Climbing", "text": "In?",
        }))
        .await;
    signal
        .act(json!({
            "action": "edit", "from": "ben", "old": "In?", "new": "Who?",
        }))
        .await;
    let who = setup.wait_for_message(&climbing, "Who?").await;

    // In Signal, another reaction of someone replaces theirs
    signal.react("cara", "Who?", "👍", false).await;
    signal.react("eve", "Who?", "👍", false).await;
    signal.react("me", "Who?", "😂", false).await;
    let counts = [("👍", 2), ("😂", 1)];
    setup
        .wait_for_reactions(&climbing, "Who?", &counts, &["😂"])
        .await;
    signal.react("cara", "Who?", "❤", false).await;
    let counts = [("👍", 1), ("😂", 1), ("❤️", 1)];
    setup
        .wait_for_reactions(&climbing, "Who?", &counts, &["😂"])
        .await;
    // That is gone, even if what replaces it can't be shown
    signal.react("eve", "Who?", "Not an emoji", false).await;
    let counts = [("😂", 1), ("❤️", 1)];
    setup
        .wait_for_reactions(&climbing, "Who?", &counts, &["😂"])
        .await;

    // So does one from here
    let reactions = set_reaction(&setup.me, &who, "🎉", true).await.unwrap();
    assert_eq!(reactions.own, ["🎉"]);
    signal.wait_for_reaction("Who?", Some("🎉")).await;
    // Taking back the one that is gone changes nothing
    set_reaction(&setup.me, &who, "😂", false).await.unwrap();
    let counts = [("❤️", 1), ("🎉", 1)];
    setup
        .wait_for_reactions(&climbing, "Who?", &counts, &["🎉"])
        .await;
    signal.react("me", "Who?", "🎉", true).await;
    setup
        .wait_for_reactions(&climbing, "Who?", &[("❤️", 1)], &[])
        .await;

    // To one's own message, which waits for it to be sent
    signal.fault("slow_send").await;
    let mine = setup.send(&climbing, "Me").await;
    set_reaction(&setup.me, &mine, "👍", true).await.unwrap();
    signal.wait_for_reaction("Me", Some("👍")).await;
    set_reaction(&setup.me, &mine, "👍", false).await.unwrap();
    signal.wait_for_reaction("Me", None).await;

    signal.fault("network_failure").await;
    set_reaction(&setup.me, &mine, "👍", true).await.unwrap();
    let notice = setup
        .wait_for_message(
            &climbing,
            "Your reaction to this message may not have been sent. Check on \
             your phone before you try again.",
        )
        .await;
    // Which only this host has
    set_reaction(&setup.me, &notice, "👍", true)
        .await
        .unwrap_err();
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_files_arrive() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    let file = |name: &str, kind: &str| {
        (name.into(), kind.into(), format!("A made-up {kind}"))
    };
    signal
        .act(json!({
            "action": "say", "from": "ben", "text": "Look",
            "attach": ["image/jpeg", "application/pdf"],
        }))
        .await;
    let ben = setup.chat("Ben Sample").await;
    let look = setup.wait_for_message(&ben, "Look").await;
    let files = [
        file("photo.jpeg", "image/jpeg"),
        file("Document.pdf", "application/pdf"),
    ];
    assert_eq!(setup.files(&look).await, files);

    // They stay when the text is edited
    signal
        .act(json!({
            "action": "edit", "from": "ben", "old": "Look", "new": "See",
        }))
        .await;
    let see = setup.wait_for_message(&ben, "See").await;
    assert_eq!(see.attachments, look.attachments);

    // signal-cli only has one download for both of these
    for to in ["Climbing", "ben"] {
        signal
            .act(json!({
                "action": "say", "from": "me", "to": to, "text": "",
                "attach": ["audio/aac"],
            }))
            .await;
    }
    let climbing = setup.chat("Climbing").await;
    let files = [file("voice message.aac", "audio/aac")];
    let voice = setup.wait_for_message(&climbing, "").await;
    assert_eq!(setup.files(&voice).await, files);
    let voice = setup.wait_for_message(&ben, "").await;
    assert_eq!(setup.files(&voice).await, files);
    assert_eq!(
        voice.author.map(UserRef::from),
        Some(setup.me.user_ref.clone())
    );

    signal
        .act(json!({
            "action": "say", "from": "ben", "text": "Only for you",
            "attach": ["image/jpeg"], "view_once": true,
        }))
        .await;
    signal.fault("lose_files").await;
    signal
        .act(json!({
            "action": "say", "from": "ben", "text": "Gone",
            "attach": ["video/mp4"],
        }))
        .await;
    signal
        .act(json!({ "action": "delete", "from": "ben", "text": "See" }))
        .await;
    let texts = [
        "",
        "Only for you\n[View-once media: open Signal on your phone to view it]",
        "Gone\n[Video: open Signal to view it]",
    ];
    setup.wait_for_texts(&ben, &texts).await;
    let messages = setup.messages(&ben).await.unwrap();
    let files = messages.iter().flat_map(|message| &message.attachments);
    assert_eq!(files.count(), 1);
    let host = &setup.adapter.host;
    let ids = look.attachments.iter().map(|asset| asset.id).collect();
    assert_eq!(setup.me.asset_urls(host, ids, false).await.unwrap(), []);
    let view_once = setup.signal_dir().join("attachments/image-jpeg.jpeg");
    assert!(!view_once.exists());
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_files_are_sent() {
    let mut setup = Setup::new().await;
    setup.wait_until_connected().await;
    let signal = &setup.signal;
    let climbing = setup.chat("Climbing").await;
    let channel = climbing.text_channel_ref();
    let me = &setup.me;
    let files = [
        me.upload(&channel, "One").await,
        me.upload(&channel, "Two").await,
    ];
    let ids = files.iter().map(|file| file.id).collect();
    let sent = me.send_attachments(&channel, ids).await.unwrap();
    let message = signal.wait_for_message("").await;
    for (file, text) in files.iter().zip(["One", "Two"]) {
        let attachments = message["attachments"].as_array().unwrap();
        let mut attachments = attachments.iter();
        assert!(attachments.any(|attachment| {
            attachment["name"] == file.name && attachment["text"] == text
        }));
    }

    // Signal's apps could lose the files
    let update = |body: Option<&str>, attachments| MessageUpdate {
        body: body.map(String::from),
        metadata: None,
        attachments,
        expected_updated_at: sent.updated_at,
    };
    for message_update in [
        update(Some("Two files"), None),
        update(Some("No files"), Some(Vec::new())),
    ] {
        let request = ClientWsRequest::MessagesUpdate {
            message_ref: sent.to_ref(),
            message_update,
        };
        me.request(request).await.unwrap_err();
    }

    signal.fault("crash_before_send").await;
    let file = me.upload(&channel, "Three").await;
    me.send_attachments(&channel, vec![file.id]).await.unwrap();
    setup
        .wait_for_message(
            &climbing,
            "This message may not have been sent. Check on your phone before \
             you try again.",
        )
        .await;
    signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    setup.wait_for_texts(&ben, &["Hi"]).await;
    setup.delete(&sent).await;
    wait_for("the deletion in Signal", async || {
        let state = signal.state().await;
        (state["messages"][0]["deleted"] == true).then_some(())
    })
    .await;
    assert!(!setup.signal_dir().join("outgoing").exists());

    // From another storage too
    let (.., config) = start_bucket().await;
    setup.adapter.kill();
    setup.adapter.add_config(&config);
    setup.adapter.run().await;
    setup.wait_until_connected().await;
    let file = setup.me.upload(&channel, "Four").await;
    let sent = setup.me.send_attachments(&channel, vec![file.id]).await;
    sent.unwrap();
    wait_for("the file in Signal", async || {
        let state = setup.signal.state().await;
        let messages = state["messages"].as_array()?;
        let text = &messages.last()?["attachments"][0]["text"];
        (text == "Four").then_some(())
    })
    .await;
}
