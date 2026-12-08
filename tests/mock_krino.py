#!/usr/bin/env python3
"""Tiny standard-library stand-in for the Krino MCP server.

It exists only to validate the fake agent (examples/fake_agent.rs) before the real server exists:
it answers MCP JSON-RPC (initialize, notifications/initialized, tools/list, tools/call) with canned
results. It does not model Krino's behaviour; the journeys in tests/journeys.py need the real server.

    python tests\\mock_krino.py selftest --fake target\\debug\\examples\\fake_agent.exe [-v]
    python tests\\mock_krino.py serve [--port 7979]

`selftest` runs the fake agent against the mock in several scenarios and checks its JSONL output,
exit codes and memory file. `serve` keeps the mock running and writes an MCP config for manual runs.
"""

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse

QUESTION_SET = "qs_Mock123"
TOOLS = [
    "state", "start_session", "create_tasks", "claim_task", "update_task", "complete_task",
    "handoff_task", "claim", "release", "send_mail", "read_mail", "add_knowledge", "search_knowledge",
    "create_session", "list_sessions", "get_session", "get_session_output", "delete_session",
    "set_attention", "clear_attention", "list_schedules", "set_schedule", "remove_schedule",
    "get_workflow", "update_workflow", "publish_questions", "read_answers", "settle_questions",
    "withdraw_question",
    # Mock-only helpers.
    "echo", "fail",
]


class RpcError(Exception):
    def __init__(self, code, message):
        super().__init__(message)
        self.code = code


class MockKrino:
    """Canned tool answers, keyed by the bearer token (one token per fake session)."""

    def __init__(self):
        self.lock = threading.Lock()
        self.calls = []        # [(token, tool, arguments)]
        self.tasks = {}        # token -> task object that `state` returns
        self.pending = {}      # token -> operator messages for the next tool result
        self.claims = {}       # scope -> token
        self.workflows = {}    # token -> {"revision", "workflow", "mutations"}
        self.schedules = {}    # id -> schedule record

    def tool(self, token, name, args):
        with self.lock:
            self.calls.append((token, name, args))
            return self._tool(token, name, args or {})

    def calls_of(self, token, name=None):
        with self.lock:
            return [args for t, n, args in self.calls if t == token and (name is None or n == name)]

    def _json(self, token, value, error=False):
        messages = self.pending.pop(token, None)
        if messages and isinstance(value, dict):
            value = dict(value, operator_messages=[{"from": "operator", "text": m} for m in messages])
        return {"content": [{"type": "text", "text": json.dumps(value)}], "isError": error}

    def _text(self, token, text, error=False):
        for message in self.pending.pop(token, None) or []:
            text += f"\nMessage from operator: {message}"
        return {"content": [{"type": "text", "text": text}], "isError": error}

    def _tool(self, token, name, args):
        if name == "state":
            return self._json(token, {
                "you": {"session": token, "name": "mock session"},
                "task": self.tasks.get(token),
                "workspace": {"path": "C:/mock", "open_tasks": [], "sessions": [], "claims": [], "knowledge": []},
                "board": [], "inbox": [], "questions": [], "guidance": "mock guidance",
            })
        if name == "publish_questions":
            count = len(args.get("questions") or [])
            return self._text(token, f"Published question set {QUESTION_SET} (round 1, {count} questions). "
                                     "Stop now and end your turn; the operator's answers will resume you.")
        if name == "read_answers":
            return self._text(token, f"{args.get('setId')}: q1: PostgresDB\nq2 (own words): Call it Gamma-Ray")
        if name == "create_tasks":
            created = [{"id": 100 + i, "code": f"T-{100 + i}"} for i, _ in enumerate(args.get("tasks") or [])]
            return self._json(token, {"created": created})
        if name in ("complete_task", "update_task", "send_mail", "release", "clear_attention", "set_attention"):
            return self._json(token, {"ok": True, "tool": name})
        if name == "claim":
            scope = args.get("scope")
            holder = self.claims.setdefault(scope, token)
            if holder == token:
                return self._json(token, {"ok": True, "scope": scope})
            return self._json(token, {"ok": False, "held_by": holder})
        if name == "read_mail":
            return self._json(token, {"mail": [{"id": 1, "from": "someone", "subject": "heads-up", "body": "hi"}]})
        if name == "create_session":
            if args.get("schedule"):
                record = {"id": f"sch_{len(self.schedules) + 1}", "name": args.get("name"),
                          "prompt": args.get("prompt"), "schedule": args["schedule"], "enabled": True}
                self.schedules[record["id"]] = record
                return self._json(token, record)
            sid = str(uuid.uuid4())
            return self._json(token, {"id": sid, "name": args.get("name"), "status": "active",
                                      "link": f"http://127.0.0.1/#session={sid}"})
        if name == "list_schedules":
            return self._text(token, json.dumps(list(self.schedules.values())))
        if name == "remove_schedule":
            removed = self.schedules.pop(args.get("id"), None) is not None
            return self._json(token, {"ok": True, "removed": removed})
        if name == "update_workflow":
            state = self.workflows.setdefault(token, {"revision": 0, "workflow": None, "mutations": {}})
            mutation = args.get("mutationId")
            if mutation in state["mutations"]:
                return self._json(token, state["mutations"][mutation])
            if args.get("expectedRevision") != state["revision"]:
                return self._text(token, f"WORKFLOW_CONFLICT: expected revision {args.get('expectedRevision')} "
                                         f"but the workflow is at revision {state['revision']}", error=True)
            state["revision"] += 1
            state["workflow"] = args.get("workflow")
            state["mutations"][mutation] = {"revision": state["revision"], "workflow": state["workflow"]}
            return self._json(token, state["mutations"][mutation])
        if name == "get_workflow":
            state = self.workflows.get(token) or {"revision": 0, "workflow": None}
            return self._json(token, {"revision": state["revision"], "workflow": state["workflow"]})
        if name == "echo":
            return self._json(token, {"echo": args})
        if name == "fail":
            return self._text(token, "mock failure as requested", error=True)
        raise RpcError(-32602, f"Unknown tool: {name}")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    mock = None  # set by start_mock

    def log_message(self, *args):
        pass

    def _send(self, status, body=b"", content_type="application/json", headers=None):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        for key, value in (headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if urlparse(self.path).path == "/calls":
            with self.mock.lock:
                body = json.dumps(self.mock.calls).encode()
            return self._send(200, body)
        self._send(404, b'{"error":{"code":"not_found","message":"not found"}}')

    def do_POST(self):
        url = urlparse(self.path)
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length)
        if url.path != "/mcp":
            return self._send(404, b'{"error":{"code":"not_found","message":"not found"}}')
        auth = self.headers.get("Authorization") or ""
        if not auth.startswith("Bearer ") or not auth[7:].strip():
            return self._send(401, b'{"error":{"code":"unauthorized","message":"missing bearer token"}}')
        token = auth[7:].strip()
        try:
            message = json.loads(raw)
        except ValueError:
            return self._send(400, b'{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"parse error"}}')
        if "id" not in message:
            return self._send(202)  # notification
        reply = {"jsonrpc": "2.0", "id": message["id"]}
        headers = {}
        method, params = message.get("method"), message.get("params") or {}
        try:
            if method == "initialize":
                reply["result"] = {"protocolVersion": params.get("protocolVersion", "2025-06-18"),
                                   "capabilities": {"tools": {}},
                                   "serverInfo": {"name": "krino-mock", "version": "0"}}
                headers["Mcp-Session-Id"] = "mock-" + token
            elif method == "tools/list":
                reply["result"] = {"tools": [{"name": n, "description": f"mock {n}",
                                              "inputSchema": {"type": "object"}} for n in TOOLS]}
            elif method == "tools/call":
                if self.headers.get("Mcp-Session-Id") != "mock-" + token:
                    raise RpcError(-32600, "missing or wrong Mcp-Session-Id header")
                reply["result"] = self.mock.tool(token, params.get("name"), params.get("arguments"))
            else:
                raise RpcError(-32601, f"Method not found: {method}")
        except RpcError as error:
            reply.pop("result", None)
            reply["error"] = {"code": error.code, "message": str(error)}
        body = json.dumps(reply)
        if "sse=1" in (url.query or ""):
            return self._send(200, f"event: message\ndata: {body}\n\n".encode(), "text/event-stream", headers)
        self._send(200, body.encode(), "application/json", headers)


def start_mock(port=0):
    mock = MockKrino()
    handler = type("MockHandler", (Handler,), {"mock": mock})
    server = ThreadingHTTPServer(("127.0.0.1", port), handler)
    server.daemon_threads = True
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return mock, server


def write_config(directory, name, url, token):
    path = os.path.join(directory, name)
    config = {"mcpServers": {"krino": {"type": "http", "url": url,
                                        "headers": {"Authorization": f"Bearer {token}"}, "tools": ["*"]}}}
    with open(path, "w", encoding="utf-8") as handle:
        json.dump(config, handle)
    return path


def fake_line(turns):
    return "FAKE: " + json.dumps({"turns": turns}, separators=(",", ":"))


# ---------------------------------------------------------------------------------------------- selftest

class Check:
    def __init__(self, name):
        self.name, self.problems = name, []

    def that(self, condition, message):
        if not condition:
            self.problems.append(message)
        return condition


class FakeRun:
    def __init__(self, returncode, stdout, stderr):
        self.returncode, self.stdout, self.stderr = returncode, stdout, stderr
        self.events, self.bad_lines = [], []
        for line in stdout.splitlines():
            if not line.strip():
                continue
            try:
                self.events.append(json.loads(line))
            except ValueError:
                self.bad_lines.append(line)

    def types(self):
        return [e.get("type") for e in self.events]

    def says(self):
        return [e["data"]["content"] for e in self.events
                if e.get("type") == "assistant.message" and e["data"].get("content")]

    def tools(self):
        """[(toolName, success, content)] pairing tool.execution_start with its completion."""
        starts = {e["data"]["toolCallId"]: e["data"] for e in self.events if e.get("type") == "tool.execution_start"}
        out = []
        for e in self.events:
            if e.get("type") == "tool.execution_complete":
                start = starts.get(e["data"]["toolCallId"], {})
                out.append((start.get("toolName"), e["data"].get("success"), e["data"].get("result", {}).get("content")))
        return out


class SelfTest:
    def __init__(self, fake, verbose):
        self.fake, self.verbose = fake, verbose
        self.root = tempfile.mkdtemp(prefix="krino-fake-selftest-")
        self.home = os.path.join(self.root, "fake-home")
        self.work = os.path.join(self.root, "workspace")
        os.makedirs(self.home)
        os.makedirs(self.work)
        self.mock, self.server = start_mock()
        self.base = f"http://127.0.0.1:{self.server.server_address[1]}/mcp"
        self.results = []
        self.excerpt = None

    def config(self, token, url=None):
        return write_config(self.root, f"mcp-{token}.json", url or self.base, token)

    def run(self, session, prompt, config, extra=(), launcher=False, env=None, with_prompt=True):
        argv = [self.fake] + (["copilot"] if launcher else []) + ["--session-id", session]
        if with_prompt:
            argv += ["-p", prompt]
        argv += ["--output-format", "json", "--no-auto-update", "--no-ask-user", "-C", self.work,
                 "--additional-mcp-config", "@" + config] + list(extra)
        environment = dict(os.environ, KRINO_FAKE_HOME=self.home)
        environment.update(env or {})
        done = subprocess.run(argv, capture_output=True, text=True, encoding="utf-8", env=environment, timeout=120)
        run = FakeRun(done.returncode, done.stdout, done.stderr)
        if self.verbose:
            print(f"--- {session} exit={run.returncode}\n{done.stdout}{done.stderr}")
        return run

    def memory(self, session):
        with open(os.path.join(self.home, session + ".json"), encoding="utf-8") as handle:
            return json.load(handle)

    def shape(self, check, run, prompt, resume=False):
        """Checks that hold for every scripted run."""
        check.that(not run.bad_lines, f"non-JSON stdout lines: {run.bad_lines[:2]}")
        check.that(bool(run.events), "no JSONL output")
        if not run.events:
            return
        first, last = run.events[0], run.events[-1]
        check.that(first.get("type") == ("session.resume" if resume else "session.start"),
                   f"first event is {first.get('type')}")
        check.that(first.get("data", {}).get("context", {}).get("cwd") == self.work, "session cwd is not -C")
        check.that(last.get("type") == "result" and last.get("exitCode") == run.returncode,
                   f"last line {last} does not report exit code {run.returncode}")
        check.that("premiumRequests" in last.get("usage", {}), "result has no usage.premiumRequests")
        for event in run.events[:-1]:
            if not all(k in event for k in ("type", "data", "id", "timestamp")):
                check.that(False, f"event lacks type/data/id/timestamp: {event}")
                break
        user = [e for e in run.events if e.get("type") == "user.message"]
        check.that(len(user) == 1 and user[0]["data"].get("content") == prompt, "user.message is not the prompt")
        for kind in ("assistant.turn_start", "assistant.turn_end"):
            check.that(kind in run.types(), f"no {kind}")
        tools = run.tools()
        check.that(bool(tools) and tools[0][0] == "krino-state", f"first tool call is not krino-state: {tools[:1]}")

    def scenario(self, name, body):
        check = Check(name)
        try:
            body(check)
        except Exception as error:  # noqa: BLE001 - report every failure
            check.problems.append(f"{type(error).__name__}: {error}")
        self.results.append(check)
        status = "PASS" if not check.problems else "FAIL"
        print(f"{status} {name}")
        for problem in check.problems:
            print(f"     - {problem}")

    # Scenarios ---------------------------------------------------------------------------------------

    def start_and_resume(self, check):
        token, session = "tok-plain", str(uuid.uuid4())
        config = self.config(token)
        prompt = "Please plan.\n" + fake_line([
            [{"call": "publish_questions", "args": {"title": "Two decisions", "questions": [
                {"id": "q1", "headline": "Storage?", "choices": [{"id": "sqlite", "label": "SQLite", "recommended": True},
                                                                  {"id": "postgres", "label": "PostgresDB"}]},
                {"id": "q2", "headline": "Name?"}]}, "save": "qs"},
             {"say": "published $LAST.setId"},
             {"say_env": True},
             {"call": "claim", "args": {"scope": "src/"}},
             {"say": "claim ok=$LAST.ok"}],
            [{"say": "ANSWERS-PROMPT: $PROMPT"},
             {"call": "read_answers", "args": {"setId": "$SAVED.qs.setId"}},
             {"say": "READ: $LAST"},
             {"exit": 7}],
        ])
        extra = ["--name", "alpha", "--model", "m-test", "--allow-all-tools", "--allow-all-urls",
                 "--deny-tool", "shell(git push)", "--deny-tool", "shell(gh pr)", "--weird-switch",
                 "--max-ai-credits", "5", "--reasoning-effort", "high"]
        first = self.run(session, prompt, config, extra, launcher=True, env={"CUSTOM_LOOP_KEY": "demo"})
        self.excerpt = first.stdout
        check.that(first.returncode == 0, f"start exit code {first.returncode}: {first.stderr}")
        self.shape(check, first, prompt)
        names = [t[0] for t in first.tools()]
        check.that(names == ["krino-state", "krino-publish_questions", "krino-claim"], f"tool calls {names}")
        says = first.says()
        check.that(f"published {QUESTION_SET}" in says, f"$LAST.setId not resolved: {says}")
        check.that(any("CUSTOM_LOOP_KEY=demo" in s for s in says), "say_env lacks CUSTOM_LOOP_KEY=demo")
        check.that("claim ok=true" in says, f"$LAST.ok not resolved: {says}")
        check.that(first.types()[-3:] == ["assistant.turn_end", "assistant.idle", "result"], f"ending {first.types()[-3:]}")
        start = [e for e in first.events if e["type"] == "tool.execution_start"][1]["data"]
        check.that(start.get("toolTitle") == "publish_questions" and start.get("arguments", {}).get("title") == "Two decisions",
                   f"tool.execution_start shape: {start}")
        memory = self.memory(session)
        check.that(memory.get("turns") == 1 and len(memory.get("prompts", [])) == 1, "memory turn counter after start")
        run0 = memory["runs"][0]
        check.that(run0.get("resume") is False and run0.get("launcher") == "copilot", "memory run 0 resume/launcher")
        check.that(run0.get("name") == "alpha" and run0.get("model") == "m-test", "memory name/model")
        permissions = run0.get("permissions", {})
        check.that(permissions.get("allowAllTools") and permissions.get("denyTools") == ["shell(git push)", "shell(gh pr)"],
                   f"memory permissions {permissions}")
        check.that(run0.get("env", {}).get("CUSTOM_LOOP_KEY") == "demo", "memory env")

        answers = "Answers: q1 -> PostgresDB; q2 -> Call it Gamma-Ray"
        second = self.run(session, answers, config)
        check.that(second.returncode == 7, f"resume exit code {second.returncode} (expected 7)")
        self.shape(check, second, answers, resume=True)
        check.that(f"ANSWERS-PROMPT: {answers}" in second.says(), "$PROMPT not echoed on resume")
        read = self.mock.calls_of(token, "read_answers")
        check.that(read == [{"setId": QUESTION_SET}], f"$SAVED.qs.setId not passed: {read}")
        check.that("assistant.idle" not in second.types(), "exit action still went idle")
        memory = self.memory(session)
        check.that(memory.get("turns") == 2 and memory["runs"][1].get("resume") is True, "memory after resume")
        check.that(memory["runs"][1].get("exitCode") == 7 and memory["runs"][1].get("status") == "exited",
                   "memory exit status")
        check.that(memory["runs"][1].get("scriptSource") == "prompt of run 0", "script came from the earlier prompt")

    def task_brief_and_workflow(self, check):
        token, session = "tok-task", str(uuid.uuid4())
        workflow = {"workflowId": "wf-1", "title": "Demo", "sourceSkill": "fake", "state": "active",
                    "phases": [{"id": "p1", "title": "Plan"}],
                    "steps": [{"id": "s1", "phaseId": "p1", "title": "Plan it", "state": "working"}],
                    "currentStepId": "s1", "skillsUsed": []}
        self.mock.tasks[token] = {"id": 5, "code": "T-5", "title": "Wire it", "brief": "Do it.\n" + fake_line([[
            {"call": "update_workflow", "args": {"expectedRevision": 0, "mutationId": "m1", "workflow": workflow}},
            {"say": "WF1 error=$LAST_ERROR revision=$LAST.revision"},
            {"call": "update_workflow", "args": {"expectedRevision": 0, "mutationId": "m1", "workflow": workflow}},
            {"say": "WF2 error=$LAST_ERROR revision=$LAST.revision"},
            {"call": "update_workflow", "args": {"expectedRevision": 0, "mutationId": "m2", "workflow": workflow}},
            {"say": "WF3 error=$LAST_ERROR"},
        ]])}
        prompt = "Task T-5: Wire it (the brief has the script)"
        run = self.run(session, prompt, self.config(token))
        check.that(run.returncode == 0, f"exit code {run.returncode}")
        self.shape(check, run, prompt)
        flags = [t[1] for t in run.tools() if t[0] == "krino-update_workflow"]
        check.that(flags == [True, True, False], f"update_workflow successes {flags}")
        says = run.says()
        for expected in ("WF1 error=false revision=1", "WF2 error=false revision=1", "WF3 error=true"):
            check.that(expected in says, f"missing say {expected!r}: {says}")
        check.that(self.memory(session)["runs"][0].get("scriptSource") == "task.brief", "script source is not task.brief")

    def defaults(self, check):
        token, session = "tok-default-task", str(uuid.uuid4())
        self.mock.tasks[token] = {"id": 6, "title": "Plain task", "brief": "No script here"}
        run = self.run(session, "Do the plain task", self.config(token))
        check.that(run.returncode == 0, f"task default exit code {run.returncode}")
        completes = self.mock.calls_of(token, "complete_task")
        check.that(completes == [{"result": "fake: done Plain task"}], f"default complete_task {completes}")
        check.that("fake: done Plain task" in run.says(), f"default task say {run.says()}")
        token, session = "tok-default", str(uuid.uuid4())
        run = self.run(session, "Just chat", self.config(token))
        check.that(run.returncode == 0 and run.says() == ["fake: ok"], f"default say {run.says()}")
        check.that(not self.mock.calls_of(token, "complete_task"), "complete_task called without a task")

    def operator_message(self, check):
        token, session = "tok-msg", str(uuid.uuid4())
        self.mock.pending[token] = ["pineapple from the operator"]
        run = self.run(session, fake_line([[{"say": "MSGS=$LAST.operator_messages"}]]), self.config(token))
        says = run.says()
        check.that(any("pineapple from the operator" in s and s.startswith("MSGS=[") for s in says),
                   f"operator message not visible in $LAST.operator_messages: {says}")

    def sse_and_placeholders(self, check):
        token, session = "tok-sse", str(uuid.uuid4())
        prompt = fake_line([[
            {"call": "create_tasks", "args": {"tasks": [{"title": "A"}, {"title": "B", "depends_on": ["#1"]}]}},
            {"call": "echo", "args": {"turn": "$TURN", "me": "$SESSION", "first": "$LAST.created.0",
                                      "text": "id $LAST.created.1.code!", "missing": "$LAST.nope",
                                      "empty": "", "accent": "\u00e9-$TURN", "dollar": "$5 and $"}},
            {"say": "ECHO $LAST.echo.first.code $LAST.echo.turn"},
            {"call": "nope", "args": {}},
            {"say": "NOPE error=$LAST_ERROR text=$LAST"},
            {"call": "fail", "args": {}},
        ]])
        run = self.run(session, prompt, self.config(token, self.base + "?sse=1"))
        check.that(run.returncode == 0, f"exit code {run.returncode}")
        echo = self.mock.calls_of(token, "echo")
        expected = {"turn": 0, "me": session, "first": {"id": 100, "code": "T-100"}, "text": "id T-101!", "missing": None,
                    "empty": "", "accent": "\u00e9-0", "dollar": "$5 and $"}
        check.that(echo == [expected], f"placeholder substitution {echo} != {expected}")
        says = run.says()
        check.that("ECHO T-100 0" in says, f"SSE reply or path lookup failed: {says}")
        check.that(any(s.startswith("NOPE error=true text=") and "Unknown tool: nope" in s for s in says),
                   f"JSON-RPC error not surfaced: {says}")
        check.that([t[1] for t in run.tools()][-2:] == [False, False], "failed calls are not success=false")
        failed = [e for e in run.events if e["type"] == "tool.execution_complete" and not e["data"]["success"]]
        check.that(all("error" in e["data"] and "result" in e["data"] for e in failed), "failure event shape")

    def mcp_down(self, check):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            port = probe.getsockname()[1]
        session = str(uuid.uuid4())
        config = write_config(self.root, "mcp-down.json", f"http://127.0.0.1:{port}/mcp", "tok-down")
        run = self.run(session, "hello", config)
        check.that(run.returncode == 0, f"exit code {run.returncode}")
        check.that(run.tools() and run.tools()[0][1] is False, "state call should fail")
        check.that(run.says() == ["fake: ok"], f"default say {run.says()}")
        check.that(self.memory(session)["runs"][0].get("mcpError"), "memory lacks mcpError")
        unauthorized = self.run(str(uuid.uuid4()), "hello", write_config(self.root, "mcp-noauth.json", self.base, " "))
        check.that(unauthorized.tools() and "401" in (unauthorized.tools()[0][2] or ""), "401 not surfaced")

    def interactive_and_errors(self, check):
        session = str(uuid.uuid4())
        run = self.run(session, None, self.config("tok-i"), with_prompt=False)
        check.that(run.returncode == 0 and run.events and run.events[-1].get("type") == "result", "interactive run")
        bad = self.run(str(uuid.uuid4()), "FAKE: {not json", self.config("tok-bad"))
        check.that(bad.returncode == 3, f"bad script exit code {bad.returncode} (expected 3)")
        check.that(any("bad FAKE script" in s for s in bad.says()), f"bad script message {bad.says()}")
        unknown = self.run(str(uuid.uuid4()), fake_line([[{"dance": True}]]), self.config("tok-bad2"))
        check.that(unknown.returncode == 3, f"unknown action exit code {unknown.returncode}")
        sleepy = self.run(str(uuid.uuid4()), fake_line([[{"sleep_ms": 300}, {"say": "awake"}], []]), self.config("tok-z"))
        check.that(sleepy.returncode == 0 and sleepy.says() == ["awake"], f"sleep {sleepy.says()}")

    def main(self):
        print(f"mock MCP at {self.base}; fake home {self.home}")
        self.scenario("start_and_resume", self.start_and_resume)
        self.scenario("task_brief_and_workflow", self.task_brief_and_workflow)
        self.scenario("defaults", self.defaults)
        self.scenario("operator_message", self.operator_message)
        self.scenario("sse_and_placeholders", self.sse_and_placeholders)
        self.scenario("mcp_down", self.mcp_down)
        self.scenario("interactive_and_errors", self.interactive_and_errors)
        self.server.shutdown()
        failed = [r for r in self.results if r.problems]
        if self.excerpt and self.verbose is False:
            print("\nJSONL excerpt (start_and_resume, first run):")
            for line in self.excerpt.splitlines()[:8]:
                print("  " + (line if len(line) < 240 else line[:237] + "..."))
        print(f"\n{len(self.results) - len(failed)} passed, {len(failed)} failed")
        if not failed:
            shutil.rmtree(self.root, ignore_errors=True)
        else:
            print(f"kept {self.root}")
        return 1 if failed else 0


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    selftest = sub.add_parser("selftest", help="validate the fake agent against the mock")
    selftest.add_argument("--fake", required=True, help="path to fake_agent.exe")
    selftest.add_argument("-v", "--verbose", action="store_true")
    serve = sub.add_parser("serve", help="run the mock until interrupted")
    serve.add_argument("--port", type=int, default=7979)
    serve.add_argument("--token", default="tok-manual")
    args = parser.parse_args()
    if args.command == "selftest":
        if not os.path.isfile(args.fake):
            parser.error(f"no fake agent at {args.fake}")
        return SelfTest(os.path.abspath(args.fake), args.verbose).main()
    _, server = start_mock(args.port)
    url = f"http://127.0.0.1:{server.server_address[1]}/mcp"
    config = write_config(tempfile.gettempdir(), "krino-mock-mcp.json", url, args.token)
    print(f"mock Krino MCP at {url}\nMCP config: {config}\nCtrl+C to stop")
    try:
        threading.Event().wait()
    except KeyboardInterrupt:
        server.shutdown()
    return 0


if __name__ == "__main__":
    sys.exit(main())
