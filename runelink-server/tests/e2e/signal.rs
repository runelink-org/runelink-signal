//! Tests of the Signal adapter, with a simulated signal-cli and Signal. See
//! `runelink-signal-simulator`.

use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use runelink_client::requests;
use runelink_types::{
    ClientWsReply, ClientWsRequest, DmChannel, Message, UserRef,
    dm_channel::{DmChannelMember, DmChannelRole},
};
use serde_json::{Value, json};
use tokio::time::{self, Instant};

use crate::{TIMEOUT, host::TestHost, user::TestUser};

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

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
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
        json!({ "text": "Look", "attach": ["image/jpeg"] }),
        json!({ "text": "", "attach": ["image/jpeg"], "view_once": true }),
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
                "Look\n[Photo: open Signal to view it]",
                "[View-once media: open Signal on your phone to view it]",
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
    setup.wait_for_message(&ben, "Burn after reading").await;
    setup.wait_for_texts(&ben, &[]).await;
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
