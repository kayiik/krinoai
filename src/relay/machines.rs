//! Machines: the remote hosts a relay runs on (`machines` table).
//!
//! A machine names a relay host's base URL and holds the relay key
//! for it (in `secret`, or via `secret_env`, like runtime secrets —
//! redacted from every public read). A relay runtime row references
//! a machine by id in its config. `fingerprint` is pinned on the
//! first successful health probe and must match afterwards; until
//! Krino has a TLS listener with certificate pinning, the
//! fingerprint is the sha256 of the health response's relay identity
//! (url + relay_id + version), which at least detects a host swap
//! behind the same URL.
use crate::{store::*, util::*};
use rusqlite::{params, OptionalExtension};
use serde_json::{json, Value};

#[derive(Clone, Debug)]
pub struct MachineRow {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub auth_kind: String,
    pub secret: String,
    pub secret_env: String,
    pub fingerprint: Option<String>,
    pub last_seen_at: Option<i64>,
    /// PEM of the relay's self-signed certificate, pinned by the
    /// operator (`krino machine --tls-cert`). Empty when the relay
    /// has a publicly trusted certificate. Never in public JSON.
    pub tls_cert_pem: String,
    pub created_at: i64,
    pub updated_at: i64,
}

fn machine_row(r: &rusqlite::Row) -> rusqlite::Result<MachineRow> {
    Ok(MachineRow {
        id: r.get(0)?,
        name: r.get(1)?,
        base_url: r.get(2)?,
        auth_kind: r.get(3)?,
        secret: r.get(4)?,
        secret_env: r.get(5)?,
        fingerprint: r.get(6)?,
        last_seen_at: r.get(7)?,
        tls_cert_pem: r.get::<_, Option<String>>(10)?.unwrap_or_default(),
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

const MACHINE_COLS: &str =
    "id,name,base_url,auth_kind,secret,secret_env,fingerprint,last_seen_at,created_at,updated_at,tls_cert_pem";

pub fn valid_machine_slug(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
}

fn slugify_machine(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_owned();
    if trimmed.is_empty() {
        format!("machine-{}", random_alnum(6))
    } else {
        trimmed
    }
}

/// Resolve a machine's relay key: `secret_env` first, then the
/// stored secret — the same precedence as runtime secrets.
pub fn resolve_machine_secret(m: &MachineRow) -> Result<String> {
    if !m.secret_env.trim().is_empty() {
        if let Some(val) = std::env::var_os(m.secret_env.trim())
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
        {
            return Ok(val);
        }
        if m.secret.is_empty() {
            return Err(bad(format!(
                "Environment variable {} is not set for machine \"{}\"",
                m.secret_env.trim(),
                m.name
            )));
        }
    }
    if m.secret.is_empty() || m.secret.len() > 4096 || m.secret.chars().any(char::is_control) {
        return Err(bad(format!("No relay key configured for machine \"{}\"", m.name)));
    }
    Ok(m.secret.clone())
}

impl MachineRow {
    /// Public JSON: strips the stored relay key, exposes `has_secret`.
    pub fn to_public_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "base_url": self.base_url,
            "auth_kind": self.auth_kind,
            "has_secret": !self.secret.is_empty() || !self.secret_env.is_empty(),
            "secret_env": (!self.secret_env.is_empty()).then(|| self.secret_env.clone()),
            "fingerprint": self.fingerprint,
            "has_tls_cert": !self.tls_cert_pem.trim().is_empty(),
            "last_seen_at": self.last_seen_at.map(rfc3339),
            "created_at": rfc3339(self.created_at),
            "updated_at": rfc3339(self.updated_at),
        })
    }
}

impl Store {
    pub fn machines(&self) -> Result<Vec<MachineRow>> {
        let db = self.db();
        let mut st = db.prepare(&format!("SELECT {MACHINE_COLS} FROM machines ORDER BY name COLLATE NOCASE"))?;
        let rows = st.query_map([], machine_row)?.collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn machines_json(&self) -> Result<Vec<Value>> {
        Ok(self.machines()?.iter().map(MachineRow::to_public_json).collect())
    }

    pub fn machine(&self, id: &str) -> Result<MachineRow> {
        self.db()
            .query_row(&format!("SELECT {MACHINE_COLS} FROM machines WHERE id=?1"), [id], machine_row)
            .optional()?
            .ok_or_else(|| not_found(format!("No machine {id}")))
    }

    /// Register a machine. `base_url` must be loopback http or remote
    /// https (plaintext remote is refused — see protocol.rs).
    /// `secret` is the `krino_relay_...` key minted on the relay host
    /// with `krino-relay key --label <main-hostname>`; pass
    /// `secret_env` instead to read it from the environment.
    pub fn create_machine(&self, body: &Value, actor: &str) -> Result<MachineRow> {
        let name = req_str(body, "name")?;
        if name.chars().count() > 80 || name.chars().any(|c| c.is_control()) {
            return Err(bad("Machine name must be 1-80 printable characters"));
        }
        let base_url = req_str(body, "base_url")?
            .trim_end_matches('/')
            .to_owned();
        if !crate::relay::protocol::validate_relay_url(&base_url) {
            return Err(bad("Machine URL must be loopback http://127.0.0.1:<port> / http://localhost:<port> or remote https://<host> — plaintext remote relays are refused"));
        }
        let secret = body
            .get("secret")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        let secret_env = body
            .get("secret_env")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        if secret.is_empty() && secret_env.is_empty() {
            return Err(bad("A machine needs a relay key: pass \"secret\" (the krino_relay_... key from the relay host) or \"secret_env\""));
        }
        if !secret.is_empty() && !secret.starts_with("krino_relay_") {
            return Err(bad("A machine secret must be a krino_relay_... key minted on the relay host, never an operator token or operator MCP key"));
        }
        if secret.len() > 4096 || secret.chars().any(char::is_control) {
            return Err(bad("Machine secret is too long or contains control characters"));
        }
        // TLS (A1): an optional pinned certificate for a relay
        // serving `https://` with a self-signed identity (see
        // `krino serve --tls` / `krino-relay serve --tls`). It is
        // validated as a certificate here and never echoed back.
        let tls_cert_pem = body
            .get("tls_cert_pem")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        if !tls_cert_pem.is_empty() {
            if tls_cert_pem.len() > 16_384 {
                return Err(bad("Pinned relay certificate is too long"));
            }
            if let Err(e) = ureq::tls::Certificate::from_pem(tls_cert_pem.as_bytes()) {
                return Err(bad(format!("Pinned relay certificate is not a valid certificate PEM: {e}")));
            }
        }
        let now = now_ms();
        let base = slugify_machine(&name);
        let id = self.tx(|c| {
            let mut candidate = base.clone();
            let mut n = 2usize;
            while c.query_row("SELECT EXISTS(SELECT 1 FROM machines WHERE id=?1)", [&candidate], |r| r.get::<_, bool>(0))? {
                candidate = format!("{base}-{n}");
                n += 1;
            }
            c.execute(
                "INSERT INTO machines(id,name,base_url,auth_kind,secret,secret_env,fingerprint,last_seen_at,tls_cert_pem,created_at,updated_at)
                 VALUES(?1,?2,?3,'relay_key',?4,?5,NULL,NULL,?6,?7,?7)",
                params![candidate, name, base_url, secret, secret_env, tls_cert_pem, now],
            )?;
            Self::audit_in(c, actor, "machine.create", &candidate, &format!("{name} ({base_url})"))?;
            Ok(candidate)
        })?;
        self.notify();
        self.machine(&id)
    }

    pub fn delete_machine(&self, id: &str, actor: &str) -> Result<()> {
        let row = self.machine(id)?;
        // A runtime still pointing at the machine blocks the delete,
        // so a launch can never resolve to a machine that is gone.
        // (Scope the db guard: tx() below needs the same mutex.)
        let used: i64 = {
            let db = self.db();
            db.query_row(
                "SELECT COUNT(*) FROM runtimes WHERE json_extract(config,'$.machine_id')=?1",
                [id],
                |r| r.get(0),
            )?
        };
        if used > 0 {
            return Err(conflict(
                "MACHINE_IN_USE",
                format!("Machine \"{}\" is still used by {used} runtime(s). Point those runtimes elsewhere first.", row.name),
            ));
        }
        self.tx(|c| {
            c.execute("DELETE FROM machines WHERE id=?1", [id])?;
            Self::audit_in(c, actor, "machine.delete", id, &row.name)?;
            Ok(())
        })?;
        self.notify();
        Ok(())
    }

    /// Pin (first probe) or verify (later probes) a machine's
    /// fingerprint, and stamp `last_seen_at`. Returns false when the
    /// fingerprint mismatches — the host behind the URL changed.
    pub fn pin_machine_fingerprint(&self, id: &str, fingerprint: &str) -> Result<bool> {
        let now = now_ms();
        let ok = self.tx(|c| {
            let current: Option<Option<String>> = c
                .query_row("SELECT fingerprint FROM machines WHERE id=?1", [id], |r| r.get(0))
                .optional()?;
            let Some(current) = current else {
                return Err(not_found(format!("No machine {id}")));
            };
            match current {
                None => {
                    c.execute(
                        "UPDATE machines SET fingerprint=?2, last_seen_at=?3, updated_at=?3 WHERE id=?1",
                        params![id, fingerprint, now],
                    )?;
                    Ok(true)
                }
                Some(pinned) if pinned == fingerprint => {
                    c.execute(
                        "UPDATE machines SET last_seen_at=?2, updated_at=?2 WHERE id=?1",
                        params![id, now],
                    )?;
                    Ok(true)
                }
                Some(_) => Ok(false),
            }
        })?;
        self.notify();
        Ok(ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines_reject_plaintext_remote_and_operator_keys() {
        let (s, _d) = test_store();
        assert!(s
            .create_machine(
                &json!({"name": "Bad Remote", "base_url": "http://relay.example.com:7879", "secret": "krino_relay_x"}),
                "operator"
            )
            .is_err());
        assert!(s
            .create_machine(
                &json!({"name": "Wrong Key", "base_url": "http://127.0.0.1:7879", "secret": "krino_mcp_x"}),
                "operator"
            )
            .is_err());
        let m = s
            .create_machine(
                &json!({"name": "Dev Box", "base_url": "http://127.0.0.1:7879", "secret": "krino_relay_secret-1"}),
                "operator",
            )
            .unwrap();
        assert_eq!(m.id, "dev-box");
        assert!(m.to_public_json()["config"].is_null());
        assert!(m.to_public_json().get("secret").is_none());
        assert_eq!(m.to_public_json()["has_secret"], true);
        // Fingerprint pins on first probe and refuses a changed host.
        let fp = "sha256:abc";
        assert!(s.pin_machine_fingerprint(&m.id, fp).unwrap());
        assert!(s.pin_machine_fingerprint(&m.id, fp).unwrap());
        assert!(!s.pin_machine_fingerprint(&m.id, "sha256:other").unwrap());
        assert!(s.delete_machine(&m.id, "operator").is_ok());
    }

    #[test]
    fn machine_pins_a_relay_certificate_without_echoing_it() {
        let (s, _d) = test_store();
        let dir = tempfile::tempdir().unwrap();
        let identity = crate::tls::load_or_create_identity(dir.path()).unwrap();
        let m = s
            .create_machine(
                &json!({"name": "TLS Box", "base_url": "https://relay.example.com:7879",
                        "secret": "krino_relay_secret-1", "tls_cert_pem": identity.cert_pem}),
                "operator",
            )
            .unwrap();
        assert_eq!(m.tls_cert_pem, identity.cert_pem.trim());
        let public = m.to_public_json();
        assert_eq!(public["has_tls_cert"], true);
        assert!(public.get("tls_cert_pem").is_none());
        assert!(!public.to_string().contains("BEGIN CERTIFICATE"));
        // A bogus PEM is refused at registration, not at first use.
        assert!(s
            .create_machine(
                &json!({"name": "Bad Cert", "base_url": "https://relay.example.com:7879",
                        "secret": "krino_relay_secret-1", "tls_cert_pem": "not a certificate"}),
                "operator",
            )
            .is_err());
    }
}
