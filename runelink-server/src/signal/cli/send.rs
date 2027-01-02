//! Sending with signal-cli.

use std::{path::PathBuf, time::Duration};

use serde::Deserialize;
use serde_json::{Value, json};

use super::{Client, Error, Result, RpcError};
use crate::{
    queries::signal::{Chat, Target},
    signal::Aci,
};

/// Sending to a large group takes a while, not counting files.
const SEND_TIMEOUT: Duration = Duration::from_secs(120);
/// The slowest that files may be sent, in bytes per second.
const MIN_UPLOAD_SPEED: u64 = 100_000;
const TYPING_TIMEOUT: Duration = Duration::from_secs(5);

/// signal-cli's codes for commands that it surely didn't carry out: mistakes,
/// untrusted safety numbers, rate limits, captchas, and wrong parameters.
const REFUSALS: [i64; 5] =
    [-1, UNTRUSTED, RATE_LIMITED, -6, super::INVALID_PARAMS];

const UNTRUSTED: i64 = -4;
const RATE_LIMITED: i64 = -5;

/// A message to send, or the next version of one.
#[derive(Debug)]
pub struct NewText<'a> {
    pub chat: &'a Chat,
    pub text: &'a str,
    /// Files to send along, which signal-cli reads.
    pub files: &'a [PathBuf],
    pub file_bytes: u64,
    /// The message it replies to.
    pub quote: Option<Target>,
    pub version: Version,
}

#[derive(Clone, Copy, Debug)]
pub enum Version {
    /// The first one, sent at a time in the past, which names it.
    First { sent_at: i64 },
    /// An edit of the version that was sent at this time.
    Next { replaces: i64 },
}

/// What came of sending something.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Sent at this time, which `missed` of the `total` recipients didn't get,
    /// not counting those who no longer have an account.
    Sent {
        sent_at: i64,
        missed: usize,
        total: usize,
    },
    /// Nobody got it, for this reason.
    Refused(&'static str),
    /// It isn't known to have gone to the contact's account, as signal-cli
    /// looks up who has their number now if theirs is gone.
    Misdirected,
    /// It may or may not have been sent.
    Unknown,
}

#[derive(Deserialize)]
struct SendResponse {
    timestamp: i64,
    #[serde(default)]
    results: Vec<SendResult>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SendResult {
    #[serde(rename = "type")]
    kind: String,
    recipient_address: Address,
}

#[derive(Deserialize)]
struct Address {
    uuid: Option<Aci>,
}

impl SendResponse {
    fn into_outcome(self, chat: &Chat) -> Outcome {
        if let Chat::Contact(contact) = chat
            && self
                .results
                .iter()
                .any(|result| result.recipient_address.uuid != Some(*contact))
        {
            return Outcome::Misdirected;
        }
        let total = self.results.len();
        let failures = self
            .results
            .iter()
            .map(|result| result.kind.as_str())
            .filter(|kind| *kind != "SUCCESS")
            .collect::<Vec<_>>();
        // Nobody can reach them, so that isn't told for every message
        let gone = failures.iter().filter(|kind| **kind == UNREGISTERED);
        let missed = failures.len() - gone.count();
        if !failures.is_empty() {
            log::warn!("Signal reported these when sending: {failures:?}");
        }
        match failures.first() {
            Some(first) if failures.len() == total => {
                if failures.contains(&"NETWORK_FAILURE") {
                    return Outcome::Unknown;
                }
                Outcome::Refused(match *first {
                    UNREGISTERED => "they no longer have a Signal account",
                    "RATE_LIMIT_FAILURE" => RATE_LIMIT_REASON,
                    "IDENTITY_FAILURE" => UNTRUSTED_REASON,
                    _ => "Signal refused it",
                })
            }
            _ => Outcome::Sent {
                sent_at: self.timestamp,
                missed,
                total,
            },
        }
    }
}

/// Why someone who has no account anymore didn't get something.
const UNREGISTERED: &str = "UNREGISTERED_FAILURE";
const UNTRUSTED_REASON: &str =
    "their safety number changed, which you have to confirm first";
const RATE_LIMIT_REASON: &str =
    "Signal limits how much can be sent, so try again later";

impl RpcError {
    /// Whether signal-cli surely didn't do what it was asked. If it has
    /// results, it did, and only failed to tell others.
    pub fn is_refusal(&self) -> bool {
        self.data.is_none() && REFUSALS.contains(&self.code)
    }

    fn into_outcome(self, chat: &Chat) -> Outcome {
        log::warn!("signal-cli failed to send with code {}", self.code);
        // It has the results if nobody got it
        let response = self
            .data
            .and_then(|mut data| data.get_mut("response").map(Value::take))
            .and_then(|response| {
                serde_json::from_value::<SendResponse>(response).ok()
            })
            .filter(|response| !response.results.is_empty());
        match response {
            Some(response) => response.into_outcome(chat),
            None if self.code == UNTRUSTED => {
                Outcome::Refused(UNTRUSTED_REASON)
            }
            None if self.code == RATE_LIMITED => {
                Outcome::Refused(RATE_LIMIT_REASON)
            }
            // It uploads them all before it sends anything
            None if self.message.contains("(AttachmentInvalidException)") => {
                Outcome::Refused("its files couldn't be uploaded")
            }
            None if REFUSALS.contains(&self.code) => {
                Outcome::Refused("Signal refused it")
            }
            None => Outcome::Unknown,
        }
    }
}

impl Client {
    pub async fn send(&self, aci: Aci, new: NewText<'_>) -> Result<Outcome> {
        let mut params = recipient(aci, new.chat);
        params["message"] = json!(new.text);
        if !new.files.is_empty() {
            params["attachments"] = json!(new.files);
        }
        match new.version {
            Version::First { sent_at } => {
                params["timestamp"] = json!(sent_at);
            }
            Version::Next { replaces } => {
                params["editTimestamp"] = json!(replaces);
            }
        }
        // Without its text, which people's apps look up themselves. The one
        // that this host has is for the person, with what they call others.
        if let Some(quoted) = new.quote {
            params["quoteAuthor"] = json!(quoted.author);
            params["quoteTimestamp"] = json!(quoted.sent_at);
        }
        let timeout = SEND_TIMEOUT
            + Duration::from_secs(new.file_bytes / MIN_UPLOAD_SPEED);
        self.call_to_send("send", new.chat, params, timeout).await
    }

    /// Delete a message of the person for everyone.
    pub async fn delete(
        &self,
        aci: Aci,
        chat: &Chat,
        sent_at: i64,
    ) -> Result<Outcome> {
        let mut params = recipient(aci, chat);
        params["targetTimestamp"] = json!(sent_at);
        self.call_to_send("remoteDelete", chat, params, SEND_TIMEOUT)
            .await
    }

    /// React to a message as the person, which replaces their earlier reaction,
    /// or remove the one they have.
    pub async fn react(
        &self,
        aci: Aci,
        chat: &Chat,
        target: Target,
        emoji: &str,
        remove: bool,
    ) -> Result<Outcome> {
        let mut params = recipient(aci, chat);
        params["emoji"] = json!(emoji);
        params["targetAuthor"] = json!(target.author);
        params["targetTimestamp"] = json!(target.sent_at);
        params["remove"] = json!(remove);
        self.call_to_send("sendReaction", chat, params, SEND_TIMEOUT)
            .await
    }

    /// Tell a chat that the person started typing there, or stopped.
    pub async fn send_typing(
        &self,
        aci: Aci,
        chat: &Chat,
        stop: bool,
    ) -> Result<()> {
        let mut params = recipient(aci, chat);
        params["stop"] = json!(stop);
        self.call::<Value>("sendTyping", params, TYPING_TIMEOUT)
            .await
            .map(|_| ())
    }

    /// Only fails if signal-cli can't be reached, so that nothing was sent.
    async fn call_to_send(
        &self,
        method: &str,
        chat: &Chat,
        params: Value,
        timeout: Duration,
    ) -> Result<Outcome> {
        match self.call::<SendResponse>(method, params, timeout).await {
            Ok(response) => Ok(response.into_outcome(chat)),
            Err(Error::Refused(error)) => Ok(error.into_outcome(chat)),
            Err(error @ Error::Unreachable(_)) => Err(error),
            Err(error) => {
                log::warn!("Lost track of something being sent: {error}");
                Ok(Outcome::Unknown)
            }
        }
    }
}

fn recipient(aci: Aci, chat: &Chat) -> Value {
    match chat {
        Chat::Contact(contact) if *contact == aci => {
            json!({ "account": aci, "noteToSelf": true })
        }
        Chat::Contact(contact) => {
            json!({ "account": aci, "recipient": [contact] })
        }
        Chat::Group(id) => json!({ "account": aci, "groupId": id }),
    }
}
