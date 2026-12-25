//! First-class mission deliverables stored on disk under `<state>/artifacts/` so local and remote
//! agents can pass files, patches, and reports cleanly across machines.
//!
//! Slice 3.9 (artifacts v2, ontology p.17/24): an artifact is one of
//! two kinds. A content artifact is a file or JSON value with a content
//! hash; an external reference is something that happened in another
//! system (system, external id / URL, verification result, idempotency
//! key) and has no content hash, no bytes and no storage path.
//! Artifacts are versioned: editing creates a new version (a new row)
//! with `supersedes_id` pointing at the previous one; old versions are
//! immutable (enforced by the `artifacts_immutable` trigger) and stay
//! addressable by id or by name + version. Every version records its
//! run-level provenance (`run_id` / `step_key`). Cross-project access
//! is by explicit, version-pinned, read-only grant (`artifact_grants`):
//! a run sees an out-of-project artifact only through a grant naming
//! its exact version.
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
    /// Slice 3.9: `content` or `external_reference`.
    pub kind2: String,
    /// Slice 3.9: the external reference JSON (system, external_id,
    /// url, verification, idempotency_key) for external references.
    pub reference: Option<Value>,
    /// Slice 3.9: the version in the chain (1 for the first save).
    pub version_no: i64,
    /// Slice 3.9: the previous version this one supersedes, if any.
    pub supersedes_id: Option<String>,
    /// Slice 3.9: run-level provenance — which run produced this version.
    pub run_id: Option<String>,
    /// Slice 3.9: run-level provenance — which step produced this version.
    pub step_key: Option<String>,
}

/// Slice 3.9: an external reference — something that happened in
/// another system, recorded as an artifact. It has no content hash,
/// because a git branch, a PR, a payment, a deployment, a published
/// link or a filing receipt is not a file.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ExternalReference {
    pub system: String,
    pub external_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

impl ExternalReference {
    pub fn validate(&self) -> Result<()> {
        let label = |value: &str, field: &str, max: usize| {
            if value.trim().is_empty() || value.len() > max || value.chars().any(char::is_control) {
                return Err(bad(format!("{field} must be 1..={max} characters without control characters")));
            }
            Ok(())
        };
        label(&self.system, "reference.system", 256)?;
        label(&self.external_id, "reference.external_id", 256)?;
        if let Some(url) = &self.url {
            label(url, "reference.url", 4096)?;
        }
        if let Some(key) = &self.idempotency_key {
            label(key, "reference.idempotency_key", 256)?;
        }
        Ok(())
    }
}

/// Slice 3.9: one cross-project grant — an explicit, read-only,
/// version-pinned grant of one artifact version to one child run.
#[derive(Clone, Debug, Serialize)]
pub struct ArtifactGrantRow {
    pub id: String,
    pub artifact_id: String,
    pub artifact_version: i64,
    pub grantee_run_id: String,
    pub granted_by: String,
    pub granted_at: String,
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
            kind2: r.get(12)?,
            reference: r
                .get::<_, Option<String>>(13)?
                .map(|s| serde_json::from_str(&s))
                .transpose()
                .map_err(|e| rusqlite::Error::FromSqlConversionFailure(13, rusqlite::types::Type::Text, Box::new(e)))?,
            version_no: r.get(14)?,
            supersedes_id: r.get(15)?,
            run_id: r.get(16)?,
            step_key: r.get(17)?,
        },
        r.get(9)?,
    ))
}

const ARTIFACT_COLS: &str =
    "id,workspace_id,task_id,session_id,name,kind,mime,size_bytes,sha256,storage_path,created_by,created_at,kind2,reference,version_no,supersedes_id,run_id,step_key";

fn artifact_grant_row(r: &rusqlite::Row) -> rusqlite::Result<ArtifactGrantRow> {
    Ok(ArtifactGrantRow {
        id: r.get(0)?,
        artifact_id: r.get(1)?,
        artifact_version: r.get(2)?,
        grantee_run_id: r.get(3)?,
        granted_by: r.get(4)?,
        granted_at: rfc3339(r.get(5)?),
    })
}

const ARTIFACT_GRANT_COLS: &str = "id,artifact_id,artifact_version,grantee_run_id,granted_by,granted_at";

/// Everything one artifact save needs, so the content and external
/// paths share one insert (and the engine can save inside its own
/// transaction).
pub(crate) struct SaveArtifactIn {
    pub workspace_id: i64,
    pub task_id: Option<i64>,
    pub session_id: Option<String>,
    pub name: String,
    pub kind: String,
    pub mime: String,
    pub bytes: Option<Vec<u8>>,
    pub kind2: &'static str,
    pub reference: Option<Value>,
    pub version_no: i64,
    pub supersedes_id: Option<String>,
    pub run_id: Option<String>,
    pub step_key: Option<String>,
    pub actor: String,
}

impl Store {
    pub(crate) fn save_artifact_row_in(
        c: &Connection,
        root: &Path,
        save: SaveArtifactIn,
    ) -> Result<ArtifactRow> {
        let SaveArtifactIn {
            workspace_id,
            task_id,
            session_id,
            name,
            kind,
            mime,
            bytes,
            kind2,
            reference,
            version_no,
            supersedes_id,
            run_id,
            step_key,
            actor,
        } = save;
        // Content artifacts write their bytes under artifacts/<id>/;
        // external references have no bytes and no storage path.
        let (id, digest, storage_path) = match (&bytes, kind2) {
            (Some(bytes), "content") => {
                let id = format!("art_{}", random_alnum(12));
                let dir = root.join("artifacts").join(&id);
                std::fs::create_dir_all(&dir)?;
                let path = dir.join(&name);
                std::fs::write(&path, bytes)?;
                (id, sha256_bytes(bytes), path.to_string_lossy().into_owned())
            }
            (None, "external_reference") => {
                (format!("art_{}", random_alnum(12)), String::new(), String::new())
            }
            _ => return Err(internal("artifact save mismatch between kind and bytes")),
        };
        let size = bytes.as_ref().map(|b| b.len() as i64).unwrap_or(0);
        let now = now_ms();
        let reference_json = reference.as_ref().map(Value::to_string);
        let inserted = (|| {
            c.execute(
                "INSERT INTO artifacts(id,workspace_id,task_id,session_id,name,kind,mime,size_bytes,sha256,storage_path,created_by,created_at,kind2,reference,version_no,supersedes_id,run_id,step_key)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
                params![
                    id,
                    workspace_id,
                    task_id,
                    session_id,
                    name,
                    kind,
                    mime,
                    size,
                    digest,
                    storage_path,
                    actor,
                    now,
                    kind2,
                    reference_json,
                    version_no,
                    supersedes_id,
                    run_id,
                    step_key,
                ],
            )?;
            Self::audit_in(c, &actor, "artifact.save", &id, &format!("{kind2} {name} v{version_no} ({size} bytes)"))?;
            Ok(ArtifactRow {
                id: id.clone(),
                workspace_id,
                task_id,
                session_id,
                name,
                kind,
                mime,
                size_bytes: size,
                sha256: digest,
                created_by: actor,
                created_at: rfc3339(now),
                kind2: kind2.to_owned(),
                reference,
                version_no,
                supersedes_id,
                run_id,
                step_key,
            })
        })();
        if inserted.is_err() && kind2 == "content" {
            let _ = std::fs::remove_dir_all(root.join("artifacts").join(&id));
        }
        inserted
    }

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
        let root = self.root.clone();
        self.tx(|c| {
            Self::save_artifact_row_in(
                c,
                &root,
                SaveArtifactIn {
                    workspace_id,
                    task_id,
                    session_id: session_id.map(str::to_owned),
                    name: safe_name,
                    kind: kind.to_owned(),
                    mime: mime.to_owned(),
                    bytes: Some(bytes.to_vec()),
                    kind2: "content",
                    reference: None,
                    version_no: 1,
                    supersedes_id: None,
                    run_id: None,
                    step_key: None,
                    actor: actor.to_owned(),
                },
            )
        })
    }

    /// Slice 3.9: save an external reference — something that happened
    /// in another system. It carries no bytes and no content hash;
    /// `kind` is the closest content label (a filing receipt is a
    /// report, a deployment a log); `kind2` is the real discriminator.
    pub fn save_external_reference(
        &self,
        workspace_id: i64,
        task_id: Option<i64>,
        session_id: Option<&str>,
        name: &str,
        kind: &str,
        reference: ExternalReference,
        actor: &str,
    ) -> Result<ArtifactRow> {
        reference.validate()?;
        let kind = match kind.trim() {
            "" => "report",
            k @ ("file" | "patch" | "report" | "log" | "bundle") => k,
            _ => return Err(bad("Artifact kind must be file, patch, report, log or bundle")),
        };
        let safe_name = sanitize_filename(name)?;
        let root = self.root.clone();
        let reference_json = serde_json::to_value(&reference)
            .map_err(|e| internal(format!("External reference does not serialize: {e}")))?;
        self.tx(|c| {
            Self::save_artifact_row_in(
                c,
                &root,
                SaveArtifactIn {
                    workspace_id,
                    task_id,
                    session_id: session_id.map(str::to_owned),
                    name: safe_name,
                    kind: kind.to_owned(),
                    mime: "application/json".to_owned(),
                    bytes: None,
                    kind2: "external_reference",
                    reference: Some(reference_json),
                    version_no: 1,
                    supersedes_id: None,
                    run_id: None,
                    step_key: None,
                    actor: actor.to_owned(),
                },
            )
        })
    }

    /// Slice 3.9: editing creates a new version. The previous version
    /// is untouched (immutable); the new row carries `version_no` + 1
    /// and `supersedes_id` pointing at it, and inherits its name,
    /// kind, workspace, task and provenance. External references have
    /// no new versions — a changed external fact is a new reference.
    pub fn save_artifact_new_version(
        &self,
        previous_id: &str,
        bytes: &[u8],
        actor: &str,
    ) -> Result<ArtifactRow> {
        if bytes.len() > MAX_ARTIFACT_BYTES {
            return Err(bad("Artifact exceeds the 10 MiB limit"));
        }
        let root = self.root.clone();
        self.tx(|c| {
            let (previous, _) = Self::artifact_row_in(c, previous_id)?;
            if previous.kind2 != "content" {
                return Err(bad("External references have no new versions; save a new reference instead"));
            }
            Self::save_artifact_row_in(
                c,
                &root,
                SaveArtifactIn {
                    workspace_id: previous.workspace_id,
                    task_id: previous.task_id,
                    session_id: previous.session_id.clone(),
                    name: previous.name.clone(),
                    kind: previous.kind.clone(),
                    mime: previous.mime.clone(),
                    bytes: Some(bytes.to_vec()),
                    kind2: "content",
                    reference: None,
                    version_no: previous.version_no + 1,
                    supersedes_id: Some(previous.id.clone()),
                    run_id: previous.run_id.clone(),
                    step_key: previous.step_key.clone(),
                    actor: actor.to_owned(),
                },
            )
        })
    }

    /// Slice 3.9: step outputs save typed artifacts. A settled step
    /// saves its output as a content artifact (`<step>.output.json`,
    /// kind `report`, JSON of the output value) with run-level
    /// provenance, and the step row records the artifact id and
    /// version it settled on. A reworked step (a new generation of
    /// the same step key) saves a new version superseding the old
    /// one, so a gate that pinned the old version sees the change.
    /// Called inside the engine's transaction; the file write and
    /// the row insert share its fate as far as the database goes
    /// (an orphaned file under artifacts/<id>/ is harmless).
    pub(crate) fn save_step_output_artifact_in(
        c: &Connection,
        root: &Path,
        workspace_id: i64,
        task_id: Option<i64>,
        run_id: &str,
        step_key: &str,
        step_row_id: i64,
        output: &Value,
        now: i64,
    ) -> Result<ArtifactRow> {
        let previous = Self::latest_output_artifact_in(c, run_id, step_key)?;
        let bytes = serde_json::to_string(output)
            .map_err(|e| internal(format!("Step output does not serialize: {e}")))?
            .into_bytes();
        let name = format!("{step_key}.output.json");
        let row = Self::save_artifact_row_in(
            c,
            root,
            SaveArtifactIn {
                workspace_id,
                task_id,
                session_id: None,
                name,
                kind: "report".to_owned(),
                mime: "application/json".to_owned(),
                bytes: Some(bytes),
                kind2: "content",
                reference: None,
                version_no: previous.as_ref().map(|(_, v)| v + 1).unwrap_or(1),
                supersedes_id: previous.as_ref().map(|(id, _)| id.clone()),
                run_id: Some(run_id.to_owned()),
                step_key: Some(step_key.to_owned()),
                actor: "system".to_owned(),
            },
        )?;
        c.execute(
            "UPDATE workflow_step_runs SET artifact_id=?2,artifact_version=?3,updated_at=?4 WHERE id=?1",
            params![step_row_id, row.id, row.version_no.to_string(), now],
        )?;
        Ok(row)
    }

    pub(crate) fn artifact_row_in(c: &Connection, id: &str) -> Result<(ArtifactRow, String)> {
        c.query_row(
            &format!("SELECT {ARTIFACT_COLS} FROM artifacts WHERE id=?1"),
            [id],
            artifact_row,
        )
        .optional()?
        .ok_or_else(|| not_found(format!("No artifact {id}")))
    }

    /// Slice 3.9: the artifact registry — resolve a pin to an exact
    /// artifact version. A label is an artifact id (`art_…`), an id
    /// with a pinned version (`art_…@2`), a name (the latest version
    /// with that name in the workspace), or a name with a pinned
    /// version (`report.json@2`). Names are sanitized file names, so
    /// `@` never appears in one. An unresolvable label is an error:
    /// a gate that cannot pin its artifact cannot safely decide.
    pub(crate) fn resolve_artifact_reference_in(
        c: &Connection,
        workspace_id: i64,
        label: &str,
    ) -> Result<(String, i64)> {
        let label = label.trim();
        if label.is_empty() {
            return Err(bad("Artifact reference must not be empty"));
        }
        let (name, version) = match label.split_once('@') {
            Some((name, version)) => {
                let version: i64 = version
                    .parse()
                    .map_err(|_| bad(format!("Artifact reference \"{label}\" has a non-numeric version")))?;
                if version < 1 {
                    return Err(bad(format!("Artifact reference \"{label}\" has a version below 1")));
                }
                (name, Some(version))
            }
            None => (label, None),
        };
        let found: Option<(String, i64)> = if name.starts_with("art_") {
            // An id names the artifact chain (every version is a new
            // row with its own id); a pinned version picks within
            // that chain by name, so `v1-id@2` still resolves after
            // an edit created version 2.
            let (chain_name, latest_id, latest): (String, String, i64) = match c
                .query_row(
                    "SELECT name,id,version_no FROM artifacts WHERE workspace_id=?1 AND id=?2 ORDER BY version_no DESC LIMIT 1",
                    params![workspace_id, name],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?
            {
                Some(found) => found,
                None => {
                    return Err(bad(format!(
                        "Artifact reference \"{label}\" names no artifact in this workspace"
                    )))
                }
            };
            match version {
                None => Some((latest_id, latest)),
                Some(version) => {
                    let mut st = c.prepare(
                        "SELECT id,version_no FROM artifacts WHERE workspace_id=?1 AND name=?2 AND version_no=?3",
                    )?;
                    st.query_row(
                        params![workspace_id, chain_name, version],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?
                }
            }
        } else {
            let safe = sanitize_filename(name)?;
            let sql = match version {
                Some(_) => "SELECT id,version_no FROM artifacts WHERE workspace_id=?1 AND name=?2 AND version_no=?3",
                None => "SELECT id,version_no FROM artifacts WHERE workspace_id=?1 AND name=?2 ORDER BY version_no DESC LIMIT 1",
            };
            let mut st = c.prepare(sql)?;
            let params: Vec<rusqlite::types::Value> = match version {
                Some(v) => vec![workspace_id.into(), safe.into(), v.into()],
                None => vec![workspace_id.into(), safe.into()],
            };
            st.query_row(rusqlite::params_from_iter(params), |r| Ok((r.get(0)?, r.get(1)?))).optional()?
        };
        found.ok_or_else(|| {
            bad(format!("Artifact reference \"{label}\" names no artifact in this workspace"))
        })
    }

    /// Slice 3.9: the latest saved output artifact for one step of one
    /// run (step outputs save typed artifacts at settle time).
    pub(crate) fn latest_output_artifact_in(
        c: &Connection,
        run_id: &str,
        step_key: &str,
    ) -> Result<Option<(String, i64)>> {
        let mut st = c.prepare(
            "SELECT id,version_no FROM artifacts WHERE run_id=?1 AND step_key=?2 ORDER BY version_no DESC LIMIT 1",
        )?;
        Ok(st
            .query_row(params![run_id, step_key], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .optional()?)
    }

    /// Slice 3.9: every version of one artifact, oldest first.
    pub fn artifact_versions(&self, artifact_id: &str) -> Result<Vec<ArtifactRow>> {
        let c = self.db();
        let (first, _) = Self::artifact_row_in(&c, artifact_id)?;
        let mut st = c.prepare(&format!(
            "SELECT {ARTIFACT_COLS} FROM artifacts WHERE workspace_id=?1 AND name=?2 ORDER BY version_no"
        ))?;
        let rows = st
            .query_map(params![first.workspace_id, first.name], artifact_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows.into_iter().map(|(row, _)| row).collect())
    }

    /// Slice 3.9: record an explicit, version-pinned, read-only grant
    /// of one artifact version to one child run.
    pub(crate) fn grant_artifact_in(
        c: &Connection,
        artifact_id: &str,
        artifact_version: i64,
        grantee_run_id: &str,
        granted_by: &str,
        now: i64,
    ) -> Result<()> {
        let (artifact, _) = Self::artifact_row_in(c, artifact_id)?;
        if artifact.version_no != artifact_version {
            return Err(not_found(format!(
                "Artifact {artifact_id} has no version {artifact_version}"
            )));
        }
        c.execute(
            "INSERT OR IGNORE INTO artifact_grants(id,artifact_id,artifact_version,grantee_run_id,granted_by,granted_at)
             VALUES(?1,?2,?3,?4,?5,?6)",
            params![format!("grant_{}", random_alnum(12)), artifact_id, artifact_version, grantee_run_id, granted_by, now],
        )?;
        Self::audit_in(
            c,
            granted_by,
            "artifact.grant",
            grantee_run_id,
            &json!({"artifact_id":artifact_id,"artifact_version":artifact_version}).to_string(),
        )?;
        Ok(())
    }

    pub fn grant_artifact(
        &self,
        artifact_id: &str,
        artifact_version: i64,
        grantee_run_id: &str,
        granted_by: &str,
    ) -> Result<()> {
        self.tx(|c| {
            Self::grant_artifact_in(c, artifact_id, artifact_version, grantee_run_id, granted_by, now_ms())
        })?;
        self.notify();
        Ok(())
    }

    pub fn artifact_grants_for_run(&self, run_id: &str) -> Result<Vec<ArtifactGrantRow>> {
        let c = self.db();
        let mut st = c.prepare(&format!(
            "SELECT {ARTIFACT_GRANT_COLS} FROM artifact_grants WHERE grantee_run_id=?1 ORDER BY granted_at,id"
        ))?;
        let rows = st
            .query_map([run_id], artifact_grant_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Slice 3.9: grant scoping. A run reads an artifact when it is in
    /// the run's own workspace, or when a grant names its exact
    /// version for this run. A grant never opens the whole source
    /// project: other versions of the same artifact, and every other
    /// artifact in the source project, stay invisible.
    pub fn get_artifact_for_run(&self, run_id: &str, artifact_id: &str) -> Result<(ArtifactRow, Vec<u8>)> {
        let c = self.db();
        let workspace_id: i64 = c
            .query_row("SELECT workspace_id FROM workflow_runs WHERE id=?1", [run_id], |r| r.get(0))
            .optional()?
            .ok_or_else(|| not_found(format!("No workflow run {run_id}")))?;
        let (row, _) = Self::artifact_row_in(&c, artifact_id)?;
        if row.workspace_id != workspace_id {
            let granted: bool = c.query_row(
                "SELECT EXISTS(SELECT 1 FROM artifact_grants WHERE artifact_id=?1 AND artifact_version=?2 AND grantee_run_id=?3)",
                params![artifact_id, row.version_no, run_id],
                |r| r.get(0),
            )?;
            if !granted {
                return Err(Error::new(
                    403,
                    "ARTIFACT_NOT_GRANTED",
                    format!("Artifact {artifact_id} v{} is not granted to run {run_id}", row.version_no),
                ));
            }
        }
        drop(c);
        self.get_artifact(artifact_id)
    }

    /// Slice 3.9: the artifacts one run may read — its own workspace's
    /// artifacts plus the exact versions granted to it.
    pub fn list_artifacts_for_run(&self, run_id: &str) -> Result<Vec<ArtifactRow>> {
        // The workspace lookup, the own-workspace list and the grant
        // list each take the store lock separately: holding it across
        // the list call would deadlock (list_artifacts locks it too).
        let workspace_id: i64 = {
            let c = self.db();
            c.query_row("SELECT workspace_id FROM workflow_runs WHERE id=?1", [run_id], |r| r.get(0))
                .optional()?
                .ok_or_else(|| not_found(format!("No workflow run {run_id}")))?
        };
        let mut out = self.list_artifacts(Some(workspace_id), None)?;
        let c = self.db();
        let mut st = c.prepare(&format!(
            "SELECT {ARTIFACT_COLS} FROM artifacts WHERE id IN
             (SELECT artifact_id FROM artifact_grants WHERE grantee_run_id=?1)"
        ))?;
        let granted = st
            .query_map([run_id], artifact_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        for (row, _) in granted {
            if !out.iter().any(|existing| existing.id == row.id) {
                out.push(row);
            }
        }
        Ok(out)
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
        Self::verified_artifact_in(&self.db(), &self.root, id)
    }

    /// Read inside an existing transaction so a verdict or handoff checks the
    /// same immutable version it records. No second Store lock is acquired.
    pub(crate) fn verified_artifact_in(c: &Connection, root: &Path, id: &str) -> Result<(ArtifactRow, Vec<u8>)> {
        let (row, storage) = Self::artifact_row_in(c, id)?;
        // Slice 3.9: an external reference has no bytes and no storage
        // path — the reference JSON is the artifact.
        if row.kind2 == "external_reference" {
            return Ok((row, Vec::new()));
        }
        let base = std::fs::canonicalize(root.join("artifacts"))?;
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

    /// The desk and verdict validator use exactly the same candidate set.
    /// A file belongs either to this task or to a current settled step in a
    /// workflow explicitly started for this mission. A name alone is ambiguous.
    pub(crate) fn mission_evidence_in(c: &Connection, task: &TaskRow) -> Result<Vec<ArtifactRow>> {
        let mut st = c.prepare(&format!(
            "SELECT {ARTIFACT_COLS} FROM artifacts a
             WHERE a.workspace_id=?1 AND a.kind2='content' AND a.size_bytes>0
               AND NOT EXISTS(SELECT 1 FROM artifacts next WHERE next.supersedes_id=a.id)
               AND ((a.task_id=?2 AND a.run_id IS NULL) OR EXISTS(
                 SELECT 1 FROM workflow_step_runs step JOIN workflow_runs run ON run.id=step.run_id
                 WHERE run.workspace_id=?1 AND (run.mission_id=?2 OR step.task_id=?2)
                   AND step.status='done' AND step.run_id=a.run_id AND step.step_key=a.step_key
                   AND step.artifact_id=a.id AND step.artifact_version=CAST(a.version_no AS TEXT)
                   AND NOT EXISTS(SELECT 1 FROM workflow_step_runs newer
                     WHERE newer.run_id=step.run_id AND newer.step_key=step.step_key AND newer.id>step.id)))
             ORDER BY a.created_at DESC, a.rowid DESC"
        ))?;
        let rows = st.query_map(params![task.workspace_id, task.id], artifact_row)?
            .map(|row| row.map(|(artifact, _)| artifact))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Collect upstream dependency artifacts for a task (used to stage files locally or inline
    /// compact summaries for remote server agents).
    pub fn upstream_artifacts(&self, task_id: i64) -> Result<Vec<(ArtifactRow, Vec<u8>)>> {
        let (dep_ids, handoff, prior_leads) = {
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
            let handoff: Option<String> = db.query_row(
                "SELECT json_extract(run.handoff, '$.artifact_id') FROM tasks task
                 JOIN workflow_step_runs step ON step.id=task.workflow_step_run_id
                 JOIN workflow_runs run ON run.id=step.run_id AND run.workspace_id=task.workspace_id
                 WHERE task.id=?1 AND run.handoff IS NOT NULL",
                [task_id], |r| r.get(0),
            ).optional()?;
            // A reviewed mission creates a fresh lead task after send-back,
            // but a remote native agent may keep editing the same checkout.
            // Its current patch is then incremental. Pass earlier *lead*
            // patches from this exact reviewed run, in generation order,
            // as context for checking against the original baseline. Do not
            // stage previous reviewer artifacts or unrelated workflow output.
            let prior_leads = {
                let mut st = db.prepare(
                    "SELECT DISTINCT prior.task_id, prior.generation
                     FROM tasks consumer
                     JOIN workflow_step_runs review ON review.id=consumer.workflow_step_run_id
                     JOIN workflow_runs run ON run.id=review.run_id
                     JOIN workflow_step_runs lead ON lead.run_id=run.id AND lead.step_key='lead'
                     JOIN task_deps dep ON dep.task_id=consumer.id AND dep.depends_on=lead.task_id
                     JOIN workflow_step_runs prior ON prior.run_id=run.id AND prior.step_key='lead'
                         AND (prior.generation<lead.generation OR prior.task_id=lead.task_id)
                         AND prior.task_id IS NOT NULL
                     JOIN tasks old ON old.id=prior.task_id AND old.workspace_id=consumer.workspace_id
                     WHERE consumer.id=?1 AND consumer.workspace_id=run.workspace_id
                         AND review.step_key='review' AND review.task_id=consumer.id
                         AND substr(run.request_id,1,length(?2))=?2
                         AND json_type(run.inputs,'$.lead')='text'
                         AND json_type(run.inputs,'$.reviewer')='text'
                     ORDER BY prior.generation, prior.task_id",
                )?;
                let rows = st.query_map(params![task_id, super::workflow_runs::REVIEW_REQUEST],
                    |r| r.get::<_, i64>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
                rows
            };
            (ids, handoff, prior_leads)
        };
        let mut out = Vec::new();
        if let Some(id) = handoff {
            // Stage just the selected version, never all of the parent's files.
            out.push(self.get_artifact(&id)?);
        }
        let reviewed_lead = !prior_leads.is_empty();
        for prior in prior_leads.into_iter().filter(|prior| !dep_ids.contains(prior)) {
            // Only the native patch artifacts, not previous reports or
            // arbitrary files. Their immutable IDs/bytes prove their
            // source task; the current lead dependency remains the only
            // current output. list_artifacts returns newest first.
            for art in self.list_artifacts(None, Some(prior))?.into_iter().rev() {
                if art.kind == "patch" && art.kind2 == "content"
                    && art.name == format!("T-{prior}.patch")
                    && art.session_id.as_deref().and_then(|id| self.session(id).ok())
                        .is_some_and(|session| session.task_id == Some(prior)
                            && session.workspace_id == art.workspace_id)
                {
                    if let Ok(pair) = self.get_artifact(&art.id) {
                        if !out.iter().any(|(existing, _)| existing.id == art.id) {
                            out.push(pair);
                        }
                    }
                }
            }
        }
        for dep in dep_ids {
            let mut artifacts = self.list_artifacts(None, Some(dep))?;
            if reviewed_lead { artifacts.reverse(); }
            for art in artifacts {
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
        let mut used_paths = std::collections::BTreeSet::new();
        for (row, bytes) in items {
            let folder = dest_dir.join(
                row.task_id
                    .map(|id| format!("T-{id}"))
                    .unwrap_or_else(|| "shared".into()),
            );
            std::fs::create_dir_all(&folder)?;
            let mut target = folder.join(&row.name);
            // A task can emit another patch on a native resume. Preserve
            // each artifact rather than overwriting a previously listed
            // path with a different digest.
            if !used_paths.insert(target.clone()) && row.kind == "patch" {
                target = folder.join(format!("{}-{}", row.id, row.name));
                used_paths.insert(target.clone());
            }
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

    #[test]
    fn artifact_versions_form_an_immutable_chain() {
        let (s, d) = test_store();
        let ws = s.workspace_id(&d.path().to_string_lossy()).unwrap();
        let v1 = s
            .save_artifact(ws, None, None, "spec.md", "report", "text/markdown", b"v1", "operator")
            .unwrap();
        assert_eq!(v1.version_no, 1);
        assert_eq!(v1.kind2, "content");
        assert!(v1.supersedes_id.is_none());
        let v2 = s.save_artifact_new_version(&v1.id, b"v2", "operator").unwrap();
        assert_eq!(v2.version_no, 2);
        assert_eq!(v2.supersedes_id.as_deref(), Some(v1.id.as_str()));
        assert_eq!(v2.name, "spec.md");
        // The old version is untouched: same bytes, same hash.
        let (_, old_bytes) = s.get_artifact(&v1.id).unwrap();
        assert_eq!(old_bytes, b"v1");
        let (old_row, _) = Store::artifact_row_in(&s.db(), &v1.id).unwrap();
        assert_eq!(old_row.sha256, v1.sha256);
        let (_, new_bytes) = s.get_artifact(&v2.id).unwrap();
        assert_eq!(new_bytes, b"v2");
        // The chain lists oldest first.
        let chain = s.artifact_versions(&v2.id).unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].id, v1.id);
        assert_eq!(chain[1].id, v2.id);
        // An UPDATE is refused: old versions are immutable.
        let err = s
            .db()
            .execute("UPDATE artifacts SET sha256='x' WHERE id=?1", [&v1.id])
            .unwrap_err();
        assert!(err.to_string().contains("immutable"), "{err}");
    }

    #[test]
    fn external_reference_saves_without_a_content_hash() {
        let (s, d) = test_store();
        let ws = s.workspace_id(&d.path().to_string_lossy()).unwrap();
        let saved = s
            .save_external_reference(
                ws,
                None,
                None,
                "deploy-receipt.json",
                "log",
                ExternalReference {
                    system: "github".into(),
                    external_id: "kayiik/krinoai/pull/42".into(),
                    url: Some("https://github.com/kayiik/krinoai/pull/42".into()),
                    verification: Some(json!({"merged": true})),
                    idempotency_key: Some("deploy-2026-12-10-001".into()),
                },
                "operator",
            )
            .unwrap();
        assert_eq!(saved.kind2, "external_reference");
        assert_eq!(saved.sha256, "");
        assert_eq!(saved.size_bytes, 0);
        assert_eq!(saved.version_no, 1);
        let reference = saved.reference.unwrap();
        assert_eq!(reference["system"], "github");
        assert_eq!(reference["external_id"], "kayiik/krinoai/pull/42");
        assert_eq!(reference["idempotency_key"], "deploy-2026-12-10-001");
        // Reading it back returns the row with no bytes.
        let (got, bytes) = s.get_artifact(&saved.id).unwrap();
        assert_eq!(got.kind2, "external_reference");
        assert!(bytes.is_empty());
        // An external reference has no new versions.
        let err = s
            .save_artifact_new_version(&saved.id, b"changed", "operator")
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        // The registry resolves it by id and by name.
        let c = s.db();
        assert_eq!(
            Store::resolve_artifact_reference_in(&c, ws, &saved.id).unwrap(),
            (saved.id.clone(), 1)
        );
        assert_eq!(
            Store::resolve_artifact_reference_in(&c, ws, "deploy-receipt.json").unwrap(),
            (saved.id.clone(), 1)
        );
    }

    #[test]
    fn artifact_registry_pins_exact_versions() {
        let (s, d) = test_store();
        let ws = s.workspace_id(&d.path().to_string_lossy()).unwrap();
        let v1 = s
            .save_artifact(ws, None, None, "plan.json", "report", "application/json", b"{}", "operator")
            .unwrap();
        let v2 = s.save_artifact_new_version(&v1.id, b"{\"v\":2}", "operator").unwrap();
        let c = s.db();
        // A bare name resolves to the latest version.
        assert_eq!(
            Store::resolve_artifact_reference_in(&c, ws, "plan.json").unwrap(),
            (v2.id.clone(), 2)
        );
        // A pinned version resolves to exactly that version.
        assert_eq!(
            Store::resolve_artifact_reference_in(&c, ws, "plan.json@1").unwrap(),
            (v1.id.clone(), 1)
        );
        assert_eq!(
            Store::resolve_artifact_reference_in(&c, ws, &format!("{}@2", v1.id)).unwrap(),
            (v2.id.clone(), 2)
        );
        // Unknown names and versions are errors, not silent fallbacks.
        assert!(Store::resolve_artifact_reference_in(&c, ws, "missing.json").is_err());
        assert!(Store::resolve_artifact_reference_in(&c, ws, "plan.json@9").is_err());
        assert!(Store::resolve_artifact_reference_in(&c, ws, "plan.json@x").is_err());
    }
}
