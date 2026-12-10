//! Versioned workflow definitions, separate from session progress cards.
//!
//! Ontology naming (docs/ontology-naming.md): a `WorkflowDef` is the user
//! template in the global library (no workspace/project on the template);
//! a `WorkflowStep` is a slot in that template and does no work itself.
//! `max_attempts` is a send-back budget (how many revising tasks one step
//! may get), not a retry limit.
#![allow(dead_code)] // Consumed by the subsequent workflow runtime and operator API tasks.

use super::*;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Debug)]
pub struct WorkflowRow {
    pub id: String,
    pub name: String,
    pub description: String,
    pub definition: WorkflowDef,
    pub revision: i64,
    pub archived: bool,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WorkflowDef {
    pub steps: Vec<WorkflowStep>,
    /// Send-back budget: how many revising tasks one step may get (default
    /// 10). This is NOT a retry limit — transient retries are counted in
    /// `task_attempts`, and the per-step retry limit belongs to the failure
    /// policy (later slice). See docs/ontology-naming.md.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_attempts: Option<u32>,
}

pub const DEFAULT_MAX_ATTEMPTS: u32 = 10;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkflowStep {
    pub key: String,
    #[serde(flatten)]
    pub kind: StepKind,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StepKind {
    Script {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default = "script_timeout")]
        timeout_seconds: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd_subdir: Option<String>,
        #[serde(default)]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
    Mission {
        agent: String,
        title: String,
        brief: String,
        done_when: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permissions: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        isolation: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stance: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        extra_addons: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool: Option<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
    Parallel {
        steps: Vec<WorkflowStep>,
    },
    Gate {
        prompt: String,
        /// Ontology `route_back_to`: the steps this gate may route back to
        /// on request-changes (SendBack). A target must be declared here
        /// and be a strict upstream ancestor; see `decide_workflow_gate`.
        send_back_targets: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        routes: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        default_route: Vec<String>,
    },
}

type Graph = BTreeMap<String, BTreeSet<String>>;

fn script_timeout() -> u32 { 300 }

pub(crate) fn local_absolute(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        path.is_absolute() && matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    }
    #[cfg(not(windows))]
    { path.is_absolute() && !path.to_string_lossy().starts_with("//") }
}

/// Conditional destinations: (label -> step keys, fallback step keys).
pub type Routing<'a> = (&'a BTreeMap<String, Vec<String>>, &'a [String]);

impl StepKind {
    pub fn routing(&self) -> Option<Routing<'_>> {
        match self {
            StepKind::Script { routes, default_route, .. }
                | StepKind::Mission { routes, default_route, .. }
                | StepKind::Gate { routes, default_route, .. }
                if !routes.is_empty() || !default_route.is_empty() => Some((routes, default_route)),
            _ => None,
        }
    }
}

impl WorkflowDef {
    pub fn attempt_limit(&self) -> i64 {
        self.max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS).into()
    }

    pub fn has_scripts(&self) -> bool {
        fn contains(steps: &[WorkflowStep]) -> bool {
            steps.iter().any(|s| match &s.kind {
                StepKind::Script { .. } => true,
                StepKind::Parallel { steps } => contains(steps),
                _ => false,
            })
        }
        contains(&self.steps)
    }

    pub(crate) fn needs_configuration(&self) -> bool {
        const MARKERS: [&str; 2] = [
            "__KRINO_CONFIGURE_VERIFIER__",
            "__KRINO_CONFIGURE_VERIFIER__",
        ];
        const RESERVED: [&str; 2] = ["Krino-Setup-Required", "Krino-Setup-Required"];
        fn contains(steps: &[WorkflowStep]) -> bool {
            steps.iter().any(|step| match &step.kind {
                StepKind::Script { command, args, .. } =>
                    MARKERS.iter().chain(RESERVED.iter())
                        .any(|sentinel| command.contains(sentinel))
                    || args.iter().any(|arg| MARKERS.iter().chain(RESERVED.iter())
                        .any(|sentinel| arg.contains(sentinel))),
                StepKind::Parallel { steps } => contains(steps),
                _ => false,
            })
        }
        contains(&self.steps)
    }
}

pub fn health_blueprint() -> Result<Value> {
    Ok(json!({"name":"Workspace Health Check","description":"Count top-level workspace entries without changing files.",
        "definition":{"steps":[{"key":"inspect","kind":"script","command":std::env::current_exe()?,
        "args":["workspace-health-check"],"timeout_seconds":30},{"key":"review","kind":"gate","depends_on":["inspect"],
        "prompt":"Review the workspace inspection: {{steps.inspect.summary}}","send_back_targets":[]}]}}))
}

pub fn pr_driven_delivery_blueprint(general_id: &str) -> Result<Value> {
    let mut blueprint: Value = serde_json::from_str(include_str!(
        "../../packs/engineering/blueprints/pr-driven-delivery.json"
    ))
    .map_err(|_| internal("Embedded PR-Driven Delivery blueprint is invalid"))?;
    #[cfg(windows)]
    let verifier = r"C:\Krino-Setup-Required\project-verifier.exe";
    #[cfg(not(windows))]
    let verifier = "/Krino-Setup-Required/project-verifier";
    let steps = blueprint["definition"]["steps"].as_array_mut()
        .ok_or_else(|| internal("Embedded PR-Driven Delivery blueprint has no steps"))?;
    let script = steps.iter_mut().find(|step| step["key"] == "local-test")
        .ok_or_else(|| internal("Embedded PR-Driven Delivery blueprint has no verifier step"))?;
    script["command"] = json!(verifier);
    let clarify = steps.iter_mut().find(|step| step["key"] == "clarify")
        .ok_or_else(|| internal("Embedded PR-Driven Delivery blueprint has no clarify step"))?;
    clarify["extra_addons"] = json!([general_id]);
    Ok(blueprint)
}

impl Store {
    pub fn workflow_blueprints(&self) -> Result<Vec<Value>> {
        let mut blueprints = vec![health_blueprint()?];
        if !self.addon_users(ENGINEERING)?.is_empty() {
            let engineering = self.addon(ENGINEERING)?;
            blueprints.extend(
                engineering.contents["blueprints"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default(),
            );
        }
        Ok(blueprints)
    }
}

fn nonempty(text: &str, field: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err(bad(format!("{field} must be a nonempty string")));
    }
    Ok(())
}

fn normalize_steps(
    c: &Connection,
    steps: &mut [WorkflowStep],
    inherited: &[String],
    graph: &mut Graph,
) -> Result<()> {
    if steps.is_empty() {
        return Err(bad("A workflow or parallel group must contain steps"));
    }
    for step in steps {
        if step.key.is_empty()
            || step.key.len() > 48
            || !step
                .key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
        {
            return Err(bad("Step keys must match [a-z0-9_-]{1..48}"));
        }
        step.depends_on.extend_from_slice(inherited);
        match &mut step.kind {
            StepKind::Script { command, args, timeout_seconds, cwd_subdir, .. } => {
                if !local_absolute(Path::new(command)) || command.contains('\0')
                    || args.iter().any(|s| s.contains('\0')) {
                    return Err(bad("Scripts require an absolute local executable path and literal argv"));
                }
                #[cfg(windows)]
                if !Path::new(command).extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
                    return Err(bad("Use a native .exe with explicit arguments"));
                }
                if !(1..=1800).contains(timeout_seconds) { return Err(bad("Script timeout must be 1..=1800 seconds")); }
                if cwd_subdir.as_ref().is_some_and(|s| s.split(['/', '\\']).any(|p|
                    p.is_empty() || p.ends_with(['.', ' ']) || p.contains([':', '\0']) || p.chars().any(char::is_control))) {
                    return Err(bad("cwd_subdir must contain only relative directory names"));
                }
            }
            StepKind::Mission {
                agent,
                title,
                brief,
                done_when,
                permissions,
                isolation,
                stance, extra_addons, model, tool, ..
            } => {
                let resolved = Store::agent_in(c, agent).map_err(|e| {
                    if e.status == 404 || e.status == 409 {
                        bad(e.message)
                    } else {
                        e
                    }
                })?;
                if resolved.archived || resolved.is_assistant() {
                    return Err(bad("Workflows require active non-assistant agents"));
                }
                Store::composed_agent_in(c, &resolved, stance.as_deref(), extra_addons)?;
                if let Some(tool) = tool { check_tool(tool)?; }
                parse_model_spec_with(model.as_deref(), &Store::tier_names_in(c))?;
                *agent = resolved.id;
                nonempty(title, "title")?;
                nonempty(brief, "brief")?;
                nonempty(done_when, "done_when")?;
                *title = title.trim().to_owned();
                *done_when = done_when.trim().to_owned();
                if let Some(permissions) = permissions {
                    check_permissions(permissions)?;
                }
                if isolation.as_deref().is_some_and(|s| s != "worktree") {
                    return Err(bad("isolation must be worktree"));
                }
            }
            StepKind::Gate {
                prompt,
                send_back_targets,
                ..
            } => {
                nonempty(prompt, "prompt")?;
                send_back_targets.sort();
                send_back_targets.dedup();
            }
            StepKind::Parallel { steps } => {
                let children: BTreeSet<_> = steps.iter().map(|s| s.key.clone()).collect();
                // A group is its join node. Only its external prerequisites flow to children;
                // retaining child edges here makes persisted normalization idempotent.
                let entry: Vec<_> = step
                    .depends_on
                    .iter()
                    .filter(|key| !children.contains(*key))
                    .cloned()
                    .collect();
                normalize_steps(c, steps, &entry, graph)?;
                step.depends_on.extend(children);
            }
        }
        if let StepKind::Script { routes, default_route, .. }
            | StepKind::Mission { routes, default_route, .. }
            | StepKind::Gate { routes, default_route, .. } = &mut step.kind {
            for targets in routes.values_mut().chain([default_route]) {
                targets.sort();
                targets.dedup();
            }
        }
        step.depends_on.sort();
        step.depends_on.dedup();
        if graph
            .insert(step.key.clone(), step.depends_on.iter().cloned().collect())
            .is_some()
        {
            return Err(bad(format!("Duplicate step key {}", step.key)));
        }
    }
    Ok(())
}

fn upstream_steps(graph: &Graph) -> Result<Graph> {
    let mut remaining = BTreeMap::new();
    let mut successors: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (key, deps) in graph {
        remaining.insert(key.as_str(), deps.len());
        for dep in deps {
            if !graph.contains_key(dep) {
                return Err(bad(format!("Step {key} depends on unknown step {dep}")));
            }
            successors.entry(dep).or_default().push(key);
        }
    }
    let mut ready: VecDeque<_> = remaining
        .iter()
        .filter(|(_, n)| **n == 0)
        .map(|(key, _)| *key)
        .collect();
    let mut ancestors: Graph = BTreeMap::new();
    while let Some(key) = ready.pop_front() {
        let mut upstream = graph[key].clone();
        for dep in &graph[key] {
            upstream.extend(ancestors[dep].iter().cloned());
        }
        ancestors.insert(key.to_owned(), upstream);
        if let Some(next) = successors.get(key) {
            for next in next {
                let count = remaining.get_mut(next).expect("known successor");
                *count -= 1;
                if *count == 0 {
                    ready.push_back(next);
                }
            }
        }
    }
    if ancestors.len() != graph.len() {
        return Err(bad("Workflow dependencies contain a cycle"));
    }
    Ok(ancestors)
}

fn validate_placeholders(text: &str, upstream: &BTreeSet<String>) -> Result<()> {
    let mut rest = text;
    while let Some((_, tail)) = rest.split_once("{{steps.") {
        let (reference, tail) = tail
            .split_once("}}")
            .ok_or_else(|| bad("Unclosed step placeholder"))?;
        let valid = reference.split_once('.').is_some_and(|(key, field)| {
            upstream.contains(key) && ["summary", "mission_code", "status"].contains(&field)
        });
        if !valid {
            return Err(bad(format!(
                "Invalid or non-upstream step placeholder: {reference}"
            )));
        }
        rest = tail;
    }
    Ok(())
}

/// Why a route on `router` cannot release `target`, given the target's `depends_on`.
/// A route releases immediate successors only, never the router's own enclosing group.
pub(crate) fn route_target_issue<'a>(
    router: &str,
    target: &str,
    mut depends_on: impl Iterator<Item = &'a String>,
    members: &BTreeMap<String, BTreeSet<String>>,
) -> Option<&'static str> {
    if members.get(target).is_some_and(|m| m.contains(router)) {
        return Some("it is a group enclosing the routing step");
    }
    (!depends_on.any(|d| d == router)).then_some("it is not an immediate successor of the routing step")
}

fn validate_references(steps: &[WorkflowStep], ancestors: &Graph, graph: &Graph, members: &Graph) -> Result<()> {
    for step in steps {
        let upstream = &ancestors[&step.key];
        if let Some((routes, default_route)) = step.kind.routing() {
            let successor = |t: &String|
                route_target_issue(&step.key, t, graph.get(t).into_iter().flatten(), members).is_none();
            for (label, targets) in routes {
                if label.trim().is_empty() || label.len() > 128 || label.chars().any(char::is_control) {
                    return Err(bad("Route labels must be 1..=128 bytes (UTF-8) without control characters"));
                }
                if targets.is_empty() || !targets.iter().all(successor) {
                    return Err(bad("Each route must name immediate successors of its step"));
                }
            }
            if !default_route.iter().all(successor) {
                return Err(bad("default_route must name immediate successors of its step"));
            }
        }
        match &step.kind {
            StepKind::Script { .. } => {}
            StepKind::Mission {
                title,
                brief,
                done_when,
                ..
            } => {
                for text in [title, brief, done_when] {
                    validate_placeholders(text, upstream)?;
                }
            }
            StepKind::Parallel { steps } => validate_references(steps, ancestors, graph, members)?,
            StepKind::Gate {
                prompt,
                send_back_targets,
                ..
            } => {
                validate_placeholders(prompt, upstream)?;
                if send_back_targets.iter().any(|key| !upstream.contains(key)) {
                    return Err(bad(
                        "Gate send-back targets must be strict upstream ancestors",
                    ));
                }
            }
        }
    }
    Ok(())
}

pub fn validate_workflow_def(c: &Connection, def: &Value) -> Result<WorkflowDef> {
    let mut def: WorkflowDef = serde_json::from_value(def.clone())?;
    if def.max_attempts.is_some_and(|n| !(1..=50).contains(&n)) {
        return Err(bad("max_attempts must be 1..=50"));
    }
    let mut graph = Graph::new();
    normalize_steps(c, &mut def.steps, &[], &mut graph)?;
    let ancestors = upstream_steps(&graph)?;
    let mut members = Graph::new();
    group_members(&def.steps, &mut members);
    validate_references(&def.steps, &ancestors, &graph, &members)?;
    Ok(def)
}

/// Every parallel group's nested member keys, by persisted step identity.
pub(crate) fn group_members(steps: &[WorkflowStep], out: &mut BTreeMap<String, BTreeSet<String>>) {
    for step in steps {
        if let StepKind::Parallel { steps } = &step.kind {
            group_members(steps, out);
            let mut all = BTreeSet::new();
            for child in steps {
                all.insert(child.key.clone());
                all.extend(out.get(&child.key).into_iter().flatten().cloned());
            }
            out.insert(step.key.clone(), all);
        }
    }
}

const WORKFLOW_COLS: &str =
    "id,name,description,definition,revision,archived,created_at,updated_at";
const EDITABLE: &[&str] = &["name", "description", "definition"];

fn check_fields(value: &Value) -> Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| bad("Workflow input must be an object"))?;
    if let Some(key) = object.keys().find(|k| !EDITABLE.contains(&k.as_str())) {
        return Err(bad(format!("{key} is not an editable workflow field")));
    }
    Ok(())
}

fn workflow_text(value: &Value, field: &str) -> Result<String> {
    let text = value
        .as_str()
        .ok_or_else(|| bad(format!("{field} must be a string")))?;
    if field == "name" {
        nonempty(text, field)?;
    }
    Ok(text.trim().to_owned())
}

fn workflow_row(r: &rusqlite::Row) -> rusqlite::Result<WorkflowRow> {
    let definition = serde_json::from_str(&r.get::<_, String>(3)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(WorkflowRow {
        id: r.get(0)?,
        name: r.get(1)?,
        description: r.get(2)?,
        definition,
        revision: r.get(4)?,
        archived: r.get(5)?,
        created_at: r.get(6)?,
        updated_at: r.get(7)?,
    })
}

fn check_revision(row: &WorkflowRow, revision: i64) -> Result<()> {
    if row.revision != revision {
        return Err(conflict(
            "REVISION_CHANGED",
            "The workflow changed; reload it before editing",
        ));
    }
    Ok(())
}

impl WorkflowRow {
    pub fn to_json(&self) -> Value {
        json!({"id":self.id,"name":self.name,"description":self.description,
            "definition":self.definition,"revision":self.revision,"archived":self.archived,
            "created_at":rfc3339(self.created_at),"updated_at":rfc3339(self.updated_at)})
    }
}

impl Store {
    pub(crate) fn workflow_in(c: &Connection, id: &str) -> Result<WorkflowRow> {
        Ok(c.query_row(
            &format!("SELECT {WORKFLOW_COLS} FROM workflows WHERE id=?1"),
            [id],
            workflow_row,
        )?)
    }

    pub fn workflow(&self, id: &str) -> Result<WorkflowRow> {
        Self::workflow_in(&self.db(), id)
    }

    pub fn workflows(&self, include_archived: bool) -> Result<Vec<WorkflowRow>> {
        let c = self.db();
        let mut statement = c.prepare(&format!(
            "SELECT {WORKFLOW_COLS} FROM workflows WHERE ?1 OR archived=0 ORDER BY created_at,id"
        ))?;
        let rows = statement
            .query_map([include_archived], workflow_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_workflow(&self, input: &Value, now_ms: i64) -> Result<WorkflowRow> {
        check_fields(input)?;
        let row = self.tx(|c| {
            let row = WorkflowRow {
                id: new_uuid(), name: workflow_text(&input["name"], "name")?,
                description: match input.get("description") {
                    Some(value) => workflow_text(value, "description")?,
                    None => String::new(),
                },
                definition: validate_workflow_def(c, &input["definition"])?,
                revision: 1, archived: false, created_at: now_ms, updated_at: now_ms,
            };
            c.execute("INSERT INTO workflows(id,name,description,definition,revision,archived,created_at,updated_at)
                VALUES(?1,?2,?3,?4,1,0,?5,?5)",
                params![row.id,row.name,row.description,serde_json::to_string(&row.definition)?,now_ms])?;
            Self::audit_in(c, "operator", "workflow.create", &row.id, &row.to_json().to_string())?;
            Ok(row)
        })?;
        self.notify();
        Ok(row)
    }

    fn save_workflow_in(
        c: &Connection,
        row: &mut WorkflowRow,
        now_ms: i64,
        action: &str,
    ) -> Result<()> {
        row.revision = row
            .revision
            .checked_add(1)
            .ok_or_else(|| internal("Workflow revision overflow"))?;
        row.updated_at = now_ms;
        c.execute("UPDATE workflows SET name=?2,description=?3,definition=?4,revision=?5,archived=?6,updated_at=?7 WHERE id=?1",
            params![row.id,row.name,row.description,serde_json::to_string(&row.definition)?,row.revision,row.archived,row.updated_at])?;
        Self::audit_in(c, "operator", action, &row.id, &row.to_json().to_string())
    }

    pub fn patch_workflow(
        &self,
        id: &str,
        revision: i64,
        patch: &Value,
        now_ms: i64,
    ) -> Result<WorkflowRow> {
        check_fields(patch)?;
        let (row, changed) = self.tx(|c| {
            let current = Self::workflow_in(c, id)?;
            check_revision(&current, revision)?;
            if current.archived {
                return Err(bad("Archived workflows cannot be edited"));
            }
            let mut row = current.clone();
            if let Some(value) = patch.get("name") {
                row.name = workflow_text(value, "name")?;
            }
            if let Some(value) = patch.get("description") {
                row.description = workflow_text(value, "description")?;
            }
            let definition = match patch.get("definition") {
                Some(value) => value.clone(),
                None => serde_json::to_value(&current.definition)?,
            };
            row.definition = validate_workflow_def(c, &definition)?;
            let changed = row.name != current.name
                || row.description != current.description
                || row.definition != current.definition;
            if changed {
                Self::save_workflow_in(c, &mut row, now_ms, "workflow.edit")?;
            }
            Ok((row, changed))
        })?;
        if changed {
            self.notify();
        }
        Ok(row)
    }

    pub fn archive_workflow(&self, id: &str, revision: i64, now_ms: i64) -> Result<WorkflowRow> {
        let (row, changed) = self.tx(|c| {
            let mut row = Self::workflow_in(c, id)?;
            check_revision(&row, revision)?;
            let changed = !row.archived;
            if changed {
                row.archived = true;
                Self::save_workflow_in(c, &mut row, now_ms, "workflow.archive")?;
            }
            Ok((row, changed))
        })?;
        if changed {
            self.notify();
        }
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (Db, tempfile::TempDir) {
        let (s, dir) = test_store();
        s.db()
            .execute_batch(
                "INSERT INTO agents(id,name,tool,permissions,created_at,updated_at)
             VALUES('coder','Coder','copilot','guarded',0,0);
             INSERT INTO agents(id,name,tool,permissions,builtin,created_at,updated_at)
             VALUES('krino','Krino','copilot','guarded','assistant',0,0);",
            )
            .unwrap();
        (s, dir)
    }

    fn mission(key: &str, deps: &[&str]) -> Value {
        json!({"key":key,"kind":"mission","agent":"Coder","title":"Implement",
            "brief":"Do the work","done_when":"Verified","depends_on":deps})
    }

    fn gate(key: &str, deps: &[&str], targets: &[&str]) -> Value {
        json!({"key":key,"kind":"gate","prompt":"Review {{steps.spec.summary}}",
            "send_back_targets":targets,"depends_on":deps})
    }

    fn feature() -> Value {
        json!({"name":" Feature ","description":" Ship a feature ","definition":{"steps":[
            mission("spec", &[]), gate("gate1", &["spec"], &["spec"]),
            {"key":"build_docs","kind":"parallel","depends_on":["gate1"],"steps":[
                mission("build", &[]), mission("docs", &[])]},
            mission("review", &["build_docs"]),
            gate("gate2", &["review"], &["spec","build","docs","review"]),
            mission("ship", &["gate2"])
        ]}})
    }

    fn assert_bad(s: &Store, def: Value) {
        let err = validate_workflow_def(&s.db(), &def).unwrap_err();
        assert_eq!(
            (err.status, err.code.as_str()),
            (400, "BAD_REQUEST"),
            "{err}"
        );
    }

    #[test]
    fn m5_pr_driven_blueprint_is_attached_engineering_only_and_configuration_blocked() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();

        let blueprints = s.workflow_blueprints().unwrap();
        assert_eq!(blueprints.iter().map(|b| b["name"].as_str().unwrap()).collect::<Vec<_>>(),
            ["Workspace Health Check", "PR-Driven Delivery"]);
        let delivery = blueprints.iter().find(|b| b["name"] == "PR-Driven Delivery").unwrap();
        let created = s.create_workflow(delivery, 1).unwrap();
        assert_eq!(created.name, "PR-Driven Delivery");
        let steps = delivery["definition"]["steps"].as_array().unwrap();
        let clarify = &steps[0];
        assert_eq!(clarify["model"], "tier:frontier");
        assert_eq!(clarify["agent"], "analyst");
        assert_eq!(clarify["extra_addons"], json!([GENERAL]));
        assert_eq!(steps[2]["kind"], "mission");
        assert_eq!(steps[2]["isolation"], "worktree");
        assert_eq!(steps[2]["model"], "tier:workhorse");
        assert_eq!(steps[3]["kind"], "gate");
        assert!(steps[3]["prompt"].as_str().unwrap().contains("exact Git commit"));
        assert!(steps[3]["prompt"].as_str().unwrap().contains("approved run workspace"));
        assert!(steps[3]["prompt"].as_str().unwrap().contains("checked commit"));
        assert!(delivery.to_string().find("inputs.pr_url").is_none());
        assert!(steps[4]["command"].as_str().unwrap().contains("Krino-Setup-Required"));
        assert!(delivery["description"].as_str().unwrap().contains("setup-required"));
        let review = &steps[5];
        assert_eq!(review["permissions"], "read-only");
        assert_eq!(review["model"], "tier:frontier");
        assert!(review["brief"].as_str().unwrap().contains("pr_url"));
        assert_eq!(s.addon(ENGINEERING).unwrap().contents["skills"], json!(["tech-design"]));
        assert_eq!(s.addon(ENGINEERING).unwrap().contents["blueprints"][0], *delivery);

        s.attach_addon(ENGINEERING, "coder", false, "operator").unwrap();
        assert_eq!(s.workflow_blueprints().unwrap().len(), 1,
            "detached Engineering must not clutter non-coding blueprint choices");
        assert_eq!(s.workflow_blueprints().unwrap()[0]["name"], "Workspace Health Check");
    }

    #[test]
    fn m5_pr_blueprint_requires_copy_edit_configuration_and_exact_trust_before_run() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let blueprint = pr_driven_delivery_blueprint(GENERAL).unwrap();
        let workflow = s.create_workflow(&blueprint, 1).unwrap();
        let workspace = d.path().to_string_lossy().to_string();
        let trust = json!({
            "revision": workflow.revision,
            "definition": workflow.definition,
            "workspace": workspace,
        });
        let error = s.start_workflow_run_checked(
            &workflow.id, &workspace, &json!({"request":"prototype"}), "unconfigured", 2,
            |_, _| Ok(Some(trust.clone())),
        ).unwrap_err();
        assert_eq!(error.code, "VERIFIER_CONFIGURATION_REQUIRED");
        assert!(s.workflow_runs(Some(&workflow.id), None, 10).unwrap().is_empty());
        assert_eq!(s.db().query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get::<_,i64>(0)).unwrap(), 0,
            "unconfigured start must precede paid mission creation");

        let mut marker_removed = serde_json::to_value(&workflow.definition).unwrap();
        let verifier = marker_removed["steps"].as_array_mut().unwrap().iter_mut()
            .find(|step| step["key"] == "local-test").unwrap();
        verifier["args"] = json!([]);
        let marker_removed = s.patch_workflow(&workflow.id, workflow.revision, &json!({
            "definition": marker_removed,
        }), 3).unwrap();
        let reserved = s.start_workflow_run_checked(
            &marker_removed.id, &workspace, &json!({"request":"prototype"}), "reserved-path", 4,
            |_, row| Ok(Some(json!({
                "revision": row.revision,
                "definition": row.definition,
                "workspace": workspace,
            }))),
        ).unwrap_err();
        assert_eq!(reserved.code, "VERIFIER_CONFIGURATION_REQUIRED",
            "the conspicuous setup path remains unconfigured without a filesystem probe");

        let mut configured = serde_json::to_value(&marker_removed.definition).unwrap();
        let verifier = configured["steps"].as_array_mut().unwrap().iter_mut()
            .find(|step| step["key"] == "local-test").unwrap();
        verifier["command"] = json!(std::env::current_exe().unwrap());
        verifier["args"] = json!(["--configured-fixed-verifier"]);
        let configured = s.patch_workflow(&marker_removed.id, marker_removed.revision, &json!({
            "definition": configured,
        }), 5).unwrap();
        let wrong = s.start_workflow_run_checked(
            &configured.id, &workspace, &json!({"request":"prototype"}), "configured", 6,
            |_, _| Ok(None),
        ).unwrap_err();
        assert_eq!(wrong.code, "SCRIPT_TRUST_REQUIRED");
        let exact = json!({
            "revision": configured.revision,
            "definition": configured.definition,
            "workspace": workspace,
        });
        let run = s.start_workflow_run_checked(
            &configured.id, &workspace, &json!({"request":"prototype"}), "configured", 7,
            |_, _| Ok(Some(exact)),
        ).unwrap();
        assert_eq!(run.status, "running");
    }

    #[test]
    fn m6_pr_blueprint_guards_legacy_and_current_configuration_sentinels() {
        let (s, d) = test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let workspace = d.path().to_string_lossy().to_string();

        // The sentinel check is about the marker text, not the drive letter,
        // so the verifier paths use the host syntax, as
        // `pr_driven_delivery_blueprint` itself does. On Linux a `C:\...`
        // command is rejected as a non-absolute path before the sentinel
        // check ever runs.
        #[cfg(windows)]
        let (marker_command, configured, setup_path) = (
            r"C:\__KRINO_CONFIGURE_VERIFIER__\verifier.exe",
            r"C:\configured\verifier.exe",
            r"C:\Krino-Setup-Required\verifier.exe",
        );
        #[cfg(not(windows))]
        let (marker_command, configured, setup_path) = (
            "/__KRINO_CONFIGURE_VERIFIER__/verifier.exe",
            "/configured/verifier.exe",
            "/Krino-Setup-Required/verifier.exe",
        );
        for (name, command, args) in [
            ("legacy marker command", marker_command, json!([])),
            ("legacy marker argument", configured, json!(["__KRINO_CONFIGURE_VERIFIER__"])),
            ("legacy setup path", setup_path, json!([])),
            ("current marker command", marker_command, json!([])),
            ("current marker argument", configured, json!(["__KRINO_CONFIGURE_VERIFIER__"])),
            ("current setup path", setup_path, json!([])),
        ] {
            let mut definition = pr_driven_delivery_blueprint(GENERAL).unwrap()["definition"].clone();
            let verifier = definition["steps"].as_array_mut().unwrap().iter_mut()
                .find(|step| step["key"] == "local-test").unwrap();
            verifier["command"] = json!(command);
            verifier["args"] = args;
            let workflow = s.create_workflow(&json!({
                "name": name,
                "definition": definition,
            }), 1).unwrap();
            let error = s.start_workflow_run_checked(
                &workflow.id,
                &workspace,
                &json!({"request": "prototype"}),
                name,
                2,
                |_, row| Ok(Some(json!({
                    "revision": row.revision,
                    "definition": row.definition,
                    "workspace": workspace,
                }))),
            ).unwrap_err();
            assert_eq!(error.code, "VERIFIER_CONFIGURATION_REQUIRED", "{name}: {error}");
        }
    }

    #[test]
    fn m4_workflow_def_rejects_cycles_bad_targets_and_fences_revisions() {
        let (s, _dir) = fixture();
        assert_bad(
            &s,
            json!({"steps":[mission("a", &["b"]),mission("b", &["a"])]}),
        );
        for target in ["gate1", "ship", "missing"] {
            let mut input = feature();
            input["definition"]["steps"][1]["send_back_targets"] = json!([target]);
            assert_bad(&s, input["definition"].clone());
        }
        let row = s.create_workflow(&feature(), 1000).unwrap();
        assert_eq!((row.revision, row.archived), (1, false));
        assert_eq!(
            (row.name.as_str(), row.description.as_str()),
            ("Feature", "Ship a feature")
        );
        let noop = s.patch_workflow(&row.id, 1, &feature(), 2000).unwrap();
        assert_eq!((noop.revision, noop.updated_at), (1, 1000));
        let edited = s
            .patch_workflow(&row.id, 1, &json!({"description":"Changed"}), 3000)
            .unwrap();
        assert_eq!((edited.revision, edited.updated_at), (2, 3000));
        for err in [
            s.patch_workflow(&row.id, 1, &json!({}), 4000).unwrap_err(),
            s.archive_workflow(&row.id, 1, 4000).unwrap_err(),
        ] {
            assert_eq!((err.status, err.code.as_str()), (409, "REVISION_CHANGED"));
        }
        let archived = s.archive_workflow(&row.id, 2, 4000).unwrap();
        assert!(archived.archived);
        assert_eq!(archived.revision, 3);
        assert_eq!(
            s.archive_workflow(&row.id, 3, 5000).unwrap().updated_at,
            4000
        );
        assert!(s
            .patch_workflow(&row.id, 3, &json!({"name":"Edit"}), 5000)
            .is_err());
        assert!(s.workflows(false).unwrap().is_empty());
        assert_eq!(s.workflows(true).unwrap().len(), 1);
        assert_eq!(s.workflow(&row.id).unwrap().definition, row.definition);
    }

    #[test]
    fn gate_routes_must_target_immediate_successors() {
        let (s, _dir) = fixture();
        let bad = json!({"steps":[
            mission("source", &[]),
            {"key":"g","kind":"gate","prompt":"Continue?","depends_on":["source"],
                "send_back_targets":[],"routes":{"publish":["ship"]}},
            mission("review", &["g"]),
            mission("ship", &["review"])
        ]});
        let error = validate_workflow_def(&s.db(), &bad).unwrap_err();
        assert_eq!(error.status, 400);
        assert!(error.message.contains("immediate successors"), "{}", error.message);
    }

    #[test]
    fn m4_workflow_def_placeholders_require_strict_upstream_and_allowed_fields() {
        let (s, _dir) = fixture();
        for placeholder in [
            "{{steps.missing.summary}}",
            "{{steps.spec.raw_secret}}",
            "{{steps.ship.summary}}",
            "{{steps.review.status}}",
            "{{steps.docs.summary}}",
            "{{steps.spec.summary.extra}}",
            "{{steps.spec.summary",
        ] {
            for field in ["title", "brief", "done_when"] {
                let mut input = feature();
                input["definition"]["steps"][2]["steps"][0][field] = json!(placeholder);
                assert_bad(&s, input["definition"].clone());
            }
        }
        let mut input = feature();
        input["definition"]["steps"][3]["brief"] =
            json!("{{inputs.topic}} {{steps.build.summary}} {{steps.docs.mission_code}} {{steps.spec.status}}");
        s.create_workflow(&input, 1000).unwrap();
        input["definition"]["steps"][1]["prompt"] = json!("{{steps.ship.summary}}");
        assert_bad(&s, input["definition"].clone());
        assert_bad(
            &s,
            json!({"steps":[
                mission("spec", &[]), mission("unrelated", &[]),
                gate("review", &["spec"], &["unrelated"])
            ]}),
        );
    }

    #[test]
    fn m4_workflow_def_nested_parallel_normalizes_entry_and_join_edges_idempotently() {
        let (s, _dir) = fixture();
        let input = json!({"name":"Nested","definition":{"steps":[
            mission("spec", &[]),
            {"key":"outer","kind":"parallel","depends_on":["spec"],"steps":[
                {"key":"inner","kind":"parallel","steps":[mission("a", &[]),mission("b", &["a"])]},
                mission("c", &[])
            ]},
            gate("review", &["outer"], &["spec","a","b","c","inner"])
        ]}});
        let row = s.create_workflow(&input, 1).unwrap();
        let normalized = serde_json::to_value(&row.definition).unwrap();
        assert_eq!(
            normalized["steps"][1]["depends_on"],
            json!(["c", "inner", "spec"])
        );
        assert_eq!(
            normalized["steps"][1]["steps"][0]["depends_on"],
            json!(["a", "b", "spec"])
        );
        assert_eq!(
            normalized["steps"][1]["steps"][0]["steps"][0]["depends_on"],
            json!(["spec"])
        );
        assert_eq!(
            normalized["steps"][1]["steps"][0]["steps"][1]["depends_on"],
            json!(["a", "spec"])
        );
        let again = validate_workflow_def(&s.db(), &normalized).unwrap();
        assert_eq!(again, row.definition);
        let mut reordered = normalized.clone();
        reordered["steps"].as_array_mut().unwrap().reverse();
        validate_workflow_def(&s.db(), &reordered).unwrap();
        let mut cyclic = input.clone();
        cyclic["definition"]["steps"][1]["steps"][0]["steps"][0]["depends_on"] = json!(["outer"]);
        assert_bad(&s, cyclic["definition"].clone());
    }

    #[test]
    fn m4_workflow_def_rejects_invalid_structure_and_unknown_or_ineligible_agents() {
        let (s, _dir) = fixture();
        for def in [
            json!({"steps":[]}),
            json!({"steps":[mission("A", &[])]}),
            json!({"steps":[mission(&"a".repeat(49), &[])]}),
            json!({"steps":[mission("a", &["missing"])]}),
            json!({"steps":[mission("a", &["a"])]}),
            json!({"steps":[mission("a", &[]),mission("a", &[])]}),
            json!({"steps":[{"key":"p","kind":"parallel","steps":[]}]}),
            json!({"steps":[mission("spec", &[]), {"key":"p","kind":"parallel","steps":[mission("spec", &[])]}]}),
        ] {
            assert_bad(&s, def);
        }
        for (field, value) in [
            ("agent", json!("missing")),
            ("agent", json!("krino")),
            ("permissions", json!("root")),
            ("isolation", json!("container")),
            ("title", json!(" ")),
            ("brief", json!(false)),
            ("done_when", Value::Null),
            ("unexpected", json!(true)),
        ] {
            let mut step = mission("a", &[]);
            step[field] = value;
            assert_bad(&s, json!({"steps":[step]}));
        }
        s.db()
            .execute("UPDATE agents SET archived=1 WHERE id='coder'", [])
            .unwrap();
        assert_bad(&s, json!({"steps":[mission("a", &[])]}));
    }

    #[test]
    fn m4_workflow_def_resolves_ids_and_preserves_rows_audit_and_snapshots_on_failure() {
        let (s, _dir) = fixture();
        let row = s.create_workflow(&feature(), 1).unwrap();
        let normalized = serde_json::to_value(&row.definition).unwrap();
        assert_eq!(normalized["steps"][0]["agent"], "coder");
        let audit_count = || {
            s.db()
                .query_row("SELECT COUNT(*) FROM audit", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        let before = audit_count();
        assert_eq!(
            s.patch_workflow(&row.id, 1, &json!({"definition":normalized}), 2)
                .unwrap()
                .revision,
            1
        );
        assert_eq!(audit_count(), before);
        let mut invalid = feature();
        invalid["definition"]["steps"][0]["agent"] = json!("unknown");
        assert!(s.create_workflow(&invalid, 2).is_err());
        assert!(s.patch_workflow(&row.id, 1, &invalid, 2).is_err());
        assert_eq!(s.workflow(&row.id).unwrap().definition, row.definition);
        assert_eq!(s.workflows(true).unwrap().len(), 1);
        assert_eq!(audit_count(), before);
        s.db().execute(
            "INSERT INTO workflow_runs(id,workflow_id,definition_revision,definition,workspace_id,status,created_at,updated_at)
             VALUES('snapshot',?1,1,?2,1,'open',1,1)",
            params![row.id, normalized.to_string()],
        ).unwrap();
        s.patch_workflow(
            &row.id,
            1,
            &json!({"definition":{"steps":[mission("replacement", &[])]}}),
            3,
        )
        .unwrap();
        s.archive_workflow(&row.id, 2, 4).unwrap();
        let snapshot: String = s
            .db()
            .query_row(
                "SELECT definition FROM workflow_runs WHERE id='snapshot'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&snapshot).unwrap(),
            normalized
        );
    }

    #[test]
    fn m4_workflow_def_persists_stable_agent_ids_across_rename_and_reopen() {
        let (s, dir) = fixture();
        let mut step = mission("a-1_ok", &[]);
        step["permissions"] = json!("read-only");
        step["isolation"] = json!("worktree");
        let row = s
            .create_workflow(&json!({"name":"Durable","definition":{"steps":[step]}}), 10)
            .unwrap();
        s.db()
            .execute("UPDATE agents SET name='Renamed' WHERE id='coder'", [])
            .unwrap();
        s.patch_workflow(&row.id, 1, &json!({"name":"Updated"}), 20)
            .unwrap();
        drop(s);
        let reopened = Store::open(&dir.path().join("state")).unwrap();
        let saved = reopened.workflow(&row.id).unwrap();
        assert_eq!(saved.name, "Updated");
        assert_eq!(saved.revision, 2);
        assert_eq!(saved.definition, row.definition);
        assert_eq!(saved.created_at, 10);
        assert_eq!(saved.updated_at, 20);
        assert_eq!(reopened.workflows(false).unwrap().len(), 1);
        reopened
            .db()
            .execute("UPDATE agents SET archived=1 WHERE id='coder'", [])
            .unwrap();
        assert!(reopened
            .patch_workflow(&row.id, 2, &json!({"description":"Invalid candidate"}), 30)
            .is_err());
        assert_eq!(reopened.workflow(&row.id).unwrap().revision, 2);
        assert!(reopened.archive_workflow(&row.id, 2, 30).unwrap().archived);
    }
}
