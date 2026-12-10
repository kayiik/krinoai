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
  (Slices 3.2/3.3: generation arrives with 3.3; before that the column
  still counts send-backs, and the migration rewrites old rows so that
  generation takes the old value and attempt resets to 1.)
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
  `api_mutation`). A gate decision lives as a `workflow_step_runs`
  `decision_id` plus the step's `output_summary` and an audit row. New
  gate-approval records go in a new table (later slice); never reuse the
  `approvals` grants table for them.
- The Assistant deciding a non-script gate today contradicts the ontology
  (the gate evaluator must never be the producing agent). That is fixed
  in a later slice, not here.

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
