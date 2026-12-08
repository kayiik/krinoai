//! Fake GitHub Copilot CLI for Krino's offline tests (`cargo build --offline --example fake_agent`).
//!
//! It accepts the command line Krino uses for the real CLI (see docs/DESIGN.md, "Harness contract"),
//! prints Copilot-shaped JSONL on stdout and calls the Krino MCP server named in
//! `--additional-mcp-config`, following a deterministic script instead of a model.
//!
//! Every run first calls `krino-state`. The script is the first line starting with `FAKE:` in the task
//! brief returned by `state`, else in the prompt, else in an earlier prompt of the same session. The rest
//! of that line is JSON `{"turns":[[action, ...], ...]}`; a run executes `turns[n]`, where `n` is the
//! number of earlier runs of the session. Without a script or an entry for the turn, a task session
//! completes its task with `fake: done <title>` and any other session says `fake: ok`.
//!
//! Actions:
//! - `{"call":"<tool>","args":{..},"save":"<name>"}` calls a Krino tool (`save` is optional).
//! - `{"request_approval":{..}}` and `{"report":{"result":"..","outcome":"blocked"}}` call
//!   those tools with the given arguments (including optional `outcome`), through the same MCP path.
//! - `{"say":"<text>"}` emits an assistant message.
//! - `{"sleep_ms":<n>}` sleeps.
//! - `{"await_file":"<marker>","timeout_ms":<n>}` waits for a marker in `KRINO_FAKE_HOME`
//!   (default 30 s, maximum 60 s). The run records phase `waiting:<marker>` so journeys can
//!   release an exact scheduling boundary without a timing-dependent sleep.
//! - `{"exit":<code>}` writes the `result` line and exits with `<code>`.
//! - `{"say_env":true}` says the `KRINO_FAKE_*`, `CUSTOM_LOOP_*`, `COPILOT_SKILLS_DIRS` and
//!   `COPILOT_CUSTOM_INSTRUCTIONS_DIRS` environment variables.
//!
//! Placeholders in `say` text and in `args` strings: `$SESSION`, `$PROMPT`, `$TURN`, `$LAST` (the
//! previous tool result text), `$LAST.<path>` (a field of the previous result parsed as JSON; text
//! results expose `text`, and a `qs_...` id anywhere in the result is exposed as `setId`),
//! `$LAST_ERROR` (`true` when the previous call failed) and `$SAVED.<name>.<path>` (a result kept with
//! `save`). An `args` string that is exactly one placeholder becomes the JSON value itself.
//!
//! Memory: `%KRINO_FAKE_HOME%\<session>.json` (default `%TEMP%\krino-fake-home`) holds the turn
//! counter, every prompt and a record of every run (argv, permissions, pid, phase, the environment
//! variables `say_env` shows, every server in the MCP config without its headers and env
//! (`mcpServers`), the tools Krino listed, tool calls, says, exit code). If it exists the run is a
//! resume. `<session>.log` traces the MCP traffic; set `KRINO_FAKE_DEBUG=1` to echo the trace on
//! stderr.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

const PROTOCOL_VERSION: &str = "2025-06-18";
const SCRIPT_ERROR_EXIT: i32 = 3;
const KEPT_RESULT_BYTES: usize = 64 * 1024;
const TRACE_BYTES: usize = 4 * 1024;

/// Options that take a value; every other option is ignored as a switch.
const VALUE_FLAGS: &[&str] = &[
    "--session-id",
    "-p",
    "--prompt",
    "--output-format",
    "-C",
    "--additional-mcp-config",
    "--name",
    "--model",
    "--deny-tool",
    "--allow-tool",
    "--resume",
    "--max-ai-credits",
    "--reasoning-effort",
    "--add-dir",
    "--allow-url",
    "--deny-url",
    "--log-dir",
    "--log-level",
    "--config-dir",
    "--agent",
    "--plugin-dir",
    "--disable-mcp-server",
    "--stream",
];

fn main() {
    let argv = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let code = run(Cli::parse(argv));
    std::process::exit(code);
}

#[derive(Default)]
struct Cli {
    argv: Vec<String>,
    launcher: Option<String>,
    session_id: Option<String>,
    resume: Option<String>,
    prompt: Option<String>,
    output_format: Option<String>,
    cwd: Option<String>,
    mcp_config: Option<String>,
    name: Option<String>,
    model: Option<String>,
    permissions: Permissions,
    ignored: Vec<String>,
}

impl Cli {
    fn parse(argv: Vec<String>) -> Cli {
        let mut cli = Cli {
            argv: argv.clone(),
            ..Cli::default()
        };
        let mut i = 0;
        if argv.first().map(String::as_str) == Some("copilot") {
            cli.launcher = Some("copilot".to_string());
            i = 1;
        }
        while i < argv.len() {
            let arg = argv[i].as_str();
            let (flag, mut value) = match arg.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_string())),
                _ => (arg, None),
            };
            if value.is_none() && VALUE_FLAGS.contains(&flag) {
                // `--resume` may stand alone (resume the latest session); the others always take a value.
                let next = argv
                    .get(i + 1)
                    .filter(|next| flag != "--resume" || !next.starts_with('-'));
                if let Some(next) = next {
                    value = Some(next.clone());
                    i += 1;
                }
            }
            match flag {
                "--session-id" => cli.session_id = value,
                "-p" | "--prompt" => cli.prompt = value,
                "--output-format" => cli.output_format = value,
                "-C" => cli.cwd = value,
                "--additional-mcp-config" => cli.mcp_config = value,
                "--name" => cli.name = value,
                "--model" => cli.model = value,
                "--resume" => cli.resume = Some(value.unwrap_or_default()),
                "--deny-tool" => cli.permissions.deny_tools.extend(value),
                "--allow-tool" => cli.permissions.allow_tools.extend(value),
                "--autopilot" => cli.permissions.autopilot = true,
                "--allow-all" | "--yolo" => cli.permissions.allow_all = true,
                "--allow-all-tools" => cli.permissions.allow_all_tools = true,
                "--allow-all-urls" => cli.permissions.allow_all_urls = true,
                _ => cli.ignored.push(arg.to_string()),
            }
            i += 1;
        }
        cli
    }
}

#[derive(Serialize, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase", default)]
struct Permissions {
    autopilot: bool,
    allow_all: bool,
    allow_all_tools: bool,
    allow_all_urls: bool,
    deny_tools: Vec<String>,
    allow_tools: Vec<String>,
}

/// Per-session memory, persisted as `<session>.json` in the fake home.
#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Memory {
    session_id: String,
    /// Number of runs started so far; the next run executes this turn index.
    turns: usize,
    prompts: Vec<String>,
    call_seq: u64,
    saved: Map<String, Value>,
    runs: Vec<RunRecord>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct RunRecord {
    turn: usize,
    resume: bool,
    pid: u32,
    /// running | finished (clean end) | exited (`exit` action or script error)
    status: String,
    /// starting | working | sleeping | done
    phase: String,
    sleep_until_ms: Option<u64>,
    started_at: String,
    started_ms: u64,
    ended_at: Option<String>,
    ended_ms: Option<u64>,
    exit_code: Option<i32>,
    prompt: String,
    argv: Vec<String>,
    launcher: Option<String>,
    cwd: String,
    name: Option<String>,
    model: Option<String>,
    output_format: Option<String>,
    permissions: Permissions,
    ignored_args: Vec<String>,
    env: BTreeMap<String, String>,
    mcp_url: Option<String>,
    /// Every server in the MCP config, without headers and env (they may hold secrets).
    mcp_servers: Map<String, Value>,
    mcp_tools: Vec<String>,
    mcp_error: Option<String>,
    script_source: Option<String>,
    calls: Vec<CallRecord>,
    says: Vec<String>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct CallRecord {
    tool_call_id: String,
    tool: String,
    args: Value,
    sent_ms: u64,
    done_ms: u64,
    success: bool,
    result: String,
}

enum Action {
    Call {
        tool: String,
        args: Value,
        save: Option<String>,
    },
    Say(String),
    Sleep(u64),
    AwaitFile {
        marker: String,
        timeout_ms: u64,
    },
    Exit(i32),
    SayEnv,
}

fn parse_action(value: &Value) -> Result<Action, String> {
    let action = value
        .as_object()
        .ok_or_else(|| format!("an action must be an object, got {value}"))?;
    for tool in ["request_approval", "report"] {
        if let Some(args) = action.get(tool) {
            if !args.is_object() {
                return Err(format!("\"{tool}\" must contain tool arguments, got {args}"));
            }
            return Ok(Action::Call {
                tool: tool.to_string(),
                args: args.clone(),
                save: action.get("save").and_then(Value::as_str).map(String::from),
            });
        }
    }
    if let Some(tool) = action.get("call") {
        let tool = tool
            .as_str()
            .ok_or_else(|| format!("\"call\" must name a tool, got {tool}"))?;
        return Ok(Action::Call {
            tool: tool.to_string(),
            args: action.get("args").cloned().unwrap_or_else(|| json!({})),
            save: action.get("save").and_then(Value::as_str).map(String::from),
        });
    }
    if let Some(text) = action.get("say") {
        let text = text
            .as_str()
            .map(String::from)
            .unwrap_or_else(|| text.to_string());
        return Ok(Action::Say(text));
    }
    if let Some(ms) = action.get("sleep_ms") {
        return ms
            .as_u64()
            .map(Action::Sleep)
            .ok_or_else(|| format!("\"sleep_ms\" must be a non-negative integer, got {ms}"));
    }
    if let Some(marker) = action.get("await_file") {
        let marker = marker
            .as_str()
            .filter(|name| {
                !name.is_empty()
                    && name.len() <= 96
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            })
            .ok_or("\"await_file\" must be a plain alphanumeric marker name")?;
        let timeout_ms = match action.get("timeout_ms") {
            None => 30_000,
            Some(value) => value
                .as_u64()
                .filter(|ms| (1..=60_000).contains(ms))
                .ok_or("\"timeout_ms\" must be between 1 and 60000")?,
        };
        return Ok(Action::AwaitFile {
            marker: marker.to_string(),
            timeout_ms,
        });
    }
    if let Some(code) = action.get("exit") {
        return code
            .as_i64()
            .map(|code| Action::Exit(code as i32))
            .ok_or_else(|| format!("\"exit\" must be an integer, got {code}"));
    }
    if action.get("say_env").and_then(Value::as_bool) == Some(true) {
        return Ok(Action::SayEnv);
    }
    Err(format!("unknown action {value}"))
}

/// The rest of the first line that starts with `FAKE:`.
fn fake_line(text: &str) -> Option<&str> {
    text.lines()
        .map(str::trim_start)
        .find_map(|line| line.strip_prefix("FAKE:"))
        .map(str::trim)
}

/// The actions of `turn`, `None` when the script has no entry for it.
fn script_turn(line: &str, turn: usize) -> Result<Option<Vec<Action>>, String> {
    let script = serde_json::Deserializer::from_str(line)
        .into_iter::<Value>()
        .next()
        .ok_or("the FAKE line is empty")?
        .map_err(|e| format!("the FAKE line is not JSON: {e}"))?;
    let turns = match &script {
        Value::Object(fields) => fields.get("turns").ok_or("the script has no \"turns\"")?,
        Value::Array(_) => &script,
        other => return Err(format!("the script must be an object, got {other}")),
    };
    let turns = turns.as_array().ok_or("\"turns\" must be an array")?;
    match turns.get(turn) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(actions)) => actions
            .iter()
            .map(parse_action)
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(other) => Err(format!(
            "turn {turn} must be a list of actions, got {other}"
        )),
    }
}

/// The previous tool result: its text, the text parsed as JSON (or `{text}`) and whether it succeeded.
struct Last {
    text: String,
    value: Value,
    success: bool,
}

fn derive_value(text: &str) -> Value {
    let trimmed = text.trim();
    let parsed = serde_json::from_str::<Value>(trimmed).ok().or_else(|| {
        // A JSON result followed by extra lines (for example an operator message).
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            serde_json::Deserializer::from_str(trimmed)
                .into_iter::<Value>()
                .next()
                .and_then(Result::ok)
        } else {
            None
        }
    });
    let mut value = parsed.unwrap_or_else(|| json!({ "text": text }));
    if let Value::Object(fields) = &mut value {
        if !fields.contains_key("setId") {
            if let Some(id) = find_question_set(text) {
                fields.insert("setId".to_string(), Value::String(id));
            }
        }
    }
    value
}

/// The first `qs_[A-Za-z0-9]+` token.
fn find_question_set(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(offset) = text[from..].find("qs_") {
        let start = from + offset;
        let length = bytes[start + 3..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        let boundary =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        if length > 0 && boundary {
            return Some(text[start..start + 3 + length].to_string());
        }
        from = start + 3;
    }
    None
}

struct Vars<'a> {
    session: &'a str,
    prompt: &'a str,
    turn: usize,
    last: Option<&'a Last>,
    saved: &'a Map<String, Value>,
}

impl Vars<'_> {
    fn lookup(&self, name: &str, path: &[&str]) -> Value {
        match name {
            "SESSION" => Value::String(self.session.to_string()),
            "PROMPT" => Value::String(self.prompt.to_string()),
            "TURN" => json!(self.turn),
            "LAST_ERROR" => json!(self.last.is_some_and(|last| !last.success)),
            "LAST" => match self.last {
                None => Value::Null,
                Some(last) if path.is_empty() => Value::String(last.text.clone()),
                Some(last) => walk(&last.value, path),
            },
            "SAVED" => walk(self.saved.get(path[0]).unwrap_or(&Value::Null), &path[1..]),
            _ => Value::Null,
        }
    }

    /// The placeholder starting at `start` (a `$`): its value and where it ends.
    fn token(&self, text: &str, start: usize) -> Option<(Value, usize)> {
        const NAMES: [&str; 6] = ["LAST_ERROR", "SESSION", "PROMPT", "TURN", "LAST", "SAVED"];
        let rest = text.get(start..)?.strip_prefix('$')?;
        let name = NAMES.iter().copied().find(|name| {
            rest.starts_with(name)
                && !rest[name.len()..].starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        })?;
        let mut end = start + 1 + name.len();
        let mut path = Vec::new();
        if name == "LAST" || name == "SAVED" {
            while text[end..].starts_with('.') {
                let length = text.as_bytes()[end + 1..]
                    .iter()
                    .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                    .count();
                if length == 0 {
                    break;
                }
                path.push(&text[end + 1..end + 1 + length]);
                end += 1 + length;
            }
        }
        if name == "SAVED" && path.is_empty() {
            return None;
        }
        Some((self.lookup(name, &path), end))
    }

    fn text(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut copied = 0;
        let mut i = 0;
        while let Some(offset) = text[i..].find('$') {
            let start = i + offset;
            match self.token(text, start) {
                Some((value, end)) => {
                    out.push_str(&text[copied..start]);
                    out.push_str(&value_text(&value));
                    copied = end;
                    i = end;
                }
                None => i = start + 1,
            }
        }
        out.push_str(&text[copied..]);
        out
    }

    fn value(&self, value: &Value) -> Value {
        match value {
            Value::String(text) => match self.token(text, 0) {
                Some((value, end)) if end == text.len() => value,
                _ => Value::String(self.text(text)),
            },
            Value::Array(items) => {
                Value::Array(items.iter().map(|item| self.value(item)).collect())
            }
            Value::Object(fields) => Value::Object(
                fields
                    .iter()
                    .map(|(key, item)| (key.clone(), self.value(item)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

fn walk(value: &Value, path: &[&str]) -> Value {
    let mut current = value;
    for segment in path {
        let next = match current {
            Value::Object(fields) => fields.get(*segment),
            Value::Array(items) => segment.parse::<usize>().ok().and_then(|i| items.get(i)),
            _ => None,
        };
        match next {
            Some(next) => current = next,
            None => return Value::Null,
        }
    }
    current.clone()
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// Appends to `<session>.log` in the fake home.
struct Trace {
    path: PathBuf,
    echo: bool,
}

impl Trace {
    fn line(&self, message: &str) {
        let line = format!(
            "{} [{}] {}\n",
            rfc3339(now_ms()),
            std::process::id(),
            message
        );
        if self.echo {
            eprint!("{line}");
        }
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// Writes Copilot-shaped JSONL events, one per line, flushed.
#[derive(Default)]
struct Out {
    parent: Option<String>,
}

impl Out {
    fn emit(&mut self, kind: &str, data: Value) {
        let id = Uuid::new_v4().to_string();
        let parent = self
            .parent
            .replace(id.clone())
            .map(Value::String)
            .unwrap_or(Value::Null);
        print_line(&format!(
            "{{\"type\":{},\"data\":{},\"id\":{},\"timestamp\":{},\"parentId\":{}}}",
            quoted(kind),
            data,
            quoted(&id),
            quoted(&rfc3339(now_ms())),
            parent
        ));
    }

    fn result(&mut self, session: &str, code: i32, elapsed: Duration) {
        let usage = json!({
            "premiumRequests": 0,
            "totalApiDurationMs": 0,
            "sessionDurationMs": elapsed.as_millis() as u64,
            "codeChanges": {"linesAdded": 0, "linesRemoved": 0, "filesModified": []}
        });
        print_line(&format!(
            "{{\"type\":\"result\",\"timestamp\":{},\"sessionId\":{},\"exitCode\":{},\"usage\":{}}}",
            quoted(&rfc3339(now_ms())),
            quoted(session),
            code,
            usage
        ));
    }
}

fn print_line(line: &str) {
    let stdout = std::io::stdout();
    let mut stdout = stdout.lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn quoted(text: &str) -> String {
    Value::String(text.to_string()).to_string()
}

/// Minimal MCP client over streamable HTTP (JSON or SSE replies).
struct Mcp {
    agent: ureq::Agent,
    server: String,
    url: String,
    headers: Vec<(String, String)>,
    /// Every server in the config (see `McpServer::all`).
    servers: Map<String, Value>,
    session: Option<String>,
    initialized: bool,
    next_id: u64,
    tools: Vec<String>,
    error: Option<String>,
}

impl Mcp {
    fn connect(spec: Option<&str>, trace: &Trace) -> Mcp {
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .http_status_as_error(false)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_global(Some(Duration::from_secs(120)))
            .build();
        let mut mcp = Mcp {
            agent: ureq::Agent::new_with_config(config),
            server: "krino".to_string(),
            url: String::new(),
            headers: Vec::new(),
            servers: Map::new(),
            session: None,
            initialized: false,
            next_id: 1,
            tools: Vec::new(),
            error: None,
        };
        match load_mcp_config(spec) {
            Ok(server) => {
                mcp.server = server.name;
                mcp.url = server.url;
                mcp.headers = server.headers;
                mcp.servers = server.all;
            }
            Err(error) => {
                trace.line(&format!("mcp config: {error}"));
                mcp.error = Some(error);
                return mcp;
            }
        }
        if let Err(error) = mcp.handshake(trace) {
            trace.line(&format!("mcp handshake failed: {error}"));
            mcp.error = Some(error);
        }
        mcp
    }

    fn handshake(&mut self, trace: &Trace) -> Result<(), String> {
        let params = json!({
            "protocolVersion": PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "krino-fake-agent", "version": env!("CARGO_PKG_VERSION")}
        });
        self.request("initialize", params, trace)?;
        self.initialized = true;
        self.notify("notifications/initialized", trace);
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let params = match &cursor {
                Some(cursor) => json!({ "cursor": cursor }),
                None => json!({}),
            };
            match self.request("tools/list", params, trace) {
                Ok(list) => {
                    let names = list
                        .get("tools")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten();
                    self.tools.extend(names.filter_map(|tool| {
                        tool.get("name").and_then(Value::as_str).map(String::from)
                    }));
                    cursor = list
                        .get("nextCursor")
                        .and_then(Value::as_str)
                        .map(String::from);
                    if cursor.is_none() {
                        break;
                    }
                }
                Err(error) => {
                    trace.line(&format!("tools/list: {error}"));
                    break;
                }
            }
        }
        Ok(())
    }

    fn post(&mut self, body: &Value, trace: &Trace) -> Result<(u16, String, String), String> {
        let text = body.to_string();
        trace.line(&format!("-> {}", clip(&text, TRACE_BYTES)));
        let mut request = self
            .agent
            .post(self.url.as_str())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        if let Some(session) = &self.session {
            request = request.header("Mcp-Session-Id", session.as_str());
        }
        if self.initialized {
            request = request.header("MCP-Protocol-Version", PROTOCOL_VERSION);
        }
        let mut response = request
            .send(text.as_str())
            .map_err(|e| format!("POST {} failed: {e}", self.url))?;
        let status = response.status().as_u16();
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(String::from)
        };
        let content_type = header("content-type").unwrap_or_default();
        if let Some(session) = header("mcp-session-id") {
            self.session = Some(session);
        }
        let reply = response
            .body_mut()
            .read_to_string()
            .map_err(|e| format!("reading the reply from {} failed: {e}", self.url))?;
        trace.line(&format!("<- {status} {}", clip(&reply, TRACE_BYTES)));
        Ok((status, content_type, reply))
    }

    fn request(&mut self, method: &str, params: Value, trace: &Trace) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let (status, content_type, reply) = self.post(&body, trace)?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "{method}: HTTP {status}: {}",
                clip(reply.trim(), 2000)
            ));
        }
        let message = find_response(&content_type, &reply, id).ok_or_else(|| {
            format!(
                "{method}: no JSON-RPC reply in: {}",
                clip(reply.trim(), 2000)
            )
        })?;
        if let Some(error) = message.get("error").filter(|error| !error.is_null()) {
            let code = error.get("code").map(value_text).unwrap_or_default();
            let text = error
                .get("message")
                .map(value_text)
                .unwrap_or_else(|| error.to_string());
            return Err(format!("{method}: MCP error {code}: {text}"));
        }
        message
            .get("result")
            .cloned()
            .ok_or_else(|| format!("{method}: the reply has no result: {message}"))
    }

    fn notify(&mut self, method: &str, trace: &Trace) {
        if let Err(error) = self.post(&json!({"jsonrpc": "2.0", "method": method}), trace) {
            trace.line(&format!("{method}: {error}"));
        }
    }

    /// Calls a tool: (success, result text).
    fn call_tool(&mut self, tool: &str, args: &Value, trace: &Trace) -> (bool, String) {
        if let Some(error) = &self.error {
            return (
                false,
                format!("MCP server '{}' is unavailable: {error}", self.server),
            );
        }
        match self.request(
            "tools/call",
            json!({"name": tool, "arguments": args}),
            trace,
        ) {
            Ok(result) => {
                let failed = result
                    .get("isError")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let mut parts: Vec<String> = result
                    .get("content")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .map(|item| {
                        item.get("text")
                            .map(value_text)
                            .unwrap_or_else(|| item.to_string())
                    })
                    .collect();
                if parts.is_empty() {
                    if let Some(structured) = result.get("structuredContent") {
                        parts.push(structured.to_string());
                    }
                }
                (!failed, parts.join("\n"))
            }
            Err(error) => (false, error),
        }
    }
}

/// The `krino` entry (or the first HTTP server) of an MCP config.
struct McpServer {
    name: String,
    url: String,
    headers: Vec<(String, String)>,
    /// Every server in the config, without `headers` and `env` (they may hold secrets).
    all: Map<String, Value>,
}

fn load_mcp_config(spec: Option<&str>) -> Result<McpServer, String> {
    let spec = spec.ok_or("no --additional-mcp-config was given")?;
    let text =
        match spec.strip_prefix('@') {
            Some(path) => fs::read_to_string(path)
                .map_err(|e| format!("cannot read MCP config {path}: {e}"))?,
            None if spec.trim_start().starts_with('{') => spec.to_string(),
            None => fs::read_to_string(spec)
                .map_err(|e| format!("cannot read MCP config {spec}: {e}"))?,
        };
    let config: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("the MCP config is not JSON: {e}"))?;
    let servers = config
        .get("mcpServers")
        .and_then(Value::as_object)
        .ok_or("the MCP config has no mcpServers")?;
    let (name, entry) = servers
        .get("krino")
        .map(|entry| ("krino", entry))
        .or_else(|| {
            servers
                .iter()
                .find(|(_, entry)| entry.get("url").is_some())
                .map(|(name, entry)| (name.as_str(), entry))
        })
        .ok_or("the MCP config has no HTTP server")?;
    let url = entry
        .get("url")
        .and_then(Value::as_str)
        .ok_or_else(|| format!("MCP server {name} has no url"))?;
    let headers = entry
        .get("headers")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), value_text(value)))
        .collect();
    let all = servers
        .iter()
        .map(|(name, entry)| {
            let mut entry = entry.clone();
            if let Some(fields) = entry.as_object_mut() {
                fields.remove("headers");
                fields.remove("env");
            }
            (name.clone(), entry)
        })
        .collect();
    Ok(McpServer {
        name: name.to_string(),
        url: url.to_string(),
        headers,
        all,
    })
}

/// The JSON-RPC reply with `id` in a JSON or SSE body (falls back to the first reply-shaped message).
fn find_response(content_type: &str, body: &str, id: u64) -> Option<Value> {
    let trimmed = body.trim();
    let mut messages = Vec::new();
    let sse = content_type.contains("text/event-stream")
        || ["event:", "data:", "id:", ":"]
            .iter()
            .any(|p| trimmed.starts_with(p));
    if sse {
        let mut data = String::new();
        for line in body.lines().chain(std::iter::once("")) {
            if line.is_empty() {
                if let Ok(message) = serde_json::from_str::<Value>(&data) {
                    messages.push(message);
                }
                data.clear();
            } else if let Some(rest) = line.strip_prefix("data:") {
                if !data.is_empty() {
                    data.push('\n');
                }
                data.push_str(rest.strip_prefix(' ').unwrap_or(rest));
            }
        }
    } else if let Ok(message) = serde_json::from_str::<Value>(trimmed) {
        messages.push(message);
    }
    let mut fallback = None;
    for message in messages.into_iter().flat_map(|message| match message {
        Value::Array(batch) => batch,
        single => vec![single],
    }) {
        let matches = match message.get("id") {
            Some(Value::Number(number)) => number.as_u64() == Some(id),
            Some(Value::String(text)) => *text == id.to_string(),
            _ => false,
        };
        if matches {
            return Some(message);
        }
        if fallback.is_none() && (message.get("result").is_some() || message.get("error").is_some())
        {
            fallback = Some(message);
        }
    }
    fallback
}

struct Agent {
    session: String,
    prompt: String,
    turn: usize,
    model: String,
    started: Instant,
    mem: Memory,
    mem_path: PathBuf,
    out: Out,
    trace: Trace,
    mcp: Mcp,
    last: Option<Last>,
    said: bool,
}

impl Agent {
    fn record(&mut self) -> &mut RunRecord {
        self.mem
            .runs
            .last_mut()
            .expect("the current run is recorded")
    }

    fn save(&self) {
        save_memory(&self.mem_path, &self.mem);
    }

    fn vars(&self) -> Vars<'_> {
        Vars {
            session: &self.session,
            prompt: &self.prompt,
            turn: self.turn,
            last: self.last.as_ref(),
            saved: &self.mem.saved,
        }
    }

    fn begin(&mut self, resume: bool, cwd: &str) {
        let now = rfc3339(now_ms());
        if resume {
            let data = json!({
                "sessionId": self.session,
                "resumeTime": now,
                "eventCount": 0,
                "selectedModel": self.model,
                "context": {"cwd": cwd}
            });
            self.out.emit("session.resume", data);
        } else {
            let data = json!({
                "sessionId": self.session,
                "version": 1,
                "producer": "krino-fake-agent",
                "copilotVersion": "1.0.115-fake",
                "startTime": now,
                "selectedModel": self.model,
                "context": {"cwd": cwd}
            });
            self.out.emit("session.start", data);
        }
        let prompt = self.prompt.clone();
        self.out.emit(
            "user.message",
            json!({"content": prompt, "attachments": []}),
        );
        self.out.emit(
            "assistant.turn_start",
            json!({"turnId": self.turn.to_string()}),
        );
    }

    fn say(&mut self, text: &str) {
        let data =
            json!({"messageId": Uuid::new_v4().to_string(), "content": text, "toolRequests": []});
        self.out.emit("assistant.message", data);
        self.said |= !text.is_empty();
        self.record().says.push(text.to_string());
        self.save();
    }

    fn call(&mut self, tool: &str, args: Value, save_as: Option<&str>) {
        let prefix = format!("{}-", self.mcp.server);
        let tool = tool.strip_prefix(&prefix).unwrap_or(tool).to_string();
        let full_name = format!("{}{}", prefix, tool);
        self.mem.call_seq += 1;
        let call_id = format!("call_{}", self.mem.call_seq);
        let turn_id = self.turn.to_string();
        let request = json!({"toolCallId": call_id, "name": full_name, "arguments": args, "type": "function"});
        let message = json!({"messageId": Uuid::new_v4().to_string(), "content": "", "toolRequests": [request]});
        self.out.emit("assistant.message", message);
        let start = json!({
            "toolCallId": call_id,
            "toolName": full_name,
            "arguments": args,
            "turnId": turn_id,
            "model": self.model,
            "toolTitle": tool,
            "mcpServerName": self.mcp.server,
            "mcpConfigServerName": self.mcp.server,
            "mcpTransport": "http",
            "mcpConfigSource": "additional",
            "mcpToolName": tool
        });
        self.out.emit("tool.execution_start", start);
        let sent_ms = now_ms();
        let (success, text) = self.mcp.call_tool(&tool, &args, &self.trace);
        let done_ms = now_ms();
        let mut complete = json!({
            "toolCallId": call_id,
            "turnId": turn_id,
            "model": self.model,
            "success": success,
            "result": {"content": text}
        });
        if !success {
            complete["error"] = json!({"message": text, "code": "failure"});
        }
        self.out.emit("tool.execution_complete", complete);
        let value = derive_value(&text);
        if let Some(name) = save_as {
            self.mem.saved.insert(name.to_string(), value.clone());
        }
        self.record().calls.push(CallRecord {
            tool_call_id: call_id,
            tool,
            args,
            sent_ms,
            done_ms,
            success,
            result: clip(&text, KEPT_RESULT_BYTES),
        });
        self.last = Some(Last {
            text,
            value,
            success,
        });
        self.save();
    }

    fn sleep(&mut self, ms: u64) {
        let record = self.record();
        record.phase = "sleeping".to_string();
        record.sleep_until_ms = Some(now_ms() + ms);
        self.save();
        std::thread::sleep(Duration::from_millis(ms));
        let record = self.record();
        record.phase = "working".to_string();
        record.sleep_until_ms = None;
        self.save();
    }

    fn await_file(&mut self, marker: &str, timeout_ms: u64) -> Result<(), String> {
        let path = fake_home().join(marker);
        let record = self.record();
        record.phase = format!("waiting:{marker}");
        record.sleep_until_ms = Some(now_ms() + timeout_ms);
        self.save();
        let started = Instant::now();
        while !path.is_file() {
            if started.elapsed() >= Duration::from_millis(timeout_ms) {
                return Err(format!("timed out waiting for fixture marker {marker}"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let record = self.record();
        record.phase = "working".to_string();
        record.sleep_until_ms = None;
        self.save();
        Ok(())
    }

    fn say_env(&mut self) {
        let lines: Vec<String> = env_snapshot()
            .into_iter()
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        let text = if lines.is_empty() {
            "env: (none)".to_string()
        } else {
            format!("env:\n{}", lines.join("\n"))
        };
        self.say(&text);
    }

    fn default_turn(&mut self, task: Option<&Value>) {
        match task {
            Some(task) => {
                let title = task
                    .get("title")
                    .map(value_text)
                    .unwrap_or_else(|| "task".to_string());
                let result = format!("fake: done {title}");
                self.call("complete_task", json!({ "result": result }), None);
                self.say(&result);
            }
            None => self.say("fake: ok"),
        }
    }

    /// Ends the run: a clean end closes the turn and goes idle; `exit` and script errors stop at once.
    fn finish(&mut self, code: i32, clean: bool) -> i32 {
        if clean && !self.said {
            let text = format!("fake: turn {} finished", self.turn);
            self.say(&text);
        }
        self.out.emit(
            "assistant.turn_end",
            json!({"turnId": self.turn.to_string()}),
        );
        if clean {
            self.out.emit("assistant.idle", json!({}));
        }
        let session = self.session.clone();
        self.out.result(&session, code, self.started.elapsed());
        let now = now_ms();
        let record = self.record();
        record.status = if clean { "finished" } else { "exited" }.to_string();
        record.phase = "done".to_string();
        record.exit_code = Some(code);
        record.ended_ms = Some(now);
        record.ended_at = Some(rfc3339(now));
        self.save();
        code
    }
}

fn run(cli: Cli) -> i32 {
    let started = Instant::now();
    let session = [&cli.session_id, &cli.resume]
        .into_iter()
        .flatten()
        .find(|id| !id.is_empty())
        .cloned()
        .unwrap_or_else(|| Uuid::new_v4().to_string());
    if let Some(dir) = cli.cwd.as_deref() {
        let _ = std::env::set_current_dir(dir);
    }
    let cwd = cli.cwd.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .map(|dir| dir.display().to_string())
            .unwrap_or_default()
    });
    let home = fake_home();
    let _ = fs::create_dir_all(&home);
    let file = safe_file_name(&session);
    let mem_path = home.join(format!("{file}.json"));
    let trace = Trace {
        path: home.join(format!("{file}.log")),
        echo: std::env::var_os("KRINO_FAKE_DEBUG").is_some_and(|v| !v.is_empty()),
    };
    let model = cli.model.clone().unwrap_or_else(|| "fake".to_string());
    let resume = mem_path.exists();
    trace.line(&format!("start resume={resume} argv={:?}", cli.argv));

    let Some(prompt) = cli.prompt.clone() else {
        // Interactive jump-in (`copilot --resume <id>`): nothing is scripted for it.
        let mut out = Out::default();
        let kind = if resume {
            "session.resume"
        } else {
            "session.start"
        };
        out.emit(
            kind,
            json!({"sessionId": session, "selectedModel": model, "context": {"cwd": cwd}}),
        );
        let text = "fake: interactive mode is not scripted; nothing to do";
        out.emit(
            "assistant.message",
            json!({"messageId": Uuid::new_v4().to_string(), "content": text, "toolRequests": []}),
        );
        out.emit("assistant.idle", json!({}));
        out.result(&session, 0, started.elapsed());
        return 0;
    };

    let mut mem = if resume {
        load_memory(&mem_path, &trace)
    } else {
        Memory::default()
    };
    mem.session_id = session.clone();
    let turn = mem.turns;
    let earlier_prompts = mem.prompts.clone();
    let now = now_ms();
    mem.turns += 1;
    mem.prompts.push(prompt.clone());
    mem.runs.push(RunRecord {
        turn,
        resume,
        pid: std::process::id(),
        status: "running".to_string(),
        phase: "starting".to_string(),
        started_at: rfc3339(now),
        started_ms: now,
        prompt: prompt.clone(),
        argv: cli.argv.clone(),
        launcher: cli.launcher.clone(),
        cwd: cwd.clone(),
        name: cli.name.clone(),
        model: cli.model.clone(),
        output_format: cli.output_format.clone(),
        permissions: cli.permissions.clone(),
        ignored_args: cli.ignored.clone(),
        env: env_snapshot(),
        ..RunRecord::default()
    });
    save_memory(&mem_path, &mem);

    let mcp = Mcp::connect(cli.mcp_config.as_deref(), &trace);
    let mut agent = Agent {
        session,
        prompt,
        turn,
        model,
        started,
        mem,
        mem_path,
        out: Out::default(),
        trace,
        mcp,
        last: None,
        said: false,
    };
    let (url, servers, tools, error) = (
        agent.mcp.url.clone(),
        agent.mcp.servers.clone(),
        agent.mcp.tools.clone(),
        agent.mcp.error.clone(),
    );
    let record = agent.record();
    record.mcp_url = Some(url).filter(|url| !url.is_empty());
    record.mcp_servers = servers;
    record.mcp_tools = tools;
    record.mcp_error = error;
    record.phase = "working".to_string();
    agent.save();

    agent.begin(resume, &cwd);
    agent.call("state", json!({}), None);
    // 0.2 calls the task a mission.
    let task = agent
        .last
        .as_ref()
        .and_then(|last| last.value.get("mission").or_else(|| last.value.get("task")))
        .filter(|task| task.is_object())
        .cloned();

    let mut sources = Vec::new();
    if let Some(brief) = task
        .as_ref()
        .and_then(|task| task.get("brief"))
        .and_then(Value::as_str)
    {
        sources.push(("task.brief".to_string(), brief.to_string()));
    }
    sources.push(("prompt".to_string(), agent.prompt.clone()));
    for (index, earlier) in earlier_prompts.into_iter().enumerate() {
        sources.push((format!("prompt of run {index}"), earlier));
    }
    let script = sources
        .iter()
        .find_map(|(source, text)| fake_line(text).map(|line| (source.clone(), line.to_string())));

    let actions = match script {
        None => None,
        Some((source, line)) => {
            agent.record().script_source = Some(source.clone());
            match script_turn(&line, turn) {
                Ok(actions) => actions,
                Err(error) => {
                    agent.say(&format!("fake: bad FAKE script in {source}: {error}"));
                    return agent.finish(SCRIPT_ERROR_EXIT, false);
                }
            }
        }
    };
    let Some(actions) = actions else {
        agent.default_turn(task.as_ref());
        return agent.finish(0, true);
    };
    for action in actions {
        match action {
            Action::Call { tool, args, save } => {
                let args = agent.vars().value(&args);
                agent.call(&tool, args, save.as_deref());
            }
            Action::Say(text) => {
                let text = agent.vars().text(&text);
                agent.say(&text);
            }
            Action::Sleep(ms) => agent.sleep(ms),
            Action::AwaitFile { marker, timeout_ms } => {
                if let Err(error) = agent.await_file(&marker, timeout_ms) {
                    agent.say(&format!("fake: {error}"));
                    return agent.finish(SCRIPT_ERROR_EXIT, false);
                }
            }
            Action::SayEnv => agent.say_env(),
            Action::Exit(code) => return agent.finish(code, false),
        }
    }
    agent.finish(0, true)
}

fn fake_home() -> PathBuf {
    match std::env::var_os("KRINO_FAKE_HOME") {
        Some(home) if !home.is_empty() => PathBuf::from(home),
        _ => std::env::temp_dir().join("krino-fake-home"),
    }
}

fn safe_file_name(session: &str) -> String {
    let name: String = session
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() {
        "session".to_string()
    } else {
        name
    }
}

fn env_snapshot() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(key, value)| {
            let key = key.to_string_lossy().into_owned();
            let upper = key.to_ascii_uppercase();
            (upper.starts_with("KRINO_FAKE_")
                || upper.starts_with("CUSTOM_LOOP_")
                || upper == "COPILOT_SKILLS_DIRS"
                || upper == "COPILOT_CUSTOM_INSTRUCTIONS_DIRS")
                .then(|| (key, value.to_string_lossy().into_owned()))
        })
        .collect()
}

fn load_memory(path: &Path, trace: &Trace) -> Memory {
    for attempt in 0..20 {
        match fs::read_to_string(path).map(|text| serde_json::from_str::<Memory>(&text)) {
            Ok(Ok(memory)) => return memory,
            Ok(Err(error)) if attempt == 19 => {
                trace.line(&format!("memory {} is unreadable: {error}", path.display()))
            }
            Err(error) if attempt == 19 => {
                trace.line(&format!("memory {} is unreadable: {error}", path.display()))
            }
            _ => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    Memory::default()
}

/// Writes the memory atomically; readers may hold the file open briefly, so the rename is retried.
fn save_memory(path: &Path, memory: &Memory) {
    let Ok(text) = serde_json::to_string_pretty(memory) else {
        return;
    };
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    if fs::write(&temporary, &text).is_ok() {
        for _ in 0..40 {
            if fs::rename(&temporary, path).is_ok() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = fs::remove_file(&temporary);
    }
    let _ = fs::write(path, text);
}

fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}... [{} more bytes]", &text[..end], text.len() - end)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or_default()
}

/// RFC 3339 UTC with milliseconds, e.g. `2026-11-24T22:36:31.371Z`.
fn rfc3339(ms: u64) -> String {
    let seconds = ms / 1000;
    let (days, of_day) = ((seconds / 86_400) as i64, seconds % 86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        of_day / 3600,
        of_day % 3600 / 60,
        of_day % 60,
        ms % 1000
    )
}

/// Days since 1970-01-01 to (year, month, day), after Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}
