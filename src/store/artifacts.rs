//! First-class mission deliverables stored on disk under `<state>/artifacts/` so local and remote
//! agents can pass files, patches, and reports cleanly across machines.
use super::*;
use std::path::PathBuf;

pub const MAX_ARTIFACT_BYTES: usize = 10 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
pub struct ArtifactRow {
    pub id: String,
    pub workspace_id: i64,
    pub task_id: Option<i64>,
    pub session_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub mime: String,
    pub size_bytes: i64,
    pub sha256: String,
    pub created_by: String,
    pub created_at: String,
}

fn sanitize_filename(name: &str) -> Result<String> {
    let base = Path::new(name.trim())
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.');
    if trimmed.is_empty() || trimmed.len() > 160 {
        return Err(bad("Artifact name must be a short file name (1-160 characters)"));
    }
    Ok(trimmed.to_owned())
}

fn artifact_row(r: &rusqlite::Row) -> rusqlite::Result<(ArtifactRow, String)> {
    Ok((
        ArtifactRow {
            id: r.get(0)?,
            workspace_id: r.get(1)?,
            task_id: r.get(2)?,
            session_id: r.get(3)?,
            name: r.get(4)?,
            kind: r.get(5)?,
            mime: r.get(6)?,
            size_bytes: r.get(7)?,
            sha256: r.get(8)?,
            created_by: r.get(10)?,
            created_at: rfc3339(r.get(11)?),
        },
        r.get(9)?,
    ))
}

const ARTIFACT_COLS: &str =
    "id,workspace_id,task_id,session_id,name,kind,mime,size_bytes,sha256,storage_path,created_by,created_at";

impl Store {
    pub fn save_artifact(
        &self,
        workspace_id: i64,
        task_id: Option<i64>,
        session_id: Option<&str>,
        name: &str,
        kind: &str,
        mime: &str,
        bytes: &[u8],
        actor: &str,
    ) -> Result<ArtifactRow> {
        if bytes.len() > MAX_ARTIFACT_BYTES {
            return Err(bad("Artifact exceeds the 10 MiB limit"));
        }
        let kind = match kind.trim() {
            "" => "file",
            k @ ("file" | "patch" | "report" | "log" | "bundle") => k,
            _ => return Err(bad("Artifact kind must be file, patch, report, log or bundle")),
        };
        let safe_name = sanitize_filename(name)?;
        let mime = if mime.trim().is_empty() { "application/octet-stream" } else { mime.trim() };
        let id = format!("art_{}", random_alnum(12));
        let digest = sha256_bytes(bytes);
        let dir = self.root.join("artifacts").join(&id);
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(&safe_name);
        std::fs::write(&path, bytes)?;
        let storage_path = path.to_string_lossy().into_owned();
        let now = now_ms();
        let inserted = self.tx(|c| {
            c.execute(
                "INSERT INTO artifacts(id,workspace_id,task_id,session_id,name,kind,mime,size_bytes,sha256,storage_path,created_by,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![
                    id,
                    workspace_id,
                    task_id,
                    session_id,
                    safe_name,
                    kind,
                    mime,
                    bytes.len() as i64,
                    digest,
                    storage_path,
                    actor,
                    now
                ],
            )?;
            Self::audit_in(c, actor, "artifact.save", &id, &format!("{kind} {safe_name} ({} bytes)", bytes.len()))?;
            Ok(ArtifactRow {
                id: id.clone(),
                workspace_id,
                task_id,
                session_id: session_id.map(str::to_owned),
                name: safe_name,
                kind: kind.to_owned(),
                mime: mime.to_owned(),
                size_bytes: bytes.len() as i64,
                sha256: digest,
                created_by: actor.to_owned(),
                created_at: rfc3339(now),
            })
        });
        if inserted.is_err() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        inserted
    }

    pub fn list_artifacts(&self, workspace_id: Option<i64>, task_id: Option<i64>) -> Result<Vec<ArtifactRow>> {
        let db = self.db();
        let (sql, param): (String, Vec<rusqlite::types::Value>) = match (workspace_id, task_id) {
            (Some(w), Some(t)) => (
                format!("SELECT {ARTIFACT_COLS} FROM artifacts WHERE workspace_id=?1 AND task_id=?2 ORDER BY created_at DESC, rowid DESC LIMIT 200"),
                vec![w.into(), t.into()],
            ),
            (Some(w), None) => (
                format!("SELECT {ARTIFACT_COLS} FROM artifacts WHERE workspace_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT 200"),
                vec![w.into()],
            ),
            (None, Some(t)) => (
                format!("SELECT {ARTIFACT_COLS} FROM artifacts WHERE task_id=?1 ORDER BY created_at DESC, rowid DESC LIMIT 200"),
                vec![t.into()],
            ),
            (None, None) => (
                format!("SELECT {ARTIFACT_COLS} FROM artifacts ORDER BY created_at DESC, rowid DESC LIMIT 200"),
                vec![],
            ),
        };
        let mut st = db.prepare(&sql)?;
        let rows = st
            .query_map(rusqlite::params_from_iter(param), artifact_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().map(|(row, _)| row).collect())
    }

    pub fn get_artifact(&self, id: &str) -> Result<(ArtifactRow, Vec<u8>)> {
        let db = self.db();
        let (row, storage) = db
            .query_row(
                &format!("SELECT {ARTIFACT_COLS} FROM artifacts WHERE id=?1"),
                [id],
                artifact_row,
            )
            .optional()?
            .ok_or_else(|| not_found(format!("No artifact {id}")))?;
        let base = std::fs::canonicalize(self.root.join("artifacts"))?;
        let path = std::fs::canonicalize(&storage)
            .map_err(|_| not_found(format!("Artifact {id} bytes are missing")))?;
        if !path.starts_with(&base) {
            return Err(bad("Artifact path escapes the state artifacts directory"));
        }
        let bytes = std::fs::read(&path)?;
        if sha256_bytes(&bytes) != row.sha256 {
            return Err(internal(format!("Artifact {id} failed SHA-256 integrity check")));
        }
        Ok((row, bytes))
    }

    /// Collect upstream dependency artifacts for a task (used to stage files locally or inline
    /// compact summaries for remote server agents).
    pub fn upstream_artifacts(&self, task_id: i64) -> Result<Vec<(ArtifactRow, Vec<u8>)>> {
        let dep_ids: Vec<i64> = {
            let db = self.db();
            let mut st = db.prepare("SELECT depends_on FROM task_deps WHERE task_id=?1 ORDER BY depends_on")?;
            let mut ids = st
                .query_map([task_id], |r| r.get(0))?
                .collect::<std::result::Result<Vec<i64>, _>>()?;
            if let Some(parent) = db
                .query_row("SELECT parent_id FROM tasks WHERE id=?1", [task_id], |r| r.get::<_, Option<i64>>(0))
                .optional()?
                .flatten()
            {
                if !ids.contains(&parent) {
                    ids.push(parent);
                }
            }
            ids
        };
        let mut out = Vec::new();
        for dep in dep_ids {
            for art in self.list_artifacts(None, Some(dep))? {
                if let Ok(pair) = self.get_artifact(&art.id) {
                    out.push(pair);
                }
            }
        }
        Ok(out)
    }

    /// Write upstream artifacts into `<dest_dir>/<task-code>/<name>` and return the written paths.
    pub fn materialize_upstream_artifacts(&self, task_id: i64, dest_dir: &Path) -> Result<Vec<(ArtifactRow, PathBuf)>> {
        let items = self.upstream_artifacts(task_id)?;
        let mut written = Vec::new();
        for (row, bytes) in items {
            let folder = dest_dir.join(
                row.task_id
                    .map(|id| format!("T-{id}"))
                    .unwrap_or_else(|| "shared".into()),
            );
            std::fs::create_dir_all(&folder)?;
            let target = folder.join(&row.name);
            std::fs::write(&target, &bytes)?;
            written.push((row, target));
        }
        Ok(written)
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(bytes);
    format!("{:x}", h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn artifacts_round_trip_and_materialize_for_downstream_tasks() {
        let (s, d) = test_store();
        let ws = s.workspace_id(&d.path().to_string_lossy()).unwrap();
        let tasks = s
            .create_tasks(vec![
                NewTask { workspace: d.path().to_string_lossy().into(), title: "Produce spec".into(), priority: "p2".into(), created_by: "operator".into(), ..Default::default() },
                NewTask { workspace: d.path().to_string_lossy().into(), title: "Implement spec".into(), priority: "p2".into(), created_by: "operator".into(), ..Default::default() },
            ])
            .unwrap();
        s.db()
            .execute("INSERT INTO task_deps(task_id,depends_on) VALUES(?1,?2)", params![tasks[1].id, tasks[0].id])
            .unwrap();

        let saved = s
            .save_artifact(ws, Some(tasks[0].id), None, "../design.patch", "patch", "text/x-diff", b"diff --git a/a b/a\n", "opencode-server")
            .unwrap();
        assert_eq!(saved.name, "design.patch");
        assert_eq!(saved.kind, "patch");
        let (got, bytes) = s.get_artifact(&saved.id).unwrap();
        assert_eq!(got.sha256, saved.sha256);
        assert_eq!(bytes, b"diff --git a/a b/a\n");

        let staging = d.path().join("inputs");
        let materialized = s.materialize_upstream_artifacts(tasks[1].id, &staging).unwrap();
        assert_eq!(materialized.len(), 1);
        assert_eq!(std::fs::read(&materialized[0].1).unwrap(), b"diff --git a/a b/a\n");
    }
}
