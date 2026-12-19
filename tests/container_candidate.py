#!/usr/bin/env python3
"""Krino #29: frozen-candidate container persistence proof (native runner).

Assumes the caller (the container-candidate workflow) has already:
  * downloaded the #25 frozen OCI tar for this arch and `docker load`ed it
    as krino:candidate (digest asserted by the workflow before this runs),
  * built a derived test image krino:candidate-test that adds ONLY the
    offline fake_agent example binary (the candidate krino binary and all
    other layers are the frozen image's, unchanged).

This script then, per arch:
  1. starts the derived image with a named volume on /data and a throwaway
     access code, waits for /api/health (health alone is NOT the proof),
  2. applies onboarding through the public API with the fake agent as the
     runtime, creates one controlled mission and starts it; the fake agent
     completes it deterministically with `fake: done <title>`,
  3. records the mission id, status and result from the API,
  4. removes the container and starts a NEW container on the SAME volume;
     reads the mission back and asserts id/title/status/result are equal,
  5. negative control: a container on a FRESH empty volume must NOT contain
     the mission (persistence came from the volume, not the image),
  6. tears everything down and asserts no container/volume of the
     disposable project remains.

Prints a JSON evidence record on stdout. Exit non-zero on any failure.
No secrets are printed: the access code is a throwaway CI-only value
passed via --access-code and is redacted from the evidence.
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
        health = wait_health(base, code)
        evidence["health"] = health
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
        s, created = api(base, code, "POST", "/api/missions",
                         {"agent": "writer", "workspace": "/data/workspace",
                          "title": title, "brief": "Deterministic container candidate check.",
                          "permissions": "guarded"})
        assert s < 300, f"mission create -> {s}: {created}"
        task = created["task"]
        mid = task["id"]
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
            exec_out = run("docker", "exec", name, "sh", "-c",
                           "ls -la /data; ls /data/run 2>/dev/null; /usr/local/bin/fake_agent --help 2>&1 | head -3; echo fake-exit=$?",
                           check=False)
            print("DIAG in-container checks:\n" + exec_out.stdout + exec_out.stderr)
        assert done, f"mission {mid} did not reach done"
        s, detail = api(base, code, "GET", f"/api/missions/{mid}")
        assert s == 200, f"mission read -> {s}"
        before = detail["task"]
        evidence["mission_before"] = {k: before.get(k) for k in ("id", "code", "title", "status")}
        evidence["mission_result_before"] = before.get("result") or before.get("outcome") or ""
        messages = detail.get("messages") or []
        evidence["mission_messages_before"] = [m.get("text") or m.get("body") or "" for m in messages][-3:]
        assert before.get("status") == "done", f"mission not done: {before.get('status')}"
        # Recreation on the same volume.
        run("docker", "rm", "-f", name)
        start_container(args.image, name, vol, args.port, code)
        wait_health(base, code)
        s, detail2 = api(base, code, "GET", f"/api/missions/{mid}")
        assert s == 200, f"mission read after recreation -> {s}: {detail2}"
        after = detail2["task"]
        evidence["mission_after"] = {k: after.get(k) for k in ("id", "code", "title", "status")}
        assert str(after.get("id")) == str(mid) and after.get("title") == title \
            and after.get("status") == "done", f"persisted mission mismatch: {after}"
        assert (after.get("result") or after.get("outcome") or "") == evidence["mission_result_before"], \
            "persisted mission result changed across recreation"
        # Negative control: fresh volume must not contain the mission.
        run("docker", "rm", "-f", name)
        run("docker", "volume", "create", vol_fresh)
        start_container(args.image, name, vol_fresh, args.port, code)
        wait_health(base, code)
        s, _ = api(base, code, "GET", f"/api/missions/{mid}")
        evidence["fresh_volume_mission_status"] = s
        assert s >= 400, f"fresh volume unexpectedly contains mission {mid} (HTTP {s})"
        evidence["result"] = "PASS"
    finally:
        run("docker", "rm", "-f", name, check=False)
        run("docker", "volume", "rm", vol, check=False)
        run("docker", "volume", "rm", vol_fresh, check=False)
        leftovers = run("docker", "ps", "-a", "--filter", f"name={proj}", "--format", "{{.Names}}",
                        check=False).stdout.strip()
        vols = run("docker", "volume", "ls", "--filter", f"name={proj}", "--format", "{{.Name}}",
                   check=False).stdout.strip()
        evidence["teardown_leftovers"] = {"containers": leftovers, "volumes": vols}
    print(json.dumps(evidence, indent=2))
    if evidence.get("result") != "PASS":
        sys.exit(1)
    assert not evidence["teardown_leftovers"]["containers"], "containers left behind"
    assert not evidence["teardown_leftovers"]["volumes"], "volumes left behind"

if __name__ == "__main__":
    main()
