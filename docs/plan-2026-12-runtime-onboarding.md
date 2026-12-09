# Plan — Runtime model, onboarding, and access (2026-12)

Status: implemented on `plan/runtime-onboarding` (v0.7.0); release tagging is
the remaining PR step.
Scope: `kayiik/krinoai` v0.5.0 → v0.7.0.
Author: session with the operator (`gafar`), 2026-12-08.

This document is the agreed plan after building and installing Krino 0.5.0 from
source on Windows 11 (Rust 1.100.1) and wiring it to Copilot CLI and OpenCode.

---

## 0. Decisions locked

| # | Decision |
|---|---|
| D-1 | `service install` must not leave a visible terminal. Register the logon task as **S4U** (non-interactive), not `InteractiveToken`. |
| D-2 | `Cargo.toml` declares `rust-version = "1.100"` (the code uses `Child::main_thread_handle`, stable in 1.100). |
| D-3 | Publish `v0.5.0` releases so the documented one-liner installer works. Authenticode signing is a distribution task, tracked separately. |
| D-4 | MCP operator keys become **per-client**: labelled, individually revocable, hashed at rest, attributed in the audit log. |
| D-5 | `krino wire` gains `--print` and `--client <path>`; worker access is no longer Copilot-only. |
| D-6 | Runtime model = **templates + instances** (option B). Drivers stay compiled; every runtime instance is a user-owned row; agents point at instance ids. |
| D-7 | **No managed installs.** Krino detects, reports and links to the fix. It never downloads CLIs, never edits PATH, never manages versions. |
| D-8 | **No credential capture.** Provider/auth setup stays with the CLI (`opencode auth login`, `copilot login`); Krino shows the command and offers Rescan. |
| D-9 | Onboarding creates the **Assistant always**, starter agents (Coder/Writer/Analyst) **only if ticked**. Every agent is bound to an explicit runtime instance at creation. |
| D-10 | No `opencode-cli` driver for now. ACP (`opencode-acp`) and `opencode-server` cover the need; the CLI transport can be added later as a template + harness without data changes. |
| D-11 | Steering semantics are documented: ACP/HTTP steer mid-run; Copilot "steer" = interrupt + resume. |

---

## 1. Goals and non-goals

### Goals

1. A fresh install never guesses: no agent exists without an explicitly chosen runtime.
2. A user with no CLI installed gets a clear, non-blocking path forward.
3. Any MCP-capable CLI can be given operator or worker access, and revoked alone.
4. `krino service install` produces a headless, restart-safe background desk.
5. Existing installs upgrade with zero data loss and no surprise UI.

### Non-goals

- Being a package manager (D-7).
- Storing provider credentials (D-8).
- Bundling Node/npm or any CLI runtime.
- Adding a fourth OpenCode transport (D-10).
- Multi-user or remote-desktop auth changes.

---

## 2. Invariants

These must hold after every milestone; each maps to a test.

| ID | Invariant | Where enforced |
|---|---|---|
| I-1 | The Assistant always exists and is never optional. | `store::assistant()`, onboarding transaction |
| I-2 | `agents.tool` always references an existing runtime instance, or the agent is blocked from running with an actionable error. | `resolve_agent`, session launch |
| I-3 | No starter agent is created without an explicit onboarding choice. | `ensure_assistant`, `settings.agent_seeding` |
| I-4 | A missing runtime never silently falls back to another CLI. | runner launch path |
| I-5 | Terminal state is reachable without any CLI being installed (desk usable, missions refused with reason). | onboarding + mission guard |
| I-6 | Upgrading an existing DB never reopens onboarding. | migration sets `onboarding_state = applied` when agents exist |
| I-7 | Removing a runtime that agents reference is refused unless agents are reassigned. | runtime delete |
| I-8 | An MCP key can be revoked without affecting other keys. | `mcp_keys` |
| I-9 | Steering a Copilot session is reported as interrupt+resume, not live injection. | capability payload + docs |

---

## 3. Workstream A — lifecycle and trust fixes

### A1. Minimum Rust version (D-2)

`Cargo.toml`:

```toml
[package]
rust-version = "1.100"
```

Why: on 1.99 the build fails with `E0658 use of unstable library feature
windows_process_extensions_main_thread_handle` at `src/runner/process.rs:156`
and `:355`. `cargo` then emits the MSRV error before compiling, which is far
clearer.

Acceptance: `cargo +1.99 build` fails with a clear MSRV message;
`cargo +1.100 build --locked` succeeds.

### A2. Headless service task (D-1)

`src/service.rs:27` writes Task Scheduler XML and creates it via
`schtasks /Create /XML`. Change the principal block:

```xml
<Principals>
  <Principal id="Author">
    <UserId>DOMAIN\user</UserId>
    <LogonType>S4U</LogonType>
    <RunLevel>LeastPrivilege</RunLevel>
  </Principal>
</Principals>
<Settings>
  <Hidden>true</Hidden>
  ...
</Settings>
```

Notes:

- `InteractiveToken` + a console binary is what produces the Windows Terminal
  window on Windows 11 (the console is delegated to `WindowsTerminal.exe`,
  class `CASCADIA_HOSTING_WINDOW_CLASS`). `Hidden=true` alone does **not** fix
  it while the logon type stays interactive.
- `schtasks` may require `/RU` to be consistent with the XML; test both
  `schtasks /Create /XML` and `schtasks /Change /TN Krino /RU <user>` paths.
- S4U means session 0: no interaction with the desktop. Consequences to
  document (see A6): no browser auto-open from the service, no visible terminal
  spawned by the desk, `krino chat` cannot open a window.

Acceptance:

- `krino service install` → task `LogonType=S4U`, task runs, `/api/health` 200.
- After install + logon cycle: `Get-Process krino` has no visible window; no
  `CASCADIA_HOSTING_WINDOW_CLASS` window with the binary path.
- `krino service stop|start|status` and `schtasks /End` still behave (no orphan
  process). Add a test that stops during a running session and asserts the job
  object kills the tree.

### A3. Ship releases (D-3)

`.github/workflows/release.yml` already builds Windows/macOS/Linux archives and
`SHA256SUMS.txt`. Tag `v0.5.0` after A1/A2 land (or tag `v0.5.1`).

Acceptance: `krino-windows-x86_64.zip` exists, checksum verifies, the README
one-liner installs on a clean Windows box, and the installed binary reports the
tagged version.

### A4. Distribution trust (D-3, deferred code)

- Sign the Windows binary (Azure Trusted Signing or an Authenticode cert).
- Until signed, document the Defender false positive:
  `Behavior:Win32/Persistence.A!ml` fires on unsigned binary + logon task with
  restart-on-failure. Include the exact exclusion commands in `docs/install.md`.
- Submit the binary to Microsoft as a false positive with each release.

### A5. `krino status` should describe the service

Today it only probes the TCP port. Add: task registered? running? last result?
Suggested output:

```
Desk: running on http://127.0.0.1:7878/
Service: installed (S4U), running
```

Acceptance: with the task stopped, status says `installed, not running` and does
not claim "not running (start it with krino serve)".

### A6. Docs: the order of operations

Document that auth must happen **before** `service install`, because S4U has no
desktop. `docs/install.md` gets a "first 10 minutes" sequence:

```
krino serve --open        # onboarding + auth in your session
krino service install     # hand over to the headless service
```

---

## 4. Workstream B — MCP access model

### B1. `mcp_keys` table (D-4)

Add to `SCHEMA` in `src/store/mod.rs` and bump `user_version` 7 → 8.

```sql
CREATE TABLE IF NOT EXISTS mcp_keys(
  id         TEXT PRIMARY KEY,
  label      TEXT NOT NULL,
  key_hash   TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL,
  last_used_at INTEGER,
  revoked_at INTEGER
);
CREATE UNIQUE INDEX IF NOT EXISTS mcp_keys_active_label
  ON mcp_keys(label COLLATE NOCASE) WHERE revoked_at IS NULL;
```

The uniqueness rule is a partial index, not a column constraint: a revoked label can be
reused, so `--label laptop-claude` keeps working after a rotation, while two *active*
keys can never share a label.

Migration rule (idempotent, inside `migrate()`):

```rust
// 7 -> 8: single operator key becomes a labelled row.
if user_version < 8 {
    if let Some(Some(hash)) = store.meta("operator_mcp_token_hash") {
        insert mcp_keys(id='k-default', label='default', key_hash=hash, created_at=now)
    }
    // keep the meta key readable for one release as a fallback
    user_version = 8
}
```

Constraints: max 20 active keys (bounds verification cost); `label` is
`[a-z0-9_-]{1,32}`, unique, case-insensitive.

### B2. `src/auth.rs`

```rust
pub fn generate_operator_mcp_key(store: &Store, label: &str) -> Result<(String, String)>; // (key, id)
pub fn verify_operator_mcp_key(store: &Store, presented: &str) -> Option<KeyId>;
pub fn list_operator_mcp_keys(store: &Store) -> Result<Vec<KeyInfo>>; // no hashes
pub fn revoke_operator_mcp_key(store: &Store, id_or_label: &str) -> Result<bool>;
```

Behaviour:

- Hash with SHA-256, compare with `app::same_secret` (constant time).
- Update `last_used_at` on successful verification, at most once per minute
  (avoid a write per MCP call).
- Fallback: if `mcp_keys` is empty and the legacy meta hash matches, accept and
  label it `default` (one release of grace; remove in 0.8).

### B3. CLI surface

```
krino mcp-key --label laptop-claude     # create; prints key once + snippet
krino mcp-key --list                    # id, label, created, last used
krino mcp-key --revoke laptop-claude    # by label or id
krino mcp-key --revoke-all              # explicit
```

Bare `krino mcp-key` keeps working as `--label default` when no keys exist, and
errors with a helpful message if keys already exist.

### B4. Attribution

`Bound::Operator` now carries the key id and label (`app.rs:11`). Attribution is recorded
at the MCP boundary: `mcp::call` writes `operator:<label>` / `mcp.api` for every non-GET
operator call. The web handlers still report actor `operator`, so a full per-key actor
inside every route is a later refactor — this keeps M1 small while making "which client
did that" answerable from the hash-chained audit log.

Acceptance: two keys, two clients; revoking one leaves the other working; the audit log
shows `operator:<label>` for mutations made through each key.

### B5. `krino wire` generalization (D-5)

`src/wire.rs`:

```
krino wire --print                     # token + paste-ready snippet, no writes
krino wire --client <path>             # write to an arbitrary MCP config file
krino wire --remove                    # unchanged: removes + revokes wired sessions
```

- `--print` must warn on stderr that the token is a credential.
- `--client` reuses the existing backup + JSON validation path
  (`mcp-config.json.krino-backup`).
- Keep Copilot as the default target (`~/.copilot/mcp-config.json`).

### B6. Docs and capability surface (D-11, I-9)

`docs/mcp-access.md`:

| Role | Minted by | Tools | Use |
|---|---|---|---|
| Operator | `krino mcp-key --label x` | `api` only | steer the desk |
| Worker | `krino wire` | `start_session`, delegate/update/report/claim/remember | join as a teammate |

Include ready snippets for Claude Code, Cursor, Codex, OpenCode, Copilot, plus
the raw JSON. State explicitly: live steering is ACP/server only; Copilot steer
interrupts and resumes the run.

---

## 5. Workstream C — runtime model (templates + instances)

### C.1 Stage 1 — driver resolver (no user-visible change)

The coupling is not the seeding; it is that **six non-test call sites compare
`agent.tool` to a literal driver id**:

| File | Line | Current behaviour |
|---|---|---|
| `runner/harness.rs` | 70–71 | picks harness by tool id |
| `runner/profile.rs` | 156, 171, 186 | `tool == "agency"` gates Agency plugin loading |
| `runner/profile.rs` | 266–267 | same, for addon ownership |
| `runner/runtime.rs` | 277–288 | resolves executable by tool id |
| `addons.rs` | 505, 603 | Agency import specifics |
| `store/agents.rs` | 608 | name-collision rule |

**The fallback already exists and must be split first.** `store/runtimes.rs:373`
defines:

```rust
/// Resolve a runtime by ID, falling back to synthesizing an ephemeral default for built-in
/// driver names (useful for unit tests that skip `ensure_builtins`).
pub fn runtime_or_builtin(&self, id: &str) -> Result<RuntimeRow>
```

That synthesis is exactly the silent fallback I-4 forbids, and its documented
purpose is tests. Split it:

- `Store::runtime(id)` stays as-is (errors with `No runtime {id}`).
- `runtime_or_builtin` becomes `#[cfg(test)]` only, or moves to a test helper.
- Production call sites use `runtime(id)` and map `NOT_FOUND` to
  `RUNTIME_MISSING` with an actionable message.

Changes:

1. Add a launch-time helper `Store::launch_runtime(id) -> Result<RuntimeRow>`
   that resolves the row and maps `NOT_FOUND` to `RUNTIME_MISSING` instead of
   falling back.
2. Replace every literal comparison with `runtime.driver`; profiles, harnesses
   and executable resolution receive the driver, never the runtime id.
3. Thread the driver into `profile_for`, profile building, and harness
   selection. `RuntimeRow` itself already reaches executable resolution and
   `driver_capabilities`.
4. Keep instance ids `copilot` and `agency` resolving exactly as today, so the
   existing DB, agents and tests are untouched.

Acceptance:

- Full suite green with no test edits.
- New test: a runtime row with `id = "copilot-work"`, `driver = "copilot"`
  launches with Copilot behaviour and Agency-only addons stay off.
- New test: agent pointing at a deleted runtime → `RUNTIME_MISSING`, no fallback.

### C.2 Stage 2 — instances at onboarding

1. `ensure_builtin_runtimes_in` no longer inserts `copilot`/`agency`.
   Existing DBs keep their rows; nothing is deleted.
2. `settings.default_tool` must reference an existing runtime id. Validate in
   `update_settings`.
3. Delete `main.rs:227`:

   ```rust
   let coder_tool = if settings.agency_path.is_some() || find_agency().is_some() { "agency" } else { "copilot" };
   ```

   Replace with the primary runtime chosen during onboarding.
4. `builtin` column: keep for ordering and compatibility, but it no longer
   implies anything. Document it as "seeded" only.
5. Runtime deletion: refuse with `RUNTIME_IN_USE` and list the agents; offer
   `?reassign=<runtime-id>` to move them in the same transaction.

Acceptance:

- Fresh DB: zero runtime rows until onboarding applies.
- Attempting to create an agent without a runtime id → 400 with a clear message.
- Deleting an in-use runtime → 409 `RUNTIME_IN_USE` with agent names.

---

## 6. Workstream D — onboarding wizard

### D.1 State and settings

Add to `Settings` (`store/mod.rs`):

```rust
onboarding_state: String,   // "pending" | "applied"
agent_seeding: String,      // "unseeded" | "assistant-only" | "starters"
onboarding_version: i64,    // 1
```

Defaults:

- Fresh DB: `pending` / `unseeded`.
- Migration: if `agents` table has any row, set `applied` and `starters`
  (existing installs must never see the wizard).
- If a DB is wiped, `pending` again.

### D.2 `ensure_builtins` split

Current: `ensure_builtins(coder_tool, assistant_root)` creates starters whenever
`agents == 0`, then the Assistant.

New:

```rust
pub fn ensure_assistant(&self, root: &Path) -> Result<()>;              // always
pub fn seed_starter(&self, spec: &StarterSpec, actor: &str) -> Result<()>; // onboarding only
#[cfg(test)] pub fn ensure_builtins(...) // unchanged helper, keeps the test suite honest
```

- `serve` calls `ensure_assistant` only.
- Onboarding `apply` calls `seed_starter` per selected card.
- Tests keep calling `ensure_builtins` so ~all existing fixtures stay valid;
  add new tests for the assistant-only path.

Note: `settings.default_agent` defaults to `"coder"`. `default_agent_in` already
falls back to the first non-builtin agent and then to `None`. Verify every
caller handles `None` and add a mission-creation guard that returns
`NO_WORKER_AGENT` with "add an agent or pick one for this mission".

### D.3 Scan endpoint

`GET /api/onboarding/scan` (operator-auth):

```json
{ "templates": [
  { "driver": "opencode-acp", "label": "OpenCode (local ACP)",
    "path": "C:\\Users\\x\\.local\\bin\\opencode.exe", "version": "1.2.3",
    "status": "ready", "recommended": "1.2.0",
    "auth": { "state": "unknown", "command": "opencode auth login" },
    "capabilities": { "live_steering": true, "discovers_models": false } }
] }
```

Rules:

- Read-only. No writes, no downloads, no PATH edits (D-7).
- `status`: `missing | outdated | ready` (reuse `opencode_status` semantics).
- `auth.state`: `ready | missing | unknown` — only claim `ready` with evidence;
  otherwise `unknown` and surface the login command.
- Reuse `detected()` (`web/mod.rs:588`) and extend it; do not duplicate probes.

### D.4 Apply endpoint

`POST /api/onboarding/apply` — one transaction, idempotent, `409` if already
applied.

```json
{
  "primary_runtime": { "template": "opencode-acp", "name": "OpenCode (local)",
                       "executable": "C:\\...\\opencode.exe", "config": {} },
  "starters": [
    { "template": "coder", "name": "Coder", "runtime": "opencode-local",
      "model": "tier:default", "permissions": "guarded", "addons": ["engineering"] }
  ]
}
```

Steps inside the transaction:

1. Validate every starter's `runtime` exists after step 2 (two-phase: create
   runtimes, then agents).
2. Create runtime rows (validate via `validate_runtime_config`).
3. Set `settings.default_tool = primary runtime id`.
4. `ensure_assistant` with that runtime (it already receives `default_tool`).
5. Create each starter with explicit `tool = runtime id` via `seed_starter`.
6. Set `onboarding_state = applied`, `agent_seeding = assistant-only|starters`.
7. Audit: `onboarding.apply` with runtime ids and agent ids.

### D.5 Screens

1. **Access code** — existing (`POST /api/auth/setup`).
2. **Scan** — table of templates with status, path, version and a one-line fix;
   `Rescan` button; manual path override; `Continue` enabled when at least one
   is `ready` *or* the user explicitly creates a placeholder.
3. **Primary runtime** — pick the instance used by the Assistant; preselected by
   readiness ranking: `opencode-server` (models discovered) → `opencode-acp` →
   `copilot` → placeholder.
4. **Agents** — Assistant fixed at top; three optional cards (Coder/Writer/
   Analyst) each with runtime, model, permissions, add-ons. Default: none
   ticked. Coder's card offers the `engineering` addon by default when ticked.
   A `Select recommended` shortcut ticks Coder.

Postponing is allowed: the desk shows a persistent "Finish setup" banner; the
Assistant-only state is valid but requires one primary runtime (I-5).

### D.6 Placeholder runtimes

If nothing is ready, allow creating an instance with `config.executable`
pointing at a not-yet-installed path, `status: missing`. Missions using it fail
with `RUNTIME_MISSING` and the note from the scan. The desk stays usable.

### D.7 UI plumbing

- `ui/index.html` + a new `ui/modules/onboarding.js`.
- Router: when `settings.onboarding_state == "pending"`, the desk renders the
  wizard instead of the board; `app.js` gets the entry check.
- Keep the existing visual language (no framework, no build step, embedded by
  `build.rs`).

Acceptance:

- Fresh state dir + `krino serve` → wizard; finishing it creates exactly the
  selected agents; `GET /api/desk` shows them with the right runtime.
- Assistant-only path: one agent, missions rejected with `NO_WORKER_AGENT`.
- Re-running `apply` → 409, nothing duplicated.

---

## 7. Data and API summary

### Schema (`user_version` 7 → 8)

| Version | Change |
|---|---|
| 8 | `mcp_keys` table + index; migrate the legacy meta key |
| — | Settings need **no schema change**: they are a JSON blob in `meta["settings"]` (`store/mod.rs:899`). New fields are normalised inside `migrate()` and defaulted by `Settings::default()`. |

Only `user_version` 8 is a real schema bump; onboarding state is data
normalisation, not DDL.

### API

| Method | Path | Purpose |
|---|---|---|
| GET | `/api/onboarding/scan` | read-only detection |
| POST | `/api/onboarding/apply` | transaction (idempotent) |
| GET/POST | `/api/mcp-keys` | list / create labelled key |
| DELETE | `/api/mcp-keys/{id}` | revoke one |

Keep `POST /api/auth/setup` as the first step.

---

## 8. Sequencing and estimates

| Milestone | Content | Est. | Ships |
|---|---|---|---|
| **M0** | A1 MSRV, A2 S4U, A5 status | 0.5 d | v0.5.1 |
| **M1** | B1–B6 per-client keys + wire | 1 d | v0.6.0 |
| **M2** | C.1 resolver only, no behaviour change | 1.5 d | v0.6.1 |
| **M3** | C.2 instances + D1–D7 onboarding | 3–4 d | v0.7.0 |
| **M4** | A3 tag/publish, A4 signing, docs polish | 1 d + cert lead time | — |

Order matters: M2 must land before M3 or instances silently fall back to
Copilot. M0/M1 are independent and can be released while M2/M3 are in progress.

---

## 9. Test plan

### Unit / integration (Rust)

- Migration: v7 DB with agents → v8, `onboarding_state = applied`, no wizard.
- Migration: v7 DB with legacy MCP key → `mcp_keys` row `default`, old key still
  authenticates; new key works; revoking one leaves the other.
- Resolver: instance id with driver `copilot` behaves like Copilot; Agency
  addons stay off.
- Resolver: deleted runtime → `RUNTIME_MISSING`, no fallback.
- Onboarding: assistant-only; starters selected; idempotency (409); rollback on
  a bad starter leaves no partial rows.
- Guards: mission with no worker agent; runtime in use on delete.

### Existing suites (must stay green)

```
cargo test --locked
python tests\copy_lint.py
python tests\package.py
python tests\mock_krino.py selftest --fake target\debug\examples\fake_agent.exe
python tests\journeys.py --krino target\debug\krino.exe --fake target\debug\examples\fake_agent.exe
```

### Manual acceptance on this machine

1. Fresh state dir (`--state %LOCALAPPDATA%\Krino-test`) → wizard via
   `127.0.0.1:7878`; complete with OpenCode ready + Coder ticked.
2. Verify created rows: one runtime instance, Assistant + Coder only.
3. `krino service install` → task `S4U`, no visible terminal, health 200.
4. Steer a session through the desk; confirm Copilot sessions report
   interrupt+resume in the UI.
5. Revoke one MCP key; confirm the other client still works.

---

## 10. Risks and mitigations

| Risk | Impact | Mitigation |
|---|---|---|
| S4U breaks auth flows (no desktop) | User can't log in a CLI after installing the service | Document order (A6); wizard runs before service handover; add "open a terminal" guidance |
| `schtasks` XML quirks per locale | Service install fails on some machines | Test `schtasks /Create /XML` and `/Change`; fall back to PowerShell `Register-ScheduledTask` if needed |
| Starter ids referenced heavily in tests | Large churn | Keep `ensure_builtins` as a test helper; production uses `ensure_assistant` |
| `default_agent = "coder"` with no Coder | Missions pick nothing / panic | Guard callers on `None`; add `NO_WORKER_AGENT` error; UI prompts |
| Instance rename breaks references | Agents point at dead ids | Ids are immutable; only display names can change |
| Third-party CLI output drift | Parsing breaks | No new CLI driver now (D-10); ACP remains the stable path |
| Defender false positive persists | Install blocked | Signing (A4); document exclusions; submit FP per release |

---

## 11. Definition of done

- Every invariant in §2 has a passing test.
- Existing test suites green with no skipped tests.
- Fresh install can reach a working desk without any CLI, and can add a CLI
  later without reinstalling.
- `service install` leaves no window and survives reboot.
- Two MCP clients authenticate with distinct keys; revoking one is isolated.
- `docs/install.md`, `docs/mcp-access.md`, `docs/onboarding.md` describe the
  shipped behaviour, not the intent.

---

## 12. Open questions (small, non-blocking)

1. **Instance naming**: auto (`OpenCode (local)`) vs ask the user. Default: auto,
   editable.
2. **`Select recommended`**: should it tick Coder only, or Coder + Analyst for
   read-only exploration? Default: Coder only.
3. **`krino init` CLI**: offer a non-interactive onboarding (`--primary
   opencode-acp --starters coder`) for scripted installs? Deferred.
4. **Key labels**: derive from hostname when `--label` is omitted? Default: `default`.

---

## Appendix A — file map

| Area | Files |
|---|---|
| MSRV | `Cargo.toml` |
| Service | `src/service.rs` |
| Status | `src/main.rs`, `src/compat.rs` |
| MCP keys | `src/auth.rs`, `src/mcp/mod.rs`, `src/app.rs`, `src/main.rs`, `src/store/mod.rs` |
| Wire | `src/wire.rs` |
| Resolver | `src/runner/runtime.rs`, `src/runner/harness.rs`, `src/runner/profile.rs`, `src/runner/mod.rs`, `src/addons.rs`, `src/store/agents.rs` |
| Seeding | `src/store/agents.rs` (`ensure_builtins` → `ensure_assistant`) |
| Runtimes | `src/store/runtimes.rs` |
| Onboarding API | `src/web/mod.rs` (routes near `:283`), new `src/web/onboarding.rs` |
| Settings | `src/store/mod.rs` |
| UI | `ui/index.html`, `ui/app.js`, `ui/style.css`, new `ui/modules/onboarding.js` |
| Docs | `docs/install.md`, `docs/mcp-access.md`, `docs/onboarding.md`, `README.md` |

## Appendix B — capability matrix (current, for reference)

| Driver | Transport | Live steering | Model discovery | MCP | Skills | Terminal |
|---|---|---|---|---|---|---|
| `copilot` | `copilot-jsonl` | no | no | yes | yes | yes |
| `agency` | `copilot-jsonl` | no | no | yes | yes | yes |
| `opencode-acp` | `acp-stdio` | yes | no | yes | yes | no |
| `custom-acp` | `acp-stdio` | yes | no | yes | no | no |
| `opencode-server` | `http-sse` | yes | yes | no | no | no |

A future `opencode-cli` driver would be: transport `jsonl`, live steering `no`,
terminal `yes`, models `no` — parity with Copilot, not with ACP.
