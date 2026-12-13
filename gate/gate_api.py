#!/usr/bin/env python3
"""Krino final gate — heavy checkpoint (API smoke + battle + stress).

This is the HEAVY test, run ONCE per checkpoint, not the inner loop (see
gate/TESTS.md "Loop order"). The fast deterministic inner loop is
gate/run_deterministic.sh (cargo unit/integration tests, mocked CLI).
This script runs after the inner loop is green, records failures as it
goes, and its failures are re-addressed with localized deterministic tests
before the next heavy run.

Usage (normally via gate/run_gate.sh --heavy):
  python3 gate/gate_api.py --base http://127.0.0.1:7891 --relay-base http://127.0.0.1:7892 \
    --token-file gate/.state/main/operator.token --relay-key-file gate/.state/relay-key.txt \
    --ws-main gate/.state/ws-main --ws-relay gate/.state/ws-relay \
    --relay-state gate/.state/relay --mode-file gate/.state/gate-cli-mode \
    --krino-bin target/debug/krino --gate-root gate/.state \
    --phase all --out gate/gate_results.json

No real LLM calls: local missions use examples/fake_agent (registered as the
Copilot/Agency CLI); relay missions use gate/gate_cli.sh. All state is
disposable under gate/.state/.

Each check records: {"id", "phase", "status": "pass"|"fail"|"skip",
"expected": "pass"|"fail-fix-pending"|"fail-new"|"skip", "detail"}.
"fail-fix-pending" means the check ran, the criterion did not hold, and the
gap is a known open item from krino-gaps-reconsolidated.md — the gate records
it; the same check must flip to pass after the fix lands, with no change here.
A check is never marked pass unless it actually ran and its criterion held.
"""
import argparse, json, os, re, socket, ssl, subprocess, sys, time, urllib.request, urllib.error
from urllib.parse import urlparse

def parse_args():
    p = argparse.ArgumentParser()
    p.add_argument("--base", default="http://127.0.0.1:7891")
    p.add_argument("--relay-base", default="http://127.0.0.1:7892")
    p.add_argument("--token-file", required=True)
    p.add_argument("--relay-key-file", required=True)
    p.add_argument("--ws-main", required=True)
    p.add_argument("--ws-relay", required=True)
    p.add_argument("--relay-state", required=True)
    p.add_argument("--mode-file", required=True)
    p.add_argument("--krino-bin", default="target/debug/krino")
    p.add_argument("--gate-root", required=True)
    p.add_argument("--tls-base", default="",
                   help="https base URL of a second server started with --tls (if the binary supports it); empty = S17b skipped")
    p.add_argument("--phase", choices=["smoke", "battle", "stress", "all"], default="all")
    p.add_argument("--out", required=True)
    return p.parse_args()

ARGS = parse_args()
TOKEN = open(ARGS.token_file).read().strip()
RELAY_KEY = open(ARGS.relay_key_file).read().strip() if os.path.exists(ARGS.relay_key_file) else ""
RESULTS = {}

def rec(cid, phase, status, detail, expected="pass"):
    RESULTS[cid] = {"id": cid, "phase": phase, "status": status,
                    "expected": expected, "detail": str(detail)[:600]}
    print(f"{status.upper():4} {cid} :: {str(detail)[:220]}", flush=True)

def api(method, path, body=None, base=None, token=TOKEN, timeout=30):
    req = urllib.request.Request((base or ARGS.base) + path, method=method,
        data=json.dumps(body).encode() if body is not None else None,
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        try: return e.code, json.loads(e.read() or b"{}")
        except Exception: return e.code, {}
    except Exception as e:
        return 0, {"error": str(e)}

def relay_api(method, path, body=None, key=True, timeout=30):
    headers = {"Content-Type": "application/json"}
    if key: headers["Authorization"] = f"Bearer {RELAY_KEY}"
    req = urllib.request.Request(ARGS.relay_base + path, method=method,
        data=json.dumps(body).encode() if body is not None else None, headers=headers)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as r:
            return r.status, json.loads(r.read() or b"{}")
    except urllib.error.HTTPError as e:
        try: return e.code, json.loads(e.read() or b"{}")
        except Exception: return e.code, {}
    except Exception as e:
        return 0, {"error": str(e)}

def desk():
    s, d = api("GET", "/api/desk")
    return d if s == 200 else {}

def step(run, key):
    return next((item for item in run.get("steps", []) if item["step_key"] == key), {})

def wait_workflow(rid, timeout=30):
    """Wait for a decision, a human task or a terminal run state."""
    deadline = time.monotonic() + timeout
    while True:
        s, d = api("GET", f"/api/workflow-runs/{rid}")
        run = d.get("run", {}) if s == 200 else {}
        if run.get("status") != "running" or time.monotonic() >= deadline:
            return run
        time.sleep(0.25)

def fake_report(result):
    return "FAKE: " + json.dumps({"turns": [[{"report": {"result": result}}]]})

def running_pid(sid):
    status, data = api("GET", f"/api/sessions/{sid}")
    runs = data.get("runs") or []
    if status == 200 and data.get("session", {}).get("state") == "running" and runs:
        return runs[-1].get("pid")
    return None

def process_gone(pid):
    if not pid:
        return False  # never observed the process
    try:
        os.kill(pid, 0)
        return False
    except ProcessLookupError:
        return True

TASK_TERMINAL = ("done", "failed", "cancelled")

def task_status(tid, timeout=90):
    """Wait until the task reaches a TERMINAL status (done/failed/cancelled).
    Returns the terminal status, or the last observed status on timeout —
    never the first observed status (an early 'open'/'active' is not a
    verdict; this was a bug in gate run 1: S6/T1/B4 all returned early)."""
    last = None
    t0 = time.time()
    while time.time() - t0 < timeout:
        d = desk()
        for t in d.get("tasks", []):
            if t.get("id") == tid:
                last = t.get("status")
                if last in TASK_TERMINAL:
                    return last, t, d
        time.sleep(1)
    return last, {}, desk()

def relay_files(name):
    """Files a relay CLI run created: the relay workspace plus the relay
    run dirs (relay-runs/rr-*/ — NOT run/, which does not exist)."""
    found = glob_file(os.path.join(ARGS.ws_relay, "**", name))
    found += glob_file(os.path.join(ARGS.relay_state, "relay-runs", "**", name))
    found += glob_file(os.path.join(ARGS.relay_state, "**", name))
    return found

def session_state(sid, timeout=90, terminal=("idle", "needs_you")):
    """Wait for a session to reach a terminal state — but only AFTER a run
    has been observed. A freshly created session reports state=idle with
    no runs yet; accepting that idle as 'done' is a race (gate run 2:
    S15 returned instantly while its relay run had not started, so the
    file check ran before the CLI wrote anything)."""
    t0 = time.time()
    seen_run = False
    while time.time() - t0 < timeout:
        s, d = api("GET", f"/api/sessions/{sid}")
        sess = d.get("session", {}) if s == 200 else {}
        runs = d.get("runs", []) if s == 200 else []
        if runs or sess.get("state") == "running":
            seen_run = True
        if seen_run and sess.get("state") in terminal:
            return sess, d
        time.sleep(1)
    s, d = api("GET", f"/api/sessions/{sid}")
    return (d.get("session", {}) if s == 200 else {}), d

def set_cli_mode(mode):
    with open(ARGS.mode_file, "w") as f: f.write(mode)
    time.sleep(0.5)

def relay_children():
    # Count this checkout's mock CLI only. A missing or failed process probe
    # cannot certify that the children stopped.
    cli = os.path.abspath(os.path.join(os.path.dirname(__file__), "gate_cli.sh"))
    probe = subprocess.run(["pgrep", "-f", f"^/bin/bash {re.escape(cli)}( |$)"],
                           capture_output=True, text=True)
    if probe.returncode not in (0, 1):
        probe.check_returncode()
    return probe.stdout.splitlines()

def glob_file(pattern):
    import glob
    return glob.glob(pattern, recursive=True)

# ---------------------------------------------------------------- smoke
def smoke():
    s, d = api("GET", "/api/health", token="")
    rec("S1", "smoke", "pass" if s == 200 and d.get("ok") is True else "fail",
        f"GET /api/health -> {s} {d}")
    s, d = api("GET", "/api/auth/status", token="")
    rec("S2", "smoke", "pass" if s == 200 and "configured" in d else "fail",
        f"GET /api/auth/status -> {s} {d}")
    s, d = api("GET", "/api/desk", token="")
    rec("S3", "smoke", "pass" if s in (401, 403) else "fail",
        f"GET /api/desk without token -> {s} (expected 401/403)")
    s, d = api("GET", "/api/desk")
    rec("S4", "smoke", "pass" if s == 200 else "fail", f"GET /api/desk with token -> {s}")
    s, d = api("GET", "/api/agents")
    agents = d.get("agents", []) if s == 200 else []
    names = [a.get("name") for a in agents]
    rec("S5", "smoke", "pass" if s == 200 and any("riter" in (n or "") for n in names) else "fail",
        f"agents -> {s} names={names}")
    s, d = api("GET", "/api/runtimes")
    rts = d.get("runtimes", []) if s == 200 else []
    rec("S5b", "smoke", "pass" if s == 200 and rts else "fail",
        f"runtimes -> {s} count={len(rts)}")

    # S6: the local fake implements MCP report, not a filesystem editor.
    # Require the exact persisted report here. S15 checks a real file.
    brief = 'FAKE: {"turns":[[{"report":{"result":"gate smoke ok"}}]]}'
    s, d = api("POST", "/api/tasks", {"agent": "writer", "title": "Gate smoke mission",
        "brief": brief, "done_when": "Report gate smoke ok", "workspace": ARGS.ws_main})
    if s != 200:
        rec("S6", "smoke", "fail", f"create task -> {s} {d}")
    else:
        tid = d["task"]["id"]
        st, task, _ = task_status(tid, 90)
        reported = task.get("result") == "gate smoke ok"
        rec("S6", "smoke", "pass" if st == "done" and reported else "fail",
            f"task={tid} status={st} report_matches={reported}")

    # S7: human-task workflow + complete-human
    spec = {"name": "gate-human-task", "definition": {"version": 2, "steps": [
        {"key": "h", "kind": "human_task", "title": "Approve the gate check",
         "brief": "A human must approve this.", "done_when": "Human approved.",
         "assignee": "operator", "due_after_seconds": 3600, "on_overdue": "remind",
         "depends_on": []}]}}
    s, d = api("POST", "/api/workflows", spec)
    if s != 200:
        rec("S7", "smoke", "fail", f"create workflow -> {s} {d}")
    else:
        wid = d["workflow"]["id"]
        s2, d2 = api("POST", f"/api/workflows/{wid}/runs",
                     {"workspace": ARGS.ws_main, "inputs": {}, "request_id": "gate-human-1"})
        if s2 != 200:
            rec("S7", "smoke", "fail", f"start run -> {s2} {d2}")
        else:
            rid = d2["run"]["id"]
            run = wait_workflow(rid)
            tid = step(run, "h").get("task_id")
            human = [t for t in desk().get("tasks", []) if t.get("owner_kind") == "person" and t["id"] == tid]
            if run.get("status") != "awaiting_human" or len(human) != 1:
                rec("S7", "smoke", "fail", f"run={rid} status={run.get('status')} human tasks={len(human)}")
            else:
                s5, d5 = api("POST", f"/api/tasks/{tid}/complete-human", {"result": "Approved in gate."})
                done = wait_workflow(rid)
                ok = (s5 == 200 and done.get("status") == "completed"
                      and step(done, "h").get("output_summary") == "Approved in gate.")
                rec("S7", "smoke", "pass" if ok else "fail",
                    f"run={rid} status={done.get('status')} human={tid} complete->{s5}")

    # S8: gate decision on a plain gate workflow
    steps = [{"key": "source", "kind": "mission", "agent": "writer", "title": "Source",
              "brief": fake_report("Ready for review"), "done_when": "Source reported", "depends_on": []},
             {"key": "gate", "kind": "gate", "prompt": "Go?", "send_back_targets": [],
              "depends_on": ["source"]},
             {"key": "deliver", "kind": "mission", "agent": "writer", "title": "Deliver",
              "brief": fake_report("Delivered"), "done_when": "Delivery reported",
              "depends_on": ["gate"]}]
    s, d = api("POST", "/api/workflows", {"name": "gate-decision", "definition": {"steps": steps}})
    if s != 200:
        rec("S8", "smoke", "fail", f"create workflow -> {s} {d}")
    else:
        wid = d["workflow"]["id"]
        s2, d2 = api("POST", f"/api/workflows/{wid}/runs",
                     {"workspace": ARGS.ws_main, "inputs": {}, "request_id": "gate-decision-1"})
        if s2 != 200:
            rec("S8", "smoke", "fail", f"start run -> {s2} {d2}")
        else:
            rid = d2["run"]["id"]
            gate = None
            t0 = time.time()
            while time.time() - t0 < 90:
                s3, d3 = api("GET", f"/api/workflow-runs/{rid}")
                run = d3.get("run", d3)
                for st in run.get("steps", []):
                    if st.get("step_key") == "gate" and st.get("status") == "gate" and st.get("decision_id"):
                        gate = st; break
                if gate: break
                time.sleep(1)
            if not gate:
                rec("S8", "smoke", "fail", f"run={rid} gate never awaited a decision")
            else:
                # Plain gate with no routes defined: approve with NO route.
                # (Gate run 2 sent "route":"continue" and got 400
                # 'Unknown route "continue" for gate gate' — that route
                # only exists on gates that define it, as in the m6 journey.)
                s4, d4 = api("POST", f"/api/workflow-runs/{rid}/gates/gate",
                             {"decision_id": gate["decision_id"], "action": "approve",
                              "note": "Gate check."})
                done = wait_workflow(rid)
                ok = (s4 == 200 and done.get("status") == "completed"
                      and step(done, "gate").get("status") == "done"
                      and step(done, "deliver").get("output_summary") == "Delivered")
                rec("S8", "smoke", "pass" if ok else "fail",
                    f"run={rid} gate decision -> {s4} status={done.get('status')}")

    # S9 approvals list
    s, d = api("GET", "/api/approvals")
    rec("S9", "smoke", "pass" if s == 200 else "fail", f"GET /api/approvals -> {s}")
    # S10: catalogue IDs and installed add-on IDs are distinct. Deactivation
    # must detach the skill and retain the library entry. Removal deletes it.
    s, d = api("GET", "/api/marketplace")
    skill = next((item for item in d.get("items", []) if item.get("kind") == "skill"
                  and item.get("status") == "not_installed"), None)
    if s != 200 or not skill:
        rec("S10", "smoke", "fail", f"GET /api/marketplace -> {s}, no available skill")
    else:
        path = "/api/marketplace/" + skill["id"]
        s2, activated = api("POST", path + "/activate", {"attach_to_agent_ids": ["writer"]})
        item = activated.get("item", {})
        addon_id = item.get("addon_id")

        def addon_state():
            status, data = api("GET", "/api/addons")
            return status, next((a for a in data.get("addons", []) if a.get("id") == addon_id), None)

        s3, installed = addon_state()
        attached = bool(addon_id and installed and "writer" in installed.get("agents", []))
        s4, deactivated = api("POST", path + "/deactivate", {})
        s5, retained = addon_state()
        detached = bool(retained and retained.get("agents") == [])
        s6, _ = api("POST", path + "/remove", {})
        s7, removed = addon_state()
        ok = (all(status == 200 for status in [s2, s3, s4, s5, s6, s7])
              and item.get("status") == "active" and attached and detached
              and deactivated.get("item", {}).get("status") == "inactive" and removed is None)
        rec("S10", "smoke", "pass" if ok else "fail",
            f"item={skill['id']} addon={addon_id} activate={s2} attached={attached} "
            f"deactivate={s4} detached={detached} remove={s6} absent={removed is None}")
    # S11 schedules
    s, d = api("POST", "/api/schedules", {"name": "gate hourly", "agent": "writer",
        "prompt": "Gate schedule check: reply SCHEDULE-OK.", "every_minutes": 1440})
    if s != 200:
        rec("S11", "smoke", "fail", f"create schedule -> {s} {d}")
    else:
        sid = (d.get("schedule") or {}).get("id")
        s2, d2 = api("POST", f"/api/schedules/{sid}", {"run_now": True})
        time.sleep(3)
        d3 = desk()
        hit = [x for x in d3.get("sessions", []) if x.get("schedule_id") == sid]
        api("DELETE", f"/api/schedules/{sid}")
        rec("S11", "smoke", "pass" if s2 == 200 and hit else "fail",
            f"schedule={sid} run_now->{s2} sessions={len(hit)}")
    # S12: read-only trust policy, never a list of grants or credentials.
    s, d = api("GET", "/api/settings")
    trust = d.get("trust") if isinstance(d, dict) else None
    expected = {
        "grant_scope": ["workflow_id", "definition_revision", "workspace_id", "operator_scope"],
        "auto_send_requires_grant": True,
        "supported_auto_send_kinds": ["external_publish", "git_push", "api_mutation", "message"],
        "irreversible_auto_send_kinds": ["external_publish", "git_push", "api_mutation"],
    }
    rec("S12", "smoke", "pass" if s == 200 and trust == expected else "fail",
        f"GET /api/settings -> {s} scoped trust policy matches={trust == expected}")
    # S13 SSE
    d0 = desk()
    sessions = d0.get("sessions", [])
    if not sessions:
        rec("S13", "smoke", "fail", "no session on desk to stream")
    else:
        sid = sessions[0]["id"]
        try:
            p = subprocess.run(["curl", "-s", "-N", "--max-time", "6",
                f"{ARGS.base}/api/sessions/{sid}/stream",
                "-H", f"Authorization: Bearer {TOKEN}"],
                capture_output=True, text=True, timeout=15)
            out = p.stdout
            rec("S13", "smoke", "pass" if ("event:" in out or "data:" in out) else "fail",
                f"sse bytes={len(out)} head={out[:120]!r}")
        except Exception as e:
            rec("S13", "smoke", "fail", str(e))
    # S14 relay direct endpoint auth matrix. The success case MUST use a
    # real git repo: since the B1 fix the endpoint runs real git worktree
    # operations, so a non-repo path correctly 400s (flip run: S14 failed
    # with the old non-repo ws-relay path after the structural merge).
    # The gate keeps a tiny disposable repo under gate/.state/repo-smoke.
    repo_smoke = os.path.join(ARGS.gate_root, "repo-smoke")
    if not os.path.isdir(os.path.join(repo_smoke, ".git")):
        subprocess.run(["git", "init", "-q", repo_smoke], check=False)
        with open(os.path.join(repo_smoke, "README.md"), "w") as f:
            f.write("# gate smoke repo\n")
        subprocess.run(["git", "-C", repo_smoke, "add", "-A"], check=False)
        subprocess.run(["git", "-C", repo_smoke, "-c", "user.email=gate@krino.local",
                        "-c", "user.name=gate", "commit", "-qm", "smoke"], check=False)
    s1, _ = relay_api("GET", "/relay/v1/health", key=False)
    s2, _ = relay_api("GET", "/relay/v1/health", key=True)
    s3, _ = relay_api("POST", "/relay/v1/worktrees", {"repo": "/nonexistent/repo", "branch": "x"}, key=False)
    s4, d4 = relay_api("POST", "/relay/v1/worktrees",
                       {"repo": repo_smoke, "branch": "gate-smoke"}, key=True)
    s5, d5 = relay_api("POST", "/relay/v1/worktrees", {"repo": "/nonexistent/repo", "branch": "x"}, key=True)
    rec("S14", "smoke", "pass" if (s1 == 401 and s2 == 200 and s3 == 401 and s4 == 200 and s5 == 400) else "fail",
        f"health no-key->{s1} key->{s2} worktrees no-key->{s3} key->{s4} bad-repo->{s5} {str(d5)[:120]}")
    # S15 relay mission via main (ok mode)
    set_cli_mode("ok")
    s, d = api("POST", "/api/sessions", {"agent": "relay-writer",
        "workspace": ARGS.ws_relay, "name": "Gate S15 relay mission",
        "permissions": "guarded",
        "prompt": "Create a file named gate-relay.txt in the workspace containing 'hello from gate relay'. Then reply DONE."})
    if s != 200:
        rec("S15", "smoke", "fail", f"create relay session -> {s} {d}")
    else:
        sid = d["session"]["id"]
        sess, _ = session_state(sid, 90)
        found = relay_files("gate-relay.txt")
        ok = sess.get("state") == "idle" and any(os.path.getsize(file) > 0 for file in found)
        rec("S15", "smoke", "pass" if ok else "fail",
            f"sid={sid} state={sess.get('state')} files_created={found}")
    # S16 IPv6 single-socket bind (own temp server)
    # Both observations must be about the local socket. Some environments
    # exclude ::1 from proxies but omit the bracketed URL host [::1].
    loopback = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    import tempfile
    v6state = os.path.join(ARGS.gate_root, "ipv6")
    os.makedirs(v6state, exist_ok=True)
    env = dict(os.environ, HOME=os.path.join(ARGS.gate_root, "home-ipv6"))
    os.makedirs(env["HOME"], exist_ok=True)
    proc = subprocess.Popen([ARGS.krino_bin, "serve", "--state", v6state,
                             "--bind", "::1", "--port", "7893"],
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env)
    try:
        ok_v6 = ok_v4 = False
        for _ in range(30):
            try:
                with loopback.open("http://[::1]:7893/api/health", timeout=2) as r:
                    ok_v6 = r.status == 200; break
            except Exception:
                time.sleep(1)
        try:
            with loopback.open("http://127.0.0.1:7893/api/health", timeout=2) as r:
                ok_v4 = r.status == 200
        except urllib.error.URLError as exc:
            if not isinstance(exc.reason, ConnectionRefusedError):
                raise
            ok_v4 = False
        rec("S16", "smoke", "pass" if ok_v6 and not ok_v4 else "fail",
            f"IPv6 [::1]:7893 health={ok_v6}; 127.0.0.1:7893 answers={ok_v4} (expected refused: single-socket bind)")
    finally:
        proc.terminate()
        try: proc.wait(timeout=10)
        except Exception: proc.kill()
    # S17: the HTTP-only listener must actively reject TLS and remain
    # healthy. A connection refusal, timeout or invalid certificate fails.
    plain = urlparse(ARGS.base)
    rejected = False
    try:
        ctx = ssl.create_default_context()
        ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
        with socket.create_connection((plain.hostname, plain.port or 80), timeout=5) as sock:
            with ctx.wrap_socket(sock, server_hostname=plain.hostname) as ssock:
                tls_detail = f"unexpected {ssock.version()} handshake"
    except ssl.SSLError as e:
        rejected = e.reason in {"WRONG_VERSION_NUMBER", "HTTP_REQUEST", "PACKET_LENGTH_TOO_LONG"}
        tls_detail = f"TLS response: {e.reason}"
    except OSError as e:
        tls_detail = f"connection failed: {type(e).__name__}"
    s, health = api("GET", "/api/health", token="")
    ok = plain.scheme == "http" and rejected and s == 200 and health.get("ok") is True
    rec("S17", "smoke", "pass" if ok else "fail", f"{tls_detail}; HTTP health={s}")
    # S17b: the separate TLS listener must complete both legs of the probe.
    if not ARGS.tls_base:
        rec("S17b", "smoke", "fail", "TLS probe server was not provided")
    else:
        u = urlparse(ARGS.tls_base)
        host, port = u.hostname, u.port
        try:
            ctx = ssl.create_default_context()
            ctx.check_hostname = False; ctx.verify_mode = ssl.CERT_NONE
            with socket.create_connection((host, port), timeout=5) as sock:
                with ctx.wrap_socket(sock, server_hostname=host) as ssock:
                    ver = ssock.version()
            # Second leg: a real HTTPS GET of /api/health with the same
            # unverified context (self-signed identity) — proves the TLS
            # listener serves the API, not just the handshake.
            req = urllib.request.Request(ARGS.tls_base + "/api/health")
            try:
                with urllib.request.urlopen(req, timeout=5, context=ctx) as r:
                    body = json.loads(r.read() or b"{}")
                    https_ok = r.status == 200 and body.get("ok") is True
            except Exception as e:
                https_ok = False; body = {"error": str(e)}
            rec("S17b", "smoke", "pass" if https_ok else "fail",
                f"TLS handshake on {host}:{port} ok ({ver}); https /api/health ok={https_ok} {str(body)[:120]}")
        except Exception as e:
            rec("S17b", "smoke", "fail", f"TLS handshake on {host}:{port} failed: {type(e).__name__}: {e}")

# ---------------------------------------------------------------- battle
def policy_checks():
    # B5/B7: observe the actual rule threshold and the exact card a person
    # would act on. A recorded rule or unrelated approval proves neither.
    task = {"key": "spec", "kind": "task", "role": "writer", "title": "Prepare",
            "brief": fake_report("Ready"), "done_when": "Reported", "depends_on": []}
    gate = {"key": "g", "kind": "gate", "prompt": "Review", "depends_on": ["spec"],
            "gate_policy": {"evaluator": "operator", "when": "rule", "route_back_to": ["spec"],
                            "rule": {"kind": "relax_after_approvals", "n": 3}}}
    s, d = api("POST", "/api/workflows",
               {"name": "gate-rule", "definition": {"version": 2, "steps": [task, gate]}})
    approved = cards_ok = 0
    relaxed = False
    for i in range(4):
        if s != 200:
            break
        wid = d["workflow"]["id"]
        status, body = api("POST", f"/api/workflows/{wid}/runs",
                           {"workspace": ARGS.ws_main, "inputs": {}, "request_id": f"gate-rule-{i}"})
        if status != 200:
            break
        rid = body["run"]["id"]
        run = wait_workflow(rid)
        current = step(run, "g")
        decision = current.get("decision_id")
        cards = [n for n in desk().get("needs_you", []) if n.get("kind") == "workflow_gate"
                 and n.get("run_id") == rid and n.get("step_key") == "g"]
        if i == 3:
            relaxed = (run.get("status") == "completed" and current.get("status") == "done"
                       and "relax_after_approvals" in (current.get("output_summary") or "") and not cards)
            break
        if current.get("status") != "gate" or not decision:
            break
        if len(cards) == 1 and cards[0].get("decision_id") == decision:
            cards_ok += 1
        status, _ = api("POST", f"/api/workflow-runs/{rid}/gates/g",
                        {"decision_id": decision, "action": "approve"})
        if status != 200 or wait_workflow(rid).get("status") != "completed":
            break
        approved += 1
    rec("B5", "battle", "pass" if approved == 3 and relaxed else "fail",
        f"manual approvals={approved}/3; fourth run automatically approved by rule={relaxed}")
    rec("B7", "battle", "pass" if cards_ok == 3 and approved == 3 else "fail",
        f"gates with exactly one matching actionable Inbox card={cards_ok}/3")

    # B6: the fake analyst returns a plain report, not a recommendation.
    # The runner records it, clears review_task_id and keeps the gate open.
    gate["gate_policy"] = {"evaluator": {"role": "analyst"}, "route_back_to": ["spec"]}
    s, d = api("POST", "/api/workflows",
               {"name": "gate-reviewer", "definition": {"version": 2, "steps": [task, gate]}})
    if s == 200:
        wid = d["workflow"]["id"]
        s, d = api("POST", f"/api/workflows/{wid}/runs",
                   {"workspace": ARGS.ws_main, "inputs": {}, "request_id": "gate-reviewer-1"})
    if s != 200:
        rec("B6", "battle", "fail", f"reviewer workflow setup -> {s}")
        return
    rid = d["run"]["id"]
    deadline = time.monotonic() + 30
    while True:
        run = wait_workflow(rid)
        review = step(run, "g")
        if review.get("review_proposal") or run.get("status") != "gate" or time.monotonic() >= deadline:
            break
        time.sleep(0.25)
    tasks = {t["id"]: t for t in desk().get("tasks", [])}
    producer = tasks.get(step(run, "spec").get("task_id"), {})
    matching = [t for t in tasks.values() if f"gate g of workflow run {rid}" in t.get("brief", "")]
    reviewer = matching[0] if len(matching) == 1 else {}
    ok = (producer.get("agent_id") == "writer" and reviewer.get("agent_id") == "analyst"
          and reviewer.get("auto") is True and reviewer.get("status") == "done"
          and review.get("status") == "gate" and review.get("review_task_id") is None
          and review.get("review_proposal") and review["review_proposal"] == reviewer.get("result"))
    rec("B6", "battle", "pass" if ok else "fail",
        f"run={rid} producer={producer.get('agent_id')} review task={reviewer.get('id')} reviewer={reviewer.get('agent_id')}")

def battle():
    # B1: 5 concurrent fake missions
    tids = {}
    for i in range(5):
        s, d = api("POST", "/api/tasks", {"agent": "writer", "title": f"Gate battle {i}",
            "brief": fake_report(f"battle {i}"), "done_when": "Report the result", "workspace": ARGS.ws_main})
        if s == 200: tids[d["task"]["id"]] = f"battle {i}"
    done = []
    t0 = time.time()
    while time.time() - t0 < 120 and len(done) < len(tids):
        d = desk()
        done = [t["id"] for t in d.get("tasks", []) if t["id"] in tids
                and t.get("status") == "done" and t.get("result") == tids[t["id"]]]
        if len(done) < len(tids): time.sleep(2)
    rec("B1", "battle", "pass" if len(tids) == 5 and len(done) == 5 else "fail",
        f"created={len(tids)} done={len(done)}/5 in {time.time()-t0:.0f}s")
    # B2: slow fake session, stop it, assert it leaves running + no orphan
    fake = 'FAKE: {"turns":[[{"sleep_ms":60000},{"say":"slow done"}]]}'
    s, d = api("POST", "/api/sessions", {"agent": "writer", "workspace": ARGS.ws_main,
        "name": "Gate B2 slow session", "permissions": "guarded",
        "prompt": fake + "\nTake a long time, then reply."})
    if s != 200:
        rec("B2", "battle", "fail", f"create slow session -> {s} {d}")
    else:
        sid = d["session"]["id"]
        time.sleep(5)
        child = running_pid(sid)
        s2, d2 = api("POST", f"/api/sessions/{sid}/stop", {})
        sess, _ = session_state(sid, 30, terminal=("idle", "needs_you", "stopped"))
        time.sleep(2)
        s3, d3 = api("GET", f"/api/sessions/{sid}")
        st = (d3.get("session", {}) or {}).get("state")
        # "stopped" IS a terminal non-running state: the stop landed and the
        # session left "running". (Gate run 1 wrongly required idle/needs_you.)
        stopped = process_gone(child)
        ok = stopped and s2 == 200 and st in ("idle", "needs_you", "stopped")
        rec("B2", "battle", "pass" if ok else "fail",
            f"sid={sid} stop->{s2} state_after={st} observed child exited={stopped}")
    # B3: N3 probe — brief-named file, CLI reads only line 1
    set_cli_mode("ok")
    s, d = api("POST", "/api/sessions", {"agent": "relay-writer",
        "workspace": ARGS.ws_relay, "name": "Gate B3 N3 probe",
        "permissions": "guarded",
        "prompt": "Create a file named gate-n3.txt in the workspace containing 'n3 brief seen'. Then reply DONE."})
    if s != 200:
        rec("B3", "battle", "fail", f"create relay session -> {s} {d}", expected="fail-fix-pending")
    else:
        sid = d["session"]["id"]
        sess, det = session_state(sid, 90)
        found = relay_files("gate-n3.txt")
        defaulted = relay_files("relay-hello.txt")
        ok = bool(found)
        rec("B3", "battle", "pass" if ok else "fail",
            f"sid={sid} state={sess.get('state')} brief_file={found} default_file_present={bool(defaulted)}"
            + ("" if ok else " — first stdin line is the profile header, not the brief (N3 open)"),
            expected="pass" if ok else "fail-fix-pending")
    # B4: N2 probe — nofile CLI replies DONE, creates nothing
    set_cli_mode("nofile")
    s, d = api("POST", "/api/tasks", {"agent": "relay-writer", "title": "Gate B4 N2 probe",
        "brief": "Create a file named gate-n2.txt in the workspace containing 'n2 deliverable'.",
        "done_when": "gate-n2.txt exists", "workspace": ARGS.ws_relay})
    if s != 200:
        rec("B4", "battle", "fail", f"create relay task -> {s} {d}", expected="fail-fix-pending")
    else:
        tid = d["task"]["id"]
        # Missing output holds the task active for review. A timeout, an
        # unstarted task or an unrelated failure is not this failure mode.
        deadline = time.monotonic() + 90
        while True:
            _, data = api("GET", f"/api/tasks/{tid}")
            task = data.get("task", {})
            sid = task.get("owner_session")
            if sid or task.get("status") in TASK_TERMINAL or time.monotonic() >= deadline:
                break
            time.sleep(0.25)
        sess, detail = session_state(sid, 30) if sid else ({}, {})
        _, data = api("GET", f"/api/tasks/{tid}")
        st = data.get("task", {}).get("status")
        named = any("RUN_ERROR" in str(event) and "gate-n2.txt" in str(event)
                    for event in detail.get("events", []))
        found = relay_files("gate-n2.txt")
        ok = (not found and named and st == "active"
              and sess.get("state") == "needs_you" and sess.get("waiting") == "failed")
        rec("B4", "battle", "pass" if ok else "fail",
            f"task={tid} status={st} file={bool(found)} held={sess.get('waiting')} named error={named}")
    set_cli_mode("ok")
    policy_checks()
    # B8: N4 cannot be probed with a fake CLI (no real provider stream)
    rec("B8", "battle", "skip",
        "No real provider stream in this gate (fake CLI only); N4's probe is live step L-3 (real OpenCode mission). Negative covered by B2: a failed/stopped run must not stay 'running'.",
        expected="skip")

# ---------------------------------------------------------------- stress
def stress():
    # T1: 10 sequential fake missions
    ok = 0
    t0 = time.time()
    for i in range(10):
        s, d = api("POST", "/api/tasks", {"agent": "writer", "title": f"Gate stress {i}",
            "brief": fake_report(f"stress {i}"), "done_when": "Report the result", "workspace": ARGS.ws_main})
        if s != 200: continue
        st, t, _ = task_status(d["task"]["id"], 90)
        if st == "done" and t.get("result") == f"stress {i}": ok += 1
    dt = time.time() - t0
    t1 = time.time()
    s, _ = api("GET", "/api/desk")
    desk_ms = (time.time() - t1) * 1000
    rec("T1", "stress", "pass" if ok == 10 and s == 200 and desk_ms < 2000 else "fail",
        f"sequential missions done={ok}/10 in {dt:.0f}s; desk GET {desk_ms:.0f}ms after burst")
    # T2: N1 probe — hang relay mission, abandon it, check for orphans
    set_cli_mode("hang")
    before = relay_children()
    s, d = api("POST", "/api/sessions", {"agent": "relay-writer",
        "workspace": ARGS.ws_relay, "name": "Gate T2 hang relay",
        "permissions": "guarded",
        "prompt": "Create a file named gate-hang.txt in the workspace. Then reply DONE."})
    if s != 200:
        rec("T2", "stress", "fail", f"create hang relay session -> {s} {d}", expected="fail-fix-pending")
    else:
        sid = d["session"]["id"]
        time.sleep(8)
        during = relay_children()
        s2, d2 = api("POST", f"/api/sessions/{sid}/stop", {})
        time.sleep(5)
        after = relay_children()
        # also stop via task cancel path if a task exists; then re-check after 25s
        time.sleep(25)
        after2 = relay_children()
        orphans = [l for l in after2 if l not in before]
        ok = s2 == 200 and bool(set(during) - set(before)) and not orphans
        rec("T2", "stress", "pass" if ok else "fail",
            f"sid={sid} stop->{s2} children before={len(before)} during={len(during)} after_stop={len(after)} after_30s={len(after2)} orphans={orphans}"
            + ("" if ok else " — abandoned relay child keeps running (N1 open)"),
            expected="pass" if ok else "fail-fix-pending")
    set_cli_mode("ok")
    # T3: slow local session stopped mid-stream; server must stay healthy
    fake = 'FAKE: {"turns":[[{"sleep_ms":60000},{"say":"slow done"}]]}'
    s, d = api("POST", "/api/sessions", {"agent": "writer", "workspace": ARGS.ws_main,
        "name": "Gate T3 slow stream", "permissions": "guarded",
        "prompt": fake + "\nTake a long time, then reply."})
    if s != 200:
        rec("T3", "stress", "fail", f"create session -> {s} {d}")
    else:
        sid = d["session"]["id"]
        time.sleep(10)
        child = running_pid(sid)
        s2, _ = api("POST", f"/api/sessions/{sid}/stop", {})
        sess, _ = session_state(sid, 30, terminal=("idle", "needs_you", "stopped"))
        s3, d3 = api("GET", "/api/health", token="")
        ok = (s2 == 200 and sess.get("state") in ("idle", "needs_you", "stopped")
              and process_gone(child) and s3 == 200 and d3.get("ok") is True)
        rec("T3", "stress", "pass" if ok else "fail",
            f"sid={sid} stop->{s2} state={sess.get('state')} health_after->{s3}")
    # T4: relay abort storm — 3 hang missions, all stopped, relay must stay up
    set_cli_mode("hang")
    sids = []
    for i in range(3):
        s, d = api("POST", "/api/sessions", {"agent": "relay-writer",
            "workspace": ARGS.ws_relay, "name": f"Gate T4 storm {i}",
            "permissions": "guarded",
            "prompt": f"Create a file named gate-storm-{i}.txt. Then reply DONE."})
        if s == 200: sids.append(d["session"]["id"])
        time.sleep(3)
    during = relay_children()
    stops = [api("POST", f"/api/sessions/{sid}/stop", {})[0] for sid in sids]
    time.sleep(30)
    after = relay_children()
    s5, _ = relay_api("GET", "/relay/v1/health", key=True)
    set_cli_mode("ok")
    ok = stops == [200] * 3 and len(during) == 3 and not after and s5 == 200
    rec("T4", "stress", "pass" if ok else "fail",
        f"started={len(sids)} children_during={len(during)} children_after_30s={len(after)} relay_health={s5}"
        + ("" if not after else " — orphans remain (N1 open)"),
        expected="pass" if not after else "fail-fix-pending")

def main():
    phases = {"smoke": [smoke], "battle": [battle], "stress": [stress],
              "all": [smoke, battle, stress]}[ARGS.phase]
    for fn in phases:
        try: fn()
        except Exception as e:
            rec(f"{fn.__name__}-error", fn.__name__, "fail", f"phase crashed: {type(e).__name__}: {e}")
    os.makedirs(os.path.dirname(ARGS.out) or ".", exist_ok=True)
    with open(ARGS.out, "w") as f: json.dump(RESULTS, f, indent=2)
    counts = {}
    for r in RESULTS.values(): counts[r["status"]] = counts.get(r["status"], 0) + 1
    print(f"\nGATE {ARGS.phase}: {counts} — wrote {ARGS.out}")
    required = {
        smoke: {f"S{i}" for i in range(1, 18)} | {"S5b", "S17b"},
        battle: {f"B{i}" for i in range(1, 9)},
        stress: {f"T{i}" for i in range(1, 5)},
    }
    missing = set.union(*(required[fn] for fn in phases)) - RESULTS.keys()
    bad = {key for key, row in RESULTS.items()
           if row["status"] != "pass" and not (key == "B8" and row["status"] == "skip")}
    if missing or bad:
        sys.exit("Missing or unsuccessful checks: " + ", ".join(sorted(missing | bad)))

if __name__ == "__main__":
    main()
