"""Offline packaging integration: test distribution copies, never the source docs."""

import os
import json
import pathlib
import shutil
import subprocess
import tempfile
import unittest
import zipfile


ROOT = pathlib.Path(__file__).resolve().parents[1]

# Both tests drive scripts/package.ps1 through PowerShell. The script is a
# Windows packaging script (it assumes `C:\tmp`, `krino.exe`, and Windows
# path handling), so without a PowerShell on PATH there is nothing to
# exercise here; the tests still run on Windows CI.
@unittest.skipUnless(
    shutil.which("pwsh") or shutil.which("powershell"),
    "PowerShell is required to exercise scripts/package.ps1",
)
class PackageM4Tests(unittest.TestCase):
    def test_offline_build_restores_caller_context_on_every_exit(self):
        for outcome in ("success", "cargo_failure", "cwd_failure"):
            for existing in (False, True):
                with self.subTest(outcome=outcome, existing=existing), tempfile.TemporaryDirectory(
                        dir=ROOT / "target", prefix="closure-package-") as folder:
                    root = pathlib.Path(folder)
                    files = ("README.md", "target/release/krino.exe")
                    for name in files:
                        path = root / name
                        path.parent.mkdir(parents=True, exist_ok=True)
                        path.write_text("Disposable fixture", encoding="utf-8")
                    (root / "scripts").mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(ROOT / "scripts" / "package.ps1", root / "scripts" / "package.ps1")
                    (root / "Cargo.toml").write_text('[package]\nversion = "0.5.0"\n')
                    script = r"""
$ErrorActionPreference = 'Stop'
$env:CARGO_TARGET_DIR = if ($env:CLOSURE_EXISTING -eq 'yes') { 'caller-target' } else { $null }
$env:CARGO_ENCODED_RUSTFLAGS = if ($env:CLOSURE_EXISTING -eq 'yes') { '--cfg' + [char]31 + 'caller_flag' } else { $null }
$before = @($env:CARGO_TARGET_DIR, $env:CARGO_ENCODED_RUSTFLAGS, (Get-Location).Path)
$global:invocation = $null
function global:cargo {
    $global:invocation = @{args=@($args); cwd=(Get-Location).Path; flags=$env:CARGO_ENCODED_RUSTFLAGS}
    $global:LASTEXITCODE = if ($env:CLOSURE_OUTCOME -eq 'cargo_failure') { 9 } else { 0 }
}
function global:Push-Location {
    if ($args[0] -eq 'C:\tmp' -and $env:CLOSURE_OUTCOME -eq 'cwd_failure') { throw 'Fixture build cwd unavailable' }
    Microsoft.PowerShell.Management\Push-Location @args
}
$failure = $null
try { & $env:CLOSURE_PACKAGE_SCRIPT -Offline | Out-Null } catch { $failure = $_.Exception.Message }
$after = @($env:CARGO_TARGET_DIR, $env:CARGO_ENCODED_RUSTFLAGS, (Get-Location).Path)
@{before=$before; after=$after; failure=$failure; invocation=$global:invocation} | ConvertTo-Json -Depth 5 -Compress
"""
                    env = dict(os.environ, CLOSURE_OUTCOME=outcome,
                               CLOSURE_EXISTING="yes" if existing else "no",
                               CLOSURE_PACKAGE_SCRIPT=str(root / "scripts" / "package.ps1"))
                    result = subprocess.run([shutil.which("pwsh") or shutil.which("powershell"),
                                             "-NoProfile", "-Command", script], cwd=root,
                                            env=env, capture_output=True, text=True, timeout=30)
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    record = json.loads(result.stdout)
                    self.assertEqual(record["after"], record["before"], record)
                    self.assertEqual(record["failure"] is None, outcome == "success", record)
                    if outcome != "cwd_failure":
                        invocation = record["invocation"]
                        self.assertEqual(pathlib.Path(invocation["cwd"]), pathlib.Path(r"C:\tmp"))
                        args = invocation["args"]
                        self.assertIn("--offline", args)
                        self.assertEqual(pathlib.Path(args[args.index("--manifest-path") + 1]), root / "Cargo.toml")
                        self.assertEqual(pathlib.Path(args[args.index("--target-dir") + 1]), root / "target")
                        self.assertIn("--remap-path-prefix=" + str(root) + "=krino-src", invocation["flags"])

    def test_m4_docs_ship_with_private_values_removed_from_copies_only(self):
        with tempfile.TemporaryDirectory(dir=ROOT / "target", prefix="task11-package-") as folder:
            root = pathlib.Path(folder)
            for name in ("scripts", "target/release"):
                (root / name).mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / "scripts" / "package.ps1", root / "scripts" / "package.ps1")
            (root / "Cargo.toml").write_text('[package]\nversion = "0.5.0"\n')
            (root / "target" / "release" / "krino.exe").write_bytes(b"fixture, not executed")
            private = r"C:\Users\private-operator\krino\.worktrees\private-run"
            source = private + "\n595be099-0fb8-49e8-b050-9008cd5a6389\nkrino/m4-deadbeef\n"
            (root / "README.md").write_text(source, encoding="utf-8")
            shell = shutil.which("pwsh") or shutil.which("powershell")
            result = subprocess.run([shell, "-NoProfile", "-File", str(root / "scripts" / "package.ps1"),
                                     "-SkipBuild", "-Offline"], capture_output=True, text=True)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            with zipfile.ZipFile(root / "dist" / "krino-0.5.0-windows-x64.zip") as archive:
                names = {name.replace("\\", "/") for name in archive.namelist()}
                self.assertIn("krino.exe", names)
                self.assertIn("README.md", names)
                for name in archive.namelist():
                    if name.endswith((".md", ".html")):
                        text = archive.read(name).decode("utf-8")
                        self.assertNotIn("private-operator", text)
                        self.assertNotIn(".worktrees\\private-run", text)
                        self.assertNotIn("m4-deadbeef", text)
                        self.assertNotIn("595be099-0fb8-49e8-b050-9008cd5a6389", text)
                        self.assertIn("{worktree}", text)
                        self.assertIn("{example-id}", text)
            self.assertEqual((root / "README.md").read_text(), source)


if __name__ == "__main__":
    unittest.main()
