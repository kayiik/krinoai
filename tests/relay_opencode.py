"""Offline acceptance test for an installed OpenCode 2.x CLI on a TLS relay.

Exercise model tool discovery and a full MCP round trip with an in-process,
scripted model. An ordinary assistant reply alone cannot satisfy the test.
"""
import argparse
from contextlib import ExitStack
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import secrets
import tempfile
import threading
import time

from relay_collaboration import check, eventually, exercise


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"object":"list","data":[{"id":"pilot","object":"model"}]}')

    def do_POST(self):
        data = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        names = {t["function"]["name"] for t in data.get("tools", []) if "function" in t}
        self.server.seen.update(names)
        replies = [m for m in data["messages"] if m["role"] == "tool"]
        chunks = [{"role": "assistant"}]
        reason = "stop"
        if not replies and "krino_state" in names:
            name, args = "krino_state", {}
        elif (len(replies) == 1 and "krino_report" in names
              and self.server.nonce in str(replies[0]["content"])):
            self.server.saw_state = True
            name, args = "krino_report", {"result": "Verified by MCP " + self.server.nonce}
        else:
            name = None
            chunks.append({"content": "End of turn. This text is not evidence."})
        if name:
            reason = "tool_calls"
            chunks.append({"tool_calls": [{"index": 0, "id": "call_" + name, "type": "function",
                           "function": {"name": name, "arguments": json.dumps(args)}}]})
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for delta in [*chunks, {}]:
            event = {"id": "chatcmpl-pilot", "created": int(time.time()), "model": "pilot",
                     "object": "chat.completion.chunk",
                     "choices": [{"index": 0, "delta": delta, "finish_reason": None if delta else reason}]}
            self.wfile.write(("data: " + json.dumps(event) + "\n\n").encode())
        self.wfile.write(b"data: [DONE]\n\n")


def run(binaries, opencode, root, stack):
    model = ThreadingHTTPServer(("127.0.0.1", 0), Model)
    stack.callback(model.server_close)
    stack.callback(model.shutdown)
    model.nonce = secrets.token_hex(10)
    model.saw_state = False
    model.seen = set()
    threading.Thread(target=model.serve_forever, daemon=True).start()
    provider = {"npm": "@ai-sdk/openai-compatible", "name": "Local",
                "options": {"baseURL": f"http://127.0.0.1:{model.server_port}/v1", "apiKey": "local"},
                "models": {"pilot": {"name": "pilot", "tool_call": True}}}
    api, workspace = exercise(binaries, root, stack, {
        "OPENCODE_CONFIG_CONTENT": json.dumps({"provider": {"localtest": provider}}),
        "OPENCODE_DISABLE_MODELS_FETCH": "1"})
    rt = api("runtimes", {"name": "Native", "driver": "relay", "config": {
        "machine_id": "box-a", "worker_tools": True, "cli": str(opencode), "adapter": "opencode",
        "default_workdir": str(root / "work-a")}})["runtime"]["id"]
    api("agents", {"name": "Native", "tool": rt, "model": "localtest/pilot",
                   "permissions": "read-only", "instructions": "Use the mission tools."})
    task = api("missions", {"agent": "native", "title": "Verify " + model.nonce,
               "workspace": str(workspace), "brief": "Inspect only.", "requires_worker_tools": True})["task"]
    def done():
        live = api("missions/" + str(task["id"]))["task"]
        if not live.get("owner_session"):
            return False
        history = api("sessions/" + live["owner_session"])["runs"]
        return history and history[-1].get("outcome")
    try:
        eventually(done, 35)
    finally:
        outcome = api("missions/" + str(task["id"]))["task"]
        print("Worker capabilities:", sorted(model.seen))
        print("Mission:", outcome["status"], outcome.get("note"))
        if outcome.get("owner_session"):
            session = api("sessions/" + outcome["owner_session"])
            print("Turn status:", session["session"]["state"], [r.get("outcome") for r in session["runs"]])
    check(outcome["status"] == "done" and len(session["runs"]) == 1
          and session["runs"][0]["outcome"] == "ok" and session["runs"][0]["exit_code"] == 0,
          "Expected an explicit result and a successful CLI exit")
    check(model.saw_state, "Provider did not see real mission state from the tool")
    check(not {"krino_api", "krino_start_session", "krino_create_session", "bash", "edit",
               "write", "webfetch", "task"} & model.seen, "unapproved tools on read-only worker")
    check(outcome["result"] == "Verified by MCP " + model.nonce, "Explicit MCP report missing")
    print("PASS OpenCode CLI, native MCP state, explicit report via TLS, scripted provider")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    parser.add_argument("--opencode", required=True, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        run(args.bin_dir.resolve(), args.opencode.resolve(), Path(tmp), stack)
