"""Offline regression tests for scripts/install.sh checksum handling (#8).

When a checksum file is available -- a local ``<archive>.sha256`` sidecar or
a successfully downloaded ``SHA256SUMS.txt`` -- verification must run and
must stop the install (nonzero, nothing installed) if it cannot run or
fails: no ``sha256sum``/``shasum`` installed, the tool failing, a digest
mismatch, or a missing/malformed entry for the asset.

The desk keeps its optional-checksum behavior only when no checksum is
available (no local sidecar, or the checksum download fails). The relay
(``KRINO_COMPONENT=krino-relay``) keeps PR #5's mandatory-checksum behavior
in both paths.

Everything is offline: the archive is a harmless fixture tarball and
downloads are intercepted by a ``curl`` stub on an isolated PATH that
contains only the tools the installer needs, so the missing-tool cases
genuinely have no SHA-256 utility available. The missing-tool cases fail
against the original script, which guarded verification with
``sha256_of ... && verify_checksum ...`` and silently installed anyway.
"""

import hashlib
import io
import os
import pathlib
import platform
import shutil
import subprocess
import tarfile
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[1]
INSTALLER = ROOT / "scripts" / "install.sh"

# Tools install.sh (and tar/gzip) need on PATH, excluding any SHA-256 tool.
REQUIRED_TOOLS = [
    "uname", "awk", "tr", "mktemp", "rm", "basename", "mkdir", "tar",
    "find", "head", "cp", "chmod", "mv", "gzip",
]


def detect_asset():
    system = platform.system()
    machine = platform.machine()
    os_tag = {"Darwin": "macos", "Linux": "linux"}.get(system)
    arch_tag = {"x86_64": "x86_64", "amd64": "x86_64",
                "arm64": "arm64", "aarch64": "arm64"}.get(machine)
    if not os_tag or not arch_tag or (os_tag, arch_tag) == ("linux", "arm64"):
        return None
    return f"krino-{os_tag}-{arch_tag}.tar.gz"


ASSET = detect_asset()


@unittest.skipUnless(os.name == "posix", "install.sh needs a POSIX host")
@unittest.skipUnless(ASSET, "no prebuilt asset name for this platform")
class InstallShChecksumTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="krino-install-sh-")
        self.addCleanup(self.tmp.cleanup)
        self.root = pathlib.Path(self.tmp.name)
        self.install_dir = self.root / "install"

    def make_archive(self, component="krino"):
        archive = self.root / ASSET
        stub = b"#!/bin/sh\necho 'krino 0.0.0-fixture'\n"
        with tarfile.open(archive, "w:gz") as tar:
            info = tarfile.TarInfo(component)
            info.size = len(stub)
            info.mode = 0o755
            tar.addfile(info, io.BytesIO(stub))
        return archive

    def make_path(self, sha_tool="present"):
        """Isolated PATH with the installer's tools and a curl stub.

        sha_tool: "present" (real sha256sum/shasum), "missing" (neither),
        or "failing" (a sha256sum that exits nonzero).
        """
        bin_dir = self.root / f"bin-{sha_tool}-{len(list(self.root.glob('bin-*')))}"
        bin_dir.mkdir()
        for tool in REQUIRED_TOOLS:
            real = shutil.which(tool)
            if real:
                (bin_dir / tool).symlink_to(real)
        if sha_tool == "present":
            real = shutil.which("sha256sum") or shutil.which("shasum")
            self.assertIsNotNone(real, "test host needs sha256sum or shasum")
            (bin_dir / pathlib.Path(real).name).symlink_to(real)
        elif sha_tool == "failing":
            stub = bin_dir / "sha256sum"
            stub.write_text("#!/bin/sh\necho 'sha256sum: simulated failure' >&2\nexit 1\n")
            stub.chmod(0o755)
        curl = bin_dir / "curl"
        curl.write_text(
            "#!/bin/sh\n"
            "out=''; url=''\n"
            "while [ $# -gt 0 ]; do\n"
            "  case \"$1\" in\n"
            "    -o) out=\"$2\"; shift 2 ;;\n"
            "    -*) shift ;;\n"
            "    *) url=\"$1\"; shift ;;\n"
            "  esac\n"
            "done\n"
            "case \"$url\" in\n"
            "  *SHA256SUMS.txt)\n"
            "    if [ \"${KRINO_TEST_SUMS:-}\" = '__unavailable__' ]; then exit 22; fi\n"
            "    printf '%s' \"$KRINO_TEST_SUMS\" > \"$out\" ;;\n"
            "  *) cp \"$KRINO_TEST_ARCHIVE\" \"$out\" ;;\n"
            "esac\n"
        )
        curl.chmod(0o755)
        return str(bin_dir)

    def run_installer(self, *, component="krino", local=True, sums="valid",
                      sha_tool="present"):
        """sums: valid|mismatch|missing|malformed|none|unavailable.

        For local installs "none" means no sidecar; for downloads
        "unavailable" means the SHA256SUMS.txt download fails.
        """
        archive = self.make_archive(component)
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        sums_text = {
            "valid": f"{digest}  {ASSET}\n",
            "mismatch": f"{'0' * 64}  {ASSET}\n",
            "missing": f"{digest}  some-other-asset.tar.gz\n",
            "malformed": f"not-a-sha256-digest  {ASSET}\n",
            "none": None,
            "unavailable": "__unavailable__",
        }[sums]
        env = {
            "PATH": self.make_path(sha_tool),
            "HOME": str(self.root),
            "TMPDIR": str(self.root),
            "KRINO_COMPONENT": component,
            "KRINO_INSTALL_DIR": str(self.install_dir),
            "KRINO_TEST_ARCHIVE": str(archive),
        }
        if local:
            env["KRINO_ARCHIVE"] = str(archive)
            sidecar = pathlib.Path(str(archive) + ".sha256")
            if sums_text is not None:
                sidecar.write_text(sums_text)
            elif sidecar.exists():
                sidecar.unlink()
        else:
            env["KRINO_TEST_SUMS"] = sums_text
        result = subprocess.run(
            ["/bin/sh", str(INSTALLER)], env=env,
            capture_output=True, text=True, timeout=60,
        )
        installed = (self.install_dir / component).exists()
        return result, installed

    def assert_stopped(self, result, installed, needle=None):
        output = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, output)
        self.assertFalse(installed, f"nothing may be installed: {output}")
        if needle:
            self.assertIn(needle, output)

    def assert_installed(self, result, installed, needle=None):
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, output)
        self.assertTrue(installed, output)
        if needle:
            self.assertIn(needle, output)

    # --- Desk, local archive with sidecar -------------------------------

    def test_local_missing_sha_tool_with_sidecar_stops_install(self):
        result, installed = self.run_installer(sha_tool="missing")
        self.assert_stopped(result, installed, "sha256sum")

    def test_local_failing_sha_tool_with_sidecar_stops_install(self):
        result, installed = self.run_installer(sha_tool="failing")
        self.assert_stopped(result, installed)

    def test_local_valid_checksum_installs(self):
        result, installed = self.run_installer()
        self.assert_installed(result, installed, "Verified SHA-256")

    def test_local_mismatch_stops_install(self):
        result, installed = self.run_installer(sums="mismatch")
        self.assert_stopped(result, installed, "SHA-256 mismatch")

    def test_local_missing_entry_stops_install(self):
        result, installed = self.run_installer(sums="missing")
        self.assert_stopped(result, installed, "did not contain an entry")

    def test_local_malformed_entry_stops_install(self):
        result, installed = self.run_installer(sums="malformed")
        self.assert_stopped(result, installed)

    def test_local_no_sidecar_still_installs_without_sha_tool(self):
        # Desk optional-checksum behavior: no checksum available at all.
        result, installed = self.run_installer(sums="none", sha_tool="missing")
        self.assert_installed(result, installed)

    # --- Desk, downloaded archive + SHA256SUMS.txt ----------------------

    def test_download_missing_sha_tool_with_sums_stops_install(self):
        result, installed = self.run_installer(local=False, sha_tool="missing")
        self.assert_stopped(result, installed, "sha256sum")

    def test_download_failing_sha_tool_with_sums_stops_install(self):
        result, installed = self.run_installer(local=False, sha_tool="failing")
        self.assert_stopped(result, installed)

    def test_download_valid_checksum_installs(self):
        result, installed = self.run_installer(local=False)
        self.assert_installed(result, installed, "Verified SHA-256")

    def test_download_mismatch_stops_install(self):
        result, installed = self.run_installer(local=False, sums="mismatch")
        self.assert_stopped(result, installed, "SHA-256 mismatch")

    def test_download_missing_entry_stops_install(self):
        result, installed = self.run_installer(local=False, sums="missing")
        self.assert_stopped(result, installed, "did not contain an entry")

    def test_download_malformed_entry_stops_install(self):
        result, installed = self.run_installer(local=False, sums="malformed")
        self.assert_stopped(result, installed)

    def test_download_unavailable_sums_warns_and_installs(self):
        result, installed = self.run_installer(
            local=False, sums="unavailable", sha_tool="missing")
        self.assert_installed(result, installed, "skipping checksum verification")

    # --- Relay: checksums stay mandatory (PR #5) -------------------------

    @unittest.skipUnless(
        platform.system() == "Linux" and platform.machine() in ("x86_64", "amd64"),
        "relay packages are Linux x86_64 only",
    )
    def test_relay_mandatory_checksum_both_paths(self):
        cases = [
            # (kwargs, should_install)
            (dict(local=True, sums="none"), False),
            (dict(local=True, sums="valid", sha_tool="missing"), False),
            (dict(local=True, sums="valid", sha_tool="failing"), False),
            (dict(local=True, sums="valid"), True),
            (dict(local=False, sums="unavailable"), False),
            (dict(local=False, sums="valid", sha_tool="missing"), False),
            (dict(local=False, sums="valid"), True),
        ]
        for kwargs, should_install in cases:
            with self.subTest(**kwargs):
                shutil.rmtree(self.install_dir, ignore_errors=True)
                result, installed = self.run_installer(
                    component="krino-relay", **kwargs)
                if should_install:
                    self.assert_installed(result, installed, "Verified SHA-256")
                else:
                    self.assert_stopped(result, installed)


if __name__ == "__main__":
    unittest.main()
