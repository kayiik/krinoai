//! #89: a project-conversation message is addressable by the id of the event that recorded it, and
//! can be promoted to a work item that remembers where it came from.
//!
//! A message is one `events` row: the operator's `krino.operator_message` custom event, or an
//! agent's `TEXT_MESSAGE_START` (its text arrives as the `TEXT_MESSAGE_CONTENT` events that carry
//! the same `messageId`). The row id is the durable message id; it is already the `id` of every
//! event in the session events API. Promotion copies nothing out of the conversation: the task
//! only records `source_session_id` and `source_message_id`.

use super::*;

/// The most of a message kept for a promoted task (its brief and the origin snapshot).
pub(crate) const MESSAGE_TEXT_MAX: usize = 8000;

/// A message found in a project's conversation.
pub(crate) struct ConversationMessage {
    pub session_id: String,
    pub project: String,
    pub text: String,
}

impl Store {
    /// The message with this id, provided its session belongs to the project.
    pub(crate) fn conversation_message(&self, project_id: i64, message_id: i64) -> Result<ConversationMessage> {
        let missing = || not_found(format!("No message {message_id} in this project's conversation"));
        let (session_id, data): (String, String) = {
            let c = self.db();
            c.query_row(
                "SELECT session_id,data FROM events WHERE id=?1 AND session_id IS NOT NULL
                 AND (type='TEXT_MESSAGE_START' OR (type='CUSTOM' AND json_extract(data,'$.name')='krino.operator_message'))",
                [message_id], |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional()?.ok_or_else(missing)?
        };
        let session = self.session(&session_id).map_err(|_| missing())?;
        let project = if Self::is_assistant_session_in(&self.db(), &session)? {
            // The assistant's conversation is the operator's own and spans projects: the project in
            // the request says where the work goes.
            let found = self.projects_including_managed()?.into_iter().find(|p| p["id"] == project_id);
            found.and_then(|p| p["path"].as_str().map(str::to_owned)).ok_or_else(missing)?
        } else {
            // Any other session is a project conversation only when it is freeform. Work sessions:
            // a mission's, child, scheduled or workflow session; a wired (externally attached)
            // agent, which the plan does not call a conversation; and any session that ever
            // worked a task. Ownership is cleared on release and handoff, so also look at what
            // lasts: its task attempts and its claim events.
            let worker: bool = self.db().query_row(
                "SELECT s.task_id IS NOT NULL OR s.parent_id IS NOT NULL OR s.schedule_id IS NOT NULL OR s.workflow IS NOT NULL
                 OR s.origin<>'launched'
                 OR EXISTS(SELECT 1 FROM tasks t WHERE t.owner_session=s.id)
                 OR EXISTS(SELECT 1 FROM task_attempts ta JOIN runs r ON r.id=ta.run_id WHERE r.session_id=s.id)
                 OR EXISTS(SELECT 1 FROM events e WHERE e.session_id=s.id AND e.type='CUSTOM'
                     AND json_extract(e.data,'$.name')='krino.task' AND json_extract(e.data,'$.value.action')='claimed') FROM sessions s WHERE s.id=?1",
                [&session_id], |r| r.get(0))?;
            let (project_of, project) = self.session_project(&session)?;
            if project_of != project_id {
                return Err(missing());
            }
            if worker {
                return Err(Error::new(409, "NOT_A_CONVERSATION",
                    "Only messages in the project conversation can be promoted, not those of an agent working a mission"));
            }
            project
        };
        let event: Value = serde_json::from_str(&data).unwrap_or(json!({}));
        let text = if event["type"] == "TEXT_MESSAGE_START" {
            // Up to this message's end: a reused messageId must not pull in a later message.
            let c = self.db();
            let mut st = c.prepare(
                "SELECT type,COALESCE(json_extract(data,'$.delta'),'') FROM events
                 WHERE session_id=?1 AND id>?2 AND json_extract(data,'$.messageId')=?3
                 AND type IN ('TEXT_MESSAGE_CONTENT','TEXT_MESSAGE_CHUNK','TEXT_MESSAGE_START','TEXT_MESSAGE_END') ORDER BY id")?;
            let mut rows = st.query(params![session_id, message_id, event["messageId"].as_str()])?;
            let mut text = String::new();
            while let Some(r) = rows.next()? {
                if r.get::<_, String>(0)? == "TEXT_MESSAGE_START" || r.get::<_, String>(0)? == "TEXT_MESSAGE_END"
                    || text.chars().count() >= MESSAGE_TEXT_MAX { break; }
                text.push_str(&r.get::<_, String>(1)?);
            }
            text
        } else {
            event["value"]["text"].as_str().unwrap_or("").to_owned()
        };
        Ok(ConversationMessage { session_id, project, text: clip(text.trim(), MESSAGE_TEXT_MAX) })
    }

    /// The task already promoted from this message, if any.
    pub(crate) fn task_from_message_in(c: &Connection, session_id: &str, message_id: i64) -> Result<Option<i64>> {
        Ok(c.query_row("SELECT id FROM tasks WHERE source_session_id=?1 AND source_message_id=?2",
            params![session_id, message_id], |r| r.get(0)).optional()?)
    }

    /// Record the origin. The text is kept on the task (clipped), and the message's event is exempt
    /// from the per-session event pruning, so the origin outlives both.
    pub(crate) fn set_task_source_in(c: &Connection, task: i64, session_id: &str, message_id: i64, text: &str) -> Result<()> {
        c.execute("UPDATE tasks SET source_session_id=?2,source_message_id=?3,source_message_text=?4 WHERE id=?1",
            params![task, session_id, message_id, clip(text.trim(), MESSAGE_TEXT_MAX)])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn promoted_message_survives_event_pruning_and_keeps_its_text() {
        let (s, dir) = crate::store::test_store();
        let session = s.create_session(NewSession { name: "Talk".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: "copilot".into(), permissions: "guarded".into(), ..Default::default() }).unwrap();
        let said = s.add_event(Some(&session.id), None, json!({"type":"CUSTOM","name":"krino.operator_message","value":{"text":"Keep me"}})).unwrap();
        let said = said["id"].as_i64().unwrap();
        let old = s.add_event(Some(&session.id), None, json!({"type":"CUSTOM","name":"krino.note","value":{}})).unwrap()["id"].as_i64().unwrap();
        let task = s.create_tasks(vec![NewTask { workspace: dir.path().to_string_lossy().into(), title: "T".into(), priority: "p2".into(),
            created_by: "operator".into(), ..Default::default() }]).unwrap().remove(0);
        Store::set_task_source_in(&s.db(), task.id, &session.id, said, "Keep me").unwrap();
        {
            // Fill past the cap, ending just before an id that triggers pruning.
            let c = s.db();
            let last: i64 = c.query_row("SELECT MAX(id) FROM events", [], |r| r.get(0)).unwrap();
            let target = (last + EVENTS_PER_SESSION + 1) / 200 * 200 + 199;
            for _ in last..target {
                c.execute("INSERT INTO events(at,session_id,type,data) VALUES(1,?1,'CUSTOM','{}')", [&session.id]).unwrap();
            }
        }
        s.add_event(Some(&session.id), None, json!({"type":"CUSTOM","name":"krino.note","value":{}})).unwrap();
        let has = |id: i64| s.db().query_row("SELECT COUNT(*) FROM events WHERE id=?1", [id], |r| r.get::<_, i64>(0)).unwrap() == 1;
        assert!(!has(old), "pruning ran and removed an ordinary old event");
        assert!(has(said), "the promoted message's event is kept");
        s.db().execute("DELETE FROM events WHERE session_id=?1", [&session.id]).unwrap();
        let json = s.task_json(&s.task(task.id).unwrap()).unwrap();
        assert_eq!(json["source_message_text"], "Keep me");
        assert_eq!(json["source_message_id"], said);
    }

    #[test]
    fn a_reused_message_id_and_a_huge_message_stay_bounded() {
        let (s, dir) = crate::store::test_store();
        let session = s.create_session(NewSession { name: "Talk".into(), workspace: dir.path().to_string_lossy().into(),
            origin: "launched", tool: "copilot".into(), permissions: "guarded".into(), ..Default::default() }).unwrap();
        let project = s.session_project(&session).unwrap().0;
        let ev = |v: Value| s.add_event(Some(&session.id), None, v).unwrap()["id"].as_i64().unwrap();
        let first = ev(json!({"type":"TEXT_MESSAGE_START","messageId":"m","role":"assistant"}));
        ev(json!({"type":"TEXT_MESSAGE_CONTENT","messageId":"m","delta":"one"}));
        ev(json!({"type":"TEXT_MESSAGE_END","messageId":"m"}));
        let second = ev(json!({"type":"TEXT_MESSAGE_START","messageId":"m","role":"assistant"}));
        ev(json!({"type":"TEXT_MESSAGE_CONTENT","messageId":"m","delta":"two"}));
        assert_eq!(s.conversation_message(project, first).unwrap().text, "one");
        assert_eq!(s.conversation_message(project, second).unwrap().text, "two");
        let huge = ev(json!({"type":"TEXT_MESSAGE_START","messageId":"h","role":"assistant"}));
        for _ in 0..5 { ev(json!({"type":"TEXT_MESSAGE_CONTENT","messageId":"h","delta":"x".repeat(4000)})); }
        assert!(s.conversation_message(project, huge).unwrap().text.chars().count() <= MESSAGE_TEXT_MAX);
    }
}
