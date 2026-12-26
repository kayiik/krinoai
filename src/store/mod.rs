//! SQLite persistence for every coordination fact. One connection behind a mutex.
mod agents;
mod approvals;
mod artifacts;
mod board;
mod tracker;
mod connections;
mod delivery;
mod desk;
mod external_intents;
mod knowledge;
mod mail;
mod marketplace_items;
mod onboarding;
mod outcome;
mod questions;
mod queues;
mod routine_runs;
mod routines;
mod routing;
mod runtimes;
mod schedules;
mod sessions;
mod tasks;
mod usage;
mod watches;
mod workflow;
mod workflow_runs;
mod workflows;

pub use agents::*;
#[allow(unused_imports)]
pub use approvals::*;
pub use artifacts::*;
pub use board::oauth_scopes;
pub use tracker::spawn_tracker_pump;
pub use connections::*;
#[allow(unused_imports)]
pub use external_intents::*;
#[allow(unused_imports)]
pub use marketplace_items::*;
#[allow(unused_imports)]
pub use onboarding::*;
pub use questions::*;
pub use queues::*;
#[allow(unused_imports)]
pub use routine_runs::*;
// The remaining M3 tasks consume these public definition interfaces.
#[allow(unused_imports)]
pub use routines::*;
pub use runtimes::*;
pub use schedules::*;
pub use sessions::*;
pub use tasks::*;
#[allow(unused_imports)]
pub use usage::*;
#[allow(unused_imports)]
pub use workflow_runs::*;
#[allow(unused_imports)]
pub use watches::*;
#[allow(unused_imports)]
pub use workflows::*;

use crate::util::*;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
mod recovery;
mod deferred_inputs;
mod project_identity;
mod promote;
pub(crate) use deferred_inputs::NativeLaunchInputs;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::{broadcast, Notify};
use unicode_normalization::UnicodeNormalization;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS workspaces(
  id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE COLLATE NOCASE, name TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS project_identities(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, objective TEXT NOT NULL DEFAULT '',
  origin TEXT NOT NULL DEFAULT 'created', legacy_workspace_id INTEGER UNIQUE REFERENCES workspaces(id),
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS project_links(
  id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES project_identities(id),
  kind TEXT NOT NULL CHECK(kind IN ('workspace','repository','machine')),
  workspace_id INTEGER REFERENCES workspaces(id), target TEXT, created_at INTEGER NOT NULL,
  CHECK((kind='workspace' AND workspace_id IS NOT NULL AND target IS NULL)
     OR (kind<>'workspace' AND workspace_id IS NULL AND target IS NOT NULL)));
CREATE INDEX IF NOT EXISTS project_links_project ON project_links(project_id);
CREATE UNIQUE INDEX IF NOT EXISTS project_links_unique
  ON project_links(project_id,kind,COALESCE(workspace_id,0),COALESCE(target,''));
CREATE INDEX IF NOT EXISTS project_links_workspace ON project_links(workspace_id);
CREATE TABLE IF NOT EXISTS sessions(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  origin TEXT NOT NULL, tool TEXT NOT NULL, model TEXT, permissions TEXT NOT NULL,
  parent_id TEXT, task_id INTEGER, schedule_id TEXT,
  state TEXT NOT NULL, waiting TEXT, activity TEXT, activity_at INTEGER,
  attention_message TEXT, attention_url TEXT,
  workflow TEXT, workflow_revision INTEGER NOT NULL DEFAULT 0, workflow_mutation TEXT,
  nudges INTEGER NOT NULL DEFAULT 0, pending_prompt TEXT, pending_kind TEXT,
  pending_publish INTEGER NOT NULL DEFAULT 0, env TEXT, message_wake_scope TEXT,
  message_wake_decision TEXT, pending_parts TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, last_seen_at INTEGER);
CREATE INDEX IF NOT EXISTS sessions_parent ON sessions(parent_id);
CREATE TABLE IF NOT EXISTS runs(
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL REFERENCES sessions(id), kind TEXT NOT NULL,
  prompt TEXT NOT NULL, pid INTEGER, permissions TEXT, started_at INTEGER NOT NULL,
  ended_at INTEGER, exit_code INTEGER, outcome TEXT, log_path TEXT, consumed_pending TEXT);
CREATE INDEX IF NOT EXISTS runs_session ON runs(session_id);
CREATE TABLE IF NOT EXISTS tasks(
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  title TEXT NOT NULL, brief TEXT NOT NULL DEFAULT '', priority TEXT NOT NULL DEFAULT 'p2',
  status TEXT NOT NULL DEFAULT 'open', parent_id INTEGER, auto INTEGER NOT NULL DEFAULT 0,
  tool TEXT, model TEXT, permissions TEXT, owner_session TEXT, note TEXT, result TEXT,
  handoff TEXT, created_by TEXT NOT NULL, reviewed INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, completed_at INTEGER, isolation TEXT,
  -- Slice 3.7: a human task is a Task whose owner is a person
  -- (ontology p.23). owner_kind is agent | person; a person task
  -- carries a due date (epoch ms, NULL when none) and what the
  -- overdue sweep does (remind | escalate | pause | cancel), plus
  -- when it was last reminded/escalated so the sweep notifies at most
  -- once an hour instead of every tick.
  owner_kind TEXT NOT NULL DEFAULT 'agent' CHECK(owner_kind IN ('agent','person')),
  due_at INTEGER, on_overdue TEXT CHECK(on_overdue IS NULL OR on_overdue IN ('remind','escalate','pause','cancel')),
  overdue_notified_at INTEGER,
  -- Slice 3.8: the mission completion contract (ontology p.24). A
  -- Mission is a tasks row with a completion contract: `criteria` is
  -- the declared criteria as JSON — an array of {"id","text"} — and
  -- only a `mission_verdicts` row moves the mission to achieved.
  criteria TEXT,
  -- Multi-user: `assigned_to` names the person a human task is
  -- assigned to (NULL: any person / the operator); `completed_by`
  -- records who saved a human task's output.
  assigned_to TEXT, completed_by TEXT);
CREATE TABLE IF NOT EXISTS task_deps(
  task_id INTEGER NOT NULL, depends_on INTEGER NOT NULL, PRIMARY KEY(task_id, depends_on));
CREATE TABLE IF NOT EXISTS claims(
  id INTEGER PRIMARY KEY, workspace_id INTEGER NOT NULL, scope TEXT NOT NULL, session_id TEXT NOT NULL,
  created_at INTEGER NOT NULL, expires_at INTEGER NOT NULL, released_at INTEGER);
CREATE TABLE IF NOT EXISTS question_sets(
  id TEXT PRIMARY KEY, session_id TEXT NOT NULL, title TEXT NOT NULL, intro TEXT, file TEXT,
  round INTEGER NOT NULL, state TEXT NOT NULL, summary TEXT, brief TEXT,
  mutations TEXT NOT NULL DEFAULT '{}', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS questions(
  set_id TEXT NOT NULL, id TEXT NOT NULL, round INTEGER NOT NULL, seq INTEGER NOT NULL,
  body TEXT NOT NULL, answer TEXT, withdrawn TEXT, PRIMARY KEY(set_id, id));
CREATE TABLE IF NOT EXISTS mail(
  id INTEGER PRIMARY KEY, workspace_id INTEGER, from_session TEXT, to_session TEXT,
  subject TEXT NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS mail_reads(
  mail_id INTEGER NOT NULL, session_id TEXT NOT NULL, read_at INTEGER NOT NULL, PRIMARY KEY(mail_id, session_id));
CREATE TABLE IF NOT EXISTS message_budgets(
  scope TEXT PRIMARY KEY, used INTEGER NOT NULL DEFAULT 0, allowance INTEGER NOT NULL DEFAULT 10);
CREATE TABLE IF NOT EXISTS knowledge(
  id INTEGER PRIMARY KEY, workspace_id INTEGER, kind TEXT NOT NULL, title TEXT NOT NULL, body TEXT NOT NULL,
  tags TEXT NOT NULL DEFAULT '', created_by TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE VIRTUAL TABLE IF NOT EXISTS knowledge_fts USING fts5(title, body, tags, content='knowledge', content_rowid='id');
CREATE TRIGGER IF NOT EXISTS knowledge_ai AFTER INSERT ON knowledge BEGIN
  INSERT INTO knowledge_fts(rowid, title, body, tags) VALUES (new.id, new.title, new.body, new.tags);
END;
CREATE TABLE IF NOT EXISTS operator_messages(
  id INTEGER PRIMARY KEY, session_id TEXT NOT NULL, text TEXT NOT NULL, created_at INTEGER NOT NULL,
  delivered_at INTEGER, delivered_via TEXT, accepted_holds TEXT, operator_order INTEGER);
CREATE TABLE IF NOT EXISTS message_intents(
    request_id TEXT PRIMARY KEY, owner TEXT NOT NULL, request TEXT NOT NULL, session_id TEXT NOT NULL,
    context TEXT NOT NULL, binding TEXT NOT NULL, deadline INTEGER NOT NULL, status TEXT NOT NULL,
    delivery TEXT, error TEXT);
CREATE INDEX IF NOT EXISTS pending_send_deadlines ON message_intents(deadline) WHERE status='pending';
CREATE TABLE IF NOT EXISTS message_receipts(
  request_id TEXT PRIMARY KEY, intent TEXT NOT NULL, session_id TEXT NOT NULL,
  delivery TEXT NOT NULL, assignment TEXT NOT NULL, authority TEXT NOT NULL);
-- Slice 3.11: external-effect idempotency (ontology p.21/25),
-- modelled on message_intents. One row per attempt of one step:
-- the key names the effect, payload_hash is the sha256 of the
-- payload the key was first prepared with, and status is
-- prepared | dispatched | confirmed. `external_ref` is the
-- provider's reference for the effect; `no_lookup` marks a step
-- whose provider supports neither keys nor lookup, so restart
-- reconciliation checks before acting instead (for scripts: the
-- settled receipt). At-least-once with dedup, never exactly-once.
CREATE TABLE IF NOT EXISTS external_intents(
  idempotency_key TEXT PRIMARY KEY, run_id TEXT NOT NULL, step_key TEXT NOT NULL,
  attempt INTEGER NOT NULL, target TEXT NOT NULL, payload_hash TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('prepared','dispatched','confirmed','void')),
  external_ref TEXT, no_lookup INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS external_intents_run ON external_intents(run_id, step_key, attempt);
CREATE INDEX IF NOT EXISTS external_intents_dispatched ON external_intents(status) WHERE status='dispatched';
CREATE TABLE IF NOT EXISTS schedules(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, prompt TEXT NOT NULL, workspace_id INTEGER NOT NULL,
  spec TEXT NOT NULL, every_minutes INTEGER NOT NULL, enabled INTEGER NOT NULL DEFAULT 1,
  revision INTEGER NOT NULL DEFAULT 1, tool TEXT, model TEXT, permissions TEXT, made_by TEXT,
  creator_session TEXT, session_id TEXT, next_run_at INTEGER, last_run_at INTEGER,
  failures INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL,
  -- Slice 3.12: what the schedule starts — a session/task
  -- (`task`, the legacy behaviour) or a workflow run
  -- (`workflow`, with `workflow_id`). A scheduled workflow run
  -- needs no mission.
  workflow_id TEXT, target_kind TEXT NOT NULL DEFAULT 'task');
CREATE TABLE IF NOT EXISTS events(
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL, session_id TEXT, run_id INTEGER, type TEXT NOT NULL,
  data TEXT NOT NULL,
  -- Slice 3.9: the event bus. `event_uid` is the emitter's idempotent
  -- id for the event (NULL for pre-bus log rows); `event_key` +
  -- `correlation_key` are the subscription match keys, and
  -- `triggers_processed` marks that workflow triggers were matched
  -- for this event (a sweep in the tick covers events whose triggers
  -- were not processed inline, e.g. after a restart).
  event_uid TEXT, event_key TEXT, correlation_key TEXT,
  triggers_processed INTEGER NOT NULL DEFAULT 0);
CREATE INDEX IF NOT EXISTS events_session ON events(session_id, id);
CREATE UNIQUE INDEX IF NOT EXISTS events_uid ON events(event_uid) WHERE event_uid IS NOT NULL;
CREATE TABLE IF NOT EXISTS audit(
  id INTEGER PRIMARY KEY, at INTEGER NOT NULL, actor TEXT NOT NULL, action TEXT NOT NULL,
  subject TEXT NOT NULL, detail TEXT NOT NULL, prev_hash TEXT NOT NULL, hash TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS mcp_keys(
  id TEXT PRIMARY KEY, label TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL, last_used_at INTEGER, revoked_at INTEGER);
CREATE UNIQUE INDEX IF NOT EXISTS mcp_keys_active_label ON mcp_keys(label COLLATE NOCASE)
  WHERE revoked_at IS NULL;
CREATE TABLE IF NOT EXISTS agents(
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE, role TEXT NOT NULL DEFAULT '',
  instructions TEXT NOT NULL DEFAULT '', tool TEXT NOT NULL, model TEXT, permissions TEXT NOT NULL,
  mode TEXT NOT NULL DEFAULT 'fresh', workspace_id INTEGER, mcp_off TEXT NOT NULL DEFAULT '[]',
  builtin TEXT, archived INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS addons(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, kind TEXT NOT NULL, version TEXT NOT NULL,
  source TEXT NOT NULL, path TEXT, contents TEXT NOT NULL DEFAULT '{}', builtin INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS agent_addons(
  agent_id TEXT NOT NULL, addon_id TEXT NOT NULL, PRIMARY KEY(agent_id, addon_id));
-- Marketplace v1 (opt-in add-ons / agents / packs): install state is
-- distinct from library state, so activate/deactivate is reversible
-- without deleting library rows. `catalogue` is "embedded" in v1; a
-- Connection-backed catalogue is v2 work.
CREATE TABLE IF NOT EXISTS marketplace_items(
  item_id TEXT PRIMARY KEY, catalogue TEXT NOT NULL, version TEXT NOT NULL,
  status TEXT NOT NULL CHECK(status IN ('active','inactive')),
  addon_id TEXT, agent_id TEXT, workflow_id TEXT,
  installed_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS routines(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  agent_id TEXT NOT NULL REFERENCES agents(id), mission TEXT NOT NULL, repeat TEXT NOT NULL,
  conversation TEXT NOT NULL CHECK(conversation IN ('fresh','continue')),
  enabled INTEGER NOT NULL DEFAULT 1, archived INTEGER NOT NULL DEFAULT 0,
  revision INTEGER NOT NULL DEFAULT 1, next_run_at INTEGER, next_slot TEXT,
  retired_slots TEXT NOT NULL, session_id TEXT REFERENCES sessions(id),
  failures INTEGER NOT NULL DEFAULT 0, paused_reason TEXT,
  pause_after_failures INTEGER NOT NULL DEFAULT 3 CHECK(pause_after_failures > 0),
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS routine_runs(
  id INTEGER PRIMARY KEY, routine_id TEXT NOT NULL REFERENCES routines(id),
  definition_revision INTEGER NOT NULL, definition TEXT NOT NULL, occurrence_key TEXT,
  request_id TEXT, scheduled_for INTEGER, created_at INTEGER NOT NULL,
  task_id INTEGER NOT NULL UNIQUE REFERENCES tasks(id),
  status TEXT NOT NULL DEFAULT 'open' CHECK(status IN ('open','succeeded','failed','cancelled')),
  result TEXT, reason TEXT, completed_at INTEGER,
  UNIQUE(routine_id,occurrence_key), UNIQUE(routine_id,request_id));
CREATE UNIQUE INDEX IF NOT EXISTS routine_runs_one_open ON routine_runs(routine_id) WHERE status='open';
CREATE TABLE IF NOT EXISTS standing_lanes(
  agent_id TEXT NOT NULL REFERENCES agents(id), workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  session_id TEXT UNIQUE REFERENCES sessions(id), paused INTEGER NOT NULL DEFAULT 0, reason TEXT,
  revision INTEGER NOT NULL DEFAULT 1, updated_at INTEGER NOT NULL,
  PRIMARY KEY(agent_id,workspace_id));
CREATE TABLE IF NOT EXISTS workflows(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, description TEXT NOT NULL DEFAULT '',
  definition TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 1, archived INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS workflow_runs(
  id TEXT PRIMARY KEY, workflow_id TEXT NOT NULL, definition_revision INTEGER NOT NULL,
  definition TEXT NOT NULL, workspace_id INTEGER NOT NULL, request_id TEXT,
  inputs TEXT NOT NULL DEFAULT '{}', status TEXT NOT NULL, error TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, completed_at INTEGER,
  -- Slice 3.10: what started this run (ontology p.17/24) — manual |
  -- schedule | event | workflow_completion — and, for a run another
  -- run or event started, its parent run and the mission it belongs
  -- to (a task id; NULL when the run is not part of a mission). No
  -- run starts anonymously.
  trigger TEXT NOT NULL DEFAULT 'manual', parent_run_id TEXT, mission_id INTEGER, handoff TEXT);
CREATE UNIQUE INDEX IF NOT EXISTS workflow_runs_request ON workflow_runs(workflow_id,request_id)
  WHERE request_id IS NOT NULL;
-- Slice 3.10: RoleBindings (ontology p.24). A run starts with a
-- binding snapshot: one row per role, naming the agent that fills
-- it, who bound it and when. `connection_id` is recorded nullable
-- for the later Connection slice; no Connection objects exist yet.
-- Bindings are not frozen silently and not changed silently: any
-- mid-run change appends a history entry (old and new agent, actor,
-- reason, timestamp). Completed tasks keep the binding they actually
-- ran under; pending tasks use the new binding.
CREATE TABLE IF NOT EXISTS run_role_bindings(
  run_id TEXT NOT NULL, role TEXT NOT NULL, agent_id TEXT NOT NULL,
  bound_at INTEGER NOT NULL, bound_by TEXT NOT NULL, connection_id TEXT,
  PRIMARY KEY(run_id, role));
CREATE TABLE IF NOT EXISTS run_role_binding_history(
  id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, role TEXT NOT NULL,
  old_agent_id TEXT, new_agent_id TEXT, actor TEXT NOT NULL, reason TEXT,
  at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS run_role_binding_history_run ON run_role_binding_history(run_id, at);
CREATE TABLE IF NOT EXISTS workflow_step_runs(
  id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, step_key TEXT NOT NULL, kind TEXT NOT NULL,
  generation INTEGER NOT NULL DEFAULT 1, attempt INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL,
  task_id INTEGER, decision_id TEXT, note TEXT, output_summary TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, completed_at INTEGER,
  revises_task_id INTEGER,
  -- Slice 3.6: loop iteration this row belongs to (1 outside a loop),
  -- split branch key ('' outside a split; the branch index within it),
  -- enclosing loop/split step key, and the row's input JSON (a branch
  -- item, or a loop iteration's feedback) so a re-materialisation after
  -- resume or send-back renders the same brief. The UNIQUE keeps the
  -- 3.3 guarantee: branch_key is '' (never NULL) so two rows for one
  -- step, iteration and generation still collide.
  iteration INTEGER NOT NULL DEFAULT 1, branch_key TEXT NOT NULL DEFAULT '',
  parent_step_key TEXT, input TEXT,
  -- Slice 3.7: the exact artifact version this step's gate decided
  -- on, pinned when the gate opened. artifact_id is the artifact
  -- label, id or step reference the gate's artifact_input resolved
  -- to; artifact_version is its content version (an artifact sha256,
  -- or the sha256 of a step output). NULL when the gate decides on no
  -- artifact. A decision against a newer version is rejected and the
  -- gate re-pins.
  artifact_id TEXT, artifact_version TEXT,
  UNIQUE(run_id,step_key,branch_key,iteration,generation,attempt));
-- Slice 3.6: durable wait subscriptions (ontology p.25). A wait step
-- creates one row per step row (one generation of the wait): event_key
-- + correlation_key (which ticket, thread, campaign or run it
-- concerns), an optional deadline in epoch ms, and a status of active
-- | delivered | expired | cancelled. Subscriptions survive restarts.
-- Slice 3.9 generalises them into the event bus: `source` is
-- internal today (Connection sources arrive later), deliveries are
-- recorded in `event_deliveries`, and the bus entry point is
-- `emit_event_in` (workflow_runs.rs), which also writes the `events`
-- log row. A delivery is one matched event for one subscription; the
-- (subscription_id, event_id) UNIQUE is the dedup: event_id holds the
-- event's uid, so a re-delivered event never wakes a run twice.
-- Slice 3.7: the immutable Approval record (ontology p.17-18). A
-- gate decision is recorded here — actor, timestamp, the exact
-- artifact version decided on, decision (approve / request_changes /
-- cancel), feedback, and the route_back_to target a request-changes
-- decision chose — never in the `approvals` grants table, which holds
-- operator grants (dir_access, git_push, external_publish,
-- api_mutation). `evaluator` is the policy's evaluator as JSON, so
-- the record shows who was supposed to decide. A gate that opens
-- twice (after a send-back) writes one row per decision.
CREATE TABLE IF NOT EXISTS gate_approvals(
  id TEXT PRIMARY KEY, run_id TEXT NOT NULL, step_key TEXT NOT NULL,
  artifact_id TEXT, artifact_version TEXT, actor TEXT NOT NULL,
  evaluator TEXT NOT NULL, decided_at INTEGER NOT NULL,
  decision TEXT NOT NULL CHECK(decision IN ('approve','request_changes','cancel')),
  feedback TEXT, route_back_to_target TEXT);
CREATE INDEX IF NOT EXISTS gate_approvals_run ON gate_approvals(run_id,step_key,decided_at);
CREATE TRIGGER IF NOT EXISTS gate_approvals_immutable BEFORE UPDATE ON gate_approvals
  BEGIN SELECT RAISE(ABORT, 'gate approvals are immutable'); END;
-- Slice 3.8: the mission completion contract (ontology p.24). Only a
-- verdict row moves a mission to achieved; stopping as unachieved is
-- also a recorded verdict. `evaluator_kind` is owner | assistant |
-- operator; `per_criterion` is [{"criterion_id","result"}] with result
-- achieved | not_achieved, and `evidence_artifact_versions` is the
-- flat list of [{"criterion_id","artifact_id","version"}] pins — one
-- per criterion for an achieved verdict. The agent that executed the
-- work never evaluates its own mission (enforced in
-- record_mission_verdict, not by the schema: the schema cannot see
-- who executed the tree).
CREATE TABLE IF NOT EXISTS mission_verdicts(
  id TEXT PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id),
  evaluator TEXT NOT NULL, evaluator_kind TEXT NOT NULL CHECK(evaluator_kind IN ('owner','assistant','operator')),
  decided_at INTEGER NOT NULL, per_criterion TEXT NOT NULL, evidence_artifact_versions TEXT NOT NULL,
  verdict TEXT NOT NULL CHECK(verdict IN ('achieved','not_achieved')));
CREATE INDEX IF NOT EXISTS mission_verdicts_task ON mission_verdicts(task_id,decided_at);
CREATE TRIGGER IF NOT EXISTS mission_verdicts_immutable BEFORE UPDATE ON mission_verdicts
  BEGIN SELECT RAISE(ABORT, 'mission verdicts are immutable'); END;
CREATE TABLE IF NOT EXISTS event_subscriptions(
  id TEXT PRIMARY KEY, run_id TEXT NOT NULL, step_row_id INTEGER NOT NULL,
  step_key TEXT NOT NULL,
  event_key TEXT NOT NULL, correlation_key TEXT, deadline_ms INTEGER,
  status TEXT NOT NULL, created_at INTEGER NOT NULL, delivered_at INTEGER,
  -- Slice 3.9: where the subscription listens. `internal` is the only
  -- source today (workflow completion, gate resolution, overdue,
  -- operator injection); Connection sources arrive in a later slice.
  source TEXT NOT NULL DEFAULT 'internal',
  UNIQUE(run_id,step_row_id));
CREATE TABLE IF NOT EXISTS event_deliveries(
  id INTEGER PRIMARY KEY AUTOINCREMENT, subscription_id TEXT NOT NULL,
  event_id TEXT NOT NULL, payload TEXT NOT NULL, delivered_at INTEGER NOT NULL,
  UNIQUE(subscription_id,event_id));
CREATE INDEX IF NOT EXISTS event_subscriptions_run ON event_subscriptions(run_id,status);
CREATE INDEX IF NOT EXISTS event_deliveries_subscription ON event_deliveries(subscription_id,delivered_at);
-- Slice 3.3: one Attempt of one Task. A transient retry is a new row for
-- the same task (attempt_no + 1); feedback-driven rework is a new task,
-- never a new row here. run_id is the native runs row the attempt
-- executed as, when it had one. status is running | succeeded | failed |
-- cancelled; ended_at is NULL while the attempt is open.
CREATE TABLE IF NOT EXISTS task_attempts(
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id),
  attempt_no INTEGER NOT NULL, run_id INTEGER, started_at INTEGER NOT NULL,
  ended_at INTEGER, result TEXT, error TEXT, status TEXT NOT NULL,
  UNIQUE(task_id,attempt_no));
CREATE INDEX IF NOT EXISTS task_attempts_task ON task_attempts(task_id, attempt_no);
-- #91: what was accepted, kept apart from later attempts. One row each
-- time a done task is accepted; a reopen stamps reopened_at and never
-- rewrites result/outcome, so the earlier accepted outcome stays readable.
CREATE TABLE IF NOT EXISTS task_acceptances(
  id INTEGER PRIMARY KEY AUTOINCREMENT, task_id INTEGER NOT NULL REFERENCES tasks(id),
  accepted_by TEXT, accepted_at INTEGER,
  result TEXT, outcome TEXT, verdict_id TEXT, reopened_at INTEGER, ended_reason TEXT,
  -- 1 for a row snapshotted lazily from an acceptance that predates this
  -- table: who and when are then only what existing evidence supports
  -- (accepted_by and accepted_at are the latest verdict's evaluator and time, NULL without a verdict).
  legacy INTEGER NOT NULL DEFAULT 0,
  -- What the operator said needs to change when they reopened this acceptance.
  -- NULL: not ended by an explicit reopen. Empty: reopened without direction.
  reopen_direction TEXT);
CREATE INDEX IF NOT EXISTS task_acceptances_task ON task_acceptances(task_id, id);
-- At most one open (never ended) acceptance per task.
CREATE UNIQUE INDEX IF NOT EXISTS task_acceptances_open ON task_acceptances(task_id) WHERE reopened_at IS NULL;
-- #23: reported provider usage receipts. `event_id` is the
-- provider/event identity: the PRIMARY KEY is the dedupe, so a
-- repeated receipt contributes once. Token columns are nullable —
-- missing provider figures stay missing, never zero. See usage.rs.
CREATE TABLE IF NOT EXISTS usage_events(
  event_id TEXT PRIMARY KEY, task_id INTEGER NOT NULL REFERENCES tasks(id),
  run_id INTEGER, provider TEXT, model TEXT,
  input_tokens INTEGER, output_tokens INTEGER, total_tokens INTEGER,
  recorded_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS usage_events_task ON usage_events(task_id, recorded_at);
CREATE INDEX IF NOT EXISTS usage_events_run ON usage_events(run_id);
-- Slice 3.5: compensation records. A step that completed before its
-- run failed declares how to undo its effects (compensation.action in
-- the definition); the record is the declaration itself, not an
-- execution — no compensating call runs in this slice. status is
-- pending | ran | succeeded | impossible: `ran` means the declared
-- compensation was recorded, `impossible` means the step declared
-- none, `succeeded` is reserved for a later slice that executes a
-- compensation and confirms it.
CREATE TABLE IF NOT EXISTS compensations(
  id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, step_key TEXT NOT NULL,
  action TEXT NOT NULL, status TEXT NOT NULL, recorded_at INTEGER NOT NULL,
  UNIQUE(run_id, step_key));
CREATE INDEX IF NOT EXISTS compensations_run ON compensations(run_id, step_key);
CREATE TABLE IF NOT EXISTS approvals(
  id TEXT PRIMARY KEY, decision_id TEXT NOT NULL, scope_kind TEXT NOT NULL, target TEXT NOT NULL,
  session_id TEXT, task_id INTEGER, workspace_id INTEGER, agent_id TEXT, reason TEXT NOT NULL,
  status TEXT NOT NULL, max_uses INTEGER, uses INTEGER NOT NULL DEFAULT 0, expires_at INTEGER,
  decided_at INTEGER, decision_note TEXT, created_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS assistant_watches(
  id TEXT PRIMARY KEY, task_id INTEGER NOT NULL, triggers TEXT NOT NULL, status TEXT NOT NULL,
  triggered_event TEXT, created_at INTEGER NOT NULL, triggered_at INTEGER);
CREATE TABLE IF NOT EXISTS workflow_ref_proofs(
  task_id INTEGER NOT NULL, reported_at INTEGER NOT NULL, step_run_id INTEGER NOT NULL, owner_session TEXT NOT NULL,
  assignment_epoch TEXT NOT NULL, ref_index INTEGER NOT NULL, ref_json TEXT NOT NULL, sha256 TEXT NOT NULL, size INTEGER NOT NULL,
  PRIMARY KEY(task_id, reported_at));
CREATE TRIGGER IF NOT EXISTS workflow_ref_proofs_immutable BEFORE UPDATE ON workflow_ref_proofs
  BEGIN SELECT RAISE(ABORT, 'workflow ref proofs are immutable'); END;
CREATE TABLE IF NOT EXISTS artifacts(
  id TEXT PRIMARY KEY, workspace_id INTEGER NOT NULL, task_id INTEGER, session_id TEXT,
  name TEXT NOT NULL, kind TEXT NOT NULL, mime TEXT NOT NULL, size_bytes INTEGER NOT NULL,
  sha256 TEXT NOT NULL, storage_path TEXT NOT NULL, created_by TEXT NOT NULL, created_at INTEGER NOT NULL,
  -- Slice 3.9: artifacts v2 (ontology p.17/24). `kind2` is content |
  -- external_reference: a content artifact is a file or JSON value
  -- with a content hash; an external reference is something that
  -- happened in another system (system, external id / URL,
  -- verification result, idempotency key in `reference`) and has no
  -- content hash, no bytes and no storage path. `version_no` is the
  -- version in the chain: editing creates a new version (a new row)
  -- with `supersedes_id` pointing at the previous one; old versions
  -- are immutable (see the trigger below) and stay addressable.
  -- `run_id` / `step_key` are the run-level provenance: which run and
  -- step produced this version.
  kind2 TEXT NOT NULL DEFAULT 'content', reference TEXT,
  version_no INTEGER NOT NULL DEFAULT 1, supersedes_id TEXT,
  run_id TEXT, step_key TEXT);
CREATE INDEX IF NOT EXISTS artifacts_task ON artifacts(task_id, created_at);
CREATE INDEX IF NOT EXISTS artifacts_workspace ON artifacts(workspace_id, created_at);
CREATE INDEX IF NOT EXISTS artifacts_version ON artifacts(workspace_id, name, version_no);
CREATE INDEX IF NOT EXISTS artifacts_run ON artifacts(run_id, step_key, version_no);
CREATE TRIGGER IF NOT EXISTS artifacts_immutable BEFORE UPDATE ON artifacts
  BEGIN SELECT RAISE(ABORT, 'artifacts are immutable; editing creates a new version'); END;
-- Slice 3.9: cross-project handoff (ontology p.24). A grant is an
-- explicit, read-only, version-pinned grant of one artifact version
-- to one child run. It never opens the whole source project: a run
-- sees an out-of-project artifact only through a grant naming its
-- exact version.
CREATE TABLE IF NOT EXISTS artifact_grants(
  id TEXT PRIMARY KEY, artifact_id TEXT NOT NULL, artifact_version INTEGER NOT NULL,
  grantee_run_id TEXT NOT NULL, granted_by TEXT NOT NULL, granted_at INTEGER NOT NULL,
  UNIQUE(artifact_id, artifact_version, grantee_run_id));
CREATE INDEX IF NOT EXISTS artifact_grants_run ON artifact_grants(grantee_run_id, artifact_id);
-- Slice 3.9: workflow triggers — a declaration that a workflow starts
-- when a bus event arrives. `event_key` + `correlation_key` match
-- the event; `workspace` is the project the child runs in;
-- `inputs_template` is a JSON object rendered with the triggering
-- run's inputs and settled step outputs; `artifact_grants` is the
-- handoff declaration (see `start_triggered_runs_in`): pinned
-- artifact ids, names, or parent step keys, resolved to exact
-- versions and recorded as artifact_grants on the child run.
CREATE TABLE IF NOT EXISTS workflow_triggers(
  id TEXT PRIMARY KEY, workflow_id TEXT NOT NULL, event_key TEXT NOT NULL,
  correlation_key TEXT, workspace TEXT NOT NULL,
  inputs_template TEXT NOT NULL DEFAULT '{}', artifact_grants TEXT NOT NULL DEFAULT '[]',
  enabled INTEGER NOT NULL DEFAULT 1, created_by TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS workflow_triggers_event ON workflow_triggers(event_key, enabled);
CREATE TABLE IF NOT EXISTS operator_sessions (
    token_hash TEXT PRIMARY KEY,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    label TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS runtimes(
  id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE COLLATE NOCASE, driver TEXT NOT NULL,
  config TEXT NOT NULL DEFAULT '{}', tiers TEXT NOT NULL DEFAULT '{}',
  models TEXT NOT NULL DEFAULT '[]', status TEXT NOT NULL DEFAULT '{}',
  -- "seeded" only (ordering/compatibility): it no longer grants or blocks anything.
  builtin INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
-- GitHub Connections slice: GitHub is a first-class Connection. One
-- GitHub App per account shared by agents; OAuth is the second auth
-- option; only ONE connection per account per workspace. Secrets live
-- in connection_secrets (same protection as runtime secrets: plaintext
-- in Krino's local database, redacted from every public read; there is
-- no separate vault yet — see connections.rs). agent_connections is the
-- explicit grant: a connection is usable by an agent only when a row
-- exists here. workflow_trust_grants is the recorded, revocable,
-- exact-match grant that lets a schedule/trigger start a run carrying
-- script trust / connections for one (workflow, revision, workspace).
CREATE TABLE IF NOT EXISTS connections(
  id TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('github')),
  auth_kind TEXT NOT NULL CHECK(auth_kind IN ('github_app','oauth')),
  account_login TEXT, account_id INTEGER, display_name TEXT NOT NULL,
  workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  app_id TEXT, installation_id INTEGER, client_id TEXT,
  scopes TEXT NOT NULL DEFAULT '[]', repos TEXT NOT NULL DEFAULT '[]',
  status TEXT NOT NULL DEFAULT 'active' CHECK(status IN ('active','revoked','suspended')),
  last_verified_at INTEGER, last_error TEXT,
  created_by TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  UNIQUE(kind,account_id,workspace_id),
  UNIQUE(kind,account_login COLLATE NOCASE,workspace_id));
CREATE TABLE IF NOT EXISTS connection_secrets(
  connection_id TEXT NOT NULL REFERENCES connections(id),
  secret_kind TEXT NOT NULL CHECK(secret_kind IN ('app_private_key','oauth_refresh_token','oauth_client_secret','webhook_secret')),
  secret_value TEXT NOT NULL,
  PRIMARY KEY(connection_id,secret_kind));
CREATE TABLE IF NOT EXISTS connection_boards(
  connection_id TEXT PRIMARY KEY REFERENCES connections(id),
  project_id TEXT NOT NULL, owner TEXT, number INTEGER, title TEXT, url TEXT,
  draft_only INTEGER NOT NULL DEFAULT 0, verified TEXT NOT NULL DEFAULT 'null',
  reverify INTEGER NOT NULL DEFAULT 0, proven_generation INTEGER NOT NULL DEFAULT 0,
  mapped_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS connection_cred_gen(
  connection_id TEXT PRIMARY KEY, gen INTEGER NOT NULL DEFAULT 0);
-- #94 tracker contract: the exact external item a task references,
-- the one designated Result field on the mapped board, and the
-- writeback of an accepted outcome (one row per acceptance).
CREATE TABLE IF NOT EXISTS task_tracker_links(
  task_id INTEGER PRIMARY KEY REFERENCES tasks(id),
  connection_id TEXT NOT NULL REFERENCES connections(id),
  item_id TEXT NOT NULL, linked_at INTEGER NOT NULL,
  UNIQUE(connection_id,item_id));
CREATE TABLE IF NOT EXISTS connection_board_fields(
  connection_id TEXT PRIMARY KEY REFERENCES connections(id),
  project_id TEXT NOT NULL, field_id TEXT NOT NULL, field_name TEXT, set_at INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS tracker_writebacks(
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  task_id INTEGER NOT NULL REFERENCES tasks(id),
  acceptance_id INTEGER NOT NULL REFERENCES task_acceptances(id),
  connection_id TEXT NOT NULL, item_id TEXT NOT NULL, project_id TEXT NOT NULL, field_id TEXT NOT NULL,
  value TEXT NOT NULL,
  state TEXT NOT NULL CHECK(state IN ('pending','saved','failed','superseded')),
  attempts INTEGER NOT NULL DEFAULT 0, next_attempt_at INTEGER NOT NULL,
  last_error TEXT, saved_at INTEGER, receipt TEXT, notified INTEGER NOT NULL DEFAULT 0,
  claim INTEGER NOT NULL DEFAULT 0,
  -- The field's value observed before the first send (NULL = empty), so an
  -- ambiguous retry can tell its own earlier write from an outside edit.
  pre_known INTEGER NOT NULL DEFAULT 0, pre_value TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
  UNIQUE(task_id,acceptance_id));
CREATE TABLE IF NOT EXISTS agent_connections(
  agent_id TEXT NOT NULL, connection_id TEXT NOT NULL REFERENCES connections(id),
  workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  granted_by TEXT NOT NULL, granted_at INTEGER NOT NULL,
  PRIMARY KEY(agent_id,connection_id));
CREATE TABLE IF NOT EXISTS workflow_trust_grants(
  id TEXT PRIMARY KEY, workflow_id TEXT NOT NULL, definition_revision INTEGER NOT NULL,
  workspace_id INTEGER NOT NULL REFERENCES workspaces(id),
  connection_ids TEXT NOT NULL DEFAULT '[]', script_trust INTEGER NOT NULL DEFAULT 0,
  -- Trust-relaxation auto-send slice: the action kinds this grant
  -- lets a `when: "trust"` gate auto-approve (see
  -- src/store/workflow_runs.rs `try_trust_auto_send_in`). Empty
  -- means no auto-send: Guarded stays the default, and an
  -- irreversible kind is covered only when named here explicitly.
  auto_send_kinds TEXT NOT NULL DEFAULT '[]',
  -- Multi-user: the operator this grant is scoped to (NULL:
  -- unscoped, matches any caller). Scoped grants coexist with each
  -- other and with an unscoped grant for the same triple.
  operator_scope TEXT,
  granted_by TEXT NOT NULL, granted_at INTEGER NOT NULL, expires_at INTEGER, revoked_at INTEGER);
CREATE UNIQUE INDEX IF NOT EXISTS workflow_trust_grants_live
  ON workflow_trust_grants(workflow_id,definition_revision,workspace_id,COALESCE(operator_scope,'')) WHERE revoked_at IS NULL;
-- Relay slice (v1): a relay key is a labelled secret a Krino Relay
-- host verifies, modelled exactly on operator MCP keys — the secret
-- is returned once, only its sha256 is stored, max 20 active, per
-- label revocable. A relay key never authenticates to the main desk
-- or MCP; it only lets one relay host accept launches from the main
-- Krino that holds the secret (see src/relay/).
CREATE TABLE IF NOT EXISTS relay_keys(
  id TEXT PRIMARY KEY, label TEXT NOT NULL, key_hash TEXT NOT NULL UNIQUE,
  created_at INTEGER NOT NULL, last_used_at INTEGER, revoked_at INTEGER);
CREATE UNIQUE INDEX IF NOT EXISTS relay_keys_active_label ON relay_keys(label COLLATE NOCASE)
  WHERE revoked_at IS NULL;
-- Relay slice (v1): machines are the remote hosts a relay runs on.
-- `base_url` is loopback http (local/test only) or remote https —
-- plaintext remote is refused by valid_server_url, because Krino
-- has no TLS listener yet (see src/relay/protocol.rs). `secret` /
-- `secret_env` hold the relay key for this machine (redacted from
-- public reads, like runtime secrets). `fingerprint` is pinned on
-- first successful health probe and must match afterwards.
CREATE TABLE IF NOT EXISTS machines(
  id TEXT PRIMARY KEY, name TEXT NOT NULL, base_url TEXT NOT NULL,
  auth_kind TEXT NOT NULL DEFAULT 'relay_key' CHECK(auth_kind IN ('relay_key')),
  secret TEXT NOT NULL DEFAULT '', secret_env TEXT NOT NULL DEFAULT '',
  fingerprint TEXT, last_seen_at INTEGER,
  tls_cert_pem TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
"#;

/// Events kept per session; older ones are pruned.
const EVENTS_PER_SESSION: i64 = 3000;

struct OperatorInput {
    source: i64,
    text: String,
    holds: Option<sessions::HoldSnapshot>,
    order: Option<i64>,
    context: Option<InputContext>,
}

pub struct Store {
    conn: Mutex<Connection>,
    pub root: PathBuf,
    /// Every stored AG-UI event, for live streams.
    pub events: broadcast::Sender<Value>,
    /// Wakes the dispatcher after a relevant write.
    pub wake: Arc<Notify>,
    /// GitHub installation / OAuth access tokens, in memory only:
    /// (token, expires_at_ms). Never persisted; cleared on revoke.
    /// See src/store/connections.rs (`github_token`).
    pub(crate) github_tokens: Mutex<std::collections::HashMap<String, (String, i64)>>,
    /// Relay launch leases, in memory only, keyed by sha256 of the
    /// lease token: (lease token digest -> lease). Never persisted;
    /// a restart drops every live lease, and main refuses any new
    /// mint/dispatch for a dead lease. See src/relay/leases.rs.
    pub(crate) relay_leases: Mutex<std::collections::HashMap<String, crate::relay::leases::RelayLease>>,
    /// Opt-in writeback fault injection (`KRINO_FAULT_WRITEBACK_FAILS`); see tracker.rs.
    pub(crate) writeback_faults: tracker::WritebackFaults,
}

pub type Db = Arc<Store>;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub max_agents: u32,
    pub default_tool: String,
    pub default_model: Option<String>,
    #[serde(default = "default_tier_names")]
    pub tier_names: Vec<String>,
    pub model_tiers: Option<ModelTiers>,
    #[serde(default)]
    pub runtime_tiers: std::collections::BTreeMap<String, ModelTiers>,
    pub default_permissions: String,
    pub extra_deny: Vec<String>,
    pub automatic_check_ins: bool,
    pub copilot_path: Option<String>,
    pub agency_path: Option<String>,
    #[serde(default)]
    pub opencode_path: Option<String>,
    pub generic_harness: Option<crate::runner::harness::GenericCliHarness>,
    pub server_harness: Option<crate::runner::harness::ServerHarness>,
    pub operator: String,
    #[serde(default = "default_product_name")]
    pub product_name: String,
    #[serde(default = "default_home_name")]
    pub home_name: String,
    #[serde(default = "default_assistant_name")]
    pub assistant_name: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    /// The agent that runs missions which don't name one.
    pub default_agent: String,
    /// `pending` until the first-run wizard picks a primary runtime; existing desks are
    /// migrated to `applied` so they never see the wizard.
    #[serde(default = "default_onboarding_state")]
    pub onboarding_state: String,
    /// `unseeded` | `assistant-only` | `starters`: what the wizard actually created.
    #[serde(default = "default_agent_seeding")]
    pub agent_seeding: String,
    #[serde(default = "default_onboarding_version")]
    pub onboarding_version: i64,
    /// Known model rates for estimated cost (#23), keyed by exact
    /// model name. Empty by default: an unlisted model has an unknown
    /// rate and its cost displays as unknown, never zero.
    #[serde(default)]
    pub model_rates: std::collections::BTreeMap<String, ModelRate>,
}

/// A known model rate: micro-USD per million tokens, input and output.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRate {
    pub input_micro_usd_per_million: i64,
    pub output_micro_usd_per_million: i64,
}

pub const ONBOARDING_PENDING: &str = "pending";
pub const ONBOARDING_APPLIED: &str = "applied";
pub const AGENT_SEEDING_UNSEEDED: &str = "unseeded";
pub const AGENT_SEEDING_ASSISTANT_ONLY: &str = "assistant-only";
pub const AGENT_SEEDING_STARTERS: &str = "starters";

fn default_onboarding_state() -> String { ONBOARDING_PENDING.into() }
fn default_agent_seeding() -> String { AGENT_SEEDING_UNSEEDED.into() }
fn default_onboarding_version() -> i64 { 1 }

fn default_product_name() -> String { "Krino".into() }
fn default_home_name() -> String { "Home".into() }
fn default_assistant_name() -> String { "Assistant".into() }
fn default_accent() -> String { "#5b5bd6".into() }
pub fn default_tier_names() -> Vec<String> {
    vec!["fast".into(), "workhorse".into(), "frontier".into()]
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_agents: 3,
            default_tool: "copilot".into(),
            default_model: None,
            tier_names: default_tier_names(),
            model_tiers: None,
            runtime_tiers: std::collections::BTreeMap::new(),
            default_permissions: "guarded".into(),
            extra_deny: vec![],
            automatic_check_ins: true,
            copilot_path: None,
            agency_path: None,
            opencode_path: None,
            generic_harness: None,
            server_harness: None,
            operator: std::env::var("USERNAME")
                .or_else(|_| std::env::var("USER"))
                .unwrap_or_else(|_| "the operator".into()),
            product_name: default_product_name(),
            home_name: default_home_name(),
            assistant_name: default_assistant_name(),
            accent: default_accent(),
            default_agent: "coder".into(),
            onboarding_state: default_onboarding_state(),
            agent_seeding: default_agent_seeding(),
            onboarding_version: default_onboarding_version(),
            model_rates: std::collections::BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Names {
    pub product: String,
    pub operator: String,
    pub assistant: String,
}

impl Names {
    pub fn quoted_product(&self) -> String {
        quote_name(&self.product)
    }

    pub fn quoted_operator(&self) -> String {
        quote_name(&self.operator)
    }

    pub fn quoted_assistant(&self) -> String {
        quote_name(&self.assistant)
    }
}

impl Settings {
    pub fn operator_display(&self) -> String {
        let operator = self.operator.trim();
        if operator.is_empty() {
            "the operator".into()
        } else {
            operator.into()
        }
    }

    pub fn names(&self) -> Names {
        Names {
            product: self.product_name.clone(),
            operator: self.operator_display(),
            assistant: self.assistant_name.clone(),
        }
    }
}

pub const ACCENTS: [&str; 9] = [
    "#5b5bd6", "#7c3aed", "#2563eb", "#0ea5e9", "#0f9d8a",
    "#16a34a", "#d97706", "#ef5b2f", "#e11d48",
];

pub fn valid_tier_slug(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && name.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
}

pub fn tier_display_name(slug: &str) -> String {
    let mut chars = slug.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ModelTiers(pub std::collections::BTreeMap<String, Option<String>>);

impl ModelTiers {
    pub fn get(&self, tier: &str) -> Option<&str> {
        self.0
            .get(tier)
            .and_then(|v| v.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn has_any(&self) -> bool {
        self.0.values().any(|v| v.as_deref().is_some_and(|s| !s.trim().is_empty()))
    }

    pub fn validate(&self) -> Result<()> {
        for (k, v) in &self.0 {
            if !valid_tier_slug(k) {
                return Err(bad(format!(
                    "Invalid tier name \"{k}\": use lowercase letters, digits, hyphens, or underscores starting with a letter."
                )));
            }
            if let Some(id) = v.as_deref() {
                if id.trim().starts_with("tier:") {
                    return Err(bad("Model tier mappings must be literal model IDs"));
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ModelSpec { AgentDefault, Tier(String), Literal(String) }

pub fn parse_model_spec_with(spec: Option<&str>, allowed_tiers: &[String]) -> Result<ModelSpec> {
    let value = spec.unwrap_or_default().trim();
    Ok(match value.strip_prefix("tier:") {
        Some(name) if allowed_tiers.iter().any(|t| t == name) => ModelSpec::Tier(name.to_owned()),
        Some(name) => {
            let list = match allowed_tiers.len() {
                0 => String::new(),
                1 => allowed_tiers[0].clone(),
                n => format!("{} or {}", allowed_tiers[..n - 1].join(", "), allowed_tiers[n - 1]),
            };
            return Err(Error::new(
                400,
                "UNKNOWN_MODEL_TIER",
                format!("Unknown model tier \"{name}\". Use {list}."),
            ));
        }
        None if value.is_empty() => ModelSpec::AgentDefault,
        None => ModelSpec::Literal(value.to_owned()),
    })
}

pub fn resolve_model(spec: Option<&str>, agent: Option<&AgentRow>, settings: &Settings) -> Result<Option<String>> {
    resolve_model_for_tool(spec, agent, settings, agent.map(|a| a.tool.as_str()).unwrap_or(&settings.default_tool))
}

pub fn resolve_model_for_tool(
    spec: Option<&str>,
    agent: Option<&AgentRow>,
    settings: &Settings,
    tool: &str,
) -> Result<Option<String>> {
    for value in [spec, agent.and_then(|a| a.model.as_deref()), settings.default_model.as_deref()] {
        match parse_model_spec_with(value, &settings.tier_names)? {
            ModelSpec::AgentDefault => continue,
            ModelSpec::Literal(id) => return Ok(Some(id)),
            ModelSpec::Tier(tier) => {
                let id = settings
                    .runtime_tiers
                    .get(tool)
                    .and_then(|t| t.get(&tier))
                    .or_else(|| settings.model_tiers.as_ref().and_then(|t| t.get(&tier)));
                let name = tier_display_name(&tier);
                let id = id.ok_or_else(|| conflict(
                    "TIER_NOT_SET_UP", format!("{name} isn't set up. Set it in Settings → Models, or pick another model.")))?;
                return Ok(Some(id.to_owned()));
            }
        }
    }
    Ok(None)
}

pub const PERMISSIONS: [&str; 3] = ["guarded", "autopilot", "read-only"];

fn personal_names_match(left: &str, right: &str) -> bool {
    fn key(value: &str) -> String {
        let mut folded = String::new();
        let normalized: String = value.nfkd().collect();
        let trimmed = normalized.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        for c in trimmed.chars().flat_map(char::to_lowercase) {
            match c {
                '\u{FF21}'..='\u{FF3A}' => folded.push((c as u32 - '\u{FF21}' as u32 + 'a' as u32) as u8 as char),
                '\u{FF41}'..='\u{FF5A}' => folded.push((c as u32 - '\u{FF41}' as u32 + 'a' as u32) as u8 as char),
                '\u{FB00}' => folded.push_str("ff"),
                '\u{FB01}' => folded.push_str("fi"),
                '\u{FB02}' => folded.push_str("fl"),
                '\u{FB03}' => folded.push_str("ffi"),
                '\u{FB04}' => folded.push_str("ffl"),
                '\u{FB05}' | '\u{FB06}' => folded.push_str("st"),
                '\u{00df}' | '\u{1e9e}' => folded.push_str("ss"),
                '\u{00e6}' | '\u{00c6}' => folded.push_str("ae"),
                '\u{00f8}' | '\u{00d8}' => folded.push_str("o"),
                '\u{00f0}' | '\u{00d0}' => folded.push_str("d"),
                '\u{00fe}' | '\u{00de}' => folded.push_str("th"),
                '\u{017f}' => folded.push('s'),
                '\u{0392}' | '\u{03d0}' | '\u{03b2}' => folded.push('\u{03b2}'),
                '\u{0398}' | '\u{03d1}' | '\u{03b8}' => folded.push('\u{03b8}'),
                '\u{03a3}' | '\u{03c2}' | '\u{03c3}' | '\u{03f2}' | '\u{03f9}' => folded.push('\u{03c3}'),
                '\u{03a6}' | '\u{03c6}' | '\u{03d5}' => folded.push('\u{03c6}'),
                '\u{1c80}' => folded.push('\u{0432}'),
                '\u{1c81}' => folded.push('\u{0434}'),
                '\u{1c82}' => folded.push('\u{043e}'),
                '\u{1c83}' => folded.push('\u{0441}'),
                '\u{1c84}' | '\u{1c85}' => folded.push('\u{0442}'),
                '\u{1c86}' => folded.push('\u{044a}'),
                '\u{1c87}' => folded.push('\u{0463}'),
                '\u{1c88}' => folded.push('\u{a64b}'),
                '\u{0131}' => folded.push('i'),
                '\u{0130}' => folded.push('i'),
                '\u{00c0}'..='\u{00c4}' | '\u{00e0}'..='\u{00e4}' => folded.push('a'),
                '\u{212b}' | '\u{00c5}' | '\u{00e5}' => folded.push('a'),
                '\u{00c7}' | '\u{00e7}' => folded.push('c'),
                '\u{00c8}'..='\u{00cb}' | '\u{00e8}'..='\u{00eb}' => folded.push('e'),
                '\u{00cc}'..='\u{00cf}' | '\u{00ec}'..='\u{00ef}' => folded.push('i'),
                '\u{00d1}' | '\u{00f1}' => folded.push('n'),
                '\u{00d2}'..='\u{00d6}' | '\u{00f2}'..='\u{00f6}' => folded.push('o'),
                '\u{00d9}'..='\u{00dc}' | '\u{00f9}'..='\u{00fc}' => folded.push('u'),
                '\u{00dd}' | '\u{00fd}' | '\u{00ff}' => folded.push('y'),
                '\u{0178}' => folded.push('y'),
                c if matches!(c,
                    '\u{0300}'..='\u{036f}' |
                    '\u{1ab0}'..='\u{1aff}' |
                    '\u{1dc0}'..='\u{1dff}' |
                    '\u{20d0}'..='\u{20ff}' |
                    '\u{fe20}'..='\u{fe2f}') => {},
                c => folded.push(c),
            }
        }
        folded
    }
    key(left) == key(right)
}

fn trim_personal_name(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

fn personal_name(value: &str, allow_blank: bool) -> Result<String> {
    let invalid_line = value.chars().any(|c| {
        c.is_control() || c == '\u{2028}' || c == '\u{2029}'
    });
    let value = trim_personal_name(value);
    if allow_blank && value.is_empty() && !invalid_line {
        return Ok(String::new());
    }
    if invalid_line || value.chars().count() > 40 || (!allow_blank && value.is_empty()) {
        return Err(bad("Names must be 1–40 characters on one line"));
    }
    Ok(value.to_owned())
}

fn quote_name(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a personal name cannot fail")
}

pub fn check_permissions(p: &str) -> Result<()> {
    if PERMISSIONS.contains(&p) {
        Ok(())
    } else {
        Err(bad("permissions must be guarded, autopilot or read-only"))
    }
}
pub fn check_tool(t: &str) -> Result<()> {
    if valid_runtime_slug(t) {
        Ok(())
    } else {
        Err(bad("Runtime ID must be lowercase letters, digits, dashes or underscores"))
    }
}

fn permission_rank(p: &str) -> u8 {
    match p {
        "read-only" => 0,
        "guarded" => 1,
        _ => 2,
    }
}

/// The narrower of two permission modes: delegation never widens what an agent may do.
pub fn narrower(requested: &str, caller: &str) -> String {
    if permission_rank(requested) <= permission_rank(caller) {
        requested.to_owned()
    } else {
        caller.to_owned()
    }
}

impl Store {
    pub(crate) fn tier_names_in(c: &Connection) -> Vec<String> {
        Self::settings_in(c).map(|s| s.tier_names).unwrap_or_else(|_| default_tier_names())
    }

    #[cfg(test)]
    pub fn resolve_model_for_runtime(
        &self,
        spec: Option<&str>,
        agent: Option<&AgentRow>,
        settings: &Settings,
        runtime_id: &str,
    ) -> Result<Option<String>> {
        let rt_tiers = Self::runtime_tiers_in(&self.db(), runtime_id);
        for value in [spec, agent.and_then(|a| a.model.as_deref()), settings.default_model.as_deref()] {
            match parse_model_spec_with(value, &settings.tier_names)? {
                ModelSpec::AgentDefault => continue,
                ModelSpec::Literal(id) => return Ok(Some(id)),
                ModelSpec::Tier(tier) => {
                    let id = rt_tiers
                        .as_ref()
                        .and_then(|t| t.get(&tier))
                        .or_else(|| settings.runtime_tiers.get(runtime_id).and_then(|t| t.get(&tier)))
                        .or_else(|| settings.model_tiers.as_ref().and_then(|t| t.get(&tier)));
                    let name = tier_display_name(&tier);
                    let id = id.ok_or_else(|| conflict(
                        "TIER_NOT_SET_UP", format!("{name} isn't set up for this CLI. Set it in Settings → Models or on the CLI, or pick a specific model.")))?;
                    return Ok(Some(id.to_owned()));
                }
            }
        }
        Ok(None)
    }

    pub fn open(root: &Path) -> Result<Db> {
        std::fs::create_dir_all(root)?;
        let conn = Connection::open(root.join("krino.db"))?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        Self::migrate(&conn)?;
        let (events, _) = broadcast::channel(1024);
        Ok(Arc::new(Store {
            conn: Mutex::new(conn),
            root: root.to_path_buf(),
            events,
            wake: Arc::new(Notify::new()),
            github_tokens: Mutex::new(std::collections::HashMap::new()),
            relay_leases: Mutex::new(std::collections::HashMap::new()),
            writeback_faults: tracker::WritebackFaults::from_env(),
        }))
    }

    /// Bring databases made by earlier builds up to the current schema (idempotent).
    fn migrate(conn: &Connection) -> Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(SCHEMA)?;
        let has_column = |table: &str, column: &str| -> Result<bool> {
            let mut st = conn.prepare(&format!("PRAGMA table_info({table})"))?;
            let names = st
                .query_map([], |r| r.get::<_, String>(1))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(names.iter().any(|n| n == column))
        };
        if !has_column("tasks", "isolation")? {
            conn.execute_batch("ALTER TABLE tasks ADD COLUMN isolation TEXT;")?;
        }
        // 0.2: agents run missions; projects get a description.
        for (table, column) in [("tasks", "agent_id"), ("tasks", "done_when"), ("tasks", "origin"), ("sessions", "agent_id"),
            ("schedules", "agent_id"), ("workspaces", "about")]
        {
            if !has_column(table, column)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT;"))?;
            }
        }
        // A workspace the product itself manages (never a user folder) is marked so the
        // legacy project projection can never list it as a project of its own.
        if !has_column("workspaces", "managed")? {
            conn.execute_batch("ALTER TABLE workspaces ADD COLUMN managed INTEGER NOT NULL DEFAULT 0;")?;
        }
        if !has_column("mail", "to_task")? {
            conn.execute_batch("ALTER TABLE mail ADD COLUMN to_task INTEGER;")?;
        }
        if !has_column("sessions", "message_wake_scope")? {
            conn.execute_batch("ALTER TABLE sessions ADD COLUMN message_wake_scope TEXT;")?;
        }
        for (table, column) in [("sessions", "message_wake_decision"), ("sessions", "pending_parts"), ("runs", "consumed_pending"), ("operator_messages", "accepted_holds")] {
            if !has_column(table, column)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} TEXT;"))?;
            }
        }
        if !has_column("task_acceptances", "reopen_direction")? {
            conn.execute_batch("ALTER TABLE task_acceptances ADD COLUMN reopen_direction TEXT;")?;
        }
        if !has_column("operator_messages", "operator_order")? {
            conn.execute_batch("ALTER TABLE operator_messages ADD COLUMN operator_order INTEGER;")?;
        }
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS mail_recipient ON mail(to_session,id);
             CREATE INDEX IF NOT EXISTS mail_mission ON mail(to_task,id);",
        )?;
        for (table, column, kind) in [
            ("runs", "task_id", "INTEGER"),
            ("runs", "activated_at", "INTEGER"),
            ("operator_messages", "context", "TEXT"),
            ("operator_messages", "queue_id", "TEXT"),
            ("operator_messages", "queue_priority", "INTEGER"),
            ("operator_messages", "message_ack", "TEXT"),
            ("sessions", "attention_context", "TEXT"),
            // Durable owner of a Krino-managed private workspace; never derived from link rows.
            ("workspaces", "owner_project_id", "TEXT"),
        ] {
            if !has_column(table, column)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind};"))?;
            }
        }
        conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS workspaces_owner_project ON workspaces(owner_project_id)
            WHERE owner_project_id IS NOT NULL;")?;
        conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS operator_queue_key ON operator_messages(queue_id)
            WHERE queue_id IS NOT NULL;
            CREATE INDEX IF NOT EXISTS operator_inbox ON operator_messages(session_id) WHERE delivered_at IS NULL;")?;
        for (table, column, kind) in [
            ("workspaces", "allowed_dirs", "TEXT"),
            ("agents", "allowed_dirs", "TEXT"),
            // #11: re-ask when a grouped answer is unclear; on for every agent until switched off.
            ("agents", "follow_up_on_unclear_answers", "INTEGER NOT NULL DEFAULT 1"),
            ("tasks", "outcome", "TEXT"),
            ("tasks", "workflow_step_run_id", "INTEGER"),
            ("tasks", "stance", "TEXT"),
            ("tasks", "extra_addons", "TEXT NOT NULL DEFAULT '[]'"),
            ("tasks", "inherited_fields", "INTEGER NOT NULL DEFAULT 0"),
            ("tasks", "requires_worker_tools", "INTEGER NOT NULL DEFAULT 0"),
            ("runs", "resolved_model", "TEXT"),
            ("schedules", "blocked_reason", "TEXT"),
            // Slice 3.12: schedules gain a workflow target.
            ("schedules", "workflow_id", "TEXT"),
            ("schedules", "target_kind", "TEXT NOT NULL DEFAULT 'task'"),
            ("workflow_step_runs", "script_receipt", "TEXT"),
            ("tasks", "refs", "TEXT"),
            ("tasks", "route", "TEXT"),
            ("workflow_step_runs", "refs", "TEXT"),
            ("workflow_step_runs", "route", "TEXT"),
            ("tasks", "revises_task_id", "INTEGER"),
            ("sessions", "external_session_id", "TEXT"),
            ("sessions", "remote_workdir", "TEXT"),
            ("workspaces", "remote_dirs", "TEXT NOT NULL DEFAULT '{}'"),
            // Slice 3.7: human tasks (owner_kind / due_at / on_overdue /
            // overdue_notified_at) and gate artifact pins.
            ("tasks", "owner_kind", "TEXT NOT NULL DEFAULT 'agent' CHECK(owner_kind IN ('agent','person'))"),
            ("tasks", "due_at", "INTEGER"),
            ("tasks", "on_overdue", "TEXT CHECK(on_overdue IS NULL OR on_overdue IN ('remind','escalate','pause','cancel'))"),
            ("tasks", "overdue_notified_at", "INTEGER"),
            // Slice 3.8: the mission completion contract's declared
            // criteria live on the task itself.
            ("tasks", "criteria", "TEXT"),
            // Multi-user: human-task assignment and completion
            // attribution (strings, no users table yet).
            ("tasks", "assigned_to", "TEXT"),
            ("tasks", "completed_by", "TEXT"),
            ("workflow_step_runs", "artifact_id", "TEXT"),
            ("workflow_step_runs", "artifact_version", "TEXT"),
            // TLS (A1): a machine may pin its relay's self-signed
            // certificate PEM, so `https://` relays work without a
            // publicly trusted certificate. The PEM is never in
            // public JSON (only `has_tls_cert`).
            ("machines", "tls_cert_pem", "TEXT NOT NULL DEFAULT ''"),
            // GatePolicy end-to-end (C1/C2): a gate step's dispatched
            // review task and the reviewer's recorded proposal.
            ("workflow_step_runs", "review_task_id", "INTEGER"),
            ("workflow_step_runs", "review_proposal", "TEXT"),
            // Slice 3.9: artifacts v2 (kind2 / reference / versioning /
            // provenance) and the event bus columns.
            ("artifacts", "kind2", "TEXT NOT NULL DEFAULT 'content'"),
            ("artifacts", "reference", "TEXT"),
            ("artifacts", "version_no", "INTEGER NOT NULL DEFAULT 1"),
            ("artifacts", "supersedes_id", "TEXT"),
            ("artifacts", "run_id", "TEXT"),
            ("artifacts", "step_key", "TEXT"),
            ("events", "event_uid", "TEXT"),
            ("events", "event_key", "TEXT"),
            ("events", "correlation_key", "TEXT"),
            ("events", "triggers_processed", "INTEGER NOT NULL DEFAULT 0"),
            ("event_subscriptions", "source", "TEXT NOT NULL DEFAULT 'internal'"),
            // Slice 3.10: run triggers and parents.
            ("workflow_runs", "trigger", "TEXT NOT NULL DEFAULT 'manual'"),
            ("workflow_runs", "parent_run_id", "TEXT"),
            ("workflow_runs", "mission_id", "INTEGER"),
            ("workflow_runs", "handoff", "TEXT"),
            // GitHub Connections slice: connection columns on
            // subscriptions, schedules, triggers and tasks.
            ("event_subscriptions", "connection_id", "TEXT"),
            ("schedules", "connection_ids", "TEXT NOT NULL DEFAULT '[]'"),
            ("workflow_triggers", "connection_ids", "TEXT NOT NULL DEFAULT '[]'"),
            ("tasks", "connection_id", "TEXT"),
            // Trust-relaxation auto-send slice: the action kinds a
            // trust grant covers.
            ("workflow_trust_grants", "auto_send_kinds", "TEXT NOT NULL DEFAULT '[]'"),
            // Multi-user: per-operator trust-grant scope (NULL:
            // unscoped, matches any caller).
            ("workflow_trust_grants", "operator_scope", "TEXT"),
            // #89: the conversation message a task was promoted from.
            ("tasks", "source_session_id", "TEXT"),
            ("tasks", "source_message_id", "INTEGER"),
            ("tasks", "source_message_text", "TEXT"),
        ] {
            if !has_column(table, column)? {
                conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {kind};"))?;
            }
        }
        // #89: one message promotes to at most one task.
        conn.execute_batch("CREATE UNIQUE INDEX IF NOT EXISTS tasks_source_message
            ON tasks(source_session_id,source_message_id) WHERE source_message_id IS NOT NULL;")?;
        // An artifact id names one immutable version. A second request id
        // for the same transfer must not enqueue the child again.
        conn.execute_batch(
            "CREATE UNIQUE INDEX IF NOT EXISTS workflow_runs_handoff
             ON workflow_runs(workflow_id,parent_run_id,json_extract(handoff,'$.artifact_id'))
             WHERE handoff IS NOT NULL;
             CREATE INDEX IF NOT EXISTS artifacts_supersedes ON artifacts(supersedes_id);",
        )?;
        // Multi-user: the live-grant unique index must tell scoped
        // grants apart, so NULL scopes do not defeat uniqueness
        // (COALESCE turns NULL into '' for the index only). A plain
        // ALTER cannot change an index, so databases whose index
        // predates the scope column get it rebuilt here — after the
        // ALTER above added the column.
        if has_column("workflow_trust_grants", "operator_scope")? {
            conn.execute_batch(
                "DROP INDEX IF EXISTS workflow_trust_grants_live;
                 CREATE UNIQUE INDEX IF NOT EXISTS workflow_trust_grants_live
                   ON workflow_trust_grants(workflow_id,definition_revision,workspace_id,COALESCE(operator_scope,'')) WHERE revoked_at IS NULL;",
            )?;
        }
        // Slice 3.3: workflow_step_runs.attempt is now the Attempt counter
        // of the task bound to the row; send-back generations are
        // distinguished by generation, and the step row remembers which
        // task its next task revises. Old rows predate attempt tracking:
        // each was the sole recorded attempt of its task, so generation
        // takes the old attempt value and attempt resets to 1. A plain
        // ALTER cannot change the UNIQUE constraint, so databases without
        // generation get a table rebuild (same columns, same rows, same
        // ids). This runs after the ALTERs above so refs/route/
        // script_receipt exist for the copy.
        if !has_column("workflow_step_runs", "generation")? {
            conn.execute_batch(
                "CREATE TABLE workflow_step_runs_new(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, step_key TEXT NOT NULL,
                   kind TEXT NOT NULL, generation INTEGER NOT NULL DEFAULT 1, attempt INTEGER NOT NULL DEFAULT 1,
                   status TEXT NOT NULL, task_id INTEGER, decision_id TEXT, note TEXT, output_summary TEXT,
                   created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, completed_at INTEGER,
                   refs TEXT, route TEXT, script_receipt TEXT, revises_task_id INTEGER,
                   UNIQUE(run_id,step_key,generation,attempt));
                 INSERT INTO workflow_step_runs_new(id,run_id,step_key,kind,generation,attempt,status,task_id,
                   decision_id,note,output_summary,created_at,updated_at,completed_at,refs,route,script_receipt,revises_task_id)
                   SELECT id,run_id,step_key,kind,attempt,1,status,task_id,decision_id,note,output_summary,
                   created_at,updated_at,completed_at,refs,route,script_receipt,NULL FROM workflow_step_runs;
                 DROP TABLE workflow_step_runs;
                 ALTER TABLE workflow_step_runs_new RENAME TO workflow_step_runs;",
            )?;
        }
        // Slice 3.6: loop iterations and split branches share one step
        // key across rows, so the UNIQUE must tell them apart (iteration
        // for loop bodies, branch_key for split branches). A plain ALTER
        // cannot change the UNIQUE constraint, so databases without the
        // iteration column get a table rebuild (same columns, same rows,
        // same ids; iteration 1, no branch, no parent, no input for old
        // rows). This runs after the 3.3 rebuild above, so generation
        // and the ALTER-added columns already exist for the copy.
        if !has_column("workflow_step_runs", "iteration")? {
            conn.execute_batch(
                "CREATE TABLE workflow_step_runs_new(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, step_key TEXT NOT NULL,
                   kind TEXT NOT NULL, generation INTEGER NOT NULL DEFAULT 1, attempt INTEGER NOT NULL DEFAULT 1,
                   status TEXT NOT NULL, task_id INTEGER, decision_id TEXT, note TEXT, output_summary TEXT,
                   created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, completed_at INTEGER,
                   refs TEXT, route TEXT, script_receipt TEXT, revises_task_id INTEGER,
                   iteration INTEGER NOT NULL DEFAULT 1, branch_key TEXT NOT NULL DEFAULT '',
                   parent_step_key TEXT, input TEXT,
                   UNIQUE(run_id,step_key,branch_key,iteration,generation,attempt));
                 INSERT INTO workflow_step_runs_new(id,run_id,step_key,kind,generation,attempt,status,task_id,
                   decision_id,note,output_summary,created_at,updated_at,completed_at,refs,route,script_receipt,revises_task_id,
                   iteration,branch_key,parent_step_key,input)
                   SELECT id,run_id,step_key,kind,generation,attempt,status,task_id,decision_id,note,output_summary,
                   created_at,updated_at,completed_at,refs,route,script_receipt,revises_task_id,
                   1,'',NULL,NULL FROM workflow_step_runs;
                 DROP TABLE workflow_step_runs;
                 ALTER TABLE workflow_step_runs_new RENAME TO workflow_step_runs;",
            )?;
        }
        // #19: external intents gain a `void` status (operator
        // verification declared the effect did not happen). A plain
        // ALTER cannot change a CHECK, so databases whose table
        // predates it get a rebuild (same columns, same rows).
        let intent_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='external_intents'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if intent_sql.is_some_and(|sql| !sql.contains("'void'")) {
            conn.execute_batch(
                "CREATE TABLE external_intents_new(
                   idempotency_key TEXT PRIMARY KEY, run_id TEXT NOT NULL, step_key TEXT NOT NULL,
                   attempt INTEGER NOT NULL, target TEXT NOT NULL, payload_hash TEXT NOT NULL,
                   status TEXT NOT NULL CHECK(status IN ('prepared','dispatched','confirmed','void')),
                   external_ref TEXT, no_lookup INTEGER NOT NULL DEFAULT 0,
                   created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL);
                 INSERT INTO external_intents_new SELECT * FROM external_intents;
                 DROP TABLE external_intents;
                 ALTER TABLE external_intents_new RENAME TO external_intents;
                 CREATE INDEX IF NOT EXISTS external_intents_run ON external_intents(run_id, step_key, attempt);
                 CREATE INDEX IF NOT EXISTS external_intents_dispatched ON external_intents(status) WHERE status='dispatched';",
            )?;
        }
        // 7 -> 8: the single pre-0.6 operator MCP key becomes a labelled row, so clients wired
        // against it keep working and can be revoked individually afterwards.
        let legacy_key: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key='operator_mcp_token_hash'", [], |r| r.get(0))
            .optional()?;
        if let Some(hash) = legacy_key.filter(|h| !h.is_empty()) {
            let keys: i64 = tx.query_row("SELECT COUNT(*) FROM mcp_keys", [], |r| r.get(0))?;
            if keys == 0 {
                tx.execute(
                    "INSERT INTO mcp_keys(id,label,key_hash,created_at) VALUES('k-legacy','default',?1,?2)",
                    params![hash, now_ms()],
                )?;
            }
        }
        // Onboarding is data, not DDL: an install that already has agents keeps them and never
        // sees the wizard. The guard is written once so a fresh desk whose assistant exists
        // (but whose operator has not finished setup) stays pending across restarts.
        let onboarded: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key='onboarding_migrated'", [], |r| r.get(0))
            .optional()?;
        if onboarded.is_none() {
            let agents: i64 = tx.query_row("SELECT COUNT(*) FROM agents", [], |r| r.get(0))?;
            if agents > 0 {
                let stored: Option<String> = tx
                    .query_row("SELECT value FROM meta WHERE key='settings'", [], |r| r.get(0))
                    .optional()?;
                let mut value: Value = match stored {
                    Some(raw) => serde_json::from_str(&raw)?,
                    None => serde_json::to_value(Settings::default())?,
                };
                value["onboarding_state"] = json!(ONBOARDING_APPLIED);
                value["agent_seeding"] = json!(AGENT_SEEDING_STARTERS);
                value["onboarding_version"] = json!(1);
                tx.execute(
                    "INSERT INTO meta(key,value) VALUES('settings',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![value.to_string()],
                )?;
            }
            tx.execute(
                "INSERT INTO meta(key,value) VALUES('onboarding_migrated','1') ON CONFLICT(key) DO UPDATE SET value='1'",
                [],
            )?;
        }
        Self::backfill_usage_events_in(conn)?;
        Self::backfill_legacy_projects_in(&tx)?;
        // Legacy acceptances are snapshotted here, once, so reads never write.
        Self::snapshot_legacy_acceptances_in(&tx)?;
        conn.pragma_update(None, "user_version", 9)?;
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn db(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Run `f` inside one transaction.
    pub(crate) fn tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut guard = self.db();
        let tx = if Self::is_mcp_assistant_message() {
            // Hold the write reservation from the gate check through enqueue and grant use.
            guard.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?
        } else {
            guard.transaction()?
        };
        Self::check_mutation_authority_in(&tx)?;
        let before=if Self::approved_watch_mutation() {
            Some(Self::authorized_work_snapshot_in(&tx)?)
        } else { None };
        let out = f(&tx)?;
        if let Some(before)=before { Self::stamp_authorized_work_in(&tx,&before)?; }
        Self::consume_mutation_decision_in(&tx)?;
        tx.commit()?;
        Self::refresh_mutation_authority_in(&guard)?;
        Ok(out)
    }

    pub fn notify(&self) {
        self.wake.notify_one();
    }

    // ---- meta & settings -------------------------------------------------

    pub fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .db()
            .query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
            .optional()?)
    }
    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        Self::set_meta_in(&self.db(),key,value)
    }
    fn set_meta_in(c: &Connection, key: &str, value: &str) -> Result<()> {
        c.execute_batch("SAVEPOINT authorized_meta")?;
        let result = (|| {
        Self::check_mutation_authority_in(c)?;
        c.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Self::consume_mutation_decision_in(c)?;
        Ok::<_,Error>(())
        })();
        if let Err(error)=result {
            c.execute_batch("ROLLBACK TO authorized_meta; RELEASE authorized_meta")?;
            return Err(error);
        }
        c.execute_batch("RELEASE authorized_meta")?;
        Self::refresh_mutation_authority_in(c)?;
        Ok(())
    }
    pub fn delete_meta(&self, key: &str) -> Result<()> {
        self.db().execute("DELETE FROM meta WHERE key=?1", [key])?;
        Ok(())
    }
    pub fn delete_meta_prefix(&self, prefix: &str) -> Result<usize> {
        Ok(self
            .db()
            .execute("DELETE FROM meta WHERE substr(key,1,length(?1))=?1", [prefix])?)
    }
    pub fn settings(&self) -> Result<Settings> {
        Self::settings_in(&self.db())
    }

    pub(crate) fn admit_text_cli<T>(&self, selection: &Value,
        launch: impl FnOnce(&crate::runner::harness::GenericCliHarness, u32) -> Result<T>) -> Result<T> {
        // Hold the Settings lock through process release: editing/revoking the preset cannot
        // interleave between the operator's selection check and this one-shot launch.
        let c = self.db();
        let settings = Self::settings_in(&c)?;
        let adapter = settings.generic_harness.ok_or_else(||bad("No standalone text CLI configured"))?;
        if &serde_json::to_value(&adapter)? != selection || !settings.extra_deny.is_empty() {
            return Err(bad("The selected preset changed or additional deny rules cannot be enforced"));
        }
        launch(&adapter, settings.max_agents)
    }

    pub(crate) fn settings_in(c: &Connection) -> Result<Settings> {
        let mut settings: Settings = match c.query_row("SELECT value FROM meta WHERE key='settings'", [], |r| r.get::<_, String>(0)).optional()? {
            Some(s) => {
                let mut saved: Value = serde_json::from_str(&s)?;
                // Retired prerelease adapters cannot be translated into authority for a new provider.
                for (field,protocol) in [("generic_harness","wasi-stdio-v1"),("server_harness","opencode-info-v1")] {
                    if saved[field]["protocol"]==protocol { saved[field]=Value::Null; }
                }
                serde_json::from_value(saved)?
            }
            None => Settings::default(),
        };
        if let Ok(mut st) = c.prepare("SELECT id, tiers FROM runtimes") {
            if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                for (id, raw) in rows.flatten() {
                    if let Ok(t) = serde_json::from_str::<ModelTiers>(&raw) {
                        if t.has_any() {
                            settings.runtime_tiers.insert(id, t);
                        }
                    }
                }
            }
        }
        if settings.tier_names.is_empty() {
            settings.tier_names = default_tier_names();
        }
        Ok(settings)
    }
    /// Merge a partial settings object.
    pub fn update_settings(&self, patch: &Value) -> Result<Settings> {
        let mut db = self.db();
        let c = db.transaction()?;
        let stored = Self::settings_in(&c)?;
        let current = serde_json::to_value(&stored)?;
        let mut merged = current.as_object().cloned().unwrap_or_default();
        if let Some(p) = patch.as_object() {
            for (k, v) in p {
                if merged.contains_key(k) {
                    merged.insert(k.clone(), v.clone());
                }
            }
        }
        let mut s: Settings = serde_json::from_value(Value::Object(merged))
            .map_err(|_| bad("Invalid settings fields or types"))?;
        if patch.get("operator").is_some() {
            s.operator = personal_name(&s.operator, true)?;
        }
        if patch.get("product_name").is_some() {
            s.product_name = personal_name(&s.product_name, false)?;
        }
        if patch.get("home_name").is_some() {
            s.home_name = personal_name(&s.home_name, false)?;
        }
        if patch.get("assistant_name").is_some() {
            s.assistant_name = personal_name(&s.assistant_name, false)?;
        }
        if !ACCENTS.contains(&s.accent.as_str()) {
            return Err(bad("Pick one of the offered accent colors"));
        }
        if !personal_names_match(&stored.assistant_name, &s.assistant_name) {
            if let Some(agent) = Self::assistant_name_agent_in(&c, &s.assistant_name)? {
                return Err(bad(format!("The assistant can't share a name with agent {agent}")));
            }
        }
        if let Some(server) = &s.server_harness { server.validate()?; }
        if patch.get("generic_harness").is_some() {
            if let Some(cli) = &s.generic_harness { cli.validate()?; }
        }
        if s.max_agents == 0 || s.max_agents > 16 {
            return Err(bad("max_agents must be between 1 and 16"));
        }
        if patch.get("default_tool").is_some() {
            Self::runtime_in(&c, &s.default_tool).map_err(|e| {
                if e.code == "NOT_FOUND" {
                    bad(format!("Default CLI \"{}\" is not an existing runtime. Pick one in Settings → Runtimes.", s.default_tool))
                } else {
                    e
                }
            })?;
        }
        check_permissions(&s.default_permissions)?;
        if patch.get("tier_names").is_some() {
            let mut seen = std::collections::HashSet::new();
            let mut clean = Vec::new();
            for name in &s.tier_names {
                let slug = name.trim().to_ascii_lowercase();
                if !valid_tier_slug(&slug) {
                    return Err(bad(format!("Invalid tier name \"{name}\": use lowercase letters, digits, hyphens, or underscores starting with a letter.")));
                }
                if seen.insert(slug.clone()) {
                    clean.push(slug);
                }
            }
            if clean.is_empty() {
                return Err(bad("Keep at least one model tier"));
            }
            if clean.len() > 20 {
                return Err(bad("At most 20 model tiers are supported"));
            }
            s.tier_names = clean;
        }
        if patch.get("default_model").is_some() {
            parse_model_spec_with(s.default_model.as_deref(), &s.tier_names)?;
        }
        if let Some(tiers) = &s.model_tiers {
            tiers.validate()?;
        }
        for (model, rate) in &s.model_rates {
            if model.trim().is_empty()
                || rate.input_micro_usd_per_million < 0
                || rate.output_micro_usd_per_million < 0
            {
                return Err(bad("Model rates need a model name and non-negative micro-USD per million tokens"));
            }
        }
        // `runtime_tiers` is rebuilt from the runtimes table in `settings_in`; every key is a
        // runtime instance id (not a driver id), so only the tier values need validation here.
        for tiers in s.runtime_tiers.values() {
            tiers.validate()?;
        }
        if patch.get("default_agent").is_some() {
            let a = Self::agent_in(&c,&s.default_agent)?;
            if a.archived || a.builtin.is_some() {
                return Err(bad(format!("{} can't be the default agent", a.name)));
            }
        }
        Self::set_meta_in(&c,"settings", &serde_json::to_string(&s)?)?;
        if s.product_name != stored.product_name || s.assistant_name != stored.assistant_name {
            Self::refresh_assistant_workspace_in(&c,&stored.names(),&s.names())?;
        }
        c.commit()?;
        self.notify();
        Ok(s)
    }

    pub(crate) fn assistant_name_agent_in(c: &Connection, assistant_name: &str) -> Result<Option<String>> {
        let mut st = c.prepare("SELECT name FROM agents WHERE builtin IS NULL ORDER BY rowid")?;
        let names = st.query_map([], |r| r.get::<_, String>(0))?;
        for name in names {
            let name = name?;
            if personal_names_match(&name, assistant_name) {
                return Ok(Some(name));
            }
        }
        Ok(None)
    }

    // ---- workspaces ------------------------------------------------------

    /// Canonical absolute folder for a workspace path.
    pub fn canonical_folder(path: &str) -> Result<String> {
        canonicalize_existing_dir(path)
    }

    pub(crate) fn workspace_allowed_dirs_in(c: &Connection, workspace_id: i64) -> Result<Vec<String>> {
        let raw: String = c.query_row("SELECT COALESCE(allowed_dirs,'[]') FROM workspaces WHERE id=?1", [workspace_id], |r| r.get(0))?;
        Ok(serde_json::from_str(&raw)?)
    }

    pub(crate) fn set_workspace_allowed_dirs_in(c: &Connection, workspace_id: i64, dirs: &[String], actor: &str) -> Result<()> {
        let encoded = serde_json::to_string(dirs)?;
        if c.execute("UPDATE workspaces SET allowed_dirs=?2 WHERE id=?1", params![workspace_id, encoded])? == 0 {
            return Err(not_found("No workspace"));
        }
        c.execute("DELETE FROM meta WHERE key GLOB 'project-grant:*'
            AND json_extract(value,'$.workspace_id')=?1
            AND json_extract(value,'$.target') NOT IN (SELECT value FROM json_each(?2))",
            params![workspace_id, encoded])?;
        Self::audit_in(c, actor, "workspace.allowed_dirs", &workspace_id.to_string(), &encoded)
    }

    #[allow(dead_code)] // M4 operator API consumer follows this store task.
    pub fn set_workspace_allowed_dirs(&self, workspace_id: i64, dirs: &[String], actor: &str) -> Result<Vec<String>> {
        let dirs = canonical_dirs(dirs)?;
        self.tx(|c| Self::set_workspace_allowed_dirs_in(c, workspace_id, &dirs, actor))?;
        self.notify();
        Ok(dirs)
    }

    pub(crate) fn workspace_id_in(conn: &Connection, path: &str) -> Result<i64> {
        let folder = Self::canonical_folder(path)?;
        if let Some(id) = conn
            .query_row("SELECT id FROM workspaces WHERE path=?1", [&folder], |r| r.get(0))
            .optional()?
        {
            return Ok(id);
        }
        let name = Path::new(&folder)
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| folder.clone());
        conn.execute(
            "INSERT INTO workspaces(path,name,created_at) VALUES(?1,?2,?3)",
            params![folder, name, now_ms()],
        )?;
        let id = conn.last_insert_rowid();
        Self::project_legacy_workspace_in(conn, id, &name)?;
        Ok(id)
    }

    pub fn workspace_id(&self, path: &str) -> Result<i64> {
        let db = self.db();
        Self::workspace_id_in(&db, path)
    }

    /// Every workspace the UI may need to resolve by id or path (sessions, missions, grants),
    /// managed ones included and flagged `managed`; a managed row is named after its project.
    /// Pickers must filter on `managed`.
    pub fn workspaces(&self) -> Result<Vec<Value>> {
        let db = self.db();
        // The assistant's own folder is private to it, not a project.
        let mut st = db.prepare(
            "SELECT id,path,
                    CASE WHEN managed=1 THEN COALESCE((SELECT p.name FROM project_links l JOIN project_identities p ON p.id=l.project_id
                        WHERE l.workspace_id=workspaces.id AND l.kind='workspace' ORDER BY l.created_at,l.id LIMIT 1),name) ELSE name END,
                    about,COALESCE(allowed_dirs,'[]'),COALESCE(remote_dirs,'{}'),managed FROM workspaces
             WHERE id NOT IN (SELECT workspace_id FROM agents WHERE builtin='assistant' AND workspace_id IS NOT NULL)
             ORDER BY created_at DESC",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok(json!({"id": r.get::<_, i64>(0)?, "path": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?,
                    "about": r.get::<_, Option<String>>(3)?,
                    "allowed_dirs": serde_json::from_str::<Vec<String>>(&r.get::<_, String>(4)?)
                        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(e)))?,
                    "remote_dirs": serde_json::from_str::<std::collections::BTreeMap<String, String>>(&r.get::<_, String>(5)?)
                        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e)))?,
                    "managed": r.get::<_, i64>(6)? != 0}))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Projects (workspaces) with how much is going on in each, as the legacy folder picker lists
    /// them: Krino-managed private workspaces are implementation folders and are left out.
    pub fn projects(&self) -> Result<Vec<Value>> {
        self.projects_in_scope(false)
    }

    /// Every workspace row with its activity, managed private workspaces included. For lookups
    /// of a workspace already in hand (by id or path), never for a picker.
    pub fn projects_including_managed(&self) -> Result<Vec<Value>> {
        self.projects_in_scope(true)
    }

    fn projects_in_scope(&self, include_managed: bool) -> Result<Vec<Value>> {
        let db = self.db();
        let mut st = db.prepare(
            "WITH reviewed_runs AS (
                SELECT id,workspace_id,status FROM workflow_runs
                WHERE substr(request_id,1,length(?1))=?1
                    AND json_type(inputs,'$.lead')='text' AND json_type(inputs,'$.reviewer')='text'
             )
             SELECT w.id,w.path,
               CASE WHEN w.managed=1 THEN COALESCE((SELECT p.name FROM project_links l JOIN project_identities p ON p.id=l.project_id
                 WHERE l.workspace_id=w.id AND l.kind='workspace' ORDER BY l.created_at,l.id LIMIT 1),w.name) ELSE w.name END,w.about,
               (SELECT COUNT(*) FROM tasks t WHERE t.workspace_id=w.id AND t.status IN ('open','active','blocked')
                AND NOT EXISTS (SELECT 1 FROM workflow_step_runs s JOIN reviewed_runs r ON r.id=s.run_id WHERE s.id=t.workflow_step_run_id))
               + (SELECT COUNT(*) FROM reviewed_runs r WHERE r.workspace_id=w.id AND r.status NOT IN ('completed','cancelled')),
               (SELECT COUNT(*) FROM sessions s WHERE s.workspace_id=w.id AND s.state='running'),
               COALESCE(w.allowed_dirs,'[]'), COALESCE(w.remote_dirs,'{}'), w.managed
             FROM workspaces w
             WHERE (?2 OR w.managed=0)
               AND w.id NOT IN (SELECT workspace_id FROM agents WHERE builtin='assistant' AND workspace_id IS NOT NULL)
             ORDER BY w.created_at DESC",
        )?;
        let rows = st
            .query_map(params![workflow_runs::REVIEW_REQUEST, include_managed], |r| {
                Ok(json!({"id": r.get::<_, i64>(0)?, "path": r.get::<_, String>(1)?, "name": r.get::<_, String>(2)?,
                    "about": r.get::<_, Option<String>>(3)?, "missions_open": r.get::<_, i64>(4)?, "working": r.get::<_, i64>(5)?,
                    "managed": r.get::<_, i64>(8)? != 0,
                    "allowed_dirs": serde_json::from_str::<Vec<String>>(&r.get::<_, String>(6)?)
                        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e)))?,
                    "remote_dirs": serde_json::from_str::<std::collections::BTreeMap<String, String>>(&r.get::<_, String>(7)?)
                        .map_err(|e| rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e)))?}))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn workspace_remote_dir(&self, workspace_id: i64, runtime: &str) -> Result<Option<String>> {
        Self::workspace_remote_dir_in(&self.db(), workspace_id, runtime)
    }

    pub(crate) fn workspace_remote_dir_in(c: &Connection, workspace_id: i64, runtime: &str) -> Result<Option<String>> {
        let raw: String = c
            .query_row("SELECT COALESCE(remote_dirs,'{}') FROM workspaces WHERE id=?1", [workspace_id], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| "{}".into());
        let map: std::collections::BTreeMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
        Ok(map.get(runtime).map(|s| s.trim().to_owned()).filter(|s| !s.is_empty()))
    }

    /// Create a project for a folder, or rename or describe it, with optional per-runtime remote workdirs.
    pub fn upsert_project_with_remote(
        &self,
        path: &str,
        name: Option<&str>,
        about: Option<&str>,
        allowed_dirs: Option<&Value>,
        remote_dirs: Option<&Value>,
    ) -> Result<Value> {
        let folder = Self::canonical_folder(path)?;
        let dirs = allowed_dirs.map(|value| {
            let dirs: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| bad("allowed_dirs must be a list of directory paths"))?;
            canonical_dirs(&dirs)
        }).transpose()?;
        let remotes = remote_dirs.map(|value| -> Result<std::collections::BTreeMap<String, String>> {
            let map: std::collections::BTreeMap<String, String> = serde_json::from_value(value.clone())
                .map_err(|_| bad("remote_dirs must be an object mapping runtime names to remote directory paths"))?;
            let mut clean = std::collections::BTreeMap::new();
            for (k, v) in map {
                check_tool(&k)?;
                let v = v.trim();
                if v.contains('\0') || v.len() > 1024 {
                    return Err(bad("Invalid remote directory path"));
                }
                if !v.is_empty() {
                    clean.insert(k, v.to_owned());
                }
            }
            Ok(clean)
        }).transpose()?;
        self.tx(|c| {
            let id = Self::workspace_id_in(c, &folder)?;
            if let Some(dirs) = &dirs {
                Self::set_workspace_allowed_dirs_in(c,id,dirs,"operator")?;
            }
            if let Some(remotes) = &remotes {
                c.execute("UPDATE workspaces SET remote_dirs=?2 WHERE id=?1", params![id, serde_json::to_string(remotes)?])?;
            }
            if let Some(n) = name.map(str::trim).filter(|n| !n.is_empty()) {
                c.execute("UPDATE workspaces SET name=?2 WHERE id=?1", params![id, clip(n, 120)])?;
            }
            if let Some(a) = about {
                c.execute("UPDATE workspaces SET about=?2 WHERE id=?1", params![id, clip(a.trim(), 2000)])?;
            }
            Self::audit_in(c, "operator", "project.update", &folder, name.unwrap_or(""))?;
            Ok(())
        })?;
        self.notify();
        self.projects_including_managed()?
            .into_iter()
            .find(|p| p["path"].as_str() == Some(folder.as_str()))
            .ok_or_else(|| not_found(format!("No project for {folder}")))
    }

    // ---- events & audit --------------------------------------------------

    /// Store one AG-UI event for a session and broadcast it.
    pub fn add_event(&self, session: Option<&str>, run: Option<i64>, mut event: Value) -> Result<Value> {
        let at = now_ms();
        let kind = event
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("CUSTOM")
            .to_owned();
        let id = {
            let db = self.db();
            db.execute(
                "INSERT INTO events(at,session_id,run_id,type,data) VALUES(?1,?2,?3,?4,?5)",
                params![at, session, run, kind, event.to_string()],
            )?;
            let id = db.last_insert_rowid();
            // #23: a run's reported usage becomes an idempotent usage
            // event for its mission (see usage.rs).
            if let Some(run) = run {
                Self::record_run_usage_in(&db, run, &event, at)?;
            }
            if id % 200 == 0 {
                if let Some(s) = session {
                    db.execute(
                        "DELETE FROM events WHERE session_id=?1 AND id <= (SELECT id FROM events WHERE session_id=?1 ORDER BY id DESC LIMIT 1 OFFSET ?2)
                         AND id NOT IN (SELECT source_message_id FROM tasks WHERE source_session_id=?1 AND source_message_id IS NOT NULL)",
                        params![s, EVENTS_PER_SESSION],
                    )?;
                }
            }
            id
        };
        if let Some(o) = event.as_object_mut() {
            o.insert("id".into(), json!(id));
            o.insert("at".into(), json!(rfc3339(at)));
            o.insert("timestamp".into(), json!(at));
            o.insert("session_id".into(), json!(session));
            o.insert("run_id".into(), json!(run));
        }
        let _ = self.events.send(event.clone());
        Ok(event)
    }

    pub fn session_events(&self, session: &str, after: i64, limit: i64) -> Result<Vec<Value>> {
        let db = self.db();
        // From the start: the newest `limit`. After a cursor (catching up): the next `limit`, so a
        // reader that pages until it gets a short page misses nothing. Oldest first either way.
        let sql = if after > 0 {
            "SELECT id,at,run_id,data FROM events WHERE session_id=?1 AND id>?2 ORDER BY id LIMIT ?3"
        } else {
            "SELECT id,at,run_id,data FROM (SELECT * FROM events WHERE session_id=?1 AND id>?2 ORDER BY id DESC LIMIT ?3) ORDER BY id"
        };
        let mut st = db.prepare(sql)?;
        let rows = st
            .query_map(params![session, after, limit], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .map(|(id, at, run, data)| {
                let mut v: Value = serde_json::from_str(&data).unwrap_or(json!({}));
                if let Some(o) = v.as_object_mut() {
                    o.insert("id".into(), json!(id));
                    o.insert("at".into(), json!(rfc3339(at)));
                    o.insert("timestamp".into(), json!(at));
                    o.insert("session_id".into(), json!(session));
                    o.insert("run_id".into(), json!(run));
                }
                v
            })
            .collect())
    }

    /// Append a coordination action to the hash-chained audit log.
    pub(crate) fn audit_in(conn: &Connection, actor: &str, action: &str, subject: &str, detail: &str) -> Result<()> {
        let prev: String = conn
            .query_row("SELECT hash FROM audit ORDER BY id DESC LIMIT 1", [], |r| r.get(0))
            .optional()?
            .unwrap_or_else(|| "0".repeat(64));
        let at = now_ms();
        let detail = clip(detail, 2000);
        let hash = chain_hash(&prev, at, [actor, action, subject, &detail]);
        conn.execute(
            "INSERT INTO audit(at,actor,action,subject,detail,prev_hash,hash) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![at, actor, action, subject, detail, prev, hash],
        )?;
        Ok(())
    }

    pub fn audit(&self, actor: &str, action: &str, subject: &str, detail: &str) -> Result<()> {
        let db = self.db();
        Self::audit_in(&db, actor, action, subject, detail)
    }

    /// Recompute the audit chain; `Ok(n)` entries verified or `Err(id)` of the first broken entry.
    #[cfg(test)]
    pub fn verify_audit(&self) -> Result<std::result::Result<i64, i64>> {
        Self::verify_audit_in(&self.db())
    }

    pub(crate) fn verify_audit_in(db: &Connection) -> Result<std::result::Result<i64, i64>> {
        let mut st = db.prepare(
            "SELECT id,at,actor,action,subject,detail,prev_hash,hash FROM audit ORDER BY id",
        )?;
        let mut rows = st.query([])?;
        let mut prev = "0".repeat(64);
        let mut n = 0;
        while let Some(r) = rows.next()? {
            let id: i64 = r.get(0)?;
            let at: i64 = r.get(1)?;
            let parts: [String; 4] = [r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?];
            let prev_hash: String = r.get(6)?;
            let hash: String = r.get(7)?;
            let calc = chain_hash(&prev, at, [&parts[0], &parts[1], &parts[2], &parts[3]]);
            if prev_hash != prev || calc != hash {
                return Ok(Err(id));
            }
            prev = hash;
            n += 1;
        }
        Ok(Ok(n))
    }

    // ---- operator messages -----------------------------------------------

    #[cfg(test)]
    pub fn queue_operator_message(&self, session: &str, text: &str, resume: bool, prompt: impl Fn(&[String]) -> String) -> Result<()> {
        self.tx(|c| Self::queue_operator_message_in(c, session, text, resume, prompt))?;
        self.notify();
        Ok(())
    }

    pub(crate) fn queue_operator_message_in(c: &Connection, session: &str, text: &str, resume: bool, prompt: impl Fn(&[String]) -> String) -> Result<()> {
        Self::check_operator_continuation_in(c, session)?;
        if Self::operator_queue_len_in(c, session)? >= 20 {
            return Err(conflict("QUEUE_FULL", "This conversation already has 20 queued messages"));
        }
        if !text.trim().is_empty() {
            Self::acknowledge_assistant_watch_in(c, session)?;
        }
        let holds = Self::capture_holds_in(c, session)?;
        let source = Self::insert_operator_input_in(c, session, text, Some(Default::default()))?;
        // Only free-form operator messages get queue controls; answer/approval
        // deliveries use the same inbox and can also acquire accepted holds.
        c.execute("UPDATE operator_messages SET queue_id=?2,message_ack=?3 WHERE id=?1",
            params![source,new_uuid(),serde_json::to_string(&holds)?])?;
        if holds.has_revisions() {
            Self::accept_operator_holds_in(c, session, &sessions::HoldSnapshot::from_message(source))?;
        }
        if resume {
            Self::inbox_to_pending_in(c, session, &prompt)?;
            c.execute("UPDATE sessions SET state='idle',waiting=NULL,
                activity=CASE WHEN state='stopped' AND COALESCE(activity,'') IN ('','Stopped by the operator')
                    THEN 'Queued operator message' ELSE activity END WHERE id=?1", [session])?;
        }
        Ok(())
    }

    pub(crate) fn message_receipt(&self, key: &str, intent: &Value) -> Result<Option<(String, String)>> {
        let authority = Self::message_authority();
        let mut c = self.db();
        if Self::is_mcp_assistant_message() {
            // Keep the receipt and read-only gate verification on the same snapshot.
            let tx = c.transaction()?;
            let receipt = Self::message_receipt_in(&tx, key, intent, &authority)?;
            if receipt.is_some() { Self::check_mcp_assistant_message_replay_in(&tx)?; }
            Ok(receipt)
        } else {
            Self::message_receipt_in(&c, key, intent, &authority)
        }
    }

    fn message_receipt_in(c: &Connection, key: &str, intent: &Value, authority: &Value) -> Result<Option<(String, String)>> {
        let saved = c.query_row(
            "SELECT intent,authority,session_id,delivery FROM message_receipts WHERE request_id=?1", [key],
            |r| Ok((r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get(2)?, r.get(3)?))).optional()?;
        let Some((saved, saved_authority, session, delivery)) = saved else { return Ok(None) };
        if serde_json::from_str::<Value>(&saved)? != *intent || serde_json::from_str::<Value>(&saved_authority)? != *authority {
            return Err(conflict("MESSAGE_ID_CONFLICT", "This request ID belongs to another message"));
        }
        Ok(Some((session, delivery)))
    }

    pub(crate) fn record_message_receipt_in(c: &Connection, key: &str, intent: &Value, session: &str, delivery: &str) -> Result<()> {
        c.execute("INSERT INTO message_receipts(request_id,intent,session_id,delivery,assignment,authority) VALUES(?1,?2,?3,?4,?5,?6)",
            params![key,intent.to_string(),session,delivery,serde_json::to_string(&Self::input_context_in(c,session)?)?,Self::message_authority().to_string()])?;
        Ok(())
    }

    fn insert_operator_input_in(c: &Connection, session: &str, text: &str, holds: Option<sessions::HoldSnapshot>) -> Result<i64> {
        let order = Self::next_operator_order_in(c, session)?;
        c.execute(
            "INSERT INTO operator_messages(session_id,text,created_at,accepted_holds,operator_order,context) VALUES(?1,?2,?3,?4,?5,?6)",
            params![session, text, now_ms(), holds.map(|h| serde_json::to_string(&h)).transpose()?, order,
                serde_json::to_string(&Self::input_context_in(c, session)?)?],
        )?;
        let source = c.last_insert_rowid();
        Self::stamp_deferred_input_in(c,"operator",source,&format!("session:{session}"))?;
        Ok(source)
    }

    fn take_operator_parts_in(c: &Connection, session: &str, via: &str) -> Result<Vec<OperatorInput>> {
        Self::take_operator_parts_for_context_in(c, session, via, &Self::input_context_in(c, session)?,None)
    }

    fn take_operator_parts_for_context_in(c: &Connection, session: &str, via: &str, context: &InputContext, run: Option<i64>) -> Result<Vec<OperatorInput>> {
        // A task ID can stay the same across assignments. A bound native turn
        // receives its recorded epoch, not the task's current epoch at poll time.
        let receipt = run.map(|r| Self::receipt_mission_context_in(c, r)).transpose()?.flatten();
        let context = receipt.as_ref().unwrap_or(context);
        let mut st = c.prepare(
            "SELECT id,text,accepted_holds,operator_order,context FROM operator_messages
             WHERE session_id=?1 AND delivered_at IS NULL AND (context IS NULL OR context=?2) ORDER BY queue_priority DESC,id",
        )?;
        let rows = st
            .query_map(params![session, serde_json::to_string(context)?],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<String>>(4)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut allowed=vec![];
        for row in rows {
            let deliver=if via=="tool" {
                Self::deferred_input_deliverable_in(c,"operator",row.0,run)?
            } else {Self::materialize_deferred_input_in(c,"operator",row.0,session)?};
            if deliver {allowed.push(row);}
        }
        let rows=allowed;
        let now = now_ms();
        for (id, _, _, _, _) in &rows {
            c.execute(
                "UPDATE operator_messages SET delivered_at=?1, delivered_via=?2 WHERE id=?3",
                params![now, via, id],
            )?;
            if let Some(run)=run.filter(|_|via=="tool") {
                Self::record_deferred_delivery_in(c,session,"operator",*id,run)?;
            }
        }
        rows.into_iter().map(|(source, text, holds, order, context)| Ok(OperatorInput { source, text, order,
            context:context.map(|s| serde_json::from_str(&s)).transpose()?,
            holds:holds.map(|h| serde_json::from_str(&h)).transpose()? })).collect()
    }

    /// Move a session's undelivered operator messages into its queued prompt, in one transaction
    /// (a crash can't leave them marked delivered but never queued). `false`: there were none.
    pub fn inbox_to_pending(&self, session: &str, prompt: impl Fn(&[String]) -> String) -> Result<bool> {
        let moved = self.tx(|c| Self::inbox_to_pending_in(c, session, &prompt))?;
        if moved {
            self.notify();
        }
        Ok(moved)
    }

    fn inbox_to_pending_in(c: &Connection, session: &str, prompt: &impl Fn(&[String]) -> String) -> Result<bool> {
        let msgs = Self::take_operator_parts_in(c, session, "resume")?;
        if msgs.is_empty() {
            return Ok(false);
        }
        let accepted = msgs.iter().any(|input| input.holds.is_some());
        for input in msgs {
            Self::append_operator_input_in(c, session, &prompt(std::slice::from_ref(&input.text)), input)?;
        }
        Self::prioritize_operator_pending_in(c, session)?;
        if accepted {
            Self::reconcile_holds_in(c, session)?;
        }
        Ok(true)
    }

    #[cfg(test)]
    pub fn has_operator_messages(&self, session: &str) -> Result<bool> {
        Ok(self.db().query_row(
            "SELECT EXISTS(SELECT 1 FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL)",
            [session],
            |r| r.get(0),
        )?)
    }

    /// Launched sessions between runs (not stopped) with operator messages still undelivered.
    pub fn sessions_with_inbox(&self) -> Result<Vec<String>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT DISTINCT m.session_id FROM operator_messages m JOIN sessions s ON s.id=m.session_id
             WHERE m.delivered_at IS NULL AND s.origin='launched' AND s.state IN ('idle','needs_you')",
        )?;
        let rows = st
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    /// Record a wired session's secret, only while the wiring exists (`krino wire --remove` may
    /// have run since the caller was authenticated).
    pub fn register_wired(&self, session: &str, secret_hash: &str) -> Result<()> {
        let n = self.db().execute(
            "INSERT OR REPLACE INTO meta(key,value) SELECT ?1, ?2 WHERE EXISTS(SELECT 1 FROM meta WHERE key='wire_token')",
            params![format!("wired:{session}"), secret_hash],
        )?;
        if n == 0 {
            return Err(Error::new(401, "UNWIRED", "Krino was unwired; run `krino wire` again"));
        }
        Ok(())
    }
}

fn chain_hash(prev: &str, at: i64, parts: [&str; 4]) -> String {
    let mut h = Sha256::new();
    h.update(prev.as_bytes());
    h.update(at.to_string().as_bytes());
    for part in parts {
        h.update([0u8]);
        h.update(part.as_bytes());
    }
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
pub(crate) fn test_store() -> (Db, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("state")).unwrap();
    (store, dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_tier_is_rejected_on_save() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let workspace = dir.path().display().to_string();
        let task = |model| NewTask {
            title:"Review".into(), priority:"p2".into(), workspace:workspace.clone(),
            model, created_by:"operator".into(), ..Default::default()
        };
        let existing = s.create_tasks(vec![task(None)]).unwrap().remove(0);
        let invalid = json!({"model":"tier:fasst"});
        let workflow = json!({"name":"Review","definition":{"steps":[{"key":"review","kind":"mission",
            "agent":"coder","title":"Review","brief":"Inspect","done_when":"Reported","model":"tier:fasst"}]}});
        let routine = json!({"name":"Review","workspace":workspace,"agent":"coder",
            "mission":{"title":"Review","brief":"Inspect","done_when":"Reported","model":"tier:fasst"},
            "repeat":{"kind":"interval","every_minutes":5}});
        for (path, err) in [
            ("mission create", s.create_tasks(vec![task(Some("tier:fasst".into()))]).err()),
            ("mission edit", s.edit_task(existing.id,&invalid,"operator").err()),
            ("agent", s.update_agent("coder",&invalid,"operator").err()),
            ("workflow", s.create_workflow(&workflow,1).err()),
            ("routine", s.create_routine(&routine,1,&crate::clock::local::OsLocalZone).err()),
        ] {
            let err = err.unwrap_or_else(|| panic!("{path} accepted an unknown tier"));
            assert_eq!((err.status, err.message.as_str()),
                (400, "Unknown model tier \"fasst\". Use fast, workhorse or frontier."), "{path}");
        }
    }

    #[test]
    fn routine_tier_is_snapshot_on_materialization() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let zone = crate::clock::local::OsLocalZone;
        let routine = s.create_routine(&json!({"name":"Review","agent":"coder","workspace":dir.path(),
            "mission":{"title":"Review","brief":"Inspect","done_when":"Reported"},
            "repeat":{"kind":"interval","every_minutes":5}}),1,&zone).unwrap();
        let patch = |model| json!({"mission":{"model":model}});
        let rejected = s.patch_routine(&routine.id,1,&patch("tier:fasst"),2,&zone).unwrap_err();
        assert_eq!(rejected.message,"Unknown model tier \"fasst\". Use fast, workhorse or frontier.");
        let edited = s.patch_routine(&routine.id,1,&patch("tier:fast"),2,&zone).unwrap();
        let run = s.run_routine_now(&routine.id,edited.revision,"review",3).unwrap();
        assert_eq!(s.task(run.task_id).unwrap().model.as_deref(),Some("tier:fast"));
    }

    #[test]
    fn blank_spec_uses_agent_but_unmapped_agent_tier_preempts_default() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let agent = s.update_agent("coder",&json!({"model":"tier:fast"}),"operator").unwrap();
        let settings = Settings { default_model:Some("house".into()), ..Settings::default() };
        let err = resolve_model(Some("  "), Some(&agent), &settings).unwrap_err();
        assert_eq!((err.status, err.code.as_str(), err.message.as_str()),(409,"TIER_NOT_SET_UP",
            "Fast isn't set up. Set it in Settings → Models, or pick another model."));
        assert_eq!(resolve_model(Some(" literal "),Some(&agent),&settings).unwrap().as_deref(),Some("literal"));
        assert_eq!(resolve_model(None,None,&Settings::default()).unwrap(),None);
    }

    #[test]
    fn blank_operator_displays_as_the_operator() {
        let settings = Settings {
            operator: " \t".into(),
            ..Settings::default()
        };
        assert_eq!(settings.operator_display(), "the operator");
    }

    #[test]
    fn personal_names_use_unicode_caseless_keys() {
        assert!(personal_names_match("Straße", "STRASSE"));
        assert!(personal_names_match("  Straße  ", "strasse"));
        assert!(personal_names_match("Long s: \u{017f}", "Long s: S"));
        assert!(personal_names_match("ﬀ", "FF"));
        assert!(personal_names_match("ＦＦ", "ff"));
        assert!(personal_names_match("Ÿ", "ÿ"));
        assert!(personal_names_match("Å", "å"));
        assert!(personal_names_match("İ", "i\u{0307}"));
        assert!(personal_names_match("Čora", "C\u{030c}ora"));
        assert!(personal_names_match("¨Ada", "Ada"));
        assert!(personal_names_match("Φ", "ϕ"));
        assert!(personal_names_match("ᲀ", "В"));
        assert!(personal_names_match("ᲆ", "ъ"));
        assert!(personal_names_match("ᲇ", "ѣ"));
        assert!(personal_names_match("ᲈ", "ꙋ"));
        assert!(!personal_names_match("ᲆ", "ь"));
        assert!(!personal_names_match("ᲇ", "ч"));
        assert!(!personal_names_match("ᲈ", "з"));
        assert!(personal_names_match("\u{feff}Ada", "Ada"));
        assert!(personal_names_match("Ada\u{feff}", "Ada"));
        assert!(!personal_names_match("A\u{feff}da", "Ada"));
        assert!(!personal_names_match("क", "का"));
        assert!(personal_names_match("Β", "ϐ"));
        assert!(personal_names_match("Β", "β"));
        assert!(personal_names_match("Θ", "ϑ"));
        assert!(personal_names_match("Θ", "θ"));
        assert!(personal_names_match("Σ", "ς"));
        assert!(personal_names_match("Σ", "σ"));
        assert!(personal_names_match("Σ", "ϲ"));
        assert!(personal_names_match("Ϲ", "ϲ"));
        assert!(personal_names_match("Ϲ", "Σ"));
        assert!(!personal_names_match("Β", "B"));
        assert!(!personal_names_match("Θ", "T"));
        assert!(!personal_names_match("Σ", "S"));
        assert!(!personal_names_match("Ϲ", "S"));
        assert!(personal_names_match("Æ", "ae"));
        assert!(personal_names_match("Café", "CAFE"));
        assert!(personal_names_match("ｆｆ", "FF"));
        assert!(!personal_names_match("Ada", "Bob"));
    }

    #[test]
    fn personal_names_default_and_validate() {
        assert!(personal_name("\r\n",true).is_err());
        assert_eq!(personal_name("\u{feff}Ada", false).unwrap(), "Ada");
        assert_eq!(personal_name("Ada\u{feff}", false).unwrap(), "Ada");
        assert_eq!(personal_name("A\u{feff}da", false).unwrap(), "A\u{feff}da");
        assert!(personal_name("\u{feff}", false).is_err());
        let forty = "A".repeat(40);
        assert_eq!(personal_name(&format!("{forty}\u{feff}"), false).unwrap(), forty);
        assert!(personal_name(&format!("{}\u{feff}A", "A".repeat(39)), false).is_err());
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        assert_eq!(defaults["product_name"], "Krino");
        assert_eq!(defaults["home_name"], "Home");
        assert_eq!(defaults["assistant_name"], "Assistant");
        assert_eq!(defaults["accent"], "#5b5bd6");
        assert_eq!(Settings::default().names(), Names {
            product: "Krino".into(),
            operator: Settings::default().operator_display(),
            assistant: "Assistant".into(),
        });

        for (field, value) in [
            ("product_name", "x".repeat(41)),
            ("home_name", "First\nSecond".into()),
            ("assistant_name", "Has\u{7}Control".into()),
            ("operator", "First\u{2028}Second".into()),
        ] {
            let err = s.update_settings(&json!({(field): value})).unwrap_err();
            assert_eq!(err.message, "Names must be 1–40 characters on one line", "{field}");
        }
        for field in ["product_name", "home_name", "assistant_name"] {
            let err = s.update_settings(&json!({(field): " \t "})).unwrap_err();
            assert_eq!(err.message, "Names must be 1–40 characters on one line", "{field}");
        }
        let err = s.update_settings(&json!({"assistant_name":"  cODER "})).unwrap_err();
        assert_eq!(err.message, "The assistant can't share a name with agent Coder");
        let err = s.update_settings(&json!({"accent":"#123456"})).unwrap_err();
        assert_eq!(err.message, "Pick one of the offered accent colors");

        let quoted = s.update_settings(&json!({
            "product_name":"Say \"hi\"",
            "operator":"Sam \"Ace\"",
            "assistant_name":"Friday \"Guide\"",
        })).unwrap();
        assert_eq!(quoted.product_name, "Say \"hi\"");
        assert_eq!(quoted.operator, "Sam \"Ace\"");
        assert_eq!(quoted.assistant_name, "Friday \"Guide\"");

        let updated = s.update_settings(&json!({
            "product_name":"  My Krino  ",
            "home_name":"  Projects  ",
            "assistant_name":"  Guide  ",
            "operator":"  Ada  ",
            "accent":"#7c3aed",
        })).unwrap();
        let updated = serde_json::to_value(updated).unwrap();
        assert_eq!([
            updated["operator"].as_str().unwrap(),
            updated["product_name"].as_str().unwrap(),
            updated["home_name"].as_str().unwrap(),
            updated["assistant_name"].as_str().unwrap(),
            updated["accent"].as_str().unwrap(),
        ], ["Ada","My Krino","Projects","Guide","#7c3aed"]);
        // Match the values actually submitted through Settings in dom_studio.
        for name in ["𐐷".to_owned(), format!("{}a\u{200d}b", "𐐷".repeat(37))] {
            s.update_settings(&json!({"home_name":format!("  {name} ")})).unwrap();
            assert_eq!(s.settings().unwrap().home_name, name);
            for invalid in ["𐐷".repeat(41), "bell\u{7}".into()] {
                assert!(s.update_settings(&json!({"home_name":invalid})).is_err());
                assert_eq!(s.settings().unwrap().home_name, name);
            }
        }
        let blank = s.update_settings(&json!({"operator":"   "})).unwrap();
        assert_eq!(blank.operator_display(), "the operator");
    }

    #[test]
    fn old_settings_json_loads_with_name_defaults() {
        let (s, _dir) = test_store();
        s.set_meta("settings", &json!({"max_agents":2,"operator":"Ada"}).to_string()).unwrap();
        let loaded = serde_json::to_value(s.settings().unwrap()).unwrap();
        assert_eq!(loaded["max_agents"], 2);
        assert_eq!(loaded["operator"], "Ada");
        assert_eq!(loaded["product_name"], "Krino");
        assert_eq!(loaded["home_name"], "Home");
        assert_eq!(loaded["assistant_name"], "Assistant");
        assert_eq!(loaded["accent"], "#5b5bd6");
    }

    #[test]
    fn assistant_case_only_display_change_is_saved() {
        let (s, _dir) = test_store();
        s.set_meta("settings", &json!({"assistant_name":"Assistant"}).to_string()).unwrap();

        let updated = s.update_settings(&json!({"assistant_name":"ASSISTANT"})).unwrap();
        assert_eq!(updated.assistant_name, "ASSISTANT");
        assert_eq!(s.settings().unwrap().assistant_name, "ASSISTANT");
    }

    #[test]
    fn databases_from_earlier_builds_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        std::fs::create_dir_all(&root).unwrap();
        // Slice 3.7: the "old" schema also lacks the human-task
        // columns (and the gate_approvals table, which migrate()
        // creates), so the migration covers them too. Slice 3.8: it
        // also lacks the completion-contract criteria column (and the
        // mission_verdicts table). Multi-user: it also lacks the
        // assigned_to / completed_by columns and the trust-grant
        // operator_scope column.
        let old_schema = SCHEMA.replace(
            ", completed_at INTEGER, isolation TEXT,\n  -- Slice 3.7: a human task is a Task whose owner is a person\n  -- (ontology p.23). owner_kind is agent | person; a person task\n  -- carries a due date (epoch ms, NULL when none) and what the\n  -- overdue sweep does (remind | escalate | pause | cancel), plus\n  -- when it was last reminded/escalated so the sweep notifies at most\n  -- once an hour instead of every tick.\n  owner_kind TEXT NOT NULL DEFAULT 'agent' CHECK(owner_kind IN ('agent','person')),\n  due_at INTEGER, on_overdue TEXT CHECK(on_overdue IS NULL OR on_overdue IN ('remind','escalate','pause','cancel')),\n  overdue_notified_at INTEGER,\n  -- Slice 3.8: the mission completion contract (ontology p.24). A\n  -- Mission is a tasks row with a completion contract: `criteria` is\n  -- the declared criteria as JSON — an array of {\"id\",\"text\"} — and\n  -- only a `mission_verdicts` row moves the mission to achieved.\n  criteria TEXT,\n  -- Multi-user: `assigned_to` names the person a human task is\n  -- assigned to (NULL: any person / the operator); `completed_by`\n  -- records who saved a human task's output.\n  assigned_to TEXT, completed_by TEXT);",
            ", completed_at INTEGER);",
        );
        assert!(!old_schema.contains("isolation"), "the test must start from a schema without the column");
        let old = Connection::open(root.join("krino.db")).unwrap();
        old.execute_batch(&old_schema).unwrap();
        old.execute(
            "INSERT INTO workspaces(path,name,created_at) VALUES(?1,'x',0)",
            [dir.path().to_string_lossy().to_string()],
        )
        .unwrap();
        old.execute("INSERT INTO tasks(workspace_id,title,created_by,created_at,updated_at) VALUES(1,'old','operator',0,0)", []).unwrap();
        drop(old);
        let s = Store::open(&root).unwrap();
        assert_eq!(s.tasks().unwrap()[0].title, "old");
        assert!(s.desk().is_ok());
        drop(s);
        assert!(Store::open(&root).is_ok(), "migration is idempotent");
    }

    #[test]
    fn audit_chain_verifies() {
        let (s, _d) = test_store();
        s.audit("operator", "task.create", "T-1", "hello").unwrap();
        s.audit("S-1", "task.claim", "T-1", "").unwrap();
        assert_eq!(s.verify_audit().unwrap(), Ok(2));
        s.db()
            .execute("UPDATE audit SET detail='tampered' WHERE id=1", [])
            .unwrap();
        assert_eq!(s.verify_audit().unwrap(), Err(1));
    }

    #[test]
    fn catching_up_pages_forward_from_the_cursor() {
        let (s, _d) = test_store();
        let ids: Vec<i64> = (0..5)
            .map(|i| s.add_event(Some("S1"), None, json!({"type": "CUSTOM", "name": format!("e{i}")})).unwrap()["id"].as_i64().unwrap())
            .collect();
        let page = |after, limit| -> Vec<i64> { s.session_events("S1", after, limit).unwrap().iter().map(|e| e["id"].as_i64().unwrap()).collect() };
        assert_eq!(page(0, 2), ids[3..].to_vec(), "from the start: the newest");
        assert_eq!(page(ids[0], 2), ids[1..3].to_vec(), "after a cursor: the next ones, none skipped");
    }
    #[test]
    fn settings_merge_and_validate() {
        let (s, _d) = test_store();
        let v = s
            .update_settings(&json!({"max_agents": 5, "unknown": 1}))
            .unwrap();
        assert_eq!(v.max_agents, 5);
        assert!(s.update_settings(&json!({"max_agents": 0})).is_err());
        assert!(s
            .update_settings(&json!({"default_permissions": "yolo"}))
            .is_err());
    }

    /// Slice 3.3: a database made before generation existed gets its
    /// workflow_step_runs rebuilt: each old row was the sole recorded
    /// attempt of its task, so generation takes the old attempt value and
    /// attempt resets to 1. The rebuild is idempotent.
    #[test]
    fn workflow_step_runs_migration_rewrites_sendbacks_as_generations() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        std::fs::create_dir_all(&root).unwrap();
        {
            let conn = rusqlite::Connection::open(root.join("krino.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE workflow_step_runs(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, step_key TEXT NOT NULL, kind TEXT NOT NULL,
                   attempt INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL, task_id INTEGER, decision_id TEXT,
                   note TEXT, output_summary TEXT, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                   completed_at INTEGER, UNIQUE(run_id,step_key,attempt));",
            )
            .unwrap();
            for (step, attempt, status) in [("spec", 1, "done"), ("spec", 2, "cancelled"), ("next", 1, "waiting")] {
                conn.execute(
                    "INSERT INTO workflow_step_runs(run_id,step_key,kind,attempt,status,created_at,updated_at) VALUES('r1',?1,'mission',?2,?3,10,10)",
                    rusqlite::params![step, attempt, status],
                )
                .unwrap();
            }
        }
        let store = Store::open(&root).unwrap();
        let rows: Vec<(String, i64, i64)> = store
            .db()
            .prepare("SELECT step_key,generation,attempt FROM workflow_step_runs ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                ("spec".to_string(), 1, 1),
                ("spec".to_string(), 2, 1),
                ("next".to_string(), 1, 1),
            ]
        );
        // A retry of generation 2 fits the new UNIQUE; a duplicate does not.
        store
            .db()
            .execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,created_at,updated_at) VALUES('r1','spec','mission',2,2,'waiting',30,30)",
                [],
            )
            .unwrap();
        assert!(store
            .db()
            .execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,created_at,updated_at) VALUES('r1','spec','mission',2,1,'waiting',30,30)",
                [],
            )
            .is_err());
        drop(store);
        assert!(Store::open(&root).is_ok(), "the migration is idempotent");
    }

    /// Slice 3.6: a database made before the iteration and branch
    /// columns existed gets its workflow_step_runs rebuilt with
    /// iteration 1, no branch, and the extended UNIQUE.
    #[test]
    fn workflow_step_runs_migration_adds_iteration_and_branch_columns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        std::fs::create_dir_all(&root).unwrap();
        {
            let conn = rusqlite::Connection::open(root.join("krino.db")).unwrap();
            conn.execute_batch(
                "CREATE TABLE workflow_step_runs(
                   id INTEGER PRIMARY KEY AUTOINCREMENT, run_id TEXT NOT NULL, step_key TEXT NOT NULL, kind TEXT NOT NULL,
                   generation INTEGER NOT NULL DEFAULT 1, attempt INTEGER NOT NULL DEFAULT 1, status TEXT NOT NULL,
                   task_id INTEGER, decision_id TEXT, note TEXT, output_summary TEXT,
                   created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, completed_at INTEGER,
                   refs TEXT, route TEXT, script_receipt TEXT, revises_task_id INTEGER,
                   UNIQUE(run_id,step_key,generation,attempt));",
            )
            .unwrap();
            conn.execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,created_at,updated_at) VALUES('r1','spec','mission',1,1,'done',10,10)",
                [],
            )
            .unwrap();
        }
        let store = Store::open(&root).unwrap();
        let rows: Vec<(String, i64, String)> = store
            .db()
            .prepare("SELECT step_key,iteration,branch_key FROM workflow_step_runs ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows, vec![("spec".to_string(), 1, String::new())]);
        // The same step and generation fits at a new iteration; the
        // same iteration does not.
        store
            .db()
            .execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,created_at,updated_at,iteration,branch_key) VALUES('r1','spec','mission',1,1,'waiting',30,30,2,'')",
                [],
            )
            .unwrap();
        assert!(store
            .db()
            .execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,created_at,updated_at,iteration,branch_key) VALUES('r1','spec','mission',1,1,'waiting',30,30,2,'')",
                [],
            )
            .is_err());
        // A branch row shares the step key but not the branch key.
        store
            .db()
            .execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,created_at,updated_at,iteration,branch_key) VALUES('r1','spec','mission',1,1,'waiting',30,30,1,'0')",
                [],
            )
            .unwrap();
        drop(store);
        assert!(Store::open(&root).is_ok(), "the migration is idempotent");
    }
}
