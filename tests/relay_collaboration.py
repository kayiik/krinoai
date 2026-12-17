"""Two TLS relays and a desk on loopback (#17 live collaboration).

Worker A reads its mission, reports progress, delegates to B, messages
B, and receives B's question and result during the same run (one run
each, asserted); B writes the artifact its report references. Direct
dispatch and the dispatch-only preflight rejection are exercised
separately. Scripted fake CLI only: the authorized model recorded on
both sessions/runs is "scripted-free" and no provider inference runs.
No operator writes or network services beyond loopback.
"""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import time
import urllib.error
import urllib.request


CHILD = '''#!/usr/bin/env python3
# Fake relay CLI. Live titles prove same-run scoped collaboration
# (#17); Scope titles prove grant scope/expiry/revocation (#16)
# through the normal worker interface only. No model inference: this
# script is the whole "CLI" and its authorized model is scripted-free.
import hashlib, json, os, sys, time, urllib.error, urllib.request, zlib
from pathlib import Path
sys.stdin.readline()  # mission line; brief arrives via state
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def rpc(method, params=None, bearer=None):
    body = dict(id=1, jsonrpc="2.0", method=method, params=params or {})
    req = urllib.request.Request(os.environ["KRINO_MCP_URL"], json.dumps(body).encode(), headers={
        "Content-Type":"application/json",
        "Authorization":"Bearer "+(bearer or os.environ["KRINO_MCP_TOKEN"])})
    with client.open(req,timeout=15) as res:
        return json.load(res)["result"]
# Mail reaches a live run on its next Krino call, piggybacked on ANY
# tool result (inbox on state, agent_messages on other JSON, a
# "Messages from your team:" suffix on text, messages on the
# messages tool) and is then marked read. Collect it in tool()
# itself, or a state/update/message call that happens to carry the
# reply would silently drop it (B's first state() consumed A's
# review request into inbox that way, deadlocking the exchange).
inbox = []
def collect(mail):
    for item in mail or []:
        key = item.get("id") or (item.get("subject"), item.get("body"))
        if not any((m.get("id") or (m.get("subject"), m.get("body"))) == key
                   for m in inbox):
            inbox.append(item)
def tool(name, **args):
    data = rpc("tools/call", dict(name=name, arguments=args))
    if data["isError"]: raise RuntimeError(data["content"][0]["text"])
    text = data["content"][0]["text"]
    try:
        parsed = json.loads(text)
    except ValueError:
        parsed = None
    if isinstance(parsed, dict):
        collect(parsed.get("agent_messages"))
        collect(parsed.get("inbox"))
        if name == "messages": collect(parsed.get("messages"))
    marker = "Messages from your team:\\n"
    if marker in text:
        try: collect(json.loads(text.split(marker, 1)[1]))
        except ValueError: pass
    for block in data["content"][1:]:
        try: collect(json.loads(block.get("text", "")).get("agent_messages"))
        except (ValueError, AttributeError): pass
    return text
def denied(name, **args):
    data = rpc("tools/call", dict(name=name, arguments=args))
    if not data["isError"]: raise RuntimeError("expected denial: "+name)
    return data["content"][0]["text"]
def state():
    return json.loads(tool("state"))
def poll_mail():
    tool("messages")
def seen(body):
    return any(body in str(m.get("body", "")) for m in inbox)
def wait_for(predicate, what, seconds=50):
    # Bounded below the container harness grant TTL (60s) so a live
    # exchange that cannot finish in-run fails here, not by expiry.
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if predicate(): return
        poll_mail()
        time.sleep(0.25)
    raise RuntimeError("timed out in-run waiting for " + what)
first = state()
mission = first["mission"]
title = mission["title"]
if title == "Coordinate live":
    # A: read mission, progress, delegate, message, then stay in this
    # run until B's question and result both arrive.
    if "Delegate the review live" not in mission.get("brief", ""):
        raise RuntimeError("A did not read its mission brief")
    if not first.get("you", {}).get("session"):
        raise RuntimeError("A state has no session id")
    tool("update",note="A progress: delegating review live")
    made = json.loads(tool("delegate",missions=[dict(
        title="Check candidate live",agent="reviewer",
        brief="Inspect exact revision; ask A if scope is unclear",
        done_when="review-artifact.txt written and reported",
        requires_worker_tools=True)]))
    child = made["created"][0]
    tool("message",to=child["code"],subject="Review request",
         body="Check the exact revision; ask if scope is unclear")
    answered = []
    def exchange_done():
        poll_mail()
        if seen("Question: exact revision only?") and not answered:
            tool("message",to=child["code"],subject="Re: scope question",
                 body="Answer: exact revision only")
            answered.append(True)
        subs = state()["mission"].get("subtasks") or []
        return bool(answered and subs
                    and subs[0].get("result") == "review complete live")
    wait_for(exchange_done, "B question and result in the same run")
    tool("update",note="A received B question and result same run")
    tool("report",result="review incorporated live")
elif title == "Check candidate live":
    # B: read mission, progress, question A, wait in-run for the
    # answer, write the artifact, report it as a file ref. (ref_proof
    # is workflow-step-only, so the harness hashes the mounted file.)
    if Path.cwd().name != "work-b": raise RuntimeError("Wrong reviewer host")
    parent = mission.get("parent") or {}
    if not parent.get("code"): raise RuntimeError("B state has no parent mission")
    tool("update",note="B progress: checking candidate live")
    tool("message",to=parent["code"],subject="Scope question",
         body="Question: exact revision only?")
    wait_for(lambda: seen("Check the exact revision")
             and seen("Answer: exact revision only"),
             "A request and answer in the same run")
    Path("review-artifact.txt").write_text(
        "review artifact: exact revision checked\\n")
    tool("report",result="review complete live",
         refs=[dict(kind="file",label="Review artifact",
                    value="review-artifact.txt")])
elif title == "Direct dispatch B":
    if Path.cwd().name != "work-b": raise RuntimeError("Wrong direct host")
    if mission.get("parent"): raise RuntimeError("direct dispatch has a parent")
    tool("update",note="B progress: direct dispatch")
    tool("report",result="direct dispatch complete")
elif title == "Scope other B":
    tool("update",note="other project granted ok")
    tool("report",result="other project complete")
elif title == "Scope control B":
    tool("update",note="control granted ok")
    tool("report",result="control complete")
elif title in ("Scope expiry A", "Scope revoke A"):
    kind = "expiry" if "expiry" in title else "revoke"
    tool("update",note=kind+"-pre")
    # Expiry must outlive the 60s harness grant TTL; revocation lands
    # mid-sleep while the grant would otherwise still be valid.
    time.sleep(75 if kind == "expiry" else 45)
    # Grant must be dead by now: expiry elapsed, or pairing revoked
    # while sleeping. A success here is the failure this proves.
    try:
        tool("update",note=kind+"-post-should-not-land")
    except Exception:
        print(kind+" post-grant call denied")
    else:
        raise RuntimeError(kind+" grant still worked after it should have died")
elif title == "Scope probe A":
    kv = dict(t.split("=",1) for t in mission.get("brief","").split() if "=" in t)
    other = int(kv["OTHER_MISSION"]); other_session = kv["OTHER_SESSION"]
    # Worker context exposes only its scoped grant.
    token = os.environ["KRINO_MCP_TOKEN"]
    if not token.startswith("krino_worker_"): raise RuntimeError("unexpected worker credential kind")
    if not os.environ["KRINO_MCP_URL"].startswith("http://127.0.0.1:"): raise RuntimeError("worker MCP not loopback")
    leaked = [k for k in os.environ if k.startswith("KRINO_WORKER_")
              or k in ("KRINO_RELAY_KEY","GH_TOKEN","GITHUB_TOKEN")]
    if leaked: raise RuntimeError("ambient credentials in worker context: "+str(leaked))
    cfg = json.loads(os.environ["OPENCODE_CONFIG_CONTENT"])
    if set(cfg.get("mcp", {})) != {"krino"}: raise RuntimeError("worker config exposes more than krino MCP")
    if cfg["mcp"]["krino"]["headers"]["Authorization"] != "Bearer "+token:
        raise RuntimeError("worker config credential mismatch")
    tools = rpc("tools/list")["tools"]
    names = {t["name"] for t in tools}
    worker_tools = {"state","update","delegate","message","messages","report","claim","release",
                    "publish_questions","read_answers","settle_questions","withdraw_question",
                    "set_attention","clear_attention"}
    if not names <= worker_tools: raise RuntimeError("operator/host tools exposed: "+str(names-worker_tools))
    if any("session" in t.get("inputSchema",{}).get("properties",{}) for t in tools):
        raise RuntimeError("worker tool schema exposes a session selector")
    try:
        rpc("ping", bearer="krino_worker_foreign")
        raise RuntimeError("foreign worker credential accepted")
    except urllib.error.HTTPError as e:
        if e.code != 401: raise
    # Own state only: no other-project title/path/session.
    state = json.loads(tool("state"))
    state.get("mission",{}).pop("brief",None)
    raw = json.dumps(state)
    for marker in ("Scope other B", kv["OTHER_PATH"], other_session):
        if marker in raw: raise RuntimeError("cross-project data in worker state: "+marker)
    # Granted in-project operation succeeds.
    tool("update",note="scope granted ok")
    # Cross-project and operator-only attempts are denied.
    attempts = [
        ("state", dict(mission=other)),
        ("state", dict(session=other_session)),
        ("message", dict(to="T-"+str(other),subject="probe",body="cross-project")),
        ("delegate", dict(missions=[dict(title="escape",workspace="/")])),
        ("delegate", dict(missions=[dict(title="escape",depends_on=[other])])),
        ("api", dict(method="GET",path="/api/desk")),
        ("start_session", dict(workspace="/")),
    ]
    for name, args in attempts:
        denied(name, **args)
    tool("report",result="scope probe complete denied="+str(len(attempts)))
elif title.startswith("Recovery "):
    # #20 fault recovery: first run records its pid + a pre-fault
    # note, then sleeps until the fault kills/interrupts it. The
    # resumed run (same mission/session, count file in the mounted
    # workspace) reports completion. A duplicate assignment would
    # show as a second session or a third run desk-side.
    slug = title.split()[1]
    count_file = Path.cwd()/("recovery-count-" + slug)
    round_no = int(count_file.read_text())+1 if count_file.exists() else 1
    count_file.write_text(str(round_no))
    if round_no == 1:
        Path.cwd().joinpath("recovery-" + slug + ".pid").write_text(str(os.getpid()))
        tool("update",note=slug+"-pre")
        time.sleep(180)
        raise RuntimeError("recovery first run was not interrupted")
    tool("update",note=slug+"-resumed")
    tool("report",result=slug+" recovered")
elif title in ("Delivery implement", "Delivery review"):
    # #18 seeded-defect delivery: A commits calc.py (defect first,
    # corrected on the repair round; always defect in budget mode),
    # B read-only reviews the exact committed content. Manual git
    # objects: the slim worker image has no git binary.
    repo = Path("/delivery")
    def head_sha():
        ref = (repo/".git/HEAD").read_text().strip().split(" ",1)[1]
        return (repo/".git"/ref).read_text().strip(), ref
    def git_obj(kind, payload):
        raw = kind.encode()+b" "+str(len(payload)).encode()+b"\\0"+payload
        sha = hashlib.sha1(raw).hexdigest()
        obj = repo/".git/objects"/sha[:2]/sha[2:]
        obj.parent.mkdir(parents=True, exist_ok=True)
        if not obj.exists(): obj.write_bytes(zlib.compress(raw))
        return sha
    if title == "Delivery implement":
        mode = mission.get("brief","").split("MODE=")[1].split()[0]
        count_file = Path.cwd()/("delivery-count-"+mode)
        round_no = int(count_file.read_text())+1 if count_file.exists() else 1
        count_file.write_text(str(round_no))
        defect = mode == "budget" or round_no == 1
        body = "def add(a, b):\\n    return a "+("-" if defect else "+")+" b\\n"
        (repo/"calc.py").write_text(body)
        entries = []
        for name in ("README.md", "calc.py"):
            blob = git_obj("blob", (repo/name).read_bytes())
            entries.append(b"100644 "+name.encode()+b"\\0"+bytes.fromhex(blob))
        tree = git_obj("tree", b"".join(entries))
        parent, ref = head_sha()
        ident = b"Fixture <fixture@example.invalid> 1700000000 +0000"
        commit = git_obj("commit", b"tree "+tree.encode()+b"\\nparent "+parent.encode()
            +b"\\nauthor "+ident+b"\\ncommitter "+ident+b"\\n\\ndelivery round\\n")
        (repo/".git"/ref).write_text(commit+"\\n")
        tool("report", result=json.dumps({"commit_sha": commit,
            "evidence": "calc.py committed round "+str(round_no)}))
    else:
        sha, _ = head_sha()
        ok = "return a + b" in (repo/"calc.py").read_text()
        tool("report", result=json.dumps({"commit_sha": sha,
            "verdict": "approve" if ok else "request_changes",
            "evidence": "calc.py inspected at exact commit; add() "
                + ("correct" if ok else "subtracts instead of adding")}))
else:
    raise RuntimeError("Unexpected mission")
print("Ordinary stdout must never become a mission report")
'''


def check(value, message):
    if not value:
        raise RuntimeError(message)


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return str(s.getsockname()[1])


def eventually(ready, seconds=20):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if ready():
            return
        time.sleep(.15)
    raise TimeoutError("Timed out waiting for " + ready.__name__)


SCRIPTED_MODEL = "scripted-free"
ARTIFACT = "review-artifact.txt"
ARTIFACT_BYTES = b"review artifact: exact revision checked\n"


def _one_run(api, session_id, agent, task_id):
    detail = api("sessions/" + session_id)
    session, runs = detail["session"], detail["runs"]
    check(session["agent_id"] == agent and session["task_id"] == task_id,
          f"desk session {session_id} is not {agent} on mission {task_id}")
    check(session["model"] == SCRIPTED_MODEL,
          f"authorized model receipt missing on session {session_id}")
    check(len(runs) == 1 and runs[0].get("outcome") == "ok"
          and runs[0].get("exit_code") == 0
          and runs[0].get("task_id") == task_id
          and runs[0].get("resolved_model") == SCRIPTED_MODEL,
          f"expected exactly one clean scripted run for {session_id}: {runs}")
    return session, runs[0]


def verify_live_collaboration(api, task_id, artifact_path):
    """Desk-side #17 evidence for a finished Coordinate live mission.

    Correlates parent/child mission IDs, both session/run IDs, the
    three matching replies and B's artifact ref + mounted file hash.
    Exactly one run per session is what makes the exchange same-run:
    a wake-after-exit flow would show a second run on A (or B).
    """
    def settled():
        live = api("missions/" + str(task_id))
        if live["task"].get("result") != "review incorporated live":
            return False
        subs = live["subtasks"]
        if len(subs) != 1 or subs[0].get("result") != "review complete live":
            return False
        owners = [live["task"].get("owner_session"), subs[0].get("owner_session")]
        if not all(owners):
            return False
        return all(api("sessions/" + o)["runs"]
                   and api("sessions/" + o)["runs"][-1].get("outcome")
                   for o in owners)
    eventually(settled, 90)
    # A spurious mail/subtask wake would launch within a dispatcher
    # tick or two; give it time to appear before asserting one run.
    time.sleep(3)
    live = api("missions/" + str(task_id))
    parent, child = live["task"], live["subtasks"][0]
    a_session, b_session = parent["owner_session"], child["owner_session"]
    check(parent["agent_id"] == "implementer" and parent["parent_id"] is None
          and parent["created_by"] == "operator"
          and parent["requires_worker_tools"]
          and parent["note"] == "A received B question and result same run",
          "parent mission desk record mismatch")
    check(child["agent_id"] == "reviewer" and child["parent_id"] == task_id
          and child["created_by"] == a_session
          and child["requires_worker_tools"]
          and child["note"] == "B progress: checking candidate live"
          and child["refs"] == [{"kind": "file", "label": "Review artifact",
                                  "value": ARTIFACT}],
          "delegated mission desk record mismatch")
    check(a_session != b_session, "A and B share a session")
    a_view, a_run = _one_run(api, a_session, "implementer", task_id)
    b_view, b_run = _one_run(api, b_session, "reviewer", child["id"])
    check(a_view["tool"] != b_view["tool"], "A and B share a runtime")
    replies = {}
    for mail in live["messages"]:
        replies.setdefault(mail["subject"], mail)
    expected = {
        "Review request": (a_session, child["id"],
                           "Check the exact revision; ask if scope is unclear"),
        "Scope question": (b_session, task_id,
                           "Question: exact revision only?"),
        "Re: scope question": (a_session, child["id"],
                               "Answer: exact revision only"),
    }
    for subject, (sender, to_task, body) in expected.items():
        mail = replies.get(subject)
        check(mail and mail["from_session"] == sender
              and mail["to_task"] == to_task and mail["body"] == body,
              f"matching reply missing on desk: {subject}")
    desk = api("desk")
    desk_sessions = {s["id"]: s for s in desk["sessions"]}
    desk_tasks = {t["id"]: t for t in desk["tasks"]}
    for session_id, view in ((a_session, a_view), (b_session, b_view)):
        shown = desk_sessions.get(session_id)
        check(shown and shown["tool"] == view["tool"]
              and shown["model"] == SCRIPTED_MODEL
              and shown["task_id"] == view["task_id"],
              f"desk does not show session {session_id}")
    check(desk_tasks[task_id]["result"] == "review incorporated live"
          and desk_tasks[child["id"]]["refs"] == child["refs"],
          "desk does not show both missions and the artifact ref")
    data = Path(artifact_path).read_bytes()
    check(data == ARTIFACT_BYTES, "artifact bytes on B's workspace mismatch")
    return {
        "mission_ids": {"parent": task_id, "delegated": child["id"]},
        "session_ids": {"a": a_session, "b": b_session},
        "run_ids": {"a": a_run["id"], "b": b_run["id"]},
        "runs_per_session": 1,
        "message_ids": {s: replies[s]["id"] for s in expected},
        "artifact": {"ref": child["refs"][0],
                     "sha256": hashlib.sha256(data).hexdigest(),
                     "size_bytes": len(data)},
        "model_receipt": {
            "authorized_model": SCRIPTED_MODEL,
            "inference": "none: scripted fake CLI, no provider, no paid model",
            "runtime_ids": {"a": a_view["tool"], "b": b_view["tool"]}},
    }


def verify_direct_and_unsupported(api, workspace, machine_id, cli):
    """Ordinary direct dispatch, then dispatch-only preflight (#17).

    Direct: operator dispatches B with no parent/delegation. Unsupported:
    a relay runtime without worker tools must reject a mission (and a
    session) requiring in-session tools before launch: 409
    WORKER_TOOLS_REQUIRED, and no mission/session is created.
    """
    direct = api("missions", {"agent": "reviewer", "title": "Direct dispatch B",
                              "workspace": str(workspace),
                              "brief": "Operator dispatch, no delegation.",
                              "requires_worker_tools": True})["task"]

    def direct_done():
        live = api("missions/" + str(direct["id"]))["task"]
        owner = live.get("owner_session")
        return bool(owner and live.get("result") == "direct dispatch complete"
                    and api("sessions/" + owner)["runs"]
                    and api("sessions/" + owner)["runs"][-1].get("outcome"))
    eventually(direct_done, 90)
    live = api("missions/" + str(direct["id"]))["task"]
    check(live["parent_id"] is None and live["created_by"] == "operator"
          and live["agent_id"] == "reviewer",
          "direct dispatch was not an operator mission to B")
    _, direct_run = _one_run(api, live["owner_session"], "reviewer", direct["id"])

    runtime = api("runtimes", {"name": "DispatchOnly", "driver": "relay",
                               "config": {"machine_id": machine_id,
                                          "worker_tools": False,
                                          "cli": cli}})["runtime"]
    check(runtime["capabilities"]["worker_tools"] is False
          and runtime["capabilities"]["dispatch_only"] is True,
          "dispatch-only runtime does not report dispatch_only")
    api("agents", {"name": "DispatchOnly", "tool": runtime["id"],
                   "model": SCRIPTED_MODEL, "permissions": "guarded",
                   "instructions": "Inspect only this project."})
    rejections = {}
    for label, path, body in (
            ("mission", "missions",
             {"agent": "dispatchonly", "title": "Unsupported tools assignment",
              "workspace": str(workspace), "brief": "Needs in-session tools.",
              "requires_worker_tools": True}),
            ("session", "sessions",
             {"agent": "dispatchonly", "tool": runtime["id"],
              "prompt": "Needs in-session tools.",
              "workspace": str(workspace), "requires_worker_tools": True})):
        try:
            api(path, body)
        except RuntimeError as exc:
            check("409" in str(exc) and "WORKER_TOOLS_REQUIRED" in str(exc),
                  f"{label} rejection is not the preflight conflict: {exc}")
            rejections[label] = "409 WORKER_TOOLS_REQUIRED"
        else:
            raise RuntimeError(f"unsupported {label} assignment was accepted")
    desk = api("desk")
    check(not any(t.get("title") == "Unsupported tools assignment"
                  for t in desk["tasks"]),
          "rejected mission was created anyway")
    check(not any(s.get("agent_id") == "dispatchonly" for s in desk["sessions"]),
          "rejected assignment launched a session")
    return {
        "direct_dispatch": {"mission_id": direct["id"],
                            "session_id": live["owner_session"],
                            "run_id": direct_run["id"], "parent_id": None},
        "unsupported_assignment": {"runtime_id": runtime["id"],
                                   "rejections": rejections,
                                   "mission_created": False,
                                   "session_launched": False},
    }


def exercise(binaries, folder, stack, extra=None):
    main, relay = binaries / "krino", binaries / "krino-relay"
    desk = folder / "state"
    work = folder / "project"
    work.mkdir()
    env = dict(HOME=str(folder), PATH=os.environ["PATH"], NO_PROXY="127.0.0.1,localhost")
    client = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def launch(cmd, environment):
        proc = subprocess.Popen(cmd, env=environment, cwd=folder, stdout=subprocess.DEVNULL)
        def stop():
            proc.terminate()
            proc.wait(timeout=10)
        stack.callback(stop)
        return proc

    def api(path, data=None):
        token = (desk / "operator.token").read_text().strip()
        req = urllib.request.Request(origin + "/api/" + path, None if data is None else json.dumps(data).encode(),
                                     headers={"Content-Type": "application/json", "Authorization": "Bearer " + token})
        try:
            with client.open(req, timeout=15) as response:
                return json.load(response)
        except urllib.error.HTTPError as exc:
            raise RuntimeError(f"{path}: {exc.code} {exc.read()[:350]}") from None

    worker = folder / "worker.py"
    worker.write_text(CHILD)
    worker.chmod(0o700)
    for label in ("a", "b"):
        root = folder / ("relay-" + label)
        (folder / ("work-" + label)).mkdir()
        remote = dict(HOME=str(root), PATH=env["PATH"], NO_PROXY=env["NO_PROXY"])
        if extra:
            remote.update(extra)
        output = subprocess.check_output([relay, "key", "--state", root, "--label", "desk"], env=remote, text=True)
        secret = "WORKER_" + label.upper()
        env[secret] = next(s for s in output.splitlines() if s.startswith("krino_relay_"))
        tls_port = port()
        launch([relay, "serve", "--tls", "--port", tls_port, "--state", root], remote)
        cert = root / "tls/cert.pem"
        eventually(cert.exists)
        subprocess.run([main, "machine", "--state", desk, "--name", "box-" + label,
                        "--url", "https://127.0.0.1:" + tls_port, "--tls-cert", cert,
                        "--secret-env", secret], env=env, check=True, stdout=subprocess.DEVNULL)
    desk_port = port()
    origin = "http://127.0.0.1:" + desk_port
    server = launch([main, "serve", "--state", desk, "--port", desk_port], env)
    def ready():
        check(server.poll() is None, "Desk exited")
        try:
            return api("health")["ok"]
        except OSError:
            return False
    eventually(ready)
    api("onboarding/apply", {"primary_runtime": {"template": "copilot", "name": "Local",
                             "executable": str(binaries / "examples/fake_agent")}, "starters": []})
    for label, role in (("a", "Implementer"), ("b", "Reviewer")):
        rt = api("runtimes", {"name": "Worker" + label, "driver": "relay",
                 "config": {"machine_id": "box-" + label, "worker_tools": True, "cli": str(worker),
                            "default_workdir": str(folder / ("work-" + label))}})["runtime"]["id"]
        probe = api("runtimes/" + rt + "/test", {})
        check(probe["ok"] and probe["probe"]["worker_tools"], "No worker tools on " + label)
        api("agents", {"name": role, "tool": rt, "model": SCRIPTED_MODEL,
                       "permissions": "guarded", "instructions": "Inspect only this project."})
    task = api("missions", {"agent": "implementer", "title": "Coordinate live",
               "workspace": str(work), "brief": "Delegate the review live.",
               "requires_worker_tools": True})["task"]
    try:
        evidence = verify_live_collaboration(
            api, task["id"], folder / "work-b" / ARTIFACT)
    except (TimeoutError, RuntimeError):
        status = api("missions/" + str(task["id"]))
        for row in [status["task"], *status["subtasks"]]:
            print({k: row.get(k) for k in ("title", "status", "note", "result", "owner_session")})
            if row.get("owner_session"):
                detail = api("sessions/" + row["owner_session"])
                print(str(detail["output"])[-450:], [r.get("outcome") for r in detail["runs"]])
        raise
    evidence.update(verify_direct_and_unsupported(
        api, work, "box-b", str(worker)))
    print(json.dumps({"collaboration_17": evidence}, indent=2))
    print("PASS two paired TLS workers, same-run question/result, desk "
          "sessions/replies/artifact, direct dispatch, dispatch-only "
          "preflight rejection (scripted-free, no inference)")
    return api, work


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        exercise(parser.parse_args().bin_dir.resolve(), Path(tmp), stack)
