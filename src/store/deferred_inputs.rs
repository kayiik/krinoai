//! Deferred operator-authority input retains its original recipient capability ceiling.
use super::*;

/// All database decisions used to assemble one native command, captured under one lock.
pub(crate) struct NativeLaunchInputs {
    pub session: SessionRow,
    pub settings: Settings,
    pub profile: Option<ProfileInputs>,
    pub grants: RunGrants,
    pub task: Option<TaskRow>,
    pub schedule: Option<ScheduleRow>,
    pub first_run: bool,
    pub conversation_route: bool,
    pub ceilings: Value,
    /// GitHub Connections slice: the connection id this launch works
    /// through, resolved from the task under the same lock as the
    /// rest of the capture (see `resolve_task_connection_in`).
    pub connection_id: Option<String>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DeliveredInput {
    native: Value,
    context: InputContext,
    #[serde(default)]
    attempt: Option<DeliveryAttempt>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct DeliveryAttempt {
    workflow_attempt: Option<i64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DeliveryRecovery {
    delivery: DeliveredInput,
    part: String,
    fingerprint: String,
}

impl Store {
    pub(crate) fn native_launch_inputs(&self, session: &SessionRow) -> Result<NativeLaunchInputs> {
        let mut connection=self.db();
        let c=connection.transaction()?;
        let current=Self::session_in(&c,&session.id)?;
        let fields=|s:&SessionRow|json!([s.workspace,s.tool,s.model,s.permissions,s.agent_id,s.task_id,s.env,s.schedule_id]);
        if fields(&current)!=fields(session) {
            return Err(conflict("APPROVAL_CONTEXT_CHANGED","Native session changed before preparation"));
        }
        let task=Self::current_task_in(&c,session)?;
        if let Some(t) = &task { t.check_pickup_profile(&c,session)?; }
        let grants=Self::effective_grants_in(&c,&session.id,task.as_ref().map(|t|t.id),
            task.as_ref().map_or(session.workspace_id,|t|t.workspace_id),session.agent_id.as_deref(),now_ms())?;
        let profile=session.agent_id.as_deref().map(|id| {
            let base = Self::agent_in(&c,id)?;
            let agent = match task.as_ref().filter(|t| session.task_id == Some(t.id)) {
                Some(t) => Self::composed_agent_in(&c,&base,t.stance.as_deref(),&t.extra_addons)?,
                None => base,
            };
            let mut profile = Self::profile_inputs_in(&c,&agent)?;
            // Home-project directories are preview-only; native preparation uses the effective mission.
            profile.allowed_dirs = grants.allowed_dirs.clone();
            Ok::<_, Error>(profile)
        }).transpose()?;
        let first_run=c.query_row("SELECT COUNT(*)=0 FROM runs WHERE session_id=?1
            AND COALESCE(outcome,'') NOT IN ('failed_to_start','held','superseded','stopped_before_start')",
            [&session.id],|r|r.get(0))?;
        let input=NativeLaunchInputs{
            session:current,settings:Self::settings_in(&c)?,profile,grants,
            task:session.task_id.map(|id|Self::task_in(&c,id)).transpose()?,
            schedule:session.schedule_id.as_deref().map(|id|Self::optional_schedule_in(&c,id)).transpose()?.flatten(),
            first_run,conversation_route:c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",
                [format!("conversation-route:{}",session.id)],|r|r.get(0))?,
            ceilings:Self::native_input_ceiling_in(&c,session)?,
            connection_id: match &task {
                Some(t) => Self::resolve_task_connection_in(&c, t)?.map(|r| r.id),
                None => None,
            },
        };
        c.commit()?;
        Ok(input)
    }

    fn deferred_target_context_in(c: &Connection, target: &str) -> Result<Value> {
        let (kind,id)=target.split_once(':').ok_or_else(||internal("Invalid deferred target"))?;
        if kind=="channel" && id=="all" {return Ok(Value::Null);}
        let context=match kind {
            "session"=>Self::input_context_in(c,id)?,
            "task"=>Self::task_context_in(c,Some(&Self::task_in(c,id.parse().map_err(|_|internal("Invalid deferred mission"))?)?))?,
            _=>return Err(internal("Unclassified deferred target")),
        };
        Ok(serde_json::to_value(context)?)
    }

    pub(crate) fn stamp_deferred_input_in(c: &Connection, kind: &str, id: i64, target: &str) -> Result<()> {
        if Self::approved_watch_mutation() {
            let fingerprint=Self::execution_authority_in(c,target)?;
            let mut authority=json!({"target":target,"fingerprint":fingerprint,
                "context":Self::deferred_target_context_in(c,target)?});
            if target=="channel:all" {
                let mut st=c.prepare("SELECT s.id FROM sessions s JOIN mail m ON m.id=?1
                    WHERE s.origin='launched' AND (m.workspace_id IS NULL OR m.workspace_id=COALESCE(
                        (SELECT t.workspace_id FROM tasks t WHERE t.id=s.task_id),s.workspace_id))
                    ORDER BY s.id LIMIT 129")?;
                let recipients=st.query_map([id],|r|r.get::<_,String>(0))?
                    .collect::<std::result::Result<Vec<_>,_>>()?;
                let mut covered=serde_json::Map::new();
                // A bounded private roster. Unprovable/legacy coverage withholds, never expands.
                if recipients.len()<=128 {
                    for session in recipients {
                        let recipient=format!("session:{session}");
                        let fingerprint=match Self::execution_authority_in(c,&recipient) {
                            Ok(fingerprint)=>fingerprint,
                            Err(error) if error.code=="APPROVAL_CONTEXT_CHANGED"=>continue,
                            Err(error)=>return Err(error),
                        };
                        covered.insert(session,json!({"fingerprint":fingerprint,
                            "context_sha256":Self::deferred_context_digest(&Self::deferred_target_context_in(c,&recipient)?)}));
                    }
                }
                authority["recipients"]=Value::Object(covered);
            }
            let encoded=authority.to_string();
            if encoded.len()>32_768 {return Err(internal("Deferred authority exceeds its private bound"));}
            c.execute("INSERT INTO meta(key,value) VALUES(?1,?2)",params![
                format!("input-authority:{kind}:{id}"),encoded])?;
        }
        Ok(())
    }

    fn deferred_context_digest(context: &Value) -> String {
        format!("{:x}",Sha256::digest(context.to_string().as_bytes()))
    }

    fn deferred_input_authority_in(c: &Connection, kind: &str, id: i64) -> Result<Option<Value>> {
        c.query_row("SELECT value FROM meta WHERE key=?1",[format!("input-authority:{kind}:{id}")],
            |r|r.get::<_,String>(0)).optional()?.map(|s|Ok(serde_json::from_str(&s)?)).transpose()
    }

    fn deferred_context_current_in(c: &Connection, authority: &Value) -> Result<bool> {
        let target=authority["target"].as_str().ok_or_else(||internal("Invalid deferred input target"))?;
        if Self::deferred_target_context_in(c,target)?!=authority["context"] {return Ok(false);}
        if !authority["context"].is_null() {
            let context:InputContext=serde_json::from_value(authority["context"].clone())?;
            if let InputContext::Mission{task_id,..}=context {
                if Self::task_team_closed_in(c,task_id)? {return Ok(false);}
            }
        }
        Ok(true)
    }

    pub(crate) fn quarantine_stale_mail_in(c: &Connection, id: i64) -> Result<bool> {
        let key=format!("input-quarantine:mail:{id}");
        if c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1)",[&key],|r|r.get::<_,bool>(0))? {return Ok(true);}
        let Some(authority)=Self::deferred_input_authority_in(c,"mail",id)? else {return Ok(false)};
        if Self::deferred_context_current_in(c,&authority)? {return Ok(false);}
        c.execute("INSERT INTO meta(key,value) VALUES(?1,'historical assignment; operator disposition required')",[key])?;
        Self::audit_in(c,"system","approval.input_quarantined",&format!("mail:{id}"),"Historical assignment")?;
        Ok(true)
    }

    pub(crate) fn deferred_input_deliverable_in(c: &Connection, kind: &str, id: i64, run: Option<i64>) -> Result<bool> {
        let Some(authority)=Self::deferred_input_authority_in(c,kind,id)? else {return Ok(true)};
        if kind=="mail" && Self::quarantine_stale_mail_in(c,id)? {return Ok(false);}
        if !Self::deferred_context_current_in(c,&authority)? {return Ok(false);}
        let Some(run)=run else {return Ok(false)};
        let ceilings:Option<(String,String)>=c.query_row("SELECT m.value,r.session_id FROM meta m JOIN runs r ON r.id=?2
            WHERE m.key=?1 AND r.activated_at IS NOT NULL AND r.ended_at IS NULL",
            params![format!("native-input-authority:{run}"),run],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
        let Some((ceilings,session))=ceilings else {return Ok(false)};
        let snapshot:Value=serde_json::from_str(&ceilings)?;
        if snapshot["delivery"]!=true {return Ok(false);}
        let ceilings=&snapshot["ceilings"];
        let recipient=format!("session:{session}");
        let current=match Self::execution_authority_in(c,&recipient) {
            Ok(current)=>current,
            Err(error) if error.code=="APPROVAL_CONTEXT_CHANGED"=>return Ok(false),
            Err(error)=>return Err(error),
        };
        if ceilings[&recipient]["fingerprint"]!=current {return Ok(false);}
        let target=authority["target"].as_str().ok_or_else(||internal("Invalid deferred input target"))?;
        if target=="channel:all" {
            let covered=&authority["recipients"][&session];
            if covered["fingerprint"]!=ceilings[&recipient]["fingerprint"]
                || covered["context_sha256"]!=Self::deferred_context_digest(&ceilings[&recipient]["context"]) {
                return Ok(false);
            }
        }
        Ok(ceilings[target]["fingerprint"]==authority["fingerprint"]
            && ceilings[target]["context"]==authority["context"]
            && Self::deferred_target_context_in(c,target)?==authority["context"])
    }

    pub(crate) fn materialize_deferred_input_in(c: &Connection, kind: &str, id: i64, session: &str) -> Result<bool> {
        let Some(authority)=Self::deferred_input_authority_in(c,kind,id)? else {return Ok(true)};
        let target=authority["target"].as_str().ok_or_else(||internal("Invalid deferred input target"))?;
        let mut valid=match Self::execution_authority_in(c,target) {
            Ok(current)=>authority["fingerprint"]==current,
            Err(error) if error.code=="APPROVAL_CONTEXT_CHANGED"=>false,
            Err(error)=>return Err(error),
        };
        valid &= Self::deferred_target_context_in(c,target)?==authority["context"];
        match Self::check_authorized_work_in(c,"session",session) {
            Ok(())=>{},
            Err(error) if error.code=="APPROVAL_CONTEXT_CHANGED"=>valid=false,
            Err(error)=>return Err(error),
        }
        if !valid {
            c.execute("UPDATE sessions SET state='needs_you',waiting='approval_context',
                activity='Deferred input approval context changed; explicit operator recovery required' WHERE id=?1",[session])?;
            let held=format!("input-authority-held:{kind}:{id}");
            if c.execute("INSERT OR IGNORE INTO meta(key,value) VALUES(?1,'held')",[held])?>0 {
                Self::audit_in(c,"system","approval.input_held",session,&format!("{kind}:{id}"))?;
            }
            return Ok(false);
        }
        let fingerprint=Self::execution_authority_in(c,&format!("session:{session}"))?;
        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",params![
            format!("approved-work:session:{session}"),fingerprint])?;
        let key=format!("pending-inputs:{session}");
        let pending:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",[&key],|r|r.get(0)).optional()?;
        let mut pending:Vec<Value>=pending.map(|s|serde_json::from_str(&s)).transpose()?.unwrap_or_default();
        let input=json!({"kind":kind,"id":id});
        if !pending.iter().any(|entry|entry["kind"]==kind && entry["id"]==id) {pending.push(input);}
        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",params![key,serde_json::to_string(&pending)?])?;
        Ok(true)
    }

    pub(super) fn link_deferred_part_in(c: &Connection, session: &str, source: i64, part: &str) -> Result<()> {
        Self::update_deferred_reference_in(c,session,"operator",source,"part",json!(part))
    }

    pub(super) fn record_deferred_delivery_in(c: &Connection, session: &str, kind: &str, source: i64, run: i64) -> Result<()> {
        let delivery=Self::delivered_input_in(c,session,run)?;
        Self::update_deferred_reference_in(c,session,kind,source,"run",json!(run))?;
        Self::update_deferred_reference_in(c,session,kind,source,"delivery",serde_json::to_value(delivery)?)
    }

    fn delivered_input_in(c: &Connection, session: &str, run: i64) -> Result<DeliveredInput> {
        let context=Self::input_context_in(c,session)?;
        let workflow_attempt=match &context {
            InputContext::Mission{task_id,..}=>Self::current_workflow_attempt_in(c,*task_id)?,
            InputContext::Conversation=>None,
        };
        Ok(DeliveredInput{native:Self::native_receipt_identity_in(c,run)?,context,
            attempt:Some(DeliveryAttempt{workflow_attempt})})
    }

    fn update_deferred_reference_in(c: &Connection, session: &str, kind: &str, source: i64, field: &str, value: Value) -> Result<()> {
        if Self::deferred_input_authority_in(c,kind,source)?.is_none() {return Ok(());}
        let key=format!("pending-inputs:{session}");
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",[&key],|r|r.get(0)).optional()?;
        let mut refs:Vec<Value>=saved.map(|s|serde_json::from_str(&s)).transpose()?.unwrap_or_default();
        if let Some(entry)=refs.iter_mut().find(|r|r["kind"]==kind && r["id"]==source) {
            entry[field]=value;
        } else {
            let mut entry=json!({"kind":kind,"id":source});
            entry[field]=value;
            refs.push(entry);
        }
        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",params![key,serde_json::to_string(&refs)?])?;
        Ok(())
    }

    fn delivery_current_in(c: &Connection, session: &str, delivery: &DeliveredInput) -> Result<bool> {
        let Some(run)=delivery.native["run_id"].as_i64() else {return Ok(false)};
        if delivery.native["legacy"]==true || delivery.native["session_id"]!=session
            || Self::native_receipt_identity_in(c,run)?!=delivery.native
            || Self::input_context_in(c,session)?!=delivery.context {return Ok(false);}
        if let InputContext::Mission{task_id,..}=&delivery.context {
            match Self::check_operator_continuation_in(c,session) {
                Ok(())=>{},
                Err(error) if matches!(error.code.as_str(),"TASK_CLOSED" | "TASK_REASSIGNED")=>return Ok(false),
                Err(error)=>return Err(error),
            }
            let attempt=match &delivery.attempt {
                Some(attempt)=>attempt.workflow_attempt,
                // Older typed deliveries can prove an effective attempt only through attributed work.
                None if delivery.native["task_id"]==*task_id=>delivery.native["workflow_attempt"].as_i64(),
                None=>return Ok(false),
            };
            if attempt!=Self::current_workflow_attempt_in(c,*task_id)? {return Ok(false);}
        }
        Ok(c.query_row("SELECT activated_at IS NOT NULL AND ended_at IS NOT NULL
            AND outcome IN ('stopped','interrupted','failed','timeout') FROM runs WHERE id=?1",
            [run],|r|r.get(0))?)
    }

    pub(super) fn authorize_delivery_recovery_in(c: &Connection, session: &str, part: &str) -> Result<()> {
        let key=format!("pending-inputs:{session}");
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",[&key],|r|r.get(0)).optional()?;
        let Some(saved)=saved else {return Ok(())};
        let mut refs:Vec<Value>=serde_json::from_str(&saved)?;
        for entry in &mut refs {
            let Some(run)=entry["run"].as_i64() else {continue};
            let delivery=if entry["delivery"].is_null() {
                // Legacy references still need an exact native identity and a real read receipt.
                let read=match entry["kind"].as_str() {
                    Some("mail")=>c.query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1 AND session_id=?2)",
                        params![entry["id"].as_i64(),session],|r|r.get::<_,bool>(0))?,
                    Some("operator")=>c.query_row("SELECT EXISTS(SELECT 1 FROM operator_messages
                        WHERE id=?1 AND session_id=?2 AND delivered_via='tool' AND delivered_at IS NOT NULL)",
                        params![entry["id"].as_i64(),session],|r|r.get::<_,bool>(0))?,
                    _=>false,
                };
                if !read {continue;}
                let native=Self::native_receipt_identity_in(c,run)?;
                let context=match native["task_id"].as_i64() {
                    Some(task_id)=>InputContext::Mission{task_id,assignment:native["assignment"].as_str().unwrap_or_default().into(),
                        connection_id: Self::task_in(c, task_id).ok().and_then(|t| t.connection_id)},
                    None=>InputContext::Conversation,
                };
                DeliveredInput{native,context,attempt:None}
            } else {serde_json::from_value(entry["delivery"].clone())?};
            if delivery.native["run_id"]!=run || !Self::delivery_current_in(c,session,&delivery)? {continue;}
            let recovery=DeliveryRecovery{delivery,part:part.into(),
                fingerprint:Self::execution_authority_in(c,&format!("session:{session}"))?};
            entry["recovery"]=serde_json::to_value(recovery)?;
        }
        c.execute("UPDATE meta SET value=?2 WHERE key=?1",params![key,serde_json::to_string(&refs)?])?;
        Ok(())
    }

    fn delivery_recovery_current_in(c: &Connection, session: &str, entry: &Value) -> Result<bool> {
        if entry["recovery"].is_null() {return Ok(false);}
        let recovery:DeliveryRecovery=serde_json::from_value(entry["recovery"].clone())?;
        Ok(recovery.delivery.native["run_id"]==entry["run"]
            && Self::delivery_current_in(c,session,&recovery.delivery)?
            && recovery.fingerprint==Self::execution_authority_in(c,&format!("session:{session}"))?)
    }

    pub(super) fn consume_deferred_parts_in(c: &Connection, session: &str, run: i64, parts: &[String]) -> Result<()> {
        let key=format!("pending-inputs:{session}");
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",[&key],|r|r.get(0)).optional()?;
        if let Some(saved)=saved {
            let mut refs:Vec<Value>=serde_json::from_str(&saved)?;
            for entry in &mut refs {
                if entry["part"].as_str().is_some_and(|id|parts.iter().any(|part|part==id)) {
                    entry["run"]=json!(run);
                    entry["delivery"]=serde_json::to_value(Self::delivered_input_in(c,session,run)?)?;
                } else if entry["recovery"]["part"].as_str().is_some_and(|id|parts.iter().any(|part|part==id))
                    && Self::delivery_recovery_current_in(c,session,entry)? {
                    entry["recovery_run"]=json!(run);
                }
            }
            c.execute("UPDATE meta SET value=?2 WHERE key=?1",params![key,serde_json::to_string(&refs)?])?;
        }
        Ok(())
    }

    pub(super) fn retire_deferred_turn_in(c: &Connection, session: &str, run: i64) -> Result<()> {
        let key=format!("pending-inputs:{session}");
        let saved:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",[&key],|r|r.get(0)).optional()?;
        if let Some(saved)=saved {
            let mut refs:Vec<Value>=serde_json::from_str(&saved)?;
            refs.retain(|entry|entry["run"]!=run && entry["recovery_run"]!=run);
            c.execute("UPDATE meta SET value=?2 WHERE key=?1",params![key,serde_json::to_string(&refs)?])?;
        }
        Ok(())
    }

    pub(crate) fn validate_deferred_release_in(c: &Connection, session: &str) -> Result<()> {
        let pending:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("pending-inputs:{session}")],|r|r.get(0)).optional()?;
        if let Some(pending)=pending {
            for input in serde_json::from_str::<Vec<Value>>(&pending)? {
                let authority=Self::deferred_input_authority_in(c,input["kind"].as_str()
                    .ok_or_else(||internal("Invalid deferred input kind"))?,input["id"].as_i64()
                    .ok_or_else(||internal("Invalid deferred input id"))?)?
                    .ok_or_else(||internal("Missing deferred input authority"))?;
                let target=authority["target"].as_str().ok_or_else(||internal("Invalid deferred target"))?;
                if target=="channel:all" && Self::delivery_recovery_current_in(c,session,&input)? {continue;}
                if authority["fingerprint"]!=Self::execution_authority_in(c,target)?
                    || authority["context"]!=Self::deferred_target_context_in(c,target)? {
                    return Err(conflict("APPROVAL_CONTEXT_CHANGED","Deferred input authority changed before release"));
                }
            }
        }
        Ok(())
    }

    fn native_input_ceiling_in(c: &Connection, session: &SessionRow) -> Result<Value> {
        let mut ceilings=serde_json::Map::new();
        ceilings.insert("channel:all".into(),json!({
            "fingerprint":Self::execution_authority_in(c,"channel:all")?,"context":Value::Null}));
        let target=format!("session:{}",session.id);
        ceilings.insert(target.clone(),json!({"fingerprint":Self::execution_authority_in(c,&target)?,
            "context":Self::deferred_target_context_in(c,&target)?}));
        if let Some(task)=Self::current_task_in(c,session)? {
            let target=format!("task:{}",task.id);
            ceilings.insert(target.clone(),json!({"fingerprint":Self::execution_authority_in(c,&target)?,
                "context":Self::deferred_target_context_in(c,&target)?}));
        }
        if let Some(id)=&session.schedule_id {
            let target=format!("schedule:{id}");
            let authority=if Self::optional_schedule_in(c,id)?.is_some() {
                json!({"fingerprint":Self::execution_authority_in(c,&target)?,"context":Value::Null})
            } else {Value::Null};
            ceilings.insert(target,authority);
        }
        Ok(Value::Object(ceilings))
    }

    pub(crate) fn record_prepared_native_run(&self, run: i64, prepared: &Value) -> Result<()> {
        let encoded=prepared.to_string();
        if encoded.len()>32_768 {return Err(internal("Prepared native authority exceeds its private bound"));}
        self.db().execute("INSERT INTO meta(key,value) VALUES(?1,?2)",
            params![format!("prepared-native:{run}"),encoded])?;
        Ok(())
    }

    pub(crate) fn record_native_input_ceiling_in(c: &Connection, session: &SessionRow, run: i64) -> Result<()> {
        let prepared:Option<String>=c.query_row("SELECT value FROM meta WHERE key=?1",
            [format!("prepared-native:{run}")],|r|r.get(0)).optional()?;
        let current=Self::native_input_ceiling_in(c,session)?;
        let mut prepared=match prepared {
            Some(prepared)=>serde_json::from_str::<Value>(&prepared)?,
            #[cfg(test)]
            None=>{
                let permissions:String=c.query_row("SELECT permissions FROM runs WHERE id=?1",[run],|r|r.get(0))?;
                json!({"ceilings":current,"permissions":permissions,"allow_publish":false,"interactive":false,"files":[]})
            }
            #[cfg(not(test))]
            None=>return Err(conflict("APPROVAL_CONTEXT_CHANGED","Native preparation receipt is missing")),
        };
        let recorded:String=c.query_row("SELECT permissions FROM runs WHERE id=?1",[run],|r|r.get(0))?;
        if prepared["ceilings"]!=current || prepared["permissions"]!=recorded {
            return Err(conflict("APPROVAL_CONTEXT_CHANGED","Prepared native capabilities changed before release"));
        }
        for file in prepared["files"].as_array().ok_or_else(||internal("Invalid native preparation files"))? {
            let path=file["path"].as_str().ok_or_else(||internal("Invalid native preparation path"))?;
            let contents=std::fs::read(path).map_err(|_|conflict("APPROVAL_CONTEXT_CHANGED","Prepared native configuration is unavailable"))?;
            if file["sha256"]!=format!("{:x}",Sha256::digest(contents)) {
                return Err(conflict("APPROVAL_CONTEXT_CHANGED","Prepared native configuration changed before release"));
            }
        }
        // Watch input never confers run-wide publication or interactive authority.
        prepared["delivery"]=json!(prepared["allow_publish"]==false && prepared["interactive"]==false
            && prepared["permissions"]==session.permissions);
        let pending:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key=?1 AND value<>'[]')",
            [format!("pending-inputs:{}",session.id)],|r|r.get(0))?;
        if pending && prepared["delivery"]!=true {
            return Err(conflict("APPROVAL_CONTEXT_CHANGED",
                "Deferred input does not authorize this run's publication or interactive capabilities"));
        }
        c.execute("INSERT OR REPLACE INTO meta(key,value) VALUES(?1,?2)",
            params![format!("native-input-authority:{run}"),prepared.to_string()])?;
        Ok(())
    }

    pub(crate) fn renew_deferred_inputs_in(c: &Connection, session: &str) -> Result<()> {
        let mut st=c.prepare("SELECT key,value FROM meta WHERE
            (key LIKE 'input-authority:operator:%' AND EXISTS(SELECT 1 FROM operator_messages m
                WHERE key='input-authority:operator:'||m.id AND m.session_id=?1))
            OR (key LIKE 'input-authority:mail:%' AND EXISTS(SELECT 1 FROM mail m
                WHERE key='input-authority:mail:'||m.id AND (m.to_session=?1 OR EXISTS(
                    SELECT 1 FROM tasks t WHERE t.id=m.to_task AND t.owner_session=?1))))")?;
        let rows=st.query_map([session],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?
            .collect::<std::result::Result<Vec<_>,_>>()?;
        for (key,value) in rows {
            let mut authority:Value=serde_json::from_str(&value)?;
            let target=authority["target"].as_str().ok_or_else(||internal("Invalid deferred target"))?;
            if !Self::deferred_context_current_in(c,&authority)? {continue;}
            if let Some(id)=key.strip_prefix("input-authority:mail:") {
                let id=id.parse().map_err(|_|internal("Invalid deferred mail id"))?;
                if Self::quarantine_stale_mail_in(c,id)? {continue;}
            }
            authority["fingerprint"]=json!(Self::execution_authority_in(c,target)?);
            c.execute("UPDATE meta SET value=?2 WHERE key=?1",params![key,authority.to_string()])?;
        }
        Ok(())
    }
}
