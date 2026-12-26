//! Tracker contract (#94): a deliberately small surface over the #93
//! board mapping.
//!
//! 1. Read items: `board_items` / `board_item` (exact `PVTI_` ids).
//! 2. Write the reviewed outcome to ONE designated Result field.
//! 3. Confirm by reading it back.
//!
//! Every board read and write here goes through
//! `token_and_proven_board`, so the #93 guarantees apply unchanged:
//! the selected account's identity, the generation-bound proof
//! (`BOARD_REVERIFY_REQUIRED`), the mapped-board boundary and the
//! verified write permission. Krino only ever writes the designated
//! text field of the linked item; the business Status field is never
//! touched. Local acceptance is a separate state: a failed or pending
//! writeback never changes the task, never reruns work, and only a
//! failed one (after retries) reaches the Inbox, once.
//!
//! The written value is the accepted result recorded in `task_acceptances`
//! (the accepted task history), and the receipt records its hash plus
//! the value read back from GitHub.
use super::board::{board_err, valid_node_id, Q_ITEM};
use super::*;
use crate::github;
use sha2::{Digest, Sha256};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

/// Failed attempts before a writeback is reported as needing a person.
pub const MAX_ATTEMPTS: i64 = 5;
const BACKOFF_MS: [i64; 5] = [60_000, 300_000, 900_000, 3_600_000, 21_600_000];
const VALUE_MAX: usize = 4000;
/// A claimed attempt is not retried by another worker for this long.
const CLAIM_MS: i64 = 120_000;

const Q_FIELDS: &str = "query($id:ID!){node(id:$id){__typename ... on ProjectV2{id fields(first:50){nodes{__typename ... on ProjectV2FieldCommon{id name dataType}}}}}}";
const Q_FIELD_VALUE: &str = "query($id:ID!,$cursor:String){node(id:$id){__typename ... on ProjectV2Item{id project{id} fieldValues(first:100,after:$cursor){pageInfo{hasNextPage endCursor} nodes{__typename ... on ProjectV2ItemFieldTextValue{text field{... on ProjectV2FieldCommon{id}}}}}}}}";
/// Field-value pages read when looking for the designated field.
const MAX_VALUE_PAGES: usize = 10;
const M_SET_TEXT: &str = "mutation($project:ID!,$item:ID!,$field:ID!,$value:String!){updateProjectV2ItemFieldValue(input:{projectId:$project,itemId:$item,fieldId:$field,value:{text:$value}}){projectV2Item{id}}}";

/// The manager-facing words for a writeback state. `superseded` (the
/// acceptance was reopened) has no label: nothing is shown for it.
pub fn tracker_state_label(state: &str) -> Option<&'static str> {
    match state {
        "saved" => Some("Accepted · saved to GitHub"),
        "pending" => Some("Accepted · GitHub update pending (retrying)"),
        "failed" => Some("Accepted · GitHub update failed. Needs you."),
        _ => None,
    }
}

fn sha_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

struct Writeback {
    id: i64,
    task_id: i64,
    acceptance_id: i64,
    connection_id: String,
    item_id: String,
    project_id: String,
    field_id: String,
    value: String,
    attempts: i64,
    /// The field was observed before a first send; `pre_value` is what it held.
    pre_known: bool,
    pre_value: Option<String>,
}

/// Transient: GitHub outages (5xx, unreadable or empty responses) and
/// readback mismatches. Everything else is not: a 401 is typed
/// `GITHUB_UNAUTHORIZED`, local database errors are `INTERNAL`, and the
/// board and connection checks are 4xx.
fn retryable(e: &Error) -> bool {
    matches!(e.code.as_str(), "GITHUB_UNAVAILABLE" | "TRACKER_READBACK_MISMATCH")
}

/// Opt-in fault injection for the writeback path. With
/// `KRINO_FAULT_WRITEBACK_FAILS=<n>` the next `n` writeback attempts fail
/// with a transient error before any GitHub request, then the normal retry
/// path takes over. Unset, empty, zero or non-numeric means no injection.
/// Read once at startup.
pub(crate) const FAULT_WRITEBACK_ENV: &str = "KRINO_FAULT_WRITEBACK_FAILS";

pub(crate) struct WritebackFaults(AtomicI64);

impl WritebackFaults {
    pub(crate) fn from_env() -> Self {
        Self::from_value(std::env::var(FAULT_WRITEBACK_ENV).ok().as_deref())
    }

    pub(crate) fn from_value(v: Option<&str>) -> Self {
        Self(AtomicI64::new(v.and_then(|s| s.trim().parse::<i64>().ok()).unwrap_or(0).max(0)))
    }

    pub(crate) fn set(&self, n: i64) {
        self.0.store(n.max(0), Ordering::SeqCst);
    }

    /// Consumes one injected failure. Returns how many remain after it,
    /// or None when none are left (the attempt runs normally).
    pub(crate) fn take(&self) -> Option<i64> {
        self.0
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| (n > 0).then_some(n - 1))
            .ok()
            .map(|prev| prev - 1)
    }
}

/// Readback comparison: line endings and trailing whitespace do not count.
fn norm(s: &str) -> String {
    s.replace("\r\n", "\n").trim_end().to_owned()
}

/// One attempt at a time per (connection, item), in this process. A
/// second attempt for the same item does not wait: it leaves its row
/// pending for the next pass.
fn item_lock(connection_id: &str, item_id: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
    type Map = std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>;
    static LOCKS: std::sync::OnceLock<Map> = std::sync::OnceLock::new();
    let key = format!("{connection_id}\n{item_id}");
    let mut map = LOCKS.get_or_init(Default::default).lock().unwrap_or_else(|p| p.into_inner());
    // Prune locks nobody holds (the map holds the only reference).
    map.retain(|k, v| *k == key || std::sync::Arc::strong_count(v) > 1);
    map.entry(key).or_default().clone()
}

/// The field holds a value that is neither ours nor what was there before
/// our first send: someone edited it. Not retryable, never overwritten.
fn field_conflict() -> Error {
    board_err(409, "TRACKER_FIELD_CONFLICT", "The Result field was edited on GitHub; it was not overwritten. Restore or clear it there, then retry")
}

/// A stored `last_error` that is the field-conflict message: the UI shows
/// the conflict details for it instead of a bare error.
fn is_conflict(last_error: Option<&str>) -> bool {
    last_error.is_some_and(|m| m == field_conflict().message)
}

fn next_claim() -> i64 {
    static N: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(1);
    now_ms().saturating_mul(1000) + N.fetch_add(1, Ordering::SeqCst) % 1000
}

enum Standing {
    Current,
    /// The acceptance was reopened, or a newer acceptance exists.
    Superseded,
    ClaimLost,
}

impl Store {
    // ---- link ------------------------------------------------------

    /// Reference the exact external item a task tracks. The item must
    /// be on the mapped board (read through the #93 checks); no
    /// repository is involved.
    pub fn tracker_link_task(&self, task_id: i64, connection_id: &str, item_id: &str, actor: &str) -> Result<Value> {
        if !valid_node_id(item_id, "PVTI_") {
            return Err(bad("item_id must be a GitHub Projects item node id (PVTI_...)"));
        }
        let task = self.task(task_id)?;
        let conn = self.connection(connection_id)?;
        if conn.status != "active" {
            return Err(board_err(409, "CONNECTION_NOT_GRANTED", format!("Connection {connection_id} is {}", conn.status)));
        }
        if conn.workspace_id != task.workspace_id {
            return Err(board_err(409, "TRACKER_WORKSPACE_MISMATCH", "That connection belongs to a different workspace"));
        }
        // Exact item, on the mapped board, under a current proof. The proof
        // is re-validated at commit: a remap, unmap, rotation or revoke
        // while the request was in flight can never leave a stale link.
        self.mapped_board_row(connection_id)?;
        let (token, board, generation) = self.token_and_proven_board_gen(connection_id)?;
        let data = github::graphql(&token, Q_ITEM, json!({"id": item_id}))?;
        let node = &data["node"];
        if node.is_null() || node["__typename"].as_str() != Some("ProjectV2Item") {
            return Err(board_err(404, "BOARD_ITEM_NOT_FOUND", "No such project item"));
        }
        if node["project"]["id"].as_str() != Some(board.project_id.as_str()) {
            return Err(board_err(403, "BOARD_OUT_OF_BOUNDS", "That item is not on the board mapped to this connection"));
        }
        self.tx(|c| {
            Self::proof_current_in(c, connection_id, &board.project_id, generation)?;
            let has_writeback: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM tracker_writebacks WHERE task_id=?1 AND state!='superseded')",
                [task_id],
                |r| r.get(0),
            )?;
            let existing: Option<(String, String)> = c
                .query_row("SELECT connection_id,item_id FROM task_tracker_links WHERE task_id=?1", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if has_writeback && existing.as_ref().is_some_and(|(cn, it)| cn != connection_id || it != item_id) {
                return Err(board_err(409, "TRACKER_LINK_LOCKED", "This task already has a GitHub update; its item cannot change"));
            }
            let taken: Option<i64> = c
                .query_row(
                    "SELECT task_id FROM task_tracker_links WHERE connection_id=?1 AND item_id=?2 AND task_id!=?3",
                    params![connection_id, item_id, task_id],
                    |r| r.get(0),
                )
                .optional()?;
            if taken.is_some() {
                return Err(board_err(409, "TRACKER_ITEM_TAKEN", "Another task already tracks that item"));
            }
            c.execute(
                "INSERT INTO task_tracker_links(task_id,connection_id,item_id,linked_at) VALUES(?1,?2,?3,?4)
                 ON CONFLICT(task_id) DO UPDATE SET connection_id=?2,item_id=?3,linked_at=?4",
                params![task_id, connection_id, item_id, now_ms()],
            )?;
            Self::audit_in(c, actor, "tracker.link", &task_id.to_string(), &json!({"connection_id": connection_id, "item_id": item_id}).to_string())?;
            Ok(())
        })?;
        self.notify();
        self.tracker_json(task_id)
    }

    pub fn tracker_unlink_task(&self, task_id: i64, actor: &str) -> Result<()> {
        self.tx(|c| {
            let busy: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM tracker_writebacks WHERE task_id=?1 AND state='pending')",
                [task_id],
                |r| r.get(0),
            )?;
            if busy {
                return Err(board_err(409, "TRACKER_LINK_LOCKED", "A GitHub update is still pending for this task"));
            }
            c.execute("DELETE FROM task_tracker_links WHERE task_id=?1", [task_id])?;
            Self::audit_in(c, actor, "tracker.unlink", &task_id.to_string(), "")?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    // ---- designated Result field ------------------------------------

    /// The text fields of the mapped board, for choosing the Result
    /// field. Read through the #93 proof.
    pub fn tracker_board_fields(&self, connection_id: &str) -> Result<Vec<Value>> {
        let (token, board) = self.token_and_proven_board(connection_id)?;
        let data = github::graphql(&token, Q_FIELDS, json!({"id": board.project_id}))?;
        let node = &data["node"];
        if node["id"].as_str() != Some(board.project_id.as_str()) {
            return Err(board_err(404, "BOARD_NOT_FOUND", "The mapped board could not be read"));
        }
        Ok(node["fields"]["nodes"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter(|f| f["id"].is_string())
                    .map(|f| json!({"id": f["id"], "name": f["name"], "data_type": f["dataType"],
                                     "usable": f["dataType"] == "TEXT" && !is_status_name(f["name"].as_str().unwrap_or(""))}))
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Designate the ONE text field outcomes are written to. It must
    /// be a text field of the mapped board and never the Status field,
    /// and the connection's verified write permission must be in place.
    pub fn tracker_set_result_field(&self, connection_id: &str, field_id: &str, actor: &str) -> Result<Value> {
        if !valid_node_id(field_id, "PVTF_") {
            return Err(bad("field_id must be a GitHub Projects field node id (PVTF_...)"));
        }
        let (token, board, generation) = self.token_and_proven_board_gen(connection_id)?;
        if board.verified["write"] != json!("verified_by_permission") {
            return Err(board_err(403, "BOARD_ACCESS_DENIED", "This connection has no verified write access to the mapped board"));
        }
        let data = github::graphql(&token, Q_FIELDS, json!({"id": board.project_id}))?;
        let field = data["node"]["fields"]["nodes"]
            .as_array()
            .and_then(|a| a.iter().find(|f| f["id"].as_str() == Some(field_id)))
            .cloned()
            .ok_or_else(|| board_err(404, "TRACKER_FIELD_NOT_FOUND", "That field is not on the mapped board"))?;
        let name = field["name"].as_str().unwrap_or("").to_owned();
        if field["dataType"] != "TEXT" || is_status_name(&name) {
            return Err(board_err(409, "TRACKER_FIELD_NOT_TEXT", "The Result field must be a plain text field, not Status"));
        }
        self.tx(|c| {
            // Validated at commit against the current mapping and generation.
            Self::proof_current_in(c, connection_id, &board.project_id, generation)?;
            c.execute(
                "INSERT INTO connection_board_fields(connection_id,project_id,field_id,field_name,set_at) VALUES(?1,?2,?3,?4,?5)
                 ON CONFLICT(connection_id) DO UPDATE SET project_id=?2,field_id=?3,field_name=?4,set_at=?5",
                params![connection_id, board.project_id, field_id, name, now_ms()],
            )?;
            Self::audit_in(c, actor, "tracker.result_field", connection_id, &json!({"field_id": field_id, "name": name}).to_string())?;
            Ok(())
        })?;
        Ok(json!({"connection_id": connection_id, "project_id": board.project_id, "field_id": field_id, "field_name": name}))
    }

    // ---- writeback queue --------------------------------------------

    /// Queue a writeback for every linked task whose current acceptance
    /// has none yet. One row per (task, acceptance): re-running this is
    /// a no-op, which is what makes the writeback idempotent.
    pub(crate) fn tracker_enqueue_ready(&self, only_task: Option<i64>) -> Result<usize> {
        let now = now_ms();
        let n = self.tx(|c| {
            let mut st = c.prepare(
                "SELECT l.task_id,l.connection_id,l.item_id,f.field_id,f.project_id,a.id,a.result,a.outcome
                 FROM task_tracker_links l
                 JOIN connection_board_fields f ON f.connection_id=l.connection_id
                 JOIN connection_boards b ON b.connection_id=l.connection_id AND b.project_id=f.project_id
                 JOIN connections cn ON cn.id=l.connection_id AND cn.status='active'
                 JOIN task_acceptances a ON a.task_id=l.task_id AND a.reopened_at IS NULL
                 WHERE NOT EXISTS(SELECT 1 FROM tracker_writebacks w WHERE w.task_id=l.task_id AND w.acceptance_id=a.id)
                   AND (?1 IS NULL OR l.task_id=?1)",
            )?;
            type Ready = (i64, String, String, String, String, i64, Option<String>, Option<String>);
            let rows: Vec<Ready> = st
                .query_map([only_task], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?))
                })?
                .collect::<std::result::Result<_, _>>()?;
            let mut n = 0;
            for (task, conn, item, field, project, acc, result, outcome) in rows {
                let value = [result, outcome]
                    .into_iter()
                    .flatten()
                    .map(|v| v.trim().to_owned())
                    .find(|v| !v.is_empty());
                let Some(value) = value else { continue };
                c.execute(
                    "INSERT OR IGNORE INTO tracker_writebacks(task_id,acceptance_id,connection_id,item_id,project_id,field_id,value,state,next_attempt_at,created_at,updated_at)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,'pending',?8,?8,?8)",
                    params![task, acc, conn, item, project, field, clip(&value, VALUE_MAX), now],
                )?;
                // A newer acceptance replaces any older update that has not been saved.
                c.execute(
                    "UPDATE tracker_writebacks SET state='superseded',updated_at=?3 WHERE task_id=?1 AND acceptance_id<?2 AND state IN ('pending','failed')",
                    params![task, acc, now],
                )?;
                n += 1;
            }
            Ok(n)
        })?;
        Ok(n)
    }

    fn due_writebacks(&self, only_task: Option<i64>, limit: i64) -> Result<Vec<i64>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT id FROM tracker_writebacks WHERE state='pending' AND next_attempt_at<=?1 AND (?2 IS NULL OR task_id=?2) ORDER BY id LIMIT ?3",
        )?;
        let ids = st
            .query_map(params![now_ms(), only_task, limit], |r| r.get(0))?
            .collect::<std::result::Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    /// One pass of the queue: enqueue what is ready, then attempt the
    /// due writebacks (a few per pass; each is bounded by the HTTP
    /// timeout). Never touches the task.
    pub fn tracker_pump(&self) -> Result<()> {
        // One bad row never aborts the pass.
        if let Err(e) = self.tracker_enqueue_ready(None) {
            eprintln!("krino: tracker enqueue failed: {}", e.message);
        }
        for id in self.due_writebacks(None, 3)? {
            if let Err(e) = self.tracker_attempt(id) {
                eprintln!("krino: tracker writeback {id} failed to run: {}", e.message);
            }
        }
        Ok(())
    }

    /// Queue and attempt now for one task (the operator's "sync").
    pub fn tracker_sync_task(&self, task_id: i64) -> Result<Value> {
        self.tracker_enqueue_ready(Some(task_id))?;
        for id in self.due_writebacks(Some(task_id), 1)? {
            self.tracker_attempt(id)?;
        }
        self.tracker_json(task_id)
    }

    /// A deliberate retry of a failed writeback: back to pending with a
    /// fresh attempt budget. The work is not rerun.
    pub fn tracker_retry_task(&self, task_id: i64, actor: &str) -> Result<Value> {
        let n = self.tx(|c| {
            let n = c.execute(
                "UPDATE tracker_writebacks SET state='pending',attempts=0,next_attempt_at=?2,notified=0,last_error=NULL,updated_at=?2
                 WHERE task_id=?1 AND state='failed'",
                params![task_id, now_ms()],
            )?;
            Self::audit_in(c, actor, "tracker.retry", &task_id.to_string(), "")?;
            Ok(n)
        })?;
        if n == 0 {
            return Err(board_err(409, "TRACKER_NOTHING_TO_RETRY", "No failed GitHub update to retry for this task"));
        }
        self.tracker_sync_task(task_id)
    }

    fn load_writeback(&self, id: i64) -> Result<Writeback> {
        Ok(self.db().query_row(
            "SELECT id,task_id,acceptance_id,connection_id,item_id,project_id,field_id,value,attempts,pre_known,pre_value FROM tracker_writebacks WHERE id=?1",
            [id],
            |r| {
                Ok(Writeback {
                    id: r.get(0)?, task_id: r.get(1)?, acceptance_id: r.get(2)?, connection_id: r.get(3)?,
                    item_id: r.get(4)?, project_id: r.get(5)?, field_id: r.get(6)?, value: r.get(7)?, attempts: r.get(8)?,
                    pre_known: r.get::<_, i64>(9)? != 0, pre_value: r.get(10)?,
                })
            },
        )?)
    }

    /// Where a claimed writeback stands, evaluated against the database
    /// (so it can be re-asked inside a commit transaction).
    fn standing_in(c: &Connection, wb: &Writeback, claim: i64) -> Result<Standing> {
        let open: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM task_acceptances WHERE id=?1 AND reopened_at IS NULL)",
            [wb.acceptance_id],
            |r| r.get(0),
        )?;
        let newer: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tracker_writebacks WHERE task_id=?1 AND acceptance_id>?2)",
            params![wb.task_id, wb.acceptance_id],
            |r| r.get(0),
        )?;
        if !open || newer {
            return Ok(Standing::Superseded);
        }
        let mine: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM tracker_writebacks WHERE id=?1 AND state='pending' AND claim=?2)",
            params![wb.id, claim],
            |r| r.get(0),
        )?;
        Ok(if mine { Standing::Current } else { Standing::ClaimLost })
    }

    pub(crate) fn tracker_attempt(&self, id: i64) -> Result<()> {
        let wb = self.load_writeback(id)?;
        // Only one attempt per item at a time; a busy item is retried next pass.
        let lock = item_lock(&wb.connection_id, &wb.item_id);
        let _held = match lock.try_lock() {
            Ok(g) => g,
            Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Ok(()),
        };
        let now = now_ms();
        let claim = next_claim();
        let claimed = self.tx(|c| {
            Ok(c.execute(
                "UPDATE tracker_writebacks SET next_attempt_at=?2,claim=?4 WHERE id=?1 AND state='pending' AND next_attempt_at<=?3",
                params![id, now + CLAIM_MS, now, claim],
            )? == 1)
        })?;
        if !claimed {
            return Ok(());
        }
        let outcome = self.tracker_write_and_confirm(&wb, claim);
        let attempts = wb.attempts + 1;
        self.tx(|c| {
            let standing = Self::standing_in(c, &wb, claim)?;
            match standing {
                Standing::ClaimLost => return Ok(()),
                Standing::Superseded => {
                    // Reopened or replaced while in flight: never saved.
                    c.execute("UPDATE tracker_writebacks SET state='superseded',claim=0,updated_at=?2 WHERE id=?1 AND claim=?3", params![id, now_ms(), claim])?;
                    return Ok(());
                }
                Standing::Current => {}
            }
            // The board, field or item the update was queued for is gone
            // (remapped, unmapped, re-designated, unlinked), judged against
            // the database as of THIS commit. Whatever the attempt saw, the
            // update no longer applies: no receipt, no mail, no failure.
            if let Err(e) = Self::binding_in(c, &wb) {
                if e.code == "TRACKER_BINDING_CHANGED" {
                    c.execute("UPDATE tracker_writebacks SET state='superseded',claim=0,updated_at=?2 WHERE id=?1 AND claim=?3", params![id, now_ms(), claim])?;
                    return Ok(());
                }
                return Err(e);
            }
            if let Err(e) = &outcome {
                if matches!(e.code.as_str(), "TRACKER_BINDING_CHANGED" | "BOARD_NOT_MAPPED") {
                    c.execute("UPDATE tracker_writebacks SET state='superseded',claim=0,updated_at=?2 WHERE id=?1 AND claim=?3", params![id, now_ms(), claim])?;
                    return Ok(());
                }
            }
            match &outcome {
                Ok((readback, generation)) => {
                    if Self::cred_generation_in(c, &wb.connection_id)? != *generation {
                        // The credentials changed during the attempt: this is
                        // not a confirmed receipt. Leave it pending; the next
                        // attempt runs under a fresh proof (the value is
                        // already there, so nothing is written twice).
                        c.execute(
                            "UPDATE tracker_writebacks SET next_attempt_at=?2,claim=0,updated_at=?2 WHERE id=?1 AND claim=?3",
                            params![id, now_ms(), claim],
                        )?;
                        return Ok(());
                    }
                    let receipt = json!({
                        "acceptance_id": wb.acceptance_id, "item_id": wb.item_id, "field_id": wb.field_id,
                        "value_sha256": sha_hex(&wb.value), "readback": readback, "confirmed": true,
                    });
                    c.execute(
                        "UPDATE tracker_writebacks SET state='saved',attempts=?2,saved_at=?3,receipt=?4,last_error=NULL,claim=0,updated_at=?3 WHERE id=?1 AND claim=?5",
                        params![id, attempts, now_ms(), receipt.to_string(), claim],
                    )?;
                }
                Err(e) if retryable(e) && attempts < MAX_ATTEMPTS => {
                    let wait = BACKOFF_MS[(attempts as usize - 1).min(BACKOFF_MS.len() - 1)];
                    c.execute(
                        "UPDATE tracker_writebacks SET attempts=?2,next_attempt_at=?3,last_error=?4,claim=0,updated_at=?5 WHERE id=?1 AND claim=?6",
                        params![id, attempts, now_ms() + wait, clip(&e.message, 500), now_ms(), claim],
                    )?;
                }
                Err(e) => {
                    c.execute(
                        "UPDATE tracker_writebacks SET state='failed',attempts=?2,last_error=?3,claim=0,updated_at=?4 WHERE id=?1 AND claim=?5",
                        params![id, attempts, clip(&e.message, 500), now_ms(), claim],
                    )?;
                    // Only a failed writeback reaches the Inbox, once.
                    let first: bool = c.execute("UPDATE tracker_writebacks SET notified=1 WHERE id=?1 AND notified=0", [id])? == 1;
                    if first {
                        let task = Self::task_in(c, wb.task_id)?;
                        Self::post_system_channel_in(
                            c,
                            task.workspace_id,
                            "GitHub update failed",
                            &format!("{}: the accepted result is saved here but could not be saved to GitHub ({}). Open the item and retry.", task.code(), clip(&e.message, 200)),
                            now_ms(),
                            Some(wb.task_id),
                        )?;
                    }
                }
            }
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    /// The update still targets what is mapped now: the same board, the
    /// same designated field, the same item link. Asked at the start and
    /// again right before the mutation, since a remap, unmap or a new
    /// Result field can land while an attempt is in flight.
    fn assert_binding(&self, wb: &Writeback, mapped_project: &str) -> Result<()> {
        if mapped_project != wb.project_id {
            return Err(Self::binding_changed("The connection is no longer mapped to the board this update was queued for"));
        }
        Self::binding_in(&self.db(), wb)
    }

    fn binding_changed(why: &str) -> Error {
        board_err(409, "TRACKER_BINDING_CHANGED", why.to_owned())
    }

    /// The same three facts read from the database (so they can be asked
    /// inside the commit transaction): the connection is mapped to the
    /// board, the designated field is the one queued, the task still
    /// references the item.
    fn binding_in(c: &Connection, wb: &Writeback) -> Result<()> {
        let mapped: Option<String> = c
            .query_row("SELECT project_id FROM connection_boards WHERE connection_id=?1", [&wb.connection_id], |r| r.get(0))
            .optional()?;
        if mapped.as_deref() != Some(wb.project_id.as_str()) {
            return Err(Self::binding_changed("The connection is no longer mapped to the board this update was queued for"));
        }
        let designated: Option<(String, String)> = c
            .query_row("SELECT project_id,field_id FROM connection_board_fields WHERE connection_id=?1", [&wb.connection_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        if designated.as_ref() != Some(&(wb.project_id.clone(), wb.field_id.clone())) {
            return Err(Self::binding_changed("The designated Result field changed after this update was queued"));
        }
        let link: Option<String> = c
            .query_row("SELECT item_id FROM task_tracker_links WHERE task_id=?1 AND connection_id=?2", params![wb.task_id, wb.connection_id], |r| r.get(0))
            .optional()?;
        if link.as_deref() != Some(wb.item_id.as_str()) {
            return Err(Self::binding_changed("The task no longer references this item"));
        }
        Ok(())
    }

    /// Commit-time check for a network proof taken earlier (link and
    /// Result-field setup): still mapped to the board the proof was for,
    /// still the credential generation it ran under, connection still
    /// active. A stale proof can never be saved.
    fn proof_current_in(c: &Connection, connection_id: &str, project_id: &str, generation: u64) -> Result<()> {
        let mapped: Option<String> = c
            .query_row("SELECT project_id FROM connection_boards WHERE connection_id=?1", [connection_id], |r| r.get(0))
            .optional()?;
        if mapped.as_deref() != Some(project_id) {
            return Err(Self::binding_changed("The connection was remapped or unmapped while this was being checked. Try again"));
        }
        if Self::cred_generation_in(c, connection_id)? != generation {
            return Err(board_err(409, "BOARD_REVERIFY_REQUIRED", "The credentials changed while this was being checked. Re-verify and try again"));
        }
        let row = Self::connection_in(c, connection_id)?;
        if row.status != "active" {
            return Err(board_err(409, "CONNECTION_NOT_GRANTED", format!("Connection {connection_id} is {}", row.status)));
        }
        Ok(())
    }

    fn assert_standing(&self, wb: &Writeback, claim: i64) -> Result<()> {
        match Self::standing_in(&self.db(), wb, claim)? {
            Standing::Current => Ok(()),
            Standing::Superseded => Err(board_err(409, "TRACKER_SUPERSEDED", "This acceptance was reopened or replaced")),
            Standing::ClaimLost => Err(board_err(409, "TRACKER_CLAIM_LOST", "Another attempt took over this update")),
        }
    }

    /// The contract's write + confirm. Every step is a #93 guarantee:
    /// current proof for the selected account, mapped board only,
    /// verified write permission, the linked item on the mapped board,
    /// the designated field only. The proof is re-checked, and the
    /// acceptance re-confirmed as current, immediately before the
    /// mutation. Returns the value read back and the credential
    /// generation the attempt ran under (re-checked at commit).
    fn tracker_write_and_confirm(&self, wb: &Writeback, claim: i64) -> Result<(String, u64)> {
        if let Some(left) = self.writeback_faults.take() {
            eprintln!("krino: injected writeback fault ({FAULT_WRITEBACK_ENV}): writeback {} fails transiently, {left} injected failure(s) left", wb.id);
            return Err(board_err(502, "GITHUB_UNAVAILABLE", "Injected transient writeback failure (fault injection); no GitHub request was made"));
        }
        self.assert_standing(wb, claim)?;
        let (token, board, generation) = self.token_and_proven_board_gen(&wb.connection_id)?;
        self.assert_binding(wb, &board.project_id)?;
        if board.verified["write"] != json!("verified_by_permission") {
            return Err(board_err(403, "BOARD_ACCESS_DENIED", "This connection has no verified write access to the mapped board"));
        }
        // The item must be on the mapped board.
        let item = github::graphql(&token, Q_ITEM, json!({"id": wb.item_id}))?;
        if item["node"]["project"]["id"].as_str() != Some(board.project_id.as_str()) {
            return Err(board_err(403, "BOARD_OUT_OF_BOUNDS", "That item is not on the board mapped to this connection"));
        }
        // Already there (a retry after a lost response, or a repeat)?
        // Then do not write again: the write is idempotent. The receipt
        // carries what GitHub returned, normalised, not our own value.
        let current = self.read_field_text(&token, wb)?;
        let seen = current.as_deref().map(norm).unwrap_or_default();
        let desired = norm(&wb.value);
        if current.is_some() && seen == desired {
            return Ok((seen, generation));
        }
        // What the field held before our first send. Anything else now is
        // an outside edit (or a write that is not ours): never overwritten.
        let before = if wb.pre_known { wb.pre_value.as_deref().map(norm).unwrap_or_default() } else { seen.clone() };
        if seen != before {
            return Err(field_conflict());
        }
        // Immediately before the mutation: still this credential
        // generation, still the current acceptance, still our claim, still
        // the same binding.
        let board = self.recheck_proof(&wb.connection_id, generation)?;
        self.assert_binding(wb, &board.project_id)?;
        self.assert_standing(wb, claim)?;
        if !wb.pre_known {
            // Persist the observed value BEFORE the send, so a lost response
            // can be told apart from an outside edit on the next attempt.
            let saved = self.tx(|c| {
                Ok(c.execute(
                    "UPDATE tracker_writebacks SET pre_known=1,pre_value=?2 WHERE id=?1 AND claim=?3 AND pre_known=0",
                    params![wb.id, current, claim],
                )? == 1)
            })?;
            if !saved {
                return Err(board_err(409, "TRACKER_CLAIM_LOST", "Another attempt took over this update"));
            }
        }
        github::graphql(
            &token,
            M_SET_TEXT,
            json!({"project": wb.project_id, "item": wb.item_id, "field": wb.field_id, "value": wb.value}),
        )?;
        let after = self.read_field_text(&token, wb)?;
        let got = after.as_deref().map(norm).unwrap_or_default();
        if after.is_some() && got == desired {
            Ok((got, generation))
        } else if got == before {
            // Still the old value: GitHub has not shown the write yet.
            Err(board_err(502, "TRACKER_READBACK_MISMATCH", "GitHub did not return the value that was written"))
        } else {
            Err(field_conflict())
        }
    }

    /// The designated field's text on the item, paging through the
    /// item's field values (bounded).
    fn read_field_text(&self, token: &str, wb: &Writeback) -> Result<Option<String>> {
        let mut cursor = Value::Null;
        for _ in 0..MAX_VALUE_PAGES {
            let data = github::graphql(token, Q_FIELD_VALUE, json!({"id": wb.item_id, "cursor": cursor}))?;
            let node = &data["node"];
            if node["project"]["id"].as_str() != Some(wb.project_id.as_str()) {
                return Err(board_err(403, "BOARD_OUT_OF_BOUNDS", "That item is not on the board mapped to this connection"));
            }
            let found = node["fieldValues"]["nodes"]
                .as_array()
                .and_then(|a| a.iter().find(|n| n["field"]["id"].as_str() == Some(wb.field_id.as_str())))
                .and_then(|n| n["text"].as_str())
                .map(str::to_owned);
            if found.is_some() {
                return Ok(found);
            }
            let page = &node["fieldValues"]["pageInfo"];
            match (page["hasNextPage"].as_bool(), page["endCursor"].as_str()) {
                (Some(true), Some(next)) => cursor = json!(next),
                _ => return Ok(None),
            }
        }
        Ok(None)
    }

    /// The old board's designated field and item links, when the
    /// connection is unmapped or remapped. Unclaimed (not in flight)
    /// updates for them are dropped.
    pub(crate) fn tracker_clear_connection_in(c: &Connection, connection_id: &str) -> Result<()> {
        c.execute(
            "UPDATE tracker_writebacks SET state='superseded',updated_at=?2 WHERE connection_id=?1 AND state IN ('pending','failed') AND claim=0",
            params![connection_id, now_ms()],
        )?;
        c.execute("DELETE FROM connection_board_fields WHERE connection_id=?1", [connection_id])?;
        c.execute("DELETE FROM task_tracker_links WHERE connection_id=?1", [connection_id])?;
        Ok(())
    }

    // ---- read model -------------------------------------------------

    /// The Inbox's actionable projection of a failed writeback: exactly
    /// one card per task, for its current (open) acceptance only, while
    /// the item is still linked. Pending and saved updates produce none;
    /// a retry, a reopen, an unlink or a newer update clears it, because
    /// the card is derived from the rows and is never stored.
    pub(crate) fn tracker_failed_cards(&self) -> Result<Vec<Value>> {
        type Row = (i64, i64, Option<String>, i64, String, String, String);
        let rows: Vec<Row> = {
            let db = self.db();
            let mut st = db.prepare(
                "SELECT w.task_id,w.acceptance_id,w.last_error,w.attempts,w.item_id,w.connection_id,w.value FROM tracker_writebacks w
                 JOIN task_acceptances a ON a.id=w.acceptance_id AND a.reopened_at IS NULL
                 JOIN task_tracker_links l ON l.task_id=w.task_id AND l.connection_id=w.connection_id AND l.item_id=w.item_id
                 WHERE w.state='failed'
                   AND EXISTS(SELECT 1 FROM task_tracker_links l WHERE l.task_id=w.task_id AND l.connection_id=w.connection_id AND l.item_id=w.item_id)
                   AND EXISTS(SELECT 1 FROM connection_board_fields f WHERE f.connection_id=w.connection_id AND f.project_id=w.project_id AND f.field_id=w.field_id)
                   AND w.id=(SELECT MAX(x.id) FROM tracker_writebacks x WHERE x.task_id=w.task_id AND x.state!='superseded')
                 ORDER BY w.id",
            )?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?
                .collect::<std::result::Result<_, _>>()?;
            rows
        };
        rows.into_iter()
            .map(|(task_id, acceptance_id, err, attempts, item_id, connection_id, value)| {
                let t = self.task(task_id)?;
                let field_name: Option<String> = self
                    .db()
                    .query_row("SELECT field_name FROM connection_board_fields WHERE connection_id=?1", [&connection_id], |r| r.get(0))
                    .optional()?
                    .flatten();
                let conflict = is_conflict(err.as_deref());
                Ok(json!({
                    "kind": "tracker_failed", "task_id": task_id, "code": t.code(), "title": t.title,
                    "workspace_id": t.workspace_id, "acceptance_id": acceptance_id, "item_id": item_id,
                    "detail": err.unwrap_or_default(), "attempts": attempts,
                    "conflict": conflict, "field_name": field_name, "result": clip(&value, 300), "result_clipped": value.chars().count() > 300,
                    "label": tracker_state_label("failed"), "suggested_actions": ["retry"],
                }))
            })
            .collect()
    }

    /// What the manager sees for a task: the referenced item, the
    /// designated field and the writeback state in words.
    pub fn tracker_json(&self, task_id: i64) -> Result<Value> {
        let db = self.db();
        Self::task_in(&db, task_id)?;
        let link: Option<(String, String)> = db
            .query_row("SELECT connection_id,item_id FROM task_tracker_links WHERE task_id=?1", [task_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        let Some((connection_id, item_id)) = link else {
            return Ok(json!({"linked": false}));
        };
        let field: Option<(String, Option<String>)> = db
            .query_row("SELECT field_id,field_name FROM connection_board_fields WHERE connection_id=?1", [&connection_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        type Wb = (i64, String, i64, Option<i64>, Option<String>, Option<i64>, Option<String>, String);
        let wb: Option<Wb> = db
            .query_row(
                "SELECT w.acceptance_id,w.state,w.attempts,w.next_attempt_at,w.last_error,w.saved_at,w.receipt,w.value FROM tracker_writebacks w
                 JOIN task_acceptances a ON a.id=w.acceptance_id AND a.reopened_at IS NULL
                 WHERE w.task_id=?1 AND w.state!='superseded' AND EXISTS(SELECT 1 FROM task_tracker_links l WHERE l.task_id=w.task_id AND l.connection_id=w.connection_id AND l.item_id=w.item_id)
                   AND EXISTS(SELECT 1 FROM connection_board_fields f WHERE f.connection_id=w.connection_id AND f.project_id=w.project_id AND f.field_id=w.field_id)
                 ORDER BY w.id DESC LIMIT 1",
                [task_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
            )
            .optional()?;
        let writeback = wb.map(|(acceptance_id, state, attempts, next, err, saved, receipt, value)| {
            json!({
                "acceptance_id": acceptance_id, "state": state, "label": tracker_state_label(&state),
                "attempts": attempts,
                "next_attempt_at": if state == "pending" { next.map(rfc3339) } else { None },
                "last_error": err, "conflict": is_conflict(err.as_deref()), "value": clip(&value, 300), "value_clipped": value.chars().count() > 300, "saved_at": saved.map(rfc3339),
                "receipt": receipt.and_then(|r| serde_json::from_str::<Value>(&r).ok()),
            })
        });
        Ok(json!({
            "linked": true, "connection_id": connection_id, "item_id": item_id,
            "result_field": field.map(|(id, name)| json!({"field_id": id, "name": name})),
            "writeback": writeback,
        }))
    }
}

fn is_status_name(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case("status")
}

static PUMP_RUNNING: AtomicBool = AtomicBool::new(false);

/// Run one pump pass off the caller's thread, at most one at a time,
/// so a slow GitHub never stalls the runner tick.
pub fn spawn_tracker_pump(store: Db) {
    // Cheap guard first: nothing to do on a desk with no tracker links.
    let any: bool = store
        .db()
        .query_row("SELECT EXISTS(SELECT 1 FROM task_tracker_links)", [], |r| r.get(0))
        .unwrap_or(false);
    if !any || PUMP_RUNNING.swap(true, Ordering::SeqCst) {
        return;
    }
    struct Running;
    impl Drop for Running {
        fn drop(&mut self) {
            PUMP_RUNNING.store(false, Ordering::SeqCst);
        }
    }
    std::thread::spawn(move || {
        // Cleared even if the pass panics.
        let _running = Running;
        if let Err(e) = store.tracker_pump() {
            eprintln!("krino: tracker writeback pass failed: {}", e.message);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::github::mock::{Mock, Req, Resp};
    use crate::store::test_store;
    use std::sync::{Arc, Mutex};

    const BOARD: &str = "PVT_mapped";
    const RESULT: &str = "PVTF_result";

    #[derive(Default)]
    struct World {
        field_text: Option<String>,
        mutations: Vec<Value>,
        fail_mutations: usize,
        wrong_readback: bool,
        /// The mutation is accepted but not visible yet (readback keeps the old value).
        ignore_mutation: bool,
        /// The mutation is applied, but its response is lost (a 502).
        lose_response: usize,
        can_update: bool,
        fail_status: u16,
        no_data: bool,
        paged: bool,
    }

    /// One-shot barrier at a named point of the mock (see board tests).
    struct Gate {
        on: &'static str,
        armed: std::sync::atomic::AtomicBool,
        entered: Mutex<std::sync::mpsc::Sender<()>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Gate {
        fn pass(&self, point: &str) {
            if point == self.on && self.armed.swap(false, std::sync::atomic::Ordering::SeqCst) {
                let _ = self.entered.lock().unwrap().send(());
                let _ = self.release.lock().unwrap().recv_timeout(std::time::Duration::from_secs(20));
            }
        }
    }

    fn gate(on: &'static str) -> (Arc<Gate>, std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (etx, erx) = std::sync::mpsc::channel();
        let (rtx, rrx) = std::sync::mpsc::channel();
        let g = Arc::new(Gate { on, armed: std::sync::atomic::AtomicBool::new(true), entered: Mutex::new(etx), release: Mutex::new(rrx) });
        (g, erx, rtx)
    }

    fn in_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> std::thread::JoinHandle<T> {
        let base = crate::github::TEST_BASE.with(|b| b.borrow().clone());
        std::thread::spawn(move || {
            crate::github::TEST_BASE.with(|b| *b.borrow_mut() = base);
            f()
        })
    }

    fn mock(w: Arc<Mutex<World>>, gate: Option<Arc<Gate>>) -> Mock {
        Mock::start(move |req: &Req| {
            let body: Value = serde_json::from_str(&req.body).unwrap_or(Value::Null);
            match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/login/oauth/access_token") => Resp::json(200, json!({"access_token": "tok", "refresh_token": "rt-next", "expires_in": 28800})),
                ("GET", "/user") => Resp {
                    status: 200,
                    headers: vec![("X-OAuth-Scopes", "read:user, project".to_owned())],
                    body: json!({"login": "octo", "id": 42}).to_string(),
                },
                ("POST", "/graphql") => {
                    let q = body["query"].as_str().unwrap_or("");
                    let v = &body["variables"];
                    let id = v["id"].as_str().unwrap_or("");
                    if let Some(g) = &gate {
                        if q.contains("fieldValues") {
                            g.pass("read");
                        } else if q.contains("fields(first") {
                            g.pass("fields");
                        } else if q.contains("ProjectV2Item{") {
                            g.pass("item");
                        }
                    }
                    let mut w = w.lock().unwrap();
                    let is_mutation = q.contains("updateProjectV2ItemFieldValue");
                    let data = if is_mutation {
                        if w.fail_mutations > 0 {
                            w.fail_mutations -= 1;
                            return Resp::json(w.fail_status, json!({"message": "upstream"}));
                        }
                        if w.no_data {
                            return Resp::json(200, json!({"data": null}));
                        }
                        w.mutations.push(v.clone());
                        if !w.ignore_mutation {
                            w.field_text = Some(if w.wrong_readback { "something else".into() } else { v["value"].as_str().unwrap_or("").to_owned() });
                        }
                        if w.lose_response > 0 {
                            w.lose_response -= 1;
                            return Resp::json(502, json!({"message": "lost"}));
                        }
                        json!({"updateProjectV2ItemFieldValue": {"projectV2Item": {"id": v["item"]}}})
                    } else if q.contains("fieldValues") {
                        let mut nodes = w.field_text.clone().map(|t| vec![json!({"__typename": "ProjectV2ItemFieldTextValue", "text": t, "field": {"id": RESULT}})]).unwrap_or_default();
                        let proj = if id == "PVTI_elsewhere" { "PVT_other" } else { BOARD };
                        let mut page = json!({"hasNextPage": false, "endCursor": null});
                        if w.paged && v["cursor"].is_null() {
                            nodes.clear();
                            page = json!({"hasNextPage": true, "endCursor": "p2"});
                        }
                        json!({"node": {"__typename": "ProjectV2Item", "id": id, "project": {"id": proj}, "fieldValues": {"pageInfo": page, "nodes": nodes}}})
                    } else if q.contains("fields(first") {
                        json!({"node": {"__typename": "ProjectV2", "id": id, "fields": {"nodes": [
                            {"__typename": "ProjectV2Field", "id": RESULT, "name": "Result", "dataType": "TEXT"},
                            {"__typename": "ProjectV2SingleSelectField", "id": "PVTF_status", "name": "Status", "dataType": "SINGLE_SELECT"},
                            {"__typename": "ProjectV2Field", "id": "PVTF_statustext", "name": "status", "dataType": "TEXT"},
                            {"__typename": "ProjectV2Field", "id": "PVTF_num", "name": "Points", "dataType": "NUMBER"},
                            {"__typename": "ProjectV2Field", "id": "PVTF_notes", "name": "Notes", "dataType": "TEXT"}]}}})
                    } else if q.contains("ProjectV2Item{") {
                        let proj = if id == "PVTI_elsewhere" { "PVT_other" } else { BOARD };
                        json!({"node": {"__typename": "ProjectV2Item", "id": id, "type": "DRAFT_ISSUE", "project": {"id": proj}, "content": {"__typename": "DraftIssue", "title": "Draft"}}})
                    } else {
                        json!({"node": {"__typename": "ProjectV2", "id": id, "number": 7, "title": "Pilot", "url": "https://github.com/users/octo/projects/7", "viewerCanUpdate": w.can_update, "owner": {"__typename": "User", "login": "octo"}, "items": {"totalCount": 3}}})
                    };
                    drop(w);
                    if is_mutation {
                        if let Some(g) = &gate {
                            g.pass("after_mutation");
                        }
                    }
                    Resp::json(200, json!({"data": data}))
                }
                _ => Resp::json(404, json!({"message": "Not Found"})),
            }
        })
    }

    struct Fx {
        s: Db,
        d: tempfile::TempDir,
        conn: String,
        world: Arc<Mutex<World>>,
        _m: Mock,
    }

    fn setup(can_update: bool) -> Fx {
        setup_with(can_update, None)
    }

    fn setup_with(can_update: bool, g: Option<Arc<Gate>>) -> Fx {
        let (s, d) = test_store();
        let ws = Store::workspace_id_in(&s.db(), &d.path().to_string_lossy()).unwrap();
        let row = s
            .create_connection(&json!({"kind":"github","auth_kind":"oauth","workspace_id":ws,"account_login":"octo","account_id":42,"client_id":"cid","scopes":["read:user","project"]}), "op")
            .unwrap();
        s.rotate_connection_secret(&row.id, "oauth_refresh_token", "rt-0", "op").unwrap();
        let world = Arc::new(Mutex::new(World { can_update, fail_status: 502, ..Default::default() }));
        let m = mock(world.clone(), g);
        s.map_connection_board(&row.id, &json!({"project_id": BOARD, "draft_only": true}), "op").unwrap();
        Fx { s, d, conn: row.id, world, _m: m }
    }

    fn accepted_task(f: &Fx, result: &str) -> i64 {
        let id = f
            .s
            .create_tasks(vec![NewTask {
                workspace: f.d.path().to_string_lossy().to_string(),
                title: "Draft".into(),
                priority: "p2".into(),
                auto: true,
                created_by: "operator".into(),
                ..Default::default()
            }])
            .unwrap()[0]
            .id;
        f.s.complete_task(id, None, result).unwrap();
        f.s.task_action(id, "accept").unwrap();
        id
    }

    fn ready(f: &Fx, result: &str) -> i64 {
        let id = accepted_task(f, result);
        f.s.tracker_set_result_field(&f.conn, RESULT, "op").unwrap();
        f.s.tracker_link_task(id, &f.conn, "PVTI_mine", "op").unwrap();
        id
    }

    fn state(f: &Fx, task: i64) -> Value {
        f.s.tracker_json(task).unwrap()["writeback"].clone()
    }

    fn make_due(f: &Fx) {
        f.s.db().execute("UPDATE tracker_writebacks SET next_attempt_at=0", []).unwrap();
    }

    fn mails(f: &Fx) -> i64 {
        f.s.db().query_row("SELECT COUNT(*) FROM mail WHERE subject='GitHub update failed'", [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn accepted_outcome_is_written_to_the_one_field_and_confirmed_by_readback() {
        let f = setup(true);
        let task = ready(&f, "All done, shipped");
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "saved");
        assert_eq!(t["writeback"]["label"], "Accepted · saved to GitHub");
        assert_eq!(t["writeback"]["receipt"]["confirmed"], true);
        assert_eq!(t["writeback"]["receipt"]["value_sha256"], sha_hex("All done, shipped"));
        let w = f.world.lock().unwrap();
        assert_eq!(w.field_text.as_deref(), Some("All done, shipped"));
        assert_eq!(w.mutations.len(), 1);
        assert_eq!(w.mutations[0]["field"], RESULT, "only the designated field is written");
        assert_eq!(w.mutations[0]["project"], BOARD);
        assert_eq!(w.mutations[0]["item"], "PVTI_mine");
        drop(w);
        assert_eq!(mails(&f), 0, "success never reaches the Inbox");
        // Idempotent: pumping and syncing again writes nothing more.
        f.s.tracker_pump().unwrap();
        f.s.tracker_sync_task(task).unwrap();
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
        // The local task is untouched.
        let t = f.s.task(task).unwrap();
        assert!(t.reviewed && t.status == "done");
    }

    #[test]
    fn a_value_already_on_the_item_is_not_written_again() {
        let f = setup(true);
        let task = ready(&f, "Same text");
        f.world.lock().unwrap().field_text = Some("Same text".into());
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        assert!(f.world.lock().unwrap().mutations.is_empty());
    }

    #[test]
    fn injected_writeback_fault_retries_once_and_runs_work_once() {
        let f = setup(true);
        let task = ready(&f, "Result");
        let before = f.s.task(task).unwrap();
        let tasks_before = f.s.tasks().unwrap().len();
        f.s.writeback_faults.set(1);
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "pending");
        assert!(t["writeback"]["last_error"].as_str().unwrap().contains("Injected"));
        assert!(f.world.lock().unwrap().mutations.is_empty(), "no GitHub write on the injected attempt");
        assert_eq!(mails(&f), 0);
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "written once");
        assert_eq!(f.s.writeback_faults.take(), None, "the injected failure was used up");
        let after = f.s.task(task).unwrap();
        assert_eq!((after.status, after.reviewed), (before.status, before.reviewed), "acceptance and work untouched");
        assert_eq!(f.s.tasks().unwrap().len(), tasks_before, "no task was rerun or created");
    }

    #[test]
    fn writeback_fault_injection_is_off_unless_the_switch_is_set() {
        for v in [None, Some(""), Some("0"), Some("-3"), Some("many")] {
            assert!(WritebackFaults::from_value(v).take().is_none(), "{v:?}");
        }
        let f = setup(true);
        let task = ready(&f, "Result");
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
    }

    #[test]
    fn injected_writeback_faults_count_down_then_stop() {
        let w = WritebackFaults::from_value(Some("2"));
        assert_eq!(w.take(), Some(1));
        assert_eq!(w.take(), Some(0));
        assert_eq!(w.take(), None);
        assert_eq!(w.take(), None);

        let f = setup(true);
        let task = ready(&f, "Result");
        f.s.writeback_faults.set(2);
        f.s.tracker_sync_task(task).unwrap();
        assert_eq!(state(&f, task)["attempts"], 1);
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "pending");
        assert_eq!(state(&f, task)["attempts"], 2);
        assert!(f.world.lock().unwrap().mutations.is_empty());
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(state(&f, task)["attempts"], 3);
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "written once");
    }

    #[test]
    fn transient_failures_retry_without_rerunning_work_or_reaching_the_inbox() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().fail_mutations = 2;
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "pending");
        assert_eq!(t["writeback"]["label"], "Accepted · GitHub update pending (retrying)");
        assert_eq!(mails(&f), 0);
        // Not due yet: a pump does nothing.
        f.s.tracker_pump().unwrap();
        assert_eq!(f.s.tracker_json(task).unwrap()["writeback"]["attempts"], 1);
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "pending");
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "written once");
        let t = f.s.task(task).unwrap();
        assert!(t.reviewed && t.status == "done", "acceptance and work untouched");
        assert_eq!(f.s.task_json(&t).unwrap()["acceptance"]["accepted"], true);
    }

    #[test]
    fn exhausted_retries_fail_once_to_the_inbox_and_a_retry_recovers() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().fail_mutations = 1000;
        f.s.tracker_sync_task(task).unwrap();
        for _ in 1..MAX_ATTEMPTS {
            assert_eq!(mails(&f), 0, "pending retries stay out of the Inbox");
            make_due(&f);
            f.s.tracker_pump().unwrap();
        }
        let wb = state(&f, task);
        assert_eq!(wb["state"], "failed");
        assert_eq!(wb["label"], "Accepted · GitHub update failed. Needs you.");
        assert_eq!(mails(&f), 1);
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(mails(&f), 1, "reported once");
        assert!(f.world.lock().unwrap().mutations.is_empty());
        // The person fixes GitHub and retries.
        f.world.lock().unwrap().fail_mutations = 0;
        let t = f.s.tracker_retry_task(task, "op").unwrap();
        assert_eq!(t["writeback"]["state"], "saved");
        assert!(f.s.task(task).unwrap().reviewed);
        assert_eq!(f.s.tracker_retry_task(task, "op").unwrap_err().code, "TRACKER_NOTHING_TO_RETRY");
    }

    #[test]
    fn a_stale_proof_after_credential_rotation_fails_without_writing() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.s.rotate_connection_secret(&f.conn, "oauth_refresh_token", "rt-new", "op").unwrap();
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "failed", "re-verification is not something a retry fixes");
        assert!(t["writeback"]["last_error"].as_str().unwrap().contains("re-verify"));
        assert!(f.world.lock().unwrap().mutations.is_empty());
        assert_eq!(mails(&f), 1);
        // After a strict re-verify and a deliberate retry it is written.
        f.s.test_connection(&f.conn).unwrap();
        assert_eq!(f.s.tracker_retry_task(task, "op").unwrap()["writeback"]["state"], "saved");
    }

    #[test]
    fn a_write_that_is_not_visible_yet_is_retried_but_another_value_is_a_conflict() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().ignore_mutation = true;
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "pending", "the old value is still shown: transient");
        assert!(t["writeback"]["last_error"].as_str().unwrap().contains("did not return"));
        assert!(t["writeback"]["receipt"].is_null());
        f.world.lock().unwrap().ignore_mutation = false;
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 2, "it is written again while it still shows the old value");
        // A different value coming back is an outside edit: never overwritten.
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().wrong_readback = true;
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "failed");
        assert!(t["writeback"]["last_error"].as_str().unwrap().contains("not overwritten"));
        assert_eq!(t["writeback"]["conflict"], true);
        let cards = f.s.tracker_failed_cards().unwrap();
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["conflict"], true);
        assert!(cards[0]["result"].as_str().is_some_and(|r| !r.is_empty()), "the accepted result is shown");
        assert!(cards[0].get("field_name").is_some());
        assert!(t["writeback"]["receipt"].is_null());
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "never written over");
    }

    #[test]
    fn a_lost_response_then_an_outside_edit_is_a_conflict_not_a_second_write() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().lose_response = 1;
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "pending");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "the first write did land");
        f.world.lock().unwrap().field_text = Some("Edited by a colleague".into());
        make_due(&f);
        f.s.tracker_pump().unwrap();
        let wb = state(&f, task);
        assert_eq!(wb["state"], "failed");
        assert!(wb["last_error"].as_str().unwrap().contains("not overwritten"));
        assert!(wb["receipt"].is_null());
        let w = f.world.lock().unwrap();
        assert_eq!(w.mutations.len(), 1, "no second mutation");
        assert_eq!(w.field_text.as_deref(), Some("Edited by a colleague"));
        drop(w);
        assert_eq!(mails(&f), 1);
        // Neither does a deliberate retry overwrite it.
        f.s.tracker_retry_task(task, "op").unwrap();
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
        assert_eq!(state(&f, task)["state"], "failed");
    }

    #[test]
    fn a_lost_response_then_no_edit_confirms_without_writing_again() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().lose_response = 1;
        f.s.tracker_sync_task(task).unwrap();
        make_due(&f);
        f.s.tracker_pump().unwrap();
        let wb = state(&f, task);
        assert_eq!(wb["state"], "saved");
        assert_eq!(wb["receipt"]["readback"], "Result");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
    }

    #[test]
    fn a_prior_value_is_remembered_before_the_send_and_still_means_retry() {
        let f = setup(true);
        let task = ready(&f, "New result");
        f.world.lock().unwrap().field_text = Some("Old note".into());
        f.world.lock().unwrap().lose_response = 1;
        f.s.tracker_sync_task(task).unwrap();
        let pre: (i64, Option<String>) = f.s.db().query_row("SELECT pre_known,pre_value FROM tracker_writebacks", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(pre, (1, Some("Old note".into())), "observed before the send");
        f.world.lock().unwrap().field_text = Some("Old note".into()); // the write never showed
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved", "still the value seen before the send: written again");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 2);
    }

    #[test]
    fn result_field_must_be_a_text_field_on_the_board_never_status_and_needs_write_access() {
        let f = setup(true);
        for (field, code) in [
            ("PVTF_status", "TRACKER_FIELD_NOT_TEXT"),
            ("PVTF_statustext", "TRACKER_FIELD_NOT_TEXT"),
            ("PVTF_num", "TRACKER_FIELD_NOT_TEXT"),
            ("PVTF_missing", "TRACKER_FIELD_NOT_FOUND"),
        ] {
            assert_eq!(f.s.tracker_set_result_field(&f.conn, field, "op").unwrap_err().code, code, "{field}");
        }
        assert_eq!(f.s.tracker_set_result_field(&f.conn, "bad id", "op").unwrap_err().code, "BAD_REQUEST");
        let fields = f.s.tracker_board_fields(&f.conn).unwrap();
        assert_eq!(fields.iter().filter(|x| x["usable"] == true).count(), 2);
        // A read-only grant cannot designate a field.
        let ro = setup(false);
        assert_eq!(ro.s.tracker_set_result_field(&ro.conn, RESULT, "op").unwrap_err().code, "BOARD_ACCESS_DENIED");
    }

    #[test]
    fn an_old_receipt_or_failure_never_labels_a_new_destination() {
        // Saved on the first item, then linked to another: nothing is labelled until the new item is written.
        let f = setup(true);
        let task = ready(&f, "Shipped");
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        f.s.tracker_unlink_task(task, "op").unwrap();
        f.s.tracker_link_task(task, &f.conn, "PVTI_other", "op").unwrap();
        assert!(f.s.tracker_json(task).unwrap()["writeback"].is_null(), "the old receipt is for another item");
        // One row per acceptance (#105): the new item is not written automatically, and is never labelled from the old row.
        f.s.tracker_sync_task(task).unwrap();
        assert!(f.s.tracker_json(task).unwrap()["writeback"].is_null());
        // A failure on one item is not shown against the next, and a field change hides the old row.
        let f = setup(true);
        let task = ready(&f, "Shipped");
        f.world.lock().unwrap().wrong_readback = true;
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "failed");
        assert_eq!(f.s.tracker_failed_cards().unwrap().len(), 1);
        f.s.tracker_unlink_task(task, "op").unwrap();
        f.s.tracker_link_task(task, &f.conn, "PVTI_other", "op").unwrap();
        assert!(f.s.tracker_failed_cards().unwrap().is_empty(), "the old failure is not the new destination's");
        assert!(f.s.tracker_json(task).unwrap()["writeback"].is_null());
        f.s.db().execute("UPDATE connection_board_fields SET field_id='PVTF_notes'", []).unwrap();
        f.s.db().execute("UPDATE task_tracker_links SET item_id='PVTI_mine'", []).unwrap();
        assert!(f.s.tracker_failed_cards().unwrap().is_empty(), "a changed field hides the old row too");
    }

    #[test]
    fn items_are_referenced_exactly_and_only_on_the_mapped_board() {
        let f = setup(true);
        let a = accepted_task(&f, "A");
        let b = accepted_task(&f, "B");
        assert_eq!(f.s.tracker_link_task(a, &f.conn, "PVTI_elsewhere", "op").unwrap_err().code, "BOARD_OUT_OF_BOUNDS");
        assert_eq!(f.s.tracker_link_task(a, &f.conn, "not-an-item", "op").unwrap_err().code, "BAD_REQUEST");
        f.s.tracker_link_task(a, &f.conn, "PVTI_mine", "op").unwrap();
        assert_eq!(f.s.tracker_link_task(b, &f.conn, "PVTI_mine", "op").unwrap_err().code, "TRACKER_ITEM_TAKEN");
        assert_eq!(f.s.tracker_json(b).unwrap()["linked"], false);
        // No result field configured: nothing is queued or written.
        f.s.tracker_pump().unwrap();
        assert!(f.s.tracker_json(a).unwrap()["writeback"].is_null());
        assert!(f.world.lock().unwrap().mutations.is_empty());
    }

    #[test]
    fn a_reopened_acceptance_never_writes_its_old_outcome() {
        let f = setup(true);
        let task = ready(&f, "Version one");
        f.world.lock().unwrap().fail_mutations = 1;
        f.s.tracker_sync_task(task).unwrap();
        assert_eq!(state(&f, task)["state"], "pending");
        f.s.task_action_with_review(task, "reopen", None, |_| SessionClose::Keep).unwrap();
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert!(f.world.lock().unwrap().mutations.is_empty(), "the superseded outcome is not written");
        assert!(f.s.tracker_json(task).unwrap()["writeback"].is_null());
        // The re-accepted outcome is written as its own update.
        f.s.complete_task(task, None, "Version two").unwrap();
        f.s.task_action(task, "accept").unwrap();
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        assert_eq!(f.world.lock().unwrap().field_text.as_deref(), Some("Version two"));
    }

    fn row_state(f: &Fx, acceptance_order: i64) -> String {
        f.s.db()
            .query_row("SELECT state FROM tracker_writebacks ORDER BY id LIMIT 1 OFFSET ?1", [acceptance_order], |r| r.get(0))
            .unwrap()
    }

    fn reaccept(f: &Fx, task: i64, result: &str) {
        f.s.task_action_with_review(task, "reopen", None, |_| SessionClose::Keep).unwrap();
        f.s.complete_task(task, None, result).unwrap();
        f.s.task_action(task, "accept").unwrap();
    }

    #[test]
    fn rotation_before_the_mutation_sends_nothing_and_a_fresh_proof_then_writes() {
        let (g, entered, release) = gate("read");
        let f = setup_with(true, Some(g));
        let task = ready(&f, "Result");
        let t1 = { let s = f.s.clone(); in_thread(move || s.tracker_sync_task(task)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        f.s.rotate_connection_secret(&f.conn, "oauth_refresh_token", "rt-new", "op").unwrap();
        release.send(()).unwrap();
        t1.join().unwrap().unwrap();
        assert!(f.world.lock().unwrap().mutations.is_empty(), "no mutation under a stale proof");
        assert_eq!(state(&f, task)["state"], "failed");
        f.s.test_connection(&f.conn).unwrap();
        assert_eq!(f.s.tracker_retry_task(task, "op").unwrap()["writeback"]["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
    }

    #[test]
    fn rotation_after_the_mutation_before_commit_records_no_receipt_and_retries_without_rewriting() {
        let (g, entered, release) = gate("after_mutation");
        let f = setup_with(true, Some(g));
        let task = ready(&f, "Result");
        let t1 = { let s = f.s.clone(); in_thread(move || s.tracker_sync_task(task)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        f.s.rotate_connection_secret(&f.conn, "oauth_refresh_token", "rt-new", "op").unwrap();
        release.send(()).unwrap();
        t1.join().unwrap().unwrap();
        let wb = state(&f, task);
        assert_eq!(wb["state"], "pending", "not confirmed under the old credential");
        assert!(wb["receipt"].is_null());
        f.s.test_connection(&f.conn).unwrap();
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "the value was not written twice");
    }

    #[test]
    fn reopen_and_reaccept_while_an_attempt_is_paused_before_the_mutation() {
        let (g, entered, release) = gate("read");
        let f = setup_with(true, Some(g));
        let task = ready(&f, "Version one");
        let t1 = { let s = f.s.clone(); in_thread(move || s.tracker_sync_task(task)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        reaccept(&f, task, "Version two");
        // The item is busy: the newer update waits instead of racing.
        let mid = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(mid["writeback"]["state"], "pending");
        release.send(()).unwrap();
        t1.join().unwrap().unwrap();
        assert!(f.world.lock().unwrap().mutations.is_empty(), "the old acceptance wrote nothing");
        assert_eq!(row_state(&f, 0), "superseded");
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        assert_eq!(f.world.lock().unwrap().field_text.as_deref(), Some("Version two"));
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
    }

    #[test]
    fn an_old_acceptance_that_already_wrote_is_superseded_and_the_new_value_lands() {
        let (g, entered, release) = gate("after_mutation");
        let f = setup_with(true, Some(g));
        let task = ready(&f, "Version one");
        let t1 = { let s = f.s.clone(); in_thread(move || s.tracker_sync_task(task)) };
        entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
        reaccept(&f, task, "Version two");
        release.send(()).unwrap();
        t1.join().unwrap().unwrap();
        assert_eq!(row_state(&f, 0), "superseded", "never saved");
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        let w = f.world.lock().unwrap();
        assert_eq!(w.field_text.as_deref(), Some("Version two"));
        assert_eq!(w.mutations.len(), 2, "the newer value was written after the older one");
    }

    #[test]
    fn a_reopened_acceptance_shows_no_stale_label() {
        let f = setup(true);
        let task = ready(&f, "Result");
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "saved");
        f.s.task_action_with_review(task, "reopen", None, |_| SessionClose::Keep).unwrap();
        assert!(f.s.tracker_json(task).unwrap()["writeback"].is_null(), "no 'saved to GitHub' for a reopened acceptance");
        // A failed one does not say 'Needs you' either.
        f.s.complete_task(task, None, "Again").unwrap();
        f.s.task_action(task, "accept").unwrap();
        f.s.rotate_connection_secret(&f.conn, "oauth_refresh_token", "rt-new", "op").unwrap();
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "failed");
        f.s.task_action_with_review(task, "reopen", None, |_| SessionClose::Keep).unwrap();
        assert!(f.s.tracker_json(task).unwrap()["writeback"].is_null());
    }

    #[test]
    fn readback_ignores_line_endings_and_pages_through_field_values() {
        let f = setup(true);
        let task = ready(&f, "line one\r\nline two  ");
        {
            let mut w = f.world.lock().unwrap();
            w.field_text = Some("line one\nline two".into());
            w.paged = true;
        }
        let t = f.s.tracker_sync_task(task).unwrap();
        assert_eq!(t["writeback"]["state"], "saved");
        assert_eq!(t["writeback"]["receipt"]["readback"], "line one\nline two", "the receipt carries the normalised readback, not our value");
        assert!(f.world.lock().unwrap().mutations.is_empty(), "found on the second page and equal after normalising");
    }

    #[test]
    fn unauthorised_fails_at_once_and_an_empty_response_is_transient() {
        let f = setup(true);
        let task = ready(&f, "Result");
        {
            let mut w = f.world.lock().unwrap();
            w.fail_mutations = 1;
            w.fail_status = 401;
        }
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "failed", "a 401 is not retried");
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().no_data = true;
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "pending", "no data is treated as transient");
    }

    #[test]
    fn unmapping_the_board_clears_the_link_and_field_and_drops_unclaimed_updates() {
        let f = setup(true);
        let task = ready(&f, "Result");
        f.world.lock().unwrap().fail_mutations = 1;
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "pending");
        f.s.unmap_connection_board(&f.conn, "op").unwrap();
        let t = f.s.tracker_json(task).unwrap();
        assert_eq!(t["linked"], false);
        assert_eq!(row_state(&f, 0), "superseded");
        let fields: i64 = f.s.db().query_row("SELECT COUNT(*) FROM connection_board_fields", [], |r| r.get(0)).unwrap();
        assert_eq!(fields, 0);
    }

    #[test]
    fn remap_unmap_or_a_new_result_field_while_paused_sends_nothing() {
        for case in ["remap", "unmap", "field"] {
            let (g, entered, release) = gate("read");
            let f = setup_with(true, Some(g));
            let task = ready(&f, "Result");
            let t1 = { let s = f.s.clone(); in_thread(move || s.tracker_sync_task(task)) };
            entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            match case {
                "remap" => { f.s.map_connection_board(&f.conn, &json!({"project_id": "PVT_board_b"}), "op").unwrap(); }
                "unmap" => f.s.unmap_connection_board(&f.conn, "op").unwrap(),
                _ => { f.s.tracker_set_result_field(&f.conn, "PVTF_notes", "op").unwrap(); }
            }
            release.send(()).unwrap();
            t1.join().unwrap().unwrap();
            assert!(f.world.lock().unwrap().mutations.is_empty(), "{case}: no mutation sent");
            assert_eq!(row_state(&f, 0), "superseded", "{case}");
            assert_eq!(mails(&f), 0, "{case}: not a failure to report");
            let receipt: Option<String> = f.s.db().query_row("SELECT receipt FROM tracker_writebacks LIMIT 1", [], |r| r.get(0)).unwrap();
            assert!(receipt.is_none(), "{case}: no receipt");
        }
    }

    fn count(f: &Fx, table: &str) -> i64 {
        f.s.db().query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0)).unwrap()
    }

    fn change(f: &Fx, case: &str) {
        match case {
            "remap" => { f.s.map_connection_board(&f.conn, &json!({"project_id": "PVT_board_b"}), "op").unwrap(); }
            "unmap" => f.s.unmap_connection_board(&f.conn, "op").unwrap(),
            "field" => { f.s.tracker_set_result_field(&f.conn, "PVTF_notes", "op").unwrap(); }
            _ => f.s.rotate_connection_secret(&f.conn, "oauth_refresh_token", "rt-new", "op").unwrap(),
        }
    }

    #[test]
    fn a_binding_change_after_the_mutation_or_after_an_equal_read_saves_no_receipt() {
        for (point, preset) in [("after_mutation", false), ("read", true)] {
            for case in ["remap", "unmap", "field"] {
                let (g, entered, release) = gate(point);
                let f = setup_with(true, Some(g));
                let task = ready(&f, "Result");
                if preset {
                    f.world.lock().unwrap().field_text = Some("Result".into());
                }
                let t1 = { let s = f.s.clone(); in_thread(move || s.tracker_sync_task(task)) };
                entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
                change(&f, case);
                release.send(()).unwrap();
                t1.join().unwrap().unwrap();
                let tag = format!("{point}/{case}");
                assert_eq!(row_state(&f, 0), "superseded", "{tag}");
                let receipt: Option<String> = f.s.db().query_row("SELECT receipt FROM tracker_writebacks LIMIT 1", [], |r| r.get(0)).unwrap();
                assert!(receipt.is_none(), "{tag}: no stale receipt");
                assert_eq!(mails(&f), 0, "{tag}: no mail");
                assert_eq!(f.world.lock().unwrap().mutations.len(), if preset { 0 } else { 1 }, "{tag}");
                assert!(f.s.desk().unwrap()["needs_you"].as_array().unwrap().iter().all(|c| c["kind"] != "tracker_failed"), "{tag}");
            }
        }
    }

    #[test]
    fn a_link_checked_before_a_remap_unmap_or_rotation_is_never_saved() {
        for case in ["remap", "unmap", "rotate"] {
            let (g, entered, release) = gate("item");
            let f = setup_with(true, Some(g));
            let task = accepted_task(&f, "Result");
            let t1 = { let s = f.s.clone(); let c = f.conn.clone(); in_thread(move || s.tracker_link_task(task, &c, "PVTI_mine", "op")) };
            entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            change(&f, case);
            release.send(()).unwrap();
            let err = t1.join().unwrap().unwrap_err();
            assert_eq!(err.code, if case == "rotate" { "BOARD_REVERIFY_REQUIRED" } else { "TRACKER_BINDING_CHANGED" }, "{case}");
            assert_eq!(count(&f, "task_tracker_links"), 0, "{case}: nothing brought back");
        }
    }

    #[test]
    fn a_result_field_checked_before_a_remap_unmap_or_rotation_is_never_saved() {
        for case in ["remap", "unmap", "rotate"] {
            let (g, entered, release) = gate("fields");
            let f = setup_with(true, Some(g));
            let t1 = { let s = f.s.clone(); let c = f.conn.clone(); in_thread(move || s.tracker_set_result_field(&c, RESULT, "op")) };
            entered.recv_timeout(std::time::Duration::from_secs(10)).unwrap();
            change(&f, case);
            release.send(()).unwrap();
            let err = t1.join().unwrap().unwrap_err();
            assert_eq!(err.code, if case == "rotate" { "BOARD_REVERIFY_REQUIRED" } else { "TRACKER_BINDING_CHANGED" }, "{case}");
            assert_eq!(count(&f, "connection_board_fields"), 0, "{case}: nothing brought back");
        }
    }

    fn failed_cards(f: &Fx) -> Vec<Value> {
        f.s.desk().unwrap()["needs_you"].as_array().unwrap().iter().filter(|c| c["kind"] == "tracker_failed").cloned().collect()
    }

    #[test]
    fn a_failed_writeback_is_one_needs_you_entry_until_it_is_retried_or_reopened() {
        let f = setup(true);
        let task = ready(&f, "Result");
        // Pending: nothing for the person yet.
        f.world.lock().unwrap().fail_mutations = 1;
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "pending");
        assert!(failed_cards(&f).is_empty(), "pending shows nothing");
        // Failed: exactly one entry, however often the desk is read or pumped.
        {
            let mut w = f.world.lock().unwrap();
            w.fail_mutations = 1;
            w.fail_status = 401;
        }
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "failed");
        make_due(&f);
        f.s.tracker_pump().unwrap();
        let cards = failed_cards(&f);
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0]["task_id"], task);
        assert!(cards[0]["project_id"].is_number(), "stamped with its project like every card");
        assert!(!cards[0]["detail"].as_str().unwrap().is_empty());
        let grouped = f.s.desk().unwrap()["grouped_needs"].to_string();
        assert!(grouped.contains("Retry the GitHub update"), "it joins the task's checklist");
        // A successful retry clears it.
        let t = f.s.tracker_retry_task(task, "op").unwrap();
        assert_eq!(t["writeback"]["state"], "saved");
        assert!(failed_cards(&f).is_empty(), "saved shows nothing");
        // A failed row then a reopen clears it too.
        let f = setup(true);
        let task = ready(&f, "Result");
        f.s.rotate_connection_secret(&f.conn, "oauth_refresh_token", "rt-new", "op").unwrap();
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "failed");
        assert_eq!(failed_cards(&f).len(), 1);
        f.s.task_action_with_review(task, "reopen", None, |_| SessionClose::Keep).unwrap();
        assert!(failed_cards(&f).is_empty(), "a reopen clears a stale alert");
    }

    // ---- Retry identity invariants (#94 / #95 evidence gap) -------------

    /// Give the task a real earlier attempt (session, run, task_attempts row) so
    /// "no new attempt, run or session" is asserted against something that exists.
    fn seed_attempt(f: &Fx, task: i64) {
        let c = f.s.db();
        let ws: i64 = c.query_row("SELECT workspace_id FROM tasks WHERE id=?1", [task], |r| r.get(0)).unwrap();
        c.execute(
            "INSERT INTO sessions(id,name,workspace_id,origin,tool,permissions,state,created_at,updated_at)
             VALUES('s-seed','Seed',?1,'launched','copilot','guarded','idle',1,1)",
            [ws],
        )
        .unwrap();
        c.execute("INSERT INTO runs(id,session_id,kind,prompt,started_at,ended_at,outcome) VALUES(700,'s-seed','task','p',1,2,'succeeded')", []).unwrap();
        c.execute("INSERT INTO task_attempts(task_id,attempt_no,run_id,started_at,ended_at,status) VALUES(?1,1,700,1,2,'succeeded')", [task]).unwrap();
    }

    /// Every identity a retry must leave alone, as plain data.
    fn identities(f: &Fx, task: i64) -> Value {
        let c = f.s.db();
        let ids = |sql: &str| -> Vec<i64> {
            let mut st = c.prepare(sql).unwrap();
            st.query_map([task], |r| r.get(0)).unwrap().map(|x| x.unwrap()).collect()
        };
        let count = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
        let wb: Vec<(i64, i64)> = {
            let mut st = c.prepare("SELECT id,acceptance_id FROM tracker_writebacks WHERE task_id=?1 ORDER BY id").unwrap();
            st.query_map([task], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().map(|x| x.unwrap()).collect()
        };
        json!({
            "tasks": count("SELECT COUNT(*) FROM tasks"),
            "task_id": ids("SELECT id FROM tasks WHERE id=?1"),
            "attempts": ids("SELECT id FROM task_attempts WHERE task_id=?1 ORDER BY id"),
            "runs": count("SELECT COUNT(*) FROM runs"),
            "sessions": count("SELECT COUNT(*) FROM sessions"),
            "acceptances": ids("SELECT id FROM task_acceptances WHERE task_id=?1 ORDER BY id"),
            "writebacks": wb,
        })
    }

    fn assert_done_reviewed_accepted(f: &Fx, task: i64) {
        let t = f.s.task(task).unwrap();
        assert!(t.reviewed && t.status == "done", "the task stays done and reviewed");
        assert_eq!(f.s.task_json(&t).unwrap()["acceptance"]["accepted"], true);
    }

    #[test]
    fn automatic_retry_keeps_every_identity_and_reruns_nothing() {
        let f = setup(true);
        let task = ready(&f, "Result");
        seed_attempt(&f, task);
        f.world.lock().unwrap().fail_mutations = 2;
        let mut seen = vec![];
        assert_eq!(f.s.tracker_sync_task(task).unwrap()["writeback"]["state"], "pending");
        seen.push(state(&f, task)["state"].as_str().unwrap().to_owned());
        let before = identities(&f, task);
        assert_eq!(before["attempts"].as_array().unwrap().len(), 1);
        assert_eq!(before["acceptances"].as_array().unwrap().len(), 1);
        assert_eq!(before["writebacks"].as_array().unwrap().len(), 1);
        assert_eq!(before["writebacks"][0][1], before["acceptances"][0], "the row belongs to the one acceptance");
        for _ in 0..2 {
            make_due(&f);
            f.s.tracker_pump().unwrap();
            seen.push(state(&f, task)["state"].as_str().unwrap().to_owned());
            assert_eq!(identities(&f, task), before, "identities unchanged after each automatic retry");
        }
        assert_eq!(seen, ["pending", "pending", "saved"]);
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "exactly one successful mutation");
        assert_done_reviewed_accepted(&f, task);
    }

    #[test]
    fn manual_retry_keeps_every_identity_and_reruns_nothing() {
        let f = setup(true);
        let task = ready(&f, "Result");
        seed_attempt(&f, task);
        f.world.lock().unwrap().fail_mutations = 1000;
        f.s.tracker_sync_task(task).unwrap();
        for _ in 1..MAX_ATTEMPTS {
            make_due(&f);
            f.s.tracker_pump().unwrap();
        }
        assert_eq!(state(&f, task)["state"], "failed");
        assert!(f.world.lock().unwrap().mutations.is_empty());
        let before = identities(&f, task);
        assert_eq!(before["attempts"].as_array().unwrap().len(), 1);
        assert_eq!(before["acceptances"].as_array().unwrap().len(), 1);
        assert_eq!(before["writebacks"].as_array().unwrap().len(), 1);

        // The retry itself meets one more transient failure: failed -> pending.
        f.world.lock().unwrap().fail_mutations = 1;
        let t = f.s.tracker_retry_task(task, "op").unwrap();
        assert_eq!(t["writeback"]["state"], "pending");
        assert_eq!(t["writeback"]["attempts"], 1, "a fresh attempt budget");
        assert_eq!(identities(&f, task), before);
        // ... and then pending -> saved.
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(identities(&f, task), before, "no new task, attempt, run, session, acceptance or writeback row");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "exactly one successful mutation");
        assert_done_reviewed_accepted(&f, task);
        assert_eq!(f.s.tracker_retry_task(task, "op").unwrap_err().code, "TRACKER_NOTHING_TO_RETRY");
        assert_eq!(identities(&f, task), before);
    }

    fn post(app: &crate::app::Shared, path: &str, auth: bool) -> (u16, Value) {
        use tower::ServiceExt;
        let mut req = axum::http::Request::builder().method("POST").uri(path).header("host", "127.0.0.1:1").header("content-type", "application/json");
        if auth {
            req = req.header("authorization", "Bearer x");
        }
        let (app, req) = (app.clone(), req.body(axum::body::Body::from("{}")).unwrap());
        // The route works on a blocking thread, so the GitHub seam must reach those threads too.
        let base = crate::github::TEST_BASE.with(|b| b.borrow().clone());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .on_thread_start(move || crate::github::TEST_BASE.with(|b| *b.borrow_mut() = base.clone()))
            .build()
            .unwrap();
        rt.block_on(async {
            let res = crate::web::router(app).oneshot(req).await.unwrap();
            let status = res.status().as_u16();
            let bytes = axum::body::to_bytes(res.into_body(), usize::MAX).await.unwrap();
            (status, serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes))))
        })
    }

    #[test]
    fn retry_route_needs_an_operator_and_keeps_every_identity() {
        use crate::{app::{App, Tokens}, runner::Runner};
        let f = setup(true);
        let task = ready(&f, "Result");
        seed_attempt(&f, task);
        let tokens = Arc::new(Tokens::default());
        let runner = Runner::new(f.s.clone(), tokens.clone(), 1);
        let app: crate::app::Shared = Arc::new(App { store: f.s.clone(), runner, tokens, port: 1, operator_token: "x".into(),
            stream_tickets: Default::default(), closing: tokio::sync::watch::channel(false).1 });
        let url = format!("/api/tasks/{task}/tracker/retry");

        // Drive the writeback to failed.
        f.world.lock().unwrap().fail_mutations = 1000;
        f.s.tracker_sync_task(task).unwrap();
        for _ in 1..MAX_ATTEMPTS {
            make_due(&f);
            f.s.tracker_pump().unwrap();
        }
        assert_eq!(state(&f, task)["state"], "failed");
        let before = identities(&f, task);

        // No operator session: refused, and nothing changes.
        let (status, body) = post(&app, &url, false);
        assert!(status == 401 || status == 403, "{status} {body}");
        assert_eq!(state(&f, task)["state"], "failed");
        assert_eq!(identities(&f, task), before);

        // Operator session: failed -> pending (one more transient failure) ...
        f.world.lock().unwrap().fail_mutations = 1;
        let (status, body) = post(&app, &url, true);
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["tracker"]["writeback"]["state"], "pending");
        assert_eq!(identities(&f, task), before);
        // ... then pending -> saved.
        make_due(&f);
        f.s.tracker_pump().unwrap();
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(identities(&f, task), before, "no new task, attempt, run, session, acceptance or writeback row");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1, "exactly one successful mutation");
        assert_done_reviewed_accepted(&f, task);

        // Nothing failed any more: the documented error, and still nothing changes.
        let (status, body) = post(&app, &url, true);
        assert_eq!(status, 409, "{body}");
        assert!(body.to_string().contains("TRACKER_NOTHING_TO_RETRY"), "{body}");
        // A task that was never linked has nothing to retry either.
        let (status, body) = post(&app, &format!("/api/tasks/{}/tracker/retry", accepted_task(&f, "Other")), true);
        assert_eq!(status, 409, "{body}");
        assert!(body.to_string().contains("TRACKER_NOTHING_TO_RETRY"), "{body}");
        assert_eq!(state(&f, task)["state"], "saved");
        assert_eq!(f.world.lock().unwrap().mutations.len(), 1);
    }
}
