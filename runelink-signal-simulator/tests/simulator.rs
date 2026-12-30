//! Runs the program as the adapter's tests do, and checks what it stands in
//! for: linking, and events that can be read again.

use std::{
    net::TcpListener,
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

use reqwest::Client;
use serde_json::{Value, json};
use tokio::time;

const TIMEOUT: Duration = Duration::from_secs(20);

/// A process that stops when dropped.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn simulator(url: &str, args: &[&str]) -> Process {
    let child = Command::new(env!("CARGO_BIN_EXE_signal-simulator"))
        .env("SIGNAL_SIMULATOR", url)
        .args(args)
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    Process(child)
}

fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap().port()
}

struct Daemon {
    url: String,
    http: Client,
}

impl Daemon {
    async fn call(&self, method: &str, params: Value) -> Value {
        let request = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let response = self
            .http
            .post(format!("{}/api/v1/rpc", self.url))
            .json(&request)
            .send()
            .await
            .unwrap();
        response.json().await.unwrap()
    }

    /// Opens an event stream, which reads from Signal until it is dropped.
    async fn events(&self, last_event_id: Option<&str>) -> reqwest::Response {
        let mut request = self.http.get(format!("{}/api/v1/events", self.url));
        if let Some(id) = last_event_id {
            request = request.header("Last-Event-ID", id);
        }
        let response = request.send().await.unwrap();
        assert!(response.status().is_success());
        response
    }
}

/// The ID and content of the next event.
async fn next_event(events: &mut reqwest::Response) -> (String, Value) {
    time::timeout(TIMEOUT, async {
        loop {
            let chunk = events.chunk().await.unwrap().unwrap();
            let text = String::from_utf8(chunk.to_vec()).unwrap();
            // Events are written whole
            let Some(rest) = text.strip_prefix("id:") else {
                continue;
            };
            let (id, rest) = rest.split_once('\n').unwrap();
            let data = rest.trim().split_once("data:").unwrap().1;
            return (id.into(), serde_json::from_str(data).unwrap());
        }
    })
    .await
    .expect("no event arrived in time")
}

async fn wait_until_up(http: &Client, url: &str) {
    time::timeout(TIMEOUT, async {
        while http.get(url).send().await.is_err() {
            time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("it didn't start in time");
}

#[tokio::test]
async fn a_linked_device_gets_events_that_it_can_read_again() {
    let (signal_port, port) = (free_port(), free_port());
    let signal_url = format!("http://127.0.0.1:{signal_port}");
    let data_dir =
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(port.to_string());
    let http = Client::builder().no_proxy().build().unwrap();
    let port_arg = signal_port.to_string();
    let _signal = simulator(&signal_url, &["serve", "--port", &port_arg]);
    wait_until_up(&http, &format!("{signal_url}/state")).await;
    let address = format!("127.0.0.1:{port}");
    let trust = ["--trust-new-identities", "on-first-use"];
    let args = ["--data-dir", data_dir.to_str().unwrap(), "daemon"];
    let args = [&trust[..], &args].concat();
    let receive = ["--receive-mode", "on-connection"];
    let args = [&args[..], &["--http", &address], &receive].concat();
    let _daemon = simulator(&signal_url, &args);
    let daemon = Daemon {
        url: format!("http://{address}"),
        http,
    };
    wait_until_up(&daemon.http, &format!("{}/api/v1/check", daemon.url)).await;
    let act = async |action: Value| {
        let response = daemon
            .http
            .post(format!("{signal_url}/act"))
            .json(&action)
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{action}");
    };

    let accounts = daemon.call("listAccounts", json!({})).await;
    assert_eq!(accounts["result"], json!([]));
    let link = daemon.call("startLink", json!({})).await["result"].clone();
    act(json!({ "action": "approve_link" })).await;
    let linked = daemon.call("finishLink", link).await;
    let account = &linked["result"]["aci"];
    assert!(account.is_string(), "{linked}");

    let mut events = daemon.events(None).await;
    for text in ["One", "Two"] {
        act(json!({ "action": "say", "from": "ben", "text": text })).await;
    }
    let text =
        |event: &Value| event["envelope"]["dataMessage"]["message"].clone();
    let (id, one) = next_event(&mut events).await;
    assert_eq!(text(&one), "One");
    let (_, two) = next_event(&mut events).await;
    assert_eq!(text(&two), "Two");
    // Again after the first one
    let mut events = daemon.events(Some(&id)).await;
    assert_eq!(next_event(&mut events).await.1, two);

    let ben = &two["envelope"]["sourceUuid"];
    let params =
        json!({ "account": account, "recipient": [ben], "message": "Hi" });
    let sent = daemon.call("send", params).await;
    assert_eq!(sent["result"]["results"][0]["type"], "SUCCESS", "{sent}");
    let _ = std::fs::remove_dir_all(data_dir);
}
