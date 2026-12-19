#!/usr/bin/env python3
"""Offline negative tests for the #29 candidate harness guards.

Reproduces the false passes found in review of PR #53 (head 51dac2f):
a PASS printed with no mission result on either read, fresh-volume reads
returning HTTP 401 and 500, and failed Docker inventory commands treated
as clean teardown. Each case drives the actual guard functions from
tests/container_candidate.py with controlled inputs — no Docker, no
network — and asserts the guard FAILS. Positive controls assert the same
guards pass on genuine evidence. Exits nonzero if any expectation is
wrong (i.e. if a guard would let a false pass through).
"""
import importlib.util, pathlib, sys

spec = importlib.util.spec_from_file_location(
    "container_candidate", pathlib.Path(__file__).with_name("container_candidate.py"))
cc = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cc)

TITLE = "Candidate persistence mission amd64"
EXPECTED = f"fake: done {TITLE}"
failures = []

def expect_fail(name, fn):
    try:
        fn()
    except AssertionError as e:
        print(f"PASS (guard fails as required)  {name}: {e}")
        return
    failures.append(name)
    print(f"FAIL (guard PASSED when it must fail)  {name}")

def expect_pass(name, fn):
    try:
        fn()
    except AssertionError as e:
        failures.append(name)
        print(f"FAIL (guard failed on genuine evidence)  {name}: {e}")
        return
    print(f"PASS (guard accepts genuine evidence)  {name}")

# --- mission result guard ---------------------------------------------------
expect_fail("missing result field",
            lambda: cc.require_expected_result({"task": {"id": 1, "status": "done"}}, EXPECTED, "before"))
expect_fail("empty result string",
            lambda: cc.require_expected_result({"task": {"id": 1, "result": ""}}, EXPECTED, "before"))
expect_fail("wrong result text",
            lambda: cc.require_expected_result({"task": {"id": 1, "result": "fake: done Other"}}, EXPECTED, "before"))
expect_fail("result present before but missing after recreation",
            lambda: cc.require_expected_result({"task": {"id": 1, "status": "done"}}, EXPECTED, "after recreation"))
expect_pass("exact expected result in task.result",
            lambda: cc.require_expected_result({"task": {"id": 1, "result": EXPECTED}}, EXPECTED, "before"))
expect_pass("exact expected result in report field outside the task",
            lambda: cc.require_expected_result({"task": {"id": 1}, "report": {"result": EXPECTED}}, EXPECTED, "before"))

# --- fresh-volume guard -------------------------------------------------------
expect_fail("fresh read HTTP 401 (auth error is not absence)",
            lambda: cc.check_fresh_volume(200, 401))
expect_fail("fresh read HTTP 500 (server error is not absence)",
            lambda: cc.check_fresh_volume(200, 500))
expect_fail("fresh read 404 but positive control unauthenticated (401)",
            lambda: cc.check_fresh_volume(401, 404))
expect_fail("fresh read 404 but positive control failed (500)",
            lambda: cc.check_fresh_volume(500, 404))
expect_fail("fresh read 200 (mission actually present)",
            lambda: cc.check_fresh_volume(200, 200))
expect_pass("positive control 200 + specific missing-mission 404",
            lambda: cc.check_fresh_volume(200, 404))

# --- cleanup guard ------------------------------------------------------------
expect_fail("docker ps inventory command failed, empty stdout",
            lambda: cc.check_cleanup(1, "", 0, ""))
expect_fail("docker volume inventory command failed, empty stdout",
            lambda: cc.check_cleanup(0, "", 1, ""))
expect_fail("both inventory commands failed",
            lambda: cc.check_cleanup(1, "", 1, ""))
expect_fail("container left behind",
            lambda: cc.check_cleanup(0, "krino29-amd64-desk", 0, ""))
expect_fail("volume left behind",
            lambda: cc.check_cleanup(0, "", 0, "krino29-amd64-data"))
expect_pass("both inventories exit 0 and empty",
            lambda: cc.check_cleanup(0, "", 0, ""))

print()
if failures:
    print(f"RESULT: {len(failures)} expectation(s) FAILED: {failures}")
    sys.exit(1)
print("RESULT: ALL PASS — every reproduced false pass is now a failure")
