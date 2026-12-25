//! #89: promote a project-conversation message to a work item.
//!
//! `POST /api/projects/{project}/messages/{message}/promote` (operator). `{message}` is the `id` of
//! the message event in the session events API. The body takes the same fields as `POST /api/tasks`;
//! `brief` defaults to the message text. The task runs in the message's project. Promoting a message
//! again returns the task it already made (`created: false`). Only the project conversation can be
//! promoted from: the assistant's, or a freeform session of the project; a message of an agent
//! working a mission (or any wired agent session) is refused (409).

use super::*;

pub(super) async fn promote_message(State(app): State<Shared>, h: HeaderMap, Path((project_id, message_id)): Path<(i64, i64)>,
    Json(b): Json<Value>) -> ApiResult {
    operator(&app, &h)?;
    let a = app.clone();
    blocking(move || {
        let message = a.store.conversation_message(project_id, message_id)?;
        let existing = Store::task_from_message_in(&a.store.db(), &message.session_id, message_id)?;
        let (id, created) = match existing {
            Some(id) => (id, false),
            None => {
                let mut body = b.as_object().cloned().ok_or_else(|| bad("The request body must be a JSON object"))?;
                if str_arg(&b, "brief").is_none() {
                    body.insert("brief".into(), json!(message.text));
                }
                // A promoted message is a draft: a planned item (auto:false) that waits for an explicit Start.
                // The brief is the person's wording, not a request the system may dispatch on its own.
                if body.get("auto").is_none() {
                    body.insert("auto".into(), json!(false));
                }
                body.remove("project");
                body.insert("workspace".into(), json!(message.project));
                let (task, watch) = new_task_from_body(&a, &Value::Object(body))?;
                let made = a.store.tx(|c| {
                    if let Some(id) = Store::task_from_message_in(c, &message.session_id, message_id)? {
                        return Ok((id, false));
                    }
                    let id = Store::create_tasks_in(c, &[task])?[0];
                    Store::set_task_source_in(c, id, &message.session_id, message_id, &message.text)?;
                    if watch { Store::create_watch_in(c, id, None, now_ms())?; }
                    Ok((id, true))
                });
                // Another process promoting the same message at once trips the unique index: that
                // is the idempotent answer, not an error.
                let made = match made {
                    Err(e) => match Store::task_from_message_in(&a.store.db(), &message.session_id, message_id)? {
                        Some(id) => (id, false),
                        None => return Err(e),
                    },
                    Ok(made) => made,
                };
                a.store.notify();
                made
            }
        };
        Ok(Json(json!({"task": a.store.task_json(&a.store.task(id)?)?, "created": created,
            "source": {"session_id": message.session_id, "message_id": message_id}})))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::{App, Tokens}, runner::Runner, store::NewSession};
    use tower::ServiceExt;

    fn fixture() -> (Shared, tempfile::TempDir) {
        let (store, dir) = crate::store::test_store();
        store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let tokens = Arc::new(Tokens::default());
        let runner = Runner::new(store.clone(), tokens.clone(), 1);
        (Arc::new(App { store, runner, tokens, port: 1, operator_token: "x".into(), stream_tickets: Default::default(),
            closing: tokio::sync::watch::channel(false).1 }), dir)
    }

    async fn request(app: &Shared, method: &str, path: &str, body: Value, auth: bool) -> (u16, Value) {
        let mut req = axum::http::Request::builder().method(method).uri(path)
            .header("host", "127.0.0.1:1").header("content-type", "application/json");
        if auth {
            req = req.header("authorization", "Bearer x");
        }
        let response = router(app.clone()).oneshot(req.body(axum::body::Body::from(body.to_string())).unwrap()).await.unwrap();
        let status = response.status().as_u16();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))))
    }

    async fn project(app: &Shared, dir: &std::path::Path, name: &str) -> (i64, String) {
        let path = dir.join(name);
        std::fs::create_dir_all(&path).unwrap();
        let (status, v) = request(app, "POST", "/api/projects", json!({"path": path}), true).await;
        assert_eq!(status, 200, "{v}");
        (v["project"]["id"].as_i64().unwrap(), path.to_string_lossy().into_owned())
    }

    /// A conversation in the project with one operator message and one streamed agent reply.
    fn conversation(app: &Shared, path: &str) -> (String, i64, i64) {
        let s = app.store.create_session(NewSession {
            name: "Talk".into(), workspace: path.into(), origin: "launched", tool: "copilot".into(),
            permissions: "guarded".into(), ..Default::default()
        }).unwrap();
        let said = app.store.add_event(Some(&s.id), None,
            json!({"type":"CUSTOM","name":"krino.operator_message","value":{"text":"Add dark mode\nfor the settings page"}})).unwrap();
        let reply = app.store.add_event(Some(&s.id), None, json!({"type":"TEXT_MESSAGE_START","messageId":"m1","role":"assistant"})).unwrap();
        for part in ["Try a ", "CSS variable."] {
            app.store.add_event(Some(&s.id), None, json!({"type":"TEXT_MESSAGE_CONTENT","messageId":"m1","delta":part})).unwrap();
        }
        app.store.add_event(Some(&s.id), None, json!({"type":"TEXT_MESSAGE_END","messageId":"m1"})).unwrap();
        (s.id, said["id"].as_i64().unwrap(), reply["id"].as_i64().unwrap())
    }

    fn url(project: i64, message: i64) -> String {
        format!("/api/projects/{project}/messages/{message}/promote")
    }

    #[tokio::test]
    async fn promote_creates_a_task_with_provenance_and_is_idempotent() {
        let (app, dir) = fixture();
        let (pid, path) = project(&app, dir.path(), "p1").await;
        let (session, said, reply) = conversation(&app, &path);

        let (status, first) = request(&app, "POST", &url(pid, said), json!({}), true).await;
        assert_eq!(status, 200, "{first}");
        assert_eq!(first["created"], true);
        let task = &first["task"];
        assert_eq!(task["source_session_id"], session.as_str());
        assert_eq!(task["source_message_id"], said);
        assert_eq!(task["title"], "Add dark mode");
        assert_eq!(task["brief"], "Add dark mode\nfor the settings page");
        assert_eq!(task["workspace"], path.as_str());
        assert_eq!(task["origin"], "operator");
        assert_eq!(task["source_message_text"], "Add dark mode\nfor the settings page");
        // B1: promoting never dispatches. The item is planned: open, unowned, waiting for an explicit Start.
        assert_eq!(task["auto"], false);
        assert_eq!(task["status"], "open");
        assert!(task["owner_session"].is_null(), "{task}");
        assert!(!app.store.tasks().unwrap()[0].auto);

        let (status, again) = request(&app, "POST", &url(pid, said), json!({"title": "Different"}), true).await;
        assert_eq!(status, 200, "{again}");
        assert_eq!(again["created"], false);
        assert_eq!(again["task"]["id"], task["id"]);
        assert_eq!(again["task"]["title"], "Add dark mode");
        assert_eq!(app.store.tasks().unwrap().len(), 1, "nothing is duplicated");

        // The task reads back with its provenance, and the message is untouched.
        let (_, got) = request(&app, "GET", &format!("/api/tasks/{}", task["id"]), json!({}), true).await;
        assert_eq!(got["task"]["source_message_id"], said);
        let events = app.store.session_events(&session, 0, 100).unwrap();
        assert!(events.iter().any(|e| e["id"] == said), "the message stays in the conversation");

        // An agent message promotes from its streamed text; the body can override fields.
        let (status, v) = request(&app, "POST", &url(pid, reply), json!({"title": "CSS vars", "priority": "p1"}), true).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["task"]["brief"], "Try a CSS variable.");
        assert_eq!(v["task"]["title"], "CSS vars");
        assert_eq!(v["task"]["priority"], "p1");
        assert_ne!(v["task"]["id"], task["id"]);
    }

    #[tokio::test]
    async fn one_message_cannot_make_two_tasks_even_by_direct_write() {
        let (app, dir) = fixture();
        let (pid, path) = project(&app, dir.path(), "p1").await;
        let (session, said, _) = conversation(&app, &path);
        let (_, first) = request(&app, "POST", &url(pid, said), json!({}), true).await;
        let (_, plain) = request(&app, "POST", "/api/tasks", json!({"title": "Other", "workspace": path}), true).await;
        let other = plain["task"]["id"].as_i64().unwrap();
        assert_ne!(first["task"]["id"].as_i64().unwrap(), other);
        let err = app.store.db().execute("UPDATE tasks SET source_session_id=?1,source_message_id=?2 WHERE id=?3",
            rusqlite::params![session, said, other]);
        assert!(err.is_err(), "the partial unique index refuses a second task for the message");
    }

    #[tokio::test]
    async fn promote_rejects_unknown_foreign_and_unauthenticated_requests() {
        let (app, dir) = fixture();
        let (pid, path) = project(&app, dir.path(), "p1").await;
        let (other, _) = project(&app, dir.path(), "p2").await;
        let (_, said, _) = conversation(&app, &path);

        let (status, v) = request(&app, "POST", &url(pid, 999_999), json!({}), true).await;
        assert_eq!(status, 404, "{v}");
        let (status, v) = request(&app, "POST", &url(other, said), json!({}), true).await;
        assert_eq!(status, 404, "a message of another project is not found: {v}");
        let (status, v) = request(&app, "POST", &url(999_999, said), json!({}), true).await;
        assert_eq!(status, 404, "{v}");
        // An event that is not a message cannot be promoted.
        let note = app.store.add_event(None, None, json!({"type":"CUSTOM","name":"krino.mail","value":{}})).unwrap();
        let (status, _) = request(&app, "POST", &url(pid, note["id"].as_i64().unwrap()), json!({}), true).await;
        assert_eq!(status, 404);
        let (status, v) = request(&app, "POST", &url(pid, said), json!({}), false).await;
        assert_eq!(status, 401, "{v}");
        assert!(app.store.tasks().unwrap().is_empty(), "failed promotions create nothing");
    }

    #[tokio::test]
    async fn only_project_conversations_can_be_promoted_from() {
        let (app, dir) = fixture();
        let (pid, path) = project(&app, dir.path(), "p1").await;
        let (other, _) = project(&app, dir.path(), "p2").await;
        // A mission's owner session, a child worker and a scheduled worker are work, not conversation.
        let (_, said, _) = conversation(&app, &path);
        let owner = conversation(&app, &path);
        let mission = app.store.create_tasks(vec![NewTask { workspace: path.clone(), title: "M".into(), priority: "p2".into(),
            created_by: "operator".into(), ..Default::default() }]).unwrap().remove(0);
        app.store.db().execute("UPDATE sessions SET task_id=?1 WHERE id=?2", rusqlite::params![mission.id, owner.0]).unwrap();
        let child = conversation(&app, &path);
        app.store.db().execute("UPDATE sessions SET parent_id=?1 WHERE id=?2", rusqlite::params![owner.0, child.0]).unwrap();
        let owned = conversation(&app, &path);
        app.store.db().execute("UPDATE tasks SET owner_session=?1 WHERE id=?2", rusqlite::params![owned.0, mission.id]).unwrap();
        // A former worker: released (owner and task link cleared) but it has attempts on record.
        let released = conversation(&app, &path);
        let run = app.store.start_run(&released.0, "start", "work", "guarded", "", None).unwrap();
        app.store.db().execute("INSERT INTO task_attempts(task_id,attempt_no,run_id,started_at,status) VALUES(?1,1,?2,1,'failed')",
            rusqlite::params![mission.id, run]).unwrap();
        // A claimed-then-released worker whose run left no attempt.
        let claimed = conversation(&app, &path);
        app.store.add_event(Some(&claimed.0), None, json!({"type":"CUSTOM","name":"krino.task","value":{"action":"claimed","task":"T-1"}})).unwrap();
        // A wired (externally attached) agent.
        let wired = conversation(&app, &path);
        app.store.db().execute("UPDATE sessions SET origin='wired' WHERE id=?1", [&wired.0]).unwrap();
        for (what, message) in [("task session", owner.1), ("child", child.1), ("owner", owned.1), ("released worker", released.1),
            ("claimed worker", claimed.1), ("wired", wired.1)] {
            let (status, v) = request(&app, "POST", &url(pid, message), json!({}), true).await;
            assert_eq!(status, 409, "{what}: {v}");
            assert_eq!(v["error"]["code"], "NOT_A_CONVERSATION");
        }
        let (status, v) = request(&app, "POST", &url(pid, said), json!({}), true).await;
        assert_eq!(status, 200, "a freeform session of the project still promotes: {v}");

        // The assistant's conversation spans projects: the request's project is where the work goes.
        let assistant = app.runner.assistant_conversation().unwrap();
        let heard = app.store.add_event(Some(&assistant.id), None,
            json!({"type":"CUSTOM","name":"krino.operator_message","value":{"text":"Plan the launch"}})).unwrap()["id"].as_i64().unwrap();
        let (status, v) = request(&app, "POST", &url(other, heard), json!({}), true).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["task"]["title"], "Plan the launch");
        assert_eq!(v["task"]["source_session_id"], assistant.id.as_str());
        let (status, _) = request(&app, "POST", &url(999_999, heard), json!({}), true).await;
        assert_eq!(status, 404);
    }

    #[tokio::test]
    async fn plain_task_creation_is_unchanged() {
        let (app, dir) = fixture();
        let (_, path) = project(&app, dir.path(), "p1").await;
        let (status, v) = request(&app, "POST", "/api/tasks", json!({"title": "Plain", "workspace": path}), true).await;
        assert_eq!(status, 200, "{v}");
        assert_eq!(v["task"]["title"], "Plain");
        assert!(v["task"]["source_session_id"].is_null() && v["task"]["source_message_id"].is_null());
        let (status, _) = request(&app, "POST", "/api/tasks", json!({}), true).await;
        assert_eq!(status, 400);
    }

    #[test]
    fn migration_adds_provenance_to_an_old_database() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let store = Store::open(&state).unwrap();
        let project = dir.path().join("p");
        std::fs::create_dir_all(&project).unwrap();
        let t = store.create_tasks(vec![NewTask {
            workspace: project.to_string_lossy().into(), title: "Old".into(), priority: "p2".into(), created_by: "operator".into(),
            ..Default::default()
        }]).unwrap().remove(0);
        // Make it an old database: no provenance columns or index.
        store.db().execute_batch("DROP INDEX tasks_source_message; ALTER TABLE tasks DROP COLUMN source_session_id;
            ALTER TABLE tasks DROP COLUMN source_message_id; ALTER TABLE tasks DROP COLUMN source_message_text;").unwrap();
        drop(store);
        let store = Store::open(&state).unwrap();
        let again = store.task(t.id).unwrap();
        assert_eq!(again.title, "Old");
        assert!(again.source_session_id.is_none() && again.source_message_id.is_none());
        let json = store.task_json(&again).unwrap();
        assert!(json["source_message_id"].is_null());
        Store::set_task_source_in(&store.db(), t.id, "s", 7, "hello").unwrap();
        assert_eq!(Store::task_from_message_in(&store.db(), "s", 7).unwrap(), Some(t.id));
        assert_eq!(store.task(t.id).unwrap().source_message_text.as_deref(), Some("hello"));
        drop(store);
        Store::open(&state).expect("migrating twice is harmless");
    }
}
