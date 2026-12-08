//! `krino wire`: add or remove the Krino MCP server in the Copilot CLI's own configuration,
//! so sessions the operator starts themselves can coordinate through Krino too.
use crate::{store::Store, util::*};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub fn copilot_home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("COPILOT_HOME") {
        return Ok(PathBuf::from(h));
    }
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .ok_or_else(|| bad("Cannot find your home folder"))?;
    Ok(PathBuf::from(home).join(".copilot"))
}

/// The wire token, created on first use and kept in Krino's state.
pub fn wire_token(store: &Store) -> Result<String> {
    if let Some(t) = store.meta("wire_token")? {
        return Ok(t);
    }
    let t = token();
    store.set_meta("wire_token", &t)?;
    Ok(t)
}

pub fn wire(store: &Store, port: u16, remove: bool, config_dir: &Path) -> Result<String> {
    let path = config_dir.join("mcp-config.json");
    let original = match std::fs::read(&path) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(internal(format!("Cannot read {} ({e}); not changing it", path.display()))),
    };
    let mut cfg: Value = match &original {
        Some(bytes) => serde_json::from_slice(bytes)
            .map_err(|e| bad(format!("{} is not valid UTF-8 JSON ({e}); not changing it", path.display())))?,
        None => json!({}),
    };
    let root = cfg.as_object_mut()
        .ok_or_else(|| bad(format!("{} is not a JSON object; not changing it", path.display())))?;
    let servers = root.entry("mcpServers").or_insert_with(|| json!({})).as_object_mut()
        .ok_or_else(|| bad(format!("mcpServers in {} is not a JSON object; not changing it", path.display())))?;
    let message = if remove {
        store.delete_meta("wire_token")?;
        store.delete_meta_prefix("wired:")?; // every wired session's secret goes too
        let removed = servers.shift_remove(MCP_NAME).is_some();
        if !removed {
            return Ok(format!("{} has no Krino entry; the wiring credential is revoked.", path.display()));
        }
        format!("Removed the Krino MCP server from {} and revoked its credential.", path.display())
    } else {
        let t = wire_token(store)?;
        servers.insert(
            MCP_NAME.into(),
            json!({"type": "http", "url": format!("http://127.0.0.1:{port}/mcp"),
                "headers": {"Authorization": format!("Bearer {t}")}, "tools": ["*"]}),
        );
        format!(
            "Added the Krino MCP server to {}. Copilot sessions you start yourself can now call krino-start_session while `krino serve --port {port}` runs.",
            path.display()
        )
    };
    std::fs::create_dir_all(config_dir)?;
    if let Some(bytes) = &original {
        std::fs::write(config_dir.join("mcp-config.json.krino-backup"), bytes)?;
    }
    std::fs::write(&path, serde_json::to_string_pretty(&cfg)? + "\n")?;
    Ok(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_port() -> u16 {
        std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port()
    }

    fn check_refused_config(bytes: &[u8], make_unreadable: bool) {
        for remove in [false, true] {
            let (store, dir) = crate::store::test_store();
            let config = dir.path().join("copilot");
            std::fs::create_dir(&config).unwrap();
            let path = config.join("mcp-config.json");
            std::fs::write(&path, bytes).unwrap();
            if remove {
                store.set_meta("wire_token","original").unwrap();
                store.set_meta("wired:session","still-valid").unwrap();
            }
            #[cfg(windows)]
            let exclusive = make_unreadable.then(|| {
                use std::os::windows::fs::OpenOptionsExt;
                std::fs::OpenOptions::new().read(true).share_mode(0).open(&path).unwrap()
            });
            #[cfg(not(windows))]
            if make_unreadable {
                std::fs::rename(&path, config.join("original")).unwrap();
                std::fs::create_dir(&path).unwrap(); // EISDIR, even when running as root.
                std::fs::rename(config.join("original"), path.join("original")).unwrap();
            }
            let result = wire(&store, fixture_port(), remove, &config);
            #[cfg(windows)]
            drop(exclusive);
            assert!(result.is_err(), "accepted invalid config, remove={remove}");
            let original = if path.is_dir() {path.join("original")} else {path};
            assert_eq!(std::fs::read(original).unwrap(), bytes);
            assert!(!config.join("mcp-config.json.krino-backup").exists());
            assert_eq!(store.meta("wire_token").unwrap().as_deref(), remove.then_some("original"));
            assert_eq!(store.meta("wired:session").unwrap().as_deref(), remove.then_some("still-valid"));
        }
    }

    #[test]
    fn wire_rejects_unreadable_config_before_changing_credentials() {
        check_refused_config(br#"{"mcpServers":{"other":{}}}"#, true);
    }

    #[test]
    fn wire_rejects_invalid_utf8_without_replacing_bytes() {
        check_refused_config(b"{\"name\":\"\xff\"}", false);
    }

    #[test]
    fn wire_rejects_malformed_config_and_non_object_servers() {
        for invalid in ["{broken", "[]", "null", "", "  ", r#"{"mcpServers":null}"#, r#"{"mcpServers":[]}"#] {
            check_refused_config(invalid.as_bytes(), false);
        }
    }

    #[test]
    fn wire_preserves_other_servers() {
        let (s, d) = crate::store::test_store();
        let cfg_dir = d.path().join("copilot");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        std::fs::write(cfg_dir.join("mcp-config.json"), r#"{"mcpServers":{"zeta":{"command":"z"},"ado":{"command":"a"}},"other":1}"#).unwrap();
        let port = fixture_port();
        wire(&s, port, false, &cfg_dir).unwrap();
        let text = std::fs::read_to_string(cfg_dir.join("mcp-config.json")).unwrap();
        let v: Value = serde_json::from_str(&text).unwrap();
        let keys: Vec<&String> = v["mcpServers"].as_object().unwrap().keys().collect();
        assert_eq!(keys, ["zeta", "ado", "krino"]);
        assert_eq!(v["other"], 1);
        assert!(v["mcpServers"]["krino"]["headers"]["Authorization"].as_str().unwrap().starts_with("Bearer "));
        s.set_meta("wired:abc", "hash").unwrap();
        wire(&s, port, true, &cfg_dir).unwrap();
        assert!(s.meta("wired:abc").unwrap().is_none(), "removing the wiring revokes wired sessions too");
        let v: Value = serde_json::from_str(&std::fs::read_to_string(cfg_dir.join("mcp-config.json")).unwrap()).unwrap();
        assert!(v["mcpServers"].get(MCP_NAME).is_none());
        assert!(cfg_dir.join("mcp-config.json.krino-backup").is_file());
        std::fs::write(cfg_dir.join("mcp-config.json"), "{broken").unwrap();
        assert!(wire(&s, port, false, &cfg_dir).is_err());
    }
}
