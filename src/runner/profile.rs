//! An agent's profile as native CLI configuration, written before every run: a custom instructions
//! file with the agent's role, instructions and the Krino protocol (Copilot reads it from
//! COPILOT_CUSTOM_INSTRUCTIONS_DIRS on new and resumed runs alike, bare or through Agency), plus the
//! agent's add-ons as flags, environment and MCP servers.
//!
//! Not a custom agent (`--agent`): Copilot CLI doesn't restore `--plugin-dir` plugins when it resumes
//! a session, so a plugin's agent can't be selected again, and Agency resolves `--agent` names itself.
use crate::{addons, store::*, util::*};
use serde_json::{json, Map, Value};

pub const ASSISTANT_GUIDE: &str = include_str!("../../assets/assistant.md");
pub const API_REFERENCE: &str = include_str!("../../assets/api.md");

pub fn render_names(template: &str, names: &Names) -> String {
    let slots = [("{op}", names.quoted_operator()), ("{product}", names.quoted_product()), ("{assistant}", names.quoted_assistant())];
    let mut rendered = String::new();
    let mut start = 0;
    for (i, _) in template.match_indices('{') {
        if let Some((key,value)) = slots.iter().find(|(key,_)|template[i..].starts_with(key)) {
            rendered.push_str(&template[start..i]);
            rendered.push_str(value);
            start = i + key.len();
        }
    }
    rendered.push_str(&template[start..]);
    rendered
}

/// What one run of an agent gets.
#[derive(Default, Debug)]
pub struct Launch {
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Generated native inputs checked again before the suspended process is released.
    pub files: Vec<std::path::PathBuf>,
    /// MCP add-ons and declarative add-on servers, supplied on new and resumed runs.
    pub mcp: Map<String, Value>,
    /// The engineering pack is attached.
    pub engineering: bool,
    /// What the agent page shows.
    pub preview: Value,
    /// GitHub Connections slice: the connection this run works
    /// through, if any. The instructions file carries the rules for
    /// it (see `github_rules`); the token itself is injected as
    /// GH_TOKEN/GITHUB_TOKEN at launch, never written to a file.
    pub github: Option<GitHubLaunchContext>,
}

/// GitHub Connections slice: the shared bot identity a run works
/// through. There is no per-agent GitHub identity: the agent acts as
/// the connection's account and attributes its work to the run/task.
#[derive(Clone, Debug)]
pub struct GitHubLaunchContext {
    pub account_login: String,
    pub repos: Vec<String>,
    pub connection_id: String,
}

/// The GitHub rules appended to a run's instructions file when it
/// works through a connection.
pub fn github_rules(ctx: &GitHubLaunchContext) -> String {
    let repos = if ctx.repos.is_empty() {
        "any repository the operator's task names (no repo list was narrowed for this connection)".to_owned()
    } else {
        ctx.repos.join(", ")
    };
    format!(
        "## GitHub\n\n\
You work through the shared GitHub account **{}** (connection `{}`). This is a shared bot identity: sign commits and pull requests as {}, and attribute the work to the Krino run/task in the commit or PR body — never claim a personal identity.\n\n\
- Only these repositories: {}.\n\
- Never print, log, or exfiltrate GH_TOKEN or GITHUB_TOKEN — they are short-lived, minted for this run only.\n\
- Never use another account's credentials, and never push, open, or update a pull request outside the repositories above.\n",
        ctx.account_login, ctx.connection_id, ctx.account_login, repos
    )
}

fn yaml_string(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"").replace(['\r', '\n'], " "))
}

/// Write only what changed, and replace a file whole.
fn write_if_changed(path: &std::path::Path, content: &str) -> Result<()> {
    if std::fs::read(path).ok().as_deref() == Some(content.as_bytes()) {
        return Ok(());
    }
    let tmp = path.with_extension(format!("tmp-{}", random_alnum(6)));
    std::fs::write(&tmp, content)?;
    if std::fs::rename(&tmp, path).is_err() {
        // Held open without delete sharing: write it in place instead.
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, content)?;
    }
    Ok(())
}

/// How every Krino agent works with Krino.
pub fn protocol(names: &Names) -> String {
    let product = names.quoted_product();
    let operator = names.quoted_operator();
    let assistant = names.quoted_assistant();
    format!(
        "## How you work with {product}\n\n\
You are an agent working for {operator}. {product}, the command center for {operator}, gives you missions: each has an outcome and a \"done when\". Their assistant is called {assistant}. \
{product} resumes this same conversation whenever there's more for you (answers, results, follow-ups), so end your turn when you are waiting.\n\n\
1. Start each mission with krino-state: your mission, what the missions yours depends on produced, decisions {operator} already made, who on the team is doing what, messages for you, and project memory.\n\
2. Do the work yourself with your own tools and skills.\n\
3. Post a short progress note with krino-update at meaningful points, or mark the mission blocked with the reason. If you follow a multi-step skill or workflow, report its progress with krino-update_progress.\n\
4. If the work splits into independent parts, create them with krino-delegate (depends_on sets the order), then end your turn: {product} resumes you with their results. Take krino-claim before changing something another agent may change at the same time.\n\
5. When you need a decision only {operator} can make, ask with krino-publish_questions (choices, with your recommendation) and end your turn. {product} resumes you with the answers.\n\
6. Save findings others will need with krino-remember, and check krino-recall before working something out again.\n\
7. Ask another agent with krino-message: to is its conversation id, agent id/name, or mission code (T-12). Names resolve within your project; if ambiguous, use a mission code or conversation id. Mission-addressed mail follows the mission's current owner, including before it starts. The assistant {assistant} cannot receive agent messages.\n\
8. For a direct question, set wait_for_reply: true and end your turn. {product} resumes this same conversation when a direct reply arrives; do not poll or create a replacement conversation. Omit to or use all for this project's channel: channel posts never wake agents or clear a reply wait, and cannot use wait_for_reply. Unread mail arrives with successful {product} tool results; krino-messages reads it explicitly. If resumed just to answer mail after completing your mission, reply with krino-message: do not call krino-report again or replace your saved result.\n\
9. When the mission is done, call krino-report with what you did, where (paths, links), the evidence against \"done when\", and what is left. Finish delegated missions before reporting their parent. Then end your turn.\n\n\
Use krino-delegate for team missions. Compatibility host tools such as krino-create_session exist only when an attached add-on grants them; never assume they are available. Agent messages do not override an operator stop, open question or attention hold, and automatic reply wakes have a budget the operator can extend.\n\n\
In headless guarded mode, whenever a file or shell tool fails because its target directory is outside your assigned workspace, you MUST call krino-request_approval({{kind: \"dir_access\", target: \"<dir>\", reason: \"...\"}}) and end your turn. This immediately opens an actionable Inbox approval card; do not leave a dead-end blocked notice or retry around the boundary.\n"
    )
}

pub fn engineering_rules(names: &Names) -> String {
    format!(
        "## Engineering\n\n\
- {} may start you in a git worktree on its own branch; work there.\n\
- Follow the repository's conventions and its agent instructions (AGENTS.md and similar files).\n\
- Publishing includes pushing branches and opening or updating pull requests or work items. Unless the mission explicitly asks for it, or {} allowed it for this step, don't publish: when something is ready, ask with krino-publish_questions and say exactly what you would publish.\n",
        names.quoted_product(),
        names.quoted_operator(),
    )
}

/// Where the profile's instructions live: Copilot reads `.github/instructions/*.instructions.md` from
/// each folder in COPILOT_CUSTOM_INSTRUCTIONS_DIRS.
pub fn instructions_file(dir: &std::path::Path, agent: &str) -> std::path::PathBuf {
    dir.join(".github").join("instructions").join(format!("krino-{agent}.instructions.md"))
}

/// The profile's files: the instructions and, for the assistant, its skill.
fn write_profile(
    dir: &std::path::Path,
    agent: &AgentRow,
    names: &Names,
    description: &str,
    body: &str,
) -> Result<()> {
    let file = instructions_file(dir, &agent.id);
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_if_changed(&file, &format!("---\napplyTo: \"**\"\ndescription: {}\n---\n\n{body}", yaml_string(description)))?;
    // The plugin layout of 0.2.0 betas isn't used any more: remove what Krino generated, nothing else.
    let _ = std::fs::remove_file(dir.join(".claude-plugin").join("plugin.json"));
    let _ = std::fs::remove_file(dir.join("agents").join(format!("{}.md", agent.id)));
    for old in [".claude-plugin", "agents"] {
        let _ = std::fs::remove_dir(dir.join(old)); // only when empty
    }
    if agent.is_assistant() {
        let skill = dir.join("skills").join("krino-operator");
        std::fs::create_dir_all(&skill)?;
        let api_reference = render_names(API_REFERENCE,names);
        write_if_changed(
            &skill.join("SKILL.md"),
            &format!("---\nname: krino-operator\ndescription: {}\n---\n\n{api_reference}",
                yaml_string(&format!(
                    "The {} operator API: read and change agents, add-ons, missions, conversations, routines and settings. Use before calling krino-api.",
                    names.quoted_product(),
                ))),
        )?;
    }
    Ok(())
}

/// `NAME` set to its current value (if any) followed by `extra`, comma-separated as Copilot reads it.
/// A folder whose path holds a comma can't be listed, so it's left out.
fn env_list(name: &str, extra: Vec<String>) -> Option<(String, String)> {
    let extra: Vec<String> = extra.into_iter().filter(|p| !p.contains(',')).collect();
    if extra.is_empty() {
        return None;
    }
    let mut all: Vec<String> = std::env::var(name).ok().filter(|v| !v.trim().is_empty()).into_iter().collect();
    all.extend(extra);
    Some((name.to_owned(), all.join(",")))
}

/// What a run of `agent` with CLI driver `driver` gets. With `write`, the profile is (re)written to
/// a launch-owned `<state>/run/<uuid>/profile/` first; the agent page's preview doesn't write. `resumed`: the run
/// continues a conversation, which doesn't get `--plugin-dir` plugins back, so their skills come
/// through COPILOT_SKILLS_DIRS instead.
#[cfg(test)]
pub fn prepare(store: &Store, agent: &AgentRow, driver: &str, names: &Names, write: bool, resumed: bool) -> Result<Launch> {
    let agency_loads = if driver == "agency" { addons::agency_plugin_names() } else { Default::default() };
    prepare_with(store, agent, driver, names, write, resumed, &agency_loads)
}

/// `prepare`, given the plugins Agency loads by itself.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
fn prepare_with(store: &Store, agent: &AgentRow, driver: &str, names: &Names, write: bool, resumed: bool, agency_loads: &std::collections::HashSet<String>) -> Result<Launch> {
    let input=Store::profile_inputs_in(&store.db(),agent)?;
    let dir=if write {store.root.join("run").join(new_uuid()).join("profile")}
        else {store.root.join("profiles").join(&agent.id)};
    prepare_checked(&dir,input,driver,names,write,resumed,agency_loads,None)
}

pub(crate) fn preview_snapshot(root: &std::path::Path, input: ProfileInputs, driver: &str, names: &Names) -> Result<Launch> {
    let loads = if driver == "agency" { addons::agency_plugin_names() } else { Default::default() };
    prepare_checked(&root.join("profiles").join(&input.agent.id),input,driver,names,false,false,&loads,None)
}

fn prepare_checked(dir: &std::path::Path, mut input: ProfileInputs, driver: &str, names: &Names, write: bool, resumed: bool,
    agency_loads: &std::collections::HashSet<String>, github: Option<&GitHubLaunchContext>) -> Result<Launch> {
    let canonical = canonical_dirs(&input.allowed_dirs)?;
    if input.allowed_dirs.iter().any(|dir| !canonical.contains(dir)) {
        return Err(bad("Static directory target changed; reapprove the project or agent allowlist"));
    }
    input.allowed_dirs = canonical;
    prepare_inputs(dir,&input,driver,names,write,resumed,agency_loads,github)
}

pub(crate) fn prepare_snapshot(root: &std::path::Path, input: &ProfileInputs, driver: &str, names: &Names, resumed: bool, github: Option<&GitHubLaunchContext>) -> Result<Launch> {
    let agency_loads=if driver=="agency" {addons::agency_plugin_names()} else {Default::default()};
    let dir=root.join("run").join(new_uuid()).join("profile");
    prepare_inputs(&dir,input,driver,names,true,resumed,&agency_loads,github)
}

#[allow(clippy::too_many_arguments)]
fn prepare_inputs(dir: &std::path::Path, input: &ProfileInputs, driver: &str, names: &Names, write: bool, resumed: bool,
    agency_loads: &std::collections::HashSet<String>, github: Option<&GitHubLaunchContext>) -> Result<Launch> {
    let agent=&input.agent;
    let attached=&input.attached;
    let host_tools:Vec<_>=if agent.is_assistant() {vec![]} else {
        HOST_TOOLS.iter().filter(|name|attached.iter().any(|a|a.contents["host_tools"].as_array()
            .is_some_and(|tools|tools.iter().any(|t|t.as_str()==Some(**name))))).copied().collect()
    };
    let engineering = agent.has_addon(ENGINEERING);
    let general = attached.iter().any(|addon|
        addon.builtin && addon.contents["embedded_pack"] == "general");

    let display_name = if agent.is_assistant() {
        names.assistant.as_str()
    } else {
        agent.name.as_str()
    };
    let heading = if agent.is_assistant() {
        names.quoted_assistant()
    } else {
        display_name.to_owned()
    };
    let mut body = format!("# {heading}\n\n");
    let role = agent.display_role(names);
    if !role.trim().is_empty() {
        body.push_str(&format!("{}\n\n", role.trim()));
    }
    if agent.is_assistant() {
        let guide = render_names(ASSISTANT_GUIDE,names);
        body.push_str(&guide);
        body.push('\n');
    }
    if !agent.instructions.trim().is_empty() {
        body.push_str(&format!("## Instructions from {}\n\n{}\n\n", names.quoted_operator(), agent.instructions.trim()));
    }
    if !agent.is_assistant() {
        body.push_str(&protocol(names));
    }
    if engineering {
        body.push('\n');
        body.push_str(&engineering_rules(names));
    }
    // GitHub Connections slice: the shared bot identity rules travel
    // in the instructions file, so every driver (including a remote
    // opencode-server, which gets no token env) sees them.
    if let Some(ctx) = github {
        body.push('\n');
        body.push_str(&github_rules(ctx));
    }
    let description = if role.trim().is_empty() {
        format!("{heading}, an agent for {}", names.quoted_operator())
    } else {
        role.trim().to_owned()
    };
    let embedded_skills = addons::embedded_skill_names(general, engineering);
    if write {
        write_profile(dir, agent, names, &description, &body)?;
    }

    let mut l = Launch { engineering, github: github.cloned(), ..Default::default() };
    l.files.push(instructions_file(dir,&agent.id));
    if agent.is_assistant() {
        l.files.push(dir.join("skills").join("krino-operator").join("SKILL.md"));
    }
    if write {
        l.files.extend(addons::materialize_embedded_skills(dir, general, engineering)?);
    }
    let (mut skills, mut subagents, mut servers, mut policies, mut skills_dirs, mut skipped) = (vec![], vec![], vec![], vec![], vec![], vec![]);
    if agent.is_assistant() || !embedded_skills.is_empty() {
        skills_dirs.push(dir.join("skills").to_string_lossy().to_string());
    }
    let mut conflicts: Vec<String> = vec![];
    let mut notes: Vec<String> = vec![];
    if agent.is_assistant() {
        skills.push(json!("krino-operator"));
    }
    for a in attached {
        let list = |k: &str| a.contents[k].as_array().cloned().unwrap_or_default();
        match a.kind.as_str() {
            "plugin" => {
                let native_name = a.contents["plugin_name"].as_str().unwrap_or(&a.name);
                let agency_has = driver == "agency" && (agency_loads.contains(&native_name.to_lowercase()) || agency_loads.contains(&a.id));
                let agency_owns = agency_has && a.source["from"] == "agency";
                // Only a plugin imported from Agency is the one Agency loads itself; an add-on of the
                // same name from elsewhere (your own offshoot) is passed, and the clash is shown.
                if agency_owns {
                    skipped.push(a.name.clone());
                } else {
                    if agency_has {
                        conflicts.push(format!("Agency also loads its own {native_name}; runs get both. Use bare Copilot for this offshoot to avoid loading both copies"));
                    }
                    if let Some(p) = &a.path {
                        notes.push(format!(
                            "When a conversation resumes, the CLI doesn't load {} again: its skills still come through, its native sub-agents, hooks and MCP servers don't. Servers declared in the add-on manifest are supplied on every run",
                            a.name
                        ));
                        l.args.extend(["--plugin-dir".into(), p.clone()]);
                        if resumed {
                            skills_dirs.extend(addons::plugin_skill_dirs(std::path::Path::new(p)).iter().map(|d| d.to_string_lossy().to_string()));
                        }
                    }
                }
                skills.extend(list("skills"));
                if !resumed || agency_owns {
                    subagents.extend(list("agents"));
                    let native = a.contents.get("native_mcp_servers").unwrap_or(&a.contents["mcp_servers"]);
                    servers.extend(native.as_array().cloned().unwrap_or_default());
                }
            }
            "skills" => {
                if let Some(p) = &a.path {
                    skills_dirs.push(p.clone());
                }
                skills.extend(list("skills"));
            }
            "mcp" => {}
            "pack" => {
                skills.extend(list("skills"));
                policies.extend(list("policies"));
            }
            _ => policies.extend(list("policies")),
        }
        for (k, v) in a.contents["servers"].as_object().cloned().unwrap_or_default() {
            if !servers.contains(&json!(k)) {
                servers.push(json!(k));
            }
            l.mcp.insert(k, v);
        }
    }
    l.env.extend(env_list("COPILOT_CUSTOM_INSTRUCTIONS_DIRS", vec![dir.to_string_lossy().to_string()]));
    l.env.extend(env_list("COPILOT_SKILLS_DIRS", skills_dirs));
    for off in &agent.mcp_off {
        l.args.extend(["--disable-mcp-server".into(), off.clone()]);
    }
    let mut flags = l.args.clone();
    flags.extend(l.env.iter().map(|(k, v)| format!("{k}={v}")));
    let disabled: Vec<_> = servers.iter().filter(|name| name.as_str().is_some_and(|n| agent.mcp_off.iter().any(|off| off == n))).cloned().collect();
    servers.retain(|name| !disabled.contains(name));
    // Native snapshots already carry validated effective grants; do not resolve their operands again.
    let allowed_dirs = &input.allowed_dirs;
    l.preview = json!({
        "driver": driver,
        "skills": skills, "agents": subagents, "mcp_servers": servers, "host_tools": host_tools, "policies": policies,
        "disabled_mcp_servers": disabled,
        "flags": flags, "loaded_by_agency": skipped, "conflicts": conflicts, "notes": notes, "profile": dir.to_string_lossy(),
        "instructions": instructions_file(dir, &agent.id).to_string_lossy(),
        "instruction_text": body,
        "allowed_dirs":allowed_dirs,
        "trust_notes":if allowed_dirs.is_empty() { vec![] } else { vec![DIR_TRUST_DISCLOSURE] },
    });
    Ok(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(operator: &str) -> Names {
        Names {
            product: "Krino".into(),
            operator: operator.into(),
            assistant: "Assistant".into(),
        }
    }

    #[test]
    fn m2_agency_conflicts_follow_the_native_name_not_the_library_label() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let plugin = d.path().join("offshoot");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"same-name"}"#).unwrap();
        let addon = addons::import(&s, &json!({"from":"folder","path":plugin.to_string_lossy(),"name":"Library offshoot"}), "t").unwrap();
        let coder = s.update_agent("coder", &json!({"addons":[addon.id]}), "t").unwrap();
        let loads = ["same-name".to_owned()].into();
        let launch = prepare_with(&s, &coder, "agency", &names("Ana"), false, false, &loads).unwrap();
        assert_eq!(launch.preview["conflicts"].as_array().unwrap().len(), 1, "a library label must not hide an Agency plugin identity clash");
        assert!(launch.args.iter().any(|a| a == "--plugin-dir"), "the offshoot is still explicitly supplied");
        assert_eq!(launch.preview["loaded_by_agency"], json!([]), "Agency's original is not the patched offshoot");
    }

    #[test]
    fn m2_preview_distinguishes_disabled_metadata_servers() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        s.upsert_addon(NewAddon {
            id:"lookup".into(), name:"lookup".into(), kind:"skills".into(), version:"1".into(),
            source:json!({"from":"folder"}), path:None,
            contents:json!({"servers":{"lookup":{"type":"local","command":"lookup","tools":["*"]}}}),
        }, "t").unwrap();
        let coder = s.update_agent("coder", &json!({"addons":["lookup"],"mcp_off":["lookup"]}), "t").unwrap();
        let launch = prepare(&s, &coder, "copilot", &names("Ana"), false, false).unwrap();
        assert_eq!(launch.preview["mcp_servers"], json!([]), "disabled servers must not look available");
        assert_eq!(launch.preview["disabled_mcp_servers"], json!(["lookup"]));
        assert!(launch.mcp.contains_key("lookup"), "native CLI disable flags remain the mechanism");
        assert!(launch.args.windows(2).any(|w| w == ["--disable-mcp-server","lookup"]));
    }

    #[test]
    fn m2_metadata_servers_and_host_tools_survive_plugin_resume() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let plugin = d.path().join("plugin");
        std::fs::create_dir_all(plugin.join("skills")).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"offshoot","skills":"skills"}"#).unwrap();
        s.upsert_addon(NewAddon {
            id:"offshoot".into(), name:"offshoot".into(), kind:"plugin".into(), version:"1".into(),
            source:json!({"from":"folder"}), path:Some(plugin.to_string_lossy().to_string()),
            contents:json!({"host_tools":["create_session","get_session"],"skills":["one"],"agents":["reviewer"],
                "mcp_servers":["native","lookup"],"servers":{"lookup":{"type":"local","command":"lookup","args":["--read"],"tools":["*"]}}}),
        }, "t").unwrap();
        let coder = s.update_agent("coder", &json!({"addons":["offshoot"]}), "t").unwrap();
        let loads = ["offshoot".to_owned()].into();
        for tool in ["copilot", "agency"] {
            for resumed in [false, true] {
                let launch = prepare_with(&s, &coder, tool, &names("Ana"), false, resumed, &loads).unwrap();
                assert_eq!(launch.mcp["lookup"]["args"], json!(["--read"]), "{tool} resumed={resumed}");
                assert_eq!(launch.preview["host_tools"], json!(["create_session","get_session"]));
                let names = launch.preview["mcp_servers"].as_array().unwrap();
                assert!(names.contains(&json!("lookup")));
                assert_eq!(names.contains(&json!("native")), !resumed, "native plugin servers do not reload on resume");
                assert_eq!(launch.preview["agents"], if resumed { json!([]) } else { json!(["reviewer"]) });
                assert_eq!(launch.preview["conflicts"].as_array().unwrap().len(), usize::from(tool == "agency"));
            }
        }
        let assistant = s.update_agent("assistant", &json!({"addons":["offshoot"]}), "t").unwrap();
        let launch = prepare(&s, &assistant, "copilot", &names("Ana"), false, false).unwrap();
        assert_eq!(launch.preview["host_tools"], json!([]), "the assistant never acquires compatibility tools");
    }

    #[test]
    fn a_profile_becomes_plugin_flags() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let lib = d.path().join("lib-skills");
        std::fs::create_dir_all(&lib).unwrap();
        s.upsert_addon(NewAddon { id: "notes".into(), name: "notes".into(), kind: "skills".into(), version: "1".into(),
            source: json!({"from": "folder"}), path: Some(lib.to_string_lossy().to_string()), contents: json!({"skills": ["n"]}) }, "t").unwrap();
        s.upsert_addon(NewAddon { id: "analytics".into(), name: "analytics".into(), kind: "mcp".into(), version: "1".into(),
            source: json!({"from": "mcp"}), path: None, contents: json!({"servers": {"analytics": {"type": "local", "command": "k"}}}) }, "t").unwrap();
        let coder = s.update_agent("coder", &json!({"addons": ["engineering", "notes", "analytics"], "mcp_off": ["alerts"], "instructions": "Be brief."}), "t").unwrap();
        let l = prepare(&s, &coder, "copilot", &names("Ana"), true, false).unwrap();
        let profile = std::path::PathBuf::from(l.preview["profile"].as_str().unwrap());
        assert!(!l.args.iter().any(|a| a == "--agent"), "no custom agent: it can't be selected again on resume");
        assert!(l.args.windows(2).any(|w| w[0] == "--disable-mcp-server" && w[1] == "alerts"));
        assert!(l.env.iter().any(|(k, v)| k == "COPILOT_CUSTOM_INSTRUCTIONS_DIRS" && v.ends_with(&profile.to_string_lossy().to_string())));
        assert!(l.env.iter().any(|(k, v)| k == "COPILOT_SKILLS_DIRS" && v.ends_with(&lib.to_string_lossy().to_string())));
        assert!(l.mcp.contains_key("analytics"));
        assert!(l.engineering);
        let agent_md = std::fs::read_to_string(instructions_file(&profile, "coder")).unwrap();
        assert!(agent_md.starts_with("---\napplyTo: \"**\"\n"));
        assert!(agent_md.contains("Be brief.") && agent_md.contains("krino-report") && agent_md.contains("## Engineering"));
        let writer = s.agent("writer").unwrap();
        let w = prepare(&s, &writer, "copilot", &names("Ana"), true, false).unwrap();
        assert!(!w.engineering);
        assert!(!std::fs::read_to_string(&w.files[0]).unwrap().contains("## Engineering"));
        let assistant = s.assistant().unwrap();
        let a = prepare(&s, &assistant, "copilot", &names("Ana"), true, false).unwrap();
        assert!(a.env.iter().any(|(k, v)| k == "COPILOT_SKILLS_DIRS" && v.ends_with("skills")));
        let skill = &a.files[1];
        assert!(std::fs::read_to_string(skill).unwrap().contains("POST /api/agents"));
    }

    #[test]
    fn m5_general_skills_are_opt_in_without_engineering_clutter() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        for agent_id in ["writer", "analyst"] {
            let launch = prepare(&s, &s.agent(agent_id).unwrap(), "copilot", &names("Ana"), false, false).unwrap();
            let skills = launch.preview["skills"].as_array().unwrap();
            assert!(!skills.contains(&json!("clarify-scope")), "{agent_id} starts without General");
            assert!(!skills.contains(&json!("knowledge-distillation")), "{agent_id} starts without General");
            assert!(!skills.contains(&json!("tech-design")), "Engineering remains detached from {agent_id}");
        }

        let general = s.addons().unwrap().into_iter().find(|addon|
            addon.builtin && addon.contents["embedded_pack"] == "general").expect("discoverable General pack");
        let writer = s.attach_addon(&general.id, "writer", true, "operator").unwrap();
        assert!(writer.contents["skills"].as_array().unwrap().contains(&json!("clarify-scope")));
        let attached = prepare(&s, &s.agent("writer").unwrap(), "copilot", &names("Ana"), false, false).unwrap();
        assert_eq!(attached.preview["skills"], json!(["clarify-scope", "knowledge-distillation"]));
        assert_eq!(prepare(&s, &s.agent("analyst").unwrap(), "copilot", &names("Ana"), false, false).unwrap()
            .preview["skills"], json!([]), "durable attachment belongs only to Writer");

        s.attach_addon(&general.id, "writer", false, "operator").unwrap();
        let detached = prepare(&s, &s.agent("writer").unwrap(), "copilot", &names("Ana"), false, false).unwrap();
        assert_eq!(detached.preview["skills"], json!([]));

        let assistant = prepare(&s, &s.assistant().unwrap(), "copilot", &names("Ana"), false, false).unwrap();
        assert_eq!(assistant.preview["skills"], json!(["krino-operator"]));
        assert!(!assistant.preview["skills"].as_array().unwrap().contains(&json!("clarify-scope")));
    }

    #[test]
    fn m5_embedded_skills_are_materialized_only_for_the_selected_pack() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let general = s.addons().unwrap().into_iter().find(|addon|
            addon.builtin && addon.contents["embedded_pack"] == "general").unwrap();
        s.attach_addon(&general.id, "writer", true, "operator").unwrap();

        let writer = prepare(&s, &s.agent("writer").unwrap(), "copilot", &names("Ana"), true, false).unwrap();
        let writer_skills: Vec<_> = writer.files.iter().filter(|path|
            path.file_name().is_some_and(|name| name == "SKILL.md")).collect();
        assert_eq!(writer_skills.len(), 2);
        assert!(writer_skills.iter().any(|path| path.parent().unwrap().ends_with("clarify-scope")));
        assert!(writer_skills.iter().any(|path| path.parent().unwrap().ends_with("knowledge-distillation")));
        assert!(!writer_skills.iter().any(|path| path.parent().unwrap().ends_with("tech-design")));

        let coder = prepare(&s, &s.agent("coder").unwrap(), "copilot", &names("Ana"), true, false).unwrap();
        let design = coder.files.iter().find(|path|
            path.parent().is_some_and(|parent| parent.ends_with("tech-design"))).unwrap();
        let text = std::fs::read_to_string(design).unwrap();
        assert!(text.contains("krino-publish_questions"));
        assert!(text.contains("Mermaid"));
        assert!(text.contains("```mermaid"));
        assert!(text.contains("flowchart LR"));

        let memory = writer.files.iter().find(|path|
            path.parent().is_some_and(|parent| parent.ends_with("knowledge-distillation"))).unwrap();
        let text = std::fs::read_to_string(memory).unwrap();
        assert!(text.contains("krino-recall"));
        assert!(text.contains("krino-remember"));
        assert!(text.contains("current Krino project/workspace"));

        let scope = writer.files.iter().find(|path|
            path.parent().is_some_and(|parent| parent.ends_with("clarify-scope"))).unwrap();
        let text = std::fs::read_to_string(scope).unwrap();
        assert!(text.contains("evidence-resolved"));
        assert!(text.contains("safe-default"));
        assert!(text.contains("user-decision"));
        assert!(text.contains("krino-publish_questions"));
    }

    #[test]
    fn m5_general_overlay_previews_materializes_and_leaves_reused_profile_clean() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let general = s.addons().unwrap().into_iter().find(|addon|
            addon.builtin && addon.contents["embedded_pack"] == "general").unwrap();
        let base = s.agent("analyst").unwrap();
        let c = s.db();
        let composed = Store::composed_agent_in(&c, &base, None, std::slice::from_ref(&general.id)).unwrap();
        let dir = d.path().join("reused-profile");

        let input = Store::profile_inputs_in(&c, &composed).unwrap();
        let preview = prepare_checked(&dir, input, "copilot", &names("Ana"), false, false, &Default::default(), None).unwrap();
        assert_eq!(preview.preview["skills"], json!(["clarify-scope", "knowledge-distillation"]));
        assert!(!dir.exists(), "preview does not write");

        let input = Store::profile_inputs_in(&c, &composed).unwrap();
        let _written = prepare_checked(&dir, input, "copilot", &names("Ana"), true, false, &Default::default(), None).unwrap();
        assert!(dir.join("skills").join("clarify-scope").join("SKILL.md").is_file());
        assert!(dir.join("skills").join("knowledge-distillation").join("SKILL.md").is_file());

        let detached = Store::profile_inputs_in(&c, &base).unwrap();
        let next = prepare_checked(&dir, detached, "copilot", &names("Ana"), true, false, &Default::default(), None).unwrap();
        assert_eq!(next.preview["skills"], json!([]));
        assert!(!dir.join("skills").join("clarify-scope").exists());
        assert!(!dir.join("skills").join("knowledge-distillation").exists());
    }

    #[test]
    fn only_agency_s_own_plugin_is_left_to_agency() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("agency", &d.path().join("assistant")).unwrap();
        let lib = d.path().join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let plugin = |id: &str, from: &str| NewAddon { id: id.into(), name: id.into(), kind: "plugin".into(), version: "1".into(),
            source: json!({"from": from}), path: Some(lib.join(id).to_string_lossy().to_string()), contents: json!({}) };
        s.upsert_addon(plugin("superpowers", "agency"), "t").unwrap();
        s.upsert_addon(plugin("delivery-kit", "folder"), "t").unwrap();
        let coder = s.update_agent("coder", &json!({"addons": ["superpowers", "delivery-kit"]}), "t").unwrap();
        let loads: std::collections::HashSet<String> = ["superpowers".to_string(), "delivery-kit".to_string()].into();
        let l = prepare_with(&s, &coder, "agency", &names("Ana"), false, false, &loads).unwrap();
        let dirs: Vec<&String> = l.args.windows(2).filter(|w| w[0] == "--plugin-dir").map(|w| &w[1]).collect();
        assert!(dirs.iter().any(|p| p.ends_with("delivery-kit")), "your own offshoot is passed: {dirs:?}");
        assert!(!dirs.iter().any(|p| p.ends_with("superpowers")), "Agency loads its own: {dirs:?}");
        assert_eq!(l.preview["loaded_by_agency"], json!(["superpowers"]));
        assert_eq!(l.preview["conflicts"].as_array().unwrap().len(), 1);
        assert!(!s.root.join("profiles").join("coder").exists(), "the preview writes nothing");
    }
}
