//! Exercise the actual child process, loopback listener, outbound poll,
//! worker authorization and store mutations. No provider or desk HTTP.
use super::*;
use crate::relay::{client, protocol::WorkerGrant, server};
use std::os::unix::fs::PermissionsExt;

struct Relay {
    store: Db,
    state: Arc<server::RelayState>,
    endpoint: client::RelayEndpoint,
    root: tempfile::TempDir,
    _runtime: tokio::runtime::Runtime,
}

impl Relay {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(root.path()).unwrap();
        let (key, _) = crate::auth::generate_relay_key(&store, "desk").unwrap();
        let state = server::RelayState::new(
            store.clone(),
            root.path().into(),
            server::relay_id(&store).unwrap(),
        );
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let socket = runtime
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let url = format!("http://{}", socket.local_addr().unwrap());
        runtime.spawn(server::serve_relay_on(socket, state.clone()));
        Self {
            state,
            store,
            endpoint: client::RelayEndpoint::from_parts(&url, &key).unwrap(),
            root,
            _runtime: runtime,
        }
    }

    fn worker(&self, runner: &Runner, script: &str) -> RuntimeRow {
        let cli = self.root.path().join("worker.py");
        std::fs::write(&cli, format!("{CLIENT}\n{script}")).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o700)).unwrap();
        runner.store.create_runtime(&json!({"name":"Relay MCP", "driver":"relay", "config":{
            "url": self.endpoint.url,
            "secret": self.endpoint.auth_header.as_deref().unwrap().strip_prefix("Bearer ").unwrap(),
            "cli": cli, "worker_tools":true, "default_workdir":self.root.path(),
        }}), "operator").unwrap()
    }
}

const CLIENT: &str = r#"#!/usr/bin/env python3
import json, os, sys, urllib.request, urllib.error
url = os.environ["KRINO_MCP_URL"]
token = os.environ["KRINO_MCP_TOKEN"]
assert url.startswith("http://127.0.0.1:") and token.startswith("krino_worker_")
config = json.loads(os.environ["OPENCODE_CONFIG_CONTENT"])["mcp"]["krino"]
assert config["url"] == url and config["headers"]["Authorization"] == "Bearer " + token
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def rpc(method, params={}, bearer=token):
    body = json.dumps(dict(jsonrpc="2.0", id=123, method=method, params=params)).encode()
    req = urllib.request.Request(url, data=body, headers={"Content-Type":"application/json","Authorization":"Bearer "+bearer})
    with client.open(req, timeout=8) as resp:
        data = json.load(resp)
        assert data["id"] == 123
        return data["result"]
def tool(name, fail=False, **args):
    out = rpc("tools/call", dict(name=name, arguments=args))
    assert out["isError"] == fail, (name, out)
    return out["content"][0]["text"]
"#;

fn launch(r: &Arc<Runner>, rt: &RuntimeRow, dir: &std::path::Path) -> (String, i64) {
    let workspace = dir.to_string_lossy().to_string();
    let task = r
        .store
        .create_tasks(vec![NewTask {
            workspace: workspace.clone(),
            title: "Relay worker".into(),
            priority: "p2".into(),
            tool: Some(rt.id.clone()),
            agent_id: Some("writer".into()),
            requires_worker_tools: true,
            created_by: "operator".into(),
            ..Default::default()
        }])
        .unwrap()
        .remove(0);
    let s = r
        .store
        .create_session(NewSession {
            name: "remote".into(),
            workspace,
            origin: "launched",
            tool: rt.id.clone(),
            permissions: if rt.config["adapter"] == "opencode" {
                "read-only"
            } else {
                "guarded"
            }
            .into(),
            model: Some("local/probe".into()),
            task_id: Some(task.id),
            agent_id: Some("writer".into()),
            ..Default::default()
        })
        .unwrap();
    r.store.take_pending(&s.id).unwrap();
    r.launch(&s.id, "start", "Work together", false, None)
        .unwrap();
    (s.id, task.id)
}

#[test]
fn scoped_calls_from_relay_child_reach_native_worker_and_deny_other_projects() {
    let relay = Relay::new();
    let (r, dir) = queue_fixture();
    let app = test_app(&r);
    r.bind_app(&app);
    let private = dir.path().join("secret-project");
    std::fs::create_dir(&private).unwrap();
    let other = r
        .store
        .create_tasks(vec![NewTask {
            workspace: private.to_string_lossy().into(),
            title: "private-title".into(),
            priority: "p2".into(),
            created_by: "operator".into(),
            ..Default::default()
        }])
        .unwrap()
        .remove(0);
    let other_session = r
        .store
        .create_session(NewSession {
            name: "private-session".into(),
            workspace: other.workspace.clone(),
            origin: "launched",
            tool: "copilot".into(),
            permissions: "guarded".into(),
            agent_id: Some("writer".into()),
            ..Default::default()
        })
        .unwrap();
    let script = r#"
try:
    rpc("ping", bearer="krino_mcp_foreign")
    raise AssertionError("invalid token accepted")
except urllib.error.HTTPError as e:
    assert e.code == 401
assert rpc("initialize")["serverInfo"]["name"] == "krino"
tools = {t["name"] for t in rpc("tools/list")["tools"]}
assert {"state","update","delegate","message","messages","report","publish_questions"} <= tools
assert not tools & {"api","start_session","create_session","list_sessions","get_session_output"}
raw = tool("state")
assert "private-title" not in raw and "private-session" not in raw and "secret-project" not in raw
assert json.loads(raw)["mission"]["title"] == "Relay worker"
tool("api", True, method="GET", path="/api/desk")
tool("start_session", True, workspace="/")
# Negative control: a worker-controlled tool name carrying markers
# must not be copied into the audit receipt.
tool("private-title/secret-project", True)
tool("state", True, session="wrong")
tool("state", True, mission=OTHER_TASK)
tool("message", True, to=OTHER_SESSION, subject="private", body="wrong")
tool("message", True, to="T-"+str(OTHER_TASK), subject="private", body="wrong")
tool("delegate", True, missions=[dict(title="escape", workspace="/")])
tool("delegate", True, missions=[dict(title="escape", depends_on=[OTHER_TASK])])
tool("delegate", True, missions=[dict(title="escape", permissions="autopilot")])
tool("update", note="Ready for review")
created = json.loads(tool("delegate", missions=[dict(title="Review", agent="coder", auto=False)]))["created"]
assert len(created) == 1
tool("message", to=created[0]["code"], subject="For review", body="Evidence attached")
assert "TASK_WAITING" in tool("report", True, result="Premature worker report")
print("Waiting for the child")
"#.replace("OTHER_TASK", &other.id.to_string()).replace("OTHER_SESSION", &json!(other_session.id).to_string());
    let rt = relay.worker(&r, &script);
    assert_eq!(rt.to_public_json()["capabilities"]["worker_tools"], true);
    let (sid, task) = launch(&r, &rt, dir.path());
    wait_native_exit(&r, &sid);
    let runs = r.store.runs(&sid).unwrap();
    let relay_id = r.store.session(&sid).unwrap().external_session_id.unwrap();
    let status = client::fetch_run_status(&relay.endpoint, &relay_id).unwrap();
    assert_eq!(runs[0].exit_code, Some(0), "{status}");
    let parent = r.store.task(task).unwrap();
    assert!(parent.result.is_none());
    assert_eq!(parent.note.as_deref(), Some("Ready for review"));
    let children = r.store.subtasks(task).unwrap();
    assert_eq!(children.len(), 1);
    assert!(children[0].requires_worker_tools);
    assert_eq!(
        r.store.mission_mail(children[0].id, 20).unwrap()[0]["body"],
        "Evidence attached"
    );
    assert!(r.store.mission_mail(other.id, 20).unwrap().is_empty());
    let denied = r.store.send_mail(
        Some(other.workspace_id), Some(&other_session.id), Some(&sid),
        "Incoming from another project", "Not for this worker",
    ).unwrap_err();
    assert_eq!(denied.code, "NOT_ALLOWED");
    // A previously stored message must not leak through the other direction.
    r.store.db().execute(
        "INSERT INTO mail(workspace_id,from_session,to_session,subject,body,created_at)
         VALUES(?1,?2,?3,'Private mail','foreign-body',0)",
        rusqlite::params![other.workspace_id, other_session.id, sid],
    ).unwrap();
    let inbox = r.store.unread_mail(&r.store.session(&sid).unwrap(), false).unwrap();
    assert!(!json!(inbox).to_string().contains("foreign-body"));
    // Denied out-of-scope calls leave audit receipts (#16) that name
    // the tool but never the other project's data.
    let denied: Vec<String> = {
        let db = r.store.db();
        let mut st = db.prepare(
            "SELECT detail FROM audit WHERE action='worker.denied' AND actor=?1 ORDER BY id",
        ).unwrap();
        st.query_map([&sid], |row| row.get(0)).unwrap()
            .collect::<std::result::Result<_, _>>().unwrap()
    };
    assert!(denied.len() >= 5, "expected receipts for denied calls: {denied:?}");
    assert!(denied.iter().any(|d| d.contains("(api)")), "{denied:?}");
    assert!(denied.iter().any(|d| d.contains("(unknown)")),
        "marker-carrying tool name must be logged as unknown: {denied:?}");
    assert!(!denied.join(" ").contains("private-title")
        && !denied.join(" ").contains("secret-project"), "{denied:?}");
    assert!(r.store.verify_audit().unwrap().is_ok());
    assert!(
        crate::mcp::handle_relay_worker(
            &app,
            &sid,
            runs[0].id,
            parent.workspace_id,
            json!({"jsonrpc":"2.0","id":1,"method":"ping"})
        )
        .is_err(),
        "a completed run must lose authorization"
    );
}

#[test]
fn asking_from_relay_does_not_auto_complete_the_mission() {
    let relay = Relay::new();
    let (r, dir) = queue_fixture();
    let app = test_app(&r);
    r.bind_app(&app);
    let rt = relay.worker(
        &r,
        r#"
tool("publish_questions", title="Choose", questions=[dict(id="q", headline="Which branch?")])
print("Waiting for a decision")
"#,
    );
    let (sid, tid) = launch(&r, &rt, dir.path());
    wait_native_exit(&r, &sid);
    assert_eq!(r.store.runs(&sid).unwrap()[0].exit_code, Some(0));
    assert!(r.store.session_waiting_set(&sid).unwrap().is_some());
    assert_ne!(r.store.task(tid).unwrap().status, "done");
}

#[test]
fn worker_lease_checks_identity_expiry_and_pairing_ownership() {
    let relay = Relay::new();
    let mut grant = WorkerGrant::new("s", 7, 1);
    let mut req = RelayRunRequest {
        run_id: 7,
        session_id: "s".into(),
        cwd: relay.root.path().to_string_lossy().into(),
        argv: vec!["/bin/cat".into()],
        env: vec![],
        profile_files: vec![],
        prompt: "wait".into(),
        model: None,
        flags: vec![],
        allowed_dirs: vec![],
        lease: None,
        worker: None,
    };
    for invalid in [
        WorkerGrant {
            expires_at: now_ms() - 1,
            ..grant.clone()
        },
        WorkerGrant {
            session_id: "other".into(),
            ..grant.clone()
        },
        WorkerGrant {
            run_id: 8,
            ..grant.clone()
        },
        WorkerGrant {
            project_id: 0,
            ..grant.clone()
        },
    ] {
        req.worker = Some(invalid);
        assert!(client::dispatch_run(&relay.endpoint, &req).is_err());
    }
    grant.expires_at = now_ms() + 1500;
    req.worker = Some(grant);
    let run = client::dispatch_run(&relay.endpoint, &req).unwrap();
    let (key, _) = crate::auth::generate_relay_key(&relay.store, "another-desk").unwrap();
    let other = client::RelayEndpoint::from_parts(&relay.endpoint.url, &key).unwrap();
    assert!(client::fetch_run_status(&other, &run.relay_run_id).is_err());
    assert!(client::abort_run(&other, &run.relay_run_id).is_err());
    let deadline = std::time::Instant::now() + Duration::from_secs(7);
    loop {
        if client::fetch_run_status(&relay.endpoint, &run.relay_run_id).unwrap()["status"]
            == "aborted"
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expired worker was not terminated"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    req.worker = Some(WorkerGrant::new("s", 7, 1));
    let run = client::dispatch_run(&relay.endpoint, &req).unwrap();
    crate::auth::revoke_relay_key(&relay.store, "desk").unwrap();
    assert!(client::fetch_run_status(&relay.endpoint, &run.relay_run_id).is_err());
    let state = relay.state.runs.lock().unwrap()[&run.relay_run_id].clone();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while state.inner.lock().unwrap().status == "running" {
        assert!(
            std::time::Instant::now() < deadline,
            "revoked child did not stop"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(state.inner.lock().unwrap().status, "aborted");
    assert_eq!(client::probe_relay(&other).unwrap()["worker_tools"], true);
}

#[test]
fn dispatch_only_runtimes_refuse_collaboration_before_launch() {
    let (r, dir) = queue_fixture();
    for (driver, cfg) in [
        ("opencode-server", json!({"url":"http://127.0.0.1:9999"})),
        (
            "relay",
            json!({"url":"http://127.0.0.1:9999","secret":"krino_relay_dispatch","cli":"/bin/true"}),
        ),
    ] {
        let rt = r
            .store
            .create_runtime(
                &json!({"name": driver, "driver": driver, "config": cfg}),
                "operator",
            )
            .unwrap();
        assert_eq!(rt.capabilities()["dispatch_only"], true);
        let mut task = NewTask {
            workspace: dir.path().to_string_lossy().into(),
            title: "ordinary".into(),
            priority: "p2".into(),
            created_by: "operator".into(),
            tool: Some(rt.id.clone()),
            ..Default::default()
        };
        let normal = r.store.create_tasks(vec![task.clone()]).unwrap().remove(0);
        task.requires_worker_tools = true;
        assert_eq!(
            r.store.create_tasks(vec![task]).unwrap_err().code,
            "WORKER_TOOLS_REQUIRED"
        );
        assert_eq!(
            r.store
                .edit_task(
                    normal.id,
                    &json!({"requires_worker_tools":true}),
                    "operator"
                )
                .unwrap_err()
                .code,
            "WORKER_TOOLS_REQUIRED"
        );
        assert!(!r.store.task_has_run(normal.id).unwrap());
    }
}

#[test]
fn standalone_opencode_receives_scoped_config_and_reports_once() {
    let relay = Relay::new();
    let (r, dir) = queue_fixture();
    let app = test_app(&r);
    r.bind_app(&app);
    let rt = relay.worker(
        &r,
        r#"
assert sys.argv[1:] == ["run","--standalone","--model","local/probe"]
assert "krino_state" in sys.stdin.read()
config = json.loads(os.environ["OPENCODE_CONFIG_CONTENT"])
assert config["enabled_providers"] == ["local"]
assert config["permission"]["krino_*"] == "allow"
for tool_name in ["*", "bash", "edit", "external_directory"]:
    assert config["permission"][tool_name] == "deny"
assert not any(k in os.environ for k in ["OPENAI_API_KEY","GH_TOKEN","KRINO_RELAY_KEY"])
assert json.loads(tool("state"))["you"]["permissions"] == "read-only"
tool("report", result="Explicit worker report")
print("A different final line")
print(token)
print(token, file=sys.stderr)
"#,
    );
    let mut config = rt.config.clone();
    config["adapter"] = json!("opencode");
    let rt = r
        .store
        .update_runtime(&rt.id, &json!({"config":config}), "operator")
        .unwrap();
    let (sid, tid) = launch(&r, &rt, dir.path());
    wait_native_exit(&r, &sid);
    let relay_id = r.store.session(&sid).unwrap().external_session_id.unwrap();
    let status = client::fetch_run_status(&relay.endpoint, &relay_id).unwrap();
    assert_eq!(status["exit_code"], 0, "{status}");
    assert!(!status.to_string().contains("krino_worker_"));
    assert_eq!(
        r.store.task(tid).unwrap().result.as_deref(),
        Some("Explicit worker report")
    );
}
