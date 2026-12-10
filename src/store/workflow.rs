//! Live workflow state that skills report.
//!
//! Deprecated for ontology work (docs/ontology-naming.md): this is the
//! legacy skill-reported progress card (`sessions.workflow`), not the
//! ontology Workflow/Run model, which lives in `workflows.rs` and
//! `workflow_runs.rs`. Do not build new ontology behaviour on this module.
use super::*;

const WORKFLOW_STATES: [&str; 5] = ["active", "blocked", "complete", "failed", "cancelled"];
const STEP_STATES: [&str; 5] = ["planned", "working", "blocked", "done", "skipped"];
const MAX_BYTES: usize = 128 * 1024;

fn identifier(v: &Value) -> Option<&str> {
    v.as_str().filter(|s| {
        !s.is_empty()
            && s.len() <= 80
            && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}

fn ids(list: &Value) -> Vec<String> {
    list.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|x| x["id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Validate the reported workflow; returns its workflowId.
pub fn validate_workflow(w: &Value) -> Result<String> {
    if w.to_string().len() > MAX_BYTES {
        return Err(bad("WORKFLOW_INVALID: workflow is too large"));
    }
    let id = identifier(&w["workflowId"])
        .ok_or_else(|| bad("WORKFLOW_INVALID: workflowId must be letters, digits, '_' or '-'"))?
        .to_owned();
    for key in ["title", "sourceSkill"] {
        if w[key].as_str().map(str::trim).unwrap_or("").is_empty() {
            return Err(bad(format!("WORKFLOW_INVALID: {key} is required")));
        }
    }
    if !WORKFLOW_STATES.contains(&w["state"].as_str().unwrap_or("")) {
        return Err(bad("WORKFLOW_INVALID: state must be active, blocked, complete, failed or cancelled"));
    }
    let phases = w["phases"].as_array().filter(|p| !p.is_empty());
    let Some(phases) = phases else {
        return Err(bad("WORKFLOW_INVALID: phases must be a non-empty array"));
    };
    let mut phase_ids = vec![];
    for p in phases {
        let pid = identifier(&p["id"]).ok_or_else(|| bad("WORKFLOW_INVALID: every phase needs an id"))?;
        if p["title"].as_str().unwrap_or("").is_empty() {
            return Err(bad(format!("WORKFLOW_INVALID: phase {pid} needs a title")));
        }
        phase_ids.push(pid.to_owned());
    }
    let steps = w["steps"].as_array().filter(|s| !s.is_empty());
    let Some(steps) = steps else {
        return Err(bad("WORKFLOW_INVALID: steps must be a non-empty array"));
    };
    for s in steps {
        let sid = identifier(&s["id"]).ok_or_else(|| bad("WORKFLOW_INVALID: every step needs an id"))?;
        let phase = s["phaseId"].as_str().unwrap_or("");
        if !phase_ids.iter().any(|p| p == phase) {
            return Err(bad(format!("WORKFLOW_INVALID: step {sid} names unknown phase {phase}")));
        }
        if !STEP_STATES.contains(&s["state"].as_str().unwrap_or("")) {
            return Err(bad(format!("WORKFLOW_INVALID: step {sid} has an unknown state")));
        }
    }
    if !w["skillsUsed"].is_array() {
        return Err(bad("WORKFLOW_INVALID: skillsUsed must be an array"));
    }
    for link in ["ticket", "pullRequest"] {
        if let Some(u) = w[link]["url"].as_str() {
            if !(u.starts_with("https://") || u.starts_with("http://")) {
                return Err(bad(format!("WORKFLOW_INVALID: {link}.url must be http(s)")));
            }
        }
    }
    Ok(id)
}

impl Store {
    pub fn get_workflow(&self, session: &str, earlier: Option<&str>) -> Result<Value> {
        let s = self.session(session)?;
        let stored: Value = s
            .workflow
            .as_deref()
            .and_then(|w| serde_json::from_str(w).ok())
            .unwrap_or(json!({"current": null, "items": {}}));
        let current = stored["current"]
            .as_str()
            .and_then(|c| stored["items"].get(c))
            .cloned()
            .unwrap_or(Value::Null);
        let mut out = json!({"revision": s.workflow_revision, "workflow": current});
        if let Some(e) = earlier {
            out["earlier"] = stored["items"].get(e).cloned().unwrap_or(Value::Null);
        }
        Ok(out)
    }

    /// Revision-fenced, idempotent update. Existing phase and step ids of the same workflow must remain.
    pub fn update_workflow(&self, session: &str, expected: i64, mutation: &str, workflow: &Value) -> Result<Value> {
        let wid = validate_workflow(workflow)?;
        if mutation.trim().is_empty() || mutation.len() > 80 {
            return Err(bad("WORKFLOW_INVALID: mutationId is required"));
        }
        let out = self.tx(|c| {
            let s = Self::session_in(c, session)?;
            let mut stored: Value = s
                .workflow
                .as_deref()
                .and_then(|w| serde_json::from_str(w).ok())
                .unwrap_or(json!({"current": null, "items": {}}));
            let last_mutation: Option<String> = c.query_row(
                "SELECT workflow_mutation FROM sessions WHERE id=?1",
                [session],
                |r| r.get(0),
            )?;
            if last_mutation.as_deref() == Some(mutation) && expected + 1 == s.workflow_revision {
                let current = stored["items"].get(&wid).cloned().unwrap_or(Value::Null);
                return Ok(json!({"revision": s.workflow_revision, "workflow": current, "replayed": true}));
            }
            if expected != s.workflow_revision {
                return Err(conflict(
                    "WORKFLOW_CONFLICT",
                    format!("WORKFLOW_CONFLICT: the revision is {}; call get_workflow and reconcile.", s.workflow_revision),
                ));
            }
            if let Some(prev) = stored["items"].get(&wid) {
                for key in ["phases", "steps"] {
                    let now_ids = ids(&workflow[key]);
                    if let Some(missing) = ids(&prev[key]).into_iter().find(|i| !now_ids.contains(i)) {
                        return Err(conflict(
                            "WORKFLOW_IDS_REMOVED",
                            format!("WORKFLOW_IDS_REMOVED: keep {key} id {missing}; mark obsolete steps skipped instead."),
                        ));
                    }
                }
            }
            stored["items"][&wid] = workflow.clone();
            stored["current"] = json!(wid);
            let revision = s.workflow_revision + 1;
            c.execute(
                "UPDATE sessions SET workflow=?2, workflow_revision=?3, workflow_mutation=?4, updated_at=?5 WHERE id=?1",
                params![session, stored.to_string(), revision, mutation, now_ms()],
            )?;
            Ok(json!({"revision": revision, "workflow": workflow}))
        })?;
        self.notify();
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    pub(crate) fn sample(state: &str, extra_step: bool) -> Value {
        let mut steps = vec![
            json!({"id": "plan", "phaseId": "design", "title": "Plan", "state": "done"}),
            json!({"id": "build", "phaseId": "build", "title": "Build", "state": state}),
        ];
        if extra_step {
            steps.push(json!({"id": "test", "phaseId": "build", "title": "Test", "state": "planned"}));
        }
        json!({"workflowId": "w1", "title": "Ship it", "sourceSkill": "demo", "state": "active",
            "phases": [{"id": "design", "title": "Design"}, {"id": "build", "title": "Build"}],
            "steps": steps, "skillsUsed": ["demo"]})
    }

    #[test]
    fn revision_fence_and_replay() {
        let (s, d) = test_store();
        let sess = s
            .create_session(NewSession {
                id: None,
                name: "a".into(),
                workspace: d.path().to_string_lossy().to_string(),
                origin: "launched",
                tool: "copilot".into(),
                model: None,
                permissions: "guarded".into(),
                parent_id: None,
                task_id: None,
                schedule_id: None,
                env: None,
                prompt: None,
                ..Default::default()
            })
            .unwrap();
        let r1 = s.update_workflow(&sess.id, 0, "m1", &sample("working", true)).unwrap();
        assert_eq!(r1["revision"], 1);
        let replay = s.update_workflow(&sess.id, 0, "m1", &sample("working", true)).unwrap();
        assert_eq!(replay["replayed"], true);
        let stale = s.update_workflow(&sess.id, 0, "m2", &sample("done", true));
        assert_eq!(stale.unwrap_err().code, "WORKFLOW_CONFLICT");
        let removed = s.update_workflow(&sess.id, 1, "m3", &sample("done", false));
        assert_eq!(removed.unwrap_err().code, "WORKFLOW_IDS_REMOVED");
        s.update_workflow(&sess.id, 1, "m4", &sample("done", true)).unwrap();
        let got = s.get_workflow(&sess.id, None).unwrap();
        assert_eq!(got["revision"], 2);
        assert_eq!(got["workflow"]["steps"][1]["state"], "done");
        assert!(validate_workflow(&json!({"workflowId": "x"})).is_err());
    }
}
