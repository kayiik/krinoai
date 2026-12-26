//! Atomic occurrence creation. Receipts outlive definition edits and manual retries.
// The operator API and settlement tasks consume the remaining receipt interfaces.
#![allow(dead_code)]

use super::*;
use crate::clock::{select_due, DueSelection, LocalZone, Repeat, Slot, Zone};

#[derive(Clone, Debug)]
pub struct RoutineRunRow {
    pub id: i64,
    pub routine_id: String,
    pub definition_revision: i64,
    pub definition: Value,
    pub occurrence_key: Option<String>,
    pub request_id: Option<String>,
    pub scheduled_for: Option<i64>,
    pub created_at: i64,
    pub task_id: i64,
    pub status: String,
    pub result: Option<String>,
    pub reason: Option<String>,
    pub completed_at: Option<i64>,
}

impl RoutineRunRow {
    pub fn to_json(&self) -> Value {
        json!({
            "id":self.id, "routine_id":self.routine_id,
            "definition_revision":self.definition_revision, "definition":self.definition,
            "occurrence_key":self.occurrence_key, "request_id":self.request_id,
            "scheduled_for":opt_time(self.scheduled_for), "created_at":rfc3339(self.created_at),
            "task_id":self.task_id, "status":self.status, "result":self.result,
            "reason":self.reason, "completed_at":opt_time(self.completed_at),
        })
    }
}

const RUN_COLS: &str = "id,routine_id,definition_revision,definition,occurrence_key,request_id,scheduled_for,created_at,task_id,status,result,reason,completed_at";

fn run_row(r: &rusqlite::Row) -> rusqlite::Result<RoutineRunRow> {
    let definition = serde_json::from_str(&r.get::<_, String>(3)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(RoutineRunRow {
        id: r.get(0)?,
        routine_id: r.get(1)?,
        definition_revision: r.get(2)?,
        definition,
        occurrence_key: r.get(4)?,
        request_id: r.get(5)?,
        scheduled_for: r.get(6)?,
        created_at: r.get(7)?,
        task_id: r.get(8)?,
        status: r.get(9)?,
        result: r.get(10)?,
        reason: r.get(11)?,
        completed_at: r.get(12)?,
    })
}

#[derive(Clone, Debug)]
pub enum OccurrenceDecision {
    AutomaticSuccess,
    Failure { reason: String },
    OperatorAccepted,
    /// Slice 3.8: a recorded verdict settled the occurrence — the
    /// mission's completion contract, not a bare reviewed flag.
    VerdictAchieved,
    VerdictNotAchieved,
    Cancelled { reason: String },
}

/// Caller owns the Store transaction; terminal receipts are the exactly-once fence.
pub(crate) fn settle_occurrence_in(
    c: &Connection,
    task_id: i64,
    decision: OccurrenceDecision,
    now_ms: i64,
) -> Result<bool> {
    let run = c.query_row(
        &format!("SELECT {RUN_COLS} FROM routine_runs WHERE task_id=?1 AND status='open'"),
        [task_id], run_row,
    ).optional()?;
    let Some(run) = run else { return Ok(false) };
    let task = Store::task_in(c, task_id)?;
    let (status, reason) = match decision {
        OccurrenceDecision::AutomaticSuccess => ("succeeded", None),
        OccurrenceDecision::OperatorAccepted => ("succeeded", Some("operator_accepted".to_owned())),
        OccurrenceDecision::VerdictAchieved => ("succeeded", Some("verdict_achieved".to_owned())),
        OccurrenceDecision::VerdictNotAchieved => ("failed", Some("verdict_not_achieved".to_owned())),
        OccurrenceDecision::Failure { reason } => ("failed", Some(reason)),
        OccurrenceDecision::Cancelled { reason } => ("cancelled", Some(reason)),
    };
    Store::retire_mission_grants_in(c,task_id,now_ms)?;
    if status == "succeeded" {
        Store::accept_task_by_in(c, &task, now_ms, "routine", false)?;
        Store::post_system_channel_in(c, task.workspace_id,
            &format!("Routine result: {} ({})", run.definition["name"].as_str().unwrap_or("Routine"), code(task_id)),
            task.result.as_deref().ok_or_else(|| internal("A routine success requires a saved result"))?, now_ms, Some(task_id))?;
    }
    c.execute(
        "UPDATE routine_runs SET status=?2,result=?3,reason=?4,completed_at=?5 WHERE id=?1 AND status='open'",
        params![run.id,status,task.result,reason,now_ms],
    )?;
    if status == "cancelled" {
        for id in Store::task_tree_ids_in(c, task_id)? {
            c.execute("UPDATE tasks SET auto=0 WHERE id=?1", [id])?;
        }
    }
    let routine = Store::routine_in(c, &run.routine_id)?;
    if routine.revision == run.definition_revision {
        if status == "succeeded" {
            c.execute("UPDATE routines SET failures=0,updated_at=?2 WHERE id=?1",
                params![routine.id, now_ms])?;
        } else if status == "failed" {
            let failures = routine.failures.checked_add(1).ok_or_else(|| internal("Routine failure count overflow"))?;
            c.execute("UPDATE routines SET failures=?2,updated_at=?3 WHERE id=?1",
                params![routine.id,failures,now_ms])?;
            if failures >= routine.pause_after_failures || routine.conversation == "continue" {
                Store::pause_routine_in(c, &routine.id, routine.revision,
                    &format!("{} consecutive failure(s): {}. Inspect the mission before resuming.",
                        failures, reason.as_deref().unwrap_or("Native failure")), now_ms)?;
            }
        }
    }
    Store::audit_in(c, "system", "routine.settle", &run.id.to_string(),
        &json!({"status":status,"reason":reason}).to_string())?;
    Ok(true)
}

pub(crate) fn retire_occurrence_in(c: &Connection, task_id: i64, reason: &str, now: i64) -> Result<bool> {
    let mut st = c.prepare(
        "WITH RECURSIVE parents(id,parent_id) AS (
           SELECT id,parent_id FROM tasks WHERE id=?1
           UNION SELECT t.id,t.parent_id FROM tasks t JOIN parents p ON t.id=p.parent_id)
         SELECT r.task_id FROM routine_runs r JOIN parents p ON p.id=r.task_id WHERE r.status='open'")?;
    let ids = st.query_map([task_id], |r| r.get::<_, i64>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let mut changed = false;
    for id in ids {
        changed |= settle_occurrence_in(c, id, OccurrenceDecision::Cancelled { reason:reason.into() }, now)?;
    }
    Ok(changed)
}

fn automatic_decision_in(c: &Connection, root: i64) -> Result<Option<OccurrenceDecision>> {
    mission_completion_in(c, root, false)
}

pub(crate) fn mission_completion_in(c: &Connection, root: i64, allow_cancelled_children: bool) -> Result<Option<OccurrenceDecision>> {
    mission_completion_with_acceptance_in(c, root, allow_cancelled_children, &std::collections::BTreeSet::new())
}

pub(crate) fn mission_completion_with_acceptance_in(c: &Connection, root: i64, allow_cancelled_children: bool,
    accepted: &std::collections::BTreeSet<i64>) -> Result<Option<OccurrenceDecision>> {
    let mut finished = true;
    for id in Store::task_tree_ids_in(c, root)? {
        let task = Store::task_in(c, id)?;
        let cancelled = allow_cancelled_children && id != root && task.status == "cancelled";
        // Slice 3.8: a partial task counts as finished when accepted
        // (legacy: reviewed plus saved acceptance meta) OR when it has
        // an achieved verdict — the completion contract, not a bare
        // reviewed flag. A run completing is not evidence; the verdict
        // is, and its evidence is checked when it is recorded.
        // #91: a reopened task that finished again is not accepted by its
        // earlier verdict; it must be reviewed again first.
        let verdict_achieved = task.reviewed && Store::latest_mission_verdict_in(c, id)?
            .is_some_and(|row| row.verdict == "achieved");
        finished &= cancelled || (task.status == "done" && task.result.is_some()
            && (task.outcome.as_deref() != Some("partial") || accepted.contains(&id) || verdict_achieved));
        let mut st = c.prepare(
            "SELECT id,ended_at,outcome,exit_code,session_id,
             EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||runs.id)
             FROM runs WHERE task_id=?1 ORDER BY id")?;
        let receipts = st.query_map([id], |r| Ok((
            r.get::<_, i64>(0)?, r.get::<_, Option<i64>>(1)?, r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<i64>>(3)?,r.get::<_,String>(4)?,r.get::<_, bool>(5)?,
        )))?.collect::<std::result::Result<Vec<_>, _>>()?;
        let mut clean = cancelled;
        let mut acknowledgments=vec![];
        let mut clean_receipts=vec![];
        for (run, ended, outcome, exit, session, uncertain) in receipts {
            if matches!(outcome.as_deref(), Some("held" | "superseded" | "stopped_before_start")) {
                continue;
            }
            if uncertain || outcome.as_deref()==Some("interrupted") {
                if let Some(at)=Store::receipt_acknowledged_in(c,run)? {
                    acknowledgments.push((run,at));
                    continue;
                }
            }
            if uncertain || ended.is_none() || outcome.as_deref() == Some("interrupted") {
                finished = false;
                continue;
            }
            if cancelled { continue; }
            match outcome.as_deref() {
                Some("failed" | "timeout") => {
                    // Slice 3.3: a failed native run is a failed Attempt,
                    // not yet a failed task. If a later attempt has started
                    // for the same task, the failure is superseded: the
                    // retry decides the outcome, and the open-attempt
                    // check below keeps the mission unfinished meanwhile.
                    // Without a later attempt (or without any attempt
                    // record at all) the failure stands.
                    let superseded = match Store::task_attempt_no_for_run_in(c, id, run)? {
                        Some(attempt) => Store::latest_task_attempt_in(c, id)?
                            .is_some_and(|latest| latest.attempt_no > attempt),
                        None => false,
                    };
                    if superseded {
                        continue;
                    }
                    return Ok(Some(OccurrenceDecision::Failure {
                        reason:format!("{} native run {run} exited with code {}; inspect its diagnostic",
                            code(id), exit.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into())),
                    }));
                }
                Some("ok") if exit == Some(0) => clean_receipts.push((run,session)),
                Some("settled") => clean_receipts.push((run,session)),
                _ => finished = false,
            }
        }
            for (run,session) in clean_receipts {
                let identity=Store::native_receipt_identity_in(c,run)?;
                let current_owner=task.owner_session.as_deref()==Some(session.as_str());
                let assignment=Store::assignment_epoch_in(c,id)?;
                let current_assignment=if identity["legacy"]==true { assignment.is_empty() }
                    else { identity["assignment"]==assignment };
                clean |= current_owner && current_assignment && acknowledgments.iter()
                    .all(|(_,sequence)|identity["sequence"].as_i64().is_some_and(|start|start>*sequence));
            }
        // Slice 3.3: an attempt still in flight means the task is not
        // finished yet, even when its last receipt looks settled. (In
        // production an open attempt always has an unended receipt too,
        // which already blocks completion above; this read covers
        // attempts opened without a native run.)
        if let Some(latest) = Store::latest_task_attempt_in(c, id)? {
            if latest.ended_at.is_none() {
                finished = false;
            }
        }
        finished &= clean;
    }
    for session in Store::task_current_sessions_in(c, root)? {
        if Store::current_task_in(c,&session)?.is_some_and(|task|
            task.owner_session.as_deref().is_some_and(|owner|owner!=session.id)) { continue; }
        let cancelled = allow_cancelled_children && Store::current_task_in(c, &session)?
            .is_some_and(|t| t.id != root && t.status == "cancelled");
        if !cancelled && session.waiting.as_deref() == Some("ended") {
            return Ok(Some(OccurrenceDecision::Failure {
                reason:format!("{} exhausted recovery without a report; inspect the conversation", code(root)),
            }));
        }
        // Accept closes fresh conversations; only their stopped-state check is waived, not receipts or holds.
        let explicitly_accepted = Store::current_task_in(c,&session)?.is_some_and(|t|accepted.contains(&t.id));
        match Store::check_queue_quiescent_with_stopped_in(c, &session.id, !cancelled, explicitly_accepted) {
            Ok(()) => {}
            Err(error) if error.code == "QUEUE_BUSY" => finished = false,
            Err(error) => return Err(error),
        }
    }
    finished &= !Store::has_task_tree_direct_mail_in(c, root)?;
    Ok(finished.then_some(OccurrenceDecision::AutomaticSuccess))
}

fn selection_is_current(current: &RoutineRow, expected: &RoutineRow) -> bool {
    current.enabled
        && !current.archived
        && current.revision == expected.revision
        && current.next_run_at == expected.next_run_at
        && current.next_slot == expected.next_slot
        && current.retired_slots == expected.retired_slots
}

fn open_in(c: &Connection, id: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE routine_id=?1 AND status='open')",
        [id],
        |r| r.get(0),
    )?)
}

fn check_agent_in(c: &Connection, row: &RoutineRow) -> Result<()> {
    let agent = Store::agent_in(c, &row.agent_id)?;
    if agent.archived || agent.is_assistant() {
        return Err(bad(
            "Restore the routine's active non-assistant agent before running it",
        ));
    }
    Ok(())
}

fn insert_run_in(
    c: &Connection,
    row: &RoutineRow,
    slot: Option<&Slot>,
    request_id: Option<&str>,
    now_ms: i64,
) -> Result<RoutineRunRow> {
    let task_id = Store::create_tasks_in(
        c,
        &[NewTask {
            workspace: row.workspace.clone(),
            title: row.mission["title"]
                .as_str()
                .ok_or_else(|| internal("Routine title is missing"))?
                .into(),
            brief: row.mission["brief"]
                .as_str()
                .ok_or_else(|| internal("Routine brief is missing"))?
                .into(),
            priority: row.mission["priority"]
                .as_str()
                .ok_or_else(|| internal("Routine priority is missing"))?
                .into(),
            done_when: Some(
                row.mission["done_when"]
                    .as_str()
                    .ok_or_else(|| internal("Routine done_when is missing"))?
                    .into(),
            ),
            auto: true,
            model: row.mission["model"].as_str().map(str::to_owned),
            agent_id: Some(row.agent_id.clone()),
            created_by: "system".into(),
            origin: Some("schedule".into()),
            ..Default::default()
        }],
    )?[0];
    Store::inherit_authorized_work_in(c,"routine",&row.id,"task",&task_id.to_string())?;
    c.execute(
        "INSERT INTO routine_runs(routine_id,definition_revision,definition,occurrence_key,request_id,scheduled_for,created_at,task_id)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
        params![row.id,row.revision,row.definition().to_string(),slot.map(|s| &s.key),
            request_id,slot.map(|s| s.utc_ms),now_ms,task_id],
    )?;
    let id = c.last_insert_rowid();
    Store::audit_in(
        c,
        "system",
        "routine.run",
        &row.id,
        &json!({"id":id,"task_id":task_id,"request_id":request_id}).to_string(),
    )?;
    c.query_row(
        &format!("SELECT {RUN_COLS} FROM routine_runs WHERE id=?1"),
        [id],
        run_row,
    )
    .map_err(Into::into)
}

impl Store {
    pub fn reconcile_routines(&self, now_ms: i64) -> Result<Vec<RoutineRunRow>> {
        self.reconcile_routines_with_occupancy(now_ms, |_| false)
    }

    pub(crate) fn reconcile_routines_with_occupancy(
        &self, now_ms: i64, occupied: impl Fn(&str) -> bool,
    ) -> Result<Vec<RoutineRunRow>> {
        let (changed, paused) = self.tx(|c| {
            let mut st = c.prepare(&format!("SELECT {RUN_COLS} FROM routine_runs WHERE status='open' ORDER BY id"))?;
            let runs = st.query_map([], run_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
            let mut changed = vec![];
            let mut paused = false;
            for run in runs {
                let routine = Self::routine_in(c, &run.routine_id)?;
                let decision = automatic_decision_in(c, run.task_id)?;
                if routine.revision == run.definition_revision && routine.conversation == "continue" {
                    if let Some(id) = routine.session_id.as_deref() {
                        let s = Self::session_in(c, id)?;
                        if !matches!(decision, Some(OccurrenceDecision::Failure { .. }))
                            && (s.state == "stopped" || matches!(s.waiting.as_deref(), Some("failed" | "interrupted"))) {
                            paused |= Self::pause_routine_in(c, &routine.id, routine.revision,
                                "Recover the protected private conversation with Session Resume, or cancel and Start fresh", now_ms)?;
                        }
                    }
                }
                let sessions = Self::task_execution_sessions_in(c, run.task_id)?;
                if sessions.iter().any(|id| occupied(id)) { continue; }
                if let Some(decision) = decision {
                    let automatic = matches!(decision, OccurrenceDecision::AutomaticSuccess);
                    if settle_occurrence_in(c, run.task_id, decision, now_ms)? {
                        if automatic {
                            for s in Self::task_current_sessions_in(c, run.task_id)? {
                                Self::settle_session_in(c, &s, false, now_ms)?;
                            }
                        }
                        changed.push(c.query_row(
                            &format!("SELECT {RUN_COLS} FROM routine_runs WHERE id=?1"), [run.id], run_row)?);
                    }
                }
            }
            Ok((changed, paused))
        })?;
        if !changed.is_empty() || paused { self.notify(); }
        Ok(changed)
    }

    pub fn routine_run(&self, id: i64) -> Result<RoutineRunRow> {
        self.db()
            .query_row(
                &format!("SELECT {RUN_COLS} FROM routine_runs WHERE id=?1"),
                [id],
                run_row,
            )
            .optional()?
            .ok_or_else(|| not_found(format!("No routine occurrence {id}")))
    }

    pub fn routine_runs(&self, id: &str, limit: usize) -> Result<Vec<RoutineRunRow>> {
        let c = self.db();
        Self::routine_in(&c, id)?;
        let mut st = c.prepare(&format!(
            "SELECT {RUN_COLS} FROM routine_runs WHERE routine_id=?1 ORDER BY id DESC LIMIT ?2"
        ))?;
        let rows = st
            .query_map(
                params![id, i64::try_from(limit).unwrap_or(i64::MAX)],
                run_row,
            )?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn run_routine_now(
        &self,
        id: &str,
        revision: i64,
        request_id: &str,
        now_ms: i64,
    ) -> Result<RoutineRunRow> {
        let (run, changed) = self.tx(|c| {
            let existing = c
                .query_row(
                    &format!(
                        "SELECT {RUN_COLS} FROM routine_runs WHERE routine_id=?1 AND request_id=?2"
                    ),
                    params![id, request_id],
                    run_row,
                )
                .optional()?;
            if let Some(run) = existing {
                if run.definition_revision != revision {
                    return Err(conflict(
                        "REVISION_CHANGED",
                        "This request belongs to another routine revision",
                    ));
                }
                return Ok((run, false));
            }
            if request_id.trim().is_empty() || request_id.chars().count() > 120 {
                return Err(bad(
                    "request_id must be nonempty and at most 120 characters",
                ));
            }
            let row = Self::routine_in(c, id)?;
            if row.revision != revision {
                return Err(conflict(
                    "REVISION_CHANGED",
                    "The routine changed; reload it before running",
                ));
            }
            if row.archived {
                return Err(bad("Archived routines cannot run now"));
            }
            check_agent_in(c, &row)?;
            if open_in(c, id)? {
                return Err(conflict(
                    "ROUTINE_BUSY",
                    "The routine already has an unfinished occurrence",
                ));
            }
            Self::check_routine_resume_in(c, &row)?;
            Ok((
                insert_run_in(c, &row, None, Some(request_id), now_ms)?,
                true,
            ))
        })?;
        if changed {
            self.notify();
        }
        Ok(run)
    }

    pub fn materialize_routine(
        &self,
        expected: &RoutineRow,
        decision: &DueSelection,
        now_ms: i64,
    ) -> Result<Option<RoutineRunRow>> {
        if matches!(decision, DueSelection::NotDue) {
            return Ok(None);
        }
        let (run, changed) = self.tx(|c| {
            let row = Self::routine_in(c, &expected.id)?;
            if !selection_is_current(&row, expected) {
                return Ok((None, false));
            }
            if let Err(error)=Self::check_authorized_work_in(c,"routine",&row.id) {
                if error.code!="APPROVAL_CONTEXT_CHANGED" { return Err(error); }
                Self::pause_routine_in(c,&row.id,row.revision,&error.message,now_ms)?;
                return Ok((None,true));
            }
            if let Err(error) = check_agent_in(c, &row) {
                if error.status >= 500 {
                    return Err(error);
                }
                Self::pause_routine_in(c, &row.id, row.revision,
                    &format!("Restore the routine's agent before resuming: {}", error.message), now_ms)?;
                return Ok((None, true));
            }
            let (latest, next, retired) = match decision {
                DueSelection::NotDue => unreachable!(),
                DueSelection::Due { latest, next, retired } => (Some(latest), next, retired),
                DueSelection::Rebased { next, retired } => (None, next, retired),
            };
            let mut run = None;
            if let Some(slot) = latest {
                let recorded: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM routine_runs WHERE routine_id=?1 AND occurrence_key=?2)",
                    params![row.id, slot.key], |r| r.get(0),
                )?;
                if !open_in(c, &row.id)? && !recorded {
                    if let Err(error) = Self::check_routine_resume_in(c, &row) {
                        if error.status >= 500 {
                            return Err(error);
                        }
                        Self::pause_routine_in(c, &row.id, row.revision,
                            &format!("Recover the routine's private conversation before resuming: {}", error.message), now_ms)?;
                        return Ok((None, true));
                    }
                    run = Some(insert_run_in(c, &row, Some(slot), None, now_ms)?);
                }
            }
            c.execute(
                "UPDATE routines SET next_run_at=?2,next_slot=?3,retired_slots=?4,updated_at=?5 WHERE id=?1",
                params![row.id,next.utc_ms,serde_json::to_string(next)?,serde_json::to_string(retired)?,now_ms],
            )?;
            Ok((run, true))
        })?;
        if changed {
            self.notify();
        }
        Ok(run)
    }

    pub fn materialize_routines(
        &self,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> Result<Vec<RoutineRunRow>> {
        let mut runs = vec![];
        for row in self
            .routines(None, false)?
            .into_iter()
            .filter(|r| r.enabled)
        {
            let saved = row
                .next_slot
                .as_ref()
                .ok_or_else(|| internal("Enabled routine has no due cursor"))?;
            let decision = match select_due(&row.repeat, saved, now_ms, &row.retired_slots, zone) {
                Ok(decision) => decision,
                Err(error)
                    if matches!(
                        row.repeat,
                        Repeat::Weekly {
                            timezone: Zone::Local,
                            ..
                        }
                    ) =>
                {
                    let changed = self.tx(|c| {
                        let current = Self::routine_in(c, &row.id)?;
                        if !selection_is_current(&current, &row) {
                            return Ok(false);
                        }
                        Self::pause_routine_in(
                            c,
                            &row.id,
                            row.revision,
                            &format!(
                                "Restore local time-zone resolution before resuming: {}",
                                error.message
                            ),
                            now_ms,
                        )
                    })?;
                    if changed {
                        self.notify();
                    }
                    continue;
                }
                Err(error) => return Err(error),
            };
            if let Some(run) = self.materialize_routine(&row, &decision, now_ms)? {
                runs.push(run);
            }
        }
        Ok(runs)
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use crate::clock::{select_due, DueSelection, LocalZone};
    use std::sync::Barrier;
    use time::{Date, Duration, OffsetDateTime, PrimitiveDateTime};

    struct Zone {
        offset: i64,
        identity: &'static str,
        unavailable: bool,
    }

    impl LocalZone for Zone {
        fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
            if self.unavailable {
                return Err(bad("Restore the service computer's local time zone"));
            }
            let dt = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).unwrap();
            Ok(PrimitiveDateTime::new(dt.date(), dt.time()) + Duration::hours(self.offset))
        }

        fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
            Ok(vec![
                i64::try_from(local.assume_utc().unix_timestamp_nanos() / 1_000_000).unwrap()
                    - self.offset * 3_600_000,
            ])
        }

        fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
            Ok((self.identity.into(), "fixed".into()))
        }
    }

    const ZONE: Zone = Zone {
        offset: 0,
        identity: "test",
        unavailable: false,
    };

    fn fixture() -> (Db, tempfile::TempDir, routines::RoutineRow) {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant"))
            .unwrap();
        let row = s.create_routine(&json!({
            "name":"Review", "workspace":dir.path().to_str().unwrap(), "agent":"coder",
            "mission":{"title":"Review items","brief":"Review the queue","done_when":"All reviewed","priority":"p1"},
            "repeat":{"kind":"interval","every_minutes":5}
        }), 0, &ZONE).unwrap();
        (s, dir, row)
    }

    fn decision(row: &routines::RoutineRow, now: i64) -> DueSelection {
        select_due(
            &row.repeat,
            row.next_slot.as_ref().unwrap(),
            now,
            &row.retired_slots,
            &ZONE,
        )
        .unwrap()
    }

    fn counts(s: &Store) -> (i64, i64, i64) {
        let c = s.db();
        c.query_row("SELECT (SELECT count(*) FROM tasks),(SELECT count(*) FROM routine_runs),(SELECT count(*) FROM audit)",
            [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
    }

    fn settlement_fixture() -> (Db, tempfile::TempDir, routines::RoutineRow, RoutineRunRow, SessionRow, i64) {
        let (s, dir, row) = fixture();
        let occurrence = s.run_routine_now(&row.id, 1, "settlement", 100).unwrap();
        let candidate = s.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        let owner = s.bind_queued_task(&candidate, |_, _| "Review".into()).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let native = s.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, native, false, || Ok(())).unwrap();
        (s, dir, row, occurrence, owner, native)
    }

    #[test]
    fn task2_terminal_routine_ordinary_resume_does_not_renew_directory_grant() {
        for outcome in ["ok","failed"] {
            let (s,dir,_,occurrence,owner,native) = settlement_fixture();
            let extra = dir.path().join("mission-only");
            std::fs::create_dir(&extra).unwrap();
            let a = s.request_approval(NewApproval {
                scope_kind:"dir_access".into(),target:extra.to_string_lossy().into(),
                session_id:Some(owner.id.clone()),task_id:None,workspace_id:None,agent_id:None,
                reason:"Mission access".into(),minutes:None
            }).unwrap();
            s.decide_approval(&a.id,&a.decision_id,ApprovalDecision::Approve {
                expires_at:None,max_uses:None,add_to_project_dirs:false
            },now_ms()).unwrap();
            assert!(s.native_launch_inputs(&s.session(&owner.id).unwrap()).unwrap().grants.allowed_dirs.contains(&a.target));
            s.take_pending(&owner.id).unwrap();
            s.complete_task(occurrence.task_id,Some(&owner.id),"Saved result").unwrap();
            s.finish_run(native,Some(if outcome=="ok" {0} else {2}),outcome,|_,_|String::new()).unwrap();
            s.reconcile_routines(300).unwrap();
            assert_ne!(s.routine_run(occurrence.id).unwrap().status,"open");
            let s = Store::open(&s.root).unwrap();
            s.queue_operator_resume(&owner.id,"Ordinary retained conversation","Ordinary retained conversation").unwrap();
            let input = s.native_launch_inputs(&s.session(&owner.id).unwrap()).unwrap();
            assert!(!input.grants.allowed_dirs.contains(&a.target),"{outcome}: ordinary Resume is not new consent");
            assert!(!input.grants.consumed_approval_ids.contains(&a.id));
            let pending = s.peek_pending(&owner.id).unwrap().unwrap();
            let run = s.start_run(&owner.id,"resume",&pending.prompt,"guarded","",Some(&pending)).unwrap();
            s.record_run_grants(run,&input.grants).unwrap();
            s.activate_run(&owner.id,run,false,||Ok(())).unwrap();
            assert_eq!(s.approval(&a.id).unwrap().uses,0);
        }
    }

    #[test]
    fn final_fix_partial_anywhere_in_routine_tree_requires_operator_disposition() {
        for descendant in [false, true] {
            let (s, dir, row, occurrence, owner, native) = settlement_fixture();
            let mut partial_task = occurrence.task_id;
            if descendant {
                let child = s.create_tasks(vec![NewTask {
                    workspace:dir.path().to_string_lossy().into(), title:"Partial child".into(),
                    parent_id:Some(occurrence.task_id), priority:"p2".into(), ..Default::default()
                }]).unwrap().remove(0);
                partial_task = child.id;
                let worker = s.create_session(NewSession {
                    name:"Partial worker".into(), workspace:dir.path().to_string_lossy().into(), origin:"launched",
                    tool:"copilot".into(), permissions:"guarded".into(),task_id:Some(child.id),
                    ..Default::default()
                }).unwrap();
                s.claim_task(child.id, &worker.id).unwrap();
                let receipt = s.start_run(&worker.id, "start", "Child", "guarded", "", None).unwrap();
                s.complete_task_with_outcome(child.id, Some(&worker.id), "Half", ReportOutcome::Partial).unwrap();
                s.finish_run(receipt, Some(0), "ok", |_, _| String::new()).unwrap();
            }
            s.complete_task_with_outcome(occurrence.task_id, Some(&owner.id), "Result",
                if descendant { ReportOutcome::Completed } else { ReportOutcome::Partial }).unwrap();
            s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
            s.reconcile_routines(300).unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
            assert!(!s.task(occurrence.task_id).unwrap().reviewed);
            assert!(s.project_mail(row.workspace_id, true, 100).unwrap().is_empty());
            let desk = s.desk().unwrap();
            let review = desk["needs_you"].as_array().unwrap().iter().find(|card|
                card["kind"] == "review" && card["task_id"] == occurrence.task_id).unwrap();
            assert_eq!(review["partial_tasks"], json!([code(partial_task)]),
                "The root review must disclose partial descendants before accepting the tree");
            s.task_action(occurrence.task_id, "accept").unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().reason.as_deref(), Some("operator_accepted"));
        }
    }

    // Slice 3.8: a verdict is the disposition for a partial routine
    // occurrence — the completion contract, not a bare reviewed flag.
    #[test]
    fn verdict_achieved_settles_a_partial_routine_occurrence() {
        let (s, dir, _row, occurrence, owner, native) = settlement_fixture();
        s.complete_task_with_outcome(occurrence.task_id, Some(&owner.id), "Result", ReportOutcome::Partial).unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.reconcile_routines(300).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open", "a partial outcome needs a disposition");
        // The mission's criteria are declared on the task, and the
        // evidence pins the artifact version per criterion.
        s.db()
            .execute(
                "UPDATE tasks SET criteria=?1 WHERE id=?2",
                params![r#"[{"id":"done_when","text":"All reviewed"}]"#, occurrence.task_id],
            )
            .unwrap();
        let evidence = s.save_artifact(s.task(occurrence.task_id).unwrap().workspace_id, Some(occurrence.task_id),
            None, "review.txt", "report", "text/plain", b"Reviewed", "Ada").unwrap();
        let (verdict, _) = s
            .record_mission_verdict(
                occurrence.task_id,
                "Ada",
                "operator",
                &json!([{"criterion_id":"done_when","result":"achieved",
                    "evidence":[{"artifact_id":evidence.id,"version":"1"}]}]),
                "achieved",
                400,
            )
            .unwrap();
        assert_eq!(verdict.verdict, "achieved");
        let run = s.routine_run(occurrence.id).unwrap();
        assert_eq!(run.status, "succeeded");
        assert_eq!(run.reason.as_deref(), Some("verdict_achieved"));
        assert!(s.task(occurrence.task_id).unwrap().reviewed);
        let _ = dir;
    }

    #[test]
    fn verdict_not_achieved_fails_the_routine_occurrence() {
        let (s, dir, _row, occurrence, owner, native) = settlement_fixture();
        s.complete_task_with_outcome(occurrence.task_id, Some(&owner.id), "Result", ReportOutcome::Partial).unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.reconcile_routines(300).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        s.db()
            .execute(
                "UPDATE tasks SET criteria=?1 WHERE id=?2",
                params![r#"[{"id":"done_when","text":"All reviewed"}]"#, occurrence.task_id],
            )
            .unwrap();
        s.record_mission_verdict(
            occurrence.task_id,
            "Ada",
            "operator",
            &json!([{"criterion_id":"done_when","result":"not_achieved"}]),
            "not_achieved",
            400,
        )
        .unwrap();
        let run = s.routine_run(occurrence.id).unwrap();
        assert_eq!(run.status, "failed");
        assert_eq!(run.reason.as_deref(), Some("verdict_not_achieved"));
        // The work was done and judged; the task itself stands.
        assert_eq!(s.task(occurrence.task_id).unwrap().status, "done");
        let _ = dir;
    }

    #[test]
    fn m3_settlement_success_is_quiet_exactly_once_and_restart_safe() {
        let (s, dir, row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Saved <result>").unwrap();
        assert!(s.reconcile_routines(200).unwrap().is_empty(), "report is not native exit");
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        assert_eq!(s.reconcile_routines(300).unwrap().len(), 1);
        assert!(s.reconcile_routines(400).unwrap().is_empty());
        let run = s.routine_run(occurrence.id).unwrap();
        assert_eq!(run.status, "succeeded");
        assert_eq!(run.reason, None);
        assert_eq!(run.result.as_deref(), Some("Saved <result>"));
        let posts = s.project_mail(row.workspace_id, true, 100).unwrap();
        assert_eq!(posts.len(), 1);
        assert_eq!(posts[0]["body"], "Saved <result>");
        assert_eq!(posts[0]["from"], "system");
        assert!(posts[0]["to_session"].is_null());
        assert!(posts[0]["to_task"].is_null());
        assert!(!s.queue_mail_wake(&owner.id).unwrap());
        assert!(s.task(occurrence.task_id).unwrap().reviewed);
        assert!(s.desk().unwrap()["needs_you"].as_array().unwrap().iter()
            .all(|card| card["kind"] != "review"));
        let reopened = Store::open(&dir.path().join("state")).unwrap();
        assert!(reopened.reconcile_routines(500).unwrap().is_empty());
        assert_eq!(reopened.project_mail(row.workspace_id, true, 100).unwrap().len(), 1);
    }

    #[test]
    fn a_routine_result_notice_is_linked_to_the_routine_item() {
        let (s, _dir, _row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Saved <result>").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        assert_eq!(s.reconcile_routines(300).unwrap().len(), 1);
        let notices = s.mission_mail(occurrence.task_id, 300).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0]["body"], "Saved <result>");
        assert_eq!(notices[0]["from"], "system");
    }

    #[test]
    fn m3_settlement_child_report_then_failure_and_terminal_accept_are_immutable() {
        let (s, dir, row, occurrence, owner, native) = settlement_fixture();
        let child = s.create_tasks(vec![NewTask {
            workspace:dir.path().to_str().unwrap().into(), title:"Required child".into(),
            parent_id:Some(occurrence.task_id), priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        let worker = s.create_session(NewSession {
            name:"worker".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            task_id:Some(child.id), ..Default::default()
        }).unwrap();
        s.claim_task(child.id, &worker.id).unwrap();
        let child_run = s.start_run(&worker.id, "start", "child", "guarded", "", None).unwrap();
        s.complete_task(child.id, Some(&worker.id), "Child result").unwrap();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Root result").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        assert!(s.reconcile_routines(200).unwrap().is_empty());
        s.finish_run(child_run, Some(2), "failed", |_, _| String::new()).unwrap();
        s.reconcile_routines(300).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "failed");
        assert_eq!(s.routine(&row.id).unwrap().failures, 1);
        s.task_action(occurrence.task_id, "accept").unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "failed");
        assert!(s.project_mail(row.workspace_id, true, 100).unwrap().is_empty());
    }

    #[test]
    fn m3_settlement_explicit_accept_wins_before_native_failure() {
        let (s, _dir, row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Operator-approved").unwrap();
        s.task_action(occurrence.task_id, "accept").unwrap();
        s.finish_run(native, Some(2), "failed", |_, _| String::new()).unwrap();
        s.reconcile_routines(300).unwrap();
        let run = s.routine_run(occurrence.id).unwrap();
        assert_eq!(run.status, "succeeded");
        assert_eq!(run.reason.as_deref(), Some("operator_accepted"));
        assert_eq!(s.routine(&row.id).unwrap().failures, 0);
        assert_eq!(s.project_mail(row.workspace_id, true, 100).unwrap().len(), 1);
        assert!(!s.tx(|c| settle_occurrence_in(c, occurrence.task_id,
            OccurrenceDecision::Cancelled { reason:"late".into() }, 400)).unwrap());
    }

    #[test]
    fn m3_settlement_busy_follow_up_rolls_back_then_adjudicates_once() {
        let (s, _dir, row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Ready").unwrap();
        let error = s.follow_up_task(occurrence.task_id, "More", |_| Err(conflict("SESSION_WORKING", "busy")), |_| SessionClose::Keep).unwrap_err();
        assert_eq!(error.code, "SESSION_WORKING");
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        assert!(!s.task(occurrence.task_id).unwrap().reviewed);
        assert!(s.project_mail(row.workspace_id, true, 100).unwrap().is_empty());
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.follow_up_task(occurrence.task_id, "More", |_| Ok(()), |_| SessionClose::Keep).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().reason.as_deref(), Some("operator_accepted"));
        assert_eq!(s.session(&owner.id).unwrap().pending_kind.as_deref(), Some("resume"));
        assert_eq!(s.project_mail(row.workspace_id, true, 100).unwrap().len(), 1);
    }

    #[test]
    fn m3_settlement_failure_threshold_has_one_revision_scoped_pause_card() {
        let (s, _dir, row) = fixture();
        for n in 1..=3 {
            let occurrence = s.run_routine_now(&row.id, 1, &format!("failure-{n}"), n).unwrap();
            assert!(s.tx(|c| settle_occurrence_in(c, occurrence.task_id,
                OccurrenceDecision::Failure { reason:"Native exit 2; inspect result and recover".into() }, n)).unwrap());
            assert!(!s.tx(|c| settle_occurrence_in(c, occurrence.task_id,
                OccurrenceDecision::Failure { reason:"duplicate".into() }, n)).unwrap());
        }
        let paused = s.routine(&row.id).unwrap();
        assert!(!paused.enabled);
        assert_eq!(paused.revision, 2);
        assert_eq!(paused.failures, 3);
        let desk = s.desk().unwrap();
        let cards: Vec<_> = desk["needs_you"].as_array().unwrap().iter()
            .filter(|card| card["kind"] == "routine_paused").collect();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["routine_id"], row.id);
        assert_eq!(cards[0]["revision"], 2);
        assert_eq!(cards[0]["failures"], 3);
        assert!(cards[0]["updated_at"].as_str().unwrap().ends_with('Z'));
    }

    #[test]
    fn m3_settlement_old_revision_cannot_change_current_counters_or_cursor() {
        for success in [false, true] {
            let (s, _dir, row, occurrence, owner, native) = settlement_fixture();
            let edited = s.patch_routine(&row.id, 1, &json!({"name":"New definition"}), 200, &ZONE).unwrap();
            s.db().execute("UPDATE routines SET failures=2 WHERE id=?1", [&row.id]).unwrap();
            if success {
                s.complete_task(occurrence.task_id, Some(&owner.id), "Old result").unwrap();
            }
            s.finish_run(native, Some(if success {0} else {2}), if success {"ok"} else {"failed"}, |_, _| String::new()).unwrap();
            s.reconcile_routines(300).unwrap();
            let after = s.routine(&row.id).unwrap();
            assert_eq!(after.revision, edited.revision);
            assert_eq!(after.failures, 2);
            assert_eq!(after.next_run_at, edited.next_run_at);
            assert!(after.enabled);
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, if success {"succeeded"} else {"failed"});
            assert_eq!(s.project_mail(row.workspace_id, true, 100).unwrap().len(), usize::from(success));
        }
    }

    #[test]
    fn m3_settlement_neutral_retirement_disables_unattended_redispatch() {
        for action in ["cancel", "stop", "handoff", "reassign"] {
            let (s, _dir, row, occurrence, owner, _native) = settlement_fixture();
            match action {
                "cancel" => { s.task_action(occurrence.task_id, "cancel").unwrap(); }
                "stop" => { s.stop_session(&owner.id, false).unwrap(); }
                "handoff" => { s.handoff_task(occurrence.task_id, Some(&owner.id), "So far", "Operator review").unwrap(); }
                "reassign" => { s.reassign_task(occurrence.task_id, "writer", None, "operator", |_| SessionClose::Stop).unwrap(); }
                _ => unreachable!(),
            }
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, "cancelled", "{action}");
            assert!(!s.task(occurrence.task_id).unwrap().auto, "{action}");
            assert_eq!(s.routine(&row.id).unwrap().failures, 0);
            assert!(s.routine(&row.id).unwrap().enabled);
        }
    }

    #[test]
    fn m3_settlement_uncertain_restart_requires_explicit_recovery() {
        let (s, _dir, _row, occurrence, owner, _native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Reported before restart").unwrap();
        s.recover_interrupted().unwrap();
        s.reconcile_routines(200).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("interrupted"));
        s.queue_operator_resume(&owner.id, "Recover", "").unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let retry = s.start_run(&owner.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, retry, false, || Ok(())).unwrap();
        s.finish_run(retry, Some(0), "ok", |_, _| String::new()).unwrap();
        s.reconcile_routines(300).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
        s.queue_operator_resume(&owner.id, "Ordinary work", "").unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let later = s.start_run(&owner.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.finish_run(later, Some(2), "failed", |_, _| String::new()).unwrap();
        s.reconcile_routines(400).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
    }

    #[test]
    fn m3_settlement_holds_input_and_no_report_recovery_gate_automatic_success() {
        for gate in ["reply", "input", "continuation", "attention", "ended"] {
            let (s, _dir, _row, occurrence, owner, native) = settlement_fixture();
            if gate != "ended" {
                s.complete_task(occurrence.task_id, Some(&owner.id), "Ready").unwrap();
            }
            s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
            match gate {
                "reply" => s.set_state(&owner.id, "idle", Some("reply")).unwrap(),
                "input" => { s.queue_operator_message(&owner.id, "Operator input", false, |_| String::new()).unwrap(); }
                "continuation" => s.set_pending(&owner.id, "resume", "Continue", false).unwrap(),
                "attention" => s.set_attention(&owner.id, "Review this", None).unwrap(),
                "ended" => { s.take_pending(&owner.id).unwrap(); s.set_state(&owner.id, "needs_you", Some("ended")).unwrap(); }
                _ => unreachable!(),
            }
            s.reconcile_routines(300).unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, if gate == "ended" {"failed"} else {"open"}, "{gate}");
        }
    }

    #[test]
    fn m3_settlement_continuing_failure_counts_once_and_interruption_pauses_immediately() {
        for interrupted in [false, true] {
            let (s, _dir, row) = fixture();
            let row = s.patch_routine(&row.id, 1, &json!({"conversation":"continue"}), 100, &ZONE).unwrap();
            let occurrence = s.run_routine_now(&row.id, row.revision, "private", 200).unwrap();
            let candidate = s.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
            let owner = s.bind_queued_task(&candidate, |_, _| "Private work".into()).unwrap();
            let pending = s.peek_pending(&owner.id).unwrap().unwrap();
            let native = s.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            if interrupted {
                s.recover_interrupted().unwrap();
            } else {
                s.finish_run(native, Some(2), "failed", |_, _| String::new()).unwrap();
            }
            s.reconcile_routines(300).unwrap();
            let paused = s.routine(&row.id).unwrap();
            assert!(!paused.enabled);
            assert_eq!(paused.revision, row.revision + 1);
            assert_eq!(paused.failures, if interrupted {0} else {1});
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, if interrupted {"open"} else {"failed"});
            assert_eq!(s.control_routine(&row.id, paused.revision, RoutineControl::Resume, 400, &ZONE).unwrap_err().code, "ROUTINE_BUSY");
            assert_eq!(s.run_routine_now(&row.id, paused.revision, "no-bypass", 400).unwrap_err().code, "ROUTINE_BUSY");
        }
    }

    #[test]
    fn m3_settlement_failed_start_cas_excludes_held_and_superseded_attempts() {
        for state in ["genuine", "held", "superseded"] {
            let (s, _dir, row) = fixture();
            let occurrence = s.run_routine_now(&row.id, 1, state, 100).unwrap();
            let candidate = s.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
            let owner = s.bind_queued_task(&candidate, |_, _| "First prompt".into()).unwrap();
            let pending = s.peek_pending(&owner.id).unwrap().unwrap();
            let attempt = s.launch_attempt(&owner.id, Some(&pending)).unwrap();
            match state {
                "held" => s.set_attention(&owner.id, "Operator hold", None).unwrap(),
                "superseded" => { s.take_pending(&owner.id).unwrap(); s.set_pending(&owner.id, "resume", "New input", false).unwrap(); }
                _ => {}
            }
            assert_eq!(s.fail_launch_if_current(&owner.id, "Missing native executable", &attempt).unwrap(), state == "genuine");
            s.reconcile_routines(200).unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, if state == "genuine" {"failed"} else {"open"});
            assert_eq!(s.routine(&row.id).unwrap().failures, i64::from(state == "genuine"));
        }
    }

    #[test]
    fn m3_settlement_clean_receipt_recovery_and_activation_uncertainty_are_distinct() {
        for uncertain in [false, true] {
            let (s, _dir, _row, occurrence, owner, native) = settlement_fixture();
            s.complete_task(occurrence.task_id, Some(&owner.id), "Durable result").unwrap();
            s.end_run(native, Some(0), "ok").unwrap();
            if uncertain {
                s.db().execute("INSERT INTO meta(key,value) VALUES(?1,'uncertain')",
                    [format!("activation-pending:{native}")]).unwrap();
            }
            s.recover_interrupted().unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, if uncertain {"open"} else {"succeeded"});
            if uncertain {
                assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("interrupted"));
            }
        }
    }

    #[test]
    fn m3_settlement_old_a_accept_preserves_b_claims_questions_and_input() {
        let (s, dir, row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "A saved result").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        let b = s.create_tasks(vec![NewTask {
            workspace:dir.path().to_str().unwrap().into(), title:"B".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        s.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", params![owner.id, b.id]).unwrap();
        s.claim_task(b.id, &owner.id).unwrap();
        s.claim_scope(row.workspace_id, "src", &owner.id, 60).unwrap();
        s.publish_questions(&owner.id, &json!({"title":"B questions","questions":[
            {"id":"b","headline":"B choice?","choices":[{"id":"yes","label":"Yes","recommended":true}]}]})).unwrap();
        s.queue_operator_message(&owner.id, "B-only input", false, |_| String::new()).unwrap();
        s.set_attention(&owner.id, "B-only attention", None).unwrap();
        let before = s.agent_state(&owner.id, None).unwrap();
        let session_before = s.session_json(&s.session(&owner.id).unwrap()).unwrap();
        s.task_action_with_close(occurrence.task_id, "accept", |_| panic!("A cannot close B")).unwrap();
        assert!(!before["project"]["claims"].as_array().unwrap().is_empty());
        assert!(!before["questions"].is_null());
        assert_eq!(s.agent_state(&owner.id, None).unwrap()["project"]["claims"], before["project"]["claims"]);
        assert_eq!(s.agent_state(&owner.id, None).unwrap()["questions"], before["questions"]);
        assert_eq!(s.session_json(&s.session(&owner.id).unwrap()).unwrap(), session_before);
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
        assert_eq!(s.project_mail(row.workspace_id, true, 100).unwrap().len(), 1);
    }

    #[test]
    fn m3_settlement_channel_failure_rolls_back_operator_accept_and_counters() {
        let (s, _dir, row, occurrence, owner, _native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Saved").unwrap();
        s.db().execute_batch("CREATE TRIGGER reject_result BEFORE INSERT ON mail BEGIN
            SELECT RAISE(FAIL,'result post rejected'); END;").unwrap();
        assert!(s.task_action(occurrence.task_id, "accept").is_err());
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        assert!(!s.task(occurrence.task_id).unwrap().reviewed);
        assert_eq!(s.routine(&row.id).unwrap().failures, 0);
    }

    #[test]
    fn m3_settlement_explicit_recovery_acknowledges_uncertain_activation_receipt() {
        let (s, _dir, _row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Saved before uncertain exit").unwrap();
        s.db().execute("INSERT INTO meta(key,value) VALUES(?1,'release uncertain')",
            [format!("activation-pending:{native}")]).unwrap();
        s.end_run(native, Some(0), "ok").unwrap();
        s.recover_interrupted().unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        s.queue_operator_resume(&owner.id, "Explicit recovery", "").unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let retry = s.start_run(&owner.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, retry, false, || Ok(())).unwrap();
        s.finish_run(retry, Some(0), "ok", |_, _| String::new()).unwrap();
        s.reconcile_routines(400).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
    }

    #[test]
    fn m3_settlement_repeated_reassignment_stays_retired_until_explicit_start() {
        let (s, _dir, _row, occurrence, _owner, _native) = settlement_fixture();
        s.reassign_task(occurrence.task_id, "writer", None, "operator", |_| SessionClose::Stop).unwrap();
        s.reassign_task(occurrence.task_id, "analyst", None, "operator", |_| SessionClose::Stop).unwrap();
        assert!(!s.task(occurrence.task_id).unwrap().auto);
        assert!(s.ready_auto_tasks().unwrap().iter().all(|t| t.id != occurrence.task_id));
        s.task_action(occurrence.task_id, "start").unwrap();
        assert!(s.task(occurrence.task_id).unwrap().auto);
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "cancelled");
    }

    #[test]
    fn m3_settlement_handoff_leaves_actionable_attention_without_counting_failure() {
        let (s, _dir, row, occurrence, owner, native) = settlement_fixture();
        s.handoff_task(occurrence.task_id, Some(&owner.id), "Work so far", "Decide next owner").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        let desk = s.desk().unwrap();
        assert!(desk["needs_you"].as_array().unwrap().iter()
            .any(|card| card["kind"] == "attention" && card["session_id"] == owner.id
                && card["message"].as_str().unwrap().contains("Decide next owner")));
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "cancelled");
        assert_eq!(s.routine(&row.id).unwrap().failures, 0);
    }

    #[test]
    fn m3_settlement_no_report_fails_only_after_native_recovery_is_exhausted() {
        let (s, _dir, row, occurrence, owner, native) = settlement_fixture();
        s.finish_run(native, Some(0), "ok", |_, _| "Report the result".into()).unwrap();
        s.reconcile_routines(200).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        assert_eq!(pending.kind, "nudge");
        let recovery = s.start_run(&owner.id, "nudge", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, recovery, false, || Ok(())).unwrap();
        s.finish_run(recovery, Some(0), "ok", |_, _| panic!("only one automatic recovery")).unwrap();
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("ended"));
        s.reconcile_routines(300).unwrap();
        s.reconcile_routines(400).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "failed");
        assert_eq!(s.routine(&row.id).unwrap().failures, 1);
    }

    #[test]
    fn m3_settlement_rejected_startup_receipts_do_not_fail_a_later_clean_attempt() {
        for outcome in ["held", "superseded", "stopped_before_start"] {
            let (s, _dir, _row, occurrence, owner, native) = settlement_fixture();
            s.end_run(native, None, outcome).unwrap();
            s.set_state(&owner.id, "idle", None).unwrap();
            s.reconcile_routines(200).unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
            let retry = s.start_run(&owner.id, "resume", "Retry", "guarded", "", None).unwrap();
            s.activate_run(&owner.id, retry, false, || Ok(())).unwrap();
            s.complete_task(occurrence.task_id, Some(&owner.id), "Now complete").unwrap();
            s.finish_run(retry, Some(0), "ok", |_, _| String::new()).unwrap();
            s.reconcile_routines(300).unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded", "{outcome}");
        }
    }

    #[test]
    fn m3_settlement_taskless_child_hold_blocks_parent_acceptance() {
        let (s, dir, _row, occurrence, owner, native) = settlement_fixture();
        let child = s.create_session(NewSession {
            name:"Child conversation".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            parent_id:Some(owner.id.clone()), ..Default::default()
        }).unwrap();
        s.set_state(&child.id, "needs_you", Some("interrupted")).unwrap();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Root report").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.reconcile_routines(200).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        assert!(!s.task(occurrence.task_id).unwrap().reviewed);
    }

    #[test]
    fn m3_settlement_clean_restart_does_not_acknowledge_a_reply_wait() {
        let (s, _dir, _row, occurrence, owner, native) = settlement_fixture();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Reported").unwrap();
        s.set_state(&owner.id, "running", Some("reply")).unwrap();
        s.end_run(native, Some(0), "ok").unwrap();
        s.recover_interrupted().unwrap();
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("reply"));
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
    }

    #[test]
    fn m3_settlement_pause_without_terminal_receipt_notifies_after_commit() {
        use futures_util::FutureExt;
        let (s, _dir, row) = fixture();
        let row = s.patch_routine(&row.id, 1, &json!({"conversation":"continue"}), 100, &ZONE).unwrap();
        let occurrence = s.run_routine_now(&row.id, row.revision, "private", 200).unwrap();
        let candidate = s.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        let owner = s.bind_queued_task(&candidate, |_, _| "Private work".into()).unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let native = s.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.finish_run(native, None, "interrupted", |_, _| String::new()).unwrap();
        while s.wake.notified().now_or_never().is_some() {}
        assert!(s.reconcile_routines(300).unwrap().is_empty());
        assert!(!s.routine(&row.id).unwrap().enabled);
        assert!(s.wake.notified().now_or_never().is_some());
    }

    #[test]
    fn m3_settlement_unread_direct_mail_before_tick_preserves_original_wake_allowance() {
        for used in [9, 10] {
            let (s, _dir, row, occurrence, owner, native) = settlement_fixture();
            s.complete_task(occurrence.task_id, Some(&owner.id), "Reported").unwrap();
            s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
            s.db().execute("INSERT INTO message_budgets(scope,used,allowance) VALUES(?1,?2,10)",
                params![format!("mission:{}", occurrence.task_id), used]).unwrap();
            s.send_mail(Some(row.workspace_id), Some("peer"), Some(&format!("T-{}", occurrence.task_id)),
                "Required clarification", "Read before finalizing").unwrap();
            s.reconcile_routines(300).unwrap();
            assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
            assert!(!s.task(occurrence.task_id).unwrap().reviewed);
            assert_eq!(s.task_message_budget(occurrence.task_id).unwrap()["used"], used);
            assert_eq!(s.queue_mail_wake(&owner.id).unwrap(), used == 9);
            assert_eq!(s.task_message_budget(occurrence.task_id).unwrap()["used"], 10);
            assert_eq!(s.task_message_budget(occurrence.task_id).unwrap()["limit"], 10);
            if used == 10 {
                assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("message_budget"));
                s.reconcile_routines(400).unwrap();
                assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
            } else {
                let pending = s.peek_pending(&owner.id).unwrap().unwrap();
                let reply = s.start_run(&owner.id, "agent_message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                s.activate_run(&owner.id, reply, false, || Ok(())).unwrap();
                assert_eq!(s.unread_mail(&s.session(&owner.id).unwrap(), true).unwrap().len(), 1);
                s.finish_run(reply, Some(0), "ok", |_, _| String::new()).unwrap();
                s.reconcile_routines(400).unwrap();
                assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
                assert_eq!(s.task_message_budget(occurrence.task_id).unwrap()["used"], 10);
            }
        }
    }

    #[test]
    fn m3_settlement_unrelated_historical_mail_and_channel_posts_do_not_block() {
        let (s, dir, row, occurrence, owner, native) = settlement_fixture();
        let old = s.create_tasks(vec![NewTask {
            workspace:dir.path().to_str().unwrap().into(), title:"Historical".into(),
            priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        s.db().execute("UPDATE tasks SET owner_session=?2 WHERE id=?1", params![old.id, owner.id]).unwrap();
        s.send_mail(Some(row.workspace_id), Some("peer"), Some(&format!("T-{}", old.id)),
            "Historical", "Unrelated to the routine").unwrap();
        s.complete_task(old.id, None, "Old result").unwrap();
        s.task_action(old.id, "accept").unwrap();
        s.send_mail(Some(row.workspace_id), Some("peer"), None, "Channel", "Never a direct wake").unwrap();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Routine result").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.reconcile_routines(300).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
        assert_eq!(s.task_message_budget(occurrence.task_id).unwrap()["used"], 0);
    }

    #[test]
    fn m3_settlement_required_child_direct_mail_keeps_its_own_wake_budget() {
        let (s, dir, row, occurrence, owner, native) = settlement_fixture();
        let child = s.create_tasks(vec![NewTask {
            workspace:dir.path().to_str().unwrap().into(), title:"Required child".into(),
            parent_id:Some(occurrence.task_id), priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        let worker = s.create_session(NewSession {
            name:"worker".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            task_id:Some(child.id), ..Default::default()
        }).unwrap();
        s.claim_task(child.id, &worker.id).unwrap();
        let child_run = s.start_run(&worker.id, "start", "Child", "guarded", "", None).unwrap();
        s.complete_task(child.id, Some(&worker.id), "Child report").unwrap();
        s.finish_run(child_run, Some(0), "ok", |_, _| String::new()).unwrap();
        s.complete_task(occurrence.task_id, Some(&owner.id), "Root report").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.send_mail(Some(row.workspace_id), Some("peer"), Some(&format!("T-{}", child.id)),
            "Child clarification", "Read before accepting the tree").unwrap();
        s.reconcile_routines(300).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "open");
        assert_eq!(s.task_message_budget(child.id).unwrap()["used"], 0);
        assert!(s.queue_mail_wake(&worker.id).unwrap());
        assert_eq!(s.task_message_budget(child.id).unwrap()["used"], 1);
        assert_eq!(s.task_message_budget(occurrence.task_id).unwrap()["used"], 0);
        let pending = s.peek_pending(&worker.id).unwrap().unwrap();
        let reply = s.start_run(&worker.id, "agent_message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&worker.id, reply, false, || Ok(())).unwrap();
        assert_eq!(s.unread_mail(&s.session(&worker.id).unwrap(), true).unwrap().len(), 1);
        s.finish_run(reply, Some(0), "ok", |_, _| String::new()).unwrap();
        s.task_action(child.id, "accept").unwrap();
        s.send_mail(Some(row.workspace_id), Some("peer"), Some(&worker.id),
            "Closed child history", "This already-accepted child must not keep the root open").unwrap();
        s.reconcile_routines(400).unwrap();
        assert_eq!(s.routine_run(occurrence.id).unwrap().status, "succeeded");
        assert_eq!(s.task_message_budget(child.id).unwrap()["used"], 1);
    }

    #[test]
    fn m3_occurrence_competing_materializations_create_one_frozen_root() {
        let (s, _dir, row) = fixture();
        let due = decision(&row, 950_000);
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (s, row, due, barrier) = (s.clone(), row.clone(), due.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    s.materialize_routine(&row, &due, 950_000).unwrap()
                })
            })
            .collect();
        barrier.wait();
        let created_receipts: Vec<_> = handles
            .into_iter()
            .filter_map(|h| h.join().unwrap())
            .collect();
        assert_eq!(created_receipts.len(), 1);
        let run = &created_receipts[0];
        assert_eq!(run.scheduled_for, Some(900_000));
        assert_eq!(run.occurrence_key.as_deref(), Some("interval:900000"));
        assert_eq!(run.definition, row.definition());
        assert_eq!(run.definition_revision, 1);
        assert_eq!(run.status, "open");
        let task = s.task(run.task_id).unwrap();
        assert!(task.auto);
        assert_eq!(task.parent_id, None);
        assert_eq!(task.agent_id.as_deref(), Some("coder"));
        assert_eq!(task.priority, "p1");
        assert_eq!(task.title, "Review items");
        assert_eq!(task.brief, "Review the queue");
        assert_eq!(task.done_when.as_deref(), Some("All reviewed"));
        assert_eq!(s.routine(&row.id).unwrap().next_run_at, Some(1_200_000));
        assert!(s.materialize_routines(950_000, &ZONE).unwrap().is_empty());
        let public = s.routine_run(run.id).unwrap().to_json();
        assert_eq!(public["created_at"], "1970-01-01T00:15:50.000Z");
        assert_eq!(public["scheduled_for"], "1970-01-01T00:15:00.000Z");
        assert!(public["completed_at"].is_null());
        assert_eq!(s.routine_runs(&row.id, 1).unwrap()[0].id, run.id);
        assert!(s.routine_runs(&row.id, 0).unwrap().is_empty());
    }

    #[test]
    fn m3_occurrence_manual_retries_survive_edit_and_archive() {
        let (s, _dir, row) = fixture();
        let first = s.run_routine_now(&row.id, 1, "request", 100).unwrap();
        let exact_retry = s.run_routine_now(&row.id, 1, "request", 200).unwrap();
        assert_eq!(first.task_id, exact_retry.task_id);
        assert_eq!(counts(&s).0, 1);
        let different_request = s.run_routine_now(&row.id, 1, "another", 200);
        assert_eq!(different_request.unwrap_err().code, "ROUTINE_BUSY");
        let wrong_original_revision = s.run_routine_now(&row.id, 2, "request", 200);
        assert_eq!(
            wrong_original_revision.unwrap_err().code,
            "REVISION_CHANGED"
        );
        let edited = s
            .patch_routine(&row.id, 1, &json!({"name":"Edited"}), 200, &ZONE)
            .unwrap();
        let archived = s.archive_routine(&row.id, edited.revision, 300).unwrap();
        let before = counts(&s);
        assert_eq!(
            s.run_routine_now(&row.id, 1, "request", 400).unwrap().id,
            first.id
        );
        assert_eq!(
            s.run_routine_now(&row.id, archived.revision, "request", 400)
                .unwrap_err()
                .code,
            "REVISION_CHANGED"
        );
        assert!(s
            .run_routine_now(&row.id, archived.revision, "new", 400)
            .is_err());
        assert_eq!(counts(&s), before);
        assert_eq!(
            s.routine_run(first.id).unwrap().definition["name"],
            "Review"
        );
    }

    #[test]
    fn m3_occurrence_paused_manual_keeps_cadence_and_rejects_invalid_without_writes() {
        let (s, _dir, row) = fixture();
        let paused = s
            .control_routine(&row.id, 1, RoutineControl::Pause, 50, &ZONE)
            .unwrap();
        let before = counts(&s);
        for request in ["", "   ", &"x".repeat(121)] {
            assert_eq!(
                s.run_routine_now(&row.id, paused.revision, request, 100)
                    .unwrap_err()
                    .code,
                "BAD_REQUEST"
            );
        }
        assert_eq!(
            s.run_routine_now(&row.id, 1, "stale", 100)
                .unwrap_err()
                .code,
            "REVISION_CHANGED"
        );
        assert_eq!(counts(&s), before);
        let run = s
            .run_routine_now(&row.id, paused.revision, &"\u{e9}".repeat(120), 100)
            .unwrap();
        assert_eq!(run.scheduled_for, None);
        assert_eq!(run.occurrence_key, None);
        let after = s.routine(&row.id).unwrap();
        assert!(!after.enabled);
        assert_eq!(after.next_slot, paused.next_slot);
        assert_eq!(after.retired_slots, paused.retired_slots);
        assert_eq!(after.revision, paused.revision);
    }

    #[test]
    fn m3_occurrence_competing_manual_requests_and_atomic_rollback() {
        let (s, _dir, row) = fixture();
        let barrier = Arc::new(Barrier::new(3));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (s, id, barrier) = (s.clone(), row.id.clone(), barrier.clone());
                std::thread::spawn(move || {
                    barrier.wait();
                    s.run_routine_now(&id, 1, "same", 100).unwrap()
                })
            })
            .collect();
        barrier.wait();
        let runs: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(runs[0].task_id, runs[1].task_id);
        assert_eq!(counts(&s).0, 1);
        s.db()
            .execute(
                "UPDATE routine_runs SET status='cancelled' WHERE routine_id=?1",
                [&row.id],
            )
            .unwrap();
        s.db().execute_batch("CREATE TRIGGER reject_receipt BEFORE INSERT ON routine_runs BEGIN SELECT RAISE(ABORT,'receipt rejected'); END;").unwrap();
        let before = counts(&s);
        assert!(s
            .materialize_routine(&row, &decision(&row, 300_000), 300_000)
            .is_err());
        assert_eq!(counts(&s), before);
        assert_eq!(s.routine(&row.id).unwrap().next_slot, row.next_slot);
        assert!(s.run_routine_now(&row.id, 1, "rollback", 100).is_err());
        assert_eq!(counts(&s), before);
    }

    #[test]
    fn m3_occurrence_queued_and_waiting_overlap_retires_without_backlog() {
        let (s, dir, row) = fixture();
        let first = s.materialize_routines(300_000, &ZONE).unwrap().remove(0);
        assert!(s.materialize_routines(1_500_000, &ZONE).unwrap().is_empty());
        assert_eq!(
            s.routine(&row.id).unwrap().retired_slots.interval,
            Some(1_500_000)
        );
        s.db()
            .execute(
                "UPDATE tasks SET status='blocked' WHERE id=?1",
                [first.task_id],
            )
            .unwrap();
        let session = s
            .create_session(NewSession {
                name: "Waiting occurrence".into(),
                workspace: dir.path().to_string_lossy().into(),
                origin: "launched",
                tool: "copilot".into(),
                permissions: "guarded".into(),
                task_id: Some(first.task_id),
                agent_id: Some("coder".into()),
                ..Default::default()
            })
            .unwrap();
        s.set_state(&session.id, "idle", Some("questions")).unwrap();
        assert!(s.materialize_routines(1_800_000, &ZONE).unwrap().is_empty());
        assert_eq!(counts(&s).0, 1);
        s.db()
            .execute(
                "UPDATE routine_runs SET status='succeeded' WHERE id=?1",
                [first.id],
            )
            .unwrap();
        assert!(s.materialize_routines(1_700_000, &ZONE).unwrap().is_empty());
        let second = s.materialize_routines(2_100_000, &ZONE).unwrap().remove(0);
        assert_eq!(second.scheduled_for, Some(2_100_000));
        assert_eq!(s.routine_runs(&row.id, 1).unwrap()[0].id, second.id);
    }

    #[test]
    fn m3_occurrence_stale_edit_pause_archive_and_cursor_do_nothing() {
        for action in ["edit", "pause", "archive", "cursor"] {
            let (s, _dir, row) = fixture();
            let due = decision(&row, 300_000);
            match action {
                "edit" => {
                    s.patch_routine(&row.id, 1, &json!({"mission":{"title":"New"}}), 100, &ZONE)
                        .unwrap();
                }
                "pause" => {
                    s.control_routine(&row.id, 1, RoutineControl::Pause, 100, &ZONE)
                        .unwrap();
                }
                "archive" => {
                    s.archive_routine(&row.id, 1, 100).unwrap();
                }
                _ => {
                    s.materialize_routine(&row, &due, 300_000).unwrap();
                }
            }
            let before = counts(&s);
            let cursor = s.routine(&row.id).unwrap().next_slot;
            assert!(s
                .materialize_routine(&row, &due, 300_000)
                .unwrap()
                .is_none());
            assert_eq!(counts(&s), before);
            assert_eq!(s.routine(&row.id).unwrap().next_slot, cursor);
        }
    }

    #[test]
    fn m3_occurrence_bad_agent_and_private_hold_pause_once_but_manual_rolls_back() {
        for guard in ["archived", "missing", "private"] {
            let (s, dir, row) = fixture();
            if guard == "private" {
                let session = s
                    .create_session(NewSession {
                        name: "Routine private".into(),
                        workspace: dir.path().to_string_lossy().into(),
                        origin: "launched",
                        tool: "copilot".into(),
                        permissions: "guarded".into(),
                        agent_id: Some("coder".into()),
                        ..Default::default()
                    })
                    .unwrap();
                s.db()
                    .execute(
                        "UPDATE routines SET conversation='continue',session_id=?2 WHERE id=?1",
                        params![row.id, session.id],
                    )
                    .unwrap();
                s.set_state(&session.id, "stopped", None).unwrap();
            } else if guard == "missing" {
                s.db().pragma_update(None, "foreign_keys", false).unwrap();
                s.db()
                    .execute(
                        "UPDATE routines SET agent_id='missing' WHERE id=?1",
                        [&row.id],
                    )
                    .unwrap();
                s.db().pragma_update(None, "foreign_keys", true).unwrap();
            } else {
                s.db()
                    .execute("UPDATE agents SET archived=1 WHERE id='coder'", [])
                    .unwrap();
            }
            let before = counts(&s);
            assert!(s.run_routine_now(&row.id, 1, "invalid", 100).is_err());
            assert_eq!(counts(&s), before);
            assert!(s.materialize_routines(300_000, &ZONE).unwrap().is_empty());
            let paused = s.routine(&row.id).unwrap();
            assert!(!paused.enabled);
            assert_eq!(paused.revision, 2);
            assert!(paused.paused_reason.is_some());
            let after = counts(&s);
            assert!(s.materialize_routines(600_000, &ZONE).unwrap().is_empty());
            assert_eq!(counts(&s), after);
            assert_eq!(after.0, 0);
            assert_eq!(paused.next_slot, row.next_slot);
        }
    }

    #[test]
    fn m3_occurrence_local_rebase_failure_isolation_and_persistent_watermarks() {
        let (s, dir, interval) = fixture();
        let local = s
            .create_routine(
                &json!({
                    "name":"Local", "workspace":dir.path().to_str().unwrap(), "agent":"coder",
                    "mission":{"title":"Local","brief":"Review","done_when":"Done"},
                    "repeat":{"kind":"weekly","weekdays":[4],"time":"00:05","timezone":"local"}
                }),
                0,
                &ZONE,
            )
            .unwrap();
        let changed = Zone {
            offset: 1,
            identity: "changed",
            unavailable: false,
        };
        assert!(s.materialize_routines(1_000, &changed).unwrap().is_empty());
        let rebased = s.routine(&local.id).unwrap();
        assert_eq!(
            rebased.retired_slots.local.as_deref(),
            Some("1970-01-01T00:05")
        );
        let unavailable = Zone {
            unavailable: true,
            ..ZONE
        };
        let runs = s.materialize_routines(900_000, &unavailable).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].routine_id, interval.id);
        assert!(!s.routine(&local.id).unwrap().enabled);
        s.db()
            .execute("UPDATE routine_runs SET status='cancelled'", [])
            .unwrap();
        let root = s.root.clone();
        drop(s);
        let s = Store::open(&root).unwrap();
        let saved = s.routine(&interval.id).unwrap();
        assert_eq!(saved.retired_slots.interval, Some(900_000));
        assert_eq!(
            s.routine(&local.id).unwrap().retired_slots.local.as_deref(),
            Some("1970-01-01T00:05")
        );
        let utc_repeat =
            json!({"repeat":{"kind":"weekly","weekdays":[4],"time":"00:05","timezone":"UTC"}});
        let utc = s
            .patch_routine(&interval.id, saved.revision, &utc_repeat, 0, &ZONE)
            .unwrap();
        s.materialize_routines(900_000, &ZONE).unwrap();
        s.db()
            .execute("UPDATE routine_runs SET status='cancelled'", [])
            .unwrap();
        let back = s
            .patch_routine(
                &interval.id,
                utc.revision,
                &json!({"repeat":{"kind":"interval","every_minutes":5}}),
                0,
                &ZONE,
            )
            .unwrap();
        assert_eq!(back.next_run_at, Some(1_200_000));
        assert_eq!(back.retired_slots.utc.as_deref(), Some("1970-01-01T00:05"));
        assert_eq!(back.retired_slots.interval, Some(900_000));
        assert!(s.materialize_routines(900_000, &ZONE).unwrap().is_empty());
    }

    // Issue #21: routine scheduling across time zones and downtime.
    // Fixture inputs/expected instants below are the saved comparison
    // set for the Windows run in #27; Linux completes this check.
    // Honest label: zones are injected fakes (fixed UTC-6 for Mexico
    // City, which has had no DST since 2022, and a US-Eastern-style
    // seasonal zone for the fold), so this proves occurrence
    // arithmetic, persistence and exactly-once materialization, not
    // OS zone-database correctness on a real host.

    fn utc_ms(y: i32, m: u8, d: u8, h: u8, min: u8) -> i64 {
        let dt = Date::from_calendar_date(y, time::Month::try_from(m).unwrap(), d)
            .unwrap()
            .with_hms(h, min, 0)
            .unwrap();
        i64::try_from(dt.assume_utc().unix_timestamp_nanos() / 1_000_000).unwrap()
    }

    const MEXICO_CITY: Zone = Zone {
        offset: -6,
        identity: "America/Mexico_City",
        unavailable: false,
    };

    /// Seasonal zone with a repeated fall-back hour (2026-11-01,
    /// 01:00-02:00 occurs at UTC-4 then UTC-5) and a spring gap.
    struct Seasonal;

    impl LocalZone for Seasonal {
        fn local_at(&self, ms: i64) -> Result<PrimitiveDateTime> {
            let dst = ms >= utc_ms(2026, 3, 8, 7, 0) && ms < utc_ms(2026, 11, 1, 6, 0);
            let dt = OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
                .unwrap();
            Ok(PrimitiveDateTime::new(dt.date(), dt.time())
                - Duration::hours(if dst { 4 } else { 5 }))
        }

        fn resolve(&self, local: PrimitiveDateTime) -> Result<Vec<i64>> {
            let mut candidates = Vec::new();
            for offset in [4, 5] {
                let ms = i64::try_from(
                    (local + Duration::hours(offset))
                        .assume_utc()
                        .unix_timestamp_nanos()
                        / 1_000_000,
                )
                .unwrap();
                if self.local_at(ms)? == local {
                    candidates.push(ms);
                }
            }
            Ok(candidates)
        }

        fn stamp(&self, _: Date, _: Date) -> Result<(String, String)> {
            Ok(("Seasonal".into(), "2026".into()))
        }
    }

    fn weekly_routine(
        s: &Store,
        dir: &tempfile::TempDir,
        name: &str,
        weekdays: &[u8],
        at: &str,
        timezone: &str,
        now_ms: i64,
        zone: &dyn LocalZone,
    ) -> routines::RoutineRow {
        s.create_routine(
            &json!({
                "name":name, "workspace":dir.path().to_str().unwrap(), "agent":"coder",
                "mission":{"title":name,"brief":"Scheduled check","done_when":"Done"},
                "repeat":{"kind":"weekly","weekdays":weekdays,"time":at,"timezone":timezone}
            }),
            now_ms,
            zone,
        )
        .unwrap()
    }

    fn scheduling_store() -> (Db, tempfile::TempDir) {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant"))
            .unwrap();
        (s, dir)
    }

    #[test]
    fn m3_occurrence_mexico_city_local_and_utc_weekly_exactly_once_across_restart() {
        let (s, dir) = scheduling_store();
        // Created Sunday 2026-12-13 12:00Z; both routines Mondays 09:00.
        let created = utc_ms(2026, 12, 13, 12, 0);
        let local = weekly_routine(&s, &dir, "Local", &[1], "09:00", "local", created, &MEXICO_CITY);
        let utc = weekly_routine(&s, &dir, "UTC", &[1], "09:00", "UTC", created, &MEXICO_CITY);
        // 09:00 in Mexico City (UTC-6) is 15:00Z; 09:00 UTC is 09:00Z.
        assert_eq!(local.next_run_at, Some(utc_ms(2026, 12, 14, 15, 0)));
        assert_eq!(
            local.next_slot.as_ref().unwrap().key,
            "local:2026-12-14T09:00"
        );
        assert_eq!(utc.next_run_at, Some(utc_ms(2026, 12, 14, 9, 0)));
        assert_eq!(utc.next_slot.as_ref().unwrap().key, "UTC:2026-12-14T09:00");

        // Monday 09:30Z: only the UTC occurrence is due.
        let runs = s
            .materialize_routines(utc_ms(2026, 12, 14, 9, 30), &MEXICO_CITY)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].routine_id, utc.id);
        assert_eq!(runs[0].scheduled_for, Some(utc_ms(2026, 12, 14, 9, 0)));
        assert_eq!(
            runs[0].occurrence_key.as_deref(),
            Some("UTC:2026-12-14T09:00")
        );

        // Monday 15:30Z: the Mexico City occurrence is due.
        let runs = s
            .materialize_routines(utc_ms(2026, 12, 14, 15, 30), &MEXICO_CITY)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].routine_id, local.id);
        assert_eq!(runs[0].scheduled_for, Some(utc_ms(2026, 12, 14, 15, 0)));
        assert_eq!(
            runs[0].occurrence_key.as_deref(),
            Some("local:2026-12-14T09:00")
        );

        // Restart: reopening the database and re-running due selection
        // at the same instant creates no second occurrence or mission.
        let root = s.root.clone();
        drop(s);
        let s = Store::open(&root).unwrap();
        assert!(s
            .materialize_routines(utc_ms(2026, 12, 14, 15, 30), &MEXICO_CITY)
            .unwrap()
            .is_empty());
        assert_eq!(counts(&s).0, 2);
        assert_eq!(counts(&s).1, 2);
        assert_eq!(s.routine_runs(&local.id, 10).unwrap().len(), 1);
        assert_eq!(s.routine_runs(&utc.id, 10).unwrap().len(), 1);
        // Next occurrences are the following Monday at the same instants.
        assert_eq!(
            s.routine(&local.id).unwrap().next_run_at,
            Some(utc_ms(2026, 12, 21, 15, 0))
        );
        assert_eq!(
            s.routine(&utc.id).unwrap().next_run_at,
            Some(utc_ms(2026, 12, 21, 9, 0))
        );
    }

    #[test]
    fn m3_occurrence_weekly_downtime_records_missed_and_fires_latest_only() {
        let (s, dir) = scheduling_store();
        let row = weekly_routine(
            &s,
            &dir,
            "UTC",
            &[1],
            "09:00",
            "UTC",
            utc_ms(2026, 12, 13, 12, 0),
            &MEXICO_CITY,
        );
        // Desk down across the Dec 14, 21 and 28 slots; back Dec 30.
        // Exactly the latest occurrence fires once — no burst replay —
        // and the missed slots are recorded in the retired watermark.
        let runs = s
            .materialize_routines(utc_ms(2026, 12, 30, 12, 0), &MEXICO_CITY)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, Some(utc_ms(2026, 12, 28, 9, 0)));
        assert_eq!(
            runs[0].occurrence_key.as_deref(),
            Some("UTC:2026-12-28T09:00")
        );
        let saved = s.routine(&row.id).unwrap();
        assert_eq!(saved.retired_slots.utc.as_deref(), Some("2026-12-28T09:00"));
        assert_eq!(saved.next_run_at, Some(utc_ms(2027, 1, 4, 9, 0)));

        // Restart after downtime catch-up does not re-fire anything.
        let root = s.root.clone();
        drop(s);
        let s = Store::open(&root).unwrap();
        assert!(s
            .materialize_routines(utc_ms(2026, 12, 30, 12, 0), &MEXICO_CITY)
            .unwrap()
            .is_empty());
        assert_eq!(counts(&s).0, 1);
        assert_eq!(s.routine_runs(&row.id, 10).unwrap().len(), 1);
    }

    #[test]
    fn m3_occurrence_repeated_fall_back_hour_runs_once_at_earlier_fold_across_restart() {
        let (s, dir) = scheduling_store();
        // Sundays 01:30 local; 2026-11-01 01:30 repeats (UTC-4, then UTC-5).
        let row = weekly_routine(
            &s,
            &dir,
            "Fold",
            &[7],
            "01:30",
            "local",
            utc_ms(2026, 10, 31, 12, 0),
            &Seasonal,
        );
        // Earlier fold: 01:30 at UTC-4 is 05:30Z.
        assert_eq!(row.next_run_at, Some(utc_ms(2026, 11, 1, 5, 30)));
        assert_eq!(
            row.next_slot.as_ref().unwrap().key,
            "local:2026-11-01T01:30"
        );

        let runs = s
            .materialize_routines(utc_ms(2026, 11, 1, 5, 45), &Seasonal)
            .unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].scheduled_for, Some(utc_ms(2026, 11, 1, 5, 30)));
        assert_eq!(
            runs[0].occurrence_key.as_deref(),
            Some("local:2026-11-01T01:30")
        );
        // Following Sunday is unambiguous standard time: 01:30 at UTC-5.
        assert_eq!(
            s.routine(&row.id).unwrap().next_run_at,
            Some(utc_ms(2026, 11, 8, 6, 30))
        );

        // Restart, then due selection during and after the repeated
        // hour (06:45Z is 01:45 at UTC-5) creates no second occurrence.
        let root = s.root.clone();
        drop(s);
        let s = Store::open(&root).unwrap();
        for now in [utc_ms(2026, 11, 1, 6, 45), utc_ms(2026, 11, 1, 7, 30)] {
            assert!(s.materialize_routines(now, &Seasonal).unwrap().is_empty());
        }
        assert_eq!(counts(&s).0, 1);
        assert_eq!(s.routine_runs(&row.id, 10).unwrap().len(), 1);

        // One-open rule: with that mission still open, the next due
        // slot creates no second open occurrence; it is retired
        // without backlog and the cursor advances a week.
        assert!(s
            .materialize_routines(utc_ms(2026, 11, 8, 7, 0), &Seasonal)
            .unwrap()
            .is_empty());
        let saved = s.routine(&row.id).unwrap();
        assert_eq!(
            saved.retired_slots.local.as_deref(),
            Some("2026-11-08T01:30")
        );
        assert_eq!(saved.next_run_at, Some(utc_ms(2026, 11, 15, 6, 30)));
        assert_eq!(s.routine_runs(&row.id, 10).unwrap().len(), 1);
    }

    /// #91: a partial task counts as finished only while it is accepted. A
    /// reopened task that finished again is not accepted by its stale verdict.
    #[test]
    fn partial_mission_completes_only_while_accepted() {
        let (s, _dir, _, occurrence, owner, native) = settlement_fixture();
        let task = occurrence.task_id;
        s.complete_task(task, Some(&owner.id), "Partial work").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.db().execute("UPDATE tasks SET outcome='partial' WHERE id=?1", [task]).unwrap();
        let completes = |s: &Store| matches!(
            mission_completion_in(&s.db(), task, false).unwrap(), Some(OccurrenceDecision::AutomaticSuccess));
        assert!(!completes(&s), "an unaccepted partial task is not finished");
        s.record_mission_verdict(task, "Ada", "operator", &json!([]), "achieved", 300).unwrap();
        assert!(completes(&s), "accepted: the occurrence completes");
        // Reopened and finished again: unreviewed, with the stale achieved verdict still latest.
        s.db().execute("UPDATE tasks SET reviewed=0 WHERE id=?1", [task]).unwrap();
        assert!(!completes(&s), "a stale achieved verdict does not accept the new attempt");
        s.record_mission_verdict(task, "Grace", "operator", &json!([]), "achieved", 400).unwrap();
        assert!(completes(&s), "a fresh verdict accepts it again");
    }

    /// #111: a report stores its text on the reporting session's own live attempt. After a handoff another
    /// session claims and reports the task; the first session's run settling late must not take that report,
    /// and each attempt keeps only its own text.
    #[test]
    fn a_report_lands_on_the_reporting_sessions_attempt_even_if_an_old_run_settles_late() {
        let (s, _dir, _, occurrence, owner, native) = settlement_fixture();
        let task = occurrence.task_id;
        s.handoff_task(task, Some(&owner.id), "Handing over", "Carry on").unwrap();
        // A second session with its own live run claims the task and opens the next attempt.
        let other = "other-session";
        let run_b = {
            let c = s.db();
            c.execute_batch("CREATE TEMP TABLE sx AS SELECT * FROM sessions WHERE id=(SELECT session_id FROM runs ORDER BY id DESC LIMIT 1);
                CREATE TEMP TABLE rx AS SELECT * FROM runs ORDER BY id DESC LIMIT 1;").unwrap();
            c.execute("UPDATE sx SET id=?1, name=?1", [other]).unwrap();
            c.execute("INSERT INTO sessions SELECT * FROM sx", []).unwrap();
            c.execute("UPDATE rx SET id=NULL, session_id=?1, ended_at=NULL, outcome=NULL", [other]).unwrap();
            c.execute("INSERT INTO runs SELECT * FROM rx", []).unwrap();
            c.execute_batch("DROP TABLE sx; DROP TABLE rx;").unwrap();
            let run: i64 = c.query_row("SELECT id FROM runs WHERE session_id=?1", [other], |r| r.get(0)).unwrap();
            c.execute("UPDATE tasks SET status='active', owner_session=?2 WHERE id=?1", params![task, other]).unwrap();
            Store::open_task_attempt_in(&c, task, Some(run), now_ms()).unwrap();
            run
        };
        let report = "Second session line one.\nSecond session line two.";
        s.complete_task(task, Some(other), report).unwrap();
        // The first session's run now settles, late.
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        s.finish_run(run_b, Some(0), "ok", |_, _| String::new()).unwrap();
        let listed = s.task_attempts(task).unwrap();
        let attempts = listed["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert!(attempts[0]["result"].is_null(), "the old run never takes another session's report: {listed}");
        assert_eq!(attempts[1]["result"], report, "the reporting session's attempt returns its two-line result");
        assert_eq!(attempts[1]["status"], "succeeded");
    }

    /// Slice 3.3: mission completion reads attempts. An open attempt
    /// keeps a finished task unfinished, and a failed native run that a
    /// later attempt has superseded is not a mission failure while the
    /// retry runs — but it is one while no retry exists.
    #[test]
    fn mission_completion_reads_attempts() {
        let (s, _dir, _, occurrence, owner, native) = settlement_fixture();
        let task = occurrence.task_id;
        s.complete_task(task, Some(&owner.id), "Reviewed").unwrap();
        s.finish_run(native, Some(0), "ok", |_, _| String::new()).unwrap();
        assert!(
            matches!(mission_completion_in(&s.db(), task, false).unwrap(), Some(OccurrenceDecision::AutomaticSuccess)),
            "a settled task with no open attempt completes"
        );
        Store::open_task_attempt_in(&s.db(), task, None, 200).unwrap();
        assert!(
            mission_completion_in(&s.db(), task, false).unwrap().is_none(),
            "an open attempt blocks completion"
        );
        Store::close_task_attempt_in(&s.db(), task, 210, None, None, "succeeded").unwrap();
        assert!(
            matches!(mission_completion_in(&s.db(), task, false).unwrap(), Some(OccurrenceDecision::AutomaticSuccess)),
            "closing the attempt unblocks completion"
        );

        let (s, _dir, _, occurrence, owner, native) = settlement_fixture();
        let task = occurrence.task_id;
        s.finish_run(native, Some(2), "failed", |_, _| String::new()).unwrap();
        assert!(
            matches!(mission_completion_in(&s.db(), task, false).unwrap(), Some(OccurrenceDecision::Failure { .. })),
            "a failed run with no retry is a mission failure"
        );
        s.queue_operator_resume(&owner.id, "Retry", "Retry").unwrap();
        let pending = s.peek_pending(&owner.id).unwrap().unwrap();
        let retry = s.start_run(&owner.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        s.activate_run(&owner.id, retry, false, || Ok(())).unwrap();
        assert_eq!(Store::task_attempt_count_in(&s.db(), task).unwrap(), 2);
        assert!(
            mission_completion_in(&s.db(), task, false).unwrap().is_none(),
            "a superseded failure is not a mission failure while the retry runs"
        );
        s.complete_task(task, Some(&owner.id), "Reviewed after retry").unwrap();
        s.finish_run(retry, Some(0), "ok", |_, _| String::new()).unwrap();
        assert!(
            matches!(mission_completion_in(&s.db(), task, false).unwrap(), Some(OccurrenceDecision::AutomaticSuccess)),
            "the retry's success completes the mission"
        );
    }
}
