//! What must never happen, whatever goes wrong or someone tries.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::time;

use super::{Setup, wait_for};
use crate::{host::TestHost, user::TestUser};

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
    let chats = setup.me.dm_channels().await;
    assert_eq!(chats.len(), 3, "{chats:?}");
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
