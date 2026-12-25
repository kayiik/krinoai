//! Runtime detection, version recommendations, capability metadata, Krino-isolated runtime data
//! directories, and live session control handles for multi-CLI execution.
use crate::{store::Settings, util::*};
use serde_json::{json, Map, Value};
use std::{
    path::{Path, PathBuf},
    process::Command,
};

pub const RECOMMENDED_OPENCODE_VERSION: &str = "0.15.0";

/// Live control handle for active persistent or remote sessions (ACP / OpenCode Server).
pub trait LiveControl: Send + Sync {
    /// Attempt to steer an active turn in place. Returns Ok(true) if delivered live, Ok(false) to
    /// fall back to interrupt + queued resume.
    fn steer(&self, text: &str) -> Result<bool>;
    /// Abort the active turn/process cleanly. Ok means the remote confirmed the stop; Err means it
    /// could not be confirmed (the turn may still be running).
    fn abort(&self) -> Result<()>;
}

pub fn find_opencode() -> Option<PathBuf> {
    let exe = if cfg!(windows) { "opencode.exe" } else { "opencode" };
    if let Some(path) = std::env::var_os("PATH") {
        if let Some(found) = std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| p.is_file()) {
            return Some(found);
        }
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)?;
    for rel in [
        PathBuf::from(".opencode").join("bin").join(exe),
        PathBuf::from(".local").join("bin").join(exe),
    ] {
        let candidate = home.join(rel);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn parse_semver(text: &str) -> Option<(u64, u64, u64)> {
    for token in text.split(|c: char| !c.is_ascii_alphanumeric() && c != '.') {
        let trimmed = token.trim_start_matches(['v', 'V']);
        let mut parts = trimmed.split('.');
        let (Some(a), Some(b), Some(c)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let c_num = c.split(|ch: char| !ch.is_ascii_digit()).next().unwrap_or("");
        if let (Ok(maj), Ok(min), Ok(pat)) = (a.parse(), b.parse(), c_num.parse()) {
            return Some((maj, min, pat));
        }
    }
    None
}

pub fn version_at_least(found: &str, minimum: &str) -> Option<bool> {
    Some(parse_semver(found)? >= parse_semver(minimum)?)
}

pub fn probe_cli_version(exe: &Path) -> Option<String> {
    let mut cmd = Command::new(exe);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let line = combined.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(clip(line, 120))
}

pub fn opencode_status(settings: &Settings) -> Value {
    let path = settings
        .opencode_path
        .clone()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .or_else(find_opencode);
    let Some(exe) = path else {
        return json!({
            "path": null,
            "version": null,
            "recommended": RECOMMENDED_OPENCODE_VERSION,
            "status": "missing",
            "note": format!("Install OpenCode (>= {RECOMMENDED_OPENCODE_VERSION}) or set its path in Settings.")
        });
    };
    let version = probe_cli_version(&exe);
    let (status, note) = match version.as_deref().and_then(|v| version_at_least(v, RECOMMENDED_OPENCODE_VERSION)) {
        Some(true) => ("ready", format!("Ready ({})", version.as_deref().unwrap_or("detected"))),
        Some(false) => (
            "outdated",
            format!(
                "Detected {}; recommend >= {RECOMMENDED_OPENCODE_VERSION} for ACP live steering.",
                version.as_deref().unwrap_or("older build")
            ),
        ),
        None => ("ready", "Detected (version format unrecognized)".into()),
    };
    json!({
        "path": exe.display().to_string(),
        "version": version,
        "recommended": RECOMMENDED_OPENCODE_VERSION,
        "status": status,
        "note": note,
    })
}

/// Krino-owned runtime data directory under `<state>/runtimes/<runtime>/` so Krino-launched CLIs
/// keep their generated config, skills, and cache isolated from the user's personal CLI directory.
pub fn ensure_runtime_data_dir(state_root: &Path, runtime: &str) -> Result<PathBuf> {
    let base = state_root.join("runtimes").join(runtime);
    for sub in ["config", "data", "cache"] {
        std::fs::create_dir_all(base.join(sub))?;
    }
    Ok(base)
}

/// Write a launch-owned OpenCode config file inside `<state>/runtimes/opencode/config/` for an
/// `opencode-acp` run: autonomous permissions, Krino's loopback MCP server, and attached MCP add-ons.
pub fn write_opencode_acp_config(
    state_root: &Path,
    session_id: &str,
    port: u16,
    token: &str,
    extra_mcp: &Map<String, Value>,
    instructions_path: Option<&Path>,
) -> Result<(PathBuf, PathBuf)> {
    let runtime_dir = ensure_runtime_data_dir(state_root, "opencode")?;
    let cfg_path = runtime_dir.join("config").join(format!("opencode-{session_id}-{}.json", random_alnum(6)));
    let mut mcp = Map::new();
    mcp.insert(
        MCP_NAME.into(),
        json!({
            "type": "remote",
            "url": format!("http://127.0.0.1:{port}/mcp"),
            "headers": {"Authorization": format!("Bearer {token}")},
            "enabled": true,
        }),
    );
    for (name, def) in extra_mcp {
        if let Some(url) = def["url"].as_str() {
            let mut entry = json!({"type": "remote", "url": url, "enabled": true});
            if let Some(headers) = def.get("headers").filter(|h| h.is_object()) {
                entry["headers"] = headers.clone();
            }
            mcp.insert(name.clone(), entry);
        } else if let Some(cmd) = def["command"].as_str() {
            let mut argv = vec![cmd.to_owned()];
            if let Some(args) = def["args"].as_array() {
                argv.extend(args.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            let mut entry = json!({"type": "local", "command": argv, "enabled": true});
            if let Some(env) = def.get("env").filter(|e| e.is_object()) {
                entry["environment"] = env.clone();
            }
            mcp.insert(name.clone(), entry);
        }
    }
    let mut config = json!({
        "$schema": "https://opencode.ai/config.json",
        "permission": "allow",
        "mcp": mcp,
    });
    if let Some(path) = instructions_path {
        config["instructions"] = json!([path.display().to_string()]);
    }
    std::fs::write(&cfg_path, serde_json::to_string_pretty(&config)?)?;
    Ok((runtime_dir, cfg_path))
}

/// Apply Krino's isolated OpenCode runtime directories to a child command while preserving user auth.
pub fn apply_opencode_runtime_env(cmd: &mut Command, runtime_dir: &Path, cfg_path: &Path) {
    cmd.env("OPENCODE_CONFIG", cfg_path)
        .env("XDG_CACHE_HOME", runtime_dir.join("cache"));
}

/// Static capability metadata surfaced in Settings & Agent Preview so users see clearly how each
/// runtime behaves.
pub fn driver_capabilities(driver: &str) -> Value {
    match driver {
        "opencode-acp" => json!({
            "runtime": "opencode-acp",
            "transport": "acp-stdio",
            "live_steering": true,
            "autonomous_cli": true,
            "remote_capable": false,
            "supports_mcp": true,
            "supports_skills": true,
            "supports_terminal": false,
            "discovers_models": false,
        }),
        "custom-acp" => json!({
            "runtime": "custom-acp",
            "transport": "acp-stdio",
            "live_steering": true,
            "autonomous_cli": true,
            "remote_capable": false,
            "supports_mcp": true,
            "supports_skills": false,
            "supports_terminal": false,
            "discovers_models": false,
        }),
        "opencode-server" => json!({
            "runtime": "opencode-server",
            "transport": "http-sse",
            "worker_tools": false,
            "dispatch_only": true,
            "live_steering": true,
            "autonomous_cli": true,
            "remote_capable": true,
            "supports_mcp": false,
            "supports_skills": false,
            "supports_terminal": false,
            "discovers_models": true,
        }),
        "relay" => json!({
            "runtime": "relay",
            "transport": "relay-https-sse",
            "worker_tools_opt_in": true,
            "live_steering": true,
            "autonomous_cli": true,
            "remote_capable": true,
            "supports_mcp": false,
            "supports_skills": false,
            "supports_terminal": false,
            "discovers_models": false,
        }),
        "agency" => json!({
            "runtime": "agency",
            "transport": "copilot-jsonl",
            "live_steering": false,
            "autonomous_cli": false,
            "remote_capable": false,
            "supports_mcp": true,
            "supports_skills": true,
            "supports_terminal": true,
            "discovers_models": false,
        }),
        _ => json!({
            "runtime": "copilot",
            "transport": "copilot-jsonl",
            "live_steering": false,
            "autonomous_cli": false,
            "remote_capable": false,
            "supports_mcp": true,
            "supports_skills": true,
            "supports_terminal": true,
            "discovers_models": false,
        }),
    }
}

pub fn resolve_cli_executable(rt: &crate::store::RuntimeRow, settings: &Settings) -> Option<PathBuf> {
    if let Some(p) = rt.config["executable"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
        // If it looks like a bare command name (no path separators), search PATH; otherwise respect the explicit path.
        if !p.contains('/') && !p.contains('\\') {
            if let Some(path_env) = std::env::var_os("PATH") {
                let candidates = if cfg!(windows) && !p.to_ascii_lowercase().ends_with(".exe") {
                    vec![format!("{p}.exe"), p.to_owned()]
                } else {
                    vec![p.to_owned()]
                };
                for dir in std::env::split_paths(&path_env) {
                    for name in &candidates {
                        let full = dir.join(name);
                        if full.is_file() {
                            return Some(full);
                        }
                    }
                }
            }
        }
        return None;
    }
    let configured = match rt.driver.as_str() {
        "copilot" => settings.copilot_path.as_deref(),
        "agency" => settings.agency_path.as_deref(),
        "opencode-acp" => settings.opencode_path.as_deref(),
        _ => None,
    };
    if let Some(p) = configured.map(str::trim).filter(|s| !s.is_empty()) {
        let pb = PathBuf::from(p);
        return pb.is_file().then_some(pb);
    }
    match rt.driver.as_str() {
        "copilot" => super::find_copilot(),
        "agency" => super::find_agency(),
        "opencode-acp" => find_opencode(),
        _ => None,
    }
}

/// Probe a runtime for connectivity/version and discover live models where supported.
pub fn probe_runtime(
    rt: &crate::store::RuntimeRow,
    settings: &Settings,
) -> Result<(Value, Option<Vec<crate::store::RuntimeModel>>)> {
    probe_runtime_with_store(rt, settings, None)
}

/// Same probe, with the store available so a `relay` runtime can
/// resolve its machine (base URL + relay key). Without a store, a
/// relay runtime probes only via a direct `url` in its config.
pub fn probe_runtime_with_store(
    rt: &crate::store::RuntimeRow,
    settings: &Settings,
    store: Option<&crate::store::Store>,
) -> Result<(Value, Option<Vec<crate::store::RuntimeModel>>)> {
    match rt.driver.as_str() {
        "relay" => {
            let ep = super::super::relay::client::RelayEndpoint::from_runtime(rt, store)?;
            let probe = super::super::relay::client::probe_relay(&ep)?;
            if rt.worker_tools() && probe["worker_tools"] != true {
                return Err(bad("Relay is dispatch-only. Update krino-relay to use worker tools."));
            }
            Ok((probe, None))
        }
        "opencode-server" => {
            let ep = super::opencode_server::OpenCodeEndpoint::from_runtime(rt)?;
            let (probe, models) = super::opencode_server::probe_and_discover(&ep)?;
            Ok((probe, Some(models)))
        }
        "opencode-acp" => {
            let Some(exe) = resolve_cli_executable(rt, settings) else {
                return Ok((json!({
                    "ok": false,
                    "status": "missing",
                    "recommended": RECOMMENDED_OPENCODE_VERSION,
                    "note": format!("OpenCode CLI not found. Install OpenCode (>= {RECOMMENDED_OPENCODE_VERSION}) or set its executable path.")
                }), None));
            };
            let version = probe_cli_version(&exe);
            let (status, note) = match version.as_deref().and_then(|v| version_at_least(v, RECOMMENDED_OPENCODE_VERSION)) {
                Some(true) => ("ready", format!("Ready ({})", version.as_deref().unwrap_or("detected"))),
                Some(false) => ("outdated", format!("Detected {}; recommend >= {RECOMMENDED_OPENCODE_VERSION}.", version.as_deref().unwrap_or("older"))),
                None => ("ready", "Detected".into()),
            };
            Ok((json!({"ok": true, "status": status, "path": exe.display().to_string(), "version": version, "recommended": RECOMMENDED_OPENCODE_VERSION, "note": note}), None))
        }
        _ => {
            let Some(exe) = resolve_cli_executable(rt, settings) else {
                return Ok((json!({"ok": false, "status": "missing", "note": "Executable not found on PATH or at configured path."}), None));
            };
            let version = probe_cli_version(&exe);
            let note = match &version {
                Some(v) => format!("Ready ({v})"),
                None => format!("Ready ({})", exe.display()),
            };
            Ok((json!({"ok": true, "status": "ready", "path": exe.display().to_string(), "version": version, "note": note}), None))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_recommendations() {
        assert_eq!(parse_semver("opencode 1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_semver("v0.14.9-beta.1"), Some((0, 14, 9)));
        assert_eq!(version_at_least("opencode 0.15.0", RECOMMENDED_OPENCODE_VERSION), Some(true));
        assert_eq!(version_at_least("opencode 0.14.2", RECOMMENDED_OPENCODE_VERSION), Some(false));
        assert_eq!(version_at_least("unknown", RECOMMENDED_OPENCODE_VERSION), None);
    }

    #[test]
    fn writes_isolated_opencode_acp_config_under_krino_runtimes() {
        let dir = tempfile::tempdir().unwrap();
        let mut extra = Map::new();
        extra.insert("analytics".into(), json!({"command": "npx", "args": ["-y", "analytics-mcp"]}));
        let (rt, cfg) = write_opencode_acp_config(dir.path(), "s1", 7878, "tok123", &extra, None).unwrap();
        assert!(rt.starts_with(dir.path().join("runtimes").join("opencode")));
        let body: Value = serde_json::from_str(&std::fs::read_to_string(&cfg).unwrap()).unwrap();
        assert_eq!(body["permission"], "allow");
        assert_eq!(body["mcp"]["krino"]["url"], "http://127.0.0.1:7878/mcp");
        assert_eq!(body["mcp"]["analytics"]["command"], json!(["npx", "-y", "analytics-mcp"]));
    }
}
