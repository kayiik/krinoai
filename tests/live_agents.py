"""Live checks for 0.2 (agents, add-ons, missions, the Krino assistant) with the real CLIs.

Costs a few premium requests. Each scenario runs its own `krino serve` on a fresh state folder:

  writer     A non-code mission for the Writer agent on bare Copilot. Its profile's instructions must
             reach the run (the report carries their signature) and the file must exist.
  coder      The Coder agent through Agency takes its "check what you can use" test mission. The
             report must carry the profile's signature and list Krino tools.
  assistant  The operator asks the Krino assistant, in plain words, to create an agent and give it a
             mission. The agent and mission must exist and the mission must get done by that agent.

Usage: python tests/live_agents.py [--only writer,coder,assistant] [--krino target/debug/krino.exe]
                               [--model claude-haiku-5.5] [--assistant-model <model>]
"""
import argparse, json, os, shutil, sqlite3, subprocess, sys, tempfile, time, urllib.error, urllib.request

SIGNATURE = "profile ok"


class Krino:
    def __init__(self, exe, base, port):
        self.state = os.path.join(base, "state")
        self.port = port
        self.proc = subprocess.Popen([exe, "serve", "--state", self.state, "--port", str(port), "--max-agents", "2"],
                                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                                     creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
        line = self.proc.stdout.readline().strip()
        if "#token=" not in line:
            raise SystemExit(f"krino serve did not start: {line}")
        self.token = open(os.path.join(self.state, "operator.token")).read().strip()
        self.seen = {}
        self.start = time.time()

    def req(self, path, body=None):
        r = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", method="POST" if body is not None else "GET",
                                   data=None if body is None else json.dumps(body).encode())
        r.add_header("Authorization", "Bearer " + self.token)
        r.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(r, timeout=60) as resp:
                return json.loads(resp.read() or b"null")
        except urllib.error.HTTPError as e:
            raise SystemExit(f"{path}: {e.code} {e.read().decode()}")

    def timeline(self, desk):
        for s in desk["sessions"]:
            key = (s["state"], s.get("waiting"), s.get("activity"))
            if self.seen.get(s["id"]) != key:
                self.seen[s["id"]] = key
                who = s.get("agent_name") or "-"
                print(f"  [{int(time.time() - self.start):4}s] {who[:12]:12} {s['name'][:30]:30} {s['state']:9} "
                      f"{s.get('waiting') or '':10} {s.get('activity') or ''}"[:170])

    def wait_for(self, done, timeout):
        """Poll the desk until done(desk) is truthy; answer agents' questions with their recommendation."""
        answered = set()
        while time.time() - self.start < timeout:
            d = self.req("/api/desk")
            self.timeline(d)
            for n in d["needs_you"]:
                if n["kind"] == "questions" and n["set_id"] not in answered:
                    answers = []
                    for q in n["questions"]:
                        choice = next((c for c in q.get("choices") or [] if c.get("recommended")), None)
                        answers.append({"question_id": q["id"], "kind": "choice", "choice_id": choice["id"]} if choice
                                       else {"question_id": q["id"], "kind": "agent"})
                    print(f"  NEEDS YOU: {n['title']} -> answering with the recommendations")
                    self.req(f"/api/questions/{n['set_id']}/answers", {"answers": answers})
                    answered.add(n["set_id"])
                elif n["kind"] == "stalled":
                    print(f"  STALLED: {n['session_name']}: {n['detail']} {str(n.get('last_message') or '')[:200]}")
            result = done(d)
            if result:
                return d, result
            time.sleep(3)
        return self.req("/api/desk"), None

    def tool_calls(self, session_id):
        events = self.req(f"/api/sessions/{session_id}")["events"]
        return [e.get("toolCallName") or "" for e in events if e.get("type") == "TOOL_CALL_START"]

    def audit(self, actor):
        db = sqlite3.connect(os.path.join(self.state, "krino.db"))
        try:
            return db.execute("SELECT action, subject FROM audit WHERE actor=? ORDER BY id", (actor,)).fetchall()
        finally:
            db.close()

    def profile_written(self, session_id, agent_id):
        with sqlite3.connect(os.path.join(self.state, "krino.db")) as db:
            row = db.execute("SELECT m.value FROM runs r JOIN meta m ON m.key='prepared-native:'||r.id "
                             "WHERE r.session_id=? ORDER BY r.id DESC LIMIT 1", (session_id,)).fetchone()
        return bool(row) and any(f["path"].endswith(f"krino-{agent_id}.instructions.md") and os.path.isfile(f["path"])
                                 for f in json.loads(row[0])["files"])

    def close(self):
        self.proc.terminate()
        try:
            self.proc.wait(10)
        except Exception:
            self.proc.kill()


def mission_done(task_id):
    def check(d):
        t = next((x for x in d["tasks"] if x["id"] == task_id), None)
        return t if t and t["status"] in ("done", "cancelled") else None
    return check


def report(checks, started):
    for k, v in checks.items():
        print(f"    {'PASS' if v else 'FAIL'}  {k}")
    ok = all(checks.values())
    print(f"  -> {'PASS' if ok else 'FAIL'} in {int(time.time() - started)}s")
    return ok


def writer(a, b, base):
    ws = os.path.join(base, "notes")
    os.makedirs(ws)
    b.req("/api/agents/writer", {"tool": "copilot", "model": a.model,
                                 "instructions": f"End every krino-report result with the line 'Signed: Writer ({SIGNATURE})'."})
    t = b.req("/api/missions", {"agent": "writer", "workspace": ws, "title": "Three notes on small changes",
                                "brief": "Write notes.md in this folder: a title line, then exactly three bullet points on why small, reversible changes are safer to ship. Under 80 words.",
                                "done_when": "notes.md exists with exactly three bullet points."})["task"]
    print(f"  created {t['code']} for {t['agent_name']}")
    d, done = b.wait_for(mission_done(t["id"]), a.timeout)
    s = next((s for s in d["sessions"] if s.get("task_id") == t["id"]), None)
    notes = os.path.join(ws, "notes.md")
    text = open(notes, encoding="utf-8").read() if os.path.exists(notes) else ""
    bullets = [l for l in text.splitlines() if l.lstrip().startswith(("-", "*"))]
    calls = b.tool_calls(s["id"]) if s else []
    print(f"  result: {str((done or {}).get('result') or '')[:300]!r}")
    print(f"  tool calls: {sorted(set(c for c in calls if c.startswith('krino')))}")
    return report({
        "mission done": bool(done) and done["status"] == "done",
        "ran as the Writer agent": bool(s) and s.get("agent_id") == "writer",
        "the profile's instructions reached the run": SIGNATURE in str((done or {}).get("result") or "").lower(),
        "notes.md has three bullets": len(bullets) == 3,
        "reported with krino-report": any(c.endswith("report") for c in calls),
        "profile written": bool(s) and b.profile_written(s["id"], "writer"),
    }, b.start)


def coder(a, b, base):
    b.req("/api/agents/coder", {"tool": "agency", "model": a.model,
                                "instructions": f"End every krino-report result with the line 'Signed: Coder ({SIGNATURE})'."})
    out = b.req("/api/agents/coder/action", {"action": "test"})
    t = out["task"]
    print(f"  test mission {t['code']} for {t['agent_name']} ({t.get('permissions')})")
    d, done = b.wait_for(mission_done(t["id"]), a.timeout)
    result = str((done or {}).get("result") or "")
    print(f"  result: {result[:900]!r}")
    preview = b.req("/api/agents/coder")["preview"]
    return report({
        "mission done": bool(done) and done["status"] == "done",
        "the profile's instructions reached the run": SIGNATURE in result.lower(),
        "Krino's tools are there": "krino" in result.lower(),
        "the run gets the profile": any(f.startswith("COPILOT_CUSTOM_INSTRUCTIONS_DIRS=") and f.endswith(os.path.join("profiles", "coder")) for f in preview.get("flags", [])),
    }, b.start)


def assistant(a, b, base):
    ws = os.path.join(base, "reading")
    os.makedirs(ws)
    b.req("/api/agents/assistant", {"tool": "copilot", "model": a.assistant_model})
    text = (f"Please create an agent named Researcher whose role is 'Finds and summarizes sources'. It should use the Copilot CLI "
            f"with the model {a.model} and guarded permissions. Then give Researcher a mission in the folder {ws}: write "
            f"sources.md listing two well-known books about software design, one line each. It's done when sources.md lists "
            f"two books. Tell me when it's set up.")
    sent = b.req("/api/assistant/message", {"text": text})
    print(f"  asked the assistant ({sent['delivery']}), conversation {sent['session_id'][:8]}")

    def researcher_done(d):
        g = next((x for x in d["agents"] if x["name"].lower() == "researcher"), None)
        if not g:
            return None
        t = next((x for x in d["tasks"] if x.get("agent_id") == g["id"] and x["status"] in ("done", "cancelled")), None)
        return (g, t) if t else None

    d, done = b.wait_for(researcher_done, a.timeout)
    g, t = done if done else (None, None)
    calls = b.tool_calls(sent["session_id"])
    reply = b.req(f"/api/sessions/{sent['session_id']}")["output"]
    last = next((m["text"] for m in reversed(reply) if m.get("role") == "assistant"), "")
    print(f"  assistant said: {last[:500]!r}")
    print(f"  assistant tool calls: {sorted(set(c for c in calls if c.startswith('krino')))}")
    audited = b.audit("assistant")
    print(f"  audited for the assistant: {audited[:6]}")
    sources = os.path.join(ws, "sources.md")
    return report({
        "the assistant created the agent": bool(g),
        "it gave the agent a mission that got done": bool(t) and t["status"] == "done",
        "it used krino-api": any(c.endswith("api") for c in calls),
        "its changes are audited as the assistant": len(audited) >= 2,
        "sources.md exists": os.path.exists(sources),
    }, b.start)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--krino", default=os.path.join("target", "debug", "krino.exe"))
    ap.add_argument("--model", default="claude-haiku-5.5")
    ap.add_argument("--assistant-model", default="claude-haiku-5.5")
    ap.add_argument("--only", default="writer,coder,assistant")
    ap.add_argument("--port", type=int, default=7990)
    ap.add_argument("--timeout", type=int, default=900)
    a = ap.parse_args()
    base = tempfile.mkdtemp(prefix="krino-live-m1-")
    exe = os.path.join(base, "krino.exe")
    shutil.copy(a.krino, exe)  # never lock the build output
    results = {}
    for i, name in enumerate(n.strip() for n in a.only.split(",") if n.strip()):
        print(f"\n== {name}")
        folder = os.path.join(base, name)
        os.makedirs(folder)
        b = Krino(exe, folder, a.port + i)
        try:
            results[name] = globals()[name](a, b, folder)
        finally:
            b.close()
    print("\n== Summary")
    for k, v in results.items():
        print(f"  {'PASS' if v else 'FAIL'}  {k}")
    print(f"State and files: {base}")
    return 0 if results and all(results.values()) else 1


if __name__ == "__main__":
    sys.exit(main())
