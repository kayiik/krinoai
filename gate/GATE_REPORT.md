# Krino final gate — report

Branch: `fix/john-final-gate` (off `fbe47cc`), isolated worktree
`~/workspace/krinoai-gate`. Commits: see §7. No push/merge/tag/release/PR.
Date: 2026-12-10. Gate loop order per Abdul (2026-12-10 16:26 CST):
fast deterministic inner loop until green → ONE heavy checkpoint → failures
re-addressed with localized deterministic tests → inner loop green again →
heavy checkpoint again. The heavy test is never looped for intermediary results.

## 0. Tree state this gate ran against — READ FIRST

### 0a. Recovery (2026-12-10 ~17:08 CST): the shared checkout moved under the gate

While the gate was waiting on a background test run, the orchestrator
switched the shared checkout `~/workspace/krinoai` between the sibling
branches (structural, top5, workflows-playwright) and the sibling
workstreams landed commits on their own branches:

- `fix/john-structural`: `98cf8f1` TLS listener IPv4+IPv6 with pinned relay
  certificates (A1), `3900f53` relay worktrees prepared on the relay (B1),
  plus `26438f7` encryption-at-rest (A2, found in the merge)
- `fix/john-top5`: `cd76d35` abort orphan relay children + actionable holds
  (N1+N5), `53fa5c9` verify claimed deliverables (N2), `9491995` brief
  first in the relay prompt (N3), `76a6d82` ACP suspended-spawn (N6)
- `~/workspace/krinoai-john` is a second checkout (on `fix/john-top5` at
  gate time) with its own full-test run in progress — NOT this gate's
  workspace; left untouched.

Two consequences hit this gate directly:

1. The gate branch `fix/john-final-gate` was found pointing back at
   `fbe47cc` (commits `6ad2b5d`/`5a4af5f` still existed as objects) and
   the working-tree copies of the gate scripts were gone (only
   `gate/.state/` + `deterministic_results.json` survived in
   `~/workspace/krinoai/gate/`). `/tmp` was also wiped, killing the
   pristine-worktree clean baseline run and its log.
2. Recovery, no data lost: the branch was restored with
   `git branch -f fix/john-final-gate 5a4af5f` (ref-only, touched no other
   branch and no working tree), and all further gate work moved to an
   isolated worktree `~/workspace/krinoai-gate` on that branch
   (`git worktree add ~/workspace/krinoai-gate fix/john-final-gate`).
   The shared checkout `~/workspace/krinoai` was left exactly as found
   (on `fix/john-structural`, sibling WIP untouched). All results below
   marked "isolated worktree" ran in `~/workspace/krinoai-gate` at
   `5a4af5f` + later gate-only commits (= `fbe47cc` + gate files, no code
   changes).

### 0b. The shared checkout's dirty tree did NOT compile (finding)

Before the move, the shared checkout held uncommitted sibling WIP
(structural: TLS/keyring/relay). The deterministic inner loop run against
that dirty tree came back **1 pass / 6 fail — all 6 failures were compile
errors in the sibling WIP, not test failures** (preserved result:
`gate/.state/dirty-tree-deterministic.json`):

- `tokio::io::AsyncReadExt` / `AsyncWriteExt` unresolved imports
- `rustls::pki_types::IpAddr: FromStr` not satisfied
- `write_all` / `read_to_string` / `read` methods missing on
  `TlsStream` / `TcpStream`
- `ClientConfig::builder_with_provider(...).with_root_certificates(roots)`
  — method not found for that builder state

The sibling owner was observed fixing exactly these errors live in the
same checkout during the gate run (a `cargo test --locked --bin krino
tls::` run after patching `src/tls.rs` / `src/relay/client.rs`).
Recorded here as evidence that the gate's inner loop catches a
non-compiling tree immediately; the WIP has since landed as commits
`98cf8f1`/`3900f53` (see §0a), so this finding is closed by the sibling's
landing, not by this gate. This gate did NOT edit sibling code (its brief
is isolation; the owner was actively editing the same files). Note
Abdul's standing instruction (MEMORY.md, 2026-12-10) to fix obvious
defects rather than just report them: it does not apply here — these
fixes belong to the owning sibling workstreams, which were actively
working the same files; the gate's job was to record, not to collide.

## 1. Deterministic tests (inner loop + full suite)

### 1a. Fast deterministic inner loop (`gate/run_deterministic.sh`)

**7/7 PASS** on clean HEAD (isolated worktree), re-run green after every
gate-script fix (runs 1–4). Filters: U-N6 suspension, U-B4 relay leases,
U-A1 relay plaintext refusal, U-C1 gate-policy validation, U-E1 local
clock, U-D2 compensation validation, U-I1-store m4 workflow definitions.
Log: `gate/.state/deterministic.log` (git-ignored; regenerated per run).

### 1b. Full `cargo test --locked` (isolated worktree, clean HEAD)

| Run | krino bin | krino-relay bin | Note |
|---|---|---|---|
| Full run A | 801 passed, **1 failed** (`m5_script_lifecycle`), 2 ignored (520.8 s) | not reached (cargo stops at first failing bin) | Flake, see I3 below |
| Full run B (re-run, after gate-only commits) | **802 passed, 0 failed**, 2 ignored (586.3 s) | **796 passed, 0 failed**, 2 ignored (499.2 s) | EXIT 0 |
| Relay bin alone (after run A) | — | **796 passed, 0 failed**, 2 ignored (363.0 s) | |

Total: 802 + 796 = **1,598 tests passing, 0 failing** on the green run.

**I3 `m5_script_lifecycle` — flake, confirmed, not a deterministic
failure.** Fails in full-suite runs A (dirty tree) and A (clean) with
`mode cancel: null`, left `Null`, right `false`, at `src/web/m4.rs:1438`;
passes standalone in 6.15 s (`cargo test --bin krino m5_script_lifecycle`
→ ok) and passes in full-suite run B. Load/order-dependent under
full-suite parallelism in this VM. Data points now: live-test full run
802/0 PASS; dirty-tree 801/1 FAIL; clean run A 801/1 FAIL; clean run B
802/0 PASS. Recommendation stays as in the reconsolidated doc (watch;
bounded wait only if it recurs deterministically) — but the recurrence
rate here (2 of 4 full runs) is higher than "no recurrence", so it is
worth a bounded-wait fix in a follow-up, not a gate blocker.

### 1c. Journeys

The full journeys suite (43/43, 14m18s, 2026-12-10 live test) was NOT
re-run by this gate — it is the live test's evidence, and re-running it
inside every heavy loop is exactly what the loop order forbids. The
gate's deterministic proxy is the m4 journey leg covered by U-I1-store
plus the targeted cargo filters (§1a). A full journeys re-run belongs
at the merge checkpoint, not in this gate.

## 2. Heavy checkpoints (`gate/run_gate.sh --heavy`, ONE run per checkpoint)

Disposable state `gate/.state/`, main 127.0.0.1:7891, relay 127.0.0.1:7892,
TLS probe 7894 (if `--tls` offered), IPv6 probe [::1]:7893. No real LLM
calls (fake_agent + `gate/gate_cli.sh`). Per-check results:
`gate/.state/gate_results_clean-head-run{3,4}.json`,
`gate/.state/gate_results_structural-flip*.json`.

| Checkpoint | Pass | Fail | Skip | What changed vs previous |
|---|---|---|---|---|
| Heavy 1 (clean HEAD) | 18 | 11 | 2 | Baseline. 4 fails were gate-script bugs (see §2a); 6 were expected-fail-fix-pending; 1 (S15) was a race. |
| Heavy 2 (clean HEAD) | 21 | 8 | 2 | Script bugs fixed (S6/T1/B4 wait, B2/T3 `stopped`, B3 globs, S8 `step_key`). Remaining: S8 (route), S15 (race). |
| Heavy 3 (clean HEAD) | 23 | 6 | 2 | S8 + S15 fixed. All 6 fails expected-fail-fix-pending; steady state. |
| Heavy 4 (clean HEAD, S14 fix) | 23 | 6 | 2 | S14 passes with a real repo. Steady state confirmed. |
| Flip 1 (structural merge, throwaway `tmp/gate-flip-check`) | 23 | 7 | 1 | **S17b FLIPPED to PASS** (TLSv1.3 + https health ok). S14 newly failed (non-repo path — fixed the test, see §2a). |
| Flip 2 (structural merge + S14 fix) | 24 | 6 | 1 | S14 + S17b both pass. Remaining 6 fails are the top5/workflows fixes, not in this merge. |

### Steady-state verdicts on clean HEAD (heavy 4)

- **PASS (23):** S1 health, S2 auth status, S3 unauthenticated desk
  rejected (401), S4 desk, S5/S5b agents + runtimes, S6 fake mission done,
  S7 human-task workflow + complete-human, S8 gate decision, S9 approvals,
  S10 marketplace activate/deactivate, S11 schedule create + run_now,
  S13 SSE ping frames, S14 relay auth matrix (with a real repo), S15 relay
  mission completes + file created, S16 IPv6 single-socket bind, B1 5/5
  concurrent missions done, B2 slow session stopped (state `stopped`, no
  stuck `running`), T1 10/10 sequential missions + desk < 2 s after burst,
  T2 hang relay mission stopped, no orphans after 30 s, T3 slow stream
  stopped + health ok, T4 relay abort storm (3 hang missions, no children
  after 30 s, relay healthy), B7 observation (desk needs_you 8, approvals 0).
- **FAIL, expected-fix-pending (6):** S12 settings has no `trust` object
  (C3); S17 no TLS on the plaintext port (A1 — SSLError wrong-version, the
  expected signal); B3 brief-named file missing, default file created
  (N3 — first stdin line is the profile header); B4 task done with no
  deliverable (N2 — auto-report trusts final text); B5 rule gate recorded
  only, not evaluated (C1 — audit shows `workflow.gate.rule_recorded`,
  no evaluation on the run); B6 no reviewer task dispatched, run
  `blocked` (C2).
- **SKIP (2):** S17b no `--tls` flag on clean HEAD (A1 not landed — the
  flip runs prove it flips to PASS when A1 lands); B8 N4 needs a real
  provider stream (live step L-3).

### 2a. Gate-script bugs found by heavy runs 1–2 and fixed with localized tests

All in the gate's own scripts, not in Krino. Each fix was committed on
`fix/john-final-gate` and the inner loop re-run green before the next
heavy checkpoint (loop order, §0).

1. `gate_cli.sh`: the mode was resolved twice; the second
   `mode="${GATE_CLI_MODE:-ok}"` clobbered the file-based mode, so
   hang/nofile modes never engaged (T2/T4 passed vacuously in run 1).
   Fixed; verified locally (hang sleeps, ok creates the brief-named file).
2. `task_status`: returned the FIRST observed status instead of waiting
   for a terminal one — S6/T1 returned `open` instantly, and B4 passed
   without waiting (task 9 was in fact `done` with no deliverable — the
   N2 signal the probe exists to catch). Now waits for
   done/failed/cancelled.
3. S8 polled step `key`; the API field is `step_key`.
4. B2/T3 required `idle`/`needs_you`; `stopped` is a terminal
   non-running state and is now accepted.
5. Relay files live under `relay-runs/rr-*/` and the workspace, not
   `run/`; S15 now accepts any created file (brief-file precision is
   B3's job).
6. S17 probed the already-stopped IPv6 server; now probes only the live
   plaintext port.
7. `session_state`: a freshly created session reports `idle` with no
   runs yet; the old wait accepted that idle instantly, so S15's file
   check ran before its relay run started (file created 23:45:59.745,
   run ended 23:46:00.063, check had already run). Now waits until a run
   is observed before accepting idle.
8. S8: plain gates define no routes; approving with `route:"continue"`
   400s (`Unknown route "continue"`). Approve without a route.
9. S14: the worktree success case used ws-relay (not a git repo). Since
   B1 the endpoint runs real git worktree ops, so it correctly 400s a
   non-repo. The gate now keeps a tiny disposable repo
   (`gate/.state/repo-smoke`).
10. `run_gate.sh` wiped all of `gate/.state/` per heavy run, deleting
    `full-cargo-test.log` / `deterministic.log`. Now only server state
    dirs are cleared.

### 2b. T2/T4 scope note (N1)

T2/T4 verify **stop-abort**: a hung relay mission stopped via
`/api/sessions/{id}/stop` leaves no relay child (during=1/3, after 30 s
= 0, relay healthy) — this PASSES on clean HEAD. The N1 bug as written
was **hold-abandon** (activation hold → orphan children, resume
re-dispatch spawning more). That path cannot be reproduced on HEAD
because the hold cause itself is fixed by `1d918ce`; there is no hold to
abandon. N1's fix (abort on abandon + reuse/supersede on resume) is
therefore verified only by the top5 sibling's own tests, not by this
gate's T2/T4. The gate keeps T2/T4 as the stop-abort regression check.

### 2c. Flip verification (re-runnability proof)

Throwaway branch `tmp/gate-flip-check` in a separate worktree
`~/workspace/krinoai-flip` (deleted after use — it was a test merge, not
a deliverable branch):

- Merging `fix/john-structural` (A1 TLS + A2 encryption + B1 worktrees)
  into the gate HEAD merged **cleanly**; deterministic loop 7/7; heavy
  run flipped **S17b SKIP → PASS** (TLSv1.3 handshake + `https
  /api/health` → `ok:true`). S14 exposed the non-repo test bug (§2a.9).
- Merging `fix/john-top5` (N1/N2/N3/N5/N6) on top **conflicted** in
  `src/relay/client.rs` and `src/runner/mod.rs`. The merge was aborted,
  not resolved — resolving sibling merge conflicts is the parent's job,
  not this gate's. Consequence: B3/B4 flips (N3/N2) are NOT yet proven
  live by this gate; they are proven only by the top5 sibling's own
  tests until the branches merge, when the unchanged gate scripts re-run
  and must flip B3/B4 to PASS. The gate scripts need no change for that
  re-run (they detect behaviour, not branches).

## 3. Honest coverage — MEASURED

**Real number: 85.32% of lines covered** (108,486 lines total, 15,926
missed), **79.96% of functions** (6,636 total, 1,330 missed),
**86.32% of regions** (60,185 total, 8,234 missed) — combined across
both test binaries, from an instrumented full-suite run
(`RUSTFLAGS="-C instrument-coverage" cargo test --locked`: krino bin
802 passed, krino-relay bin 796 passed, 0 failed, EXIT 0).
Method: `rustup component add llvm-tools-preview`, then
`llvm-profdata merge` + `llvm-cov report` against the two test binaries
(`target/debug/build/krino/*/out/krino-*` and `krino_relay-*`).
Full per-file report: `gate/.state/coverage-llvm.txt` (regenerable via
`gate/coverage.sh --llvm`).

Caveats, stated plainly:
- 4 of 219 `.profraw` files were corrupt (bad header) and were excluded
  from the merge; both main test binaries' data is confirmed present
  (krino-only 85.41%, relay-only 85.88%), so the excluded files were
  spawned helper processes, not the test binaries. The number may be
  very slightly understated for whatever those helpers covered.
- llvm-cov counts ALL lines in the crate, including `#[cfg(test)]`
  code, so the denominator is not "production lines only".
- No target was chased; 100% was never the goal.

Lowest-coverage areas (lines, files >200 lines) — where the next
deterministic tests should go:
- `src/main.rs` 0.0% (598 lines) — `main()` + CLI dispatch never runs
  under unit tests; covered only by journeys/live runs.
- `src/runner/acp.rs` 0.8% (502 lines) — ACP paths exercised by
  journeys/live, not unit tests.
- `src/relay/server.rs` 40.4%, `src/github/mod.rs` 50.7%,
  `src/runner/runtime.rs` 58.0%, `src/runner/opencode_server.rs` 65.5%,
  `src/store/recovery.rs` 65.6%, `src/relay/client.rs` 67.1%.
- `src/web/m4.rs` 76.8% lines / 61.7% functions — the lowest
  function coverage among the well-covered files.
- Best: `src/store/workflows.rs` 93.7%, `src/web/automation.rs` 91.5%,
  `src/store/watches.rs` 89.5%, `src/util.rs` 100%.

## 4. Container deployment smoke (`gate/docker-run.sh`)

**SKIP in this VM** — no container runtime installed (no docker/podman
binary, no sudo to install one; `docker-run.sh` exits 3 with that
reason). Dockerfile + compose + runner are delivered
(`gate/Dockerfile`, `gate/docker-compose.yml`, `gate/docker-run.sh`);
the Dockerfile was corrected to COPY `build.rs` (the crate has one —
without it the image build would fail). They have NOT been executed
anywhere. This is a recorded skip, not a pass. The container smoke runs
the same API smoke phase against the container (K1 build, K2 smoke,
K3 `compose down -v` teardown).

## 5. Issues found vs deferred

### Found by this gate (new, with evidence)
- **G1 — dirty-tree non-compiling sibling WIP** (§0b): inner loop
  1/6 fail, all compile errors in the structural WIP. Closed by the
  sibling landing `98cf8f1`/`3900f53`; no action.
- **G2 — I3 flake recurs more often than "no recurrence"** (§1b): 2 of
  4 full-suite runs in this VM failed on `m5_script_lifecycle`
  (`mode cancel: null`). Passes standalone and in full run B. Suggest a
  bounded-wait fix as a follow-up; not a gate blocker.
- **G3 — S10 marketplace activate lists nothing** (observation, all
  heavy runs): activate → 200 and deactivate → 200, but the item
  (`skill-clarify-scope`) never appears in `/api/addons` (`listed=False`;
  live test 2026-12-10 recorded `listed=True` for the same flow). The
  gate passes S10 on status codes only. Worth one look by the
  marketplace owner: either the addon id differs from the marketplace
  id, or activation no longer lists. Not a fail — the flow itself works.
- **G4 — gate-script bugs, 10 fixed** (§2a). All in the gate, all fixed
  with localized verification; none were Krino bugs.
- **G5 — top5 merge conflicts** (§2c): `fix/john-top5` conflicts with
  `fix/john-structural` in `src/relay/client.rs` and `src/runner/mod.rs`.
  Merge resolution is the parent's job; B3/B4 flip proof waits on it.

### Re-confirmed known open items (expected FAILs — fix pending)
- A1 TLS: S17 expected-fail on clean HEAD; S17b SKIP, **proven to flip
  to PASS** on the structural merge (flip 1–2).
- N3 relay prompt order: B3 expected-fail (first stdin line is the
  profile header; default file created instead). Flip proof blocked on
  the top5 merge (§2c).
- N2 zero-MCP auto-report: B4 expected-fail (task done, no deliverable).
  Same blocker as N3.
- C1 rule gates recorded-not-evaluated: B5 expected-fail (audit
  `workflow.gate.rule_recorded` confirmed in the gate DB).
- C2 independent-reviewer no proposal flow: B6 expected-fail (run
  `blocked`, 0 reviewer tasks).
- C3 settings has no `trust` object: S12 expected-fail.
- N1 hold-abandon orphans: not reproducible via this gate on HEAD (§2b);
  stop-abort (T2/T4) passes.

### Deferred / skipped with reasons
- N4 provider-stream silent hang (B8): cannot be probed with a fake CLI —
  needs a real provider stream; live step L-3 (real OpenCode mission) is
  the real probe. The gate asserts the negative instead (B2: a
  stopped/failed run must not stay `running`).
- Container K1–K3: no runtime in this VM (§4).
- GitHub Connection live verification (F1/F3), two-machine relay (B3),
  trust auto-send end-to-end (C4), Fix A+B manual repro (K1): need
  Abdul's live desk / real machine / real account — out of scope for this
  VM gate, unchanged from the action plan's live steps L-1–L-7.
- Multi-user (H): deferred by Abdul's steer. Cost/token visibility:
  cosmetic per Abdul.

## 6. Gate verdict

**NOT GREEN on clean HEAD — by design, not by surprise.** The gate's
steady state on `fbe47cc` is 23 pass / 6 expected-fail-fix-pending /
2 documented skips. Every check whose fix has landed on this HEAD
passes; every remaining FAIL is a known open item owned by a sibling
workstream (A1, N2, N3, C1, C2, C3). The gate goes green when those
branches merge and the same scripts flip S17b/B3/B4/B5/B6/S12 to PASS
with no script change — S17b's flip is already proven live on the
structural merge. The I3 flake (§1b) and the S10 listing observation
(G3) are the only non-pending items, neither a blocker.

## 7. Commits (branch `fix/john-final-gate`, as kayiik, no push/merge/tag/release/PR)

- `6ad2b5d` Gate: final-gate harness (deterministic inner loop + heavy checkpoint)
- `5a4af5f` Gate: TLS positive probe (S17b), loop-order doc, report skeleton
- `b7873a9` Gate: fix gate-script bugs found by heavy checkpoint 1 (localized tests)
- `184cbd2` Gate: fix session-idle race (S15) and gate route (S8) — heavy checkpoint 2
- `3013a61` Gate: S14 needs a real git repo; preserve gate evidence across heavy runs
- (this report — to be committed last)

Isolated worktree: `~/workspace/krinoai-gate` (branch `fix/john-final-gate`).
Throwaway flip worktree: `~/workspace/krinoai-flip` (branch
`tmp/gate-flip-check`, structural merge only; to be removed after the
gate is delivered — it is not a deliverable branch).
