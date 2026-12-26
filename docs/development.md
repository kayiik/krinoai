# Development and Testing

## Building from source

Requirements: Rust 1.100+ (`Cargo.toml` uses Rust 2021 edition), Git, and Python 3.10+ for
integration test scripts.

```powershell
# Build debug binary and test-double examples
cargo build --locked --bins --examples

# Build release binary
cargo build --release --locked --bin krino

# Lint with Clippy
cargo clippy --locked --all-targets -- -D warnings
```

`build.rs` embeds `ui/index.html`, `ui/app.js`, `ui/style.css`, and `ui/modules/*.js` into the
binary via `include_str!`.

## Working on the web UI

You do not need to recompile Rust while editing files under `ui/`:

1. **Live disk serving:** set `KRINO_UI_DIR` to your `ui` folder before running `krino serve`:
   ```powershell
   $env:KRINO_UI_DIR = (Resolve-Path .\ui).Path
   .\target\debug\krino.exe serve --open
   ```
   Krino reads `ui/` from disk on every request.
2. **Offline mock mode (`?mock=1`):** open `http://127.0.0.1:7878/?mock=1` to render the full desk
   from `ui/dev/mock-*.json` (`mock-desk.json`, `mock-session.json`, `mock-agents.json`,
   `mock-addons.json`, `mock-automation.json`, `mock-workflows.json`) without launching any agents.

## Test suites

### 1. Rust unit tests (offline)

```powershell
cargo test --locked
```

Covers the SQLite store, migrations, audit chain, MCP tool handlers, add-on import/validation,
profile generation, scheduling/DST clock rules, workflow DAGs, approvals, watches, and worktrees.

### 2. Copy lint & packaging checks (offline)

```powershell
python tests\copy_lint.py
python tests\package.py
```

- `tests/copy_lint.py` scans `ui/index.html`, `ui/modules/*.js`, and Inbox label strings in
  `src/store/desk.rs` to keep internal technical jargon out of ordinary operator-facing copy.
- `tests/package.py` verifies `scripts/package.ps1` staging, path sanitization, and offline build
  hygiene.

### 3. Fake-agent contract & offline E2E journeys (offline)

```powershell
cargo build --locked --bins --examples
python tests\mock_krino.py selftest --fake target\debug\examples\fake_agent.exe
python tests\journeys.py --krino target\debug\krino.exe --fake target\debug\examples\fake_agent.exe
```

`examples/fake_agent.rs` implements the same CLI flags, JSONL output, and MCP contract as Copilot
CLI so full multi-turn missions, delegation, approvals, workflows, routines, and queues can be
tested deterministically without spending model requests. Use `--only <name1,name2>` or `--list` on
`tests/journeys.py` to run targeted scenarios.

### 4. Playwright DOM suites (offline UI, requires Playwright + Chromium)

```powershell
python -m unittest tests\dom_workbench.py
python -m unittest tests\dom_studio.py
```

Serves real `ui/` assets in headless Chromium against stubbed `/api/*` handlers to verify Inbox
triage, composer interactions, naming/accent customization, and accessibility details.

### 5. Live CLI checks (optional, spends real model requests)

Require an authenticated GitHub Copilot CLI (and optionally Agency):
- `tests/live_copilot.py` — basic end-to-end Copilot CLI mission + question round.
- `tests/live_agents.py` — Writer, Coder, and Krino assistant live checks.
- `tests/live_teams.py` — multi-agent team delegation, mail, and shared memory.
- `tests/live_automation.py` — routines, standing queues, and native process cleanup.
- `tests/live_workflows.py` — workflow DAGs, approvals, watches, and directory grant isolation.

### 6. Live GitHub Projects writeback retry (opt-in)

To show a transient writeback failure being retried against real GitHub without rerunning the work:

1. Start Krino with `KRINO_FAULT_WRITEBACK_FAILS=1` set (the value is the number of attempts to fail; it is read once at startup).
2. Accept a task linked to a GitHub Projects item and sync it.
3. The first attempt fails before any GitHub request. The log shows `krino: injected writeback fault (KRINO_FAULT_WRITEBACK_FAILS)`, and the task shows "GitHub update pending (retrying)".
4. After the first backoff (60 seconds), the next attempt saves the result. The task is not rerun.
5. Unset the variable and restart before any other use. Never set it outside testing.

## Packaging and releases

- **Installers (`scripts/install.ps1`, `scripts/install.sh`):**
  - Download the matching GitHub Release archive, verify its SHA-256 against `SHA256SUMS.txt` when
    available, and install `krino` onto `PATH`.
  - Both support local offline testing and air-gapped installation via `-Archive <path>`
    (`scripts/install.ps1`) or `KRINO_ARCHIVE=<path>` (`scripts/install.sh`).
- **Windows ZIP + SHA-256:**
  ```powershell
  .\scripts\package.ps1          # builds release krino.exe and writes dist\krino-<version>-windows-x64.zip
  .\scripts\package.ps1 -SkipBuild
  ```
- **Docker image:** `Dockerfile` builds a multi-stage `debian:bookworm-slim` image (compiling `src/`,
  `ui/`, `assets/`, and `packs/`) with `/data` as its volume and
  `krino serve --state /data --port 7878` as its default command.
- **GitHub Actions (`.github/workflows/release.yml`)** builds Windows (x86_64), macOS
  (arm64 and x86_64) and Linux (x86_64) archives. Manual dispatch is a read-only
  rehearsal. Download the candidate archives from the run artifacts. Only a pushed
  version tag matching Cargo.toml publishes archives and SHA256SUMS.txt. The
  multi-architecture Docker push waits for the release. Prereleases leave
  the stable Docker tag unchanged.
- **Platform test matrix:** [`platform-test-matrix.md`](platform-test-matrix.md)
  maps Windows x64, Linux x64, macOS arm64/x64 and Docker amd64/arm64 to
  runners or explicit gaps, with offline installer fixtures, clean-state
  onboarding and populated-snapshot procedures. Verify offline with
  `python3 tests/platform_matrix.py`.

### Release checklist

1. Run the suites above on the candidate commit.
2. Set the version in `Cargo.toml` and `Cargo.lock`. Rehearse with manual dispatch
   and test the downloaded artifacts before creating any tag.
3. Once approved, tag the verified commit `v<version>` and push the tag.
4. Verify `SHA256SUMS.txt` and install the archive on a clean machine (the one-line installer
   exercises the same path users take).
5. Authenticode-sign the Windows binary when a certificate is available. Until then, the unsigned
   binary plus the logon task can be flagged as `Behavior:Win32/Persistence.A!ml`; keep the Defender
   guidance in [`install.md`](install.md) current and submit the release binary to Microsoft as a
   false positive.
