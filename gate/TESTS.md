# Krino final gate — deterministic test list

Branch: `fix/john-final-gate` (off `fbe47cc`). Runnable via `gate/run_gate.sh`
(one command: builds, starts disposable main+relay on 127.0.0.1:7891/7892,
runs `gate/gate_api.py`, stops everything, writes `gate/gate_results.json`).
No real LLM calls anywhere: local missions use `examples/fake_agent` as the
Copilot/Agency CLI; relay missions use `gate/gate_cli.sh`, a deterministic
mock relay CLI. Disposable state only, under `gate/.state/` (git-ignored).

## Loop order (Abdul, 2026-12-10 — supersedes any earlier heavy-loop wording)

Do NOT loop the heavy end-to-end test for intermediary results. The gate
loop is:

1. **Fast deterministic inner loop** — `gate/run_deterministic.sh`
   (unit + integration + deterministic workflow specs, mocked LLM/CLI).
   Iterate until all green from the deterministic point of view.
2. **One heavy checkpoint** — `gate/run_gate.sh --heavy`: run the thing,
   expose the API, smoke, battle/stress, container deployment smoke; record
   failures as it goes. (Container part is `gate/docker-run.sh`; SKIP where
   no runtime exists.)
3. **Re-address failures with localized deterministic tests** — add or fix
   the targeted test for each heavy failure (TESTS.md §1), so the failure
   is reproducible in the inner loop.
4. **Inner loop green again** (`run_deterministic.sh`, then
   `--full-deterministic` before a heavy re-run); if all green, run the
   heavy checkpoint again.
5. Rinse and repeat.

`run_gate.sh --full` = step 4's full-deterministic check followed by one
heavy run. `run_gate.sh --heavy` refuses nothing on its own — the operator
is responsible for running it only after the inner loop is green; the
refusal is enforced in `--full` mode only.

## How to read the verdicts

- **PASS** — the check ran and the criterion held on this checkout.
- **FAIL (fix pending)** — the check ran, the criterion did NOT hold, and the
  gap is a known open item from `krino-gaps-reconsolidated.md` / the action
  plan, owned by a sibling workstream or a later slice. The gate records it;
  it does not block the gate from being re-run after the fix lands, when the
  same check must flip to PASS with no script change.
- **FAIL** (no qualifier) — the check ran and failed for a reason not in the
  known-gaps list: a new issue.
- **SKIP** — the check could not run in this environment; the reason is
  recorded, never silently passed.

The gate is written against the public API + documented fix behaviour, not
against one branch's internals, so it re-runs unchanged after the sibling
branches (top-5 live issues; structural TLS/worktrees/encryption/GatePolicy)
merge. Where a sibling fix changes an API contract, the check's *criterion*
is the contract in the action plan, and the script notes the assumption.

## 1. Deterministic unit / integration tests (cargo)

Run: `cargo test --locked -- <filter>` (full suite: `cargo test --locked`).
Each row names the exact test; the gate runner records the full-suite counts
and spot-checks these filters.

| ID | Fix area | Test (exact name / filter) | Expected criterion |
|---|---|---|---|
| U-N6 | N6 ACP suspension | `suspended_child_stays_stopped_until_resume_and_can_be_discarded` (`runner::process::tests`) | Held child stays in state T until resume; discard kills it. PASS on HEAD (native path). ACP-path mirror does NOT exist yet — see G-N6. |
| U-N1 | Relay hold cause (1d918ce) | relay e2e test in `src/relay` (Writer launch; pre-fix repro `APPROVAL_CONTEXT_CHANGED "Prepared native configuration is unavailable"`) | Relay launch with an agent profile completes. PASS on HEAD. |
| U-B4 | Relay leases | `lease_mint_validate_revoke_scopes_to_one_run`, `expired_lease_is_rejected`, `token_for_lease_rejects_a_dead_lease_without_minting`, `brokering_denies_oauth_revoked_and_out_of_scope_before_any_mint` | Lease scoped to one run; expired/revoked rejected. |
| U-A1 | Relay plaintext refusal | `relay_endpoint_rejects_plaintext_remote_and_operator_keys`, `relay_url_validation_refuses_plaintext_remote`, `profile_file_rejects_paths_and_oversize_content`, `run_request_validation_rejects_tokens_in_env_and_bad_hashes` | Plaintext remote + operator keys refused; tokens never in env. |
| U-C1 | GatePolicy validation | `rule_and_trust_gates_require_a_rule_with_a_kind`, `conditional_gate_requires_a_condition`, `v2_task_role_gate_policy_and_constraints`, `gate_routes_must_target_immediate_successors` | Rule/trust gates without a rule kind are rejected at definition time. (Definition-time only on HEAD — runtime evaluation is G-C1.) |
| U-E1 | Local timezone | `m3_clock_os_local_unavailable_is_actionable_without_utc_fallback`, `m3_clock_windows_dynamic_rules_skip_gap_and_resolve_both_fold_instants`, `m3_clock_os_local_saved_future_cursor_is_stable` | Unavailable OS zone is an actionable error, never a silent UTC fallback. (Linux `OsLocalZone` read itself is G-E1.) |
| U-D2 | Compensation validation | `failure_policy_retry_limit_and_compensation_validation` | Compensation shape validated at definition. (Execution honesty is G-D2.) |
| U-I1 | m4 approval journey | `cargo test` + journeys `m4_approval_dir_and_expiry` (`python3 tests/journeys.py --krino target/debug/krino --fake target/debug/examples/fake_agent m4_approval_dir_and_expiry`) | Journey passes. PASS on HEAD (43/43 full suite, 2026-12-10). |
| U-I3 | m5 flake watch | `m5_script_lifecycle` journey | Passes; any recurrence is recorded, not retried silently. |

## 2. API smoke (gate_api.py, `smoke` phase)

| ID | Check | Criterion |
|---|---|---|
| S1 | GET /api/health, no auth | 200, `ok:true`, version matches Cargo.toml |
| S2 | GET /api/auth/status | 200; `configured`/`authenticated` fields present |
| S3 | GET /api/desk without token | Rejected (401/403), not served |
| S4 | GET /api/desk with operator token | 200 |
| S5 | GET /api/agents, /api/runtimes | 200; fake Copilot runtime + writer agent present after onboarding |
| S6 | POST /api/tasks (fake writer mission) | Task created; run completes; task state done |
| S7 | POST /api/workflows + POST /api/workflows/{id}/runs (human_task v2) | Run reaches `awaiting_human`; POST /api/tasks/{id}/complete-human 200 |
| S8 | POST /api/workflow-runs/{id}/gates/{step} (gate decision) | 200; decision recorded on the run |
| S9 | GET /api/approvals | 200 (list; may be empty) |
| S10 | GET /api/marketplace + activate/deactivate | 200; activate lists in /api/addons; deactivate removes |
| S11 | POST /api/schedules + run_now | 200; a session is created for the schedule |
| S12 | GET /api/settings | 200. **Trust object: EXPECTED FAIL on HEAD** — settings has no `trust` object (C3 open); check records its absence as FAIL (fix pending), not as a pass. |
| S13 | GET /api/sessions/{id}/stream (SSE) | Returns `event:`/`data:` frames within 6 s |
| S14 | Relay direct: GET /relay/v1/health without key → 401; with key → 200; POST /relay/v1/worktrees with key → 200, without → 401, bad repo → 400 | Exact status codes. The 200 case MUST use a real git repo (`gate/.state/repo-smoke`, created by the gate): since B1 the endpoint runs real git worktree ops, so a non-repo path correctly 400s. |
| S15 | Relay mission via main (relay-writer agent) | Run ok; brief-named file created on the relay side |
| S16 | IPv6 single-socket bind (`krino serve --bind ::1`) | /api/health on [::1] 200; 127.0.0.1 refused |
| S17 | TLS handshake on 127.0.0.1 and ::1 (plaintext ports) | **EXPECTED FAIL on HEAD** — no TLS listener (A1 open). Checked by attempting a TLS handshake and recording refusal; flips to PASS when A1 lands. |
| S17b | TLS positive probe: `--tls` server (only if `krino serve --help` offers `--tls`; otherwise SKIP) | TLS handshake succeeds AND `https /api/health` returns `ok:true` (self-signed identity accepted with an unverified context). Detected, not hard-coded — on clean HEAD this is SKIP, on the sibling TLS tree it runs and must PASS. |

## 3. Battle (gate_api.py, `battle` phase)

| ID | Check | Criterion |
|---|---|---|
| B1 | 5 concurrent fake missions | All 5 complete done; no run stuck in `running` after 120 s |
| B2 | Held/aborted run: start a slow fake mission (`FAKE:` sleep script), POST /api/sessions/{id}/stop, then observe | Session leaves `running` within 30 s of stop; no orphan fake_agent process remains |
| B3 | N3 probe: relay mission whose brief names a file the CLI must read from stdin line 1 (`gate-n3.txt`) | **EXPECTED FAIL on HEAD** — first stdin line is the `# Relay Writer` profile header, not the brief, so the line-1 reader creates the default file and the brief-named file is missing. Flips to PASS when N3 lands (brief first). |
| B4 | N2 probe: relay mission, CLI in `nofile` mode (replies DONE, creates nothing) | **EXPECTED FAIL on HEAD** — zero-MCP auto-report marks the task done with no deliverable. Criterion after the fix: task NOT done; desk shows missing-deliverable / needs-review state. |
| B5 | C1 probe: v2 workflow with a `when:"rule"` gate; run it; inspect run + audit | **EXPECTED FAIL on HEAD** — rule is recorded, not evaluated (`workflow.gate.rule_recorded` only). Criterion after the fix: evaluation result recorded on the run (allowed/blocked). |
| B6 | C2 probe: gate with `evaluator:"independent_reviewer"` | **EXPECTED FAIL on HEAD** — no runtime proposal flow; gate just waits for the operator. Criterion after the fix: a review task is dispatched to a bound reviewer agent (never the producing agent). |
| B7 | N5 probe: hold a relay run (only reproducible pre-1d918ce; on HEAD the hold cause is fixed) — instead: create a workflow gate, leave it awaiting, list /api/approvals + desk needs_you | Every awaiting gate has exactly one visible actionable card. On HEAD this is a live observation, not a forced hold. |
| B8 | N4 probe: provider stream error surfacing — NOT runnable with the fake CLI (no real provider stream). Recorded as SKIP with reason; live step L-3 (real OpenCode mission) is the real probe. The gate asserts the negative instead: a fake mission that exits non-zero must not stay `running` (covered by B2). |

## 4. Stress (gate_api.py, `stress` phase)

| ID | Check | Criterion |
|---|---|---|
| T1 | 10 sequential fake missions | All complete; desk GET still < 2 s after the burst |
| T2 | N1 probe: relay mission with `hang`-mode CLI; abandon it via session stop; list relay-side child processes | **EXPECTED FAIL on HEAD** — abandoned relay child keeps running (orphan); resume re-dispatch spawns another. Criterion after the fix: relay child gone within 30 s of abandon; no second child on resume while the first is held. |
| T3 | Slow/hanging provider stream simulation: fake mission with a 60 s sleep script, stopped at 10 s | Session reaches a terminal state within 30 s of stop; server still answers /api/health |
| T4 | Relay abort storm: 3 hang-mode relay missions started, all stopped | No relay children remain; relay still answers health with key |

## 5. Container (`gate/Dockerfile`, `gate/docker-compose.yml`)

| ID | Check | Criterion |
|---|---|---|
| K1 | `docker build` (or `podman build`) from `gate/Dockerfile` | Image builds from a clean checkout of this branch |
| K2 | `docker compose up` → API smoke (`gate_api.py --phase smoke --base-url http://127.0.0.1:7891`) | S1–S16 pass inside the container (S17 expected-fail carried over) |
| K3 | `docker compose down -v` | No state left behind; no host paths touched |

**Environment note (2026-12-10, this VM): no container runtime is installed
(no docker/podman binary, no sudo). K1–K3 are SKIP in this VM with that
reason; the Dockerfile/compose/run script are delivered so the check runs
where a runtime exists. The Dockerfile is validated by inspection only here.**

## 6. Coverage (`gate/coverage.sh`)

Honest measurement only: `cargo llvm-cov` if installable, else
`cargo-tarpaulin`, else a plain statement of what was measured instead
(cargo test counts per binary + line counts). No number is invented and no
target (e.g. 100%) is chased. See `gate/GATE_REPORT.md` for the real number.
