use super::*;
use rusqlite::{params, Connection, OptionalExtension};

fn status_in(c: &Connection, key: &str, owner: &str) -> Result<Value> {
    c.query_row("SELECT session_id,deadline,status,delivery,error FROM message_intents WHERE request_id=?1 AND owner=?2",
        params![key,owner], |r| {
            let deadline: i64 = r.get(1)?;
            let status: String = r.get(2)?;
            let now = now_ms();
            let remaining = if status == "pending" { (deadline - now).max(0) } else { 0 };
            Ok(json!({"request_id":key,"session_id":r.get::<_,String>(0)?,"deadline":deadline,
                "server_now":now,"remaining_ms":remaining,"status":status,"delivery":r.get::<_,Option<String>>(3)?,
                "reason":r.get::<_,Option<String>>(4)?}))
        }).optional()?
        .ok_or_else(||not_found("No saved send on this connection"))
}

fn original_request(body: &Value) -> Value {
    let mut message = json!({"request_id":body["request_id"],"text":body["text"]});
    if body["assistant"] == true {
        message["session_id"] = body["session_id"].clone();
        json!([null,message])
    } else {
        json!([body["session_id"],message])
    }
}

fn binding(c: &Connection, s: &SessionRow) -> Result<String> {
    let watch: Option<String> = c.query_row("SELECT value FROM meta WHERE key=?1",
        [format!("assistant-watch:{}",s.id)], |r|r.get(0)).optional()?;
    Ok(json!({"authority":Store::execution_authority_in(c,&format!("session:{}",s.id))?,
        "assignment":Store::input_context_in(c,&s.id)?,"holds":Store::capture_holds_in(c,&s.id)?,
        "watch":watch,"stopped":s.state == "stopped","waiting":s.waiting}).to_string())
}

impl Runner {
    pub fn stage_send(&self, owner: &str, body: &Value) -> Result<Value> {
        if !Store::message_authority().is_null() {
            return Err(Error::new(403,"NOT_ALLOWED","Only the operator can stage a pending send"));
        }
        let key = req_str(body,"request_id")?;
        if key.len() > 128 { return Err(bad("request_id is too long")); }
        let text = req_str(body,"text")?;
        if text.trim().is_empty() { return Err(bad("Enter a message")); }
        let assistant = body["assistant"].as_bool().ok_or_else(||bad("assistant must be a boolean"))?;
        let target = match body.get("session_id") {
            Some(Value::String(id)) => Some(id.as_str()),
            Some(Value::Null) if assistant => None,
            _ => return Err(bad("A conversation is required")),
        };
        let _procs = self.procs.lock().unwrap();
        let prior = self.store.message_receipt(key,&original_request(body))?;
        self.store.tx(|c| {
            let existing: Option<(String,String)> = c.query_row("SELECT owner,request FROM message_intents WHERE request_id=?1",
                [key],|r|Ok((r.get(0)?,r.get(1)?))).optional()?;
            if let Some((principal,request)) = existing {
                if principal != owner || serde_json::from_str::<Value>(&request)? != *body {
                    return Err(conflict("MESSAGE_ID_CONFLICT","This request ID belongs to another message"));
                }
                return status_in(c,key,owner);
            }
            if let Some((session,delivery)) = prior {
                return Ok(json!({"request_id":key,"session_id":session,"status":"sent","delivery":delivery}));
            }
            let s = if assistant {
                let current: Option<String> = c.query_row("SELECT value FROM meta JOIN sessions ON sessions.id=meta.value
                    WHERE key='assistant_session'",[],|r|r.get(0)).optional()?;
                if current.as_deref() != target {
                    let mut error = conflict("CONVERSATION_CHANGED","The current conversation changed.");
                    error.current_session_id = current;
                    return Err(error);
                }
                Store::ensure_assistant_session_in(c)?.ok_or_else(||conflict("ASSISTANT_DISABLED","The assistant is unavailable"))?
            } else { Store::session_in(c,target.ok_or_else(||bad("A conversation is required"))?)? };
            Store::check_operator_continuation_in(c,&s.id)?;
            if Store::operator_queue_len_in(c,&s.id)? >= 20 { return Err(conflict("QUEUE_FULL","This conversation already has 20 queued messages")); }
            c.execute("INSERT INTO message_intents(request_id,owner,request,session_id,context,binding,deadline,status)
                VALUES(?1,?2,?3,?4,?5,?6,?7,'pending')",params![key,owner,body.to_string(),s.id,
                    serde_json::to_string(&Store::input_context_in(c,&s.id)?)?,binding(c,&s)?,now_ms()+5000])?;
            status_in(c,key,owner)
        })
    }

    pub fn send_status(&self, owner: &str, key: &str, cancel: bool) -> Result<Value> {
        self.store.tx(|c| {
            if cancel {
                c.execute("UPDATE message_intents SET status='cancelled' WHERE request_id=?1 AND owner=?2
                    AND status='pending' AND deadline>?3",params![key,owner,now_ms()])?;
            }
            status_in(c,key,owner)
        })
    }

    pub(crate) fn dispatch_send_intents(&self) -> Result<()> {
        let now = now_ms();
        let due = {
            let c = self.store.db();
            let mut q = c.prepare("SELECT request_id FROM message_intents WHERE status='pending' AND deadline<=?1
                ORDER BY deadline,rowid LIMIT 100")?;
            let rows = q.query_map([now],|r|r.get::<_,String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for key in due {
            let procs = self.procs.lock().unwrap();
            let result = self.store.tx(|c| {
                if c.execute("UPDATE message_intents SET status='sent' WHERE request_id=?1 AND status='pending' AND deadline<=?2",
                    params![key,now])? == 0 { return Ok(None); }
                let (request,id,saved):(String,String,String) = c.query_row(
                    "SELECT request,session_id,binding FROM message_intents WHERE request_id=?1",[&key],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?;
                let body:Value = serde_json::from_str(&request)?;
                let s = Store::session_in(c,&id)?;
                let assistant = body["assistant"] == true;
                let current = !assistant || c.query_row("SELECT EXISTS(SELECT 1 FROM meta WHERE key='assistant_session' AND value=?1)",
                    [&id],|r|r.get::<_,bool>(0))?;
                if !current || binding(c,&s)? != saved {
                    return Err(conflict("CONVERSATION_CHANGED","The assignment, permissions or waiting decision changed. Your message was not sent."));
                }
                let text = req_str(&body,"text")?;
                let delivery = self.enqueue_message_in(c,&s,text,assistant,&Store::settings_in(c)?.names(),&procs)?;
                if matches!(delivery,"start"|"resume") && (s.state == "stopped" || s.waiting.as_deref() == Some("failed")) {
                    // This enqueue sets idle/clears the failed wait. Keep the original failure
                    // generation and authority so a second failure, even with the same label, still rejects.
                    let mut resumed:Value = serde_json::from_str(&saved)?;
                    resumed["stopped"] = json!(false);
                    if s.waiting.as_deref() == Some("failed") { resumed["waiting"] = Value::Null; }
                    c.execute("UPDATE message_intents SET binding=?1 WHERE session_id=?2 AND binding=?3 AND status='pending'
                        AND owner=(SELECT owner FROM message_intents WHERE request_id=?4)",
                        params![resumed.to_string(),s.id,saved,key])?;
                }
                Store::record_message_receipt_in(c,&key,&original_request(&body),&s.id,delivery)?;
                c.execute("UPDATE message_intents SET delivery=?2 WHERE request_id=?1",params![key,delivery])?;
                Ok(Some((s.id,text.to_owned())))
            });
            match result {
                Ok(Some((id,text))) => {
                    self.store.add_event(Some(&id),None,json!({"type":"CUSTOM","name":"krino.operator_message","value":{"text":text}}))?;
                    self.store.notify();
                }
                Ok(None) => {}
                Err(e) if (400..500).contains(&e.status) => {
                    self.store.db().execute("UPDATE message_intents SET status='rejected',error=?2 WHERE request_id=?1 AND status='pending'",
                        params![key,e.message])?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}
