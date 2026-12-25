//! Main-side relay client: outbound only, mirroring
//! `runner::opencode_server` (same `(on_handle, on_external_id,
//! sink)` callback shape as `run_server_turn`).
//!
//! For an opted-in worker run, the event poll also carries pending
//! MCP calls. Replies return via authenticated POST. No inbound desk
//! listener or transferable desk credential is required.
//!
//! Events: the relay's `GET /relay/v1/runs/{id}/events` returns
//! the run's buffered events as SSE text immediately; this client
//! polls it until a `run.finished` / `run.error` event arrives.
//! That is polling over an SSE-shaped body, not a held-open stream
//! — v1 keeps the SSE shape so a streaming server can drop in
//! later without changing the client.
use super::protocol::*;
use crate::{
    runner::runtime::LiveControl,
    store::{RuntimeRow, Store},
    util::*,
};
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, PartialEq, Eq)]
pub struct RelayEndpoint {
    pub url: String,
    pub auth_header: Option<String>,
    pub default_workdir: Option<String>,
    pub machine_id: Option<String>,
    /// PEM of the relay's self-signed certificate, pinned on the
    /// machine record (`krino machine --tls-cert`). When set, the
    /// relay client trusts exactly this certificate for `https://`
    /// endpoints instead of the public WebPKI roots; when absent, a
    /// remote `https://` relay needs a publicly trusted certificate.
    pub tls_root_pem: Option<String>,
}

impl RelayEndpoint {
    /// Resolve the endpoint for a `relay` runtime: a `machine_id`
    /// resolves through the store (base URL + relay key from the
    /// machine row); a direct `url` in the runtime config is used
    /// for local/test endpoints without a machine row. A direct URL
    /// with a machine_id present is refused as ambiguous.
    pub fn from_runtime(rt: &RuntimeRow, store: Option<&Store>) -> Result<Self> {
        let machine_id = rt.config["machine_id"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let direct_url = rt.config["url"].as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
        let tls_root_pem: Option<String>;
        let (url, secret) = match (&machine_id, &direct_url) {
            (Some(mid), None) => {
                let Some(store) = store else {
                    return Err(bad(format!(
                        "Relay runtime \"{}\" references machine \"{mid}\", which needs the store to resolve",
                        rt.name
                    )));
                };
                let m = store.machine(mid)?;
                let secret = super::machines::resolve_machine_secret(&m)?;
                tls_root_pem = if m.tls_cert_pem.trim().is_empty() {
                    None
                } else {
                    Some(m.tls_cert_pem.clone())
                };
                (m.base_url.trim_end_matches('/').to_owned(), secret)
            }
            (None, Some(url)) => {
                let secret = resolve_config_secret(rt)?;
                tls_root_pem = rt.config["tls_cert_pem"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                (url.trim_end_matches('/').to_owned(), secret)
            }
            (Some(_), Some(_)) => {
                return Err(bad(format!(
                    "Relay runtime \"{}\" sets both machine_id and url; use one",
                    rt.name
                )));
            }
            (None, None) => {
                return Err(bad(format!(
                    "Relay runtime \"{}\" needs a machine_id or a direct url",
                    rt.name
                )));
            }
        };
        if !secret.starts_with("krino_relay_") {
            return Err(bad("Only a krino_relay_ key can authenticate a relay"));
        }
        if !validate_relay_url(&url) {
            return Err(bad(format!(
                "Relay runtime \"{}\" has no valid relay URL (loopback http or remote https only)",
                rt.name
            )));
        }
        let default_workdir = rt.config["default_workdir"]
            .as_str()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Ok(Self {
            url,
            auth_header: Some(format!("Bearer {secret}")),
            default_workdir,
            machine_id,
            tls_root_pem,
        })
    }

    /// Test/local endpoint from explicit parts (no machine row).
    pub fn from_parts(url: &str, secret: &str) -> Result<Self> {
        let url = url.trim_end_matches('/').to_owned();
        if !secret.starts_with("krino_relay_") {
            return Err(bad("Only a krino_relay_ key can authenticate a relay"));
        }
        if !validate_relay_url(&url) {
            return Err(bad("Relay URL must be loopback http or remote https"));
        }
        Ok(Self {
            url,
            auth_header: Some(format!("Bearer {secret}")),
            default_workdir: None,
            machine_id: None,
            tls_root_pem: None,
        })
    }

    /// Pin the relay's self-signed certificate (PEM) for `https://`
    /// endpoints. Without a pin, a remote relay needs a publicly
    /// trusted certificate.
    pub fn with_tls_root_pem(mut self, pem: String) -> Self {
        self.tls_root_pem = Some(pem);
        self
    }
}

fn resolve_config_secret(rt: &RuntimeRow) -> Result<String> {
    if let Some(env_name) = rt.config["secret_env"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(val) = std::env::var_os(env_name)
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
        {
            return Ok(val);
        }
        if rt.config["secret"].as_str().is_none_or(str::is_empty) {
            return Err(bad(format!("Environment variable {env_name} is not set for runtime \"{}\"", rt.name)));
        }
    }
    rt.config["secret"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| bad(format!("No relay key configured for runtime \"{}\"", rt.name)))
}

/// ureq agent for one relay endpoint. With a pinned relay
/// certificate, the agent trusts exactly that certificate for
/// `https://` (a self-signed relay cert); without one, the public
/// WebPKI roots apply, so a remote relay needs a publicly trusted
/// certificate. A bad pin is a caller error, never a silent
/// trust-everything fallback.
fn agent_for(timeout: Option<Duration>, tls_root_pem: Option<&str>) -> Result<ureq::Agent> {
    let mut builder = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(timeout);
    if let Some(pem) = tls_root_pem.filter(|s| !s.trim().is_empty()) {
        let cert = ureq::tls::Certificate::from_pem(pem.as_bytes())
            .map_err(|e| bad(format!("Pinned relay certificate is not valid PEM: {e}")))?;
        builder = builder.tls_config(
            ureq::tls::TlsConfig::builder()
                .root_certs(ureq::tls::RootCerts::new_with_certs(&[cert]))
                .build(),
        );
    }
    Ok(builder.build().into())
}

fn build_url(endpoint: &RelayEndpoint, path: &str) -> String {
    format!("{}{RELAY_API_PREFIX}{path}", endpoint.url.trim_end_matches('/'))
}

fn post_json(endpoint: &RelayEndpoint, path: &str, body: &Value) -> Result<Value> {
    post_json_timeout(endpoint, path, body, Duration::from_secs(60))
}

fn post_json_timeout(
    endpoint: &RelayEndpoint,
    path: &str,
    body: &Value,
    timeout: Duration,
) -> Result<Value> {
    let agent = agent_for(Some(timeout), endpoint.tls_root_pem.as_deref())?;
    let url = build_url(endpoint, path);
    let mut req = agent.post(&url);
    if let Some(h) = &endpoint.auth_header {
        req = req.header("Authorization", h);
    }
    let mut resp = req
        .send_json(body)
        .map_err(|e| bad(format!("Relay POST {path} failed: {e}")))?;
    let status = resp.status().as_u16();
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| bad(format!("Reading relay POST {path} response failed: {e}")))?;
    if !(200..300).contains(&status) {
        return Err(bad(format!("Relay POST {path} returned HTTP {status}: {}", first_line(&text, 300))));
    }
    if text.trim().is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str::<Value>(&text).map_err(|_| bad(format!("Relay POST {path} returned invalid JSON")))
}

fn get_json(endpoint: &RelayEndpoint, path: &str) -> Result<Value> {
    let agent = agent_for(Some(Duration::from_secs(30)), endpoint.tls_root_pem.as_deref())?;
    let url = build_url(endpoint, path);
    let mut req = agent.get(&url);
    if let Some(h) = &endpoint.auth_header {
        req = req.header("Authorization", h);
    }
    let mut resp = req
        .call()
        .map_err(|e| bad(format!("Relay GET {path} failed: {e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(bad(format!("Relay GET {path} returned HTTP {status}")));
    }
    resp.body_mut()
        .with_config()
        .limit(10 * 1024 * 1024)
        .read_json()
        .map_err(|_| bad(format!("Relay GET {path} returned invalid JSON")))
}

fn get_text(endpoint: &RelayEndpoint, path: &str) -> Result<String> {
    let agent = agent_for(Some(Duration::from_secs(30)), endpoint.tls_root_pem.as_deref())?;
    let url = build_url(endpoint, path);
    let mut req = agent.get(&url);
    if let Some(h) = &endpoint.auth_header {
        req = req.header("Authorization", h);
    }
    let mut resp = req
        .header("Accept", "text/event-stream")
        .call()
        .map_err(|e| bad(format!("Relay GET {path} failed: {e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(bad(format!("Relay GET {path} returned HTTP {status}")));
    }
    resp.body_mut()
        .with_config()
        .limit(10 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| bad(format!("Reading relay GET {path} response failed: {e}")))
}

/// Probe a relay's health endpoint. Returns the health JSON
/// (`{ok, version, relay_id}`).
pub fn probe_relay(endpoint: &RelayEndpoint) -> Result<Value> {
    let health = get_json(endpoint, "/health")?;
    let ok = health["ok"].as_bool().unwrap_or(false);
    let version = health["version"].as_str().unwrap_or("unknown").to_owned();
    let relay_id = health["relay_id"].as_str().unwrap_or("").to_owned();
    Ok(json!({
        "ok": ok,
        "connected": true,
        "ready": ok,
        "worker_tools": health["worker_tools"] == true,
        "version": version,
        "relay_id": relay_id,
        "note": if ok { format!("Connected to relay {relay_id} ({version}).") } else { "Relay answered but reported unhealthy.".into() },
    }))
}

/// Probe a machine: fetch health with its relay key, pin the
/// fingerprint on first success, refuse on mismatch. Returns the
/// probe JSON, or an error when the host behind the URL changed.
pub fn probe_machine(store: &Store, machine_id: &str) -> Result<Value> {
    let m = store.machine(machine_id)?;
    let secret = super::machines::resolve_machine_secret(&m)?;
    let endpoint = RelayEndpoint::from_parts(&m.base_url, &secret)?.with_tls_root_pem(m.tls_cert_pem);
    let probe = probe_relay(&endpoint)?;
    let fingerprint = sha256_hex(&format!(
        "{}|{}|{}",
        endpoint.url,
        probe["relay_id"].as_str().unwrap_or(""),
        probe["version"].as_str().unwrap_or("")
    ));
    if !store.pin_machine_fingerprint(machine_id, &fingerprint)? {
        return Err(bad(format!(
            "Machine \"{}\" fingerprint mismatch: the host behind {} changed; re-pair the machine before launching",
            m.name, m.base_url
        )));
    }
    Ok(probe)
}

/// Dispatch one run to the relay: POST /relay/v1/runs.
/// The relay verifies every profile file's sha256 and returns the
/// hashes of what it wrote, for main to record.
pub fn dispatch_run(endpoint: &RelayEndpoint, req: &RelayRunRequest) -> Result<RelayRunResponse> {
    req.validate()?;
    let body = serde_json::to_value(req)?;
    let v = post_json(endpoint, "/runs", &body)?;
    let relay_run_id = v["relay_run_id"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
        .ok_or_else(|| bad("Relay POST /runs returned no valid relay_run_id"))?
        .to_owned();
    if req.worker.is_some() && v["worker_tools"] != true {
        let _ = abort_run(endpoint, &relay_run_id);
        return Err(bad("Relay did not activate worker tools. Update krino-relay before retrying."));
    }
    let file_hashes = serde_json::from_value::<Vec<RelayFileHash>>(v["file_hashes"].clone())
        .unwrap_or_default();
    Ok(RelayRunResponse {
        relay_run_id,
        file_hashes,
        status: v["status"].as_str().unwrap_or("running").to_owned(),
    })
}

/// Prepare a worktree on the relay host (`POST /worktrees`):
/// the relay creates (or reuses) the worktree for `branch` in the
/// repo at `repo` *on the relay host* and returns its path there.
/// Main must never prepare a relay run's worktree locally — the
/// local checkout may not even be the same repository.
pub fn create_worktree(endpoint: &RelayEndpoint, repo: &str, branch: &str) -> Result<String> {
    let req = RelayWorktreeRequest { repo: repo.to_owned(), branch: branch.to_owned() };
    let body = serde_json::to_value(req)?;
    let v = post_json(endpoint, "/worktrees", &body)?;
    v["path"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .ok_or_else(|| bad("Relay POST /worktrees returned no path"))
}

/// Abort a dispatched relay run: POST /runs/{id}/abort. The relay
/// kills the child's whole process group, so no orphan keeps running
/// after main abandons the run. Callers use this best-effort on every
/// abandon path after a successful dispatch.
pub fn abort_run(endpoint: &RelayEndpoint, relay_run_id: &str) -> Result<()> {
    // Best-effort and short (#20): abort is attempted precisely when
    // the connection may be dead, and the caller finishes the run
    // (surfacing the recovery card) only after this returns. A 60s
    // hang here would delay that decision past usefulness; the
    // relay poll watchdog clears the orphan regardless.
    post_json_timeout(
        endpoint,
        &format!("/runs/{relay_run_id}/abort"),
        &json!({}),
        Duration::from_secs(5),
    )?;
    Ok(())
}

/// Fetch the run's git diff from the relay (`GET /runs/{id}/diff`).
pub fn fetch_run_diff(endpoint: &RelayEndpoint, relay_run_id: &str) -> Option<String> {
    let v = get_json(endpoint, &format!("/runs/{relay_run_id}/diff")).ok()?;
    let patch = v["patch"].as_str().unwrap_or("");
    (!patch.trim().is_empty()).then(|| patch.to_owned())
}

/// Check a file exists under a relay run's working directory
/// (`GET /runs/{id}/exists`). Used before auto-reporting a zero-MCP
/// mission done: a claimed deliverable that is not there must not
/// complete the mission (N2).
pub fn relay_file_exists(endpoint: &RelayEndpoint, relay_run_id: &str, path: &str) -> Result<bool> {
    let v = get_json(endpoint, &format!("/runs/{relay_run_id}/exists?path={}", url_encode(path)))?;
    Ok(v["exists"].as_bool().unwrap_or(false))
}

/// Fetch the run's status (`GET /runs/{id}`).
pub fn fetch_run_status(endpoint: &RelayEndpoint, relay_run_id: &str) -> Result<Value> {
    get_json(endpoint, &format!("/runs/{relay_run_id}"))
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

pub struct RelayControl {
    endpoint: RelayEndpoint,
    relay_run_id: Arc<Mutex<Option<String>>>,
    aborted: Arc<AtomicBool>,
}

impl LiveControl for RelayControl {
    fn steer(&self, text: &str) -> Result<bool> {
        let Some(id) = self.relay_run_id.lock().unwrap().clone() else {
            return Ok(false);
        };
        post_json(&self.endpoint, &format!("/runs/{id}/steer"), &json!({"text": text}))?;
        Ok(true)
    }

    fn abort(&self) -> Result<()> {
        self.aborted.store(true, Ordering::Release);
        if let Some(id) = self.relay_run_id.lock().unwrap().clone() {
            post_json(&self.endpoint, &format!("/runs/{id}/abort"), &json!({}))?;
        }
        Ok(())
    }
}

pub struct WorkerTurn<'a> {
    pub grant: &'a WorkerGrant,
    pub invoke: &'a dyn Fn(Value) -> Result<Value>,
}

pub struct RelayTurnRequest<'a> {
    pub worker: Option<WorkerTurn<'a>>,
    pub endpoint: &'a RelayEndpoint,
    pub krino_session: &'a str,
    pub run_id: i64,
    pub relay_run_id: &'a str,
    pub directory: Option<&'a str>,
}

#[allow(dead_code)]
pub struct RelayTurnOutcome {
    pub relay_run_id: String,
    pub final_text: String,
    pub diff_patch: Option<String>,
    pub exit_code: Option<i64>,
    pub aborted: bool,
    /// Terminal relay/run error that ended the turn, if any.
    pub error: Option<String>,
}

fn parse_sse_events(text: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut data_buf = String::new();
    for line in text.lines() {
        if line.is_empty() {
            if !data_buf.is_empty() {
                if let Ok(v) = serde_json::from_str::<Value>(&data_buf) {
                    out.push(v);
                }
                data_buf.clear();
            }
            continue;
        }
        if let Some(d) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(d.trim());
        }
    }
    if !data_buf.is_empty() {
        if let Ok(v) = serde_json::from_str::<Value>(&data_buf) {
            out.push(v);
        }
    }
    out
}

/// Stream one already-dispatched relay run to completion, mirroring
/// `run_server_turn`'s callback shape. Polls the relay's SSE
/// events endpoint until `run.finished` / `run.error` arrives.
pub fn run_relay_turn(
    req: RelayTurnRequest<'_>,
    on_handle: impl FnOnce(Arc<RelayControl>),
    on_external_id: impl Fn(&str),
    mut sink: impl FnMut(Vec<Value>, Option<String>),
) -> Result<RelayTurnOutcome> {
    let relay_run_id = req.relay_run_id.to_owned();
    let aborted = Arc::new(AtomicBool::new(false));
    let control = Arc::new(RelayControl {
        endpoint: req.endpoint.clone(),
        relay_run_id: Arc::new(Mutex::new(Some(relay_run_id.clone()))),
        aborted: aborted.clone(),
    });
    on_handle(control);
    on_external_id(&relay_run_id);

    sink(
        vec![json!({
            "type": "RUN_STARTED",
            "threadId": req.krino_session,
            "runId": req.run_id.to_string(),
            "resumed": false,
            "cwd": req.directory.unwrap_or(""),
        })],
        Some("Connected to relay".into()),
    );

    let msg_id = new_uuid();
    let mut text_started = false;
    let mut final_text = String::new();
    let mut run_error: Option<String> = None;
    let mut exit_code: Option<i64> = None;
    let mut finished = false;
    let mut last_call = 0;
    let mut seen_events = 0;

    while !finished {
        if req.worker.as_ref().is_some_and(|w| now_ms() >= w.grant.expires_at) {
            return Err(bad("The relay worker lease expired. Resume the mission to request a new lease."));
        }
        if aborted.load(Ordering::Acquire) {
            break;
        }
        let sse = match get_text(req.endpoint, &format!("/runs/{relay_run_id}/events")) {
            Ok(t) => t,
            Err(e) => {
                // A transient read failure is not a run failure: the
                // relay keeps the run; poll again briefly, then give
                // up with the error.
                std::thread::sleep(Duration::from_millis(250));
                match get_text(req.endpoint, &format!("/runs/{relay_run_id}/events")) {
                    Ok(t) => t,
                    Err(_) => return Err(e),
                }
            }
        };
        // Worker calls are transient. Text and terminal events are the
        // full buffered history, so skip only previously seen history.
        let mut history = 0;
        for ev in parse_sse_events(&sse) {
            if finished || aborted.load(Ordering::Acquire) { break; }
            if ev["type"] == "worker.call" {
                let worker = req.worker.as_ref().ok_or_else(|| bad("No worker bridge was authorized for this run"))?;
                let grant: WorkerGrant = serde_json::from_value(ev["grant"].clone())?;
                if &grant != worker.grant || grant.run_id != req.run_id || grant.session_id != req.krino_session
                    || grant.expires_at <= now_ms() {
                    return Err(bad("Mismatched or expired relay worker lease"));
                }
                let seq = ev["seq"].as_u64().filter(|s| *s > 0).ok_or_else(|| bad("Invalid worker request number"))?;
                if seq <= last_call { continue; }
                last_call = seq;
                // Never replay a mutation after an uncertain reply.
                let response = (worker.invoke)(ev["request"].clone())?;
                post_json(req.endpoint, &format!("/runs/{relay_run_id}/worker-reply"),
                    &json!({"grant": grant, "seq":seq, "response": response}))?;
                continue;
            }
            history += 1;
            if history <= seen_events { continue; }
            seen_events = history;
            match ev["type"].as_str().unwrap_or("") {
                "text" => {
                    let delta = ev["delta"].as_str().unwrap_or("");
                    if delta.is_empty() {
                        continue;
                    }
                    if !text_started {
                        text_started = true;
                        sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"})], None);
                    }
                    final_text.push_str(delta);
                    sink(
                        vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(delta, 20_000)})],
                        Some(first_line(delta, 200)),
                    );
                }
                "run.finished" => {
                    finished = true;
                    exit_code = ev["exit_code"].as_i64();
                    let text = ev["final_text"].as_str().unwrap_or("");
                    if !text_started && !text.trim().is_empty() {
                        sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"}),
                            json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(text, 20_000)}),
                            json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], Some(first_line(text, 200)));
                    }
                    if final_text.trim().is_empty() {
                        final_text = text.to_owned();
                    }
                }
                "run.error" => {
                    finished = true;
                    run_error = Some(
                        ev["message"].as_str().unwrap_or("Relay reported a run error").to_owned(),
                    );
                }
                _ => {}
            }
        }
        if !finished {
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    if text_started {
        sink(vec![json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], None);
    }

    let was_aborted = aborted.load(Ordering::Acquire);
    let diff_patch = if run_error.is_none() && !was_aborted {
        fetch_run_diff(req.endpoint, &relay_run_id)
    } else {
        None
    };

    if let Some(err) = run_error {
        sink(vec![json!({"type": "RUN_ERROR", "message": err})], Some("Failed".into()));
        return Ok(RelayTurnOutcome {
            relay_run_id,
            final_text,
            diff_patch,
            exit_code: Some(1),
            aborted: was_aborted,
            error: Some(err),
        });
    }

    sink(
        vec![json!({"type": "RUN_FINISHED", "threadId": req.krino_session, "runId": req.run_id.to_string(), "result": {"exitCode": exit_code.unwrap_or(0)}})],
        Some("Finished".into()),
    );
    Ok(RelayTurnOutcome {
        relay_run_id,
        final_text,
        diff_patch,
        exit_code: Some(exit_code.unwrap_or(0)),
        aborted: was_aborted,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
    };

    /// Minimal mock relay: answers health, runs, events, diff.
    /// Returns (port, handle). Each accepted connection is answered
    /// once, in request order.
    fn mock_relay() -> (u16, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            // Exactly the requests this test makes: health, dispatch,
            // events, diff. (A wider loop would block on accept and
            // hang the test's join.)
            for _ in 0..4 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut content_len: usize = 0;
                let mut auth = String::new();
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = hline.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                        if k.trim().eq_ignore_ascii_case("authorization") {
                            auth = v.trim().to_owned();
                        }
                    }
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                // Every relay request must carry the relay key.
                assert_eq!(auth, "Bearer krino_relay_mock-secret", "relay request without relay key: {first}");
                if first.starts_with("GET /relay/v1/health") {
                    let b = r#"{"ok":true,"version":"0.7.0","relay_id":"relay-test-1"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                } else if first.starts_with("POST /relay/v1/runs ") {
                    // The dispatch must not carry a GitHub token in env.
                    let body_str = String::from_utf8_lossy(&body);
                    assert!(!body_str.contains("ghp_"), "dispatch body leaked a token outside the lease: {body_str}");
                    let b = r#"{"relay_run_id":"rr-1","file_hashes":[{"path":"instructions.md","sha256":"abc"}],"status":"running"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                } else if first.starts_with("GET /relay/v1/runs/rr-1/events") {
                    let sse = "data: {\"type\":\"text\",\"delta\":\"Fixed bug cleanly.\"}\n\ndata: {\"type\":\"run.finished\",\"final_text\":\"Fixed bug cleanly.\",\"exit_code\":0}\n\n";
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}", sse.len());
                } else if first.contains("/diff") {
                    let b = r#"{"patch":"--- a/main.rs\n+++ b/main.rs\n+fixed\n"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                } else if first.starts_with("GET /relay/v1/runs/rr-1") {
                    let b = r#"{"relay_run_id":"rr-1","status":"finished","final_text":"Fixed bug cleanly.","exit_code":0}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{b}", b.len());
                }
                let _ = stream.flush();
            }
        });
        (port, handle)
    }

    #[test]
    fn relay_endpoint_rejects_plaintext_remote_and_operator_keys() {
        let rt = RuntimeRow {
            id: "relay-1".into(),
            name: "Relay".into(),
            driver: "relay".into(),
            config: json!({"url": "http://relay.example.com:7879", "secret": "krino_relay_x"}),
            tiers: Default::default(),
            models: vec![],
            status: json!({}),
            builtin: false,
            created_at: 0,
            updated_at: 0,
        };
        assert!(RelayEndpoint::from_runtime(&rt, None).is_err());
        let rt2 = RuntimeRow { config: json!({"url": "http://127.0.0.1:7879", "secret": "krino_mcp_x"}), ..rt.clone() };
        assert!(RelayEndpoint::from_runtime(&rt2, None).is_err());
    }

    #[test]
    fn relay_client_dispatches_and_streams_a_turn() {
        let (port, handle) = mock_relay();
        let ep = RelayEndpoint::from_parts(&format!("http://127.0.0.1:{port}"), "krino_relay_mock-secret").unwrap();
        let probe = probe_relay(&ep).unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["relay_id"], "relay-test-1");

        let file = RelayProfileFile::new("instructions.md", "Be good.").unwrap();
        let req = RelayRunRequest {
            run_id: 9,
            session_id: "s-relay".into(),
            cwd: "/srv/repo".into(),
            argv: vec!["fake-cli".into()],
            env: vec![],
            profile_files: vec![file],
            prompt: "Fix main.rs".into(),
            model: None,
            flags: vec![],
            allowed_dirs: vec![],
            lease: None,
            worker: None,
        };
        let dispatched = dispatch_run(&ep, &req).unwrap();
        assert_eq!(dispatched.relay_run_id, "rr-1");
        assert_eq!(dispatched.file_hashes.len(), 1);

        let mut events = Vec::new();
        let outcome = run_relay_turn(
            RelayTurnRequest {
                worker: None,
                endpoint: &ep,
                krino_session: "s-relay",
                run_id: 9,
                relay_run_id: &dispatched.relay_run_id,
                directory: Some("/srv/repo"),
            },
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        let _ = handle.join();
        assert_eq!(outcome.final_text, "Fixed bug cleanly.");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.diff_patch.as_deref().unwrap_or("").contains("+fixed"));
        assert!(events.iter().any(|e| e["type"] == "TEXT_MESSAGE_CONTENT"));
        assert!(events.iter().any(|e| e["type"] == "RUN_FINISHED"));
    }

    #[test]
    fn create_worktree_prepares_on_the_relay_host() {
        // A real relay server in-process: the worktree is created
        // under the relay-side repo, and a missing key is refused.
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_root = relay_dir.path().join("relay-state");
        let relay_store = Store::open(&relay_root).unwrap();
        let (relay_key, _) =
            crate::auth::generate_relay_key(&relay_store, "main-test").unwrap();
        let relay_state = crate::relay::server::RelayState::new(
            relay_store.clone(),
            relay_root.clone(),
            crate::relay::server::relay_id(&relay_store).unwrap(),
        );
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = rt.spawn(crate::relay::server::serve_relay_on(
            listener,
            relay_state,
        ));
        let repo = relay_dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            assert!(crate::util::helper_command("git")
                .arg("-C")
                .arg(&repo)
                .args(args)
                .status()
                .unwrap()
                .success());
        };
        run_git(&["init", "-q"]);
        std::fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&[
            "-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "init",
        ]);
        let ep = RelayEndpoint::from_parts(&format!("http://127.0.0.1:{port}"), &relay_key)
            .unwrap();
        let path = create_worktree(&ep, &repo.to_string_lossy(), "krino/t1-test").unwrap();
        assert!(
            std::path::Path::new(&path).join("main.rs").is_file(),
            "relay worktree must hold the repo files: {path}"
        );
        assert!(
            std::path::Path::new(&path)
                .starts_with(repo.parent().unwrap().join("repo.worktrees")),
            "relay worktree must live in the repo's worktrees dir: {path}"
        );
        // A second call reuses the same worktree (idempotent).
        let again = create_worktree(&ep, &repo.to_string_lossy(), "krino/t1-test").unwrap();
        assert_eq!(path, again);
        // Without the relay key the endpoint refuses.
        let bad = RelayEndpoint::from_parts(
            &format!("http://127.0.0.1:{port}"),
            "krino_relay_wrong",
        )
        .unwrap();
        assert!(create_worktree(&bad, &repo.to_string_lossy(), "krino/t1-test").is_err());
        server.abort();
    }

    #[test]
    fn tls_relay_probe_needs_the_pinned_certificate() {
        // A real relay server on TLS (self-signed identity, as
        // `krino-relay serve --tls` mints): the client connects only
        // with the pinned certificate, and refuses the same relay
        // without the pin — no trust-everything fallback.
        use std::net::IpAddr;
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_root = relay_dir.path().join("relay-state");
        let relay_store = Store::open(&relay_root).unwrap();
        let (relay_key, _) =
            crate::auth::generate_relay_key(&relay_store, "main-test").unwrap();
        let relay_state = crate::relay::server::RelayState::new(
            relay_store.clone(),
            relay_root.clone(),
            crate::relay::server::relay_id(&relay_store).unwrap(),
        );
        let identity = crate::tls::load_or_create_identity(&relay_root).unwrap();
        let cert_pem = identity.cert_pem.clone();
        let config = crate::tls::server_config(&identity).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        let listener = rt
            .block_on(crate::tls::TlsListener::bind(
                IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
                0,
                config,
            ))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = rt.spawn(crate::relay::server::serve_relay_tls_on(
            listener,
            relay_state,
        ));
        let url = format!("https://127.0.0.1:{port}");
        let pinned = RelayEndpoint::from_parts(&url, &relay_key)
            .unwrap()
            .with_tls_root_pem(cert_pem);
        let probe = probe_relay(&pinned).unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["connected"], true);
        // Same relay, same key, no pin: the self-signed certificate
        // must not be trusted.
        let unpinned = RelayEndpoint::from_parts(&url, &relay_key).unwrap();
        assert!(
            probe_relay(&unpinned).is_err(),
            "an unpinned client must refuse a self-signed relay"
        );
        server.abort();
    }
}
