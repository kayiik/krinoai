//! First-class CLI and remote server runtimes (`runtimes` table).
//! Each runtime has a unique slug ID, a driver kind, driver-specific config (including optional
//! per-instance auth credentials, never echoed in public reads), per-runtime model tier mappings,
//! cached discovered models, and last probe status.
use super::*;
use std::collections::BTreeMap;

pub const RUNTIME_DRIVERS: [&str; 6] = [
    "copilot",
    "agency",
    "opencode-acp",
    "opencode-server",
    "custom-acp",
    "relay",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RuntimeModel {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub free: bool,
}

#[derive(Clone, Debug)]
pub struct RuntimeRow {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub config: Value,
    pub tiers: ModelTiers,
    pub models: Vec<RuntimeModel>,
    pub status: Value,
    pub builtin: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

const RUNTIME_COLS: &str = "id,name,driver,config,tiers,models,status,builtin,created_at,updated_at";

fn runtime_row(r: &rusqlite::Row) -> rusqlite::Result<RuntimeRow> {
    let config: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_else(|_| json!({}));
    let tiers: ModelTiers = serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default();
    let models: Vec<RuntimeModel> = serde_json::from_str(&r.get::<_, String>(5)?).unwrap_or_default();
    let status: Value = serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_else(|_| json!({}));
    Ok(RuntimeRow {
        id: r.get(0)?,
        name: r.get(1)?,
        driver: r.get(2)?,
        config,
        tiers,
        models,
        status,
        builtin: r.get::<_, i64>(7)? != 0,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

pub fn valid_runtime_slug(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
}

fn slugify_runtime(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        format!("rt-{}", random_alnum(6))
    } else {
        trimmed
    }
}

pub fn valid_server_url(url: &str) -> bool {
    let trimmed = url.trim_end_matches('/');
    if trimmed != url || url.is_empty() {
        return false;
    }
    for prefix in ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"] {
        if let Some(rest) = url.strip_prefix(prefix) {
            return rest.parse::<u16>().is_ok_and(|p| p != 0);
        }
    }
    if let Some(rest) = url.strip_prefix("https://") {
        let host = rest.split('/').next().unwrap_or("");
        return !host.is_empty()
            && host.len() <= 255
            && !rest.contains('@')
            && !rest.chars().any(|c| c.is_whitespace() || c.is_control());
    }
    false
}

fn clean_opt_str(v: Option<&Value>, max_len: usize) -> Result<Option<String>> {
    let Some(v) = v else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
    let s = v.as_str().ok_or_else(|| bad("Expected a text value"))?.trim();
    if s.is_empty() {
        return Ok(None);
    }
    if s.len() > max_len || s.contains('\0') {
        return Err(bad("Configuration value is too long or contains invalid characters"));
    }
    Ok(Some(s.to_owned()))
}

fn validate_env_name(name: &str) -> Result<()> {
    if name.is_empty()
        || name.len() > 128
        || !name.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        || name.bytes().next().is_some_and(|b| b.is_ascii_digit())
    {
        return Err(bad("Environment variable name must use uppercase letters, digits, and underscores (e.g. MY_OPENCODE_PASSWORD)"));
    }
    Ok(())
}

pub fn validate_runtime_config(driver: &str, raw: &Value, existing: Option<&Value>) -> Result<Value> {
    if !RUNTIME_DRIVERS.contains(&driver) {
        return Err(bad("Unknown runtime type. Use copilot, agency, opencode-acp, opencode-server, custom-acp or relay."));
    }
    let obj = raw
        .as_object()
        .ok_or_else(|| bad("Runtime config must be an object"))?;
    match driver {
        "copilot" | "agency" | "opencode-acp" => {
            let mut out = serde_json::Map::new();
            if let Some(exe) = clean_opt_str(obj.get("executable"), 1024)? {
                out.insert("executable".into(), json!(exe));
            }
            if driver == "opencode-acp" {
                if let Some(args) = obj.get("args").and_then(Value::as_array) {
                    let clean: Vec<String> = args
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty() && !s.contains('\0'))
                        .collect();
                    if !clean.is_empty() {
                        out.insert("args".into(), json!(clean));
                    }
                }
            }
            Ok(Value::Object(out))
        }
        "custom-acp" => {
            let exe = clean_opt_str(obj.get("executable"), 1024)?
                .ok_or_else(|| bad("Custom ACP runtime requires an executable path or command name"))?;
            let args: Vec<String> = match obj.get("args") {
                None | Some(Value::Null) => vec![],
                Some(Value::Array(arr)) => arr
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                    .collect(),
                Some(Value::String(text)) => text
                    .lines()
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.contains('\0'))
                    .map(str::to_owned)
                    .collect(),
                _ => return Err(bad("args must be a list of strings")),
            };
            let mut out = serde_json::Map::new();
            out.insert("executable".into(), json!(exe));
            out.insert("args".into(), json!(args));
            if let Some(env_obj) = obj.get("env").and_then(Value::as_object) {
                let mut clean_env = BTreeMap::new();
                for (k, v) in env_obj {
                    let k = k.trim();
                    if let Some(val) = v.as_str() {
                        if !k.is_empty() && !k.contains('\0') && !val.contains('\0') {
                            clean_env.insert(k.to_owned(), val.to_owned());
                        }
                    }
                }
                if !clean_env.is_empty() {
                    out.insert("env".into(), json!(clean_env));
                }
            }
            Ok(Value::Object(out))
        }
        "relay" => {
            // A relay runtime references a machine by id; the machine
            // carries the base URL and relay key. For local tests a
            // direct `url` (+ `secret`/`secret_env`) may be given
            // instead of a machine_id — never both a machine and a
            // direct URL that disagree: the direct URL wins only when
            // no machine_id is set.
            let mut out = serde_json::Map::new();
            if let Some(machine_id) = clean_opt_str(obj.get("machine_id"), 64)? {
                if !crate::relay::machines::valid_machine_slug(&machine_id) {
                    return Err(bad("machine_id must be a lowercase slug (a-z, 0-9, - or _)"));
                }
                out.insert("machine_id".into(), json!(machine_id));
            }
            if let Some(url) = clean_opt_str(obj.get("url"), 512)? {
                let url = url.trim_end_matches('/').to_owned();
                if !valid_server_url(&url) {
                    return Err(bad("Relay URL must be loopback http://127.0.0.1:<port> / http://localhost:<port> or remote https://<host>"));
                }
                out.insert("url".into(), json!(url));
            }
            if out.get("machine_id").is_none() && out.get("url").is_none() {
                return Err(bad("Relay runtime requires a machine_id (a registered relay machine) or a direct url"));
            }
            if let Some(enabled) = obj.get("worker_tools") {
                let enabled = enabled.as_bool().ok_or_else(|| bad("worker_tools must be a boolean"))?;
                out.insert("worker_tools".into(), json!(enabled));
            }
            if let Some(adapter) = obj.get("adapter") {
                if adapter != "opencode" || out.get("worker_tools") != Some(&Value::Bool(true)) {
                    return Err(bad("The opencode relay adapter requires worker_tools enabled"));
                }
                out.insert("adapter".into(), adapter.clone());
            }
            if let Some(cli) = clean_opt_str(obj.get("cli"), 1024)? {
                out.insert("cli".into(), json!(cli));
            } else if out.get("worker_tools") == Some(&Value::Bool(true)) {
                return Err(bad("Worker tools require a relay CLI configured for MCP"));
            }
            if let Some(wd) = clean_opt_str(obj.get("default_workdir"), 1024)? {
                out.insert("default_workdir".into(), json!(wd));
            }
            if let Some(env_name) = clean_opt_str(obj.get("secret_env"), 128)? {
                validate_env_name(&env_name)?;
                out.insert("secret_env".into(), json!(env_name));
            }
            let clear = obj.get("clear_secret").and_then(Value::as_bool).unwrap_or(false);
            if let Some(new_secret) = clean_opt_str(obj.get("secret"), 4096)? {
                if new_secret.chars().any(char::is_control) {
                    return Err(bad("Secret cannot contain control characters"));
                }
                if !new_secret.starts_with("krino_relay_") {
                    return Err(bad("A relay secret must be a krino_relay_... key minted on the relay host, never an operator token or operator MCP key"));
                }
                out.insert("secret".into(), json!(new_secret));
            } else if !clear {
                if let Some(prev) = existing.and_then(|e| e["secret"].as_str()).filter(|s| !s.is_empty()) {
                    out.insert("secret".into(), json!(prev));
                }
            }
            Ok(Value::Object(out))
        }
        "opencode-server" => {
            // Accept the server root or the v2-style root + "/api"; store
            // the normalized root so probe/turn paths append per version.
            let url = clean_opt_str(obj.get("url"), 512)?
                .map(|u| {
                    let u = u.trim_end_matches('/');
                    u.strip_suffix("/api").unwrap_or(u).trim_end_matches('/').to_owned()
                })
                .ok_or_else(|| bad("OpenCode Server requires a server URL"))?;
            if !valid_server_url(&url) {
                return Err(bad("Server URL must be loopback http://127.0.0.1:<port> / http://localhost:<port> or remote https://<host>"));
            }
            let auth_kind = obj
                .get("auth_kind")
                .and_then(Value::as_str)
                .unwrap_or("none")
                .trim();
            if !matches!(auth_kind, "none" | "basic" | "bearer") {
                return Err(bad("auth_kind must be none, basic or bearer"));
            }
            let mut out = serde_json::Map::new();
            out.insert("url".into(), json!(url));
            out.insert("auth_kind".into(), json!(auth_kind));
            if let Some(wd) = clean_opt_str(obj.get("default_workdir"), 1024)? {
                out.insert("default_workdir".into(), json!(wd));
            }
            if auth_kind != "none" {
                if auth_kind == "basic" {
                    let user = clean_opt_str(obj.get("username"), 128)?.unwrap_or_else(|| "opencode".into());
                    if user.contains(':') || !user.bytes().all(|b| b.is_ascii_graphic()) {
                        return Err(bad("Basic username contains invalid characters"));
                    }
                    out.insert("username".into(), json!(user));
                }
                if let Some(env_name) = clean_opt_str(obj.get("secret_env"), 128)? {
                    validate_env_name(&env_name)?;
                    out.insert("secret_env".into(), json!(env_name));
                }
                // Handle stored secret: new non-empty value replaces; omitted/null preserves prior
                // secret unless clear_secret=true or auth_kind switched to none.
                let clear = obj.get("clear_secret").and_then(Value::as_bool).unwrap_or(false);
                if let Some(new_secret) = clean_opt_str(obj.get("secret"), 4096)? {
                    if new_secret.chars().any(char::is_control) {
                        return Err(bad("Secret cannot contain control characters"));
                    }
                    out.insert("secret".into(), json!(new_secret));
                } else if !clear {
                    if let Some(prev) = existing.and_then(|e| e["secret"].as_str()).filter(|s| !s.is_empty()) {
                        out.insert("secret".into(), json!(prev));
                    }
                }
            }
            Ok(Value::Object(out))
        }
        _ => unreachable!(),
    }
}

fn validate_tiers(raw: Option<&Value>) -> Result<ModelTiers> {
    let Some(v) = raw else { return Ok(ModelTiers::default()) };
    if v.is_null() {
        return Ok(ModelTiers::default());
    }
    let tiers: ModelTiers = serde_json::from_value(v.clone())
        .map_err(|_| bad("tiers must be an object mapping tier slugs to literal model IDs"))?;
    tiers.validate()?;
    Ok(tiers)
}

impl RuntimeRow {
    pub fn worker_tools(&self) -> bool {
        match self.driver.as_str() {
            "relay" => self.config["worker_tools"] == true,
            "copilot" | "agency" | "opencode-acp" | "custom-acp" => true,
            _ => false,
        }
    }

    pub fn require_worker_tools(&self) -> Result<()> {
        if !self.worker_tools() {
            return Err(conflict("WORKER_TOOLS_REQUIRED", format!(
                "{} is dispatch-only. Choose a local worker runtime or a Krino Relay with worker tools enabled.", self.name
            )));
        }
        Ok(())
    }

    /// Static OpenCode relay prerequisites; this does not connect to the CLI or the relay.
    pub fn check_opencode_relay_assignment(&self, workdir: Option<&str>, model: Option<&str>) -> Result<()> {
        if self.driver == "relay" && self.config["adapter"] == "opencode" {
            if !self.worker_tools() {
                return Err(bad("The OpenCode relay adapter needs worker tools enabled"));
            }
            if workdir.is_none() {
                return Err(bad("The OpenCode relay adapter needs a remote folder"));
            }
            if model.is_none_or(|m| !m.contains('/')) {
                return Err(bad("The OpenCode relay adapter needs a provider/model selection"));
            }
        }
        Ok(())
    }

    pub fn capabilities(&self) -> Value {
        let mut caps = crate::runner::runtime::driver_capabilities(&self.driver);
        caps["worker_tools"] = json!(self.worker_tools());
        caps["dispatch_only"] = json!(!self.worker_tools());
        if self.driver == "relay" && self.config["adapter"] == "opencode" {
            caps["live_steering"] = json!(false);
        }
        caps
    }

    /// Public JSON for API and UI: strips raw stored `secret` and exposes `has_secret: bool`.
    pub fn to_public_json(&self) -> Value {
        let mut cfg = self.config.clone();
        let has_secret = cfg
            .as_object_mut()
            .and_then(|o| o.remove("secret"))
            .and_then(|v| v.as_str().map(|s| !s.is_empty()))
            .unwrap_or(false);
        if let Some(obj) = cfg.as_object_mut() {
            if self.driver == "opencode-server" || self.driver == "relay" {
                obj.insert("has_secret".into(), json!(has_secret));
            }
        }
        json!({
            "id": self.id,
            "name": self.name,
            "driver": self.driver,
            "config": cfg,
            "tiers": self.tiers,
            "models": self.models,
            "status": self.status,
            "capabilities": self.capabilities(),
            "builtin": self.builtin,
            "created_at": rfc3339(self.created_at),
            "updated_at": rfc3339(self.updated_at),
        })
    }
}

pub fn runtime_driver_specs() -> Value {
    json!([
        {
            "driver": "opencode-server",
            "label": "OpenCode Server",
            "description": "Dispatch-only. Send prompts to OpenCode Server and collect results. Use Krino Relay for in-session worker tools.",
            "capabilities": crate::runner::runtime::driver_capabilities("opencode-server"),
        },
        {
            "driver": "relay",
            "label": "Krino Relay",
            "description": "Run a remote CLI with optional session-scoped Krino worker tools. Pair the machine first.",
            "capabilities": crate::runner::runtime::driver_capabilities("relay"),
        },
        {
            "driver": "opencode-acp",
            "label": "OpenCode (local ACP)",
            "description": "Run a local opencode binary via ACP with Krino-isolated config and live steering.",
            "capabilities": crate::runner::runtime::driver_capabilities("opencode-acp"),
        },
        {
            "driver": "custom-acp",
            "label": "Custom ACP CLI",
            "description": "Run any local agentic CLI speaking the Agent Client Protocol over stdio.",
            "capabilities": crate::runner::runtime::driver_capabilities("custom-acp"),
        },
        {
            "driver": "copilot",
            "label": "GitHub Copilot CLI",
            "description": "Run local GitHub Copilot CLI sessions with native profiles and MCP.",
            "capabilities": crate::runner::runtime::driver_capabilities("copilot"),
        },
        {
            "driver": "agency",
            "label": "Agency",
            "description": "Run local Copilot sessions launched through Agency.",
            "capabilities": crate::runner::runtime::driver_capabilities("agency"),
        },
    ])
}

impl Store {
    /// Test-only seeding of the two historical built-in runtimes. Production desks create
    /// runtimes during onboarding; nothing re-creates rows behind the operator's back.
    #[cfg(test)]
    pub(crate) fn seed_builtin_runtimes_in(c: &Connection) -> Result<()> {
        let now = now_ms();
        for (id, name, driver) in [
            ("copilot", "GitHub Copilot CLI", "copilot"),
            ("agency", "Agency", "agency"),
        ] {
            c.execute(
                "INSERT OR IGNORE INTO runtimes(id,name,driver,config,tiers,models,status,builtin,created_at,updated_at)
                 VALUES(?1,?2,?3,'{}','{}','[]','{}',1,?4,?4)",
                params![id, name, driver, now],
            )?;
        }
        Ok(())
    }

    pub fn runtimes(&self) -> Result<Vec<RuntimeRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {RUNTIME_COLS} FROM runtimes ORDER BY builtin DESC, name COLLATE NOCASE"
        ))?;
        let rows = st
            .query_map([], runtime_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn runtimes_json(&self) -> Result<Vec<Value>> {
        Ok(self.runtimes()?.iter().map(RuntimeRow::to_public_json).collect())
    }

    /// Only the display fields needed for the Settings paired-machine picker.
    /// No credential, URL, TLS certificate or fingerprint is read for this list.
    pub fn runtime_machine_choices(&self) -> Result<Vec<Value>> {
        let db = self.db();
        let mut st = db.prepare("SELECT id,name FROM machines ORDER BY name COLLATE NOCASE,id")?;
        let rows = st.query_map([], |r| Ok(json!({
            "id": r.get::<_, String>(0)?,
            "name": r.get::<_, String>(1)?,
        })))?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub(crate) fn runtime_in(c: &Connection, id: &str) -> Result<RuntimeRow> {
        c.query_row(
            &format!("SELECT {RUNTIME_COLS} FROM runtimes WHERE id=?1"),
            [id],
            runtime_row,
        )
        .optional()?
        .ok_or_else(|| not_found(format!("No runtime {id}")))
    }

    pub fn runtime(&self, id: &str) -> Result<RuntimeRow> {
        Self::runtime_in(&self.db(), id)
    }

    /// Resolve the runtime a run will launch. A row that no longer exists is a configuration
    /// error the operator can fix; there is deliberately no fallback to a built-in driver (I-4),
    /// because a silent fallback runs work on a CLI the operator did not choose.
    pub fn launch_runtime(&self, id: &str) -> Result<RuntimeRow> {
        self.runtime(id).map_err(|e| {
            if e.code != "NOT_FOUND" {
                return e;
            }
            Error::new(
                409,
                "RUNTIME_MISSING",
                format!("Runtime \"{id}\" no longer exists. Pick another runtime in Settings → Runtimes, then choose it for this agent, mission or routine."),
            )
        })
    }

    /// Resolve a runtime by ID, falling back to synthesizing an ephemeral default for built-in
    /// driver names. Tests that skip `ensure_builtins` use this; production resolves through
    /// [`Store::launch_runtime`], which never substitutes a different CLI.
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn runtime_or_builtin(&self, id: &str) -> Result<RuntimeRow> {
        if let Ok(rt) = self.runtime(id) {
            return Ok(rt);
        }
        if RUNTIME_DRIVERS.contains(&id) {
            return Ok(RuntimeRow {
                id: id.to_owned(),
                name: id.to_owned(),
                driver: id.to_owned(),
                config: json!({}),
                tiers: ModelTiers::default(),
                models: vec![],
                status: json!({}),
                builtin: matches!(id, "copilot" | "agency"),
                created_at: 0,
                updated_at: 0,
            });
        }
        Err(not_found(format!("No runtime {id}")))
    }

    #[cfg(test)]
    pub(crate) fn runtime_tiers_in(c: &Connection, id: &str) -> Option<ModelTiers> {
        c.query_row("SELECT tiers FROM runtimes WHERE id=?1", [id], |r| r.get::<_, String>(0))
            .optional()
            .ok()
            .flatten()
            .and_then(|s| serde_json::from_str::<ModelTiers>(&s).ok())
    }

    pub(crate) fn create_runtime_in(c: &Connection, body: &Value, actor: &str) -> Result<String> {
        let name = req_str(body, "name")?;
        if name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
            return Err(bad("Runtime name must be 1-80 printable characters"));
        }
        let driver = req_str(body, "driver")?;
        let config = validate_runtime_config(driver, body.get("config").unwrap_or(&json!({})), None)?;
        let tiers = validate_tiers(body.get("tiers"))?;
        let now = now_ms();
        let base = slugify_runtime(name);
        let mut candidate = base.clone();
        let mut n = 2usize;
        while c.query_row("SELECT EXISTS(SELECT 1 FROM runtimes WHERE id=?1)", [&candidate], |r| r.get::<_, bool>(0))? {
            candidate = format!("{base}-{n}");
            n += 1;
        }
        c.execute(
            "INSERT INTO runtimes(id,name,driver,config,tiers,models,status,builtin,created_at,updated_at)
             VALUES(?1,?2,?3,?4,?5,'[]','{}',0,?6,?6)",
            params![
                candidate,
                name,
                driver,
                config.to_string(),
                serde_json::to_string(&tiers)?,
                now
            ],
        )
        .map_err(|_| conflict("RUNTIME_EXISTS", format!("A runtime named \"{name}\" already exists")))?;
        Self::audit_in(c, actor, "runtime.create", &candidate, &format!("{driver} ({name})"))?;
        Ok(candidate)
    }

    pub fn create_runtime(&self, body: &Value, actor: &str) -> Result<RuntimeRow> {
        let id = self.tx(|c| Self::create_runtime_in(c, body, actor))?;
        self.notify();
        self.runtime(&id)
    }

    pub fn update_runtime(&self, id: &str, body: &Value, actor: &str) -> Result<RuntimeRow> {
        let existing = self.runtime(id)?;
        let name = match body.get("name") {
            Some(v) if !v.is_null() => {
                let n = v.as_str().map(str::trim).filter(|s| !s.is_empty()).ok_or_else(|| bad("Runtime name cannot be empty"))?;
                if n.chars().count() > 80 || n.chars().any(|c| c.is_control()) {
                    return Err(bad("Runtime name must be 1-80 printable characters"));
                }
                n.to_owned()
            }
            _ => existing.name.clone(),
        };
        let config = match body.get("config") {
            Some(raw) => validate_runtime_config(&existing.driver, raw, Some(&existing.config))?,
            None => existing.config.clone(),
        };
        let tiers = match body.get("tiers") {
            Some(_) => validate_tiers(body.get("tiers"))?,
            None => existing.tiers.clone(),
        };
        let now = now_ms();
        self.tx(|c| {
            c.execute(
                "UPDATE runtimes SET name=?2, config=?3, tiers=?4, updated_at=?5,
                 status=CASE WHEN config<>?3 THEN '{}' ELSE status END,
                 models=CASE WHEN config<>?3 THEN '[]' ELSE models END WHERE id=?1",
                params![id, name, config.to_string(), serde_json::to_string(&tiers)?, now],
            )
            .map_err(|_| conflict("RUNTIME_EXISTS", format!("A runtime named \"{name}\" already exists")))?;
            Self::audit_in(c, actor, "runtime.update", id, &name)?;
            Ok(())
        })?;
        self.notify();
        self.runtime(id)
    }

    pub fn save_runtime_discovery(&self, probed: &RuntimeRow, status: &Value, models: Option<&[RuntimeModel]>) -> Result<RuntimeRow> {
        let now = now_ms();
        let mut status = status.clone();
        status["checked_at"] = json!(rfc3339(now));
        self.tx(|c| {
            // A Test call can finish after the operator changes its target.
            // Never record the result against a configuration it didn't test.
            let current = Self::runtime_in(c, &probed.id)?;
            if current.config != probed.config {
                return Err(conflict("RUNTIME_CHANGED", "CLI settings changed during the test. Test the new settings."));
            }
            if let Some(list) = models {
                c.execute(
                    "UPDATE runtimes SET status=?2, models=?3, updated_at=?4 WHERE id=?1",
                    params![probed.id, status.to_string(), serde_json::to_string(list)?, now],
                )?;
            } else {
                c.execute(
                    "UPDATE runtimes SET status=?2, updated_at=?3 WHERE id=?1",
                    params![probed.id, status.to_string(), now],
                )?;
            }
            Self::runtime_in(c, &probed.id)
        }).map(|updated| {
            self.notify();
            updated
        })
    }

    /// Remove a runtime. Agents (and the default CLI) that still point at it must be moved in the
    /// same transaction with `reassign = Some(<existing runtime id>)`; the refusal names the
    /// agents so the operator can decide where they go.
    pub fn delete_runtime(&self, id: &str, actor: &str, reassign: Option<&str>) -> Result<()> {
        let rt = self.runtime(id)?;
        let reassign = reassign.map(str::trim).filter(|s| !s.is_empty());
        self.tx(|c| {
            let mut statement = c.prepare("SELECT name FROM agents WHERE tool=?1 ORDER BY id")?;
            let agents: Vec<String> = statement
                .query_map([id], |r| r.get::<_, String>(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut settings = Self::settings_in(c)?;
            let is_default = settings.default_tool == id;
            // Tier overrides are keyed by instance id. They disappear with the instance (or move
            // with the agents when the operator picks a target).
            let moved_tiers = settings.runtime_tiers.remove(id);
            let mut settings_changed = moved_tiers.is_some();
            if let Some(target) = reassign {
                if target == id {
                    return Err(bad("Pick a different runtime to move the agents to"));
                }
                Self::runtime_in(c, target)?;
                if !agents.is_empty() {
                    c.execute("UPDATE agents SET tool=?2, updated_at=?3 WHERE tool=?1", params![id, target, now_ms()])?;
                    Self::audit_in(c, actor, "runtime.reassign", id, &format!("{target}: {}", agents.join(", ")))?;
                }
                if is_default {
                    settings.default_tool = target.to_owned();
                    settings_changed = true;
                }
                if let Some(tiers) = moved_tiers {
                    settings.runtime_tiers.entry(target.to_owned()).or_insert(tiers);
                }
            } else if !agents.is_empty() {
                return Err(conflict(
                    "RUNTIME_IN_USE",
                    format!(
                        "Runtime \"{}\" is still used by {}. Retry with ?reassign=<runtime-id> to move them, or switch those agents in Settings → Runtimes first.",
                        rt.name,
                        agents.join(", ")
                    ),
                ));
            } else if is_default {
                return Err(conflict(
                    "RUNTIME_IN_USE",
                    format!("Runtime \"{}\" is the default CLI in Settings → Defaults. Pick another default first.", rt.name),
                ));
            }
            c.execute("DELETE FROM runtimes WHERE id=?1", [id])?;
            if settings_changed {
                Self::set_meta_in(c, "settings", &serde_json::to_string(&settings)?)?;
            }
            Self::audit_in(c, actor, "runtime.delete", id, &rt.name)?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_machine_target_edit_invalidates_old_probe_and_rejects_in_flight_results() {
        let (s, _d) = test_store();
        let rt = s.create_runtime(&json!({"name":"Worker CLI", "driver":"relay",
            "config":{"machine_id":"worker-a", "cli":"opencode", "worker_tools":true}}), "operator").unwrap();
        let checked = s.save_runtime_discovery(&rt, &json!({"ok":true, "note":"A answered"}), None).unwrap();
        assert_eq!(checked.status["ok"], true);
        assert!(checked.status["checked_at"].as_str().is_some());
        let renamed = s.update_runtime(&rt.id, &json!({"name":"Worker CLI renamed"}), "operator").unwrap();
        assert_eq!(renamed.status, checked.status);

        let switched = s.update_runtime(&rt.id, &json!({"config":{
            "machine_id":"worker-b", "cli":"opencode", "worker_tools":true}}), "operator").unwrap();
        assert_eq!(switched.config["machine_id"], "worker-b");
        assert_eq!(switched.status, json!({}));
        assert!(switched.models.is_empty());
        let stale = s.save_runtime_discovery(&checked, &json!({"ok":true}), None).unwrap_err();
        assert_eq!(stale.code, "RUNTIME_CHANGED");
        assert_eq!(s.runtime(&rt.id).unwrap().status, json!({}));
        let failed = s.save_runtime_discovery(&switched, &json!({"ok":false,"error":"Unavailable"}), None).unwrap();
        assert_eq!(failed.status["ok"], false);
        assert!(failed.status["checked_at"].as_str().is_some());
        assert_eq!(s.runtime(&rt.id).unwrap().status, failed.status);
    }

    #[test]
    fn multiple_opencode_servers_keep_independent_secrets_and_tiers() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let r1 = s
            .create_runtime(
                &json!({
                    "name": "Podman Local",
                    "driver": "opencode-server",
                    "config": {"url": "http://127.0.0.1:4096", "default_workdir": "/workspace", "auth_kind": "basic", "username": "opencode", "secret": "pw-one"},
                    "tiers": {"fast": "opencode/big-pickle", "frontier": "opencode/deepseek-v4.1-flash-free"}
                }),
                "operator",
            )
            .unwrap();
        let r2 = s
            .create_runtime(
                &json!({
                    "name": "Remote GPU Box",
                    "driver": "opencode-server",
                    "config": {"url": "https://gpu.example.com:4096", "default_workdir": "/srv/code", "auth_kind": "bearer", "secret_env": "GPU_BOX_TOKEN"},
                    "tiers": {"fast": "openai/gpt-5-mini", "frontier": "anthropic/claude-opus-4"}
                }),
                "operator",
            )
            .unwrap();
        assert_eq!(r1.id, "podman-local");
        assert_eq!(r2.id, "remote-gpu-box");

        // Secret is redacted from public JSON, preserved on non-secret edit, and cleared on request.
        let pub1 = r1.to_public_json();
        assert!(pub1["config"].get("secret").is_none());
        assert_eq!(pub1["config"]["has_secret"], true);

        let updated = s
            .update_runtime(&r1.id, &json!({"config": {"url": "http://127.0.0.1:4096", "auth_kind": "basic", "username": "opencode"}}), "operator")
            .unwrap();
        assert_eq!(updated.config["secret"], "pw-one");

        // A v2-style /api-suffixed URL is accepted and stored as the root.
        let r3 = s
            .create_runtime(
                &json!({"name": "V2 Box", "driver": "opencode-server", "config": {"url": "https://v2.example.com/api/", "auth_kind": "basic", "username": "opencode", "secret": "pw-three"}}),
                "operator",
            )
            .unwrap();
        assert_eq!(r3.config["url"], "https://v2.example.com");
        let r4 = s
            .create_runtime(
                &json!({"name": "V2 Local", "driver": "opencode-server", "config": {"url": "http://127.0.0.1:4097/api", "auth_kind": "none"}}),
                "operator",
            )
            .unwrap();
        assert_eq!(r4.config["url"], "http://127.0.0.1:4097");

        // Plain HTTP to non-loopback is still refused.
        assert!(s
            .create_runtime(
                &json!({"name": "Bad Remote", "driver": "opencode-server", "config": {"url": "http://remote.invalid:4096"}}),
                "operator"
            )
            .is_err());

        // Per-runtime tiers resolve independently.
        let settings = s.settings().unwrap();
        assert_eq!(
            s.resolve_model_for_runtime(Some("tier:fast"), None, &settings, &r1.id).unwrap().as_deref(),
            Some("opencode/big-pickle")
        );
        assert_eq!(
            s.resolve_model_for_runtime(Some("tier:fast"), None, &settings, &r2.id).unwrap().as_deref(),
            Some("openai/gpt-5-mini")
        );

        // Deleting a runtime in use by an active agent is refused.
        let _ag = s
            .create_agent(&json!({"name": "GPU Coder", "role": "Builds", "tool": r2.id}), "operator")
            .unwrap();
        assert_eq!(s.delete_runtime(&r2.id, "operator", None).unwrap_err().code, "RUNTIME_IN_USE");
        s.delete_runtime(&r1.id, "operator", None).unwrap();
    }

    #[test]
    fn launch_runtime_resolves_instances_and_refuses_missing_rows() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let rt = s
            .create_runtime(&json!({"name": "Copilot Work", "driver": "copilot"}), "operator")
            .unwrap();
        let row = s.launch_runtime(&rt.id).unwrap();
        assert_eq!((row.id.as_str(), row.driver.as_str()), ("copilot-work", "copilot"));
        // Seeded ids keep resolving exactly as before.
        assert_eq!(s.launch_runtime("copilot").unwrap().driver, "copilot");
        // A missing row is an actionable error, not a reason to run another CLI.
        let missing = s.launch_runtime("ghost").unwrap_err();
        assert_eq!(missing.code, "RUNTIME_MISSING");
        assert!(missing.message.contains("ghost"));
    }
}
