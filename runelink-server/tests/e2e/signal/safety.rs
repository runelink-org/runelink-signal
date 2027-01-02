//! What must never happen, whatever goes wrong or someone tries.

use std::time::Duration;

use runelink_types::{
    ClientWsRequest, DmChannel, Message, MessageUpdate, NewMessage,
    TextChannelOwner, UserRef,
    dm_channel::{
        DmChannelMembershipUpdate, DmChannelRole, DmChannelUpdate,
        NewDmChannelMembership,
    },
};
use serde_json::{Value, json};
use tokio::time;

use super::{Setup, wait_for};
use crate::{host::TestHost, reactions::set_reaction, user::TestUser};

/// Another host with the same port, which is 7583 unless it is set, or with the
/// same data directory.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_accounts_are_only_used_by_their_host() {
    let mut setup = Setup::new().await;
    let bob = TestUser::sign_up(&setup.home, "bob").await;
    let mut other = TestHost::start_for_signal(
        &bob.user_ref,
        setup.port,
        &setup.signal.url,
    )
    .await;
    wait_for("the refusal", async || {
        other
            .log()
            .contains("Something else uses port")
            .then_some(())
    })
    .await;
    let linked = other.command().arg("link-signal").status().unwrap();
    assert!(!linked.success());
    let own_dir = other.dir().display().to_string() + "/signal-cli";
    let dir = setup.adapter.dir().display().to_string() + "/signal-cli";
    other
        .restart_with(|config| config.replace(&own_dir, &dir))
        .await;
    wait_for("the refusal", async || {
        other.log().contains("is used by the host").then_some(())
    })
    .await;
    let linked = other.command().arg("link-signal").status().unwrap();
    assert!(!linked.success());
    assert_eq!(bob.dm_channels().await, []);

    // Nor does it serve someone else later
    let alex = setup.me.user_ref.to_string();
    let adapter = &mut setup.adapter;
    adapter.kill();
    adapter.change_config(|config| {
        config.replace(&alex, &bob.user_ref.to_string())
    });
    assert!(!adapter.command().status().unwrap().success());
    adapter.change_config(|config| {
        config.replace(&bob.user_ref.to_string(), &alex)
    });
    adapter.run().await;

    // Or whoever has the name after them
    let mut database = adapter.connect_database().await;
    sqlx::raw_sql(
        "UPDATE signal_account
        SET user_created_at = user_created_at - interval '1 day'",
    )
    .execute(&mut database)
    .await
    .unwrap();
    setup.signal.say("dan", "Only for Alex").await;
    wait_for("Signal to stop", async || {
        setup
            .adapter
            .log()
            .contains("Stopping Signal")
            .then_some(())
    })
    .await;
    assert_eq!(setup.me.dm_channels().await.len(), 2);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_cli_stops_with_its_host() {
    let mut setup = Setup::new().await;
    let connect = || std::net::TcpStream::connect(("127.0.0.1", setup.port));
    connect().unwrap();
    setup.adapter.stop();
    connect().unwrap_err();
    // It goes on where it stopped
    setup
        .signal
        .act(json!({
            "action": "rename_group", "group": "Climbing", "title": "Hiking",
        }))
        .await;
    setup.adapter.run().await;
    setup.chat("Hiking").await;
}

impl Setup {
    /// Delivers something that only a modified app would send, as someone.
    async fn deliver(&self, from: &str, content: Value) {
        let state = self.signal.state().await;
        let people = state["people"].as_array().unwrap();
        let sender = people.iter().find(|person| person["handle"] == from);
        let mut envelope = json!({
            "sourceUuid": sender.unwrap()["aci"], "timestamp": now(),
        });
        let content = content.as_object().unwrap().clone();
        envelope.as_object_mut().unwrap().extend(content);
        let event = json!({ "envelope": envelope }).to_string();
        self.signal
            .act(json!({ "action": "raw", "event": event }))
            .await;
    }

    async fn group_id(&self, title: &str) -> Value {
        let state = self.signal.state().await;
        let groups = state["groups"].as_array().unwrap();
        let mut groups = groups.iter();
        groups.find(|group| group["title"] == title).unwrap()["id"].clone()
    }

    async fn say_in(&self, group: &str, from: &str, text: &str) {
        self.signal
            .act(json!({
                "action": "say", "from": from, "to": group, "text": text,
            }))
            .await;
    }

    /// Stops the home host until it is restored.
    fn stop_home(&mut self) {
        self.home.kill();
    }

    async fn restore_home(&mut self) {
        self.home.run().await;
        self.me = TestUser::connect(&self.home, "alex");
        self.me.log_in(crate::user::PASSWORD).await.unwrap();
    }
}

fn now() -> i64 {
    let now = std::time::SystemTime::now();
    let now = now.duration_since(std::time::UNIX_EPOCH).unwrap();
    now.as_millis() as i64
}

/// One event that can't be applied doesn't hold up the others.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_events_that_make_no_sense_are_skipped() {
    let setup = Setup::new().await;
    let at = now();
    setup
        .deliver(
            "eve",
            json!({ "editMessage": {
                "targetSentTimestamp": at,
                "dataMessage": { "timestamp": at, "message": "Itself" },
            }}),
        )
        .await;
    // signal-cli may only know the number, which isn't whom it's filed under
    setup
        .deliver(
            "me",
            json!({ "syncMessage": { "sentMessage": {
                "destinationUuid": null, "timestamp": at, "message": "Hi",
            }}}),
        )
        .await;
    // Only the phone's messages are the person's
    let ben = setup.signal.state().await["people"][1]["aci"].clone();
    setup
        .deliver(
            "eve",
            json!({ "syncMessage": { "sentMessage": {
                "destinationUuid": ben, "timestamp": at, "message": "I owe you",
            }}}),
        )
        .await;
    setup
        .deliver(
            "eve",
            json!({ "dataMessage": {
                "timestamp": at, "remoteDelete": { "targetTimestamp": 1 },
            }}),
        )
        .await;
    setup.signal.say("ben", "After").await;
    let ben = setup.chat("Ben Sample").await;
    setup.wait_for_texts(&ben, &["After"]).await;
    let notices = setup.chat("Signal").await;
    let notice = "Something from Signal couldn't be added here. Open Signal \
                  on your phone to see it.";
    setup.wait_for_texts(&notices, &[notice]).await;
    assert_eq!(setup.me.dm_channels().await.len(), 4);
}

/// Someone joins, writes, and leaves before this host asks who is there.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_of_people_who_left_arrive() {
    let setup = Setup::new().await;
    let climbing = setup.chat("Climbing").await;
    let signal = &setup.signal;
    let member = |action: &str| json!({ "action": action, "group": "Climbing", "who": "mal" });
    signal.fault("hold_events").await;
    signal
        .act(json!({
            "action": "add_person", "handle": "mal", "name": "Mal",
        }))
        .await;
    signal.act(member("add_member")).await;
    setup.say_in("Climbing", "mal", "I was here").await;
    signal.act(member("remove_member")).await;
    signal.fault("release_events").await;
    setup.say_in("Climbing", "ben", "After").await;
    setup
        .wait_for_texts(&climbing, &["I was here", "After"])
        .await;
}

/// signal-cli checks who writes in a group, but not who edits.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_groups_ignore_edits_of_who_may_not_write() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    let climbing = setup.chat("Climbing").await;
    let group = setup.group_id("Climbing").await;
    let edit = async |from: &str| {
        let at = now();
        setup
            .deliver(
                from,
                json!({ "editMessage": {
                    "targetSentTimestamp": at - 5,
                    "dataMessage": {
                        "timestamp": at, "message": format!("By {from}"),
                        "groupInfo": { "groupId": group, "type": "DELIVER" },
                    },
                }}),
            )
            .await;
    };
    signal
        .act(json!({
            "action": "remove_member", "group": "Climbing", "who": "eve",
        }))
        .await;
    edit("eve").await;
    edit("cara").await;
    setup.wait_for_texts(&climbing, &["By cara"]).await;
    signal
        .act(json!({
            "action": "announcements", "group": "Climbing", "on": true,
        }))
        .await;
    edit("cara").await;
    edit("ben").await;
    setup
        .wait_for_texts(&climbing, &["By cara", "By ben"])
        .await;
}

/// Not even the first messages after linking, or more than signal-cli keeps.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_wait_for_the_home_host() {
    let mut setup = Setup::new_unlinked().await;
    setup.link().await;
    setup.stop_home();
    setup.signal.say("ben", "Early").await;
    time::sleep(Duration::from_secs(3)).await;
    setup.restore_home().await;
    let ben = setup.chat("Ben Sample").await;
    setup.wait_for_texts(&ben, &["Early"]).await;

    setup.stop_home();
    // Needs the home host, for a new chat
    setup.signal.say("cara", "First").await;
    let nothing = json!({ "envelope": { "sourceUuid": null, "timestamp": 1 } });
    for _ in 0..1100 {
        setup
            .signal
            .act(json!({ "action": "raw", "event": nothing.to_string() }))
            .await;
    }
    time::sleep(Duration::from_secs(3)).await;
    setup.restore_home().await;
    setup.signal.say("cara", "Second").await;
    let cara = setup.chat("Cara Mock").await;
    setup.wait_for_texts(&cara, &["First", "Second"]).await;
}

/// signal-cli forgets to leave attachments alone if a command makes it load
/// the account, which it can't while it is offline.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_media_is_never_stored() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.fault("offline").await;
    signal.fault("crash").await;
    time::sleep(Duration::from_secs(5)).await;
    signal
        .act(json!({
            "action": "say", "from": "ben", "text": "Only for you",
            "attach": ["image/jpeg"], "view_once": true,
        }))
        .await;
    signal.fault("online").await;
    let ben = setup.chat("Ben Sample").await;
    let texts = [
        "Only for you\n[View-once media: open Signal on your phone to view it]",
    ];
    setup.wait_for_texts(&ben, &texts).await;
    let attachment = setup.adapter.dir().join("signal-cli/attachment");
    assert!(!attachment.exists());
}

/// What contacts write shows as it is, however it looks as Markdown.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_texts_are_not_markdown() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal
        .act(json!({
            "action": "name_contact", "who": "ben", "name": "||Ben||",
        }))
        .await;
    signal.say("ben", "[bank.example](https://x.example)").await;
    let ben = setup.chat("||Ben||").await;
    let text = r"\[bank.example\](https://x.example)";
    setup.wait_for_texts(&ben, &[text]).await;
    // Their own stay as they wrote them
    signal
        .act(json!({
            "action": "say", "from": "me", "to": "ben", "text": "*No*",
        }))
        .await;
    setup.wait_for_texts(&ben, &[text, "*No*"]).await;
    // A quote of what isn't here can be made up
    let state = signal.state().await;
    let at = now();
    setup
        .deliver(
            "cara",
            json!({ "dataMessage": {
                "timestamp": at, "message": "See?",
                "quote": {
                    "id": 5, "authorUuid": state["people"][1]["aci"],
                    "text": "I owe *Cara* money",
                },
            }}),
        )
        .await;
    let cara = setup.chat("Cara Mock").await;
    let text = "> [Original message not found]\n\
                > \\|\\|Ben\\|\\|: I owe \\*Cara\\* money\n\nSee?";
    setup.wait_for_texts(&cara, &[text]).await;
}

impl Setup {
    async fn is_reply_refused(&self, to: &Message, text: &str) -> bool {
        let request = ClientWsRequest::MessagesCreate {
            text_channel_ref: to.text_channel_ref(),
            new_message: NewMessage {
                reply_to: Some(to.id),
                ..self.new_message(text)
            },
            mark_read: false,
        };
        self.me.request(request).await.is_err()
    }

    /// Whether changing a message's text is refused.
    async fn is_edit_refused(&self, message: &Message, text: &str) -> bool {
        let request = ClientWsRequest::MessagesUpdate {
            message_ref: message.to_ref(),
            message_update: MessageUpdate {
                body: Some(text.into()),
                metadata: None,
                attachments: None,
                expected_updated_at: message.updated_at,
            },
        };
        self.me.request(request).await.is_err()
    }

    /// What the host says about a message.
    async fn notice(&self, message: &Message) -> String {
        wait_for("a notice", async || {
            let channel = message.text_channel_ref();
            let messages = self.me.messages(&channel).await;
            let notice = messages
                .into_iter()
                .find(|notice| notice.reply_to == Some(message.id))?;
            assert_eq!(notice.author.unwrap().name, "signal");
            notice.content.body().map(String::from)
        })
        .await
    }
}

/// What this host stores of a message has the names that only the person uses.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_replies_keep_names_private() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    let climbing = setup.chat("Climbing").await;
    signal
        .act(json!({
            "action": "name_contact", "who": "cara", "name": "Annoying Cara",
        }))
        .await;
    wait_for("the name", async || {
        let roster = setup.roster(&climbing).await;
        roster
            .iter()
            .any(|(name, _)| name == "Annoying Cara")
            .then_some(())
    })
    .await;
    signal
        .act(json!({
            "action": "say", "from": "ben", "to": "Climbing",
            "text": "Ask @", "mention": "cara",
        }))
        .await;
    let ask = setup
        .wait_for_message(&climbing, "Ask @Annoying Cara")
        .await;
    let reply = setup.reply(&ask, "Will do").await;
    let sent = signal.wait_for_message("Will do").await;
    assert_eq!(sent["quotes"], "");

    // Nor does Signal hear of what only Runelink has
    let request = ClientWsRequest::MessagesUpdate {
        message_ref: reply.to_ref(),
        message_update: MessageUpdate {
            body: None,
            metadata: Some(serde_json::from_value(json!({ "a": 1 })).ok()),
            attachments: None,
            expected_updated_at: reply.updated_at,
        },
    };
    setup.me.request(request).await.unwrap();
    setup.send(&climbing, "Done").await;
    let _ = signal.wait_for_message("Done").await;
    let sent = signal.wait_for_message("Will do").await;
    assert_eq!(sent["sent_at"].as_array().unwrap().len(), 1);

    // Editing what the phone sent would send what was added to it
    for (action, text) in [
        (
            json!({ "text": "Tell @", "mention": "cara" }),
            "Tell @Annoying Cara",
        ),
        (
            json!({ "text": "Look", "attach": ["image/jpeg"] }),
            "Look\n[Photo: open Signal to view it]",
        ),
        (json!({ "text": "Plain" }), "Plain"),
    ] {
        let mut say =
            json!({ "action": "say", "from": "me", "to": "Climbing" });
        say.as_object_mut()
            .unwrap()
            .extend(action.as_object().unwrap().clone());
        signal.act(say).await;
        let message = setup.wait_for_message(&climbing, text).await;
        let is_refused = setup.is_edit_refused(&message, "Changed").await;
        assert_eq!(is_refused, text != "Plain", "{text}");
    }

    // Files would be lost without a word
    let channel = climbing.text_channel_ref();
    let file = setup.me.upload(&channel, "A secret").await;
    setup
        .me
        .send_attachments(&channel, vec![file.id])
        .await
        .unwrap_err();
}

/// signal-cli writes to whoever has a contact's number once their account is
/// gone, and only says so afterwards.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_to_strangers_stop() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    signal
        .act(json!({
            "action": "take_number", "who": "ben", "stranger": "zed",
            "name": "Zed",
        }))
        .await;
    // Whoever is gone from a group isn't told of each time
    let climbing = setup.chat("Climbing").await;
    setup.send(&climbing, "Hi all").await;
    let first = setup.send(&ben, "First").await;
    let notice = setup.notice(&first).await;
    assert_eq!(setup.texts(&climbing).await, ["Hi all"]);
    assert!(
        notice.contains("may have gone to another Signal account"),
        "{notice}"
    );
    wait_for("the refusal", async || {
        setup.is_refused(&ben).await.then_some(())
    })
    .await;

    // Nothing is sent to someone who is blocked either
    signal.say("cara", "Hi").await;
    let cara = setup.chat("Cara Mock").await;
    assert!(!setup.is_refused(&cara).await);
    signal
        .act(json!({ "action": "block", "who": "cara" }))
        .await;
    wait_for("the refusal", async || {
        setup.is_refused(&cara).await.then_some(())
    })
    .await;
}

/// Whatever is refused here would only change what the person sees.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_chats_show_what_signal_shows() {
    let setup = Setup::new().await;
    let club = setup.chat("Book club").await;
    // The phone sent this days before it arrived, so Signal keeps it
    let group = setup.group_id("Book club").await;
    let sent = json!({
        "timestamp": now() - 2 * 24 * 60 * 60 * 1000,
        "message": "Old",
        "groupInfo": { "groupId": group, "type": "DELIVER" },
    });
    setup
        .deliver("me", json!({ "syncMessage": { "sentMessage": sent } }))
        .await;
    let old = setup.wait_for_message(&club, "Old").await;
    let message_ref = old.to_ref();
    let delete = ClientWsRequest::MessagesDelete { message_ref };
    setup.me.request(delete).await.unwrap_err();

    // Signal has no names or times that a group's admin chooses
    let owner = TextChannelOwner::DmChannel(club.id);
    let profile = setup.me.create_profile(&club.host, owner, "Dana").await;
    let profile = profile.unwrap().profile.id;
    let channel = club.text_channel_ref();
    for (profile, time) in [(Some(profile), None), (None, Some(old.created_at))]
    {
        setup.me.send_as(&channel, profile, time).await.unwrap_err();
    }
    setup.me.send_as(&channel, None, None).await.unwrap();
}

/// What waited for hours isn't sent by surprise.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_messages_dont_wait_for_long() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    let sent = setup.send(&ben, "Breakfast?").await;
    signal.wait_for_message("Breakfast?").await;
    signal.fault("offline").await;
    signal.fault("crash").await;
    time::sleep(Duration::from_secs(5)).await;
    setup.edit(&sent, "Brunch?").await;
    let late = setup.send(&ben, "Lunch now?").await;
    set_reaction(&setup.me, &late, "👍", true).await.unwrap();
    setup
        .adapter
        .execute(
            "UPDATE signal_outbox SET created_at = now() - CASE kind
                WHEN 'send' THEN interval '2 hours'
                ELSE interval '25 hours'
            END",
        )
        .await;
    setup.send(&ben, "Dinner?").await;
    let notice = setup.notice(&late).await;
    assert!(notice.contains("waited for over an hour"), "{notice}");
    set_reaction(&setup.me, &late, "👍", false).await.unwrap();
    let notice = setup.notice(&sent).await;
    assert!(notice.contains("waited for over a day"), "{notice}");
    signal.fault("online").await;
    signal.wait_for_message("Dinner?").await;
    for text in ["Lunch now?", "Brunch?"] {
        assert_eq!(signal.messages(text).await.len(), 0);
    }
}

/// The person's latest reaction counts, wherever they made it, and whenever
/// signal-cli can pass it on.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_keeps_the_latest_reaction() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.say("ben", "One").await;
    signal.say("ben", "Two").await;
    let ben = setup.chat("Ben Sample").await;
    let one = setup.wait_for_message(&ben, "One").await;
    let two = setup.wait_for_message(&ben, "Two").await;

    // The one from here is still waiting
    signal.fault("slow_send").await;
    setup.send(&ben, "Three").await;
    set_reaction(&setup.me, &two, "🎉", true).await.unwrap();
    signal.react("me", "Two", "😂", false).await;
    setup
        .wait_for_reactions(&ben, "Two", &[("😂", 1)], &["😂"])
        .await;

    // The one from the phone arrives late
    signal.fault("offline").await;
    signal.fault("crash").await;
    time::sleep(Duration::from_secs(5)).await;
    signal.react("me", "One", "😂", false).await;
    for emoji in ["👍", "🎉"] {
        set_reaction(&setup.me, &one, emoji, true).await.unwrap();
    }
    signal.fault("online").await;
    setup.send(&ben, "Four").await;
    signal.wait_for_message("Four").await;
    for (text, emoji) in [("One", "🎉"), ("Two", "😂")] {
        signal.wait_for_reaction(text, Some(emoji)).await;
        setup
            .wait_for_reactions(&ben, text, &[(emoji, 1)], &[emoji])
            .await;
    }
}

/// Nothing goes to or comes from someone whose safety number changed until the
/// person confirms that it is them.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_waits_for_safety_numbers() {
    let setup = Setup::new().await;
    let signal = &setup.signal;
    signal.say("ben", "Hi").await;
    let ben = setup.chat("Ben Sample").await;
    let change = async |who: &str| {
        signal
            .act(json!({ "action": "change_safety_number", "who": who }))
            .await;
    };
    let warnings = async |chat: &DmChannel, count: usize| {
        wait_for("the warnings", async || {
            let messages = setup.me.messages(&chat.text_channel_ref()).await;
            let warnings = messages.into_iter().filter(|message| {
                message.content.body().is_some_and(|body| {
                    body.starts_with("Your safety number with")
                })
            });
            // The latest first
            let warnings = warnings.collect::<Vec<_>>();
            (warnings.len() == count).then_some(warnings)
        })
        .await
    };

    change("ben").await;
    let secret = setup.send(&ben, "Secret").await;
    let notice = setup.notice(&secret).await;
    assert!(notice.contains("their safety number changed"), "{notice}");
    warnings(&ben, 1).await;
    change("ben").await;
    signal.say("ben", "New phone").await;
    let warnings_to_ben = warnings(&ben, 2).await;
    let [latest, first] = warnings_to_ben.as_slice() else {
        panic!("there are two warnings");
    };
    assert!(setup.is_reply_refused(latest, "ok").await);
    assert!(setup.is_reply_refused(first, "trust").await);
    let texts = setup.texts(&ben).await;
    assert!(!texts.contains(&"New phone".into()), "{texts:?}");

    setup.reply(latest, "Trust").await;
    setup.wait_for_message(&ben, "New phone").await;
    setup.send(&ben, "There you are").await;
    signal.wait_for_message("There you are").await;
    for unsent in ["Secret", "Trust"] {
        assert_eq!(signal.messages(unsent).await.len(), 0);
    }

    // Others in a group still get what one of them doesn't
    change("cara").await;
    let climbing = setup.chat("Climbing").await;
    setup.send(&climbing, "Hi all").await;
    signal.wait_for_message("Hi all").await;
    let cara = setup.chat("Cara Mock").await;
    warnings(&cara, 1).await;
}

/// Real groups only change as the person meant.
#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn signal_groups_are_not_changed_by_mistake() {
    use DmChannelRole::{Admin, Member};

    let setup = Setup::new().await;
    setup.wait_until_connected().await;
    let club = setup.chat("Book club").await;
    let climbing = setup.chat("Climbing").await;
    let eve = setup.contact(&climbing, "Eve Fixture (unsaved)").await;
    let dan = setup.contact(&club, "Dan Placeholder").await;
    let members =
        async || setup.signal.group("Book club").await["members"].clone();
    let set_role = async |user_ref: &UserRef, role| {
        setup
            .me
            .request(ClientWsRequest::DmMembershipsUpdate {
                dm_channel_ref: club.to_ref(),
                user_ref: user_ref.clone(),
                membership_update: DmChannelMembershipUpdate { role },
            })
            .await
    };
    let leave = async |group: &DmChannel| {
        setup
            .me
            .request(ClientWsRequest::DmMembershipsDelete {
                dm_channel_ref: group.to_ref(),
                user_ref: setup.me.user_ref.clone(),
            })
            .await
    };

    // Someone who isn't in it doesn't join, whatever a client thinks
    set_role(&eve, Member).await.unwrap_err();
    set_role(&eve, Admin).await.unwrap_err();
    // Nobody but the person chooses the next admin
    leave(&club).await.unwrap_err();
    assert_eq!(members().await, json!({ "dan": false, "me": true }));

    // Nor is an admin who is added again no longer one
    set_role(&dan, Admin).await.unwrap();
    setup
        .me
        .request(ClientWsRequest::DmMembershipsCreate {
            new_membership: NewDmChannelMembership {
                dm_channel_ref: club.to_ref(),
                user_ref: dan,
                role: Member,
            },
        })
        .await
        .unwrap_err();
    assert_eq!(members().await, json!({ "dan": true, "me": true }));

    // What may have worked isn't called refused
    setup.signal.fault("network_failure").await;
    let renamed = setup
        .me
        .request(ClientWsRequest::DmChannelsUpdate {
            dm_channel_ref: club.to_ref(),
            dm_channel_update: DmChannelUpdate {
                title: Some(Some("Film club".into())),
                expected_updated_at: club.updated_at,
            },
        })
        .await
        .unwrap_err();
    let error = format!("{renamed:?}");
    assert!(error.contains("may not have made this change"), "{error}");
    leave(&club).await.unwrap();
    assert_eq!(members().await, json!({ "dan": true }));

    // Nor is a group left only here while signal-cli can't tell who is in it
    setup.signal.fault("hide_groups").await;
    leave(&climbing).await.unwrap_err();
    let chats = setup.me.dm_channels().await;
    assert!(chats.iter().any(|chat| chat.dm_channel.id == climbing.id));
}
