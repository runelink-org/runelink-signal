//! signal-cli's events, which arrive as server-sent events.

use std::time::Duration;

use serde::Deserialize;
use tokio::time::{self, Instant};

use super::{Error, Result, describe};

/// signal-cli sends something at least every 15 seconds.
const SILENCE_TIMEOUT: Duration = Duration::from_secs(60);

/// Something that happened in Signal.
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    /// The person's contacts or groups may have changed.
    RosterChanged,
}

/// A stream of an account's events.
#[derive(Debug)]
pub struct Events {
    response: reqwest::Response,
    parser: Parser,
    last_arrival: Instant,
}

impl Events {
    pub(super) fn new(response: reqwest::Response) -> Self {
        Self {
            response,
            parser: Parser::default(),
            last_arrival: Instant::now(),
        }
    }

    /// The next event with the ID to continue from after it, but no event if
    /// it isn't understood. Nothing is lost if this is cancelled.
    pub async fn next(&mut self) -> Result<(String, Option<Event>)> {
        loop {
            while let Some(raw) = self.parser.next() {
                if let Some(id) = raw.id {
                    return Ok((id, parse(&raw.data)));
                }
            }
            // Counted from the last arrival, as this can be cancelled often
            let deadline = self.last_arrival + SILENCE_TIMEOUT;
            let chunk = time::timeout_at(deadline, self.response.chunk())
                .await
                .map_err(|_| Error::Interrupted("no events arrive".into()))?
                .map_err(|error| Error::Interrupted(describe(error)))?
                .ok_or_else(|| Error::Interrupted("the events ended".into()))?;
            self.last_arrival = Instant::now();
            self.parser.push(&chunk);
        }
    }
}

/// How many events are gone between the last known one and the next, since
/// signal-cli only keeps the latest 1000. Its IDs are the time it started and
/// a number that counts from 1.
pub fn count_missed(last_id: Option<&str>, id: &str) -> u64 {
    let parse = |id: &str| {
        let (run, number) = id.split_once('-')?;
        Some((run.to_owned(), number.parse::<u64>().ok()?))
    };
    let Some((run, number)) = parse(id) else {
        return 0;
    };
    let last = last_id
        .and_then(parse)
        .filter(|(last_run, _)| *last_run == run)
        .map_or(0, |(_, number)| number);
    number.saturating_sub(last + 1)
}

#[derive(Deserialize)]
struct Received {
    envelope: Envelope,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Envelope {
    data_message: Option<DataMessage>,
    sync_message: Option<SyncMessage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SyncMessage {
    sent_message: Option<DataMessage>,
    /// Which of the phone's lists changed.
    #[serde(rename = "type")]
    kind: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DataMessage {
    group_info: Option<GroupInfo>,
}

#[derive(Deserialize)]
struct GroupInfo {
    #[serde(rename = "type")]
    kind: String,
}

fn parse(data: &str) -> Option<Event> {
    match serde_json::from_str::<Received>(data) {
        Ok(received) => received.envelope.into_event(),
        Err(error) => {
            // The message itself could quote what someone wrote
            log::warn!(
                "Skipping a Signal event that isn't understood ({:?} error at \
                 column {})",
                error.classify(),
                error.column()
            );
            None
        }
    }
}

impl Envelope {
    fn into_event(self) -> Option<Event> {
        let mut data = self.data_message;
        if let Some(sync) = self.sync_message {
            if sync.kind.is_some() {
                return Some(Event::RosterChanged);
            }
            data = sync.sent_message;
        }
        let group = data?.group_info?;
        (group.kind == "UPDATE").then_some(Event::RosterChanged)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RawEvent {
    id: Option<String>,
    data: String,
}

/// Splits a stream of server-sent events, which can break anywhere.
#[derive(Debug, Default)]
struct Parser {
    buffer: Vec<u8>,
    event: RawEvent,
}

impl Parser {
    fn push(&mut self, chunk: &[u8]) {
        self.buffer.extend_from_slice(chunk);
    }

    fn next(&mut self) -> Option<RawEvent> {
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let line = self.buffer.drain(..=end).collect::<Vec<_>>();
            let line = String::from_utf8_lossy(&line);
            let line = line.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                let event = std::mem::take(&mut self.event);
                if !event.data.is_empty() {
                    return Some(event);
                }
                continue;
            }
            let (field, value) = line.split_once(':').unwrap_or((line, ""));
            let value = value.strip_prefix(' ').unwrap_or(value);
            match field {
                "id" => self.event.id = Some(value.into()),
                "data" => {
                    if !self.event.data.is_empty() {
                        self.event.data.push('\n');
                    }
                    self.event.data.push_str(value);
                }
                // Comments, which keep the connection open, and event names
                _ => {}
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missed_events_are_counted() {
        for (last_id, id, missed) in [
            (None, "17-1", 0),
            (None, "17-3", 2),
            (Some("17-3"), "17-4", 0),
            (Some("17-3"), "17-3", 0),
            (Some("17-3"), "17-1005", 1001),
            (Some("17-3"), "18-1", 0),
            (Some("17-3"), "18-5", 4),
            (None, "unknown", 0),
        ] {
            assert_eq!(count_missed(last_id, id), missed);
        }
    }

    #[test]
    fn events_are_split_wherever_the_stream_breaks() {
        let stream = ":\nid:17-1\nevent:receive\ndata:{\"a\":\"é: b\"}\n\n\
                      :\n\nid: 17-2\r\ndata: {}\r\n\r\nid:17-3\ndata:{";
        let expected = [("17-1", "{\"a\":\"é: b\"}"), ("17-2", "{}")];
        for size in 1..stream.len() {
            let mut parser = Parser::default();
            let mut events = Vec::new();
            for chunk in stream.as_bytes().chunks(size) {
                parser.push(chunk);
                while let Some(event) = parser.next() {
                    events.push((event.id.unwrap(), event.data));
                }
            }
            let events = events
                .iter()
                .map(|(id, data)| (id.as_str(), data.as_str()))
                .collect::<Vec<_>>();
            assert_eq!(events, expected);
        }
    }
}
