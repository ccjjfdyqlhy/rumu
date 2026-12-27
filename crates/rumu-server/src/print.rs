//! Headless one-shot CLI (`rumu -p` / `rumu --print`): runs a prompt in an
//! ephemeral session (or a persisted/existing one) and prints the reply.
//!
//! Connects over WebSocket to an already-running `rumu` server serving the same
//! `RUMU_HOME` (avoiding cold boot and `RUMU_HOME/lock` contention), falling
//! back to an in-process boot when no server is reachable.

use std::collections::HashMap;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::header;
use futures_util::{SinkExt, StreamExt};
use rumu_core::{Effort, Usage};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tracing_subscriber::EnvFilter;
use yawc::{Frame, HttpRequest, OpCode, Options, WebSocket};

use crate::{boot, ws};

/// Timeout for probing a locally running server before falling back to
/// in-process boot.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Timeout when the user explicitly passed `--url` or `RUMU_CLI_URL`.
const EXPLICIT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long to wait for the trailing `branch.idle` push after `branch.wait_idle`
/// returns.
const FLUSH_WAIT: Duration = Duration::from_secs(5);

const USAGE: &str = "\
usage: rumu -p [options] [prompt]

Run a single prompt headlessly in an ephemeral session and print the reply.
Reads additional input from stdin when piped.

options:
  -p, --print              Run in headless print mode
  -m, --model <ref>        Model override (`provider/model` or `rumu/<alias>`)
      --effort <level>     Reasoning effort (none|minimal|low|medium|high|xhigh|max)
  -a, --assistant <id>     Assistant name or deck id (default: default assistant)
      --project <id>       Project name or deck id (default: matched from cwd)
      --no-project         Run unassigned in cwd instead of matching a project
  -C, --cwd <dir>          Working directory (default: current directory)
  -o, --output-format <f>  Output format: text (default), json, stream-json
      --persist            Keep the session instead of running ephemerally
  -s, --session <id>       Continue an existing session by id
      --url <url>          Connect to a specific rumu server URL
      --standalone         Boot in-process instead of connecting to a running server
  -h, --help               Show this help";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputFormat {
    Text,
    Json,
    StreamJson,
}

#[derive(Debug)]
struct PrintArgs {
    prompt: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
    assistant: Option<String>,
    project: Option<String>,
    no_project: bool,
    cwd: Option<PathBuf>,
    output: OutputFormat,
    persist: bool,
    session: Option<String>,
    url: Option<String>,
    standalone: bool,
}

enum ParseOutcome {
    Run(PrintArgs),
    Help,
}

/// Run headless `-p` / `--print` mode when those flags appear before `--`.
/// Returns `None` for non-print invocations (`rumu`, `rumu acp`, …).
pub fn try_run(args: &[String]) -> Option<i32> {
    if !has_print_flag(args) {
        return None;
    }
    let parsed = match parse_args(args) {
        Ok(ParseOutcome::Help) => {
            println!("{USAGE}");
            return Some(0);
        }
        Ok(ParseOutcome::Run(p)) => p,
        Err(msg) => {
            eprintln!("rumu -p: {msg}");
            return Some(2);
        }
    };
    let prompt = match resolve_prompt(parsed.prompt.as_deref()) {
        Ok(p) => p,
        Err(msg) => {
            eprintln!("rumu -p: {msg}");
            return Some(2);
        }
    };
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("rumu -p: starting runtime: {e}");
            return Some(1);
        }
    };
    Some(rt.block_on(execute(parsed, prompt)))
}

fn has_print_flag(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            return false;
        }
        if arg == "-p" || arg == "--print" {
            return true;
        }
    }
    false
}

fn split_flag(arg: &str) -> (&str, Option<&str>) {
    if let Some(rest) = arg.strip_prefix("--")
        && let Some((k, _)) = rest.split_once('=')
    {
        let cut = 2 + k.len();
        return (&arg[..cut], Some(&arg[cut + 1..]));
    }
    (arg, None)
}

fn take_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    iter: &mut std::slice::Iter<'a, String>,
) -> Result<&'a str, String> {
    if let Some(v) = inline {
        return Ok(v);
    }
    iter.next()
        .map(String::as_str)
        .ok_or_else(|| format!("`{flag}` expects a value"))
}

fn parse_effort(raw: &str) -> Result<Effort, String> {
    serde_json::from_value(Value::String(raw.to_ascii_lowercase())).map_err(|_| {
        format!(
            "invalid `--effort` `{raw}` (expected none, minimal, low, medium, high, xhigh, or max)"
        )
    })
}

fn parse_format(raw: &str) -> Result<OutputFormat, String> {
    match raw {
        "text" => Ok(OutputFormat::Text),
        "json" => Ok(OutputFormat::Json),
        "stream-json" => Ok(OutputFormat::StreamJson),
        other => Err(format!(
            "invalid `--output-format` `{other}` (expected text, json, or stream-json)"
        )),
    }
}

fn parse_args(args: &[String]) -> Result<ParseOutcome, String> {
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut model = None;
    let mut effort = None;
    let mut assistant = None;
    let mut project = None;
    let mut no_project = false;
    let mut cwd = None;
    let mut output = OutputFormat::Text;
    let mut persist = false;
    let mut session = None;
    let mut url = None;
    let mut standalone = false;
    let mut positional_only = false;
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if !positional_only && arg == "--" {
            positional_only = true;
            continue;
        }
        if !positional_only && arg.starts_with('-') && arg != "-" {
            let (flag, inline) = split_flag(arg);
            match flag {
                "-h" | "--help" => return Ok(ParseOutcome::Help),
                "-p" | "--print" => {
                    if let Some(v) = inline {
                        prompt_parts.push(v.to_owned());
                    }
                }
                "-m" | "--model" => {
                    model = Some(take_value(flag, inline, &mut iter)?.to_owned());
                }
                "--effort" => {
                    effort = Some(parse_effort(take_value(flag, inline, &mut iter)?)?);
                }
                "-a" | "--assistant" => {
                    assistant = Some(take_value(flag, inline, &mut iter)?.to_owned());
                }
                "--project" => {
                    project = Some(take_value(flag, inline, &mut iter)?.to_owned());
                }
                "--no-project" => no_project = true,
                "-C" | "--cwd" => {
                    cwd = Some(PathBuf::from(take_value(flag, inline, &mut iter)?));
                }
                "-o" | "--output-format" => {
                    output = parse_format(take_value(flag, inline, &mut iter)?)?;
                }
                "--persist" => persist = true,
                "-s" | "--session" => {
                    session = Some(take_value(flag, inline, &mut iter)?.to_owned());
                }
                "--url" => {
                    url = Some(take_value(flag, inline, &mut iter)?.to_owned());
                }
                "--standalone" => standalone = true,
                _ => return Err(format!("unknown option `{flag}`\n{USAGE}")),
            }
            continue;
        }
        prompt_parts.push(arg.clone());
    }
    if project.is_some() && no_project {
        return Err("`--project` and `--no-project` cannot be used together".into());
    }
    let prompt = (!prompt_parts.is_empty()).then(|| prompt_parts.join(" "));
    Ok(ParseOutcome::Run(PrintArgs {
        prompt,
        model,
        effort,
        assistant,
        project,
        no_project,
        cwd,
        output,
        persist,
        session,
        url,
        standalone,
    }))
}

fn resolve_prompt(arg: Option<&str>) -> Result<String, String> {
    let stdin_text = if !io::stdin().is_terminal() {
        let mut buf = String::new();
        io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| format!("reading stdin: {e}"))?;
        let trimmed = buf.trim();
        (!trimmed.is_empty()).then(|| buf.trim_end().to_owned())
    } else {
        None
    };
    let arg_text = arg.map(str::trim).filter(|s| !s.is_empty());
    match (stdin_text, arg_text) {
        (Some(input), Some(prompt)) => Ok(format!("{input}\n\n{prompt}")),
        (Some(input), None) => Ok(input),
        (None, Some(prompt)) => Ok(prompt.to_owned()),
        (None, None) => Err(format!(
            "missing prompt (pass an argument or pipe stdin)\n{USAGE}"
        )),
    }
}

// ---------------------------------------------------------------------------
// Transport (remote WS to running server, or in-process boot)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Rpc {
    Remote(Arc<RemoteRpc>),
    Local(ws::AppState),
}

type PendingMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

struct RemoteRpc {
    out_tx: mpsc::UnboundedSender<String>,
    pending: PendingMap,
    next_id: AtomicU64,
}

enum PushRx {
    Remote(mpsc::UnboundedReceiver<Value>),
    Local(broadcast::Receiver<Value>),
}

enum Guard {
    Remote(tokio::task::JoinHandle<()>),
    Local(boot::Booted),
}

impl Drop for Guard {
    fn drop(&mut self) {
        if let Self::Remote(task) = self {
            task.abort();
        }
    }
}

struct Connection {
    rpc: Rpc,
    pushes: PushRx,
    guard: Guard,
}

impl Rpc {
    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Self::Remote(r) => r.call(method, params).await,
            Self::Local(state) => ws::call(state, method, &params)
                .await
                .map_err(|(_, msg, _)| msg),
        }
    }

    async fn watch(&self, session: &str) -> Result<(), String> {
        match self {
            Self::Remote(r) => r
                .call("session.watch", json!({ "session": session }))
                .await
                .map(|_| ()),
            Self::Local(_) => Ok(()),
        }
    }
}

impl PushRx {
    async fn recv(&mut self) -> Option<Value> {
        match self {
            Self::Remote(rx) => rx.recv().await,
            Self::Local(rx) => loop {
                match rx.recv().await {
                    Ok(v) => return Some(v),
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => return None,
                }
            },
        }
    }
}

impl Guard {
    /// Close cleanly (deleting any `delete_on_close` session on the server, or
    /// deleting `ephemeral_local` in standalone mode).
    async fn close(self, ephemeral_local: Option<&str>) {
        if let Self::Local(booted) = &self
            && let Some(sid) = ephemeral_local
        {
            let _ = ws::call(&booted.state, "session.delete", &json!({ "session": sid })).await;
        }
        drop(self);
    }
}

impl RemoteRpc {
    async fn connect(base: &str, token: &str, timeout: Duration) -> Result<Connection, String> {
        let ws_url = to_ws_url(base).ok_or_else(|| format!("invalid server URL `{base}`"))?;
        let options = Options::default()
            .with_limits(ws::WS_MESSAGE_LIMIT, ws::WS_MESSAGE_LIMIT)
            .with_balanced_compression()
            .with_no_delay();
        let req = HttpRequest::builder().header(header::AUTHORIZATION, format!("Bearer {token}"));
        let ws = tokio::time::timeout(
            timeout,
            WebSocket::connect(ws_url)
                .with_options(options)
                .with_request(req),
        )
        .await
        .map_err(|_| format!("timed out connecting to {base}"))?
        .map_err(|e| format!("connecting to {base}: {e}"))?;

        let (mut sink, mut stream) = ws.split();
        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
        let (push_tx, pushes) = mpsc::unbounded_channel::<Value>();
        let pending: PendingMap = Arc::new(Mutex::new(HashMap::new()));
        let pending_bg = pending.clone();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    msg = out_rx.recv() => match msg {
                        Some(text) => {
                            if sink.send(Frame::text(text)).await.is_err() {
                                break;
                            }
                        }
                        None => break,
                    },
                    frame = stream.next() => match frame {
                        Some(f) if f.opcode() == OpCode::Text => {
                            let Ok(v) = serde_json::from_slice::<Value>(f.payload()) else {
                                continue;
                            };
                            if let Some(id) = v.get("id").and_then(Value::as_u64) {
                                if let Some(tx) = pending_bg.lock().unwrap().remove(&id) {
                                    let res = if let Some(err) = v.get("error") {
                                        Err(err
                                            .get("message")
                                            .and_then(Value::as_str)
                                            .unwrap_or("request failed")
                                            .to_owned())
                                    } else {
                                        Ok(v.get("result").cloned().unwrap_or(Value::Null))
                                    };
                                    let _ = tx.send(res);
                                }
                            } else if v.get("method").is_some() {
                                let _ = push_tx.send(v);
                            }
                        }
                        Some(f) if f.opcode() == OpCode::Close => break,
                        Some(_) => {}
                        None => break,
                    },
                }
            }
            // Fail any in-flight requests if the socket dropped.
            for (_, tx) in pending_bg.lock().unwrap().drain() {
                let _ = tx.send(Err("connection to rumu server closed".into()));
            }
        });

        Ok(Connection {
            rpc: Rpc::Remote(Arc::new(Self {
                out_tx,
                pending,
                next_id: AtomicU64::new(1),
            })),
            pushes: PushRx::Remote(pushes),
            guard: Guard::Remote(task),
        })
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let frame = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.out_tx
            .send(frame.to_string())
            .map_err(|_| "connection to rumu server closed".to_owned())?;
        rx.await
            .map_err(|_| "connection to rumu server closed".to_owned())?
    }
}

fn to_ws_url(base: &str) -> Option<url::Url> {
    let trimmed = base.trim_end_matches('/');
    let ws = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}/ws")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}/ws")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        if trimmed.ends_with("/ws") {
            trimmed.to_owned()
        } else {
            format!("{trimmed}/ws")
        }
    } else {
        return None;
    };
    ws.parse().ok()
}

fn read_home_token(home: &Path) -> Option<String> {
    let text = std::fs::read_to_string(home.join("token")).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn read_env_token() -> Option<String> {
    std::env::var(rumu_plugins::CLI_TOKEN_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

async fn connect_or_boot(args: &PrintArgs) -> Result<Connection, String> {
    let home = boot::home().map_err(|e| e.to_string())?;

    if !args.standalone {
        if let Some(url) = &args.url {
            let token = read_home_token(&home)
                .or_else(read_env_token)
                .ok_or_else(|| {
                    format!(
                        "missing authentication token: set {} or point RUMU_HOME at a running rumu home",
                        rumu_plugins::CLI_TOKEN_ENV
                    )
                })?;
            return RemoteRpc::connect(url, &token, EXPLICIT_CONNECT_TIMEOUT).await;
        }

        if let Some(token) = read_home_token(&home) {
            let port = std::env::var("RUMU_PORT").unwrap_or_else(|_| "7878".to_owned());
            let base = format!("http://127.0.0.1:{port}");
            if let Ok(conn) = RemoteRpc::connect(&base, &token, PROBE_TIMEOUT).await {
                return Ok(conn);
            }
        } else if let (Some(url), Some(token)) = (
            std::env::var(rumu_plugins::CLI_URL_ENV)
                .ok()
                .filter(|s| !s.trim().is_empty()),
            read_env_token(),
        ) && let Ok(conn) = RemoteRpc::connect(&url, &token, PROBE_TIMEOUT).await
        {
            return Ok(conn);
        }
    }

    // In-process fallback: keep tracing quiet unless RUST_LOG is set.
    init_quiet_tracing();
    let booted = boot::boot(&home).await.map_err(|e| {
        let msg = format!("{e:#}");
        if msg.contains("another rumu process") {
            format!("{msg} (or pass --url to connect to it)")
        } else {
            msg
        }
    })?;
    let cli_env = crate::cli::spawn_local(booted.state.clone())
        .await
        .map_err(|e| e.to_string())?;
    booted.state.workspace.set_cli(cli_env);
    let rpc = Rpc::Local(booted.state.clone());
    let pushes = PushRx::Local(booted.state.kernel.subscribe());
    Ok(Connection {
        rpc,
        pushes,
        guard: Guard::Local(booted),
    })
}

fn init_quiet_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
        .try_init();
}

// ---------------------------------------------------------------------------
// Session setup & execution
// ---------------------------------------------------------------------------

struct RunTarget {
    session: String,
    branch: String,
    ephemeral: bool,
    /// The assistant's default model ref (so `--effort` alone still works).
    assistant_model: Option<String>,
}

fn normalize_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| {
        path.components()
            .filter(|c| *c != Component::CurDir)
            .collect()
    })
}

fn resolve_cwd(explicit: Option<&Path>) -> Result<String, String> {
    let dir = match explicit {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => std::env::current_dir()
            .map_err(|e| format!("reading current directory: {e}"))?
            .join(p),
        None => std::env::current_dir().map_err(|e| format!("reading current directory: {e}"))?,
    };
    if !dir.is_dir() {
        return Err(format!(
            "working directory does not exist: {}",
            dir.display()
        ));
    }
    Ok(normalize_path(&dir).to_string_lossy().into_owned())
}

/// Match `cwd` to the project whose local workspace root is the longest prefix
/// of `cwd`, returning `(project_id, workspace_name, is_default_workspace)`.
fn match_project_by_cwd(
    projects: &[rumu_plugins::Project],
    cwd: &str,
) -> Option<(String, String, bool)> {
    let target = cwd.trim_end_matches(['/', '\\']);
    let mut best_len = 0usize;
    let mut best: Option<(String, String, bool)> = None;
    let mut tied = false;
    for p in projects {
        for (idx, ws) in p.workspaces.iter().enumerate() {
            if !ws.is_local() {
                continue;
            }
            let root = ws.root.as_str().trim_end_matches(['/', '\\']);
            if root.is_empty() {
                continue;
            }
            let matches = target == root
                || target
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/') || rest.starts_with('\\'));
            if !matches {
                continue;
            }
            let len = root.len();
            if len > best_len {
                best_len = len;
                best = Some((p.id.clone(), ws.name.clone(), idx == 0));
                tied = false;
            } else if len == best_len && best.as_ref().is_some_and(|(id, _, _)| id != &p.id) {
                tied = true;
            }
        }
    }
    if tied { None } else { best }
}

async fn resolve_assistant(
    rpc: &Rpc,
    wanted: Option<&str>,
) -> Result<(Option<String>, Option<String>), String> {
    let list = rpc.call("assistant.list", json!({})).await?;
    let items = list.as_array().cloned().unwrap_or_default();
    let pick = if let Some(wanted) = wanted {
        items
            .iter()
            .find(|a| a.get("id").and_then(Value::as_str) == Some(wanted))
            .or_else(|| {
                items.iter().find(|a| {
                    a.get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|n| n.eq_ignore_ascii_case(wanted))
                })
            })
            .ok_or_else(|| {
                let names: Vec<&str> = items
                    .iter()
                    .filter_map(|a| a.get("name").and_then(Value::as_str))
                    .collect();
                format!(
                    "unknown assistant `{wanted}` (available: {})",
                    if names.is_empty() {
                        "none".to_owned()
                    } else {
                        names.join(", ")
                    }
                )
            })?
    } else {
        match items
            .iter()
            .find(|a| a.get("default").and_then(Value::as_bool) == Some(true))
            .or_else(|| items.first())
        {
            Some(a) => a,
            None => return Ok((None, None)),
        }
    };
    let id = wanted.map(|_| {
        pick.get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    });
    let model = pick
        .pointer("/model/model")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok((id, model))
}

async fn open_target(rpc: &Rpc, args: &PrintArgs) -> Result<RunTarget, String> {
    if let Some(sid) = &args.session {
        let tree = rpc
            .call("session.tree", json!({ "session": sid, "tail": 1 }))
            .await?;
        let branch = tree
            .pointer("/session/main_branch")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("session `{sid}` has no main branch"))?
            .to_owned();
        let assistant_id = tree.pointer("/session/assistant").and_then(Value::as_str);
        let (_, assistant_model) = resolve_assistant(rpc, assistant_id).await?;
        rpc.watch(sid).await?;
        return Ok(RunTarget {
            session: sid.clone(),
            branch,
            ephemeral: false,
            assistant_model,
        });
    }

    let (assistant, assistant_model) = resolve_assistant(rpc, args.assistant.as_deref()).await?;
    let cwd = resolve_cwd(args.cwd.as_deref())?;
    let projects: Vec<rumu_plugins::Project> =
        serde_json::from_value(rpc.call("project.list", json!({})).await?)
            .map_err(|e| e.to_string())?;

    enum WorkspacePick {
        Named(String),
        AdHoc(String),
    }

    let (project_id, use_ws) = if let Some(wanted) = &args.project {
        let p = projects
            .iter()
            .find(|p| p.id == *wanted)
            .or_else(|| {
                projects
                    .iter()
                    .find(|p| p.name.eq_ignore_ascii_case(wanted))
            })
            .ok_or_else(|| format!("unknown project `{wanted}`"))?;
        (Some(p.id.clone()), None)
    } else if args.no_project {
        (None, Some(WorkspacePick::AdHoc(cwd.clone())))
    } else if let Some((pid, ws_name, is_default)) = match_project_by_cwd(&projects, &cwd) {
        let ws_switch = (!is_default).then_some(WorkspacePick::Named(ws_name));
        (Some(pid), ws_switch)
    } else {
        (None, Some(WorkspacePick::AdHoc(cwd.clone())))
    };

    let ephemeral = !args.persist;
    let mut params = json!({
        "project": project_id,
        "ephemeral": ephemeral,
        "delete_on_close": ephemeral,
    });
    if let Some(a) = assistant {
        params["assistant"] = json!(a);
    }
    let created = rpc.call("session.create", params).await?;
    let session = created
        .pointer("/session/id")
        .and_then(Value::as_str)
        .ok_or("session.create returned no session id")?
        .to_owned();
    let branch = created
        .pointer("/branch/id")
        .and_then(Value::as_str)
        .ok_or("session.create returned no branch id")?
        .to_owned();
    rpc.watch(&session).await?;

    if let Some(pick) = use_ws {
        match pick {
            WorkspacePick::Named(name) => {
                let text = format!(
                    "The user ran `rumu -p` in `{cwd}`; `{name}` is now the default workspace."
                );
                rpc.call(
                    "branch.use_workspace",
                    json!({ "branch": branch, "name": name, "text": text }),
                )
                .await?;
            }
            WorkspacePick::AdHoc(path) => {
                let text = format!(
                    "The user ran `rumu -p` in `{path}`; it is now the default workspace (`cwd`)."
                );
                rpc.call(
                    "branch.use_workspace",
                    json!({ "branch": branch, "path": path, "text": text }),
                )
                .await?;
            }
        }
    }

    Ok(RunTarget {
        session,
        branch,
        ephemeral,
        assistant_model,
    })
}

fn build_model_choice(args: &PrintArgs, assistant_model: Option<&str>) -> Option<Value> {
    match (&args.model, args.effort) {
        (Some(model), effort) => Some(json!({ "model": model, "effort": effort })),
        (None, Some(effort)) => assistant_model.map(|m| json!({ "model": m, "effort": effort })),
        (None, None) => None,
    }
}

fn headless_decision_answer(request: &Value) -> Value {
    let kind = request
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if kind == "questions" {
        let n = request
            .get("questions")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let answer = json!({
            "custom": "No user can answer here (running headless); decide on your own."
        });
        json!({ "answers": vec![answer; n] })
    } else {
        json!({ "allow": false })
    }
}

fn write_ndjson(val: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{val}");
    let _ = out.flush();
}

async fn execute(args: PrintArgs, prompt: String) -> i32 {
    let Connection {
        rpc,
        mut pushes,
        guard,
    } = match connect_or_boot(&args).await {
        Ok(c) => c,
        Err(e) => {
            eprintln!("rumu -p: {e}");
            return 1;
        }
    };
    let target = match open_target(&rpc, &args).await {
        Ok(t) => t,
        Err(e) => {
            eprintln!("rumu -p: {e}");
            guard.close(None).await;
            return 1;
        }
    };

    let mut prompt_params = json!({
        "branch": target.branch,
        "text": prompt,
    });
    if let Some(choice) = build_model_choice(&args, target.assistant_model.as_deref()) {
        prompt_params["model"] = choice;
    }
    if let Err(e) = rpc.call("prompt", prompt_params).await {
        eprintln!("rumu -p: {e}");
        let local_sid = target.ephemeral.then_some(target.session.as_str());
        guard.close(local_sid).await;
        return 1;
    }

    let mut last_reply = String::new();
    let mut failure: Option<String> = None;
    let mut usage = Usage::default();
    let mut idle_seen = false;
    let mut wait_done = false;
    let mut flush_deadline: Option<tokio::time::Instant> = None;

    // Wait for idle concurrently with pumping pushes (decisions, deltas, nodes).
    let wait_rpc = rpc.clone();
    let wait_branch = target.branch.clone();
    let wait_fut = wait_rpc.call("branch.wait_idle", json!({ "branch": wait_branch }));
    tokio::pin!(wait_fut);

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let mut interrupted = false;

    loop {
        if wait_done && idle_seen {
            break;
        }
        let flush_sleep = async {
            match flush_deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = &mut ctrl_c => {
                interrupted = true;
                break;
            }
            res = &mut wait_fut, if !wait_done => {
                wait_done = true;
                if let Err(e) = res {
                    failure = Some(e);
                    break;
                }
                if !idle_seen {
                    flush_deadline = Some(tokio::time::Instant::now() + FLUSH_WAIT);
                }
            }
            () = flush_sleep, if flush_deadline.is_some() => {
                break;
            }
            push = pushes.recv() => {
                let Some(push) = push else {
                    if failure.is_none() {
                        failure = Some("connection to rumu server closed".into());
                    }
                    break;
                };
                let method = push
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let params = push.get("params").unwrap_or(&Value::Null);

                if method == "decision.requested"
                    && params.get("session").and_then(Value::as_str) == Some(target.session.as_str())
                {
                    if let Some(id) = params.get("id").and_then(Value::as_str) {
                        let answer = headless_decision_answer(
                            params.get("request").unwrap_or(&Value::Null),
                        );
                        let rpc = rpc.clone();
                        let id = id.to_owned();
                        tokio::spawn(async move {
                            let _ = rpc
                                .call("decision.answer", json!({ "id": id, "answer": answer }))
                                .await;
                        });
                    }
                    continue;
                }

                let on_main = params.get("branch").and_then(Value::as_str)
                    == Some(target.branch.as_str());

                match method {
                    "branch.idle" if on_main => {
                        idle_seen = true;
                    }
                    "turn.started" if on_main => {
                        failure = None;
                    }
                    "turn.error" if on_main => {
                        let msg = params
                            .get("message")
                            .and_then(Value::as_str)
                            .unwrap_or("the turn failed")
                            .to_owned();
                        if args.output == OutputFormat::StreamJson {
                            write_ndjson(&json!({ "type": "error", "message": msg }));
                        }
                        failure = Some(msg);
                    }
                    "llm.delta" if on_main && args.output == OutputFormat::StreamJson => {
                        if let Some(text) = params.get("text").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            write_ndjson(&json!({ "type": "delta", "text": text }));
                        }
                        if let Some(text) = params.get("reasoning").and_then(Value::as_str)
                            && !text.is_empty()
                        {
                            write_ndjson(&json!({ "type": "reasoning", "text": text }));
                        }
                    }
                    "node.appended"
                        if params.pointer("/node/session").and_then(Value::as_str)
                            == Some(target.session.as_str()) =>
                    {
                        let body = params.pointer("/node/body").unwrap_or(&Value::Null);
                        if let Some(Ok(u)) = body
                            .get("usage")
                            .cloned()
                            .map(serde_json::from_value::<Usage>)
                        {
                            usage.prompt_tokens += u.prompt_tokens;
                            usage.completion_tokens += u.completion_tokens;
                            usage.cached_tokens += u.cached_tokens;
                            usage.cache_creation_tokens += u.cache_creation_tokens;
                        }
                        if on_main {
                            match body.get("type").and_then(Value::as_str) {
                                Some("assistant") => {
                                    let text = body
                                        .pointer("/content/text")
                                        .and_then(Value::as_str)
                                        .unwrap_or_default();
                                    if !text.trim().is_empty() {
                                        last_reply = text.to_owned();
                                    }
                                    if args.output == OutputFormat::StreamJson {
                                        write_ndjson(&json!({
                                            "type": "assistant",
                                            "text": text,
                                            "tool_calls": body.get("tool_calls").unwrap_or(&json!([])),
                                            "usage": body.get("usage").unwrap_or(&Value::Null),
                                        }));
                                    }
                                }
                                Some("tool_result") if args.output == OutputFormat::StreamJson => {
                                    write_ndjson(&json!({
                                        "type": "tool_result",
                                        "call_id": body.get("call_id").unwrap_or(&Value::Null),
                                        "is_error": body.get("is_error").and_then(Value::as_bool).unwrap_or(false),
                                        "text": body.pointer("/content/text").and_then(Value::as_str).unwrap_or_default(),
                                    }));
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    if interrupted {
        if !target.ephemeral {
            let _ = rpc.call("abort", json!({ "branch": target.branch })).await;
        }
        let local_sid = target.ephemeral.then_some(target.session.as_str());
        guard.close(local_sid).await;
        return 130;
    }

    let kept_session = (!target.ephemeral).then_some(target.session.as_str());
    let local_sid = target.ephemeral.then_some(target.session.as_str());
    guard.close(local_sid).await;

    let is_error = failure.is_some();
    match args.output {
        OutputFormat::Text => {
            if let Some(err) = failure {
                eprintln!("rumu -p: {err}");
            } else if !last_reply.is_empty() {
                let mut out = io::stdout().lock();
                let _ = write!(out, "{last_reply}");
                if !last_reply.ends_with('\n') {
                    let _ = writeln!(out);
                }
            }
        }
        OutputFormat::Json | OutputFormat::StreamJson => {
            let mut obj = json!({
                "result": last_reply,
                "is_error": is_error,
                "usage": usage,
            });
            if args.output == OutputFormat::StreamJson {
                obj["type"] = json!("result");
            }
            if let Some(sid) = kept_session {
                obj["session_id"] = json!(sid);
            }
            if let Some(err) = failure {
                obj["error"] = json!(err);
            }
            write_ndjson(&obj);
        }
    }
    if is_error { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn parses_print_flags_and_prompt() {
        let ParseOutcome::Run(p) = parse_args(&s(&[
            "-p",
            "-m",
            "rumu/main",
            "--effort=high",
            "-a",
            "writer",
            "-o",
            "stream-json",
            "--persist",
            "hello",
            "world",
        ]))
        .unwrap() else {
            panic!("expected Run");
        };
        assert_eq!(p.prompt.as_deref(), Some("hello world"));
        assert_eq!(p.model.as_deref(), Some("rumu/main"));
        assert_eq!(p.effort, Some(Effort::High));
        assert_eq!(p.assistant.as_deref(), Some("writer"));
        assert_eq!(p.output, OutputFormat::StreamJson);
        assert!(p.persist);
    }

    #[test]
    fn rejects_conflicting_project_flags() {
        assert!(parse_args(&s(&["-p", "--project", "p", "--no-project", "hi"])).is_err());
    }

    #[test]
    fn detects_print_flag_only_before_double_dash() {
        assert!(has_print_flag(&s(&["-p", "hi"])));
        assert!(has_print_flag(&s(&["-m", "x", "--print", "hi"])));
        assert!(!has_print_flag(&s(&["acp"])));
        assert!(!has_print_flag(&s(&["--", "-p"])));
    }
}
