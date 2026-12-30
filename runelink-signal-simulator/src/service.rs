//! Serves the simulated Signal: `/act` and `/state` for people and tests, and
//! `/device` for the simulated signal-cli.

use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    time::{self, Instant},
};
use uuid::Uuid;

use crate::{
    commands::{Failure, INVALID_PARAMS, Outcome},
    world::{Action, Delivery, Link, ME, Order, World},
};

/// How long a device waits for something to arrive before it asks again.
const RECEIVE_WAIT: Duration = Duration::from_millis(500);

type Shared = Arc<Mutex<World>>;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub number: String,
    pub aci: Uuid,
    pub device: u32,
}

#[derive(Serialize, Deserialize)]
pub struct Receive {
    pub device: u32,
    /// The last delivery that the device has stored.
    pub acknowledged: u64,
}

#[derive(Serialize, Deserialize)]
pub struct Received {
    pub is_linked: bool,
    pub deliveries: Vec<Delivery>,
}

#[derive(Serialize, Deserialize)]
pub struct Run {
    pub device: u32,
    pub method: String,
    pub params: Value,
}

pub async fn serve(port: u16) -> std::io::Result<()> {
    let world = Arc::new(Mutex::new(World::with_people()));
    let app = Router::new()
        .route("/act", post(act))
        .route("/state", get(state))
        .route("/device/orders", post(orders))
        .route("/device/is_online", post(is_online))
        .route("/device/start_link", post(start_link))
        .route("/device/finish_link", post(finish_link))
        .route("/device/receive", post(receive))
        .route("/device/run", post(run))
        .with_state(world);
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("Simulating Signal at http://{}", listener.local_addr()?);
    axum::serve(listener, app).await
}

fn lock(world: &Shared) -> MutexGuard<'_, World> {
    world.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn act(
    State(world): State<Shared>,
    Json(action): Json<Action>,
) -> Result<(), (StatusCode, String)> {
    lock(&world)
        .act(action)
        .map_err(|error| (StatusCode::BAD_REQUEST, error))
}

async fn state(State(world): State<Shared>) -> Json<Value> {
    let world = lock(&world);
    Json(json!({
        "is_linked": world.device.is_some(),
        "code_to_scan": world
            .links
            .iter()
            .rfind(|link| link.device.is_none())
            .map(|link| &link.uri),
        "people": world.people,
        "groups": world.groups,
        "messages": world.messages,
        "typing_in": world.typing,
        "waiting_events": world.queue.len(),
    }))
}

async fn orders(State(world): State<Shared>) -> Json<Vec<Order>> {
    Json(std::mem::take(&mut lock(&world).orders))
}

async fn is_online(State(world): State<Shared>) -> Json<bool> {
    Json(!lock(&world).is_offline)
}

async fn start_link(State(world): State<Shared>) -> Json<String> {
    let uri = format!(
        "sgnl://linkdevice?uuid={}&pub_key={}",
        Uuid::new_v4(),
        Uuid::new_v4().simple()
    );
    lock(&world).links.push(Link {
        uri: uri.clone(),
        device: None,
    });
    Json(uri)
}

/// The account that the code was scanned with, if it was.
async fn finish_link(
    State(world): State<Shared>,
    Json(uri): Json<String>,
) -> Json<Option<Account>> {
    let mut world = lock(&world);
    let link = world
        .links
        .iter()
        .position(|link| link.uri == uri && link.device.is_some())
        .map(|index| world.links.remove(index));
    let me = world.person(ME).expect("the person is always there");
    Json(link.and_then(|link| link.device).map(|device| Account {
        number: me.number.clone().unwrap_or_default(),
        aci: me.aci,
        device,
    }))
}

async fn receive(
    State(world): State<Shared>,
    Json(request): Json<Receive>,
) -> Json<Received> {
    let deadline = Instant::now() + RECEIVE_WAIT;
    loop {
        {
            let mut world = lock(&world);
            let is_linked = world.device == Some(request.device);
            if is_linked {
                let acknowledged = request.acknowledged;
                world.queue.retain(|delivery| delivery.id > acknowledged);
            }
            if !is_linked || !world.queue.is_empty() && !world.is_offline {
                return Json(Received {
                    is_linked,
                    deliveries: if is_linked {
                        world.queue.iter().cloned().collect()
                    } else {
                        Vec::new()
                    },
                });
            }
        }
        if Instant::now() > deadline {
            return Json(Received {
                is_linked: true,
                deliveries: Vec::new(),
            });
        }
        time::sleep(Duration::from_millis(20)).await;
    }
}

async fn run(
    State(world): State<Shared>,
    Json(request): Json<Run>,
) -> Json<Outcome> {
    let mut world = lock(&world);
    if world.device != Some(request.device) {
        return Json(Outcome {
            result: Err(Failure::new(
                INVALID_PARAMS,
                "Specified account does not exist",
            )),
            crashes: false,
            delay_ms: 0,
        });
    }
    Json(world.run(&request.method, request.params))
}
