//! Operator access-code authentication (PBKDF2-HMAC-SHA256), persistent browser session cookies,
//! login throttling, and operator MCP steering keys.
use crate::{store::Store, util::*};
use base64::Engine;
use rusqlite::params;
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

pub fn verify_operator_session(store: &Store, raw: &str) -> bool {
    if raw.is_empty() {
        return false;
    }
    let hash = sha256_hex(raw);
    let now = now_ms();
    let c = store.db();
    c.query_row(
        "SELECT 1 FROM operator_sessions WHERE token_hash=?1 AND expires_at>?2",
        params![hash, now],
        |_| Ok(()),
    )
    .is_ok()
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

/// Operator MCP steering key (separate from worker session tokens & access code).
pub fn generate_operator_mcp_key(store: &Store) -> Result<String> {
    let key = format!("krino_mcp_{}", token());
    store.set_meta("operator_mcp_token_hash", &sha256_hex(&key))?;
    Ok(key)
}

pub fn has_operator_mcp_key(store: &Store) -> bool {
    store
        .meta("operator_mcp_token_hash")
        .ok()
        .flatten()
        .is_some_and(|s| !s.is_empty())
}

pub fn revoke_operator_mcp_key(store: &Store) -> Result<()> {
    store.delete_meta("operator_mcp_token_hash")
}

pub fn verify_operator_mcp_key(store: &Store, presented: &str) -> bool {
    if presented.is_empty() {
        return false;
    }
    let Ok(Some(expected)) = store.meta("operator_mcp_token_hash") else {
        return false;
    };
    crate::app::same_secret(&sha256_hex(presented), &expected)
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
        assert!(verify_operator_session(&store, &cookie));
        revoke_operator_session(&store, &cookie).unwrap();
        assert!(!verify_operator_session(&store, &cookie));

        let k1 = generate_operator_mcp_key(&store).unwrap();
        assert!(has_operator_mcp_key(&store));
        assert!(verify_operator_mcp_key(&store, &k1));
        assert!(!verify_operator_mcp_key(&store, "krino_mcp_wrong"));
        revoke_operator_mcp_key(&store).unwrap();
        assert!(!has_operator_mcp_key(&store));
        assert!(!verify_operator_mcp_key(&store, &k1));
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
