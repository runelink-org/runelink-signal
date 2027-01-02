//! Everything that is specific to signal-cli: running it, its JSON-RPC
//! commands, and its events. Written against signal-cli 0.14.11.
//!
//! signal-cli runs as an HTTP daemon on a loopback port. HTTP rather than its
//! plain JSON-RPC socket, because only its HTTP event stream has IDs to
//! continue from.

use std::{
    error::Error as _,
    path::{Path, PathBuf},
    time::Duration,
};

use runelink_types::Host;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::{
    sync::{Notify, watch},
    time,
};

pub use envelope::{Event, File, Message, Reaction, Text};
pub use events::{Events, count_missed};
pub use groups::GroupUpdate;
pub use process::{Process, run as run_process};
pub use roster::{Contact, Group};
pub use send::{NewText, Outcome, Version};

use super::Aci;

mod envelope;
mod events;
mod groups;
mod process;
mod roster;
mod send;

/// How long commands that only read signal-cli's own data may take.
const LOCAL_TIMEOUT: Duration = Duration::from_secs(20);

/// signal-cli gives up on a code sooner than this.
const LINK_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// signal-cli's code for wrong parameters, which include unknown accounts.
const INVALID_PARAMS: i64 = -32602;

/// How to run signal-cli.
#[derive(Clone, Debug)]
pub struct Config {
    /// This host, which is the only one that may use the data directory.
    pub host: Host,
    pub command: PathBuf,
    /// Where it keeps the account's keys.
    pub data_dir: PathBuf,
    /// The loopback port for its HTTP daemon, which anyone on this machine can
    /// connect to.
    pub port: u16,
}

impl Config {
    /// Where signal-cli stores what it downloads for messages.
    pub fn downloads(&self) -> PathBuf {
        self.data_dir.join("attachments")
    }

    /// Where it stored the file with this ID, unless that isn't a file's name.
    pub fn download(&self, id: &str) -> Option<PathBuf> {
        let is_name = Path::new(id).file_name()? == id;
        is_name.then(|| self.downloads().join(id))
    }

    /// Where this host leaves files for signal-cli to send. It is in the data
    /// directory, as nobody else has access to that.
    pub fn outgoing(&self) -> PathBuf {
        self.data_dir.join("outgoing")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The command never reached signal-cli, so it did nothing.
    #[error("signal-cli can't be reached: {0}")]
    Unreachable(String),
    /// The connection broke or nothing came back in time, so whether
    /// signal-cli did what it was asked is unknown.
    #[error("the connection with signal-cli broke: {0}")]
    Interrupted(String),
    // Without its message, which can have phone numbers in it
    #[error("signal-cli refused a command with code {}", .0.code)]
    Refused(RpcError),
    #[error("signal-cli sent something unexpected: {0}")]
    Unexpected(String),
}

type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Deserialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    data: Option<Value>,
}

#[derive(Deserialize)]
struct RpcResponse {
    result: Option<Value>,
    error: Option<RpcError>,
}

/// Talks to a running signal-cli.
#[derive(Debug)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    is_up: watch::Sender<bool>,
    is_stopping: watch::Sender<bool>,
    restart: Notify,
}

impl Client {
    pub fn new(port: u16) -> reqwest::Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            url: format!("http://127.0.0.1:{port}/api/v1"),
            is_up: watch::Sender::new(false),
            is_stopping: watch::Sender::new(false),
            restart: Notify::new(),
        })
    }

    /// Wait until signal-cli answers, or is stopped for good.
    pub async fn wait_until_up(&self) {
        let mut is_up = self.is_up.subscribe();
        tokio::select! {
            _ = is_up.wait_for(|is_up| *is_up) => {}
            () = self.stopping() => {}
        }
    }

    /// Start signal-cli again, as it only loads accounts well when it starts.
    pub fn restart(&self) {
        self.is_up.send_replace(false);
        self.restart.notify_one();
    }

    /// Stop signal-cli for good.
    pub fn stop(&self) {
        self.is_stopping.send_replace(true);
    }

    pub fn is_stopping(&self) -> bool {
        *self.is_stopping.borrow()
    }

    /// Wait until signal-cli is stopped for good.
    pub async fn stopping(&self) {
        // Fails only without a sender, and this has it
        let _ = self.is_stopping.subscribe().wait_for(|stops| *stops).await;
    }

    async fn check(&self) -> bool {
        let response = self
            .http
            .get(format!("{}/check", self.url))
            .timeout(Duration::from_secs(5))
            .send()
            .await;
        response.is_ok_and(|response| response.status().is_success())
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<T> {
        let request = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let response = self
            .http
            .post(format!("{}/rpc", self.url))
            .json(&request)
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| {
                if error.is_connect() {
                    Error::Unreachable(describe(error))
                } else {
                    Error::Interrupted(describe(error))
                }
            })?;
        let status = response.status();
        let body = response
            .bytes()
            .await
            .map_err(|error| Error::Interrupted(describe(error)))?;
        if !status.is_success() {
            return Err(Error::Unexpected(format!("status {status}")));
        }
        // Its own errors could quote what it was given
        let unexpected = |error: serde_json::Error| {
            Error::Unexpected(format!(
                "a reply to {method} with a {:?} error",
                error.classify()
            ))
        };
        let response =
            serde_json::from_slice::<RpcResponse>(&body).map_err(unexpected)?;
        match response.error {
            Some(error) => Err(Error::Refused(error)),
            None => serde_json::from_value(response.result.unwrap_or_default())
                .map_err(unexpected),
        }
    }

    async fn version(&self) -> Result<String> {
        #[derive(Deserialize)]
        struct Version {
            version: String,
        }
        let version = self
            .call::<Version>("version", json!({}), LOCAL_TIMEOUT)
            .await?;
        Ok(version.version)
    }

    /// A code to link a device with, for the phone to scan.
    pub async fn start_link(&self) -> Result<String> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Started {
            device_link_uri: String,
        }
        let started = self
            .call::<Started>("startLink", json!({}), LINK_TIMEOUT)
            .await?;
        Ok(started.device_link_uri)
    }

    /// Wait until the phone scanned the code, which gives its account. Returns
    /// none if that took too long, after which it needs a new code.
    pub async fn finish_link(
        &self,
        uri: &str,
        device_name: &str,
    ) -> Result<Option<Aci>> {
        let params = json!({ "deviceLinkUri": uri, "deviceName": device_name });
        #[derive(Deserialize)]
        struct Linked {
            aci: Aci,
        }
        match self
            .call::<Linked>("finishLink", params, LINK_TIMEOUT)
            .await
        {
            Ok(linked) => Ok(Some(linked.aci)),
            Err(Error::Refused(error))
                if error.message.starts_with("Link request timed out") =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    /// The accounts that signal-cli is linked to.
    pub async fn accounts(&self) -> Result<Vec<Aci>> {
        #[derive(Deserialize)]
        struct Account {
            aci: Option<Aci>,
        }
        let accounts = self
            .call::<Vec<Account>>("listAccounts", json!({}), LOCAL_TIMEOUT)
            .await?;
        Ok(accounts
            .into_iter()
            .filter_map(|account| account.aci)
            .collect())
    }

    /// Whether signal-cli can use an account that it doesn't list. It leaves
    /// one out if Signal couldn't be reached when it started, and tries again
    /// when a command names it, but then without the settings it was started
    /// with, such as to ignore stories. So it has to start again before the
    /// account is used.
    pub async fn has_account(&self, aci: Aci) -> Result<bool> {
        let params = json!({ "account": aci, "number": aci });
        match self
            .call::<Value>("listIdentities", params, LOCAL_TIMEOUT)
            .await
        {
            Ok(_) => Ok(true),
            Err(Error::Refused(error)) if error.code == INVALID_PARAMS => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    /// An account's events after the given one, or all that signal-cli still
    /// has if it doesn't know that one or none is given. signal-cli only
    /// receives messages while it has someone to give them to.
    pub async fn events(
        &self,
        aci: Aci,
        last_event_id: Option<&str>,
    ) -> Result<Events> {
        // Without an ID, it would leave out what it has already received
        let request = self
            .http
            .get(format!("{}/events?account={aci}", self.url))
            .header("Last-Event-ID", last_event_id.unwrap_or("0"))
            .send();
        let response = time::timeout(LOCAL_TIMEOUT, request)
            .await
            .map_err(|_| Error::Interrupted("no events arrive".into()))?
            .map_err(|error| Error::Unreachable(describe(error)))?;
        if !response.status().is_success() {
            return Err(Error::Unexpected(format!(
                "status {} for events",
                response.status()
            )));
        }
        Ok(Events::new(response, aci))
    }
}

/// An HTTP error with what caused it, which its own message leaves out, but
/// without the URL, which can name the account.
fn describe(error: reqwest::Error) -> String {
    let error = error.without_url();
    let mut description = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        description.push_str(&format!(": {error}"));
        source = error.source();
    }
    description
}
