//! Small shared helpers: errors, clock, ids.
use serde_json::{json, Value};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub status: u16,
    pub code: String,
    pub message: String,
    pub current_session_id: Option<String>,
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) const CLAUDE_ENV: &str = "KRINO_CLAUDE_API_KEY";
pub(crate) const SERVER_ENV: &str = "KRINO_OPENCODE_PASSWORD";
pub const MCP_NAME: &str = "krino";

pub(crate) fn helper_command(program: &str) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.env_remove(CLAUDE_ENV).env_remove(SERVER_ENV);
    cmd
}

impl Error {
    pub fn new(status: u16, code: &str, message: impl Into<String>) -> Self {
        Self {
            status,
            code: code.to_owned(),
            message: message.into(),
            current_session_id: None,
        }
    }
    pub fn json(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(id) = &self.current_session_id {
            error["current_session_id"] = json!(id);
        }
        json!({"error": error})
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

pub fn bad(message: impl Into<String>) -> Error {
    Error::new(400, "BAD_REQUEST", message)
}
pub fn not_found(message: impl Into<String>) -> Error {
    Error::new(404, "NOT_FOUND", message)
}
pub fn conflict(code: &str, message: impl Into<String>) -> Error {
    Error::new(409, code, message)
}
pub fn internal(message: impl Into<String>) -> Error {
    Error::new(500, "INTERNAL", message)
}

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Self {
        match e {
            rusqlite::Error::QueryReturnedNoRows => not_found("Not found"),
            other => internal(format!("database: {other}")),
        }
    }
}
impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        internal(format!("io: {e}"))
    }
}
impl From<serde_json::Error> for Error {
    fn from(e: serde_json::Error) -> Self {
        bad(format!("json: {e}"))
    }
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// RFC 3339 UTC with millisecond precision.
pub fn rfc3339(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (h, m, s) = (rem / 3600, (rem % 3600) / 60, rem % 60);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mo <= 2 { y + 1 } else { y };
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{m:02}:{s:02}.{millis:03}Z")
}

pub fn opt_time(ms: Option<i64>) -> Value {
    ms.map(|v| Value::String(rfc3339(v))).unwrap_or(Value::Null)
}

pub fn new_uuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Random alphanumeric id fragment.
pub fn random_alnum(len: usize) -> String {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut out = String::with_capacity(len);
    while out.len() < len {
        for b in uuid::Uuid::new_v4().as_bytes() {
            if out.len() == len {
                break;
            }
            out.push(CHARS[(*b as usize) % CHARS.len()] as char);
        }
    }
    out
}

pub fn token() -> String {
    format!("{}{}", random_alnum(24), random_alnum(24))
}

pub fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Trim to at most `max` chars, adding an ellipsis.
pub fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut s: String = text.chars().take(max.saturating_sub(1)).collect();
    s.push('…');
    s
}

/// First non-empty line, clipped.
pub fn first_line(text: &str, max: usize) -> String {
    clip(
        text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(""),
        max,
    )
}

pub fn str_arg<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

pub fn req_str<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    str_arg(v, key).ok_or_else(|| bad(format!("{key} is required")))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn formats_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_795_558_631_214), "2026-11-24T22:17:11.214Z");
        assert_eq!(rfc3339(951_782_400_000), "2000-02-29T00:00:00.000Z");
    }
    #[test]
    fn clips() {
        assert_eq!(clip("abcdef", 4), "abc…");
        assert_eq!(first_line("\n  hello\nworld", 10), "hello");
    }
}
