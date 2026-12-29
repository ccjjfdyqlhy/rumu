//! End-to-end tests of the local read-only CLI (`rumu read`, `rumu list`,
//! `rumu search`) invoked from inside `bash` tool calls, covering both the
//! HTTP server mode and `rumu acp` mode.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    ClientCapabilities, ContentBlock, InitializeRequest, NewSessionRequest, PromptRequest,
    SessionNotification, SessionUpdate, StopReason,
};
use agent_client_protocol::{AcpAgent, AcpAgentConfig, Agent, Client};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const PATIENCE: Duration = Duration::from_secs(30);

/// Run one turn against a live `rumu` HTTP server over WebSocket and return
/// the final nodes of its main branch once the turn finishes.
async fn run_http_server_turn(
    home: &std::path::Path,
    work: &std::path::Path,
    script: &str,
) -> Vec<Value> {
    let script_path = home.join("script.yaml");
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(&script_path, script).unwrap();

    // Pick a free ephemeral port for `RUMU_PORT=0` and read the bound address
    // from the startup log line (`listening on http://127.0.0.1:<port>`).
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

    // Drain stderr in the background so the server never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });

    let token = std::fs::read_to_string(home.join("state/token"))
        .unwrap()
        .trim()
        .to_owned();
    let ws_url = format!("{}/ws", base_url.replacen("http://", "ws://", 1));
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut()
        .insert("Authorization", format!("Bearer {token}").parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .expect("connect ws");

    let mut next_id: u64 = 1;
    let mut call = async |method: &str, params: Value| -> Value {
        let id = next_id;
        next_id += 1;
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        ws.send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        tokio::time::timeout(PATIENCE, async {
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let v: Value = serde_json::from_str(&text).unwrap();
                if v.get("id").and_then(Value::as_u64) == Some(id) {
                    assert!(v.get("error").is_none(), "rpc `{method}` failed: {v}");
                    return v["result"].clone();
                }
            }
            panic!("ws closed before response for `{method}`");
        })
        .await
        .expect("rpc timed out")
    };

    let created = call("session.create", json!({})).await;
    let session_id = created["session"]["id"].as_str().unwrap().to_owned();
    let branch_id = created["branch"]["id"].as_str().unwrap().to_owned();
    let _ = call("session.watch", json!({ "session": session_id })).await;

    let _ = call("prompt", json!({ "branch": branch_id, "text": "go" })).await;

    // Wait until the session is idle (a final assistant text node with no
    // tool calls and no running tasks).
    tokio::time::timeout(PATIENCE, async {
        loop {
            let tree = call("session.tree", json!({ "session": session_id })).await;
            let running = tree["running"]
                .as_array()
                .map(|a| !a.is_empty())
                .unwrap_or(false);
            let tasks_running = tree["tasks"]
                .as_array()
                .map(|a| a.iter().any(|t| t["status"] == "running"))
                .unwrap_or(false);
            let nodes = tree["nodes"].as_array().cloned().unwrap_or_default();
            let done = nodes.iter().any(|n| {
                n["body"]["type"] == "assistant"
                    && n["body"]["content"]["text"]
                        .as_str()
                        .is_some_and(|t| t.contains("ALL_DONE"))
            });
            if done && !running && !tasks_running {
                return nodes;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("timed out waiting for scripted turns to finish")
}

#[tokio::test]
async fn bash_pipes_rumu_cli_in_http_server_mode() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("hello.txt"), "alpha\nbeta\ngamma\n").unwrap();

    // Seed a card in the default assistant's deck so we can read & search it
    // via `rumu` CLI and verify CAS still refuses an un-read edit.
    let decks = rumu_cards::Decks::load(&home).unwrap();
    let assistant = decks.default_assistant();
    let self_deck = decks.get(&assistant).unwrap();
    self_deck
        .write_file(
            "cli-note",
            "---\ndescription: \"cli test card\"\n---\nsecret-card-body\n",
            &rumu_cards::Author::user(),
        )
        .unwrap();

    // Turn 1: background bash emits >25KB output with a needle near the end.
    // Turn 2: once the task completion note wakes the branch, find its id via
    //   `rumu list @rumu:/tasks`, grep the full uncapped output via `rumu read`,
    //   test `| head -n 1` (BrokenPipe), `rumu search`, `rumu read` on a card,
    //   and a missing path returning non-zero exit code.
    // Turn 3: attempt `edit` on the card we only read through the CLI (must fail CAS).
    // Turn 4: reply ALL_DONE.
    let script = r#"
turns:
  - tool_calls:
      - call_id: bg1
        name: bash
        args:
          background: true
          command: |
            i=1
            while [ "$i" -le 700 ]; do
              printf 'pad-%04d xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\n' "$i"
              i=$((i + 1))
            done
            echo 'NEEDLE_IN_HUGE_TASK_OUTPUT'
  - text: "waiting for task"
  - tool_calls:
      - call_id: cli_pipe
        name: bash
        args:
          command: |
            set -euo pipefail
            tid=$(rumu list @rumu:/tasks | awk '/@rumu:\/tasks\/t-/{sub(".*/tasks/","",$1); print $1; exit}')
            echo "TID=$tid"
            rumu read "@rumu:/tasks/$tid/output" | grep NEEDLE_IN_HUGE_TASK_OUTPUT
            # BrokenPipe must exit cleanly with status 0 even under pipefail.
            first=$(rumu read "@rumu:/tasks/$tid/output" | head -n 1)
            echo "FIRST=$first"
            # Read scratch file and card, plus search.
            printf 'alpha\nbeta\ngamma\n' > "$RUMU_SCRATCH_DIR/hello.txt"
            rumu read @scratch:hello.txt --offset 2 --limit 1
            rumu read @rumu:/cards/self/cli-note | grep secret-card-body
            rumu search "cli test card" | grep cli-note
            # Nonexistent path exits non-zero with message on stderr.
            if rumu read @rumu:/no-such-root 2>"$RUMU_SCRATCH_DIR/err"; then
              echo "UNEXPECTED_OK"
              exit 1
            fi
            grep -q "unknown path" "$RUMU_SCRATCH_DIR/err"
            echo "ERR_OK"
  - tool_calls:
      - call_id: cas_edit
        name: edit
        args:
          path: "@rumu:/cards/self/cli-note"
          old_string: "secret-card-body"
          new_string: "changed"
  - text: "ALL_DONE"
"#;

    let nodes = run_http_server_turn(&home, &work, script).await;

    let by_call: BTreeMap<String, (bool, String)> = nodes
        .iter()
        .filter_map(|n| {
            let body = &n["body"];
            (body["type"] == "tool_result").then(|| {
                (
                    body["call_id"].as_str().unwrap().to_owned(),
                    (
                        body["is_error"].as_bool().unwrap_or(false),
                        body["content"]["text"].as_str().unwrap_or("").to_owned(),
                    ),
                )
            })
        })
        .collect();

    let (cli_err, cli_out) = by_call.get("cli_pipe").expect("cli_pipe result");
    assert!(!cli_err, "cli_pipe failed:\n{cli_out}");
    assert!(cli_out.contains("NEEDLE_IN_HUGE_TASK_OUTPUT"), "{cli_out}");
    assert!(cli_out.contains("FIRST=pad-0001"), "{cli_out}");
    assert!(cli_out.contains("\nbeta\n"), "{cli_out}");
    assert!(cli_out.contains("secret-card-body"), "{cli_out}");
    assert!(cli_out.contains("ERR_OK"), "{cli_out}");

    // Reading the card through the CLI must NOT satisfy read-before-write CAS.
    let (edit_err, edit_out) = by_call.get("cas_edit").expect("cas_edit result");
    assert!(
        *edit_err,
        "edit after CLI-only read must fail CAS, got: {edit_out}"
    );
}

#[tokio::test]
async fn bash_uses_rumu_cli_in_acp_mode() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("sample.txt"), "acp-file-line\n").unwrap();

    let script_path = dir.path().join("script.yaml");
    std::fs::write(
        &script_path,
        r#"
turns:
  - tool_calls:
      - call_id: acp_cli
        name: bash
        args:
          command: |
            set -euo pipefail
            rumu list @rumu:/ | grep -q 'tasks/'
            rumu read sample.txt | grep -q 'acp-file-line'
            echo "ACP_CLI_OK"
  - text: "done"
"#,
    )
    .unwrap();

    let agent = AcpAgent::new(
        AcpAgentConfig::new(env!("CARGO_BIN_EXE_rumu"))
            .arg("acp")
            .env("RUMU_HOME", home.display().to_string())
            .env("RUMU_LLM", format!("script:{}", script_path.display()))
            .env("RUST_LOG", "warn"),
    );

    let tool_outputs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let outputs_sink = tool_outputs.clone();

    let run = Client
        .v1()
        .on_receive_notification(
            async move |n: SessionNotification, _cx| {
                if let SessionUpdate::ToolCallUpdate(u) = n.update
                    && let Some(content) = u.fields.content
                {
                    outputs_sink.lock().unwrap().push(format!("{content:?}"));
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_with(agent, async move |cx: ConnectionTo<Agent>| {
            cx.send_request(
                InitializeRequest::new(ProtocolVersion::V1)
                    .client_capabilities(ClientCapabilities::new()),
            )
            .block_task()
            .await?;
            let created = cx
                .send_request(NewSessionRequest::new(work.clone()))
                .block_task()
                .await?;
            let resp = cx
                .send_request(PromptRequest::new(
                    created.session_id,
                    vec![ContentBlock::from("check cli".to_owned())],
                ))
                .block_task()
                .await?;
            assert_eq!(resp.stop_reason, StopReason::EndTurn);
            Ok(())
        });

    tokio::time::timeout(PATIENCE, run)
        .await
        .expect("acp test timed out")
        .expect("acp session failed");

    let joined = tool_outputs.lock().unwrap().join("\n");
    assert!(joined.contains("ACP_CLI_OK"), "acp bash output: {joined}");
}
