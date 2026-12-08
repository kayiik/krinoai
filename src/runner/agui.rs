//! Copilot CLI JSONL output to AG-UI events, plus a human activity line.
use crate::util::*;
use serde_json::{json, Value};

pub struct Normalizer {
    session: String,
    run: String,
    pub exit_code: Option<i64>,
    pub usage: Option<Value>,
    pub last_message: Option<String>,
}

fn path_of(args: &Value) -> Option<String> {
    for k in ["path", "file_path", "filePath", "file"] {
        if let Some(p) = args[k].as_str() {
            let name = p.rsplit(['\\', '/']).next().unwrap_or(p);
            return Some(name.to_owned());
        }
    }
    None
}

/// Human description of a tool call.
pub fn describe_tool(name: &str, title: Option<&str>, args: &Value) -> String {
    let bare = name.rsplit_once('-').map(|(_, b)| b).unwrap_or(name);
    if let Some(rest) = name.strip_prefix("krino-") {
        return format!("Krino: {}", rest.replace('_', " "));
    }
    match bare {
        "powershell" | "bash" | "shell" | "sh" => format!(
            "Running: {}",
            first_line(args["command"].as_str().unwrap_or(""), 120)
        ),
        "edit" | "create" | "write" | "str_replace" | "apply_patch" => {
            format!("Editing {}", path_of(args).unwrap_or_default())
        }
        "view" | "read" => format!("Reading {}", path_of(args).unwrap_or_default()),
        "grep" | "glob" | "search" => format!(
            "Searching {}",
            clip(args["pattern"].as_str().or(args["query"].as_str()).unwrap_or(""), 80)
        ),
        "task" => format!("Subagent: {}", clip(args["description"].as_str().unwrap_or(""), 80)),
        "skill" => format!("Skill: {}", args["skill"].as_str().unwrap_or("")),
        "web_fetch" => format!("Fetching {}", clip(args["url"].as_str().unwrap_or(""), 80)),
        _ => title.map(str::to_owned).unwrap_or_else(|| format!("Tool: {name}")),
    }
}

impl Normalizer {
    pub fn new(session: &str, run: i64) -> Self {
        Self {
            session: session.to_owned(),
            run: run.to_string(),
            exit_code: None,
            usage: None,
            last_message: None,
        }
    }

    /// AG-UI events and an optional activity line for one JSONL record.
    pub fn line(&mut self, v: &Value) -> (Vec<Value>, Option<String>) {
        let d = &v["data"];
        match v["type"].as_str().unwrap_or("") {
            t @ ("session.start" | "session.resume") => (
                vec![json!({"type": "RUN_STARTED", "threadId": self.session, "runId": self.run,
                    "resumed": t == "session.resume", "model": d["selectedModel"], "cwd": d["context"]["cwd"]})],
                Some(if t == "session.resume" { "Resumed".into() } else { "Started".into() }),
            ),
            "assistant.turn_start" => (
                vec![json!({"type": "STEP_STARTED", "stepName": format!("turn {}", d["turnId"].as_str().unwrap_or("?"))})],
                None,
            ),
            "assistant.turn_end" => (
                vec![json!({"type": "STEP_FINISHED", "stepName": format!("turn {}", d["turnId"].as_str().unwrap_or("?"))})],
                None,
            ),
            "assistant.message" => {
                let content = d["content"].as_str().unwrap_or("");
                if content.trim().is_empty() {
                    return (vec![], None);
                }
                let id = d["messageId"].as_str().map(str::to_owned).unwrap_or_else(new_uuid);
                self.last_message = Some(content.to_owned());
                (
                    vec![
                        json!({"type": "TEXT_MESSAGE_START", "messageId": id, "role": "assistant"}),
                        json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": id, "delta": clip(content, 20_000)}),
                        json!({"type": "TEXT_MESSAGE_END", "messageId": id}),
                    ],
                    Some(first_line(content, 200)),
                )
            }
            "tool.execution_start" => {
                let id = d["toolCallId"].as_str().unwrap_or("").to_owned();
                let name = d["toolName"].as_str().unwrap_or("tool");
                let title = d["toolTitle"].as_str();
                let activity = describe_tool(name, title, &d["arguments"]);
                (
                    vec![
                        json!({"type": "TOOL_CALL_START", "toolCallId": id, "toolCallName": name, "title": activity}),
                        json!({"type": "TOOL_CALL_ARGS", "toolCallId": id, "delta": clip(&d["arguments"].to_string(), 2000)}),
                    ],
                    Some(activity),
                )
            }
            "tool.execution_complete" => {
                let id = d["toolCallId"].as_str().unwrap_or("").to_owned();
                let content = d["result"]["content"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| d["error"].to_string());
                (
                    vec![
                        json!({"type": "TOOL_CALL_END", "toolCallId": id}),
                        json!({"type": "TOOL_CALL_RESULT", "toolCallId": id, "messageId": id,
                            "content": clip(&content, 2000), "success": d["success"].as_bool().unwrap_or(false)}),
                    ],
                    None,
                )
            }
            "result" => {
                self.exit_code = v["exitCode"].as_i64();
                self.usage = v.get("usage").cloned();
                let ev = if self.exit_code.unwrap_or(0) == 0 {
                    json!({"type": "RUN_FINISHED", "threadId": self.session, "runId": self.run,
                        "result": {"exitCode": self.exit_code, "usage": self.usage}})
                } else {
                    json!({"type": "RUN_ERROR", "message": format!("exit code {}", self.exit_code.unwrap_or(-1)),
                        "code": self.exit_code})
                };
                (vec![ev], None)
            }
            t if t.contains("error") => (
                vec![json!({"type": "RAW", "source": "copilot", "event": v})],
                Some(format!("Error: {}", clip(&d["message"].as_str().map(str::to_owned).unwrap_or_else(|| d.to_string()), 160))),
            ),
            _ => (vec![], None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn maps_copilot_records() {
        let mut n = Normalizer::new("s1", 7);
        let (ev, act) = n.line(&json!({"type": "session.resume", "data": {"sessionId": "s1", "selectedModel": "m"}}));
        assert_eq!(ev[0]["type"], "RUN_STARTED");
        assert_eq!(ev[0]["resumed"], true);
        assert_eq!(act.as_deref(), Some("Resumed"));
        let (ev, act) = n.line(&json!({"type": "tool.execution_start", "data": {"toolCallId": "c1", "toolName": "powershell", "arguments": {"command": "cargo test\nmore"}}}));
        assert_eq!(ev[0]["toolCallName"], "powershell");
        assert_eq!(act.as_deref(), Some("Running: cargo test"));
        let (ev, _) = n.line(&json!({"type": "tool.execution_complete", "data": {"toolCallId": "c1", "success": true, "result": {"content": "ok"}}}));
        assert_eq!(ev[1]["type"], "TOOL_CALL_RESULT");
        let (ev, act) = n.line(&json!({"type": "assistant.message", "data": {"messageId": "m1", "content": "Done.\nDetails"}}));
        assert_eq!(ev.len(), 3);
        assert_eq!(act.as_deref(), Some("Done."));
        let (ev, _) = n.line(&json!({"type": "result", "sessionId": "s1", "exitCode": 0, "usage": {"premiumRequests": 1}}));
        assert_eq!(ev[0]["type"], "RUN_FINISHED");
        assert_eq!(n.exit_code, Some(0));
        assert_eq!(describe_tool("krino-publish_questions", None, &json!({})), "Krino: publish questions");
    }
}
