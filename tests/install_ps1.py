"""Offline regression tests for scripts/install.ps1 checksum handling (#7).

A downloaded SHA256SUMS.txt that fails verification (digest mismatch or
missing asset entry) must stop the install before the installation
directory or PATH is touched. Only a failed checksum *download* may warn
and continue without verification.

The behavioral tests drive the installer through PowerShell with
Invoke-WebRequest intercepted, so no network is used; they run wherever
pwsh/powershell is available (Windows CI). The structural test runs
everywhere and fails against the original script, where Verify-Checksum
sat inside the same try/catch as the checksum download.
"""

import hashlib
import os
import pathlib
import re
import shutil
import subprocess
import tempfile
import unittest
import zipfile


ROOT = pathlib.Path(__file__).resolve().parents[1]
INSTALLER = ROOT / "scripts" / "install.ps1"
ASSET = "krino-windows-x86_64.zip"


class ChecksumStructureTests(unittest.TestCase):
    def test_verification_is_outside_the_download_try_catch(self):
        text = INSTALLER.read_text(encoding="utf-8")
        # The skip-verification warning belongs to the download failure
        # path only; verification of a downloaded file happens after it.
        pattern = re.compile(
            r"catch\s*\{[^}]*skipping checksum verification[^}]*\}\s*"
            r"if\s*\(\$sumsDownloaded\)\s*\{\s*"
            r"Verify-Checksum \$zipPath \(Get-Content -LiteralPath \$sumsPath",
            re.DOTALL,
        )
        self.assertRegex(
            text,
            pattern,
            "downloaded-checksum verification must run outside the "
            "download try/catch so mismatch/missing-entry throws stop "
            "the install instead of warning and continuing",
        )


@unittest.skipUnless(
    shutil.which("pwsh") or shutil.which("powershell"),
    "PowerShell is required to exercise scripts/install.ps1",
)
class ChecksumBehaviorTests(unittest.TestCase):
    def run_installer(self, sums):
        """Run install.ps1 offline; `sums` is SHA256SUMS content or None
        to simulate the checksum download being unavailable."""
        with tempfile.TemporaryDirectory(prefix="krino-install-ps1-") as folder:
            root = pathlib.Path(folder)
            archive = root / ASSET
            with zipfile.ZipFile(archive, "w") as zf:
                zf.writestr("krino.exe", "inert fixture, not a real binary")
            digest = hashlib.sha256(archive.read_bytes()).hexdigest()
            sums_text = {
                "valid": f"{digest}  {ASSET}\n",
                "mismatch": f"{'0' * 64}  {ASSET}\n",
                "missing": f"{digest}  some-other-asset.zip\n",
                "unavailable": None,
            }[sums]
            install_dir = root / "install"
            wrapper = root / "wrapper.ps1"
            wrapper.write_text(
                """
$ErrorActionPreference = 'Stop'
function global:Invoke-WebRequest {
    param([string]$Uri, [string]$OutFile, [switch]$UseBasicParsing)
    if ($Uri -like '*SHA256SUMS.txt') {
        if ($env:KRINO_TEST_SUMS -eq '__unavailable__') {
            throw 'simulated checksum download failure'
        }
        Set-Content -LiteralPath $OutFile -Value $env:KRINO_TEST_SUMS -NoNewline
    } else {
        Copy-Item -LiteralPath $env:KRINO_TEST_ARCHIVE -Destination $OutFile
    }
}
try {
    & $env:KRINO_TEST_INSTALLER -InstallDir $env:KRINO_TEST_INSTALL_DIR -NoModifyPath
    exit 0
} catch {
    Write-Host "INSTALLER-ERROR: $($_.Exception.Message)"
    exit 3
}
""",
                encoding="utf-8",
            )
            env = dict(
                os.environ,
                PROCESSOR_ARCHITECTURE="AMD64",
                KRINO_TEST_ARCHIVE=str(archive),
                KRINO_TEST_INSTALLER=str(INSTALLER),
                KRINO_TEST_INSTALL_DIR=str(install_dir),
                KRINO_TEST_SUMS="__unavailable__" if sums_text is None else sums_text,
            )
            env.pop("PROCESSOR_ARCHITEW6432", None)
            shell = shutil.which("pwsh") or shutil.which("powershell")
            result = subprocess.run(
                [shell, "-NoProfile", "-ExecutionPolicy", "Bypass",
                 "-File", str(wrapper)],
                env=env, capture_output=True, text=True, timeout=60,
            )
            installed = (install_dir / "krino.exe").exists()
            return result, installed

    def test_mismatched_checksum_stops_install(self):
        result, installed = self.run_installer("mismatch")
        output = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, output)
        self.assertIn("SHA-256 mismatch", output)
        self.assertNotIn("skipping checksum verification", output)
        self.assertFalse(installed, "mismatch must not install anything")

    def test_missing_checksum_entry_stops_install(self):
        result, installed = self.run_installer("missing")
        output = result.stdout + result.stderr
        self.assertNotEqual(result.returncode, 0, output)
        self.assertIn("did not contain an entry", output)
        self.assertNotIn("skipping checksum verification", output)
        self.assertFalse(installed, "missing entry must not install anything")

    def test_valid_checksum_installs(self):
        result, installed = self.run_installer("valid")
        output = result.stdout + result.stderr
        self.assertIn("Verified SHA-256", output)
        self.assertTrue(installed, output)

    def test_unavailable_checksum_download_warns_and_installs(self):
        result, installed = self.run_installer("unavailable")
        output = result.stdout + result.stderr
        self.assertIn("skipping checksum verification", output)
        self.assertTrue(installed, output)


if __name__ == "__main__":
    unittest.main()
