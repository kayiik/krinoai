# Krino

Krino is a local command center for coordinating teams of AI agents running on native agentic CLIs
(GitHub Copilot CLI, OpenCode via local ACP or bring-your-own OpenCode Server, optional Agency, and
direct text presets). You define reusable agents, assign bounded missions, orchestrate multi-step
workflows and recurring routines, share deliverables across local and remote machines, and triage
everything that needs your judgment from one loopback web desk or CLI.

The core is domain-agnostic: capabilities, skills, and tool integrations come from **packs** and
**add-ons** attached to agents.

## Requirements

- Windows, macOS, or Linux
- One supported agent runtime, installed and signed in: OpenCode (`opencode`), GitHub Copilot CLI (`copilot --version`), Agency, or an OpenCode Server. The desk opens and the wizard runs without any CLI; missions need a worker runtime.
- Rust 1.100+ via [rustup](https://rustup.rs) (only when installing or building from source)

## Install

### Option 1: One-line installer (prebuilt GitHub Release)

**Windows (PowerShell):**

```powershell
irm https://raw.githubusercontent.com/kayiik/krinoai/main/scripts/install.ps1 | iex
```

**macOS & Linux:**

```sh
curl -fsSL https://raw.githubusercontent.com/kayiik/krinoai/main/scripts/install.sh | sh
```

Installers download the matching archive (`krino-windows-x86_64.zip`, `krino-macos-arm64.tar.gz`,
`krino-macos-x86_64.tar.gz`, or `krino-linux-x86_64.tar.gz`), verify its SHA-256 against
`SHA256SUMS.txt` when present, and install `krino` to `%LOCALAPPDATA%\Programs\Krino` (Windows) or
`~/.local/bin` (macOS/Linux). Override defaults with `KRINO_VERSION` (e.g. `v0.7.0`),
`KRINO_INSTALL_DIR`, `KRINO_REPO`, or `KRINO_ARCHIVE` (for installing a local archive).

### Option 2: Install onto `PATH` with Cargo

From a local clone:

```sh
cargo install --path . --locked
```

Or directly from Git:

```sh
cargo install --git https://github.com/kayiik/krinoai --locked
```

### Option 3: Download a Release archive manually

Download the archive for your platform from **GitHub Releases**, verify it against `SHA256SUMS.txt`,
extract `krino` (or `krino.exe`), and place it on your `PATH`.

### Option 4: Build and run without installing

**Windows (PowerShell):**

```powershell
cargo build --release --locked --bin krino
.\target\release\krino.exe serve --open
```

**macOS & Linux:**

```sh
cargo build --release --locked --bin krino
./target/release/krino serve --open
```

### Option 5: Docker / Podman (always-on server)

Build locally or use `deploy/compose.yaml`. Docker/Podman handles restart supervision via
`--restart unless-stopped` and persistent volume `/data`, while Krino handles `SIGTERM` graceful
shutdown, SQLite WAL checkpointing, `/api/health` health checks, and mandatory access-code auth
whenever bound to `0.0.0.0`:

```sh
docker build -t krino .
docker run -d --name krino --restart unless-stopped \
  -p 7878:7878 \
  -e KRINO_ACCESS_CODE="choose-a-strong-passcode" \
  -v krino-data:/data \
  krino
```

Or with Docker / Podman Compose:

```sh
KRINO_ACCESS_CODE="choose-a-strong-passcode" docker compose -f deploy/compose.yaml up -d
```

## Quick start

1. Set your operator access code (optional for local loopback — first visit in the browser also lets you create one):

   ```sh
   krino setup
   ```

2. Start Krino and open the web desk:

   ```sh
   krino serve --open
   ```

   Finish the setup wizard and sign in to the CLIs you plan to use (for example
   `opencode auth login` or the Copilot CLI login). Do this **before** the service
   handover: the Windows service runs as S4U without a desktop, so a CLI login that
   needs a browser cannot finish there.

3. Optional: install Krino as an always-on native background service (Windows Task
   Scheduler, Linux `systemd --user`, or macOS `launchd`) that survives reboots and
   restarts on failure:

   ```sh
   krino service install
   ```

Krino opens at `http://127.0.0.1:7878/` and keeps your browser signed in across restarts with a
30-day `HttpOnly; SameSite=Strict` session cookie. State lives in `%LOCALAPPDATA%\Krino` on Windows
or `~/.local/share/krino` on macOS/Linux. Pass `--state <folder>` and `--port <port>` to run a
separate isolated instance.

The first visit is a short setup wizard. It detects the CLIs that are already installed (nothing is
downloaded), creates one **primary runtime** for the Krino assistant, and optionally creates Coder,
Writer and Analyst starter agents. Skip the starter cards to run Assistant-only; agents can be
added later from **Agents**. Every agent is bound to a runtime instance you can manage in
**Settings → Runtimes**.

### CLI commands

```sh
krino setup [--state <dir>] [--access-code <code>]
krino serve [--state <dir>] [--bind 127.0.0.1] [--port 7878] [--access-code <code>] [--open]
krino service install|uninstall|start|stop|status [--state <dir>] [--bind 127.0.0.1] [--port 7878]
krino mcp-key [--label <client>] [--list] [--revoke <label>] [--revoke-all]  # per-client operator keys for /mcp
krino status [--state <dir>] [--port 7878]
krino chat ["<message>"]            # talk to the built-in Krino assistant
krino wire [--remove] [--print] [--client <path>]  # worker access in Copilot's config or another MCP client
```

### Steering Krino from external agents (MCP)

Krino exposes a Streamable HTTP JSON-RPC 2.0 MCP endpoint at `POST /mcp`:

- **External steering agents** (Claude Code, OpenCode, Copilot CLI, Cursor): create a labelled
  operator MCP key per client in **Settings → Advanced → Steer Krino via MCP** or with
  `krino mcp-key --label <client>`. Keys are stored as hashes, shown once, and revoked one at a
  time (`krino mcp-key --revoke <label>`); audit rows name the client. Authenticate with
  `Authorization: Bearer krino_mcp_...` to call the `api` tool and inspect the desk, create or
  steer missions, manage agents/workflows, and read artifacts (works over loopback or remote HTTPS
  when `--bind 0.0.0.0` is used).
- **Local worker collaboration (`krino wire`)**: lets local sessions join Krino as wired teammates
  using `krino-start_session`. It writes Copilot's MCP config by default, `--client <path>` writes
  another JSON `mcpServers` config, and `--print` shows a paste-ready entry without writing files.

### Upgrade and uninstall

- **Upgrade:** re-run the one-line installer or `cargo install --path . --locked --force`.
- **Uninstall:** remove `krino` / `krino.exe` from your install directory (or `cargo uninstall krino`).
  Delete the state directory (`%LOCALAPPDATA%\Krino` or `~/.local/share/krino`) only if you also
  want to erase saved agents, missions, and add-ons.

## Core concepts

- **Runtime instances** — one row per installed CLI or OpenCode server, with its own models, tiers
  and credentials. Agents bind to an instance id; two Copilot installs or two OpenCode servers can
  coexist, and a missing runtime fails closed instead of falling back to another CLI.
- **Agents** — reusable teammates with a role, instructions, CLI adapter, model, permission mode
  (`guarded`, `autopilot`, `read-only`), execution mode (`fresh` or `standing` project queue), and
  attached add-ons. The built-in **Krino assistant** always exists; **Coder**, **Writer** and
  **Analyst** are optional starter cards in the setup wizard.
- **Missions & Conversations** — bounded outcomes with a `done_when` condition. Agents can delegate
  subtasks (`krino-delegate`), share project memory (`krino-remember` / `krino-recall`), coordinate
  through project channels and direct messages (`krino-message`), and claim shared resources.
- **Inbox (Needs you)** — collects question rounds, attention requests, stalled or failed runs,
  access approvals (`dir_access`), workflow gates, and mission results to **Accept** or **Send back**.
- **Routines & Workflows** — versioned recurring mission templates (interval or local/UTC weekday
  schedules) and multi-step DAG workflows with parallel branches, fixed local script steps, and
  human gates.
- **Permissions** — `guarded` (default: asks before publishing or contacting people; denies
  `git push` when the `engineering` pack is attached), `read-only` (no file writes), and `autopilot`
  (`--allow-all`). Permissions are CLI rules, not an OS sandbox.

## Packs and Add-ons

Krino keeps its core generic and loads domain capabilities through its **Add-ons** library:

| Kind | What it is | How it is added |
| --- | --- | --- |
| **`pack`** | Built-in capability bundles compiled into Krino (`general` and `engineering`). | Seeded automatically at startup; attach to any agent or workflow step. |
| **`skills`** | A folder or git repository containing one subfolder per skill (`<skill>/SKILL.md`). | **Add-ons → Folder** or **Git**, or `POST /api/addons`. |
| **`plugin`** | A folder or git repository with a plugin manifest (`plugin.json`, `.claude-plugin/plugin.json`, or `.github/plugin/plugin.json`), optionally declaring skills, sub-agents, hooks, `mcpServers`, and `host_tools`. | **Add-ons → Folder**, **Git**, or **From Agency**, or `POST /api/addons`. |
| **`mcp`** | A standalone local-command or HTTP MCP server definition supplied to attached agents on every start and resume. | **Add-ons → MCP server**, or `POST /api/addons`. |

### Built-in packs (`packs/`)

- **`general`** (`packs/general/`) — domain-agnostic reasoning and memory skills:
  - `clarify-scope` — separates evidence-resolved facts, safe defaults, and consequential user decisions.
  - `knowledge-distillation` — saves verified, reusable project conclusions to project memory.
- **`engineering`** (`packs/engineering/`) — general git software-engineering pack (attached to **Coder** by default):
  - `tech-design` — skill for evidence-backed technical designs with alternatives and Mermaid diagrams.
  - `blueprints/pr-driven-delivery.json` — copyable workflow blueprint with scope gate, isolated worktree implementation, verification gate, independent review, and delivery gate.
  - Enables git-specific guardrails (`git push` denial in `guarded` mode unless publishing is allowed, and `isolation: "worktree"`).

### Creating and adding your own add-on

1. **Skills folder** — create a folder with one subfolder per skill, each containing a `SKILL.md` with YAML frontmatter:

   ```markdown
   ---
   name: my-skill
   description: When and why an agent should use this skill.
   ---

   Step-by-step instructions for the agent.
   ```

   Optional: add a `krino-addon.json` manifest in the folder root to also declare `mcpServers` or compatibility `host_tools`.

2. **Import into Krino** — open **Add-ons → Add an add-on** (or call `POST /api/addons`):
   - Folder: `{"from": "folder", "path": "/path/to/my-skills", "name": "My skills"}`
   - Git: `{"from": "git", "url": "https://github.com/owner/repo", "name": "My pack"}`
   - MCP server: `{"from": "mcp", "name": "analytics", "server": {"command": "npx", "args": ["-y", "@example/mcp-server"]}}`

   Krino copies folder/git add-ons into `<state>/addons/<id>/<version>/` so active runs stay isolated from source edits.

3. **Attach to an agent** — select the add-on on any agent's page (or `POST /api/addons/<id>/action` with `{"action": "attach", "agent": "<agent-id>"}`) and inspect the **What each run gets** preview.

## Build and test

```powershell
cargo build --locked --bins --examples
cargo test --locked
python tests\copy_lint.py
python tests\package.py
python tests\mock_krino.py selftest --fake target\debug\examples\fake_agent.exe
python tests\journeys.py --krino target\debug\krino.exe --fake target\debug\examples\fake_agent.exe
```

Optional Playwright DOM suites (`tests/dom_workbench.py`, `tests/dom_studio.py`) require Playwright + Chromium. Live CLI verification scripts (`tests/live_copilot.py`, `tests/live_agents.py`, `tests/live_teams.py`, `tests/live_automation.py`, `tests/live_workflows.py`) invoke real authenticated CLIs.

## Reference

- [`docs/architecture.md`](docs/architecture.md) — system architecture, SQLite state, MCP tools, and security model
- [`docs/install.md`](docs/install.md) — install, the first 10 minutes, service handover, and the Windows Defender note
- [`docs/onboarding.md`](docs/onboarding.md) — the setup wizard, runtime instances, and the onboarding API
- [`docs/mcp-access.md`](docs/mcp-access.md) — per-client operator keys and worker wiring
- [`docs/addons-and-packs.md`](docs/addons-and-packs.md) — built-in packs, add-on manifests, and authoring custom packs/add-ons
- [`docs/automation.md`](docs/automation.md) — routines, standing queues, workflows, approvals, watches, and team messaging
- [`docs/development.md`](docs/development.md) — local UI dev, test suites, packaging, and releases
- [`assets/api.md`](assets/api.md) — HTTP operator API & MCP contract (also served live at `GET /api/help`)
- [`assets/assistant.md`](assets/assistant.md) — built-in Krino assistant instructions and operator boundaries
- [`assets/glossary.json`](assets/glossary.json) — canonical UI terminology
