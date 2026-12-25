"""Windows terminal journeys: same-source cfg(test) server, real console, owned process tree.

Prepare a release/test pair using Cargo's emitted artifact paths (or pass the project's
Cargo wrapper in place of cargo). Pass the resulting JSON to journeys.py --terminal-build.
    python -B tests\\windows_terminal_fixture.py build-receipt target\\terminal-build.json cargo
"""

import ctypes
from ctypes import wintypes as w
from contextlib import contextmanager, ExitStack
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock
from types import SimpleNamespace
import uuid

ROOT = Path(__file__).resolve().parents[1]


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def source_digest():
    files = [ROOT / p for p in ("Cargo.toml", "Cargo.lock", "build.rs", "tests/approval_checklist.json")]
    for folder in ("src", "ui", "assets", "packs"):
        files.extend(p for p in (ROOT / folder).rglob("*") if p.is_file())
    return hashlib.sha256(json.dumps([(p.relative_to(ROOT).as_posix(), digest(p))
                                      for p in sorted(files)]).encode()).hexdigest()


def build_record(host, candidate, source):
    return {"source_sha256": source, "host": str(host), "host_sha256": digest(host),
            "candidate_sha256": digest(candidate)}


def build_receipt(path, cargo):
    source = source_digest()

    def artifact(args, test):
        cmd = [*cargo, *args, "--bin", "krino", "--message-format=json"]
        data = subprocess.check_output(cmd, cwd=ROOT, text=True, encoding="utf-8")
        artifacts = [row for line in data.splitlines() if (row := json.loads(line))["reason"] == "compiler-artifact"
                     and row["target"]["name"] == "krino" and row["target"]["kind"] == ["bin"]
                     and Path(row["target"]["src_path"]).resolve() == ROOT / "src" / "main.rs"
                     and row["profile"]["test"] == test and row["executable"]]
        [result] = artifacts
        return Path(result["executable"]), {"command": cmd, "artifact": result}

    candidate, release = artifact(["build", "--release"], False)
    host, tests = artifact(["test", "--no-run"], True)
    if source_digest() != source:
        raise RuntimeError("source changed while building terminal fixtures")
    record = dict(build_record(host, candidate, source), release=release, tests=tests)
    Path(path).write_text(json.dumps(record, indent=2), encoding="utf-8")
    print(f"cfg(test) host {host} {record['host_sha256']}; release {candidate} {record['candidate_sha256']}; "
          f"source {source}")


def verified_host(receipt, candidate, source):
    if not receipt:
        raise ValueError("Windows terminal journeys require --terminal-build; see tests/windows_terminal_fixture.py")
    record = json.loads(Path(receipt).read_text(encoding="utf-8"))
    for key, actual in (("source", source), ("candidate", digest(candidate)), ("host", digest(record["host"]))):
        if actual != record[f"{key}_sha256"]:
            raise ValueError(f"{key} does not match the recorded terminal build")
    return record["host"]


class HostIdentityTest(unittest.TestCase):
    def test_only_the_recorded_candidate_and_test_build_can_be_paired(self):
        with tempfile.TemporaryDirectory() as work:
            root = Path(work)
            host, candidate = root / "host.exe", root / "krino.exe"
            host.write_bytes(b"test compilation")
            candidate.write_bytes(b"release compilation")
            receipt = root / "build.json"
            receipt.write_text(json.dumps(build_record(host, candidate, "tree-1")))
            self.assertEqual(verified_host(receipt, candidate, "tree-1"), str(host))
            with self.assertRaisesRegex(ValueError, "source"):
                verified_host(receipt, candidate, "tree-2")
            with self.assertRaisesRegex(ValueError, "candidate"):
                verified_host(receipt, host, "tree-1")
            host.write_bytes(b"unexpected rebuild")
            with self.assertRaisesRegex(ValueError, "host"):
                verified_host(receipt, candidate, "tree-1")


class ObserverFailureTest(unittest.TestCase):
    def test_window_cleanup_runs_after_observer_failure_and_preserves_cause(self):
        primary = AssertionError("controlled live-window failure")
        secondary = RuntimeError("controlled window cleanup failure")
        stopped = False

        @contextmanager
        def fake_driver(*args):
            nonlocal stopped
            try:
                yield SimpleNamespace(poll=lambda: None), None
            finally:
                stopped = True

        def search(*args):
            if stopped:
                raise secondary
            return 0 if not proc.called else 1

        module = sys.modules[__name__]
        with (tempfile.TemporaryDirectory() as work, mock.patch.object(module, "driver", side_effect=fake_driver) as proc,
              mock.patch.object(module, "verified_host", return_value="paired-test-host"),
              mock.patch.object(module, "find_next", side_effect=search),
              mock.patch.object(module, "visible", side_effect=primary)):
            options = SimpleNamespace(terminal_build="", krino="", evidence_dir=work)
            with self.assertRaises(AssertionError) as caught:
                isolated(options, "m3_terminal", 1, 1)
            self.assertIs(caught.exception, primary)
            self.assertIs(caught.exception.__cause__, secondary)


def api(dll, name, result, *args):
    func = getattr(dll, name)
    func.restype, func.argtypes = result, args
    return func


def checked(result):
    if not result:
        raise ctypes.WinError(ctypes.get_last_error())
    return result


kernel = ctypes.WinDLL("kernel32", use_last_error=True)
user = ctypes.WinDLL("user32", use_last_error=True)
close = api(kernel, "CloseHandle", w.BOOL, w.HANDLE)
visible = api(user, "IsWindowVisible", w.BOOL, w.HWND)
find_next = api(user, "FindWindowExW", w.HWND, w.HWND, w.HWND, w.LPCWSTR, w.LPCWSTR)


def owned(stack, handle, closer=close):
    checked(handle)
    stack.callback(lambda: checked(closer(handle)))
    return handle


def desktop(handle=None):
    if handle is None:
        tid = api(kernel, "GetCurrentThreadId", w.DWORD)()
        handle = checked(api(user, "GetThreadDesktop", w.HANDLE, w.DWORD)(tid))
    name = ctypes.create_unicode_buffer(256)
    info = api(user, "GetUserObjectInformationW", w.BOOL, w.HANDLE, ctypes.c_int,
               w.LPVOID, w.DWORD, ctypes.POINTER(w.DWORD))
    checked(info(handle, 2, name, ctypes.sizeof(name), None))
    return name.value


def probe(path):
    mode = api(kernel, "GetConsoleMode", w.BOOL, w.HANDLE, ctypes.POINTER(w.DWORD))
    std = api(kernel, "GetStdHandle", w.HANDLE, w.DWORD)
    hwnd = checked(api(kernel, "GetConsoleWindow", w.HWND)())
    Path(path).write_text(json.dumps({
        "probe_pid": os.getpid(), "shell_pid": os.getppid(), "desktop": desktop(),
        "hwnd": hwnd, "visible": bool(visible(hwnd)),
        "console_modes_readable": [bool(mode(std(n), ctypes.byref(w.DWORD()))) for n in (-10, -11, -12)]
    }), encoding="utf-8")


class BasicLimits(ctypes.Structure):
    _fields_ = [("times", ctypes.c_int64 * 2), ("flags", w.DWORD), ("working_set", ctypes.c_size_t * 2),
                ("active", w.DWORD), ("affinity", ctypes.c_size_t), ("priority", w.DWORD), ("scheduling", w.DWORD)]


class Limits(ctypes.Structure):
    _fields_ = [("basic", BasicLimits), ("io", ctypes.c_uint64 * 6), ("memory", ctypes.c_size_t * 4)]


class Accounting(ctypes.Structure):
    _fields_ = [("times", ctypes.c_int64 * 4), ("faults", w.DWORD), ("total", w.DWORD),
                ("active", w.DWORD), ("terminated", w.DWORD)]


@contextmanager
def driver(args, output):
    # The driver cannot launch children before the parent enrolls it and sends "go".
    # EOF on failed setup/parent death also prevents an unowned fixture launch.
    with ExitStack() as stack:
        job = owned(stack, api(kernel, "CreateJobObjectW", w.HANDLE, w.LPVOID, w.LPCWSTR)(None, None))
        limits = Limits()
        limits.basic.flags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        checked(api(kernel, "SetInformationJobObject", w.BOOL, w.HANDLE, ctypes.c_int, w.LPVOID, w.DWORD)(
            job, 9, ctypes.byref(limits), ctypes.sizeof(limits)))
        p = stack.enter_context(subprocess.Popen([sys.executable, "-B", __file__, *args], stdin=subprocess.PIPE,
                                stdout=output, stderr=subprocess.STDOUT, creationflags=subprocess.CREATE_NO_WINDOW))
        try:
            checked(api(kernel, "AssignProcessToJobObject", w.BOOL, w.HANDLE, w.HANDLE)(job, int(p._handle)))
            p.stdin.write(b"go\n")
            p.stdin.close()
            yield p, job
        finally:
            if not p.stdin.closed:
                p.stdin.close()
            checked(api(kernel, "TerminateJobObject", w.BOOL, w.HANDLE, w.UINT)(job, 1))
            p.wait(timeout=10)
            query = api(kernel, "QueryInformationJobObject", w.BOOL, w.HANDLE, ctypes.c_int,
                        w.LPVOID, w.DWORD, ctypes.POINTER(w.DWORD))
            counts, deadline = Accounting(), time.monotonic() + 10
            while True:
                checked(query(job, 1, ctypes.byref(counts), ctypes.sizeof(counts), None))
                if not counts.active:
                    break
                if time.monotonic() >= deadline:
                    raise RuntimeError(f"{counts.active} owned fixture processes did not exit")
                time.sleep(0.02)


def observer_desktop():
    with ExitStack() as stack:
        input_desktop = api(user, "OpenInputDesktop", w.HANDLE, w.DWORD, w.BOOL, w.DWORD)
        observer = desktop(owned(stack, input_desktop(0, False, 1), api(user, "CloseDesktop", w.BOOL, w.HANDLE)))
        if observer != desktop():
            raise RuntimeError("observer is not on the input desktop")
        return observer


def observe(marker, observer, seen):
    # Search only for our exact title, including separately hosted windows.
    hwnd = None
    while hwnd := find_next(None, hwnd, None, marker):
        if visible(hwnd):
            raise AssertionError(f"visible window {marker} on input desktop {observer}")
        seen.add(hwnd)


def await_window_close(marker, observer):
    deadline = time.monotonic() + 5
    while hwnd := find_next(None, None, None, marker):
        if visible(hwnd) or time.monotonic() >= deadline:
            raise AssertionError(f"fixture window {marker} ({hwnd}) survived teardown on {observer}")
        time.sleep(0.05)
    if observer_desktop() != observer:
        raise AssertionError("input desktop changed during terminal fixture")


def isolated(options, name, index, total):
    host = verified_host(options.terminal_build, options.krino, source_digest())
    marker = "KrinoJourney-" + uuid.uuid4().hex if name == "m3_terminal" else None
    seen = set()
    if marker:
        observer = observer_desktop()
        observe(marker, observer, seen)
    Path(options.evidence_dir).mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryFile(dir=options.evidence_dir) as output, ExitStack() as cleanup:
        opts = dict(vars(options), terminal_host=host, window_marker=marker)

        def print_output():
            output.seek(0)
            print(output.read().decode("utf-8", "replace"), end="", flush=True)

        cleanup.callback(print_output)
        if marker:
            cleanup.callback(await_window_close, marker, observer)
        try:
            p, _ = cleanup.enter_context(driver(["journey", json.dumps(opts), name, str(index), str(total)], output))
            if marker:
                while p.poll() is None:
                    observe(marker, observer, seen)
                    time.sleep(0.05)
                if p.returncode == 0 and not seen:
                    raise AssertionError("observer did not see the marked hidden terminal")
            else:
                p.wait()
        except BaseException as primary:
            try:
                cleanup.close()
            except BaseException as secondary:
                raise primary from secondary
            raise
    if marker:
        print(f"      cfg(test) {host}; input desktop {observer}, marker {marker}: hidden HWNDs {sorted(seen)}, "
              "none visible at samples, none remaining")
    else:
        print(f"      cfg(test) {host}; terminal window not marked or verified for this selector")
    return p.returncode == 0


def window_unwind_test(options):
    # Fail the real observer while the M3 terminal is still held at its barrier.
    observer = observer_desktop()
    trigger = AssertionError("controlled hidden M3 window assertion")
    sample = observe
    live = {}

    def interrupt(marker, where, seen):
        sample(marker, where, seen)
        if seen:
            live.update(marker=marker, hwnd=next(iter(seen)))
            raise trigger

    with mock.patch.object(sys.modules[__name__], "observe", side_effect=interrupt):
        try:
            isolated(options, "m3_terminal", 1, 1)
        except AssertionError as error:
            if error is not trigger or error.__cause__ is not None:
                raise
        else:
            raise AssertionError("no hidden M3 window triggered the unwind")
    if find_next(None, None, None, live["marker"]) or observer_desktop() != observer:
        raise AssertionError("marked window survived unwind or observer desktop changed")
    print(f"unwind: hidden M3 HWND {live['hwnd']}, marker {live['marker']} gone after assertion; "
          f"observer {os.getpid()} still on {observer}")


def unwind_test(root):
    observer = desktop()
    with tempfile.TemporaryDirectory(dir=root) as work, ExitStack() as stack:
        receipt = Path(work).resolve() / "child.json"
        try:
            with driver(["unwind-child", str(receipt)], subprocess.DEVNULL) as (p, job):
                deadline = time.monotonic() + 8
                # The destination may be visible before a Windows rename releases its handle.
                while not receipt.with_suffix(".ready").exists():
                    if time.monotonic() >= deadline or p.poll() is not None:
                        raise RuntimeError("owned driver did not publish its child")
                    time.sleep(0.02)
                pid = int(receipt.read_text())
                child = owned(stack, api(kernel, "OpenProcess", w.HANDLE, w.DWORD, w.BOOL, w.DWORD)(0x101000, False, pid))
                member = w.BOOL()
                checked(api(kernel, "IsProcessInJob", w.BOOL, w.HANDLE, w.HANDLE, ctypes.POINTER(w.BOOL))(
                    child, job, ctypes.byref(member)))
                if not member.value:
                    raise AssertionError("child not enrolled")
                raise AssertionError("simulated failed assertion")
        except AssertionError as error:
            if str(error) != "simulated failed assertion":
                raise
        if (p.returncode is None or api(kernel, "WaitForSingleObject", w.DWORD, w.HANDLE, w.DWORD)(child, 5000) != 0
                or desktop() != observer):
            raise AssertionError("owned tree not reclaimed or observer desktop changed")
        print(f"unwind: root {p.pid} and child {pid} exited; observer {os.getpid()} still on {observer}")


if __name__ == "__main__":
    if sys.argv[1] == "probe":
        probe(sys.argv[2])
    elif sys.argv[1] == "build-receipt":
        build_receipt(sys.argv[2], sys.argv[3:])
    elif sys.argv[1] == "unwind-test":
        unwind_test(sys.argv[2])
    elif sys.argv[1] == "window-unwind-test":
        receipt, candidate, fake, root = (str(Path(p).resolve()) for p in sys.argv[2:])
        Path(root).mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=root) as work:
            window_unwind_test(SimpleNamespace(terminal_build=receipt, krino=candidate, fake=fake,
                                               evidence_dir=work, timeout_scale=1, keep=False, verbose=False))
    elif sys.stdin.buffer.readline() != b"go\n":
        sys.exit("fixture was not enrolled")
    elif sys.argv[1] == "journey":
        import journeys
        from argparse import Namespace
        journeys.OPTIONS = Namespace(**json.loads(sys.argv[2]))
        sys.exit(not journeys.run_journey(sys.argv[3], dict(journeys.JOURNEYS)[sys.argv[3]],
                                         int(sys.argv[4]), int(sys.argv[5])))
    elif sys.argv[1] == "unwind-child":
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(20)"],
                                 creationflags=subprocess.CREATE_NO_WINDOW)
        path = Path(sys.argv[2])
        path.write_text(str(child.pid))
        path.with_suffix(".ready").touch()
        sys.exit(child.wait(timeout=25))
