//! Shared wire protocol between main Krino and a `krino-relay` host.
//!
//! Main initiates every connection outbound (the OpenCode-server
//! posture: zero inbound ports on main). The relay verifies a Bearer
//! `krino_relay_...` key on every request; the key is never an
//! operator token or operator MCP key.
//!
//! HONEST LIMIT (v1): Krino has no TLS stack — no TLS listener
//! exists today. The client side speaks https via ureq/rustls, and
//! [`validate_relay_url`] refuses plaintext remote relays, so a
//! remote relay over plain HTTP can never be configured by mistake.
//! What remains is either adding a TLS listener to Krino (rustls,
//! certificate pinned on first pairing) or running the relay behind
//! an operator-provided tunnel. Until one of those lands, remote
//! relays are configuration-refused, not silently insecure.
use crate::util::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const RELAY_VERSION: &str = "0.7.0";
pub const RELAY_API_PREFIX: &str = "/relay/v1";
/// Per-file cap for profile/MCP files carried in a launch lease and
/// for the files endpoint, mirroring the <=32KiB artifact inline rule.
pub const RELAY_MAX_FILE_BYTES: usize = 32 * 1024;
/// Cap on the whole launch request's profile files.
pub const RELAY_MAX_FILES_TOTAL_BYTES: usize = 256 * 1024;

/// A relay URL is valid only as loopback http (local/test) or remote
/// https — the same rule as [`crate::store::valid_server_url`].
/// Plaintext remote HTTP is refused: there is no TLS listener to
/// terminate it, and a relay carrying launch leases and GitHub tokens
/// must never run over plaintext.
pub fn validate_relay_url(url: &str) -> bool {
    crate::store::valid_server_url(url)
}

pub fn sha256_hex_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// One profile/MCP file carried in a launch lease. The relay writes
/// it under its run directory, hashes what it wrote, and returns the
/// hashes so main can record them via `record_prepared_native_run`.
/// Content is plain UTF-8 text (instructions / config); binary
/// profiles are out of scope for v1.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayProfileFile {
    pub path: String,
    pub sha256: String,
    pub content: String,
}

impl RelayProfileFile {
    pub fn new(path: impl Into<String>, content: impl Into<String>) -> Result<Self> {
        let path = path.into();
        let content = content.into();
        if path.is_empty() || path.len() > 512 || path.contains('\0') || path.contains("..") {
            return Err(bad("Profile file path must be a plain relative path"));
        }
        if content.len() > RELAY_MAX_FILE_BYTES {
            return Err(bad(format!(
                "Profile file {path} exceeds the {RELAY_MAX_FILE_BYTES}-byte relay cap"
            )));
        }
        Ok(Self { sha256: sha256_hex_bytes(content.as_bytes()), path, content })
    }

    pub fn verify(&self) -> Result<()> {
        if sha256_hex_bytes(self.content.as_bytes()) != self.sha256 {
            return Err(bad(format!("Profile file {} failed its sha256 check", self.path)));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayFileHash {
    pub path: String,
    pub sha256: String,
}

/// The JIT GitHub context for one leased run, delivered in the single
/// dispatch message over the authenticated channel. The relay keeps
/// the GitHub token in process memory only, injects it as
/// GH_TOKEN/GITHUB_TOKEN into the child env, never writes it to a
/// file, never puts it in the instructions file, logs, or artifacts,
/// and drops it when the run ends.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayLeaseDelivery {
    pub lease_token: String,
    pub github_token: String,
    pub connection_id: String,
    pub repos: Vec<String>,
    /// The exact computed permission flags (`permission_args` +
    /// directory grants). The relay runs the child with exactly
    /// these flags: it must never upgrade guarded -> autopilot, add
    /// --add-dir, or mint trust.
    pub flags: Vec<String>,
    pub allowed_dirs: Vec<String>,
}

/// One launch lease: the exact argv/env/flags a relay child runs
/// with. `argv[0]` is the relay-side CLI (from the runtime's `cli`
/// config); the rest is the exact flag set main computed.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayRunRequest {
    pub run_id: i64,
    pub session_id: String,
    pub cwd: String,
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub profile_files: Vec<RelayProfileFile>,
    /// The turn prompt, written to the child's stdin. Wire order
    /// (N3): the FIRST line is the brief (the mission line for a
    /// mission turn) — the v1 protocol is first-line-only for the
    /// prompt plus an open stdin for steering, so a CLI that only
    /// reads line 1 must see the brief, not the agent-profile header.
    /// The profile header and instructions follow after the brief.
    pub prompt: String,
    pub model: Option<String>,
    /// The exact permission flags, duplicated here (and inside the
    /// lease when one exists) so the relay can run the child with
    /// exactly this set and nothing more.
    pub flags: Vec<String>,
    pub allowed_dirs: Vec<String>,
    pub lease: Option<RelayLeaseDelivery>,
}

impl RelayRunRequest {
    pub fn validate(&self) -> Result<()> {
        if self.run_id <= 0 {
            return Err(bad("Relay run request needs a positive run_id"));
        }
        if self.session_id.trim().is_empty() || self.session_id.len() > 128 {
            return Err(bad("Relay run request needs a session id"));
        }
        if self.cwd.trim().is_empty() || self.cwd.len() > 4096 || self.cwd.contains('\0') {
            return Err(bad("Relay run request needs a working directory"));
        }
        if self.argv.is_empty() || self.argv.iter().any(|a| a.contains('\0') || a.len() > 4096) {
            return Err(bad("Relay run request needs a non-empty argv"));
        }
        if self.prompt.len() > 1_048_576 {
            return Err(bad("Relay run prompt exceeds 1MiB"));
        }
        let mut total = 0usize;
        for f in &self.profile_files {
            f.verify()?;
            total += f.content.len();
        }
        if total > RELAY_MAX_FILES_TOTAL_BYTES {
            return Err(bad("Relay profile files exceed the total size cap"));
        }
        // GitHub tokens travel only inside the lease delivery, in
        // process memory. Env carrying one is a caller bug: refuse it
        // rather than letting a token land in a file or log.
        for (k, _) in &self.env {
            if k == "GH_TOKEN" || k == "GITHUB_TOKEN" {
                return Err(bad("GH_TOKEN/GITHUB_TOKEN must travel inside the lease, never in env"));
            }
            if k.contains('\0') || k.is_empty() {
                return Err(bad("Relay run env has an invalid key"));
            }
        }
        if let Some(lease) = &self.lease {
            if lease.lease_token.trim().is_empty() || lease.github_token.trim().is_empty() {
                return Err(bad("Relay lease delivery needs a lease token and a GitHub token"));
            }
            if lease.connection_id.trim().is_empty() {
                return Err(bad("Relay lease delivery needs a connection id"));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayRunResponse {
    pub relay_run_id: String,
    pub file_hashes: Vec<RelayFileHash>,
    pub status: String,
}

/// One streamed run event, as JSON in an SSE `data:` line.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum RelayRunEvent {
    #[serde(rename = "text")]
    Text { delta: String },
    #[serde(rename = "run.finished")]
    Finished { final_text: String, exit_code: Option<i64> },
    #[serde(rename = "run.error")]
    Error { message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayWorktreeRequest {
    pub repo: String,
    pub branch: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayWorktreeResponse {
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayFileRequest {
    pub path: String,
    pub content: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RelayHealth {
    pub ok: bool,
    pub version: String,
    pub relay_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_url_validation_refuses_plaintext_remote() {
        assert!(validate_relay_url("http://127.0.0.1:7879"));
        assert!(validate_relay_url("http://localhost:7879"));
        assert!(validate_relay_url("https://relay.example.com:7879"));
        assert!(!validate_relay_url("http://relay.example.com:7879"));
        assert!(!validate_relay_url("http://192.168.1.5:7879"));
        assert!(!validate_relay_url("https://"));
        assert!(!validate_relay_url("http://127.0.0.1:0"));
    }

    #[test]
    fn run_request_validation_rejects_tokens_in_env_and_bad_hashes() {
        let file = RelayProfileFile::new("instructions.md", "Be good.").unwrap();
        let mut req = RelayRunRequest {
            run_id: 7,
            session_id: "s-1".into(),
            cwd: "/srv/repo".into(),
            argv: vec!["copilot".into(), "--allow-all-tools".into()],
            env: vec![],
            profile_files: vec![file],
            prompt: "Fix it".into(),
            model: None,
            flags: vec!["--allow-all-tools".into()],
            allowed_dirs: vec![],
            lease: None,
        };
        assert!(req.validate().is_ok());
        req.env.push(("GH_TOKEN".into(), "ghp_secret".into()));
        assert!(req.validate().is_err(), "a GitHub token in env must be refused");
        req.env.clear();
        req.profile_files[0].sha256 = "deadbeef".into();
        assert!(req.validate().is_err(), "a profile file with a wrong hash must be refused");
        req.profile_files[0].sha256 = sha256_hex_bytes(b"Be good.");
        assert!(req.validate().is_ok());
        req.argv.clear();
        assert!(req.validate().is_err());
    }

    #[test]
    fn profile_file_rejects_paths_and_oversize_content() {
        assert!(RelayProfileFile::new("../escape.md", "x").is_err());
        assert!(RelayProfileFile::new("ok.md", "x".repeat(RELAY_MAX_FILE_BYTES + 1)).is_err());
    }
}
