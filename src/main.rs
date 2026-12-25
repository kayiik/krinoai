mod addons;
mod app;
mod auth;
mod clock;
mod compat;
mod github;
mod marketplace;
mod mcp;
mod relay;
mod runner;
mod secrets;
mod service;
mod store;
mod tls;
mod util;
mod web;
mod wire;
mod worktree;

use clap::{Parser, Subcommand};
use std::{net::IpAddr, path::PathBuf, sync::Arc};
use util::{bad, rfc3339};

#[derive(Parser)]
#[command(version, about = "Coordinate several agentic CLI sessions: hand out work, answer what needs you, follow everything in one place")]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {
    /// Inspect the current folder without reading file contents or changing workspace state.
    WorkspaceHealthCheck,
    /// Run the coordinator and its web desk (default).
    Serve {
        /// State folder (default %LOCALAPPDATA%\Krino).
        #[arg(long)]
        state: Option<PathBuf>,
        /// IP address to listen on (default 127.0.0.1 or KRINO_BIND; use 0.0.0.0 for Docker/LAN servers).
        #[arg(long)]
        bind: Option<IpAddr>,
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Set or update the operator access code on startup (or pass KRINO_ACCESS_CODE).
        #[arg(long)]
        access_code: Option<String>,
        /// Read the operator access code from a file (e.g. Docker/Podman secret).
        #[arg(long)]
        access_code_file: Option<PathBuf>,
        /// GitHub Copilot CLI executable (default: discovered).
        #[arg(long)]
        copilot: Option<PathBuf>,
        /// Agency executable for `agency copilot` sessions (default: discovered).
        #[arg(long)]
        agency: Option<PathBuf>,
        /// Most agents working at once.
        #[arg(long)]
        max_agents: Option<u32>,
        /// Serve HTTPS with a TLS listener (dual-stack IPv4+IPv6):
        /// the identity under <state>/tls (operator-supplied
        /// cert.pem/key.pem, else a generated self-signed pair).
        /// Without it the desk stays plain HTTP as before.
        /// KRINO_TLS=1 enables it too.
        #[arg(long)]
        tls: bool,
        /// Open the desk in the default browser.
        #[arg(long)]
        open: bool,
    },
    /// Configure or rotate the operator access code (run at install or anytime).
    Setup {
        #[arg(long)]
        state: Option<PathBuf>,
        /// Access code (at least 6 characters). If omitted, prompts interactively.
        #[arg(long)]
        access_code: Option<String>,
    },
    /// Manage Krino as an always-on native OS service (Windows Task Scheduler, systemd, launchd).
    Service {
        /// Action: install, uninstall, start, stop, or status.
        action: String,
        #[arg(long)]
        state: Option<PathBuf>,
        #[arg(long, default_value_t = 7878)]
        port: u16,
        #[arg(long, default_value = "127.0.0.1")]
        bind: String,
    },
    /// Create, list, or revoke labelled operator MCP keys so external clients can steer Krino over /mcp.
    McpKey {
        #[arg(long)]
        state: Option<PathBuf>,
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Label for the new key: which client is this for? (a-z, 0-9, - or _; 1-32 chars)
        #[arg(long)]
        label: Option<String>,
        /// List active keys with creation and last-use times; never prints secrets.
        #[arg(long)]
        list: bool,
        /// Revoke one key by label or id. With no value, revokes the key labelled "default".
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        revoke: Option<String>,
        /// Revoke every operator MCP key.
        #[arg(long)]
        revoke_all: bool,
    },
    /// Add Krino to an MCP client's config as a worker (default: Copilot CLI).
    Wire {
        #[arg(long)]
        state: Option<PathBuf>,
        #[arg(long, default_value_t = 7878)]
        port: u16,
        /// Remove the Krino entry and revoke the worker credential.
        #[arg(long)]
        remove: bool,
        /// Print the worker token and a paste-ready snippet; writes no files.
        #[arg(long)]
        print: bool,
        /// Write to this JSON MCP config instead of Copilot's (a file with an `mcpServers` object).
        #[arg(long)]
        client: Option<PathBuf>,
    },
    /// Register, list, or remove a relay machine (a krino-relay host).
    /// A machine's secret is the `krino_relay_...` key minted on the
    /// relay host with `krino-relay key --label <main-hostname>`.
    Machine {
        #[arg(long)]
        state: Option<PathBuf>,
        /// Name for the machine (e.g. "dev-box").
        #[arg(long)]
        name: Option<String>,
        /// Relay base URL: loopback http (local/test) or remote https.
        #[arg(long)]
        url: Option<String>,
        /// The krino_relay_... key from the relay host.
        #[arg(long)]
        secret: Option<String>,
        /// Read the relay key from this environment variable instead.
        #[arg(long)]
        secret_env: Option<String>,
        /// Pin the relay's self-signed certificate for https://
        /// relays: path to the relay host's <state>/tls/cert.pem.
        /// Without it a remote relay needs a publicly trusted cert.
        #[arg(long)]
        tls_cert: Option<PathBuf>,
        /// List registered machines (never prints secrets).
        #[arg(long)]
        list: bool,
        /// Remove a machine by id.
        #[arg(long)]
        remove: Option<String>,
    },
    /// Show whether Krino is running and where its state is.
    Status {
        #[arg(long)]
        state: Option<PathBuf>,
        #[arg(long, default_value_t = 7878)]
        port: u16,
    },
    /// Talk to the Krino assistant, which runs Krino for you: opens its conversation in a terminal
    /// window, or with a message, sends it and returns.
    Chat {
        /// What to tell the assistant (omit to open its conversation in a terminal).
        message: Vec<String>,
        #[arg(long)]
        state: Option<PathBuf>,
        #[arg(long, default_value_t = 7878)]
        port: u16,
    },
}

fn open_state(root: &std::path::Path) -> util::Result<store::Db> {
    store::Store::open(root)
}

fn operator_token(root: &std::path::Path) -> std::io::Result<String> {
    let path = root.join("operator.token");
    if let Ok(t) = std::fs::read_to_string(&path) {
        let t = t.trim().to_owned();
        if t.len() >= 32 {
            return Ok(t);
        }
    }
    let t = util::token();
    std::fs::write(&path, &t)?;
    Ok(t)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut term = signal(SignalKind::terminate()).ok();
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = async {
                if let Some(ref mut s) = term {
                    s.recv().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn serve(
    state: Option<PathBuf>,
    bind: Option<IpAddr>,
    port: u16,
    access_code: Option<String>,
    access_code_file: Option<PathBuf>,
    copilot: Option<PathBuf>,
    agency: Option<PathBuf>,
    max_agents: Option<u32>,
    tls: bool,
    open: bool,
) -> util::Result<()> {
    let tls = tls
        || std::env::var("KRINO_TLS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
    let bind: IpAddr = match bind {
        Some(ip) => ip,
        None => match std::env::var("KRINO_BIND").ok().filter(|s| !s.trim().is_empty()) {
            Some(raw) => raw.trim().parse().map_err(|_| util::bad(format!("Invalid KRINO_BIND IP address: {raw}")))?,
            None => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        },
    };
    let allow_remote = !bind.is_loopback();
    let operator_mcp_host = match std::env::var("KRINO_MCP_OPERATOR_HOST") {
        Ok(_) if allow_remote => return Err(bad("KRINO_MCP_OPERATOR_HOST requires a loopback bind")),
        Ok(host) => Some(web::OperatorMcpHost::parse(&host)?),
        Err(std::env::VarError::NotPresent) => None,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(bad("KRINO_MCP_OPERATOR_HOST must be an ASCII DNS hostname"));
        }
    };
    let access_code = access_code
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("KRINO_ACCESS_CODE").ok().filter(|s| !s.trim().is_empty()));
    // Absolute, because agent CLIs run in other folders and get paths into it (profiles, MCP config).
    let root = compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    if root.to_string_lossy().contains(',') {
        return Err(util::bad(format!(
            "The state folder {} has a comma in its path, and the agent CLI reads folder lists split on commas. Pass --state <folder without a comma>.",
            root.display()
        )));
    }
    std::fs::create_dir_all(&root)?;
    // One Krino per state folder: a second one must not "recover" the first one's live runs.
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(root.join("krino.lock"))?;
    if lock.try_lock().is_err() {
        return Err(util::bad(format!(
            "Krino is already running with the state in {}. Use that desk, or pass --state for a separate one.",
            root.display()
        )));
    }
    let store = open_state(&root)?;
    // Apply operator access code from --access-code / KRINO_ACCESS_CODE or --access-code-file when supplied.
    let supplied_code = match (access_code, access_code_file) {
        (Some(c), _) if !c.trim().is_empty() => Some(c),
        (_, Some(path)) => Some(std::fs::read_to_string(&path)
            .map_err(|e| util::bad(format!("Could not read access code file {}: {e}", path.display())))?),
        _ => None,
    };
    if let Some(code) = supplied_code {
        auth::set_access_code(&store, &code)?;
    }
    if allow_remote && !auth::has_access_code(&store) {
        return Err(util::bad(
            "Binding Krino to a non-loopback address requires an access code. Run `krino setup` first or set KRINO_ACCESS_CODE.",
        ));
    }
    let token = operator_token(&root)?;
    let interrupted = store.recover_interrupted()?;
    let mut patch = serde_json::json!({});
    if let Some(p) = copilot {
        patch["copilot_path"] = serde_json::json!(std::fs::canonicalize(&p).unwrap_or(p).display().to_string().trim_start_matches(r"\\?\").to_owned());
    }
    if let Some(p) = agency {
        patch["agency_path"] = serde_json::json!(std::fs::canonicalize(&p).unwrap_or(p).display().to_string().trim_start_matches(r"\\?\").to_owned());
    }
    if let Some(m) = max_agents {
        patch["max_agents"] = serde_json::json!(m);
    }
    if patch.as_object().is_some_and(|o| !o.is_empty()) {
        store.update_settings(&patch)?;
    }
    // The wizard creates the primary runtime; before that the assistant exists but points at
    // the placeholder default. Nothing here chooses a CLI on the operator's behalf.
    store.ensure_assistant(&root.join("assistant"))?;
    let tokens = Arc::new(app::Tokens::default());
    // Dual-stack where the OS supports it (one IPv6 socket serves
    // both families when the bind is unspecified), single-family for
    // a loopback bind. TLS wraps the same listener when requested.
    // One listener only: a TLS listener binds its own socket, a
    // plain listener binds the TCP socket. Both are dual-stack where
    // the OS supports it (see tls::dual_stack_listener).
    let (tcp_listener, tls_listener, port) = if tls {
        let identity = tls::load_or_create_identity(&root)?;
        let config = tls::server_config(&identity)?;
        let listener = tls::TlsListener::bind(bind, port, config).await.map_err(|e| {
            util::bad(format!("Cannot listen with TLS on {bind}:{port} ({e}). Is Krino already running? Try --port."))
        })?;
        let port = listener.local_addr()?.port();
        (None, Some(listener), port)
    } else {
        let listener = tls::dual_stack_listener(bind, port)
            .await
            .map_err(|e| util::bad(format!("Cannot listen on {bind}:{port} ({e}). Is Krino already running? Try --port.")))?;
        let port = listener.local_addr()?.port();
        (Some(listener), None, port)
    };
    let runner = runner::Runner::new(store.clone(), tokens.clone(), port);
    let (close, closing) = tokio::sync::watch::channel(false);
    let app = Arc::new(app::App {
        store: store.clone(),
        runner: runner.clone(),
        tokens,
        port,
        operator_token: token.clone(),
        stream_tickets: Default::default(),
        closing,
    });
    runner.bind_app(&app);
    let _dispatcher = runner.spawn_dispatcher();
    let host_display = if bind.is_unspecified() { "127.0.0.1".to_owned() } else { bind.to_string() };
    let scheme = if tls { "https" } else { "http" };
    let base_url = format!("{scheme}://{host_display}:{port}/");
    if tls {
        println!("TLS: serving HTTPS (identity in {}).", tls::tls_dir(&root).display());
    }
    if auth::has_access_code(&store) {
        println!("Krino is running on {bind}:{port}. Open the desk: {base_url}");
        println!("Sign in with your access code.");
    } else {
        println!("Krino is running. Open the desk: {base_url} (first-run setup) or direct local link: http://127.0.0.1:{port}/#token={token}");
    }
    println!("State: {}", root.display());
    if !interrupted.is_empty() {
        println!("{} session(s) were interrupted by the last shutdown; resume them from the desk.", interrupted.len());
    }
    if open {
        #[cfg(windows)]
        let _ = util::helper_command("cmd").args(["/C", "start", "", &base_url]).spawn();
        #[cfg(not(windows))]
        let _ = util::helper_command("xdg-open").arg(&base_url).spawn();
    }
    use std::io::Write;
    let _ = std::io::stdout().flush();
    let stop = runner.clone();
    let checkpoint_store = store.clone();
    let shutdown = async move {
        shutdown_signal().await;
        stop.shutdown();
        let _ = close.send(true); // ends open desk streams, which would otherwise hold the exit
    };
    let mut router = web::router_with_bind(app, allow_remote);
    if let Some(host) = operator_mcp_host {
        router = router.layer(axum::Extension(host));
    }
    match (tcp_listener, tls_listener) {
        (Some(listener), None) => {
            axum::serve(listener, router).with_graceful_shutdown(shutdown).await?;
        }
        (None, Some(listener)) => {
            axum::serve(listener, router).with_graceful_shutdown(shutdown).await?;
        }
        _ => unreachable!("exactly one listener is bound"),
    }
    // Flush SQLite WAL cleanly on shutdown so container/service restarts never replay large logs.
    let _ = checkpoint_store.db().execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    drop(lock);
    Ok(())
}

fn manage_machine(
    state: Option<PathBuf>,
    name: Option<String>,
    url: Option<String>,
    secret: Option<String>,
    secret_env: Option<String>,
    tls_cert: Option<PathBuf>,
    list: bool,
    remove: Option<String>,
) -> util::Result<()> {
    let root = compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    std::fs::create_dir_all(&root)?;
    let store = open_state(&root)?;
    if list {
        let machines = store.machines()?;
        if machines.is_empty() {
            println!("No relay machines registered. Add one with `krino machine --name <name> --url <http://127.0.0.1:7879|https://...> --secret <krino_relay_...>`.");
            return Ok(());
        }
        println!("{:<16} {:<36} {:<10} {}", "ID", "NAME", "HAS SECRET", "URL");
        for m in machines {
            let has = !m.secret.is_empty() || !m.secret_env.is_empty();
            println!("{:<16} {:<36} {:<10} {}", m.id, m.name, has, m.base_url);
        }
        return Ok(());
    }
    if let Some(id) = remove {
        store.delete_machine(&id, "operator")?;
        println!("Removed machine \"{id}\".");
        return Ok(());
    }
    let name = name.ok_or_else(|| bad("Pass --name for the machine"))?;
    let url = url.ok_or_else(|| bad("Pass --url for the machine (loopback http or remote https)"))?;
    let mut body = serde_json::json!({"name": name, "base_url": url});
    if let Some(s) = secret {
        body["secret"] = serde_json::json!(s);
    }
    if let Some(e) = secret_env {
        body["secret_env"] = serde_json::json!(e);
    }
    if let Some(path) = tls_cert {
        let pem = std::fs::read_to_string(&path)
            .map_err(|e| util::bad(format!("Could not read relay certificate {}: {e}", path.display())))?;
        body["tls_cert_pem"] = serde_json::json!(pem);
    }
    let m = store.create_machine(&body, "operator")?;
    println!("Registered machine \"{}\" ({}) at {}. Create a runtime with driver \"relay\" and machine_id \"{}\" to use it.", m.name, m.id, m.base_url, m.id);
    Ok(())
}

fn setup_access_code(state: Option<PathBuf>, access_code: Option<String>) -> util::Result<()> {
    let root = compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    std::fs::create_dir_all(&root)?;
    let store = open_state(&root)?;
    let code = match access_code {
        Some(c) => c,
        None => {
            use std::io::{self, Write};
            print!("Choose a Krino access code (at least 6 characters): ");
            let _ = io::stdout().flush();
            let mut line = String::new();
            io::stdin().read_line(&mut line)?;
            let first = line.trim().to_owned();
            if first.is_empty() {
                return Err(util::bad("Access code cannot be blank"));
            }
            print!("Confirm access code: ");
            let _ = io::stdout().flush();
            let mut confirm = String::new();
            io::stdin().read_line(&mut confirm)?;
            if confirm.trim() != first {
                return Err(util::bad("Access codes did not match"));
            }
            first
        }
    };
    auth::set_access_code(&store, &code)?;
    auth::revoke_all_operator_sessions(&store)?;
    println!("Access code saved in {} (salted PBKDF2 hash). Previous browser sessions were signed out.", root.display());
    Ok(())
}

fn manage_mcp_key(
    state: Option<PathBuf>,
    port: u16,
    label: Option<String>,
    list: bool,
    revoke: Option<String>,
    revoke_all: bool,
) -> util::Result<()> {
    let root = compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    std::fs::create_dir_all(&root)?;
    let store = open_state(&root)?;
    if list {
        let keys = auth::list_operator_mcp_keys(&store)?;
        if keys.is_empty() {
            println!("No active operator MCP keys. Create one with `krino mcp-key --label <client>`.");
            return Ok(());
        }
        println!("{:<24} {:<14} {:<26} {}", "LABEL", "ID", "CREATED", "LAST USED");
        for k in keys {
            let created = rfc3339(k.created_at);
            let used = k.last_used_at.map(rfc3339).unwrap_or_else(|| "never".into());
            println!("{:<24} {:<14} {:<26} {}", k.label, k.id, created, used);
        }
        return Ok(());
    }
    if revoke_all {
        let revoked = auth::revoke_all_operator_mcp_keys(&store)?;
        let detail = format!("CLI revoked {revoked} operator MCP key(s)");
        store.audit("operator", "mcp.key.revoke", "mcp", &detail)?;
        println!("Revoked {revoked} operator MCP key(s).");
        return Ok(());
    }
    if let Some(target) = revoke {
        let target = if target.trim().is_empty() { "default".to_owned() } else { target };
        if !auth::revoke_operator_mcp_key(&store, &target)? {
            return Err(bad(format!(
                "No active MCP key labelled or named \"{target}\". Run `krino mcp-key --list`."
            )));
        }
        let detail = format!("CLI revoked operator MCP key \"{target}\"");
        store.audit("operator", "mcp.key.revoke", "mcp", &detail)?;
        println!("Revoked operator MCP key \"{target}\".");
        return Ok(());
    }
    let label = label.unwrap_or_else(|| "default".to_owned());
    let (key, id) = auth::generate_operator_mcp_key(&store, &label)?;
    let detail = format!("CLI created operator MCP key \"{label}\" ({id})");
    store.audit("operator", "mcp.key.create", "mcp", &detail)?;
    let snippet = serde_json::json!({
        "mcpServers": {
            "krino": {
                "type": "http",
                "url": format!("http://127.0.0.1:{port}/mcp"),
                "headers": { "Authorization": format!("Bearer {key}") }
            }
        }
    });
    println!("Created operator MCP key \"{label}\" ({id}). It is shown once — save it in your MCP client:\n{key}\n");
    println!("MCP client config snippet:\n{}", serde_json::to_string_pretty(&snippet)?);
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Commands::Serve {
        state: None,
        bind: None,
        port: 7878,
        access_code: None,
        access_code_file: None,
        copilot: None,
        agency: None,
        max_agents: None,
        tls: false,
        open: true,
    });
    let result = match command {
        Commands::WorkspaceHealthCheck => (|| {
            let mut count = 0u64;
            for entry in std::fs::read_dir(".")? { entry?; count += 1; }
            println!("Workspace contains {count} top-level entries.");
            Ok(())
        })(),
        Commands::Serve { state, bind, port, access_code, access_code_file, copilot, agency, max_agents, tls, open } => {
            serve(state, bind, port, access_code, access_code_file, copilot, agency, max_agents, tls, open).await
        }
        Commands::Setup { state, access_code } => setup_access_code(state, access_code),
        Commands::Service { action, state, port, bind } => service::run(&action, state, port, &bind).map(|msg| println!("{msg}")),
        Commands::McpKey { state, port, label, list, revoke, revoke_all } => {
            manage_mcp_key(state, port, label, list, revoke, revoke_all)
        }
        Commands::Machine { state, name, url, secret, secret_env, tls_cert, list, remove } => {
            manage_machine(state, name, url, secret, secret_env, tls_cert, list, remove)
        }
        Commands::Wire { state, port, remove, print, client } => (|| {
            if print && remove {
                return Err(bad("--print and --remove do different things; pick one"));
            }
            let root = compat::startup_state(state)?;
            let store = open_state(&root)?;
            if print {
                eprintln!("This prints a credential. Do not paste it into a ticket, a commit or a chat.");
                println!("{}", wire::print_wire(&store, port)?);
                return Ok(());
            }
            match client {
                Some(path) => println!("{}", wire::wire_file(&store, port, remove, &path)?),
                None => println!("{}", wire::wire(&store, port, remove, &wire::copilot_home()?)?),
            }
            Ok(())
        })(),
        Commands::Status { state, port } => (|| {
            let root = compat::locate_state(state)?;
            let up = std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
            let service = crate::service::installed();
            println!("State: {}", root.display());
            if up {
                println!("Desk: running on http://127.0.0.1:{port}/");
            } else if service {
                println!("Desk: not running (service is installed; start it with `krino service start`)");
            } else {
                println!("Desk: not running (start it with `krino serve`)");
            }
            if service {
                println!("Service: installed");
            }
            if root.join("krino.db").is_file() {
                let db = rusqlite::Connection::open_with_flags(root.join("krino.db"),rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
                match store::Store::verify_audit_in(&db)? {
                    Ok(n) => println!("Audit log: {n} entries, hash chain intact."),
                    Err(id) => println!("Audit log: hash chain broken at entry {id}."),
                }
            }
            Ok(())
        })(),
        Commands::Chat { message, state, port } => chat(state, port, &message.join(" ")),
    };
    if let Err(e) = result {
        eprintln!("krino: {}", e.message);
        std::process::exit(1);
    }
}

/// POST to the running Krino with the operator token from its state folder.
fn post_local(root: &std::path::Path, port: u16, path: &str, body: &serde_json::Value) -> util::Result<serde_json::Value> {
    use std::io::{Read, Write};
    let token = std::fs::read_to_string(root.join("operator.token"))
        .map_err(|_| util::bad(format!("No Krino state in {}; start Krino with `krino serve`", root.display())))?;
    let mut s = std::net::TcpStream::connect(("127.0.0.1", port))
        .map_err(|_| util::bad(format!("Krino isn't running on port {port}; start it with `krino serve`")))?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(60)))?;
    let body = body.to_string();
    write!(
        s,
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        token.trim(),
        body.len()
    )?;
    let mut reply = String::new();
    s.read_to_string(&mut reply)?;
    let (head, rest) = reply.split_once("\r\n\r\n").unwrap_or((reply.as_str(), ""));
    let status: u16 = head.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let v: serde_json::Value = serde_json::from_str(rest.trim()).unwrap_or(serde_json::Value::Null);
    if !(200..300).contains(&status) {
        return Err(util::bad(v["message"].as_str().map(str::to_owned).unwrap_or_else(|| format!("Krino answered {status}"))));
    }
    Ok(v)
}

fn chat(state: Option<PathBuf>, port: u16, message: &str) -> util::Result<()> {
    let root = compat::locate_state(state)?;
    let db = rusqlite::Connection::open_with_flags(root.join("krino.db"),rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let assistant = store::Store::settings_in(&db)?.names().quoted_assistant();
    drop(db);
    if message.trim().is_empty() {
        post_local(&root, port, "/api/assistant/open", &serde_json::json!({}))?;
        println!("Opened the conversation with {assistant} in a new terminal window.");
    } else {
        let v = post_local(&root, port, "/api/assistant/message", &serde_json::json!({"text": message}))?;
        println!(
            "Sent to the assistant {assistant} ({}). Follow its answer on the desk: http://127.0.0.1:{port}/#/session/{}",
            match v["delivery"].as_str() {
                Some("next_tool_result") => "it's working; it reads this with its next step",
                _ => "it's on it",
            },
            v["session_id"].as_str().unwrap_or("")
        );
    }
    Ok(())
}

#[cfg(test)]
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "explicit Windows terminal journey server; requires isolated fixture arguments"]
async fn terminal_journey_host() {
    let args = std::env::args_os().skip_while(|arg| arg != "--").skip(1);
    let cli = Cli::try_parse_from(std::iter::once("krino".into()).chain(args)).unwrap();
    let Some(Commands::Serve { state: Some(state), bind, port, access_code, access_code_file, copilot: Some(copilot), agency: Some(agency),
                               max_agents, tls, open: false }) = cli.command else {
        panic!("expected an isolated serve command with explicit fake agents");
    };
    assert!(port != 0 && port != 7878);
    assert_eq!(state.canonicalize().unwrap(), std::env::current_dir().unwrap().join("state").canonicalize().unwrap());
    serve(Some(state), bind, port, access_code, access_code_file, Some(copilot), Some(agency), max_agents, tls, false).await.unwrap();
}

