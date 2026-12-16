"""Two TLS relays and a desk on loopback. No provider, operator writes or network services."""
import argparse
from contextlib import ExitStack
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
# Fake relay CLI. Collaboration titles prove scoped delegation (#13);
# Scope titles prove grant scope/expiry/revocation (#16) through the
# normal worker interface only.
import json, os, sys, time, urllib.error, urllib.request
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
def tool(name, **args):
    data = rpc("tools/call", dict(name=name, arguments=args))
    if data["isError"]: raise RuntimeError(data["content"][0]["text"])
    return data["content"][0]["text"]
def denied(name, **args):
    data = rpc("tools/call", dict(name=name, arguments=args))
    if not data["isError"]: raise RuntimeError("expected denial: "+name)
    return data["content"][0]["text"]
mission = json.loads(tool("state"))["mission"]
title = mission["title"]
if title == "Coordinate":
    if mission.get("subtasks"):
        if "review complete" not in str(mission["subtasks"]): raise RuntimeError("Missing independent result")
        tool("report",result="review incorporated")
    else:
        tool("update",note="Sending candidate")
        made=json.loads(tool("delegate",missions=[dict(title="Check candidate",agent="reviewer",brief="Inspect revision")]))
        tool("message",to=made["created"][0]["code"],subject="Review",body="Check the exact revision")
elif title == "Check candidate":
    if Path.cwd().name != "work-b": raise RuntimeError("Wrong reviewer host")
    tool("report",result="review complete")
elif title == "Scope other B":
    tool("update",note="other project granted ok")
    tool("report",result="other project complete")
elif title == "Scope control B":
    tool("update",note="control granted ok")
    tool("report",result="control complete")
elif title in ("Scope expiry A", "Scope revoke A"):
    kind = "expiry" if "expiry" in title else "revoke"
    tool("update",note=kind+"-pre")
    time.sleep(45)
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
        api("agents", {"name": role, "tool": rt, "permissions": "guarded", "instructions": "Inspect only this project."})
    task = api("missions", {"agent": "implementer", "title": "Coordinate", "workspace": str(work),
               "brief": "Delegate the review.", "requires_worker_tools": True})["task"]
    path = "missions/" + str(task["id"])
    def finished():
        live = api(path)["task"]
        if live.get("result") != "review incorporated":
            return False
        runs = api("sessions/" + live["owner_session"])["runs"]
        return len(runs) == 2 and all(r.get("outcome") == "ok" for r in runs)
    try:
        eventually(finished, 55)
    except TimeoutError:
        status = api(path)
        for row in [status["task"], *status["subtasks"]]:
            print({k: row.get(k) for k in ("title", "status", "note", "result", "owner_session")})
            if row.get("owner_session"):
                detail = api("sessions/" + row["owner_session"])
                print(str(detail["output"])[-450:], [r.get("outcome") for r in detail["runs"]])
        raise
    found = api(path)
    check(len(found["subtasks"]) == 1, "duplicate or missing delegation")
    child = api("missions/" + str(found["subtasks"][0]["id"]))
    check(child["task"]["agent_id"] == "reviewer" and child["task"]["result"] == "review complete",
          "review attribution or result missing")
    runs = api("sessions/" + child["task"]["owner_session"])["runs"]
    check(len(runs) == 1 and runs[0]["outcome"] == "ok", "expected one clean reviewer exit")
    check("Check the exact revision" in str(child["messages"]), "no durable message")
    print("PASS two paired TLS workers, scoped delegation, durable message and explicit result after wake")
    return api, work


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        exercise(parser.parse_args().bin_dir.resolve(), Path(tmp), stack)
