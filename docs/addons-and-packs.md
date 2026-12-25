# Add-ons and Packs

Krino's core is domain-agnostic. Everything that gives an agent specialized instructions, skills,
sub-agents, workflow blueprints, or external tool access lives in **packs** and **add-ons**.

At every run, Krino turns an agent's attached packs and add-ons into native CLI inputs
(`COPILOT_CUSTOM_INSTRUCTIONS_DIRS`, `COPILOT_SKILLS_DIRS`, `--plugin-dir`, `--disable-mcp-server`,
and the run's MCP config) without mutating your global CLI configuration.

## Packs vs. Add-ons

Krino supports four add-on kinds in its library:

| Kind | Scope | Stored in | What it provides |
| --- | --- | --- | --- |
| **`pack`** | Built-in | Compiled into `krino` (`packs/`) | Curated, domain-agnostic skills, workflow blueprints, and optional runtime policies. |
| **`skills`** | User-imported | `<state>/addons/<id>/<version>/` | One or more `SKILL.md` skills loaded via `COPILOT_SKILLS_DIRS`. |
| **`plugin`** | User-imported | `<state>/addons/<id>/<version>/` | Full plugin folder (`plugin.json`) with skills, sub-agents, hooks, and optional MCP servers / host tool grants. |
| **`mcp`** | User-imported | SQLite (`addons.contents`) | A local-command or HTTP MCP server definition passed on every run and resume. |

Users can attach any combination of built-in packs and imported add-ons to an agent (or pass
ephemeral `extra_addons` on a workflow step).

## Built-in packs (`packs/`)

Built-in packs are seeded automatically at startup (`ensure_builtins`) and cannot be removed:

### `general` — General skills (`packs/general/`)
Domain-neutral skills usable by any agent or workflow step:
- **`clarify-scope`** (`packs/general/clarify-scope/SKILL.md`) — separates open points into
  `evidence-resolved`, `safe-default`, and `user-decision` so resolved work proceeds while only
  consequential choices enter a Question Round.
- **`knowledge-distillation`** (`packs/general/knowledge-distillation/SKILL.md`) — distills
  verified conclusions into append-only project memory (`krino-recall` / `krino-remember`).

### `engineering` — Engineering pack (`packs/engineering/`)
General git software-engineering pack, attached to the starter **Coder** agent by default:
- **`tech-design`** (`packs/engineering/tech-design/SKILL.md`) — guides agents to compare viable
  alternatives, produce a Mermaid component/data-flow diagram, and define an implementation
  boundary before editing code.
- **`pr-driven-delivery`** (`packs/engineering/blueprints/pr-driven-delivery.json`) — copyable
  workflow blueprint on the Workflows page: `clarify` → `scope-gate` → `implement` (isolated
  worktree) → `verify-boundary` → `local-test` (operator-configured verifier script) →
  `independent-review` → `delivery-gate`.
- **Git runtime policies:**
  - Denies `git push` under `guarded` permissions unless the operator grants **Allow publishing**
    for that run.
  - Enables isolated git worktree execution (`isolation: "worktree"`).

## Creating a custom add-on

### 1. Skills add-on (`kind: "skills"`)

Create a folder containing either a single `SKILL.md` at the root or one subfolder per skill:

```text
my-skills/
├── release-checklist/
│   └── SKILL.md
├── incident-triage/
│   └── SKILL.md
└── krino-addon.json          # optional
```

Each `SKILL.md` starts with YAML frontmatter naming the skill and when to use it:

```markdown
---
name: release-checklist
description: Use when preparing a release to verify changelog, version bumps, and tag checks.
---

# Release checklist

1. Call `krino-state` to confirm the target repository and mission scope.
2. Verify version metadata and test results...
```

### 2. Plugin add-on (`kind: "plugin"`)

A plugin folder contains a JSON manifest at one of:
- `.claude-plugin/plugin.json`
- `plugin.json`
- `.github/plugin/plugin.json`

Example manifest:

```json
{
  "name": "delivery-kit",
  "version": "1.0.0",
  "description": "Reusable delivery and review skills.",
  "skills": "./skills",
  "agents": "./agents"
}
```

All relative paths declared inside the manifest must stay strictly inside the add-on root (symlink
and `..` escapes are rejected).

### 3. Optional `krino-addon.json` metadata

Any `skills` or `plugin` folder can include a regular file named `krino-addon.json` at its root to
declare:

- **`mcpServers`** — MCP server definitions supplied on **every start and resume** (works around
  native CLIs that do not reload `--plugin-dir` native MCP servers on resume). Server names cannot
  be empty or `"krino"`.
- **`host_tools`** — opt-in list of compatibility host tools granted to agents using this add-on.
  Only the eight known session/schedule tools are allowed (`create_session`, `list_sessions`,
  `get_session`, `get_session_output`, `delete_session`, `list_schedules`, `set_schedule`,
  `remove_schedule`). `api` can never be granted.

```json
{
  "host_tools": ["create_session", "list_sessions", "get_session", "get_session_output"],
  "mcpServers": {
    "analytics": {
      "command": "npx",
      "args": ["-y", "@example/analytics-mcp"],
      "env": {
        "ANALYTICS_ENDPOINT": "https://analytics.example.com"
      }
    }
  }
}
```

### 4. Standalone MCP add-on (`kind: "mcp"`)

Add an MCP server directly without creating a folder:
- **Local command:** `{"command": "npx", "args": ["-y", "@example/mcp-server"], "env": {"KEY": "VALUE"}}`
- **HTTP server:** `{"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ..."}}`
  (URLs must be `http://` or `https://`).

## Importing, updating, and attaching

Use **Add-ons → Add an add-on** in the web desk or call `POST /api/addons`:

- **From a local folder:**
  `{"from": "folder", "path": "/path/to/my-skills", "name": "My skills"}`
- **From a git repository:**
  `{"from": "git", "url": "https://github.com/owner/repo", "name": "My pack"}`
- **Standalone MCP server:**
  `{"from": "mcp", "name": "analytics", "server": {"command": "npx", "args": ["-y", "@example/analytics-mcp"]}}`
- **From Agency cache (optional, if Agency is installed):**
  `{"from": "agency", "name": "<plugin-name>"}`

### Library isolation & safety rules

- **Copied & content-versioned:** Folder, git, and Agency imports are copied into
  `<state>/addons/<id>/<version>/` (skipping `.git`, `node_modules`, `__pycache__`, `target`,
  `.venv`, and `.pytest_cache`; capped at 300 MB). Active runs keep using their version even if you
  update or detach the add-on.
- **Source identity protection:** Updating an existing add-on from the same source succeeds via
  **Update** (`POST /api/addons/<id>/action` with `{"action": "update"}`). Attempting to overwrite
  an existing ID from a *different* source is rejected with `409 ADDON_SOURCE_CONFLICT` — import
  under a distinct library `name` instead.
- **Removing an add-on:** Refused (`409 ADDON_IN_USE`) while any attached agent is actively running.
- **Attaching & previewing:** Attach via the UI or `POST /api/addons/<id>/action` with
  `{"action": "attach", "agent": "<agent-id>"}`. Open the agent's page to inspect **What each run
  gets** (skills, sub-agents, MCP servers, disabled servers, host tool grants, flags, and any
  conflicts).

## Resume note for native plugins

GitHub Copilot CLI does not restore `--plugin-dir` sub-agents, hooks, or native plugin MCP servers
when resuming an existing conversation. To keep agents functional across resumes, Krino:
1. Supplies the plugin's skill folders via `COPILOT_SKILLS_DIRS` on resumed runs.
2. Supplies any MCP servers declared in `krino-addon.json` or standalone `mcp` add-ons on both
   initial start and every resume.

## Verified delivery pilot

Copy the PR-Driven Delivery blueprint and bind the implementation and review
roles to different agents. The default review role is Analyst. The reviewer
must be read-only. Leave the final operator gate in place. Older workflow
revisions retain their original policy.

The implementation result must be a JSON object with a full Git `commit_sha`
and evidence. The approved run workspace must point at that commit before the
local test starts. The verifier must be a trusted, fixed executable configured
on the copied workflow. Its only standard output is one JSON object.

```json
{"commit_sha":"0123456789abcdef0123456789abcdef01234567","passed":4,"failed":0}
```

For a first mission that changes **Krino's engineering blueprint**, use
the absolute path to a trusted Python 3 interpreter as the command. Replace
the setup arguments with `["-I","/trusted/verify-pr-blueprint.py","/usr/bin/git"]`,
adjusted for your host. Copy `scripts/verify-pr-blueprint.py` from the reviewed
revision to a directory outside the worker checkout. This pilot reads the
Git object and checks the four blueprint properties. For other changes supply
a verifier for that repository's actual tests. Pin the trusted verifier and
the executable independently of the candidate. Krino checks the receipt
format and consistency. A receipt alone cannot prove test quality.

The reviewer reports JSON with `commit_sha`, `verdict` (`approve` or
`request_changes`) and a nonempty `evidence` string. The final gate
checks both saved reports, their content hashes, the trusted script receipt
and the current workspace HEAD at decision time. Refusal preserves the open
decision. Sending work back invalidates downstream results. After two
correction rounds the operator must inspect the remaining evidence and stop
or accept a verified result. Approval records the exact commit in the audit
log. Opening a pull request or publishing is a separate action.
