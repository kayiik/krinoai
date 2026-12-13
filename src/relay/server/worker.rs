//! The relay child can only POST to its own loopback listener. Pending
//! calls travel to the desk in authenticated polls and disappear as soon
//! as a reply arrives. No worker request is written to the run log.
use super::*;
use axum::extract::DefaultBodyLimit;
use std::{collections::BTreeMap, sync::Weak, time::Duration};
use tokio::{sync::oneshot, task::JoinHandle};

struct Pending {
    request: Value,
    send: oneshot::Sender<Value>,
}

pub(super) struct Bridge {
    grant: WorkerGrant,
    next: u64,
    pending: BTreeMap<u64, Pending>,
    listener: JoinHandle<()>,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.listener.abort();
        // Dropping the pending senders also closes admitted HTTP requests.
    }
}

struct Local {
    store: Db,
    run: Weak<RelayRunState>,
    digest: String,
    host: String,
}

fn still_paired(store: &Db, key_id: &str) -> bool {
    store
        .db()
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM relay_keys WHERE id=?1 AND revoked_at IS NULL)",
            [key_id],
            |r| r.get(0),
        )
        .unwrap_or(false)
}

impl Bridge {
    pub(super) async fn start(
        state: &RelayState,
        run: &Arc<RelayRunState>,
        grant: WorkerGrant,
        cmd: &mut Command,
        request: &RelayRunRequest,
    ) -> std::result::Result<(Self, String), (StatusCode, Json<Value>)> {
        let unavailable = |_| {
            err(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Could not bind the worker MCP listener",
            )
        };
        let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(unavailable)?;
        let host = socket.local_addr().map_err(unavailable)?.to_string();
        let url = format!("http://{host}/mcp");
        let bearer = format!("krino_worker_{}", token());
        let local = Arc::new(Local {
            store: state.store.clone(),
            run: Arc::downgrade(run),
            digest: sha256_hex(&bearer),
            host,
        });
        let mut config = json!({"mcp": { MCP_NAME: {
            "type": "remote", "url": url, "enabled": true,
            "headers": {"Authorization": format!("Bearer {bearer}")}
        }}});
        if let Some(read_only) = grant.opencode_read_only {
            let model = request.model.as_deref().unwrap_or_default();
            let provider = model.split('/').next().unwrap_or_default();
            let base = std::env::var("OPENCODE_CONFIG_CONTENT").unwrap_or_default();
            if !base.trim().is_empty() {
                let source: Value = serde_json::from_str(&base).map_err(|_| {
                    err(
                        StatusCode::BAD_REQUEST,
                        "Invalid relay OpenCode provider configuration",
                    )
                })?;
                if let Some(selected) = source["provider"].get(provider) {
                    config["provider"] = json!({ (provider): selected });
                }
            }
            config["model"] = json!(model);
            config["small_model"] = json!(model);
            config["enabled_providers"] = json!([provider]);
            config["share"] = json!("disabled");
            config["autoupdate"] = json!(false);
            config["permission"] = json!({
                "*": "deny", "read":"allow", "list":"allow", "glob":"allow", "grep":"allow",
                "edit": if read_only { "deny" } else { "allow" },
                "external_directory":"deny", "bash":"deny", "krino_*":"allow"
            });
            // Non-interactive, private server. Keep native CLI sign-in
            // data while excluding ambient API keys, plugins and config.
            cmd.env_clear();
            for key in [
                "HOME",
                "PATH",
                "LANG",
                "USERPROFILE",
                "SYSTEMROOT",
                "TEMP",
                "TMP",
                "XDG_DATA_HOME",
                "SSL_CERT_FILE",
                "SSL_CERT_DIR",
                "NO_PROXY",
                "OPENCODE_DISABLE_MODELS_FETCH",
            ] {
                if let Some(value) = std::env::var_os(key) {
                    cmd.env(key, value);
                }
            }
            cmd.env("XDG_CONFIG_HOME", run_dir(state, &run.id).join("config"))
                .env("OPENCODE_DISABLE_PROJECT_CONFIG", "1")
                .env("OPENCODE_DISABLE_AUTOUPDATE", "1")
                .env("OPENCODE_DISABLE_DEFAULT_PLUGINS", "1")
                .env("OPENCODE_DISABLE_TELEMETRY", "1");
        }
        cmd.env("KRINO_MCP_URL", &url)
            .env("KRINO_MCP_TOKEN", &bearer)
            .env("OPENCODE_CONFIG_CONTENT", config.to_string());
        let router = Router::new()
            .route("/mcp", post(call))
            .layer(DefaultBodyLimit::max(128 * 1024))
            .with_state(local.clone());
        let expiry = grant.expires_at;
        let listener = tokio::spawn(async move {
            tokio::select! {
                _ = axum::serve(socket, router) => {}
                _ = async {
                    loop {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let Some(run) = local.run.upgrade() else { break };
                        if now_ms() >= expiry || !still_paired(&local.store, &run.key_id) {
                            abort_child(&run);
                            break;
                        }
                    }
                } => {}
            }
        });
        Ok((
            Self {
                grant,
                listener,
                pending: BTreeMap::new(),
                next: 1,
            },
            bearer,
        ))
    }

    pub(super) fn append_pending(&self, sse: &mut String) {
        if now_ms() >= self.grant.expires_at {
            return;
        }
        for (seq, pending) in &self.pending {
            if pending.send.is_closed() {
                continue;
            }
            let event = json!({"type":"worker.call","seq":seq,"grant":self.grant,"request":pending.request});
            sse.push_str("data: ");
            sse.push_str(&event.to_string());
            sse.push_str("\n\n");
        }
    }
}

async fn call(
    State(local): State<Arc<Local>>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> ApiResult {
    let token = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .unwrap_or("");
    if headers.contains_key("origin")
        || headers.get("host").and_then(|v| v.to_str().ok()) != Some(&local.host)
        || !crate::app::same_secret(&sha256_hex(token), &local.digest)
    {
        return Err(err(StatusCode::UNAUTHORIZED, "Invalid worker credential"));
    }
    let gone = || err(StatusCode::GONE, "This worker lease is no longer active");
    let run = local.run.upgrade().ok_or_else(gone)?;
    if !still_paired(&local.store, &run.key_id) {
        return Err(gone());
    }
    let (seq, receive) = {
        let mut inner = run.inner.lock().unwrap();
        let bridge = inner
            .worker
            .as_mut()
            .filter(|b| now_ms() < b.grant.expires_at)
            .ok_or_else(gone)?;
        if request["jsonrpc"] != "2.0" || !request["method"].is_string() {
            return Err(err(
                StatusCode::BAD_REQUEST,
                "Expected one JSON-RPC request",
            ));
        }
        if request.get("id").is_none() {
            return Ok(StatusCode::ACCEPTED.into_response());
        }
        bridge.pending.retain(|_, p| !p.send.is_closed());
        if bridge.pending.len() >= 8 {
            return Err(err(
                StatusCode::TOO_MANY_REQUESTS,
                "Too many pending worker calls",
            ));
        }
        let seq = bridge.next;
        bridge.next += 1;
        let (send, receive) = oneshot::channel();
        bridge.pending.insert(seq, Pending { request, send });
        (seq, receive)
    };
    match tokio::time::timeout(Duration::from_secs(45), receive).await {
        Ok(Ok(result)) => Ok(Json(result).into_response()),
        Ok(Err(_)) => Err(gone()),
        Err(_) => {
            if let Some(bridge) = &mut run.inner.lock().unwrap().worker {
                bridge.pending.remove(&seq);
            }
            Err(err(StatusCode::GATEWAY_TIMEOUT, "Worker call timed out"))
        }
    }
}

#[derive(serde::Deserialize)]
pub(super) struct Reply {
    grant: WorkerGrant,
    seq: u64,
    response: Value,
}

pub(super) async fn reply(
    State(state): State<Arc<RelayState>>,
    headers: HeaderMap,
    Path(id): Path<String>,
    Json(reply): Json<Reply>,
) -> ApiResult {
    let run = get_run_state(&state, &headers, &id)?;
    let mut inner = run.inner.lock().unwrap();
    let bridge = inner
        .worker
        .as_mut()
        .filter(|b| b.grant == reply.grant && now_ms() < b.grant.expires_at)
        .ok_or_else(|| err(StatusCode::GONE, "This worker lease is no longer active"))?;
    if !bridge
        .pending
        .get(&reply.seq)
        .is_some_and(|p| p.request["id"] == reply.response["id"])
    {
        return Err(err(StatusCode::CONFLICT, "Unknown worker request"));
    }
    let pending = bridge.pending.remove(&reply.seq).unwrap();
    let _ = pending.send.send(reply.response);
    Ok(Json(json!({"ok":true})).into_response())
}
