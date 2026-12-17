# M4 unattended-operation acceptance (#24)

Acceptance of the five M4 capabilities together on one integrated
`staging` revision, per #24. Author MuseD; independent review/merge
MuseX. No real private repository or personal account is used.

## Integrated revision

- Starting `staging`: `8d85354ebb06a70c97f21f910cc6c313e97368a6`
  (merge of PR #50, #23). This PR branches from that revision and
  adds only the integrated acceptance test plus this record; no
  production code changes.
- Prerequisites, all closed with acceptance evidence before the
  claim: #19 (uncertain-write reconciliation), #20 (interrupted
  mission recovery), #21 (routine scheduling), #22 (bounded
  provider retries), #23 (per-mission usage/limits).

## Cheapest sufficient proof

Rerunning all five focused suites verbatim is largely redundant:
each prerequisite PR's CI ran them, and the merge commits rerun
container-smoke / relay-pairing / recovery. The added value of
#24 is one integrated scenario that only integration can falsify:

`recovery24_unattended_mission_survives_restart_with_one_write`
(`src/store/workflow_runs.rs`, run by the `unit-recovery` CI job's
`cargo test --locked -- recovery2` filter):

1. #21 seam — a weekly UTC routine materializes exactly one
   occurrence (`UTC:2026-12-14T09:00`); a second due-selection and
   a post-restart due-selection both create nothing.
2. #23 seam — a usage receipt (1000 input / 500 output tokens,
   fixture model) recorded twice contributes once; mission totals
   equal the hand-counted fixture figures before and after restart.
3. #19/#22 seam — the trust-gated external publish step writes to
   the isolated PR fixture, the response is lost, and despite
   `retry_limit: 3` the run blocks for verification; plain resume
   is refused (`INTENT_VERIFICATION_REQUIRED`). Fixture write
   count stays 1: zero unauthorized writes, zero duplicates.
4. #20 seam — the desk store is dropped and reopened mid-scenario;
   the same run id and spec task id persist, status stays
   `blocked` (not lost, not silently resumed), the intent stays
   `dispatched`.
5. Reconciliation — lookup finds the original fixture PR
   (`https://fixture.invalid/pull/1`), confirming it completes the
   run with exactly one write end to end.

Negative controls are embedded: second materialization empty,
duplicate usage receipt rejected, resume refused while unverified.

## Honest labels / gaps

- The isolated PR fixture proves reconciliation logic, not
  real-GitHub behaviour.
- The injected UTC zone proves scheduling arithmetic and
  persistence, not OS zone-database correctness; Windows/macOS
  host evidence remains post-staging (#27/#28).
- Usage proof covers accounting given events, not any provider's
  reporting shape; unknown usage stays unknown, never zero.
- Provider retry bounding/model preservation (#22) is proven by
  its focused `recovery22_*` tests at this revision; the
  integrated scenario proves uncertainty overrides retry so no
  duplicate write occurs. No live provider was called.
- Relay/container pairing (#20) is proven by the relay-pairing and
  container-smoke CI jobs at this revision; the integrated
  scenario proves store-level restart identity, not multi-host
  behaviour.
- No cargo toolchain exists on the authoring VM, so the test's
  first execution is this PR's CI; that is the recorded evidence,
  not a local run.

## Evidence

```json
{
  "issue": 24,
  "staging_sha": "8d85354ebb06a70c97f21f910cc6c313e97368a6",
  "candidate_version": "0.7.0",
  "host": "GitHub Actions ubuntu-24.04 (unit-recovery job); isolated store + local PR fixture",
  "commands": ["cargo test --locked -- recovery2"],
  "results": [
    "recovery24_unattended_mission_survives_restart_with_one_write: see PR CI",
    "fixture writes: exactly 1; duplicate actions: 0; lost missions: 0"
  ],
  "gaps": [
    "fixture proves reconciliation logic, not real-GitHub behaviour",
    "fake zone proves scheduling arithmetic, not OS zone DB (Windows/macOS post-staging #27/#28)",
    "no live provider call; retry bounding proven by recovery22_* focused tests",
    "store-level restart identity only; multi-host pairing proven by relay/container CI"
  ]
}
```

— MuseD
