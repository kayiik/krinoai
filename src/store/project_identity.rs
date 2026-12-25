//! Durable Project identity: a stable id with a name and objective, plus optional
//! links to workspaces (folders), repositories or machines. Additive: a project is not
//! a folder, and existing workspaces keep working untouched. Folder-backed workspaces
//! without a project are projected as legacy projects.
use super::*;

const LINK_KINDS: [&str; 3] = ["workspace", "repository", "machine"];

impl Store {
    /// Project one workspace as a legacy project, once. Keyed on `legacy_workspace_id`,
    /// not on links, so unlinking later never causes a second projection.
    pub(crate) fn project_legacy_workspace_in(c: &Connection, workspace_id: i64, name: &str) -> Result<()> {
        // Managed workspaces (marked `managed`) are product-owned, never legacy projects.
        if c.query_row("SELECT managed FROM workspaces WHERE id=?1", [workspace_id], |r| r.get::<_, i64>(0))? != 0 {
            return Ok(());
        }
        let id = new_uuid();
        let now = now_ms();
        let added = c.execute(
            "INSERT OR IGNORE INTO project_identities(id,name,objective,origin,legacy_workspace_id,created_at,updated_at)
             VALUES(?1,?2,'','legacy',?3,?4,?4)",
            params![id, clip(name.trim(), 120), workspace_id, now],
        )?;
        if added > 0 {
            c.execute(
                "INSERT INTO project_links(id,project_id,kind,workspace_id,created_at) VALUES(?1,?2,'workspace',?3,?4)",
                params![new_uuid(), id, workspace_id, now],
            )?;
        }
        Ok(())
    }

    /// Project every non-assistant, non-managed workspace not yet projected (idempotent; used on open).
    pub(crate) fn backfill_legacy_projects_in(c: &Connection) -> Result<()> {
        let mut st = c.prepare(
            "SELECT w.id,w.name FROM workspaces w
             WHERE w.managed=0
               AND w.id NOT IN (SELECT workspace_id FROM agents WHERE builtin='assistant' AND workspace_id IS NOT NULL)
               AND NOT EXISTS (SELECT 1 FROM project_identities p WHERE p.legacy_workspace_id=w.id)
             ORDER BY w.id",
        )?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (workspace_id, name) in rows {
            Self::project_legacy_workspace_in(c, workspace_id, &name)?;
        }
        Ok(())
    }

    fn project_identity_in(c: &Connection, id: &str) -> Result<Value> {
        let mut project = c
            .query_row(
                "SELECT id,name,objective,origin,created_at,updated_at FROM project_identities WHERE id=?1",
                [id],
                |r| {
                    Ok(json!({"id": r.get::<_, String>(0)?, "name": r.get::<_, String>(1)?,
                        "objective": r.get::<_, String>(2)?, "origin": r.get::<_, String>(3)?,
                        "created_at": rfc3339(r.get(4)?), "updated_at": rfc3339(r.get(5)?)}))
                },
            )
            .optional()?
            .ok_or_else(|| not_found(format!("No project {id}")))?;
        let mut st = c.prepare(
            "SELECT l.id,l.kind,l.workspace_id,l.target,w.path FROM project_links l
             LEFT JOIN workspaces w ON w.id=l.workspace_id WHERE l.project_id=?1 ORDER BY l.created_at,l.id",
        )?;
        let links = st
            .query_map([id], |r| {
                Ok(json!({"id": r.get::<_, String>(0)?, "kind": r.get::<_, String>(1)?,
                    "workspace_id": r.get::<_, Option<i64>>(2)?, "target": r.get::<_, Option<String>>(3)?,
                    "path": r.get::<_, Option<String>>(4)?}))
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        project["links"] = Value::Array(links);
        Ok(project)
    }

    /// All projects, oldest first, including legacy projections of existing workspaces (read-only).
    pub fn project_identities(&self) -> Result<Vec<Value>> {
        let c = self.db();
        let ids = c
            .prepare("SELECT id FROM project_identities ORDER BY created_at,id")?
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        ids.iter().map(|id| Self::project_identity_in(&c, id)).collect()
    }

    pub fn project_identity(&self, id: &str) -> Result<Value> {
        Self::project_identity_in(&self.db(), id)
    }

    /// Create a project with a name and objective and no links.
    pub fn create_project_identity(&self, name: &str, objective: &str, actor: &str) -> Result<Value> {
        let name = name.trim();
        if name.is_empty() {
            return Err(bad("A project needs a name"));
        }
        let project = self.tx(|c| {
            let id = new_uuid();
            let now = now_ms();
            c.execute(
                "INSERT INTO project_identities(id,name,objective,origin,created_at,updated_at) VALUES(?1,?2,?3,'created',?4,?4)",
                params![id, clip(name, 120), clip(objective.trim(), 2000), now],
            )?;
            Self::audit_in(c, actor, "project_identity.create", &id, "")?;
            Self::project_identity_in(c, &id)
        })?;
        self.notify();
        Ok(project)
    }

    /// Rename or re-describe a project; its id never changes.
    pub fn update_project_identity(&self, id: &str, name: Option<&str>, objective: Option<&str>, actor: &str) -> Result<Value> {
        if name.is_none() && objective.is_none() {
            return self.project_identity(id);
        }
        let project = self.tx(|c| {
            Self::project_identity_in(c, id)?;
            if let Some(n) = name.map(str::trim) {
                if n.is_empty() {
                    return Err(bad("A project needs a name"));
                }
                c.execute("UPDATE project_identities SET name=?2 WHERE id=?1", params![id, clip(n, 120)])?;
            }
            if let Some(o) = objective {
                c.execute("UPDATE project_identities SET objective=?2 WHERE id=?1", params![id, clip(o.trim(), 2000)])?;
            }
            c.execute("UPDATE project_identities SET updated_at=?2 WHERE id=?1", params![id, now_ms()])?;
            Self::audit_in(c, actor, "project_identity.update", id, "")?;
            Self::project_identity_in(c, id)
        })?;
        self.notify();
        Ok(project)
    }

    /// Link a project to a workspace (`workspace_id`), or to a repository or machine (`target`).
    pub fn link_project_identity(&self, id: &str, kind: &str, workspace_id: Option<i64>, target: Option<&str>, actor: &str) -> Result<Value> {
        if !LINK_KINDS.contains(&kind) {
            return Err(bad("kind must be workspace, repository or machine"));
        }
        let target = target.map(str::trim).filter(|t| !t.is_empty());
        if kind == "workspace" {
            if workspace_id.is_none() || target.is_some() {
                return Err(bad("A workspace link needs workspace_id and no target"));
            }
        } else if target.is_none() || workspace_id.is_some() || target.is_some_and(|t| t.contains('\0') || t.len() > 1024) {
            return Err(bad("A repository or machine link needs a target and no workspace_id"));
        }
        let project = self.tx(|c| {
            Self::project_identity_in(c, id)?;
            if let Some(ws) = workspace_id {
                let known: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=?1)", [ws], |r| r.get(0))?;
                if !known {
                    return Err(not_found("No workspace"));
                }
            }
            if let Some(ws) = workspace_id {
                // A managed private workspace belongs to exactly one project: its owner.
                let foreign: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM workspaces w WHERE w.id=?1 AND w.managed=1
                       AND COALESCE(w.owner_project_id,'')<>?2)",
                    params![ws, id],
                    |r| r.get(0),
                )?;
                if foreign {
                    return Err(conflict("WORKSPACE_OWNED", "That private workspace belongs to another project"));
                }
            }
            let dup: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_links WHERE project_id=?1 AND kind=?2
                   AND COALESCE(workspace_id,0)=COALESCE(?3,0) AND COALESCE(target,'')=COALESCE(?4,''))",
                params![id, kind, workspace_id, target],
                |r| r.get(0),
            )?;
            if dup {
                return Err(conflict("ALREADY_LINKED", "That link already exists"));
            }
            c.execute(
                "INSERT INTO project_links(id,project_id,kind,workspace_id,target,created_at) VALUES(?1,?2,?3,?4,?5,?6)",
                params![new_uuid(), id, kind, workspace_id, target, now_ms()],
            )?;
            Self::audit_in(c, actor, "project_identity.link", id, kind)?;
            Self::project_identity_in(c, id)
        })?;
        self.notify();
        Ok(project)
    }

    pub fn unlink_project_identity(&self, id: &str, link_id: &str, actor: &str) -> Result<Value> {
        let project = self.tx(|c| {
            Self::project_identity_in(c, id)?;
            // A project's own managed workspace link is fixed: it is how history and grants stay attached.
            let own_managed: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM project_links l JOIN workspaces w ON w.id=l.workspace_id
                   WHERE l.id=?1 AND l.project_id=?2 AND w.managed=1 AND w.owner_project_id=?2)",
                params![link_id, id],
                |r| r.get(0),
            )?;
            if own_managed {
                return Err(conflict("MANAGED_LINK_FIXED", "A project's private workspace cannot be unlinked"));
            }
            if c.execute("DELETE FROM project_links WHERE id=?1 AND project_id=?2", params![link_id, id])? == 0 {
                return Err(not_found("No such link"));
            }
            Self::audit_in(c, actor, "project_identity.unlink", id, link_id)?;
            Self::project_identity_in(c, id)
        })?;
        self.notify();
        Ok(project)
    }

    /// Give a folder-less project its own private, Krino-managed workspace, once. The folder
    /// is `<data dir>/projects/<project id>`: keyed on the immutable id, so renaming the
    /// project touches neither disk nor grants. The workspace row is inserted already marked
    /// `managed` (never through `workspace_id_in`, which would project it as a legacy
    /// project) and linked in the same transaction. Idempotent: returns the workspace the
    /// project already has. A project that already has a folder keeps it and gets no second one.
    /// Rule: when a project later also gains a real folder link, its managed workspace stays
    /// the execution location (managed links sort first); the real folder is an extra link.
    pub fn ensure_project_workspace(&self, id: &str, actor: &str) -> Result<i64> {
        // The id is a UUID we minted, but it is also a path segment: refuse anything else.
        if id.is_empty() || !id.chars().all(|ch| ch.is_ascii_hexdigit() || ch == '-') {
            return Err(bad("Invalid project id"));
        }
        let ws = self.tx(|c| {
            let name: String = c
                .query_row("SELECT name FROM project_identities WHERE id=?1", [id], |r| r.get(0))
                .optional()?
                .ok_or_else(|| not_found(format!("No project {id}")))?;
            let dir = self.root.join("projects").join(id);
            // The owner is durable on the workspace row, not "whoever links it".
            let owned: Option<i64> =
                c.query_row("SELECT id FROM workspaces WHERE owner_project_id=?1", [id], |r| r.get(0)).optional()?;
            if let Some(ws) = owned {
                // Heal a private folder deleted from disk, and the owner's link if it is somehow missing.
                std::fs::create_dir_all(&dir)?;
                let linked: bool = c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM project_links WHERE project_id=?1 AND workspace_id=?2)",
                    params![id, ws],
                    |r| r.get(0),
                )?;
                if !linked {
                    c.execute(
                        "INSERT INTO project_links(id,project_id,kind,workspace_id,created_at) VALUES(?1,?2,'workspace',?3,?4)",
                        params![new_uuid(), id, ws, now_ms()],
                    )?;
                }
                return Ok(ws);
            }
            let folder_backed: Option<i64> = c
                .query_row(
                    "SELECT workspace_id FROM project_links WHERE project_id=?1 AND kind='workspace' ORDER BY created_at,id LIMIT 1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(ws) = folder_backed {
                return Ok(ws);
            }
            std::fs::create_dir_all(&dir)?;
            let folder = Self::canonical_folder(&dir.to_string_lossy())?;
            let taken: Option<(i64, i64)> = c
                .query_row("SELECT id,managed FROM workspaces WHERE path=?1", [&folder], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            let now = now_ms();
            let ws = match taken {
                Some((_, 0)) => return Err(conflict("WORKSPACE_PATH_TAKEN", "That private folder is already a regular project")),
                // A path-keyed row whose owner is not this project (it would have been found above) is never reused.
                Some(_) => return Err(conflict("WORKSPACE_OWNED", "That private workspace belongs to another project")),
                None => {
                    c.execute(
                        "INSERT INTO workspaces(path,name,created_at,managed,owner_project_id) VALUES(?1,?2,?3,1,?4)",
                        params![folder, clip(&name, 120), now, id],
                    )?;
                    c.last_insert_rowid()
                }
            };
            c.execute(
                "INSERT INTO project_links(id,project_id,kind,workspace_id,created_at) VALUES(?1,?2,'workspace',?3,?4)",
                params![new_uuid(), id, ws, now],
            )?;
            Self::audit_in(c, actor, "project_identity.workspace", id, &ws.to_string())?;
            Ok(ws)
        })?;
        self.notify();
        Ok(ws)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(s: &Store, dir: &tempfile::TempDir, name: &str) -> i64 {
        let p = dir.path().join(name);
        std::fs::create_dir_all(&p).unwrap();
        s.workspace_id(p.to_str().unwrap()).unwrap()
    }

    #[test]
    fn project_without_links_keeps_id_across_rename_and_reopen() {
        let (s, dir) = test_store();
        let p = s.create_project_identity("  Launch  ", "Ship v1", "operator").unwrap();
        let id = p["id"].as_str().unwrap().to_owned();
        assert_eq!(p["name"], "Launch");
        assert_eq!(p["links"], json!([]));
        let renamed = s.update_project_identity(&id, Some("Launch 2"), None, "operator").unwrap();
        assert_eq!(renamed["id"], id.as_str());
        assert_eq!(renamed["objective"], "Ship v1");
        assert!(s.update_project_identity(&id, Some("  "), None, "operator").is_err());
        drop(s);
        let s = Store::open(&dir.path().join("state")).unwrap();
        let again = s.project_identity(&id).unwrap();
        assert_eq!(again["name"], "Launch 2");
        assert_eq!(again["id"], id.as_str());
        assert!(s.project_identity("missing").is_err());
    }

    #[test]
    fn links_to_workspaces_repositories_and_machines() {
        let (s, dir) = test_store();
        let a = workspace(&s, &dir, "a");
        let b = workspace(&s, &dir, "b");
        let id = s.create_project_identity("Multi", "", "operator").unwrap()["id"].as_str().unwrap().to_owned();
        s.link_project_identity(&id, "workspace", Some(a), None, "operator").unwrap();
        s.link_project_identity(&id, "workspace", Some(b), None, "operator").unwrap();
        s.link_project_identity(&id, "repository", None, Some("https://example.test/org/repo"), "operator").unwrap();
        let p = s.link_project_identity(&id, "machine", None, Some("build-box"), "operator").unwrap();
        assert_eq!(p["links"].as_array().unwrap().len(), 4);
        assert_eq!(s.link_project_identity(&id, "machine", None, Some("build-box"), "operator").unwrap_err().code, "ALREADY_LINKED");
        assert!(s.link_project_identity(&id, "workspace", Some(999), None, "operator").is_err());
        assert!(s.link_project_identity(&id, "workspace", None, Some("x"), "operator").is_err());
        assert!(s.link_project_identity(&id, "repository", Some(a), None, "operator").is_err());
        assert!(s.link_project_identity(&id, "folder", None, Some("x"), "operator").is_err());
        let link = p["links"][3]["id"].as_str().unwrap().to_owned();
        let p = s.unlink_project_identity(&id, &link, "operator").unwrap();
        assert_eq!(p["links"].as_array().unwrap().len(), 3);
        assert!(s.unlink_project_identity(&id, &link, "operator").is_err());
        // Unlinking everything leaves a valid project with no links.
        let ids: Vec<String> = p["links"].as_array().unwrap().iter().map(|l| l["id"].as_str().unwrap().to_owned()).collect();
        let mut last = p;
        for l in ids {
            last = s.unlink_project_identity(&id, &l, "operator").unwrap();
        }
        assert_eq!(last["links"], json!([]));
        assert_eq!(last["id"], id.as_str());
    }

    #[test]
    fn existing_workspaces_project_as_legacy_projects_once() {
        let (s, dir) = test_store();
        let a = workspace(&s, &dir, "legacy-a");
        let first = s.project_identities().unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0]["origin"], "legacy");
        assert_eq!(first[0]["name"], "legacy-a");
        assert_eq!(first[0]["links"][0]["workspace_id"], a);
        assert_eq!(s.project_identities().unwrap(), first, "projection is idempotent and stable");
        // The workspace itself is untouched.
        assert_eq!(s.workspaces().unwrap().len(), 1);
    }

    #[test]
    fn pre_existing_database_migrates_without_loss() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let folder = dir.path().join("old");
        std::fs::create_dir_all(&folder).unwrap();
        let ws;
        {
            let s = Store::open(&state).unwrap();
            ws = s.workspace_id(folder.to_str().unwrap()).unwrap();
            let db = s.db();
            // Make this look like a database from before the feature.
            db.execute_batch("DROP TABLE project_links; DROP TABLE project_identities;").unwrap();
        }
        let s = Store::open(&state).unwrap();
        let workspaces = s.workspaces().unwrap();
        assert_eq!(workspaces.len(), 1);
        assert_eq!(workspaces[0]["id"], ws);
        let projects = s.project_identities().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["origin"], "legacy");
        assert_eq!(projects[0]["links"][0]["workspace_id"], ws);
        let id = projects[0]["id"].as_str().unwrap().to_owned();
        drop(s);
        let s = Store::open(&state).unwrap();
        assert_eq!(s.project_identities().unwrap().len(), 1);
        assert_eq!(s.project_identity(&id).unwrap()["links"][0]["workspace_id"], ws);
    }

    #[test]
    fn unlinking_a_legacy_project_does_not_project_the_workspace_again() {
        let (s, dir) = test_store();
        workspace(&s, &dir, "w");
        let first = s.project_identities().unwrap();
        assert_eq!(first.len(), 1);
        let id = first[0]["id"].as_str().unwrap().to_owned();
        let link = first[0]["links"][0]["id"].as_str().unwrap().to_owned();
        s.unlink_project_identity(&id, &link, "operator").unwrap();
        assert_eq!(s.project_identities().unwrap().len(), 1);
        drop(s);
        let s = Store::open(&dir.path().join("state")).unwrap();
        let after = s.project_identities().unwrap();
        assert_eq!(after.len(), 1, "reopen must not re-project");
        assert_eq!(after[0]["id"], id.as_str());
        assert_eq!(after[0]["links"], json!([]));
    }

    #[test]
    fn assistant_workspace_is_not_projected() {
        let (s, dir) = test_store();
        s.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        assert_eq!(s.project_identities().unwrap().len(), 0);
        workspace(&s, &dir, "real");
        assert_eq!(s.project_identities().unwrap().len(), 1);
        let n: i64 = s.db().query_row("SELECT COUNT(*) FROM workspaces", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
        drop(s);
        let s = Store::open(&dir.path().join("state")).unwrap();
        assert_eq!(s.project_identities().unwrap().len(), 1, "migrate backfill skips the assistant");
    }

    #[test]
    fn migration_keeps_history_and_access_boundaries_on_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let folder = dir.path().join("old");
        let extra = dir.path().join("extra");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        let (ws, session);
        {
            let s = Store::open(&state).unwrap();
            ws = s.workspace_id(folder.to_str().unwrap()).unwrap();
            s.set_workspace_allowed_dirs(ws, &[extra.to_string_lossy().to_string()], "operator").unwrap();
            session = s
                .create_session(NewSession {
                    name: "history".into(),
                    workspace: folder.to_string_lossy().to_string(),
                    origin: "launched",
                    tool: "copilot".into(),
                    permissions: "guarded".into(),
                    ..Default::default()
                })
                .unwrap()
                .id;
            // A database from before the feature: no project tables, no `managed` column.
            s.db()
                .execute_batch("DROP TABLE project_links; DROP TABLE project_identities; ALTER TABLE workspaces DROP COLUMN managed;")
                .unwrap();
        }
        let s = Store::open(&state).unwrap();
        let w = s.workspaces().unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(w[0]["id"], ws);
        assert_eq!(w[0]["allowed_dirs"].as_array().unwrap().len(), 1, "access boundary untouched");
        let owner: i64 = s.db().query_row("SELECT workspace_id FROM sessions WHERE id=?1", [&session], |r| r.get(0)).unwrap();
        assert_eq!(owner, ws, "history stays on the same workspace row");
        let projects = s.project_identities().unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(projects[0]["links"][0]["workspace_id"], ws);
        assert_eq!(projects[0]["links"][0]["path"], w[0]["path"]);
    }

    #[test]
    fn a_respelled_path_is_the_same_workspace_and_project() {
        let (s, dir) = test_store();
        let a = workspace(&s, &dir, "Case");
        let dotted = dir.path().join("Case").join("..").join("Case");
        assert_eq!(s.workspace_id(dotted.to_str().unwrap()).unwrap(), a);
        assert_eq!(s.project_identities().unwrap().len(), 1);
    }

    #[test]
    fn managed_workspaces_are_never_projected_as_legacy_projects() {
        let (s, dir) = test_store();
        workspace(&s, &dir, "real");
        let managed = dir.path().join("managed");
        std::fs::create_dir_all(&managed).unwrap();
        let id = s.workspace_id(managed.to_str().unwrap()).unwrap();
        // Simulate a future managed workspace: marked, with no projection.
        s.db().execute("UPDATE workspaces SET managed=1 WHERE id=?1", [id]).unwrap();
        s.db().execute("DELETE FROM project_links WHERE workspace_id=?1", [id]).unwrap();
        s.db().execute("DELETE FROM project_identities WHERE legacy_workspace_id=?1", [id]).unwrap();
        assert_eq!(s.project_identities().unwrap().len(), 1);
        drop(s);
        let s = Store::open(&dir.path().join("state")).unwrap();
        let projects = s.project_identities().unwrap();
        assert_eq!(projects.len(), 1, "migrate backfill skips managed workspaces");
        assert_eq!(projects[0]["name"], "real");
        Store::project_legacy_workspace_in(&s.db(), id, "managed").unwrap();
        assert_eq!(s.project_identities().unwrap().len(), 1, "one-shot projection skips managed too");
        assert_eq!(s.workspaces().unwrap().len(), 2, "the workspace itself is untouched");
    }

    #[test]
    fn folderless_project_gets_one_stable_managed_workspace() {
        let (s, dir) = test_store();
        let extra = dir.path().join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        let legacy_ws = workspace(&s, &dir, "legacy");
        let folderless = s.create_project_identity("Quiet launch", "", "operator").unwrap()["id"].as_str().unwrap().to_owned();
        let ws = s.ensure_project_workspace(&folderless, "operator").unwrap();
        assert_eq!(s.ensure_project_workspace(&folderless, "operator").unwrap(), ws, "idempotent: same workspace");
        let (managed, path): (i64, String) =
            s.db().query_row("SELECT managed,path FROM workspaces WHERE id=?1", [ws], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(managed, 1, "marked managed by the insert itself");
        let expected = std::fs::canonicalize(s.root.join("projects").join(&folderless)).unwrap();
        assert_eq!(std::path::Path::new(&path), expected, "deterministic folder under the data dir");
        let n: i64 = s.db().query_row("SELECT COUNT(*) FROM workspaces WHERE managed=1", [], |r| r.get(0)).unwrap();
        assert_eq!(n, 1);
        // Grants and history on the private workspace.
        s.set_workspace_allowed_dirs(ws, &[extra.to_string_lossy().to_string()], "operator").unwrap();
        let grants = Store::workspace_allowed_dirs_in(&s.db(), ws).unwrap();
        assert_eq!(grants.len(), 1);
        let session = s
            .create_session(NewSession {
                name: "history".into(),
                workspace: path.clone(),
                origin: "launched",
                tool: "copilot".into(),
                permissions: "guarded".into(),
                ..Default::default()
            })
            .unwrap()
            .id;
        // Rename: nothing on disk or in grants changes.
        s.update_project_identity(&folderless, Some("Renamed launch"), None, "operator").unwrap();
        drop(s);
        let s = Store::open(&dir.path().join("state")).unwrap();
        let projects = s.project_identities().unwrap();
        assert_eq!(projects.len(), 2, "exactly two project identities");
        assert_eq!(projects.iter().filter(|p| p["origin"] == "legacy").count(), 1, "no legacy projection of the managed folder");
        let mine = s.project_identity(&folderless).unwrap();
        assert_eq!(mine["name"], "Renamed launch");
        assert_eq!(mine["links"].as_array().unwrap().len(), 1);
        assert_eq!(mine["links"][0]["workspace_id"], ws);
        assert_eq!(s.ensure_project_workspace(&folderless, "operator").unwrap(), ws, "same workspace after restart");
        assert!(expected.is_dir());
        assert_eq!(Store::workspace_allowed_dirs_in(&s.db(), ws).unwrap(), grants, "same grants");
        let owner: i64 = s.db().query_row("SELECT workspace_id FROM sessions WHERE id=?1", [&session], |r| r.get(0)).unwrap();
        assert_eq!(owner, ws, "same session/history attachment");
        let legacy = projects.iter().find(|p| p["origin"] == "legacy").unwrap();
        assert_eq!(legacy["links"][0]["workspace_id"], legacy_ws);
        // Two folderless projects never share a workspace.
        let other = s.create_project_identity("Other", "", "operator").unwrap()["id"].as_str().unwrap().to_owned();
        assert_ne!(s.ensure_project_workspace(&other, "operator").unwrap(), ws);
        assert_eq!(s.project_identities().unwrap().len(), 3);
        // A project that already has a folder keeps it and gains no second workspace.
        let legacy_id = legacy["id"].as_str().unwrap();
        assert_eq!(s.ensure_project_workspace(legacy_id, "operator").unwrap(), legacy_ws);
        assert!(s.ensure_project_workspace("missing", "operator").is_err());
        assert!(s.ensure_project_workspace("../x", "operator").is_err());
        // A deleted private folder is healed on the idempotent path.
        std::fs::remove_dir_all(&expected).unwrap();
        assert_eq!(s.ensure_project_workspace(&folderless, "operator").unwrap(), ws);
        assert!(expected.is_dir());
        // A managed workspace cannot be linked to another project.
        let err = s.link_project_identity(&other, "workspace", Some(ws), None, "operator").unwrap_err();
        assert_eq!(err.code, "WORKSPACE_OWNED");
        // The owner's link cannot be removed, and the workspace cannot move to another project.
        let link: String = s.db().query_row("SELECT id FROM project_links WHERE workspace_id=?1", [ws], |r| r.get(0)).unwrap();
        assert_eq!(s.unlink_project_identity(&folderless, &link, "operator").unwrap_err().code, "MANAGED_LINK_FIXED");
        assert_eq!(s.link_project_identity(&other, "workspace", Some(ws), None, "operator").unwrap_err().code, "WORKSPACE_OWNED");
        // Same after the link row is gone by other means: ownership is a durable column, not a link.
        s.db().execute("DELETE FROM project_links WHERE id=?1", [&link]).unwrap();
        assert_eq!(s.link_project_identity(&other, "workspace", Some(ws), None, "operator").unwrap_err().code, "WORKSPACE_OWNED");
        assert_eq!(s.ensure_project_workspace(&folderless, "operator").unwrap(), ws, "owner re-links its own workspace");
        drop(s);
        let s = Store::open(&dir.path().join("state")).unwrap();
        let owner_rows: i64 = s.db().query_row("SELECT COUNT(*) FROM workspaces WHERE managed=1", [], |r| r.get(0)).unwrap();
        assert_eq!(owner_rows, 2, "one managed workspace per folderless project");
        let mine = s.project_identity(&folderless).unwrap();
        assert_eq!(mine["links"].as_array().unwrap().len(), 1);
        assert_eq!(mine["links"][0]["workspace_id"], ws);
        assert_eq!(Store::workspace_allowed_dirs_in(&s.db(), ws).unwrap(), grants);
        let owner: i64 = s.db().query_row("SELECT workspace_id FROM sessions WHERE id=?1", [&session], |r| r.get(0)).unwrap();
        assert_eq!(owner, ws);
        let theirs = s.project_identity(&other).unwrap();
        let theirs_managed = theirs["links"].as_array().unwrap().iter().filter(|l| l["workspace_id"] == ws).count();
        assert_eq!(theirs_managed, 0, "the other project never got this workspace");
    }

    #[test]
    fn managed_workspaces_are_hidden_from_pickers_but_not_from_access_or_lookups() {
        let (s, dir) = test_store();
        workspace(&s, &dir, "real");
        let id = s.create_project_identity("Private", "", "operator").unwrap()["id"].as_str().unwrap().to_owned();
        let ws = s.ensure_project_workspace(&id, "operator").unwrap();
        let desk_rows = s.workspaces().unwrap();
        assert_eq!(desk_rows.len(), 2, "desk state keeps the managed row so ids and paths resolve");
        let row = desk_rows.iter().find(|w| w["id"] == ws).unwrap();
        assert_eq!(row["managed"], true);
        assert_eq!(row["name"], "Private", "named after its project, not the uuid folder");
        assert!(desk_rows.iter().filter(|w| w["managed"] == false).count() == 1);
        s.update_project_identity(&id, Some("Renamed"), None, "operator").unwrap();
        assert_eq!(s.workspaces().unwrap().iter().find(|w| w["id"] == ws).unwrap()["name"], "Renamed");
        assert_eq!(s.projects().unwrap().len(), 1, "Projects page feed hides the managed folder");
        let all = s.projects_including_managed().unwrap();
        assert_eq!(all.len(), 2, "lookups by id still resolve it");
        assert!(all.iter().any(|p| p["id"] == ws));
        // Access enumerations still include it: grants must not silently drop a workspace.
        let before = Store::execution_authority_in(&s.db(), "channel:all").unwrap();
        let extra = dir.path().join("extra");
        std::fs::create_dir_all(&extra).unwrap();
        s.set_workspace_allowed_dirs(ws, &[extra.to_string_lossy().to_string()], "operator").unwrap();
        assert_ne!(Store::execution_authority_in(&s.db(), "channel:all").unwrap(), before, "managed grants count toward channel authority");
        assert_eq!(Store::workspace_allowed_dirs_in(&s.db(), ws).unwrap().len(), 1);
    }

    #[test]
    fn empty_update_changes_nothing() {
        let (s, _dir) = test_store();
        let p = s.create_project_identity("Same", "obj", "operator").unwrap();
        let id = p["id"].as_str().unwrap();
        let audits = |s: &Store| -> i64 {
            s.db().query_row("SELECT COUNT(*) FROM audit WHERE action='project_identity.update'", [], |r| r.get(0)).unwrap()
        };
        let before = audits(&s);
        assert_eq!(s.update_project_identity(id, None, None, "operator").unwrap(), p);
        assert_eq!(audits(&s), before);
    }

    #[test]
    fn project_list_with_managed_names_a_logical_project_by_its_current_name() {
        let (s, dir) = test_store();
        let folder = workspace(&s, &dir, "folder");
        let id = s.create_project_identity("Quiet launch", "", "operator").unwrap()["id"].as_str().unwrap().to_owned();
        let ws = s.ensure_project_workspace(&id, "operator").unwrap();
        s.update_project_identity(&id, Some("Loud launch"), None, "operator").unwrap();
        // The folder picker never sees the private workspace.
        let plain = s.projects().unwrap();
        assert_eq!(plain.len(), 1);
        assert_eq!(plain[0]["id"], folder);
        assert_eq!(plain[0]["managed"], false);
        // The full list names it by the project (renamed), flagged managed, and resolves by id.
        let all = s.projects_including_managed().unwrap();
        let logical = all.iter().find(|p| p["id"] == ws).unwrap();
        assert_eq!(logical["name"], "Loud launch");
        assert_eq!(logical["managed"], true);
        assert_eq!(all.len(), 2);
    }
}
