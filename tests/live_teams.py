#!/usr/bin/env python3
"""Real, paid M2 Teams check; the driver never relays replies or answers human questions.

    python tests\\live_teams.py --krino target\\debug\\krino.exe
        [--model claude-haiku-5.5] [--specialist-tool copilot|agency] [--timeout 900]

Runs a read-only, non-engineering renewal briefing with Writer, Analyst and a Designer. Only the
input CSV is seeded by the driver; all analysis, direct question/reply, delegation and integration
must come from the real CLIs. State, native logs and compact evidence.json remain under the printed
project-local evidence folder. The running binary is a private copy, never the build output.
"""

import argparse
import contextlib
import ctypes
import datetime
import json
import os
import pathlib
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import time
import urllib.error
import urllib.request
import uuid


OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))
CSV = """date,eligible,renewed
2025-07-01,10,6
2025-10-01,10,8
2026-01-01,10,7
2026-04-01,10,9
2026-07-01,20,5
"""
BOUNDARIES = """Work only in this project and with its supplied renewals.csv. This is a read-only
reporting mission: no file writes, shell mutations, git, external network/research, publishing,
additional agents or tools outside native read tools and Krino coordination. Report your actual
work through krino-report. Never ask the human for a decision or wider permissions. If blocked,
explain the blocker without inventing results. Krino, not a polling loop, resumes waiting work."""
LEAD = """Lead a small renewal briefing for a business audience. You are Writer, not the analyst.
Use krino-delegate exactly once to create exactly two child missions in the current project:
1. Analyst (agent analyst): read renewals.csv, but before calculating anything directly ask Writer
   whether the year convention is fiscal or calendar. Use krino-message to Writer with
   wait_for_reply:true, then END THE TURN. On direct reply, calculate the eligible and renewed totals,
   rate and quarterly rates for the chosen year. Report NUMBERS_READY and the real numbers.
2. Briefing Designer (agent briefing-designer): depends_on ["#1"]. Read the dependency result, not a
   guessed answer. Describe a clear chart for the four quarters and one business implication; this
   is a textual description in krino-report, not an image/file. Report CHART_READY and actual rates.
Do not pre-answer the convention question in the Analyst brief. After delegating, END YOUR TURN.
You own the convention decision: when Analyst directly asks, reply yourself using krino-message
to that Analyst conversation (or its mission code): use fiscal FY2026, 2025-07-01 through 2026-06-30.
Do not ask the human or wait for the test driver to relay anything. End your turn after replying.
When both child missions are done, Krino resumes your ORIGINAL conversation. Integrate both
specialist results into a concise executive briefing. Include their NUMBERS_READY and CHART_READY
labels, the fiscal period, the correct totals and rate, and the chart description. Only then call
krino-report on your parent mission. Do not create further missions or report unfinished work."""


class LiveFailure(Exception):
    pass


def write_json(path, value):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")


def free_port():
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def process_stamp(pid):
    """A birth stamp prevents fallback cleanup from terminating a reused PID."""
    if not pid:
        return None
    if os.name == "nt":
        from ctypes import wintypes
        kernel = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
        kernel.OpenProcess.restype = wintypes.HANDLE
        kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
        kernel.GetProcessTimes.argtypes = (wintypes.HANDLE,) + (ctypes.POINTER(wintypes.FILETIME),) * 4
        handle = kernel.OpenProcess(0x1000, False, int(pid))
        if not handle:
            return None
        try:
            times = [wintypes.FILETIME() for _ in range(4)]
            if not kernel.GetProcessTimes(handle, *(ctypes.byref(t) for t in times)):
                return None
            if times[1].dwHighDateTime or times[1].dwLowDateTime:
                return None
            return (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime
        finally:
            kernel.CloseHandle(handle)
    try:
        # /proc starttime is monotonic for this boot, unlike wall-clock timestamps.
        return pathlib.Path(f"/proc/{int(pid)}/stat").read_text().rsplit(")", 1)[1].split()[19]
    except (OSError, IndexError):
        return None


def timestamp(value):
    if not value:
        return None
    return datetime.datetime.fromisoformat(value.replace("Z", "+00:00")).timestamp()


def task_summaries(tasks):
    return [{k: t.get(k) for k in
             ("id", "code", "title", "parent_id", "agent_id", "owner_session", "depends_on", "status", "reviewed", "result")}
            for t in tasks]


def tool_calls(detail):
    calls = {}
    for event in detail.get("events") or []:
        key = event.get("toolCallId")
        if not key:
            continue
        if event.get("type") == "TOOL_CALL_START":
            calls.setdefault(key, {}).update(name=event.get("toolCallName") or "")
        elif event.get("type") == "TOOL_CALL_ARGS":
            call = calls.setdefault(key, {})
            delta = event.get("delta") or ""
            call["raw_args"] = call.get("raw_args", "") + (delta if isinstance(delta, str) else json.dumps(delta))
        elif event.get("type") == "TOOL_CALL_RESULT":
            calls.setdefault(key, {}).update(success=event.get("success"))
    for call in calls.values():
        try:
            call["args"] = json.loads(call.pop("raw_args", "{}"))
        except ValueError:
            call["args"] = {}
    return list(calls.values())


class LiveTeam:
    def __init__(self, args, root):
        self.args, self.root = args, root
        self.state, self.workspace = root / "state", root / "workspace"
        self.workspace.mkdir()
        (self.workspace / "renewals.csv").write_text(CSV, encoding="utf-8")
        binary = root / "bin" / ("krino.exe" if os.name == "nt" else "krino")
        binary.parent.mkdir()
        shutil.copy2(args.krino, binary)
        self.port = free_port()
        self.started = time.monotonic()
        self.deadline = self.started + args.timeout
        self.proc = None
        self.log = None
        self.token = None
        self.parent = None
        self.original_lead = None
        self.seen = {}
        self.owned_pids = {}
        self.actions = {"missions": 0, "human_answers": 0, "acceptances": 0, "reply_relays": 0}
        self.evidence = {"scenario": "m2-read-only-renewal-team", "model": args.model,
                         "specialist_tool": args.specialist_tool, "state": str(self.state),
                         "workspace": str(self.workspace), "binary": str(binary), "port": self.port,
                         "checks": {}, "operator_actions": self.actions, "status": "FAIL"}
        self.binary = binary

    def req(self, path, body=None, timeout=15):
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}",
            method="GET" if body is None else "POST",
            data=None if body is None else json.dumps(body).encode("utf-8"),
            headers={"Authorization": "Bearer " + (self.token or ""), "Content-Type": "application/json"})
        try:
            with OPENER.open(request, timeout=timeout) as response:
                return json.load(response)
        except urllib.error.HTTPError as error:
            raise LiveFailure(f"{path}: HTTP {error.code}: {error.read().decode('utf-8', 'replace')[:400]}") from None

    def start(self):
        self.log = (self.root / "server.log").open("w", encoding="utf-8")
        command = [str(self.binary), "serve", "--state", str(self.state), "--port", str(self.port),
                   "--max-agents", "3"]
        for flag, value in (("--copilot", self.args.copilot), ("--agency", self.args.agency)):
            if value:
                command.extend((flag, value))
        self.proc = subprocess.Popen(command, cwd=self.workspace, stdin=subprocess.DEVNULL,
                                     stdout=self.log, stderr=subprocess.STDOUT,
                                     start_new_session=os.name != "nt",
                                     creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        startup_deadline = min(self.deadline, time.monotonic() + 30)
        while time.monotonic() < startup_deadline:
            if self.proc.poll() is not None:
                raise LiveFailure(f"krino serve exited {self.proc.returncode}; see server.log")
            token_file = self.state / "operator.token"
            if token_file.exists():
                self.token = token_file.read_text(encoding="utf-8").strip()
                try:
                    self.req("/api/desk", timeout=2)
                    return
                except (LiveFailure, OSError):
                    pass
            time.sleep(0.2)
        raise LiveFailure("isolated krino serve did not become responsive in 30 seconds")

    def configure(self):
        for agent, instructions in (
                ("writer", LEAD + "\n" + BOUNDARIES),
                ("analyst", "Before analysis, directly ask Writer fiscal or calendar with wait_for_reply:true. "
                 "End the turn and await Writer's direct reply. Never ask the operator. "
                 "After reply, report NUMBERS_READY, the chosen period, actual totals and quarterly rates.\n" + BOUNDARIES)):
            self.req(f"/api/agents/{agent}", {"tool": "copilot", "model": self.args.model,
                                             "permissions": "read-only", "addons": [],
                                             "instructions": instructions})
        self.req("/api/agents", {
            "name": "Briefing Designer", "role": "Turns numerical results into clear chart descriptions for business readers",
            "tool": self.args.specialist_tool, "model": self.args.model, "permissions": "read-only",
            "instructions": "Wait for your Analyst dependency to finish. Use its result to describe a four-quarter "
                            "renewal-rate chart and its business implication. Report CHART_READY with the actual "
                            "quarterly rates; no generated images or files.\n" + BOUNDARIES})
        self.parent = self.req("/api/missions", {
            "agent": "writer", "workspace": str(self.workspace), "title": "Explain FY2026 renewals to the board",
            "brief": LEAD + "\n\n" + BOUNDARIES,
            "done_when": "Writer integrates Analyst's fiscal-year numbers and Designer's dependent chart description; "
                         "the direct convention question was answered by Writer and both child missions are done."})["task"]
        self.actions["missions"] += 1
        self.evidence["mission"] = {"id": self.parent["id"], "code": self.parent["code"]}

    def remember_owned_processes(self):
        database = self.state / "krino.db"
        if not database.exists():
            return
        try:
            with contextlib.closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=2)) as db:
                runs = db.execute("SELECT pid, started_at FROM runs WHERE ended_at IS NULL AND pid IS NOT NULL").fetchall()
            for pid, started_at in runs:
                stamp = process_stamp(pid)
                if stamp is None:
                    continue
                if os.name == "nt" and abs(stamp / 10_000_000 - 11_644_473_600 - started_at / 1000) > 10:
                    continue
                self.owned_pids[pid] = stamp
        except (sqlite3.Error, OSError):
            pass

    def wait(self):
        while time.monotonic() < self.deadline:
            if self.proc.poll() is not None:
                raise LiveFailure("krino serve exited while the real team was running")
            desk = self.req("/api/desk")
            self.remember_owned_processes()
            for session in desk["sessions"]:
                if session.get("task_id") == self.parent["id"] and self.original_lead is None:
                    self.original_lead = session["id"]
                key = (session["state"], session.get("waiting"), session.get("activity"))
                if self.seen.get(session["id"]) != key:
                    self.seen[session["id"]] = key
                    print(f"[{int(time.monotonic() - self.started):4}s] "
                          f"{session.get('agent_name', '-')[:18]:18} {session['state']:10} "
                          f"{session.get('waiting') or ''} {session.get('activity') or ''}"[:180], flush=True)
            for item in desk["needs_you"]:
                kind = item.get("kind")
                if kind in ("questions", "settled", "attention", "message_budget"):
                    raise LiveFailure(f"unexpected human intervention ({kind}); no answer, relay or permission elevation sent")
                if kind == "stalled" and item.get("reason") in ("failed", "interrupted"):
                    raise LiveFailure(f"a real agent {item.get('session_name')} is {item.get('reason')}: "
                                      f"{item.get('detail')}")
            reviews = [n for n in desk["needs_you"] if n.get("kind") == "review"]
            if any(n.get("task_id") == self.parent["id"] for n in reviews):
                if all(s.get("state") != "running" for s in desk["sessions"]):
                    return desk
            time.sleep(min(2, max(0, self.deadline - time.monotonic())))
        raise LiveFailure(f"real team did not reach its sole parent review within {self.args.timeout}s")

    def verify_and_accept(self, desk):
        tasks = {t["id"]: t for t in desk["tasks"]}
        parent = tasks[self.parent["id"]]
        children = [t for t in tasks.values() if t.get("parent_id") == parent["id"]]
        analyst = next((t for t in children if t.get("agent_id") == "analyst"), None)
        designer = next((t for t in children if t.get("agent_id") == "briefing-designer"), None)
        sessions = {s["id"]: s for s in desk["sessions"]}
        lead_id = parent.get("owner_session")
        details = self.capture(desk)
        lead = details.get(lead_id) or {}
        analysis = details.get((analyst or {}).get("owner_session")) or {}
        design = details.get((designer or {}).get("owner_session")) or {}
        thread = self.req(f"/api/missions/{parent['id']}").get("messages") or []
        self.evidence["messages"] = thread
        analyst_id = (analyst or {}).get("owner_session")
        question = [m for m in thread if (m.get("from_session") or m.get("from")) == analyst_id and
                    ((m.get("to_session") or m.get("to")) == lead_id or m.get("to_task") == parent["id"]) and
                    "fiscal" in (m.get("subject", "") + " " + m.get("body", "")).lower() and
                    "calendar" in (m.get("subject", "") + " " + m.get("body", "")).lower()]
        reply = [m for m in thread if (m.get("from_session") or m.get("from")) == lead_id and
                 ((m.get("to_session") or m.get("to")) == analyst_id or m.get("to_task") == (analyst or {}).get("id")) and
                 "fiscal" in (m.get("subject", "") + " " + m.get("body", "")).lower()]
        waits = [c for c in tool_calls(analysis) if c.get("name", "").endswith(("message", "send_mail")) and
                 c.get("success") is True and c["args"].get("wait_for_reply") is True and
                 str(c["args"].get("to")).lower() in ("writer", str(lead_id).lower(), parent["code"].lower())]
        result = parent.get("result") or ""
        report = (analyst or {}).get("result") or ""
        dependent_runs = design.get("runs") or []
        completed = timestamp((analyst or {}).get("completed_at"))
        started = timestamp(dependent_runs[0].get("started_at")) if dependent_runs else None
        checks = {
            "three distinct real agents, exactly two delegated missions": len(tasks) == 3 and len(children) == 2 and
                analyst is not None and designer is not None and
                {s.get("agent_id") for s in sessions.values()} == {"writer", "analyst", "briefing-designer"},
            "Designer depends on Analyst and started after its report": analyst is not None and designer is not None and
                designer.get("depends_on") == [analyst["id"]] and started is not None and completed is not None and
                started >= completed,
            "Analyst directly asked Writer and explicitly waited": bool(question and waits) and len(analysis.get("runs") or []) > 1,
            "Writer directly replied without operator relay": bool(reply) and self.actions["reply_relays"] == 0,
            "original lead conversation resumed and joined": bool(lead_id) and lead_id == self.original_lead and
                len(lead.get("runs") or []) > 1 and any(r.get("kind") == "subtasks" for r in lead.get("runs") or []),
            "Analyst computed the fixture's fiscal totals and rate": "NUMBERS_READY" in report and
                bool(re.search(r"\b30\b", report) and re.search(r"\b40\b", report) and re.search(r"\b75(?:\.0+)?\s*%", report)),
            "lead integrated numeric and chart results": "NUMBERS_READY" in result and "CHART_READY" in result and
                "fiscal" in result.lower() and bool(re.search(r"\b75(?:\.0+)?\s*%", result)) and "chart" in result.lower(),
            "one parent review, no child review": [n.get("task_id") for n in desk["needs_you"]
                                                   if n.get("kind") == "review"] == [parent["id"]],
            "all missions done with read-only session permissions": all(t.get("status") == "done" for t in tasks.values()) and
                all(s.get("permissions") == "read-only" for s in sessions.values()),
            "no driver replies, broad human answers or generated output files": self.actions["human_answers"] == 0 and
                self.actions["reply_relays"] == 0 and
                sorted(str(p.relative_to(self.workspace)) for p in self.workspace.rglob("*")
                       if p.is_file()) == ["renewals.csv"],
        }
        self.evidence["checks"].update(checks)
        if not all(checks.values()):
            raise LiveFailure("verification failed: " + "; ".join(k for k, ok in checks.items() if not ok))
        self.req(f"/api/missions/{parent['id']}/action", {"action": "accept"})
        self.actions["acceptances"] += 1
        accepted = self.req("/api/desk")
        ids = set(tasks)
        self.evidence["checks"]["one acceptance recursively reviewed the finished subtree"] = (
            self.actions["acceptances"] == 1 and all(t.get("reviewed") for t in accepted["tasks"] if t["id"] in ids) and
            not any(n.get("kind") == "review" and n.get("task_id") in ids for n in accepted["needs_you"]))
        self.evidence["tasks"] = task_summaries(accepted["tasks"])
        if not self.evidence["checks"]["one acceptance recursively reviewed the finished subtree"]:
            raise LiveFailure("acceptance did not recursively review the complete team")
        self.evidence["status"] = "PASS"

    def capture(self, desk=None):
        desk = self.req("/api/desk") if desk is None else desk
        details = {}
        self.evidence["tasks"] = task_summaries(desk.get("tasks") or [])
        conversations = []
        selected = desk.get("sessions") or []
        self.evidence["session_count"] = len(selected)
        for session in selected[:6]:
            try:
                detail = self.req(f"/api/sessions/{session['id']}")
                details[session["id"]] = detail
                write_json(self.root / "conversations" / f"{session['id']}.json", detail)
                conversations.append({"id": session["id"], "agent": session.get("agent_id"),
                    "mission": session.get("task_id"), "state": session.get("state"), "waiting": session.get("waiting"),
                    "runs": [{"kind": r.get("kind"), "exit_code": r.get("exit_code")} for r in detail.get("runs") or []]})
            except (LiveFailure, OSError) as error:
                conversations.append({"id": session["id"], "capture_error": str(error)})
        self.evidence["conversations"] = conversations
        self.evidence["original_lead_session"] = self.original_lead
        return details

    def close(self):
        self.remember_owned_processes()
        if self.proc and self.proc.poll() is None:
            try:
                if self.parent and self.evidence["status"] != "PASS":
                    self.req(f"/api/missions/{self.parent['id']}/action", {"action": "cancel"}, timeout=3)
                for session in self.req("/api/desk", timeout=3).get("sessions") or []:
                    self.req(f"/api/sessions/{session['id']}/stop", {}, timeout=3)
            except (LiveFailure, OSError):
                pass
            with contextlib.suppress(OSError):
                self.proc.terminate()
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                with contextlib.suppress(OSError):
                    self.proc.kill()
                self.proc.wait(timeout=10)
        for pid, stamp in self.owned_pids.items():
            if process_stamp(pid) == stamp:
                with contextlib.suppress(OSError):
                    os.kill(pid, signal.SIGTERM)
        deadline = time.monotonic() + 10
        while any(process_stamp(pid) == stamp for pid, stamp in self.owned_pids.items()) and time.monotonic() < deadline:
            time.sleep(0.1)
        remaining = [pid for pid, stamp in self.owned_pids.items() if process_stamp(pid) == stamp]
        self.evidence["checks"]["all owned processes stopped"] = not remaining and (
            self.proc is None or self.proc.poll() is not None)
        if remaining:
            self.evidence["status"] = "FAIL"
            self.evidence["cleanup_remaining_pids"] = remaining
        if self.log:
            self.log.close()
        self.evidence["seconds"] = round(time.monotonic() - self.started, 1)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--krino", default=os.path.join("target", "debug", "krino.exe" if os.name == "nt" else "krino"))
    parser.add_argument("--copilot", help="explicit real Copilot CLI path; otherwise Krino discovers it")
    parser.add_argument("--agency", help="explicit Agency path when --specialist-tool agency")
    parser.add_argument("--model", default="claude-haiku-5.5")
    parser.add_argument("--specialist-tool", choices=("copilot", "agency"), default="copilot")
    parser.add_argument("--timeout", type=int, default=900)
    parser.add_argument("--evidence-dir", default=os.path.join("target", "live-m2"))
    args = parser.parse_args()
    if not 30 <= args.timeout <= 3600:
        parser.error("--timeout must be between 30 and 3600 seconds")
    args.krino = os.path.abspath(args.krino)
    if not os.path.isfile(args.krino):
        parser.error(f"--krino does not exist: {args.krino}")
    if any("fake_agent" in str(path).lower() for path in (args.copilot, args.agency)):
        parser.error("this live check requires real CLIs, never fake_agent")
    evidence_dir = pathlib.Path(args.evidence_dir).resolve()
    if os.path.commonpath((str(evidence_dir), str(pathlib.Path.cwd()))) != str(pathlib.Path.cwd()):
        parser.error("--evidence-dir must be inside the current project directory")
    root = evidence_dir / (datetime.datetime.now().strftime("%Y%m%d-%H%M%S-") + uuid.uuid4().hex[:8])
    root.mkdir(parents=True)
    print(f"Live M2 evidence: {root}", flush=True)
    team = None
    try:
        team = LiveTeam(args, root)
        team.start()
        team.configure()
        team.verify_and_accept(team.wait())
    except Exception as error:  # harness failures must also leave inspectable evidence and stop owned runs
        if team:
            team.evidence["error"] = f"{type(error).__name__}: {error}"
            if not team.evidence.get("conversations"):
                with contextlib.suppress(LiveFailure, OSError):
                    team.capture()
        else:
            write_json(root / "evidence.json", {"status": "FAIL", "error": str(error)})
        print(f"FAIL: {error}", flush=True)
    finally:
        if team:
            try:
                team.close()
            except Exception as error:
                team.evidence.update(status="FAIL", cleanup_error=f"{type(error).__name__}: {error}")
                team.evidence["checks"]["all owned processes stopped"] = False
            finally:
                write_json(root / "evidence.json", team.evidence)
            for name, ok in team.evidence["checks"].items():
                print(f"{'PASS' if ok else 'FAIL'} {name}")
        print(f"Persistent state and evidence: {root}", flush=True)
    return 0 if team and team.evidence["status"] == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
