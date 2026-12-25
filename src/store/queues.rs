//! Project-scoped conversation pointers and reservation-protected queue transactions.
// Task 9 consumes the operator-control and lane JSON interfaces.
#![allow(dead_code)]
use super::*;

#[derive(Clone, Debug)]
pub struct LaneRow {
    pub agent_id: String,
    pub workspace_id: i64,
    pub session_id: Option<String>,
    pub paused: bool,
    pub reason: Option<String>,
    pub revision: i64,
    pub updated_at: Option<i64>,
}

impl LaneRow {
    pub fn to_json(&self) -> Value {
        json!({"agent_id":self.agent_id, "workspace_id":self.workspace_id,
            "project_id":self.workspace_id, "session_id":self.session_id,
            "paused":self.paused, "reason":self.reason, "revision":self.revision,
            "updated_at":opt_time(self.updated_at)})
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConversationOwner {
    Standing {
        agent_id: String,
        workspace_id: i64,
        revision: i64,
    },
    Routine {
        id: String,
        revision: i64,
    },
    Fresh,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DispatchRoute {
    Standing,
    RoutineFresh,
    RoutineContinue,
    Team,
    DependencyEscape,
    Isolated,
    HarnessOverride,
    StepProfile,
    Reassigned,
    Fresh,
}

impl DispatchRoute {
    pub fn explanation(self) -> &'static str {
        match self {
            Self::Standing => "Uses this agent/project's standing conversation.",
            Self::RoutineFresh => "Uses a separate fresh conversation for this routine occurrence.",
            Self::RoutineContinue => "Uses this routine's private continuing conversation, not the general standing lane.",
            Self::Team => "Uses a separate team worker so a child does not wait behind its parent.",
            Self::DependencyEscape => "Uses a separate dependency-escape worker because an active mission transitively needs this ready prerequisite and its ordinary standing lane is occupied.",
            Self::Isolated => "Uses a separate worker for the isolated execution workspace; the logical project is unchanged.",
            Self::HarnessOverride => "Uses a separate worker for this mission's different harness without rotating the standing lane.",
            Self::StepProfile => "Uses a fresh conversation for this mission's profile without changing the standing lane.",
            Self::Reassigned => "Uses a separate reassignment worker without waiting for or rotating unrelated standing work.",
            Self::Fresh => "Uses a fresh conversation under the agent's general conversation policy.",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedRunSettings {
    pub tool: String,
    // Keep a failed resolution in the snapshot until the runner owns the reservation.
    pub model: Result<Option<String>>,
    pub permissions: String,
}

pub fn resolve_run_settings(
    settings: &Settings,
    agent: Option<&AgentRow>,
    tool: &Option<String>,
    model: &Option<String>,
    permissions: &Option<String>,
) -> ResolvedRunSettings {
    let resolved_tool = tool
        .clone()
        .or_else(|| agent.map(|a| a.tool.clone()))
        .unwrap_or_else(|| settings.default_tool.clone());
    ResolvedRunSettings {
        model: resolve_model_for_tool(model.as_deref(), agent, settings, &resolved_tool),
        tool: resolved_tool,
        permissions: permissions
            .clone()
            .or_else(|| agent.map(|a| a.permissions.clone()))
            .unwrap_or_else(|| settings.default_permissions.clone()),
    }
}

#[derive(Clone, Debug)]
pub struct DispatchCandidate {
    pub task: TaskRow,
    pub agent: Option<AgentRow>,
    pub settings: ResolvedRunSettings,
    pub session_id: String,
    pub owner: ConversationOwner,
    pub route: DispatchRoute,
    pub assignment_epoch: String,
    pub queue_revision: Option<i64>,
}

impl Store {
    pub fn agent_queues_view(&self, agent: &str) -> Result<Value> {
        let mut value = self.agent_queues(agent)?;
        if let Some(lanes) = value["lanes"].as_array_mut() {
            for lane in lanes {
                lane["session"] = match lane["session_id"].as_str() {
                    Some(id) => self.session_json(&self.session(id)?)?,
                    None => Value::Null,
                };
            }
        }
        Ok(value)
    }

    pub fn lane_json(&self, lane: &Value) -> Result<Value> {
        let agent = req_str(lane, "agent_id")?;
        let project = lane["project_id"].as_i64().ok_or_else(|| internal("Queue has no project id"))?;
        self.agent_queues_view(agent)?["lanes"].as_array()
            .and_then(|lanes| lanes.iter().find(|l| l["project_id"] == project)).cloned()
            .ok_or_else(|| internal("Queue control returned a missing lane"))
    }

    pub fn standing_queues(&self, project: Option<i64>, agent: Option<&str>) -> Result<Vec<Value>> {
        let mut values = vec![];
        for row in self.agents(true)?.iter().filter(|row| agent.is_none_or(|a| a == row.id) && !row.is_assistant()) {
            if let Some(lanes) = self.agent_queues_view(&row.id)?["lanes"].as_array() {
                values.extend(lanes.iter().filter(|lane| project.is_none_or(|id| lane["project_id"] == id)).cloned());
            }
        }
        Ok(values)
    }

    pub(crate) fn lane_in(c: &Connection, agent: &str, workspace_id: i64) -> Result<LaneRow> {
        let a = Self::agent_in(c, agent)?;
        let exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1)",
            [workspace_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(not_found("No such project"));
        }
        Ok(c.query_row(
            "SELECT session_id,paused,reason,revision,updated_at FROM standing_lanes WHERE agent_id=?1 AND workspace_id=?2",
            params![a.id, workspace_id], |r| Ok(LaneRow {
                agent_id:a.id.clone(), workspace_id, session_id:r.get(0)?, paused:r.get(1)?,
                reason:r.get(2)?, revision:r.get(3)?, updated_at:r.get(4)?,
            })).optional()?.unwrap_or(LaneRow {
                agent_id:a.id, workspace_id, session_id:None, paused:false,
                reason:None, revision:0, updated_at:None,
            }))
    }

    pub fn lane(&self, agent: &str, workspace_id: i64) -> Result<LaneRow> {
        Self::lane_in(&self.db(), agent, workspace_id)
    }

    pub(crate) fn managed_owner_in(c: &Connection, id: &str) -> Result<Option<ConversationOwner>> {
        let value: Option<String> = c
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                [format!("conversation-route:{id}")],
                |r| r.get(0),
            )
            .optional()?;
        value
            .map(|v| {
                let value: Value = serde_json::from_str(&v)?;
                Ok(serde_json::from_value(value["owner"].clone())?)
            })
            .transpose()
    }

    pub(crate) fn managed_current_in(c: &Connection, id: &str) -> Result<bool> {
        Ok(match Self::managed_owner_in(c, id)? {
            Some(ConversationOwner::Standing {
                agent_id,
                workspace_id,
                ..
            }) => {
                Self::lane_in(c, &agent_id, workspace_id)?
                    .session_id
                    .as_deref()
                    == Some(id)
            }
            Some(ConversationOwner::Routine { id: routine, .. }) => {
                Self::routine_in(c, &routine)?.session_id.as_deref() == Some(id)
            }
            Some(ConversationOwner::Fresh) | None => true,
        })
    }

    pub(crate) fn assignment_epoch_in(c: &Connection, task: i64) -> Result<String> {
        Ok(c.query_row(
            "SELECT value FROM meta WHERE key=?1",
            [format!("task-assignment:{task}")],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default())
    }

    pub(crate) fn check_queue_pause_in(
        c: &Connection,
        task: &TaskRow,
        agent: Option<&str>,
    ) -> Result<()> {
        if task.parent_id.is_some()
            || c.query_row(
                "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE task_id=?1 AND status='open')",
                [task.id],
                |r| r.get::<_, bool>(0),
            )?
        {
            return Ok(());
        }
        if let Some(agent) = agent {
            if Self::lane_in(c, agent, task.workspace_id)?.paused {
                return Err(conflict(
                    "QUEUE_PAUSED",
                    "This agent/project's general root queue is paused",
                ));
            }
        }
        Ok(())
    }

    pub(crate) fn check_queue_activation_in(c: &Connection, session: &SessionRow) -> Result<()> {
        let Some(task) = Self::current_task_in(c, session)? else {
            return Ok(());
        };
        if !Self::assignment_activated_in(c, &task, &session.id)? {
            Self::check_queue_pause_in(c, &task, session.agent_id.as_deref())?;
        }
        Ok(())
    }

    pub(crate) fn assignment_activated_in(c: &Connection, task: &TaskRow, session: &str) -> Result<bool> {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE
             (task_id=?1 AND (activated_at IS NOT NULL
                OR EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||runs.id)))
             AND COALESCE((SELECT value FROM meta WHERE key='task-lease:'||?1||':'||runs.session_id),'')=?2
             AND (runs.session_id=?3 OR NOT EXISTS(
               SELECT 1 FROM routine_runs WHERE task_id=?1 AND status='cancelled')))",
            params![task.id, Self::assignment_epoch_in(c, task.id)?, session], |r| r.get(0))?)
    }

    pub fn check_queue_activation(&self, id: &str) -> Result<()> {
        let c = self.db();
        Self::check_queue_activation_in(&c, &Self::session_in(&c, id)?)
    }

    /// Hold only the unchanged candidate after releasing its failed startup reservation.
    pub(crate) fn fail_queued_preparation(&self, candidate: &DispatchCandidate, note: &str) -> Result<()> {
        self.tx(|c| {
            Self::check_authorized_work_in(c,"task",&candidate.task.id.to_string())?;
            let current = Self::dispatch_snapshot_in(c, candidate.task.id)?;
            if current.task != candidate.task || current.agent != candidate.agent
                || current.settings != candidate.settings || current.assignment_epoch != candidate.assignment_epoch
                || current.queue_revision != candidate.queue_revision
                || Self::candidate_hold_in(c, candidate)?.is_some() {
                return Ok(());
            }
            c.execute("UPDATE tasks SET status='blocked',auto=0,note=?2,updated_at=?3 WHERE id=?1",
                params![current.task.id, note, now_ms()])?;
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("task-preparation-failed:{}", current.task.id), current.assignment_epoch])?;
            Self::audit_in(c, "krino", "task.preparation_failed", &current.task.code(), note)?;
            Self::fire_watches_for_task_in(c, current.task.id, "blocked", now_ms())?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    /// Caller holds the selected session's runner reservation throughout this transaction.
    pub fn bind_queued_task(
        &self,
        candidate: &DispatchCandidate,
        prompt: impl FnOnce(&TaskRow, &SessionRow) -> String,
    ) -> Result<SessionRow> {
        self.bind_queued_task_in_workspace(candidate, None, prompt)
    }

    pub(crate) fn bind_queued_task_in_workspace(
        &self,
        candidate: &DispatchCandidate,
        execution_workspace: Option<&str>,
        prompt: impl FnOnce(&TaskRow, &SessionRow) -> String,
    ) -> Result<SessionRow> {
        let s = self.tx(|c| {
            Self::check_authorized_work_in(c,"task",&candidate.task.id.to_string())?;
            let current = Self::dispatch_snapshot_in(c, candidate.task.id)?;
            let escape = candidate.route == DispatchRoute::DependencyEscape
                && current.route == DispatchRoute::Standing && candidate.owner == ConversationOwner::Fresh
                && Self::dependency_escape_tasks_in(c)?.contains(&candidate.task.id);
            if current.task != candidate.task || current.agent != candidate.agent
                || current.settings != candidate.settings || current.assignment_epoch != candidate.assignment_epoch
                || current.queue_revision != candidate.queue_revision
                || (!escape && (current.owner != candidate.owner || current.route != candidate.route)) {
                return Err(conflict("REVISION_CHANGED", "Queued mission, template, assignment or conversation controls changed"));
            }
            let t = &current.task;
            Self::check_task_parent_open_in(c, t.id)?;
            if t.status != "open" || !t.auto || t.owner_session.is_some() || t.reviewed {
                return Err(conflict("QUEUE_BUSY", "This mission is no longer ready for automatic binding"));
            }
            for id in &t.depends_on {
                if Self::task_in(c, *id)?.status != "done" {
                    return Err(conflict("QUEUE_BUSY", "This mission has unmet dependencies"));
                }
            }
            let retired: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM routine_runs WHERE task_id=?1 AND status IN ('succeeded','failed'))",
                [t.id], |r| r.get(0))?;
            if retired && current.assignment_epoch.is_empty() {
                return Err(conflict("ROUTINE_BUSY", "The occurrence is already terminal"));
            }
            Self::check_queue_pause_in(c, t, current.agent.as_ref().map(|a| a.id.as_str()))?;
            let model = current.settings.model?;
            let old = match &candidate.owner {
                ConversationOwner::Standing { agent_id, workspace_id, .. } => Self::lane_in(c, agent_id, *workspace_id)?.session_id,
                ConversationOwner::Routine { id, .. } => Self::routine_in(c, id)?.session_id,
                ConversationOwner::Fresh => None,
            };
            if let Some(old) = &old {
                Self::check_queue_quiescent_in(c, old, true)?;
                if Self::session_in(c, old)?.tool == candidate.settings.tool && old != &candidate.session_id {
                    return Err(conflict("REVISION_CHANGED", "The current conversation pointer changed"));
                }
            }
            let exists: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [&candidate.session_id], |r| r.get(0))?;
            let now = now_ms();
            if exists {
                let s = Self::session_in(c, &candidate.session_id)?;
                if old.as_deref() != Some(&s.id) || s.origin != "launched"
                    || s.agent_id != current.agent.as_ref().map(|a| a.id.clone())
                    || s.workspace_id != t.workspace_id || Self::is_assistant_session_in(c, &s)?
                    || s.schedule_id.is_some() || s.parent_id.is_some() {
                    return Err(conflict("QUEUE_BUSY", "Only the current managed conversation can be reused"));
                }
            } else {
                let parent = t.parent_id.map(|id| Self::task_in(c, id)).transpose()?.and_then(|t| t.owner_session);
                c.execute("INSERT INTO sessions(id,name,workspace_id,origin,tool,model,permissions,parent_id,state,agent_id,created_at,updated_at,last_seen_at)
                    VALUES(?1,?2,?3,'launched',?4,?5,?6,?7,'idle',?8,?9,?9,?9)",
                    params![candidate.session_id, format!("{} {}", t.code(), clip(&t.title, 80)), t.workspace_id,
                        candidate.settings.tool, model, candidate.settings.permissions, parent,
                        current.agent.as_ref().map(|a| &a.id), now])?;
            }
            let pointer_changed = old.as_deref() != Some(&candidate.session_id);
            match &candidate.owner {
                ConversationOwner::Standing { agent_id, workspace_id, revision } => {
                    if *revision == 0 {
                        c.execute("INSERT INTO standing_lanes(agent_id,workspace_id,session_id,revision,updated_at) VALUES(?1,?2,?3,1,?4)",
                            params![agent_id, workspace_id, candidate.session_id, now])?;
                    } else if pointer_changed {
                        c.execute("UPDATE standing_lanes SET session_id=?3,revision=revision+1,updated_at=?4 WHERE agent_id=?1 AND workspace_id=?2",
                            params![agent_id, workspace_id, candidate.session_id, now])?;
                    }
                }
                ConversationOwner::Routine { id, .. } if pointer_changed => {
                    // Definition revision is an operator-control revision; binding is not an edit.
                    c.execute("UPDATE routines SET session_id=?2 WHERE id=?1", params![id, candidate.session_id])?;
                }
                _ => {}
            }
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![format!("conversation-route:{}", candidate.session_id),
                    json!({"owner":candidate.owner,"route":candidate.route}).to_string()])?;
            c.execute("UPDATE tasks SET owner_session=?2,status='active',agent_id=?3,updated_at=?4 WHERE id=?1",
                params![t.id, candidate.session_id, current.agent.as_ref().map(|a| &a.id), now])?;
            Self::record_task_assignment_in(c, t.id, &candidate.session_id, Some(&candidate.assignment_epoch))?;
            c.execute("UPDATE sessions SET task_id=?2,tool=?3,model=?4,permissions=?5,nudges=0,updated_at=?6 WHERE id=?1",
                params![candidate.session_id, t.id, candidate.settings.tool, model, candidate.settings.permissions, now])?;
            if let Some(workspace) = execution_workspace {
                let workspace_id = Self::workspace_id_in(c, workspace)?;
                c.execute("UPDATE sessions SET workspace_id=?2 WHERE id=?1",
                    params![candidate.session_id, workspace_id])?;
            }
            let s = Self::session_in(c, &candidate.session_id)?;
            // Quiescence was fenced above: old mission authority cannot follow this handoff.
            c.execute("DELETE FROM meta WHERE key IN (?1,?2)",params![
                format!("approved-work:session:{}",s.id),format!("pending-inputs:{}",s.id)])?;
            Self::set_pending_in(c, &s.id, "start", &prompt(t, &s), false)?;
            Self::restamp_authorized_work_in(c,"task",&t.id.to_string())?;
            Self::inherit_authorized_work_in(c,"task",&t.id.to_string(),"session",&s.id)?;
            Self::audit_in(c, &s.id, "task.claim", &t.code(), &format!("{:?}", candidate.route))?;
            Self::session_in(c, &s.id)
        })?;
        self.notify();
        Ok(s)
    }

    /// Runner supplies its nonwaiting occupancy check while holding the runner mutex.
    pub(crate) fn queue_action_in_store(
        &self,
        agent: &str,
        project_id: i64,
        revision: i64,
        action: &str,
        occupied: impl Fn(&str) -> bool,
    ) -> Result<Value> {
        let lane = self.tx(|c| {
            let lane = Self::lane_in(c, agent, project_id)?;
            if lane.revision != revision {
                return Err(conflict("REVISION_CHANGED", "The queue controls changed"));
            }
            let a = Self::agent_in(c, &lane.agent_id)?;
            if a.archived || a.is_assistant() {
                return Err(bad("Queue controls require an available non-assistant agent"));
            }
            let changed = match action {
                "pause" => !lane.paused,
                "resume" => lane.paused,
                "fresh_next" => {
                    if let Some(id) = &lane.session_id {
                        if occupied(id) {
                            return Err(conflict("QUEUE_BUSY", "The conversation has a native reservation or admitted calls"));
                        }
                        Self::check_queue_quiescent_in(c, id, false)?;
                    }
                    lane.session_id.is_some()
                }
                _ => return Err(bad("action must be pause, resume or fresh_next")),
            };
            if lane.revision == 0 || changed {
                let paused = if action == "pause" { true } else if action == "resume" { false } else { lane.paused };
                let pointer = if action == "fresh_next" { None } else { lane.session_id.clone() };
                c.execute("INSERT INTO standing_lanes(agent_id,workspace_id,session_id,paused,reason,revision,updated_at)
                    VALUES(?1,?2,?3,?4,?5,?6,?7) ON CONFLICT(agent_id,workspace_id) DO UPDATE SET
                    session_id=excluded.session_id,paused=excluded.paused,reason=excluded.reason,revision=excluded.revision,updated_at=excluded.updated_at",
                    params![lane.agent_id, project_id, pointer, paused, if paused { Some("operator") } else { None },
                        if lane.revision == 0 { 1 } else { lane.revision + 1 }, now_ms()])?;
                Self::audit_in(c, "operator", &format!("queue.{action}"), &format!("{}:{project_id}", lane.agent_id), "")?;
            }
            Self::lane_in(c, &lane.agent_id, project_id)
        })?;
        self.notify();
        Ok(lane.to_json())
    }

    pub(crate) fn fresh_routine_in_store(
        &self,
        id: &str,
        revision: i64,
        occupied: impl Fn(&str) -> bool,
    ) -> Result<RoutineRow> {
        let row = self.tx(|c| {
            let row = Self::routine_in(c, id)?;
            if row.revision != revision {
                return Err(conflict("REVISION_CHANGED", "The routine controls changed"));
            }
            if row.archived {
                return Err(bad("Archived routines cannot start fresh"));
            }
            if let Some(session) = &row.session_id {
                if occupied(session) {
                    return Err(conflict("ROUTINE_BUSY", "The private conversation has a native reservation or admitted calls"));
                }
                Self::check_queue_quiescent_in(c, session, false).map_err(|e| {
                    if e.code == "QUEUE_BUSY" { conflict("ROUTINE_BUSY", e.message) } else { e }
                })?;
                c.execute("UPDATE routines SET session_id=NULL,revision=revision+1,failures=0,updated_at=?2 WHERE id=?1",
                    params![id, now_ms()])?;
                Self::audit_in(c, "operator", "routine.fresh_next", id, "")?;
            }
            Self::routine_in(c, id)
        })?;
        self.notify();
        Ok(row)
    }
}
