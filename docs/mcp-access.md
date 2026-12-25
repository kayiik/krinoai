# MCP access — steering Krino from another agent

Krino exposes one Streamable HTTP MCP endpoint, `http://127.0.0.1:7878/mcp`, and two
different grants. Pick the one that matches what the client should be allowed to do.

| | Operator grant | Worker grant |
|---|---|---|
| Minted by | `krino mcp-key --label <client>` | `krino wire` (Copilot) / `krino wire --client <path>` / `krino wire --print` |
| Meant for | an external agent that **steers the desk** | an agent CLI that **joins as a teammate** |
| Tools | `api` only | `krino-start_session`, `delegate`, `update`, `report`, `claim`, `remember`, … |
| Authority | the whole operator API | one session, scoped to its own project |
| Revocation | labelled, one key at a time | `krino wire --remove` revokes the worker credential |

An operator key cannot call worker tools, and a worker token cannot call the operator
`api` tool. `state` over an operator key answers
`BAD_REQUEST: With an operator MCP key, call the api tool`.

## Operator keys are per client

```bash
krino mcp-key --label laptop-claude     # create; the secret is printed once
krino mcp-key --list                    # label, id, created, last used — never secrets
krino mcp-key --revoke laptop-claude    # by label or id
krino mcp-key --revoke-all             # explicit clean slate
```

Rules worth knowing:

- Only the SHA-256 hash is stored. Losing the secret means minting a new key.
- `last_used_at` is written at most once a minute, so it is cheap to show in the UI.
- Labels are normalised to lowercase and must match `[a-z0-9_-]{1,32}`.
- A label becomes reusable once its key is revoked, so a rotation keeps the same name.
- At most 20 active keys.
- Every non-GET call made through an operator key is recorded in the hash-chained audit
  log as `operator:<label>`, so two clients on one desk can be told apart.
- The web UI (Settings → Steer Krino via MCP) creates and revokes the same keys.

The database is migrated automatically: a pre-0.6 single key is imported as the label
`default`, so existing clients keep working.

### Operator MCP behind an HTTPS proxy

Keep Krino bound to loopback and set `KRINO_MCP_OPERATOR_HOST=krino.example.com` in
the server's environment to opt in. The value must be one ASCII DNS hostname with
no scheme, port, path, wildcard, or trailing dot. Unset it to keep the default
loopback Host policy. Krino rejects this option on a non-loopback bind.

Configure the HTTPS proxy to forward only `POST /mcp` on that hostname and deny
other paths. Preserve the original `Host` header: Krino compares the full
hostname case-insensitively and does not use forwarded host headers. Clients use
`https://krino.example.com/mcp`, verify the TLS certificate, and send a native
operator MCP key as a bearer credential. Worker keys and browser-origin requests
cannot use this hostname. Local UI and worker access stay the same.

## Snippets per client

Replace `krino_mcp_…` with the key from `krino mcp-key`. All of these are the operator
grant.

**Claude Code**

```bash
claude mcp add --transport http krino http://127.0.0.1:7878/mcp \
  --header "Authorization: Bearer krino_mcp_…"
```

**OpenCode**

```bash
opencode mcp add krino --global --url http://127.0.0.1:7878/mcp \
  --header "Authorization=Bearer krino_mcp_…"
```

**Cursor / generic JSON** (`~/.cursor/mcp.json`, or any client using `mcpServers`)

```json
{
  "mcpServers": {
    "krino": {
      "type": "http",
      "url": "http://127.0.0.1:7878/mcp",
      "headers": { "Authorization": "Bearer krino_mcp_…" }
    }
  }
}
```

**Copilot CLI**

```bash
krino wire          # worker grant, writes ~/.copilot/mcp-config.json
```

Copilot has no operator wiring on purpose: `krino wire` gives it a teammate seat, and
the CLI keeps its own config format.

**Codex / TOML clients** — paste the same URL and header into their MCP server table;
`krino wire --print` prints a ready-made JSON snippet and the token if their file is not
JSON.

## Worker grant for a non-Copilot client

```bash
krino wire --print                  # token + snippet; writes nothing
krino wire --client ~/.claude/mcp.json
krino wire --client <path> --remove
```

`--client` merges into a JSON file that already has an `mcpServers` object, preserves
every other server, and writes `<file>.krino-backup` first. It refuses to create a
missing folder tree, so a typo cannot scatter config files.

`--print` writes a credential to stdout and says so on stderr. Treat the token like a
password: it is shared by every wired worker session until `krino wire --remove`.

## What "steering" means per runtime

| Driver | Steering behaviour |
|---|---|
| `opencode-acp`, `opencode-server`, `custom-acp` | live: the message is injected into the running turn |
| `copilot`, `agency` | interrupt and resume: the run is stopped, then resumed with the added context |

The desk should say which one applies; do not promise live injection for a Copilot
session.

## Failure modes you will actually see

| Symptom | Cause | Fix |
|---|---|---|
| `401 unknown or expired Krino token` | key revoked, or the client kept an old secret | mint or re-paste the key |
| `403 Krino answers only on 127.0.0.1` | operator key sent with a Host Krino does not allow | use the loopback URL or preserve the configured `KRINO_MCP_OPERATOR_HOST` at the proxy |
| `BAD_REQUEST: With an operator MCP key, call the api tool` | worker tool called with an operator key | use `krino wire` for worker access |
| `403 NOT_YOURS` | worker token reused without its `session` value | call `krino-start_session` first, then pass `session` |

## Remote worker tools

Direct OpenCode Server is **dispatch-only**. It can discover models, receive a prompt
and return results. It has no Krino worker tools during a turn. To collaborate on
another machine, [install the Linux worker service and pair it over HTTPS](relay.md),
then select **Krino Relay** in
Settings → Runtimes. Assign each worker a project folder on its own machine.

For the restricted OpenCode worker, choose **OpenCode · restricted worker tools**
and set the agent's model to a specific `provider/model`. An equivalent
`POST /api/runtimes` body for an already paired machine is shown below.

```json
{
  "name": "Review worker",
  "driver": "relay",
  "config": {
    "machine_id": "review-host",
    "cli": "/usr/local/bin/opencode",
    "adapter": "opencode",
    "worker_tools": true,
    "default_workdir": "/srv/project"
  }
}
```

The adapter runs `opencode run --standalone` with the selected model. Use a CLI
that supports this mode. The relay uses the service account's existing CLI sign-in.
Sign in as that account on the worker, then restart the service with
`systemctl --user restart krino-relay`. The child receives no environment API keys.
A custom provider can also be supplied through the relay service's
`OPENCODE_CONFIG_CONTENT`. Only the selected provider entry is copied. Krino sets
the working directory, disables project configuration, denies external directories
and shell commands, and enables edits only for writable assignments. These are CLI
permission settings. Run the service under a dedicated OS account with access
limited to the intended projects. Additional directory grants, custom CLI deny
rules, GitHub connections and publication grants are unsupported in this mode.

Check **Require Krino tools** under More when creating a mission, or send
`"requires_worker_tools": true` with `POST /api/tasks`. This rejects dispatch-only
assignments. The requirement follows delegated missions. The desk also checks
the relay's capabilities before launch. A relay without `worker_tools` enabled
retains the original dispatch-only behavior.

OpenCode prefixes the tool names below with `krino_`, as in `krino_state`.
During a collaborative run, a worker can read its mission with `state`, send
`update`, `delegate` work within the same project, exchange `message` and
`messages`, use `claim` and `release`, and `report` a result. For a decision,
call `publish_questions` and end the turn. A plain text reply never completes
a collaborative mission. Call `report` explicitly. Operator API access, session
registration and host management are unavailable on this route.

The standing desk assistant retains its team overview. Workers see only their
own project's conversations. An explicit conversation ID can address another
local project only between local sessions that do not require worker tools.
Relay workers cannot send or read those cross-project messages.

The desk initiates all network requests. Each worker speaks JSON-RPC to a
separate loopback endpoint on its relay. Requests are collected with the desk's
authenticated event poll. Replies return to the same run and request number.
The desk checks the active session, project and run for every call. The local
bearer expires after 15 minutes at most and stops working on exit, stop or
pairing revocation. Resume the mission for a fresh grant.

Custom CLI adapters can use `KRINO_MCP_URL` and `KRINO_MCP_TOKEN` from their
process environment to POST JSON-RPC with an `Authorization: Bearer` header.
They must honor the relay's permission flags and read the turn from stdin.
Keep the bearer out of logs and output. The relay key and the operator key
are separate from this run-local bearer.
