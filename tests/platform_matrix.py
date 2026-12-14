#!/usr/bin/env python3
"""Offline platform-matrix preparation checks (issue #10).

Deterministic, no network. Verifies that the release CI matrix, installer
asset names, and Docker contract still agree with docs/platform-test-matrix.md,
and drives the real POSIX installer against generated offline fixtures.

Usage:
  python3 tests/platform_matrix.py                  # run all checks
  python3 tests/platform_matrix.py --make-fixtures DIR
  python3 tests/platform_matrix.py --snapshot-manifest DIR
"""

import hashlib
import io
import json
import os
import pathlib
import re
import subprocess
import sys
import tarfile
import tempfile
import zipfile

ROOT = pathlib.Path(__file__).resolve().parents[1]

# target -> (CI runner, rust target, artifact)
EXPECTED_MATRIX = {
    "windows-x64": ("windows-latest", "x86_64-pc-windows-msvc", "krino-windows-x86_64.zip"),
    "macos-arm64": ("macos-15", "aarch64-apple-darwin", "krino-macos-arm64.tar.gz"),
    "macos-x64": ("macos-15-intel", "x86_64-apple-darwin", "krino-macos-x86_64.tar.gz"),
    "linux-x64": ("ubuntu-22.04", "x86_64-unknown-linux-gnu", "krino-linux-x86_64.tar.gz"),
}
SECRET_NAMES = {"operator.token"}
SECRET_SUFFIXES = (".pem", ".key")


def fail(msg):
    raise AssertionError(msg)


def check_release_matrix(text):
    for name, (runner, target, artifact) in EXPECTED_MATRIX.items():
        for needle in (runner, target, artifact):
            if needle not in text:
                fail(f"release.yml missing {needle!r} for {name}")
    if "workflow_dispatch" not in text:
        fail("release.yml lost the build-only workflow_dispatch path")
    if "linux/amd64,linux/arm64" not in text:
        fail("release.yml Docker job no longer builds amd64+arm64")


def check_installer_names(sh_text, ps1_text):
    if "krino-%s-%s.tar.gz" not in sh_text:
        fail("install.sh asset-name construction changed; update the matrix doc")
    for tag in ('os_tag="macos"', 'os_tag="linux"', 'arch_tag="x86_64"', 'arch_tag="arm64"'):
        if tag not in sh_text:
            fail(f"install.sh missing {tag}")
    if "KRINO_ARCHIVE" not in sh_text:
        fail("install.sh lost offline KRINO_ARCHIVE support")
    if "krino-windows-x86_64.zip" not in ps1_text:
        fail("install.ps1 asset name changed; update the matrix doc")
    for needle in ("-Archive", "ChecksumFile", "NoModifyPath"):
        if needle not in ps1_text:
            fail(f"install.ps1 missing {needle} (offline fixture path)")


def check_dockerfile(text):
    for needle in ("cargo build --release --locked --bin krino", 'VOLUME ["/data"]',
                   "EXPOSE 7878", "/api/health"):
        if needle not in text:
            fail(f"Dockerfile missing {needle!r}")


def stub_binary():
    return b"#!/bin/sh\necho 'krino 0.0.0-fixture'\n"


def make_tar(path, members):
    with tarfile.open(path, "w:gz") as tar:
        for name, data, mode in members:
            info = tarfile.TarInfo(name)
            info.size = len(data)
            info.mode = mode
            tar.addfile(info, io.BytesIO(data))


def make_zip(path, members):
    with zipfile.ZipFile(path, "w") as zf:
        for name, data, _mode in members:
            zf.writestr(name, data)


def sha256(path):
    return hashlib.sha256(pathlib.Path(path).read_bytes()).hexdigest()


def make_fixtures(dest):
    """Write the offline installer fixture set; returns {name: path}."""
    dest = pathlib.Path(dest)
    dest.mkdir(parents=True, exist_ok=True)
    good_members = [("krino", stub_binary(), 0o755), ("README.md", b"fixture\n", 0o644)]
    fixtures = {}

    good = dest / "krino-linux-x86_64.tar.gz"
    make_tar(good, good_members)
    (dest / "krino-linux-x86_64.tar.gz.sha256").write_text(
        f"{sha256(good)}  krino-linux-x86_64.tar.gz\n")
    fixtures["good"] = good

    bad_sum = dest / "krino-badsum.tar.gz"
    make_tar(bad_sum, good_members)
    (dest / "krino-badsum.tar.gz.sha256").write_text(
        f"{'0' * 64}  krino-badsum.tar.gz\n")
    fixtures["bad_checksum"] = bad_sum

    no_bin = dest / "krino-nobin.tar.gz"
    make_tar(no_bin, [("README.md", b"fixture\n", 0o644)])
    fixtures["missing_binary"] = no_bin

    corrupt = dest / "krino-corrupt.tar.gz"
    corrupt.write_bytes(good.read_bytes()[:40])
    fixtures["corrupt"] = corrupt

    # Windows-shaped set for the desk/runner check (not run on POSIX).
    win = dest / "krino-windows-x86_64.zip"
    make_zip(win, [("krino.exe", b"MZ-fixture", 0o755), ("README.md", b"fixture\n", 0o644)])
    fixtures["windows_good"] = win
    sums = "".join(f"{sha256(p)}  {p.name}\n" for p in (good, win))
    (dest / "SHA256SUMS.txt").write_text(sums)
    return fixtures


def run_installer(archive, install_dir):
    env = dict(os.environ, KRINO_ARCHIVE=str(archive), KRINO_INSTALL_DIR=str(install_dir))
    return subprocess.run(["sh", str(ROOT / "scripts" / "install.sh")],
                          env=env, capture_output=True, text=True, timeout=60)


def check_installer_fixtures():
    with tempfile.TemporaryDirectory(prefix="krino-matrix-") as tmp:
        tmp = pathlib.Path(tmp)
        fixtures = make_fixtures(tmp / "fixtures")

        dest = tmp / "good-bin"
        r = run_installer(fixtures["good"], dest)
        if r.returncode != 0:
            fail(f"good fixture install failed: {r.stdout}{r.stderr}")
        installed = dest / "krino"
        if not installed.is_file() or not os.access(installed, os.X_OK):
            fail("good fixture did not install an executable krino")
        if "Verified SHA-256" not in r.stdout or "Ready:" not in r.stdout:
            fail(f"good fixture output missing verification/ready lines: {r.stdout!r}")

        for name in ("bad_checksum", "missing_binary", "corrupt"):
            dest = tmp / f"{name}-bin"
            r = run_installer(fixtures[name], dest)
            if r.returncode == 0:
                fail(f"{name} fixture unexpectedly installed: {r.stdout}")
            if (dest / "krino").exists():
                fail(f"{name} fixture left an installed binary behind")

        r = run_installer(tmp / "does-not-exist.tar.gz", tmp / "missing-bin")
        if r.returncode == 0:
            fail("missing archive unexpectedly succeeded")


def snapshot_manifest(state_dir):
    state_dir = pathlib.Path(state_dir)
    entries = []
    for path in sorted(p for p in state_dir.rglob("*") if p.is_file()):
        rel = path.relative_to(state_dir).as_posix()
        if path.name in SECRET_NAMES or path.suffix in SECRET_SUFFIXES or "/tls/" in f"/{rel}":
            fail(f"snapshot contains secret file {rel}; exclude it before snapshotting")
        entries.append({"path": rel, "size": path.stat().st_size, "sha256": sha256(path)})
    return {"files": entries}


def main(argv):
    if argv[:1] == ["--make-fixtures"]:
        fixtures = make_fixtures(argv[1])
        for name, path in sorted(fixtures.items()):
            print(f"{name}: {path} sha256={sha256(path)}")
        return 0
    if argv[:1] == ["--snapshot-manifest"]:
        try:
            print(json.dumps(snapshot_manifest(argv[1]), indent=2))
        except AssertionError as exc:
            print(f"error: {exc}", file=sys.stderr)
            return 1
        return 0

    release = (ROOT / ".github" / "workflows" / "release.yml").read_text()
    check_release_matrix(release)
    # Negative control: the verifier must reject a mutated matrix.
    mutated = release.replace("macos-15-intel", "macos-15")
    try:
        check_release_matrix(mutated)
    except AssertionError:
        pass
    else:
        fail("negative control failed: mutated release matrix was accepted")

    check_installer_names((ROOT / "scripts" / "install.sh").read_text(),
                          (ROOT / "scripts" / "install.ps1").read_text())
    check_dockerfile((ROOT / "Dockerfile").read_text())
    if os.name == "posix":
        check_installer_fixtures()
    else:
        print("skip: POSIX installer fixtures need a POSIX host")
    print("platform_matrix: all checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
