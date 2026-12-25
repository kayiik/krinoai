//! Shared application state and bearer tokens.
use crate::{runner::Runner, store::Db, util::*};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Condvar, Mutex},
};

#[derive(Clone, Debug, PartialEq)]
pub enum Bound {
    /// A session token before its native run has been recorded.
    Session(String),
    /// The immutable input-receipt identity of a native process.
    Native { session: String, run: i64 },
    /// The token written into the agent CLI's own MCP config by `krino wire`.
    Wire,
    /// Operator-issued MCP steering key allowing external agents to steer Krino via MCP.
    /// The key id and label identify which client acted, without carrying the secret.
    Operator { key_id: String, label: String },
    /// A relay host's key (`krino_relay_...`). A relay can ONLY
    /// receive launches, report run status/events, and request a JIT
    /// token for an already-leased run — it has no MCP tools, no
    /// /api/auth/* access, no key rotation, and no other sessions or
    /// runs. It never authenticates to the main desk: the relay
    /// server verifies it against its own `relay_keys` table.
    Relay { key_id: String, label: String },
}

#[derive(Default)]
pub struct Tokens {
    map: Mutex<HashMap<String, TokenHandle>>,
}

struct Admission {
    state: Mutex<AdmissionState>,
    settled: Condvar,
}

struct AdmissionState {
    bound: Bound,
    closed: bool,
    active: usize,
}

#[derive(Clone)]
pub struct TokenHandle(Arc<Admission>);

pub struct CallLease {
    admission: TokenHandle,
    bound: Bound,
}

impl TokenHandle {
    pub fn admit(&self) -> Option<Arc<CallLease>> {
        let mut state = self.0.state.lock().unwrap();
        if state.closed {
            return None;
        }
        state.active += 1;
        Some(Arc::new(CallLease { admission: self.clone(), bound: state.bound.clone() }))
    }

    pub fn close(&self) {
        self.0.state.lock().unwrap().closed = true;
    }

    /// Supervisor-only: callers must release runner, Store and token-map locks first.
    pub fn drain(&self) {
        let mut state = self.0.state.lock().unwrap();
        while state.active != 0 {
            state = self.0.settled.wait(state).unwrap();
        }
    }
}

impl CallLease {
    pub fn bound(&self) -> &Bound {
        &self.bound
    }
}

impl Drop for CallLease {
    fn drop(&mut self) {
        let mut state = self.admission.0.state.lock().unwrap();
        state.active -= 1;
        if state.active == 0 {
            self.admission.0.settled.notify_all();
        }
    }
}

fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Tokens {
    pub fn mint(&self, session: &str) -> String {
        let t = token();
        self.map
            .lock()
            .unwrap()
            .insert(digest(&t), TokenHandle(Arc::new(Admission {
                state: Mutex::new(AdmissionState { bound: Bound::Session(session.to_owned()), closed: false, active: 0 }),
                settled: Condvar::new(),
            })));
        t
    }
    pub fn bind_run(&self, token: &str, session: &str, run: i64) -> Result<()> {
        let handle = {
            self.map.lock().unwrap().get(&digest(token)).cloned()
                .ok_or_else(|| conflict("PENDING_CHANGED", "The startup token was revoked"))?
        };
        // The agent can fire its first MCP call before this binding runs (on Linux the
        // process starts at once, so its handshake may already be admitted); wait briefly
        // for those pre-bind calls to finish so the handover is still clean, instead of
        // rejecting the launch. The bound is short: a handshake answers in milliseconds,
        // while genuinely still-running blocking work (see the admission tests) must keep
        // the binding refused. Never wait on a closed admission, and never hold the
        // token-map lock while waiting.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut state = handle.0.state.lock().unwrap();
        while state.active != 0 {
            if state.closed || !matches!(&state.bound, Bound::Session(id) if id.as_str() == session) {
                return Err(conflict("PENDING_CHANGED", "The startup token no longer belongs to this session"));
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return Err(conflict("PENDING_CHANGED", "The startup token no longer belongs to this session"));
            }
            let (next, timeout) = handle.0.settled.wait_timeout(state, remaining).unwrap();
            state = next;
            if timeout.timed_out() {
                return Err(conflict("PENDING_CHANGED", "The startup token no longer belongs to this session"));
            }
        }
        if state.closed || !matches!(&state.bound, Bound::Session(id) if id.as_str() == session) {
            return Err(conflict("PENDING_CHANGED", "The startup token no longer belongs to this session"));
        }
        state.bound = Bound::Native { session:session.to_owned(), run };
        Ok(())
    }
    pub fn revoke(&self, token: &str) {
        if let Some(handle) = self.map.lock().unwrap().remove(&digest(token)) {
            handle.close();
        }
    }
    pub fn lookup(&self, token: &str) -> Option<TokenHandle> {
        self.map.lock().unwrap().get(&digest(token)).cloned()
    }

    pub fn close_session(&self, session: &str) {
        self.map.lock().unwrap().retain(|_, handle| {
            let mut state = handle.0.state.lock().unwrap();
            let belongs = match &state.bound {
                Bound::Session(id) | Bound::Native { session: id, .. } => id == session,
                Bound::Wire | Bound::Operator { .. } | Bound::Relay { .. } => false,
            };
            if belongs {
                state.closed = true;
            }
            !belongs
        });
    }
}

pub struct App {
    pub store: Db,
    pub runner: Arc<Runner>,
    pub tokens: Arc<Tokens>,
    pub port: u16,
    pub operator_token: String,
    /// Stream tickets: one session's live events, short-lived, so the operator token never sits in a URL.
    pub stream_tickets: Mutex<HashMap<String, (String, i64)>>,
    /// Becomes true when Krino is shutting down, so open streams end and the server can exit.
    pub closing: tokio::sync::watch::Receiver<bool>,
}

pub type Shared = Arc<App>;

impl App {
    pub fn link(&self, session: &str) -> String {
        format!("http://127.0.0.1:{}/#/session/{session}", self.port)
    }

    pub fn stream_ticket(&self, session: &str) -> String {
        let t = token();
        let now = now_ms();
        let mut tickets = self.stream_tickets.lock().unwrap();
        tickets.retain(|_, (_, exp)| *exp > now);
        tickets.insert(digest(&t), (session.to_owned(), now + 3_600_000));
        t
    }

    pub fn ticket_allows(&self, ticket: &str, session: &str) -> bool {
        let tickets = self.stream_tickets.lock().unwrap();
        tickets
            .get(&digest(ticket))
            .is_some_and(|(s, exp)| s == session && *exp > now_ms())
    }
}

/// Constant-time-ish comparison for bearer secrets.
pub fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};

    #[test]
    fn m3_admission_revoke_closes_looked_up_handles_and_drain_counts_shared_leases() {
        let tokens = Arc::new(Tokens::default());
        let token = tokens.mint("old");
        let looked_up_before_stop = tokens.lookup(&token).unwrap();
        tokens.bind_run(&token, "old", 17).unwrap();
        let lease = looked_up_before_stop.admit().unwrap();
        assert_eq!(lease.bound(), &Bound::Native { session: "old".into(), run: 17 });
        assert!(tokens.bind_run(&token, "old", 18).is_err());
        let handler = lease.clone();
        tokens.revoke(&token);
        assert!(looked_up_before_stop.admit().is_none());
        let (entered, waiting) = mpsc::channel();
        let (finished, drain_finished) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            entered.send(()).unwrap();
            looked_up_before_stop.drain();
            finished.send(()).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(drain_finished.try_recv().is_err());
        let another_session_token = tokens.mint("other");
        assert!(tokens.lookup(&another_session_token).unwrap().admit().is_some());
        drop(lease);
        assert!(drain_finished.try_recv().is_err());
        drop(handler);
        drain_finished.recv_timeout(Duration::from_secs(5)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn bind_run_waits_for_pre_bind_calls_to_finish() {
        let tokens = Tokens::default();
        let token = tokens.mint("s");
        let handle = tokens.lookup(&token).unwrap();
        let lease = handle.admit().unwrap();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(lease);
        });
        let started = std::time::Instant::now();
        tokens.bind_run(&token, "s", 7).unwrap();
        assert!(started.elapsed() >= Duration::from_millis(100), "bind returned before the call finished");
        releaser.join().unwrap();
        assert_eq!(tokens.lookup(&token).unwrap().admit().unwrap().bound(),
            &Bound::Native { session: "s".into(), run: 7 });
    }
}
