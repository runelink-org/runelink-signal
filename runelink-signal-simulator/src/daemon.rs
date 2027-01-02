//! Stands in for signal-cli's HTTP daemon, with the simulated Signal behind it.
//!
//! Modelled on `HttpServerHandler.java`, `SseEventBuffer.java`, and
//! `SignalJsonRpcCommandHandler.java` of signal-cli 0.14.11.

use std::{
    collections::VecDeque,
    fs, io,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::stream;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::{
    net::TcpListener,
    sync::watch,
    time::{self as clock, Instant},
};

use crate::{
    commands::{Failure, INVALID_PARAMS, Outcome},
    service::{Account, Receive, Received, Run},
    world::{LOST, Order, made_up_file},
};

/// How many events signal-cli keeps.
const KEPT_EVENTS: usize = 1000;
/// How often signal-cli sends a comment while nothing happens.
const KEEPALIVE: Duration = Duration::from_secs(15);
const LINK_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the simulated Signal may be away, such as while it is restarted.
const GONE_AFTER: Duration = Duration::from_secs(5);

/// signal-cli's arguments for its daemon, as far as they are used.
#[derive(Debug, clap::Args)]
pub struct DaemonArgs {
    #[arg(long)]
    http: SocketAddr,
    #[arg(long)]
    receive_mode: String,
    #[arg(long)]
    no_receive_stdout: bool,
    #[arg(long)]
    ignore_avatars: bool,
    #[arg(long)]
    ignore_stickers: bool,
    #[arg(long)]
    ignore_stories: bool,
}

struct Daemon {
    signal: Signal,
    data_dir: PathBuf,
    account_file: PathBuf,
    started: i64,
    state: Mutex<DaemonState>,
    /// The number of the last event, for whoever waits for more.
    last_event: watch::Sender<u64>,
    /// Counts how often the event streams were closed.
    closings: watch::Sender<u64>,
}

#[derive(Default)]
struct DaemonState {
    account: Option<Account>,
    /// An account that couldn't be loaded, as Signal can't be reached.
    unloaded: Option<Account>,
    /// signal-cli forgets what it was told to ignore if a command loaded the
    /// account.
    downloads_avatars: bool,
    events: VecDeque<(u64, String)>,
    readers: usize,
}

type Shared = Arc<Daemon>;

impl Daemon {
    fn state(&self) -> MutexGuard<'_, DaemonState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn account(&self) -> Option<Account> {
        self.state().account.clone()
    }

    fn set_account(&self, account: Option<Account>) {
        let contents = serde_json::to_string(&account).unwrap();
        fs::write(&self.account_file, contents)
            .expect("the data directory should be writable");
        self.state().account = account;
    }

    async fn is_online(&self) -> bool {
        self.signal.post("is_online", &()).await.unwrap_or(false)
    }

    /// The account that a command or a reader of events names, which signal-cli
    /// tries to load if it couldn't when it started.
    async fn named_account(&self, asked: &str) -> Option<Account> {
        let has_unloaded = self.state().unloaded.is_some();
        if has_unloaded && self.is_online().await {
            let mut state = self.state();
            if let Some(account) =
                state.unloaded.take_if(|account| is_account(account, asked))
            {
                state.account = Some(account);
                state.downloads_avatars = true;
            }
        }
        self.account().filter(|account| is_account(account, asked))
    }
}

/// Connects to the simulated Signal.
struct Signal {
    http: reqwest::Client,
    url: String,
}

impl Signal {
    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> reqwest::Result<T> {
        self.http
            .post(format!("{}/device/{path}", self.url))
            .json(body)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await
    }
}

pub async fn run(
    signal_url: String,
    data_dir: PathBuf,
    trust: String,
    args: DaemonArgs,
) -> io::Result<()> {
    if args.receive_mode != "on-connection" {
        return Err(io::Error::other(
            "only --receive-mode on-connection is simulated",
        ));
    }
    if trust != "on-first-use" {
        return Err(io::Error::other(
            "only --trust-new-identities on-first-use is simulated",
        ));
    }
    fs::create_dir_all(&data_dir)?;
    let account_file = data_dir.join("simulated-account.json");
    let account = match fs::read_to_string(&account_file) {
        Ok(contents) => serde_json::from_str(&contents)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    let listener = TcpListener::bind(args.http).await?;
    let now = OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000;
    let daemon = Arc::new(Daemon {
        signal: Signal {
            http: reqwest::Client::builder()
                .no_proxy()
                .build()
                .map_err(io::Error::other)?,
            url: signal_url,
        },
        data_dir,
        account_file,
        started: now as i64,
        state: Mutex::default(),
        last_event: watch::Sender::new(0),
        closings: watch::Sender::new(0),
    });
    if daemon.is_online().await {
        daemon.state().account = account;
    } else {
        daemon.state().unloaded = account;
    }
    let app = Router::new()
        .route("/api/v1/check", get(|| async {}))
        .route("/api/v1/rpc", post(rpc))
        .route("/api/v1/events", get(events))
        .with_state(daemon.clone());
    tokio::spawn(follow_orders(daemon.clone()));
    tokio::spawn(receive(daemon));
    axum::serve(listener, app).await
}

async fn follow_orders(daemon: Shared) {
    let mut last_seen = Instant::now();
    loop {
        let orders = daemon.signal.post::<Vec<Order>>("orders", &()).await;
        if orders.is_ok() {
            last_seen = Instant::now();
        } else if last_seen.elapsed() > GONE_AFTER {
            // One that outlived its host would otherwise run forever
            eprintln!("Stopping, as the simulated Signal is gone");
            std::process::exit(0);
        }
        for order in orders.unwrap_or_default() {
            match order {
                Order::Crash => crash(),
                Order::DropEvents => {
                    daemon.closings.send_modify(|closings| *closings += 1);
                }
            }
        }
        clock::sleep(Duration::from_millis(50)).await;
    }
}

fn crash() -> ! {
    eprintln!("Crashing, as asked");
    std::process::exit(1)
}

/// Receives from Signal, but only while someone reads the events.
async fn receive(daemon: Shared) {
    let mut acknowledged = 0;
    loop {
        let account = {
            let state = daemon.state();
            state.account.clone().filter(|_| state.readers > 0)
        };
        let Some(account) = account else {
            clock::sleep(Duration::from_millis(20)).await;
            continue;
        };
        let request = Receive {
            device: account.device,
            acknowledged,
        };
        let received =
            match daemon.signal.post::<Received>("receive", &request).await {
                Ok(received) => received,
                Err(_) => {
                    clock::sleep(Duration::from_millis(200)).await;
                    continue;
                }
            };
        if !received.is_linked {
            // The account is gone, and nothing tells those who read its events
            daemon.set_account(None);
            continue;
        }
        for delivery in received.deliveries {
            let sequence = *daemon.last_event.borrow() + 1;
            let mut state = daemon.state();
            download_attachments(&daemon.data_dir, &delivery.envelope)
                .expect("the data directory should be writable");
            if state.downloads_avatars {
                fs::create_dir_all(daemon.data_dir.join("avatars"))
                    .expect("the data directory should be writable");
            }
            state
                .events
                .push_back((sequence, delivery.envelope.to_string()));
            if state.events.len() > KEPT_EVENTS {
                state.events.pop_front();
            }
            drop(state);
            daemon.last_event.send_replace(sequence);
            acknowledged = delivery.id;
        }
    }
}

/// Stores what came with a message, before anyone hears of it.
fn download_attachments(data_dir: &Path, event: &Value) -> io::Result<()> {
    let envelope = &event["envelope"];
    let sent = &envelope["syncMessage"]["sentMessage"];
    for message in [
        &envelope["dataMessage"],
        &envelope["editMessage"]["dataMessage"],
        sent,
        &sent["editMessage"]["dataMessage"],
    ] {
        let attachments = message["attachments"].as_array();
        for attachment in attachments.into_iter().flatten() {
            let id = attachment["id"].as_str().unwrap_or_default();
            let content_type = attachment["contentType"].as_str();
            if !id.starts_with(LOST) {
                let dir = data_dir.join("attachments");
                fs::create_dir_all(&dir)?;
                let file = made_up_file(content_type.unwrap_or_default());
                fs::write(dir.join(id), file)?;
            }
        }
    }
    Ok(())
}

#[derive(Deserialize)]
struct EventsQuery {
    account: Option<String>,
}

/// Counts someone who reads the events, for as long as they do.
struct Reader(Shared);

impl Drop for Reader {
    fn drop(&mut self) {
        self.0.state().readers -= 1;
    }
}

async fn events(
    State(daemon): State<Shared>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Response {
    let account = match query.account {
        Some(asked) => daemon.named_account(&asked).await,
        None => daemon.account(),
    };
    let is_known = account.is_some();
    if !is_known {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let last_event = *daemon.last_event.borrow();
    // After the given event of this run, everything after an unknown one, or
    // only what is new without one
    let after = match headers.get("Last-Event-ID") {
        None => last_event,
        Some(id) => id
            .to_str()
            .ok()
            .and_then(|id| id.split_once('-'))
            .filter(|(started, _)| *started == daemon.started.to_string())
            .and_then(|(_, sequence)| sequence.parse().ok())
            .unwrap_or(0),
    };
    daemon.state().readers += 1;
    let reader = Reader(daemon.clone());
    let changes = daemon.last_event.subscribe();
    let closings = daemon.closings.subscribe();
    let stream = stream::unfold(
        (reader, after, changes, closings),
        |(reader, mut after, mut changes, mut closings)| async move {
            let next = reader
                .0
                .state()
                .events
                .iter()
                .find(|(sequence, _)| *sequence > after)
                .cloned();
            let text = match next {
                Some((sequence, data)) => {
                    after = sequence;
                    format!(
                        "id:{}-{sequence}\nevent:receive\ndata:{data}\n\n",
                        reader.0.started
                    )
                }
                None => {
                    tokio::select! {
                        _ = closings.changed() => return None,
                        _ = changes.wait_for(|last| *last > after) => {
                            String::new()
                        }
                        () = clock::sleep(KEEPALIVE) => ":\n".into(),
                    }
                }
            };
            Some((Ok::<_, io::Error>(text), (reader, after, changes, closings)))
        },
    );
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(stream),
    )
        .into_response()
}

fn is_account(account: &Account, asked: &str) -> bool {
    asked == account.number || asked == account.aci.to_string()
}

#[derive(Deserialize)]
struct RpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

async fn rpc(
    State(daemon): State<Shared>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let is_json = headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"));
    if !is_json {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let request = match serde_json::from_str::<RpcRequest>(&body) {
        Ok(request) => request,
        Err(error) => {
            return Json(json!({
                "jsonrpc": "2.0",
                "error": Failure::new(-32700, error.to_string()),
                "id": null,
            }))
            .into_response();
        }
    };
    let result = command(&daemon, &request.method, request.params).await;
    let Some(id) = request.id else {
        return StatusCode::CREATED.into_response();
    };
    Json(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "result": result, "id": id }),
        Err(error) => json!({ "jsonrpc": "2.0", "error": error, "id": id }),
    })
    .into_response()
}

async fn command(
    daemon: &Shared,
    method: &str,
    mut params: Value,
) -> Result<Value, Failure> {
    let unreachable =
        |error: reqwest::Error| Failure::new(-3, error.to_string());
    match method {
        "version" => return Ok(json!({ "version": "0.14.11-simulated" })),
        "listAccounts" => {
            let accounts = daemon
                .account()
                .into_iter()
                .map(|account| {
                    json!({ "number": account.number, "aci": account.aci })
                })
                .collect();
            return Ok(Value::Array(accounts));
        }
        "startLink" => {
            let uri = daemon
                .signal
                .post::<String>("start_link", &())
                .await
                .map_err(unreachable)?;
            return Ok(json!({ "deviceLinkUri": uri }));
        }
        "finishLink" => return finish_link(daemon, &params).await,
        _ => {}
    }
    let asked = params
        .as_object_mut()
        .and_then(|params| params.remove("account"))
        .ok_or_else(|| {
            Failure::new(
                INVALID_PARAMS,
                "Method requires valid account parameter",
            )
        })?;
    let account = daemon
        .named_account(asked.as_str().unwrap_or_default())
        .await
        .ok_or_else(|| {
            Failure::new(INVALID_PARAMS, "Specified account does not exist")
        })?;
    let request = Run {
        device: account.device,
        method: method.into(),
        params,
    };
    let outcome = daemon
        .signal
        .post::<Outcome>("run", &request)
        .await
        .map_err(unreachable)?;
    if outcome.crashes {
        crash();
    }
    clock::sleep(Duration::from_millis(outcome.delay_ms)).await;
    outcome.result
}

async fn finish_link(
    daemon: &Shared,
    params: &Value,
) -> Result<Value, Failure> {
    let uri = params["deviceLinkUri"]
        .as_str()
        .ok_or_else(|| Failure::new(-1, "Missing deviceLinkUri."))?;
    let deadline = Instant::now() + LINK_TIMEOUT;
    loop {
        let account = daemon
            .signal
            .post::<Option<Account>>("finish_link", &uri)
            .await
            .map_err(|error| Failure::new(-3, error.to_string()))?;
        if let Some(account) = account {
            let result =
                json!({ "number": account.number, "aci": account.aci });
            daemon.set_account(Some(account));
            return Ok(result);
        }
        if Instant::now() > deadline {
            return Err(Failure::new(
                -1,
                "Link request timed out, please try again.",
            ));
        }
        clock::sleep(Duration::from_millis(100)).await;
    }
}
