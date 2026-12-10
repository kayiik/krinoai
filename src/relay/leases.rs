//! JIT GitHub token brokering for relay runs: launch leases.
//!
//! A lease is the single dispatch-time authorisation for one run on
//! one relay. It is in-memory only (keyed by sha256 of the lease
//! token, on `Store::relay_leases`), single-run scoped, and expires
//! at `min(now + 15min, token_expiry)`.
//!
//! The shared `github_tokens` cache is deliberately NOT reused: it
//! is keyed by connection_id only, lives 55 minutes, and is shared
//! by all runs. A lease mints a fresh token per run, as late as
//! possible, straight from `github::mint_installation_token` /
//! `refresh_oauth_token` — and OAuth is DENIED for relay runs in v1
//! (an OAuth token carries account repo scope and cannot be
//! per-repo scoped; only GitHub App installation tokens are
//! per-installation and short-lived).
//!
//! Correctness never depends on the relay receiving a revoke: a
//! lease lives at most 15 minutes, the GitHub token at most an
//! hour, and main refuses any new mint/dispatch and any relay
//! status/event under a dead lease.
use crate::{github, store::*, util::*};
use serde_json::json;

/// One live launch lease, in memory only. The GitHub token itself is
/// never stored here — only the lease token's digest keys the row,
/// and the token travels once in the dispatch message.
#[derive(Clone, Debug)]
pub struct RelayLease {
    pub run_id: i64,
    pub role: String,
    pub agent_id: Option<String>,
    pub connection_id: String,
    pub workspace_id: i64,
    pub repos: Vec<String>,
    pub flags: Vec<String>,
    pub allowed_dirs: Vec<String>,
    pub issued_at: i64,
    pub expires_at: i64,
}

/// Lease lifetime: 15 minutes, or the GitHub token's expiry,
/// whichever is sooner.
pub const LEASE_TTL_MS: i64 = 15 * 60_000;

fn lease_digest(lease_token: &str) -> String {
    sha256_hex(lease_token)
}

impl Store {
    /// Dispatch-time re-validation + fresh mint for one relay run,
    /// in `github_env` / materialisation order:
    /// connection active -> agent granted -> every requested repo in
    /// scope -> live trust grant covering the requested AND
    /// actually-bound ids (script_trust exact-match when the
    /// workflow has scripts) -> mint. Any failure means: do not
    /// mint, do not dispatch, the step stays blocked.
    ///
    /// `workflow` is `Some((workflow_id, revision, has_scripts))`
    /// for workflow/schedule/trigger starts; `None` for manual
    /// starts, which are exempt from the trust-grant check exactly
    /// like local manual starts.
    ///
    /// Returns (github_token, token_expires_at_ms). The token is
    /// never cached and never persisted.
    pub fn github_token_for_lease(
        &self,
        connection_id: &str,
        repos: &[String],
        agent_id: Option<&str>,
        workspace_id: i64,
        workflow: Option<(&str, i64, bool)>,
    ) -> Result<(String, i64)> {
        let conn = {
            let db = self.db();
            let conn = Self::connection_in(&db, connection_id)?;
            if conn.status == "revoked" {
                return Err(Error::new(
                    409,
                    "CONNECTION_REVOKED",
                    format!("Connection {connection_id} was revoked"),
                ));
            }
            if conn.status != "active" {
                return Err(Error::new(
                    409,
                    "CONNECTION_NOT_GRANTED",
                    format!("Connection {connection_id} is {}", conn.status),
                ));
            }
            if let Some(agent) = agent_id {
                Self::validate_connection_for_agent_in(&db, connection_id, agent, workspace_id)?;
            }
            conn
        };
        // Repo scope: connection_allows_repo is the authority, and
        // an empty repos list allows NO repos — never allow-all.
        if repos.is_empty() {
            return Err(bad(
                "Connection has no repositories in scope for a relay run; narrow the connection's repos first",
            ));
        }
        for repo in repos {
            if !Self::connection_allows_repo(&conn, repo) {
                return Err(Error::new(
                    409,
                    "CONNECTION_NOT_GRANTED",
                    format!("Connection {connection_id} does not allow repository {repo}"),
                ));
            }
        }
        if let Some((workflow_id, revision, has_scripts)) = workflow {
            let db = self.db();
            let wf = Self::workflow_in(&db, workflow_id)?;
            if wf.revision != revision {
                return Err(bad(format!(
                    "Trust grant check failed: workflow {workflow_id} is at revision {}, not {revision}",
                    wf.revision
                )));
            }
            let Some(grant) = Self::live_trust_grant_in(&db, workflow_id, revision, workspace_id)? else {
                return Err(Error::new(
                    409,
                    "CONNECTION_NOT_GRANTED",
                    format!("No live trust grant covers workflow {workflow_id} revision {revision} for this workspace"),
                ));
            };
            if !grant.connection_ids.contains(&connection_id.to_owned()) {
                return Err(Error::new(
                    409,
                    "CONNECTION_NOT_GRANTED",
                    format!("Trust grant for workflow {workflow_id} does not cover connection {connection_id}"),
                ));
            }
            if has_scripts && !grant.script_trust {
                return Err(Error::new(
                    409,
                    "CONNECTION_NOT_GRANTED",
                    format!("Trust grant for workflow {workflow_id} does not carry script trust"),
                ));
            }
        }
        match conn.auth_kind.as_str() {
            "github_app" => {
                let app_id = conn
                    .app_id
                    .clone()
                    .ok_or_else(|| bad("GitHub App connection has no app_id"))?;
                let installation_id = conn
                    .installation_id
                    .ok_or_else(|| bad("GitHub App connection has no installation_id"))?;
                let vault = self.secret_vault()?;
                let db = self.db();
                let key = Self::connection_secret_in(&vault, &db, connection_id, "app_private_key")?
                    .ok_or_else(|| bad("GitHub App connection has no private key"))?;
                let (token, expires) =
                    github::mint_installation_token(&app_id, &key, installation_id)?;
                let _ = self.audit(
                    "relay",
                    "relay.token.mint",
                    connection_id,
                    &json!({"auth_kind": "github_app", "repos": repos}).to_string(),
                );
                Ok((token, expires))
            }
            "oauth" => Err(bad(
                "OAuth connections cannot run on a relay in v1: an OAuth token carries account repo scope and cannot be per-repo scoped; use a GitHub App connection",
            )),
            other => Err(bad(format!("Unknown auth kind {other}"))),
        }
    }

    /// Record a lease for a run whose GitHub token was just minted
    /// by [`Store::github_token_for_lease`]. Returns the raw lease
    /// token (shown once, in the dispatch message only); only its
    /// sha256 digest is stored.
    pub fn mint_relay_lease(
        &self,
        run_id: i64,
        role: &str,
        agent_id: Option<String>,
        connection_id: &str,
        workspace_id: i64,
        repos: Vec<String>,
        flags: Vec<String>,
        allowed_dirs: Vec<String>,
        token_expires_at: i64,
    ) -> Result<String> {
        let lease_token = format!("krino_lease_{}", token());
        let now = now_ms();
        let lease = RelayLease {
            run_id,
            role: role.to_owned(),
            agent_id,
            connection_id: connection_id.to_owned(),
            workspace_id,
            repos: repos.clone(),
            flags,
            allowed_dirs,
            issued_at: now,
            expires_at: now.saturating_add(LEASE_TTL_MS).min(token_expires_at),
        };
        self.relay_leases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(lease_digest(&lease_token), lease);
        let _ = self.audit(
            "relay",
            "relay.lease.mint",
            &run_id.to_string(),
            &json!({"connection_id": connection_id, "repos": repos, "expires_at": now.saturating_add(LEASE_TTL_MS).min(token_expires_at)}).to_string(),
        );
        Ok(lease_token)
    }

    /// Validate a presented lease token for one run: digest match,
    /// same run, not expired. Returns the lease, or None.
    pub fn validate_relay_lease(&self, lease_token: &str, run_id: i64) -> Option<RelayLease> {
        let leases = self.relay_leases.lock().unwrap_or_else(|p| p.into_inner());
        let lease = leases.get(&lease_digest(lease_token))?;
        if lease.run_id != run_id || lease.expires_at <= now_ms() {
            return None;
        }
        Some(lease.clone())
    }

    /// The relay's JIT re-request for an already-leased run: the
    /// lease is re-validated, then a fresh token is minted through
    /// the same dispatch-time checks as the original mint. The
    /// GitHub token is never stored on the lease, so a re-request
    /// always re-mints rather than replaying a stored token.
    pub fn relay_token_for_lease(
        &self,
        lease_token: &str,
        run_id: i64,
        workflow: Option<(&str, i64, bool)>,
    ) -> Result<String> {
        let Some(lease) = self.validate_relay_lease(lease_token, run_id) else {
            return Err(Error::new(403, "LEASE_INVALID", "Lease token is unknown, expired, or for another run"));
        };
        let (token, _) = self.github_token_for_lease(
            &lease.connection_id,
            &lease.repos,
            lease.agent_id.as_deref(),
            lease.workspace_id,
            workflow,
        )?;
        let _ = self.audit(
            "relay",
            "relay.token.request",
            &run_id.to_string(),
            &json!({"connection_id": lease.connection_id}).to_string(),
        );
        Ok(token)
    }

    /// Drop one lease (run end). The relay drops the GitHub token
    /// and kills the child; main drops the lease.
    pub fn drop_relay_lease(&self, lease_token: &str) {
        self.relay_leases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&lease_digest(lease_token));
    }

    pub fn drop_relay_leases_for_run(&self, run_id: i64) {
        self.relay_leases
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, lease| lease.run_id != run_id);
    }

    /// Drop every live lease for one agent + connection (ungrant).
    /// Returns how many were dropped.
    pub fn revoke_relay_leases_for_agent(&self, agent_id: &str, connection_id: &str) -> usize {
        let mut leases = self.relay_leases.lock().unwrap_or_else(|p| p.into_inner());
        let before = leases.len();
        leases.retain(|_, lease| {
            !(lease.connection_id == connection_id
                && lease.agent_id.as_deref() == Some(agent_id))
        });
        let dropped = before - leases.len();
        drop(leases);
        if dropped > 0 {
            let _ = self.audit(
                "relay",
                "relay.lease.revoke",
                connection_id,
                &format!("{dropped} live lease(s) dropped for agent {agent_id}"),
            );
        }
        dropped
    }

    /// Drop every live lease for a connection (revoke / rotate /
    /// trust-grant revoke / ungrant). Returns how many were dropped.
    /// Correctness does not depend on the relay hearing about it:
    /// the 15-minute lease bound and main refusing new mints is
    /// what bounds the exposure.
    pub fn revoke_relay_leases_for_connection(&self, connection_id: &str) -> usize {
        let mut leases = self.relay_leases.lock().unwrap_or_else(|p| p.into_inner());
        let before = leases.len();
        leases.retain(|_, lease| lease.connection_id != connection_id);
        let dropped = before - leases.len();
        drop(leases);
        if dropped > 0 {
            let _ = self.audit(
                "relay",
                "relay.lease.revoke",
                connection_id,
                &format!("{dropped} live lease(s) dropped"),
            );
        }
        dropped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_mint_validate_revoke_scopes_to_one_run() {
        let (store, _dir) = test_store();
        let token = store
            .mint_relay_lease(
                11,
                "coder",
                Some("agent-1".into()),
                "conn-1",
                1,
                vec!["kayiik/facet".into()],
                vec!["--allow-all-tools".into()],
                vec!["/srv/repo".into()],
                now_ms() + 60 * 60_000,
            )
            .unwrap();
        let lease = store.validate_relay_lease(&token, 11).expect("lease must validate for its run");
        assert_eq!(lease.connection_id, "conn-1");
        assert_eq!(lease.repos, vec!["kayiik/facet".to_string()]);
        assert!(lease.expires_at <= now_ms() + LEASE_TTL_MS + 1000);
        assert!(store.validate_relay_lease(&token, 12).is_none(), "a lease for run A is rejected for run B");
        assert!(store.validate_relay_lease("krino_lease_wrong", 11).is_none());
        assert_eq!(store.revoke_relay_leases_for_connection("conn-1"), 1);
        assert!(store.validate_relay_lease(&token, 11).is_none(), "a revoked lease must stop validating");
        assert_eq!(store.revoke_relay_leases_for_connection("conn-1"), 0);
    }

    #[test]
    fn expired_lease_is_rejected() {
        let (store, _dir) = test_store();
        let token = store
            .mint_relay_lease(5, "coder", None, "conn-9", 1, vec!["a/b".into()], vec![], vec![], now_ms() - 1000)
            .unwrap();
        assert!(store.validate_relay_lease(&token, 5).is_none(), "an expired lease must be rejected");
    }

    #[test]
    fn token_for_lease_rejects_a_dead_lease_without_minting() {
        let (store, _dir) = test_store();
        let err = store.relay_token_for_lease("krino_lease_nope", 1, None).unwrap_err();
        assert_eq!(err.code, "LEASE_INVALID");
    }

    fn ws(store: &Store, dir: &tempfile::TempDir) -> i64 {
        Store::workspace_id_in(&store.db(), &dir.path().to_string_lossy()).unwrap()
    }

    fn app_conn(store: &Store, ws: i64) -> String {
        store
            .create_connection(
                &json!({
                    "kind": "github", "auth_kind": "github_app",
                    "workspace_id": ws, "account_login": "octo-org", "account_id": 42,
                    "app_id": "12345", "installation_id": 678,
                    "private_key": "-----BEGIN PRIVATE KEY-----\nAAAA\n-----END PRIVATE KEY-----",
                    "repos": ["octo-org/repo-a"]
                }),
                "operator",
            )
            .unwrap()
            .id
    }

    #[test]
    fn brokering_denies_oauth_revoked_and_out_of_scope_before_any_mint() {
        let (store, dir) = test_store();
        let ws = ws(&store, &dir);
        // OAuth: denied in v1 even though the connection is active.
        let oauth = store
            .create_connection(
                &json!({
                    "kind": "github", "auth_kind": "oauth",
                    "workspace_id": ws, "account_login": "octo-user", "account_id": 43,
                    "client_id": "cid", "repos": ["octo-org/repo-a"]
                }),
                "operator",
            )
            .unwrap();
        let err = store
            .github_token_for_lease(&oauth.id, &["octo-org/repo-a".to_string()], None, ws, None)
            .unwrap_err();
        assert!(err.message.contains("OAuth connections cannot run on a relay"), "{err}");

        // App connection, repo outside scope: blocked before mint.
        let app = app_conn(&store, ws);
        let err = store
            .github_token_for_lease(&app, &["octo-org/other".to_string()], None, ws, None)
            .unwrap_err();
        assert_eq!(err.code, "CONNECTION_NOT_GRANTED");

        // Empty scope allows no repos (never allow-all).
        let err = store.github_token_for_lease(&app, &[], None, ws, None).unwrap_err();
        assert!(err.message.contains("no repositories in scope"), "{err}");

        // A bad private key fails at signing, before any network call.
        let err = store
            .github_token_for_lease(&app, &["octo-org/repo-a".to_string()], None, ws, None)
            .unwrap_err();
        assert!(err.message.contains("RSA key") || err.message.contains("Private key"), "{err}");

        // Revoked: blocked, and live leases for it die with it.
        let lease = store
            .mint_relay_lease(21, "coder", None, &app, ws, vec!["octo-org/repo-a".into()], vec![], vec![], now_ms() + 60_000)
            .unwrap();
        assert!(store.validate_relay_lease(&lease, 21).is_some());
        store.revoke_connection(&app, "operator").unwrap();
        assert!(store.validate_relay_lease(&lease, 21).is_none(), "revoke must drop live leases");
        let err = store
            .github_token_for_lease(&app, &["octo-org/repo-a".to_string()], None, ws, None)
            .unwrap_err();
        assert_eq!(err.code, "CONNECTION_REVOKED");
    }
}
