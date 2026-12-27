//! End-to-end tests of `rumu -p` (headless print mode), both against a
//! running `rumu` HTTP/WS server and in standalone in-process fallback mode.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

const PATIENCE: Duration = Duration::from_secs(30);

async fn start_server(
    home: &std::path::Path,
    work: &std::path::Path,
    script: &str,
) -> (Child, String) {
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
    (child, base_url)
}

fn jsonl_count(home: &std::path::Path) -> usize {
    let Ok(entries) = std::fs::read_dir(home.join("sessions")) else {
        return 0;
    };
    entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "jsonl"))
        .count()
}

#[tokio::test]
async fn print_against_running_server_text_json_stream_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();

    let script = "\
turns:
  - text: \"hello back\"
  - text: \"from stdin\"
  - text: \"streamed answer\"
  - text: \"first persisted\"
  - text: \"continued reply\"
";
    let (_server, base_url) = start_server(&home, &work, script).await;

    // 1. Default text output in an ephemeral session leaves no journal file.
    let out = Command::new(env!("CARGO_BIN_EXE_rumu"))
        .args(["-p", "--url", &base_url, "hello"])
        .env("RUMU_HOME", &home)
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello back\n");
    assert_eq!(jsonl_count(&home), 0);

    // 2. Piped stdin + JSON output.
    let mut child = Command::new(env!("CARGO_BIN_EXE_rumu"))
        .args(["-p", "-o", "json", "--url", &base_url])
        .env("RUMU_HOME", &home)
        .current_dir(&work)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"piped input\n")
        .await
        .unwrap();
    let out = child.wait_with_output().await.unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json_out: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json_out["result"], "from stdin");
    assert_eq!(json_out["is_error"], false);
    assert!(json_out.get("session_id").is_none());
    assert_eq!(jsonl_count(&home), 0);

    // 3. stream-json emits delta, assistant, and result NDJSON events.
    let out = Command::new(env!("CARGO_BIN_EXE_rumu"))
        .args([
            "-p",
            "-o",
            "stream-json",
            "--url",
            &base_url,
            "stream please",
        ])
        .env("RUMU_HOME", &home)
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let events: Vec<Value> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(events.iter().any(|e| e["type"] == "delta"));
    assert!(events.iter().any(|e| e["type"] == "assistant"));
    let last = events.last().unwrap();
    assert_eq!(last["type"], "result");
    assert_eq!(last["result"], "streamed answer");
    assert_eq!(jsonl_count(&home), 0);

    // 4. --persist writes a journal and returns session_id; --session continues it.
    let out = Command::new(env!("CARGO_BIN_EXE_rumu"))
        .args(["-p", "--persist", "-o", "json", "--url", &base_url, "first"])
        .env("RUMU_HOME", &home)
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let persisted: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(persisted["result"], "first persisted");
    let sid = persisted["session_id"].as_str().unwrap().to_owned();
    assert_eq!(jsonl_count(&home), 1);

    let out = Command::new(env!("CARGO_BIN_EXE_rumu"))
        .args(["-p", "--session", &sid, "--url", &base_url, "second"])
        .env("RUMU_HOME", &home)
        .current_dir(&work)
        .stdin(Stdio::null())
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "continued reply\n");
}

#[tokio::test]
async fn print_standalone_handles_tools_and_headless_ask_without_persisting() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(work.join("note.txt"), "hello-from-cwd").unwrap();

    let script_path = home.join("script.yaml");
    let script = "\
turns:
  - tool_calls:
      - call_id: c1
        name: read
        args: { path: \"note.txt\" }
      - call_id: c2
        name: ask
        args:
          questions:
            - question: \"Which option?\"
  - text: \"done headlessly\"
";
    std::fs::write(&script_path, script).unwrap();

    let out = tokio::time::timeout(
        PATIENCE,
        Command::new(env!("CARGO_BIN_EXE_rumu"))
            .args(["-p", "--standalone", "--no-project", "read and ask"])
            .env("RUMU_HOME", &home)
            .env("RUMU_LLM", format!("script:{}", script_path.display()))
            .current_dir(&work)
            .stdin(Stdio::null())
            .output(),
    )
    .await
    .expect("standalone rumu -p timed out")
    .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "done headlessly\n");
    assert_eq!(jsonl_count(&home), 0);
}
