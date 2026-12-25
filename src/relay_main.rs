//! `krino-relay`: the relay-host binary.
//!
//! This is a second binary over the same source tree as `krino`
//! (the crate has no lib target, so the module declarations are
//! shared with `src/main.rs`). It serves the relay API on one
//! machine and mints the relay keys main Krino authenticates with.
//!
//! Usage on the relay host:
//!   krino-relay serve --state <dir> --bind 127.0.0.1 --port 7879
//!   krino-relay key --label <main-hostname>   # prints krino_relay_... once
//!   krino-relay key --list
//!   krino-relay key --revoke <label-or-id>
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
mod store;
mod tls;
mod util;
mod web;
mod worktree;

use clap::{Parser, Subcommand};
use std::{net::IpAddr, path::PathBuf};
use util::bad;

#[derive(Parser)]
#[command(version, about = "Run agent CLIs on this machine for a main Krino over the relay channel")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Serve the relay API.
    Serve {
        /// State folder for this relay host.
        #[arg(long)]
        state: Option<PathBuf>,
        /// IP address to listen on (default 127.0.0.1; use 0.0.0.0 only behind a tunnel).
        #[arg(long)]
        bind: Option<IpAddr>,
        #[arg(long, default_value_t = 7879)]
        port: u16,
        /// Serve HTTPS with a TLS listener (dual-stack IPv4+IPv6):
        /// the identity under <state>/tls (operator-supplied
        /// cert.pem/key.pem, else a generated self-signed pair).
        /// KRINO_TLS=1 enables it too.
        #[arg(long)]
        tls: bool,
    },
    /// Create, list, or revoke relay keys (`krino_relay_...`).
    /// A key is minted here, on the relay host, and pasted into the
    /// main Krino's machine record — never the other way round.
    Key {
        #[arg(long)]
        state: Option<PathBuf>,
        /// Label for the new key: which main Krino is this for? (a-z, 0-9, - or _; 1-32 chars)
        #[arg(long)]
        label: Option<String>,
        /// List active keys with creation and last-use times; never prints secrets.
        #[arg(long)]
        list: bool,
        /// Revoke one key by label or id.
        #[arg(long)]
        revoke: Option<String>,
        /// Revoke every relay key.
        #[arg(long)]
        revoke_all: bool,
    },
}

async fn serve(state: Option<PathBuf>, bind: Option<IpAddr>, port: u16, tls: bool) -> util::Result<()> {
    let bind: IpAddr = bind.unwrap_or(IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
    let tls = tls
        || std::env::var("KRINO_TLS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
    let root = compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    std::fs::create_dir_all(&root)?;
    let store = store::Store::open(&root)?;
    let id = relay::server::relay_id(&store)?;
    let state = relay::server::RelayState::new(store, root, id);
    relay::server::serve_relay(state, bind, port, tls).await
}

fn manage_key(
    state: Option<PathBuf>,
    label: Option<String>,
    list: bool,
    revoke: Option<String>,
    revoke_all: bool,
) -> util::Result<()> {
    let root = compat::startup_state(state)?;
    let root = std::path::absolute(root)?;
    std::fs::create_dir_all(&root)?;
    let store = store::Store::open(&root)?;
    if list {
        let keys = auth::list_relay_keys(&store)?;
        if keys.is_empty() {
            println!("No active relay keys. Create one with `krino-relay key --label <main-hostname>`.");
            return Ok(());
        }
        println!("{:<24} {:<14} {:<26} {}", "LABEL", "ID", "CREATED", "LAST USED");
        for k in keys {
            let created = util::rfc3339(k.created_at);
            let used = k.last_used_at.map(util::rfc3339).unwrap_or_else(|| "never".into());
            println!("{:<24} {:<14} {:<26} {}", k.label, k.id, created, used);
        }
        return Ok(());
    }
    if revoke_all {
        let revoked = auth::revoke_all_relay_keys(&store)?;
        let detail = format!("CLI revoked {revoked} relay key(s)");
        store.audit("operator", "relay.key.revoke", "relay", &detail)?;
        println!("Revoked {revoked} relay key(s).");
        return Ok(());
    }
    if let Some(target) = revoke {
        if !auth::revoke_relay_key(&store, &target)? {
            return Err(bad(format!(
                "No active relay key labelled or named \"{target}\". Run `krino-relay key --list`."
            )));
        }
        let detail = format!("CLI revoked relay key \"{target}\"");
        store.audit("operator", "relay.key.revoke", "relay", &detail)?;
        println!("Revoked relay key \"{target}\".");
        return Ok(());
    }
    let label = label.unwrap_or_else(|| "default".to_owned());
    let (key, id) = auth::generate_relay_key(&store, &label)?;
    let detail = format!("CLI created relay key \"{label}\" ({id})");
    store.audit("operator", "relay.key.create", "relay", &detail)?;
    println!("Created relay key \"{label}\" ({id}). It is shown once — save it in the main Krino's machine record:\n{key}\n");
    println!("On the main Krino, register the machine with this key as its secret, then create a runtime with driver \"relay\" pointing at that machine.");
    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let result = match cli.command {
        Commands::Serve { state, bind, port, tls } => serve(state, bind, port, tls).await,
        Commands::Key { state, label, list, revoke, revoke_all } => {
            manage_key(state, label, list, revoke, revoke_all)
        }
    };
    if let Err(e) = result {
        eprintln!("krino-relay: {}", e.message);
        std::process::exit(1);
    }
}
