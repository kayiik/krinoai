//! The `krino-relay` host: an axum server that accepts launches
//! from one main Krino, spawns the leased child with exactly the
//! leased argv/env/flags, streams its stdout as SSE events, and
//! serves worktrees, diffs, and allowlisted files.
//!
//! Auth: every request (including `/health`) needs a Bearer
//! `krino_relay_...` key verified by hash lookup against this
//! host's own `relay_keys` table. Operator tokens and operator MCP
//! keys are never accepted here.
//!
//! Kill semantics mirror `runner::process`: on Linux the child
//! runs in its own process group with PR_SET_PDEATHSIG (SIGKILL on
//! relay death), so a dead relay/main cannot orphan agents; abort
//! kills the whole process group. On Windows the child is created
//! with CREATE_NO_WINDOW and abort uses `taskkill /T /F` (a job
//! object is the follow-up; see the module note in `runner`).
//!
//! Desk-loss watchdog (#20): the desk polls `/runs/{id}/events`
//! every ~250ms for the whole turn, so that poll is the heartbeat.
//! If it stops (desk restart, connection loss) the child would
//! otherwise keep running as an orphan and a later resume could
//! duplicate the assignment. A run whose events have not been
//! polled within the watchdog window is aborted here, on the
//! relay, without needing the desk to come back first.
//!
//! The GitHub token from a lease lives in process memory only
//! (`RelayRunInner::github_token`), is injected into the child env,
//! and is dropped when the run ends. It is never written to a file,
//! the instructions file, logs, or artifacts.
mod worker;
use super::protocol::*;
use crate::{auth, store::Db, util::*, worktree};
use axum::{
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::IpAddr,
    path::PathBuf,
    process::{ChildStdin, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Default desk-poll watchdog window. The desk polls events every
/// ~250ms and only pauses polling while it answers one worker call,
/// so 45s of silence means the desk is gone, not busy. Well inside
/// the #20 five-minute recovery bound.
pub const POLL_WATCHDOG_MS: u64 = 45_000;
/// Relay-side override that may only shorten the watchdog window
/// (disposable verification runs prove orphan cleanup without
/// waiting out the default); invalid values fall back to it.
pub const POLL_WATCHDOG_ENV: &str = "KRINO_RELAY_POLL_WATCHDOG_MS";

pub(crate) fn parse_poll_watchdog_ms(raw: Option<&str>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .map(|v| v.clamp(1_000, POLL_WATCHDOG_MS))
        .unwrap_or(POLL_WATCHDOG_MS)
}

fn poll_watchdog() -> Duration {
    Duration::from_millis(parse_poll_watchdog_ms(
        std::env::var(POLL_WATCHDOG_ENV).ok().as_deref(),
    ))
}

/// Pure stale decision for the watchdog thread (unit-testable).
pub(crate) fn poll_is_stale(last_poll: Instant, now: Instant, window: Duration) -> bool {
    now.duration_since(last_poll) >= window
}

pub struct RelayRunInner {
    worker: Option<worker::Bridge>,
    pub status: String,
    pub events: Vec<Value>,
    pub final_text: String,
    pub exit_code: Option<i64>,
    pub error: Option<String>,
    pub stderr_tail: String,
    pub github_token: Option<String>,
    pub stdin: Option<ChildStdin>,
    pub pid: Option<u32>,
    /// Last desk event poll for this run (the #20 heartbeat).
    pub last_poll: Instant,
}

pub struct RelayRunState {
    pub id: String,
    key_id: String,
    pub run_id: i64,
    pub session_id: String,
    pub cwd: PathBuf,
    pub inner: Mutex<RelayRunInner>,
}

pub struct RelayState {
    pub store: Db,
    /// Relay state root: run dirs live under `<root>/relay-runs/`.
    pub root: PathBuf,
    /// Allowlisted root for the files endpoint.
    pub files_root: PathBuf,
    pub relay_id: String,
    pub runs: Mutex<HashMap<String, Arc<RelayRunState>>>,
}

impl RelayState {
    pub fn new(store: Db, root: PathBuf, relay_id: String) -> Arc<Self> {
        let files_root = root.join("relay-files");
        let _ = std::fs::create_dir_all(&files_root);
        Arc::new(Self {
            store,
            root,
            files_root,
            relay_id,
            runs: Mutex::new(HashMap::new()),
        })
    }
}

/// This host's stable id, minted once into meta and reused.
pub fn relay_id(store: &Db) -> Result<String> {
    if let Some(id) = store.meta("relay_id")?.filter(|s| !s.is_empty()) {
        return Ok(id);
    }
    let id = format!("relay-{}", new_uuid());
    store.set_meta("relay_id", &id)?;
    Ok(id)
}

type ApiResult = std::result::Result<Response, (StatusCode, Json<Value>)>;

fn err(status: StatusCode, message: impl Into<String>) -> (StatusCode, Json<Value>) {
    (status, Json(json!({"ok": false, "error": message.into()})))
}

fn require_relay_key(state: &RelayState, headers: &HeaderMap) -> std::result::Result<auth::RelayKey, (StatusCode, Json<Value>)> {
    let presented = headers
        .get("Authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    auth::verify_relay_key(&state.store, presented)
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "A krino_relay_... key is required"))
}

fn run_dir(state: &RelayState, relay_run_id: &str) -> PathBuf {
    state.root.join("relay-runs").join(relay_run_id)
}

async fn health(State(state): State<Arc<RelayState>>, headers: HeaderMap) -> ApiResult {
    require_relay_key(&state, &headers)?;
    Ok(Json(json!({"ok": true, "version": RELAY_VERSION, "relay_id": state.relay_id, "worker_tools": true})).into_response())
}

async fn create_worktree(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Json(body): Json<RelayWorktreeRequest>,
) -> ApiResult {
    require_relay_key(&state, &headers)?;
    // No clone/fetch in v1: the repo must already exist on this host.
    let path = worktree::ensure(&body.repo, &body.branch)
        .map_err(|e| err(StatusCode::BAD_REQUEST, format!("Worktree failed: {}", e.message)))?;
    Ok(Json(json!({"path": path})).into_response())
}

async fn create_run(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Json(req): Json<RelayRunRequest>,
) -> ApiResult {
    let owner = require_relay_key(&state, &headers)?;
    req.validate().map_err(|e| err(StatusCode::BAD_REQUEST, e.message))?;
    let relay_run_id = format!("rr-{}", new_uuid());
    let dir = run_dir(&state, &relay_run_id);
    let files_dir = dir.join("files");
    std::fs::create_dir_all(&files_dir).map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not create run dir: {e}")))?;
    // Write profile files, hash what was written, and return the
    // hashes so main can record them. Paths are basenames only:
    // a profile file never escapes the run's files dir.
    let mut file_hashes = Vec::new();
    for f in &req.profile_files {
        let name = std::path::Path::new(&f.path)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|n| !n.is_empty() && n != "." && n != "..")
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, format!("Profile file path {} has no usable name", f.path)))?;
        let target = files_dir.join(&name);
        std::fs::write(&target, &f.content)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not write profile file: {e}")))?;
        let written = std::fs::read(&target)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not re-read profile file: {e}")))?;
        let sha = sha256_hex_bytes(&written);
        if sha != f.sha256 {
            return Err(err(StatusCode::INTERNAL_SERVER_ERROR, format!("Profile file {} changed while writing", f.path)));
        }
        file_hashes.push(RelayFileHash { path: f.path.clone(), sha256: sha });
    }

    let run_state = Arc::new(RelayRunState {
        id: relay_run_id.clone(),
        key_id: owner.id,
        run_id: req.run_id,
        session_id: req.session_id.clone(),
        cwd: PathBuf::from(&req.cwd),
        inner: Mutex::new(RelayRunInner {
            worker: None,
            status: "running".into(),
            events: vec![],
            final_text: String::new(),
            exit_code: None,
            error: None,
            stderr_tail: String::new(),
            github_token: req.lease.as_ref().map(|l| l.github_token.clone()),
            stdin: None,
            pid: None,
            last_poll: Instant::now(),
        }),
    });

    // Spawn the child exactly as leased: argv, env, flags, cwd.
    let mut cmd = Command::new(&req.argv[0]);
    if req.argv.len() > 1 {
        cmd.args(&req.argv[1..]);
    }
    // The relay service may itself be launched with credentials in
    // its environment. Those are never child credentials.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("KRINO_") || matches!(name.as_str(), "GH_TOKEN" | "GITHUB_TOKEN") {
            cmd.env_remove(key);
        }
    }
    cmd.current_dir(&req.cwd)
        .env("KRINO_RELAY_FILES", &files_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    if let Some(lease) = &req.lease {
        cmd.env("GH_TOKEN", &lease.github_token).env("GITHUB_TOKEN", &lease.github_token);
    }
    let standalone = req.worker.as_ref().is_some_and(|g| g.opencode_read_only.is_some());
    if standalone {
        let model = req.model.as_deref().unwrap_or_default();
        if req.argv[1..] != ["run", "--standalone", "--model", model] || !model.contains('/')
            || !std::path::Path::new(&req.cwd).is_absolute() || req.lease.is_some() {
            return Err(err(StatusCode::BAD_REQUEST, "Invalid standalone OpenCode run"));
        }
    }
    let mut redact = Vec::new();
    if let Some(grant) = req.worker.clone() {
        let (bridge, bearer) = worker::Bridge::start(&state, &run_state, grant, &mut cmd, &req).await?;
        run_state.inner.lock().unwrap().worker = Some(bridge);
        redact.push(bearer);
    }
    if let Some(lease) = &req.lease {
        redact.push(lease.github_token.clone());
    }
    state.runs.lock().unwrap().insert(relay_run_id.clone(), run_state.clone());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
        #[cfg(target_os = "linux")]
        unsafe {
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            state.runs.lock().unwrap().remove(&relay_run_id);
            return Err(err(
                StatusCode::BAD_REQUEST,
                format!("Could not spawn relay child {}: {e}", req.argv[0]),
            ));
        }
    };
    let pid = child.id();
    // The prompt goes to the child's stdin (first line = the brief
    // for v1 CLIs — the mission line, not the profile header; see
    // RelayRunRequest::prompt — steer appends further lines). stdin
    // stays open for steering until the child exits or is aborted.
    let mut stdin = child.stdin.take();
    if standalone {
        // OpenCode reads its entire prompt to EOF. Never wait for that
        // read before returning the run id needed for MCP polls.
        if let Some(mut pipe) = stdin.take() {
            std::thread::spawn(move || {
                let _ = pipe.write_all(req.prompt.as_bytes());
            });
        }
    } else if let Some(stdin) = stdin.as_mut() {
        let _ = stdin.write_all(req.prompt.as_bytes());
        let _ = stdin.write_all(b"\n");
        let _ = stdin.flush();
    }
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    {
        let mut inner = run_state.inner.lock().unwrap();
        inner.stdin = stdin;
        inner.pid = Some(pid);
    }

    // #20 watchdog: abort the child if the desk stops polling its
    // events (desk restart / connection loss), so no orphan worker
    // survives to duplicate a resumed assignment. Exits on its own
    // once the run leaves `running`.
    {
        let run_for_watchdog = run_state.clone();
        let window = poll_watchdog();
        std::thread::spawn(move || loop {
            std::thread::sleep(Duration::from_millis(250));
            let stale = {
                let inner = run_for_watchdog.inner.lock().unwrap();
                if inner.status != "running" {
                    return;
                }
                poll_is_stale(inner.last_poll, Instant::now(), window)
            };
            if stale {
                abort_child_with(
                    &run_for_watchdog,
                    "aborted: desk connection lost (no event poll within the watchdog window)",
                );
                return;
            }
        });
    }

    let run_for_thread = run_state.clone();
    let scrub = move |mut text: String| {
        for secret in &redact {
            text = text.replace(secret, "[redacted]");
        }
        text
    };
    std::thread::spawn(move || {
        // Drain stderr in its own thread; keep only the tail.
        let stderr_handle = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut e) = stderr {
                let _ = e.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf[buf.len().saturating_sub(4000)..]).to_string()
        });
        if let Some(out) = stdout {
            let reader = BufReader::new(out);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let mut inner = run_for_thread.inner.lock().unwrap();
                if inner.status != "running" {
                    break;
                }
                let delta = scrub(format!("{line}\n"));
                inner.final_text.push_str(&delta);
                inner.events.push(json!({"type": "text", "delta": delta}));
            }
        }
        let status = child.wait();
        let stderr_tail = scrub(stderr_handle.join().unwrap_or_default());
        let (code, failed) = match &status {
            Ok(s) => (s.code().map(i64::from), !s.success()),
            Err(_) => (None, true),
        };
        let mut inner = run_for_thread.inner.lock().unwrap();
        inner.stdin = None;
        inner.pid = None;
        // The GitHub token dies with the run: drop it from memory
        // here, before anything else can read this row.
        inner.github_token = None;
        inner.worker = None;
        inner.stderr_tail = stderr_tail.clone();
        inner.exit_code = code;
        if inner.status == "running" {
            if failed {
                inner.status = "failed".into();
                inner.error = Some(if stderr_tail.trim().is_empty() {
                    format!("Relay child exited with code {}", code.map(|c| c.to_string()).unwrap_or_else(|| "?".into()))
                } else {
                    first_line(&stderr_tail, 300).to_owned()
                });
                let msg = inner.error.clone().unwrap_or_default();
                inner.events.push(json!({"type": "run.error", "message": msg}));
            } else {
                inner.status = "finished".into();
                let final_text = inner.final_text.clone();
                inner.events.push(json!({"type": "run.finished", "final_text": final_text, "exit_code": code}));
            }
        }

    });

    Ok(Json(json!({
        "relay_run_id": relay_run_id,
        "file_hashes": file_hashes,
        "worker_tools": req.worker.is_some(),
        "status": "running",
    }))
    .into_response())
}

fn get_run_state(state: &RelayState, headers: &HeaderMap, id: &str) -> std::result::Result<Arc<RelayRunState>, (StatusCode, Json<Value>)> {
    let owner = require_relay_key(state, headers)?;
    state
        .runs
        .lock()
        .unwrap()
        .get(id)
        .filter(|run| run.key_id == owner.id)
        .cloned()
        .ok_or_else(|| err(StatusCode::NOT_FOUND, format!("No relay run {id}")))
}

async fn get_run(State(state): State<Arc<RelayState>>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    let inner = run.inner.lock().unwrap();
    Ok(Json(json!({
        "relay_run_id": run.id,
        "run_id": run.run_id,
        "status": inner.status,
        "final_text": inner.final_text,
        "exit_code": inner.exit_code,
        "error": inner.error,
        "stderr_tail": inner.stderr_tail,
    }))
    .into_response())
}

async fn get_events(State(state): State<Arc<RelayState>>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    let mut inner = run.inner.lock().unwrap();
    inner.last_poll = Instant::now();
    let mut sse = String::new();
    for ev in &inner.events {
        sse.push_str("data: ");
        sse.push_str(&ev.to_string());
        sse.push_str("\n\n");
    }
    if let Some(bridge) = &inner.worker {
        bridge.append_pending(&mut sse);
    }
    Ok((
        StatusCode::OK,
        [("Content-Type", "text/event-stream"), ("Cache-Control", "no-cache")],
        sse,
    )
        .into_response())
}

async fn steer_run(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    let text = body["text"].as_str().unwrap_or("").to_owned();
    if text.is_empty() || text.len() > 100_000 {
        return Err(err(StatusCode::BAD_REQUEST, "Steer text must be 1..=100000 characters"));
    }
    let mut inner = run.inner.lock().unwrap();
    if inner.status != "running" {
        return Err(err(StatusCode::CONFLICT, format!("Relay run {} is {}", id, inner.status)));
    }
    match inner.stdin.as_mut() {
        Some(stdin) => {
            if stdin.write_all(text.as_bytes()).and_then(|_| stdin.write_all(b"\n")).and_then(|_| stdin.flush()).is_err() {
                return Err(err(StatusCode::BAD_GATEWAY, "Could not write to the relay child's stdin"));
            }
        }
        None => return Err(err(StatusCode::CONFLICT, "Relay child stdin is closed")),
    }
    Ok(Json(json!({"ok": true})).into_response())
}

async fn abort_run(State(state): State<Arc<RelayState>>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    abort_child(&run);
    let status = run.inner.lock().unwrap().status.clone();
    Ok(Json(json!({"ok": true, "status": status})).into_response())
}

fn abort_child(run: &RelayRunState) {
    abort_child_with(run, "aborted");
}

fn abort_child_with(run: &RelayRunState, reason: &str) {
    let pid = {
        let mut inner = run.inner.lock().unwrap();
        if inner.status != "running" {
            return;
        }
        inner.status = "aborted".into();
        inner.stdin = None;
        inner.github_token = None;
        inner.worker = None;
        inner.events.push(json!({"type": "run.error", "message": reason}));
        inner.pid
    };
    if let Some(pid) = pid {
        kill_process_group(pid);
    }
}

fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        // Negative pid = the child's process group (set with
        // process_group(0) at spawn), so the whole tree dies.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// N2: does a named file exist under the run's working directory?
/// Main asks this before auto-reporting a zero-MCP mission done, so
/// a run cannot claim a deliverable it never created (T-3 reported
/// done while relay-hello2.txt did not exist). The path must stay
/// under the run's cwd; directories do not count as the file.
async fn run_file_exists(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    let raw = q.get("path").map(String::as_str).unwrap_or("").trim();
    if raw.is_empty() || raw.len() > 1024 || raw.contains('\0') {
        return Err(err(StatusCode::BAD_REQUEST, "File path must be a non-empty relative path"));
    }
    if std::path::Path::new(raw).is_absolute() || raw.split('/').any(|p| p == ".." || p.is_empty()) {
        return Err(err(StatusCode::BAD_REQUEST, "File path must stay under the run's working directory"));
    }
    let target = run.cwd.join(raw);
    let size = std::fs::metadata(&target).ok().filter(|m| m.is_file()).map(|m| m.len());
    Ok(Json(json!({"exists": size.is_some(), "size": size})).into_response())
}

async fn get_diff(State(state): State<Arc<RelayState>>, headers: HeaderMap, Path(id): Path<String>) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    let cwd = run.cwd.clone();
    let out = helper_command("git")
        .arg("-C")
        .arg(&cwd)
        .args(["diff"])
        .output()
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("git is not available on the relay host: {e}")))?;
    let patch = if out.status.success() {
        String::from_utf8_lossy(&out.stdout).to_string()
    } else {
        String::new()
    };
    Ok(Json(json!({"patch": patch})).into_response())
}

/// Resolve a files-endpoint path under the allowlisted root.
/// Rejects escapes, absolute paths, and NULs.
fn resolve_file_path(root: &std::path::Path, raw: &str) -> std::result::Result<PathBuf, (StatusCode, Json<Value>)> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 1024 || raw.contains('\0') {
        return Err(err(StatusCode::BAD_REQUEST, "File path must be a non-empty relative path"));
    }
    if std::path::Path::new(raw).is_absolute() || raw.split('/').any(|p| p == "..") {
        return Err(err(StatusCode::BAD_REQUEST, "File path must stay under the relay files root"));
    }
    Ok(root.join(raw))
}

async fn read_file(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    require_relay_key(&state, &headers)?;
    let path = q.get("path").map(String::as_str).unwrap_or("");
    let target = resolve_file_path(&state.files_root, path)?;
    let bytes = std::fs::read(&target)
        .map_err(|_| err(StatusCode::NOT_FOUND, format!("No file {path} under the relay files root")))?;
    if bytes.len() > RELAY_MAX_FILE_BYTES {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, format!("File exceeds the {RELAY_MAX_FILE_BYTES}-byte relay cap")));
    }
    let content = String::from_utf8(bytes)
        .map_err(|_| err(StatusCode::BAD_REQUEST, "File is not UTF-8 text"))?;
    Ok(Json(json!({"path": path, "content": content})).into_response())
}

async fn write_file(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Json(body): Json<RelayFileRequest>,
) -> ApiResult {
    require_relay_key(&state, &headers)?;
    let content = body.content.ok_or_else(|| err(StatusCode::BAD_REQUEST, "File write needs content"))?;
    if content.len() > RELAY_MAX_FILE_BYTES {
        return Err(err(StatusCode::PAYLOAD_TOO_LARGE, format!("File exceeds the {RELAY_MAX_FILE_BYTES}-byte relay cap")));
    }
    let target = resolve_file_path(&state.files_root, &body.path)?;
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not create parent dir: {e}")))?;
    }
    std::fs::write(&target, &content)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, format!("Could not write file: {e}")))?;
    Ok(Json(json!({"ok": true, "path": body.path, "size": content.len()})).into_response())
}

pub fn router(state: Arc<RelayState>) -> Router {
    Router::new()
        .route("/relay/v1/health", get(health))
        .route("/relay/v1/worktrees", post(create_worktree))
        .route("/relay/v1/runs", post(create_run))
        .route("/relay/v1/runs/{id}", get(get_run))
        .route("/relay/v1/runs/{id}/events", get(get_events))
        .route("/relay/v1/runs/{id}/worker-reply", post(worker::reply))
        .route("/relay/v1/runs/{id}/steer", post(steer_run))
        .route("/relay/v1/runs/{id}/abort", post(abort_run))
        .route("/relay/v1/runs/{id}/diff", get(get_diff))
        .route("/relay/v1/runs/{id}/exists", get(run_file_exists))
        .route("/relay/v1/files", get(read_file).post(write_file))
        .with_state(state)
}

/// Serve the relay until the process is killed. With `tls` the
/// listener is HTTPS (dual-stack; identity under
/// `<state>/tls`, operator-supplied or generated self-signed — see
/// `crate::tls`); without it, plain TCP exactly as before.
/// Loopback http is for local/test use, and `valid_server_url`
/// refuses plaintext remote on the main side.
pub async fn serve_relay(state: Arc<RelayState>, bind: IpAddr, port: u16, tls: bool) -> Result<()> {
    if tls {
        let identity = crate::tls::load_or_create_identity(&state.root)?;
        let config = crate::tls::server_config(&identity)?;
        let listener = crate::tls::TlsListener::bind(bind, port, config)
            .await
            .map_err(|e| bad(format!("Cannot listen with TLS on {bind}:{port} ({e})")))?;
        let port = listener.local_addr()?.port();
        println!("krino-relay {} listening on https://{bind}:{port} (relay_id {})", RELAY_VERSION, state.relay_id);
        return serve_relay_tls_on(listener, state).await;
    }
    let listener = crate::tls::dual_stack_listener(bind, port)
        .await
        .map_err(|e| bad(format!("Cannot listen on {bind}:{port} ({e})")))?;
    let port = listener.local_addr()?.port();
    println!("krino-relay {} listening on {bind}:{port} (relay_id {})", RELAY_VERSION, state.relay_id);
    serve_relay_on(listener, state).await
}

/// Serve on an already-bound TLS listener (tests bind port 0 first
/// to learn the port).
pub async fn serve_relay_tls_on(listener: crate::tls::TlsListener, state: Arc<RelayState>) -> Result<()> {
    axum::serve(listener, router(state)).await?;
    Ok(())
}

/// Serve on an already-bound listener (tests bind port 0 first to
/// learn the port).
pub async fn serve_relay_on(listener: tokio::net::TcpListener, state: Arc<RelayState>) -> Result<()> {
    axum::serve(listener, router(state)).await?;
    Ok(())
}

#[cfg(test)]
mod watchdog_tests {
    use super::*;

    #[test]
    fn recovery20_watchdog_window_only_shortens_and_stale_decision_is_exact() {
        assert_eq!(parse_poll_watchdog_ms(None), POLL_WATCHDOG_MS);
        assert_eq!(parse_poll_watchdog_ms(Some("8000")), 8_000);
        assert_eq!(parse_poll_watchdog_ms(Some("999999")), POLL_WATCHDOG_MS);
        assert_eq!(parse_poll_watchdog_ms(Some("1")), 1_000);
        assert_eq!(parse_poll_watchdog_ms(Some("junk")), POLL_WATCHDOG_MS);
        let t0 = Instant::now();
        let window = Duration::from_millis(8_000);
        assert!(!poll_is_stale(t0, t0 + Duration::from_millis(7_999), window));
        assert!(poll_is_stale(t0, t0 + window, window));
    }
}
