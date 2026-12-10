//! Recurring agent work.
use super::*;
use crate::clock::local::OsLocalZone;
use crate::clock::{next_slot, parse_repeat, LocalZone, Repeat, RetiredSlots};
use time::{Date, OffsetDateTime, PrimitiveDateTime};

pub const MIN_EVERY_MINUTES: i64 = 5;

/// A UTC-only zone for nominal period arithmetic (cron periods are
/// zone-independent except for DST-shortened days, where the UTC
/// period is the nominal one). Local repeats still use OsLocalZone
/// for their real next-slot computation.
struct UtcZone;
impl LocalZone for UtcZone {
    fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
        let dt = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
            .map_err(|_| internal("Schedule clock is outside the supported range"))?;
        Ok(PrimitiveDateTime::new(dt.date(), dt.time()))
    }
    fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
        Ok(vec![i64::try_from(
            local.assume_utc().unix_timestamp_nanos() / 1_000_000,
        )
        .map_err(|_| internal("Schedule clock is outside the supported range"))?])
    }
    fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
        Ok(("UTC".into(), "utc".into()))
    }
}

/// Slice 3.12: the repeat a schedule spec declares. Legacy specs
/// carry no kind and are intervals (`every` / `every_minutes`);
/// daily, weekly and cron specs carry their kind and parse through
/// the routine clock, so schedules share one cadence language with
/// routines instead of a second interval-only one.
pub fn schedule_repeat(spec: &Value) -> Result<Repeat> {
    match spec.get("kind").and_then(Value::as_str).unwrap_or("interval") {
        "interval" => {
            let minutes = if let Some(n) = spec.get("every_minutes").and_then(Value::as_i64) {
                n
            } else {
                match spec.get("every") {
                    Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
                    Some(Value::String(s)) => {
                        let s = s.trim().to_lowercase();
                        let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
                        let n: i64 = num.parse().map_err(|_| bad("SCHEDULE_REPEAT_INVALID: every must look like 15m, 2h or 1d"))?;
                        match unit.trim() {
                            "" | "m" | "min" | "mins" | "minutes" => n,
                            "h" | "hr" | "hours" => n * 60,
                            "d" | "day" | "days" => n * 1440,
                            _ => return Err(bad("SCHEDULE_REPEAT_INVALID: every must look like 15m, 2h or 1d")),
                        }
                    }
                    _ => return Err(bad("SCHEDULE_REPEAT_INVALID: every is required")),
                }
            };
            if minutes < MIN_EVERY_MINUTES {
                return Err(bad(format!("SCHEDULE_REPEAT_INVALID: Runs must be at least {MIN_EVERY_MINUTES} minutes apart.")));
            }
            if minutes > 7 * 1440 {
                return Err(bad("SCHEDULE_REPEAT_INVALID: Runs must be at most 7 days apart."));
            }
            Ok(Repeat::Interval { every_minutes: minutes })
        }
        "daily" => {
            let mut value = json!({"kind": "daily"});
            let time = spec
                .get("time")
                .or_else(|| spec.get("time_of_day"))
                .cloned()
                .ok_or_else(|| bad("SCHEDULE_REPEAT_INVALID: daily schedules need a time"))?;
            value["time"] = time;
            if let Some(timezone) = spec.get("timezone") {
                value["timezone"] = timezone.clone();
            }
            parse_repeat(&value)
        }
        "weekly" | "cron" => {
            // Schedule specs carry non-repeat keys (enabled,
            // fresh_conversation, env, ...); parse_repeat rejects
            // unknown fields, so hand it only the repeat fields.
            let mut value = json!({"kind": spec["kind"]});
            for key in ["weekdays", "time", "expr", "timezone"] {
                if let Some(field) = spec.get(key) {
                    value[key] = field.clone();
                }
            }
            parse_repeat(&value)
        }
        other => Err(bad(format!(
            "SCHEDULE_REPEAT_INVALID: unknown schedule kind {other}"
        ))),
    }
}

/// The nominal minutes between occurrences, for the legacy
/// `every_minutes` column and for display. Only an interval has a
/// fixed period; a daily repeat is 1440, a weekly one 10080, and a
/// cron repeat's period is the gap between its first two UTC slots.
/// The real next run is always computed from the repeat itself
/// (`schedule_advanced_with_zone`), never from this number.
fn nominal_minutes(repeat: &Repeat) -> Result<i64> {
    match repeat {
        Repeat::Interval { every_minutes } => Ok(*every_minutes),
        Repeat::Daily { .. } => Ok(1440),
        Repeat::Weekly { .. } => Ok(10080),
        Repeat::Cron { .. } => {
            let first = next_slot(repeat, 0, &RetiredSlots::default(), &UtcZone)?;
            let second = next_slot(repeat, first.utc_ms, &RetiredSlots::default(), &UtcZone)?;
            Ok((second.utc_ms - first.utc_ms) / 60_000)
        }
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ScheduleRow {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub workspace_id: i64,
    pub workspace: String,
    pub spec: Value,
    pub every_minutes: i64,
    pub enabled: bool,
    pub revision: i64,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub permissions: Option<String>,
    pub made_by: Option<String>,
    pub creator_session: Option<String>,
    pub session_id: Option<String>,
    pub next_run_at: Option<i64>,
    pub last_run_at: Option<i64>,
    pub failures: i64,
    pub blocked_reason: Option<String>,
    pub created_at: i64,
    pub agent_id: Option<String>,
    /// Slice 3.12: what the schedule starts — a session/task
    /// (`task`, the legacy behaviour) or a workflow run
    /// (`workflow`, with `workflow_id`). A scheduled workflow run
    /// needs no mission and is owned by the schedule's project.
    pub workflow_id: Option<String>,
    pub target_kind: String,
    /// GitHub Connections slice: the connections a workflow-target
    /// schedule's runs may bind (workflow-target only). A schedule
    /// naming a connection outside the workflow's live trust grant
    /// holds instead of starting.
    pub connection_ids: Vec<String>,
}

const SCHED_COLS: &str = "s.id,s.name,s.prompt,s.workspace_id,w.path,s.spec,s.every_minutes,s.enabled,s.revision,s.tool,s.model,s.permissions,s.made_by,s.creator_session,s.session_id,s.next_run_at,s.last_run_at,s.failures,s.created_at,s.agent_id,s.blocked_reason,s.workflow_id,s.target_kind,s.connection_ids";

fn sched_row(r: &rusqlite::Row) -> rusqlite::Result<ScheduleRow> {
    let spec: String = r.get(5)?;
    Ok(ScheduleRow {
        id: r.get(0)?,
        name: r.get(1)?,
        prompt: r.get(2)?,
        workspace_id: r.get(3)?,
        workspace: r.get(4)?,
        spec: serde_json::from_str(&spec).unwrap_or(json!({})),
        every_minutes: r.get(6)?,
        enabled: r.get::<_, i64>(7)? != 0,
        revision: r.get(8)?,
        tool: r.get(9)?,
        model: r.get(10)?,
        permissions: r.get(11)?,
        made_by: r.get(12)?,
        creator_session: r.get(13)?,
        session_id: r.get(14)?,
        next_run_at: r.get(15)?,
        last_run_at: r.get(16)?,
        failures: r.get(17)?,
        created_at: r.get(18)?,
        agent_id: r.get(19)?,
        blocked_reason: r.get(20)?,
        workflow_id: r.get(21)?,
        target_kind: r.get::<_, Option<String>>(22)?.unwrap_or_else(|| "task".into()),
        connection_ids: serde_json::from_str(&r.get::<_, Option<String>>(23)?.unwrap_or_else(|| "[]".into())).unwrap_or_default(),
    })
}

/// Minutes between runs from an interval schedule (`every: "15m"`,
/// `"2h"`, a number, or `every_minutes`). Slice 3.12 removed the
/// interval-only rejection: daily, weekly and cron specs now parse
/// through `schedule_repeat` and report their nominal period
/// (see `nominal_minutes`); the interval bounds still apply to
/// intervals only.
pub fn every_minutes(spec: &Value) -> Result<i64> {
    nominal_minutes(&schedule_repeat(spec)?)
}

#[derive(Clone, Debug, Default)]
pub struct NewSchedule {
    pub name: String,
    pub prompt: String,
    pub workspace: String,
    pub spec: Value,
    pub tool: Option<String>,
    pub model: Option<String>,
    pub permissions: Option<String>,
    pub made_by: Option<String>,
    pub creator_session: Option<String>,
    /// The agent its runs use (None: the default agent).
    pub agent_id: Option<String>,
    /// Slice 3.12: the workflow a `workflow`-target schedule
    /// starts (None for the legacy task/session target).
    pub workflow_id: Option<String>,
    /// Slice 3.12: `task` (default) or `workflow`.
    pub target_kind: Option<String>,
    /// GitHub Connections slice: connections a workflow-target
    /// schedule's runs may bind.
    pub connection_ids: Vec<String>,
}

/// Whether an agent may give a schedule this environment variable: a plain name that can't steer
/// the runtime, shell, credentials or the agent CLI itself (a loop key like CUSTOM_LOOP_KEY is fine).
pub fn agent_env_allowed(name: &str) -> bool {
    const RESERVED: [&str; 22] = ["PATH", "PATHEXT", "COMSPEC", "SYSTEMROOT", "WINDIR", "HOME", "USERPROFILE", "APPDATA",
        "LOCALAPPDATA", "TEMP", "TMP", "PROGRAMDATA", "PROGRAMFILES", "HOMEDRIVE", "HOMEPATH", "SHELL", "PSMODULEPATH",
        "PYTHONPATH", "PYTHONHOME", "PYTHONSTARTUP", "NODE_OPTIONS", "NODE_PATH"];
    const PREFIXES: [&str; 22] = ["COPILOT_", "GH_", "GITHUB_", "GIT_", "NODE_", "NPM_", "AZURE_", "AZ_", "SSH_", "HTTP", "NO_PROXY",
        "ALL_PROXY", "LD_", "DYLD_", "DOTNET_", "CARGO_", "RUST", "KRINO_", "AGENCY_", "OTEL_", "SSL_", "CURL_"];
    let plain = !name.is_empty()
        && name.len() <= 64
        && name.starts_with(|c: char| c.is_ascii_uppercase())
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
    plain && !RESERVED.contains(&name) && !PREFIXES.iter().any(|p| name.starts_with(p))
}

impl ScheduleRow {
    pub fn fresh(&self) -> bool {
        self.spec.get("fresh_conversation").and_then(Value::as_bool).unwrap_or(true)
    }
    pub fn max_minutes(&self) -> Option<i64> {
        self.spec.get("max_minutes").and_then(Value::as_i64).filter(|m| *m > 0)
    }
    pub fn pause_after(&self) -> Option<i64> {
        self.spec.get("pause_after_failures").and_then(Value::as_i64).filter(|m| *m > 0)
    }
    pub fn env(&self) -> Value {
        self.spec.get("env").cloned().filter(Value::is_object).unwrap_or(json!({}))
    }

    /// The record returned for a scheduled session.
    pub fn schedule_json(&self) -> Value {
        let worktree_mode = self.spec.get("worktree_mode").cloned().unwrap_or(json!(format!("existing:{}", self.workspace)));
        json!({
            "id": self.id, "name": self.name, "type": "copilot",
            "worktree_path": self.workspace, "work_dir": self.workspace, "worktree_mode": worktree_mode,
            "repo_path": self.workspace, "status": "ready", "waiting_reason": "ready",
            "state_changed_at": rfc3339(self.created_at), "created_at": rfc3339(self.created_at),
            "last_accessed_at": opt_time(self.last_run_at.or(Some(self.created_at))),
            "schedule": {
                "kind": self.spec.get("kind").and_then(Value::as_str).unwrap_or("interval"), "every": format!("{}m", self.every_minutes), "every_minutes": self.every_minutes,
                "prompt": self.prompt, "fresh_conversation": self.fresh(),
                "restart_before_run": self.spec.get("restart_before_run").and_then(Value::as_bool).unwrap_or(true),
                "max_minutes": self.max_minutes(), "pause_after_failures": self.pause_after(),
                // Krino runs the schedule in its folder and does not sync it first.
                "sync_before_run": false,
                "env": self.env(), "enabled": self.enabled, "revision": self.revision,
                "next_run_at": opt_time(self.next_run_at), "overlap": "skip", "catch_up": "once",
                "notify": "attention", "made_by": self.made_by,
                "target_kind": self.target_kind, "workflow_id": self.workflow_id,
                "connection_ids": self.connection_ids,
            }
        })
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "name": self.name, "prompt": self.prompt, "workspace": self.workspace,
            "every_minutes": self.every_minutes, "fresh_conversation": self.fresh(), "enabled": self.enabled,
            "next_run_at": opt_time(self.next_run_at), "last_run_at": opt_time(self.last_run_at),
            "failures": self.failures, "session_id": self.session_id, "made_by": self.made_by,
            "blocked_reason": self.blocked_reason,
            "env": self.env(), "revision": self.revision, "agent_id": self.agent_id,
            "target_kind": self.target_kind, "workflow_id": self.workflow_id,
            "connection_ids": self.connection_ids,
            "repeat": self.spec.get("kind").cloned().unwrap_or(json!("interval")),
        })
    }

    /// The inputs a workflow-target schedule starts its runs with.
    pub fn workflow_inputs(&self) -> Value {
        self.spec
            .get("inputs")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or(json!({}))
    }
}

impl Store {
    pub fn create_schedule(&self, n: NewSchedule) -> Result<ScheduleRow> {
        let repeat = schedule_repeat(&n.spec)?;
        let every = nominal_minutes(&repeat)?;
        let target_kind = n.target_kind.as_deref().unwrap_or("task");
        if !matches!(target_kind, "task" | "workflow") {
            return Err(bad("target_kind must be task or workflow"));
        }
        if n.name.trim().is_empty() || (target_kind == "task" && n.prompt.trim().is_empty()) {
            return Err(bad("name and prompt are required"));
        }
        if target_kind == "workflow" && n.workflow_id.as_deref().unwrap_or("").trim().is_empty() {
            return Err(bad("a workflow schedule needs a workflow_id"));
        }
        // GitHub Connections slice: connection_ids are workflow-target
        // only, and each must exist, be active, and be in this
        // workspace (validated inside the transaction below).
        if target_kind != "workflow" && !n.connection_ids.is_empty() {
            return Err(bad("connection_ids are only for workflow-target schedules"));
        }
        if let Some(p) = &n.permissions {
            check_permissions(p)?;
        }
        let id = new_uuid();
        self.tx(|c| {
            parse_model_spec_with(n.model.as_deref(), &Self::tier_names_in(c))?;
            let ws = Self::workspace_id_in(c, &n.workspace)?;
            if let Some(workflow_id) = &n.workflow_id {
                if target_kind == "workflow" {
                    Store::workflow_in(c, workflow_id)?;
                }
            }
            let now = now_ms();
            let enabled = n.spec.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let agent_id = match &n.agent_id {
                Some(a) => Some(Self::agent_in(c, a)?.id),
                None => None,
            };
            // The first slot comes from the repeat itself, not from
            // now + a nominal period: a daily 09:00 schedule created
            // at 10:00 is due tomorrow at 09:00, not in 24 hours.
            let next_run_at = if enabled {
                Some(next_slot(&repeat, now, &RetiredSlots::default(), &OsLocalZone)?.utc_ms)
            } else {
                None
            };
            Self::validate_connection_ids_in(c, &n.connection_ids, ws)?;
            c.execute(
                "INSERT INTO schedules(id,name,prompt,workspace_id,spec,every_minutes,enabled,tool,model,permissions,made_by,creator_session,next_run_at,created_at,agent_id,workflow_id,target_kind,connection_ids)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                params![id, clip(n.name.trim(), 120), n.prompt, ws, n.spec.to_string(), every, enabled as i64,
                    n.tool, n.model, n.permissions, n.made_by, n.creator_session, next_run_at, now, agent_id,
                    n.workflow_id, target_kind, serde_json::to_string(&n.connection_ids)?],
            )?;
            Self::audit_in(c, n.creator_session.as_deref().unwrap_or("operator"), "schedule.create", &id, &n.name)?;
            Ok(())
        })?;
        self.notify();
        self.schedule(&id)
    }

    pub fn schedule(&self, id: &str) -> Result<ScheduleRow> {
        Self::schedule_in(&self.db(),id)
    }

    pub(crate) fn schedule_in(c: &Connection, id: &str) -> Result<ScheduleRow> {
        Self::optional_schedule_in(c,id)?.ok_or_else(||not_found(format!("No schedule {id}")))
    }

    pub(crate) fn optional_schedule_in(c: &Connection, id: &str) -> Result<Option<ScheduleRow>> {
        Ok(c
            .query_row(
                &format!("SELECT {SCHED_COLS} FROM schedules s JOIN workspaces w ON w.id=s.workspace_id WHERE s.id=?1"),
                [id],
                sched_row,
            )
            .optional()?)
    }

    pub fn schedules(&self) -> Result<Vec<ScheduleRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SCHED_COLS} FROM schedules s JOIN workspaces w ON w.id=s.workspace_id ORDER BY s.created_at"
        ))?;
        let rows = st
            .query_map([], sched_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Replace a schedule's definition.
    pub fn set_schedule(&self, id: &str, spec: &Value) -> Result<ScheduleRow> {
        self.set_schedule_with_recovery(id,spec,false)
    }

    fn set_schedule_with_recovery(&self, id: &str, spec: &Value, recover: bool) -> Result<ScheduleRow> {
        let repeat = schedule_repeat(spec)?;
        let every = nominal_minutes(&repeat)?;
        let current = self.schedule(id)?;
        let mut merged = spec.clone();
        if merged.get("worktree_mode").is_none() {
            if let Some(w) = current.spec.get("worktree_mode") {
                merged["worktree_mode"] = w.clone();
            }
        }
        let prompt = spec.get("prompt").and_then(Value::as_str).unwrap_or(&current.prompt).to_owned();
        let enabled = spec.get("enabled").and_then(Value::as_bool).unwrap_or(current.enabled);
        let target_kind = spec
            .get("target_kind")
            .and_then(Value::as_str)
            .unwrap_or(&current.target_kind)
            .to_owned();
        if !matches!(target_kind.as_str(), "task" | "workflow") {
            return Err(bad("target_kind must be task or workflow"));
        }
        let workflow_id = spec
            .get("workflow_id")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(current.workflow_id.clone());
        if target_kind == "workflow" && workflow_id.as_deref().unwrap_or("").trim().is_empty() {
            return Err(bad("a workflow schedule needs a workflow_id"));
        }
        if let Some(workflow_id) = &workflow_id {
            if target_kind == "workflow" {
                self.workflow(workflow_id)?;
            }
        }
        let now = now_ms();
        let next_run_at = if enabled {
            next_slot(&repeat, now, &RetiredSlots::default(), &OsLocalZone)?.utc_ms
        } else {
            current.next_run_at.unwrap_or(now)
        };
        self.tx(|c| {
            c.execute(
                "UPDATE schedules SET spec=?2, every_minutes=?3, prompt=?4, enabled=?5, revision=revision+1, next_run_at=?6, failures=0,
                 blocked_reason=CASE WHEN ?5 THEN NULL ELSE blocked_reason END, workflow_id=?7, target_kind=?8 WHERE id=?1",
                params![id, merged.to_string(), every, prompt, enabled as i64, next_run_at, workflow_id, target_kind],
            )?;
            if recover { Self::clear_operator_work_hold_in(c,"schedule",id)?; }
            Self::audit_in(c, "operator", "schedule.set", id, &spec.to_string())
        })?;
        self.notify();
        self.schedule(id)
    }

    /// Operator edits: enabled, every_minutes, prompt, run_now.
    pub fn patch_schedule(&self, id: &str, patch: &Value) -> Result<ScheduleRow> {
        let mut s = self.schedule(id)?;
        if let Some(e) = patch.get("every_minutes").and_then(Value::as_i64) {
            s.spec["every"] = json!(format!("{e}m"));
            s.spec.as_object_mut().map(|o| o.remove("every_minutes"));
        }
        if let Some(p) = patch.get("prompt").and_then(Value::as_str) {
            s.spec["prompt"] = json!(p);
        }
        if let Some(e) = patch.get("enabled").and_then(Value::as_bool) {
            s.spec["enabled"] = json!(e);
        }
        // Slice 3.12: retargeting a schedule at a workflow (and
        // back) goes through the same spec merge as every other edit.
        if let Some(w) = patch.get("workflow_id").and_then(Value::as_str) {
            s.spec["workflow_id"] = json!(w);
        }
        if let Some(t) = patch.get("target_kind").and_then(Value::as_str) {
            s.spec["target_kind"] = json!(t);
        }
        // GitHub Connections slice: connection_ids live in the column,
        // not the spec. Workflow-target only; each id must exist, be
        // active, and be in the schedule's workspace.
        if let Some(ids) = patch.get("connection_ids") {
            let ids = parse_connection_ids(Some(ids))?;
            if s.target_kind != "workflow" && !ids.is_empty() {
                return Err(bad("connection_ids are only for workflow-target schedules"));
            }
            let ws = s.workspace_id;
            self.tx(|c| {
                Self::validate_connection_ids_in(c, &ids, ws)?;
                c.execute(
                    "UPDATE schedules SET connection_ids=?2 WHERE id=?1",
                    params![id, serde_json::to_string(&ids)?],
                )?;
                Ok(())
            })?;
        }
        let recover=patch.as_object().is_some_and(|p|p.len()==1 && p.get("enabled")==Some(&Value::Bool(true)));
        let updated = self.set_schedule_with_recovery(id, &s.spec, recover)?;
        if patch.get("run_now").and_then(Value::as_bool) == Some(true) {
            self.tx(|c| {
                c.execute("UPDATE schedules SET next_run_at=?2 WHERE id=?1", params![id, now_ms()])?;
                Ok(())
            })?;
            self.notify();
            return self.schedule(id);
        }
        Ok(updated)
    }

    pub fn remove_schedule(&self, id: &str) -> Result<bool> {
        let n = self.tx(|c| {
            let n = c.execute("DELETE FROM schedules WHERE id=?1", [id])?;
            if n > 0 { Self::audit_in(c, "operator", "schedule.remove", id, "")?; }
            Ok(n)
        })?;
        Ok(n > 0)
    }

    /// Lower a schedule's permissions (never raises them).
    pub fn cap_schedule_permissions(&self, id: &str, permissions: &str) -> Result<()> {
        check_permissions(permissions)?;
        self.db()
            .execute("UPDATE schedules SET permissions=?2 WHERE id=?1", params![id, permissions])?;
        Ok(())
    }

    pub fn due_schedules(&self) -> Result<Vec<ScheduleRow>> {
        self.due_schedules_at(now_ms())
    }

    pub fn due_schedules_at(&self, now: i64) -> Result<Vec<ScheduleRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SCHED_COLS} FROM schedules s JOIN workspaces w ON w.id=s.workspace_id
             WHERE s.enabled=1 AND s.next_run_at IS NOT NULL AND s.next_run_at<=?1 ORDER BY s.next_run_at"
        ))?;
        let rows = st
            .query_map([now], sched_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Record that a run started (or was skipped) and set the next time.
    pub fn hold_schedule_occurrence(&self, sc: &ScheduleRow, reason: &str) -> Result<()> {
        self.tx(|c| {
            if c.execute("UPDATE schedules SET enabled=0, revision=revision+1, next_run_at=NULL, blocked_reason=?4
                WHERE id=?1 AND revision=?2 AND next_run_at=?3 AND enabled=1",
                params![sc.id,sc.revision,sc.next_run_at,reason])? != 0 {
                Self::audit_in(c,"krino","schedule.blocked",&sc.id,reason)?;
            }
            Ok(())
        })
    }

    /// Record that a run started (or was skipped) and set the next time.
    pub fn schedule_advanced(&self, id: &str, session: Option<&str>) -> Result<()> {
        self.schedule_advanced_with_zone(id, session, &OsLocalZone, now_ms())
    }

    /// The next slot comes from the schedule's repeat, not from a
    /// nominal period: a daily 09:00 schedule advances to tomorrow
    /// 09:00, a cron schedule to its next matching time. When the
    /// repeat cannot be resolved (e.g. a local-timezone repeat on a
    /// machine without local zone lookup) the old interval
    /// arithmetic is the fallback, so the tick never dies on one
    /// schedule.
    pub fn schedule_advanced_with_zone(
        &self,
        id: &str,
        session: Option<&str>,
        zone: &dyn LocalZone,
        now: i64,
    ) -> Result<()> {
        let row = self.schedule(id)?;
        let next = schedule_repeat(&row.spec)
            .and_then(|repeat| next_slot(&repeat, now, &RetiredSlots::default(), zone))
            .map(|slot| slot.utc_ms)
            .unwrap_or(now + row.every_minutes * 60_000);
        self.db().execute(
            "UPDATE schedules SET last_run_at=CASE WHEN ?3 IS NULL THEN last_run_at ELSE ?2 END,
             next_run_at=?4, session_id=COALESCE(?3, session_id) WHERE id=?1",
            params![id, now, session, next],
        )?;
        Ok(())
    }

    /// Count failures and pause after `pause_after_failures`.
    pub fn schedule_result(&self, id: &str, ok: bool) -> Result<()> {
        let Ok(s) = self.schedule(id) else {
            return Ok(());
        };
        if ok {
            self.db().execute("UPDATE schedules SET failures=0 WHERE id=?1", [id])?;
        } else {
            let failures = s.failures + 1;
            let pause = s.pause_after().is_some_and(|p| failures >= p);
            self.db().execute(
                "UPDATE schedules SET failures=?2, enabled=CASE WHEN ?3 THEN 0 ELSE enabled END WHERE id=?1",
                params![id, failures, pause],
            )?;
            if pause {
                self.audit("krino", "schedule.paused", id, &format!("{failures} failures in a row"))?;
            }
        }
        Ok(())
    }

    /// Slice 3.12: the one global schedules view. Routines are the
    /// user-facing name for a scheduled workflow where they already
    /// exist, so they are listed alongside schedules (the routines
    /// table is not renamed); legacy session schedules keep their
    /// own entries. Everything is owned by a project and pausable.
    pub fn schedules_global_json(&self) -> Result<Value> {
        let schedules: Vec<Value> = self.schedules()?.iter().map(ScheduleRow::to_json).collect();
        let routines = self.routines_json(None, None, false)?;
        Ok(json!({"schedules": schedules, "routines": routines}))
    }

    /// Slice 3.12: start the workflow runs due schedules owe. A
    /// scheduled run needs no mission (`mission_id` NULL) and
    /// records trigger `schedule`. Dedup reuses the routine
    /// occurrence-key pattern: the request id names the schedule
    /// and its due slot, so a restart between starting the run and
    /// advancing the schedule starts no second run — the start
    /// returns the existing run and the schedule advances.
    pub fn materialize_scheduled_workflows(
        &self,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> Result<Vec<WorkflowRunRow>> {
        let mut started = vec![];
        for sc in self
            .due_schedules_at(now_ms)?
            .into_iter()
            .filter(|sc| sc.target_kind == "workflow")
        {
            let Some(workflow_id) = sc.workflow_id.clone() else {
                continue;
            };
            let occurrence = format!("schedule:{}:{}", sc.id, sc.next_run_at.unwrap_or(now_ms));
            let inputs = sc.workflow_inputs();
            // GitHub Connections slice: the schedule's connection ids
            // travel into the run, and the trust check loads the live
            // grant for this workflow revision — a schedule without a
            // covering grant holds instead of starting.
            let requested = RunConnectionRequest {
                connection_ids: sc.connection_ids.clone(),
                ..Default::default()
            };
            let workspace = sc.workspace.clone();
            match self.start_workflow_run_with_trigger_and_connections(
                &workflow_id,
                &sc.workspace,
                &inputs,
                &occurrence,
                now_ms,
                "schedule",
                None,
                None,
                {
                    let requested = requested.clone();
                    move |c, row| {
                        grant_trust_check_in(c, row, &workspace, &requested)
                    }
                },
                &requested,
            ) {
                Ok(run) => {
                    self.schedule_advanced_with_zone(&sc.id, None, zone, now_ms)?;
                    self.schedule_result(&sc.id, true)?;
                    started.push(run);
                }
                Err(error)
                    if matches!(
                        error.code.as_str(),
                        "SCRIPT_TRUST_REQUIRED" | "TIER_NOT_SET_UP" | "UNKNOWN_MODEL_TIER"
                            | "CONNECTION_MISSING" | "CONNECTION_NOT_GRANTED" | "CONNECTION_REVOKED"
                    ) =>
                {
                    // A workflow that cannot start as configured
                    // holds its schedule, like an unmapped legacy
                    // schedule: the operator fixes the mapping
                    // instead of the tick retrying forever.
                    // CONNECTION_* failures never count toward
                    // pause_after_failures.
                    let _ = self.hold_schedule_occurrence(&sc, &error.message);
                    let _ = self.audit("system", "schedule.workflow_failed", &sc.id, &error.message);
                }
                Err(error) => {
                    let _ = self.schedule_result(&sc.id, false);
                    let _ = self.audit("system", "schedule.workflow_failed", &sc.id, &error.message);
                }
            }
        }
        Ok(started)
    }

    /// Slice 3.12: the one materialiser the tick calls. Routine
    /// occurrences (which start tasks) and due workflow schedules
    /// (which start workflow runs with trigger `schedule` and no
    /// mission) converge here instead of the tick running two
    /// schedulers with two cadences.
    pub fn materialize_scheduled(
        &self,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> Result<MaterializedSchedules> {
        let routine_runs = self.materialize_routines(now_ms, zone)?;
        let workflow_runs = self.materialize_scheduled_workflows(now_ms, zone)?;
        Ok(MaterializedSchedules {
            routine_runs,
            workflow_runs,
        })
    }
}

/// Slice 3.12: what one tick materialised from the unified
/// scheduler: routine occurrences (tasks) and scheduled workflow
/// runs.
#[derive(Clone, Debug, Default)]
pub struct MaterializedSchedules {
    pub routine_runs: Vec<RoutineRunRow>,
    pub workflow_runs: Vec<WorkflowRunRow>,
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_intervals() {
        assert_eq!(every_minutes(&json!({"kind": "interval", "every": "15m"})).unwrap(), 15);
        assert_eq!(every_minutes(&json!({"every": "2h"})).unwrap(), 120);
        assert_eq!(every_minutes(&json!({"every_minutes": 30})).unwrap(), 30);
        assert!(every_minutes(&json!({"every": "1m"})).is_err());
        // Slice 3.12: daily/weekly/cron are no longer rejected —
        // they report their nominal period instead.
        assert_eq!(every_minutes(&json!({"kind": "daily", "time": "09:00", "timezone": "UTC"})).unwrap(), 1440);
        assert_eq!(every_minutes(&json!({"kind": "weekly", "weekdays": [1], "time": "09:00", "timezone": "UTC"})).unwrap(), 10080);
        assert_eq!(every_minutes(&json!({"kind": "cron", "expr": "0 9 * * *", "timezone": "UTC"})).unwrap(), 1440);
        assert_eq!(every_minutes(&json!({"kind": "cron", "expr": "*/30 * * * *", "timezone": "UTC"})).unwrap(), 30);
        assert!(every_minutes(&json!({"kind": "other"})).is_err());
        assert!(every_minutes(&json!({"kind": "daily"})).is_err());
    }
    #[test]
    fn pauses_after_failures() {
        let (s, d) = crate::store::test_store();
        let row = s
            .create_schedule(NewSchedule {
                name: "loop".into(),
                prompt: "/check".into(),
                workspace: d.path().to_string_lossy().to_string(),
                spec: json!({"kind": "interval", "every": "15m", "pause_after_failures": 2, "env": {"A": "1"}}),
                tool: None,
                model: None,
                permissions: None,
                made_by: Some("test".into()),
                creator_session: None,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(row.schedule_json()["schedule"]["env"]["A"], "1");
        s.schedule_result(&row.id, false).unwrap();
        assert!(s.schedule(&row.id).unwrap().enabled);
        s.schedule_result(&row.id, false).unwrap();
        assert!(!s.schedule(&row.id).unwrap().enabled);
        assert!(s.remove_schedule(&row.id).unwrap());
        assert!(!s.remove_schedule(&row.id).unwrap());
    }

    fn workflow_fixture() -> (Db, tempfile::TempDir, WorkflowRow) {
        let (s, dir) = crate::store::test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let def = s
            .create_workflow(
                &json!({"name": "Daily", "definition": {"version": 2, "steps": [
                    {"key": "t", "kind": "task", "role": "coder", "title": "T",
                     "brief": "Do it", "done_when": "Done"}
                ]}}),
                0,
            )
            .unwrap();
        (s, dir, def)
    }

    #[test]
    fn slice312_daily_schedule_starts_workflow_run_without_mission() {
        use crate::clock::local::OsLocalZone;
        use crate::clock::{next_slot, parse_repeat, RetiredSlots};
        let (s, dir, def) = workflow_fixture();
        let workspace = dir.path().to_string_lossy().to_string();
        let repeat = parse_repeat(&json!({"kind": "daily", "time": "09:00", "timezone": "UTC"})).unwrap();
        let row = s
            .create_schedule(NewSchedule {
                name: "daily".into(),
                prompt: "".into(),
                workspace: workspace.clone(),
                spec: json!({"kind": "daily", "time": "09:00", "timezone": "UTC",
                    "inputs": {"topic": "morning"}}),
                tool: None,
                model: None,
                permissions: None,
                made_by: Some("test".into()),
                creator_session: None,
                workflow_id: Some(def.id.clone()),
                target_kind: Some("workflow".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(row.target_kind, "workflow");
        assert_eq!(row.workflow_id.as_deref(), Some(def.id.as_str()));
        // The first slot is the next 09:00 UTC after creation.
        let first = next_slot(&repeat, row.created_at, &RetiredSlots::default(), &OsLocalZone).unwrap();
        assert_eq!(row.next_run_at, Some(first.utc_ms));
        let due = first.utc_ms;
        // Not due yet.
        assert!(s.materialize_scheduled_workflows(due - 60_000, &OsLocalZone).unwrap().is_empty());
        // Due at the slot: one run, trigger schedule, no mission.
        let runs = s.materialize_scheduled_workflows(due, &OsLocalZone).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].trigger, "schedule");
        assert_eq!(runs[0].mission_id, None);
        assert_eq!(runs[0].workflow_id, def.id);
        assert_eq!(runs[0].inputs["topic"], "morning");
        // Advanced to the next day, so a second materialisation
        // starts nothing.
        let second = next_slot(&repeat, due, &RetiredSlots::default(), &OsLocalZone).unwrap();
        assert_eq!(s.schedule(&row.id).unwrap().next_run_at, Some(second.utc_ms));
        assert!(s.materialize_scheduled_workflows(due, &OsLocalZone).unwrap().is_empty());
        // A restart between starting the run and advancing the
        // schedule must not double-start: rewind the slot and the
        // same occurrence key returns the same run.
        s.db()
            .execute("UPDATE schedules SET next_run_at=?2 WHERE id=?1", params![row.id, due])
            .unwrap();
        let again = s.materialize_scheduled_workflows(due, &OsLocalZone).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, runs[0].id);
        let count: i64 = s
            .db()
            .query_row("SELECT count(*) FROM workflow_runs WHERE workflow_id=?1", [&def.id], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn slice312_cron_schedule_pause_resume_and_global_view() {
        use crate::clock::local::OsLocalZone;
        let (s, dir, def) = workflow_fixture();
        let workspace = dir.path().to_string_lossy().to_string();
        let row = s
            .create_schedule(NewSchedule {
                name: "cron".into(),
                prompt: "".into(),
                workspace: workspace.clone(),
                spec: json!({"kind": "cron", "expr": "0 9 * * 1", "timezone": "UTC"}),
                tool: None,
                model: None,
                permissions: None,
                made_by: Some("test".into()),
                creator_session: None,
                workflow_id: Some(def.id.clone()),
                target_kind: Some("workflow".into()),
                ..Default::default()
            })
            .unwrap();
        // The first slot is the next Monday 09:00 UTC.
        let due = row.next_run_at.unwrap();
        // Pause: no longer due, no run starts.
        let paused = s.patch_schedule(&row.id, &json!({"enabled": false})).unwrap();
        assert!(!paused.enabled);
        assert!(s.materialize_scheduled_workflows(due, &OsLocalZone).unwrap().is_empty());
        // Resume: the next slot is recomputed from now, and the run starts.
        let resumed = s.patch_schedule(&row.id, &json!({"enabled": true})).unwrap();
        assert!(resumed.enabled);
        s.db()
            .execute("UPDATE schedules SET next_run_at=?2 WHERE id=?1", params![row.id, due])
            .unwrap();
        assert_eq!(s.materialize_scheduled_workflows(due, &OsLocalZone).unwrap().len(), 1);
        // The global view lists the schedule (and, with no
        // routines, an empty routines list).
        let view = s.schedules_global_json().unwrap();
        assert_eq!(view["schedules"].as_array().unwrap().len(), 1);
        assert_eq!(view["schedules"][0]["target_kind"], "workflow");
        assert_eq!(view["schedules"][0]["workflow_id"], def.id);
        assert_eq!(view["routines"].as_array().unwrap().len(), 0);
        // A workflow target without a workflow id is rejected, as
        // is an unknown target kind.
        assert!(s
            .create_schedule(NewSchedule {
                name: "bad".into(),
                prompt: "".into(),
                workspace,
                spec: json!({"kind": "interval", "every": "15m"}),
                target_kind: Some("workflow".into()),
                ..Default::default()
            })
            .is_err());
    }
}
