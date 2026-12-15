# Krino final gate — deterministic test list

Run `gate/run_gate.sh --full` to build, run the Rust suites and the m4/m5 journeys, then start the disposable main and relay servers on ports 7891 and 7892 for a single API checkpoint. The gate saves a new `gate/gate_results.json` and preserves any previous report under `gate/.state/`.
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

The API runner exits nonzero on any failed or missing check. Only B8 can
skip because the offline suite uses a fake CLI. `gate/test_runner.sh`
exercises failed builds, failed tests, empty filters, missing journey
arguments and stale report handling without launching any servers.

## 1. Deterministic unit / integration tests (cargo)

Run: `cargo test --locked -- <filter>` (full suite: `cargo test --locked`).
Each row names the exact test; the gate runner records the full-suite counts
and spot-checks these filters.

| ID | Fix area | Test (exact name / filter) | Expected criterion |
|---|---|---|---|
| U-N6 | N6 ACP suspension | `suspended_child_stays_stopped_until_resume_and_can_be_discarded` (`runner::process::tests`) | Held child stays in state T until resume; discard kills it. PASS on HEAD (native path). ACP-path mirror does NOT exist yet — see G-N6. |
| U-N1 | Relay hold cause (1d918ce) | relay e2e test in `src/relay` (Writer launch; pre-fix repro `APPROVAL_CONTEXT_CHANGED "Prepared native configuration is unavailable"`) | Relay launch with an agent profile completes. PASS on HEAD. |
| U-RelayWorker | Worker authorization | `runner::tests::relay_worker` (Unix) | A real relay child can use scoped tools. Cross-project calls, expired access and premature reports fail. |
| U-B4 | Relay leases | `lease_mint_validate_revoke_scopes_to_one_run`, `expired_lease_is_rejected`, `token_for_lease_rejects_a_dead_lease_without_minting`, `brokering_denies_oauth_revoked_and_out_of_scope_before_any_mint` | Lease scoped to one run; expired/revoked rejected. |
| U-A1 | Relay plaintext refusal | `relay_endpoint_rejects_plaintext_remote_and_operator_keys`, `relay_url_validation_refuses_plaintext_remote`, `profile_file_rejects_paths_and_oversize_content`, `run_request_validation_rejects_tokens_in_env_and_bad_hashes` | Plaintext remote + operator keys refused; tokens never in env. |
| U-A2 | At-rest migration | `secrets_are_encrypted_at_rest_and_legacy_rows_migrate_on_read` | The test pins a temporary key file and checks decryption and migration. |
| U-C1 | Rule and trust validation | `rule_and_trust_gates_require_a_rule_with_a_kind`, `conditional_gate`, `v2_task_role_gate_policy_and_constraints`, `gate_routes_must_target_immediate_successors`, `rule_gate_relaxes_after_n_consecutive_approvals` | Validate the rule and gate routing, then check the approval threshold. |
| U-C2 | Reviewer assignment | `reviewer_gate_dispatches_a_review_task_and_applies_its_recommendation` | An independent reviewer decides the gate. |
| U-C3 | Trust grants | `settings_trust_describes_policy_without_exposing_grants`, `trust_gate_auto_send_covered_by_grant`, `trust_gate_revoked_grant_blocks` | Settings expose only policy. The runtime checks grant coverage and revocation. |
| U-E1 | Local timezone | `m3_clock_os_local_unavailable_is_actionable_without_utc_fallback`, `m3_clock_windows_dynamic_rules_skip_gap_and_resolve_both_fold_instants`, `m3_clock_os_local_saved_future_cursor_is_stable` | Unavailable OS zone is an actionable error, never a silent UTC fallback. (Linux `OsLocalZone` read itself is G-E1.) |
| U-D2 | Compensation validation | `failure_policy_retry_limit_and_compensation_validation` | Compensation shape validated at definition. (Execution honesty is G-D2.) |
| U-I1-store | Workflow definitions | `m4_workflow_def` | Workflow definitions enforce dependencies, revision checks and role constraints. |
| U-I3 | Script lifecycle | `web::m4::tests::m5_script_lifecycle` | Cancellation waits for the settled script receipt in the same workflow snapshot. |

The full deterministic checkpoint also builds both journey binaries and runs
`python3 tests/journeys.py --krino target/debug/krino --fake target/debug/examples/fake_agent --only m4_approval_dir_and_expiry,m5_script_lifecycle`.
Failure at any stage stops the checkpoint.

## 2. API smoke (gate_api.py, `smoke` phase)

| ID | Check | Criterion |
|---|---|---|
| S1 | GET /api/health, no auth | 200, `ok:true`, version matches Cargo.toml |
| S2 | GET /api/auth/status | 200; `configured`/`authenticated` fields present |
| S3 | GET /api/desk without token | Rejected (401/403), not served |
| S4 | GET /api/desk with operator token | 200 |
| S5 | GET /api/agents, /api/runtimes | 200; fake Copilot runtime + writer agent present after onboarding |
| S6 | POST /api/tasks (fake writer mission) | Task reaches done with the exact requested MCP report |
| S7 | Human task and completion | The run awaits the matching human task, saves the exact result and completes. |
| S8 | Workflow gate decision | Approval completes the gate and the downstream mission reports its exact result. |
| S9 | GET /api/approvals | 200 (list; may be empty) |
| S10 | GET /api/marketplace + activate, deactivate and remove | Activation attaches the skill to the writer. Deactivation detaches it while keeping the library entry. Removal deletes the entry. |
| S11 | POST /api/schedules + run_now | 200; a session is created for the schedule |
| S12 | GET /api/settings | HTTP 200 and the read-only trust policy match the grant scope and action kinds. |
| S13 | GET /api/sessions/{id}/stream (SSE) | Returns `event:`/`data:` frames within 6 s |
| S14 | Relay direct: GET /relay/v1/health without key → 401; with key → 200; POST /relay/v1/worktrees with key → 200, without → 401, bad repo → 400 | Exact status codes. The 200 case MUST use a real git repo (`gate/.state/repo-smoke`, created by the gate): since B1 the endpoint runs real git worktree ops, so a non-repo path correctly 400s. |
| S15 | Relay mission via main (relay-writer agent) | Session returns to idle with a nonempty file named by the brief on the relay side |
| S16 | IPv6 single-socket bind (`krino serve --bind ::1`) | /api/health on [::1] 200; 127.0.0.1 refused |
| S17 | Plain HTTP listener | The listener rejects the TLS handshake with a protocol error, then answers HTTP health. |
| S17b | Dedicated `--tls` listener | A TLS handshake succeeds and HTTPS health returns `ok:true`. The disposable listener uses a self-signed certificate. |

## 3. Battle (gate_api.py, `battle` phase)

| ID | Check | Criterion |
|---|---|---|
| B1 | Five concurrent fake missions | All five report their distinct expected results within 120 seconds. |
| B2 | Held/aborted run: start a slow fake mission (`FAKE:` sleep script), POST /api/sessions/{id}/stop, then observe | Session leaves `running` within 30 s of stop; no orphan fake_agent process remains |
| B3 | First-line relay prompt | The relay writes the file named in the brief. |
| B4 | Missing relay deliverable | The task stays active, its session requests attention and an error identifies the missing file. |
| B5 | Rule threshold | Three runs require human approval. The fourth completes automatically under the rule. |
| B6 | Independent reviewer | The writer produces the work. The analyst receives the run-specific review task. Its plain report leaves the gate open. |
| B7 | Actionable gate cards | Each of the three pending operator decisions has exactly one card with the matching decision ID. |
| B8 | Live provider error reporting | The offline gate records a skip. Rust tests cover simulated ACP and OpenCode stream errors separately. |

## 4. Stress (gate_api.py, `stress` phase)

| ID | Check | Criterion |
|---|---|---|
| T1 | Ten sequential fake missions | Each reports its exact result. The final desk GET takes under two seconds. |
| T2 | Stop a hanging relay session | Observe a live child first, then verify the child is gone after 30 seconds. |
| T3 | Stop a sleeping fake agent after 10 seconds | The observed process exits and the server still reports healthy. |
| T4 | Stop three hanging relay sessions | Observe three concurrent children, three successful stops, no remaining children and a healthy relay. |

## 5. Container (`gate/Dockerfile`, `gate/docker-compose.yml`)

| ID | Check | Criterion |
|---|---|---|
| K1 | `docker build` (or `podman build`) from `gate/Dockerfile` | Image builds from a clean checkout of this branch |
| K2 | Run the smoke client inside the Krino container | All S1–S17b checks pass, including a real relay workspace and the separate TLS listener |
| K3 | Tear down the unique Compose project with volumes | The teardown command succeeds even when a check failed |

Run `gate/docker-run.sh` with Docker or Podman and Compose. It writes
`gate/gate_results_container.json` when the smoke client produces results.
The two containers share loopback and a disposable test volume. No host ports
are published. A missing runtime returns 3 (SKIP). A failed build, missing
result, failed probe or failed teardown returns a nonzero status.

## 6. Coverage (`gate/coverage.sh`)

Honest measurement only: `cargo llvm-cov` if installable, else
`cargo-tarpaulin`, else a plain statement of what was measured instead
(cargo test counts per binary + line counts). No number is invented and no
target (e.g. 100%) is chased. See `gate/GATE_REPORT.md` for the real number.
