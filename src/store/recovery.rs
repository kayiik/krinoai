//! Explicit recovery acknowledges identities, never a historical run-id watermark.
use super::*;

impl Store {
    pub(crate) fn next_native_sequence_in(c: &Connection) -> Result<i64> {
        Ok(c.query_row("INSERT INTO meta(key,value) VALUES('native-receipt-sequence','1')
            ON CONFLICT(key) DO UPDATE SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT) RETURNING CAST(value AS INTEGER)",
            [],|r|r.get(0))?)
    }
    pub(crate) fn native_receipt_identity_in(c: &Connection, run: i64) -> Result<Value> {
        let saved: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("native-identity:{run}")], |r| r.get(0)).optional()?;
        if let Some(saved) = saved { return Ok(serde_json::from_str(&saved)?); }
        let (session, task): (String, Option<i64>) = c.query_row(
            "SELECT session_id,task_id FROM runs WHERE id=?1", [run], |r| Ok((r.get(0)?,r.get(1)?)))?;
        Ok(json!({"run_id":run,"session_id":session,"task_id":task,"assignment":null,
            "workflow_attempt":task.map(|task|Self::current_workflow_attempt_in(c,task)).transpose()?.flatten(),
            "legacy":true}))
    }

    fn receipt_recovery_key(identity: &Value) -> Result<String> {
        let task=identity["task_id"].as_i64().ok_or_else(||bad("Recovery receipt needs a mission"))?;
        Ok(format!("receipt-recovery:{}:{task}:{}",
            identity["workflow_attempt"].as_i64().map_or_else(||"routine".into(),|n|n.to_string()),
            identity["run_id"].as_i64().ok_or_else(||bad("Recovery receipt needs a native run"))?))
    }

    pub(crate) fn receipt_acknowledged_in(c: &Connection, run: i64) -> Result<Option<i64>> {
        let identity=Self::native_receipt_identity_in(c,run)?;
        let Some(task)=identity["task_id"].as_i64() else { return Ok(None) };
        if identity["workflow_attempt"] != json!(Self::current_workflow_attempt_in(c,task)?) { return Ok(None); }
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",
            [Self::receipt_recovery_key(&identity)?],|r|r.get(0)).optional()?;
        let Some(saved)=saved else { return Ok(None) };
        let saved:Value=serde_json::from_str(&saved)?;
        Ok((saved["identity"]==identity).then(||saved["at"].as_i64()).flatten())
    }

    fn acknowledge_receipt_in(c: &Connection, identity: &Value) -> Result<()> {
        let run=identity["run_id"].as_i64().ok_or_else(||bad("run_id is required"))?;
        if Self::native_receipt_identity_in(c,run)? != *identity {
            return Err(conflict("RECOVERY_RECEIPT_CHANGED","Native receipt identity changed"));
        }
        let task=identity["task_id"].as_i64().ok_or_else(||bad("task_id is required"))?;
        if identity["workflow_attempt"] != json!(Self::current_workflow_attempt_in(c,task)?) {
            return Err(conflict("RECOVERY_RECEIPT_CHANGED","Recovery belongs to a different workflow attempt"));
        }
        let eligible:bool=c.query_row("SELECT ended_at IS NOT NULL AND
            (outcome='interrupted' OR EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||runs.id))
            FROM runs WHERE id=?1",[run],|r|r.get(0))?;
        if !eligible { return Err(bad("Only ended interrupted or uncertain receipts can be acknowledged")); }
        if Self::receipt_acknowledged_in(c,run)?.is_some() { return Ok(()); }
        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",
            params![Self::receipt_recovery_key(identity)?,json!({"identity":identity,
                "at":Self::next_native_sequence_in(c)?}).to_string()])?;
        Self::audit_in(c,"operator","native.receipt_acknowledged",&run.to_string(),&identity.to_string())
    }

    pub(crate) fn acknowledge_current_owner_receipts_in(c: &Connection, session: &str, task: i64) -> Result<()> {
        let assignment=Self::assignment_epoch_in(c,task)?;
        let attempt=Self::current_workflow_attempt_in(c,task)?;
        let mut st=c.prepare("SELECT id FROM runs WHERE task_id=?1 AND session_id=?2 AND ended_at IS NOT NULL
            AND (outcome='interrupted' OR EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||runs.id))")?;
        let runs=st.query_map(params![task,session],|r|r.get::<_,i64>(0))?
            .collect::<std::result::Result<Vec<_>,_>>()?;
        for run in runs {
            let identity=Self::native_receipt_identity_in(c,run)?;
            if identity["legacy"]!=true && identity["assignment"]==assignment
                && identity["workflow_attempt"]==json!(attempt) {
                Self::acknowledge_receipt_in(c,&identity)?;
            }
        }
        Ok(())
    }

    pub fn acknowledge_task_receipts(&self, task: i64, receipts: &Value) -> Result<()> {
        let receipts=receipts.as_array().filter(|v|!v.is_empty() && v.len()<=100)
            .ok_or_else(||bad("receipts must contain 1..100 exact native receipt identities"))?;
        self.tx(|c| {
            let tree=Self::task_tree_ids_in(c,task)?;
            for identity in receipts {
                if !identity["task_id"].as_i64().is_some_and(|id|tree.contains(&id)) {
                    return Err(bad("Receipt is outside this mission tree"));
                }
                Self::acknowledge_receipt_in(c,identity)?;
            }
            Ok(())
        })
    }

    pub fn task_recovery_receipts(&self, task: i64) -> Result<Vec<Value>> {
        let c=self.db();
        let mut result=vec![];
        for task in Self::task_tree_ids_in(&c,task)? {
            let mut st=c.prepare("SELECT id FROM runs WHERE task_id=?1 AND ended_at IS NOT NULL
                AND (outcome='interrupted' OR EXISTS(SELECT 1 FROM meta WHERE key='activation-pending:'||runs.id))")?;
            for run in st.query_map([task],|r|r.get::<_,i64>(0))? {
                let run=run?;
                if Self::receipt_acknowledged_in(&c,run)?.is_none() {
                    let identity=Self::native_receipt_identity_in(&c,run)?;
                    if identity["workflow_attempt"]==json!(Self::current_workflow_attempt_in(&c,task)?) {
                        result.push(identity);
                    }
                }
            }
        }
        Ok(result)
    }
}
