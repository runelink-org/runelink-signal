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
    ClientWsReply, ClientWsRequest, DmChannel, UserRef,
    dm_channel::{DmChannelMember, DmChannelRole},
};
use serde_json::{Value, json};
use tokio::time;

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
