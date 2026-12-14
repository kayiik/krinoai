//! Optional PR blueprint policy. The operator approves the exact result that
//! the implementation agent, trusted verifier and independent reviewer saw.
use super::*;
use std::collections::BTreeMap;

pub(super) fn is_delivery(policy: &GatePolicy) -> bool {
    policy
        .rule
        .as_ref()
        .and_then(|r| r.get("kind"))
        .and_then(Value::as_str)
        == Some("verified_delivery")
}

fn reject(message: &str) -> Error {
    conflict("DELIVERY_EVIDENCE_REQUIRED", message)
}

fn output(
    c: &Connection,
    root: &Path,
    run: &WorkflowRunRow,
    step: &WorkflowStepRunRow,
) -> Result<(TaskRow, Value)> {
    let id = step
        .artifact_id
        .as_deref()
        .ok_or_else(|| reject("Missing task evidence"))?;
    let (row, bytes) = Store::verified_artifact_in(c, root, id)
        .map_err(|_| reject("A delivery artifact is missing or changed"))?;
    let task = Store::task_in(c, step.task_id.ok_or_else(|| reject("Missing task"))?)?;
    if row.run_id.as_deref() != Some(&run.id)
        || row.workspace_id != run.workspace_id
        || row.step_key.as_deref() != Some(&step.step_key)
        || row.task_id != Some(task.id)
        || step.artifact_version.as_deref() != Some(&row.version_no.to_string())
        || Store::latest_output_artifact_in(c, &run.id, &step.step_key)?
            != Some((row.id, row.version_no))
    {
        return Err(reject("Evidence does not identify this attempt"));
    }
    let v: Value =
        serde_json::from_slice(&bytes).map_err(|_| reject("A delivery report must be JSON"))?;
    if !v.is_object()
        || task
            .result
            .as_deref()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
            .as_ref()
            != Some(&v)
    {
        return Err(reject("The report does not match its saved evidence"));
    }
    Ok((task, v))
}

pub(super) fn verify(
    c: &Connection,
    root: &Path,
    run: &WorkflowRunRow,
    rows: &BTreeMap<String, WorkflowStepRunRow>,
) -> Result<String> {
    let settled = |name: &str| {
        rows.get(name)
            .filter(|s| s.status == "done")
            .ok_or_else(|| reject(&format!("The {name} step needs a settled result")))
    };
    let (author, implementation) = output(c, root, run, settled("implement")?)?;
    let (reviewer, review) = output(c, root, run, settled("independent-review")?)?;
    if author.agent_id.is_none()
        || reviewer.agent_id.is_none()
        || author.agent_id == reviewer.agent_id
        || reviewer.permissions.as_deref() != Some("read-only")
    {
        return Err(reject("Use a different read-only reviewer"));
    }
    if !implementation["evidence"]
        .as_str()
        .is_some_and(|e| !e.trim().is_empty())
    {
        return Err(reject(
            "The implementation needs a nonempty evidence summary",
        ));
    }
    let sha = implementation["commit_sha"]
        .as_str()
        .filter(|sha| matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| reject("Implementation must report a full commit_sha"))?;
    if review["commit_sha"] != sha
        || review["verdict"] != "approve"
        || !review["evidence"]
            .as_str()
            .is_some_and(|e| !e.trim().is_empty())
    {
        return Err(reject(
            "Require independent approval and evidence for this exact commit",
        ));
    }
    let script = settled("local-test")?;
    if script.kind != "script" {
        return Err(reject("The verifier must be a trusted script step"));
    }
    let receipt: Option<String> = c.query_row(
        "SELECT script_receipt FROM workflow_step_runs WHERE id=?1",
        [script.id],
        |r| r.get(0),
    )?;
    let receipt: Value = receipt
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| reject("Missing local verifier receipt"))?;
    let tested: Value = receipt["stdout"]
        .as_str()
        .and_then(|s| serde_json::from_str(s).ok())
        .ok_or_else(|| reject("The verifier must print a single JSON result"))?;
    if receipt["exit_code"] != 0
        || receipt["timed_out"] != false
        || tested["commit_sha"] != sha
        || tested["failed"] != 0
        || !tested["passed"].as_u64().is_some_and(|n| n > 0)
        || script
            .output_summary
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .as_ref()
            != Some(&tested)
    {
        return Err(reject(
            "Require at least one passing test, zero failures and a matching commit",
        ));
    }
    let folder: String = c.query_row(
        "SELECT path FROM workspaces WHERE id=?1",
        [run.workspace_id],
        |r| r.get(0),
    )?;
    // The verifier ran in the workspace, or in its explicit cwd_subdir
    // (which may be a nested repository). Pin that directory, not the
    // workspace root, and require a clean tree: approval records the
    // commit, so dirty/untracked content must not be what was tested
    // or reviewed.
    let cwd_subdir = super::workflows::find_step(&run.definition.steps, "local-test")
        .and_then(|step| match &step.kind {
            StepKind::Script { cwd_subdir, .. } => cwd_subdir.clone(),
            _ => None,
        });
    let verify_dir = Path::new(&folder).join(cwd_subdir.as_deref().unwrap_or(""));
    if crate::worktree::head_sha(&verify_dir)? != sha
        || !crate::worktree::is_clean(&verify_dir)?
    {
        return Err(reject(
            "The verification workspace changed since review. Verify and review again",
        ));
    }
    Ok(sha.to_owned())
}
