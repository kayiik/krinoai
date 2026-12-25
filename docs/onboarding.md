# Onboarding and runtime instances

A new Krino desk starts with no runtime rows. `krino serve` creates the built-in
assistant row at startup, and the first visit opens a three-step wizard. The
desk does not accept missions until the wizard has been applied.

## What the wizard does

1. **Find your CLI.** `GET /api/onboarding/scan` detects what is already
   installed and returns one card per driver:
   - OpenCode (local ACP), with the login hint `opencode auth login`
   - GitHub Copilot CLI, with its own sign-in
   - Agency
   - every OpenCode Server already configured in Settings (reused, not
     duplicated)
   - a custom ACP CLI

   Detection only runs local version probes. Krino never downloads a CLI,
   edits `PATH`, installs a package manager or captures credentials.

2. **Primary runtime.** The wizard creates one runtime instance for the Krino
   assistant and makes it the default CLI. You can rename it, type an
   executable path, or accept the detected one. If nothing is installed, pick
   **Placeholder CLI**: the desk, assistant, settings and API all work, and
   missions fail with a clear error until you point the instance at a real CLI.

3. **Agents.** The assistant is always created. Coder, Writer and Analyst are
   optional cards; each can get its own name, permissions and add-ons, and is
   bound to a real runtime instance at creation. Skipping every card is valid:
   the desk runs assistant-only and creating a mission returns
   `NO_WORKER_AGENT` until you add a worker agent in Settings → Agents.

`POST /api/onboarding/apply` performs all of it in one SQLite transaction. A
bad starter (unknown template, bad permissions, unknown add-on or runtime)
rolls back the runtime, the assistant, the settings and the audit row. Once
applied, a second call returns `409 ONBOARDING_APPLIED`; add runtimes and
agents from Settings instead.

## States

| Field | Values | Meaning |
|---|---|---|
| `settings.onboarding_state` | `pending`, `applied` | `pending` shows the wizard; `applied` never does. |
| `settings.agent_seeding` | `unseeded`, `assistant-only`, `starters` | What the wizard actually created. |
| `settings.onboarding_version` | `1` | Lets a future release migrate the wizard without guessing. |

A fresh desk is `pending` / `unseeded` with zero runtime rows. A database from
an earlier release is migrated to `applied` / `starters` on open when it
already has agents, so upgrading never reopens onboarding. A fresh desk whose
assistant already exists (for example a database created by a test fixture)
stays `pending` until the wizard runs.

The mission guard follows the same rule: `NO_WORKER_AGENT` is enforced only
when `onboarding_state == applied`. An un-onboarded desk keeps the legacy
behavior where an explicit agent is supplied by the API caller.

## Runtime instances

An **instance** is one row in `runtimes`: a stable id, a display name, and a
driver (`copilot`, `agency`, `opencode-acp`, `opencode-server`,
`custom-acp`). Agents point at the instance id, never at a driver name, so two
Copilot installations or two OpenCode servers can coexist with independent
models, tiers and credentials.

- **Add:** Settings → Runtimes, or `POST /api/runtimes`.
- **Rename or reconfigure:** the id is immutable; agents keep their binding.
- **Tiers:** `settings.runtime_tiers` is keyed by instance id. Global fallbacks
  still apply when an instance has no override.
- **Remove:** `DELETE /api/runtimes/<id>`. If agents or the default CLI still
  use it, the API returns `409 RUNTIME_IN_USE` with the names. Retry with
  `?reassign=<runtime-id>` to move those agents, the default CLI and the tier
  override in the same transaction. The seeded flag (`builtin`) only records
  that a row was created automatically; it never blocks removal.

Deleting a runtime row that an agent still references is not possible, and a
mission whose runtime disappeared fails with `RUNTIME_MISSING`; there is no
silent fallback to Copilot.

## Adding a CLI later

Install and sign in to the CLI in a normal terminal, then either add a new
instance in **Settings → Runtimes** or run the wizard again from a desk that
is still `pending`. On Windows, do this **before** handing the desk to the
S4U background service: session 0 has no desktop, so a browser-based CLI login
cannot finish there. See [`install.md`](install.md).

## API

Both routes require operator authentication.

```http
GET /api/onboarding/scan
```

```json
{
  "templates": [
    {
      "driver": "opencode-acp",
      "label": "OpenCode (local ACP)",
      "path": "C:\\Users\\me\\.local\\bin\\opencode.exe",
      "version": "1.2.3",
      "status": "ready",
      "recommended": true,
      "auth": { "state": "unknown", "command": "opencode auth login" },
      "capabilities": { "...": "..." }
    }
  ],
  "recommended_primary": "opencode-acp",
  "onboarding_state": "pending",
  "agent_seeding": "unseeded"
}
```

A configured OpenCode Server card carries `"existing_runtime": "<id>"` and is
applied by reusing that row.

```http
POST /api/onboarding/apply
Content-Type: application/json

{
  "primary_runtime": {
    "template": "opencode-acp",
    "name": "OpenCode (local)",
    "executable": "C:\\Users\\me\\.local\\bin\\opencode.exe",
    "tiers": { "fast": "provider/model" }
  },
  "starters": [
    {
      "template": "coder",
      "name": "Coder",
      "permissions": "guarded",
      "addons": ["engineering"]
    }
  ]
}
```

- `primary_runtime.template` is the driver and is always required. Add
  `existing` (the runtime id) to reuse an already configured OpenCode Server
  row instead of creating a new one.
- `primary_runtime.config` is passed to the runtime unchanged; `executable`
  is shorthand for `config.executable`.
- `starters[].template` is `coder`, `writer` or `analyst`. `runtime` defaults
  to the primary instance, `model` accepts the normal tier or model spec, and
  `role` / `instructions` override the template copy.
- The response is
  `{"onboarding": {"runtime": "...", "agents": ["coder"], "onboarding_state": "applied", "agent_seeding": "starters"}, "settings": {...}}`.
- `409 ONBOARDING_APPLIED` means the desk is already set up; nothing changed.

## Troubleshooting

- **A CLI is missing from the scan:** install it, then press Rescan; or type
  its absolute path on the primary-runtime step.
- **The wizard is gone after an upgrade:** that is intentional. Existing desks
  are `applied`; use Settings → Runtimes and Agents.
- **Missions refuse to start:** the desk is assistant-only. Add a worker agent
  in Settings → Agents.
- **A runtime cannot be removed:** move its agents first (the Remove dialog
  offers a target), or change the default CLI in Settings → Defaults.
