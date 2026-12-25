//! Tasks with dependencies and owners, and exclusive claims (the Krino coordination core).
//!
//! Ontology naming (docs/ontology-naming.md): a `tasks` row is the Task —
//! the smallest unit of work, one owner, one input, one saved output, one
//! checkable done condition. A Mission is a `tasks` row with a completion
//! contract (`done_when`, owner, priority); it is not a new entity. A
//! feedback-driven rework is a new tasks row linked by
//! `revises_task_id`; a transient retry is a new `task_attempts` row for
//! the same task, never a new task.
use super::*;

#[derive(Debug,serde::Serialize)]
#[serde(tag="kind",rename_all="snake_case")]
pub enum FollowUp {
    Owner { session_id: String, task_id: i64 },
    Separate { task_id: i64 },
}

// Only the delegate writer marks synthesized fields. Zero means every stored selection is
// explicit, including one equal to its agent default.
pub(crate) const INHERITED_TOOL: i64 = 1;
pub(crate) const INHERITED_MODEL: i64 = 2;
pub(crate) const INHERITED_PERMISSIONS: i64 = 4;

#[derive(Default)]
pub struct TaskRecovery {
    workspace: Option<String>,
    permissions: Option<String>,
    /// Reopen only: what the operator says needs to change.
    pub direction: Option<String>,
}

impl TaskRecovery {
    pub fn from_action(body: &Value) -> Result<Self> {
        let workspace = body.get("workspace").map(|v| v.as_str().ok_or_else(|| bad("workspace must be a directory"))
            .and_then(canonicalize_existing_dir)).transpose()?;
        let permissions = body.get("permissions").map(|v| {
            let p = v.as_str().ok_or_else(|| bad("permissions must be a string"))?;
            check_permissions(p)?;
            Ok::<_, Error>(p.to_owned())
        }).transpose()?;
        if (workspace.is_some() || permissions.is_some())
            && !matches!(body["action"].as_str(), Some("reassign" | "reopen" | "follow_up")) {
            return Err(bad("workspace and permissions recovery requires reassign, reopen or follow_up"));
        }
        let direction = if body["action"].as_str() == Some("reopen") { str_arg(body, "text").map(str::to_owned) } else { None };
        Ok(Self { workspace, permissions, direction })
    }

    fn apply_in(&self, c: &Connection, task: i64, session: Option<&str>) -> Result<()> {
        if self.workspace.is_none() && self.permissions.is_none() { return Ok(()) }
        Store::check_independent_assignment_in(c, &Store::task_in(c, task)?)?;
        let workspace = self.workspace.as_deref().map(|p| Store::workspace_id_in(c, p)).transpose()?;
        c.execute("UPDATE tasks SET workspace_id=COALESCE(?2,workspace_id),permissions=COALESCE(?3,permissions),
            inherited_fields=inherited_fields & ~?4 WHERE id=?1",
            params![task, workspace, self.permissions, if self.permissions.is_some() { INHERITED_PERMISSIONS } else { 0 }])?;
        if let Some(session) = session {
            c.execute("UPDATE sessions SET workspace_id=COALESCE(?2,workspace_id),permissions=COALESCE(?3,permissions) WHERE id=?1",
                params![session, workspace, self.permissions])?;
        }
        Store::audit_in(c, "operator", "task.recovery", &code(task),
            &json!({"workspace":self.workspace,"permissions":self.permissions}).to_string())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportOutcome {
    Completed,
    Blocked,
    Partial,
}

impl ReportOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Blocked => "blocked",
            Self::Partial => "partial",
        }
    }
}

/// What the next attempt of a reopened task is given besides its brief: the
/// last accepted result (data) and the operator's direction, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReopenContext {
    pub prior_result: Option<String>,
    pub direction: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskRow {
    pub(crate) inherited_fields: i64,
    pub stance: Option<String>,
    pub extra_addons: Vec<String>,
    pub id: i64,
    pub workspace_id: i64,
    pub workspace: String,
    pub title: String,
    pub brief: String,
    pub priority: String,
    pub status: String,
    pub parent_id: Option<i64>,
    pub auto: bool,
    pub requires_worker_tools: bool,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub permissions: Option<String>,
    pub owner_session: Option<String>,
    pub note: Option<String>,
    pub result: Option<String>,
    pub outcome: Option<String>,
    pub handoff: Option<String>,
    pub created_by: String,
    pub reviewed: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub completed_at: Option<i64>,
    pub isolation: Option<String>,
    pub agent_id: Option<String>,
    pub done_when: Option<String>,
    pub origin: Option<String>,
    pub depends_on: Vec<i64>,
    pub routine: Option<Value>,
    pub workflow_step_run_id: Option<i64>,
    /// Slice 3.3: the task this task revises (feedback-driven rework: a
    /// gate's request-changes or a review block). The feedback itself
    /// travels as the new task's input (brief). NULL for an original task.
    pub revises_task_id: Option<i64>,
    pub refs: Vec<Value>,
    pub route: Option<String>,
    /// Slice 3.7: who owns this task — `agent` or `person`. A person
    /// task is a Human Task (ontology p.23): it is never dispatched to
    /// an agent, and the run waits in `awaiting_human` while it is open.
    pub owner_kind: String,
    /// Slice 3.7: due date of a human task (epoch ms), if declared.
    pub due_at: Option<i64>,
    /// Slice 3.7: what the overdue sweep does when a human task passes
    /// its due date — remind | escalate | pause | cancel.
    pub on_overdue: Option<String>,
    /// Slice 3.7: when the overdue sweep last reminded or escalated
    /// about this task (epoch ms), so it notifies at most once an hour.
    pub overdue_notified_at: Option<i64>,
    /// Slice 3.8: the mission completion contract's declared criteria
    /// — [{"id","text"}] — or None when the mission declares none.
    /// Only a `mission_verdicts` row moves the mission to achieved.
    pub criteria: Option<Value>,
    /// GitHub Connections slice: the connection this task works
    /// through, if any.
    pub connection_id: Option<String>,
    /// Multi-user: the named person a human task is assigned to
    /// (None: any person / the operator).
    pub assigned_to: Option<String>,
    /// Multi-user: who saved a human task's output (None until saved).
    pub completed_by: Option<String>,
    /// #89: the project-conversation message this task was promoted from
    /// (session id and the message event id); NULL for every other task.
    pub source_session_id: Option<String>,
    pub source_message_id: Option<i64>,
    /// The promoted message's text at promote time, so the origin stays readable.
    pub source_message_text: Option<String>,
    /// Set while the task is in a cycle started by an explicit reopen (the most
    /// recent ended acceptance was ended by one and nothing is accepted now).
    pub reopen_context: Option<ReopenContext>,
}

const TASK_COLS: &str = "t.id,t.workspace_id,w.path,t.title,t.brief,t.priority,t.status,t.parent_id,t.auto,t.tool,t.model,t.permissions,t.owner_session,t.note,t.result,t.handoff,t.created_by,t.reviewed,t.created_at,t.updated_at,t.completed_at,t.isolation,t.agent_id,t.done_when,t.origin,(SELECT json_object('routine_id',rr.routine_id,'run_id',rr.id,'definition_revision',rr.definition_revision,'status',rr.status,'reason',rr.reason) FROM routine_runs rr WHERE rr.task_id=t.id),t.outcome,t.workflow_step_run_id,t.stance,t.extra_addons,t.inherited_fields,t.refs,t.route,t.revises_task_id,t.owner_kind,t.due_at,t.on_overdue,t.overdue_notified_at,t.criteria,t.connection_id,t.assigned_to,t.completed_by,t.requires_worker_tools,t.source_session_id,t.source_message_id,t.source_message_text,(SELECT json_object('result',a.result,'direction',a.reopen_direction) FROM (SELECT result,reopen_direction FROM task_acceptances WHERE task_id=t.id AND reopened_at IS NOT NULL ORDER BY id DESC LIMIT 1) a WHERE a.reopen_direction IS NOT NULL AND NOT EXISTS (SELECT 1 FROM task_acceptances o WHERE o.task_id=t.id AND o.reopened_at IS NULL))";

fn task_row(r: &rusqlite::Row) -> rusqlite::Result<TaskRow> {
    Ok(TaskRow {
        inherited_fields: r.get(30)?,
        id: r.get(0)?,
        workspace_id: r.get(1)?,
        workspace: r.get(2)?,
        title: r.get(3)?,
        brief: r.get(4)?,
        priority: r.get(5)?,
        status: r.get(6)?,
        parent_id: r.get(7)?,
        auto: r.get::<_, i64>(8)? != 0,
        tool: r.get(9)?,
        model: r.get(10)?,
        permissions: r.get(11)?,
        owner_session: r.get(12)?,
        note: r.get(13)?,
        result: r.get(14)?,
        outcome: r.get(26)?,
        workflow_step_run_id: r.get(27)?,
        stance: r.get(28)?,
        extra_addons: serde_json::from_str(&r.get::<_,String>(29)?)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(29, rusqlite::types::Type::Text, Box::new(e)))?,
        handoff: r.get(15)?,
        created_by: r.get(16)?,
        reviewed: r.get::<_, i64>(17)? != 0,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
        completed_at: r.get(20)?,
        isolation: r.get(21)?,
        agent_id: r.get(22)?,
        done_when: r.get(23)?,
        origin: r.get(24)?,
        depends_on: vec![],
        refs: r.get::<_, Option<String>>(31)?.map(|s| serde_json::from_str(&s).map_err(|e|
            rusqlite::Error::FromSqlConversionFailure(31, rusqlite::types::Type::Text, Box::new(e)))).transpose()?.unwrap_or_default(),
        route: r.get(32)?,
        revises_task_id: r.get(33)?,
        owner_kind: r.get(34)?,
        due_at: r.get(35)?,
        on_overdue: r.get(36)?,
        overdue_notified_at: r.get(37)?,
        criteria: r.get::<_, Option<String>>(38)?.map(|s| serde_json::from_str(&s).map_err(|e|
            rusqlite::Error::FromSqlConversionFailure(38, rusqlite::types::Type::Text, Box::new(e)))).transpose()?,
        connection_id: r.get(39)?,
        assigned_to: r.get(40)?,
        completed_by: r.get(41)?,
        requires_worker_tools: r.get(42)?,
        source_session_id: r.get(43)?,
        source_message_id: r.get(44)?,
        source_message_text: r.get(45)?,
        reopen_context: r.get::<_, Option<String>>(46)?.map(|s| {
            let v: Value = serde_json::from_str(&s).map_err(|e|
                rusqlite::Error::FromSqlConversionFailure(46, rusqlite::types::Type::Text, Box::new(e)))?;
            Ok::<_, rusqlite::Error>(ReopenContext {
                prior_result: v["result"].as_str().map(str::to_owned),
                direction: v["direction"].as_str().filter(|d| !d.is_empty()).map(str::to_owned),
            })
        }).transpose()?,
        routine: r.get::<_, Option<String>>(25)?.map(|s| serde_json::from_str(&s).map_err(|e|
            rusqlite::Error::FromSqlConversionFailure(25, rusqlite::types::Type::Text, Box::new(e)))).transpose()?,
    })
}

pub fn code(id: i64) -> String {
    format!("T-{id}")
}

impl TaskRow {
    fn delegated_ceiling(&self, agent: Option<&AgentRow>) -> Option<String> {
        if self.inherited_fields == 0 && self.origin.as_deref() != Some("agent") { return None; }
        self.permissions.as_deref().map(|cap| agent.map_or_else(|| cap.to_owned(), |a| narrower(cap,&a.permissions)))
    }

    pub(crate) fn dispatch_settings(&self, settings: &Settings, agent: Option<&AgentRow>) -> ResolvedRunSettings {
        let mut resolved = resolve_run_settings(settings,agent,&self.tool,&self.model,&self.permissions);
        if let Some(cap) = self.delegated_ceiling(agent) {
            resolved.permissions = cap;
        }
        resolved
    }

    pub(crate) fn check_pickup_profile(&self, c: &Connection, s: &SessionRow) -> Result<()> {
        let bound = s.task_id == Some(self.id);
        if !bound && self.has_overlay() {
            return Err(conflict("QUEUE_BUSY","A mission-specific profile requires its own bound conversation"));
        }
        if self.inherited_fields != 0 || self.origin.as_deref() == Some("agent") && self.permissions.is_some() {
            let agent = s.agent_id.as_deref().map(|id|Store::agent_in(c,id)).transpose()?;
            if self.delegated_ceiling(agent.as_ref()).is_some_and(|cap| narrower(&s.permissions,&cap) != s.permissions) {
                return Err(conflict("QUEUE_BUSY","Conversation exceeds the delegated permission ceiling"));
            }
            if !bound {
                let resolved = self.dispatch_settings(&Store::settings_in(c)?,agent.as_ref());
                if s.workspace_id != self.workspace_id || s.agent_id != self.agent_id || self.isolation.is_some()
                    || agent.as_ref().is_some_and(|a| a.archived)
                    || s.tool != resolved.tool || s.model != resolved.model? {
                    return Err(conflict("QUEUE_BUSY","Conversation does not match the delegated mission's execution settings"));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn has_overlay(&self) -> bool {
        self.stance.as_deref().is_some_and(|s| !s.trim().is_empty()) || !self.extra_addons.is_empty()
            || (self.inherited_fields & INHERITED_MODEL == 0 && self.model.as_deref().is_some_and(|s| !s.trim().is_empty()))
            || (self.inherited_fields & INHERITED_TOOL == 0 && self.tool.is_some())
            || (self.inherited_fields & INHERITED_PERMISSIONS == 0 && self.permissions.is_some())
    }
    /// Workflow step criteria are generated from the pinned step definition.
    /// Those tasks already settle through the workflow's review and gate path.
    pub(crate) fn requires_evidence(&self) -> bool {
        self.workflow_step_run_id.is_none()
            && self.criteria.as_ref().and_then(Value::as_array).is_some_and(|rows| !rows.is_empty())
    }

    pub(crate) fn criteria_prompt(&self) -> String {
        if !self.requires_evidence() {
            return String::new();
        }
        format!("Acceptance criteria (provide evidence for each): {}", self.criteria.as_ref().unwrap())
    }

    pub fn code(&self) -> String {
        code(self.id)
    }
    pub fn to_json(&self, ready: bool, waiting_on: &[i64], subtasks: &[i64], owner_name: Option<&str>, agent_name: Option<&str>) -> Value {
        // Slice 3.7: the human-task fields are added after the literal:
        // one more entry in this json! trips serde_json's macro
        // recursion limit.
        let mut value = json!({
            "id": self.id, "code": self.code(), "title": self.title, "brief": self.brief,
            "workspace": self.workspace, "status": self.status, "ready": ready,
            "depends_on": self.depends_on, "waiting_on": waiting_on, "owner_session": self.owner_session,
            "owner_name": owner_name, "priority": self.priority, "auto": self.auto,
            "parent_id": self.parent_id, "subtasks": subtasks, "note": self.note,
            "result": self.result, "outcome": self.outcome, "handoff": self.handoff.as_deref().and_then(|h| serde_json::from_str::<Value>(h).ok()),
            "tool": self.tool, "model": self.model, "permissions": self.permissions, "isolation": self.isolation,
            "agent_id": self.agent_id, "agent_name": agent_name, "done_when": self.done_when,
            "origin": self.origin.as_deref().unwrap_or(if self.created_by == "operator" { "operator" } else { "agent" }),
            "created_by": self.created_by, "reviewed": self.reviewed,
            "created_at": rfc3339(self.created_at), "updated_at": rfc3339(self.updated_at),
            "completed_at": opt_time(self.completed_at),
            "routine": self.routine,
            "workflow_step_run_id": self.workflow_step_run_id,
            "revises_task_id": self.revises_task_id,
            "stance": self.stance, "extra_addons":self.extra_addons,
            "refs": self.refs, "route": self.route,
        });
        let object = value.as_object_mut().expect("task json is an object");
        object.insert("requires_worker_tools".into(), json!(self.requires_worker_tools));
        object.insert("owner_kind".into(), json!(self.owner_kind));
        object.insert("assigned_to".into(), json!(self.assigned_to));
        object.insert("completed_by".into(), json!(self.completed_by));
        object.insert("due_at".into(), json!(self.due_at.map(rfc3339)));
        object.insert("on_overdue".into(), json!(self.on_overdue));
        object.insert("overdue_notified_at".into(), json!(self.overdue_notified_at.map(rfc3339)));
        object.insert("criteria".into(), json!(self.criteria));
        object.insert("source_session_id".into(), json!(self.source_session_id));
        object.insert("source_message_id".into(), json!(self.source_message_id));
        object.insert("source_message_text".into(), json!(self.source_message_text));
        value
    }
}

/// Slice 3.3: one Attempt of one Task (ontology p.16). The row is a
/// ledger record: production reads status/ended_at/attempt_no through
/// latest_task_attempt_in; the remaining fields are read by tests.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub(crate) struct TaskAttemptRow {
    pub id: i64,
    pub task_id: i64,
    pub attempt_no: i64,
    pub run_id: Option<i64>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub result: Option<String>,
    pub error: Option<String>,
    pub status: String,
}

fn task_attempt_row(r: &rusqlite::Row) -> rusqlite::Result<TaskAttemptRow> {
    Ok(TaskAttemptRow {
        id: r.get(0)?,
        task_id: r.get(1)?,
        attempt_no: r.get(2)?,
        run_id: r.get(3)?,
        started_at: r.get(4)?,
        ended_at: r.get(5)?,
        result: r.get(6)?,
        error: r.get(7)?,
        status: r.get(8)?,
    })
}

const ATTEMPT_COLS: &str = "id,task_id,attempt_no,run_id,started_at,ended_at,result,error,status";

#[derive(Clone, Debug)]
pub enum DepRef {
    Id(i64),
    /// 1-based position within the same batch.
    Index(usize),
}

#[derive(Clone, Debug, Default)]
pub struct NewTask {
    pub(crate) inherited_fields: i64,
    pub stance: Option<String>,
    pub extra_addons: Vec<String>,
    pub workspace: String,
    pub title: String,
    pub brief: String,
    pub priority: String,
    pub parent_id: Option<i64>,
    pub auto: bool,
    pub requires_worker_tools: bool,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub permissions: Option<String>,
    pub depends_on: Vec<DepRef>,
    pub created_by: String,
    /// `worktree`: the task's agent runs in its own git worktree and branch.
    pub isolation: Option<String>,
    /// The agent that runs it (None: the default agent).
    pub agent_id: Option<String>,
    pub done_when: Option<String>,
    /// operator | agent | schedule
    pub origin: Option<String>,
    /// Slice 3.3: the task this new task revises (feedback-driven rework).
    /// The revised task must already exist.
    pub revises_task_id: Option<i64>,
    /// Slice 3.7: `person` for a Human Task (ontology p.23); absent
    /// means `agent`. A human task has no agent and is never
    /// auto-dispatched.
    pub owner_kind: Option<String>,
    /// Slice 3.7: due date of a human task (epoch ms), if declared.
    pub due_at: Option<i64>,
    /// Slice 3.7: what the overdue sweep does for a human task —
    /// remind | escalate | pause | cancel.
    pub on_overdue: Option<String>,
    /// Slice 3.8: the mission completion contract's declared criteria
    /// — [{"id","text"}] — or None when the mission declares none.
    pub criteria: Option<Value>,
    /// GitHub Connections slice: the connection this task works
    /// through (validated at creation: exists, active, same
    /// workspace, agent granted when an agent is named).
    pub connection_id: Option<String>,
    /// Multi-user: the named person a human task is assigned to.
    /// Only meaningful with owner_kind "person".
    pub assigned_to: Option<String>,
}

pub enum ClaimOutcome {
    Claimed,
    HeldBy { session: String, name: String, expires_at: Option<i64> },
}

fn priority_ok(p: &str) -> bool {
    matches!(p, "p0" | "p1" | "p2" | "p3")
}

fn norm_scope(scope: &str) -> String {
    let s = scope.trim().replace('\\', "/").to_lowercase();
    let s = s.trim_end_matches("/**").trim_end_matches("/*").trim_end_matches('/');
    s.trim_start_matches("./").to_owned()
}

/// Whether two claim scopes overlap: equal, `workspace`, or one a path prefix of the other.
pub fn scopes_overlap(a: &str, b: &str) -> bool {
    let (a, b) = (norm_scope(a), norm_scope(b));
    if a == "workspace" || b == "workspace" || a == b || a.is_empty() || b.is_empty() {
        return true;
    }
    a.starts_with(&format!("{b}/")) || b.starts_with(&format!("{a}/"))
}

impl Store {
    fn deps_in(c: &Connection, id: i64) -> Result<Vec<i64>> {
        let mut st = c.prepare("SELECT depends_on FROM task_deps WHERE task_id=?1 ORDER BY depends_on")?;
        let rows = st
            .query_map([id], |r| r.get(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn task_in(c: &Connection, id: i64) -> Result<TaskRow> {
        let mut t = c
            .query_row(
                &format!("SELECT {TASK_COLS} FROM tasks t JOIN workspaces w ON w.id=t.workspace_id WHERE t.id=?1"),
                [id],
                task_row,
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => not_found(format!("No task {}", code(id))),
                other => other.into(),
            })?;
        t.depends_on = Self::deps_in(c, id)?;
        Ok(t)
    }

    pub fn task(&self, id: i64) -> Result<TaskRow> {
        let db = self.db();
        Self::task_in(&db, id)
    }

    pub(crate) fn task_tree_ids_in(c: &Connection, id: i64) -> Result<Vec<i64>> {
        let mut st = c.prepare(
            "WITH RECURSIVE team(id) AS (
               SELECT id FROM tasks WHERE id=?1
               UNION SELECT t.id FROM tasks t JOIN team x ON t.parent_id=x.id)
             SELECT id FROM team ORDER BY id",
        )?;
        let rows = st.query_map([id], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn task_current_sessions_in(c: &Connection, id: i64) -> Result<Vec<SessionRow>> {
        let team = Self::task_tree_ids_in(c, id)?;
        let mut st = c.prepare(
            "WITH RECURSIVE team(id) AS (
               SELECT id FROM tasks WHERE id=?1
               UNION SELECT t.id FROM tasks t JOIN team x ON t.parent_id=x.id)
             SELECT s.id FROM sessions s WHERE s.task_id IN (SELECT id FROM team)
               OR s.id IN (SELECT owner_session FROM tasks WHERE id IN (SELECT id FROM team))",
        )?;
        let ids = st.query_map([id], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        let mut sessions = vec![];
        for id in ids {
            let s = Self::session_in(c, &id)?;
            if Self::current_task_in(c, &s)?.is_some_and(|t| team.contains(&t.id)) {
                sessions.push(s);
            }
        }
        Ok(sessions)
    }

    pub(crate) fn task_execution_sessions_in(c: &Connection, root: i64) -> Result<Vec<String>> {
        let mut sessions = Self::task_current_sessions_in(c, root)?.into_iter().map(|s| s.id).collect::<Vec<_>>();
        for id in sessions.clone() {
            let mut children = c.prepare(
                "WITH RECURSIVE children(id) AS (
                   SELECT id FROM sessions WHERE parent_id=?1
                   UNION SELECT s.id FROM sessions s JOIN children p ON s.parent_id=p.id)
                 SELECT id FROM children")?;
            sessions.extend(children.query_map([id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?);
        }
        let mut st = c.prepare(
            "WITH RECURSIVE team(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN team p ON t.parent_id=p.id)
             SELECT DISTINCT session_id FROM runs WHERE task_id IN (SELECT id FROM team)")?;
        sessions.extend(st.query_map([root], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?);
        sessions.sort();
        sessions.dedup();
        Ok(sessions)
    }

    pub(crate) fn cancel_task_tree_in(c: &Connection, id: i64, now: i64) -> Result<()> {
        retire_occurrence_in(c, id, "Mission cancelled by the operator", now)?;
        Self::retire_mission_grants_in(c,id,now)?;
        let team = Self::task_tree_ids_in(c, id)?;
        for child in &team {
            let previous = Self::task_in(c, *child)?;
            // #91: cancelling an accepted task ends its acceptance; keep the outcome.
            Self::end_acceptance_in(c, *child, now, "cancelled")?;
            c.execute("UPDATE tasks SET status='cancelled', updated_at=?2 WHERE id=?1", params![child, now])?;
            if previous.status != "cancelled" {
                Self::fire_watches_for_task_in(c, *child, "cancelled", now)?;
            }
        }
        Self::invalidate_task_pending_in(c, &team, true)?;
        Ok(())
    }

    pub(crate) fn task_team_closed_in(c: &Connection, id: i64) -> Result<bool> {
        Ok(c.query_row(
            "WITH RECURSIVE team(id,parent_id,status,reviewed) AS (
               SELECT id,parent_id,status,reviewed FROM tasks WHERE id=?1
               UNION SELECT t.id,t.parent_id,t.status,t.reviewed FROM tasks t JOIN team x ON t.id=x.parent_id)
             SELECT EXISTS(SELECT 1 FROM team WHERE status='cancelled' OR reviewed=1)",
            [id], |r| r.get(0),
        )?)
    }

    fn closed_task_parent_in(c: &Connection, id: i64) -> Result<Option<i64>> {
        Ok(c.query_row(
            "WITH RECURSIVE parents(id,parent_id,status,reviewed) AS (
               SELECT id,parent_id,status,reviewed FROM tasks WHERE id=(SELECT parent_id FROM tasks WHERE id=?1)
               UNION SELECT t.id,t.parent_id,t.status,t.reviewed FROM tasks t JOIN parents p ON t.id=p.parent_id)
             SELECT id FROM parents WHERE status IN ('done','cancelled') OR reviewed=1 LIMIT 1",
            [id], |r| r.get(0),
        ).optional()?)
    }

    pub(crate) fn check_task_parent_open_in(c: &Connection, id: i64) -> Result<()> {
        if let Some(parent) = Self::closed_task_parent_in(c, id)? {
            return Err(conflict("TASK_CLOSED", format!("{} belongs to finished {}; follow up on the parent first", code(id), code(parent))));
        }
        Ok(())
    }

    pub fn queue_subtask_join(&self, completed: i64, prompt: impl FnOnce(&TaskRow, &[TaskRow]) -> String) -> Result<bool> {
        let queued = self.tx(|c| {
            let completed = Self::task_in(c, completed)?;
            let Some(parent) = completed.parent_id else { return Ok(false) };
            if !matches!(completed.status.as_str(), "done" | "cancelled") {
                return Ok(false);
            }
            let parent = Self::task_in(c, parent)?;
            if parent.reviewed || !matches!(parent.status.as_str(), "open" | "active" | "blocked")
                || Self::closed_task_parent_in(c, parent.id)?.is_some()
            {
                return Ok(false);
            }
            let Some(owner) = parent.owner_session.as_deref() else { return Ok(false) };
            let s = Self::session_in(c, owner)?;
            if s.origin != "launched" || s.state == "stopped" || Self::has_pending_join_in(c, owner, parent.id)?
                || s.task_id.is_some_and(|id| id != parent.id)
                || (s.task_id.is_some() && parent.agent_id.is_some() && parent.agent_id != s.agent_id)
                || Self::is_assistant_session_in(c, &s)?
            {
                return Ok(false);
            }
            let ids = {
                let mut st = c.prepare("SELECT id FROM tasks WHERE parent_id=?1 ORDER BY id")?;
                let ids = st.query_map([parent.id], |r| r.get::<_, i64>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
                ids
            };
            let subs = ids.into_iter().map(|id| Self::task_in(c, id)).collect::<Result<Vec<_>>>()?;
            if subs.iter().any(|t| !matches!(t.status.as_str(), "done" | "cancelled")) {
                return Ok(false);
            }
            let prompt = prompt(&parent, &subs);
            Self::set_scoped_pending_in(c, owner, "subtasks", &prompt, false, Some(&format!("mission:{}", parent.id)))?;
            Ok(true)
        })?;
        if queued {
            self.notify();
        }
        Ok(queued)
    }

    pub(crate) fn unfinished_child_in(c: &Connection, id: i64) -> Result<Option<i64>> {
        Ok(c.query_row(
            "WITH RECURSIVE team(id) AS (
               SELECT id FROM tasks WHERE parent_id=?1
               UNION SELECT t.id FROM tasks t JOIN team x ON t.parent_id=x.id)
             SELECT t.id FROM tasks t JOIN team x ON x.id=t.id
             WHERE t.status NOT IN ('done','cancelled') ORDER BY t.id LIMIT 1",
            [id], |r| r.get::<_, i64>(0),
        ).optional()?)
    }

    fn check_finished_children_in(c: &Connection, id: i64) -> Result<()> {
        if let Some(child) = Self::unfinished_child_in(c, id)? {
            return Err(conflict("TASK_WAITING", format!("{} still waits on child {}; finish or cancel its team before reporting or accepting", code(id), code(child))));
        }
        Ok(())
    }

    pub fn tasks(&self) -> Result<Vec<TaskRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {TASK_COLS} FROM tasks t JOIN workspaces w ON w.id=t.workspace_id
             WHERE t.status!='cancelled' OR t.updated_at > ?1
             OR EXISTS(SELECT 1 FROM workflow_step_runs step JOIN workflow_runs run ON run.id=step.run_id
                 WHERE step.id=t.workflow_step_run_id AND substr(run.request_id,1,length(?2))=?2
                 AND json_type(run.inputs,'$.lead')='text' AND json_type(run.inputs,'$.reviewer')='text')
             ORDER BY t.id"
        ))?;
        // Older cancelled attempts are still history of a reviewed mission,
        // which may now be active again or have a final decision.
        let mut rows = st
            .query_map(params![now_ms() - 3 * 86_400_000, super::workflow_runs::REVIEW_REQUEST], task_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut st = db.prepare("SELECT task_id,depends_on FROM task_deps")?;
        let deps = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for t in rows.iter_mut() {
            t.depends_on = deps.iter().filter(|d| d.0 == t.id).map(|d| d.1).collect();
        }
        Ok(rows)
    }

    /// Missions given to `agent`, newest first.
    pub fn tasks_of_agent(&self, agent: &str, limit: usize) -> Result<Vec<TaskRow>> {
        let mut rows: Vec<TaskRow> = self.tasks()?.into_iter().filter(|t| t.agent_id.as_deref() == Some(agent)).collect();
        rows.reverse();
        rows.truncate(limit);
        Ok(rows)
    }

    /// Change a mission that hasn't started: `{title?, brief?, done_when?, criteria?, agent?, priority?, tool?,
    /// model?, permissions?}`. A null `agent` means the default agent; null clears the others.
    pub fn edit_task(&self, id: i64, v: &Value, actor: &str) -> Result<TaskRow> {
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            if t.routine.as_ref().is_some_and(|r| r["status"] == "open") {
                return Err(conflict("ROUTINE_MANAGED", "Edit the routine definition, or retire automatic handling with Cancel or Reassign first"));
            }
            if t.status != "open" || t.owner_session.is_some() {
                return Err(conflict(
                    "TASK_STARTED",
                    match t.status.as_str() {
                        "cancelled" => format!("{} is cancelled", t.code()),
                        "done" => format!("{} is done; follow it up or reassign it instead", t.code()),
                        _ => format!("{} has started; message its agent instead", t.code()),
                    },
                ));
            }
            // Once an agent has worked on it, its conversation carries the old mission: reassigning
            // starts a fresh one with the changes.
            if Self::has_run_in(c, id)? {
                return Err(conflict("TASK_STARTED", format!("{} has already run; reassign it to start fresh with changes", t.code())));
            }
            if ["agent", "tool", "model", "permissions", "stance", "extra_addons", "brief", "done_when"].iter().any(|key| v.get(*key).is_some()) {
                Self::check_independent_assignment_in(c, &t)?;
            }
            if let Some(title) = v.get("title").and_then(Value::as_str) {
                let title = clip(title.trim(), 200);
                if title.is_empty() {
                    return Err(bad("A mission needs a title"));
                }
                c.execute("UPDATE tasks SET title=?2 WHERE id=?1", params![id, title])?;
            }
            if let Some(brief) = v.get("brief").and_then(Value::as_str) {
                c.execute("UPDATE tasks SET brief=?2 WHERE id=?1", params![id, brief.trim()])?;
            }
            if let Some(d) = v.get("done_when") {
                let d = d.as_str().map(str::trim).filter(|d| !d.is_empty()).map(|d| clip(d, 2000));
                c.execute("UPDATE tasks SET done_when=?2 WHERE id=?1", params![id, d])?;
            }
            if let Some(criteria) = v.get("criteria") {
                if t.workflow_step_run_id.is_some() {
                    return Err(bad("Edit workflow criteria in the workflow definition before starting a run"));
                }
                let criteria = Self::validate_criteria(criteria)?;
                c.execute("UPDATE tasks SET criteria=?2 WHERE id=?1", params![id, criteria.to_string()])?;
            }
            if let Some(p) = v.get("priority").and_then(Value::as_str) {
                if !["p0", "p1", "p2", "p3"].contains(&p) {
                    return Err(bad("priority must be p0, p1, p2 or p3"));
                }
                c.execute("UPDATE tasks SET priority=?2 WHERE id=?1", params![id, p])?;
            }
            if let Some(a) = v.get("agent") {
                let agent_id = match a.as_str().map(str::trim).filter(|a| !a.is_empty()) {
                    Some(name) => {
                        let ag = Self::agent_in(c, name)?;
                        if ag.is_assistant() || ag.archived {
                            return Err(bad(format!("{} can't take missions", ag.name)));
                        }
                        Some(ag.id)
                    }
                    None => None,
                };
                c.execute("UPDATE tasks SET agent_id=?2 WHERE id=?1", params![id, agent_id])?;
            }
            for (field,bit) in [("tool",INHERITED_TOOL), ("model",INHERITED_MODEL), ("permissions",INHERITED_PERMISSIONS)] {
                if let Some(x) = v.get(field) {
                    let x = x.as_str().map(str::trim).filter(|x| !x.is_empty());
                    match (field, x) {
                        ("tool", Some(x)) => check_tool(x)?,
                        ("model", model) => { parse_model_spec_with(model, &Self::tier_names_in(c))?; }
                        ("permissions", Some(x)) => check_permissions(x)?,
                        _ => {}
                    }
                    c.execute(&format!("UPDATE tasks SET {field}=?2,inherited_fields=inherited_fields & ~?3 WHERE id=?1"), params![id, x,bit])?;
                }
            }
            if v.get("stance").is_some() || v.get("extra_addons").is_some() || v.get("agent").is_some() {
                let task = Self::task_in(c,id)?;
                let stance = v.get("stance").cloned().map(serde_json::from_value).transpose()?.unwrap_or(task.stance);
                let extras = v.get("extra_addons").cloned().map(serde_json::from_value).transpose()?.unwrap_or(task.extra_addons);
                Self::validate_task_profile_in(c,task.agent_id.as_deref(),stance.as_deref(),&extras)?;
                c.execute("UPDATE tasks SET stance=?2,extra_addons=?3 WHERE id=?1",params![id,stance,serde_json::to_string(&extras)?])?;
            }
            c.execute("UPDATE tasks SET updated_at=?2 WHERE id=?1", params![id, now_ms()])?;
            if let Some(required) = v.get("requires_worker_tools") {
                let required = required.as_bool().ok_or_else(|| bad("requires_worker_tools must be a boolean"))?;
                c.execute("UPDATE tasks SET requires_worker_tools=?2 WHERE id=?1", params![id,required])?;
            }
            Self::check_task_runtime_in(c, id)?;
            Self::audit_in(c, actor, "task.edit", &code(id), &clip(&v.to_string(), 2000))?;
            Ok(())
        })?;
        self.notify();
        self.task(id)
    }

    /// Whether an agent has run the mission (a run that started, in a session bound to it).
    fn has_run_in(c: &Connection, id: i64) -> Result<bool> {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs r
             WHERE (r.task_id=?1 AND (r.activated_at IS NOT NULL OR r.ended_at IS NOT NULL
                 OR EXISTS(SELECT 1 FROM meta uncertain WHERE uncertain.key='activation-pending:'||r.id)))
             AND COALESCE(r.outcome,'') NOT IN ('failed_to_start','held','superseded','stopped_before_start'))",
            [id],
            |r| r.get(0),
        )?)
    }

    pub fn task_has_run(&self, id: i64) -> Result<bool> {
        let db = self.db();
        Self::has_run_in(&db, id)
    }

    /// Dependencies of `t` that are not done yet.
    pub fn waiting_on(&self, t: &TaskRow) -> Result<Vec<i64>> {
        let db = self.db();
        let mut out = vec![];
        for d in &t.depends_on {
            let status: String = db.query_row("SELECT status FROM tasks WHERE id=?1", [d], |r| r.get(0))?;
            if status != "done" {
                out.push(*d);
            }
        }
        Ok(out)
    }

    pub fn subtasks(&self, parent: i64) -> Result<Vec<TaskRow>> {
        let ids: Vec<i64> = {
            let db = self.db();
            let mut st = db.prepare("SELECT id FROM tasks WHERE parent_id=?1 ORDER BY id")?;
            let rows = st
                .query_map([parent], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        ids.into_iter().map(|id| self.task(id)).collect()
    }

    /// Create several tasks atomically; `DepRef::Index` refers to earlier entries of the batch.
    pub fn create_tasks(&self, items: Vec<NewTask>) -> Result<Vec<TaskRow>> {
        let ids = self.tx(|c| Self::create_tasks_in(c, &items))?;
        self.notify();
        ids.into_iter().map(|id| self.task(id)).collect()
    }

    fn check_task_runtime_in(c: &Connection, id: i64) -> Result<()> {
        let t = Self::task_in(c, id)?;
        if t.requires_worker_tools {
            let agent = match &t.agent_id {
                Some(id) => Some(Self::agent_in(c, id)?),
                None => Self::default_agent_in(c)?,
            };
            let runtime = t.dispatch_settings(&Self::settings_in(c)?, agent.as_ref()).tool;
            Self::runtime_in(c, &runtime)?.require_worker_tools()?;
        }
        Ok(())
    }

    fn validate_task_profile_in(c: &Connection, agent_id: Option<&str>, stance: Option<&str>, extras: &[String]) -> Result<()> {
        if stance.is_some() || !extras.is_empty() {
            let agent = match agent_id {
                Some(id) => Self::agent_in(c,id)?,
                None => Self::default_agent_in(c)?.ok_or_else(|| bad("A profile overlay requires an agent"))?,
            };
            Self::composed_agent_in(c,&agent,stance,extras)?;
        }
        Ok(())
    }

    pub(crate) fn create_tasks_in(c: &Connection, items: &[NewTask]) -> Result<Vec<i64>> {
        if items.is_empty() {
            return Err(bad("tasks must not be empty"));
        }
        if items.len() > 50 {
            return Err(bad("at most 50 tasks per call"));
        }
        let mut ids: Vec<i64> = vec![];
        for (i, n) in items.iter().enumerate() {
            let title = clip(n.title.trim(), 200);
            if title.is_empty() {
                return Err(bad(format!("task {} needs a title", i + 1)));
            }
            if !priority_ok(&n.priority) {
                return Err(bad("priority must be p0, p1, p2 or p3"));
            }
            if let Some(p) = &n.permissions {
                check_permissions(p)?;
            }
            if let Some(t) = &n.tool {
                check_tool(t)?;
            }
            parse_model_spec_with(n.model.as_deref(), &Self::tier_names_in(c))?;
            if let Some(p) = n.parent_id {
                let parent = Self::task_in(c, p)?;
                if parent.reviewed || matches!(parent.status.as_str(), "done" | "cancelled") {
                    return Err(conflict("TASK_CLOSED", format!("{} is closed; the operator can follow it up first", parent.code())));
                }
            }
            let agent_id = match &n.agent_id {
                Some(a) => {
                    let ag = Self::agent_in(c, a)?;
                    if ag.is_assistant() {
                        return Err(bad(format!(
                            "The assistant {} doesn't take missions; give them to your agents",
                            Self::settings_in(c)?.names().quoted_assistant(),
                        )));
                    }
                    if ag.archived {
                        return Err(bad(format!("{} is archived; restore it first", ag.name)));
                    }
                    Some(ag.id)
                }
                None => None,
            };
            if agent_id.is_none() && Self::default_agent_in(c)?.is_none() {
                // A desk that finished onboarding with Assistant only has no worker yet: the
                // operator must add one instead of creating missions that can never launch.
                // A desk that never finished onboarding is still allowed (the UI keeps it in
                // the wizard); legacy API callers keep their old behaviour.
                if Self::settings_in(c)?.onboarding_state == ONBOARDING_APPLIED {
                    return Err(conflict(
                        "NO_WORKER_AGENT",
                        "Add an agent or pick one for this mission.",
                    ));
                }
            }
            let ws = Self::workspace_id_in(c, &n.workspace)?;
            if let Some(revises) = n.revises_task_id {
                // A revising task must name a real predecessor, and it
                // cannot revise itself (the id is not known yet, so the
                // predecessor must already exist).
                Self::task_in(c, revises)?;
            }
            Self::validate_task_profile_in(c,agent_id.as_deref(),n.stance.as_deref(),&n.extra_addons)?;
            // Slice 3.7: a human task is owned by a person, never an
            // agent, and never auto-dispatched — the run waits in
            // awaiting_human while it is open.
            let owner_kind = match n.owner_kind.as_deref().map(str::trim) {
                None | Some("") | Some("agent") => "agent",
                Some("person") => "person",
                Some(other) => {
                    return Err(bad(format!(
                        "owner_kind must be agent or person, not {other}"
                    )))
                }
            };
            if owner_kind == "person" {
                if agent_id.is_some() {
                    return Err(bad("A human task has no agent; it is owned by a person"));
                }
                if n.auto {
                    return Err(bad("A human task is never auto-dispatched"));
                }
            }
            if let Some(due) = n.due_at {
                if due <= 0 {
                    return Err(bad("due_at must be an epoch-millisecond timestamp"));
                }
            }
            // Multi-user: a named assignee is a person name, and only
            // a human task has one.
            let assigned_to = match &n.assigned_to {
                None => None,
                Some(name) => Some(crate::auth::validate_person_name(name)?),
            };
            if assigned_to.is_some() && owner_kind != "person" {
                return Err(bad("Only a human task can be assigned to a person"));
            }
            if let Some(action) = &n.on_overdue {
                if !matches!(action.as_str(), "remind" | "escalate" | "pause" | "cancel") {
                    return Err(bad("on_overdue must be remind, escalate, pause or cancel"));
                }
            }
            // Slice 3.8: the completion contract's declared criteria —
            // an array of {"id","text"} with unique nonempty ids.
            let criteria = match &n.criteria {
                None => None,
                Some(criteria) => Some(Self::validate_criteria(criteria)?),
            };
            // GitHub Connections slice: a task's connection must
            // exist, be active, and be in this workspace; when an
            // agent is named it must be granted the connection.
            if let Some(conn_id) = &n.connection_id {
                let conn = Self::connection_in(c, conn_id)?;
                if conn.status == "revoked" {
                    return Err(Error::new(409, "CONNECTION_REVOKED", format!("Connection {conn_id} was revoked")));
                }
                if conn.status != "active" {
                    return Err(Error::new(409, "CONNECTION_NOT_GRANTED", format!("Connection {conn_id} is {}", conn.status)));
                }
                if conn.workspace_id != ws {
                    return Err(bad("Connection is in a different workspace"));
                }
                if let Some(agent) = &agent_id {
                    Self::validate_connection_for_agent_in(c, conn_id, agent, ws)?;
                }
            }
            let now = now_ms();
            c.execute(
                "INSERT INTO tasks(workspace_id,title,brief,priority,parent_id,auto,tool,model,permissions,created_by,created_at,updated_at,isolation,agent_id,done_when,origin,stance,extra_addons,inherited_fields,revises_task_id,owner_kind,due_at,on_overdue,criteria,connection_id,assigned_to)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25)",
                params![ws, title, n.brief, n.priority, n.parent_id, n.auto as i64, n.tool, n.model, n.permissions, n.created_by, now,
                    n.isolation.as_deref().filter(|i| *i == "worktree"), agent_id,
                    n.done_when.as_deref().map(str::trim).filter(|d| !d.is_empty()).map(|d| clip(d, 2000)), n.origin,
                    n.stance,serde_json::to_string(&n.extra_addons)?,n.inherited_fields,n.revises_task_id,
                    owner_kind, n.due_at, n.on_overdue, criteria.as_ref().map(|v| v.to_string()), n.connection_id, assigned_to],
            )?;
            let id = c.last_insert_rowid();
            if n.requires_worker_tools {
                c.execute("UPDATE tasks SET requires_worker_tools=1 WHERE id=?1", [id])?;
                Self::check_task_runtime_in(c, id)?;
            }
            if let Some(parent)=n.parent_id {
                Self::inherit_authorized_work_in(c,"task",&parent.to_string(),"task",&id.to_string())?;
            }
            for d in &n.depends_on {
                let dep = match d {
                    DepRef::Id(x) => *x,
                    DepRef::Index(k) => {
                        if *k == 0 || *k > ids.len() {
                            return Err(bad(format!("\"#{k}\" must refer to an earlier task in this call")));
                        }
                        ids[*k - 1]
                    }
                };
                if dep == id {
                    return Err(bad("a task cannot depend on itself"));
                }
                Self::task_in(c, dep)?;
                c.execute(
                    "INSERT OR IGNORE INTO task_deps(task_id,depends_on) VALUES(?1,?2)",
                    params![id, dep],
                )?;
            }
            Self::audit_in(c, &n.created_by, "task.create", &code(id), &title)?;
            if let Some(parent) = n.parent_id {
                Self::invalidate_task_pending_in(c, &[parent], false)?;
            }
            ids.push(id);
        }
        Ok(ids)
    }

    // Slice 3.3: one Attempt of one Task (ontology p.16). A transient
    // retry opens a new attempt row for the same task; feedback-driven
    // rework creates a new task instead (see revises_task_id above).
    pub(crate) fn open_task_attempt_in(
        c: &Connection,
        task: i64,
        run_id: Option<i64>,
        now: i64,
    ) -> Result<i64> {
        let next: i64 = c.query_row(
            "SELECT COALESCE(MAX(attempt_no),0)+1 FROM task_attempts WHERE task_id=?1",
            [task],
            |r| r.get(0),
        )?;
        c.execute(
            "INSERT INTO task_attempts(task_id,attempt_no,run_id,started_at,status) VALUES(?1,?2,?3,?4,'running')",
            params![task, next, run_id, now],
        )?;
        Ok(next)
    }

    /// Close the latest still-open attempt of a task. False when no
    /// attempt was open (the task never executed).
    pub(crate) fn close_task_attempt_in(
        c: &Connection,
        task: i64,
        now: i64,
        result: Option<&str>,
        error: Option<&str>,
        status: &str,
    ) -> Result<bool> {
        Ok(c.execute(
            "UPDATE task_attempts SET ended_at=?2,result=?3,error=?4,status=?5 WHERE id=
             (SELECT id FROM task_attempts WHERE task_id=?1 AND ended_at IS NULL ORDER BY attempt_no DESC LIMIT 1)",
            params![task, now, result, error, status],
        )? == 1)
    }

    /// Close the attempt a native run executed as, if it is still open.
    /// ok/settled -> succeeded, failed/timeout/interrupted -> failed, and
    /// anything else (stopped, steered, held, superseded) -> cancelled:
    /// the run never completed an execution, so the attempt is void
    /// rather than failed. The run's own diagnostic stays in `runs`.
    pub(crate) fn close_attempt_for_run_in(
        c: &Connection,
        run: i64,
        now: i64,
        outcome: &str,
    ) -> Result<bool> {
        let status = match outcome {
            "ok" | "settled" => "succeeded",
            "failed" | "timeout" | "interrupted" => "failed",
            _ => "cancelled",
        };
        let error = matches!(status, "failed")
            .then_some(format!("native run {run} ended {outcome}"));
        Ok(c.execute(
            // The attempt keeps the result captured when its own session reported (see `report_task_with_proof`);
            // closing never derives one from the task, so a late close cannot take another session's report.
            "UPDATE task_attempts SET ended_at=?2,error=?3,status=?4 WHERE run_id=?1 AND ended_at IS NULL",
            params![run, now, error, status],
        )? == 1)
    }

    /// All attempts of a task, oldest first. Still read by tests only
    /// in slice 3.5; production counts attempts and reads the latest.
    #[allow(dead_code)]
    pub(crate) fn task_attempts_in(c: &Connection, task: i64) -> Result<Vec<TaskAttemptRow>> {
        let mut st = c.prepare(&format!(
            "SELECT {ATTEMPT_COLS} FROM task_attempts WHERE task_id=?1 ORDER BY attempt_no"
        ))?;
        let rows = st
            .query_map([task], task_attempt_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// How many attempts a task has recorded.
    pub(crate) fn task_attempt_count_in(c: &Connection, task: i64) -> Result<i64> {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM task_attempts WHERE task_id=?1",
            [task],
            |r| r.get(0),
        )?)
    }

    pub(crate) fn latest_task_attempt_in(c: &Connection, task: i64) -> Result<Option<TaskAttemptRow>> {
        Ok(c
            .query_row(
                &format!("SELECT {ATTEMPT_COLS} FROM task_attempts WHERE task_id=?1 ORDER BY attempt_no DESC LIMIT 1"),
                [task],
                task_attempt_row,
            )
            .optional()?)
    }

    /// The attempt number a native run executed as, if it was recorded.
    pub(crate) fn task_attempt_no_for_run_in(
        c: &Connection,
        task: i64,
        run: i64,
    ) -> Result<Option<i64>> {
        Ok(c
            .query_row(
                "SELECT attempt_no FROM task_attempts WHERE task_id=?1 AND run_id=?2",
                params![task, run],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// How many tasks are in this task's revision chain, counting itself:
    /// 1 for an original task, 2 after one send-back, and so on. This is
    /// what the workflow max_attempts send-back budget counts.
    pub(crate) fn task_revision_depth_in(c: &Connection, mut task: i64) -> Result<i64> {
        let mut depth = 1;
        let mut seen = std::collections::BTreeSet::new();
        while let Some(previous) = Self::task_in(c, task)?.revises_task_id {
            if !seen.insert(previous) {
                return Err(internal(format!(
                    "Task revision chain loops at {}",
                    code(previous)
                )));
            }
            depth += 1;
            task = previous;
        }
        Ok(depth)
    }

    /// Auto tasks that are ready to be given to a new agent session, oldest first.
    pub fn ready_auto_tasks(&self) -> Result<Vec<TaskRow>> {
        let ids: Vec<i64> = {
            let db = self.db();
            let mut st = db.prepare(
                "WITH RECURSIVE closed(id) AS (
                   SELECT id FROM tasks WHERE status IN ('done','cancelled') OR reviewed=1
                   UNION SELECT t.id FROM tasks t JOIN closed p ON t.parent_id=p.id)
                 SELECT t.id FROM tasks t WHERE t.status='open' AND t.owner_session IS NULL AND t.auto=1
                 AND t.id NOT IN (SELECT id FROM closed)
                 AND NOT EXISTS (SELECT 1 FROM task_deps d JOIN tasks x ON x.id=d.depends_on WHERE d.task_id=t.id AND x.status!='done')
                 ORDER BY CASE t.priority WHEN 'p0' THEN 0 WHEN 'p1' THEN 1 WHEN 'p2' THEN 2 ELSE 3 END, t.id",
            )?;
            let rows = st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        ids.into_iter().map(|id| self.task(id)).collect()
    }

    // Explicit reassignment revokes old conversation leases; ordinary manual claims stay flexible.
    pub(crate) fn check_task_assignment_in(c: &Connection, task: &TaskRow, session: &str) -> Result<Option<String>> {
        let epoch: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("task-assignment:{}", task.id)], |r| r.get(0)).optional()?;
        if let Some(epoch) = &epoch {
            let previous: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
                [format!("task-lease:{}:{session}", task.id)], |r| r.get(0)).optional()?;
            if previous.as_ref().is_some_and(|previous| previous != epoch)
                || (task.agent_id.is_some() && Self::session_in(c, session)?.agent_id != task.agent_id)
            {
                return Err(conflict("TASK_REASSIGNED", format!("{} was reassigned; use a fresh conversation of its assigned agent", task.code())));
            }
        }
        Ok(epoch)
    }

    pub(crate) fn record_task_assignment_in(c: &Connection, task: i64, session: &str, epoch: Option<&str>) -> Result<()> {
        c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![format!("task-lease:{task}:{session}"), epoch.unwrap_or("")])?;
        Ok(())
    }

    /// Exclusive ownership; the owner may re-claim.
    #[allow(dead_code)]
    pub fn claim_task(&self, id: i64, session: &str) -> Result<ClaimOutcome> {
        self.claim_task_for_run(id, session, None)
    }

    pub fn claim_task_for_run(&self, id: i64, session: &str, native_run: Option<i64>) -> Result<ClaimOutcome> {
        let out = self.tx(|c| {
            if let Some(run) = native_run {
                Self::check_native_run_in(c, session, run)?;
            }
            let t = Self::task_in(c, id)?;
            let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)", [session], |r| r.get(0))?;
            if exists {
                let s = Self::session_in(c, session)?;
                if s.task_id != Some(id) && s.task_id.map(|bound| Self::task_in(c,bound)).transpose()?.is_some_and(|bound| bound.has_overlay()) {
                    return Err(conflict("QUEUE_BUSY", "A mission-specific profile requires its own bound conversation"));
                }
                if s.task_id != Some(id) && matches!(Self::managed_owner_in(c, session)?,
                    Some(ConversationOwner::Standing { .. } | ConversationOwner::Routine { .. })) {
                    return Err(conflict("QUEUE_BUSY", "A managed conversation cannot claim another queued mission"));
                }
                if Self::is_assistant_session_in(c, &s)? {
                    return Err(Error::new(
                        403,
                        "NOT_ALLOWED",
                        format!(
                            "The assistant {} manages missions for the operator; it cannot own team work.",
                            Self::settings_in(c)?.names().quoted_assistant(),
                        ),
                    ));
                }
                // An admitted call may have waited while the operator stopped its conversation.
                if s.state == "stopped" {
                    return Err(Error::new(410, "SESSION_STOPPED", "The operator stopped this session. End your turn."));
                }
                if t.owner_session.as_deref().is_none_or(|owner| owner == session) {
                    t.check_pickup_profile(c,&s)?;
                    if s.task_id != Some(id) && t.inherited_fields != 0 {
                        if let Some(run) = native_run {
                            let actual: Option<String> = c.query_row("SELECT permissions FROM runs WHERE id=?1",
                                [run],|r|r.get(0))?;
                            if !actual.as_deref().is_some_and(|p| PERMISSIONS.contains(&p) && narrower(p,&s.permissions) == p) {
                                return Err(conflict("QUEUE_BUSY","Native run does not have a compatible permission receipt"));
                            }
                        }
                    }
                    if s.task_id != Some(id) && t.routine.as_ref().is_some_and(|r| r["status"] == "open") {
                        return Err(conflict("QUEUE_BUSY","Routine work requires its own assigned conversation"));
                    }
                }
            } else if t.has_overlay() || t.inherited_fields != 0 {
                return Err(conflict("QUEUE_BUSY","A known compatible conversation is required for this mission"));
            }
            Self::check_task_parent_open_in(c, id)?;
            match (&t.owner_session, t.status.as_str()) {
                (_, "done" | "cancelled") => Err(conflict("TASK_CLOSED", format!("{} is {}", t.code(), t.status))),
                (Some(o), _) if o == session => {
                    let epoch = Self::check_task_assignment_in(c, &t, session)?;
                    Self::record_task_assignment_in(c, id, session, epoch.as_deref())?;
                    Ok(ClaimOutcome::Claimed)
                }
                (Some(o), "active" | "blocked") => {
                    let name: String = c
                        .query_row("SELECT name FROM sessions WHERE id=?1", [o], |r| r.get(0))
                        .unwrap_or_else(|_| o.clone());
                    Ok(ClaimOutcome::HeldBy { session: o.clone(), name, expires_at: None })
                }
                _ => {
                    let epoch = Self::check_task_assignment_in(c, &t, session)?;
                    for d in &t.depends_on {
                        let st: String = c.query_row("SELECT status FROM tasks WHERE id=?1", [d], |r| r.get(0))?;
                        if st != "done" {
                            return Err(conflict("TASK_WAITING", format!("{} waits on {}", t.code(), code(*d))));
                        }
                    }
                    c.execute(
                        "UPDATE tasks SET owner_session=?2, status='active', updated_at=?3 WHERE id=?1",
                        params![id, session, now_ms()],
                    )?;
                    Self::record_task_assignment_in(c, id, session, epoch.as_deref())?;
                    Self::audit_in(c, session, "task.claim", &code(id), "")?;
                    Ok(ClaimOutcome::Claimed)
                }
            }
        })?;
        self.notify();
        Ok(out)
    }

    fn check_owner(t: &TaskRow, actor: Option<&str>) -> Result<()> {
        match (actor, &t.owner_session) {
            (None, _) => Ok(()), // operator
            (Some(a), Some(o)) if a == o => Ok(()),
            (Some(_), None) => Err(conflict(
                "NOT_OWNER",
                format!("{} is not claimed; take it first with krino-take_mission", t.code()),
            )),
            _ => Err(conflict("NOT_OWNER", format!("{} is owned by another session", t.code()))),
        }
    }

    pub fn update_task(&self, id: i64, actor: Option<&str>, note: &str, status: Option<&str>) -> Result<TaskRow> {
        if let Some(s) = status {
            if !matches!(s, "active" | "blocked") {
                return Err(bad("status must be active or blocked"));
            }
        }
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            Self::check_owner(&t, actor)?;
            if matches!(t.status.as_str(), "done" | "cancelled") {
                return Err(conflict("TASK_CLOSED", format!("{} is {}", t.code(), t.status)));
            }
            let status = status.unwrap_or(if t.status == "blocked" { "active" } else { &t.status });
            c.execute(
                "UPDATE tasks SET note=?2, status=?3, updated_at=?4 WHERE id=?1",
                params![id, clip(note, 2000), status, now_ms()],
            )?;
            Self::audit_in(c, actor.unwrap_or("operator"), "task.update", &code(id), note)?;
            if status == "blocked" && t.status != "blocked" {
                Self::fire_watches_for_task_in(c, id, "blocked", now_ms())?;
            }
            Ok(())
        })?;
        self.notify();
        self.task(id)
    }

    #[cfg(test)]
    pub fn complete_task(&self, id: i64, actor: Option<&str>, result: &str) -> Result<TaskRow> {
        self.complete_task_with_outcome(id, actor, result, ReportOutcome::Completed)
    }

    #[cfg(test)]
    pub fn complete_task_with_outcome(&self, id: i64, actor: Option<&str>, result: &str, outcome: ReportOutcome) -> Result<TaskRow> {
        self.report_task(id, actor, result, Some(outcome))
    }

    #[cfg(test)]
    pub(crate) fn report_task(&self, id: i64, actor: Option<&str>, result: &str, outcome: Option<ReportOutcome>) -> Result<TaskRow> {
        self.report_task_with_output(id, actor, result, outcome, None, None)
    }

    /// `refs` and `route` are bounded, inert data for workflow routing and display.
    #[cfg(test)]
    pub(crate) fn report_task_with_output(&self, id: i64, actor: Option<&str>, result: &str, outcome: Option<ReportOutcome>,
        refs: Option<&Value>, route: Option<&str>) -> Result<TaskRow> {
        self.report_task_with_proof(id, actor, result, outcome, refs, route, None)
    }

    /// `proof` is optional `{ref_index, sha256, size_bytes}` metadata for one `file` ref, stored with the accepted
    /// report. No file content is requested, and no path is read or inspected.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn report_task_with_proof(&self, id: i64, actor: Option<&str>, result: &str, outcome: Option<ReportOutcome>,
        refs: Option<&Value>, route: Option<&str>, proof: Option<&Value>) -> Result<TaskRow> {
        if result.trim().is_empty() {
            return Err(bad("result is required"));
        }
        check_step_output(refs, route.map(|r| json!(r)).as_ref())?;
        let proof = proof.map(|p| check_ref_proof(refs, p)).transpose()?;
        let refs = refs.filter(|r| r.as_array().is_some_and(|a| !a.is_empty())).map(Value::to_string);
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            Self::check_owner(&t, actor)?;
            let outcome = match outcome {
                Some(ReportOutcome::Completed) => ReportOutcome::Completed,
                _ if t.status == "blocked" => ReportOutcome::Blocked,
                other => other.unwrap_or(ReportOutcome::Completed),
            };
            let same_output = serde_json::from_str::<Vec<Value>>(refs.as_deref().unwrap_or("[]")).ok().as_ref() == Some(&t.refs)
                && t.route.as_deref() == route;
            let kept: Option<(i64, String, i64)> = c.query_row("SELECT ref_index,sha256,size FROM workflow_ref_proofs WHERE task_id=?1 AND reported_at=?2",
                params![id, t.completed_at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            let same_proof = proof.as_ref().is_none_or(|p| kept.as_ref().is_some_and(|(i, h, n)| *i == p.index as i64 && *h == p.sha256 && *n == p.size as i64));
            if t.status == "cancelled" || t.reviewed || (t.status == "done" && actor.is_some()
                && (t.result.as_deref() != Some(result) || t.outcome.as_deref().unwrap_or("completed") != outcome.as_str()
                    || !same_output || !same_proof)) {
                return Err(conflict("TASK_CLOSED", format!("{} is closed; answer messages without replacing its result, or ask the operator for a follow-up", t.code())));
            }
            if outcome == ReportOutcome::Blocked && proof.is_some() {
                return Err(bad("A blocked report keeps no refs, so it cannot carry a ref proof"));
            }
            if outcome == ReportOutcome::Blocked {
                c.execute(
                    "UPDATE tasks SET status='blocked', outcome='blocked', result=?2, note=?3,
                     completed_at=NULL, updated_at=?4, refs=NULL, route=NULL WHERE id=?1",
                    params![id, clip(result, 20_000), clip(result, 2000), now_ms()],
                )?;
                Self::audit_in(c, actor.unwrap_or("operator"), "task.blocked", &code(id), result)?;
                if t.status != "blocked" {
                    Self::fire_watches_for_task_in(c, id, "blocked", now_ms())?;
                }
                return Ok(());
            }
            if actor.is_some() {
                Self::check_finished_children_in(c, id)?;
            }
            for d in &t.depends_on {
                let st: String = c.query_row("SELECT status FROM tasks WHERE id=?1", [d], |r| r.get(0))?;
                if st != "done" && actor.is_some() {
                    return Err(conflict("TASK_WAITING", format!("{} still waits on {}", t.code(), code(*d))));
                }
            }
            let release = actor.map(|a| Self::task_is_current_in(c, &t, a)).transpose()?.unwrap_or(false);
            let now = now_ms();
            if actor.is_none() || t.status != "done" {
                c.execute(
                    "UPDATE tasks SET status='done', result=?2, completed_at=?3, updated_at=?3,
                     owner_session=COALESCE(owner_session, ?4), outcome=?5, refs=?6, route=?7 WHERE id=?1",
                    params![id, clip(result, 20_000), now, actor, outcome.as_str(), refs, route],
                )?;
                // The reporting session's own live native run holds the attempt this report belongs to; the
                // owner check above already tied the actor to this task. Only that task's open attempt of that
                // session's unfinished run is touched, so nothing is copied across history or sessions.
                if let Some(a) = actor {
                    c.execute(
                        "UPDATE task_attempts SET result=?3 WHERE task_id=?1 AND ended_at IS NULL
                         AND run_id IN (SELECT id FROM runs WHERE session_id=?2 AND ended_at IS NULL)",
                        params![id, a, clip(result, 20_000)],
                    )?;
                }
                if let Some(proof) = &proof {
                    let (Some(owner), Some(step_run)) = (actor, t.workflow_step_run_id) else {
                        return Err(bad("A ref proof can only be attached by the reporting mission of a workflow step"));
                    };
                    let reference = serde_json::from_str::<Vec<Value>>(refs.as_deref().unwrap_or("[]"))?[proof.index].to_string();
                    c.execute("INSERT INTO workflow_ref_proofs(task_id,reported_at,step_run_id,owner_session,assignment_epoch,ref_index,ref_json,sha256,size)
                        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)", params![id, now, step_run, owner, Self::assignment_epoch_in(c, id)?, proof.index as i64,
                        reference, proof.sha256, proof.size as i64])?;
                }
            }
            Self::invalidate_task_pending_in(c, &[id], false)?;
            if let Some(a) = actor.filter(|_| release) {
                c.execute(
                    "UPDATE claims SET released_at=?2 WHERE session_id=?1 AND released_at IS NULL",
                    params![a, now],
                )?;
                if outcome == ReportOutcome::Completed {
                    Self::close_session_sets_in(c, a)?;
                }
            }
            Self::audit_in(c, actor.unwrap_or("operator"), "task.complete", &code(id), result)?;
            if t.status != "done" {
                Self::fire_watches_for_task_in(c, id, "done", now)?;
            }
            Ok(())
        })?;
        self.notify();
        self.task(id)
    }

    pub fn handoff_task(&self, id: i64, actor: Option<&str>, summary: &str, next_action: &str) -> Result<TaskRow> {
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            Self::check_owner(&t, actor)?;
            if matches!(t.status.as_str(), "done" | "cancelled") || t.reviewed {
                return Err(conflict("TASK_CLOSED", format!("{} is {}", t.code(), t.status)));
            }
            let now = now_ms();
            let release = actor.map(|a| Self::task_is_current_in(c, &t, a)).transpose()?.unwrap_or(false);
            let retired = retire_occurrence_in(c, id, "Mission handed off; inspect work so far before explicitly starting it", now)?;
            if retired {
                if let Some(owner) = t.owner_session.as_deref().filter(|_| release) {
                    Self::set_attention_in(c, owner,
                        &format!("{} handed off: {summary}. Next: {next_action}. Explicitly Start or reassign when ready.", code(id)),
                        None, now)?;
                }
            }
            let handoff = json!({"summary": summary, "next_action": next_action, "from": actor, "at": rfc3339(now)});
            c.execute(
                "UPDATE tasks SET status='open', owner_session=NULL, handoff=?2, updated_at=?3 WHERE id=?1",
                params![id, handoff.to_string(), now],
            )?;
            Self::invalidate_task_pending_in(c, &[id], true)?;
            if let Some(parent) = t.parent_id {
                Self::invalidate_task_pending_in(c, &[parent], false)?;
            }
            if let Some(a) = actor.filter(|_| release) {
                c.execute(
                    "UPDATE claims SET released_at=?2 WHERE session_id=?1 AND released_at IS NULL",
                    params![a, now],
                )?;
            }
            Self::audit_in(c, actor.unwrap_or("operator"), "task.handoff", &code(id), summary)?;
            Ok(())
        })?;
        self.notify();
        self.task(id)
    }

    /// Operator actions: cancel, reopen, accept (mark reviewed).
    pub fn task_action(&self, id: i64, action: &str) -> Result<TaskRow> {
        self.task_action_with_close(id, action, |_| SessionClose::Keep)
    }

    pub fn task_action_with_close(&self, id: i64, action: &str, close: impl FnMut(&SessionRow) -> SessionClose) -> Result<TaskRow> {
        self.task_action_with_recovery(id, action, &TaskRecovery::default(), close)
    }

    pub fn task_action_with_recovery(&self, id: i64, action: &str, recovery: &TaskRecovery, close: impl FnMut(&SessionRow) -> SessionClose) -> Result<TaskRow> {
        self.task_action_checked(id, action, recovery, None, close)
    }

    pub fn task_action_with_review(&self, id: i64, action: &str, identity: Option<&str>, close: impl FnMut(&SessionRow) -> SessionClose) -> Result<TaskRow> {
        self.task_action_checked(id, action, &TaskRecovery::default(), identity, close)
    }

    pub(crate) fn task_action_checked(&self, id: i64, action: &str, recovery: &TaskRecovery, identity: Option<&str>, mut close: impl FnMut(&SessionRow) -> SessionClose) -> Result<TaskRow> {
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            if action == "accept" && t.status == "done" { Self::check_workflow_review_in(c,id,identity)?; }
            let now = now_ms();
            let closing = matches!(action, "cancel" | "accept" | "reopen");
            let sessions = if closing {
                Self::task_current_sessions_in(c, id)?.into_iter()
                    .map(|s| Self::current_task_in(c, &s).map(|t| (s, t.map(|t| t.id))))
                    .collect::<Result<Vec<_>>>()?
            } else { vec![] };
            match action {
                "cancel" => {
                    Self::cancel_task_tree_in(c, id, now)?;
                }
                "reopen" => {
                    Self::check_task_recovery_in(c, id)?;
                    Self::retire_mission_grants_in(c,id,now)?;
                    Self::clear_workflow_acceptance_in(c,id)?;
                    recovery.apply_in(c, id, None)?;
                    Self::reopen_acceptance_with_direction_in(c, id, now, recovery.direction.as_deref())?;
                    c.execute(
                        "UPDATE tasks SET status='open', owner_session=NULL, reviewed=0, updated_at=?2 WHERE id=?1",
                        params![id, now],
                    )?;
                    Self::invalidate_task_pending_in(c, &[id], true)?;
                    if let Some(parent) = t.parent_id {
                        Self::invalidate_task_pending_in(c, &[parent], false)?;
                    }
                }
                "accept" => {
                    // Only ordinary reviews and engine-managed steps can use the
                    // compatibility alias. A declared contract needs a new verdict.
                    if t.requires_evidence() {
                        return Err(conflict("EVIDENCE_REQUIRED", "Record a verdict with artifact evidence for every criterion"));
                    }
                    let mut legacy_verdict = false;
                    if t.status == "done" && Self::latest_mission_verdict_in(c, id)?.is_none() {
                        legacy_verdict = true;
                        let per_criterion = Value::Array(
                            Self::declared_criterion_ids(&t)
                                .iter()
                                .map(|criterion_id| {
                                    json!({"criterion_id":criterion_id,"result":"achieved","evidence":[]})
                                })
                                .collect(),
                        );
                        self.record_mission_verdict_in(
                            c,
                            id,
                            &Self::settings_in(c)?.operator_display(),
                            "operator",
                            &per_criterion,
                            "achieved",
                            now,
                            true,
                        )?;
                        Self::audit_in(c, "operator", "task.accept_deprecated", &code(id),
                            "task_action accept is deprecated; record a verdict with POST /api/missions/{id}/verdict instead")?;
                    }
                    Self::accept_task_by_in(c, &t, now, "operator", legacy_verdict)?;
                    Self::accept_workflow_results_in(c,id)?;
                    settle_occurrence_in(c, id, OccurrenceDecision::OperatorAccepted, now)?;
                }
                "start" => {
                    Self::check_task_parent_open_in(c, id)?;
                    Self::clear_operator_work_hold_in(c,"task",&id.to_string())?;
                    if t.status == "blocked" && t.owner_session.is_none() {
                        c.execute(
                            "UPDATE tasks SET status='open' WHERE id=?1 AND EXISTS(
                             SELECT 1 FROM meta WHERE key='task-preparation-failed:'||?1 AND value=?2)",
                            params![id, Self::assignment_epoch_in(c, id)?],
                        )?;
                    }
                    c.execute("DELETE FROM meta WHERE key=?1", [format!("task-preparation-failed:{id}")])?;
                    c.execute("UPDATE tasks SET auto=1, updated_at=?2 WHERE id=?1", params![id, now])?;
                }
                _ => return Err(bad("action must be start, cancel, reopen, accept, follow_up or reassign")),
            }
            if matches!(action, "cancel" | "accept") {
                Self::invalidate_task_pending_in(c, &Self::task_tree_ids_in(c, id)?, true)?;
            }
            for (s, task) in &sessions {
                c.execute("UPDATE claims SET released_at=?2 WHERE session_id=?1 AND released_at IS NULL", params![s.id, now])?;
                c.execute(
                    "UPDATE sessions SET pending_prompt=NULL,pending_kind=NULL,pending_publish=0,pending_parts=NULL,
                     message_wake_scope=NULL,message_wake_decision=NULL
                     WHERE id=?1 AND (?2='cancel' OR pending_kind IN ('agent_message','subtasks'))",
                    params![s.id, action],
                )?;
                let closed = close(s);
                if let SessionClose::Settle { before_start } = closed {
                    Self::settle_session_in(c, s, before_start, now)?;
                    continue;
                }
                if matches!(closed, SessionClose::Keep) {
                    continue;
                }
                Self::close_session_sets_in(c, &s.id)?;
                if s.origin == "launched" {
                    if matches!(closed, SessionClose::StopBeforeStart) {
                        Self::end_unstarted_run_in(c, &s.id)?;
                    }
                    c.execute(
                        "UPDATE sessions SET state='stopped',waiting=NULL,pending_prompt=NULL,pending_kind=NULL,
                         pending_publish=0,pending_parts=NULL,message_wake_scope=NULL,message_wake_decision=NULL,updated_at=?2 WHERE id=?1",
                        params![s.id, now],
                    )?;
                    if let Some(task) = task {
                        Self::unassign_task_in(c, *task, &s.id)?;
                    }
                }
            }
            Self::audit_in(c, "operator", &format!("task.{action}"), &code(id), "")?;
            Ok(())
        })?;
        self.notify();
        self.task(id)
    }

    pub(crate) fn accept_task_in(c: &Connection, t: &TaskRow, now: i64) -> Result<()> {
        Self::accept_task_by_in(c, t, now, "operator", false)
    }

    /// `by` is recorded as who accepted (#91): "operator" for a person, and
    /// "routine" / "workflow" (or a named approver) for automatic settlement.
    pub(crate) fn accept_task_by_in(c: &Connection, t: &TaskRow, now: i64, by: &str, link_verdict: bool) -> Result<()> {
        Self::accept_task_tree_in(c, t, now, false, by, link_verdict, true)
    }

    /// `record_root` is false for a send-back, which settles the work below without
    /// ever recording an acceptance of the task itself.
    fn accept_task_tree_in(c: &Connection, t: &TaskRow, now: i64, with_verdict: bool, by: &str, link_verdict: bool, record_root: bool) -> Result<()> {
        if t.status != "done" {
            return Err(conflict("TASK_NOT_DONE", format!("{} is not done", t.code())));
        }
        Self::check_finished_children_in(c, t.id)?;
        Self::retire_mission_grants_in(c,t.id,now)?;
        let team = Self::task_tree_ids_in(c, t.id)?;
        // Check the whole tree before mutating any reviewed flag, so a
        // caller that records this as a blocked step (workflow settle)
        // does not persist a partial acceptance.
        for child in &team {
            // A parent review and a follow-up must not silently accept another
            // mission's criteria. Reopened missions need a fresh verdict.
            let row = Self::task_in(c, *child)?;
            if !(with_verdict && *child == t.id) && !row.reviewed && row.status != "cancelled" && row.requires_evidence() {
                return Err(conflict("EVIDENCE_REQUIRED", format!("Record a verdict with evidence for {} first", row.code())));
            }
        }
        for child in &team {
            let row = Self::task_in(c, *child)?;
            // #91: remember what was accepted, so a later reopen or new
            // attempt can never overwrite the accepted outcome.
            let root = *child == t.id;
            if row.status == "done" && (!row.reviewed || (with_verdict && root)) {
                if with_verdict && root {
                    // A new verdict on an accepted task supersedes the old row;
                    // the earlier one stays in history.
                    Self::close_open_acceptance_in(c, *child, now, "reaccepted")?;
                }
                if record_root || !root {
                    Self::record_acceptance_in(c, &row, by, root && (with_verdict || link_verdict), now)?;
                }
            }
            // A send-back must not mark the task itself reviewed: the legacy snapshot would read that as an acceptance.
            if record_root || !root {
                c.execute("UPDATE tasks SET reviewed=1, updated_at=?2 WHERE id=?1", params![child, now])?;
            }
        }
        Self::invalidate_task_pending_in(c, &team, true)?;
        Ok(())
    }

    /// Slice 3.7: save a Human Task's output. Only a person task can be
    /// saved this way, and only while it is open — a done or cancelled
    /// task is closed, and a reviewed one is settled. The output is
    /// validated against the step's `output_schema` when the task came
    /// from a workflow, so a mistyped save is rejected before anything
    /// settles. Saving advances the run: the tick's settle pass marks
    /// the awaiting step done and releases its successors.
    pub fn complete_human_task(&self, id: i64, result: &str, now_ms: i64) -> Result<TaskRow> {
        self.complete_human_task_as(id, result, "operator", now_ms)
    }

    /// Save a Human Task's output as a named actor: the audit records
    /// who saved it, and `completed_by` records it on the task. The
    /// store default actor is the generic `operator`, so legacy
    /// callers behave exactly as before.
    pub fn complete_human_task_as(&self, id: i64, result: &str, actor: &str, now_ms: i64) -> Result<TaskRow> {
        let result = result.trim();
        if result.is_empty() {
            return Err(bad("result is required"));
        }
        let result = clip(result, 20_000);
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            if t.owner_kind != "person" {
                return Err(bad(format!(
                    "{} is owned by an agent; only a human task can be saved this way",
                    t.code()
                )));
            }
            if t.status == "cancelled" || t.reviewed || t.status == "done" {
                return Err(conflict("TASK_CLOSED", format!("{} is closed", t.code())));
            }
            if let Some(step_run_id) = t.workflow_step_run_id {
                let (run_id, step_key) = c
                    .query_row(
                        "SELECT run_id,step_key FROM workflow_step_runs WHERE id=?1",
                        [step_run_id],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?
                    .ok_or_else(|| not_found("The human task's workflow step is gone"))?;
                let run = super::workflow_runs::run_in(c, &run_id)?;
                if let Some(step) = super::workflows::find_step(&run.definition.steps, &step_key) {
                    if let Some(schema) = &step.output_schema {
                        let output: Value = serde_json::from_str(&result)
                            .unwrap_or_else(|_| Value::String(result.to_owned()));
                        if let Err(error) = super::workflows::validate_against_schema(&output, schema) {
                            return Err(bad(format!(
                                "Human task output does not satisfy its output_schema: {error}"
                            )));
                        }
                    }
                }
            }
            c.execute(
                "UPDATE tasks SET status='done', result=?2, completed_at=?3, updated_at=?3, completed_by=?4 WHERE id=?1",
                params![id, result, now_ms, actor],
            )?;
            Self::audit_in(c, actor, "task.human_saved", &code(id), &result)?;
            Self::invalidate_task_pending_in(c, &[id], false)?;
            Ok(())
        })?;
        // The run advances on the next pass: the tick settles the
        // awaiting step from the saved task and releases successors.
        // Advancing here (rather than waiting for the tick) keeps the
        // save synchronous for the operator.
        let _ = self.advance_workflow_runs(now_ms);
        self.notify();
        self.task(id)
    }
}

/// Slice 3.8: one immutable Verdict record (ontology p.24). Only a
    /// verdict row moves a mission to achieved; stopping as unachieved
    /// is also a recorded verdict.
    #[derive(Clone, Debug)]
    pub struct MissionVerdictRow {
        pub id: String,
        pub task_id: i64,
        pub evaluator: String,
        pub evaluator_kind: String,
        pub decided_at: i64,
        pub per_criterion: Value,
        pub evidence_artifact_versions: Value,
        pub verdict: String,
    }

    impl MissionVerdictRow {
        pub fn to_json(&self) -> Value {
            json!({"id":self.id,"task_id":self.task_id,"evaluator":self.evaluator,
                "evaluator_kind":self.evaluator_kind,"decided_at":rfc3339(self.decided_at),
                "per_criterion":self.per_criterion,"evidence_artifact_versions":self.evidence_artifact_versions,
                "verdict":self.verdict})
        }
    }

    fn mission_verdict_row(r: &rusqlite::Row) -> rusqlite::Result<MissionVerdictRow> {
        Ok(MissionVerdictRow {
            id: r.get(0)?,
            task_id: r.get(1)?,
            evaluator: r.get(2)?,
            evaluator_kind: r.get(3)?,
            decided_at: r.get(4)?,
            per_criterion: serde_json::from_str(&r.get::<_, String>(5)?).map_err(|e|
                rusqlite::Error::FromSqlConversionFailure(5, rusqlite::types::Type::Text, Box::new(e)))?,
            evidence_artifact_versions: serde_json::from_str(&r.get::<_, String>(6)?).map_err(|e|
                rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(e)))?,
            verdict: r.get(7)?,
        })
    }

impl Store {
    /// Slice 3.8: all verdicts for a mission, oldest first.
    pub fn mission_verdicts(&self, task_id: i64) -> Result<Vec<MissionVerdictRow>> {
        let c = self.db();
        let mut st = c.prepare(
            "SELECT id,task_id,evaluator,evaluator_kind,decided_at,per_criterion,evidence_artifact_versions,verdict
             FROM mission_verdicts WHERE task_id=?1 ORDER BY decided_at,rowid",
        )?;
        let rows: Vec<MissionVerdictRow> = st
            .query_map([task_id], mission_verdict_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Slice 3.8: the latest verdict for a mission, if any. The latest
    /// verdict governs: a later verdict supersedes an earlier one.
    pub fn latest_mission_verdict(&self, task_id: i64) -> Result<Option<MissionVerdictRow>> {
        let c = self.db();
        Self::latest_mission_verdict_in(&c, task_id)
    }

    pub(crate) fn latest_mission_verdict_in(c: &Connection, task_id: i64) -> Result<Option<MissionVerdictRow>> {
        Ok(c
            .query_row(
                "SELECT id,task_id,evaluator,evaluator_kind,decided_at,per_criterion,evidence_artifact_versions,verdict
                 FROM mission_verdicts WHERE task_id=?1 ORDER BY decided_at DESC,rowid DESC LIMIT 1",
                [task_id],
                mission_verdict_row,
            )
            .optional()?)
    }

    /// Slice 3.8: validate declared criteria — an array of
    /// {"id","text"} with unique nonempty ids — and return the
    /// normalized form.
    fn validate_criteria(criteria: &Value) -> Result<Value> {
        if criteria.is_null() {
            return Ok(Value::Array(vec![]));
        }
        let list = criteria
            .as_array()
            .ok_or_else(|| bad("criteria must be an array of {\"id\",\"text\"} objects"))?;
        if list.len() > 50 {
            return Err(bad("criteria must contain at most 50 entries"));
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut out = vec![];
        for entry in list {
            let id = entry
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| bad("every criterion needs a nonempty id"))?;
            let text = entry
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .ok_or_else(|| bad("every criterion needs a nonempty text"))?;
            if id.chars().count() > 100 || id.chars().any(char::is_control) || text.chars().count() > 2000 {
                return Err(bad("Criterion ids must be at most 100 printable characters and text at most 2000 characters"));
            }
            if !ids.insert(id.to_owned()) {
                return Err(bad(format!("duplicate criterion id \"{id}\"")));
            }
            out.push(json!({"id":id,"text":text}));
        }
        Ok(Value::Array(out))
    }

    /// Slice 3.8: the declared criterion ids of a task, in order.
    fn declared_criterion_ids(task: &TaskRow) -> Vec<String> {
        task.criteria
            .as_ref()
            .and_then(|c| c.as_array())
            .map(|list| {
                list.iter()
                    .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Slice 3.8: the agent that did the work never evaluates its own
    /// mission (ontology p.24). Rejects when the evaluator_kind is
    /// assistant and the Assistant executed any task in the tree
    /// (owner session or agent), and whenever the evaluator string
    /// names or ids an agent that executed any task in the tree.
    /// Multi-user: a person likewise never evaluates work they
    /// personally did — when the evaluator is a human (kind
    /// operator) and their identity matches a human task's
    /// `completed_by` or `assigned_to` anywhere in the tree, the
    /// verdict is rejected. Owner and operator evaluators are always
    /// allowed in the single-operator model: the operator never
    /// executes tasks — except a human task they personally saved,
    /// which is exactly what the identity check above catches.
    fn check_verdict_self_evaluation_in(
        c: &Connection,
        task: &TaskRow,
        evaluator: &str,
        evaluator_kind: &str,
    ) -> Result<()> {
        let tree = Self::task_tree_ids_in(c, task.id)?;
        let mut executor_ids: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut executor_names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut human_producers: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut assistant_executed = false;
        let assistant_session: Option<String> = c
            .query_row("SELECT value FROM meta WHERE key='assistant_session'", [], |r| r.get(0))
            .optional()?;
        let assistant_agent: Option<String> = c
            .query_row("SELECT id FROM agents WHERE builtin='assistant'", [], |r| r.get(0))
            .optional()?;
        for id in &tree {
            let t = Self::task_in(c, *id)?;
            if t.owner_kind == "person" {
                for person in [&t.assigned_to, &t.completed_by] {
                    if let Some(person) = person {
                        human_producers.insert(person.to_lowercase());
                    }
                }
            }
            if let Some(owner) = &t.owner_session {
                if assistant_session.as_deref() == Some(owner.as_str()) {
                    assistant_executed = true;
                }
                if let Ok(session) = Self::session_in(c, owner) {
                    if let Some(agent) = session.agent_id {
                        executor_ids.insert(agent);
                    }
                }
            }
            if let Some(agent) = &t.agent_id {
                if assistant_agent.as_deref() == Some(agent.as_str()) {
                    assistant_executed = true;
                }
                executor_ids.insert(agent.clone());
            }
        }
        for id in &executor_ids {
            if let Ok(agent) = Self::agent_in(c, id) {
                executor_names.insert(agent.name);
            }
        }
        if evaluator_kind == "assistant" && assistant_executed {
            return Err(Error::new(
                403,
                "VERDICT_SELF_EVALUATION",
                "The Assistant executed this mission, so the operator evaluates it — the agent that did the work never evaluates its own mission",
            ));
        }
        let evaluator_lower = evaluator.to_lowercase();
        if executor_ids.iter().any(|id| id.to_lowercase() == evaluator_lower)
            || executor_names.iter().any(|name| name.to_lowercase() == evaluator_lower)
        {
            return Err(Error::new(
                403,
                "VERDICT_SELF_EVALUATION",
                "The agent that did the work cannot evaluate its own mission",
            ));
        }
        // Multi-user: a person cannot evaluate work they personally
        // did. The generic `operator` actor and the desk's display
        // name are the same desk operator under two names, so a
        // human task saved by one matches an evaluator named the
        // other.
        if evaluator_kind == "operator" {
            let display = Self::settings_in(c)?.operator_display().to_lowercase();
            let desk_names: std::collections::BTreeSet<&str> =
                ["operator", display.as_str()].into_iter().collect();
            let evaluator_is_desk = desk_names.contains(evaluator_lower.as_str());
            let produced_by_desk = human_producers
                .iter()
                .any(|p| desk_names.contains(p.as_str()));
            if human_producers.contains(&evaluator_lower)
                || (evaluator_is_desk && produced_by_desk)
            {
                return Err(Error::new(
                    403,
                    "VERDICT_SELF_EVALUATION",
                    "A person cannot evaluate work they personally did",
                ));
            }
        }
        Ok(())
    }

    /// Slice 3.8: record a Verdict for a mission. `per_criterion` is
    /// [{"criterion_id","result","evidence":[{"artifact_id","version"}]}];
    /// the stored row keeps results in per_criterion and the pins flat
    /// in evidence_artifact_versions. Legacy reviews only apply to
    /// undeclared missions and engine-managed workflow steps.
    fn record_mission_verdict_in(
        &self,
        c: &Connection,
        task_id: i64,
        evaluator: &str,
        evaluator_kind: &str,
        per_criterion: &Value,
        verdict: &str,
        now_ms: i64,
        legacy: bool,
    ) -> Result<MissionVerdictRow> {
        let evaluator = evaluator.trim();
        if evaluator.is_empty() {
            return Err(bad("evaluator is required"));
        }
        if !matches!(evaluator_kind, "owner" | "assistant" | "operator") {
            return Err(bad("evaluator_kind must be owner, assistant or operator"));
        }
        if !matches!(verdict, "achieved" | "not_achieved") {
            return Err(bad("verdict must be achieved or not_achieved"));
        }
        let task = Self::task_in(c, task_id)?;
        if task.status == "cancelled" {
            return Err(conflict("TASK_CLOSED", format!("{} is closed", task.code())));
        }
        if verdict == "achieved" && (task.status != "done" || task.result.is_none()) {
            return Err(bad(format!(
                "Only a done mission with a saved result can be judged achieved; {} is {}",
                task.code(),
                task.status
            )));
        }
        // The per-criterion results must cover every declared
        // criterion exactly once — a run completing is not evidence,
        // and neither is a verdict that skips a criterion.
        let declared = Self::declared_criterion_ids(&task);
        let entries = per_criterion
            .as_array()
            .ok_or_else(|| bad("per_criterion must be an array"))?;
        let mut seen = std::collections::BTreeSet::new();
        let mut results = vec![];
        let mut evidence = vec![];
        let available = if declared.is_empty() || legacy {
            vec![]
        } else {
            Self::mission_evidence_in(c, &task)?
        };
        // Index available evidence once; per-pin linear scans made a
        // verdict with many pins quadratic in the evidence set.
        let available: std::collections::BTreeSet<(String, String)> = available
            .iter()
            .map(|a| (a.id.clone(), a.version_no.to_string()))
            .collect();
        let mut checked = std::collections::BTreeSet::new();
        for entry in entries {
            let criterion_id = entry
                .get("criterion_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| bad("every per_criterion entry needs a criterion_id"))?;
            if !declared.iter().any(|id| id == criterion_id) {
                return Err(bad(format!(
                    "\"{criterion_id}\" is not a declared criterion of {}",
                    task.code()
                )));
            }
            if !seen.insert(criterion_id.to_owned()) {
                return Err(bad(format!("criterion \"{criterion_id}\" is judged twice")));
            }
            let result = entry
                .get("result")
                .and_then(Value::as_str)
                .ok_or_else(|| bad("every per_criterion entry needs a result"))?;
            if !matches!(result, "achieved" | "not_achieved") {
                return Err(bad("per_criterion result must be achieved or not_achieved"));
            }
            let pins = match entry.get("evidence") {
                None => &[][..],
                Some(Value::Array(pins)) => pins.as_slice(),
                Some(_) => return Err(bad("evidence must be an array of artifact pins")),
            };
            // Bound pins per criterion like the 50-criterion cap, so a
            // verdict payload cannot grow stored evidence without limit.
            if pins.len() > 50 {
                return Err(bad(format!(
                    "evidence for {criterion_id} must contain at most 50 pins"
                )));
            }
            let mut seen_pins = std::collections::BTreeSet::new();
            for pin in pins {
                let artifact_id = pin
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| bad("every evidence pin needs a nonempty artifact_id"))?;
                let version = pin
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| bad("every evidence pin needs a nonempty version"))?;
                if !seen_pins.insert((artifact_id, version)) {
                    continue;
                }
                if !available.contains(&(artifact_id.to_owned(), version.to_owned())) {
                    return Err(bad(format!("Evidence for {criterion_id} must pin a current artifact version belonging to this mission")));
                }
                if checked.insert(artifact_id) {
                    Self::verified_artifact_in(c, &self.root, artifact_id)
                        .map_err(|_| bad(format!("Evidence for {criterion_id} is missing or failed its integrity check")))?;
                }
                evidence.push(json!({"criterion_id":criterion_id,"artifact_id":artifact_id,"version":version}));
            }
            if result == "achieved" && !legacy && pins.is_empty() {
                return Err(bad(format!(
                    "An achieved verdict needs evidence for every criterion; \"{criterion_id}\" has none — a run completing is not evidence"
                )));
            }
            results.push(json!({"criterion_id":criterion_id,"result":result}));
        }
        if seen.len() != declared.len() {
            let missing: Vec<&String> =
                declared.iter().filter(|id| !seen.contains(*id)).collect();
            return Err(bad(format!(
                "per_criterion must cover every declared criterion exactly once; missing: {}",
                missing.iter().map(|id| id.as_str()).collect::<Vec<_>>().join(", ")
            )));
        }
        if verdict == "achieved" && !results.iter().all(|r| r["result"] == "achieved") {
            return Err(bad("An achieved verdict needs every criterion achieved"));
        }
        if verdict == "not_achieved" && !results.iter().any(|r| r["result"] == "not_achieved") {
            return Err(bad("A not_achieved verdict needs at least one criterion not_achieved"));
        }
        Self::check_verdict_self_evaluation_in(c, &task, evaluator, evaluator_kind)?;
        let id = new_uuid();
        let per_criterion_json = serde_json::to_string(&Value::Array(results.clone()))?;
        let evidence_json = serde_json::to_string(&Value::Array(evidence.clone()))?;
        c.execute(
            "INSERT INTO mission_verdicts(id,task_id,evaluator,evaluator_kind,decided_at,per_criterion,evidence_artifact_versions,verdict)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![id, task_id, evaluator, evaluator_kind, now_ms, per_criterion_json, evidence_json, verdict],
        )?;
        Ok(MissionVerdictRow {
            id,
            task_id,
            evaluator: evaluator.to_owned(),
            evaluator_kind: evaluator_kind.to_owned(),
            decided_at: now_ms,
            per_criterion: Value::Array(results),
            evidence_artifact_versions: Value::Array(evidence),
            verdict: verdict.to_owned(),
        })
    }

    /// Slice 3.8: record a Verdict for a mission, then settle what it
    /// settles. An achieved verdict accepts the mission (reviewed, the
    /// workflow acceptance saved, an open routine occurrence settled
    /// as succeeded). A not_achieved verdict settles an open routine
    /// occurrence as failed; when the mission is still in flight it
    /// also stops it — the mission is cancelled with its tree.
    pub fn record_mission_verdict(
        &self,
        task_id: i64,
        evaluator: &str,
        evaluator_kind: &str,
        per_criterion: &Value,
        verdict: &str,
        now_ms: i64,
    ) -> Result<(MissionVerdictRow, TaskRow)> {
        let (row, task) = self.tx(|c| {
            // #91: a legacy acceptance has no snapshot yet; take it before the
            // verdict (which can replace or withdraw it) is inserted.
            Self::snapshot_legacy_acceptance_in(c, task_id)?;
            let row = self.record_mission_verdict_in(
                c,
                task_id,
                evaluator,
                evaluator_kind,
                per_criterion,
                verdict,
                now_ms,
                false,
            )?;
            let task = Self::task_in(c, task_id)?;
            if verdict == "achieved" {
                Self::accept_task_tree_in(c, &task, now_ms, true, evaluator, true, true)?;
                Self::accept_workflow_results_in(c, task_id)?;
                settle_occurrence_in(c, task_id, OccurrenceDecision::VerdictAchieved, now_ms)?;
            } else {
                // #91: a not_achieved verdict withdraws an earlier acceptance;
                // the accepted outcome stays in history.
                if !Self::task_is_accepted_in(c, &task)? {
                    Self::close_open_acceptance_in(c, task_id, now_ms, "not_achieved")?;
                }
                settle_occurrence_in(c, task_id, OccurrenceDecision::VerdictNotAchieved, now_ms)?;
                if task.status != "done" {
                    Self::cancel_task_tree_in(c, task_id, now_ms)?;
                }
            }
            Self::audit_in(
                c,
                evaluator,
                "task.verdict",
                &code(task_id),
                &json!({"verdict":verdict,"evaluator_kind":evaluator_kind,"per_criterion":row.per_criterion})
                    .to_string(),
            )?;
            Ok((row, Self::task_in(c, task_id)?))
        })?;
        self.notify();
        Ok((row, task))
    }

    /// Accept earlier results and queue the follow-up in the same transition.
    pub fn follow_up_task(&self, id: i64, text: &str, can_resume: impl FnOnce(&str) -> Result<()>, close: impl FnMut(&SessionRow) -> SessionClose) -> Result<FollowUp> {
        self.follow_up_task_with_recovery(id, text, &TaskRecovery::default(), can_resume, close)
    }

    pub fn follow_up_task_with_recovery(&self, id: i64, text: &str, recovery: &TaskRecovery,
        can_resume: impl FnOnce(&str) -> Result<()>, mut close: impl FnMut(&SessionRow) -> SessionClose) -> Result<FollowUp> {
        if text.trim().is_empty() {
            return Err(bad("text is required"));
        }
        let names = self.settings()?.names();
        let destination = self.tx(|c| {
            let t = Self::task_in(c, id)?;
            Self::check_task_recovery_in(c, id)?;
            let owner = t.owner_session.as_deref().and_then(|o| Self::session_in(c, o).ok());
            let owner = match owner {
                Some(o) if o.origin == "launched" && !Self::is_assistant_session_in(c, &o)?
                    && Self::current_task_in(c, &o)?.is_some_and(|current| current.id == id) => Some(o),
                _ => None,
            };
            if let Some(o) = &owner {
                if o.state == "running" {
                    return Err(conflict("SESSION_WORKING", "The agent is working; send a message instead"));
                }
                can_resume(&o.id)?;
                Self::explicit_operator_recovery_in(c,&o.id,text)?;
            }
            if let Some(o) = &owner {
                recovery.apply_in(c, id, Some(&o.id))?;
            }
            let t = Self::task_in(c, id)?;
            let now = now_ms();
            Self::clear_workflow_acceptance_in(c,id)?;
            let mut closed = vec![];
            if t.status == "done" {
                let sessions = Self::task_current_sessions_in(c, id)?;
                if !t.requires_evidence() || t.reviewed {
                    // Send back (an owner resumes this same task) settles what is below it as before,
                    // but never records an acceptance of the task itself (#91): a genuine one is
                    // ended as reopened below, and an unaccepted result stays unaccepted.
                    Self::accept_task_tree_in(c, &t, now, false, "operator", false, owner.is_none())?;
                    settle_occurrence_in(c, id, OccurrenceDecision::OperatorAccepted, now)?;
                } else if owner.is_none() {
                    return Err(conflict("EVIDENCE_REQUIRED", "Reassign this mission or record its verdict before opening a separate follow-up"));
                }
                for s in sessions {
                    Self::close_session_sets_in(c, &s.id)?;
                    if s.origin == "launched" && owner.as_ref().is_none_or(|o| o.id != s.id) {
                        c.execute(
                            "UPDATE sessions SET state='stopped',waiting=NULL,pending_prompt=NULL,pending_kind=NULL,
                             pending_publish=0,pending_parts=NULL,message_wake_scope=NULL,message_wake_decision=NULL,updated_at=?2 WHERE id=?1",
                            params![s.id, now],
                        )?;
                        closed.push(s);
                    }
                }
            }
            let destination = match owner {
                Some(o) => {
                    Self::mark_acceptance_reopened_in(c, id, now)?;
                    c.execute(
                        "UPDATE tasks SET status='active', reviewed=0, completed_at=NULL, updated_at=?2 WHERE id=?1",
                        params![id, now],
                    )?;
                    if let Some(parent) = t.parent_id {
                        Self::invalidate_task_pending_in(c, &[parent], false)?;
                    }
                    let prompt = format!(
                        "Follow-up from {} on {}: {text}\n\nDo it, then call krino-report again with the updated result.",
                        names.quoted_operator(),
                        t.code(),
                    );
                    Self::set_operator_pending_in(c, &o.id, "resume", &prompt)?;
                    Self::prioritize_operator_pending_in(c, &o.id)?;
                    c.execute(
                        "UPDATE sessions SET
                         state=CASE WHEN waiting='message_budget' THEN state ELSE 'idle' END,
                         waiting=CASE WHEN waiting='message_budget' THEN waiting ELSE NULL END,
                         nudges=0,updated_at=?2 WHERE id=?1",
                        params![o.id, now],
                    )?;
                    FollowUp::Owner { session_id:o.id,task_id:id }
                }
                None => {
                    let created = Self::create_tasks_in(c, &[NewTask {
                        workspace:t.workspace.clone(), title:format!("Follow-up: {}", first_line(text, 80)),
                        brief:format!("Follow-up on {} \"{}\".\nPrevious result:\n{}\n\nNow: {text}", t.code(), t.title, t.result.clone().unwrap_or_default()),
                        priority:t.priority.clone(), auto:true, tool:t.tool.clone(), model:t.model.clone(), permissions:t.permissions.clone(),
                        stance:t.stance.clone(), extra_addons:t.extra_addons.clone(),
                        inherited_fields:t.inherited_fields, requires_worker_tools:t.requires_worker_tools,
                        created_by:"operator".into(), isolation:t.isolation.clone(), agent_id:t.agent_id.clone(),
                        done_when:t.done_when.clone(), origin:Some("operator".into()), ..Default::default()
                    }])?;
                    recovery.apply_in(c, created[0], None)?;
                    FollowUp::Separate { task_id:created[0] }
                }
            };
            Self::audit_in(c, "operator", "task.follow_up", &code(id), text)?;
            for s in &closed {
                if matches!(close(s), SessionClose::StopBeforeStart) {
                    Self::end_unstarted_run_in(c, &s.id)?;
                }
            }
            Ok(destination)
        })?;
        self.notify();
        Ok(destination)
    }

    /// Give a mission to another agent. It opens again without an owner and keeps the earlier work
    /// in its brief under "Work so far", so a fresh conversation of that agent picks it up from there.
    /// The new agent's own CLI, model and permissions apply.
    pub fn reassign_task(&self, id: i64, agent: &str, note: Option<&str>, actor: &str, stop: impl FnOnce(&SessionRow) -> SessionClose) -> Result<TaskRow> {
        self.reassign_task_with_recovery(id, agent, note, actor, &TaskRecovery::default(), stop)
    }

    pub fn reassign_task_with_recovery(&self, id: i64, agent: &str, note: Option<&str>, actor: &str,
        recovery: &TaskRecovery, stop: impl FnOnce(&SessionRow) -> SessionClose) -> Result<TaskRow> {
        self.tx(|c| {
            let t = Self::task_in(c, id)?;
            Self::check_independent_assignment_in(c, &t)?;
            Self::check_task_recovery_in(c, id)?;
            if t.status == "cancelled" {
                return Err(conflict("TASK_CLOSED", format!("{} is cancelled", t.code())));
            }
            let ag = Self::agent_in(c, agent)?;
            if ag.archived || ag.is_assistant() {
                return Err(bad(format!("{} can't take missions", ag.name)));
            }
            if t.requires_worker_tools {
                Self::runtime_in(c, &ag.tool)?.require_worker_tools()?;
            }
            retire_occurrence_in(c, id, "Mission reassigned; explicitly Start when ready", now_ms())?;
            let retired: bool = c.query_row(
                "WITH RECURSIVE parents(id,parent_id) AS (
                   SELECT id,parent_id FROM tasks WHERE id=?1
                   UNION SELECT t.id,t.parent_id FROM tasks t JOIN parents p ON t.id=p.parent_id)
                 SELECT EXISTS(SELECT 1 FROM routine_runs r JOIN parents p ON p.id=r.task_id)",
                [id], |r| r.get(0))?;
            let mut so_far = vec![];
            if let Some(r) = t.result.as_deref().map(str::trim).filter(|r| !r.is_empty()) {
                so_far.push(format!("Result so far:\n{r}"));
            } else if let Some(n) = t.note.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                so_far.push(format!("Last progress note: {n}"));
            }
            if let Some(n) = note.map(str::trim).filter(|n| !n.is_empty()) {
                so_far.push(format!("Note from the operator: {n}"));
            }
            let brief = if so_far.is_empty() {
                t.brief.clone()
            } else {
                format!("{}\n\n## Work so far (before this mission was reassigned)\n{}", t.brief.trim_end(), so_far.join("\n\n"))
            };
            let owner = t.owner_session.as_deref().and_then(|o| Self::session_in(c, o).ok());
            let owner = match owner {
                Some(owner) if owner.origin == "launched" && Self::current_task_in(c, &owner)?.is_some_and(|current| current.id == id) => {
                    c.execute(
                        "UPDATE sessions SET state='stopped',waiting=NULL,pending_prompt=NULL,pending_kind=NULL,pending_publish=0,
                         pending_parts=NULL,message_wake_scope=NULL,message_wake_decision=NULL,updated_at=?2 WHERE id=?1",
                        params![owner.id, now_ms()],
                    )?;
                    Self::audit_in(c, actor, "session.stop", &owner.id, "mission reassigned")?;
                    Some(owner)
                }
                _ => None,
            };
            let epoch: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
                [format!("task-assignment:{id}")], |r| r.get(0)).optional()?;
            if let Some(previous) = t.owner_session.as_deref() {
                Self::record_task_assignment_in(c, id, previous, epoch.as_deref())?;
            }
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("task-assignment:{id}"), new_uuid()])?;
            Self::mark_acceptance_reopened_in(c, id, now_ms())?;
            c.execute(
                "UPDATE tasks SET status='open', owner_session=NULL, agent_id=?2, brief=?3, result=NULL, outcome=NULL, refs=NULL, route=NULL, note=NULL, reviewed=0,
                   completed_at=NULL, auto=1, tool=NULL, model=NULL, permissions=NULL, updated_at=?4 WHERE id=?1",
                params![id, ag.id, brief, now_ms()],
            )?;
            if retired {
                c.execute("UPDATE tasks SET auto=0 WHERE id=?1", [id])?;
            }
            recovery.apply_in(c, id, None)?;
            Self::audit_in(c, actor, "task.reassign", &code(id), &ag.id)?;
            Self::invalidate_task_pending_in(c, &[id], true)?;
            if let Some(parent) = t.parent_id {
                Self::invalidate_task_pending_in(c, &[parent], false)?;
            }
            if let Some(owner) = owner {
                if matches!(stop(&owner), SessionClose::StopBeforeStart) {
                    Self::end_unstarted_run_in(c, &owner.id)?;
                }
            }
            Ok(())
        })?;
        self.notify();
        self.task(id)
    }

    /// Return a task to the board without an owner and without automatic dispatch (operator stopped
    /// its agent). Only the session that owns it gives it up: a task that moved on stays with its owner.
    pub fn unassign_task(&self, id: i64, session: &str) -> Result<()> {
        self.tx(|c| Self::unassign_task_in(c, id, session))?;
        self.notify();
        Ok(())
    }

    pub(crate) fn unassign_task_in(c: &Connection, id: i64, session: &str) -> Result<()> {
        let n = c.execute(
            "UPDATE tasks SET status='open', owner_session=NULL, auto=0, updated_at=?2
             WHERE id=?1 AND status IN ('open','active','blocked') AND owner_session=?3",
            params![id, now_ms(), session],
        )?;
        if n > 0 {
            Self::audit_in(c, "operator", "task.unassign", &code(id), "")?;
        }
        Ok(())
    }

    /// Keep a completed mission's context until this conversation takes newer work.
    pub fn current_task(&self, session: &SessionRow) -> Result<Option<TaskRow>> {
        let db = self.db();
        Self::current_task_in(&db, session)
    }

    pub fn call_task(&self, session: &SessionRow, native_run: Option<i64>, explicit: Option<i64>) -> Result<Option<TaskRow>> {
        Self::call_task_in(&self.db(), session, native_run, explicit)
    }

    pub(crate) fn call_task_in(c: &Connection, session: &SessionRow, native_run: Option<i64>, explicit: Option<i64>) -> Result<Option<TaskRow>> {
        if let Some(id) = explicit {
            let task = Self::task_in(c, id)?;
            Self::check_owner(&task, Some(&session.id))?;
            return Ok(Some(task));
        }
        if let Some(run) = native_run {
            let task: Option<i64> = c.query_row("SELECT task_id FROM runs WHERE id=?1 AND session_id=?2",
                params![run, session.id], |r| r.get(0)).optional()?
                .ok_or_else(|| conflict("RUN_CHANGED", "This receipt does not belong to this conversation"))?;
            if let Some(id) = task {
                return Self::task_in(c, id).map(Some);
            }
            // M2 manual/wired callers can take work during a taskless native turn.
            // A null receipt cannot authorize a later managed binding.
            if session.task_id.is_some() {
                return Ok(None);
            }
        }
        Self::current_task_in(c, session)
    }

    pub(crate) fn current_task_in(c: &Connection, session: &SessionRow) -> Result<Option<TaskRow>> {
        let id = match session.task_id {
            Some(id) => Some(id),
            None => c.query_row(
                "SELECT id FROM tasks WHERE owner_session=?1
                 ORDER BY CASE WHEN reviewed=1 OR status='cancelled' THEN 2
                   WHEN status IN ('active','blocked') THEN 0 ELSE 1 END,updated_at DESC,id DESC LIMIT 1",
                [&session.id],
                |r| r.get(0),
            ).optional()?,
        };
        id.map(|i| Self::task_in(c, i)).transpose()
    }

    fn task_is_current_in(c: &Connection, t: &TaskRow, session: &str) -> Result<bool> {
        let bound: Option<i64> = c.query_row("SELECT task_id FROM sessions WHERE id=?1", [session], |r| r.get(0)).optional()?.flatten();
        let current: Option<i64> = match bound {
            Some(id) => Some(id),
            None => c.query_row(
                "SELECT id FROM tasks WHERE owner_session=?1
                 ORDER BY CASE WHEN reviewed=1 OR status='cancelled' THEN 2
                   WHEN status IN ('active','blocked') THEN 0 ELSE 1 END,updated_at DESC,id DESC LIMIT 1",
                [session], |r| r.get(0),
            ).optional()?,
        };
        Ok(current == Some(t.id))
    }

    /// A mission's project stays the same when its execution folder is an isolated worktree.
    pub fn session_project(&self, session: &SessionRow) -> Result<(i64, String)> {
        Ok(self.current_task(session)?.map(|t| (t.workspace_id, t.workspace))
            .unwrap_or_else(|| (session.workspace_id, session.workspace.clone())))
    }

    // ---- claims ----------------------------------------------------------

    pub fn claim_scope(&self, workspace_id: i64, scope: &str, session: &str, minutes: i64) -> Result<ClaimOutcome> {
        let scope = scope.trim();
        if scope.is_empty() {
            return Err(bad("scope is required"));
        }
        let minutes = minutes.clamp(1, 24 * 60);
        let out = self.tx(|c| {
            let now = now_ms();
            let mut st = c.prepare(
                "SELECT c.id,c.scope,c.session_id,c.expires_at,COALESCE(s.name,c.session_id) FROM claims c LEFT JOIN sessions s ON s.id=c.session_id
                 WHERE c.workspace_id=?1 AND c.released_at IS NULL AND c.expires_at>?2",
            )?;
            let active = st
                .query_map(params![workspace_id, now], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?, r.get::<_, String>(4)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (_, s, holder, exp, name) in &active {
                if holder != session && scopes_overlap(s, scope) {
                    return Ok(ClaimOutcome::HeldBy { session: holder.clone(), name: name.clone(), expires_at: Some(*exp) });
                }
            }
            let expires = now + minutes * 60_000;
            if let Some((id, ..)) = active.iter().find(|(_, s, h, ..)| h == session && norm_scope(s) == norm_scope(scope)) {
                c.execute("UPDATE claims SET expires_at=?2 WHERE id=?1", params![id, expires])?;
            } else {
                c.execute(
                    "INSERT INTO claims(workspace_id,scope,session_id,created_at,expires_at) VALUES(?1,?2,?3,?4,?5)",
                    params![workspace_id, scope, session, now, expires],
                )?;
                Self::audit_in(c, session, "claim", scope, &format!("{minutes} min"))?;
            }
            Ok(ClaimOutcome::Claimed)
        })?;
        Ok(out)
    }

    pub fn release_scope(&self, session: &str, scope: Option<&str>) -> Result<usize> {
        let db = self.db();
        let now = now_ms();
        let n = match scope {
            Some(s) => {
                let mut st = db.prepare("SELECT id,scope FROM claims WHERE session_id=?1 AND released_at IS NULL")?;
                let ids: Vec<i64> = st
                    .query_map([session], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                    .filter_map(|r| r.ok())
                    .filter(|(_, sc)| norm_scope(sc) == norm_scope(s))
                    .map(|(id, _)| id)
                    .collect();
                for id in &ids {
                    db.execute("UPDATE claims SET released_at=?2 WHERE id=?1", params![id, now])?;
                }
                ids.len()
            }
            None => db.execute(
                "UPDATE claims SET released_at=?2 WHERE session_id=?1 AND released_at IS NULL",
                params![session, now],
            )?,
        };
        Ok(n)
    }

    pub fn active_claims(&self, workspace_id: i64) -> Result<Vec<Value>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT c.scope,c.session_id,COALESCE(s.name,c.session_id),c.expires_at FROM claims c LEFT JOIN sessions s ON s.id=c.session_id
             WHERE c.workspace_id=?1 AND c.released_at IS NULL AND c.expires_at>?2 ORDER BY c.id",
        )?;
        let rows = st
            .query_map(params![workspace_id, now_ms()], |r| {
                Ok(json!({"scope": r.get::<_, String>(0)?, "session": r.get::<_, String>(1)?,
                    "session_name": r.get::<_, String>(2)?, "expires_at": rfc3339(r.get::<_, i64>(3)?)}))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    fn nt(dir: &std::path::Path, title: &str, deps: Vec<DepRef>) -> NewTask {
        NewTask {
            workspace: dir.to_string_lossy().to_string(),
            title: title.into(),
            brief: String::new(),
            priority: "p2".into(),
            parent_id: None,
            auto: true,
            tool: None,
            model: None,
            permissions: None,
            depends_on: deps,
            created_by: "operator".into(),
            isolation: None,
            ..Default::default()
        }
    }

    #[test]
    fn m4_outcome_blocked_turn_has_one_actionable_card_and_no_nudge() {
        for kind in ["start", "interactive"] {
            let (s, d) = test_store();
            let task = s.create_tasks(vec![nt(d.path(), "Needs access", vec![])]).unwrap()[0].id;
            let owner = s.create_session(NewSession {
                name:"Worker".into(), workspace:d.path().to_string_lossy().into(), origin:"launched",
                tool:"copilot".into(), permissions:"guarded".into(), task_id:Some(task), ..Default::default()
            }).unwrap();
            s.claim_task(task, &owner.id).unwrap();
            s.take_pending(&owner.id).unwrap();
            let run = s.start_run(&owner.id, kind, "Work", "guarded", "", None).unwrap();
            s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
            s.update_task(task, Some(&owner.id), "Need dir", Some("blocked")).unwrap();
            let finished = s.finish_run(run, Some(0), "ok", |_, _| panic!("must not nudge past a blocker")).unwrap();
            assert_eq!(finished.state, "needs_you", "{kind}");
            assert_eq!(finished.waiting.as_deref(), Some("blocked"), "{kind}");
            assert!(s.peek_pending(&owner.id).unwrap().is_none());
            let desk = s.desk().unwrap();
            let cards = desk["needs_you"].as_array().unwrap();
            assert_eq!(cards.len(), 1, "{desk}");
            assert_eq!(cards[0]["kind"], "blocked_mission");
            assert_eq!(cards[0]["task_id"], task);
            assert_eq!(cards[0]["session_id"], owner.id);
            assert_eq!(cards[0]["reason"], "Need dir");
            assert_eq!(cards[0]["suggested_actions"], json!(["answer", "grant_dir", "reassign", "open_terminal", "cancel"]));
        }
    }

    #[test]
    fn m4_outcome_blocked_preserves_holds_claims_and_unfinished_children() {
        let (s, d) = test_store();
        let task = s.create_tasks(vec![nt(d.path(), "Lead", vec![])]).unwrap()[0].id;
        let owner = s.create_session(NewSession {
            name:"Worker".into(), workspace:d.path().to_string_lossy().into(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), task_id:Some(task), ..Default::default()
        }).unwrap();
        s.claim_task(task, &owner.id).unwrap();
        let child = s.create_tasks(vec![NewTask {
            parent_id:Some(task), ..nt(d.path(), "Child", vec![])
        }]).unwrap()[0].id;
        s.claim_scope(owner.workspace_id, "workspace", &owner.id, 30).unwrap();
        s.publish_questions(&owner.id, &json!({"title":"Access", "questions":[{"id":"access","headline":"Grant access?"}]})).unwrap();
        let blocked = s.complete_task_with_outcome(task, Some(&owner.id), "Need access", ReportOutcome::Blocked).unwrap();
        assert_eq!(blocked.status, "blocked");
        assert_eq!(blocked.outcome.as_deref(), Some("blocked"));
        assert_eq!(s.session_waiting_set(&owner.id).unwrap().unwrap().state, "open");
        assert!(matches!(s.claim_scope(owner.workspace_id, "workspace", "other", 30).unwrap(), ClaimOutcome::HeldBy { .. }));
        assert_eq!(s.complete_task_with_outcome(task, Some("other"), "No", ReportOutcome::Blocked).unwrap_err().code, "NOT_OWNER");
        assert_eq!(s.complete_task_with_outcome(task, Some(&owner.id), "Done", ReportOutcome::Completed).unwrap_err().code, "TASK_WAITING");
        assert_eq!(s.task(child).unwrap().status, "open");
        s.task_action(task, "cancel").unwrap();
        assert_eq!(s.complete_task_with_outcome(task, Some(&owner.id), "Late", ReportOutcome::Blocked).unwrap_err().code, "TASK_CLOSED");
    }

    #[test]
    fn m4_outcome_historical_blocker_does_not_hide_current_stalled_mission() {
        let (s, d) = test_store();
        let made = s.create_tasks(vec![nt(d.path(), "Blocked A", vec![]), nt(d.path(), "Active B", vec![])]).unwrap();
        let owner = s.create_session(NewSession {
            name:"Manual worker".into(), workspace:d.path().to_string_lossy().into(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), ..Default::default()
        }).unwrap();
        s.claim_task(made[0].id, &owner.id).unwrap();
        s.complete_task_with_outcome(made[0].id, Some(&owner.id), "Need access", ReportOutcome::Blocked).unwrap();
        s.claim_task(made[1].id, &owner.id).unwrap();
        assert_eq!(s.current_task(&s.session(&owner.id).unwrap()).unwrap().unwrap().id, made[1].id);
        s.db().execute("UPDATE sessions SET state='needs_you',waiting='ended' WHERE id=?1", [&owner.id]).unwrap();
        let desk = s.desk().unwrap();
        let cards = desk["needs_you"].as_array().unwrap();
        assert!(cards.iter().any(|c| c["kind"] == "blocked_mission" && c["task_id"] == made[0].id));
        assert!(cards.iter().any(|c| c["kind"] == "stalled" && c["session_id"] == owner.id), "{desk}");
    }

    #[test]
    fn m4_outcome_legacy_complete_records_completed_evidence() {
        let (s, d) = test_store();
        let task = s.create_tasks(vec![nt(d.path(), "Work", vec![])]).unwrap()[0].id;
        s.update_task(task, None, "Blocked", Some("blocked")).unwrap();
        assert!(s.complete_task(task, None, " \n ").is_err());
        assert_eq!(s.task(task).unwrap().status, "blocked");
        let done = s.complete_task(task, None, "All tests pass").unwrap();
        assert_eq!(done.status, "done");
        assert_eq!(s.task_json(&done).unwrap()["outcome"], "completed");
    }

    #[test]
    fn m4_reassign_clears_current_outcome_and_preserves_history() {
        for outcome in [ReportOutcome::Blocked, ReportOutcome::Partial, ReportOutcome::Completed] {
            let (s, d) = test_store();
            s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
            let def = s.create_workflow(&json!({"name":"Reassignment","definition":{"steps":[
                {"key":"work","kind":"mission","agent":"writer","title":"Work",
                 "brief":"Original brief","done_when":"Verified"},
                {"key":"review","kind":"gate","prompt":"Review fresh work","depends_on":["work"],"send_back_targets":[]},
                {"key":"dependent","kind":"mission","agent":"coder","title":"Dependent",
                 "brief":"Use reviewed work","done_when":"Verified","depends_on":["review"]}
            ]}}), 0).unwrap();
            let workflow = s.start_workflow_run(&def.id, d.path().to_str().unwrap(), &json!({}), "reassign", 10).unwrap();
            let step = |key: &str| {
                s.workflow_run(&workflow.id).unwrap()["steps"].as_array().unwrap().iter()
                    .find(|v| v["step_key"] == key).unwrap().clone()
            };
            let task = step("work")["task_id"].as_i64().unwrap();
            let accept = || {
                let review = Store::task_review_in(&s.db(),task).unwrap();
                s.task_action_with_review(task,"accept",review["review_identity"].as_str(),|_|SessionClose::Keep)
            };
            let native = || {
                let candidate = s.dispatch_candidate(task).unwrap().unwrap();
                let owner = s.bind_queued_task(&candidate, |_, _| "Work".into()).unwrap();
                let pending = s.peek_pending(&owner.id).unwrap().unwrap();
                let receipt = s.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                s.activate_run(&owner.id, receipt, false, || Ok(())).unwrap();
                (owner, receipt)
            };
            let (old, receipt) = native();
            let result = format!("Prior {} report evidence", outcome.as_str());
            s.complete_task_with_outcome(task, Some(&old.id), &result, outcome).unwrap();
            s.finish_run(receipt, Some(0), "ok", |_, _| String::new()).unwrap();
            if outcome != ReportOutcome::Blocked {
                accept().unwrap();
            }
            let old_epoch = Store::assignment_epoch_in(&s.db(), task).unwrap();
            let reassigned = s.reassign_task_with_recovery(task, "coder", Some("Finish with fresh review"),
                "operator", &TaskRecovery::default(), |_| SessionClose::Keep).unwrap();
            assert_eq!(reassigned.status, "open");
            assert_eq!(reassigned.outcome, None, "stale {} outcome survived reassignment", outcome.as_str());
            assert!(reassigned.owner_session.is_none());
            assert!(reassigned.result.is_none());
            assert!(reassigned.note.is_none());
            assert!(reassigned.completed_at.is_none());
            assert!(!reassigned.reviewed);
            assert!(reassigned.brief.contains("Original brief"));
            assert!(reassigned.brief.contains("## Work so far (before this mission was reassigned)"));
            assert!(reassigned.brief.contains(&format!("Result so far:\n{result}")));
            assert!(reassigned.brief.contains("Note from the operator: Finish with fresh review"));
            let lease: String = s.db().query_row("SELECT value FROM meta WHERE key=?1",
                [format!("task-lease:{task}:{}", old.id)], |r| r.get(0)).unwrap();
            assert_eq!(lease, old_epoch);
            assert_ne!(Store::assignment_epoch_in(&s.db(), task).unwrap(), old_epoch);
            let claims: i64 = s.db().query_row("SELECT COUNT(*) FROM audit WHERE action='task.claim' AND actor=?1 AND subject=?2",
                params![old.id, code(task)], |r| r.get(0)).unwrap();
            assert_eq!(claims, 1, "the previous assignment must remain in the audit history");
            assert_eq!(s.complete_task(task, Some(&old.id), "Stale report").unwrap_err().code, "NOT_OWNER");
            assert_eq!(Store::check_task_assignment_in(&s.db(), &reassigned, &old.id).unwrap_err().code, "TASK_REASSIGNED");
            assert_eq!(s.task_action(task, "accept").unwrap_err().code, "TASK_NOT_DONE");
            s.advance_workflow_runs(20).unwrap();
            assert_ne!(step("review")["status"], "gate");
            assert!(step("dependent")["task_id"].is_null());

            let (fresh, fresh_receipt) = native();
            assert_ne!(fresh.id, old.id);
            assert_eq!(s.complete_task(task, Some(&old.id), "Late old report").unwrap_err().code, "NOT_OWNER");
            assert_eq!(s.task_action(task, "accept").unwrap_err().code, "TASK_NOT_DONE");
            s.complete_task_with_outcome(task, Some(&fresh.id), "Fresh partial evidence", ReportOutcome::Partial).unwrap();
            s.advance_workflow_runs(30).unwrap();
            assert_ne!(step("review")["status"], "gate", "a live fresh native attempt must hold review");
            assert!(step("dependent")["task_id"].is_null());
            if outcome == ReportOutcome::Blocked {
                assert_eq!(accept().unwrap_err().code,"QUEUE_BUSY");
                s.advance_workflow_runs(35).unwrap();
                assert_ne!(step("review")["status"], "gate", "even fresh acceptance must not waive native settlement");
                assert!(step("dependent")["task_id"].is_null());
            }
            s.finish_run(fresh_receipt, Some(0), "ok", |_, _| String::new()).unwrap();
            s.advance_workflow_runs(40).unwrap();
            assert_ne!(step("review")["status"], "gate", "old acceptance must not cover the fresh report");
            accept().unwrap();
            assert!(step("dependent")["task_id"].is_null());
            s.advance_workflow_runs(50).unwrap();
            assert_eq!(step("review")["status"], "gate");
            assert!(step("dependent")["task_id"].is_null());
            let decision = step("review")["decision_id"].as_str().unwrap().to_owned();
            s.decide_workflow_gate(&workflow.id, "review", &decision,
                GateAction::Approve { route: None, note: None }, 60).unwrap();
            let dependent = step("dependent")["task_id"].as_i64().unwrap();
            assert!(s.dispatch_candidate(dependent).unwrap().is_some());
            assert_eq!(s.task(task).unwrap().result.as_deref(), Some("Fresh partial evidence"));
            assert!(s.verify_audit().unwrap().is_ok());
        }
    }

    #[test]
    fn readiness_follows_dependencies() {
        let (s, d) = test_store();
        let made = s
            .create_tasks(vec![nt(d.path(), "A", vec![]), nt(d.path(), "B", vec![DepRef::Index(1)])])
            .unwrap();
        let (a, b) = (made[0].id, made[1].id);
        assert_eq!(s.task(b).unwrap().depends_on, vec![a]);
        let ready: Vec<i64> = s.ready_auto_tasks().unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ready, vec![a]);
        assert!(matches!(s.claim_task(b, "x"), Err(e) if e.code == "TASK_WAITING"));
        s.complete_task(a, None, "done A").unwrap();
        let ready: Vec<i64> = s.ready_auto_tasks().unwrap().iter().map(|t| t.id).collect();
        assert_eq!(ready, vec![b]);
    }

    #[test]
    fn claims_are_exclusive() {
        let (s, d) = test_store();
        let t = s.create_tasks(vec![nt(d.path(), "A", vec![])]).unwrap()[0].id;
        assert!(matches!(s.claim_task(t, "s1").unwrap(), ClaimOutcome::Claimed));
        assert!(matches!(s.claim_task(t, "s1").unwrap(), ClaimOutcome::Claimed));
        assert!(matches!(s.claim_task(t, "s2").unwrap(), ClaimOutcome::HeldBy { .. }));
        assert!(s.complete_task(t, Some("s2"), "nope").is_err());
        let ws = s.workspace_id(&d.path().to_string_lossy()).unwrap();
        assert!(matches!(s.claim_scope(ws, "src/", "s1", 30).unwrap(), ClaimOutcome::Claimed));
        assert!(matches!(s.claim_scope(ws, "src/store/mod.rs", "s2", 30).unwrap(), ClaimOutcome::HeldBy { .. }));
        assert!(matches!(s.claim_scope(ws, "docs", "s2", 30).unwrap(), ClaimOutcome::Claimed));
        assert!(matches!(s.claim_scope(ws, "workspace", "s2", 30).unwrap(), ClaimOutcome::HeldBy { .. }));
        assert_eq!(s.release_scope("s1", Some("src")).unwrap(), 1);
        assert!(matches!(s.claim_scope(ws, "src/store/mod.rs", "s2", 30).unwrap(), ClaimOutcome::Claimed));
    }

    #[test]
    fn handoff_returns_task_to_open() {
        let (s, d) = test_store();
        let t = s.create_tasks(vec![nt(d.path(), "A", vec![])]).unwrap()[0].id;
        assert_eq!(s.complete_task(t, Some("s1"), "skipped the claim").unwrap_err().code, "NOT_OWNER");
        s.claim_task(t, "s1").unwrap();
        let h = s.handoff_task(t, Some("s1"), "half done", "finish tests").unwrap();
        assert_eq!(h.status, "open");
        assert!(h.owner_session.is_none());
        assert!(matches!(s.claim_task(t, "s2").unwrap(), ClaimOutcome::Claimed));
    }

    #[test]
    fn a_lead_cannot_report_while_a_child_is_unfinished() {
        let (s, d) = test_store();
        let parent = s.create_tasks(vec![nt(d.path(), "Lead", vec![])]).unwrap()[0].id;
        s.claim_task(parent, "lead").unwrap();
        let child = s.create_tasks(vec![NewTask {
            parent_id: Some(parent), ..nt(d.path(), "Research", vec![])
        }]).unwrap()[0].id;
        assert_eq!(s.complete_task(parent, Some("lead"), "Too soon").unwrap_err().code, "TASK_WAITING");
        s.complete_task(child, None, "Evidence").unwrap();
        assert_eq!(s.complete_task(parent, Some("lead"), "Combined").unwrap().status, "done");
    }

    #[test]
    fn accepting_a_finished_team_reviews_every_descendant() {
        let (s, d) = test_store();
        let parent = s.create_tasks(vec![nt(d.path(), "Lead", vec![])]).unwrap()[0].id;
        let child = s.create_tasks(vec![NewTask {
            parent_id: Some(parent), ..nt(d.path(), "Research", vec![])
        }]).unwrap()[0].id;
        let grandchild = s.create_tasks(vec![NewTask {
            parent_id: Some(child), ..nt(d.path(), "Source", vec![])
        }]).unwrap()[0].id;
        s.complete_task(parent, None, "Operator override").unwrap();
        assert_eq!(s.task_action(parent, "accept").unwrap_err().code, "TASK_WAITING");
        assert!(!s.task(parent).unwrap().reviewed);
        s.complete_task(grandchild, None, "Source").unwrap();
        s.complete_task(child, None, "Evidence").unwrap();
        s.task_action(parent, "accept").unwrap();
        for id in [parent, child, grandchild] {
            assert!(s.task(id).unwrap().reviewed, "{} wasn't reviewed with its team", code(id));
        }
    }

    #[test]
    fn cancellation_closes_the_whole_team_and_refuses_late_work() {
        let (s, d) = test_store();
        let parent = s.create_tasks(vec![nt(d.path(), "Lead", vec![])]).unwrap()[0].id;
        let child = s.create_tasks(vec![NewTask {
            parent_id: Some(parent), ..nt(d.path(), "Research", vec![])
        }]).unwrap()[0].id;
        let grandchild = s.create_tasks(vec![NewTask {
            parent_id: Some(child), ..nt(d.path(), "Source", vec![])
        }]).unwrap()[0].id;
        s.claim_task(child, "researcher").unwrap();
        s.task_action(parent, "cancel").unwrap();
        assert_eq!(s.task(child).unwrap().status, "cancelled");
        assert_eq!(s.task(grandchild).unwrap().status, "cancelled");
        assert!(s.ready_auto_tasks().unwrap().is_empty());
        assert!(matches!(s.claim_task(child, "researcher"), Err(e) if e.code == "TASK_CLOSED"));
        assert_eq!(s.handoff_task(child, Some("researcher"), "Late", "Continue").unwrap_err().code, "TASK_CLOSED");
        assert_eq!(s.create_tasks(vec![NewTask {
            parent_id: Some(parent), ..nt(d.path(), "Late child", vec![])
        }]).unwrap_err().code, "TASK_CLOSED");
    }

    #[test]
    fn reporting_again_does_not_replace_an_existing_result() {
        let (s, d) = test_store();
        let task = s.create_tasks(vec![nt(d.path(), "Research", vec![])]).unwrap()[0].id;
        s.claim_task(task, "researcher").unwrap();
        s.complete_task(task, Some("researcher"), "Original evidence").unwrap();
        assert_eq!(s.complete_task(task, Some("researcher"), "A message reply").unwrap_err().code, "TASK_CLOSED");
        assert_eq!(s.task(task).unwrap().result.as_deref(), Some("Original evidence"));
    }

    #[test]
    fn overlap_rules() {
        assert!(scopes_overlap("src", "src/a.rs"));
        assert!(scopes_overlap("SRC\\a", "src/a/**"));
        assert!(!scopes_overlap("src", "srcx"));
        assert!(scopes_overlap("workspace", "anything"));
    }

    /// Slice 3.3: a transient failure opens a new attempt row for the
    /// SAME task — it never creates a task. Feedback-driven rework is the
    /// opposite: a new task linked by revises_task_id.
    #[test]
    fn transient_failure_opens_a_new_attempt_of_the_same_task() {
        let (s, d) = test_store();
        let task = s.create_tasks(vec![nt(d.path(), "Work", vec![])]).unwrap()[0].id;
        // The db guard must not be held across store calls: it is the
        // same Mutex those calls lock.
        let attempts = {
            let db = s.db();
            assert_eq!(Store::task_attempt_count_in(&db, task).unwrap(), 0);
            assert_eq!(Store::open_task_attempt_in(&db, task, None, 10).unwrap(), 1);
            assert!(Store::close_task_attempt_in(&db, task, 20, None, Some("timed out"), "failed").unwrap());
            assert_eq!(Store::open_task_attempt_in(&db, task, None, 30).unwrap(), 2);
            let attempts = Store::task_attempts_in(&db, task).unwrap();
            assert_eq!(Store::latest_task_attempt_in(&db, task).unwrap().unwrap().attempt_no, 2);
            attempts
        };
        assert_eq!(s.tasks().unwrap().len(), 1, "a retry must not create a task");
        assert!(attempts[1].id > attempts[0].id);
        assert_eq!(
            (
                attempts[0].attempt_no,
                attempts[0].task_id,
                attempts[0].run_id,
                attempts[0].started_at,
                attempts[0].result.as_deref(),
                attempts[0].error.as_deref(),
                attempts[0].status.as_str(),
                attempts[0].ended_at
            ),
            (1, task, None, 10, None, Some("timed out"), "failed", Some(20))
        );
        assert_eq!(
            (
                attempts[1].attempt_no,
                attempts[1].task_id,
                attempts[1].run_id,
                attempts[1].started_at,
                attempts[1].result.as_deref(),
                attempts[1].error.as_deref(),
                attempts[1].status.as_str(),
                attempts[1].ended_at
            ),
            (2, task, None, 30, None, None, "running", None)
        );
        let mut rework = nt(d.path(), "Work again", vec![]);
        rework.revises_task_id = Some(task);
        let revised = s.create_tasks(vec![rework]).unwrap()[0].id;
        assert_eq!(s.task(revised).unwrap().revises_task_id, Some(task));
        {
            let db = s.db();
            assert_eq!(Store::task_revision_depth_in(&db, revised).unwrap(), 2);
            assert_eq!(Store::task_revision_depth_in(&db, task).unwrap(), 1);
        }
        let mut orphan = nt(d.path(), "Orphan", vec![]);
        orphan.revises_task_id = Some(99999);
        assert!(s.create_tasks(vec![orphan]).is_err(), "a revision must name a real predecessor");
    }

    // Slice 3.8: the mission completion contract.
    fn criteria_task(s: &Store, dir: &std::path::Path, agent: Option<&str>) -> i64 {
        let mut task = nt(dir, "Ship", vec![]);
        task.criteria = Some(json!([{"id":"done_when","text":"Verified"}]));
        if let Some(agent) = agent {
            task.agent_id = Some(agent.into());
        }
        s.create_tasks(vec![task]).unwrap()[0].id
    }

    fn achieved_evidence(s: &Store, task: i64) -> Value {
        let a = s.save_artifact(s.task(task).unwrap().workspace_id, Some(task), None,
            "spec.json", "report", "application/json", br#"{"tests": 17}"#, "tester").unwrap();
        json!([{"criterion_id":"done_when","result":"achieved",
            "evidence":[{"artifact_id":a.id,"version":a.version_no.to_string()}]}])
    }

    #[test]
    fn verdict_happy_path_records_achieved_and_reviews_the_mission() {
        let (s, d) = test_store();
        let task = criteria_task(&s, d.path(), None);
        s.complete_task(task, None, "Done").unwrap();
        let evidence = achieved_evidence(&s, task);
        let (row, done) = s
            .record_mission_verdict(task, "Ada", "operator", &evidence, "achieved", 20)
            .unwrap();
        assert_eq!(row.verdict, "achieved");
        assert_eq!(row.evaluator, "Ada");
        assert_eq!(row.evaluator_kind, "operator");
        assert_eq!(
            row.evidence_artifact_versions,
            json!([{"criterion_id":"done_when","artifact_id":evidence[0]["evidence"][0]["artifact_id"],"version":"1"}])
        );
        assert!(done.reviewed);
        assert_eq!(s.mission_verdicts(task).unwrap().len(), 1);
        let json = s.task_json(&s.task(task).unwrap()).unwrap();
        assert_eq!(json["latest_verdict"]["verdict"], "achieved");
        assert_eq!(json["criteria"], json!([{"id":"done_when","text":"Verified"}]));
    }

    #[test]
    fn verdict_without_evidence_and_without_full_coverage_is_rejected() {
        let (s, d) = test_store();
        let task = criteria_task(&s, d.path(), None);
        s.complete_task(task, None, "Done").unwrap();
        // No evidence for an achieved verdict.
        let err = s
            .record_mission_verdict(
                task,
                "Ada",
                "operator",
                &json!([{"criterion_id":"done_when","result":"achieved","evidence":[]}]),
                "achieved",
                20,
            )
            .unwrap_err();
        assert_eq!(err.status, 400);
        // Missing a declared criterion.
        let err = s
            .record_mission_verdict(task, "Ada", "operator", &json!([]), "achieved", 20)
            .unwrap_err();
        assert_eq!(err.status, 400);
        // An unknown criterion.
        let err = s
            .record_mission_verdict(
                task,
                "Ada",
                "operator",
                &json!([{"criterion_id":"nope","result":"achieved","evidence":[{"artifact_id":"x","version":"1"}]}]),
                "achieved",
                20,
            )
            .unwrap_err();
        assert_eq!(err.status, 400);
        // An achieved verdict with a criterion not achieved.
        let err = s
            .record_mission_verdict(
                task,
                "Ada",
                "operator",
                &json!([{"criterion_id":"done_when","result":"not_achieved"}]),
                "achieved",
                20,
            )
            .unwrap_err();
        assert_eq!(err.status, 400);
        assert!(s.mission_verdicts(task).unwrap().is_empty());
    }

    #[test]
    fn verdict_evidence_pins_are_capped_and_deduped_per_criterion() {
        let (s, d) = test_store();
        let task = criteria_task(&s, d.path(), None);
        s.complete_task(task, None, "Done").unwrap();
        let evidence = achieved_evidence(&s, task);
        let pin = evidence[0]["evidence"][0].clone();
        // Over the 50-pin cap: rejected before any verdict is stored,
        // even though every pin names a real artifact.
        let many_pins = Value::Array(vec![pin.clone(); 51]);
        let over_cap = json!([{"criterion_id":"done_when","result":"achieved",
            "evidence":many_pins}]);
        let err = s
            .record_mission_verdict(task, "Ada", "operator", &over_cap, "achieved", 20)
            .unwrap_err();
        assert_eq!(err.status, 400);
        assert!(s.mission_verdicts(task).unwrap().is_empty());
        // Duplicate pins collapse to one stored pin.
        let dupes = json!([{"criterion_id":"done_when","result":"achieved",
            "evidence":[pin.clone(), pin.clone(), pin]}]);
        let (row, _) = s
            .record_mission_verdict(task, "Ada", "operator", &dupes, "achieved", 20)
            .unwrap();
        assert_eq!(row.evidence_artifact_versions.as_array().unwrap().len(), 1);
    }

    #[test]
    fn verdict_self_evaluation_is_rejected_for_the_executing_agent() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        // The coder did the work; the coder cannot evaluate it — by
        // id or by name, in any case.
        let task = criteria_task(&s, d.path(), Some("coder"));
        s.complete_task(task, None, "Done").unwrap();
        let evidence = achieved_evidence(&s, task);
        for evaluator in ["coder", "Coder", "CODER"] {
            let err = s
                .record_mission_verdict(task, evaluator, "operator", &evidence, "achieved", 20)
                .unwrap_err();
            assert_eq!(
                (err.status, err.code.as_str()),
                (403, "VERDICT_SELF_EVALUATION"),
                "{evaluator}"
            );
        }
        // The operator may evaluate it.
        s.record_mission_verdict(task, "Ada", "operator", &evidence, "achieved", 20)
            .unwrap();
        // The Assistant did the work on another mission (its session
        // owns the task); only the operator may evaluate that one.
        let assisted = criteria_task(&s, d.path(), None);
        let session = s
            .create_session(NewSession {
                name: "Assistant".into(),
                workspace: d.path().to_string_lossy().into(),
                origin: "launched",
                tool: "copilot".into(),
                permissions: "guarded".into(),
                task_id: Some(assisted),
                ..Default::default()
            })
            .unwrap();
        s.claim_task(assisted, &session.id).unwrap();
        s.set_meta("assistant_session", &session.id).unwrap();
        s.complete_task(assisted, None, "Done").unwrap();
        let evidence = achieved_evidence(&s, assisted);
        let err = s
            .record_mission_verdict(assisted, "Krino", "assistant", &evidence, "achieved", 20)
            .unwrap_err();
        assert_eq!((err.status, err.code.as_str()), (403, "VERDICT_SELF_EVALUATION"));
        s.record_mission_verdict(assisted, "Ada", "operator", &evidence, "achieved", 20)
            .unwrap();
    }

    #[test]
    fn verdict_not_achieved_stops_an_in_flight_mission_and_keeps_a_done_one() {
        let (s, d) = test_store();
        // In flight: stopping as unachieved cancels the mission.
        let task = criteria_task(&s, d.path(), None);
        let (row, stopped) = s
            .record_mission_verdict(
                task,
                "Ada",
                "operator",
                &json!([{"criterion_id":"done_when","result":"not_achieved"}]),
                "not_achieved",
                20,
            )
            .unwrap();
        assert_eq!(row.verdict, "not_achieved");
        assert_eq!(stopped.status, "cancelled");
        // Done: the work stands, judged not achieved.
        let task = criteria_task(&s, d.path(), None);
        s.complete_task(task, None, "Done").unwrap();
        let (row, done) = s
            .record_mission_verdict(
                task,
                "Ada",
                "operator",
                &json!([{"criterion_id":"done_when","result":"not_achieved"}]),
                "not_achieved",
                20,
            )
            .unwrap();
        assert_eq!(row.verdict, "not_achieved");
        assert_eq!(done.status, "done");
        assert!(!done.reviewed);
    }

    #[test]
    fn accept_is_a_deprecated_alias_for_missions_without_criteria() {
        let (s, d) = test_store();
        let task = s.create_tasks(vec![nt(d.path(), "Ship", vec![])]).unwrap()[0].id;
        s.complete_task(task, None, "Done").unwrap();
        s.task_action(task, "accept").unwrap();
        assert!(s.task(task).unwrap().reviewed);
        let verdicts = s.mission_verdicts(task).unwrap();
        assert_eq!(verdicts.len(), 1);
        assert_eq!(verdicts[0].verdict, "achieved");
        assert!(verdicts[0].evidence_artifact_versions.as_array().unwrap().is_empty());
        // A second accept does not stack another verdict.
        s.task_action(task, "accept").unwrap();
        assert_eq!(s.mission_verdicts(task).unwrap().len(), 1);
        let audits: i64 = s
            .db()
            .query_row(
                "SELECT COUNT(*) FROM audit WHERE action='task.accept_deprecated'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(audits, 1);
    }

    #[test]
    fn verdict_rejects_stale_forged_unrelated_and_missing_artifacts() {
        let (s, d) = test_store();
        let id = criteria_task(&s, d.path(), None);
        let other = criteria_task(&s, d.path(), None);
        s.complete_task(id, None, "Done").unwrap();
        let v1 = achieved_evidence(&s, id);
        let old = v1[0]["evidence"][0]["artifact_id"].as_str().unwrap();
        let v2 = s.save_artifact_new_version(old, b"correction", "operator").unwrap();
        let mut evidence = v1.clone();
        evidence[0]["evidence"][0]["artifact_id"] = json!(v2.id);
        let submit = |pins: &Value| s.record_mission_verdict(id, "Ada", "operator", pins, "achieved", 20);
        assert_eq!(s.task_action(id, "accept").unwrap_err().code, "EVIDENCE_REQUIRED");
        assert!(submit(&achieved_evidence(&s, other)).is_err());
        assert!(submit(&v1).is_err());
        assert!(submit(&evidence).is_err(), "wrong version");
        evidence[0]["evidence"][0]["version"] = json!("2");
        let path = Store::artifact_row_in(&s.db(), &v2.id).unwrap().1;
        std::fs::write(&path, b"tampering").unwrap();
        assert!(submit(&evidence).is_err());
        std::fs::remove_file(path).unwrap();
        assert!(submit(&evidence).is_err());
        assert!(!s.task(id).unwrap().reviewed);
        assert!(s.mission_verdicts(id).unwrap().is_empty());
    }

    #[test]
    fn verdict_parent_cannot_accept_an_unjudged_child_contract() {
        let (s, d) = test_store();
        let parent = s.create_tasks(vec![nt(d.path(), "Parent", vec![])]).unwrap()[0].id;
        let mut child = nt(d.path(), "Child", vec![]);
        child.parent_id = Some(parent);
        child.criteria = Some(json!([{"id":"done_when","text":"Tests pass"}]));
        let id = s.create_tasks(vec![child]).unwrap()[0].id;
        s.complete_task(id, None, "Done").unwrap();
        s.complete_task(parent, None, "Done").unwrap();
        assert_eq!(s.task_action(parent, "accept").unwrap_err().code, "EVIDENCE_REQUIRED");
        assert!(!s.task(id).unwrap().reviewed);
        assert!(s.mission_verdicts(parent).unwrap().is_empty());
        s.record_mission_verdict(id, "Ada", "operator", &achieved_evidence(&s, id), "achieved", 20).unwrap();
        s.task_action(parent, "accept").unwrap();
    }

    #[test]
    fn criteria_validation_rejects_bad_declarations() {
        let (s, d) = test_store();
        let mut bad = nt(d.path(), "Bad", vec![]);
        bad.criteria = Some(json!([{"id":"a","text":"One"},{"id":"a","text":"Two"}]));
        assert!(s.create_tasks(vec![bad]).is_err());
        let mut bad = nt(d.path(), "Bad", vec![]);
        bad.criteria = Some(json!([{"id":"","text":"One"}]));
        assert!(s.create_tasks(vec![bad]).is_err());
        let mut bad = nt(d.path(), "Bad", vec![]);
        bad.criteria = Some(json!("not an array"));
        assert!(s.create_tasks(vec![bad]).is_err());
    }
}
