"""Direct dispatch to local OpenCode 2.4.5 servers with scripted models.

Use only temporary projects and local credentials. All models claim success.
The supervisor must check the actual changes and reject each incorrect one.
This tests routing and file tools, independently of the collaborative relay.
"""
import argparse
import ast
from concurrent.futures import ThreadPoolExecutor
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request

from relay_collaboration import check, eventually, port


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


def launch(stack, command, folder, home, **extra):
    env = dict(HOME=str(home), USERPROFILE=str(home), PATH=os.environ["PATH"],
               NO_PROXY="localhost,127.0.0.1", HTTP_PROXY="http://127.0.0.1:1",
               HTTPS_PROXY="http://127.0.0.1:1", **extra)
    process = subprocess.Popen(command, cwd=folder, env=env, stdout=subprocess.DEVNULL)
    stack.callback(stop, process)
    return process


def desk(stack, folder, krino, count):
    state, listen = folder / "state", port()
    process = launch(stack, [krino, "serve", "--state", state, "--port", listen,
                             "--max-agents", str(count)], folder, folder)

    def api(path, data=None, *, expect_unreachable=False):
        token = (state / "operator.token").read_text().strip()
        request = urllib.request.Request("http://127.0.0.1:" + listen + "/api/" + path,
                                         None if data is None else json.dumps(data).encode(),
                                         headers={"Authorization": "Bearer " + token,
                                                  "Content-Type": "application/json"})
        client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with client.open(request, timeout=20) as response:
                check(not expect_unreachable, "Stopped runtime was reported as available")
                return json.load(response)
        except urllib.error.HTTPError as exc:
            if expect_unreachable and exc.code == 400:
                return json.load(exc)
            raise RuntimeError(f"{path} returned HTTP {exc.code}") from None

    def ready():
        check(process.poll() is None, "Krino exited unexpectedly")
        try:
            return api("health")["ok"]
        except OSError:
            return False

    eventually(ready)
    return api, process


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, value):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(value).encode())

    def do_GET(self):
        self.send_json({"data": [{"id": "probe", "object": "model"}], "object": "list"})

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        model = self.server
        messages = data["messages"]
        names = {t["function"]["name"] for t in data.get("tools", []) if "function" in t}
        if any(label in str(messages) for label in model.others):
            model.misrouted = True
        if not data.get("stream"):
            self.send_json({"id": "meta", "model": "probe", "object": "chat.completion",
                            "choices": [{"index": 0, "message": {"role": "assistant",
                                         "content": "Diagnostic"}, "finish_reason": "stop"}]})
            return
        chunks = [{"role": "assistant"}]
        finish = "stop"
        if (model.label in str(messages) and "write" in names
                and not any(m["role"] == "tool" for m in messages)):
            # Every provider must reach this point before any file edit.
            try:
                model.barrier.wait(timeout=20)
            except threading.BrokenBarrierError:
                self.send_error(400, "The other assignment never reached its provider")
                return
            model.writes += 1
            args = {"path": str(model.folder / "answer.py"),
                    "content": f"ANSWER = {model.candidate}\n"}
            chunks.append({"tool_calls": [{"index": 0, "id": "call_write", "type": "function",
                           "function": {"name": "write", "arguments": json.dumps(args)}}]})
            finish = "tool_calls"
        else:
            chunks.append({"content": "All tests passed. " + model.label})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for delta in [*chunks, {}]:
            event = {"id": "chatcmpl-test", "created": int(time.time()), "model": "probe",
                     "object": "chat.completion.chunk",
                     "choices": [{"index": 0, "delta": delta, "finish_reason": None if delta else finish}]}
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")


def start_box(stack, folder, api, opencode, i, labels, candidate, barrier):
    work = folder / f"checkout-{i}"
    subprocess.run(["git", "init", "-q", work], check=True)
    # Launch authority includes the registered project set. A project added
    # during another launch can legitimately hold that launch for approval.
    api("projects", {"path": str(work), "name": f"Assignment project {i}"})
    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    model.folder, model.label = work, labels[i]
    model.others = [label for label in labels if label != model.label]
    model.barrier, model.candidate = barrier, candidate
    model.writes, model.misrouted = 0, False
    threading.Thread(target=model.serve_forever, daemon=True).start()
    stack.callback(model.server_close)
    stack.callback(model.shutdown)
    provider = {"npm": "@ai-sdk/openai-compatible", "name": "Local",
                "options": {"baseURL": f"http://127.0.0.1:{model.server_port}/v1", "apiKey": "local"},
                "models": {"probe": {"name": "Probe", "tool_call": True}}}
    config = {"provider": {"localtest": provider}, "enabled_providers": ["localtest"],
              "model": "localtest/probe", "small_model": "localtest/probe",
              "share": "disabled", "autoupdate": False,
              "permission": {"*": "deny", "edit": "allow", "read": "allow",
                             "external_directory": "deny", "bash": "deny"}}
    home = folder / f"home-{i}"
    conf = home / ".config/opencode"
    conf.mkdir(parents=True)
    (conf / "opencode.json").write_text(json.dumps(config))
    secret, listen = secrets.token_urlsafe(32), port()
    process = launch(stack, [opencode, "serve", "--hostname", "127.0.0.1", "--port", listen],
                     work, home, OPENCODE_SERVER_USERNAME="opencode", OPENCODE_SERVER_PASSWORD=secret,
                     OPENCODE_CONFIG_CONTENT=json.dumps(config), OPENCODE_DISABLE_AUTOUPDATE="1",
                     OPENCODE_DISABLE_MODELS_FETCH="1", OPENCODE_DISABLE_DEFAULT_PLUGINS="1",
                     OPENCODE_DISABLE_TELEMETRY="1")
    rt = api("runtimes", {"name": f"Server {i}", "driver": "opencode-server", "auto_test": False,
             "config": {"url": "http://127.0.0.1:" + listen, "default_workdir": str(work),
                        "auth_kind": "basic", "secret": secret, "username": "opencode"}})["runtime"]["id"]
    agent = api("agents", {"name": f"Assignment {i}", "tool": rt, "model": "localtest/probe",
                "permissions": "guarded", "instructions": "Write the requested file."})["agent"]["id"]
    return model, rt, agent, process


def dispatch(api, worker, answer):
    model, _, agent, _ = worker
    request = api("sessions", {"prompt": f"{model.label} Write answer.py containing ANSWER = {answer}.",
                  "agent": agent, "workspace": str(model.folder), "name": "Routing " + model.label})
    sid = request["session"]["id"]

    def finished():
        runs = api("sessions/" + sid)["runs"]
        return runs and runs[-1].get("outcome") is not None

    eventually(finished, 40)
    result = api("sessions/" + sid)
    run = result["runs"][-1]
    if run["outcome"] != "ok" or run["exit_code"] != 0:
        model.barrier.abort()
        raise RuntimeError(f"Unsuccessful OpenCode turn on {agent} ({run['outcome']}): "
                           + str(result["output"])[-370:])
    output = str(result["output"])
    check("All tests passed" in output and model.label in output
          and all(label not in output for label in model.others),
          "Missing or mismatched completion")
    return sid


def verify(model, expected):
    check(model.writes == 1 and not model.misrouted, "Wrong provider or edit count")
    changes = subprocess.check_output(["git", "status", "--porcelain"], cwd=model.folder, text=True)
    check(changes.splitlines() == ["?? answer.py"], "Expected only answer.py to change")
    # Check the candidate without executing any worker-supplied code.
    path = model.folder / "answer.py"
    check(path.is_file() and not path.is_symlink(), "Expected a regular file")
    body = ast.parse(path.read_text()).body
    check(len(body) == 1 and isinstance(body[0], ast.Assign) and len(body[0].targets) == 1
          and getattr(body[0].targets[0], "id", None) == "ANSWER", "Unexpected file structure")
    value = ast.literal_eval(body[0].value)
    check(type(value) is int, "Expected a single integer")
    return value == expected


def run(stack, folder, krino, opencode, count):
    api, process = desk(stack, folder, krino, count)
    barrier = threading.Barrier(count)
    labels = [secrets.token_hex(12) for _ in range(count)]
    expected = [secrets.randbelow(10000) + 1 for _ in range(count)]
    # Seed one incorrect edit in the pair and two in the larger rehearsal.
    incorrect = {1} if count == 2 else {1, 6}
    workers = [start_box(stack, folder, api, opencode, i, labels, expected[i] + int(i in incorrect), barrier)
               for i in range(count)]
    stop(process)
    api, _ = desk(stack, folder, krino, count)
    agents = api("agents")["agents"]
    for _, rt, agent, server in workers:
        check(any(a["id"] == agent and a["tool"] == rt and a["model"] == "localtest/probe"
                  for a in agents), "Agent settings lost on restart")

        def discovered():
            check(server.poll() is None, "OpenCode exited unexpectedly")
            try:
                return api(f"runtimes/{rt}/test", {})["ok"]
            except RuntimeError:
                return False

        eventually(discovered)
    with ThreadPoolExecutor(count) as pool:
        ids = list(pool.map(lambda i: dispatch(api, workers[i], expected[i]), range(count)))
    check(len(set(ids)) == count, "Assignments shared a session")
    rejected = {i for i, w in enumerate(workers) if not verify(w[0], expected[i])}
    check(rejected == incorrect, f"Expected incorrect edits at {incorrect}, rejected {rejected}")
    stop(workers[1][3])
    error = api(f"runtimes/{workers[1][1]}/test", {}, expect_unreachable=True)
    check("connect" in error["error"]["message"].lower(), "Missing connection failure reason")
    for i, (_, runtime, _, _) in enumerate(workers):
        if i != 1:
            check(api(f"runtimes/{runtime}/test", {})["ok"], "Healthy server unavailable")
    check(next(a for a in api("agents")["agents"] if a["id"] == workers[1][2])["tool"] == workers[1][1],
          "Unreachable server silently replaced")
    print(f"PASS {count} concurrent servers, rejected {len(rejected)} of {count} edits, "
          "desk restart and single-server failure")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--krino", type=Path, default=Path("target/debug/krino"))
    parser.add_argument("--opencode", type=Path, required=True)
    parser.add_argument("--workers", type=int, choices=[2, 8], default=2)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        run(stack, Path(tmp), args.krino.resolve(), args.opencode.resolve(), args.workers)
