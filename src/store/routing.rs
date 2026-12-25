//! Advisory routing; binding rechecks every exception under the Store transaction.
use super::*;
use std::collections::{BTreeSet, HashSet};

impl Store {
    pub(crate) fn dispatch_snapshot_in(c: &Connection, id: i64) -> Result<DispatchCandidate> {
        let task = Self::task_in(c, id)?;
        let agent = match &task.agent_id {
            Some(id) => Some(Self::agent_in(c, id)?),
            None => Self::default_agent_in(c)?,
        };
        if agent.as_ref().is_some_and(AgentRow::is_assistant) {
            return Err(bad("Queued work cannot run as the assistant"));
        }
        if agent.is_none() && (task.stance.is_some() || !task.extra_addons.is_empty()) {
            return Err(bad("A profile overlay requires an available agent"));
        }
        let settings = Self::settings_in(c)?;
        let resolved = task.dispatch_settings(&settings,agent.as_ref());
        let epoch = Self::assignment_epoch_in(c, id)?;
        let occurrence: Option<(String, String)> = c.query_row(
            "SELECT routine_id,definition FROM routine_runs WHERE task_id=?1 AND status='open'", [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional()?;
        let queue_revision = if occurrence.is_none() && task.parent_id.is_none() {
            agent.as_ref().map(|a| Self::lane_in(c, &a.id, task.workspace_id).map(|l| l.revision)).transpose()?
        } else {
            None
        };
        let (owner, route, pointer) = if let Some((id, definition)) = occurrence {
            let definition: Value = serde_json::from_str(&definition)?;
            let routine = Self::routine_in(c, &id)?;
            if task.has_overlay() {
                (ConversationOwner::Fresh, DispatchRoute::StepProfile, None)
            } else if definition["conversation"] == "continue" {
                (ConversationOwner::Routine { id, revision:routine.revision },
                    DispatchRoute::RoutineContinue, routine.session_id)
            } else {
                (ConversationOwner::Fresh, DispatchRoute::RoutineFresh, None)
            }
        } else if task.parent_id.is_some() {
            (ConversationOwner::Fresh, DispatchRoute::Team, None)
        } else if task.isolation.is_some() {
            (ConversationOwner::Fresh, DispatchRoute::Isolated, None)
        } else if task.tool.as_ref().is_some_and(|tool| {
            tool != agent.as_ref().map_or(&settings.default_tool, |a| &a.tool)
        }) {
            (ConversationOwner::Fresh, DispatchRoute::HarnessOverride, None)
        } else if task.has_overlay() {
            (ConversationOwner::Fresh, DispatchRoute::StepProfile, None)
        } else if !epoch.is_empty() {
            (ConversationOwner::Fresh, DispatchRoute::Reassigned, None)
        } else if let Some(a) = agent.as_ref().filter(|a| a.mode == "standing") {
            let lane = Self::lane_in(c, &a.id, task.workspace_id)?;
            (ConversationOwner::Standing {
                agent_id:a.id.clone(), workspace_id:task.workspace_id, revision:lane.revision,
            }, DispatchRoute::Standing, lane.session_id)
        } else {
            (ConversationOwner::Fresh, DispatchRoute::Fresh, None)
        };
        let pointer = match pointer {
            Some(id) if Self::session_in(c, &id)?.tool == resolved.tool => Some(id),
            _ => None,
        };
        Ok(DispatchCandidate {
            task, agent, settings:resolved, session_id:pointer.unwrap_or_else(new_uuid),
            owner, route, assignment_epoch:epoch, queue_revision,
        })
    }

    fn task_queue_hold_in(c: &Connection, task: &TaskRow) -> Result<Option<String>> {
        if task.status != "open" || task.owner_session.is_some() || task.reviewed {
            return Ok(Some("Mission is already owned or closed".into()));
        }
        if !task.auto {
            return Ok(Some("Automatic dispatch is disabled".into()));
        }
        if let Err(e) = Self::check_task_parent_open_in(c, task.id) {
            return if e.code == "TASK_CLOSED" { Ok(Some(e.message)) } else { Err(e) };
        }
        for id in &task.depends_on {
            if Self::task_in(c, *id)?.status != "done" {
                return Ok(Some("Mission has unmet dependencies (possibly cyclic)".into()));
            }
        }
        let retired: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE task_id=?1 AND status IN ('succeeded','failed'))",
            [task.id], |r| r.get(0))?;
        Ok((retired && Self::assignment_epoch_in(c, task.id)?.is_empty())
            .then(|| "Routine occurrence is already terminal".into()))
    }

    pub(super) fn candidate_hold_in(c: &Connection, candidate: &DispatchCandidate) -> Result<Option<String>> {
        if let Some(reason) = Self::task_queue_hold_in(c, &candidate.task)? {
            return Ok(Some(reason));
        }
        if let Err(e) = Self::check_queue_pause_in(c, &candidate.task, candidate.agent.as_ref().map(|a| a.id.as_str())) {
            return if e.code == "QUEUE_PAUSED" { Ok(Some(e.message)) } else { Err(e) };
        }
        let pointer = match &candidate.owner {
            ConversationOwner::Standing { agent_id, workspace_id, .. } =>
                Self::lane_in(c, agent_id, *workspace_id)?.session_id,
            ConversationOwner::Routine { id, .. } => Self::routine_in(c, id)?.session_id,
            ConversationOwner::Fresh => None,
        };
        if let Some(id) = pointer {
            if let Err(e) = Self::check_queue_quiescent_in(c, &id, true) {
                return if e.code == "QUEUE_BUSY" { Ok(Some(e.message)) } else { Err(e) };
            }
        }
        Ok(None)
    }

    /// Selection never reserves a process or claims a mission.
    pub fn dispatch_candidate(&self, task_id: i64) -> Result<Option<DispatchCandidate>> {
        let c = self.db();
        let mut candidate = Self::dispatch_snapshot_in(&c, task_id)?;
        if Self::task_queue_hold_in(&c, &candidate.task)?.is_some() {
            return Ok(None);
        }
        if Self::workflow_retry_backoff_in(&c, task_id)? {
            return Ok(None);
        }
        if candidate.route == DispatchRoute::Standing
            && Self::dependency_escape_tasks_in(&c)?.contains(&task_id)
        {
            candidate.route = DispatchRoute::DependencyEscape;
            candidate.owner = ConversationOwner::Fresh;
            candidate.session_id = new_uuid();
        }
        Ok(Self::candidate_hold_in(&c, &candidate)?.is_none().then_some(candidate))
    }

    /// Slice 3.5: a workflow task waits out its retry backoff before
    /// it can be dispatched again, and a task whose step already
    /// settled (its policy decided) never dispatches as a zombie.
    /// Non-workflow tasks have no step row and are never gated here.
    /// The backoff keys on the marker the failure policy writes when
    /// it decides a retry — never on the attempt ledger, so a recovery
    /// or reassignment re-dispatch (which never decides a retry) is
    /// never held by it.
    pub(crate) fn workflow_retry_backoff_in(c: &Connection, task_id: i64) -> Result<bool> {
        let task = Self::task_in(c, task_id)?;
        let Some(step_run_id) = task.workflow_step_run_id else { return Ok(false) };
        let status: String = c.query_row(
            "SELECT status FROM workflow_step_runs WHERE id=?1",
            [step_run_id],
            |r| r.get(0),
        )?;
        // A settled step never dispatches as a zombie. A blocked step
        // is not settled: its task stays live while the operator
        // resolves the hold (accepting a partial, reassigning), and a
        // done step's task can be reassigned as a replacement — both
        // must stay dispatchable. Only failed and cancelled steps are
        // terminal for the task they bound; a failed step restarts
        // through resume, never through a direct re-dispatch.
        if matches!(status.as_str(), "failed" | "cancelled") {
            return Ok(true);
        }
        let deadline: Option<String> = c
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                [format!("workflow-retry-backoff:{task_id}")],
                |r| r.get(0),
            )
            .optional()?;
        let Some(deadline) = deadline.and_then(|v| v.parse::<i64>().ok()) else {
            return Ok(false);
        };
        Ok(now_ms() < deadline)
    }

    // Public read interface; production selection/binding use the lock-local variant.
    #[allow(dead_code)]
    pub fn dependency_escape_tasks(&self) -> Result<HashSet<i64>> {
        Self::dependency_escape_tasks_in(&self.db())
    }

    pub(crate) fn dependency_escape_tasks_in(c: &Connection) -> Result<HashSet<i64>> {
        let mut st = c.prepare("SELECT id FROM tasks WHERE owner_session IS NOT NULL AND status IN ('active','blocked') AND reviewed=0")?;
        let mut pending = st.query_map([], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut visited = HashSet::new();
        let mut needed = HashSet::new();
        while let Some(id) = pending.pop() {
            if !visited.insert(id) {
                continue;
            }
            let task = Self::task_in(c, id)?;
            if matches!(task.status.as_str(), "done" | "cancelled") || task.reviewed {
                continue;
            }
            let mut children = c.prepare("SELECT id FROM tasks WHERE parent_id=?1 AND status NOT IN ('done','cancelled') AND reviewed=0")?;
            pending.extend(children.query_map([id], |r| r.get::<_, i64>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?);
            for dependency in task.depends_on {
                if Self::task_in(c, dependency)?.status != "done" {
                    needed.insert(dependency);
                    pending.push(dependency);
                }
            }
        }
        let mut escapes = HashSet::new();
        for id in needed {
            let candidate = Self::dispatch_snapshot_in(c, id)?;
            if candidate.route != DispatchRoute::Standing
                || Self::task_queue_hold_in(c, &candidate.task)?.is_some()
            {
                continue;
            }
            let Some(agent) = &candidate.agent else { continue };
            let lane = Self::lane_in(c, &agent.id, candidate.task.workspace_id)?;
            if lane.paused {
                continue;
            }
            if let Some(session) = lane.session_id {
                match Self::check_queue_quiescent_in(c, &session, true) {
                    Err(e) if e.code == "QUEUE_BUSY" => { escapes.insert(id); }
                    Err(e) => return Err(e),
                    Ok(()) => {}
                }
            }
        }
        Ok(escapes)
    }

    // Task 9 exposes this snapshot through the operator API.
    #[allow(dead_code)]
    pub fn agent_queues(&self, agent: &str) -> Result<Value> {
        let c = self.db();
        let agent = Self::agent_in(&c, agent)?;
        let default = Self::default_agent_in(&c)?.map(|a| a.id);
        let mut st = c.prepare("SELECT id FROM tasks WHERE status IN ('open','active','blocked') AND reviewed=0 ORDER BY priority,id")?;
        let ids = st.query_map([], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let tasks = ids.into_iter().map(|id| Self::task_in(&c, id)).collect::<Result<Vec<_>>>()?
            .into_iter().filter(|t| t.agent_id.as_ref().or(default.as_ref()) == Some(&agent.id)).collect::<Vec<_>>();
        let mut st = c.prepare("SELECT workspace_id FROM standing_lanes WHERE agent_id=?1 ORDER BY workspace_id")?;
        let mut projects = st.query_map([&agent.id], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<BTreeSet<_>, _>>()?;
        projects.extend(tasks.iter().map(|t| t.workspace_id));
        let escapes = Self::dependency_escape_tasks_in(&c)?;
        let mut lanes = vec![];
        for project in projects {
            let lane = Self::lane_in(&c, &agent.id, project)?;
            let mut value = lane.to_json();
            value["current_mission"] = match &lane.session_id {
                Some(id) => Self::current_task_in(&c, &Self::session_in(&c, id)?)?
                    .map(|t| Self::queue_task_json_in(&c, &t)).transpose()?.unwrap_or(Value::Null),
                None => Value::Null,
            };
            let mut entries = vec![];
            for task in tasks.iter().filter(|t| t.workspace_id == project) {
                let mut candidate = Self::dispatch_snapshot_in(&c, task.id)?;
                if escapes.contains(&task.id) {
                    candidate.route = DispatchRoute::DependencyEscape;
                    candidate.owner = ConversationOwner::Fresh;
                }
                if let Some(session) = &task.owner_session {
                    let saved: Option<String> = c.query_row(
                        "SELECT value FROM meta WHERE key=?1", [format!("conversation-route:{session}")],
                        |r| r.get(0)).optional()?;
                    if let Some(saved) = saved {
                        let saved: Value = serde_json::from_str(&saved)?;
                        candidate.route = serde_json::from_value(saved["route"].clone())?;
                    }
                }
                let mut entry = Self::queue_task_json_in(&c, task)?;
                let held = if entry["queue_state"] == "queued_not_started" {
                    entry["held_reason"].as_str().map(str::to_owned)
                } else {
                    Self::candidate_hold_in(&c, &candidate)?
                };
                entry["ready"] = json!(held.is_none());
                entry["held_reason"] = json!(held);
                entry["route"] = json!(candidate.route);
                entry["route_reason"] = json!(candidate.route.explanation());
                entries.push(entry);
            }
            value["entries"] = json!(entries);
            lanes.push(value);
        }
        Ok(json!({"agent_id":agent.id,"lanes":lanes}))
    }

    fn queue_task_json_in(c: &Connection, task: &TaskRow) -> Result<Value> {
        let mut waiting = vec![];
        for id in &task.depends_on {
            if Self::task_in(c, *id)?.status != "done" {
                waiting.push(*id);
            }
        }
        let activated = match task.owner_session.as_deref() {
            Some(session) => Self::assignment_activated_in(c, task, session)?,
            None => false,
        };
        let mut value = task.to_json(false, &waiting, &[], None, None);
        value["activated"] = json!(activated);
        if let Some(session) = task.owner_session.as_deref().filter(|_| !activated) {
            let session = Self::session_in(c, session)?;
            match Self::check_queue_pause_in(c, task, session.agent_id.as_deref()) {
                Err(e) if e.code == "QUEUE_PAUSED" => {
                    value["queue_state"] = json!("queued_not_started");
                    value["held_reason"] = json!("Queued \u{2014} not started; queue paused");
                }
                Err(e) => return Err(e),
                Ok(()) => {}
            }
        }
        Ok(value)
    }
}
