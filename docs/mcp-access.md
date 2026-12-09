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
krino mcp-key --revoke --all            # explicit clean slate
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
| `403 Krino answers only on 127.0.0.1` | operator key sent to a host header that is not loopback | use the loopback URL or the configured bind |
| `BAD_REQUEST: With an operator MCP key, call the api tool` | worker tool called with an operator key | use `krino wire` for worker access |
| `403 NOT_YOURS` | worker token reused without its `session` value | call `krino-start_session` first, then pass `session` |
