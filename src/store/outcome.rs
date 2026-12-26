//! #91: the authoritative acceptance and attempts projection for a task.
//!
//! "Accepted" means a person or an explicitly delegated evaluator accepted
//! the outcome; an agent finishing its process is not acceptance. The rule
//! is a projection over existing state (status, reviewed flag, declared
//! criteria, `mission_verdicts`); `task_acceptances` only remembers WHAT was
//! accepted so a reopen or a new attempt never overwrites it.
//!
//! `task_json` carries a compact `acceptance` (no attempt or history lists,
//! so desk polls stay small); the full attempts and history are read from
//! `GET /api/tasks/{id}/attempts`.
use super::*;

/// One remembered acceptance of a task's outcome.
struct AcceptanceRow {
    accepted_by: Option<String>,
    accepted_at: Option<i64>,
    result: Option<String>,
    outcome: Option<String>,
    verdict_id: Option<String>,
    reopened_at: Option<i64>,
    /// Why the acceptance ended: reopened | not_achieved | reaccepted.
    ended_reason: Option<String>,
    /// Snapshotted from an acceptance that predates `task_acceptances`.
    legacy: bool,
    /// The operator's direction when an explicit reopen ended this acceptance.
    /// Stored empty reads back as None.
    reopen_direction: Option<String>,
}

impl AcceptanceRow {
    fn outcome_json(&self) -> Value {
        json!({"result":self.result,"outcome":self.outcome,"verdict_id":self.verdict_id,
            "accepted_by":self.accepted_by,"accepted_at":self.accepted_at.map(rfc3339),
            "reopened_at":self.reopened_at.map(rfc3339),"ended_reason":self.ended_reason,
            "legacy":self.legacy,"reopen_direction":self.reopen_direction})
    }
}

fn attempt_json(a: &TaskAttemptRow) -> Value {
    json!({"id":a.id,"task_id":a.task_id,"attempt_no":a.attempt_no,"run_id":a.run_id,
        "status":a.status,"started_at":rfc3339(a.started_at),"ended_at":a.ended_at.map(rfc3339),
        "result":a.result,"error":a.error})
}

/// The attempt without long text, for the desk payload.
fn attempt_summary_json(a: &TaskAttemptRow) -> Value {
    json!({"id":a.id,"attempt_no":a.attempt_no,"run_id":a.run_id,"status":a.status,
        "started_at":rfc3339(a.started_at),"ended_at":a.ended_at.map(rfc3339),
        "result":a.result.as_deref().map(|t| clip(t, 240)),"error":a.error.as_deref().map(|t| clip(t, 240))})
}

impl Store {
    /// The accepted rule shared by the overview, the item conversation and
    /// the Inbox: done and reviewed; when criteria are declared, the latest
    /// verdict must also be achieved. A reviewed legacy row with no verdict
    /// and no criteria counts as accepted. A finished agent run alone never does.
    pub(crate) fn task_is_accepted_with(t: &TaskRow, latest: Option<&MissionVerdictRow>) -> bool {
        if t.status != "done" || !t.reviewed {
            return false;
        }
        // Same test as the overview's `declaresCriteria`: any declared criteria,
        // including those generated for a workflow step.
        if !t.criteria.as_ref().and_then(Value::as_array).is_some_and(|rows| !rows.is_empty()) {
            return true;
        }
        latest.is_some_and(|v| v.verdict == "achieved")
    }

    pub(crate) fn task_is_accepted_in(c: &Connection, t: &TaskRow) -> Result<bool> {
        Ok(Self::task_is_accepted_with(t, Self::latest_mission_verdict_in(c, t.id)?.as_ref()))
    }

    /// Remember the outcome being accepted. `by` is the evaluator for a
    /// verdict, "operator" for a person's accept, and "routine" / "workflow"
    /// for automatic acceptance. `link_verdict` links the latest verdict
    /// (the one recorded for this acceptance) as `verdict_id`.
    pub(crate) fn record_acceptance_in(c: &Connection, t: &TaskRow, by: &str, link_verdict: bool, now: i64) -> Result<()> {
        let verdict = if link_verdict { Self::latest_mission_verdict_in(c, t.id)? } else { None };
        // At most one open acceptance per task (also a unique index).
        Self::close_open_acceptance_in(c, t.id, now, "reaccepted")?;
        c.execute(
            "INSERT INTO task_acceptances(task_id,accepted_by,accepted_at,result,outcome,verdict_id) VALUES(?1,?2,?3,?4,?5,?6)",
            params![t.id, by, now, t.result, t.outcome, verdict.map(|v| v.id)],
        )?;
        Ok(())
    }

    pub(crate) fn has_open_acceptance_in(c: &Connection, task: i64) -> Result<bool> {
        Ok(c.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_acceptances WHERE task_id=?1 AND reopened_at IS NULL)",
            [task],
            |r| r.get(0),
        )?)
    }

    /// Migration: snapshot every legacy acceptance once, so reads never have to
    /// write. A task that already has an open row, or is not accepted, is
    /// skipped, so running this again changes nothing.
    pub(crate) fn snapshot_legacy_acceptances_in(c: &Connection) -> Result<()> {
        let done: Vec<i64> = {
            let mut st = c.prepare("SELECT id FROM tasks WHERE status='done' AND reviewed=1 ORDER BY id")?;
            let ids = st.query_map([], |r| r.get(0))?.collect::<std::result::Result<Vec<i64>, _>>()?;
            ids
        };
        for task in done {
            Self::snapshot_legacy_acceptance_in(c, task)?;
        }
        Ok(())
    }

    /// An acceptance that predates `task_acceptances` has no row, and the next
    /// transition (reassign clears `result`, a new attempt overwrites it)
    /// would lose its outcome. Snapshot it from the CURRENT task row before
    /// any transition that ends or replaces acceptance. Only existing evidence is used:
    /// `accepted_by` and `accepted_at` are the latest verdict's evaluator and
    /// time (NULL when there is no verdict), the same values the read fallback
    /// shows, and the row is flagged `legacy`. The migration snapshots these
    /// first, so this lazy call is normally a no-op.
    pub(crate) fn snapshot_legacy_acceptance_in(c: &Connection, task: i64) -> Result<()> {
        if Self::has_open_acceptance_in(c, task)? {
            return Ok(());
        }
        let t = Self::task_in(c, task)?;
        let latest = Self::latest_mission_verdict_in(c, task)?;
        if !Self::task_is_accepted_with(&t, latest.as_ref()) {
            return Ok(());
        }
        c.execute(
            "INSERT INTO task_acceptances(task_id,accepted_by,accepted_at,result,outcome,verdict_id,legacy) VALUES(?1,?2,?3,?4,?5,?6,1)",
            params![
                task,
                latest.as_ref().map(|v| v.evaluator.clone()),
                latest.as_ref().map(|v| v.decided_at),
                t.result,
                t.outcome,
                latest.map(|v| v.id)
            ],
        )?;
        Ok(())
    }

    /// End the task's current acceptance, snapshotting a legacy one first
    /// (call before the task row changes). `reason` is reopened | cancelled
    /// | not_achieved | reaccepted.
    pub(crate) fn end_acceptance_in(c: &Connection, task: i64, now: i64, reason: &str) -> Result<()> {
        Self::snapshot_legacy_acceptance_in(c, task)?;
        Self::close_open_acceptance_in(c, task, now, reason)
    }

    /// Stamp the open row ended without snapshotting.
    pub(crate) fn close_open_acceptance_in(c: &Connection, task: i64, now: i64, reason: &str) -> Result<()> {
        c.execute(
            "UPDATE task_acceptances SET reopened_at=?2,ended_reason=?3 WHERE task_id=?1 AND reopened_at IS NULL",
            params![task, now, reason],
        )?;
        Ok(())
    }

    /// A reopen (or reassign, or an owner follow-up) ends the current acceptance.
    pub(crate) fn mark_acceptance_reopened_in(c: &Connection, task: i64, now: i64) -> Result<()> {
        Self::end_acceptance_in(c, task, now, "reopened")
    }

    /// End the open acceptance as an explicit reopen and store the operator's
    /// direction on that exact row (selected by id, in the caller's transaction,
    /// so no other row can be touched). Nothing open means nothing is ended and
    /// nothing is written. No text is stored as '' so an explicit reopen stays
    /// distinguishable from a reassign or follow-up, which store NULL.
    pub(crate) fn reopen_acceptance_with_direction_in(c: &Connection, task: i64, now: i64, direction: Option<&str>) -> Result<()> {
        Self::snapshot_legacy_acceptance_in(c, task)?;
        let open: Option<i64> = c.query_row(
            "SELECT id FROM task_acceptances WHERE task_id=?1 AND reopened_at IS NULL", [task], |r| r.get(0)).optional()?;
        if let Some(id) = open {
            c.execute(
                "UPDATE task_acceptances SET reopened_at=?2,ended_reason='reopened',reopen_direction=?3 WHERE id=?1",
                params![id, now, direction.unwrap_or("")],
            )?;
        }
        Ok(())
    }

    const ACCEPTANCE_COLS: &'static str = "accepted_by,accepted_at,result,outcome,verdict_id,reopened_at,ended_reason,legacy,reopen_direction";

    fn acceptance_row(r: &rusqlite::Row) -> rusqlite::Result<AcceptanceRow> {
        Ok(AcceptanceRow {
            accepted_by: r.get(0)?,
            accepted_at: r.get(1)?,
            result: r.get(2)?,
            outcome: r.get(3)?,
            verdict_id: r.get(4)?,
            reopened_at: r.get(5)?,
            ended_reason: r.get(6)?,
            legacy: r.get::<_, i64>(7)? != 0,
            reopen_direction: r.get::<_, Option<String>>(8)?.filter(|d| !d.is_empty()),
        })
    }

    fn task_acceptances_in(c: &Connection, task: i64) -> Result<Vec<AcceptanceRow>> {
        let mut st = c.prepare(&format!(
            "SELECT {} FROM task_acceptances WHERE task_id=?1 ORDER BY id", Self::ACCEPTANCE_COLS))?;
        let rows = st
            .query_map([task], Self::acceptance_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The open acceptance (`open`) or the newest ended one, without loading history.
    fn one_acceptance_in(c: &Connection, task: i64, open: bool) -> Result<Option<AcceptanceRow>> {
        let filter = if open { "reopened_at IS NULL" } else { "reopened_at IS NOT NULL" };
        Ok(c.query_row(
            &format!("SELECT {} FROM task_acceptances WHERE task_id=?1 AND {filter} ORDER BY id DESC LIMIT 1", Self::ACCEPTANCE_COLS),
            [task],
            Self::acceptance_row,
        ).optional()?)
    }

    fn history_json(history: &[AcceptanceRow], accepted: bool) -> Vec<Value> {
        let current = history.iter().rposition(|h| h.reopened_at.is_none());
        history
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let mut v = h.outcome_json();
                v["current"] = json!(accepted && Some(i) == current);
                v
            })
            .collect()
    }

    /// Every attempt and every remembered acceptance of a task, oldest
    /// first. 404 when the task is unknown.
    pub fn task_attempts(&self, id: i64) -> Result<Value> {
        let c = self.db();
        let t = Self::task_in(&c, id)?;
        let attempts = Self::task_attempts_in(&c, id)?;
        let accepted = Self::task_is_accepted_in(&c, &t)?;
        let history = Self::task_acceptances_in(&c, id)?;
        Ok(json!({"task_id":id,"attempt_count":attempts.len(),
            "attempts":attempts.iter().map(attempt_json).collect::<Vec<_>>(),
            "latest_attempt":attempts.last().map(attempt_json),
            "history":Self::history_json(&history, accepted)}))
    }

    /// The compact acceptance projection attached to `task_json` as
    /// `acceptance`. `latest` is the latest verdict the caller already read.
    pub(crate) fn task_acceptance_in(c: &Connection, t: &TaskRow, latest: Option<&MissionVerdictRow>) -> Result<Value> {
        let accepted = Self::task_is_accepted_with(t, latest);
        // Compact: a COUNT and at most two rows, never the whole history.
        let history_count: i64 = c.query_row("SELECT COUNT(*) FROM task_acceptances WHERE task_id=?1", [t.id], |r| r.get(0))?;
        let current = if accepted { Self::one_acceptance_in(c, t.id, true)? } else { None };
        let earlier = if accepted { None } else { Self::one_acceptance_in(c, t.id, false)? };
        let attempt_count = Self::task_attempt_count_in(c, t.id)?;
        let latest_attempt = Self::latest_task_attempt_in(c, t.id)?;
        // The current acceptance is the newest one that was never ended.
        // A legacy accepted row has no remembered outcome: fall back to the
        // live result, which a reviewed task can no longer change.
        let (accepted_by, accepted_at, accepted_outcome) = match (accepted, &current) {
            (false, _) => (None, None, Value::Null),
            (true, Some(h)) => (h.accepted_by.clone(), h.accepted_at.map(rfc3339), h.outcome_json()),
            (true, None) => (
                latest.map(|v| v.evaluator.clone()),
                latest.map(|v| rfc3339(v.decided_at)),
                json!({"result":t.result,"outcome":t.outcome,"verdict_id":latest.map(|v| v.id.clone()),
                    "accepted_by":latest.map(|v| v.evaluator.clone()),
                    "accepted_at":latest.map(|v| rfc3339(v.decided_at)),
                    "reopened_at":Value::Null,"ended_reason":Value::Null,"legacy":true,"reopen_direction":Value::Null}),
            ),
        };
        Ok(json!({
            "accepted": accepted,
            "accepted_by": accepted_by,
            "accepted_at": accepted_at,
            "accepted_outcome": accepted_outcome,
            "latest_verdict": latest.map(|v| v.to_json()),
            // Not accepted now, but an outcome was accepted before and the
            // acceptance has ended (see ended_reason on the earlier outcome:
            // reopened, or withdrawn by a not_achieved verdict).
            "reopened": !accepted && earlier.is_some(),
            "earlier_accepted_outcome": earlier.as_ref().map(AcceptanceRow::outcome_json),
            "attempt_count": attempt_count,
            "latest_attempt": latest_attempt.as_ref().map(attempt_summary_json),
            "history_count": history_count,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    fn task(s: &Store, dir: &std::path::Path, title: &str, criteria: bool) -> i64 {
        s.create_tasks(vec![NewTask {
            workspace: dir.to_string_lossy().to_string(),
            title: title.into(),
            priority: "p2".into(),
            auto: true,
            created_by: "operator".into(),
            criteria: criteria.then(|| json!([{"id":"done_when","text":"Verified"}])),
            ..Default::default()
        }])
        .unwrap()[0]
            .id
    }

    fn acceptance(s: &Store, id: i64) -> Value {
        s.task_json(&s.task(id).unwrap()).unwrap()["acceptance"].clone()
    }

    fn history(s: &Store, id: i64) -> Vec<Value> {
        s.task_attempts(id).unwrap()["history"].as_array().unwrap().clone()
    }

    fn verdict(s: &Store, id: i64, by: &str) {
        let a = s
            .save_artifact(s.task(id).unwrap().workspace_id, Some(id), None, "spec.json", "report",
                "application/json", br#"{"tests": 1}"#, "tester")
            .unwrap();
        let per = json!([{"criterion_id":"done_when","result":"achieved",
            "evidence":[{"artifact_id":a.id,"version":a.version_no.to_string()}]}]);
        s.record_mission_verdict(id, by, "operator", &per, "achieved", now_ms()).unwrap();
    }

    #[test]
    fn agent_completion_alone_is_not_acceptance() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Plain", false);
        let before = acceptance(&s, id);
        assert_eq!(before["accepted"], false);
        assert_eq!(before["attempt_count"], 0);
        assert!(before["latest_attempt"].is_null());
        s.complete_task(id, None, "Finished").unwrap();
        let done = acceptance(&s, id);
        assert_eq!(done["accepted"], false, "done but not reviewed");
        assert!(done["accepted_outcome"].is_null());
        assert_eq!(done["reopened"], false);
    }

    #[test]
    fn accept_without_criteria_remembers_the_outcome_and_links_the_legacy_verdict() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Plain", false);
        s.complete_task(id, None, "First result").unwrap();
        s.task_action(id, "accept").unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], true);
        assert_eq!(a["accepted_by"], "operator");
        assert!(a["accepted_at"].is_string());
        assert_eq!(a["accepted_outcome"]["result"], "First result");
        assert_eq!(a["history_count"], 1);
        assert_eq!(a["accepted_outcome"]["verdict_id"], a["latest_verdict"]["id"], "the just-recorded legacy verdict is linked");
        let h = history(&s, id);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0]["current"], true);
        assert_eq!(a["reopened"], false);
        // Existing fields are untouched by the additive projection.
        let json = s.task_json(&s.task(id).unwrap()).unwrap();
        assert_eq!(json["result"], "First result");
        assert_eq!(json["reviewed"], true);
    }

    #[test]
    fn criteria_need_an_achieved_latest_verdict() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Criteria", true);
        s.complete_task(id, None, "Built it").unwrap();
        // Done and even reviewed is not enough while criteria have no achieved verdict.
        assert_eq!(acceptance(&s, id)["accepted"], false);
        s.db().execute("UPDATE tasks SET reviewed=1 WHERE id=?1", [id]).unwrap();
        let reviewed_only = acceptance(&s, id);
        assert_eq!(reviewed_only["accepted"], false);
        assert!(reviewed_only["latest_verdict"].is_null());
        s.db().execute("UPDATE tasks SET reviewed=0 WHERE id=?1", [id]).unwrap();
        assert_eq!(s.task_action(id, "accept").unwrap_err().code, "EVIDENCE_REQUIRED");
        verdict(&s, id, "Ada");
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], true);
        assert_eq!(a["accepted_by"], "Ada");
        assert_eq!(a["latest_verdict"]["verdict"], "achieved");
        assert_eq!(a["accepted_outcome"]["result"], "Built it");
        assert_eq!(a["accepted_outcome"]["verdict_id"], a["latest_verdict"]["id"]);
    }

    #[test]
    fn legacy_reviewed_row_without_verdict_or_criteria_is_accepted() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Legacy", false);
        s.complete_task(id, None, "Old result").unwrap();
        s.db().execute("UPDATE tasks SET reviewed=1 WHERE id=?1", [id]).unwrap();
        assert!(s.mission_verdicts(id).unwrap().is_empty());
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], true);
        assert!(a["accepted_by"].is_null());
        assert_eq!(a["accepted_outcome"]["result"], "Old result");
        assert_eq!(a["history_count"], 0);
    }

    #[test]
    fn reopen_keeps_history_and_the_earlier_outcome_then_reaccept_replaces_current() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Plain", false);
        s.complete_task(id, None, "Version one").unwrap();
        s.task_action(id, "accept").unwrap();
        let verdicts_before = s.mission_verdicts(id).unwrap().len();

        s.task_action_with_review(id, "reopen", None, |_| SessionClose::Keep).unwrap();
        let reopened = acceptance(&s, id);
        assert_eq!(reopened["accepted"], false);
        assert_eq!(reopened["reopened"], true);
        assert!(reopened["accepted_outcome"].is_null());
        assert_eq!(reopened["earlier_accepted_outcome"]["result"], "Version one");
        assert_eq!(reopened["earlier_accepted_outcome"]["ended_reason"], "reopened");
        assert!(reopened["earlier_accepted_outcome"]["reopened_at"].is_string());
        assert_eq!(s.mission_verdicts(id).unwrap().len(), verdicts_before, "verdict history is kept");
        assert_eq!(reopened["latest_verdict"]["verdict"], "achieved", "history, not a current acceptance");

        // A new attempt finishing is not acceptance, and the old outcome survives it.
        s.complete_task(id, None, "Version two").unwrap();
        let second_done = acceptance(&s, id);
        assert_eq!(second_done["accepted"], false);
        assert_eq!(second_done["earlier_accepted_outcome"]["result"], "Version one");

        s.task_action(id, "accept").unwrap();
        let again = acceptance(&s, id);
        assert_eq!(again["accepted"], true);
        assert_eq!(again["reopened"], false);
        assert_eq!(again["accepted_outcome"]["result"], "Version two");
        let h = history(&s, id);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0]["result"], "Version one");
        assert_eq!(h[0]["current"], false);
        assert!(h[0]["reopened_at"].is_string());
        assert_eq!(h[1]["result"], "Version two");
        assert_eq!(h[1]["current"], true);
    }

    #[test]
    fn reopened_criteria_task_needs_a_fresh_verdict() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Criteria", true);
        s.complete_task(id, None, "One").unwrap();
        verdict(&s, id, "Ada");
        s.task_action_with_review(id, "reopen", None, |_| SessionClose::Keep).unwrap();
        s.complete_task(id, None, "Two").unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false, "the old achieved verdict does not accept the new attempt");
        assert_eq!(a["reopened"], true);
        assert_eq!(a["earlier_accepted_outcome"]["result"], "One");
        verdict(&s, id, "Grace");
        let b = acceptance(&s, id);
        assert_eq!(b["accepted"], true);
        assert_eq!(b["accepted_by"], "Grace");
        assert_eq!(b["accepted_outcome"]["result"], "Two");
        assert_eq!(b["history_count"], 2);
        assert_eq!(s.mission_verdicts(id).unwrap().len(), 2);
    }

    #[test]
    fn not_achieved_after_acceptance_keeps_the_earlier_outcome() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Criteria", true);
        s.complete_task(id, None, "Shipped").unwrap();
        verdict(&s, id, "Ada");
        assert_eq!(acceptance(&s, id)["accepted"], true);
        s.record_mission_verdict(id, "Grace", "operator",
            &json!([{"criterion_id":"done_when","result":"not_achieved"}]), "not_achieved", now_ms()).unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false);
        assert_eq!(a["latest_verdict"]["verdict"], "not_achieved");
        assert_eq!(a["reopened"], true, "the acceptance was withdrawn, not forgotten");
        assert_eq!(a["earlier_accepted_outcome"]["result"], "Shipped");
        assert_eq!(a["earlier_accepted_outcome"]["accepted_by"], "Ada");
        assert_eq!(a["earlier_accepted_outcome"]["ended_reason"], "not_achieved");
        assert_eq!(s.mission_verdicts(id).unwrap().len(), 2);
        // A later achieved verdict accepts again; both acceptances stay in history.
        verdict(&s, id, "Linus");
        let b = acceptance(&s, id);
        assert_eq!(b["accepted"], true);
        assert_eq!(b["accepted_by"], "Linus");
        assert_eq!(history(&s, id).len(), 2);
    }

    #[test]
    fn automatic_acceptance_is_attributed_and_a_new_verdict_adds_a_row() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Auto", false);
        s.complete_task(id, None, "Routine output").unwrap();
        s.tx(|c| Store::accept_task_by_in(c, &Store::task_in(c, id)?, now_ms(), "routine", false)).unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], true);
        assert_eq!(a["accepted_by"], "routine");
        assert!(a["accepted_outcome"]["verdict_id"].is_null());

        // Re-recording an achieved verdict on the accepted task: a new row
        // supersedes the old one, so the snapshot always names the verdict
        // that accepted it; the earlier row stays in history.
        s.record_mission_verdict(id, "Ada", "operator", &json!([]), "achieved", now_ms()).unwrap();
        let b = acceptance(&s, id);
        assert_eq!(b["accepted_by"], "Ada");
        assert_eq!(b["accepted_outcome"]["verdict_id"], b["latest_verdict"]["id"]);
        let h = history(&s, id);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0]["accepted_by"], "routine");
        assert_eq!(h[0]["ended_reason"], "reaccepted");
        assert_eq!(h[1]["current"], true);
    }

    #[test]
    fn desk_payload_is_compact_and_full_lists_live_on_the_attempts_read() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Retry", false);
        let long = "x".repeat(5000);
        {
            let db = s.db();
            Store::open_task_attempt_in(&db, id, None, 10).unwrap();
            Store::close_task_attempt_in(&db, id, 20, Some(&long), Some(&long), "failed").unwrap();
            Store::open_task_attempt_in(&db, id, None, 30).unwrap();
            Store::close_task_attempt_in(&db, id, 40, Some(&long), None, "succeeded").unwrap();
        }
        let a = acceptance(&s, id);
        assert!(a.get("attempts").is_none() && a.get("history").is_none(), "no full lists on the desk payload");
        assert_eq!(a["attempt_count"], 2);
        assert_eq!(a["history_count"], 0);
        assert_eq!(a["latest_attempt"]["attempt_no"], 2);
        assert!(a["latest_attempt"]["result"].as_str().unwrap().chars().count() <= 240, "latest attempt text is clipped");
        assert_eq!(a["accepted"], false, "a succeeded attempt is not acceptance");
        let full = s.task_attempts(id).unwrap();
        assert_eq!(full["attempts"][0]["error"].as_str().unwrap().len(), 5000);
    }

    #[test]
    fn attempts_are_listed_oldest_first_with_the_latest() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Retry", false);
        assert_eq!(s.task_attempts(id).unwrap()["attempts"], json!([]));
        {
            let db = s.db();
            assert_eq!(Store::open_task_attempt_in(&db, id, None, 10).unwrap(), 1);
            assert!(Store::close_task_attempt_in(&db, id, 20, None, Some("timed out"), "failed").unwrap());
            assert_eq!(Store::open_task_attempt_in(&db, id, None, 30).unwrap(), 2);
        }
        let listed = s.task_attempts(id).unwrap();
        let attempts = listed["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!((attempts[0]["attempt_no"].as_i64(), attempts[0]["status"].as_str(), attempts[0]["error"].as_str()),
            (Some(1), Some("failed"), Some("timed out")));
        assert_eq!(listed["latest_attempt"]["attempt_no"], 2);
        assert_eq!(listed["latest_attempt"]["status"], "running");
        assert!(listed["latest_attempt"]["ended_at"].is_null());
        let a = acceptance(&s, id);
        assert_eq!(a["attempt_count"], 2);
        assert_eq!(a["latest_attempt"]["status"], "running");
        assert_eq!(a["accepted"], false);
        assert_eq!(s.task_attempts(99999).unwrap_err().status, 404);
    }

    /// A reviewed, done row from before `task_acceptances` existed: no row.
    fn legacy_accepted(s: &Store, d: &std::path::Path, result: &str) -> i64 {
        let id = task(s, d, "Legacy", false);
        s.complete_task(id, None, result).unwrap();
        s.db().execute("UPDATE tasks SET reviewed=1 WHERE id=?1", [id]).unwrap();
        assert!(history(s, id).is_empty());
        id
    }

    fn assert_legacy_earlier(a: &Value, result: &str, reason: &str) {
        let e = &a["earlier_accepted_outcome"];
        assert_eq!(e["result"], result);
        assert_eq!(e["legacy"], true);
        assert!(e["accepted_by"].is_null(), "no evidence of who: not invented");
        assert_eq!(e["ended_reason"], reason);
        assert_eq!(a["reopened"], true);
    }

    #[test]
    fn legacy_accepted_row_keeps_its_outcome_through_reopen_and_a_new_attempt() {
        let (s, d) = test_store();
        let id = legacy_accepted(&s, d.path(), "Old accepted result");
        s.task_action_with_review(id, "reopen", None, |_| SessionClose::Keep).unwrap();
        s.complete_task(id, None, "New attempt result").unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false);
        assert_legacy_earlier(&a, "Old accepted result", "reopened");
        assert_eq!(a["history_count"], 1);
        assert!(a["earlier_accepted_outcome"]["accepted_at"].is_null(), "no evidence of when: not invented");
    }

    #[test]
    fn legacy_accepted_row_keeps_its_outcome_through_reassign_which_clears_the_result() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let id = legacy_accepted(&s, d.path(), "Old accepted result");
        let reassigned = s.reassign_task(id, "coder", Some("Again"), "operator", |_| SessionClose::Keep).unwrap();
        assert_eq!(reassigned.result, None, "reassign clears the live result");
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false);
        assert_legacy_earlier(&a, "Old accepted result", "reopened");
    }

    #[test]
    fn legacy_accepted_row_keeps_its_outcome_through_cancel() {
        let (s, d) = test_store();
        let id = legacy_accepted(&s, d.path(), "Old accepted result");
        s.task_action(id, "cancel").unwrap();
        assert_legacy_earlier(&acceptance(&s, id), "Old accepted result", "cancelled");
    }

    #[test]
    fn legacy_criteria_acceptance_keeps_its_outcome_through_not_achieved() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Criteria", true);
        s.complete_task(id, None, "Old accepted result").unwrap();
        verdict(&s, id, "Ada");
        s.db().execute("DELETE FROM task_acceptances WHERE task_id=?1", [id]).unwrap();
        s.record_mission_verdict(id, "Grace", "operator",
            &json!([{"criterion_id":"done_when","result":"not_achieved"}]), "not_achieved", now_ms()).unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false);
        // The snapshot keeps the verdict's evaluator, as the read fallback showed it.
        let e = &a["earlier_accepted_outcome"];
        assert_eq!((e["result"].clone(), e["legacy"].clone(), e["accepted_by"].clone(), e["ended_reason"].clone()),
            (json!("Old accepted result"), json!(true), json!("Ada"), json!("not_achieved")));
        assert_eq!(a["reopened"], true);
        assert!(a["earlier_accepted_outcome"]["verdict_id"].is_string(), "the verdict that accepted it is linked");
        assert!(a["earlier_accepted_outcome"]["accepted_at"].is_string(), "time is the verdict's, the only evidence");
    }

    #[test]
    fn legacy_accepted_row_ended_as_reaccepted_by_a_new_achieved_verdict() {
        let (s, d) = test_store();
        let id = legacy_accepted(&s, d.path(), "Old accepted result");
        s.record_mission_verdict(id, "Ada", "operator", &json!([]), "achieved", now_ms()).unwrap();
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], true);
        assert_eq!(a["accepted_by"], "Ada");
        let h = history(&s, id);
        assert_eq!(h.len(), 2, "legacy row and the new acceptance are both in history");
        assert_eq!(h[0]["legacy"], true);
        assert_eq!(h[0]["ended_reason"], "reaccepted");
        assert_eq!(h[0]["result"], "Old accepted result");
        assert_eq!(h[1]["current"], true);
        assert_eq!(h[1]["legacy"], false);
    }

    /// Every acceptance row, in full, so a test can tell whether anything was written.
    fn acceptance_table(s: &Store) -> Vec<String> {
        let c = s.db();
        let mut st = c.prepare("SELECT * FROM task_acceptances ORDER BY id").unwrap();
        let cols = st.column_count();
        let rows = st
            .query_map([], |r| {
                Ok((0..cols).map(|i| format!("{:?}", r.get::<_, rusqlite::types::Value>(i).unwrap())).collect::<Vec<_>>().join("|"))
            })
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap();
        rows
    }

    #[test]
    fn reads_never_write_a_legacy_acceptance() {
        let (s, d) = test_store();
        let id = legacy_accepted(&s, d.path(), "Old accepted result");
        assert_eq!(acceptance(&s, id)["accepted"], true);
        s.tasks().unwrap();
        s.desk().unwrap();
        s.task_attempts(id).unwrap();
        assert!(acceptance_table(&s).is_empty(), "a read must not snapshot the legacy acceptance");
    }

    #[test]
    fn migration_snapshots_legacy_acceptances_once_and_a_second_run_changes_nothing() {
        let (s, d) = test_store();
        // Accepted by a verdict: the write path records the acceptance, then the rows are removed to
        // give the legacy shape (done, reviewed, an achieved verdict, no acceptance row).
        let verified = task(&s, d.path(), "Verified", true);
        s.complete_task(verified, None, "Old accepted result").unwrap();
        s.db().execute("UPDATE tasks SET reviewed=1 WHERE id=?1", [verified]).unwrap();
        verdict(&s, verified, "evaluator-a");
        s.db().execute("DELETE FROM task_acceptances WHERE task_id=?1", [verified]).unwrap();
        // Accepted without a verdict: no evidence of who, so accepted_by stays NULL.
        let plain = legacy_accepted(&s, d.path(), "Plain accepted result");
        let open_task = task(&s, d.path(), "Still open", false);
        assert!(acceptance_table(&s).is_empty());
        // What the read fallback shows before any snapshot exists.
        let before = acceptance(&s, verified);
        assert_eq!((before["accepted"].clone(), before["accepted_by"].clone()), (json!(true), json!("evaluator-a")));
        let root = d.path().join("state");
        drop(s);

        // Opening the store runs the migration.
        let s = Store::open(&root).unwrap();
        let rows = acceptance_table(&s);
        assert_eq!(rows.len(), 2, "the two accepted legacy tasks are snapshotted, not the open one: {rows:?}");
        let a = acceptance(&s, verified);
        assert_eq!(a["accepted"], true);
        assert_eq!(a["accepted_by"], before["accepted_by"], "same evaluator the fallback showed");
        assert_eq!(a["accepted_at"], before["accepted_at"], "same time the fallback showed");
        assert_eq!(a["accepted_outcome"]["result"], "Old accepted result");
        assert_eq!(a["accepted_outcome"]["legacy"], true);
        let p = acceptance(&s, plain);
        assert_eq!(p["accepted"], true);
        assert_eq!(p["accepted_outcome"]["result"], "Plain accepted result");
        assert!(p["accepted_by"].is_null(), "no verdict, no evidence of who");
        assert_eq!(acceptance(&s, open_task)["accepted"], false);
        drop(s);

        // A second run finds nothing to do.
        let s = Store::open(&root).unwrap();
        assert_eq!(acceptance_table(&s), rows);
        assert_eq!(acceptance(&s, verified)["accepted_outcome"]["result"], "Old accepted result");
    }

    #[test]
    fn at_most_one_open_acceptance_per_task() {
        let (s, d) = test_store();
        let id = task(&s, d.path(), "Plain", false);
        s.complete_task(id, None, "One").unwrap();
        s.task_action(id, "accept").unwrap();
        let again = s.db().execute(
            "INSERT INTO task_acceptances(task_id,accepted_by,accepted_at) VALUES(?1,'x',1)", [id]);
        assert!(again.is_err(), "the unique index rejects a second open acceptance");
        // The code paths never trip it: re-recording and re-accepting stay at one open row.
        s.record_mission_verdict(id, "Ada", "operator", &json!([]), "achieved", now_ms()).unwrap();
        s.record_mission_verdict(id, "Grace", "operator", &json!([]), "achieved", now_ms()).unwrap();
        let open: i64 = s.db().query_row(
            "SELECT COUNT(*) FROM task_acceptances WHERE task_id=?1 AND reopened_at IS NULL", [id], |r| r.get(0)).unwrap();
        assert_eq!(open, 1);
        assert_eq!(history(&s, id).len(), 3);
    }

    fn owned_done(s: &Store, d: &std::path::Path) -> (i64, String) {
        let id = task(s, d, "Owned", false);
        let owner = s.create_session(NewSession {
            name: "Owner".into(), workspace: d.to_string_lossy().to_string(), origin: "launched",
            tool: "copilot".into(), permissions: "guarded".into(), task_id: Some(id), ..Default::default()
        }).unwrap().id;
        s.claim_task(id, &owner).unwrap();
        s.set_state(&owner, "idle", None).unwrap();
        s.complete_task(id, Some(&owner), "Version one").unwrap();
        (id, owner)
    }

    fn acceptance_rows(s: &Store, id: i64) -> i64 {
        s.db().query_row("SELECT COUNT(*) FROM task_acceptances WHERE task_id=?1", [id], |r| r.get(0)).unwrap()
    }

    #[test]
    fn send_back_on_an_unaccepted_result_never_records_an_acceptance() {
        let (s, d) = test_store();
        let (id, _) = owned_done(&s, d.path());
        assert_eq!(acceptance(&s, id)["accepted"], false);
        s.follow_up_task(id, "Please correct this", |_| Ok(()), |_| SessionClose::Keep).unwrap();
        assert_eq!(acceptance_rows(&s, id), 0, "no acceptance row may be minted");
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false);
        assert_eq!(a["reopened"], false);
        assert!(a["accepted_outcome"].is_null());
        assert!(a["earlier_accepted_outcome"].is_null());
        assert_eq!(s.task(id).unwrap().status, "active");
        assert!(history(&s, id).is_empty());
    }

    #[test]
    fn send_back_on_a_genuine_acceptance_keeps_it_as_reopened_history() {
        let (s, d) = test_store();
        let (id, _) = owned_done(&s, d.path());
        s.task_action(id, "accept").unwrap();
        s.follow_up_task(id, "One more change", |_| Ok(()), |_| SessionClose::Keep).unwrap();
        assert_eq!(acceptance_rows(&s, id), 1);
        let a = acceptance(&s, id);
        assert_eq!(a["accepted"], false);
        assert_eq!(a["reopened"], true);
        assert_eq!(a["earlier_accepted_outcome"]["result"], "Version one");
        assert_eq!(a["earlier_accepted_outcome"]["ended_reason"], "reopened");
    }
}
