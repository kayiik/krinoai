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
import json, os, sys, urllib.request
from pathlib import Path
sys.stdin.readline()
client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
def tool(name, **args):
    body = dict(id=1, jsonrpc="2.0", method="tools/call", params=dict(name=name, arguments=args))
    req = urllib.request.Request(os.environ["KRINO_MCP_URL"], json.dumps(body).encode(), headers={
        "Content-Type":"application/json", "Authorization":"Bearer "+os.environ["KRINO_MCP_TOKEN"]})
    with client.open(req,timeout=15) as res:
        data=json.load(res)["result"]
    if data["isError"]: raise RuntimeError(data["content"][0]["text"])
    return data["content"][0]["text"]
mission = json.loads(tool("state"))["mission"]
if mission["title"] == "Coordinate":
    if mission.get("subtasks"):
        if "review complete" not in str(mission["subtasks"]): raise RuntimeError("Missing independent result")
        tool("report",result="review incorporated")
    else:
        tool("update",note="Sending candidate")
        made=json.loads(tool("delegate",missions=[dict(title="Check candidate",agent="reviewer",brief="Inspect revision")]))
        tool("message",to=made["created"][0]["code"],subject="Review",body="Check the exact revision")
elif mission["title"] == "Check candidate":
    if Path.cwd().name != "work-b": raise RuntimeError("Wrong reviewer host")
    tool("report",result="review complete")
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
