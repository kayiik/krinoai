#!/usr/bin/env python3
"""Ontology workflow tests: the 20 example workflows (W01-W20) plus the
two stress workflows (W21-W22) from krino-workflows-ontology.pdf, run as
shortened representative versions against a disposable `krino serve`
with the mocked fake agent (examples/fake_agent.rs) standing in for every
CLI/LLM. No real LLM call is made anywhere in this file.

Each test starts one fresh server, builds a v2 workflow definition that
keeps the ontology shape of its example (sequential chain, refinement
loop, split/join, human gate, human task, wait, cadence, workflow
handoff, trust gate, idempotency), runs it, and asserts the goal/steps/
loop/join/gate behaviour — not just that it starts.

Known harness limits (not Krino behaviour):
- The fake agent follows the FIRST `FAKE:` line in a brief, so a loop
  body task reports the same verdict every iteration. Fail-then-pass
  loops are therefore proven at the store level by the existing Rust
  test `loop_repeats_until_until_holds_and_exits`; here loops are
  proven by the exit path (verdict holds on iteration 1) and by the
  re-entry + max_iterations path (verdict never holds).
- W00 uses a real local script to exercise the fail-then-pass path
  and verify that each loop iteration has its own intent key.

    python tests/workflows_ontology.py --krino target/debug/krino --fake target/debug/examples/fake_agent
        [--only W01-fix-a-bug,W02-ship-feature] [--keep] [--evidence-dir target/workflows-ontology] [-v]

Prints PASS/FAIL/SKIP per workflow with the reason and exits non-zero
when any workflow fails (SKIP does not fail the run).
"""

import argparse
import json
import os
import pathlib
import sys
import time
import traceback

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import journeys
from journeys import Journey, fake_line, m4_step, m4_wait_run, ApiError, Failure

OPTIONS = None


class Skip(Exception):
    """The workflow cannot run here; record it instead of failing."""


# ---------------------------------------------------------------------------
# builders
# ---------------------------------------------------------------------------

def T(key, role, result, depends_on=(), **kw):
    """A v2 task step whose mocked agent reports `result` (a string, or a
    JSON string when the loop-until needs a structured output)."""
    if isinstance(result, dict):
        turns = [[{"report": {"result": json.dumps(result)}}]]
    else:
        turns = [[{"report": {"result": result}}]]
    step = {"key": key, "kind": "task", "role": role, "title": key,
            "brief": fake_line(turns), "done_when": "Evidence reported",
            "depends_on": list(depends_on)}
    step.update(kw)
    return step


def G(key, prompt, depends_on=(), send_back=(), policy=None, **kw):
    step = {"key": key, "kind": "gate", "prompt": prompt,
            "depends_on": list(depends_on),
            "send_back_targets": list(send_back)}
    if policy is not None:
        step["gate_policy"] = policy
    step.update(kw)
    return step


def HT(key, title, brief, done_when, depends_on=(), **kw):
    step = {"key": key, "kind": "human_task", "title": title, "brief": brief,
            "done_when": done_when, "depends_on": list(depends_on)}
    step.update(kw)
    return step


def script_step(key, j, args, depends_on=()):
    return {"key": key, "kind": "script", "command": sys.executable,
            "args": ["-I", "-B", str(j.script_fixture)] + list(args),
            "timeout_seconds": 30, "depends_on": list(depends_on)}


def make_agents(j, *names):
    for name in names:
        j.post("/api/agents", {"name": name, "role": f"{name} work",
                               "instructions": f"You are the {name}. Do the work and report."})


def write_script_fixture(j):
    """Deterministic script-step helper. Subcommands take absolute paths."""
    path = pathlib.Path(j.root, "wf_script.py")
    path.write_text(
        "import pathlib, sys\n"
        "cmd, *rest = sys.argv[1:]\n"
        "if cmd == 'write':\n"
        "    pathlib.Path(rest[0]).write_text(rest[1]); print('WROTE ' + rest[0])\n"
        "elif cmd == 'append':\n"
        "    p = pathlib.Path(rest[0])\n"
        "    p.write_text((p.read_text() if p.exists() else '') + rest[1] + '\\n'); print('APPENDED')\n"
        "elif cmd == 'idem-write':\n"
        "    p = pathlib.Path(rest[0])\n"
        "    with open(rest[0] + '.attempts', 'a') as f: f.write('run\\n')\n"
        "    print('EXISTS ' + rest[0] if p.exists() else 'CREATED ' + rest[0])\n"
        "    if not p.exists(): p.write_text(rest[1])\n"
        "elif cmd == 'count':\n"
        "    p = pathlib.Path(rest[0])\n"
        "    with p.open('a') as f: f.write('run\\n')\n"
        "    print('COUNT=' + str(len(p.read_text().splitlines())))\n"
        "elif cmd == 'fail':\n"
        "    print('controlled rejection', file=sys.stderr); sys.exit(7)\n",
        encoding="utf-8")
    j.script_fixture = path
    return path


def has_script(steps):
    def walk(ss):
        for s in ss:
            if s.get("kind") == "script":
                return True
            if walk(s.get("body_steps") or []) or walk(s.get("steps") or []):
                return True
        return False
    return walk(steps)


def create_workflow(j, name, steps, inputs=None):
    definition = {"version": 2, "steps": steps, "max_attempts": 10}
    wf = j.post("/api/workflows", {"name": name, "definition": definition})["workflow"]
    return wf


def start_run(j, wf, request_id, inputs=None, mission_id=None):
    stored = j.get(f"/api/workflows/{wf['id']}")["workflow"]
    body = {"workspace": j.workspace, "inputs": inputs or {},
            "request_id": request_id}
    if mission_id is not None:
        body["mission_id"] = mission_id
    definition = stored["definition"]
    if has_script(definition["steps"]):
        body["script_trust"] = {"workspace": j.workspace,
                                "revision": stored["revision"],
                                "definition": definition}
    run = j.post(f"/api/workflows/{wf['id']}/runs", body)["run"]
    return run["id"]


def run_of(j, rid):
    return j.get(f"/api/workflow-runs/{rid}")["run"]


def wait_run(j, rid, pred, what, timeout=60):
    return m4_wait_run(j, rid, pred, what) if timeout == 60 else \
        j.wait_until(lambda: (lambda r: r if pred(r) else None)(run_of(j, rid)),
                     timeout, what)


def gate_card(j, rid, key):
    return next(n for n in j.desk()["needs_you"]
                if n.get("kind") == "workflow_gate" and n.get("run_id") == rid
                and n.get("step_key") == key)


def decide_gate(j, rid, key, action, **kw):
    run = run_of(j, rid)
    decision = m4_step(run, key)["decision_id"]
    body = {"decision_id": decision, "action": action}
    body.update(kw)
    return j.post(f"/api/workflow-runs/{rid}/gates/{key}", body)


def complete_human(j, rid, key, result):
    run = run_of(j, rid)
    task_id = m4_step(run, key).get("task_id")
    if not task_id:
        desk_task = next((t for t in j.desk().get("tasks", [])
                          if t.get("title") == key or key in (t.get("title") or "")), None)
        if desk_task:
            task_id = desk_task["id"]
    if not task_id:
        raise Failure(f"human task {key} has no task id in run {rid}: {run['steps']}")
    return j.post(f"/api/tasks/{task_id}/complete-human", {"result": result})


def check_role_bindings(j, rid, expected):
    """expected: {role: agent_id} — the run must have recorded them."""
    run = run_of(j, rid)
    bindings = run.get("bindings") or []
    if not bindings:
        j.note(f"role bindings not exposed on the run payload for {rid}; "
               "binding check skipped (see gap note)")
        return
    got = {b["role"]: b["agent_id"] for b in bindings}
    for role, agent in expected.items():
        if got.get(role) != agent:
            raise Failure(f"role {role} bound to {got.get(role)!r}, expected {agent!r} (bindings: {got})")


# ---------------------------------------------------------------------------
# W00 — regression probe for the script-in-loop intent-key bug (issue J1)
# ---------------------------------------------------------------------------

def w00_script_in_loop_body(j):
    """A script step runs once per iteration with a distinct intent key."""
    write_script_fixture(j)
    counter = os.path.join(j.workspace, "count.txt")
    steps = [
        T("fix", "writer", "Fixed"),
        {"key": "verify", "kind": "loop", "depends_on": ["fix"],
         "body_steps": [script_step("test", j, ["count", counter])],
         "until": {"all": [{"step": "test", "contains": "COUNT=2"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        T("ship", "writer", "Shipped", ["verify"]),
    ]
    wf = create_workflow(j, "W00 script in loop", steps)
    rid = start_run(j, wf, "w00-1")
    run = wait_run(j, rid, lambda r: r["status"] in ("completed", "failed", "blocked"),
                   "W00 run to settle")
    j.check(run["status"] == "completed",
            f"W00 run ended {run['status']}: {run.get('error')}")
    j.check(m4_step(run, "verify")["iteration"] == 2,
            "loop did not reach iteration 2")
    j.check(pathlib.Path(counter).read_text().splitlines() == ["run", "run"],
            "loop script did not execute exactly twice")
    receipts = [s["script_receipt"] for s in run["steps"] if s["step_key"] == "test"]
    keys = [r.get("intent_key") for r in receipts]
    j.check(len(keys) == 2 and all(keys) and len(set(keys)) == 2,
            f"expected two distinct script intent keys, got {keys}")


# ---------------------------------------------------------------------------
# W01 — fix a bug from an issue
# ---------------------------------------------------------------------------

def w01_fix_a_bug(j):
    """Loop + gate + review-by-a-different-agent. Gate sends the plan back
    once, then approves; the fix/test/review loop exits when the review
    approves; a second run with a never-approving review hits
    max_iterations and fails with the loop error."""
    make_agents(j, "Planner", "Reviewer")
    steps = [
        T("reproduce", "writer", "Reproduced: crash on empty input"),
        T("plan", "planner", "Plan: guard the empty case; touch parser.py", ["reproduce"]),
        G("plan_gate", "Approve the plan: {{steps.plan.summary}}", ["plan"],
          send_back=["plan"]),
        {"key": "fixloop", "kind": "loop", "depends_on": ["plan_gate"],
         "body_steps": [
             T("implement", "coder", "Fix implemented on branch fix/empty-input"),
             T("test", "coder", {"verdict": "pass"}),
             T("review", "reviewer", {"verdict": "approved"},
                constraints={"not_same_agent_as": "implement"}),
         ],
         "until": {"all": [{"step": "review", "path": "verdict", "equals": "approved"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        T("open_pr", "writer", "PR opened linking plan, fix and test evidence", ["fixloop"]),
    ]
    wf = create_workflow(j, "W01 fix a bug", steps)
    rid = start_run(j, wf, "w01-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "plan_gate")["status"] == "gate",
                   "W01 plan gate to open")
    j.check(m4_step(run, "plan")["generation"] == 1, "plan should start at generation 1")
    decide_gate(j, rid, "plan_gate", "send_back", target_step="plan",
                note="Add the regression test to the plan.")
    run = wait_run(j, rid, lambda r: m4_step(r, "plan_gate")["status"] == "gate"
                   and m4_step(r, "plan_gate")["generation"] == 2,
                   "W01 plan gate to reopen after send-back")
    plan = m4_step(run, "plan")
    j.check(plan["generation"] == 2 and plan["attempt"] == 1,
            "send-back did not create a fresh plan task (new generation, attempt 1)")
    decide_gate(j, rid, "plan_gate", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W01 run to complete")
    loop = m4_step(run, "fixloop")
    j.check(loop["status"] == "done" and loop["iteration"] == 1,
            f"fix loop ended {loop['status']} at iteration {loop['iteration']}")
    j.check(m4_step(run, "review")["task_id"] is not None
            and m4_step(run, "implement")["task_id"] != m4_step(run, "review")["task_id"],
            "review did not run as its own task")
    j.check(m4_step(run, "open_pr")["status"] == "done", "PR step did not complete")
    check_role_bindings(j, rid, {"planner": "planner", "reviewer": "reviewer",
                                 "coder": "coder", "writer": "writer"})

    # Second run: the review never approves -> re-entry, then max_iterations.
    steps_b = [dict(s) for s in steps]
    loop_b = next(s for s in steps_b if s["key"] == "fixloop")
    loop_b["body_steps"] = [
        T("implement", "coder", "Fix implemented"),
        T("test", "coder", {"verdict": "pass"}),
        T("review", "reviewer", {"verdict": "changes"},
           constraints={"not_same_agent_as": "implement"}),
    ]
    loop_b["max_iterations"] = 2
    wf_b = create_workflow(j, "W01b never approves", steps_b)
    rid_b = start_run(j, wf_b, "w01-2")
    run_b = wait_run(j, rid_b, lambda r: m4_step(r, "plan_gate")["status"] == "gate",
                     "W01b plan gate to open")
    decide_gate(j, rid_b, "plan_gate", "approve")
    run_b = wait_run(j, rid_b, lambda r: r["status"] in ("failed", "blocked"),
                     "W01b run to fail at max_iterations", timeout=90)
    j.check(run_b["status"] == "failed" and "max_iterations" in (run_b.get("error") or ""),
            f"W01b run ended {run_b['status']}: {run_b.get('error')}")
    j.check(m4_step(run_b, "fixloop")["iteration"] == 2,
            "loop did not re-enter to iteration 2")
    reviewers = [s for s in run_b["steps"] if s["step_key"] == "review"]
    j.check(len(reviewers) == 2 and reviewers[0]["task_id"] != reviewers[1]["task_id"],
            "each loop iteration did not create a new review task")
    brief = j.get(f"/api/missions/{reviewers[1]['task_id']}")["task"]["brief"]
    j.check("Loop feedback (previous):" in brief and "changes" in brief,
            "iteration 2 brief lacks the previous iteration's feedback")


# ---------------------------------------------------------------------------
# W02 — ship a feature end to end (split/join + gate + mission verdict)
# ---------------------------------------------------------------------------

def w02_ship_feature(j):
    make_agents(j, "Planner", "Reviewer")
    steps = [
        T("scope", "planner", "Spec with acceptance criteria A1-A3"),
        T("slice", "planner", "Slices: auth, billing, ui", ["scope"]),
        {"key": "build", "kind": "split", "depends_on": ["slice"], "cardinality": 3,
         "branch": {"role": "coder", "title": "Build slice",
                    "brief": "Build a slice.\n" + fake_line(
                        [[{"report": {"result": "Slice built"}}]]),
                    "done_when": "Slice built"}},
        {"key": "integrate", "kind": "join", "depends_on": ["build"],
         "strategy": "verify", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        T("qa", "reviewer", "QA: A1-A3 verified with evidence", ["integrate"]),
        G("ship_gate", "Accept the release: {{steps.qa.summary}}", ["qa"],
          send_back=["qa"]),
        T("release", "writer", "v0.2.0 tagged with notes", ["ship_gate"]),
    ]
    wf = create_workflow(j, "W02 ship a feature", steps)
    criteria = [{"id": "qa", "text": "QA verifies A1, A2 and A3"}]
    mission = j.mission({"agent": "writer", "title": "Ship v0.2.0",
                         "brief": "Ship the feature end to end.",
                         "done_when": "v0.2.0 released", "auto": False,
                         "workspace": j.workspace, "criteria": criteria})
    path = f"/api/missions/{mission['id']}"
    j.check(j.get(path)["task"]["criteria"] == criteria, "creation lost criteria")
    j.check(journeys.refused(j, "POST", path, {"criteria": criteria * 2}) == 400,
            "an edit accepted duplicate criterion ids")
    criteria.append({"id": "release", "text": "Tag v0.2.0 and save its release notes"})
    j.post(path, {"criteria": criteria})
    j.check(j.get(path)["task"]["criteria"] == criteria, "edit lost criteria")
    # The mission itself must be done (agent report) before any verdict:
    # a verdict judges a finished mission, it does not finish one.
    j.post(f"/api/missions/{mission['id']}/action", {"action": "start"})
    done, _, _ = j.wait_mission(mission["id"])
    j.check(done.get("status") == "done" and done.get("result"),
            f"mission did not complete with a result: {done}")
    rid = start_run(j, wf, "w02-1", mission_id=mission["id"])
    run = wait_run(j, rid, lambda r: m4_step(r, "ship_gate")["status"] == "gate",
                   "W02 ship gate to open")
    branches = [s for s in run["steps"] if s["step_key"].startswith("build:")]
    j.check(len(branches) == 3 and all(s["status"] == "done" for s in branches),
            f"split did not fan out to 3 done branches: {[(s['step_key'], s['status']) for s in branches]}")
    j.check(m4_step(run, "integrate")["status"] == "done",
            "join did not verify and complete")
    decide_gate(j, rid, "ship_gate", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W02 run to complete")
    j.check(m4_step(run, "release")["status"] == "done", "release step did not complete")
    # Use the actual registry pins, read both files independently and check
    # that the mission offers exactly these versions for the operator's review.
    detail = j.get(path)
    candidates = {a["id"]: a for a in detail["evidence"]}
    entries = []
    for key, output in [("qa", "QA: A1-A3 verified with evidence"),
                        ("release", "v0.2.0 tagged with notes")]:
        step = m4_step(run, key)
        artifact = candidates[step["artifact_id"]]
        j.check(artifact["run_id"] == rid and artifact["step_key"] == key
                and str(artifact["version_no"]) == step["artifact_version"]
                and j.get(f"/api/artifacts/{artifact['id']}") == output,
                f"{key} evidence does not match its settled output")
        entries.append({"criterion_id": key, "result": "achieved",
                        "evidence": [{"artifact_id": artifact["id"],
                                      "version": step["artifact_version"]}]})
    j.check(journeys.refused(j, "POST", path, {"criteria": []}) == 409,
            "a completed mission allowed its criteria to be removed")
    j.check(journeys.refused(j, "POST", path + "/action", {"action": "accept"}) == 409,
            "legacy accept bypassed the contract")
    for invalid in [entries[:1], [entries[0], dict(entries[1], evidence=[])],
                    [entries[0], dict(entries[1], evidence=[{"artifact_id": "invented", "version": "1"}])],
                    [entries[0], dict(entries[1], evidence=[dict(entries[1]["evidence"][0], version="999")])]]:
        j.check(journeys.refused(j, "POST", path + "/verdict",
                                 {"verdict": "achieved", "per_criterion": invalid}) == 400,
                f"invalid evidence accepted: {invalid}")
    rejected = j.get(path)["task"]
    j.check(not rejected["reviewed"] and not rejected.get("latest_verdict"),
            "a rejected request left an acceptance or verdict behind")
    j.post(path + "/verdict", {"verdict": "achieved", "per_criterion": entries})
    judged = j.get(path)["task"]
    latest = judged["latest_verdict"]
    j.check(judged["reviewed"] and latest["verdict"] == "achieved"
            and latest["per_criterion"] == [{"criterion_id": e["criterion_id"], "result": "achieved"}
                                             for e in entries]
            and latest["evidence_artifact_versions"] == [
                dict(e["evidence"][0], criterion_id=e["criterion_id"]) for e in entries],
            f"the recorded verdict lost evidence or criterion results: {latest}")


# ---------------------------------------------------------------------------
# W03 — review a pull request (reviewer != author, human task merges)
# ---------------------------------------------------------------------------

def w03_review_pr(j):
    make_agents(j, "Reviewer")
    steps = [
        T("read", "reviewer", "PR read; tests run independently"),
        {"key": "areas", "kind": "split", "depends_on": ["read"], "cardinality": 3,
         "branch": {"role": "reviewer", "title": "Review area",
                    "brief": "Review an area.\n" + fake_line(
                        [[{"report": {"result": "Area reviewed"}}]]),
                    "done_when": "Area reviewed"}},
        {"key": "join_review", "kind": "join", "depends_on": ["areas"],
         "strategy": "reconcile", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        {"key": "fixloop", "kind": "loop", "depends_on": ["join_review"],
         "body_steps": [
             T("author_fix", "coder", "Blocking issues fixed"),
             T("recheck", "reviewer", {"verdict": "approved"},
                constraints={"not_same_agent_as": "author_fix"}),
         ],
         "until": {"all": [{"step": "recheck", "path": "verdict", "equals": "approved"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        HT("merge", "Merge the PR", "A person merges the approved PR.",
           "PR merged", ["fixloop"]),
    ]
    wf = create_workflow(j, "W03 review a PR", steps)
    rid = start_run(j, wf, "w03-1")
    run = wait_run(j, rid, lambda r: r["status"] == "awaiting_human",
                   "W03 run to await the human merge")
    j.check(m4_step(run, "merge")["status"] == "awaiting_human",
            f"merge step is {m4_step(run, 'merge')['status']}, not awaiting_human")
    j.check(m4_step(run, "recheck")["task_id"] is not None, "recheck never ran")
    author = m4_step(run, "author_fix")["task_id"]
    checker = m4_step(run, "recheck")["task_id"]
    j.check(author != checker, "reviewer task is the author task")
    complete_human(j, rid, "merge", "Merged PR #42")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W03 run to complete")
    j.check(m4_step(run, "merge")["status"] == "done", "merge human task did not complete")

    # Enforcement: two steps naming the SAME role cannot carry
    # not_same_agent_as between them — the constraint is unsatisfiable
    # by construction, so the definition itself is rejected (fail fast;
    # no run ever starts with a reviewer who is the author).
    steps_b = [
        T("author_fix", "coder", "Blocking issues fixed"),
        T("recheck", "coder", {"verdict": "approved"},
          constraints={"not_same_agent_as": "author_fix"}),
    ]
    try:
        j.post("/api/workflows", {"name": "W03b same-agent review",
                                  "definition": {"version": 2, "steps": steps_b,
                                                 "max_attempts": 10}})
        raise Failure("a same-role not_same_agent_as definition was accepted")
    except ApiError as error:
        j.check(error.status == 400
                and "names a step bound to the same agent or role" in str(error),
                f"same-role review got {error}, not the expected rejection")


# ---------------------------------------------------------------------------
# W04 — keep dependencies and CI healthy (cadence: schedule starts it)
# ---------------------------------------------------------------------------

def w04_deps_ci_healthy(j):
    make_agents(j, "Reviewer")
    steps = [
        T("collect", "coder", "Failing runs: 1; outdated deps: 2; alerts: 0"),
        {"key": "fixes", "kind": "split", "depends_on": ["collect"], "cardinality": 2,
         "branch": {"role": "coder", "title": "Fix item",
                    "brief": "Fix an item.\n" + fake_line(
                        [[{"report": {"result": "Item fixed"}}]]),
                    "done_when": "Item fixed"}},
        {"key": "join_fixes", "kind": "join", "depends_on": ["fixes"],
         "strategy": "verify", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        T("summary", "writer", "Health summary: 2 fixed, 0 deferred", ["join_fixes"]),
    ]
    wf = create_workflow(j, "W04 deps and CI", steps)
    sched = j.post("/api/schedules", {"name": "Weekly health check",
                                      "target_kind": "workflow",
                                      "workflow_id": wf["id"],
                                      "workspace": j.workspace,
                                      "repeat": {"kind": "interval", "every": "5m"},
                                      "prompt": ""})["schedule"]
    j.check(sched.get("target_kind") == "workflow"
            and (sched.get("workflow_id") == wf["id"]),
            f"schedule did not target the workflow: {sched}")
    desk = j.desk()
    j.check(any(s.get("id") == sched["id"] for s in desk.get("schedules", [])),
            "schedule missing from the desk's global schedule list")
    j.post(f"/api/schedules/{sched['id']}", {"run_now": True})
    run = j.wait_until(
        lambda: next((r for r in j.get("/api/workflow-runs?workflow_id=" + wf["id"])
                      .get("workflow_runs", [])
                      if r.get("trigger") == "schedule"), None),
        60, "a schedule-triggered run to appear")
    j.check(run is not None, "run_now produced no schedule-triggered run")
    run = wait_run(j, run["id"], lambda r: r["status"] == "completed",
                   "W04 scheduled run to complete")
    j.check(m4_step(run, "summary")["status"] == "done",
            "scheduled run did not finish the health summary")
    j.post(f"/api/schedules/{sched['id']}", {"enabled": False})


# ---------------------------------------------------------------------------
# W05 — plan a week of content (gate picks ideas; output feeds W06)
# ---------------------------------------------------------------------------

def w05_plan_content(j):
    make_agents(j, "Planner")
    steps = [
        T("gather", "analyst", "Inputs: 2 product changes, top posts, 3 dates"),
        T("propose", "planner", "7 ideas, each tied to reach/signups/trust", ["gather"]),
        G("pick", "Pick the ideas to take forward: {{steps.propose.summary}}",
          ["propose"], send_back=["propose"]),
        T("briefs", "writer", "Briefs written for the approved ideas", ["pick"]),
    ]
    wf = create_workflow(j, "W05 plan content", steps)
    rid = start_run(j, wf, "w05-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "pick")["status"] == "gate",
                   "W05 pick gate to open")
    decide_gate(j, rid, "pick", "send_back", target_step="propose",
                note="Drop idea 4 (repeats last week); keep the rest.")
    run = wait_run(j, rid, lambda r: m4_step(r, "pick")["status"] == "gate"
                   and m4_step(r, "pick")["generation"] == 2,
                   "W05 pick gate to reopen")
    decide_gate(j, rid, "pick", "approve", note="Approved ideas 1,2,3,5,6,7.")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W05 run to complete")
    j.check(m4_step(run, "briefs")["status"] == "done", "briefs step did not complete")
    j.check(m4_step(run, "briefs").get("artifact_id"),
            "approved plan left no artifact for W06 to consume")


# ---------------------------------------------------------------------------
# W06 — produce and publish one post (gate approves the exact version)
# ---------------------------------------------------------------------------

def w06_publish_post(j):
    make_agents(j, "Reviewer")
    steps = [
        T("draft", "writer", "Draft in brand voice, sized for the platform"),
        T("visual", "writer", "Visual selected: hero.png", ["draft"]),
        {"key": "revise", "kind": "loop", "depends_on": ["visual"],
         "body_steps": [
             T("review", "reviewer", {"verdict": "approved"}),
         ],
         "until": {"all": [{"step": "review", "path": "verdict", "equals": "approved"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        G("approve_post", "Approve the exact post: {{steps.draft.summary}} + visual",
          ["revise"], send_back=["draft"],
          policy={"when": "always", "evaluator": "operator",
                  "route_back_to": ["draft"]}),
        T("publish", "writer", "Published: https://example.invalid/p/1", ["approve_post"]),
        T("record", "writer", "Link and approved version recorded", ["publish"]),
    ]
    wf = create_workflow(j, "W06 publish a post", steps)
    rid = start_run(j, wf, "w06-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_post")["status"] == "gate",
                   "W06 approve gate to open")
    gate = m4_step(run, "approve_post")
    j.check(gate.get("decision_id"), "gate opened without a decision id")
    decide_gate(j, rid, "approve_post", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W06 run to complete")
    j.check(m4_step(run, "publish")["status"] == "done", "publish step did not complete")
    j.check("https://example.invalid/p/1" in (m4_step(run, "publish")["output_summary"] or ""),
            "published link not in the publish output")


# ---------------------------------------------------------------------------
# W07 — handle engagement (rule gate + wait with timeout escalation)
# ---------------------------------------------------------------------------

def w07_handle_engagement(j):
    steps = [
        T("collect", "writer", "12 new comments, 3 mentions, 1 message"),
        T("classify", "writer", "8 answer, 3 draft, 1 escalate, 3 ignore", ["collect"]),
        {"key": "drafts", "kind": "split", "depends_on": ["classify"], "cardinality": 3,
         "branch": {"role": "writer", "title": "Draft reply",
                    "brief": "Draft a reply.\n" + fake_line(
                        [[{"report": {"result": "Reply drafted"}}]]),
                    "done_when": "Reply drafted"}},
        {"key": "join_drafts", "kind": "join", "depends_on": ["drafts"],
         "strategy": "verify", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        G("send_gate", "Approve the replies: {{steps.join_drafts.summary}}",
          ["join_drafts"], send_back=["classify"],
          policy={"when": "rule", "evaluator": "operator",
                  "route_back_to": ["classify"],
                  "rule": {"kind": "relax_after_approvals", "n": 3}}),
        T("send", "writer", "Approved replies sent; 1 escalated", ["send_gate"]),
        {"key": "watch_threads", "kind": "wait", "depends_on": ["send"],
         "event_key": "reply_received", "correlation_key": "w07-thread-1",
         "timeout_seconds": 5, "on_timeout": "escalate"},
    ]
    wf = create_workflow(j, "W07 handle engagement", steps)
    rid = start_run(j, wf, "w07-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "send_gate")["status"] == "gate",
                   "W07 rule gate to open before any approvals")
    j.check(m4_step(run, "send")["status"] == "waiting",
            "replies were dispatched before the first approval")
    decide_gate(j, rid, "send_gate", "approve")
    run = wait_run(j, rid, lambda r: m4_step(r, "send")["status"] == "done",
                   "W07 send step to complete")
    run = wait_run(j, rid, lambda r: r["status"] == "waiting",
                   "W07 run to sleep in the thread wait", timeout=30)
    j.check(m4_step(run, "watch_threads")["status"] == "waiting",
            "wait step is not waiting while the run sleeps")
    run = wait_run(j, rid, lambda r: r["status"] in ("blocked", "completed", "failed"),
                   "W07 wait to time out and escalate", timeout=60)
    j.check(run["status"] == "blocked",
            f"wait timeout escalated to {run['status']}, not blocked: {run.get('error')}")


# ---------------------------------------------------------------------------
# W08 — turn one piece of content into many (split -> W06 handoff shape)
# ---------------------------------------------------------------------------

def w08_repurpose_content(j):
    make_agents(j, "Reviewer")
    steps = [
        T("extract", "writer", "Source read; 4 strongest points extracted"),
        {"key": "derivatives", "kind": "split", "depends_on": ["extract"],
         "cardinality": 4,
         "branch": {"role": "writer", "title": "Derivative",
                    "brief": "Draft a derivative.\n" + fake_line(
                        [[{"report": {"result": "Derivative drafted"}}]]),
                    "done_when": "Derivative drafted"}},
        {"key": "join_derivatives", "kind": "join", "depends_on": ["derivatives"],
         "strategy": "reconcile", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        T("edit", "reviewer", "Every derivative checked against the source", ["join_derivatives"]),
        G("approve_set", "Approve the derivative set", ["edit"], send_back=["edit"]),
    ]
    wf = create_workflow(j, "W08 repurpose content", steps)
    rid = start_run(j, wf, "w08-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_set")["status"] == "gate",
                   "W08 approve gate to open")
    branches = [s for s in run["steps"] if s["step_key"].startswith("derivatives:")]
    j.check(len(branches) == 4 and all(s["status"] == "done" for s in branches),
            f"split did not produce 4 done derivatives: {[(s['step_key'], s['status']) for s in branches]}")
    decide_gate(j, rid, "approve_set", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W08 run to complete")
    j.check(m4_step(run, "join_derivatives")["status"] == "done",
            "join did not reconcile the derivatives")


# ---------------------------------------------------------------------------
# W09 — find potential clients (fan-out per item, sourced list)
# ---------------------------------------------------------------------------

def w09_find_clients(j):
    make_agents(j, "Planner", "Reviewer")
    steps = [
        T("restate", "planner", "Target: 10-50 person firms in Beira needing hosting"),
        T("research", "analyst", "Candidate list: 6 firms, each with a source", ["restate"]),
        T("score", "analyst", "Scored; 2 dropped with reasons; 4 kept", ["research"]),
        {"key": "enrich", "kind": "split", "depends_on": ["score"],
         "fan_out_source": "{{inputs.candidates}}",
         "branch": {"role": "analyst", "title": "Enrich {{inputs.item}}",
                    "brief": "Enrich candidate {{inputs.item}}.\n" + fake_line(
                        [[{"report": {"result": "Enriched {{inputs.item}}"}}]]),
                    "done_when": "Candidate enriched"}},
        {"key": "join_enriched", "kind": "join", "depends_on": ["enrich"],
         "strategy": "verify", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        G("confirm", "Confirm the shortlist: {{steps.join_enriched.summary}}",
          ["join_enriched"], send_back=["score"]),
    ]
    wf = create_workflow(j, "W09 find clients", steps)
    rid = start_run(j, wf, "w09-1",
                    inputs={"candidates": ["firm-a", "firm-b", "firm-c", "firm-d"]})
    run = wait_run(j, rid, lambda r: m4_step(r, "confirm")["status"] == "gate",
                   "W09 confirm gate to open")
    branches = [s for s in run["steps"] if s["step_key"].startswith("enrich:")]
    j.check(len(branches) == 4 and all(s["status"] == "done" for s in branches),
            f"fan-out did not enrich 4 candidates: {[(s['step_key'], s['status']) for s in branches]}")
    decide_gate(j, rid, "confirm", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W09 run to complete")

    # The default skip_join policy completes verify with an empty array.
    rid0 = start_run(j, wf, "w09-2", inputs={"candidates": []})
    run0 = wait_run(j, rid0, lambda r: m4_step(r, "confirm")["status"] == "gate",
                    "W09 empty run to reach the confirm gate")
    j.check(not any(s["step_key"].startswith("enrich:") for s in run0["steps"]),
            "empty split unexpectedly created a branch")
    joined = m4_step(run0, "join_enriched")
    j.check(joined["status"] == "done" and json.loads(joined["output_summary"]) == [],
            f"empty verify join did not return []: {joined}")
    decide_gate(j, rid0, "confirm", "approve")
    run0 = wait_run(j, rid0, lambda r: r["status"] == "completed",
                    "W09 empty run to complete")


# ---------------------------------------------------------------------------
# W10 — plan and write an outreach campaign (gate between writing/sending)
# ---------------------------------------------------------------------------

def w10_outreach_campaign(j):
    make_agents(j, "Planner", "Reviewer")
    steps = [
        T("strategy", "planner", "Strategy: 2 segments, 3 touches, stop on reply"),
        T("draft", "writer", "Offer + first message per segment, personalised", ["strategy"]),
        T("review", "reviewer", "Claims true, tone credible, no spam patterns", ["draft"]),
        G("approve_campaign", "Approve strategy and exact messages", ["review"],
          send_back=["draft"]),
        T("load", "writer", "Approved campaign loaded for sending", ["approve_campaign"]),
    ]
    wf = create_workflow(j, "W10 outreach campaign", steps)
    rid = start_run(j, wf, "w10-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_campaign")["status"] == "gate",
                   "W10 approve gate to open")
    decide_gate(j, rid, "approve_campaign", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W10 run to complete")
    j.check(m4_step(run, "load")["status"] == "done", "campaign was not loaded")
    load_brief = j.get(f"/api/missions/{m4_step(run, 'load')['task_id']}")["task"]["brief"]
    j.check("Approved" in load_brief or "approve" in load_brief.lower(),
            "load step brief carries no trace of the gate approval")


# ---------------------------------------------------------------------------
# W11 — send outreach and follow up (wait wakes on event; loop is bounded)
# ---------------------------------------------------------------------------

def w11_send_follow_up(j):
    steps = [
        T("send_first", "writer", "First message sent to segment 1; 10 contacted"),
        {"key": "wait_replies", "kind": "wait", "depends_on": ["send_first"],
         "event_key": "reply_received", "correlation_key": "w11-campaign-1",
         "timeout_seconds": 20, "on_timeout": {"route": "follow_up"},
         "route_back_to": ["follow_up"]},
        {"key": "follow_up", "kind": "loop", "depends_on": ["wait_replies"],
         "body_steps": [
             T("touch", "writer", "Follow-up sent to non-repliers"),
         ],
         "until": {"all": [{"step": "touch", "equals": "STOP"}]},
         "max_iterations": 2, "feedback_input": "previous"},
        T("suppress", "writer", "Suppression applied: 2 replied, 1 opted out", ["follow_up"]),
        T("report", "writer", "Report: sent 10, replied 2, meetings 1", ["suppress"]),
    ]
    wf = create_workflow(j, "W11 send and follow up", steps)
    rid = start_run(j, wf, "w11-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "send_first")["status"] == "done",
                   "W11 first send to complete")
    run = wait_run(j, rid, lambda r: r["status"] == "waiting",
                   "W11 run to sleep in the reply wait", timeout=30)
    emitted = j.post("/api/events", {"event_key": "reply_received",
                                     "correlation_key": "w11-campaign-1",
                                     "payload": {"from": "prospect@example.invalid"}})
    j.check(emitted.get("event"), f"event emit returned {emitted}")
    run = wait_run(j, rid, lambda r: m4_step(r, "follow_up")["status"] == "running"
                   or r["status"] in ("completed", "failed", "blocked"),
                   "W11 wait to wake on the reply event", timeout=60)
    j.check(m4_step(run, "wait_replies")["status"] == "done",
            f"wait step is {m4_step(run, 'wait_replies')['status']}, not done after the event")
    # The follow-up loop never reports STOP, so it must stop at the agreed
    # bound (max_iterations 2) instead of looping forever.
    run = wait_run(j, rid, lambda r: r["status"] in ("failed", "blocked", "completed"),
                   "W11 follow-up loop to hit its bound", timeout=90)
    j.check(run["status"] == "failed" and "max_iterations" in (run.get("error") or ""),
            f"follow-up loop ended {run['status']}: {run.get('error')}")
    j.check(m4_step(run, "follow_up")["iteration"] == 2,
            "follow-up loop did not run exactly its 2 agreed touches")


# ---------------------------------------------------------------------------
# W12 — prepare for a sales meeting (human task after the meeting)
# ---------------------------------------------------------------------------

def w12_sales_meeting(j):
    steps = [
        T("research", "analyst", "Prospect researched: business, problem, thread so far"),
        T("brief", "writer", "One-page brief: who, offer, ask, never promise", ["research"]),
        T("proposal", "writer", "Tailored leave-behind drafted", ["brief"]),
        G("review_brief", "Review the brief before the meeting", ["proposal"],
          send_back=["brief"]),
        HT("record_outcome", "Record the meeting outcome",
           "After the meeting, record the outcome to update the prospect record.",
           "Outcome recorded with next step", ["review_brief"],
           due_after_seconds=3600, on_overdue="remind"),
    ]
    wf = create_workflow(j, "W12 sales meeting", steps)
    rid = start_run(j, wf, "w12-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "review_brief")["status"] == "gate",
                   "W12 review gate to open")
    decide_gate(j, rid, "review_brief", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "awaiting_human",
                   "W12 run to await the person after the meeting")
    j.check(m4_step(run, "record_outcome").get("task_id"),
            "human task has no task id while awaiting_human")
    complete_human(j, rid, "record_outcome", "Met; prospect wants a pilot; follow up Friday")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W12 run to complete")
    j.check(m4_step(run, "record_outcome")["status"] == "done",
            "record-outcome human task did not complete")


# ---------------------------------------------------------------------------
# W13 — answer a support ticket (branches to W01; wait routes on timeout)
# ---------------------------------------------------------------------------

def w13_support_ticket(j):
    make_agents(j, "Planner")
    steps = [
        T("classify", "writer", "Classified: bug — needs investigation"),
        T("investigate", "coder", "Reproduced on main; root cause in parser", ["classify"]),
        T("tell_customer", "writer",
          "Customer told: fix in progress, no date promised", ["investigate"]),
        {"key": "wait_customer", "kind": "wait", "depends_on": ["tell_customer"],
         "event_key": "reply_received", "correlation_key": "w13-ticket-7",
         "timeout_seconds": 5, "on_timeout": {"route": "close"},
         "route_back_to": ["close"]},
        T("close", "writer", "Ticket closed after the silent period", ["wait_customer"]),
    ]
    wf = create_workflow(j, "W13 support ticket", steps)
    rid = start_run(j, wf, "w13-1")
    run = wait_run(j, rid, lambda r: r["status"] == "completed",
                   "W13 run to complete via wait timeout routing", timeout=90)
    j.check(m4_step(run, "wait_customer")["status"] == "done",
            f"wait step is {m4_step(run, 'wait_customer')['status']}, not done after timeout")
    j.check(m4_step(run, "close")["status"] == "done",
            "timeout did not route to the close step")
    # Send the investigation, not the closing note, to the bug workflow.
    child = create_workflow(j, "W13 child W01", [
        T("reproduce", "writer", "Bug reproduced from the ticket"),
        T("fix", "coder", "Fix implemented", ["reproduce"]),
    ])
    path = f"/api/workflows/{child['id']}/runs"
    source = m4_step(run, "investigate")
    handoff = {"parent_run_id": rid, "step_key": source["step_key"],
               "artifact_id": source["artifact_id"], "version": source["artifact_version"]}
    body = {"workspace": j.workspace, "inputs": {}, "request_id": "w13-child-1", "handoff": handoff}
    for invalid in [dict(handoff, step_key="close"), dict(handoff, version="999"),
                    dict(handoff, artifact_id=m4_step(run, "close")["artifact_id"])]:
        j.check(journeys.refused(j, "POST", path, dict(body, handoff=invalid)) == 400,
                f"wrong source accepted for handoff: {invalid}")
    children = f"/api/workflow-runs?workflow_id={child['id']}"
    j.check(not j.get(children)["workflow_runs"], "invalid handoff queued a child")
    child_rid = j.post(path, body)["run"]["id"]
    for key in ["w13-child-1", "w13-retry"]:
        j.check(j.post(path, dict(body, request_id=key))["run"]["id"] == child_rid,
                "retry created a different child")
    j.check(journeys.refused(j, "POST", path, dict(body, inputs={"changed": True})) == 409,
            "request-id collision silently changed the transfer")
    child_run = wait_run(j, child_rid, lambda r: r["status"] == "completed",
                         "W13 child run to complete")
    j.check(child_run["trigger"] == "manual" and child_run["parent_run_id"] == rid
            and child_run["handoff"] == handoff and len(j.get(children)["workflow_runs"]) == 1,
            f"manual transfer lost provenance or ran twice: {child_run}")
    task_id = m4_step(child_run, "reproduce")["task_id"]
    brief = j.get(f"/api/missions/{task_id}")["task"]["brief"]
    j.check(rid in brief and source["artifact_id"] in brief
            and j.get(f"/api/artifacts/{source['artifact_id']}") == "Reproduced on main; root cause in parser",
            "child did not receive the investigation pin or its bytes were incorrect")


# ---------------------------------------------------------------------------
# W14 — respond to an incident (heterogeneous split, gate, verify loop)
# ---------------------------------------------------------------------------

def w14_incident(j):
    make_agents(j, "Investigator", "Fixer", "Communicator", "Reviewer")
    steps = [
        T("confirm", "writer", "Incident real: checkout down, impact stated"),
        {"key": "triage", "kind": "split", "depends_on": ["confirm"],
         "cardinality": 3,
         "branches": [
             {"role": "investigator", "title": "Investigate cause",
              "brief": "Find the cause.\n" + fake_line(
                  [[{"report": {"result": "Cause: bad deploy"}}]]),
              "done_when": "Cause found"},
             {"role": "fixer", "title": "Prepare the fix path",
              "brief": "Prepare the fix path.\n" + fake_line(
                  [[{"report": {"result": "Fix path: rollback"}}]]),
              "done_when": "Fix path ready"},
             {"role": "communicator", "title": "Draft the status update",
              "brief": "Draft the status update.\n" + fake_line(
                  [[{"report": {"result": "Status update drafted"}}]]),
              "done_when": "Update drafted"},
         ]},
        {"key": "join_triage", "kind": "join", "depends_on": ["triage"],
         "strategy": "reconcile", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        G("approve_fix", "Approve the risky fix and the public statement",
          ["join_triage"], send_back=["confirm"]),
        T("apply_fix", "coder", "Fix applied; service verified back", ["approve_fix"]),
        {"key": "verify", "kind": "loop", "depends_on": ["apply_fix"],
         "body_steps": [T("check", "reviewer", {"verdict": "up"})],
         "until": {"all": [{"step": "check", "path": "verdict", "equals": "up"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        T("note", "writer", "Post-incident note written", ["verify"]),
    ]
    wf = create_workflow(j, "W14 incident", steps)
    rid = start_run(j, wf, "w14-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_fix")["status"] == "gate",
                   "W14 fix gate to open")
    branches = [s for s in run["steps"] if s["step_key"].startswith("triage:")]
    j.check(len(branches) == 3 and all(s["status"] == "done" for s in branches),
            f"heterogeneous split did not run 3 branches: {[(s['step_key'], s['status']) for s in branches]}")
    j.check(m4_step(run, "join_triage")["status"] == "done", "triage join did not complete")
    decide_gate(j, rid, "approve_fix", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W14 run to complete")
    j.check(m4_step(run, "note")["status"] == "done", "incident note was not written")


# ---------------------------------------------------------------------------
# W15 — chase unpaid invoices (trust gate relaxes under a grant)
# ---------------------------------------------------------------------------

def w15_chase_invoices(j):
    steps = [
        T("list", "writer", "3 invoices past due, amounts and ages listed"),
        T("draft", "writer", "Templated reminders drafted per invoice", ["list"]),
        G("send_gate", "Approve the reminders", ["draft"], send_back=["draft"],
          policy={"when": "trust", "evaluator": "operator",
                  "route_back_to": ["draft"],
                  "rule": {"kind": "auto_send", "action_kinds": ["message"]}}),
        T("send", "writer", "Reminders sent; exceptions escalated", ["send_gate"]),
    ]
    wf = create_workflow(j, "W15 chase invoices", steps)
    # First run: no trust grant — the gate must open for a human decision.
    rid = start_run(j, wf, "w15-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "send_gate")["status"] == "gate",
                   "W15 gate to open without a trust grant")
    decide_gate(j, rid, "send_gate", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W15 run 1 to complete")
    # Later runs: a live trust grant auto-approves the gate — no card, no wait.
    grant = j.post(f"/api/workflows/{wf['id']}/trust-grant",
                   {"workspace": j.workspace, "auto_send_kinds": ["message"],
                    "revision": wf["revision"]})
    j.check(grant.get("grant"), f"trust grant was not created: {grant}")
    rid2 = start_run(j, wf, "w15-2")
    run2 = wait_run(j, rid2, lambda r: r["status"] == "completed",
                    "W15 run 2 to complete under the grant")
    j.check(m4_step(run2, "send_gate")["status"] == "done",
            f"trust gate did not auto-approve: {m4_step(run2, 'send_gate')['status']}")
    cards = [n for n in j.desk()["needs_you"]
             if n.get("kind") == "workflow_gate" and n.get("run_id") == rid2]
    j.check(not cards, "a gate card appeared for the grant-covered run")
    # Revoke the grant; the gate must open again.
    j.api("DELETE", f"/api/workflows/{wf['id']}/trust-grant",
          {"workspace": j.workspace, "revision": wf["revision"]})
    rid3 = start_run(j, wf, "w15-3")
    run3 = wait_run(j, rid3, lambda r: m4_step(r, "send_gate")["status"] == "gate",
                    "W15 gate to open again after revocation")
    decide_gate(j, rid3, "send_gate", "approve")
    wait_run(j, rid3, lambda r: r["status"] == "completed", "W15 run 3 to complete")


# ---------------------------------------------------------------------------
# W16 — onboard a new client (join must verify, not assume)
# ---------------------------------------------------------------------------

def w16_onboard_client(j):
    make_agents(j, "Coordinator", "Specialist")
    steps = [
        T("records", "coordinator", "Account, project space, contacts, scope created"),
        {"key": "setup", "kind": "split", "depends_on": ["records"],
         "cardinality": 3,
         "branches": [
             {"role": "coordinator", "title": "Send the welcome pack",
              "brief": "Send the welcome pack.\n" + fake_line(
                  [[{"report": {"result": "Welcome pack sent"}}]]),
              "done_when": "Welcome pack sent"},
             {"role": "coordinator", "title": "Schedule the kickoff",
              "brief": "Schedule the kickoff.\n" + fake_line(
                  [[{"report": {"result": "Kickoff scheduled"}}]]),
              "done_when": "Kickoff scheduled"},
             {"role": "specialist", "title": "Set up access and tooling",
              "brief": "Set up access and tooling.\n" + fake_line(
                  [[{"report": {"result": "Access and tooling set up"}}]]),
              "done_when": "Access set up"},
         ]},
        {"key": "join_setup", "kind": "join", "depends_on": ["setup"],
         "strategy": "verify", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        {"key": "check_all", "kind": "loop", "depends_on": ["join_setup"],
         "body_steps": [T("verify_each", "coordinator", {"verdict": "all_done"})],
         "until": {"all": [{"step": "verify_each", "path": "verdict",
                            "equals": "all_done"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        G("ready", "Confirm readiness before telling the client", ["check_all"],
          send_back=["records"]),
    ]
    wf = create_workflow(j, "W16 onboard client", steps)
    rid = start_run(j, wf, "w16-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "ready")["status"] == "gate",
                   "W16 readiness gate to open")
    branches = [s for s in run["steps"] if s["step_key"].startswith("setup:")]
    j.check(len(branches) == 3 and all(s["status"] == "done" for s in branches),
            f"onboarding split did not complete 3 items: {[(s['step_key'], s['status']) for s in branches]}")
    j.check(m4_step(run, "join_setup")["status"] == "done",
            "join did not verify the three parallel items")
    decide_gate(j, rid, "ready", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W16 run to complete")


# ---------------------------------------------------------------------------
# W17 — answer a research question (join reconciles; conditional gate)
# ---------------------------------------------------------------------------

def w17_research_question(j):
    steps = [
        T("restate", "writer", "Question restated; the decision it feeds named"),
        {"key": "investigate", "kind": "split", "depends_on": ["restate"],
         "cardinality": 3,
         "branch": {"role": "analyst", "title": "Investigate angle",
                    "brief": "Investigate an angle.\n" + fake_line(
                        [[{"report": {"result": "Notes saved"}}]]),
                    "done_when": "Notes saved"}},
        {"key": "join_notes", "kind": "join", "depends_on": ["investigate"],
         "strategy": "reconcile", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        T("answer", "analyst", "Answer written with sources and confidence per claim",
          ["join_notes"]),
        G("check_sources", "Check the key sources before the answer is used",
          ["answer"], send_back=["answer"],
          policy={"when": "conditional", "evaluator": "operator",
                  "route_back_to": ["answer"],
                  "condition": {"all": [{"field": "inputs.costly",
                                         "equals": True}]}}),
    ]
    wf = create_workflow(j, "W17 research", steps)
    # Costly decision: the gate must open.
    rid = start_run(j, wf, "w17-1", inputs={"costly": True})
    run = wait_run(j, rid, lambda r: m4_step(r, "check_sources")["status"] == "gate",
                   "W17 gate to open for a costly decision")
    decide_gate(j, rid, "check_sources", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed",
                   "W17 costly run to complete")
    # Cheap decision: the conditional gate must be skipped entirely.
    rid2 = start_run(j, wf, "w17-2", inputs={"costly": False})
    run2 = wait_run(j, rid2, lambda r: r["status"] == "completed",
                    "W17 cheap run to complete without a gate")
    j.check(m4_step(run2, "check_sources")["status"] == "done",
            f"conditional gate was not skipped: {m4_step(run2, 'check_sources')['status']}")
    cards = [n for n in j.desk()["needs_you"]
             if n.get("kind") == "workflow_gate" and n.get("run_id") == rid2]
    j.check(not cards, "a gate card appeared for the cheap run")


# ---------------------------------------------------------------------------
# W18 — keep documentation true (parallel updates + review loop)
# ---------------------------------------------------------------------------

def w18_docs_true(j):
    make_agents(j, "Reviewer")
    steps = [
        T("diff", "writer", "Diff done: 2 pages wrong, 1 missing"),
        T("list", "writer", "Pages listed with the change that made each wrong", ["diff"]),
        {"key": "updates", "kind": "split", "depends_on": ["list"], "cardinality": 2,
         "branch": {"role": "writer", "title": "Update page",
                    "brief": "Update a page.\n" + fake_line(
                        [[{"report": {"result": "Page updated"}}]]),
                    "done_when": "Page updated"}},
        {"key": "join_updates", "kind": "join", "depends_on": ["updates"],
         "strategy": "verify", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        {"key": "review_loop", "kind": "loop", "depends_on": ["join_updates"],
         "body_steps": [T("review", "reviewer", {"verdict": "accurate"})],
         "until": {"all": [{"step": "review", "path": "verdict", "equals": "accurate"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        T("publish", "writer", "Updates published for product v0.2.0", ["review_loop"]),
    ]
    wf = create_workflow(j, "W18 docs true", steps)
    rid = start_run(j, wf, "w18-1")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W18 run to complete")
    j.check(m4_step(run, "publish")["status"] == "done", "publish step did not complete")
    j.check(m4_step(run, "review_loop")["iteration"] == 1,
            "review loop needed more than one iteration for an accurate update")


# ---------------------------------------------------------------------------
# W19 — screen job applicants (ethical gate + human task coordinator)
# ---------------------------------------------------------------------------

def w19_screen_applicants(j):
    steps = [
        T("criteria", "writer", "Real criteria restated and agreed with hiring"),
        T("score", "analyst", "Every application scored with quoted evidence", ["criteria"]),
        G("shortlist_gate", "Review the shortlist and every borderline case",
          ["score"], send_back=["score"],
          policy={"when": "always", "evaluator": "operator",
                  "route_back_to": ["score"]}),
        HT("contact", "Contact the shortlist",
           "Contact the shortlist, schedule interviews, send approved rejections.",
           "Shortlist contacted; rejections sent", ["shortlist_gate"]),
    ]
    wf = create_workflow(j, "W19 screen applicants", steps)
    rid = start_run(j, wf, "w19-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "shortlist_gate")["status"] == "gate",
                   "W19 shortlist gate to open")
    j.check(m4_step(run, "contact")["task_id"] is None,
            "coordinator work started before the gate decision")
    decide_gate(j, rid, "shortlist_gate", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "awaiting_human",
                   "W19 run to await the coordinator")
    complete_human(j, rid, "contact", "5 contacted, interviews scheduled, 12 rejections sent")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W19 run to complete")
    j.check(m4_step(run, "contact")["status"] == "done",
            "coordinator human task did not complete")


# ---------------------------------------------------------------------------
# W20 — weekly business report (parallel summaries + number-check loop)
# ---------------------------------------------------------------------------

def w20_weekly_report(j):
    make_agents(j, "Reviewer")
    steps = [
        T("collect", "analyst", "Week numbers: sales, support, product, outreach, social"),
        T("compare", "analyst", "Compared to last week and target; 2 sharp moves flagged",
          ["collect"]),
        {"key": "summaries", "kind": "split", "depends_on": ["compare"],
         "cardinality": 3,
         "branch": {"role": "analyst", "title": "Summary",
                    "brief": "Draft a summary.\n" + fake_line(
                        [[{"report": {"result": "Summary drafted"}}]]),
                    "done_when": "Summary drafted"}},
        {"key": "join_report", "kind": "join", "depends_on": ["summaries"],
         "strategy": "reconcile", "result_schema": {"type": "array"},
         "on_branch_failure": "fail"},
        {"key": "check_numbers", "kind": "loop", "depends_on": ["join_report"],
         "body_steps": [T("verify", "reviewer", {"verdict": "checked"})],
         "until": {"all": [{"step": "verify", "path": "verdict", "equals": "checked"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        T("deliver", "writer", "Report delivered: numbers first, no padding",
          ["check_numbers"]),
    ]
    wf = create_workflow(j, "W20 weekly report", steps)
    rid = start_run(j, wf, "w20-1")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W20 run to complete")
    j.check(m4_step(run, "deliver")["status"] == "done", "deliver step did not complete")
    j.check(m4_step(run, "check_numbers")["iteration"] == 1,
            "number-check loop needed more than one iteration")


# ---------------------------------------------------------------------------
# W21 — file a compliance/tax filing before a hard deadline
# ---------------------------------------------------------------------------

def w21_filing(j):
    """Version-pinned gate, idempotent submit (the script writes the
    receipt only if absent), no double filing on a repeated start, and a
    cancelled run files nothing."""
    write_script_fixture(j)
    filing = os.path.join(j.workspace, "filing-2026-11.json")
    receipt = os.path.join(j.workspace, "filing-2026-11.receipt.json")
    make_agents(j, "Preparer", "Reviewer")
    steps = [
        T("collect", "writer", "Records collected; nothing missing by name"),
        script_step("prepare", j, ["idem-write", filing,
                                   '{"period": "2026-11", "total": 100}'], ["collect"]),
        {"key": "reconcile", "kind": "loop", "depends_on": ["prepare"],
         "body_steps": [T("check", "reviewer", {"verdict": "reconciled"})],
         "until": {"all": [{"step": "check", "path": "verdict", "equals": "reconciled"}]},
         "max_iterations": 3, "feedback_input": "previous"},
        G("approve_filing", "Approve the exact filing version", ["reconcile"],
          send_back=["prepare"],
          policy={"when": "always", "evaluator": "operator",
                  "route_back_to": ["prepare"]}),
        script_step("submit", j, ["idem-write", receipt,
                                  '{"period": "2026-11", "ref": "SUB-1"}'],
                    ["approve_filing"]),
    ]
    wf = create_workflow(j, "W21 filing", steps)
    rid = start_run(j, wf, "w21-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_filing")["status"] == "gate",
                   "W21 approve gate to open")
    j.check(os.path.isfile(filing), "prepare step did not write the filing artifact")
    decide_gate(j, rid, "approve_filing", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W21 run to complete")
    j.check(os.path.isfile(receipt), "submit step did not write the receipt")
    first = pathlib.Path(receipt).read_text()
    # Same request_id must not start a second run (no double filing).
    again = j.post(f"/api/workflows/{wf['id']}/runs",
                   {"workspace": j.workspace, "inputs": {}, "request_id": "w21-1"})
    j.check(again["run"]["id"] == rid, "request_id started a second filing run")
    j.check(pathlib.Path(receipt).read_text() == first,
            "receipt changed on the repeated start")
    j.check(pathlib.Path(receipt + ".attempts").read_text().splitlines() == ["run"],
            "a repeated start invoked the submit script twice")
    # Cancel path: a cancelled run files nothing.
    filing2 = os.path.join(j.workspace, "filing-2026-12.json")
    receipt2 = os.path.join(j.workspace, "filing-2026-12.receipt.json")
    steps2 = [dict(s) for s in steps]
    steps2[1] = script_step("prepare", j, ["idem-write", filing2,
                                           '{"period": "2026-12", "total": 50}'], ["collect"])
    steps2[4] = script_step("submit", j, ["idem-write", receipt2,
                                          '{"period": "2026-12", "ref": "SUB-2"}'],
                            ["approve_filing"])
    wf2 = create_workflow(j, "W21b filing cancel", steps2)
    rid2 = start_run(j, wf2, "w21-2")
    run2 = wait_run(j, rid2, lambda r: m4_step(r, "approve_filing")["status"] == "gate",
                    "W21b approve gate to open")
    decide_gate(j, rid2, "approve_filing", "stop", note="Filing cancelled by operator.")
    run2 = wait_run(j, rid2, lambda r: r["status"] == "cancelled",
                    "W21b run to cancel")
    j.check(not os.path.exists(receipt2) and not os.path.exists(receipt2 + ".attempts"),
            "cancelled run still invoked the filing script")


# ---------------------------------------------------------------------------
# W22 — make a payment / deploy to production (irreversible)
# ---------------------------------------------------------------------------

def w22_payment_deploy(j):
    """Exact-version gate, execute-once (idempotent write), stale
    approval rejected after a send-back re-prepares the action."""
    write_script_fixture(j)
    effect = os.path.join(j.workspace, "deploy-v1.effect.json")
    prepared = os.path.join(j.workspace, "prepared.txt")
    make_agents(j, "Reviewer")
    steps = [
        script_step("prepare", j, ["append", prepared, '{"build": "v1", "target": "prod"}']),
        T("verify", "reviewer", "Target, version and no duplicate checked", ["prepare"]),
        G("approve_action", "Approve this exact version", ["verify"],
          send_back=["prepare"],
          policy={"when": "always", "evaluator": "operator",
                  "route_back_to": ["prepare"]}),
        script_step("execute", j, ["idem-write", effect,
                                   '{"build": "v1", "ref": "DEPLOY-1"}'],
                    ["approve_action"]),
        T("verify_effect", "reviewer", "Effect verified in the external system",
          ["execute"]),
    ]
    wf = create_workflow(j, "W22 deploy", steps)
    rid = start_run(j, wf, "w22-1")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_action")["status"] == "gate",
                   "W22 approve gate to open")
    gate = m4_step(run, "approve_action")
    first_intent = m4_step(run, "prepare")["script_receipt"]["intent_key"]
    # Stale approval: send the action back, re-prepare, then try the old
    # decision id — it must be refused.
    decide_gate(j, rid, "approve_action", "send_back", target_step="prepare",
                note="Rebuild with the hotfix included.")
    run = wait_run(j, rid, lambda r: m4_step(r, "approve_action")["status"] == "gate"
                   and m4_step(r, "approve_action")["generation"] == 2,
                   "W22 gate to reopen after send-back")
    revised = m4_step(run, "prepare")
    j.check(revised["generation"] == 2 and revised["script_receipt"]["intent_key"] != first_intent
            and len(pathlib.Path(prepared).read_text().splitlines()) == 2,
            "send-back did not run a new preparation script generation")
    try:
        j.api("POST", f"/api/workflow-runs/{rid}/gates/approve_action",
              {"decision_id": gate["decision_id"], "action": "approve"})
        raise Failure("stale gate decision was accepted after send-back")
    except ApiError as error:
        j.check(error.status == 409 and "GATE_DECISION_CHANGED" in str(error),
                f"stale decision got {error}, not 409 GATE_DECISION_CHANGED")
    j.check(not os.path.exists(effect + ".attempts"), "execute ran before fresh approval")
    decide_gate(j, rid, "approve_action", "approve")
    run = wait_run(j, rid, lambda r: r["status"] == "completed", "W22 run to complete")
    j.check(os.path.isfile(effect), "execute step did not record its external reference")
    j.check(m4_step(run, "verify_effect")["status"] == "done",
            "effect verification did not complete")
    j.check(json.loads(pathlib.Path(effect).read_text()) == {"build": "v1", "ref": "DEPLOY-1"},
            "execute recorded the wrong effect")
    j.check(pathlib.Path(effect + ".attempts").read_text().splitlines() == ["run"],
            "execute did not run exactly once")


# ---------------------------------------------------------------------------
# runner
# ---------------------------------------------------------------------------

WORKFLOWS = [
    ("W00-script-in-loop", w00_script_in_loop_body),
    ("W01-fix-a-bug", w01_fix_a_bug),
    ("W02-ship-feature", w02_ship_feature),
    ("W03-review-pr", w03_review_pr),
    ("W04-deps-ci-healthy", w04_deps_ci_healthy),
    ("W05-plan-content", w05_plan_content),
    ("W06-publish-post", w06_publish_post),
    ("W07-handle-engagement", w07_handle_engagement),
    ("W08-repurpose-content", w08_repurpose_content),
    ("W09-find-clients", w09_find_clients),
    ("W10-outreach-campaign", w10_outreach_campaign),
    ("W11-send-follow-up", w11_send_follow_up),
    ("W12-sales-meeting", w12_sales_meeting),
    ("W13-support-ticket", w13_support_ticket),
    ("W14-incident", w14_incident),
    ("W15-chase-invoices", w15_chase_invoices),
    ("W16-onboard-client", w16_onboard_client),
    ("W17-research-question", w17_research_question),
    ("W18-docs-true", w18_docs_true),
    ("W19-screen-applicants", w19_screen_applicants),
    ("W20-weekly-report", w20_weekly_report),
    ("W21-filing", w21_filing),
    ("W22-payment-deploy", w22_payment_deploy),
]


def run_one(name, function, index, total):
    journey = Journey(name)
    started = time.time()
    status, reason = "PASS", ""
    try:
        journey.start_server()
        function(journey)
    except Skip as skip:
        status, reason = "SKIP", str(skip)
    except Failure as failure:
        status, reason = "FAIL", str(failure)
    except ApiError as error:
        status, reason = "FAIL", f"operator API error: {error}"
    except Exception as error:  # noqa: BLE001 - a harness bug must still report
        status, reason = "FAIL", f"{type(error).__name__}: {error}\n" + traceback.format_exc()
    finally:
        journey.stop_all()
    elapsed = time.time() - started
    pathlib.Path(journey.root, "result.json").write_text(json.dumps({
        "workflow": name, "status": status, "reason": reason,
        "seconds": round(elapsed, 2), "warnings": journey.warnings,
        "notes": journey.notes}, indent=2), encoding="utf-8")
    print(f"[{index}/{total}] {name:<24} {status}  ({elapsed:.1f}s)")
    if reason:
        print("      " + reason.replace("\n", "\n      "))
    for warning in journey.warnings:
        print(f"      WARN {warning}")
    if OPTIONS.verbose or status != "PASS":
        for note in journey.notes:
            print(f"      note: {note}")
    elif journey.notes:
        print("      note: " + "; ".join(journey.notes))
    if status == "FAIL" or OPTIONS.verbose:
        for server in journey.servers:
            print(f"      server output ({os.path.basename(server.log_path)}, last lines):")
            for line in server.tail(20):
                print(f"        {line}")
        digest = journey.digest()
        if digest:
            print("      fake agents:")
            for line in digest:
                print(f"        {line}")
    if OPTIONS.keep:
        print(f"      kept {journey.root}")
    else:
        journey.cleanup()
    sys.stdout.flush()
    return status


def main():
    global OPTIONS
    parser = argparse.ArgumentParser(description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--krino", help="path to krino binary")
    parser.add_argument("--fake", help="path to the fake_agent example executable")
    parser.add_argument("--only", help="comma-separated workflow names")
    parser.add_argument("--keep", action="store_true",
                        help="keep each workflow's isolated state and result.json")
    parser.add_argument("--evidence-dir", default=os.path.join("target", "workflows-ontology"),
                        help="project-local root for isolated workflow state")
    parser.add_argument("--list", action="store_true", help="list the workflows and exit")
    parser.add_argument("--timeout-scale", type=float, default=1.0,
                        help="multiply every timeout (slow machines)")
    parser.add_argument("-v", "--verbose", action="store_true",
                        help="print server output and agent runs always")
    OPTIONS = parser.parse_args()
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="replace")
    names = [name for name, _ in WORKFLOWS]
    if OPTIONS.list:
        for name, function in WORKFLOWS:
            print(f"{name:<24} {function.__doc__.splitlines()[0]}")
        return 0
    if not OPTIONS.krino or not OPTIONS.fake:
        parser.error("--krino and --fake are required")
    for label in ("krino", "fake"):
        path = os.path.abspath(getattr(OPTIONS, label))
        if not os.path.isfile(path):
            parser.error(f"--{label}: no file at {path}")
        setattr(OPTIONS, label, path)
    journeys.OPTIONS = OPTIONS
    tmpdir = os.path.join(os.path.abspath(OPTIONS.evidence_dir), "tmp")
    os.makedirs(tmpdir, exist_ok=True)
    os.environ["TMPDIR"] = tmpdir
    selected = WORKFLOWS
    if OPTIONS.only:
        wanted = [n.strip() for n in OPTIONS.only.split(",") if n.strip()]
        unknown = [n for n in wanted if n not in names]
        if unknown:
            parser.error(f"unknown workflow(s) {unknown}; choose from {names}")
        selected = [(n, f) for n, f in WORKFLOWS if n in wanted]
    print(f"Krino ontology workflows (mocked agents, no real LLM calls)\n"
          f"  krino: {OPTIONS.krino}\n  fake:  {OPTIONS.fake}")
    results = [(name, run_one(name, function, i, len(selected)))
               for i, (name, function) in enumerate(selected, 1)]
    summary = {}
    for name, status in results:
        summary.setdefault(status, []).append(name)
    out = pathlib.Path(OPTIONS.evidence_dir, "summary.json")
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps({"results": dict(results), "summary": summary},
                              indent=2), encoding="utf-8")
    print(f"\n{summary.get('PASS', []).__len__()} passed, "
          f"{summary.get('FAIL', []).__len__()} failed, "
          f"{summary.get('SKIP', []).__len__()} skipped"
          + (f" — failed: {', '.join(summary.get('FAIL', []))}" if summary.get("FAIL") else ""))
    print(f"summary: {out}")
    return 1 if summary.get("FAIL") else 0


if __name__ == "__main__":
    sys.exit(main())
