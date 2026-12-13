"""Fixed pilot verifier for Krino's engineering blueprint.

Run a trusted copy outside the checkout with an absolute git path as
the only argument. Read the exact object, never execute candidate code.
"""
import json
from pathlib import Path
import subprocess
import sys
import unittest


def git(*args):
    return subprocess.check_output([GIT, "--no-replace-objects", *args], text=True).strip()


class Blueprint(unittest.TestCase):
    def test_isolated_coder(self):
        implementation = STEPS["implement"]
        self.assertEqual(implementation["permissions"], "guarded")
        self.assertEqual(implementation["isolation"], "worktree")

    def test_independent_reviewer(self):
        review = STEPS["independent-review"]
        self.assertEqual(review["permissions"], "read-only")
        self.assertNotEqual(review["role"], STEPS["implement"]["role"])

    def test_required_steps(self):
        for previous, current in zip(CHAIN, CHAIN[1:]):
            self.assertIn(previous, STEPS[current]["depends_on"])
        self.assertEqual(STEPS["local-test"]["kind"], "script")

    def test_verified_gate(self):
        gate = STEPS["delivery-gate"]
        self.assertEqual(gate["kind"], "gate")
        self.assertEqual(gate["gate_policy"]["evaluator"], "operator")
        self.assertEqual(gate["gate_policy"].get("when", "always"), "always")
        self.assertEqual(gate["gate_policy"]["rule"]["kind"], "verified_delivery")
        self.assertEqual(DEFINITION["max_attempts"], 3)


if __name__ == "__main__":
    if len(sys.argv) != 2 or not Path(sys.argv[1]).is_absolute():
        raise SystemExit("Usage: verify-pr-blueprint.py /absolute/path/to/git")
    GIT = sys.argv[1]
    SHA = git("rev-parse", "--verify", "HEAD^{commit}")
    FILE = "packs/engineering/blueprints/pr-driven-delivery.json"
    DEFINITION = json.loads(git("show", SHA + ":" + FILE))["definition"]
    STEPS = {s["key"]: s for s in DEFINITION["steps"]}
    CHAIN = ["scope-gate", "implement", "verify-boundary", "local-test", "independent-review", "delivery-gate"]
    tests = unittest.defaultTestLoader.loadTestsFromTestCase(Blueprint)
    result = unittest.TextTestRunner(verbosity=2).run(tests)
    if git("rev-parse", "--verify", "HEAD^{commit}") != SHA:
        raise SystemExit("Checkout changed during verification")
    failed = len(result.failures) + len(result.errors) + len(result.skipped)
    print(json.dumps(dict(commit_sha=SHA, passed=result.testsRun - failed, failed=failed)))
    sys.exit(0 if result.testsRun and not failed and result.wasSuccessful() else 1)
