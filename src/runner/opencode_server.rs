//! Bring-Your-Own OpenCode Server client (`opencode-server`).
//!
//! Krino never owns or spawns the user's `opencode serve` process. Instead it connects strictly
//! outbound over loopback `http://` or remote `https://`:
//! - Streams live SSE events from `GET /event` into Krino's AG-UI timeline
//! - Starts / resumes sessions (`POST /session`, `POST /session/{id}/prompt_async`)
//! - Supports live steering (`POST /session/{id}/prompt_async`) and abort (`POST /session/{id}/abort`)
//! - Pulls session git diffs (`GET /session/{id}/diff`) and declared deliverable files outbound
//!   into Krino's Artifact Store — working with ZERO inbound ports and ZERO MCP callback required!
use super::runtime::LiveControl;
#[cfg(test)]
use super::harness::ServerHarness;
use crate::{store::{RuntimeModel, RuntimeRow}, util::*};
use base64::Engine;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct OpenCodeEndpoint {
    pub url: String,
    pub auth_header: Option<String>,
    pub default_workdir: Option<String>,
}

impl OpenCodeEndpoint {
    pub fn from_runtime(rt: &RuntimeRow) -> Result<Self> {
        let url = rt.config["url"]
            .as_str()
            .map(|s| s.trim_end_matches('/').to_owned())
            .filter(|u| crate::store::valid_server_url(u))
            .ok_or_else(|| bad(format!("Runtime \"{}\" has no valid server URL", rt.name)))?;
        let auth_kind = rt.config["auth_kind"].as_str().unwrap_or("none");
        let auth_header = match auth_kind {
            "none" | "" => None,
            "basic" => {
                let secret = resolve_runtime_secret(rt)?;
                let user = rt.config["username"].as_str().unwrap_or("opencode");
                let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{secret}"));
                Some(format!("Basic {encoded}"))
            }
            "bearer" => {
                let secret = resolve_runtime_secret(rt)?;
                Some(format!("Bearer {secret}"))
            }
            other => return Err(bad(format!("Unsupported auth kind {other}"))),
        };
        let default_workdir = rt.config["default_workdir"]
            .as_str()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Ok(Self { url, auth_header, default_workdir })
    }

    #[cfg(test)]
    pub fn from_server_harness(server: &ServerHarness) -> Result<Self> {
        server.validate()?;
        let auth_header = if server.secret_env().is_some() {
            let password = crate::compat::env_var("OPENCODE_PASSWORD")
                .and_then(|s| s.into_string().ok())
                .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
                .ok_or_else(|| bad("KRINO_OPENCODE_PASSWORD is not set or invalid"))?;
            let user = server.username().unwrap_or("opencode");
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            Some(format!("Basic {encoded}"))
        } else {
            None
        };
        Ok(Self {
            url: server.url().trim_end_matches('/').to_owned(),
            auth_header,
            default_workdir: server.default_workdir().map(str::to_owned),
        })
    }
}

fn resolve_runtime_secret(rt: &RuntimeRow) -> Result<String> {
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
        .ok_or_else(|| bad(format!("No password/token configured for runtime \"{}\"", rt.name)))
}

pub struct OpenCodeServerControl {
    endpoint: OpenCodeEndpoint,
    directory: Option<String>,
    external_session_id: Arc<Mutex<Option<String>>>,
    model: Option<String>,
    aborted: Arc<AtomicBool>,
}

impl LiveControl for OpenCodeServerControl {
    fn steer(&self, text: &str) -> Result<bool> {
        let Some(ext_id) = self.external_session_id.lock().unwrap().clone() else {
            return Ok(false);
        };
        send_prompt_async(&self.endpoint, &ext_id, self.directory.as_deref(), text, None, self.model.as_deref())?;
        Ok(true)
    }

    fn abort(&self) {
        self.aborted.store(true, Ordering::Release);
        if let Some(ext_id) = self.external_session_id.lock().unwrap().clone() {
            let _ = post_json(&self.endpoint, &format!("/session/{ext_id}/abort"), self.directory.as_deref(), &json!({}));
        }
    }
}

pub struct ServerTurnRequest<'a> {
    pub endpoint: &'a OpenCodeEndpoint,
    pub krino_session: &'a str,
    pub run_id: i64,
    pub title: &'a str,
    pub directory: Option<&'a str>,
    pub system: Option<&'a str>,
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub existing_external_id: Option<&'a str>,
}

#[allow(dead_code)]
pub struct ServerTurnOutcome {
    pub external_session_id: String,
    pub final_text: String,
    pub diff_patch: Option<String>,
    pub exit_code: Option<i64>,
    pub aborted: bool,
    /// Terminal provider/stream error that ended the turn, if any.
    pub error: Option<String>,
}

fn agent_for(timeout: Option<Duration>) -> ureq::Agent {
    ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .timeout_global(timeout)
        .build()
        .into()
}

fn build_url(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>) -> String {
    let base = endpoint.url.trim_end_matches('/');
    match directory.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => {
            let sep = if path.contains('?') { '&' } else { '?' };
            format!("{base}{path}{sep}directory={}", url_encode(dir))
        }
        None => format!("{base}{path}"),
    }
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

fn post_json(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>, body: &Value) -> Result<Option<Value>> {
    let agent = agent_for(Some(Duration::from_secs(60)));
    let url = build_url(endpoint, path, directory);
    let mut req = agent.post(&url);
    if let Some(auth) = &endpoint.auth_header {
        req = req.header("Authorization", auth);
    }
    if let Some(dir) = directory.map(str::trim).filter(|d| !d.is_empty()) {
        req = req.header("x-opencode-directory", dir);
    }
    let mut resp = req
        .send_json(body)
        .map_err(|e| bad(format!("OpenCode server POST {path} failed: {e}")))?;
    let status = resp.status().as_u16();
    if status == 204 {
        return Ok(None);
    }
    if !(200..300).contains(&status) {
        return Err(bad(format!("OpenCode server POST {path} returned HTTP {status}")));
    }
    let text = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| bad(format!("Reading OpenCode server POST {path} response failed: {e}")))?;
    if text.trim().is_empty() {
        return Ok(None);
    }
    serde_json::from_str::<Value>(&text)
        .map(Some)
        .map_err(|_| bad(format!("OpenCode server POST {path} returned invalid JSON")))
}

fn get_json(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>) -> Result<Value> {
    let agent = agent_for(Some(Duration::from_secs(30)));
    let url = build_url(endpoint, path, directory);
    let mut req = agent.get(&url);
    if let Some(auth) = &endpoint.auth_header {
        req = req.header("Authorization", auth);
    }
    if let Some(dir) = directory.map(str::trim).filter(|d| !d.is_empty()) {
        req = req.header("x-opencode-directory", dir);
    }
    let mut resp = req
        .call()
        .map_err(|e| bad(format!("OpenCode server GET {path} failed: {e}")))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(bad(format!("OpenCode server GET {path} returned HTTP {status}")));
    }
    resp.body_mut()
        .with_config()
        .limit(10 * 1024 * 1024)
        .read_json()
        .map_err(|_| bad(format!("OpenCode server GET {path} returned invalid JSON")))
}

/// Probe `/global/health` and fetch the live model catalog from `/config/providers`.
pub fn probe_and_discover(endpoint: &OpenCodeEndpoint) -> Result<(Value, Vec<RuntimeModel>)> {
    let health = get_json(endpoint, "/global/health", None)?;
    let healthy = health["healthy"].as_bool().unwrap_or(false);
    let version = health["version"].as_str().unwrap_or("unknown").to_owned();
    let mut models = Vec::new();
    if let Ok(cfg) = get_json(endpoint, "/config/providers", endpoint.default_workdir.as_deref()) {
        if let Some(providers) = cfg["providers"].as_array() {
            for p in providers {
                let pid = p["id"].as_str().unwrap_or("").trim();
                if pid.is_empty() {
                    continue;
                }
                if let Some(map) = p["models"].as_object() {
                    for (mid, def) in map {
                        let full_id = format!("{pid}/{mid}");
                        let display = def["name"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(mid)
                            .to_owned();
                        let free = mid.to_ascii_lowercase().contains("free")
                            || display.to_ascii_lowercase().contains("free")
                            || (def["cost"]["input"].as_f64() == Some(0.0) && def["cost"]["output"].as_f64() == Some(0.0));
                        models.push(RuntimeModel {
                            id: full_id,
                            name: display,
                            provider: Some(pid.to_owned()),
                            free,
                        });
                    }
                }
            }
        }
    }
    models.sort_by(|a, b| b.free.cmp(&a.free).then_with(|| a.id.cmp(&b.id)));
    let note = format!(
        "Connected ({version}), {} model{} available.",
        models.len(),
        if models.len() == 1 { "" } else { "s" }
    );
    Ok((
        json!({
            "ok": healthy,
            "connected": true,
            "ready": healthy,
            "version": version,
            "model_count": models.len(),
            "note": note,
        }),
        models,
    ))
}

fn parse_model(model: Option<&str>) -> Option<Value> {
    let m = model?.trim();
    if m.is_empty() {
        return None;
    }
    if let Some((provider, id)) = m.split_once('/') {
        Some(json!({"providerID": provider, "modelID": id}))
    } else {
        Some(json!({"modelID": m}))
    }
}

fn send_prompt_async(
    endpoint: &OpenCodeEndpoint,
    ext_id: &str,
    directory: Option<&str>,
    prompt: &str,
    system: Option<&str>,
    model: Option<&str>,
) -> Result<()> {
    let mut body = json!({
        "parts": [{"type": "text", "text": prompt}]
    });
    if let Some(sys) = system.map(str::trim).filter(|s| !s.is_empty()) {
        body["system"] = json!(sys);
    }
    if let Some(m) = parse_model(model) {
        body["model"] = m;
    }
    // Prefer prompt_async (returns 204 immediately while SSE streams live); fall back to /message.
    if post_json(endpoint, &format!("/session/{ext_id}/prompt_async"), directory, &body).is_err() {
        let _ = post_json(endpoint, &format!("/session/{ext_id}/message"), directory, &body)?;
    }
    Ok(())
}

/// Fetch unified diff from OpenCode server (`GET /session/{id}/diff`) if any files changed.
pub fn fetch_session_diff(endpoint: &OpenCodeEndpoint, ext_id: &str, directory: Option<&str>) -> Option<String> {
    let v = get_json(endpoint, &format!("/session/{ext_id}/diff"), directory).ok()?;
    if let Some(s) = v.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_owned());
    }
    if let Some(arr) = v.as_array() {
        let mut combined = String::new();
        for item in arr {
            let file = item["file"].as_str().unwrap_or("file");
            if let Some(diff) = item["diff"].as_str().or_else(|| item["patch"].as_str()) {
                combined.push_str(diff);
                if !diff.ends_with('\n') {
                    combined.push('\n');
                }
            } else if let (Some(before), Some(after)) = (item["before"].as_str(), item["after"].as_str()) {
                combined.push_str(&format!("--- a/{file}\n+++ b/{file}\n- {before}\n+ {after}\n"));
            }
        }
        return (!combined.trim().is_empty()).then_some(combined);
    }
    None
}

/// Check a file exists on the OpenCode server host (`GET
/// /file/content?path=`): 200 means it is there, 404 means it is
/// not. Any other outcome is an error, not a verdict (N2). The body
/// is never read — only the status matters here.
pub fn file_exists(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>) -> Result<bool> {
    let agent = agent_for(Some(Duration::from_secs(30)));
    let url = build_url(endpoint, &format!("/file/content?path={}", url_encode(path)), directory);
    let mut req = agent.get(&url);
    if let Some(auth) = &endpoint.auth_header {
        req = req.header("Authorization", auth);
    }
    if let Some(dir) = directory.map(str::trim).filter(|d| !d.is_empty()) {
        req = req.header("x-opencode-directory", dir);
    }
    match req.call() {
        Ok(resp) => Ok(matches!(resp.status().as_u16(), 200..300)),
        Err(ureq::Error::StatusCode(code)) => {
            if code == 404 {
                Ok(false)
            } else {
                Err(bad(format!("OpenCode server GET /file/content returned HTTP {code}")))
            }
        }
        Err(e) => Err(bad(format!("OpenCode server GET /file/content failed: {e}"))),
    }
}

/// Fetch the final assistant text message from `GET /session/{id}/message` as ground truth once
/// the turn finishes (avoids any ambiguity with echoed user message parts in SSE).
fn fetch_last_assistant_text(endpoint: &OpenCodeEndpoint, ext_id: &str, directory: Option<&str>) -> Option<String> {
    let list = get_json(endpoint, &format!("/session/{ext_id}/message"), directory).ok()?;
    let items = list.as_array()?;
    for item in items.iter().rev() {
        if item["info"]["role"].as_str() == Some("assistant") {
            let mut text = String::new();
            if let Some(parts) = item["parts"].as_array() {
                for p in parts {
                    if p["type"].as_str() == Some("text") {
                        if let Some(t) = p["text"].as_str() {
                            if !text.is_empty() && !t.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                    }
                }
            }
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Execute one turn against a user-owned OpenCode Server using outbound HTTP + SSE.
pub fn run_server_turn(
    req: ServerTurnRequest<'_>,
    on_handle: impl FnOnce(Arc<OpenCodeServerControl>),
    on_external_id: impl Fn(&str),
    mut sink: impl FnMut(Vec<Value>, Option<String>),
) -> Result<ServerTurnOutcome> {
    let ext_slot = Arc::new(Mutex::new(req.existing_external_id.map(str::to_owned)));
    let aborted = Arc::new(AtomicBool::new(false));
    let control = Arc::new(OpenCodeServerControl {
        endpoint: req.endpoint.clone(),
        directory: req.directory.map(str::to_owned),
        external_session_id: ext_slot.clone(),
        model: req.model.map(str::to_owned),
        aborted: aborted.clone(),
    });
    on_handle(control);

    // 1. Create or reuse remote session.
    let ext_id = match req.existing_external_id {
        Some(existing) if !existing.is_empty() => existing.to_owned(),
        _ => {
            let created = post_json(req.endpoint, "/session", req.directory, &json!({"title": req.title}))?
                .ok_or_else(|| bad("OpenCode server POST /session returned empty body"))?;
            created["id"]
                .as_str()
                .ok_or_else(|| bad("OpenCode server POST /session returned no session id"))?
                .to_owned()
        }
    };
    *ext_slot.lock().unwrap() = Some(ext_id.clone());
    on_external_id(&ext_id);

    sink(
        vec![json!({
            "type": "RUN_STARTED",
            "threadId": req.krino_session,
            "runId": req.run_id.to_string(),
            "resumed": req.existing_external_id.is_some(),
            "cwd": req.directory.unwrap_or(""),
        })],
        Some("Connected to OpenCode server".into()),
    );

    // 2. Open SSE stream BEFORE sending the prompt so we never miss early chunks.
    let sse_agent = agent_for(None);
    let sse_url = build_url(req.endpoint, "/event", req.directory);
    let mut sse_req = sse_agent.get(&sse_url).header("Accept", "text/event-stream");
    if let Some(auth) = &req.endpoint.auth_header {
        sse_req = sse_req.header("Authorization", auth);
    }
    if let Some(dir) = req.directory.map(str::trim).filter(|d| !d.is_empty()) {
        sse_req = sse_req.header("x-opencode-directory", dir);
    }
    let mut sse_resp = sse_req
        .call()
        .map_err(|e| bad(format!("Could not subscribe to OpenCode /event SSE stream: {e}")))?;

    // 3. Fire the prompt asynchronously.
    send_prompt_async(req.endpoint, &ext_id, req.directory, req.prompt, req.system, req.model)?;

    // 4. Stream SSE until session.idle / session.error / abort / EOF.
    let msg_id = new_uuid();
    let mut text_started = false;
    let mut final_text = String::new();
    let mut run_error: Option<String> = None;
    let mut saw_terminal = false;
    let mut event_name = String::new();
    let mut data_buf = String::new();
    let mut message_roles: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut started_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ended_tools: std::collections::HashSet<String> = std::collections::HashSet::new();

    let reader = BufReader::new(sse_resp.body_mut().as_reader());
    for line in reader.lines() {
        if aborted.load(Ordering::Acquire) {
            break;
        }
        let Ok(line) = line else { break };
        if line.is_empty() {
            if !data_buf.is_empty() {
                if let Ok(payload) = serde_json::from_str::<Value>(&data_buf) {
                    let kind = payload["type"]
                        .as_str()
                        .or_else(|| (!event_name.is_empty()).then_some(event_name.as_str()))
                        .unwrap_or("");
                    let props = payload.get("properties").unwrap_or(&payload);
                    let sid = props["sessionID"]
                        .as_str()
                        .or_else(|| props["part"]["sessionID"].as_str())
                        .or_else(|| props["info"]["sessionID"].as_str())
                        .or_else(|| props["id"].as_str());
                    if sid.is_none() || sid == Some(ext_id.as_str()) {
                        match kind {
                            "message.updated" => {
                                if let (Some(mid), Some(role)) = (props["info"]["id"].as_str(), props["info"]["role"].as_str()) {
                                    message_roles.insert(mid.to_owned(), role.to_owned());
                                }
                            }
                            "message.part.updated" => {
                                let part = &props["part"];
                                let part_msg = part["messageID"].as_str().unwrap_or("");
                                if message_roles.get(part_msg).is_some_and(|r| r == "user") {
                                    // Never treat echoed user prompt parts as assistant output.
                                } else {
                                    match part["type"].as_str().unwrap_or("") {
                                        "text" => {
                                            let delta = props["delta"]
                                                .as_str()
                                                .or_else(|| part["text"].as_str())
                                                .unwrap_or("");
                                            if !delta.is_empty() && (message_roles.get(part_msg).is_none_or(|r| r == "assistant")) {
                                                if !text_started {
                                                    text_started = true;
                                                    sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"})], None);
                                                }
                                                if props["delta"].is_string() {
                                                    final_text.push_str(delta);
                                                    sink(
                                                        vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(delta, 20_000)})],
                                                        Some(first_line(delta, 200)),
                                                    );
                                                } else if delta.len() > final_text.len() && delta.starts_with(&final_text) {
                                                    let diff = &delta[final_text.len()..];
                                                    final_text.push_str(diff);
                                                    sink(
                                                        vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(diff, 20_000)})],
                                                        Some(first_line(diff, 200)),
                                                    );
                                                }
                                            }
                                        }
                                        "tool" => {
                                            let call_id = part["callID"].as_str().or_else(|| part["id"].as_str()).unwrap_or("tool").to_owned();
                                            let tool_name = part["tool"].as_str().unwrap_or("tool").to_owned();
                                            let status = part["state"]["status"].as_str().unwrap_or("");
                                            if status == "running" && started_tools.insert(call_id.clone()) {
                                                sink(
                                                    vec![
                                                        json!({"type": "TOOL_CALL_START", "toolCallId": call_id, "toolCallName": tool_name, "title": tool_name}),
                                                        json!({"type": "TOOL_CALL_ARGS", "toolCallId": call_id, "delta": clip(&part["state"]["input"].to_string(), 2000)}),
                                                    ],
                                                    Some(format!("Running {tool_name}")),
                                                );
                                            } else if matches!(status, "completed" | "error") && ended_tools.insert(call_id.clone()) {
                                                if started_tools.insert(call_id.clone()) {
                                                    sink(
                                                        vec![
                                                            json!({"type": "TOOL_CALL_START", "toolCallId": call_id, "toolCallName": tool_name, "title": tool_name}),
                                                            json!({"type": "TOOL_CALL_ARGS", "toolCallId": call_id, "delta": clip(&part["state"]["input"].to_string(), 2000)}),
                                                        ],
                                                        Some(format!("Running {tool_name}")),
                                                    );
                                                }
                                                let out = part["state"]["output"]
                                                    .as_str()
                                                    .or_else(|| part["state"]["error"].as_str())
                                                    .unwrap_or("");
                                                sink(
                                                    vec![
                                                        json!({"type": "TOOL_CALL_END", "toolCallId": call_id}),
                                                        json!({"type": "TOOL_CALL_RESULT", "toolCallId": call_id, "content": clip(out, 8000), "success": status == "completed"}),
                                                    ],
                                                    None,
                                                );
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "session.status" if props["status"]["type"].as_str() == Some("idle") => {
                                saw_terminal = true;
                                break;
                            }
                            "session.status" if props["status"]["type"].as_str() == Some("error") => {
                                saw_terminal = true;
                                run_error = Some(
                                    props["status"]["message"]
                                        .as_str()
                                        .or_else(|| props["message"].as_str())
                                        .unwrap_or("OpenCode server reported a session error")
                                        .to_owned(),
                                );
                                break;
                            }
                            "session.idle" => {
                                saw_terminal = true;
                                break;
                            }
                            "session.error" => {
                                saw_terminal = true;
                                run_error = Some(
                                    props["error"]["data"]["message"]
                                        .as_str()
                                        .or_else(|| props["error"]["message"].as_str())
                                        .or_else(|| props["message"].as_str())
                                        .unwrap_or("OpenCode server reported a session error")
                                        .to_owned(),
                                );
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            event_name.clear();
            data_buf.clear();
            continue;
        }
        if let Some(ev) = line.strip_prefix("event:") {
            event_name = ev.trim().to_owned();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(d.trim());
        }
    }

    if text_started {
        sink(vec![json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], None);
    }

    let was_aborted = aborted.load(Ordering::Acquire);
    // A stream that just ends — no session.idle, no session.error —
    // is a dead provider stream, not a finished turn. Reporting it
    // as success left the session displaying as done/running with
    // nothing to show for it; surface it as a failure instead.
    if run_error.is_none() && !was_aborted && !saw_terminal {
        run_error = Some("OpenCode server stream ended before the session went idle".into());
    }
    if run_error.is_none() && !was_aborted {
        if let Some(fetched) = fetch_last_assistant_text(req.endpoint, &ext_id, req.directory) {
            if !text_started {
                sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"}),
                    json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(&fetched, 20_000)}),
                    json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], Some(first_line(&fetched, 200)));
            }
            final_text = fetched;
        }
    }
    let diff_patch = if run_error.is_none() && !was_aborted {
        fetch_session_diff(req.endpoint, &ext_id, req.directory)
    } else {
        None
    };

    if let Some(err) = run_error {
        sink(vec![json!({"type": "RUN_ERROR", "message": err})], Some("Failed".into()));
        return Ok(ServerTurnOutcome {
            external_session_id: ext_id,
            final_text,
            diff_patch,
            exit_code: Some(1),
            aborted: was_aborted,
            error: Some(err),
        });
    }

    sink(
        vec![json!({"type": "RUN_FINISHED", "threadId": req.krino_session, "runId": req.run_id.to_string(), "result": {"exitCode": 0}})],
        Some("Finished".into()),
    );
    Ok(ServerTurnOutcome {
        external_session_id: ext_id,
        final_text,
        diff_patch,
        exit_code: Some(0),
        aborted: was_aborted,
        error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    #[test]
    fn opencode_server_streams_sse_and_pulls_diff_outbound_without_mcp() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..5 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut content_len: usize = 0;
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = hline.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                if content_len > 0 {
                    let mut discard = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut discard);
                }
                if first.starts_with("POST /session ") || first.starts_with("POST /session?") {
                    let body = r#"{"id":"ses_remote_42"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else if first.starts_with("GET /event") {
                    let sse = concat!(
                        "data: {\"type\":\"server.connected\",\"properties\":{}}\n\n",
                        "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"part\":{\"type\":\"tool\",\"callID\":\"t1\",\"tool\":\"edit\",\"state\":{\"status\":\"running\",\"input\":{\"path\":\"main.rs\"}}}}}\n\n",
                        "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"part\":{\"type\":\"tool\",\"callID\":\"t1\",\"tool\":\"edit\",\"state\":{\"status\":\"completed\",\"output\":\"edited\"}}}}\n\n",
                        "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"delta\":\"Fixed bug cleanly.\",\"part\":{\"type\":\"text\",\"text\":\"Fixed bug cleanly.\"}}}\n\n",
                        "data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_remote_42\"}}\n\n"
                    );
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}");
                } else if first.contains("/prompt_async") {
                    let _ = write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                } else if first.starts_with("GET /session/ses_remote_42/message") {
                    let body = r#"[{"info":{"id":"m1","role":"user"},"parts":[{"type":"text","text":"Fix main.rs"}]},{"info":{"id":"m2","role":"assistant"},"parts":[{"type":"text","text":"Fixed bug cleanly."}]}]"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else if first.contains("/diff") {
                    let body = r#"[{"file":"main.rs","diff":"--- a/main.rs\n+++ b/main.rs\n+fixed\n"}]"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                }
                let _ = stream.flush();
            }
        });

        let server = ServerHarness::from_parts("opencode-server-v1", &format!("http://127.0.0.1:{port}"), None, None, Some("/remote/repo"));
        let endpoint = OpenCodeEndpoint::from_server_harness(&server).unwrap();
        let mut events = Vec::new();
        let outcome = run_server_turn(
            ServerTurnRequest {
                endpoint: &endpoint,
                krino_session: "s-srv",
                run_id: 9,
                title: "Fix bug",
                directory: Some("/remote/repo"),
                system: Some("Be concise"),
                prompt: "Fix main.rs",
                model: Some("anthropic/claude-sonnet-4-5"),
                existing_external_id: None,
            },
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        let _ = handle.join();

        assert_eq!(outcome.external_session_id, "ses_remote_42");
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.final_text, "Fixed bug cleanly.");
        assert!(outcome.diff_patch.as_deref().unwrap_or("").contains("+fixed"));
        assert!(events.iter().any(|e| e["type"] == "TOOL_CALL_START"));
        assert!(events.iter().any(|e| e["type"] == "TEXT_MESSAGE_CONTENT" && e["delta"] == "Fixed bug cleanly."));
        assert!(events.iter().any(|e| e["type"] == "RUN_FINISHED"));
    }

    #[test]
    fn opencode_server_session_error_and_eof_without_idle_fail_the_turn() {
        // N4: a provider error delivered as session.error, and a
        // stream that just ends with no idle/error, must both fail
        // the turn with the provider's message — never report success
        // (or leave the session running) on a dead stream.
        for (sse, needle) in [
            (
                concat!(
                    "data: {\"type\":\"session.error\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"error\":{\"message\":\"AI_APICallError: Free usage limit reached\"}}}\n\n",
                ),
                "Free usage limit reached",
            ),
            (
                concat!(
                    "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"part\":{\"type\":\"text\",\"text\":\"half an answer\"}}}\n\n",
                ),
                "stream ended before the session went idle",
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let sse_owned = sse.to_owned();
            let handle = std::thread::spawn(move || {
                for _ in 0..3 {
                    let Ok((mut stream, _)) = listener.accept() else { break };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    let _ = reader.read_line(&mut first);
                    let mut content_len: usize = 0;
                    loop {
                        let mut hline = String::new();
                        if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = hline.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if content_len > 0 {
                        let mut discard = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut discard);
                    }
                    if first.starts_with("POST /session ") || first.starts_with("POST /session?") {
                        let body = r#"{"id":"ses_remote_42"}"#;
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    } else if first.starts_with("GET /event") {
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse_owned}");
                    } else if first.contains("/prompt_async") {
                        let _ = write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    }
                    let _ = stream.flush();
                }
            });
            let server = ServerHarness::from_parts("opencode-server-v1", &format!("http://127.0.0.1:{port}"), None, None, Some("/remote/repo"));
            let endpoint = OpenCodeEndpoint::from_server_harness(&server).unwrap();
            let mut events = Vec::new();
            let outcome = run_server_turn(
                ServerTurnRequest {
                    endpoint: &endpoint,
                    krino_session: "s-srv",
                    run_id: 9,
                    title: "Fix bug",
                    directory: Some("/remote/repo"),
                    system: None,
                    prompt: "Fix main.rs",
                    model: None,
                    existing_external_id: None,
                },
                |_| {},
                |_| {},
                |ev, _| events.extend(ev),
            )
            .unwrap();
            let _ = handle.join();
            assert_eq!(outcome.exit_code, Some(1), "sse was: {sse}");
            assert!(outcome.error.as_deref().unwrap_or("").contains(needle), "error: {:?} (sse: {sse})", outcome.error);
            assert!(events.iter().any(|e| e["type"] == "RUN_ERROR" && e["message"].as_str().unwrap_or("").contains(needle)), "events: {events:?}");
            assert!(!events.iter().any(|e| e["type"] == "RUN_FINISHED"));
        }
    }

    #[test]
    fn opencode_server_file_exists_distinguishes_present_from_missing() {
        // N2: the server-side deliverable check reads status only —
        // 200 means the file is there, 404 means it is not.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                        break;
                    }
                }
                if first.contains("path=present.txt") {
                    let body = r#"{"type":"text","content":"hello"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else if first.contains("path=missing.txt") {
                    let body = r#"{"error":"not found"}"#;
                    let _ = write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else {
                    let _ = write!(stream, "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
                let _ = stream.flush();
            }
        });
        let server = ServerHarness::from_parts("opencode-server-v1", &format!("http://127.0.0.1:{port}"), None, None, None);
        let endpoint = OpenCodeEndpoint::from_server_harness(&server).unwrap();
        assert!(file_exists(&endpoint, "present.txt", None).unwrap());
        assert!(!file_exists(&endpoint, "missing.txt", None).unwrap());
        let _ = handle.join();
    }

    #[test]
    fn probe_and_discover_fetches_health_and_live_models_with_bearer_auth() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                assert!(req.to_ascii_lowercase().contains("authorization: bearer tok-xyz"), "req was:\n{req}");
                let first = req.lines().next().unwrap_or("");
                if first.starts_with("GET /global/health") {
                    let body = r#"{"healthy":true,"version":"1.19.6"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                } else if first.starts_with("GET /config/providers") {
                    let body = r#"{"providers":[{"id":"opencode","models":{"big-pickle":{"name":"Big Pickle","cost":{"input":0,"output":0}},"pro-model":{"name":"Pro Model","cost":{"input":3,"output":15}}}}]}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len());
                }
                let _ = stream.flush();
            }
        });
        let ep = OpenCodeEndpoint {
            url: format!("http://127.0.0.1:{port}"),
            auth_header: Some("Bearer tok-xyz".into()),
            default_workdir: Some("/workspace".into()),
        };
        let (probe, models) = probe_and_discover(&ep).unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["version"], "1.19.6");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "opencode/big-pickle");
        assert!(models[0].free);
        assert_eq!(models[1].id, "opencode/pro-model");
        assert!(!models[1].free);
        let _ = handle.join();
    }
}
