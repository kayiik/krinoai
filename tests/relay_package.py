"""Offline install and TLS pairing checks for the real Linux worker binary."""
import hashlib
import json
import os
from pathlib import Path
import socket
import ssl
import subprocess
import sys
import tarfile
import tempfile
import time
import urllib.error
import urllib.request

ROOT = Path(__file__).resolve().parents[1]


def check(ok, message):
    if not ok:
        raise RuntimeError(message)


def install(binary, folder):
    archive = folder / "krino-linux-x86_64.tar.gz"
    with tarfile.open(archive, "w:gz", compresslevel=1) as output:
        output.add(binary, "krino-relay")
        output.add(ROOT / "deploy/krino-relay.service", "krino-relay.service")
    env = dict(os.environ, HOME=str(folder), KRINO_COMPONENT="krino-relay",
               KRINO_ARCHIVE=str(archive), KRINO_INSTALL_DIR=str(folder / ".local/bin"))
    cmd = ["sh", str(ROOT / "scripts/install.sh")]
    sums = Path(str(archive) + ".sha256")
    check(subprocess.run(cmd, env=env, capture_output=True).returncode != 0, "accepted missing digest")
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    sums.write_text(f"{digest}  {archive.name}\n")
    subprocess.run(cmd, env=env, check=True)
    installed = folder / ".local/bin/krino-relay"
    archive.write_bytes(b"corrupt")
    failed = subprocess.run(cmd, env=env, capture_output=True)
    check(failed.returncode != 0 and b"SHA-256 mismatch" in failed.stderr, "corrupt archive was accepted")
    check(installed.read_bytes() == binary.read_bytes(), "rejected upgrade replaced the installed file")
    return installed


def check_tls(binary, home):
    state = home / ".local/share/krino-relay"
    def key(*args):
        return subprocess.check_output([binary, "key", "--state", state, *args],
                                       text=True, env=dict(os.environ, HOME=str(home)))
    def mint(label):
        return next(line for line in key("--label", label).splitlines() if line.startswith("krino_relay_"))
    a, b = mint("a"), mint("b")
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = str(sock.getsockname()[1])
    cert = state / "tls/cert.pem"
    for attempt in range(2):
        process = subprocess.Popen([binary, "serve", "--state", state, "--tls", "--bind",
                                    "127.0.0.1", "--port", port], env=dict(os.environ, HOME=str(home)))
        try:
            for _ in range(150):
                check(process.poll() is None, "relay stopped unexpectedly")
                if cert.exists():
                    try:
                        with socket.create_connection(("127.0.0.1", int(port)), timeout=1):
                            break
                    except OSError:
                        pass
                time.sleep(.05)
            if not attempt:
                pem = cert.read_text()
            check(cert.read_text() == pem, "TLS identity changed across restarts")
            context = ssl.create_default_context(cadata=pem)
            client = urllib.request.build_opener(urllib.request.ProxyHandler({}),
                                                 urllib.request.HTTPSHandler(context=context))
            def probe(secret):
                req = urllib.request.Request(f"https://127.0.0.1:{port}/relay/v1/health",
                                             headers={"Authorization": "Bearer " + secret})
                try:
                    with client.open(req, timeout=5) as res:
                        check(bool(json.load(res)), "missing relay health body")
                        return res.status
                except urllib.error.HTTPError as exc:
                    return exc.code
            check(probe(a) == 200 and probe(b) == 200, "paired credential failed")
            check(probe("invalid") in (401, 403), "invalid key accepted")
            if attempt:
                key("--revoke", "a")
                check(probe(a) in (401, 403) and probe(b) == 200, "revocation was not isolated")
        finally:
            process.terminate()
            process.wait(timeout=5)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        home = Path(tmp)
        check_tls(install(Path(sys.argv[1]).resolve(), home), home)
    print("PASS real relay archive, checksum rejection, TLS restart, pairing and revocation")
