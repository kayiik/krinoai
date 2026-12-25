//! Process adapters prepare commands, not authority. The caller attests the exact command
//! before spawning and owns activation, cancellation, and settlement.
use super::{agui, process, profile};
use crate::{store::{local_absolute, SessionRow}, util::*};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{io::{BufRead, BufReader, Read, Write}, path::{Path, PathBuf}, process::{Command, Stdio}, time::Duration};

pub(super) enum RunSpec<'a> {
    Native {
        session: &'a SessionRow, prompt: Option<&'a str>, first: bool,
        cfg: &'a Path, grants: &'a [String], profile: Option<&'a profile::Launch>,
        env: &'a [(String,String)],
    },
    Text { cwd: &'a Path, profile: &'a Path, prompt: &'a str },
}

pub(super) struct ExitReceipt(pub Option<i64>);
impl ExitReceipt {
    pub fn from_wait(status: std::io::Result<std::process::ExitStatus>) -> Self {
        Self(status.ok().and_then(process::exit_code))
    }
}

pub(super) struct Handle {
    pub suspended: process::Suspended,
    pub command: Command,
    pub attestation: Value,
    pub output: Output,
}

pub(super) enum Output { NativeJsonl, Text }

pub(super) trait Harness {
    fn command(&self, spec: &RunSpec<'_>) -> Result<Command>;
    fn health_check(&self) -> Result<Value>;
    fn launch(&self, spec: &RunSpec<'_>, attest: &mut dyn FnMut(&Command) -> Result<Value>) -> Result<Handle> {
        let mut cmd = self.command(spec)?;
        let attestation = attest(&cmd)?;
        let terminal = matches!(spec,RunSpec::Native { prompt:None,.. });
        let suspended = process::spawn_suspended(&mut cmd,terminal,!terminal)
            .map_err(|e|internal(format!("Could not start local CLI: {e}")))?;
        let output = match spec { RunSpec::Native {..} => Output::NativeJsonl, RunSpec::Text {..} => Output::Text };
        Ok(Handle { suspended,command:cmd,attestation,output })
    }
}

// Upper bound for quoted native argv: each quote or backslash can require one extra unit.
pub(super) fn workflow_command_representable(cmd: &Command) -> bool {
    let mut units = 0;
    for arg in std::iter::once(cmd.get_program()).chain(cmd.get_args()) {
        if arg.as_encoded_bytes().contains(&0) { return false; }
        #[cfg(windows)]
        let wide = std::os::windows::ffi::OsStrExt::encode_wide(arg);
        #[cfg(not(windows))]
        let text = arg.to_string_lossy();
        #[cfg(not(windows))]
        let wide = text.encode_utf16();
        units += 3 + wide.map(|unit| 1 + usize::from(matches!(unit,34|92))).sum::<usize>();
        if units > 32767 { return false; } // Includes surrounding quotes, separators, and final NUL.
    }
    true
}

struct CopilotHarness<'a>(&'a Path);
struct AgencyHarness<'a>(&'a Path);

pub(super) fn native<'a>(driver: &str, exe: &'a Path) -> Result<Box<dyn Harness + 'a>> {
    match driver {
        "copilot" => Ok(Box::new(CopilotHarness(exe))),
        "agency" => Ok(Box::new(AgencyHarness(exe))),
        _ => Err(bad("Unsupported native session harness")),
    }
}

fn native_command(exe: &Path, spec: &RunSpec<'_>, agency: bool) -> Result<Command> {
    let RunSpec::Native {session:s,prompt,first,cfg,grants,profile,env} = spec else {
        return Err(bad("A native session specification is required"));
    };
    // Suspended (prompted) runs stop themselves before the agent starts; interactive
    // terminal runs are built plain and run at once (see process::suspended_command).
    let mut cmd = if prompt.is_some() { process::suspended_command(exe) } else { Command::new(exe) };
    if agency { cmd.arg("copilot"); }
    cmd.args(["--session-id",&s.id]);
    if let Some(text) = prompt {
        cmd.args(["-p",text,"--output-format","json","--no-auto-update","--no-ask-user",
            "--max-autopilot-continues","0","-C",&s.workspace]);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    } else {
        cmd.args(*grants);
        if s.permissions == "read-only" { cmd.args(["--deny-tool","write"]); }
    }
    cmd.arg("--additional-mcp-config").arg(format!("@{}",cfg.display()));
    // An Agency run loads Agency's own MCP setup, which already supplies the Krino server, so
    // the per-run config's legacy entry would be a second server of the same name: disable it by
    // name. A bare Copilot run has no other krino server, so it keeps the entry. This is a
    // harness concern, not a profile one: the agent preview must not carry it.
    if agency { cmd.args(["--disable-mcp-server", MCP_NAME]); }
    if prompt.is_some() && *first { cmd.args(["--name",&s.name]); }
    if let Some(m) = s.model.as_deref().filter(|m|!m.is_empty()) { cmd.args(["--model",m]); }
    if prompt.is_some() { cmd.args(*grants); }
    if let Some(l) = profile { cmd.args(&l.args).envs(l.env.iter().map(|(k,v)|(k,v))); }
    cmd.envs(env.iter().map(|(k,v)|(k,v)))
        .env_remove(SERVER_ENV).env_remove(CLAUDE_ENV).current_dir(&s.workspace);
    Ok(cmd)
}

impl Harness for CopilotHarness<'_> {
    fn command(&self,spec:&RunSpec<'_>) -> Result<Command> { native_command(self.0,spec,false) }
    fn health_check(&self) -> Result<Value> { Ok(json!({"available":self.0.is_file(),"protocol":"copilot-jsonl"})) }
}
impl Harness for AgencyHarness<'_> {
    fn command(&self,spec:&RunSpec<'_>) -> Result<Command> { native_command(self.0,spec,true) }
    fn health_check(&self) -> Result<Value> { Ok(json!({"available":self.0.is_file(),"protocol":"agency-copilot-jsonl"})) }
}

impl Output {
    pub fn events(self, out: impl Read, session: &str, run: i64, mut log: Option<std::fs::File>,
        mut sink: impl FnMut(Vec<Value>, Option<String>)) -> Result<()> {
        match self {
            Self::NativeJsonl => {
                let mut norm = agui::Normalizer::new(session,run);
                for line in BufReader::new(out).lines() {
                    let line = line?;
                    if let Some(f) = &mut log { let _ = writeln!(f,"{line}"); }
                    if let Ok(v) = serde_json::from_str(line.trim_start_matches('\u{feff}')) {
                        let (events,activity) = norm.line(&v);
                        sink(events,activity);
                    }
                }
            }
            Self::Text => {
                let v: Value = serde_json::from_reader(out).map_err(|_|bad("Invalid Claude print result"))?;
                let text = v["result"].as_str().filter(|_|v["type"]=="result" && v["subtype"]=="success"
                    && v["is_error"]==false && v["stop_reason"]!="refusal"
                    && v.get("permission_denials").is_none_or(|d|d.as_array().is_some_and(Vec::is_empty)))
                    .ok_or_else(||bad("Claude did not report a successful text result"))?;
                let id = new_uuid();
                sink(vec![json!({"type":"TEXT_MESSAGE_START","messageId":id,"role":"assistant"}),
                    json!({"type":"TEXT_MESSAGE_CONTENT","messageId":id,"delta":text}),
                    json!({"type":"TEXT_MESSAGE_END","messageId":id})],None);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenericCliHarness {
    protocol: String,
    executable: PathBuf,
    model: String,
    secret_env: Option<String>,
}

impl GenericCliHarness {
    pub(crate) fn validate(&self) -> Result<()> {
        if self.protocol != "claude-print-v1" || !local_absolute(&self.executable)
            || !self.executable.is_file() || !local_absolute(&self.executable.canonicalize()?)
            || cfg!(windows) && (!self.executable.extension().is_some_and(|e|e.eq_ignore_ascii_case("exe"))
                || !self.executable.canonicalize()?.extension().is_some_and(|e|e.eq_ignore_ascii_case("exe")))
            || !self.model.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
            || self.model.len()>128 || !self.model.bytes().all(|b|b.is_ascii_alphanumeric() || b".-_".contains(&b))
            || self.secret_env.as_deref().is_some_and(|key|key!=CLAUDE_ENV) {
            return Err(bad("Expected a local Claude executable, a literal model ID and optional dedicated API key reference"));
        }
        Ok(())
    }
}

impl Harness for GenericCliHarness {
    fn command(&self, spec:&RunSpec<'_>) -> Result<Command> {
        let RunSpec::Text {cwd,profile,prompt} = spec else { return Err(bad("Claude print accepts only a fresh text task")); };
        self.validate()?;
        let mut cmd = process::suspended_command(self.executable.canonicalize()?);
        cmd.args(["--print","--bare","--output-format","json","--no-session-persistence",
            "--tools","","--strict-mcp-config","--mcp-config",r#"{"mcpServers":{}}"#,
            "--disable-slash-commands","--model",&self.model,"--",prompt])
            .current_dir(cwd).env_clear().stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        for key in ["HOME","USERPROFILE","APPDATA","LOCALAPPDATA","XDG_CONFIG_HOME","CLAUDE_CONFIG_DIR","TEMP","TMP","TMPDIR"] {
            cmd.env(key,profile);
        }
        #[cfg(windows)]
        for key in ["SystemRoot","ProgramData","ProgramFiles","ProgramFiles(x86)"] {
            if let Some(value) = std::env::var_os(key) { cmd.env(key,value); }
        }
        if self.secret_env.is_some() {
            let value = crate::compat::env_var("CLAUDE_API_KEY").and_then(|s|s.into_string().ok())
                .filter(|s|!s.is_empty() && s.len()<=4096 && s.bytes().all(|c|c.is_ascii_graphic()))
                .ok_or_else(||bad("Dedicated Claude credential unavailable or invalid"))?;
            cmd.env("ANTHROPIC_API_KEY",value);
        }
        Ok(cmd)
    }
    fn health_check(&self) -> Result<Value> {
        self.validate()?;
        Ok(json!({"protocol":"claude-print-v1","standalone_text":true,"native_sessions":false}))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerHarness {
    protocol: String,
    url: String,
    #[serde(default)]
    secret_env: Option<String>,
    #[serde(default)]
    username: Option<String>,
    #[serde(default)]
    default_workdir: Option<String>,
}

impl ServerHarness {
    #[cfg(test)]
    pub fn from_parts(
        protocol: &str,
        url: &str,
        secret_env: Option<&str>,
        username: Option<&str>,
        default_workdir: Option<&str>,
    ) -> Self {
        Self {
            protocol: protocol.to_owned(),
            url: url.to_owned(),
            secret_env: secret_env.map(str::to_owned),
            username: username.map(str::to_owned),
            default_workdir: default_workdir.map(str::to_owned),
        }
    }

    #[cfg(test)]
    pub fn url(&self) -> &str { &self.url }
    #[cfg(test)]
    pub fn username(&self) -> Option<&str> { self.username.as_deref() }
    #[cfg(test)]
    pub fn secret_env(&self) -> Option<&str> { self.secret_env.as_deref() }
    #[cfg(test)]
    pub fn default_workdir(&self) -> Option<&str> { self.default_workdir.as_deref() }

    pub(crate) fn test_connection(&self) -> Result<Value> { self.health_check() }

    fn valid_origin(url: &str) -> bool {
        let trimmed = url.trim_end_matches('/');
        if trimmed != url {
            return false;
        }
        // Loopback HTTP allowed for local development; non-loopback requires HTTPS.
        for prefix in ["http://127.0.0.1:", "http://localhost:", "http://[::1]:"] {
            if let Some(rest) = url.strip_prefix(prefix) {
                if let Ok(port) = rest.parse::<u16>() {
                    return port != 0;
                }
                return false;
            }
        }
        if let Some(rest) = url.strip_prefix("https://") {
            let host = rest.split('/').next().unwrap_or("");
            return !host.is_empty()
                && host.len() <= 255
                && !rest.contains('@')
                && !rest.chars().any(|c| c.is_whitespace() || c.is_control());
        }
        false
    }

    pub(crate) fn validate(&self) -> Result<()> {
        let known_protocol = matches!(self.protocol.as_str(), "opencode-health-v1" | "opencode-server-v1");
        if !known_protocol
            || !Self::valid_origin(&self.url)
            || self.secret_env.as_deref().is_some_and(|s| s != SERVER_ENV)
            || self.username.as_ref().is_some_and(|s| {
                self.secret_env.is_none()
                    || s.is_empty()
                    || s.len() > 128
                    || !s.bytes().all(|b| b.is_ascii_graphic() && b != b':')
            })
            || self.default_workdir.as_ref().is_some_and(|w| w.len() > 1024 || w.contains('\0'))
        {
            return Err(bad("Expected opencode-server-v1 or opencode-health-v1, a loopback http:// or remote https:// origin, and optional dedicated Basic authentication"));
        }
        Ok(())
    }

    fn probe(&self, resolve: impl FnOnce()->Option<std::ffi::OsString>) -> Result<Value> {
        self.validate()?;
        let agent: ureq::Agent = ureq::Agent::config_builder().proxy(None).max_redirects(0)
            .timeout_global(Some(Duration::from_secs(5))).build().into();
        let mut request = agent.get(format!("{}/global/health",self.url));
        if self.secret_env.is_some() {
            use base64::Engine;
            let password = resolve().and_then(|s|s.into_string().ok())
                .filter(|s|!s.is_empty() && s.len()<=4096 && !s.chars().any(char::is_control))
                .ok_or_else(||bad("Dedicated probe credential unavailable or invalid"))?;
            let basic = base64::engine::general_purpose::STANDARD.encode(format!("{}:{password}",self.username.as_deref().unwrap_or("opencode")));
            request = request.header("Authorization",format!("Basic {basic}"));
        }
        let mut response = request.call().map_err(|_|bad("Server info probe failed"))?;
        if response.status()!=200 { return Err(bad("Server did not return info")); }
        let info: Value = response.body_mut().with_config().limit(16384).read_json()
            .map_err(|_|bad("Invalid server info response"))?;
        if !info["version"].as_str().is_some_and(|s|!s.trim().is_empty()) || !info["healthy"].is_boolean() {
            return Err(bad("Unrecognized OpenCode health response"));
        }
        if self.protocol == "opencode-server-v1" {
            Ok(json!({"connected":true,"ready":info["healthy"],"can_execute":true,"version":info["version"]}))
        } else {
            Ok(json!({"connected":true,"ready":info["healthy"],"can_execute":false}))
        }
    }
}

impl Harness for ServerHarness {
    fn command(&self,_:&RunSpec<'_>) -> Result<Command> { Err(bad("Server info does not authorize execution")) }
    fn health_check(&self) -> Result<Value> { self.probe(||crate::compat::env_var("OPENCODE_PASSWORD")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn m5_harness_probe_uses_only_named_secret_and_never_follows_redirect() {
        let target = TcpListener::bind(("127.0.0.1",0)).unwrap();
        target.set_nonblocking(true).unwrap();
        let listener = TcpListener::bind(("127.0.0.1",0)).unwrap();
        let server = ServerHarness {protocol:"opencode-health-v1".into(),url:format!("http://{}",listener.local_addr().unwrap()),
            secret_env:Some(SERVER_ENV.into()),username:None,default_workdir:None};
        let redirect = target.local_addr().unwrap();
        let mock = std::thread::spawn(move || {
            let (mut socket,_) = listener.accept().unwrap();
            let authorized = BufReader::new(&socket).lines().map(|line|line.unwrap()).take_while(|h|!h.is_empty())
                .any(|h| h.to_ascii_lowercase().starts_with("authorization: ") && h.ends_with("Basic b3BlbmNvZGU6aW5lcnQtZml4dHVyZQ=="));
            assert!(authorized);
            write!(socket,"HTTP/1.1 302 Found\r\nLocation: http://{redirect}/elsewhere\r\nContent-Length: 0\r\n\r\n").unwrap();
        });
        let error = server.probe(|| Some("inert-fixture".into())).unwrap_err();
        assert!(!error.message.contains("inert-fixture"));
        assert!(!serde_json::to_string(&server).unwrap().contains("inert-fixture"));
        mock.join().unwrap();
        assert!(matches!(target.accept(),Err(e) if e.kind()==std::io::ErrorKind::WouldBlock));
    }

    #[test]
    fn m5_harness_custom_basic_username_and_health_schema() {
        for (body,valid) in [(r#"{"healthy":true,"version":"1.2.3"}"#,true),
            (r#"{"name":"opencode","ready":true}"#,false),(r#"{"healthy":true,"version":3}"#,false)] {
            let listener = TcpListener::bind(("127.0.0.1",0)).unwrap();
            let server = ServerHarness {protocol:"opencode-health-v1".into(),url:format!("http://{}",listener.local_addr().unwrap()),
                secret_env:Some(SERVER_ENV.into()),username:Some("local".into()),default_workdir:None};
            let mock = std::thread::spawn(move || {
                let (mut socket,_) = listener.accept().unwrap();
                let mut lines = BufReader::new(&socket).lines().map(|line|line.unwrap()).take_while(|h|!h.is_empty());
                assert_eq!(lines.next().as_deref(),Some("GET /global/health HTTP/1.1"));
                assert!(lines.any(|h|h.to_ascii_lowercase().starts_with("authorization: ") && h.ends_with("Basic bG9jYWw6Zml4dHVyZQ==")));
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
            });
            let result = server.probe(||Some("fixture".into()));
            mock.join().unwrap();
            if valid { assert_eq!(result.unwrap(),json!({"connected":true,"ready":true,"can_execute":false})); }
            else { assert!(result.is_err()); }
        }
    }
}
