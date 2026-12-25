//! Tool definitions the agent sees (`tools/list`).
use serde_json::{json, Value};
use crate::store::{Names, HOST_TOOLS};

fn obj(required: &[&str], props: Value) -> Value {
    let mut p = props;
    p["session"] = json!({"type": "string", "description": "Your conversation id. Only needed if the command center did not start you (see start_session)."});
    json!({"type": "object", "properties": p, "required": required})
}

fn s(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}

fn tool(name: &str, description: &str, schema: Value) -> Value {
    json!({"name": name, "description": description, "inputSchema": schema})
}

pub fn definitions(names: &Names, assistant: bool, host_tools: &[String]) -> Value {
    let product = names.quoted_product();
    let start_session = format!(
        "Only if {product} did not start you: register this conversation with {product} for a project folder. Returns a \"session\" value to pass on every later {product} call."
    );
    let delegate = format!(
        "Give parts of the work to agents as missions: a title, a brief, what done looks like and, optionally, which agent (default: you, in a fresh conversation). Missions start when the missions they depend on are done; depends_on takes mission ids, codes like T-3, or \"#n\" for the n-th mission in this call. Then end your turn: {product} resumes you with their results."
    );
    let publish_questions = format!(
        "Publish questions for the operator: a new set, or with setId the next round once a round is answered. Each: a unique id, the headline, why, choices with one recommended (your assumption), owner when another team must answer. Then stop and end your turn; {product} resumes you with the answers."
    );
    let settle_questions = format!(
        "Nothing is left to ask: settle the set with a summary of what the answers decided and an implementation brief, which {product} sends you when the operator starts the implementation."
    );
    let operator_api = format!(
        "Run {product} for the operator: call the {product} operator API (the same one the desk uses) with the operator's authority. Read the krino-operator skill for the paths. Confirm consequential changes with the operator first. Returns {{status, body}}."
    );
    let task_ref = json!({"description": "Mission id (number) or code like T-12. Defaults to your current mission.", "type": ["integer", "string"]});
    let question = json!({
        "type": "object", "required": ["id", "headline"],
        "properties": {
            "id": s("Unique id within the set, letters/digits/_/./-"),
            "group": s("Optional group heading"),
            "headline": s("The question, one line"),
            "why": s("Why it matters"),
            "assumption": s("What you will assume if it is skipped"),
            "blocks": s("What it blocks"),
            "owner": s("Who must answer when it is not the operator (another team or person)"),
            "choices": {"type": "array", "maxItems": 8, "items": {"type": "object", "required": ["id", "label"], "properties": {
                "id": s("Choice id"), "label": s("Choice label"), "detail": s("Consequences"), "recommended": {"type": "boolean"}
            }}}
        }
    });
    let schedule = json!({"type": "object", "description": "Recurring routine: {kind:'interval', every:'15m'|'2h', fresh_conversation?, max_minutes?, pause_after_failures?, env?, prompt?, enabled?}",
        "properties": {"kind": {"type": "string", "enum": ["interval", "daily"]}, "every": {"type": ["string", "integer"]},
            "fresh_conversation": {"type": "boolean"}, "restart_before_run": {"type": "boolean"}, "max_minutes": {"type": "integer"},
            "pause_after_failures": {"type": "integer"}, "sync_before_run": {"type": "boolean"}, "env": {"type": "object"},
            "prompt": {"type": "string"}, "enabled": {"type": "boolean"}, "time_of_day": {"type": "string"}, "timezone": {"type": "string"}}});
    let link = json!({"type": "object", "required": ["label", "url"], "properties": {"label": {"type": "string"}, "url": {"type": "string"}, "state": {"type": "string"}}});
    let workflow = json!({
        "type": "object", "required": ["workflowId", "title", "sourceSkill", "state", "phases", "steps", "skillsUsed"],
        "properties": {
            "workflowId": s("Stable id for this piece of work"), "title": s("Title"), "sourceSkill": s("Skill or workflow name"),
            "state": {"type": "string", "enum": ["active", "blocked", "complete", "failed", "cancelled"]},
            "phases": {"type": "array", "items": {"type": "object", "required": ["id", "title"], "properties": {"id": {"type": "string"}, "title": {"type": "string"}}}},
            "steps": {"type": "array", "items": {"type": "object", "required": ["id", "phaseId", "title", "state"], "properties": {
                "id": {"type": "string"}, "phaseId": {"type": "string"}, "title": {"type": "string"},
                "state": {"type": "string", "enum": ["planned", "working", "blocked", "done", "skipped"]},
                "skill": {"type": "string"}, "detail": {"type": "string"},
                "reviewers": {"type": "array", "items": {"type": "object", "required": ["id", "name", "state"], "properties": {
                    "id": {"type": "string"}, "name": {"type": "string"}, "agentId": {"type": "string"},
                    "state": {"type": "string", "enum": ["planned", "working", "done", "failed", "skipped", "waiting"]}, "result": {"type": "string"}}}}}}},
            "currentStepId": {"type": "string"}, "ticket": link.clone(), "pullRequest": link,
            "checks": {"type": "object", "properties": {"completed": {"type": "integer"}, "total": {"type": "integer"}, "running": {"type": "integer"}, "failed": {"type": "integer"}, "url": {"type": "string"}}},
            "branch": {"type": "string"}, "skillsUsed": {"type": "array", "items": {"type": "string"}},
            "items": {"type": "array", "items": {"type": "object", "required": ["id", "title", "state"], "properties": {
                "id": {"type": "string"}, "title": {"type": "string"}, "kind": {"type": "string"}, "phaseId": {"type": "string"},
                "state": {"type": "string", "enum": ["planned", "working", "waiting", "done", "failed", "dropped"]},
                "dependsOn": {"type": "array", "items": {"type": "string"}}, "pullRequest": {"type": "object"}, "checks": {"type": "object"},
                "detail": {"type": "string"}, "sessionId": {"type": "string"}}}},
            "reason": {"type": "string"}, "outcome": {"type": "string"}
        }
    });
    let mut tools = vec![
        // ---- Krino coordination ----
        tool("state", "Call first. Your mission, dependencies and full child results, decisions, team, project, claims and messages. Give mission to read another mission you own without switching your current work.", obj(&[], json!({"mission":{"type":["integer","string"],"description":"Optional owned mission id or T-n; omitted means current mission"}}))),
        tool("start_session", &start_session,
            obj(&["workspace"], json!({"workspace": s("Absolute folder you work in"), "name": s("Short name for this conversation"), "tool": s("Runtime id, such as copilot, agency, or one listed in Settings → Runtimes")}))),
        tool("delegate", &delegate,
            obj(&["missions"], json!({"missions": {"type": "array", "items": {"type": "object", "required": ["title"], "properties": {
                "title": s("Short title"), "brief": s("Everything the agent needs: goal, context, constraints"),
                "done_when": s("How to tell the mission is done"), "agent": s("Agent name or id (see your team in krino-state); default you"),
                "depends_on": {"type": "array", "items": {"type": ["integer", "string"]}}, "priority": {"type": "string", "enum": ["p0", "p1", "p2", "p3"]},
                "auto": {"type": "boolean", "description": "Start it automatically when ready (default true)"}, "workspace": s("This project folder, default yours"),
                "requires_worker_tools": {"type":"boolean", "description":"Require a worker that can use Krino tools during the turn"},
                "isolation": {"type": "string", "enum": ["worktree"], "description": "Code work: run it in its own git worktree and branch, so parallel agents don't share a checkout"},
                "stance": s("Additional role instructions for this mission only; grants no capabilities"),
                "permissions": {"type": "string", "enum": ["guarded", "autopilot", "read-only"], "description": "Never wider than your own or the selected agent's"}, "model": s("Literal model or tier:fast, tier:workhorse, tier:frontier; defaults to the agent's")}}},
                "parent": {"type": ["integer", "string"], "description": "Parent mission, default your current mission"}}))),
        tool("take_mission", "Take an open mission as yours. A mission another conversation owns is refused, with its holder. An automatic standing conversation cannot take another queued mission outside its lane assignment.", obj(&["mission"], json!({"mission": task_ref.clone()}))),
        tool("update", "Post a short progress note on your mission, or mark it blocked with the reason.", obj(&["note"], json!({"mission": task_ref.clone(), "note": s("What happened / what is next"), "status": {"type": "string", "enum": ["active", "blocked"]}}))),
        tool("report", "Report your mission with evidence and outcome: completed ONLY when done_when is satisfied, blocked for missing access, decisions or dependencies, partial for unfinished work ready for review. A blocked mission stays blocked unless explicitly completed with nonempty evidence. You can also use krino-update with status: \"blocked\", then krino-publish_questions or krino-set_attention. Then end your turn.",
            obj(&["result"], json!({"mission": task_ref.clone(), "result": s("The result"),
                "outcome": {"type":"string", "enum":["completed","blocked","partial"],
                    "description":"Defaults to completed unless the mission is blocked; only explicit completed with nonempty evidence clears a blocker."},
                "refs": {"type":"array","maxItems":50,"description":"Optional typed references to what you produced; shown as untrusted data, never fetched or followed",
                    "items":{"type":"object","required":["kind","label","value"],"additionalProperties":false,"properties":{
                        "kind":{"type":"string","enum":["pr","branch","commit","file","url","thread"]},
                        "label":s("Short label, at most 256 bytes (UTF-8)"),"value":s("The reference, at most 4096 bytes (UTF-8)")}}},
                "ref_proof": {"type":"object","required":["ref_index","sha256","size_bytes"],"additionalProperties":false,"description":"Optional integrity metadata for one of your `file` refs, so the operator can preview a matching local copy on their own machine. Give only the lowercase SHA-256 and byte length of a small (at most 64 KiB) text file; never file content. Nothing is read from the path.",
                    "properties":{"ref_index":{"type":"integer","minimum":0,"description":"Zero-based index of a relative file ref (leaf name required; no leading slash, backslash or colon)"},
                        "sha256":{"type":"string","pattern":"^[0-9a-f]{64}$","description":"Lowercase hex SHA-256 of the file's bytes"},
                        "size_bytes":{"type":"integer","minimum":1,"maximum":65536,"description":"The file's length in bytes"}}},
                "route": s("Optional workflow route label (at most 128 bytes, UTF-8) when your workflow step declares routes")}))),
        tool("handoff", "Give your mission back with a handoff for whoever continues it.", obj(&["summary", "next_action"], json!({"mission": task_ref, "summary": s("State of the work"), "next_action": s("The next step")}))),
        tool("claim", "Claim exclusive use of something shared in the project (a path such as src/store or a document) before changing what other agents may change. Refused with the holder if another conversation holds an overlapping claim.",
            obj(&["scope"], json!({"scope": s("Path, glob or name"), "minutes": {"type": "integer", "description": "Default 60"}}))),
        tool("release", "Release one claim (scope) or all your claims.", obj(&[], json!({"scope": s("Scope to release; omit for all")}))),
        tool("message", "Send durable mail to a conversation, agent id/name, mission code (T-12), or this project's channel (all, the default). Agent names must resolve unambiguously within your project. Direct mail can resume the recipient; channel posts never wake anyone. The assistant cannot receive agent mail.",
            obj(&["subject", "body"], json!({"to": s("Conversation id, agent id/name, T-12, or 'all' (default, project channel). Use an explicit conversation or mission if a name is ambiguous."),
                "subject": s("Subject"), "body": s("Body"),
                "recipient_type": {"type":"string","enum":["assistant"],"description":"Explicit assistant address when its name overlaps all, a mission code or a conversation ID. Only the operator can message the assistant."},
                "wait_for_reply": {"type":"boolean","default":false,"description":"Direct mail only: mark yourself waiting and end your turn. A direct reply resumes this same conversation. Channel posts cannot wait for a reply."}}))),
        tool("messages", "Read your unread messages (marks them read).", obj(&[], json!({}))),
        tool("remember", "Save a finding others will need, so nobody has to work it out again.", obj(&["title", "body"], json!({"title": s("Title"), "body": s("Finding with evidence"), "kind": s("finding, decision, howto or gotcha"), "tags": s("Comma-separated tags")}))),
        tool("recall", "Search saved findings before working something out again.", obj(&["query"], json!({"query": s("Words to search"), "limit": {"type": "integer"}}))),
        // ---- Host tools ----
        tool("create_session", "Starts a conversation for the operator, nested under this one, with your CLI (or `tool`, when you name a runtime the desk knows), model and permissions, and sends it `prompt`. With `schedule`, makes a recurring routine instead and answers its id.",
            obj(&["name", "prompt"], json!({"name": s("Conversation name"), "prompt": s("First prompt"),
                "tool": s("Runtime id for the new conversation, such as copilot; defaults to your CLI"),
                "worktree_mode": s("\"current\" (default), \"new:<branch>\" (the conversation gets its own worktree) or \"existing:<path>\""),
                "repo": s("Project folder instead of yours"), "schedule": schedule.clone()}))),
        tool("list_sessions", "Conversations this conversation, or the one that started it, started, newest first, with their status.", obj(&[], json!({"name_prefix": s("Filter by name prefix")}))),
        tool("get_session", "One started conversation's status: \"active\" while it works, \"ready\" once its turn ended (waiting_reason \"needs-you\" when it needs the operator), \"stopped\" once archived or failed.", obj(&["id"], json!({"id": s("Conversation id")}))),
        tool("get_session_output", "A started conversation's latest turns, oldest first.", obj(&["id"], json!({"id": s("Conversation id"), "max_turns": {"type": "integer", "minimum": 1, "maximum": 50}}))),
        tool("delete_session", "Stops and archives a started conversation (a working one needs force:true). For a routine's id, removes the routine.", obj(&["id"], json!({"id": s("Conversation or routine id"), "force": {"type": "boolean"}}))),
        tool("set_attention", "Tells the operator what you need from them; replaces your earlier message.", obj(&["message"], json!({"message": s("What you need"), "url": s("An http(s) address to open, such as a pull request")}))),
        tool("clear_attention", "Clears your attention message once the operator is no longer needed.", obj(&[], json!({}))),
        tool("list_schedules", "List legacy schedules and when they next start or continue a conversation. Project routines create missions instead.", obj(&[], json!({"name_prefix": s("Filter by name prefix")}))),
        tool("set_schedule", "Replaces a routine's definition.", obj(&["id", "schedule"], json!({"id": s("Routine id"), "schedule": schedule}))),
        tool("remove_schedule", "Removes a routine.", obj(&["id"], json!({"id": s("Routine id")}))),
        tool("get_workflow", "Read this conversation's reported workflow progress and revision, or null. Pass workflowId to also read earlier progress under `earlier`.", obj(&[], json!({"workflowId": s("Earlier progress id")}))),
        tool("update_progress", "Whenever you follow a multi-step skill or workflow (including slash commands), report its actual phases and stable steps so the operator sees progress. Use expectedRevision (0 at first) and a unique mutationId; on conflict call get_workflow and reconcile. Never delete phase/step ids; mark obsolete steps skipped. Report real links and checks only.",
            obj(&["expectedRevision", "mutationId", "workflow"], json!({"expectedRevision": {"type": "integer", "minimum": 0}, "mutationId": s("Unique id per change"), "workflow": workflow}))),
        tool("publish_questions", &publish_questions,
            obj(&["title", "questions"], json!({"title": s("What the set is about"), "intro": s("Context"), "file": s("Related file"),
                "questions": {"type": "array", "minItems": 1, "maxItems": 20, "items": question}, "setId": s("Existing set id for the next round"), "mutationId": s("Idempotency key")}))),
        tool("read_answers", "Read the operator's answers to a round of your question set: the latest unless you name one.", obj(&["setId"], json!({"setId": s("Question set id"), "round": {"type": "integer", "minimum": 1}}))),
        tool("settle_questions", &settle_questions,
            obj(&["setId", "summary", "brief"], json!({"setId": s("Question set id"), "summary": s("What was decided"), "brief": s("Implementation brief"), "mutationId": s("Idempotency key")}))),
        tool("withdraw_question", "Withdraw a question a later answer made moot, saying why; without questionId, withdraw the whole set.", obj(&["setId", "reason"], json!({"setId": s("Question set id"), "questionId": s("Question id"), "reason": s("Why")}))),
        tool("request_approval", "Request exact directory, git push or external publication access from the operator. Parks this conversation and opens an Inbox card; end your turn.",
            obj(&["kind", "target", "reason"], json!({
                "kind":{"type":"string","enum":["dir_access","git_push","external_publish"]},
                "target":s("Exact directory or publishing target"), "reason":s("Why this mission needs access"),
                "minutes":{"type":"integer","minimum":15,"maximum":480}
            }))),
        tool("read_approval", "Read your own approval receipt, including the full operator denial note. Bound to this conversation and mission assignment; grants no operator API access.",
            obj(&["approval_id"],json!({"approval_id":s("Exact approval receipt id")}))),
    ];
    tools.retain(|t| {
        let name = t["name"].as_str().unwrap_or("");
        if assistant {
            ["state", "remember", "recall"].contains(&name)
        } else {
            !HOST_TOOLS.contains(&name) || host_tools.iter().any(|n| n == name)
        }
    });
    if assistant {
        tools.push(tool("api", &operator_api,
            obj(&["method", "path"], json!({"method": {"type": "string", "enum": ["GET", "POST", "DELETE"]}, "path": s("A path under /api/, such as /api/desk or /api/agents/coder"),
                "body": {"type": "object", "description": "JSON body for POST or DELETE (for example a routine's expected revision)"}}))));
    }
    json!({"tools": tools})
}

pub fn instructions(names: &Names) -> String {
    format!(
        "{} is the command center for a team of agents working for {}. Their assistant is called {}. Call krino-state first. Post progress with krino-update and finish a mission with krino-report; give parts of the work to agents with krino-delegate; claim shared things with krino-claim; ask {} with krino-publish_questions and end your turn; report multi-step progress with krino-update_progress.",
        names.quoted_product(),
        names.quoted_operator(),
        names.quoted_assistant(),
        names.quoted_operator(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_names() -> Names {
        Names { product:"Krino".into(), operator:"Operator".into(), assistant:"Assistant".into() }
    }

    #[test]
    fn m2_compatibility_tools_are_opt_in_and_never_granted_to_assistant() {
        let grants = ["create_session", "get_session", "api", "unknown"].map(str::to_owned);
        for assistant in [false, true] {
            let listed = definitions(&fixture_names(), assistant, &[]);
            let names: Vec<_> = listed["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
            assert!(!names.contains(&"create_session"), "ordinary agents and the assistant do not inherit compatibility tools");
            assert_eq!(names.contains(&"delegate") && names.contains(&"publish_questions") && names.contains(&"set_attention"), !assistant);
            assert_eq!(names.contains(&"api"), assistant);
            let listed = definitions(&fixture_names(), assistant, &grants);
            let names: Vec<_> = listed["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
            assert_eq!(names.contains(&"create_session"), !assistant);
            assert_eq!(names.contains(&"get_session"), !assistant);
            assert!(!names.contains(&"list_sessions") && !names.contains(&"delete_session"));
            assert!(!names.contains(&"unknown"));
            assert_eq!(names.contains(&"api"), assistant, "metadata can never grant api");
        }
    }

    #[test]
    fn hardening_mission_guidance_report_requires_completed_outcome() {
        let listed = definitions(&fixture_names(), false, &[]);
        let report = listed["tools"].as_array().unwrap().iter().find(|t| t["name"] == "report").unwrap();
        let guidance = report["description"].as_str().unwrap();
        assert!(guidance.contains("ONLY when") && guidance.contains("done_when"), "{guidance}");
        for action in ["krino-update", "blocked", "krino-publish_questions", "krino-set_attention", "end your turn"] {
            assert!(guidance.contains(action), "missing {action}: {guidance}");
        }
    }

    #[test]
    fn hardening_assistant_lists_only_operator_tools() {
        let grants = HOST_TOOLS.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        let listed = definitions(&fixture_names(), true, &grants);
        let mut names = listed["tools"].as_array().unwrap().iter()
            .map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>();
        names.sort_unstable();
        assert_eq!(names, ["api", "recall", "remember", "state"]);
        let listed = definitions(&fixture_names(), false, &[]);
        let names = listed["tools"].as_array().unwrap().iter()
            .map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>();
        assert_eq!(names, ["state", "start_session", "delegate", "take_mission", "update", "report",
            "handoff", "claim", "release", "message", "messages", "remember", "recall",
            "set_attention", "clear_attention", "get_workflow", "update_progress", "publish_questions",
            "read_answers", "settle_questions", "withdraw_question", "request_approval", "read_approval"]);
    }

    #[test]
    fn m2_message_schema_supports_an_optional_direct_reply_wait() {
        let listed = definitions(&fixture_names(), false, &[]);
        let message = listed["tools"].as_array().unwrap().iter().find(|t| t["name"] == "message").unwrap();
        assert_eq!(message["inputSchema"]["properties"]["wait_for_reply"]["type"], "boolean");
        assert_eq!(message["inputSchema"]["properties"]["wait_for_reply"]["default"], false);
        assert_eq!(message["inputSchema"]["required"], json!(["subject","body"]));
    }
}
