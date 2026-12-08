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
