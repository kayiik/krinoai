#!/usr/bin/env python3
"""Krino #29: frozen-candidate container persistence proof (native runner).

Assumes the caller (the container-candidate workflow) has already:
  * downloaded the #25 frozen OCI tar for this arch and loaded it as
    krino:candidate (tar hash + OCI digest asserted by the workflow),
  * built a derived test image krino:candidate-test that adds ONLY the
    offline fake_agent example binary (the candidate krino binary and all
    other layers are the frozen image's, unchanged).

Proof, per arch (every check below is required; any failure exits nonzero
and PASS is never printed):
  1. start the derived image with a named volume on /data and a throwaway
     access code; wait for /api/health (health alone is NOT the proof),
  2. apply onboarding through the public API with the fake agent as the
     runtime, create one controlled mission and start it; the fake agent
     completes it deterministically,
  3. require the mission's result to be EXACTLY the expected fake-agent
     result string `fake: done <title>` (nonempty, from the persisted
     task/report record) BEFORE recreation,
  4. remove the container, start a NEW container on the SAME volume; read
     the mission back and require id/title/status equal AND the result
     exactly the same expected string,
  5. negative control on a FRESH empty volume: an authenticated positive
     control (GET /api/desk with the access code) must return 200 first —
     proving auth and server health on that very container — and only then
     the mission read must return the specific missing-mission response
     (404). 401/500/any other status FAILS the test,
  6. teardown: both Docker inventory commands (ps, volume ls) must exit 0
     AND list nothing for the disposable project. A failed listing command
     can never prove cleanup.

The access code is a throwaway CI-only value and is never printed.
Offline negative tests for these guards live in
tests/container_candidate_negative.py.
"""
import argparse, json, subprocess, sys, time, urllib.request, urllib.error

OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))

def run(*args, check=True):
    p = subprocess.run(args, capture_output=True, text=True)
    if check and p.returncode != 0:
        raise SystemExit(f"command failed: {' '.join(args)}\n{p.stdout}\n{p.stderr}")
    return p

def api(base, token, method, path, body=None):
    req = urllib.request.Request(base + path, method=method,
        data=None if body is None else json.dumps(body).encode(),
        headers={"Authorization": f"Bearer {token}", "Content-Type": "application/json"})
    try:
        with OPENER.open(req, timeout=20) as r:
            return r.status, json.loads(r.read() or b"null")
    except urllib.error.HTTPError as e:
        raw = e.read()
        try: payload = json.loads(raw or b"null")
        except ValueError: payload = raw.decode("utf-8", "replace")
        return e.code, payload

def wait_health(base, token, timeout=90):
    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            status, payload = api(base, token, "GET", "/api/health")
            if status == 200 and payload and payload.get("ok"):
                return payload
        except Exception:
            pass
        time.sleep(2)
    raise SystemExit("health endpoint never came up")

# --- guards (unit-tested offline by container_candidate_negative.py) --------

def extract_result(detail):
    """The mission's persisted result string, wherever the API stores it:
    the task record first, then a top-level report, then message texts.
    Returns (value, source_field) or (None, None)."""
    if not isinstance(detail, dict):
        return None, None
    task = detail.get("task") or {}
    for field in ("result", "outcome"):
        value = task.get(field)
        if isinstance(value, str) and value.strip():
            return value, f"task.{field}"
    report = detail.get("report") or {}
    if isinstance(report, dict):
        for field in ("result", "outcome", "text"):
            value = report.get(field)
            if isinstance(value, str) and value.strip():
                return value, f"report.{field}"
    for message in detail.get("messages") or []:
        if isinstance(message, dict):
            for field in ("text", "body", "result"):
                value = message.get(field)
                if isinstance(value, str) and value.strip():
                    return value, f"messages.{field}"
    return None, None

def require_expected_result(detail, expected, when):
    value, source = extract_result(detail)
    if value != expected:
        raise AssertionError(
            f"{when}: mission result must be exactly {expected!r}; "
            f"got {value!r} (source: {source})")
    return value, source

def check_fresh_volume(control_status, mission_status):
    """Fresh-volume negative control. The authenticated positive control
    must succeed (200) on the fresh container, and the mission read must
    be the specific missing-mission response (404). Anything else —
    including 401 (auth) or 500 (server error) — is a failure, not proof
    of absence."""
    if control_status != 200:
        raise AssertionError(
            f"fresh-volume positive control GET /api/desk -> {control_status}, expected 200; "
            "cannot trust the mission read on this container")
    if mission_status != 404:
        raise AssertionError(
            f"fresh-volume mission read -> {mission_status}, expected the specific "
            "missing-mission response 404")

def check_cleanup(ps_rc, ps_out, vol_rc, vol_out):
    """Cleanup proof requires BOTH inventory commands to have succeeded
    (exit 0) and to list nothing. Empty stdout from a failed command
    proves nothing."""
    if ps_rc != 0:
        raise AssertionError(f"docker ps inventory failed (exit {ps_rc}); cleanup unproven")
    if vol_rc != 0:
        raise AssertionError(f"docker volume inventory failed (exit {vol_rc}); cleanup unproven")
    if ps_out.strip():
        raise AssertionError(f"containers left behind: {ps_out.strip()}")
    if vol_out.strip():
        raise AssertionError(f"volumes left behind: {vol_out.strip()}")

# --- main proof --------------------------------------------------------------

def start_container(image, name, volume, port, code):
    run("docker", "rm", "-f", name, check=False)
    run("docker", "run", "-d", "--name", name, "-p", f"127.0.0.1:{port}:7878",
        "-v", f"{volume}:/data", "-e", f"KRINO_ACCESS_CODE={code}",
        image, "serve", "--bind", "0.0.0.0", "--state", "/data", "--port", "7878",
        "--copilot", "/usr/local/bin/fake_agent", "--agency", "/usr/local/bin/fake_agent")
    run("docker", "exec", name, "mkdir", "-p", "/data/workspace")

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--arch", required=True)
    ap.add_argument("--image", default="krino:candidate-test")
    ap.add_argument("--port", type=int, default=17878)
    ap.add_argument("--access-code", default="ci-candidate-only-not-a-secret")
    args = ap.parse_args()
    base = f"http://127.0.0.1:{args.port}"
    code = args.access_code
    proj = f"krino29-{args.arch}"
    vol, vol_fresh = f"{proj}-data", f"{proj}-fresh"
    name = f"{proj}-desk"
    evidence = {"arch": args.arch, "project": proj}
    try:
        run("docker", "volume", "create", vol)
        start_container(args.image, name, vol, args.port, code)
        evidence["health"] = wait_health(base, code)
        # Onboarding: fake agent stands in for both CLIs (offline, $0).
        status, settings = api(base, code, "GET", "/api/settings")
        if settings and settings.get("onboarding_state") == "pending":
            s, _ = api(base, code, "POST", "/api/runtimes",
                       {"name": "Agency", "driver": "agency",
                        "config": {"executable": "/usr/local/bin/fake_agent"}})
            assert s < 300, f"runtime create -> {s}"
            s, applied = api(base, code, "POST", "/api/onboarding/apply", {
                "primary_runtime": {"template": "copilot", "name": "Copilot",
                                    "executable": "/usr/local/bin/fake_agent"},
                "starters": [{"template": "coder", "runtime": "agency", "addons": ["engineering"]},
                             {"template": "writer"}, {"template": "analyst"}]})
            assert s < 300, f"onboarding apply -> {s}: {applied}"
        title = f"Candidate persistence mission {args.arch}"
        expected_result = f"fake: done {title}"
        s, created = api(base, code, "POST", "/api/missions",
                         {"agent": "writer", "workspace": "/data/workspace",
                          "title": title, "brief": "Deterministic container candidate check.",
                          "permissions": "guarded"})
        assert s < 300, f"mission create -> {s}: {created}"
        mid = created["task"]["id"]
        s, _ = api(base, code, "POST", f"/api/missions/{mid}/action", {"action": "start"})
        assert s < 300, f"mission start -> {s}"
        deadline = time.time() + 180
        done = None
        while time.time() < deadline:
            s, desk = api(base, code, "GET", "/api/desk")
            for t in (desk or {}).get("tasks", []):
                if str(t.get("id")) == str(mid) and t.get("status") == "done":
                    done = t
            if done: break
            time.sleep(3)
        if not done:
            s, detail = api(base, code, "GET", f"/api/missions/{mid}")
            print(f"DIAG mission detail -> {s}: {json.dumps(detail)[:2000]}")
            logs = run("docker", "logs", name, check=False)
            print("DIAG container logs (tail):\n" + "\n".join((logs.stdout + logs.stderr).splitlines()[-60:]))
        assert done, f"mission {mid} did not reach done"
        s, detail = api(base, code, "GET", f"/api/missions/{mid}")
        assert s == 200, f"mission read -> {s}"
        before = detail["task"]
        result_before, source = require_expected_result(detail, expected_result, "before recreation")
        evidence["mission_before"] = {k: before.get(k) for k in ("id", "code", "title", "status")}
        evidence["mission_result_before"] = result_before
        evidence["mission_result_source"] = source
        assert before.get("status") == "done", f"mission not done: {before.get('status')}"
        # Recreation on the same volume.
        run("docker", "rm", "-f", name)
        start_container(args.image, name, vol, args.port, code)
        wait_health(base, code)
        s, detail2 = api(base, code, "GET", f"/api/missions/{mid}")
        assert s == 200, f"mission read after recreation -> {s}: {detail2}"
        after = detail2["task"]
        result_after, _ = require_expected_result(detail2, expected_result, "after recreation")
        evidence["mission_after"] = {k: after.get(k) for k in ("id", "code", "title", "status")}
        evidence["mission_result_after"] = result_after
        assert str(after.get("id")) == str(mid) and after.get("title") == title \
            and after.get("status") == "done", f"persisted mission mismatch: {after}"
        # Negative control: fresh volume, with authenticated positive control.
        run("docker", "rm", "-f", name)
        run("docker", "volume", "create", vol_fresh)
        start_container(args.image, name, vol_fresh, args.port, code)
        wait_health(base, code)
        control_status, _ = api(base, code, "GET", "/api/desk")
        s, _ = api(base, code, "GET", f"/api/missions/{mid}")
        evidence["fresh_volume_control_status"] = control_status
        evidence["fresh_volume_mission_status"] = s
        check_fresh_volume(control_status, s)
    finally:
        run("docker", "rm", "-f", name, check=False)
        run("docker", "volume", "rm", vol, check=False)
        run("docker", "volume", "rm", vol_fresh, check=False)
    # Cleanup proof: both inventory commands must succeed AND be empty.
    ps = run("docker", "ps", "-a", "--filter", f"name={proj}", "--format", "{{.Names}}", check=False)
    vols = run("docker", "volume", "ls", "--filter", f"name={proj}", "--format", "{{.Name}}", check=False)
    check_cleanup(ps.returncode, ps.stdout, vols.returncode, vols.stdout)
    evidence["teardown_leftovers"] = {"containers": "", "volumes": "",
                                      "ps_exit": ps.returncode, "volume_exit": vols.returncode}
    evidence["result"] = "PASS"
    print(json.dumps(evidence, indent=2))

if __name__ == "__main__":
    main()
