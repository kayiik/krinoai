//! Versioned routine definitions. Occurrences keep snapshots of `definition()`.
// Later M3 tasks wire these interfaces into materialization and the operator API.
#![allow(dead_code)]

use super::*;
use crate::clock::{next_slot, parse_repeat, LocalZone, Repeat, RetiredSlots, Slot};

#[derive(Clone, Debug)]
pub struct RoutineRow {
    pub id: String,
    pub name: String,
    pub workspace_id: i64,
    pub workspace: String,
    pub agent_id: String,
    pub mission: Value,
    pub repeat: Repeat,
    pub conversation: String,
    pub enabled: bool,
    pub archived: bool,
    pub revision: i64,
    pub next_run_at: Option<i64>,
    pub next_slot: Option<Slot>,
    pub retired_slots: RetiredSlots,
    pub session_id: Option<String>,
    pub failures: i64,
    pub paused_reason: Option<String>,
    pub pause_after_failures: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RoutineControl {
    Pause,
    Resume,
}

impl RoutineRow {
    pub fn definition(&self) -> Value {
        json!({
            "name":self.name, "workspace":self.workspace, "agent":self.agent_id,
            "mission":self.mission, "repeat":self.repeat.to_json(),
            "conversation":self.conversation, "enabled":self.enabled,
            "pause_after_failures":self.pause_after_failures,
        })
    }

    pub fn to_json(&self) -> Value {
        let mut value = self.definition();
        let object = value.as_object_mut().expect("definition is an object");
        object.extend(
            json!({
                "id":self.id, "workspace_id":self.workspace_id, "agent_id":self.agent_id,
                "archived":self.archived, "revision":self.revision,
                "next_run_at":opt_time(self.next_run_at),
                "next_slot":opt_time(self.next_slot.as_ref().map(|slot| slot.utc_ms)),
                "retired_slots":{
                    "interval":opt_time(self.retired_slots.interval),
                    "local":self.retired_slots.local,
                    "utc":self.retired_slots.utc,
                }, "session_id":self.session_id,
                "failures":self.failures, "paused_reason":self.paused_reason,
                "created_at":rfc3339(self.created_at), "updated_at":rfc3339(self.updated_at),
            })
            .as_object()
            .expect("metadata is an object")
            .clone(),
        );
        value
    }
}

const ROUTINE_COLS: &str = "r.id,r.name,r.workspace_id,w.path,r.agent_id,r.mission,r.repeat,r.conversation,r.enabled,r.archived,r.revision,r.next_run_at,r.next_slot,r.retired_slots,r.session_id,r.failures,r.paused_reason,r.pause_after_failures,r.created_at,r.updated_at";

fn stored_json<T: serde::de::DeserializeOwned>(
    r: &rusqlite::Row,
    column: usize,
) -> rusqlite::Result<T> {
    serde_json::from_str(&r.get::<_, String>(column)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(column, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn routine_row(r: &rusqlite::Row) -> rusqlite::Result<RoutineRow> {
    let repeat: Value = stored_json(r, 6)?;
    Ok(RoutineRow {
        id: r.get(0)?,
        name: r.get(1)?,
        workspace_id: r.get(2)?,
        workspace: r.get(3)?,
        agent_id: r.get(4)?,
        mission: stored_json(r, 5)?,
        repeat: parse_repeat(&repeat).map_err(|e| {
            rusqlite::Error::FromSqlConversionFailure(
                6,
                rusqlite::types::Type::Text,
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    e.to_string(),
                )),
            )
        })?,
        conversation: r.get(7)?,
        enabled: r.get(8)?,
        archived: r.get(9)?,
        revision: r.get(10)?,
        next_run_at: r.get(11)?,
        next_slot: r
            .get::<_, Option<String>>(12)?
            .map(|s| {
                serde_json::from_str(&s).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        12,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })
            })
            .transpose()?,
        retired_slots: stored_json(r, 13)?,
        session_id: r.get(14)?,
        failures: r.get(15)?,
        paused_reason: r.get(16)?,
        pause_after_failures: r.get(17)?,
        created_at: r.get(18)?,
        updated_at: r.get(19)?,
    })
}

fn object_fields(value: &Value, allowed: &[&str]) -> Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| bad("definition must be an object"))?;
    if let Some(key) = object.keys().find(|k| !allowed.contains(&k.as_str())) {
        return Err(bad(format!("{key} is not an editable routine field")));
    }
    Ok(())
}

fn required_text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| bad(format!("{key} must be a nonempty string")))
}

const DEFINITION_FIELDS: &[&str] = &[
    "name",
    "workspace",
    "agent",
    "mission",
    "repeat",
    "conversation",
    "enabled",
    "pause_after_failures",
];
const MISSION_FIELDS: &[&str] = &["title", "brief", "done_when", "priority", "model"];

fn normalize_definition(
    c: &Connection,
    value: &Value,
    row: &mut RoutineRow,
    check_agent: bool,
) -> Result<()> {
    row.name = clip(required_text(value, "name")?.trim(), 120);
    let mission = &value["mission"];
    object_fields(mission, MISSION_FIELDS)?;
    let title = clip(required_text(mission, "title")?.trim(), 200);
    let brief = required_text(mission, "brief")?;
    let done = clip(required_text(mission, "done_when")?.trim(), 2000);
    let priority = match mission.get("priority") {
        None => "p2",
        Some(Value::String(s)) if ["p0", "p1", "p2", "p3"].contains(&s.as_str()) => s,
        _ => return Err(bad("priority must be p0, p1, p2 or p3")),
    };
    row.mission = json!({"title":title,"brief":brief,"done_when":done,"priority":priority});
    if !mission["model"].is_null() {
        let model = mission["model"].as_str().ok_or_else(|| bad("model must be a string"))?.trim();
        if parse_model_spec_with(Some(model), &Store::tier_names_in(c))? != ModelSpec::AgentDefault {
            row.mission["model"] = json!(model);
        }
    }
    row.repeat = parse_repeat(&value["repeat"])?;
    row.conversation = match value.get("conversation") {
        None => "fresh",
        Some(Value::String(s)) if ["fresh", "continue"].contains(&s.as_str()) => s,
        _ => return Err(bad("conversation must be fresh or continue")),
    }
    .to_owned();
    row.pause_after_failures = match value.get("pause_after_failures") {
        None => 3,
        Some(v) => v
            .as_i64()
            .filter(|n| *n > 0)
            .ok_or_else(|| bad("pause_after_failures must be a positive integer"))?,
    };
    row.enabled = match value.get("enabled") {
        None => true,
        Some(v) => v
            .as_bool()
            .ok_or_else(|| bad("enabled must be a boolean"))?,
    };
    let named = required_text(value, "agent")?;
    if check_agent {
        let agent = Store::agent_in(c, named)?;
        if agent.archived || agent.is_assistant() {
            return Err(bad("Routines require an active non-assistant agent"));
        }
        row.agent_id = agent.id;
    }
    Ok(())
}

fn expected_revision(row: &RoutineRow, revision: i64) -> Result<()> {
    if row.revision != revision {
        return Err(conflict(
            "REVISION_CHANGED",
            "The routine changed; reload it before editing",
        ));
    }
    Ok(())
}

fn advance_revision(row: &mut RoutineRow, now: i64) -> Result<()> {
    row.revision = row
        .revision
        .checked_add(1)
        .ok_or_else(|| internal("Routine revision overflow"))?;
    row.failures = 0;
    row.paused_reason = None;
    row.updated_at = now;
    Ok(())
}

impl Store {
    pub fn routine_json(&self, row: &RoutineRow) -> Result<Value> {
        let runs = self.routine_runs(&row.id, 100)?;
        let current = runs.iter().find(|run| run.status == "open");
        let mut value = row.to_json();
        value["definition"] = row.definition();
        value["last_run"] = runs.first().map(RoutineRunRow::to_json).unwrap_or(Value::Null);
        value["current_task_id"] = json!(current.map(|run| run.task_id));
        value["current_mission"] = match current {
            Some(run) => self.task_json(&self.task(run.task_id)?)?,
            None => Value::Null,
        };
        value["session"] = match &row.session_id {
            Some(id) => self.session_json(&self.session(id)?)?,
            None => Value::Null,
        };
        Ok(value)
    }

    pub fn routines_json(&self, project: Option<i64>, agent: Option<&str>, archived: bool) -> Result<Vec<Value>> {
        self.routines(project, archived)?.iter().filter(|row| agent.is_none_or(|a| a == row.agent_id))
            .map(|row| self.routine_json(row)).collect()
    }

    pub(crate) fn routine_in(c: &Connection, id: &str) -> Result<RoutineRow> {
        c.query_row(
            &format!("SELECT {ROUTINE_COLS} FROM routines r JOIN workspaces w ON w.id=r.workspace_id WHERE r.id=?1"),
            [id], routine_row,
        ).optional()?.ok_or_else(|| not_found(format!("No routine {id}")))
    }

    pub fn routine(&self, id: &str) -> Result<RoutineRow> {
        Self::routine_in(&self.db(), id)
    }

    pub fn routines(
        &self,
        project_id: Option<i64>,
        include_archived: bool,
    ) -> Result<Vec<RoutineRow>> {
        let c = self.db();
        let mut statement = c.prepare(&format!(
            "SELECT {ROUTINE_COLS} FROM routines r JOIN workspaces w ON w.id=r.workspace_id
             WHERE (?1 IS NULL OR r.workspace_id=?1) AND (?2 OR r.archived=0) ORDER BY r.created_at,r.id"
        ))?;
        let rows = statement
            .query_map(params![project_id, include_archived], routine_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_routine(
        &self,
        input: &Value,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> Result<RoutineRow> {
        object_fields(input, DEFINITION_FIELDS)?;
        let row = self.tx(|c| {
            let workspace = Self::canonical_folder(required_text(input, "workspace")?)?;
            let mut row = RoutineRow {
                id:new_uuid(), name:String::new(), workspace_id:0, workspace,
                agent_id:String::new(), mission:Value::Null, repeat:parse_repeat(&input["repeat"])?,
                conversation:String::new(), enabled:false, archived:false, revision:1,
                next_run_at:None, next_slot:None, retired_slots:RetiredSlots::default(),
                session_id:None, failures:0, paused_reason:None, pause_after_failures:3,
                created_at:now_ms, updated_at:now_ms,
            };
            normalize_definition(c, input, &mut row, true)?;
            if row.enabled {
                let slot = next_slot(&row.repeat, now_ms, &row.retired_slots, zone)?;
                row.next_run_at = Some(slot.utc_ms);
                row.next_slot = Some(slot);
            }
            row.workspace_id = Self::workspace_id_in(c, &row.workspace)?;
            c.execute(
                "INSERT INTO routines(id,name,workspace_id,agent_id,mission,repeat,conversation,enabled,archived,revision,next_run_at,next_slot,retired_slots,session_id,failures,paused_reason,pause_after_failures,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,0,1,?9,?10,?11,NULL,0,NULL,?12,?13,?13)",
                params![row.id,row.name,row.workspace_id,row.agent_id,row.mission.to_string(),row.repeat.to_json().to_string(),
                    row.conversation,row.enabled,row.next_run_at,row.next_slot.as_ref().map(serde_json::to_string).transpose()?,
                    serde_json::to_string(&row.retired_slots)?,row.pause_after_failures,now_ms],
            )?;
            Self::audit_in(c, "operator", "routine.create", &row.id, &row.definition().to_string())?;
            Ok(row)
        })?;
        self.notify();
        Ok(row)
    }

    // Resume is not conversation recovery: pending input and every protected hold remain intact.
    pub(crate) fn check_routine_resume_in(c: &Connection, row: &RoutineRow) -> Result<()> {
        let agent = Self::agent_in(c, &row.agent_id)?;
        if agent.archived || agent.is_assistant() {
            return Err(bad(
                "Restore the routine's non-assistant agent before resuming",
            ));
        }
        if row.conversation != "continue" {
            return Ok(());
        }
        let Some(id) = &row.session_id else {
            return Ok(());
        };
        let session = Self::session_in(c, id)?;
        if session.origin != "launched"
            || session.agent_id.as_deref() != Some(&row.agent_id)
            || session.workspace_id != row.workspace_id
            || Self::is_assistant_session_in(c, &session)?
        {
            return Err(conflict(
                "ROUTINE_BUSY",
                "The private conversation no longer matches this routine; start fresh",
            ));
        }
        let busy: bool = c.query_row(
            "SELECT s.state!='idle' OR s.waiting IS NOT NULL OR s.attention_message IS NOT NULL
             OR s.pending_prompt IS NOT NULL OR s.pending_kind IS NOT NULL OR s.pending_parts IS NOT NULL
             OR EXISTS(SELECT 1 FROM runs WHERE session_id=s.id AND ended_at IS NULL)
             OR EXISTS(SELECT 1 FROM tasks WHERE id=s.task_id AND status NOT IN ('done','cancelled') AND reviewed=0)
             OR EXISTS(SELECT 1 FROM operator_messages WHERE session_id=s.id AND delivered_at IS NULL)
             OR EXISTS(SELECT 1 FROM question_sets WHERE session_id=s.id AND state IN ('open','settled'))
             OR EXISTS(SELECT 1 FROM meta WHERE key='hold-generation:failure:'||s.id)
             OR COALESCE((SELECT outcome IN ('failed','timeout','interrupted') FROM runs
                WHERE session_id=s.id AND outcome IS NOT NULL AND outcome NOT IN ('held','superseded')
                ORDER BY id DESC LIMIT 1),0)
             FROM sessions s WHERE s.id=?1",
            [id], |r| r.get(0),
        )?;
        if busy {
            return Err(conflict(
                "ROUTINE_BUSY",
                "Recover or finish the routine's private conversation before resuming",
            ));
        }
        Ok(())
    }

    fn save_routine_in(c: &Connection, row: &RoutineRow, action: &str) -> Result<()> {
        c.execute(
            "UPDATE routines SET name=?2,agent_id=?3,mission=?4,repeat=?5,conversation=?6,
             enabled=?7,archived=?8,revision=?9,next_run_at=?10,next_slot=?11,retired_slots=?12,
             session_id=?13,failures=?14,paused_reason=?15,pause_after_failures=?16,updated_at=?17 WHERE id=?1",
            params![row.id,row.name,row.agent_id,row.mission.to_string(),row.repeat.to_json().to_string(),row.conversation,
                row.enabled,row.archived,row.revision,row.next_run_at,row.next_slot.as_ref().map(serde_json::to_string).transpose()?,
                serde_json::to_string(&row.retired_slots)?,row.session_id,row.failures,row.paused_reason,row.pause_after_failures,row.updated_at],
        )?;
        Self::audit_in(
            c,
            "operator",
            action,
            &row.id,
            &row.definition().to_string(),
        )
    }

    pub fn patch_routine(
        &self,
        id: &str,
        revision: i64,
        patch: &Value,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> Result<RoutineRow> {
        object_fields(patch, DEFINITION_FIELDS)?;
        let (row, changed) = self.tx(|c| {
            let current = Self::routine_in(c, id)?;
            expected_revision(&current, revision)?;
            if current.archived {
                return Err(bad("Archived routines cannot be edited"));
            }
            if let Some(workspace) = patch.get("workspace") {
                let workspace = workspace
                    .as_str()
                    .ok_or_else(|| bad("workspace must be a string"))?;
                if !Self::canonical_folder(workspace)?.eq_ignore_ascii_case(&current.workspace) {
                    return Err(bad("A routine's project is immutable"));
                }
            }
            let mut definition = current.definition();
            for (key, value) in patch.as_object().expect("patch was validated") {
                if key == "mission" {
                    object_fields(value, MISSION_FIELDS)?;
                    for (field, part) in value.as_object().expect("mission was validated") {
                        definition["mission"][field] = part.clone();
                    }
                } else if key != "workspace" {
                    definition[key] = value.clone();
                }
            }
            let mut row = current.clone();
            // Disabling must remain possible when an assigned agent has since been archived.
            let check_agent = patch.get("agent").is_some() || definition["enabled"] != false;
            normalize_definition(c, &definition, &mut row, check_agent)?;
            if row.definition() == current.definition() {
                return Ok((current, false));
            }
            let resuming = row.enabled && !current.enabled;
            if resuming {
                Self::check_routine_resume_in(c, &row)?;
                Self::clear_operator_work_hold_in(c, "routine", id)?;
            }
            if resuming || row.repeat != current.repeat {
                let next = next_slot(&row.repeat, now_ms, &row.retired_slots, zone)?;
                row.next_run_at = Some(next.utc_ms);
                row.next_slot = Some(next);
            }
            advance_revision(&mut row, now_ms)?;
            Self::save_routine_in(c, &row, "routine.edit")?;
            Ok((row, true))
        })?;
        if changed {
            self.notify();
        }
        Ok(row)
    }

    pub fn control_routine(
        &self,
        id: &str,
        revision: i64,
        action: RoutineControl,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> Result<RoutineRow> {
        self.patch_routine(
            id,
            revision,
            &json!({"enabled":action == RoutineControl::Resume}),
            now_ms,
            zone,
        )
    }

    pub fn archive_routine(&self, id: &str, revision: i64, now_ms: i64) -> Result<RoutineRow> {
        let (row, changed) = self.tx(|c| {
            let mut row = Self::routine_in(c, id)?;
            expected_revision(&row, revision)?;
            if row.archived {
                return Ok((row, false));
            }
            row.archived = true;
            row.enabled = false;
            advance_revision(&mut row, now_ms)?;
            Self::save_routine_in(c, &row, "routine.archive")?;
            Ok((row, true))
        })?;
        if changed {
            self.notify();
        }
        Ok(row)
    }

    /// Transaction-local automatic pause; the settlement caller owns notification after commit.
    pub(crate) fn pause_routine_in(
        c: &Connection,
        id: &str,
        revision: i64,
        reason: &str,
        now_ms: i64,
    ) -> Result<bool> {
        if reason.trim().is_empty() {
            return Err(bad("An automatic pause requires an actionable reason"));
        }
        let mut row = Self::routine_in(c, id)?;
        if row.revision != revision || row.archived || !row.enabled {
            return Ok(false);
        }
        row.revision = row
            .revision
            .checked_add(1)
            .ok_or_else(|| internal("Routine revision overflow"))?;
        row.enabled = false;
        row.paused_reason = Some(reason.to_owned());
        row.updated_at = now_ms;
        c.execute(
            "UPDATE routines SET revision=?2,enabled=0,paused_reason=?3,updated_at=?4 WHERE id=?1",
            params![id, row.revision, reason, now_ms],
        )?;
        Self::audit_in(c, "system", "routine.pause", id, reason)?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{LocalZone, RetiredSlots};
    use futures_util::FutureExt;
    use time::{Date, PrimitiveDateTime};

    struct NoZone;
    impl LocalZone for NoZone {
        fn local_at(&self, _: i64) -> Result<PrimitiveDateTime> {
            Err(bad(
                "local zone unavailable; check the service computer time zone",
            ))
        }
        fn resolve(&self, _: PrimitiveDateTime) -> Result<Vec<i64>> {
            Err(bad("local zone unavailable"))
        }
        fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
            Err(bad("local zone unavailable"))
        }
    }

    fn fixture() -> (Db, tempfile::TempDir, Value) {
        let (s, dir) = test_store();
        s.db()
            .execute_batch(
                "INSERT INTO agents(id,name,tool,permissions,created_at,updated_at)
             VALUES('worker','Worker','copilot','guarded',0,0);
             INSERT INTO agents(id,name,tool,permissions,builtin,created_at,updated_at)
             VALUES('assistant','Assistant','copilot','guarded','assistant',0,0);
             INSERT INTO agents(id,name,tool,permissions,archived,created_at,updated_at)
             VALUES('archived','Archived','copilot','guarded',1,0,0);",
            )
            .unwrap();
        let input = json!({
            "name":"  Morning triage  ", "workspace":dir.path().to_str().unwrap(), "agent":"Worker",
            "mission":{"title":"  Triage  ","brief":" Review items. ","done_when":"  All reviewed.  "},
            "repeat":{"kind":"interval","every_minutes":5}
        });
        (s, dir, input)
    }

    fn audits(s: &Store) -> i64 {
        s.db()
            .query_row("SELECT count(*) FROM audit", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn round2_explicit_routine_resume_can_recover_held_authority() {
        for origin in ["operator", "operator_reply", "watch_decision"] {
            let (s, _dir, input) = fixture();
            let row = s.create_routine(&input, 1000, &NoZone).unwrap();
            Store::stamp_authorized_work_in(&s.db(), &std::collections::BTreeMap::new()).unwrap();
            s.update_agent("worker", &json!({"mcp_off":["changed-server"]}), "operator").unwrap();
            assert_eq!(Store::check_authorized_work_in(&s.db(), "routine", &row.id).unwrap_err().code,
                "APPROVAL_CONTEXT_CHANGED");
            let paused = s.control_routine(&row.id, row.revision, RoutineControl::Pause, 1100, &NoZone).unwrap();
            let scope = (origin != "operator").then(|| {
                let mut scope = Store::mutation_authority_in(&s.db()).unwrap();
                scope["approved"] = json!(origin == "watch_decision");
                scope
            });
            Store::with_mutation_authority(scope, || {
                s.control_routine(&row.id, paused.revision, RoutineControl::Resume, 1200, &NoZone)
            }).unwrap();
            Store::check_authorized_work_in(&s.db(), "routine", &row.id).unwrap();
            if origin == "watch_decision" {
                s.update_agent("worker", &json!({"mcp_off":[]}), "operator").unwrap();
                assert!(Store::check_authorized_work_in(&s.db(), "routine", &row.id).is_err(),
                    "renewed automatic work must retain its new durable ceiling");
            }
        }
    }

    #[test]
    fn m3_definition_normalized_snapshot_noop_and_unicode_limits() {
        let (s, _dir, mut input) = fixture();
        input["name"] = json!(format!(" {} ", "\u{1f600}".repeat(121)));
        input["mission"]["title"] = json!(format!(" {} ", "\u{754c}".repeat(201)));
        input["mission"]["done_when"] = json!(format!(" {} ", "\u{e9}".repeat(2001)));
        let created = s.create_routine(&input, 1000, &NoZone).unwrap();
        assert_eq!(created.revision, 1);
        assert_eq!(created.name.chars().count(), 120);
        assert_eq!(
            created.mission["title"].as_str().unwrap().chars().count(),
            200
        );
        assert_eq!(
            created.mission["done_when"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            2000
        );
        assert!(created.name.ends_with('\u{2026}'));
        assert_eq!(created.mission["brief"], " Review items. ");
        assert_eq!(created.mission["priority"], "p2");
        assert_eq!(created.agent_id, "worker");
        assert_eq!(created.next_run_at, Some(301000));
        assert_eq!(created.pause_after_failures, 3);
        assert!(uuid::Uuid::parse_str(&created.id).is_ok());
        let snapshot = created.definition();
        assert_eq!(snapshot["name"], created.name);
        assert_eq!(snapshot["mission"], created.mission);
        assert_eq!(snapshot["agent"], "worker");
        assert_eq!(snapshot["conversation"], "fresh");
        let public = s.routine(&created.id).unwrap().to_json();
        assert_eq!(public["mission"], snapshot["mission"]);
        assert_eq!(public["created_at"], "1970-01-01T00:00:01.000Z");
        assert_eq!(public["next_run_at"], "1970-01-01T00:05:01.000Z");
        let n = audits(&s);
        assert!(s.wake.notified().now_or_never().is_some());
        let normalized_noop = s
            .patch_routine(&created.id, 1, &input, 9000, &NoZone)
            .unwrap();
        assert_eq!(normalized_noop.revision, created.revision);
        assert_eq!(normalized_noop.next_slot, created.next_slot);
        assert_eq!(normalized_noop.updated_at, 1000);
        assert_eq!(audits(&s), n);
        assert!(s.wake.notified().now_or_never().is_none());
    }

    #[test]
    fn m3_definition_public_cursor_timestamps_are_rfc3339_not_persistence_json() {
        let (s, _dir, input) = fixture();
        let row = s.create_routine(&input, 1000, &NoZone).unwrap();
        s.db().execute(
            "UPDATE routines SET retired_slots=?2 WHERE id=?1",
            params![row.id, r#"{"interval":123456789,"local":"local:2026-01-01T08:00","utc":"UTC:2026-01-01T08:00"}"#],
        ).unwrap();
        let saved = s.routine(&row.id).unwrap();
        let public = saved.to_json();
        assert_eq!(public["next_slot"], "1970-01-01T00:05:01.000Z");
        assert_eq!(
            public["retired_slots"]["interval"],
            "1970-01-02T10:17:36.789Z"
        );
        assert_eq!(public["retired_slots"]["local"], "local:2026-01-01T08:00");
        assert_eq!(public["retired_slots"]["utc"], "UTC:2026-01-01T08:00");
        assert!(!public.to_string().contains("utc_ms"));
        assert!(!public.to_string().contains("301000"));
        assert!(!public.to_string().contains("123456789"));
        let persisted: (String, String) = s
            .db()
            .query_row(
                "SELECT next_slot,retired_slots FROM routines WHERE id=?1",
                [&row.id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let slot: Value = serde_json::from_str(&persisted.0).unwrap();
        let retired: Value = serde_json::from_str(&persisted.1).unwrap();
        assert_eq!(slot["utc_ms"], 301000);
        assert_eq!(retired["interval"], 123456789);
        assert_eq!(saved.next_slot.unwrap().utc_ms, 301000);
        assert_eq!(saved.retired_slots.interval, Some(123456789));

        let mut disabled = input;
        disabled["enabled"] = json!(false);
        let public = s.create_routine(&disabled, 0, &NoZone).unwrap().to_json();
        assert!(public["next_slot"].is_null());
        assert!(public["retired_slots"]["interval"].is_null());
    }

    #[test]
    fn m3_definition_exact_unicode_boundaries_are_not_clipped() {
        let (s, _dir, mut input) = fixture();
        input["name"] = json!("\u{1f600}".repeat(120));
        input["mission"]["title"] = json!("\u{754c}".repeat(200));
        input["mission"]["done_when"] = json!("\u{e9}".repeat(2000));
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        assert_eq!(row.name, "\u{1f600}".repeat(120));
        assert_eq!(row.mission["title"], "\u{754c}".repeat(200));
        assert_eq!(row.mission["done_when"], "\u{e9}".repeat(2000));
    }

    #[test]
    fn m3_definition_invalid_candidate_rolls_back_every_field_and_audit() {
        let (s, _dir, input) = fixture();
        let other_project = tempfile::tempdir().unwrap();
        let created = s.create_routine(&input, 0, &NoZone).unwrap();
        let n = audits(&s);
        for patch in [
            json!({"name":"valid new name","mission":{"title":"changed","priority":"urgent"}}),
            json!({"name":"valid new name","repeat":{"kind":"interval","every_minutes":4}}),
            json!({"name":"valid new name","enabled":"yes"}),
            json!({"mission":{"brief":" "}}),
            json!({"mission":{"done_when":""}}),
            json!({"mission":{"title":null}}),
            json!({"name":" "}),
            json!({"pause_after_failures":0}),
            json!({"pause_after_failures":1.5}),
            json!({"conversation":"standing"}),
            json!({"tool":"agency"}),
            json!({"mission":{"permissions":"autopilot"}}),
            json!({"workspace":"does-not-exist"}),
            json!({"workspace":other_project.path().to_str().unwrap()}),
            json!({"project_id":999}),
        ] {
            let invalid_patch = s.patch_routine(&created.id, 1, &patch, 10000, &NoZone);
            assert_eq!(invalid_patch.unwrap_err().code, "BAD_REQUEST", "{patch}");
            let saved = s.routine(&created.id).unwrap();
            assert_eq!(saved.revision, created.revision);
            assert_eq!(saved.definition(), created.definition());
            assert_eq!(saved.next_slot, created.next_slot);
            assert_eq!(saved.updated_at, 0);
            assert_eq!(audits(&s), n);
        }
        assert_eq!(
            s.patch_routine(&created.id, 0, &json!({}), 1, &NoZone)
                .unwrap_err()
                .code,
            "REVISION_CHANGED"
        );
        assert_eq!(
            s.control_routine(&created.id, 0, RoutineControl::Pause, 1, &NoZone)
                .unwrap_err()
                .code,
            "REVISION_CHANGED"
        );
        assert_eq!(
            s.archive_routine(&created.id, 0, 1).unwrap_err().code,
            "REVISION_CHANGED"
        );
    }

    #[test]
    fn m3_definition_rejects_bad_agents_and_invalid_create_without_side_effects() {
        let (s, _dir, input) = fixture();
        for agent in ["absent", "archived", "assistant"] {
            let mut bad_input = input.clone();
            bad_input["agent"] = json!(agent);
            assert!(s.create_routine(&bad_input, 0, &NoZone).is_err());
        }
        for patch in [
            json!({"name":""}),
            json!({"mission":{"title":"x","brief":"","done_when":"x"}}),
            json!({"mission":null}),
            json!({"enabled":null}),
            json!({"pause_after_failures":null}),
        ] {
            let mut bad_input = input.clone();
            for (key, value) in patch.as_object().unwrap() {
                bad_input[key] = value.clone();
            }
            assert_eq!(
                s.create_routine(&bad_input, 0, &NoZone).unwrap_err().code,
                "BAD_REQUEST"
            );
        }
        assert!(s.create_routine(&input, i64::MAX, &NoZone).is_err());
        assert!(s.routines(None, true).unwrap().is_empty());
        assert_eq!(audits(&s), 0);
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        for agent in ["absent", "archived", "assistant"] {
            assert!(s
                .patch_routine(&row.id, 1, &json!({"agent":agent}), 0, &NoZone)
                .is_err());
        }
        assert_eq!(s.routine(&row.id).unwrap().revision, 1);
    }

    #[test]
    fn m3_definition_edits_preserve_cadence_and_watermarks_reset_only_effective_streak() {
        let (s, _dir, input) = fixture();
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        let retired = RetiredSlots {
            interval: Some(900000),
            local: Some("local:2026-01-01T08:00".into()),
            utc: Some("UTC:2026-01-01T08:00".into()),
        };
        s.db().execute("UPDATE routines SET retired_slots=?2,failures=2,paused_reason='diagnostic' WHERE id=?1",
            params![row.id, serde_json::to_string(&retired).unwrap()]).unwrap();
        let noop = s
            .patch_routine(
                &row.id,
                1,
                &json!({"name":" Morning triage "}),
                10000,
                &NoZone,
            )
            .unwrap();
        assert_eq!(noop.failures, 2);
        assert_eq!(noop.paused_reason.as_deref(), Some("diagnostic"));
        let changed = s
            .patch_routine(
                &row.id,
                1,
                &json!({"mission":{"title":"New title"},"pause_after_failures":5}),
                10000,
                &NoZone,
            )
            .unwrap();
        assert_eq!(changed.revision, 2);
        assert_eq!(changed.failures, 0);
        assert_eq!(changed.paused_reason, None);
        assert_eq!(changed.next_slot, row.next_slot);
        assert_eq!(changed.next_run_at, Some(300000));
        assert_eq!(changed.retired_slots, retired);
        assert_eq!(changed.mission["done_when"], "All reviewed.");
        assert_eq!(changed.pause_after_failures, 5);
        let timing = s
            .patch_routine(
                &row.id,
                2,
                &json!({"repeat":{"kind":"interval","every_minutes":10}}),
                20000,
                &NoZone,
            )
            .unwrap();
        assert_eq!(timing.next_run_at, Some(1220000));
        assert_eq!(timing.retired_slots, retired);
        assert_eq!(
            s.archive_routine(&row.id, 3, 30000).unwrap().retired_slots,
            retired
        );
    }

    #[test]
    fn m3_definition_disabled_pause_resume_and_enabled_edit_parity() {
        let (s, _dir, mut input) = fixture();
        input["enabled"] = json!(false);
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        assert!(!row.enabled);
        assert!(row.next_run_at.is_none());
        let noop = s
            .control_routine(&row.id, 1, RoutineControl::Pause, 10, &NoZone)
            .unwrap();
        assert_eq!(noop.revision, 1);
        let enabled = s
            .patch_routine(&row.id, 1, &json!({"enabled":true}), 700000, &NoZone)
            .unwrap();
        assert_eq!(enabled.next_run_at, Some(1000000));
        assert_eq!(enabled.revision, 2);
        let paused = s
            .control_routine(&row.id, 2, RoutineControl::Pause, 800000, &NoZone)
            .unwrap();
        assert!(!paused.enabled);
        assert_eq!(paused.revision, 3);
        let resumed = s
            .control_routine(&row.id, 3, RoutineControl::Resume, 1500000, &NoZone)
            .unwrap();
        assert_eq!(resumed.next_run_at, Some(1800000));
        assert_eq!(resumed.revision, 4);
        let noop = s
            .control_routine(&row.id, 4, RoutineControl::Resume, 1900000, &NoZone)
            .unwrap();
        assert_eq!(noop.next_slot, resumed.next_slot);
        assert_eq!(noop.revision, 4);
        s.db()
            .execute("UPDATE agents SET archived=1 WHERE id='worker'", [])
            .unwrap();
        let paused = s
            .patch_routine(&row.id, 4, &json!({"enabled":false}), 2000000, &NoZone)
            .unwrap();
        assert!(!paused.enabled);
        assert!(s
            .control_routine(&row.id, 5, RoutineControl::Resume, 2100000, &NoZone)
            .is_err());
        assert!(s
            .patch_routine(&row.id, 5, &json!({"enabled":true}), 2100000, &NoZone)
            .is_err());
        assert_eq!(s.routine(&row.id).unwrap().revision, 5);
    }

    #[test]
    fn m3_definition_weekly_normalization_strict_future_and_zone_failure_atomicity() {
        let (s, _dir, mut input) = fixture();
        input["repeat"] = json!({"kind":"weekly","weekdays":[4,1],"time":"00:00","timezone":"UTC"});
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        assert_eq!(row.next_run_at, Some(345600000)); // Monday after Thursday's exact midnight.
        let noop = s.patch_routine(&row.id, 1, &json!({"repeat":{"kind":"weekly","weekdays":[1,4],"time":"00:00","timezone":"UTC"}}), 1, &NoZone).unwrap();
        assert_eq!(noop.revision, 1);
        let n = audits(&s);
        assert!(s
            .patch_routine(
                &row.id,
                1,
                &json!({"name":"New","repeat":{"kind":"weekly","weekdays":[1],"time":"08:00"}}),
                0,
                &NoZone
            )
            .is_err());
        assert_eq!(s.routine(&row.id).unwrap().definition(), row.definition());
        assert_eq!(audits(&s), n);
    }

    #[test]
    fn m3_definition_repeat_edit_while_paused_selects_future_without_enabling() {
        let (s, _dir, input) = fixture();
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        s.control_routine(&row.id, 1, RoutineControl::Pause, 100, &NoZone)
            .unwrap();
        let changed = s
            .patch_routine(
                &row.id,
                2,
                &json!({"repeat":{"kind":"interval","every_minutes":10}}),
                900000,
                &NoZone,
            )
            .unwrap();
        assert!(!changed.enabled);
        assert_eq!(changed.next_run_at, Some(1500000));
        assert_eq!(changed.revision, 3);
    }

    fn private_session(s: &Store, row: &RoutineRow) {
        s.db().execute(
            "INSERT INTO sessions(id,name,workspace_id,origin,tool,permissions,state,agent_id,created_at,updated_at)
             VALUES('private','Private',?1,'launched','copilot','guarded','idle','worker',0,0)", [row.workspace_id]).unwrap();
        s.db()
            .execute(
                "UPDATE routines SET session_id='private' WHERE id=?1",
                [&row.id],
            )
            .unwrap();
    }

    #[test]
    fn m3_definition_resume_and_enabled_patch_cannot_bypass_private_holds_or_work() {
        let (s, _dir, mut input) = fixture();
        input["conversation"] = json!("continue");
        input["enabled"] = json!(false);
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        private_session(&s, &row);
        for sql in [
            "UPDATE sessions SET waiting='stopped' WHERE id='private'",
            "UPDATE sessions SET waiting=NULL,attention_message='operator needed' WHERE id='private'",
            "UPDATE sessions SET attention_message=NULL,pending_prompt='continue' WHERE id='private'",
            "UPDATE sessions SET pending_prompt=NULL,state='running' WHERE id='private'",
        ] {
            s.db().execute_batch(sql).unwrap();
            assert_eq!(s.control_routine(&row.id, 1, RoutineControl::Resume, 100, &NoZone).unwrap_err().code, "ROUTINE_BUSY");
            assert_eq!(s.patch_routine(&row.id, 1, &json!({"enabled":true}), 100, &NoZone).unwrap_err().code, "ROUTINE_BUSY");
            assert_eq!(s.routine(&row.id).unwrap().revision, 1);
        }
        s.db().execute_batch("UPDATE sessions SET state='idle',waiting=NULL WHERE id='private';
            INSERT INTO runs(session_id,kind,prompt,started_at,ended_at,outcome) VALUES('private','resume','x',0,1,'interrupted');").unwrap();
        assert_eq!(
            s.control_routine(&row.id, 1, RoutineControl::Resume, 100, &NoZone)
                .unwrap_err()
                .code,
            "ROUTINE_BUSY"
        );
        s.db()
            .execute_batch(
                "INSERT INTO runs(session_id,kind,prompt,started_at,ended_at,outcome)
            VALUES('private','resume','explicit recovery',2,3,'success');",
            )
            .unwrap();
        assert!(
            s.control_routine(&row.id, 1, RoutineControl::Resume, 100, &NoZone)
                .unwrap()
                .enabled
        );
    }

    #[test]
    fn m3_definition_archive_preserves_history_and_filters_project() {
        let (s, _dir, input) = fixture();
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        s.db().execute("INSERT INTO tasks(id,workspace_id,title,created_by,created_at,updated_at) VALUES(42,?1,'receipt','operator',0,0)", [row.workspace_id]).unwrap();
        s.db().execute("INSERT INTO routine_runs(routine_id,definition_revision,definition,occurrence_key,scheduled_for,created_at,task_id,status)
            VALUES(?1,1,?2,'interval:300000',300000,0,42,'open')", params![row.id, row.definition().to_string()]).unwrap();
        let archived = s.archive_routine(&row.id, 1, 100).unwrap();
        assert!(archived.archived);
        assert!(!archived.enabled);
        assert_eq!(archived.revision, 2);
        assert!(s.routines(None, false).unwrap().is_empty());
        assert_eq!(s.routines(Some(row.workspace_id), true).unwrap().len(), 1);
        assert!(s.routines(Some(999), true).unwrap().is_empty());
        assert_eq!(s.archive_routine(&row.id, 2, 200).unwrap().revision, 2);
        assert!(s
            .control_routine(&row.id, 2, RoutineControl::Resume, 200, &NoZone)
            .is_err());
        assert!(s
            .patch_routine(&row.id, 2, &json!({"name":"oops"}), 200, &NoZone)
            .is_err());
        let history: (String, i64, String) = s
            .db()
            .query_row(
                "SELECT status,task_id,definition FROM routine_runs WHERE routine_id=?1",
                [&row.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(history, ("open".into(), 42, row.definition().to_string()));
    }

    #[test]
    fn m3_definition_automatic_pause_retains_trigger_and_is_revision_guarded() {
        let (s, _dir, input) = fixture();
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        s.db()
            .execute("UPDATE routines SET failures=3 WHERE id=?1", [&row.id])
            .unwrap();
        assert!(s
            .tx(|c| Store::pause_routine_in(c, &row.id, 1, "three native failures", 100))
            .unwrap());
        let paused = s.routine(&row.id).unwrap();
        assert_eq!(paused.revision, 2);
        assert!(!paused.enabled);
        assert_eq!(paused.failures, 3);
        assert_eq!(
            paused.paused_reason.as_deref(),
            Some("three native failures")
        );
        assert_eq!(paused.next_slot, row.next_slot);
        assert!(!s
            .tx(|c| Store::pause_routine_in(c, &row.id, 1, "stale", 200))
            .unwrap());
        assert!(!s
            .tx(|c| Store::pause_routine_in(c, &row.id, 2, "duplicate", 200))
            .unwrap());
        let resumed = s
            .control_routine(&row.id, 2, RoutineControl::Resume, 300, &NoZone)
            .unwrap();
        assert_eq!(resumed.revision, 3);
        assert_eq!(resumed.failures, 0);
        assert_eq!(resumed.paused_reason, None);
        assert!(!s
            .tx(|c| Store::pause_routine_in(c, &row.id, 2, "late old revision", 400))
            .unwrap());
        let unchanged = s.routine(&row.id).unwrap();
        assert!(unchanged.enabled);
        assert_eq!(unchanged.revision, 3);
        assert_eq!(unchanged.failures, 0);
        assert_eq!(unchanged.paused_reason, None);
    }

    #[test]
    fn m3_definition_schema_enforces_occurrence_and_lane_uniqueness() {
        let (s, _dir, input) = fixture();
        let row = s.create_routine(&input, 0, &NoZone).unwrap();
        for id in 1..=4 {
            s.db().execute("INSERT INTO tasks(id,workspace_id,title,created_by,created_at,updated_at) VALUES(?1,?2,'receipt','operator',0,0)",
                params![id,row.workspace_id]).unwrap();
        }
        let insert = |key: Option<&str>, request: Option<&str>, task: i64, status: &str| {
            s.db().execute("INSERT INTO routine_runs(routine_id,definition_revision,definition,occurrence_key,request_id,scheduled_for,created_at,task_id,status)
                VALUES(?1,1,'{}',?2,?3,0,0,?4,?5)", params![row.id,key,request,task,status])
        };
        insert(Some("interval:1"), None, 1, "open").unwrap();
        assert!(insert(Some("interval:2"), None, 2, "open").is_err());
        s.db()
            .execute(
                "UPDATE routine_runs SET status='succeeded',definition_revision=2",
                [],
            )
            .unwrap();
        assert!(insert(Some("interval:1"), None, 2, "failed").is_err());
        assert!(insert(Some("interval:2"), None, 1, "failed").is_err());
        insert(None, Some("manual"), 2, "succeeded").unwrap();
        assert!(insert(None, Some("manual"), 3, "succeeded").is_err());
        insert(None, Some("different"), 3, "succeeded").unwrap();
        assert!(insert(None, None, 4, "wrong").is_err());
        private_session(&s, &row);
        s.db().execute("INSERT INTO standing_lanes(agent_id,workspace_id,session_id,updated_at) VALUES('worker',?1,'private',0)", [row.workspace_id]).unwrap();
        assert!(s.db().execute("INSERT INTO standing_lanes(agent_id,workspace_id,updated_at) VALUES('worker',?1,0)", [row.workspace_id]).is_err());
        assert!(s.db().execute("INSERT INTO standing_lanes(agent_id,workspace_id,session_id,updated_at) VALUES('archived',?1,'private',0)", [row.workspace_id]).is_err());
        s.db().execute("INSERT INTO standing_lanes(agent_id,workspace_id,updated_at) VALUES('archived',?1,0),('assistant',?1,0)", [row.workspace_id]).unwrap();
    }
}
