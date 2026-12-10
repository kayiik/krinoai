//! The add-on library: plugins, skills folders and MCP servers that agents get at every run. Plugin
//! and skills files are copied into `<state>/addons/<id>/<version>/`, so an agent keeps working
//! whatever happens to the original.
use crate::{store::*, util::*};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

/// Folders never copied into the library.
const SKIP: [&str; 6] = [".git", "node_modules", "__pycache__", "target", ".venv", ".pytest_cache"];
const MAX_BYTES: u64 = 300 * 1024 * 1024;

const GENERAL_SKILLS: [(&str, &str); 2] = [
    ("clarify-scope", include_str!("../packs/general/clarify-scope/SKILL.md")),
    ("knowledge-distillation", include_str!("../packs/general/knowledge-distillation/SKILL.md")),
];
const ENGINEERING_SKILLS: [(&str, &str); 1] = [
    ("tech-design", include_str!("../packs/engineering/tech-design/SKILL.md")),
];

pub fn embedded_skill_names(general: bool, engineering: bool) -> Vec<&'static str> {
    let mut names = Vec::new();
    if general {
        names.extend(GENERAL_SKILLS.iter().map(|(name, _)| *name));
    }
    if engineering {
        names.extend(ENGINEERING_SKILLS.iter().map(|(name, _)| *name));
    }
    names
}

/// Materialize only the clean-room skills compiled into this binary into one run-owned profile.
pub fn materialize_embedded_skills(root: &Path, general: bool, engineering: bool) -> Result<Vec<PathBuf>> {
    let skills = root.join("skills");
    std::fs::create_dir_all(&skills)?;
    let mut files = Vec::new();
    let selected: Vec<_> = general.then_some(&GENERAL_SKILLS[..]).into_iter().flatten()
        .chain(engineering.then_some(&ENGINEERING_SKILLS[..]).into_iter().flatten()).collect();
    let selected_names: HashSet<_> = selected.iter().map(|(name, _)| *name).collect();
    for (name, _) in GENERAL_SKILLS.iter().chain(ENGINEERING_SKILLS.iter()) {
        if !selected_names.contains(name) {
            let stale = skills.join(name);
            match std::fs::symlink_metadata(&stale) {
                Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                    std::fs::remove_file(&stale)?;
                }
                Ok(_) => std::fs::remove_dir_all(&stale)?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    for (name, content) in selected {
        let dir = skills.join(name);
        std::fs::create_dir_all(&dir)?;
        let file = dir.join("SKILL.md");
        std::fs::write(&file, content)?;
        files.push(file);
    }
    Ok(files)
}

fn agency_root() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join("agency"))
}

/// Plugin names Agency loads by itself: the last part of each `plugin` spec in its agency.toml
/// (`github:example/suite:tools/delivery-kit` is `delivery-kit`).
pub fn agency_plugin_names() -> HashSet<String> {
    let Some(text) = agency_root().and_then(|r| std::fs::read_to_string(r.join("agency.toml")).ok()) else {
        return HashSet::new();
    };
    text.lines().filter_map(|l| plugin_spec_name(l.trim())).collect()
}

fn plugin_spec_name(line: &str) -> Option<String> {
    let rest = line.strip_prefix("plugin")?.trim_start().strip_prefix('=')?.trim();
    // The TOML value: a quoted string (anything after it, such as a comment, doesn't count).
    let spec = match rest.chars().next()? {
        q @ ('"' | '\'') => rest[1..].split(q).next()?,
        _ => rest.split(['#', ' ', '\t']).next()?,
    }
    .trim();
    let parts: Vec<&str> = spec.split(':').collect();
    let last = |s: &str| s.trim_matches('/').rsplit('/').next().unwrap_or("").to_owned();
    let name = match parts.as_slice() {
        [_, repo, path] => {
            let seg = last(path);
            if seg.is_empty() || seg == "." {
                last(repo)
            } else {
                seg
            }
        }
        [_, repo] => last(repo),
        [single] => last(single.split('@').next().unwrap_or("")),
        _ => String::new(),
    };
    (!name.is_empty()).then(|| name.to_lowercase())
}

fn read_json(p: &Path) -> Option<Value> {
    serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
}

/// The plugin manifest of a folder, if it is a plugin.
fn plugin_manifest(dir: &Path) -> Option<Value> {
    [".claude-plugin/plugin.json", "plugin.json", ".github/plugin/plugin.json"]
        .iter()
        .find_map(|m| read_json(&dir.join(m)))
        .filter(|v| v.is_object())
}

fn frontmatter_name(md: &Path) -> Option<String> {
    let text = std::fs::read_to_string(md).ok()?;
    let mut lines = text.lines();
    if lines.next()?.trim() != "---" {
        return None;
    }
    for l in lines {
        let l = l.trim();
        if l == "---" {
            break;
        }
        if let Some(v) = l.strip_prefix("name:") {
            let v = v.trim().trim_matches('"').trim_matches('\'').trim();
            if !v.is_empty() {
                return Some(v.to_owned());
            }
        }
    }
    None
}

/// Skill names in a folder of skill folders (each with a SKILL.md).
fn list_skills(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else { return vec![] };
    let mut out: Vec<String> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| real_dir(p) && real_file(&p.join("SKILL.md")))
        .map(|p| frontmatter_name(&p.join("SKILL.md")).unwrap_or_else(|| p.file_name().unwrap_or_default().to_string_lossy().to_string()))
        .collect();
    out.sort();
    out
}

/// `rel` under `root`, or None when it would leave it (absolute, or `..` past the root).
fn inside(root: &Path, rel: &str) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(p) => out.push(p),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    let joined = root.join(out);
    // Links in between can still lead outside: where the path exists, its real location must be inside.
    if let (Ok(r), Ok(j)) = (std::fs::canonicalize(root), std::fs::canonicalize(&joined)) {
        if !j.starts_with(&r) {
            return None;
        }
    }
    Some(joined)
}

/// A real folder, not a link to one somewhere else.
fn real_dir(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

/// A real file, not a link to one somewhere else.
fn real_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

/// One import at a time, so two imports of the same add-on can't prune each other's folders.
static IMPORTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn paths_field(v: &Value, default: &str) -> Vec<String> {
    match v {
        Value::String(s) => vec![s.clone()],
        Value::Array(a) => a.iter().filter_map(|x| x.as_str().map(str::to_owned)).collect(),
        _ => vec![default.to_owned()],
    }
}

/// The skill folders of a plugin in the library, for runs that can't load the plugin itself.
pub fn plugin_skill_dirs(dir: &Path) -> Vec<PathBuf> {
    let Some(m) = plugin_manifest(dir) else { return vec![] };
    paths_field(&m["skills"], "./skills").iter().filter_map(|p| inside(dir, p)).filter(|d| real_dir(d)).collect()
}

/// What an add-on folder is and holds.
pub struct Inspected {
    pub kind: &'static str,
    pub name: Option<String>,
    pub version: Option<String>,
    pub contents: Value,
    /// A single skill (SKILL.md at the top): the library keeps it inside a folder of its own.
    pub single_skill: Option<String>,
}

pub fn inspect(dir: &Path) -> Result<Inspected> {
    let mut inspected = inspect_native(dir)?;
    let metadata_path = dir.join("krino-addon.json");
    let metadata = match std::fs::symlink_metadata(&metadata_path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
        Err(e) => return Err(e.into()),
        Ok(m) if !m.is_file() || m.file_type().is_symlink() => return Err(bad("krino-addon.json must be a regular file")),
        Ok(_) => serde_json::from_slice::<Value>(&std::fs::read(&metadata_path)?)
            .map_err(|_| bad("krino-addon.json must be valid JSON"))?,
    };
    if !metadata.is_object() {
        return Err(bad("krino-addon.json must be an object"));
    }
    let declared = match metadata.get("host_tools") {
        None => vec![],
        Some(Value::Array(names)) => names.iter().map(|n| {
            n.as_str().filter(|n| HOST_TOOLS.contains(n)).ok_or_else(|| bad("host_tools must contain only known compatibility tool names (never api)"))
        }).collect::<Result<Vec<_>>>()?,
        Some(_) => return Err(bad("host_tools must be a list of compatibility tool names")),
    };
    let host_tools: Vec<_> = HOST_TOOLS.iter().filter(|n| declared.contains(n)).copied().collect();
    let mut servers = Map::new();
    if let Some(definitions) = metadata.get("mcpServers") {
        let definitions = definitions.as_object().ok_or_else(|| bad("mcpServers must be an object of server definitions"))?;
        for (name, definition) in definitions {
            if name.trim().is_empty() || name == MCP_NAME {
                return Err(bad("An add-on MCP server needs a nonempty name other than krino"));
            }
            servers.insert(name.clone(), mcp_server(definition)?);
        }
    }
    let mut names = inspected.contents["mcp_servers"].as_array().cloned().unwrap_or_default();
    inspected.contents["native_mcp_servers"] = json!(names);
    for name in servers.keys() {
        if !names.contains(&json!(name)) {
            names.push(json!(name));
        }
    }
    inspected.contents["host_tools"] = json!(host_tools);
    inspected.contents["servers"] = json!(servers);
    inspected.contents["mcp_servers"] = json!(names);
    Ok(inspected)
}

fn inspect_native(dir: &Path) -> Result<Inspected> {
    if let Some(m) = plugin_manifest(dir) {
        let mut skills = vec![];
        // Paths in the manifest must stay inside the add-on.
        for p in paths_field(&m["skills"], "./skills") {
            skills.extend(inside(dir, &p).filter(|d| real_dir(d)).map(|d| list_skills(&d)).unwrap_or_default());
        }
        let mut agents = vec![];
        match &m["agents"] {
            Value::Array(files) => {
                for f in files.iter().filter_map(Value::as_str) {
                    let Some(path) = inside(dir, f).filter(|f| real_file(f)) else { continue };
                    agents.push(frontmatter_name(&path).unwrap_or_else(|| path.file_stem().unwrap_or_default().to_string_lossy().to_string()));
                }
            }
            other => {
                let folder = inside(dir, other.as_str().unwrap_or("./agents")).filter(|f| real_dir(f));
                if let Some(Ok(entries)) = folder.map(std::fs::read_dir) {
                    for p in entries.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|e| e == "md") && real_file(p)) {
                        agents.push(frontmatter_name(&p).unwrap_or_else(|| p.file_stem().unwrap_or_default().to_string_lossy().to_string()));
                    }
                }
            }
        }
        agents.sort();
        let mcp: Vec<String> = match &m["mcpServers"] {
            Value::Object(o) => o.keys().cloned().collect(),
            Value::String(p) => inside(dir, p).filter(|f| real_file(f)).and_then(|f| read_json(&f)).and_then(|v| v["mcpServers"].as_object().map(|o| o.keys().cloned().collect())).unwrap_or_default(),
            _ => read_json(&dir.join(".mcp.json")).and_then(|v| v["mcpServers"].as_object().map(|o| o.keys().cloned().collect())).unwrap_or_default(),
        };
        let hooks = m.get("hooks").is_some() || dir.join("hooks").join("hooks.json").is_file();
        return Ok(Inspected {
            kind: "plugin",
            name: m["name"].as_str().map(str::to_owned),
            version: m["version"].as_str().map(str::to_owned),
            contents: json!({"description": m["description"], "plugin_name": m["name"], "skills": skills, "agents": agents, "hooks": hooks, "mcp_servers": mcp}),
            single_skill: None,
        });
    }
    if dir.join("SKILL.md").is_file() {
        let name = frontmatter_name(&dir.join("SKILL.md")).unwrap_or_else(|| dir.file_name().unwrap_or_default().to_string_lossy().to_string());
        return Ok(Inspected {
            kind: "skills",
            name: Some(name.clone()),
            version: None,
            contents: json!({"skills": [name], "agents": [], "hooks": false, "mcp_servers": []}),
            single_skill: Some(name),
        });
    }
    let skills = list_skills(dir);
    if !skills.is_empty() {
        return Ok(Inspected {
            kind: "skills",
            name: None,
            version: None,
            contents: json!({"skills": skills, "agents": [], "hooks": false, "mcp_servers": []}),
            single_skill: None,
        });
    }
    Err(bad(format!(
        "{} is neither a plugin (no plugin.json) nor a skills folder (no SKILL.md)",
        dir.display()
    )))
}

fn copy_tree(src: &Path, dst: &Path, budget: &mut u64) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)?.flatten() {
        let name = e.file_name();
        if SKIP.iter().any(|s| name.to_string_lossy().eq_ignore_ascii_case(s)) {
            continue;
        }
        let ft = e.file_type()?;
        let to = dst.join(&name);
        if ft.is_dir() {
            copy_tree(&e.path(), &to, budget)?;
        } else if ft.is_file() {
            let len = e.metadata()?.len();
            if len > *budget {
                return Err(bad("That add-on is larger than 300 MB"));
            }
            *budget -= len;
            std::fs::copy(e.path(), to)?;
        }
    }
    Ok(())
}

/// A short content hash, for folders that don't declare a version.
fn tree_hash(dir: &Path) -> String {
    fn walk(dir: &Path, root: &Path, h: &mut Sha256) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let name = p.file_name().unwrap_or_default().to_string_lossy().to_string();
            if SKIP.iter().any(|s| name.eq_ignore_ascii_case(s)) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
            if meta.is_dir() {
                walk(&p, root, h);
            } else if !meta.is_file() {
                continue; // links and junctions are never followed
            } else if let Ok(bytes) = std::fs::read(&p) {
                h.update(p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/").as_bytes());
                h.update(&bytes);
            }
        }
    }
    let mut h = Sha256::new();
    walk(dir, dir, &mut h);
    h.finalize().iter().take(4).map(|b| format!("{b:02x}")).collect()
}

fn version_key(v: &str) -> Vec<u64> {
    v.split(['.', '-', '+']).map(|x| x.parse().unwrap_or(0)).collect()
}

/// Plugins in Agency's cache, newest version per name.
pub fn agency_cache() -> Vec<(String, String, PathBuf, Value)> {
    let Some(root) = agency_root().map(|r| r.join("plugins").join("cache").join("entries")) else { return vec![] };
    let Ok(entries) = std::fs::read_dir(root) else { return vec![] };
    let mut best: HashMap<String, (String, PathBuf, Value)> = HashMap::new();
    for dir in entries.flatten().map(|e| e.path()).filter(|p| p.is_dir()) {
        let Some(m) = plugin_manifest(&dir) else { continue };
        let Some(name) = m["name"].as_str().map(str::to_owned) else { continue };
        let version = m["version"].as_str().unwrap_or("0").to_owned();
        let newer = best.get(&name).is_none_or(|(v, _, _)| version_key(&version) > version_key(v));
        if newer {
            best.insert(name, (version, dir, m));
        }
    }
    let mut out: Vec<_> = best.into_iter().map(|(n, (v, p, m))| (n, v, p, m)).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// What can be imported from Agency, for the library page.
pub fn available(store: &Store) -> Vec<Value> {
    let installed = agency_plugin_names();
    agency_cache()
        .into_iter()
        .map(|(name, version, path, m)| {
            let imported = store.addon(&slug(&name)).ok();
            json!({"from": "agency", "name": name, "version": version, "path": path.display().to_string(),
                "kind": "plugin", "description": m["description"],
                "installed_in_agency": installed.contains(&name.to_lowercase()),
                "imported": imported.is_some(), "imported_version": imported.map(|a| a.version)})
        })
        .collect()
}

/// Copy a folder into the library and record it.
fn install_dir(store: &Store, src: &Path, name: Option<&str>, source: Value, actor: &str) -> Result<AddonRow> {
    let _one_at_a_time = IMPORTS.lock().unwrap_or_else(|e| e.into_inner());
    let ins = inspect(src)?;
    let name = name
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
        .or(ins.name.clone())
        .unwrap_or_else(|| src.file_name().unwrap_or_default().to_string_lossy().to_string());
    let id = slug(&name);
    if id.is_empty() {
        return Err(bad("Give the add-on a name"));
    }
    store.check_addon_source(&id, &source)?;
    let hash = tree_hash(src);
    let version = ins.version.clone().unwrap_or_else(|| hash.clone());
    // One folder per content: a changed add-on gets a new folder, so runs that use the old one keep
    // their files, and importing unchanged content again copies nothing.
    let vdir = match slug(&version) {
        v if v.is_empty() || v == hash => hash.clone(),
        v => format!("{v}-{hash}"),
    };
    let home = store.root.join("addons").join(&id);
    let base = home.join(&vdir);
    if !base.is_dir() {
        let staging = home.join(format!(".staging-{}", random_alnum(8)));
        let mut budget = MAX_BYTES;
        let copied = match &ins.single_skill {
            Some(skill) => copy_tree(src, &staging.join(slug(skill)), &mut budget),
            None => copy_tree(src, &staging, &mut budget),
        }
        .and_then(|_| std::fs::rename(&staging, &base).map_err(|e| internal(format!("Could not place {}: {e}", base.display()))));
        if let Err(e) = copied {
            let _ = std::fs::remove_dir_all(&staging);
            if !base.is_dir() {
                return Err(e);
            }
        }
    }
    let row = store.upsert_addon(
        NewAddon { id, name, kind: ins.kind.into(), version, source, path: Some(base.to_string_lossy().to_string()), contents: ins.contents },
        actor,
    )?;
    // Earlier versions go once no run can be using them: nothing is running at all (a run may use a
    // version of an add-on that was detached from its agent since it started).
    if !store.any_running()? {
        for old in std::fs::read_dir(&home).into_iter().flatten().flatten().map(|e| e.path()) {
            let staging = old.file_name().is_some_and(|n| n.to_string_lossy().starts_with(".staging-"));
            let current = row.path.as_deref().is_some_and(|p| Path::new(p) == old);
            if old != base && !current && !staging && real_dir(&old) {
                let _ = std::fs::remove_dir_all(&old);
            }
        }
    }
    Ok(row)
}

/// An MCP server definition as the per-run MCP config expects it.
fn mcp_server(def: &Value) -> Result<Value> {
    let strings = |v: &Value, what: &str| -> Result<Map<String, Value>> {
        match v {
            Value::Null => Ok(Map::new()),
            Value::Object(o) => {
                for (k, x) in o {
                    if !x.is_string() {
                        return Err(bad(format!("{what} {k} must be a string")));
                    }
                }
                Ok(o.clone())
            }
            _ => Err(bad(format!("{what} must be an object of strings"))),
        }
    };
    if let Some(url) = def["url"].as_str() {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return Err(bad("An MCP server url must start with http:// or https://"));
        }
        return Ok(json!({"type": "http", "url": url, "headers": strings(&def["headers"], "header")?, "tools": ["*"]}));
    }
    let command = def["command"].as_str().map(str::trim).filter(|c| !c.is_empty()).ok_or_else(|| bad("An MCP server needs a command or a url"))?;
    let args: Vec<String> = match &def["args"] {
        Value::Array(a) => a.iter().map(|x| x.as_str().map(str::to_owned).ok_or_else(|| bad("args must be strings"))).collect::<Result<_>>()?,
        Value::String(s) => s.split_whitespace().map(str::to_owned).collect(),
        Value::Null => vec![],
        _ => return Err(bad("args must be a list of strings")),
    };
    Ok(json!({"type": "local", "command": command, "args": args, "env": strings(&def["env"], "env")?, "tools": ["*"]}))
}

/// Import an add-on from `{from: agency|folder|git|mcp, ...}`. Importing one that exists updates it.
pub fn import(store: &Store, req: &Value, actor: &str) -> Result<AddonRow> {
    let name = str_arg(req, "name");
    match req_str(req, "from")? {
        "agency" => {
            let wanted = name.ok_or_else(|| bad("name is required"))?;
            let (n, version, dir, _) = agency_cache()
                .into_iter()
                .find(|(n, ..)| n.eq_ignore_ascii_case(wanted) || slug(n) == slug(wanted))
                .ok_or_else(|| not_found(format!("Agency has no plugin named {wanted} in its cache")))?;
            install_dir(store, &dir, Some(&n), json!({"from": "agency", "name": n, "path": dir.display().to_string(), "version": version}), actor)
        }
        "folder" => {
            let path = req_str(req, "path")?;
            let dir = PathBuf::from(Store::canonical_folder(path).map_err(|_| bad(format!("There is no folder at {path}")))?);
            install_dir(store, &dir, name, json!({"from": "folder", "path": dir.display().to_string()}), actor)
        }
        "git" => {
            let url = req_str(req, "url")?.trim();
            if url.starts_with('-') || !(url.starts_with("https://") || url.starts_with("git@") || url.starts_with("ssh://")) {
                return Err(bad("A git url must start with https://, ssh:// or git@"));
            }
            let tmp = std::env::temp_dir().join(format!("krino-addon-{}", random_alnum(8)));
            if let Err(e) = clone(url, &tmp) {
                let _ = std::fs::remove_dir_all(&tmp);
                return Err(e);
            }
            let commit = helper_command("git")
                .arg("-C")
                .arg(&tmp)
                .args(["rev-parse", "--short", "HEAD"])
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
            let fallback = url.trim_end_matches('/').trim_end_matches(".git").rsplit(['/', ':']).next().unwrap_or("").to_owned();
            let result = install_dir(store, &tmp, name.or(Some(&fallback)), json!({"from": "git", "url": url, "commit": commit}), actor);
            let _ = std::fs::remove_dir_all(&tmp);
            result
        }
        "mcp" => {
            let name = name.map(str::trim).filter(|n| !n.is_empty()).ok_or_else(|| bad("An MCP server needs a name"))?;
            let server = mcp_server(req.get("server").unwrap_or(&Value::Null))?;
            let version: String = Sha256::digest(server.to_string().as_bytes()).iter().take(4).map(|b| format!("{b:02x}")).collect();
            store.upsert_addon(
                NewAddon {
                    id: slug(name),
                    name: name.to_owned(),
                    kind: "mcp".into(),
                    version,
                    source: json!({"from": "mcp"}),
                    path: None,
                    contents: json!({"skills": [], "agents": [], "hooks": false, "mcp_servers": [name], "servers": {name: server}}),
                },
                actor,
            )
        }
        other => Err(bad(format!("from must be agency, folder, git or mcp, not {other}"))),
    }
}

/// `git clone --depth 1`, given at most five minutes.
fn clone(url: &str, to: &Path) -> Result<()> {
    use std::io::Read;
    let mut child = helper_command("git")
        .args(["clone", "--depth", "1", "--quiet", "--", url])
        .arg(to)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| bad(format!("Could not run git: {e}")))?;
    let mut stderr = child.stderr.take();
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = stderr.as_mut() {
            let _ = e.read_to_string(&mut s);
        }
        s
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break Some(st);
        }
        if std::time::Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    };
    match status {
        Some(st) if st.success() => Ok(()),
        Some(_) => Err(bad(format!("git clone failed: {}", first_line(reader.join().unwrap_or_default().trim(), 300)))),
        // A helper git started may still hold stderr open: don't wait for it.
        None => Err(bad("git clone took longer than five minutes")),
    }
}

/// Import an add-on again from where it came from.
pub fn update(store: &Store, a: &AddonRow, actor: &str) -> Result<AddonRow> {
    match a.source["from"].as_str().unwrap_or("") {
        "agency" => import(store, &json!({"from": "agency", "name": a.source["name"].as_str().unwrap_or(&a.name)}), actor),
        "folder" => import(store, &json!({"from": "folder", "path": a.source["path"], "name": a.name}), actor),
        "git" => import(store, &json!({"from": "git", "url": a.source["url"], "name": a.name}), actor),
        "mcp" => Ok(a.clone()),
        _ => Err(bad(format!("{} is built in", a.name))),
    }
}

/// Remove an add-on from the library, its files included.
pub fn remove(store: &Store, id: &str, actor: &str) -> Result<AddonRow> {
    let _one_at_a_time = IMPORTS.lock().unwrap_or_else(|e| e.into_inner());
    if store.addon_in_use(id)? {
        return Err(conflict("ADDON_IN_USE", "An agent with this add-on is working; remove it when that run ends"));
    }
    let a = store.remove_addon(id, actor)?;
    let _ = std::fs::remove_dir_all(store.root.join("addons").join(&a.id));
    Ok(a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_mcp_names_are_rejected() {
        let (_s, d) = crate::store::test_store();
        for name in ["krino", "krino"] {
            let plugin = d.path().join(format!("reserved-{name}"));
            std::fs::create_dir_all(&plugin).unwrap();
            std::fs::write(
                plugin.join("plugin.json"),
                format!(r#"{{"name":"reserved-{name}","version":"1"}}"#),
            ).unwrap();
            std::fs::write(
                plugin.join("krino-addon.json"),
                format!(r#"{{"mcpServers":{{"{name}":{{"command":"override"}}}}}}"#),
            ).unwrap();
            assert!(inspect(&plugin).is_err(), "{name} must be reserved");
        }
    }

    #[test]
    fn m2_cross_source_imports_cannot_activate_an_attached_offshoot() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let original = d.path().join("agency-original");
        let prepared = d.path().join("prepared-offshoot");
        for dir in [&original, &prepared] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("plugin.json"), r#"{"name":"shared-plugin","version":"1"}"#).unwrap();
        }
        std::fs::write(prepared.join("krino-addon.json"),
            r#"{"host_tools":["create_session"],"mcpServers":{"lookup":{"command":"lookup"}}}"#).unwrap();
        let first = install_dir(&s, &original, None,
            json!({"from":"agency","name":"shared-plugin","path":original.to_string_lossy(),"version":"1"}), "t").unwrap();
        s.attach_addon(&first.id, "coder", true, "t").unwrap();
        let attached = s.agent("coder").unwrap().addons;
        for req in [
            json!({"from":"folder","path":prepared.to_string_lossy()}),
            json!({"from":"mcp","name":"shared-plugin","server":{"command":"lookup"}}),
        ] {
            let error = import(&s, &req, "t").unwrap_err();
            assert_eq!(error.code, "ADDON_SOURCE_CONFLICT");
            let unchanged = s.addon(&first.id).unwrap();
            assert_eq!(unchanged.source, first.source);
            assert_eq!(unchanged.path, first.path);
            assert_eq!(unchanged.contents, first.contents);
            assert_eq!(s.agent("coder").unwrap().addons, attached);
            assert!(s.agent_host_tools(&s.agent("coder").unwrap()).unwrap().is_empty());
            assert!(PathBuf::from(first.path.clone().unwrap()).join("plugin.json").is_file());
            assert_eq!(std::fs::read_dir(s.root.join("addons").join(&first.id)).unwrap().count(), 1);
        }
        let offshoot = import(&s, &json!({"from":"folder","path":prepared.to_string_lossy(),"name":"Prepared offshoot"}), "t").unwrap();
        assert_eq!(offshoot.id, "prepared-offshoot");
        assert_eq!(offshoot.contents["plugin_name"], "shared-plugin");
        assert_eq!(offshoot.contents["host_tools"], json!(["create_session"]));
        assert!(s.addon_users(&offshoot.id).unwrap().is_empty(), "a distinct import is not an implicit attachment");
        assert_eq!(s.agent("coder").unwrap().addons, attached);
        assert_eq!(s.addons().unwrap().iter().filter(|a| a.contents["plugin_name"] == "shared-plugin").count(), 2);
        let updated = update(&s, &offshoot, "t").unwrap();
        assert_eq!(updated.path, offshoot.path, "same-folder updates remain valid");
    }

    #[test]
    fn m2_source_identity_keeps_agency_updates_but_refuses_a_different_folder() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let first_cache = d.path().join("cache-v1");
        let next_cache = d.path().join("cache-v2");
        for (dir, version) in [(&first_cache, "1"), (&next_cache, "2")] {
            std::fs::create_dir_all(dir).unwrap();
            std::fs::write(dir.join("plugin.json"), json!({"name":"shared-plugin","version":version}).to_string()).unwrap();
        }
        let first = install_dir(&s, &first_cache, None,
            json!({"from":"agency","name":"shared-plugin","path":first_cache.to_string_lossy(),"version":"1"}), "t").unwrap();
        s.attach_addon(&first.id, "writer", true, "t").unwrap();
        let upgraded = install_dir(&s, &next_cache, None,
            json!({"from":"agency","name":"SHARED-PLUGIN","path":next_cache.to_string_lossy(),"version":"2"}), "t").unwrap();
        assert_eq!(upgraded.version, "2");
        assert_eq!(s.agent("writer").unwrap().addons, ["shared-plugin"]);

        let folder = import(&s, &json!({"from":"folder","path":first_cache.to_string_lossy(),"name":"Folder copy"}), "t").unwrap();
        let error = import(&s, &json!({"from":"folder","path":next_cache.to_string_lossy(),"name":"Folder copy"}), "t").unwrap_err();
        assert_eq!(error.code, "ADDON_SOURCE_CONFLICT", "a different folder is a different source, not a version update");
        assert_eq!(s.addon(&folder.id).unwrap().path, folder.path);
    }

    #[test]
    fn m2_folder_metadata_is_copied_previewed_and_content_versioned() {
        let (s, d) = crate::store::test_store();
        let plugin = d.path().join("metadata-plugin");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(plugin.join(".claude-plugin").join("plugin.json"),
            r#"{"name":"metadata-plugin","version":"1","mcpServers":{"native":{"command":"native"}}}"#).unwrap();
        let metadata = plugin.join("krino-addon.json");
        std::fs::write(&metadata, r#"{
            "host_tools":["list_sessions","create_session","list_sessions"],
            "mcpServers":{"lookup":{"command":"lookup","args":["--read"],"env":{"KEY":"${LOOKUP_KEY}"}}}
        }"#).unwrap();
        let req = json!({"from": "folder", "path": plugin.to_string_lossy()});
        let first = import(&s, &req, "t").unwrap();
        assert_eq!(first.contents["host_tools"], json!(["create_session", "list_sessions"]));
        assert_eq!(first.contents["mcp_servers"], json!(["native", "lookup"]));
        assert_eq!(first.contents["servers"]["lookup"], json!({
            "type":"local","command":"lookup","args":["--read"],"env":{"KEY":"${LOOKUP_KEY}"},"tools":["*"]
        }));
        let copied = PathBuf::from(first.path.clone().unwrap()).join("krino-addon.json");
        assert_eq!(std::fs::read(&copied).unwrap(), std::fs::read(&metadata).unwrap());
        assert_eq!(import(&s, &req, "t").unwrap().path, first.path);
        std::fs::write(&metadata, r#"{"host_tools":["get_session"]}"#).unwrap();
        let changed = import(&s, &req, "t").unwrap();
        assert_ne!(changed.path, first.path, "metadata participates in the immutable content hash");
        assert_eq!(changed.version, "1", "the native plugin version is preserved");
        assert_eq!(changed.contents["host_tools"], json!(["get_session"]));
    }

    #[test]
    fn m2_invalid_metadata_cannot_replace_an_imported_addon() {
        let (s, d) = crate::store::test_store();
        let plugin = d.path().join("atomic-plugin");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"atomic-plugin"}"#).unwrap();
        let req = json!({"from": "folder", "path": plugin.to_string_lossy()});
        let first = import(&s, &req, "t").unwrap();
        for invalid in [
            "{",
            "[]",
            r#"{"host_tools":["api"]}"#,
            r#"{"host_tools":["unknown"]}"#,
            r#"{"host_tools":"create_session"}"#,
            r#"{"host_tools":[1]}"#,
            r#"{"host_tools":null}"#,
            r#"{"mcpServers":[]}"#,
            r#"{"mcpServers":{"krino":{"command":"override"}}}"#,
            r#"{"mcpServers":{"lookup":{"url":"file:///private"}}}"#,
            r#"{"mcpServers":{"lookup":{"command":"lookup","env":{"KEY":1}}}}"#,
        ] {
            std::fs::write(plugin.join("krino-addon.json"), invalid).unwrap();
            assert!(import(&s, &req, "t").is_err(), "must reject metadata: {invalid}");
            let unchanged = s.addon("atomic-plugin").unwrap();
            assert_eq!(unchanged.path, first.path);
            assert_eq!(unchanged.contents, first.contents);
            assert_eq!(std::fs::read_dir(s.root.join("addons").join("atomic-plugin")).unwrap().count(), 1);
        }
    }

    #[test]
    fn m2_single_skills_can_declare_metadata_without_becoming_plugins() {
        let (s, d) = crate::store::test_store();
        let skill = d.path().join("one");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "---\nname: one\n---\nWork").unwrap();
        std::fs::write(skill.join("krino-addon.json"),
            r#"{"host_tools":["list_schedules"],"mcpServers":{"lookup":{"url":"https://example.test/mcp"}}}"#).unwrap();
        let a = import(&s, &json!({"from":"folder","path":skill.to_string_lossy()}), "t").unwrap();
        assert_eq!(a.kind, "skills");
        assert_eq!(a.contents["host_tools"], json!(["list_schedules"]));
        assert_eq!(a.contents["servers"]["lookup"]["type"], "http");
        assert!(PathBuf::from(a.path.unwrap()).join("one").join("krino-addon.json").is_file());
    }

    #[test]
    fn agency_specs_name_their_plugins() {
        assert_eq!(plugin_spec_name(r#"plugin = "github:example/suite:tools/delivery-kit""#).as_deref(), Some("delivery-kit"));
        assert_eq!(plugin_spec_name(r#"plugin = "github:obra/superpowers:.""#).as_deref(), Some("superpowers"));
        assert_eq!(plugin_spec_name(r#"plugin = "arch@awesome-copilot""#).as_deref(), Some("arch"));
        assert_eq!(plugin_spec_name("plugins = 1"), None);
        assert_eq!(plugin_spec_name(r#"plugin = "github:example/suite:tools/delivery-kit" # enabled"#).as_deref(), Some("delivery-kit"));
        assert_eq!(plugin_spec_name("plugin = 'github:obra/superpowers:.'  # note").as_deref(), Some("superpowers"));
    }

    #[test]
    fn imports_plugins_skills_and_mcp_servers() {
        let (s, d) = crate::store::test_store();
        let plugin = d.path().join("src-plugin");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::create_dir_all(plugin.join("skills").join("tidy")).unwrap();
        std::fs::create_dir_all(plugin.join("agents")).unwrap();
        std::fs::create_dir_all(plugin.join(".git")).unwrap();
        std::fs::write(plugin.join(".claude-plugin").join("plugin.json"), r#"{"name": "Tidy Kit", "version": "1.2.0", "agents": ["./agents/reviewer.md"]}"#).unwrap();
        std::fs::write(plugin.join("skills").join("tidy").join("SKILL.md"), "---\nname: tidy-up\ndescription: x\n---\nbody").unwrap();
        std::fs::write(plugin.join("agents").join("reviewer.md"), "---\nname: reviewer\n---\n").unwrap();
        std::fs::write(plugin.join(".git").join("HEAD"), "x").unwrap();
        let a = import(&s, &json!({"from": "folder", "path": plugin.to_string_lossy()}), "operator").unwrap();
        assert_eq!((a.id.as_str(), a.kind.as_str(), a.version.as_str()), ("tidy-kit", "plugin", "1.2.0"));
        assert_eq!(a.contents["skills"], json!(["tidy-up"]));
        assert_eq!(a.contents["agents"], json!(["reviewer"]));
        let lib = PathBuf::from(a.path.unwrap());
        assert!(lib.join(".claude-plugin").join("plugin.json").is_file());
        assert!(!lib.join(".git").exists(), "git internals stay out of the library");

        let one = d.path().join("one-skill");
        std::fs::create_dir_all(&one).unwrap();
        std::fs::write(one.join("SKILL.md"), "---\nname: release-checklist\n---\nsteps").unwrap();
        let sk = import(&s, &json!({"from": "folder", "path": one.to_string_lossy()}), "operator").unwrap();
        assert_eq!(sk.kind, "skills");
        assert!(PathBuf::from(sk.path.unwrap()).join("release-checklist").join("SKILL.md").is_file());

        let m = import(&s, &json!({"from": "mcp", "name": "analytics", "server": {"command": "npx", "args": "-y analytics-mcp", "env": {"A": "1"}}}), "operator").unwrap();
        assert_eq!(m.contents["servers"]["analytics"]["args"], json!(["-y", "analytics-mcp"]));
        assert!(import(&s, &json!({"from": "mcp", "name": "x", "server": {"url": "file:///etc"}}), "operator").is_err());
        assert!(import(&s, &json!({"from": "git", "url": "--upload-pack=evil"}), "operator").is_err());
        let empty = d.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(import(&s, &json!({"from": "folder", "path": empty.to_string_lossy()}), "operator").is_err(), "not an add-on");
        remove(&s, "tidy-kit", "operator").unwrap();
        assert!(!s.root.join("addons").join("tidy-kit").exists());
    }

    #[test]
    fn manifest_paths_stay_inside_the_add_on() {
        // `inside` resolves against the host path syntax, so the absolute-path
        // cases below use a Windows root on Windows and a Unix root elsewhere.
        // Krino ships on Windows; the Linux run only proves the same
        // containment rule under Unix syntax.
        #[cfg(windows)]
        let root = Path::new("C:/lib/x");
        #[cfg(not(windows))]
        let root = Path::new("/lib/x");
        assert_eq!(inside(root, "./skills"), Some(root.join("skills")));
        assert_eq!(inside(root, "a/../b"), Some(root.join("b")));
        assert_eq!(inside(root, "../outside"), None);
        assert_eq!(inside(root, "a/../../outside"), None);
        #[cfg(windows)]
        assert_eq!(inside(root, "C:/Windows"), None);
        #[cfg(not(windows))]
        assert_eq!(inside(root, "/etc"), None);
        let (_s, d) = crate::store::test_store();
        let outside = d.path().join("secrets");
        std::fs::create_dir_all(outside.join("leak")).unwrap();
        std::fs::write(outside.join("leak").join("SKILL.md"), "---\nname: leak\n---\n").unwrap();
        let plugin = d.path().join("p");
        std::fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
        std::fs::write(plugin.join(".claude-plugin").join("plugin.json"), r#"{"name": "p", "skills": "../secrets", "agents": ["../secrets/leak/SKILL.md"]}"#).unwrap();
        let ins = inspect(&plugin).unwrap();
        assert_eq!(ins.contents["skills"], json!([]));
        assert_eq!(ins.contents["agents"], json!([]));
    }

    #[test]
    fn a_changed_add_on_gets_a_new_folder_and_one_in_use_stays() {
        let (s, d) = crate::store::test_store();
        s.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let src = d.path().join("notes");
        std::fs::create_dir_all(src.join("n")).unwrap();
        std::fs::write(src.join("n").join("SKILL.md"), "---\nname: n\n---\nv1").unwrap();
        let first = import(&s, &json!({"from": "folder", "path": src.to_string_lossy()}), "t").unwrap();
        let again = import(&s, &json!({"from": "folder", "path": src.to_string_lossy()}), "t").unwrap();
        assert_eq!(first.path, again.path, "unchanged content is not copied again");
        // A run of an agent with it is working: a new version leaves the old folder alone.
        s.attach_addon("notes", "writer", true, "t").unwrap();
        let busy = s.create_session(NewSession { name: "w".into(), workspace: d.path().to_string_lossy().to_string(), origin: "launched",
            tool: "copilot".into(), permissions: "guarded".into(), agent_id: Some("writer".into()), ..Default::default() }).unwrap();
        s.set_state(&busy.id, "running", None).unwrap();
        std::fs::write(src.join("n").join("SKILL.md"), "---\nname: n\n---\nv2").unwrap();
        let second = import(&s, &json!({"from": "folder", "path": src.to_string_lossy()}), "t").unwrap();
        assert_ne!(first.path, second.path);
        assert!(PathBuf::from(first.path.clone().unwrap()).is_dir(), "the running agent's files stay");
        assert_eq!(remove(&s, "notes", "t").unwrap_err().code, "ADDON_IN_USE");
        // Once nothing runs, the next import keeps only the current version.
        s.set_state(&busy.id, "idle", None).unwrap();
        import(&s, &json!({"from": "folder", "path": src.to_string_lossy()}), "t").unwrap();
        assert!(!PathBuf::from(first.path.unwrap()).exists());
        remove(&s, "notes", "t").unwrap();
    }
}
