//! First-run onboarding: one primary runtime plus the starter cards the operator picked.
//! Detection is read-only (see the web scan endpoint); everything here happens in one
//! transaction so a half-applied desk can never exist.
use super::*;

fn starter_addons(raw: &Value) -> Result<Vec<String>> {
    match raw.get("addons") {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .ok_or_else(|| bad("Starter add-ons must be a list of add-on ids"))
            })
            .collect(),
        Some(_) => Err(bad("Starter add-ons must be a list of add-on ids")),
    }
}

impl Store {
    fn onboarding_starter_spec(c: &Connection, raw: &Value, primary: &str) -> Result<StarterSpec> {
        let template = req_str(raw, "template")?;
        if Self::starter_template(template).is_none() {
            return Err(bad(format!("Unknown starter template \"{template}\"")));
        }
        let text = |field: &str, limit: usize| -> Result<Option<String>> {
            match raw.get(field) {
                None | Some(Value::Null) => Ok(None),
                Some(value) => {
                    let text = value
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| bad(format!("Starter {field} must be text")))?;
                    if text.chars().count() > limit {
                        return Err(bad(format!("Starter {field} is too long")));
                    }
                    Ok(Some(text.to_owned()))
                }
            }
        };
        let runtime = match raw.get("runtime").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(id) => id.to_owned(),
            None => primary.to_owned(),
        };
        let model = text("model", 200)?;
        if let Some(model) = &model {
            parse_model_spec_with(Some(model), &Self::tier_names_in(c))?;
        }
        Ok(StarterSpec {
            template: template.to_owned(),
            name: text("name", 60)?,
            role: text("role", 400)?,
            instructions: text("instructions", 20_000)?,
            runtime,
            model,
            permissions: text("permissions", 32)?,
            addons: starter_addons(raw)?,
        })
    }

    /// Apply the wizard once. Existing desks are migrated to `applied` and get a 409.
    pub fn apply_onboarding(&self, body: &Value, actor: &str) -> Result<Value> {
        let primary = body
            .get("primary_runtime")
            .filter(|value| value.is_object())
            .ok_or_else(|| bad("Choose a primary runtime for the assistant"))?;
        let template = req_str(primary, "template")?;
        let name = primary
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or(template)
            .to_owned();
        let mut config = primary.get("config").cloned().unwrap_or_else(|| json!({}));
        if !config.is_object() {
            config = json!({});
        }
        if let Some(executable) = primary.get("executable").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()) {
            config["executable"] = json!(executable);
        }
        let mut runtime_body = json!({"name": name, "driver": template, "config": config});
        if let Some(tiers) = primary.get("tiers") {
            runtime_body["tiers"] = tiers.clone();
        }
        let raw_starters = match body.get("starters") {
            None | Some(Value::Null) => vec![],
            Some(Value::Array(items)) => items.clone(),
            Some(_) => return Err(bad("starters must be a list of agent cards")),
        };
        if raw_starters.len() > 3 {
            return Err(bad("Pick at most three starter agents"));
        }
        let assistant_root = self.root.join("assistant");
        let result = self.tx(|c| {
            let settings = Self::settings_in(c)?;
            if settings.onboarding_state == ONBOARDING_APPLIED {
                return Err(conflict(
                    "ONBOARDING_APPLIED",
                    "Setup is already complete. Add runtimes and agents from Settings.",
                ));
            }
            // Two phases: every runtime row exists before any agent is validated against it.
            // An existing instance (for example a configured OpenCode server) can be reused.
            let runtime_id = match primary.get("existing").and_then(Value::as_str).map(str::trim).filter(|id| !id.is_empty()) {
                Some(id) => {
                    Self::runtime_in(c, id)?;
                    id.to_owned()
                }
                None => Self::create_runtime_in(c, &runtime_body, actor)?,
            };
            let mut next = settings;
            next.default_tool = runtime_id.clone();
            next.onboarding_state = ONBOARDING_APPLIED.into();
            next.agent_seeding = if raw_starters.is_empty() {
                AGENT_SEEDING_ASSISTANT_ONLY.into()
            } else {
                AGENT_SEEDING_STARTERS.into()
            };
            next.onboarding_version = default_onboarding_version();
            Self::set_meta_in(c, "settings", &serde_json::to_string(&next)?)?;
            Self::ensure_assistant_in(c, &assistant_root, &runtime_id)?;
            let mut specs = Vec::with_capacity(raw_starters.len());
            for raw in &raw_starters {
                specs.push(Self::onboarding_starter_spec(c, raw, &runtime_id)?);
            }
            let mut agent_ids = Vec::with_capacity(specs.len());
            for spec in &specs {
                agent_ids.push(Self::seed_starter_in(c, spec, actor)?);
            }
            Self::audit_in(
                c,
                actor,
                "onboarding.apply",
                &runtime_id,
                &format!("runtimes: {runtime_id}; agents: {}", agent_ids.join(", ")),
            )?;
            Ok(json!({
                "runtime": runtime_id,
                "agents": agent_ids,
                "onboarding_state": next.onboarding_state,
                "agent_seeding": next.agent_seeding,
            }))
        })?;
        self.notify();
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn onboarding_is_one_transaction_and_cannot_run_twice() {
        let (s, d) = test_store();
        let body = json!({
            "primary_runtime": {"template": "opencode-acp", "name": "OpenCode (local)",
                                "executable": "C:\\Tools\\opencode.exe"},
            "starters": [
                {"template": "coder", "runtime": "opencode-local", "permissions": "guarded",
                 "addons": ["engineering"]}
            ]
        });
        let out = s.apply_onboarding(&body, "operator").unwrap();
        assert_eq!(out["runtime"], json!("opencode-local"));
        assert_eq!(out["agent_seeding"], json!(AGENT_SEEDING_STARTERS));
        let settings = s.settings().unwrap();
        assert_eq!(settings.onboarding_state, ONBOARDING_APPLIED);
        assert_eq!(settings.default_tool, "opencode-local");
        assert_eq!(s.agents(false).unwrap().len(), 2, "assistant plus one starter");
        assert_eq!(s.agent("coder").unwrap().tool, "opencode-local");
        assert!(s.agent("coder").unwrap().has_addon(crate::store::ENGINEERING));
        assert_eq!(s.assistant().unwrap().tool, "opencode-local");
        // Idempotent refusal: nothing is created on the second call.
        let err = s.apply_onboarding(&body, "operator").unwrap_err();
        assert_eq!(err.code, "ONBOARDING_APPLIED");
        assert_eq!(s.agents(false).unwrap().len(), 2);
        let _ = d;
    }

    #[test]
    fn assistant_only_onboarding_rejects_missions_until_a_worker_exists() {
        let (s, d) = test_store();
        let out = s
            .apply_onboarding(
                &json!({"primary_runtime": {"template": "copilot", "name": "Copilot"}}),
                "operator",
            )
            .unwrap();
        assert_eq!(out["agent_seeding"], json!(AGENT_SEEDING_ASSISTANT_ONLY));
        assert_eq!(s.agents(false).unwrap().len(), 1);
        let err = s
            .create_tasks(vec![NewTask {
                title: "Do the thing".into(),
                priority: "p2".into(),
                created_by: "operator".into(),
                workspace: d.path().to_string_lossy().to_string(),
                ..Default::default()
            }])
            .unwrap_err();
        assert_eq!(
            (err.code.as_str(), err.message.as_str()),
            ("NO_WORKER_AGENT", "Add an agent or pick one for this mission.")
        );
        // The wizard's own primary runtime is enough to make the desk usable once an agent exists.
        s.seed_starter(
            &StarterSpec {
                template: "coder".into(),
                name: None,
                role: None,
                instructions: None,
                runtime: out["runtime"].as_str().unwrap().into(),
                model: None,
                permissions: None,
                addons: vec![],
            },
            "operator",
        )
        .unwrap();
        s.create_tasks(vec![NewTask {
            title: "Do the thing".into(),
            priority: "p2".into(),
            created_by: "operator".into(),
            workspace: d.path().to_string_lossy().to_string(),
            ..Default::default()
        }])
        .unwrap();
    }

    #[test]
    fn a_runtime_created_for_onboarding_is_seeded_not_builtin() {
        let (s, _d) = test_store();
        s.apply_onboarding(
            &json!({"primary_runtime": {"template": "copilot", "name": "Copilot"}}),
            "operator",
        )
        .unwrap();
        assert!(!s.runtime("copilot").unwrap().builtin, "operator-created runtime is not seeded");
    }

    #[test]
    fn a_fresh_desk_starts_pending_with_no_runtimes() {
        let (s, _d) = test_store();
        assert!(s.runtimes().unwrap().is_empty(), "nothing is seeded before onboarding");
        let settings = s.settings().unwrap();
        assert_eq!(settings.onboarding_state, ONBOARDING_PENDING);
        assert_eq!(settings.agent_seeding, AGENT_SEEDING_UNSEEDED);
        assert_eq!(s.agents(false).unwrap().len(), 0);
    }

    #[test]
    fn a_bad_starter_rolls_back_the_runtime_and_the_assistant() {
        let (s, _d) = test_store();
        let err = s
            .apply_onboarding(
                &json!({
                    "primary_runtime": {"template": "copilot", "name": "Copilot"},
                    "starters": [{"template": "coder", "runtime": "deleted-runtime"}],
                }),
                "operator",
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(s.runtimes().unwrap().is_empty(), "the primary runtime was rolled back");
        assert_eq!(s.agents(false).unwrap().len(), 0, "the assistant and starter were rolled back");
        let settings = s.settings().unwrap();
        assert_eq!(settings.onboarding_state, ONBOARDING_PENDING);
        assert_eq!(settings.agent_seeding, AGENT_SEEDING_UNSEEDED);
        assert_eq!(s.verify_audit().unwrap(), Ok(0));
    }

    #[test]
    fn an_existing_desk_is_marked_applied_when_it_is_reopened() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("state");
        let s = Store::open(&root).unwrap();
        s.ensure_assistant(&root.join("assistant")).unwrap();
        // Simulate an install from before onboarding existed: it has agents, no migration guard
        // and settings that still say pending.
        {
            let db = s.db();
            db.execute("DELETE FROM meta WHERE key='onboarding_migrated'", []).unwrap();
            let mut value = serde_json::to_value(Store::settings_in(&db).unwrap()).unwrap();
            value["onboarding_state"] = json!(ONBOARDING_PENDING);
            value["agent_seeding"] = json!(AGENT_SEEDING_UNSEEDED);
            db.execute(
                "INSERT INTO meta(key,value) VALUES('settings',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![value.to_string()],
            )
            .unwrap();
        }
        drop(s);
        let s = Store::open(&root).unwrap();
        let settings = s.settings().unwrap();
        assert_eq!(settings.onboarding_state, ONBOARDING_APPLIED, "existing desks never see the wizard");
        assert_eq!(settings.agent_seeding, AGENT_SEEDING_STARTERS);
        assert!(
            s.apply_onboarding(&json!({"primary_runtime": {"template": "copilot", "name": "Copilot"}}), "operator")
                .is_err(),
            "the wizard cannot run twice"
        );
    }
}
