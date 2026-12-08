//! Recurring agent work.
use super::*;

pub const MIN_EVERY_MINUTES: i64 = 5;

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
}

const SCHED_COLS: &str = "s.id,s.name,s.prompt,s.workspace_id,w.path,s.spec,s.every_minutes,s.enabled,s.revision,s.tool,s.model,s.permissions,s.made_by,s.creator_session,s.session_id,s.next_run_at,s.last_run_at,s.failures,s.created_at,s.agent_id,s.blocked_reason";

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
    })
}

/// Minutes between runs from an interval schedule (`every: "15m"`, `"2h"`, a number, or `every_minutes`).
pub fn every_minutes(spec: &Value) -> Result<i64> {
    match spec.get("kind").and_then(Value::as_str).unwrap_or("interval") {
        "interval" => {}
        "daily" => return Err(bad("SCHEDULE_REPEAT_INVALID: Krino schedules run on an interval only; use kind interval with every")),
        other => return Err(bad(format!("SCHEDULE_REPEAT_INVALID: unknown schedule kind {other}"))),
    }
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
    Ok(minutes)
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
                "kind": "interval", "every": format!("{}m", self.every_minutes), "every_minutes": self.every_minutes,
                "prompt": self.prompt, "fresh_conversation": self.fresh(),
                "restart_before_run": self.spec.get("restart_before_run").and_then(Value::as_bool).unwrap_or(true),
                "max_minutes": self.max_minutes(), "pause_after_failures": self.pause_after(),
                // Krino runs the schedule in its folder and does not sync it first.
                "sync_before_run": false,
                "env": self.env(), "enabled": self.enabled, "revision": self.revision,
                "next_run_at": opt_time(self.next_run_at), "overlap": "skip", "catch_up": "once",
                "notify": "attention", "made_by": self.made_by,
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
        })
    }
}

impl Store {
    pub fn create_schedule(&self, n: NewSchedule) -> Result<ScheduleRow> {
        let every = every_minutes(&n.spec)?;
        if n.name.trim().is_empty() || n.prompt.trim().is_empty() {
            return Err(bad("name and prompt are required"));
        }
        if let Some(p) = &n.permissions {
            check_permissions(p)?;
        }
        let id = new_uuid();
        self.tx(|c| {
            parse_model_spec_with(n.model.as_deref(), &Self::tier_names_in(c))?;
            let ws = Self::workspace_id_in(c, &n.workspace)?;
            let now = now_ms();
            let enabled = n.spec.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            let agent_id = match &n.agent_id {
                Some(a) => Some(Self::agent_in(c, a)?.id),
                None => None,
            };
            c.execute(
                "INSERT INTO schedules(id,name,prompt,workspace_id,spec,every_minutes,enabled,tool,model,permissions,made_by,creator_session,next_run_at,created_at,agent_id)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
                params![id, clip(n.name.trim(), 120), n.prompt, ws, n.spec.to_string(), every, enabled as i64,
                    n.tool, n.model, n.permissions, n.made_by, n.creator_session, now + every * 60_000, now, agent_id],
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
        let every = every_minutes(spec)?;
        let current = self.schedule(id)?;
        let mut merged = spec.clone();
        if merged.get("worktree_mode").is_none() {
            if let Some(w) = current.spec.get("worktree_mode") {
                merged["worktree_mode"] = w.clone();
            }
        }
        let prompt = spec.get("prompt").and_then(Value::as_str).unwrap_or(&current.prompt).to_owned();
        let enabled = spec.get("enabled").and_then(Value::as_bool).unwrap_or(current.enabled);
        let now = now_ms();
        self.tx(|c| {
            c.execute(
                "UPDATE schedules SET spec=?2, every_minutes=?3, prompt=?4, enabled=?5, revision=revision+1, next_run_at=?6, failures=0,
                 blocked_reason=CASE WHEN ?5 THEN NULL ELSE blocked_reason END WHERE id=?1",
                params![id, merged.to_string(), every, prompt, enabled as i64, now + every * 60_000],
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
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {SCHED_COLS} FROM schedules s JOIN workspaces w ON w.id=s.workspace_id
             WHERE s.enabled=1 AND s.next_run_at IS NOT NULL AND s.next_run_at<=?1 ORDER BY s.next_run_at"
        ))?;
        let rows = st
            .query_map([now_ms()], sched_row)?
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
        let now = now_ms();
        self.db().execute(
            "UPDATE schedules SET last_run_at=CASE WHEN ?3 IS NULL THEN last_run_at ELSE ?2 END,
             next_run_at=?2 + every_minutes*60000, session_id=COALESCE(?3, session_id) WHERE id=?1",
            params![id, now, session],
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
        assert!(every_minutes(&json!({"kind": "daily", "time_of_day": "09:00"})).is_err());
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
}
