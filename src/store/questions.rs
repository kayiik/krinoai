//! Question rounds: an agent publishes questions with recommended choices; the operator answers once.
use super::*;

const ID_MAX: usize = 64;

/// Added to a grouped answer when the agent's "Ask again when an answer is unclear" setting is on (#11).
pub const FOLLOW_UP_NOTE: &str = "If any answer is incomplete or ambiguous, ask a follow-up question instead of assuming. Items marked delegated or skipped are not ambiguous.";

fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= ID_MAX
        && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

fn bounded(v: &Value, key: &str, max: usize) -> Result<Option<String>> {
    match v.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.chars().count() <= max => Ok(Some(s.clone())),
        Some(Value::String(_)) => Err(bad(format!("{key} is longer than {max} characters"))),
        Some(_) => Err(bad(format!("{key} must be a string"))),
    }
}

/// Validate one published question into its stored body.
fn question_body(q: &Value) -> Result<(String, Value)> {
    let id = q.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
    if !valid_id(&id) {
        return Err(bad("each question needs an id of letters, digits, '_', '.' or '-'"));
    }
    let headline = bounded(q, "headline", 500)?.filter(|h| !h.trim().is_empty());
    let Some(headline) = headline else {
        return Err(bad(format!("question {id} needs a headline")));
    };
    let mut choices = vec![];
    if let Some(cs) = q.get("choices") {
        let cs = cs.as_array().ok_or_else(|| bad("choices must be an array"))?;
        if cs.len() > 8 {
            return Err(bad("at most 8 choices per question"));
        }
        for c in cs {
            let cid = c.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            if !valid_id(&cid) {
                return Err(bad(format!("question {id} has a choice without a valid id")));
            }
            let label = bounded(c, "label", 300)?.filter(|l| !l.trim().is_empty());
            let Some(label) = label else {
                return Err(bad(format!("choice {cid} of {id} needs a label")));
            };
            choices.push(json!({
                "id": cid, "label": label, "detail": bounded(c, "detail", 1000)?,
                "recommended": c.get("recommended").and_then(Value::as_bool).unwrap_or(false)
            }));
        }
    }
    Ok((
        id,
        json!({
            "headline": headline, "why": bounded(q, "why", 2000)?, "assumption": bounded(q, "assumption", 1000)?,
            "blocks": bounded(q, "blocks", 500)?, "owner": bounded(q, "owner", 200)?, "group": bounded(q, "group", 100)?,
            "choices": choices,
        }),
    ))
}

#[derive(Clone, Debug)]
pub struct QuestionSet {
    pub id: String,
    pub session_id: String,
    pub title: String,
    pub intro: Option<String>,
    pub file: Option<String>,
    pub round: i64,
    pub state: String,
    pub summary: Option<String>,
    pub brief: Option<String>,
    pub questions: Vec<QuestionRow>,
}

#[derive(Clone, Debug)]
pub struct QuestionRow {
    pub id: String,
    pub round: i64,
    pub body: Value,
    pub answer: Option<Value>,
    pub withdrawn: Option<String>,
}

impl QuestionSet {
    pub fn round_questions(&self, round: i64) -> Vec<&QuestionRow> {
        self.questions
            .iter()
            .filter(|q| q.round == round && q.withdrawn.is_none())
            .collect()
    }

    pub fn to_json(&self) -> Value {
        json!({
            "id": self.id, "set_id": self.id, "session_id": self.session_id, "title": self.title,
            "intro": self.intro, "file": self.file, "round": self.round, "state": self.state,
            "summary": self.summary, "brief": self.brief,
            "questions": self.round_questions(self.round).iter().map(|q| {
                let mut b = q.body.clone();
                b["id"] = json!(q.id);
                b["answer"] = q.answer.clone().unwrap_or(Value::Null);
                b
            }).collect::<Vec<_>>(),
        })
    }

    fn answer_words(&self, q: &QuestionRow) -> String {
        let Some(a) = &q.answer else {
            return "not answered yet".into();
        };
        match a["kind"].as_str().unwrap_or("") {
            "choice" => {
                let cid = a["choice_id"].as_str().unwrap_or("");
                let label = q.body["choices"]
                    .as_array()
                    .and_then(|cs| cs.iter().find(|c| c["id"] == cid))
                    .and_then(|c| c["label"].as_str())
                    .unwrap_or("");
                format!("chose ({cid}) {label}").trim().to_owned()
            }
            "own" => format!(
                "in their own words: {}",
                serde_json::to_string(a["words"].as_str().unwrap_or("")).unwrap_or_default()
            ),
            "owner" => format!(
                "left for {}{}",
                q.body["owner"].as_str().unwrap_or("its owner"),
                q.body["assumption"]
                    .as_str()
                    .map(|s| format!("; your assumption stands: {s}"))
                    .unwrap_or_default()
            ),
            "agent" => "delegated to you (Let the agent decide): choose, and say why".into(),
            _ => format!(
                "skipped, NOT decided{}; it is asked again when you publish the next round",
                q.body["assumption"]
                    .as_str()
                    .map(|s| format!(": keep working on the assumption {s} for now"))
                    .unwrap_or_else(|| ": use your own best assumption for now".into())
            ),
        }
    }

    /// The answer listing for one round.
    pub fn answers_text(&self, round: i64) -> String {
        let qs = self.round_questions(round);
        let answered = qs.iter().filter(|q| q.answer.as_ref().is_some_and(|a| a["kind"] != "skipped")).count();
        let mut lines = vec![format!(
            "Question set {}, round {round}: {answered} of {} decided.",
            self.id,
            qs.len()
        )];
        for q in &qs {
            lines.push(format!(
                "{}. {}: {}",
                q.id,
                first_line(q.body["headline"].as_str().unwrap_or(""), 80),
                self.answer_words(q)
            ));
        }
        lines.push(match self.state.as_str() {
            "open" => "The operator is still answering. Stop and end your turn; Krino resumes you with the answers.".into(),
            "answered" => format!(
                "Next: continue the work with these decisions. If new questions come up, publish them as round {} with krino-publish_questions and setId {}. Only if you were asked to plan before implementing, call krino-settle_questions with a summary and an implementation brief instead of implementing.",
                self.round + 1, self.id
            ),
            "settled" => "The set is settled; Krino sends you the brief when the operator starts the implementation.".into(),
            "implementing" => "The operator started the implementation.".into(),
            _ => "The set was withdrawn.".into(),
        });
        lines.join("\n")
    }
}

impl Store {
    fn load_set(c: &Connection, id: &str) -> Result<QuestionSet> {
        let mut set = c
            .query_row(
                "SELECT id,session_id,title,intro,file,round,state,summary,brief FROM question_sets WHERE id=?1",
                [id],
                |r| {
                    Ok(QuestionSet {
                        id: r.get(0)?,
                        session_id: r.get(1)?,
                        title: r.get(2)?,
                        intro: r.get(3)?,
                        file: r.get(4)?,
                        round: r.get(5)?,
                        state: r.get(6)?,
                        summary: r.get(7)?,
                        brief: r.get(8)?,
                        questions: vec![],
                    })
                },
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => not_found(format!("No question set {id}")),
                other => other.into(),
            })?;
        let mut st = c.prepare(
            "SELECT id,round,body,answer,withdrawn FROM questions WHERE set_id=?1 ORDER BY round,seq",
        )?;
        set.questions = st
            .query_map([id], |r| {
                let body: String = r.get(2)?;
                let answer: Option<String> = r.get(3)?;
                Ok(QuestionRow {
                    id: r.get(0)?,
                    round: r.get(1)?,
                    body: serde_json::from_str(&body).unwrap_or(json!({})),
                    answer: answer.and_then(|a| serde_json::from_str(&a).ok()),
                    withdrawn: r.get(4)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(set)
    }

    pub fn question_set(&self, id: &str) -> Result<QuestionSet> {
        let db = self.db();
        Self::load_set(&db, id)
    }

    fn own_set(c: &Connection, id: &str, session: &str) -> Result<QuestionSet> {
        let set = Self::load_set(c, id)?;
        if set.session_id != session {
            return Err(Error::new(404, "NOT_YOURS", "That question set belongs to another session."));
        }
        Ok(set)
    }

    /// Publish a new set or the next round. Returns the agent-facing text.
    pub fn publish_questions(&self, session: &str, input: &Value) -> Result<String> {
        let title = bounded(input, "title", 200)?.filter(|t| !t.trim().is_empty());
        let Some(title) = title else {
            return Err(bad("title is required"));
        };
        let qs = input
            .get("questions")
            .and_then(Value::as_array)
            .filter(|q| !q.is_empty())
            .ok_or_else(|| bad("questions must be a non-empty array"))?;
        if qs.len() > 20 {
            return Err(bad("at most 20 questions per publish"));
        }
        let parsed: Vec<(String, Value)> = qs.iter().map(question_body).collect::<Result<_>>()?;
        let intro = bounded(input, "intro", 4000)?;
        let file = bounded(input, "file", 1000)?;
        let mutation = bounded(input, "mutationId", 200)?;
        let set_id = bounded(input, "setId", 64)?;
        let text = self.tx(|c| {
            if let (Some(m), Some(sid)) = (&mutation, &set_id) {
                let seen: String = c
                    .query_row("SELECT mutations FROM question_sets WHERE id=?1", [sid], |r| r.get(0))
                    .unwrap_or_default();
                if let Some(t) = serde_json::from_str::<Value>(&seen).ok().and_then(|v| v.get(m).cloned()) {
                    return Ok(t.as_str().unwrap_or_default().to_owned());
                }
            }
            let now = now_ms();
            let (id, round, kind, carried) = match &set_id {
                None => {
                    let id = format!("qs_{}", random_alnum(10));
                    c.execute(
                        "INSERT INTO question_sets(id,session_id,title,intro,file,round,state,created_at,updated_at) VALUES(?1,?2,?3,?4,?5,1,'open',?6,?6)",
                        params![id, session, title, intro, file, now],
                    )?;
                    (id, 1, "new-set", vec![])
                }
                Some(sid) => {
                    let set = Self::own_set(c, sid, session)?;
                    match set.state.as_str() {
                        "open" => (set.id.clone(), set.round, "added", vec![]),
                        "answered" => {
                            let next = set.round + 1;
                            let carried: Vec<String> = set
                                .round_questions(set.round)
                                .iter()
                                .filter(|q| q.answer.as_ref().is_some_and(|a| a["kind"] == "skipped"))
                                .map(|q| q.id.clone())
                                .collect();
                            for q in &carried {
                                c.execute(
                                    "UPDATE questions SET round=?3, answer=NULL WHERE set_id=?1 AND id=?2",
                                    params![set.id, q, next],
                                )?;
                            }
                            c.execute(
                                "UPDATE question_sets SET round=?2, state='open', title=?3, intro=COALESCE(?4,intro), updated_at=?5 WHERE id=?1",
                                params![set.id, next, title, intro, now],
                            )?;
                            (set.id.clone(), next, "new-round", carried)
                        }
                        other => {
                            return Err(conflict(
                                "QUESTION_SET_CLOSED",
                                format!("Question set {sid} is {other}; publish a new set without setId."),
                            ))
                        }
                    }
                }
            };
            let mut seq: i64 = c.query_row(
                "SELECT COALESCE(MAX(seq),0) FROM questions WHERE set_id=?1",
                [&id],
                |r| r.get(0),
            )?;
            for (qid, body) in &parsed {
                let exists: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM questions WHERE set_id=?1 AND id=?2)",
                    params![id, qid],
                    |r| r.get(0),
                )?;
                if exists {
                    return Err(conflict("QUESTION_ID_USED", format!("Question id {qid} is already used in set {id}.")));
                }
                seq += 1;
                c.execute(
                    "INSERT INTO questions(set_id,id,round,seq,body) VALUES(?1,?2,?3,?4,?5)",
                    params![id, qid, round, seq, body.to_string()],
                )?;
            }
            c.execute(
                "UPDATE sessions SET updated_at=?2,
                 state=CASE WHEN state='idle' THEN 'needs_you' ELSE state END,
                 waiting=CASE WHEN state='idle' THEN 'questions' ELSE waiting END WHERE id=?1",
                params![session, now],
            )?;
            Self::advance_hold_generation_in(c, &id, "question")?;
            let n = parsed.len();
            let plural = if n == 1 { "question" } else { "questions" };
            let mut lines = vec![match kind {
                "new-set" => format!("Published question set {id}, round 1: {n} {plural}."),
                "new-round" => format!("Published round {round} of question set {id}: {n} {plural}."),
                _ => format!("Added {n} {plural} to round {round} of question set {id}."),
            }];
            if !carried.is_empty() {
                lines.push(format!(
                    "It also asks again the {} question(s) the operator skipped in round {}: {}.",
                    carried.len(),
                    round - 1,
                    carried.join(", ")
                ));
            }
            lines.push("The operator answers them in Krino; Krino resumes this session with the answers.".into());
            lines.push("Stop now: do not implement; end your turn with a short summary of what you asked.".into());
            let text = lines.join("\n");
            if let Some(m) = &mutation {
                let seen: String = c.query_row("SELECT mutations FROM question_sets WHERE id=?1", [&id], |r| r.get(0))?;
                let mut v: Value = serde_json::from_str(&seen).unwrap_or(json!({}));
                v[m] = json!(text);
                c.execute("UPDATE question_sets SET mutations=?2 WHERE id=?1", params![id, v.to_string()])?;
            }
            Self::audit_in(c, session, "questions.publish", &id, &title)?;
            Ok(text)
        })?;
        self.notify();
        Ok(text)
    }

    /// Whether the session's agent asks again about unclear answers (#11). Sessions without an agent keep the default.
    pub fn session_follow_up_on_unclear_answers(&self, session: &str) -> Result<bool> {
        match self.session(session)?.agent_id {
            Some(agent) => Ok(self.agent(&agent)?.follow_up_on_unclear_answers),
            None => Ok(true),
        }
    }

    pub fn read_answers(&self, session: &str, set_id: &str, round: Option<i64>) -> Result<String> {
        let db = self.db();
        let set = Self::own_set(&db, set_id, session)?;
        let round = round.unwrap_or(set.round);
        if round < 1 || round > set.round {
            return Err(bad(format!("round must be between 1 and {}", set.round)));
        }
        Ok(set.answers_text(round))
    }

    /// Record the operator's answers for the current round; unanswered questions count as skipped.
    #[cfg(test)]
    pub fn answer_round(&self, set_id: &str, answers: &[Value]) -> Result<QuestionSet> {
        let set = self.tx(|c| Self::answer_round_in(c, set_id, answers))?;
        self.notify();
        Ok(set)
    }

    /// Record answers and queue their delivery in one transaction, so a crash can't leave a round
    /// answered with nothing on its way to the agent. `running`: hand them over with the agent's next
    /// Krino call instead of a resume. Returns how they will be delivered.
    pub fn answer_and_deliver(
        &self,
        set_id: &str,
        answers: &[Value],
        running: bool,
        publish: bool,
        prompt: impl FnOnce(&QuestionSet) -> String,
    ) -> Result<(QuestionSet, &'static str)> {
        let out = self.tx(|c| {
            let set = Self::answer_round_in(c, set_id, answers)?;
            let s = Self::session_in(c, &set.session_id)?;
            let delivery = if s.origin != "launched" {
                "read_answers"
            } else if running && !publish {
                Self::insert_operator_input_in(c, &s.id, &prompt(&set), None)?;
                "next_tool_result"
            } else {
                Self::set_pending_in(c, &s.id, "answers", &prompt(&set), publish)?;
                Self::prioritize_operator_pending_in(c, &s.id)?;
                "resume"
            };
            Self::reconcile_holds_in(c, &s.id)?;
            Ok((set, delivery))
        })?;
        self.notify();
        Ok(out)
    }

    fn answer_round_in(c: &Connection, set_id: &str, answers: &[Value]) -> Result<QuestionSet> {
        {
            let set = Self::load_set(c, set_id)?;
            if set.state != "open" {
                return Err(conflict("QUESTION_SET_NOT_OPEN", format!("Question set {set_id} is {}", set.state)));
            }
            let now = now_ms();
            let current = set.round_questions(set.round);
            for a in answers {
                let qid = a.get("question_id").and_then(Value::as_str).unwrap_or("");
                let Some(q) = current.iter().find(|q| q.id == qid) else {
                    return Err(bad(format!("{qid} is not an open question of this round")));
                };
                let kind = a.get("kind").and_then(Value::as_str).unwrap_or("");
                let stored = match kind {
                    "choice" => {
                        let cid = a.get("choice_id").and_then(Value::as_str).unwrap_or("");
                        let known = q.body["choices"].as_array().is_some_and(|cs| cs.iter().any(|c| c["id"] == cid));
                        if !known {
                            return Err(bad(format!("{cid} is not a choice of {qid}")));
                        }
                        json!({"kind": "choice", "choice_id": cid, "at": rfc3339(now)})
                    }
                    "own" => {
                        let words = a.get("words").and_then(Value::as_str).map(str::trim).unwrap_or("");
                        if words.is_empty() {
                            return Err(bad(format!("{qid}: own words are empty")));
                        }
                        json!({"kind": "own", "words": clip(words, 4000), "at": rfc3339(now)})
                    }
                    "agent" | "skipped" => json!({"kind": kind, "at": rfc3339(now)}),
                    "owner" => {
                        if q.body["owner"].is_null() {
                            return Err(bad(format!("{qid} names no owner")));
                        }
                        json!({"kind": "owner", "at": rfc3339(now)})
                    }
                    _ => return Err(bad("answer kind must be choice, own, agent, skipped or owner")),
                };
                c.execute(
                    "UPDATE questions SET answer=?3 WHERE set_id=?1 AND id=?2",
                    params![set_id, qid, stored.to_string()],
                )?;
            }
            for q in &current {
                c.execute(
                    "UPDATE questions SET answer=?3 WHERE set_id=?1 AND id=?2 AND answer IS NULL",
                    params![set_id, q.id, json!({"kind": "skipped", "at": rfc3339(now)}).to_string()],
                )?;
            }
            c.execute(
                "UPDATE question_sets SET state='answered', updated_at=?2 WHERE id=?1",
                params![set_id, now],
            )?;
            Self::audit_in(c, "operator", "questions.answer", set_id, &format!("round {}", set.round))?;
            Self::load_set(c, set_id)
        }
    }

    pub fn settle_questions(&self, session: &str, set_id: &str, summary: &str, brief: &str) -> Result<String> {
        if summary.trim().is_empty() || brief.trim().is_empty() {
            return Err(bad("summary and brief are required"));
        }
        let round = self.tx(|c| {
            let set = Self::own_set(c, set_id, session)?;
            if !matches!(set.state.as_str(), "answered" | "open") {
                return Err(conflict("QUESTION_SET_CLOSED", format!("Question set {set_id} is {}", set.state)));
            }
            c.execute(
                "UPDATE question_sets SET state='settled', summary=?2, brief=?3, updated_at=?4 WHERE id=?1",
                params![set_id, clip(summary, 8000), clip(brief, 20_000), now_ms()],
            )?;
            c.execute(
                "UPDATE sessions SET state='needs_you',waiting='settled' WHERE id=?1 AND state='idle'",
                [session],
            )?;
            Self::advance_hold_generation_in(c, set_id, "question")?;
            Self::audit_in(c, session, "questions.settle", set_id, summary)?;
            Ok(set.round)
        })?;
        self.notify();
        Ok(format!(
            "Settled question set {set_id} after round {round}.\nThe operator now sees your summary and brief with Start implementation; when they start it, Krino sends you the brief.\nStop now: do not implement until then; end your turn with a short summary."
        ))
    }

    /// Operator starts a settled implementation and its brief is queued for the agent in the same
    /// transaction, so a crash can't strand the work. `running`: deliver with its next Krino call.
    pub fn start_implementation(
        &self,
        set_id: &str,
        running: bool,
        publish: bool,
        prompt: impl FnOnce(&QuestionSet) -> String,
    ) -> Result<QuestionSet> {
        let set = self.tx(|c| {
            let set = Self::load_set(c, set_id)?;
            if set.state != "settled" {
                return Err(conflict("QUESTION_SET_NOT_SETTLED", format!("Question set {set_id} is {}", set.state)));
            }
            c.execute(
                "UPDATE question_sets SET state='implementing', updated_at=?2 WHERE id=?1",
                params![set_id, now_ms()],
            )?;
            let s = Self::session_in(c, &set.session_id)?;
            if s.origin == "launched" {
                if running && !publish {
                    Self::insert_operator_input_in(c, &s.id, &prompt(&set), None)?;
                } else {
                    Self::set_pending_in(c, &s.id, "implementation", &prompt(&set), publish)?;
                    Self::prioritize_operator_pending_in(c, &s.id)?;
                }
            }
            Self::reconcile_holds_in(c, &s.id)?;
            Self::audit_in(c, "operator", "questions.start", set_id, "")?;
            Self::load_set(c, set_id)
        })?;
        self.notify();
        Ok(set)
    }

    pub fn withdraw_question(&self, session: &str, set_id: &str, question: Option<&str>, reason: &str) -> Result<String> {
        if reason.trim().is_empty() {
            return Err(bad("reason is required"));
        }
        let text = self.tx(|c| {
            let set = Self::own_set(c, set_id, session)?;
            let now = now_ms();
            let text = match question {
                Some(q) => {
                    let n = c.execute(
                        "UPDATE questions SET withdrawn=?3 WHERE set_id=?1 AND id=?2",
                        params![set_id, q, clip(reason, 1000)],
                    )?;
                    if n == 0 {
                        return Err(bad(format!("{q} is not a question of {set_id}")));
                    }
                    // A round with nothing left open counts as answered.
                    let open: i64 = c.query_row(
                        "SELECT COUNT(*) FROM questions WHERE set_id=?1 AND round=?2 AND withdrawn IS NULL AND answer IS NULL",
                        params![set_id, set.round],
                        |r| r.get(0),
                    )?;
                    if open == 0 && set.state == "open" {
                        c.execute("UPDATE question_sets SET state='answered' WHERE id=?1", [set_id])?;
                    }
                    format!("Withdrew {q} from question set {set_id}: the operator sees why.")
                }
                None => {
                    c.execute(
                        "UPDATE question_sets SET state='closed', updated_at=?2 WHERE id=?1",
                        params![set_id, now],
                    )?;
                    format!("Withdrew question set {set_id}: the operator no longer sees it.")
                }
            };
            Self::reconcile_holds_in(c, session)?;
            Self::audit_in(c, session, "questions.withdraw", set_id, reason)?;
            Ok(text)
        })?;
        self.notify();
        Ok(text)
    }

    /// Sets of a session, newest first.
    pub fn session_question_sets(&self, session: &str) -> Result<Vec<QuestionSet>> {
        let ids: Vec<String> = {
            let db = self.db();
            let mut st = db.prepare("SELECT id FROM question_sets WHERE session_id=?1 ORDER BY created_at DESC")?;
            let rows = st
                .query_map([session], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        ids.iter().map(|id| self.question_set(id)).collect()
    }

    /// Sets waiting for the operator (open or settled).
    pub fn waiting_question_sets(&self) -> Result<Vec<QuestionSet>> {
        let ids: Vec<String> = {
            let db = self.db();
            let mut st = db.prepare(
                "SELECT id FROM question_sets WHERE state IN ('open','settled') ORDER BY created_at",
            )?;
            let rows = st
                .query_map([], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            rows
        };
        ids.iter().map(|id| self.question_set(id)).collect()
    }

    /// The session's open (unanswered) or settled set, if any.
    pub fn session_waiting_set(&self, session: &str) -> Result<Option<QuestionSet>> {
        let id: Option<String> = self
            .db()
            .query_row(
                "SELECT id FROM question_sets WHERE session_id=?1 AND state IN ('open','settled') ORDER BY created_at DESC LIMIT 1",
                [session],
                |r| r.get(0),
            )
            .optional()?;
        id.map(|i| self.question_set(&i)).transpose()
    }

    /// The session finished its work: questions it left open or settled no longer wait on the operator.
    pub(crate) fn close_session_sets_in(c: &Connection, session: &str) -> Result<usize> {
        let n = c.execute(
            "UPDATE question_sets SET state=CASE state WHEN 'settled' THEN 'implementing' ELSE 'closed' END, updated_at=?2
             WHERE session_id=?1 AND state IN ('open','settled')",
            params![session, now_ms()],
        )?;
        if n > 0 {
            Self::reconcile_holds_in(c, session)?;
            Self::audit_in(c, "krino", "questions.close", session, "work completed")?;
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    fn publish(s: &Store, session: &str, set: Option<&str>) -> String {
        let mut input = json!({"title": "Scope", "questions": [
            {"id": "q1", "headline": "Which format?", "choices": [{"id": "a", "label": "JSON", "recommended": true}, {"id": "b", "label": "CSV"}]},
            {"id": "q2", "headline": "Who owns rollout?", "owner": "Platform team", "assumption": "we do"}
        ]});
        if let Some(set) = set {
            input["setId"] = json!(set);
            input["questions"] = json!([{"id": "q3", "headline": "Anything else?"}]);
        }
        s.publish_questions(session, &input).unwrap()
    }

    #[test]
    fn round_trip() {
        let (s, d) = test_store();
        let lead = s
            .create_session(NewSession {
                id: Some("S1".into()),
                name: "lead".into(),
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
        let text = publish(&s, "S1", None);
        let id = text.split_whitespace().find(|w| w.starts_with("qs_")).unwrap().trim_end_matches(',').to_owned();
        assert!(text.contains("Stop now"));
        // No agent on the session: the grouped-answer follow-up stays on.
        assert!(s.session_follow_up_on_unclear_answers("S1").unwrap());
        assert!(s.read_answers("S2", &id, None).is_err());
        let set = s
            .answer_round(&id, &[json!({"question_id": "q1", "kind": "choice", "choice_id": "a"})])
            .unwrap();
        assert_eq!(set.state, "answered");
        let answers = s.read_answers("S1", &id, None).unwrap();
        assert!(answers.contains("chose (a) JSON"));
        assert!(answers.contains("q2. Who owns rollout?: skipped, NOT decided: keep working on the assumption we do for now; it is asked again when you publish the next round"));
        assert!(answers.contains("1 of 2 decided"));
        // Next round carries the skipped question.
        let t2 = publish(&s, "S1", Some(&id));
        assert!(t2.contains("round 2") && t2.contains("q2"));
        let set = s.question_set(&id).unwrap();
        assert_eq!(set.round_questions(2).len(), 2);
        assert!(s.answer_round(&id, &[json!({"question_id": "q1", "kind": "choice", "choice_id": "a"})]).is_err());
        s.answer_round(&id, &[json!({"question_id": "q3", "kind": "own", "words": "ship it"})]).unwrap();
        let settled = s.settle_questions("S1", &id, "decided", "build it").unwrap();
        assert!(settled.contains("Settled"));
        let brief = |set: &QuestionSet| format!("go: {}", set.brief.as_deref().unwrap_or(""));
        assert_eq!(s.start_implementation(&id, false, false, brief).unwrap().brief.as_deref(), Some("build it"));
        // The brief is queued in the same step, and a second start can't queue it twice.
        let (kind, prompt, _) = s.take_pending(&lead.id).unwrap().unwrap();
        assert_eq!(kind, "implementation");
        assert!(prompt.contains("go: build it"));
        assert!(s.start_implementation(&id, false, false, brief).is_err());
        assert!(s.take_pending(&lead.id).unwrap().is_none());
    }

    #[test]
    fn validation_and_idempotency() {
        let (s, _d) = test_store();
        assert!(s.publish_questions("S1", &json!({"title": "x", "questions": []})).is_err());
        assert!(s
            .publish_questions("S1", &json!({"title": "x", "questions": [{"id": "bad id", "headline": "h"}]}))
            .is_err());
        let text = publish(&s, "S1", None);
        let id = text.split_whitespace().find(|w| w.starts_with("qs_")).unwrap().trim_end_matches(',').to_owned();
        let input = json!({"title": "t", "setId": id, "mutationId": "m1", "questions": [{"id": "q9", "headline": "h"}]});
        let a = s.publish_questions("S1", &input).unwrap();
        let b = s.publish_questions("S1", &input).unwrap();
        assert_eq!(a, b);
        assert!(s
            .answer_round(&id, &[json!({"question_id": "q1", "kind": "owner"})])
            .is_err());
    }
}
