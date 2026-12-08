//! Operator controls share the Store's revision transactions and the runner's reservations.
use super::*;
use crate::clock::local::OsLocalZone;

pub(super) fn routes() -> Router<Shared> {
    Router::new()
        .route("/api/routines", get(list).post(create))
        .route(
            "/api/routines/{id}",
            get(detail).post(update).delete(archive),
        )
        .route("/api/routines/{id}/action", post(action))
        .route("/api/agents/{id}/queues", get(queues))
        .route(
            "/api/agents/{id}/queues/{project_id}/action",
            post(queue_action),
        )
}

pub(super) fn body(bytes: &[u8], allowed: &[&str]) -> Result<Value> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| bad(format!("Invalid JSON: {e}")))?;
    let fields = value
        .as_object()
        .ok_or_else(|| bad("Expected a JSON object"))?;
    if let Some(key) = fields.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(format!("Unexpected field {key}")));
    }
    Ok(value)
}

pub(super) fn revision(value: &Value) -> Result<i64> {
    value["revision"]
        .as_i64()
        .filter(|n| *n >= 0)
        .ok_or_else(|| bad("revision must be a nonnegative integer"))
}

/// Overlay every managed session pointer as well as its embedded session snapshot.
pub(super) fn with_sessions(app: &Shared, value: &mut Value) {
    match value {
        Value::Array(values) => {
            for value in values {
                with_sessions(app, value);
            }
        }
        Value::Object(object) => {
            let session_id = object
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned);
            if let Some(id) = &session_id {
                if let Some(session) = object.get_mut("session").filter(|s| s.is_object()) {
                    with_quarantine(app, id, session);
                }
            }
            for (key, value) in object.iter_mut() {
                if key != "session" {
                    with_sessions(app, value);
                }
            }
            if let Some(id) = session_id {
                with_quarantine(app, &id, value);
            }
        }
        _ => {}
    }
}

async fn list(
    State(app): State<Shared>,
    h: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    operator(&app, &h)?;
    let project = q
        .get("project_id")
        .map(|s| {
            s.parse::<i64>()
                .map_err(|_| bad("project_id must be an integer"))
        })
        .transpose()?;
    let archived = q.get("archived").is_some_and(|s| s == "true" || s == "1");
    blocking(move || {
        let mut value = json!({"routines": app.store.routines_json(project, None, archived)?});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn create(State(app): State<Shared>, h: HeaderMap, bytes: Bytes) -> ApiResult {
    operator(&app, &h)?;
    let input: Value =
        serde_json::from_slice(&bytes).map_err(|e| bad(format!("Invalid JSON: {e}")))?;
    blocking(move || {
        let row = app.store.create_routine(&input, now_ms(), &OsLocalZone)?;
        let mut value = json!({"routine":app.store.routine_json(&row)?});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn detail(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let row = app.store.routine(&id)?;
        let routine = app.store.routine_json(&row)?;
        let runs = app
            .store
            .routine_runs(&id, 100)?
            .iter()
            .map(RoutineRunRow::to_json)
            .collect::<Vec<_>>();
        let mut value =
            json!({"current_mission":routine["current_mission"],"routine":routine,"runs":runs});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn update(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let mut input: Value =
        serde_json::from_slice(&bytes).map_err(|e| bad(format!("Invalid JSON: {e}")))?;
    let revision = revision(&input)?;
    input
        .as_object_mut()
        .ok_or_else(|| bad("Expected a JSON object"))?
        .remove("revision");
    blocking(move || {
        let row = app
            .store
            .patch_routine(&id, revision, &input, now_ms(), &OsLocalZone)?;
        let mut value = json!({"routine":app.store.routine_json(&row)?});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn action(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["revision", "action", "request_id"])?;
    let revision = revision(&input)?;
    let action = req_str(&input, "action")?.to_owned();
    if action != "run_now" && input.get("request_id").is_some() {
        return Err(bad("request_id is only valid for run_now"));
    }
    blocking(move || {
        let run = match action.as_str() {
            // The Store looks up the original receipt before revision/archive validation.
            "run_now" => {
                let request = input["request_id"]
                    .as_str()
                    .ok_or_else(|| bad("request_id is required"))?;
                Some(
                    app.store
                        .run_routine_now(&id, revision, request, now_ms())?,
                )
            }
            "pause" | "resume" => {
                app.store.control_routine(
                    &id,
                    revision,
                    if action == "pause" {
                        RoutineControl::Pause
                    } else {
                        RoutineControl::Resume
                    },
                    now_ms(),
                    &OsLocalZone,
                )?;
                None
            }
            "fresh_next" => {
                app.runner.fresh_routine(&id, revision)?;
                None
            }
            _ => return Err(bad("action must be pause, resume, run_now or fresh_next")),
        };
        let mut value = json!({"routine":app.store.routine_json(&app.store.routine(&id)?)?});
        if let Some(run) = run {
            value["run"] = run.to_json();
        }
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn archive(
    State(app): State<Shared>,
    h: HeaderMap,
    Path(id): Path<String>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["revision"])?;
    let revision = revision(&input)?;
    blocking(move || {
        let row = app.store.archive_routine(&id, revision, now_ms())?;
        let mut value = json!({"archived":true,"routine":app.store.routine_json(&row)?});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn queues(State(app): State<Shared>, h: HeaderMap, Path(id): Path<String>) -> ApiResult {
    operator(&app, &h)?;
    blocking(move || {
        let mut value = json!({"agent_queues":app.store.agent_queues_view(&id)?});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}

async fn queue_action(
    State(app): State<Shared>,
    h: HeaderMap,
    Path((id, project)): Path<(String, i64)>,
    bytes: Bytes,
) -> ApiResult {
    operator(&app, &h)?;
    let input = body(&bytes, &["revision", "action"])?;
    let revision = revision(&input)?;
    let action = req_str(&input, "action")?.to_owned();
    blocking(move || {
        let lane = app.runner.queue_action(&id, project, revision, &action)?;
        let mut value = json!({"lane":app.store.lane_json(&lane)?});
        with_sessions(&app, &mut value);
        Ok(Json(value))
    })
    .await
}
