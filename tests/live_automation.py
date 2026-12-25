#!/usr/bin/env python3
"""Bounded real-native M3 acceptance; unit discovery never invokes a CLI."""

import argparse
import contextlib
import ctypes
import datetime
import hashlib
import json
import os
import pathlib
import re
import shutil
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
import uuid
from unittest import mock

from live_teams import LiveFailure, LiveTeam, free_port, process_stamp as posix_process_stamp, timestamp, write_json


GATES = ("quiet_result_once", "routine_private_conversation",
         "same_native_conversation", "project_separated", "read_only_no_relay",
         "native_receipts", "owned_processes_stopped", "owned_port_closed")
TERMINAL_GATES = ("terminal_excluded_dispatch", "clean_close_releases_queue")
BOUNDARIES = """This is a small read-only acceptance mission, not an engineering task.
Start with krino-state. Read only fixture.txt in this private project using the native read tool.
Call krino-report with the requested label and the actual fixture contents, then end your turn.
Do not delegate, send messages, publish, run shell commands, write files, request permissions,
ask questions, use external servers or access other projects. Do not invent file contents.
Krino handles acceptance and the next mission; do not poll or create follow-up work."""


def validate_evidence(record: dict) -> list[str]:
    checks = record.get("checks")
    if not isinstance(checks, dict):
        checks = {}
    required = GATES + (TERMINAL_GATES if record.get("terminal_smoke") else ())
    return [name for name in required if checks.get(name) is not True
            or name == "owned_processes_stopped" and record.get("cleanup", {}).get("errors")]


def timeout_seconds(value):
    try:
        seconds = int(value)
    except (ValueError, TypeError):
        raise argparse.ArgumentTypeError("--timeout must be an integer in 30..3600 seconds") from None
    if not 30 <= seconds <= 3600:
        raise argparse.ArgumentTypeError("--timeout must be between 30 and 3600 seconds")
    return seconds


def real_cli(tool, explicit=None):
    candidates = [explicit] if explicit else []
    if not explicit:
        if tool == "copilot" and os.name == "nt":
            candidates.append(str(pathlib.Path(os.environ["LOCALAPPDATA"]) /
                                  "Microsoft" / "WinGet" / "Links" / "copilot.exe"))
        candidates.extend(str(pathlib.Path(folder) / (tool + (".exe" if os.name == "nt" else "")))
                          for folder in os.get_exec_path())
    for candidate in candidates:
        if not candidate:
            continue
        path = pathlib.Path(candidate).expanduser().resolve()
        if not path.is_file():
            continue
        lower = str(path).lower()
        if ("fake" in lower or "copilot-shim" in lower or "windowsapps" in lower
                or path.stem.lower() != tool):
            continue
        with path.open("rb") as binary:
            magic = binary.read(4)
        if not (magic.startswith(b"MZ") or magic == b"\x7fELF" or
                magic in (b"\xcf\xfa\xed\xfe", b"\xfe\xed\xfa\xcf")):
            continue
        identity = subprocess.run([str(path), "--version"], capture_output=True, text=True,
                                  timeout=20, check=False)
        text = identity.stdout + identity.stderr
        pattern = r"GitHub Copilot CLI \d+\." if tool == "copilot" else r"\bagency \d+\."
        if identity.returncode == 0 and re.search(pattern, text):
            return str(path)
    raise ValueError(f"--{tool} must resolve to the real installed {tool} CLI, never a fake executable")


def process_tree():
    """PID/parent snapshot, used only to discover descendants of birth-stamped owned PIDs."""
    if os.name != "nt":
        rows = {}
        for path in pathlib.Path("/proc").glob("[0-9]*/stat"):
            try:
                parts = path.read_text().rsplit(")", 1)[1].split()
                rows[int(path.parent.name)] = int(parts[1])
            except (OSError, ValueError, IndexError):
                continue
        return rows
    from ctypes import wintypes

    class Entry(ctypes.Structure):
        _fields_ = [("size", wintypes.DWORD), ("usage", wintypes.DWORD),
                    ("pid", wintypes.DWORD), ("heap", ctypes.c_size_t),
                    ("module", wintypes.DWORD), ("threads", wintypes.DWORD),
                    ("parent", wintypes.DWORD), ("priority", wintypes.LONG),
                    ("flags", wintypes.DWORD), ("exe", wintypes.WCHAR * 260)]

    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.CreateToolhelp32Snapshot.argtypes = (wintypes.DWORD, wintypes.DWORD)
    kernel.CreateToolhelp32Snapshot.restype = wintypes.HANDLE
    kernel.Process32FirstW.argtypes = (wintypes.HANDLE, ctypes.POINTER(Entry))
    kernel.Process32NextW.argtypes = (wintypes.HANDLE, ctypes.POINTER(Entry))
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    handle = kernel.CreateToolhelp32Snapshot(2, 0)
    if handle == ctypes.c_void_p(-1).value:
        raise OSError(ctypes.get_last_error(), "process snapshot failed")
    rows = {}
    try:
        entry = Entry()
        entry.size = ctypes.sizeof(entry)
        more = kernel.Process32FirstW(handle, ctypes.byref(entry))
        while more:
            rows[int(entry.pid)] = int(entry.parent)
            more = kernel.Process32NextW(handle, ctypes.byref(entry))
        if ctypes.get_last_error() != 18:  # ERROR_NO_MORE_FILES is the only complete snapshot.
            raise ctypes.WinError(ctypes.get_last_error())
    finally:
        kernel.CloseHandle(handle)
    return rows


def windows_kernel():
    from ctypes import wintypes
    kernel = ctypes.WinDLL("kernel32", use_last_error=True)
    kernel.OpenProcess.argtypes = (wintypes.DWORD, wintypes.BOOL, wintypes.DWORD)
    kernel.OpenProcess.restype = wintypes.HANDLE
    kernel.GetProcessTimes.argtypes = (wintypes.HANDLE,) + (ctypes.POINTER(wintypes.FILETIME),) * 4
    kernel.GetProcessTimes.restype = wintypes.BOOL
    kernel.TerminateProcess.argtypes = (wintypes.HANDLE, wintypes.UINT)
    kernel.TerminateProcess.restype = wintypes.BOOL
    kernel.GetExitCodeProcess.argtypes = (wintypes.HANDLE, ctypes.POINTER(wintypes.DWORD))
    kernel.GetExitCodeProcess.restype = wintypes.BOOL
    kernel.CloseHandle.argtypes = (wintypes.HANDLE,)
    kernel.CloseHandle.restype = wintypes.BOOL
    return kernel


def handle_stamp(kernel, handle):
    from ctypes import wintypes
    times = [wintypes.FILETIME() for _ in range(4)]
    if not kernel.GetProcessTimes(handle, *(ctypes.byref(t) for t in times)):
        raise ctypes.WinError(ctypes.get_last_error())
    return (times[0].dwHighDateTime << 32) | times[0].dwLowDateTime


def process_stamp(pid):
    if not pid:
        return None
    if os.name != "nt":
        return posix_process_stamp(pid)
    from ctypes import wintypes
    kernel = windows_kernel()
    handle = kernel.OpenProcess(0x1000, False, pid)
    if not handle:
        error = ctypes.get_last_error()
        if error == 87:
            return None
        raise ctypes.WinError(error)
    try:
        stamp = handle_stamp(kernel, handle)
        code = wintypes.DWORD()
        if not kernel.GetExitCodeProcess(handle, ctypes.byref(code)):
            raise ctypes.WinError(ctypes.get_last_error())
        return stamp if code.value == 259 else None
    finally:
        kernel.CloseHandle(handle)


def terminate_owned_process(pid, stamp):
    """Validate identity and terminate through one handle, never through a reused PID."""
    kernel = windows_kernel()
    handle = kernel.OpenProcess(0x1001, False, pid)
    if not handle:
        error = ctypes.get_last_error()
        if error == 87:  # No process with this PID.
            return False
        raise ctypes.WinError(error)
    try:
        if handle_stamp(kernel, handle) != stamp:
            raise OSError(f"PID {pid} identity changed; refusing termination")
        from ctypes import wintypes
        code = wintypes.DWORD()
        if not kernel.GetExitCodeProcess(handle, ctypes.byref(code)):
            raise ctypes.WinError(ctypes.get_last_error())
        if code.value != 259:
            return False
        if not kernel.TerminateProcess(handle, 1):
            raise ctypes.WinError(ctypes.get_last_error())
        return True
    finally:
        kernel.CloseHandle(handle)


def disabled_servers():
    # Read names only, never copy credentials/configuration into evidence.
    names = {"github-mcp-server", "browser-use", "computer-use", "playwright",
             "cloudflare-docs", "watch"}
    home = pathlib.Path(os.environ.get("COPILOT_HOME", pathlib.Path.home() / ".copilot"))
    config = home / "mcp-config.json"
    if config.is_file():
        names.update(json.loads(config.read_text(encoding="utf-8-sig")).get("mcpServers", {}))
    names.discard("krino")
    return sorted(names)


def routine_session(detail):
    sid = detail["routine"].get("session_id")
    if not sid:
        raise LiveFailure("routine succeeded without its private conversation pointer")
    return sid


def native_identity(events, sid):
    lifecycle = [e for e in events if e.get("type") in ("session.start", "session.resume")]
    results = [e for e in events if e.get("type") == "result"]
    # Copilot's resume event has no sessionId; its native result carries the actual identity.
    return bool(lifecycle and results) and all(
        e.get("sessionId") == sid and e.get("exitCode") == 0 for e in results) and all(
        e.get("data", {}).get("sessionId") == sid if e["type"] == "session.start"
        else e.get("data", {}).get("sessionId", sid) == sid for e in lifecycle)


def terminal_excludes_task(task, runs):
    return (not task.get("owner_session") and task["status"] == "open"
            and not any(r.get("task_id") == task["id"] for r in runs))


def clean_terminal_release(closed, runs, a_session, b_session):
    return (closed.get("exit_code") == 0 and bool(runs) and b_session == a_session
            and all(timestamp(r["started_at"]) >= timestamp(closed["ended_at"]) for r in runs))


def assignment_after_close(task, assignment_times, closed):
    ended = timestamp(closed["ended_at"])
    assigned = bool(task.get("owner_session")) or task["status"] != "open"
    return (all(at / 1000 >= ended for at in assignment_times)
            and (not assigned or bool(assignment_times)
                 and timestamp(task.get("updated_at")) is not None
                 and timestamp(task["updated_at"]) >= ended))


class LiveM3(LiveTeam):
    def __init__(self, args, root):
        self.args, self.root = args, root
        self.workspace = root / "workspace"
        self.workspace.mkdir()
        self.projects = [self.workspace / "project-a", self.workspace / "project-b"]
        self.fixtures = {}
        for label, project in zip(("A", "B"), self.projects):
            project.mkdir()
            text = f"Private project {label}: amber=7, cobalt=11.\n"
            (project / "fixture.txt").write_text(text, encoding="utf-8")
            self.fixtures[str(project)] = text
        self.state = root / "state"
        self.binary = root / "bin" / ("krino.exe" if os.name == "nt" else "krino")
        self.binary.parent.mkdir()
        shutil.copy2(args.krino, self.binary)
        self.port = free_port()
        while self.port == 7878:
            self.port = free_port()
        self.started = time.monotonic()
        self.deadline = self.started + args.timeout
        self.proc = self.log = self.token = None
        self.server_handle = None
        self.owned_pids = {}
        self.interactive_pids = set()
        self.terminal_open_pending = False
        self.seen = {}
        self.agent = None
        self.routine = None
        self.actions = {"routine_acceptances": 0, "standing_acceptances": 0,
                        "reply_relays": 0, "human_answers": 0}
        self.evidence = {
            "scenario": "m3-real-native-standing-and-routine",
            "terminal_smoke": args.terminal_smoke, "tool": args.tool, "model": args.model,
            "command": [sys.executable, *sys.argv], "binary": str(self.binary),
            "source_binary": args.krino,
            "binary_sha256": hashlib.sha256(self.binary.read_bytes()).hexdigest(),
            "state": str(self.state), "workspace": str(self.workspace), "port": self.port,
            "checks": {}, "operator_actions": self.actions, "native": {},
            "outcome": "FAIL", "status": "FAIL", "cleanup": {}, "errors": []}

    def start(self):
        if os.name != "nt":
            raise LiveFailure("live_automation.py live runs require Windows handle-verified process cleanup")
        self.log = (self.root / "server.log").open("w", encoding="utf-8")
        command = [str(self.binary), "serve", "--state", str(self.state),
                   "--port", str(self.port), "--max-agents", "1",
                   "--" + self.args.tool, getattr(self.args, self.args.tool)]
        env = {k: v for k, v in os.environ.items()
               if not k.startswith(("KRINO_", "COPILOT_CUSTOM_INSTRUCTIONS_DIRS", "COPILOT_SKILLS_DIRS"))}
        env.update(COPILOT_AUTO_UPDATE="false", COPILOT_PLUGIN_DIR_ONLY="true",
                   AGENCY_NO_INSTALLED_PLUGINS="true", AGENCY_NO_CONFIG_CACHE="false")
        self.evidence["server_command"] = command
        self.evidence["isolation"] = {
            "plugins_disabled": True, "mcp_off": disabled_servers(),
            "inherited_krino_context_removed": True, "uses_existing_authentication": True}
        self.proc = subprocess.Popen(command, cwd=self.workspace, env=env,
                                     creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0),
                                     stdin=subprocess.DEVNULL, stdout=self.log,
                                     stderr=subprocess.STDOUT)
        try:
            kernel = windows_kernel()
            self.server_handle = kernel.OpenProcess(0x1000, False, self.proc.pid)
            if not self.server_handle:
                raise ctypes.WinError(ctypes.get_last_error())
            stamp = handle_stamp(kernel, self.server_handle)
            if stamp != handle_stamp(kernel, int(self.proc._handle)):
                raise LiveFailure("server PID identity changed before ownership capture")
        except (OSError, LiveFailure) as error:
            self.evidence["cleanup"].setdefault("errors", []).append(f"server ownership capture: {error}")
            raise
        if stamp is None:
            raise LiveFailure("could not capture server process birth stamp")
        self.owned_pids[self.proc.pid] = stamp
        startup = min(self.deadline, time.monotonic() + 30)
        while time.monotonic() < startup:
            if self.proc.poll() is not None:
                raise LiveFailure(f"krino exited {self.proc.returncode}; see server.log")
            token = self.state / "operator.token"
            if token.is_file():
                self.token = token.read_text(encoding="utf-8").strip()
                try:
                    self.req("/api/desk", timeout=2)
                    return
                except (LiveFailure, OSError):
                    pass
            time.sleep(.2)
        raise LiveFailure("private server startup timed out")

    def remember_owned_processes(self):
        rows = process_tree()
        parents = {pid for pid, stamp in self.owned_pids.items() if process_stamp(pid) == stamp}
        while parents:
            children = {pid for pid, parent in rows.items()
                        if parent in parents and pid not in self.owned_pids}
            parents = set()
            for pid in children:
                stamp = process_stamp(pid)
                parent = rows[pid]
                parent_stamp = self.owned_pids[parent]
                if (stamp is not None and int(stamp) >= int(parent_stamp)
                        and process_tree().get(pid) == parent
                        and process_stamp(parent) == parent_stamp
                        and process_stamp(pid) == stamp):
                    self.owned_pids[pid] = stamp
                    parents.add(pid)

    def wait_for(self, label, predicate):
        while time.monotonic() < self.deadline:
            if self.proc.poll() is not None:
                raise LiveFailure(f"server exited while waiting for {label}")
            self.remember_owned_processes()
            value = predicate()
            if value:
                return value
            time.sleep(min(.5, max(0, self.deadline - time.monotonic())))
        raise LiveFailure(f"timeout waiting for {label}; no answers or result relays sent")

    def configure(self):
        self.agent = self.req("/api/agents", {
            "name": "M3 Native Reader", "role": "Reads private fixtures and reports them",
            "tool": self.args.tool, "model": self.args.model, "mode": "standing",
            "permissions": "read-only", "addons": [],
            "mcp_off": self.evidence["isolation"]["mcp_off"],
            "instructions": BOUNDARIES})["agent"]
        self.evidence["agent"] = self.agent

    def detail(self, sid):
        detail = self.req(f"/api/sessions/{sid}")
        write_json(self.root / "conversations" / f"{sid}.json", detail)
        return detail

    def settled(self, tid):
        desk = self.req("/api/desk")
        for item in desk.get("needs_you", []):
            if item.get("kind") in ("questions", "settled", "attention", "message_budget",
                                    "routine_paused", "stalled"):
                raise LiveFailure(f"unexpected intervention: {item}")
        task = next((t for t in desk["tasks"] if t["id"] == tid), None)
        if task and task["status"] in ("failed", "cancelled", "blocked"):
            raise LiveFailure(f"mission {tid} {task['status']}: {task.get('result')}")
        if not task or task["status"] != "done" or not task.get("owner_session"):
            return None
        detail = self.detail(task["owner_session"])
        runs = [r for r in detail["runs"] if r.get("task_id") == tid]
        if not runs or any(r.get("ended_at") is None for r in detail["runs"]):
            return None
        if not all(r.get("exit_code") == 0 and r.get("outcome") == "ok" for r in runs):
            raise LiveFailure(f"mission {tid} has unsuccessful native receipts: {runs}")
        return task, detail

    def mission(self, label, project):
        task = self.req("/api/missions", {
            "agent": self.agent["id"], "workspace": str(project),
            "title": f"M3 standing {label}", "brief": f"Report label {label}.\n{BOUNDARIES}",
            "done_when": f"Read fixture.txt and report {label} and its actual contents.",
            "permissions": "read-only"})["task"]
        self.evidence.setdefault("missions", {})[label] = task
        return task

    def finish_mission(self, task, label):
        task, detail = self.wait_for(f"standing {label} settled",
                                     lambda: self.settled(task["id"]))
        result = task.get("result") or ""
        project = "B" if label == "C" else "A"
        if label not in result or f"project {project}" not in result or not (
                "amber" in result and "cobalt" in result and
                re.search(r"\b7\b", result) and re.search(r"\b11\b", result)):
            raise LiveFailure(f"standing {label} did not report the real fixture: {result}")
        self.evidence["missions"][label] = task
        # Only general standing results are accepted. Routine results must settle themselves.
        if not task.get("reviewed"):
            self.req(f"/api/missions/{task['id']}/action", {"action": "accept"})
            self.actions["standing_acceptances"] += 1
        return task["owner_session"], detail

    def quiet_routine(self):
        self.routine = self.req("/api/routines", {
            "name": "M3 quiet native fixture", "workspace": str(self.projects[0]),
            "agent": self.agent["id"], "conversation": "continue", "enabled": False,
            "repeat": {"kind": "interval", "every_minutes": 10080},
            "pause_after_failures": 2,
            "mission": {"title": "M3 quiet routine", "brief": "Report label ROUTINE.\n" + BOUNDARIES,
                        "done_when": "Report ROUTINE and the actual fixture contents.", "priority": "p2"}
        })["routine"]
        request = {"revision": self.routine["revision"], "action": "run_now",
                   "request_id": "m3-native-" + uuid.uuid4().hex}
        self.evidence["routine_request"] = request
        receipt = self.req(f"/api/routines/{self.routine['id']}/action", request)["run"]
        self.evidence["routine_receipt"] = receipt

        def occurrence_done():
            detail = self.req(f"/api/routines/{self.routine['id']}")
            run = next((r for r in detail["runs"] if r["id"] == receipt["id"]), None)
            if run and run["status"] not in ("open", "succeeded"):
                raise LiveFailure(f"routine did not quietly succeed: {run}")
            return run if run and run["status"] == "succeeded" else None

        occurrence = self.wait_for("automatic quiet routine settlement", occurrence_done)
        self.evidence["occurrence"] = occurrence
        routine_detail = self.req(f"/api/routines/{self.routine['id']}")
        self.evidence["routine_detail"] = routine_detail
        sid = routine_session(routine_detail)
        detail = self.detail(sid)
        desk = self.req("/api/desk")
        channel = self.req(f"/api/projects/{self.routine['workspace_id']}")["channel"]
        subject = f"Routine result: {self.routine['name']} (T-{occurrence['task_id']})"
        result_posts = [m for m in channel if m.get("subject") == subject]
        reviews = [n for n in desk["needs_you"] if n.get("kind") == "review"
                   and n.get("task_id") == occurrence["task_id"]]
        self.evidence["routine_posts"] = result_posts
        self.evidence["routine_reviews"] = reviews
        self.evidence["checks"]["quiet_result_once"] = (
            occurrence["status"] == "succeeded" and len(result_posts) == 1 and not reviews
            and result_posts[0].get("from") == "system"
            and result_posts[0].get("body") == occurrence.get("result")
            and self.actions["routine_acceptances"] == 0)
        self.evidence["native"]["routine"] = self.native_receipt(sid, detail, occurrence["task_id"])
        return sid

    def native_receipt(self, sid, detail, tid):
        bound_runs = [{**r, "process_stamp": self.owned_pids.get(r.get("pid"))}
                      for r in detail["runs"] if r.get("task_id") == tid]
        events = []
        with contextlib.closing(sqlite3.connect(
                (self.state / "krino.db").as_uri() + "?mode=ro", uri=True, timeout=2)) as db:
            logs = dict(db.execute(
                "SELECT id,log_path FROM runs WHERE session_id=? AND task_id=?", (sid, tid)))
        # Bind each native lifecycle event to that exact immutable mission/run log.
        for run in bound_runs:
            log = pathlib.Path(logs[run["id"]])
            if not log.resolve().is_relative_to((self.state / "logs" / sid).resolve()):
                raise LiveFailure("native run log is outside the private conversation")
            run_events = []
            for line in log.read_text(encoding="utf-8", errors="replace").splitlines():
                try:
                    event = json.loads(line)
                except ValueError:
                    continue
                if event.get("type") in ("session.start", "session.resume", "result"):
                    run_events.append(event)
            if not native_identity(run_events, sid):
                raise LiveFailure(f"native session identity missing/mismatched for run {run['id']}")
            events.extend({"run_id": run["id"], "event": event} for event in run_events)
        receipt = {"session_id": sid, "task_id": tid, "bound_runs": bound_runs,
                   "native_events": events}
        if not bound_runs or not events:
            raise LiveFailure(f"missing actual native lifecycle/run receipts for {sid} mission {tid}")
        return receipt

    def terminal_queue_snapshot(self, task_id):
        task = next(t for t in self.req("/api/desk")["tasks"] if t["id"] == task_id)
        with contextlib.closing(sqlite3.connect(
                (self.state / "krino.db").as_uri() + "?mode=ro", uri=True, timeout=2)) as db:
            runs = [{"task_id": r[0], "started_at": r[1]} for r in db.execute(
                "SELECT task_id,started_at FROM runs WHERE task_id=?", (task_id,))]
            assigned_at = [r[0] for r in db.execute(
                "SELECT at FROM audit WHERE action='task.claim' AND subject=? ORDER BY id",
                (f"T-{task_id}",))]
        return task, runs, assigned_at

    def terminal(self, a_session):
        self.terminal_open_pending = True
        self.req(f"/api/sessions/{a_session}/open", {})

        def interactive_started():
            detail = self.detail(a_session)
            return next((r for r in detail["runs"] if r["kind"] == "interactive"
                         and r.get("ended_at") is None and r.get("pid") in self.owned_pids
                         and process_stamp(r["pid"]) == self.owned_pids[r["pid"]]), None)

        interactive = self.wait_for("live owned interactive run", interactive_started)
        pid = interactive["pid"]
        self.interactive_pids.add(pid)
        self.terminal_open_pending = False
        b = self.mission("B", self.projects[0])
        observation_end = min(self.deadline, time.monotonic() + 5)
        observations = []
        self.evidence["terminal_observations"] = observations
        self.evidence["checks"]["terminal_excluded_dispatch"] = False

        def observe_queue(closed=None):
            task, runs, assigned_at = self.terminal_queue_snapshot(b["id"])
            excluded = terminal_excludes_task(task, runs)
            alive = process_stamp(pid) == self.owned_pids[pid]
            observations.append({"at": time.time(), "task": task, "excluded": excluded,
                                 "runs": runs, "assignment_times": assigned_at,
                                 "terminal_alive": alive})
            if closed is None and not alive:
                # Close may race the snapshot; compare durable timestamps instead of poll order.
                closed = next((r for r in self.detail(a_session)["runs"]
                               if r["id"] == interactive["id"] and r.get("ended_at")), None)
            valid = (excluded and not assigned_at if alive or closed is None else
                     assignment_after_close(task, assigned_at, closed))
            if not valid:
                self.evidence["checks"]["terminal_excluded_dispatch"] = False
                raise LiveFailure("terminal ownership did not exclude standing B")
            return alive

        while time.monotonic() < observation_end:
            self.remember_owned_processes()
            if not observe_queue():
                raise LiveFailure("interactive terminal closed before the ready handoff")
            time.sleep(.5)
        self.evidence["checks"]["terminal_excluded_dispatch"] = (
            len(observations) >= 2 and all(o["excluded"] and o["terminal_alive"] for o in observations))
        ready = {"pid": pid, "session_id": a_session, "run_id": interactive["id"],
                 "queued_task_id": b["id"], "krino_pid": self.proc.pid}
        self.evidence["terminal_ready"] = ready
        write_json(pathlib.Path(self.args.evidence_dir).resolve() / "terminal-ready.json", ready)
        print(f"Terminal ready: PID {pid}; close ONLY this owned terminal cleanly with /exit.", flush=True)

        def naturally_closed():
            detail = self.detail(a_session)
            run = next(r for r in detail["runs"] if r["id"] == interactive["id"])
            observe_queue(run if run.get("ended_at") else None)
            return run if run.get("ended_at") and process_stamp(pid) != self.owned_pids[pid] else None

        closed = self.wait_for("operator's natural terminal close (never Stop/kill)", naturally_closed)
        self.evidence["terminal_close"] = closed

        def dispatched():
            snapshot = self.terminal_queue_snapshot(b["id"])
            return snapshot if snapshot[0].get("owner_session") and snapshot[1] else None

        task, _, assigned_at = self.wait_for("standing B assignment receipt after close", dispatched)
        self.evidence["terminal_assignment"] = {"task": task, "assignment_times": assigned_at}
        if not assignment_after_close(task, assigned_at, closed):
            self.evidence["checks"]["terminal_excluded_dispatch"] = False
            raise LiveFailure("standing B assignment/task update predates terminal close")
        b_session, detail = self.finish_mission(b, "B")
        b_runs = [r for r in detail["runs"] if r.get("task_id") == b["id"]]
        self.evidence["checks"]["clean_close_releases_queue"] = clean_terminal_release(
            closed, b_runs, a_session, b_session)
        return b, b_session, detail

    def scenario(self):
        self.configure()
        routine_session = self.quiet_routine()
        a = self.mission("A", self.projects[0])
        a_session, a_detail = self.finish_mission(a, "A")
        self.evidence["native"]["A"] = self.native_receipt(a_session, a_detail, a["id"])
        if self.args.terminal_smoke:
            b, b_session, b_detail = self.terminal(a_session)
        else:
            b = self.mission("B", self.projects[0])
            b_session, b_detail = self.finish_mission(b, "B")
        self.evidence["native"]["B"] = self.native_receipt(b_session, b_detail, b["id"])
        bound_runs = [r for r in b_detail["runs"] if r.get("task_id") in (a["id"], b["id"])]
        self.evidence["checks"]["same_native_conversation"] = (
            a_session == b_session and len(bound_runs) >= 2
            and any(r.get("task_id") == b["id"] for r in bound_runs)
            and b_session != routine_session)
        c = self.mission("C", self.projects[1])
        c_session, c_detail = self.finish_mission(c, "C")
        self.evidence["native"]["C"] = self.native_receipt(c_session, c_detail, c["id"])
        lanes = self.req(f"/api/agents/{self.agent['id']}/queues")["agent_queues"]["lanes"]
        self.evidence["lanes"] = lanes
        self.evidence["checks"]["routine_private_conversation"] = (
            routine_session not in (a_session, b_session, c_session))
        lane_a = next((l for l in lanes if l.get("session_id") == a_session), None)
        lane_c = next((l for l in lanes if l.get("session_id") == c_session), None)
        self.evidence["checks"]["project_separated"] = (
            c_session != a_session and lane_a is not None and lane_c is not None
            and lane_a["project_id"] != lane_c["project_id"])
        self.evidence["checks"]["native_receipts"] = all(
            n["session_id"] and n["native_events"] and n["bound_runs"]
            and all(r.get("exit_code") == 0 and r.get("outcome") == "ok"
                    and r.get("task_id") == n["task_id"] and r.get("process_stamp") is not None
                    for r in n["bound_runs"])
            for n in self.evidence["native"].values())
        desk = self.req("/api/desk")
        self.evidence["final_desk"] = desk
        self.evidence["checks"]["read_only_no_relay"] = (
            all(s["permissions"] == "read-only" for s in desk["sessions"])
            and self.actions["routine_acceptances"] == 0
            and self.actions["reply_relays"] == self.actions["human_answers"] == 0
            and all((p / "fixture.txt").read_text(encoding="utf-8") == self.fixtures[str(p)]
                    and sorted(x.name for x in p.iterdir()) == ["fixture.txt"] for p in self.projects))

    def close(self):
        cleanup = self.evidence["cleanup"]
        cleanup.setdefault("errors", [])
        try:
            can_terminate_descendants = not self.terminal_open_pending
            if self.terminal_open_pending:
                cleanup["errors"].append(
                    "terminal Open outcome/identity unresolved; skipping session Stop and child termination")
            try:
                self.remember_owned_processes()
            except (OSError, sqlite3.Error) as error:
                cleanup["errors"].append(f"process discovery: {error}")
                can_terminate_descendants = can_terminate_descendants and not self.interactive_pids
            protected = set(self.interactive_pids)
            try:
                rows = process_tree()
            except OSError as error:
                cleanup["errors"].append(f"process discovery: {error}")
                can_terminate_descendants = can_terminate_descendants and not self.interactive_pids
                rows = {}
            while True:
                expanded = protected | {pid for pid, parent in rows.items() if parent in protected}
                if expanded == protected:
                    break
                protected = expanded
            if self.proc and self.proc.poll() is None:
                try:
                    if can_terminate_descendants:
                        for session in self.req("/api/desk", timeout=3).get("sessions", []):
                            # A timed-out interactive close is a blocked gate, never simulated by Stop.
                            if any(process_stamp(pid) == self.owned_pids.get(pid)
                                   for pid in self.interactive_pids):
                                continue
                            self.req(f"/api/sessions/{session['id']}/stop", {}, timeout=3)
                except (LiveFailure, OSError) as error:
                    cleanup["errors"].append(f"stop private sessions: {error}")
                try:
                    # Popen retains the launched process handle even if ownership capture failed.
                    self.proc.terminate()
                except OSError as error:
                    cleanup["errors"].append(f"server termination: {error}")
                try:
                    self.proc.wait(timeout=10)
                except (OSError, subprocess.TimeoutExpired) as error:
                    cleanup["errors"].append(f"server wait: {error}")
            cleanup["terminated"] = []
            for pid, stamp in reversed(list(self.owned_pids.items())):
                if (can_terminate_descendants and pid not in protected
                        and (not self.proc or pid != self.proc.pid)):
                    try:
                        if terminate_owned_process(pid, stamp):
                            cleanup["terminated"].append({"pid": pid, "process_stamp": stamp})
                    except OSError as error:
                        cleanup["errors"].append(f"exact PID {pid}: {error}")
            end = time.monotonic() + 10
            while time.monotonic() < end and any(
                    process_stamp(pid) == stamp for pid, stamp in self.owned_pids.items()):
                time.sleep(.1)
            cleanup["processes"] = [{"pid": pid, "process_stamp": stamp,
                                     "alive": process_stamp(pid) == stamp}
                                    for pid, stamp in self.owned_pids.items()]
            cleanup["remaining_pids"] = [p["pid"] for p in cleanup["processes"] if p["alive"]]
            with socket.socket() as sock:
                sock.settimeout(1)
                cleanup["port_closed"] = sock.connect_ex(("127.0.0.1", self.port)) != 0
            cleanup["port"] = self.port
            self.evidence["checks"].update(
                owned_processes_stopped=not cleanup["remaining_pids"] and not cleanup["errors"],
                owned_port_closed=cleanup["port_closed"])
            self.evidence["seconds"] = round(time.monotonic() - self.started, 2)
        finally:
            try:
                if getattr(self, "server_handle", None):
                    windows_kernel().CloseHandle(self.server_handle)
                    self.server_handle = None
            finally:
                if self.log:
                    self.log.close()


class QueueDomTests(unittest.TestCase):
    def run_dom(self, scenario):
        source = pathlib.Path(__file__).resolve().parents[1] / "ui"
        script = r"""
const fs = require('fs'), vm = require('vm'), assert = require('assert/strict');
const uiDir = process.argv[2];
const source = [`${uiDir}/app.js`, ...fs.readdirSync(`${uiDir}/modules`).sort().map(f => `${uiDir}/modules/${f}`)]
  .map(f => fs.readFileSync(f, 'utf8')).join('\n');
class Element {
  constructor(...kids) { this.children = kids.flat(Infinity).filter(x => x != null && x !== false); this.dataset = {}; }
  appendChild(kid) { this.children.push(kid); return kid; }
  replaceChildren(...kids) { this.children = kids.flat(Infinity); }
  addEventListener(name, handler) { this[name] = handler; }
  get textContent() { return this.children.map(x => x instanceof Element ? x.textContent : String(x)).join(''); }
  set textContent(value) { this.children = [String(value)]; }
}
const boxes = new Map(), session = {id:'B', name:'B', state:'running', activity:'Mutable callback activity', agent_id:'writer'};
const data = {sessions:[session], workspaces:[], needs_you:[], standing_queues:[], tasks:[], routines:[]};
const context = {
  h:(tag, attrs, ...kids) => Object.assign(new Element(kids), {tag, attrs}), icon:()=>'', timeEl:()=>'', enc:encodeURIComponent,
  desk:()=>data, sessionById:id=>id===session.id?session:null, agentById:()=>({name:'Writer'}), agentLabel:()=>'', agentChip:()=>null,
  taskById:()=>null, taskCode:id=>`T-${id}`, sessionTitle:s=>s.name, sessionProject:()=>'', wsName:()=>'', wsPath:x=>x,
  splitName:s=>({name:s.name}), isAssistantSession:()=>false, assistantSessionId:()=>null,
  sessLink:()=>new Element('B'), openSessionBtn:()=>null, shownWorkflow:()=>null, terminalBtn:()=>null, stopBtn:()=>null,
  sigOf:(...x)=>JSON.stringify(x), busy:()=>false, updateTitle:()=>{}, scheduleById:()=>null, needKind:n=>n.kind,
  normPath:x=>x, cap:x=>x, permLabel:x=>x, TOOL_LABEL:{}, PERM_LABEL:{}, WAITING_TEXT:{reply:'Waiting for reply'},
  STATE_WORD:{running:'Running'}, sv:{}, ap:{detail:{agent:{id:'writer'}, missions:[], sessions:[session]}},
  ui:{msgOpen:new Set(), listOpen:new Set(), followOpen:new Set(), reassignOpen:new Set(), noteOpen:new Set(), done:new Map(), formOpen:new Map()},
  $:sel=>{if(!boxes.has(sel)) boxes.set(sel,new Element()); return boxes.get(sel);},
  setSig:(el,sig)=>{if(el.dataset.sig===sig)return false;el.dataset.sig=sig;return true;},
  firstLine:x=>x?.split('\n')[0]||'', needKey:()=> 'need:B', KIND_ORDER:{},
  isQueued:()=>false, sepEl:()=>new Element(' '),
  STATE_RANK:{running:0,needs_you:1,idle:2,stopped:3}, toMs:()=>0, inProject:()=>true,
  missionAgents:()=>[], reconcile:(box,items)=>{box.items=items;box.replaceChildren(...items.map(x=>x.render()));},
  needCard:()=>new Element('Waiting card'), renderAgentQueues:()=>new Element('queues'),
  details:()=>null, technicalDetails:()=>null, plural:(n,s)=>`${n} ${s}${n===1?'':'s'}`, byName:()=>0, document:{}, location:{}, console,
  taskView:{loading:true,detail:{messages:[]}}, taskBranches:()=>[], sessionName:()=>'', TASK_STATUS_CLS:{},
  taskStatusLabel:t=>t.status, priLabel:()=>'', ORIGIN_LABEL:{}, closeX:()=>null, truncate:x=>x,
  taskSection:(label,body)=>new Element(label,body), renderMailFeed:()=>{}, confirmBtn:o=>Object.assign(new Element(o.label),{attrs:{class:o.cls}}),
  store:{desk:data}, md:x=>new Element(x), expandable:x=>x, isLong:()=>false, isDirectMail:()=>false,
  emptyEl:()=>new Element('Empty'), newWorkBtn:()=>null, DONE_LIMIT:10, priRank:()=>0,
  WORK_COLS:[{id:'ready'},{id:'working'},{id:'needs'},{id:'blocked'},{id:'done'}], taskChip:()=>new Element('Mission'), isLimit:n=>['message_budget','watch_budget'].includes(n.kind),
  latestAttempt:()=>null, canPreviewRef:()=>false, refPreviewControls:()=>null,
  act:(button,run)=>run(), api:(...args)=>{context.lastAction=args;},
  personal:()=>({product:'Krino', assistant:'Assistant'}), assistantName:()=>'Assistant', hasPendingSend:()=>false
};
vm.createContext(context);
// Arrow-function constants the extracted functions rely on, taken from the real source.
for(const name of ['isWorkflow','sessionMission','assistantConversation']) {
  const start = source.indexOf(`const ${name} = `);
  assert(start>=0, name);
  vm.runInContext(source.slice(start, start + source.slice(start).search(/\r?\n\r?\n/)).replace(/^const /, 'var '), context);
}
for(const name of ['workflows','missionReport','activityText','stateBadge','agentMeta','agentCard','renderSessionHead','taskFoot','queueItem','convoRow','renderAgentActivity','renderNeedsInto','needItem','sortedNeeds','needHead','buildFamilies','flatten','familyEl','renderAgents','renderTaskDialog','boundStep','missionDeliverables','stopBtn','mailItem','renderCounts','boardStatus','missionProgress','renderWork']) {
  const start = source.indexOf(`function ${name}(`);
  assert(start>=0, name);
  const end = source.indexOf('\n}',start)+2;
  vm.runInContext(source.slice(start,end),context);
}
for(const name of ['plainPreview','finishedConversation']) {
  const start=source.indexOf(`function ${name}(`);
  if(start>=0) vm.runInContext(source.slice(start,source.indexOf('\n}',start)+2),context);
}
// renderAgents marks the Conversation history stale; load the real one-line function over its module state.
vm.runInContext('var directory;', context);
{
  const start=source.indexOf('function staleConversationDirectory(');
  assert(start>=0,'staleConversationDirectory');
  vm.runInContext(source.slice(start,source.indexOf('\n',start)),context);
}
const phrase='Queued \u2014 not started; queue paused';
if(process.argv[3]==='hardening-home') {
  const mission={id:1,code:'T-1',status:'done',reviewed:true};
  context.taskById=id=>id===1?mission:null;
  Object.assign(session,{state:'idle',task_id:1});
  const visible=()=>{context.renderAgents();return boxes.get('#agents-list').items.some(i=>i.key==='fam:B');};
  assert.equal(visible(),false,'accepted idle one-shot must collapse');
  assert.equal(boxes.get('#agents-more').textContent,'Show 1 finished or stopped conversation');
  for(const status of ['done','cancelled']) {
    mission.status=status; assert.equal(visible(),false);
  }
  mission.reviewed=false; assert.equal(visible(),true,'unreviewed result remains visible'); mission.reviewed=true;
  for(const state of ['running','needs_you']) {session.state=state;assert.equal(visible(),true);}
  session.state='idle';
  for(const [key,value] of [['pending','message'],['draining',true],['attention',{message:'Help'}]]) {
    session[key]=value;assert.equal(visible(),true,key);delete session[key];
  }
  context.isAssistantSession=()=>true;assert.equal(visible(),true);context.isAssistantSession=()=>false;
  data.standing_queues=[{session_id:'B'}];assert.equal(visible(),true);data.standing_queues=[];
  data.routines=[{session_id:'B',archived:true}];assert.equal(visible(),true);data.routines=[];
  context.ui.showStopped=true;assert.equal(visible(),true);context.ui.showStopped=false;
  // A finished parent must not conceal a working child.
  data.sessions.push({id:'child',parent_id:'B',state:'running'});
  assert.equal(visible(),true);
} else if(process.argv[3]==='hardening-preview') {
  for(const [input,want] of [
    ['# **Done**: __evidence__ in `file.rs`','Done: evidence in file.rs'],
    ['## Heading\r\nnext line','Heading next line'],
    ['plain_text and #123','plain_text and #123'],
    ['**<img src=x onerror=alert(1)>**','<img src=x onerror=alert(1)>']
  ]) {
    session.activity=input;assert.equal(context.activityText(session),want);
    assert(context.agentCard(session,0).textContent.includes(want));
  }
} else if(process.argv[3]==='hardening-stop') {
  const elements=el=>[el,...el.children.flatMap(k=>k instanceof Element?elements(k):[])];
  for(const [state,pending,draining,danger] of [
    ['idle',null,false,false],['needs_you',null,false,false],['running',null,false,true],
    ['idle','message',false,true],['idle',null,true,true]
  ]) {
    Object.assign(session,{state,pending,draining});
    const stop=elements(context.agentCard(session,0)).find(el=>el.textContent==='Stop');
    assert(stop);assert.equal(stop.attrs.class.includes('btn-danger'),danger,JSON.stringify({state,pending,draining}));
  }
} else if(process.argv[3]==='hardening-board') {
  context.wsName=()=> 'Hardening';
  assert(context.mailItem({id:1,from:'system',workspace:'C:\\repo',subject:'Done'}).textContent.includes('Hardening'));
  assert(!context.mailItem({id:2,from:'system',subject:'Done'}).textContent.includes('Hardening'));
} else if(process.argv[3]==='hardening-counts') {
  for(const n of [0,1,3]) {
    data.tasks=[{id:99,status:'done'},...Array.from({length:n},(_,id)=>({id,status:'open'}))];
    context.renderCounts();context.renderWork();
    assert(boxes.get('#counts').textContent.includes(`${n} open mission`));
    assert.equal(boxes.get('#work-count').textContent,`${n} open`);
  }
} else if(process.argv[3]==='queue') {
  const mission={id:2,title:'B',code:'T-2',activated:false,queue_state:'queued_not_started',held_reason:phrase};
  const lane={agent_id:'writer',project_id:1,revision:2,paused:true,session_id:'B',current_mission:mission,entries:[mission]};
  let text=context.queueItem(lane).textContent;
  assert(text.includes(phrase),text);
  assert(!text.includes('Running/current'),text);
  assert(!text.includes('Held'),text);
  mission.activated=true; delete mission.queue_state; delete mission.held_reason;
  assert(context.queueItem(lane).textContent.includes('Running/current'));
} else if(process.argv[3]==='task-start') {
  const task={id:2,title:'Preparation hold',status:'blocked',auto:false,owner_session:null};
  context.ui.taskOpen=2;
  context.taskById=()=>task;
  const buttons=el=>el.children.flatMap(kid=>kid instanceof Element?[kid,...buttons(kid)]:[]);
  for(const [status,auto,owner,want] of [
    ['blocked',false,null,true], ['open',false,null,true], ['open',true,null,true],
    ['blocked',true,null,false], ['blocked',false,'B',false], ['open',false,'B',false],
    ['active',false,null,false], ['done',false,null,false], ['cancelled',false,null,false]
  ]) {
    Object.assign(task,{status,auto,owner_session:owner});
    context.renderTaskDialog();
    const start=buttons(boxes.get('#task-body')).find(el=>el.textContent==='Start');
    assert.equal(!!start,want,JSON.stringify({status,auto,owner}));
    if(start) {
      start.click();
      assert.equal(JSON.stringify(context.lastAction),JSON.stringify(['POST','/api/tasks/2/action',{action:'start'}]));
    }
  }
} else {
  const reason='Stopping: waiting for admitted Krino calls';
  for(const state of ['running','needs_you','idle','stopped']) {
    session.state=state; session.draining=true; session.quarantine_reason=reason;
    assert.equal(context.activityText(session),reason);
    assert(context.agentCard(session,0).textContent.includes(reason));
    context.renderSessionHead(session);
    assert(boxes.get('#sv-head').textContent.includes(reason));
    assert(context.taskFoot({id:2,owner_session:'B',note:'old task note'},'working').textContent.includes(reason));
    assert(context.needHead('alert','Waiting',{session_id:'B'}).textContent.includes(reason));
    assert(context.queueItem({agent_id:'writer',project_id:1,session_id:'B',entries:[]}).textContent.includes(reason));
    assert(context.queueItem({agent_id:'writer',project_id:1,entries:[{owner_session:'B'}]}).textContent.includes(reason),'fresh worker quarantine');
  }
  session.draining=false; session.quarantine_reason=null; context.renderSessionHead(session);
  assert(!boxes.get('#sv-head').textContent.includes(reason),'detail must repaint on quarantine change alone');
  context.renderAgentActivity(false); const before=boxes.get('#ae-activity').dataset.sig;
  session.quarantine_reason=reason; context.renderAgentActivity(false);
  assert.notEqual(boxes.get('#ae-activity').dataset.sig,before,'agent queue must repaint');
  session.draining=true; session.quarantine_reason=null;
  assert.equal(context.activityText(session),reason,'draining-only fallback must remain actionable');
  const waiting=new Element();
  session.draining=false; session.quarantine_reason=null;
  context.renderNeedsInto(waiting,[{session_id:'B'}],null);
  const waitBefore=waiting.items[0].sig;
  session.quarantine_reason=reason;
  context.renderNeedsInto(waiting,[{session_id:'B'}],null);
  assert.notEqual(waiting.items[0].sig,waitBefore,'Waiting cards must repaint on quarantine alone');
  context.ui.showStopped=true;
  session.draining=false; session.quarantine_reason=null;
  context.renderAgents();
  const workingBefore=boxes.get('#agents-list').items[0].sig;
  session.draining=true;
  context.renderAgents();
  assert.notEqual(boxes.get('#agents-list').items[0].sig,workingBefore,'Working list must repaint on draining alone');
}
console.log(`PASS ${process.argv[3]} DOM rendering and reconciliation`);
"""
        result = subprocess.run(["node", "-", str(source), scenario], input=script,
                                text=True, capture_output=True, timeout=30)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    def test_bound_paused_queue_never_looks_running(self):
        self.run_dom("queue")

    def test_hardening_finished_conversations_collapse_without_hiding_live_work(self):
        self.run_dom("hardening-home")

    def test_hardening_activity_previews_are_plain_single_line_text(self):
        self.run_dom("hardening-preview")

    def test_hardening_idle_stop_button_is_neutral(self):
        self.run_dom("hardening-stop")

    def test_hardening_board_cards_identify_their_project(self):
        self.run_dom("hardening-board")

    def test_hardening_mission_counts_explicitly_say_open(self):
        self.run_dom("hardening-counts")

    def test_quarantine_precedence_and_reconciliation(self):
        self.run_dom("quarantine")

    def test_unowned_manual_preparation_hold_offers_start_action(self):
        self.run_dom("task-start")


class EvidenceTests(unittest.TestCase):
    def validate(self, record):
        validator = globals().get("validate_evidence")
        self.assertTrue(callable(validator), "validate_evidence is not implemented")
        return validator(record)

    def good(self, terminal=False):
        checks = dict.fromkeys((
            "quiet_result_once", "routine_private_conversation",
            "same_native_conversation", "project_separated",
            "read_only_no_relay", "native_receipts",
            "owned_processes_stopped", "owned_port_closed"), True)
        if terminal:
            checks.update(terminal_excluded_dispatch=True, clean_close_releases_queue=True)
        return {"terminal_smoke": terminal, "checks": checks}

    def test_missing_checks_fail_closed(self):
        self.assertIn("quiet_result_once", self.validate({}))

    def test_each_false_check_fails(self):
        for gate in self.good()["checks"]:
            with self.subTest(gate=gate):
                record = self.good()
                record["checks"][gate] = False
                self.assertIn(gate, self.validate(record))

    def test_truthy_non_boolean_is_not_proof(self):
        record = self.good()
        record["checks"]["native_receipts"] = "true"
        self.assertIn("native_receipts", self.validate(record))

    def test_terminal_requires_both_close_gates(self):
        record = self.good()
        record["terminal_smoke"] = True
        self.assertEqual(set(self.validate(record)),
                         {"terminal_excluded_dispatch", "clean_close_releases_queue"})

    def test_all_true_passes(self):
        self.assertEqual(self.validate(self.good()), [])
        self.assertEqual(self.validate(self.good(True)), [])

    def test_cleanup_errors_fail_even_with_all_gates_true(self):
        record = self.good()
        record["cleanup"] = {"errors": ["process discovery failed"]}
        self.assertIn("owned_processes_stopped", self.validate(record))


class ArgumentTests(unittest.TestCase):
    def test_timeout_bounds(self):
        parser = globals().get("timeout_seconds")
        self.assertTrue(callable(parser), "timeout validation is not implemented")
        for value in ("29", "3601", "no", "30.5"):
            with self.subTest(value=value), self.assertRaises(argparse.ArgumentTypeError):
                parser(value)
        self.assertEqual(parser("30"), 30)
        self.assertEqual(parser("3600"), 3600)

    def test_fake_and_unrecognized_executables_rejected_without_launch(self):
        resolver = globals().get("real_cli")
        self.assertTrue(callable(resolver), "real CLI validation is not implemented")
        with tempfile.TemporaryDirectory() as directory:
            for name in ("fake_agent.exe", "unrelated.exe", "copilot.exe"):
                path = pathlib.Path(directory) / name
                path.write_bytes(b"not a real CLI")
                with self.subTest(name=name), self.assertRaises(ValueError):
                    resolver("copilot", str(path))


class NativeReceiptTests(unittest.TestCase):
    def test_routine_uses_definition_private_pointer_not_occurrence(self):
        helper = globals().get("routine_session")
        self.assertTrue(callable(helper), "routine API receipt binding is not implemented")
        detail = {"routine": {"session_id": "routine-private"}, "runs": [
            {"id": 1, "task_id": 1, "status": "succeeded"}]}
        self.assertEqual(helper(detail), "routine-private")
        with self.assertRaises(LiveFailure):
            helper({"routine": {"session_id": None}})

    def test_native_lifecycle_must_match_requested_session(self):
        helper = globals().get("native_identity")
        self.assertTrue(callable(helper), "native identity binding is not implemented")
        resume = {"type": "session.resume", "data": {"resumeTime": "2026-12-03T01:22:32Z"}}
        result = {"type": "result", "sessionId": "A", "exitCode": 0}
        start = {"type": "session.start", "data": {"sessionId": "A"}}
        self.assertTrue(helper([start, result], "A"))
        self.assertFalse(helper([{**start, "data": {"sessionId": "B"}}, result], "A"))
        self.assertTrue(helper([resume, result], "A"))
        self.assertFalse(helper([resume, {**result, "sessionId": "B"}], "A"))
        self.assertFalse(helper([resume, {**result, "exitCode": 1}], "A"))
        self.assertFalse(helper([result], "A"))
        self.assertFalse(helper([{"type": "session.start", "data": {"sessionId": "A"}}], "A"))
        self.assertFalse(helper([], "A"))
        self.assertFalse(helper([{"type": "session.start", "data": {"sessionId": "B"}}], "A"))
        self.assertFalse(helper([{"type": "session.start", "data": {}}], "A"))


class TerminalReceiptTests(unittest.TestCase):
    def test_only_clean_close_before_same_conversation_dispatch_passes(self):
        helper = globals().get("clean_terminal_release")
        self.assertTrue(callable(helper), "terminal close receipt validation is not implemented")
        close = {"exit_code": 0, "ended_at": "2026-12-03T02:00:00Z"}
        runs = [{"started_at": "2026-12-03T02:00:01Z"}]
        self.assertTrue(helper(close, runs, "A", "A"))
        self.assertFalse(helper({**close, "exit_code": 1}, runs, "A", "A"))
        self.assertFalse(helper(close, runs, "A", "different"))
        self.assertFalse(helper(close, [], "A", "A"))
        self.assertFalse(helper(close, [{"started_at": "2026-12-03T01:59:59Z"}], "A", "A"))

    def test_queued_task_must_be_unassigned_and_have_no_run_anywhere(self):
        helper = globals().get("terminal_excludes_task")
        self.assertTrue(callable(helper), "terminal exclusion validation is not implemented")
        task = {"id": 3, "owner_session": None, "status": "open"}
        self.assertTrue(helper(task, []))
        self.assertFalse(helper({**task, "owner_session": "other-session"}, []))
        self.assertFalse(helper({**task, "status": "active"}, []))
        self.assertFalse(helper(task, [{"task_id": 3, "session_id": "escaped"}]))
        self.assertTrue(helper(task, [{"task_id": 2, "session_id": "A"}]))


class ReviewRegressionTests(unittest.TestCase):
    def cleanup_harness(self):
        harness = object.__new__(LiveM3)
        harness.evidence = {"cleanup": {}, "checks": {}}
        harness.owned_pids = {}
        harness.interactive_pids = set()
        harness.terminal_open_pending = False
        harness.proc = harness.log = harness.server_handle = None
        harness.port = 12345
        harness.started = time.monotonic()
        return harness

    def test_discovery_failure_between_open_and_registration_skips_stop_and_child_kill(self):
        for cleanup_discovery_fails in (False, True):
            with self.subTest(cleanup_discovery_fails=cleanup_discovery_fails):
                harness = self.cleanup_harness()
                harness.owned_pids = {10: 100, 30: 300}
                harness.proc = mock.Mock(pid=10)
                harness.proc.poll.return_value = None
                harness.deadline = time.monotonic() + 30
                harness.req = mock.Mock(return_value={"sessions": [{"id": "A"}]})
                discovery_error = OSError("snapshot denied before registration")
                with mock.patch.object(harness, "remember_owned_processes",
                                       side_effect=[discovery_error,
                                                    discovery_error if cleanup_discovery_fails else None]), \
                        mock.patch(__name__ + ".process_tree", return_value={30: 10}), \
                        mock.patch(__name__ + ".process_stamp", return_value=None), \
                        mock.patch(__name__ + ".terminate_owned_process") as terminate, \
                        mock.patch(__name__ + ".socket.socket") as sock:
                    sock.return_value.__enter__.return_value.connect_ex.return_value = 1
                    with self.assertRaisesRegex(OSError, "snapshot denied before registration"):
                        harness.terminal("A")
                    self.assertEqual(harness.interactive_pids, set())
                    harness.close()
                self.assertFalse(any("/stop" in call.args[0] for call in harness.req.call_args_list))
                terminate.assert_not_called()
                self.assertIs(harness.terminal_open_pending, True)
                self.assertTrue(harness.evidence["cleanup"]["errors"])
                self.assertIs(harness.evidence["checks"]["owned_processes_stopped"], False)
                harness.proc.terminate.assert_called_once_with()
                harness.proc.wait.assert_called_once_with(timeout=10)

    def test_ambiguous_open_response_keeps_terminal_protection_pending(self):
        harness = self.cleanup_harness()
        harness.owned_pids = {10: 100, 30: 300}
        harness.proc = mock.Mock(pid=10)
        harness.proc.poll.return_value = None

        def request(path, *args, **kwargs):
            if path == "/api/sessions/A/open":
                raise ConnectionResetError("Open response lost")
            return {"sessions": [{"id": "A"}]}

        harness.req = mock.Mock(side_effect=request)
        with mock.patch.object(harness, "remember_owned_processes"), \
                mock.patch(__name__ + ".process_tree", return_value={30: 10}), \
                mock.patch(__name__ + ".process_stamp", return_value=None), \
                mock.patch(__name__ + ".terminate_owned_process") as terminate, \
                mock.patch(__name__ + ".socket.socket") as sock:
            sock.return_value.__enter__.return_value.connect_ex.return_value = 1
            with self.assertRaisesRegex(ConnectionResetError, "Open response lost"):
                harness.terminal("A")
            self.assertEqual(harness.interactive_pids, set())
            harness.close()
        self.assertFalse(any("/stop" in call.args[0] for call in harness.req.call_args_list))
        terminate.assert_not_called()
        self.assertIs(harness.terminal_open_pending, True)
        self.assertTrue(harness.evidence["cleanup"]["errors"])
        self.assertIs(harness.evidence["checks"]["owned_processes_stopped"], False)
        harness.proc.terminate.assert_called_once_with()
        harness.proc.wait.assert_called_once_with(timeout=10)

    def test_non_windows_live_launch_fails_before_popen(self):
        with tempfile.TemporaryDirectory() as directory:
            args = argparse.Namespace(krino=__file__, timeout=30, tool="copilot",
                                      copilot="copilot", model="unused", terminal_smoke=False)
            harness = LiveM3(args, pathlib.Path(directory))
            try:
                with mock.patch(__name__ + ".os", wraps=os) as platform, \
                        mock.patch(__name__ + ".disabled_servers", return_value=[]), \
                        mock.patch(__name__ + ".subprocess.Popen",
                                   side_effect=LiveFailure("Popen must not run")) as popen:
                    platform.name = "posix"
                    with self.assertRaisesRegex(LiveFailure, "live runs require Windows"):
                        harness.start()
                    popen.assert_not_called()
            finally:
                if harness.log:
                    harness.log.close()

    def test_protected_terminal_discovery_failure_never_terminates_children(self):
        for failure in ("adoption", "protection"):
            with self.subTest(failure=failure):
                harness = self.cleanup_harness()
                harness.owned_pids = {20: 200, 30: 300, 40: 400}
                harness.interactive_pids = {20}
                harness.proc = mock.Mock(pid=10)
                harness.proc.poll.return_value = None
                harness.req = mock.Mock(return_value={"sessions": [{"id": "interactive"}]})
                discovery = OSError("snapshot denied")
                with mock.patch.object(harness, "remember_owned_processes",
                                       side_effect=discovery if failure == "adoption" else None), \
                        mock.patch(__name__ + ".process_tree", side_effect=discovery
                                   if failure == "protection" else None, return_value={30: 20}), \
                        mock.patch(__name__ + ".process_stamp", return_value=None), \
                        mock.patch(__name__ + ".terminate_owned_process") as terminate, \
                        mock.patch(__name__ + ".os", wraps=os) as platform, \
                        mock.patch(__name__ + ".socket.socket") as sock:
                    platform.name = "nt"
                    sock.return_value.__enter__.return_value.connect_ex.return_value = 1
                    harness.close()
                terminate.assert_not_called()
                harness.proc.terminate.assert_called_once_with()
                harness.proc.wait.assert_called_once_with(timeout=10)
                self.assertFalse(any("/stop" in call.args[0] for call in harness.req.call_args_list),
                                 "session Stop must not bypass ambiguous descendant protection")
                self.assertIn("snapshot denied", " ".join(harness.evidence["cleanup"]["errors"]))
                self.assertIs(harness.evidence["checks"]["owned_processes_stopped"], False)
                self.assertIn("owned_processes_stopped", validate_evidence(harness.evidence))

    def test_server_handle_capture_failure_still_closes_popen_and_log(self):
        for failure in ("open", "verify"):
            with self.subTest(failure=failure), tempfile.TemporaryDirectory() as directory:
                args = argparse.Namespace(krino=__file__, timeout=30, tool="copilot",
                                          copilot="copilot", model="unused", terminal_smoke=False)
                harness = LiveM3(args, pathlib.Path(directory))
                proc = mock.Mock(pid=10, _handle=123)
                proc.poll.return_value = None
                proc.wait.return_value = 0
                kernel = mock.Mock()
                kernel.OpenProcess.return_value = 456
                if failure == "open":
                    kernel.OpenProcess.side_effect = OSError("server handle denied")
                try:
                    with mock.patch(__name__ + ".os", wraps=os) as platform, \
                            mock.patch(__name__ + ".disabled_servers", return_value=[]), \
                            mock.patch(__name__ + ".subprocess.Popen", return_value=proc), \
                            mock.patch(__name__ + ".windows_kernel", return_value=kernel), \
                            mock.patch(__name__ + ".handle_stamp", side_effect=[100, 200]), \
                            mock.patch(__name__ + ".process_tree", return_value={}), \
                            mock.patch(__name__ + ".process_stamp", return_value=None), \
                            mock.patch.object(harness, "req", return_value={"sessions": []}), \
                            mock.patch(__name__ + ".socket.socket") as sock:
                        platform.name = "nt"
                        sock.return_value.__enter__.return_value.connect_ex.return_value = 1
                        with self.assertRaises((OSError, LiveFailure)):
                            harness.start()
                        self.assertEqual(harness.owned_pids, {})
                        harness.close()
                    proc.terminate.assert_called_once_with()
                    proc.wait.assert_called_once_with(timeout=10)
                    self.assertTrue(harness.log.closed)
                    self.assertTrue(harness.evidence["cleanup"]["errors"])
                    self.assertIs(harness.evidence["checks"]["owned_processes_stopped"], False)
                    if failure == "verify":
                        kernel.CloseHandle.assert_called_once_with(456)
                    self.assertIsNone(harness.server_handle)
                finally:
                    if harness.log:
                        harness.log.close()

    def test_child_reused_after_snapshot_cannot_inherit_old_ancestry(self):
        harness = object.__new__(LiveM3)
        harness.owned_pids = {10: 100}
        with mock.patch(__name__ + ".process_tree", side_effect=[{20: 10}, {20: 99}]), \
                mock.patch(__name__ + ".process_stamp", side_effect={10: 100, 20: 200}.get):
            harness.remember_owned_processes()
        self.assertEqual(harness.owned_pids, {10: 100}, "stale snapshot ancestry must not authorize a reused child PID")

    def test_stale_database_receipt_cannot_seed_or_replace_ownership(self):
        harness = object.__new__(LiveM3)
        harness.owned_pids = {10: "100"}

        def stale_receipt(instance):
            instance.owned_pids.update({10: "999", 77: "101"})

        with mock.patch.object(LiveTeam, "remember_owned_processes", stale_receipt), \
                mock.patch(__name__ + ".process_tree", return_value={20: 10, 78: 77}), \
                mock.patch(__name__ + ".process_stamp", side_effect={10: "100", 20: "102", 77: "101", 78: "103"}.get):
            harness.remember_owned_processes()
        self.assertEqual(harness.owned_pids, {10: "100", 20: "102"})

    def test_windows_termination_verifies_and_kills_same_handle(self):
        terminate = globals().get("terminate_owned_process")
        self.assertTrue(callable(terminate), "handle-validated termination missing")
        kernel = mock.Mock()
        kernel.OpenProcess.return_value = 456
        kernel.TerminateProcess.return_value = 1
        def running(handle, code):
            code._obj.value = 259
            return 1
        kernel.GetExitCodeProcess.side_effect = running
        identities = {456: 100}
        killed = []
        kernel.TerminateProcess.side_effect = lambda handle, code: killed.append((handle, identities[handle], code)) or 1
        with mock.patch(__name__ + ".windows_kernel", return_value=kernel), \
                mock.patch(__name__ + ".handle_stamp", side_effect=lambda api, handle: identities[handle]):
            self.assertTrue(terminate(10, 100))
            self.assertEqual(killed, [(456, 100, 1)])
            kernel.OpenProcess.assert_called_once_with(0x1001, False, 10)
            kernel.CloseHandle.assert_called_once_with(456)
            identities[456] = 200
            with self.assertRaises(OSError):
                terminate(10, 100)
            self.assertEqual(killed, [(456, 100, 1)], "reused PID must never be killed")

    def test_discovery_errors_fail_cleanup_gate(self):
        harness = object.__new__(LiveM3)
        harness.evidence = {"cleanup": {}, "checks": {}}
        harness.owned_pids = {}
        harness.interactive_pids = set()
        harness.terminal_open_pending = False
        harness.proc = harness.log = None
        harness.port = 12345
        harness.started = time.monotonic()
        harness.remember_owned_processes = mock.Mock(side_effect=OSError("snapshot denied"))
        with mock.patch(__name__ + ".process_tree", return_value={}), \
                mock.patch(__name__ + ".socket.socket") as sock:
            sock.return_value.__enter__.return_value.connect_ex.return_value = 1
            harness.close()
        self.assertTrue(harness.evidence["cleanup"]["errors"])
        self.assertIs(harness.evidence["checks"]["owned_processes_stopped"], False)

    def test_assignment_receipts_cannot_predate_terminal_close(self):
        helper = globals().get("assignment_after_close")
        self.assertTrue(callable(helper), "terminal assignment timestamp validation is missing")
        closed = {"ended_at": "2026-12-03T02:00:10Z"}
        task = {"owner_session": "A", "status": "active",
                "updated_at": "2026-12-03T02:00:11Z"}
        self.assertTrue(helper(task, [1796263211000], closed))
        self.assertFalse(helper(task, [1796263209000], closed))
        self.assertFalse(helper({**task, "updated_at": "2026-12-03T02:00:09Z"},
                                [1796263211000], closed))
        self.assertFalse(helper(task, [], closed))
        self.assertTrue(helper({"owner_session": None, "status": "open",
                                "updated_at": "2026-12-03T02:00:01Z"}, [], closed))

    def test_descendants_never_adopt_child_older_than_recorded_parent(self):
        harness = object.__new__(LiveM3)
        harness.owned_pids = {10: "100"}
        table = {20: 10, 21: 10, 22: 10, 23: 21, 24: 20}
        stamps = {10: "100", 20: "90", 21: "100", 22: "101", 23: "102", 24: "103"}
        with mock.patch.object(LiveTeam, "remember_owned_processes"), \
                mock.patch(__name__ + ".process_tree", return_value=table), \
                mock.patch(__name__ + ".process_stamp", side_effect=stamps.get):
            harness.remember_owned_processes()
        self.assertNotIn(20, harness.owned_pids, "older unrelated child of a reused PID was adopted")
        self.assertNotIn(24, harness.owned_pids, "unrelated child's descendants were adopted")
        self.assertEqual(harness.owned_pids, {10: "100", 21: "100", 22: "101", 23: "102"})
        harness.owned_pids = {10: "100"}
        parent_checks = iter(("100", "200", "200", "200"))
        with mock.patch.object(LiveTeam, "remember_owned_processes"), \
                mock.patch(__name__ + ".process_tree", return_value=table), \
                mock.patch(__name__ + ".process_stamp", side_effect=lambda pid:
                           next(parent_checks) if pid == 10 else stamps.get(pid)):
            harness.remember_owned_processes()
        self.assertEqual(harness.owned_pids, {10: "100"},
                         "parent reused during discovery must not grant ownership")

    def test_late_assignment_while_waiting_for_terminal_close_fails_gate(self):
        harness = object.__new__(LiveM3)
        harness.deadline = 100
        harness.owned_pids = {20: 200}
        harness.interactive_pids = set()
        harness.evidence = {"checks": {}}
        harness.args = argparse.Namespace(evidence_dir="unused")
        harness.state = pathlib.Path.cwd() / "unused-state"
        harness.projects = [pathlib.Path("project-a")]
        harness.proc = mock.Mock(pid=10)
        harness.remember_owned_processes = mock.Mock()
        interactive = {"id": 2, "pid": 20, "kind": "interactive", "ended_at": None}
        harness.detail = mock.Mock(return_value={"runs": [interactive]})
        harness.mission = mock.Mock(return_value={"id": 3})
        clock = [0]
        harness.req = mock.Mock(side_effect=lambda *args: {"tasks": [{
            "id": 3, "status": "active" if clock[0] >= 6 else "open",
            "owner_session": "A" if clock[0] >= 6 else None,
            "updated_at": "2026-12-03T02:00:06Z"}]})

        def wait_for(label, predicate):
            if label == "live owned interactive run":
                self.assertIs(harness.terminal_open_pending, True)
                return interactive
            self.assertIs(harness.terminal_open_pending, False)
            self.assertEqual(harness.interactive_pids, {20})
            self.assertIs(harness.evidence["checks"]["terminal_excluded_dispatch"], True)
            clock[0] = 6  # Assignment occurs AFTER the original five-second observation.
            predicate()
            self.fail("close wait did not reject B's premature assignment")

        harness.wait_for = wait_for
        database = mock.Mock()
        database.execute.return_value = []
        with mock.patch(__name__ + ".time.monotonic", side_effect=lambda: clock[0]), \
                mock.patch(__name__ + ".time.sleep", side_effect=lambda delay: clock.__setitem__(0, clock[0] + delay)), \
                mock.patch(__name__ + ".process_stamp", return_value=200), \
                mock.patch(__name__ + ".sqlite3.connect", return_value=database), \
                mock.patch(__name__ + ".write_json"), mock.patch("builtins.print"):
            with self.assertRaises(LiveFailure):
                harness.terminal("A")
        self.assertIs(harness.evidence["checks"]["terminal_excluded_dispatch"], False)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--krino", default=os.path.join("target", "debug",
                                                       "krino.exe" if os.name == "nt" else "krino"))
    parser.add_argument("--tool", choices=("copilot", "agency"), required=True)
    parser.add_argument("--copilot")
    parser.add_argument("--agency")
    parser.add_argument("--model", default="claude-haiku-5.5")
    parser.add_argument("--timeout", type=timeout_seconds, default=1200)
    parser.add_argument("--evidence-dir", required=True)
    parser.add_argument("--terminal-smoke", action="store_true")
    args = parser.parse_args(argv)
    args.krino = str(pathlib.Path(args.krino).resolve())
    if not pathlib.Path(args.krino).is_file():
        parser.error("--krino must name the candidate executable")
    try:
        setattr(args, args.tool, real_cli(args.tool, getattr(args, args.tool)))
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        parser.error(str(error))
    evidence_dir = pathlib.Path(args.evidence_dir).resolve()
    if not evidence_dir.is_relative_to(pathlib.Path.cwd().resolve()):
        parser.error("--evidence-dir must be inside the current project")
    # mkdtemp provides collision-free private per-invocation workspace/state retained as evidence.
    evidence_dir.mkdir(parents=True, exist_ok=True)
    root = pathlib.Path(tempfile.mkdtemp(prefix=datetime.datetime.now().strftime("%Y%m%d-%H%M%S-"),
                                       dir=evidence_dir))
    print(f"Live M3 evidence: {root}", flush=True)
    harness = None
    try:
        harness = LiveM3(args, root)
        harness.start()
        harness.scenario()
    except Exception as error:
        # A failed real run is retained and still goes through exact owned-process cleanup.
        if harness:
            harness.evidence["errors"].append(f"{type(error).__name__}: {error}")
        else:
            write_json(root / "evidence.json", {"outcome": "FAIL", "error": str(error)})
        print(f"FAIL: {error}", flush=True)
    finally:
        if harness:
            try:
                harness.close()
            except Exception as error:
                harness.evidence["errors"].append(f"cleanup: {type(error).__name__}: {error}")
                harness.evidence["checks"]["owned_processes_stopped"] = False
            failed = validate_evidence(harness.evidence)
            harness.evidence["failed_gates"] = failed
            passed = not failed and not harness.evidence["errors"]
            harness.evidence["outcome"] = harness.evidence["status"] = "PASS" if passed else "FAIL"
            write_json(root / "evidence.json", harness.evidence)
            for name in GATES + (TERMINAL_GATES if args.terminal_smoke else ()):
                print(f"{'PASS' if harness.evidence['checks'].get(name) is True else 'FAIL'} {name}",
                      flush=True)
    return 0 if harness and harness.evidence["outcome"] == "PASS" else 1


if __name__ == "__main__":
    sys.exit(main())
