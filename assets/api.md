# {product} operator API

Call it with krino-api: `{"method": "GET" | "POST" | "DELETE", "path": "/api/...", "body": {...}}`.
It returns `{"status": <HTTP status>, "body": <JSON>}`. Errors look like
`{"error": {"code": "...", "message": "..."}}`. Live streams and `/api/assistant/...` (your own
conversation) aren't available through krino-api, and you can't change yourself (your agent, its
add-ons, queues or your conversation): the operator does that. All routes require the operator's
bearer token and a loopback Host on the service port. Browser Origin, when present, must be a
local Krino HTTP origin on that port. Timestamp values are RFC 3339 UTC strings (or null)
unless a field specifies another unit. Names and results are plain text, including HTML metacharacters.

## Everything at once

- `GET /api/desk` returns:
  - `needs_you`: the Inbox. Questions, settled briefs, attention requests, stalled conversations,
    message-wake budget decisions, routine-paused cards, and results to review.
  - `grouped_needs`: an additive read projection of the same cards. Cards sharing a mission tree
    (by `task_id`, or by their session's current mission) or one taskless conversation form one
    group; every other card is its own group, and no card is dropped or merged by a missing ID. A
    group is `{group_id, kind: "mission"|"conversation"|"standalone", task_id, code, title,
    session_ids, items, checklist}`. `items` are the unchanged `needs_you` cards
    in checklist order (questions, settled briefs, approvals, attention, then the review), so their
    tokens and action routes still apply; `approval` and `settled` items also carry a plain-language
    `scope` (directory access is read and write and trusts `.github/skills` and `.github/agents`;
    target-scoped publication cannot be approved; `allow_publish` is a separate run-wide operator
    setting). A pending `api_mutation` approval that sets `allow_publish` says so on the card
    (publishing then covers the whole run, not one target); `false` or absent adds no such claim.
    `group_id` is `task:<root>`, `session:<id>`, or for other cards `<kind>:<ref>` using the card's
    stable reference (so a standalone workflow gate is `workflow_gate:<decision_id>`), falling back
    to a positional `card:<n>` only when no reference exists. `checklist` is `[{step, kind, ref,
    label}]`; `ref` prefers the decision id (`decision_id`) over a shared `task_id`.
    Each `review` item additionally carries `accept_blocked_by`, `[{kind, id, reason}]`, scoped to
    that review's own Accept. It uses the Accept check itself: only a workflow review (non-null
    `review_identity`) enforces quiescence, so an ordinary review is always `[]`. Causes are named
    only where that check attributes them (`questions`, `settled`, `attention`, `approval`,
    `native_run`, `operator_input`, `message_budget`, `stalled`, `review_changed`); anything else is
    a generic `unfinished_work` reason. An empty list is advisory: it means only that this projected
        workflow check found no blocker at read time. Accept still re-checks its own preconditions
        transactionally (for example unfinished child work) and may refuse. Nothing is triggered to
    compute it. Other items and `needs_you` are unchanged.
  - `sessions`: active and recently stopped conversations. Read `GET /api/conversations`
    for history (optional `workspace`, then `before` from `next`). It does not start conversations.
  - `tasks`: missions.
  - `schedules`, `agents`, `addons`, `workspaces` (projects) and `settings`. The desk also
    provides `names` with the configured product, displayed operator and assistant names.
    A blank raw `settings.operator` displays as `the operator`.
    `settings` includes those names and the offered `accents`.
  - `assistant`: `{agent_id, session_id}`.
    Earlier conversations are paged at `GET /api/assistant/history`, with `before` from `next`.
  - `routines`, `standing_queues`: the active (non-archived) routine definitions and agent/project
    queue snapshots described below. Archived agents' existing lanes remain visible.
  - `workflows`: non-archived definitions; `workflow_runs`: the latest 100 runs, including step
    attempt history; `approvals`: pending approvals; `watches`: active and consumed watches.
    Existing fields are unchanged. Inbox kinds also include `workflow_gate`, `approval`,
    `watch_budget` and `blocked_mission`.

## Agents

- `GET /api/agents` (add `?archived=1` to include archived ones) → `{agents: [{id, name, role,
  instructions, tool, model, permissions, mode, project, mcp_off, addons, builtin, archived, working,
  missions_open}]}`
- `POST /api/agents` `{name, role, instructions?, tool?: "<runtime id>", model?, permissions?:
  "guarded"|"autopilot"|"read-only", mode?: "fresh"|"standing", project?: <folder>, mcp_off?:
  [<names of the CLI's own MCP servers to turn off>], addons?: [<add-on ids>]}` → `{agent}`
- `GET /api/agents/{id}` → `{agent, addons, preview: {skills, agents, mcp_servers, policies, flags,
  loaded_by_agency, conflicts, notes, profile, instructions}, missions, sessions, routines,
  standing_queues}`. The automation arrays are filtered to this agent. `flags` are the CLI flags a run gets;
  `loaded_by_agency` lists attached plugins Agency already loads by itself.
  `missions` and `sessions` contain the 20 most recent entries each by default. Mission summaries
  retain their JSON keys but clip `brief` and `result` to 400 characters, including mission text
  embedded in routine and queue snapshots on this endpoint. Use `?limit=N` (1..100)
  to choose each list's maximum, and `?full=1` for unclipped mission text (combinable with `limit`).
  `GET /api/missions/{id}` always returns the full mission brief and result.
- `POST /api/agents/{id}` with only the fields to change. `addons` replaces the whole list.
  `allowed_dirs: [<existing directory paths>]` replaces the static trusted directory allow-list;
  `[]` clears it. Paths are canonicalized and deduplicated. Invalid paths reject the entire edit.
  Agent objects expose `allowed_dirs`; previews expose the effective directories and trust notes.
  The same field is accepted when creating an agent. → `{agent}`
- `POST /api/agents/{id}/action` `{action: "test" | "archive" | "restore"}` → `{agent, task?}`.
  `test` gives the agent a short mission to list its skills, sub-agents and tools.

Permissions:
- `guarded`: all tools; it asks before publishing or contacting anyone.
- `read-only`: it can't edit files.
- `autopilot`: everything, including publishing.

Mode:
- `fresh`: a new conversation per independent mission.
- `standing`: one primary launched conversation per agent/project queue, reused after the preceding
  work and its native calls settle. It does not adopt arbitrary older conversations.
  Team children, dependency escapes, isolated workspaces, different-harness overrides and operator
  reassignments use separate workers. Routine conversations are always separate from this lane.

## Routines

Routines create scheduled missions, not prompt-only legacy sessions. Ordinary agents get no
operator API or routine-creation tool; the assistant uses these same authenticated routes with its
existing authority and self-protection.

- `GET /api/routines` -> `{routines}`. Optional `project_id=<integer>` filters by logical project.
  Archived definitions are excluded unless `archived=true` (or `archived=1`).
- `POST /api/routines` creates a definition -> `{routine}`. Example body:
  `{"name":"Weekly check","workspace":"C:\\work\\repo","agent":"writer",
  "mission":{"title":"Check status","brief":"Review and report","done_when":"Evidence posted",
  "priority":"p2"},"repeat":{"kind":"weekly","weekdays":[1,3,5],"time":"09:00","timezone":"local"},
  "conversation":"continue","enabled":true,"pause_after_failures":3}`.
  Names are limited to 120 characters, mission titles to 200, done-when to 2000.
  Name, workspace, active non-assistant agent, mission title/brief/done-when and repeat are required.
  Priority defaults to `p2`; conversation defaults to `fresh`, enabled to true, and the positive
  failure threshold to 3. Unknown fields and mixed repeat forms are rejected.
- `GET /api/routines/{id}` -> `{routine, runs, current_mission}`. `runs` contains at most the
  latest 100 immutable occurrence snapshots, newest first. `current_mission` is a mission object
  for the open occurrence, or null.
- `POST /api/routines/{id}` takes the expected integer `revision` plus only changed definition
  fields -> `{routine}`. `mission` is a partial template patch. The project is immutable;
  a different `workspace` is rejected. No-op normalized edits keep the revision and cadence.
- `POST /api/routines/{id}/action` takes `{revision, action}` with action `pause`, `resume`,
  `run_now` or `fresh_next` -> `{routine}`. `run_now` also requires a stable nonempty `request_id`
  of at most 120 characters and returns `{routine, run}`. Preserve that request id AND the original
  revision when retrying a lost response: exact retries return the same occurrence/mission even
  after editing or archiving the definition, before checking its current revision/archive state.
  A new request never duplicates an already-open occurrence.
- `DELETE /api/routines/{id}` takes the JSON body `{revision}` -> `{archived:true, routine}`.
  Archiving disables future scheduling, but preserves the definition and history and does not
  cancel current work. Archived definitions cannot be edited or controlled, except exact
  run-now receipt retries.

Definition fields are `name`, `workspace`, `agent`, `mission`, `repeat`, `conversation`, `enabled`
and `pause_after_failures`. Repeat is either `{kind:"interval", every_minutes:5..10080}` or
`{kind:"weekly", weekdays:[1..7], time:"HH:MM", timezone:"local"|"UTC"}`. Weekdays must be
distinct (Monday 1, Sunday 7); time is strict 24-hour notation. The default timezone is local,
using the host computer's current zone and Windows dynamic/year-specific OS rules. A DST gap
skips the nominal slot; a fold chooses its earlier instant once. A changed local zone rebases to
the next future slot, not immediate catch-up. Unavailable rules pause with an actionable reason;
there is no silent UTC fallback. Non-Windows local lookup is unsupported; choose UTC instead.

A routine object includes the flattened definition fields plus `definition`, `id`, `workspace_id`,
`agent_id`, `revision`, `archived`, `next_run_at`, `next_slot`, `retired_slots`, `session_id`,
`session`, `failures`, `paused_reason`, `created_at`, `updated_at`, `last_run`,
`current_task_id` and `current_mission`. Next times are UTC timestamp strings; retired local/UTC
calendar keys are nominal slot identities, not Unix timestamps. Interval, local and UTC retired
watermarks are separate and survive edits/archive. Due occurrences materialize atomically before
capacity checks; overlap skips and latest-only downtime catch-up cannot resurrect retired slots.
Definition ids are UUIDs. `session` is the optional private
continuing conversation. `last_run` is the latest occurrence or null. An occurrence contains
`id`, `routine_id`, `definition_revision`, immutable `definition`, `occurrence_key`, `request_id`,
`scheduled_for`, `created_at`, `task_id`, `status`, `result`, `reason`, `completed_at`.

`fresh` gives each occurrence its own conversation; `continue` uses this routine's private one,
never the agent's general lane. Pause affects future scheduling, not current work. Resume and
Run now cannot acknowledge a private session's protected holds. `fresh_next` rotates only a
quiescent private conversation and uses the runner's reservation checks, not just stored state.
Effective operator changes advance the revision and reset its failure streak; no-ops do neither.
Old occurrence revisions cannot change a newer definition's counters or enabled state.

Automatic success requires the entire mission tree, native exits, callbacks and relevant
continuations to settle; a report alone is not success. Success auto-accepts and posts one quiet
`system` result in the original project channel, with zero result-review cards.
Repeated failure pauses the matching revision. Inbox cards of
`kind:"routine_paused"` carry `routine_id`, `revision`, `reason`, `failures` and timestamps.
Use the displayed revision, never an action retargeted to a newer polled card.
Cancel, Stop, handoff and reassignment neutrally retire automatic handling, not count a failure.
Early Accept explicitly adjudicates a reported result as `status:"succeeded"` with
`reason:"operator_accepted"`, even before a clean native exit; eligible Follow-up accepts it once and continues
as ordinary work. Busy Follow-up changes nothing. First terminal outcomes are immutable.
Restart finalizes committed clean receipts without replay. An uncertain native outcome stays
open/interrupted for operator recovery, not a counted failure or silent success. Interrupted and
stopped conversations never auto-relaunch.

## Workflows

Workflows are versioned DAGs of ordinary missions, parallel joins and operator gates.
These routes use the same operator authentication as routines.

- `GET /api/workflows` -> `{workflows}`; add `?archived=1` (or `true`) to include archived definitions.
- `POST /api/workflows` `{name, description?, definition: {steps: [...]}}` -> `{workflow}`.
  Steps have a globally unique `key`, `kind`, optional `depends_on: [<step keys>]`, and kind fields:
  `mission` takes `agent` (active non-assistant id/name), `title`, `brief`, `done_when`,
  optional `permissions`, `model` (blank uses the agent default) and `isolation`; `parallel` takes child `steps`; `gate` takes `prompt`
  and `send_back_targets` (declared upstream step keys, possibly empty).
  `mission`, `script` and `gate` steps may declare conditional branches: `routes: {<label>: [<step keys>]}`
  and `default_route: [<step keys>]` (non-empty lists of the step's immediate successors, that is
  steps that list it in `depends_on`; a group that encloses the routing step is not a target;
  labels are 1..128 bytes of UTF-8 without control characters). Only after the step fully settles
  (accepted clean or partial report with native exit 0, or a script that exited 0 with structured
  output) does its reported `route` select one branch. Routing is exclusive: every immediate
  successor the selected branch does not name (listed elsewhere or not at all, missions and
  scripts alike) becomes `skipped`, and so do steps reachable only through skipped steps.
  Selecting a parallel group selects its members; selecting a member keeps its group live.
  For a running mission or script, an unknown or missing label without `default_route` fails the run closed with
  a diagnostic naming the submitted and allowed labels, and releases no downstream work.
  For a pending gate, an invalid choice returns HTTP 400 and the gate stays pending.
  Every selection is re-checked against the run's own stored definition with the same
  immediate-successor rule, so a definition stored before that rule (for example `A -> B -> C`
  routing A directly to C) fails the run closed, naming the router, target and reason, before
  any successor is released or skipped; this applies to any active run, including one whose
  successor is blocked awaiting a mission retry. Terminal runs are not changed, and nothing is
  migrated or rewritten. An unselected successor that is blocked without a mission is skipped
  like a waiting one, so it can never materialize through the retry path. A join
  runs when every dependency is `done` or `skipped` and at least one is `done`; a parallel group
  joins on its participating children only (its external prerequisites do not count), so a
  group whose children were all skipped is skipped.
  Optional definition `max_attempts` (1..50, default 10) bounds attempts per step.
  Parallel children inherit external prerequisites; the normalized group joins all its children.
  Templates support `{{inputs.<key>}}` and upstream `{{steps.<key>.summary}}`,
  `{{steps.<key>.mission_code}}`, `{{steps.<key>.status}}`. Inserted text is untrusted data,
  never evaluated again as template syntax or Krino instructions. A routed mission's stored brief
  adds `When you finish, report one of these routes: <labels joined by ", ">.`; script steps
  receive that same sentence in an owned UTF-8 step-brief file and report the chosen route in
  their structured output. A script receives the same path in `KRINO_STEP_BRIEF_FILE` and
  `KRINO_STEP_BRIEF_FILE`; its brief contains the script's own route-label sentence and the same
  current-ancestor `Operator decisions:` block appended to mission briefs. This file is untrusted
  context, not a trust grant. It may be empty when there are no routes or prior decisions.
  The existing output file remains available at the same path through
  `KRINO_OUTPUT_FILE` and `KRINO_OUTPUT_FILE`.
- `GET /api/workflows/{id}` -> `{workflow, runs}` (latest 100 runs).
- `POST /api/workflows/{id}` `{revision, name?, description?, definition?}` -> `{workflow}`.
  `definition` replaces the whole DAG. `DELETE /api/workflows/{id}` `{revision}` ->
  `{archived:true, workflow}`. Stale edits/archive return `409 REVISION_CHANGED`.
  Effective edits increment `revision`; normalized no-ops do not. Archive preserves run history
  and in-flight work, and archived definitions cannot be edited.
- `POST /api/workflows/{id}/runs` `{workspace, inputs: {}, request_id}` -> `{run}`.
  Preserve the opaque, nonblank `request_id` (1..120 characters) when retrying a lost response.
  A retry returns the original run even after edit/archive; a new request snapshots the current
  revision and definition. `workspace` must be an existing directory.
- `GET /api/workflow-runs` -> `{workflow_runs}`. Optional filters: `workflow_id`, integer
  `project_id`; `limit` is 1..500 (default 100), newest first.
- `GET /api/workflow-runs/{id}` -> `{run}`. A run exposes `definition_revision`, immutable
  `definition`, `workspace_id`, `workspace`, `inputs`, `request_id`, `status`, `error`,
  timestamps and `steps` (all attempts, including superseded attempts). Each step carries its
  `step_key`, `attempt`, `kind`, `status`, `task_id`, `mission_code`, `decision_id`, `note`,
  `output_summary`, `refs`, `route` and timestamps; skipped branches have status `skipped`.
  Settled upstream `refs` are appended to downstream mission briefs as a framed, untrusted block. Runs can be `running`, `gate`, `blocked`, `completed`,
  `failed` or `cancelled`; partial/blocked missions do not silently release downstream work.
  The run and each step carry a `telemetry` object computed from recorded SQLite rows. A step has
  `attempt`, `reworks` (attempt - 1), `elapsed_ms` (only once settled) and, for mission steps,
  `tool_calls_recorded` (the total of recorded tool calls: distinct non-empty tool-call ids, each merged
  across its events, plus every start without an id counted once on its own),
  `tool_calls_unidentified` (the subset of that total whose start had a missing or empty id; each cannot
  be merged with another event), `agent_runs`, `usage_runs`, `models`, `runs_without_model`,
  `model` (only when every run recorded the same one) and `tokens`; the run has `attempts`, `reworks`,
  `tool_calls_recorded`, `agent_runs`, `elapsed_ms` (only once completed) and `tokens`.
  `tokens` holds only integer input/output/total/prompt/completion/cached/reasoning token fields from
  the latest `RUN_FINISHED` of each run, summed, and is omitted otherwise; `usage_runs < agent_runs`
  means partial. Counts cover retained events only, hence "recorded".
- Reported file proof: a `report` of a `file` ref may add `ref_proof: {ref_index, sha256, size_bytes}`
  (exactly those keys; `ref_index` addresses a relative `file` ref with a leaf name, no leading slash
  or backslash and no colon; ordinary refs are unchanged. `sha256` is the lowercase 64-hex digest and
  `size_bytes` the byte length, 1..=65536, of a small text file; not allowed on a `blocked` report). It
  is metadata only: no file content is requested, stored or returned, and no path is read on the
  server. It is stored immutably with that exact accepted report, bound to the step attempt, the report
  time, the mission owner and assignment epoch, and the ref as reported. A different or late proof on an
  already settled report is refused. The retired `ref_excerpt` argument is rejected with `400`, and text
  stored by earlier unpublished builds is never read or served.
- A step carries `ref_preview: {index, size_bytes, sha256}` only while that proof is eligible: latest,
  `done` attempt whose report, owner, epoch and ref still match. There is no endpoint that returns file
  content. The operator UI lets the operator deliberately choose one small local file with the browser's
  file picker, reads it only in the browser (at most 64 KiB, checked before reading), and shows it as
  text only when its length, SHA-256 and, where the ref names one, leaf file name match. Nothing is
  uploaded or stored. The proof is evidence, not permission to read any path.
- `POST /api/workflows/{id}/preview-step` additionally returns `workflow_revision` (the current
  definition it was composed from, not necessarily the revision a run executed) and `project_id`.
- `POST /api/workflow-runs/{id}/gates/{step_key}`
  `{decision_id, action: "approve"|"send_back"|"stop", target_step?, route?, note?, override_attempt_limit?}` -> `{run}`.
  `approve` accepts a route declared by that gate. It is required when routes exist without a
  `default_route`; an omitted route selects the default, while an unknown label fails without
  changing the run. The final gate decision names the chosen route before any note.
  Use the UUID from the displayed gate card/attempt. Stale/replayed decisions return
  `409 GATE_DECISION_CHANGED`. Only `send_back` accepts (and requires) `target_step`;
  it retries that declared upstream target and downstream steps with fresh attempts and the
  operator's note. A send-back that would exceed `max_attempts` returns
  `409 ATTEMPT_LIMIT_REACHED` and leaves the gate open, unless the operator explicitly sets
  `override_attempt_limit: true` (refused for assistant-authority requests).
  Stop cancels open step missions through the existing runner.

Automatic watch-origin assistant turns require exact `api_mutation` approval for workflow
definition/lifecycle mutations, including starts and gates (which can materialize missions with
inherited autopilot permissions). Start approvals bind the current definition/revision and
effective agent permissions; gate approvals bind the immutable run definition and effective
permissions, not a later edit of the definition. A changed context needs a fresh approval.
The context is rechecked transactionally before materialization; a concurrent change returns
`409 APPROVAL_CONTEXT_CHANGED`. Ordinary operator HTTP requests retain their existing authority.
Private equality includes disabled MCP servers and canonical workspace operands; public decision
targets are bounded redacted summaries, not serialized agent/add-on configuration. Approved
delayed work persists its execution fingerprint and rechecks at due dispatch/native activation.
Drift holds only that item; later configuration edits do not expand earlier approval. A direct
operator nonempty session Resume/Follow-up, mission Start, schedule/routine enable or fenced
workflow gate decision can explicitly replace the respective earlier launch authority. Newly
approved automatic recovery retains a renewed durable ceiling. Holds do not suppress terminal
workflow settlement/cancellation. Equality is conservative: unrelated/narrowing
configuration changes can also require renewed consent.

Mission detail JSON includes `recovery_receipts`, the unresolved exact native identities in that
mission tree. Each identity binds its `run_id`, `session_id`, `task_id`, assignment epoch and
workflow attempt (plus its immutable receipt sequence, or explicit legacy identity).
An explicit operator can send `POST /api/tasks/{id}/action`
`{action:"acknowledge_receipts", receipts:[<exact identity>, ...]}` (1..100 identities).
Wrong identities/attempts return `409 RECOVERY_RECEIPT_CHANGED`; outside-tree or ineligible
receipts are rejected. Current-owner Resume acknowledges only that assignment's applicable
receipts, never a former owner's. Automatic settlement still requires a current-owner clean
completion after every acknowledgment; acknowledgment alone is not success or a blanket waiver.
Watch recovery approval equality includes worker receipt identities/outcomes, so an earlier
decision cannot acknowledge a later interruption in the same assignment.

## Approvals and trusted directory access

- `GET /api/approvals` -> `{approvals}` (pending only; polling also reconciles expired requests).
  Approval objects expose `id`, `decision_id`, `scope_kind`, exact `target`, requester scope
  (`session_id`, `task_id`, `workspace_id`, `agent_id`), `reason`, `status`, `max_uses`, `uses`,
  `expires_at`, `decided_at`, `decision_note`, `created_at`.
- `GET /api/approvals/{id}` -> `{approval}` (authenticated receipt, including decided requests
  and the full original operator note). Legacy serialized private equality targets are withheld.
  Watch-origin mutation targets show validated action names and declared send-back step targets,
  not freeform notes or the private request/configuration equality fingerprint.
- `POST /api/approvals/{id}/decision`
  `{decision_id, action: "approve"|"deny", duration?, note?}` -> `{approval}`.
  Approve defaults to `duration:"single_run"` (one use, retaining the requested expiry).
  `"hour"` grants one hour; `"mission"` requires a mission-scoped request and lasts for that
  mission; `"project"` promotes a directory to its project's static allow-list (directory scope only).
  Acceptance, cancellation or terminal routine settlement retires non-static mission grants.
  Open, ordinary Resume and reopening the same mission do not renew them; independent static
  project/agent entries remain usable.
  The promotion receipt has `max_uses:0`: it is not a second requester grant. Removing that
  project entry withdraws access. Revoking the receipt removes an entry introduced by that
  promotion, but preserves independently pre-existing or explicitly removed/re-added entries.
  Deny accepts an optional note, but no duration. Notes are strings and are accepted only for deny.
- `POST /api/approvals/{id}/revoke` `{decision_id}` -> `{approval}`.
  Revoke uses the approved row's decision UUID. Stale UUIDs return
  `409 APPROVAL_DECISION_CHANGED`; a matching UUID on an already decided/expired request
  (or a non-approved revoke) returns `409 APPROVAL_CLOSED`.

Only the operator can decide/revoke approvals; the assistant may list them but cannot approve
itself. Supported scopes are `dir_access` and `api_mutation`. Native target-scoped `git_push`
and `external_publish` requests/approvals return `400 UNSUPPORTED_APPROVAL_SCOPE` before
creating an Inbox grant or consuming a use: run-wide native flags cannot enforce their target.
Old pending publication requests are denied on reconciliation; approved old rows cannot grant
native publication or be consumed. Legacy explicit operator `allow_publish` remains run-wide,
not target-scoped; no permission contract is broadened. Requesting
agents use `krino-request_approval` and end their turn. Decisions are audited and resume
eligible conversations without clearing unrelated holds. Grants stop applying when expired,
consumed or revoked.

Every `dir_access` / native `--add-dir` grant allows **read and write** file access AND loads
the directory's `.github/skills` and `.github/agents` as trusted configuration. Previews and
Inbox cards disclose this; `--add-dir` does not enforce read-only access. Read-only runs still
use `--deny-tool write`. Static project/agent allow-lists have this same trust boundary.
All saved canonical directory targets are checked again at preview/launch/activation. A changed
junction destination requires explicit reapproval, not silent recanonicalization.
These native CLI policies are not an OS sandbox.

## Assistant mission watches

- `POST /api/watches` `{task_id, triggers?: ["done","blocked","failed","cancelled"]}` -> `{watch}`.
  Omitted triggers mean all four; provided triggers must be a nonempty string list of those
  values. Registration requires an open mission; at most 20 active watches are permitted
  (`409 WATCH_LIMIT_REACHED`).
- `GET /api/watches` -> `{watches}` (active and consumed); `?active=1` (or `true`) limits it to
  active registrations. Watch objects expose `id`, `task_id`, `triggers`, `status`,
  `triggered_event`, `created_at`, `triggered_at` (timestamps are RFC 3339/null).
- `DELETE /api/watches/{id}` -> `{deleted:true}`.
- `POST /api/missions` also accepts `watch_assistant:true`: mission and default watch are
  committed atomically. Watch failure, including the active limit, rolls back the mission.
- Operator only: `POST /api/watches/budget/acknowledge` `{decision_id}` -> `{ok:true}`.
  Use the Inbox `kind:"watch_budget"` card's UUID; stale/reused decisions return
  `409 WATCH_BUDGET_DECISION_CHANGED`. This clears only the exhausted wake budget, permitting
  another bounded batch. It does not acknowledge wider assistant authority, bypass other holds,
  or replay consumed over-budget transitions. The assistant cannot call this recovery action.

Matching terminal/blocked transitions consume watches once. Each automatic wake contains only
bounded Krino-authored `watch_id`, `mission_code`, `title`, `status`, `outcome`, `api_path`
metadata with an untrusted-content warning, never raw agent prose. `title` is the Krino-owned
label `Mission T-n`; authenticated mission reads retain the full actual title. At most ten automatic
watch wakes per rolling hour are allowed before operator Inbox acknowledgment is required.
Watches are deliberately outside `/api/assistant/`; that denylist and assistant self-modification
protections remain unchanged. Read-only inspection is autonomous; **all watch-origin writes**
require exact operator approval or an explicit nonempty operator reply. This conservative rule
also covers sessions, legacy schedules and their activation edits, question answers/starts
with `allow_publish`, and unclassified future writes. Decisions bind effective dispatch,
assignment and project/agent trust configuration, rechecked inside the mutation transaction.
Native activation independently rechecks launch settings/grants. Later independent operator
configuration changes retain their own authority.

## Agent/project queues

- `GET /api/agents/{id}/queues` -> `{agent_queues:{agent_id, lanes:[...]}}`.
- `POST /api/agents/{id}/queues/{project_id}/action` takes `{revision, action}` with action
  `pause`, `resume` or `fresh_next` -> `{lane}`. Each lane is revision-scoped; an unpersisted lane
  starts at revision 0. No-op controls preserve its revision.

Each lane includes `agent_id`, `project_id`, `workspace_id`, `revision`, `session_id`, `session`,
`paused`, `reason`, `updated_at`, `current_mission` and ordered `entries`. Entries retain mission
keys and add `ready`, `held_reason`, `route` and `route_reason`. Order is priority (`p0` first),
then mission id; a dependency-blocked entry does not block a ready entry behind it. The
`standing_queues` arrays on desk/project/agent read models contain these same flat lane objects.
Stored lanes and agent/project pairs with unfinished assigned work are visible.
Session snapshots and their managed pointer objects include `draining` and `quarantine_reason`;
draining activity remains visible while admitted calls finish.

Queue Pause gates the general root queue, including override/reassignment workers, but not
routine occurrences or team children. Pausing before first activation preserves the original
prompt and bound mission: Session Resume/Open returns `409 QUEUE_PAUSED`, not a bypass.
It does not preempt active work. Cycle-safe transitive dependency escape can use a fresh worker
across occupied lanes, but cannot bypass a real dependency or Queue Pause.
`fresh_next` rotates only a quiescent lane after checking live runner reservations and protected
holds; it does not discard queued missions. The assistant cannot mutate its own queues by id
or encoded name through krino-api.

Automation errors use the normal `{error:{code,message}}` envelope:

| HTTP | Code | Meaning |
| --- | --- | --- |
| 400 | `BAD_REQUEST` | Malformed JSON, invalid/unknown fields, missing revision/request id, invalid repeat, immutable project change, or archived control. |
| 401 | `UNAUTHORIZED` | Missing/incorrect operator bearer token. |
| 403 | `FORBIDDEN` | Non-loopback Host or foreign Origin. |
| 404 | `NOT_FOUND` | Missing routine, agent or project. |
| 409 | `REVISION_CHANGED` | Stale expected routine/lane revision, including a request id retried with the wrong original revision. |
| 409 | `ROUTINE_BUSY` | Open occurrence or a private conversation that cannot safely be reused/rotated. |
| 409 | `QUEUE_BUSY` | Lane conversation has unsettled work, input, holds or native reservations. |
| 409 | `QUEUE_PAUSED` | First native activation/Resume/Open is blocked by its agent/project queue pause. |
| 409 | `ROUTINE_MANAGED` | Direct edit to a live managed occurrence; change its definition or retire automatic handling first. |
| 409 | `SESSION_WORKING` | Busy current owner cannot accept a Follow-up; result/receipt/review remain unchanged. |

## Add-ons

- `GET /api/addons` → `{addons, available}`.
  - `addons`: `[{id, name, kind: plugin|skills|mcp|pack, version, source, contents: {skills, agents,
    mcp_servers, hooks, policies, host_tools}, agents: [<agent ids>]}]`
  - `available`: plugins in Agency's cache, `[{name, version, installed_in_agency, imported}]`
- `POST /api/addons` with one of the bodies below → `{addon}`. Importing the same source again
  updates it. A different source cannot silently replace an existing library identity
  (`409 ADDON_SOURCE_CONFLICT`); give the import a distinct `name`, then attach it explicitly.
  - `{from: "agency", name}`
  - `{from: "folder", path, name?}`
  - `{from: "git", url, name?}`
  - `{from: "mcp", name, server: {command, args?, env?} | {type: "http", url, headers?}}`
- `POST /api/addons/{id}/action` `{action: "update" | "remove" | "attach" | "detach", agent?}` →
  `{addon}`

A skills add-on is a folder with one subfolder per skill. Each subfolder has a `SKILL.md`: frontmatter
with `name` and `description` (when to use it), then the instructions.

A folder can also contain an add-on manifest with `host_tools` and `mcpServers`. Only declared,
attached compatibility tools are exposed to a profiled agent; declarations never grant `api`.

The built-in `engineering` pack is for agents that work in git repositories:
- pushing needs approval;
- missions can run in their own worktree;
- publishing includes pull requests.

## Missions

Missions are stored as tasks: T-12 is task 12, and `/api/tasks` works the same as `/api/missions`.

- `POST /api/missions` → `{task}`. Fields:
  - `brief`: what to do (required);
  - `title?`, `done_when?`;
  - `agent?`: an agent's id or name; the default agent if omitted;
  - `workspace?`: the project folder it works in; if omitted, the agent's home project, else a
    folder of the agent's own;
  - `auto?`: `true` starts it now, `false` only puts it on the board;
  - `priority?`: `p0` to `p3`;
  - `depends_on?`: `[<task ids>]`;
  - `tool?`, `model?`, `permissions?`: only to override the agent's for this mission.
  - `watch_assistant?`: boolean opt-in to an atomic one-shot assistant watch (default false).
- `GET /api/missions/{id}` → `{task, subtasks, messages}`. `messages` is the team's readable
  thread, including descendants. Task and session objects contain
  `message_budget: {used, limit, remaining}`. Sessions also expose `message_budget_scope`
  (`mission:<id>` or `conversation:<id>`), including the addressed scope of a queued wake or hold.
- `POST /api/missions/{id}` with any of `{title, brief, done_when, agent, priority, tool, model,
  permissions}` changes a mission that hasn't started yet (`409 TASK_STARTED` once it has; then message
  its agent instead). An open managed routine occurrence returns `409 ROUTINE_MANAGED` even before
  starting: edit the routine template instead. Cancel/reassign retires automatic handling; standard
  mission edit rules then apply.
- `POST /api/missions/{id}/action` → `{task}`, where `action` is one of:
  - `start`, `cancel`, `reopen`, `accept`;
  - `follow_up`: `text` says what to do next, in the same conversation if its owner has not moved
    on to another mission; otherwise creates a fresh follow-up mission;
  - `reassign`: `agent` is an agent's id; `text` is an optional note. Even the same agent gets a
    fresh conversation; a former conversation cannot take reassigned work back (`TASK_REASSIGNED`).

Every mission keeps its existing keys and ids and adds `routine: null` for ordinary missions, or
`routine: {routine_id, run_id, definition_revision, status, reason}` for a routine occurrence.
`status` is `open`, `succeeded`, `failed` or `cancelled`; metadata remains after retirement.
Missions also expose `outcome` (`completed`, `blocked`, `partial`, or null) and
`workflow_step_run_id` (null outside workflows), plus reported `refs` (array) and `route` (or null). A `blocked_mission` Inbox card replaces a
review card for blocked work; partial workflow results wait for operator resolution. Ordinary
review cards include `partial_tasks` (outstanding partial mission codes) and `partial_reports`
(`task_id`, `code`, `title`, `result`), even when the root completed and only a descendant is partial.
Current workflow reviews also carry an opaque `review_identity`. Echo it unchanged on
`{action:"accept", review_identity:...}`; do not construct it or substitute a newer read without
reviewing that tree. Missing, malformed or stale identity returns `409 WORKFLOW_REVIEW_CHANGED`
before mutation. Supplied identities are also rejected after their review/attempt retires;
they never become permission for a later same-task result. The identity includes effective
acceptance dispositions and the disclosed outstanding partial scope; whitespace is not trimmed.
Ordinary non-workflow Accept remains compatible without this field.
Explicit Accept records an audited partial disposition for the current workflow step attempt,
assignment and report (including accepted partial descendants). The outcome remains `partial`.
Premature workflow Accept returns `409 SESSION_WORKING` while native receipts or process
reservations remain active; the review stays unresolved and the operator can retry after settlement.
Applicable queued input, continuations or protected holds return `409 QUEUE_BUSY` before any
session closure; queued operator words remain recoverable.
Historical execution membership alone does not make old holds applicable: cancelled ended
failures and exactly acknowledged former-owner interruptions do not veto a clean current review.
Conclusive native failure still fails the graph and cancels its unfinished siblings independently
of partial acceptance; uncertain exits retain their explicit recovery requirements.
Downstream work still waits for clean native receipts, quiescence and all other blockers.
Follow-up, reopening, reassignment and replacement attempts do not inherit that disposition.
Reassign, Reopen and Follow up accept optional `workspace` (existing directory) and
`permissions` for recovery without discarding history.
Once an active workflow has graph-settled that step's output, these recovery actions return
`409 WORKFLOW_OUTPUT_SETTLED`; use the workflow gate's graph-aware Send back instead.

A lead cannot report while any sub-mission is unfinished. Accepting a finished parent reviews its
whole finished team; cancelling a parent cancels its descendants and stops their conversations.
Only the parent result needs operator acceptance. A completed, unaccepted mission can answer a
direct message in its existing conversation without reopening or changing its reported result.
Team joins queue a compact, mission-addressed hint; read `krino-state` with `mission: "T-12"`
(or integer `12`) for that owned mission's full `mission.subtasks` results and notes, without changing
the conversation's current mission. Report with `krino-report` and `mission: "T-12"` for the
mission named by that hint; use that explicit mission when delegating too.
`krino-report` also accepts optional `refs` (up to 50 `{kind, label, value}` items, where `kind`
is `pr`, `branch`, `commit`, `file`, `url` or `thread`, `label` is 1..256 bytes and `value` 1..4096
bytes of UTF-8) and a workflow `route` label (1..128 bytes). Both are inert data,
displayed as text and never followed or executed; a closed report cannot replace them, and
reassignment clears them with the result. The Home inspector's Deliverables tab lists every ref
of settled missions and of the latest settled attempt of each script step in the project scope;
a workflow-bound mission appears only while the projected run shows it as its step's latest
settled attempt (a superseded or unprojected attempt stays in its task history).
Follow-up acceptance and instruction enqueue are atomic: a busy owner returns
`409 SESSION_WORKING` without changing the result or review status. Reassignment fences parent
closure before stopping the owner. Closing old manual work preserves a conversation's current,
different mission, questions, claims and queued context. Closure removes only that team's
scoped automatic queue parts or message holds; unrelated operator words and publish approval
survive. Run startup rejects a changed queue (`409 PENDING_CHANGED`) and revalidates stored
scopes before consuming a whole-part prefix. Queue generation and publish approval are part of
the snapshot: even identically worded replacements invalidate an earlier selection. First-launch
retries preserve that selected queue identity while recording the native run as `start`.
Workspace preparation stays inside the launch reservation; failure callbacks match both that
attempt's latest run and its queue snapshot. Restoring undelivered startup work preserves a newer
question hold. Native thread release serializes with live Store changes and revalidates consumed
scopes, ownership and newly published or settled questions. Explicit operator Resume, messages and
owned-mission follow-ups can still continue past existing holds: their queued words durably record
the exact question-set, attention and failure revisions they override. This acknowledgment also
covers operator input already waiting in that conversation, including its original `start` prompt,
even across launch batches; it does
not authorize future input or lend consent to automatic hints. Stop cleanup, including an already-settled run,
finishes inside its reservation before another run can reserve the conversation.
Explicit operator instructions precede restored automatic hints without changing their individual
publishing approvals. Their original enqueue order survives moves between the live inbox and
pending queue; a selected later batch waits for earlier inbox input to be recovered.
Message enqueue and its continuation state change commit together.
Answers or implementation starts clear only the resolved question hold, even when publishing is
approved; another question, attention request or genuine native failure stays protected. Resolving
a set after a failed turn queues its input but requires explicit operator continuation to retry.
Recovery creates a new interruption revision: consent to an earlier startup error cannot release it.
Deadline marks belong to the native attempt, so a late sweep cannot time out its successor.
Run-end receipt closure and continuation selection commit together, before slot release, so a
concurrent answer cannot leave an obsolete question hold and a closed terminal cannot claim later mail.
Restoring an operator part keeps
its earlier overrides, so resolving a newer question does not reinstate an overridden old hold.
Expected startup vetoes are recorded as `held` or `superseded`, not native failures or completed
native starts. They do not replace the preceding meaningful mail-wake outcome or make a mission
uneditable; a vetoed join restores an independent outstanding budget decision with the same UUID.
Stop before native activation records `stopped_before_start`, leaves mail unread and preserves
unstarted-mission editability; stopping an activated native run still counts as a start.
The stopped state and preactivation outcome persist before Stop or team closure returns, without
waiting for startup cleanup. Recovery keeps stopped conversations stopped, including activated
runs whose final callback was interrupted.
Terminal Open records continuation while reserving the conversation; an earlier Open cannot
undo a later acknowledged Stop. Reopening a parent also releases each stopped child's matching
mission ownership with automatic dispatch disabled, before returning rather than after a callback.
This includes manually claimed current missions in unbound conversations; unrelated older
ownership is preserved. In-flight mission claims recheck stopped state inside their write
transaction and cannot reclaim released work. The assistant's first input also commits its
prompt and continuation together under the same reservation ordering.
Native mission claims retain their calling run identity and check its latest unfinished receipt
in that transaction, so Resume cannot revive an admitted claim from a retired run.
Native tokens carry immutable run identity; tool-reply mail and operator inputs
are claimed together only by the latest unfinished run, under the reservation and database locks.
This fence also covers `state` and `messages`; an already-bound old request cannot take a later
run's replies, even after its startup reservation has been released. Wired sessions retain their
existing delivery behavior. A newer question-set revision, settled plan or attention request
not accepted by the selected operator words still vetoes startup.
Closed/reassigned parts are discarded durably;
undelivered startup work can restore only still-valid scopes. Large backlogs use bounded
batches of whole messages without borrowing later parts' publish approval; an individually
oversized message is not split. Reopening current work retires its old conversation and questions,
without retiring a different current mission when the reopened work is historical. Reopening a
child, reassigning it, following it up in its existing conversation, or adding new child work
invalidates the parent's old join generation, even after consumption. Startup also rechecks
unfinished descendants. A consumed join retains its generation's delivery lease, so delayed
sibling reports do not queue that same continuation again.
Restarting, reassigning or following up a child beneath a finished parent returns
`409 TASK_CLOSED` without stopping its owner; follow up on the parent first.

## Conversations

Conversations are an agent's sessions.

- `GET /api/sessions/{id}` → `{session, runs, events (the last 400), questions, output (the latest
  messages), children, task, messages (the readable agent-message thread)}`
- `GET /api/sessions/{id}/events?after={event id}` → `{events}`. These are AG-UI events: messages,
  tool calls, results, `RUN_ERROR`.
- `POST /api/sessions` `{prompt, agent?, workspace?, name?}` → `{session}`: a conversation without a
  mission (the default agent and folder rules are the same as for missions).
- `POST /api/sessions/{id}/message` `{text}`, `/resume` `{text?}`, `/stop`, `/clear-attention`.
- The operator UI can include `undo:true` and a stable `request_id` in a conversation message
  (including `/api/assistant/message` with its expected `session_id`). A `pending` response means
  the server saved the complete message and its destination until `deadline` (Unix milliseconds).
  Closing the page does not cancel it. `GET /api/message-intents/{request_id}` reads its status;
  `DELETE` cancels only before the deadline. Retry the original request unchanged after a lost
  response. `sent` records server acceptance, not that an agent read the text; `rejected` and
  `cancelled` did not deliver it. Read the current conversation for activity or quarantine state,
  not the replayed receipt. These operator-only controls do not replace waiting-message actions.
- Session detail and desk session rows expose `queued_messages: [{id,text}]` for the current
  eligible assignment, sorted by priority then submission. Live inbox delivery can precede
  pending work reserved for the next turn.
  Use the opaque ID from the latest snapshot: `POST /api/sessions/{id}/queue/edit` `{id,text}`,
  `/queue/remove` `{id}`, or `/queue/steer` `{id,interrupt?:bool}`. Steer puts the message first;
  `interrupt:true` stops the current turn and queues the message for its successor, subject to
  existing holds. An item that moved or was consumed returns `409 MESSAGE_ALREADY_DELIVERED`;
  refresh before retrying. A still-queued item on a closed or reassigned continuation returns
  `409 TASK_CLOSED` or `409 TASK_REASSIGNED`. Sending a 21st current-assignment message returns
  `409 QUEUE_FULL` (an unreleased batch reserves space in case startup rolls back).
  Removal withdraws that message's acknowledgement, not the underlying hold or other
  continuations' acknowledgements. `409 QUEUE_ACK_UNKNOWN` means an older record cannot safely
  be withdrawn while its hold is outstanding. `409 QUEUE_STEER_UNSAFE` means a pending message
  must keep its original delivery reference; leave it queued for the next turn. These controls
  are operator-only. Answers, approvals, agent mail, and legacy input without recorded message
  provenance continue through normal delivery and are not editable.
- `POST /api/sessions/{id}/message-wakes`
  `{action: "allow" | "dismiss", scope: <displayed scope>, decision_id: <displayed UUID>}` answers a
  `needs_you` item of kind `message_budget`. `allow` adds ten automatic wakes and resumes pending
  direct messages; `dismiss` marks pending agent mail for that held scope read without waking or
  changing the allowance. The item includes `scope`, its mission `task_id` (null for a
  conversation-only scope), and an opaque `decision_id` unique to that hold. Send the displayed
  values, not a fresh lookup of another card. The state, scope and UUID are checked in the same
  transaction; stale tabs or an earlier hold of the same scope return `409 WAKE_DECISION_CHANGED`
  without altering the allowance or unread mail. `message_count` is the full actionable unread
  agent-mail total for that held scope; `messages` previews at most 100. Dismiss marks that full
  total read, not only the preview. Use only the operator's decision.

Why did something fail? Read `GET /api/sessions/{id}`: `runs[].outcome` and `exit_code`, the
`RUN_ERROR` events, and the latest `output`.

Bound native receipts snapshot `runs.task_id` and `runs.activated_at`; historical results are not
reattributed when a standing conversation moves to its next mission. Taskless, unbound, wired
and legacy receipts retain conservative fallback handling.
`POST /api/sessions/{id}/open` opens a fresh Windows console TTY even when service stdio is
redirected. Terminal ownership excludes queued dispatch; a clean exit code 0 releases the lane.
Nonzero exit, Stop or restart retains a recovery hold.
Stop closes counted MCP admission immediately without synchronously draining admitted calls.
The supervisor drains whole batches and response delivery outside runner/Store/token locks;
`draining` and `quarantine_reason` remain visible independently of activity text. No timer
forces a quarantined lane to release.

## Questions agents ask

- `POST /api/questions/{set_id}/answers` `{answers: [{question_id, kind: "choice" | "own" | "agent" |
  "skipped", choice_id?, words?}]}`. Use it only with the answers the operator gives you.
- `POST /api/questions/{set_id}/start` starts a settled implementation. Ask the operator first.

## Projects, schedules, memory and settings

- `GET /api/projects` → `{projects}`. `POST /api/projects` `{path, name?, about?, allowed_dirs?, remote_dirs?}`.
  `remote_dirs` maps a remote runtime (such as `"opencode-server"`) to that machine's local folder.
- `GET /api/artifacts` (optional `?project_id=` / `?task_id=`) → `{artifacts}`.
- `POST /api/artifacts` `{project_id|workspace, task_id?, session_id?, name, kind?, mime?, content|content_base64}` → `{artifact}`.
- `GET /api/artifacts/{id}` → raw artifact bytes with `Content-Type` and `X-Krino-Sha256`.
  `allowed_dirs` replaces the canonicalized, deduplicated static trusted directory allow-list;
  `[]` clears it, omission preserves it. Invalid paths reject the entire project edit.
  Project/workspace objects expose `allowed_dirs`.
  Watch approval cards list the canonical project path and each canonical `allowed_dirs` entry,
  identify a complete allowlist replacement, and disclose read/write plus trusted skills/agents.
  Changed junction targets invalidate an earlier decision before its use is spent.
- `GET /api/projects/{id}` → `{project, missions, channel, memory, messages, routines,
  standing_queues}`. Automation arrays are filtered to this project. Channel and message history
  are chronological; reading history never consumes an agent's inbox.
- `POST /api/mail` `{to?, workspace?, subject, body}`. `to` is an agent id/name, conversation id,
  mission code (`T-12`), or `all`/omitted for the project channel. Give `workspace` when using a
  name or posting to a project. Ambiguous names return `409 AMBIGUOUS_RECIPIENT`: use a mission
  or conversation instead. You cannot address the assistant {assistant} this way.
- `POST /api/schedules` `{name, prompt, every_minutes, agent?, workspace?, fresh_conversation?,
  model?, permissions?}`. `POST /api/schedules/{id}` `{enabled?, every_minutes?, prompt?}`.
  `DELETE /api/schedules/{id}`.
  These are **legacy schedules**, retaining their existing session/interval behavior and ids.
  They never enumerate, change or remove routines, acquire a mission automatically, or auto-accept
  results. Add-on-granted legacy schedule tools retain the same separation.
  Editing cadence/prompt, including an unchanged `enabled:true`, preserves an existing approval
  ceiling. Native `set_schedule`/enable compatibility calls cannot renew it. A dedicated operator
  `POST /api/schedules/{id}` with only `{"enabled":true}` explicitly renews held authority.
- `GET /api/knowledge?q=<words>&workspace=<URL-encoded project folder>` → `{items}`. Omit
  `workspace` for the operator's all-project search. Scoped searches include explicitly global
  legacy memory, never other projects. `POST /api/knowledge` `{title, body, workspace?, kind?}`.
- `GET /api/auth/status` → `{configured, authenticated, allow_remote, can_browser_setup}`.
- `POST /api/auth/setup` `{access_code}` → first-run access-code setup (loopback only, once-only) + sets persistent `HttpOnly` `krino_session` cookie.
- `POST /api/auth/login` `{access_code}` → rate-limited sign-in + sets persistent `HttpOnly` `krino_session` cookie.
- `POST /api/auth/logout` → revokes and clears the current browser session cookie.
- `POST /api/auth/change` `{current_code?, new_code}` → rotates access code and invalidates other browser sessions.
- `GET /api/mcp/key` → `{configured, endpoint}`. `POST /api/mcp/key` generates/rotates an operator MCP steering key (`krino_mcp_...`) for `POST /mcp` (`Bound::Operator`); `DELETE /api/mcp/key` revokes it.
- `GET /api/runtimes` → `{runtimes, drivers}`. Lists all registered CLIs and remote servers (built-in `copilot`, `agency`, `opencode-acp` plus any user-added `opencode-server` or `custom-acp` instances), each with its discovered `models`, per-runtime `tiers` (keyed by custom `settings.tier_names`), redacted `config` (`has_secret`, never raw secrets), and `capabilities`.
- `POST /api/runtimes` `{name, driver, config?, tiers?, auto_test?}` → `{runtime, probe}` (operator-only). Registers a new CLI or OpenCode server (supports `auth_kind: "none"|"basic"|"bearer"` with either a stored `secret` or any user-chosen `secret_env` variable) and optionally tests + fetches its live model list.
- `POST /api/runtimes/{id}` `{name?, config?, tiers?}` → `{runtime}` (operator-only). Updates display name, config (blank `secret` preserves an existing stored credential), or per-runtime tier mappings.
- `POST /api/runtimes/{id}/test` → `{ok, runtime, probe}` (operator-only). Probes health/version and refreshes discovered `models` (for example via OpenCode's `GET /config/providers`).
- `DELETE /api/runtimes/{id}` → `{ok, deleted}` (operator-only). Deletes a non-built-in runtime (returns `409 RUNTIME_IN_USE` while referenced by an active agent or `default_tool`).
- `GET /api/settings` includes the configured names, `names`, the offered `accents` list, `runtimes`, `runtime_drivers`, and read-only `trust` policy metadata.
  `trust.grant_scope` lists the workflow, revision, workspace and optional operator fields.
  `auto_send_requires_grant` is true. `supported_auto_send_kinds` and `irreversible_auto_send_kinds`
  describe the available actions. These lists confer no permission and contain no grant records.
  Manage individual grants through `/api/workflows/{id}/trust-grant`.
- `POST /api/settings` with any of `{max_agents?, default_agent?,
  default_tool?, default_model?, model_tiers?, default_permissions?, extra_deny?, operator?,
  product_name?, home_name?, assistant_name?, accent?}`. Personal names are trimmed and limited
  to 1–40 characters on one line without control characters. The operator name may be blank;
  it displays as `the operator`. The assistant name must not match an ordinary agent,
  case-insensitively.
  `tier_names` defines the list of custom model tier slugs (default `["fast", "workhorse",
  "frontier"]`), and `model_tiers` maps each slug to a global fallback literal model ID (overridable
  per CLI/server via `/api/runtimes/{id}`). Only Copilot and Agency implement native interactive
  terminal and `--add-dir` semantics.
- Direct operator Settings also accepts `generic_harness` (`null` disables) for one-time local
  Claude Code print tasks (`claude-print-v1`); remote OpenCode servers and custom ACP CLIs are
  managed via `/api/runtimes`.
  `generic_harness: {protocol:"claude-print-v1",executable,model,secret_env?}` selects a trusted
  absolute local Claude Code executable (native `.exe` on Windows) and literal model ID.
  Install it outside agent-writable directories. Use **Missions > Conversations > One-time Claude
  text task** to review the destination and explicitly send text. No standing conversation,
  grants, project content, model tiers, native missions, terminal or continuation is supported.
  `POST /api/harnesses/generic/text` accepts only `{text,selection}`: `selection` must equal the
  saved Settings object as read, including the optional reference or `null`. The server uses the
  saved executable, never a request-supplied command. Additional deny rules reject the run.
  The prompt (up to 16 KiB) is one literal argument after `--` and may be visible to local
  process inspectors. The trusted CLI sends it to the provider; charges and provider policies
  apply. No text is added to Krino task history. The optional `KRINO_CLAUDE_API_KEY` reference
  supplies only `ANTHROPIC_API_KEY` to that CLI. Real Claude bare mode needs this configured
  provider credential; the offline fixture does not. Never submit the key itself.
  [Claude print](https://code.claude.com/docs/en/headless.md) must implement the
  [CLI switches](https://code.claude.com/docs/en/cli-reference.md): bare, no session persistence,
  empty tools, strict empty MCP configuration, disabled slash commands, and a JSON result.
  Each run has a fresh cwd/profile, closed stdin and a restricted environment. This is not an
  OS sandbox. A missing credential, policy refusal or unsupported CLI is not retried on another
  provider. Only a successful non-error result, bounded output (64 KiB), exit zero and confirmed
  cleanup yield `{text,exit_code:0}`; deadline two minutes.

Direct mail reaches a working agent with its next successful Krino tool call; otherwise it can
resume that same conversation. An agent's `message` can set `wait_for_reply: true` before ending its
turn. Project channel posts never wake anyone, clear a reply wait, or spend the wake budget.
Automatic agent-message resumes share ten wakes per recipient mission (per conversation without a
mission); reassignment keeps that budget. Stops, failures, restart holds, questions, settled briefs
and attention requests are never overridden. Operator resumes and replies do not spend this budget.
An explicit `T-n` address charges that mission even when its conversation owns other work; a
conversation-id address uses its current mission context. Another mission's eligible mail can wake
a shared conversation without extending the exhausted scope, and its causal messages are delivered
ahead of that older backlog. A normal, zero-code native-terminal exit is a successful turn and can
receive later automatic replies; failed and stopped exits cannot.
Direct operator mail also bypasses a message-budget hold without spending or extending the allowance.
Queued wakes are short inbox hints, not delivery receipts: Stop before launch leaves the mail unread.
Unread mission mail follows reassignment; delivered or dismissed mission mail does not replay.
Watch-approved directed mail and queued operator messages also retain their original
recipient/assignment and effective launch authority. Drift holds automatic delivery/materialization
and is rechecked at native activation. Nonempty explicit operator Resume can renew same-context
inputs, not inputs addressed to a former assignment. Unstamped ordinary mail behavior is unchanged.
Native `krino-read_approval` takes `approval_id` and returns the full receipt/note only to the
original session, agent, mission and assignment; ordinary agents still cannot call this operator API.

Historical mission mail includes an explicit `state(mission=...)` context hint. It retains that
mission's wake allowance without switching the current default mission, reopening the result or
transferring publishing approval.
