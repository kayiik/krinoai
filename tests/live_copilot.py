"""Live journey with the real Copilot CLI (costs a few premium requests).

One operator task -> the agent asks one question -> the operator answers once -> the same native
session resumes -> it splits the rest into two dependent subtasks that other agents pick up ->
the first agent is woken with their results and completes. Prints a timeline and a verdict.

Usage: python tests/live_copilot.py [--krino target/debug/krino.exe] [--model claude-haiku-5.5] [--tool copilot|agency] [--keep]
"""
import argparse, json, os, shutil, subprocess, sys, tempfile, time, urllib.request, urllib.error

BRIEF = """In this folder, create a tiny Python command-line script `greet.py` that prints a one-line greeting.
Before writing any file, ask the operator which language the greeting should use, using krino-publish_questions with one question (id "lang") and three choices: English, Spanish (mark it recommended) and Portuguese. Then end your turn and wait.
When you are resumed with the answer, write greet.py in that language. Then split the remaining work with krino-delegate into exactly two missions:
  1. "Write tests": create test_greet.py using unittest that runs greet.py and checks its output, and run it with `python -m unittest` to show it passes.
  2. "Write README": create README.md with usage instructions (depends_on ["#1"]).
After creating them, end your turn. When Krino resumes you with their results, check that greet.py, test_greet.py and README.md exist, then call krino-report with a short result."""


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--krino", default=os.path.join("target", "debug", "krino.exe"))
    ap.add_argument("--model", default="claude-haiku-5.5")
    ap.add_argument("--tool", default="copilot")
    ap.add_argument("--port", type=int, default=7980)
    ap.add_argument("--timeout", type=int, default=1500)
    ap.add_argument("--keep", action="store_true")
    a = ap.parse_args()

    base = tempfile.mkdtemp(prefix="krino-live-")
    state, ws = os.path.join(base, "state"), os.path.join(base, "greet")
    os.makedirs(ws)
    subprocess.run(["git", "init", "-q"], cwd=ws, check=True)
    srv = subprocess.Popen([a.krino, "serve", "--state", state, "--port", str(a.port), "--max-agents", "2"],
                           stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                           creationflags=getattr(subprocess, "CREATE_NO_WINDOW", 0))
    print(srv.stdout.readline().strip().split("#")[0] + "#token=...")
    token = open(os.path.join(state, "operator.token")).read().strip()

    def req(path, body=None):
        r = urllib.request.Request(f"http://127.0.0.1:{a.port}{path}", method="POST" if body is not None else "GET",
                                   data=None if body is None else json.dumps(body).encode())
        r.add_header("Authorization", "Bearer " + token)
        r.add_header("Content-Type", "application/json")
        try:
            with urllib.request.urlopen(r, timeout=30) as resp:
                return json.loads(resp.read() or b"null")
        except urllib.error.HTTPError as e:
            raise SystemExit(f"{path}: {e.code} {e.read().decode()}")

    operator_actions = 0
    req("/api/settings", {"default_model": a.model, "default_tool": a.tool})
    # 0.2: missions run as the default agent (coder), whose own CLI and model come first.
    req("/api/agents/coder", {"tool": a.tool, "model": a.model})
    t = req("/api/tasks", {"brief": BRIEF, "title": "Greeting script", "workspace": ws})["task"]
    operator_actions += 1
    print(f"created {t['code']}")
    start, seen, answered, verdict = time.time(), {}, False, None
    try:
        while time.time() - start < a.timeout:
            d = req("/api/desk")
            for s in d["sessions"]:
                key = (s["state"], s.get("waiting"), s.get("activity"))
                if seen.get(s["id"]) != key:
                    seen[s["id"]] = key
                    print(f"[{int(time.time()-start):4}s] {s['name'][:34]:34} {s['state']:9} {s.get('waiting') or '':10} {s.get('activity') or ''}"[:160])
            for n in d["needs_you"]:
                if n["kind"] == "questions" and not answered:
                    q = n["questions"][0]
                    choice = next((c for c in q["choices"] if "spanish" in c["label"].lower()), None) or next((c for c in q["choices"] if c.get("recommended")), q["choices"][0])
                    print(f"  NEEDS YOU: {q['headline']} -> answering {choice['label']}")
                    req(f"/api/questions/{n['set_id']}/answers", {"answers": [{"question_id": q["id"], "kind": "choice", "choice_id": choice["id"]}]})
                    operator_actions += 1
                    answered = True
                elif n["kind"] == "review" and n["task_id"] == t["id"]:
                    verdict = n
                elif n["kind"] == "stalled":
                    print(f"  STALLED: {n['session_name']}: {n['detail']} {str(n.get('last_message') or '')[:200]}")
            if verdict:
                break
            time.sleep(3)
        d = req("/api/desk")
        print("\n== Tasks")
        for x in d["tasks"]:
            print(f"  {x['code']} {x['title'][:40]:40} {x['status']:9} owner={x.get('owner_name')} result={str(x.get('result') or '')[:120]!r}")
        print("\n== Runs per session")
        for s in d["sessions"]:
            detail = req(f"/api/sessions/{s['id']}")
            kinds = [(r["kind"], r["exit_code"]) for r in detail["runs"]]
            print(f"  {s['name'][:40]:40} id={s['id'][:8]} parent={str(s.get('parent_id'))[:8]} runs={kinds}")
        print("\n== Files:", sorted(f for f in os.listdir(ws) if not f.startswith(".")))
        greet = os.path.join(ws, "greet.py")
        if os.path.exists(greet):
            out = subprocess.run([sys.executable, greet], capture_output=True, text=True, cwd=ws).stdout.strip()
            print("   greet.py prints:", out)
        print(f"\n== Operator actions: {operator_actions} (1 task + 1 answer expected)")
        lead = next((s for s in d["sessions"] if s.get("task_id") == t["id"]), None)
        lead_detail = req(f"/api/sessions/{lead['id']}") if lead else {"runs": [], "events": []}
        lead_runs = [r["kind"] for r in lead_detail["runs"]]
        delivered_in_run = any(e.get("name") == "krino.delivered" for e in lead_detail["events"])
        greet_text = open(greet, encoding="utf-8").read() if os.path.exists(greet) else ""
        checks = {
            "lead finished and is waiting for review": bool(verdict),
            "answer reached the same session (resume or in-run)": ("answers" in lead_runs or "message" in lead_runs or delivered_in_run),
            "answer applied (Spanish greeting)": "hola" in greet_text.lower(),
            "subtasks woke the lead": "subtasks" in lead_runs,
            "two subtask agents ran": sum(1 for s in d["sessions"] if s.get("task_id") and s["task_id"] != t["id"]) >= 2,
            "files exist": all(os.path.exists(os.path.join(ws, f)) for f in ["greet.py", "test_greet.py", "README.md"]),
            "operator only answered once": operator_actions == 2,
        }
        for k, v in checks.items():
            print(f"  {'PASS' if v else 'FAIL'}  {k}")
        print("VERDICT:", "PASS" if all(checks.values()) else "FAIL", f"in {int(time.time()-start)}s; state in {base}")
        return 0 if all(checks.values()) else 1
    finally:
        srv.terminate()
        try:
            srv.wait(10)
        except Exception:
            srv.kill()
        if not a.keep:
            pass  # keep the folder for inspection; it is in %TEMP%


if __name__ == "__main__":
    sys.exit(main())
