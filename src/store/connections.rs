//! First-class GitHub Connections (`connections` table).
//!
//! A Connection is one GitHub account in one workspace: either a
//! GitHub App (shared by every agent that is granted it) or an OAuth
//! account. Per-agent GitHub identity was dropped by design — agents
//! share the connection's bot identity and attribute their work to
//! the run/task in the commit or PR body. Only ONE connection per
//! account per workspace ever exists, even a revoked one, so a
//! revoked account cannot be silently re-created under a new id.
//!
//! Secrets live in `connection_secrets`, encrypted at rest with
//! the per-state-folder vault in `crate::secrets` (AES-256-GCM;
//! OS keyring where usable, else an owner-only key file — see
//! `SecretVault`). They are redacted from every public read, and
//! legacy plaintext rows are migrated to encrypted storage on
//! first read. The seam is `connection_secret_in` /
//! `set_connection_secret_in` in this file.
//! Installation / OAuth access tokens are never stored at all: they
//! live only in the in-memory cache in `Store::github_tokens`
//! (55-minute TTL, cleared on revoke).
use super::*;
use crate::github;


// Verify with an endpoint that accepts the token github_token minted.
// /app requires an App JWT, not an installation access token.
fn connection_verification_probe(auth_kind: &str) -> &'static str {
    if auth_kind == "github_app" {
        "/installation/repositories"
    } else {
        "/user"
    }
}

pub const CONNECTION_KINDS: [&str; 1] = ["github"];
pub const CONNECTION_AUTH_KINDS: [&str; 2] = ["github_app", "oauth"];
pub const CONNECTION_SECRET_KINDS: [&str; 4] = [
    "app_private_key",
    "oauth_refresh_token",
    "oauth_client_secret",
    "webhook_secret",
];

/// Trust-relaxation auto-send: the action kinds a trust grant may
/// name, and that a `when: "trust"` gate's rule may declare. These
/// are the only kinds an auto-send may ever cover — anything else is
/// rejected at grant time and at workflow validation time, so a
/// misspelled kind can never silently widen a grant.
pub const AUTO_SEND_ACTION_KINDS: [&str; 4] =
    ["external_publish", "git_push", "api_mutation", "message"];

/// The auto-send kinds whose effect leaves Krino and cannot be
/// undone by the runtime (ontology W21/W22: irreversible action,
/// no double-file/pay). They are covered only when the grant names
/// them explicitly — there is no blanket "all external actions"
/// kind, and `message` is the only other named kind.
pub const IRREVERSIBLE_AUTO_SEND_ACTION_KINDS: [&str; 3] =
    ["external_publish", "git_push", "api_mutation"];

/// Reject an unknown auto-send kind: a grant (or a gate rule) naming
/// one is a caller error, never a silent widening.
pub fn validate_auto_send_kinds(kinds: &[String]) -> Result<()> {
    for kind in kinds {
        if !AUTO_SEND_ACTION_KINDS.contains(&kind.as_str()) {
            return Err(bad(format!(
                "Unknown auto-send action kind \"{kind}\"; known kinds are {}",
                AUTO_SEND_ACTION_KINDS.join(", ")
            )));
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct ConnectionRow {
    pub id: String,
    pub kind: String,
    pub auth_kind: String,
    pub account_login: Option<String>,
    pub account_id: Option<i64>,
    pub display_name: String,
    pub workspace_id: i64,
    pub app_id: Option<String>,
    pub installation_id: Option<i64>,
    pub client_id: Option<String>,
    pub scopes: Vec<String>,
    pub repos: Vec<String>,
    pub status: String,
    pub last_verified_at: Option<i64>,
    pub last_error: Option<String>,
    pub created_by: String,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Result of revoking a connection. `manual_grant_removal` is true when
/// Krino could not revoke the GitHub authorisation itself, so the
/// operator must remove it on GitHub.
#[derive(Debug, Clone)]
pub struct Revocation {
    pub connection: ConnectionRow,
    pub manual_grant_removal: bool,
}

const CONNECTION_COLS: &str = "id,kind,auth_kind,account_login,account_id,display_name,workspace_id,app_id,installation_id,client_id,scopes,repos,status,last_verified_at,last_error,created_by,created_at,updated_at";
/// Same columns, qualified for queries that join `connections` with
/// `agent_connections` (both tables carry `workspace_id`).
const CONNECTION_COLS_C: &str = "c.id,c.kind,c.auth_kind,c.account_login,c.account_id,c.display_name,c.workspace_id,c.app_id,c.installation_id,c.client_id,c.scopes,c.repos,c.status,c.last_verified_at,c.last_error,c.created_by,c.created_at,c.updated_at";

fn connection_row(r: &rusqlite::Row) -> rusqlite::Result<ConnectionRow> {
    Ok(ConnectionRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        auth_kind: r.get(2)?,
        account_login: r.get(3)?,
        account_id: r.get(4)?,
        display_name: r.get(5)?,
        workspace_id: r.get(6)?,
        app_id: r.get(7)?,
        installation_id: r.get(8)?,
        client_id: r.get(9)?,
        scopes: serde_json::from_str(&r.get::<_, String>(10)?).unwrap_or_default(),
        repos: serde_json::from_str(&r.get::<_, String>(11)?).unwrap_or_default(),
        status: r.get(12)?,
        last_verified_at: r.get(13)?,
        last_error: r.get(14)?,
        created_by: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

/// Public JSON: never contains a secret value, a PEM block, or a
/// refresh token — only `has_*` flags.
pub struct SecretFlags {
    pub has_app_key: bool,
    pub has_refresh_token: bool,
    pub has_webhook_secret: bool,
    pub has_client_secret: bool,
}

impl ConnectionRow {
    pub fn to_public_json(&self, secrets: &SecretFlags) -> Value {
        json!({
            "id": self.id, "kind": self.kind, "auth_kind": self.auth_kind,
            "account_login": self.account_login, "account_id": self.account_id,
            "display_name": self.display_name, "workspace_id": self.workspace_id,
            "app_id": self.app_id, "installation_id": self.installation_id,
            "client_id": self.client_id, "scopes": self.scopes, "repos": self.repos,
            "status": self.status,
            "last_verified_at": self.last_verified_at.map(rfc3339),
            "last_error": self.last_error,
            "has_app_key": secrets.has_app_key,
            "has_refresh_token": secrets.has_refresh_token,
            "has_webhook_secret": secrets.has_webhook_secret,
            "has_client_secret": secrets.has_client_secret,
            "created_by": self.created_by,
            "created_at": rfc3339(self.created_at), "updated_at": rfc3339(self.updated_at),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct TrustGrantRow {
    pub id: String,
    pub workflow_id: String,
    pub definition_revision: i64,
    pub workspace_id: i64,
    pub connection_ids: Vec<String>,
    pub script_trust: bool,
    /// Trust-relaxation auto-send: the action kinds a `when:
    /// "trust"` gate may auto-approve under this grant. Empty means
    /// no auto-send — Guarded stays the default.
    pub auto_send_kinds: Vec<String>,
    /// Multi-user: the operator this grant is scoped to (None:
    /// unscoped — matches any caller).
    pub operator_scope: Option<String>,
    pub granted_by: String,
    pub granted_at: String,
    pub expires_at: Option<String>,
    pub revoked_at: Option<String>,
}

fn trust_grant_row(r: &rusqlite::Row) -> rusqlite::Result<TrustGrantRow> {
    let connection_ids: Vec<String> =
        serde_json::from_str(&r.get::<_, String>(4)?).unwrap_or_default();
    let auto_send_kinds: Vec<String> =
        serde_json::from_str(&r.get::<_, String>(6)?).unwrap_or_default();
    Ok(TrustGrantRow {
        id: r.get(0)?,
        workflow_id: r.get(1)?,
        definition_revision: r.get(2)?,
        workspace_id: r.get(3)?,
        connection_ids,
        script_trust: r.get::<_, i64>(5)? != 0,
        auto_send_kinds,
        operator_scope: r.get(11)?,
        granted_by: r.get(7)?,
        granted_at: rfc3339(r.get(8)?),
        expires_at: r.get::<_, Option<i64>>(9)?.map(rfc3339),
        revoked_at: r.get::<_, Option<i64>>(10)?.map(rfc3339),
    })
}

fn clean_repos(v: Option<&Value>) -> Result<Vec<String>> {
    let Some(v) = v else { return Ok(vec![]) };
    if v.is_null() {
        return Ok(vec![]);
    }
    let arr = v
        .as_array()
        .ok_or_else(|| bad("repos must be a list of owner/repo strings"))?;
    let mut out = Vec::new();
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| bad("repos must be a list of owner/repo strings"))?
            .trim();
        if s.is_empty() || s.len() > 200 || s.contains('\0') || s.contains(char::is_whitespace) {
            return Err(bad("repos entries must be owner/repo without spaces"));
        }
        let parts: Vec<&str> = s.split('/').collect();
        if parts.len() != 2 || parts.iter().any(|p| p.is_empty()) {
            return Err(bad("repos entries must be owner/repo"));
        }
        if !out.iter().any(|x: &String| x.eq_ignore_ascii_case(s)) {
            out.push(s.to_owned());
        }
    }
    Ok(out)
}

fn clean_scopes(v: Option<&Value>) -> Vec<String> {
    v.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Per-connection refresh serialisation (see `Store::github_token`).
type LockMap = std::sync::Mutex<std::collections::HashMap<String, std::sync::Arc<std::sync::Mutex<()>>>>;

fn static_locks() -> &'static LockMap {
    static LOCKS: std::sync::OnceLock<LockMap> = std::sync::OnceLock::new();
    LOCKS.get_or_init(Default::default)
}

fn refresh_lock(connection_id: &str) -> std::sync::Arc<std::sync::Mutex<()>> {
    static_locks()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(connection_id.to_owned())
        .or_default()
        .clone()
}

/// Forget a connection's refresh lock (revoked connections).
fn drop_refresh_lock(connection_id: &str) {
    static_locks()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(connection_id);
}

fn conn_err(code: &str, status: u16, message: impl Into<String>) -> Error {
    Error::new(status, code, message)
}

impl Store {
    /// The connection's credential generation (persisted): bumped in
    /// the transaction that rotates an authentication secret, so any
    /// proof or mint started under an older generation is stale.
    pub(crate) fn cred_generation_in(c: &Connection, id: &str) -> Result<u64> {
        Ok(c.query_row("SELECT gen FROM connection_cred_gen WHERE connection_id=?1", [id], |r| r.get::<_, i64>(0))
            .optional()?
            .unwrap_or(0) as u64)
    }

    pub(crate) fn bump_cred_generation_in(c: &Connection, id: &str) -> Result<()> {
        c.execute(
            "INSERT INTO connection_cred_gen(connection_id,gen) VALUES(?1,1) ON CONFLICT(connection_id) DO UPDATE SET gen=gen+1",
            [id],
        )?;
        Ok(())
    }

    pub(crate) fn credential_generation(&self, id: &str) -> Result<u64> {
        Self::cred_generation_in(&self.db(), id)
    }

    pub(crate) fn connection_in(c: &Connection, id: &str) -> Result<ConnectionRow> {
        c.query_row(
            &format!("SELECT {CONNECTION_COLS} FROM connections WHERE id=?1"),
            [id],
            connection_row,
        )
        .optional()?
        .ok_or_else(|| conn_err("CONNECTION_NOT_FOUND", 404, format!("No connection {id}")))
    }

    pub fn connection(&self, id: &str) -> Result<ConnectionRow> {
        Self::connection_in(&self.db(), id)
    }

    /// The vault protecting this store's secrets, loaded (or
    /// created) on demand from the state folder. Loading is cheap
    /// (one keyring read or one key-file read) and secrets are
    /// read/written rarely, so no vault is cached on the store.
    pub fn secret_vault(&self) -> Result<crate::secrets::SecretVault> {
        crate::secrets::SecretVault::load(&self.root)
    }

    /// Honest encryption status for the settings surface:
    /// `keyring`, `keyfile`, or `none` (no vault yet). Never
    /// creates a vault as a side effect.
    pub fn secret_encryption_status(&self) -> &'static str {
        crate::secrets::vault_status(&self.root)
    }

    /// Read a stored secret, decrypted. A legacy plaintext row
    /// migrates to encrypted storage on the spot, so old rows
    /// disappear one read at a time without a bulk migration.
    pub(crate) fn connection_secret_in(
        vault: &crate::secrets::SecretVault,
        c: &Connection,
        connection_id: &str,
        secret_kind: &str,
    ) -> Result<Option<String>> {
        let stored: Option<String> = c
            .query_row(
                "SELECT secret_value FROM connection_secrets WHERE connection_id=?1 AND secret_kind=?2",
                params![connection_id, secret_kind],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        let Some(stored) = stored else { return Ok(None) };
        let (plain, legacy) = vault.decrypt(&stored)?;
        if legacy {
            c.execute(
                "UPDATE connection_secrets SET secret_value=?3 WHERE connection_id=?1 AND secret_kind=?2",
                params![connection_id, secret_kind, vault.encrypt(&plain)?],
            )?;
        }
        Ok(Some(plain))
    }

    /// Store a secret, encrypted at rest. The stored value never
    /// holds the plaintext.
    pub(crate) fn set_connection_secret_in(
        vault: &crate::secrets::SecretVault,
        c: &Connection,
        connection_id: &str,
        secret_kind: &str,
        secret_value: &str,
    ) -> Result<()> {
        if !CONNECTION_SECRET_KINDS.contains(&secret_kind) {
            return Err(bad(format!("Unknown secret kind {secret_kind}")));
        }
        let stored = vault.encrypt(secret_value)?;
        c.execute(
            "INSERT INTO connection_secrets(connection_id,secret_kind,secret_value) VALUES(?1,?2,?3)
             ON CONFLICT(connection_id,secret_kind) DO UPDATE SET secret_value=excluded.secret_value",
            params![connection_id, secret_kind, stored],
        )?;
        Ok(())
    }

    fn secret_flags_in(c: &Connection, connection_id: &str) -> Result<SecretFlags> {
        let mut st = c.prepare(
            "SELECT secret_kind FROM connection_secrets WHERE connection_id=?1",
        )?;
        let kinds = st
            .query_map([connection_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(SecretFlags {
            has_app_key: kinds.iter().any(|k| k == "app_private_key"),
            has_refresh_token: kinds.iter().any(|k| k == "oauth_refresh_token"),
            has_webhook_secret: kinds.iter().any(|k| k == "webhook_secret"),
            has_client_secret: kinds.iter().any(|k| k == "oauth_client_secret"),
        })
    }

    pub fn connection_public_json(&self, id: &str) -> Result<Value> {
        let row = self.connection(id)?;
        let flags = Self::secret_flags_in(&self.db(), id)?;
        let mut json = row.to_public_json(&flags);
        json["board"] = self.connection_board_json(id)?;
        Ok(json)
    }

    pub fn connections_json(
        &self,
        workspace_id: Option<i64>,
        kind: Option<&str>,
    ) -> Result<Vec<Value>> {
        let rows = self.connections(workspace_id, kind)?;
        let db = self.db();
        rows.iter()
            .map(|row| {
                let flags = Self::secret_flags_in(&db, &row.id)?;
                let mut json = row.to_public_json(&flags);
                json["board"] = super::board::board_json_in(&db, &row.id)?;
                Ok(json)
            })
            .collect()
    }

    pub fn connections(
        &self,
        workspace_id: Option<i64>,
        kind: Option<&str>,
    ) -> Result<Vec<ConnectionRow>> {
        let db = self.db();
        let mut sql = format!("SELECT {CONNECTION_COLS} FROM connections");
        let mut conds = vec![];
        if workspace_id.is_some() {
            conds.push("workspace_id=?");
        }
        if kind.is_some() {
            conds.push("kind=?");
        }
        if !conds.is_empty() {
            sql.push_str(&format!(" WHERE {}", conds.join(" AND ")));
        }
        sql.push_str(" ORDER BY account_login COLLATE NOCASE, id");
        let mut st = db.prepare(&sql)?;
        let rows = match (workspace_id, kind) {
            (Some(ws), Some(k)) => st
                .query_map(params![ws, k], connection_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            (Some(ws), None) => st
                .query_map(params![ws], connection_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            (None, Some(k)) => st
                .query_map(params![k], connection_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
            (None, None) => st
                .query_map([], connection_row)?
                .collect::<std::result::Result<Vec<_>, _>>()?,
        };
        Ok(rows)
    }

    /// The existing connection for an account in a workspace, if any —
    /// matched by account id first, then by login (case-insensitive).
    /// Revoked rows still count: a revoked account is not freed.
    pub(crate) fn existing_connection_for_account_in(
        c: &Connection,
        kind: &str,
        account_id: Option<i64>,
        account_login: Option<&str>,
        workspace_id: i64,
    ) -> Result<Option<ConnectionRow>> {
        if let Some(account_id) = account_id {
            let found: Option<ConnectionRow> = c
                .query_row(
                    &format!("SELECT {CONNECTION_COLS} FROM connections WHERE kind=?1 AND account_id=?2 AND workspace_id=?3"),
                    params![kind, account_id, workspace_id],
                    connection_row,
                )
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        if let Some(login) = account_login.filter(|l| !l.trim().is_empty()) {
            let found: Option<ConnectionRow> = c
                .query_row(
                    &format!("SELECT {CONNECTION_COLS} FROM connections WHERE kind=?1 AND account_login=?2 COLLATE NOCASE AND workspace_id=?3"),
                    params![kind, login.trim(), workspace_id],
                    connection_row,
                )
                .optional()?;
            if found.is_some() {
                return Ok(found);
            }
        }
        Ok(None)
    }

    /// Create a connection. GitHub App rows carry `app_id`,
    /// `installation_id` and a one-time `private_key` body field (stored
    /// in `connection_secrets`, never echoed). OAuth rows start pending:
    /// no account yet — the callback fills `account_login` /
    /// `account_id` and stores the refresh token. A second create for
    /// the same account (either auth kind) is 409 CONNECTION_EXISTS
    /// naming the existing id, revoked rows included.
    pub fn create_connection(&self, body: &Value, actor: &str) -> Result<ConnectionRow> {
        let vault = self.secret_vault()?;
        let row = self.tx(|c| Self::create_connection_in(&vault, c, body, actor))?;
        self.notify();
        Ok(row)
    }

    pub(crate) fn create_connection_in(
        vault: &crate::secrets::SecretVault,
        c: &Connection,
        body: &Value,
        actor: &str,
    ) -> Result<ConnectionRow> {
        let kind = body
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("github");
        if kind != "github" {
            return Err(bad("kind must be github (the only connection kind in this slice)"));
        }
        let auth_kind = req_str(body, "auth_kind")?;
        if !CONNECTION_AUTH_KINDS.contains(&auth_kind) {
            return Err(bad("auth_kind must be github_app or oauth"));
        }
        let workspace_id = match body.get("workspace_id").and_then(Value::as_i64) {
            Some(id) => {
                let _: String = c
                    .query_row("SELECT path FROM workspaces WHERE id=?1", [id], |r| r.get(0))
                    .optional()?
                    .ok_or_else(|| not_found(format!("No workspace {id}")))?;
                id
            }
            None => {
                let workspace = req_str(body, "workspace")?;
                Self::workspace_id_in(c, workspace)?
            }
        };
        let account_login = body
            .get("account_login")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let account_id = body.get("account_id").and_then(Value::as_i64);
        if let Some(existing) = Self::existing_connection_for_account_in(
            c,
            kind,
            account_id,
            account_login.as_deref(),
            workspace_id,
        )? {
            return Err(conn_err(
                "CONNECTION_EXISTS",
                409,
                format!(
                    "Account {} already has a connection in this workspace: {}",
                    existing.account_login.as_deref().unwrap_or("?"),
                    existing.id
                ),
            ));
        }
        let display_name = match body.get("display_name").and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => s.trim().to_owned(),
            _ => account_login.clone().unwrap_or_else(|| "GitHub".to_owned()),
        };
        if display_name.chars().count() > 120 || display_name.chars().any(char::is_control) {
            return Err(bad("display_name must be 1-120 printable characters"));
        }
        let repos = clean_repos(body.get("repos"))?;
        let scopes = match auth_kind {
            "oauth" => {
                let mut scopes = clean_scopes(body.get("scopes"));
                if scopes.is_empty() {
                    scopes = vec!["repo".into(), "read:user".into()];
                }
                for s in &scopes {
                    if s.starts_with("admin:") || s == "delete_repo" {
                        return Err(bad(
                            "OAuth scopes never include admin:* or delete_repo",
                        ));
                    }
                }
                scopes
            }
            _ => clean_scopes(body.get("scopes")),
        };
        let now = now_ms();
        let id = format!("conn_{}", random_alnum(12));
        let (app_id, installation_id, client_id) = match auth_kind {
            "github_app" => {
                let app_id = req_str(body, "app_id")?;
                if app_id.trim().is_empty() || app_id.len() > 32 || !app_id.chars().all(|c| c.is_ascii_digit()) {
                    return Err(bad("app_id must be the GitHub App's numeric id"));
                }
                let installation_id = body
                    .get("installation_id")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| bad("installation_id is required for a GitHub App connection"))?;
                (Some(app_id.to_owned()), Some(installation_id), None)
            }
            "oauth" => {
                let client_id = body
                    .get("client_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                (None, None, client_id)
            }
            _ => unreachable!(),
        };
        c.execute(
            &format!("INSERT INTO connections({CONNECTION_COLS})
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,'active',NULL,NULL,?13,?14,?14)"),
            params![
                id.clone(), kind, auth_kind, account_login, account_id, display_name, workspace_id,
                app_id, installation_id, client_id,
                serde_json::to_string(&scopes)?, serde_json::to_string(&repos)?,
                actor, now
            ],
        )?;
        if auth_kind == "github_app" {
            let private_key = body
                .get("private_key")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| bad("private_key is required for a GitHub App connection"))?;
            Self::set_connection_secret_in(vault, c, &id, "app_private_key", private_key.trim())?;
        }
        if auth_kind == "oauth" && account_login.is_none() {
            // A pending OAuth row has no account yet: it is suspended
            // (not active) until the callback verifies the account.
            c.execute(
                "UPDATE connections SET status='suspended', last_error='OAuth authorisation pending' WHERE id=?1",
                [&id],
            )?;
        }
        if let Some(secret) = body
            .get("webhook_secret")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            Self::set_connection_secret_in(vault, c, &id, "webhook_secret", secret.trim())?;
        }
        Self::audit_in(
            c,
            actor,
            "connection.create",
            &id,
            &json!({"kind":kind,"auth_kind":auth_kind,"account_login":account_login,"workspace_id":workspace_id}).to_string(),
        )?;
        Self::connection_in(c, &id)
    }

    /// Complete a pending OAuth connection after the callback verified
    /// the account via GET /user. Only the refresh token is stored.
    pub(crate) fn complete_oauth_connection_in(
        vault: &crate::secrets::SecretVault,
        c: &Connection,
        id: &str,
        account_login: &str,
        account_id: i64,
        refresh_token: &str,
        client_secret: Option<&str>,
        actor: &str,
    ) -> Result<ConnectionRow> {
        let row = Self::connection_in(c, id)?;
        if row.auth_kind != "oauth" {
            return Err(bad("Only an OAuth connection completes through the OAuth callback"));
        }
        if row.status == "revoked" {
            return Err(conn_err(
                "CONNECTION_REVOKED",
                409,
                format!("Connection {id} was revoked"),
            ));
        }
        // The callback may be completing an account that already has a
        // (revoked or live) connection: still 409, never a second row.
        if let Some(existing) = Self::existing_connection_for_account_in(
            c,
            &row.kind,
            Some(account_id),
            Some(account_login),
            row.workspace_id,
        )? {
            if existing.id != id {
                return Err(conn_err(
                    "CONNECTION_EXISTS",
                    409,
                    format!(
                        "Account {account_login} already has a connection in this workspace: {}",
                        existing.id
                    ),
                ));
            }
        }
        let now = now_ms();
        c.execute(
            "UPDATE connections SET account_login=?2, account_id=?3, status='active', last_verified_at=?4, last_error=NULL, updated_at=?4 WHERE id=?1",
            params![id, account_login, account_id, now],
        )?;
        Self::set_connection_secret_in(vault, c, id, "oauth_refresh_token", refresh_token)?;
        // A new credential: any board proof made earlier is stale.
        Self::bump_cred_generation_in(c, id)?;
        c.execute("UPDATE connection_boards SET reverify=1 WHERE connection_id=?1", [id])?;
        if let Some(secret) = client_secret.filter(|s| !s.is_empty()) {
            Self::set_connection_secret_in(vault, c, id, "oauth_client_secret", secret)?;
        }
        Self::audit_in(
            c,
            actor,
            "connection.create",
            id,
            &json!({"kind":row.kind,"auth_kind":"oauth","account_login":account_login,"workspace_id":row.workspace_id}).to_string(),
        )?;
        Self::connection_in(c, id)
    }

    /// Edit display name / repos. Repos may only narrow without
    /// re-approval; widening needs `confirm_widen: true` and is
    /// audited. Secrets are never accepted here.
    pub fn update_connection(&self, id: &str, body: &Value, actor: &str) -> Result<ConnectionRow> {
        if body.get("private_key").is_some()
            || body.get("refresh_token").is_some()
            || body.get("webhook_secret").is_some()
            || body.get("secret").is_some()
        {
            return Err(bad(
                "Secrets are never accepted on update; use rotate-secret",
            ));
        }
        let row = self.tx(|c| {
            let existing = Self::connection_in(c, id)?;
            if existing.status == "revoked" {
                return Err(conn_err(
                    "CONNECTION_REVOKED",
                    409,
                    format!("Connection {id} was revoked"),
                ));
            }
            let display_name = match body.get("display_name").and_then(Value::as_str) {
                Some(s) if !s.trim().is_empty() => {
                    if s.trim().chars().count() > 120 || s.chars().any(char::is_control) {
                        return Err(bad("display_name must be 1-120 printable characters"));
                    }
                    s.trim().to_owned()
                }
                _ => existing.display_name.clone(),
            };
            let repos = match body.get("repos") {
                Some(_) => {
                    let next = clean_repos(body.get("repos"))?;
                    let widening = next
                        .iter()
                        .any(|r| !existing.repos.iter().any(|o| o.eq_ignore_ascii_case(r)));
                    if widening && body.get("confirm_widen").and_then(Value::as_bool) != Some(true) {
                        return Err(conn_err(
                            "CONNECTION_SCOPE_DENIED",
                            409,
                            "Widening the repo list needs confirm_widen: true (re-approval)",
                        ));
                    }
                    if widening {
                        Self::audit_in(
                            c,
                            actor,
                            "connection.repos_widened",
                            id,
                            &json!({"from":existing.repos,"to":next}).to_string(),
                        )?;
                    }
                    next
                }
                None => existing.repos.clone(),
            };
            c.execute(
                "UPDATE connections SET display_name=?2, repos=?3, updated_at=?4 WHERE id=?1",
                params![id, display_name, serde_json::to_string(&repos)?, now_ms()],
            )?;
            Self::audit_in(
                c,
                actor,
                "connection.update",
                id,
                &json!({"display_name":display_name,"repos":repos}).to_string(),
            )?;
            Self::connection_in(c, id)
        })?;
        self.notify();
        Ok(row)
    }

    /// Revoke the OAuth grant behind a connection on GitHub. Returns true
    /// when the operator must remove the authorisation on GitHub instead.
    /// GitHub App connections are never revoked here: deleting a token
    /// does not remove the installation, so they always need the manual
    /// step. Runs before the local revoke deletes the secrets it needs,
    /// and holds no store lock during the GitHub call.
    fn revoke_github_grant(&self, id: &str) -> bool {
        let Ok(row) = self.connection(id) else { return false };
        if row.status == "revoked" {
            return false;
        }
        if row.auth_kind != "oauth" {
            return true;
        }
        // Without the app's client secret no call is made at all.
        let secret = self.secret_vault().ok().and_then(|vault| {
            let db = self.db();
            Self::connection_secret_in(&vault, &db, id, "oauth_client_secret")
                .ok()
                .flatten()
        });
        let (Some(client_id), Some(secret)) = (row.client_id.as_deref(), secret) else {
            return true;
        };
        let Ok(token) = self.github_token(id) else { return true };
        github::revoke_oauth_grant(client_id, &secret, &token).is_err()
    }

    /// Delete = revoke: status flips, secrets and grants are deleted
    /// in the same transaction, the row stays for audit, the id is
    /// never reused, and the account stays claimed (still 409). The
    /// GitHub grant is revoked first when possible; see `Revocation`.
    pub fn revoke_connection(&self, id: &str, actor: &str) -> Result<Revocation> {
        let manual_grant_removal = self.revoke_github_grant(id);
        // Serialise with an in-flight token mint/refresh for this
        // connection (see `github_token`): it publishes its secret and
        // cache entry first, and the revoke then removes both.
        let lock = refresh_lock(id);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        let row = self.tx(|c| {
            let existing = Self::connection_in(c, id)?;
            if existing.status != "revoked" {
                c.execute(
                    "UPDATE connections SET status='revoked', updated_at=?2 WHERE id=?1",
                    params![id, now_ms()],
                )?;
                c.execute("DELETE FROM connection_secrets WHERE connection_id=?1", [id])?;
                c.execute("DELETE FROM agent_connections WHERE connection_id=?1", [id])?;
                c.execute("DELETE FROM connection_boards WHERE connection_id=?1", [id])?;
                Self::audit_in(c, actor, "connection.revoke", id, &existing.display_name)?;
            }
            Self::connection_in(c, id)
        })?;
        self.clear_github_token(&id);
        drop_refresh_lock(&id);
        // Relay slice: a revoked connection kills every live lease
        // for it. Correctness does not depend on the relay hearing
        // about it (15m lease bound), but dropping here means no
        // relay status/event under the dead lease is accepted after
        // this point, and no new mint/dispatch can happen.
        self.revoke_relay_leases_for_connection(&id);
        self.notify();
        Ok(Revocation { connection: row, manual_grant_removal })
    }

    /// Rotate / set one secret (private key, refresh token, webhook
    /// secret, OAuth client secret). Clears the cached access token.
    pub fn rotate_connection_secret(
        &self,
        id: &str,
        secret_kind: &str,
        secret_value: &str,
        actor: &str,
    ) -> Result<()> {
        if secret_value.trim().is_empty() || secret_value.len() > 16_384 {
            return Err(bad("secret must be 1..=16384 characters"));
        }
        let vault = self.secret_vault()?;
        // Authentication secrets (not the webhook secret) change who
        // Krino authenticates as. Bump the credential generation FIRST
        // so any in-flight mint under the old credential cannot
        // publish, then serialise with it via the refresh lock.
        let is_auth_secret = secret_kind != "webhook_secret";
        if is_auth_secret {
            self.tx(|c| {
                let row = Self::connection_in(c, id)?;
                if row.status == "revoked" {
                    return Err(conn_err("CONNECTION_REVOKED", 409, format!("Connection {id} was revoked")));
                }
                Self::bump_cred_generation_in(c, id)
            })?;
        }
        let lock = refresh_lock(id);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        self.tx(|c| {
            let row = Self::connection_in(c, id)?;
            if row.status == "revoked" {
                return Err(conn_err(
                    "CONNECTION_REVOKED",
                    409,
                    format!("Connection {id} was revoked"),
                ));
            }
            Self::set_connection_secret_in(&vault, c, id, secret_kind, secret_value.trim())?;
            if is_auth_secret {
                // The board proof was made under the old credential:
                // reads are refused until a successful re-verify, and
                // no proof started before this point can clear that.
                Self::bump_cred_generation_in(c, id)?;
                c.execute("UPDATE connection_boards SET reverify=1 WHERE connection_id=?1", [id])?;
            }
            Self::audit_in(c, actor, "connection.rotate_secret", id, secret_kind)?;
            Ok(())
        })?;
        self.clear_github_token(id);
        self.revoke_relay_leases_for_connection(id);
        self.notify();
        Ok(())
    }

    /// Record a verification outcome: success stamps
    /// `last_verified_at` (and clears the error); failure keeps the
    /// status active and records `last_error`.
    pub fn set_connection_verified(&self, id: &str, error: Option<&str>) -> Result<ConnectionRow> {
        let row = self.tx(|c| {
            if let Some(error) = error {
                c.execute(
                    "UPDATE connections SET last_error=?2, updated_at=?3 WHERE id=?1",
                    params![id, error, now_ms()],
                )?;
            } else {
                c.execute(
                    "UPDATE connections SET last_verified_at=?2, last_error=NULL, updated_at=?2 WHERE id=?1",
                    params![id, now_ms()],
                )?;
            }
            Self::connection_in(c, id)
        })?;
        self.notify();
        Ok(row)
    }

    // ---- agent grants -------------------------------------------------

    /// Grant an agent use of a connection (same workspace only).
    pub fn grant_agent_connection(
        &self,
        agent_id: &str,
        connection_id: &str,
        actor: &str,
    ) -> Result<()> {
        self.tx(|c| {
            let agent = Store::agent_in(c, agent_id)?;
            let conn = Self::connection_in(c, connection_id)?;
            if conn.status == "revoked" {
                return Err(conn_err(
                    "CONNECTION_REVOKED",
                    409,
                    format!("Connection {connection_id} was revoked"),
                ));
            }
            let agent_ws = agent.workspace_id.ok_or_else(|| {
                bad("Agent has no workspace; grant the connection after the agent has one")
            })?;
            if agent_ws != conn.workspace_id {
                return Err(bad(
                    "Connection and agent are in different workspaces",
                ));
            }
            c.execute(
                "INSERT OR IGNORE INTO agent_connections(agent_id,connection_id,workspace_id,granted_by,granted_at)
                 VALUES(?1,?2,?3,?4,?5)",
                params![agent_id, connection_id, conn.workspace_id, actor, now_ms()],
            )?;
            Self::audit_in(
                c,
                actor,
                "connection.grant",
                connection_id,
                &json!({"agent_id":agent_id}).to_string(),
            )?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    pub fn ungrant_agent_connection(
        &self,
        agent_id: &str,
        connection_id: &str,
        actor: &str,
    ) -> Result<()> {
        self.tx(|c| {
            c.execute(
                "DELETE FROM agent_connections WHERE agent_id=?1 AND connection_id=?2",
                params![agent_id, connection_id],
            )?;
            Self::audit_in(
                c,
                actor,
                "connection.ungrant",
                connection_id,
                &json!({"agent_id":agent_id}).to_string(),
            )?;
            Ok(())
        })?;
        // Relay slice: an ungranted agent's live leases for this
        // connection are dead — the next dispatch re-validates the
        // grant anyway, but drop the leases now.
        self.revoke_relay_leases_for_agent(agent_id, connection_id);
        self.notify();
        Ok(())
    }

    pub fn agent_connections(&self, agent_id: &str) -> Result<Vec<ConnectionRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!(
            "SELECT {CONNECTION_COLS_C} FROM connections c JOIN agent_connections ac ON ac.connection_id=c.id
             WHERE ac.agent_id=?1 ORDER BY c.account_login COLLATE NOCASE"
        ))?;
        let rows = st
            .query_map([agent_id], connection_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The agent's granted connections as public JSON (never secrets).
    pub fn agent_connections_json(&self, agent_id: &str) -> Result<Vec<Value>> {
        let rows = self.agent_connections(agent_id)?;
        let db = self.db();
        rows.iter()
            .map(|row| {
                let flags = Self::secret_flags_in(&db, &row.id)?;
                Ok(row.to_public_json(&flags))
            })
            .collect()
    }

    pub fn connection_agent_ids(&self, connection_id: &str) -> Result<Vec<String>> {
        let db = self.db();
        let mut st = db.prepare(
            "SELECT agent_id FROM agent_connections WHERE connection_id=?1 ORDER BY agent_id",
        )?;
        let rows = st
            .query_map([connection_id], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// The active connections an agent is granted in a workspace.
    pub(crate) fn granted_connections_in(
        c: &Connection,
        agent_id: &str,
        workspace_id: i64,
    ) -> Result<Vec<ConnectionRow>> {
        let mut st = c.prepare(&format!(
            "SELECT {CONNECTION_COLS_C} FROM connections c JOIN agent_connections ac ON ac.connection_id=c.id
             WHERE ac.agent_id=?1 AND c.workspace_id=?2 AND c.status='active' ORDER BY c.id"
        ))?;
        let rows = st
            .query_map(params![agent_id, workspace_id], connection_row)?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Validate a connection for one agent: it exists, is active, is
    /// in the agent's workspace, and the agent is granted it.
    pub(crate) fn validate_connection_for_agent_in(
        c: &Connection,
        connection_id: &str,
        agent_id: &str,
        workspace_id: i64,
    ) -> Result<ConnectionRow> {
        let conn = Self::connection_in(c, connection_id)?;
        if conn.status == "revoked" {
            return Err(conn_err(
                "CONNECTION_REVOKED",
                409,
                format!("Connection {connection_id} was revoked"),
            ));
        }
        if conn.status != "active" {
            return Err(conn_err(
                "CONNECTION_NOT_GRANTED",
                409,
                format!("Connection {connection_id} is {}", conn.status),
            ));
        }
        if conn.workspace_id != workspace_id {
            return Err(bad("Connection is in a different workspace"));
        }
        let granted: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_connections WHERE agent_id=?1 AND connection_id=?2)",
            params![agent_id, connection_id],
            |r| r.get(0),
        )?;
        if !granted {
            return Err(conn_err(
                "CONNECTION_NOT_GRANTED",
                409,
                format!("Agent {agent_id} is not granted connection {connection_id}"),
            ));
        }
        Ok(conn)
    }

    /// Resolve the connection a role's agent uses: an explicit id is
    /// validated; otherwise the agent's grants decide — exactly one
    /// grant wins, several are ambiguous (None: the step blocks with
    /// CONNECTION_MISSING so the operator picks), zero is None.
    pub(crate) fn resolve_connection_for_agent_in(
        c: &Connection,
        agent_id: &str,
        workspace_id: i64,
        explicit: Option<&str>,
    ) -> Result<Option<String>> {
        if let Some(id) = explicit.filter(|s| !s.trim().is_empty()) {
            let conn = Self::validate_connection_for_agent_in(c, id, agent_id, workspace_id)?;
            return Ok(Some(conn.id));
        }
        let granted = Self::granted_connections_in(c, agent_id, workspace_id)?;
        match granted.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some(one.id.clone())),
            _ => Ok(None),
        }
    }

    /// Validate a list of connection ids for a run/schedule/trigger:
    /// each exists, is active, and is in this workspace. Returns the
    /// ids as given. (Grant-to-agent is checked per role at bind time.)
    pub(crate) fn validate_connection_ids_in(
        c: &Connection,
        ids: &[String],
        workspace_id: i64,
    ) -> Result<()> {
        for id in ids {
            let conn = Self::connection_in(c, id)?;
            if conn.status == "revoked" {
                return Err(conn_err(
                    "CONNECTION_REVOKED",
                    409,
                    format!("Connection {id} was revoked"),
                ));
            }
            if conn.status != "active" {
                return Err(conn_err(
                    "CONNECTION_NOT_GRANTED",
                    409,
                    format!("Connection {id} is {}", conn.status),
                ));
            }
            if conn.workspace_id != workspace_id {
                return Err(bad(format!("Connection {id} is in a different workspace")));
            }
        }
        Ok(())
    }

    /// Is `repo` (owner/repo) inside the connection's repo list? An
    /// empty list means "no repo restriction declared" — the list is
    /// a scope the operator narrows, not a default-allow.
    pub fn connection_allows_repo(conn: &ConnectionRow, repo: &str) -> bool {
        conn.repos
            .iter()
            .any(|r| r.eq_ignore_ascii_case(repo.trim()))
    }

    /// Resolve the connection a task works through: the task's own
    /// connection first (set at materialisation from its run binding,
    /// or on the direct task at creation), else the task agent's
    /// unique grant. Several grants with no explicit pick resolve to
    /// None — the launch then has no GitHub context, exactly like a
    /// task with no connection at all.
    pub(crate) fn resolve_task_connection_in(
        c: &Connection,
        task: &TaskRow,
    ) -> Result<Option<ConnectionRow>> {
        if let Some(id) = &task.connection_id {
            return Ok(Some(Self::connection_in(c, id)?));
        }
        let Some(agent_id) = &task.agent_id else {
            return Ok(None);
        };
        let granted = Self::granted_connections_in(c, agent_id, task.workspace_id)?;
        match granted.as_slice() {
            [one] => Ok(Some(one.clone())),
            _ => Ok(None),
        }
    }

    // ---- trust grants -------------------------------------------------

    /// Record (or replace) the live trust grant for one
    /// (workflow, revision, workspace): the exact definition revision
    /// a schedule/trigger may start, and the connections that run may
    /// bind. Editing the workflow (new revision) voids it — the
    /// unique live index is per revision.
    ///
    /// Trust-relaxation auto-send: `auto_send_kinds` names the
    /// action kinds a `when: "trust"` gate may auto-approve under
    /// this grant (empty = no auto-send, the Guarded default);
    /// `expires_at` is an epoch-ms deadline, or `None` for no
    /// expiry. Both are recorded on the grant and in the audit trail.
    pub fn create_trust_grant(
        &self,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        connection_ids: &[String],
        script_trust: bool,
        auto_send_kinds: &[String],
        expires_at: Option<i64>,
        actor: &str,
    ) -> Result<TrustGrantRow> {
        self.create_trust_grant_scoped(
            workflow_id,
            definition_revision,
            workspace_id,
            connection_ids,
            script_trust,
            auto_send_kinds,
            expires_at,
            actor,
            None,
        )
    }

    /// Record (or replace) the live trust grant for one
    /// (workflow, revision, workspace, operator scope). `operator_scope`
    /// None is the legacy unscoped grant; Some(name) scopes the grant
    /// to that operator (normalised, case-insensitive). Scoped grants
    /// coexist with each other and with the unscoped grant.
    pub fn create_trust_grant_scoped(
        &self,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        connection_ids: &[String],
        script_trust: bool,
        auto_send_kinds: &[String],
        expires_at: Option<i64>,
        actor: &str,
        operator_scope: Option<&str>,
    ) -> Result<TrustGrantRow> {
        validate_auto_send_kinds(auto_send_kinds)?;
        let operator_scope = operator_scope
            .map(crate::auth::normalize_person_name)
            .transpose()?;
        let row = self.tx(|c| {
            let workflow = Self::workflow_in(c, workflow_id)?;
            if workflow.revision != definition_revision {
                return Err(bad(format!(
                    "Trust grants are per revision: workflow is at revision {}, not {definition_revision}",
                    workflow.revision
                )));
            }
            Self::validate_connection_ids_in(c, connection_ids, workspace_id)?;
            let now = now_ms();
            // Explicit replace, not ON CONFLICT: the live index is an
            // expression index (COALESCE(operator_scope,'')), which an
            // ON CONFLICT target cannot name. The replace lookup is
            // exact-scope: creating a scoped grant must not overwrite
            // the unscoped grant (or another operator's grant).
            let existing = Self::live_trust_grant_exact_in(
                c,
                workflow_id,
                definition_revision,
                workspace_id,
                operator_scope.as_deref(),
            )?;
            let id = format!("tg_{}", random_alnum(12));
            match existing {
                Some(old) => {
                    c.execute(
                        "UPDATE workflow_trust_grants SET id=?2,connection_ids=?3,script_trust=?4,auto_send_kinds=?5,operator_scope=?6,granted_by=?7,granted_at=?8,expires_at=?9 WHERE id=?1",
                        params![old.id, id, serde_json::to_string(connection_ids)?, script_trust as i64,
                            serde_json::to_string(auto_send_kinds)?, operator_scope, actor, now, expires_at],
                    )?;
                }
                None => {
                    c.execute(
                        "INSERT INTO workflow_trust_grants(id,workflow_id,definition_revision,workspace_id,connection_ids,script_trust,auto_send_kinds,operator_scope,granted_by,granted_at,expires_at,revoked_at)
                         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,NULL)",
                        params![id, workflow_id, definition_revision, workspace_id,
                            serde_json::to_string(connection_ids)?, script_trust as i64,
                            serde_json::to_string(auto_send_kinds)?, operator_scope, actor, now, expires_at],
                    )?;
                }
            }
            Self::audit_in(
                c,
                actor,
                "workflow.trust_grant",
                workflow_id,
                &json!({"revision":definition_revision,"workspace_id":workspace_id,"connection_ids":connection_ids,"script_trust":script_trust,"auto_send_kinds":auto_send_kinds,"expires_at":expires_at,"operator_scope":operator_scope}).to_string(),
            )?;
            Self::live_trust_grant_exact_in(c, workflow_id, definition_revision, workspace_id, operator_scope.as_deref())?
                .ok_or_else(|| internal("Trust grant was not recorded"))
        })?;
        // Trust-relaxation auto-send: a (re-)grant resumes runs
        // blocked at a trust gate this grant now covers — the mirror
        // of a rebind resuming a connection-blocked run.
        self.resume_trust_gates(&row)?;
        self.notify();
        Ok(row)
    }

    /// The live grant for one (workflow, revision, workspace) that a
    /// caller with *proven* scope `caller_scope` may use. An unscoped
    /// (NULL) grant matches any caller; a scoped grant matches only
    /// its own scope. A caller that cannot prove a scope
    /// (`caller_scope` None) matches only unscoped grants —
    /// fail-closed: an unprovable caller never inherits another
    /// operator's scoped grant. `live_trust_grant_in` is that
    /// fail-closed read (no proven scope).
    pub(crate) fn live_trust_grant_scoped_in(
        c: &Connection,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        caller_scope: Option<&str>,
    ) -> Result<Option<TrustGrantRow>> {
        // Two query shapes: the scoped one binds the caller's scope
        // as ?5, the fail-closed one has no scope parameter at all
        // (binding a 5th parameter to a 4-parameter query errors).
        const COLS: &str = "SELECT id,workflow_id,definition_revision,workspace_id,connection_ids,script_trust,auto_send_kinds,granted_by,granted_at,expires_at,revoked_at,operator_scope FROM workflow_trust_grants";
        Ok(match caller_scope {
            Some(scope) => c
                .query_row(
                    &format!(
                        "{COLS} WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL
                           AND (expires_at IS NULL OR expires_at>?4) AND (operator_scope IS NULL OR operator_scope=?5 COLLATE NOCASE)
                         ORDER BY operator_scope IS NOT NULL DESC LIMIT 1"
                    ),
                    params![workflow_id, definition_revision, workspace_id, now_ms(), scope],
                    trust_grant_row,
                )
                .optional()?,
            None => c
                .query_row(
                    &format!(
                        "{COLS} WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL
                           AND (expires_at IS NULL OR expires_at>?4) AND operator_scope IS NULL"
                    ),
                    params![workflow_id, definition_revision, workspace_id, now_ms()],
                    trust_grant_row,
                )
                .optional()?,
        })
    }

    /// Exact-scope live read (for grant replacement): None matches
    /// only the unscoped grant, Some(scope) only that scope's grant.
    pub(crate) fn live_trust_grant_exact_in(
        c: &Connection,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        operator_scope: Option<&str>,
    ) -> Result<Option<TrustGrantRow>> {
        const COLS: &str = "SELECT id,workflow_id,definition_revision,workspace_id,connection_ids,script_trust,auto_send_kinds,granted_by,granted_at,expires_at,revoked_at,operator_scope FROM workflow_trust_grants";
        Ok(match operator_scope {
            Some(scope) => c
                .query_row(
                    &format!(
                        "{COLS} WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL
                           AND (expires_at IS NULL OR expires_at>?4) AND operator_scope=?5 COLLATE NOCASE"
                    ),
                    params![workflow_id, definition_revision, workspace_id, now_ms(), scope],
                    trust_grant_row,
                )
                .optional()?,
            None => c
                .query_row(
                    &format!(
                        "{COLS} WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL
                           AND (expires_at IS NULL OR expires_at>?4) AND operator_scope IS NULL"
                    ),
                    params![workflow_id, definition_revision, workspace_id, now_ms()],
                    trust_grant_row,
                )
                .optional()?,
        })
    }

    pub(crate) fn live_trust_grant_in(
        c: &Connection,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
    ) -> Result<Option<TrustGrantRow>> {
        Self::live_trust_grant_scoped_in(c, workflow_id, definition_revision, workspace_id, None)
    }

    /// Trust-relaxation auto-send: a live trust grant for this
    /// workflow and workspace at *any* revision, if one exists. Used
    /// only to tell a revision mismatch apart from "no grant at
    /// all" when a trust gate blocks — the gate still opens for a
    /// human either way; the audit reason is what differs. Same
    /// scoping as the exact-revision read: an unprovable caller sees
    /// only unscoped grants.
    pub(crate) fn live_trust_grant_any_revision_in(
        c: &Connection,
        workflow_id: &str,
        workspace_id: i64,
    ) -> Result<Option<TrustGrantRow>> {
        Self::live_trust_grant_any_revision_scoped_in(c, workflow_id, workspace_id, None)
    }

    pub(crate) fn live_trust_grant_any_revision_scoped_in(
        c: &Connection,
        workflow_id: &str,
        workspace_id: i64,
        caller_scope: Option<&str>,
    ) -> Result<Option<TrustGrantRow>> {
        const COLS: &str = "SELECT id,workflow_id,definition_revision,workspace_id,connection_ids,script_trust,auto_send_kinds,granted_by,granted_at,expires_at,revoked_at,operator_scope FROM workflow_trust_grants";
        Ok(match caller_scope {
            Some(scope) => c
                .query_row(
                    &format!(
                        "{COLS} WHERE workflow_id=?1 AND workspace_id=?2 AND revoked_at IS NULL
                           AND (expires_at IS NULL OR expires_at>?3) AND (operator_scope IS NULL OR operator_scope=?4 COLLATE NOCASE)
                         ORDER BY definition_revision DESC LIMIT 1"
                    ),
                    params![workflow_id, workspace_id, now_ms(), scope],
                    trust_grant_row,
                )
                .optional()?,
            None => c
                .query_row(
                    &format!(
                        "{COLS} WHERE workflow_id=?1 AND workspace_id=?2 AND revoked_at IS NULL
                           AND (expires_at IS NULL OR expires_at>?3) AND operator_scope IS NULL
                         ORDER BY definition_revision DESC LIMIT 1"
                    ),
                    params![workflow_id, workspace_id, now_ms()],
                    trust_grant_row,
                )
                .optional()?,
        })
    }

    pub fn live_trust_grant(
        &self,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
    ) -> Result<Option<TrustGrantRow>> {
        Self::live_trust_grant_in(&self.db(), workflow_id, definition_revision, workspace_id)
    }

    /// The live grant a caller with proven scope may use (see
    /// `live_trust_grant_scoped_in`).
    pub fn live_trust_grant_scoped(
        &self,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        caller_scope: Option<&str>,
    ) -> Result<Option<TrustGrantRow>> {
        Self::live_trust_grant_scoped_in(&self.db(), workflow_id, definition_revision, workspace_id, caller_scope)
    }

    /// Revoke every live grant for one (workflow, revision,
    /// workspace), whatever its scope — the legacy behaviour, so a
    /// desk-wide revoke still clears scoped grants too.
    pub fn revoke_trust_grant(
        &self,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        actor: &str,
    ) -> Result<()> {
        self.revoke_trust_grant_scoped(workflow_id, definition_revision, workspace_id, actor, None)
            .map(|_| ())
    }

    /// Revoke live grants for one (workflow, revision, workspace).
    /// `operator_scope` None revokes all scopes; Some(scope) revokes
    /// only that scope's grant (and the unscoped grant is untouched).
    /// Returns the number of grants revoked.
    pub fn revoke_trust_grant_scoped(
        &self,
        workflow_id: &str,
        definition_revision: i64,
        workspace_id: i64,
        actor: &str,
        operator_scope: Option<&str>,
    ) -> Result<usize> {
        let operator_scope = operator_scope
            .map(crate::auth::normalize_person_name)
            .transpose()?;
        // Connections covered by every live grant this revoke will
        // kill, so their relay leases die with them.
        let covered: Vec<String> = {
            let db = self.db();
            let mut st = db.prepare(
                "SELECT connection_ids FROM workflow_trust_grants WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL AND (expires_at IS NULL OR expires_at>?4)",
            )?;
            let rows = st
                .query_map(params![workflow_id, definition_revision, workspace_id, now_ms()], |r| {
                    r.get::<_, String>(0)
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut ids = vec![];
            for row in rows {
                let list: Vec<String> = serde_json::from_str(&row).unwrap_or_default();
                ids.extend(list);
            }
            ids
        };
        let revoked = self.tx(|c| {
            let n = match &operator_scope {
                Some(scope) => c.execute(
                    "UPDATE workflow_trust_grants SET revoked_at=?4 WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL AND operator_scope=?5 COLLATE NOCASE",
                    params![workflow_id, definition_revision, workspace_id, now_ms(), scope],
                )?,
                None => c.execute(
                    "UPDATE workflow_trust_grants SET revoked_at=?4 WHERE workflow_id=?1 AND definition_revision=?2 AND workspace_id=?3 AND revoked_at IS NULL",
                    params![workflow_id, definition_revision, workspace_id, now_ms()],
                )?,
            };
            Self::audit_in(
                c,
                actor,
                "workflow.trust_grant_revoked",
                workflow_id,
                &json!({"revision":definition_revision,"workspace_id":workspace_id,"operator_scope":operator_scope}).to_string(),
            )?;
            Ok(n)
        })?;
        // Relay slice: a revoked trust grant kills every live lease
        // for the connections it covered.
        for id in &covered {
            self.revoke_relay_leases_for_connection(id);
        }
        self.notify();
        Ok(revoked)
    }

    // ---- in-memory access tokens --------------------------------------

    /// Clear the cached access token for a connection (revoke, rotate,
    /// OAuth invalidation).
    pub fn clear_github_token(&self, connection_id: &str) {
        self.github_tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(connection_id);
    }

    /// The access token for a connection, minted on demand and cached
    /// in memory for 55 minutes. Never persisted, never returned by
    /// any API. A GitHub App mints an installation token from its JWT;
    /// OAuth refreshes its stored refresh token (and stores a rotated
    /// refresh token when GitHub returns one). On `invalid_grant` the
    /// OAuth connection is revoked, audited, and the operator is
    /// notified — the token is dead, not retryable.
    pub(crate) fn cached_github_token(&self, connection_id: &str) -> Option<String> {
        let cache = self.github_tokens.lock().unwrap_or_else(|p| p.into_inner());
        match cache.get(connection_id) {
            Some((token, expires_at)) if *expires_at > now_ms() + 60_000 => Some(token.clone()),
            _ => None,
        }
    }

    pub fn github_token(&self, connection_id: &str) -> Result<String> {
        // Never trust the cache for a connection that is not active.
        // This also rejects unknown ids before any lock is created.
        {
            let db = self.db();
            let row = Self::connection_in(&db, connection_id)?;
            if row.status == "revoked" {
                return Err(conn_err(
                    "CONNECTION_REVOKED",
                    409,
                    format!("Connection {connection_id} was revoked"),
                ));
            }
            if row.status != "active" {
                return Err(conn_err(
                    "CONNECTION_NOT_GRANTED",
                    409,
                    format!("Connection {connection_id} is {}", row.status),
                ));
            }
        }
        if let Some(token) = self.cached_github_token(connection_id) {
            return Ok(token);
        }
        // One refresh per connection at a time: OAuth refresh tokens
        // rotate, so two concurrent refreshes would make the loser see
        // invalid_grant and revoke a healthy connection. Waiters find
        // the winner's token in the cache.
        let lock = refresh_lock(connection_id);
        let _guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(token) = self.cached_github_token(connection_id) {
            return Ok(token);
        }
        let generation = self.credential_generation(connection_id)?;
        let (auth_kind, app_id, installation_id, client_id, workspace_id) = {
            let db = self.db();
            let row = Self::connection_in(&db, connection_id)?;
            if row.status == "revoked" {
                return Err(conn_err(
                    "CONNECTION_REVOKED",
                    409,
                    format!("Connection {connection_id} was revoked"),
                ));
            }
            if row.status != "active" {
                return Err(conn_err(
                    "CONNECTION_NOT_GRANTED",
                    409,
                    format!("Connection {connection_id} is {}", row.status),
                ));
            }
            (
                row.auth_kind,
                row.app_id,
                row.installation_id,
                row.client_id,
                row.workspace_id,
            )
        };
        let vault = self.secret_vault()?;
        // Read the secrets under the db guard, then release it: the
        // network call below must never hold the store's db mutex.
        let minted: Result<(String, i64, Option<String>)> = (|| {
            match auth_kind.as_str() {
                "github_app" => {
                    let app_id = app_id.ok_or_else(|| bad("GitHub App connection has no app_id"))?;
                    let installation_id = installation_id
                        .ok_or_else(|| bad("GitHub App connection has no installation_id"))?;
                    let key = {
                        let db = self.db();
                        Self::connection_secret_in(&vault, &db, connection_id, "app_private_key")?
                    }
                    .ok_or_else(|| bad("GitHub App connection has no private key"))?;
                    let (token, expires) =
                        github::mint_installation_token(&app_id, &key, installation_id)?;
                    Ok((token, expires, None))
                }
                "oauth" => {
                    let client_id = client_id
                        .ok_or_else(|| bad("OAuth connection has no client_id"))?;
                    let (client_secret, refresh) = {
                        let db = self.db();
                        (
                            Self::connection_secret_in(&vault, &db, connection_id, "oauth_client_secret")?,
                            Self::connection_secret_in(&vault, &db, connection_id, "oauth_refresh_token")?,
                        )
                    };
                    let refresh = refresh.ok_or_else(|| bad("OAuth connection has no refresh token"))?;
                    let (token, new_refresh, expires) =
                        github::refresh_oauth_token(&client_id, client_secret.as_deref(), &refresh)?;
                    Ok((token, expires, new_refresh))
                }
                other => Err(bad(format!("Unknown auth kind {other}"))),
            }
        })();
        let (token, expires, new_refresh) = match minted {
            Ok(v) => v,
            Err(e) if e.code == "CONNECTION_REVOKED" && auth_kind == "oauth" => {
                // The refresh token is dead: revoke, audit, notify, but
                // only if this mint still belongs to the current
                // credential. A mint supplanted by a rotation must not
                // revoke the credential the operator just set.
                let stale = self.tx(|c| {
                    if Self::cred_generation_in(c, connection_id)? != generation {
                        return Ok(true);
                    }
                    c.execute(
                        "UPDATE connections SET status='revoked', last_error='OAuth refresh token rejected (invalid_grant)', updated_at=?2 WHERE id=?1",
                        params![connection_id, now_ms()],
                    )?;
                    c.execute("DELETE FROM connection_secrets WHERE connection_id=?1", [connection_id])?;
                    c.execute("DELETE FROM agent_connections WHERE connection_id=?1", [connection_id])?;
                    c.execute("DELETE FROM connection_boards WHERE connection_id=?1", [connection_id])?;
                    Self::audit_in(c, "system", "connection.revoke", connection_id, "OAuth refresh token rejected (invalid_grant)")?;
                    Self::post_system_channel_in(c, workspace_id, "GitHub connection revoked", &format!("Connection {connection_id} was revoked: GitHub rejected its OAuth refresh token."), now_ms(), None)?;
                    Ok(false)
                });
                if matches!(stale, Ok(true)) {
                    return Err(conn_err(
                        "CONNECTION_CREDENTIAL_CHANGED",
                        409,
                        "The connection's credentials were rotated during authentication; retry",
                    ));
                }
                self.clear_github_token(connection_id);
                drop_refresh_lock(connection_id);
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        // Publish atomically against revoke: the active re-check, the
        // secret save and the cache insert all happen under ONE db
        // guard, and `revoke_connection` takes this connection's
        // refresh lock (held here) around its commit and cache clear,
        // so a revoked connection can never get a secret or a cached
        // token back.
        let db = self.db();
        let still_active = Self::connection_in(&db, connection_id)
            .map(|r| r.status == "active")
            .unwrap_or(false);
        if !still_active {
            return Err(conn_err(
                "CONNECTION_REVOKED",
                409,
                format!("Connection {connection_id} is no longer active"),
            ));
        }
        if Self::cred_generation_in(&db, connection_id)? != generation {
            return Err(conn_err(
                "CONNECTION_CREDENTIAL_CHANGED",
                409,
                "The connection's credentials were rotated during authentication; retry",
            ));
        }
        // The rotated refresh token is the only valid one now. If it
        // cannot be saved, still cache the fresh access token so the
        // connection keeps working until it expires, and report it.
        let mut store_error = None;
        if let Some(refresh) = new_refresh {
            if let Err(e) =
                Self::set_connection_secret_in(&vault, &db, connection_id, "oauth_refresh_token", &refresh)
            {
                eprintln!("krino: connection {connection_id}: rotated OAuth refresh token could not be saved: {}", e.message);
                store_error = Some(e);
            }
        }
        self.github_tokens
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(connection_id.to_owned(), (token.clone(), expires));
        drop(db);
        match store_error {
            Some(e) => Err(e),
            None => Ok(token),
        }
    }

    /// Verify a connection end to end (mint + one API read) and record
    /// the outcome. A failure sets `last_error` and leaves the status
    /// active — verification never revokes on its own, except the
    /// OAuth `invalid_grant` path inside `github_token`.
    pub fn test_connection(&self, id: &str) -> Result<ConnectionRow> {
        let verified = (|| -> Result<()> {
            // A board-mapped connection is verified against the actual
            // board (fresh token, account identity, read + write), not
            // only the repository-level probe.
            if self.connection_board_json(id)?.is_object() {
                return self.verify_mapped_board(id);
            }
            let token = self.github_token(id)?;
            let row = self.connection(id)?;
            github::api_get(&token, connection_verification_probe(&row.auth_kind))?;
            Ok(())
        })();
        match verified {
            Ok(()) => self.set_connection_verified(id, None),
            Err(e) => {
                let msg = e.message.clone();
                let _ = self.set_connection_verified(id, Some(&msg));
                Err(e)
            }
        }
    }

    // ---- OAuth state nonces -------------------------------------------

    /// Store a single-use OAuth state nonce (10-minute expiry).
    /// The value is the JSON the callback needs (workspace, client,
    /// scopes, pending connection id).
    pub fn store_oauth_state(&self, nonce: &str, value: &Value) -> Result<()> {
        let db = self.db();
        db.execute(
            "INSERT INTO meta(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![
                format!("oauth_state:{nonce}"),
                json!({"value":value,"expires_at":now_ms()+600_000}).to_string()
            ],
        )?;
        Ok(())
    }

    /// Take (consume) a stored OAuth state nonce; None when unknown
    /// or expired.
    pub fn take_oauth_state(&self, nonce: &str) -> Result<Option<Value>> {
        let db = self.db();
        let raw: Option<String> = db
            .query_row(
                "SELECT value FROM meta WHERE key=?1",
                [format!("oauth_state:{nonce}")],
                |r| r.get(0),
            )
            .optional()?;
        let Some(raw) = raw else { return Ok(None) };
        db.execute(
            "DELETE FROM meta WHERE key=?1",
            [format!("oauth_state:{nonce}")],
        )?;
        let parsed: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let expired = parsed
            .get("expires_at")
            .and_then(Value::as_i64)
            .is_some_and(|exp| exp <= now_ms());
        if expired {
            return Ok(None);
        }
        Ok(parsed.get("value").cloned())
    }
}

/// What a run start asks for in connections: per-role explicit
/// bindings (`bindings: [{role, agent_id?, connection_id?}]`) and
/// run-level connection ids (`connection_ids: [...]`). Templates
/// never pin a concrete connection id; the binding picks it here.
#[derive(Clone, Debug, Default)]
pub struct RunConnectionRequest {
    pub bindings: Vec<(String, Option<String>)>,
    pub agent_bindings: Vec<(String, String)>,
    pub connection_ids: Vec<String>,
}

impl RunConnectionRequest {
    /// Every connection id the run may bind, deduplicated.
    pub fn all_ids(&self) -> Vec<String> {
        let mut out = self.connection_ids.clone();
        for (_, conn) in &self.bindings {
            if let Some(conn) = conn {
                if !out.contains(conn) {
                    out.push(conn.clone());
                }
            }
        }
        out
    }

    pub fn connection_for_role(&self, role: &str) -> Option<&str> {
        self.bindings
            .iter()
            .find(|(r, _)| r == role)
            .and_then(|(_, c)| c.as_deref())
    }

    pub fn agent_for_role(&self, role: &str) -> Option<&str> {
        self.agent_bindings
            .iter()
            .find(|(r, _)| r == role)
            .map(|(_, a)| a.as_str())
    }
}

/// The trust check a schedule/trigger passes as the run-start
/// `check` closure: returns the exact approved trust value IFF a
/// live grant exists for (workflow, revision, workspace) and its
/// connection list covers every connection the run will bind (and
/// the grant carries script trust when the definition has scripts).
/// Anything else returns None, so the run start refuses with
/// SCRIPT_TRUST_REQUIRED / CONNECTION_NOT_GRANTED instead of
/// starting an untrusted run.
pub(crate) fn grant_trust_check_in(
    c: &Connection,
    workflow: &WorkflowRow,
    workspace_path: &str,
    requested: &RunConnectionRequest,
) -> Result<Option<Value>> {
    let workspace_id = Store::workspace_id_in(c, workspace_path)?;
    let Some(grant) = Store::live_trust_grant_in(c, &workflow.id, workflow.revision, workspace_id)?
    else {
        return Ok(None);
    };
    if workflow.definition.has_scripts() && !grant.script_trust {
        return Ok(None);
    }
    if !requested
        .all_ids()
        .iter()
        .all(|id| grant.connection_ids.contains(id))
    {
        return Ok(None);
    }
    Ok(Some(json!({
        "revision": workflow.revision,
        "definition": workflow.definition,
        "workspace": workspace_path,
    })))
}

/// Parse a `connection_ids` JSON body field into a clean id list.
pub fn parse_connection_ids(v: Option<&Value>) -> Result<Vec<String>> {    let Some(v) = v else { return Ok(vec![]) };
    if v.is_null() {
        return Ok(vec![]);
    }
    let arr = v
        .as_array()
        .ok_or_else(|| bad("connection_ids must be a list of connection ids"))?;
    let mut out = Vec::new();
    for item in arr {
        let s = item
            .as_str()
            .ok_or_else(|| bad("connection_ids must be a list of connection ids"))?
            .trim();
        if s.is_empty() || s.len() > 64 || s.contains('\0') {
            return Err(bad("connection_ids entries must be non-empty ids"));
        }
        if !out.contains(&s.to_owned()) {
            out.push(s.to_owned());
        }
    }
    Ok(out)
}

/// Parse per-role connection bindings from a run-start body:
/// `[{"role": "...", "agent_id": "...", "connection_id": "..."}]`.
pub fn parse_role_bindings(v: Option<&Value>) -> Result<RunConnectionRequest> {
    let mut out = RunConnectionRequest::default();
    let Some(v) = v else { return Ok(out) };
    if v.is_null() {
        return Ok(out);
    }
    let arr = v
        .as_array()
        .ok_or_else(|| bad("bindings must be a list of {role, agent_id?, connection_id?}"))?;
    for item in arr {
        let obj = item
            .as_object()
            .ok_or_else(|| bad("bindings entries must be objects"))?;
        let role = obj
            .get("role")
            .and_then(Value::as_str)
            .ok_or_else(|| bad("bindings entries need a role"))?
            .trim()
            .to_owned();
        if role.is_empty() {
            return Err(bad("bindings entries need a non-empty role"));
        }
        let connection_id = obj
            .get("connection_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(agent_id) = obj
            .get("agent_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        {
            out.agent_bindings.push((role.clone(), agent_id));
        }
        out.bindings.push((role, connection_id));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn github_connection_verification_uses_token_appropriate_endpoint() {
        assert_eq!(connection_verification_probe("github_app"), "/installation/repositories");
        assert_eq!(connection_verification_probe("oauth"), "/user");
    }

    fn workspace(s: &Db, dir: &tempfile::TempDir) -> i64 {
        Store::workspace_id_in(&s.db(), &dir.path().to_string_lossy()).unwrap()
    }

    fn app_body(ws: i64) -> Value {
        json!({
            "kind": "github", "auth_kind": "github_app",
            "workspace_id": ws, "account_login": "octo-org", "account_id": 42,
            "app_id": "12345", "installation_id": 678,
            "private_key": "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
            "repos": ["octo-org/repo-a"]
        })
    }

    #[test]
    fn per_account_uniqueness_survives_revocation_and_case() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        let row = s.create_connection(&app_body(ws), "operator").unwrap();
        assert_eq!(row.id.len(), 17); // conn_ + 12
        assert_eq!(row.status, "active");
        // Same account, other auth kind: still 409 with the existing id.
        let mut oauth = app_body(ws);
        oauth["auth_kind"] = json!("oauth");
        oauth.as_object_mut().unwrap().remove("app_id");
        oauth.as_object_mut().unwrap().remove("installation_id");
        oauth.as_object_mut().unwrap().remove("private_key");
        oauth["client_id"] = json!("cid");
        let err = s.create_connection(&oauth, "operator").unwrap_err();
        assert_eq!(err.code, "CONNECTION_EXISTS");
        assert!(err.message.contains(&row.id));
        // Case-only login rename still conflicts.
        let mut renamed = app_body(ws);
        renamed["account_login"] = json!("Octo-Org");
        renamed.as_object_mut().unwrap().remove("account_id");
        assert_eq!(
            s.create_connection(&renamed, "operator").unwrap_err().code,
            "CONNECTION_EXISTS"
        );
        // Revocation does NOT free the account.
        s.revoke_connection(&row.id, "operator").unwrap();
        assert_eq!(
            s.create_connection(&app_body(ws), "operator").unwrap_err().code,
            "CONNECTION_EXISTS"
        );
        // Same account in another workspace is fine.
        let mut other_ws = app_body(ws + 100);
        other_ws["workspace_id"] = json!(ws + 100);
        s.db()
            .execute(
                "INSERT INTO workspaces(id,path,name,created_at) VALUES(?1,?2,'other',?3)",
                params![ws + 100, "/tmp/other-ws", now_ms()],
            )
            .unwrap();
        let _ = other_ws;
        let ok = s
            .create_connection(
                &json!({"kind":"github","auth_kind":"github_app","workspace_id":ws+100,
                    "account_login":"octo-org","account_id":42,"app_id":"12345","installation_id":678,
                    "private_key":"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"}),
                "operator",
            )
            .unwrap();
        assert_eq!(ok.account_login.as_deref(), Some("octo-org"));

        // Revoke deleted the secrets and kept the row for audit.
        let revoked = s.connection(&row.id).unwrap();
        assert_eq!(revoked.status, "revoked");
        let vault = s.secret_vault().unwrap();
        assert!(Store::connection_secret_in(&vault, &s.db(), &row.id, "app_private_key")
            .unwrap()
            .is_none());
        assert!(s.verify_audit().unwrap().is_ok());
    }

    #[test]
    fn public_json_never_contains_secrets() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        let row = s.create_connection(&app_body(ws), "operator").unwrap();
        let pub_json = s.connection_public_json(&row.id).unwrap();
        assert_eq!(pub_json["has_app_key"], true);
        assert_eq!(pub_json["has_refresh_token"], false);
        let rendered = pub_json.to_string();
        assert!(!rendered.contains("AAAA"));
        assert!(!rendered.contains("PRIVATE KEY"));
        assert!(!rendered.contains("secret_value"));
        // Bad key: verification records last_error, status stays active.
        let tested = s.test_connection(&row.id);
        assert!(tested.is_err());
        let after = s.connection(&row.id).unwrap();
        assert_eq!(after.status, "active");
        assert!(after.last_error.is_some());
    }

    #[test]
    fn secrets_are_encrypted_at_rest_and_legacy_rows_migrate_on_read() {
        let (s, d) = test_store();
        // Pin this fixture's backend before the first write. Auto may choose
        // the host keyring, while this test verifies keyfile status below.
        crate::secrets::SecretVault::load_with(&s.root, crate::secrets::KeyPreference::Keyfile)
            .unwrap();
        let ws = workspace(&s, &d);
        let row = s.create_connection(&app_body(ws), "operator").unwrap();
        // The stored row holds ciphertext, never the key.
        let raw: String = s
            .db()
            .query_row(
                "SELECT secret_value FROM connection_secrets WHERE connection_id=?1 AND secret_kind='app_private_key'",
                [&row.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(raw.starts_with("enc:v1:"), "stored secret must be encrypted: {raw}");
        assert!(!raw.contains("AAAA"));
        // Reading it back still yields the plaintext.
        let vault = s.secret_vault().unwrap();
        assert_eq!(
            Store::connection_secret_in(&vault, &s.db(), &row.id, "app_private_key")
                .unwrap()
                .as_deref(),
            Some("-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----")
        );
        // A legacy verbatim row decrypts on read and is encrypted
        // in place by that read (the fixture has no webhook secret
        // yet, so insert the legacy row directly).
        s.db()
            .execute(
                "INSERT OR REPLACE INTO connection_secrets(connection_id,secret_kind,secret_value) VALUES(?1,'webhook_secret','legacy-webhook-secret')",
                [&row.id],
            )
            .unwrap();
        assert_eq!(
            Store::connection_secret_in(&vault, &s.db(), &row.id, "webhook_secret")
                .unwrap()
                .as_deref(),
            Some("legacy-webhook-secret")
        );
        let migrated: String = s
            .db()
            .query_row(
                "SELECT secret_value FROM connection_secrets WHERE connection_id=?1 AND secret_kind='webhook_secret'",
                [&row.id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(migrated.starts_with("enc:v1:"), "legacy row must be encrypted after one read");
        // The settings surface reports the honest backend.
        assert_eq!(s.secret_encryption_status(), "keyfile");
    }

    #[test]
    fn repos_narrow_without_approval_widen_needs_confirm() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        let row = s.create_connection(&app_body(ws), "operator").unwrap();
        let narrowed = s
            .update_connection(&row.id, &json!({"repos": []}), "operator")
            .unwrap();
        assert!(narrowed.repos.is_empty());
        let err = s
            .update_connection(&row.id, &json!({"repos": ["octo-org/repo-b"]}), "operator")
            .unwrap_err();
        assert_eq!(err.code, "CONNECTION_SCOPE_DENIED");
        let widened = s
            .update_connection(
                &row.id,
                &json!({"repos": ["octo-org/repo-b"], "confirm_widen": true}),
                "operator",
            )
            .unwrap();
        assert_eq!(widened.repos, vec!["octo-org/repo-b"]);
        // Secrets are never accepted on update.
        assert!(s
            .update_connection(&row.id, &json!({"private_key": "x"}), "operator")
            .is_err());
    }

    #[test]
    fn agent_grants_gate_use() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let agent = s
            .create_agent(
                &json!({"name": "Builder", "role": "Builds", "tool": "copilot", "project": d.path().to_string_lossy()}),
                "operator",
            )
            .unwrap();
        let conn = s.create_connection(&app_body(ws), "operator").unwrap();
        // Not granted yet: validation refuses with CONNECTION_NOT_GRANTED.
        let err = Store::validate_connection_for_agent_in(&s.db(), &conn.id, &agent.id, ws)
            .unwrap_err();
        assert_eq!(err.code, "CONNECTION_NOT_GRANTED");
        assert_eq!(
            Store::resolve_connection_for_agent_in(&s.db(), &agent.id, ws, None)
                .unwrap(),
            None
        );
        s.grant_agent_connection(&agent.id, &conn.id, "operator").unwrap();
        assert_eq!(
            Store::validate_connection_for_agent_in(&s.db(), &conn.id, &agent.id, ws)
                .unwrap()
                .id,
            conn.id
        );
        assert_eq!(
            Store::resolve_connection_for_agent_in(&s.db(), &agent.id, ws, None)
                .unwrap(),
            Some(conn.id.clone())
        );
        // A second grant makes resolution ambiguous (None) instead of guessing.
        let conn2 = s
            .create_connection(
                &json!({"kind":"github","auth_kind":"github_app","workspace_id":ws,
                    "account_login":"other-org","account_id":43,"app_id":"12345","installation_id":679,
                    "private_key":"-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----"}),
                "operator",
            )
            .unwrap();
        s.grant_agent_connection(&agent.id, &conn2.id, "operator").unwrap();
        assert_eq!(
            Store::resolve_connection_for_agent_in(&s.db(), &agent.id, ws, None)
                .unwrap(),
            None
        );
        // Explicit is still fine, and ungrant restores the unique grant.
        assert_eq!(
            Store::resolve_connection_for_agent_in(&s.db(), &agent.id, ws, Some(&conn.id))
                .unwrap(),
            Some(conn.id.clone())
        );
        s.ungrant_agent_connection(&agent.id, &conn2.id, "operator").unwrap();
        assert_eq!(
            Store::resolve_connection_for_agent_in(&s.db(), &agent.id, ws, None)
                .unwrap(),
            Some(conn.id.clone())
        );
    }

    #[test]
    fn trust_grant_is_per_revision_and_covers_connections() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        let wf = s
            .create_workflow(
                &json!({"name":"W","definition":{"version":2,"steps":[{"key":"t","kind":"task","role":"coder",
                    "title":"T","brief":"B","done_when":"Done","connection_kind":"github"}]}}),
                now_ms(),
            )
            .unwrap();
        let conn = s.create_connection(&app_body(ws), "operator").unwrap();
        let grant = s
            .create_trust_grant(&wf.id, wf.revision, ws, &[conn.id.clone()], true, &[], None, "operator")
            .unwrap();
        assert!(grant.script_trust);
        assert_eq!(grant.connection_ids, vec![conn.id.clone()]);
        // Trust-relaxation auto-send: no kinds granted means no
        // auto-send — the Guarded default.
        assert!(grant.auto_send_kinds.is_empty());
        assert!(grant.expires_at.is_none());
        assert!(s
            .live_trust_grant(&wf.id, wf.revision, ws)
            .unwrap()
            .is_some());
        // A new revision voids it.
        assert!(s
            .live_trust_grant(&wf.id, wf.revision + 1, ws)
            .unwrap()
            .is_none());
        s.revoke_trust_grant(&wf.id, wf.revision, ws, "operator").unwrap();
        assert!(s
            .live_trust_grant(&wf.id, wf.revision, ws)
            .unwrap()
            .is_none());
    }

    #[test]
    fn trust_grant_records_auto_send_kinds_and_expiry() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        let wf = s
            .create_workflow(
                &json!({"name":"W","definition":{"version":2,"steps":[{"key":"t","kind":"task","role":"coder",
                    "title":"T","brief":"B","done_when":"Done"}]}}),
                now_ms(),
            )
            .unwrap();
        // Unknown kinds are rejected: a misspelled kind can never
        // silently widen a grant.
        let err = s
            .create_trust_grant(
                &wf.id, wf.revision, ws, &[], false,
                &["external_publish".to_string(), "publish_everything".to_string()],
                None, "operator",
            )
            .unwrap_err();
        assert_eq!(err.code, "BAD_REQUEST");
        assert!(s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().is_none());
        // A grant naming the irreversible kinds explicitly, with an
        // expiry, round-trips through the live read.
        let grant = s
            .create_trust_grant(
                &wf.id, wf.revision, ws, &[], false,
                &["external_publish".to_string(), "message".to_string()],
                Some(now_ms() + 3_600_000), "operator",
            )
            .unwrap();
        assert_eq!(grant.auto_send_kinds, vec!["external_publish", "message"]);
        assert!(grant.expires_at.is_some());
        let live = s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().unwrap();
        assert_eq!(live.auto_send_kinds, vec!["external_publish", "message"]);
        // Once past its expiry the grant is dead: the live read
        // returns nothing, so the next auto-send blocks.
        s.db()
            .execute(
                "UPDATE workflow_trust_grants SET expires_at=?1 WHERE id=?2",
                params![now_ms() - 1, grant.id],
            )
            .unwrap();
        assert!(s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().is_none());
    }

    #[test]
    fn trust_grant_scoped_to_one_operator_matches_only_that_operator() {
        let (s, d) = test_store();
        let ws = workspace(&s, &d);
        let wf = s
            .create_workflow(
                &json!({"name":"W","definition":{"version":2,"steps":[{"key":"t","kind":"task","role":"coder",
                    "title":"T","brief":"B","done_when":"Done"}]}}),
                now_ms(),
            )
            .unwrap();
        // A scoped grant is invisible to a caller that cannot prove
        // a scope (fail-closed) and to another operator.
        let grant = s
            .create_trust_grant_scoped(&wf.id, wf.revision, ws, &[], true, &[], None, "ada", Some("Ada"))
            .unwrap();
        assert_eq!(grant.operator_scope.as_deref(), Some("ada"));
        assert!(s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().is_none());
        assert!(s
            .live_trust_grant_scoped(&wf.id, wf.revision, ws, Some("bob"))
            .unwrap()
            .is_none());
        assert!(s
            .live_trust_grant_scoped(&wf.id, wf.revision, ws, Some("ADA"))
            .unwrap()
            .is_some());
        // A scoped grant coexists with the unscoped grant for the
        // same triple, and an unscoped grant matches any caller.
        let unscoped = s
            .create_trust_grant(&wf.id, wf.revision, ws, &[], true, &[], None, "operator")
            .unwrap();
        assert_eq!(unscoped.operator_scope, None);
        assert!(s
            .live_trust_grant_scoped(&wf.id, wf.revision, ws, Some("bob"))
            .unwrap()
            .is_some());
        assert!(s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().is_some());
        // Re-granting the same scope replaces it without touching
        // the unscoped grant; revoking one scope leaves the other.
        let again = s
            .create_trust_grant_scoped(&wf.id, wf.revision, ws, &[], false, &[], None, "ada", Some("ada"))
            .unwrap();
        assert!(!again.script_trust);
        assert!(s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().is_some());
        assert_eq!(
            s.revoke_trust_grant_scoped(&wf.id, wf.revision, ws, "ada", Some("ada")).unwrap(),
            1
        );
        assert!(s
            .live_trust_grant_scoped(&wf.id, wf.revision, ws, Some("ada"))
            .unwrap()
            .is_some(), "the unscoped grant still matches Ada after her scoped grant is revoked");
        assert_eq!(
            s.revoke_trust_grant_scoped(&wf.id, wf.revision, ws, "operator", None).unwrap(),
            1
        );
        assert!(s.live_trust_grant(&wf.id, wf.revision, ws).unwrap().is_none());
    }

    mod grant_revoke {
        use super::*;
        use crate::github::mock::{Mock, Req, Resp};
        use base64::Engine as _;

        const APP_KEY: &str = include_str!("../../tests/fixtures/test_app_key.pem");

        fn workspace(s: &Db, dir: &tempfile::TempDir) -> i64 {
            Store::workspace_id_in(&s.db(), &dir.path().to_string_lossy()).unwrap()
        }

        fn oauth_conn(s: &Db, dir: &tempfile::TempDir, with_client_secret: bool) -> String {
            let ws = workspace(s, dir);
            let row = s
                .create_connection(
                    &json!({"kind":"github","auth_kind":"oauth","workspace_id":ws,"account_login":"octo","account_id":42,"client_id":"cid","scopes":["read:user"]}),
                    "op",
                )
                .unwrap();
            s.rotate_connection_secret(&row.id, "oauth_refresh_token", "rt-0", "op").unwrap();
            if with_client_secret {
                s.rotate_connection_secret(&row.id, "oauth_client_secret", "cs", "op").unwrap();
            }
            row.id
        }

        /// Refresh answers a token; the grant DELETE answers `revoke`.
        fn oauth_mock(revoke: Resp) -> Mock {
            let revoke = std::sync::Mutex::new(Some(revoke));
            Mock::start(move |req: &Req| match (req.method.as_str(), req.path.as_str()) {
                ("POST", "/login/oauth/access_token") => {
                    Resp::json(200, json!({"access_token":"tok-1","refresh_token":"rt-1","expires_in":28800}))
                }
                ("DELETE", "/applications/cid/grant") => {
                    let r = revoke.lock().unwrap().take().expect("one revoke answer");
                    Resp { status: r.status, headers: r.headers, body: r.body }
                }
                _ => Resp::json(404, json!({"message":"Not Found"})),
            })
        }

        fn assert_local_revoke(s: &Db, id: &str) {
            assert_eq!(s.connection(id).unwrap().status, "revoked");
            assert!(s.github_token(id).is_err(), "revoked connection mints no token");
            let vault = s.secret_vault().unwrap();
            let db = s.db();
            assert!(Store::connection_secret_in(&vault, &db, id, "oauth_refresh_token").unwrap().is_none());
        }

        #[test]
        fn oauth_revoke_calls_the_grant_endpoint_and_removes_the_connection() {
            let (s, d) = test_store();
            let id = oauth_conn(&s, &d, true);
            let m = oauth_mock(Resp { status: 204, headers: vec![], body: String::new() });
            let out = s.revoke_connection(&id, "op").unwrap();
            assert!(!out.manual_grant_removal);
            assert_local_revoke(&s, &id);
            let calls = m.calls();
            let deletes: Vec<_> = calls.iter().filter(|c| c.method == "DELETE").collect();
            assert_eq!(deletes.len(), 1, "exactly one revoke call");
            let del = deletes[0];
            assert_eq!(del.method, "DELETE");
            assert_eq!(del.path, "/applications/cid/grant");
            let basic = base64::engine::general_purpose::STANDARD.encode("cid:cs");
            assert_eq!(del.auth, format!("Basic {basic}"));
            let body: Value = serde_json::from_str(&del.body).unwrap();
            assert_eq!(body, json!({"access_token": "tok-1"}), "grant named by the minted access token");
        }

        #[test]
        fn github_app_revoke_makes_no_github_call_and_flags_the_manual_step() {
            let (s, d) = test_store();
            let ws = workspace(&s, &d);
            let row = s
                .create_connection(
                    &json!({"kind":"github","auth_kind":"github_app","workspace_id":ws,"account_login":"octo-org","account_id":42,"app_id":"12345","installation_id":678,"private_key":APP_KEY}),
                    "op",
                )
                .unwrap();
            let m = Mock::start(|_: &Req| Resp::json(500, json!({"message":"unexpected"})));
            let out = s.revoke_connection(&row.id, "op").unwrap();
            assert!(out.manual_grant_removal);
            assert!(m.calls().is_empty(), "no GitHub call for a GitHub App connection");
            assert_eq!(s.connection(&row.id).unwrap().status, "revoked");
        }

        #[test]
        fn oauth_revoke_treats_a_404_as_already_revoked() {
            let (s, d) = test_store();
            let id = oauth_conn(&s, &d, true);
            let m = oauth_mock(Resp::json(404, json!({"message":"Not Found"})));
            let out = s.revoke_connection(&id, "op").unwrap();
            assert!(!out.manual_grant_removal, "a 404 means the grant is already gone");
            assert_local_revoke(&s, &id);
            assert!(m.calls().iter().any(|c| c.method == "DELETE"), "the revoke was attempted");
        }

        #[test]
        fn oauth_revoke_with_github_unreachable_removes_the_connection_and_flags_the_manual_step() {
            let (s, d) = test_store();
            let id = oauth_conn(&s, &d, true);
            // Mint and cache the access token while GitHub answers, then
            // take GitHub away: the revoke call is refused.
            let m = oauth_mock(Resp { status: 204, headers: vec![], body: String::new() });
            s.github_token(&id).unwrap();
            drop(m);
            let out = s.revoke_connection(&id, "op").unwrap();
            assert!(out.manual_grant_removal);
            assert_local_revoke(&s, &id);
        }

        #[test]
        fn a_failed_grant_revoke_still_removes_the_connection_and_flags_the_manual_step() {
            let (s, d) = test_store();
            let id = oauth_conn(&s, &d, true);
            let m = oauth_mock(Resp::json(500, json!({"message":"boom"})));
            let out = s.revoke_connection(&id, "op").unwrap();
            assert!(out.manual_grant_removal);
            assert_local_revoke(&s, &id);
            assert!(m.calls().iter().any(|c| c.method == "DELETE"), "the revoke was attempted");
        }

        #[test]
        fn without_a_client_secret_no_github_call_is_made_and_the_manual_step_is_flagged() {
            let (s, d) = test_store();
            let id = oauth_conn(&s, &d, false);
            let m = oauth_mock(Resp { status: 204, headers: vec![], body: String::new() });
            let out = s.revoke_connection(&id, "op").unwrap();
            assert!(out.manual_grant_removal);
            assert!(m.calls().is_empty(), "no refresh and no revoke without a client secret");
            assert_local_revoke(&s, &id);
        }
    }
}
