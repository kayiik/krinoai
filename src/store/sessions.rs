//! Agent sessions (native conversations Krino launched or that connected themselves) and their runs.
use super::*;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InputContext {
    Mission { task_id: i64, assignment: String, #[serde(default)] connection_id: Option<String> },
    Conversation,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ChildJoin {
    parent: String,
    context: InputContext,
}

#[derive(Clone, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct HoldSnapshot {
    questions: Vec<(String, String)>,
    attention: Option<String>,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    message_sources: Vec<i64>,
}

impl HoldSnapshot {
    pub(super) fn has_revisions(&self) -> bool {
        !self.questions.is_empty() || self.attention.is_some() || self.failure.is_some()
    }

    pub(super) fn from_message(source: i64) -> Self {
        Self { message_sources: vec![source], ..Self::default() }
    }

    fn inherit(&mut self, newer: &Self) {
        if newer.message_sources.is_empty() || newer.has_revisions() {
            *self = newer.clone();
        } else {
            for source in &newer.message_sources {
                if !self.message_sources.contains(source) { self.message_sources.push(*source); }
            }
        }
    }

    fn shares_revision(&self, other: &Self) -> bool {
        self.questions.iter().any(|q| other.questions.contains(q))
            || self.attention.as_ref().is_some_and(|a| Some(a) == other.attention.as_ref())
            || self.failure.as_ref().is_some_and(|f| Some(f) == other.failure.as_ref())
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct PendingPart {
    #[serde(default)]
    id: String,
    kind: String,
    prompt: String,
    publish: bool,
    scope: Option<String>,
    #[serde(default)]
    generation: Option<String>,
    #[serde(default)]
    accepted_holds: Option<HoldSnapshot>,
    #[serde(default)]
    operator_order: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    queue_priority: Option<i64>,
    #[serde(default)]
    context: Option<InputContext>,
}

impl PendingPart {
    fn operator_input(&self) -> bool {
        matches!(self.kind.as_str(), "start" | "resume" | "message" | "answers" | "implementation")
    }

    fn informational(&self) -> bool {
        matches!(self.kind.as_str(), "agent_message" | "subtasks")
    }
}

pub(crate) enum QueueChange<'a> {
    Edit(&'a str),
    Remove,
    Steer { interrupt: bool },
}

#[derive(serde::Serialize)]
pub(crate) struct QueuedMessage {
    pub id: String,
    text: String,
}

// A key names one location. Materializing an inbox row replaces its key with the
// pending part's ID; retaining the source row never makes a consumed part editable.
const QUEUED_OPERATOR_INPUT: &str = "
    SELECT m.* FROM operator_messages m WHERE m.session_id=?1 AND m.delivered_at IS NULL AND m.queue_id IS NOT NULL
    UNION ALL
    SELECT m.* FROM sessions s,json_each(s.pending_parts) p
    JOIN operator_messages m ON m.queue_id=json_extract(p.value,'$.id')
    WHERE s.id=?1 AND m.session_id=s.id AND m.delivered_via='resume'";

#[derive(Clone, Debug)]
pub struct PendingPrompt {
    pub kind: String,
    pub prompt: String,
    pub publish: bool,
    part_ids: Vec<String>,
}

impl PendingPrompt {
    fn matches(&self, parts: &[PendingPart]) -> bool {
        let count = self.part_ids.len();
        if count == 0 || count > parts.len() {
            return false;
        }
        let selected = &parts[..count];
        selected[0].kind == self.kind
            && selected.iter().map(|p| &p.id).eq(self.part_ids.iter())
            && selected.iter().map(|p| p.prompt.as_str()).collect::<Vec<_>>().join("\n\n") == self.prompt
            && selected.iter().any(|p| p.publish) == self.publish
    }
}

pub struct LaunchAttempt {
    pending: Option<PendingPrompt>,
    run: Option<i64>,
    context: InputContext,
}

pub enum SessionClose {
    Keep,
    Stop,
    StopBeforeStart,
    Settle { before_start: bool },
}

impl LaunchAttempt {
    pub fn record_run(&mut self, run: i64) {
        self.run = Some(run);
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct SessionRow {
    pub id: String,
    pub name: String,
    pub workspace_id: i64,
    pub workspace: String,
    pub origin: String,
    pub tool: String,
    pub model: Option<String>,
    pub permissions: String,
    pub parent_id: Option<String>,
    pub task_id: Option<i64>,
    pub schedule_id: Option<String>,
    pub state: String,
    pub waiting: Option<String>,
    pub activity: Option<String>,
    pub activity_at: Option<i64>,
    pub attention_message: Option<String>,
    pub attention_url: Option<String>,
    pub attention_context: Option<InputContext>,
    pub workflow: Option<String>,
    pub workflow_revision: i64,
    pub nudges: i64,
    pub pending_prompt: Option<String>,
    pub pending_kind: Option<String>,
    pub pending_publish: bool,
    pub env: Option<String>,
    pub agent_id: Option<String>,
    pub external_session_id: Option<String>,
    pub remote_workdir: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub last_seen_at: Option<i64>,
}

const SESSION_COLS: &str = "s.id,s.name,s.workspace_id,w.path,s.origin,s.tool,s.model,s.permissions,s.parent_id,s.task_id,s.schedule_id,s.state,s.waiting,s.activity,s.activity_at,s.attention_message,s.attention_url,s.workflow,s.workflow_revision,s.nudges,s.pending_prompt,s.pending_kind,s.pending_publish,s.env,s.created_at,s.updated_at,s.last_seen_at,s.agent_id,s.attention_context,s.external_session_id,s.remote_workdir";

fn session_row(r: &rusqlite::Row) -> rusqlite::Result<SessionRow> {
    Ok(SessionRow {
        id: r.get(0)?,
        name: r.get(1)?,
        workspace_id: r.get(2)?,
        workspace: r.get(3)?,
        origin: r.get(4)?,
        tool: r.get(5)?,
        model: r.get(6)?,
        permissions: r.get(7)?,
        parent_id: r.get(8)?,
        task_id: r.get(9)?,
        schedule_id: r.get(10)?,
        state: r.get(11)?,
        waiting: r.get(12)?,
        activity: r.get(13)?,
        activity_at: r.get(14)?,
        attention_message: r.get(15)?,
        attention_url: r.get(16)?,
        workflow: r.get(17)?,
        workflow_revision: r.get(18)?,
        nudges: r.get(19)?,
        pending_prompt: r.get(20)?,
        pending_kind: r.get(21)?,
        pending_publish: r.get::<_, i64>(22)? != 0,
        env: r.get(23)?,
        created_at: r.get(24)?,
        updated_at: r.get(25)?,
        last_seen_at: r.get(26)?,
        agent_id: r.get(27)?,
        attention_context: r.get::<_, Option<String>>(28)?.map(|s| serde_json::from_str(&s)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(28, rusqlite::types::Type::Text, Box::new(e)))).transpose()?,
        external_session_id: r.get(29)?,
        remote_workdir: r.get(30)?,
    })
}

impl SessionRow {
    /// `(status, waiting_reason)`.
    pub fn host_status(&self) -> (&'static str, Option<&'static str>) {
        match self.state.as_str() {
            "running" => ("active", Some("active")),
            "needs_you" => ("ready", Some("needs-you")),
            "stopped" => ("stopped", None),
            _ => ("ready", Some("ready")),
        }
    }

    pub fn current_workflow(&self) -> Option<Value> {
        let w: Value = serde_json::from_str(self.workflow.as_deref()?).ok()?;
        let current = w.get("current")?.as_str()?;
        w.get("items")?.get(current).cloned()
    }

    pub fn to_json(&self, children: &[String], runs: i64, agent_name: Option<&str>) -> Value {
        let (status, waiting_reason) = self.host_status();
        json!({
            "id": self.id, "name": self.name, "workspace": self.workspace,
            "origin": self.origin, "tool": self.tool, "model": self.model,
            "permissions": self.permissions, "parent_id": self.parent_id,
            "task_id": self.task_id, "schedule_id": self.schedule_id,
            "agent_id": self.agent_id, "agent_name": agent_name,
            "external_session_id": self.external_session_id,
            "remote_workdir": self.remote_workdir,
            "state": self.state, "waiting": self.waiting,
            "status": status, "waiting_reason": waiting_reason,
            "activity": self.activity, "activity_at": opt_time(self.activity_at),
            "attention": self.attention_message.as_ref().map(|m| json!({"message": m, "url": self.attention_url, "context": self.attention_context})),
            "workflow": self.current_workflow(), "workflow_revision": self.workflow_revision,
            "children": children, "runs": runs,
            "pending": self.pending_kind,
            "created_at": rfc3339(self.created_at), "updated_at": rfc3339(self.updated_at),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct NewSession {
    pub id: Option<String>,
    pub name: String,
    pub workspace: String,
    pub origin: &'static str,
    pub tool: String,
    pub model: Option<String>,
    pub permissions: String,
    pub parent_id: Option<String>,
    pub task_id: Option<i64>,
    pub schedule_id: Option<String>,
    pub env: Option<Value>,
    /// Prompt for the first run (launched sessions); stored as pending.
    pub prompt: Option<String>,
    /// The agent whose profile its runs use.
    pub agent_id: Option<String>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct RunRow {
    pub resolved_model: Option<String>,
    pub id: i64,
    pub session_id: String,
    pub kind: String,
    pub prompt: String,
    pub pid: Option<i64>,
    pub permissions: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub exit_code: Option<i64>,
    pub outcome: Option<String>,
    pub log_path: Option<String>,
    pub task_id: Option<i64>,
    pub activated_at: Option<i64>,
}

impl RunRow {
    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "kind": self.kind, "prompt": clip(&self.prompt, 4000), "pid": self.pid,
            "permissions": self.permissions, "started_at": rfc3339(self.started_at),
            "ended_at": opt_time(self.ended_at), "exit_code": self.exit_code, "outcome": self.outcome,
            "task_id": self.task_id, "activated_at": opt_time(self.activated_at), "resolved_model":self.resolved_model,
        })
    }
}

fn run_row(r: &rusqlite::Row) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        session_id: r.get(1)?,
        kind: r.get(2)?,
        prompt: r.get(3)?,
        pid: r.get(4)?,
        permissions: r.get(5)?,
        started_at: r.get(6)?,
        ended_at: r.get(7)?,
        exit_code: r.get(8)?,
        outcome: r.get(9)?,
        log_path: r.get(10)?,
        task_id: r.get(11)?,
        activated_at: r.get(12)?,
        resolved_model: r.get(13)?,
    })
}
const RUN_COLS: &str =
    "id,session_id,kind,prompt,pid,permissions,started_at,ended_at,exit_code,outcome,log_path,task_id,activated_at,resolved_model";

impl Store {
    pub(crate) fn operator_queue_len_in(c: &Connection, id: &str) -> Result<i64> {
        // An unreleased launch can still restore its selected parts on rejection.
        Ok(c.query_row(&format!("SELECT (SELECT COUNT(*) FROM message_intents WHERE session_id=?1 AND context=?2 AND status='pending') +
             (SELECT COUNT(*) FROM ({QUEUED_OPERATOR_INPUT}) WHERE context=?2) +
            (SELECT COUNT(*) FROM runs r,json_each(r.consumed_pending) p
             JOIN operator_messages m ON m.queue_id=json_extract(p.value,'$.id')
             WHERE r.session_id=?1 AND m.session_id=?1 AND m.context=?2 AND r.ended_at IS NULL AND r.activated_at IS NULL)"),
            params![id,serde_json::to_string(&Self::input_context_in(c,id)?)?], |r| r.get(0))?)
    }

    pub(crate) fn queued_messages(&self, id: &str) -> Result<Vec<QueuedMessage>> {
        let c = self.db();
        match Self::check_operator_continuation_in(&c, id) {
            Err(e) if matches!(e.code.as_str(), "TASK_CLOSED" | "TASK_REASSIGNED") => return Ok(vec![]),
            result => result?,
        }
        let context = serde_json::to_string(&Self::input_context_in(&c, id)?)?;
        let mut st = c.prepare(&format!("SELECT queue_id,text FROM ({QUEUED_OPERATOR_INPUT})
            WHERE context=?2 ORDER BY queue_priority DESC,operator_order"))?;
        let rows = st.query_map(params![id,context], |r| Ok(QueuedMessage { id:r.get(0)?, text:r.get(1)? }))?;
        Ok(rows.collect::<std::result::Result<_,_>>()?)
    }

    /// Returns true only when this specific live native receipt should be terminated.
    pub(crate) fn change_queued_message(&self, id: &str, key: &str, change: QueueChange<'_>, run: Option<i64>) -> Result<bool> {
        self.tx(|c| {
            let context = Self::input_context_in(c, id)?;
            let moved = || conflict("MESSAGE_ALREADY_DELIVERED", "The queued message was delivered, moved, or removed");
            let (source, pending): (i64, bool) = c.query_row(&format!(
                "SELECT id,delivered_at IS NOT NULL FROM ({QUEUED_OPERATOR_INPUT}) WHERE queue_id=?2 AND context=?3"),
                params![id,key,serde_json::to_string(&context)?], |r| Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or_else(moved)?;
            Self::check_operator_continuation_in(c, id)?;
            let mut parts = Self::pending_parts_in(c, id)?;
            let index = if pending { Some(parts.iter().position(|p| p.id == key && p.kind == "message" && !p.publish)
                .ok_or_else(moved)?) } else { None };
            match change {
                QueueChange::Edit(text) => {
                    c.execute("UPDATE operator_messages SET text=?2 WHERE id=?1", params![source,text])?;
                    if let Some(i) = index {
                        parts[i].prompt = crate::runner::prompts::messages(
                            &Self::settings_in(c)?.names(),
                            &[text.to_owned()],
                        );
                        Self::write_pending_in(c, id, &parts)?;
                    }
                }
                QueueChange::Remove => {
                    let legacy: bool = c.query_row("SELECT message_ack IS NULL FROM operator_messages WHERE id=?1",
                        [source], |r| r.get(0))?;
                    if legacy && Self::legacy_removal_ambiguous_in(c,id,source)? {
                        return Err(conflict("QUEUE_ACK_UNKNOWN", "This older message may acknowledge an outstanding hold; resolve the hold before removing it"));
                    }
                    // Keep the source ID retired: deferred authority is also keyed by rowid.
                    c.execute("UPDATE operator_messages SET queue_id=NULL,text='',delivered_at=?2,delivered_via='removed' WHERE id=?1",
                        params![source,now_ms()])?;
                    if let Some(i) = index { parts.remove(i); }
                    let mut changed = index.is_some();
                    for holds in parts.iter_mut().filter_map(|p| p.accepted_holds.as_mut()) {
                        let before = holds.message_sources.len();
                        holds.message_sources.retain(|n| *n != source);
                        changed |= before != holds.message_sources.len();
                    }
                    if changed {
                        Self::write_pending_in(c, id, &parts)?;
                    }
                    // Selected receipts stay immutable and resolve the retired source at
                    // activation. Remove its references from the editable backlog itself.
                    c.execute("UPDATE operator_messages SET accepted_holds=json_remove(accepted_holds,
                        '$.message_sources['||(SELECT key FROM json_each(accepted_holds,'$.message_sources') WHERE value=?2)||']')
                        WHERE session_id=?1 AND delivered_at IS NULL
                        AND EXISTS(SELECT 1 FROM json_each(accepted_holds,'$.message_sources') WHERE value=?2)",
                        params![id,source])?;
                    Self::reconcile_holds_in(c, id)?;
                    let refs = format!("pending-inputs:{id}");
                    c.execute("UPDATE meta SET value=(SELECT json_group_array(json(p.value)) FROM json_each(meta.value) p
                        WHERE NOT (json_extract(p.value,'$.kind')='operator' AND json_extract(p.value,'$.id')=?2))
                        WHERE key=?1", params![refs,source])?;
                }
                QueueChange::Steer { interrupt } => {
                    let priority = Self::next_operator_order_in(c, id)?;
                    c.execute("UPDATE operator_messages SET queue_priority=?2 WHERE id=?1", params![source,priority])?;
                    let live = match run {
                        Some(run) => Self::steer_run_current_in(c, id, run, &context)?,
                        None => false,
                    };
                    if let Some(i) = index {
                        if live && !interrupt {
                            let referenced: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)
                                OR EXISTS(SELECT 1 FROM meta,json_each(meta.value) ref WHERE meta.key=?2
                                  AND (json_extract(ref.value,'$.part')=?3 OR json_extract(ref.value,'$.recovery.part')=?3))",
                                params![format!("input-authority:operator:{source}"),format!("pending-inputs:{id}"),key],
                                |r| r.get(0))?;
                            if referenced { return Err(conflict("QUEUE_STEER_UNSAFE", "This message must retain its pending delivery reference")); }
                            let part = parts.remove(i);
                            c.execute("UPDATE operator_messages SET delivered_at=NULL,delivered_via=NULL,queue_id=?2,
                                accepted_holds=?3 WHERE id=?1",
                                params![source,new_uuid(),part.accepted_holds.map(|h| serde_json::to_string(&h)).transpose()?])?;
                        } else {
                            parts[i].queue_priority = Some(priority);
                        }
                        Self::write_pending_in(c, id, &parts)?;
                        Self::prioritize_operator_pending_in(c, id)?;
                    }
                    return Ok(interrupt && live);
                }
            }
            Ok(false)
        })
    }

    // Old messages copied revisions directly. Refuse only if earlier work could still
    // use one of those untraceable revisions (including a selected, unreleased batch).
    fn legacy_removal_ambiguous_in(c: &Connection, id: &str, source: i64) -> Result<bool> {
        let active = Self::capture_holds_in(c,id)?;
        if !active.has_revisions() { return Ok(false); }
        let mut st = c.prepare("WITH parts(part) AS (
            SELECT p.value FROM sessions s,json_each(s.pending_parts) p WHERE s.id=?1 UNION ALL
            SELECT p.value FROM runs r,json_each(r.consumed_pending) p WHERE r.session_id=?1
                AND r.activated_at IS NULL AND r.ended_at IS NULL),
            candidates(ord,ctx,holds) AS (
                SELECT operator_order,context,accepted_holds FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL
                UNION ALL SELECT json_extract(part,'$.operator_order'),NULLIF(part->'$.context','null'),
                    json_extract(part,'$.accepted_holds') FROM parts)
            SELECT holds FROM candidates JOIN operator_messages m ON m.id=?2 WHERE holds IS NOT NULL
                AND (ord IS NULL OR ord<m.operator_order) AND (ctx IS NULL OR ctx=m.context)")?;
        let rows = st.query_map(params![id,source], |r| r.get::<_,String>(0))?;
        for row in rows {
            if active.shares_revision(&serde_json::from_str(&row?)?) { return Ok(true); }
        }
        Ok(false)
    }

    fn steer_run_current_in(c: &Connection, id: &str, run: i64, context: &InputContext) -> Result<bool> {
        let live: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM runs r JOIN sessions s ON s.id=r.session_id
            WHERE r.id=?1 AND s.id=?2 AND s.state!='stopped' AND r.activated_at IS NOT NULL AND r.ended_at IS NULL
            AND NOT EXISTS(SELECT 1 FROM runs n WHERE n.session_id=s.id AND n.id>r.id)
            AND NOT EXISTS(SELECT 1 FROM meta WHERE key IN ('activation-pending:'||r.id,'result-settlement:'||r.id)))",
            params![run,id], |r| r.get(0))?;
        if !live { return Ok(false); }
        let bound = match Self::receipt_mission_context_in(c, run)? {
            Some(context) => context,
            None => {
                let s = Self::session_in(c, id)?;
                Self::task_context_in(c, Self::call_task_in(c, &s, Some(run), None)?.as_ref())?
            }
        };
        Ok(&bound == context)
    }

    pub(super) fn receipt_mission_context_in(c: &Connection, run: i64) -> Result<Option<InputContext>> {
        let receipt = Self::native_receipt_identity_in(c, run)?;
        Ok(receipt["task_id"].as_i64().zip(receipt["assignment"].as_str())
            .map(|(task_id, assignment)| InputContext::Mission { task_id, assignment:assignment.into(),
                connection_id: Self::task_in(c, task_id).ok().and_then(|t| t.connection_id) }))
    }

    pub(crate) fn input_context_in(c: &Connection, id: &str) -> Result<InputContext> {
        let session = Self::session_in(c, id)?;
        Self::task_context_in(c, Self::current_task_in(c, &session)?.as_ref())
    }

    pub(crate) fn task_context_in(c: &Connection, task: Option<&TaskRow>) -> Result<InputContext> {
        Ok(match task {
            Some(task) => InputContext::Mission { task_id:task.id,
                assignment:c.query_row("SELECT value FROM meta WHERE key=?1",
                    [format!("task-assignment:{}", task.id)], |r| r.get(0)).optional()?.unwrap_or_default(),
                // GitHub Connections slice: the task's connection is
                // part of the deferred-input context, so a rebind or
                // grant change between stamping and delivery trips the
                // APPROVAL_CONTEXT_CHANGED fence instead of delivering
                // work under a connection the operator no longer chose.
                connection_id: task.connection_id.clone() },
            None => InputContext::Conversation,
        })
    }

    pub(crate) fn context_matches_in(c: &Connection, id: &str, context: Option<&InputContext>) -> Result<bool> {
        Ok(match context {
            Some(context) => context == &Self::input_context_in(c, id)?,
            None => true,
        })
    }

    fn applicable_pending_in(c: &Connection, id: &str, parts: &[PendingPart]) -> Result<Vec<PendingPart>> {
        let mut applicable = vec![];
        for part in parts {
            if Self::context_matches_in(c, id, part.context.as_ref())? {
                applicable.push(part.clone());
            }
        }
        Ok(applicable)
    }

    fn deliverable_pending_in(c: &Connection, id: &str, parts: &[PendingPart]) -> Result<Vec<PendingPart>> {
        let mut deliverable = vec![];
        let current = Self::managed_current_in(c, id)?;
        for part in parts {
            if (current || part.operator_input())
                && (part.informational() || Self::context_matches_in(c, id, part.context.as_ref())?) {
                deliverable.push(part.clone());
            }
        }
        Ok(deliverable)
    }

    pub fn create_session(&self, n: NewSession) -> Result<SessionRow> {
        let id = self.tx(|c| Self::create_session_in(c, n))?;
        self.notify();
        self.session(&id)
    }

    pub fn create_schedule_session(&self, n: NewSession, schedule: &str) -> Result<SessionRow> {
        let id=self.tx(|c| {
            Self::check_authorized_work_in(c,"schedule",schedule)?;
            let id=Self::create_session_in(c,n)?;
            Self::inherit_authorized_work_in(c,"schedule",schedule,"session",&id)?;
            Ok(id)
        })?;
        self.notify();
        self.session(&id)
    }

    pub(crate) fn create_session_in(c: &Connection, n: NewSession) -> Result<String> {
        check_tool(&n.tool).or_else(|e| if n.tool == "other" { Ok(()) } else { Err(e) })?;
        check_permissions(&n.permissions)?;
        let id = n.id.clone().unwrap_or_else(new_uuid);
        let name = clip(n.name.trim(), 120);
        if name.is_empty() {
            return Err(bad("name is required"));
        }
        let ws = Self::workspace_id_in(c, &n.workspace)?;
        let now = now_ms();
        let launched = n.origin == "launched";
        c.execute(
            "INSERT INTO sessions(id,name,workspace_id,origin,tool,model,permissions,parent_id,task_id,schedule_id,state,env,pending_prompt,pending_kind,created_at,updated_at,last_seen_at,agent_id)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?15,?15,?16)",
            params![
                id, name, ws, n.origin, n.tool, n.model, n.permissions, n.parent_id, n.task_id,
                n.schedule_id, "idle", n.env.as_ref().map(|e| e.to_string()),
                n.prompt, if launched && n.prompt.is_some() { Some("start") } else { None }, now, n.agent_id
            ],
        )?;
        if n.task_id.is_none() {
            if let Some(parent) = n.parent_id.as_deref() {
                let join = ChildJoin { parent:parent.into(), context:Self::child_parent_context_in(c, parent)? };
                c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",
                    params![format!("child-parent-context:{id}"), serde_json::to_string(&join)?])?;
            }
        }
        if n.prompt.is_some() {
            let context = Self::input_context_in(c, &id)?;
            let mut parts = Self::pending_parts_in(c, &id)?;
            for part in &mut parts {
                part.context = Some(context.clone());
            }
            Self::write_pending_in(c, &id, &parts)?;
        }
        Self::audit_in(c, n.parent_id.as_deref().unwrap_or("operator"), "session.create", &id, &name)?;
        Ok(id)
    }

    pub fn session(&self, id: &str) -> Result<SessionRow> {
        let db = self.db();
        Self::session_in(&db, id)
    }

    pub(crate) fn session_in(c: &Connection, id: &str) -> Result<SessionRow> {
        c.query_row(
            &format!("SELECT {SESSION_COLS} FROM sessions s JOIN workspaces w ON w.id=s.workspace_id WHERE s.id=?1"),
            [id],
            session_row,
        )
        .map_err(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => not_found(format!("No session {id}")),
            other => other.into(),
        })
    }

    pub fn sessions(&self) -> Result<Vec<SessionRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions s JOIN workspaces w ON w.id=s.workspace_id ORDER BY s.created_at DESC LIMIT 500"
        ))?;
        let rows = st
            .query_map([], session_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn children(&self, parent: &str) -> Result<Vec<SessionRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions s JOIN workspaces w ON w.id=s.workspace_id WHERE s.parent_id=?1 ORDER BY s.created_at"
        ))?;
        let rows = st
            .query_map([parent], session_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn sessions_of_agent(&self, agent: &str, limit: usize) -> Result<Vec<SessionRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions s JOIN workspaces w ON w.id=s.workspace_id
             WHERE s.agent_id=?1 ORDER BY s.created_at DESC,s.id DESC LIMIT ?2"
        ))?;
        let rows = st.query_map(params![agent, limit as i64], session_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Sessions started by `caller` or by the session that started it.
    pub fn family(&self, caller: &str) -> Result<Vec<SessionRow>> {
        let me = self.session(caller)?;
        let mut out = self.children(caller)?;
        if let Some(parent) = &me.parent_id {
            for s in self.children(parent)? {
                if s.id != caller && !out.iter().any(|o| o.id == s.id) {
                    out.push(s);
                }
            }
        }
        out.sort_by_key(|s| std::cmp::Reverse(s.created_at));
        Ok(out)
    }

    pub fn owned_by_family(&self, caller: &str, target: &str) -> Result<SessionRow> {
        let t = self.session(target)?;
        let me = self.session(caller)?;
        let ok = t.parent_id.as_deref() == Some(caller)
            || (me.parent_id.is_some() && t.parent_id == me.parent_id && t.id != caller);
        if ok {
            Ok(t)
        } else {
            Err(Error::new(404, "NOT_YOURS", "That session was not started by this conversation's family."))
        }
    }

    pub fn set_state(&self, id: &str, state: &str, waiting: Option<&str>) -> Result<()> {
        self.db().execute(
            "UPDATE sessions SET state=?2, waiting=?3, updated_at=?4 WHERE id=?1",
            params![id, state, waiting, now_ms()],
        )?;
        self.notify();
        Ok(())
    }

    pub fn reopen_for_terminal(&self, id: &str) -> Result<()> {
        self.tx(|c| {
            Self::check_queue_activation_in(c, &Self::session_in(c, id)?)?;
            let context = Self::input_context_in(c, id)?;
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("terminal-context:{id}"), serde_json::to_string(&context)?])?;
            c.execute("UPDATE sessions SET state='idle',waiting=NULL,updated_at=?2 WHERE id=?1 AND state='stopped'",
                params![id, now_ms()])?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    /// Persist Stop and its unstarted outcome before the native startup callback can be lost.
    pub fn stop_session(&self, id: &str, before_start: bool) -> Result<()> {
        self.tx(|c| {
            let s = Self::session_in(c, id)?;
            Self::record_child_join_in(c, &s)?;
            if let Some(task) = Self::current_task_in(c, &s)? {
                retire_occurrence_in(c, task.id, "Conversation stopped; explicitly recover or start fresh", now_ms())?;
            }
            if before_start {
                Self::end_unstarted_run_in(c, id)?;
            }
            c.execute("UPDATE sessions SET state='stopped',waiting=NULL,updated_at=?2 WHERE id=?1", params![id, now_ms()])?;
            c.execute("UPDATE message_intents SET status='rejected',error='The conversation was stopped before delivery.'
                WHERE session_id=?1 AND status='pending'", [id])?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    pub(crate) fn settle_session_in(c: &Connection, s: &SessionRow, before_start: bool, now: i64) -> Result<()> {
        let current = Self::session_in(c, &s.id)?;
        if current.state == "stopped" || Self::current_task_in(c, &current)?.map(|t| t.id)
            != Self::current_task_in(c, s)?.map(|t| t.id) {
            return Ok(());
        }
        let run: Option<i64> = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1 AND ended_at IS NULL",
            [&s.id], |r| r.get(0))?;
        if let Some(run) = run {
            c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,'accepted result')",
                [format!("result-settlement:{run}")])?;
            if before_start {
                Self::end_run_in(c, run, None, "settled")?;
            }
        }
        Self::close_session_sets_in(c, &s.id)?;
        c.execute("UPDATE claims SET released_at=?2 WHERE session_id=?1 AND released_at IS NULL",
            params![s.id, now])?;
        c.execute("UPDATE sessions SET state='idle',waiting=NULL,updated_at=?2 WHERE id=?1",
            params![s.id, now])?;
        Ok(())
    }

    pub(crate) fn end_unstarted_run_in(c: &Connection, id: &str) -> Result<()> {
        let run: Option<i64> = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1 AND ended_at IS NULL",
            [id], |r| r.get(0))?;
        if let Some(run) = run {
            Self::end_run_in(c, run, None, "stopped_before_start")?;
        }
        Ok(())
    }

    pub fn set_activity(&self, id: &str, text: &str) -> Result<()> {
        let now = now_ms();
        self.db().execute(
            "UPDATE sessions SET activity=?2, activity_at=?3, last_seen_at=?3 WHERE id=?1",
            params![id, clip(text, 300), now],
        )?;
        Ok(())
    }

    pub fn touch(&self, id: &str) -> Result<()> {
        self.db().execute(
            "UPDATE sessions SET last_seen_at=?2 WHERE id=?1",
            params![id, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn is_assistant_session_in(c: &Connection, s: &SessionRow) -> Result<bool> {
        let assistant = s.agent_id.as_deref().is_some_and(|id| Self::agent_in(c, id).is_ok_and(|a| a.is_assistant()));
        let helper: Option<String> = c.query_row("SELECT value FROM meta WHERE key='assistant_session'", [], |r| r.get(0)).optional()?;
        Ok(assistant || helper.as_deref() == Some(&s.id))
    }

    fn startup_callback_current_in(c: &Connection, id: &str) -> Result<bool> {
        let s = Self::session_in(c, id)?;
        let latest: Option<Option<String>> = c.query_row(
            "SELECT outcome FROM runs WHERE session_id=?1 ORDER BY id DESC LIMIT 1", [id], |r| r.get(0),
        ).optional()?;
        if s.state == "stopped" || latest == Some(None) {
            return Ok(false);
        }
        if let Some(t) = Self::current_task_in(c, &s)? {
            if t.owner_session.as_deref() != Some(id) || (s.task_id.is_some() && t.agent_id.is_some() && t.agent_id != s.agent_id)
                || Self::task_team_closed_in(c, t.id)?
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub fn launch_attempt(&self, id: &str, pending: Option<&PendingPrompt>) -> Result<LaunchAttempt> {
        let c = self.db();
        let run = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1", [id], |r| r.get(0))?;
        Ok(LaunchAttempt { pending:pending.cloned(), run, context:Self::input_context_in(&c, id)? })
    }

    pub(crate) fn hold_launch_if_current(&self, id: &str, attempt: &LaunchAttempt) -> Result<()> {
        self.tx(|c| Self::hold_native_authority_in(c,id,attempt.run,&attempt.context))?;
        self.notify();
        Ok(())
    }

    fn hold_native_authority_in(c: &Connection, id: &str, run: Option<i64>, context: &InputContext) -> Result<()> {
            let latest=c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1",[id],|r|r.get::<_,Option<i64>>(0))?;
            if latest!=run || !Self::context_matches_in(c,id,Some(context))?
                || !Self::startup_callback_current_in(c,id)? {return Ok(());}
            let s=Self::session_in(c,id)?;
            let key=format!("approval-context-hold:{id}");
            let held=json!({"context":context,"publication":s.pending_publish});
            let changed=c.execute("INSERT OR IGNORE INTO meta(key,value) VALUES(?1,?2)",params![key,held.to_string()])?;
            c.execute("UPDATE sessions SET state='needs_you',waiting='approval_context',
                activity='Native authority conflict before release; recover without publication' WHERE id=?1",[id])?;
            if changed>0 {Self::audit_in(c,"runner","approval.context_held",id,"Native process was never released")?;}
            Ok(())
    }

    pub(crate) fn recover_native_authority_hold_in(c: &Connection, session: &str) -> Result<()> {
        let held:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("approval-context-hold:{session}")],|r|r.get(0)).optional()?;
        if let Some(held)=held {
            let held:Value=serde_json::from_str(&held)?;
            let context:InputContext=serde_json::from_value(held["context"].clone())?;
            if !Self::context_matches_in(c,session,Some(&context))? {
                return Err(conflict("APPROVAL_CONTEXT_CHANGED","Held input belongs to a different assignment"));
            }
        }
        if Self::session_in(c,session)?.waiting.as_deref()==Some("approval_context")
            || c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [format!("approval-context-hold:{session}")],|r|r.get::<_,bool>(0))? {
            let mut parts=Self::pending_parts_in(c,session)?;
            for part in &mut parts {part.publish=false;}
            Self::write_pending_in(c,session,&parts)?;
            c.execute("DELETE FROM meta WHERE key=?1",[format!("approval-context-hold:{session}")])?;
            Self::audit_in(c,"operator","approval.context_recovered",session,
                "Preserved deferred inputs; removed run-wide publication from pending work")?;
        }
        Ok(())
    }

    pub fn fail_launch_if_current(&self, id: &str, message: &str, attempt: &LaunchAttempt) -> Result<bool> {
        let changed = self.tx(|c| {
            let latest = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1", [id], |r| r.get::<_, Option<i64>>(0))?;
            if latest != attempt.run || !Self::context_matches_in(c, id, Some(&attempt.context))?
                || !Self::startup_callback_current_in(c, id)? {
                return Ok(false);
            }
            let s = Self::session_in(c, id)?;
            if s.state == "needs_you" && !matches!(s.waiting.as_deref(), Some("failed" | "message_budget")) {
                return Ok(false);
            }
            let pending = Self::pending_parts_in(c, id)?;
            let count = pending.len();
            let parts = Self::live_pending_parts_in(c, id, pending)?;
            if parts.len() != count {
                Self::write_pending_in(c, id, &parts)?;
                return Ok(false);
            }
            let parts = Self::deliverable_pending_in(c, id, &parts)?;
            if !attempt.pending.as_ref().map_or(parts.is_empty(), |p| p.matches(&parts)) {
                return Ok(false);
            }
            c.execute(
                "UPDATE sessions SET state='needs_you',waiting='failed',activity=?2,
                 activity_at=?3,last_seen_at=?3,updated_at=?3 WHERE id=?1",
                params![id, clip(message, 300), now_ms()],
            )?;
            Self::advance_hold_generation_in(c, id, "failure")?;
            if let Some(task) = Self::current_task_in(c, &s)? {
                if s.waiting.as_deref() != Some("failed") && matches!(task.status.as_str(), "open" | "active") {
                    Self::fire_watches_for_task_in(c, task.id, "failed", now_ms())?;
                }
                let mut root = task;
                let mut seen = std::collections::HashSet::new();
                loop {
                    if !seen.insert(root.id) { break; }
                    if settle_occurrence_in(c, root.id, OccurrenceDecision::Failure { reason:message.into() }, now_ms())? {
                        break;
                    }
                    let Some(parent) = root.parent_id else { break };
                    root = Self::task_in(c, parent)?;
                }
            }
            Ok(true)
        })?;
        if changed {
            self.notify();
        }
        Ok(changed)
    }

    /// Queue a prompt for the next resume. Prompts already queued are kept and joined.
    #[cfg(test)]
    pub fn set_pending(&self, id: &str, kind: &str, prompt: &str, publish: bool) -> Result<()> {
        self.tx(|c| Self::set_pending_in(c, id, kind, prompt, publish))?;
        self.notify();
        Ok(())
    }

    pub(crate) fn queue_operator_start_in(c: &Connection, id: &str, text: &str) -> Result<()> {
        Self::check_operator_continuation_in(c, id)?;
        if !text.trim().is_empty() {
            Self::acknowledge_assistant_watch_in(c, id)?;
        }
        Self::set_operator_pending_in(c, id, "start", text)?;
        c.execute("UPDATE sessions SET state='idle',waiting=NULL,updated_at=?2 WHERE id=?1", params![id, now_ms()])?;
        Ok(())
    }

    pub(crate) fn check_operator_continuation_in(c: &Connection, session: &str) -> Result<()> {
        let s = Self::session_in(c, session)?;
        if let Some(t) = Self::current_task_in(c, &s)? {
            if Self::task_team_closed_in(c, t.id)? && !Self::ordinary_routine_work_in(c, session, t.id)? {
                return Err(conflict("TASK_CLOSED", format!(
                    "{} or its team was accepted or cancelled; use Follow up on the mission instead", code(t.id))));
            }
            if (s.task_id.is_some() && t.agent_id.is_some() && t.agent_id != s.agent_id)
                || t.owner_session.as_deref().is_some_and(|o| o != session)
            {
                return Err(conflict("TASK_REASSIGNED", format!(
                    "{} belongs to another agent or conversation; use Follow up on the mission instead", code(t.id))));
            }
            Self::check_task_assignment_in(c, &t, session)?;
        }
        Ok(())
    }

    /// Retire legacy queued continuations only while their bound mission is still ineligible.
    pub fn discard_ineligible_pending(&self, session: &str) -> Result<bool> {
        let changed = self.tx(|c| {
            let s = Self::session_in(c, session)?;
            if s.pending_prompt.is_none() || matches!(s.state.as_str(), "running" | "stopped") {
                return Ok(false);
            }
            match Self::check_operator_continuation_in(c, session) {
                Err(e) if matches!(e.code.as_str(), "TASK_CLOSED" | "TASK_REASSIGNED") => {
                    Self::write_pending_in(c, session, &[])?;
                    if s.activity.as_deref() == Some("Stopped by the operator") {
                        c.execute("UPDATE sessions SET state='stopped',waiting=NULL WHERE id=?1", [session])?;
                    }
                    Self::audit_in(c, "system", "session.pending_discarded", session, &e.message)?;
                    Ok(true)
                }
                Err(e) => Err(e),
                Ok(()) => Ok(false),
            }
        })?;
        if changed { self.notify(); }
        Ok(changed)
    }

    pub fn queue_operator_resume(&self, id: &str, prompt: &str, text: &str) -> Result<()> {
        self.tx(|c| {
            Self::explicit_operator_recovery_in(c,id,text)?;
            Self::check_queue_activation_in(c, &Self::session_in(c, id)?)?;
            let s = Self::session_in(c, id)?;
            if let Some(task) = Self::current_task_in(c, &s)? {
                let open: bool = c.query_row(
                    "WITH RECURSIVE parents(id,parent_id) AS (
                       SELECT id,parent_id FROM tasks WHERE id=?1
                       UNION SELECT t.id,t.parent_id FROM tasks t JOIN parents p ON t.id=p.parent_id)
                     SELECT EXISTS(SELECT 1 FROM routine_runs r JOIN parents p ON p.id=r.task_id WHERE r.status='open')",
                    [task.id], |r| r.get(0))?;
                if open || Self::current_workflow_attempt_in(c, task.id)?.is_some() {
                    Self::acknowledge_current_owner_receipts_in(c,id,task.id)?;
                } else {
                    let terminal: bool = c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE task_id=?1 AND status<>'open')",
                        [task.id], |r| r.get(0))?;
                    if terminal {
                        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",
                            params![format!("routine-ordinary:{id}"), task.id.to_string()])?;
                    }
                }
            }
            Self::check_operator_continuation_in(c, id)?;
            if !text.trim().is_empty() {
                Self::acknowledge_assistant_watch_in(c, id)?;
            }
            Self::set_operator_pending_in(c, id, "resume", prompt)?;
            if !text.trim().is_empty() {
                let parts=Self::pending_parts_in(c,id)?;
                let part=parts.last().ok_or_else(||internal("Recovery continuation missing"))?;
                Self::authorize_delivery_recovery_in(c,id,&part.id)?;
            }
            Self::prioritize_operator_pending_in(c, id)?;
            c.execute("UPDATE sessions SET state='idle',waiting=NULL,nudges=0,
                activity=CASE WHEN state='stopped' AND COALESCE(activity,'') IN ('','Stopped by the operator')
                    THEN 'Queued resume' ELSE activity END WHERE id=?1", [id])?;
            if text.trim().is_empty() && s.waiting.as_deref()==Some("approval_context") {
                c.execute("UPDATE sessions SET state='needs_you',waiting='approval_context' WHERE id=?1",[id])?;
            } else if c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [format!("approval-context-hold:{id}")],|r|r.get::<_,bool>(0))? {
                Self::reconcile_holds_in(c,id)?;
            }
            Self::audit_in(c, "operator", "session.resume", id, text)?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    pub(crate) fn prioritize_operator_pending_in(c: &Connection, id: &str) -> Result<()> {
        let mut parts = Self::pending_parts_in(c, id)?;
        let Some(first) = parts.iter().position(|p| p.operator_input() || matches!(p.kind.as_str(), "agent_message" | "subtasks")) else { return Ok(()) };
        let rest = parts.split_off(first);
        let (mut operator, rest): (Vec<_>, Vec<_>) = rest.into_iter().partition(PendingPart::operator_input);
        if operator.is_empty() {
            return Ok(());
        }
        operator.sort_by_key(|p| (std::cmp::Reverse(p.queue_priority), p.operator_order));
        parts.extend(operator);
        parts.extend(rest);
        Self::write_pending_in(c, id, &parts)
    }

    fn question_holds_in(c: &Connection, id: &str) -> Result<Vec<(String, String, String)>> {
        let mut st = c.prepare(
            "SELECT q.id,q.state,COALESCE(m.value,'') FROM question_sets q
             LEFT JOIN meta m ON m.key='hold-generation:question:'||q.id
             WHERE q.session_id=?1 AND q.state IN ('open','settled')
             ORDER BY CASE q.state WHEN 'open' THEN 0 ELSE 1 END,q.id",
        )?;
        let rows = st.query_map([id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn capture_holds_in(c: &Connection, id: &str) -> Result<HoldSnapshot> {
        let s = Self::session_in(c, id)?;
        Ok(HoldSnapshot {
            questions:Self::question_holds_in(c, id)?.into_iter().map(|(id, _, revision)| (id, revision)).collect(),
            attention:s.attention_message.map(|_| Self::hold_generation_in(c, id, "attention")).transpose()?,
            failure:Self::failure_hold_in(c, id)?,
            message_sources: vec![],
        })
    }

    pub(crate) fn check_queue_quiescent_in(c: &Connection, id: &str, binding: bool) -> Result<()> {
        Self::check_queue_quiescent_with_stopped_in(c,id,binding,false)
    }

    pub(crate) fn check_review_quiescent_in(c: &Connection, id: &str, include_failure: bool) -> Result<()> {
        Self::check_queue_quiescent_in(c,id,false)?;
        let session = Self::session_in(c,id)?;
        if Self::protected_hold_with_failure_in(c,&session,&[],include_failure)?.is_some()
            || session.waiting.as_deref() == Some("message_budget") {
            return Err(conflict("QUEUE_BUSY", "Resolve this conversation's protected holds before Accept"));
        }
        Ok(())
    }

    pub(crate) fn check_queue_quiescent_with_stopped_in(c: &Connection, id: &str, binding: bool, accepted: bool) -> Result<()> {
        let s = Self::session_in(c, id)?;
        let working: bool = c.query_row(
            "WITH RECURSIVE children(id) AS (
               SELECT id FROM sessions WHERE parent_id=?1
               UNION SELECT s.id FROM sessions s JOIN children p ON s.parent_id=p.id)
             SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=?1 AND ended_at IS NULL)
             OR EXISTS(SELECT 1 FROM tasks WHERE owner_session=?1 AND status NOT IN ('done','cancelled'))
             OR EXISTS(SELECT 1 FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL)
             OR EXISTS(SELECT 1 FROM sessions WHERE id IN (SELECT id FROM children)
               AND state!='stopped' AND (state!='idle' OR waiting IS NOT NULL
                 OR attention_message IS NOT NULL OR pending_prompt IS NOT NULL))
             OR EXISTS(SELECT 1 FROM operator_messages m JOIN children k ON k.id=m.session_id
               JOIN sessions s ON s.id=k.id WHERE m.delivered_at IS NULL AND s.state!='stopped')",
            [id], |r| r.get(0))?;
        let current = Self::current_task_in(c, &s)?;
        let children = current.as_ref().map(|t| Self::unfinished_child_in(c, t.id)).transpose()?.flatten().is_some();
        let parts = Self::live_pending_parts_in(c, id, Self::pending_parts_in(c, id)?)?;
        let pending = !Self::applicable_pending_in(c, id, &parts)?.is_empty();
        let held = binding && ((s.state != "idle" && !(accepted && s.state == "stopped")) || s.waiting.is_some()
            || Self::protected_hold_in(c, &s, &[])?.is_some());
        if working || children || pending || held || Self::child_join_needed_in(c, id)? {
            return Err(conflict("QUEUE_BUSY", "The conversation has unfinished work, protected input, holds or continuations"));
        }
        Ok(())
    }

    fn record_child_join_in(c: &Connection, s: &SessionRow) -> Result<()> {
        if s.task_id.is_none() && s.parent_id.is_some() {
            c.execute("INSERT OR REPLACE INTO meta(key,value)
                SELECT ?1,COALESCE(
                    (SELECT value FROM meta WHERE key='child-run-context:'||
                        (SELECT MAX(id) FROM runs WHERE session_id=?3)),
                    (SELECT value FROM meta WHERE key=?2))
                WHERE EXISTS(SELECT 1 FROM meta WHERE key=?2
                    OR key='child-run-context:'||(SELECT MAX(id) FROM runs WHERE session_id=?3))",
                params![format!("child-join-needed:{}", s.id), format!("child-parent-context:{}", s.id), s.id])?;
        }
        Ok(())
    }

    pub(crate) fn child_parent_context_in(c: &Connection, id: &str) -> Result<InputContext> {
        let s = Self::session_in(c, id)?;
        if Self::current_task_in(c, &s)?.is_some() {
            return Self::input_context_in(c, id);
        }
        let saved: Option<String> = c.query_row(
            "SELECT COALESCE(
                (SELECT value FROM meta WHERE key='child-run-context:'||
                    (SELECT MAX(id) FROM runs WHERE session_id=?1)),
                (SELECT value FROM meta WHERE key='child-parent-context:'||?1))",
            [id], |r| r.get(0))?;
        if let Some(value) = saved {
            let join: ChildJoin = serde_json::from_str(&value)?;
            return Ok(join.context);
        }
        match s.parent_id {
            Some(parent) => Self::child_parent_context_in(c, &parent),
            None => Ok(InputContext::Conversation),
        }
    }

    fn child_joins_in(c: &Connection, parent: &str) -> Result<Vec<(String, ChildJoin)>> {
        let mut st = c.prepare("SELECT s.id,m.value FROM sessions s JOIN meta m
            ON m.key='child-join-needed:'||s.id WHERE s.parent_id=?1 AND s.task_id IS NULL")?;
        let rows = st.query_map([parent], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        rows.into_iter().map(|(id, value)| Ok((id, serde_json::from_str(&value)?))).collect()
    }

    pub(crate) fn parents_with_child_results(&self) -> Result<Vec<String>> {
        let c = self.db();
        let mut st = c.prepare("SELECT DISTINCT s.parent_id FROM sessions s JOIN meta m
            ON m.key='child-join-needed:'||s.id WHERE s.parent_id IS NOT NULL AND s.task_id IS NULL")?;
        let ids = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    fn child_join_needed_in(c: &Connection, parent: &str) -> Result<bool> {
        let context = Self::child_parent_context_in(c, parent)?;
        if let InputContext::Mission { task_id, .. } = &context {
            if Self::task_team_closed_in(c, *task_id)? { return Ok(false); }
        }
        Ok(Self::child_joins_in(c, parent)?.iter()
            .any(|(_, join)| join.parent == parent && join.context == context))
    }

    pub(crate) fn queue_child_results(
        &self, parent: &str, occupied: impl Fn(&str) -> bool,
        output: &std::collections::HashMap<String, String>,
    ) -> Result<bool> {
        let queued = self.tx(|c| {
            let p = Self::session_in(c, parent)?;
            let context = Self::input_context_in(c, parent)?;
            let join_context = Self::child_parent_context_in(c, parent)?;
            let closed = match &join_context {
                InputContext::Mission { task_id, .. } => Self::task_team_closed_in(c, *task_id)?,
                InputContext::Conversation => false,
            };
            let mut matching = vec![];
            for (id, join) in Self::child_joins_in(c, parent)? {
                if join.parent != parent || join.context != join_context || closed || p.state == "stopped" {
                    c.execute("DELETE FROM meta WHERE key=?1", [format!("child-join-needed:{id}")])?;
                } else {
                    matching.push(id);
                }
            }
            if matching.is_empty() || p.origin != "launched" { return Ok(false); }
            let mut st = c.prepare("SELECT id FROM sessions WHERE parent_id=?1 AND task_id IS NULL")?;
            let kids = st.query_map([parent], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for id in kids {
                let kid = Self::session_in(c, &id)?;
                if kid.state == "running" || kid.pending_kind.is_some() || occupied(&id) { return Ok(false); }
            }
            let mut results = vec![];
            for id in &matching {
                let kid = Self::session_in(c, id)?;
                let (status, _) = kid.host_status();
                results.push((kid.name.clone(), status.to_owned(), output.get(id).cloned().unwrap_or_default()));
            }
            let scope = match &context {
                InputContext::Mission { task_id, .. } => format!("mission:{task_id}"),
                InputContext::Conversation => format!("conversation:{parent}"),
            };
            Self::set_scoped_pending_in(c, parent, "children", &crate::runner::prompts::children(&results),
                false, Some(&scope))?;
            for id in matching {
                c.execute("DELETE FROM meta WHERE key=?1", [format!("child-join-needed:{id}")])?;
            }
            Ok(true)
        })?;
        if queued { self.notify(); }
        Ok(queued)
    }

    fn failure_hold_in(c: &Connection, id: &str) -> Result<Option<String>> {
        let pending: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("hold-generation:failure:{id}")], |r| r.get(0)).optional()?;
        if pending.is_some() {
            return Ok(pending);
        }
        let session = Self::session_in(c, id)?;
        let current = Self::current_task_in(c, &session)?.map(|t| t.id);
        let latest: Option<(i64, String)> = c.query_row(
            "SELECT id,outcome FROM runs WHERE session_id=?1 AND outcome IS NOT NULL
             AND (?3 OR task_id=?2)
             AND outcome NOT IN ('held','superseded') ORDER BY id DESC LIMIT 1",
            params![id, current, session.task_id.is_none()], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        // A failed start is a hold only when the launch-attempt CAS accepted its error.
        Ok(latest.filter(|(_, outcome)| matches!(outcome.as_str(), "failed" | "timeout" | "interrupted"))
            .map(|(run, outcome)| format!("{outcome}:{run}")))
    }

    fn protected_hold_in(c: &Connection, s: &SessionRow, parts: &[PendingPart]) -> Result<Option<&'static str>> {
        Self::protected_hold_with_failure_in(c, s, parts, true)
    }

    pub(crate) fn review_hold_in(c: &Connection, s: &SessionRow, include_failure: bool) -> Result<Option<&'static str>> {
        Self::protected_hold_with_failure_in(c, s, &[], include_failure)
    }

    fn protected_hold_with_failure_in(c: &Connection, s: &SessionRow, parts: &[PendingPart], include_failure: bool) -> Result<Option<&'static str>> {
        if s.waiting.as_deref()==Some("approval_context") || c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
            [format!("approval-context-hold:{}",s.id)],|r|r.get::<_,bool>(0))? {
            return Ok(Some("approval_context"));
        }
        let disabled: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM agents
            WHERE id=?1 AND builtin='assistant' AND archived=1)", [&s.agent_id], |r| r.get(0))?;
        if disabled {
            return Ok(Some("assistant_disabled"));
        }
        if Self::watch_budget_held_in(c, &s.id)? {
            return Ok(Some("watch_budget"));
        }
        let task = Self::current_task_in(c, s)?.map(|t| t.id);
        let approval: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM approvals WHERE session_id=?1 AND status='pending'
             AND (expires_at IS NULL OR expires_at>?2) AND task_id IS ?3 AND agent_id IS ?4)",
            params![s.id, now_ms(), task, s.agent_id], |r| r.get(0),
        )?;
        if approval {
            return Ok(Some("approval"));
        }
        let parts = Self::applicable_pending_in(c, &s.id, parts)?;
        let mut holds: Vec<_> = parts.into_iter().filter_map(|p| p.accepted_holds).collect();
        let sources: std::collections::BTreeSet<_> = holds.iter().flat_map(|h| h.message_sources.iter().copied()).collect();
        if !sources.is_empty() {
            // A copied reference is not itself an acknowledgement. The source must
            // still be queued, selected for release, or actually delivered.
            let mut st = c.prepare("SELECT m.message_ack FROM operator_messages m WHERE m.session_id=?1
                AND m.context=?2 AND m.queue_id IS NOT NULL AND m.id IN (SELECT value FROM json_each(?3))
                AND (m.delivered_at IS NULL OR m.delivered_via='tool'
                    OR EXISTS(SELECT 1 FROM sessions s,json_each(s.pending_parts) p WHERE s.id=?1 AND p.value->>'$.id'=m.queue_id)
                    OR EXISTS(SELECT 1 FROM runs r,json_each(r.consumed_pending) p WHERE r.session_id=?1
                        AND (r.ended_at IS NULL OR r.activated_at IS NOT NULL) AND p.value->>'$.id'=m.queue_id))")?;
            let rows = st.query_map(params![s.id,serde_json::to_string(&Self::input_context_in(c,&s.id)?)?,
                serde_json::to_string(&sources)?], |r| r.get::<_,String>(0))?;
            for row in rows { holds.push(serde_json::from_str(&row?)?); }
        }
        for (id, state, revision) in Self::question_holds_in(c, &s.id)? {
            if !holds.iter()
                .any(|h| h.questions.iter().any(|q| q.0 == id && q.1 == revision))
            {
                return Ok(Some(if state == "open" { "questions" } else { "settled" }));
            }
        }
        if include_failure {
            if let Some(failure) = Self::failure_hold_in(c, &s.id)? {
                if !holds.iter().any(|h| h.failure.as_ref() == Some(&failure)) {
                    return Ok(Some(if failure.starts_with("interrupted:") { "interrupted" } else { "failed" }));
                }
            }
        }
        if s.attention_message.is_some() && Self::context_matches_in(c, &s.id, s.attention_context.as_ref())? {
            let revision = Self::hold_generation_in(c, &s.id, "attention")?;
            if !holds.iter().any(|h| h.attention.as_ref() == Some(&revision)) {
                return Ok(Some("attention"));
            }
        }
        Ok(None)
    }

    pub(crate) fn reconcile_holds_in(c: &Connection, id: &str) -> Result<()> {
        let s = Self::session_in(c, id)?;
        if s.state != "idle" && (s.state != "needs_you" || !matches!(s.waiting.as_deref(),
            Some("questions" | "settled" | "attention" | "failed" | "interrupted" | "message_budget" | "approval" | "approval_context" | "watch_budget" | "assistant_disabled")))
        {
            return Ok(());
        }
        if matches!(s.waiting.as_deref(), Some("failed" | "interrupted")) && Self::failure_hold_in(c, id)?.is_none() {
            return Ok(());
        }
        let parts = Self::pending_parts_in(c, id)?;
        let parts = Self::live_pending_parts_in(c, id, parts)?;
        let hold = Self::protected_hold_in(c, &s, &parts)?
            .or(if Self::outstanding_message_budget_in(c, &s)? { Some("message_budget") } else { None });
        c.execute("UPDATE sessions SET state=?2,waiting=?3 WHERE id=?1",
            params![id, if hold.is_some() { "needs_you" } else { "idle" }, hold])?;
        Ok(())
    }

    pub(crate) fn set_operator_pending_in(c: &Connection, id: &str, kind: &str, prompt: &str) -> Result<()> {
        let holds = Self::capture_holds_in(c, id)?;
        Self::accept_operator_holds_in(c, id, &holds)?;
        Self::append_pending_in(c, id, kind, prompt, false, None, Some(holds))
    }

    pub(crate) fn accept_operator_holds_in(c: &Connection, id: &str, holds: &HoldSnapshot) -> Result<()> {
        Self::accept_operator_holds_through_in(c, id, holds, None)
    }

    fn accept_operator_holds_through_in(c: &Connection, id: &str, holds: &HoldSnapshot, through: Option<i64>) -> Result<()> {
        // A continuation also authorizes earlier operator input, not future parts or automatic hints.
        let mut parts = Self::pending_parts_in(c, id)?;
        let mut changed = false;
        let context = Self::input_context_in(c, id)?;
        for part in parts.iter_mut().filter(|p| p.operator_input() && p.context.as_ref().is_none_or(|saved| saved == &context)
            && through.is_none_or(|last| p.operator_order.is_none_or(|n| n <= last))) {
            part.accepted_holds.get_or_insert_with(Default::default).inherit(holds);
            changed = true;
        }
        if changed {
            Self::write_pending_in(c, id, &parts)?;
        }
        let mut st = c.prepare("SELECT id,accepted_holds FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL
            AND (?2 IS NULL OR operator_order IS NULL OR operator_order<=?2) AND (context IS NULL OR context=?3)")?;
        let rows = st.query_map(params![id,through,serde_json::to_string(&context)?],
            |r| Ok((r.get::<_,i64>(0)?,r.get::<_,Option<String>>(1)?)))?.collect::<std::result::Result<Vec<_>,_>>()?;
        for (row,saved) in rows {
            let mut previous: HoldSnapshot = saved.map(|s| serde_json::from_str(&s)).transpose()?.unwrap_or_default();
            previous.inherit(holds);
            c.execute("UPDATE operator_messages SET accepted_holds=?2 WHERE id=?1", params![row,serde_json::to_string(&previous)?])?;
        }
        Ok(())
    }

    fn reconcile_restored_operator_holds_in(c: &Connection, id: &str) -> Result<()> {
        let parts = Self::pending_parts_in(c, id)?;
        let context = Self::input_context_in(c, id)?;
        let mut latest = parts.into_iter().filter(|p| p.operator_input() && p.context.as_ref().is_none_or(|saved| saved == &context))
            .filter_map(|p| Some((p.operator_order?, p.accepted_holds?))).max_by_key(|(order, _)| *order);
        let inbox: Option<(i64, String)> = c.query_row(
            "SELECT operator_order,accepted_holds FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL
             AND operator_order IS NOT NULL AND accepted_holds IS NOT NULL
             AND (context IS NULL OR context=?2) ORDER BY operator_order DESC LIMIT 1",
            params![id, serde_json::to_string(&context)?], |r| Ok((r.get(0)?,r.get(1)?)),
        ).optional()?;
        if let Some((order, saved)) = inbox {
            if latest.as_ref().is_none_or(|(last, _)| order > *last) {
                latest = Some((order, serde_json::from_str(&saved)?));
            }
        }
        if let Some((through, holds)) = latest {
            Self::accept_operator_holds_through_in(c, id, &holds, Some(through))?;
        }
        Ok(())
    }

    pub(crate) fn set_pending_in(c: &Connection, id: &str, kind: &str, prompt: &str, publish: bool) -> Result<()> {
        Self::set_scoped_pending_in(c, id, kind, prompt, publish, None)
    }

    pub(crate) fn set_scoped_pending_in(c: &Connection, id: &str, kind: &str, prompt: &str, publish: bool, scope: Option<&str>) -> Result<()> {
        Self::append_pending_in(c, id, kind, prompt, publish, scope, None)
    }

    pub(crate) fn append_pending_in(c: &Connection, id: &str, kind: &str, prompt: &str, publish: bool, scope: Option<&str>, accepted_holds: Option<HoldSnapshot>) -> Result<()> {
        let mut parts = Self::pending_parts_in(c, id)?;
        let generation = scope.map(|scope| Self::pending_generation_in(c, scope, kind)).transpose()?;
        let context = match scope.and_then(|scope| scope.strip_prefix("mission:")) {
            Some(task) => Self::task_context_in(c, Some(&Self::task_in(c,
                task.parse().map_err(|_| bad("Invalid pending mission scope"))?)?))?,
            None => Self::input_context_in(c, id)?,
        };
        let mut part = PendingPart { id:new_uuid(), kind:kind.into(), prompt:prompt.into(), publish, scope:scope.map(str::to_owned),
            generation, accepted_holds, operator_order:None, queue_priority:None,
            context:Some(context) };
        if part.operator_input() {
            part.operator_order = Some(Self::next_operator_order_in(c, id)?);
        }
        parts.push(part);
        Self::write_pending_in(c, id, &parts)?;
        Ok(())
    }

    pub(crate) fn next_operator_order_in(c: &Connection, id: &str) -> Result<i64> {
        Ok(c.query_row(
            "INSERT INTO meta(key,value) VALUES(?1,'1')
             ON CONFLICT(key) DO UPDATE SET value=CAST(value AS INTEGER)+1 RETURNING CAST(value AS INTEGER)",
            [format!("operator-sequence:{id}")], |r| r.get(0),
        )?)
    }

    pub(super) fn append_operator_input_in(c: &Connection, id: &str, prompt: &str, input: OperatorInput) -> Result<()> {
        let mut parts = Self::pending_parts_in(c, id)?;
        let part=new_uuid();
        let priority: Option<i64> = c.query_row("UPDATE operator_messages SET queue_id=?2
            WHERE id=?1 AND queue_id IS NOT NULL RETURNING queue_priority",
            params![input.source,part], |r| r.get(0)).optional()?.flatten();
        Self::link_deferred_part_in(c,id,input.source,&part)?;
        parts.push(PendingPart { id:part, kind:"message".into(), prompt:prompt.into(), publish:false, scope:None,
            generation:None, accepted_holds:input.holds, operator_order:input.order, queue_priority:priority, context:input.context });
        Self::write_pending_in(c, id, &parts)
    }

    fn pending_generation_in(c: &Connection, scope: &str, kind: &str) -> Result<String> {
        let key = format!("pending-generation:{kind}:{scope}");
        c.execute("INSERT OR IGNORE INTO meta(key,value) VALUES(?1,?2)", params![key, new_uuid()])?;
        Ok(c.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))?)
    }

    fn pending_parts_in(c: &Connection, id: &str) -> Result<Vec<PendingPart>> {
        let (prompt, kind, approved, saved): (Option<String>, Option<String>, i64, Option<String>) = c.query_row(
            "SELECT pending_prompt,pending_kind,pending_publish,pending_parts FROM sessions WHERE id=?1",
            [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        )?;
        let Some(prompt) = prompt.filter(|p| !p.trim().is_empty()) else { return Ok(vec![]) };
        if let Some(saved) = saved {
            let mut parts: Vec<PendingPart> = serde_json::from_str(&saved)?;
            if parts.iter().map(|p| p.prompt.as_str()).collect::<Vec<_>>().join("\n\n") == prompt {
                let mut updated = false;
                for part in &mut parts {
                    if part.id.is_empty() {
                        part.id = new_uuid();
                        updated = true;
                    }
                    if part.generation.is_none() {
                        if let Some(scope) = part.scope.as_deref() {
                            part.generation = Some(Self::pending_generation_in(c, scope, &part.kind)?);
                            updated = true;
                        }
                    }
                }
                if updated {
                    Self::write_pending_in(c, id, &parts)?;
                }
                return Ok(parts);
            }
        }
        let mut parts = vec![];
        let cut = approved.saturating_sub(1) as usize;
        if approved > 1 && cut < prompt.len() && prompt.is_char_boundary(cut) {
            parts.push(PendingPart { id:new_uuid(), kind:kind.clone().unwrap_or_else(|| "resume".into()),
                prompt:prompt[..cut].strip_suffix("\n\n").unwrap_or(&prompt[..cut]).into(), publish:false, scope:None, generation:None, accepted_holds:None, operator_order:None, queue_priority:None, context:None });
            parts.push(PendingPart { id:new_uuid(), kind:"message".into(), prompt:prompt[cut..].into(), publish:true, scope:None, generation:None, accepted_holds:None, operator_order:None, queue_priority:None, context:None });
        } else {
            parts.push(PendingPart { id:new_uuid(), kind:kind.unwrap_or_else(|| "resume".into()), prompt, publish:approved > 0, scope:None, generation:None, accepted_holds:None, operator_order:None, queue_priority:None, context:None });
        }
        Self::write_pending_in(c, id, &parts)?;
        Ok(parts)
    }

    fn write_pending_in(c: &Connection, id: &str, parts: &[PendingPart]) -> Result<()> {
        let prompt = parts.iter().map(|p| p.prompt.as_str()).collect::<Vec<_>>().join("\n\n");
        let mut approved = 0;
        let mut offset = 0;
        for p in parts {
            if p.publish {
                approved = offset + 1;
            }
            offset += p.prompt.len() as i64 + 2;
        }
        c.execute(
            "UPDATE sessions SET pending_prompt=?2,pending_kind=?3,pending_publish=?4,pending_parts=?5,updated_at=?6 WHERE id=?1",
            params![id, (!parts.is_empty()).then_some(prompt), parts.first().map(|p| &p.kind),
                approved, (!parts.is_empty()).then(|| serde_json::to_string(parts)).transpose()?, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn pending_scope_live_in(c: &Connection, session: &str, scope: Option<&str>, kind: &str) -> Result<bool> {
        let Some(scope) = scope else { return Ok(true) };
        if let Some(id) = scope.strip_prefix("mission:").and_then(|id| id.parse::<i64>().ok()) {
            let t = Self::task_in(c, id)?;
            return Ok(t.owner_session.as_deref() == Some(session) && !Self::task_team_closed_in(c, id)?
                && (kind != "subtasks" || (matches!(t.status.as_str(), "open" | "active" | "blocked")
                    && Self::unfinished_child_in(c, id)?.is_none())));
        }
        Ok(scope == format!("conversation:{session}"))
    }

    fn live_pending_parts_in(c: &Connection, session: &str, parts: Vec<PendingPart>) -> Result<Vec<PendingPart>> {
        let mut live = vec![];
        for p in parts {
            if Self::pending_part_live_in(c, session, &p)? {
                live.push(p);
            }
        }
        let selected: Option<String> = c.query_row("SELECT message_wake_scope FROM sessions WHERE id=?1", [session], |r| r.get(0))?;
        if selected.is_some() && !Self::pending_scope_live_in(c, session, selected.as_deref(), "agent_message")? {
            c.execute(
                "UPDATE sessions SET message_wake_scope=NULL,message_wake_decision=NULL,
                 state=CASE WHEN state='needs_you' AND waiting='message_budget' THEN 'idle' ELSE state END,
                 waiting=CASE WHEN waiting='message_budget' THEN NULL ELSE waiting END WHERE id=?1", [session],
            )?;
        }
        Ok(live)
    }

    fn pending_part_live_in(c: &Connection, session: &str, part: &PendingPart) -> Result<bool> {
        if let Some(scope) = part.scope.as_deref() {
            let key = format!("pending-generation:{}:{scope}", part.kind);
            let generation: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0)).optional()?;
            if generation != part.generation {
                return Ok(false);
            }
        }
        Self::pending_scope_live_in(c, session, part.scope.as_deref(), &part.kind)
    }

    pub(crate) fn has_pending_join_in(c: &Connection, session: &str, mission: i64) -> Result<bool> {
        let scope = format!("mission:{mission}");
        if Self::pending_parts_in(c, session)?.iter().any(|p| p.kind == "subtasks" && p.scope.as_deref() == Some(&scope)) {
            return Ok(true);
        }
        // A consumed join owns this generation too; failed starts restore its original part.
        let generation = Self::pending_generation_in(c, &scope, "subtasks")?;
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs r,json_each(COALESCE(r.consumed_pending,'[]')) p
             WHERE r.session_id=?1 AND json_extract(p.value,'$.kind')='subtasks'
               AND json_extract(p.value,'$.scope')=?2 AND json_extract(p.value,'$.generation')=?3)",
            params![session, scope, generation], |r| r.get(0),
        )?)
    }

    pub(crate) fn invalidate_task_pending_in(c: &Connection, team: &[i64], mail: bool) -> Result<()> {
        let scopes = team.iter().map(|id| format!("mission:{id}")).collect::<std::collections::HashSet<_>>();
        for scope in &scopes {
            for kind in if mail { &["subtasks", "agent_message"][..] } else { &["subtasks"][..] } {
                c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    params![format!("pending-generation:{kind}:{scope}"), new_uuid()])?;
            }
        }
        let encoded = serde_json::to_string(&scopes)?;
        let mut st = c.prepare(
            "SELECT s.id FROM sessions s WHERE s.message_wake_scope IN (SELECT value FROM json_each(?1))
             OR EXISTS(SELECT 1 FROM json_each(COALESCE(s.pending_parts,'[]')) p
               WHERE json_extract(p.value,'$.scope') IN (SELECT value FROM json_each(?1)))",
        )?;
        let ids = st.query_map([encoded], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        for id in ids {
            let mut parts = Self::pending_parts_in(c, &id)?;
            parts.retain(|p| !(p.scope.as_ref().is_some_and(|s| scopes.contains(s)) && (mail || p.kind == "subtasks")));
            Self::write_pending_in(c, &id, &parts)?;
            if mail {
                c.execute(
                    "UPDATE sessions SET
                     state=CASE WHEN waiting='message_budget' THEN 'idle' ELSE state END,
                     waiting=CASE WHEN waiting='message_budget' THEN NULL ELSE waiting END,
                     message_wake_scope=NULL,message_wake_decision=NULL
                     WHERE id=?1 AND message_wake_scope IN (SELECT value FROM json_each(?2))",
                    params![id, serde_json::to_string(&scopes)?],
                )?;
            }
        }
        Ok(())
    }

    /// Slice 3.5: make a failed workflow task dispatchable again for a
    /// transient retry. The task returns to open with no owner — auto
    /// stays set, so the tick re-dispatches it once the backoff expires
    /// (unlike unassign_task_in, which clears auto). The sessions that
    /// worked on it are detached (their task_id is cleared) and their
    /// stale unscoped start/nudge prompts removed, so a later start_run
    /// cannot re-claim the task through the old session and bypass the
    /// dispatch backoff gate. Detached sessions stuck in
    /// needs_you/waiting failed|ended|blocked return to idle, which is
    /// what a re-bind requires. The result is cleared too: a task that
    /// failed an output_schema check re-runs from scratch.
    pub(crate) fn reset_task_for_retry_in(c: &Connection, task: i64, now: i64) -> Result<()> {
        let sessions = Store::task_current_sessions_in(c, task)?;
        for session in &sessions {
            let mut parts = Self::pending_parts_in(c, &session.id)?;
            parts.retain(|p| !matches!(p.kind.as_str(), "start" | "nudge"));
            Self::write_pending_in(c, &session.id, &parts)?;
            c.execute(
                "UPDATE sessions SET task_id=NULL WHERE id=?1",
                [&session.id],
            )?;
            if session.state == "needs_you"
                && matches!(
                    session.waiting.as_deref(),
                    Some("failed" | "ended" | "blocked")
                )
            {
                c.execute(
                    "UPDATE sessions SET state='idle',waiting=NULL,updated_at=?2 WHERE id=?1",
                    params![session.id, now],
                )?;
            }
        }
        Self::invalidate_task_pending_in(c, &[task], true)?;
        c.execute(
            "UPDATE tasks SET status='open',owner_session=NULL,result=NULL,completed_at=NULL,outcome=NULL,updated_at=?2
             WHERE id=?1 AND status IN ('open','active','blocked','done')",
            params![task, now],
        )?;
        Ok(())
    }

    /// Restore only still-valid work from this failed startup, never from a later run.
    #[cfg(test)]
    pub fn restore_run_pending(&self, run: i64) -> Result<()> {
        self.tx(|c| Self::restore_run_pending_in(c, run))?;
        self.notify();
        Ok(())
    }

    fn restore_run_pending_in(c: &Connection, run: i64) -> Result<()> {
        let (id, saved, outcome): (String, Option<String>, Option<String>) = c.query_row(
            "SELECT session_id,consumed_pending,outcome FROM runs WHERE id=?1", [run], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        )?;
        let released: bool = c.query_row(
            "SELECT activated_at IS NOT NULL OR EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||runs.id)
             FROM runs WHERE id=?1", [run], |r| r.get(0),
        )?;
        if released {
            return Ok(());
        }
        let latest: i64 = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1", [&id], |r| r.get(0))?;
        if latest != run || !matches!(outcome.as_deref(), Some("failed_to_start" | "held" | "superseded")) {
            return Ok(());
        }
        c.execute("UPDATE sessions SET state='idle',waiting=NULL WHERE id=?1 AND state='running'", [&id])?;
        if !Self::startup_callback_current_in(c, &id)? {
            return Ok(());
        }
        let mut restored = Self::live_pending_parts_in(c, &id, serde_json::from_str(saved.as_deref().unwrap_or("[]"))?)?;
        for part in Self::pending_parts_in(c, &id)? {
            if !restored.iter().any(|saved| saved.id == part.id) {
                restored.push(part);
            }
        }
        Self::write_pending_in(c, &id, &restored)?;
        Self::prioritize_operator_pending_in(c, &id)?;
        Self::reconcile_restored_operator_holds_in(c, &id)?;
        if Self::applicable_pending_in(c, &id, &restored)?.iter().any(|p| p.accepted_holds.is_some()) || Self::session_in(c, &id)?.state == "idle" {
            Self::reconcile_holds_in(c, &id)?;
        }
        c.execute("UPDATE runs SET consumed_pending=NULL WHERE id=?1", [run])?;
        Ok(())
    }

    pub fn reject_unreleased_run(&self, run: i64, outcome: &str) -> Result<()> {
        self.tx(|c| {
            let authority_hold=outcome=="approval_context";
            let outcome=if authority_hold {"held"} else {outcome};
            Self::end_run_in(c, run, None, outcome)?;
            if outcome != "stopped_before_start" {
                Self::restore_run_pending_in(c, run)?;
            }
            if authority_hold {
                let identity=Self::native_receipt_identity_in(c,run)?;
                let session=identity["session_id"].as_str().ok_or_else(||internal("Missing native session"))?;
                let context=match identity["task_id"].as_i64() {
                    Some(task_id)=>InputContext::Mission{task_id,assignment:identity["assignment"].as_str()
                        .ok_or_else(||internal("Missing native assignment"))?.into(),
                        connection_id: Self::task_in(c, task_id).ok().and_then(|t| t.connection_id)},
                    None=>InputContext::Conversation,
                };
                Self::hold_native_authority_in(c,session,Some(run),&context)?;
            }
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    /// Remove and return the pending prompt `(kind, prompt, publish)`.
    pub fn take_pending(&self, id: &str) -> Result<Option<(String, String, bool)>> {
        self.tx(|c| {
            let row: (Option<String>, Option<String>, i64) = c.query_row(
                "SELECT pending_prompt,pending_kind,pending_publish FROM sessions WHERE id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            c.execute(
                "UPDATE sessions SET pending_prompt=NULL,pending_kind=NULL,pending_publish=0,pending_parts=NULL WHERE id=?1",
                [id],
            )?;
            Ok(match row {
                (Some(p), k, publish) if !p.trim().is_empty() => {
                    Some((k.unwrap_or_else(|| "resume".into()), p, publish != 0))
                }
                _ => None,
            })
        })
    }

    pub(crate) fn hold_generation_in(c: &Connection, session: &str, kind: &str) -> Result<String> {
        Ok(c.query_row("SELECT value FROM meta WHERE key=?1", [format!("hold-generation:{kind}:{session}")],
            |r| r.get(0)).optional()?.unwrap_or_default())
    }

    pub(crate) fn advance_hold_generation_in(c: &Connection, session: &str, kind: &str) -> Result<()> {
        c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![format!("hold-generation:{kind}:{session}"), new_uuid()])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn set_attention(&self, id: &str, message: &str, url: Option<&str>) -> Result<()> {
        self.set_attention_for_run(id, None, message, url)
    }

    pub fn set_attention_for_run(&self, id: &str, native_run: Option<i64>, message: &str, url: Option<&str>) -> Result<()> {
        if let Some(u) = url {
            if !(u.starts_with("https://") || u.starts_with("http://")) {
                return Err(bad("url must be an http(s) address"));
            }
        }
        self.tx(|c| {
            Self::check_attention_run_in(c, id, native_run)?;
            Self::set_attention_in(c, id, message, url, now_ms())
        })?;
        self.notify();
        Ok(())
    }

    pub(crate) fn set_attention_in(c: &Connection, id: &str, message: &str, url: Option<&str>, now: i64) -> Result<()> {
        let context = Self::input_context_in(c, id)?;
        c.execute(
            "UPDATE sessions SET attention_message=?2,attention_url=?3,updated_at=?4,
             attention_context=?5,
             state=CASE WHEN state='idle' THEN 'needs_you' ELSE state END,
             waiting=CASE WHEN state='idle' THEN 'attention' ELSE waiting END WHERE id=?1",
            params![id, clip(message, 1000), url, now, serde_json::to_string(&context)?],
        )?;
        Self::advance_hold_generation_in(c, id, "attention")
    }

    pub fn clear_attention(&self, id: &str) -> Result<()> {
        self.clear_attention_for_run(id, None)
    }

    pub fn clear_attention_for_run(&self, id: &str, native_run: Option<i64>) -> Result<()> {
        self.tx(|c| {
            Self::check_attention_run_in(c, id, native_run)?;
            let before = Self::session_in(c, id)?;
            c.execute(
                "UPDATE sessions SET attention_message=NULL, attention_url=NULL, attention_context=NULL, updated_at=?2 WHERE id=?1",
                params![id, now_ms()],
            )?;
            Self::advance_hold_generation_in(c, id, "attention")?;
            c.execute(
                "UPDATE sessions SET state='idle',waiting=NULL WHERE id=?1 AND state='needs_you' AND waiting='attention'",
                [id],
            )?;
            if before.waiting.as_deref() == Some("attention") || before.state == "idle" {
                Self::reconcile_holds_in(c, id)?;
            }
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    fn check_attention_run_in(c: &Connection, id: &str, native_run: Option<i64>) -> Result<()> {
        if let Some(run) = native_run {
            Self::check_native_run_in(c, id, run)?;
            let session = Self::session_in(c, id)?;
            let task = Self::call_task_in(c, &session, Some(run), None)?;
            if task.as_ref().map(|t| t.id) != Self::current_task_in(c, &session)?.as_ref().map(|t| t.id) {
                return Err(conflict("RUN_CHANGED", "This native run cannot change another mission's attention"));
            }
        }
        Ok(())
    }

    /// Sessions with a queued prompt that are not running.
    pub fn sessions_with_pending(&self) -> Result<Vec<SessionRow>> {
        self.reconcile_expired_approvals(now_ms())?;
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SESSION_COLS} FROM sessions s JOIN workspaces w ON w.id=s.workspace_id
             WHERE s.pending_prompt IS NOT NULL AND s.origin='launched'
               AND (s.state='idle' OR (s.state='needs_you' AND s.waiting='message_budget'
                 AND s.pending_kind!='agent_message'))
             ORDER BY s.updated_at"
        ))?;
        let rows = st
            .query_map([], session_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut ready = vec![];
        for s in rows {
            match Self::check_queue_activation_in(&db, &s) {
                Err(e) if e.code == "QUEUE_PAUSED" => continue,
                Err(e) => return Err(e),
                Ok(()) => {}
            }
            let parts = Self::pending_parts_in(&db, &s.id)?;
            let parts = Self::deliverable_pending_in(&db, &s.id, &parts)?;
            if let Some(selected) = Self::select_pending(&parts) {
                if Self::protected_hold_in(&db, &s, &parts[..selected.part_ids.len()])?.is_none() {
                    ready.push(s);
                }
            }
        }
        Ok(ready)
    }

    // ---- runs ------------------------------------------------------------

    pub(crate) fn check_native_run_in(c: &Connection, session: &str, run: i64) -> Result<()> {
        let current: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs r WHERE r.id=?1 AND r.session_id=?2
             AND r.outcome IS NULL AND r.ended_at IS NULL
             AND NOT EXISTS(SELECT 1 FROM runs newer WHERE newer.session_id=?2 AND newer.id>r.id))",
            params![run, session], |r| r.get(0),
        )?;
        if !current {
            return Err(conflict("RUN_CHANGED", "This native run is no longer current"));
        }
        Ok(())
    }

    /// Insert a run and mark the session running. `consumed`: the queued prompt this run delivers;
    /// it is removed in the same transaction (anything queued after it stays queued, with a publish
    /// approval only if one of those later parts carried it). Refuses a session the operator stopped
    /// meanwhile. A headless run of a task-bound session needs its task: it takes the task back if
    /// nobody owns it, and is refused if the task went to another session (they'd share a worktree).
    pub fn start_run(&self, session: &str, kind: &str, prompt: &str, permissions: &str, log: &str, consumed: Option<&PendingPrompt>) -> Result<i64> {
        let id = self.tx(|c| {
            let s = Self::session_in(c, session)?;
            Self::check_queue_activation_in(c, &s)?;
            if s.state == "stopped" {
                return Err(conflict("SESSION_STOPPED", "The session was stopped"));
            }
            if kind == "interactive" {
                let reserved: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
                    [format!("terminal-context:{session}")], |r| r.get(0)).optional()?;
                if let Some(reserved) = reserved {
                    let context: InputContext = serde_json::from_str(&reserved)?;
                    if !Self::context_matches_in(c, session, Some(&context))? {
                        return Err(conflict("PENDING_CHANGED", "The terminal reservation belongs to an earlier mission"));
                    }
                }
            }
            let mut delivered = vec![];
            if let Some(done) = consumed {
                let pending = Self::pending_parts_in(c, session)?;
                let count = pending.len();
                let parts = Self::live_pending_parts_in(c, session, pending)?;
                if parts.len() != count {
                    Self::write_pending_in(c, session, &parts)?;
                    return Ok(Err(conflict("PENDING_CHANGED", "Closed or reassigned queued work was discarded; select the remaining queue again")));
                }
                let parts = Self::deliverable_pending_in(c, session, &parts)?;
                if !done.matches(&parts) || Self::select_pending(&parts).is_none_or(|selected| !selected.part_ids.starts_with(&done.part_ids)) {
                    return Err(conflict("PENDING_CHANGED", "Queued instructions changed before launch; select the current queue again"));
                }
                let count = done.part_ids.len();
                delivered.extend_from_slice(&parts[..count]);
                if let Some(last) = delivered.iter().filter_map(|p| p.operator_order).max() {
                    let older: bool = c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL
                         AND (operator_order IS NULL OR operator_order<?2) AND (context IS NULL OR context=?3))",
                         params![session, last, serde_json::to_string(&Self::input_context_in(c, session)?)?], |r| r.get(0),
                    )?;
                    if older {
                        return Err(conflict("PENDING_CHANGED", "Earlier operator input must join the queue before this batch starts"));
                    }
                }
            }
            if kind != "interactive" {
                if let Some(waiting) = Self::protected_hold_in(c, &s, &delivered)? {
                    c.execute("UPDATE sessions SET state='needs_you',waiting=?2 WHERE id=?1", params![session, waiting])?;
                    return Ok(Err(conflict("SESSION_HELD", "The session gained a protected hold before launch")));
                }
                let budget_join = s.waiting.as_deref() == Some("message_budget")
                    && consumed.is_some_and(|p| p.kind != "agent_message");
                if s.state == "needs_you" && !budget_join {
                    return Err(conflict("SESSION_HELD", "The session gained a protected hold before launch"));
                }
            }
            if let Some(done) = consumed {
                let mut parts = Self::pending_parts_in(c, session)?;
                parts.retain(|p| !done.part_ids.contains(&p.id));
                Self::write_pending_in(c, session, &parts)?;
            }
            let now = now_ms();
            let n = c.execute(
                "UPDATE sessions SET state='running', waiting=NULL, updated_at=?2, last_seen_at=?2 WHERE id=?1 AND state!='stopped'",
                params![session, now],
            )?;
            if n == 0 {
                return Err(conflict("SESSION_STOPPED", "The session was stopped"));
            }
            if kind != "interactive" {
                Self::reclaim_task_in(c, session, now)?;
            }
            c.execute(
                "INSERT INTO runs(session_id,kind,prompt,permissions,started_at,log_path,consumed_pending,task_id,resolved_model) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![session, kind, prompt, permissions, now, log,
                    consumed.map(|_| serde_json::to_string(&delivered)).transpose()?,
                    s.task_id, s.model],
            )?;
            let run = c.last_insert_rowid();
            // Slice 3.3: every native execution of a task is one Attempt
            // of that task. A later attempt supersedes a failed one in
            // mission completion; the attempt row is the record of it.
            // A task that no longer exists (stale session) records no
            // attempt rather than failing the launch.
            if let Some(task) = s.task_id {
                if Self::task_in(c, task).is_ok() {
                    Self::open_task_attempt_in(c, task, Some(run), now)?;
                }
            }
            let identity=json!({"run_id":run,"session_id":session,"task_id":s.task_id,
                "sequence":Self::next_native_sequence_in(c)?,
                "assignment":s.task_id.map(|task|Self::assignment_epoch_in(c,task)).transpose()?,
                "workflow_attempt":s.task_id.map(|task|Self::current_workflow_attempt_in(c,task)).transpose()?.flatten()});
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",
                params![format!("native-identity:{run}"),identity.to_string()])?;
            Self::consume_deferred_parts_in(c,session,run,&delivered.iter().map(|p|p.id.clone()).collect::<Vec<_>>())?;
            Self::inherit_assistant_watch_in(c, session, run)?;
            if s.task_id.is_none() {
                if let Some(parent) = s.parent_id.as_deref() {
                    let join = ChildJoin { parent:parent.into(), context:Self::child_parent_context_in(c, parent)? };
                    c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",
                        params![format!("child-run-context:{run}"), serde_json::to_string(&join)?])?;
                }
            }
            Ok(Ok(run))
        })??;
        Ok(id)
    }

    fn reclaim_task_in(c: &Connection, session: &str, now: i64) -> Result<()> {
        let s = Self::session_in(c, session)?;
        let Some(t) = Self::current_task_in(c, &s)? else { return Ok(()) };
        let task = t.id;
        let ordinary = Self::ordinary_routine_work_in(c, session, task)?;
        if Self::task_team_closed_in(c, task)? && !ordinary {
            return Err(conflict("TASK_CLOSED", format!("{} or its team was accepted or cancelled; ask the operator for a follow-up", code(task))));
        }
        // A mission given to another agent since this session worked on it is that agent's now.
        if s.task_id.is_some() && t.agent_id.is_some() && t.agent_id != s.agent_id {
            return Err(conflict(
                "TASK_REASSIGNED",
                format!("{} was given to another agent, so this session can't resume it. Follow up on the mission instead.", code(task)),
            ));
        }
        let epoch = Self::check_task_assignment_in(c, &t, session)?;
        if ordinary && t.owner_session.as_deref().is_none_or(|owner| owner == session) {
            return Ok(());
        }
        match t.owner_session {
            Some(o) if o != session => Err(conflict(
                "TASK_REASSIGNED",
                format!("{} now belongs to another agent session, so this one can't resume it. Stop it, or follow up on the task instead.", code(task)),
            )),
            Some(_) => Ok(()),
            None => {
                c.execute(
                    "UPDATE tasks SET owner_session=?2, status=CASE WHEN status='open' THEN 'active' ELSE status END, updated_at=?3 WHERE id=?1",
                    params![task, session, now],
                )?;
                Ok(())
            }
        }?;
        Self::record_task_assignment_in(c, task, session, epoch.as_deref())
    }

    fn ordinary_routine_work_in(c: &Connection, session: &str, task: i64) -> Result<bool> {
        Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM meta m JOIN routine_runs r
            ON r.task_id=?2 AND r.status<>'open'
            WHERE m.key=?1 AND m.value=CAST(?2 AS TEXT))",
            params![format!("routine-ordinary:{session}"), task], |r| r.get(0))?)
    }

    /// Validate consumed work and live holds while native release shares the database lock.
    pub fn activate_run<T>(&self, session: &str, run: i64, interactive: bool, activate: impl FnOnce() -> Result<T>) -> Result<T> {
        let c = self.db();
        let s = Self::session_in(&c, session)?;
        Self::check_authorized_work_in(&c,"session",session)?;
        if let Some(task)=Self::current_task_in(&c,&s)? {
            Self::check_authorized_work_in(&c,"task",&task.id.to_string())?;
        }
        if let Some(schedule)=&s.schedule_id {
            Self::check_authorized_work_in(&c,"schedule",schedule)?;
        }
        if s.state == "stopped" {
            return Err(conflict("SESSION_STOPPED", "The session was stopped before the native process started"));
        }
        let latest: Option<i64> = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1", [session], |r| r.get(0))?;
        let (saved, outcome): (Option<String>, Option<String>) = c.query_row(
            "SELECT consumed_pending,outcome FROM runs WHERE id=?1 AND session_id=?2", params![run, session], |r| Ok((r.get(0)?,r.get(1)?)),
        )?;
        if latest != Some(run) || outcome.is_some() {
            return Err(conflict("PENDING_CHANGED", "This native startup no longer owns the current run"));
        }
        let receipt = Self::call_task_in(&c, &s, Some(run), None)?;
        if receipt.as_ref().map(|t| t.id) != Self::current_task_in(&c, &s)?.as_ref().map(|t| t.id) {
            return Err(conflict("PENDING_CHANGED", "The native startup belongs to an earlier mission"));
        }
        Self::check_queue_activation_in(&c, &s)?;
        if !interactive {
            let parts: Vec<PendingPart> = serde_json::from_str(saved.as_deref().unwrap_or("[]"))?;
            if let Some(waiting) = Self::protected_hold_in(&c, &s, &parts)? {
                c.execute("UPDATE sessions SET state='needs_you',waiting=?2 WHERE id=?1", params![session, waiting])?;
                return Err(conflict("SESSION_HELD", "A new operator hold appeared before native startup"));
            }
            if s.state == "needs_you" {
                return Err(conflict("SESSION_HELD", "The session gained a protected hold before native startup"));
            }
            for part in &parts {
                let context_matches = Self::context_matches_in(&c, session, part.context.as_ref())?;
                if !Self::pending_part_live_in(&c, session, part)?
                    || (!context_matches && (!part.informational() || parts.iter().any(|p| p.publish))) {
                    return Err(conflict("PENDING_CHANGED", "Consumed team work changed before native startup"));
                }
            }
            if let Some(task) = Self::current_task_in(&c, &s)? {
                Self::check_task_assignment_in(&c, &task, session)?;
                let ordinary = Self::ordinary_routine_work_in(&c, session, task.id)?;
                if (task.owner_session.as_deref() != Some(session) && !(ordinary && task.owner_session.is_none()))
                    || (Self::task_team_closed_in(&c, task.id)? && !ordinary)
                    || (s.task_id.is_some() && task.agent_id.is_some() && task.agent_id != s.agent_id)
                {
                    return Err(conflict("PENDING_CHANGED", "Mission ownership changed before native startup"));
                }
            }
        }
        let uncertainty = format!("activation-pending:{run}");
        Self::validate_deferred_release_in(&c,session)?;
        Self::record_native_input_ceiling_in(&c,&s,run)?;
        let grants = Self::validate_run_grants_in(&c, &s, run, now_ms())?;
        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,'release not yet receipted')", [&uncertainty])?;
        c.execute_batch("SAVEPOINT activate_grants")?;
        if let Err(error) = Self::consume_run_grants_in(&c, &grants, now_ms()) {
            c.execute_batch("ROLLBACK TO activate_grants; RELEASE activate_grants")?;
            c.execute("DELETE FROM meta WHERE key=?1", [&uncertainty])?;
            return Err(error);
        }
        let value = match activate() {
            Ok(value) => value,
            Err(error) => {
                c.execute_batch("ROLLBACK TO activate_grants; RELEASE activate_grants")?;
                if let Err(cleanup) = c.execute("DELETE FROM meta WHERE key=?1", [&uncertainty]) {
                    eprintln!("krino: clearing failed native release {run}: {cleanup}");
                }
                return Err(error);
            }
        };
        // Release already happened. Returning an error here would let the runner retry a live
        // native process as an unstarted attempt. Keep supervision and report uncertain evidence.
        let evidence = c.execute_batch("RELEASE activate_grants").and_then(|_| c.execute("UPDATE runs SET activated_at=COALESCE(activated_at,?2) WHERE id=?1",
            params![run, now_ms()])).and_then(|_| c.execute("DELETE FROM meta WHERE key=?1", [&uncertainty]));
        if let Err(error) = evidence {
            eprintln!("krino: native run {run} released but activation evidence could not be saved: {error}");
        }
        Ok(value)
    }

    /// The queued prompt without removing it (it is consumed when its run starts).
    pub fn peek_pending(&self, id: &str) -> Result<Option<PendingPrompt>> {
        let c = self.db();
        let parts = Self::pending_parts_in(&c, id)?;
        let parts = Self::deliverable_pending_in(&c, id, &parts)?;
        Ok(Self::select_pending(&parts))
    }

    fn select_pending(parts: &[PendingPart]) -> Option<PendingPrompt> {
        let first = parts.first()?;
        let mut text = String::new();
        let mut publish = false;
        let mut units = 0;
        let mut part_ids = vec![];
        for (index, p) in parts.iter().enumerate() {
            if (publish && p.context != first.context)
                || (p.publish && parts[..index].iter().any(|prior| prior.context != p.context)) {
                break;
            }
            let next = p.prompt.encode_utf16().count() + if text.is_empty() { 0 } else { 2 };
            if !text.is_empty() && units + next > 8192 {
                break;
            }
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&p.prompt);
            units += next;
            publish |= p.publish;
            part_ids.push(p.id.clone());
        }
        Some(PendingPrompt { kind:first.kind.clone(), prompt:text, publish, part_ids })
    }

    pub fn set_session_workspace(&self, id: &str, folder: &str) -> Result<()> {
        let ws = self.workspace_id(folder)?;
        self.db().execute(
            "UPDATE sessions SET workspace_id=?2, updated_at=?3 WHERE id=?1",
            params![id, ws, now_ms()],
        )?;
        Ok(())
    }

    pub fn set_external_session_id(&self, id: &str, external_id: &str) -> Result<()> {
        self.db().execute(
            "UPDATE sessions SET external_session_id=?2, updated_at=?3 WHERE id=?1",
            params![id, external_id, now_ms()],
        )?;
        Ok(())
    }

    pub fn set_remote_workdir(&self, id: &str, dir: &str) -> Result<()> {
        self.db().execute(
            "UPDATE sessions SET remote_workdir=?2, updated_at=?3 WHERE id=?1",
            params![id, dir, now_ms()],
        )?;
        Ok(())
    }

    pub fn set_run_pid(&self, run: i64, pid: u32) -> Result<()> {
        self.db()
            .execute("UPDATE runs SET pid=?2 WHERE id=?1", params![run, pid])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn end_run(&self, run: i64, exit_code: Option<i64>, outcome: &str) -> Result<()> {
        self.tx(|c| Self::end_run_in(c, run, exit_code, outcome))
    }

    fn end_run_in(c: &Connection, run: i64, exit_code: Option<i64>, outcome: &str) -> Result<()> {
        let changed = c.execute(
            "UPDATE runs SET ended_at=?2, exit_code=?3, outcome=?4 WHERE id=?1 AND ended_at IS NULL",
            params![run, now_ms(), exit_code, outcome],
        )?;
        // Slice 3.3: closing the run closes the attempt it executed as,
        // whatever the outcome (a held/superseded run never executed, so
        // its attempt is void, not failed). Runs that never end leave
        // their attempt open, which blocks mission completion exactly as
        // an unended receipt does.
        if changed > 0 {
            Self::close_attempt_for_run_in(c, run, now_ms(), outcome)?;
        }
        if changed > 0 && !matches!(outcome, "held" | "superseded") {
            let receipt = c.query_row(&format!("SELECT {RUN_COLS} FROM runs WHERE id=?1"), [run], run_row)?;
            if matches!(outcome,"ok" | "settled") && exit_code==Some(0) && receipt.activated_at.is_some() {
                Self::retire_deferred_turn_in(c,&receipt.session_id,run)?;
            }
            let session = Self::session_in(c, &receipt.session_id)?;
            if session.task_id.is_none() || receipt.task_id == session.task_id {
                c.execute(
                    "DELETE FROM meta WHERE key=(SELECT 'hold-generation:failure:'||r.session_id FROM runs r
                     WHERE r.id=?1 AND NOT EXISTS(SELECT 1 FROM runs newer WHERE newer.session_id=r.session_id AND newer.id>r.id))",
                    [run],
                )?;
            }
        }
        Ok(())
    }

    /// End receipt ownership and choose the continuation from the same coordination snapshot.
    pub fn finish_run(&self, run: i64, exit_code: Option<i64>, outcome: &str, nudge: impl FnOnce(&Names, &TaskRow) -> String) -> Result<SessionRow> {
        self.tx(|c| {
            let (id, kind, ended): (String, String, Option<String>) = c.query_row(
                "SELECT session_id,kind,outcome FROM runs WHERE id=?1", [run], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
            )?;
            let s = Self::session_in(c, &id)?;
            let latest: i64 = c.query_row("SELECT MAX(id) FROM runs WHERE session_id=?1", [&id], |r| r.get(0))?;
            let uncertain: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [format!("activation-pending:{run}")], |r| r.get(0))?;
            let settled: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [format!("result-settlement:{run}")], |r| r.get(0))?;
            let steered = outcome == "steered" && s.state != "stopped" && !settled && !uncertain;
            let outcome = if s.state == "stopped" { "stopped" } else if settled { "settled" } else if uncertain { "interrupted" }
                else if steered { "stopped" } else { outcome };
            Self::end_run_in(c, run, exit_code, outcome)?;
            if latest == run && ended.is_none() {
                Self::record_child_join_in(c, &s)?;
            }
            if settled && outcome == "settled" {
                c.execute("DELETE FROM meta WHERE key=?1", [format!("result-settlement:{run}")])?;
                return Ok(s);
            }
            let receipt = Self::call_task_in(c, &s, Some(run), None)?;
            if latest != run || ended.is_some()
                || (s.task_id.is_some() && receipt.as_ref().map(|t| t.id) != s.task_id) {
                return Ok(s);
            }
            if matches!(outcome, "failed" | "timeout" | "interrupted") {
                if let Some(task) = receipt.as_ref().filter(|t| matches!(t.status.as_str(), "open" | "active")) {
                    Self::fire_watches_for_task_in(c, task.id, "failed", now_ms())?;
                }
            }
            let terminal = kind == "interactive";
            let mut state = "idle";
            let mut waiting = None;
            let mut activity = terminal.then(|| if outcome == "ok" { "Terminal closed".into() } else { "Terminal exited unsuccessfully".into() });
            if outcome == "stopped" && !steered {
                state = "stopped";
                Self::write_pending_in(c, &id, &[])?;
                if let Some(task) = s.task_id {
                    Self::unassign_task_in(c, task, &id)?;
                }
                activity = Some("Stopped by the operator".into());
            } else {
                let pending = Self::pending_parts_in(c, &id)?;
                let count = pending.len();
                let pending = Self::live_pending_parts_in(c, &id, pending)?;
                if pending.len() != count {
                    Self::write_pending_in(c, &id, &pending)?;
                }
                let inbox: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL
                     AND (context IS NULL OR context=?2))",
                    params![id, serde_json::to_string(&Self::input_context_in(c, &id)?)?], |r| r.get(0),
                )?;
                let operator_pending = Self::applicable_pending_in(c, &id, &pending)?.iter().any(PendingPart::operator_input);
                if let Some(hold) = Self::protected_hold_in(c, &s, &pending)? {
                    state = "needs_you";
                    waiting = Some(hold);
                    if hold == "failed" && !terminal {
                        activity = Some(if outcome == "timeout" { "Stopped: the run exceeded its time limit".into() }
                            else { format!("Exited with code {}", exit_code.map(|c| c.to_string()).unwrap_or_else(|| "?".into())) });
                    }
                } else if !inbox && !operator_pending
                    && receipt.as_ref().is_some_and(|t| s.task_id.is_some() && t.status == "blocked") {
                    state = "needs_you";
                    waiting = Some("blocked");
                    activity = Some("Waiting for the mission blocker to be resolved".into());
                } else if !terminal {
                    let pending = Self::deliverable_pending_in(c, &id, &pending)?;
                    if !pending.is_empty() || inbox || Self::has_direct_mail_in(c, &s)? {
                        // Queued work is the continuation, not a stalled turn needing a nudge.
                    } else if s.waiting.as_deref() == Some("reply") {
                        waiting = Some("reply");
                        activity = Some("Waiting for a reply".into());
                    } else if let Some(task) = receipt.filter(|_| s.task_id.is_some()) {
                        match task.status.as_str() {
                            "open" | "active" => {
                                let unfinished: i64 = c.query_row(
                                    "SELECT COUNT(*) FROM tasks WHERE parent_id=?1 AND status NOT IN ('done','cancelled')", [task.id], |r| r.get(0),
                                )?;
                                if unfinished > 0 {
                                    activity = Some(format!("Waiting for {unfinished} subtask(s)"));
                                } else if s.nudges < 1 {
                                    c.execute("UPDATE sessions SET nudges=nudges+1 WHERE id=?1", [&id])?;
                                    Self::set_pending_in(c, &id, "nudge", &nudge(&Self::settings_in(c)?.names(), &task), false)?;
                                } else {
                                    state = "needs_you";
                                    waiting = Some("ended");
                                }
                            }
                            "blocked" => { state = "needs_you"; waiting = Some("blocked"); }
                            _ => {}
                        }
                    } else {
                        let children: i64 = c.query_row(
                            "SELECT COUNT(*) FROM sessions WHERE parent_id=?1 AND (state='running' OR pending_kind IS NOT NULL)", [&id], |r| r.get(0),
                        )?;
                        if children > 0 {
                            activity = Some(format!("Waiting for {children} session(s)"));
                        }
                    }
                }
                if state == "idle" && Self::outstanding_message_budget_in(c, &s)? {
                    state = "needs_you";
                    waiting = Some("message_budget");
                }
            }
            c.execute("UPDATE sessions SET state=?2,waiting=?3,updated_at=?4 WHERE id=?1",
                params![id, state, waiting, now_ms()])?;
            if let Some(activity) = activity {
                c.execute("UPDATE sessions SET activity=?2,activity_at=?3,last_seen_at=?3 WHERE id=?1",
                    params![id, clip(&activity, 300), now_ms()])?;
            }
            if steered {
                let names = Self::settings_in(c)?.names();
                Self::inbox_to_pending_in(c, &id, &|msgs| crate::runner::prompts::messages(&names, msgs))?;
            }
            Self::session_in(c, &id)
        })
    }

    pub fn runs(&self, session: &str) -> Result<Vec<RunRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {RUN_COLS} FROM runs WHERE session_id=?1 ORDER BY id"
        ))?;
        let rows = st
            .query_map([session], run_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    #[cfg(test)]
    pub fn run(&self, id: i64) -> Result<RunRow> {
        Ok(self.db().query_row(
            &format!("SELECT {RUN_COLS} FROM runs WHERE id=?1"),
            [id],
            run_row,
        )?)
    }

    /// Runs that actually started, excluding rejected or stopped startup attempts.
    pub fn run_count(&self, session: &str) -> Result<i64> {
        Self::run_count_in(&self.db(), session)
    }

    pub(crate) fn run_count_in(c: &Connection, session: &str) -> Result<i64> {
        Ok(c.query_row(
            "SELECT COUNT(*) FROM runs WHERE session_id=?1 AND COALESCE(outcome,'') NOT IN ('failed_to_start','held','superseded','stopped_before_start')",
            [session],
            |r| r.get(0),
        )?)
    }

    /// Mark runs left open by a previous process and their sessions as interrupted.
    pub fn recover_interrupted(&self) -> Result<Vec<String>> {
        let ids = self.tx(|c| {
            let mut rejected = c.prepare(
                "SELECT r.id FROM runs r JOIN sessions s ON s.id=r.session_id
                 WHERE s.state='running' AND r.outcome IN ('held','superseded')
                   AND r.activated_at IS NULL AND r.consumed_pending IS NOT NULL
                   AND r.id=(SELECT MAX(id) FROM runs WHERE session_id=s.id)
                   AND NOT EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||r.id)")?;
            let rejected = rejected.query_map([], |r| r.get::<_, i64>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for run in rejected {
                Self::restore_run_pending_in(c, run)?;
            }
            c.execute(
                "WITH RECURSIVE team(id) AS (
                   SELECT task_id FROM routine_runs WHERE status='open'
                   UNION SELECT t.id FROM tasks t JOIN team p ON t.parent_id=p.id)
                 UPDATE sessions SET state='idle' WHERE state='running'
                   AND task_id IN (SELECT id FROM team)
                   AND NOT EXISTS(SELECT 1 FROM runs WHERE session_id=sessions.id AND ended_at IS NULL)
                   AND EXISTS(SELECT 1 FROM runs r WHERE r.session_id=sessions.id
                     AND r.id=(SELECT MAX(id) FROM runs WHERE session_id=sessions.id)
                     AND r.outcome='ok' AND r.exit_code=0
                     AND NOT EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||r.id))",
                [],
            )?;
            let mut st = c.prepare("SELECT DISTINCT r.session_id FROM runs r JOIN sessions s ON s.id=r.session_id
                WHERE r.ended_at IS NULL AND s.state<>'stopped'")?;
            let mut ids: Vec<String> = st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut st2 = c.prepare("SELECT id FROM sessions WHERE state='running'")?;
            for id in st2.query_map([], |r| r.get::<_, String>(0))? {
                let id = id?;
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
            let now = now_ms();
            c.execute(
                "UPDATE runs SET ended_at=?1, outcome=CASE WHEN
                 EXISTS(SELECT 1 FROM sessions s WHERE s.id=runs.session_id AND s.state='stopped')
                 THEN 'stopped' ELSE 'interrupted' END WHERE ended_at IS NULL",
                [now],
            )?;
            // Slice 3.3: this path ends runs without end_run_in, so close
            // the attempts those runs executed as too — same outcome
            // mapping, settled from the run row itself.
            c.execute(
                "UPDATE task_attempts SET ended_at=(SELECT ended_at FROM runs r WHERE r.id=task_attempts.run_id),
                 error=CASE (SELECT outcome FROM runs r WHERE r.id=task_attempts.run_id)
                   WHEN 'failed' THEN 'native run ended failed' WHEN 'timeout' THEN 'native run ended timeout'
                   WHEN 'interrupted' THEN 'native run ended interrupted' ELSE NULL END,
                 status=CASE (SELECT outcome FROM runs r WHERE r.id=task_attempts.run_id)
                   WHEN 'ok' THEN 'succeeded' WHEN 'settled' THEN 'succeeded'
                   WHEN 'failed' THEN 'failed' WHEN 'timeout' THEN 'failed' WHEN 'interrupted' THEN 'failed'
                   ELSE 'cancelled' END
                 WHERE ended_at IS NULL AND run_id IS NOT NULL
                   AND EXISTS(SELECT 1 FROM runs r WHERE r.id=task_attempts.run_id AND r.ended_at IS NOT NULL)",
                [],
            )?;
            for id in &ids {
                Self::record_child_join_in(c, &Self::session_in(c, id)?)?;
                c.execute(
                    "INSERT OR REPLACE INTO meta(key,value)
                     SELECT 'hold-generation:failure:'||id,?2 FROM sessions WHERE id=?1 AND origin='launched'",
                    params![id, format!("interrupted:{}", new_uuid())],
                )?;
                c.execute(
                    "UPDATE sessions SET state=CASE WHEN origin='launched' THEN 'needs_you' ELSE 'idle' END,
                     waiting=CASE WHEN origin='launched' THEN 'interrupted' ELSE NULL END, updated_at=?2 WHERE id=?1",
                    params![id, now],
                )?;
                Self::audit_in(c, "krino", "session.interrupted", id, "service restarted during a run")?;
            }
            Ok(ids)
        })?;
        self.reconcile_routines(now_ms())?;
        Ok(ids)
    }

    /// Recent assistant messages of a session (from the event log), oldest first.
    pub fn session_output(&self, session: &str, max_turns: usize) -> Result<(Vec<Value>, Option<String>)> {
        let events = self.session_events(session, 0, 2000)?;
        let mut messages: Vec<(String, String, String)> = vec![]; // role, text, at
        let mut current: Option<(String, String, String)> = None;
        let mut last_at = None;
        for e in &events {
            let at = e["at"].as_str().unwrap_or_default().to_owned();
            last_at = Some(at.clone());
            match e["type"].as_str().unwrap_or("") {
                "TEXT_MESSAGE_START" => current = Some(("assistant".into(), String::new(), at)),
                "TEXT_MESSAGE_CONTENT" => {
                    if let Some(c) = current.as_mut() {
                        c.1.push_str(e["delta"].as_str().unwrap_or(""));
                    }
                }
                "TEXT_MESSAGE_END" => {
                    if let Some(c) = current.take() {
                        if !c.1.trim().is_empty() {
                            messages.push(c);
                        }
                    }
                }
                "CUSTOM" if e["name"] == "krino.prompt" => {
                    let text = e["value"]["text"].as_str().unwrap_or("").to_owned();
                    messages.push(("user".into(), text, at));
                }
                _ => {}
            }
        }
        // Keep the last `max_turns` user/assistant exchanges.
        let mut turns_seen = 0;
        let mut start = 0;
        for (i, m) in messages.iter().enumerate().rev() {
            if m.0 == "user" {
                turns_seen += 1;
                if turns_seen == max_turns {
                    start = i;
                    break;
                }
            }
        }
        let out = messages[start..]
            .iter()
            .map(|(role, text, at)| json!({"role": role, "text": clip(text, 8000), "at": at}))
            .collect();
        Ok((out, last_at))
    }

    pub fn last_assistant_message(&self, session: &str) -> Result<Option<String>> {
        let (msgs, _) = self.session_output(session, 1)?;
        Ok(msgs
            .iter()
            .rev()
            .find(|m| m["role"] == "assistant")
            .and_then(|m| m["text"].as_str().map(str::to_owned)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    #[test]
    fn round2_native_activation_rechecks_durable_authority() {
        for drift in ["none","mcp","default","workspace"] {
            if drift=="workspace" && !cfg!(windows) { continue; }
            let (s,d)=test_store();
            s.ensure_builtins("copilot",&d.path().join("assistant")).unwrap();
            let project=d.path().join("project");
            let replacement=d.path().join("replacement");
            std::fs::create_dir(&project).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            let mut scope=Store::mutation_authority_in(&s.db()).unwrap();
            scope["approved"]=json!(true);
            let owner=Store::with_mutation_authority(Some(scope),||s.create_session(NewSession {
                name:"Approved worker".into(),workspace:project.to_string_lossy().into(),origin:"launched",
                tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),
                prompt:Some("Work".into()),..Default::default()
            })).unwrap();
            let pending=s.peek_pending(&owner.id).unwrap().unwrap();
            let run=s.start_run(&owner.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
            match drift {
                "mcp" => { s.update_agent("writer",&json!({"mcp_off":["private"]}),"operator").unwrap(); },
                "default" => { s.update_settings(&json!({"default_permissions":"autopilot"})).unwrap(); },
                "workspace" => {
                    #[cfg(windows)] {
                        std::fs::remove_dir(&project).unwrap();
                        assert!(crate::runner::quiet_test_command("cmd").args(["/c","mklink","/J"])
                            .arg(&project).arg(&replacement).output().unwrap().status.success());
                    }
                },
                _ => {}
            }
            let mut released=false;
            let result=s.activate_run(&owner.id,run,false,|| { released=true;Ok(()) });
            if drift=="none" { result.unwrap();assert!(released); }
            else {
                assert_eq!(result.unwrap_err().code,"APPROVAL_CONTEXT_CHANGED");
                assert!(!released,"native activation must fail before release");
            }
            #[cfg(windows)] if drift=="workspace" { std::fs::remove_dir(&project).unwrap(); }
        }
    }

    fn receipt_mission(s: &Store, dir: &std::path::Path, title: &str) -> TaskRow {
        s.create_tasks(vec![NewTask { workspace:dir.to_string_lossy().into(), title:title.into(),
            priority:"p2".into(), created_by:"operator".into(), ..Default::default() }]).unwrap().remove(0)
    }

    fn receipt_bind(s: &Store, session: &str, task: i64) {
        s.db().execute("UPDATE sessions SET task_id=?2,state='idle',waiting=NULL WHERE id=?1", params![session, task]).unwrap();
        s.claim_task(task, session).unwrap();
    }

    #[test]
    fn m4_outcome_blocked_settlement_preserves_operator_continuations() {
        for kind in ["start", "interactive"] {
            for input in ["inbox", "pending", "automatic"] {
                let (s, d) = test_store();
                let task = receipt_mission(&s, d.path(), "Blocked work");
                let owner = new_session(&s, d.path(), "worker", None);
                s.take_pending(&owner.id).unwrap();
                receipt_bind(&s, &owner.id, task.id);
                let run = s.start_run(&owner.id, kind, "Work", "guarded", "", None).unwrap();
                s.activate_run(&owner.id, run, kind == "interactive", || Ok(())).unwrap();
                s.update_task(task.id, Some(&owner.id), "Need access", Some("blocked")).unwrap();
                if input == "automatic" {
                    s.set_pending(&owner.id, "nudge", "Automatic reminder", false).unwrap();
                } else {
                    s.queue_operator_message(&owner.id, "Access granted; continue", false, |m| m.join("\n")).unwrap();
                    if input == "pending" {
                        assert!(s.inbox_to_pending(&owner.id, |m| m.join("\n")).unwrap());
                    }
                }
                s.finish_run(run, Some(0), "ok", |_, _| panic!("must not nudge a blocked mission")).unwrap();
                s.inbox_to_pending(&owner.id, |m| m.join("\n")).unwrap();
                let ready = s.sessions_with_pending().unwrap().iter().any(|session| session.id == owner.id);
                if input == "automatic" {
                    assert!(!ready);
                    assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("blocked"));
                    continue;
                }
                assert!(ready, "{kind}/{input}: operator continuation was stranded");
                let pending = s.peek_pending(&owner.id).unwrap().unwrap();
                assert_eq!(pending.prompt, "Access granted; continue");
                let next = s.start_run(&owner.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                s.activate_run(&owner.id, next, false, || Ok(())).unwrap();
                assert_eq!(s.task(task.id).unwrap().status, "blocked", "operator continuation must not silently complete the mission");
                let finished = s.finish_run(next, Some(0), "ok", |_, _| panic!("must not nudge after the operator turn")).unwrap();
                assert_eq!(finished.waiting.as_deref(), Some("blocked"));
            }
        }
    }

    #[test]
    fn m4_outcome_blocked_operator_continuation_preserves_new_protected_holds() {
        for hold in ["questions", "attention", "failed"] {
            let (s, d) = test_store();
            let task = receipt_mission(&s, d.path(), "Blocked work");
            let owner = new_session(&s, d.path(), "worker", None);
            s.take_pending(&owner.id).unwrap();
            receipt_bind(&s, &owner.id, task.id);
            let run = s.start_run(&owner.id, "start", "Work", "guarded", "", None).unwrap();
            s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
            s.update_task(task.id, Some(&owner.id), "Need access", Some("blocked")).unwrap();
            s.queue_operator_message(&owner.id, "Access granted; continue", false, |m| m.join("\n")).unwrap();
            match hold {
                "questions" => { s.publish_questions(&owner.id, &json!({"title":"New decision", "questions":[{"id":"q","headline":"Proceed?"}]})).unwrap(); }
                "attention" => s.set_attention(&owner.id, "New approval needed", None).unwrap(),
                _ => {}
            }
            s.finish_run(run, Some(if hold == "failed" { 1 } else { 0 }),
                if hold == "failed" { "failed" } else { "ok" }, |_, _| panic!("must not nudge")).unwrap();
            assert!(s.inbox_to_pending(&owner.id, |m| m.join("\n")).unwrap());
            assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some(hold));
            assert!(!s.sessions_with_pending().unwrap().iter().any(|session| session.id == owner.id));
        }
    }

    #[test]
    fn m3_receipt_review_automatic_context_never_shares_cross_mission_approval() {
        for kind in ["agent_message", "subtasks"] {
            for historical_first in [false, true] {
                let (s, d) = test_store();
                let a = receipt_mission(&s, d.path(), "A");
                let owner = new_session(&s, d.path(), "lane", None);
                s.take_pending(&owner.id).unwrap();
                receipt_bind(&s, &owner.id, a.id);
                let b = receipt_mission(&s, d.path(), "B");
                receipt_bind(&s, &owner.id, b.id);
                let automatic = || s.tx(|c| Store::set_scoped_pending_in(c, &owner.id, kind,
                    "Historical A", false, Some(&format!("mission:{}", a.id)))).unwrap();
                if historical_first { automatic(); }
                s.set_pending(&owner.id, "message", "Approved B", true).unwrap();
                if !historical_first { automatic(); }
                let parts = Store::pending_parts_in(&s.db(), &owner.id).unwrap();
                assert!(parts.iter().all(|p| p.context.is_some()), "new automatic context must be explicit");
                assert!(parts.iter().filter(|p| p.informational()).all(|p|
                    matches!(p.context, Some(InputContext::Mission { task_id, .. }) if task_id == a.id)));
                let first = s.peek_pending(&owner.id).unwrap().unwrap();
                assert!(!(first.prompt.contains("Historical A") && first.publish));
                let run = s.start_run(&owner.id, &first.kind, &first.prompt, "guarded", "", Some(&first)).unwrap();
                s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
                s.end_run(run, Some(0), "ok").unwrap();
                s.set_state(&owner.id, "idle", None).unwrap();
                let second = s.peek_pending(&owner.id).unwrap().unwrap();
                assert!(!(second.prompt.contains("Historical A") && second.publish));
                assert_ne!(first.publish, second.publish);
                let run = s.start_run(&owner.id, &second.kind, &second.prompt, "guarded", "", Some(&second)).unwrap();
                s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
                assert!(s.peek_pending(&owner.id).unwrap().is_none());
            }
        }
    }

    #[test]
    fn m3_receipt_review_historical_and_b_nonpublishing_delivery_remain_usable() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.tx(|c| Store::set_scoped_pending_in(c, &owner.id, "agent_message",
            "Historical A", false, Some(&format!("mission:{}", a.id)))).unwrap();
        s.set_pending(&owner.id, "message", "B words", false).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        assert!(pending.prompt.contains("Historical A") && pending.prompt.contains("B words"));
        assert!(!pending.publish);
        let run = s.start_run(&owner.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        assert_eq!(s.run(run).unwrap().task_id, Some(b.id));
    }

    #[test]
    fn m3_receipt_review_retained_a_pending_does_not_suppress_b_nudge() {
        review_retained_input_nudge(false);
    }

    #[test]
    fn m3_receipt_review_retained_a_inbox_does_not_suppress_b_nudge() {
        review_retained_input_nudge(true);
    }

    fn review_retained_input_nudge(inbox: bool) {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        if inbox {
            s.queue_operator_message(&owner.id, "A only", false, |m| m.join("\n")).unwrap();
        } else {
            s.set_pending(&owner.id, "message", "A only", false).unwrap();
        }
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.set_pending(&owner.id, "message", "B input", false).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let run = s.start_run(&owner.id, "message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        s.finish_run(run, Some(0), "ok", |_, t| format!("Nudge {}", t.code())).unwrap();
        let nudge = s.peek_pending(&owner.id).unwrap().expect("B must not silently stall");
        assert_eq!(nudge.prompt, format!("Nudge {}", b.code()));
        assert_eq!(nudge.kind, "nudge");
    }

    #[test]
    fn m3_receipt_review_uncertain_release_blocks_never_started_edits() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        let run = s.start_run(&owner.id, "start", "A", "guarded", "", None).unwrap();
        s.db().execute_batch("CREATE TRIGGER reject_activation BEFORE UPDATE OF activated_at ON runs
            BEGIN SELECT RAISE(FAIL,'evidence unavailable'); END;").unwrap();
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        assert_eq!(s.run(run).unwrap().activated_at, None);
        s.unassign_task(a.id, &owner.id).unwrap();
        assert!(s.task_has_run(a.id).unwrap(), "uncertain live work is unsafe to edit");
        assert_eq!(s.edit_task(a.id, &json!({"brief":"replacement"}), "operator").unwrap_err().code, "TASK_STARTED");
        assert_eq!(s.task(a.id).unwrap().brief, "");
    }

    #[test]
    fn m3_receipt_unbound_midturn_take_mission_finishes_cleanly() {
        for (outcome, exit_code, state, waiting) in [
            ("ok", 0, "idle", None),
            ("failed", 1, "needs_you", Some("failed")),
            ("timeout", 1, "needs_you", Some("failed")),
        ] {
            let (s, d) = test_store();
            let a = receipt_mission(&s, d.path(), "A");
            let owner = new_session(&s, d.path(), "manual", None);
            s.take_pending(&owner.id).unwrap();
            s.claim_task(a.id, &owner.id).unwrap();
            let run = s.start_run(&owner.id, "start", "A", "guarded", "", None).unwrap();
            s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
            s.db().execute("UPDATE tasks SET status='done' WHERE id=?1", [a.id]).unwrap();
            let b = receipt_mission(&s, d.path(), "B");
            s.claim_task(b.id, &owner.id).unwrap();
            assert!(s.session(&owner.id).unwrap().task_id.is_none());
            assert_eq!(s.current_task(&s.session(&owner.id).unwrap()).unwrap().unwrap().id, b.id);
            assert_eq!(s.call_task(&s.session(&owner.id).unwrap(), Some(run), None).unwrap().unwrap().id, b.id,
                "an unbound manual turn must see its newly claimed mission");
            s.set_meta(&format!("hold-generation:failure:{}", owner.id), "failed:old").unwrap();

            let finished = s.finish_run(run, Some(exit_code), outcome, |_, _| panic!("unbound work must not nudge a mission")).unwrap();
            assert_eq!(finished.state, state, "{outcome}");
            assert_eq!(finished.waiting.as_deref(), waiting, "{outcome}");
            assert_eq!(s.run(run).unwrap().task_id, None, "an unbound receipt must remain taskless");
            let stale_hold: bool = s.db().query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [format!("hold-generation:failure:{}", owner.id)], |r| r.get(0)).unwrap();
            assert!(!stale_hold, "the live unbound run must replace the old failure generation");
            assert!(s.peek_pending(&owner.id).unwrap().is_none());
        }
    }

    #[test]
    fn m3_receipt_native_identity_and_activation_survive_handover() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        let run = s.start_run(&owner.id, "start", "A", "guarded", "", None).unwrap();
        let run_a = s.run(run).unwrap();
        assert_eq!(run_a.task_id, Some(a.id));
        assert_eq!(run_a.activated_at, None);
        assert!(!s.task_has_run(a.id).unwrap());
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        assert!(s.run(run).unwrap().activated_at.is_some());
        assert!(s.run(run).unwrap().to_json()["activated_at"].as_str().unwrap().ends_with('Z'));
        assert!(s.task_has_run(a.id).unwrap());
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        let current = s.session(&owner.id).unwrap();
        assert!(!s.task_has_run(b.id).unwrap());
        assert_eq!(s.call_task(&current, Some(run), None).unwrap().unwrap().id, a.id);
        assert_eq!(s.call_task(&current, None, Some(a.id)).unwrap().unwrap().id, a.id);
        assert_eq!(s.current_task(&s.session(&owner.id).unwrap()).unwrap().unwrap().id, b.id);
        s.set_pending(&owner.id, "message", "B approval", true).unwrap();
        s.set_attention(&owner.id, "B hold", None).unwrap();
        s.finish_run(run, Some(1), "failed", |_, _| panic!("must not nudge B")).unwrap();
        assert_eq!(s.session(&owner.id).unwrap().attention_message.as_deref(), Some("B hold"));
        assert!(s.peek_pending(&owner.id).unwrap().unwrap().publish);
        assert!(s.task(b.id).unwrap().owner_session.is_some());
    }

    #[test]
    fn m3_receipt_failed_activation_and_legacy_null_stay_distinct() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        let a = receipt_mission(&s, d.path(), "A");
        receipt_bind(&s, &owner.id, a.id);
        let run = s.start_run(&owner.id, "start", "A", "guarded", "", None).unwrap();
        assert!(s.activate_run(&owner.id, run, false, || Err::<(), _>(bad("release failed"))).is_err());
        assert_eq!(s.run(run).unwrap().activated_at, None);
        s.db().execute("UPDATE runs SET task_id=NULL WHERE id=?1", [run]).unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        assert!(s.call_task(&s.session(&owner.id).unwrap(), Some(run), None).unwrap().is_none());
        assert!(!s.task_has_run(b.id).unwrap());
        assert_eq!(s.run(run).unwrap().task_id, None);
    }

    #[test]
    fn m3_receipt_committed_pending_cannot_transfer_words_or_approval() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        s.set_pending(&owner.id, "message", "Only A may publish", true).unwrap();
        let old = s.peek_pending(&owner.id).unwrap().unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        assert!(s.start_run(&owner.id, "message", &old.prompt, "guarded", "", Some(&old)).is_err());
        assert!(s.peek_pending(&owner.id).unwrap().is_none());
        s.set_pending(&owner.id, "start", "Only B words", false).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        assert_eq!(pending.prompt, "Only B words");
        assert!(!pending.publish);
    }

    #[test]
    fn m3_receipt_taskless_input_and_inbox_are_not_later_mission_authority() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        s.set_pending(&owner.id, "message", "Taskless approval", true).unwrap();
        s.queue_operator_message(&owner.id, "Taskless inbox", false, |m| m.join("\n")).unwrap();
        let saved: String = s.db().query_row("SELECT context FROM operator_messages WHERE session_id=?1", [&owner.id], |r| r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<InputContext>(&saved).unwrap(), InputContext::Conversation);
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        assert!(s.take_tool_messages(&owner.id, None).unwrap().1.is_empty());
        assert!(s.has_operator_messages(&owner.id).unwrap(), "mismatched inbox remains durable");
        assert!(s.peek_pending(&owner.id).unwrap().is_none());
    }

    #[test]
    fn m3_receipt_attention_and_terminal_reservation_snapshot_mission() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        s.set_attention(&owner.id, "A needs approval", None).unwrap();
        let saved: String = s.db().query_row("SELECT attention_context FROM sessions WHERE id=?1", [&owner.id], |r| r.get(0)).unwrap();
        assert!(matches!(serde_json::from_str::<InputContext>(&saved).unwrap(), InputContext::Mission { task_id, .. } if task_id == a.id));
        s.clear_attention(&owner.id).unwrap();
        s.reopen_for_terminal(&owner.id).unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        assert!(s.start_run(&owner.id, "interactive", "reserved A", "interactive", "", None).is_err());
        assert!(s.runs(&owner.id).unwrap().is_empty());
    }

    #[test]
    fn attention_generation_changes_only_when_attention_is_raised_or_cleared() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "lane", None);
        s.set_attention(&owner.id, "First question", None).unwrap();
        let first = Store::hold_generation_in(&s.db(), &owner.id, "attention").unwrap();
        s.set_attention(&owner.id, "First question", None).unwrap();
        let raised_again = Store::hold_generation_in(&s.db(), &owner.id, "attention").unwrap();
        assert_ne!(first, raised_again);
        s.clear_attention(&owner.id).unwrap();
        let cleared = Store::hold_generation_in(&s.db(), &owner.id, "attention").unwrap();
        assert_ne!(raised_again, cleared);
        s.set_attention(&owner.id, "Later question", None).unwrap();
        let later = Store::hold_generation_in(&s.db(), &owner.id, "attention").unwrap();
        assert_ne!(cleared, later);
    }

    #[test]
    fn m5_queue_removal_withdraws_only_its_own_attention_acknowledgement() {
        for materialize in [true, false] {
            for independent in [true, false] {
                let (s, d) = test_store();
                let owner = new_session(&s, d.path(), "desk", None);
                let id = &owner.id;
                s.take_pending(id).unwrap();
                s.queue_operator_resume(id, "Earlier work", "").unwrap();
                s.set_attention(id, "Please check the heading", None).unwrap();
                if independent { s.queue_operator_resume(id, "Independent continuation", "").unwrap(); }
                for word in ["one","two"] {
                    s.queue_operator_message(id, word, materialize, |m| m.join("\n")).unwrap();
                }
                let keys = s.queued_messages(id).unwrap();
                s.change_queued_message(id, &keys[1].id, QueueChange::Remove, None).unwrap();
                if materialize {
                    assert!(s.sessions_with_pending().unwrap().iter().any(|row| row.id == *id));
                }
                s.change_queued_message(id, &keys[0].id, QueueChange::Remove, None).unwrap();
                assert_eq!(s.sessions_with_pending().unwrap().iter().any(|row| row.id == *id), independent);
                if !independent { assert_eq!(s.session(id).unwrap().waiting.as_deref(), Some("attention")); }
                assert!(s.session(id).unwrap().pending_prompt.unwrap().contains("Earlier work"));
            }
        }
    }

    #[test]
    fn m5_queue_legacy_copied_acknowledgement_refuses_only_ambiguous_removal() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "desk", None);
        let id = &owner.id;
        s.take_pending(id).unwrap();
        s.queue_operator_resume(id, "Earlier input", "").unwrap();
        s.set_attention(id, "Check the heading", None).unwrap();
        s.queue_operator_message(id, "Pre-upgrade input", true, |m| m.join("\n")).unwrap();
        let key = s.queued_messages(id).unwrap().pop().unwrap().id;
        s.tx(|c| {
            Store::accept_operator_holds_in(c, id, &Store::capture_holds_in(c,id)?)?;
            c.execute("UPDATE operator_messages SET message_ack=NULL WHERE queue_id=?1", [&key])?;
            Ok(())
        }).unwrap();
        let before = s.session(id).unwrap();
        assert_eq!(s.change_queued_message(id, &key, QueueChange::Remove, None).unwrap_err().code, "QUEUE_ACK_UNKNOWN");
        assert_eq!(s.queued_messages(id).unwrap()[0].id, key);
        assert_eq!(s.session(id).unwrap().pending_prompt, before.pending_prompt);
        s.clear_attention(id).unwrap();
        s.change_queued_message(id, &key, QueueChange::Remove, None).unwrap();
        assert!(s.queued_messages(id).unwrap().is_empty());
    }

    #[test]
    fn m5_queue_removal_fences_an_already_selected_acknowledgement() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "desk", None);
        let id = &owner.id;
        s.take_pending(id).unwrap();
        s.queue_operator_resume(id, &"A".repeat(8100), "").unwrap();
        s.set_attention(id, "Check the heading", None).unwrap();
        s.queue_operator_message(id, &"B".repeat(200), true, |m| m.join("\n")).unwrap();
        let older = s.peek_pending(id).unwrap().unwrap();
        let run = s.start_run(id, &older.kind, &older.prompt, "guarded", "", Some(&older)).unwrap();
        let remaining = s.queued_messages(id).unwrap().pop().unwrap();
        s.change_queued_message(id, &remaining.id, QueueChange::Remove, None).unwrap();
        assert_eq!(s.activate_run::<()>(id, run, false, || panic!("removed acknowledgement released work")).unwrap_err().code, "SESSION_HELD");
        s.reject_unreleased_run(run, "held").unwrap();
        assert!(!s.sessions_with_pending().unwrap().iter().any(|row| row.id == *id));
    }

    #[test]
    fn m5_queue_changed_assignment_releases_capacity_but_keeps_old_input() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "manual", None);
        let id = &owner.id;
        for _ in 0..20 { s.queue_operator_message(id, "conversation input", false, |_| unreachable!()).unwrap(); }
        let old = s.queued_messages(id).unwrap().pop().unwrap().id;
        let task = receipt_mission(&s, d.path(), "Independent assignment");
        s.claim_task(task.id, id).unwrap();
        assert!(s.queued_messages(id).unwrap().is_empty());
        assert_eq!(s.change_queued_message(id, &old, QueueChange::Remove, None).unwrap_err().code, "MESSAGE_ALREADY_DELIVERED");
        s.queue_operator_message(id, "mission input", false, |_| unreachable!()).unwrap();
        assert_eq!(s.queued_messages(id).unwrap().len(), 1);
        assert_eq!(s.take_tool_messages(id, None).unwrap().1, ["mission input"]);
        s.unassign_task(task.id, id).unwrap();
        assert_eq!(s.take_tool_messages(id, None).unwrap().1, vec!["conversation input";20]);
    }

    #[test]
    fn m5_queue_closed_task_is_not_an_editable_continuation() {
        let (s, d) = test_store();
        let task = receipt_mission(&s, d.path(), "Close me");
        let owner = new_session(&s, d.path(), "bound", None);
        receipt_bind(&s, &owner.id, task.id);
        let id = &owner.id;
        for _ in 0..20 { s.queue_operator_message(id, "pending", false, |_| unreachable!()).unwrap(); }
        let key = s.queued_messages(id).unwrap().pop().unwrap().id;
        s.task_action(task.id, "cancel").unwrap();
        assert!(s.queued_messages(id).unwrap().is_empty());
        assert_eq!(s.change_queued_message(id, &key, QueueChange::Remove, None).unwrap_err().code, "TASK_CLOSED");
        assert_eq!(s.queue_operator_message(id, "new", true, |_| unreachable!()).unwrap_err().code, "TASK_CLOSED");
    }

    #[test]
    fn m5_queue_old_receipt_cannot_take_input_for_new_assignment_of_same_task() {
        let (s, d) = test_store();
        let task = receipt_mission(&s, d.path(), "Mission");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, task.id);
        let run = s.start_run(&owner.id, "start", "Work", "guarded", "", None).unwrap();
        s.queue_operator_message(&owner.id, "original assignment", false, |_| unreachable!()).unwrap();
        s.db().execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,'new')",
            [format!("task-assignment:{}", task.id)]).unwrap();
        assert_eq!(s.queue_operator_message(&owner.id, "wrong lease", false, |_| unreachable!()).unwrap_err().code, "TASK_REASSIGNED");
        Store::record_task_assignment_in(&s.db(), task.id, &owner.id, Some("new")).unwrap();
        s.queue_operator_message(&owner.id, "new assignment", false, |_| unreachable!()).unwrap();
        assert_eq!(s.take_tool_messages(&owner.id, Some(run)).unwrap().1, ["original assignment"]);
        assert_eq!(s.take_tool_messages(&owner.id, None).unwrap().1, ["new assignment"]);
    }

    #[test]
    fn m3_receipt_old_run_delivery_cannot_consume_b_operator_input() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        let run = s.start_run(&owner.id, "start", "A", "guarded", "", None).unwrap();
        s.queue_operator_message(&owner.id, "A inbox", false, |m| m.join("\n")).unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.queue_operator_message(&owner.id, "B inbox", false, |m| m.join("\n")).unwrap();
        assert_eq!(s.take_tool_messages(&owner.id, Some(run)).unwrap().1, vec!["A inbox"]);
        assert_eq!(s.take_tool_messages(&owner.id, None).unwrap().1, vec!["B inbox"]);
    }

    #[test]
    fn m3_receipt_restored_a_parts_keep_context_order_and_approval() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        s.set_pending(&owner.id, "message", "A original", true).unwrap();
        let first = s.peek_pending(&owner.id).unwrap().unwrap();
        let run = s.start_run(&owner.id, "message", &first.prompt, "guarded", "", Some(&first)).unwrap();
        s.end_run(run, None, "failed_to_start").unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.set_pending(&owner.id, "message", "B new", false).unwrap();
        s.restore_run_pending(run).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        assert_eq!(pending.prompt, "B new");
        assert!(!pending.publish);
        receipt_bind(&s, &owner.id, a.id);
        let restored = s.peek_pending(&owner.id).unwrap().unwrap();
        assert_eq!(restored.prompt, "A original");
        assert!(restored.publish);
    }

    #[test]
    fn m3_receipt_old_failure_does_not_create_a_b_failure_hold() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        let run = s.start_run(&owner.id, "start", "A", "guarded", "", None).unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.finish_run(run, Some(1), "failed", |_, _| String::new()).unwrap();
        s.set_pending(&owner.id, "start", "B first prompt", false).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        assert!(s.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).is_ok());
    }

    #[test]
    fn m3_receipt_reopen_twice_preserves_legacy_nulls_and_explicit_taskless_scope() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "legacy", None);
        s.take_pending(&owner.id).unwrap();
        s.db().execute("INSERT INTO runs(session_id,kind,prompt,started_at) VALUES(?1,'start','legacy',0)", [&owner.id]).unwrap();
        s.db().execute("INSERT INTO operator_messages(session_id,text,created_at) VALUES(?1,'old input',0)", [&owner.id]).unwrap();
        s.queue_operator_message(&owner.id, "new taskless", false, |m| m.join("\n")).unwrap();
        let root = s.root.clone();
        drop(s);
        for _ in 0..2 {
            let s = Store::open(&root).unwrap();
            let run = s.runs(&owner.id).unwrap().remove(0);
            assert_eq!(run.task_id, None);
            assert_eq!(run.activated_at, None);
            let contexts = {
                let c = s.db();
                let mut q = c.prepare("SELECT context FROM operator_messages ORDER BY id").unwrap();
                q.query_map([], |r| r.get::<_, Option<String>>(0)).unwrap().collect::<std::result::Result<Vec<_>, _>>().unwrap()
            };
            assert_eq!(contexts[0], None);
            assert_eq!(serde_json::from_str::<InputContext>(contexts[1].as_deref().unwrap()).unwrap(), InputContext::Conversation);
            assert!(s.recover_interrupted().unwrap().len() <= 1);
        }
        assert!(d.path().exists());
    }

    #[test]
    fn m3_receipt_activation_evidence_failure_keeps_released_process_supervised() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        let run = s.start_run(&owner.id, "start", "Native", "guarded", "", None).unwrap();
        s.db().execute_batch("CREATE TRIGGER reject_activation BEFORE UPDATE OF activated_at ON runs
            BEGIN SELECT RAISE(FAIL,'evidence unavailable'); END;").unwrap();
        assert_eq!(s.activate_run(&owner.id, run, false, || Ok("owned process")).unwrap(), "owned process");
        assert_eq!(s.run(run).unwrap().activated_at, None);
        let settled = s.finish_run(run, Some(0), "ok", |_, _| String::new()).unwrap();
        assert_eq!(settled.waiting.as_deref(), Some("interrupted"));
        assert_eq!(s.run(run).unwrap().outcome.as_deref(), Some("interrupted"));
    }

    #[test]
    fn m3_receipt_activation_without_pending_rechecks_bound_identity() {
        for interactive in [false, true] {
            let (s, d) = test_store();
            let a = receipt_mission(&s, d.path(), "A");
            let owner = new_session(&s, d.path(), "lane", None);
            s.take_pending(&owner.id).unwrap();
            receipt_bind(&s, &owner.id, a.id);
            let run = s.start_run(&owner.id, if interactive { "interactive" } else { "start" },
                "A", "guarded", "", None).unwrap();
            let b = receipt_mission(&s, d.path(), "B");
            receipt_bind(&s, &owner.id, b.id);
            let mut released = false;
            let result = s.activate_run(&owner.id, run, interactive, || { released = true; Ok(()) });
            assert!(result.is_err(), "interactive={interactive}");
            assert!(!released);
            assert_eq!(s.run(run).unwrap().activated_at, None);
        }
    }

    #[test]
    fn m3_receipt_activated_receipt_cannot_restore_words_as_unstarted_retry() {
        let (s, d) = test_store();
        let owner = new_session(&s, d.path(), "lane", None);
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let run = s.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        s.end_run(run, None, "failed_to_start").unwrap();
        s.restore_run_pending(run).unwrap();
        assert!(s.peek_pending(&owner.id).unwrap().is_none(), "released input cannot be retried");
    }

    #[test]
    fn m3_receipt_a_queue_prefix_cannot_hide_b_launch_failure() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        s.set_pending(&owner.id, "message", "A words", true).unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.set_pending(&owner.id, "start", "B words", false).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let attempt = s.launch_attempt(&owner.id, Some(&pending)).unwrap();
        assert!(s.fail_launch_if_current(&owner.id, "CLI missing", &attempt).unwrap());
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("failed"));
    }

    #[test]
    fn m3_receipt_empty_launch_attempt_cannot_fail_later_b() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        let attempt = s.launch_attempt(&owner.id, None).unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        assert!(!s.fail_launch_if_current(&owner.id, "Old A error", &attempt).unwrap());
        assert_eq!(s.session(&owner.id).unwrap().state, "idle");
    }

    #[test]
    fn m3_receipt_old_accepted_holds_do_not_authorize_b_reconciliation() {
        let (s, d) = test_store();
        let a = receipt_mission(&s, d.path(), "A");
        let owner = new_session(&s, d.path(), "lane", None);
        s.take_pending(&owner.id).unwrap();
        receipt_bind(&s, &owner.id, a.id);
        s.publish_questions(&owner.id, &json!({"title":"A decision","questions":[{"id":"q","headline":"Proceed?"}]})).unwrap();
        s.queue_operator_resume(&owner.id, "A continuation", "A continuation").unwrap();
        let b = receipt_mission(&s, d.path(), "B");
        receipt_bind(&s, &owner.id, b.id);
        s.tx(|c| Store::reconcile_holds_in(c, &owner.id)).unwrap();
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("questions"));
    }

    pub(crate) fn new_session(s: &Store, dir: &std::path::Path, name: &str, parent: Option<&str>) -> SessionRow {
        s.create_session(NewSession {
            id: None,
            name: name.into(),
            workspace: dir.to_string_lossy().to_string(),
            origin: "launched",
            tool: "copilot".into(),
            model: None,
            permissions: "guarded".into(),
            parent_id: parent.map(str::to_owned),
            task_id: None,
            schedule_id: None,
            env: None,
            prompt: Some("hello".into()),
            ..Default::default()
        })
        .unwrap()
    }

    #[test]
    fn pending_prompts_join_and_take() {
        let (s, d) = test_store();
        let a = new_session(&s, d.path(), "a", None);
        assert_eq!(a.pending_kind.as_deref(), Some("start"));
        s.take_pending(&a.id).unwrap();
        s.set_pending(&a.id, "message", "one", false).unwrap();
        s.set_pending(&a.id, "answers", "two", true).unwrap();
        let (kind, prompt, publish) = s.take_pending(&a.id).unwrap().unwrap();
        assert_eq!(kind, "message");
        assert!(prompt.contains("one") && prompt.contains("two"));
        assert!(publish);
        assert!(s.take_pending(&a.id).unwrap().is_none());
        let tail = "two".repeat(3000);
        s.db().execute(
            "UPDATE sessions SET pending_prompt=?2,pending_kind='message',pending_publish=8,pending_parts=NULL WHERE id=?1",
            params![a.id, format!("one\n\n\n\n{tail}")],
        ).unwrap();
        s.set_pending(&a.id, "message", "three", false).unwrap();
        assert_eq!(s.session(&a.id).unwrap().pending_prompt.as_deref(), Some(format!("one\n\n\n\n{tail}\n\nthree").as_str()),
            "upgrading an M1 queue must preserve the operator's own trailing blank lines");
        let first = s.peek_pending(&a.id).unwrap().unwrap();
        assert_eq!((first.prompt.as_str(), first.publish), ("one\n\n", false));
        s.start_run(&a.id, "message", &first.prompt, "guarded", "", Some(&first)).unwrap();
        let remaining = s.peek_pending(&a.id).unwrap().unwrap();
        assert_eq!((remaining.prompt.as_str(), remaining.publish), (tail.as_str(), true));
        assert_eq!(s.take_pending(&a.id).unwrap().unwrap().1, format!("{tail}\n\nthree"));
    }

    #[test]
    fn family_scoping() {
        let (s, d) = test_store();
        let p = new_session(&s, d.path(), "parent", None);
        let c1 = new_session(&s, d.path(), "c1", Some(&p.id));
        let c2 = new_session(&s, d.path(), "c2", Some(&p.id));
        let other = new_session(&s, d.path(), "other", None);
        assert_eq!(s.family(&p.id).unwrap().len(), 2);
        assert_eq!(s.family(&c1.id).unwrap().len(), 1); // sibling c2
        assert!(s.owned_by_family(&p.id, &c2.id).is_ok());
        assert!(s.owned_by_family(&c1.id, &c2.id).is_ok());
        assert!(s.owned_by_family(&p.id, &other.id).is_err());
    }

    #[test]
    fn interrupted_runs_recover_without_relaunch() {
        let (s, d) = test_store();
        let a = new_session(&s, d.path(), "a", None);
        s.take_pending(&a.id).unwrap();
        let run = s.start_run(&a.id, "start", "hi", "guarded", "x.jsonl", None).unwrap();
        assert_eq!(s.session(&a.id).unwrap().state, "running");
        let ids = s.recover_interrupted().unwrap();
        assert_eq!(ids, vec![a.id.clone()]);
        let a2 = s.session(&a.id).unwrap();
        assert_eq!(a2.state, "needs_you");
        assert_eq!(a2.waiting.as_deref(), Some("interrupted"));
        assert!(a2.pending_prompt.is_none());
        assert_eq!(s.run(run).unwrap().outcome.as_deref(), Some("interrupted"));
    }
}
