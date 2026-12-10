# Krino final gate — report

Branch: `fix/john-final-gate` (off `fbe47cc`), commits: see §7.
Date: 2026-12-10. Gate loop order per Abdul (2026-12-10 16:26 CST):
fast deterministic inner loop until green → ONE heavy checkpoint → failures
re-addressed with localized deterministic tests → inner loop green again →
heavy checkpoint again. The heavy test is never looped for intermediary results.

## 0. Tree state this gate ran against — READ FIRST

The shared checkout `~/workspace/krinoai` contains **uncommitted sibling
work-in-progress** on top of `fbe47cc` (structural workstream: TLS via
rustls/rcgen, keyring encryption-at-rest, relay client/machine changes).
Files (from `git diff --stat` at gate time, 488 insertions, 46 deletions):

- `Cargo.toml` (rustls, tokio-rustls, socket2, rcgen, rustls-pemfile, keyring)
- `src/main.rs`, `src/relay_main.rs`, `src/relay/client.rs`,
  `src/relay/machines.rs`, `src/relay/server.rs`, `src/runner/acp.rs`,
  `src/runner/mod.rs`, `src/runner/opencode_server.rs`, `src/store/mod.rs`
  (+ a new `src/tls` module referenced by the diff)

This gate committed **only** `gate/` + `.gitignore` (commit `6ad2b5d`).
The sibling files were NOT committed, touched, or reviewed by this gate.

Consequences, recorded honestly:

- The **clean-HEAD baseline** is measured separately in a pristine worktree
  (`git worktree add /tmp/krino-gate-clean fbe47cc`): full `cargo test
  --locked` there. See §1.
- The **deterministic inner loop + heavy checkpoint** in §2–§4 ran in the
  main checkout, i.e. against `fbe47cc` **plus the sibling WIP above**.
  Where a check's outcome differs from clean HEAD because of the WIP
  (notably S17b TLS), the report says so. The gate scripts themselves
  detect capabilities (e.g. `--tls` in `serve --help`) rather than
  hard-coding a branch, so they re-run unchanged after the siblings merge.

## 1. Deterministic tests (inner loop + full suite)

### 1a. Clean-HEAD baseline (pristine worktree, `fbe47cc`)

| Suite | Result |
|---|---|
| Full `cargo test --locked` (krino bin) | TBD — running in `/tmp/krino-gate-clean`, log `/tmp/gate-cargo-test-clean.log` |

### 1b. Dirty-tree full run (fbe47cc + sibling WIP, before the gate)

| Suite | Result |
|---|---|
| Full `cargo test --locked` (krino bin) | **801 passed, 1 failed, 2 ignored** (334.9 s). The 1 failure is `web::m4::tests::m5_script_lifecycle` — assertion `mode cancel: null`, left `Null`, right `false`, at `src/web/m4.rs:1438`. This is the known I3 load-timing flake (reconsolidated doc: "watch; no recurrence in the live-test runs") recurring here. Whether the sibling WIP contributed is NOT established by this run — the clean-HEAD baseline (§1a) is the control. `krino-relay` bin was not reached (cargo stops on the krino-bin failure). |

### 1c. Fast deterministic inner loop (`gate/run_deterministic.sh`)

TBD — running (filters U-N6, U-B4, U-A1, U-C1, U-E1, U-D2, U-I1-store).
Result JSON: `gate/deterministic_results.json`, log: `gate/.state/deterministic.log`.

## 2. Heavy checkpoint (ONE run, `gate/run_gate.sh --heavy`)

TBD — runs after the inner loop is green. Disposable state
`gate/.state/`, main 127.0.0.1:7891, relay 127.0.0.1:7892, TLS probe 7894
(if `--tls` offered), IPv6 probe [::1]:7893. No real LLM calls
(fake_agent + `gate/gate_cli.sh`). Results: `gate/gate_results.json`.

## 3. Honest coverage

TBD — `gate/coverage.sh`. No coverage tool is installed in this VM
(no cargo-llvm-cov, no cargo-tarpaulin); the script reports that plainly
unless `--install` succeeds. No percentage is invented.

## 4. Container deployment smoke (`gate/docker-run.sh`)

**SKIP in this VM** — no container runtime installed (no docker/podman
binary, no sudo to install one). Dockerfile + compose + runner are
delivered (`gate/Dockerfile`, `gate/docker-compose.yml`,
`gate/docker-run.sh`) and the Dockerfile was corrected to COPY `build.rs`;
they have NOT been executed anywhere. This is a recorded skip, not a pass.

## 5. Issues found vs deferred

### Found by this gate (new, with evidence)
- TBD from heavy run.

### Known open items the gate re-confirms (expected FAILs — fix pending)
- A1 TLS: S17 expected-fail on clean HEAD; S17b SKIP on clean HEAD, PASS
  expected once the sibling TLS lands (detected via `--tls` flag).
- N3 relay prompt order: B3 expected-fail on HEAD (first stdin line is the
  profile header).
- N2 zero-MCP auto-report: B4 expected-fail on HEAD.
- C1 rule gates recorded-not-evaluated: B5 expected-fail on HEAD.
- C2 independent-reviewer no proposal flow: B6 expected-fail on HEAD.
- C3 settings has no `trust` object: S12 expected-fail on HEAD.
- N1 abandoned relay orphans: T2/T4 expected-fail on HEAD.
- I3 `m5_script_lifecycle` flake: recurred in the dirty-tree full run (§1b);
  clean-HEAD control pending (§1a).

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

TBD — the gate is GREEN only when: inner loop all-pass, full
deterministic suite passes on clean HEAD (modulo the I3 watch item, if it
does not recur on the control run), and the heavy checkpoint passes every
check whose fix has landed, with every remaining FAIL being a recorded
expected-fail-fix-pending item above. Until then: NOT GREEN, with the
failing items listed in §5.

## 7. Commits (branch `fix/john-final-gate`, as kayiik, no push/merge/tag/release/PR)

- TBD (list `git log` at delivery time)
