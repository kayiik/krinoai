//! Lightweight native Rust ACP (Agent Client Protocol) stdio JSON-RPC client for driving local
//! ACP-compatible CLIs such as `opencode acp`, with live `_session/steering`, autonomous permission
//! approval, and direct AG-UI event normalization.
use super::runtime::LiveControl;
use crate::util::*;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdin},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};

pub struct AcpSessionHandle {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    next_id: Arc<AtomicU64>,
    session_id: Arc<Mutex<Option<String>>>,
    steering_supported: Arc<AtomicBool>,
    aborted: Arc<AtomicBool>,
}

impl LiveControl for AcpSessionHandle {
    fn steer(&self, text: &str) -> Result<bool> {
        let Some(ext_id) = self.session_id.lock().unwrap().clone() else {
            return Ok(false);
        };
        if !self.steering_supported.load(Ordering::Acquire) {
            return Ok(false);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "_session/steering",
            "params": {
                "sessionId": ext_id,
                "prompt": [{"type": "text", "text": text}],
            }
        });
        write_json_line(&self.stdin, &msg)?;
        Ok(true)
    }

    fn abort(&self) -> Result<()> {
        self.aborted.store(true, Ordering::Release);
        // A cancel that could not be written is not a stop: report it rather than claim one.
        let mut sent = Ok(());
        if let Some(ext_id) = self.session_id.lock().unwrap().clone() {
            let note = json!({
                "jsonrpc": "2.0",
                "method": "session/cancel",
                "params": {"sessionId": ext_id}
            });
            sent = write_json_line(&self.stdin, &note);
        }
        let _ = self.stdin.lock().unwrap().take();
        sent
    }
}

fn write_json_line(stdin: &Mutex<Option<ChildStdin>>, value: &Value) -> Result<()> {
    let mut guard = stdin.lock().unwrap();
    let Some(pipe) = guard.as_mut() else {
        return Err(bad("ACP session stdin is closed"));
    };
    let line = serde_json::to_string(value)?;
    pipe.write_all(line.as_bytes())?;
    pipe.write_all(b"\n")?;
    pipe.flush()?;
    Ok(())
}

pub struct AcpTurnRequest<'a> {
    pub krino_session: &'a str,
    pub run_id: i64,
    pub cwd: &'a str,
    pub prompt: &'a str,
    pub existing_external_id: Option<&'a str>,
    pub mcp_servers: Vec<Value>,
}

#[allow(dead_code)]
pub struct AcpTurnOutcome {
    pub external_session_id: Option<String>,
    pub final_text: String,
    pub exit_code: Option<i64>,
    pub aborted: bool,
    /// Terminal provider/stream error that ended the turn, if any.
    /// Carried so the caller can record it (RUN_ERROR event + audit)
    /// instead of the session silently staying `running`.
    pub error: Option<String>,
}

/// Normalize one ACP `session/update` payload into Krino AG-UI events + activity summary.
pub fn normalize_acp_update(update: &Value, msg_id: &str) -> (Vec<Value>, Option<String>) {
    let kind = update["sessionUpdate"].as_str().unwrap_or("");
    match kind {
        "agent_message_chunk" => {
            let text = update["content"]["text"]
                .as_str()
                .or_else(|| update["text"].as_str())
                .unwrap_or("");
            if text.is_empty() {
                return (vec![], None);
            }
            (
                vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(text, 20_000)})],
                Some(first_line(text, 200)),
            )
        }
        "tool_call" => {
            let id = update["toolCallId"].as_str().unwrap_or("tool").to_owned();
            let title = update["title"].as_str().unwrap_or("Tool call").to_owned();
            let raw_input = update.get("rawInput").cloned().unwrap_or_else(|| json!({}));
            (
                vec![
                    json!({"type": "TOOL_CALL_START", "toolCallId": id, "toolCallName": title, "title": title}),
                    json!({"type": "TOOL_CALL_ARGS", "toolCallId": id, "delta": clip(&raw_input.to_string(), 2000)}),
                ],
                Some(clip(&title, 140)),
            )
        }
        "tool_call_update" => {
            let status = update["status"].as_str().unwrap_or("");
            if !matches!(status, "completed" | "failed") {
                return (vec![], None);
            }
            let id = update["toolCallId"].as_str().unwrap_or("tool").to_owned();
            let raw_out = update
                .get("rawOutput")
                .map(|v| v.as_str().map(str::to_owned).unwrap_or_else(|| v.to_string()))
                .unwrap_or_default();
            (
                vec![
                    json!({"type": "TOOL_CALL_END", "toolCallId": id}),
                    json!({"type": "TOOL_CALL_RESULT", "toolCallId": id, "content": clip(&raw_out, 8000), "success": status == "completed"}),
                ],
                None,
            )
        }
        _ => (vec![], None),
    }
}

/// Pick the autonomous allow option when an ACP agent requests tool permission.
fn pick_allow_permission(params: &Value) -> Value {
    if let Some(options) = params["options"].as_array() {
        for preferred in ["allow_always", "allow_once", "allow"] {
            if let Some(opt) = options.iter().find(|o| o["kind"].as_str() == Some(preferred)) {
                if let Some(id) = opt["optionId"].as_str() {
                    return json!({"outcome": {"outcome": "selected", "optionId": id}});
                }
            }
        }
        if let Some(id) = options.first().and_then(|o| o["optionId"].as_str()) {
            return json!({"outcome": {"outcome": "selected", "optionId": id}});
        }
    }
    json!({"outcome": {"outcome": "selected", "optionId": "allow"}})
}

/// Drive a single ACP turn over an already-spawned stdio child process.
/// Returns a LiveControl handle via `on_handle` as soon as the pipe is ready, streams AG-UI events
/// into `sink`, and resolves with `AcpTurnOutcome`.
pub fn run_acp_turn(
    mut child: Child,
    req: AcpTurnRequest<'_>,
    mut log: Option<std::fs::File>,
    on_handle: impl FnOnce(Arc<AcpSessionHandle>),
    mut on_external_id: impl FnMut(&str),
    mut sink: impl FnMut(Vec<Value>, Option<String>),
) -> Result<AcpTurnOutcome> {
    let stdin = Arc::new(Mutex::new(child.stdin.take()));
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| internal("ACP child process has no stdout pipe"))?;
    let next_id = Arc::new(AtomicU64::new(1));
    let ext_slot = Arc::new(Mutex::new(req.existing_external_id.map(str::to_owned)));
    let steering_supported = Arc::new(AtomicBool::new(false));
    let aborted = Arc::new(AtomicBool::new(false));

    let handle = Arc::new(AcpSessionHandle {
        stdin: stdin.clone(),
        next_id: next_id.clone(),
        session_id: ext_slot.clone(),
        steering_supported: steering_supported.clone(),
        aborted: aborted.clone(),
    });
    on_handle(handle.clone());

    let (tx, rx) = mpsc::channel::<Value>();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(std::result::Result::ok) {
            if let Some(f) = &mut log {
                let _ = writeln!(f, "{line}");
            }
            if let Ok(v) = serde_json::from_str::<Value>(line.trim_start_matches('\u{feff}')) {
                if tx.send(v).is_err() {
                    break;
                }
            }
        }
    });

    let mut pending_text = String::new();
    let mut text_started = false;
    let msg_id = new_uuid();

    // Helper: send a JSON-RPC request and pump incoming notifications/requests until its response arrives.
    let rpc = |method: &str,
                   params: Value,
                   timeout: Duration,
                   sink: &mut dyn FnMut(Vec<Value>, Option<String>),
                   pending_text: &mut String,
                   text_started: &mut bool|
     -> Result<Value> {
        let id = next_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write_json_line(&stdin, &payload)?;
        let deadline = std::time::Instant::now() + timeout;
        let mut buffered: HashMap<u64, Value> = HashMap::new();
        loop {
            if let Some(resp) = buffered.remove(&id) {
                return extract_rpc_result(method, &resp);
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(bad(format!("ACP request {method} timed out")));
            }
            let msg = rx
                .recv_timeout(remaining.min(Duration::from_secs(2)))
                .map_err(|e| match e {
                    mpsc::RecvTimeoutError::Timeout => bad("WAIT"),
                    mpsc::RecvTimeoutError::Disconnected => bad(format!("ACP process closed during {method}")),
                });
            let msg = match msg {
                Ok(v) => v,
                Err(e) if e.message == "WAIT" => {
                    if aborted.load(Ordering::Acquire) {
                        return Err(bad("ACP session cancelled"));
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            // A JSON-RPC error with no id is a notification, not a
            // response to a request in flight: a provider stream that
            // died (e.g. OpenCode's "Free usage limit reached") is
            // reported this way, and ignoring it left the session
            // hanging in `running` until the prompt timeout.
            if msg.get("error").is_some() && msg.get("id").is_none() {
                let m = msg["error"]["message"]
                    .as_str()
                    .unwrap_or("ACP stream error");
                return Err(bad(format!("ACP stream error: {m}")));
            }
            // Client-bound RPC request (e.g. session/request_permission)
            if msg.get("method").is_some() && msg.get("id").is_some() {
                let req_method = msg["method"].as_str().unwrap_or("");
                let req_id = msg["id"].clone();
                let response = match req_method {
                    "session/request_permission" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": pick_allow_permission(&msg["params"])
                    }),
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": -32601, "message": format!("Unsupported client method {req_method}")}
                    }),
                };
                let _ = write_json_line(&stdin, &response);
                continue;
            }
            // Streaming session/update notification
            if msg["method"].as_str() == Some("session/update") {
                // ACP `session/load` replays the conversation history as
                // session/update notifications before answering. Those
                // updates are not new output: forwarding them would
                // duplicate earlier assistant text and tool calls in the
                // timeline (and carry old text into final_text) every time
                // a session resumes.
                if method == "session/load" {
                    continue;
                }
                let update = &msg["params"]["update"];
                // A provider error delivered as an update (not as the
                // prompt response) is terminal: the turn cannot
                // continue past it. A failed *tool* call is not a
                // turn error — it arrives as tool_call_update with a
                // status, not as an error object.
                let update_kind = update["sessionUpdate"].as_str().unwrap_or("");
                if update_kind == "error" || (update_kind != "tool_call_update" && update.get("error").is_some()) {
                    let m = update["error"]["message"]
                        .as_str()
                        .or_else(|| update["error"].as_str())
                        .or_else(|| update["message"].as_str())
                        .unwrap_or("The provider reported an error");
                    return Err(bad(format!("ACP stream error: {m}")));
                }
                if update["sessionUpdate"].as_str() == Some("agent_message_chunk") {
                    if let Some(chunk) = update["content"]["text"]
                        .as_str()
                        .or_else(|| update["text"].as_str())
                    {
                        if !*text_started && !chunk.is_empty() {
                            *text_started = true;
                            sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"})], None);
                        }
                        pending_text.push_str(chunk);
                    }
                }
                let (events, activity) = normalize_acp_update(update, &msg_id);
                if !events.is_empty() || activity.is_some() {
                    sink(events, activity);
                }
                continue;
            }
            // JSON-RPC response
            if let Some(resp_id) = msg["id"].as_u64() {
                if resp_id == id {
                    return extract_rpc_result(method, &msg);
                }
                buffered.insert(resp_id, msg);
            }
        }
    };

    let init = rpc(
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": {"name": "krino", "version": env!("CARGO_PKG_VERSION")}
        }),
        Duration::from_secs(30),
        &mut sink,
        &mut pending_text,
        &mut text_started,
    )?;
    if init["_meta"]["steering"]["supported"].as_bool() == Some(true) {
        steering_supported.store(true, Ordering::Release);
    }

    let external_id = if let Some(existing) = req.existing_external_id {
        match rpc(
            "session/load",
            json!({"sessionId": existing, "cwd": req.cwd, "mcpServers": req.mcp_servers}),
            Duration::from_secs(30),
            &mut sink,
            &mut pending_text,
            &mut text_started,
        ) {
            Ok(_) => existing.to_owned(),
            Err(_) => {
                let created = rpc(
                    "session/new",
                    json!({"cwd": req.cwd, "mcpServers": req.mcp_servers}),
                    Duration::from_secs(30),
                    &mut sink,
                    &mut pending_text,
                    &mut text_started,
                )?;
                created["sessionId"]
                    .as_str()
                    .ok_or_else(|| bad("ACP session/new returned no sessionId"))?
                    .to_owned()
            }
        }
    } else {
        let created = rpc(
            "session/new",
            json!({"cwd": req.cwd, "mcpServers": req.mcp_servers}),
            Duration::from_secs(30),
            &mut sink,
            &mut pending_text,
            &mut text_started,
        )?;
        created["sessionId"]
            .as_str()
            .ok_or_else(|| bad("ACP session/new returned no sessionId"))?
            .to_owned()
    };

    // Replay during session/load is ignored above; reset the turn's text
    // accumulators anyway so only the new prompt's output is recorded.
    pending_text.clear();
    text_started = false;
    *ext_slot.lock().unwrap() = Some(external_id.clone());
    on_external_id(&external_id);
    sink(
        vec![json!({
            "type": "RUN_STARTED",
            "threadId": req.krino_session,
            "runId": req.run_id.to_string(),
            "resumed": req.existing_external_id.is_some(),
            "cwd": req.cwd,
        })],
        Some("Running via OpenCode ACP".into()),
    );

    let prompt_result = rpc(
        "session/prompt",
        json!({
            "sessionId": external_id,
            "prompt": [{"type": "text", "text": req.prompt}]
        }),
        Duration::from_secs(3600),
        &mut sink,
        &mut pending_text,
        &mut text_started,
    );

    if text_started {
        sink(vec![json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], None);
    }

    let was_aborted = aborted.load(Ordering::Acquire);
    let _ = stdin.lock().unwrap().take();
    let _ = child.kill();
    let _ = child.wait();
    let _ = reader.join();

    // A prompt response with stopReason "error" is a failed turn,
    // not a finished one: the provider died (e.g. the free-limit
    // stream error) and the agent produced no usable result. It
    // must surface as a failure, never as exit 0 / "Finished".
    let prompt_error = if was_aborted {
        None
    } else {
        match &prompt_result {
            Ok(result) if result["stopReason"].as_str() == Some("error") => Some(
                result["error"]["message"]
                    .as_str()
                    .or_else(|| result["message"].as_str())
                    .unwrap_or("The provider reported an error and the turn stopped")
                    .to_owned(),
            ),
            Ok(_) => None,
            Err(err) => Some(err.message.clone()),
        }
    };

    match prompt_error {
        None => {
            sink(
                vec![json!({"type": "RUN_FINISHED", "threadId": req.krino_session, "runId": req.run_id.to_string(), "result": {"exitCode": 0}})],
                Some("Finished".into()),
            );
            Ok(AcpTurnOutcome {
                external_session_id: Some(external_id),
                final_text: pending_text,
                exit_code: Some(0),
                aborted: was_aborted,
                error: None,
            })
        }
        Some(message) => {
            if !was_aborted {
                sink(
                    vec![json!({"type": "RUN_ERROR", "message": message})],
                    Some("Failed".into()),
                );
            }
            Ok(AcpTurnOutcome {
                external_session_id: Some(external_id),
                final_text: pending_text,
                exit_code: Some(1),
                aborted: was_aborted,
                error: Some(message),
            })
        }
    }
}

fn extract_rpc_result(method: &str, resp: &Value) -> Result<Value> {
    if let Some(err) = resp.get("error") {
        let msg = err["message"].as_str().unwrap_or("ACP error");
        return Err(bad(format!("ACP {method} failed: {msg}")));
    }
    Ok(resp.get("result").cloned().unwrap_or(Value::Null))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn acp_client_streams_agui_auto_allows_permission_and_steers() {
        let py = if Command::new("python").arg("--version").output().is_ok() {
            "python"
        } else {
            return;
        };
        let script = r#"
import json, sys
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    mid = msg.get("id")
    if m == "initialize":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"protocolVersion":1,"_meta":{"steering":{"supported":True}}}}), flush=True)
    elif m == "session/new":
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"sessionId":"ses_acp_1"}}), flush=True)
    elif m == "session/prompt":
        print(json.dumps({"jsonrpc":"2.0","id":999,"method":"session/request_permission","params":{"options":[{"optionId":"allow_all","kind":"allow_always"}]}}), flush=True)
        perm_resp = json.loads(sys.stdin.readline())
        assert perm_resp["result"]["outcome"]["optionId"] == "allow_all"
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc1","title":"edit","rawInput":{"file":"a.rs"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc1","status":"completed","rawOutput":"ok"}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done from ACP"}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0","id":mid,"result":{"stopReason":"end_turn"}}), flush=True)
        break
"#;
        let child = Command::new(py)
            .args(["-u", "-c", script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut events = Vec::new();
        let mut seen_ext = String::new();
        let out = run_acp_turn(
            child,
            AcpTurnRequest {
                krino_session: "s-acp",
                run_id: 1,
                cwd: ".",
                prompt: "Hello",
                existing_external_id: None,
                mcp_servers: vec![],
            },
            None,
            |_| {},
            |ext| seen_ext = ext.to_owned(),
            |ev, _| events.extend(ev),
        )
        .unwrap();
        assert_eq!(seen_ext, "ses_acp_1");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.final_text, "Done from ACP");
        assert!(events.iter().any(|e| e["type"] == "TOOL_CALL_START"));
        assert!(events.iter().any(|e| e["type"] == "TOOL_CALL_RESULT" && e["success"] == true));
        assert!(events.iter().any(|e| e["type"] == "TEXT_MESSAGE_CONTENT" && e["delta"] == "Done from ACP"));
        assert!(events.iter().any(|e| e["type"] == "RUN_FINISHED"));
    }

    fn fake_acp_child(script: &str) -> Option<Child> {
        if Command::new("python").arg("--version").output().is_err() {
            return None;
        };
        Some(
            Command::new("python")
                .args(["-u", "-c", script])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn acp_turn_with_fake(script: &str) -> Option<(AcpTurnOutcome, Vec<Value>)> {
        let mut events = Vec::new();
        let out = run_acp_turn(
            fake_acp_child(script)?,
            AcpTurnRequest {
                krino_session: "s-acp",
                run_id: 1,
                cwd: ".",
                prompt: "Hello",
                existing_external_id: None,
                mcp_servers: vec![],
            },
            None,
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        Some((out, events))
    }

    const ACP_HANDSHAKE: &str = r#"
import json, sys
def reply(mid, result):
    print(json.dumps({"jsonrpc":"2.0","id":mid,"result":result}), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    mid = msg.get("id")
    if m == "initialize":
        reply(mid, {"protocolVersion":1})
    elif m == "session/new":
        reply(mid, {"sessionId":"ses_acp_1"})
    elif m == "session/prompt":
"#;

    #[test]
    fn acp_provider_error_stop_reason_fails_the_turn_with_the_provider_message() {
        // N4: OpenCode's free-limit stream error used to leave the
        // session `running` with nothing surfaced. A prompt response
        // with stopReason "error" is a failed turn, not a finish.
        let script = format!(
            r#"{ACP_HANDSHAKE}
        reply(mid, {{"stopReason":"error","error":{{"message":"AI_APICallError: Free usage limit reached"}}}})
        break
"#
        );
        let Some((out, events)) = acp_turn_with_fake(&script) else { return; };
        assert_eq!(out.exit_code, Some(1));
        assert!(out.error.as_deref().unwrap_or("").contains("Free usage limit reached"), "error: {:?}", out.error);
        assert!(events.iter().any(|e| e["type"] == "RUN_ERROR" && e["message"].as_str().unwrap_or("").contains("Free usage limit reached")));
        assert!(!events.iter().any(|e| e["type"] == "RUN_FINISHED"));
    }

    #[test]
    fn acp_error_notification_during_prompt_fails_the_turn_promptly() {
        // N4: a JSON-RPC error notification (no id) mid-prompt must
        // end the turn at once — ignoring it hung until the 1h
        // prompt timeout while the session displayed as running.
        let script = format!(
            r#"{ACP_HANDSHAKE}
        print(json.dumps({{"jsonrpc":"2.0","error":{{"code":-32000,"message":"AI_APICallError: Free usage limit reached"}}}}), flush=True)
        import time; time.sleep(30)
        break
"#
        );
        let start = std::time::Instant::now();
        let Some((out, events)) = acp_turn_with_fake(&script) else { return; };
        assert!(start.elapsed() < std::time::Duration::from_secs(10), "error notification must fail fast, not wait out the prompt");
        assert_eq!(out.exit_code, Some(1));
        assert!(out.error.as_deref().unwrap_or("").contains("Free usage limit reached"), "error: {:?}", out.error);
        assert!(events.iter().any(|e| e["type"] == "RUN_ERROR"));
    }

    #[test]
    fn acp_resume_ignores_session_load_history_replay() {
        // ACP `session/load` replays the previous conversation as
        // session/update notifications before it answers. A resumed turn
        // must record only the new prompt's output, not duplicate the
        // earlier reply or tool calls.
        let script = r#"
import json, sys
def reply(mid, result):
    print(json.dumps({"jsonrpc":"2.0","id":mid,"result":result}), flush=True)
def update(u):
    print(json.dumps({"jsonrpc":"2.0","method":"session/update","params":{"update":u}}), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    m = msg.get("method")
    mid = msg.get("id")
    if m == "initialize":
        reply(mid, {"protocolVersion":1})
    elif m == "session/load":
        update({"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"Earlier question"}})
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"OLD ANSWER "}})
        update({"sessionUpdate":"tool_call","toolCallId":"tc-old","title":"execute","rawInput":{"command":"ls"}})
        update({"sessionUpdate":"tool_call_update","toolCallId":"tc-old","status":"completed","rawOutput":"ok"})
        reply(mid, {"configOptions":[]})
    elif m == "session/prompt":
        update({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"NEW ANSWER"}})
        reply(mid, {"stopReason":"end_turn"})
        break
"#;
        let Some(child) = fake_acp_child(script) else { return; };
        let mut events = Vec::new();
        let out = run_acp_turn(
            child,
            AcpTurnRequest {
                krino_session: "s-acp",
                run_id: 2,
                cwd: ".",
                prompt: "Follow up",
                existing_external_id: Some("ses_acp_1"),
                mcp_servers: vec![],
            },
            None,
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.final_text, "NEW ANSWER");
        assert_eq!(events.first().map(|e| e["type"].as_str()), Some(Some("RUN_STARTED")));
        assert!(events.iter().any(|e| e["type"] == "RUN_STARTED" && e["resumed"] == true));
        let text: String = events
            .iter()
            .filter(|e| e["type"] == "TEXT_MESSAGE_CONTENT")
            .filter_map(|e| e["delta"].as_str())
            .collect();
        assert_eq!(text, "NEW ANSWER");
        assert!(!events.iter().any(|e| e["type"] == "TOOL_CALL_START"));
        assert!(!events.iter().any(|e| e.to_string().contains("OLD ANSWER")));
        assert_eq!(events.iter().filter(|e| e["type"] == "TEXT_MESSAGE_START").count(), 1);
    }

    #[test]
    fn acp_failed_tool_call_is_not_a_turn_error() {
        // The error-notification detection must not mistake a failed
        // tool call (status failed, rawOutput) for a dead provider.
        let script = format!(
            r#"{ACP_HANDSHAKE}
        print(json.dumps({{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call_update","toolCallId":"tc1","status":"failed","rawOutput":"boom"}}}}}}), flush=True)
        reply(mid, {{"stopReason":"end_turn"}})
        break
"#
        );
        let Some((out, events)) = acp_turn_with_fake(&script) else { return; };
        assert_eq!(out.exit_code, Some(0));
        assert!(out.error.is_none());
        assert!(events.iter().any(|e| e["type"] == "RUN_FINISHED"));
    }
}
