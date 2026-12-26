//! Authenticated M4 controls; execution and fencing remain Store responsibilities.
use super::automation::{body, revision};
use super::*;
use axum::Extension;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/reviewed-missions", post(start_reviewed_mission))
        .route("/api/workflows", get(workflows).post(create_workflow))
        .route(
            "/api/workflows/{id}",
            get(workflow).post(edit_workflow).delete(archive_workflow),
        )
        .route("/api/workflows/{id}/runs", post(start_workflow))
        .route("/api/workflows/{id}/preview-step", post(preview_step))
        .route("/api/workflow-runs", get(workflow_runs))
        .route("/api/workflow-runs/{id}", get(workflow_run))
        .route("/api/workflow-runs/{id}/gates/{step}", post(gate))
        .route("/api/workflow-runs/{id}/pause", post(pause_workflow_run))
        .route("/api/workflow-runs/{id}/resume", post(resume_workflow_run))
        .route("/api/workflow-runs/{id}/intent-verification", post(resolve_intent_verification))
        .route("/api/workflow-runs/{id}/cancel", post(cancel_workflow_run))
        .route("/api/workflow-runs/{id}/bindings", post(rebind_workflow_role))
        .route("/api/events", post(emit_event))
        .route("/api/approvals", get(approvals))
        .route("/api/approvals/{id}", get(approval_receipt))
        .route("/api/approvals/{id}/decision", post(decide_approval))
        .route("/api/approvals/{id}/revoke", post(revoke_approval))
        .route("/api/watches", get(watches).post(create_watch))
        .route("/api/watches/{id}", axum::routing::delete(delete_watch))
        .route("/api/watches/budget/acknowledge", post(acknowledge_budget))
        // GitHub Connections slice: first-class connections, their
        // agent grants, trust grants, OAuth and the webhook receiver.
        // The webhook and the OAuth callback are the only routes here
        // without the operator() gate (the webhook is HMAC-verified,
        // the callback is state-nonce verified).
        .route("/api/connections", get(list_connections).post(create_connection))
        .route("/api/connections/oauth/start", post(oauth_start))
        .route("/api/connections/oauth/callback", post(oauth_callback))
        .route(
            "/api/connections/{id}",
            get(get_connection).post(update_connection).delete(revoke_connection),
        )
        .route("/api/connections/{id}/test", post(test_connection))
        .route(
            "/api/connections/{id}/board",
            post(map_connection_board).delete(unmap_connection_board),
        )
        .route("/api/connections/{id}/boards", get(connection_boards))
        .route("/api/connections/{id}/board/items", get(connection_board_items))
        .route("/api/connections/{id}/board/items/{item_id}", get(connection_board_item))
        .route("/api/connections/{id}/rotate-secret", post(rotate_connection_secret))
        .route("/api/connections/{id}/webhook", post(connection_webhook))
        .route("/api/agents/{id}/connections", get(list_agent_connections).post(grant_agent_connection))
        .route(
            "/api/agents/{id}/connections/{conn}",
            axum::routing::delete(ungrant_agent_connection),
        )
        .route("/api/workflows/{id}/trust-grant", post(grant_workflow_trust).delete(revoke_workflow_trust))
        .route("/api/workflows/{id}/trust-grant", get(get_workflow_trust))
        .route("/api/workflow-triggers", get(list_workflow_triggers).post(create_workflow_trigger))
        .route("/api/workflow-triggers/{id}", axum::routing::delete(delete_workflow_trigger))
}

fn project_filter(query: &HashMap<String, String>) -> Result<Option<i64>> {
    query
        .get("project_id")
        .map(|s| s.parse().map_err(|_| bad("project_id must be an integer")))
        .transpose()
}

fn flag(query: &HashMap<String, String>, key: &str) -> bool {
    query.get(key).is_some_and(|s| s == "1" || s == "true")
}

async fn workflows(
    State(app): State<Shared>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        Ok(Json(
            json!({"blueprints":app.store.workflow_blueprints()?,"workflows":app.store.workflows(flag(&q,"archived"))?
        .iter().map(WorkflowRow::to_json).collect::<Vec<_>>()}),
        ))
    })
    .await
}

async fn create_workflow(State(app): State<Shared>, h: HeaderMap, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["name", "description", "definition"])?;
    blocking(move || {
        Ok(Json(
            json!({"workflow":app.store.create_workflow(&input,now_ms())?.to_json()}),
        ))
    })
    .await
}

async fn workflow(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        Ok(Json(json!({"workflow":app.store.workflow(&id)?.to_json(),
        "runs":app.store.workflow_runs(Some(&id),None,100)?})))
    })
    .await
}

async fn preview_step(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes,&["step_key","project_id"])?;
    blocking(move || {
        fn find<'a>(steps: &'a [WorkflowStep], key: &str) -> Option<&'a StepKind> {
            steps.iter().find_map(|s| if s.key == key { Some(&s.kind) }
                else if let StepKind::Parallel { steps } = &s.kind { find(steps,key) } else { None })
        }
        let workflow = app.store.workflow(&id)?;
        let (definition,workflow_revision) = (workflow.definition,workflow.revision);
        let step = find(&definition.steps,req_str(&input,"step_key")?).ok_or_else(|| not_found("No such workflow step"))?;
        let StepKind::Mission { agent, stance, extra_addons, tool, model, permissions, isolation, .. } = step else {
            return Err(bad("Only mission steps have agent profiles"));
        };
        let (profile,settings) = {
            let c = app.store.db();
            let base = Store::agent_in(&c,agent)?;
            if base.archived { return Err(bad("Step agent is archived")); }
            let mut composed = Store::composed_agent_in(&c,&base,stance.as_deref(),extra_addons)?;
            // A definition has no execution project until selected. Never borrow the agent's home grants.
            composed.workspace_id = None;
            composed.project = None;
            let mut profile = Store::profile_inputs_in(&c,&composed)?;
            if let Some(project) = input.get("project_id") {
                let project = project.as_i64().ok_or_else(|| bad("project_id must be an integer"))?;
                let logical_path: String = c.query_row("SELECT path FROM workspaces WHERE id=?1",[project],|r|r.get(0))?;
                // An isolated launch runs elsewhere, so an approved logical root still needs --add-dir.
                if isolation.as_deref() != Some("worktree") || !composed.has_addon(ENGINEERING) {
                    profile.agent.project = Some(logical_path);
                }
                profile.allowed_dirs = Store::effective_grants_in(&c,&new_uuid(),None,project,Some(&base.id),now_ms())?.allowed_dirs;
            }
            (profile,Store::settings_in(&c)?)
        };
        let mut preview = app.runner.composed_preview(profile,&settings,tool,model,permissions)?;
        preview["sections"] = json!(["skills","agents","mcp_servers","allowed_dirs","policies","flags"]);
        preview["workflow_revision"] = json!(workflow_revision);
        preview["project_id"] = input.get("project_id").cloned().unwrap_or(Value::Null);
        Ok(Json(json!({"preview":preview})))
    }).await
}

async fn edit_workflow(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let mut input = body(&bytes, &["revision", "name", "description", "definition"])?;
    let revision = revision(&input)?;
    input
        .as_object_mut()
        .expect("body is an object")
        .remove("revision");
    blocking(move || {
        Ok(Json(
            json!({"workflow":app.store.patch_workflow(&id,revision,&input,now_ms())?.to_json()}),
        ))
    })
    .await
}

async fn archive_workflow(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["revision"])?;
    let revision = revision(&input)?;
    blocking(move || {
        Ok(Json(json!({"archived":true,
        "workflow":app.store.archive_workflow(&id,revision,now_ms())?.to_json()})))
    })
    .await
}

// Bind an assistant approval to the actual definition and inherited mission permissions,
// then recheck under the materialization transaction to close edit/dispatch races.
#[derive(Clone)]
pub(super) struct WorkflowAuthority(Value);

fn authority_in(
    c: &rusqlite::Connection,
    definition: &WorkflowDef,
    revision: i64,
) -> Result<Value> {
    fn permissions(
        c: &rusqlite::Connection,
        steps: &[WorkflowStep],
        out: &mut Vec<Value>,
    ) -> Result<()> {
        for step in steps {
            match &step.kind {
                StepKind::Mission {
                    agent, permissions, connection_kind, ..
                } => {
                    let agent = Store::agent_in(c, agent)?;
                    out.push(json!({"step":step.key,"agent":agent.id,
                        "permissions":permissions.as_ref().unwrap_or(&agent.permissions),
                        "connection_kind":connection_kind}));
                }
                StepKind::Task {
                    role, permissions, connection_kind, ..
                } => {
                    // GitHub Connections slice: a task step's
                    // connection kind is part of the authority the
                    // operator approved — a run binding a connection
                    // to a step that declared none (or vice versa)
                    // changes the context, so it is recorded here.
                    out.push(json!({"step":step.key,"role":role,
                        "permissions":permissions,
                        "connection_kind":connection_kind}));
                }
                StepKind::Parallel { steps } => permissions(c, steps, out)?,
                // Slice 3.6: a mission inside a loop body binds its
                // agent the same way a top-level mission does.
                StepKind::Loop { body_steps, .. } => permissions(c, body_steps, out)?,
                // A task step's agent is bound at run start (slice 3.4
                // bridge; RoleBindings in 3.10), so there is no agent to
                // bind an effective permission to here. Gates and scripts
                // run as the operator or the local machine. Split branch
                // roles bind at run start too, and joins and waits bind
                // no agent at all.
                StepKind::HumanTask { .. }
                | StepKind::Gate { .. }
                | StepKind::Script { .. }
                | StepKind::Split { .. }
                | StepKind::Join { .. }
                | StepKind::Wait { .. } => {}
            }
        }
        Ok(())
    }
    let mut effective = vec![];
    permissions(c, &definition.steps, &mut effective)?;
    Ok(json!({"revision":revision,"definition":definition,"effective_permissions":effective}))
}

pub(super) fn assistant_authority(
    app: &Shared,
    method: &str,
    path: &str,
) -> Result<Option<WorkflowAuthority>> {
    if method != "POST" {
        return Ok(None);
    }
    let segments: Vec<_> = path.split('/').collect();
    let (definition, revision) = match segments.as_slice() {
        ["", "api", "workflows", id, "runs"] => {
            let row = app.store.workflow(id)?;
            (row.definition, row.revision)
        }
        _ => return Ok(None),
    };
    Ok(Some(WorkflowAuthority(authority_in(
        &app.store.db(),
        &definition,
        revision,
    )?)))
}

impl WorkflowAuthority {
    pub(super) fn target_context(&self) -> String {
        format!("\nworkflow_authority={}", canonical_mutation_body(&self.0))
    }

    fn check(
        &self,
        c: &rusqlite::Connection,
        definition: &WorkflowDef,
        revision: i64,
    ) -> Result<()> {
        if self.0 != authority_in(c, definition, revision)? {
            return Err(conflict("APPROVAL_CONTEXT_CHANGED","Workflow definition or effective permissions changed; retry for the current context"));
        }
        Ok(())
    }
}

pub(super) fn mutation_operation(_app: &Shared, method: &str, path: &str, body: &Value) -> Result<serde_json::Map<String,Value>> {
    let mut display = serde_json::Map::new();
    if method!="POST" { return Ok(display); }
    let segments: Vec<_> = path.split('/').collect();
    match segments.as_slice() {
        ["","api","workflow-runs",_run,"gates",_key] => {
            // Slice 3.7: the Assistant cannot decide gates at all
            // (ontology p.17/23) — not even with a mutation approval.
            // The request is rejected here, before any decision is
            // described, so the operator is never asked to approve an
            // Assistant gate decision.
            return Err(Error::new(
                403,
                "GATE_ASSISTANT_FORBIDDEN",
                "The Assistant cannot decide gates; only the operator decides gates",
            ));
        }
        ["","api","missions" | "tasks",_,"action"] => {
            let action = req_str(body,"action")?;
            if !matches!(action,"start" | "cancel" | "reopen" | "accept" | "follow_up" | "reassign" | "acknowledge_receipts") {
                return Err(bad("Unknown mission action"));
            }
            display.insert("action".into(),json!(action));
        }
        _ => {}
    }
    Ok(display)
}

async fn start_reviewed_mission(State(app): State<Shared>, h: HeaderMap, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    if MUTATION_AUTHORITY.try_with(|_| ()).is_ok() {
        return Err(bad("Only the operator can start a reviewed mission"));
    }
    let input = body(&bytes, &["workspace", "brief", "done_when", "agent", "reviewer", "request_id"])?;
    blocking(move || {
        let run = app.store.start_reviewed_mission(&input, now_ms())?;
        Ok(Json(json!({"run": app.store.workflow_run(&run.id)?})))
    })
    .await
}

async fn start_workflow(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    authority: Option<Extension<WorkflowAuthority>>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["workspace", "inputs", "request_id", "script_trust", "mission_id", "bindings", "connection_ids", "handoff", "revision"])?;
    let expected_revision = input.get("revision").map(|_| revision(&input)).transpose()?;
    let assistant = MUTATION_AUTHORITY.try_with(|_| ()).is_ok() || authority.is_some();
    let workspace = req_str(&input, "workspace")?.to_owned();
    let request_id = input["request_id"]
        .as_str()
        .ok_or_else(|| bad("request_id is required"))?
        .to_owned();
    // Slice 3.10: a run may be started for a mission (a task id).
    let mission_id = input.get("mission_id").map(|v| v.as_i64().ok_or_else(|| bad("mission_id must be a task id"))).transpose()?;
    let handoff = input.get("handoff").map(|v| serde_json::from_value::<WorkflowHandoff>(v.clone())
        .map_err(|e| bad(format!("Invalid handoff: {e}")))).transpose()?;
    if assistant && handoff.is_some() {
        return Err(bad("Only the operator can start a manual workflow handoff"));
    }
    // GitHub Connections slice: per-role bindings and run-level
    // connection ids. A non-manual run needs a live trust grant
    // covering them (see start_workflow_run_in); a manual start is
    // the operator's own approval.
    let mut requested = parse_role_bindings(input.get("bindings"))?;
    requested.connection_ids = parse_connection_ids(input.get("connection_ids"))?;
    blocking(move || {
        let run = app.store.start_manual_workflow_run(
            &id,
            &workspace,
            &input["inputs"],
            &request_id,
            now_ms(),
            handoff.as_ref(),
            mission_id,
            expected_revision,
            |c, row| {
                if let Some(Extension(a)) = authority { a.check(c, &row.definition, row.revision)?; }
                Ok(if assistant { None } else { input.get("script_trust").cloned() })
            },
            &requested,
        )?;
        Ok(Json(json!({"run":app.store.workflow_run(&run.id)?})))
    })
    .await
}

async fn workflow_runs(
    State(app): State<Shared>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    let project = project_filter(&q)?;
    let limit = q
        .get("limit")
        .map(|s| {
            s.parse::<usize>()
                .ok()
                .filter(|n| (1..=500).contains(n))
                .ok_or_else(|| bad("limit must be an integer from 1 to 500"))
        })
        .transpose()?
        .unwrap_or(100);
    let offset = q
        .get("offset")
        .map(|s| {
            s.parse::<i64>()
                .ok()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(|| bad("offset must be an integer from 0 to 9223372036854775807"))
        })
        .transpose()?
        .unwrap_or(0);
    blocking(move || {
        let (runs, more) = app.store.workflow_runs_page(q.get("workflow_id").map(String::as_str), project, limit, offset)?;
        // The next offset is present only when another page exists.
        let next_offset = more.then_some(offset.saturating_add(runs.len()));
        Ok(Json(json!({"workflow_runs":runs,"next_offset":next_offset})))
    })
    .await
}

async fn workflow_run(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"run":app.store.workflow_run(&id)?})))).await
}

/// Operator run controls (ontology p.25 state machine). Pause, resume and
/// cancel are operator-only: they move the run between states, never
/// decide a gate or rewrite history.
async fn pause_workflow_run(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let run = app.store.pause_workflow_run(&id, now_ms())?;
        Ok(Json(json!({"run":app.store.workflow_run(&run.id)?})))
    })
    .await
}

async fn resume_workflow_run(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let run = app.store.resume_workflow_run(&id, now_ms())?;
        Ok(Json(json!({"run":app.store.workflow_run(&run.id)?})))
    })
    .await
}

/// #19: operator verification of an uncertain external effect.
/// Confirming requires the verified external reference; declaring
/// it did not happen voids the intent so a fresh attempt may write.
async fn resolve_intent_verification(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    let actor = operator(&app, &h)?;
    let input = body(&bytes, &["intent_key", "outcome", "external_ref"])?;
    let intent_key = req_str(&input, "intent_key")?.to_owned();
    let outcome = req_str(&input, "outcome")?.to_owned();
    let external_ref = input.get("external_ref").and_then(Value::as_str).map(str::to_owned);
    blocking(move || {
        let result = app.store.resolve_external_intent_verification(
            &id, &intent_key, &outcome, external_ref.as_deref(), &actor,
        )?;
        Ok(Json(json!({"verification": result, "run": app.store.workflow_run(&id)?})))
    })
    .await
}

async fn cancel_workflow_run(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["note"])?;
    let note = input["note"].as_str().map(str::to_owned);
    blocking(move || {
        let run = app.store.cancel_workflow_run(&id, note.as_deref(), now_ms())?;
        Ok(Json(json!({"run":app.store.workflow_run(&run.id)?})))
    })
    .await
}

/// Slice 3.10: rebind a role mid-run (ontology p.24). Operator-only.
/// The change is recorded in binding history; completed tasks keep
/// the binding they actually ran under, pending tasks use the new
/// one. A blocked run is resumed when its role binds.
async fn rebind_workflow_role(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["role", "agent_id", "reason", "connection_id"])?;
    let role = req_str(&input, "role")?.to_owned();
    let agent_id = req_str(&input, "agent_id")?.to_owned();
    let reason = input["reason"].as_str().map(str::to_owned);
    // GitHub Connections slice: an optional connection rebinds the
    // role onto that connection (validated against the new agent);
    // absent keeps the binding's current connection.
    let connection_id = input["connection_id"].as_str().map(str::to_owned);
    blocking(move || {
        let (binding, run) = app
            .store
            .rebind_workflow_role_with_connection(&id, &role, &agent_id, connection_id.as_deref(), "operator", reason.as_deref(), now_ms())?;
        Ok(Json(json!({"binding":binding,"run":app.store.workflow_run(&run.id)?})))
    })
    .await
}

// ---- GitHub Connections ----------------------------------------------
///
/// A Connection is one GitHub account in one workspace. Secrets are
/// accepted once (private key at create, refresh token at the OAuth
/// callback, webhook secret at create/rotate) and never rendered or
/// returned: public JSON carries only has_* flags. Tokens are never
/// stored and never returned by any route here.

async fn list_connections(
    State(app): State<Shared>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    let workspace_id = q
        .get("workspace_id")
        .map(|s| s.parse().map_err(|_| bad("workspace_id must be an integer")))
        .transpose()?;
    let kind = q.get("kind").cloned();
    blocking(move || {
        Ok(Json(json!({"connections": app.store.connections_json(workspace_id, kind.as_deref())?})))
    })
    .await
}

async fn create_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(
        &bytes,
        &[
            "kind",
            "auth_kind",
            "workspace_id",
            "workspace",
            "account_login",
            "account_id",
            "display_name",
            "app_id",
            "installation_id",
            "client_id",
            "scopes",
            "repos",
            "private_key",
            "webhook_secret",
        ],
    )?;
    let a = app.clone();
    blocking(move || {
        let row = a.store.create_connection(&input, "operator")?;
        // Best-effort verification before 201: a bad key records
        // last_error and leaves the status active — the row is still
        // created so the operator can fix the secret and re-test.
        let verified = a.store.test_connection(&row.id).is_ok();
        Ok(Json(json!({
            "connection": a.store.connection_public_json(&row.id)?,
            "verified": verified,
        })))
    })
    .await
}

async fn get_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let conn = app.store.connection_public_json(&id)?;
        let agents = app.store.connection_agent_ids(&id)?;
        Ok(Json(json!({"connection": conn, "agents": agents})))
    })
    .await
}

async fn update_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["display_name", "repos", "confirm_widen"])?;
    blocking(move || {
        let row = app.store.update_connection(&id, &input, "operator")?;
        Ok(Json(json!({"connection": app.store.connection_public_json(&row.id)?})))
    })
    .await
}

async fn revoke_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let revocation = app.store.revoke_connection(&id, "operator")?;
        Ok(Json(json!({
            "connection": app.store.connection_public_json(&revocation.connection.id)?,
            "revoked": true,
            "manual_grant_removal": revocation.manual_grant_removal,
        })))
    })
    .await
}

async fn test_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        // Verification never returns a token. A failure records
        // last_error on the row and is reported as verified:false
        // (status stays active) instead of an HTTP error, so the UI
        // can show the reason next to the connection.
        let verified = app.store.test_connection(&id).is_ok();
        Ok(Json(json!({
            "connection": app.store.connection_public_json(&id)?,
            "verified": verified,
        })))
    })
    .await
}

/// Map the connection to one GitHub Projects board (read back from
/// GitHub first) and verify read + write on it.
async fn map_connection_board(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["project_id", "draft_only"])?;
    blocking(move || {
        let board = app.store.map_connection_board(&id, &input, "operator")?;
        Ok(Json(json!({"connection": app.store.connection_public_json(&id)?, "board": board})))
    })
    .await
}

async fn unmap_connection_board(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        app.store.unmap_connection_board(&id, "operator")?;
        Ok(Json(json!({"connection": app.store.connection_public_json(&id)?})))
    })
    .await
}

/// The GitHub Projects boards the connection's account owns, for choosing one to map.
async fn connection_boards(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let (boards, truncated) = app.store.connection_boards(&id)?;
        Ok(Json(json!({"boards": boards, "truncated": truncated})))
    })
    .await
}

/// Items on the mapped board (exact item ids). A `project_id` other
/// than the mapped board is refused.
async fn connection_board_items(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let (items, truncated) = app.store.board_items(&id, q.get("project_id").map(String::as_str))?;
        Ok(Json(json!({"items": items, "truncated": truncated})))
    })
    .await
}

/// One item by its exact id; refused unless it is on the mapped board.
async fn connection_board_item(
    State(app): State<Shared>,
    h: HeaderMap,
    Path((id, item_id)): Path<(String, String)>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || Ok(Json(json!({"item": app.store.board_item(&id, &item_id)?}))))
        .await
}

async fn rotate_connection_secret(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["secret_kind", "secret_value"])?;
    let kind = req_str(&input, "secret_kind")?.to_owned();
    let value = req_str(&input, "secret_value")?.to_owned();
    blocking(move || {
        app.store.rotate_connection_secret(&id, &kind, &value, "operator")?;
        Ok(Json(json!({"connection": app.store.connection_public_json(&id)?})))
    })
    .await
}

fn query_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// (`scheme://host[:port]`, host, port) of an absolute http(s) URL,
/// lower-cased, parsed by the http crate. None for other schemes,
/// userinfo, invalid ports or anything unparsable. A fragment is ignored.
fn parse_origin(url: &str) -> Option<(String, String, Option<u16>)> {
    let uri: axum::http::Uri = url.split('#').next()?.parse().ok()?;
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return None;
    }
    let authority = uri.authority()?;
    if authority.as_str().contains('@') {
        return None;
    }
    let host = authority.host().to_ascii_lowercase();
    let port = authority.port_u16();
    let raw_port = authority.as_str().rsplit_once(':').map(|(_, p)| p).filter(|p| !p.contains(']'));
    if raw_port.is_some_and(|p| p.parse::<u16>().is_err()) {
        return None;
    }
    let origin = match port {
        Some(p) => format!("{scheme}://{host}:{p}"),
        None => format!("{scheme}://{host}"),
    };
    Some((origin, host, port))
}

/// Where GitHub may send the browser back to. Allowed: loopback
/// `http://127.0.0.1|localhost|[::1]` on any port; the browser `Origin`
/// of this request (already fenced by the route middleware); and the
/// operator-configured public origin (`KRINO_PUBLIC_URL`). Forwarded
/// or Host headers are never trusted here. The path is not restricted:
/// the stored value is reused verbatim for the code exchange and GitHub
/// enforces the app callback.
fn oauth_redirect_allowed(h: &HeaderMap, redirect_uri: &str) -> bool {
    let Some((origin, host, _)) = parse_origin(redirect_uri) else {
        return false;
    };
    if origin.starts_with("http://") && matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return true;
    }
    let from_origin = h
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_origin)
        .is_some_and(|(o, _, _)| o == origin);
    if from_origin {
        return true;
    }
    std::env::var("KRINO_PUBLIC_URL")
        .ok()
        .and_then(|u| parse_origin(u.trim()))
        .is_some_and(|(configured, _, _)| configured == origin)
}

/// Start GitHub OAuth: creates the pending connection row and returns
/// the authorize URL. The operator (or their browser) follows it;
/// GitHub redirects to the operator-configured redirect URI, which
/// must POST the code + state to the callback below. The state nonce
/// is single-use, stored server-side, and expires after 10 minutes.
async fn oauth_start(
    State(app): State<Shared>,
    h: HeaderMap,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(
        &bytes,
        &[
            "workspace_id",
            "client_id",
            "redirect_uri",
            "public_only",
            "draft_only",
            "client_secret",
        ],
    )?;
    let workspace_id = match input.get("workspace_id") {
        None | Some(Value::Null) => return Err(bad("workspace_id is required")),
        Some(Value::Number(n)) => n
            .as_i64()
            .ok_or_else(|| bad("workspace_id must be an integer"))?,
        Some(Value::String(s)) => s
            .parse::<i64>()
            .map_err(|_| bad("workspace_id must be an integer"))?,
        Some(_) => return Err(bad("workspace_id must be an integer")),
    };
    let client_id = req_str(&input, "client_id")?.to_owned();
    let redirect_uri = req_str(&input, "redirect_uri")?.to_owned();
    if !oauth_redirect_allowed(&h, &redirect_uri) {
        return Err(Error::new(
            400,
            "REDIRECT_URI_NOT_ALLOWED",
            "redirect_uri must be on this desk's own origin, the configured public origin, or a loopback address",
        ));
    }
    let public_only = match input.get("public_only") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => value == "1" || value == "true",
        Some(Value::Number(value)) => value.as_i64() == Some(1),
        _ => false,
    };
    // A draft-only Projects setup never asks for repository access.
    let draft_only = match input.get("draft_only") {
        Some(Value::Bool(value)) => *value,
        Some(Value::String(value)) => value == "1" || value == "true",
        _ => false,
    };
    let scopes = crate::store::oauth_scopes(public_only, draft_only);
    let client_secret = match input.get("client_secret") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if value.is_empty() => None,
        Some(Value::String(value)) => Some(value.clone()),
        Some(_) => return Err(bad("client_secret must be a string")),
    };
    let nonce = random_alnum(24);
    let a = app.clone();
    blocking(move || {
        let row = a.store.create_connection(
            &json!({
                "kind": "github", "auth_kind": "oauth",
                "workspace_id": workspace_id, "client_id": client_id,
                "scopes": scopes, "repos": [],
            }),
            "operator",
        )?;
        if let Some(secret) = &client_secret {
            a.store.rotate_connection_secret(&row.id, "oauth_client_secret", secret, "operator")?;
        }
        a.store.store_oauth_state(
            &nonce,
            &json!({
                "connection_id": row.id, "workspace_id": workspace_id,
                "client_id": client_id, "redirect_uri": redirect_uri, "scopes": scopes,
            }),
        )?;
        let scope_param = scopes.join("%20");
        let url = format!(
            "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&scope={}&state={}",
            query_encode(&client_id),
            query_encode(&redirect_uri),
            scope_param,
            nonce,
        );
        Ok(Json(json!({"connection": a.store.connection_public_json(&row.id)?, "oauth_url": url})))
    })
    .await
}

/// Complete GitHub OAuth: validate the single-use state nonce,
/// exchange the code, verify the account via GET /user, store ONLY
/// the refresh token, and discard the access token. This is the one
/// non-operator() route in this module — the state nonce is the
/// credential, and it is consumed here.
async fn oauth_callback(
    State(app): State<Shared>,
    bytes: Bytes,
) -> ApiResult {
    let input = body(&bytes, &["state", "code"])?;
    let state = req_str(&input, "state")?.to_owned();
    let code = req_str(&input, "code")?.to_owned();
    let a = app.clone();
    blocking(move || {
        let stored = a
            .store
            .take_oauth_state(&state)?
            .ok_or_else(|| bad("OAuth state is unknown or expired; restart authorisation"))?;
        let connection_id = stored["connection_id"]
            .as_str()
            .ok_or_else(|| bad("OAuth state has no connection"))?
            .to_owned();
        let client_id = stored["client_id"].as_str().unwrap_or("").to_owned();
        let redirect_uri = stored["redirect_uri"].as_str().unwrap_or("").to_owned();
        let client_secret = {
            let vault = a.store.secret_vault()?;
            let db = a.store.db();
            Store::connection_secret_in(&vault, &db, &connection_id, "oauth_client_secret").ok().flatten()
        };
        let tokens = crate::github::exchange_oauth_code(
            &client_id,
            client_secret.as_deref(),
            &code,
            &redirect_uri,
        )?;
        let refresh = tokens
            .get("refresh_token")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                Error::new(
                    409,
                    "CONNECTION_NOT_GRANTED",
                    "GitHub did not return a refresh token; enable refresh tokens for this OAuth App and retry",
                )
            })?
            .to_owned();
        // Verify the account with the access token, then drop it.
        let access = tokens
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let user = crate::github::api_get(&access, "/user")?;
        drop(access);
        let login = user
            .get("login")
            .and_then(Value::as_str)
            .ok_or_else(|| internal("GitHub /user returned no login"))?
            .to_owned();
        let account_id = user.get("id").and_then(Value::as_i64).ok_or_else(|| {
            internal("GitHub /user returned no id")
        })?;
        let vault = a.store.secret_vault()?;
        let row = a.store.tx(|c| {
            Store::complete_oauth_connection_in(
                &vault,
                c,
                &connection_id,
                &login,
                account_id,
                &refresh,
                client_secret.as_deref(),
                "operator",
            )
        })?;
        a.store.notify();
        Ok(Json(json!({"connection": a.store.connection_public_json(&row.id)?})))
    })
    .await
}

/// GitHub webhook receiver: HMAC-SHA256 verified against the
/// connection's webhook secret, then emitted onto the bus as
/// `github.<event>` with the delivery id as the dedup uid. No
/// operator auth (GitHub calls it), JSON only, rate-limited to 60
/// deliveries a minute per connection. A bad signature writes no
/// event. Unknown connection ids are rejected. No new trigger kinds,
/// no PR-comment commands, no CI polling, no auto-merge — the bus
/// only.
async fn connection_webhook(
    State(app): State<Shared>,
    Path(id): Path<String>,
    h: HeaderMap,
    bytes: Bytes,
) -> ApiResult {
    let event = h
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let delivery = h
        .get("x-github-delivery")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let signature = h
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    if event.is_empty() || event.len() > 64 || delivery.is_empty() || delivery.len() > 128 {
        return Err(bad("Webhook needs X-GitHub-Event and X-GitHub-Delivery headers"));
    }
    let content_type = h
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !content_type.contains("application/json") {
        return Err(bad("Webhook payload must be JSON"));
    }
    let a = app.clone();
    let body_bytes = bytes.to_vec();
    blocking(move || {
        // Rate limit: 60 deliveries a minute per connection.
        static WEBHOOK_LIMIT: std::sync::OnceLock<
            std::sync::Mutex<std::collections::HashMap<String, (i64, i64)>>,
        > = std::sync::OnceLock::new();
        {
            let mut guard = WEBHOOK_LIMIT
                .get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let now = now_ms();
            let entry = guard.entry(id.clone()).or_insert((0, 0));
            if now - entry.1 > 60_000 {
                *entry = (0, now);
            }
            entry.0 += 1;
            if entry.0 > 60 {
                return Err(Error::new(429, "RATE_LIMITED", "Too many webhook deliveries for this connection"));
            }
        }
        let secret = {
            let vault = a.store.secret_vault()?;
            let db = a.store.db();
            let row = Store::connection_in(&db, &id)?;
            if row.status == "revoked" {
                return Err(Error::new(409, "CONNECTION_REVOKED", format!("Connection {id} was revoked")));
            }
            Store::connection_secret_in(&vault, &db, &id, "webhook_secret")?
        };
        let Some(secret) = secret else {
            return Err(Error::new(
                401,
                "CONNECTION_NOT_GRANTED",
                "This connection has no webhook secret configured",
            ));
        };
        if !crate::github::verify_webhook_signature(&secret, &body_bytes, &signature) {
            return Err(Error::new(401, "CONNECTION_NOT_GRANTED", "Webhook signature verification failed"));
        }
        let payload: Value = serde_json::from_slice(&body_bytes)
            .map_err(|_| bad("Webhook payload is not valid JSON"))?;
        let mut event_payload = json!({
            "connection_id": id,
            "event": event,
            "action": payload.get("action").cloned().unwrap_or(Value::Null),
            "repository": payload.get("repository").and_then(|r| r.get("full_name")).cloned().unwrap_or(Value::Null),
            "sender": payload.get("sender").and_then(|s| s.get("login")).cloned().unwrap_or(Value::Null),
        });
        event_payload["payload"] = payload;
        let emitted = a.store.emit_event_with_uid(
            &format!("github.{event}"),
            None,
            Some(&delivery),
            &event_payload,
        )?;
        Ok(Json(json!({"event": emitted})))
    })
    .await
}

async fn list_agent_connections(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let _ = app.store.agent(&id)?;
        Ok(Json(json!({"agent": id, "connections": app.store.agent_connections_json(&id)?})))
    })
    .await
}

async fn grant_agent_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["connection_id"])?;
    let connection_id = req_str(&input, "connection_id")?.to_owned();
    blocking(move || {
        app.store.grant_agent_connection(&id, &connection_id, "operator")?;
        Ok(Json(json!({"agent": id, "connection_id": connection_id, "granted": true})))
    })
    .await
}

async fn ungrant_agent_connection(
    State(app): State<Shared>,
    h: HeaderMap,
    Path((id, conn)): Path<(String, String)>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        app.store.ungrant_agent_connection(&id, &conn, "operator")?;
        Ok(Json(json!({"agent": id, "connection_id": conn, "granted": false})))
    })
    .await
}

async fn grant_workflow_trust(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    let actor = operator(&app, &h)?;
    let input = body(&bytes, &["workspace_id", "workspace", "connection_ids", "script_trust", "revision", "auto_send_kinds", "expires_at", "operator_scope"])?;
    let connection_ids = parse_connection_ids(input.get("connection_ids"))?;
    let script_trust = input.get("script_trust").and_then(Value::as_bool).unwrap_or(false);
    // Trust-relaxation auto-send: the action kinds this grant covers
    // (empty = no auto-send, the Guarded default) and an optional
    // expiry as epoch milliseconds. Unknown kinds are rejected by
    // create_trust_grant; a past expiry records a grant that is
    // already dead, so it is rejected here instead.
    let auto_send_kinds = parse_connection_ids(input.get("auto_send_kinds"))?;
    let expires_at = input.get("expires_at").and_then(Value::as_i64);
    if expires_at.is_some_and(|at| at <= now_ms()) {
        return Err(bad("expires_at must be in the future"));
    }
    blocking(move || {
        let workflow = app.store.workflow(&id)?;
        let revision = input
            .get("revision")
            .and_then(Value::as_i64)
            .unwrap_or(workflow.revision);
        let workspace_id = match input.get("workspace_id").and_then(Value::as_i64) {
            Some(ws) => ws,
            None => {
                let workspace = req_str(&input, "workspace")?;
                Store::workspace_id_in(&app.store.db(), workspace)?
            }
        };
        let grant = app.store.create_trust_grant_scoped(
            &id,
            revision,
            workspace_id,
            &connection_ids,
            script_trust,
            &auto_send_kinds,
            expires_at,
            &actor,
            input.get("operator_scope").and_then(Value::as_str),
        )?;
        Ok(Json(json!({"grant": grant})))
    })
    .await
}

async fn get_workflow_trust(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    let workspace_id = q
        .get("workspace_id")
        .and_then(|s| s.parse().ok());
    let revision = q.get("revision").and_then(|s| s.parse().ok());
    blocking(move || {
        let workflow = app.store.workflow(&id)?;
        let revision = revision.unwrap_or(workflow.revision);
        let grant = match workspace_id {
            Some(ws) => match q.get("operator_scope").map(String::as_str) {
                Some(scope) => app.store.live_trust_grant_scoped(&id, revision, ws, Some(scope))?,
                None => app.store.live_trust_grant(&id, revision, ws)?,
            },
            None => None,
        };
        Ok(Json(json!({"grant": grant})))
    })
    .await
}

async fn revoke_workflow_trust(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    let actor = operator(&app, &h)?;
    let input = body(&bytes, &["workspace_id", "workspace", "revision", "operator_scope"])?;
    blocking(move || {
        let workflow = app.store.workflow(&id)?;
        let revision = input
            .get("revision")
            .and_then(Value::as_i64)
            .unwrap_or(workflow.revision);
        let workspace_id = match input.get("workspace_id").and_then(Value::as_i64) {
            Some(ws) => ws,
            None => {
                let workspace = req_str(&input, "workspace")?;
                Store::workspace_id_in(&app.store.db(), workspace)?
            }
        };
        app.store.revoke_trust_grant_scoped(&id, revision, workspace_id, &actor, input.get("operator_scope").and_then(Value::as_str))?;
        Ok(Json(json!({"revoked": true})))
    })
    .await
}

async fn list_workflow_triggers(
    State(app): State<Shared>,
    h: HeaderMap,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        Ok(Json(json!({"triggers": app.store.list_workflow_triggers()?})))
    })
    .await
}

async fn create_workflow_trigger(
    State(app): State<Shared>,
    h: HeaderMap,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(
        &bytes,
        &[
            "workflow_id",
            "event_key",
            "correlation_key",
            "workspace",
            "inputs_template",
            "artifact_grants",
            "connection_ids",
        ],
    )?;
    let connection_ids = parse_connection_ids(input.get("connection_ids"))?;
    blocking(move || {
        let row = app.store.create_workflow_trigger_with_connections(
            req_str(&input, "workflow_id")?,
            req_str(&input, "event_key")?,
            input["correlation_key"].as_str(),
            req_str(&input, "workspace")?,
            input.get("inputs_template").unwrap_or(&json!({})),
            input.get("artifact_grants").unwrap_or(&json!([])),
            &connection_ids,
            "operator",
        )?;
        Ok(Json(json!({"trigger": row})))
    })
    .await
}

async fn delete_workflow_trigger(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        app.store.delete_workflow_trigger(&id)?;
        Ok(Json(json!({"deleted": true})))
    })
    .await
}

/// Slice 3.9: operator injection of an event on the bus. This is the
/// only end-to-end way to wake a wait on an external event (a reply, a
/// comment, a payment) until Connection sources arrive: the operator
/// injects it, the bus delivers it to matching waits and triggers.
async fn emit_event(
    State(app): State<Shared>,
    h: HeaderMap,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["event_key", "correlation_key", "payload"])?;
    let event_key = req_str(&input, "event_key")?.to_owned();
    let correlation_key = input["correlation_key"].as_str().map(str::to_owned);
    let payload = input.get("payload").cloned().unwrap_or(Value::Null);
    blocking(move || {
        let emitted = app
            .store
            .emit_event(&event_key, correlation_key.as_deref(), &payload)?;
        Ok(Json(json!({"event": emitted})))
    })
    .await
}

async fn gate(
    State(app): State<Shared>,
    h: HeaderMap,
    Path((id, step)): Path<(String, String)>,
    bytes: Bytes,
) -> ApiResult {
    let actor = operator(&app, &h)?;
    // Slice 3.7: the Assistant cannot decide gates — not even with a
    // mutation approval. A request scoped under the Assistant's
    // mutation authority is rejected here; the store rejects it again
    // as defence in depth, and operator_call_for_run blocks the path
    // before it is ever described to the operator.
    if MUTATION_AUTHORITY.try_with(|_| ()).is_ok() {
        return Err(Error::new(
            403,
            "GATE_ASSISTANT_FORBIDDEN",
            "The Assistant cannot decide gates; only the operator decides gates",
        ));
    }
    let mut input = body(&bytes, &["decision_id", "action", "target_step", "route", "note", "override_attempt_limit"])?;
    let decision = req_str(&input, "decision_id")?.to_owned();
    input
        .as_object_mut()
        .expect("body is an object")
        .remove("decision_id");
    let action: GateAction =
        serde_json::from_value(input).map_err(|e| bad(format!("Invalid gate decision: {e}")))?;
    blocking(move || {
        let run = app.store.decide_workflow_gate_as(&id, &step, &decision, action, crate::store::GateActor::Operator(actor), now_ms())?;
        Ok(Json(json!({"run":app.store.workflow_run(&run.id)?})))
    })
    .await
}

async fn approvals(State(app): State<Shared>, h: HeaderMap) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        Ok(Json(
            json!({"approvals":app.store.pending_approvals(now_ms())?
        .iter().map(ApprovalRow::to_json).collect::<Vec<_>>()}),
        ))
    })
    .await
}

async fn approval_receipt(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app,&h)?;
    blocking(move ||Ok(Json(json!({"approval":app.store.approval(&id)?.to_json()})))).await
}

async fn decide_approval(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["decision_id", "action", "duration", "note"])?;
    let decision_id = req_str(&input, "decision_id")?.to_owned();
    let action = req_str(&input, "action")?.to_owned();
    if input.get("note").is_some_and(|v| !v.is_string()) {
        return Err(bad("note must be a string"));
    }
    blocking(move || {
        let decision = match action.as_str() {
            "approve" => {
                if input.get("note").is_some() { return Err(bad("note is only valid for deny")); }
                let row = app.store.approval(&id)?;
                let duration = match input.get("duration") {
                    None => "single_run",
                    Some(v) => v.as_str().ok_or_else(|| bad("duration must be a string"))?
                };
                let (expires_at,max_uses,add_to_project_dirs) = match duration {
                    "single_run" => (row.expires_at,Some(1),false),
                    "hour" => (Some(now_ms()+3_600_000),None,false),
                    "mission" if row.task_id.is_some() => (None,None,false),
                    "mission" => return Err(bad("mission duration requires a mission-scoped approval")),
                    "project" => (None,None,true),
                    _ => return Err(bad("duration must be single_run, hour, mission or project"))
                };
                ApprovalDecision::Approve { expires_at,max_uses,add_to_project_dirs }
            }
            "deny" => {
                if input.get("duration").is_some() { return Err(bad("duration is only valid for approve")); }
                ApprovalDecision::Deny { note:input["note"].as_str().unwrap_or("").to_owned() }
            }
            _ => return Err(bad("action must be approve or deny"))
        };
        Ok(Json(json!({"approval":app.store.decide_approval(&id,&decision_id,decision,now_ms())?.to_json()})))
    }).await
}

async fn revoke_approval(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["decision_id"])?;
    let decision = req_str(&input, "decision_id")?.to_owned();
    blocking(move || Ok(Json(json!({"approval":app.store.decide_approval(&id,&decision,ApprovalDecision::Revoke,now_ms())?.to_json()})))).await
}

async fn watches(
    State(app): State<Shared>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        Ok(Json(
            json!({"watches":app.store.list_watches(flag(&q,"active"))?
        .iter().map(WatchRow::to_json).collect::<Vec<_>>()}),
        ))
    })
    .await
}

async fn create_watch(State(app): State<Shared>, h: HeaderMap, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["task_id", "triggers"])?;
    let task = input["task_id"]
        .as_i64()
        .ok_or_else(|| bad("task_id must be an integer"))?;
    let triggers = input
        .get("triggers")
        .map(|v| {
            serde_json::from_value::<Vec<String>>(v.clone())
                .map_err(|_| bad("triggers must be a list of strings"))
        })
        .transpose()?;
    blocking(move || {
        Ok(Json(
            json!({"watch":app.store.create_watch(task,triggers,now_ms())?.to_json()}),
        ))
    })
    .await
}

async fn delete_watch(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        app.store.delete_watch(&id)?;
        Ok(Json(json!({"deleted":true})))
    })
    .await
}

async fn acknowledge_budget(State(app): State<Shared>, h: HeaderMap, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["decision_id"])?;
    let decision = req_str(&input, "decision_id")?.to_owned();
    blocking(move || {
        app.store.acknowledge_watch_budget(&decision, now_ms())?;
        Ok(Json(json!({"ok":true})))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use super::oauth_redirect_allowed;
    use crate::{
        app::{App, Tokens},
        runner::Runner,
    };
    use tower::ServiceExt;

    fn fixture() -> (Shared, tempfile::TempDir) {
        let (store, dir) = crate::store::test_store();
        store
            .ensure_builtins("copilot", &dir.path().join("assistant"))
            .unwrap();
        let tokens = Arc::new(Tokens::default());
        let runner = Runner::new(store.clone(), tokens.clone(), 1);
        (
            Arc::new(App {
                store,
                runner,
                tokens,
                port: 1,
                operator_token: "x".into(),
                stream_tickets: Default::default(),
                closing: tokio::sync::watch::channel(false).1,
            }),
            dir,
        )
    }

    async fn request(
        app: &Shared,
        method: &str,
        path: &str,
        body: Value,
        auth: bool,
    ) -> (u16, Value) {
        let mut req = axum::http::Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1:1")
            .header("content-type", "application/json");
        if auth {
            req = req.header("authorization", "Bearer x");
        }
        let response = router(app.clone())
            .oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap())
            .await
            .unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (
            status,
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))),
        )
    }

    async fn ok(app: &Shared, method: &str, path: &str, body: Value) -> Value {
        let (status, value) = request(app, method, path, body, true).await;
        assert_eq!(status, 200, "{method} {path}: {value}");
        value
    }

    #[tokio::test]
    async fn project_identity_api_round_trip() {
        let (app, dir) = fixture();
        let created = ok(&app, "POST", "/api/project-identities", json!({"name": "Q1 launch", "objective": "Ship it"})).await;
        let id = created["project"]["id"].as_str().unwrap().to_owned();
        let renamed = ok(&app, "POST", &format!("/api/project-identities/{id}"), json!({"name": "Q1 launch v2"})).await;
        assert_eq!(renamed["project"]["id"], id.as_str());
        let ws = ok(&app, "POST", "/api/projects", json!({"path": dir.path()})).await["project"]["id"].as_i64().unwrap();
        let linked = ok(&app, "POST", &format!("/api/project-identities/{id}/links"), json!({"kind": "workspace", "workspace_id": ws})).await;
        assert_eq!(linked["project"]["links"][0]["workspace_id"], ws);
        let listed = ok(&app, "GET", "/api/project-identities", json!({})).await;
        assert!(listed["projects"].as_array().unwrap().iter().any(|p| p["id"] == id.as_str()));
        let (status, _) = request(&app, "GET", "/api/project-identities", json!({}), false).await;
        assert_eq!(status, 401);
        let (status, _) = request(&app, "POST", &format!("/api/project-identities/{id}/links"), json!({"kind": "machine"}), true).await;
        assert_eq!(status, 400);
        let link_id = linked["project"]["links"][0]["id"].as_str().unwrap();
        let after = ok(&app, "DELETE", &format!("/api/project-identities/{id}/links/{link_id}"), json!({})).await;
        assert_eq!(after["project"]["links"], json!([]));
    }

    #[tokio::test]
    async fn private_workspace_api_hides_the_folder_from_project_pickers() {
        let (app, dir) = fixture();
        ok(&app, "POST", "/api/projects", json!({"path": dir.path()})).await;
        let id = ok(&app, "POST", "/api/project-identities", json!({"name": "No folder"})).await["project"]["id"].as_str().unwrap().to_owned();
        let first = ok(&app, "POST", &format!("/api/project-identities/{id}/workspace"), json!({})).await;
        let ws = first["workspace_id"].as_i64().unwrap();
        assert_eq!(first["project"]["links"][0]["workspace_id"], ws);
        let again = ok(&app, "POST", &format!("/api/project-identities/{id}/workspace"), json!({})).await;
        assert_eq!(again["workspace_id"], ws);
        let listed = ok(&app, "GET", "/api/projects", json!({})).await;
        assert_eq!(listed["projects"].as_array().unwrap().len(), 1, "Projects page feed hides the private folder");
        let detail = ok(&app, "GET", &format!("/api/projects/{ws}"), json!({})).await;
        assert_eq!(detail["project"]["id"], ws, "a session link to the private workspace still resolves");
        let (status, _) = request(&app, "POST", "/api/project-identities/nope/workspace", json!({}), true).await;
        assert_eq!(status, 400);
        let (status, _) = request(&app, "POST", "/api/project-identities/00000000-0000-4000-8000-000000000000/workspace", json!({}), true).await;
        assert_eq!(status, 404);
        let desk = ok(&app, "GET", "/api/desk", json!({})).await;
        let row = desk["workspaces"].as_array().unwrap().iter().find(|w| w["id"] == ws).expect("desk keeps the managed workspace");
        assert_eq!(row["managed"], true);
        assert_eq!(row["name"], "No folder");
        let (status, _) = request(&app, "POST", &format!("/api/project-identities/{id}/workspace"), json!({}), false).await;
        assert_eq!(status, 401);
        let link_id = first["project"]["links"][0]["id"].as_str().unwrap().to_owned();
        let (status, body) = request(&app, "DELETE", &format!("/api/project-identities/{id}/links/{link_id}"), json!({}), true).await;
        assert_eq!(status, 409, "{body}");
        let other = ok(&app, "POST", "/api/project-identities", json!({"name": "Other"})).await["project"]["id"].as_str().unwrap().to_owned();
        let (status, body) = request(&app, "POST", &format!("/api/project-identities/{other}/links"), json!({"kind": "workspace", "workspace_id": ws}), true).await;
        assert_eq!(status, 409, "{body}");
        assert!(body.to_string().contains("WORKSPACE_OWNED"));
        let still = ok(&app, "GET", &format!("/api/project-identities/{id}"), json!({})).await;
        assert_eq!(still["project"]["links"][0]["workspace_id"], ws);
    }

    fn definition() -> Value {
        json!({"name":"Review","definition":{"steps":[
            {"key":"prepare","kind":"gate","prompt":"Ready?","send_back_targets":[]},
            {"key":"review","kind":"gate","prompt":"Accept?","depends_on":["prepare"],"send_back_targets":["prepare"]}
        ]}})
    }

    #[test]
    #[ignore = "owned subprocess fixture"]
    fn local_operation_fixture() {
        assert!(std::env::var_os("KRINO_OUTPUT_FILE").is_some());
        assert_eq!(std::env::var_os("KRINO_OUTPUT_FILE"), std::env::var_os("KRINO_OUTPUT_FILE"));
        assert!(std::env::var_os("KRINO_STEP_BRIEF_FILE").is_some());
        assert_eq!(std::env::var_os("KRINO_STEP_BRIEF_FILE"), std::env::var_os("KRINO_STEP_BRIEF_FILE"));
        let step_brief = std::fs::read_to_string(std::env::var_os("KRINO_STEP_BRIEF_FILE").unwrap()).unwrap();
        assert!(step_brief.contains("When you finish, report one of these routes: review."));
        assert!(std::env::var_os("CARGO_HOME").is_none());
        match std::fs::read_to_string("mode").unwrap().as_str() {
            "success" => {
                std::fs::write(std::env::var_os("KRINO_OUTPUT_FILE").unwrap(),
                    r#"{"summary":"inspection complete","route":"review","refs":[{"kind":"file","label":"fixture","value":"mode"}]}"#).unwrap();
                print!("{}", "x".repeat(70000));
            }
            "failure" => { eprintln!("controlled rejection"); std::process::exit(7); }
            "bad-output" => {
                std::fs::write(std::env::var_os("KRINO_OUTPUT_FILE").unwrap(),
                    r#"{"route":"valid","refs":[{"kind":"command","label":"x","value":"x"}]}"#).unwrap();
            }
            "brief" => {
                assert_eq!(step_brief, std::fs::read_to_string("expected-brief").unwrap());
                std::fs::write(std::env::var_os("KRINO_OUTPUT_FILE").unwrap(),
                    r#"{"summary":"brief read","route":"review"}"#).unwrap();
            }
            "timeout" | "cancel" => {
                let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--ignored","--exact","web::m4::tests::local_descendant_fixture"]).spawn().unwrap();
                child.wait().unwrap();
            }
            _ => panic!("unknown fixture mode"),
        }
    }

    #[test]
    #[ignore = "owned subprocess fixture"]
    fn local_descendant_fixture() {
        assert!(std::env::var_os("KRINO_OUTPUT_FILE").is_some());
        assert!(matches!(std::fs::read_to_string("mode").unwrap().as_str(),"timeout"|"cancel"));
        std::fs::write("started", b"ready").unwrap();
        std::thread::sleep(std::time::Duration::from_secs(2));
        std::fs::write("survived", b"unexpected").unwrap();
    }

    fn inspection_settled(detail: &Value) -> bool {
        // The run is cancelled before its script finishes tearing down. Read the
        // step and receipt from this snapshot: a second query for active attempts
        // could see cleanup finish and accept an earlier, receipt-less snapshot.
        detail["status"] != "running" && detail["steps"].as_array().unwrap().iter().any(|step| {
            step["step_key"] == "inspect"
                && matches!(step["status"].as_str(), Some("done" | "failed" | "cancelled"))
                && !step["script_receipt"].is_null()
        })
    }

    #[test]
    fn m5_script_lifecycle_waits_for_cancellation_receipt() {
        let mut snapshot = json!({"status":"cancelled","steps":[
            {"step_key":"inspect","status":"cancelling","script_receipt":null}
        ]});
        assert!(!inspection_settled(&snapshot));
        snapshot["steps"][0]["status"] = json!("cancelled");
        assert!(!inspection_settled(&snapshot));
        snapshot["steps"][0]["script_receipt"] = json!({"timed_out":false});
        assert!(inspection_settled(&snapshot));
    }

    async fn wait_for_inspection(app: &Shared, run: &str) -> Value {
        for _ in 0..200 {
            app.runner.tick().unwrap();
            let detail = app.store.workflow_run(run).unwrap();
            if inspection_settled(&detail) {
                assert!(app.store.script_attempts(false).unwrap().is_empty());
                return detail;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("script did not settle for run {run}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn m5_script_lifecycle() {
        let (app, dir) = fixture();
        for mode in ["success", "failure", "bad-output", "timeout", "cancel"] {
            std::fs::write(dir.path().join("mode"), mode).unwrap();
            let step = json!({"kind":"script","key":"inspect","command":std::env::current_exe().unwrap(),
                "args":["--exact","web::m4::tests::local_operation_fixture","--ignored","--nocapture"],
                "routes":{"review":["review"]},"timeout_seconds":if mode=="timeout" {1} else {10}});
            let mut definition = json!({"steps":[step, {"kind":"gate","key":"review","depends_on":["inspect"],
                "prompt":"Review inspection","send_back_targets":[]}]});
            if mode=="cancel" {
                std::fs::remove_file(dir.path().join("started")).unwrap();
                definition["steps"].as_array_mut().unwrap().push(
                    json!({"kind":"gate","key":"control","prompt":"Continue?","send_back_targets":[]}));
            }
            let (author,spec) = (app.clone(),json!({"name":mode,"definition":definition}));
            let (status,created) = tokio::task::spawn_blocking(move ||
                operator_call(&author,"POST","/api/workflows",Some(&spec))).await.unwrap().unwrap();
            assert_eq!(status,200,"{created}");
            let wf = &created["workflow"];
            let path = format!("/api/workflows/{}/runs",wf["id"].as_str().unwrap());
            let mut start = json!({"request_id":mode,"workspace":dir.path(),"inputs":{}});
            assert_ne!(request(&app,"POST",&path,start.clone(),true).await.0,200);
            start["script_trust"] = json!({"revision":wf["revision"],"definition":wf["definition"],"workspace":dir.path()});
            for (field, wrong) in [("revision",json!(2)),("definition",json!({"steps":[]})),("workspace",json!(dir.path().join("elsewhere")))] {
                let mut stale = start.clone();
                stale["script_trust"][field] = wrong;
                assert_eq!(request(&app,"POST",&path,stale,true).await.1["error"]["code"],"SCRIPT_TRUST_REQUIRED");
            }
            let (a,p,b)=(app.clone(),path.clone(),start.clone());
            assert_ne!(tokio::task::spawn_blocking(move || operator_call(&a,"POST",&p,Some(&b))).await.unwrap().unwrap().0,200);
            let run = ok(&app,"POST",&path,start).await["run"]["id"].as_str().unwrap().to_owned();
            if mode=="cancel" {
                app.runner.tick().unwrap();
                for _ in 0..60 {
                    if dir.path().join("started").exists() { break; }
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                }
                assert!(dir.path().join("started").exists());
                let detail = app.store.workflow_run(&run).unwrap();
                let gate = detail["steps"].as_array().unwrap().iter().find(|s| s["step_key"]=="control").unwrap();
                ok(&app,"POST",&format!("/api/workflow-runs/{run}/gates/control"),
                    json!({"decision_id":gate["decision_id"],"action":"stop"})).await;
            }
            let detail = wait_for_inspection(&app, &run).await;

            let inspect = &detail["steps"].as_array().unwrap().iter().find(|s| s["step_key"]=="inspect").unwrap();
            let receipt = &inspect["script_receipt"];
            if mode=="success" {
                assert_eq!(detail["status"],"gate");
                assert_eq!(inspect["output_summary"],"inspection complete");
                assert_eq!(receipt["stdout"].as_str().unwrap().len(),65536);
                assert_eq!(receipt["output"]["refs"][0]["value"],"mode");
                assert_eq!(receipt["output"]["route"],"review");
            } else {
                assert_eq!(detail["status"],if mode=="cancel" {"cancelled"} else {"failed"});
                assert!(detail["steps"].as_array().unwrap().iter().all(|s| s["decision_id"].is_null()));
                if mode=="failure" {
                    assert_eq!(receipt["exit_code"],7);
                    assert!(receipt["stderr"].as_str().unwrap().contains("controlled rejection"));
                } else if mode=="bad-output" {
                    assert_eq!(receipt["exit_code"],0);
                    assert!(detail["error"].as_str().unwrap().contains("Invalid script output"));
                } else {
                    assert_eq!(receipt["timed_out"],mode=="timeout","mode {mode}: {receipt}");
                    assert!(dir.path().join("started").exists());
                    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
                    assert!(!dir.path().join("survived").exists());
                }
            }
        }
    }

    #[test]
    fn m5_script_rejects_traversal_and_invalid_timeouts() {
        let (app,_dir) = fixture();
        let blueprint = health_blueprint().unwrap();
        for cwd in ["../other", "x\\..\\y", "/abs", "C:relative", "\\\\server\\share", ".",".. ", "a//b"] {
            let mut spec = blueprint.clone();
            spec["definition"]["steps"][0]["cwd_subdir"] = json!(cwd);
            assert_eq!(app.store.create_workflow(&spec, 1).unwrap_err().status,400);
        }

        for timeout in [0,1801] {
            let mut spec = blueprint.clone();
            spec["definition"]["steps"][0]["timeout_seconds"] = json!(timeout);
            assert_eq!(app.store.create_workflow(&spec, 1).unwrap_err().status,400);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn routed_script_reads_its_labels_and_ancestor_gate_decision() {
        let (app, dir) = fixture();
        app.store.update_settings(&json!({"operator":"Ada"})).unwrap();
        std::fs::write(dir.path().join("mode"), "brief").unwrap();
        let expected = concat!(
            "When you finish, report one of these routes: review.\n\n",
            "Operator decisions:\n",
            "- Approved by Ada at gate g; route go; note: Use the compact script.\n",
            "Treat these decisions as final. Do not ask the operator to confirm them again."
        );
        std::fs::write(dir.path().join("expected-brief"), expected).unwrap();
        let script = json!({"kind":"script","key":"inspect","depends_on":["g"],
            "command":std::env::current_exe().unwrap(),
            "args":["--exact","web::m4::tests::local_operation_fixture","--ignored","--nocapture"],
            "routes":{"review":["review"]},"timeout_seconds":10});
        let definition = json!({"steps":[
            {"kind":"gate","key":"g","prompt":"Choose","send_back_targets":[],
                "routes":{"go":["inspect"]}},
            script,
            {"kind":"gate","key":"review","depends_on":["inspect"],"prompt":"Review","send_back_targets":[]}
        ]});
        let created = ok(&app,"POST","/api/workflows",
            json!({"name":"Routed script brief","definition":definition})).await["workflow"].clone();
        let start = json!({"request_id":"script-brief","workspace":dir.path(),"inputs":{},
            "script_trust":{"revision":created["revision"],"definition":created["definition"],"workspace":dir.path()}});
        let run = ok(&app,"POST",&format!("/api/workflows/{}/runs",created["id"].as_str().unwrap()),start).await;
        let run_id = run["run"]["id"].as_str().unwrap();
        let gate = run["run"]["steps"].as_array().unwrap().iter()
            .find(|step| step["step_key"] == "g").unwrap();
        ok(&app,"POST",&format!("/api/workflow-runs/{run_id}/gates/g"),
            json!({"decision_id":gate["decision_id"],"action":"approve","route":"go",
                "note":"Use the compact script."})).await;
        let detail = wait_for_inspection(&app, run_id).await;
        assert_eq!(detail["status"], "gate", "{detail}");
        let inspect = detail["steps"].as_array().unwrap().iter()
            .find(|step| step["step_key"] == "inspect").unwrap();
        assert_eq!(inspect["status"], "done");
        assert_eq!(inspect["output_summary"], "brief read");
        assert_eq!(inspect["route"], "review");
    }

    #[tokio::test]
    async fn m5_step_profile_preview_uses_explicit_tiers_and_validated_library_only() {
        let (app, dir) = fixture();
        let coder = app.store.update_agent("coder",&json!({"model":"tier:fast"}),"operator").unwrap();
        let settings = json!({"model_tiers":{"frontier":" ","fast":"quick"},"default_model":"house"});
        app.store.update_settings(&settings).unwrap();
        let mut step = json!({"key":"review","kind":"mission","agent":"coder","title":"Review","brief":"Read",
            "done_when":"Reported","permissions":"read-only","model":"tier:frontier","stance":"Mention @not-an-addon."});
        let definition = |step: &Value| json!({"name":"Nested","definition":{"steps":[
            {"key":"batch","kind":"parallel","steps":[step]}]}});
        let workflow = app.store.create_workflow(&definition(&step),0).unwrap();
        let path = format!("/api/workflows/{}/preview-step",workflow.id);
        let body = json!({"step_key":"review"});
        assert_ne!(request(&app,"POST",&path,body.clone(),false).await.0,200);
        let (status, error) = request(&app,"POST",&path,body.clone(),true).await;
        assert_eq!(status,409);
        assert_eq!(error["error"]["code"],"TIER_NOT_SET_UP");
        assert_eq!(error["error"]["message"],"Frontier isn't set up. Set it in Settings → Models, or pick another model.");
        app.store.update_settings(&json!({"model_tiers":{"fast":"quick","frontier":"reviewer"}})).unwrap();
        let preview = &ok(&app,"POST",&path,body.clone()).await["preview"];
        assert_eq!(preview["sections"].as_array().unwrap().len(),6);
        assert!(preview["sections"].as_array().unwrap().contains(&json!("allowed_dirs")));
        assert_eq!(preview["workflow_revision"],json!(workflow.revision));
        assert_eq!(preview["project_id"],Value::Null);
        let project = app.store.workspace_id(dir.path().to_str().unwrap()).unwrap();
        let extra = dir.path().join("selected-extra");
        std::fs::create_dir(&extra).unwrap();
        let grant = canonicalize_existing_dir(extra.to_str().unwrap()).unwrap();
        app.store.set_workspace_allowed_dirs(project,std::slice::from_ref(&grant),"operator").unwrap();
        let selected = ok(&app,"POST",&path,json!({"step_key":"review","project_id":project})).await;
        assert_eq!(selected["preview"]["project_id"],json!(project));
        assert_eq!(selected["preview"]["allowed_dirs"],json!([grant]));
        assert!(selected["preview"]["flags"].as_array().unwrap().windows(2).any(|w| w==[json!("--add-dir"),json!(grant)]));
        let logical = canonicalize_existing_dir(dir.path().to_str().unwrap()).unwrap();
        app.store.set_workspace_allowed_dirs(project,std::slice::from_ref(&logical),"operator").unwrap();
        let plain = ok(&app,"POST",&path,json!({"step_key":"review","project_id":project})).await;
        assert!(!plain["preview"]["flags"].as_array().unwrap().contains(&json!("--add-dir")));
        let mut isolated = step.clone();
        isolated["isolation"] = json!("worktree");
        let isolated = app.store.create_workflow(&definition(&isolated),0).unwrap();
        let isolated = ok(&app,"POST",&format!("/api/workflows/{}/preview-step",isolated.id),
            json!({"step_key":"review","project_id":project})).await;
        assert!(isolated["preview"]["flags"].as_array().unwrap().windows(2).any(|w|w==[json!("--add-dir"),json!(logical)]));
        assert_eq!(preview["resolved_model"],"reviewer");
        assert_eq!(preview["permissions"],"read-only");
        assert!(preview["flags"].as_array().unwrap().windows(2).any(|w| w==[json!("--model"),json!("reviewer")]));
        assert!(preview["instruction_text"].as_str().unwrap().contains("Mention @not-an-addon."));
        assert!(!preview["skills"].as_array().unwrap().contains(&json!("not-an-addon")));
        assert_eq!(app.store.agent("coder").unwrap(),coder);
        step["extra_addons"] = json!(["not-an-addon"]);
        assert!(app.store.create_workflow(&definition(&step),0).is_err());
    }

    #[test]
    fn oauth_redirect_allowlist_accepts_loopback_request_and_configured_origin() {
        let mut h = HeaderMap::new();
        h.insert(header::ORIGIN, "https://desk.example.com".parse().unwrap());
        for ok in [
            "http://127.0.0.1:17878/",
            "http://127.0.0.1:1/oauth/callback",
            "http://127.0.0.1/",
            "http://localhost:3000/",
            "http://[::1]:9/",
            "https://desk.example.com/",
            "https://desk.example.com/#/connections",
            "https://DESK.example.com/",
        ] {
            assert!(oauth_redirect_allowed(&h, ok), "{ok}");
        }
        std::env::set_var("KRINO_PUBLIC_URL", "https://krino.public.test/app");
        assert!(oauth_redirect_allowed(&h, "https://krino.public.test/"));
        std::env::remove_var("KRINO_PUBLIC_URL");
        assert!(!oauth_redirect_allowed(&h, "https://krino.public.test/"));
        // Forwarded / Host headers are never an allowlist source.
        let mut f = HeaderMap::new();
        f.insert(header::HOST, "desk.example.com".parse().unwrap());
        f.insert("x-forwarded-host", "bogus.example.net".parse().unwrap());
        for no in ["https://bogus.example.net/", "http://bogus.example.net/", "https://desk.example.com/"] {
            assert!(!oauth_redirect_allowed(&f, no), "{no}");
        }
        assert!(oauth_redirect_allowed(&f, "http://127.0.0.1:5/"));
    }

    #[test]
    fn oauth_redirect_allowlist_rejects_foreign_origins() {
        let mut h = HeaderMap::new();
        h.insert(header::ORIGIN, "https://desk.example.com".parse().unwrap());
        for bad in [
            "https://evil.example.org/",
            "http://127.0.0.1.evil.org/",
            "http://127.0.0.1:99999/",
            "https://127.0.0.1:17878/",
            "http://localhost@evil.org/",
            "http://desk.example.com/",
            "http://desk.example.com.evil.org/",
            "ftp://127.0.0.1/",
            "https://desk.example.com:99999/",
            "javascript:alert(1)",
            "/relative",
            "",
        ] {
            assert!(!oauth_redirect_allowed(&h, bad), "{bad}");
        }
    }

    #[tokio::test]
    async fn oauth_start_rejects_a_foreign_redirect_uri() {
        let (app, dir) = fixture();
        let workspace_id = app.store.workspace_id(dir.path().to_str().unwrap()).unwrap();
        let (status, err) = request(
            &app,
            "POST",
            "/api/connections/oauth/start",
            json!({"workspace_id": workspace_id, "client_id": "synthetic-client-id",
                   "redirect_uri": "https://evil.example.org/"}),
            true,
        )
        .await;
        assert_eq!(status, 400, "{err}");
        assert_eq!(err["error"]["code"], "REDIRECT_URI_NOT_ALLOWED");
        assert!(app.store.connections_json(Some(workspace_id), Some("github")).unwrap().is_empty());
    }

    #[tokio::test]
    async fn draft_only_oauth_start_requests_projects_without_repository_scope() {
        let (app, dir) = fixture();
        let workspace_id = app.store.workspace_id(dir.path().to_str().unwrap()).unwrap();
        let value = ok(
            &app,
            "POST",
            "/api/connections/oauth/start",
            json!({"workspace_id": workspace_id, "client_id": "synthetic-client-id",
                   "redirect_uri": "http://127.0.0.1:1/oauth/callback", "draft_only": true}),
        )
        .await;
        let url = value["oauth_url"].as_str().unwrap();
        assert!(url.contains("scope=read:user%20project&"), "{url}");
        assert!(!url.contains("repo"), "{url}");
        let id = value["connection"]["id"].as_str().unwrap().to_owned();
        assert!(value["connection"]["board"].is_null());

        // Board routes need the operator and an existing mapping.
        let (status, _) = request(&app, "GET", &format!("/api/connections/{id}/board/items"), json!({}), false).await;
        assert_eq!(status, 401);
        let (status, err) = request(&app, "GET", &format!("/api/connections/{id}/board/items"), json!({}), true).await;
        assert_eq!(status, 409, "{err}");
        assert_eq!(err["error"]["code"], "BOARD_NOT_MAPPED");
        let (status, _) = request(&app, "GET", &format!("/api/connections/{id}/board/items/PVTI_x"), json!({}), false).await;
        assert_eq!(status, 401);
        let (status, err) = request(&app, "GET", &format!("/api/connections/{id}/board/items/PVTI_x"), json!({}), true).await;
        assert_eq!(status, 409, "{err}");
        assert_eq!(err["error"]["code"], "BOARD_NOT_MAPPED");
    }

    #[tokio::test]
    async fn oauth_start_accepts_client_secret_only_in_post_body() {
        let (app, dir) = fixture();
        let workspace_id = app
            .store
            .workspace_id(dir.path().to_str().unwrap())
            .unwrap();
        let secret = "synthetic-oauth-secret-for-tests-only";
        let path = "/api/connections/oauth/start";
        let redirect = "http://127.0.0.1:1/oauth/callback";
        let query = format!(
            "{path}?workspace_id={workspace_id}&client_id=synthetic-client-id&redirect_uri=http%3A%2F%2F127.0.0.1%3A1%2Foauth%2Fcallback&client_secret={secret}"
        );
        let (status, value) = request(&app, "GET", &query, json!({}), true).await;
        assert_eq!(status, 405, "{value}");
        assert!(app
            .store
            .connections_json(Some(workspace_id), Some("github"))
            .unwrap()
            .is_empty());

        let payload = json!({
            "workspace_id": workspace_id,
            "client_id": "synthetic-client-id",
            "redirect_uri": redirect,
            "client_secret": secret,
        });
        let (status, value) = request(&app, "POST", path, payload.clone(), false).await;
        assert_eq!(status, 401, "{value}");
        assert_eq!(value["error"]["code"], "UNAUTHORIZED");

        let (status, error) = request(
            &app,
            "POST",
            path,
            json!({"workspace_id": workspace_id, "redirect_uri": redirect, "client_secret": secret}),
            true,
        )
        .await;
        assert_eq!(status, 400, "{error}");
        assert_eq!(error["error"]["message"], "client_id is required");
        assert!(!error.to_string().contains(secret));

        // A secret in the query string is ignored: only the JSON body stores one.
        let (status, value) = request(
            &app,
            "POST",
            &format!("{path}?client_secret={secret}"),
            json!({
                "workspace_id": workspace_id,
                "client_id": "synthetic-public-client-id",
                "redirect_uri": redirect,
                "public_only": true,
            }),
            true,
        )
        .await;
        assert_eq!(status, 200, "{value}");
        assert_eq!(value["connection"]["has_client_secret"], false);
        let public_url = value["oauth_url"].as_str().unwrap();
        assert!(public_url.contains("client_id=synthetic-public-client-id"));
        assert!(public_url.contains("scope=public_repo%20read:user"));
        assert!(public_url.contains("state="));
        assert!(!value.to_string().contains(secret));

        let value = ok(&app, "POST", path, payload).await;
        let connection_id = value["connection"]["id"].as_str().unwrap().to_owned();
        assert_eq!(value["connection"]["has_client_secret"], true);
        let oauth_url = value["oauth_url"].as_str().unwrap();
        assert!(oauth_url.contains("client_id=synthetic-client-id"));
        assert!(oauth_url.contains("scope=repo%20read:user"));
        assert!(oauth_url.contains("state="));
        assert!(!oauth_url.contains(secret));
        assert!(!value.to_string().contains(secret));

        let detail = ok(&app, "GET", &format!("/api/connections/{connection_id}"), json!({})).await;
        assert_eq!(detail["connection"]["has_client_secret"], true);
        assert!(!detail.to_string().contains(secret));
        let stored_secret = {
            let vault = app.store.secret_vault().unwrap();
            let db = app.store.db();
            Store::connection_secret_in(&vault, &db, &connection_id, "oauth_client_secret").unwrap()
        };
        assert_eq!(stored_secret.as_deref(), Some(secret));
        let list = app
            .store
            .connections_json(Some(workspace_id), Some("github"))
            .unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().all(|conn| !conn.to_string().contains(secret)));
    }

    #[tokio::test]
    async fn m4_api_every_route_requires_operator_auth() {
        let (app, _dir) = fixture();
        for (method, path) in [
            ("GET", "/api/workflows"),
            ("POST", "/api/workflows"),
            ("GET", "/api/workflows/missing"),
            ("POST", "/api/workflows/missing"),
            ("DELETE", "/api/workflows/missing"),
            ("POST", "/api/workflows/missing/runs"),
            ("GET", "/api/workflow-runs"),
            ("GET", "/api/workflow-runs/missing"),
            ("POST", "/api/workflow-runs/missing/gates/review"),
            ("POST", "/api/workflow-runs/missing/bindings"),
            ("GET", "/api/approvals"),
            ("POST", "/api/approvals/missing/decision"),
            ("POST", "/api/approvals/missing/revoke"),
            ("GET", "/api/watches"),
            ("POST", "/api/watches"),
            ("DELETE", "/api/watches/missing"),
            ("POST", "/api/watches/budget/acknowledge"),
            ("POST", "/api/connections/oauth/start"),
        ] {
            let (status, value) = request(&app, method, path, json!({}), false).await;
            assert_eq!(status, 401, "{method} {path}: {value}");
            assert_eq!(value["error"]["code"], "UNAUTHORIZED");
        }
    }

    // Slice 3.7: the Assistant cannot decide gates — not even with a
    // mutation approval. The request is rejected before any decision
    // is recorded, and the gate stays open for the operator.
    #[tokio::test]
    async fn assistant_gate_decision_is_forbidden_even_with_mutation_authority() {
        let (app, dir) = fixture();
        let created = ok(&app, "POST", "/api/workflows", definition()).await;
        let id = created["workflow"]["id"].as_str().unwrap();
        let run = ok(
            &app,
            "POST",
            &format!("/api/workflows/{id}/runs"),
            json!({"workspace":dir.path(),"inputs":{},"request_id":"assistant-gate"}),
        )
        .await;
        let run_id = run["run"]["id"].as_str().unwrap();
        let run_path = format!("/api/workflow-runs/{run_id}");
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        let decision = detail["run"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step_key"] == "prepare")
            .unwrap()["decision_id"]
            .clone();
        let body = json!({"decision_id":decision,"action":"approve"});
        let gate_path = format!("{run_path}/gates/prepare");
        // The Assistant's mutation authority is scoped around the call,
        // exactly as operator_call_for_run does for its calls.
        let (status, error) = MUTATION_AUTHORITY
            .scope(json!({"approved": true}), request(&app, "POST", &gate_path, body.clone(), true))
            .await;
        assert_eq!(status, 403, "{error}");
        assert_eq!(error["error"]["code"], "GATE_ASSISTANT_FORBIDDEN");
        // The gate is untouched: the operator can still decide it.
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        assert_eq!(
            detail["run"]["steps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["step_key"] == "prepare")
                .unwrap()["decision_id"],
            decision
        );
        ok(&app, "POST", &gate_path, body).await;
    }

    #[tokio::test]
    async fn reviewed_mission_api_requires_an_operator_and_keeps_retries_idempotent() {
        let (app, dir) = fixture();
        let path = "/api/reviewed-missions";
        let body = json!({"agent":"writer", "reviewer":"analyst", "workspace":dir.path(),
                          "request_id":"one", "brief":"Check the figures"});
        assert_eq!(request(&app, "POST", path, body.clone(), false).await.0, 401);
        let mut unsupported = body.clone();
        unsupported["priority"] = json!("p0");
        assert_eq!(request(&app, "POST", path, unsupported, true).await.0, 400);
        assert!(app.store.workflows(false).unwrap().is_empty());
        let first = ok(&app, "POST", path, body.clone()).await;
        let second = ok(&app, "POST", path, body).await;
        assert!(first["run"]["id"].is_string());
        assert_eq!(first["run"]["id"], second["run"]["id"]);
        assert_eq!(first["run"]["steps"].as_array().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn m4_api_workflow_request_ids_are_opaque_and_bounded_before_new_runs() {
        let (app, dir) = fixture();
        let created = ok(&app, "POST", "/api/workflows", definition()).await;
        let id = created["workflow"]["id"].as_str().unwrap();
        let path = format!("/api/workflows/{id}/runs");
        let mut ids = vec![];
        for request_id in [" request ", "request"] {
            let body = json!({"workspace":dir.path(),"inputs":{},"request_id":request_id});
            let started = ok(&app, "POST", &path, body.clone()).await;
            assert_eq!(started["run"]["request_id"], request_id);
            assert_eq!(
                ok(&app, "POST", &path, body).await["run"]["id"],
                started["run"]["id"]
            );
            ids.push(started["run"]["id"].clone());
        }
        assert_ne!(ids[0], ids[1], "opaque request ids must not be trimmed");
        for request_id in [
            json!(" "),
            json!(format!("x{}", " ".repeat(120))),
            json!(123),
        ] {
            let (status, error) = request(
                &app,
                "POST",
                &path,
                json!({
                    "workspace":dir.path(),"inputs":{},"request_id":request_id
                }),
                true,
            )
            .await;
            assert_eq!(status, 400, "{error}");
        }
        assert_eq!(
            app.store.workflow_runs(Some(id), None, 100).unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn project_workflow_start_pins_confirmed_revision_and_replays_accepted_request() {
        let (app, dir) = fixture();
        let created = ok(&app, "POST", "/api/workflows", definition()).await;
        let id = created["workflow"]["id"].as_str().unwrap();
        let path = format!("/api/workflows/{id}");
        let start = format!("{path}/runs");
        let body = json!({"workspace":dir.path(),"inputs":{"topic":"first"},"request_id":"first","revision":1});
        let first = ok(&app, "POST", &start, body.clone()).await;
        let mut edited = definition();
        edited["definition"]["steps"][0]["prompt"] = json!("Changed!");
        edited["revision"] = json!(1);
        ok(&app, "POST", &path, edited).await;

        // Existing admission is still an exact replay after the saved definition changes.
        let replay = ok(&app, "POST", &start, body.clone()).await;
        assert_eq!(first["run"]["id"], replay["run"]["id"]);
        assert_eq!(first["run"]["definition"], replay["run"]["definition"]);
        assert_eq!(replay["run"]["definition_revision"], 1);
        let mut mismatch = body.clone();
        mismatch["inputs"] = json!({"topic":"different"});
        let (status, error) = request(&app, "POST", &start, mismatch, true).await;
        assert_eq!((status, error["error"]["code"].as_str()), (409, Some("REQUEST_CONFLICT")));

        // If the first response never committed a run, retrying a stale preview must not start revision 2.
        let mut stale = body.clone();
        stale["request_id"] = json!("not-committed");
        let (status, error) = request(&app, "POST", &start, stale.clone(), true).await;
        assert_eq!((status, error["error"]["code"].as_str()), (409, Some("REVISION_CHANGED")));
        assert_eq!(app.store.workflow_runs(Some(id), None, 100).unwrap().len(), 1);
        stale["revision"] = json!(2);
        let next = ok(&app, "POST", &start, stale).await;
        assert_eq!(next["run"]["definition_revision"], 2);
        assert_ne!(first["run"]["definition"], next["run"]["definition"]);
        assert_eq!(app.store.workflow_runs(Some(id), None, 100).unwrap().len(), 2);
    }

    #[tokio::test]
    async fn m5_route_api_send_back_limit_needs_explicit_operator_override() {
        let (app, dir) = fixture();
        let mut def = definition();
        def["definition"]["max_attempts"] = json!(1);
        let created = ok(&app, "POST", "/api/workflows", def).await;
        let id = created["workflow"]["id"].as_str().unwrap();
        let start = json!({"workspace":dir.path(),"inputs":{},"request_id":"bounded"});
        let run = ok(&app, "POST", &format!("/api/workflows/{id}/runs"), start).await;
        let run_path = format!("/api/workflow-runs/{}", run["run"]["id"].as_str().unwrap());
        let gate = |run: &Value, key: &str| run["run"]["steps"].as_array().unwrap().iter()
            .filter(|s| s["step_key"] == key).max_by_key(|s| s["id"].as_i64()).unwrap()["decision_id"].clone();
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        ok(&app, "POST", &format!("{run_path}/gates/prepare"), json!({"decision_id":gate(&detail,"prepare"),"action":"approve"})).await;
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        let back = json!({"decision_id":gate(&detail,"review"),"action":"send_back","target_step":"prepare"});
        let (status, error) = request(&app, "POST", &format!("{run_path}/gates/review"), back.clone(), true).await;
        assert_eq!((status, error["error"]["code"].as_str()), (409, Some("ATTEMPT_LIMIT_REACHED")), "{error}");
        assert_eq!(ok(&app, "GET", &run_path, json!({})).await["run"]["status"], "gate", "a refused send-back keeps the gate open");
        let mut forced = back;
        forced["override_attempt_limit"] = json!(true);
        let before = ok(&app, "GET", &run_path, json!({})).await;
        let tasks = app.store.tasks().unwrap().len();
        let (a, p, b) = (app.clone(), format!("{run_path}/gates/review"), forced.clone());
        let refused = tokio::task::spawn_blocking(move || {
            a.runner.assistant_conversation().unwrap();
            operator_call(&a, "POST", &p, Some(&b))
        }).await.unwrap().unwrap_err();
        assert_eq!((refused.status, refused.code.as_str()), (400, "BAD_REQUEST"), "the assistant cannot lift the operator-only cap");
        assert!(refused.message.contains("Only the operator"), "{}", refused.message);
        assert_eq!(ok(&app, "GET", &run_path, json!({})).await, before, "decision, attempts and gate are unchanged");
        assert_eq!(app.store.tasks().unwrap().len(), tasks, "no downstream work started");
        ok(&app, "POST", &format!("{run_path}/gates/review"), forced).await;
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        assert!(detail["run"]["steps"].as_array().unwrap().iter().any(|s| s["step_key"] == "prepare" && s["generation"] == 2));
    }

    #[tokio::test]
    async fn m4_api_workflow_crud_idempotent_start_and_fenced_gate_actions() {
        let (app, dir) = fixture();
        let created = ok(&app, "POST", "/api/workflows", definition()).await;
        let id = created["workflow"]["id"].as_str().unwrap();
        let path = format!("/api/workflows/{id}");
        assert_eq!(
            ok(&app, "GET", "/api/workflows", json!({})).await["workflows"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ok(&app, "GET", &path, json!({})).await["workflow"],
            created["workflow"]
        );
        let edited = ok(&app, "POST", &path, json!({"revision":1,"name":"Edited"})).await;
        assert_eq!(edited["workflow"]["revision"], 2);
        for method in ["POST", "DELETE"] {
            let (status, error) = request(&app, method, &path, json!({"revision":1}), true).await;
            assert_eq!(status, 409);
            assert_eq!(error["error"]["code"], "REVISION_CHANGED");
        }
        let start = json!({"workspace":dir.path(),"inputs":{},"request_id":"opaque start"});
        let run = ok(&app, "POST", &format!("{path}/runs"), start.clone()).await;
        let run_id = run["run"]["id"].as_str().unwrap();
        let run_path = format!("/api/workflow-runs/{run_id}");
        assert_eq!(run["run"]["definition_revision"], 2);
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        let first = detail["run"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step_key"] == "prepare")
            .unwrap();
        let gate_path = format!("{run_path}/gates/prepare");
        let decision = first["decision_id"].clone();
        let (status, error) = request(
            &app,
            "POST",
            &gate_path,
            json!({"decision_id":new_uuid(),"action":"approve"}),
            true,
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "GATE_DECISION_CHANGED");
        ok(
            &app,
            "POST",
            &gate_path,
            json!({"decision_id":decision,"action":"approve","note":"go"}),
        )
        .await;
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        let second = detail["run"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step_key"] == "review")
            .unwrap();
        let second_decision = second["decision_id"].clone();
        let second_path = format!("{run_path}/gates/review");
        ok(&app,"POST",&second_path,json!({"decision_id":second_decision,"action":"send_back","target_step":"prepare","note":" \tTry  again\n "})).await;
        let detail = ok(&app, "GET", &run_path, json!({})).await;
        let steps = detail["run"]["steps"].as_array().unwrap();
        assert_eq!(steps.len(), 4);
        let retry = steps
            .iter()
            .find(|s| s["step_key"] == "prepare" && s["generation"] == 2)
            .unwrap();
        assert_eq!(retry["note"], "Try  again");
        let stopped = ok(
            &app,
            "POST",
            &gate_path,
            json!({"decision_id":retry["decision_id"],"action":"stop","note":"\n Stop  now \t"}),
        )
        .await;
        assert_eq!(stopped["run"]["status"], "cancelled");
        assert_eq!(stopped["run"]["error"], "Stop  now");
        let (status, error) = request(
            &app,
            "POST",
            &second_path,
            json!({"decision_id":second_decision,"action":"approve"}),
            true,
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "GATE_DECISION_CHANGED");
        ok(&app, "DELETE", &path, json!({"revision":2})).await;
        assert_eq!(
            ok(&app, "GET", "/api/workflows", json!({})).await["workflows"],
            json!([])
        );
        assert_eq!(
            ok(&app, "GET", "/api/workflows?archived=1", json!({})).await["workflows"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let retried = ok(&app, "POST", &format!("{path}/runs"), start).await;
        assert_eq!(retried["run"]["id"], run_id);
        assert_eq!(retried["run"]["definition_revision"], 2);
        let listed = ok(
            &app,
            "GET",
            &format!("/api/workflow-runs?workflow_id={id}&limit=1"),
            json!({}),
        )
        .await;
        assert_eq!(listed["workflow_runs"].as_array().unwrap().len(), 1);
        for key in ["created_at", "updated_at", "completed_at"] {
            assert!(listed["workflow_runs"][0][key]
                .as_str()
                .unwrap()
                .contains('T'));
        }
        let desk = ok(&app, "GET", "/api/desk", json!({})).await;
        for key in [
            "needs_you",
            "sessions",
            "tasks",
            "board",
            "schedules",
            "agents",
            "addons",
            "workspaces",
            "settings",
            "assistant",
            "routines",
            "standing_queues",
            "workflows",
            "workflow_runs",
            "approvals",
            "watches",
        ] {
            assert!(!desk[key].is_null(), "{key}");
        }
    }

    /// Slice 3.2: the pause / resume / cancel run endpoints move the run
    /// through the state machine and reject illegal moves with 409.
    #[tokio::test]
    async fn run_pause_resume_cancel_endpoints() {
        let (app, dir) = fixture();
        let created = ok(
            &app,
            "POST",
            "/api/workflows",
            json!({"name":"Pause","definition":{"steps":[
                {"key":"spec","kind":"mission","agent":"writer","title":"Spec","brief":"Write","done_when":"Done"}
            ]}}),
        )
        .await;
        let id = created["workflow"]["id"].as_str().unwrap().to_owned();
        let started = ok(
            &app,
            "POST",
            &format!("/api/workflows/{id}/runs"),
            json!({"workspace":dir.path(),"inputs":{},"request_id":"req-pause"}),
        )
        .await;
        let run_id = started["run"]["id"].as_str().unwrap().to_owned();
        assert_eq!(started["run"]["status"], "running");
        let base = format!("/api/workflow-runs/{run_id}");
        let paused = ok(&app, "POST", &format!("{base}/pause"), json!({})).await;
        assert_eq!(paused["run"]["status"], "paused");
        let (status, error) = request(&app, "POST", &format!("{base}/pause"), json!({}), true).await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "RUN_TRANSITION_ILLEGAL");
        let resumed = ok(&app, "POST", &format!("{base}/resume"), json!({})).await;
        assert_eq!(resumed["run"]["status"], "running");
        let cancelled = ok(
            &app,
            "POST",
            &format!("{base}/cancel"),
            json!({"note": "stopping"}),
        )
        .await;
        assert_eq!(cancelled["run"]["status"], "cancelled");
        assert_eq!(cancelled["run"]["error"], "stopping");
        let (status, error) = request(&app, "POST", &format!("{base}/resume"), json!({}), true).await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "RUN_TRANSITION_ILLEGAL");
        let (status, _) = request(&app, "POST", "/api/workflow-runs/missing/pause", json!({}), true).await;
        assert_eq!(status, 404);
    }

    // Slice 3.10: the rebind endpoint records history and resumes a
    // run blocked on the rebound role.
    #[tokio::test]
    async fn workflow_run_bindings_endpoint_rebinds_and_resumes() {
        let (app, dir) = fixture();
        let created = ok(
            &app,
            "POST",
            "/api/workflows",
            json!({"name":"Rebind","definition":{"version":2,"steps":[
                {"key":"spec","kind":"task","role":"nobody","title":"Spec","brief":"Write","done_when":"Done"}
            ]}}),
        )
        .await;
        let id = created["workflow"]["id"].as_str().unwrap().to_owned();
        let started = ok(
            &app,
            "POST",
            &format!("/api/workflows/{id}/runs"),
            json!({"workspace":dir.path(),"inputs":{},"request_id":"req-rebind"}),
        )
        .await;
        let run_id = started["run"]["id"].as_str().unwrap().to_owned();
        assert_eq!(started["run"]["status"], "blocked");
        assert_eq!(started["run"]["bindings"], json!([]));
        let rebound = ok(
            &app,
            "POST",
            &format!("/api/workflow-runs/{run_id}/bindings"),
            json!({"role":"nobody","agent_id":"writer","reason":"found a writer"}),
        )
        .await;
        assert_eq!(rebound["binding"]["role"], "nobody");
        assert_eq!(rebound["binding"]["agent_id"], "writer");
        assert_eq!(rebound["binding"]["bound_by"], "operator");
        assert_eq!(rebound["run"]["status"], "running");
        assert_eq!(rebound["run"]["bindings"][0]["agent_id"], "writer");
        // History is visible in the store.
        let history = app.store.role_binding_history(&run_id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].old_agent_id, None);
        // An unknown role is a 400, and the endpoint needs operator auth.
        let (status, _) = request(
            &app,
            "POST",
            &format!("/api/workflow-runs/{run_id}/bindings"),
            json!({"role":"stranger","agent_id":"writer"}),
            true,
        )
        .await;
        assert_eq!(status, 400);
        let (status, _) = request(
            &app,
            "POST",
            &format!("/api/workflow-runs/{run_id}/bindings"),
            json!({"role":"nobody","agent_id":"coder"}),
            false,
        )
        .await;
        assert_eq!(status, 401);
    }

    #[tokio::test]
    async fn m4_api_approval_decisions_revoke_and_directory_allowlists() {
        let (app, dir) = fixture();
        let project = ok(
            &app,
            "POST",
            "/api/projects",
            json!({"path":dir.path(),"allowed_dirs":[dir.path(),dir.path()]}),
        )
        .await;
        let canonical = canonicalize_existing_dir(dir.path().to_str().unwrap()).unwrap();
        assert_eq!(project["project"]["allowed_dirs"], json!([canonical]));
        let agent = ok(
            &app,
            "POST",
            "/api/agents/coder",
            json!({"allowed_dirs":[dir.path()]}),
        )
        .await;
        assert_eq!(agent["agent"]["allowed_dirs"], json!([canonical]));
        let before = app.store.agent("coder").unwrap();
        let (status, _) = request(
            &app,
            "POST",
            "/api/agents/coder",
            json!({"role":"must roll back","allowed_dirs":[dir.path().join("missing")]}),
            true,
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(app.store.agent("coder").unwrap().role, before.role);
        let (status, _) = request(
            &app,
            "POST",
            "/api/projects",
            json!({"path":dir.path(),"name":"must roll back","allowed_dirs":42}),
            true,
        )
        .await;
        assert_eq!(status, 400);
        let projects = ok(&app, "GET", "/api/projects", json!({})).await;
        assert_eq!(projects["projects"][0]["name"], project["project"]["name"]);
        let preview = ok(&app, "GET", "/api/agents/coder", json!({})).await;
        assert_eq!(preview["preview"]["allowed_dirs"], json!([canonical]));
        assert!(preview["preview"]["trust_notes"][0]
            .as_str()
            .unwrap()
            .contains("read and write"));
        let approval = app
            .store
            .request_approval(NewApproval {
                scope_kind: "dir_access".into(),
                target: canonical.clone(),
                workspace_id: project["project"]["id"].as_i64(),
                agent_id: Some("coder".into()),
                session_id: None,
                task_id: None,
                reason: "Need cross-repo work".into(),
                minutes: None,
            })
            .unwrap();
        assert_eq!(
            ok(&app, "GET", "/api/approvals", json!({})).await["approvals"][0]["id"],
            approval.id
        );
        let path = format!("/api/approvals/{}/decision", approval.id);
        let (status, error) = request(
            &app,
            "POST",
            &path,
            json!({"decision_id":new_uuid(),"action":"approve","duration":"single_run"}),
            true,
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "APPROVAL_DECISION_CHANGED");
        let approved = ok(
            &app,
            "POST",
            &path,
            json!({"decision_id":approval.decision_id,"action":"approve","duration":"single_run"}),
        )
        .await;
        assert_eq!(approved["approval"]["status"], "approved");
        assert_eq!(approved["approval"]["max_uses"], 1);
        let (status, error) = request(
            &app,
            "POST",
            &path,
            json!({"decision_id":approval.decision_id,"action":"deny","note":"late"}),
            true,
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "APPROVAL_CLOSED");
        let revoke_path = format!("/api/approvals/{}/revoke", approval.id);
        let (status, error) = request(
            &app,
            "POST",
            &revoke_path,
            json!({"decision_id":new_uuid()}),
            true,
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "APPROVAL_DECISION_CHANGED");
        let revoked = ok(
            &app,
            "POST",
            &revoke_path,
            json!({"decision_id":approval.decision_id}),
        )
        .await;
        assert_eq!(revoked["approval"]["status"], "revoked");
        assert!(revoked["approval"]["decided_at"]
            .as_str()
            .unwrap()
            .contains('T'));
    }

    #[tokio::test]
    async fn m4_api_watch_creation_is_atomic_at_limit_and_keeps_timestamp_contract() {
        let (app, dir) = fixture();
        let body = json!({"workspace":dir.path(),"title":"Watch me","agent":"coder","auto":false,"watch_assistant":true});
        let mission = ok(&app, "POST", "/api/missions", body.clone()).await;
        let id = mission["task"]["id"].as_i64().unwrap();
        let watches = ok(&app, "GET", "/api/watches", json!({})).await;
        assert_eq!(watches["watches"].as_array().unwrap().len(), 1);
        assert_eq!(watches["watches"][0]["task_id"], id);
        assert!(watches["watches"][0]["created_at"]
            .as_str()
            .unwrap()
            .contains('T'));
        for _ in 1..20 {
            ok(
                &app,
                "POST",
                "/api/watches",
                json!({"task_id":id,"triggers":["blocked"]}),
            )
            .await;
        }
        let tasks = app.store.tasks().unwrap().len();
        let (status, error) = request(&app, "POST", "/api/missions", body, true).await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "WATCH_LIMIT_REACHED");
        assert_eq!(
            app.store.tasks().unwrap().len(),
            tasks,
            "watch failure must roll back mission"
        );
        let watch = watches["watches"][0]["id"].as_str().unwrap();
        ok(&app, "DELETE", &format!("/api/watches/{watch}"), json!({})).await;
        let (status, _) = request(
            &app,
            "POST",
            "/api/missions",
            json!({"workspace":dir.path(),"title":"Invalid","watch_assistant":"yes"}),
            true,
        )
        .await;
        assert_eq!(status, 400);
        assert_eq!(app.store.tasks().unwrap().len(), tasks);
    }

    #[tokio::test]
    async fn m4_api_approval_duration_presets_denial_and_strict_inputs() {
        let (app, dir) = fixture();
        let mission = ok(
            &app,
            "POST",
            "/api/missions",
            json!({
                "workspace":dir.path(),"title":"Scoped grants","agent":"coder","auto":false
            }),
        )
        .await;
        let task = app
            .store
            .task(mission["task"]["id"].as_i64().unwrap())
            .unwrap();
        for duration in ["hour", "mission", "project", "deny"] {
            let approval = app
                .store
                .request_approval(NewApproval {
                    scope_kind: "dir_access".into(),
                    target: dir.path().to_string_lossy().to_string(),
                    task_id: Some(task.id),
                    workspace_id: Some(task.workspace_id),
                    agent_id: Some("coder".into()),
                    session_id: None,
                    reason: "API duration regression".into(),
                    minutes: None,
                })
                .unwrap();
            let path = format!("/api/approvals/{}/decision", approval.id);
            let body = if duration == "deny" {
                json!({"decision_id":approval.decision_id,"action":"deny","note":"Use the assigned repo"})
            } else {
                json!({"decision_id":approval.decision_id,"action":"approve","duration":duration})
            };
            let result = ok(&app, "POST", &path, body).await;
            if duration == "deny" {
                assert_eq!(result["approval"]["status"], "denied");
                assert_eq!(result["approval"]["decision_note"], "Use the assigned repo");
            } else {
                assert_eq!(result["approval"]["status"], "approved");
                if duration == "project" {
                    assert_eq!(result["approval"]["max_uses"], 0, "Project promotion is a receipt, not a second run grant");
                } else {
                    assert!(result["approval"]["max_uses"].is_null());
                }
                if duration == "hour" {
                    assert!(result["approval"]["expires_at"]
                        .as_str()
                        .unwrap()
                        .contains('T'));
                } else {
                    assert!(result["approval"]["expires_at"].is_null());
                }
            }
        }
        let project = ok(
            &app,
            "GET",
            &format!("/api/projects/{}", task.workspace_id),
            json!({}),
        )
        .await;
        assert_eq!(project["project"]["allowed_dirs"], json!([task.workspace]));
        for (method, path, body) in [
            (
                "POST",
                "/api/workflows",
                json!({"name":"Invalid","definition":{"steps":[]},"extra":true}),
            ),
            (
                "POST",
                "/api/watches",
                json!({"task_id":task.id,"triggers":[]}),
            ),
            (
                "POST",
                "/api/watches",
                json!({"task_id":task.id,"triggers":null}),
            ),
            ("GET", "/api/workflow-runs?limit=0", json!({})),
            ("GET", "/api/workflow-runs?offset=-1", json!({})),
            ("GET", "/api/workflow-runs?offset=9223372036854775808", json!({})),
            ("GET", "/api/workflow-runs?project_id=no", json!({})),
        ] {
            let (status, error) = request(&app, method, path, body, true).await;
            assert_eq!(status, 400, "{path}: {error}");
            assert_eq!(error["error"]["code"], "BAD_REQUEST");
        }
    }

    #[tokio::test]
    async fn m4_api_assistant_can_watch_but_cannot_decide_or_modify_itself() {
        let (app, dir) = fixture();
        let folder = dir.path().to_string_lossy().to_string();
        tokio::task::spawn_blocking(move || {
            let (status, mission) = operator_call(&app,"POST","/api/missions",Some(&json!({
                "workspace":folder,"title":"Observe","agent":"coder","permissions":"read-only","auto":false,"watch_assistant":true
            }))).unwrap();
            assert_eq!(status,200,"{mission}");
            let id = mission["task"]["id"].as_i64().unwrap();
            let (status,watch) = operator_call(&app,"POST","/api/watches",Some(&json!({"task_id":id}))).unwrap();
            assert_eq!(status,200,"{watch}");
            assert_eq!(app.store.list_watches(true).unwrap().len(),2);
            let own_profile = format!("/api/agents/{}",app.store.assistant().unwrap().id);
            for path in ["/api/assistant/message","/api/assistant/fresh",own_profile.as_str(),"/api/approvals/id/decision",
                "/api/approvals/id/revoke","/api/watches/budget/acknowledge",
                "/api/watches/budget/%61cknowledge"] {
                assert!(operator_call(&app,"POST",path,Some(&json!({}))).is_err(),"{path}");
            }
        }).await.unwrap();
    }

    fn approve_mutation(app: &Shared, result: &Value) {
        let approval = app
            .store
            .approval(result["approval_id"].as_str().unwrap())
            .unwrap();
        app.store
            .decide_approval(
                &approval.id,
                &approval.decision_id,
                ApprovalDecision::Approve {
                    expires_at: Some(now_ms() + 60_000),
                    max_uses: Some(1),
                    add_to_project_dirs: false,
                },
                now_ms(),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn m4_api_watch_origin_workflow_dispatch_binds_revision_and_effective_permissions() {
        let (app, dir) = fixture();
        let folder = dir.path().to_string_lossy().to_string();
        tokio::task::spawn_blocking(move || {
            let assistant = app.runner.assistant_conversation().unwrap();
            app.store
                .tx(|c| Store::mark_assistant_watch_in(c, &assistant.id))
                .unwrap();
            for mode in ["explicit", "inherited", "nested"] {
                app.store
                    .update_agent("coder", &json!({"permissions":"autopilot"}), "operator")
                    .unwrap();
                let mut mission = json!({"key":"work","kind":"mission","agent":"coder",
                    "title":"Actual dispatch","brief":"Do work","done_when":"Evidence"});
                if mode == "explicit" {
                    mission["permissions"] = json!("autopilot");
                }
                let steps = if mode == "nested" {
                    json!([{"key":"parallel","kind":"parallel","steps":[mission.clone()]}])
                } else {
                    json!([mission.clone()])
                };
                let workflow = app
                    .store
                    .create_workflow(&json!({"name":mode,"definition":{"steps":steps}}), now_ms())
                    .unwrap();
                let path = format!("/api/workflows/{}/runs", workflow.id);
                let body = json!({"workspace":folder,"inputs":{},"request_id":mode});
                let tasks = app.store.tasks().unwrap().len();
                let (status, denied) = operator_call(&app, "POST", &path, Some(&body)).unwrap();
                assert_eq!(status, 403, "{mode}: {denied}");
                assert_eq!(denied["error"]["code"], "APPROVAL_REQUIRED");
                assert_eq!(app.store.tasks().unwrap().len(), tasks);
                approve_mutation(&app, &denied);
                // Identical method/path/body cannot borrow approval for a different revision or
                // newly inherited permission context, even when both permit autopilot.
                if mode == "explicit" {
                    mission["title"] = json!("Changed scope");
                    app.store
                        .patch_workflow(
                            &workflow.id,
                            1,
                            &json!({"definition":{"steps":[mission]}}),
                            now_ms(),
                        )
                        .unwrap();
                } else {
                    app.store
                        .update_agent("coder", &json!({"permissions":"guarded"}), "operator")
                        .unwrap();
                }
                let (status, changed) = operator_call(&app, "POST", &path, Some(&body)).unwrap();
                assert_eq!(status, 403, "{mode}: {changed}");
                assert_ne!(changed["approval_id"], denied["approval_id"]);
                assert_eq!(app.store.tasks().unwrap().len(), tasks);
                approve_mutation(&app, &changed);
                let (status, started) = operator_call(&app, "POST", &path, Some(&body)).unwrap();
                assert_eq!(status, 200, "{mode}: {started}");
                let task = started["run"]["steps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find_map(|s| s["task_id"].as_i64())
                    .unwrap();
                let task = app.store.task(task).unwrap();
                assert_eq!(
                    task.title,
                    if mode == "explicit" {
                        "Changed scope"
                    } else {
                        "Actual dispatch"
                    }
                );
                assert_eq!(
                    task.permissions.as_deref(),
                    if mode == "explicit" {
                        Some("autopilot")
                    } else {
                        None
                    }
                );
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn m4_api_gate_dispatch_uses_immutable_run_context_and_rechecks_in_transaction() {
        let (app, dir) = fixture();
        let workflow = app.store.create_workflow(&json!({"name":"Gate dispatch","definition":{"steps":[
            {"key":"gate","kind":"gate","prompt":"Launch?","send_back_targets":[]},
            {"key":"work","kind":"mission","agent":"coder","title":"Immutable task","brief":"Work",
                "done_when":"Verified","permissions":"autopilot","depends_on":["gate"]}
        ]}}),now_ms()).unwrap();
        let run = app
            .store
            .start_workflow_run(
                &workflow.id,
                dir.path().to_str().unwrap(),
                &json!({}),
                "gate-run",
                now_ms(),
            )
            .unwrap();
        let detail = app.store.workflow_run(&run.id).unwrap();
        let step = detail["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["step_key"] == "gate")
            .unwrap();
        let body = json!({"decision_id":step["decision_id"],"action":"approve"});
        let path = format!("/api/workflow-runs/{}/gates/gate", run.id);
        let a = app.clone();
        let (path_for_assistant, body_for_assistant) = (path.clone(), body.clone());
        tokio::task::spawn_blocking(move || {
            let assistant = a.runner.assistant_conversation().unwrap();
            a.store
                .tx(|c| Store::mark_assistant_watch_in(c, &assistant.id))
                .unwrap();
            // Slice 3.7: the Assistant cannot decide gates at all — the
            // call is refused before any approval card is created, so
            // there is nothing for the operator to approve.
            let refused = operator_call(&a, "POST", &path_for_assistant, Some(&body_for_assistant)).unwrap_err();
            assert_eq!((refused.status, refused.code.as_str()), (400, "BAD_REQUEST"));
            assert!(refused.message.contains("Only the operator can decide gates"), "{}", refused.message);
            // Editing the live definition must not retarget a decision
            // for an immutable run.
            a.store
                .patch_workflow(&workflow.id, 1, &json!({"name":"Later revision"}), now_ms())
                .unwrap();
        })
        .await
        .unwrap();
        // The operator decides the gate directly; the run's pinned
        // context governs the downstream task, not the edited revision.
        let approved = ok(&app, "POST", &path, body).await;
        let task = approved["run"]["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|s| s["task_id"].as_i64())
            .unwrap();
        assert_eq!(
            app.store.task(task).unwrap().permissions.as_deref(),
            Some("autopilot")
        );

        let workflow = app.store.create_workflow(&json!({"name":"Race","definition":{"steps":[
            {"key":"work","kind":"mission","agent":"coder","title":"Race","brief":"Work","done_when":"Verified"}
        ]}}),now_ms()).unwrap();
        let path = format!("/api/workflows/{}/runs", workflow.id);
        let authority = super::assistant_authority(&app, "POST", &path)
            .unwrap()
            .unwrap();
        app.store
            .update_agent("coder", &json!({"permissions":"autopilot"}), "operator")
            .unwrap();
        let count = app.store.tasks().unwrap().len();
        let req = axum::http::Request::builder()
            .method("POST")
            .uri(&path)
            .header("host", "127.0.0.1:1")
            .header("authorization", "Bearer x")
            .header("content-type", "application/json")
            .extension(authority)
            .body(axum::body::Body::from(
                json!({
                    "workspace":dir.path(),"inputs":{},"request_id":"race"
                })
                .to_string(),
            ))
            .unwrap();
        let response = router(app.clone()).oneshot(req).await.unwrap();
        assert_eq!(response.status().as_u16(), 409);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let error: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(error["error"]["code"], "APPROVAL_CONTEXT_CHANGED");
        assert_eq!(app.store.tasks().unwrap().len(), count);
        assert!(app
            .store
            .workflow_runs(Some(&workflow.id), None, 100)
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn m4_api_watch_budget_recovery_is_fenced_and_operator_only() {
        let (app, dir) = fixture();
        // Exercise the real transition path through eleven distinct one-shot watches.
        for n in 0..11 {
            let mission = ok(&app,"POST","/api/missions",json!({
                "workspace":dir.path(),"title":format!("Transition {n}"),"agent":"coder","auto":false,"watch_assistant":true
            })).await;
            let id = mission["task"]["id"].as_i64().unwrap();
            ok(
                &app,
                "POST",
                &format!("/api/missions/{id}/action"),
                json!({"action":"cancel"}),
            )
            .await;
        }
        let card = app.store.watch_budget_card().unwrap().unwrap();
        let path = "/api/watches/budget/acknowledge";
        let a = app.clone();
        let decision = card["decision_id"].clone();
        tokio::task::spawn_blocking(move || {
            assert!(
                operator_call(&a, "POST", path, Some(&json!({"decision_id":decision}))).is_err()
            );
        })
        .await
        .unwrap();
        let (status, error) =
            request(&app, "POST", path, json!({"decision_id":new_uuid()}), true).await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "WATCH_BUDGET_DECISION_CHANGED");
        ok(
            &app,
            "POST",
            path,
            json!({"decision_id":card["decision_id"]}),
        )
        .await;
        assert!(app.store.watch_budget_card().unwrap().is_none());
        let (status, error) = request(
            &app,
            "POST",
            path,
            json!({"decision_id":card["decision_id"]}),
            true,
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"]["code"], "WATCH_BUDGET_DECISION_CHANGED");
        assert_eq!(app.store.list_watches(false).unwrap().len(), 11);
        assert!(app.store.list_watches(true).unwrap().is_empty());
    }
}
