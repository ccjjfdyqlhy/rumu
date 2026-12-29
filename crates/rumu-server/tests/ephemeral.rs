//! End-to-end tests of ephemeral sessions over WebSocket: push isolation,
//! no journal on disk, `delete_on_close` cleanup on disconnect, and survival
//! across reconnect when `delete_on_close` is false.

use std::process::Stdio;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const PATIENCE: Duration = Duration::from_secs(30);

struct Server {
    _child: Child,
    ws_url: String,
    token: String,
}

impl Server {
    async fn start(home: &std::path::Path, work: &std::path::Path, script: &str) -> Self {
        std::fs::create_dir_all(home).unwrap();
        let script_path = home.join("script.yaml");
        std::fs::write(&script_path, script).unwrap();

        let mut child = Command::new(env!("CARGO_BIN_EXE_rumu"))
            .env("RUMU_HOME", home)
            .env("RUMU_PORT", "0")
            .env("RUMU_HOST", "127.0.0.1")
            .env("RUMU_LLM", format!("script:{}", script_path.display()))
            .env("RUST_LOG", "info")
            .current_dir(work)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn rumu server");

        let stderr = child.stderr.take().unwrap();
        let mut lines = BufReader::new(stderr).lines();
        let base_url = tokio::time::timeout(PATIENCE, async {
            while let Ok(Some(line)) = lines.next_line().await {
                if let Some(pos) = line.find("listening on http://") {
                    let url = line[pos + "listening on ".len()..].trim();
                    return url.split_whitespace().next().unwrap().to_owned();
                }
            }
            panic!("rumu exited before logging its listen address");
        })
        .await
        .expect("timed out waiting for rumu to listen");
        tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

        let token = std::fs::read_to_string(home.join("state/token"))
            .unwrap()
            .trim()
            .to_owned();
        let ws_url = format!("{}/ws", base_url.replacen("http://", "ws://", 1));
        Self {
            _child: child,
            ws_url,
            token,
        }
    }

    async fn connect(&self) -> WsClient {
        let mut req = self.ws_url.as_str().into_client_request().unwrap();
        req.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", self.token).parse().unwrap(),
        );
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .expect("connect ws");
        WsClient {
            ws,
            next_id: 1,
            pushes: Vec::new(),
        }
    }
}

struct WsClient {
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    next_id: u64,
    pushes: Vec<Value>,
}

impl WsClient {
    async fn call_raw(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.ws
            .send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        tokio::time::timeout(PATIENCE, async {
            while let Some(Ok(Message::Text(text))) = self.ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    return v;
                }
                self.pushes.push(v);
            }
            panic!("ws closed before response for `{method}`");
        })
        .await
        .expect("rpc timed out")
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let v = self.call_raw(method, params).await;
        assert!(v.get("error").is_none(), "rpc `{method}` failed: {v}");
        v["result"].clone()
    }

    async fn drain_pushes(&mut self, wait: Duration) {
        let deadline = tokio::time::Instant::now() + wait;
        while let Ok(Some(Ok(Message::Text(text)))) =
            tokio::time::timeout_at(deadline, self.ws.next()).await
        {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                self.pushes.push(v);
            }
        }
    }
}

#[tokio::test]
async fn ephemeral_sessions_isolate_pushes_and_respect_delete_on_close() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    // Orphan scratch directory from an earlier crash should be pruned on boot.
    let orphan = home.join("scratch").join("01SORPHAN0000000000000000000");
    std::fs::create_dir_all(&orphan).unwrap();

    let server = Server::start(&home, &work, "turns:\n  - text: \"pong\"\n").await;
    assert!(
        !orphan.exists(),
        "orphan scratch dir should be pruned on boot"
    );

    // Client A simulates a browser watching nothing (landing page).
    let mut browser = server.connect().await;
    browser
        .call("session.watch", json!({ "session": null }))
        .await;

    // Client B creates an ephemeral session bound to its connection.
    let mut cli = server.connect().await;
    let created = cli
        .call(
            "session.create",
            json!({ "ephemeral": true, "delete_on_close": true }),
        )
        .await;
    assert_eq!(created["session"]["ephemeral"], true);
    let sid = created["session"]["id"].as_str().unwrap().to_owned();
    let branch = created["branch"]["id"].as_str().unwrap().to_owned();

    cli.call("prompt", json!({ "branch": branch, "text": "ping" }))
        .await;
    cli.call("branch.wait_idle", json!({ "branch": branch }))
        .await;

    // No journal file on disk, omitted from session.list.
    assert!(!home.join("sessions").join(format!("{sid}.jsonl")).exists());
    let listed = browser.call("session.list", json!({})).await;
    assert!(listed.as_array().unwrap().is_empty());

    // Disconnect Client B: its `delete_on_close` session is removed immediately.
    drop(cli);

    // Wait briefly for the server's socket task to run cleanup.
    let mut gone = false;
    for _ in 0..40 {
        let resp = browser
            .call_raw("session.tree", json!({ "session": sid }))
            .await;
        if resp.get("error").is_some() {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(
        gone,
        "delete_on_close ephemeral session should be deleted on disconnect"
    );

    // Browser must have seen zero pushes mentioning the ephemeral session.
    browser.drain_pushes(Duration::from_millis(100)).await;
    for push in &browser.pushes {
        assert!(
            !push.to_string().contains(&sid),
            "browser leaked push for ephemeral session: {push}"
        );
    }

    // An ephemeral session without `delete_on_close` (Web UI) survives disconnect.
    let mut web_tab = server.connect().await;
    let web_created = web_tab
        .call("session.create", json!({ "ephemeral": true }))
        .await;
    let web_sid = web_created["session"]["id"].as_str().unwrap().to_owned();
    drop(web_tab);
    tokio::time::sleep(Duration::from_millis(100)).await;

    let tree = browser
        .call("session.tree", json!({ "session": web_sid }))
        .await;
    assert_eq!(tree["session"]["ephemeral"], true);

    // Persisting an ephemeral session writes its journal, shows it in
    // session.list, and broadcasts session.updated to other clients.
    let persisted = browser
        .call("session.persist", json!({ "session": web_sid }))
        .await;
    assert_ne!(persisted["session"]["ephemeral"], true);
    assert!(
        home.join("sessions")
            .join(format!("{web_sid}.jsonl"))
            .exists()
    );
    let listed = browser.call("session.list", json!({})).await;
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert_eq!(listed[0]["id"], web_sid);

    let fetched = browser
        .call("session.get", json!({ "session": web_sid }))
        .await;
    assert_eq!(fetched["id"], web_sid);

    browser
        .call("session.delete", json!({ "session": web_sid }))
        .await;
}
