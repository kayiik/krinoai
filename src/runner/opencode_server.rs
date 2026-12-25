//! Bring-Your-Own OpenCode Server client (`opencode-server`).
//!
//! Krino never owns or spawns the user's `opencode serve` process. Instead it connects strictly
//! outbound over loopback `http://` or remote `https://`, working with ZERO inbound ports and
//! ZERO MCP callback required. Both server generations are supported, auto-detected at probe /
//! turn time (no user-facing version knob):
//! - v1: `GET /global/health`, `GET /config/providers`, `POST /session`,
//!   `POST /session/{id}/prompt_async`, `POST /session/{id}/abort`, `GET /event` (SSE)
//! - v2: `GET /api/info`, `GET /api/model`, `POST /api/session`,
//!   `POST /api/session/{id}/prompt`, `POST /api/session/{id}/interrupt`, `GET /api/event` (SSE)
//!
//! The configured URL is the server root (`https://host`, `http://127.0.0.1:4096`); a trailing
//! `/api` is accepted and normalized away, so users do not have to guess the suffix. Detection
//! never trusts a bare 200: v2's web UI serves its SPA shell (200 HTML) for unknown paths, so a
//! probe only counts as success when the body is JSON with the expected shape.
//!
//! Provider failure policy (#22): the configured model is never
//! silently swapped. Model selection (v2 session model switch) and
//! prompt submission retry only explicit transient provider answers
//! (rate limit / 502 / 503 / 504, plus transport errors on the
//! idempotent model switch), bounded to `PROVIDER_MAX_ATTEMPTS`
//! total attempts with the identical model every time. Permanent
//! answers (unavailable model, exhausted quota, auth) and uncertain
//! prompt submissions (transport timeout: the prompt may already
//! have been accepted, so re-sending could duplicate the turn) stop
//! immediately with an actionable error naming the model and the
//! choices. No fallback or paid model is ever tried.
use super::runtime::LiveControl;
#[cfg(test)]
use super::harness::ServerHarness;
use crate::{store::{RuntimeModel, RuntimeRow}, util::*};
use base64::Engine;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiVersion {
    V1,
    V2,
}

impl ApiVersion {
    pub fn label(self) -> &'static str {
        match self {
            ApiVersion::V1 => "v1",
            ApiVersion::V2 => "v2",
        }
    }
}

/// Normalize a configured server URL to the server root: trim whitespace and
/// trailing slashes, and strip one trailing `/api` segment (v2 users naturally
/// paste `https://host/api`; v1 users paste the root). Paths are then appended
/// per detected API version.
pub fn normalize_server_url(url: &str) -> String {
    let trimmed = url.trim().trim_end_matches('/');
    match trimmed.strip_suffix("/api") {
        Some(root) if root.contains("://") && root.len() > root.find("://").unwrap() + 3 => {
            root.trim_end_matches('/').to_owned()
        }
        _ => trimmed.to_owned(),
    }
}

#[derive(Clone, Debug)]
pub struct OpenCodeEndpoint {
    pub url: String,
    pub auth_header: Option<String>,
    pub default_workdir: Option<String>,
}

impl OpenCodeEndpoint {
    pub fn from_runtime(rt: &RuntimeRow) -> Result<Self> {
        let url = rt.config["url"]
            .as_str()
            .map(normalize_server_url)
            .filter(|u| crate::store::valid_server_url(u))
            .ok_or_else(|| bad(format!("Runtime \"{}\" has no valid server URL", rt.name)))?;
        let auth_kind = rt.config["auth_kind"].as_str().unwrap_or("none");
        let auth_header = match auth_kind {
            "none" | "" => None,
            "basic" => {
                let secret = resolve_runtime_secret(rt)?;
                let user = rt.config["username"].as_str().unwrap_or("opencode");
                let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{secret}"));
                Some(format!("Basic {encoded}"))
            }
            "bearer" => {
                let secret = resolve_runtime_secret(rt)?;
                Some(format!("Bearer {secret}"))
            }
            other => return Err(bad(format!("Unsupported auth kind {other}"))),
        };
        let default_workdir = rt.config["default_workdir"]
            .as_str()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        Ok(Self { url, auth_header, default_workdir })
    }

    #[cfg(test)]
    pub fn from_server_harness(server: &ServerHarness) -> Result<Self> {
        server.validate()?;
        let auth_header = if server.secret_env().is_some() {
            let password = crate::compat::env_var("OPENCODE_PASSWORD")
                .and_then(|s| s.into_string().ok())
                .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
                .ok_or_else(|| bad("KRINO_OPENCODE_PASSWORD is not set or invalid"))?;
            let user = server.username().unwrap_or("opencode");
            let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
            Some(format!("Basic {encoded}"))
        } else {
            None
        };
        Ok(Self {
            url: normalize_server_url(server.url()),
            auth_header,
            default_workdir: server.default_workdir().map(str::to_owned),
        })
    }
}

fn resolve_runtime_secret(rt: &RuntimeRow) -> Result<String> {
    if let Some(env_name) = rt.config["secret_env"].as_str().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(val) = std::env::var_os(env_name)
            .and_then(|s| s.into_string().ok())
            .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
        {
            return Ok(val);
        }
        if rt.config["secret"].as_str().is_none_or(str::is_empty) {
            return Err(bad(format!("Environment variable {env_name} is not set for runtime \"{}\"", rt.name)));
        }
    }
    rt.config["secret"]
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| bad(format!("No password/token configured for runtime \"{}\"", rt.name)))
}

pub struct OpenCodeServerControl {
    endpoint: OpenCodeEndpoint,
    version: ApiVersion,
    directory: Option<String>,
    external_session_id: Arc<Mutex<Option<String>>>,
    model: Option<String>,
    aborted: Arc<AtomicBool>,
}

impl LiveControl for OpenCodeServerControl {
    fn steer(&self, text: &str) -> Result<bool> {
        let Some(ext_id) = self.external_session_id.lock().unwrap().clone() else {
            return Ok(false);
        };
        send_prompt(&self.endpoint, self.version, &ext_id, self.directory.as_deref(), text, None, self.model.as_deref(), true)?;
        Ok(true)
    }

    fn abort(&self) -> Result<()> {
        self.aborted.store(true, Ordering::Release);
        if let Some(ext_id) = self.external_session_id.lock().unwrap().clone() {
            let path = match self.version {
                ApiVersion::V1 => format!("/session/{ext_id}/abort"),
                ApiVersion::V2 => format!("/api/session/{ext_id}/interrupt"),
            };
            post_json(&self.endpoint, &path, self.directory.as_deref(), &json!({}))?;
        }
        Ok(())
    }
}

pub struct ServerTurnRequest<'a> {
    pub endpoint: &'a OpenCodeEndpoint,
    pub krino_session: &'a str,
    pub run_id: i64,
    pub title: &'a str,
    pub directory: Option<&'a str>,
    pub system: Option<&'a str>,
    pub prompt: &'a str,
    pub model: Option<&'a str>,
    pub existing_external_id: Option<&'a str>,
}

#[allow(dead_code)]
#[derive(Debug)]
pub struct ServerTurnOutcome {
    pub external_session_id: String,
    pub final_text: String,
    pub diff_patch: Option<String>,
    pub exit_code: Option<i64>,
    pub aborted: bool,
    /// Terminal provider/stream error that ended the turn, if any.
    pub error: Option<String>,
    /// Exact provider attempts for prompt submission (first call
    /// included, <= PROVIDER_MAX_ATTEMPTS).
    pub provider_attempts: usize,
}

/// Host part of a URL (lowercased, brackets stripped), for proxy decisions.
fn url_host(url: &str) -> Option<String> {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        hostport.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

fn url_port(url: &str) -> Option<u16> {
    let after_scheme = url.split("://").nth(1).unwrap_or(url);
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let port = if hostport.starts_with('[') {
        hostport.split(']').nth(1)?.strip_prefix(':')?
    } else {
        hostport.rsplit(':').next().filter(|p| *p != hostport)?
    };
    port.parse().ok()
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// NO_PROXY matching: comma/space separated entries; `*` matches all, a
/// leading dot (or bare domain) matches the host and its subdomains, and an
/// entry may carry a `:port` that must also match.
fn no_proxy_matches(no_proxy: &str, host: &str, port: Option<u16>) -> bool {
    let host = host.to_ascii_lowercase();
    for raw in no_proxy.split([',', ' ', '\t']) {
        let entry = raw.trim().to_ascii_lowercase();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (entry_host, entry_port) = match entry.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.trim_matches(['[', ']']).to_owned(), p.parse::<u16>().ok())
            }
            _ => (entry.trim_matches(['[', ']']).to_owned(), None),
        };
        if let Some(ep) = entry_port {
            if port != Some(ep) {
                continue;
            }
        }
        let suffix = entry_host.strip_prefix('.').unwrap_or(&entry_host);
        if host == suffix || host.ends_with(&format!(".{suffix}")) {
            return true;
        }
    }
    false
}

/// Decide the proxy URL for a target from an environment lookup. Loopback and
/// NO_PROXY hosts bypass; otherwise the scheme-specific variable wins
/// (HTTPS_PROXY for https, HTTP_PROXY for http), falling back to ALL_PROXY.
/// Pure over `get_env` so it is unit-testable without touching process env.
fn proxy_url_for(target_url: &str, get_env: impl Fn(&str) -> Option<String>) -> Option<String> {
    let host = url_host(target_url)?;
    if is_loopback_host(&host) {
        return None;
    }
    let no_proxy = get_env("NO_PROXY").or_else(|| get_env("no_proxy")).unwrap_or_default();
    if no_proxy_matches(&no_proxy, &host, url_port(target_url)) {
        return None;
    }
    let scheme = target_url.split("://").next().unwrap_or("http").to_ascii_lowercase();
    let keys: &[&str] = if scheme == "https" {
        &["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]
    } else {
        &["HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]
    };
    keys.iter()
        .filter_map(|k| get_env(k))
        .map(|v| v.trim().to_owned())
        .find(|v| !v.is_empty())
}

fn agent_for(timeout: Option<Duration>, target_url: &str) -> ureq::Agent {
    // Env-proxy support: public endpoints honour HTTP(S)_PROXY / NO_PROXY
    // (some networks only allow egress through a proxy); loopback always
    // bypasses so a local `opencode serve` is never proxied. A connect
    // timeout bounds proxy/DNS/TLS setup so a dead proxy fails fast instead
    // of hanging for the whole global timeout, and HTTP error statuses are
    // returned (not raised) so callers can tell 401 (auth) from 404 (wrong
    // API version) from 200 HTML (SPA shell).
    let proxy = proxy_url_for(target_url, |k| std::env::var(k).ok())
        .and_then(|u| ureq::Proxy::new(&u).ok());
    ureq::Agent::config_builder()
        .proxy(proxy)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_connect(Some(Duration::from_secs(10)))
        .timeout_global(timeout)
        .build()
        .into()
}

fn build_url(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>) -> String {
    let base = endpoint.url.trim_end_matches('/');
    match directory.map(str::trim).filter(|d| !d.is_empty()) {
        Some(dir) => {
            let sep = if path.contains('?') { '&' } else { '?' };
            // v2 scope is a Location, sent deep-object style as
            // `location[directory]=<dir>` (OpenAPI `/api/model` parameter
            // `location`, proven in the 2026-12-11 dry run); v2 ignores the
            // v1 `?directory=` param. v1 paths keep `?directory=`.
            if path.starts_with("/api/") {
                format!("{base}{path}{sep}location[directory]={}", url_encode(dir))
            } else {
                format!("{base}{path}{sep}directory={}", url_encode(dir))
            }
        }
        None => format!("{base}{path}"),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'/' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

struct RawResponse {
    status: u16,
    content_type: String,
    body: String,
}

impl RawResponse {
    fn json(&self) -> Option<Value> {
        serde_json::from_str::<Value>(&self.body).ok()
    }
    fn is_json(&self) -> bool {
        self.content_type.contains("json") || self.json().is_some()
    }
}

/// One HTTP request returning status/body verbatim (error statuses included),
/// so version detection can distinguish 401 / 404 / 200-HTML.
fn request_raw(
    endpoint: &OpenCodeEndpoint,
    method: &str,
    path: &str,
    directory: Option<&str>,
    body: Option<&Value>,
) -> Result<RawResponse> {
    let timeout = if method == "GET" { 30 } else { 60 };
    let url = build_url(endpoint, path, directory);
    let agent = agent_for(Some(Duration::from_secs(timeout)), &url);
    // The directory header is a v1 mechanism; v2 scope travels in the
    // `location[directory]=` query param (see build_url).
    let dir_header = if path.starts_with("/api/") {
        None
    } else {
        directory.map(str::trim).filter(|d| !d.is_empty())
    };
    macro_rules! with_headers {
        ($req:expr) => {{
            let mut req = $req.header("Accept", "application/json");
            if let Some(auth) = &endpoint.auth_header {
                req = req.header("Authorization", auth);
            }
            if let Some(dir) = dir_header {
                req = req.header("x-opencode-directory", dir);
            }
            req
        }};
    }
    let mut resp = match (method, body) {
        ("POST", Some(b)) => with_headers!(agent.post(&url)).send_json(b),
        ("PUT", Some(b)) => with_headers!(agent.put(&url)).send_json(b),
        ("POST", None) => with_headers!(agent.post(&url)).send_empty(),
        ("PUT", None) => with_headers!(agent.put(&url)).send_empty(),
        _ => with_headers!(agent.get(&url)).call(),
    }
    .map_err(|e| bad(format!("OpenCode server {method} {path} failed: {e}")))?;
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let body = resp
        .body_mut()
        .with_config()
        .limit(10 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| bad(format!("Reading OpenCode server {method} {path} response failed: {e}")))?;
    Ok(RawResponse { status, content_type, body })
}

fn status_error(method: &str, path: &str, raw: &RawResponse) -> crate::util::Error {
    let detail = raw
        .json()
        .and_then(|v| {
            v["message"]
                .as_str()
                .or_else(|| v["error"]["message"].as_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| clip(raw.body.trim(), 200));
    if detail.is_empty() {
        bad(format!("OpenCode server {method} {path} returned HTTP {}", raw.status))
    } else {
        bad(format!("OpenCode server {method} {path} returned HTTP {}: {detail}", raw.status))
    }
}

fn post_json(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>, body: &Value) -> Result<Option<Value>> {
    let raw = request_raw(endpoint, "POST", path, directory, Some(body))?;
    if raw.status == 204 || raw.body.trim().is_empty() {
        if (200..300).contains(&raw.status) {
            return Ok(None);
        }
        return Err(status_error("POST", path, &raw));
    }
    if !(200..300).contains(&raw.status) {
        return Err(status_error("POST", path, &raw));
    }
    raw.json()
        .map(Some)
        .ok_or_else(|| bad(format!("OpenCode server POST {path} returned invalid JSON")))
}

/// Total provider attempts (first call included) for one model
/// selection or prompt submission (#22). Bounded, same model.
pub const PROVIDER_MAX_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProviderFailure {
    /// Explicit transient answer: the request was not accepted.
    Transient,
    /// Retrying the same model cannot succeed (unavailable model,
    /// exhausted quota, auth, other 4xx).
    Permanent,
    /// No explicit answer: a prompt may already have been accepted,
    /// so an automatic re-send could duplicate the turn.
    Uncertain,
}

fn classify_provider_failure(status: Option<u16>, detail: &str, idempotent: bool) -> ProviderFailure {
    let d = detail.to_ascii_lowercase();
    if ["quota", "usage limit", "billing", "insufficient",
        "model not found", "unknown model", "unavailable model",
        "model is unavailable", "no such model"]
        .iter().any(|needle| d.contains(needle)) {
        return ProviderFailure::Permanent;
    }
    match status {
        Some(429 | 502 | 503 | 504) => ProviderFailure::Transient,
        Some(_) => ProviderFailure::Permanent,
        None if idempotent => ProviderFailure::Transient,
        None => ProviderFailure::Uncertain,
    }
}

/// POST with the #22 provider policy. Returns the response and the
/// exact attempt count. Every attempt sends the identical body, so
/// the configured model in it (or selected by it) cannot drift.
fn post_json_provider(
    endpoint: &OpenCodeEndpoint,
    path: &str,
    directory: Option<&str>,
    body: &Value,
    model: Option<&str>,
    idempotent: bool,
) -> Result<(Option<Value>, usize)> {
    let model_label = model.map(str::trim).filter(|m| !m.is_empty())
        .unwrap_or("the configured model");
    let mut attempt = 0usize;
    loop {
        attempt += 1;
        let (failure, detail) = match request_raw(endpoint, "POST", path, directory, Some(body)) {
            Ok(raw) if (200..300).contains(&raw.status) => {
                let value = if raw.status == 204 || raw.body.trim().is_empty() {
                    None
                } else {
                    match raw.json() {
                        Some(v) => Some(v),
                        None => return Err(bad(format!(
                            "OpenCode server POST {path} returned invalid JSON"))),
                    }
                };
                return Ok((value, attempt));
            }
            Ok(raw) => {
                let err = status_error("POST", path, &raw);
                (classify_provider_failure(Some(raw.status), &err.message, idempotent),
                 err.message)
            }
            Err(e) => (classify_provider_failure(None, &e.message, idempotent), e.message),
        };
        match failure {
            ProviderFailure::Transient if attempt < PROVIDER_MAX_ATTEMPTS => {
                std::thread::sleep(Duration::from_millis(200 << (attempt - 1)));
            }
            ProviderFailure::Transient => return Err(bad(format!(
                "Provider still failing after {attempt} attempts for model {model_label} ({detail}). \
                 No other model was tried. Wait and resume, or explicitly choose another model."))),
            ProviderFailure::Permanent => return Err(bad(format!(
                "Provider cannot serve model {model_label} ({detail}). \
                 No other model was tried. Choose an available model or fix the provider, then resume."))),
            ProviderFailure::Uncertain => return Err(bad(format!(
                "Provider submission for model {model_label} is uncertain ({detail}); \
                 the prompt may already have been accepted, so it was not re-sent. \
                 Check the session, then resume explicitly. No other model was tried."))),
        }
    }
}

fn put_json(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>, body: &Value) -> Result<Option<Value>> {
    let raw = request_raw(endpoint, "PUT", path, directory, Some(body))?;
    if !(200..300).contains(&raw.status) {
        return Err(status_error("PUT", path, &raw));
    }
    Ok(raw.json())
}

fn get_json(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>) -> Result<Value> {
    let raw = request_raw(endpoint, "GET", path, directory, None)?;
    if !(200..300).contains(&raw.status) {
        return Err(status_error("GET", path, &raw));
    }
    raw.json()
        .ok_or_else(|| bad(format!("OpenCode server GET {path} returned invalid JSON")))
}

/// Auto-detect the server generation. v2 first (`GET /api/info` must return
/// JSON with a version; 401/403 means the v2 auth gate exists but credentials
/// were rejected — falling through to v1 would only produce SPA HTML or the
/// same auth failure, so report auth directly). A v1 server 404s `/api/info`,
/// then `GET /global/health` must return JSON with a `healthy` flag.
fn detect_version(endpoint: &OpenCodeEndpoint) -> Result<(ApiVersion, Value)> {
    let info = request_raw(endpoint, "GET", "/api/info", None, None)?;
    if info.status == 200 {
        if let Some(v) = info.json().filter(|v| v["version"].is_string()) {
            return Ok((ApiVersion::V2, v));
        }
    }
    if matches!(info.status, 401 | 403) {
        return Err(bad(format!(
            "OpenCode server rejected authentication (GET /api/info returned HTTP {}): check the username/password for this runtime",
            info.status
        )));
    }
    let health = request_raw(endpoint, "GET", "/global/health", None, None)?;
    if health.status == 200 {
        if let Some(v) = health.json().filter(|v| v["healthy"].is_boolean()) {
            return Ok((ApiVersion::V1, v));
        }
    }
    if matches!(health.status, 401 | 403) {
        return Err(bad(format!(
            "OpenCode server rejected authentication (GET /global/health returned HTTP {}): check the username/password for this runtime",
            health.status
        )));
    }
    Err(bad(format!(
        "Could not detect an OpenCode server at {}: GET /api/info returned HTTP {} ({}), GET /global/health returned HTTP {} ({})",
        endpoint.url,
        info.status,
        if info.is_json() { "JSON" } else { "non-JSON" },
        health.status,
        if health.is_json() { "JSON" } else { "non-JSON" },
    )))
}

fn model_is_free(id: &str, name: &str, def: &Value) -> bool {
    id.to_ascii_lowercase().contains("free")
        || name.to_ascii_lowercase().contains("free")
        || (def["cost"]["input"].as_f64() == Some(0.0) && def["cost"]["output"].as_f64() == Some(0.0))
}

fn discover_models_v1(endpoint: &OpenCodeEndpoint) -> Vec<RuntimeModel> {
    let mut models = Vec::new();
    if let Ok(cfg) = get_json(endpoint, "/config/providers", endpoint.default_workdir.as_deref()) {
        if let Some(providers) = cfg["providers"].as_array() {
            for p in providers {
                let pid = p["id"].as_str().unwrap_or("").trim();
                if pid.is_empty() {
                    continue;
                }
                if let Some(map) = p["models"].as_object() {
                    for (mid, def) in map {
                        let display = def["name"]
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or(mid)
                            .to_owned();
                        models.push(RuntimeModel {
                            id: format!("{pid}/{mid}"),
                            name: display.clone(),
                            provider: Some(pid.to_owned()),
                            free: model_is_free(mid, &display, def),
                        });
                    }
                }
            }
        }
    }
    models
}

/// Outcome of v2 model discovery. Empty-after-polling is distinct from a
/// discovery error: the catalog may genuinely have no models, or may still
/// be loading past the deadline — either way the probe must say so instead
/// of reporting a plain "0 models available" success.
enum ModelDiscovery {
    Models(Vec<RuntimeModel>),
    EmptyAfterPoll { attempts: usize, waited: Duration },
}

/// How long probe polls a cold v2 catalog, and how often. Dry run
/// 2026-12-11 (2.4.5 and 2.5.1): cold Location answered 0, 0, then 12 at
/// ~5s; a fresh location on a warm server populated ~2s later. 20s covers
/// a remote server through a proxy without hanging the probe forever.
const MODEL_POLL_DEADLINE: Duration = Duration::from_secs(20);
const MODEL_POLL_INTERVAL: Duration = Duration::from_secs(1);

fn parse_models_v2(payload: &Value) -> Result<Vec<RuntimeModel>> {
    let items = payload["data"].as_array().ok_or_else(|| {
        bad("OpenCode server model discovery failed: GET /api/model returned no data array")
    })?;
    let mut models = Vec::new();
    for item in items {
        let mid = item["id"]
            .as_str()
            .or_else(|| item["modelID"].as_str())
            .or_else(|| item["model"]["id"].as_str())
            .unwrap_or("")
            .trim();
        if mid.is_empty() {
            continue;
        }
        let pid = item["providerID"]
            .as_str()
            .or_else(|| item["providerId"].as_str())
            .or_else(|| item["provider"]["id"].as_str())
            .or_else(|| item["provider"].as_str())
            .unwrap_or("")
            .trim();
        // An id may already be provider-qualified ("opencode/big-pickle").
        let (full_id, provider) = if mid.contains('/') {
            (mid.to_owned(), Some(mid.split('/').next().unwrap_or("").to_owned()))
        } else if pid.is_empty() {
            (mid.to_owned(), None)
        } else {
            (format!("{pid}/{mid}"), Some(pid.to_owned()))
        };
        let display = item["name"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(mid)
            .to_owned();
        models.push(RuntimeModel {
            free: model_is_free(mid, &display, item),
            id: full_id,
            name: display,
            provider,
        });
    }
    if models.is_empty() && !items.is_empty() {
        return Err(bad(
            "OpenCode server model discovery failed: GET /api/model returned entries with no usable model id",
        ));
    }
    Ok(models)
}

/// v2 `GET /api/model` returns `{location, data: [Model.Info...]}`. The
/// catalog loads asynchronously per Location (plugins load in the
/// background; upstream changelog: one-shot clients should poll until the
/// entry appears, long-lived clients refresh on `model.updated`). Krino's
/// probe is one-shot, so poll until non-empty or the deadline, return as
/// soon as it populates, and surface request/parse failures as errors
/// instead of silently reporting 0 models. A known directory is passed as
/// `location[directory]=` (see build_url); no directory polls the server
/// default Location.
fn discover_models_v2(endpoint: &OpenCodeEndpoint, deadline: Duration, interval: Duration) -> Result<ModelDiscovery> {
    let started = std::time::Instant::now();
    let mut attempts = 0usize;
    loop {
        attempts += 1;
        let outcome = request_raw(endpoint, "GET", "/api/model", endpoint.default_workdir.as_deref(), None);
        // Retryable: catalog still loading (503, a declared /api/model
        // status), rate limited, or a transient transport failure after
        // /api/info already answered. Everything else surfaces at once.
        let retryable_error = match outcome {
            Ok(raw) if (200..300).contains(&raw.status) => {
                let payload = raw.json().ok_or_else(|| {
                    bad("OpenCode server model discovery failed: GET /api/model returned invalid JSON")
                })?;
                let models = parse_models_v2(&payload)?;
                if !models.is_empty() {
                    return Ok(ModelDiscovery::Models(models));
                }
                None
            }
            Ok(raw) if matches!(raw.status, 429 | 503) => Some(status_error("GET", "/api/model", &raw)),
            Ok(raw) => {
                let e = status_error("GET", "/api/model", &raw);
                return Err(bad(format!("OpenCode server model discovery failed: {}", e.message)));
            }
            Err(e) => Some(e),
        };
        let elapsed = started.elapsed();
        if elapsed >= deadline {
            return match retryable_error {
                Some(e) => Err(bad(format!(
                    "OpenCode server model discovery failed after polling for {}s ({attempts} attempts): {}",
                    deadline.as_secs(),
                    e.message
                ))),
                None => Ok(ModelDiscovery::EmptyAfterPoll { attempts, waited: elapsed }),
            };
        }
        std::thread::sleep(interval.min(deadline - elapsed));
    }
}

/// Probe the server (auto-detecting v1 vs v2) and fetch its live model catalog.
pub fn probe_and_discover(endpoint: &OpenCodeEndpoint) -> Result<(Value, Vec<RuntimeModel>)> {
    probe_and_discover_with_poll(endpoint, MODEL_POLL_DEADLINE, MODEL_POLL_INTERVAL)
}

fn probe_and_discover_with_poll(
    endpoint: &OpenCodeEndpoint,
    deadline: Duration,
    interval: Duration,
) -> Result<(Value, Vec<RuntimeModel>)> {
    let (version, info) = detect_version(endpoint)?;
    let server_version = info["version"].as_str().unwrap_or("unknown").to_owned();
    let healthy = match version {
        ApiVersion::V1 => info["healthy"].as_bool().unwrap_or(false),
        ApiVersion::V2 => true,
    };
    let (mut models, discovery, empty_poll) = match version {
        ApiVersion::V1 => (discover_models_v1(endpoint), "ok", None),
        ApiVersion::V2 => match discover_models_v2(endpoint, deadline, interval)? {
            ModelDiscovery::Models(models) => (models, "ok", None),
            ModelDiscovery::EmptyAfterPoll { attempts, waited } => {
                (Vec::new(), "empty_after_poll", Some((attempts, waited)))
            }
        },
    };
    models.sort_by(|a, b| b.free.cmp(&a.free).then_with(|| a.id.cmp(&b.id)));
    models.dedup_by(|a, b| a.id == b.id);
    let (ok, ready, note) = match empty_poll {
        Some((attempts, waited)) => (
            false,
            false,
            format!(
                "Connected (OpenCode {} {}, {}), but the model catalog was still empty after polling for {:.0}s ({attempts} attempts). It may still be loading, or no models are configured on the server.",
                version.label(),
                server_version,
                endpoint.url,
                waited.as_secs_f64()
            ),
        ),
        None => (
            healthy,
            healthy,
            format!(
                "Connected (OpenCode {} {}, {}), {} model{} available.",
                version.label(),
                server_version,
                endpoint.url,
                models.len(),
                if models.len() == 1 { "" } else { "s" }
            ),
        ),
    };
    Ok((
        json!({
            "ok": ok,
            "connected": true,
            "ready": ready,
            "version": server_version,
            "api_version": version.label(),
            "model_count": models.len(),
            "model_discovery": discovery,
            "note": note,
        }),
        models,
    ))
}

fn parse_model(model: Option<&str>) -> Option<Value> {
    let m = model?.trim();
    if m.is_empty() {
        return None;
    }
    if let Some((provider, id)) = m.split_once('/') {
        Some(json!({"providerID": provider, "modelID": id}))
    } else {
        Some(json!({"modelID": m}))
    }
}

fn send_prompt(
    endpoint: &OpenCodeEndpoint,
    version: ApiVersion,
    ext_id: &str,
    directory: Option<&str>,
    prompt: &str,
    system: Option<&str>,
    model: Option<&str>,
    steer: bool,
) -> Result<usize> {
    match version {
        ApiVersion::V1 => {
            let mut body = json!({
                "parts": [{"type": "text", "text": prompt}]
            });
            if let Some(sys) = system.map(str::trim).filter(|s| !s.is_empty()) {
                body["system"] = json!(sys);
            }
            if let Some(m) = parse_model(model) {
                body["model"] = m;
            }
            // Prefer prompt_async (returns 204 immediately while SSE
            // streams live). Fall back to /message only when the
            // async route itself is missing (404): a provider answer
            // (rate limit, quota, unavailable model) must not be
            // re-submitted through a second route (#22).
            match post_json_provider(
                endpoint, &format!("/session/{ext_id}/prompt_async"),
                directory, &body, model, false) {
                Ok((_, attempts)) => Ok(attempts),
                Err(e) if e.message.contains("returned HTTP 404")
                    && !e.message.to_ascii_lowercase().contains("model") => {
                    let (_, attempts) = post_json_provider(
                        endpoint, &format!("/session/{ext_id}/message"),
                        directory, &body, model, false)?;
                    Ok(attempts)
                }
                Err(e) => Err(e),
            }
        }
        ApiVersion::V2 => {
            // v2 prompt body is {text, delivery?, resume?} — no model/system
            // fields (model is switched on the session, system goes through
            // the instructions-entries API; both handled at turn start).
            let mut body = json!({ "text": prompt });
            if steer {
                body["delivery"] = json!("steer");
            }
            match post_json_provider(
                endpoint, &format!("/api/session/{ext_id}/prompt"),
                None, &body, model, false) {
                Ok((_, attempts)) => Ok(attempts),
                Err(e) if steer && (e.message.contains("returned HTTP 400")
                    || e.message.contains("returned HTTP 404")) => {
                    // Older 2.x may not know the steer delivery; a plain
                    // prompt still lands in the session inbox. Only a
                    // route/shape rejection falls back, never a
                    // provider failure (#22).
                    let (_, attempts) = post_json_provider(
                        endpoint, &format!("/api/session/{ext_id}/prompt"),
                        None, &json!({ "text": prompt }), model, false)?;
                    Ok(attempts)
                }
                Err(e) => Err(e),
            }
        }
    }
}

/// Fetch unified diff from the OpenCode server if any files changed.
/// v2 has no proven diff route, so a 404 there is an honest "no diff".
pub fn fetch_session_diff(endpoint: &OpenCodeEndpoint, ext_id: &str, directory: Option<&str>) -> Option<String> {
    fetch_session_diff_v(endpoint, ApiVersion::V1, ext_id, directory)
}

fn fetch_session_diff_v(
    endpoint: &OpenCodeEndpoint,
    version: ApiVersion,
    ext_id: &str,
    directory: Option<&str>,
) -> Option<String> {
    let path = match version {
        ApiVersion::V1 => format!("/session/{ext_id}/diff"),
        ApiVersion::V2 => format!("/api/session/{ext_id}/diff"),
    };
    let v = get_json(endpoint, &path, directory).ok()?;
    let v = v.get("data").cloned().unwrap_or(v);
    if let Some(s) = v.as_str() {
        return (!s.trim().is_empty()).then(|| s.to_owned());
    }
    if let Some(arr) = v.as_array() {
        let mut combined = String::new();
        for item in arr {
            let file = item["file"].as_str().unwrap_or("file");
            if let Some(diff) = item["diff"].as_str().or_else(|| item["patch"].as_str()) {
                combined.push_str(diff);
                if !diff.ends_with('\n') {
                    combined.push('\n');
                }
            } else if let (Some(before), Some(after)) = (item["before"].as_str(), item["after"].as_str()) {
                combined.push_str(&format!("--- a/{file}\n+++ b/{file}\n- {before}\n+ {after}\n"));
            }
        }
        return (!combined.trim().is_empty()).then_some(combined);
    }
    None
}

fn message_text(item: &Value) -> String {
    for key in ["parts", "content"] {
        if let Some(parts) = item[key].as_array() {
            let text = parts.iter()
                .filter(|part| part["type"].as_str().is_none_or(|t| t == "text"))
                .filter_map(|part| part["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.trim().is_empty() {
                return text;
            }
        }
    }
    item["text"].as_str().filter(|t| !t.trim().is_empty())
        .or_else(|| item["content"].as_str())
        .unwrap_or("").to_owned()
}

/// Check a file exists on the OpenCode server host (`GET
/// /file/content?path=`): 200 means it is there, 404 means it is
/// not. Any other outcome is an error, not a verdict (N2). The body
/// is never read — only the status matters here.
pub fn file_exists(endpoint: &OpenCodeEndpoint, path: &str, directory: Option<&str>) -> Result<bool> {
    let url = build_url(endpoint, &format!("/file/content?path={}", url_encode(path)), directory);
    let agent = agent_for(Some(Duration::from_secs(30)), &url);
    let mut req = agent.get(&url);
    if let Some(auth) = &endpoint.auth_header {
        req = req.header("Authorization", auth);
    }
    if let Some(dir) = directory.map(str::trim).filter(|d| !d.is_empty()) {
        req = req.header("x-opencode-directory", dir);
    }
    match req.call() {
        Ok(resp) => Ok(matches!(resp.status().as_u16(), 200..300)),
        Err(ureq::Error::StatusCode(code)) => {
            if code == 404 {
                Ok(false)
            } else {
                Err(bad(format!("OpenCode server GET /file/content returned HTTP {code}")))
            }
        }
        Err(e) => Err(bad(format!("OpenCode server GET /file/content failed: {e}"))),
    }
}

fn message_items(payload: &Value) -> Option<&Vec<Value>> {
    payload.as_array()
        .or_else(|| payload["data"].as_array())
        .or_else(|| payload["data"]["messages"].as_array())
        .or_else(|| payload["messages"].as_array())
}

/// Read the last user message ID before resuming V2. A successful empty
/// list is a known-empty session; a missing ID or failed read is unknown.
fn previous_v2_user_id(endpoint: &OpenCodeEndpoint, ext_id: &str) -> Option<String> {
    let response = get_json(endpoint,
        &format!("/api/session/{ext_id}/message?order=desc&type=user&limit=1"), None).ok()?;
    let messages = message_items(&response)?;
    messages.first().map_or(Some(String::new()), |message| {
        message["id"].as_str().map(str::to_owned)
    })
}

/// Fetch assistant text from the latest turn, never from before its user
/// message. V1's message list is chronological; V2 explicitly requests
/// newest-first and can have an assistant message for each model step.
fn fetch_last_assistant_text(
    endpoint: &OpenCodeEndpoint,
    version: ApiVersion,
    ext_id: &str,
    directory: Option<&str>,
    prompt: &str,
    resumed: bool,
    previous_user_id: Option<&str>,
) -> Option<String> {
    let (path, dir) = match version {
        ApiVersion::V1 => (format!("/session/{ext_id}/message"), directory),
        ApiVersion::V2 => (format!("/api/session/{ext_id}/message?order=desc"), None),
    };
    let payload = get_json(endpoint, &path, dir).ok()?;
    let items = message_items(&payload)?;
    // Both APIs are now traversed newest-first. A resumed turn must not
    // pick up an old assistant reply when the latest user has no reply.
    let mut descending = items.iter().collect::<Vec<_>>();
    if version == ApiVersion::V1 {
        descending.reverse();
    }
    let mut parts = Vec::new();
    let mut found_user = false;
    for item in descending {
        let role = item["info"]["role"].as_str()
            .or_else(|| item["role"].as_str())
            .or_else(|| item["type"].as_str())
            .unwrap_or("");
        if role == "user" {
            found_user = true;
            // An unexpected current prompt (or a concurrent steer) is
            // not proof that this stored answer belongs to our turn.
            if resumed && message_text(item).trim() != prompt.trim() {
                return None;
            }
            // Identical follow-up text may be sent more than once. Require
            // the stored V2 user ID to actually be new, not a stale copy
            // of the previous turn. When unavailable, keep the actual
            // current SSE evidence (rather than suspecting old output).
            if resumed && version == ApiVersion::V2
                && match (previous_user_id, item["id"].as_str()) {
                    (Some(previous), Some(current)) => previous == current,
                    _ => true,
                }
            {
                return None;
            }
            break;
        }
        if role == "assistant" {
            let text = message_text(item);
            if !text.trim().is_empty() {
                parts.push(text);
            }
        }
    }
    if parts.is_empty() || (resumed && !found_user) {
        return None;
    }
    if version == ApiVersion::V1 {
        return parts.into_iter().next();
    }
    parts.reverse();
    Some(parts.join("\n"))
}

/// Execute one turn against a user-owned OpenCode Server using outbound HTTP + SSE.
pub fn run_server_turn(
    req: ServerTurnRequest<'_>,
    on_handle: impl FnOnce(Arc<OpenCodeServerControl>),
    on_external_id: impl Fn(&str),
    mut sink: impl FnMut(Vec<Value>, Option<String>),
) -> Result<ServerTurnOutcome> {
    // 0. Detect the server generation (v1 vs v2) before anything else, so
    // steer/abort control also speaks the right API.
    let (version, _info) = detect_version(req.endpoint)?;
    let ext_slot = Arc::new(Mutex::new(req.existing_external_id.map(str::to_owned)));
    let aborted = Arc::new(AtomicBool::new(false));
    let control = Arc::new(OpenCodeServerControl {
        endpoint: req.endpoint.clone(),
        version,
        directory: req.directory.map(str::to_owned),
        external_session_id: ext_slot.clone(),
        model: req.model.map(str::to_owned),
        aborted: aborted.clone(),
    });
    on_handle(control);

    // 1. Create or reuse remote session.
    let ext_id = match req.existing_external_id {
        Some(existing) if !existing.is_empty() => existing.to_owned(),
        _ => match version {
            ApiVersion::V1 => {
                let created = post_json(req.endpoint, "/session", req.directory, &json!({"title": req.title}))?
                    .ok_or_else(|| bad("OpenCode server POST /session returned empty body"))?;
                created["id"]
                    .as_str()
                    .ok_or_else(|| bad("OpenCode server POST /session returned no session id"))?
                    .to_owned()
            }
            ApiVersion::V2 => {
                let mut body = json!({"title": req.title});
                if let Some(dir) = req.directory.map(str::trim).filter(|d| !d.is_empty()) {
                    body["location"] = json!({"directory": dir});
                }
                let created = post_json(req.endpoint, "/api/session", None, &body)?
                    .ok_or_else(|| bad("OpenCode server POST /api/session returned empty body"))?;
                created["data"]["id"]
                    .as_str()
                    .or_else(|| created["id"].as_str())
                    .ok_or_else(|| bad("OpenCode server POST /api/session returned no session id"))?
                    .to_owned()
            }
        },
    };

    // 1b. v2: model and system prompt are session-scoped, not prompt fields.
    let mut prompt_text = req.prompt.to_owned();
    if version == ApiVersion::V2 {
        if let Some(m) = req.model.map(str::trim).filter(|m| !m.is_empty()) {
            let model_ref = match m.split_once('/') {
                Some((provider, id)) => json!({"id": id, "providerID": provider}),
                None => json!({"id": m}),
            };
            // Never best-effort (#22): if the configured model cannot
            // be selected, proceeding would silently run the session
            // default (possibly a paid model). The switch is
            // idempotent, so transient answers retry bounded with
            // the identical model; permanent answers stop the turn
            // before any prompt is sent.
            post_json_provider(
                req.endpoint,
                &format!("/api/session/{ext_id}/model"),
                None,
                &json!({"model": model_ref}),
                Some(m),
                true,
            )?;
        }
        if let Some(sys) = req.system.map(str::trim).filter(|s| !s.is_empty()) {
            let attached = put_json(
                req.endpoint,
                &format!("/api/experimental/session/{ext_id}/instructions/entries/krino"),
                None,
                &json!({"value": sys}),
            )
            .is_ok();
            if !attached {
                prompt_text = format!("{sys}\n\n{prompt_text}");
            }
        }
    }
    *ext_slot.lock().unwrap() = Some(ext_id.clone());
    on_external_id(&ext_id);

    sink(
        vec![json!({
            "type": "RUN_STARTED",
            "threadId": req.krino_session,
            "runId": req.run_id.to_string(),
            "resumed": req.existing_external_id.is_some(),
            "cwd": req.directory.unwrap_or(""),
        })],
        Some("Connected to OpenCode server".into()),
    );

    // 2. Open SSE stream BEFORE sending the prompt so we never miss early chunks.
    let sse_path = match version {
        ApiVersion::V1 => "/event",
        ApiVersion::V2 => "/api/event",
    };
    let sse_url = build_url(req.endpoint, sse_path, if version == ApiVersion::V1 { req.directory } else { None });
    let sse_agent = agent_for(None, &sse_url);
    let mut sse_req = sse_agent.get(&sse_url).header("Accept", "text/event-stream");
    if let Some(auth) = &req.endpoint.auth_header {
        sse_req = sse_req.header("Authorization", auth);
    }
    if version == ApiVersion::V1 {
        if let Some(dir) = req.directory.map(str::trim).filter(|d| !d.is_empty()) {
            sse_req = sse_req.header("x-opencode-directory", dir);
        }
    }
    let mut sse_resp = sse_req
        .call()
        .map_err(|e| bad(format!("Could not subscribe to OpenCode {sse_path} SSE stream: {e}")))?;
    if !(200..300).contains(&sse_resp.status().as_u16()) {
        return Err(bad(format!(
            "Could not subscribe to OpenCode {sse_path} SSE stream: HTTP {}",
            sse_resp.status().as_u16()
        )));
    }

    // 3. Fire the prompt asynchronously. For a resumed V2 session,
    // remember the previous native user ID to fence stored output.
    let previous_user_id = if version == ApiVersion::V2 && req.existing_external_id.is_some() {
        previous_v2_user_id(req.endpoint, &ext_id)
    } else { None };
    let provider_attempts = send_prompt(req.endpoint, version, &ext_id, req.directory, &prompt_text, req.system, req.model, false)?;

    // 4. Stream SSE until session.idle / session.error / abort / EOF.
    let msg_id = new_uuid();
    let mut text_started = false;
    let mut final_text = String::new();
    let mut run_error: Option<String> = None;
    let mut saw_terminal = false;
    let mut event_name = String::new();
    let mut data_buf = String::new();
    let mut message_roles: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut started_tools: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut ended_tools: std::collections::HashSet<String> = std::collections::HashSet::new();

    let reader = BufReader::new(sse_resp.body_mut().as_reader());
    for line in reader.lines() {
        if aborted.load(Ordering::Acquire) {
            break;
        }
        let Ok(line) = line else { break };
        if line.is_empty() {
            if !data_buf.is_empty() {
                if let Ok(payload) = serde_json::from_str::<Value>(&data_buf) {
                    let kind = payload["type"]
                        .as_str()
                        .or_else(|| (!event_name.is_empty()).then_some(event_name.as_str()))
                        .unwrap_or("");
                    // v1: {type, properties}; v2: {id, type, data}.
                    let props = payload
                        .get("properties")
                        .or_else(|| payload.get("data"))
                        .unwrap_or(&payload);
                    let sid = props["sessionID"]
                        .as_str()
                        .or_else(|| props["sessionId"].as_str())
                        .or_else(|| props["part"]["sessionID"].as_str())
                        .or_else(|| props["info"]["sessionID"].as_str());
                    if sid.is_none() || sid == Some(ext_id.as_str()) {
                        match kind {
                            "message.updated" => {
                                if let (Some(mid), Some(role)) = (props["info"]["id"].as_str(), props["info"]["role"].as_str()) {
                                    message_roles.insert(mid.to_owned(), role.to_owned());
                                }
                            }
                            "message.part.updated" => {
                                let part = &props["part"];
                                let part_msg = part["messageID"].as_str().unwrap_or("");
                                if message_roles.get(part_msg).is_some_and(|r| r == "user") {
                                    // Never treat echoed user prompt parts as assistant output.
                                } else {
                                    match part["type"].as_str().unwrap_or("") {
                                        "text" => {
                                            let delta = props["delta"]
                                                .as_str()
                                                .or_else(|| part["text"].as_str())
                                                .unwrap_or("");
                                            if !delta.is_empty() && (message_roles.get(part_msg).is_none_or(|r| r == "assistant")) {
                                                if !text_started {
                                                    text_started = true;
                                                    sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"})], None);
                                                }
                                                if props["delta"].is_string() {
                                                    final_text.push_str(delta);
                                                    sink(
                                                        vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(delta, 20_000)})],
                                                        Some(first_line(delta, 200)),
                                                    );
                                                } else if delta.len() > final_text.len() && delta.starts_with(&final_text) {
                                                    let diff = &delta[final_text.len()..];
                                                    final_text.push_str(diff);
                                                    sink(
                                                        vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(diff, 20_000)})],
                                                        Some(first_line(diff, 200)),
                                                    );
                                                }
                                            }
                                        }
                                        "tool" => {
                                            let call_id = part["callID"].as_str().or_else(|| part["id"].as_str()).unwrap_or("tool").to_owned();
                                            let tool_name = part["tool"].as_str().unwrap_or("tool").to_owned();
                                            let status = part["state"]["status"].as_str().unwrap_or("");
                                            if status == "running" && started_tools.insert(call_id.clone()) {
                                                sink(
                                                    vec![
                                                        json!({"type": "TOOL_CALL_START", "toolCallId": call_id, "toolCallName": tool_name, "title": tool_name}),
                                                        json!({"type": "TOOL_CALL_ARGS", "toolCallId": call_id, "delta": clip(&part["state"]["input"].to_string(), 2000)}),
                                                    ],
                                                    Some(format!("Running {tool_name}")),
                                                );
                                            } else if matches!(status, "completed" | "error") && ended_tools.insert(call_id.clone()) {
                                                if started_tools.insert(call_id.clone()) {
                                                    sink(
                                                        vec![
                                                            json!({"type": "TOOL_CALL_START", "toolCallId": call_id, "toolCallName": tool_name, "title": tool_name}),
                                                            json!({"type": "TOOL_CALL_ARGS", "toolCallId": call_id, "delta": clip(&part["state"]["input"].to_string(), 2000)}),
                                                        ],
                                                        Some(format!("Running {tool_name}")),
                                                    );
                                                }
                                                let out = part["state"]["output"]
                                                    .as_str()
                                                    .or_else(|| part["state"]["error"].as_str())
                                                    .unwrap_or("");
                                                sink(
                                                    vec![
                                                        json!({"type": "TOOL_CALL_END", "toolCallId": call_id}),
                                                        json!({"type": "TOOL_CALL_RESULT", "toolCallId": call_id, "content": clip(out, 8000), "success": status == "completed"}),
                                                    ],
                                                    None,
                                                );
                                            }
                                        }
                                        _ => {}
                                    }
                                }
                            }
                            "session.text.delta" => {
                                let delta = props["delta"]
                                    .as_str()
                                    .or_else(|| props["text"].as_str())
                                    .or_else(|| props["part"]["text"].as_str())
                                    .or_else(|| props["content"].as_str())
                                    .unwrap_or("");
                                if !delta.is_empty() {
                                    if !text_started {
                                        text_started = true;
                                        sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"})], None);
                                    }
                                    final_text.push_str(delta);
                                    sink(
                                        vec![json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(delta, 20_000)})],
                                        Some(first_line(delta, 200)),
                                    );
                                }
                            }
                            "session.tool.called" => {
                                let call_id = props["callID"]
                                    .as_str()
                                    .or_else(|| props["toolCallId"].as_str())
                                    .or_else(|| props["id"].as_str())
                                    .unwrap_or("tool")
                                    .to_owned();
                                let tool_name = props["tool"]
                                    .as_str()
                                    .or_else(|| props["name"].as_str())
                                    .unwrap_or("tool")
                                    .to_owned();
                                if started_tools.insert(call_id.clone()) {
                                    sink(
                                        vec![
                                            json!({"type": "TOOL_CALL_START", "toolCallId": call_id, "toolCallName": tool_name, "title": tool_name}),
                                            json!({"type": "TOOL_CALL_ARGS", "toolCallId": call_id, "delta": clip(&props["input"].to_string(), 2000)}),
                                        ],
                                        Some(format!("Running {tool_name}")),
                                    );
                                }
                            }
                            "session.tool.success" | "session.tool.failed" | "tool.failed" => {
                                let call_id = props["callID"]
                                    .as_str()
                                    .or_else(|| props["toolCallId"].as_str())
                                    .or_else(|| props["id"].as_str())
                                    .unwrap_or("tool")
                                    .to_owned();
                                if ended_tools.insert(call_id.clone()) {
                                    if started_tools.insert(call_id.clone()) {
                                        let tool_name = props["tool"].as_str().or_else(|| props["name"].as_str()).unwrap_or("tool").to_owned();
                                        sink(
                                            vec![json!({"type": "TOOL_CALL_START", "toolCallId": call_id, "toolCallName": tool_name, "title": tool_name})],
                                            None,
                                        );
                                    }
                                    let out = props["output"]
                                        .as_str()
                                        .or_else(|| props["result"].as_str())
                                        .or_else(|| props["error"]["message"].as_str())
                                        .or_else(|| props["error"].as_str())
                                        .unwrap_or("");
                                    sink(
                                        vec![
                                            json!({"type": "TOOL_CALL_END", "toolCallId": call_id}),
                                            json!({"type": "TOOL_CALL_RESULT", "toolCallId": call_id, "content": clip(out, 8000), "success": kind == "session.tool.success"}),
                                        ],
                                        None,
                                    );
                                }
                            }
                            "session.execution.succeeded" => { saw_terminal = true; break; }
                            "session.execution.failed" | "session.step.failed" | "step.failed" => {
                                saw_terminal = true;
                                run_error = Some(
                                    props["error"]["message"]
                                        .as_str()
                                        .or_else(|| props["error"]["data"]["message"].as_str())
                                        .or_else(|| props["message"].as_str())
                                        .unwrap_or("OpenCode server reported an execution failure")
                                        .to_owned(),
                                );
                                break;
                            }
                            "session.status" if props["status"]["type"].as_str() == Some("idle") => {
                                saw_terminal = true;
                                break;
                            }
                            "session.status" if props["status"]["type"].as_str() == Some("error") => {
                                saw_terminal = true;
                                run_error = Some(
                                    props["status"]["message"]
                                        .as_str()
                                        .or_else(|| props["message"].as_str())
                                        .unwrap_or("OpenCode server reported a session error")
                                        .to_owned(),
                                );
                                break;
                            }
                            "session.idle" => { saw_terminal = true; break; }
                            "session.error" => {
                                saw_terminal = true;
                                run_error = Some(
                                    props["error"]["data"]["message"]
                                        .as_str()
                                        .or_else(|| props["error"]["message"].as_str())
                                        .or_else(|| props["message"].as_str())
                                        .unwrap_or("OpenCode server reported a session error")
                                        .to_owned(),
                                );
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
            event_name.clear();
            data_buf.clear();
            continue;
        }
        if let Some(ev) = line.strip_prefix("event:") {
            event_name = ev.trim().to_owned();
        } else if let Some(d) = line.strip_prefix("data:") {
            if !data_buf.is_empty() {
                data_buf.push('\n');
            }
            data_buf.push_str(d.trim());
        }
    }

    if text_started {
        sink(vec![json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], None);
    }

    let was_aborted = aborted.load(Ordering::Acquire);
    // A stream that just ends — no session.idle, no session.error —
    // is a dead provider stream, not a finished turn. Reporting it
    // as success left the session displaying as done/running with
    // nothing to show for it; surface it as a failure instead.
    if run_error.is_none() && !was_aborted && !saw_terminal {
        run_error = Some("OpenCode server stream ended before the session went idle".into());
    }
    if run_error.is_none() && !was_aborted {
        if let Some(fetched) = fetch_last_assistant_text(
            req.endpoint, version, &ext_id, req.directory, &prompt_text,
            req.existing_external_id.is_some(), previous_user_id.as_deref(),
        ) {
            if !text_started {
                sink(vec![json!({"type": "TEXT_MESSAGE_START", "messageId": msg_id, "role": "assistant"}),
                    json!({"type": "TEXT_MESSAGE_CONTENT", "messageId": msg_id, "delta": clip(&fetched, 20_000)}),
                    json!({"type": "TEXT_MESSAGE_END", "messageId": msg_id})], Some(first_line(&fetched, 200)));
            }
            // V2's current execution stream may contain the complete
            // reply while the message projection only has one fragment.
            // Never shrink/replace that known-current text with a partial
            // or stale stored answer. V1 retains its final-message path.
            if version == ApiVersion::V1 || final_text.trim().is_empty()
                || fetched.contains(final_text.trim())
            {
                final_text = fetched;
            }
        }
    }
    let diff_patch = if run_error.is_none() && !was_aborted {
        fetch_session_diff_v(req.endpoint, version, &ext_id, req.directory)
    } else {
        None
    };

    if let Some(err) = run_error {
        // In-stream provider failure (#22): the prompt was already
        // accepted, so no automatic re-send (it could duplicate
        // tool side effects) and no model swap. Terminal, with the
        // configured model and the operator's choices named.
        let model_label = req.model.map(str::trim).filter(|m| !m.is_empty())
            .unwrap_or("the configured model");
        let err = format!(
            "{err} (model {model_label}; no other model was tried and the prompt was not re-sent. \
             Fix the provider or explicitly choose another model, then resume.)");
        sink(vec![json!({"type": "RUN_ERROR", "message": err})], Some("Failed".into()));
        return Ok(ServerTurnOutcome {
            external_session_id: ext_id,
            final_text,
            diff_patch,
            exit_code: Some(1),
            aborted: was_aborted,
            error: Some(err),
            provider_attempts,
        });
    }

    sink(
        vec![json!({"type": "RUN_FINISHED", "threadId": req.krino_session, "runId": req.run_id.to_string(), "result": {"exitCode": 0}})],
        Some("Finished".into()),
    );
    Ok(ServerTurnOutcome {
        external_session_id: ext_id,
        final_text,
        diff_patch,
        exit_code: Some(0),
        aborted: was_aborted,
        error: None,
        provider_attempts,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::TcpListener,
    };

    /// Deterministic mock OpenCode server: serves `count` requests, routing on
    /// the request line via `handler(first_line, full_request) ->
    /// (status, content_type, body)`, and records every request.
    fn mock_server<F>(
        count: usize,
        mut handler: F,
    ) -> (u16, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>)
    where
        F: FnMut(&str, &str) -> (u16, &'static str, String) + Send + 'static,
    {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let handle = std::thread::spawn(move || {
            for _ in 0..count {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                let mut headers = String::new();
                let mut content_len: usize = 0;
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                        break;
                    }
                    if let Some((k, v)) = hline.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("content-length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                    headers.push_str(&hline);
                }
                let mut body = vec![0u8; content_len];
                if content_len > 0 {
                    let _ = reader.read_exact(&mut body);
                }
                let full = format!("{first}{headers}\r\n{}", String::from_utf8_lossy(&body));
                seen2.lock().unwrap().push(full.clone());
                let (status, ct, resp_body) = handler(first.trim(), &full);
                let reason = match status {
                    200 => "OK",
                    204 => "No Content",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    _ => "Status",
                };
                if status == 204 {
                    let _ = write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                } else {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                        resp_body.len()
                    );
                }
                let _ = stream.flush();
            }
        });
        (port, seen, handle)
    }

    fn endpoint(port: u16) -> OpenCodeEndpoint {
        OpenCodeEndpoint {
            url: format!("http://127.0.0.1:{port}"),
            auth_header: None,
            default_workdir: None,
        }
    }

    #[test]
    fn normalize_server_url_strips_api_suffix_and_slashes() {
        assert_eq!(normalize_server_url("https://oc8.xibox.dev/api"), "https://oc8.xibox.dev");
        assert_eq!(normalize_server_url("https://oc8.xibox.dev/api/"), "https://oc8.xibox.dev");
        assert_eq!(normalize_server_url("https://oc8.xibox.dev/"), "https://oc8.xibox.dev");
        assert_eq!(normalize_server_url("http://127.0.0.1:4096"), "http://127.0.0.1:4096");
        assert_eq!(normalize_server_url(" http://127.0.0.1:4096/api "), "http://127.0.0.1:4096");
        assert_eq!(normalize_server_url("https://host/prefix/api"), "https://host/prefix");
    }

    #[test]
    fn proxy_selection_bypasses_loopback_and_no_proxy_and_picks_scheme_var() {
        let env = |pairs: &[(&str, &str)]| {
            let map: std::collections::HashMap<String, String> =
                pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            move |k: &str| map.get(k).cloned()
        };
        let all = env(&[
            ("HTTPS_PROXY", "http://proxy:3128"),
            ("HTTP_PROXY", "http://proxy:8080"),
            ("ALL_PROXY", "http://proxy:1080"),
            ("NO_PROXY", "localhost,.internal.example,db.example:5432"),
        ]);
        // Loopback always bypasses, even with proxy env set.
        assert_eq!(proxy_url_for("http://127.0.0.1:4096", &all), None);
        assert_eq!(proxy_url_for("http://localhost:4096", &all), None);
        assert_eq!(proxy_url_for("http://[::1]:4096", &all), None);
        // Scheme-specific variable wins.
        assert_eq!(proxy_url_for("https://oc8.xibox.dev/api/info", &all).as_deref(), Some("http://proxy:3128"));
        assert_eq!(proxy_url_for("http://example.com", &all).as_deref(), Some("http://proxy:8080"));
        // NO_PROXY suffix and host:port matching.
        assert_eq!(proxy_url_for("https://api.internal.example", &all), None);
        assert_eq!(proxy_url_for("https://db.example:5432", &all), None);
        assert!(proxy_url_for("https://db.example:9999", &all).is_some());
        // ALL_PROXY fallback; empty values ignored; no env -> no proxy.
        let only_all = env(&[("ALL_PROXY", "http://proxy:1080"), ("HTTPS_PROXY", "  ")]);
        assert_eq!(proxy_url_for("https://example.com", &only_all).as_deref(), Some("http://proxy:1080"));
        assert_eq!(proxy_url_for("https://example.com", env(&[])), None);
        assert_eq!(proxy_url_for("https://example.com", env(&[("NO_PROXY", "*"), ("HTTPS_PROXY", "http://p:1")])), None);
    }

    #[test]
    fn opencode_server_streams_sse_and_pulls_diff_outbound_without_mcp() {
        let (port, _seen, handle) = mock_server(7, |first, _| {
            if first.starts_with("GET /api/info") {
                (404, "application/json", "{}".into())
            } else if first.starts_with("GET /global/health") {
                (200, "application/json", r#"{"healthy":true,"version":"1.19.6"}"#.into())
            } else if first.starts_with("POST /session ") || first.starts_with("POST /session?") {
                (200, "application/json", r#"{"id":"ses_remote_42"}"#.into())
            } else if first.starts_with("GET /event") {
                let sse = concat!(
                    "data: {\"type\":\"server.connected\",\"properties\":{}}\n\n",
                    "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"part\":{\"type\":\"tool\",\"callID\":\"t1\",\"tool\":\"edit\",\"state\":{\"status\":\"running\",\"input\":{\"path\":\"main.rs\"}}}}}\n\n",
                    "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"part\":{\"type\":\"tool\",\"callID\":\"t1\",\"tool\":\"edit\",\"state\":{\"status\":\"completed\",\"output\":\"edited\"}}}}\n\n",
                    "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"delta\":\"Fixed bug cleanly.\",\"part\":{\"type\":\"text\",\"text\":\"Fixed bug cleanly.\"}}}\n\n",
                    "data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_remote_42\"}}\n\n"
                );
                (200, "text/event-stream", sse.into())
            } else if first.contains("/prompt_async") {
                (204, "application/json", String::new())
            } else if first.starts_with("GET /session/ses_remote_42/message") {
                (200, "application/json", r#"[{"info":{"id":"m1","role":"user"},"parts":[{"type":"text","text":"Fix main.rs"}]},{"info":{"id":"m2","role":"assistant"},"parts":[{"type":"text","text":"Fixed bug cleanly."}]}]"#.into())
            } else if first.contains("/diff") {
                (200, "application/json", r#"[{"file":"main.rs","diff":"--- a/main.rs\n+++ b/main.rs\n+fixed\n"}]"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });

        let server = ServerHarness::from_parts("opencode-server-v1", &format!("http://127.0.0.1:{port}"), None, None, Some("/remote/repo"));
        let endpoint = OpenCodeEndpoint::from_server_harness(&server).unwrap();
        let mut events = Vec::new();
        let outcome = run_server_turn(
            ServerTurnRequest {
                endpoint: &endpoint,
                krino_session: "s-srv",
                run_id: 9,
                title: "Fix bug",
                directory: Some("/remote/repo"),
                system: Some("Be concise"),
                prompt: "Fix main.rs",
                model: Some("anthropic/claude-sonnet-4-5"),
                existing_external_id: None,
            },
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        let _ = handle.join();

        assert_eq!(outcome.external_session_id, "ses_remote_42");
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.final_text, "Fixed bug cleanly.");
        assert!(outcome.diff_patch.as_deref().unwrap_or("").contains("+fixed"));
        assert!(events.iter().any(|e| e["type"] == "TOOL_CALL_START"));
        assert!(events.iter().any(|e| e["type"] == "TEXT_MESSAGE_CONTENT" && e["delta"] == "Fixed bug cleanly."));
        assert!(events.iter().any(|e| e["type"] == "RUN_FINISHED"));
    }

    #[test]
    fn opencode_server_session_error_and_eof_without_idle_fail_the_turn() {
        // N4: a provider error delivered as session.error, and a
        // stream that just ends with no idle/error, must both fail
        // the turn with the provider's message — never report success
        // (or leave the session running) on a dead stream.
        for (sse, needle) in [
            (
                concat!(
                    "data: {\"type\":\"session.error\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"error\":{\"message\":\"AI_APICallError: Free usage limit reached\"}}}\n\n",
                ),
                "Free usage limit reached",
            ),
            (
                concat!(
                    "data: {\"type\":\"message.part.updated\",\"properties\":{\"sessionID\":\"ses_remote_42\",\"part\":{\"type\":\"text\",\"text\":\"half an answer\"}}}\n\n",
                ),
                "stream ended before the session went idle",
            ),
        ] {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let sse_owned = sse.to_owned();
            let handle = std::thread::spawn(move || {
                for _ in 0..5 {
                    let Ok((mut stream, _)) = listener.accept() else { break };
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    let _ = reader.read_line(&mut first);
                    let mut content_len: usize = 0;
                    loop {
                        let mut hline = String::new();
                        if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                            break;
                        }
                        if let Some((k, v)) = hline.split_once(':') {
                            if k.trim().eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if content_len > 0 {
                        let mut discard = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut discard);
                    }
                    if first.starts_with("GET /api/info") {
                        let _ = write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    } else if first.starts_with("GET /global/health") {
                        let body = r#"{"healthy":true,"version":"1.0.0"}"#;
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    } else                     if first.starts_with("POST /session ") || first.starts_with("POST /session?") {
                        let body = r#"{"id":"ses_remote_42"}"#;
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                    } else if first.starts_with("GET /event") {
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse_owned}");
                    } else if first.contains("/prompt_async") {
                        let _ = write!(stream, "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n");
                    }
                    let _ = stream.flush();
                }
            });
            let server = ServerHarness::from_parts("opencode-server-v1", &format!("http://127.0.0.1:{port}"), None, None, Some("/remote/repo"));
            let endpoint = OpenCodeEndpoint::from_server_harness(&server).unwrap();
            let mut events = Vec::new();
            let outcome = run_server_turn(
                ServerTurnRequest {
                    endpoint: &endpoint,
                    krino_session: "s-srv",
                    run_id: 9,
                    title: "Fix bug",
                    directory: Some("/remote/repo"),
                    system: None,
                    prompt: "Fix main.rs",
                    model: None,
                    existing_external_id: None,
                },
                |_| {},
                |_| {},
                |ev, _| events.extend(ev),
            )
            .unwrap();
            let _ = handle.join();
            assert_eq!(outcome.exit_code, Some(1), "sse was: {sse}");
            assert!(outcome.error.as_deref().unwrap_or("").contains(needle), "error: {:?} (sse: {sse})", outcome.error);
            assert!(events.iter().any(|e| e["type"] == "RUN_ERROR" && e["message"].as_str().unwrap_or("").contains(needle)), "events: {events:?}");
            assert!(!events.iter().any(|e| e["type"] == "RUN_FINISHED"));
        }
    }

    #[test]
    fn opencode_server_file_exists_distinguishes_present_from_missing() {
        // N2: the server-side deliverable check reads status only —
        // 200 means the file is there, 404 means it is not.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            for _ in 0..2 {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                let _ = reader.read_line(&mut first);
                loop {
                    let mut hline = String::new();
                    if reader.read_line(&mut hline).unwrap_or(0) == 0 || hline.trim().is_empty() {
                        break;
                    }
                }
                if first.contains("path=present.txt") {
                    let body = r#"{"type":"text","content":"hello"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else if first.contains("path=missing.txt") {
                    let body = r#"{"error":"not found"}"#;
                    let _ = write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else {
                    let _ = write!(stream, "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                }
                let _ = stream.flush();
            }
        });
        let server = ServerHarness::from_parts("opencode-server-v1", &format!("http://127.0.0.1:{port}"), None, None, None);
        let endpoint = OpenCodeEndpoint::from_server_harness(&server).unwrap();
        assert!(file_exists(&endpoint, "present.txt", None).unwrap());
        assert!(!file_exists(&endpoint, "missing.txt", None).unwrap());
        let _ = handle.join();
    }

    #[test]
    fn probe_and_discover_fetches_health_and_live_models_with_bearer_auth() {
        let (port, seen, handle) = mock_server(3, |first, _| {
            if first.starts_with("GET /api/info") {
                (404, "application/json", "{}".into())
            } else if first.starts_with("GET /global/health") {
                (200, "application/json", r#"{"healthy":true,"version":"1.19.6"}"#.into())
            } else if first.starts_with("GET /config/providers") {
                (200, "application/json", r#"{"providers":[{"id":"opencode","models":{"big-pickle":{"name":"Big Pickle","cost":{"input":0,"output":0}},"pro-model":{"name":"Pro Model","cost":{"input":3,"output":15}}}}]}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let ep = OpenCodeEndpoint {
            url: format!("http://127.0.0.1:{port}"),
            auth_header: Some("Bearer tok-xyz".into()),
            default_workdir: Some("/workspace".into()),
        };
        let (probe, models) = probe_and_discover(&ep).unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["version"], "1.19.6");
        assert_eq!(probe["api_version"], "v1");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "opencode/big-pickle");
        assert!(models[0].free);
        assert_eq!(models[1].id, "opencode/pro-model");
        assert!(!models[1].free);
        let _ = handle.join();
        assert!(seen.lock().unwrap().iter().all(|r| r.to_ascii_lowercase().contains("authorization: bearer tok-xyz")));
    }

    #[test]
    fn probe_v2_discovers_models_and_accepts_api_suffixed_base_url() {
        let (port, _seen, handle) = mock_server(2, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5","urls":["https://oc8.xibox.dev"]}"#.into())
            } else if first.starts_with("GET /api/model") {
                (200, "application/json", r#"{"location":{"directory":"/workspace"},"data":[{"id":"big-pickle","providerID":"opencode","name":"Big Pickle","cost":{"input":0,"output":0}},{"id":"pro-model","providerID":"acme","name":"Pro Model","cost":{"input":3,"output":15}}]}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        // User pasted the /api-suffixed URL; normalization must handle it.
        let ep = OpenCodeEndpoint {
            url: normalize_server_url(&format!("http://127.0.0.1:{port}/api")),
            auth_header: Some("Basic dXNlcjpwYXNz".into()),
            default_workdir: None,
        };
        let (probe, models) = probe_and_discover(&ep).unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["version"], "2.4.5");
        assert_eq!(probe["api_version"], "v2");
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "opencode/big-pickle");
        assert_eq!(models[1].id, "acme/pro-model");
        let _ = handle.join();
    }

    #[test]
    fn probe_v2_polls_model_catalog_until_it_populates() {
        // Dry run 2026-12-11 (2.4.5 + 2.5.1): cold Location answers
        // GET /api/model 200 count 0, 0, then 12 as plugins load async.
        // Krino is a one-shot client, so probe must poll, not single-shot.
        let mut model_calls = 0usize;
        let (port, seen, handle) = mock_server(4, move |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("GET /api/model") {
                model_calls += 1;
                if model_calls < 3 {
                    (200, "application/json", r#"{"location":{"directory":"/remote/repo dir"},"data":[]}"#.into())
                } else {
                    let items: Vec<String> = (0..12)
                        .map(|i| format!(r#"{{"id":"model-{i}","providerID":"opencode","name":"Model {i}","cost":{{"input":0,"output":0}}}}"#))
                        .collect();
                    (200, "application/json", format!(r#"{{"location":{{"directory":"/remote/repo dir"}},"data":[{}]}}"#, items.join(",")))
                }
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let ep = OpenCodeEndpoint {
            url: format!("http://127.0.0.1:{port}"),
            auth_header: None,
            default_workdir: Some("/remote/repo dir".into()),
        };
        let (probe, models) = probe_and_discover_with_poll(&ep, Duration::from_secs(5), Duration::from_millis(10)).unwrap();
        assert_eq!(probe["ok"], true);
        assert_eq!(probe["model_count"], 12);
        assert_eq!(probe["model_discovery"], "ok");
        assert_eq!(models.len(), 12);
        let _ = handle.join();
        let reqs = seen.lock().unwrap().join("\n---\n");
        // v2 location is deep-object location[directory]=, not ?directory=
        // (ignored by v2 per dry run), and no v1 directory header on v2 calls.
        assert!(reqs.contains("GET /api/model?location[directory]=/remote/repo%20dir"), "{reqs}");
        assert!(!reqs.contains("?directory="), "{reqs}");
        assert!(!reqs.to_ascii_lowercase().contains("x-opencode-directory"), "{reqs}");
    }

    #[test]
    fn probe_v2_surfaces_model_discovery_errors_and_retries_503() {
        // 503 is a declared /api/model status while catalog loads: retry it.
        let mut model_calls = 0usize;
        let (port, _seen, handle) = mock_server(3, move |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("GET /api/model") {
                model_calls += 1;
                if model_calls == 1 {
                    (503, "application/json", r#"{"message":"catalog loading"}"#.into())
                } else {
                    (200, "application/json", r#"{"location":{"directory":"/workspace"},"data":[{"id":"big-pickle","providerID":"opencode","name":"Big Pickle","cost":{"input":0,"output":0}}]}"#.into())
                }
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let (probe, models) =
            probe_and_discover_with_poll(&endpoint(port), Duration::from_secs(5), Duration::from_millis(10)).unwrap();
        assert_eq!(probe["model_count"], 1);
        assert_eq!(models.len(), 1);
        let _ = handle.join();

        // A hard discovery failure must surface, never become probe-ok 0 models.
        let (port, _seen, handle) = mock_server(2, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else {
                (500, "application/json", r#"{"message":"model catalog exploded"}"#.into())
            }
        });
        let err = probe_and_discover_with_poll(&endpoint(port), Duration::from_secs(5), Duration::from_millis(10)).unwrap_err();
        assert!(err.message.contains("model discovery"), "{}", err.message);
        assert!(err.message.contains("500"), "{}", err.message);
        assert!(err.message.contains("model catalog exploded"), "{}", err.message);
        let _ = handle.join();

        // Malformed catalog shape is an error too, not an empty catalog.
        let (port, _seen, handle) = mock_server(2, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else {
                (200, "application/json", r#"{"location":{"directory":"/workspace"}}"#.into())
            }
        });
        let err = probe_and_discover_with_poll(&endpoint(port), Duration::from_secs(5), Duration::from_millis(10)).unwrap_err();
        assert!(err.message.contains("model discovery"), "{}", err.message);
        let _ = handle.join();
    }

    #[test]
    fn probe_v2_empty_catalog_after_polling_is_reported_honestly() {
        // Attempt count is timing-dependent (sleep overshoot), so serve
        // generously and do not join the mock thread.
        let (port, _seen, _handle) = mock_server(20, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("GET /api/model") {
                (200, "application/json", r#"{"location":{"directory":"/workspace"},"data":[]}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let (probe, models) =
            probe_and_discover_with_poll(&endpoint(port), Duration::from_millis(120), Duration::from_millis(40)).unwrap();
        assert_eq!(probe["connected"], true);
        assert_eq!(probe["ok"], false);
        assert_eq!(probe["ready"], false);
        assert_eq!(probe["model_count"], 0);
        assert_eq!(probe["model_discovery"], "empty_after_poll");
        assert!(probe["note"].as_str().unwrap_or("").contains("still empty after polling"), "{probe}");
        assert!(models.is_empty());
    }

    #[test]
    fn probe_reports_auth_rejection_and_spa_shell_honestly() {
        // v2 auth gate: 401 on /api/info is an auth error, not a v1 fallback.
        let (port, _s, handle) = mock_server(1, |_, _| {
            (401, "application/json", r#"{"_tag":"UnauthorizedError","message":"Authentication required"}"#.into())
        });
        let err = probe_and_discover(&endpoint(port)).unwrap_err();
        assert!(err.message.contains("rejected authentication"), "{}", err.message);
        let _ = handle.join();

        // SPA shell 200 HTML on both probes must not classify as success.
        let (port, _s, handle) = mock_server(2, |_, _| {
            (200, "text/html", "<!doctype html><html><title>OpenCode</title></html>".into())
        });
        let err = probe_and_discover(&endpoint(port)).unwrap_err();
        assert!(err.message.contains("Could not detect"), "{}", err.message);
        let _ = handle.join();
    }

    #[test]
    fn v2_turn_keeps_complete_stream_when_message_projection_is_partial() {
        let (port, _, handle) = mock_server(6, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.6.6"}"#.into())
            } else if first.starts_with("POST /api/session ") {
                (200, "application/json", r#"{"data":{"id":"ses_partial"}}"#.into())
            } else if first.starts_with("GET /api/event") {
                (200, "text/event-stream", concat!(
                    "data: {\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_partial\",\"delta\":\"Reading ledger. \"}}\n\n",
                    "data: {\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_partial\",\"delta\":\"Changed beta to 25.\"}}\n\n",
                    "data: {\"type\":\"session.execution.succeeded\",\"data\":{\"sessionID\":\"ses_partial\"}}\n\n"
                ).into())
            } else if first.starts_with("POST /api/session/ses_partial/prompt") {
                (200, "application/json", r#"{"data":{"id":"inbox_1"}}"#.into())
            } else if first.starts_with("GET /api/session/ses_partial/message?order=desc") {
                (200, "application/json", r#"{"data":{"messages":[
                    {"type":"assistant","content":[{"type":"text","text":"Reading ledger. "}]},
                    {"type":"user","text":"Change beta"}]}}"#.into())
            } else {
                (200, "application/json", "[]".into())
            }
        });
        let outcome = run_server_turn(ServerTurnRequest {
            endpoint: &endpoint(port), krino_session: "partial", run_id: 12,
            title: "Edit ledger", directory: None, system: None, prompt: "Change beta",
            model: None, existing_external_id: None,
        }, |_| {}, |_| {}, |_, _| {}).unwrap();
        let _ = handle.join();
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.final_text, "Reading ledger. Changed beta to 25.");
    }

    #[test]
    fn v2_message_projection_respects_current_user_boundary() {
        let (port, seen, handle) = mock_server(3, |_, _| {
            (200, "application/json", r#"{"data":{"messages":[
                {"type":"idle"},
                {"type":"assistant","content":[{"type":"text","text":"Final report."}]},
                {"type":"assistant","text":"projection summary","content":[
                    {"type":"text","text":"Reading file."},{"type":"reasoning","text":"private"}]},
                {"type":"user","id":"u2","text":"correct ledger"},
                {"type":"assistant","content":[{"type":"text","text":"OLD response"}]},
                {"type":"user","id":"u1","text":"old prompt"}
            ]}}"#.into())
        });
        let ep = endpoint(port);
        assert_eq!(fetch_last_assistant_text(&ep, ApiVersion::V2, "ses_v2", None,
            "correct ledger", true, Some("u1")).as_deref(), Some("Reading file.\nFinal report."));
        assert_eq!(fetch_last_assistant_text(&ep, ApiVersion::V2, "ses_v2", None,
            "unanswered newer prompt", true, Some("u1")), None);
        assert_eq!(fetch_last_assistant_text(&ep, ApiVersion::V2, "ses_v2", None,
            "correct ledger", true, Some("u2")), None, "same user ID is stale even when text matches");
        let _ = handle.join();
        assert!(seen.lock().unwrap().iter().all(|r| r.contains("/message?order=desc")));
    }

    #[test]
    fn v2_turn_streams_text_and_tool_events_and_fetches_final_message() {
        let (port, seen, handle) = mock_server(8, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("POST /api/session ") {
                (200, "application/json", r#"{"data":{"id":"ses_v2_1"}}"#.into())
            } else if first.starts_with("POST /api/session/ses_v2_1/model") {
                (200, "application/json", r#"{"data":{}}"#.into())
            } else if first.starts_with("PUT /api/experimental/session/ses_v2_1/instructions/entries/krino") {
                (200, "application/json", r#"{"data":{}}"#.into())
            } else if first.starts_with("GET /api/event") {
                let sse = concat!(
                    "data: {\"id\":\"e1\",\"type\":\"session.execution.started\",\"data\":{\"sessionID\":\"ses_v2_1\"}}\n\n",
                    "data: {\"id\":\"e2\",\"type\":\"session.tool.called\",\"data\":{\"sessionID\":\"ses_v2_1\",\"callID\":\"t9\",\"tool\":\"edit\",\"input\":{\"path\":\"main.rs\"}}}\n\n",
                    "data: {\"id\":\"e3\",\"type\":\"session.tool.success\",\"data\":{\"sessionID\":\"ses_v2_1\",\"callID\":\"t9\",\"output\":\"edited\"}}\n\n",
                    "data: {\"id\":\"e4\",\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_v2_1\",\"delta\":\"Done \"}}\n\n",
                    "data: {\"id\":\"e5\",\"type\":\"session.text.delta\",\"data\":{\"sessionID\":\"ses_v2_1\",\"delta\":\"cleanly.\"}}\n\n",
                    "data: {\"id\":\"e6\",\"type\":\"session.execution.succeeded\",\"data\":{\"sessionID\":\"ses_v2_1\"}}\n\n"
                );
                (200, "text/event-stream", sse.into())
            } else if first.starts_with("POST /api/session/ses_v2_1/prompt") {
                (200, "application/json", r#"{"data":{"id":"inbox_1"}}"#.into())
            } else if first.starts_with("GET /api/session/ses_v2_1/message") {
                (200, "application/json", r#"{"data":{"messages":[{"type":"idle"},{"type":"assistant","content":[{"type":"reasoning","text":"private"},{"type":"text","text":"Done cleanly."}]},{"type":"assistant","content":[{"type":"text","text":"Inspecting."},{"type":"tool","name":"edit"}]},{"type":"user","text":"Fix main.rs"},{"type":"assistant","content":[{"type":"text","text":"Prior turn, not evidence."}]}]}}"#.into())
            } else if first.starts_with("GET /api/session/ses_v2_1/diff") {
                (404, "application/json", "{}".into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let ep = endpoint(port);
        let mut events = Vec::new();
        let outcome = run_server_turn(
            ServerTurnRequest {
                endpoint: &ep,
                krino_session: "s-v2",
                run_id: 11,
                title: "Fix bug",
                directory: Some("/remote/repo"),
                system: Some("Be concise"),
                prompt: "Fix main.rs",
                model: Some("opencode/big-pickle"),
                existing_external_id: None,
            },
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        let _ = handle.join();
        assert_eq!(outcome.external_session_id, "ses_v2_1");
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.final_text, "Inspecting.\nDone cleanly.");
        assert_eq!(outcome.diff_patch, None);
        assert!(events.iter().any(|e| e["type"] == "TOOL_CALL_START"));
        assert!(events.iter().any(|e| e["type"] == "TOOL_CALL_RESULT" && e["success"] == true));
        assert!(events.iter().any(|e| e["type"] == "RUN_FINISHED"));
        let reqs = seen.lock().unwrap().join("\n---\n");
        // v2 prompt is {text}, model switched on the session, no v1 paths.
        assert!(reqs.contains("\"text\"") && reqs.contains("Fix main.rs"), "{reqs}");
        assert!(reqs.contains("\"providerID\"") && reqs.contains("big-pickle"), "{reqs}");
        assert!(!reqs.contains("prompt_async"), "{reqs}");
        assert!(!reqs.contains("/global/health"), "{reqs}");
    }

    #[test]
    fn v2_execution_failure_surfaces_provider_error() {
        let (port, _seen, handle) = mock_server(4, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("POST /api/session ") {
                (200, "application/json", r#"{"data":{"id":"ses_v2_err"}}"#.into())
            } else if first.starts_with("GET /api/event") {
                let sse = "data: {\"id\":\"e1\",\"type\":\"session.execution.failed\",\"data\":{\"sessionID\":\"ses_v2_err\",\"error\":{\"type\":\"provider\",\"message\":\"Proxy refused to open a tunnel: 502 Bad Gateway\"}}}\n\n";
                (200, "text/event-stream", sse.into())
            } else if first.starts_with("POST /api/session/ses_v2_err/prompt") {
                (200, "application/json", r#"{"data":{"id":"inbox_1"}}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let ep = endpoint(port);
        let mut events = Vec::new();
        let outcome = run_server_turn(
            ServerTurnRequest {
                endpoint: &ep,
                krino_session: "s-v2-err",
                run_id: 12,
                title: "Hi",
                directory: None,
                system: None,
                prompt: "Hi",
                model: None,
                existing_external_id: None,
            },
            |_| {},
            |_| {},
            |ev, _| events.extend(ev),
        )
        .unwrap();
        let _ = handle.join();
        assert_eq!(outcome.exit_code, Some(1));
        assert!(events.iter().any(|e| e["type"] == "RUN_ERROR" && e["message"].as_str().unwrap_or("").contains("502")));
    }

    #[test]
    fn v2_steer_and_abort_use_prompt_delivery_and_interrupt() {
        let (port, seen, handle) = mock_server(2, |first, _| {
            if first.starts_with("POST /api/session/ses_v2_1/prompt") {
                (200, "application/json", r#"{"data":{"id":"inbox_2"}}"#.into())
            } else if first.starts_with("POST /api/session/ses_v2_1/interrupt") {
                (200, "application/json", r#"{"data":{}}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let control = OpenCodeServerControl {
            endpoint: endpoint(port),
            version: ApiVersion::V2,
            directory: None,
            external_session_id: Arc::new(Mutex::new(Some("ses_v2_1".into()))),
            model: None,
            aborted: Arc::new(AtomicBool::new(false)),
        };
        assert!(control.steer("also check tests").unwrap());
        control.abort().unwrap();
        let _ = handle.join();
        let reqs = seen.lock().unwrap().join("\n---\n");
        assert!(reqs.contains("\"delivery\"") && reqs.contains("\"steer\""), "{reqs}");
        assert!(reqs.contains("/api/session/ses_v2_1/interrupt"), "{reqs}");
    }

    // ---- #22 provider recovery: bounded retries, model preserved ----

    fn provider_turn(port: u16, model: &str) -> Result<ServerTurnOutcome> {
        run_server_turn(
            ServerTurnRequest {
                endpoint: &endpoint(port),
                krino_session: "s-provider",
                run_id: 22,
                title: "Provider recovery",
                directory: None,
                system: None,
                prompt: "Do the work",
                model: Some(model),
                existing_external_id: None,
            },
            |_| {},
            |_| {},
            |_, _| {},
        )
    }

    #[test]
    fn recovery22_classification_bounds_transient_permanent_uncertain() {
        use ProviderFailure::*;
        assert_eq!(classify_provider_failure(Some(429), "rate limited", false), Transient);
        assert_eq!(classify_provider_failure(Some(503), "unavailable", false), Transient);
        assert_eq!(classify_provider_failure(Some(504), "gateway timeout", false), Transient);
        assert_eq!(classify_provider_failure(Some(429), "quota exhausted", false), Permanent);
        assert_eq!(classify_provider_failure(Some(404), "model not found", true), Permanent);
        assert_eq!(classify_provider_failure(Some(401), "auth", false), Permanent);
        assert_eq!(classify_provider_failure(None, "timed out", false), Uncertain);
        assert_eq!(classify_provider_failure(None, "timed out", true), Transient);
        assert_eq!(PROVIDER_MAX_ATTEMPTS, 3);
    }

    #[test]
    fn recovery22_transient_prompt_retries_bounded_same_model_then_succeeds() {
        let mut prompts = 0usize;
        let (port, seen, handle) = mock_server(9, move |first, _| {
            if first.starts_with("GET /api/info") {
                (404, "application/json", "{}".into())
            } else if first.starts_with("GET /global/health") {
                (200, "application/json", r#"{"healthy":true,"version":"1.0.0"}"#.into())
            } else if first.starts_with("POST /session ") || first.starts_with("POST /session?") {
                (200, "application/json", r#"{"id":"ses_p22"}"#.into())
            } else if first.starts_with("GET /event") {
                (200, "text/event-stream",
                 "data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_p22\"}}\n\n".into())
            } else if first.contains("/prompt_async") {
                prompts += 1;
                match prompts {
                    1 => (429, "application/json", r#"{"message":"rate limited, retry"}"#.into()),
                    2 => (503, "application/json", r#"{"message":"provider unavailable"}"#.into()),
                    _ => (204, "application/json", String::new()),
                }
            } else if first.starts_with("GET /session/ses_p22/message") {
                (200, "application/json", r#"[{"role":"assistant","parts":[{"type":"text","text":"done"}]}]"#.into())
            } else if first.contains("/diff") {
                (200, "application/json", "[]".into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let outcome = provider_turn(port, "opencode/free-model").unwrap();
        let _ = handle.join();
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.provider_attempts, 3, "first call + 2 bounded retries");
        let reqs = seen.lock().unwrap();
        let prompt_reqs: Vec<_> = reqs.iter().filter(|r| r.contains("/prompt_async")).collect();
        assert_eq!(prompt_reqs.len(), 3);
        for req in &prompt_reqs {
            let compact: String = req.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(compact.contains("\"providerID\":\"opencode\"")
                && compact.contains("\"modelID\":\"free-model\""), "{req}");
        }
        assert!(!reqs.iter().any(|r| r.contains("paid")
                || r.starts_with("POST /session/ses_p22/message")),
            "no fallback route or paid model: {reqs:?}");
    }

    #[test]
    fn recovery22_exhausted_quota_is_terminal_one_attempt_no_fallback() {
        let (port, seen, handle) = mock_server(5, |first, _| {
            if first.starts_with("GET /api/info") {
                (404, "application/json", "{}".into())
            } else if first.starts_with("GET /global/health") {
                (200, "application/json", r#"{"healthy":true,"version":"1.0.0"}"#.into())
            } else if first.starts_with("POST /session ") || first.starts_with("POST /session?") {
                (200, "application/json", r#"{"id":"ses_p22"}"#.into())
            } else if first.starts_with("GET /event") {
                (200, "text/event-stream", String::new())
            } else if first.contains("/prompt_async") {
                (429, "application/json", r#"{"message":"quota exhausted for this account"}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let err = provider_turn(port, "opencode/free-model").unwrap_err();
        let _ = handle.join();
        assert!(err.message.contains("opencode/free-model"), "{}", err.message);
        assert!(err.message.contains("No other model was tried"), "{}", err.message);
        assert!(err.message.contains("Choose an available model"), "{}", err.message);
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.iter().filter(|r| r.contains("/prompt_async")).count(), 1);
        assert!(!reqs.iter().any(|r| r.contains("paid")), "{reqs:?}");
    }

    #[test]
    fn recovery22_unavailable_v2_model_stops_before_any_prompt() {
        let (port, seen, handle) = mock_server(3, |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("POST /api/session ") || first.starts_with("POST /api/session?") {
                (200, "application/json", r#"{"data":{"id":"ses_v2_p22"}}"#.into())
            } else if first.contains("/model") {
                (404, "application/json", r#"{"message":"model not found: free-model"}"#.into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let err = provider_turn(port, "opencode/free-model").unwrap_err();
        let _ = handle.join();
        assert!(err.message.contains("opencode/free-model"), "{}", err.message);
        assert!(err.message.contains("No other model was tried"), "{}", err.message);
        let reqs = seen.lock().unwrap();
        assert_eq!(reqs.iter().filter(|r| r.contains("/model")).count(), 1);
        assert!(!reqs.iter().any(|r| r.contains("/prompt")),
            "prompt must not run on the session default model: {reqs:?}");
    }

    #[test]
    fn recovery22_transient_v2_model_switch_retries_identical_model() {
        let mut switches = 0usize;
        let (port, seen, handle) = mock_server(9, move |first, _| {
            if first.starts_with("GET /api/info") {
                (200, "application/json", r#"{"version":"2.4.5"}"#.into())
            } else if first.starts_with("POST /api/session ") || first.starts_with("POST /api/session?") {
                (200, "application/json", r#"{"data":{"id":"ses_v2_p22"}}"#.into())
            } else if first.contains("/model") {
                switches += 1;
                if switches < 3 {
                    (503, "application/json", r#"{"message":"provider unavailable"}"#.into())
                } else {
                    (200, "application/json", r#"{"data":{}}"#.into())
                }
            } else if first.starts_with("GET /api/event") {
                (200, "text/event-stream",
                 "data: {\"type\":\"session.idle\",\"properties\":{\"sessionID\":\"ses_v2_p22\"}}\n\n".into())
            } else if first.contains("/prompt") {
                (200, "application/json", r#"{"data":{"id":"inbox_1"}}"#.into())
            } else if first.contains("/message") {
                (200, "application/json", r#"[{"role":"assistant","parts":[{"type":"text","text":"done"}]}]"#.into())
            } else if first.contains("/diff") {
                (200, "application/json", "[]".into())
            } else {
                (404, "application/json", "{}".into())
            }
        });
        let outcome = provider_turn(port, "opencode/free-model").unwrap();
        let _ = handle.join();
        assert_eq!(outcome.exit_code, Some(0));
        assert_eq!(outcome.provider_attempts, 1, "prompt itself needed one attempt");
        let reqs = seen.lock().unwrap();
        let switch_reqs: Vec<_> = reqs.iter().filter(|r| r.contains("/model")).collect();
        assert_eq!(switch_reqs.len(), 3, "bounded at PROVIDER_MAX_ATTEMPTS total");
        for req in &switch_reqs {
            let compact: String = req.chars().filter(|c| !c.is_whitespace()).collect();
            assert!(compact.contains("\"id\":\"free-model\"")
                && compact.contains("\"providerID\":\"opencode\""), "{req}");
        }
        assert!(!reqs.iter().any(|r| r.contains("paid")), "{reqs:?}");
    }

    #[test]
    fn recovery22_uncertain_prompt_submission_is_not_resent() {
        // Dead endpoint: no explicit provider answer, so a prompt
        // submission is uncertain and must stop after one attempt
        // rather than risk duplicating an accepted turn.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let err = post_json_provider(
            &endpoint(port), "/api/session/ses/prompt", None,
            &json!({"text": "hi"}), Some("opencode/free-model"), false)
            .unwrap_err();
        assert!(err.message.contains("uncertain"), "{}", err.message);
        assert!(err.message.contains("not re-sent"), "{}", err.message);
        assert!(err.message.contains("No other model was tried"), "{}", err.message);
    }
}
