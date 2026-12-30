//! What must never happen, whatever goes wrong or someone tries.

use serde_json::json;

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
    setup
        .signal
        .act(json!({
            "action": "rename_group", "group": "Climbing", "title": "Chess",
        }))
        .await;
    wait_for("Signal to stop", async || {
        setup
            .adapter
            .log()
            .contains("Stopping Signal")
            .then_some(())
    })
    .await;
    let titles = setup.me.dm_channels().await.into_iter();
    let mut titles =
        titles.filter_map(|it| it.dm_channel.title().map(String::from));
    assert!(titles.all(|title| title != "Chess"));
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
