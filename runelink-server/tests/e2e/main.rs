//! End-to-end tests, which drive real hosts through the client SDK. Run them
//! with `make test-e2e`.

mod host;
#[macro_use]
mod user;
mod assets;
mod profiles;
mod signal;

use std::time::Duration;

use runelink_client::{
    requests,
    ws::{Error, HostErrorKind, Status},
};
use runelink_types::{
    AuthTokenRefreshRequest, ClientWsConnectionState, ClientWsReply,
    ClientWsRequest, ServerId, SignupRequest, UserRef, server::ServerMove,
};
use sqlx::Connection;
use tokio::time;

use crate::{
    host::TestHost,
    user::{PASSWORD, TestUser},
};

/// The longest to wait for anything a host should do.
const TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn users_sign_up_and_log_in() {
    let host = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;

    let other_device = TestUser::connect(&host, "alice");
    let error = other_device.log_in("wrong password").await.unwrap_err();
    assert!(
        matches!(&error, Error::Host(error) if error.kind == HostErrorKind::Auth),
        "{error:?}"
    );
    let state = request!(
        other_device,
        ClientWsRequest::ConnectionState,
        ClientWsReply::ConnectionState(state) => state
    );
    assert_eq!(state, ClientWsConnectionState::Unauthenticated);

    other_device.log_in(PASSWORD).await.unwrap();
    let state = request!(
        other_device,
        ClientWsRequest::ConnectionState,
        ClientWsReply::ConnectionState(state) => state
    );
    let user_ref = alice.user_ref.clone();
    assert_eq!(state, ClientWsConnectionState::Authenticated { user_ref });
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn members_receive_messages() {
    let host = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;
    let mut bob = TestUser::sign_up(&host, "bob").await;
    let channel = alice.create_channel().await;
    let text_channel = channel.text_channel_ref().unwrap();
    bob.join(channel.server_ref()).await;

    let message = alice.send(&text_channel, "Hello").await;
    assert_eq!(message.content.body(), Some("Hello"));
    assert_eq!(bob.next_message().await, message);
    assert_eq!(bob.messages(&text_channel).await, [message]);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn members_on_other_hosts_send_and_receive_messages() {
    let host = TestHost::start().await;
    let peer = TestHost::start().await;
    let mut alice = TestUser::sign_up(&host, "alice").await;
    let mut bob = TestUser::sign_up(&peer, "bob").await;
    let channel = alice.create_channel().await;
    let text_channel = channel.text_channel_ref().unwrap();
    bob.join(channel.server_ref()).await;

    let hello = alice.send(&text_channel, "Hello").await;
    assert_eq!(alice.next_message().await, hello);
    assert_eq!(bob.next_message().await, hello);

    let reply = bob.send(&text_channel, "Hi").await;
    assert_eq!(alice.next_message().await, reply);
    assert_eq!(bob.next_message().await, reply);
    assert_eq!(bob.messages(&text_channel).await, [reply, hello]);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn members_reconnect_after_their_home_host_crashes() {
    let host = TestHost::start().await;
    let mut peer = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;
    let mut bob = TestUser::sign_up(&peer, "bob").await;
    let channel = alice.create_channel().await;
    let text_channel = channel.text_channel_ref().unwrap();
    bob.join(channel.server_ref()).await;

    peer.kill();
    bob.wait_for_status(Status::Reconnecting).await;
    let missed = alice.send(&text_channel, "Are you there?").await;

    // The client reconnects on its own, but each connection has to log in
    peer.run().await;
    bob.wait_for_status(Status::Connected).await;
    bob.log_in(PASSWORD).await.unwrap();

    let message = alice.send(&text_channel, "Welcome back").await;
    // The missed message may also still arrive, before this one
    while bob.next_message().await != message {}
    assert_eq!(bob.messages(&text_channel).await, [message, missed]);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn members_get_read_positions_once_an_unreachable_host_is_back() {
    let mut host = TestHost::start().await;
    let peer = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;
    let mut bob = TestUser::sign_up(&peer, "bob").await;
    let channel = alice.create_channel().await;
    let text_channel = channel.text_channel_ref().unwrap();
    bob.join(channel.server_ref()).await;
    alice.send(&text_channel, "Hello").await;
    bob.next_message().await;

    host.kill();
    assert_eq!(bob.read_positions().await, []);

    host.run().await;
    // The hosts' first connection may have made them stale before too
    let summaries = loop {
        bob.wait_for_stale_read_positions().await;
        let summaries = bob.read_positions().await;
        if !summaries.is_empty() {
            break summaries;
        }
    };
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].text_channel_ref, text_channel);
    assert_eq!(summaries[0].unread_count, 1);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn hosts_forget_remote_servers_that_no_user_is_in() {
    let host = TestHost::start().await;
    let mut peer = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;
    let bob = TestUser::sign_up(&peer, "bob").await;
    let left = alice.create_channel().await;
    let joined = alice.create_channel().await;
    bob.join(left.server_ref()).await;
    bob.join(joined.server_ref()).await;
    request!(
        bob,
        ClientWsRequest::MembershipsDelete {
            server_ref: left.server_ref(),
            user_ref: bob.user_ref.clone(),
        },
        ClientWsReply::MembershipsDelete => ()
    );

    // Hosts tell each other who is in their servers when they connect
    peer.kill();
    bob.wait_for_status(Status::Reconnecting).await;
    peer.run().await;
    bob.wait_for_status(Status::Connected).await;
    bob.log_in(PASSWORD).await.unwrap();
    bob.messages(&joined.text_channel_ref().unwrap()).await;

    let cached = sqlx::query_scalar::<_, ServerId>(
        "SELECT id FROM cached_remote_servers",
    )
    .fetch_all(&mut peer.connect_database().await)
    .await
    .unwrap();
    assert_eq!(cached, [joined.server_id]);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn servers_stay_in_the_order_a_user_moves_them_to() {
    let host = TestHost::start().await;
    let peer = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;
    let mut other_device = TestUser::connect(&host, "alice");
    other_device.log_in(PASSWORD).await.unwrap();
    let bob = TestUser::sign_up(&peer, "bob").await;

    let first = alice.create_channel().await.server_ref();
    let second = alice.create_channel().await.server_ref();
    let remote = bob.create_channel().await.server_ref();
    alice.join(remote.clone()).await;
    let carol = TestUser::sign_up(&host, "carol").await;
    carol.join(first.clone()).await;
    carol.join(second.clone()).await;
    let joined = [first.clone(), second.clone(), remote.clone()];
    assert_eq!(alice.servers().await, joined);

    let moved = [remote.clone(), first.clone(), second.clone()];
    assert_eq!(alice.move_server(&remote, 0).await, moved);
    assert_eq!(other_device.next_server_order().await, moved);
    assert_eq!(alice.servers().await, moved);

    // Servers joined later come last, and can be moved like the others.
    let third = alice.create_channel().await.server_ref();
    let order = [remote.clone(), first.clone(), second.clone(), third.clone()];
    assert_eq!(alice.servers().await, order);
    let order = [remote, second.clone(), third, first.clone()];
    assert_eq!(alice.move_server(&first, u32::MAX).await, order);
    assert_eq!(alice.servers().await, order);

    // The order is only the user's own.
    assert_eq!(carol.servers().await, [first.clone(), second]);
    let error = bob
        .request(ClientWsRequest::ServersMove {
            server_ref: first,
            server_move: ServerMove { index: 0 },
        })
        .await
        .unwrap_err();
    assert!(
        matches!(&error, Error::Host(error) if error.kind == HostErrorKind::NotFound),
        "{error:?}"
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn members_hear_of_a_deleted_server_once_their_host_forgot_it() {
    let host = TestHost::start().await;
    let peer = TestHost::start().await;
    let alice = TestUser::sign_up(&host, "alice").await;
    let mut bob = TestUser::sign_up(&peer, "bob").await;
    let server_ref = alice.create_channel().await.server_ref();
    bob.join(server_ref.clone()).await;

    // Holds up the deletion on bob's host
    let mut database = peer.connect_database().await;
    let mut lock = database.begin().await.unwrap();
    sqlx::query("LOCK TABLE cached_remote_servers IN SHARE MODE")
        .execute(&mut *lock)
        .await
        .unwrap();
    alice.delete_server(server_ref.clone()).await;
    time::timeout(TIMEOUT, async {
        let is_held_up = "SELECT EXISTS (SELECT FROM pg_locks WHERE NOT granted
            AND relation = 'cached_remote_servers'::regclass
            AND database = (SELECT oid FROM pg_database
                WHERE datname = current_database()))";
        while !sqlx::query_scalar::<_, bool>(is_held_up)
            .fetch_one(&mut *lock)
            .await
            .unwrap()
        {
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the server wasn't deleted in time");
    // An update sent before this reply has arrived by now
    assert!(bob.servers().await.contains(&server_ref));
    assert!(!bob.heard_server_deleted());

    lock.commit().await.unwrap();
    assert_eq!(bob.next_server_deleted().await, server_ref);
    assert_eq!(bob.servers().await, []);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn limited_hosts_refuse_other_users() {
    let host = TestHost::start_limited(|host| {
        vec![UserRef::new("carol".into(), host.clone())]
    })
    .await;
    let carol = TestUser::sign_up(&host, "carol").await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let api_url = host.host.api_url(false);

    let signup = SignupRequest {
        name: "mallory".into(),
        password: PASSWORD.into(),
    };
    let error = requests::auth::signup(&client, &api_url, &signup)
        .await
        .unwrap_err();
    assert!(is_unauthorized(&error), "{error:?}");
    let error = requests::users::fetch_by_ref(
        &client,
        &api_url,
        None,
        carol.user_ref.clone(),
    )
    .await
    .unwrap_err();
    assert!(is_unauthorized(&error), "{error:?}");
    let profile = requests::users::fetch_by_ref(
        &client,
        &api_url,
        Some(&carol.tokens().await.access_token),
        carol.user_ref.clone(),
    )
    .await
    .unwrap();
    assert_eq!(profile.user.as_ref(), carol.user_ref);

    let mallory = TestUser::connect(&host, "mallory");
    for request in [
        ClientWsRequest::AuthSignup(signup),
        ClientWsRequest::UsersGetByRef {
            user_ref: carol.user_ref.clone(),
        },
    ] {
        assert_refused(mallory.request(request).await);
    }
    assert_eq!(
        carol.look_up(&carol.user_ref).await.unwrap(),
        carol.user_ref
    );
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn limited_hosts_refuse_other_hosts_users() {
    let peer = TestHost::start().await;
    let alice = TestUser::sign_up(&peer, "alice").await;
    let bob = TestUser::sign_up(&peer, "bob").await;
    let host = TestHost::start_limited(|host| {
        let carol = UserRef::new("carol".into(), host.clone());
        vec![alice.user_ref.clone(), carol]
    })
    .await;
    let carol = TestUser::sign_up(&host, "carol").await;
    let stranger_host = TestHost::start().await;
    let mallory = TestUser::sign_up(&stranger_host, "mallory").await;

    // Bob's home host may connect, but he may not use the host
    assert_refused(bob.create_dm(&carol.user_ref, &host.host).await);
    mallory.look_up(&carol.user_ref).await.unwrap_err();
    for dm_host in [&host.host, &stranger_host.host] {
        mallory
            .create_dm(&carol.user_ref, dm_host)
            .await
            .unwrap_err();
    }
    // His home host can ask about her for itself, as hosts that she joins do
    bob.look_up(&carol.user_ref).await.unwrap();
    // Nor may its users add him, as he would receive their messages
    carol
        .create_dm(&bob.user_ref, &host.host)
        .await
        .unwrap_err();
    let group = carol.create_group("Friends").await;
    carol.add_member(&group, &bob.user_ref).await.unwrap_err();
    carol.add_member(&group, &alice.user_ref).await.unwrap();
    // Nor does the host connect to others for its own users
    carol.look_up(&mallory.user_ref).await.unwrap_err();
    assert_eq!(carol.dm_channels().await.len(), 1);

    assert_eq!(
        alice.look_up(&carol.user_ref).await.unwrap(),
        carol.user_ref
    );
    alice.create_dm(&carol.user_ref, &host.host).await.unwrap();
    carol.create_dm(&alice.user_ref, &peer.host).await.unwrap();
    assert_eq!(carol.dm_channels().await.len(), 3);
    assert_eq!(alice.dm_channels().await.len(), 3);

    // Listed users also find those who aren't, but nobody else does
    host.execute(&format!(
        "INSERT INTO users (name, host, role) VALUES ('dave', '{}', 'user')",
        host.host
    ))
    .await;
    let dave = UserRef::new("dave".into(), host.host.clone());
    assert_eq!(alice.look_up(&dave).await.unwrap(), dave);
    assert_refused(
        bob.request(ClientWsRequest::UsersGetByRef {
            user_ref: dave.clone(),
        })
        .await,
    );
    alice.create_dm(&dave, &peer.host).await.unwrap();

    // Their own home host asks for them, over HTTP too
    let profile = requests::users::fetch_by_ref(
        &reqwest::Client::builder().no_proxy().build().unwrap(),
        &peer.host.api_url(false),
        Some(&alice.tokens().await.access_token),
        carol.user_ref.clone(),
    )
    .await
    .unwrap();
    assert_eq!(profile.user.as_ref(), carol.user_ref);
}

#[tokio::test]
#[ignore = "requires PostgreSQL, so make test-e2e runs it"]
async fn users_who_are_no_longer_allowed_cannot_log_in() {
    let mut host = TestHost::start().await;
    let mallory = TestUser::sign_up(&host, "mallory").await;
    let tokens = mallory.tokens().await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let api_url = host.host.api_url(false);
    let look_up = async |token: &str| {
        let user_ref = mallory.user_ref.clone();
        requests::users::fetch_by_ref(&client, &api_url, Some(token), user_ref)
            .await
    };
    // Other hosts don't even look at who asks
    look_up("expired").await.unwrap();
    let refresh = AuthTokenRefreshRequest {
        refresh_token: tokens.refresh_token,
        scope: None,
        client_id: None,
    };
    let mut database = host.connect_database().await;
    let mut count = async || {
        sqlx::query_as::<_, (i64, i64)>(
            "SELECT (SELECT count(*) FROM sessions),
                (SELECT count(*) FROM refresh_tokens)",
        )
        .fetch_one(&mut database)
        .await
        .unwrap()
    };
    let before = count().await;
    host.restart_with(|config| {
        format!(
            "{config}allowed_users = [\"carol@{}\"]\n",
            mallory.user_ref.host
        )
    })
    .await;

    // Not even with what they are still logged in with
    let token = &tokens.access_token;
    let error = look_up(token).await.unwrap_err();
    assert!(is_unauthorized(&error), "{error:?}");
    let error =
        requests::assets::fetch_urls(&client, &api_url, token, &host.host, &[])
            .await
            .unwrap_err();
    assert!(is_unauthorized(&error), "{error:?}");
    let mallory = TestUser::connect(&host, "mallory");
    assert_refused(mallory.log_in(PASSWORD).await);
    let request = ClientWsRequest::AuthTokenRefresh(refresh);
    assert_refused(mallory.request(request).await);
    // Neither started a session nor used up the token
    assert_eq!(count().await, before);
}

fn is_unauthorized(error: &runelink_client::Error) -> bool {
    matches!(error, runelink_client::Error::Status(status, _) if *status == 401)
}

fn assert_refused(result: Result<ClientWsReply, Error>) {
    assert!(
        matches!(&result, Err(Error::Host(error)) if error.kind == HostErrorKind::Auth),
        "{result:?}"
    );
}
