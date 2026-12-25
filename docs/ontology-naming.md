# Ontology naming and mapping decisions

Source: the signed-off 27-page ontology
(`krino-workflows-ontology.pdf`, 2026-12-09). This note records how the
ontology's names map onto the names already in the code. No behaviour
changes with this note; later slices change behaviour one piece at a time.

## Entities

- `tasks` row = a Task. No new table for tasks.
- Mission = a `tasks` row with a completion contract (title, brief,
  `done_when`, owner, priority, state). It is not a new entity and not a
  synonym for a task: a mission is a bounded outcome carried out by one or
  more workflow runs and direct tasks.
- Project = a `workspaces` row. No rename: the UI already calls a
  `workspaces` row a project, and the ontology's Project-contains-Workspaces
  split (one project spanning many folders/repos) is a later model change,
  not a rename.
- Ontology Run = `workflow_runs`. The native CLI receipt log keeps its
  table name `runs`; do not rename it. A run is one execution of a
  `WorkflowDef` revision (or, later, the execution container for a
  standalone task).
- `workflows` is already the global library: it has no `workspace_id`, and
  a run pins the exact `definition` snapshot plus `definition_revision` it
  started with. Editing a template never changes an in-flight run.
- Legacy `sessions.workflow` (`src/store/workflow.rs`) is the old
  skill-reported workflow progress card. It is out of scope for the
  ontology work and deprecated; do not build new ontology behaviour on it.

## Steps, tasks and attempts

- A workflow step is a slot in a template (`WorkflowStep` in
  `src/store/workflows.rs`). It does no work itself; a mission step
  materialises a `tasks` row when its run reaches it.
- Attempt = one execution of a task. A transient failure (timeout,
  transient error) is a new Attempt of the same Task, recorded in
  `task_attempts`. Feedback-driven rework (a gate's request-changes, a
  review block) is a new Task, linked to the task it revises by
  `tasks.revises_task_id`, with the feedback as its input.
- `workflow_step_runs.attempt` is the Attempt counter of the task bound
  to that step row. It does not count send-backs. Send-backs are counted
  by `workflow_step_runs.generation`: each feedback-driven rework of a
  step is a new generation of that step, starting a new task at attempt 1.
  Databases made before generation existed were migrated so that
  generation took the old send-back count and attempt reset to 1.
- `WorkflowDef.max_attempts` (default 10) is a send-back budget: how many
  revising tasks one step may get. It is not a retry limit. Retry limits
  belong to the per-step failure policy (later slice).

## Gates and approvals

- Gate `SendBack` keeps its name; it maps to the ontology's
  request-changes. Gate `Stop` maps to the ontology's cancel. There is no
  outcome called "reject".
- `send_back_targets` maps to the ontology's `route_back_to`: the steps a
  gate may route back to. A send-back target must be a declared target and
  a strict upstream ancestor; anything else is rejected.
- Gate approvals are not operator grants. The `approvals` table holds
  operator grants (`dir_access`, `git_push`, `external_publish`,
  `api_mutation`). A gate decision is an immutable `gate_approvals`
  row — actor, timestamp, artifact id and version, decision
  (`approve` / `request_changes` / `cancel`), feedback, and the
  send-back target — written by `decide_workflow_gate`; the table has
  a `BEFORE UPDATE` trigger, so a record can never be rewritten.
  Never reuse the `approvals` grants table for them.
- Slice 3.7: the Assistant cannot decide gates, outright. The
  WorkflowAuthority carve-out that used to let the Assistant decide
  non-script gates is gone — a behaviour change, resolved in favour
  of the ontology (p.17/23). The store rejects an Assistant decision
  with `GATE_ASSISTANT_FORBIDDEN` before any state check; the web
  gate handler rejects it too, and `operator_call_for_run` blocks
  the gate path before it is ever described to the operator.
- Slice 3.7: a gate pins the exact artifact version it decides on
  (`workflow_step_runs.artifact_id` / `artifact_version`). A
  decision against an edited version is rejected with
  `GATE_ARTIFACT_CHANGED`; the gate re-pins to the new version with a
  fresh `decision_id`, so the operator reviews the new version. A
  stop (cancel) does not depend on the artifact, so it is exempt.
- Slice 3.7: `GatePolicy.when` is `always`, `conditional`, `rule`,
  or `trust`. `conditional` evaluates a deterministic condition over
  run inputs and settled step outputs at gate entry — false skips
  the gate. A `runtime` evaluator decides the same way, with no
  agent involved. `rule` / `trust` gates record their rule on the
  run and still require a decision; the relaxation evaluation is a
  follow-up. An `independent_reviewer` evaluator is a different
  agent from the producer, enforced when the roles bind; the
  reviewer-proposal flow itself is not wired — the operator decides
  a pending reviewer gate.
- Slice 3.7: a Task step may carry its own `gate_policy` — the gate
  on its own output, pinned as `task:<id>` plus the sha256 of the
  task's result. A gate may precede a human task, but is never the
  same thing as one.

## Run states

Run states are the ontology p.25 state machine: `pending`, `running`,
`waiting`, `awaiting_human`, `gate` (stored name for the ontology's
"gated"), `blocked`, `paused`, `compensating`, `completed`, `failed`,
`cancelled`. Transitions are validated by `validate_run_transition`
(`src/store/workflow_runs.rs`); illegal transitions are rejected, never
silently coerced.

- `blocked` means something is missing and must be fixed first (unbound
  role, missing connection, missing runtime). `paused` means the operator
  paused a runnable run. They are distinct: a missing runtime with
  `pause_for_operator` stays `blocked`, never `paused`.
- A `failed` run is resumable: resume re-enters `running` from the failed
  step. The failed step row, the failed task and the error stay in the
  record (superseded step row, audit entry); resume does not rewrite them.

## Things deliberately not in this mapping

No marketplace, GitHub Connection, relay, multi-user, or cost work.
Workflows stay runnable on the v1 definition throughout. Roles are
free-text display strings on `agents` today; a Role entity and
per-project RoleBindings arrive in a later slice. `events` is an
append-only log, not a bus; subscriptions and dedup arrive later.
`routines` start tasks, never workflows. `schedules` is the legacy
interval-only mechanism.

## Slice 3.4: step schema v2

Definitions carry `version: 1 | 2`, absent meaning 1. Version 1 keeps
the current kinds and accepts no v2-only fields; version 2 uses kind
`task` with a `role` and rejects kind `mission`. Stored v1 definitions
keep running unmodified — "new definitions must use role" means
definitions declaring version 2. There is no warning channel in the
API, so v1 acceptance is silent.

- `task` is the ontology's task kind: `role` (agent id or name, bound
  at run start by exact id or case-insensitive name; missing or
  ambiguous blocks the step, never falls back), `title`, `brief`,
  `done_when`, plus the mission's `permissions`, `isolation`, `stance`,
  `extra_addons`, `model`, `tool`, `routes`, `default_route`. The
  agent-dependent checks definition time could not run run at
  materialisation instead.
- Common step fields (all kinds, both versions): `name` (display-only),
  `failure_policy` (`fail_run` default, `pause_for_operator`,
  `compensate_and_stop`), `retry_limit` (0–10 retries after the first
  attempt, default 0; rejected on gates and parallel joins),
  `compensation` (`{action}` declaration, a description only until
  slice 3.5 records it), `input_schema` / `output_schema` (v2 only).
  `WorkflowDef` also takes `input_schema` (v2 only).
- Gate `gate_policy`: `{when, evaluator, route_back_to}`. Only `when:
  always` is enforced; `conditional`, `rule` and `trust` are rejected
  until slice 3.7. `evaluator` is `runtime`, `independent_reviewer`,
  `operator`, or `{"role": "<name>"}`; the producing role can never
  hold the evaluator role on the same step. `route_back_to` replaces
  `send_back_targets`; when both are present they must agree, and the
  effective list is `gate_policy.route_back_to ?? send_back_targets`.
  `artifact_input` is a label until the artifact registry (slice 3.9).
- `constraints.not_same_agent_as` names a step key. Static identity
  (same agent id on two missions, same role string on two tasks) is
  rejected at definition time; cross-kind pairs defer to run time
  (slice 3.10).
- JSON Schema is validated with `serde_json` only — no new crate. The
  supported subset is bool schemas; `type` (incl. `integer`),
  `properties`, `required`, `additionalProperties`, `items`,
  `prefixItems`, `enum`, `const`, numeric bounds, `minLength` /
  `maxLength` / `minItems` / `maxItems`, `allOf` / `anyOf` / `oneOf` /
  `not`; `title`, `description`, `format`, `$schema`, `default` and
  `examples` are ignored. `pattern` is rejected (this build has no
  regex engine) and `$ref` is rejected (inline the schema); any other
  keyword is rejected as unsupported.
- Run inputs are validated at run start against the definition's
  `input_schema` and against the `input_schema` of every root step
  (a root step's input is the run inputs). A step's output is validated
  against its `output_schema` when the step settles successfully; a
  mismatch fails the step like a native failure (in 3.4: step failed,
  run failed; slice 3.5 routes it through the failure policy).
- The PR-Driven Delivery blueprint is migrated to v2 (`task` steps
  with roles, gates with `gate_policy`), and keeps running through the
  task bridge. The editor emits version 2 when any task step exists
  (or the workflow is already v2) and strips `gate_policy` from gates
  when saving version 1.

## Slice 3.5: retry, failure policy, RUNTIME_MISSING, compensation

One shared decision, `apply_step_failure_in` (`src/store/workflow_runs.rs`),
serves every failure cause: a transient native failure, a
RUNTIME_MISSING launch, a script non-zero exit, and an output_schema
mismatch. Per step, `retry_limit` counts retries after the first
attempt (default 0 — today's fail-fast behaviour); attempts used is the
`task_attempts` count for mission/task steps and the step row's attempt
for scripts.

- Retry: the task is reset (`reset_task_for_retry_in`,
  `src/store/sessions.rs`) — status open, no owner, auto stays set,
  result cleared — and the sessions that worked on it are detached
  (their task_id cleared, stale unscoped start/nudge prompts removed,
  needs_you/waiting failed|ended|blocked back to idle), so a re-bind
  cannot relaunch the old conversation past the dispatch gate. The
  step stays running; its row attempt syncs to the task's latest
  Attempt when the new native run opens it. A retry decision is
  audited once; the settle loop skips re-deciding a failure whose task
  is already open with no owner.
- Backoff is exponential from the failed attempt's end: 5 s, 10 s,
  20 s, … capped at 5 minutes (`retry_backoff_ms`). The dispatch
  gate (`dispatch_candidate`) keys on a `workflow-retry-backoff:{task}`
  marker the policy writes when it decides a retry — never on the
  attempt ledger, so a recovery or reassignment re-dispatch (which
  never decides a retry) is never held by it. Only failed and
  cancelled step rows block dispatch outright; blocked and done steps
  stay dispatchable (a blocked step's task continues once the operator
  resolves the hold; a done step's task can be reassigned as a
  replacement). Scripts wait out the same backoff in
  `script_attempts(ready=true)`, keyed on the row's updated_at.
- Exhaustion invokes exactly the step's failure_policy. `fail_run`
  fails the run. `pause_for_operator` blocks the run (never paused)
  and closes the failed task, so the session that owned it can re-bind
  on resume; other steps keep running, and resume recreates fresh
  rows for failed steps of blocked runs too. `compensate_and_stop`
  moves the run to `compensating`: compensation rows are recorded for
  every completed step in reverse completion order (declared →
  `ran`, undeclared → `impossible`), live steps are cancelled, and a
  later tick finalises to failed (compensated) or failed (compensation
  impossible, escalated). The tick advances compensating runs for
  that finalisation only.
- RUNTIME_MISSING routes through the same policy
  (`note_workflow_runtime_missing`, called from `dispatch_task` after
  `fail_launch`): the launch never reached a native run, so the
  failure is recorded as an attempt opened and closed with the
  resolver's message, then the policy decides. A routed failure
  returns Ok(false) from dispatch instead of aborting the tick.
  Compensation is declarations plus records only: `succeeded` is
  reserved for a later slice that executes a compensation and
  confirms it.
- A rework row's attempt is the Attempt counter of its task, updated
  in place on retry — a transient retry never inserts a row. (The
  telemetry test's extra rows are therefore generations, the 3.3
  rework model, not attempts of one generation.)

## Slice 3.7: GatePolicy, artifact pinning, human tasks

- `GatePolicy` is enforced, not just declared: `when` is `always` |
  `conditional` | `rule` | `trust`, with `condition` (a deterministic
  expression over run inputs and settled step outputs) and `rule`
  (an object with a nonempty `kind`). A conditional gate with a
  false condition is skipped at entry; a `runtime` evaluator
  auto-decides at entry (true approves, false requests changes to
  the first `route_back_to` target, or the step fails via its
  failure policy when there is none). `rule` / `trust` gates record
  their rule on the run (audit `workflow.gate.rule_recorded`) and
  still require a decision — trust-relaxation evaluation is a
  follow-up. Conditions may only appear on conditional gates or
  runtime-evaluator gates.
- Gate decisions are immutable `gate_approvals` rows (see Gates and
  approvals). The decision is only valid against the exact artifact
  version pinned when the gate opened; an edited version is rejected
  with `GATE_ARTIFACT_CHANGED` and the gate re-pins with a fresh
  `decision_id`. The pin resolves from `artifact_input`: `steps.<key>`
  (sha256 of that step's output), an artifact id, or the latest
  artifact with that name in the run's workspace. A Task step's own
  gate pins `task:<id>` plus the sha256 of the task's result.
- The Assistant cannot decide gates (see Gates and approvals). An
  `independent_reviewer` evaluator must bind to a different agent
  than the producer — enforced when the roles bind, with no
  fallback; the reviewer-proposal flow is not wired, so the operator
  decides a pending reviewer gate.
- A Human Task is a Task whose owner is a person
  (`tasks.owner_kind = 'person'`): input, output, and done condition
  like any task, plus `due_at` and `on_overdue` (`remind` |
  `escalate` | `pause` | `cancel`). Assigning one moves the run to
  `awaiting_human` and notifies the operator on the system channel;
  saving its output (`POST /api/tasks/{id}/complete-human`, also
  under `/api/missions/{id}/complete-human`) validates against the
  step's `output_schema` and settles the step, releasing its
  successors. A gate may precede a human task but is never the same
  thing. The tick sweeps overdue human tasks: `remind` / `escalate`
  notify at most once an hour and stay in `awaiting_human`, `pause`
  pauses the run, `cancel` cancels the run (and the task with it).
  A standalone human task with no run can only remind or escalate;
  `pause` on one notifies instead, `cancel` cancels the task itself.

## Slice 3.8: Mission completion contract

- A Mission is a `tasks` row with a completion contract: `criteria`
  is the declared criteria as JSON — `[{"id","text"}]` — and only a
  `mission_verdicts` row moves the mission to achieved. A workflow
  Task/Mission step's done condition is its single declared
  criterion (`{"id":"done_when","text":<rendered done_when>}`),
  set when the step materialises. A run completing is not evidence;
  evidence is artifact versions per criterion, pinned in the verdict.
- A Verdict is an immutable `mission_verdicts` row — evaluator,
  evaluator_kind (`owner` | `assistant` | `operator`), timestamp,
  per-criterion results, flat evidence pins
  (`[{"criterion_id","artifact_id","version"}]`), verdict
  (`achieved` | `not_achieved`) — with a `BEFORE UPDATE` trigger.
  The latest verdict governs. `per_criterion` must cover every
  declared criterion exactly once; `achieved` needs every criterion
  achieved with at least one evidence pin each. Each pin identifies
  a current, nonempty content artifact of the mission or a linked
  workflow step in its project. The store checks the version and
  SHA-256 digest before writing the verdict. A `not_achieved`
  verdict needs at least one criterion marked `not_achieved`.
  Each positive result still requires evidence.
  Criteria-less missions allow an empty `per_criterion`.
- The agent that did the work never evaluates its own mission: an
  `assistant` verdict is rejected when the Assistant executed any
  task in the tree (owner session or agent), and a verdict is
  rejected whenever the evaluator string names or ids an agent that
  executed the tree. Owner/operator evaluators are always allowed
  in the single-operator model — the operator never executes tasks.
- An achieved verdict accepts the mission (reviewed, the workflow
  acceptance saved, an open routine occurrence settled as succeeded
  with reason `verdict_achieved`). A not_achieved verdict settles
  an open routine occurrence as failed (`verdict_not_achieved`); a
  mission still in flight is also stopped (cancelled with its
  tree), while a done mission stands, judged not achieved. A
  partial routine task counts as finished when accepted (legacy) or
  when it has an achieved verdict.
- The legacy `accept` action remains available for missions without
  explicit criteria and for engine-managed workflow steps. An
  operator-defined contract requires `POST /api/missions/{id}/verdict`.
  A parent review cannot accept an unjudged child contract.
  The task JSON carries `criteria` and `latest_verdict`. See the
  [operator workflow](automation.md#mission-criteria-and-evidence).
