//! Marketplace v1: an opt-in catalogue of pre-built templates that already
//! exist in this repo — starter agents, workflow blueprints, embedded skills
//! and the two builtin packs.
//!
//! The catalogue is LOCAL and embedded at compile time
//! (`packs/marketplace.json`, `include_str!`, the same pattern as the
//! embedded skills and blueprints). There is no remote fetch and no
//! catalogue signing in v1; those, plus a Connection-backed catalogue and
//! relay distribution, are v2 work and are recorded as remaining in the
//! module docs and in the API responses that reject them.
//!
//! Activation is explicit, reversible and side-effect minimal:
//! - Default activate (no body targets) installs the item into the library
//!   only (skill / add-on / pack kinds) and marks it active. It creates no
//!   agent, attaches to no agent and creates no workflow.
//! - `attach_to_agent_ids` attaches the installed add-on to exactly those
//!   agents, and only those.
//! - `create_agent: {name}` creates exactly one agent from the starter
//!   template. Permissions are capped at `guarded` by default; an explicit
//!   `permissions` in the `create_agent` body may override that (the
//!   operator asked for it by name), and `autopilot` is never a catalogue
//!   default.
//! - `create_workflow: {name}` (or a bare name string) creates exactly one
//!   workflow row by copying the blueprint. Existing workflows and runs
//!   are never mutated.
//! - A `task-template` is a workflow blueprint whose definition is a single
//!   task step — not a new entity. Activating one with `create_workflow`
//!   copies that one-step workflow.
//! - Deactivate sets status `inactive` and detaches the add-on from all
//!   agents. It leaves copied workflows and created agents untouched: they
//!   are independent rows, and deleting them would rewrite history. The
//!   library files stay. Re-activate does NOT re-attach automatically;
//!   attach targets must be given again.
//! - Remove deletes the marketplace row and the library row/files, reusing
//!   the existing remove guard (builtins refused, 409 ADDON_IN_USE while a
//!   session runs).
//! - `relay-pack` items are reserved: activation is rejected with 501
//!   naming that relay distribution is not yet supported.

use crate::{
    addons,
    store::*,
    util::*,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The embedded catalogue, compiled in like the embedded skills.
const CATALOGUE_JSON: &str = include_str!("../packs/marketplace.json");

/// Catalogue kinds. `relay-pack` is reserved and rejected on activation.
pub const MARKETPLACE_KINDS: [&str; 6] =
    ["agent", "workflow", "task-template", "skill", "pack", "relay-pack"];

/// The only permission levels a catalogue item may declare. `autopilot` is
/// never a marketplace default.
const MARKETPLACE_PERMISSIONS: [&str; 2] = ["guarded", "read-only"];

/// Connection kinds a catalogue item may declare it needs. v1 only knows
/// GitHub; anything else is a catalogue error, not a runtime surprise.
const KNOWN_CONNECTIONS: [&str; 1] = ["github"];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketplaceSource {
    pub from: String,
    pub catalogue: String,
    #[serde(rename = "ref")]
    pub ref_: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketplaceRequires {
    #[serde(default = "default_guarded")]
    pub permissions: String,
    #[serde(default)]
    pub host_tools: Vec<String>,
    #[serde(default)]
    pub mcp_servers: Value,
    #[serde(default)]
    pub allowed_urls: Vec<String>,
    #[serde(default)]
    pub connections: Vec<String>,
    #[serde(default)]
    pub runtimes: Vec<String>,
}

fn default_guarded() -> String {
    "guarded".to_string()
}

impl Default for MarketplaceRequires {
    fn default() -> Self {
        Self {
            permissions: "guarded".into(),
            host_tools: vec![],
            mcp_servers: json!({}),
            allowed_urls: vec![],
            connections: vec![],
            runtimes: vec![],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MarketplaceItem {
    pub kind: String,
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub source: MarketplaceSource,
    #[serde(default)]
    pub requires: MarketplaceRequires,
    #[serde(default)]
    pub contents: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Catalogue {
    version: String,
    #[serde(default)]
    catalogue: String,
    #[serde(default)]
    items: Vec<MarketplaceItem>,
}

/// The parsed embedded catalogue. Panics only if the shipped file is
/// invalid, which the catalogue test also guards.
pub fn catalogue() -> Result<Vec<MarketplaceItem>> {
    let parsed: Catalogue = serde_json::from_str(CATALOGUE_JSON)
        .map_err(|e| internal(format!("Embedded marketplace catalogue is invalid: {e}")))?;
    Ok(parsed.items)
}

pub fn catalogue_item(id: &str) -> Result<MarketplaceItem> {
    catalogue()?
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| not_found(format!("No marketplace item {id}")))
}

/// Validate a catalogue item's declared requirements before anything is
/// installed: closed permission set, closed host-tool enum, http(s)-only
/// URLs, known connection kinds, and an object-shaped MCP declaration.
pub fn validate_requires(item: &MarketplaceItem) -> Result<()> {
    let req = &item.requires;
    if !MARKETPLACE_PERMISSIONS.contains(&req.permissions.as_str()) {
        return Err(bad(format!(
            "Marketplace item {} declares permissions {:?}, which is not a marketplace default (guarded or read-only)",
            item.id, req.permissions
        )));
    }
    for tool in &req.host_tools {
        if !HOST_TOOLS.contains(&tool.as_str()) {
            return Err(bad(format!(
                "Marketplace item {} declares unknown host tool {tool}",
                item.id
            )));
        }
    }
    for url in &req.allowed_urls {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(bad(format!(
                "Marketplace item {} declares a non-http(s) allowed URL {url}",
                item.id
            )));
        }
    }
    for connection in &req.connections {
        if !KNOWN_CONNECTIONS.contains(&connection.as_str()) {
            return Err(bad(format!(
                "Marketplace item {} declares unknown connection kind {connection}",
                item.id
            )));
        }
    }
    if !req.mcp_servers.is_null() && !req.mcp_servers.is_object() {
        return Err(bad(format!(
            "Marketplace item {} declares mcp_servers that are not an object",
            item.id
        )));
    }
    Ok(())
}

fn marketplace_source(item: &MarketplaceItem) -> Value {
    json!({"from": "marketplace", "catalogue": item.source.catalogue, "ref": item.source.ref_})
}

/// The blueprint definition for a workflow / task-template catalogue item.
fn blueprint_definition(store: &Store, item: &MarketplaceItem) -> Result<Value> {
    match item.contents["blueprint"].as_str() {
        Some("health-check") => Ok(health_blueprint()?["definition"].clone()),
        Some("pr-driven-delivery") => {
            let general_id = store
                .addon(GENERAL)
                .map(|a| a.id)
                .unwrap_or_else(|_| GENERAL.to_string());
            Ok(pr_driven_delivery_blueprint(&general_id)?["definition"].clone())
        }
        Some("clarify-scope-task") => item.contents["definition"]
            .as_object()
            .map(|_| item.contents["definition"].clone())
            .ok_or_else(|| bad(format!("Marketplace item {} has no task-template definition", item.id))),
        Some(other) => Err(bad(format!(
            "Marketplace item {} names unknown blueprint {other}",
            item.id
        ))),
        None => Err(bad(format!(
            "Marketplace item {} has no blueprint",
            item.id
        ))),
    }
}

fn item_json(item: &MarketplaceItem, row: Option<&MarketplaceItemRow>) -> Result<Value> {
    let mut value = serde_json::to_value(item).map_err(|e| internal(format!("{e}")))?;
    let (status, addon_id, agent_id, workflow_id) = match row {
        Some(row) => (
            row.status.clone(),
            row.addon_id.clone(),
            row.agent_id.clone(),
            row.workflow_id.clone(),
        ),
        None => ("not_installed".to_string(), None, None, None),
    };
    value["status"] = json!(status);
    value["addon_id"] = json!(addon_id);
    value["agent_id"] = json!(agent_id);
    value["workflow_id"] = json!(workflow_id);
    Ok(value)
}

/// GET /api/marketplace: every catalogue item with its installed/active state.
pub fn list(store: &Store) -> Result<Value> {
    let rows = store.marketplace_items()?;
    let items = catalogue()?
        .iter()
        .map(|item| item_json(item, rows.iter().find(|r| r.item_id == item.id)))
        .collect::<Result<Vec<_>>>()?;
    Ok(json!({"items": items, "catalogue": "embedded"}))
}

fn workflow_name(body: &Value) -> Result<String> {
    match &body["create_workflow"] {
        Value::String(name) => Ok(name.trim().to_owned()),
        Value::Object(_) => Ok(body["create_workflow"]["name"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_owned()),
        _ => Err(bad("create_workflow must be a name or {name}")),
    }
}

/// POST /api/marketplace/{id}/activate. See the module docs for the
/// exact side effects: library-only by default, nothing else unless the
/// body explicitly asks for it.
pub fn activate(store: &Store, id: &str, body: &Value, actor: &str) -> Result<Value> {
    let item = catalogue_item(id)?;
    if item.kind == "relay-pack" {
        return Err(Error::new(
            501,
            "NOT_SUPPORTED",
            "Relay-pack distribution is not yet supported: install and key the krino-relay binary manually. Marketplace distribution of the relay is remaining v2 work.",
        ));
    }
    if !MARKETPLACE_KINDS.contains(&item.kind.as_str()) {
        return Err(bad(format!("Marketplace item {} has unknown kind {}", item.id, item.kind)));
    }
    validate_requires(&item)?;
    let existing = store.marketplace_item(&item.id)?;
    let now = now_ms();
    let mut addon_id: Option<String> = existing.as_ref().and_then(|r| r.addon_id.clone());
    let mut agent_id: Option<String> = existing.as_ref().and_then(|r| r.agent_id.clone());
    let mut workflow_id: Option<String> = existing.as_ref().and_then(|r| r.workflow_id.clone());

    match item.kind.as_str() {
        "skill" => {
            let skill = item.contents["skill"]
                .as_str()
                .ok_or_else(|| bad(format!("Marketplace item {} names no skill", item.id)))?
                .to_owned();
            if !addons::embedded_skill_names(true, true).contains(&skill.as_str()) {
                return Err(not_found(format!(
                    "Marketplace skill {skill} is not compiled into this build"
                )));
            }
            let source = marketplace_source(&item);
            // Re-importing from a different source under the same id is
            // 409 ADDON_SOURCE_CONFLICT, via upsert_addon.
            let addon = store.upsert_addon(
                NewAddon {
                    id: skill.clone(),
                    name: item.name.clone(),
                    kind: "skills".into(),
                    version: item.version.clone(),
                    source,
                    path: None,
                    contents: json!({"skills": [skill], "description": item.description}),
                },
                actor,
            )?;
            addon_id = Some(addon.id);
        }
        "pack" => {
            let pack = item.contents["pack"]
                .as_str()
                .ok_or_else(|| bad(format!("Marketplace item {} names no pack", item.id)))?
                .to_owned();
            let skills: Vec<String> = item.contents["skills"]
                .as_array()
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                .unwrap_or_default();
            // The builtin packs already live in the library. Re-upserting
            // a builtin id would trip the ADDON_BUILTIN guard, so an
            // existing builtin pack is just marked active; a non-builtin
            // row under the same id still goes through the source-conflict
            // check in upsert_addon.
            match store.addon(&pack) {
                Ok(found) if found.builtin => {
                    addon_id = Some(found.id);
                }
                _ => {
                    let addon = store.upsert_addon(
                        NewAddon {
                            id: pack.clone(),
                            name: item.name.clone(),
                            kind: "pack".into(),
                            version: item.version.clone(),
                            source: marketplace_source(&item),
                            path: None,
                            contents: json!({"skills": skills, "description": item.description, "embedded_pack": pack}),
                        },
                        actor,
                    )?;
                    addon_id = Some(addon.id);
                }
            }
        }
        "agent" => {
            if body.get("create_agent").is_some_and(|v| !v.is_null()) {
                let template = item.contents["template"]
                    .as_str()
                    .ok_or_else(|| bad(format!("Marketplace item {} names no agent template", item.id)))?
                    .to_owned();
                let (default_name, _, _, default_permissions) =
                    Store::starter_template(&template).ok_or_else(|| {
                        not_found(format!("Unknown starter template {template}"))
                    })?;
                let requested = body["create_agent"]["permissions"].as_str();
                // Permissions are capped at guarded by default. An explicit
                // permissions value in the activate body is the operator
                // overriding that cap by name; anything else (including a
                // bogus value) is rejected by check_permissions.
                let permissions = match requested {
                    Some(p) => {
                        check_permissions(p)?;
                        p.to_owned()
                    }
                    None if default_permissions == "autopilot" => "guarded".to_owned(),
                    None => default_permissions.to_owned(),
                };
                let name = body["create_agent"]["name"]
                    .as_str()
                    .map(str::trim)
                    .filter(|n| !n.is_empty())
                    .unwrap_or(default_name)
                    .to_owned();
                let addons: Vec<String> = item.contents["addons"]
                    .as_array()
                    .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect())
                    .unwrap_or_default();
                let agent = store.seed_starter(
                    &StarterSpec {
                        template,
                        name: Some(name),
                        role: None,
                        instructions: None,
                        runtime: store.settings()?.default_tool,
                        model: None,
                        permissions: Some(permissions),
                        addons,
                    },
                    actor,
                )?;
                agent_id = Some(agent.id);
            }
        }
        "workflow" | "task-template" => {
            if body.get("create_workflow").is_some_and(|v| !v.is_null()) {
                let name = workflow_name(body)?;
                if name.is_empty() {
                    return Err(bad("create_workflow needs a name"));
                }
                let definition = blueprint_definition(store, &item)?;
                let row = store.create_workflow(
                    &json!({"name": name, "description": item.description, "definition": definition}),
                    now,
                )?;
                workflow_id = Some(row.id);
            }
        }
        _ => return Err(bad(format!("Marketplace kind {} cannot be activated", item.kind))),
    }

    // Attach only to agents the operator named explicitly. A default
    // activate attaches to nobody.
    if let Some(addon) = &addon_id {
        if let Some(targets) = body.get("attach_to_agent_ids").and_then(Value::as_array) {
            for target in targets {
                let agent = target.as_str().ok_or_else(|| bad("attach_to_agent_ids must be agent ids"))?;
                store.attach_addon(addon, agent, true, actor)?;
            }
        }
    }

    store.upsert_marketplace_item(&MarketplaceItemRow {
        item_id: item.id.clone(),
        catalogue: item.source.catalogue.clone(),
        version: item.version.clone(),
        status: "active".into(),
        addon_id,
        agent_id,
        workflow_id,
        installed_at: existing.as_ref().map(|r| r.installed_at).unwrap_or(now),
        updated_at: now,
    })?;
    store.audit(actor, "marketplace.activate", &item.id, &item.kind)?;
    store.notify();
    item_json(&item, store.marketplace_item(&item.id)?.as_ref())
}

/// POST /api/marketplace/{id}/deactivate: status -> inactive and the
/// add-on is detached from every agent. Copied workflows and created
/// agents are independent rows and are left untouched; library files stay.
pub fn deactivate(store: &Store, id: &str, actor: &str) -> Result<Value> {
    let item = catalogue_item(id)?;
    let row = store
        .marketplace_item(&item.id)?
        .ok_or_else(|| not_found(format!("Marketplace item {} is not installed", item.id)))?;
    if let Some(addon) = &row.addon_id {
        for agent in store.addon_users(addon)? {
            store.attach_addon(addon, &agent, false, actor)?;
        }
    }
    store.set_marketplace_status(&item.id, "inactive")?;
    store.audit(actor, "marketplace.deactivate", &item.id, "")?;
    store.notify();
    item_json(&item, store.marketplace_item(&item.id)?.as_ref())
}

/// POST /api/marketplace/{id}/remove: delete the marketplace row and the
/// library row/files, reusing the existing remove guard (builtins refused,
/// 409 ADDON_IN_USE while a session runs). Deactivate != remove.
pub fn remove_item(store: &Store, id: &str, actor: &str) -> Result<Value> {
    let item = catalogue_item(id)?;
    let row = store
        .marketplace_item(&item.id)?
        .ok_or_else(|| not_found(format!("Marketplace item {} is not installed", item.id)))?;
    if let Some(addon) = &row.addon_id {
        addons::remove(store, addon, actor)?;
    }
    store.delete_marketplace_item(&item.id)?;
    store.audit(actor, "marketplace.remove", &item.id, "")?;
    store.notify();
    Ok(json!({"item": item.id, "removed": true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::test_store;

    fn setup() -> (Db, tempfile::TempDir) {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        (s, d)
    }

    #[test]
    fn catalogue_parses_and_every_id_resolves() {
        let (s, _d) = setup();
        let items = catalogue().unwrap();
        assert!(!items.is_empty(), "catalogue must not be empty");
        let mut ids = std::collections::HashSet::new();
        for item in &items {
            assert!(ids.insert(item.id.clone()), "duplicate catalogue id {}", item.id);
            assert!(
                MARKETPLACE_KINDS.contains(&item.kind.as_str()),
                "unknown kind {} for {}",
                item.kind,
                item.id
            );
            validate_requires(item).unwrap();
            match item.kind.as_str() {
                "skill" => {
                    let skill = item.contents["skill"].as_str().unwrap();
                    assert!(
                        addons::embedded_skill_names(true, true).contains(&skill),
                        "skill {skill} is not compiled in"
                    );
                    let path = item.contents["source_path"].as_str().unwrap().to_owned();
                    assert!(std::path::Path::new(&path).exists(), "{path} does not exist");
                }
                "pack" => {
                    let pack = item.contents["pack"].as_str().unwrap();
                    assert!(s.addon(pack).is_ok(), "pack {pack} is not in the library");
                }
                "agent" => {
                    let template = item.contents["template"].as_str().unwrap();
                    assert!(
                        Store::starter_template(template).is_some(),
                        "agent template {template} does not exist"
                    );
                }
                "workflow" | "task-template" => {
                    // Resolution = the blueprint definition builds (and, for
                    // a task-template, is a single task step).
                    let def = blueprint_definition(&s, item).unwrap();
                    let steps = def["steps"].as_array().unwrap();
                    assert!(!steps.is_empty(), "{} has no steps", item.id);
                    if item.kind == "task-template" {
                        assert_eq!(steps.len(), 1, "a task-template must be a one-step workflow");
                        assert_eq!(steps[0]["kind"], "task");
                    }
                }
                "relay-pack" => {
                    // Reserved: resolution is intentionally unsupported.
                    assert_eq!(item.contents["distribution"], "relay");
                }
                other => panic!("unhandled kind {other}"),
            }
        }
    }

    #[test]
    fn activate_skill_imports_to_library_without_attaching() {
        let (s, _d) = setup();
        let before = s.addons().unwrap().len();
        let out = activate(&s, "skill-clarify-scope", &json!({}), "operator").unwrap();
        assert_eq!(out["status"], "active");
        assert_eq!(out["addon_id"], "clarify-scope");
        let addon = s.addon("clarify-scope").unwrap();
        assert_eq!(addon.kind, "skills");
        assert_eq!(addon.source["from"], "marketplace");
        assert_eq!(s.addons().unwrap().len(), before + 1);
        assert!(s.addon_users("clarify-scope").unwrap().is_empty());
    }

    #[test]
    fn activate_pack_marks_builtin_active_without_attaching() {
        let (s, _d) = setup();
        let out = activate(&s, "pack-engineering", &json!({}), "operator").unwrap();
        assert_eq!(out["status"], "active");
        assert_eq!(out["addon_id"], "engineering");
        assert!(s.addon("engineering").unwrap().builtin);
    }

    #[test]
    fn activate_agent_creates_one_guarded_agent_only_when_asked() {
        let (s, _d) = setup();
        let out = activate(&s, "agent-coder", &json!({}), "operator").unwrap();
        assert_eq!(out["status"], "active");
        assert!(out["agent_id"].is_null());
        assert_eq!(s.agents(false).unwrap().len(), 4); // assistant + 3 starters
        let out = activate(
            &s,
            "agent-coder",
            &json!({"create_agent": {"name": "Market Coder"}}),
            "operator",
        )
        .unwrap();
        let agent_id = out["agent_id"].as_str().unwrap().to_owned();
        let agent = s.agent(&agent_id).unwrap();
        assert_eq!(agent.name, "Market Coder");
        assert_eq!(agent.permissions, "guarded");
        assert!(agent.has_addon("engineering"));
        assert_eq!(s.agents(false).unwrap().len(), 5);
    }

    #[test]
    fn activate_agent_explicit_permissions_override_the_cap() {
        let (s, _d) = setup();
        let out = activate(
            &s,
            "agent-analyst",
            &json!({"create_agent": {"name": "Deep Analyst", "permissions": "autopilot"}}),
            "operator",
        )
        .unwrap();
        assert_eq!(s.agent(out["agent_id"].as_str().unwrap()).unwrap().permissions, "autopilot");
    }

    #[test]
    fn activate_workflow_creates_one_row_only_when_asked() {
        let (s, _d) = setup();
        let out = activate(&s, "workflow-health-check", &json!({}), "operator").unwrap();
        assert!(out["workflow_id"].is_null());
        assert!(s.workflows(true).unwrap().is_empty());
        let out = activate(
            &s,
            "workflow-health-check",
            &json!({"create_workflow": {"name": "Weekly Health"}}),
            "operator",
        )
        .unwrap();
        let workflows = s.workflows(true).unwrap();
        assert_eq!(workflows.len(), 1);
        assert_eq!(workflows[0].id, out["workflow_id"].as_str().unwrap());
        assert_eq!(workflows[0].name, "Weekly Health");
        // A task-template is the same path with a one-step definition.
        let out = activate(
            &s,
            "task-template-clarify-scope",
            &json!({"create_workflow": "Clarify this request"}),
            "operator",
        )
        .unwrap();
        let workflows = s.workflows(true).unwrap();
        assert_eq!(workflows.len(), 2);
        let row = s.workflow(out["workflow_id"].as_str().unwrap()).unwrap();
        assert_eq!(row.definition.steps.len(), 1);
    }

    #[test]
    fn deactivate_detaches_sets_inactive_keeps_library_and_reactivates() {
        let (s, _d) = setup();
        activate(
            &s,
            "skill-clarify-scope",
            &json!({"attach_to_agent_ids": ["coder"]}),
            "operator",
        )
        .unwrap();
        assert_eq!(s.addon_users("clarify-scope").unwrap(), vec!["coder".to_string()]);
        let out = deactivate(&s, "skill-clarify-scope", "operator").unwrap();
        assert_eq!(out["status"], "inactive");
        assert!(s.addon_users("clarify-scope").unwrap().is_empty());
        // Library row and files survive deactivation.
        assert!(s.addon("clarify-scope").is_ok());
        // Re-activate does NOT re-attach automatically.
        let out = activate(&s, "skill-clarify-scope", &json!({}), "operator").unwrap();
        assert_eq!(out["status"], "active");
        assert!(s.addon_users("clarify-scope").unwrap().is_empty());
        // ...but explicit targets attach again.
        activate(
            &s,
            "skill-clarify-scope",
            &json!({"attach_to_agent_ids": ["writer"]}),
            "operator",
        )
        .unwrap();
        assert_eq!(s.addon_users("clarify-scope").unwrap(), vec!["writer".to_string()]);
    }

    #[test]
    fn deactivate_leaves_created_agents_and_workflows_untouched() {
        let (s, _d) = setup();
        let out = activate(
            &s,
            "agent-coder",
            &json!({"create_agent": {"name": "Keepsake"}}),
            "operator",
        )
        .unwrap();
        let agent_id = out["agent_id"].as_str().unwrap().to_owned();
        activate(
            &s,
            "workflow-health-check",
            &json!({"create_workflow": {"name": "Keepsake Flow"}}),
            "operator",
        )
        .unwrap();
        deactivate(&s, "agent-coder", "operator").unwrap();
        deactivate(&s, "workflow-health-check", "operator").unwrap();
        assert!(s.agent(&agent_id).is_ok(), "deactivate must not delete the created agent");
        assert_eq!(s.workflows(true).unwrap().len(), 1);
    }

    #[test]
    fn remove_is_blocked_for_builtins_and_while_in_use() {
        let (s, _d) = setup();
        activate(&s, "pack-engineering", &json!({}), "operator").unwrap();
        let err = remove_item(&s, "pack-engineering", "operator").unwrap_err();
        assert!(err.message.contains("built in"), "builtin remove must be refused: {err}");
        // A skill in use by a running session cannot be removed.
        activate(&s, "skill-clarify-scope", &json!({"attach_to_agent_ids": ["coder"]}), "operator").unwrap();
        let session = s
            .create_session(NewSession {
                name: "w".into(),
                workspace: _d.path().to_string_lossy().to_string(),
                origin: "launched",
                tool: "copilot".into(),
                permissions: "guarded".into(),
                agent_id: Some("coder".into()),
                ..Default::default()
            })
            .unwrap();
        s.set_state(&session.id, "running", None).unwrap();
        let err = remove_item(&s, "skill-clarify-scope", "operator").unwrap_err();
        assert_eq!(err.code, "ADDON_IN_USE", "in-use remove must be 409: {err}");
        // Once the run ends, remove succeeds and deletes both rows.
        s.set_state(&session.id, "idle", None).unwrap();
        assert!(remove_item(&s, "skill-clarify-scope", "operator").is_ok());
        assert!(s.addon("clarify-scope").is_err());
        assert!(s.marketplace_item("skill-clarify-scope").unwrap().is_none());
    }

    #[test]
    fn source_conflict_is_409() {
        let (s, _d) = setup();
        s.upsert_addon(
            NewAddon {
                id: "clarify-scope".into(),
                name: "Clarify scope".into(),
                kind: "skills".into(),
                version: "1".into(),
                source: json!({"from": "folder", "path": "C:/other/clarify-scope"}),
                path: None,
                contents: json!({"skills": ["clarify-scope"]}),
            },
            "operator",
        )
        .unwrap();
        let err = activate(&s, "skill-clarify-scope", &json!({}), "operator").unwrap_err();
        assert_eq!(err.code, "ADDON_SOURCE_CONFLICT", "expected 409, got {err}");
    }

    #[test]
    fn relay_pack_activation_is_rejected() {
        let (s, _d) = setup();
        let err = activate(&s, "relay-distribution", &json!({}), "operator").unwrap_err();
        assert_eq!(err.status, 501, "expected 501, got {err}");
        assert!(err.message.contains("not yet supported"), "{err}");
        assert!(s.marketplace_item("relay-distribution").unwrap().is_none());
    }

    #[test]
    fn activate_unknown_item_is_404_and_deactivate_uninstalled_is_404() {
        let (s, _d) = setup();
        assert_eq!(activate(&s, "no-such-item", &json!({}), "operator").unwrap_err().status, 404);
        assert_eq!(deactivate(&s, "skill-tech-design", "operator").unwrap_err().status, 404);
        assert_eq!(remove_item(&s, "skill-tech-design", "operator").unwrap_err().status, 404);
    }
}
