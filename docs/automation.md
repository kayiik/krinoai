# Automation, Workflows, and Coordination

Krino coordinates ongoing and multi-agent work through six composable mechanisms: **Routines**,
**Standing Queues**, **Workflows**, **Approvals**, **Mission Watches**, and **Team Messaging**.

## Routines

A **Routine** is a versioned mission template that creates missions on a schedule:

- **Repeat rules:**
  - `interval`: every `5..10080` minutes (5 minutes to 7 days).
  - `weekly`: selected weekdays (`1` = Monday through `7` = Sunday) at a strict 24-hour `HH:MM`
    time in either `local` (this computer's time zone) or `UTC`.
- **Local time & DST behavior:** nonexistent spring-forward times are skipped, repeated fall-back
  times run once at the earlier fold, and host time-zone changes rebase future runs. If local zone
  resolution is unavailable, the routine pauses with an error instead of silently falling back to
  UTC.
- **Single open occurrence:** a routine has at most one open mission at a time, even if agent
  capacity is full.
- **Conversation mode:** `fresh` starts a new conversation per occurrence; `continue` reuses a
  conversation private to that routine (never the agent's general standing lane).
- **Quiet settlement:** when a routine's entire mission tree completes cleanly, Krino settles it
  quietly by posting one `system` summary to the original project channel without cluttering your
  Inbox. Questions, blockers, and failures still surface in the Inbox, and repeated failures pause
  that definition revision.
- **Idempotency & optimistic concurrency:** edits/archive require the current `revision`
  (`409 REVISION_CHANGED` if stale); manual **Run now** accepts a `request_id` (1–120 chars) so
  retried requests never spawn duplicate occurrences.

## Standing Queues

Each agent runs in either `fresh` mode (default: one new conversation per mission) or `standing`
mode (one primary reused conversation per project):

- Ready missions in a standing lane execute in priority order (`p0` → `p3`), then mission ID;
  blocked missions do not hold up ready ones.
- **Separate workers:** team children, dependency escapes, isolated worktrees, different-CLI
  overrides, and operator reassignments always run in separate workers rather than the standing lane.
- **Queue controls:**
  - **Pause queue** blocks new general-root dispatches in that project lane without preempting
    active work, routines, or team children.
  - **Stop** terminates the active run and closes new MCP admission immediately; admitted calls
    drain cleanly (`draining` / `quarantine_reason` visible) before reuse.
  - **Start fresh** rotates a quiescent standing conversation to a new one while preserving history.
  - **Open in terminal** attaches an interactive console TTY. Terminal ownership excludes queued
    dispatch; exit code `0` releases the lane, whereas nonzero exit, Stop, or restart keeps a
    recovery hold.

## Workflows

A **Workflow** is a versioned DAG of steps executed in a project. Starting a run snapshots the
definition — later edits never mutate active runs.

### Step kinds

| Kind | Behavior |
| --- | --- |
| **`mission`** | Dispatches an agent mission with optional step-level overlays (`stance`, `extra_addons`, `permissions`, `isolation`, `model` literal or `tier:fast` / `tier:workhorse` / `tier:frontier`) and template variables (`{{inputs.*}}`, `{{steps.<key>.summary}}`). |
| **`parallel`** | Runs child steps concurrently and waits for all branches to settle. |
| **`gate`** | Pauses the workflow and creates an Inbox decision card: **Accept**, **Send back** (to named `send_back_targets`, preserving prior attempts), or **Stop**. |
| **`script`** | Runs an operator-configured fixed local native executable with an explicit timeout and working directory, requiring script-trust confirmation before execution. |

### Outcomes & safety rules

Missions report `outcome` as `completed`, `blocked`, or `partial` (plus optional typed `refs` and
`route`):
- **`blocked`** missions produce a `blocked_mission` Inbox card and never look like completed work.
- **`partial`** results are visibly labeled and never automatically advance a workflow or routine
  until explicitly resolved by the operator.
- Workflow edits require `revision`; workflow starts use an idempotent `request_id`.

### Mission criteria and evidence

In **New mission**, choose **Add criterion** for each measurable outcome. Use **Add to
board** to leave the mission editable. After work begins the criteria are fixed.
When starting a workflow in the same project, use **Link evidence to mission** to
make its settled step outputs available for review.

In the Inbox, select **Review criteria**. Attach a file or choose an existing mission
file or linked workflow output. Download the evidence to check what it proves.
Mark each criterion **Achieved** or **Not achieved**. Acceptance requires a file for
every achieved criterion. A negative verdict leaves the finished mission available
for correction. The task keeps the evaluator, timestamp, results and exact file versions.

The operator API accepts a `criteria` array on `POST /api/missions` and
`POST /api/missions/{id}`. Each entry takes a unique `id` and a nonempty `text`.
For example, `[{"id":"C1","text":"All 17 parser tests pass"}]` declares one criterion.
Use `[]` while editing to clear the list. Pass `mission_id` to
`POST /api/workflows/{workflow_id}/runs` to link a run. Read
`GET /api/missions/{id}` for the `evidence` list and `task.latest_verdict`.
Use the file's `id` and its `version_no` as a string in
`POST /api/missions/{id}/verdict`.

```json
{
  "verdict": "achieved",
  "per_criterion": [{
    "criterion_id": "C1",
    "result": "achieved",
    "evidence": [{"artifact_id": "art_example", "version": "1"}]
  }]
}
```

Each criterion must appear exactly once. For a failed criterion, use `not_achieved`
for that result and the overall verdict. The desk verifies the file's project,
mission or linked step, exact version and SHA-256 digest. The evaluator judges
whether the file actually demonstrates the outcome.

### Manual workflow handoff

Open a completed run and choose **Hand off to another workflow**. Select a settled
step and a destination workflow. **Review handoff** opens the normal run form,
including any script and connection approvals. The child inherits the parent's
project and mission. Its tasks receive only the selected parent output.

For an API handoff, include the following fields in the normal
`POST /api/workflows/{destination_id}/runs` body. Copy `step_key`, `artifact_id`
and `artifact_version` from the parent step in `GET /api/workflow-runs/{parent_id}`.

```json
{
  "workspace": "/path/to/project",
  "request_id": "ticket-7-fix",
  "inputs": {},
  "handoff": {
    "parent_run_id": "parent-run-id",
    "step_key": "investigate",
    "artifact_id": "art_example",
    "version": "1"
  }
}
```

A retry for the same output and destination returns the original child, including
after a restart. Conflicting inputs are rejected. The child records `trigger` as
`manual`, alongside `parent_run_id` and `handoff`. Automated completion triggers keep
their separate `workflow_completion` origin and explicit cross-project grants.

## Approvals

When a `guarded` agent needs access outside its assigned workspace, it calls
`krino-request_approval` and pauses until you decide in the Inbox:

- **`dir_access`:** shows the canonical target path, requested duration (`15..480` minutes or
  project-scoped), and explicit disclosure that `--add-dir` grants read/write access and trusts
  `.github/skills` and `.github/agents` in that folder. Project-duration approvals promote to a
  static project entry; revoking removes only entries introduced by that promotion, and changed
  directory junctions require reapproval.
- **`git_push` / `external_publish`:** exact-target publishing approvals fail closed. Publish
  separately as the operator (or explicitly toggle run-wide **Allow publishing** when answering a
  question).
- Agents inspect their own decision via `krino-read_approval` (bound to their conversation and
  mission assignment).

## Grouped answers

When you answer a round of questions, the agent gets your answers as one message. Each agent has
the setting **Ask again when an answer is unclear** (Agents → the agent → *Answers*), on by default.
While it is on, the message tells the agent to ask a follow-up question when an answer is incomplete
or ambiguous instead of assuming. Items you left to the agent ("Let the agent decide") and items you
skipped are labelled as such and are not treated as ambiguous. Turn the setting off to have the agent
proceed on its own reading of any answer.

## Mission Watches

Opt in to **Watch with assistant** (`watch_assistant: true` or `POST /api/watches`) when creating a
mission to wake the built-in Krino assistant once the mission finishes, blocks, fails, or cancels:

- Wakes deliver bounded structured status metadata rather than raw worker prose.
- Limits: up to **20 active watches** and **10 automatic wakes per rolling hour** (exceeding the
  hourly cap creates an Inbox `watch_budget` card).
- **Server-enforced mutation guard:** any write action the assistant attempts during a watch-origin
  turn requires explicit operator approval rather than executing silently.

## Team Messaging, Memory, and Claims

- **Team mail (`krino-message` / `krino-messages`):**
  - Address a conversation UUID, unambiguous agent name/ID in the project, mission code (`T-12`),
    or `all` (default: the project channel).
  - Project channel posts never wake agents. Direct messages can resume an idle recipient
    conversation (including an unaccepted finished mission answering from saved context without
    reopening its result).
  - Set `wait_for_reply: true` on direct mail to pause without triggering a stall nudge until a
    direct reply arrives.
  - **Automatic wake budget:** 10 automatic agent-message resumes per recipient mission (or per
    taskless conversation). Reaching the limit surfaces an Inbox card to **Allow 10 more** or
    **Keep quiet**; direct operator messages and dependency joins bypass a budget-only hold without
    consuming the budget.
- **Shared project memory (`krino-remember` / `krino-recall`):** append-only findings (`finding`,
  `decision`, `howto`, `gotcha`) scoped to the logical project (even when a mission runs in an
  isolated git worktree).
- **Resource claims (`krino-claim` / `krino-release`):** advisory exclusive locks on paths, globs,
  or named resources within a project so parallel agents avoid conflicting edits.
