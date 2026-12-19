//! Per-mission usage accounting and execution-limit observability (#23).
//!
//! Reported provider usage is stored as idempotent usage events: the
//! event identity is the primary key, so a repeated receipt contributes
//! once. Token fields are nullable — missing provider figures stay
//! missing (`null` / "unknown" in the API), never silently zero, and a
//! true reported zero stays distinguishable from both. Estimated cost
//! is computed only when every event carries input+output tokens and a
//! model with a known configured rate (`Settings::model_rates`);
//! otherwise the estimate is unknown, with the reason named.
//!
//! Everything else in the totals is a pure read over stored rows:
//! `task_attempts` (elapsed, retries), native `runs` (activated runs,
//! reported models), `message_budgets` (automatic-wake allowance) and
//! workflow step rows (per-step `retry_limit`, send-back
//! `max_attempts`). Limit enforcement itself already lives with those
//! budgets; this module makes a hit observable — kind, used/limit, and
//! a reason carrying the mission totals at the limit.
//!
//! Honest label: this proves accounting and limit observability given
//! usage events. It does not prove any specific provider reports usage
//! in this shape; the one production ingestion path today is the
//! `RUN_FINISHED` usage object a CLI emits (see `record_run_usage_in`),
//! and `unknown` remains the honest default until a provider reports.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

/// One reported usage receipt. `event_id` is the provider/event
/// identity that makes ingestion idempotent.
#[derive(Clone, Debug)]
pub struct UsageEventInput {
    pub event_id: String,
    pub task_id: i64,
    pub run_id: Option<i64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub total_tokens: Option<i64>,
}

fn clean(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

impl Store {
    /// Record one usage receipt. Returns true when it was stored,
    /// false when an event with the same identity already existed —
    /// a repeated receipt contributes once, first figures win.
    pub fn record_usage_event(&self, input: &UsageEventInput) -> Result<bool> {
        let db = self.db();
        Self::record_usage_event_in(&db, input, now_ms())
    }

    pub(crate) fn record_usage_event_in(
        c: &Connection,
        input: &UsageEventInput,
        now: i64,
    ) -> Result<bool> {
        if input.event_id.trim().is_empty() {
            return Err(bad("A usage event needs an identity"));
        }
        for (name, n) in [
            ("input_tokens", input.input_tokens),
            ("output_tokens", input.output_tokens),
            ("total_tokens", input.total_tokens),
        ] {
            if n.is_some_and(|n| n < 0) {
                return Err(bad(format!("Usage {name} cannot be negative")));
            }
        }
        let exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [input.task_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(not_found(format!("No mission {}", code(input.task_id))));
        }
        let changed = c.execute(
            "INSERT OR IGNORE INTO usage_events(event_id,task_id,run_id,provider,model,
               input_tokens,output_tokens,total_tokens,recorded_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
            params![
                input.event_id.trim(),
                input.task_id,
                input.run_id,
                clean(input.provider.clone()),
                clean(input.model.clone()),
                input.input_tokens,
                input.output_tokens,
                input.total_tokens,
                now
            ],
        )?;
        Ok(changed > 0)
    }

    /// Production ingestion: a native run's `RUN_FINISHED` usage object.
    /// An explicit receipt identity in the payload (`id`, `receipt_id`
    /// or `event_id`) is idempotent first-wins. Without one, the run
    /// itself is the identity and a later final event is a correction
    /// of the same measurement, so figures upsert — either way one run
    /// never contributes its usage twice. An explicit receipt for a run
    /// supersedes its run-scoped row.
    pub(crate) fn record_run_usage_in(
        c: &Connection,
        run_id: i64,
        event: &Value,
        now: i64,
    ) -> Result<()> {
        if event.get("type").and_then(Value::as_str) != Some("RUN_FINISHED") {
            return Ok(());
        }
        let Some(usage) = event
            .get("result")
            .and_then(|r| r.get("usage"))
            .and_then(Value::as_object)
        else {
            return Ok(());
        };
        let task_id: Option<i64> = c
            .query_row("SELECT task_id FROM runs WHERE id=?1", [run_id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten();
        let Some(task_id) = task_id else {
            return Ok(());
        };
        // Usage accounting never breaks event recording: a run whose
        // task is gone simply has nowhere to attribute usage.
        let task_exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [task_id],
            |r| r.get(0),
        )?;
        if !task_exists {
            return Ok(());
        }
        // A negative figure is invalid provider data, not a count:
        // treat it as missing (unknown), never store it and never let
        // it fail event recording or the backfill at Store::open.
        let count = |names: &[&str]| -> Option<i64> {
            usage.iter().find_map(|(k, v)| {
                let normalized = k
                    .chars()
                    .filter(|ch| *ch != '_' && *ch != '-')
                    .collect::<String>()
                    .to_ascii_lowercase();
                names
                    .contains(&normalized.as_str())
                    .then(|| v.as_i64())
                    .flatten()
                    .filter(|n| *n >= 0)
            })
        };
        let input = UsageEventInput {
            event_id: String::new(),
            task_id,
            run_id: Some(run_id),
            provider: Some("run-event".into()),
            model: usage
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    c.query_row(
                        "SELECT resolved_model FROM runs WHERE id=?1",
                        [run_id],
                        |r| r.get::<_, Option<String>>(0),
                    )
                    .ok()
                    .flatten()
                }),
            input_tokens: count(&["inputtokens", "prompttokens"]),
            output_tokens: count(&["outputtokens", "completiontokens"]),
            total_tokens: count(&["totaltokens"]),
        };
        if input.input_tokens.is_none()
            && input.output_tokens.is_none()
            && input.total_tokens.is_none()
        {
            return Ok(());
        }
        let receipt = ["id", "receipt_id", "event_id"]
            .iter()
            .find_map(|k| usage.get(*k).and_then(Value::as_str))
            .map(str::trim)
            .filter(|v| !v.is_empty());
        match receipt {
            Some(receipt) => {
                let mut input = input;
                input.event_id = receipt.to_owned();
                if Self::record_usage_event_in(c, &input, now)? {
                    c.execute(
                        "DELETE FROM usage_events WHERE run_id=?1 AND event_id=?2",
                        params![run_id, format!("run:{run_id}:usage")],
                    )?;
                }
            }
            None => {
                let explicit: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM usage_events WHERE run_id=?1 AND event_id<>?2)",
                    params![run_id, format!("run:{run_id}:usage")],
                    |r| r.get(0),
                )?;
                if explicit {
                    return Ok(());
                }
                c.execute(
                    "INSERT INTO usage_events(event_id,task_id,run_id,provider,model,
                       input_tokens,output_tokens,total_tokens,recorded_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)
                     ON CONFLICT(event_id) DO UPDATE SET task_id=excluded.task_id,
                       model=excluded.model, input_tokens=excluded.input_tokens,
                       output_tokens=excluded.output_tokens,
                       total_tokens=excluded.total_tokens, recorded_at=excluded.recorded_at",
                    params![
                        format!("run:{run_id}:usage"),
                        input.task_id,
                        input.run_id,
                        input.provider,
                        clean(input.model),
                        input.input_tokens,
                        input.output_tokens,
                        input.total_tokens,
                        now
                    ],
                )?;
            }
        }
        Ok(())
    }

    /// Backfill usage events from stored `RUN_FINISHED` events written
    /// before the usage table existed (latest final event per run, the
    /// same measurement workflow telemetry reads). Idempotent.
    pub(crate) fn backfill_usage_events_in(c: &Connection) -> Result<()> {
        let mut st = c.prepare(
            "SELECT e.run_id, e.data, e.at FROM events e
             JOIN runs r ON r.id=e.run_id
             WHERE e.type='RUN_FINISHED' AND r.task_id IS NOT NULL
               AND e.id=(SELECT MAX(id) FROM events WHERE run_id=e.run_id AND type='RUN_FINISHED')
               AND NOT EXISTS(SELECT 1 FROM usage_events u WHERE u.run_id=e.run_id)",
        )?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        for (run_id, data, at) in rows {
            if let Ok(event) = serde_json::from_str::<Value>(&data) {
                Self::record_run_usage_in(c, run_id, &event, at)?;
            }
        }
        Ok(())
    }

    /// Usage totals and limit state for a mission (a task and its
    /// subtree). See the module doc for what is known vs unknown.
    pub fn mission_usage(&self, task_id: i64) -> Result<Value> {
        let db = self.db();
        Self::mission_usage_in(&db, task_id)
    }

    pub(crate) fn mission_usage_in(c: &Connection, task_id: i64) -> Result<Value> {
        let exists: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tasks WHERE id=?1)",
            [task_id],
            |r| r.get(0),
        )?;
        if !exists {
            return Err(not_found(format!("No mission {}", code(task_id))));
        }
        let tree = "WITH RECURSIVE tree(id) AS (SELECT ?1 UNION SELECT t.id FROM tasks t JOIN tree ON t.parent_id=tree.id)";
        let tasks: i64 = c.query_row(
            &format!("{tree} SELECT COUNT(*) FROM tree"),
            [task_id],
            |r| r.get(0),
        )?;
        let (attempts, ended, open, elapsed): (i64, i64, i64, i64) = c.query_row(
            &format!(
                "{tree} SELECT COUNT(*), COUNT(a.ended_at),
                   COUNT(*) FILTER (WHERE a.ended_at IS NULL),
                   COALESCE(SUM(MAX(a.ended_at-a.started_at,0)),0)
                 FROM task_attempts a JOIN tree ON tree.id=a.task_id"
            ),
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;
        // A retry is an attempt beyond a task's first.
        let retries: i64 = c.query_row(
            &format!(
                "{tree} SELECT COALESCE(SUM(n-1),0) FROM
                   (SELECT COUNT(*) AS n FROM task_attempts a JOIN tree ON tree.id=a.task_id
                    GROUP BY a.task_id)"
            ),
            [task_id],
            |r| r.get(0),
        )?;
        // Activated native runs bound to the tree, and the models they
        // reported (RUN_STARTED), falling back to the recorded
        // resolved model only for naming, never as reported fact.
        let mut st = c.prepare(&format!(
            "{tree} SELECT r.id FROM runs r JOIN tree ON tree.id=r.task_id
             WHERE r.activated_at IS NOT NULL ORDER BY r.id"
        ))?;
        let run_ids = st
            .query_map([task_id], |r| r.get::<_, i64>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        let mut models: Vec<String> = Vec::new();
        let mut runs_without_model = 0i64;
        for run in &run_ids {
            let mut st = c.prepare(
                "SELECT json_extract(data,'$.model') FROM events
                 WHERE run_id=?1 AND type='RUN_STARTED' AND json_type(data,'$.model')='text'
                   AND trim(json_extract(data,'$.model'))!='' ORDER BY id",
            )?;
            let reported = st
                .query_map([run], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if reported.is_empty() {
                runs_without_model += 1;
            }
            for model in reported {
                if !models.contains(&model) {
                    models.push(model);
                }
            }
        }

        // Reported usage events for the tree.
        let mut st = c.prepare(&format!(
            "{tree} SELECT u.model,u.input_tokens,u.output_tokens,u.total_tokens
             FROM usage_events u JOIN tree ON tree.id=u.task_id ORDER BY u.recorded_at,u.event_id"
        ))?;
        let events = st
            .query_map([task_id], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        let settings = Self::settings_in(c)?;
        let sum_complete =
            |pick: fn(&(Option<String>, Option<i64>, Option<i64>, Option<i64>)) -> Option<i64>| {
                let mut reported: Option<i64> = None;
                let mut missing = 0i64;
                for event in &events {
                    match pick(event) {
                        Some(n) => reported = Some(reported.unwrap_or(0) + n),
                        None => missing += 1,
                    }
                }
                // Complete only when at least one event exists and every
                // event reported the figure; otherwise the total is
                // unknown and the partial sum is named as reported-only.
                let complete = !events.is_empty() && missing == 0;
                (complete.then_some(reported.unwrap_or(0)), reported, missing)
            };
        let (input_total, input_reported, input_missing) = sum_complete(|e| e.1);
        let (output_total, output_reported, output_missing) = sum_complete(|e| e.2);
        let (mut total_total, total_reported, _) = sum_complete(|e| e.3);
        if total_total.is_none() {
            if let (Some(i), Some(o)) = (input_total, output_total) {
                total_total = Some(i + o);
            }
        }
        let missing_events = events
            .iter()
            .filter(|e| e.1.is_none() || e.2.is_none())
            .count() as i64;

        // Estimated cost: known-rate only, all-or-unknown.
        let mut cost_micro: i128 = 0;
        let mut unknown_models: BTreeSet<String> = BTreeSet::new();
        let mut cost_complete = !events.is_empty();
        for (model, input, output, _) in &events {
            match (model, input, output) {
                (Some(model), Some(input), Some(output)) => match settings.model_rates.get(model) {
                    Some(rate) => {
                        cost_micro += (*input as i128 * rate.input_micro_usd_per_million as i128
                            + *output as i128 * rate.output_micro_usd_per_million as i128)
                            / 1_000_000;
                    }
                    None => {
                        cost_complete = false;
                        unknown_models.insert(model.clone());
                    }
                },
                _ => cost_complete = false,
            }
        }

        let budget = Self::mail_budget_in(c, &format!("mission:{task_id}"))?;
        let elapsed_ms: Option<i64> = if attempts == 0 {
            Some(0)
        } else if ended > 0 {
            Some(elapsed)
        } else {
            None
        };
        let tokens_text = match (input_total, output_total) {
            (Some(i), Some(o)) => format!("{i} input / {o} output tokens"),
            _ => "tokens unknown".to_owned(),
        };
        let cost_text = if cost_complete {
            format!("estimated cost ${:.6}", cost_micro as f64 / 1_000_000.0)
        } else {
            "estimated cost unknown".to_owned()
        };
        let elapsed_text = match elapsed_ms {
            Some(ms) => format!("elapsed {:.1}s", ms as f64 / 1000.0),
            None => "elapsed unknown".to_owned(),
        };
        let totals = format!(
            "mission totals: {attempts} attempts, {retries} retries, {elapsed_text}, {tokens_text}, {cost_text}, {} automatic message wakes",
            budget["used"]
        );

        let mut limits = Vec::new();
        let mut limit_hits = Vec::new();
        let message_hit = budget["remaining"] == 0;
        let message_reason = message_hit.then(|| {
            format!(
                "Automatic message wake limit reached ({}/{}); {totals}",
                budget["used"], budget["limit"]
            )
        });
        if let Some(reason) = &message_reason {
            limit_hits.push(reason.clone());
        }
        limits.push(json!({
            "kind": "message", "used": budget["used"], "limit": budget["limit"],
            "remaining": budget["remaining"], "hit": message_hit, "reason": message_reason,
        }));

        // Workflow limits for runs belonging to this mission or steps
        // bound to tasks in its tree.
        let mut st = c.prepare(&format!(
            "{tree} SELECT DISTINCT wr.id, wr.definition FROM workflow_runs wr
             LEFT JOIN workflow_step_runs wsr ON wsr.run_id=wr.id
             LEFT JOIN tree ON tree.id=wsr.task_id
             WHERE wr.mission_id=?1 OR tree.id IS NOT NULL"
        ))?;
        let runs = st
            .query_map([task_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        drop(st);
        for (run_id, definition) in runs {
            let definition: Value = serde_json::from_str(&definition).unwrap_or(json!({}));
            let max_attempts = definition
                .get("max_attempts")
                .and_then(Value::as_i64)
                .unwrap_or(super::workflows::DEFAULT_MAX_ATTEMPTS as i64);
            let mut retry_limits: BTreeMap<String, i64> = BTreeMap::new();
            collect_retry_limits(&definition, &mut retry_limits);
            let mut st = c.prepare(
                "SELECT step_key, MAX(generation), task_id FROM workflow_step_runs
                 WHERE run_id=?1 GROUP BY step_key",
            )?;
            let steps = st
                .query_map([&run_id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<i64>>(2)?,
                    ))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            drop(st);
            for (step_key, generation, step_task) in steps {
                if let Some(retry_limit) = retry_limits.get(&step_key) {
                    let attempts_used = match step_task {
                        Some(task) => Self::task_attempt_count_in(c, task)?,
                        None => 0,
                    };
                    // This is a signed count. Before the first attempt no retry is used.
                    let retries_used = (attempts_used - 1).max(0);
                    // The next retry is disallowed once retries used
                    // reaches the limit (apply_step_failure_in).
                    let hit = attempts_used > 0 && retries_used >= *retry_limit;
                    let reason = hit.then(|| {
                        format!(
                            "Retry limit reached for step {step_key} ({retries_used}/{retry_limit} retries); {totals}"
                        )
                    });
                    if let Some(reason) = &reason {
                        limit_hits.push(reason.clone());
                    }
                    limits.push(json!({
                        "kind": "retry", "run_id": run_id, "step_key": step_key,
                        "used": retries_used, "limit": retry_limit,
                        "remaining": (retry_limit - retries_used).max(0),
                        "hit": hit, "reason": reason,
                    }));
                }
                // Send-back budget: depth is the deeper of the task
                // revision chain and the step generation; the next
                // send-back is rejected when depth reaches the limit
                // (rework_from_in).
                let depth = match step_task {
                    Some(task) => Self::task_revision_depth_in(c, task)?.max(generation),
                    None => generation,
                };
                let hit = depth >= max_attempts;
                let reason = hit.then(|| {
                    format!(
                        "Send-back limit reached for step {step_key} ({depth}/{max_attempts}); {totals}"
                    )
                });
                if let Some(reason) = &reason {
                    limit_hits.push(reason.clone());
                }
                limits.push(json!({
                    "kind": "send_back", "run_id": run_id, "step_key": step_key,
                    "used": depth, "limit": max_attempts,
                    "remaining": (max_attempts - depth).max(0),
                    "hit": hit, "reason": reason,
                }));
            }
        }

        Ok(json!({
            "task_id": task_id,
            "tasks": tasks,
            "attempts": attempts,
            "retries": retries,
            "open_attempts": open,
            "elapsed_ms": elapsed_ms,
            "agent_runs": run_ids.len(),
            "models": models,
            "runs_without_model": runs_without_model,
            "tokens": {
                "input_tokens": input_total,
                "output_tokens": output_total,
                "total_tokens": total_total,
                "reported_input_tokens": input_reported,
                "reported_output_tokens": output_reported,
                "reported_total_tokens": total_reported,
                "events": events.len(),
                "missing_events": missing_events,
                "missing_input_events": input_missing,
                "missing_output_events": output_missing,
                "complete": input_total.is_some() && output_total.is_some(),
            },
            "estimated_cost": {
                "amount_micro_usd": cost_complete.then_some(cost_micro as i64),
                "currency": "USD",
                "complete": cost_complete,
                "unknown_rate_models": unknown_models.into_iter().collect::<Vec<_>>(),
                "missing_usage_events": missing_events,
            },
            "messages": budget,
            "limits": limits,
            "limit_hits": limit_hits,
        }))
    }
}

/// Per-step retry limits from a stored definition JSON, walking
/// parallel children and loop bodies like the engine's step map.
/// Only a configured limit is collected: an absent `retry_limit`
/// means no configured limit to report, so it must not surface as a
/// 0/0 hit for every executed step. An explicitly configured 0 is
/// a real limit (no retries allowed) and is reported.
fn collect_retry_limits(definition: &Value, out: &mut BTreeMap<String, i64>) {
    fn walk(steps: Option<&Vec<Value>>, out: &mut BTreeMap<String, i64>) {
        for step in steps.into_iter().flatten() {
            if let (Some(key), Some(limit)) = (
                step.get("key").and_then(Value::as_str),
                step.get("retry_limit")
                    .and_then(Value::as_i64)
                    .filter(|limit| *limit >= 0),
            ) {
                out.insert(key.to_owned(), limit);
            }
            walk(step.get("steps").and_then(Value::as_array), out);
            walk(step.get("body_steps").and_then(Value::as_array), out);
        }
    }
    walk(definition.get("steps").and_then(Value::as_array), out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(s: &Db) -> (i64, i64) {
        let db = s.db();
        db.execute(
            "INSERT INTO workspaces(id,path,name,created_at) VALUES(1,'/fixture','Fixture',0)",
            [],
        )
        .unwrap();
        // Mission root 1 with child 2.
        for (id, parent) in [(1, None), (2, Some(1))] {
            db.execute(
                "INSERT INTO tasks(id,workspace_id,title,parent_id,created_by,created_at,updated_at)
                 VALUES(?1,1,?2,?3,'fixture',0,0)",
                params![id, format!("Task {id}"), parent],
            )
            .unwrap();
        }
        // Child: two attempts (one retry), 10s + 5s elapsed.
        db.execute(
            "INSERT INTO task_attempts(task_id,attempt_no,started_at,ended_at,status)
             VALUES(2,1,1000,11000,'failed'),(2,2,20000,25000,'succeeded')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO sessions(id,name,workspace_id,origin,tool,permissions,state,created_at,updated_at)
             VALUES('s1','Fixture',1,'launched','fixture','guarded','idle',0,0)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO runs(id,session_id,kind,prompt,started_at,ended_at,task_id,activated_at,resolved_model)
             VALUES(1,'s1','native','p',1000,25000,2,1000,'known-model')",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO events(at,session_id,run_id,type,data)
             VALUES(1000,'s1',1,'RUN_STARTED','{\"type\":\"RUN_STARTED\",\"model\":\"known-model\"}')",
            [],
        )
        .unwrap();
        (1, 2)
    }

    fn event(
        id: &str,
        task: i64,
        model: Option<&str>,
        input: Option<i64>,
        output: Option<i64>,
    ) -> UsageEventInput {
        UsageEventInput {
            event_id: id.into(),
            task_id: task,
            run_id: Some(1),
            provider: Some("fixture".into()),
            model: model.map(str::to_owned),
            input_tokens: input,
            output_tokens: output,
            total_tokens: None,
        }
    }

    #[test]
    fn usage_totals_dedupe_missing_unknown_and_known_rate() {
        let (s, _dir) = test_store();
        let (mission, child) = fixture(&s);
        // Known rate: $2 / $10 per million input/output tokens.
        s.update_settings(&json!({"model_rates": {
            "known-model": {"input_micro_usd_per_million": 2_000_000,
                            "output_micro_usd_per_million": 10_000_000}
        }}))
        .unwrap();
        assert!(s
            .record_usage_event(&event(
                "receipt-1",
                child,
                Some("known-model"),
                Some(1000),
                Some(500)
            ))
            .unwrap());
        // Repeated receipt, same identity: contributes once.
        assert!(!s
            .record_usage_event(&event(
                "receipt-1",
                child,
                Some("known-model"),
                Some(1000),
                Some(500)
            ))
            .unwrap());
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tasks"], 2);
        assert_eq!(usage["attempts"], 2);
        assert_eq!(usage["retries"], 1);
        assert_eq!(usage["elapsed_ms"], 15000);
        assert_eq!(usage["agent_runs"], 1);
        assert_eq!(usage["models"], json!(["known-model"]));
        assert_eq!(usage["tokens"]["input_tokens"], 1000);
        assert_eq!(usage["tokens"]["output_tokens"], 500);
        assert_eq!(usage["tokens"]["total_tokens"], 1500);
        assert_eq!(usage["tokens"]["complete"], true);
        // 1000*2 + 500*10 micro-USD = 7000.
        assert_eq!(usage["estimated_cost"]["amount_micro_usd"], 7000);
        assert_eq!(usage["estimated_cost"]["complete"], true);

        // Missing usage: totals become unknown, partial sums stay named.
        assert!(s
            .record_usage_event(&event("receipt-2", child, Some("known-model"), None, None))
            .unwrap());
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(
            usage["tokens"]["input_tokens"],
            Value::Null,
            "missing is unknown, not zero: {usage}"
        );
        assert_eq!(usage["tokens"]["reported_input_tokens"], 1000);
        assert_eq!(usage["tokens"]["missing_events"], 1);
        assert_eq!(usage["estimated_cost"]["amount_micro_usd"], Value::Null);
    }

    #[test]
    fn unknown_rate_and_true_zero_are_distinguishable() {
        let (s, _dir) = test_store();
        let (mission, child) = fixture(&s);
        // Reported zero with an unknown rate: tokens known zero, cost unknown.
        s.record_usage_event(&event(
            "zero",
            child,
            Some("mystery-model"),
            Some(0),
            Some(0),
        ))
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["input_tokens"], 0);
        assert_eq!(usage["tokens"]["complete"], true);
        assert_eq!(usage["estimated_cost"]["amount_micro_usd"], Value::Null);
        assert_eq!(
            usage["estimated_cost"]["unknown_rate_models"],
            json!(["mystery-model"])
        );
        // No events at all on a fresh mission: unknown, not zero.
        let (s2, _dir2) = test_store();
        let (mission2, _) = fixture(&s2);
        let usage = s2.mission_usage(mission2).unwrap();
        assert_eq!(usage["tokens"]["input_tokens"], Value::Null);
        assert_eq!(usage["estimated_cost"]["amount_micro_usd"], Value::Null);
    }

    #[test]
    fn run_finished_usage_ingests_once_and_corrects() {
        let (s, _dir) = test_store();
        let (mission, _child) = fixture(&s);
        let finished = |usage: Value| json!({"type":"RUN_FINISHED","result":{"usage":usage}});
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"inputTokens":120,"outputTokens":30})),
        )
        .unwrap();
        // Repeated final event: same measurement, not a second one.
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"inputTokens":120,"outputTokens":30})),
        )
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1);
        assert_eq!(usage["tokens"]["input_tokens"], 120);
        // A corrected final event replaces the run-scoped figures.
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"inputTokens":200,"outputTokens":40})),
        )
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1);
        assert_eq!(usage["tokens"]["input_tokens"], 200);
        // Explicit receipt identity: first wins, supersedes run-scoped.
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"receipt_id":"rcpt-9","inputTokens":300,"outputTokens":50})),
        )
        .unwrap();
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"receipt_id":"rcpt-9","inputTokens":999,"outputTokens":999})),
        )
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1, "{usage}");
        assert_eq!(usage["tokens"]["input_tokens"], 300);
    }

    #[test]
    fn limit_hits_report_reason_with_mission_totals() {
        let (s, _dir) = test_store();
        let (mission, child) = fixture(&s);
        s.record_usage_event(&event(
            "receipt-1",
            child,
            Some("known-model"),
            Some(100),
            Some(50),
        ))
        .unwrap();
        {
            let db = s.db();
            // Message allowance exhausted.
            db.execute(
                "INSERT INTO message_budgets(scope,used,allowance) VALUES(?1,10,10)",
                [format!("mission:{mission}")],
            )
            .unwrap();
            // Workflow run for the mission: step a retry_limit 1 (child
            // already used 1 retry), max_attempts 1 (depth 1 = limit).
            db.execute(
                "INSERT INTO workflow_runs(id,workflow_id,definition_revision,definition,workspace_id,status,created_at,updated_at,mission_id)
                 VALUES('run-1','wf',1,?1,1,'failed',0,0,?2)",
                params![
                    json!({"max_attempts":1,"steps":[{"key":"a","kind":"mission","retry_limit":1}]}).to_string(),
                    mission
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,task_id,created_at,updated_at)
                 VALUES('run-1','a','mission',1,2,'failed',?1,0,0)",
                [child],
            )
            .unwrap();
        }
        let usage = s.mission_usage(mission).unwrap();
        let kinds: Vec<&str> = usage["limits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["hit"] == true)
            .map(|l| l["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["message", "retry", "send_back"], "{usage}");
        for hit in usage["limit_hits"].as_array().unwrap() {
            let hit = hit.as_str().unwrap();
            assert!(hit.contains("mission totals:"), "{hit}");
            assert!(hit.contains("2 attempts, 1 retries"), "{hit}");
            assert!(hit.contains("100 input / 50 output tokens"), "{hit}");
        }
    }

    #[test]
    fn unconfigured_retry_limit_is_not_a_hit() {
        let (s, _dir) = test_store();
        let (mission, child) = fixture(&s);
        {
            let db = s.db();
            // Executed step (child: 2 attempts, 1 retry) with no
            // retry_limit configured, and a send-back budget it is
            // well inside: no limit may report a hit.
            db.execute(
                "INSERT INTO workflow_runs(id,workflow_id,definition_revision,definition,workspace_id,status,created_at,updated_at,mission_id)
                 VALUES('run-1','wf',1,?1,1,'succeeded',0,0,?2)",
                params![
                    json!({"max_attempts":5,"steps":[{"key":"a","kind":"mission"}]}).to_string(),
                    mission
                ],
            )
            .unwrap();
            db.execute(
                "INSERT INTO workflow_step_runs(run_id,step_key,kind,generation,attempt,status,task_id,created_at,updated_at)
                 VALUES('run-1','a','mission',1,2,'succeeded',?1,0,0)",
                [child],
            )
            .unwrap();
        }
        let usage = s.mission_usage(mission).unwrap();
        assert!(
            usage["limits"]
                .as_array()
                .unwrap()
                .iter()
                .all(|l| l["kind"] != "retry"),
            "unconfigured retry limit must not be reported: {usage}"
        );
        assert_eq!(usage["limit_hits"], json!([]), "{usage}");

        // An explicitly configured 0 is a real limit and does hit.
        {
            let db = s.db();
            db.execute(
                "UPDATE workflow_runs SET definition=?1 WHERE id='run-1'",
                [json!({"max_attempts":5,"steps":[{"key":"a","kind":"mission","retry_limit":0}]})
                    .to_string()],
            )
            .unwrap();
        }
        let usage = s.mission_usage(mission).unwrap();
        let retry: Vec<&Value> = usage["limits"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["kind"] == "retry")
            .collect();
        assert_eq!(retry.len(), 1, "{usage}");
        assert_eq!(retry[0]["limit"], 0);
        assert_eq!(retry[0]["hit"], true, "{usage}");
    }

    #[test]
    fn negative_token_figures_are_missing_not_stored_or_fatal() {
        let (s, _dir) = test_store();
        let (mission, _child) = fixture(&s);
        let finished = |usage: Value| json!({"type":"RUN_FINISHED","result":{"usage":usage}});
        // No receipt identity: negative input is missing, not stored
        // as a negative total; the valid output figure still counts.
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"inputTokens":-100,"outputTokens":50})),
        )
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1, "{usage}");
        assert_eq!(usage["tokens"]["input_tokens"], Value::Null, "{usage}");
        assert_eq!(usage["tokens"]["reported_input_tokens"], Value::Null);
        assert_eq!(usage["tokens"]["reported_output_tokens"], 50);
        assert_eq!(usage["estimated_cost"]["amount_micro_usd"], Value::Null);

        // Explicit receipt identity: recording must not fail, and the
        // receipt supersedes the run-scoped row with input missing.
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"receipt_id":"rcpt-neg","inputTokens":-200,"outputTokens":60})),
        )
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1, "{usage}");
        assert_eq!(usage["tokens"]["input_tokens"], Value::Null, "{usage}");
        assert_eq!(usage["tokens"]["reported_output_tokens"], 60);

        // All figures negative: nothing is recorded, nothing fails.
        s.add_event(
            Some("s1"),
            Some(1),
            finished(json!({"receipt_id":"rcpt-all-neg","inputTokens":-1,"outputTokens":-2})),
        )
        .unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1, "{usage}");
        assert_eq!(usage["tokens"]["reported_output_tokens"], 60);
    }

    #[test]
    fn negative_token_backfill_does_not_break_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let mission = {
            let s = Store::open(&root).unwrap();
            let (mission, _child) = fixture(&s);
            // A stored pre-table RUN_FINISHED with a receipt identity
            // and a negative figure, as backfill finds it at open.
            let db = s.db();
            db.execute(
                "INSERT INTO events(at,session_id,run_id,type,data) VALUES(25000,'s1',1,'RUN_FINISHED',?1)",
                [json!({"type":"RUN_FINISHED","result":{"usage":{
                    "receipt_id":"rcpt-old","inputTokens":-100,"outputTokens":50}}})
                .to_string()],
            )
            .unwrap();
            mission
        };
        // Backfill at Store::open must succeed and treat the
        // negative figure as missing.
        let s = Store::open(&root).unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["events"], 1, "{usage}");
        assert_eq!(usage["tokens"]["input_tokens"], Value::Null, "{usage}");
        assert_eq!(usage["tokens"]["reported_output_tokens"], 50);
    }

    #[test]
    fn usage_totals_survive_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let mission = {
            let s = Store::open(&root).unwrap();
            let (mission, child) = fixture(&s);
            s.record_usage_event(&event(
                "receipt-1",
                child,
                Some("known-model"),
                Some(7),
                Some(3),
            ))
            .unwrap();
            mission
        };
        let s = Store::open(&root).unwrap();
        let usage = s.mission_usage(mission).unwrap();
        assert_eq!(usage["tokens"]["input_tokens"], 7);
        assert_eq!(usage["attempts"], 2);
    }
}
