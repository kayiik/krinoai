//! Operator access-code authentication (PBKDF2-HMAC-SHA256), persistent browser session cookies,
//! login throttling, and operator MCP steering keys.
use crate::{store::Store, util::*};
use base64::Engine;
use rusqlite::{params, OptionalExtension};
use sha2::{Digest, Sha256};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

const PBKDF2_ITERATIONS: u32 = 120_000;
const SESSION_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1000; // 30 days
pub const SESSION_COOKIE_NAME: &str = "krino_session";

/// Pure-Rust HMAC-SHA256 (zero extra crate dependencies).
fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        let h = Sha256::digest(key);
        k[..32].copy_from_slice(&h);
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

/// Pure-Rust PBKDF2-HMAC-SHA256 (32-byte derived key).
fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut block = Vec::with_capacity(salt.len() + 4);
    block.extend_from_slice(salt);
    block.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &block);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for i in 0..32 {
            out[i] ^= u[i];
        }
    }
    out
}

pub fn validate_access_code(code: &str) -> Result<&str> {
    let trimmed = code.trim();
    if trimmed.len() < 6 {
        return Err(bad("Access code must be at least 6 characters"));
    }
    if trimmed.len() > 256 {
        return Err(bad("Access code must be at most 256 characters"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(bad("Access code cannot contain control characters"));
    }
    Ok(trimmed)
}

pub fn hash_access_code(code: &str) -> Result<String> {
    let code = validate_access_code(code)?;
    let salt = *uuid::Uuid::new_v4().as_bytes();
    let derived = pbkdf2_sha256(code.as_bytes(), &salt, PBKDF2_ITERATIONS);
    let b64 = base64::engine::general_purpose::STANDARD;
    Ok(format!(
        "pbkdf2-sha256${PBKDF2_ITERATIONS}${}${}",
        b64.encode(salt),
        b64.encode(derived)
    ))
}

pub fn verify_access_code_hash(code: &str, stored: &str) -> bool {
    let parts: Vec<&str> = stored.split('$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2-sha256" {
        return false;
    }
    let Ok(iters) = parts[1].parse::<u32>() else { return false };
    if !(10_000..=1_000_000).contains(&iters) {
        return false;
    }
    let b64 = base64::engine::general_purpose::STANDARD;
    let Ok(salt) = b64.decode(parts[2]) else { return false };
    let Ok(expected) = b64.decode(parts[3]) else { return false };
    if expected.len() != 32 {
        return false;
    }
    let actual = pbkdf2_sha256(code.trim().as_bytes(), &salt, iters);
    let mut diff = 0u8;
    for (a, b) in actual.iter().zip(expected.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub fn has_access_code(store: &Store) -> bool {
    store
        .meta("access_code_hash")
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty())
}

pub fn set_access_code(store: &Store, code: &str) -> Result<()> {
    let hash = hash_access_code(code)?;
    store.set_meta("access_code_hash", &hash)?;
    Ok(())
}

pub fn verify_access_code(store: &Store, code: &str) -> bool {
    let Ok(Some(stored)) = store.meta("access_code_hash") else {
        return false;
    };
    verify_access_code_hash(code, &stored)
}

/// Persistent browser sessions (survive Krino restarts).
pub fn create_operator_session(store: &Store, label: &str) -> Result<String> {
    let raw = format!("ks_{}", token());
    let hash = sha256_hex(&raw);
    let now = now_ms();
    let exp = now + SESSION_TTL_MS;
    store.tx(|c| {
        c.execute("DELETE FROM operator_sessions WHERE expires_at <= ?1", [now])?;
        c.execute(
            "INSERT INTO operator_sessions(token_hash,created_at,expires_at,label) VALUES(?1,?2,?3,?4)",
            params![hash, now, exp, label],
        )?;
        Ok(())
    })?;
    Ok(raw)
}

/// Verify a persistent browser session. Returns the session's label
/// (the identity the session was created with) when the session is
/// live, so the caller can attribute the request to a named operator
/// instead of only knowing that *some* operator authenticated.
/// Labels `browser` / `browser-setup` are the generic desk labels:
/// callers map those to the desk's operator display name via
/// [`operator_identity`], so a single-operator desk behaves exactly
/// as before.
pub fn verify_operator_session(store: &Store, raw: &str) -> Option<String> {
    if raw.is_empty() {
        return None;
    }
    let hash = sha256_hex(raw);
    let now = now_ms();
    let c = store.db();
    c.query_row(
        "SELECT label FROM operator_sessions WHERE token_hash=?1 AND expires_at>?2",
        params![hash, now],
        |r| r.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// The actor identity for an authenticated operator request. A
/// named session label is the identity; a generic desk label (or no
/// label) falls back to the desk's operator display name, so
/// single-operator desks keep their old actor string.
pub fn operator_identity(session_label: Option<&str>, fallback: &str) -> String {
    match session_label.map(str::trim) {
        Some(label)
            if !label.is_empty() && label != "browser" && label != "browser-setup" =>
        {
            label.to_owned()
        }
        _ => {
            let fallback = fallback.trim();
            if fallback.is_empty() {
                "operator".to_owned()
            } else {
                fallback.to_owned()
            }
        }
    }
}

/// Normalise a per-operator scope / person name for matching:
/// trimmed, lower-cased, 1..=64 characters, letters/digits/space/
/// `-` / `_` / `.` only. Matching is case-insensitive so "Ada" and
/// "ada" are the same person.
pub fn normalize_person_name(name: &str) -> Result<String> {
    Ok(validate_person_name(name)?.to_lowercase())
}

/// Validate a person name (a human-task assignee, an operator
/// scope) without lower-casing it: trimmed, 1..=64 characters,
/// letters/digits/space/`-`/`_` (`.` also allowed). Callers compare
/// names case-insensitively.
pub fn validate_person_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.len() > 64 {
        return Err(bad("A person name must be 1..=64 characters"));
    }
    if name.chars().any(|c| !(c.is_ascii_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'))) {
        return Err(bad("A person name may only use letters, digits, spaces, - _ and ."));
    }
    Ok(name.to_owned())
}

pub fn revoke_operator_session(store: &Store, raw: &str) -> Result<()> {
    if raw.is_empty() {
        return Ok(());
    }
    let hash = sha256_hex(raw);
    store.tx(|c| {
        c.execute("DELETE FROM operator_sessions WHERE token_hash=?1", [hash])?;
        Ok(())
    })
}

pub fn revoke_all_operator_sessions(store: &Store) -> Result<()> {
    store.tx(|c| {
        c.execute("DELETE FROM operator_sessions", [])?;
        Ok(())
    })
}

pub fn extract_cookie<'a>(cookie_header: &'a str, name: &str) -> Option<&'a str> {
    for part in cookie_header.split(';') {
        let trimmed = part.trim();
        if let Some((k, v)) = trimmed.split_once('=') {
            if k.trim() == name {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}

pub fn session_cookie_header(raw: &str, secure: bool) -> String {
    let sec = if secure { "; Secure" } else { "" };
    format!("{SESSION_COOKIE_NAME}={raw}; HttpOnly; SameSite=Strict; Path=/; Max-Age=2592000{sec}")
}

pub fn clear_cookie_header() -> String {
    format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0")
}

/// One operator MCP key, without its secret.
#[derive(Clone, Debug, PartialEq)]
pub struct McpKey {
    pub id: String,
    pub label: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// Upper bound on active operator keys: every request verifies against this table, so an
/// unbounded set would be a cheap denial of service on the desk.
pub const MAX_OPERATOR_MCP_KEYS: usize = 20;

fn normalize_mcp_key_label(label: &str) -> Result<String> {
    let label = label.trim().to_ascii_lowercase();
    let valid = (1..=32).contains(&label.len())
        && label
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_');
    if !valid {
        return Err(bad("A key label is 1-32 characters: a-z, 0-9, - or _"));
    }
    Ok(label)
}

/// Mint a labelled operator key. The secret is returned once and never stored: only its hash is.
pub fn generate_operator_mcp_key(store: &Store, label: &str) -> Result<(String, String)> {
    let label = normalize_mcp_key_label(label)?;
    let key = format!("krino_mcp_{}", token());
    let id = format!("k-{}", token().chars().take(12).collect::<String>());
    let db = store.db();
    let active: i64 = db.query_row("SELECT COUNT(*) FROM mcp_keys WHERE revoked_at IS NULL", [], |r| r.get(0))?;
    if active as usize >= MAX_OPERATOR_MCP_KEYS {
        return Err(bad(format!(
            "At most {MAX_OPERATOR_MCP_KEYS} operator MCP keys can be active; revoke one first"
        )));
    }
    let taken: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM mcp_keys WHERE label=?1 COLLATE NOCASE AND revoked_at IS NULL)",
        [&label],
        |r| r.get(0),
    )?;
    if taken {
        return Err(bad(format!(
            "An active MCP key labelled \"{label}\" already exists; revoke it or pick another label"
        )));
    }
    db.execute(
        "INSERT INTO mcp_keys(id,label,key_hash,created_at) VALUES(?1,?2,?3,?4)",
        params![id, label, sha256_hex(&key), now_ms()],
    )?;
    Ok((key, id))
}

pub fn list_operator_mcp_keys(store: &Store) -> Result<Vec<McpKey>> {
    let db = store.db();
    let mut st = db.prepare(
        "SELECT id,label,created_at,last_used_at FROM mcp_keys WHERE revoked_at IS NULL ORDER BY created_at,label",
    )?;
    let rows = st.query_map([], |r| {
        Ok(McpKey {
            id: r.get(0)?,
            label: r.get(1)?,
            created_at: r.get(2)?,
            last_used_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

pub fn has_operator_mcp_key(store: &Store) -> bool {
    let active: i64 = {
        let db = store.db();
        db.query_row("SELECT COUNT(*) FROM mcp_keys WHERE revoked_at IS NULL", [], |r| r.get(0))
            .unwrap_or(0)
    };
    active > 0
        || store
            .meta("operator_mcp_token_hash")
            .ok()
            .flatten()
            .is_some_and(|s| !s.is_empty())
}

/// Verify a presented operator key. Returns the matching key so the caller can attribute the
/// request to a client label.
pub fn verify_operator_mcp_key(store: &Store, presented: &str) -> Option<McpKey> {
    if presented.is_empty() {
        return None;
    }
    let hash = sha256_hex(presented);
    let found = {
        let db = store.db();
        db.query_row(
            "SELECT id,label,created_at,last_used_at FROM mcp_keys WHERE key_hash=?1 AND revoked_at IS NULL",
            [&hash],
            |r| {
                Ok(McpKey {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    created_at: r.get(2)?,
                    last_used_at: r.get(3)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    };
    if let Some(key) = found {
        // Keep the comparison constant-time even though the lookup already matched by hash.
        let stored: Option<String> = {
            let db = store.db();
            db.query_row("SELECT key_hash FROM mcp_keys WHERE id=?1", [&key.id], |r| r.get(0))
                .optional()
                .ok()
                .flatten()
        };
        let Some(stored) = stored else { return None };
        if !crate::app::same_secret(&hash, &stored) {
            return None;
        }
        let now = now_ms();
        if key.last_used_at.is_none_or(|t| now.saturating_sub(t) > 60_000) {
            let db = store.db();
            let _ = db.execute("UPDATE mcp_keys SET last_used_at=?1 WHERE id=?2", params![now, key.id]);
        }
        return Some(key);
    }
    // One release of grace for databases whose legacy key was never imported.
    let legacy = store.meta("operator_mcp_token_hash").ok().flatten()?;
    crate::app::same_secret(&hash, &legacy).then(|| McpKey {
        id: "legacy".into(),
        label: "default".into(),
        created_at: 0,
        last_used_at: None,
    })
}

/// Revoke one key by id or label. Returns false when no active key matches.
pub fn revoke_operator_mcp_key(store: &Store, id_or_label: &str) -> Result<bool> {
    let now = now_ms();
    let revoked = {
        let db = store.db();
        db.execute(
            "UPDATE mcp_keys SET revoked_at=?1 WHERE revoked_at IS NULL AND (id=?2 OR label=?2 COLLATE NOCASE)",
            params![now, id_or_label],
        )?
    };
    if revoked > 0 {
        return Ok(true);
    }
    if id_or_label.eq_ignore_ascii_case("default") && store.meta("operator_mcp_token_hash")?.is_some() {
        store.delete_meta("operator_mcp_token_hash")?;
        return Ok(true);
    }
    Ok(false)
}

/// Revoke every active key (the operator asked for a clean slate).
pub fn revoke_all_operator_mcp_keys(store: &Store) -> Result<usize> {
    let now = now_ms();
    let revoked = {
        let db = store.db();
        db.execute("UPDATE mcp_keys SET revoked_at=?1 WHERE revoked_at IS NULL", params![now])?
    };
    store.delete_meta("operator_mcp_token_hash")?;
    Ok(revoked)
}

/// One relay key, without its secret. A relay key is minted on the
/// relay host (`krino-relay key --label <main-hostname>`) and pasted
/// into the main Krino's machine record; it authenticates the relay
/// host to main's launches and nothing else.
#[derive(Clone, Debug, PartialEq)]
pub struct RelayKey {
    pub id: String,
    pub label: String,
    pub created_at: i64,
    pub last_used_at: Option<i64>,
}

/// Same bound as operator MCP keys: every request verifies against
/// this table, so an unbounded set would be a cheap denial of service.
pub const MAX_RELAY_KEYS: usize = 20;

/// Mint a labelled relay key. The secret is returned once and never
/// stored: only its sha256 is. Modelled exactly on
/// [`generate_operator_mcp_key`]; the two key kinds are never
/// interchangeable — a relay secret verifies against `relay_keys`
/// only, an operator secret against `mcp_keys` only.
pub fn generate_relay_key(store: &Store, label: &str) -> Result<(String, String)> {
    let label = normalize_mcp_key_label(label)?;
    let key = format!("krino_relay_{}", token());
    let id = format!("rk-{}", token().chars().take(12).collect::<String>());
    let db = store.db();
    let active: i64 = db.query_row("SELECT COUNT(*) FROM relay_keys WHERE revoked_at IS NULL", [], |r| r.get(0))?;
    if active as usize >= MAX_RELAY_KEYS {
        return Err(bad(format!(
            "At most {MAX_RELAY_KEYS} relay keys can be active; revoke one first"
        )));
    }
    let taken: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM relay_keys WHERE label=?1 COLLATE NOCASE AND revoked_at IS NULL)",
        [&label],
        |r| r.get(0),
    )?;
    if taken {
        return Err(bad(format!(
            "An active relay key labelled \"{label}\" already exists; revoke it or pick another label"
        )));
    }
    db.execute(
        "INSERT INTO relay_keys(id,label,key_hash,created_at) VALUES(?1,?2,?3,?4)",
        params![id, label, sha256_hex(&key), now_ms()],
    )?;
    Ok((key, id))
}

pub fn list_relay_keys(store: &Store) -> Result<Vec<RelayKey>> {
    let db = store.db();
    let mut st = db.prepare(
        "SELECT id,label,created_at,last_used_at FROM relay_keys WHERE revoked_at IS NULL ORDER BY created_at,label",
    )?;
    let rows = st.query_map([], |r| {
        Ok(RelayKey {
            id: r.get(0)?,
            label: r.get(1)?,
            created_at: r.get(2)?,
            last_used_at: r.get(3)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

/// Verify a presented relay key. Returns the matching key so the
/// relay can attribute the launch to the main host's label.
pub fn verify_relay_key(store: &Store, presented: &str) -> Option<RelayKey> {
    if presented.is_empty() || !presented.starts_with("krino_relay_") {
        return None;
    }
    let hash = sha256_hex(presented);
    let found = {
        let db = store.db();
        db.query_row(
            "SELECT id,label,created_at,last_used_at FROM relay_keys WHERE key_hash=?1 AND revoked_at IS NULL",
            [&hash],
            |r| {
                Ok(RelayKey {
                    id: r.get(0)?,
                    label: r.get(1)?,
                    created_at: r.get(2)?,
                    last_used_at: r.get(3)?,
                })
            },
        )
        .optional()
        .ok()
        .flatten()
    }?;
    let stored: Option<String> = {
        let db = store.db();
        db.query_row("SELECT key_hash FROM relay_keys WHERE id=?1", [&found.id], |r| r.get(0))
            .optional()
            .ok()
            .flatten()
    };
    if !stored.is_some_and(|s| crate::app::same_secret(&hash, &s)) {
        return None;
    }
    let now = now_ms();
    if found.last_used_at.is_none_or(|t| now.saturating_sub(t) > 60_000) {
        let db = store.db();
        let _ = db.execute("UPDATE relay_keys SET last_used_at=?1 WHERE id=?2", params![now, found.id]);
    }
    Some(found)
}

/// Revoke one relay key by id or label. Returns false when no active key matches.
pub fn revoke_relay_key(store: &Store, id_or_label: &str) -> Result<bool> {
    let now = now_ms();
    let revoked = {
        let db = store.db();
        db.execute(
            "UPDATE relay_keys SET revoked_at=?1 WHERE revoked_at IS NULL AND (id=?2 OR label=?2 COLLATE NOCASE)",
            params![now, id_or_label],
        )?
    };
    Ok(revoked > 0)
}

pub fn revoke_all_relay_keys(store: &Store) -> Result<usize> {
    let now = now_ms();
    let revoked = {
        let db = store.db();
        db.execute("UPDATE relay_keys SET revoked_at=?1 WHERE revoked_at IS NULL", params![now])?
    };
    Ok(revoked)
}

/// Simple login brute-force limiter (5 consecutive failures -> 15s cooldown).
#[derive(Default)]
pub struct LoginLimiter {
    state: Mutex<(u32, Option<Instant>)>,
}

impl LoginLimiter {
    pub fn check(&self) -> Result<()> {
        let mut st = self.state.lock().unwrap();
        if let Some(until) = st.1 {
            let now = Instant::now();
            if now < until {
                let secs = (until - now).as_secs().max(1);
                return Err(Error::new(
                    429,
                    "TOO_MANY_ATTEMPTS",
                    format!("Too many failed access code attempts. Try again in {secs}s."),
                ));
            }
            st.0 = 0;
            st.1 = None;
        }
        Ok(())
    }

    pub fn record_failure(&self) {
        let mut st = self.state.lock().unwrap();
        st.0 += 1;
        if st.0 >= 5 {
            st.1 = Some(Instant::now() + Duration::from_secs(15));
        }
    }

    pub fn record_success(&self) {
        let mut st = self.state.lock().unwrap();
        st.0 = 0;
        st.1 = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_code_pbkdf2_roundtrip_and_sessions_persist() {
        let (store, _dir) = crate::store::test_store();
        assert!(!has_access_code(&store));
        assert!(set_access_code(&store, "short").is_err());

        set_access_code(&store, "my-secret-pass-2026").unwrap();
        assert!(has_access_code(&store));
        assert!(verify_access_code(&store, "my-secret-pass-2026"));
        assert!(!verify_access_code(&store, "wrong-passcode"));

        let cookie = create_operator_session(&store, "browser").unwrap();
        assert_eq!(verify_operator_session(&store, &cookie).as_deref(), Some("browser"));
        revoke_operator_session(&store, &cookie).unwrap();
        assert!(verify_operator_session(&store, &cookie).is_none());
        // A named session label is the operator's identity; a generic
        // desk label falls back to the display name.
        let named = create_operator_session(&store, "ada").unwrap();
        assert_eq!(verify_operator_session(&store, &named).as_deref(), Some("ada"));
        assert_eq!(operator_identity(Some("ada"), "the operator"), "ada");
        assert_eq!(operator_identity(Some("browser"), "the operator"), "the operator");
        assert_eq!(operator_identity(None, "the operator"), "the operator");
        assert_eq!(operator_identity(Some("browser-setup"), ""), "operator");

        let (k1, id1) = generate_operator_mcp_key(&store, "default").unwrap();
        assert!(id1.starts_with("k-"));
        assert!(has_operator_mcp_key(&store));
        assert_eq!(verify_operator_mcp_key(&store, &k1).map(|k| k.label), Some("default".into()));
        assert!(verify_operator_mcp_key(&store, "krino_mcp_wrong").is_none());
        assert!(revoke_operator_mcp_key(&store, "default").unwrap());
        assert!(!has_operator_mcp_key(&store));
        assert!(verify_operator_mcp_key(&store, &k1).is_none());
    }

    #[test]
    fn operator_keys_are_labelled_and_independently_revocable() {
        let (store, _dir) = crate::store::test_store();
        let (claude, _) = generate_operator_mcp_key(&store, "laptop-claude").unwrap();
        let (opencode, opencode_id) = generate_operator_mcp_key(&store, "Desktop_OpenCode").unwrap();
        assert_eq!(list_operator_mcp_keys(&store).unwrap().len(), 2);
        // Labels are normalised, so a client name never needs to match a shell quoting rule.
        assert_eq!(verify_operator_mcp_key(&store, &opencode).unwrap().label, "desktop_opencode");

        assert!(revoke_operator_mcp_key(&store, "laptop-claude").unwrap());
        assert!(verify_operator_mcp_key(&store, &claude).is_none(), "the revoked key must stop working");
        assert_eq!(verify_operator_mcp_key(&store, &opencode).unwrap().id, opencode_id, "the other client is untouched");
        assert!(!revoke_operator_mcp_key(&store, "laptop-claude").unwrap(), "revoking twice is not an error to report");
        // A revoked label can be reused, which keeps `--label laptop-claude` useful after a rotation.
        assert!(generate_operator_mcp_key(&store, "Laptop-Claude").is_ok());

        for bad in ["", "has space", "UPPER ok but this is too long for a label!!", "slash/name"] {
            assert!(generate_operator_mcp_key(&store, bad).is_err(), "{bad:?} must be rejected");
        }
        while list_operator_mcp_keys(&store).unwrap().len() < MAX_OPERATOR_MCP_KEYS {
            let label = format!("k{}", list_operator_mcp_keys(&store).unwrap().len());
            generate_operator_mcp_key(&store, &label).unwrap();
        }
        let err = generate_operator_mcp_key(&store, "one-too-many").unwrap_err();
        assert!(err.to_string().contains("At most"), "unexpected error: {err}");
        assert_eq!(revoke_all_operator_mcp_keys(&store).unwrap(), MAX_OPERATOR_MCP_KEYS);
        assert!(!has_operator_mcp_key(&store));
    }

    #[test]
    fn legacy_single_key_is_imported_as_a_labelled_row() {
        let legacy = "krino_mcp_legacy_secret";
        let (store, dir) = crate::store::test_store();
        store.set_meta("operator_mcp_token_hash", &sha256_hex(legacy)).unwrap();
        assert!(list_operator_mcp_keys(&store).unwrap().is_empty(), "the fixture must start un-migrated");
        drop(store);

        let reopened = Store::open(&dir.path().join("state")).unwrap();
        let keys = list_operator_mcp_keys(&reopened).unwrap();
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].label, "default");
        assert_eq!(verify_operator_mcp_key(&reopened, legacy).map(|k| k.label), Some("default".into()));
        // Re-opening must not duplicate the imported row.
        drop(reopened);
        let again = Store::open(&dir.path().join("state")).unwrap();
        assert_eq!(list_operator_mcp_keys(&again).unwrap().len(), 1);
    }

    #[test]
    fn relay_keys_are_separate_from_operator_keys_and_revocable() {
        let (store, _dir) = crate::store::test_store();
        let (relay, relay_id) = generate_relay_key(&store, "main-host").unwrap();
        assert!(relay.starts_with("krino_relay_"));
        assert!(relay_id.starts_with("rk-"));
        // A relay key verifies as a relay key only.
        assert_eq!(verify_relay_key(&store, &relay).map(|k| k.label), Some("main-host".into()));
        assert!(verify_operator_mcp_key(&store, &relay).is_none(), "a relay key must never verify as an operator key");
        // An operator key verifies as an operator key only.
        let (op, _) = generate_operator_mcp_key(&store, "default").unwrap();
        assert!(verify_relay_key(&store, &op).is_none(), "an operator key must never verify as a relay key");
        assert!(verify_operator_mcp_key(&store, &op).is_some());
        // Labels are normalised and independently revocable; max 20.
        assert_eq!(list_relay_keys(&store).unwrap().len(), 1);
        assert!(revoke_relay_key(&store, "main-host").unwrap());
        assert!(verify_relay_key(&store, &relay).is_none(), "the revoked relay key must stop working");
        assert!(verify_operator_mcp_key(&store, &op).is_some(), "revoking a relay key must not touch operator keys");
        assert!(generate_relay_key(&store, "Main-Host").is_ok(), "a revoked label can be reused");
        while list_relay_keys(&store).unwrap().len() < MAX_RELAY_KEYS {
            let label = format!("r{}", list_relay_keys(&store).unwrap().len());
            generate_relay_key(&store, &label).unwrap();
        }
        assert!(generate_relay_key(&store, "one-too-many").is_err());
        assert_eq!(revoke_all_relay_keys(&store).unwrap(), MAX_RELAY_KEYS);
        assert!(list_relay_keys(&store).unwrap().is_empty());
    }

    #[test]
    fn cookie_parser_extracts_named_cookie() {
        assert_eq!(
            extract_cookie("a=1; krino_session=ks_abc123; theme=dark", SESSION_COOKIE_NAME),
            Some("ks_abc123")
        );
        assert_eq!(extract_cookie("other=1", SESSION_COOKIE_NAME), None);
    }
}
