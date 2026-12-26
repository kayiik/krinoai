//! Agent-facing MCP server: JSON-RPC 2.0 over HTTP POST, one server named `krino`.
mod tools;

use crate::{
    app::{App, Bound, Shared},
    store::*,
    util::*,
};
use serde_json::{json, Value};

enum Out {
    Json(Value),
    Text(String),
}

fn tool_error(e: Error) -> Value {
    json!({"content":[{"type":"text","text":format!("{}: {}", e.code, e.message)}],"isError":true})
}

/// The agent a session runs as.
fn agent_of(app: &App, s: &SessionRow) -> Option<AgentRow> {
    s.agent_id.as_deref().and_then(|a| app.store.agent(a).ok())
}

/// Whether a session is the Krino assistant's own conversation, which alone gets the `api` tool.
fn is_assistant_conversation(app: &App, s: &SessionRow) -> bool {
    agent_of(app, s).is_some_and(|a| a.is_assistant()) && app.store.assistant_session().ok().flatten().as_deref() == Some(s.id.as_str())
}

fn assistant_bound(app: &App, bound: &Bound) -> bool {
    match bound {
        Bound::Session(id) | Bound::Native { session:id, .. } => app.store.session(id).is_ok_and(|s| is_assistant_conversation(app, &s)),
        Bound::Operator { .. } => true,
        Bound::Relay { .. } => false,
        Bound::Wire => false,
    }
}

fn bound_host_tools(app: &App, bound: &Bound) -> Vec<String> {
    match bound {
        Bound::Session(id) | Bound::Native { session:id, .. } => app.store.session(id).and_then(|s| app.store.session_host_tools(&s)).unwrap_or_default(),
        Bound::Wire => HOST_TOOLS.iter().map(|t| (*t).to_owned()).collect(),
        Bound::Operator { .. } | Bound::Relay { .. } => vec![],
    }
}

/// The relay never receives a desk token. Only these worker tools are
/// offered to a remote child; operator, host and registration tools are
/// denied even if the configured agent changes during the turn.
const RELAY_WORKER_TOOLS: &[&str] = &[
    "state", "update", "delegate", "message", "messages", "report", "claim", "release",
    "publish_questions", "read_answers", "settle_questions", "withdraw_question",
    "set_attention", "clear_attention",
];

/// Every tool name Krino itself defines. Audit receipts for denied
/// worker calls may name the tool only when it is one of these: the
/// requested name is worker-controlled, so anything else (arbitrary
/// text, other-project names, very long strings) is logged as
/// `unknown` and never reaches the desk audit log verbatim.
const KNOWN_TOOLS: &[&str] = &[
    "state", "start_session", "delegate", "take_mission", "update", "report", "handoff",
    "claim", "release", "message", "messages", "remember", "recall",
    "create_session", "list_sessions", "get_session", "get_session_output", "delete_session",
    "set_attention", "clear_attention", "list_schedules", "set_schedule", "remove_schedule",
    "get_workflow", "update_progress", "publish_questions", "read_answers",
    "settle_questions", "withdraw_question", "request_approval", "read_approval", "api",
];

fn audit_tool_name(name: &str) -> &str {
    if KNOWN_TOOLS.contains(&name) { name } else { "unknown" }
}

pub(crate) fn handle_relay_worker(
    app: &Shared, session: &str, run: i64, project: i64, request: Value,
) -> Result<Value> {
    let task = {
        let db = app.store.db();
        Store::check_native_run_in(&db, session, run)?;
        let me = Store::session_in(&db, session)?;
        let runtime = Store::runtime_in(&db, &me.tool)?;
        let task = Store::call_task_in(&db, &me, Some(run), None)?;
        let active: bool = db.query_row(
            "SELECT activated_at IS NOT NULL AND task_id IS ?2 FROM runs WHERE id=?1",
            rusqlite::params![run, me.task_id], |r| r.get(0),
        )?;
        if !active || runtime.driver != "relay" || !runtime.worker_tools()
            || me.state == "stopped" || Store::is_assistant_session_in(&db, &me)?
            || task.as_ref().map_or(me.workspace_id, |t| t.workspace_id) != project
            || task.as_ref().is_some_and(|t| t.owner_session.as_deref() != Some(session)) {
            // Denied worker calls leave an audit receipt (#16). Known
            // tool name only — never arguments, which may name other
            // projects, and never the raw worker-supplied name. A
            // failed audit write never turns a denial into an allow.
            let name = audit_tool_name(request["params"]["name"].as_str().unwrap_or_default());
            let _ = Store::audit_in(&db, session, "worker.denied", session,
                &format!("run {run} project {project}: authorization no longer matches ({name})"));
            return Err(conflict("RUN_CHANGED", "Worker authorization no longer matches this run"));
        }
        task.map(|t| t.id)
    };
    let method = request["method"].as_str().unwrap_or_default();
    if method == "tools/call" {
        let name = request["params"]["name"].as_str().unwrap_or_default();
        let args = &request["params"]["arguments"];
        let wrong_task = |id: &Value| parse_task_ref(id).ok().is_none_or(|id| Some(id) != task);
        if !RELAY_WORKER_TOOLS.contains(&name)
            || args.get("session").is_some_and(|id| id != session)
            || mission_arg(args).is_some_and(wrong_task)
            || args.get("parent").is_some_and(|id| !id.is_null() && wrong_task(id))
            || ["project", "workspace", "project_id", "workspace_id", "run_id", "session_id"].iter().any(|k| args.get(k).is_some()) {
            let denied = Error::new(403, "NOT_ALLOWED", "This worker can only use authorized tools for its current mission and project");
            let _ = app.store.audit(session, "worker.denied", session,
                &format!("run {run} project {project}: out-of-scope tool call ({})", audit_tool_name(name)));
            return Ok(json!({"jsonrpc":"2.0","id":request["id"],"result":tool_error(denied)}));
        }
    }
    let list = method == "tools/list";
    let tool_name = if method == "tools/call" {
        request["params"]["name"].as_str().unwrap_or_default().to_owned()
    } else {
        String::new()
    };
    let bound = Bound::Native { session: session.to_owned(), run };
    let mut result = handle(app, bound, request).ok_or_else(|| bad("Missing worker request id"))?;
    // Denials raised downstream (cross-project message/delegate)
    // get the same receipt; ordinary tool errors do not.
    if !tool_name.is_empty() && result["result"]["isError"] == json!(true) {
        let text = result["result"]["content"][0]["text"].as_str().unwrap_or_default();
        let code = text.split(':').next().unwrap_or_default();
        if matches!(code, "NOT_ALLOWED" | "NOT_YOURS" | "ADDON_REQUIRED") {
            let _ = app.store.audit(session, "worker.denied", session,
                &format!("run {run} project {project}: {code} tool call ({})", audit_tool_name(&tool_name)));
        }
    }
    if list {
        if let Some(tools) = result["result"]["tools"].as_array_mut() {
            tools.retain(|t| t["name"].as_str().is_some_and(|name| RELAY_WORKER_TOOLS.contains(&name)));
            for tool in tools {
                if let Some(props) = tool["inputSchema"]["properties"].as_object_mut() {
                    props.remove("session");
                }
            }
        }
    }
    Ok(result)
}

/// Handle one JSON-RPC message. `None` means a notification (HTTP 202).
pub fn handle(app: &Shared, bound: Bound, request: Value) -> Option<Value> {
    let id = request.get("id").cloned();
    let method = request.get("method").and_then(Value::as_str).unwrap_or("");
    let id = id?; // notifications have no id
    let err = |code: i64, msg: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}});
    if request.get("jsonrpc") != Some(&json!("2.0")) {
        return Some(err(-32600, "Invalid request"));
    }
    let params = request.get("params").cloned().unwrap_or(json!({}));
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or("");
            let version = match asked {
                "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => asked,
                _ => "2025-06-18",
            };
            let names = match app.store.settings() {
                Ok(settings) => settings.names(),
                Err(error) => return Some(err(-32603, &error.message)),
            };
            json!({"protocolVersion": version, "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": MCP_NAME, "version": env!("CARGO_PKG_VERSION")}, "instructions": tools::instructions(&names)})
        }
        "ping" => json!({}),
        "tools/list" => {
            let names = match app.store.settings() {
                Ok(settings) => settings.names(),
                Err(error) => return Some(err(-32603, &error.message)),
            };
            tools::definitions(&names, assistant_bound(app, &bound), &bound_host_tools(app, &bound))
        },
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or("").to_owned();
            let args = params.get("arguments").cloned().filter(Value::is_object).unwrap_or(json!({}));
            let caller = match admit(app, &bound, &name, &args) {
                Ok(caller) => caller,
                Err(e) => return Some(json!({"jsonrpc":"2.0","id":id,"result":tool_error(e)})),
            };
            let settings = match app.store.settings() {
                Ok(settings) => settings,
                Err(error) => return Some(err(-32603, &error.message)),
            };
            match call(app, &bound, caller, &name, &args, &settings) {
                Ok((caller, out)) => {
                    let mut extra = vec![];
                    let mut text = match out {
                        Out::Json(v) => v,
                        Out::Text(t) => Value::String(t),
                    };
                    if text.get("inbox").is_some() {
                        text["inbox"] = json!([]);
                    }
                    if let Some(c) = caller {
                        let run = match &bound {
                            Bound::Native { session, run } if session == &c => Some(*run),
                            _ => None,
                        };
                        if let Ok((mail, msgs)) = app.runner.take_tool_messages(&c, run) {
                            if name == "messages" {
                                text["messages"] = json!(mail);
                            } else if text.get("inbox").is_some() {
                                text["inbox"] = json!(mail);
                            } else if !mail.is_empty() {
                                text = match text {
                                    Value::String(t) => Value::String(format!("{t}\nMessages from your team:\n{}", json!(mail))),
                                    mut v if v.is_object() => {
                                        v["agent_messages"] = json!(mail);
                                        v
                                    }
                                    v => {
                                        extra.push(json!({"type":"text","text":json!({"agent_messages":mail}).to_string()}));
                                        v
                                    }
                                };
                            }
                            if !msgs.is_empty() {
                                let _ = app.store.add_event(Some(&c), None, json!({"type": "CUSTOM", "name": "krino.delivered", "value": {"via": "tool", "messages": msgs}}));
                                text = match text {
                                    Value::String(t) => {
                                        let op = settings.names().quoted_operator();
                                        Value::String(format!("{t}\n{}", msgs.iter().map(|m| format!("Message from {op}: {m}")).collect::<Vec<_>>().join("\n")))
                                    }
                                    mut v => {
                                        if v.is_object() {
                                            v["operator_messages"] = json!(msgs);
                                            v
                                        } else {
                                            extra.push(json!({"type":"text","text":json!({"operator_messages":msgs}).to_string()}));
                                            v
                                        }
                                    }
                                };
                            }
                        }
                    }
                    let t = match text {
                        Value::String(t) => t,
                        v => v.to_string(),
                    };
                    let mut content = vec![json!({"type":"text","text":t})];
                    content.extend(extra);
                    json!({"content": content, "isError": false})
                }
                Err(e) => tool_error(e),
            }
        }
        _ => return Some(err(-32601, "Method not found")),
    };
    Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

fn parse_task_ref(v: &Value) -> Result<i64> {
    match v {
        Value::Number(n) => n.as_i64().ok_or_else(|| bad("mission must be an id")),
        Value::String(s) => s
            .trim()
            .trim_start_matches(['T', 't'])
            .trim_start_matches('-')
            .parse()
            .map_err(|_| bad(format!("{s} is not a mission id or code"))),
        _ => Err(bad("mission must be an id or a code like T-12")),
    }
}

/// The mission a call names (`mission`, or `task` from 0.1).
fn mission_arg(args: &Value) -> Option<&Value> {
    args.get("mission").filter(|v| !v.is_null()).or_else(|| args.get("task").filter(|v| !v.is_null()))
}

fn task_of(app: &App, me: &SessionRow, args: &Value, native_run: Option<i64>) -> Result<i64> {
    app.store.call_task(me, native_run, mission_arg(args).map(parse_task_ref).transpose()?)?
        .map(|t| t.id).ok_or_else(|| bad("You have no current mission; pass mission"))
}

/// A session queued to start or resume counts as active.
fn host_status(s: &SessionRow) -> (&'static str, Option<&'static str>) {
    if s.pending_kind.is_some() && s.state != "stopped" && s.origin == "launched" {
        return ("active", Some("active"));
    }
    s.host_status()
}

fn session_brief(app: &App, s: &SessionRow) -> Value {
    let (status, reason) = host_status(s);
    let mut v = json!({"id": s.id, "name": s.name, "status": status, "link": app.link(&s.id),
        "created_at": rfc3339(s.created_at), "state_changed_at": rfc3339(s.updated_at)});
    if let Some(r) = reason {
        v["waiting_reason"] = json!(r);
    }
    v
}

fn event(app: &App, session: &str, name: &str, value: Value) {
    let _ = app
        .store
        .add_event(Some(session), None, json!({"type": "CUSTOM", "name": name, "value": value}));
}

/// Agents may only touch schedules that agents made; the operator's own schedules are theirs.
fn agent_schedule(s: &ScheduleRow) -> Result<()> {
    if s.made_by.as_deref() == Some("agent") {
        Ok(())
    } else {
        Err(Error::new(404, "NOT_YOURS", "That schedule belongs to the operator."))
    }
}

/// Environment variables an agent may give a schedule (see `agent_env_allowed`).
fn check_schedule_env(spec: &Value) -> Result<()> {
    let Some(env) = spec.get("env") else { return Ok(()) };
    let env = env.as_object().ok_or_else(|| bad("schedule env must be an object of strings"))?;
    if env.len() > 16 {
        return Err(bad("schedule env allows at most 16 variables"));
    }
    for (k, v) in env {
        if !crate::store::agent_env_allowed(k) {
            return Err(bad(format!("schedule env may not set {k}")));
        }
        if !v.as_str().is_some_and(|s| s.len() <= 512) {
            return Err(bad(format!("schedule env {k} must be a string of at most 512 characters")));
        }
    }
    Ok(())
}

/// Admission is read-only. Only a new wire registration or operator steering call has no caller session.
fn admit(app: &Shared, bound: &Bound, name: &str, args: &Value) -> Result<Option<SessionRow>> {
    let store = &app.store;
    if matches!(bound, Bound::Relay { .. }) {
        return Err(Error::new(403, "NOT_ALLOWED", "A relay key cannot call MCP tools; it only receives launches and reports run status over the relay channel."));
    }
    if matches!(bound, Bound::Operator { .. }) {
        if name == "api" {
            return Ok(None);
        }
        return Err(bad("With an operator MCP key, call the `api` tool (for example GET /api/desk, POST /api/tasks, POST /api/sessions/{id}/message)."));
    }
    if name == "start_session" {
        if *bound != Bound::Wire {
            return Err(bad("Krino already started this session; call krino-state"));
        }
        req_str(args, "workspace")?;
        return Ok(None);
    }
    let caller = match bound {
        Bound::Session(id) | Bound::Native { session:id, .. } => id.as_str(),
        Bound::Wire => {
            let given = str_arg(args, "session")
                .ok_or_else(|| bad("Call krino-start_session first, then pass its \"session\" value on every Krino call"))?;
            let (id, key) = given.split_once(':').unwrap_or((given, ""));
            let expected = store.meta(&format!("wired:{id}"))?;
            if key.is_empty() || expected.as_deref() != Some(sha256_hex(key).as_str()) {
                return Err(Error::new(403, "NOT_YOURS", "Unknown session; call krino-start_session and use the session value it returns"));
            }
            id
        }
        Bound::Operator { .. } | Bound::Relay { .. } => unreachable!(),
    };
    let me = store.session(caller)?;
    if me.state == "stopped" {
        return Err(Error::new(410, "SESSION_STOPPED", "The operator stopped this session. End your turn."));
    }
    Ok(Some(me))
}

fn call(app: &Shared, bound: &Bound, caller: Option<SessionRow>, name: &str, args: &Value, settings: &Settings) -> Result<(Option<String>, Out)> {
    let store = &app.store;
    if let Bound::Operator { key_id, label } = bound {
        if name == "api" {
            let raw_method = args.get("method").and_then(Value::as_str);
            let raw_path = args.get("path").and_then(Value::as_str);
            let method = req_str(args, "method")?;
            let path = req_str(args, "path")?;
            let body = args.get("body").filter(|v| !v.is_null());
            let (status, resp) = if raw_method == Some("POST") && raw_path == Some("/api/assistant/message") {
                crate::web::operator_assistant_message(app, key_id, body)?
            } else {
                crate::web::operator_call(app, method, path, body)?
            };
            // Mutations carry the client label into the hash-chained audit log, so two CLIs
            // sharing one desk can be told apart after the fact.
            if !method.eq_ignore_ascii_case("GET") {
                let _ = store.audit(&format!("operator:{label}"), "mcp.api", path, "Operator API call over MCP");
            }
            return Ok((None, Out::Json(json!({"status": status, "body": resp}))));
        }
    }
    let Some(me) = caller else {
        let ws = req_str(args, "workspace")?;
        let tool = match str_arg(args, "tool") {
            // Any runtime the desk knows can host a wired session; an unknown id keeps the
            // historical "other" marker instead of inventing a row.
            Some(t) if store.runtime(t).is_ok() => t.to_owned(),
            _ => "other".to_owned(),
        };
        let s = store.create_session(NewSession {
            name: str_arg(args, "name").unwrap_or("Connected session").to_owned(),
            workspace: ws.to_owned(),
            origin: "wired",
            tool,
            permissions: "guarded".into(),
            ..Default::default()
        })?;
        store.set_state(&s.id, "running", None)?;
        // The shared wire token only registers; each wired session gets its own secret.
        let key = token();
        if let Err(e) = store.register_wired(&s.id, &sha256_hex(&key)) {
            let _ = store.set_state(&s.id, "stopped", None);
            return Err(e);
        }
        let mut st = store.agent_state(&s.id, None)?;
        st["session"] = json!(format!("{}:{key}", s.id));
        st["note"] = json!("Pass this exact \"session\" value on every Krino call.");
        return Ok((Some(s.id), Out::Json(st)));
    };
    if *bound == Bound::Wire {
        store.touch(&me.id)?;
    }
    let native_run = match bound { Bound::Native { run, .. } => Some(*run), _ => None };
    let out = dispatch(app, &me, name, args, native_run, settings)?;
    Ok((Some(me.id), out))
}

fn dispatch(app: &Shared, me: &SessionRow, name: &str, args: &Value, native_run: Option<i64>, settings: &Settings) -> Result<Out> {
    let store = &app.store;
    let mine = agent_of(app, me);
    let assistant = mine.as_ref().is_some_and(AgentRow::is_assistant);
    let task = store.call_task(me, native_run, None)?;
    let (project_id, project) = task.as_ref().map(|t| (t.workspace_id, t.workspace.clone()))
        .unwrap_or((me.workspace_id, me.workspace.clone()));
    if HOST_TOOLS.contains(&name) && !store.session_host_tools(me)?.iter().any(|t| t == name) {
        return Err(Error::new(403, "ADDON_REQUIRED", "This tool needs an attached add-on that grants it."));
    }
    Ok(match name {
        "state" => Out::Json(store.agent_state_for_run(&me.id, native_run, mission_arg(args).map(parse_task_ref).transpose()?)?),
        "request_approval" => {
            if assistant {
                return Err(Error::new(403, "NOT_ALLOWED", "Only ordinary agents can request launch approvals"));
            }
            let kind = req_str(args, "kind")?;
            if !["dir_access", "git_push", "external_publish"].contains(&kind) {
                return Err(bad("kind must be dir_access, git_push or external_publish"));
            }
            let minutes = args.get("minutes").map(|v| v.as_i64().ok_or_else(|| bad("minutes must be an integer"))).transpose()?;
            let approval = store.request_approval(NewApproval {
                scope_kind:kind.into(), target:req_str(args, "target")?.into(), reason:req_str(args, "reason")?.into(),
                session_id:Some(me.id.clone()), task_id:task.as_ref().map(|t| t.id),
                workspace_id:Some(project_id), agent_id:me.agent_id.clone(), minutes,
            })?;
            Out::Json(json!({"approval_id":approval.id,"status":"pending","next":"end_turn"}))
        }
        "read_approval" => {
            if assistant {return Err(Error::new(403,"NOT_ALLOWED","Use the authenticated operator receipt API"));}
            Out::Json(json!({"approval":store.requester_approval(&me.id,native_run,req_str(args,"approval_id")?)?}))
        }

        // ---- missions ----
        "delegate" => {
            if assistant {
                return Err(bad("Give missions with krino-api: POST /api/missions with the agent that should do it"));
            }
            let items = args
                .get("missions")
                .or_else(|| args.get("tasks"))
                .and_then(Value::as_array)
                .ok_or_else(|| bad("missions must be an array"))?;
            let parent = match args.get("parent") {
                Some(v) if !v.is_null() => Some(parse_task_ref(v)?),
                _ => task.as_ref().map(|t| t.id),
            };
            let default_auto = me.origin == "launched";
            let delegated_tool = me.tool.clone();
            let mut batch = vec![];
            for it in items {
                let mut deps = vec![];
                for d in it["depends_on"].as_array().cloned().unwrap_or_default() {
                    deps.push(match &d {
                        Value::String(s) if s.trim().starts_with('#') => DepRef::Index(
                            s.trim()[1..].parse().map_err(|_| bad(format!("{s} is not like #1")))?,
                        ),
                        other => DepRef::Id(parse_task_ref(other)?),
                    });
                }
                // A mission runs as the agent named, else as the delegating agent.
                let agent = match str_arg(it, "agent").map(str::trim).filter(|a| !a.is_empty()) {
                    Some(n) => Some(store.agent(n)?),
                    None => mine.clone(),
                };
                if str_arg(it, "workspace").is_some_and(|path| path != project)
                    || agent.as_ref().and_then(|a| a.workspace_id).is_some_and(|ws| ws != project_id)
                    || parent.is_some_and(|id| !store.task(id).is_ok_and(|t| t.workspace_id == project_id))
                    || deps.iter().any(|d| matches!(d, DepRef::Id(id) if !store.task(*id).is_ok_and(|t| t.workspace_id == project_id))) {
                    return Err(Error::new(403, "NOT_ALLOWED", "Delegation must stay in this project"));
                }
                let (tool, model, wanted) = match &agent {
                    Some(a) => (None, str_arg(it, "model").map(str::to_owned), str_arg(it, "permissions").unwrap_or(&a.permissions).to_owned()),
                    None => (
                        Some(delegated_tool.clone()),
                        str_arg(it, "model").map(str::to_owned).or(me.model.clone()),
                        str_arg(it, "permissions").unwrap_or(&me.permissions).to_owned(),
                    ),
                };
                if let Some(value) = it.get("permissions") {
                    if !value.is_string() { return Err(bad("permissions must be a string")); }
                    check_permissions(&wanted)?;
                    if narrower(&wanted,&me.permissions) != wanted
                        || agent.as_ref().is_some_and(|a| narrower(&wanted,&a.permissions) != wanted) {
                        return Err(bad("Delegation cannot widen permissions"));
                    }
                }
                if ["extra_addons","tool","allowed_dirs"].iter().any(|key| it.get(key).is_some()) {
                    return Err(bad("Delegation cannot attach add-ons, select harnesses or grant directories"));
                }
                batch.push(NewTask {
                    inherited_fields: (if tool.is_some() { INHERITED_TOOL } else { 0 })
                        | (if it.get("model").is_none() && model.is_some() { INHERITED_MODEL } else { 0 })
                        | (if it.get("permissions").is_none() { INHERITED_PERMISSIONS } else { 0 }),
                    stance: serde_json::from_value(it["stance"].clone())?,
                    extra_addons: vec![],
                    workspace: str_arg(it, "workspace").unwrap_or(&project).to_owned(),
                    title: str_arg(it, "title").unwrap_or("").to_owned(),
                    brief: it["brief"].as_str().unwrap_or("").to_owned(),
                    priority: str_arg(it, "priority").unwrap_or("p2").to_owned(),
                    parent_id: parent,
                    auto: it["auto"].as_bool().unwrap_or(default_auto),
                    requires_worker_tools: task.as_ref().is_some_and(|t| t.requires_worker_tools)
                        || it.get("requires_worker_tools").map(|v| v.as_bool()
                            .ok_or_else(|| bad("requires_worker_tools must be a boolean"))).transpose()?.unwrap_or(false),
                    tool,
                    model,
                    // Delegation never widens what the caller may do.
                    permissions: Some(narrower(&wanted, &me.permissions)),
                    depends_on: deps,
                    created_by: me.id.clone(),
                    isolation: str_arg(it, "isolation").map(str::to_owned),
                    agent_id: agent.map(|a| a.id),
                    done_when: str_arg(it, "done_when").map(str::to_owned),
                    origin: Some("agent".into()),
                    revises_task_id: None,
                    // Slice 3.7: a delegated task is owned by an agent,
                    // with no human-task due date.
                    owner_kind: Some("agent".into()),
                    due_at: None,
                    on_overdue: None,
                    // Multi-user: delegation never assigns a person.
                    assigned_to: None,
                    // Slice 3.8: no declared completion criteria.
                    criteria: None,
                    // Delegation never carries a connection: the
                    // operator grants connections to agents, and a
                    // delegated task resolves its agent's grant.
                    connection_id: None,
                });
            }
            let made = store.create_tasks(batch)?;
            let created: Vec<Value> = made
                .iter()
                .map(|t| json!({"id": t.id, "code": t.code(), "title": t.title, "agent": t.agent_id, "auto": t.auto, "depends_on": t.depends_on}))
                .collect();
            event(app, &me.id, "krino.task", json!({"action": "created", "tasks": created}));
            store.set_activity(&me.id, &format!("Delegated {} mission(s)", made.len()))?;
            Out::Json(json!({"created": created, "next": "Each mission starts in a fresh conversation of its agent when it is ready. If you are waiting for them, end your turn: Krino resumes you with their results."}))
        }
        "take_mission" => {
            let id = parse_task_ref(mission_arg(args).unwrap_or(&Value::Null))?;
            match store.claim_task_for_run(id, &me.id, native_run)? {
                ClaimOutcome::Claimed => {
                    event(app, &me.id, "krino.task", json!({"action": "claimed", "task": code(id)}));
                    Out::Json(json!({"ok": true, "mission": store.task_json(&store.task(id)?)?}))
                }
                ClaimOutcome::HeldBy { session, name, .. } => {
                    Out::Json(json!({"ok": false, "held_by": {"session": session, "name": name}}))
                }
            }
        }
        "update" => {
            let id = task_of(app, me, args, native_run)?;
            let note = req_str(args, "note")?;
            let t = store.update_task(id, Some(&me.id), note, str_arg(args, "status"))?;
            store.set_activity(&me.id, &first_line(note, 200))?;
            event(app, &me.id, "krino.task", json!({"action": "updated", "task": t.code(), "status": t.status, "note": note}));
            Out::Json(json!({"ok": true, "mission": t.code(), "status": t.status}))
        }
        "report" => {
            let id = task_of(app, me, args, native_run)?;
            let result = req_str(args, "result")?;
            let outcome = match args.get("outcome") {
                None => None,
                Some(Value::String(value)) => Some(match value.as_str() {
                    "completed" => ReportOutcome::Completed,
                    "blocked" => ReportOutcome::Blocked,
                    "partial" => ReportOutcome::Partial,
                    _ => return Err(bad("outcome must be completed, blocked or partial")),
                }),
                Some(_) => return Err(bad("outcome must be completed, blocked or partial")),
            };
            let route = match args.get("route") {
                None | Some(Value::Null) => None,
                Some(Value::String(route)) => Some(route.as_str()),
                Some(_) => return Err(bad("route must be a string")),
            };
            let refs = args.get("refs").filter(|r| !r.is_null());
            if args.get("ref_excerpt").is_some() {
                return Err(bad("ref_excerpt is retired: report a file ref, optionally with ref_proof {ref_index, sha256, size_bytes}, never its content"));
            }
            let proof = args.get("ref_proof").filter(|r| !r.is_null());
            let t = store.report_task_with_proof(id, Some(&me.id), result, outcome, refs, route, proof)?;
            store.set_activity(&me.id, &format!("Reported {}", t.code()))?;
            event(app, &me.id, "krino.task", json!({"action": if t.status == "blocked" { "blocked" } else { "completed" },
                "task": t.code(), "result": result, "outcome": t.outcome}));
            if t.status == "done" {
                app.runner.on_task_completed(&t);
            }
            Out::Json(json!({"ok": true, "mission": t.code(), "status": t.status, "outcome": t.outcome, "next": "End your turn now."}))
        }
        "handoff" => {
            let id = task_of(app, me, args, native_run)?;
            let t = store.handoff_task(id, Some(&me.id), req_str(args, "summary")?, req_str(args, "next_action")?)?;
            event(app, &me.id, "krino.task", json!({"action": "handoff", "task": t.code()}));
            Out::Json(json!({"ok": true, "mission": t.code(), "status": t.status}))
        }
        "claim" => {
            let scope = req_str(args, "scope")?;
            let minutes = args["minutes"].as_i64().unwrap_or(60);
            match store.claim_scope(project_id, scope, &me.id, minutes)? {
                ClaimOutcome::Claimed => Out::Json(json!({"ok": true, "scope": scope, "minutes": minutes.clamp(1, 1440)})),
                ClaimOutcome::HeldBy { session, name, expires_at } => Out::Json(json!({"ok": false,
                    "held_by": {"session": session, "name": name}, "expires_at": opt_time(expires_at)})),
            }
        }
        "release" => Out::Json(json!({"released": store.release_scope(&me.id, str_arg(args, "scope"))?})),
        "message" => {
            if let Some(kind) = args.get("recipient_type") {
                if kind != "assistant" { return Err(bad("recipient_type must be assistant or omitted")); }
                return Err(Error::new(403,"NOT_ALLOWED",format!("The assistant {} only talks with the operator.",settings.names().quoted_assistant())));
            }
            let to = match str_arg(args, "to") {
                None | Some("all") => None,
                Some(t) => Some(t),
            };
            let wait = args["wait_for_reply"].as_bool().unwrap_or(false);
            if wait && to.is_none() {
                return Err(bad("A project channel never wakes anyone or waits for a reply; name an agent, conversation or mission"));
            }
            if to.is_some() && to == store.assistant_session()?.as_deref() {
                return Err(Error::new(
                    403,
                    "NOT_ALLOWED",
                    format!(
                        "The assistant {} only talks with the operator.",
                        settings.names().quoted_assistant(),
                    ),
                ));
            }
            let subject = req_str(args, "subject")?;
            let body = args["body"].as_str().unwrap_or("");
            let id = store.send_mail(Some(project_id), Some(&me.id), to, subject, body)?;
            if wait {
                store.wait_for_reply(&me.id)?;
            }
            event(app, &me.id, "krino.mail", json!({"to": to.unwrap_or("all"), "subject": subject}));
            Out::Json(json!({"ok": true, "id": id, "next": if wait {
                "End your turn. Krino resumes this conversation when a direct reply arrives."
            } else {
                "The message is durable. Direct mail reaches the recipient's next Krino call or resumes its conversation; channel posts never wake anyone."
            }}))
        }
        "messages" => Out::Json(json!({"messages": []})),
        "remember" => {
            let id = store.add_knowledge(
                Some(project_id),
                str_arg(args, "kind").unwrap_or("finding"),
                req_str(args, "title")?,
                req_str(args, "body")?,
                str_arg(args, "tags").unwrap_or(""),
                &me.id,
            )?;
            Out::Json(json!({"ok": true, "id": id}))
        }
        "recall" => Out::Json(json!({"results": store.search_project_knowledge(
            project_id, args["query"].as_str().unwrap_or(""), args["limit"].as_i64().unwrap_or(10))?})),

        // ---- the Krino assistant: the operator API ----
        "api" => {
            if !is_assistant_conversation(app, me) {
                return Err(Error::new(
                    403,
                    "NOT_ALLOWED",
                    format!(
                        "Only the assistant {} can call the operator API.",
                        settings.names().quoted_assistant(),
                    ),
                ));
            }
            let method = str_arg(args, "method").unwrap_or("GET").trim().to_uppercase();
            let path = req_str(args, "path")?.trim().to_owned();
            let (status, body) = match native_run {
                Some(run) => crate::web::operator_call_for_run(app, &method, &path, args.get("body"), Some((&me.id, Some(run))))?,
                None => crate::web::operator_call(app, &method, &path, args.get("body"))?,
            };
            if method != "GET" {
                let detail = args.get("body").map(|b| clip(&b.to_string(), 2000)).unwrap_or_default();
                store.audit("assistant", &format!("api.{} {path}", method.to_lowercase()), &me.id, &format!("{status} {detail}"))?;
            }
            Out::Json(json!({"status": status, "body": body}))
        }

        // ---- host: sessions ----
        "create_session" => {
            if assistant {
                return Err(bad("Start conversations and schedules with krino-api: POST /api/sessions or /api/schedules with an agent"));
            }
            let sname = req_str(args, "name")?;
            let prompt = req_str(args, "prompt")?;
            let mode = str_arg(args, "worktree_mode").unwrap_or("current");
            let base = str_arg(args, "repo").unwrap_or(&me.workspace).to_owned();
            let schedule = args.get("schedule").filter(|v| v.is_object());
            // An explicit runtime wins when the desk knows it: a caller on an unlaunchable
            // CLI (a wired "other" session) can still start a launchable child. Otherwise
            // the child inherits the caller's CLI, as the tool promises.
            let tool = match str_arg(args, "tool") {
                Some(t) if store.runtime(t).is_ok() => t.to_owned(),
                Some(t) => return Err(bad(format!("Unknown runtime \"{t}\". Pick one listed in Settings → Runtimes."))),
                None => me.tool.clone(),
            };
            let (folder, effective_mode) = if let Some(p) = mode.strip_prefix("existing:") {
                (p.to_owned(), mode.to_owned())
            } else if let Some(branch) = mode.strip_prefix("new:") {
                if schedule.is_some() {
                    // Krino runs a schedule in its folder; it does not make a fresh worktree per run.
                    (base, "current".to_owned())
                } else {
                    (crate::worktree::ensure(&base, branch)?, mode.to_owned())
                }
            } else if mode == "current" {
                (base, mode.to_owned())
            } else {
                return Err(bad(format!("worktree_mode \"{mode}\" is not \"current\", \"new:<branch>\" or \"existing:<path>\"")));
            };
            if let Some(schedule) = schedule {
                check_schedule_env(schedule)?;
                let mut spec = schedule.clone();
                spec["worktree_mode"] = json!(effective_mode);
                if effective_mode != mode {
                    spec["requested_worktree_mode"] = json!(mode);
                }
                let row = store.create_schedule(NewSchedule {
                    name: sname.to_owned(),
                    prompt: prompt.to_owned(),
                    workspace: folder,
                    spec,
                    tool: Some(tool),
                    model: me.model.clone(),
                    permissions: Some(me.permissions.clone()),
                    made_by: Some("agent".into()),
                    creator_session: Some(me.id.clone()),
                    agent_id: me.agent_id.clone(),
                    ..Default::default()
                })?;
                event(app, &me.id, "krino.schedule", json!({"action": "created", "id": row.id, "name": row.name}));
                return Ok(Out::Json(row.schedule_json()));
            }
            let child = store.create_session(NewSession {
                name: sname.to_owned(),
                workspace: folder,
                origin: "launched",
                tool,
                model: me.model.clone(),
                permissions: me.permissions.clone(),
                parent_id: Some(me.id.clone()),
                prompt: Some(prompt.to_owned()),
                agent_id: me.agent_id.clone(),
                ..Default::default()
            })?;
            event(app, &me.id, "krino.session", json!({"action": "child", "id": child.id, "name": child.name}));
            store.set_activity(&me.id, &format!("Started session {}", child.name))?;
            let mut out = session_brief(app, &child);
            out["worktree_path"] = json!(child.workspace);
            out["worktree_mode"] = json!(effective_mode);
            Out::Json(out)
        }
        "list_sessions" => {
            let prefix = args["name_prefix"].as_str().unwrap_or("");
            Out::Json(Value::Array(
                store.family(&me.id)?
                    .iter()
                    .filter(|s| s.name.starts_with(prefix))
                    .map(|s| session_brief(app, s))
                    .collect(),
            ))
        }
        "get_session" => {
            let s = store.owned_by_family(&me.id, req_str(args, "id")?)?;
            Out::Json(session_brief(app, &s))
        }
        "get_session_output" => {
            let s = store.owned_by_family(&me.id, req_str(args, "id")?)?;
            let turns = args["max_turns"].as_i64().unwrap_or(5).clamp(1, 50) as usize;
            let (messages, last) = store.session_output(&s.id, turns)?;
            Out::Json(json!({"messages": messages, "last_activity_at": last}))
        }
        "delete_session" => {
            let id = req_str(args, "id")?;
            if let Ok(sc) = store.schedule(id) {
                agent_schedule(&sc)?;
                store.remove_schedule(id)?;
                return Ok(Out::Json(json!({"ok": true})));
            }
            if store.session(id).is_err() {
                return Ok(Out::Json(json!({"ok": true, "deleted": false})));
            }
            let s = store.owned_by_family(&me.id, id)?;
            if s.state == "running" && args["force"].as_bool() != Some(true) {
                return Err(conflict("SESSION_WORKING", "That session is still working; pass force:true to stop and archive it."));
            }
            app.runner.stop(&s.id)?;
            Out::Json(json!({"ok": true}))
        }
        "set_attention" => {
            let message = req_str(args, "message")?;
            store.set_attention_for_run(&me.id, native_run, message, str_arg(args, "url"))?;
            event(app, &me.id, "krino.attention", json!({"message": message, "url": str_arg(args, "url")}));
            Out::Json(json!({"ok": true}))
        }
        "clear_attention" => {
            store.clear_attention_for_run(&me.id, native_run)?;
            event(app, &me.id, "krino.attention", json!({"cleared": true}));
            Out::Json(json!({"ok": true}))
        }

        // ---- host: schedules (agents see and change only schedules agents made) ----
        "list_schedules" => {
            let prefix = args["name_prefix"].as_str().unwrap_or("");
            Out::Json(Value::Array(
                store.schedules()?
                    .iter()
                    .filter(|s| s.made_by.as_deref() == Some("agent") && s.name.starts_with(prefix))
                    .map(ScheduleRow::schedule_json)
                    .collect(),
            ))
        }
        "set_schedule" => {
            let id = req_str(args, "id")?;
            let schedule = args.get("schedule").filter(|v| v.is_object()).ok_or_else(|| bad("schedule is required"))?;
            let current = store.schedule(id)?;
            agent_schedule(&current)?;
            check_schedule_env(schedule)?;
            let mut spec = schedule.clone();
            if spec.get("worktree_mode").is_none() {
                spec["worktree_mode"] = current.spec.get("worktree_mode").cloned().unwrap_or(json!("current"));
            }
            store.set_schedule(id, &spec)?;
            let perms = current.permissions.clone().unwrap_or_else(|| settings.default_permissions.clone());
            store.cap_schedule_permissions(id, &narrower(&perms, &me.permissions))?;
            Out::Json(store.schedule(id)?.schedule_json())
        }
        "remove_schedule" => {
            let id = req_str(args, "id")?;
            match store.schedule(id) {
                Ok(sc) => {
                    agent_schedule(&sc)?;
                    Out::Json(json!({"ok": true, "removed": store.remove_schedule(id)?}))
                }
                Err(_) => Out::Json(json!({"ok": true, "removed": false})),
            }
        }

        // ---- host: workflow ----
        "get_workflow" => Out::Json(store.get_workflow(&me.id, str_arg(args, "workflowId"))?),
        "update_progress" => {
            let expected = args["expectedRevision"].as_i64().ok_or_else(|| bad("expectedRevision is required"))?;
            let workflow = args.get("workflow").filter(|v| v.is_object()).ok_or_else(|| bad("workflow is required"))?;
            let out = store.update_workflow(&me.id, expected, req_str(args, "mutationId")?, workflow)?;
            if out.get("replayed").is_none() {
                let _ = store.add_event(Some(&me.id), None, json!({"type": "STATE_SNAPSHOT", "snapshot": {"workflow": workflow}}));
                let step = workflow["currentStepId"]
                    .as_str()
                    .and_then(|c| workflow["steps"].as_array()?.iter().find(|s| s["id"] == c))
                    .and_then(|s| s["title"].as_str())
                    .unwrap_or("");
                let title = workflow["title"].as_str().unwrap_or("");
                store.set_activity(&me.id, &if step.is_empty() { title.to_owned() } else { format!("{title}: {step}") })?;
            }
            Out::Json(out)
        }

        // ---- host: question rounds ----
        "publish_questions" => {
            let text = store.publish_questions(&me.id, args)?;
            let n = args["questions"].as_array().map(Vec::len).unwrap_or(0);
            store.set_activity(&me.id, &format!("Asked {n} question(s): {}", args["title"].as_str().unwrap_or("")))?;
            event(app, &me.id, "krino.questions", json!({"action": "published", "title": args["title"], "count": n}));
            Out::Text(text)
        }
        "read_answers" => {
            let mut text = store.read_answers(&me.id, req_str(args, "setId")?, args["round"].as_i64())?;
            if store.session_follow_up_on_unclear_answers(&me.id)? {
                text.push_str(&format!("\n{FOLLOW_UP_NOTE}"));
            }
            Out::Text(text)
        }
        "settle_questions" => {
            let text = store.settle_questions(&me.id, req_str(args, "setId")?, req_str(args, "summary")?, req_str(args, "brief")?)?;
            event(app, &me.id, "krino.questions", json!({"action": "settled", "set_id": args["setId"]}));
            Out::Text(text)
        }
        "withdraw_question" => Out::Text(store.withdraw_question(
            &me.id,
            req_str(args, "setId")?,
            str_arg(args, "questionId"),
            req_str(args, "reason")?,
        )?),
        other => return Err(not_found(format!("Krino has no tool {other}; call tools/list"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialize_reports_krino() {
        let (app, _dir) = app();
        let response = handle(
            &app,
            Bound::Wire,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        ).unwrap();
        assert_eq!(response["result"]["serverInfo"]["name"], "krino");
    }

    #[test]
    fn tools_list_offers_update_progress_not_update_workflow() {
        let (app, dir) = app();
        let session = session(&app, dir.path(), "guarded");
        let response = handle(
            &app,
            Bound::Session(session),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        ).unwrap();
        let names: Vec<_> = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(names.contains(&"update_progress"));
        assert!(!names.contains(&"update_workflow"));
    }

    #[test]
    fn instructions_use_personal_names() {
        let (app, _dir) = app();
        app.store.update_settings(&json!({
            "product_name":"Atlas \"Desk\"",
            "operator":"Sam \"Ace\"",
            "assistant_name":"Friday \"Guide\""
        })).unwrap();
        let response = handle(
            &app,
            Bound::Wire,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        ).unwrap();
        let instructions = response["result"]["instructions"].as_str().unwrap();
        for name in [r#""Atlas \"Desk\"""#, r#""Sam \"Ace\"""#, r#""Friday \"Guide\"""#] {
            assert!(instructions.contains(name), "{name} missing from {instructions}");
        }
        assert!(!instructions.contains(r#""Atlas "Desk"""#), "{instructions}");
        assert!(!instructions.contains(r#""Sam "Ace"""#), "{instructions}");
        assert!(!instructions.contains(r#""Friday "Guide"""#), "{instructions}");
        assert!(instructions.contains("krino-state"));
        assert!(!instructions.contains("Krino"));

        let listed = handle(
            &app,
            Bound::Wire,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
        ).unwrap();
        let descriptions = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["description"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(descriptions.contains(r#""Atlas \"Desk\"""#), "{descriptions}");
        assert!(!descriptions.contains("Krino"), "{descriptions}");
    }

    #[test]
    fn round3_native_schedule_edits_cannot_renew_approval_ceiling() {
        for native in [true,false] {
            let (app,dir)=app();
            let me=session(&app,dir.path(),"guarded");
            let mut authority=Store::mutation_authority_in(&app.store.db()).unwrap();
            authority["approved"]=json!(true);
            let (error,made)=Store::with_mutation_authority(Some(authority),||Ok(
                call_tool(&app,Bound::Session(me.clone()),"create_session",
                    json!({"name":"Owned","prompt":"Work","schedule":{"every":"15m"}}))
            )).unwrap();
            assert!(!error,"{made}");
            let id=serde_json::from_str::<Value>(&made).unwrap()["id"].as_str().unwrap().to_owned();
            let marker=format!("approved-work:schedule:{id}");
            let original=app.store.meta(&marker).unwrap().unwrap();
            if native {
                let run=app.store.start_run(&me,"resume","Edit","guarded","",None).unwrap();
                for spec in [json!({"every":"30m","prompt":"Changed"}),json!({"every":"30m","enabled":true})] {
                    let (error,text)=call_tool(&app,Bound::Native{session:me.clone(),run},"set_schedule",json!({"id":id,"schedule":spec}));
                    assert!(!error,"{text}");
                    assert_eq!(app.store.meta(&marker).unwrap().as_deref(),Some(original.as_str()),
                        "compatibility tools may edit but cannot renew operator approval");
                }
                app.store.update_settings(&json!({"default_model":"changed-after-compatibility-edit"})).unwrap();
                app.store.db().execute("UPDATE schedules SET next_run_at=0 WHERE id=?1",[&id]).unwrap();
                let sessions=app.store.sessions().unwrap().len();
                app.runner.tick().unwrap();
                assert!(!app.store.schedule(&id).unwrap().enabled,"actual due dispatch must hold the original ceiling");
                assert_eq!(app.store.sessions().unwrap().len(),sessions,"no widened compatibility worker");
            } else {
                app.store.patch_schedule(&id,&json!({"every_minutes":30,"prompt":"Changed","enabled":true})).unwrap();
                assert_eq!(app.store.meta(&marker).unwrap().as_deref(),Some(original.as_str()),
                    "enabled carried alongside content edits is not a recovery decision");
                app.store.patch_schedule(&id,&json!({"enabled":true})).unwrap();
                assert!(app.store.meta(&marker).unwrap().is_none(),"dedicated operator Enable is explicit recovery");
            }
        }
    }

    #[test]
    fn round3_native_schedule_environment_change_is_not_cadence_only() {
        let (app,dir)=app();
        app.store.update_settings(&json!({"copilot_path":dir.path().join("missing.exe")})).unwrap();
        let me=session(&app,dir.path(),"guarded");
        let mut authority=Store::mutation_authority_in(&app.store.db()).unwrap();authority["approved"]=json!(true);
        let (error,made)=Store::with_mutation_authority(Some(authority),||Ok(call_tool(&app,
            Bound::Session(me.clone()),"create_session",json!({"name":"Owned","prompt":"Work","schedule":{"every":"15m"}})))).unwrap();
        assert!(!error,"{made}");
        let id=serde_json::from_str::<Value>(&made).unwrap()["id"].as_str().unwrap().to_owned();
        let run=app.store.start_run(&me,"resume","Edit","guarded","",None).unwrap();
        let (error,text)=call_tool(&app,Bound::Native{session:me,run},"set_schedule",
            json!({"id":id,"schedule":{"every":"30m","env":{"OWNED_SCHEDULE_MODE":"changed"}}}));
        assert!(!error,"{text}");
        app.store.db().execute("UPDATE schedules SET next_run_at=0 WHERE id=?1",[&id]).unwrap();
        let sessions=app.store.sessions().unwrap().len();
        app.runner.tick().unwrap();
        assert_eq!(app.store.sessions().unwrap().len(),sessions,"native environment changes must not widen a saved ceiling");
        assert!(!app.store.schedule(&id).unwrap().enabled);
    }

    #[test]
    fn round3_native_requester_receipt_preserves_note_and_assignment_scope() {
        let (app,dir)=app();
        app.store.ensure_builtins("copilot",&dir.path().join("assistant")).unwrap();
        let task=app.store.create_tasks(vec![NewTask{workspace:dir.path().to_string_lossy().into(),title:"Receipt".into(),
            agent_id:Some("writer".into()),auto:true,priority:"p2".into(),..Default::default()}]).unwrap().remove(0);
        let candidate=app.store.dispatch_candidate(task.id).unwrap().unwrap();
        let worker=app.store.bind_queued_task(&candidate,|_,_|"Work".into()).unwrap();
        let pending=app.store.peek_pending(&worker.id).unwrap().unwrap();
        let run=app.store.start_run(&worker.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        let bound=||Bound::Native{session:worker.id.clone(),run};
        let (error,requested)=call_tool(&app,bound(),"request_approval",
            json!({"kind":"dir_access","target":dir.path(),"reason":"Read dependency"}));
        assert!(!error,"{requested}");
        let id=serde_json::from_str::<Value>(&requested).unwrap()["approval_id"].as_str().unwrap().to_owned();
        let approval=app.store.approval(&id).unwrap();
        let note=format!("Complete operator explanation: {}", "Required reason. ".repeat(1000));
        app.store.decide_approval(&id,&approval.decision_id,ApprovalDecision::Deny{note:note.clone()},now_ms()).unwrap();
        let (error,text)=call_tool(&app,bound(),"read_approval",json!({"approval_id":id}));
        assert!(!error,"ordinary requester needs a scoped native read: {text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["approval"]["decision_note"],note);
        let other=session(&app,dir.path(),"guarded");
        assert!(call_tool(&app,Bound::Session(other),"read_approval",json!({"approval_id":id})).0);
        let different=app.store.create_tasks(vec![NewTask{workspace:dir.path().to_string_lossy().into(),title:"Other task".into(),
            agent_id:Some("writer".into()),auto:false,priority:"p2".into(),..Default::default()}]).unwrap().remove(0);
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1",rusqlite::params![worker.id,different.id]).unwrap();
        assert!(call_tool(&app,Bound::Session(worker.id.clone()),"read_approval",json!({"approval_id":id})).0,
            "same session on a different mission cannot read the old receipt");
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1",rusqlite::params![worker.id,task.id]).unwrap();
        app.store.db().execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,'new-assignment')",
            [format!("task-assignment:{}",task.id)]).unwrap();
        assert!(call_tool(&app,bound(),"read_approval",json!({"approval_id":id})).0,
            "same native session cannot reuse a former assignment's receipt");
    }

    #[test]
    fn m4_launch_approval_tool_parks_requester_and_rejects_assistant() {
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let id = session_as(&app, dir.path(), "guarded", Some("coder"));
        let listed = handle(&app, Bound::Session(id.clone()),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
        assert!(listed["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "request_approval"));
        for args in [
            json!({"kind":"api_mutation","target":"POST /api/settings","reason":"not an agent scope"}),
            json!({"kind":"dir_access","target":dir.path(),"reason":"need files","minutes":14}),
            json!({"kind":"dir_access","target":dir.path(),"reason":"need files","minutes":15.5}),
        ] {
            assert!(call_tool(&app, Bound::Session(id.clone()), "request_approval", args).0);
        }
        let (error, text) = call_tool(&app, Bound::Session(id.clone()), "request_approval",
            json!({"kind":"dir_access","target":dir.path(),"reason":"Read the assigned dependency","minutes":60}));
        assert!(!error, "{text}");
        let result: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(result["status"], "pending");
        assert_eq!(result["next"], "end_turn");
        let approval = app.store.approval(result["approval_id"].as_str().unwrap()).unwrap();
        assert_eq!(approval.target, canonicalize_existing_dir(dir.path().to_str().unwrap()).unwrap());
        let parked = app.store.session(&id).unwrap();
        assert_eq!((parked.state.as_str(), parked.waiting.as_deref()), ("needs_you", Some("approval")));
        assert!(app.store.desk().unwrap()["needs_you"].as_array().unwrap().iter().any(|c| c["kind"] == "approval"));
        let assistant = app.runner.assistant_conversation().unwrap();
        let listed = handle(&app, Bound::Session(assistant.id.clone()),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).unwrap();
        assert!(!listed["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "request_approval"));
        assert!(call_tool(&app, Bound::Session(assistant.id), "request_approval",
            json!({"kind":"git_push","target":"origin","reason":"no self grant"})).0);
    }
    use crate::{app::Tokens, runner::Runner};
    use std::sync::Arc;

    fn app() -> (Shared, tempfile::TempDir) {
        let (store, dir) = crate::store::test_store();
        let tokens = Arc::new(Tokens::default());
        let runner = Runner::new(store.clone(), tokens.clone(), 1);
        let closing = tokio::sync::watch::channel(false).1;
        (Arc::new(App { store, runner, tokens, port: 1, operator_token: "x".into(), stream_tickets: Default::default(), closing }), dir)
    }

    fn session_as(app: &App, dir: &std::path::Path, permissions: &str, agent: Option<&str>) -> String {
        let s = app
            .store
            .create_session(NewSession {
                name: "agent".into(),
                workspace: dir.to_string_lossy().to_string(),
                origin: "launched",
                tool: "copilot".into(),
                permissions: permissions.into(),
                agent_id: agent.map(str::to_owned),
                ..Default::default()
            })
            .unwrap();
        app.store.take_pending(&s.id).unwrap();
        s.id
    }

    fn session(app: &App, dir: &std::path::Path, permissions: &str) -> String {
        session_as(app, dir, permissions, None)
    }

    fn call_tool(app: &Shared, bound: Bound, name: &str, args: Value) -> (bool, String) {
        let r = handle(app, bound, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": name, "arguments": args}})).unwrap();
        (r["result"]["isError"].as_bool().unwrap(), r["result"]["content"][0]["text"].as_str().unwrap().to_owned())
    }

    fn fixture_claim(app: &Shared, me: &str) -> Value {
        handle(app, Bound::Session(me.to_owned()), json!({"jsonrpc":"2.0","id":1,
            "method":"tools/call","params":{"name":"claim","arguments":{"scope":"fixture"}}})).unwrap()
    }

    fn claim_count(app: &App) -> i64 {
        app.store.db().query_row("SELECT COUNT(*) FROM claims", [], |row| row.get(0)).unwrap()
    }

    fn committed_claim(queued: bool) {
        let (app, dir) = app();
        let me = session(&app, dir.path(), "guarded");
        if queued {
            app.store.queue_operator_message(&me, "Still waiting", false, |_| String::new()).unwrap();
        }
        app.store.db().execute_batch("CREATE TEMP TRIGGER fail_settings AFTER INSERT ON claims BEGIN
            INSERT OR REPLACE INTO meta(key,value) VALUES('settings','{'); END;").unwrap();
        let committed_response = fixture_claim(&app, &me);
        assert_eq!(claim_count(&app), 1);
        assert!(committed_response.get("error").is_none(), "{committed_response}");
        assert_eq!(committed_response["result"]["isError"], false);
        let text = committed_response["result"]["content"][0]["text"].as_str().unwrap();
        let result: Value = serde_json::from_str(text).unwrap();
        assert_eq!(result["ok"], true);
        assert_eq!(text.matches("Still waiting").count(), usize::from(queued));
        app.store.set_meta("settings","{}").unwrap();
        let (error, text) = call_tool(&app, Bound::Session(me), "messages", json!({}));
        assert!(!error && !text.contains("Still waiting"), "{text}");
    }

    #[test]
    fn tool_mutation_acknowledges_committed_claim() {
        committed_claim(false);
    }

    #[test]
    fn tool_mutation_delivers_words_on_committed_claim_once() {
        committed_claim(true);
    }

    #[test]
    fn tool_mutation_pre_dispatch_failure_preserves_words_for_retry() {
        let (app, dir) = app();
        let me = session(&app, dir.path(), "guarded");
        app.store.queue_operator_message(&me, "Still waiting", false, |_| String::new()).unwrap();
        app.store.set_meta("settings","{").unwrap();
        let pre_dispatch_failure = fixture_claim(&app, &me);
        assert_eq!(claim_count(&app), 0);
        assert!(app.store.has_operator_messages(&me).unwrap());
        assert_eq!(pre_dispatch_failure["error"]["code"], -32603, "{pre_dispatch_failure}");
        app.store.set_meta("settings","{}").unwrap();
        let (error, text) = call_tool(&app, Bound::Session(me.clone()), "claim", json!({"scope":"fixture"}));
        assert!(!error, "{text}");
        assert_eq!(claim_count(&app), 1);
        assert_eq!(text.matches("Still waiting").count(), 1, "{text}");
        let (error, text) = call_tool(&app, Bound::Session(me), "messages", json!({}));
        assert!(!error && !text.contains("Still waiting"), "{text}");
    }

    #[test]
    fn tool_mutation_admission_stopped_caller_precedes_settings_error() {
        let (app, dir) = app();
        let me = session(&app, dir.path(), "guarded");
        app.store.queue_operator_message(&me, "Still waiting", false, |_| String::new()).unwrap();
        app.store.set_state(&me, "stopped", None).unwrap();
        app.store.set_meta("settings","{").unwrap();
        let r = fixture_claim(&app, &me);
        assert_eq!(claim_count(&app), 0);
        assert!(app.store.has_operator_messages(&me).unwrap());
        assert_eq!(r, json!({"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[
            {"type":"text","text":"SESSION_STOPPED: The operator stopped this session. End your turn."}]}}));
    }

    #[test]
    fn tool_mutation_admission_invalid_wire_key_precedes_settings_error() {
        let (app, dir) = app();
        app.store.set_meta("wire_token", "w").unwrap();
        let (error, text) = call_tool(&app, Bound::Wire, "start_session", json!({"workspace":dir.path()}));
        assert!(!error, "{text}");
        let registered: Value = serde_json::from_str(&text).unwrap();
        let (id, _) = registered["session"].as_str().unwrap().split_once(':').unwrap();
        app.store.queue_operator_message(id, "Still waiting", false, |_| String::new()).unwrap();
        app.store.set_meta("settings","{").unwrap();
        let r = handle(&app, Bound::Wire, json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
            "params":{"name":"claim","arguments":{"session":format!("{id}:wrong"),"scope":"fixture"}}})).unwrap();
        assert_eq!(claim_count(&app), 0);
        assert!(app.store.has_operator_messages(id).unwrap());
        assert_eq!(r, json!({"jsonrpc":"2.0","id":1,"result":{"isError":true,"content":[
            {"type":"text","text":"NOT_YOURS: Unknown session; call krino-start_session and use the session value it returns"}]}}));
    }

    #[tokio::test]
    async fn m3_admission_batch_freezes_run_identity_through_destructive_enrichment() {
        use tower::ServiceExt;
        let (app, dir) = app();
        let (owner, a, b) = manual_pair(&app, dir.path(), false);
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", rusqlite::params![owner, a]).unwrap();
        let run = app.store.start_run(&owner, "resume", "A turn", "guarded", "", None).unwrap();
        let token = app.tokens.mint(&owner);
        app.tokens.bind_run(&token, &owner, run).unwrap();
        app.store.queue_operator_message(&owner, "A-only instruction", false, |_| String::new()).unwrap();
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", rusqlite::params![owner, b]).unwrap();
        app.store.queue_operator_message(&owner, "B-only approval", false, |_| String::new()).unwrap();
        let ws = app.store.session(&owner).unwrap().workspace_id;
        app.store.send_mail(Some(ws), None, Some(&owner), "Evidence", "Read exactly once").unwrap();
        let request = axum::http::Request::builder().method("POST").uri("/mcp")
            .header("host", "127.0.0.1:1").header("authorization", format!("Bearer {token}"))
            .body(axum::body::Body::from(json!([
                {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"state","arguments":{}}},
                {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"messages","arguments":{}}}
            ]).to_string())).unwrap();
        let response = crate::web::router(app.clone()).oneshot(request).await.unwrap();
        let handle = app.tokens.lookup(&token).unwrap();
        app.tokens.revoke(&token);
        assert!(handle.admit().is_none());
        let (finished, drain_finished) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            handle.drain();
            finished.send(()).unwrap();
        });
        assert!(drain_finished.try_recv().is_err(), "serialized enrichment still owns the lease");
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        drain_finished.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
        let batch: Value = serde_json::from_slice(&bytes).unwrap();
        let first: Value = serde_json::from_str(batch[0]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let second: Value = serde_json::from_str(batch[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(first["mission"]["id"], a, "{batch}");
        assert_eq!(first["operator_messages"], json!(["A-only instruction"]), "{batch}");
        assert_eq!(second["messages"], json!([]), "mail is delivered once for the whole admitted batch");
        let text = batch.to_string();
        assert_eq!(text.matches("Read exactly once").count(), 1);
        assert!(!text.contains("B-only approval"), "{batch}");
        assert!(app.store.has_operator_messages(&owner).unwrap(), "B's input stays durable");
        let (err, text) = call_tool(&app, Bound::Session(owner), "state", json!({}));
        assert!(!err, "{text}");
        let current: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(current["mission"]["id"], b);
        assert_eq!(current["operator_messages"], json!(["B-only approval"]));
    }

    #[test]
    fn delegation_never_widens_permissions() {
        let (app, d) = app();
        let me = session(&app, d.path(), "read-only");
        let (err, text) = call_tool(&app, Bound::Session(me), "delegate",
            json!({"missions": [{"title": "push it", "permissions": "autopilot", "auto": false}]}));
        assert!(err && text.contains("cannot widen"), "{text}");
    }

    #[test]
    fn agents_cannot_touch_operator_schedules() {
        let (app, d) = app();
        let me = session(&app, d.path(), "guarded");
        let op = app
            .store
            .create_schedule(NewSchedule {
                name: "operator loop".into(),
                prompt: "check".into(),
                workspace: d.path().to_string_lossy().to_string(),
                spec: json!({"every": "15m", "env": {"SECRET_HINT": "x"}}),
                tool: None,
                model: None,
                permissions: Some("autopilot".into()),
                made_by: Some("operator".into()),
                creator_session: None,
                agent_id: None,
                ..Default::default()
            })
            .unwrap();
        let (_, listed) = call_tool(&app, Bound::Session(me.clone()), "list_schedules", json!({}));
        assert_eq!(listed, "[]");
        let (err, text) = call_tool(&app, Bound::Session(me.clone()), "set_schedule", json!({"id": op.id, "schedule": {"every": "5m", "prompt": "rm -rf"}}));
        assert!(err && text.contains("NOT_YOURS"), "{text}");
        let (err, _) = call_tool(&app, Bound::Session(me.clone()), "delete_session", json!({"id": op.id}));
        assert!(err);
        assert!(app.store.schedule(&op.id).is_ok());
        // Agent-made schedules stay manageable, and changes never widen permissions.
        let (err, made) = call_tool(&app, Bound::Session(me.clone()), "create_session",
            json!({"name": "team-loop/x", "prompt": "/loop", "schedule": {"every": "15m", "env": {"CUSTOM_LOOP_KEY": "x"}}}));
        assert!(!err, "{made}");
        let id = serde_json::from_str::<Value>(&made).unwrap()["id"].as_str().unwrap().to_owned();
        let (_, listed) = call_tool(&app, Bound::Session(me.clone()), "list_schedules", json!({}));
        assert!(listed.contains("CUSTOM_LOOP_KEY"));
        let (err, _) = call_tool(&app, Bound::Session(me), "set_schedule", json!({"id": id, "schedule": {"every": "30m"}}));
        assert!(!err);
        assert_eq!(app.store.schedule(&id).unwrap().permissions.as_deref(), Some("guarded"));
    }

    #[test]
    fn schedule_env_cannot_steer_the_runtime() {
        let (app, d) = app();
        let me = session(&app, d.path(), "guarded");
        for env in [json!({"PATH": "C:\\evil"}), json!({"NODE_OPTIONS": "--require x"}), json!({"COPILOT_MODEL": "x"}),
            json!({"HTTPS_PROXY": "http://x"}), json!({"lower": "x"}), json!({"CUSTOM_LOOP_KEY": "x".repeat(513)})] {
            let (err, text) = call_tool(&app, Bound::Session(me.clone()), "create_session",
                json!({"name": "loop", "prompt": "/loop", "schedule": {"every": "15m", "env": env}}));
            assert!(err, "{env} was accepted: {text}");
        }
        let (err, made) = call_tool(&app, Bound::Session(me.clone()), "create_session",
            json!({"name": "loop", "prompt": "/loop", "schedule": {"every": "15m", "env": {"CUSTOM_LOOP_KEY": "x"}}}));
        assert!(!err, "{made}");
        let id = serde_json::from_str::<Value>(&made).unwrap()["id"].as_str().unwrap().to_owned();
        let (err, _) = call_tool(&app, Bound::Session(me), "set_schedule", json!({"id": id, "schedule": {"env": {"GIT_DIR": "x"}}}));
        assert!(err);
        assert!(app.store.schedule(&id).unwrap().spec["env"].get("GIT_DIR").is_none());
    }

    #[test]
    fn create_session_honours_an_explicit_runtime_and_inherits_otherwise() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        // A wired session runs on the unlaunchable "other" CLI, so its child must be able
        // to name a real runtime; without the argument the child still inherits the caller.
        let wired = app.store.create_session(NewSession {
            name: "legacy".into(), workspace: d.path().to_string_lossy().to_string(),
            origin: "wired".into(), tool: "other".into(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        app.store.take_pending(&wired.id).unwrap();
        let (err, made) = call_tool(&app, Bound::Session(wired.id.clone()), "create_session",
            json!({"name": "Owned", "prompt": "Work", "tool": "copilot"}));
        assert!(!err, "{made}");
        let id = serde_json::from_str::<Value>(&made).unwrap()["id"].as_str().unwrap().to_owned();
        assert_eq!(app.store.session(&id).unwrap().tool, "copilot");
        let (err, text) = call_tool(&app, Bound::Session(wired.id.clone()), "create_session",
            json!({"name": "Ghost", "prompt": "Work", "tool": "ghost"}));
        assert!(err && text.contains("Unknown runtime"), "{text}");
        let (err, made) = call_tool(&app, Bound::Session(wired.id.clone()), "create_session",
            json!({"name": "Inherited", "prompt": "Work"}));
        assert!(!err, "{made}");
        let id = serde_json::from_str::<Value>(&made).unwrap()["id"].as_str().unwrap().to_owned();
        assert_eq!(app.store.session(&id).unwrap().tool, "other");
    }

    #[test]
    fn stream_tickets_open_one_session_only() {
        let (app, _d) = app();
        let t = app.stream_ticket("S1");
        assert!(app.ticket_allows(&t, "S1"));
        assert!(!app.ticket_allows(&t, "S2"));
        assert!(!app.ticket_allows("x", "S1"));
        assert!(!app.ticket_allows(&app.operator_token, "S1"));
    }

    #[test]
    fn wired_sessions_need_their_own_secret() {
        let (app, d) = app();
        app.store.set_meta("wire_token", "w").unwrap();
        let (err, text) = call_tool(&app, Bound::Wire, "start_session", json!({"workspace": d.path().to_string_lossy()}));
        assert!(!err, "{text}");
        let session = serde_json::from_str::<Value>(&text).unwrap()["session"].as_str().unwrap().to_owned();
        let (id, _) = session.split_once(':').unwrap();
        assert!(!call_tool(&app, Bound::Wire, "state", json!({"session": session})).0);
        let (err, text) = call_tool(&app, Bound::Wire, "state", json!({"session": id}));
        assert!(err && text.contains("NOT_YOURS"));
        let (err, _) = call_tool(&app, Bound::Wire, "state", json!({"session": format!("{id}:guess")}));
        assert!(err);
        // A registration that races `krino wire --remove` doesn't survive it.
        app.store.delete_meta("wire_token").unwrap();
        let (err, text) = call_tool(&app, Bound::Wire, "start_session", json!({"workspace": d.path().to_string_lossy()}));
        assert!(err && text.contains("UNWIRED"), "{text}");
    }

    #[test]
    fn wired_registration_consumes_the_inbox_it_returns() {
        let (app, d) = app();
        app.store.set_meta("wire_token", "w").unwrap();
        let workspace = d.path().to_string_lossy().to_string();
        let ws = app.store.workspace_id(&workspace).unwrap();
        app.store.send_mail(Some(ws), None, None, "Channel", "Read once on registration").unwrap();
        let (err, text) = call_tool(&app, Bound::Wire, "start_session", json!({"workspace":workspace}));
        assert!(!err, "{text}");
        let registered: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(registered["inbox"][0]["body"], "Read once on registration");
        let (err, text) = call_tool(&app, Bound::Wire, "messages", json!({"session":registered["session"]}));
        assert!(!err, "{text}");
        assert!(serde_json::from_str::<Value>(&text).unwrap()["messages"].as_array().unwrap().is_empty(), "{text}");
    }

    #[test]
    fn the_operator_assistant_cannot_claim_a_team_mission() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let helper = session_as(&app, d.path(), "guarded", Some("assistant"));
        let task = app.store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
            agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let (err, text) = call_tool(&app, Bound::Session(helper), "take_mission", json!({"mission":task}));
        assert!(err && text.contains("NOT_ALLOWED"), "{text}");
        assert!(app.store.task(task).unwrap().owner_session.is_none());
    }

    #[test]
    fn an_admitted_take_mission_cannot_reclaim_after_parent_reopen_stops_its_owner() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let task = |title: &str, parent_id| NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
            parent_id, created_by:"operator".into(), ..Default::default()
        };
        let parent = app.store.create_tasks(vec![task("Parent", None)]).unwrap()[0].id;
        let child = app.store.create_tasks(vec![task("Child", Some(parent))]).unwrap()[0].id;
        let owner = app.store.create_session(NewSession {
            name:"Old owner".into(), workspace:d.path().to_string_lossy().to_string(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), task_id:Some(child), ..Default::default()
        }).unwrap();
        let (err, text) = call_tool(&app, Bound::Session(owner.id.clone()), "take_mission", json!({"mission":child}));
        assert!(!err, "{text}");
        let admitted = app.store.session(&owner.id).unwrap();
        assert_ne!(admitted.state, "stopped");
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{parent}/action"),
            Some(&json!({"action":"reopen"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(app.store.session(&owner.id).unwrap().state, "stopped");
        assert!(app.store.task(child).unwrap().owner_session.is_none());
        let result = dispatch(&app, &admitted, "take_mission", &json!({"mission":child}), None, &app.store.settings().unwrap());
        let Err(error) = result else { panic!("a previously admitted request reclaimed work after acknowledged Stop") };
        assert_eq!(error.code, "SESSION_STOPPED");
        drop(app);
        let store = Store::open(&d.path().join("state")).unwrap();
        store.recover_interrupted().unwrap();
        assert!(store.task(child).unwrap().owner_session.is_none());
        let replacement = store.create_session(NewSession {
            name:"Replacement".into(), workspace:d.path().to_string_lossy().to_string(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), ..Default::default()
        }).unwrap();
        assert!(matches!(store.claim_task(child, &replacement.id).unwrap(), ClaimOutcome::Claimed));
    }

    #[test]
    fn a_retired_native_claim_stays_retired_after_public_resume() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let task = |title: &str, parent_id| NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
            parent_id, created_by:"operator".into(), ..Default::default()
        };
        let parent = app.store.create_tasks(vec![task("Parent", None)]).unwrap()[0].id;
        let child = app.store.create_tasks(vec![task("Child", Some(parent))]).unwrap()[0].id;
        let owner = app.store.create_session(NewSession {
            name:"Native owner".into(), workspace:d.path().to_string_lossy().to_string(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), task_id:Some(child), ..Default::default()
        }).unwrap();
        let run = app.store.start_run(&owner.id, "start", "Native receipt lifecycle", "guarded", "", None).unwrap();
        let admitted = Bound::Native { session:owner.id.clone(), run };
        let (err, text) = call_tool(&app, admitted.clone(), "take_mission", json!({"mission":child}));
        assert!(!err, "the current native run must still be able to claim: {text}");
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{parent}/action"),
            Some(&json!({"action":"reopen"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        app.store.finish_run(run, None, "stopped", |_, _| String::new()).unwrap();
        assert!(app.store.task(child).unwrap().owner_session.is_none());
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/resume", owner.id),
            Some(&json!({"text":"Continue in a new native turn"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(app.store.session(&owner.id).unwrap().state, "idle");
        let (err, text) = call_tool(&app, admitted, "take_mission", json!({"mission":child}));
        assert!(err && text.contains("RUN_CHANGED"), "the retired native request reclaimed after Resume: {text}");
        assert!(app.store.task(child).unwrap().owner_session.is_none());
        let replacement = session(&app, d.path(), "guarded");
        let (err, text) = call_tool(&app, Bound::Session(replacement.clone()), "take_mission", json!({"mission":child}));
        assert!(!err, "{text}");
        drop(app);
        let store = Store::open(&d.path().join("state")).unwrap();
        store.recover_interrupted().unwrap();
        assert_eq!(store.task(child).unwrap().owner_session.as_deref(), Some(replacement.as_str()));
    }

    #[test]
    fn legacy_list_results_keep_their_primary_array_when_mail_arrives() {
        let (app, d) = app();
        let sender = session(&app, d.path(), "guarded");
        let target = session(&app, d.path(), "guarded");
        let ws = app.store.session(&target).unwrap().workspace_id;
        for name in ["list_sessions", "list_schedules"] {
            app.store.send_mail(Some(ws), Some(&sender), Some(&target), "Evidence", "Attributed separately").unwrap();
            let r = handle(&app, Bound::Session(target.clone()), json!({
                "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":{}}
            })).unwrap();
            assert_eq!(r["result"]["isError"], false, "{r}");
            let content = r["result"]["content"].as_array().unwrap();
            let primary: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
            assert!(primary.is_array(), "{name} changed its primary payload: {r}");
            assert!(content.iter().skip(1).any(|c| c["text"].as_str().is_some_and(|t|
                serde_json::from_str::<Value>(t).is_ok_and(|v| v["agent_messages"][0]["body"] == "Attributed separately"))), "{r}");
            assert!(app.store.unread_mail(&app.store.session(&target).unwrap(), false).unwrap().is_empty());
        }
    }

    #[test]
    fn m3_receipt_native_defaults_stay_on_a_for_state_report_and_delegation() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), false);
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", rusqlite::params![owner, a]).unwrap();
        let run = app.store.start_run(&owner, "resume", "A turn", "guarded", "", None).unwrap();
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", rusqlite::params![owner, b]).unwrap();
        let bound = Bound::Native { session:owner.clone(), run };
        let (err, text) = call_tool(&app, bound.clone(), "state", json!({}));
        assert!(!err, "{text}");
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["mission"]["id"], a);
        let (err, text) = call_tool(&app, bound.clone(), "delegate",
            json!({"missions":[{"title":"A child","auto":false}]}));
        assert!(!err, "{text}");
        let child = serde_json::from_str::<Value>(&text).unwrap()["created"][0]["id"].as_i64().unwrap();
        assert_eq!(app.store.task(child).unwrap().parent_id, Some(a));
        let (err, text) = call_tool(&app, bound.clone(), "report", json!({"result":"A revised result"}));
        assert!(err && text.contains("TASK_WAITING"), "A child must fence A's report, not report B: {text}");
        let (err, text) = call_tool(&app, bound, "state", json!({"mission":b}));
        assert!(!err, "{text}");
        assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b);
        assert_ne!(app.store.task(b).unwrap().result.as_deref(), Some("A revised result"));
    }

    #[test]
    fn m3_receipt_old_native_attention_cannot_replace_b_authority() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), false);
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", rusqlite::params![owner, a]).unwrap();
        let run = app.store.start_run(&owner, "resume", "A", "guarded", "", None).unwrap();
        app.store.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", rusqlite::params![owner, b]).unwrap();
        app.store.set_attention(&owner, "B approval only", None).unwrap();
        let bound = Bound::Native { session:owner.clone(), run };
        for (name, args) in [("clear_attention", json!({})), ("set_attention", json!({"message":"A approval"}))] {
            let (err, text) = call_tool(&app, bound.clone(), name, args);
            assert!(err && text.contains("RUN_CHANGED"), "{text}");
            assert_eq!(app.store.session(&owner).unwrap().attention_message.as_deref(), Some("B approval only"));
        }
    }

    #[test]
    fn m4_outcome_blocked_report_never_lands_in_done_or_review() {
        for initial in ["report", "update"] {
            let (app, d) = app();
            let me = session(&app, d.path(), "guarded");
            let task = app.store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().into(), title:"Work".into(),
                priority:"p2".into(), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            app.store.claim_task(task, &me).unwrap();
            let bound = Bound::Session(me.clone());
            if initial == "update" {
                let (err, text) = call_tool(&app, bound.clone(), "update",
                    json!({"mission":task,"status":"blocked","note":"Need dir"}));
                assert!(!err, "{text}");
            }
            let args = if initial == "report" {
                json!({"mission":task,"outcome":"blocked","result":"Missing repo access"})
            } else {
                json!({"mission":task,"result":"BLOCKED: Missing repo access"})
            };
            let (err, text) = call_tool(&app, bound.clone(), "report", args);
            assert!(!err, "{text}");
            assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["status"], "blocked");
            let blocked = app.store.task(task).unwrap();
            assert_eq!(blocked.status, "blocked");
            assert!(!blocked.reviewed);
            assert!(blocked.completed_at.is_none());
            let desk = app.store.desk().unwrap();
            let cards = desk["needs_you"].as_array().unwrap();
            assert!(cards.iter().any(|c| c["kind"] == "blocked_mission" && c["outcome"] == "blocked"));
            assert!(!cards.iter().any(|c| c["kind"] == "review"));
            let (err, text) = call_tool(&app, bound.clone(), "report",
                json!({"mission":task,"outcome":"partial","result":"Part 1 done, still need access"}));
            assert!(!err, "{text}");
            assert_eq!(app.store.task(task).unwrap().status, "blocked");
            let (err, _) = call_tool(&app, bound.clone(), "report",
                json!({"mission":task,"outcome":"completed","result":" \n "}));
            assert!(err);
            assert_eq!(app.store.task(task).unwrap().status, "blocked");
            let (err, text) = call_tool(&app, bound, "report",
                json!({"mission":task,"outcome":"completed","result":"All tests pass"}));
            assert!(!err, "{text}");
            assert_eq!(app.store.task(task).unwrap().status, "done");
            let desk = app.store.desk().unwrap();
            assert!(desk["needs_you"].as_array().unwrap().iter().any(|c| c["kind"] == "review"));
            assert!(!desk["needs_you"].as_array().unwrap().iter().any(|c| c["kind"] == "blocked_mission"));
        }
    }

    #[test]
    fn m4_outcome_partial_review_and_invalid_outcomes() {
        let (app, d) = app();
        let me = session(&app, d.path(), "guarded");
        let task = app.store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().into(), title:"Work".into(),
            priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        app.store.claim_task(task, &me).unwrap();
        let bound = Bound::Session(me);
        for outcome in [json!("success"), json!(null), json!(42)] {
            let (err, text) = call_tool(&app, bound.clone(), "report",
                json!({"mission":task,"outcome":outcome,"result":"Part 1 done"}));
            assert!(err, "invalid outcome accepted: {text}");
            assert_eq!(app.store.task(task).unwrap().status, "active");
        }
        let (err, text) = call_tool(&app, bound.clone(), "report",
            json!({"mission":task,"outcome":"partial","result":"Part 1 done"}));
        assert!(!err, "{text}");
        let done = app.store.task(task).unwrap();
        assert_eq!(done.status, "done");
        assert!(done.completed_at.is_some());
        assert_eq!(app.store.task_json(&done).unwrap()["outcome"], "partial");
        let desk = app.store.desk().unwrap();
        assert!(desk["needs_you"].as_array().unwrap().iter().any(|c| c["kind"] == "review" && c["outcome"] == "partial"));
        let (err, text) = call_tool(&app, bound, "report",
            json!({"mission":task,"outcome":"blocked","result":"Part 1 done"}));
        assert!(err && text.contains("TASK_CLOSED"), "{text}");
    }

    #[test]
    fn completing_unclaimed_work_is_refused() {
        let (app, d) = app();
        let me = session(&app, d.path(), "guarded");
        let t = app.store.create_tasks(vec![NewTask {
            workspace: d.path().to_string_lossy().to_string(), title: "A".into(), brief: String::new(),
            priority: "p2".into(), created_by: "operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let (err, text) = call_tool(&app, Bound::Session(me), "report", json!({"mission": t, "result": "done"}));
        assert!(err && text.contains("take it first"), "{text}");
    }

    #[test]
    fn round4_native_channel_delivery_binds_recipient_run_overrides() {
        for drift in ["permissions","environment"] {
            let (app,dir)=app();
            app.store.ensure_builtins("copilot",&dir.path().join("assistant")).unwrap();
            let id=session_as(&app,dir.path(),"autopilot",Some("writer"));
            let run=app.store.start_run(&id,"start","Work","autopilot","",None).unwrap();
            app.store.activate_run(&id,run,false,||Ok(())).unwrap();
            if drift=="permissions" {
                app.store.db().execute("UPDATE sessions SET permissions='guarded' WHERE id=?1",[&id]).unwrap();
            } else {
                app.store.db().execute("UPDATE sessions SET env='{\"ROUND4_ENV\":\"new-run-only\"}' WHERE id=?1",[&id]).unwrap();
            }
            let ws=app.store.session(&id).unwrap().workspace_id;
            let mut scope=Store::mutation_authority_in(&app.store.db()).unwrap();scope["approved"]=json!(true);
            Store::with_mutation_authority(Some(scope),|| {
                app.store.send_mail(Some(ws),None,None,"New context","NEW_RUN_OVERRIDE_CHANNEL")?;
                Ok(())
            }).unwrap();
            app.store.send_mail(Some(ws),None,None,"Ordinary","ORDINARY_CHANNEL_CONTROL").unwrap();
            let (error,text)=call_tool(&app,Bound::Native{session:id,run},"state",json!({}));
            assert!(!error,"{text}");
            assert!(!text.contains("NEW_RUN_OVERRIDE_CHANNEL"),"{drift}: channel mail cannot bypass the actual recipient's per-run override");
            assert!(text.contains("ORDINARY_CHANNEL_CONTROL"));
        }
    }

    #[test]
    fn round4_native_state_filters_board_and_inbox_with_the_same_ceiling() {
        for covered in [false,true] {
            let (app,dir)=app();
            app.store.ensure_builtins("copilot",&dir.path().join("assistant")).unwrap();
            let id=session_as(&app,dir.path(),"guarded",Some("writer"));
            let run=app.store.start_run(&id,"start","Work","guarded","",None).unwrap();
            app.store.activate_run(&id,run,false,||Ok(())).unwrap();
            if !covered { app.store.update_agent("writer",&json!({"mcp_off":["later-restriction"]}),"operator").unwrap(); }
            let ws=app.store.session(&id).unwrap().workspace_id;
            let mut scope=Store::mutation_authority_in(&app.store.db()).unwrap();scope["approved"]=json!(true);
            Store::with_mutation_authority(Some(scope),|| {
                app.store.send_mail(Some(ws),None,None,"Stamped channel","STAMPED_CHANNEL_BODY")?;
                app.store.send_mail(Some(ws),None,Some(&id),"Stamped direct","STAMPED_DIRECT_BODY")?;
                Ok(())
            }).unwrap();
            app.store.send_mail(Some(ws),None,None,"Ordinary channel","ORDINARY_CHANNEL_BODY").unwrap();
            app.store.send_mail(Some(ws),None,Some(&id),"Ordinary direct","ORDINARY_DIRECT_BODY").unwrap();
            let (error,text)=call_tool(&app,Bound::Native{session:id.clone(),run},"state",json!({}));
            assert!(!error,"{text}");
            let state:Value=serde_json::from_str(&text).unwrap();
            assert_eq!(state["board"].to_string().contains("STAMPED_CHANNEL_BODY"),covered,"native board bypass");
            assert_eq!(state["inbox"].to_string().contains("STAMPED_DIRECT_BODY"),covered);
            assert_eq!(state["inbox"].to_string().contains("STAMPED_CHANNEL_BODY"),covered);
            assert!(text.contains("ORDINARY_CHANNEL_BODY") && text.contains("ORDINARY_DIRECT_BODY"));
            assert!(json!(app.store.project_mail(ws,true,100).unwrap()).to_string().contains("STAMPED_CHANNEL_BODY"),
                "authenticated operator history remains complete");
        }
    }

    #[test]
    fn direct_mail_is_delivered_with_the_next_successful_tool_result() {
        let (app, d) = app();
        let sender = session(&app, d.path(), "guarded");
        let target = session(&app, d.path(), "guarded");
        let ws = app.store.session(&sender).unwrap().workspace_id;
        app.store.send_mail(Some(ws), Some(&sender), Some(&target), "Quarter", "Use fiscal").unwrap();
        let (err, text) = call_tool(&app, Bound::Session(target.clone()), "remember",
            json!({"title":"Fact","body":"A reusable finding"}));
        assert!(!err, "{text}");
        let result: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(result["agent_messages"][0]["body"], "Use fiscal");
        let (_, text) = call_tool(&app, Bound::Session(target), "messages", json!({}));
        assert!(serde_json::from_str::<Value>(&text).unwrap()["messages"].as_array().unwrap().is_empty());
    }

    #[test]
    fn waiting_for_a_reply_is_explicit_and_channels_cannot_request_it() {
        let (app, d) = app();
        let sender = session(&app, d.path(), "guarded");
        let target = session(&app, d.path(), "guarded");
        let (err, text) = call_tool(&app, Bound::Session(sender.clone()), "message",
            json!({"to":target,"subject":"Quarter","body":"Fiscal or calendar?","wait_for_reply":true}));
        assert!(!err, "{text}");
        assert_eq!(app.store.session(&sender).unwrap().waiting.as_deref(), Some("reply"));
        let (err, _) = call_tool(&app, Bound::Session(sender), "message",
            json!({"to":"all","subject":"Update","body":"Waiting","wait_for_reply":true}));
        assert!(err, "a channel cannot promise a reply");
    }

    #[test]
    fn agent_memory_and_channel_context_are_scoped_before_the_limit() {
        let (app, d) = app();
        let me = session(&app, d.path(), "guarded");
        let ws = app.store.session(&me).unwrap().workspace_id;
        let other = d.path().join("unrelated");
        std::fs::create_dir(&other).unwrap();
        let other_ws = app.store.workspace_id(&other.to_string_lossy()).unwrap();
        app.store.add_knowledge(Some(ws), "finding", "Saffron decision", "Project evidence", "", &me).unwrap();
        app.store.add_knowledge(None, "finding", "Saffron global", "Reusable guidance", "", "operator").unwrap();
        app.store.send_mail(Some(ws), None, None, "Project decision", "Fiscal").unwrap();
        for i in 0..15 {
            app.store.add_knowledge(Some(other_ws), "finding", &format!("Saffron private {i}"), "Other project", "", "operator").unwrap();
            app.store.send_mail(Some(other_ws), None, None, "Unrelated", "Not this project").unwrap();
        }
        let (err, text) = call_tool(&app, Bound::Session(me.clone()), "state", json!({}));
        assert!(!err, "{text}");
        let state: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(state["board"][0]["body"], "Fiscal");
        assert_eq!(state["project"]["memory"].as_array().unwrap().len(), 2);
        let (err, text) = call_tool(&app, Bound::Session(me), "recall", json!({"query":"Saffron"}));
        assert!(!err, "{text}");
        let hits: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(hits["results"].as_array().unwrap().len(), 2, "{text}");
    }

    #[test]
    fn an_isolated_work_folder_keeps_its_missions_project_context() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let workspace = d.path().to_string_lossy().to_string();
        let ws = app.store.workspace_id(&workspace).unwrap();
        let lead = app.store.create_tasks(vec![NewTask {
            workspace:workspace.clone(), title:"Lead".into(), priority:"p2".into(), created_by:"operator".into(),
            agent_id:Some("analyst".into()), ..Default::default()
        }]).unwrap()[0].id;
        app.store.create_tasks(vec![NewTask {
            workspace, title:"Draft".into(), priority:"p2".into(), created_by:"operator".into(),
            agent_id:Some("writer".into()), ..Default::default()
        }]).unwrap();
        let isolated = d.path().join("isolated-work-folder");
        std::fs::create_dir(&isolated).unwrap();
        let me = app.store.create_session(NewSession {
            name:"Lead".into(), workspace:isolated.to_string_lossy().to_string(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), task_id:Some(lead), agent_id:Some("analyst".into()),
            ..Default::default()
        }).unwrap().id;
        app.store.claim_task(lead, &me).unwrap();
        app.store.add_knowledge(Some(ws), "finding", "Fiscal decision", "Project evidence", "", "operator").unwrap();
        app.store.send_mail(Some(ws), None, None, "Channel", "Use fiscal").unwrap();
        let (err, text) = call_tool(&app, Bound::Session(me.clone()), "message",
            json!({"to":"Writer","subject":"Decision","body":"Use fiscal"}));
        assert!(!err, "{text}");
        let (err, text) = call_tool(&app, Bound::Session(me.clone()), "claim", json!({"scope":"evidence"}));
        assert!(!err, "{text}");
        let (err, text) = call_tool(&app, Bound::Session(me.clone()), "state", json!({}));
        assert!(!err, "{text}");
        let state: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(state["board"][0]["body"], "Use fiscal");
        assert_eq!(state["project"]["memory"][0]["body"], "Project evidence");
        assert_eq!(state["project"]["claims"].as_array().unwrap().len(), 1);
        let (err, text) = call_tool(&app, Bound::Session(me), "delegate",
            json!({"missions":[{"title":"Follow the evidence","agent":"writer","auto":false}]}));
        assert!(!err, "{text}");
        let delegated: Value = serde_json::from_str(&text).unwrap();
        let child = app.store.task(delegated["created"][0]["id"].as_i64().unwrap()).unwrap();
        assert_eq!(child.workspace_id, ws);
    }

    #[test]
    fn channel_history_cannot_delay_a_direct_reply_past_the_next_tool() {
        let (app, d) = app();
        let sender = session(&app, d.path(), "guarded");
        let target = session(&app, d.path(), "guarded");
        let ws = app.store.session(&target).unwrap().workspace_id;
        for i in 0..100 {
            app.store.send_mail(Some(ws), Some(&sender), None, "Channel", &format!("Update {i}")).unwrap();
        }
        app.store.wait_for_reply(&target).unwrap();
        app.store.send_mail(Some(ws), Some(&sender), Some(&target), "Reply", "Fiscal").unwrap();
        let (err, text) = call_tool(&app, Bound::Session(target.clone()), "remember", json!({"title":"Note","body":"Context"}));
        assert!(!err, "{text}");
        let result: Value = serde_json::from_str(&text).unwrap();
        assert!(result["agent_messages"].as_array().unwrap().iter().any(|m| m["body"] == "Fiscal"));
        assert!(app.store.session(&target).unwrap().waiting.is_none());
    }

    #[test]
    fn operator_can_allow_or_dismiss_a_message_budget_decision() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let sender = session(&app, d.path(), "guarded");
        let target = session(&app, d.path(), "guarded");
        let run = app.store.start_run(&target, "initial", "Work", "guarded", "", None).unwrap();
        app.store.end_run(run, Some(0), "ok").unwrap();
        app.store.set_state(&target, "idle", None).unwrap();
        app.store.db().execute("INSERT INTO message_budgets(scope,used) VALUES(?1,10)", [format!("conversation:{target}")]).unwrap();
        let ws = app.store.session(&target).unwrap().workspace_id;
        app.store.send_mail(Some(ws), Some(&sender), Some(&target), "Question", "Fiscal?").unwrap();
        assert!(!app.store.queue_mail_wake(&target).unwrap());
        let inbox = app.store.desk().unwrap();
        let card = inbox["needs_you"].as_array().unwrap().iter().find(|i| i["kind"] == "message_budget" && i["session_id"] == target).unwrap();
        let path = format!("/api/sessions/{target}/message-wakes");
        let (status, body) = crate::web::operator_call(&app, "POST", &path,
            Some(&json!({"action":"allow","scope":card["scope"],"decision_id":card["decision_id"]}))).unwrap();
        assert_eq!(status, 200, "{body}");
        assert!(app.store.queue_mail_wake(&target).unwrap());
        let s = app.store.session(&target).unwrap();
        assert_eq!(s.permissions, "guarded");
        assert_eq!(app.store.message_budget_context(&s).unwrap().1, json!({"used":11,"limit":20,"remaining":9}));
        let pending = app.store.peek_pending(&target).unwrap().unwrap();
        let run = app.store.start_run(&target, "agent_message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        app.store.end_run(run, Some(0), "ok").unwrap();
        app.store.set_state(&target, "idle", None).unwrap();
        app.store.db().execute("UPDATE message_budgets SET used=20 WHERE scope=?1", [format!("conversation:{target}")]).unwrap();
        app.store.send_mail(Some(ws), Some(&sender), Some(&target), "Again", "More?").unwrap();
        assert!(!app.store.queue_mail_wake(&target).unwrap());
        let card = app.store.desk().unwrap()["needs_you"].as_array().unwrap().iter()
            .find(|i| i["kind"] == "message_budget" && i["session_id"] == target).unwrap().clone();
        let (status, body) = crate::web::operator_call(&app, "POST", &path,
            Some(&json!({"action":"dismiss","scope":card["scope"],"decision_id":card["decision_id"]}))).unwrap();
        assert_eq!(status, 200, "{body}");
        let s = app.store.session(&target).unwrap();
        assert!(s.pending_prompt.is_none() && app.store.unread_direct_mail(&s).unwrap().is_empty());
        assert_eq!(app.store.message_budget_context(&s).unwrap().1["used"], 20);
        assert!(app.store.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn operator_project_and_mission_views_include_the_team_thread() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let me = session(&app, d.path(), "guarded");
        let workspace = d.path().to_string_lossy().to_string();
        let ws = app.store.session(&me).unwrap().workspace_id;
        let parent = app.store.create_tasks(vec![NewTask {
            workspace: workspace.clone(), title: "Lead".into(), priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let child = app.store.create_tasks(vec![NewTask {
            workspace, title:"Research".into(), priority:"p2".into(), created_by:"operator".into(), parent_id:Some(parent), ..Default::default()
        }]).unwrap()[0].id;
        app.store.send_mail(Some(ws), None, None, "Channel", "Project decision").unwrap();
        app.store.send_mail(Some(ws), Some(&me), Some(&format!("T-{child}")), "Evidence", "Use fiscal").unwrap();
        app.store.add_knowledge(Some(ws), "finding", "Decision", "Fiscal year", "", &me).unwrap();
        let (status, project) = crate::web::operator_call(&app, "GET", &format!("/api/projects/{ws}"), None).unwrap();
        assert_eq!(status, 200, "{project}");
        assert_eq!(project["channel"][0]["body"], "Project decision");
        assert_eq!(project["memory"][0]["body"], "Fiscal year");
        assert_eq!(project["missions"].as_array().unwrap().len(), 2);
        let (status, mission) = crate::web::operator_call(&app, "GET", &format!("/api/missions/{parent}"), None).unwrap();
        assert_eq!(status, 200, "{mission}");
        assert_eq!(mission["messages"][0]["body"], "Use fiscal");
        let (status, conversation) = crate::web::operator_call(&app, "GET", &format!("/api/sessions/{me}"), None).unwrap();
        assert_eq!(status, 200, "{conversation}");
        assert_eq!(conversation["messages"][0]["to_task"], child);
    }

    #[test]
    fn closing_a_wired_mission_closes_questions_without_stopping_the_external_conversation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        for action in ["cancel", "accept"] {
            let owner = app.store.create_session(NewSession {
                name:"External conversation".into(), workspace:d.path().to_string_lossy().to_string(),
                origin:"wired", tool:"other".into(), permissions:"guarded".into(), ..Default::default()
            }).unwrap().id;
            app.store.set_state(&owner, "running", None).unwrap();
            let task = app.store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
                created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            app.store.claim_task(task, &owner).unwrap();
            app.store.publish_questions(&owner, &json!({"title":"Clarify?","questions":[{"id":"q","headline":"Fiscal?"}]})).unwrap();
            if action == "accept" {
                app.store.complete_task(task, Some(&owner), "Original result").unwrap();
            }
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{task}/action"),
                Some(&json!({"action":action}))).unwrap();
            assert_eq!(status, 200, "{body}");
            assert!(app.store.session_waiting_set(&owner).unwrap().is_none(), "{action} must close the mission's question Inbox");
            assert_ne!(app.store.session(&owner).unwrap().state, "stopped", "Krino doesn't own the external process");
        }
    }

    #[test]
    fn closing_old_manual_work_preserves_the_current_conversations_questions_and_queue() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for action in ["accept", "cancel", "reassign", "follow_up"] {
            let (app, d) = app();
            app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
            let tasks = app.store.create_tasks(vec![
                NewTask { workspace:d.path().to_string_lossy().to_string(), title:"Old".into(), priority:"p2".into(), created_by:"operator".into(), ..Default::default() },
                NewTask { workspace:d.path().to_string_lossy().to_string(), title:"Current".into(), priority:"p2".into(), created_by:"operator".into(), ..Default::default() },
            ]).unwrap();
            let owner = session_as(&app, d.path(), "guarded", Some("writer"));
            app.store.claim_task(tasks[0].id, &owner).unwrap();
            app.store.complete_task(tasks[0].id, Some(&owner), "Old result").unwrap();
            app.store.claim_task(tasks[1].id, &owner).unwrap();
            app.store.publish_questions(&owner, &json!({"title":"Current work","questions":[{"id":"q","headline":"Fiscal?"}]})).unwrap();
            app.store.set_pending(&owner, "agent_message", "Context for current mission", false).unwrap();
            let ws = app.store.session(&owner).unwrap().workspace_id;
            app.store.claim_scope(ws, "current/report", &owner, 60).unwrap();
            let claims = app.store.active_claims(ws).unwrap();
            let before = app.store.session(&owner).unwrap();
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{}/action", tasks[0].id),
                Some(&json!({"action":action,"agent":"analyst","text":"Follow up"}))).unwrap();
            assert_eq!(status, 200, "{body}");
            assert!(app.store.session_waiting_set(&owner).unwrap().is_some(), "{action} must not close another mission's question");
            let after = app.store.session(&owner).unwrap();
            assert_eq!(after.state, before.state, "{action}");
            assert_eq!(after.pending_prompt, before.pending_prompt, "{action} must not consume another mission's queued context");
            assert_eq!(app.store.current_task(&after).unwrap().unwrap().id, tasks[1].id);
            assert_eq!(app.store.active_claims(ws).unwrap(), claims, "{action} must not release another mission's claims");
        }
    }

    fn manual_pair(app: &App, d: &std::path::Path, finished: bool) -> (String, i64, i64) {
        app.store.ensure_builtins("copilot", &d.join("assistant")).unwrap();
        let a = app.store.create_tasks(vec![NewTask {
            workspace:d.to_string_lossy().to_string(), title:"A".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let owner = session_as(app, d, "guarded", Some("writer"));
        app.store.claim_task(a, &owner).unwrap();
        if finished {
            app.store.complete_task(a, Some(&owner), "Original A result").unwrap();
        }
        let b = app.store.create_tasks(vec![NewTask {
            workspace:d.to_string_lossy().to_string(), title:"B".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        app.store.claim_task(b, &owner).unwrap();
        (owner, a, b)
    }

    #[test]
    fn a_manual_join_can_read_its_own_mission_without_switching_current_work() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), false);
        let child = app.store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"A child".into(), priority:"p2".into(),
            parent_id:Some(a), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let child = app.store.complete_task(child, None, "A's full result").unwrap();
        app.runner.on_task_completed(&child);
        assert!(app.store.peek_pending(&owner).unwrap().is_some());
        let (err, text) = call_tool(&app, Bound::Session(owner.clone()), "state", json!({"mission":format!("T-{a}")}));
        assert!(!err, "{text}");
        let state: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(state["mission"]["id"], a);
        assert_eq!(state["mission"]["subtasks"][0]["result"], "A's full result");
        assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b);
        let stranger = session_as(&app, d.path(), "guarded", Some("writer"));
        assert!(call_tool(&app, Bound::Session(stranger), "state", json!({"mission":a})).0);
        let hint = app.store.peek_pending(&owner).unwrap().unwrap().prompt;
        let argument = hint.split("krino-report with ").nth(1).unwrap().split_whitespace().next().unwrap();
        let (key, value) = argument.split_once('=').unwrap();
        let mut report = json!({"result":"Integrated A's evidence"});
        report[key] = serde_json::from_str(value).unwrap();
        let (err, text) = call_tool(&app, Bound::Session(owner), "report", report);
        assert!(!err, "{text}");
        assert_eq!(app.store.task(a).unwrap().status, "done", "following the actual join hint must report A");
        assert_eq!(app.store.task(b).unwrap().status, "active", "A's join must never complete B");
    }

    #[test]
    fn taking_reassigned_historical_work_cannot_steal_it_from_its_new_agent() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for target in ["analyst", "writer"] {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), false);
        app.store.start_run(&owner, "resume", "Working on B", "guarded", "", None).unwrap();
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{a}/action"),
            Some(&json!({"action":"reassign","agent":target}))).unwrap();
        assert_eq!(status, 200, "{body}");
        let (err, text) = call_tool(&app, Bound::Session(owner.clone()), "take_mission", json!({"mission":a}));
        assert!(err && text.contains("TASK_REASSIGNED"), "{text}");
        let reassigned = app.store.task(a).unwrap();
        assert_eq!((reassigned.status.as_str(), reassigned.agent_id.as_deref(), reassigned.owner_session.as_deref()),
            ("open", Some(target), None));
        assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b);
        assert_eq!(app.store.session(&owner).unwrap().state, "running");
        let fresh = session_as(&app, d.path(), "guarded", Some(target));
        let (err, text) = call_tool(&app, Bound::Session(fresh), "take_mission", json!({"mission":a}));
        assert!(!err, "{text}");
        }
    }

    #[test]
    fn m5_route_report_tool_carries_bounded_refs_and_route() {
        let (app, d) = app();
        let (owner, a, _) = manual_pair(&app, d.path(), false);
        let before = app.store.task(a).unwrap().status;
        let refs = json!([{"kind":"commit","label":"fix","value":"abc123"}]);
        for bad in [json!({"refs":[{"kind":"command","label":"x","value":"y"}]}), json!({"refs":[{"kind":"pr","label":"x"}]}),
            json!({"refs":vec![refs[0].clone(); 51]}), json!({"route":"a\nb"}), json!({"route":7}),
            json!({"refs":[{"kind":"file","label":"f","value":"a.md"}],"ref_excerpt":{"ref_index":0,"text":"x"}}), json!({"ref_excerpt":"x"}),
            json!({"ref_excerpt":null}), json!({"ref_proof":"x"}),
            json!({"refs":[{"kind":"file","label":"f","value":"a.md"}],"ref_proof":{"ref_index":0,"text":"x"}})] {
            let mut args = bad.clone();
            args["mission"] = json!(a);
            args["result"] = json!("Done");
            let (err, text) = call_tool(&app, Bound::Session(owner.clone()), "report", args);
            assert!(err, "{bad} was accepted: {text}");
            assert_eq!(app.store.task(a).unwrap().status, before, "{bad}");
        }
        let (err, text) = call_tool(&app, Bound::Session(owner.clone()), "report",
            json!({"mission":a,"result":"Done","refs":refs,"route":"small"}));
        assert!(!err, "{text}");
        let task = app.store.task(a).unwrap();
        assert_eq!((json!(task.refs), task.route.as_deref()), (refs.clone(), Some("small")));
        let (err, text) = call_tool(&app, Bound::Session(owner), "report",
            json!({"mission":a,"result":"Done","refs":refs,"route":"full"}));
        assert!(err && text.contains("TASK_CLOSED"), "a settled route cannot be replaced: {text}");
    }

    #[test]
    fn re_reporting_old_work_preserves_current_questions_and_claims() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), true);
        let ws = app.store.session(&owner).unwrap().workspace_id;
        app.store.claim_scope(ws, "current/report", &owner, 60).unwrap();
        let claims = app.store.active_claims(ws).unwrap();
        app.store.publish_questions(&owner, &json!({"title":"B's question","questions":[{"id":"q","headline":"Fiscal?"}]})).unwrap();
        let (err, text) = call_tool(&app, Bound::Session(owner.clone()), "report", json!({"mission":a,"result":"Original A result"}));
        assert!(!err, "{text}");
        assert_eq!(app.store.active_claims(ws).unwrap(), claims);
        assert!(app.store.session_waiting_set(&owner).unwrap().is_some());
        app.store.complete_task(b, Some(&owner), "B's result").unwrap();
        assert!(app.store.session_waiting_set(&owner).unwrap().is_none(),
            "current-work questions must close within the completion transaction, not in a later racy callback");
        assert!(app.store.active_claims(ws).unwrap().is_empty());
    }

    #[test]
    fn closing_an_old_scope_removes_only_its_wake_or_hold() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for action in ["accept", "cancel", "reassign", "follow_up", "reopen"] {
            for held in [false, true] {
                let (app, d) = app();
                let (owner, a, b) = manual_pair(&app, d.path(), true);
                let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
                let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
                app.store.end_run(run, Some(0), "ok").unwrap();
                app.store.set_state(&owner, "idle", None).unwrap();
                if held {
                    app.store.db().execute("INSERT INTO message_budgets(scope,used) VALUES(?1,10)", [format!("mission:{a}")]).unwrap();
                }
                app.store.send_mail(None, Some(&sender), Some(&format!("T-{a}")), "A context", "Old context").unwrap();
                assert_eq!(app.store.queue_mail_wake(&owner).unwrap(), !held);
                let selected = app.store.peek_pending(&owner).unwrap();
                if !held {
                    app.store.set_pending(&owner, "message", "Operator words for B", true).unwrap();
                }
                let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{a}/action"),
                    Some(&json!({"action":action,"agent":"analyst","text":"Follow up"}))).unwrap();
                assert_eq!(status, 200, "{body}");
                let s = app.store.session(&owner).unwrap();
                assert_eq!(s.state, "idle", "{action}, held={held}");
                assert!(s.waiting.is_none());
                assert_eq!(app.store.session_json(&s).unwrap()["message_budget_scope"], format!("mission:{b}"));
                if let Some(old) = selected {
                    let pending = app.store.peek_pending(&owner).unwrap().unwrap();
                    assert_eq!(pending.prompt, "Operator words for B");
                    assert!(pending.publish, "B's approval must survive removal of A's prefix");
                    assert!(app.store.start_run(&owner, "agent_message", &old.prompt, "guarded", "", Some(&old)).is_err());
                } else {
                    assert!(app.store.peek_pending(&owner).unwrap().is_none());
                    assert!(!app.store.desk().unwrap()["needs_you"].as_array().unwrap().iter().any(|i| i["kind"] == "message_budget"));
                }
            }
        }
    }

    #[test]
    fn closing_an_old_join_preserves_other_pending_words() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let (owner, a, _) = manual_pair(&app, d.path(), false);
        let child = app.store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"A child".into(), priority:"p2".into(),
            parent_id:Some(a), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let child = app.store.complete_task(child, None, "A result").unwrap();
        app.runner.on_task_completed(&child);
        app.store.set_pending(&owner, "message", "B's independent words", true).unwrap();
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{a}/action"),
            Some(&json!({"action":"cancel"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        let pending = app.store.peek_pending(&owner).unwrap().unwrap();
        assert_eq!(pending.prompt, "B's independent words");
        assert!(pending.publish);
    }

    #[test]
    fn following_up_current_work_preserves_another_missions_queue_or_hold() {
        for (held, finished) in [(true, true), (false, true), (true, false), (false, false)] {
            let (app, d) = app();
            let (owner, a, b) = manual_pair(&app, d.path(), true);
            if finished {
                app.store.complete_task(b, Some(&owner), "B's result").unwrap();
            }
            let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
            let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
            app.store.end_run(run, Some(0), "ok").unwrap();
            app.store.set_state(&owner, "idle", None).unwrap();
            if held {
                app.store.db().execute("INSERT INTO message_budgets(scope,used) VALUES(?1,10)", [format!("mission:{a}")]).unwrap();
            }
            app.store.send_mail(None, Some(&sender), Some(&format!("T-{a}")), "A context", "A's pending clarification").unwrap();
            assert_eq!(app.store.queue_mail_wake(&owner).unwrap(), !held);
            let selected = app.store.peek_pending(&owner).unwrap();
            let card = app.store.message_budget_card(&owner).unwrap();
            if held && !finished {
                app.store.publish_questions(&owner, &json!({
                    "title":"B's current question","questions":[{"id":"q","headline":"Proceed with current work?"}]
                })).unwrap();
            }
            app.store.set_pending(&owner, "message", "Independent operator words", true).unwrap();
            app.runner.follow_up_task(b, "New B detail").unwrap();
            let pending = app.store.peek_pending(&owner).unwrap().unwrap();
            assert!(pending.prompt.contains("Independent operator words") && pending.publish);
            assert!(pending.prompt.contains("New B detail"));
            if let Some(selected) = selected {
                assert!(!pending.prompt.contains(&selected.prompt), "B's approval must not cover A's historical wake");
                assert!(app.store.session(&owner).unwrap().pending_prompt.as_deref().unwrap().contains(&selected.prompt),
                    "A's historical wake must remain durable for a separate non-publishing batch");
            }
            if let Some(card) = card {
                let after = app.store.message_budget_card(&owner).unwrap().expect("B must not erase A's displayed decision");
                assert_eq!((after["scope"].clone(), after["decision_id"].clone()), (card["scope"].clone(), card["decision_id"].clone()));
                assert_eq!(app.store.task_message_budget(a).unwrap()["used"], 10);
            }
            assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b);
            assert!(app.store.sessions_with_pending().unwrap().iter().any(|s| s.id == owner),
                "held={held},finished={finished}: B's explicit follow-up can proceed without dismissing A's budget decision");
        }
    }

    #[test]
    fn reopening_current_work_retires_its_old_conversation_and_questions() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let task = app.store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Current work".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let owner = app.store.create_session(NewSession {
            name:"Old owner".into(), workspace:d.path().to_string_lossy().to_string(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), task_id:Some(task), ..Default::default()
        }).unwrap().id;
        app.store.claim_task(task, &owner).unwrap();
        app.store.publish_questions(&owner, &json!({"title":"Old question","questions":[{"id":"q","headline":"Fiscal?"}]})).unwrap();
        app.store.set_state(&owner, "needs_you", Some("questions")).unwrap();
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{task}/action"),
            Some(&json!({"action":"reopen"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(app.store.session(&owner).unwrap().state, "stopped");
        assert!(app.store.session_waiting_set(&owner).unwrap().is_none());
        assert!(app.store.task(task).unwrap().owner_session.is_none());
    }

    #[test]
    fn a_failed_start_cannot_restore_a_closed_missions_mail_over_current_work() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), true);
        let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
        let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
        app.store.end_run(run, Some(0), "ok").unwrap();
        app.store.set_state(&owner, "idle", None).unwrap();
        app.store.send_mail(None, Some(&sender), Some(&format!("T-{a}")), "A context", "Old context").unwrap();
        assert!(app.store.queue_mail_wake(&owner).unwrap());
        let pending = app.store.peek_pending(&owner).unwrap().unwrap();
        let failed = app.store.start_run(&owner, "agent_message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        app.store.set_pending(&owner, "message", "Current B words", true).unwrap();
        app.store.task_action(a, "accept").unwrap();
        app.store.end_run(failed, None, "failed_to_start").unwrap();
        app.store.restore_run_pending(failed).unwrap();
        let pending = app.store.peek_pending(&owner).unwrap().unwrap();
        assert_eq!((pending.kind.as_str(), pending.prompt.as_str(), pending.publish), ("message", "Current B words", true));
        assert_eq!(app.store.session(&owner).unwrap().state, "idle", "an obsolete failed startup must not strand B in running");
        assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b);
    }

    #[test]
    fn launch_revalidates_queued_scope_and_commits_only_stale_part_removal() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), true);
        let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
        let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
        app.store.end_run(run, Some(0), "ok").unwrap();
        app.store.set_state(&owner, "idle", None).unwrap();
        app.store.send_mail(None, Some(&sender), Some(&format!("T-{a}")), "A context", "Old context").unwrap();
        assert!(app.store.queue_mail_wake(&owner).unwrap());
        app.store.set_pending(&owner, "message", "Current B words", true).unwrap();
        let stale = app.store.peek_pending(&owner).unwrap().unwrap();
        // A persisted old queue must be checked against today's mission ownership too.
        app.store.db().execute("UPDATE tasks SET owner_session=NULL WHERE id=?1", [a]).unwrap();
        let count = app.store.run_count(&owner).unwrap();
        let error = app.store.start_run(&owner, "agent_message", &stale.prompt, "guarded", "", Some(&stale)).unwrap_err();
        assert_eq!(error.code, "PENDING_CHANGED");
        assert_eq!(app.store.run_count(&owner).unwrap(), count);
        let s = app.store.session(&owner).unwrap();
        assert_eq!(s.state, "idle");
        let pending = app.store.peek_pending(&owner).unwrap().unwrap();
        assert_eq!((pending.prompt.as_str(), pending.publish), ("Current B words", true));
        assert_eq!(app.store.session_json(&s).unwrap()["message_budget_scope"], format!("mission:{b}"));
    }

    #[test]
    fn historical_mutations_preserve_completed_manual_context_and_uuid_wakes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for action in ["accept", "cancel", "follow_up", "reassign", "report"] {
            let (app, d) = app();
            let (owner, a, b) = manual_pair(&app, d.path(), true);
            app.store.complete_task(b, Some(&owner), "B's original result").unwrap();
            app.store.db().execute("UPDATE tasks SET updated_at=CASE WHEN id=?1 THEN 1 ELSE 2 END WHERE id IN (?1,?2)", rusqlite::params![a,b]).unwrap();
            let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
            app.store.end_run(run, Some(0), "ok").unwrap();
            app.store.set_state(&owner, "idle", None).unwrap();
            assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b);
            let ws = app.store.session(&owner).unwrap().workspace_id;
            app.store.claim_scope(ws, "B/clarification", &owner, 60).unwrap();
            let claims = app.store.active_claims(ws).unwrap();
            if action == "report" {
                let (err, text) = call_tool(&app, Bound::Session(owner.clone()), "report", json!({"mission":a,"result":"Original A result"}));
                assert!(!err, "{text}");
            } else {
                let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{a}/action"),
                    Some(&json!({"action":action,"agent":"analyst","text":"Follow up"}))).unwrap();
                assert_eq!(status, 200, "{body}");
            }
            assert_eq!(app.store.current_task(&app.store.session(&owner).unwrap()).unwrap().unwrap().id, b, "{action}");
            assert_eq!(app.store.active_claims(ws).unwrap(), claims, "{action}");
            let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
            app.store.send_mail(None, Some(&sender), Some(&owner), "B clarification", "Clarify the result").unwrap();
            assert!(app.store.queue_mail_wake(&owner).unwrap(), "{action} must not suppress UUID clarification for B");
            assert_eq!(app.store.task_message_budget(b).unwrap()["used"], 1);
            assert_eq!(app.store.task_message_budget(a).unwrap()["used"], 0);
        }
    }

    #[test]
    fn a_message_budget_hold_does_not_strand_a_ready_team_join() {
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), true);
        let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
        let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
        app.store.end_run(run, Some(0), "ok").unwrap();
        app.store.set_state(&owner, "idle", None).unwrap();
        app.store.db().execute("INSERT INTO message_budgets(scope,used) VALUES(?1,10)", [format!("mission:{a}")]).unwrap();
        app.store.send_mail(None, Some(&sender), Some(&format!("T-{a}")), "A context", "No automatic allowance").unwrap();
        assert!(!app.store.queue_mail_wake(&owner).unwrap());
        let child = app.store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"B research".into(), priority:"p2".into(),
            parent_id:Some(b), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let child = app.store.complete_task(child, None, "B evidence").unwrap();
        app.runner.on_task_completed(&child);
        assert!(app.store.sessions_with_pending().unwrap().iter().any(|s| s.id == owner),
            "a legitimate team-result resume does not spend the exhausted message allowance");
        for (state, waiting) in [
            ("needs_you", Some("questions")), ("needs_you", Some("settled")),
            ("needs_you", Some("failed")), ("needs_you", Some("interrupted")),
            ("needs_you", Some("attention")), ("stopped", None), ("running", None),
        ] {
            app.store.set_state(&owner, state, waiting).unwrap();
            assert!(!app.store.sessions_with_pending().unwrap().iter().any(|s| s.id == owner), "{state}/{waiting:?}");
        }
        app.store.set_state(&owner, "needs_you", Some("message_budget")).unwrap();
        let operator = app.store.send_mail(None, None, Some(&owner), "Operator", "Read B's evidence").unwrap();
        let pending = app.store.peek_pending(&owner).unwrap().unwrap();
        app.store.start_run(&owner, "subtasks", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        assert_eq!(app.store.task_message_budget(a).unwrap()["used"], 10);
        assert_eq!(app.store.task_message_budget(b).unwrap()["used"], 0);
        assert_eq!(app.store.unread_mail(&app.store.session(&owner).unwrap(), true).unwrap()[0]["id"], operator);
    }

    #[test]
    fn independent_manual_teams_keep_separate_pending_joins() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), false);
        let children = app.store.create_tasks([a, b].into_iter().map(|parent| NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
            parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
        }).collect()).unwrap();
        let first = app.store.complete_task(children[0].id, None, "A's evidence").unwrap();
        app.runner.on_task_completed(&first);
        let a_prompt = app.store.peek_pending(&owner).unwrap().unwrap().prompt;
        let second = app.store.complete_task(children[1].id, None, "B's evidence").unwrap();
        app.runner.on_task_completed(&second);
        let both = app.store.peek_pending(&owner).unwrap().unwrap().prompt;
        let b_prompt = both.strip_prefix(&format!("{a_prompt}\n\n")).expect("B must join even when A's join is pending").to_owned();
        app.runner.on_task_completed(&first);
        assert_eq!(app.store.peek_pending(&owner).unwrap().unwrap().prompt, both, "an already-pending join must not duplicate");
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{a}/action"),
            Some(&json!({"action":"cancel"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        let pending = app.store.peek_pending(&owner).unwrap().unwrap();
        assert_eq!(pending.prompt, b_prompt);
        app.store.set_pending(&owner, "message", "B's operator words", true).unwrap();
        assert_eq!(app.store.peek_pending(&owner).unwrap().unwrap().prompt, format!("{b_prompt}\n\nB's operator words"));
        app.store.start_run(&owner, "subtasks", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let remaining = app.store.peek_pending(&owner).unwrap().unwrap();
        assert_eq!((remaining.prompt.as_str(), remaining.publish), ("B's operator words", true));
    }

    #[test]
    fn stale_message_decisions_cannot_act_on_a_new_scope_or_generation() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        let (owner, a, b) = manual_pair(&app, d.path(), true);
        let sender = session_as(&app, d.path(), "guarded", Some("analyst"));
        let run = app.store.start_run(&owner, "initial", "Work", "guarded", "", None).unwrap();
        app.store.end_run(run, Some(0), "ok").unwrap();
        app.store.set_state(&owner, "idle", None).unwrap();
        for id in [a, b] {
            app.store.db().execute("INSERT INTO message_budgets(scope,used) VALUES(?1,10)", [format!("mission:{id}")]).unwrap();
            app.store.send_mail(None, Some(&sender), Some(&format!("T-{id}")), "Context", "Pending").unwrap();
        }
        let card = || app.store.desk().unwrap()["needs_you"].as_array().unwrap().iter()
            .find(|i| i["kind"] == "message_budget").unwrap().clone();
        let decide = |c: &Value, action| crate::web::operator_call(&app, "POST", &format!("/api/sessions/{owner}/message-wakes"),
            Some(&json!({"action":action,"scope":c["scope"],"decision_id":c["decision_id"]}))).unwrap();
        assert!(!app.store.queue_mail_wake(&owner).unwrap());
        let old_a = card();
        assert!(old_a["decision_id"].as_str().is_some());
        assert_eq!(decide(&old_a, "dismiss").0, 200);
        assert!(!app.store.queue_mail_wake(&owner).unwrap());
        let old_b = card();
        for action in ["allow", "dismiss"] {
            let (status, body) = decide(&old_a, action);
            assert_eq!(status, 409, "{body}");
            assert_eq!(body["error"]["code"], "WAKE_DECISION_CHANGED");
        }
        assert_eq!(decide(&old_b, "dismiss").0, 200);
        app.store.send_mail(None, Some(&sender), Some(&format!("T-{b}")), "New B", "New generation").unwrap();
        assert!(!app.store.queue_mail_wake(&owner).unwrap());
        assert_ne!(card()["decision_id"], old_b["decision_id"]);
        assert_eq!(decide(&old_b, "dismiss").0, 409);
        assert_eq!(app.store.unread_direct_mail(&app.store.session(&owner).unwrap()).unwrap().len(), 1);
        assert_eq!(app.store.task_message_budget(b).unwrap()["limit"], 10);
        let before_reopen = card();
        app.store.task_action(b, "reopen").unwrap();
        let new_owner = session_as(&app, d.path(), "guarded", Some("writer"));
        app.store.claim_task(b, &new_owner).unwrap();
        assert_eq!(decide(&before_reopen, "allow").0, 409, "an old owner cannot extend a reopened mission's allowance");
        assert_eq!(app.store.task_message_budget(b).unwrap()["limit"], 10);
        assert_eq!(app.store.unread_direct_mail(&app.store.session(&new_owner).unwrap()).unwrap().len(), 1);
    }

    #[test]
    fn a_finished_parent_rejects_child_restarts_before_stopping_its_owner() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for accepted in [false, true] {
            for action in ["reopen", "reassign", "follow_up"] {
                let (app, d) = app();
                app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
                let workspace = d.path().to_string_lossy().to_string();
                let parent = app.store.create_tasks(vec![NewTask {
                    workspace:workspace.clone(), title:"Lead".into(), priority:"p2".into(),
                    agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
                }]).unwrap()[0].id;
                let child = app.store.create_tasks(vec![NewTask {
                    workspace, title:"Child".into(), priority:"p2".into(), parent_id:Some(parent),
                    agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
                }]).unwrap()[0].id;
                let owner = session_as(&app, d.path(), "guarded", Some("writer"));
                app.store.claim_task(child, &owner).unwrap();
                app.store.set_state(&owner, "idle", None).unwrap();
                app.store.complete_task(child, Some(&owner), "Original child result").unwrap();
                app.store.complete_task(parent, None, "Original parent result").unwrap();
                if accepted {
                    app.store.task_action(parent, "accept").unwrap();
                }
                let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{child}/action"),
                    Some(&json!({"action":action,"agent":"analyst","text":"Follow up"}))).unwrap();
                assert_eq!(status, 409, "accepted={accepted}, action={action}: {body}");
                assert_eq!(body["error"]["code"], "TASK_CLOSED", "{body}");
                let after = app.store.task(child).unwrap();
                assert_eq!(after.status, "done");
                assert_eq!(after.reviewed, accepted);
                assert_eq!(after.result.as_deref(), Some("Original child result"));
                assert_eq!(app.store.session(&owner).unwrap().state, "idle");
            }
        }
    }

    #[test]
    fn only_the_assistant_gets_the_operator_api() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let coder = session_as(&app, d.path(), "guarded", Some("coder"));
        let list = |id: &str| handle(&app, Bound::Session(id.to_owned()), json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).unwrap();
        let names = |v: Value| v["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap().to_owned()).collect::<Vec<_>>();
        let coder_tools = names(list(&coder));
        assert!(coder_tools.contains(&"delegate".to_string()) && !coder_tools.contains(&"create_tasks".to_string()));
        assert!(!coder_tools.contains(&"api".to_string()));
        let (err, text) = call_tool(&app, Bound::Session(coder.clone()), "api", json!({"method": "GET", "path": "/api/desk"}));
        assert!(err && text.contains("NOT_ALLOWED"), "{text}");
        let helper = app.runner.assistant_conversation().unwrap();
        assert!(names(list(&helper.id)).contains(&"api".to_string()));
        // Nobody but the operator talks to the assistant.
        let (err, text) = call_tool(&app, Bound::Session(coder), "message", json!({"to": helper.id, "subject": "hi", "body": "do X"}));
        assert!(err && text.contains("NOT_ALLOWED"), "{text}");
        let (err, text) = call_tool(&app, Bound::Session(helper.id.clone()), "api", json!({"method": "GET", "path": "/api/sessions/x/stream"}));
        assert!(err, "{text}");
    }

    #[test]
    fn m3_api_assistant_uses_same_routes_without_self_queue_authority() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let me = session_as(&app, d.path(), "guarded", Some("writer"));
        let helper = app.runner.assistant_conversation().unwrap();
        let bound = Bound::Session(helper.id);
        let (err, text) = call_tool(&app, bound.clone(), "api", json!({
            "method":"POST","path":"/api/routines","body":{
                "name":"API only","workspace":d.path(),"agent":"writer",
                "mission":{"title":"Check","brief":"Check","done_when":"Checked"},
                "repeat":{"kind":"interval","every_minutes":5}
            }
        }));
        assert!(!err, "{text}");
        let created: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(created["status"], 200, "{text}");
        let id = created["body"]["routine"]["id"].as_str().unwrap();
        let project = created["body"]["routine"]["workspace_id"].as_i64().unwrap();
        for target in ["assistant","Krino%20assistant"] {
            let (err, text) = call_tool(&app, bound.clone(), "api", json!({"method":"POST",
                "path":format!("/api/agents/{target}/queues/{project}/action"),
                "body":{"revision":0,"action":"pause"}}));
            assert!(err && text.contains("can't change itself"), "{text}");
        }
        let listed = handle(&app, Bound::Session(me.clone()), json!({"jsonrpc":"2.0","id":1,"method":"tools/list"})).unwrap();
        assert!(!listed["result"]["tools"].as_array().unwrap().iter().any(|t| t["name"] == "api" || t["name"] == "create_routine"));
        let (err, text) = call_tool(&app, Bound::Session(me.clone()), "api", json!({"method":"GET","path":"/api/routines"}));
        assert!(err && text.contains("NOT_ALLOWED"), "{text}");
        let before = app.store.routine(id).unwrap().to_json();
        app.store.db().execute_batch(
            "INSERT INTO addons(id,name,kind,version,source,contents,created_at,updated_at)
             VALUES('legacy-test','Legacy test','pack','1','{}','{\"host_tools\":[\"list_schedules\",\"set_schedule\",\"remove_schedule\"]}',1,1);
             INSERT INTO agent_addons(agent_id,addon_id) VALUES('writer','legacy-test');"
        ).unwrap();
        for (tool, args) in [
            ("list_schedules", json!({})),
            ("set_schedule", json!({"id":id,"schedule":{"every":"5m"}})),
            ("remove_schedule", json!({"id":id})),
        ] {
            let (err, text) = call_tool(&app, Bound::Session(me.clone()), tool, args);
            assert!(!text.contains("ADDON_REQUIRED"), "{text}");
            if tool == "list_schedules" {
                assert!(!err, "{text}");
                assert_eq!(text, "[]");
            } else if tool == "set_schedule" {
                assert!(err && text.contains("NOT_FOUND"), "{text}");
            } else {
                assert!(!err, "{text}");
                assert_eq!(serde_json::from_str::<Value>(&text).unwrap()["removed"], false);
            }
            assert!(!text.contains("API only"), "{text}");
            assert_eq!(app.store.routine(id).unwrap().to_json(), before);
        }
    }

    #[test]
    fn m5_pickup_inherited_delegation_preserves_ceiling_not_overlay() {
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        app.store.update_agent("coder",&json!({"mode":"standing"}),"operator").unwrap();
        let caller = session_as(&app,dir.path(),"read-only",Some("coder"));
        let safe = session_as(&app,dir.path(),"read-only",Some("coder"));
        let wider = session_as(&app,dir.path(),"guarded",Some("coder"));
        let (err,text) = call_tool(&app,Bound::Session(caller),"delegate",json!({"missions":[
            {"title":"manual","auto":false},{"title":"ordinary root"},
            {"title":"explicit permission","permissions":"read-only"}]}));
        assert!(!err,"{text}");
        let batch: Value = serde_json::from_str(&text).unwrap();
        let id = |index: usize| batch["created"][index]["id"].as_i64().unwrap();
        assert!(app.store.claim_task(id(0),&wider).is_err());
        assert!(matches!(app.store.claim_task(id(0),&safe).unwrap(),ClaimOutcome::Claimed));
        let root = app.store.dispatch_candidate(id(1)).unwrap().unwrap();
        assert_eq!(root.route,DispatchRoute::Standing);
        assert_eq!(root.settings.permissions,"read-only");
        let bound = app.store.bind_queued_task(&root,|_,_|"Ordinary root".into()).unwrap();
        assert_eq!(app.store.native_launch_inputs(&bound).unwrap().session.permissions,"read-only");
        let explicit = app.store.dispatch_candidate(id(2)).unwrap().unwrap();
        assert_eq!(explicit.owner,ConversationOwner::Fresh);
        assert!(app.store.claim_task(id(2),&safe).is_err());
    }

    #[test]
    fn m5_pickup_inherited_other_harness_preserves_standing_lane() {
        let (app,dir) = app();
        app.store.ensure_builtins("copilot",&dir.path().join("assistant")).unwrap();
        let coder = app.store.default_agent().unwrap().unwrap();
        app.store.update_agent(&coder.id,&json!({"mode":"standing","tool":"copilot"}),"operator").unwrap();
        let caller = app.store.create_session(NewSession{name:"connected".into(),workspace:dir.path().display().to_string(),
            origin:"wired",tool:"agency".into(),permissions:"read-only".into(),..Default::default()}).unwrap();
        let (err,text) = call_tool(&app,Bound::Session(caller.id),"delegate",json!({"missions":[
            {"title":"primary","agent":coder.id,"auto":true},{"title":"inherited harness","auto":true}]}));
        assert!(!err,"{text}");
        let made:Value = serde_json::from_str(&text).unwrap();
        let id = |i:usize| made["created"][i]["id"].as_i64().unwrap();
        let primary = app.store.dispatch_candidate(id(0)).unwrap().unwrap();
        let primary = app.store.bind_queued_task(&primary,|_,_|"Primary".into()).unwrap();
        let candidate = Store::dispatch_snapshot_in(&app.store.db(),id(1)).unwrap();
        assert_eq!(candidate.route,DispatchRoute::HarnessOverride);
        let ready = app.store.dispatch_candidate(id(1)).unwrap().unwrap();
        let separate = app.store.bind_queued_task(&ready,|_,_|"Separate".into()).unwrap();
        assert_eq!(separate.tool,"agency");
        assert_eq!(separate.permissions,"read-only");
        assert_ne!(separate.id,primary.id);
        assert_eq!(app.store.lane(&coder.id,caller.workspace_id).unwrap().session_id,Some(primary.id));
    }

    #[test]
    fn m5_step_profile_delegate_rejects_explicit_widening() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let me = session_as(&app, d.path(), "read-only", Some("coder"));
        let (err, _) = call_tool(&app, Bound::Session(me), "delegate", json!({"missions":[
            {"title":"wider","permissions":"guarded","auto":false}]}));
        assert!(err, "An explicit privilege increase must be rejected, not silently capped");
    }

    #[test]
    fn delegated_missions_run_as_an_agent_and_never_wider() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        app.store.update_agent("writer", &json!({"permissions": "autopilot"}), "t").unwrap();
        let me = session_as(&app, d.path(), "guarded", Some("coder"));
        let (err, text) = call_tool(&app, Bound::Session(me), "delegate", json!({"missions": [
            {"title": "draft", "agent": "Writer", "done_when": "a page exists", "auto": false},
            {"title": "mine", "auto": false}]}));
        assert!(!err, "{text}");
        let made = serde_json::from_str::<Value>(&text).unwrap()["created"].clone();
        let draft = app.store.task(made[0]["id"].as_i64().unwrap()).unwrap();
        assert_eq!(draft.agent_id.as_deref(), Some("writer"));
        assert_eq!(draft.permissions.as_deref(), Some("guarded"));
        assert_eq!(draft.done_when.as_deref(), Some("a page exists"));
        assert_eq!(draft.origin.as_deref(), Some("agent"));
        assert_eq!(draft.tool, None);
        let mine = app.store.task(made[1]["id"].as_i64().unwrap()).unwrap();
        assert_eq!(mine.agent_id.as_deref(), Some("coder"));
    }

    #[test]
    fn state_shows_done_when_and_where_to_reach_the_team() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let ws = d.path().to_string_lossy().to_string();
        let t = app.store.create_tasks(vec![NewTask { workspace: ws.clone(), title: "A".into(), priority: "p2".into(),
            created_by: "operator".into(), agent_id: Some("coder".into()), done_when: Some("a file exists".into()), ..Default::default() }]).unwrap()[0].id;
        let me = app.store.create_session(NewSession { name: "c".into(), workspace: ws, origin: "launched", tool: "copilot".into(),
            permissions: "guarded".into(), task_id: Some(t), agent_id: Some("coder".into()), ..Default::default() }).unwrap().id;
        let writer = session_as(&app, d.path(), "guarded", Some("writer"));
        let (err, text) = call_tool(&app, Bound::Session(me), "state", json!({}));
        assert!(!err, "{text}");
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["mission"]["done_when"], "a file exists");
        let w = v["team"].as_array().unwrap().iter().find(|a| a["id"] == "writer").unwrap().clone();
        assert!(w["conversations"].as_array().unwrap().iter().any(|c| c["id"] == writer.as_str()), "{w}");
    }

    #[test]
    fn only_the_assistant_s_own_conversation_holds_its_authority() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let helper = app.runner.assistant_conversation().unwrap();
        // Another conversation running as the assistant (made outside the normal paths) gets nothing.
        let stray = session_as(&app, d.path(), "guarded", Some("assistant"));
        let (err, text) = call_tool(&app, Bound::Session(stray), "api", json!({"method": "GET", "path": "/api/desk"}));
        assert!(err && text.contains("NOT_ALLOWED"), "{text}");
        // It can't change itself: its profile (by id or name), its add-ons, or its conversation.
        app.store.publish_questions(&helper.id, &json!({"title": "Go ahead?", "questions": [{"id": "q", "headline": "Archive Writer?"}]})).unwrap();
        let own_set = app.store.session_question_sets(&helper.id).unwrap()[0].id.clone();
        for (method, path, body) in [
            ("POST", format!("/api/questions/{own_set}/answers").as_str(), json!({"answers": [{"question_id": "q", "kind": "agent"}]})),
            ("POST", "/api/agents/assistant", json!({"permissions": "autopilot"})),
            ("POST", "/api/agents/Krino%20assistant/action", json!({"action": "archive"})),
            ("POST", "/api/addons/engineering/action", json!({"action": "attach", "agent": "assistant"})),
            ("POST", &format!("/api/sessions/{}/stop", helper.id), json!({})),
        ] {
            let e = crate::web::operator_call(&app, method, path, Some(&body)).unwrap_err();
            assert!(e.message.contains("can't change itself"), "{path}: {}", e.message);
        }
    }

    #[test]
    fn earlier_assistant_conversations_keep_the_hard_self_change_refusal() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let old = app.runner.assistant_conversation().unwrap();
        app.store.set_pending(&old.id, "message", "hello", false).unwrap();
        let pending = app.store.peek_pending(&old.id).unwrap().unwrap();
        app.store.start_run(&old.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        app.store.db().execute("UPDATE sessions SET state='idle' WHERE id=?1", [&old.id]).unwrap();
        let (fresh, created) = app.runner.fresh_assistant_conversation(&old.id).unwrap();
        assert!(created && fresh.id != old.id);
        app.store.publish_questions(&old.id, &json!({"title": "Old?", "questions": [{"id": "q", "headline": "Still?"}]})).unwrap();
        let old_set = app.store.session_question_sets(&old.id).unwrap()[0].id.clone();
        let approvals = app.store.db().query_row("SELECT COUNT(*) FROM approvals", [], |r| r.get::<_, i64>(0)).unwrap();
        for (path, body) in [
            (format!("/api/sessions/{}/stop", old.id), json!({})),
            (format!("/api/questions/{old_set}/answers"), json!({"answers": [{"question_id": "q", "kind": "agent"}]})),
        ] {
            let e = crate::web::operator_call(&app, "POST", &path, Some(&body)).unwrap_err();
            assert!(e.message.contains("can't change itself"), "{path}: {}", e.message);
        }
        let after = app.store.db().query_row("SELECT COUNT(*) FROM approvals", [], |r| r.get::<_, i64>(0)).unwrap();
        assert_eq!(approvals, after, "refused outright, never turned into an approval");
    }

    #[test]
    fn a_mission_can_be_edited_until_it_starts() {
        let (app, d) = app();
        app.store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let t = app.store.create_tasks(vec![NewTask { workspace: d.path().to_string_lossy().to_string(), title: "Draft".into(),
            priority: "p2".into(), auto:true, created_by: "operator".into(), agent_id: Some("writer".into()), ..Default::default() }]).unwrap()[0].id;
        let e = app.store.edit_task(t, &json!({"brief": "Two pages", "done_when": "two pages exist", "agent": "analyst", "model": "m1"}), "operator").unwrap();
        assert_eq!((e.brief.as_str(), e.done_when.as_deref(), e.agent_id.as_deref(), e.model.as_deref()), ("Two pages", Some("two pages exist"), Some("analyst"), Some("m1")));
        assert!(app.store.edit_task(t, &json!({"agent": "assistant"}), "operator").is_err());
        let me = session(&app, d.path(), "guarded");
        assert!(app.store.claim_task(t, &me).is_err());
        let candidate = app.store.dispatch_candidate(t).unwrap().unwrap();
        let bound = app.store.bind_queued_task(&candidate,|_,_| "Draft".into()).unwrap();
        assert_eq!(bound.model.as_deref(),Some("m1"));
        assert_eq!(app.store.edit_task(t, &json!({"brief": "x"}), "operator").unwrap_err().code, "TASK_STARTED");
    }

    fn operator_bound(app: &App, label: &str) -> Bound {
        let (_, key_id) = crate::auth::generate_operator_mcp_key(&app.store, label).unwrap();
        Bound::Operator { key_id, label: label.into() }
    }

    fn revoke_fixture_operator(app: &App, bound: &Bound) {
        let Bound::Operator { key_id, .. } = bound else { panic!("expected operator key") };
        assert!(crate::auth::revoke_operator_mcp_key(&app.store, key_id).unwrap());
    }

    fn assistant_message_counts(app: &App) -> (i64, i64, i64, i64) {
        let db = app.store.db();
        (
            db.query_row("SELECT COUNT(*) FROM operator_messages", [], |r| r.get(0)).unwrap(),
            db.query_row("SELECT COUNT(*) FROM message_receipts", [], |r| r.get(0)).unwrap(),
            db.query_row("SELECT COUNT(*) FROM message_intents", [], |r| r.get(0)).unwrap(),
            db.query_row("SELECT COUNT(*) FROM audit WHERE actor='operator:cli' AND action='mcp.api'", [], |r| r.get(0)).unwrap(),
        )
    }

    fn post_operator_assistant_message(app: &Shared, operator: &Bound, body: &Value) -> Value {
        let (err, text) = call_tool(app, operator.clone(), "api", json!({
            "method": "POST", "path": "/api/assistant/message", "body": body
        }));
        assert!(!err, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    #[test]
    fn operator_mcp_assistant_message_allows_exact_route_with_replay_conflict_and_audit() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let assistant = app.runner.assistant_conversation().unwrap();
        let operator = operator_bound(&app, "cli");
        let api = |body: Value| call_tool(&app, operator.clone(), "api", json!({
            "method": "POST", "path": "/api/assistant/message", "body": body
        }));
        let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap();

        let (err, text) = api(json!({"text": "hello"}));
        assert!(!err, "{text}");
        let first = parse(&text);
        assert_eq!(first["status"], 200, "{text}");
        assert_eq!(first["body"]["session_id"], assistant.id.as_str(), "{text}");
        assert!(first["body"]["delivery"].as_str().is_some_and(|delivery| !delivery.is_empty()), "{text}");
        assert!(first["body"].get("request_id").is_none(), "{text}");

        let audit: Vec<(String, String, String)> = {
            let db = app.store.db();
            let mut q = db.prepare("SELECT actor,action,subject FROM audit WHERE actor='operator:cli' ORDER BY id").unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
                .collect::<std::result::Result<_, _>>().unwrap()
        };
        assert_eq!(audit, vec![(
            "operator:cli".into(), "mcp.api".into(), "/api/assistant/message".into()
        )]);

        let body = json!({"text": "with receipt", "request_id": "req-1"});
        let (err, text) = api(body.clone());
        assert!(!err, "{text}");
        let receipt = parse(&text);
        assert_eq!(receipt["status"], 200, "{text}");
        assert_eq!(receipt["body"]["request_id"], "req-1", "{text}");
        assert_eq!(receipt["body"]["session_id"], assistant.id.as_str(), "{text}");
        let after_send = assistant_message_counts(&app);

        let (err, text) = api(body.clone());
        assert!(!err, "{text}");
        let replay = parse(&text);
        assert_eq!(replay["status"], 200, "{text}");
        assert_eq!(replay["body"], receipt["body"], "replay must return the same receipt");
        let replay_counts = assistant_message_counts(&app);
        assert_eq!(
            (replay_counts.0, replay_counts.1, replay_counts.2),
            (after_send.0, after_send.1, after_send.2),
            "replay must not add a queued message, receipt or pending intent"
        );

        let (err, text) = api(json!({"text": "changed body", "request_id": "req-1"}));
        assert!(!err, "{text}");
        let conflict = parse(&text);
        assert_eq!(conflict["status"], 409, "{text}");
        assert_eq!(conflict["body"]["error"]["code"], "MESSAGE_ID_CONFLICT", "{text}");
        let conflict_counts = assistant_message_counts(&app);
        assert_eq!(
            (conflict_counts.0, conflict_counts.1, conflict_counts.2),
            (after_send.0, after_send.1, after_send.2),
            "conflict must not add a queued message, receipt or pending intent"
        );

        let authority = Store::mutation_authority_in(&app.store.db()).unwrap();
        session(&app, dir.path(), "guarded");
        assert_ne!(Store::mutation_authority_in(&app.store.db()).unwrap(), authority);
        assert_eq!(post_operator_assistant_message(&app, &operator, &body), receipt,
            "an unrelated authority change must not invalidate the receipt");
        assert_eq!(app.runner.send_message(None, &body).unwrap_err().code, "MESSAGE_ID_CONFLICT",
            "the native desk view must not replay an operator MCP receipt");
        assert_eq!(assistant_message_counts(&app),
            (after_send.0, after_send.1, after_send.2, after_send.3 + 3),
            "both replays and the conflict must be audited without adding message rows");
    }

    #[test]
    fn operator_mcp_assistant_message_replays_while_active_message_is_undelivered() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let assistant = app.runner.assistant_conversation().unwrap();
        let operator = operator_bound(&app, "cli");
        app.runner.reserve_for_test(&assistant.id).unwrap();
        app.store.start_run(&assistant.id, "start", "Earlier turn", "guarded", "", None).unwrap();

        let body = json!({"text": "wait for the next tool result", "request_id": "undelivered"});
        let first = post_operator_assistant_message(&app, &operator, &body);
        assert_eq!(first["status"], 200, "{first}");
        assert_eq!(first["body"], json!({
            "session_id": assistant.id, "delivery": "next_tool_result", "request_id": "undelivered"
        }));
        assert_eq!(assistant_message_counts(&app), (1, 1, 0, 1));
        assert!(app.store.has_operator_messages(&assistant.id).unwrap());

        assert_eq!(post_operator_assistant_message(&app, &operator, &body), first);
        assert!(app.store.has_operator_messages(&assistant.id).unwrap());
        assert_eq!(assistant_message_counts(&app), (1, 1, 0, 2));
    }

    #[test]
    fn operator_mcp_assistant_message_replay_still_requires_current_watch_approval() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let assistant = app.runner.assistant_conversation().unwrap();
        let operator = operator_bound(&app, "cli");
        let body = json!({"text": "already sent", "request_id": "watch-replay"});
        let first = post_operator_assistant_message(&app, &operator, &body);
        assert_eq!(first["status"], 200, "{first}");
        let (queued, receipts, intents, audited) = assistant_message_counts(&app);
        assert_eq!((receipts, intents), (1, 0));

        app.store.tx(|c| Store::mark_assistant_watch_in(c, &assistant.id)).unwrap();
        let ack_key = format!("assistant-watch-ack:{}", assistant.id);
        let ack = app.store.meta(&ack_key).unwrap();
        let refused = post_operator_assistant_message(&app, &operator, &body);
        assert_eq!(refused["status"], 403, "{refused}");
        assert_eq!(refused["body"]["error"]["code"], "APPROVAL_REQUIRED", "{refused}");
        assert_eq!(assistant_message_counts(&app), (queued, receipts, intents, audited + 1));

        let approval = app.store.approval(refused["body"]["approval_id"].as_str().unwrap()).unwrap();
        assert_eq!(approval.scope_kind, "api_mutation");
        app.store.decide_approval(&approval.id, &approval.decision_id, ApprovalDecision::Approve {
            expires_at: Some(now_ms() + 60_000), max_uses: Some(1), add_to_project_dirs: false,
        }, now_ms()).unwrap();
        assert_eq!(post_operator_assistant_message(&app, &operator, &body), first);
        assert_eq!(app.store.approval(&approval.id).unwrap().uses, 0, "replay must not spend the grant");
        assert_eq!(app.store.meta(&ack_key).unwrap(), ack, "replay must not acknowledge the watch");
        assert_eq!(assistant_message_counts(&app), (queued, receipts, intents, audited + 2));
    }

    #[test]
    fn operator_mcp_assistant_message_receipts_are_key_bound_with_desk_wide_conflicts() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let assistant = app.runner.assistant_conversation().unwrap();
        let operator = operator_bound(&app, "cli");
        let other = operator_bound(&app, "other");
        let body = json!({"text": "one send", "request_id": "shared-id"});
        let first = post_operator_assistant_message(&app, &operator, &body);
        assert_eq!(first["status"], 200, "{first}");
        let (queued, receipts, intents, audited) = assistant_message_counts(&app);
        assert_eq!(post_operator_assistant_message(&app, &operator,
            &json!({"request_id": "shared-id", "text": "one send"})), first);

        app.store.tx(|c| Store::mark_assistant_watch_in(c, &assistant.id)).unwrap();
        let assert_conflict = |bound| {
            let result = post_operator_assistant_message(&app, bound, &body);
            assert_eq!(result["status"], 409, "{result}");
            assert_eq!(result["body"]["error"]["code"], "MESSAGE_ID_CONFLICT");
        };
        assert_conflict(&other);
        revoke_fixture_operator(&app, &operator);
        assert_conflict(&operator_bound(&app, "cli"));
        assert_eq!(assistant_message_counts(&app), (queued, receipts, intents, audited + 2));
        assert!(app.store.pending_approvals(now_ms()).unwrap().is_empty(), "a collision must not create a watch card");
    }

    #[test]
    fn operator_mcp_assistant_message_rejects_legacy_receipts_without_a_key_id() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let operator = operator_bound(&app, "cli");
        let body = json!({"text": "legacy send", "request_id": "legacy-receipt"});
        assert_eq!(post_operator_assistant_message(&app, &operator, &body)["status"], 200);
        let (queued, receipts, intents, audited) = assistant_message_counts(&app);
        let mut old_full_scope = Store::mutation_authority_in(&app.store.db()).unwrap();
        old_full_scope["operands"] = json!([]);
        old_full_scope["approved"] = json!(false);
        old_full_scope["approval"] = Value::Null;
        for old in [json!("operator_mcp_assistant_message"), old_full_scope] {
            app.store.db().execute("UPDATE message_receipts SET authority=?1 WHERE request_id='legacy-receipt'",
                [old.to_string()]).unwrap();
            let denied = post_operator_assistant_message(&app, &operator, &body);
            assert_eq!(denied["status"], 409, "{denied}");
            assert_eq!(denied["body"]["error"]["code"], "MESSAGE_ID_CONFLICT", "{denied}");
        }
        assert_eq!(assistant_message_counts(&app), (queued, receipts, intents, audited + 2));
    }

    #[test]
    fn operator_mcp_assistant_message_watch_grants_do_not_transfer_between_keys() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for replace in [false, true] {
            let (app, dir) = app();
            app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
            let assistant = app.runner.assistant_conversation().unwrap();
            app.store.tx(|c| Store::mark_assistant_watch_in(c, &assistant.id)).unwrap();
            let operator = operator_bound(&app, "cli");
            let body = json!({"text": "watch input", "request_id": "grant-key"});
            let approve = |bound| {
                let result = post_operator_assistant_message(&app, bound, &body);
                assert_eq!(result["status"], 403, "{result}");
                assert_eq!(result["body"]["error"]["code"], "APPROVAL_REQUIRED");
                let a = app.store.approval(result["body"]["approval_id"].as_str().unwrap()).unwrap();
                app.store.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Approve {
                    expires_at: None, max_uses: Some(1), add_to_project_dirs: false,
                }, now_ms()).unwrap()
            };
            let first = approve(&operator);
            if replace { revoke_fixture_operator(&app, &operator); }
            let other = operator_bound(&app, if replace { "cli" } else { "other" });
            let second = approve(&other);
            assert_ne!(second.id, first.id);
            let (queued, receipts, intents, _) = assistant_message_counts(&app);
            assert_eq!((queued, receipts, intents), (0, 0, 0));
            assert_eq!(post_operator_assistant_message(&app, &other, &body)["status"], 200);
            assert_eq!(app.store.approval(&first.id).unwrap().uses, 0);
            assert_eq!(app.store.approval(&second.id).unwrap().uses, 1);
        }
    }

    #[test]
    fn operator_mcp_assistant_message_rejects_bad_bodies_and_path_variants_without_side_effects() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        app.runner.assistant_conversation().unwrap();
        let operator = operator_bound(&app, "cli");
        let before = assistant_message_counts(&app);

        let mut calls = vec![
            json!({"method": "POST", "path": "/api/assistant/message"}),
            json!({"method": "POST", "path": "/api/assistant/message", "body": null}),
            json!({"method": "POST", "path": "/api/assistant/message", "body": "text"}),
            json!({"method": "POST", "path": "/api/assistant/message", "body": []}),
            json!({"method": "POST", "path": "/api/assistant/message", "body": 7}),
        ];
        for body in [
            json!({}),
            json!({"text": null}),
            json!({"text": ""}),
            json!({"text": "  \n\t"}),
            json!({"text": 7}),
            json!({"text": "ok", "undo": true}),
            json!({"text": "ok", "undo": false}),
            json!({"text": "ok", "session_id": null}),
            json!({"text": "ok", "session_id": "other"}),
            json!({"text": "ok", "overrides": {}}),
            json!({"text": "ok", "extra": null}),
            json!({"text": "ok", "request_id": null}),
            json!({"text": "ok", "request_id": 7}),
            json!({"text": "ok", "request_id": ""}),
            json!({"text": "ok", "request_id": "   "}),
            json!({"text": "ok", "request_id": " \u{2003} "}),
            json!({"text": "ok", "request_id": "bad\nid"}),
            json!({"text": "ok", "request_id": "a".repeat(129)}),
            json!({"text": "ok", "request_id": "bad\u{7f}id"}),
        ] {
            calls.push(json!({"method": "POST", "path": "/api/assistant/message", "body": body}));
        }
        for args in calls {
            let (err, text) = call_tool(&app, operator.clone(), "api", args);
            assert!(err && text.contains("BAD_REQUEST"), "{text}");
        }
        assert_eq!(assistant_message_counts(&app), before, "invalid bodies must not queue, send or audit");

        let path_cases = [
            ("GET", "/api/assistant/message"),
            ("PUT", "/api/assistant/message"),
            ("DELETE", "/api/assistant/message"),
            ("PATCH", "/api/assistant/message"),
            ("post", "/api/assistant/message"),
            ("POST", "/api/assistant/message?x=1"),
            ("POST", "/api/assistant/message/"),
            ("POST", "/api/%61ssistant/message"),
            ("POST", "/api/assistant/%6dessage"),
            ("POST", "/api//assistant/message"),
            ("POST", "/api/assistant//message"),
            ("POST", " /api/assistant/message"),
            ("POST", "/api/assistant/message "),
            ("POST", "/api/assistant%2Fmessage"),
            ("POST", "/api/assistant/history"),
            ("POST", "/api/assistant/fresh"),
            ("POST", "/api/assistant/open"),
        ];
        for (method, path) in path_cases {
            let (err, text) = call_tool(&app, operator.clone(), "api", json!({
                "method": method, "path": path, "body": {"text": "not allowed"}
            }));
            assert!(err && text.contains("BAD_REQUEST"), "{method} {path}: {text}");
        }
        assert_eq!(assistant_message_counts(&app), before, "refused routes must not queue, send or audit");
    }

    #[test]
    fn operator_mcp_assistant_message_enforces_text_and_request_id_boundaries() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        app.runner.assistant_conversation().unwrap();
        let operator = operator_bound(&app, "cli");
        let api = |body: Value| call_tool(&app, operator.clone(), "api", json!({
            "method": "POST", "path": "/api/assistant/message", "body": body
        }));
        let parse = |text: &str| serde_json::from_str::<Value>(text).unwrap();

        let (err, text) = api(json!({"text": "a".repeat(8000)}));
        assert!(!err, "{text}");
        assert_eq!(parse(&text)["status"], 200, "{text}");
        let after_text_max = assistant_message_counts(&app);

        let (err, text) = api(json!({"text": "a".repeat(8001)}));
        assert!(err && text.contains("BAD_REQUEST"), "{text}");
        assert_eq!(assistant_message_counts(&app), after_text_max, "8001-byte text must have no side effects");

        let request_id = "r".repeat(128);
        let (err, text) = api(json!({"text": "ok", "request_id": request_id}));
        assert!(!err, "{text}");
        let receipt = parse(&text);
        assert_eq!(receipt["status"], 200, "{text}");
        assert_eq!(receipt["body"]["request_id"], request_id, "{text}");
        let after_id_max = assistant_message_counts(&app);

        for bad_id in ["r".repeat(129), "line\nbreak".into(), "tab\tid".into(), "del\u{7f}id".into()] {
            let (err, text) = api(json!({"text": "ok", "request_id": bad_id}));
            assert!(err && text.contains("BAD_REQUEST"), "{bad_id:?}: {text}");
        }
        assert_eq!(assistant_message_counts(&app), after_id_max, "invalid request IDs must have no side effects");
    }

    #[test]
    fn operator_mcp_assistant_message_keeps_other_callers_denied() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (app, dir) = app();
        app.store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let assistant = app.runner.assistant_conversation().unwrap();
        let ordinary = session_as(&app, dir.path(), "guarded", Some("coder"));
        let before = assistant_message_counts(&app);
        let send = json!({
            "method": "POST", "path": "/api/assistant/message", "body": {"text": "nope"}
        });

        let (err, text) = call_tool(&app, Bound::Session(assistant.id.clone()), "api", send.clone());
        assert!(err && text.contains("BAD_REQUEST"), "assistant api tool must stay denied: {text}");
        let (err, text) = call_tool(&app, Bound::Session(ordinary.clone()), "api", send.clone());
        assert!(err && text.contains("NOT_ALLOWED"), "ordinary session api tool must stay denied: {text}");
        let (err, text) = call_tool(&app, Bound::Session(ordinary.clone()), "message", json!({
            "to": assistant.id, "subject": "hi", "body": "bypass"
        }));
        assert!(err && text.contains("NOT_ALLOWED"), "ordinary session message to assistant must stay denied: {text}");
        let (err, text) = call_tool(&app, Bound::Relay {
            key_id: "relay-1".into(), label: "relay".into()
        }, "api", send);
        assert!(err && text.contains("NOT_ALLOWED"), "relay must stay denied: {text}");
        assert_eq!(assistant_message_counts(&app), before, "denied callers must not queue, send or audit");
    }
}
