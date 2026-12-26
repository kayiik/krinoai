//! Agents (reusable teammates: role, CLI, model, permissions, add-ons) and the add-on library.
use super::*;

pub const ASSISTANT: &str = "assistant";
pub const ENGINEERING: &str = "engineering";
pub const GENERAL: &str = "general";
pub const MODES: [&str; 2] = ["fresh", "standing"];
pub const ADDON_KINDS: [&str; 4] = ["plugin", "skills", "mcp", "pack"];
pub const HOST_TOOLS: [&str; 8] = [
    "create_session", "list_sessions", "get_session", "get_session_output", "delete_session",
    "list_schedules", "set_schedule", "remove_schedule",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub name: String,
    pub role: String,
    pub instructions: String,
    pub tool: String,
    pub model: Option<String>,
    pub permissions: String,
    pub mode: String,
    pub workspace_id: Option<i64>,
    pub project: Option<String>,
    pub mcp_off: Vec<String>,
    pub builtin: Option<String>,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
    /// Attached add-on ids.
    pub addons: Vec<String>,
    pub allowed_dirs: Vec<String>,
    /// Re-ask (rather than assume) when a grouped answer is incomplete or ambiguous.
    pub follow_up_on_unclear_answers: bool,
}

const AGENT_COLS: &str = "a.id,a.name,a.role,a.instructions,a.tool,a.model,a.permissions,a.mode,a.workspace_id,w.path,a.mcp_off,a.builtin,a.archived,a.created_at,a.updated_at,COALESCE(a.allowed_dirs,'[]'),a.follow_up_on_unclear_answers";

fn agent_row(r: &rusqlite::Row) -> rusqlite::Result<AgentRow> {
    Ok(AgentRow {
        id: r.get(0)?,
        name: r.get(1)?,
        role: r.get(2)?,
        instructions: r.get(3)?,
        tool: r.get(4)?,
        model: r.get(5)?,
        permissions: r.get(6)?,
        mode: r.get(7)?,
        workspace_id: r.get(8)?,
        project: r.get(9)?,
        mcp_off: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
        builtin: r.get(11)?,
        archived: r.get::<_, i64>(12)? != 0,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        addons: vec![],
        allowed_dirs: serde_json::from_str(&r.get::<_, String>(15)?)
            .map_err(|e| rusqlite::Error::FromSqlConversionFailure(15, rusqlite::types::Type::Text, Box::new(e)))?,
        follow_up_on_unclear_answers: r.get::<_, i64>(16)? != 0,
    })
}

impl AgentRow {
    pub fn is_assistant(&self) -> bool {
        self.builtin.as_deref() == Some(ASSISTANT)
    }
    pub fn display_role(&self, names: &Names) -> String {
        let stock = ["Krino", "Krino"].iter().any(|product| {
            self.role == format!("Runs {product} for you through conversation: sets up agents and add-ons, gives missions, creates schedules and checks on everything.")
        });
        if self.is_assistant() && stock {
            format!("Runs {} for you: sets up agents and add-ons, gives missions and manages routines.",names.quoted_product())
        } else { self.role.clone() }
    }
    pub fn has_addon(&self, id: &str) -> bool {
        self.addons.iter().any(|a| a == id)
    }
    pub fn to_json(&self, working: i64, missions_open: i64) -> Value {
        json!({
            "id": self.id, "name": self.name, "role": self.role, "instructions": self.instructions,
            "tool": self.tool, "model": self.model, "permissions": self.permissions, "mode": self.mode,
            "project": self.project, "project_id": self.workspace_id, "mcp_off": self.mcp_off, "addons": self.addons,
            "builtin": self.builtin, "archived": self.archived,
            "allowed_dirs": self.allowed_dirs,
            "follow_up_on_unclear_answers": self.follow_up_on_unclear_answers,
            "created_at": rfc3339(self.created_at), "updated_at": rfc3339(self.updated_at),
            "working": working, "missions_open": missions_open,
        })
    }
}

#[derive(Clone, Debug)]
pub struct AddonRow {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub version: String,
    pub source: Value,
    /// Library folder (plugins and skills).
    pub path: Option<String>,
    pub contents: Value,
    pub builtin: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

pub(crate) struct ProfileInputs {
    pub agent: AgentRow,
    pub attached: Vec<AddonRow>,
    pub allowed_dirs: Vec<String>,
}

const ADDON_COLS: &str = "id,name,kind,version,source,path,contents,builtin,created_at,updated_at";

fn addon_row(r: &rusqlite::Row) -> rusqlite::Result<AddonRow> {
    Ok(AddonRow {
        id: r.get(0)?,
        name: r.get(1)?,
        kind: r.get(2)?,
        version: r.get(3)?,
        source: serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or(Value::Null),
        path: r.get(5)?,
        contents: serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or(json!({})),
        builtin: r.get::<_, i64>(7)? != 0,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

impl AddonRow {
    pub fn to_json(&self, agents: &[String]) -> Value {
        json!({
            "id": self.id, "name": self.name, "kind": self.kind, "version": self.version,
            "source": self.source, "path": self.path, "contents": self.contents, "builtin": self.builtin,
            "agents": agents, "created_at": rfc3339(self.created_at), "updated_at": rfc3339(self.updated_at),
        })
    }
}

/// An add-on ready to be recorded in the library (the files, if any, are already in place).
#[derive(Clone, Debug)]
pub struct NewAddon {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub version: String,
    pub source: Value,
    pub path: Option<String>,
    pub contents: Value,
}

/// Everything a starter card can choose. Template defaults fill the rest, so the wizard can
/// send only the fields the operator actually changed.
#[derive(Clone, Debug)]
pub struct StarterSpec {
    pub template: String,
    pub name: Option<String>,
    pub role: Option<String>,
    pub instructions: Option<String>,
    pub runtime: String,
    pub model: Option<String>,
    pub permissions: Option<String>,
    pub addons: Vec<String>,
}

/// A stable, readable id: lowercase letters, digits and dashes.
pub fn slug(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    clip(&out, 40).trim_end_matches('-').to_owned()
}

fn agent_name(value: &str) -> Result<String> {
    let invalid_line = value.chars().any(|c| {
        c.is_control() || c == '\u{2028}' || c == '\u{2029}'
    });
    let value = trim_personal_name(value);
    if invalid_line || value.chars().count() > 60 || value.is_empty() {
        return Err(bad("Agent names must be 1–60 characters on one line"));
    }
    Ok(value.to_owned())
}

fn string_list(v: &Value, field: &str) -> Result<Option<Vec<String>>> {
    match v.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => Ok(Some(
            items
                .iter()
                .map(|i| i.as_str().map(|s| s.trim().to_owned()).ok_or_else(|| bad(format!("{field} must be a list of names"))))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
        )),
        Some(Value::String(s)) => Ok(Some(s.split(',').map(|x| x.trim().to_owned()).filter(|x| !x.is_empty()).collect())),
        Some(_) => Err(bad(format!("{field} must be a list of names"))),
    }
}

impl Store {
    /// Compose only operator-selected library IDs. Stance is plain instruction text, never a capability selector.
    pub(crate) fn composed_agent_in(c: &Connection, base: &AgentRow, stance: Option<&str>, extras: &[String]) -> Result<AgentRow> {
        let mut agent = base.clone();
        if let Some(text) = stance {
            if text.chars().count() > 8000 { return Err(bad("Step stance exceeds 8000 characters")); }
            if !text.trim().is_empty() {
                agent.instructions.push_str("\n\n## Step Role & Stance\n\n");
                agent.instructions.push_str(text.trim());
            }
        }
        for id in extras {
            let addon = c.query_row(&format!("SELECT {ADDON_COLS} FROM addons WHERE id=?1"), [id], addon_row)
                .optional()?.ok_or_else(|| bad(format!("Unknown step add-on: {id}")))?;
            match addon.kind.as_str() {
                "pack" if addon.builtin => {}
                "plugin" | "skills" if addon.path.as_deref().is_some_and(|p|
                    std::path::Path::new(p).is_dir() && !p.contains(',')) => {}
                _ => return Err(bad(format!("Step add-on {id} is unavailable or not a skills, plugin or builtin pack entry"))),
            }
            if !agent.has_addon(id) {
                if addon.contents["host_tools"].as_array().is_some_and(|tools| !tools.is_empty()) {
                    return Err(bad("Step add-ons cannot grant additional Krino host tools"));
                }
                agent.addons.push(id.clone());
            }
        }
        Ok(agent)
    }

    pub(crate) fn profile_inputs_in(c: &Connection, agent: &AgentRow) -> Result<ProfileInputs> {
        let attached=agent.addons.iter().map(|id| {
            Ok(c.query_row(&format!("SELECT {ADDON_COLS} FROM addons WHERE id=?1"),[id],addon_row)?)
        }).collect::<Result<Vec<_>>>()?;
        let mut allowed_dirs=agent.allowed_dirs.clone();
        if let Some(workspace)=agent.workspace_id {
            allowed_dirs.extend(Self::workspace_allowed_dirs_in(c,workspace)?);
        }
        Ok(ProfileInputs{agent:agent.clone(),attached,allowed_dirs})
    }

    #[allow(dead_code)] // M4 operator API consumer follows this store task.
    pub fn set_agent_allowed_dirs(&self, agent_id: &str, dirs: &[String], actor: &str) -> Result<Vec<String>> {
        let dirs = canonical_dirs(dirs)?;
        self.tx(|c| {
            let agent = Self::agent_in(c, agent_id)?;
            let encoded = serde_json::to_string(&dirs)?;
            c.execute("UPDATE agents SET allowed_dirs=?2,updated_at=?3 WHERE id=?1",
                params![agent.id, encoded, now_ms()])?;
            Self::audit_in(c, actor, "agent.allowed_dirs", &agent.id, &encoded)
        })?;
        self.notify();
        Ok(dirs)
    }

    /// Compatibility tools granted to this conversation by its attached add-ons.
    pub fn session_host_tools(&self, session: &SessionRow) -> Result<Vec<String>> {
        match session.agent_id.as_deref() {
            None => Ok(HOST_TOOLS.iter().map(|n| (*n).to_owned()).collect()),
            Some(id) => self.agent_host_tools(&self.agent(id)?),
        }
    }

    pub(crate) fn agent_host_tools(&self, agent: &AgentRow) -> Result<Vec<String>> {
        if agent.is_assistant() {
            return Ok(vec![]);
        }
        let attached = self.agent_addons(agent)?;
        Ok(HOST_TOOLS.iter().filter(|name| attached.iter().any(|a| {
            a.contents["host_tools"].as_array().is_some_and(|tools| tools.iter().any(|t| t.as_str() == Some(**name)))
        })).map(|n| (*n).to_owned()).collect())
    }

    fn agent_addons_in(c: &Connection, agent: &str) -> Result<Vec<String>> {
        let mut st = c.prepare("SELECT addon_id FROM agent_addons WHERE agent_id=?1 ORDER BY addon_id")?;
        let rows = st
            .query_map([agent], |r| r.get(0))?
            .collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn agent_in(c: &Connection, id_or_name: &str) -> Result<AgentRow> {
        let mut a = c
            .query_row(
                &format!("SELECT {AGENT_COLS} FROM agents a LEFT JOIN workspaces w ON w.id=a.workspace_id WHERE a.id=?1 OR a.name=?1 COLLATE NOCASE"),
                [id_or_name.trim()],
                agent_row,
            )
            .optional()?
            .ok_or_else(|| not_found(format!("No agent {id_or_name}")))?;
        a.addons = Self::agent_addons_in(c, &a.id)?;
        Ok(a)
    }

    pub(crate) fn mail_agent_in(c: &Connection, recipient: &str) -> Result<AgentRow> {
        let recipient = recipient.trim();
        let mut st = c.prepare("SELECT DISTINCT id FROM agents WHERE id=?1 COLLATE BINARY OR name=?1 COLLATE NOCASE ORDER BY id LIMIT 2")?;
        let ids = st.query_map([recipient], |r| r.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
        let id = match ids.as_slice() {
            [] => return Err(not_found(format!("No agent {recipient}"))),
            [id] => id,
            _ => return Err(conflict("AMBIGUOUS_RECIPIENT", "That recipient matches more than one agent; use a mission code or conversation id")),
        };
        let mut agent = c.query_row(
            &format!("SELECT {AGENT_COLS} FROM agents a LEFT JOIN workspaces w ON w.id=a.workspace_id WHERE a.id=?1 COLLATE BINARY"),
            [id],
            agent_row,
        )?;
        agent.addons = Self::agent_addons_in(c, &agent.id)?;
        Ok(agent)
    }

    /// An agent by id or name.
    pub fn agent(&self, id_or_name: &str) -> Result<AgentRow> {
        let db = self.db();
        Self::agent_in(&db, id_or_name)
    }

    pub fn agents(&self, include_archived: bool) -> Result<Vec<AgentRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {AGENT_COLS} FROM agents a LEFT JOIN workspaces w ON w.id=a.workspace_id
             WHERE ?1 OR a.archived=0 ORDER BY a.builtin IS NOT NULL, a.created_at, a.rowid"
        ))?;
        let mut rows = st
            .query_map([include_archived], agent_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for a in rows.iter_mut() {
            a.addons = Self::agent_addons_in(&db, &a.id)?;
        }
        Ok(rows)
    }

    /// `(conversations running, missions open)` for an agent.
    pub fn agent_counts(&self, agent: &str) -> Result<(i64, i64)> {
        let db = self.db();
        let working = db.query_row("SELECT COUNT(*) FROM sessions WHERE agent_id=?1 AND state='running'", [agent], |r| r.get(0))?;
        let open = db.query_row(
            "SELECT COUNT(*) FROM tasks WHERE agent_id=?1 AND status IN ('open','active','blocked')",
            [agent],
            |r| r.get(0),
        )?;
        Ok((working, open))
    }

    pub fn agent_json(&self, a: &AgentRow) -> Result<Value> {
        let (working, open) = self.agent_counts(&a.id)?;
        let mut value = a.to_json(working, open);
        if a.is_assistant() {
            let names = self.settings()?.names();
            value["name"] = json!(names.assistant);
            value["role"] = json!(a.display_role(&names));
        }
        Ok(value)
    }

    pub(crate) fn refresh_assistant_workspace_in(c: &Connection, previous: &Names, names: &Names) -> Result<()> {
        let about = |n: &Names| format!("Where {} works for you.", n.quoted_assistant());
        let old_product = "Krino";
        c.execute("UPDATE workspaces SET
             name=CASE WHEN name COLLATE BINARY IN (?1,?2,'Krino') THEN ?3 ELSE name END,
             about=CASE WHEN about COLLATE BINARY IN (?4,?5,'Where the Krino assistant works.') THEN ?6 ELSE about END
             WHERE id=(SELECT workspace_id FROM agents WHERE builtin='assistant')",
             params![previous.product,old_product,names.product,about(previous),format!("Where the {old_product} assistant works."),about(names)])?;
        Ok(())
    }

    /// The agent that runs a mission or conversation that doesn't name a usable one.
    pub fn default_agent(&self) -> Result<Option<AgentRow>> {
        Self::default_agent_in(&self.db())
    }

    pub(crate) fn default_agent_in(c: &Connection) -> Result<Option<AgentRow>> {
        let wanted = Self::settings_in(c)?.default_agent;
        if let Ok(a) = Self::agent_in(c, &wanted) {
            if !a.archived && a.builtin.is_none() {
                return Ok(Some(a));
            }
        }
        let id: Option<String> = c.query_row(
            "SELECT id FROM agents WHERE archived=0 AND builtin IS NULL ORDER BY created_at,rowid LIMIT 1",
            [], |r| r.get(0)).optional()?;
        id.map(|id| Self::agent_in(c, &id)).transpose()
    }

    /// The agent a mission or conversation should run as: the one named, else the default.
    pub fn resolve_agent(&self, named: Option<&str>) -> Result<Option<AgentRow>> {
        match named.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => {
                let a = self.agent(n)?;
                if a.archived {
                    return Err(bad(format!("{} is archived; restore it first", a.name)));
                }
                Ok(Some(a))
            }
            None => self.default_agent(),
        }
    }

    pub fn assistant(&self) -> Result<AgentRow> {
        let db = self.db();
        let id: Option<String> = db
            .query_row("SELECT id FROM agents WHERE builtin=?1", [ASSISTANT], |r| r.get(0))
            .optional()?;
        let Some(id) = id else {
            return Err(not_found(format!(
                "The assistant {} is missing",
                Self::settings_in(&db)?.names().quoted_assistant(),
            )));
        };
        Self::agent_in(&db, &id)
    }

    fn apply_agent_fields(c: &Connection, id: &str, v: &Value, creating: bool) -> Result<()> {
        let now = now_ms();
        if let Some(value) = v.get("allowed_dirs") {
            let dirs: Vec<String> = serde_json::from_value(value.clone())
                .map_err(|_| bad("allowed_dirs must be a list of directory paths"))?;
            let dirs = canonical_dirs(&dirs)?;
            c.execute("UPDATE agents SET allowed_dirs=?2 WHERE id=?1", params![id,serde_json::to_string(&dirs)?])?;
        }
        if let Some(on) = v.get("follow_up_on_unclear_answers").and_then(Value::as_bool) {
            c.execute("UPDATE agents SET follow_up_on_unclear_answers=?2 WHERE id=?1", params![id, on as i64])?;
        }
        if let Some(name) = v.get("name").and_then(Value::as_str) {
            let name = agent_name(name)?;
            let (stored_name, ordinary): (String, bool) = c.query_row(
                "SELECT name,builtin IS NULL FROM agents WHERE id=?1", [id],
                |r| Ok((r.get(0)?, r.get(1)?)))?;
            let same_identity = !creating && personal_names_match(&stored_name, &name);
            let unchanged = !creating && trim_personal_name(&stored_name) == name;
            if ordinary && !same_identity && personal_names_match(&name, &Self::settings_in(c)?.assistant_name) {
                return Err(bad(format!("The assistant can't share a name with agent {name}")));
            }
            if !unchanged {
                let taken: Option<String> = c
                    .query_row("SELECT id FROM agents WHERE name=?1 COLLATE NOCASE AND id!=?2", params![name, id], |r| r.get(0))
                    .optional()?;
                if taken.is_some() {
                    return Err(conflict("AGENT_EXISTS", format!("There is already an agent named {name}")));
                }
                c.execute("UPDATE agents SET name=?2 WHERE id=?1", params![id, name])?;
            }
        }
        for (field, limit) in [("role", 400), ("instructions", 20_000)] {
            if let Some(text) = v.get(field).and_then(Value::as_str) {
                c.execute(&format!("UPDATE agents SET {field}=?2 WHERE id=?1"), params![id, clip(text.trim(), limit)])?;
            }
        }
        if let Some(tool) = v.get("tool").and_then(Value::as_str) {
            check_tool(tool)?;
            c.execute("UPDATE agents SET tool=?2 WHERE id=?1", params![id, tool])?;
        }
        if let Some(model) = v.get("model") {
            let m = model.as_str().map(str::trim).filter(|m| !m.is_empty());
            parse_model_spec_with(m, &Self::tier_names_in(c))?;
            c.execute("UPDATE agents SET model=?2 WHERE id=?1", params![id, m])?;
        }
        if let Some(p) = v.get("permissions").and_then(Value::as_str) {
            check_permissions(p)?;
            c.execute("UPDATE agents SET permissions=?2 WHERE id=?1", params![id, p])?;
        }
        if let Some(mode) = v.get("mode").and_then(Value::as_str) {
            if !MODES.contains(&mode) {
                return Err(bad("mode must be fresh or standing"));
            }
            c.execute("UPDATE agents SET mode=?2 WHERE id=?1", params![id, mode])?;
        }
        if let Some(project) = v.get("project") {
            let ws = match project.as_str().map(str::trim).filter(|p| !p.is_empty()) {
                Some(p) => Some(Self::workspace_id_in(c, p)?),
                None => None,
            };
            c.execute("UPDATE agents SET workspace_id=?2 WHERE id=?1", params![id, ws])?;
        }
        if let Some(off) = string_list(v, "mcp_off")? {
            c.execute("UPDATE agents SET mcp_off=?2 WHERE id=?1", params![id, serde_json::to_string(&off)?])?;
        }
        if let Some(addons) = string_list(v, "addons")? {
            for a in &addons {
                let exists: Option<i64> = c.query_row("SELECT 1 FROM addons WHERE id=?1", [a], |r| r.get(0)).optional()?;
                if exists.is_none() {
                    return Err(not_found(format!("No add-on {a}")));
                }
            }
            c.execute("DELETE FROM agent_addons WHERE agent_id=?1", [id])?;
            for a in &addons {
                c.execute("INSERT OR IGNORE INTO agent_addons(agent_id,addon_id) VALUES(?1,?2)", params![id, a])?;
            }
        }
        if !creating {
            c.execute("UPDATE agents SET updated_at=?2 WHERE id=?1", params![id, now])?;
        }
        Ok(())
    }

    /// Create an agent from `{name, role, instructions?, tool?, model?, permissions?, mode?, project?,
    /// mcp_off?, addons?}`.
    pub fn create_agent(&self, v: &Value, actor: &str) -> Result<AgentRow> {
        let name = agent_name(req_str(v, "name")?)?;
        let settings = self.settings()?;
        let requested_tool = v.get("tool").and_then(Value::as_str).map(str::trim).filter(|t| !t.is_empty());
        let tool = match requested_tool {
            Some(tool) => {
                check_tool(tool)?;
                self.runtime(tool).map_err(|e| {
                    if e.code == "NOT_FOUND" {
                        bad(format!("Runtime \"{tool}\" doesn't exist. Pick one in Settings → Runtimes."))
                    } else {
                        e
                    }
                })?;
                tool.to_owned()
            }
            None => {
                self.runtime(&settings.default_tool).map_err(|_| {
                    bad("Pick a runtime for this agent: this desk has no default runtime yet.")
                })?;
                settings.default_tool.clone()
            }
        };
        let base = slug(&name);
        let base = if base.is_empty() { "agent".to_owned() } else { base };
        let id = self.tx(|c| {
            let mut id = base.clone();
            let mut n = 2;
            while c.query_row("SELECT 1 FROM agents WHERE id=?1", [&id], |r| r.get::<_, i64>(0)).optional()?.is_some() {
                id = format!("{base}-{n}");
                n += 1;
            }
            let now = now_ms();
            c.execute(
                "INSERT INTO agents(id,name,tool,permissions,mode,created_at,updated_at) VALUES(?1,?2,?3,?4,'fresh',?5,?5)",
                params![id, format!("~{id}"), tool, settings.default_permissions, now],
            )?;
            let mut fields = v.clone();
            if fields.get("model").is_none() {
                fields["model"] = json!(settings.default_model);
            }
            Self::apply_agent_fields(c, &id, &fields, true)?;
            Self::audit_in(c, actor, "agent.create", &id, &name)?;
            Ok(id)
        })?;
        self.notify();
        self.agent(&id)
    }

    /// Change some of an agent's fields; `addons` replaces its add-on list.
    pub fn update_agent(&self, id: &str, v: &Value, actor: &str) -> Result<AgentRow> {
        let a = self.agent(id)?;
        self.tx(|c| {
            Self::apply_agent_fields(c, &a.id, v, false)?;
            Self::audit_in(c, actor, "agent.update", &a.id, &clip(&v.to_string(), 2000))?;
            Ok(())
        })?;
        self.notify();
        self.agent(&a.id)
    }

    pub fn set_agent_archived(&self, id: &str, archived: bool, actor: &str) -> Result<AgentRow> {
        let a = self.agent(id)?;
        if archived && a.is_assistant() {
            return Err(bad(format!(
                "The assistant {} can't be archived",
                self.settings()?.names().quoted_assistant(),
            )));
        }
        if archived && self.settings()?.default_agent == a.id {
            return Err(bad(format!("{} is the default agent; make another agent the default first", a.name)));
        }
        self.tx(|c| {
            c.execute("UPDATE agents SET archived=?2, updated_at=?3 WHERE id=?1", params![a.id, archived as i64, now_ms()])?;
            Self::audit_in(c, actor, if archived { "agent.archive" } else { "agent.restore" }, &a.id, "")?;
            Ok(())
        })?;
        self.notify();
        self.agent(&a.id)
    }

    // ---- add-ons ----------------------------------------------------------

    pub fn addon(&self, id: &str) -> Result<AddonRow> {
        self.db()
            .query_row(&format!("SELECT {ADDON_COLS} FROM addons WHERE id=?1 OR name=?1 COLLATE NOCASE"), [id.trim()], addon_row)
            .optional()?
            .ok_or_else(|| not_found(format!("No add-on {id}")))
    }

    pub fn addons(&self) -> Result<Vec<AddonRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!("SELECT {ADDON_COLS} FROM addons ORDER BY builtin DESC, name COLLATE NOCASE"))?;
        let rows = st.query_map([], addon_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Ids of the agents an add-on is attached to.
    pub fn addon_users(&self, addon: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut st = db.prepare("SELECT agent_id FROM agent_addons WHERE addon_id=?1 ORDER BY agent_id")?;
        let rows = st.query_map([addon], |r| r.get(0))?.collect::<std::result::Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    pub fn addon_json(&self, a: &AddonRow) -> Result<Value> {
        Ok(a.to_json(&self.addon_users(&a.id)?))
    }

    /// Whether a conversation of an agent with this add-on is running now, so its files are in use.
    pub fn addon_in_use(&self, addon: &str) -> Result<bool> {
        Ok(self.db().query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions s JOIN agent_addons aa ON aa.agent_id=s.agent_id
             WHERE aa.addon_id=?1 AND s.state='running')",
            [addon],
            |r| r.get(0),
        )?)
    }

    /// Whether any conversation is running.
    pub fn any_running(&self) -> Result<bool> {
        Ok(self.db().query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE state='running')", [], |r| r.get(0))?)
    }

    /// The add-ons attached to an agent.
    pub fn agent_addons(&self, agent: &AgentRow) -> Result<Vec<AddonRow>> {
        agent.addons.iter().filter_map(|id| self.addon(id).ok().map(Ok)).collect()
    }

    fn check_addon_source_in(c: &Connection, id: &str, source: &Value) -> Result<()> {
        let previous = c.query_row("SELECT builtin,source FROM addons WHERE id=?1", [id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).optional()?;
        let Some((builtin, previous)) = previous else { return Ok(()) };
        if builtin == 1 {
            return Err(conflict("ADDON_BUILTIN", format!("{id} is built in")));
        }
        let previous: Value = serde_json::from_str(&previous)?;
        let equal_field = |field: &str, ignore_case: bool| match (&previous[field], &source[field]) {
            (Value::String(a), Value::String(b)) if ignore_case => a.eq_ignore_ascii_case(b),
            (a, b) => a == b,
        };
        let same = previous["from"] == source["from"] && match source["from"].as_str().unwrap_or("") {
            "agency" => equal_field("name", true),
            "folder" => equal_field("path", cfg!(windows)),
            "git" => equal_field("url", false),
            "mcp" => true,
            _ => previous == *source,
        };
        if !same {
            return Err(conflict("ADDON_SOURCE_CONFLICT", format!(
                "Library entry {id} comes from a different source. Use a distinct library name, or explicitly remove that entry before importing its replacement. Attachments were not changed"
            )));
        }
        Ok(())
    }

    pub(crate) fn check_addon_source(&self, id: &str, source: &Value) -> Result<()> {
        Self::check_addon_source_in(&self.db(), id, source)
    }

    /// Record an add-on, or a new version of one with the same id.
    pub fn upsert_addon(&self, n: NewAddon, actor: &str) -> Result<AddonRow> {
        if !ADDON_KINDS.contains(&n.kind.as_str()) {
            return Err(bad("unknown add-on kind"));
        }
        if n.id.is_empty() {
            return Err(bad("An add-on needs a name"));
        }
        self.tx(|c| {
            Self::check_addon_source_in(c, &n.id, &n.source)?;
            let now = now_ms();
            c.execute(
                "INSERT INTO addons(id,name,kind,version,source,path,contents,builtin,created_at,updated_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,0,?8,?8)
                 ON CONFLICT(id) DO UPDATE SET name=excluded.name, kind=excluded.kind, version=excluded.version,
                   source=excluded.source, path=excluded.path, contents=excluded.contents, updated_at=excluded.updated_at",
                params![n.id, n.name, n.kind, n.version, n.source.to_string(), n.path, n.contents.to_string(), now],
            )?;
            Self::audit_in(c, actor, "addon.import", &n.id, &format!("{} {}", n.kind, n.version))?;
            Ok(())
        })?;
        self.notify();
        self.addon(&n.id)
    }

    /// Remove an add-on from the library and from every agent. Returns it as it was.
    pub fn remove_addon(&self, id: &str, actor: &str) -> Result<AddonRow> {
        let a = self.addon(id)?;
        if a.builtin {
            return Err(bad(format!("{} is built in and can't be removed", a.name)));
        }
        self.tx(|c| {
            c.execute("DELETE FROM agent_addons WHERE addon_id=?1", [&a.id])?;
            c.execute("DELETE FROM addons WHERE id=?1", [&a.id])?;
            Self::audit_in(c, actor, "addon.remove", &a.id, "")?;
            Ok(())
        })?;
        self.notify();
        Ok(a)
    }

    pub fn attach_addon(&self, addon: &str, agent: &str, attach: bool, actor: &str) -> Result<AddonRow> {
        let ad = self.addon(addon)?;
        let ag = self.agent(agent)?;
        self.tx(|c| {
            if attach {
                c.execute("INSERT OR IGNORE INTO agent_addons(agent_id,addon_id) VALUES(?1,?2)", params![ag.id, ad.id])?;
            } else {
                c.execute("DELETE FROM agent_addons WHERE agent_id=?1 AND addon_id=?2", params![ag.id, ad.id])?;
            }
            c.execute("UPDATE agents SET updated_at=?2 WHERE id=?1", params![ag.id, now_ms()])?;
            Self::audit_in(c, actor, if attach { "addon.attach" } else { "addon.detach" }, &ad.id, &ag.id)?;
            Ok(())
        })?;
        self.notify();
        Ok(ad)
    }

    /// The General and Engineering packs exist on every desk. They carry no runtime choice.
    pub(crate) fn ensure_builtin_addons_in(c: &Connection) -> Result<()> {
        let now = now_ms();
        let general = json!({
            "description": "Domain-neutral scope and reusable project-memory skills.",
            "embedded_pack": "general",
            "skills": ["clarify-scope", "knowledge-distillation"],
            "policies": [],
        });
        let general_id = {
            let mut statement = c.prepare("SELECT id,contents,builtin FROM addons")?;
            let rows = statement.query_map([], |row| {
                let contents: String = row.get(1)?;
                Ok((row.get::<_, String>(0)?, contents, row.get::<_, i64>(2)? != 0))
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            let installed = rows.iter().find_map(|(id, contents, builtin)| {
                let value: Value = serde_json::from_str(contents).ok()?;
                (*builtin && value["embedded_pack"] == "general").then(|| id.clone())
            });
            installed.unwrap_or_else(|| {
                let existing: std::collections::HashSet<&str> =
                    rows.iter().map(|(id, _, _)| id.as_str()).collect();
                let mut suffix = 0usize;
                loop {
                    let candidate = match suffix {
                        0 => GENERAL.to_owned(),
                        1 => "krino-general-skills".to_owned(),
                        n => format!("krino-general-skills-{n}"),
                    };
                    if !existing.contains(candidate.as_str()) {
                        break candidate;
                    }
                    suffix += 1;
                }
            })
        };
        c.execute(
            "INSERT INTO addons(id,name,kind,version,source,path,contents,builtin,created_at,updated_at)
             VALUES(?1,'General skills','pack','1',?2,NULL,?3,1,?4,?4)
             ON CONFLICT(id) DO UPDATE SET version=excluded.version,contents=excluded.contents,builtin=1
             WHERE addons.builtin=1",
            params![general_id, json!({"from":"builtin"}).to_string(), general.to_string(), now],
        )?;
        let blueprint = pr_driven_delivery_blueprint(&general_id)?;
        c.execute(
            "INSERT INTO addons(id,name,kind,version,source,path,contents,builtin,created_at,updated_at)
             VALUES(?1,'Engineering pack','pack','2',?2,NULL,?3,1,?4,?4)
             ON CONFLICT(id) DO UPDATE SET version=excluded.version,contents=excluded.contents,builtin=1
             WHERE addons.builtin=1",
            params![ENGINEERING, json!({"from": "builtin"}).to_string(), json!({
                "description": "For agents that work in git repositories.",
                "skills": ["tech-design"],
                "blueprints": [blueprint],
                "policies": [
                    "Pushing needs your approval: git push is denied unless you allow publishing for that run",
                    "Missions can run in their own git worktree and branch",
                    "Publishing includes pushing branches and opening or updating pull requests",
                ],
            }).to_string(), now],
        )?;
        Ok(())
    }

    /// The Krino assistant always exists. `tool` is the runtime it should use: a fresh desk has
    /// no runtimes yet, so the assistant is created with the placeholder the settings name and is
    /// moved to the primary runtime as soon as onboarding creates it.
    pub(crate) fn ensure_assistant_in(c: &Connection, assistant_root: &Path, tool: &str) -> Result<()> {
        let settings = Self::settings_in(c)?;
        let now = now_ms();
        Self::ensure_builtin_addons_in(c)?;
        let current: Option<(String, String)> = c
            .query_row("SELECT id,tool FROM agents WHERE builtin=?1", [ASSISTANT], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?;
        match current {
            None => {
                std::fs::create_dir_all(assistant_root)?;
                let ws = Self::workspace_id_in(c, &assistant_root.to_string_lossy())?;
                // The assistant's folder is private, not a project.
                c.execute("DELETE FROM project_links WHERE workspace_id=?1", [ws])?;
                c.execute("DELETE FROM project_identities WHERE legacy_workspace_id=?1", [ws])?;
                c.execute("UPDATE workspaces SET name='Krino', about='Where the Krino assistant works.' WHERE id=?1", [ws])?;
                let name = if c.query_row("SELECT 1 FROM agents WHERE name='Krino assistant' COLLATE NOCASE", [], |r| r.get::<_, i64>(0)).optional()?.is_some() {
                    "Krino assistant (built in)"
                } else {
                    "Krino assistant"
                };
                c.execute(
                    "INSERT INTO agents(id,name,role,instructions,tool,model,permissions,mode,workspace_id,builtin,created_at,updated_at)
                     VALUES(?1,?2,?3,'',?4,?5,'guarded','standing',?6,?1,?7,?7)",
                    params![ASSISTANT, name,
                        "Runs Krino for you through conversation: sets up agents and add-ons, gives missions, creates schedules and checks on everything.",
                        tool, settings.default_model, ws, now],
                )?;
                Self::audit_in(c, "krino", "agent.create", ASSISTANT, "built in")?;
            }
            Some((id, existing)) => {
                let missing = match Self::runtime_in(c, &existing) {
                    Ok(_) => false,
                    Err(e) if e.code == "NOT_FOUND" => true,
                    Err(e) => return Err(e),
                };
                if missing && existing != tool {
                    c.execute("UPDATE agents SET tool=?2, updated_at=?3 WHERE id=?1", params![id, tool, now])?;
                }
            }
        }
        Self::refresh_assistant_workspace_in(c, &settings.names(), &settings.names())
    }

    pub fn ensure_assistant(&self, assistant_root: &Path) -> Result<()> {
        let tool = self.settings()?.default_tool;
        self.tx(|c| Self::ensure_assistant_in(c, assistant_root, &tool))?;
        self.notify();
        Ok(())
    }

    /// (default name, role, instructions, permissions) for the three starter cards.
    pub fn starter_template(template: &str) -> Option<(&'static str, &'static str, &'static str, &'static str)> {
        match template {
            "coder" => Some((
                "Coder",
                "Implements, fixes and tests changes in code repositories.",
                "Work in the project folder you're given. Make focused changes that follow the repository's own conventions and agent instructions, and run the relevant tests or checks before you report. Say exactly what you changed and how you verified it.",
                "guarded",
            )),
            "writer" => Some((
                "Writer",
                "Researches topics and writes clear documents, plans and summaries.",
                "Write in plain, concise English for the audience the mission names. Save documents in the project folder, cite your sources, and say what you couldn't verify.",
                "guarded",
            )),
            "analyst" => Some((
                "Analyst",
                "Investigates data, incidents and systems, and reports findings with evidence.",
                "Investigate before you conclude. Use the data sources and tools you have, show the queries or evidence behind each finding, and keep facts apart from hypotheses. Don't change anything.",
                "read-only",
            )),
            _ => None,
        }
    }

    pub(crate) fn seed_starter_in(c: &Connection, spec: &StarterSpec, actor: &str) -> Result<String> {
        let (default_name, role, instructions, permissions) =
            Self::starter_template(&spec.template).ok_or_else(|| bad(format!("Unknown starter template \"{}\"", spec.template)))?;
        let name = agent_name(spec.name.as_deref().unwrap_or(default_name))?;
        let permissions = spec.permissions.as_deref().unwrap_or(permissions);
        check_permissions(permissions)?;
        Self::runtime_in(c, &spec.runtime).map_err(|e| {
            if e.code == "NOT_FOUND" {
                bad(format!("Pick an existing runtime for {name}; \"{}\" no longer exists", spec.runtime))
            } else {
                e
            }
        })?;
        for addon in &spec.addons {
            let exists: Option<i64> = c.query_row("SELECT 1 FROM addons WHERE id=?1", [addon], |r| r.get(0)).optional()?;
            if exists.is_none() {
                return Err(not_found(format!("No add-on {addon}")));
            }
        }
        let base = slug(&name);
        let base = if base.is_empty() { "agent".to_owned() } else { base };
        let mut id = base.clone();
        let mut n = 2;
        while c.query_row("SELECT 1 FROM agents WHERE id=?1", [&id], |r| r.get::<_, i64>(0)).optional()?.is_some() {
            id = format!("{base}-{n}");
            n += 1;
        }
        let now = now_ms();
        c.execute(
            "INSERT INTO agents(id,name,role,instructions,tool,model,permissions,mode,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,'fresh',?8,?8)",
            params![
                id,
                name,
                spec.role.as_deref().unwrap_or(role),
                spec.instructions.as_deref().unwrap_or(instructions),
                spec.runtime,
                spec.model,
                permissions,
                now
            ],
        )?;
        for addon in &spec.addons {
            c.execute("INSERT OR IGNORE INTO agent_addons(agent_id,addon_id) VALUES(?1,?2)", params![id, addon])?;
        }
        Self::audit_in(c, actor, "agent.create", &id, &name)?;
        Ok(id)
    }

    /// Create one selected starter agent during onboarding.
    #[allow(dead_code)] // The wizard applies starters inside its own transaction; this is the
    // single-agent form for callers that are not already inside one.
    pub fn seed_starter(&self, spec: &StarterSpec, actor: &str) -> Result<AgentRow> {
        let id = self.tx(|c| Self::seed_starter_in(c, spec, actor))?;
        self.notify();
        self.agent(&id)
    }

    /// Test-only: the historical "assistant plus three starters" helper, so fixtures keep the
    /// agents and runtime rows they were written against. Production uses onboarding.
    #[cfg(test)]
    pub fn ensure_builtins(&self, coder_tool: &str, assistant_root: &Path) -> Result<()> {
        let settings = self.settings()?;
        let now = now_ms();
        let fresh = self.tx(|c| {
            Self::seed_builtin_runtimes_in(c)?;
            Self::ensure_builtin_addons_in(c)?;
            let agents: i64 = c.query_row("SELECT COUNT(*) FROM agents", [], |r| r.get(0))?;
            let fresh = agents == 0;
            if fresh {
                for (id, name, role, instructions, tool, permissions) in [
                    ("coder", "Coder", "Implements, fixes and tests changes in code repositories.",
                        "Work in the project folder you're given. Make focused changes that follow the repository's own conventions and agent instructions, and run the relevant tests or checks before you report. Say exactly what you changed and how you verified it.",
                        coder_tool, "guarded"),
                    ("writer", "Writer", "Researches topics and writes clear documents, plans and summaries.",
                        "Write in plain, concise English for the audience the mission names. Save documents in the project folder, cite your sources, and say what you couldn't verify.",
                        "copilot", "guarded"),
                    ("analyst", "Analyst", "Investigates data, incidents and systems, and reports findings with evidence.",
                        "Investigate before you conclude. Use the data sources and tools you have, show the queries or evidence behind each finding, and keep facts apart from hypotheses. Don't change anything.",
                        "copilot", "read-only"),
                ] {
                    c.execute(
                        "INSERT INTO agents(id,name,role,instructions,tool,model,permissions,mode,created_at,updated_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,'fresh',?8,?8)",
                        params![id, name, role, instructions, tool, settings.default_model, permissions, now],
                    )?;
                }
                c.execute(
                    "INSERT OR IGNORE INTO agent_addons(agent_id,addon_id)
                     SELECT 'coder',id FROM addons WHERE id=?1 AND builtin=1",
                    [ENGINEERING],
                )?;
            }
            Self::ensure_assistant_in(c, assistant_root, &settings.default_tool)?;
            Ok(fresh)
        })?;
        if fresh {
            self.audit("krino", "agent.create", "coder,writer,analyst", "starter agents")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    #[test]
    fn m2_mail_agent_resolution_refuses_id_name_collisions() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        s.update_agent("writer", &json!({"name":"Essay specialist"}), "t").unwrap();
        let helper = s.create_agent(&json!({"name":"Mail helper","addons":["engineering"]}), "t").unwrap();
        s.update_agent(&helper.id, &json!({"name":"writer"}), "t").unwrap();
        let db = s.db();
        assert_eq!(Store::mail_agent_in(&db, "writer").unwrap_err().code, "AMBIGUOUS_RECIPIENT");
        let original = Store::mail_agent_in(&db, " ESSAY SPECIALIST ").unwrap();
        assert_eq!(original.id, "writer", "a unique name resolves to that exact agent id");
        assert!(original.addons.is_empty());
        let named = Store::mail_agent_in(&db, "WRITER").unwrap();
        assert_eq!(named.id, helper.id, "ids are exact; agent names are case-insensitive");
        assert_eq!(named.addons, ["engineering"]);
        assert_eq!(Store::mail_agent_in(&db, "absent-agent").unwrap_err().code, "NOT_FOUND");
    }

    #[test]
    fn starter_agents_and_assistant() {
        let (s, d) = test_store();
        s.ensure_builtins("agency", &d.path().join("assistant")).unwrap();
        s.ensure_builtins("agency", &d.path().join("assistant")).unwrap();
        let all = s.agents(true).unwrap();
        s.update_settings(&json!({"product_name":"Desk X"})).unwrap();
        let assistant = s.assistant().unwrap();
        let display = s.agent_json(&assistant).unwrap();
        assert!(display["role"].as_str().unwrap().contains("Desk X"),"{display}");
        let ids: Vec<&str> = all.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["coder", "writer", "analyst", "assistant"]);
        let coder = s.agent("Coder").unwrap();
        assert_eq!(coder.tool, "agency");
        assert!(coder.has_addon(ENGINEERING));
        assert!(s.assistant().unwrap().is_assistant());
        assert_eq!(s.default_agent().unwrap().unwrap().id, "coder");
        assert!(s.set_agent_archived("assistant", true, "operator").is_err());
        assert!(s.set_agent_archived("coder", true, "operator").is_err(), "the default agent stays");
    }

    #[test]
    fn create_update_and_addons() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let a = s
            .create_agent(&json!({"name": "Research Bot", "role": "Finds things", "permissions": "read-only", "mcp_off": "analytics, alerts"}), "operator")
            .unwrap();
        assert_eq!(a.id, "research-bot");
        assert_eq!(a.mcp_off, ["analytics", "alerts"]);
        assert!(s.create_agent(&json!({"name": "research bot"}), "operator").is_err(), "names are unique");
        assert_eq!(s.create_agent(&json!({"name": "Research-Bot!"}), "operator").unwrap().id, "research-bot-2");
        assert!(s.update_agent("research-bot", &json!({"addons": ["nope"]}), "operator").is_err());
        let skills = s
            .upsert_addon(NewAddon { id: "notes".into(), name: "notes".into(), kind: "skills".into(), version: "1".into(),
                source: json!({"from": "folder"}), path: Some("x".into()), contents: json!({"skills": ["a"]}) }, "operator")
            .unwrap();
        let a = s.update_agent("research-bot", &json!({"addons": [skills.id, ENGINEERING], "mode": "standing"}), "operator").unwrap();
        assert_eq!(a.addons, ["engineering", "notes"]);
        assert_eq!(a.mode, "standing");
        assert_eq!(s.addon_users("notes").unwrap(), ["research-bot"]);
        s.attach_addon("notes", "research-bot", false, "operator").unwrap();
        assert!(!s.agent("research-bot").unwrap().has_addon("notes"));
        assert!(s.remove_addon(ENGINEERING, "operator").is_err(), "built-ins stay");
        s.remove_addon("notes", "operator").unwrap();
        assert!(s.addon("notes").is_err());
        assert!(s.update_settings(&json!({"default_agent": "assistant"})).is_err());
        assert_eq!(s.update_settings(&json!({"default_agent": "research-bot"})).unwrap().default_agent, "research-bot");
    }

    #[test]
    fn ordinary_agent_names_cannot_collide_with_the_personal_assistant() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        s.update_settings(&json!({"assistant_name":"Guide"})).unwrap();

        let err = s.create_agent(&json!({"name":"guide"}), "operator").unwrap_err();
        assert_eq!(err.message, "The assistant can't share a name with agent guide");
        let err = s.update_agent("writer", &json!({"name":"GUIDE"}), "operator").unwrap_err();
        assert_eq!(err.message, "The assistant can't share a name with agent GUIDE");
        assert_eq!(s.agent("writer").unwrap().name, "Writer");

        let unrelated = s.create_agent(&json!({"name":"A name longer than forty characters is still an agent name"}), "operator").unwrap();
        assert_eq!(unrelated.name, "A name longer than forty characters is still an agent name");
    }

    #[test]
    fn unicode_greek_personal_name_identity_is_not_latin_folding() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        s.update_settings(&json!({"assistant_name":"Β"})).unwrap();
        let err = s.create_agent(&json!({"name":"ϐ"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"B"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"Θ"})).unwrap();
        let err = s.create_agent(&json!({"name":"ϑ"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"T"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"Σ"})).unwrap();
        let err = s.create_agent(&json!({"name":"ς"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        let err = s.create_agent(&json!({"name":"Ϲ"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"S"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"Φ"})).unwrap();
        let err = s.create_agent(&json!({"name":"ϕ"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"F"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"क"})).unwrap();
        s.create_agent(&json!({"name":"का"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"ᲀ"})).unwrap();
        let err = s.create_agent(&json!({"name":"В"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"X"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"Ada"})).unwrap();
        let err = s.create_agent(&json!({"name":"¨Ada"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        let err = s.create_agent(&json!({"name":"\u{feff}Ada"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"A\u{feff}da"}), "operator").unwrap();

        s.update_settings(&json!({"assistant_name":"ᲆ"})).unwrap();
        let err = s.create_agent(&json!({"name":"ъ"}), "operator").unwrap_err();
        assert!(err.message.contains("can't share a name"));
        s.create_agent(&json!({"name":"ь"}), "operator").unwrap();

        let err = s.create_agent(&json!({"name":"\u{feff}"}), "operator").unwrap_err();
        assert_eq!(err.message, "Agent names must be 1–60 characters on one line");
        let sixty = "A".repeat(60);
        s.create_agent(&json!({"name":format!("{sixty}\u{feff}")}), "operator").unwrap();
        s.create_agent(&json!({"name":format!("{}\u{feff}A", "A".repeat(39))}), "operator").unwrap();
    }

    #[test]
    fn ordinary_agent_case_only_name_change_is_saved() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        let updated = s.update_agent("writer", &json!({"name":"writer"}), "operator").unwrap();
        assert_eq!(updated.name, "writer");
        assert_eq!(s.agent("writer").unwrap().name, "writer");
    }

    #[test]
    fn m5_pack_upgrade_preserves_operator_selected_attachments() {
        let (s, d) = test_store();
        let assistant = d.path().join("assistant");
        s.ensure_builtins("copilot", &assistant).unwrap();
        s.upsert_addon(NewAddon {
            id: "notes".into(), name: "Notes".into(), kind: "skills".into(), version: "1".into(),
            source: json!({"from":"folder"}), path: Some(d.path().join("notes").to_string_lossy().to_string()),
            contents: json!({"skills":["notes"]}),
        }, "operator").unwrap();
        s.attach_addon("notes", "writer", true, "operator").unwrap();
        s.attach_addon(ENGINEERING, "coder", false, "operator").unwrap();
        let general = s.addons().unwrap().into_iter().find(|addon|
            addon.builtin && addon.contents["embedded_pack"] == "general").unwrap();
        s.attach_addon(&general.id, "writer", true, "operator").unwrap();

        s.ensure_builtins("agency", &assistant).unwrap();

        let writer = s.agent("writer").unwrap();
        assert!(writer.addons.contains(&"notes".to_owned()));
        assert!(writer.addons.contains(&general.id));
        assert!(s.agent("coder").unwrap().addons.is_empty());
        let engineering = s.addon(ENGINEERING).unwrap();
        assert_eq!(engineering.version, "2");
        assert_eq!(engineering.contents["skills"], json!(["tech-design"]));
        assert_eq!(engineering.contents["blueprints"][0]["name"], "PR-Driven Delivery");
    }

    #[test]
    fn m5_general_builtin_does_not_claim_a_custom_library_id() {
        let (s, d) = test_store();
        let custom = s.upsert_addon(NewAddon {
            id: GENERAL.into(), name: "My General".into(), kind: "skills".into(), version: "custom".into(),
            source: json!({"from":"folder"}), path: Some(d.path().join("my-general").to_string_lossy().to_string()),
            contents: json!({"skills":["private-general"]}),
        }, "operator").unwrap();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        let unchanged = s.addon(GENERAL).unwrap();
        assert!(!unchanged.builtin);
        assert_eq!(unchanged.version, custom.version);
        assert_eq!(unchanged.contents, custom.contents);
        let builtin = s.addons().unwrap().into_iter().find(|addon|
            addon.builtin && addon.contents["embedded_pack"] == "general").unwrap();
        assert_ne!(builtin.id, GENERAL);
        assert_eq!(builtin.contents["skills"], json!(["clarify-scope", "knowledge-distillation"]));
        assert_eq!(s.addon(ENGINEERING).unwrap().contents["blueprints"][0]["definition"]["steps"][0]["extra_addons"],
            json!([builtin.id]));
    }

    #[test]
    fn m5_general_builtin_uses_a_free_deterministic_id_after_multiple_collisions() {
        let (s, d) = test_store();
        for id in [GENERAL, "krino-general-skills", "krino-general-skills-2"] {
            s.upsert_addon(NewAddon {
                id: id.into(), name: format!("Custom {id}"), kind: "skills".into(), version: "custom".into(),
                source: json!({"from":"folder"}), path: Some(d.path().join(id).to_string_lossy().to_string()),
                contents: json!({"skills":[id]}),
            }, "operator").unwrap();
        }

        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        let builtins: Vec<_> = s.addons().unwrap().into_iter().filter(|addon|
            addon.builtin && addon.contents["embedded_pack"] == "general").collect();
        assert_eq!(builtins.len(), 1);
        assert_eq!(builtins[0].id, "krino-general-skills-3");
        for id in [GENERAL, "krino-general-skills", "krino-general-skills-2"] {
            assert!(!s.addon(id).unwrap().builtin);
        }
    }

    #[test]
    fn follow_up_on_unclear_answers_defaults_on_and_saves_with_the_agent() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let a = s.create_agent(&json!({"name": "Desk Helper"}), "operator").unwrap();
        assert!(a.follow_up_on_unclear_answers);
        assert_eq!(a.to_json(0, 0)["follow_up_on_unclear_answers"], json!(true));
        let off = s.update_agent(&a.id, &json!({"follow_up_on_unclear_answers": false}), "operator").unwrap();
        assert!(!off.follow_up_on_unclear_answers);
        assert!(!s.agent(&a.id).unwrap().follow_up_on_unclear_answers);
        assert!(s.update_agent(&a.id, &json!({"follow_up_on_unclear_answers": true}), "operator").unwrap().follow_up_on_unclear_answers);
    }
}
