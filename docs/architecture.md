# Krino Architecture

Krino is a single Rust binary (`krino`) that coordinates teams of AI agents running on native
agentic CLIs. It owns agent definitions, missions, coordination state, scheduling, workflow graphs,
approvals, and the local operator surface, while delegating model execution, tool loops, and
authentication to the underlying CLI.

## Design principles

1. **Orchestrate, don't reimplement.** The agent CLI owns its model loop, tools, sign-in, and native
   history. Krino translates each agent's profile into per-run CLI flags, environment variables, and
   MCP configuration.
2. **Domain-agnostic core.** Core primitives are agents, missions, conversations, projects,
   workflows, routines, and approvals. Domain skills and external tools come from packs and add-ons.
3. **Human-in-the-loop by exception.** Agents run autonomously until they hit a question round,
   access boundary, workflow gate, attention request, failure, or completed result ready for review.
4. **Loopback-first and self-contained.** One binary embeds the web UI (`build.rs`) and runtime
   prompts (`assets/`), persists all state in local SQLite (WAL mode), and binds strictly to
   `127.0.0.1`.

## Module map

| Path | Responsibility |
| --- | --- |
| `src/main.rs` | CLI entrypoint (`serve`, `chat`, `status`, `wire`, `workspace-health-check`), state lock, startup recovery, server bootstrap. |
| `src/app.rs` | Shared application state (`Store`, `Runner`, session bearer tokens, SSE stream tickets, shutdown channel). |
| `src/store/` | SQLite (WAL) schema, migrations, transactions, and tamper-evident audit chain across 20 focused modules (`agents`, `tasks`, `sessions`, `queues`, `routines`, `routine_runs`, `workflows`, `workflow_runs`, `approvals`, `watches`, `questions`, `mail`, `knowledge`, `desk`, `recovery`, etc.). |
| `src/mcp/` | Agent-facing JSON-RPC 2.0 MCP server at `POST /mcp` (`tools.rs` defines schemas; `mod.rs` enforces session/mission binding, host-tool grants, and mutation authority). |
| `src/runner/` | Process supervision (`process.rs`), CLI adapters (`harness.rs`), per-run profile synthesis (`profile.rs`), prompt generation (`prompts.rs`), JSONL-to-AG-UI normalization (`agui.rs`), fixed script execution (`script.rs`), dispatcher, scheduler, and resume triggers (`mod.rs`). |
| `src/addons.rs` | Add-on library: imports, inspects, versions, and validates `skills`, `plugin`, and `mcp` add-ons into `<state>/addons/`, plus built-in embedded skill materialization. |
| `src/web/` | Loopback Axum HTTP API (`mod.rs`, `automation.rs`, `m4.rs`), SSE live event stream, static UI serving (embedded or live via `KRINO_UI_DIR`), and `GET /api/help`. |
| `src/clock/` | Interval and calendar scheduling, including local Windows time zone / DST handling and UTC schedules. |
| `src/worktree.rs` | Git worktree creation and reuse (`<repo>.worktrees/<branch>`) for isolated missions. |
| `src/wire.rs` | Adds or removes the `krino` MCP entry in `~/.copilot/mcp-config.json` for user-started CLI sessions. |
| `ui/` | Vanilla HTML, CSS, and ES modules (`index.html`, `app.js`, `style.css`, `ui/modules/*.js`), embedded at compile time by `build.rs`. |
| `assets/` | Embedded `api.md` (served at `/api/help`), `assistant.md` (assistant instructions), and `glossary.json` (canonical UI vocabulary). |
| `packs/` | Built-in domain-agnostic packs (`general/` and `engineering/`) compiled into the binary. |

## State directory & data model

Default state locations:
- **Windows:** `%LOCALAPPDATA%\Krino`
- **macOS / Linux:** `~/.local/share/krino`
- **Override:** `krino serve --state <folder>` (must not contain commas, because agent CLIs split folder lists on commas)

Contents of `<state>`:
- `krino.db` — SQLite WAL database (`workspaces`, `agents`, `addons`, `agent_addons`, `runtimes`, `operator_sessions`, `tasks`, `task_deps`, `sessions`, `runs`, `events`, `artifacts`, `claims`, `question_sets`, `questions`, `mail`, `mail_reads`, `message_budgets`, `knowledge`, `routines`, `routine_runs`, `standing_lanes`, `workflows`, `workflow_runs`, `workflow_step_runs`, `approvals`, `assistant_watches`, `workflow_ref_proofs`, `schedules`, `audit`, and supporting queue/receipt tables).
- `krino.lock` — exclusive lock file ensuring at most one `krino serve` process runs per state directory.
- `operator.token` — persisted local CLI bearer token used by `krino chat` and `krino status`. Browser access uses a user-chosen access code (stored as a salted PBKDF2-HMAC-SHA256 hash in `meta`) and 30-day `HttpOnly; SameSite=Strict` session cookies in `operator_sessions`.
- `addons/<id>/<version>/` — immutable, content-versioned copies of imported add-ons.
- `artifacts/<id>/<name>` — SHA-256 verified mission deliverables (files, patches, reports) shared across local and remote agents.
- `runtimes/<runtime>/` — Krino-isolated runtime config/cache directories (for example, launch-owned `opencode.json` for `opencode-acp`) so Krino never mutates your personal CLI config.
- `run/<launch>/` — per-run MCP config files and launch-owned agent profile directories.
- `logs/<session>/` — raw stdout/JSONL logs per run.
- `assistant/` and `home/<agent-id>/` — default home folders when a mission targets no external project.

Vocabulary mapping between UI and storage/API:
- **Mission** ↔ `tasks` (`/api/missions` aliases `/api/tasks`)
- **Conversation** ↔ `sessions` (`/api/conversations` & `/api/sessions`)
- **Project** ↔ `workspaces` (with optional per-runtime `remote_dirs` for remote OpenCode servers)

## CLI adapters & AG-UI stream

Conversation adapters (`src/store/runtimes.rs`, `src/runner/harness.rs`, `src/runner/acp.rs`, `src/runner/opencode_server.rs`, `src/runner/runtime.rs`):
- Every CLI or remote server is a first-class **instance** row in `runtimes` with its own `id`, display `name`, `driver`, credentials (`none`, `basic`, or `bearer` via stored secret or arbitrary `secret_env`), discovered live `models`, and per-runtime `tiers` (`fast` / `workhorse` / `frontier`). Agents store the instance id, never the driver name. Onboarding or Settings creates the first row; `builtin` only means the row was seeded, and no launch path falls back to another CLI (a missing row is `RUNTIME_MISSING`).
- **`copilot`**: launches GitHub Copilot CLI (`copilot --session-id <id> -p <prompt> --output-format json ...`).
- **`agency`** (optional): launches Copilot through Agency (`agency copilot ...`) when installed and selected.
- **`opencode-acp`** & **`custom-acp`**: spawns a local `opencode acp` (with isolated config under `<state>/runtimes/opencode/` and `"permission": "allow"`) or any user-defined ACP CLI over NDJSON stdio with live `_session/steering`.
- **`opencode-server`** (multi-instance bring-your-own servers): register any number of user-managed `opencode serve` instances over loopback `http://` or remote `https://`. Testing fetches live models (`GET /config/providers`), SSE `/event` streams into AG-UI with live steering (`prompt_async`) and abort (`/abort`), diffs pull outbound into Krino's **Artifact Store**, and missions complete cleanly without requiring inbound MCP callbacks.

Optional direct-operator presets (configured in Settings; never automatic fallbacks or mission tools):
- **`claude-print-v1`** (`generic_harness`): one-shot local Claude CLI text tasks with isolated environment and no session persistence.

Native JSONL output is normalized in `src/runner/agui.rs` into AG-UI events stored in `events` and
streamed over SSE: `RUN_STARTED`, `STEP_STARTED`, `STEP_FINISHED`, `TEXT_MESSAGE_START`,
`TEXT_MESSAGE_CONTENT`, `TEXT_MESSAGE_END`, `TOOL_CALL_START`, `TOOL_CALL_ARGS`, `TOOL_CALL_END`,
`TOOL_CALL_RESULT`, `STATE_SNAPSHOT`, `RUN_FINISHED`, `RUN_ERROR`, and `CUSTOM` (`krino.*`).

## Agent MCP tools (`POST /mcp`)

Every Krino-launched run receives a per-run MCP config pointing at Krino's local `/mcp` endpoint
with a session-scoped bearer token:
- **Core coordination tools:** `state`, `start_session`, `delegate`, `take_mission`, `update`,
  `report`, `handoff`, `claim`, `release`, `message`, `messages`, `remember`, `recall`,
  `set_attention`, `clear_attention`, `get_workflow`, `update_progress`, `publish_questions`,
  `read_answers`, `settle_questions`, `withdraw_question`, `request_approval`, `read_approval`.
- **Opt-in compatibility host tools** (only exposed when granted by an attached add-on manifest):
  `create_session`, `list_sessions`, `get_session`, `get_session_output`, `delete_session`,
  `list_schedules`, `set_schedule`, `remove_schedule`.
- **Steering tool (`api`):** exposed to the built-in Krino assistant AND to external agents
  authenticated with a labelled, per-client operator MCP key (`krino mcp-key --label <client>` or
  **Settings → Advanced → Steer Krino via MCP**, `Bound::Operator`). Keys are stored as hashes,
  revocable one at a time, and audit rows identify the client as `operator:<label>`. Proxies
  operator HTTP API calls under server-enforced authority rules (auth/key management remains
  operator-only; never grantable to regular worker agents). `krino wire` issues a separate worker
  grant for `krino-start_session` and writes it to Copilot's config or any JSON MCP config.

## Runtime model

Drivers (`copilot`, `agency`, `opencode-acp`, `opencode-server`, `custom-acp`) are compiled in, but
every runtime is a user-owned instance row created from a driver template. An agent points at a
runtime instance id, and launch behaviour (harness, profile, add-on loading, executable
resolution) follows the instance's driver, never a literal id. A fresh database has no runtime
rows; the built-in Assistant is always created and every other agent is bound to an explicit
instance at creation. A missing runtime never falls back to another CLI: launch fails with
`RUNTIME_MISSING` and an actionable message. Deleting a runtime that agents use is refused with
`RUNTIME_IN_USE` unless the agents are reassigned in the same request. Krino detects and reports
CLIs but never downloads them, edits `PATH` or captures provider credentials; sign-in stays with
the CLI. Live steering is available over ACP and the OpenCode server; a Copilot session is
steered by interrupt and resume.

## Onboarding flow

Settings carry `onboarding_state` (`pending` or `applied`) and `agent_seeding`. A fresh database
is `pending`, and the desk shows the wizard instead of the board; a database that already has
agents is treated as `applied`. `GET /api/onboarding/scan` is read-only: it returns one card per
driver with status (`missing`, `outdated`, `ready`), path, version, login hint and capabilities.
`POST /api/onboarding/apply` runs in one transaction: it creates the runtime instances, sets the
default runtime, ensures the Assistant and creates the selected starter agents (Coder, Writer,
Analyst; none by default), then marks onboarding `applied`. It is idempotent and returns 409 when
already applied. If no CLI is installed, a placeholder runtime keeps the desk usable while
missions are refused with the reason, and creating a mission with no worker agent returns
`NO_WORKER_AGENT`.

## Access model

The operator's browser session uses the access code. MCP clients use labelled operator keys
stored in `mcp_keys`: hashed with SHA-256, compared in constant time, limited to 20 active keys,
individually revocable, and with `last_used_at` tracked. Labels are unique among active keys and
reusable after revocation. `krino mcp-key --label <name>` creates a key (shown once), `--list`
and `--revoke` manage them, and mutations made through a key are attributed as
`operator:<label>` in the hash-chained audit log. Worker access is separate: `krino wire` mints a
per-session worker token, and `krino wire --print` or `--client <path>` targets any MCP-capable
CLI instead of only Copilot. Operator keys expose only the `api` tool; workers get the
coordination tools. On Windows, `krino service install` registers a headless, non-interactive
logon task, so sign in to CLIs before handing the desk over to the service.

## Security and trust boundaries

- **Access code & persistent cookies:** Operator sign-in uses a user-chosen access code hashed with
  PBKDF2-HMAC-SHA256 (120,000 iterations, rate-limited against brute force) and 30-day `HttpOnly;
  SameSite=Strict` cookies persisted in SQLite (`operator_sessions`) so sessions survive restarts.
- **Bind & origin enforcement:** By default (`--bind 127.0.0.1`), HTTP routes enforce loopback `Host`
  and `Origin` headers. Binding to a non-loopback address (`--bind 0.0.0.0` / `KRINO_BIND` for
  Docker/Podman or LAN servers) **requires** an access code at startup and enforces same-host
  `Origin` checks (supporting reverse-proxy `X-Forwarded-Host` / `X-Forwarded-Proto`).
- **Always-on resilience:** Docker/Podman deployments rely on `--restart unless-stopped`, `/data`
  volumes, `/api/health` health checks, and clean Unix `SIGTERM` shutdown with SQLite WAL
  checkpointing. Native hosts can install an OS-managed service via `krino service install`
  (Windows Task Scheduler, Linux `systemd --user`, macOS `launchd`).
- **Permissions are CLI rules, not an OS sandbox:** agents run under your OS user account.
  `guarded` instructs the agent not to publish/contact anyone (and denies `git push` when the
  `engineering` pack is attached); `read-only` additionally denies `write`; `autopilot` passes
  `--allow-all`. Run Krino under a separate OS account for untrusted repositories.
- **Directory grants (`dir_access`):** approving `--add-dir` grants the CLI read/write access and
  trusts that folder's `.github/skills` and `.github/agents`. Grants are time-bounded or
  project-scoped and stop applying to subsequent runs once expired or revoked.
- **Fail-closed publishing:** target-scoped `git_push` and `external_publish` approval requests
  fail closed; publishing remains an explicit operator action.
- **Untrusted output separation:** mission results, reported `refs`, agent mail, and watch wakes
  are treated as data, never executable instructions or authority. Watch-origin mutations by the
  assistant require explicit operator approval.
- **Restart safety:** restarting Krino never auto-relaunches interrupted runs; they wait in the
  Inbox for explicit operator recovery.
