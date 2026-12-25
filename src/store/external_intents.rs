//! Slice 3.11: external-effect idempotency (ontology p.21/25).
//!
//! Only run-start, routine occurrences and operator sends were deduped
//! before this slice; scripts, publishes and other external effects had
//! no intent records, no payload hash and no restart reconciliation.
//! `external_intents` is modelled exactly on `message_intents` (key,
//! step, target, payload hash, status, external reference) but is
//! scoped to workflow steps' external effects — it is a new table, not
//! a reuse of `message_intents`, which stays operator→assistant only.
//!
//! Lifecycle: prepared (recorded before the call) → dispatched (the
//! call is in flight) → confirmed (the provider's reference is
//! recorded). A retry with a confirmed intent reuses the reference and
//! does not act again; a restart reconciles dispatched intents by
//! provider lookup before any retry. The guarantee is honest:
//! at-least-once with dedup where the provider supports it, never
//! exactly-once. Where a provider supports neither keys nor lookup,
//! the step declares that (see `ExternalIntent::no_lookup`) and
//! restart reconciles by checking before acting — for scripts that
//! check is the stored receipt: a row that already settled with an
//! exit-0 receipt confirms its intent without re-running.
#![allow(dead_code)]

use super::*;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExternalIntent {
    pub idempotency_key: String,
    pub run_id: String,
    pub step_key: String,
    pub attempt: i64,
    pub target: String,
    pub payload_hash: String,
    pub status: String,
    pub external_ref: Option<String>,
    pub no_lookup: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

impl ExternalIntent {
    pub fn to_json(&self) -> Value {
        json!({
            "idempotency_key": self.idempotency_key, "run_id": self.run_id,
            "step_key": self.step_key, "attempt": self.attempt,
            "target": self.target, "payload_hash": self.payload_hash,
            "status": self.status, "external_ref": self.external_ref,
            "no_lookup": self.no_lookup,
            "created_at": rfc3339(self.created_at), "updated_at": rfc3339(self.updated_at),
        })
    }
}

/// The deterministic key for one attempt of one step: a transient
/// retry is a new attempt (new key, new effect); a restart of the
/// same attempt reuses the key and must not act twice. J1: the key
/// must also carry the loop iteration and generation — otherwise a
/// loop body's second iteration (or a reworked generation) collides
/// with the first pass's confirmed intent and never executes.
pub fn external_intent_key(
    run_id: &str,
    step_key: &str,
    attempt: i64,
    iteration: i64,
    generation: i64,
) -> String {
    format!("wf:{run_id}:{step_key}:attempt:{attempt}:iter:{iteration}:gen:{generation}")
}

pub fn external_payload_hash(payload: &Value) -> String {
    sha256_hex(&payload.to_string())
}

fn intent_row(r: &rusqlite::Row) -> rusqlite::Result<ExternalIntent> {
    Ok(ExternalIntent {
        idempotency_key: r.get(0)?,
        run_id: r.get(1)?,
        step_key: r.get(2)?,
        attempt: r.get(3)?,
        target: r.get(4)?,
        payload_hash: r.get(5)?,
        status: r.get(6)?,
        external_ref: r.get(7)?,
        no_lookup: r.get::<_, i64>(8)? != 0,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
    })
}

const INTENT_COLS: &str = "idempotency_key,run_id,step_key,attempt,target,payload_hash,status,external_ref,no_lookup,created_at,updated_at";

pub(crate) fn intent_in(c: &Connection, key: &str) -> Result<Option<ExternalIntent>> {
    Ok(c
        .query_row(
            &format!("SELECT {INTENT_COLS} FROM external_intents WHERE idempotency_key=?1"),
            [key],
            intent_row,
        )
        .optional()?)
}

impl Store {
    pub fn external_intent(&self, key: &str) -> Result<Option<ExternalIntent>> {
        intent_in(&self.db(), key)
    }

    pub fn external_intents_for_run(&self, run_id: &str) -> Result<Vec<ExternalIntent>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {INTENT_COLS} FROM external_intents WHERE run_id=?1 ORDER BY created_at,idempotency_key"
        ))?;
        let rows = st
            .query_map([run_id], intent_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Record the intent before the call. Idempotent for the same
    /// key + payload; a duplicate key with a different payload is a
    /// 409 — the key names one effect, and a changed payload under it
    /// would silently re-execute something else.
    pub(crate) fn prepare_external_intent_in(
        c: &Connection,
        key: &str,
        run_id: &str,
        step_key: &str,
        attempt: i64,
        target: &str,
        payload: &Value,
        no_lookup: bool,
    ) -> Result<ExternalIntent> {
        let hash = external_payload_hash(payload);
        if let Some(existing) = intent_in(c, key)? {
            if existing.payload_hash != hash {
                return Err(conflict(
                    "INTENT_PAYLOAD_MISMATCH",
                    "This idempotency key already names a different payload; a retry must reuse the original payload",
                ));
            }
            if existing.run_id != run_id || existing.step_key != step_key || existing.attempt != attempt {
                return Err(conflict(
                    "INTENT_PAYLOAD_MISMATCH",
                    "This idempotency key already names a different run step",
                ));
            }
            return Ok(existing);
        }
        let now = now_ms();
        c.execute(
            "INSERT INTO external_intents(idempotency_key,run_id,step_key,attempt,target,payload_hash,status,external_ref,no_lookup,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,'prepared',NULL,?7,?8,?8)",
            params![key, run_id, step_key, attempt, target, hash, no_lookup as i64, now],
        )?;
        Ok(intent_in(c, key)?.ok_or_else(|| internal("External intent just inserted is missing"))?)
    }

    pub(crate) fn mark_external_intent_dispatched_in(
        c: &Connection,
        key: &str,
        external_ref: Option<&str>,
    ) -> Result<()> {
        // prepared → dispatched only; an already dispatched or
        // confirmed intent is left alone (a restart re-marking it
        // must not demote it).
        c.execute(
            "UPDATE external_intents SET status='dispatched',external_ref=COALESCE(?2,external_ref),updated_at=?3
             WHERE idempotency_key=?1 AND status='prepared'",
            params![key, external_ref, now_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn confirm_external_intent_in(
        c: &Connection,
        key: &str,
        external_ref: Option<&str>,
    ) -> Result<()> {
        let n = c.execute(
            "UPDATE external_intents SET status='confirmed',external_ref=COALESCE(?2,external_ref),updated_at=?3
             WHERE idempotency_key=?1 AND status IN ('prepared','dispatched')",
            params![key, external_ref, now_ms()],
        )?;
        if n == 0 && intent_in(c, key)?.is_none() {
            return Err(not_found(format!("No external intent {key}")));
        }
        Ok(())
    }

    /// The provider-lookup reconciliation for one dispatched intent:
    /// `lookup` returns the provider's reference when the effect
    /// already happened, None when it did not (or cannot be checked).
    /// A confirmed intent is returned unchanged; a dispatched intent
    /// with a reference is confirmed and the reference returned.
    pub fn reconcile_external_intent(
        &self,
        key: &str,
        lookup: impl Fn(&ExternalIntent) -> Result<Option<String>>,
    ) -> Result<Option<String>> {
        let confirmed = self.tx(|c| {
            let Some(intent) = intent_in(c, key)? else {
                return Err(not_found(format!("No external intent {key}")));
            };
            if intent.status == "confirmed" {
                return Ok(intent.external_ref);
            }
            if intent.status != "dispatched" {
                return Ok(None);
            }
            match lookup(&intent)? {
                Some(reference) => {
                    Self::confirm_external_intent_in(c, key, Some(&reference))?;
                    Ok(Some(reference))
                }
                None => Ok(None),
            }
        })?;
        Ok(confirmed)
    }

    /// #19: operator verification declared the effect did not
    /// happen. Voiding is the only path that lets a fresh attempt
    /// write again; a dispatched intent is never silently dropped.
    pub(crate) fn void_external_intent_in(c: &Connection, key: &str) -> Result<()> {
        let n = c.execute(
            "UPDATE external_intents SET status='void',updated_at=?2
             WHERE idempotency_key=?1 AND status='dispatched'",
            params![key, now_ms()],
        )?;
        if n == 0 {
            return Err(conflict(
                "INTENT_NOT_DISPATCHED",
                "Only a dispatched external intent awaiting verification can be voided",
            ));
        }
        Ok(())
    }

    /// #19: dispatched no-lookup intents for one run — effects whose
    /// outcome is uncertain and which block resume until verified.
    pub(crate) fn unresolved_verification_intents_in(
        c: &Connection,
        run_id: &str,
    ) -> Result<Vec<ExternalIntent>> {
        // Dispatched: outcome unknown. Confirmed but its current
        // step row still failed: a lookup reconciled the intent
        // before the step settled — resume must not rework it.
        let mut st = c.prepare(&format!(
            "SELECT {INTENT_COLS} FROM external_intents
             WHERE run_id=?1 AND no_lookup=1 AND (
               status='dispatched'
               OR (status='confirmed' AND EXISTS(
                 SELECT 1 FROM workflow_step_runs s
                 WHERE s.run_id=external_intents.run_id
                   AND s.step_key=external_intents.step_key
                   AND s.attempt=external_intents.attempt
                   AND s.status='failed'
                   AND s.id=(SELECT MAX(id) FROM workflow_step_runs
                             WHERE run_id=s.run_id AND step_key=s.step_key))))
             ORDER BY created_at,idempotency_key"
        ))?;
        let rows = st
            .query_map([run_id], intent_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn unresolved_verification_intents(&self, run_id: &str) -> Result<Vec<ExternalIntent>> {
        Self::unresolved_verification_intents_in(&self.db(), run_id)
    }

    pub(crate) fn dispatched_external_intents(&self) -> Result<Vec<ExternalIntent>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {INTENT_COLS} FROM external_intents WHERE status='dispatched' ORDER BY created_at"
        ))?;
        let rows = st
            .query_map([], intent_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Restart reconciliation without a provider: a dispatched script
    /// intent whose step row already settled with an exit-0 receipt
    /// did happen — confirm it from the receipt instead of acting
    /// again. Anything else stays dispatched for the operator-visible
    /// retry path (a new attempt gets a new key).
    pub(crate) fn reconcile_dispatched_intents(&self) -> Result<()> {
        for intent in self.dispatched_external_intents()? {
            let confirmed = self.tx(|c| {
                let receipt: Option<String> = c
                    .query_row(
                        "SELECT script_receipt FROM workflow_step_runs WHERE run_id=?1 AND step_key=?2 AND attempt=?3 AND status='done' AND script_receipt IS NOT NULL",
                        params![intent.run_id, intent.step_key, intent.attempt],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(receipt) = receipt else { return Ok(false) };
                let receipt: Value = serde_json::from_str(&receipt).unwrap_or(Value::Null);
                if receipt["exit_code"].as_i64() != Some(0) {
                    return Ok(false);
                }
                Self::confirm_external_intent_in(c, &intent.idempotency_key, Some("exit:0"))?;
                Ok(true)
            })?;
            if confirmed {
                self.audit(
                    "system",
                    "workflow.intent_reconciled",
                    &intent.idempotency_key,
                    &format!("Dispatched intent for run {} step {} reconciled from its settled receipt; not re-executed", intent.run_id, intent.step_key),
                )?;
            }
        }
        Ok(())
    }

    /// The intent key for one script step row (its current attempt).
    pub(crate) fn script_intent_key(&self, step_row_id: i64) -> Result<String> {
        let (run_id, step_key, attempt, iteration, generation): (String, String, i64, i64, i64) = self.db().query_row(
            "SELECT run_id,step_key,attempt,iteration,generation FROM workflow_step_runs WHERE id=?1",
            [step_row_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        Ok(external_intent_key(&run_id, &step_key, attempt, iteration, generation))
    }

    /// If this script row's intent is already confirmed, settle the
    /// row from the recorded reference without executing anything.
    /// Returns true when it settled the row.
    pub(crate) fn reuse_confirmed_script_intent(&self, step_row_id: i64) -> Result<bool> {
        let key = self.script_intent_key(step_row_id)?;
        let Some(intent) = self.external_intent(&key)? else {
            return Ok(false);
        };
        if intent.status != "confirmed" {
            return Ok(false);
        }
        // finish_script settles a running row: claim it first (a
        // ready/waiting row claims normally; a row already running
        // is left alone).
        if !self.claim_script(step_row_id)? {
            let n = self.db().execute(
                "UPDATE workflow_step_runs SET status='running',updated_at=?2 WHERE id=?1 AND status IN ('waiting','ready')",
                params![step_row_id, now_ms()],
            )?;
            if n == 0 {
                return Ok(false);
            }
        }
        let receipt = json!({
            "exit_code": 0, "timed_out": false, "stdout": "",
            "stderr": "", "output": Value::Null,
            "intent_key": key, "external_ref": intent.external_ref,
            "reused_confirmed_intent": true,
        });
        self.finish_script(
            step_row_id,
            &receipt,
            "Reused confirmed external effect; script not re-executed",
            None,
        )?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intent_lifecycle_and_payload_mismatch() {
        let (s, _dir) = test_store();
        let key = "wf:run1:check:attempt:1";
        let payload = json!({"command": "/bin/true", "args": []});
        let prepared = s
            .tx(|c| {
                Store::prepare_external_intent_in(c, key, "run1", "check", 1, "/bin/true", &payload, false)
            })
            .unwrap();
        assert_eq!(prepared.status, "prepared");
        assert_eq!(prepared.payload_hash, external_payload_hash(&payload));
        // Same key + same payload prepares idempotently.
        let again = s
            .tx(|c| {
                Store::prepare_external_intent_in(c, key, "run1", "check", 1, "/bin/true", &payload, false)
            })
            .unwrap();
        assert_eq!(again.idempotency_key, key);
        // Same key + different payload is a 409.
        let err = s
            .tx(|c| {
                Store::prepare_external_intent_in(c, key, "run1", "check", 1, "/bin/true", &json!({"command": "/bin/false"}), false)
            })
            .unwrap_err();
        assert_eq!(err.code, "INTENT_PAYLOAD_MISMATCH");
        s.tx(|c| Store::mark_external_intent_dispatched_in(c, key, None)).unwrap();
        assert_eq!(s.external_intent(key).unwrap().unwrap().status, "dispatched");
        // A restart that finds no provider reference leaves it dispatched.
        assert_eq!(s.reconcile_external_intent(key, |_| Ok(None)).unwrap(), None);
        assert_eq!(s.external_intent(key).unwrap().unwrap().status, "dispatched");
        // The provider lookup finds the effect: confirmed with its reference.
        assert_eq!(
            s.reconcile_external_intent(key, |_| Ok(Some("ext-123".into()))).unwrap(),
            Some("ext-123".to_owned())
        );
        let confirmed = s.external_intent(key).unwrap().unwrap();
        assert_eq!(confirmed.status, "confirmed");
        assert_eq!(confirmed.external_ref.as_deref(), Some("ext-123"));
        // Reconciling a confirmed intent reuses the reference.
        assert_eq!(
            s.reconcile_external_intent(key, |_| panic!("confirmed intents must not look up again")).unwrap(),
            Some("ext-123".to_owned())
        );
    }

    #[test]
    fn dispatched_intent_reconciles_from_settled_receipt() {
        let (s, dir) = test_store();
        let def = s
            .create_workflow(&json!({"name": "Script", "definition": {"steps": [
                {"key": "probe", "kind": "script", "command": std::env::current_exe().unwrap()}
            ]}}), 0)
            .unwrap();
        let workspace = dir.path().to_str().unwrap();
        let run = s
            .start_workflow_run_checked(&def.id, workspace, &json!({}), "intent-receipt", 10, |_, w| {
                Ok(Some(json!({"revision": w.revision, "definition": w.definition, "workspace": workspace})))
            })
            .unwrap();
        let row_id: i64 = s
            .db()
            .query_row(
                "SELECT id FROM workflow_step_runs WHERE run_id=?1 AND step_key='probe'",
                [&run.id],
                |r| r.get(0),
            )
            .unwrap();
        let key = s.script_intent_key(row_id).unwrap();
        // A dispatched intent whose row settled (receipt written by a
        // path that did not confirm it, e.g. a crash between settle
        // and confirm) reconciles from the receipt alone.
        s.tx(|c| {
            Store::prepare_external_intent_in(c, &key, &run.id, "probe", 1, "script", &json!({"command": "probe"}), false)?;
            Store::mark_external_intent_dispatched_in(c, &key, None)
        })
        .unwrap();
        s.db()
            .execute(
                "UPDATE workflow_step_runs SET status='done',script_receipt=?2 WHERE id=?1",
                params![row_id, r#"{"exit_code":0,"output":null}"#],
            )
            .unwrap();
        s.reconcile_dispatched_intents().unwrap();
        let intent = s.external_intent(&key).unwrap().unwrap();
        assert_eq!(intent.status, "confirmed");
        assert_eq!(intent.external_ref.as_deref(), Some("exit:0"));
    }

    #[test]
    fn confirmed_script_intent_settles_without_executing() {
        let (s, dir) = test_store();
        let def = s
            .create_workflow(&json!({"name": "Script", "definition": {"steps": [
                {"key": "probe", "kind": "script", "command": std::env::current_exe().unwrap()}
            ]}}), 0)
            .unwrap();
        let workspace = dir.path().to_str().unwrap();
        let run = s
            .start_workflow_run_checked(&def.id, workspace, &json!({}), "intent-reuse", 10, |_, w| {
                Ok(Some(json!({"revision": w.revision, "definition": w.definition, "workspace": workspace})))
            })
            .unwrap();
        let row_id: i64 = s
            .db()
            .query_row(
                "SELECT id FROM workflow_step_runs WHERE run_id=?1 AND step_key='probe'",
                [&run.id],
                |r| r.get(0),
            )
            .unwrap();
        let key = s.script_intent_key(row_id).unwrap();
        s.tx(|c| {
            Store::prepare_external_intent_in(c, &key, &run.id, "probe", 1, "script", &json!({"command": "probe"}), false)?;
            Store::mark_external_intent_dispatched_in(c, &key, None)?;
            Store::confirm_external_intent_in(c, &key, Some("ext-9"))
        })
        .unwrap();
        assert!(s.reuse_confirmed_script_intent(row_id).unwrap());
        let (status, receipt): (String, String) = s
            .db()
            .query_row(
                "SELECT status,script_receipt FROM workflow_step_runs WHERE id=?1",
                [row_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "done");
        let receipt: Value = serde_json::from_str(&receipt).unwrap();
        assert_eq!(receipt["reused_confirmed_intent"], true);
        assert_eq!(receipt["intent_key"], key);
    }

    /// J1: a loop body script runs once per iteration. The intent key
    /// must distinguish iterations (and generations), or iteration 2
    /// collides with iteration 1's confirmed intent and never executes.
    #[test]
    fn loop_iterations_get_distinct_script_intent_keys() {
        let (s, dir) = test_store();
        let def = s
            .create_workflow(&json!({"name": "Script", "definition": {"steps": [
                {"key": "probe", "kind": "script", "command": std::env::current_exe().unwrap()}
            ]}}), 0)
            .unwrap();
        let workspace = dir.path().to_str().unwrap();
        let run = s
            .start_workflow_run_checked(&def.id, workspace, &json!({}), "intent-iter", 10, |_, w| {
                Ok(Some(json!({"revision": w.revision, "definition": w.definition, "workspace": workspace})))
            })
            .unwrap();
        let row1: i64 = s
            .db()
            .query_row(
                "SELECT id FROM workflow_step_runs WHERE run_id=?1 AND step_key='probe'",
                [&run.id],
                |r| r.get(0),
            )
            .unwrap();
        // A second iteration of the same step: same run, step, attempt
        // and generation, only the iteration differs.
        let row2: i64 = s
            .db()
            .query_row(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,iteration,created_at,updated_at) \
                 SELECT run_id,step_key,kind,generation,attempt,'ready',2,created_at,updated_at \
                 FROM workflow_step_runs WHERE id=?1 RETURNING id",
                [row1],
                |r| r.get(0),
            )
            .unwrap();
        let key1 = s.script_intent_key(row1).unwrap();
        let key2 = s.script_intent_key(row2).unwrap();
        assert_ne!(key1, key2, "iteration 2 must not share iteration 1's intent key");
        // Confirming iteration 1's intent must not settle iteration 2.
        s.tx(|c| {
            Store::prepare_external_intent_in(c, &key1, &run.id, "probe", 1, "script", &json!({"command": "probe"}), false)?;
            Store::mark_external_intent_dispatched_in(c, &key1, None)?;
            Store::confirm_external_intent_in(c, &key1, Some("ext-9"))
        })
        .unwrap();
        assert!(s.reuse_confirmed_script_intent(row1).unwrap());
        assert!(!s.reuse_confirmed_script_intent(row2).unwrap());
    }
}
