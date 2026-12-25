//! Read models: the operator desk and an agent's orientation packet.
use super::*;

impl Store {
    fn agent_name(&self, id: Option<&str>) -> Result<Option<String>> {
        let Some(id) = id else {return Ok(None)};
        let a = match self.agent(id) {
            Ok(a) => a,
            Err(e) if e.status == 404 => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(if a.is_assistant() {self.settings()?.assistant_name} else {a.name}))
    }

    pub fn session_json(&self, s: &SessionRow) -> Result<Value> {
        let children: Vec<String> = self.children(&s.id)?.into_iter().map(|c| c.id).collect();
        let agent = self.agent_name(s.agent_id.as_deref())?;
        let mut v = s.to_json(&children, self.run_count(&s.id)?, agent.as_deref());
        let (scope, budget) = self.message_budget_context(s)?;
        v["message_budget"] = budget;
        v["message_budget_scope"] = json!(scope);
        let (project_id, project) = self.session_project(s)?;
        v["project_id"] = json!(project_id);
        v["project"] = json!(project);
        // The mission may be cancelled while the agent's own stop was never confirmed; say so.
        v["remote_stop"] = json!(self.meta(&format!("remote-stop:{}", s.id))?);
        Ok(v)
    }

    pub fn task_json(&self, t: &TaskRow) -> Result<Value> {
        let waiting = self.waiting_on(t)?;
        let subtasks: Vec<i64> = self.subtasks(t.id)?.iter().map(|x| x.id).collect();
        let ready = t.status == "open" && t.owner_session.is_none() && waiting.is_empty();
        let owner = match &t.owner_session {
            Some(o) => self.session(o).ok(),
            None => None,
        };
        let agent = self.agent_name(t.agent_id.as_deref().or_else(||owner.as_ref().and_then(|o|o.agent_id.as_deref())))?;
        let mut v = t.to_json(ready, &waiting, &subtasks, owner.as_ref().map(|o| o.name.as_str()), agent.as_deref());
        if t.agent_id.is_none() {
            v["agent_id"] = json!(owner.and_then(|o| o.agent_id));
        }
        v["has_run"] = json!(self.task_has_run(t.id)?);
        v["message_budget"] = self.task_message_budget(t.id)?;
        // #23: per-mission usage totals and limit state (unknowns stay
        // unknown), attached at the mission root so desk-wide task
        // lists do not re-aggregate every subtree.
        if t.parent_id.is_none() {
            v["usage"] = self.mission_usage(t.id)?;
        }
        v["recovery_receipts"] = json!(self.task_recovery_receipts(t.id)?);
        let latest = self.latest_mission_verdict(t.id)?;
        // #91: the one authoritative accepted-vs-attempts projection. Additive:
        // every field above keeps its meaning.
        v["acceptance"] = Self::task_acceptance_in(&self.db(), t, latest.as_ref())?;
        // Slice 3.8: the latest verdict governs the mission; null
        // when no verdict has been recorded yet.
        v["latest_verdict"] = json!(latest.as_ref().map(|row| row.to_json()));
        // A person task bound to a workflow step carries that step's
        // output_schema so the UI can show the expected result shape
        // next to the save form; null everywhere else.
        v["output_schema"] = json!(self.human_output_schema(t)?);
        // Native attempt receipts stay intact. The board and project list
        // can present a reviewed workflow as one mission instead.
        if let Some(mission) = self.reviewed_mission_for_task(t)? {
            v["reviewed_mission"] = mission;
        }
        Ok(v)
    }

    fn human_output_schema(&self, t: &TaskRow) -> Result<Option<Value>> {
        if t.owner_kind != "person" {
            return Ok(None);
        }
        let Some(step_run_id) = t.workflow_step_run_id else {
            return Ok(None);
        };
        let c = self.db();
        let Some((run_id, step_key)) = c
            .query_row(
                "SELECT run_id,step_key FROM workflow_step_runs WHERE id=?1",
                [step_run_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        else {
            return Ok(None);
        };
        let run = super::workflow_runs::run_in(&c, &run_id)?;
        Ok(super::workflows::find_step(&run.definition.steps, &step_key)
            .and_then(|step| step.output_schema.clone()))
    }

    /// The failure reason recorded by the production finish path for the run
    /// that is failing now: a `RUN_ERROR` bound to this session's latest run.
    /// Timestamps are not enough — a delayed error written for an older run
    /// must not be blamed on this one — and a launch failure is recorded
    /// without a run id, so it keeps using its own `activity` below.
    fn last_failure_cause(&self, session: &str) -> Result<Option<String>> {
        let c = self.db();
        Ok(c.query_row(
            "SELECT json_extract(data,'$.message') FROM events
              WHERE session_id=?1 AND type='RUN_ERROR'
                AND run_id=(SELECT MAX(id) FROM runs WHERE session_id=?1)
              ORDER BY id DESC LIMIT 1",
            [session],
            |r| r.get::<_, Option<String>>(0),
        ).optional()?.flatten())
    }

    /// #1 deferred re-review: an `opencode-server` turn whose server is
    /// unreachable shows a safe cause and the way out, instead of the bare
    /// exit code the failure path writes over `activity`. Only causes we can
    /// confirm are mapped, and only onto constant operator words: nothing the
    /// transport or the provider sent is copied here, so addresses,
    /// credentials and tokens stay in the session timeline where they were
    /// recorded. The text is constant — the configured runtime name is not
    /// interpolated either.
    fn unreachable_failure(cause: &str) -> Option<String> {
        let lower = cause.to_lowercase();
        // Only Krino's own HTTP transport failures are evidence that the
        // OpenCode server itself is unreachable. Provider/agent payloads may
        // contain the same phrases (for example a database connection
        // refusal) and must keep the generic failure path.
        if !lower.starts_with("opencode server ") || !lower.contains(" failed: ") {
            return None;
        }
        let reason = if lower.contains("connection refused") {
            "could not be reached: connection refused"
        } else if lower.contains("connection reset") || lower.contains("broken pipe") {
            "could not be reached: the connection dropped"
        } else if lower.contains("failed to lookup address") || lower.contains("name or service not known")
            || lower.contains("no such host") || lower.contains("temporary failure in name resolution") {
            "could not be reached: that address does not resolve"
        } else if lower.contains("no route to host") || lower.contains("network is unreachable") {
            "could not be reached: there is no route to that address"
        } else {
            // Unknown cause: fall back to the recorded activity and the exit
            // code below. An unrecognised failure is never re-worded.
            return None;
        };
        // Constant, operator-safe text: no provider wording, no configured
        // runtime name, no address.
        Some(format!(
            "OpenCode server {reason}. Start the OpenCode server, or check its configured \
             address in Settings → Runtimes, then resume this session."
        ))
    }

    fn stalled_detail(&self, s: &SessionRow) -> Result<String> {
        Ok(match s.waiting.as_deref() {
            Some("failed") => {
                // #1 deferred re-review: `finish_run` overwrites `activity`
                // with a bare exit code, so the recorded cause ("Connection
                // refused") never reached Inbox — the card read "Exited with
                // code 1" while the timeline held the real reason. Only an
                // `opencode-server` turn classified from its own run's
                // recorded cause maps to the constant safe text; any other
                // driver, a launch failure and an unknown cause keep the
                // paths below exactly as they were.
                if self.launch_runtime(&s.tool).is_ok_and(|rt| rt.driver == "opencode-server") {
                    if let Some(cause) = self.last_failure_cause(&s.id)? {
                        if let Some(detail) = Self::unreachable_failure(&cause) {
                            return Ok(detail);
                        }
                    }
                }
                // The failure path also records its reason in `activity` (for
                // example the missing-runtime launch error naming the
                // install step). Surface that actionable reason on the
                // inbox card instead of discarding it for a generic exit
                // code — a launch that never ran has no code at all.
                if let Some(activity) = s.activity.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
                    return Ok(activity.to_owned());
                }
                let code = self.runs(&s.id)?.last().and_then(|r| r.exit_code);
                format!("The agent exited with code {}.", code.map(|c| c.to_string()).unwrap_or_else(|| "unknown".into()))
            }
            Some("interrupted") => format!("{} stopped while this agent was working; the turn was not restarted automatically.", self.settings()?.names().quoted_product()),
            Some("assistant_disabled") => format!("The assistant {} is turned off.", self.settings()?.names().quoted_assistant()),
            Some("blocked") => {
                let note = s.task_id.map(|t| self.task(t)).transpose()?.and_then(|t| t.note);
                format!("The agent reported it is blocked: {}", note.as_deref().map(str::trim).filter(|v|!v.is_empty()).unwrap_or("no reason given"))
            }
            // N5: a held run must name the hold and the way out. The
            // approval situation changed after the launch was
            // approved, so the run is parked until the operator
            // resumes it (re-checking the current situation) or stops
            // the session to discard it.
            Some("approval_context") => "The approved launch situation changed, so the run was held before it could start. Send a message to resume it under the current situation, or stop the session to discard it.".into(),
            _ => match s.task_id {
                Some(t) => format!("The agent ended its turn without completing {}.", code(t)),
                None => "The agent ended its turn.".into(),
            },
        })
    }

    pub fn desk(&self) -> Result<Value> {
        let now = now_ms();
        let approvals = self.pending_approvals(now)?;
        let all = self.sessions()?;
        let tasks = self.tasks()?;
        let names: std::collections::HashMap<String, String> =
            all.iter().map(|s| (s.id.clone(), s.name.clone())).collect();
        let mut needs_you = vec![];
        needs_you.extend(self.workflow_gate_cards()?);
        if let Some(card) = self.watch_budget_card()? {
            needs_you.push(card);
        }
        for approval in &approvals {
            let mut card = approval.to_json();
            card["kind"] = json!("approval");
            card["approval_id"] = json!(approval.id);
            card["session_name"] = json!(approval.session_id.as_ref().and_then(|id| names.get(id)));
            card["agent_name"] = json!(self.agent_name(approval.agent_id.as_deref())?);
            card["code"] = json!(approval.task_id.map(code));
            needs_you.push(card);
        }
        for set in self.waiting_question_sets()? {
            let session_name = names.get(&set.session_id).cloned().unwrap_or_default();
            if set.state == "open" {
                let mut v = set.to_json();
                v["kind"] = json!("questions");
                v["session_name"] = json!(session_name);
                needs_you.push(v);
            } else {
                needs_you.push(json!({"kind": "settled", "session_id": set.session_id, "session_name": session_name,
                    "set_id": set.id, "title": set.title, "summary": set.summary, "brief": set.brief}));
            }
        }
        for s in &all {
            if s.state == "stopped" {
                continue;
            }
            if s.state == "needs_you" && s.waiting.as_deref() == Some("message_budget") {
                if let Some(mut card) = self.message_budget_card(&s.id)? {
                    card["agent"] = json!(self.agent_name(s.agent_id.as_deref())?);
                    needs_you.push(card);
                }
            }
            let attention_live = {
                let c = self.db();
                let live: Option<(Option<String>, Option<String>)> = c.query_row(
                    "SELECT attention_message,attention_url FROM sessions WHERE id=?1",
                    [s.id.as_str()],
                    |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
                ).optional()?;
                if let Some((Some(message), url)) = live {
                    let attention_generation: String = c.query_row(
                        "SELECT value FROM meta WHERE key=?1",
                        [format!("hold-generation:attention:{}", s.id)],
                        |r| r.get(0),
                    ).optional()?.unwrap_or_default();
                    let agent_name = match s.agent_id.as_deref() {
                        None => None,
                        Some(id) => match c.query_row(
                            "SELECT name,builtin FROM agents WHERE id=?1",
                            [id],
                            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                        ).optional()? {
                            None => None,
                            Some((name, builtin)) => {
                                if builtin.as_deref() == Some("assistant") {
                                    let settings = Self::settings_in(&c)?;
                                    Some(settings.assistant_name)
                                } else {
                                    Some(name)
                                }
                            }
                        },
                    };
                    Some((message, url, attention_generation, agent_name))
                } else {
                    None
                }
            };
            if let Some((message, url, attention_generation, agent_name)) = attention_live {
                needs_you.push(json!({"kind": "attention", "session_id": s.id, "session_name": s.name,
                    "agent": agent_name, "message": message, "url": url,
                    "attention_generation": attention_generation}));
            }
            // N5: a session held on approval_context is a stalled
            // run the operator must be able to act on (resume or
            // stop). It used to produce no desk card at all: the run
            // showed needs_you/waiting=approval_context while the
            // approvals list and the needs_you list were both empty.
            if s.state == "needs_you" && matches!(s.waiting.as_deref(), Some("ended" | "failed" | "interrupted" | "blocked" | "assistant_disabled" | "approval_context"))
                && !self.current_task(s)?.is_some_and(|t| t.parent_id.is_none() && t.status == "blocked" && !t.reviewed) {
                needs_you.push(json!({"kind": "stalled", "session_id": s.id, "session_name": s.name,
                    "reason": s.waiting, "detail": self.stalled_detail(s)?,
                    "last_message": self.last_assistant_message(&s.id)?.map(|m| clip(&m, 2000))}));
            }
        }
        for routine in self.routines(None, false)? {
            if !routine.enabled && routine.paused_reason.is_some() {
                needs_you.push(json!({
                    "kind":"routine_paused", "routine_id":routine.id, "name":routine.name,
                    "workspace_id":routine.workspace_id, "agent_id":routine.agent_id,
                    "revision":routine.revision, "reason":routine.paused_reason, "failures":routine.failures,
                    "created_at":rfc3339(routine.created_at), "updated_at":rfc3339(routine.updated_at),
                }));
            }
        }
        for t in &tasks {
            // An open person task is waiting on a human, not an agent:
            // surface it in the inbox with everything the save form
            // needs, so completing it never requires the API.
            // A person item still waiting on unfinished work is planned, not yet theirs to
            // act on: it joins the Inbox once it is ready or they mark it in progress.
            if t.owner_kind == "person" && !t.reviewed
                && !matches!(t.status.as_str(), "done" | "cancelled")
                && !(t.status == "open" && self.waiting_on_unfinished(t)) {
                needs_you.push(json!({"kind":"human_task", "task_id":t.id, "code":t.code(),
                    "title":t.title, "brief":t.brief, "done_when":t.done_when,
                    "assigned_to":t.assigned_to, "due_at":t.due_at.map(rfc3339),
                    "output_schema":self.human_output_schema(t)?,
                    "workspace_id":t.workspace_id}));
            }
            if t.parent_id.is_none() && t.status == "blocked" && !t.reviewed {
                needs_you.push(json!({"kind":"blocked_mission", "task_id":t.id, "code":t.code(), "title":t.title,
                    "session_id":t.owner_session, "reason":t.note.as_ref().or(t.result.as_ref()),
                    "outcome":t.outcome,
                    "suggested_actions":["answer","grant_dir","reassign","open_terminal","cancel"]}));
            }
            // Ready for review is the #91 projection's "done, not accepted": an unreviewed
            // result, or a reviewed one whose latest verdict is not achieved. Nothing here
            // defines accepted again.
            // A reviewed result with no declared criteria is accepted by the same rule, so it needs no lookups.
            if t.parent_id.is_none() && t.status == "done" && !Self::task_is_accepted_with(t, None) {
                let c = self.db();
                let current = Self::task_in(&c,t.id)?;
                if current.status == "done" && !Self::task_is_accepted_in(&c, &current)? {
                    let mut review = Self::task_review_in(&c,t.id)?;
                    if current.workflow_step_run_id.is_none()
                        || (!current.reviewed && Self::current_workflow_attempt_in(&c,t.id)?.is_some()
                            && !review["partial_tasks"].as_array().unwrap().is_empty()) {
                        if current.reviewed {
                            // Reviewed, yet not accepted now: say why, so the card can offer a fresh review.
                            let verdict = Self::latest_mission_verdict_in(&c, t.id)?.map(|v| v.verdict);
                            review["reviewed"] = json!(true);
                            review["review_state"] = json!(if verdict.as_deref() == Some("not_achieved") { "not_achieved" } else { "needs_verdict" });
                        }
                        needs_you.push(review);
                    }
                }
            }
        }
        // A GitHub update that failed after its retries: one actionable card per task.
        needs_you.extend(self.tracker_failed_cards()?);
        // Running first, then waiting on the operator, then recent others.
        let rank = |s: &SessionRow| match s.state.as_str() {
            "running" => 0,
            "needs_you" => 1,
            "idle" => 2,
            _ => 3,
        };
        let mut visible: Vec<&SessionRow> = all
            .iter()
            .filter(|s| s.state != "stopped" || now - s.updated_at < 86_400_000)
            .collect();
        visible.sort_by(|a, b| rank(a).cmp(&rank(b)).then(b.updated_at.cmp(&a.updated_at)));
        let sessions = visible
            .iter()
            .map(|s| self.session_json(s))
            .collect::<Result<Vec<_>>>()?;
        let tasks_json = tasks
            .iter()
            .map(|t| self.task_json(t))
            .collect::<Result<Vec<_>>>()?;
        let settings = self.settings()?;
        let agents = self
            .agents(true)?
            .iter()
            .map(|a| self.agent_json(a))
            .collect::<Result<Vec<_>>>()?;
        let addons = self
            .addons()?
            .iter()
            .map(|a| self.addon_json(a))
            .collect::<Result<Vec<_>>>()?;
        let assistant = self.assistant().ok().map(|a| a.id);
        self.stamp_project_ids(&mut needs_you, &all);
        let grouped_needs = self.grouped_needs(&needs_you, &all)?;
        Ok(json!({
            "now": rfc3339(now), "operator": settings.operator,
            "needs_you": needs_you, "grouped_needs": grouped_needs, "sessions": sessions, "tasks": tasks_json,
            "board": self.board(30)?,
            "schedules": self.schedules()?.iter().map(ScheduleRow::to_json).collect::<Vec<_>>(),
            "workspaces": self.workspaces()?, "settings": settings,
            "agents": agents, "addons": addons, "runtimes": self.runtimes_json()?,
            "machine_choices": self.runtime_machine_choices()?,
            "runtime_drivers": crate::store::runtime_driver_specs(),
            "routines":self.routines_json(None, None, false)?,
            "standing_queues":self.standing_queues(None, None)?,
            "workflows":self.workflows(false)?.iter().map(WorkflowRow::to_json).collect::<Vec<_>>(),
            "workflow_blueprints":self.workflow_blueprints()?,
            "workflow_runs":self.workflow_runs(None,None,100)?,
            "approvals":approvals.iter().map(ApprovalRow::to_json).collect::<Vec<_>>(),
            "watches":self.list_watches(false)?.iter().map(WatchRow::to_json).collect::<Vec<_>>(),
            "assistant": {"agent_id": assistant, "session_id": self.assistant_session()?},
        }))
    }

    /// Whether a dependency is still unfinished. A cancelled one will never finish, so it does not
    /// hold an item back (the Planned row says blocked, and the person can decide).
    fn waiting_on_unfinished(&self, t: &TaskRow) -> bool {
        t.depends_on.iter().any(|d| self.task(*d).map_or(false, |x| !matches!(x.status.as_str(), "done" | "cancelled")))
    }

    /// Every Inbox card names the project it belongs to, so the Inbox can be filtered to one
    /// project without guessing from paths. An approval's own requested project wins, then the
    /// mission's, then the conversation's; a card with none of these stays unplaced.
    fn stamp_project_ids(&self, needs: &mut [Value], sessions: &[SessionRow]) {
        for card in needs.iter_mut() {
            let own = card["workspace_id"].as_i64();
            let from_task = || card["task_id"].as_i64().and_then(|id| self.task(id).ok()).map(|t| t.workspace_id);
            let from_session = || card["session_id"].as_str()
                .and_then(|id| sessions.iter().find(|s| s.id == id))
                .and_then(|s| self.session_project(s).ok()).map(|(id, _)| id);
            let project = if card["kind"] == "approval" { own.or_else(from_task).or_else(from_session) }
                else { from_task().or_else(from_session).or(own) };
            card["project_id"] = json!(project);
        }
    }

    /// Earlier assistant conversations, newest first. They stay readable after a fresh start.
    pub fn assistant_history(&self, before: Option<i64>) -> Result<Value> {
        let c = self.db();
        let mut st = c.prepare("SELECT s.rowid,s.id,s.created_at,s.updated_at FROM sessions s JOIN agents a ON a.id=s.agent_id
            WHERE a.builtin='assistant' AND s.id IS NOT (SELECT value FROM meta WHERE key='assistant_session')
            AND (?1 IS NULL OR s.rowid<?1) ORDER BY s.rowid DESC LIMIT 21")?;
        let mut rows = st.query_map([before], |r| Ok((r.get::<_,i64>(0)?,json!({
            "session_id": r.get::<_, String>(1)?, "created_at": rfc3339(r.get(2)?), "updated_at": rfc3339(r.get(3)?),
        }))))?.collect::<rusqlite::Result<Vec<_>>>()?;
        let next = if rows.len()>20 { rows.pop(); rows.last().map(|(id,_)|*id) } else {None};
        Ok(json!({"history":rows.into_iter().map(|(_,v)|v).collect::<Vec<_>>(),"next":next}))
    }

    fn mission_root_in(c: &Connection, mut id: i64) -> Result<i64> {
        while let Some(parent) = Self::task_in(c, id)?.parent_id {
            id = parent;
        }
        Ok(id)
    }

    /// Groups Inbox cards of one mission tree (or one taskless conversation) into an ordered
    /// checklist. Cards are copied unchanged; `needs_you` stays the authoritative flat list.
    fn grouped_needs(&self, needs: &[Value], sessions: &[SessionRow]) -> Result<Vec<Value>> {
        let c = self.db();
        let by_id: std::collections::HashMap<&str, &SessionRow> = sessions.iter().map(|s| (s.id.as_str(), s)).collect();
        let mut order: Vec<String> = vec![];
        let mut members: std::collections::HashMap<String, Vec<usize>> = Default::default();
        for (i, card) in needs.iter().enumerate() {
            let key = if let Some(task) = card["task_id"].as_i64() {
                format!("task:{}", Self::mission_root_in(&c, task)?)
            } else if let Some(session) = card["session_id"].as_str() {
                match by_id.get(session).map(|s| Self::current_task_in(&c, s)).transpose()?.flatten() {
                    Some(task) => format!("task:{}", Self::mission_root_in(&c, task.id)?),
                    None => format!("session:{session}"),
                }
            } else {
                match Self::need_ref(card).as_str() {
                    Some(id) => format!("{}:{id}", card["kind"].as_str().unwrap_or("card")),
                    None => format!("card:{i}"),
                }
            };
            if !members.contains_key(&key) {
                order.push(key.clone());
            }
            members.entry(key).or_default().push(i);
        }
        let rank = |kind: &str| match kind {
            "questions" => 0,
            "settled" => 1,
            "approval" => 2,
            "human_task" => 1,
            "workflow_gate" | "intent_verification" | "watch_budget" | "message_budget" => 3,
            "attention" => 4,
            "stalled" | "blocked_mission" | "tracker_failed" => 5,
            "review" => 9,
            _ => 6,
        };
        let mut groups = vec![];
        for key in order {
            let mut idx = members.remove(&key).unwrap_or_default();
            idx.sort_by_key(|&i| (rank(needs[i]["kind"].as_str().unwrap_or("")), i));
            let items: Vec<Value> = idx.iter().map(|&i| Self::with_scope(needs[i].clone()))
                .map(|mut card| {
                    if card["kind"] == "review" {
                        card["accept_blocked_by"] = json!(Self::review_blockers_in(&c, &card)?);
                    }
                    Ok(card)
                }).collect::<Result<_>>()?;
            let checklist: Vec<Value> = items.iter().enumerate().map(|(n, card)| json!({
                "step": n + 1, "kind": card["kind"], "ref": Self::need_ref(card), "label": Self::need_label(card),
            })).collect();
            let task = key.strip_prefix("task:").and_then(|id| id.parse::<i64>().ok());
            let task_row = task.map(|id| Self::task_in(&c, id)).transpose()?;
            let mut session_ids: Vec<&str> = items.iter().filter_map(|card| card["session_id"].as_str()).collect();
            session_ids.sort_unstable();
            session_ids.dedup();
            let title = if let Some(task) = &task_row {
                task.title.clone()
            } else {
                Self::standalone_group_title(&items[0])
            };
            groups.push(json!({
                "group_id": key,
                "kind": if task.is_some() { "mission" } else if key.starts_with("session:") { "conversation" } else { "standalone" },
                "task_id": task, "code": task_row.as_ref().map(|t| t.code()), "title": title,
                "session_ids": session_ids, "items": items, "checklist": checklist,
            }));
        }
        Ok(groups)
    }

    fn need_ref(card: &Value) -> Value {
        for field in ["set_id", "approval_id", "gate_id", "decision_id", "routine_id", "task_id", "session_id"] {
            if !card[field].is_null() {
                return card[field].clone();
            }
        }
        Value::Null
    }

    fn protected_hold_reason(who: &str, kind: &str, assistant: &str) -> String {
        if kind == "assistant_disabled" {
            return format!("{who} is on hold: the assistant {assistant} is turned off. Resolve this first.");
        }
        let cause = match kind {
            "approval_context" => " an approval whose situation changed",
            "watch_budget" => " a further matching change reached the check-in limit",
            _ => "",
        };
        if cause.is_empty() { format!("{who} is on hold. Resolve this first.") } else { format!("{who} is on hold:{cause}. Resolve this first.") }
    }

    fn need_label(card: &Value) -> String {
        let text = |field: &str| first_line(card[field].as_str().unwrap_or(""), 200);
        let person = || if card["agent"].as_str().is_some_and(|value| !value.is_empty()) {
            text("agent")
        } else {
            text("session_name")
        };
        match card["kind"].as_str().unwrap_or("") {
            "questions" => format!("Answer the open questions: {}", text("title")),
            "settled" => format!("Start implementing: {}", text("title")),
            "approval" => {
                let target = card["target"].as_str().unwrap_or("");
                let multiline = target.lines().filter(|l| !l.trim().is_empty()).count() > 1;
                match card["scope_kind"].as_str() {
                    Some("dir_access") => format!("Approve or deny folder access: {}. Open Inbox for the full request.", text("target")), // copy-lint: technical
                    Some(_) if multiline => "Approve or deny an action. The exact request is in its details. Open Inbox for the full request.".to_owned(),
                    Some(_) => format!("Approve or deny an action: {}. Open Inbox for the full request.", text("target")),
                    None => format!("Approve or deny access: {}. Open Inbox for the full request.", text("target")),
                }
            }
            "attention" => format!("Reply to {}: {}", person(), text("message")),
            "stalled" => format!("Resolve the problem: {}", text("detail")),
            "blocked_mission" => format!("Unblock the mission: {}", text("reason")),
            "human_task" => format!("Do this task yourself, then save the result: {}", text("title")),
            "review" => format!("Accept or send back: {}", text("title")),
            "workflow_gate" => format!(
                "Decide at gate {} in {}",
                text("step"),
                text("workflow")
            ),
            "intent_verification" => format!(
                "Verify the external effect at step {} in {} before it can continue",
                text("step"),
                text("workflow")
            ),
            "watch_budget" => format!(
                "{} paused after {} check-ins and a further matching change",
                text("assistant"),
                card["limit"].as_i64().unwrap_or(0)
            ),
            "message_budget" => format!(
                "{} paused after {} automatic message wakes",
                person(),
                card["limit"].as_i64().unwrap_or(0)
            ),
            "tracker_failed" => format!("Retry the GitHub update for {}: {}", text("code"), text("detail")),
            "routine_paused" => format!(
                "Routine {} paused after {} failures",
                text("name"),
                card["failures"].as_i64().unwrap_or(0)
            ),
            _ => "Something needs your attention before this can continue".to_owned(),
        }
    }

    fn standalone_group_title(card: &Value) -> String {
        let text = |field: &str| first_line(card[field].as_str().unwrap_or(""),200);
        let person = || {
            let agent = text("agent");
            if agent.is_empty() { text("session_name") } else { agent }
        };
        match card["kind"].as_str().unwrap_or("") {
            "questions" => format!("Questions · {}", text("title")),
            "settled" => format!("Settled · {}", text("title")),
            "approval" => format!("Approval · {}", text("target")),
            "attention" => format!("Attention · {}", person()),
            "stalled" => format!("Problem · {}", if text("session_name").is_empty() { text("detail") } else { text("session_name") }),
            "blocked_mission" => format!("Blocked mission · {}", text("title")),
            "human_task" => format!("Your task · {}", text("title")),
            "review" => format!("Review · {}", text("title")),
            "workflow_gate" => format!("Gate · {} · {}", text("workflow"),text("step")),
            "intent_verification" => format!("Verify external effect · {} · {}", text("workflow"),text("step")),
            "watch_budget" => format!("Watch budget · {} check-ins", text("assistant")),
            "message_budget" => format!("Message budget · {}", person()),
            "routine_paused" => format!("Routine · {}", text("name")),
            kind => {
                let words = kind.replace('_', " ");
                let mut chars = words.chars();
                chars.next().map(|first| format!("{}{}", first.to_uppercase(), chars.as_str())).unwrap_or(words)
            }
        }
    }

    /// Only the question-round answer and start routes read `allow_publish`; the flag in any other
    /// operation's display text is ignored by its handler, so it must not be described as a grant.
    /// The operation is the `METHOD path` line the mutation approval is stored with.
    fn consumes_allow_publish(target: &str) -> bool {
        let mut parts = target.lines().next().unwrap_or("").split(' ');
        let (Some("POST"), Some(path), None) = (parts.next(), parts.next(), parts.next()) else { return false };
        let segments: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        matches!(segments[..], ["api", "questions", id, "answers" | "start"] if !id.is_empty())
    }

    /// Adds a plain-language `scope` to cards whose authority is easy to misread.
    fn with_scope(mut card: Value) -> Value {
        let scope = match card["kind"].as_str() {
            Some("approval") => {
                let target = card["target"].as_str().unwrap_or("");
                match card["scope_kind"].as_str() {
                    Some("dir_access") => Some(format!("Lets the agent read and write files in {target}, and loads .github/skills and .github/agents there as trusted configuration.")),
                    Some("git_push" | "external_publish") => Some("Target-scoped publication cannot be approved here: no grant is created. Publish separately; run-wide allow_publish is a separate operator setting, not this request.".to_owned()),
                    Some("api_mutation") => {
                        let mut text = if target.contains(DIR_TRUST_DISCLOSURE) {
                            "Lets the agent make one change through the Krino API, including directory access: read and write files, and loads .github/skills and .github/agents as trusted configuration.".to_owned()
                        } else {
                            "Lets the agent make one change through the Krino API; check the exact request first.".to_owned()
                        };
                        if Self::consumes_allow_publish(target) {
                            if target.contains("\"allow_publish\":\"true\"") {
                                text.push_str(" This request sets allow_publish, which permits publishing for the whole run, not one target.");
                            } else if target.contains("\"allow_publish\":\"false\"") {
                                text.push_str(" This request leaves allow_publish off.");
                            }
                        }
                        Some(text)
                    }
                    _ => None,
                }
            }
            Some("settled") => Some("Starting implementation sends the brief to the agent. Publishing (allow_publish) is off unless you allow it, and then applies to the whole run, not one target.".to_owned()),
            _ => None,
        };
        if let Some(scope) = scope {
            card["scope"] = json!(scope);
        }
        card
    }

    /// Why this review's Accept would be refused: `check_workflow_review_in` is the authority, so an
    /// ordinary review (no workflow identity) is never locked. Causes are named only when the same
    /// predicates attribute them; otherwise a generic reason is returned.
    fn review_blockers_in(c: &Connection, card: &Value) -> Result<Vec<Value>> {
        let Some(root) = card["task_id"].as_i64() else { return Ok(vec![]) };
        let refused = match Self::check_workflow_review_in(c, root, card["review_identity"].as_str()) {
            Ok(()) => return Ok(vec![]),
            Err(e) if e.status == 409 => e,
            Err(e) => return Err(e),
        };
        if refused.code == "WORKFLOW_REVIEW_CHANGED" {
            return Ok(vec![json!({"kind":"review_changed","id":root.to_string(),"reason":refused.message})]);
        }
        let mut blockers = Self::accept_blockers_in(c, root)?;
        if blockers.is_empty() {
            blockers.push(json!({"kind":"unfinished_work","id":root.to_string(),"reason":refused.message}));
        }
        Ok(blockers)
    }

    fn accept_blockers_in(c: &Connection, root: i64) -> Result<Vec<Value>> {
        let mut blockers = vec![];
        for session in Self::task_current_sessions_in(c, root)? {
            let owns = Self::current_task_in(c, &session)?
                .is_some_and(|t| t.status != "cancelled" && t.owner_session.as_deref() == Some(&session.id));
            blockers.extend(Self::session_accept_blockers_in(c, &session, owns)?);
            if !owns {
                continue;
            }
            let mut st = c.prepare(
                "WITH RECURSIVE children(id) AS (
                   SELECT id FROM sessions WHERE parent_id=?1 AND task_id IS NULL
                   UNION SELECT s.id FROM sessions s JOIN children p ON s.parent_id=p.id WHERE s.task_id IS NULL)
                 SELECT id FROM children")?;
            let children = st.query_map([&session.id], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
            for child in children {
                let child = Self::session_in(c, &child)?;
                if Self::current_task_in(c, &child)?.is_none() {
                    blockers.extend(Self::session_accept_blockers_in(c, &child, true)?);
                }
            }
        }
        Ok(blockers)
    }

    fn session_accept_blockers_in(c: &Connection, s: &SessionRow, include_failure: bool) -> Result<Vec<Value>> {
        let refused = match Self::check_review_quiescent_in(c, &s.id, include_failure) {
            Ok(()) => return Ok(vec![]),
            Err(e) if e.status == 409 => e,
            Err(e) => return Err(e),
        };
        let who = &s.name;
        let mut out = vec![];
        if Self::check_queue_quiescent_in(c, &s.id, false).is_err() {
            // Only the unfinished-work conditions that predicate checks directly on this conversation.
            let mut runs = c.prepare("SELECT id FROM runs WHERE session_id=?1 AND ended_at IS NULL ORDER BY id")?;
            for run in runs.query_map([&s.id], |r| r.get::<_, i64>(0))? {
                out.push(json!({"kind":"native_run","id":run?.to_string(),"reason":format!("{who} is still running")}));
            }
            let mut inputs = c.prepare("SELECT id FROM operator_messages WHERE session_id=?1 AND delivered_at IS NULL ORDER BY id")?;
            for input in inputs.query_map([&s.id], |r| r.get::<_, i64>(0))? {
                out.push(json!({"kind":"operator_input","id":input?.to_string(),"reason":format!("Your message to {who} has not been delivered yet")}));
            }
            if out.is_empty() {
                out.push(json!({"kind":"unfinished_work","id":s.id,"reason":format!("{who} has unfinished work, queued input, holds or continuations that must finish first")}));
            }
            return Ok(out);
        }
        if s.waiting.as_deref() == Some("message_budget") {
            return Ok(vec![json!({"kind":"message_budget","id":s.id,"reason":format!("{who} is paused on its automatic message budget")})]);
        }
        // The predicate reports its first hold; name that one rather than every condition that looks similar.
        let hold = Self::review_hold_in(c, s, include_failure)?;
        match hold {
            Some(kind @ ("questions" | "settled")) => {
                let mut sets = c.prepare("SELECT id,title FROM question_sets WHERE session_id=?1 AND state IN ('open','settled') ORDER BY id")?;
                let rows = sets.query_map([&s.id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                // Several rounds may be exempt from the hold, so a single round is named only when it is unambiguous.
                out.push(match rows.as_slice() {
                    [(id, title)] if kind == "questions" => json!({"kind":kind,"id":id,"reason":format!("{who} is waiting for answers to \"{title}\"")}),
                    [(id, title)] => json!({"kind":kind,"id":id,"reason":format!("The settled brief \"{title}\" from {who} has not been started or dismissed")}),
                    _ => json!({"kind":kind,"id":s.id,"reason":format!("{who} has a question round that is waiting for an answer or for its brief to be started")}),
                });
            }
            Some("attention") => {
                let message = s.attention_message.as_deref().unwrap_or("");
                out.push(json!({"kind":"attention","id":s.id,"reason":format!("{who} asked for attention: {}", clip(message, 200))}));
            }
            Some("approval") => {
                let task = Self::current_task_in(c, s)?.map(|t| t.id);
                let mut approvals = c.prepare("SELECT id,reason FROM approvals WHERE session_id=?1 AND status='pending'
                    AND (expires_at IS NULL OR expires_at>?2) AND task_id IS ?3 AND agent_id IS ?4 ORDER BY id")?;
                for row in approvals.query_map(params![s.id, now_ms(), task, s.agent_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
                    let (id, reason) = row?;
                    out.push(json!({"kind":"approval","id":id,"reason":format!("An approval for {who} is still pending: {}", clip(&reason, 200))}));
                }
            }
            Some(kind @ ("failed" | "interrupted")) => {
                out.push(json!({"kind":"stalled","id":s.id,"reason":format!("{who} ended {kind}; resolve it before Accept")}));
            }
            Some(kind) => out.push(json!({"kind":kind,"id":s.id,"reason":Self::protected_hold_reason(who, kind, &Self::settings_in(c)?.names().quoted_assistant())})),
            None => {}
        }
        if out.is_empty() {
            out.push(json!({"kind":"unfinished_work","id":s.id,"reason":refused.message}));
        }
        Ok(out)
    }

    /// Answered question rounds that matter to `session`: its own, its parent's, the sessions that
    /// own its task's dependencies and its parent task. Decisions answered once reach every
    /// dependent agent without the operator relaying them.
    fn decisions_for(&self, s: &SessionRow, task: Option<&TaskRow>) -> Result<Vec<Value>> {
        let project_id = task.map_or(s.workspace_id, |t| t.workspace_id);
        let mut sources: Vec<String> = vec![s.id.clone()];
        if let Some(p) = &s.parent_id {
            sources.push(p.clone());
        }
        if let Some(t) = task {
            let mut related: Vec<i64> = t.depends_on.clone();
            if let Some(p) = t.parent_id {
                related.push(p);
            }
            for id in related {
                if let Ok(rt) = self.task(id) {
                    if let Some(o) = rt.owner_session {
                        if !sources.contains(&o) {
                            sources.push(o);
                        }
                    }
                }
            }
        }
        let mut out = vec![];
        for src in &sources {
            if src != &s.id && !self.session(src).and_then(|other| self.session_project(&other)).is_ok_and(|(id, _)| id == project_id) {
                continue;
            }
            for set in self.session_question_sets(src)? {
                if matches!(set.state.as_str(), "answered" | "settled" | "implementing") || set.round > 1 {
                    let last_answered = if set.state == "open" { set.round - 1 } else { set.round };
                    let mut text = vec![];
                    for r in 1..=last_answered.max(0) {
                        text.push(set.answers_text(r).lines().filter(|l| !l.starts_with("Next:") && !l.starts_with("The ")).collect::<Vec<_>>().join("\n"));
                    }
                    out.push(json!({"set_id": set.id, "title": set.title, "asked_by": if src == &s.id { "you".to_owned() } else { self.session(src).map(|x| x.name).unwrap_or_default() },
                        "answers": text.join("\n"), "summary": set.summary}));
                }
            }
        }
        Ok(out)
    }

    /// Everything an agent needs on arrival.
    pub fn agent_state(&self, session: &str, mission: Option<i64>) -> Result<Value> {
        self.agent_state_for_run(session, None, mission)
    }

    pub fn agent_state_for_run(&self, session: &str, native_run: Option<i64>, mission: Option<i64>) -> Result<Value> {
        let s = self.session(session)?;
        self.touch(session)?;
        let task = self.call_task(&s, native_run, mission)?;
        let (project_id, project) = task.as_ref().map(|t| (t.workspace_id, t.workspace.as_str()))
            .unwrap_or((s.workspace_id, s.workspace.as_str()));
        let task_json = match &task {
            Some(t) => {
                let deps = t
                    .depends_on
                    .iter()
                    .filter_map(|d| self.task(*d).ok())
                    .filter(|d| d.workspace_id == project_id)
                    .map(|d| json!({"id": d.id, "code": d.code(), "title": d.title, "status": d.status, "result": d.result}))
                    .collect::<Vec<_>>();
                let subs = self
                    .subtasks(t.id)?
                    .iter()
                    .filter(|x| x.workspace_id == project_id)
                    .map(|x| {
                        let owner = x.owner_session.as_ref().and_then(|o| self.session(o).ok()).map(|o| o.name);
                        json!({"id": x.id, "code": x.code(), "title": x.title, "status": x.status, "owner": owner, "result": x.result, "note": x.note})
                    })
                    .collect::<Vec<_>>();
                let parent = t
                    .parent_id
                    .and_then(|p| self.task(p).ok())
                    .filter(|p| p.workspace_id == project_id)
                    .map(|p| json!({"id": p.id, "code": p.code(), "title": p.title, "brief": clip(&p.brief, 4000)}));
                json!({"id": t.id, "code": t.code(), "title": t.title, "brief": t.brief, "done_when": t.done_when, "status": t.status,
                    "note": t.note, "result": t.result, "outcome":t.outcome, "routine":t.routine,
                    "handoff": t.handoff.as_deref().and_then(|h| serde_json::from_str::<Value>(h).ok()),
                    "depends_on": deps, "subtasks": subs, "parent": parent})
            }
            None => Value::Null,
        };
        let others = self
            .sessions()?
            .into_iter()
            .filter(|o| o.id != s.id && matches!(o.state.as_str(), "running" | "needs_you")
                && self.session_project(o).is_ok_and(|(id, _)| id == project_id))
            .map(|o| json!({"id": o.id, "name": o.name, "state": o.state, "task": o.task_id.map(code), "activity": o.activity}))
            .collect::<Vec<_>>();
        let project_tasks: Vec<_> = self.tasks()?.into_iter().filter(|t| t.workspace_id == project_id).collect();
        let project_task_ids: std::collections::HashSet<_> = project_tasks.iter().map(|t| t.id).collect();
        let open_tasks = project_tasks.iter()
            .filter(|t| matches!(t.status.as_str(), "open" | "active" | "blocked"))
            .map(|t| {
                let owner = t.owner_session.as_ref().and_then(|o| self.session(o).ok()).map(|o| o.name);
                json!({"id": t.id, "code": t.code(), "title": t.title, "status": t.status, "owner": owner,
                    "priority": t.priority, "depends_on": t.depends_on.iter().filter(|id| project_task_ids.contains(id)).collect::<Vec<_>>()})
            })
            .collect::<Vec<_>>();
        let board = self.native_mail_presentation(self.project_mail(project_id, true, 10)?,native_run)?;
        let waiting_set = self.session_waiting_set(&s.id)?.map(|set| set.to_json());
        let names = self.settings()?.names();
        let operator = names.quoted_operator();
        let product = names.quoted_product();
        let me = s.agent_id.as_deref().and_then(|a| self.agent(a).ok());
        // Only the operator's standing assistant has the desk-wide team view.
        // A matching name, agent ID on an old session or workspace is insufficient.
        let desk_assistant = me.as_ref().is_some_and(AgentRow::is_assistant)
            && self.assistant_session()?.as_deref() == Some(s.id.as_str());
        let all_sessions: Vec<_> = self.sessions()?.into_iter()
            .filter(|o| desk_assistant || self.session_project(o).is_ok_and(|(id, _)| id == project_id)).collect();
        let team: Vec<Value> = self
            .agents(false)?
            .into_iter()
            .filter(|a| a.builtin.is_none() && (desk_assistant || a.workspace_id.is_none_or(|id| id == project_id)))
            .map(|a| {
                let (working, open) = if desk_assistant {
                    self.agent_counts(&a.id).unwrap_or((0, 0))
                } else {
                    let working = all_sessions.iter().filter(|o| o.agent_id.as_ref() == Some(&a.id) && o.state == "running").count();
                    let open = project_tasks.iter().filter(|t| t.agent_id.as_ref() == Some(&a.id) && matches!(t.status.as_str(), "open" | "active" | "blocked")).count();
                    (working as i64, open as i64)
                };
                // Where to reach the agent with krino-message: its conversations that aren't stopped.
                let conversations: Vec<Value> = all_sessions
                    .iter()
                    .filter(|o| o.agent_id.as_deref() == Some(a.id.as_str()) && o.state != "stopped" && o.id != s.id)
                    .take(5)
                    .map(|o| json!({"id": o.id, "name": o.name, "state": o.state, "mission": o.task_id.map(code), "project": o.workspace}))
                    .collect();
                json!({"id": a.id, "name": a.name, "role": a.role, "working": working, "missions_open": open, "conversations": conversations})
            })
            .collect();
        let guidance = if s.origin == "launched" {
            format!(
                "You are an agent in {product} for {operator}. Do the work with your own tools. Report progress with krino-update; split independent work with krino-delegate; claim shared files or resources with krino-claim; ask {operator} with krino-publish_questions and then end your turn; finish a mission with krino-report and end your turn."
            )
        } else {
            format!("Pass \"session\": \"{}\" on {product} calls. Ask {operator} with krino-publish_questions; {product} shows the answers in krino-read_answers.", s.id)
        };
        let you_name = if me.as_ref().is_some_and(AgentRow::is_assistant) {
            names.assistant.clone()
        } else {
            s.name.clone()
        };
        let agent = me.map(|a| {
            let name = if a.is_assistant() { names.assistant.clone() } else { a.name };
            json!({"id": a.id, "name": name, "role": a.role})
        });
        Ok(json!({
            "you": {"session": s.id, "name": you_name, "workspace": s.workspace, "origin": s.origin,
                "permissions": s.permissions, "parent": s.parent_id,
                "agent": agent},
            "mission": task_json,
            "decisions": self.decisions_for(&s, task.as_ref())?,
            "project": {"path": project, "open_missions": open_tasks, "conversations": others,
                "claims": self.active_claims(project_id)?, "memory": self.search_project_knowledge(project_id, "", 5)?},
            "team": team,
            "board": board,
            "inbox": self.native_mail_presentation(self.unread_mail(&s, false)?,native_run)?,
            "questions": waiting_set,
            "guidance": guidance,
        }))
    }

    /// The Krino assistant's standing conversation, once there is one.
    pub fn assistant_session(&self) -> Result<Option<String>> {
        Ok(match self.meta("assistant_session")? {
            Some(id) if self.session(&id).is_ok() => Some(id),
            _ => None,
        })
    }

    /// Attempt telemetry read from stored step runs, their native runs and recorded AG-UI events.
    /// Nothing is estimated: elapsed time appears once an attempt settles, tool calls are the events
    /// still recorded, and token counts appear only when the CLI emitted them.
    pub(crate) fn attach_workflow_telemetry_in(c: &Connection, run: &WorkflowRunRow, rows: &[WorkflowStepRunRow], detail: &mut Value) -> Result<()> {
        let mut total_tokens: std::collections::BTreeMap<String, Option<u64>> = std::collections::BTreeMap::new();
        let (mut tool_calls, mut agent_runs, mut usage_runs) = (0i64, 0i64, 0i64);
        let mut steps = vec![];
        for row in rows {
            let mut telemetry = json!({"attempt":row.attempt,"reworks":row.generation - 1});
            if let Some(done) = row.completed_at {
                telemetry["elapsed_ms"] = json!((done - row.created_at).max(0));
            }
            if matches!(row.kind.as_str(), "mission" | "task") {
                let t = Self::task_telemetry_in(c, row.id, row.task_id)?;
                tool_calls += t.calls;
                agent_runs += t.runs;
                usage_runs += t.usage_runs;
                telemetry["tool_calls_recorded"] = json!(t.calls);
                telemetry["tool_calls_unidentified"] = json!(t.unidentified_calls);
                telemetry["agent_runs"] = json!(t.runs);
                telemetry["native_launches"] = json!(t.launches);
                telemetry["runs_without_model"] = json!(t.runs_without_model);
                telemetry["models"] = json!(t.models);
                if let [model] = t.models.as_slice() {
                    if t.runs_without_model == 0 {
                        telemetry["model"] = json!(model);
                    }
                }
                if !t.tokens.is_empty() {
                    for (name, n) in &t.tokens {
                        let total = total_tokens.entry(name.clone()).or_insert(Some(0));
                        *total = total.and_then(|sum| sum.checked_add(*n));
                    }
                    telemetry["tokens"] = json!(t.tokens);
                    telemetry["usage_runs"] = json!(t.usage_runs);
                }
            }
            steps.push(telemetry);
        }
        // Attempts beyond the first of each step; three attempts of one step are two reworks.
        let reworks = rows.len() - rows.iter().map(|r| r.step_key.as_str()).collect::<std::collections::BTreeSet<_>>().len();
        let mut summary = json!({"attempts":rows.len(),"reworks":reworks,"tool_calls_recorded":tool_calls,"agent_runs":agent_runs});
        if let Some(done) = run.completed_at {
            summary["elapsed_ms"] = json!((done - run.created_at).max(0));
        }
        let total_tokens = total_tokens.into_iter().filter_map(|(k, n)| Some((k, n?))).collect::<std::collections::BTreeMap<_, _>>();
        if !total_tokens.is_empty() {
            summary["tokens"] = json!(total_tokens);
            summary["usage_runs"] = json!(usage_runs);
        }
        for (step, telemetry) in detail["steps"].as_array_mut().expect("steps array").iter_mut().zip(steps) {
            step["telemetry"] = telemetry;
        }
        detail["telemetry"] = summary;
        Ok(())
    }

    /// Telemetry of exactly the native runs stored against this attempt's own task (`runs.task_id`
    /// of the task bound to the step run); other runs of the same session never count.
    /// A conversation is reused only for the same runtime, independent of its agent's current default.
    fn task_telemetry_in(c: &Connection, step_run: i64, task: Option<i64>) -> Result<TaskTelemetry> {
        let mut out = TaskTelemetry::default();
        let Some(task) = task else { return Ok(out) };
        let runs = c.prepare(
            "SELECT r.id,r.resolved_model,r.activated_at IS NOT NULL,r.session_id,s.tool
             FROM runs r JOIN tasks t ON t.id=r.task_id LEFT JOIN sessions s ON s.id=r.session_id
             WHERE r.task_id=?1 AND t.workflow_step_run_id=?2 ORDER BY r.id")?
            .query_map(params![task, step_run], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?,
                r.get::<_, bool>(2)?, r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let mut reported = c.prepare("SELECT json_extract(data,'$.model') FROM events
            WHERE run_id=?1 AND type='RUN_STARTED' AND json_type(data,'$.model')='text'
            AND trim(json_extract(data,'$.model'))!='' ORDER BY id")?;
        let mut totals: std::collections::BTreeMap<String, Option<u64>> = std::collections::BTreeMap::new();
        for (run, requested, activated, session_id, tool) in runs {
            let mut models = Vec::new();
            if activated {
                for row in reported.query_map([run], |r| r.get::<_, String>(0))? {
                    let model = row?;
                    if !out.models.contains(&model) { out.models.push(model.clone()); }
                    if models.last() != Some(&model) { models.push(model); }
                }
            }
            let mut launch = json!({"run_id":run,"session_id":session_id,"activation_recorded":activated,"resolved_model":requested,"reported_models":models});
            if let Some(tool) = tool.filter(|_| activated) {
                launch["tool"] = json!(tool);
            }
            out.launches.push(launch);
            if !activated { continue; }
            out.runs += 1;
            out.runs_without_model += i64::from(models.is_empty());
            let (identified, unidentified) = c.query_row(
                "SELECT COUNT(DISTINCT NULLIF(json_extract(data,'$.toolCallId'),'')), COUNT(*) FILTER (WHERE NULLIF(json_extract(data,'$.toolCallId'),'') IS NULL)
                 FROM events WHERE run_id=?1 AND type='TOOL_CALL_START'",
                [run], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
            out.calls += identified + unidentified;
            out.unidentified_calls += unidentified;
            // A run reports its usage once; a repeated final event is the same measurement.
            let data: Option<String> = c.query_row(
                "SELECT data FROM events WHERE run_id=?1 AND type='RUN_FINISHED' ORDER BY id DESC LIMIT 1",
                [run], |r| r.get(0)).optional()?;
            let counts = data.and_then(|d| serde_json::from_str::<Value>(&d).ok())
                .and_then(|d| d["result"]["usage"].as_object().cloned())
                .map(|usage| usage.iter().filter_map(|(k, v)| Some((token_count_name(k)?, v.as_u64()?))).collect::<Vec<_>>())
                .unwrap_or_default();
            if counts.is_empty() {
                continue;
            }
            out.usage_runs += 1;
            let mut seen = std::collections::BTreeSet::new();
            for (name, n) in counts {
                if seen.insert(name.clone()) {
                    let total = totals.entry(name).or_insert(Some(0));
                    *total = total.and_then(|sum| sum.checked_add(n));
                }
            }
        }
        out.tokens = totals.into_iter().filter_map(|(k, n)| Some((k, n?))).collect();
        Ok(out)
    }
}

#[derive(Default)]
struct TaskTelemetry {
    launches: Vec<Value>,
    calls: i64,
    unidentified_calls: i64,
    runs: i64,
    usage_runs: i64,
    models: Vec<String>,
    runs_without_model: i64,
    tokens: std::collections::BTreeMap<String, u64>,
}

/// Only these documented count fields are token counts; any other numeric usage field is not.
fn token_count_name(key: &str) -> Option<String> {
    let normalized = key.chars().filter(|c| *c != '_' && *c != '-').collect::<String>().to_ascii_lowercase();
    ["inputtokens", "outputtokens", "totaltokens", "prompttokens", "completiontokens", "cachedtokens", "reasoningtokens"]
        .contains(&normalized.as_str()).then(|| key.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_need_kind_has_a_plain_label() {
        let cases = [
            (json!({"kind":"questions","title":"Database shape?"}), "Answer the open questions: Database shape?"),
            (json!({"kind":"settled","title":"Ship it"}), "Start implementing: Ship it"),
            (json!({"kind":"approval","target":"C:\\work"}), "Approve or deny access: C:\\work. Open Inbox for the full request."),
            (json!({"kind":"attention","agent":"Ada Lovelace","message":"Review notes"}), "Reply to Ada Lovelace: Review notes"),
            (json!({"kind":"review","title":"Release build"}), "Accept or send back: Release build"),
            (json!({"kind":"blocked_mission","reason":"Waiting for access"}), "Unblock the mission: Waiting for access"),
            (json!({"kind":"workflow_gate","step":"Feature review","workflow":"Ship release"}), "Decide at gate Feature review in Ship release"),
            (json!({"kind":"watch_budget","assistant":"Friday","limit":10}), "Friday paused after 10 check-ins and a further matching change"),
            (json!({"kind":"message_budget","agent":"Coder","limit":20}), "Coder paused after 20 automatic message wakes"),
            (json!({"kind":"routine_paused","name":"Nightly check","failures":3}), "Routine Nightly check paused after 3 failures"),
            (json!({"kind":"stalled","detail":"The agent ended its turn."}), "Resolve the problem: The agent ended its turn."),
        ];

        for (card, expected) in cases {
            let kind = card["kind"].as_str().unwrap();
            let label = Store::need_label(&card);
            assert_eq!(label, expected, "{kind}");
            assert_ne!(label, kind.replace('_', " "), "{kind}");
            assert!(!label.contains('_'), "{kind}");
        }

        let literal = json!({"kind":"attention","agent":"Ada_Lovelace","message":"Review my_notes"});
        assert_eq!(Store::need_label(&literal), "Reply to Ada_Lovelace: Review my_notes");
        let literal_gate = json!({"kind":"workflow_gate","step":"feature_review","workflow":"ship_release"});
        assert_eq!(Store::need_label(&literal_gate), "Decide at gate feature_review in ship_release");
        assert_eq!(Store::need_label(&json!({"kind":"unfinished_work"})), "Something needs your attention before this can continue");
    }

    #[test]
    fn approval_labels_tell_folder_access_from_an_action_and_never_clip_structured_requests() {
        let fixture: Value = serde_json::from_str(include_str!("../../tests/approval_checklist.json")).unwrap();
        let (store, _dir) = test_store();
        let groups = store.grouped_needs(fixture["items"].as_array().unwrap(), &[]).unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["checklist"], fixture["checklist"]);
        let folder = json!({"kind":"approval","scope_kind":"dir_access","target":"C:\\work"});
        assert_eq!(Store::need_label(&folder), "Approve or deny folder access: C:\\work. Open Inbox for the full request.");
        let action = json!({"kind":"approval","scope_kind":"api_mutation","target":"POST /api/tasks/4/cancel"});
        assert_eq!(Store::need_label(&action), "Approve or deny an action: POST /api/tasks/4/cancel. Open Inbox for the full request.");
        for target in ["POST /api/questions/q1/answers\n{\"allow_publish\":true,\"answers\":[]}", "git push\norigin main"] {
            let label = Store::need_label(&json!({"kind":"approval","scope_kind":"api_mutation","target":target}));
            assert_eq!(label, "Approve or deny an action. The exact request is in its details. Open Inbox for the full request.");
            assert!(!label.contains("allow_publish") && !label.contains("POST") && !label.contains("origin"), "{label}");
        }
        let publish = Store::need_label(&json!({"kind":"approval","scope_kind":"git_push","target":"origin main"}));
        assert_eq!(publish, "Approve or deny an action: origin main. Open Inbox for the full request.");
    }

    #[test]
    fn protected_hold_reasons_use_plain_words() {
        for (kind, plain) in [
            ("approval_context", "an approval whose situation changed"),
            ("assistant_disabled", "the assistant \"Friday\" is turned off"),
            ("watch_budget", "a further matching change reached the check-in limit"),
        ] {
            let reason = Store::protected_hold_reason("Ada", kind, "\"Friday\"");
            assert_eq!(reason, format!("Ada is on hold: {plain}. Resolve this first."), "{kind}");
            assert!(!reason.contains('_') && !reason.contains("protected hold"), "{kind}");
        }
        assert_eq!(Store::protected_hold_reason("Ada", "new_kind", "\"Friday\""), "Ada is on hold. Resolve this first.");
    }

    #[test]
    fn standalone_groups_have_titles() {
        let (s, _dir) = test_store();
        let cards = [
            json!({"kind":"workflow_gate","gate_id":"gate-1","step":"Feature review","workflow":"Ship release"}),
            json!({"kind":"watch_budget","decision_id":"watch-1","assistant":"Assistant","limit":10}),
            json!({"kind":"approval","approval_id":"approval-1","target":"C:\\work"}),
            json!({"kind":"routine_paused","routine_id":1,"name":"Nightly check","failures":3}),
        ];

        let groups = s.grouped_needs(&cards, &[]).unwrap();
        assert!(groups.iter().all(|group| group["kind"] == "standalone"));
        for (group, title) in groups.iter().zip(["Gate · Ship release · Feature review",
            "Watch budget · Assistant check-ins","Approval · C:\\work","Routine · Nightly check"]) {
            assert_eq!(group["title"], title);
        }
        assert!(groups.iter().all(|group| {
            let title = group["title"].as_str().unwrap_or("");
            !title.is_empty() && !title.contains('_')
        }));

        let literal = s.grouped_needs(
            &[json!({"kind":"workflow_gate","gate_id":"literal-gate","step":"feature_review","workflow":"ship_release"})],
            &[],
        ).unwrap();
        assert_eq!(literal[0]["title"], "Gate · ship_release · feature_review");
        assert_eq!(literal[0]["checklist"][0]["label"], "Decide at gate feature_review in ship_release");
    }

    #[test]
    fn stalled_detail_explains_each_wait_without_inventing_a_reason() {
        let (s,dir) = test_store();
        let mut row = s.create_session(NewSession { name:"Writer".into(),workspace:dir.path().to_string_lossy().into(),
            origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),..Default::default() }).unwrap();
        for (reason, phrase) in [("failed","code unknown"),("ended","ended its turn"),("interrupted","not restarted"),
            ("blocked","no reason given"),("assistant_disabled","turned off"),("approval_context","situation changed")] {
            row.waiting = Some(reason.into());
            assert!(s.stalled_detail(&row).unwrap().contains(phrase),"{reason}");
        }
        // #15: a launch that never ran (missing runtime CLI) records its
        // actionable reason in `activity`; the inbox card must show that
        // reason, not "exited with code unknown".
        row.waiting = Some("failed".into());
        row.activity = Some("OpenCode CLI not found for runtime \"OpenCode (local ACP)\". Install OpenCode (>= 0.15.0) or set its executable path in Settings → Runtimes.".into());
        assert_eq!(s.stalled_detail(&row).unwrap(), row.activity.clone().unwrap());
    }

    /// The #1 re-review case, end to end: the production finish path records
    /// the cause and then writes the generic exit code over `activity`, so the
    /// card used to read "Exited with code 1" while the timeline said
    /// connection refused. Both the card detail and the checklist the
    /// operator reads must show the safe cause and the way out.
    #[test]
    fn recovery2_issue1_unreachable_run_failure_shows_safe_cause_and_way_out_on_card_and_checklist() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let rt = s.create_runtime(&json!({"name": "Loopback OpenCode", "driver": "opencode-server",
            "config": {"url": "http://127.0.0.1:4097/api", "auth_kind": "none"}}), "operator").unwrap();
        let row = s.create_session(NewSession {
            name: "Writer".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: rt.id.clone(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        let run = s.start_run(&row.id, "start", "Do the work", "guarded", "", None).unwrap();
        s.add_event(Some(&row.id), Some(run), json!({"type": "RUN_ERROR",
            "message": "OpenCode server GET /api/info failed: io: Connection refused (os error 111)"})).unwrap();
        // `finish_run` (src/store/sessions.rs) ends the run with exit code 1
        // and writes this generic text over `activity` — the defect. The test
        // reproduces that exact end state with `end_run` + `set_activity`.
        s.end_run(run, Some(1), "failed").unwrap();
        s.set_activity(&row.id, "Exited with code 1").unwrap();
        s.set_state(&row.id, "needs_you", Some("failed")).unwrap();

        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap().iter()
            .find(|n| n["session_id"] == row.id).cloned()
            .expect("exactly one stalled card for the failed session");
        assert_eq!(card["kind"], "stalled");
        assert_eq!(card["reason"], "failed");
        let detail = card["detail"].as_str().unwrap();
        assert!(detail.contains("connection refused"), "safe cause: {detail}");
        assert!(detail.contains("OpenCode server"), "which runtime failed: {detail}");
        assert!(!detail.contains("Loopback OpenCode"), "constant text, never the configured name: {detail}");
        assert!(detail.contains("Settings → Runtimes"), "concrete next step: {detail}");
        assert!(detail.contains("resume this session"), "concrete next step: {detail}");
        assert!(!detail.contains("Exited with code"), "generic exit code must not win: {detail}");
        assert!(!detail.contains("os error 111") && !detail.contains("127.0.0.1"),
            "raw transport text stays in the timeline: {detail}");

        let label = desk["grouped_needs"].as_array().unwrap().iter()
            .flat_map(|g| g["checklist"].as_array().unwrap().iter())
            .find(|item| item["ref"] == row.id)
            .map(|item| item["label"].as_str().unwrap().to_owned())
            .expect("checklist entry for the stalled session");
        assert!(label.starts_with("Resolve the problem: "), "{label}");
        assert!(label.contains("connection refused"), "{label}");
        assert!(!label.contains("Exited with code"), "{label}");
    }

    /// The card is operator-facing: a cause that carries the address,
    /// credentials or a token must never be copied into detail or checklist.
    #[test]
    fn recovery2_issue1_unreachable_failure_keeps_connection_secrets_out_of_card_and_checklist() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let rt = s.create_runtime(&json!({"name": "Remote OpenCode", "driver": "opencode-server",
            "config": {"url": "https://v2.example.com/api/", "auth_kind": "basic"}}), "operator").unwrap();
        let row = s.create_session(NewSession {
            name: "Writer".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: rt.id.clone(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        let run = s.start_run(&row.id, "start", "Do the work", "guarded", "", None).unwrap();
        s.add_event(Some(&row.id), Some(run), json!({"type": "RUN_ERROR",
            "message": "OpenCode server GET https://operator:supersecret@10.1.2.3:4096/api/info?token=ghp_redactedvalue failed: io: Connection refused (os error 111)"})).unwrap();
        s.end_run(run, Some(1), "failed").unwrap();
        s.set_activity(&row.id, "Exited with code 1").unwrap();
        s.set_state(&row.id, "needs_you", Some("failed")).unwrap();

        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap().iter()
            .find(|n| n["session_id"] == row.id).cloned().expect("stalled card");
        let detail = card["detail"].as_str().unwrap().to_owned();
        let label = desk["grouped_needs"].as_array().unwrap().iter()
            .flat_map(|g| g["checklist"].as_array().unwrap().iter())
            .find(|item| item["ref"] == row.id)
            .map(|item| item["label"].as_str().unwrap().to_owned()).expect("checklist entry");
        for secret in ["supersecret", "ghp_redactedvalue", "10.1.2.3", "operator:", "token="] {
            assert!(!detail.contains(secret), "detail leaked {secret}: {detail}");
            assert!(!label.contains(secret), "checklist leaked {secret}: {label}");
        }
        assert!(detail.contains("connection refused"), "{detail}");
    }

    /// An unrecognised cause is not re-worded: the card falls back to the
    /// exit code it already showed, and the raw text stays in the timeline.
    #[test]
    fn recovery2_issue1_unclassified_failure_cause_falls_back_to_the_exit_code_text() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let rt = s.create_runtime(&json!({"name": "Loopback OpenCode", "driver": "opencode-server",
            "config": {"url": "http://127.0.0.1:4097/api", "auth_kind": "none"}}), "operator").unwrap();
        let row = s.create_session(NewSession {
            name: "Writer".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: rt.id.clone(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        let run = s.start_run(&row.id, "start", "Do the work", "guarded", "", None).unwrap();
        s.end_run(run, Some(1), "failed").unwrap();
        s.add_event(Some(&row.id), Some(run), json!({"type": "RUN_ERROR",
            "message": "the provider answered HTTP 418 with a body nobody recognises"})).unwrap();
        s.set_activity(&row.id, "Exited with code 1").unwrap();
        s.set_state(&row.id, "needs_you", Some("failed")).unwrap();
        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap().iter()
            .find(|n| n["session_id"] == row.id).cloned().expect("stalled card");
        assert_eq!(card["detail"], "Exited with code 1");
        assert!(!card["detail"].as_str().unwrap().contains("418"), "raw cause stays in the timeline");

        // Provider/agent text can contain a transport-looking phrase without
        // proving that the OpenCode server itself is unreachable.
        s.add_event(Some(&row.id), Some(run), json!({"type": "RUN_ERROR",
            "message": "provider payload: downstream database connection refused"})).unwrap();
        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap().iter()
            .find(|n| n["session_id"] == row.id).cloned().expect("stalled card");
        assert_eq!(card["detail"], "Exited with code 1",
            "provider text must not be reclassified as an unreachable OpenCode server");

        // No recorded activity at all: the exit code itself is the fallback.
        s.set_activity(&row.id, "").unwrap();
        assert_eq!(s.session(&row.id).unwrap().activity.as_deref(), Some(""));
        let detail = s.stalled_detail(&s.session(&row.id).unwrap()).unwrap();
        assert_eq!(detail, "The agent exited with code 1.");
    }

    /// Only the unreachable mapping changes. Timeouts and the other holds
    /// keep their own copy, and a timeout cause is never re-worded.
    #[test]
    fn recovery2_issue1_timeout_and_other_holds_are_not_remapped_as_unreachable() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let rt = s.create_runtime(&json!({"name": "Loopback OpenCode", "driver": "opencode-server",
            "config": {"url": "http://127.0.0.1:4097/api", "auth_kind": "none"}}), "operator").unwrap();
        let row = s.create_session(NewSession {
            name: "Writer".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: rt.id.clone(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        let run = s.start_run(&row.id, "start", "Do the work", "guarded", "", None).unwrap();
        s.add_event(Some(&row.id), Some(run), json!({"type": "RUN_ERROR",
            "message": "the run timed out waiting for the provider to answer"})).unwrap();
        s.set_activity(&row.id, "Stopped: the run exceeded its time limit").unwrap();
        s.set_state(&row.id, "needs_you", Some("failed")).unwrap();
        let failed = s.stalled_detail(&s.session(&row.id).unwrap()).unwrap();
        assert_eq!(failed, "Stopped: the run exceeded its time limit", "a timeout keeps its own text");

        for (hold, phrase) in [("ended", "ended its turn"), ("interrupted", "not restarted"),
            ("blocked", "no reason given"), ("approval_context", "situation changed")] {
            s.set_state(&row.id, "needs_you", Some(hold)).unwrap();
            let detail = s.stalled_detail(&s.session(&row.id).unwrap()).unwrap();
            assert!(detail.contains(phrase), "{hold}: {detail}");
            assert!(!detail.contains("connection refused"), "{hold}: {detail}");
        }
    }

    /// A delayed `RUN_ERROR` written for an older run must not be blamed on
    /// the run that is failing now: the cause joins on the exact latest run.
    #[test]
    fn recovery2_issue1_stale_error_from_an_older_run_is_not_blamed_on_the_current_failure() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let rt = s.create_runtime(&json!({"name": "Loopback OpenCode", "driver": "opencode-server",
            "config": {"url": "http://127.0.0.1:4097/api", "auth_kind": "none"}}), "operator").unwrap();
        let row = s.create_session(NewSession {
            name: "Writer".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: rt.id.clone(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        let first = s.start_run(&row.id, "start", "Earlier turn", "guarded", "", None).unwrap();
        s.add_event(Some(&row.id), Some(first), json!({"type": "RUN_ERROR",
            "message": "OpenCode server GET /api/info failed: io: Connection refused (os error 111)"})).unwrap();
        // The earlier turn completed. Its delayed error event must stay bound to it.
        s.end_run(first, Some(0), "ok").unwrap();
        s.set_state(&row.id, "idle", None).unwrap();
        let second = s.start_run(&row.id, "resume", "Later turn", "guarded", "", None).unwrap();
        assert!(second > first, "the second run is the latest run");
        s.end_run(second, Some(1), "failed").unwrap();
        // The current failure recorded no cause of its own.
        s.set_activity(&row.id, "Exited with code 1").unwrap();
        s.set_state(&row.id, "needs_you", Some("failed")).unwrap();

        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap().iter()
            .find(|n| n["session_id"] == row.id).cloned().expect("stalled card");
        let detail = card["detail"].as_str().unwrap();
        assert!(!detail.contains("connection refused"),
            "a stale cause must not be blamed on the current run: {detail}");
        assert!(detail.contains("code 1"), "exit-code fallback: {detail}");
    }

    /// The mapping is for `opencode-server` turns only: another driver's
    /// connection refusal keeps the exit-code card it already had.
    #[test]
    fn recovery2_issue1_connection_refused_on_an_unrelated_driver_is_not_remapped() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let rt = s.create_runtime(&json!({"name": "Copilot Work", "driver": "copilot"}), "operator").unwrap();
        let row = s.create_session(NewSession {
            name: "Writer".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: rt.id.clone(), permissions: "guarded".into(),
            ..Default::default()
        }).unwrap();
        let run = s.start_run(&row.id, "start", "Do the work", "guarded", "", None).unwrap();
        s.end_run(run, Some(1), "failed").unwrap();
        s.add_event(Some(&row.id), Some(run), json!({"type": "RUN_ERROR",
            "message": "copilot: connection refused while dialing the agent service"})).unwrap();
        s.set_activity(&row.id, "Exited with code 1").unwrap();
        s.set_state(&row.id, "needs_you", Some("failed")).unwrap();

        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap().iter()
            .find(|n| n["session_id"] == row.id).cloned().expect("stalled card");
        let detail = card["detail"].as_str().unwrap();
        assert_eq!(detail, "Exited with code 1", "an unrelated driver keeps its own card");
        assert!(!detail.contains("OpenCode server"), "{detail}");
    }

    #[test]
    fn desk_shows_exactly_one_actionable_card_for_an_approval_context_hold() {
        // N5: a run held on approval_context used to be invisible —
        // session needs_you, approvals empty, desk needs_you empty.
        // It must surface exactly one stalled card naming the hold
        // and the recovery (the card's Resume/Stop actions).
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let owner = s.create_session(NewSession {
            name: "Writer".into(),
            workspace: dir.path().to_string_lossy().into(),
            origin: "launched",
            tool: "copilot".into(),
            permissions: "guarded".into(),
            agent_id: Some("writer".into()),
            ..Default::default()
        }).unwrap();
        s.set_state(&owner.id, "needs_you", Some("approval_context")).unwrap();
        let desk = s.desk().unwrap();
        let cards: Vec<_> = desk["needs_you"].as_array().unwrap().iter()
            .filter(|n| n["session_id"] == owner.id).collect();
        assert_eq!(cards.len(), 1, "held run must surface exactly one card: {:?}", desk["needs_you"]);
        assert_eq!(cards[0]["kind"], "stalled");
        assert_eq!(cards[0]["reason"], "approval_context");
        assert!(cards[0]["detail"].as_str().unwrap_or("").contains("situation changed"));
    }

    #[test]
    fn desk_attention_card_returns_with_agent_name_and_generation() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let owner = s.create_session(NewSession {
            name: "Writer".into(),
            workspace: dir.path().to_string_lossy().into(),
            origin: "launched",
            tool: "copilot".into(),
            permissions: "guarded".into(),
            agent_id: Some("assistant".into()),
            ..Default::default()
        }).unwrap();
        s.set_attention(&owner.id, "Check this", None).unwrap();
        let desk = s.desk().unwrap();
        let card = desk["needs_you"].as_array().unwrap()
            .iter()
            .find(|n| n["kind"] == "attention")
            .cloned()
            .expect("agent-backed Attention card");
        assert_eq!(card["session_id"], owner.id);
        assert_eq!(card["message"], "Check this");
        assert!(card["agent"].as_str().is_some());
        assert!(card["attention_generation"].as_str().is_some_and(|value| !value.is_empty()));
    }

    fn mission(s: &Store, dir: &std::path::Path, title: &str, criteria: bool) -> i64 {
        s.create_tasks(vec![NewTask {
            workspace: dir.to_string_lossy().to_string(),
            title: title.into(),
            priority: "p2".into(),
            created_by: "operator".into(),
            criteria: criteria.then(|| json!([{"id":"done_when","text":"Verified"}])),
            ..Default::default()
        }]).unwrap()[0].id
    }

    fn inbox(s: &Store) -> Vec<Value> {
        s.desk().unwrap()["needs_you"].as_array().unwrap().clone()
    }

    #[test]
    fn inbox_ready_for_review_follows_the_acceptance_projection() {
        let (s, dir) = test_store();
        let plain = mission(&s, dir.path(), "Plain", false);
        let crit = mission(&s, dir.path(), "Criteria", true);
        s.complete_task(plain, None, "Done plain").unwrap();
        s.complete_task(crit, None, "Done criteria").unwrap();
        let reviews = |s: &Store| inbox(s).into_iter().filter(|n| n["kind"] == "review").collect::<Vec<_>>();
        assert_eq!(reviews(&s).len(), 2, "a finished, unreviewed result is ready for review");
        assert!(reviews(&s).iter().all(|n| n["reviewed"].is_null()));
        s.task_action(plain, "accept").unwrap();
        let open = reviews(&s);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["task_id"], crit);
        // Reviewed, but criteria without an achieved verdict is not accepted: the overview shows it
        // as ready for review, so the Inbox must too.
        s.db().execute("UPDATE tasks SET reviewed=1 WHERE id=?1", [crit]).unwrap();
        let open = reviews(&s);
        assert_eq!(open.len(), 1);
        assert_eq!(open[0]["reviewed"], true);
        assert_eq!(open[0]["review_state"], "needs_verdict");
        let not_achieved = json!([{"criterion_id":"done_when","result":"not_achieved"}]);
        s.record_mission_verdict(crit, "Ada", "operator", &not_achieved, "not_achieved", now_ms()).unwrap();
        assert_eq!(reviews(&s)[0]["review_state"], "not_achieved");
        let task = s.task_json(&s.task(crit).unwrap()).unwrap();
        assert_eq!(task["acceptance"]["accepted"], false);
        // An accepted item leaves the Inbox: the same rule, not a second one.
        s.db().execute("UPDATE tasks SET reviewed=0 WHERE id=?1", [crit]).unwrap();
        let a = s.save_artifact(s.task(crit).unwrap().workspace_id, Some(crit), None, "spec.json", "report",
            "application/json", br#"{"tests": 1}"#, "tester").unwrap();
        let achieved = json!([{"criterion_id":"done_when","result":"achieved",
            "evidence":[{"artifact_id":a.id,"version":a.version_no.to_string()}]}]);
        s.record_mission_verdict(crit, "Ada", "operator", &achieved, "achieved", now_ms()).unwrap();
        s.db().execute("UPDATE tasks SET reviewed=1 WHERE id=?1", [crit]).unwrap();
        assert!(reviews(&s).is_empty());
    }

    #[test]
    fn a_person_item_waiting_on_unfinished_work_is_not_in_the_inbox_until_ready() {
        let (s, dir) = test_store();
        let first = mission(&s, dir.path(), "First", false);
        let human = s.create_tasks(vec![NewTask {
            workspace: dir.path().to_string_lossy().to_string(), title: "Sign off".into(), priority: "p2".into(),
            created_by: "operator".into(), owner_kind: Some("person".into()),
            depends_on: vec![DepRef::Id(first)], ..Default::default()
        }]).unwrap()[0].id;
        let mine = |s: &Store| inbox(s).into_iter().filter(|n| n["kind"] == "human_task" && n["task_id"] == human).count();
        assert_eq!(mine(&s), 0, "planned behind unfinished work, so it is not yet theirs to act on");
        s.complete_task(first, None, "Finished").unwrap();
        assert_eq!(mine(&s), 1);
        // A cancelled dependency never finishes, so it must not hide the item for good.
        let second = mission(&s, dir.path(), "Second", false);
        let other = s.create_tasks(vec![NewTask {
            workspace: dir.path().to_string_lossy().to_string(), title: "Check".into(), priority: "p2".into(),
            created_by: "operator".into(), owner_kind: Some("person".into()),
            depends_on: vec![DepRef::Id(second)], ..Default::default()
        }]).unwrap()[0].id;
        let seen = |s: &Store| inbox(s).iter().any(|n| n["kind"] == "human_task" && n["task_id"] == other);
        assert!(!seen(&s));
        s.task_action(second, "cancel").unwrap();
        assert!(seen(&s));
    }

    #[test]
    fn every_inbox_card_names_its_project() {
        let (s, dir) = test_store();
        let id = mission(&s, dir.path(), "Mine", false);
        s.complete_task(id, None, "Done").unwrap();
        let ws = s.task(id).unwrap().workspace_id;
        let cards = inbox(&s);
        assert!(!cards.is_empty());
        for card in &cards {
            assert_eq!(card["project_id"], ws, "{card}");
        }
        let groups = s.desk().unwrap()["grouped_needs"].as_array().unwrap().clone();
        assert_eq!(groups[0]["items"][0]["project_id"], ws);
    }

    #[test]
    fn questions_from_parallel_agents_on_one_item_share_one_group_with_their_own_actions() {
        let (s, dir) = test_store();
        let root = mission(&s, dir.path(), "Launch plan", false);
        let part = s.create_tasks(vec![NewTask {
            workspace: dir.path().to_string_lossy().to_string(), title: "Part".into(), priority: "p2".into(),
            created_by: "operator".into(), parent_id: Some(root), ..Default::default()
        }]).unwrap()[0].id;
        let session = |name: &str| s.create_session(NewSession {
            name: name.into(), workspace: dir.path().to_string_lossy().into(), origin: "launched",
            tool: "copilot".into(), permissions: "guarded".into(), ..Default::default()
        }).unwrap();
        let (a, b) = (session("Ada"), session("Grace"));
        s.claim_task(root, &a.id).unwrap();
        s.claim_task(part, &b.id).unwrap();
        s.publish_questions(&a.id, &json!({"title":"Format","questions":[{"id":"q","headline":"Which format?"}]})).unwrap();
        s.publish_questions(&b.id, &json!({"title":"Tone","questions":[{"id":"q","headline":"Which tone?"}]})).unwrap();
        let desk = s.desk().unwrap();
        let groups: Vec<_> = desk["grouped_needs"].as_array().unwrap().iter()
            .filter(|g| g["task_id"] == root).collect();
        assert_eq!(groups.len(), 1, "one card for the item");
        let refs: Vec<_> = groups[0]["checklist"].as_array().unwrap().iter().map(|c| c["ref"].clone()).collect();
        assert_eq!(refs.len(), 2, "{refs:?}");
        assert_ne!(refs[0], refs[1], "each question set is its own step");
        let ids: Vec<_> = groups[0]["items"].as_array().unwrap().iter().map(|i| i["set_id"].clone()).collect();
        assert_eq!(ids.len(), 2, "each question set keeps its own card and its own answer action");
        assert_ne!(ids[0], ids[1]);
    }
}
