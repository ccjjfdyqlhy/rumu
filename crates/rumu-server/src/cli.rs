//! Local read-only CLI (`rumu read`, `rumu list`, `rumu search`) and the HTTP
//! endpoints behind it.
//!
//! Local `bash` tool invocations receive `RUMU_CLI_URL`, `RUMU_CLI_TOKEN`,
//! `RUMU_BRANCH`, and a `PATH` entry pointing at this binary so commands can
//! pipe workspace files and `@rumu` VFS nodes straight into shell tools
//! (`rumu read @rumu:/tasks/t-…/output | grep …`) without truncation or
//! card-read side effects.

use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};

use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::StreamExt;
use rumu_core::{BranchId, Cx, ToolError};
use rumu_plugins::{CLI_BRANCH_ENV, CLI_TOKEN_ENV, CLI_URL_ENV, CliEnv};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::{auth, boot, ws};

const READ_PATH: &str = "/cli/v1/read";
const LIST_PATH: &str = "/cli/v1/list";
const SEARCH_PATH: &str = "/cli/v1/search";

#[derive(Debug, Serialize, Deserialize)]
struct ReadReq {
    branch: String,
    path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offset: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<u64>,
}

#[derive(Debug, Serialize, Deserialize)]
struct ListReq {
    branch: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct SearchReq {
    branch: String,
    query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit: Option<usize>,
}

// ---------------------------------------------------------------------------
// Server side
// ---------------------------------------------------------------------------

/// The `/cli/v1/*` routes, to be placed under [`auth::protect`].
pub fn routes() -> Router<ws::AppState> {
    Router::new()
        .route(READ_PATH, post(handle_read))
        .route(LIST_PATH, post(handle_list))
        .route(SEARCH_PATH, post(handle_search))
}

/// Standalone protected router for `rumu acp` (which has no web server).
pub fn router(state: ws::AppState, token: auth::Token) -> Router {
    auth::protect(routes(), token).with_state(state)
}

/// Build the [`CliEnv`] exported to local `bash` calls for a listener at
/// `addr` authenticated with `token`, preparing a small bin directory pointing
/// at the running `rumu` executable so `rumu` resolves on `PATH`.
pub fn env_for(home: &Path, addr: SocketAddr, token: &auth::Token) -> CliEnv {
    let url = loopback_url(addr);
    let bin_dir = prepare_bin_dir(home);
    CliEnv {
        url,
        token: token.value().to_owned(),
        bin_dir,
    }
}

/// Spawn a process-private loopback CLI server (for `rumu acp`) and return the
/// [`CliEnv`] for local `bash` invocations.
pub async fn spawn_local(state: ws::AppState) -> anyhow::Result<CliEnv> {
    let token = auth::Token::ephemeral();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let env = env_for(&state.home, addr, &token);
    let app = router(state, token);
    tokio::spawn(async move {
        if let Err(e) = axum::serve(listener, app).await {
            warn!(error = %e, "local CLI server exited");
        }
    });
    Ok(env)
}

fn loopback_url(addr: SocketAddr) -> String {
    let host = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => "127.0.0.1".to_owned(),
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) if ip.is_unspecified() => "[::1]".to_owned(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    };
    format!("http://{host}:{}", addr.port())
}

/// Ensure `<home>/cache/bin/rumu` points at this executable (Unix symlink,
/// atomically replaced so concurrent callers never see a missing link). Falls
/// back to the executable's own directory if the symlink cannot be created.
fn prepare_bin_dir(home: &Path) -> Option<PathBuf> {
    let exe = current_exe_clean()?;
    #[cfg(unix)]
    {
        let dir = home.join("cache").join("bin");
        if std::fs::create_dir_all(&dir).is_ok() {
            let link = dir.join("rumu");
            let tmp = dir.join(format!(".rumu.{}", std::process::id()));
            let _ = std::fs::remove_file(&tmp);
            if std::os::unix::fs::symlink(&exe, &tmp).is_ok()
                && std::fs::rename(&tmp, &link).is_ok()
            {
                return Some(dir);
            }
            let _ = std::fs::remove_file(&tmp);
        }
    }
    #[cfg(not(unix))]
    let _ = home;
    exe.parent().map(Path::to_path_buf)
}

/// `current_exe()`, stripping Linux's ` (deleted)` suffix if the binary was
/// replaced on disk before startup finished.
fn current_exe_clean() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let text = exe.to_string_lossy();
    if let Some(clean) = text.strip_suffix(" (deleted)") {
        return Some(PathBuf::from(clean));
    }
    Some(exe)
}

fn branch_cx(state: &ws::AppState, branch: &str) -> Result<Cx, Response> {
    let branch = branch.trim();
    if branch.is_empty() {
        return Err(plain_err(
            StatusCode::BAD_REQUEST,
            "missing `branch` id (set RUMU_BRANCH or pass --branch)",
        ));
    }
    let id = BranchId::from(branch);
    let session = match state.kernel.session_of(&id) {
        Ok(session) => session,
        Err(rumu_kernel::Error::BranchNotFound(_)) => {
            return Err(plain_err(
                StatusCode::NOT_FOUND,
                format!("unknown branch `{branch}`"),
            ));
        }
        Err(e) => return Err(plain_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    };
    Ok(Cx::new(
        session,
        id,
        None,
        Some("cli".to_owned()),
        0,
        state.kernel.runtime(),
    ))
}

fn tool_err(err: ToolError) -> Response {
    match err {
        ToolError::Model(out) => plain_err(StatusCode::BAD_REQUEST, out.content.text),
        ToolError::Fatal(e) => plain_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn plain_err(status: StatusCode, msg: impl Into<String>) -> Response {
    let mut text = msg.into();
    if !text.ends_with('\n') {
        text.push('\n');
    }
    (status, [(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response()
}

async fn handle_read(State(state): State<ws::AppState>, Json(req): Json<ReadReq>) -> Response {
    let cx = match branch_cx(&state, &req.branch) {
        Ok(cx) => cx,
        Err(resp) => return resp,
    };
    match state
        .workspace
        .cli_read(&req.path, req.offset, req.limit, &cx)
        .await
    {
        Ok(bytes) => (
            StatusCode::OK,
            [(CONTENT_TYPE, "application/octet-stream")],
            bytes,
        )
            .into_response(),
        Err(e) => tool_err(e),
    }
}

async fn handle_list(State(state): State<ws::AppState>, Json(req): Json<ListReq>) -> Response {
    let cx = match branch_cx(&state, &req.branch) {
        Ok(cx) => cx,
        Err(resp) => return resp,
    };
    match state.workspace.cli_list(req.path.as_deref(), &cx).await {
        Ok(text) => (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            text,
        )
            .into_response(),
        Err(e) => tool_err(e),
    }
}

async fn handle_search(State(state): State<ws::AppState>, Json(req): Json<SearchReq>) -> Response {
    let cx = match branch_cx(&state, &req.branch) {
        Ok(cx) => cx,
        Err(resp) => return resp,
    };
    match state
        .workspace
        .cli_search(&req.query, req.scope.as_deref(), req.limit, &cx)
        .await
    {
        Ok(text) => (
            StatusCode::OK,
            [(CONTENT_TYPE, "text/plain; charset=utf-8")],
            text,
        )
            .into_response(),
        Err(e) => tool_err(e),
    }
}

// ---------------------------------------------------------------------------
// Client side (`rumu read`, `rumu list`, `rumu search`)
// ---------------------------------------------------------------------------

enum Action {
    Read {
        path: String,
        offset: Option<u64>,
        limit: Option<u64>,
    },
    List {
        path: Option<String>,
    },
    Search {
        query: String,
        scope: Option<String>,
        limit: Option<usize>,
    },
}

struct Parsed {
    action: Action,
    branch: Option<String>,
    url: Option<String>,
}

enum ParseOutcome {
    Run(Parsed),
    Help(&'static str),
}

const READ_USAGE: &str = "\
usage: rumu read <path> [--offset <N>] [--limit <N>] [--branch <id>] [--url <url>]

Read a workspace file or `@rumu` path in full (no truncation; read-only).
Paths accept the same `<workspace>:<path>` and `#L<n>`/`#L<a>-L<b>` anchors as the `read` tool.";

const LIST_USAGE: &str = "\
usage: rumu list [path] [--branch <id>] [--url <url>]

List a workspace directory or `@rumu` path (uncapped; read-only).
Omit `path` to list the branch's default workspace root.";

const SEARCH_USAGE: &str = "\
usage: rumu search <query> [--scope <path>] [--limit <N>] [--branch <id>] [--url <url>]

Search cards (default), past sessions (`--scope @rumu:/sessions[/<id>]`),
or MCP tools (`--scope @rumu:/mcp[/<server>]`).";

/// Run a CLI subcommand when `args[0]` names one (`read`, `list`/`ls`,
/// `search`). Returns `None` for non-CLI invocations (server, `acp`, …), or
/// `Some(exit_code)` once the subcommand has finished.
pub fn try_run(args: &[String]) -> Option<i32> {
    let sub = args.first()?.as_str();
    if !matches!(sub, "read" | "list" | "ls" | "search") {
        return None;
    }
    let parsed = match parse_subcommand(sub, &args[1..]) {
        Ok(ParseOutcome::Help(text)) => {
            println!("{text}");
            return Some(0);
        }
        Ok(ParseOutcome::Run(parsed)) => parsed,
        Err(msg) => {
            eprintln!("rumu {sub}: {msg}");
            return Some(2);
        }
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("rumu {sub}: starting runtime: {e}");
            return Some(1);
        }
    };
    match rt.block_on(execute(parsed)) {
        Ok(()) => Some(0),
        Err(e) => {
            if !e.is_empty() {
                if e.ends_with('\n') {
                    eprint!("{e}");
                } else {
                    eprintln!("{e}");
                }
            }
            Some(1)
        }
    }
}

fn parse_subcommand(sub: &str, args: &[String]) -> Result<ParseOutcome, String> {
    match sub {
        "read" => parse_read(args),
        "list" | "ls" => parse_list(args),
        "search" => parse_search(args),
        _ => unreachable!(),
    }
}

/// Split `--flag=value` into `("--flag", Some("value"))`; plain `--flag` stays
/// `("--flag", None)`.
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

fn parse_u64(flag: &str, raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("`{flag}` expects a non-negative integer, got `{raw}`"))
}

fn parse_read(args: &[String]) -> Result<ParseOutcome, String> {
    let mut path: Option<String> = None;
    let mut offset: Option<u64> = None;
    let mut limit: Option<u64> = None;
    let mut branch: Option<String> = None;
    let mut url: Option<String> = None;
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
                "-h" | "--help" => return Ok(ParseOutcome::Help(READ_USAGE)),
                "--offset" => offset = Some(parse_u64(flag, take_value(flag, inline, &mut iter)?)?),
                "--limit" | "-n" => {
                    limit = Some(parse_u64(flag, take_value(flag, inline, &mut iter)?)?)
                }
                "--branch" => branch = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                "--url" => url = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                _ => return Err(format!("unknown option `{flag}`\n{READ_USAGE}")),
            }
            continue;
        }
        if path.is_some() {
            return Err(format!("unexpected extra argument `{arg}`\n{READ_USAGE}"));
        }
        path = Some(arg.clone());
    }
    let Some(path) = path else {
        return Err(format!("missing `<path>`\n{READ_USAGE}"));
    };
    Ok(ParseOutcome::Run(Parsed {
        action: Action::Read {
            path,
            offset,
            limit,
        },
        branch,
        url,
    }))
}

fn parse_list(args: &[String]) -> Result<ParseOutcome, String> {
    let mut path: Option<String> = None;
    let mut branch: Option<String> = None;
    let mut url: Option<String> = None;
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
                "-h" | "--help" => return Ok(ParseOutcome::Help(LIST_USAGE)),
                "--branch" => branch = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                "--url" => url = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                _ => return Err(format!("unknown option `{flag}`\n{LIST_USAGE}")),
            }
            continue;
        }
        if path.is_some() {
            return Err(format!("unexpected extra argument `{arg}`\n{LIST_USAGE}"));
        }
        path = Some(arg.clone());
    }
    Ok(ParseOutcome::Run(Parsed {
        action: Action::List { path },
        branch,
        url,
    }))
}

fn parse_search(args: &[String]) -> Result<ParseOutcome, String> {
    let mut query_parts: Vec<String> = Vec::new();
    let mut scope: Option<String> = None;
    let mut limit: Option<usize> = None;
    let mut branch: Option<String> = None;
    let mut url: Option<String> = None;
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
                "-h" | "--help" => return Ok(ParseOutcome::Help(SEARCH_USAGE)),
                "--scope" | "-s" => scope = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                "--limit" | "-n" => {
                    let v = parse_u64(flag, take_value(flag, inline, &mut iter)?)?;
                    limit = Some(usize::try_from(v).unwrap_or(usize::MAX));
                }
                "--branch" => branch = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                "--url" => url = Some(take_value(flag, inline, &mut iter)?.to_owned()),
                _ => return Err(format!("unknown option `{flag}`\n{SEARCH_USAGE}")),
            }
            continue;
        }
        query_parts.push(arg.clone());
    }
    if query_parts.is_empty() {
        return Err(format!("missing `<query>`\n{SEARCH_USAGE}"));
    }
    Ok(ParseOutcome::Run(Parsed {
        action: Action::Search {
            query: query_parts.join(" "),
            scope,
            limit,
        },
        branch,
        url,
    }))
}

fn resolve_connection(parsed: &Parsed) -> Result<(String, String, String), String> {
    let branch = parsed
        .branch
        .clone()
        .or_else(|| std::env::var(CLI_BRANCH_ENV).ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            format!(
                "missing branch id: set {CLI_BRANCH_ENV} or pass --branch \
                 (run inside rumu's local bash tool)"
            )
        })?;
    let base = parsed
        .url
        .clone()
        .or_else(|| std::env::var(CLI_URL_ENV).ok())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            let port = std::env::var("RUMU_PORT").unwrap_or_else(|_| "7878".to_owned());
            format!("http://127.0.0.1:{port}")
        });
    let token = std::env::var(CLI_TOKEN_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(read_home_token)
        .ok_or_else(|| {
            format!(
                "missing authentication token: set {CLI_TOKEN_ENV} or point RUMU_HOME at a \
                 running rumu home"
            )
        })?;
    Ok((base.trim_end_matches('/').to_owned(), token, branch))
}

fn read_home_token() -> Option<String> {
    let home = boot::home().ok()?;
    let text = std::fs::read_to_string(home.join("token")).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

async fn execute(parsed: Parsed) -> Result<(), String> {
    let (base, token, branch) = resolve_connection(&parsed)?;
    let (endpoint, body) = match parsed.action {
        Action::Read {
            path,
            offset,
            limit,
        } => (
            READ_PATH,
            serde_json::to_value(ReadReq {
                branch,
                path,
                offset,
                limit,
            })
            .unwrap(),
        ),
        Action::List { path } => (
            LIST_PATH,
            serde_json::to_value(ListReq { branch, path }).unwrap(),
        ),
        Action::Search {
            query,
            scope,
            limit,
        } => (
            SEARCH_PATH,
            serde_json::to_value(SearchReq {
                branch,
                query,
                scope,
                limit,
            })
            .unwrap(),
        ),
    };
    // Always bypass HTTP(S)_PROXY / ALL_PROXY: this talks to the local rumu
    // process over loopback.
    let client = reqwest::Client::builder()
        .no_proxy()
        .build()
        .map_err(|e| format!("building http client: {e}"))?;
    let resp = client
        .post(format!("{base}{endpoint}"))
        .bearer_auth(&token)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("connecting to rumu at {base}: {e}"))?;
    if !resp.status().is_success() {
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        return Err(if text.trim().is_empty() {
            format!("rumu returned {status}")
        } else {
            text
        });
    }
    let mut stdout = io::stdout().lock();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("reading response: {e}"))?;
        if let Err(e) = stdout.write_all(&bytes) {
            if e.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(format!("writing stdout: {e}"));
        }
    }
    if let Err(e) = stdout.flush()
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(format!("flushing stdout: {e}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(items: &[&str]) -> Vec<String> {
        items.iter().map(|x| (*x).to_owned()).collect()
    }

    #[test]
    fn parse_read_flags_and_double_dash() {
        let ParseOutcome::Run(p) =
            parse_read(&s(&["@rumu:/tasks/t-1/output", "--offset=10", "-n", "50"])).unwrap()
        else {
            panic!("expected Run");
        };
        assert!(matches!(
            p.action,
            Action::Read {
                ref path,
                offset: Some(10),
                limit: Some(50),
            } if path == "@rumu:/tasks/t-1/output"
        ));

        let ParseOutcome::Run(p) = parse_read(&s(&["--", "-weird-file"])).unwrap() else {
            panic!("expected Run");
        };
        assert!(matches!(
            p.action,
            Action::Read { ref path, .. } if path == "-weird-file"
        ));
    }

    #[test]
    fn parse_search_joins_query_words() {
        let ParseOutcome::Run(p) = parse_search(&s(&[
            "audio",
            "panic",
            "--scope",
            "@rumu:/sessions",
            "-n",
            "5",
        ]))
        .unwrap() else {
            panic!("expected Run");
        };
        assert!(matches!(
            p.action,
            Action::Search {
                ref query,
                scope: Some(ref scope),
                limit: Some(5),
            } if query == "audio panic" && scope == "@rumu:/sessions"
        ));
    }

    #[test]
    fn loopback_url_handles_unspecified_and_ipv6() {
        assert_eq!(
            loopback_url("0.0.0.0:7878".parse().unwrap()),
            "http://127.0.0.1:7878"
        );
        assert_eq!(
            loopback_url("[::]:7878".parse().unwrap()),
            "http://[::1]:7878"
        );
        assert_eq!(
            loopback_url("127.0.0.1:9000".parse().unwrap()),
            "http://127.0.0.1:9000"
        );
    }
}
