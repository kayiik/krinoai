//! Persisted, fenced operator decisions and directory grants.
#![allow(dead_code)] // Consumed by the M4 launch and operator API tasks.
use super::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApprovalRow {
    pub id: String,
    pub decision_id: String,
    pub scope_kind: String,
    pub target: String,
    pub session_id: Option<String>,
    pub task_id: Option<i64>,
    pub workspace_id: Option<i64>,
    pub agent_id: Option<String>,
    pub reason: String,
    pub status: String,
    pub max_uses: Option<i64>,
    pub uses: i64,
    pub expires_at: Option<i64>,
    pub decided_at: Option<i64>,
    pub decision_note: Option<String>,
    pub created_at: i64,
}

#[derive(Clone, Debug)]
pub struct NewApproval {
    pub scope_kind: String,
    pub target: String,
    pub session_id: Option<String>,
    pub task_id: Option<i64>,
    pub workspace_id: Option<i64>,
    pub agent_id: Option<String>,
    pub reason: String,
    pub minutes: Option<i64>,
}

#[derive(Clone, Debug)]
pub enum ApprovalDecision {
    Approve { expires_at: Option<i64>, max_uses: Option<i64>, add_to_project_dirs: bool },
    Deny { note: String },
    Revoke,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunGrants {
    pub allowed_dirs: Vec<String>,
    pub allow_git_push: bool,
    pub allow_external_publish: bool,
    pub consumed_approval_ids: Vec<String>,
}

pub const DIR_TRUST_DISCLOSURE: &str =
    "Directory access grants read and write file access and loads .github/skills and .github/agents as trusted configuration.";

const MCP_ASSISTANT_MESSAGE_TARGET: &str = concat!(
    "POST /api/assistant/message\n{}\nCanonical directories:\n\n",
    "Exact request and effective authority are privately fingerprinted; message/configuration contents are not copied here.",
);

fn check_supported_scope(kind: &str) -> Result<()> {
    if matches!(kind, "git_push" | "external_publish") {
        return Err(Error::new(400, "UNSUPPORTED_APPROVAL_SCOPE",
            "Target-scoped publication is not supported by the native runner. No grant was created or consumed. Ask the operator to publish separately; legacy explicit operator allow_publish is run-wide, not a target-scoped approval."));
    }
    Ok(())
}

std::thread_local! {
    static MUTATION_AUTHORITY: std::cell::RefCell<Option<Value>> = const { std::cell::RefCell::new(None) };
}

fn cli_directory(path: &str) -> String {
    if let Some(unc) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{unc}")
    } else {
        path.strip_prefix(r"\\?\").unwrap_or(path).to_owned()
    }
}

pub fn canonicalize_existing_dir(raw: &str) -> Result<String> {
    if raw.trim().is_empty() {
        return Err(bad("directory is required"));
    }
    let path = std::fs::canonicalize(raw.trim())
        .map_err(|e| bad(format!("Cannot access directory {raw}: {e}")))?;
    if !path.is_dir() {
        return Err(bad(format!("Not a directory: {raw}")));
    }
    let path = path.to_str().ok_or_else(|| bad("directory must be valid Unicode"))?;
    Ok(cli_directory(path))
}

pub(crate) fn canonical_dirs(dirs: &[String]) -> Result<Vec<String>> {
    let mut result = vec![];
    for dir in dirs {
        let canonical = canonicalize_existing_dir(dir)?;
        if !result.contains(&canonical) {
            result.push(canonical);
        }
    }
    Ok(result)
}

const APPROVAL_COLS: &str = "id,decision_id,scope_kind,target,session_id,task_id,workspace_id,agent_id,reason,status,max_uses,uses,expires_at,decided_at,decision_note,created_at";

fn approval_row(r: &rusqlite::Row) -> rusqlite::Result<ApprovalRow> {
    Ok(ApprovalRow {
        id: r.get(0)?, decision_id: r.get(1)?, scope_kind: r.get(2)?, target: r.get(3)?,
        session_id: r.get(4)?, task_id: r.get(5)?, workspace_id: r.get(6)?, agent_id: r.get(7)?,
        reason: r.get(8)?, status: r.get(9)?, max_uses: r.get(10)?, uses: r.get(11)?,
        expires_at: r.get(12)?, decided_at: r.get(13)?, decision_note: r.get(14)?, created_at: r.get(15)?,
    })
}

impl ApprovalRow {
    fn expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }

    fn available(&self, now: i64) -> bool {
        self.status == "approved" && !self.expired(now)
            && self.max_uses.is_none_or(|max| self.uses < max)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id":self.id, "decision_id":self.decision_id, "scope_kind":self.scope_kind,
            "target":if self.scope_kind=="api_mutation" && self.target.contains("\neffective_authority=") {
                "Legacy private equality input withheld; request a fresh approval"
            } else { &self.target }, "session_id":self.session_id, "task_id":self.task_id,
            "workspace_id":self.workspace_id, "agent_id":self.agent_id, "reason":self.reason,
            "status":self.status, "max_uses":self.max_uses, "uses":self.uses,
            "expires_at":opt_time(self.expires_at), "decided_at":opt_time(self.decided_at),
            "decision_note":self.decision_note, "created_at":rfc3339(self.created_at),
            "trust_disclosure":if self.scope_kind=="dir_access" ||
                (self.scope_kind=="api_mutation" && self.target.contains(DIR_TRUST_DISCLOSURE)) {
                Some(DIR_TRUST_DISCLOSURE)
            } else { None },
        })
    }
}

impl Store {
    pub(crate) fn retire_mission_grants_in(c: &Connection, task: i64, now: i64) -> Result<()> {
        let mut st = c.prepare(&format!("WITH RECURSIVE team(id) AS (
            SELECT ?1 UNION SELECT t.id FROM tasks t JOIN team p ON t.parent_id=p.id)
            SELECT {APPROVAL_COLS} FROM approvals WHERE scope_kind='dir_access'
            AND task_id IN (SELECT id FROM team) AND status IN ('pending','approved')
            AND (max_uses IS NULL OR max_uses>0)
            AND NOT EXISTS(SELECT 1 FROM meta WHERE key='project-grant:'||approvals.id)
            ORDER BY id"))?;
        let rows = st.query_map([task], approval_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        for a in rows {
            c.execute("UPDATE approvals SET status='revoked',decided_at=?2,
                decision_note='Mission lifetime ended' WHERE id=?1", params![a.id,now])?;
            Self::audit_in(c,"system","approval.mission_ended",&a.id,
                &Self::approval_in(c,&a.id)?.to_json().to_string())?;
        }
        Ok(())
    }

    fn hash_queries_in(c: &Connection, queries: &[&str]) -> Result<String> {
        let mut hash=Sha256::new();
        for sql in queries {
            hash.update(sql.as_bytes());
            let mut statement=c.prepare(sql)?;
            for row in statement.query_map([],|r|r.get::<_,String>(0))? {
                let row=row?;
                hash.update((row.len() as u64).to_le_bytes());
                hash.update(row.as_bytes());
            }
        }
        Ok(format!("{:x}",hash.finalize()))
    }

    fn directory_authority_binding(path: &str) -> Value {
        match canonicalize_existing_dir(path) {
            Ok(canonical)=>json!({"canonical":canonical}),
            Err(error)=>json!({"unavailable":error.code}),
        }
    }

    fn launch_configuration_in(c: &Connection) -> Result<String> {
        let configuration=Self::hash_queries_in(c,&[
            "SELECT value FROM meta WHERE key='settings'",
            "SELECT json_array(id,name,role,tool,model,permissions,mode,archived,workspace_id,allowed_dirs,instructions,mcp_off) FROM agents ORDER BY id",
            "SELECT json_array(agent_id,addon_id) FROM agent_addons ORDER BY agent_id,addon_id",
            "SELECT json_array(id,version,path,contents,source) FROM addons ORDER BY id",
            "SELECT json_array(id,target,session_id,task_id,workspace_id,agent_id,status,max_uses,
                CASE WHEN max_uses IS NULL OR uses<max_uses THEN 1 ELSE 0 END,expires_at)
                FROM approvals WHERE scope_kind='dir_access' ORDER BY id",
        ])?;
        let mut hash=Sha256::new();
        hash.update(configuration.as_bytes());
        let mut statement=c.prepare(&format!("SELECT {APPROVAL_COLS} FROM approvals WHERE scope_kind='dir_access' ORDER BY id"))?;
        for approval in statement.query_map([],approval_row)? {
            let approval=approval?;
            let canonical=if approval.available(now_ms()) {
                Some(Self::directory_authority_binding(&approval.target))
            } else {None};
            let capability=json!([approval.id,canonical]).to_string();
            hash.update((capability.len() as u64).to_le_bytes());
            hash.update(capability.as_bytes());
        }
        Ok(format!("{:x}",hash.finalize()))
    }

    pub(crate) fn authorized_work_snapshot_in(c: &Connection) -> Result<std::collections::BTreeMap<String,String>> {
        let mut rows=std::collections::BTreeMap::new();
        for (kind,sql) in [
            ("session","SELECT id,json_array(workspace_id,tool,model,permissions,agent_id,task_id,env,pending_parts,pending_prompt,pending_publish) FROM sessions"),
            ("task","SELECT CAST(id AS TEXT),json_array(workspace_id,agent_id,tool,model,permissions,isolation,parent_id,status,auto,workflow_step_run_id,stance,extra_addons,inherited_fields,
                (SELECT value FROM meta WHERE key='task-assignment:'||tasks.id)) FROM tasks"),
            ("schedule","SELECT id,json_array(workspace_id,agent_id,tool,model,permissions,spec,revision) FROM schedules"),
            ("workflow","SELECT id,json_array(workspace_id,definition) FROM workflow_runs"),
            ("routine","SELECT id,json_array(workspace_id,agent_id,mission,repeat,conversation,revision) FROM routines"),
        ] {
            let mut st=c.prepare(sql)?;
            for row in st.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))? {
                let (id,fields)=row?;
                rows.insert(format!("{kind}:{id}"),format!("{:x}",Sha256::digest(fields.as_bytes())));
            }
        }
        Ok(rows)
    }

    pub(crate) fn approved_watch_mutation() -> bool {
        MUTATION_AUTHORITY.with(|slot|slot.borrow().as_ref().is_some_and(|v|v["approved"]==true))
    }

    const MCP_ASSISTANT_MESSAGE_SCOPE: &'static str = "operator_mcp_assistant_message";

    fn mcp_assistant_message_receipt_scope(key_id: &str) -> Value {
        json!([Self::MCP_ASSISTANT_MESSAGE_SCOPE, key_id])
    }

    pub(super) fn is_mcp_assistant_message() -> bool {
        MUTATION_AUTHORITY.with(|slot| slot.borrow().as_ref()
            .is_some_and(|scope| scope.get(Self::MCP_ASSISTANT_MESSAGE_SCOPE).is_some()))
    }

    pub(crate) fn message_authority() -> Value {
        MUTATION_AUTHORITY.with(|slot| {
            let scope = slot.borrow();
            if let Some(key_id) = scope.as_ref().and_then(|v| v[Self::MCP_ASSISTANT_MESSAGE_SCOPE]["key_id"].as_str()) {
                // Receipt identity is stable across dispatch and watch changes, but not across keys.
                Self::mcp_assistant_message_receipt_scope(key_id)
            } else {
                json!(scope.as_ref())
            }
        })
    }

    pub(crate) fn execution_authority_in(c: &Connection, key: &str) -> Result<String> {
        let (kind,id)=key.split_once(':').ok_or_else(||internal("Invalid deferred authority key"))?;
        if kind=="channel" && id=="all" {
            let mut workspaces=c.prepare("SELECT path,COALESCE(allowed_dirs,'[]') FROM workspaces ORDER BY id")?;
            let mut hash=Sha256::new();
            hash.update(Self::launch_configuration_in(c)?.as_bytes());
            for row in workspaces.query_map([],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))? {
                let (path,dirs)=row?;
                let encoded=json!([path,Self::directory_authority_binding(&path),dirs]).to_string();
                hash.update((encoded.len() as u64).to_le_bytes());
                hash.update(encoded.as_bytes());
            }
            return Ok(format!("{:x}",hash.finalize()));
        }
        let sql=match kind {
            "session" => "SELECT w.path,COALESCE(w.allowed_dirs,'[]'),json_array(s.tool,s.model,s.permissions,s.agent_id,s.task_id,s.env)
                FROM sessions s JOIN workspaces w ON w.id=s.workspace_id WHERE s.id=?1",
            "task" => "SELECT w.path,COALESCE(w.allowed_dirs,'[]'),json_array(t.agent_id,t.tool,t.model,t.permissions,t.isolation,t.parent_id,
                (SELECT value FROM meta WHERE key='task-assignment:'||t.id)) ||
                CASE WHEN t.stance IS NOT NULL OR t.extra_addons!='[]' THEN json_array(t.stance,t.extra_addons) ELSE '' END ||
                CASE WHEN t.inherited_fields!=0 THEN json_array(t.inherited_fields) ELSE '' END
                FROM tasks t JOIN workspaces w ON w.id=t.workspace_id WHERE t.id=?1",
            "schedule" => "SELECT w.path,COALESCE(w.allowed_dirs,'[]'),json_array(s.agent_id,s.tool,s.model,s.permissions,
                CASE WHEN json_type(s.spec,'$.env')='object' THEN json_extract(s.spec,'$.env') ELSE '{}' END,
                COALESCE(json_extract(s.spec,'$.fresh_conversation'),1),
                json_extract(s.spec,'$.max_minutes'),json_extract(s.spec,'$.pause_after_failures'),s.made_by)
                FROM schedules s JOIN workspaces w ON w.id=s.workspace_id WHERE s.id=?1",
            "workflow" => "SELECT w.path,COALESCE(w.allowed_dirs,'[]'),r.definition
                FROM workflow_runs r JOIN workspaces w ON w.id=r.workspace_id WHERE r.id=?1",
            "routine" => "SELECT w.path,COALESCE(w.allowed_dirs,'[]'),json_array(r.agent_id,r.mission,r.repeat,r.conversation,r.revision)
                FROM routines r JOIN workspaces w ON w.id=r.workspace_id WHERE r.id=?1",
            _ => return Err(internal("Unclassified deferred authority")),
        };
        let (workspace,dirs,fields):(String,String,String)=c.query_row(sql,[id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
        let canonical=canonicalize_existing_dir(&workspace).map_err(|_|conflict(
            "APPROVAL_CONTEXT_CHANGED","Approved workspace is no longer available; explicit recovery required"))?;
        let encoded=json!([Self::launch_configuration_in(c)?,workspace,canonical,dirs,fields]).to_string();
        Ok(format!("{:x}",Sha256::digest(encoded.as_bytes())))
    }

    pub(crate) fn stamp_authorized_work_in(c: &Connection, before: &std::collections::BTreeMap<String,String>) -> Result<()> {
        for (key,value) in Self::authorized_work_snapshot_in(c)? {
            if before.get(&key)!=Some(&value) {
                if key.starts_with("schedule:") && c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                    [format!("approved-work:{key}")],|r|r.get::<_,bool>(0))? {
                    continue;
                }
                let fingerprint=Self::execution_authority_in(c,&key)?;
                c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",
                    params![format!("approved-work:{key}"),fingerprint])?;
            }
        }
        Ok(())
    }

    pub(crate) fn check_authorized_work_in(c: &Connection, kind: &str, id: &str) -> Result<()> {
        let key=format!("{kind}:{id}");
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("approved-work:{key}")],|r|r.get(0)).optional()?;
        if let Some(saved)=saved {
            if kind=="schedule" && Self::optional_schedule_in(c,id)?.is_none() {
                return Err(conflict("APPROVAL_CONTEXT_CHANGED","Approved schedule is no longer available"));
            }
            if saved!=Self::execution_authority_in(c,&key)? {
                return Err(conflict("APPROVAL_CONTEXT_CHANGED",
                    "Approved launch authority changed. Work is held; explicitly recover or request a new decision."));
            }
        }
        Ok(())
    }

    pub fn hold_stale_authorized_work(&self, kind: &str, id: &str) -> Result<bool> {
        self.tx(|c| {
            match Self::check_authorized_work_in(c,kind,id) {
                Ok(()) => return Ok(false),
                Err(error) if error.code=="APPROVAL_CONTEXT_CHANGED" => {},
                Err(error) => return Err(error),
            }
            match kind {
                "schedule" => { c.execute("UPDATE schedules SET enabled=0 WHERE id=?1",[id])?; },
                "task" => { c.execute("UPDATE tasks SET auto=0,note='Approval context changed; explicit operator recovery required' WHERE id=?1",[id])?; },
                "session" => { c.execute("UPDATE sessions SET state='needs_you',waiting='approval_context',
                    activity='Approval context changed; explicit operator recovery required' WHERE id=?1",[id])?; },
                _ => return Err(internal("Unclassified authority hold")),
            }
            Self::audit_in(c,"system","approval.context_held",id,kind)?;
            Ok(true)
        })
    }

    pub(crate) fn inherit_authorized_work_in(c: &Connection, from_kind: &str, from: &str, to_kind: &str, to: &str) -> Result<()> {
        let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
            [format!("approved-work:{from_kind}:{from}")],|r|r.get(0))?;
        if exists {
            Self::check_authorized_work_in(c,from_kind,from)?;
            let fingerprint=Self::execution_authority_in(c,&format!("{to_kind}:{to}"))?;
            c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",
                params![format!("approved-work:{to_kind}:{to}"),fingerprint])?;
        }
        Ok(())
    }

    pub(crate) fn restamp_authorized_work_in(c: &Connection, kind: &str, id: &str) -> Result<()> {
        let key=format!("approved-work:{kind}:{id}");
        let exists:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",[&key],|r|r.get(0))?;
        if exists {
            c.execute("UPDATE meta SET value=?2 WHERE key=?1",
                params![key,Self::execution_authority_in(c,&format!("{kind}:{id}"))?])?;
        }
        Ok(())
    }

    pub(crate) fn explicit_operator_recovery_in(c: &Connection, session: &str, text: &str) -> Result<()> {
        if !text.trim().is_empty() {
            Self::recover_native_authority_hold_in(c,session)?;
            Self::renew_deferred_inputs_in(c,session)?;
            Self::clear_operator_work_hold_in(c,"session",session)?;
            if let Some(task)=Self::current_task_in(c,&Self::session_in(c,session)?)? {
                Self::clear_operator_work_hold_in(c,"task",&task.id.to_string())?;
            }
        }
        Ok(())
    }

    pub(crate) fn clear_operator_work_hold_in(c: &Connection, kind: &str, id: &str) -> Result<()> {
        if Self::approved_watch_mutation() {
            Self::restamp_authorized_work_in(c,kind,id)?;
        } else {
            c.execute("DELETE FROM meta WHERE key=?1",[format!("approved-work:{kind}:{id}")])?;
        }
        Ok(())
    }

    pub(crate) fn with_mutation_authority<T>(authority: Option<Value>, f: impl FnOnce() -> Result<T>) -> Result<T> {
        struct Restore(Option<Value>);
        impl Drop for Restore {
            fn drop(&mut self) {
                MUTATION_AUTHORITY.with(|slot| { slot.replace(self.0.take()); });
            }
        }
        let _restore = Restore(MUTATION_AUTHORITY.with(|slot| slot.replace(authority)));
        f()
    }

    pub(crate) fn mutation_authority_in(c: &Connection) -> Result<Value> {
        Self::mutation_authority_with_resolver_in(c, |path| {
            std::fs::canonicalize(path).ok().map(|p|p.to_string_lossy().to_string())
        })
    }

    fn mutation_authority_with_resolver_in(
        c: &Connection, mut resolve: impl FnMut(&str) -> Option<String>,
    ) -> Result<Value> {
        let mut hash = Sha256::new();
        hash.update(Self::launch_configuration_in(c)?.as_bytes());
        let mut workspace_snapshot = Vec::new();
        let mut st=c.prepare("SELECT path FROM workspaces ORDER BY id")?;
        for path in st.query_map([],|r|r.get::<_,String>(0))? {
            let path=path?;
            let canonical=resolve(&path);
            let encoded=json!([path,canonical]).to_string();
            workspace_snapshot.extend_from_slice(&(encoded.len() as u64).to_le_bytes());
            workspace_snapshot.extend_from_slice(encoded.as_bytes());
        }
        for sql in [
            "SELECT COALESCE(value,'{}') FROM meta WHERE key='settings'",
            "SELECT json_array(id,tool,model,permissions,archived,workspace_id,allowed_dirs,instructions,mcp_off,mode) FROM agents ORDER BY id",
            "SELECT json_array(agent_id,addon_id) FROM agent_addons ORDER BY agent_id,addon_id",
            "SELECT json_array(id,version,path,contents,source) FROM addons ORDER BY id",
            "SELECT json_array(id,path,allowed_dirs) FROM workspaces ORDER BY id",
            "SELECT json_array(id,workspace_id,tool,model,permissions,agent_id,task_id) FROM sessions WHERE agent_id IS NULL OR agent_id<>'assistant' ORDER BY id",
            "SELECT json_array(r.id,r.session_id,r.task_id,r.ended_at,r.outcome,r.exit_code,r.activated_at,
                (SELECT value FROM meta WHERE key='activation-pending:'||r.id),
                (SELECT value FROM meta WHERE key='native-identity:'||r.id))
                FROM runs r JOIN sessions s ON s.id=r.session_id
                WHERE s.agent_id IS NULL OR s.agent_id<>'assistant' ORDER BY r.id",
            "SELECT json_array(id,workspace_id,agent_id,tool,model,permissions,owner_session,parent_id,
                (SELECT value FROM meta WHERE key='task-assignment:'||tasks.id)) FROM tasks ORDER BY id",
            "SELECT json_array(id,workspace_id,agent_id,tool,model,permissions,revision) FROM schedules ORDER BY id",
            "SELECT json_array(id,revision) FROM routines ORDER BY id",
            "SELECT json_array(id,session_id,context) FROM operator_messages WHERE delivered_at IS NULL ORDER BY id",
            "SELECT json_array(id,to_session,to_task) FROM mail WHERE to_session IS NOT NULL OR to_task IS NOT NULL ORDER BY id",
            "SELECT json_array(key,value) FROM meta WHERE key LIKE 'input-authority:%' ORDER BY key",
        ] {
            let mut st = c.prepare(sql)?;
            hash.update(sql.as_bytes());
            for row in st.query_map([], |r| r.get::<_, String>(0))? {
                let row = row?;
                hash.update((row.len() as u64).to_le_bytes());
                hash.update(row.as_bytes());
            }
            // Replay the snapshot at every original position to preserve the hash format.
            hash.update(&workspace_snapshot);
        }
        Ok(json!({"fingerprint":format!("{:x}", hash.finalize())}))
    }

    pub(crate) fn check_mutation_authority_in(c: &Connection) -> Result<()> {
        MUTATION_AUTHORITY.with(|slot| {
            if let Some(expected) = slot.borrow().as_ref() {
                Self::check_mcp_assistant_message_gate_in(c, expected)?;
                if expected["fingerprint"] != Self::mutation_authority_in(c)?["fingerprint"] {
                    return Err(conflict("APPROVAL_CONTEXT_CHANGED",
                        "Effective dispatch, workspace trust or assignment changed; request approval again"));
                }
                if let Some(operands) = expected["operands"].as_array() {
                    for operand in operands {
                        if canonicalize_existing_dir(operand[0].as_str().ok_or_else(|| internal("Invalid authority operand"))?)?
                            != operand[1].as_str().ok_or_else(|| internal("Invalid canonical authority operand"))? {
                            return Err(conflict("APPROVAL_CONTEXT_CHANGED","Workspace target changed; request approval again"));
                        }
                    }
                }
            }
            Ok(())
        })
    }

    pub(super) fn check_mcp_assistant_message_replay_in(c: &Connection) -> Result<()> {
        MUTATION_AUTHORITY.with(|slot| {
            let scope = slot.borrow();
            let expected = scope.as_ref().ok_or_else(|| internal("Missing message authority"))?;
            if expected["approved"] == true {
                // When a current grant is needed even the read must honor its exact binding.
                Self::check_mutation_authority_in(c)
            } else {
                Self::check_mcp_assistant_message_gate_in(c, expected)
            }
        })
    }

    pub(crate) fn refresh_mutation_authority_in(c: &Connection) -> Result<()> {
        MUTATION_AUTHORITY.with(|slot| {
            if slot.borrow().is_some() {
                let fingerprint = Self::mutation_authority_in(c)?["fingerprint"].clone();
                if let Some(context) = slot.borrow_mut().as_mut() {
                    context["fingerprint"] = fingerprint;
                    context["approval"] = Value::Null;
                }
            }
            Ok(())
        })
    }

    /// Task 5 calls this inside the same transaction that queues a structured watch wake.
    #[allow(dead_code)]
    pub(crate) fn mark_assistant_watch_in(c: &Connection, session: &str) -> Result<()> {
        let s = Self::session_in(c, session)?;
        if !Self::is_assistant_session_in(c, &s)? {
            return Err(bad("Watch provenance belongs only to the assistant conversation"));
        }
        let key = format!("assistant-watch:{session}");
        c.execute("INSERT INTO meta(key,value) VALUES(?1,'1')
            ON CONFLICT(key) DO UPDATE SET value=CAST(CAST(value AS INTEGER)+1 AS TEXT)", [&key])?;
        Ok(())
    }

    pub(crate) fn acknowledge_assistant_watch_in(c: &Connection, session: &str) -> Result<()> {
        c.execute("INSERT OR REPLACE INTO meta(key,value)
            SELECT ?1,value FROM meta WHERE key=?2",
            params![format!("assistant-watch-ack:{session}"), format!("assistant-watch:{session}")])?;
        Ok(())
    }

    pub(crate) fn inherit_assistant_watch_in(c: &Connection, session: &str, run: i64) -> Result<()> {
        c.execute("INSERT INTO meta(key,value) SELECT ?1,value FROM meta WHERE key=?2",
            params![format!("assistant-watch-run:{run}"), format!("assistant-watch:{session}")])?;
        Ok(())
    }

    pub fn requires_assistant_approval(&self, session: &str, run: Option<i64>, target: &str) -> Result<Option<ApprovalRow>> {
        let (required,permitted)=self.assistant_mutation_decision(session,run,target,None)?;
        if let Some(id)=permitted { self.consume_run_grants(&[id],now_ms())?; }
        Ok(required)
    }

    pub(crate) fn assistant_mutation_decision(&self, session: &str, run: Option<i64>, target: &str,
        binding: Option<&str>) -> Result<(Option<ApprovalRow>, Option<String>)> {
        let approval = self.tx(|c| {
            let s = Self::session_in(c, session)?;
            if !Self::is_assistant_session_in(c, &s)? {
                return Err(Error::new(403, "NOT_ALLOWED", "Only the assistant can call the operator API"));
            }
            if let Some(run) = run {
                let owner: String = c.query_row("SELECT session_id FROM runs WHERE id=?1", [run], |r| r.get(0))?;
                if owner != session { return Err(bad("Native run does not belong to this conversation")); }
            }
            let (generation, acknowledged) = Self::assistant_watch_state_in(c, session, run)?;
            if generation <= acknowledged { return Ok((None,None)); }
            Self::assistant_mutation_decision_in(c, &s, target, binding, false)
        })?;
        if approval.0.is_some() { self.notify(); }
        Ok(approval)
    }

    fn assistant_watch_state_in(c: &Connection, session: &str, run: Option<i64>) -> Result<(i64, i64)> {
        let read = |key| -> Result<i64> {
            let value: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
                [key], |r| r.get(0)).optional()?;
            value.map(|v| v.parse::<i64>().map_err(|_| internal("Invalid persisted assistant watch generation")))
                .transpose().map(|n| n.unwrap_or(0))
        };
        Ok((read(run.map_or_else(|| format!("assistant-watch:{session}"), |r| format!("assistant-watch-run:{r}")))?,
            read(format!("assistant-watch-ack:{session}"))?))
    }

    fn assistant_mutation_decision_in(c: &Connection, s: &SessionRow, target: &str,
        binding: Option<&str>, exact_session: bool) -> Result<(Option<ApprovalRow>, Option<String>)> {
        let now = now_ms();
        let mut st = c.prepare(&format!("SELECT {APPROVAL_COLS} FROM approvals
            WHERE scope_kind='api_mutation' AND target=?1 AND (session_id IS NULL OR session_id=?2)
            AND task_id IS NULL AND (workspace_id IS NULL OR workspace_id=?3)
            AND (agent_id IS NULL OR agent_id=?4)
            AND (?5 IS NULL OR EXISTS(SELECT 1 FROM meta WHERE key='approval-binding:'||approvals.id AND value=?5))
            ORDER BY created_at,id"))?;
        let mut matches = st.query_map(params![target, s.id, s.workspace_id, s.agent_id, binding], approval_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        if exact_session { matches.retain(|a| Self::approval_matches_assistant_message(a, s)); }
        if let Some(a) = matches.iter().find(|a| a.available(now)) {
            return Ok((None,Some(a.id.clone())));
        }
        if let Some(a) = matches.into_iter().find(|a| a.status == "pending" && !a.expired(now)
            && a.session_id.as_deref() == Some(&s.id)) {
            return Ok((Some(a),None));
        }
        if target.len()>4000 {
            return Err(bad("Directory approval scope cannot be displayed completely within its bounded card; use a smaller trust mutation"));
        }
        let id = new_uuid();
        c.execute("INSERT INTO approvals(id,decision_id,scope_kind,target,session_id,workspace_id,agent_id,
            reason,status,created_at) VALUES(?1,?2,'api_mutation',?3,?4,?5,?6,?7,'pending',?8)",
            params![id, new_uuid(), target, s.id, s.workspace_id, s.agent_id,
                "Automatic watch turn requests this exact consequential operator API mutation", now])?;
        c.execute("UPDATE sessions SET state='needs_you',waiting='approval',updated_at=?2 WHERE id=?1",
            params![s.id, now])?;
        if let Some(binding) = binding {
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",params![format!("approval-binding:{id}"),binding])?;
        }
        let a = Self::approval_in(c, &id)?;
        Self::audit_in(c, "assistant", "approval.requested", &id, &a.to_json().to_string())?;
        Ok((Some(a),None))
    }

    fn approval_matches_assistant_message(a: &ApprovalRow, s: &SessionRow) -> bool {
        a.scope_kind == "api_mutation" && a.target == MCP_ASSISTANT_MESSAGE_TARGET
            && a.session_id.as_deref() == Some(&s.id) && a.task_id.is_none()
            && a.workspace_id == Some(s.workspace_id) && a.agent_id == s.agent_id
    }

    fn check_mcp_assistant_message_key_in(c: &Connection, key_id: &str) -> Result<()> {
        // The unimported legacy fallback carries a sentinel, not a persisted key identity.
        let active = c.query_row("SELECT EXISTS(SELECT 1 FROM mcp_keys WHERE id=?1 AND revoked_at IS NULL)",
            [key_id], |r| r.get::<_, bool>(0))?;
        if !active {
            return Err(Error::new(403, "NOT_ALLOWED", "Assistant messages require an active operator MCP key ID"));
        }
        Ok(())
    }

    fn mcp_assistant_message_watch_in(c: &Connection) -> Result<(Option<SessionRow>, Value, bool)> {
        let id: Option<String> = c.query_row("SELECT value FROM meta JOIN sessions ON sessions.id=meta.value
            WHERE key='assistant_session'", [], |r| r.get(0)).optional()?;
        let s = id.as_deref().map(|id| Self::session_in(c, id)).transpose()?;
        let (generation, acknowledged) = match &id {
            Some(id) => Self::assistant_watch_state_in(c, id, None)?,
            None => (0, 0),
        };
        let context = json!({
            "conversation": s.as_ref().map(|s| json!([s.id,s.workspace_id,s.agent_id,s.tool,s.model,s.permissions,s.task_id])),
            "generation": generation, "acknowledged": acknowledged,
        });
        Ok((s, context, generation > acknowledged))
    }

    pub(crate) fn operator_mcp_assistant_message_authority(&self, key_id: &str, canonical_body: &Value)
        -> Result<(Value, Option<ApprovalRow>)> {
        let (scope, required) = self.tx(|c| {
            Self::check_mcp_assistant_message_key_in(c, key_id)?;
            if let Some(id) = str_arg(canonical_body, "request_id") {
                // Reject desk-wide collisions without returning the receipt or creating a watch card.
                Self::message_receipt_in(c, id, &json!([null, canonical_body]),
                    &Self::mcp_assistant_message_receipt_scope(key_id))?;
            }
            let (session, watch, needs_grant) = Self::mcp_assistant_message_watch_in(c)?;
            let mut scope = Self::mutation_authority_in(c)?;
            let binding = sha256_hex(&json!([Self::MCP_ASSISTANT_MESSAGE_SCOPE, key_id,
                MCP_ASSISTANT_MESSAGE_TARGET, canonical_body, &watch, &scope]).to_string());
            let (required, permitted) = match session.as_ref().filter(|_| needs_grant) {
                Some(s) => Self::assistant_mutation_decision_in(c, s, MCP_ASSISTANT_MESSAGE_TARGET, Some(&binding), true)?,
                None => (None, None),
            };
            scope[Self::MCP_ASSISTANT_MESSAGE_SCOPE] = json!({"key_id":key_id, "watch":watch, "binding":binding});
            scope["approved"] = json!(permitted.is_some());
            scope["approval"] = json!(permitted);
            Ok((scope, required))
        })?;
        if required.is_some() { self.notify(); }
        Ok((scope, required))
    }

    fn check_mcp_assistant_message_gate_in(c: &Connection, scope: &Value) -> Result<()> {
        let Some(gate) = scope.get(Self::MCP_ASSISTANT_MESSAGE_SCOPE) else { return Ok(()); };
        let key_id = gate["key_id"].as_str().ok_or_else(|| internal("Missing Assistant message key ID"))?;
        Self::check_mcp_assistant_message_key_in(c, key_id)?;
        let (session, watch, needs_grant) = Self::mcp_assistant_message_watch_in(c)?;
        if watch != gate["watch"] {
            return Err(conflict("APPROVAL_CONTEXT_CHANGED", "The current Assistant conversation or watch decision changed; retry"));
        }
        if !needs_grant && scope["approved"] == false && scope["approval"].is_null() {
            return Ok(());
        }
        if let (true, Some(s), Some(id), Some(binding)) =
            (needs_grant && scope["approved"] == true, session, scope["approval"].as_str(), gate["binding"].as_str()) {
            let a = c.query_row(&format!("SELECT {APPROVAL_COLS} FROM approvals WHERE id=?1"),
                [id], approval_row).optional()?;
            let bound: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1 AND value=?2)",
                params![format!("approval-binding:{id}"), binding], |r| r.get(0))?;
            if bound && a.is_some_and(|a| a.available(now_ms()) && Self::approval_matches_assistant_message(&a, &s)) {
                return Ok(());
            }
        }
        Err(conflict("APPROVAL_CLOSED", "The exact Assistant message approval is no longer available"))
    }

    pub(crate) fn consume_mutation_decision_in(c: &Connection) -> Result<()> {
        MUTATION_AUTHORITY.with(|slot| {
            if let Some(id) = slot.borrow().as_ref().and_then(|v| v["approval"].as_str()) {
                Self::consume_run_grants_in(c, &[id.to_owned()], now_ms())?;
            }
            Ok(())
        })
    }

    pub(crate) fn approval_in(c: &Connection, id: &str) -> Result<ApprovalRow> {
        Ok(c.query_row(&format!("SELECT {APPROVAL_COLS} FROM approvals WHERE id=?1"), [id], approval_row)?)
    }

    pub fn approval(&self, id: &str) -> Result<ApprovalRow> {
        Self::approval_in(&self.db(), id)
    }

    pub fn pending_approvals(&self, now: i64) -> Result<Vec<ApprovalRow>> {
        self.reconcile_expired_approvals(now)?;
        let db = self.db();
        let mut st = db.prepare(&format!("SELECT {APPROVAL_COLS} FROM approvals
            WHERE status='pending' AND scope_kind NOT IN ('git_push','external_publish')
            AND (expires_at IS NULL OR expires_at>?1) ORDER BY created_at,id"))?;
        let rows = st.query_map([now], approval_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn reconcile_expired_approvals(&self, now: i64) -> Result<()> {
        let changed = self.tx(|c| {
            let mut st = c.prepare(&format!("SELECT {APPROVAL_COLS} FROM approvals
                WHERE status='pending' AND (expires_at<=?1 OR scope_kind IN ('git_push','external_publish')) ORDER BY created_at,id"))?;
            let expired = st.query_map([now], approval_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
            for a in &expired {
                let unsupported = matches!(a.scope_kind.as_str(), "git_push" | "external_publish");
                let status = if unsupported { "denied" } else { "expired" };
                c.execute("UPDATE approvals SET status=?2 WHERE id=?1", params![a.id, status])?;
                Self::queue_approval_outcome_in(c, a, status, now)?;
                Self::audit_in(c, "system", &format!("approval.{status}"), &a.id,
                    &Self::approval_in(c, &a.id)?.to_json().to_string())?;
            }
            Ok(!expired.is_empty())
        })?;
        if changed {
            self.notify();
        }
        Ok(())
    }

    fn queue_approval_outcome_in(c: &Connection, a: &ApprovalRow, status: &str, now: i64) -> Result<()> {
        if let Some(session) = &a.session_id {
            let s = Self::session_in(c, session)?;
            let task = Self::current_task_in(c, &s)?.map(|t| t.id);
            if s.state != "stopped" && a.task_id == task && a.agent_id == s.agent_id {
                let receipt=if a.scope_kind=="api_mutation" {format!("Read GET /api/approvals/{}",a.id)}
                    else {format!("Call krino-read_approval with approval_id {}",a.id)};
                let summary=format!("Approval {}: {status}. {receipt} for its exact target, limits and full operator note. This outcome does not expand the approved request or grant any other authority.",a.id);
                Self::set_pending_in(c, session, "resume", &summary, false)?;
                Self::prioritize_operator_pending_in(c, session)?;
                if s.state == "needs_you" && s.waiting.as_deref() == Some("approval") {
                    c.execute("UPDATE sessions SET state='idle',waiting=NULL,updated_at=?2 WHERE id=?1", params![session, now])?;
                }
                Self::reconcile_holds_in(c, session)?;
            }
        }
        Ok(())
    }

    pub fn request_approval(&self, mut req: NewApproval) -> Result<ApprovalRow> {
        check_supported_scope(&req.scope_kind)?;
        if !["dir_access", "git_push", "external_publish", "api_mutation"].contains(&req.scope_kind.as_str()) {
            return Err(bad("Unknown approval scope_kind"));
        }
        if req.target.trim().is_empty() || req.reason.trim().is_empty() {
            return Err(bad("target and reason are required"));
        }
        if req.minutes.is_some_and(|m| !(15..=480).contains(&m)) {
            return Err(bad("minutes must be between 15 and 480"));
        }
        req.target = if req.scope_kind == "dir_access" { canonicalize_existing_dir(&req.target)? }
            else { req.target.trim().to_owned() };
        let row = self.tx(|c| {
            if let Some(id) = &req.session_id {
                let session = Self::session_in(c, id)?;
                if session.state == "stopped" {
                    return Err(conflict("SESSION_STOPPED", "The session was stopped"));
                }
                let task = Self::current_task_in(c, &session)?;
                let task_id = task.as_ref().map(|t| t.id);
                let workspace_id = task.as_ref().map_or(session.workspace_id, |t| t.workspace_id);
                if req.task_id.is_some() && req.task_id != task_id
                    || req.workspace_id.is_some_and(|id| id != workspace_id)
                    || req.agent_id.is_some() && req.agent_id != session.agent_id {
                    return Err(bad("Approval scope does not match the requesting session"));
                }
                req.task_id = task_id;
                req.workspace_id = Some(workspace_id);
                req.agent_id = session.agent_id;
            }
            if let Some(task) = req.task_id {
                let task = Self::task_in(c, task)?;
                if req.workspace_id.is_some_and(|id| id != task.workspace_id) {
                    return Err(bad("Approval workspace does not match the mission"));
                }
                req.workspace_id = Some(task.workspace_id);
            }
            if let Some(workspace) = req.workspace_id {
                Self::workspace_allowed_dirs_in(c, workspace)?;
            }
            if let Some(agent) = &req.agent_id {
                req.agent_id = Some(Self::agent_in(c, agent)?.id);
            }
            if req.session_id.is_none() && req.task_id.is_none() && req.workspace_id.is_none() && req.agent_id.is_none() {
                return Err(bad("Approval requires a session, mission, workspace or agent scope"));
            }
            let now = now_ms();
            let id = new_uuid();
            c.execute("INSERT INTO approvals(id,decision_id,scope_kind,target,session_id,task_id,workspace_id,agent_id,
                reason,status,expires_at,created_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,'pending',?10,?11)",
                params![id, new_uuid(), req.scope_kind, req.target, req.session_id, req.task_id,
                    req.workspace_id, req.agent_id, req.reason.trim(), req.minutes.map(|m| now + m * 60_000), now])?;
            if let Some(session) = &req.session_id {
                let task=req.task_id.map(|id|Self::task_in(c,id)).transpose()?;
                c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",params![
                    format!("approval-requester:{id}"),serde_json::to_string(&Self::task_context_in(c,task.as_ref())?)?])?;
                c.execute("UPDATE sessions SET state='needs_you',waiting='approval',updated_at=?2 WHERE id=?1",
                    params![session, now])?;
            }
            let row = Self::approval_in(c, &id)?;
            Self::audit_in(c, req.session_id.as_deref().unwrap_or("operator"), "approval.requested",
                &id, &row.to_json().to_string())?;
            Ok(row)
        })?;
        self.notify();
        Ok(row)
    }

    pub fn requester_approval(&self, session: &str, run: Option<i64>, id: &str) -> Result<Value> {
        let c=self.db();
        if let Some(run)=run {Self::check_native_run_in(&c,session,run)?;}
        let s=Self::session_in(&c,session)?;
        let a=Self::approval_in(&c,id)?;
        let task=Self::call_task_in(&c,&s,run,None)?;
        let current=serde_json::to_string(&Self::task_context_in(&c,task.as_ref())?)?;
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("approval-requester:{id}")],|r|r.get(0)).optional()?;
        if a.session_id.as_deref()!=Some(session) || a.agent_id!=s.agent_id
            || a.task_id!=task.as_ref().map(|t|t.id) || saved.as_deref()!=Some(current.as_str()) {
            return Err(Error::new(403,"NOT_ALLOWED","Approval receipt belongs to a different requester or assignment"));
        }
        Ok(a.to_json())
    }

    pub fn decide_approval(&self, id: &str, decision_id: &str, decision: ApprovalDecision, now_ms: i64) -> Result<ApprovalRow> {
        let row = self.tx(|c| {
            let a = Self::approval_in(c, id)?;
            if a.decision_id != decision_id {
                return Err(conflict("APPROVAL_DECISION_CHANGED", "Approval decision changed; reload the Inbox card"));
            }
            let revoking = matches!(decision, ApprovalDecision::Revoke);
            if a.expired(now_ms) || if revoking { a.status != "approved" } else { a.status != "pending" } {
                return Err(conflict("APPROVAL_CLOSED", "Approval is already decided or expired"));
            }
            let (status, expires_at, max_uses, note) = match decision {
                ApprovalDecision::Approve { expires_at, max_uses, add_to_project_dirs } => {
                    check_supported_scope(&a.scope_kind)?;
                    if expires_at.is_some_and(|at| at <= now_ms) || max_uses.is_some_and(|n| n <= 0) {
                        return Err(bad("expiry must be in the future and max_uses must be positive"));
                    }
                    if a.scope_kind == "dir_access" {
                        let canonical = canonicalize_existing_dir(&a.target)?;
                        if canonical != a.target {
                            return Err(bad("Approval directory changed; request approval again"));
                        }
                    }
                    if add_to_project_dirs {
                        if a.scope_kind != "dir_access" {
                            return Err(bad("Only directory approvals can be added to project directories"));
                        }
                        let workspace = a.workspace_id.ok_or_else(|| bad("Project directory approval requires a workspace"))?;
                        let mut dirs = Self::workspace_allowed_dirs_in(c, workspace)?;
                        if !dirs.contains(&a.target) {
                            dirs.push(a.target.clone());
                            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",
                                params![format!("project-grant:{}", a.id), json!({"workspace_id":workspace,"target":a.target}).to_string()])?;
                        }
                        Self::set_workspace_allowed_dirs_in(c, workspace, &dirs, "operator")?;
                    }
                    ("approved", if add_to_project_dirs { None } else { expires_at },
                        if add_to_project_dirs { Some(0) } else { max_uses }, None)
                }
                ApprovalDecision::Deny { note } => ("denied", a.expires_at, a.max_uses, Some(note)),
                ApprovalDecision::Revoke => {
                    let owned: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                        [format!("project-grant:{id}")], |r| r.get(0))?;
                    if owned {
                        let workspace = a.workspace_id.ok_or_else(|| internal("Project grant lost its workspace"))?;
                        let mut dirs = Self::workspace_allowed_dirs_in(c, workspace)?;
                        dirs.retain(|d| d != &a.target);
                        Self::set_workspace_allowed_dirs_in(c, workspace, &dirs, "operator")?;
                    }
                    ("revoked", a.expires_at, a.max_uses, a.decision_note.clone())
                }
            };
            c.execute("UPDATE approvals SET status=?2,expires_at=?3,max_uses=?4,decided_at=?5,decision_note=?6 WHERE id=?1",
                params![id, status, expires_at, max_uses, now_ms, note])?;
            Self::queue_approval_outcome_in(c, &a, status, now_ms)?;
            let row = Self::approval_in(c, id)?;
            Self::audit_in(c, "operator", &format!("approval.{status}"), id, &row.to_json().to_string())?;
            Ok(row)
        })?;
        self.notify();
        Ok(row)
    }

    pub fn effective_grants_for_run(&self, session_id: &str, task_id: Option<i64>, workspace_id: i64,
        agent_id: Option<&str>, now_ms: i64) -> Result<RunGrants> {
        let db = self.db();
        Self::effective_grants_in(&db, session_id, task_id, workspace_id, agent_id, now_ms)
    }

    pub(crate) fn effective_grants_in(db: &Connection, session_id: &str, task_id: Option<i64>, workspace_id: i64,
        agent_id: Option<&str>, now_ms: i64) -> Result<RunGrants> {
        let mut grants = RunGrants {
            allowed_dirs: Self::workspace_allowed_dirs_in(db, workspace_id)?,
            ..RunGrants::default()
        };
        if let Some(agent) = agent_id {
            for dir in Self::agent_in(db, agent)?.allowed_dirs {
                if !grants.allowed_dirs.contains(&dir) {
                    grants.allowed_dirs.push(dir);
                }
            }
        }
        for dir in &grants.allowed_dirs {
            if canonicalize_existing_dir(dir)? != *dir {
                return Err(bad("Static directory target changed; reapprove the project or agent allowlist"));
            }
        }
        let mut st = db.prepare(&format!("SELECT {APPROVAL_COLS} FROM approvals WHERE status='approved'
            AND (session_id IS NULL OR session_id=?1) AND (task_id IS NULL OR task_id=?2)
            AND (workspace_id IS NULL OR workspace_id=?3) AND (agent_id IS NULL OR agent_id=?4)
            ORDER BY created_at,id"))?;
        for a in st.query_map(params![session_id, task_id, workspace_id, agent_id], approval_row)? {
            let a = a?;
            if !a.available(now_ms) { continue; }
            if let Some(task) = a.task_id {
                if Self::task_team_closed_in(db,task)? || db.query_row(
                    "WITH RECURSIVE parents(id,parent_id) AS (
                     SELECT id,parent_id FROM tasks WHERE id=?1
                     UNION SELECT t.id,t.parent_id FROM tasks t JOIN parents p ON t.id=p.parent_id)
                     SELECT EXISTS(SELECT 1 FROM routine_runs r JOIN parents p ON p.id=r.task_id WHERE r.status<>'open')",
                    [task],|r|r.get::<_,bool>(0))? { continue; }
            }
            match a.scope_kind.as_str() {
                "dir_access" => {
                    if canonicalize_existing_dir(&a.target)? != a.target {
                        return Err(bad("Approved directory changed; request approval again"));
                    }
                    if !grants.allowed_dirs.contains(&a.target) { grants.allowed_dirs.push(a.target); }
                }
                _ => continue,
            }
            grants.consumed_approval_ids.push(a.id);
        }
        grants.allowed_dirs.sort();
        grants.allowed_dirs.dedup();
        Ok(grants)
    }

    pub fn record_run_grants(&self, run: i64, grants: &RunGrants) -> Result<()> {
        self.set_meta(&format!("run-grants:{run}"), &serde_json::to_string(grants)?)
    }

    pub(crate) fn validate_run_grants_in(c: &Connection, s: &SessionRow, run: i64, now: i64) -> Result<Vec<String>> {
        let saved: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("run-grants:{run}")], |r| r.get(0)).optional()?;
        let Some(saved) = saved else { return Ok(vec![]) };
        let saved: RunGrants = serde_json::from_str(&saved)?;
        let task = Self::current_task_in(c, s)?;
        let current = Self::effective_grants_in(c, &s.id, task.as_ref().map(|t| t.id),
            task.as_ref().map_or(s.workspace_id, |t| t.workspace_id), s.agent_id.as_deref(), now)?;
        if saved != current {
            return Err(conflict("APPROVAL_CLOSED", "Launch grants changed, expired, were consumed or revoked before native activation"));
        }
        for id in &saved.consumed_approval_ids {
            let uncertain: bool = c.query_row("SELECT EXISTS(
                SELECT 1 FROM meta uncertainty JOIN meta snapshot
                  ON snapshot.key=replace(uncertainty.key,'activation-pending:','run-grants:')
                CROSS JOIN json_each(snapshot.value,'$.consumed_approval_ids') used
                WHERE uncertainty.key GLOB 'activation-pending:*' AND used.value=?1)",
                [id], |r| r.get(0))?;
            if uncertain {
                return Err(conflict("APPROVAL_CLOSED",
                    "An earlier native activation has uncertain grant usage; revoke that approval and grant a new one before retrying"));
            }
        }
        Ok(saved.consumed_approval_ids)
    }

    /// Validate the complete launch snapshot before consuming any of it.
    pub fn consume_run_grants(&self, approval_ids: &[String], now_ms: i64) -> Result<()> {
        self.tx(|c| Self::consume_run_grants_in(c, approval_ids, now_ms))
    }

    pub(crate) fn consume_run_grants_in(c: &Connection, approval_ids: &[String], now_ms: i64) -> Result<()> {
        let mut seen = std::collections::HashSet::new();
        for id in approval_ids {
            if !seen.insert(id) { continue; }
            let a = Self::approval_in(c, id)?;
            check_supported_scope(&a.scope_kind)?;
            if !a.available(now_ms) {
                return Err(conflict("APPROVAL_CLOSED", "Run approval expired, was consumed, or was revoked"));
            }
            c.execute("UPDATE approvals SET uses=uses+1 WHERE id=?1", [id])?;
            Self::audit_in(c, "runner", "approval.consumed", id, &json!({"uses":a.uses + 1}).to_string())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m4_mutation_authority_resolves_each_workspace_once() {
        let (s, dir) = test_store();
        let mut paths = Vec::new();
        for name in ["first", "second", "unavailable"] {
            let path = dir.path().join(name);
            std::fs::create_dir(&path).unwrap();
            s.workspace_id(path.to_str().unwrap()).unwrap();
            paths.push(path);
        }
        std::fs::remove_dir(&paths[2]).unwrap();
        let c = s.db();
        let mut calls = std::collections::BTreeMap::new();
        let mut resolve = |path: &str| {
            *calls.entry(path.to_owned()).or_insert(0_usize) += 1;
            std::fs::canonicalize(path).ok().map(|p|p.to_string_lossy().to_string())
        };
        let first = Store::mutation_authority_with_resolver_in(&c, &mut resolve).unwrap();
        let first_calls: usize = calls.values().sum();
        let second = Store::mutation_authority_with_resolver_in(&c, |path| {
            *calls.entry(path.to_owned()).or_insert(0_usize) += 1;
            std::fs::canonicalize(path).ok().map(|p|p.to_string_lossy().to_string())
        }).unwrap();
        let total_calls: usize = calls.values().sum();
        eprintln!("workspace resolver calls: N={}, first={first_calls}, cumulative={total_calls}", paths.len());
        assert_eq!(first, second);
        assert_eq!(first, Store::mutation_authority_in(&c).unwrap());
        assert_eq!(first_calls, paths.len(), "Each evaluation must resolve each workspace once");
        assert_eq!(total_calls, 2 * paths.len());
        assert_eq!(calls.len(), paths.len());
        assert!(calls.values().all(|count| *count == 2));
    }

    #[test]
    fn m4_mutation_authority_observes_filesystem_changes() {
        let (s, dir) = test_store();
        let path = dir.path().join("workspace");
        std::fs::create_dir(&path).unwrap();
        s.workspace_id(path.to_str().unwrap()).unwrap();
        let c = s.db();
        let available = Store::mutation_authority_in(&c).unwrap();
        std::fs::remove_dir(&path).unwrap();
        let unavailable = Store::mutation_authority_in(&c).unwrap();
        assert_ne!(available["fingerprint"], unavailable["fingerprint"]);
        Store::with_mutation_authority(Some(available.clone()), || {
            assert_eq!(Store::check_mutation_authority_in(&c).unwrap_err().code, "APPROVAL_CONTEXT_CHANGED");
            Ok(())
        }).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(available, Store::mutation_authority_in(&c).unwrap());
    }

    #[test]
    fn round2_legacy_large_profile_outcomes_are_bounded_on_approve_and_deny() {
        let mut bounded=vec![];
        for approved in [true,false] {
            let (s,dir)=test_store();
            let owner=session(&s,dir.path());
            let mut old_target=String::from("POST /api/settings\neffective_authority=");
            for name in ["Maximum profile one","Maximum profile two"] {
                let profile="LARGE_PROFILE_SENTINEL".to_owned()+&"x".repeat(20_000-"LARGE_PROFILE_SENTINEL".len());
                s.create_agent(&json!({"name":name,"instructions":profile}),"operator").unwrap();
                old_target.push_str(&profile);
            }
            let a=request(&s,&owner,"api_mutation","POST /api/settings");
            // A pre-correction persisted request may already contain the old oversized equality input.
            s.db().execute("UPDATE approvals SET target=?2 WHERE id=?1",params![a.id,old_target]).unwrap();
            s.decide_approval(&a.id,&a.decision_id,if approved {
                ApprovalDecision::Approve { expires_at:None,max_uses:Some(1),add_to_project_dirs:false }
            } else { ApprovalDecision::Deny { note:"Operator note remains available in the receipt".into() } },now_ms()).unwrap();
            let pending=s.peek_pending(&owner.id).unwrap().unwrap();
            bounded.push(pending.prompt.encode_utf16().count()<2048 && !pending.prompt.contains("LARGE_PROFILE_SENTINEL"));
            assert!(!s.approval(&a.id).unwrap().to_json().to_string().contains("LARGE_PROFILE_SENTINEL"));
            let audit:String=s.db().query_row("SELECT group_concat(detail) FROM audit WHERE action LIKE 'approval.%'",[],|r|r.get(0)).unwrap();
            assert!(!audit.contains("LARGE_PROFILE_SENTINEL"),"legacy private input must not be re-audited");
        }
        assert_eq!(bounded,vec![true,true],"both automatic outcomes must be private, bounded and launchable");
    }

    fn session(s: &Store, dir: &Path) -> SessionRow {
        if s.agents(false).unwrap().is_empty() {
            s.ensure_builtins("copilot", &dir.join("assistant")).unwrap();
        }
        s.create_session(NewSession {
            id: None, name: "Approval requester".into(), workspace: dir.to_string_lossy().into(),
            origin: "launched", tool: "copilot".into(), model: None,
            permissions: "guarded".into(), parent_id: None, task_id: None,
            schedule_id: None, env: None, prompt: None, agent_id: Some("coder".into()),
        }).unwrap()
    }

    fn request(s: &Store, session: &SessionRow, kind: &str, target: &str) -> ApprovalRow {
        s.request_approval(NewApproval {
            scope_kind: kind.into(), target: target.into(), session_id: Some(session.id.clone()),
            task_id: None, workspace_id: Some(session.workspace_id), agent_id: Some("coder".into()),
            reason: "Need access for the assigned work".into(), minutes: Some(60),
        }).unwrap()
    }

    fn approve(s: &Store, a: &ApprovalRow, now: i64, uses: Option<i64>, project: bool) -> ApprovalRow {
        s.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Approve {
            expires_at: Some(now + 60_000), max_uses: uses, add_to_project_dirs: project,
        }, now).unwrap()
    }

    fn grants(s: &Store, session: &SessionRow, now: i64) -> RunGrants {
        s.effective_grants_for_run(&session.id, None, session.workspace_id, Some("coder"), now).unwrap()
    }

    #[test]
    fn final_fix_project_grant_has_one_withdrawable_source() {
        for withdrawal in ["settings", "revoke", "remove_then_readd", "preexisting"] {
            let (s, dir) = test_store();
            let owner = session(&s, dir.path());
            let target = canonicalize_existing_dir(dir.path().to_str().unwrap()).unwrap();
            if withdrawal == "preexisting" {
                s.set_workspace_allowed_dirs(owner.workspace_id, std::slice::from_ref(&target), "operator").unwrap();
            }
            let a = request(&s, &owner, "dir_access", &target);
            approve(&s, &a, now_ms(), None, true);
            assert_eq!(grants(&s, &owner, now_ms()).allowed_dirs, vec![target.clone()]);
            assert!(grants(&s, &owner, now_ms()).consumed_approval_ids.is_empty(),
                "Project allowlist, not a second requester grant, owns authority");
            if matches!(withdrawal, "settings" | "remove_then_readd") {
                s.set_workspace_allowed_dirs(owner.workspace_id, &[], "operator").unwrap();
                assert!(grants(&s, &owner, now_ms()).allowed_dirs.is_empty());
                if withdrawal == "remove_then_readd" {
                    s.set_workspace_allowed_dirs(owner.workspace_id, std::slice::from_ref(&target), "operator").unwrap();
                }
            }
            if withdrawal != "settings" {
                s.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Revoke, now_ms()).unwrap();
                assert_eq!(grants(&s, &owner, now_ms()).allowed_dirs,
                    if withdrawal == "revoke" { vec![] } else { vec![target] });
            }
        }
    }

    #[test]
    #[cfg(windows)]
    fn final_fix_static_project_and_agent_junction_replacement_is_rejected() {
        for source in ["project", "agent"] {
            let (s, dir) = test_store();
            let owner = session(&s, dir.path());
            let original = dir.path().join("original");
            let replacement = dir.path().join("replacement");
            std::fs::create_dir(&original).unwrap();
            std::fs::create_dir(&replacement).unwrap();
            let target = original.to_string_lossy().to_string();
            if source == "project" {
                s.set_workspace_allowed_dirs(owner.workspace_id, std::slice::from_ref(&target), "operator").unwrap();
            } else {
                s.set_agent_allowed_dirs("coder", std::slice::from_ref(&target), "operator").unwrap();
            }
            let run = s.start_run(&owner.id, "start", "Work", "guarded", "", None).unwrap();
            s.record_run_grants(run, &grants(&s, &owner, now_ms())).unwrap();
            std::fs::remove_dir(&original).unwrap();
            let status = crate::runner::quiet_test_command("cmd.exe").args(["/c", "mklink", "/J"])
                .arg(&original).arg(&replacement).output().unwrap();
            assert!(status.status.success(), "{}", String::from_utf8_lossy(&status.stderr));
            let effective = s.effective_grants_for_run(&owner.id, None, owner.workspace_id, Some("coder"), now_ms());
            let mut released = false;
            let activated = s.activate_run(&owner.id, run, false, || { released = true; Ok(()) });
            std::fs::remove_dir(&original).unwrap();
            assert!(effective.is_err(), "{source} silently trusted a replacement junction");
            assert!(activated.is_err() && !released, "{source} activated a stale grant");
            assert!(replacement.is_dir(), "Cleanup removed junction destination");
        }
    }

    #[test]
    fn final_fix_target_scoped_publication_fails_before_inbox_and_consumption() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        for kind in ["git_push", "external_publish"] {
            for target in ["origin/main", "attacker/other"] {
                let result = s.request_approval(NewApproval {
                    scope_kind:kind.into(),target:target.into(),session_id:Some(owner.id.clone()),
                    task_id:None,workspace_id:None,agent_id:None,reason:"Publish".into(),minutes:None
                });
                assert_eq!(result.unwrap_err().code, "UNSUPPORTED_APPROVAL_SCOPE");
            }
            // A pre-correction receipt cannot regain target-free native authority.
            let id = new_uuid();
            s.db().execute("INSERT INTO approvals(id,decision_id,scope_kind,target,session_id,reason,status,created_at)
                VALUES(?1,?2,?3,'origin/main',?4,'Old candidate receipt','pending',0)",
                params![id,new_uuid(),kind,owner.id]).unwrap();
            let a = s.approval(&id).unwrap();
            assert_eq!(s.decide_approval(&id, &a.decision_id, ApprovalDecision::Approve {
                expires_at:None,max_uses:Some(1),add_to_project_dirs:false
            }, now_ms()).unwrap_err().code, "UNSUPPORTED_APPROVAL_SCOPE");
            assert!(!s.pending_approvals(now_ms()).unwrap().iter().any(|a| a.id == id));
            s.db().execute("UPDATE approvals SET status='approved' WHERE id=?1", [&id]).unwrap();
            let grants = grants(&s, &owner, now_ms());
            assert!(!grants.allow_git_push && !grants.allow_external_publish);
            assert!(!grants.consumed_approval_ids.contains(&id));
            assert_eq!(s.consume_run_grants(std::slice::from_ref(&id), now_ms()).unwrap_err().code, "UNSUPPORTED_APPROVAL_SCOPE");
            assert_eq!(s.approval(&id).unwrap().uses, 0);
        }
    }

    #[test]
    fn m4_approval_canonicalizes_dirs_fences_decisions_and_enforces_expiry() {
        let (s, dir) = test_store();
        let target = dir.path().to_str().unwrap();
        let canonical = canonicalize_existing_dir(target).unwrap();
        assert_eq!(canonicalize_existing_dir(dir.path().join(".").to_str().unwrap()).unwrap(), canonical);
        assert_eq!(canonicalize_existing_dir(".").unwrap(),
            canonicalize_existing_dir(std::env::current_dir().unwrap().to_str().unwrap()).unwrap());
        #[cfg(windows)]
        assert_eq!(canonicalize_existing_dir(&format!(r"\\?\{canonical}")).unwrap(), canonical);
        assert!(!canonical.starts_with(r"\\?\"));
        let file = dir.path().join("file");
        std::fs::write(&file, "not a directory").unwrap();
        for raw in ["", "  ", file.to_str().unwrap(), dir.path().join("missing").to_str().unwrap()] {
            let e = canonicalize_existing_dir(raw).unwrap_err();
            assert_eq!((e.status, e.code.as_str()), (400, "BAD_REQUEST"));
        }
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", target);
        assert!(uuid::Uuid::parse_str(&a.decision_id).is_ok());
        assert_eq!(a.target, canonical);
        let parked = s.session(&owner.id).unwrap();
        assert_eq!((parked.state.as_str(), parked.waiting.as_deref()), ("needs_you", Some("approval")));
        let card = s.desk().unwrap()["needs_you"].as_array().unwrap().iter()
            .find(|c| c["kind"] == "approval").unwrap().clone();
        assert_eq!(card["decision_id"], a.decision_id);
        assert_eq!(card["target"], canonical);
        let disclosure = card["trust_disclosure"].as_str().unwrap();
        for text in ["read", "write", ".github/skills", ".github/agents"] {
            assert!(disclosure.contains(text), "{disclosure}");
        }
        let now = now_ms();
        let stale = s.decide_approval(&a.id, &new_uuid(), ApprovalDecision::Deny { note: "no".into() }, now).unwrap_err();
        assert_eq!((stale.status, stale.code.as_str()), (409, "APPROVAL_DECISION_CHANGED"));
        assert_eq!(s.approval(&a.id).unwrap().status, "pending");
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("approval"));
        approve(&s, &a, now, Some(1), false);
        assert_eq!(s.session(&owner.id).unwrap().state, "idle");
        assert!(s.session(&owner.id).unwrap().pending_prompt.unwrap().contains(&a.id));
        assert_eq!(s.approval(&a.id).unwrap().target,canonical);
        let g = grants(&s, &owner, now);
        assert_eq!(g.allowed_dirs, vec![canonical.clone()]);
        assert_eq!(g.consumed_approval_ids, vec![a.id.clone()]);
        assert!(grants(&s, &owner, now + 60_000).allowed_dirs.is_empty());
        s.consume_run_grants(&g.consumed_approval_ids, now).unwrap();
        assert_eq!(s.approval(&a.id).unwrap().uses, 1);
        assert!(grants(&s, &owner, now).allowed_dirs.is_empty());
        assert_eq!(s.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Deny { note: "late".into() }, now)
            .unwrap_err().code, "APPROVAL_CLOSED");
        assert_eq!(s.decide_approval(&a.id, &new_uuid(), ApprovalDecision::Deny { note: "stale".into() }, now)
            .unwrap_err().code, "APPROVAL_DECISION_CHANGED");
        let b = request(&s, &owner, "dir_access", target);
        approve(&s, &b, now, None, false);
        s.decide_approval(&b.id, &b.decision_id, ApprovalDecision::Revoke, now).unwrap();
        assert!(grants(&s, &owner, now).allowed_dirs.is_empty());
        let c = request(&s, &owner, "dir_access", target);
        approve(&s, &c, now, None, true);
        let projects = s.workspaces().unwrap();
        assert_eq!(projects.iter().find(|p| p["id"] == owner.workspace_id).unwrap()["allowed_dirs"], json!([canonical]));
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn m4_approval_scopes_directory_grants_and_consumes_atomically() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let other = session(&s, dir.path());
        let now = now_ms();
        let push = request(&s, &owner, "dir_access", &owner.workspace);
        let publish = request(&s, &owner, "dir_access", &owner.workspace);
        approve(&s, &push, now, Some(1), false);
        approve(&s, &publish, now, Some(1), false);
        let g = grants(&s, &owner, now);
        assert_eq!(g.allowed_dirs, vec![owner.workspace.clone()]);
        assert!(grants(&s, &other, now).allowed_dirs.is_empty());
        assert!(s.effective_grants_for_run(&owner.id, None, owner.workspace_id, None, now).unwrap().allowed_dirs.is_empty());
        let audit_before: i64 = s.db().query_row("SELECT COUNT(*) FROM audit", [], |r| r.get(0)).unwrap();
        let e = s.consume_run_grants(&[push.id.clone(), "missing".into()], now).unwrap_err();
        assert_eq!(e.status, 404);
        assert_eq!(s.approval(&push.id).unwrap().uses, 0);
        assert_eq!(s.db().query_row("SELECT COUNT(*) FROM audit", [], |r| r.get::<_, i64>(0)).unwrap(), audit_before);
        assert_eq!(s.consume_run_grants(std::slice::from_ref(&push.id), now + 60_000).unwrap_err().code, "APPROVAL_CLOSED");
        assert_eq!(s.approval(&push.id).unwrap().uses, 0);
        s.consume_run_grants(&[push.id.clone(), push.id.clone(), publish.id.clone()], now).unwrap();
        assert_eq!(s.approval(&push.id).unwrap().uses, 1);
        assert!(grants(&s, &owner, now).allowed_dirs.is_empty());
        assert_eq!(s.consume_run_grants(&[publish.id], now).unwrap_err().code, "APPROVAL_CLOSED");
        let expired = request(&s, &owner, "dir_access", &owner.workspace);
        assert_eq!(s.decide_approval(&expired.id, &expired.decision_id,
            ApprovalDecision::Deny { note: "too late".into() }, expired.expires_at.unwrap()).unwrap_err().code, "APPROVAL_CLOSED");
        let denied = request(&s, &owner, "dir_access", &owner.workspace);
        let denied = s.decide_approval(&denied.id, &denied.decision_id,
            ApprovalDecision::Deny { note: "Use a local artifact instead".into() }, now).unwrap();
        assert_eq!(denied.status, "denied");
        assert_eq!(s.approval(&denied.id).unwrap().decision_note.as_deref(),Some("Use a local artifact instead"));
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn m4_approval_allowlists_persist_and_failed_mutations_roll_back() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let path = dir.path().to_str().unwrap().to_owned();
        let canonical = canonicalize_existing_dir(&path).unwrap();
        assert_eq!(s.set_workspace_allowed_dirs(owner.workspace_id, &[path.clone(), path.clone()], "operator").unwrap(), vec![canonical.clone()]);
        assert_eq!(s.set_agent_allowed_dirs("coder", std::slice::from_ref(&path), "operator").unwrap(), vec![canonical.clone()]);
        assert_eq!(s.agent("coder").unwrap().to_json(0, 0)["allowed_dirs"], json!([canonical]));
        assert!(s.set_workspace_allowed_dirs(owner.workspace_id, &["missing-directory".into()], "operator").is_err());
        let a = request(&s, &owner, "dir_access", &path);
        let now = now_ms();
        assert!(s.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Approve {
            expires_at: Some(now), max_uses: Some(1), add_to_project_dirs: false,
        }, now).is_err());
        assert_eq!(s.approval(&a.id).unwrap().status, "pending");
        assert!(s.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Approve {
            expires_at: None, max_uses: Some(0), add_to_project_dirs: false,
        }, now).is_err());
        let root = s.root.clone();
        drop(s);
        let s = Store::open(&root).unwrap();
        assert_eq!(s.approval(&a.id).unwrap().status, "pending");
        assert_eq!(grants(&s, &owner, now).allowed_dirs, vec![canonical.clone()]);
        s.set_workspace_allowed_dirs(owner.workspace_id, &[], "operator").unwrap();
        assert_eq!(grants(&s, &owner, now).allowed_dirs, vec![canonical]);
        s.set_agent_allowed_dirs("coder", &[], "operator").unwrap();
        assert!(grants(&s, &owner, now).allowed_dirs.is_empty());
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn m4_approval_holds_survive_native_exit_and_other_pending_decisions() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let run = s.start_run(&owner.id, "start", "Work", "guarded", "", None).unwrap();
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        let b = request(&s, &owner, "dir_access", &owner.workspace);
        let ended = s.finish_run(run, Some(0), "ok", |_, _| panic!("must not nudge")).unwrap();
        assert_eq!((ended.state.as_str(), ended.waiting.as_deref()), ("needs_you", Some("approval")));
        let now = now_ms();
        approve(&s, &a, now, Some(1), false);
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("approval"));
        assert!(!s.sessions_with_pending().unwrap().iter().any(|row| row.id == owner.id));
        s.decide_approval(&b.id, &b.decision_id, ApprovalDecision::Deny { note: "Not now".into() }, now).unwrap();
        assert_eq!(s.session(&owner.id).unwrap().state, "idle");
        assert!(s.sessions_with_pending().unwrap().iter().any(|row| row.id == owner.id));
    }

    #[test]
    fn m4_approval_windows_prefixes_preserve_unc_authority() {
        assert_eq!(cli_directory(r"\\?\C:\repo"), r"C:\repo");
        assert_eq!(cli_directory(r"\\?\UNC\server\share\repo"), r"\\server\share\repo");
        assert_eq!(cli_directory(r"\\server\share\repo"), r"\\server\share\repo");
    }

    #[test]
    fn m4_approval_audit_failure_rolls_back_decision_resume_and_project_grant() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", dir.path().to_str().unwrap());
        s.db().execute_batch("CREATE TRIGGER reject_approval_audit BEFORE INSERT ON audit
            WHEN NEW.action='approval.approved' BEGIN SELECT RAISE(FAIL,'audit unavailable'); END;").unwrap();
        let now = now_ms();
        let error = s.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Approve {
            expires_at: None, max_uses: Some(1), add_to_project_dirs: true,
        }, now).unwrap_err();
        assert_eq!(error.code, "INTERNAL");
        assert_eq!(s.approval(&a.id).unwrap().status, "pending");
        let parked = s.session(&owner.id).unwrap();
        assert_eq!(parked.waiting.as_deref(), Some("approval"));
        assert!(parked.pending_prompt.is_none());
        assert!(grants(&s, &owner, now).allowed_dirs.is_empty());
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn m4_approval_single_use_is_fenced_across_concurrent_activations() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        let now = now_ms();
        approve(&s, &a, now, Some(1), false);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2).map(|_| {
            let s = s.clone();
            let id = a.id.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                s.consume_run_grants(&[id], now)
            })
        }).collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
        assert_eq!(results.iter().find_map(|r| r.as_ref().err()).unwrap().code, "APPROVAL_CLOSED");
        assert_eq!(s.approval(&a.id).unwrap().uses, 1);
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn task2_mission_directory_grant_ends_durably_but_static_dirs_survive_open() {
        for closure in ["accept", "cancel"] {
            let (s, dir) = test_store();
            let owner = session(&s, dir.path());
            let task = s.create_tasks(vec![NewTask {
                workspace:owner.workspace.clone(), title:"Scoped work".into(), priority:"p2".into(),
                agent_id:Some("coder".into()), ..Default::default()
            }]).unwrap().remove(0);
            s.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", params![owner.id,task.id]).unwrap();
            s.claim_task(task.id,&owner.id).unwrap();
            let extra = dir.path().join("mission-only");
            let project = dir.path().join("project-static");
            let agent = dir.path().join("agent-static");
            for path in [&extra,&project,&agent] { std::fs::create_dir(path).unwrap(); }
            s.set_workspace_allowed_dirs(owner.workspace_id,&[project.to_string_lossy().into()],"operator").unwrap();
            s.set_agent_allowed_dirs("coder",&[agent.to_string_lossy().into()],"operator").unwrap();
            let a = request(&s,&owner,"dir_access",extra.to_str().unwrap());
            s.decide_approval(&a.id,&a.decision_id,ApprovalDecision::Approve {
                expires_at:None,max_uses:None,add_to_project_dirs:false
            },now_ms()).unwrap();
            let input = s.native_launch_inputs(&s.session(&owner.id).unwrap()).unwrap();
            assert!(input.grants.allowed_dirs.contains(&a.target));
            assert_eq!(input.grants.consumed_approval_ids,vec![a.id.clone()]);
            let pending = request(&s,&owner,"dir_access",extra.to_str().unwrap());
            s.complete_task(task.id,Some(&owner.id),"Result").unwrap();
            s.db().execute_batch("CREATE TRIGGER reject_retirement BEFORE INSERT ON audit
                WHEN NEW.action='approval.mission_ended' BEGIN SELECT RAISE(FAIL,'audit unavailable'); END;").unwrap();
            assert!(s.task_action(task.id,closure).is_err());
            assert_eq!(s.approval(&a.id).unwrap().status,"approved","closure and retirement must roll back together");
            assert!(!s.task(task.id).unwrap().reviewed);
            s.db().execute_batch("DROP TRIGGER reject_retirement").unwrap();
            s.task_action(task.id,closure).unwrap();
            assert_eq!(s.decide_approval(&pending.id,&pending.decision_id,ApprovalDecision::Approve {
                expires_at:None,max_uses:None,add_to_project_dirs:false
            },now_ms()).unwrap_err().code,"APPROVAL_CLOSED","a pending request cannot revive ended mission consent");
            let root = s.root.clone();
            drop(s);
            let s = Store::open(&root).unwrap();
            for reopened in [false,true] {
                if reopened { s.task_action(task.id,"reopen").unwrap(); }
                s.reopen_for_terminal(&owner.id).unwrap();
                let input = s.native_launch_inputs(&s.session(&owner.id).unwrap()).unwrap();
                assert!(!input.grants.allowed_dirs.contains(&a.target),
                    "{closure}, reopened={reopened}: Open must not renew directory consent");
                assert!(input.grants.consumed_approval_ids.is_empty());
                assert_eq!(input.grants.allowed_dirs.len(),2,"independent static entries survive");
                assert_eq!(s.approval(&a.id).unwrap().uses,0);
            }
            assert!(s.verify_audit().unwrap().is_ok());
        }
    }

    #[test]
    fn m4_approval_mission_scope_cannot_leak_to_another_assignment() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let task = s.create_tasks(vec![NewTask {
            workspace: dir.path().to_string_lossy().into(), title: "Scoped mission".into(),
            brief: "".into(), priority: "p2".into(), parent_id: None, auto: false,
            tool: None, model: None, permissions: None, depends_on: vec![], created_by: "operator".into(),
            isolation: None, agent_id: Some("coder".into()), done_when: None, origin: None,
            ..Default::default()
        }]).unwrap().remove(0);
        s.db().execute("UPDATE sessions SET task_id=?2 WHERE id=?1", params![owner.id, task.id]).unwrap();
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        assert_eq!(a.task_id, Some(task.id));
        let now = now_ms();
        approve(&s, &a, now, Some(1), false);
        assert!(!s.effective_grants_for_run(&owner.id, Some(task.id), owner.workspace_id, Some("coder"), now).unwrap().allowed_dirs.is_empty());
        assert!(grants(&s, &owner, now).allowed_dirs.is_empty());
        assert!(s.effective_grants_for_run(&owner.id, Some(task.id + 1), owner.workspace_id, Some("coder"), now).unwrap().allowed_dirs.is_empty());
        let other_workspace = dir.path().join("other");
        std::fs::create_dir(&other_workspace).unwrap();
        let other_workspace = s.workspace_id(other_workspace.to_str().unwrap()).unwrap();
        assert!(s.effective_grants_for_run(&owner.id, Some(task.id), other_workspace, Some("coder"), now).unwrap().allowed_dirs.is_empty());
    }

    #[test]
    fn m4_approval_cannot_restart_a_stopped_session() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        s.stop_session(&owner.id, false).unwrap();
        approve(&s, &a, now_ms(), Some(1), false);
        assert_eq!(s.session(&owner.id).unwrap().state, "stopped");
        assert!(s.session(&owner.id).unwrap().pending_prompt.is_none());
        let error = s.request_approval(NewApproval {
            scope_kind: "dir_access".into(), target: owner.workspace.clone(), session_id: Some(owner.id.clone()),
            task_id: None, workspace_id: None, agent_id: None, reason: "Late tool call".into(), minutes: None,
        }).unwrap_err();
        assert_eq!(error.code, "SESSION_STOPPED");
        assert_eq!(s.session(&owner.id).unwrap().state, "stopped");
    }

    #[test]
    fn m4_approval_expiry_poll_closes_request_and_resumes_settled_requester() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let run = s.start_run(&owner.id, "start", "Work", "guarded", "", None).unwrap();
        s.activate_run(&owner.id, run, false, || Ok(())).unwrap();
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        s.finish_run(run, Some(0), "ok", |_, _| panic!("must not nudge")).unwrap();
        s.set_pending(&owner.id, "resume", "Existing continuation", false).unwrap();
        let expiry = a.expires_at.unwrap();
        assert_eq!(s.pending_approvals(expiry - 1).unwrap().len(), 1);
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("approval"));
        assert!(s.pending_approvals(expiry).unwrap().is_empty());
        assert_eq!(s.approval(&a.id).unwrap().status, "expired");
        let resumed = s.session(&owner.id).unwrap();
        assert_eq!((resumed.state.as_str(), resumed.waiting), ("idle", None));
        let prompt = resumed.pending_prompt.unwrap();
        assert!(prompt.contains("Existing continuation"));
        assert!(prompt.contains("expired") && prompt.contains(&a.id));
        assert_eq!(s.approval(&a.id).unwrap().target,owner.workspace);
        assert!(s.sessions_with_pending().unwrap().iter().any(|row| row.id == owner.id));
        s.pending_approvals(expiry + 1).unwrap();
        assert_eq!(s.session(&owner.id).unwrap().pending_prompt.as_deref(), Some(prompt.as_str()));
        assert_eq!(s.db().query_row("SELECT COUNT(*) FROM audit WHERE action='approval.expired' AND subject=?1",
            [&a.id], |r| r.get::<_, i64>(0)).unwrap(), 1);
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn m4_approval_dispatch_expiry_preserves_live_holds_and_stopped_sessions() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        let b = request(&s, &owner, "dir_access", &owner.workspace);
        let stopped = session(&s, dir.path());
        let c = request(&s, &stopped, "dir_access", &owner.workspace);
        s.stop_session(&stopped.id, false).unwrap();
        let ready = session(&s, dir.path());
        let d = request(&s, &ready, "dir_access", &owner.workspace);
        let now = now_ms();
        s.db().execute("UPDATE approvals SET expires_at=?1 WHERE id IN (?2,?3,?4)",
            params![now, a.id, c.id, d.id]).unwrap();
        let runnable = s.sessions_with_pending().unwrap();
        assert!(!runnable.iter().any(|row| row.id == owner.id || row.id == stopped.id));
        assert!(runnable.iter().any(|row| row.id == ready.id));
        assert_eq!(s.approval(&a.id).unwrap().status, "expired");
        assert_eq!(s.approval(&c.id).unwrap().status, "expired");
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("approval"));
        assert_eq!(s.session(&stopped.id).unwrap().state, "stopped");
        assert!(s.session(&stopped.id).unwrap().pending_prompt.is_none());
        s.set_attention(&owner.id, "Independent operator hold", None).unwrap();
        s.db().execute("UPDATE approvals SET expires_at=?1 WHERE id=?2", params![now, b.id]).unwrap();
        s.sessions_with_pending().unwrap();
        assert_eq!(s.approval(&b.id).unwrap().status, "expired");
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("attention"));
        assert!(s.session(&owner.id).unwrap().pending_prompt.unwrap().contains(&b.id));
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn m4_approval_expiry_audit_failure_rolls_back_close_and_resume() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        s.db().execute_batch("CREATE TRIGGER reject_expiry_audit BEFORE INSERT ON audit
            WHEN NEW.action='approval.expired' BEGIN SELECT RAISE(FAIL,'audit unavailable'); END;").unwrap();
        assert!(s.pending_approvals(a.expires_at.unwrap()).is_err());
        assert_eq!(s.approval(&a.id).unwrap().status, "pending");
        assert_eq!(s.session(&owner.id).unwrap().waiting.as_deref(), Some("approval"));
        assert!(s.session(&owner.id).unwrap().pending_prompt.is_none());
    }

    #[test]
    fn m4_approval_desk_expiry_returns_reconciled_session_snapshot() {
        let (s, dir) = test_store();
        let owner = session(&s, dir.path());
        let a = request(&s, &owner, "dir_access", &owner.workspace);
        s.db().execute("UPDATE approvals SET expires_at=?1 WHERE id=?2", params![now_ms(), a.id]).unwrap();
        let desk = s.desk().unwrap();
        assert!(!desk["needs_you"].as_array().unwrap().iter().any(|card| card["approval_id"] == a.id));
        let row = desk["sessions"].as_array().unwrap().iter().find(|row| row["id"] == owner.id).unwrap();
        assert_eq!(row["state"], "idle");
        assert!(s.session(&owner.id).unwrap().pending_prompt.unwrap().contains("expired"));
    }
}
