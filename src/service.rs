//! Native OS always-on service management (`krino service install|uninstall|start|stop|status`).
//! For Docker/Podman deployments, container restart policies (`--restart unless-stopped`) handle
//! supervision instead; use this command for bare-metal Windows, macOS, and Linux hosts.
use crate::util::*;
use std::path::{Path, PathBuf};

fn current_exe_path() -> Result<PathBuf> {
    let exe = std::env::current_exe().map_err(|e| internal(format!("Cannot locate krino executable: {e}")))?;
    Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
}

pub fn run(action: &str, state: Option<PathBuf>, port: u16, bind: &str) -> Result<String> {
    let root = crate::compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    let exe = current_exe_path()?;
    match action {
        "install" => install(&exe, &root, port, bind),
        "uninstall" => uninstall(),
        "start" => start(),
        "stop" => stop(),
        "status" => status(&root, port),
        other => Err(bad(format!("Unknown service action \"{other}\". Use install, uninstall, start, stop, or status."))),
    }
}

#[cfg(windows)]
fn install(exe: &Path, state: &Path, port: u16, bind: &str) -> Result<String> {
    std::fs::create_dir_all(state)?;
    let exe_str = exe.display().to_string().trim_start_matches(r"\\?\").to_owned();
    let state_str = state.display().to_string().trim_start_matches(r"\\?\").to_owned();
    let args = format!("serve --bind {bind} --port {port} --state \"{state_str}\"");
    let xml = windows_task_xml(&exe_str, &args, &current_user_identity());
    let xml_path = state.join("krino-service-task.xml");
    // schtasks /XML expects UTF-16LE with BOM on Windows.
    let mut utf16 = Vec::with_capacity(2 + xml.len() * 2);
    utf16.extend_from_slice(&[0xFF, 0xFE]);
    for u in xml.encode_utf16() {
        utf16.extend_from_slice(&u.to_le_bytes());
    }
    std::fs::write(&xml_path, utf16)?;
    let out = helper_command("schtasks")
        .args(["/Create", "/TN", "Krino", "/XML", &xml_path.display().to_string(), "/F"])
        .output()
        .map_err(|e| internal(format!("Failed to run schtasks: {e}")))?;
    let _ = std::fs::remove_file(&xml_path);
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(internal(format!(
            "Could not install Windows scheduled task: {}\n\
             The task uses an S4U (non-interactive) logon, which needs administrator rights. \
             Re-run this from an elevated terminal.",
            err.trim()
        )));
    }
    let _ = start();
    Ok(format!(
        "Installed Windows service task \"Krino\" (S4U: runs headless in session 0, auto-starts at logon, restarts on failure, state: {state_str}, bind: {bind}:{port}).\n\
         Note: the service has no interactive desktop, so browser/terminal windows cannot be opened from the desk."
    ))
}

/// The logon task XML. `S4U` avoids the interactive session entirely: without it, a console
/// binary started by Task Scheduler is handed to Windows Terminal on Windows 11 and leaves a
/// visible terminal window on every logon. `Hidden` is a belt-and-braces setting for hosts where
/// a console is still allocated.
#[cfg(windows)]
fn windows_task_xml(exe_str: &str, args: &str, user: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Krino always-on agent command center</Description>
  </RegistrationInfo>
  <Triggers>
    <LogonTrigger>
      <Enabled>true</Enabled>
    </LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <UserId>{}</UserId>
      <LogonType>S4U</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <RestartOnFailure>
      <Interval>PT1M</Interval>
      <Count>999</Count>
    </RestartOnFailure>
    <Enabled>true</Enabled>
    <Hidden>true</Hidden>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{}</Command>
      <Arguments>{}</Arguments>
    </Exec>
  </Actions>
</Task>"#,
        xml_escape(user),
        xml_escape(exe_str),
        xml_escape(args),
    )
}

/// Identify the account for the task. A SID is preferred: it survives renames and is
/// locale-independent, unlike `DOMAIN\user` and the localized `whoami` output.
#[cfg(windows)]
fn current_user_identity() -> String {
    if let Ok(out) = helper_command("whoami").args(["/user", "/fo", "csv", "/nh"]).output() {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout);
            if let Some(sid) = text
                .split('"')
                .nth(3)
                .map(str::trim)
                .filter(|s| s.starts_with("S-1-"))
            {
                return sid.to_owned();
            }
        }
    }
    let user = std::env::var("USERNAME").unwrap_or_else(|_| ".".into());
    match std::env::var("USERDOMAIN") {
        Ok(domain) if !domain.is_empty() => format!("{domain}\\{user}"),
        _ => user,
    }
}

#[cfg(windows)]
fn uninstall() -> Result<String> {
    let _ = stop();
    let out = helper_command("schtasks")
        .args(["/Delete", "/TN", "Krino", "/F"])
        .output()
        .map_err(|e| internal(format!("Failed to run schtasks: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(bad(format!("Could not remove Windows task \"Krino\": {}", err.trim())));
    }
    Ok("Removed Windows service task \"Krino\".".into())
}

#[cfg(windows)]
fn start() -> Result<String> {
    let out = helper_command("schtasks")
        .args(["/Run", "/TN", "Krino"])
        .output()
        .map_err(|e| internal(format!("Failed to run schtasks: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(bad(format!("Could not start \"Krino\": {}", err.trim())));
    }
    Ok("Started Windows service task \"Krino\".".into())
}

#[cfg(windows)]
fn stop() -> Result<String> {
    let out = helper_command("schtasks")
        .args(["/End", "/TN", "Krino"])
        .output()
        .map_err(|e| internal(format!("Failed to run schtasks: {e}")))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(bad(format!("Could not stop \"Krino\": {}", err.trim())));
    }
    Ok("Stopped Windows service task \"Krino\".".into())
}

#[cfg(windows)]
fn status(state: &Path, port: u16) -> Result<String> {
    let out = helper_command("schtasks").args(["/Query", "/TN", "Krino", "/FO", "LIST"]).output();
    let installed = out.as_ref().is_ok_and(|o| o.status.success());
    let up = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    Ok(format!(
        "Service (Windows Task Scheduler): {}\nListening on port {port}: {}\nState: {}",
        if installed { "installed" } else { "not installed" },
        if up { "yes" } else { "no" },
        state.display()
    ))
}

#[cfg(target_os = "macos")]
fn plist_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| bad("HOME is not set"))?;
    Ok(PathBuf::from(home).join("Library/LaunchAgents/ai.krino.server.plist"))
}

#[cfg(target_os = "macos")]
fn install(exe: &Path, state: &Path, port: u16, bind: &str) -> Result<String> {
    std::fs::create_dir_all(state)?;
    let path = plist_path()?;
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>ai.krino.server</string>
  <key>ProgramArguments</key>
  <array>
    <string>{}</string>
    <string>serve</string>
    <string>--bind</string><string>{}</string>
    <string>--port</string><string>{}</string>
    <string>--state</string><string>{}</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardOutPath</key><string>{}</string>
  <key>StandardErrorPath</key><string>{}</string>
</dict>
</plist>
"#,
        xml_escape(&exe.display().to_string()),
        xml_escape(bind),
        port,
        xml_escape(&state.display().to_string()),
        xml_escape(&state.join("service.log").display().to_string()),
        xml_escape(&state.join("service.err.log").display().to_string()),
    );
    std::fs::write(&path, plist)?;
    let _ = helper_command("launchctl").args(["unload", &path.display().to_string()]).output();
    let out = helper_command("launchctl")
        .args(["load", "-w", &path.display().to_string()])
        .output()
        .map_err(|e| internal(format!("Failed to run launchctl: {e}")))?;
    if !out.status.success() {
        return Err(internal(format!("launchctl load failed: {}", String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(format!("Installed and started macOS LaunchAgent at {} ({bind}:{port}).", path.display()))
}

#[cfg(target_os = "macos")]
fn uninstall() -> Result<String> {
    let path = plist_path()?;
    let _ = helper_command("launchctl").args(["unload", "-w", &path.display().to_string()]).output();
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    Ok(format!("Removed macOS LaunchAgent {}.", path.display()))
}

#[cfg(target_os = "macos")]
fn start() -> Result<String> {
    let _ = helper_command("launchctl").args(["start", "ai.krino.server"]).output()?;
    Ok("Started ai.krino.server.".into())
}

#[cfg(target_os = "macos")]
fn stop() -> Result<String> {
    let _ = helper_command("launchctl").args(["stop", "ai.krino.server"]).output()?;
    Ok("Stopped ai.krino.server.".into())
}

#[cfg(target_os = "macos")]
fn status(state: &Path, port: u16) -> Result<String> {
    let path = plist_path()?;
    let up = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    Ok(format!(
        "Service (macOS LaunchAgent): {}\nListening on port {port}: {}\nState: {}",
        if path.is_file() { "installed" } else { "not installed" },
        if up { "yes" } else { "no" },
        state.display()
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn unit_path() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| bad("HOME is not set"))?;
    Ok(PathBuf::from(home).join(".config/systemd/user/krino.service"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install(exe: &Path, state: &Path, port: u16, bind: &str) -> Result<String> {
    std::fs::create_dir_all(state)?;
    let path = unit_path()?;
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p)?;
    }
    let unit = format!(
        "[Unit]\nDescription=Krino AI Agent Command Center\nAfter=network-online.target\n\n\
         [Service]\nType=simple\nExecStart=\"{}\" serve --bind {} --port {} --state \"{}\"\n\
         Restart=always\nRestartSec=3\n\n\
         [Install]\nWantedBy=default.target\n",
        exe.display(),
        bind,
        port,
        state.display()
    );
    std::fs::write(&path, unit)?;
    let _ = helper_command("systemctl").args(["--user", "daemon-reload"]).output();
    let out = helper_command("systemctl")
        .args(["--user", "enable", "--now", "krino.service"])
        .output()
        .map_err(|e| internal(format!("Failed to run systemctl: {e}")))?;
    if !out.status.success() {
        return Err(internal(format!(
            "Wrote {}, but `systemctl --user enable --now krino.service` failed: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(format!(
        "Installed and enabled systemd user service at {} ({bind}:{port}). For headless boot without login, run `loginctl enable-linger $USER`.",
        path.display()
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn uninstall() -> Result<String> {
    let _ = helper_command("systemctl").args(["--user", "disable", "--now", "krino.service"]).output();
    let path = unit_path()?;
    if path.exists() {
        std::fs::remove_file(&path)?;
    }
    let _ = helper_command("systemctl").args(["--user", "daemon-reload"]).output();
    Ok(format!("Removed systemd user service {}.", path.display()))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn start() -> Result<String> {
    let out = helper_command("systemctl").args(["--user", "start", "krino.service"]).output()?;
    if !out.status.success() {
        return Err(bad(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    Ok("Started krino.service.".into())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn stop() -> Result<String> {
    let out = helper_command("systemctl").args(["--user", "stop", "krino.service"]).output()?;
    if !out.status.success() {
        return Err(bad(String::from_utf8_lossy(&out.stderr).trim().to_owned()));
    }
    Ok("Stopped krino.service.".into())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn status(state: &Path, port: u16) -> Result<String> {
    let path = unit_path()?;
    let up = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    Ok(format!(
        "Service (systemd --user): {}\nListening on port {port}: {}\nState: {}",
        if path.is_file() { "installed" } else { "not installed" },
        if up { "yes" } else { "no" },
        state.display()
    ))
}

#[cfg(any(windows, target_os = "macos"))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Whether the always-on service is registered on this host. Reads the OS registry of services;
/// never starts or stops anything.
pub fn installed() -> bool {
    #[cfg(windows)]
    {
        return helper_command("schtasks")
            .args(["/Query", "/TN", "Krino"])
            .output()
            .is_ok_and(|o| o.status.success());
    }
    #[cfg(target_os = "macos")]
    {
        return plist_path().is_ok_and(|p| p.is_file());
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        return unit_path().is_ok_and(|p| p.is_file());
    }
    #[allow(unreachable_code)]
    false
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn task_runs_headless_without_a_console_window() {
        let xml = windows_task_xml(
            r"C:\Program Files\Krino\krino.exe",
            r#"serve --bind 127.0.0.1 --port 7878 --state "C:\state""#,
            r"S-1-5-21-1111-2222-3333-1001",
        );
        assert!(xml.contains("<LogonType>S4U</LogonType>"), "must not use InteractiveToken");
        assert!(xml.contains("<Hidden>true</Hidden>"));
        assert!(xml.contains("<UserId>S-1-5-21-1111-2222-3333-1001</UserId>"));
        assert!(xml.contains(r#"<Actions Context="Author">"#));
        // The principal and the action must agree, or Task Scheduler rejects the XML.
        assert!(xml.contains(r#"<Principal id="Author">"#));
    }

    #[test]
    fn task_xml_escapes_paths_and_identity() {
        let xml = windows_task_xml(r"C:\A&B\krino.exe", r#"serve --state "C:\x""#, r"DOM\user");
        assert!(xml.contains(r"C:\A&amp;B\krino.exe"));
        assert!(xml.contains(r"<UserId>DOM\user</UserId>"));
        assert!(!xml.contains("A&B"), "unescaped ampersand would break the XML");
    }
}
