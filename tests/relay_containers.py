"""Two isolated Linux relay worker containers paired to one desk (#13).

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
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request

sys.path.insert(0, str(Path(__file__).parent))
from relay_collaboration import CHILD  # noqa: E402


def check(value, message):
    if not value:
        raise RuntimeError(message)


def run(cmd, **kw):
    return subprocess.run(cmd, check=True, text=True, capture_output=True, **kw)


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
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        try:
            # Worker image: slim Python base + relay binary + fake CLI.
            ctx = folder / "ctx"
            ctx.mkdir()
            (ctx / "krino-relay").write_bytes(relay_bin.read_bytes())
            (ctx / "worker.py").write_text(CHILD)
            (ctx / "Dockerfile").write_text(
                "FROM python:3.12-slim\n"
                "COPY krino-relay /usr/local/bin/krino-relay\n"
                "COPY worker.py /usr/local/bin/worker.py\n"
                "RUN chmod +x /usr/local/bin/krino-relay /usr/local/bin/worker.py\n")
            run(["docker", "build", "-q", "-t", "krino-relay-worker:test", str(ctx)])

            desk = folder / "desk-state"
            work = folder / "project"
            work.mkdir()
            env = dict(HOME=str(folder), PATH=os.environ["PATH"],
                       NO_PROXY="127.0.0.1,localhost")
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
                           "-e", "HOME=/state",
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
                api("agents", {"name": role, "tool": rt, "permissions": "guarded",
                               "instructions": "Inspect only this project."})

            def probe(label):
                try:
                    res = api(f"runtimes/{runtime_ids[label]}/test", {})
                    return bool(res.get("ok"))
                except RuntimeError:
                    return False

            check(probe("a") and probe("b"), "initial probe failed")
            evidence["paired"] = True

            # Scoped collaboration mission across the two containers.
            task = api("missions", {"agent": "implementer", "title": "Coordinate",
                                    "workspace": str(work),
                                    "brief": "Delegate the review.",
                                    "requires_worker_tools": True})["task"]
            path = "missions/" + str(task["id"])

            def finished():
                live = api(path)["task"]
                return live.get("result") == "review incorporated"
            eventually(finished, 90)
            evidence["collaboration"] = "review incorporated"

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

            # Disconnect A; B stays usable; A recovers on reconnect.
            run(["docker", "stop", "krino-worker-a"])
            check(not probe("a"), "A probe should fail while stopped")
            check(probe("b"), "B must stay usable while A is disconnected")
            run(["docker", "start", "krino-worker-a"])
            eventually(lambda: probe("a"))
            evidence["disconnect_reconnect"] = True

            # Revoke only A's desk key; A fails, B still succeeds.
            run(["docker", "exec", "krino-worker-a", "krino-relay", "key",
                 "--state", "/state", "--revoke", "desk"])
            check(not probe("a"), "revoked credential must fail on A")
            check(probe("b"), "valid operation must still succeed on B")
            evidence["revocation"] = "A revoked fails, B succeeds"

            print(json.dumps(evidence, indent=2))
            print("PASS two isolated container relay workers paired, restarted, "
                  "disconnected/reconnected, revoked selectively")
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


if __name__ == "__main__":
    main()
