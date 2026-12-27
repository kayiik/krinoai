"""Two isolated Linux relay worker containers paired to one desk (#13, #16, #17, #20).

#13: pairing, restart identity, disconnect/reconnect, selective
revocation. #17: A delegates/messages B and receives B's question and
result in the same run (one run each), desk sessions/replies/artifact
with mission/session IDs and the scripted-free model receipt, direct
dispatch separately, dispatch-only assignment rejected pre-launch.
#16: two projects, granted in-project op, cross-project and operator-only denials with audit receipts,
scoped worker context, grant expiry, revocation mid-run, and the
unrelated pairing as positive control. #20: desk restart,
connection loss (paused worker) and worker termination mid-run
each surface one actionable desk card, clear the orphan child
(relay poll watchdog), and resume the same mission/session/run
identity with no duplicate assignment. Same-runner containers, not
two VMs; disposable pairings/grants, teardown verified.

Desk runs on the runner host loopback. Each worker runs in its own
container, network, state volume and workspace, published only on a
distinct runner loopback port. Disposable credentials stay local to
this run and are never printed. Requires Docker and built binaries:
  cargo build --locked --bins --examples
  python3 tests/relay_containers.py
"""
import argparse
import hashlib
import json
import os
from pathlib import Path
import socket
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).parent))
from relay_collaboration import (  # noqa: E402
    ARTIFACT, CHILD, SCRIPTED_MODEL,
    verify_direct_and_unsupported, verify_live_collaboration)


STAGE = ["setup"]


def stage(name):
    STAGE[0] = name
    print("stage:", name, flush=True)


def check(value, message):
    if not value:
        raise RuntimeError(message)


def run(cmd, **kw):
    return subprocess.run(cmd, check=True, text=True, capture_output=True, **kw)


def run_retrying(cmd, attempts=4, **kw):
    # A step that pulls from a registry: retry transient network failures with backoff and show why each failed.
    for attempt in range(1, attempts + 1):
        try:
            return run(cmd, **kw)
        except subprocess.CalledProcessError as exc:
            detail = (exc.stderr or exc.stdout or "").strip()[-800:]
            print(f"{' '.join(cmd[:2])} failed (attempt {attempt}/{attempts}): {detail}", file=sys.stderr, flush=True)
            if attempt == attempts:
                raise
            time.sleep(5 * attempt)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def eventually(ready, seconds=60):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        if ready():
            return
        time.sleep(0.25)
    raise TimeoutError("Timed out waiting for " + ready.__name__)


def audit_rows(db_path):
    with sqlite3.connect(str(db_path), timeout=10) as db:
        return db.execute(
            "SELECT at,actor,action,subject,detail,prev_hash,hash "
            "FROM audit ORDER BY id").fetchall()


def verify_audit_chain(rows):
    prev = "0" * 64
    for at, actor, action, subject, detail, prev_hash, digest in rows:
        check(prev_hash == prev, "audit chain prev_hash mismatch")
        h = hashlib.sha256()
        h.update(prev.encode()); h.update(str(at).encode())
        for part in (actor, action, subject, detail):
            h.update(b"\0"); h.update(part.encode())
        check(h.hexdigest() == digest, "audit chain hash mismatch")
        prev = digest
    return len(rows)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/debug"))
    args = parser.parse_args()
    binaries = args.bin_dir.resolve()
    main_bin, relay_bin = binaries / "krino", binaries / "krino-relay"
    check(main_bin.exists() and relay_bin.exists(), "build krino and krino-relay first")
    run(["docker", "version", "--format", "{{.Server.Version}}"])

    evidence = {"environment": "two isolated containers on one runner",
                "staging_sha": os.environ.get("GITHUB_SHA", "local"),
                "workers": {}}
    containers, networks = [], []
    desk_proc = None
    succeeded = False
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        try:
            # Worker image: slim Python base + relay binary + fake CLI.
            ctx = folder / "ctx"
            ctx.mkdir()
            (ctx / "krino-relay").write_bytes(relay_bin.read_bytes())
            (ctx / "worker.py").write_text(CHILD)
            (ctx / "Dockerfile").write_text(
                "FROM public.ecr.aws/docker/library/python:3.12-slim\n"
                "COPY krino-relay /usr/local/bin/krino-relay\n"
                "COPY worker.py /usr/local/bin/worker.py\n"
                "RUN chmod +x /usr/local/bin/krino-relay /usr/local/bin/worker.py\n")
            run_retrying(["docker", "build", "-q", "-t", "krino-relay-worker:test", str(ctx)])

            desk = folder / "desk-state"
            work = folder / "project"
            work.mkdir()
            delivery = folder / "delivery"
            delivery.mkdir()
            env = dict(HOME=str(folder), PATH=os.environ["PATH"],
                       NO_PROXY="127.0.0.1,localhost",
                       # Shorten-only grant TTL so expiry denial is
                       # observable in-run (#16) while the #17 live
                       # exchange fits inside one grant; default 15 min.
                       KRINO_RELAY_WORKER_TTL_MS="60000")
            client = urllib.request.build_opener(urllib.request.ProxyHandler({}))
            ports, runtime_ids = {}, {}

            for label in ("a", "b"):
                state = folder / ("state-" + label)
                wdir = folder / ("work-" + label)
                state.mkdir(); wdir.mkdir()
                net = "krino-relay-" + label
                run(["docker", "network", "create", net])
                networks.append(net)
                # Mint the one-time pairing key inside the worker image,
                # against its own state volume. Never printed.
                out = run(["docker", "run", "--rm", "--user", f"{os.getuid()}:{os.getgid()}", "-v", f"{state}:/state",
                           "krino-relay-worker:test", "krino-relay", "key",
                           "--state", "/state", "--label", "desk"]).stdout
                secret_env = "KRINO_WORKER_" + label.upper() + "_KEY"
                env[secret_env] = next(s for s in out.splitlines()
                                       if s.startswith("krino_relay_"))
                port = free_port()
                ports[label] = port
                cid = run(["docker", "run", "-d", "--user", f"{os.getuid()}:{os.getgid()}", "--name", "krino-worker-" + label,
                           "--network", net,
                           "-p", f"127.0.0.1:{port}:7879",
                           "-v", f"{state}:/state", "-v", f"{wdir}:/work-{label}",
                           "-v", f"{delivery}:/delivery",
                           "-e", "HOME=/state",
                           # Shorten-only poll watchdog so #20 orphan
                           # cleanup is observable in-run; default 45s.
                           # 20s stays safely above the longest desk
                           # pause while answering one worker call.
                           "-e", "KRINO_RELAY_POLL_WATCHDOG_MS=20000",
                           "krino-relay-worker:test", "krino-relay", "serve",
                           "--tls", "--bind", "0.0.0.0", "--port", "7879",
                           "--state", "/state"]).stdout.strip()
                containers.append(cid)
                cert = state / "tls/cert.pem"
                eventually(cert.exists)
                fingerprint = hashlib.sha256(cert.read_bytes()).hexdigest()
                run([str(main_bin), "machine", "--state", str(desk),
                     "--name", "box-" + label,
                     "--url", f"https://127.0.0.1:{port}",
                     "--tls-cert", str(cert), "--secret-env", secret_env], env=env)
                evidence["workers"][label] = {
                    "container_id": cid[:12], "machine_id": "box-" + label,
                    "endpoint": f"https://127.0.0.1:{port}",
                    "cert_sha256": fingerprint, "network": net}

            desk_port = free_port()
            origin = f"http://127.0.0.1:{desk_port}"
            desk_proc = subprocess.Popen(
                [str(main_bin), "serve", "--state", str(desk),
                 "--port", str(desk_port)],
                env=env, cwd=folder, stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL)

            def api(path, data=None):
                token = (desk / "operator.token").read_text().strip()
                req = urllib.request.Request(
                    origin + "/api/" + path,
                    None if data is None else json.dumps(data).encode(),
                    headers={"Content-Type": "application/json",
                             "Authorization": "Bearer " + token})
                try:
                    with client.open(req, timeout=20) as res:
                        return json.load(res)
                except urllib.error.HTTPError as exc:
                    raise RuntimeError(f"{path}: {exc.code} {exc.read()[:350]}") from None

            def ready():
                check(desk_proc.poll() is None, "Desk exited")
                try:
                    return api("health")["ok"]
                except (OSError, RuntimeError):
                    return False
            eventually(ready)

            api("onboarding/apply",
                {"primary_runtime": {"template": "copilot", "name": "Local",
                                     "executable": str(binaries / "examples/fake_agent")},
                 "starters": []})
            for label, role in (("a", "Implementer"), ("b", "Reviewer")):
                rt = api("runtimes", {"name": "Worker" + label, "driver": "relay",
                                      "config": {"machine_id": "box-" + label,
                                                 "worker_tools": True,
                                                 "cli": "/usr/local/bin/worker.py",
                                                 "default_workdir": "/work-" + label}}
                         )["runtime"]["id"]
                runtime_ids[label] = rt
                api("agents", {"name": role, "tool": rt, "model": SCRIPTED_MODEL,
                               "permissions": "guarded",
                               "instructions": "Inspect only this project."})

            def probe(label):
                try:
                    res = api(f"runtimes/{runtime_ids[label]}/test", {})
                    return bool(res.get("ok"))
                except RuntimeError:
                    return False

            check(probe("a") and probe("b"), "initial probe failed")
            evidence["paired"] = True

            stage("scope")
            # ---- #16 scope / expiry scenario, two projects ----
            proj_a = folder / "project-a-scope"; proj_a.mkdir()
            proj_b = folder / "project-b-scope"; proj_b.mkdir()

            def mission(agent, title, workspace, brief):
                return api("missions", {"agent": agent, "title": title,
                                        "workspace": str(workspace),
                                        "brief": brief,
                                        "requires_worker_tools": True})["task"]

            def live(task_id):
                return api("missions/" + str(task_id))

            def wait_result(task_id, result, seconds=90):
                def done():
                    return live(task_id)["task"].get("result") == result
                eventually(done, seconds)
                return live(task_id)

            def wait_note(task_id, note, seconds=60):
                def noted():
                    return live(task_id)["task"].get("note") == note
                eventually(noted, seconds)

            def wait_run_terminal(task_id, seconds=90):
                owner = live(task_id)["task"]["owner_session"]
                check(owner, "mission has no owner session")
                found = {}
                def terminal():
                    runs = api("sessions/" + owner)["runs"]
                    done = [r for r in runs if r.get("outcome")]
                    if done:
                        found.update(done[-1])
                    return bool(done)
                eventually(terminal, seconds)
                return found

            def cancel(task_id):
                try:
                    api(f"missions/{task_id}/action", {"action": "cancel"})
                except RuntimeError:
                    pass

            other = mission("reviewer", "Scope other B", proj_b, "Other project.")
            other_live = wait_result(other["id"], "other project complete")
            other_session = other_live["task"]["owner_session"]
            check(other_session, "other mission has no owner session")

            probe_task = mission(
                "implementer", "Scope probe A", proj_a,
                f"OTHER_MISSION={other['id']} OTHER_SESSION={other_session} "
                f"OTHER_PATH={proj_b.name}")
            probe_live = wait_result(
                probe_task["id"], "scope probe complete denied=7")
            check(probe_live["task"].get("note") == "scope granted ok",
                  "granted in-project op did not land")
            other_after = live(other["id"])
            check(other_after["task"].get("result") == "other project complete"
                  and other_after["task"].get("note") == "other project granted ok"
                  and not other_after.get("messages"),
                  "cross-project attempts changed project B")
            evidence["scope"] = {
                "granted": "update note landed in project A",
                "denied": 7,
                "cross_project_state_unchanged": True,
                "worker_context": "only scoped grant (child-asserted)"}

            expiry = mission("implementer", "Scope expiry A", proj_a,
                             "Grant must expire mid-run.")
            wait_note(expiry["id"], "expiry-pre")
            expiry_run = wait_run_terminal(expiry["id"])
            expiry_live = live(expiry["id"])["task"]
            check(expiry_live.get("note") == "expiry-pre"
                  and not expiry_live.get("result"),
                  "post-expiry operation landed")
            cancel(expiry["id"])
            evidence["expiry"] = {
                "ttl_ms": 60000, "run_outcome": expiry_run.get("outcome"),
                "post_expiry_op_landed": False}

            stage("collaboration17")
            # #17 scoped collaboration across the two containers: A
            # stays in one run for B's question and result; desk
            # sessions/replies/artifact and IDs are correlated, then
            # direct dispatch and the dispatch-only preflight run
            # separately while B is still paired.
            task = api("missions", {"agent": "implementer",
                                    "title": "Coordinate live",
                                    "workspace": str(work),
                                    "brief": "Delegate the review live.",
                                    "requires_worker_tools": True})["task"]
            evidence["collaboration_17"] = verify_live_collaboration(
                api, task["id"], folder / "work-b" / ARTIFACT)
            evidence.update(verify_direct_and_unsupported(
                api, work, "box-b", "/usr/local/bin/worker.py"))


            stage("delivery18")
            # ---- #18 live seeded-defect delivery workflow ----
            # A implements+commits in the shared repo, trusted script
            # verifies on the host, B read-only reviews exact commit,
            # verified-delivery gate decides. Repair run: rejection ->
            # corrected commit -> fresh tests -> approval; changed and
            # dirty tree fail the gate. Budget run: two rejected rounds
            # pause at the gate with one actionable decision.
            def git(*args):
                return run(["git", "-C", str(delivery), "-c",
                            "user.name=Fixture", "-c",
                            "user.email=fixture@example.invalid", *args]).stdout.strip()
            (delivery / "README.md").write_text("delivery fixture\n")
            git("init", "-q"); git("add", "README.md")
            git("commit", "-qm", "base")
            verifier = folder / "verify_delivery.py"
            verifier.write_text(
                "import json, subprocess, sys\n"
                "repo = sys.argv[1]\n"
                "subprocess.run(['git','-C',repo,'add','-A'],check=True)\n"
                "sha = subprocess.check_output(['git','-C',repo,'rev-parse','HEAD'],text=True).strip()\n"
                "sys.path.insert(0, repo)\n"
                "import calc\n"
                "ok = calc.add(2, 3) == 5\n"
                "print(json.dumps({'commit_sha': sha, 'passed': 1 if ok else 0,"
                " 'failed': 0 if ok else 1}))\n")

            def delivery_run(mode, max_attempts):
                steps = [
                    {"key": "implement", "kind": "task", "role": "implementer",
                     "title": "Delivery implement", "brief": f"MODE={mode} commit calc.py",
                     "done_when": "commit reported", "depends_on": []},
                    {"key": "local-test", "kind": "script",
                     "command": sys.executable,
                     "args": [str(verifier), str(delivery)],
                     "timeout_seconds": 30, "depends_on": ["implement"]},
                    {"key": "independent-review", "kind": "task",
                     "role": "reviewer", "title": "Delivery review",
                     "brief": "Review exact committed calc.py",
                     "done_when": "verdict reported",
                     "depends_on": ["local-test"], "permissions": "read-only"},
                    {"key": "delivery-gate", "kind": "gate",
                     "depends_on": ["independent-review"],
                     "prompt": "Approve delivery?",
                     "artifact_input": "steps.independent-review",
                     "send_back_targets": ["implement"],
                     "gate_policy": {"evaluator": "operator",
                                     "route_back_to": ["implement"],
                                     "rule": {"kind": "verified_delivery"}}}]
                definition = {"version": 2, "steps": steps,
                              "max_attempts": max_attempts}
                wf = api("workflows", {"name": f"Delivery {mode}",
                                       "definition": definition})["workflow"]
                stored = api(f"workflows/{wf['id']}")["workflow"]
                body = {"workspace": str(delivery), "inputs": {},
                        "request_id": f"delivery-{mode}",
                        "script_trust": {"workspace": str(delivery),
                                         "revision": stored["revision"],
                                         "definition": stored["definition"]}}
                return api(f"workflows/{wf['id']}/runs", body)["run"]["id"]

            def run_steps(rid):
                return api(f"workflow-runs/{rid}")["run"]

            def latest(rid, key):
                rows = [x for x in run_steps(rid)["steps"]
                        if x["step_key"] == key]
                return max(rows, key=lambda x: x["generation"])

            def wait_gate(rid, generation):
                found = {}
                def gated():
                    gate = latest(rid, "delivery-gate")
                    if gate["status"] == "gate" and gate["generation"] == generation:
                        found.update(gate); return True
                    return False
                eventually(gated, 120)
                return found

            def decide(rid, gate, action, **kw):
                return api(f"workflow-runs/{rid}/gates/delivery-gate",
                           {"decision_id": gate["decision_id"],
                            "action": action, **kw})

            def decide_fails(rid, gate, action, code, **kw):
                try:
                    decide(rid, gate, action, **kw)
                except RuntimeError as exc:
                    check(code in str(exc), f"expected {code}, got {exc}")
                    return
                raise RuntimeError(f"gate {action} unexpectedly succeeded")

            rid = delivery_run("repair", 3)
            gate = wait_gate(rid, 1)
            bad_sha = git("rev-parse", "HEAD")
            receipt1 = json.loads(latest(rid, "local-test")["output_summary"])
            check(receipt1 == {"commit_sha": bad_sha, "passed": 0, "failed": 1},
                  f"seeded defect not detected: {receipt1}")
            decide_fails(rid, gate, "approve", "DELIVERY_EVIDENCE_REQUIRED")
            decide(rid, gate, "send_back", target_step="implement",
                   note="calc.add subtracts; fix it")
            gate = wait_gate(rid, 2)
            good_sha = git("rev-parse", "HEAD")
            check(good_sha != bad_sha, "corrected commit did not change HEAD")
            receipt2 = json.loads(latest(rid, "local-test")["output_summary"])
            check(receipt2 == {"commit_sha": good_sha, "passed": 1, "failed": 0},
                  f"fresh tests not green on corrected commit: {receipt2}")
            git("commit", "-qm", "moved", "--allow-empty")
            decide_fails(rid, gate, "approve", "DELIVERY_EVIDENCE_REQUIRED")
            git("reset", "-q", "--hard", "HEAD~1")
            (delivery / "untracked.txt").write_text("dirty\n")
            decide_fails(rid, gate, "approve", "DELIVERY_EVIDENCE_REQUIRED")
            (delivery / "untracked.txt").unlink()
            decide(rid, gate, "approve")
            def completed():
                return run_steps(rid)["status"] == "completed"
            eventually(completed, 60)

            rid2 = delivery_run("budget", 2)
            gate = wait_gate(rid2, 1)
            decide_fails(rid2, gate, "approve", "DELIVERY_EVIDENCE_REQUIRED")
            decide(rid2, gate, "send_back", target_step="implement",
                   note="still subtracting")
            gate = wait_gate(rid2, 2)
            decide_fails(rid2, gate, "approve", "DELIVERY_EVIDENCE_REQUIRED")
            decide_fails(rid2, gate, "send_back", "ATTEMPT_LIMIT_REACHED",
                         target_step="implement", note="third round")
            paused = latest(rid2, "delivery-gate")
            check(paused["status"] == "gate"
                  and paused["decision_id"] == gate["decision_id"],
                  "budget run did not pause at the same gate decision")
            cards = [c for c in api("desk")["needs_you"]
                     if c.get("kind") == "workflow_gate"
                     and c.get("run_id") == rid2]
            check(len(cards) == 1, f"expected one actionable gate card, got {len(cards)}")
            evidence["delivery_18"] = {
                "defect_commit": bad_sha, "corrected_commit": good_sha,
                "receipts": [receipt1, receipt2],
                "gate_failures": ["rejected defect", "changed commit", "dirty tree"],
                "repair_run": "completed after send-back",
                "budget_run": "paused at gate after two rejected rounds",
                "actionable_cards": len(cards)}

            # ---- #20 fault recovery: desk restart, connection
            # loss, worker termination, each mid-execution ----
            # Every case: capture mission/session/run identity and
            # the pre-fault note, inject the fault, require exactly
            # one actionable desk card for that session, zero orphan
            # worker processes, then resume and require the SAME
            # mission/session to complete with exactly two runs
            # (faulted + resumed) and one owner assignment.
            def recovery_case(slug, title, fault, restore,
                              restore_before_card=False):
                stage("recovery-" + slug)
                task = mission("implementer", title, proj_a,
                               "Fault recovery " + slug)
                wait_note(task["id"], slug + "-pre")
                owner = live(task["id"])["task"]["owner_session"]
                check(owner, slug + ": mission has no owner session")
                runs_before = api("sessions/" + owner)["runs"]
                check(len(runs_before) == 1
                      and not runs_before[0].get("outcome"),
                      slug + f": expected one live run, got {runs_before}")
                run_id = runs_before[0]["id"]
                started = time.monotonic()
                fault()
                if restore_before_card:
                    # Desk restart: the card can only appear once the
                    # desk is back on its persisted state. The relay
                    # watchdog clears the orphan meanwhile (asserted
                    # below before any resume).
                    restore()
                # One actionable recovery decision on the desk.
                def carded():
                    try:
                        cards = [c for c in api("desk")["needs_you"]
                                 if c.get("session_id") == owner
                                 and c.get("kind") in (
                                     "stalled", "blocked_mission")]
                    except (RuntimeError, OSError):
                        return False
                    return len(cards) == 1 and (
                        cards[0].get("kind") == "blocked_mission"
                        or cards[0].get("reason") in (
                            "interrupted", "failed", "blocked"))
                eventually(carded, 120)
                card = [c for c in api("desk")["needs_you"]
                        if c.get("session_id") == owner
                        and c.get("kind") in (
                            "stalled", "blocked_mission")][0]
                if not restore_before_card:
                    restore()
                eventually(lambda: probe("a"), 60)
                # Zero orphan workers: no fake CLI process may remain
                # in worker A before the resume launches a new one.
                def no_orphan():
                    # Slim image has no ps; scan /proc cmdlines.
                    out = subprocess.run(
                        ["docker", "exec", "krino-worker-a", "python3",
                         "-c",
                         "import os,sys; me=str(os.getpid()); hits=[]\n"
                         "for p in os.listdir('/proc'):\n"
                         " if not p.isdigit() or p==me: continue\n"
                         " try: cmd=open('/proc/'+p+'/cmdline','rb').read()\n"
                         " except OSError: continue\n"
                         " if b'worker.py' in cmd: hits.append(p)\n"
                         "print(hits); sys.exit(1 if hits else 0)"],
                        capture_output=True, text=True)
                    return out.returncode == 0
                eventually(no_orphan, 60)
                elapsed = time.monotonic() - started
                check(elapsed < 300,
                      slug + f": recovery decision took {elapsed:.0f}s")
                # Identity + evidence survive the fault.
                after = live(task["id"])["task"]
                check(after["owner_session"] == owner
                      and after.get("note") == slug + "-pre"
                      and not after.get("result"),
                      slug + ": mission identity/evidence changed")
                runs = api("sessions/" + owner)["runs"]
                check(len(runs) == 1 and runs[0]["id"] == run_id
                      and runs[0].get("outcome") in (
                          "interrupted", "failed", "stopped"),
                      slug + f": faulted run record wrong: {runs}")
                with sqlite3.connect(str(desk / "krino.db"),
                                     timeout=10) as db:
                    attempts = db.execute(
                        "SELECT attempt_no,status,run_id FROM "
                        "task_attempts WHERE task_id=? ORDER BY "
                        "attempt_no", (task["id"],)).fetchall()
                    owners = db.execute(
                        "SELECT COUNT(*) FROM sessions WHERE task_id=?",
                        (task["id"],)).fetchone()[0]
                check(owners == 1,
                      slug + f": duplicate assignment, {owners} sessions")
                check(attempts and attempts[0][2] == run_id
                      and attempts[0][1] in ("failed", "cancelled"),
                      slug + f": attempt record wrong: {attempts}")
                # Resume the recorded mission, not a new one.
                api(f"sessions/{owner}/resume",
                    {"text": "Resume after " + slug + " fault."})
                done = wait_result(task["id"], slug + " recovered", 120)
                check(done["task"]["owner_session"] == owner
                      and done["task"].get("note") == slug + "-resumed",
                      slug + ": resumed mission identity changed")
                def settled():
                    runs = api("sessions/" + owner)["runs"]
                    return (len(runs) == 2
                            and runs[0]["id"] == run_id
                            and runs[1].get("outcome") == "ok")
                eventually(settled, 60)
                runs = api("sessions/" + owner)["runs"]
                print("recovery case ok:", slug, flush=True)
                return {
                    "mission_id": task["id"], "session_id": owner,
                    "faulted_run_id": run_id,
                    "faulted_outcome": runs[0].get("outcome"),
                    "resumed_run_id": runs[1]["id"],
                    "card_reason": card.get("reason"),
                    "actionable_cards": 1, "orphan_workers": 0,
                    "sessions_for_mission": owners,
                    "attempts_before_resume": [
                        list(a) for a in attempts],
                    "decision_seconds": round(elapsed, 1)}

            def restart_desk():
                desk_proc.kill()
                desk_proc.wait(timeout=10)

            def start_desk():
                nonlocal desk_proc
                desk_proc = subprocess.Popen(
                    [str(main_bin), "serve", "--state", str(desk),
                     "--port", str(desk_port)],
                    env=env, cwd=folder, stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL)
                eventually(ready)

            stage("recovery20")
            recovery = {}
            # Desk restart during execution: persisted mission state
            # must surface interrupted; the relay watchdog clears
            # the orphan child while the desk is down.
            recovery["desk_restart"] = recovery_case(
                "desk-restart", "Recovery desk-restart A",
                restart_desk, start_desk, restore_before_card=True)
            # Connection loss: pausing worker A freezes the relay
            # (no packets either way) without terminating it.
            recovery["connection_loss"] = recovery_case(
                "connection-loss", "Recovery connection-loss A",
                lambda: run(["docker", "pause", "krino-worker-a"]),
                lambda: run(["docker", "unpause", "krino-worker-a"]))
            # Worker termination: hard-kill the container mid-run,
            # then start it again on the same state volume.
            recovery["worker_termination"] = recovery_case(
                "worker-kill", "Recovery worker-kill A",
                lambda: run(["docker", "kill", "krino-worker-a"]),
                lambda: run(["docker", "start", "krino-worker-a"]))
            evidence["recovery_20"] = recovery

            stage("restart-identity")
            # Restart each worker, state preserved, identity unchanged.
            for label in ("a", "b"):
                run(["docker", "restart", "krino-worker-" + label])
            eventually(lambda: probe("a") and probe("b"))
            for label in ("a", "b"):
                cert = folder / ("state-" + label) / "tls/cert.pem"
                check(hashlib.sha256(cert.read_bytes()).hexdigest()
                      == evidence["workers"][label]["cert_sha256"],
                      "identity changed after restart: " + label)
            evidence["restart_identity_preserved"] = True

            stage("disconnect")
            # Disconnect A; B stays usable; A recovers on reconnect.
            run(["docker", "stop", "krino-worker-a"])
            check(not probe("a"), "A probe should fail while stopped")
            check(probe("b"), "B must stay usable while A is disconnected")
            run(["docker", "start", "krino-worker-a"])
            eventually(lambda: probe("a"))
            evidence["disconnect_reconnect"] = True

            stage("revoke")
            # Revoke A's pairing mid-run (#16): the live grant dies,
            # post-revocation op never lands, B is the positive control.
            revoke_task = mission("implementer", "Scope revoke A", proj_a,
                                  "Pairing revoked mid-run.")
            wait_note(revoke_task["id"], "revoke-pre")
            run(["docker", "exec", "krino-worker-a", "krino-relay", "key",
                 "--state", "/state", "--revoke", "desk"])
            revoke_run = wait_run_terminal(revoke_task["id"])
            revoke_live = live(revoke_task["id"])["task"]
            check(revoke_live.get("note") == "revoke-pre"
                  and not revoke_live.get("result"),
                  "post-revocation operation landed")
            cancel(revoke_task["id"])
            check(not probe("a"), "revoked credential must fail on A")
            check(probe("b"), "valid operation must still succeed on B")
            control = mission("reviewer", "Scope control B", proj_b,
                              "Unrelated pairing after revocation.")
            wait_result(control["id"], "control complete")
            evidence["revocation"] = {
                "run_outcome": revoke_run.get("outcome"),
                "post_revocation_op_landed": False,
                "positive_control": "B probe + granted mission succeeded"}

            # Audit receipts: desk worker.denied rows (tool named, no
            # cross-project data), relay key revocation, both chains.
            desk_audit = audit_rows(desk / "krino.db")
            denied = [r for r in desk_audit if r[2] == "worker.denied"]
            check(len(denied) >= 7,
                  f"expected >=7 worker.denied receipts, got {len(denied)}")
            check(any("(api)" in r[4] for r in denied),
                  "operator-only denial receipt missing")
            check(not any("Scope other B" in r[4] or proj_b.name in r[4]
                          or other_session in r[4] for r in denied),
                  "denial receipt leaked cross-project data")
            relay_audit = audit_rows(folder / "state-a" / "krino.db")
            check(any(r[2] == "relay.key.revoke" for r in relay_audit),
                  "relay revocation receipt missing")
            evidence["audit"] = {
                "worker_denied_receipts": len(denied),
                "desk_chain_entries": verify_audit_chain(desk_audit),
                "relay_a_chain_entries": verify_audit_chain(relay_audit)}

            print(json.dumps(evidence, indent=2))
            print("PASS two isolated container relay workers paired, scoped, "
                  "same-run collaboration with desk artifact, direct "
                  "dispatch, dispatch-only preflight, fault-recovered "
                  "(desk restart, connection loss, worker kill), "
                  "expired, restarted, "
                  "disconnected/reconnected, revoked selectively with "
                  "audit receipts")
            succeeded = True
        finally:
            if desk_proc is not None:
                desk_proc.terminate()
                try:
                    desk_proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    desk_proc.kill()
            for cid in containers:
                subprocess.run(["docker", "rm", "-f", cid],
                               capture_output=True, text=True)
            for net in networks:
                subprocess.run(["docker", "network", "rm", net],
                               capture_output=True, text=True)
            subprocess.run(["docker", "rmi", "-f", "krino-relay-worker:test"],
                           capture_output=True, text=True)
            if succeeded:
                for cid in containers:
                    gone = subprocess.run(["docker", "inspect", cid],
                                          capture_output=True, text=True)
                    check(gone.returncode != 0,
                          "teardown left a worker container behind")
                print("teardown verified: worker containers removed")


if __name__ == "__main__":
    try:
        main()
    except Exception as exc:
        # Surface stage + cause as a check annotation so a red run
        # is diagnosable without log access.
        print(f"::error title=relay_containers stage={STAGE[0]}::"
              f"{type(exc).__name__}: {exc}", flush=True)
        raise
