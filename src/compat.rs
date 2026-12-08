use crate::util;
use std::{ffi::OsString, fs, path::PathBuf};

pub const OUTPUT_FILE_VARS: [&str; 1] = ["KRINO_OUTPUT_FILE"];
pub const STEP_BRIEF_FILE_VARS: [&str; 1] = ["KRINO_STEP_BRIEF_FILE"];

pub fn env_var(suffix: &str) -> Option<OsString> {
    std::env::var_os(format!("KRINO_{suffix}"))
}

fn default_state_root() -> util::Result<PathBuf> {
    let root = if cfg!(windows) {
        let local = std::env::var_os("LOCALAPPDATA")
            .ok_or_else(|| util::bad("Cannot locate your data folder. Pass --state <folder>."))?;
        PathBuf::from(local).join("Krino")
    } else {
        let home = std::env::var_os("HOME")
            .ok_or_else(|| util::bad("Cannot locate your data folder. Pass --state <folder>."))?;
        PathBuf::from(home).join(".local").join("share").join("krino")
    };
    fs::create_dir_all(&root)?;
    Ok(root)
}

pub fn startup_state(explicit: Option<PathBuf>) -> util::Result<PathBuf> {
    if let Some(root) = explicit {
        fs::create_dir_all(&root)?;
        return Ok(root);
    }
    default_state_root()
}

pub fn locate_state(explicit: Option<PathBuf>) -> util::Result<PathBuf> {
    explicit.map_or_else(default_state_root, |root| Ok(root))
}
