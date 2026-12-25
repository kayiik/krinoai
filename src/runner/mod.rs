//! The agent host: launches agent CLI runs, follows their output, and decides what happens next.
pub mod acp;
pub mod agui;
pub(crate) mod harness;
pub mod opencode_server;
mod process;
pub mod runtime;
mod send_intents;
mod script;
pub mod profile;
pub mod prompts;

use crate::{app::{TokenHandle, Tokens}, relay::{client as relay_client, protocol::{RelayLeaseDelivery, RelayProfileFile, RelayRunRequest}}, store::*, util::*, worktree};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

/// A session's slot: reserved before the process starts, so two runs can never share a session.
struct Proc {
    steered: bool,
    /// 0 while reserved and not yet started.
    run_id: i64,
    job: Option<Arc<process::Job>>,
    live_control: Option<Arc<dyn runtime::LiveControl>>,
    interactive: bool,
    deadline: Option<i64>,
    timed_out: bool,
    admission: Option<TokenHandle>,
    draining: bool,
}

/// How a remote stop of one session ended. Pending until the remote answers; Confirmed only on a
/// success answer; Failed when the request could not be made or was refused (the remote turn may
/// still be running).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AbortState { Pending, Confirmed, Failed(String) }

/// One session's abort completion fence: no newer turn may start on the same external session
/// until the previous interrupt has settled, or it would abort the new turn instead.
struct AbortFence {
    state: Mutex<AbortState>,
    settled: std::sync::Condvar,
    /// Kept so an unconfirmed stop can be retried against the same remote session.
    ctrl: Arc<dyn runtime::LiveControl>,
    /// A failure recorded in memory while the caller held the store: written out by `flush_unpersisted`.
    unpersisted: std::sync::atomic::AtomicBool,
}

const UNCONFIRMED_STOP: &str = "The agent's remote stop was not confirmed, so its old turn may still be running. Stop the session again to retry while Krino still holds the connection; otherwise continue in a fresh session";

const NO_RETRY: &str = "No connection to that agent's turn remains (Krino restarted), so the stop cannot be retried and nothing was sent. This session stays blocked: reassign the mission or start a fresh conversation to continue in a new session";

pub struct Runner {
    store: Db,
    tokens: Arc<Tokens>,
    app: std::sync::OnceLock<std::sync::Weak<crate::app::App>>,
    port: u16,
    procs: Mutex<HashMap<String, Proc>>,
    #[cfg(all(windows, test))]
    fixture_jobs: Option<std::sync::Weak<tests::FixtureJobs>>,
    scripts_closing: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    pub(crate) script_probe_failures: std::sync::atomic::AtomicUsize,
    stopping: Mutex<HashSet<String>>,
    /// Per-session abort fences (never a global lock and never held across the network request).
    aborts: Mutex<HashMap<String, Arc<AbortFence>>>,
    /// Creating the assistant's one conversation happens once, even when two requests race.
    assistant: Mutex<()>,
    #[cfg(test)]
    before_release: Mutex<Option<BeforeRelease>>,
    #[cfg(test)]
    during_profile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_profile: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    #[cfg(test)]
    after_release: Mutex<Option<AfterRelease>>,
}

#[cfg(test)]
type BeforeRelease = Box<dyn FnOnce(&Command) + Send>;
#[cfg(test)]
type AfterRelease = Box<dyn FnOnce(i64) + Send>;

#[cfg(all(test, windows))]
pub(crate) fn quiet_test_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(program);
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    cmd
}

fn prepared_native_authority(cmd: &Command, launch: Option<&profile::Launch>, cfg: &std::path::Path,
    ceilings: Value, permissions: &str, publish: bool, interactive: bool) -> Result<Value> {
    use sha2::{Digest,Sha256};
    let mut files=vec![cfg.to_path_buf()];
    if let Some(launch)=launch {
        files.extend(launch.files.iter().cloned());
    }
    let files=files.into_iter().map(|path| {
        let digest=format!("{:x}",Sha256::digest(std::fs::read(&path)?));
        Ok(json!({"path":path,"sha256":digest}))
    }).collect::<Result<Vec<_>>>()?;
    let command=json!({
        "program":cmd.get_program().to_string_lossy(),
        "args":cmd.get_args().map(|v|v.to_string_lossy().into_owned()).collect::<Vec<_>>(),
        "env":cmd.get_envs().map(|(k,v)|(k.to_string_lossy().into_owned(),v.map(|v|v.to_string_lossy().into_owned()))).collect::<Vec<_>>(),
        "inherited_env":std::env::vars_os().filter(|(k,_)|k!=SERVER_ENV
            && k!=CLAUDE_ENV)
            .map(|(k,v)|(k.to_string_lossy().into_owned(),v.to_string_lossy().into_owned())).collect::<std::collections::BTreeMap<_,_>>(),
        "cwd":cmd.get_current_dir(),
    });
    Ok(json!({"ceilings":ceilings,"command_sha256":format!("{:x}",Sha256::digest(command.to_string().as_bytes())),
        "permissions":permissions,"allow_publish":publish,"interactive":interactive,"files":files}))
}

/// Where the agent CLIs live unless Settings name them.
pub fn find_copilot() -> Option<PathBuf> {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local).join(r"Microsoft\WinGet\Links\copilot.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    find_on_path(if cfg!(windows) { "copilot.exe" } else { "copilot" })
}

pub fn find_agency() -> Option<PathBuf> {
    if let Some(p) = find_on_path(if cfg!(windows) { "agency.exe" } else { "agency" }) {
        return Some(p);
    }
    for b in [Some(PathBuf::from(r"C:\.Tools")), std::env::var_os("APPDATA").map(PathBuf::from)]
        .into_iter()
        .flatten()
    {
        let p = b.join(r"agency\CurrentVersion\agency.exe");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn find_on_path(exe: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).map(|d| d.join(exe)).find(|p| {
        let s = p.to_string_lossy().to_lowercase();
        p.is_file() && !s.contains("copilot-shim") && !s.contains("windowsapps")
    })
}

/// Tool, model and permissions for a run: the mission's (or schedule's) own, else the agent's, else
/// the settings.
pub fn run_settings(
    settings: &Settings,
    agent: Option<&AgentRow>,
    tool: &Option<String>,
    model: &Option<String>,
    permissions: &Option<String>,
) -> Result<(String, Option<String>, String)> {
    let resolved = resolve_run_settings(settings, agent, tool, model, permissions);
    Ok((resolved.tool, resolved.model?, resolved.permissions))
}

/// Native permission flags. `publish` lifts only the `git push` denial; read-only and the
/// operator's extra deny rules stay in force. `engineering`: the agent has the engineering pack, so
/// pushing is denied unless publishing is allowed (sessions without an agent count as engineering).
pub fn permission_args(permissions: &str, extra_deny: &[String], publish: bool, engineering: bool) -> Vec<String> {
    if permissions == "autopilot" {
        return vec!["--allow-all".into()];
    }
    let mut a: Vec<String> = vec!["--allow-all-tools".into(), "--allow-all-urls".into()];
    if engineering && !publish {
        a.extend(["--deny-tool".into(), "shell(git push)".into()]);
    }
    if permissions == "read-only" {
        a.extend(["--deny-tool".into(), "write".into()]);
    }
    for d in extra_deny.iter().filter(|d| !d.trim().is_empty()) {
        a.extend(["--deny-tool".into(), d.trim().to_owned()]);
    }
    a
}

fn launch_grant_args(s: &SessionRow, settings: &Settings, grants: &RunGrants, publish: bool, engineering: bool) -> Result<Vec<String>> {
    if grants.allow_git_push || grants.allow_external_publish {
        return Err(bad("Target-scoped publication cannot be enforced by native run flags"));
    }
    let mut args = permission_args(&s.permissions, &settings.extra_deny, publish, engineering);
    args.extend(directory_grant_args(s, grants)?);
    Ok(args)
}

fn directory_grant_args(s: &SessionRow, grants: &RunGrants) -> Result<Vec<String>> {
    let mut args = vec![];
    let workspace = canonicalize_existing_dir(&s.workspace)?;
    for dir in &grants.allowed_dirs {
        if *dir != workspace {
            args.extend(["--add-dir".into(), dir.clone()]);
        }
    }
    Ok(args)
}

impl Runner {
    pub fn new(store: Db, tokens: Arc<Tokens>, port: u16) -> Arc<Self> {
        Arc::new(Self {
            store,
            tokens,
            app: Default::default(),
            port,
            procs: Mutex::new(HashMap::new()),
            #[cfg(all(windows, test))]
            fixture_jobs: None,
            scripts_closing: Default::default(),
            #[cfg(test)]
            script_probe_failures: Default::default(),
            stopping: Mutex::new(HashSet::new()),
            aborts: Mutex::new(HashMap::new()),
            assistant: Mutex::new(()),
            #[cfg(test)]
            before_release: Mutex::new(None),
            #[cfg(test)]
            during_profile: Mutex::new(None),
            #[cfg(test)]
            after_profile: Mutex::new(None),
            #[cfg(test)]
            after_release: Mutex::new(None),
        })
    }

    /// A weak link avoids a cycle. Relay worker calls run through the
    /// existing MCP handler without issuing a desk credential.
    pub fn bind_app(&self, app: &crate::app::Shared) {
        let _ = self.app.set(Arc::downgrade(app));
    }

    /// Background loop: wakes on writes or every 2 s.
    pub fn spawn_dispatcher(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let r = self.clone();
        tokio::spawn(async move {
            loop {
                let wake = r.store.wake.clone();
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                }
                let r2 = r.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Err(e) = r2.tick() {
                        eprintln!("krino: dispatcher: {e}");
                    }
                })
                .await;
            }
        })
    }

    pub fn is_running(&self, session: &str) -> bool {
        self.procs.lock().unwrap().contains_key(session)
    }

    pub fn is_draining(&self, session: &str) -> bool {
        self.procs.lock().unwrap().get(session).is_some_and(|p| p.draining)
    }

    pub fn quarantine_reason(&self, session: &str) -> Option<&'static str> {
        self.is_draining(session).then_some("Stopping: waiting for admitted Krino calls")
    }

    // Task 9 wires these reservation-safe operator controls to HTTP.
    #[allow(dead_code)]
    pub fn queue_action(&self, agent: &str, project_id: i64, revision: i64, action: &str) -> Result<Value> {
        let procs = self.procs.lock().unwrap();
        self.store.queue_action_in_store(agent, project_id, revision, action, |id| procs.contains_key(id))
    }

    #[allow(dead_code)]
    pub fn fresh_routine(&self, id: &str, revision: i64) -> Result<RoutineRow> {
        let procs = self.procs.lock().unwrap();
        self.store.fresh_routine_in_store(id, revision, |id| procs.contains_key(id))
    }

    fn fail_preparation(&self, candidate: &DispatchCandidate, reason: &str) -> Result<()> {
        match self.store.fail_queued_preparation(candidate, reason) {
            Err(error) if error.code == "APPROVAL_CONTEXT_CHANGED" => {
                self.store.hold_stale_authorized_work("task", &candidate.task.id.to_string())?;
                Ok(())
            }
            other => other,
        }
    }

    pub fn dispatch_task(self: &Arc<Self>, candidate: DispatchCandidate) -> Result<bool> {
        if self.store.hold_stale_authorized_work("task",&candidate.task.id.to_string())? { return Ok(false); }
        let id = candidate.session_id.clone();
        match self.reserve(&id, false) {
            Ok(()) => {}
            Err(e) if matches!(e.code.as_str(), "SESSION_WORKING" | "NO_AGENT_SLOT") => return Ok(false),
            Err(e) => return Err(e),
        }
        if let Err(error) = &candidate.settings.model {
            self.release(&id, 0);
            self.fail_preparation(&candidate, &error.message)?;
            return Ok(false);
        }
        let engineering = candidate.task.extra_addons.iter().any(|id| id == ENGINEERING)
            || candidate.agent.as_ref().is_none_or(|a| a.has_addon(ENGINEERING));
        // B1: a relay task never prepares its worktree locally, not
        // even here at dispatch — the relay prepares it on its own
        // host at launch time (launch_relay), and the session's
        // workspace is pointed at it then.
        let is_relay = self
            .store
            .launch_runtime(&candidate.settings.tool)
            .map(|rt| rt.driver == "relay")
            .unwrap_or(false);
        let workspace = if is_relay {
            None
        } else {
            match Self::isolated_workspace_for_dispatch(&candidate.task, engineering) {
                Ok(workspace) => workspace,
                Err(error) => {
                    self.release(&id, 0);
                    self.fail_preparation(&candidate, &format!("Worktree preparation failed: {}. Repair the project/isolation settings, then explicitly Start this mission to retry.", error.message))?;
                    return Ok(false);
                }
            }
        };
        let bound = (|| {
            // Same lock order as Stop/Open. No Store lock is held while reserving.
            let procs = self.procs.lock().unwrap();
            if self.stopping.lock().unwrap().contains(&id) {
                return Err(conflict("SESSION_STOPPED", "The startup reservation was stopped"));
            }
            let previous = match &candidate.owner {
                ConversationOwner::Standing { agent_id, workspace_id, .. } => self.store.lane(agent_id, *workspace_id)?.session_id,
                ConversationOwner::Routine { id, .. } => self.store.routine(id)?.session_id,
                ConversationOwner::Fresh => None,
            };
            if previous.as_ref().is_some_and(|old| old != &id && procs.contains_key(old)) {
                return Err(conflict("QUEUE_BUSY", "The previous conversation still owns a native reservation"));
            }
            let names = self.store.settings()?.names();
            self.store.bind_queued_task_in_workspace(&candidate, workspace.as_deref(), |task, session| prompts::routed_start(match &candidate.agent {
                Some(_) => prompts::mission_start(&names, task, session, engineering),
                None => prompts::task_start(&names, task, session),
            }, candidate.route))
        })();
        if let Err(e) = bound {
            self.release(&id, 0);
            if e.code == "APPROVAL_CONTEXT_CHANGED" {
                self.store.hold_stale_authorized_work("task",&candidate.task.id.to_string())?;
                return Ok(false);
            }
            return if matches!(e.code.as_str(), "QUEUE_BUSY" | "ROUTINE_BUSY" | "QUEUE_PAUSED" | "REVISION_CHANGED" | "SESSION_STOPPED") {
                Ok(false)
            } else { Err(e) };
        }
        let result = (|| {
            let pending = self.store.peek_pending(&id)?.ok_or_else(|| conflict("PENDING_CHANGED", "The first prompt was withdrawn"))?;
            let mut attempt = self.store.launch_attempt(&id, Some(&pending))?;
            let result = self.launch_reserved(&id, &pending.kind, &pending.prompt, pending.publish, Some(&pending), &mut attempt);
            if let Err(e) = &result {
                if !Self::expected_startup_rejection(&e.code) {
                    self.fail_launch(&id, &e.message, &attempt);
                }
            }
            result
        })();
        if let Err(e) = result {
            self.release(&id, 0);
            if Self::expected_startup_rejection(&e.code) {
                return Ok(false);
            }
            // Slice 3.5: a missing runtime for a workflow task routes
            // through the step's failure policy instead of aborting the
            // whole tick. A retry leaves the task to be re-dispatched
            // after its backoff; exhaustion persists the blocker.
            if e.code == "RUNTIME_MISSING"
                && self.store.note_workflow_runtime_missing(candidate.task.id, &e.message)?
            {
                return Ok(false);
            }
            return Err(e);
        }
        Ok(true)
    }

    fn expected_startup_rejection(code: &str) -> bool {
        matches!(code, "SESSION_WORKING" | "SESSION_STOPPING" | "REMOTE_STOP_UNCONFIRMED" | "SESSION_STOPPED" | "SESSION_HELD" | "PENDING_CHANGED" | "QUEUE_PAUSED" | "APPROVAL_CONTEXT_CHANGED")
    }

    pub fn take_tool_messages(&self, session: &str, run: Option<i64>) -> Result<(Vec<Value>, Vec<String>)> {
        let procs = self.procs.lock().unwrap();
        if procs.get(session).is_some_and(|p| (p.job.is_none() && p.live_control.is_none()) || p.steered) {
            return Ok((vec![], vec![]));
        }
        self.store.take_tool_messages(session, run)
    }

    /// Runs that count toward max agents: not interactive ones, and not the Krino assistant's, so
    /// the operator can talk to it while every slot is busy.
    fn occupied_slots(procs: &HashMap<String, Proc>, helper: Option<&str>) -> usize {
        procs.iter()
            .filter(|(id, p)| !p.interactive && helper != Some(id.as_str()))
            .count()
    }

    fn busy(&self) -> usize {
        let helper = self.store.assistant_session().ok().flatten();
        Self::occupied_slots(&self.procs.lock().unwrap(), helper.as_deref())
    }

    fn reserve(&self, session: &str, interactive: bool) -> Result<()> {
        let mut procs = self.procs.lock().unwrap();
        if procs.contains_key(session) {
            return Err(conflict("SESSION_WORKING", "That session is already working"));
        }
        // The previous turn's remote interrupt is session-wide: until it settles, a new turn on this
        // session could be the one it stops. A settled one is cleared here; a failed one stays recorded
        // in the audit and is reported by `abort_state`.
        self.flush_unpersisted();
        {
            let mut aborts = self.aborts.lock().unwrap();
            if let Some(fence) = aborts.get(session) {
                match &*fence.state.lock().unwrap() {
                    AbortState::Pending => return Err(conflict("SESSION_STOPPING", "The previous turn is still being stopped; try again in a moment")),
                    // An unconfirmed stop is ambiguous: the old turn may still be running, or the old
                    // request may still land. Only a confirmed interrupt (a retry) or the operator's
                    // acknowledgement frees the session; unrelated sessions are never held.
                    AbortState::Failed(_) => return Err(conflict("REMOTE_STOP_UNCONFIRMED", UNCONFIRMED_STOP)),
                    AbortState::Confirmed => {}
                }
                aborts.remove(session);
            }
        }
        if self.store.meta(&format!("remote-stop:{session}"))?.is_some() {
            return Err(conflict("REMOTE_STOP_UNCONFIRMED", UNCONFIRMED_STOP));
        }
        // A direct native launch can bypass the dispatcher's capacity pre-check.
        if !interactive && procs.keys().any(|id| id.starts_with("script:") || id == "harness:generic") {
            let helper = self.store.assistant_session()?;
            if helper.as_deref() != Some(session) && Self::occupied_slots(&procs,helper.as_deref()) >= self.store.settings()?.max_agents as usize {
                return Err(conflict("NO_AGENT_SLOT", "All local execution slots are occupied"));
            }
        }
        // A later Stop must not be undone by this Open's continuation.
        if interactive {
            self.store.reopen_for_terminal(session)?;
        }
        // A stop request left over from an earlier run doesn't apply to this one.
        self.stopping.lock().unwrap().remove(session);
        procs.insert(session.to_owned(), Proc { run_id: 0, job: None, live_control: None, interactive, deadline: None, timed_out: false, admission: None, draining: false, steered: false });
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn reserve_for_test(&self, session: &str) -> Result<()> {
        self.reserve(session, false)
    }

    /// Release a slot only if it still belongs to `run_id` (0 = an unstarted reservation).
    fn release(&self, session: &str, run_id: i64) {
        let parent = {
            let mut procs = self.procs.lock().unwrap();
            if procs.get(session).is_some_and(|p| p.run_id == run_id) {
                let parent = if self.stopping.lock().unwrap().contains(session) {
                    match self.stop_settled(session, run_id == 0) {
                        Ok(parent) => parent,
                        Err(e) => {
                            eprintln!("krino: finalizing Stop for {session}: {e}");
                            return;
                        }
                    }
                } else {
                    None
                };
                self.stopping.lock().unwrap().remove(session);
                procs.remove(session);
                parent
            } else {
                None
            }
        };
        if let Some(parent) = parent {
            let _ = self.maybe_wake_parent(&parent);
        }
    }

    /// Finalize a late Stop before freeing its slot, never against a newer Resume.
    fn release_after_run(&self, session: &str, run_id: i64) -> Result<bool> {
        let mut procs = self.procs.lock().unwrap();
        if !procs.get(session).is_some_and(|p| p.run_id == run_id) {
            return Ok(false);
        }
        let late_stop = self.stopping.lock().unwrap().contains(session);
        let parent = if late_stop { self.stop_settled(session, run_id == 0)? } else { None };
        self.stopping.lock().unwrap().remove(session);
        procs.remove(session);
        drop(procs);
        if let Some(parent) = parent {
            let _ = self.maybe_wake_parent(&parent);
        }
        Ok(late_stop)
    }

    /// Releasing the native thread and attaching its job share Stop's lock.
    fn attach(&self, session: &str, run_id: i64, suspended: process::Suspended, deadline: Option<i64>) -> Result<process::Owned> {
        let mut procs = self.procs.lock().unwrap();
        let stopped = self.stopping.lock().unwrap().contains(session);
        if stopped || !procs.get(session).is_some_and(|p| p.run_id == 0) {
            drop(procs);
            suspended.abandon();
            return Err(conflict("SESSION_STOPPED", "The session was stopped before the native process started"));
        }
        let interactive = procs.get(session).unwrap().interactive;
        let mut suspended = Some(suspended);
        let owned = match self.store.activate_run(session, run_id, interactive,
            || suspended.take().unwrap().resume().map_err(|e| internal(e.to_string())))
        {
            Ok(owned) => owned,
            Err(e) => {
                drop(procs);
                if let Some(suspended) = suspended {
                    suspended.abandon();
                }
                return Err(e);
            }
        };
        let p = procs.get_mut(session).unwrap();
        p.run_id = run_id;
        p.job = Some(owned.job.clone());
        #[cfg(all(windows, test))]
        if interactive {
            if let Some(fixture) = &self.fixture_jobs {
                if let Some(jobs) = fixture.upgrade() {
                    jobs.0.lock().unwrap().push(owned.job.clone());
                } else {
                    owned.job.terminate(); // The fixture already unwound.
                }
            }
        }
        p.deadline = deadline;
        Ok(owned)
    }

    /// Stop every owned run (Krino is exiting).
    pub fn shutdown(&self) {
        let procs = self.procs.lock().unwrap();
        self.scripts_closing.store(true,std::sync::atomic::Ordering::Release);
        for p in procs.values() {
            if let (false, Some(job)) = (p.interactive, &p.job) {
                job.terminate();
            }
            if let Some(ctrl) = &p.live_control {
                let _ = ctrl.abort(); // Krino is exiting: nothing later can start on the session.
            }
        }
    }

    pub(crate) fn generic_text(&self, text: &str, selection: &Value, cancelled: &std::sync::atomic::AtomicBool) -> Result<Value> {
        self.generic_text_with_cleanup(text, selection, cancelled, tempfile::TempDir::close)
    }

    pub(crate) fn generic_text_with_cleanup(&self, text: &str, selection: &Value,
        cancelled: &std::sync::atomic::AtomicBool, close: impl FnOnce(tempfile::TempDir) -> std::io::Result<()>) -> Result<Value> {
        use harness::Harness;
        use std::sync::atomic::Ordering;
        const KEY: &str = "harness:generic";
        if text.trim().is_empty() || text.len()>16384 || text.contains('\0') {
            return Err(bad("Provide 1 to 16384 bytes of nonempty text without NUL"));
        }
        let dir = tempfile::tempdir()?;
        let cwd = dir.path().join("work");
        let profile = dir.path().join("profile");
        std::fs::create_dir(&cwd)?;
        std::fs::create_dir(&profile)?;
        let (mut owned,output) = {
            let mut slots = self.procs.lock().unwrap();
            let count = Self::occupied_slots(&slots,self.store.assistant_session()?.as_deref());
            let (owned,output) = self.store.admit_text_cli(selection,|adapter,max| {
                if cancelled.load(Ordering::Acquire) || self.scripts_closing.load(Ordering::Acquire) {
                    return Err(bad("Text request cancelled"));
                }
                if slots.contains_key(KEY) || count >= max as usize {
                    return Err(conflict("NO_AGENT_SLOT","All text execution slots are occupied"));
                }
                let spec = harness::RunSpec::Text {cwd:&cwd,profile:&profile,prompt:text};
                let handle = adapter.launch(&spec,&mut |_|adapter.health_check())?;
                Ok((handle.suspended.resume()?,handle.output))
            })?;
            slots.insert(KEY.into(),Proc {run_id:0,job:Some(owned.job.clone()),live_control:None,interactive:false,
                steered:false,deadline:None,timed_out:false,admission:None,draining:false});
            (owned,output)
        };
        let stdout = owned.child.stdout.take().expect("piped text CLI output");
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            stdout.take(65537).read_to_end(&mut bytes)?;
            Ok::<_,std::io::Error>(bytes)
        });
        let deadline = std::time::Instant::now()+Duration::from_secs(120);
        let completed = loop {
            if cancelled.load(Ordering::Acquire) || self.scripts_closing.load(Ordering::Acquire)
                || std::time::Instant::now()>=deadline { break false; }
            match owned.script_root_exited() {
                Ok(true) => break true,
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
                Ok(false) => std::thread::sleep(Duration::from_millis(10)),
            }
        };
        owned.job.terminate_script();
        // A failed probe isn't evidence of exit. Keep both the worker and slot until quiescent.
        let exit = loop {
            match owned.child.try_wait().and_then(|status| match status {
                Some(code) => self.script_job_active(&owned.job).map(|active| (!active).then_some(code)),
                None => Ok(None),
            }) {
                Ok(Some(code)) => break process::exit_code(code),
                Ok(None) => std::thread::sleep(Duration::from_millis(10)),
                Err(_) => std::thread::sleep(Duration::from_millis(100)),
            }
        };
        self.procs.lock().unwrap().remove(KEY);
        close(dir)?;
        let bytes = reader.join().map_err(|_|internal("Lost text CLI output reader"))??;
        if !completed || cancelled.load(Ordering::Acquire) || self.scripts_closing.load(Ordering::Acquire) {
            return Err(bad("Text run cancelled or timed out"));
        }
        if exit != Some(0) { return Err(bad("Text CLI failed; no successful exit receipt")); }
        if bytes.len()>65536 { return Err(bad("Claude print output exceeds 64 KiB")); }
        let mut result = String::new();
        output.events(bytes.as_slice(),KEY,0,None,|events,_| {
            for event in events { if let Some(delta) = event["delta"].as_str() { result.push_str(delta); } }
        })?;
        Ok(json!({"exit_code":0,"text":result}))
    }

    #[cfg(test)]
    fn exe_for(&self, tool: &str, settings: &Settings) -> Result<PathBuf> {
        let found = match tool {
            "agency" => settings.agency_path.clone().map(PathBuf::from).or_else(find_agency),
            "copilot" => settings.copilot_path.clone().map(PathBuf::from).or_else(find_copilot),
            "opencode-acp" => settings.opencode_path.clone().map(PathBuf::from).or_else(runtime::find_opencode),
            _ => return Err(bad("Unsupported native session harness")),
        };
        match found {
            Some(p) if p.is_file() => Ok(p),
            _ => Err(bad(format!(
                "The {} CLI was not found. Set its path in Settings.",
                match tool {
                    "agency" => "Agency",
                    "opencode-acp" => "OpenCode",
                    _ => "GitHub Copilot",
                }
            ))),
        }
    }

    /// The agent whose profile a session's runs use.
    fn session_agent(&self, s: &SessionRow) -> Option<AgentRow> {
        s.agent_id.as_deref().and_then(|a| self.store.agent(a).ok())
    }

    /// Whether git-specific rules apply: the agent has the engineering pack, or there is no agent.
    fn engineering_for(&self, s: &SessionRow) -> bool {
        self.session_agent(s).is_none_or(|a| a.has_addon(ENGINEERING))
    }

    /// What an agent's runs get: its profile flags plus its permission flags, for the agent page.
    pub fn agent_preview(&self, a: &AgentRow) -> Result<Value> {
        let (input,settings) = {
            let c = self.store.db();
            (Store::profile_inputs_in(&c,a)?, Store::settings_in(&c)?)
        };
        self.composed_preview(input,&settings,&None,&None,&None)
    }

    pub(crate) fn composed_preview(&self, input: ProfileInputs, settings: &Settings, tool: &Option<String>, model: &Option<String>,
        permissions: &Option<String>) -> Result<Value> {
        let (tool, model, permissions) = run_settings(settings, Some(&input.agent), tool, model, permissions)?;
        let rt = self.store.launch_runtime(&tool)?;
        let driver = rt.driver.as_str();
        let workspace = input.agent.project.clone();
        let launch = profile::preview_snapshot(&self.store.root,input,driver,&settings.names())?;
        let mut preview = launch.preview;
        let is_autonomous = matches!(driver, "opencode-acp" | "custom-acp" | "opencode-server");
        let mut flags: Vec<String> = if is_autonomous {
            match driver {
                "opencode-acp" => vec!["opencode".into(), "acp".into(), "permission=allow (autonomous)".into()],
                "custom-acp" => {
                    let mut v = vec![rt.config["executable"].as_str().unwrap_or("(command)").to_owned()];
                    if let Some(args) = rt.config["args"].as_array() {
                        v.extend(args.iter().filter_map(|x| x.as_str().map(str::to_owned)));
                    }
                    v.push("transport=acp-stdio".into());
                    v
                }
                _ => vec![
                    format!("server={}", rt.config["url"].as_str().unwrap_or("(not configured)")),
                    "transport=http+sse (outbound-only)".into(),
                ],
            }
        } else {
            let mut f = permission_args(&permissions, &settings.extra_deny, false, launch.engineering);
            if let Some(dirs) = preview["allowed_dirs"].as_array() {
                for dir in dirs.iter().filter_map(Value::as_str).filter(|dir| Some(*dir) != workspace.as_deref()) {
                    f.extend(["--add-dir".into(),dir.to_owned()]);
                }
            }
            f
        };
        if let Some(m) = model.as_deref().filter(|m| !m.is_empty()) {
            flags.extend(["--model".into(), m.into()]);
        }
        if !is_autonomous {
            if let Some(f) = preview["flags"].as_array() {
                flags.extend(f.iter().filter_map(|x| x.as_str().map(str::to_owned)));
            }
        }
        preview["flags"] = json!(flags);
        preview["resolved_model"] = json!(model);
        preview["permissions"] = json!(if is_autonomous { "autopilot" } else { permissions.as_str() });
        preview["tool"] = json!(tool);
        preview["runtime_driver"] = json!(driver);
        preview["runtime_name"] = json!(rt.name);
        preview["capabilities"] = rt.capabilities();
        Ok(preview)
    }

    /// The Krino assistant's standing conversation, created the first time it's needed.
    pub fn assistant_conversation(&self) -> Result<SessionRow> {
        let _once = self.assistant.lock().unwrap_or_else(|e| e.into_inner());
        let assistant = self.store.settings()?.names().quoted_assistant();
        self.store.tx(Store::ensure_assistant_session_in)?
            .ok_or_else(|| conflict(
                "ASSISTANT_DISABLED",
                format!("The assistant {assistant} is missing or disabled"),
            ))
    }

    /// Sets the assistant's current conversation aside (kept as history) and starts a fresh one.
    /// Refused while the current one is working or still owes the operator anything.
    pub fn fresh_assistant_conversation(&self, expected: &str) -> Result<(SessionRow, bool)> {
        let procs = self.procs.lock().unwrap();
        let _once = self.assistant.lock().unwrap_or_else(|e| e.into_inner());
        self.store.start_fresh_assistant_session(expected, |id| procs.contains_key(id))
    }

    /// Words for the Krino assistant: the first ones start its conversation; later ones arrive with
    /// its next Krino call while it works, or resume it. Returns `(session, delivery)`.
    /// The prompt for a session's next run. A first run always gets the start prompt; for a task
    /// session whose first launch failed, what the operator queued since follows the task brief.
    #[cfg(test)]
    fn run_text(&self, op: &str, s: &SessionRow, kind: &str, prompt: &str, first: bool) -> Result<String> {
        let input=self.store.native_launch_inputs(s)?;
        let mut names = input.settings.names();
        names.operator = op.into();
        Ok(Self::snapshot_run_text(&input,&names,kind,prompt,first))
    }

    fn snapshot_run_text(input: &NativeLaunchInputs, names: &Names, kind: &str, prompt: &str, first: bool) -> String {
        let s=&input.session;
        if kind=="start" && input.conversation_route {return prompt.to_owned();}
        if kind != "start" && !first {
            return prompt.to_owned();
        }
        let agent = input.profile.as_ref().map(|p|&p.agent);
        match input.task.as_ref() {
            Some(t) => {
                let start = match &agent {
                    Some(a) => prompts::mission_start(names, t, s, a.has_addon(ENGINEERING)),
                    None => prompts::task_start(names, t, s),
                };
                let generic = [
                    prompts::resume(names, None, false),
                    prompts::resume(names, None, true),
                ];
                if kind == "start" || generic.iter().any(|g| g == prompt) {
                    start
                } else {
                    format!("{start}\n\n{prompt}")
                }
            }
            None => prompts::direct_start(names, prompt, s, agent.is_some()),
        }
    }

    /// For a task that runs isolated, the worktree branch it
    /// needs, or None when the task is not isolated. The branch name
    /// is shared by the local preparation and the relay preparation
    /// so both name worktrees the same way; only the *where* differs.
    /// Worktrees come with the engineering pack.
    fn isolated_worktree_branch(&self, s: &SessionRow) -> Result<Option<String>> {
        let Some(t) = s.task_id.map(|t| self.store.task(t)).transpose()? else { return Ok(None) };
        let engineering = t.extra_addons.iter().any(|id| id == ENGINEERING) || self.engineering_for(s);
        if t.isolation.as_deref() != Some("worktree") || !engineering {
            return Ok(None);
        }
        Ok(Some(format!("krino/t{}-{}", t.id, worktree::slug(&t.title))))
    }

    /// Local worktree preparation for dispatch (non-relay only):
    /// the folder the session must run in, or None when the task is
    /// not isolated. Relay tasks never come here.
    fn isolated_workspace_for_dispatch(t: &TaskRow, engineering: bool) -> Result<Option<String>> {
        if t.isolation.as_deref() != Some("worktree") || !engineering {
            return Ok(None);
        }
        let branch = format!("krino/t{}-{}", t.id, worktree::slug(&t.title));
        let folder = worktree::ensure(&t.workspace, &branch)
            .map_err(|e| bad(format!("Could not prepare the task's worktree ({branch}): {}", e.message)))?;
        Ok(Some(Store::canonical_folder(&folder)?))
    }

    /// Relay twin of `prepare_workspace`: for an isolated
    /// (worktree) relay task, the worktree is created on the relay
    /// host (POST /relay/v1/worktrees) in the relay-side repo, and
    /// the session is pointed at the returned path. Main never
    /// touches its own checkout. Failure here stops the launch
    /// before any run starts, exactly like the local preparation.
    /// Non-isolated relay sessions pass through unchanged.
    fn prepare_relay_workspace(&self, s: &SessionRow, rt: &crate::store::RuntimeRow) -> Result<SessionRow> {
        let endpoint = relay_client::RelayEndpoint::from_runtime(rt, Some(&self.store))?;
        let remote_dir = s
            .remote_workdir
            .clone()
            .or_else(|| self.store.workspace_remote_dir(s.workspace_id, &rt.id).ok().flatten())
            .or_else(|| endpoint.default_workdir.clone());
        if let Some(dir) = &remote_dir {
            let _ = self.store.set_remote_workdir(&s.id, dir);
        }
        let Some(branch) = self.isolated_worktree_branch(s)? else {
            return Ok(s.clone());
        };
        // A remote worktree path need not exist on the desk. Keep the
        // local project identity and use the remote path only for launch.
        let repo = if rt.worker_tools() {
            self.store.workspace_remote_dir(s.workspace_id, &rt.id)?.or_else(|| endpoint.default_workdir.clone())
                .unwrap_or_else(|| s.workspace.clone())
        } else {
            remote_dir.clone().unwrap_or_else(|| s.workspace.clone())
        };
        let path = relay_client::create_worktree(&endpoint, &repo, &branch).map_err(|e| {
            bad(format!(
                "Could not prepare the task's worktree on the relay ({branch}): {}",
                e.message
            ))
        })?;
        if rt.worker_tools() {
            self.store.set_remote_workdir(&s.id, &path)?;
        } else if path != s.workspace {
            self.store.set_session_workspace(&s.id, &path)?;
        }
        self.store.session(&s.id)
    }

    /// For a task that runs isolated, make sure its git worktree exists and the session runs in it.
    /// An isolated task never runs in the shared checkout: failure here stops the launch.
    fn prepare_workspace(&self, s: &SessionRow) -> Result<SessionRow> {
        let Some(branch) = self.isolated_worktree_branch(s)? else { return Ok(s.clone()) };
        let Some(t) = s.task_id.map(|t| self.store.task(t)).transpose()? else { return Ok(s.clone()) };
        let folder = worktree::ensure(&t.workspace, &branch)
            .map_err(|e| bad(format!("Could not prepare the task's worktree ({branch}): {}", e.message)))?;
        let folder = Store::canonical_folder(&folder)?;
        if folder != s.workspace {
            self.store.set_session_workspace(&s.id, &folder)?;
        }
        self.store.session(&s.id)
    }

    pub fn tick(self: &Arc<Self>) -> Result<()> {
        self.dispatch_send_intents()?;
        let settings = self.store.settings()?;
        let max = settings.max_agents as usize;
        self.enforce_deadlines();
        self.drain_workflow_stops()?;
        for parent in self.store.parents_with_child_results()? {
            self.maybe_wake_parent(&parent)?;
        }
        {
            let procs = self.procs.lock().unwrap();
            self.store.reconcile_routines_with_occupancy(now_ms(), |id| procs.contains_key(id))?;
            // The run state machine (ontology p.25) is advanced here, but
            // only for live runs: advance_workflow_runs_with_occupancy
            // picks up pending/running/gate/blocked runs, plus waiting
            // runs (their waits wake on an event or time out here),
            // awaiting_human runs (a saved human task settles its step
            // here) and compensating runs, which the tick finalises to
            // failed (compensated) or failed (compensation impossible,
            // escalated). Paused and failed runs move only on an operator
            // resume, and script dispatch below only claims scripts of
            // running/gate runs, so pausing a run stops new work from
            // starting without killing a CLI call already in flight
            // (pre-emption at a safe point is a later slice). See
            // validate_run_transition in store/workflow_runs.rs.
            self.store.advance_workflow_runs_with_occupancy(now_ms(), |id| procs.contains_key(id))?;
            // Slice 3.7: overdue human tasks — remind/escalate stay in
            // awaiting_human, pause pauses the run, cancel cancels it.
            if let Err(error) = self.store.sweep_overdue_human_tasks(now_ms()) {
                eprintln!("krino: overdue human task sweep failed: {}", error.message);
            }
            // Slice 3.9: the event bus — deliver due internal events
            // to workflow triggers (completion, gate resolution,
            // overdue, operator injection). Waits already woke in the
            // advance above; this starts the runs the events trigger,
            // including runs whose triggering event arrived while the
            // store was down (their triggers were never processed).
            if let Err(error) = self.store.process_pending_triggers(now_ms()) {
                eprintln!("krino: workflow trigger sweep failed: {}", error.message);
            }
        }
        self.store.materialize_scheduled(now_ms(), &crate::clock::local::OsLocalZone)?;
        // #94: queued GitHub writebacks of accepted outcomes run off the
        // tick (network) and never touch the work itself.
        crate::store::spawn_tracker_pump(self.store.clone());
        // Slice 3.11: reconcile dispatched external intents before
        // any retry can act again — a settled receipt confirms the
        // intent, so the tick never re-executes an effect that
        // already happened.
        if let Err(error) = self.store.reconcile_dispatched_intents() {
            eprintln!("krino: reconciling dispatched external intents failed: {}", error.message);
        }
        self.dispatch_scripts(max)?;
        // 0. Operator words that reached the inbox just as a run ended go out with the next run.
        for id in self.store.sessions_with_inbox()? {
            if !self.is_running(&id) {
                self.store.inbox_to_pending(&id, |msgs| prompts::messages(&settings.names(), msgs))?;
            }
        }
        for id in self.store.sessions_with_agent_mail()? {
            if !self.is_running(&id) {
                self.store.queue_mail_wake(&id)?;
            }
        }
        // 1. Queued prompts for existing sessions (starts of new children, answers, messages, wake-ups).
        //    The prompt stays queued until its run has started. The assistant doesn't wait for a slot.
        let helper = self.store.assistant_session()?;
        for s in self.store.sessions_with_pending()? {
            if self.store.hold_stale_authorized_work("session",&s.id)? { continue; }
            if self.store.discard_ineligible_pending(&s.id)? {
                continue;
            }
            if self.busy() >= max && helper.as_deref() != Some(s.id.as_str()) {
                continue;
            }
            if self.is_running(&s.id) {
                continue;
            }
            let Some(pending) = self.store.peek_pending(&s.id)? else { continue };
            self.launch_or_fail(&s.id, &pending.kind, &pending.prompt, pending.publish, Some(&pending));
        }
        // 2. Bind ready missions only after acquiring their selected native reservation.
        for t in self.store.ready_auto_tasks()? {
            if self.store.hold_stale_authorized_work("task",&t.id.to_string())? { continue; }
            if self.busy() >= max {
                return Ok(());
            }
            if let Some(candidate) = self.store.dispatch_candidate(t.id)? {
                self.dispatch_task(candidate)?;
            }
        }
        // 3. Due schedules (legacy session/task target only; the
        // unified materialiser above already started the workflow
        // runs due workflow-target schedules owe).
        let mut schedule_error = None;
        for sc in self.store.due_schedules()?.into_iter().filter(|sc| sc.target_kind != "workflow") {
            if self.store.hold_stale_authorized_work("schedule",&sc.id)? { continue; }
            if self.busy() >= max {
                break;
            }
            let reuse = if sc.fresh() {
                None
            } else {
                sc.session_id.as_ref().and_then(|id| self.store.session(id).ok()).filter(|s| s.state != "stopped")
            };
            if let Some(s) = reuse {
                if self.is_running(&s.id) {
                    self.store.schedule_advanced(&sc.id, None)?; // overlap: skip this run
                    continue;
                }
                self.store.schedule_advanced(&sc.id, Some(&s.id))?;
                let text = prompts::direct_start(&settings.names(), &sc.prompt, &s, s.agent_id.is_some());
                self.launch_or_fail(&s.id, "schedule", &text, false, None);
                continue;
            }
            let agent = match &sc.agent_id {
                Some(id) => self.store.agent(id).ok(),
                None => self.store.default_agent()?,
            };
            let (tool, model, permissions) = match run_settings(&settings, agent.as_ref(), &sc.tool, &sc.model, &sc.permissions) {
                Ok(resolved) => resolved,
                Err(error) if matches!(error.code.as_str(),"TIER_NOT_SET_UP"|"UNKNOWN_MODEL_TIER") => {
                    self.store.hold_schedule_occurrence(&sc,&error.message)?;
                    continue;
                }
                Err(error) => { schedule_error.get_or_insert(error); continue; }
            };
            let s = self.store.create_schedule_session(NewSession {
                name: sc.name.clone(),
                workspace: sc.workspace.clone(),
                origin: "launched",
                tool,
                model,
                permissions,
                schedule_id: Some(sc.id.clone()),
                env: Some(sc.env()),
                agent_id: agent.as_ref().map(|a| a.id.clone()),
                ..Default::default()
            },&sc.id)?;
            self.store.schedule_advanced(&sc.id, Some(&s.id))?;
            let text = prompts::direct_start(&settings.names(), &sc.prompt, &s, agent.is_some());
            self.launch_or_fail(&s.id, "schedule", &text, false, None);
        }
        schedule_error.map_or(Ok(()), Err)
    }

    /// Launch, or show the failure. A queued prompt is only consumed when its run starts, so a
    /// failed launch keeps the work queued for Resume.
    fn launch_or_fail(self: &Arc<Self>, session: &str, kind: &str, text: &str, publish: bool, consumed: Option<&PendingPrompt>) {
        if let Err(e) = self.launch(session, kind, text, publish, consumed) {
            if matches!(e.code.as_str(), "TASK_CLOSED" | "TASK_REASSIGNED") {
                if let Err(cleanup) = self.store.discard_ineligible_pending(session) {
                    eprintln!("krino: retiring rejected pending work for {session}: {cleanup}");
                }
            }
        }
    }

    fn fail_launch(&self, session: &str, message: &str, attempt: &LaunchAttempt) {
        if !self.store.fail_launch_if_current(session, message, attempt).is_ok_and(|changed| changed) {
            return;
        }
        let _ = self.store.add_event(Some(session), None, json!({"type": "RUN_ERROR", "message": message}));
        // A schedule that can't even start counts the failure toward pausing itself.
        if let Ok(Some(sc)) = self.store.session(session).map(|s| s.schedule_id) {
            let _ = self.store.schedule_result(&sc, false);
        }
    }

    /// The per-run MCP config: Krino itself, plus the servers of the agent's MCP add-ons.
    fn write_mcp_config(&self, session: &str, extra: &serde_json::Map<String, Value>) -> Result<(PathBuf, String)> {
        let token = {
            let mut procs = self.procs.lock().unwrap();
            if self.stopping.lock().unwrap().contains(session) {
                return Err(conflict("SESSION_STOPPED", "The session was stopped before MCP setup"));
            }
            let p = procs.get_mut(session).ok_or_else(|| conflict("SESSION_STOPPED", "The startup reservation was released"))?;
            let token = self.tokens.mint(session);
            p.admission = self.tokens.lookup(&token);
            token
        };
        let written = (|| -> Result<PathBuf> {
            let dir = self.store.root.join("run");
            std::fs::create_dir_all(&dir)?;
            let path = dir.join(format!("{session}-{}.json", random_alnum(8)));
            let mut servers = extra.clone();
            servers.insert(MCP_NAME.into(), json!({"type": "http", "url": format!("http://127.0.0.1:{}/mcp", self.port),
                "headers": {"Authorization": format!("Bearer {token}")}, "tools": ["*"], "deferTools": "never"}));
            std::fs::write(&path, json!({"mcpServers": servers}).to_string())?;
            Ok(path)
        })();
        match written {
            Ok(path) => Ok((path, token)),
            Err(e) => {
                self.tokens.revoke(&token);
                Err(e)
            }
        }
    }

    /// The profile a session's runs get: none for a session without an agent.
    fn profile_for(&self, input: &NativeLaunchInputs) -> Result<Option<profile::Launch>> {
        #[cfg(test)]
        {
            let hook=self.during_profile.lock().unwrap().take();
            if let Some(hook)=hook {hook();}
        }
        // GitHub Connections slice: the run's connection (resolved
        // under the same lock as the rest of the launch capture)
        // becomes the shared bot identity in the instructions file.
        let github = match &input.connection_id {
            Some(id) => {
                let conn = self.store.connection(id)?;
                Some(profile::GitHubLaunchContext {
                    account_login: conn.account_login.clone().unwrap_or_else(|| conn.display_name.clone()),
                    repos: conn.repos.clone(),
                    connection_id: conn.id.clone(),
                })
            }
            None => None,
        };
        let launch=match &input.profile {
            Some(p) => {
                let names = input.settings.names();
                let name = if p.agent.is_assistant() {
                    names.quoted_assistant()
                } else {
                    p.agent.name.clone()
                };
                // Profiles branch on the driver, never on the runtime id: an instance such as
                // `agency-work` still gets Agency's plugin loading.
                let driver = self.store.launch_runtime(&input.session.tool)?.driver;
                profile::prepare_snapshot(
                    &self.store.root,
                    p,
                    &driver,
                    &names,
                    !input.first_run,
                    github.as_ref(),
                )
                .map(Some)
                .map_err(|e| bad(format!("Could not prepare {name}'s profile: {}", e.message)))
            },
            None => Ok(None),
        }?;
        #[cfg(test)]
        {
            let hook=self.after_profile.lock().unwrap().take();
            if let Some(hook)=hook {hook();}
        }
        Ok(launch)
    }

    /// GitHub Connections slice: mint (cached) the access token for
    /// a launch's connection and re-validate it at launch time —
    /// still active, agent still granted. Returns the env pairs to
    /// inject. Krino-injected only: spec.env can never carry GH_*
    /// (see `agent_env_allowed`). A revoked connection fails the
    /// launch with CONNECTION_REVOKED; the run's step stays blocked
    /// (materialisation re-checks before the next launch) rather
    /// than failing the run.
    fn github_env(&self, input: &NativeLaunchInputs) -> Result<Vec<(String, String)>> {
        let Some(conn_id) = &input.connection_id else {
            return Ok(vec![]);
        };
        let conn = self.store.connection(conn_id)?;
        if conn.status == "revoked" {
            return Err(Error::new(
                409,
                "CONNECTION_REVOKED",
                format!("Connection {conn_id} was revoked"),
            ));
        }
        if conn.status != "active" {
            return Err(Error::new(
                409,
                "CONNECTION_NOT_GRANTED",
                format!("Connection {conn_id} is {}", conn.status),
            ));
        }
        if let Some(task) = &input.task {
            if let Some(agent_id) = &task.agent_id {
                Store::validate_connection_for_agent_in(
                    &self.store.db(),
                    conn_id,
                    agent_id,
                    task.workspace_id,
                )?;
            }
        }
        let token = self.store.github_token(conn_id)?;
        Ok(vec![
            ("GH_TOKEN".into(), token.clone()),
            ("GITHUB_TOKEN".into(), token),
        ])
    }

    /// Start one headless run of a session with `prompt` and its selected queue snapshot.
    pub fn launch(self: &Arc<Self>, session: &str, kind: &str, prompt: &str, publish: bool, consumed: Option<&PendingPrompt>) -> Result<()> {
        self.reserve(session, false)?;
        let mut attempt = match self.store.launch_attempt(session, consumed) {
            Ok(attempt) => attempt,
            Err(e) => {
                self.release(session, 0);
                return Err(e);
            }
        };
        let result = self.launch_reserved(session, kind, prompt, publish, consumed, &mut attempt);
        if let Err(e) = &result {
            if e.code=="APPROVAL_CONTEXT_CHANGED" {
                if let Err(hold)=self.store.hold_launch_if_current(session,&attempt) {
                    self.release(session,0);
                    return Err(hold);
                }
            }
            if !Self::expected_startup_rejection(&e.code) {
                // Keep the reservation until failure handling finishes; a later run must not race it.
                self.fail_launch(session, &e.message, &attempt);
            }
            self.release(session, 0);
        }
        result
    }

    fn launch_reserved(self: &Arc<Self>, session: &str, kind: &str, prompt: &str, publish: bool, consumed: Option<&PendingPrompt>, attempt: &mut LaunchAttempt) -> Result<()> {
        if self.store.hold_stale_authorized_work("session",session)? {
            return Err(conflict("APPROVAL_CONTEXT_CHANGED","Approved launch authority changed; explicit recovery required"));
        }
        self.store.check_queue_activation(session)?;
        let session_row = self.store.session(session)?;
        let rt = self.store.launch_runtime(&session_row.tool)?;
        if self.store.current_task(&session_row)?.is_some_and(|t| t.requires_worker_tools) {
            rt.require_worker_tools()?;
        }
        if rt.driver == "relay" && rt.worker_tools() {
            if self.app.get().and_then(std::sync::Weak::upgrade).is_none() {
                return Err(bad("Relay worker tools require the running Krino desk"));
            }
            let endpoint = relay_client::RelayEndpoint::from_runtime(&rt, Some(&self.store))?;
            let probe = match endpoint.machine_id.as_deref() {
                Some(id) => relay_client::probe_machine(&self.store, id)?,
                None => relay_client::probe_relay(&endpoint)?,
            };
            if probe["ok"] != true || probe["worker_tools"] != true {
                return Err(bad("This relay is dispatch-only. Update krino-relay to use worker tools."));
            }
        }
        // B1: a relay run never prepares its worktree locally. The
        // relay prepares it on its own host — and it must happen
        // here, before native_launch_inputs, because the prepared
        // authority ceiling includes the session workspace: pointing
        // the session at the worktree afterwards would read as the
        // launch authority having changed. Every other driver keeps
        // the local preparation below.
        let s = if rt.driver == "relay" {
            self.prepare_relay_workspace(&session_row, &rt)?
        } else {
            self.prepare_workspace(&session_row)?
        };
        let input=self.store.native_launch_inputs(&s)?;
        match rt.driver.as_str() {
            "opencode-acp" | "custom-acp" => {
                return self.launch_acp_runtime(&s, &rt, &input, kind, prompt, consumed, attempt);
            }
            "opencode-server" => {
                return self.launch_opencode_server(&s, &rt, &input, kind, prompt, consumed, attempt);
            }
            "relay" => {
                return self.launch_relay(&s, &rt, &input, kind, prompt, consumed, attempt);
            }
            _ => {}
        }
        let settings = &input.settings;
        let exe = match runtime::resolve_cli_executable(&rt, settings) {
            Some(p) => p,
            None => return Err(bad(format!("The {} CLI was not found. Set its path in Settings → CLIs.", rt.name))),
        };
        #[cfg(windows)]
        if input.task.as_ref().is_some_and(|t| t.workflow_step_run_id.is_some()) &&
            exe.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat")) {
            return Err(bad("A workflow mission requires a native CLI executable, not a batch command"));
        }
        let adapter = harness::native(&rt.driver,&exe)?;
        let first_run = input.first_run;
        let kind = consumed.map_or(kind, |p| if first_run { "start" } else { p.kind.as_str() });
        let prompt = match consumed {
            Some(p) => Self::snapshot_run_text(&input,&settings.names(),&p.kind,&p.prompt,first_run),
            None if kind == "start" => Self::snapshot_run_text(&input,&settings.names(),kind,prompt,first_run),
            None => prompt.to_owned(),
        };
        let publish = consumed.map_or(publish, |pending| pending.publish);
        let grants = &input.grants;
        let prompt = if publish {
            format!("{prompt}\n\n{}", prompts::publish_note(&settings.names()))
        } else {
            prompt.to_owned()
        };
        let recorded = if publish && s.permissions != "autopilot" { format!("{}+publish", s.permissions) } else { s.permissions.clone() };
        let schedule = &input.schedule;
        let log_dir = self.store.root.join("logs").join(session);
        std::fs::create_dir_all(&log_dir)?;
        let log_path = log_dir.join(format!("{}.jsonl", now_ms()));
        let launch = self.profile_for(&input)?;
        let engineering = launch.as_ref().is_none_or(|l| l.engineering);
        let grant_args = launch_grant_args(&s, settings, grants, publish, engineering)?;
        let (cfg, token) = self.write_mcp_config(session, &launch.as_ref().map(|l| l.mcp.clone()).unwrap_or_default())?;
        let cleanup = || {
            self.tokens.revoke(&token);
            let _ = std::fs::remove_file(&cfg);
        };

        let mut run_env = Vec::new();
        let operator_made = schedule.as_ref().is_some_and(|sc| sc.made_by.as_deref() == Some("operator"));
        let env=s.env.as_deref().filter(|_|s.schedule_id.is_none() || schedule.is_some());
        if let Some(env) = env.and_then(|e| serde_json::from_str::<Value>(e).ok()) {
            for (k, v) in env.as_object().into_iter().flatten() {
                if let (Some(v), true) = (v.as_str(), operator_made || crate::store::agent_env_allowed(k)) {
                    run_env.push((k.clone(),v.to_owned()));
                }
            }
        }
        // GitHub Connections slice: Krino-injected only, never from
        // spec.env — agent_env_allowed already rejects GH_* there.
        run_env.extend(self.github_env(&input)?);
        let prepared_launch = (|| {
            let spec = |text| harness::RunSpec::Native {session:&s,prompt:Some(text),
                first:first_run,cfg:&cfg,grants:&grant_args,profile:launch.as_ref(),env:&run_env};
            let compact_prompt = |task: &TaskRow| -> Result<String> {
                let unsupported = || bad("Workflow launch cannot be sent losslessly: native arguments contain NUL or exceed the command-line budget");
                let start = |t:&TaskRow| match &input.profile {
                    Some(p) => prompts::mission_start(&settings.names(),t,&s,p.agent.has_addon(ENGINEERING)),
                    None => prompts::task_start(&settings.names(),t,&s),
                };
                // Replace only our own rendered mission; preserve routing, publish rules and any queued suffix.
                let tail = prompt.strip_prefix(&start(task)).ok_or_else(unsupported)?;
                let mut compact = task.clone();
                compact.brief = format!("Read the complete brief and untrusted upstream evidence with krino-state for mission {} before acting.",task.code());
                compact.done_when = Some("Use the full done_when from that mission.".into());
                Ok(format!("{}{tail}",start(&compact)))
            };
            let short = match &input.task {
                Some(task) if task.workflow_step_run_id.is_some() && !harness::workflow_command_representable(&adapter.command(&spec(&prompt))?) =>
                    Some(compact_prompt(task)?),
                _ => None,
            };
            let spec = spec(short.as_deref().unwrap_or(&prompt));
            if short.is_some() && !harness::workflow_command_representable(&adapter.command(&spec)?) {
                return Err(bad("Even with the owned mission handoff, native arguments contain NUL or exceed the command-line budget"));
            }
            let handle = adapter.launch(&spec,&mut |cmd|
                prepared_native_authority(cmd,launch.as_ref(),&cfg,input.ceilings.clone(),&recorded,publish,false))?;
            Ok((handle,short.unwrap_or(prompt)))
        })();
        let (harness::Handle {suspended,command:_cmd,attestation:prepared,output},prompt) = match prepared_launch {
            Ok(p) => p,
            Err(e) => {
                cleanup();
                return Err(e);
            }
        };
        let run_id = match self.store.start_run(session, kind, &prompt, &recorded, &log_path.to_string_lossy(), consumed) {
            Ok(id) => id,
            Err(e) => {
                suspended.abandon();
                cleanup();
                return Err(e);
            }
        };
        attempt.record_run(run_id);
        if let Err(e)=self.store.record_prepared_native_run(run_id,&prepared) {
            suspended.abandon();cleanup();return Err(self.reject_startup(run_id,e,&exe));
        }
        if let Err(e) = self.store.record_run_grants(run_id, grants) {
            suspended.abandon();
            cleanup();
            return Err(self.reject_startup(run_id, e, &exe));
        }
        if let Err(e) = self.tokens.bind_run(&token, session, run_id) {
            suspended.abandon();
            cleanup();
            return Err(self.reject_startup(run_id, e, &exe));
        }
        let deadline = schedule.as_ref().and_then(|sc| sc.max_minutes()).map(|m| now_ms() + m * 60_000);
        #[cfg(test)]
        {
            let hook=self.before_release.lock().unwrap().take();
            if let Some(hook)=hook {hook(&_cmd);}
        }
        let owned = match self.attach(session, run_id, suspended, deadline) {
            Ok(o) => o,
            Err(e) => {
                cleanup();
                return Err(self.reject_startup(run_id, e, &exe));
            }
        };
        let mut child = owned.child;
        #[cfg(test)]
        if let Some(hook) = self.after_release.lock().unwrap().take() { hook(run_id); }
        // Bookkeeping can't fail the launch now: the process runs and its reader must start.
        let _ = self.store.set_run_pid(run_id, child.id());
        let _ = self.store.add_event(Some(session), Some(run_id), json!({"type": "CUSTOM", "name": "krino.prompt",
            "value": {"kind": kind, "text": prompt, "permissions": recorded}}));
        let _ = self.store.set_activity(session, &format!("Starting ({kind})"));
        let _ = self.store.audit("krino", &format!("run.{kind}"), session, &format!("run {run_id} ({recorded})"));

        let me = self.clone();
        let sid = session.to_owned();
        std::thread::spawn(move || {
            let stderr = child.stderr.take();
            let err_path = log_path.with_extension("err");
            let err_thread = std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut e) = stderr {
                    let _ = e.read_to_end(&mut buf);
                }
                let _ = std::fs::write(&err_path, &buf);
                String::from_utf8_lossy(&buf[buf.len().saturating_sub(4000)..]).to_string()
            });
            let log = std::fs::File::create(&log_path).ok();
            if let Some(out) = child.stdout.take() {
                if let Err(e) = output.events(out,&sid,run_id,log,|events,activity| {
                    for e in events {
                        let _ = me.store.add_event(Some(&sid), Some(run_id), e);
                    }
                    if let Some(a) = activity {
                        let _ = me.store.set_activity(&sid, &a);
                    }
                }) { eprintln!("krino: reading native output for run {run_id}: {e}"); }
            }
            let receipt = harness::ExitReceipt::from_wait(child.wait());
            let stderr_tail = err_thread.join().unwrap_or_default();
            me.tokens.revoke(&token);
            let _ = std::fs::remove_file(&cfg);
            if let Err(e) = me.finish(&sid, run_id, receipt.0, &stderr_tail) {
                eprintln!("krino: finishing run {run_id}: {e}");
            }
        });
        Ok(())
    }

    /// Attach a live (non-native-job) run: the `release` closure runs
    /// inside the activation gate, exactly like [`attach`]'s resume —
    /// a suspended child is only released once activation succeeds,
    /// so a held launch never execs. Server/relay launches release
    /// nothing and pass `|| Ok(())`.
    fn attach_live<T>(&self, session: &str, run_id: i64, deadline: Option<i64>, release: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut procs = self.procs.lock().unwrap();
        let stopped = self.stopping.lock().unwrap().contains(session);
        if stopped || !procs.get(session).is_some_and(|p| p.run_id == 0) {
            return Err(conflict("SESSION_STOPPED", "The session was stopped before it started"));
        }
        let released = self.store.activate_run(session, run_id, false, release)?;
        let p = procs.get_mut(session).unwrap();
        p.run_id = run_id;
        p.deadline = deadline;
        Ok(released)
    }

    fn set_live_control(&self, session: &str, run_id: i64, control: Arc<dyn runtime::LiveControl>) {
        let mut procs = self.procs.lock().unwrap();
        if let Some(p) = procs.get_mut(session).filter(|p| p.run_id == run_id) {
            p.live_control = Some(control);
        }
    }

    /// N2: file paths a mission brief (or done_when) names as its
    /// deliverable, e.g. `relay-hello2.txt` or `src/main.rs`. The
    /// zero-MCP auto-report verifies these exist before marking the
    /// task done; a run that merely says "DONE" must not complete a
    /// mission whose file was never created. Conservative on purpose:
    /// prose words, versions (`v1.2`), URLs and absolute paths are
    /// not deliverables, and a brief naming no file verifies nothing
    /// (the auto-report then behaves as before).
    fn deliverable_names(brief: &str, done_when: Option<&str>) -> Vec<String> {
        fn looks_like_file(token: &str) -> Option<String> {
            let token = token.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | '[' | '{' | '<'));
            let token = token.trim_end_matches(|c: char| matches!(c, '`' | '"' | '\'' | '.' | ',' | ';' | ':' | ')' | ']' | '}' | '>'));
            if token.is_empty() || token.len() > 256 || token.contains("://") || token.contains('\\') || token.contains('\0') {
                return None;
            }
            if token.starts_with('/') || token.starts_with('~') || token.starts_with('.') {
                return None;
            }
            if !token.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b)) {
                return None;
            }
            if token.split('/').any(|part| part.is_empty() || part == "..") {
                return None;
            }
            let last = token.rsplit('/').next().unwrap_or(token);
            let Some(dot) = last.rfind('.') else { return None };
            let (stem, ext) = (&last[..dot], &last[dot + 1..]);
            if stem.is_empty() || ext.len() < 2 || ext.len() > 10 || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                return None;
            }
            Some(token.to_owned())
        }
        let mut text = brief.to_owned();
        if let Some(dw) = done_when {
            text.push('\n');
            text.push_str(dw);
        }
        let mut names: Vec<String> = Vec::new();
        let mut push = |name: String| {
            if names.len() < 8 && !names.contains(&name) {
                names.push(name);
            }
        };
        // Backticked spans first: `relay-hello2.txt`.
        let mut rest = text.as_str();
        while let Some(start) = rest.find('`') {
            let after = &rest[start + 1..];
            match after.find('`') {
                Some(end) => {
                    if let Some(name) = looks_like_file(&after[..end]) {
                        push(name);
                    }
                    rest = &after[end + 1..];
                }
                None => break,
            }
        }
        for token in text.split_whitespace() {
            if let Some(name) = looks_like_file(token) {
                push(name);
            }
        }
        names
    }

    fn format_deliverables_note(artifacts: &[(ArtifactRow, Option<PathBuf>)], inline_bytes: &[(ArtifactRow, Vec<u8>)]) -> String {
        let mut lines = Vec::new();
        if artifacts.iter().any(|(art, _)| art.kind == "patch")
            || inline_bytes.iter().any(|(art, _)| art.kind == "patch")
        {
            lines.push("Patch artifacts are exact changes from their producing tasks, not guaranteed complete snapshots. In a reviewed mission, lead revision patches are listed oldest to newest; previous generations are context, not the current result. If the current patch is incremental, check it together with the preceding patches against the original baseline (using a disposable comparison, not edits to the submitted work). Report inability to verify the chain or complete result as missing evidence.".to_owned());
        }
        if !artifacts.is_empty() {
            lines.push("## Upstream deliverables staged locally".to_owned());
            for (art, path) in artifacts {
                let loc = path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| art.id.clone());
                lines.push(format!("- `{}` ({}, {} bytes, sha256 `{}`, id `{}`): `{loc}`", art.name, art.kind, art.size_bytes, art.sha256, art.id));
            }
        }
        if !inline_bytes.is_empty() {
            lines.push("## Upstream deliverables".to_owned());
            for (art, bytes) in inline_bytes {
                if bytes.len() <= 32_768 {
                    if let Ok(text) = std::str::from_utf8(bytes) {
                        lines.push(format!("### {} ({}, sha256 `{}`, id `{}`)\n```\n{}\n```", art.name, art.kind, art.sha256, art.id, text));
                        continue;
                    }
                }
                lines.push(format!("- `{}` ({}, {} bytes, sha256 `{}`, id `{}`)", art.name, art.kind, art.size_bytes, art.sha256, art.id));
            }
        }
        lines.join("\n")
    }

    fn launch_acp_runtime(
        self: &Arc<Self>,
        s: &SessionRow,
        rt: &crate::store::RuntimeRow,
        input: &NativeLaunchInputs,
        kind: &str,
        prompt: &str,
        consumed: Option<&PendingPrompt>,
        attempt: &mut LaunchAttempt,
    ) -> Result<()> {
        let settings = &input.settings;
        let is_opencode = rt.driver == "opencode-acp";
        let exe = runtime::resolve_cli_executable(rt, settings).ok_or_else(|| {
            if is_opencode {
                bad(format!(
                    "OpenCode CLI not found for runtime \"{}\". Install OpenCode (>= {}) or set its executable path in Settings → Runtimes.",
                    rt.name,
                    runtime::RECOMMENDED_OPENCODE_VERSION
                ))
            } else {
                bad(format!(
                    "Executable not found for ACP runtime \"{}\". Check its command path in Settings → Runtimes.",
                    rt.name
                ))
            }
        })?;
        let first_run = input.first_run;
        let kind = consumed.map_or(kind, |p| if first_run { "start" } else { p.kind.as_str() });
        let mut prompt_text = match consumed {
            Some(p) => Self::snapshot_run_text(input, &settings.names(), &p.kind, &p.prompt, first_run),
            None if kind == "start" => Self::snapshot_run_text(input, &settings.names(), kind, prompt, first_run),
            None => prompt.to_owned(),
        };
        // Materialize upstream task artifacts into the workspace's `.krino/inputs/`.
        if let Some(task) = &input.task {
            let staging = PathBuf::from(&s.workspace).join(".krino").join("inputs");
            if let Ok(written) = self.store.materialize_upstream_artifacts(task.id, &staging) {
                if !written.is_empty() {
                    let pairs: Vec<_> = written.into_iter().map(|(a, p)| (a, Some(p))).collect();
                    let note = Self::format_deliverables_note(&pairs, &[]);
                    prompt_text.push_str("\n\n");
                    prompt_text.push_str(&note);
                }
            }
        }
        let launch = self.profile_for(input)?;
        let extra_mcp = launch.as_ref().map(|l| l.mcp.clone()).unwrap_or_default();
        let token = {
            let mut procs = self.procs.lock().unwrap();
            if self.stopping.lock().unwrap().contains(&s.id) {
                return Err(conflict("SESSION_STOPPED", "The session was stopped before ACP setup"));
            }
            let p = procs.get_mut(&s.id).ok_or_else(|| conflict("SESSION_STOPPED", "The startup reservation was released"))?;
            let token = self.tokens.mint(&s.id);
            p.admission = self.tokens.lookup(&token);
            token
        };
        let instr_path = launch.as_ref().and_then(|l| l.files.first().map(PathBuf::as_path));
        let opencode_cfg = if is_opencode {
            match runtime::write_opencode_acp_config(
                &self.store.root,
                &s.id,
                self.port,
                &token,
                &extra_mcp,
                instr_path,
            ) {
                Ok(v) => Some(v),
                Err(e) => {
                    self.tokens.revoke(&token);
                    return Err(e);
                }
            }
        } else {
            None
        };
        let cleanup_cfg = |cfg: &Option<(PathBuf, PathBuf)>| {
            if let Some((_, p)) = cfg {
                let _ = std::fs::remove_file(p);
            }
        };
        let log_dir = self.store.root.join("logs").join(&s.id);
        std::fs::create_dir_all(&log_dir)?;
        let log_path = log_dir.join(format!("{}.acp.jsonl", now_ms()));
        let recorded = s.permissions.as_str();
        let run_id = match self.store.start_run(&s.id, kind, &prompt_text, recorded, &log_path.to_string_lossy(), consumed) {
            Ok(id) => id,
            Err(e) => {
                self.tokens.revoke(&token);
                cleanup_cfg(&opencode_cfg);
                return Err(e);
            }
        };
        attempt.record_run(run_id);
        let prepared = json!({"ceilings": input.ceilings, "runtime": rt.id, "driver": rt.driver, "permissions": recorded, "allow_publish": false, "interactive": false, "files": []});
        if let Err(e) = self.store.record_prepared_native_run(run_id, &prepared) {
            self.tokens.revoke(&token);
            cleanup_cfg(&opencode_cfg);
            return Err(self.reject_startup(run_id, e, &exe));
        }
        if let Err(e) = self.tokens.bind_run(&token, &s.id, run_id) {
            self.tokens.revoke(&token);
            cleanup_cfg(&opencode_cfg);
            return Err(self.reject_startup(run_id, e, &exe));
        }
        // N6: ACP launches get the same suspension guarantee as
        // native launches (13e97d3): the child stops itself before
        // execing the agent and only runs once activation releases
        // it, so a held ACP launch cannot exec early. (On Windows
        // spawn_suspended applies CREATE_NO_WINDOW | CREATE_SUSPENDED
        // itself, so the manual creation flag is gone too.)
        let mut cmd = process::suspended_command(&exe);
        if is_opencode {
            cmd.arg("acp");
        } else if let Some(args) = rt.config["args"].as_array() {
            for a in args.iter().filter_map(Value::as_str) {
                cmd.arg(a);
            }
        }
        cmd.current_dir(&s.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some((runtime_dir, cfg_path)) = &opencode_cfg {
            runtime::apply_opencode_runtime_env(&mut cmd, runtime_dir, cfg_path);
        }
        if let Some(env_map) = rt.config["env"].as_object() {
            for (k, v) in env_map {
                if let Some(val) = v.as_str() {
                    cmd.env(k, val);
                }
            }
        }
        // GitHub Connections slice: the token reaches the ACP child
        // process as env, exactly like the native path. (A remote
        // opencode-server run gets no token env — its process is not
        // ours — but its instructions file still carries the GitHub
        // rules; see profile_for.)
        for (k, v) in self.github_env(input)? {
            cmd.env(k, v);
        }
        let suspended = match process::spawn_suspended(&mut cmd, false, true) {
            Ok(suspended) => suspended,
            Err(e) => {
                self.tokens.revoke(&token);
                cleanup_cfg(&opencode_cfg);
                return Err(self.reject_startup(run_id, internal(format!("Could not spawn {} ACP process: {e}", rt.name)), &exe));
            }
        };
        let deadline = input.schedule.as_ref().and_then(|sc| sc.max_minutes()).map(|m| now_ms() + m * 60_000);
        // Test hook at the same point as the native path's
        // before_release: a stop landing between spawn and
        // activation must abandon the suspended child unrun.
        #[cfg(test)]
        {
            let hook = self.before_release.lock().unwrap().take();
            if let Some(hook) = hook { hook(&cmd); }
        }
        // The release closure runs inside the activation gate: the
        // child only starts once the run is activated, and a failed
        // activation abandons it without it ever running (N6).
        let mut suspended = Some(suspended);
        let owned = match self.attach_live(&s.id, run_id, deadline, || {
            suspended.take().unwrap().resume().map_err(|e| internal(e.to_string()))
        }) {
            Ok(owned) => owned,
            Err(e) => {
                if let Some(suspended) = suspended {
                    suspended.abandon();
                }
                self.tokens.revoke(&token);
                cleanup_cfg(&opencode_cfg);
                return Err(self.reject_startup(run_id, e, &exe));
            }
        };
        // Keep the job so stop/shutdown can terminate the whole tree,
        // like native runs; the ACP driver takes the plain child.
        let job = owned.job.clone();
        let child = match process::into_std_child(owned.child) {
            Some(child) => child,
            None => {
                job.terminate();
                self.tokens.revoke(&token);
                cleanup_cfg(&opencode_cfg);
                return Err(self.reject_startup(run_id, internal("ACP launch did not produce a plain child process"), &exe));
            }
        };
        self.procs.lock().unwrap().get_mut(&s.id).map(|p| p.job = Some(job));
        let _ = self.store.set_run_pid(run_id, child.id());
        let _ = self.store.add_event(Some(&s.id), Some(run_id), json!({"type": "CUSTOM", "name": "krino.prompt",
            "value": {"kind": kind, "text": prompt_text, "permissions": recorded}}));
        let _ = self.store.set_activity(&s.id, &format!("Starting {} ({kind})", rt.name));
        let _ = self.store.audit("krino", &format!("run.{kind}"), &s.id, &format!("run {run_id} ({})", rt.id));

        let mcp_servers = vec![json!({
            "type": "http",
            "name": MCP_NAME,
            "url": format!("http://127.0.0.1:{}/mcp", self.port),
            "headers": [{"name": "Authorization", "value": format!("Bearer {token}")}],
        })];
        let me = self.clone();
        let sid = s.id.clone();
        let cwd = s.workspace.clone();
        let existing_ext = s.external_session_id.clone();
        let cfg_cleanup_path = opencode_cfg.map(|(_, p)| p);
        std::thread::spawn(move || {
            let log = std::fs::File::create(&log_path).ok();
            let outcome = acp::run_acp_turn(
                child,
                acp::AcpTurnRequest {
                    krino_session: &sid,
                    run_id,
                    cwd: &cwd,
                    prompt: &prompt_text,
                    existing_external_id: existing_ext.as_deref(),
                    mcp_servers,
                },
                log,
                |ctrl| me.set_live_control(&sid, run_id, ctrl),
                |ext| { let _ = me.store.set_external_session_id(&sid, ext); },
                |events, activity| {
                    for e in events {
                        let _ = me.store.add_event(Some(&sid), Some(run_id), e);
                    }
                    if let Some(a) = activity {
                        let _ = me.store.set_activity(&sid, &a);
                    }
                },
            );
            me.tokens.revoke(&token);
            if let Some(p) = cfg_cleanup_path {
                let _ = std::fs::remove_file(p);
            }
            let (code, err_text) = match outcome {
                Ok(out) => (out.exit_code, out.error.unwrap_or_default()),
                Err(e) => (Some(1), e.message),
            };
            if let Err(e) = me.finish(&sid, run_id, code, &err_text) {
                eprintln!("krino: finishing ACP run {run_id}: {e}");
            }
        });
        Ok(())
    }

    fn launch_opencode_server(
        self: &Arc<Self>,
        s: &SessionRow,
        rt: &crate::store::RuntimeRow,
        input: &NativeLaunchInputs,
        kind: &str,
        prompt: &str,
        consumed: Option<&PendingPrompt>,
        attempt: &mut LaunchAttempt,
    ) -> Result<()> {
        let endpoint = opencode_server::OpenCodeEndpoint::from_runtime(rt)?;
        let remote_dir = s
            .remote_workdir
            .clone()
            .or_else(|| self.store.workspace_remote_dir(s.workspace_id, &rt.id).ok().flatten())
            .or_else(|| self.store.workspace_remote_dir(s.workspace_id, "opencode-server").ok().flatten())
            .or_else(|| endpoint.default_workdir.clone());
        if let Some(dir) = &remote_dir {
            let _ = self.store.set_remote_workdir(&s.id, dir);
        }
        let first_run = input.first_run;
        let kind = consumed.map_or(kind, |p| if first_run { "start" } else { p.kind.as_str() });
        let mut prompt_text = if kind == "start" {
            if let Some(task) = &input.task {
                let mut parts = vec![format!("Mission {}: {}", task.code(), task.title)];
                if let Some(dir) = &remote_dir {
                    parts.push(format!("Working directory: {dir}"));
                }
                if !task.brief.trim().is_empty() {
                    parts.push(task.brief.trim().to_owned());
                }
                if let Some(dw) = task.done_when.as_deref().filter(|d| !d.trim().is_empty()) {
                    parts.push(format!("Done when: {}", dw.trim()));
                }
                if task.requires_evidence() {
                    parts.push(task.criteria_prompt());
                }
                parts.push("Work directly in your local workspace with your own tools, then reply with your final result and evidence.".into());
                parts.join("\n\n")
            } else {
                consumed.map(|p| p.prompt.clone()).unwrap_or_else(|| prompt.to_owned())
            }
        } else {
            consumed.map(|p| p.prompt.clone()).unwrap_or_else(|| prompt.to_owned())
        };
        // Include upstream deliverables inline for remote machines that don't share local disks.
        if let Some(task) = &input.task {
            if let Ok(items) = self.store.upstream_artifacts(task.id) {
                if !items.is_empty() {
                    let note = Self::format_deliverables_note(&[], &items);
                    prompt_text.push_str("\n\n");
                    prompt_text.push_str(&note);
                }
            }
        }
        let system_prompt = input.profile.as_ref().map(|p| {
            let mut body = format!("# {}\n\n{}\n", p.agent.name, p.agent.role);
            if !p.agent.instructions.trim().is_empty() {
                body.push_str("\n## Instructions\n\n");
                body.push_str(&p.agent.instructions);
                body.push('\n');
            }
            body
        });
        let log_dir = self.store.root.join("logs").join(&s.id);
        std::fs::create_dir_all(&log_dir)?;
        let log_path = log_dir.join(format!("{}.server.jsonl", now_ms()));
        let recorded = s.permissions.as_str();
        let run_id = self.store.start_run(&s.id, kind, &prompt_text, recorded, &log_path.to_string_lossy(), consumed)?;
        attempt.record_run(run_id);
        let prepared = json!({"ceilings": input.ceilings, "runtime": rt.id, "driver": "opencode-server", "server": endpoint.url, "permissions": recorded, "allow_publish": false, "interactive": false, "files": []});
        if let Err(e) = self.store.record_prepared_native_run(run_id, &prepared) {
            return Err(self.reject_startup(run_id, e, std::path::Path::new(&endpoint.url)));
        }
        let deadline = input.schedule.as_ref().and_then(|sc| sc.max_minutes()).map(|m| now_ms() + m * 60_000);
        if let Err(e) = self.attach_live(&s.id, run_id, deadline, || Ok(())) {
            return Err(self.reject_startup(run_id, e, std::path::Path::new(&endpoint.url)));
        }
        let _ = self.store.add_event(Some(&s.id), Some(run_id), json!({"type": "CUSTOM", "name": "krino.prompt",
            "value": {"kind": kind, "text": prompt_text, "permissions": recorded}}));
        let _ = self.store.set_activity(&s.id, &format!("Sending to {} ({kind})", rt.name));
        let _ = self.store.audit("krino", &format!("run.{kind}"), &s.id, &format!("run {run_id} ({})", rt.id));

        let me = self.clone();
        let sid = s.id.clone();
        let title = s.name.clone();
        let model = s.model.clone();
        let existing_ext = s.external_session_id.clone();
        let workspace_id = s.workspace_id;
        let task_id = s.task_id;
        let rt_id = rt.id.clone();
        std::thread::spawn(move || {
            let outcome = opencode_server::run_server_turn(
                opencode_server::ServerTurnRequest {
                    endpoint: &endpoint,
                    krino_session: &sid,
                    run_id,
                    title: &title,
                    directory: remote_dir.as_deref(),
                    system: system_prompt.as_deref(),
                    prompt: &prompt_text,
                    model: model.as_deref(),
                    existing_external_id: existing_ext.as_deref(),
                },
                |ctrl| me.set_live_control(&sid, run_id, ctrl),
                |ext| { let _ = me.store.set_external_session_id(&sid, ext); },
                |events, activity| {
                    for e in events {
                        let _ = me.store.add_event(Some(&sid), Some(run_id), e);
                    }
                    if let Some(a) = activity {
                        let _ = me.store.set_activity(&sid, &a);
                    }
                },
            );
            let (code, err_text) = match outcome {
                Ok(out) => {
                    // Persist any remote session diff as a Krino Artifact deliverable.
                    let mut refs: Vec<Value> = Vec::new();
                    let mut patch_receipt = None;
                    if let Some(patch) = out.diff_patch.as_deref().filter(|p| !p.trim().is_empty()) {
                        let name = task_id.map(|id| format!("T-{id}.patch")).unwrap_or_else(|| format!("{sid}.patch"));
                        if let Ok(art) = me.store.save_artifact(
                            workspace_id,
                            task_id,
                            Some(&sid),
                            &name,
                            "patch",
                            "text/x-diff",
                            patch.as_bytes(),
                            &rt_id,
                        ) {
                            patch_receipt = Some(format!("Krino native patch receipt: {} (id {}, sha256 {}; native diff; may be incremental).",
                                art.name, art.id, art.sha256));
                            refs.push(json!({"kind": "file", "label": format!("Patch artifact {}", art.id), "value": art.name}));
                        }
                    }
                    // N2: verify the brief-named deliverable exists
                    // on the server host before auto-reporting done —
                    // same rule as the relay path (a run that says
                    // DONE without creating the file fails instead of
                    // completing the mission). A brief naming no file
                    // verifies nothing.
                    let mut verify_error: Option<String> = None;
                    if out.exit_code == Some(0) && !out.aborted {
                        if let Some(tid) = task_id {
                            if let Ok(task) = me.store.task(tid) {
                                if task.status == "active" {
                                    for name in Self::deliverable_names(&task.brief, task.done_when.as_deref()) {
                                        match opencode_server::file_exists(&endpoint, &name, remote_dir.as_deref()) {
                                            Ok(true) => {}
                                            Ok(false) => {
                                                verify_error = Some(format!("claimed deliverable {name} not found on the OpenCode server host"));
                                                break;
                                            }
                                            Err(e) => {
                                                verify_error = Some(format!("could not verify claimed deliverable {name} on the OpenCode server host: {}", e.message));
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Outbound-only zero-MCP completion: if the mission is still active and the turn
                    // completed with a substantive answer, record its report automatically.
                    if out.exit_code == Some(0) && !out.aborted && verify_error.is_none() && !out.final_text.trim().is_empty() {
                        if let Some(tid) = task_id {
                            if let Ok(task) = me.store.task(tid) {
                                if task.status == "active" {
                                    let refs_val = (!refs.is_empty()).then_some(Value::Array(refs));
                                    // The step output/decision pins this report.
                                    // Include the exact native patch digest, not
                                    // just a mutable filename or a lead assertion.
                                    let report = patch_receipt.as_ref().map_or_else(
                                        || out.final_text.trim().to_owned(),
                                        |receipt| format!("{receipt}\n\n{}", out.final_text.trim()),
                                    );
                                    if let Ok(done) = me.store.report_task_with_proof(
                                        tid,
                                        Some(&sid),
                                        &report,
                                        Some(ReportOutcome::Completed),
                                        refs_val.as_ref(),
                                        None,
                                        None,
                                    ) {
                                        me.on_task_completed(&done);
                                    }
                                }
                            }
                        }
                    }
                    match verify_error {
                        Some(message) => (Some(1), message),
                        None => (out.exit_code, out.error.unwrap_or_default()),
                    }
                }
                Err(e) => (Some(1), e.message),
            };
            if let Err(e) = me.finish(&sid, run_id, code, &err_text) {
                eprintln!("krino: finishing OpenCode server run {run_id}: {e}");
            }
        });
        Ok(())
    }

    /// Launch one turn on a relay host, cloned from
    /// [`launch_opencode_server`] (`launch_opencode_server`): same
    /// mission prompt shape, same start_run / attach_live /
    /// set_live_control / finish flow, same diff-as-artifact +
    /// auto-report tail. Differences, all deliberate:
    /// - the run is *dispatched* synchronously here (POST /runs)
    ///   so a relay that cannot take the launch fails fast, before
    ///   the thread starts streaming events;
    /// - the child runs with exactly the leased argv/env/flags, and
    ///   the relay returns the sha256 of every profile file it
    ///   wrote, recorded via `record_prepared_native_run`;
    /// - a GitHub token, when the run works through a connection,
    ///   is minted fresh per lease by `github_token_for_lease`
    ///   (never the shared cache, never OAuth in v1) and travels
    ///   only inside the lease delivery;
    /// - collaborative runs use worker-only MCP and require explicit reports.
    fn launch_relay(
        self: &Arc<Self>,
        s: &SessionRow,
        rt: &crate::store::RuntimeRow,
        input: &NativeLaunchInputs,
        kind: &str,
        prompt: &str,
        consumed: Option<&PendingPrompt>,
        attempt: &mut LaunchAttempt,
    ) -> Result<()> {
        let endpoint = relay_client::RelayEndpoint::from_runtime(rt, Some(&self.store))?;
        let collaborative = rt.worker_tools();
        let project_id = input.task.as_ref().map_or(s.workspace_id, |t| t.workspace_id);
        let remote_dir = s
            .remote_workdir
            .clone()
            .or_else(|| self.store.workspace_remote_dir(s.workspace_id, &rt.id).ok().flatten())
            .or_else(|| endpoint.default_workdir.clone());
        if let Some(dir) = &remote_dir {
            let _ = self.store.set_remote_workdir(&s.id, dir);
        }
        // A collaborative relay keeps the worktree in remote_workdir.
        // The legacy dispatch path keeps it in the session workspace.
        let isolated = self.isolated_worktree_branch(s)?.is_some();
        let workdir = if isolated && !collaborative { Some(&s.workspace) } else { remote_dir.as_ref() };
        let opencode = rt.config["adapter"] == "opencode";
        if opencode {
            rt.check_opencode_relay_assignment(workdir.map(|p| p.as_str()), s.model.as_deref())?;
            if !input.grants.allowed_dirs.is_empty() || !input.settings.extra_deny.is_empty()
                || input.connection_id.is_some() || consumed.is_some_and(|p| p.publish) {
                return Err(bad("The restricted OpenCode relay adapter cannot accept extra directories, custom CLI deny rules, GitHub connections or publication grants"));
            }
        }
        let first_run = input.first_run;
        let kind = consumed.map_or(kind, |p| if first_run { "start" } else { p.kind.as_str() });
        let mut prompt_text = if kind == "start" {
            if let Some(task) = &input.task {
                let mut parts = vec![format!("Mission {}: {}", task.code(), task.title)];
                if let Some(dir) = workdir {
                    parts.push(format!("Working directory: {dir}"));
                }
                if !task.brief.trim().is_empty() {
                    parts.push(task.brief.trim().to_owned());
                }
                if let Some(dw) = task.done_when.as_deref().filter(|d| !d.trim().is_empty()) {
                    parts.push(format!("Done when: {}", dw.trim()));
                }
                if task.requires_evidence() {
                    parts.push(task.criteria_prompt());
                }
                parts.push("Work directly in the working directory above with your own tools, then reply with your final result and evidence.".into());
                parts.join("\n\n")
            } else {
                consumed.map(|p| p.prompt.clone()).unwrap_or_else(|| prompt.to_owned())
            }
        } else {
            consumed.map(|p| p.prompt.clone()).unwrap_or_else(|| prompt.to_owned())
        };
        // Include upstream deliverables inline for relay hosts that don't share local disks.
        if let Some(task) = &input.task {
            if let Ok(mut items) = self.store.upstream_artifacts(task.id) {
                items.retain(|(artifact, _)| artifact.workspace_id == project_id);
                if !items.is_empty() {
                    let note = Self::format_deliverables_note(&[], &items);
                    prompt_text.push_str("\n\n");
                    prompt_text.push_str(&note);
                }
            }
        }
        // There is no separate system channel
        // on the relay, so the agent's system prompt is inlined in
        // the turn prompt (the profile files carry the same
        // instructions for CLIs that read them). N3: the brief goes
        // FIRST — the v1 relay protocol is first-line-only for the
        // prompt, so a CLI that only reads line 1 must see the
        // mission, not the "# Relay Writer" profile header. The
        // profile header and instructions follow after the brief.
        if let Some(p) = &input.profile {
            let mut body = format!("# {}\n\n{}\n", p.agent.name, p.agent.role);
            if !p.agent.instructions.trim().is_empty() {
                body.push_str("\n## Instructions\n\n");
                body.push_str(&p.agent.instructions);
                body.push('\n');
            }
            prompt_text = format!("{prompt_text}\n\n{body}");
        }
        if collaborative {
            let prefix = if opencode { "krino_" } else { "" };
            prompt_text.push_str(&format!(
                "\n\nKrino worker tools are connected for this turn. Call {prefix}state first. Use {prefix}update for progress, {prefix}delegate and {prefix}message for teamwork. Call {prefix}report with your evidence to finish a mission, or {prefix}publish_questions if you need a decision. End your turn after reporting or asking."
            ));
        }
        let settings = &input.settings;
        let grants = &input.grants;
        let publish = consumed.map_or(false, |p| p.publish);
        let launch = self.profile_for(input)?;
        let engineering = launch.as_ref().is_none_or(|l| l.engineering);
        let grant_args = launch_grant_args(s, settings, grants, publish, engineering)?;
        // Profile files travel in the lease (content + sha256); the
        // relay writes them, hashes what it wrote, and returns the
        // hashes for the prepared-run record. MCP credentials stay on the relay.
        let mut profile_files = Vec::new();
        if let Some(launch) = &launch {
            for (i, path) in launch.files.iter().enumerate() {
                let content = std::fs::read_to_string(path).unwrap_or_default();
                let base = path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| format!("profile-{i}"));
                let name = if profile_files.iter().any(|f: &RelayProfileFile| f.path == base) {
                    format!("{i}-{base}")
                } else {
                    base
                };
                if content.is_empty() {
                    continue;
                }
                profile_files.push(RelayProfileFile::new(name, content)?);
            }
        }
        let cli = rt.config["cli"]
            .as_str()
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .ok_or_else(|| bad(format!("Relay runtime \"{}\" needs a \"cli\" (the agent command on the relay host)", rt.name)))?
            .to_owned();
        let mut argv = vec![cli];
        if opencode {
            let model = s.model.clone().ok_or_else(|| bad("Choose a provider/model for OpenCode"))?;
            argv.extend(["run".into(), "--standalone".into(), "--model".into(), model]);
        } else {
            argv.extend(grant_args.iter().cloned());
        }
        // Session env, operator-made or agent-allowed only — exactly
        // like the native path. GH_* can never come from spec.env.
        let mut run_env: Vec<(String, String)> = Vec::new();
        let operator_made = input.schedule.as_ref().is_some_and(|sc| sc.made_by.as_deref() == Some("operator"));
        if let Some(env) = s.env.as_deref().filter(|_| s.schedule_id.is_none() || input.schedule.is_some()).and_then(|e| serde_json::from_str::<Value>(e).ok()) {
            for (k, v) in env.as_object().into_iter().flatten() {
                if let (Some(v), true) = (v.as_str(), operator_made || crate::store::agent_env_allowed(k)) {
                    run_env.push((k.clone(), v.to_owned()));
                }
            }
        }
        let log_dir = self.store.root.join("logs").join(&s.id);
        std::fs::create_dir_all(&log_dir)?;
        let log_path = log_dir.join(format!("{}.relay.jsonl", now_ms()));
        let recorded = s.permissions.as_str();
        let run_id = self.store.start_run(&s.id, kind, &prompt_text, recorded, &log_path.to_string_lossy(), consumed)?;
        attempt.record_run(run_id);
        // JIT GitHub token brokering: dispatch-time re-validation +
        // fresh mint per lease. Any failure blocks the dispatch
        // (the step stays blocked, the run is rejected, no token
        // is minted and nothing is sent to the relay).
        let mut lease_token: Option<String> = None;
        let mut lease_delivery: Option<RelayLeaseDelivery> = None;
        if let Some(conn_id) = &input.connection_id {
            let conn = self.store.connection(conn_id)?;
            let agent_id = input
                .task
                .as_ref()
                .and_then(|t| t.agent_id.as_deref())
                .or(s.agent_id.as_deref());
            let workspace_id = input.task.as_ref().map_or(s.workspace_id, |t| t.workspace_id);
            let workflow_ctx: Option<(String, i64, bool)> = match &s.workflow {
                Some(wid) => {
                    let wf = self.store.workflow(wid)?;
                    Some((wid.clone(), s.workflow_revision, wf.definition.has_scripts()))
                }
                None => None,
            };
            let workflow_ref = workflow_ctx.as_ref().map(|(w, r, h)| (w.as_str(), *r, *h));
            let (gh_token, expires) = match self.store.github_token_for_lease(
                conn_id,
                &conn.repos,
                agent_id,
                workspace_id,
                workflow_ref,
            ) {
                Ok(v) => v,
                Err(e) => {
                    return Err(self.reject_startup(run_id, e, std::path::Path::new(&endpoint.url)));
                }
            };
            let token = self.store.mint_relay_lease(
                run_id,
                "agent",
                agent_id.map(str::to_owned),
                conn_id,
                workspace_id,
                conn.repos.clone(),
                grant_args.clone(),
                grants.allowed_dirs.clone(),
                expires,
            )?;
            lease_delivery = Some(RelayLeaseDelivery {
                lease_token: token.clone(),
                github_token: gh_token,
                connection_id: conn_id.clone(),
                repos: conn.repos.clone(),
                flags: grant_args.clone(),
                allowed_dirs: grants.allowed_dirs.clone(),
            });
            lease_token = Some(token);
        }
        let cwd = workdir.cloned().unwrap_or_else(|| s.workspace.clone());
        let request = RelayRunRequest {
            run_id,
            session_id: s.id.clone(),
            cwd,
            argv,
            env: run_env,
            profile_files,
            prompt: prompt_text.clone(),
            model: s.model.clone(),
            flags: grant_args.clone(),
            allowed_dirs: grants.allowed_dirs.clone(),
            lease: lease_delivery,
            worker: collaborative.then(|| {
                let mut grant = crate::relay::protocol::WorkerGrant::new(&s.id, run_id, project_id);
                grant.opencode_read_only = opencode.then_some(s.permissions == "read-only");
                grant
            }),
        };
        let dispatched = match relay_client::dispatch_run(&endpoint, &request) {
            Ok(d) => d,
            Err(e) => {
                if let Some(t) = &lease_token {
                    self.store.drop_relay_lease(t);
                }
                return Err(self.reject_startup(run_id, e, std::path::Path::new(&endpoint.url)));
            }
        };
        // Relay profile files live on the relay host, not here: the
        // relay server already hash-verifies each one on receipt and
        // returns those hashes (kept under `relay_files` for the
        // record). Recording their bare names under `files` made
        // activation re-read them from this host's cwd and hold every
        // relay launch with APPROVAL_CONTEXT_CHANGED ("Prepared native
        // configuration is unavailable"). Native paths record `files`
        // only for config that lives on this host; the ACP and
        // OpenCode-server launches already record `files: []`.
        // N1: the relay child is already running at this point, so
        // abandoning the run without telling the relay orphans it
        // (two orphan relay-cli.sh processes had to be killed by hand
        // after the T-2 hold). Abort best-effort on every
        // post-dispatch failure below.
        let abort_dispatched = || {
            let _ = relay_client::abort_run(&endpoint, &dispatched.relay_run_id);
        };
        let prepared = json!({"ceilings": input.ceilings, "runtime": rt.id, "driver": "relay", "relay": endpoint.url,
            "worker_tools": collaborative, "relay_run_id": dispatched.relay_run_id, "permissions": recorded, "allow_publish": false, "interactive": false,
            "files": [],
            "relay_files": dispatched.file_hashes.iter().map(|f| json!({"path": f.path, "sha256": f.sha256})).collect::<Vec<_>>(),
            "lease_digest": lease_token.as_ref().map(|t| sha256_hex(t))});
        if let Err(e) = self.store.record_prepared_native_run(run_id, &prepared) {
            abort_dispatched();
            if let Some(t) = &lease_token {
                self.store.drop_relay_lease(t);
            }
            return Err(self.reject_startup(run_id, e, std::path::Path::new(&endpoint.url)));
        }
        let deadline = input.schedule.as_ref().and_then(|sc| sc.max_minutes()).map(|m| now_ms() + m * 60_000);
        if let Err(e) = self.attach_live(&s.id, run_id, deadline, || Ok(())) {
            abort_dispatched();
            if let Some(t) = &lease_token {
                self.store.drop_relay_lease(t);
            }
            return Err(self.reject_startup(run_id, e, std::path::Path::new(&endpoint.url)));
        }
        let _ = self.store.add_event(Some(&s.id), Some(run_id), json!({"type": "CUSTOM", "name": "krino.prompt",
            "value": {"kind": kind, "text": prompt_text, "permissions": recorded}}));
        let _ = self.store.set_activity(&s.id, &format!("Sending to {} ({kind})", rt.name));
        let _ = self.store.audit("krino", &format!("run.{kind}"), &s.id, &format!("run {run_id} ({})", rt.id));

        let me = self.clone();
        let sid = s.id.clone();
        let workspace_id = project_id;
        let grant = request.worker;
        let task_id = s.task_id;
        let rt_id = rt.id.clone();
        let relay_run_id = dispatched.relay_run_id.clone();
        let remote_dir_for_turn = remote_dir.clone();
        std::thread::spawn(move || {
            // N1: a stop that landed between activation and this
            // thread starting has no live control to abort through
            // yet — abort the relay child directly so it cannot run on.
            if me.stopping.lock().unwrap().contains(&sid) {
                let _ = relay_client::abort_run(&endpoint, &relay_run_id);
            }
            let invoke = |rpc| {
                let app = me.app.get().and_then(std::sync::Weak::upgrade).ok_or_else(|| bad("Krino desk closed"))?;
                let rt = me.store.launch_runtime(&rt_id)?;
                if rt.driver != "relay" || !rt.worker_tools()
                    || relay_client::RelayEndpoint::from_runtime(&rt, Some(&me.store))? != endpoint
                    || me.stopping.lock().unwrap().contains(&sid)
                    || lease_token.as_ref().is_some_and(|t| !me.store.validate_relay_lease(t, run_id)
                        .is_some_and(|l| l.workspace_id == project_id)) {
                    return Err(bad("The relay pairing or run lease is no longer active"));
                }
                crate::mcp::handle_relay_worker(&app, &sid, run_id, project_id, rpc)
            };
            let outcome = relay_client::run_relay_turn(
                relay_client::RelayTurnRequest {
                    worker: grant.as_ref().map(|grant| relay_client::WorkerTurn { grant, invoke: &invoke }),
                    endpoint: &endpoint,
                    krino_session: &sid,
                    run_id,
                    relay_run_id: &relay_run_id,
                    directory: remote_dir_for_turn.as_deref(),
                },
                |ctrl| me.set_live_control(&sid, run_id, ctrl),
                |ext| { let _ = me.store.set_external_session_id(&sid, ext); },
                |events, activity| {
                    for e in events {
                        let _ = me.store.add_event(Some(&sid), Some(run_id), e);
                    }
                    if let Some(a) = activity {
                        let _ = me.store.set_activity(&sid, &a);
                    }
                },
            );
            let (code, err_text) = match outcome {
                Ok(out) => {
                    // Persist any relay diff as a Krino Artifact deliverable.
                    let mut refs: Vec<Value> = Vec::new();
                    if let Some(patch) = out.diff_patch.as_deref().filter(|p| !p.trim().is_empty()) {
                        let name = task_id.map(|id| format!("T-{id}.patch")).unwrap_or_else(|| format!("{sid}.patch"));
                        if let Ok(art) = me.store.save_artifact(
                            workspace_id,
                            task_id,
                            Some(&sid),
                            &name,
                            "patch",
                            "text/x-diff",
                            patch.as_bytes(),
                            &rt_id,
                        ) {
                            refs.push(json!({"kind": "file", "label": format!("Patch artifact {}", art.id), "value": art.name}));
                        }
                    }
                    // N2: verify the brief-named deliverable exists
                    // on the relay host before auto-reporting done. A
                    // run that says DONE without creating the file
                    // fails instead of completing the mission (T-3
                    // reported done while relay-hello2.txt did not
                    // exist). A brief naming no file verifies nothing.
                    let mut verify_error: Option<String> = None;
                    if !collaborative && out.exit_code == Some(0) && !out.aborted {
                        if let Some(tid) = task_id {
                            if let Ok(task) = me.store.task(tid) {
                                if task.status == "active" {
                                    for name in Self::deliverable_names(&task.brief, task.done_when.as_deref()) {
                                        match relay_client::relay_file_exists(&endpoint, &relay_run_id, &name) {
                                            Ok(true) => {}
                                            Ok(false) => {
                                                verify_error = Some(format!("claimed deliverable {name} not found on the relay host"));
                                                break;
                                            }
                                            Err(e) => {
                                                verify_error = Some(format!("could not verify claimed deliverable {name} on the relay host: {}", e.message));
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    // Outbound-only zero-MCP completion: if the mission is still active and the turn
                    // completed with a substantive answer, record its report automatically.
                    if !collaborative && out.exit_code == Some(0) && !out.aborted && verify_error.is_none() && !out.final_text.trim().is_empty() {
                        if let Some(tid) = task_id {
                            if let Ok(task) = me.store.task(tid) {
                                if task.status == "active" {
                                    let refs_val = (!refs.is_empty()).then_some(Value::Array(refs));
                                    if let Ok(done) = me.store.report_task_with_proof(
                                        tid,
                                        Some(&sid),
                                        out.final_text.trim(),
                                        Some(ReportOutcome::Completed),
                                        refs_val.as_ref(),
                                        None,
                                        None,
                                    ) {
                                        me.on_task_completed(&done);
                                    }
                                }
                            }
                        }
                    }
                    match verify_error {
                        Some(message) => (Some(1), message),
                        None => (out.exit_code, out.error.unwrap_or_default()),
                    }
                }
                Err(e) => {
                    // The turn itself failed to stream (the relay may
                    // still have a live child): abort it rather than
                    // leaving an orphan behind (N1).
                    let _ = relay_client::abort_run(&endpoint, &relay_run_id);
                    (Some(1), e.message)
                }
            };
            // The lease dies with the run, whatever the outcome.
            if let Some(t) = &lease_token {
                me.store.drop_relay_lease(t);
            }
            me.store.drop_relay_leases_for_run(run_id);
            if let Err(e) = me.finish(&sid, run_id, code, &err_text) {
                eprintln!("krino: finishing relay run {run_id}: {e}");
            }
        });
        Ok(())
    }

    fn reject_startup(&self, run: i64, error: crate::util::Error, exe: &std::path::Path) -> crate::util::Error {
        let outcome = match error.code.as_str() {
            "SESSION_STOPPED" => "stopped_before_start",
            "APPROVAL_CONTEXT_CHANGED" => "approval_context",
            "SESSION_HELD" | "QUEUE_PAUSED" => "held",
            "PENDING_CHANGED" => "superseded",
            _ => "failed_to_start",
        };
        if let Err(e) = self.store.reject_unreleased_run(run, outcome) {
            eprintln!("krino: recording rejected native startup {run}: {e}");
            return internal(format!("Could not record rejected native startup: {}", e.message));
        }
        if Self::expected_startup_rejection(&error.code) {
            error
        } else {
            internal(format!("Could not start {}: {}", exe.display(), error.message))
        }
    }

    /// Decide what a session needs after a run ends. The session's slot is released only after its
    /// new state is written, so a queued prompt can't start a run that this
    /// bookkeeping would then overwrite.
    fn finish(self: &Arc<Self>, id: &str, run_id: i64, code: Option<i64>, stderr: &str) -> Result<()> {
        self.drain_calls(id, run_id)?;
        let (s, ok, stopped) = self.settle_run(id, run_id, code, stderr)?;
        // A stop that arrived while this run was being settled still applies.
        let late_stop = self.release_after_run(id, run_id)?;
        if ok && !stopped && !late_stop {
            let names = self.store.settings()?.names();
            self.store.inbox_to_pending(id, |msgs| prompts::messages(&names, msgs))?;
        }
        if let Some(p) = &s.parent_id {
            if s.task_id.is_none() {
                self.maybe_wake_parent(p)?;
            }
        }
        {
            let procs = self.procs.lock().unwrap();
            self.store.advance_workflow_runs_with_occupancy(now_ms(), |id| procs.contains_key(id))?;
        }
        self.store.notify();
        Ok(())
    }

    fn drain_workflow_stops(&self) -> Result<()> {
        for id in self.store.workflow_stop_requests()? {
            self.stop_with_workflow_fence(&id, true)?;
            self.store.acknowledge_workflow_stop(&id)?;
        }
        Ok(())
    }

    fn settle_run(self: &Arc<Self>, id: &str, run_id: i64, code: Option<i64>, stderr: &str) -> Result<(SessionRow, bool, bool)> {
        let stopped = self.stopping.lock().unwrap().remove(id);
        let (timed_out, steered) = self.procs.lock().unwrap().get(id).filter(|p| p.run_id == run_id)
            .map_or((false,false), |p| (p.timed_out, p.steered));
        let steered = steered && code == Some(process::STEER_EXIT);
        let ok = code == Some(0) && !timed_out;
        let outcome = if stopped { "stopped" } else if timed_out { "timeout" } else if steered { "steered" } else if ok { "ok" } else { "failed" };
        let s = self.store.finish_run(run_id, code, outcome, prompts::nudge)?;
        if !ok && !stopped && !steered && !stderr.trim().is_empty() {
            let _ = self.store.add_event(Some(id), Some(run_id), json!({"type": "RUN_ERROR",
                "message": first_line(stderr.trim(), 300), "code": code}));
            // The failure must be visible in the audit log with the
            // provider's own text, not only in the session timeline:
            // a dead provider stream used to leave the session
            // displaying as `running` with nothing anywhere.
            let _ = self.store.audit("krino", "run.failed", id,
                &format!("run {run_id} failed: {}", first_line(stderr.trim(), 300)));
        }
        if let Some(sc) = s.schedule_id.as_ref().filter(|_| !steered) {
            self.store.schedule_result(sc, ok || stopped)?;
        }
        let stopped = stopped || s.state == "stopped";
        Ok((s, ok, stopped))
    }

    /// Once none of the sessions a parent started is working, queue one resume for the parent with
    /// their results. Queued even while the parent is busy: it runs when the parent's turn ends.
    fn maybe_wake_parent(&self, parent: &str) -> Result<()> {
        let mut output = HashMap::new();
        for kid in self.store.children(parent)?.into_iter().filter(|k| k.task_id.is_none()) {
            output.insert(kid.id.clone(), self.store.last_assistant_message(&kid.id)?.unwrap_or_default());
        }
        let procs = self.procs.lock().unwrap();
        self.store.queue_child_results(parent, |id| procs.contains_key(id), &output)?;
        Ok(())
    }

    /// A task completed or was cancelled: once all its siblings are finished, queue one resume for
    /// the agent that owns the parent task. Queued even while that agent is busy.
    pub fn on_task_completed(&self, t: &TaskRow) {
        let _ = self.store.queue_subtask_join(t.id, prompts::subtasks);
    }

    /// Operator or agent stop: ends the run (and its process tree) or archives an idle session.
    pub fn stop(&self, id: &str) -> Result<bool> {
        self.retry_unconfirmed_stop(id)?;
        self.stop_with_workflow_fence(id, false)
    }

    // Caller owns the reservation lock. Close admission before signalling the native job.
    fn terminate_reserved(&self, id: &str, reservation: Option<&Proc>) {
        self.tokens.close_session(id);
        if let Some(p) = reservation {
            if let Some(job) = &p.job {
                if p.steered { job.terminate_for_steer(); } else { job.terminate(); }
            }
            if let Some(ctrl) = &p.live_control {
                self.abort_fenced(id, ctrl.clone());
            }
        }
    }

    /// The abort of a remote or persistent turn is a network write (OpenCode Server waits up to 60s on
    /// it). The caller holds the reservation lock and, for a cancel, an open store transaction, so it
    /// must not wait on that write. It runs beside the stop under a per-session fence: `reserve` and
    /// live steering refuse this session until the interrupt has settled, so a late interrupt can
    /// never hit a newer turn. The outcome is audited as confirmed or failed, never assumed.
    fn abort_fenced(&self, id: &str, ctrl: Arc<dyn runtime::LiveControl>) {
        self.abort_fenced_with(id, ctrl, |job| std::thread::Builder::new().name("krino-abort".into()).spawn(job).map(|_| ()));
    }

    fn abort_fenced_with(&self, id: &str, ctrl: Arc<dyn runtime::LiveControl>,
        spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>) {
        let fence = {
            let mut aborts = self.aborts.lock().unwrap();
            if aborts.get(id).is_some_and(|f| *f.state.lock().unwrap() == AbortState::Pending) {
                return; // one interrupt per session is already in flight
            }
            let fence = Arc::new(AbortFence { state: Mutex::new(AbortState::Pending), settled: std::sync::Condvar::new(),
                ctrl: ctrl.clone(), unpersisted: Default::default() });
            aborts.insert(id.to_owned(), fence.clone());
            fence
        };
        // The caller may hold the store's connection (a cancel runs this inside its transaction), so
        // no store write happens here: they all happen on the abort's own thread, or later through
        // `flush_unpersisted` when that thread could not be started.
        let (store, session, f) = (self.store.clone(), id.to_owned(), fence.clone());
        let job: Box<dyn FnOnce() + Send> = Box::new(move || {
            // Protection first: a crash during the request must not leave the session free to reuse.
            let _ = store.audit("operator", "session.abort_pending", &session, "");
            let _ = store.set_meta(&format!("remote-stop:{session}"), "The stop request was sent and no answer was recorded");
            let outcome = match ctrl.abort() { Ok(()) => AbortState::Confirmed, Err(e) => AbortState::Failed(e.message) };
            Self::persist_abort(&store, &session, &outcome);
            *f.state.lock().unwrap() = outcome;
            f.settled.notify_all();
        });
        if let Err(e) = spawn(job) {
            *fence.state.lock().unwrap() = AbortState::Failed(format!("could not start the abort: {e}"));
            fence.unpersisted.store(true, std::sync::atomic::Ordering::Release);
            fence.settled.notify_all();
        }
    }

    /// Record how a remote stop ended: the audit says confirmed or failed, and an unconfirmed one also
    /// leaves a durable mark (shown on the session, and surviving a restart) until it is confirmed.
    fn persist_abort(store: &Db, session: &str, outcome: &AbortState) {
        let key = format!("remote-stop:{session}");
        match outcome {
            AbortState::Confirmed => {
                let _ = store.audit("operator", "session.abort_confirmed", session, "");
                let _ = store.delete_meta(&key);
            }
            AbortState::Failed(e) => {
                let _ = store.audit("operator", "session.abort_failed", session, &clip(e, 500));
                let _ = store.set_meta(&key, &clip(e, 500));
            }
            AbortState::Pending => {}
        }
    }

    /// Write out stops that failed while their caller held the store. Called only from places that do not.
    fn flush_unpersisted(&self) {
        let fences: Vec<(String, Arc<AbortFence>)> = self.aborts.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        for (session, fence) in fences {
            if fence.unpersisted.swap(false, std::sync::atomic::Ordering::AcqRel) {
                let state = fence.state.lock().unwrap().clone();
                let _ = self.store.audit("operator", "session.abort_pending", &session, "");
                Self::persist_abort(&self.store, &session, &state);
            }
        }
    }

    /// Stop again after an unconfirmed remote stop: retry the interrupt against the same remote session.
    /// With no live handle left (a restart) nothing can be retried, and the mark is never erased by
    /// asking: the session stays fenced, and the way out is a fresh, distinct session.
    fn retry_unconfirmed_stop(&self, id: &str) -> Result<()> {
        self.flush_unpersisted();
        let retry = self.aborts.lock().unwrap().get(id)
            .filter(|f| matches!(*f.state.lock().unwrap(), AbortState::Failed(_))).map(|f| f.ctrl.clone());
        if let Some(ctrl) = retry {
            self.abort_fenced(id, ctrl);
        } else if !self.aborts.lock().unwrap().contains_key(id) && self.store.meta(&format!("remote-stop:{id}"))?.is_some() {
            let _ = self.store.audit("operator", "session.remote_stop_retry_unavailable", id, "");
            return Err(conflict("REMOTE_STOP_UNCONFIRMED", NO_RETRY));
        }
        Ok(())
    }

    /// The last remote stop of this session: None when none is recorded or it was confirmed and cleared.
    #[allow(dead_code)]
    pub(crate) fn abort_state(&self, id: &str) -> Option<AbortState> {
        self.flush_unpersisted();
        self.aborts.lock().unwrap().get(id).map(|f| f.state.lock().unwrap().clone())
    }

    fn stop_with_workflow_fence(&self, id: &str, workflow_fence: bool) -> Result<bool> {
        let procs = self.procs.lock().unwrap();
        if workflow_fence && !self.store.workflow_stop_is_current(id)? {
            return Ok(false);
        }
        let (working, before_start) = if let Some(p) = procs.get(id) {
            self.stopping.lock().unwrap().insert(id.to_owned());
            (true, p.run_id == 0)
        } else {
            (false, false)
        };
        self.terminate_reserved(id, procs.get(id));
        let parent = self.stop_settled(id, before_start)?;
        self.store.audit("operator", "session.stop", id, "")?;
        drop(procs);
        if !working {
            if let Some(parent) = parent {
                self.maybe_wake_parent(&parent)?;
            }
        }
        Ok(working)
    }

    fn stop_settled(&self, id: &str, before_start: bool) -> Result<Option<String>> {
        let s = self.store.session(id)?;
        self.store.stop_session(id, before_start)?;
        self.store.take_pending(id)?;
        if let Some(t) = s.task_id {
            self.store.unassign_task(t, id)?;
        }
        Ok(s.parent_id.filter(|_| s.task_id.is_none()))
    }

    /// Queue a resume for a session that is not running.
    pub fn resume(&self, id: &str, text: Option<&str>) -> Result<()> {
        let procs = self.procs.lock().unwrap();
        let s = self.store.session(id)?;
        if s.origin != "launched" {
            return Err(bad("Krino can only resume sessions it started"));
        }
        if procs.contains_key(id) {
            return Err(conflict("SESSION_WORKING", "The agent is working; send a message instead"));
        }
        let prompt = prompts::resume(
            &self.store.settings()?.names(),
            text,
            s.waiting.as_deref() == Some("interrupted"),
        );
        self.store.queue_operator_resume(id, &prompt, text.unwrap_or(""))?;
        Ok(())
    }

    pub fn follow_up_task(&self, id: i64, text: &str) -> Result<FollowUp> {
        let procs = self.procs.lock().unwrap();
        self.store.follow_up_task(id, text, |owner| {
            if procs.contains_key(owner) {
                return Err(conflict("SESSION_WORKING", "The agent is working; send a message instead"));
            }
            Ok(())
        }, |s| self.stop_process_in(&procs, s))
    }

    pub fn reassign_task(&self, id: i64, agent: &str, text: Option<&str>) -> Result<()> {
        let procs = self.procs.lock().unwrap();
        self.store.reassign_task(id, agent, text, "operator", |s| self.stop_process_in(&procs, s))?;
        Ok(())
    }

    pub fn recover_task_action(&self, id: i64, body: &Value, recovery: &TaskRecovery) -> Result<Option<FollowUp>> {
        let procs = self.procs.lock().unwrap();
        match req_str(body, "action")? {
            "reassign" => {
                self.store.reassign_task_with_recovery(id, req_str(body, "agent")?, str_arg(body, "text"),
                    "operator", recovery, |s| self.stop_process_in(&procs, s))?;
            }
            "reopen" => {
                self.store.task_action_with_recovery(id, "reopen", recovery, |s| {
                    if s.origin == "launched" { self.stop_process_in(&procs, s) } else { SessionClose::Stop }
                })?;
            }
            "follow_up" => return self.store.follow_up_task_with_recovery(id, req_str(body, "text")?, recovery, |owner| {
                if procs.contains_key(owner) {
                    return Err(conflict("SESSION_WORKING", "The agent is working; send a message instead"));
                }
                Ok(())
            }, |s| self.stop_process_in(&procs, s)).map(Some),
            _ => return Err(bad("Recovery requires reassign, reopen or follow_up")),
        }
        Ok(None)
    }

    pub fn close_task(&self, id: i64, action: &str) -> Result<TaskRow> {
        self.close_task_with_review(id, action, None)
    }

    pub fn close_task_with_review(&self, id: i64, action: &str, identity: Option<&str>) -> Result<TaskRow> {
        self.close_task_recovering(id, action, identity, &TaskRecovery::default())
    }

    /// Close with a recovery carrying the operator's reopen direction.
    pub fn close_task_recovering(&self, id: i64, action: &str, identity: Option<&str>, recovery: &TaskRecovery) -> Result<TaskRow> {
        let procs = self.procs.lock().unwrap();
        if action == "accept" {
            let c = self.store.db();
            if Store::current_workflow_attempt_in(&c,id)?.is_some() {
                for session in Store::task_execution_sessions_in(&c,id)? {
                    let active: bool = c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=?1 AND ended_at IS NULL)",
                        [&session],|r|r.get(0))?;
                    if active || procs.contains_key(&session) {
                        return Err(conflict("SESSION_WORKING",
                            "Workflow work is still settling; wait for its native run to finish, then retry Accept"));
                    }
                }
            }
        }
        let reusable = self.reusable_task_sessions(id)?;
        self.store.task_action_checked(id, action, recovery, identity, |s| {
            if action == "accept" && s.origin == "launched"
                && reusable.contains(&s.id) {
                return self.settle_process_in(&procs, s);
            }
            if s.origin == "launched" {
                self.stop_process_in(&procs, s)
            } else {
                SessionClose::Stop
            }
        })
    }

    fn reusable_task_sessions(&self, id: i64) -> Result<HashSet<String>> {
        let c = self.store.db();
        let mut reusable = HashSet::new();
        for s in Store::task_current_sessions_in(&c, id)? {
            if matches!(Store::managed_owner_in(&c, &s.id)?,
                Some(ConversationOwner::Standing { .. } | ConversationOwner::Routine { .. })) {
                reusable.insert(s.id);
            }
        }
        Ok(reusable)
    }

    fn settle_process_in(&self, procs: &HashMap<String, Proc>, s: &SessionRow) -> SessionClose {
        self.tokens.close_session(&s.id);
        let before_start = procs.get(&s.id).is_some_and(|p| {
            if let Some(job) = &p.job { job.terminate(); }
            p.run_id == 0
        });
        SessionClose::Settle { before_start }
    }

    fn stop_process_in(&self, procs: &HashMap<String, Proc>, s: &SessionRow) -> SessionClose {
        if let Some(p) = procs.get(&s.id) {
            self.stopping.lock().unwrap().insert(s.id.clone());
            self.terminate_reserved(&s.id, Some(p));
            if p.run_id == 0 {
                return SessionClose::StopBeforeStart;
            }
        } else { self.terminate_reserved(&s.id, None); }
        SessionClose::Stop
    }

    /// Operator message: delivered with the next Krino tool result while running, else as a resume.
    #[cfg(test)]
    pub fn message(&self, id: &str, text: &str) -> Result<String> {
        Ok(self.send_message(Some(id), &json!({"text": text}))?.1)
    }

    pub fn send_message(&self, target: Option<&str>, body: &Value) -> Result<(String, String)> {
        let text = req_str(body, "text")?;
        let key = body.get("request_id").map(|_| req_str(body, "request_id")).transpose()?;
        if key.is_some_and(|k| k.len() > 128) { return Err(bad("request_id is too long")); }
        let request = key.map(|key| (key, json!([target, body])));
        // Stop, fresh, and concurrent sends share this reservation. A replay only reads:
        // in particular it must not enter an approval-consuming mutation transaction.
        let procs = self.procs.lock().unwrap();
        if let Some((key, intent)) = &request {
            if let Some(receipt) = self.store.message_receipt(key, intent)? {
                return Ok(receipt);
            }
        }
        let (id, delivery) = self.store.tx(|c| {
            if let Some(key) = key {
                if c.query_row("SELECT EXISTS(SELECT 1 FROM message_intents WHERE request_id=?1)",[key],|r|r.get::<_,bool>(0))? {
                    return Err(conflict("MESSAGE_ID_CONFLICT","This request ID belongs to an existing send intent"));
                }
            }
            let names = Store::settings_in(c)?.names();
            let s = if let Some(id) = target { Store::session_in(c,id)? } else {
                if body.get("session_id") == Some(&Value::Null) && c.query_row(
                    "SELECT EXISTS(SELECT 1 FROM meta JOIN sessions ON sessions.id=meta.value WHERE key='assistant_session')", [], |r|r.get::<_,bool>(0))? {
                    return Err(conflict("CONVERSATION_CHANGED", "A conversation already exists. Open it before sending."));
                }
                let current = Store::ensure_assistant_session_in(c)?.ok_or_else(||
                    conflict("ASSISTANT_DISABLED", format!("The assistant {} is missing or disabled", names.quoted_assistant())))?;
                if !body["session_id"].is_null() && body["session_id"] != current.id {
                    return Err(conflict("CONVERSATION_CHANGED", "The current conversation changed. Your message was not sent."));
                }
                current
            };
            let delivery = self.enqueue_message_in(c,&s,text,target.is_none(),&names,&procs)?;
            if let Some((key, intent)) = &request {
                Store::record_message_receipt_in(c, key, intent, &s.id, delivery)?;
            }
            Ok((s.id, delivery.to_owned()))
        })?;
        let _ = self.store.add_event(Some(&id), None, json!({"type":"CUSTOM","name":"krino.operator_message","value":{"text":text}}));
        self.store.notify();
        Ok((id, delivery))
    }

    fn enqueue_message_in(&self, c:&rusqlite::Connection, s:&SessionRow, text:&str, assistant:bool, names:&Names,
        procs:&HashMap<String,Proc>) -> Result<&'static str> {
            let working = procs.get(&s.id).is_some_and(|p| p.job.is_some() || p.live_control.is_some() || s.state != "needs_you")
                || self.stopping.lock().unwrap().contains(&s.id);
            // A live control is external to SQLite. Watch-approved input must use the
            // durable queue, so stamping, receipt and grant consumption commit together.
            // A session whose interrupt is still settling is not steered: the steer would reach the turn
            // being stopped, or the interrupt would reach the turn it started.
            let settling = self.aborts.lock().unwrap().get(&s.id).is_some_and(|f| *f.state.lock().unwrap() == AbortState::Pending);
            if working && !settling && !Store::approved_watch_mutation() {
                if let Some(ctrl) = procs.get(&s.id).and_then(|p| p.live_control.as_ref()) {
                    if ctrl.steer(text).unwrap_or(false) {
                        return Ok("steered");
                    }
                }
            }
            Ok(if assistant && !working && !procs.contains_key(&s.id) && s.pending_kind.is_none() && Store::run_count_in(c,&s.id)? == 0 {
                Store::queue_operator_start_in(c,&s.id,text)?;
                "start"
            } else {
                let resume = s.origin == "launched" && !working;
                Store::queue_operator_message_in(c,&s.id,text,resume,|msgs| prompts::messages(names,msgs))?;
                if resume { "resume" } else if s.origin == "launched" { "next_tool_result" } else { "inbox" }
            })
    }

    pub(crate) fn change_queued_message(&self, id: &str, key: &str, change: QueueChange<'_>) -> Result<bool> {
        let mut procs = self.procs.lock().unwrap();
        let active = procs.get_mut(id).filter(|p| p.run_id != 0 && !p.draining && !p.timed_out && !p.steered
            && !self.stopping.lock().unwrap().contains(id));
        let interrupt = self.store.change_queued_message(id, key, change, active.as_ref().map(|p| p.run_id))?;
        if let Some(p) = active.filter(|_| interrupt) {
            // Admission close and job termination share Stop's reservation lock.
            // Do not archive/unassign: only this receipt, not the session, is stopped.
            p.steered = true;
            p.deadline = None;
            self.terminate_reserved(id, Some(p));
        }
        self.store.notify();
        Ok(interrupt)
    }

    /// Open the session's native conversation in a new terminal window.
    pub fn open_terminal(self: &Arc<Self>, id: &str) -> Result<()> {
        let s = self.store.session(id)?;
        if s.origin != "launched" {
            return Err(bad("Only sessions Krino started can be opened here"));
        }
        self.reserve(id, true)
            .map_err(|e| if e.code == "SESSION_WORKING" {
                conflict("SESSION_WORKING", "The agent is working in the background; stop it first or wait for it to finish")
            } else { e })?;
        let opened = self.open_reserved(&s);
        if opened.is_err() {
            self.release(id, 0);
        }
        opened
    }

    fn open_reserved(self: &Arc<Self>, s: &SessionRow) -> Result<()> {
        let s = self.prepare_workspace(s)?;
        let id = s.id.clone();
        let input=self.store.native_launch_inputs(&s)?;
        let rt = self.store.launch_runtime(&s.tool)?;
        if !matches!(rt.driver.as_str(), "copilot" | "agency") {
            return Err(bad(format!("Opening an interactive terminal is not supported for {} ({})", rt.name, rt.driver)));
        }
        let settings = &input.settings;
        let exe = match runtime::resolve_cli_executable(&rt, settings) {
            Some(p) => p,
            None => return Err(bad(format!("The {} CLI was not found. Set its path in Settings → CLIs.", rt.name))),
        };
        let adapter = harness::native(&rt.driver,&exe)?;
        let launch = self.profile_for(&input)?;
        let grants = &input.grants;
        let dir_args = directory_grant_args(&s, grants)?;
        let (cfg, token) = self.write_mcp_config(&id, &launch.as_ref().map(|l| l.mcp.clone()).unwrap_or_default())?;
        let cleanup = || {
            self.tokens.revoke(&token);
            let _ = std::fs::remove_file(&cfg);
        };
        let spec = harness::RunSpec::Native {session:&s,prompt:None,first:false,cfg:&cfg,
            grants:&dir_args,profile:launch.as_ref(),env:&[]};
        let harness::Handle {suspended,attestation:prepared,..} = match adapter.launch(&spec,&mut |cmd| {
            prepared_native_authority(cmd,launch.as_ref(),&cfg,input.ceilings.clone(),"interactive",false,true)
        }) {
            Ok(p) => p,
            Err(e) => {
                cleanup();
                return Err(e);
            }
        };
        let run_id = match self.store.start_run(&id, "interactive", "(opened in a terminal)", "interactive", "", None) {
            Ok(r) => r,
            Err(e) => {
                suspended.abandon();
                cleanup();
                return Err(e);
            }
        };
        if let Err(e)=self.store.record_prepared_native_run(run_id,&prepared) {
            suspended.abandon();cleanup();return Err(self.reject_startup(run_id,e,&exe));
        }
        if let Err(e) = self.store.record_run_grants(run_id, grants) {
            suspended.abandon();
            cleanup();
            return Err(self.reject_startup(run_id, e, &exe));
        }
        if let Err(e) = self.tokens.bind_run(&token, &id, run_id) {
            suspended.abandon();
            cleanup();
            return Err(self.reject_startup(run_id, e, &exe));
        }
        let owned = match self.attach(&id, run_id, suspended, None) {
            Ok(o) => o,
            Err(e) => {
                cleanup();
                return Err(self.reject_startup(run_id, e, &exe));
            }
        };
        let mut child = owned.child;
        let _ = self.store.set_run_pid(run_id, child.id());
        let _ = self.store.set_activity(&id, "Open in a terminal");
        let me = self.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().and_then(process::exit_code);
            me.tokens.revoke(&token);
            let _ = std::fs::remove_file(&cfg);
            me.finish_terminal(&id, run_id, code);
        });
        Ok(())
    }

    fn finish_terminal(&self, id: &str, run_id: i64, code: Option<i64>) {
        if let Err(e) = self.drain_calls(id, run_id) {
            eprintln!("krino: draining terminal {run_id}: {e}");
            return;
        }
        let stopping = self.stopping.lock().unwrap().remove(id);
        let ok = code == Some(0);
        let steered = code == Some(process::STEER_EXIT) &&
            self.procs.lock().unwrap().get(id).is_some_and(|p| p.run_id == run_id && p.steered);
        if let Err(e) = self.store.finish_run(run_id, code, if stopping { "stopped" } else if steered { "steered" } else if ok { "ok" } else { "failed" }, prompts::nudge) {
            eprintln!("krino: settling terminal {run_id}: {e}");
            return;
        }
        if let Err(e) = self.release_after_run(id, run_id) {
            eprintln!("krino: finalizing terminal {run_id}: {e}");
        }
        self.store.notify();
    }

    fn drain_calls(&self, id: &str, run_id: i64) -> Result<()> {
        let admission = {
            let mut procs = self.procs.lock().unwrap();
            procs.get_mut(id).filter(|p| p.run_id == run_id).and_then(|p| {
                // Once exit wins, steering falls back to ordinary next-turn delivery.
                p.draining = true;
                p.admission.clone()
            })
        };
        if let Some(admission) = admission {
            admission.close();
            let reason = "Stopping: waiting for admitted Krino calls";
            let previous: (Option<String>, Option<i64>) = {
                let db = self.store.db();
                let previous = db.query_row("SELECT activity,activity_at FROM sessions WHERE id=?1", [id],
                    |row| Ok((row.get(0)?, row.get(1)?)))?;
                db.execute("UPDATE sessions SET activity=?2,activity_at=?3 WHERE id=?1",
                    rusqlite::params![id, reason, now_ms()])?;
                previous
            };
            self.store.notify();
            admission.drain();
            // Restore progress only if a callback or operator has not replaced the quarantine.
            self.store.db().execute("UPDATE sessions SET activity=?2,activity_at=?3 WHERE id=?1 AND activity=?4",
                rusqlite::params![id, previous.0, previous.1, reason])?;
        }
        Ok(())
    }

    fn enforce_deadlines(&self) {
        let now = now_ms();
        let mut procs = self.procs.lock().unwrap();
        for (id, p) in procs.iter_mut() {
            if let Some(d) = p.deadline {
                if d < now {
                    p.timed_out = true;
                    p.deadline = None; // handled once: later ticks must not abort again
                    if let Some(job) = &p.job {
                        job.terminate();
                    }
                    if let Some(ctrl) = &p.live_control {
                        self.abort_fenced(id, ctrl.clone());
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    mod relay_worker;

    fn names(operator: &str) -> Names {
        Names {
            product: "Krino".into(),
            operator: operator.into(),
            assistant: "Assistant".into(),
        }
    }

    fn wait_native_exit(r: &Runner, session: &str) {
        let until=std::time::Instant::now()+Duration::from_secs(10);
        while r.is_running(session) && std::time::Instant::now()<until {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!r.is_running(session),"native reader must complete");
    }

    #[test]
    fn relay_end_to_end_main_and_relay_on_loopback() {
        // Relay host: its own store + key, served in-process on 127.0.0.1.
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_root = relay_dir.path().join("relay-state");
        let relay_store = crate::store::Store::open(&relay_root).unwrap();
        let (relay_key, _) = crate::auth::generate_relay_key(&relay_store, "main-test").unwrap();
        let relay_state = crate::relay::server::RelayState::new(
            relay_store.clone(),
            relay_root.clone(),
            crate::relay::server::relay_id(&relay_store).unwrap(),
        );
        let rt_tokio = tokio::runtime::Runtime::new().unwrap();
        let listener = rt_tokio
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = rt_tokio.spawn(crate::relay::server::serve_relay_on(listener, relay_state));

        // Workspace: a git repo with a tracked file the fake CLI edits.
        let (r, dir) = queue_fixture();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            assert!(crate::util::helper_command("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
        };
        run_git(&["init", "-q"]);
        std::fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "init"]);
        // Fake CLI: reads the prompt's first line from stdin, appends
        // to main.rs, echoes a result line.
        let fake = dir.path().join("fake-cli.sh");
        std::fs::write(&fake, "#!/bin/sh\nIFS= read -r line\necho \"// relay edit\" >> main.rs\necho \"Done: $line\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = r
            .store
            .create_runtime(
                &json!({"name": "Relay Box", "driver": "relay", "config": {
                    "url": format!("http://127.0.0.1:{port}"),
                    "secret": relay_key,
                    "cli": fake.to_string_lossy(),
                    "default_workdir": repo.to_string_lossy(),
                }}),
                "operator",
            )
            .unwrap();
        // Mission task, active so the zero-MCP auto-report completes it.
        let task = r
            .store
            .create_tasks(vec![NewTask {
                workspace: repo.to_string_lossy().to_string(),
                title: "Fix main.rs".into(),
                brief: "Append a relay edit comment to main.rs.".into(),
                done_when: Some("main.rs contains a relay edit comment.".into()),
                priority: "p2".into(),
                created_by: "operator".into(),
                ..Default::default()
            }])
            .unwrap()
            .remove(0);
        r.store
            .db()
            .execute("UPDATE tasks SET status='active' WHERE id=?1", rusqlite::params![task.id])
            .unwrap();
        // The session runs as the Writer, whose instructions become a
        // relay profile file: a live relay mission always carries one
        // (every real agent has instructions), and its basename must
        // never make activation re-read it from the main host's cwd.
        let s = r
            .store
            .create_session(NewSession {
                id: None,
                name: "relay-lead".into(),
                workspace: repo.to_string_lossy().to_string(),
                origin: "launched".into(),
                tool: runtime.id.clone(),
                model: None,
                permissions: "guarded".into(),
                parent_id: None,
                task_id: Some(task.id),
                schedule_id: None,
                env: None,
                prompt: None,
                agent_id: Some("writer".into()),
                ..Default::default()
            })
            .unwrap();
        r.store.take_pending(&s.id).unwrap();
        r.launch(&s.id, "start", "Fix main.rs", false, None).unwrap();

        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while r.is_running(&s.id) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!r.is_running(&s.id), "relay run must finish");
        let runs = r.store.runs(&s.id).unwrap();
        assert_eq!(runs.len(), 1, "one relay run row");
        assert_eq!(runs[0].exit_code, Some(0));
        assert!(runs[0].ended_at.is_some());
        // Streamed events reached the main store.
        let events: Vec<String> = {
            let db = r.store.db();
            let mut st = db.prepare("SELECT data FROM events WHERE session_id=?1 ORDER BY id").unwrap();
            st.query_map([&s.id], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(
            events.iter().any(|e| e.contains("TEXT_MESSAGE_CONTENT") && e.contains("Done:")),
            "events: {events:?}"
        );
        // N3: the brief is the prompt's first stdin line — the fake
        // CLI echoes line 1, so it must be the mission line, not
        // the "# Relay Writer" profile header.
        assert!(
            events.iter().any(|e| e.contains("TEXT_MESSAGE_CONTENT") && e.contains("Done: Mission T-")),
            "first stdin line must be the brief: {events:?}"
        );
        assert!(events.iter().any(|e| e.contains("RUN_FINISHED")));
        // The relay edit landed and the diff became a patch artifact.
        assert!(std::fs::read_to_string(repo.join("main.rs")).unwrap().contains("// relay edit"));
        let arts = r.store.list_artifacts(None, Some(task.id)).unwrap();
        let patch = arts.iter().find(|a| a.kind == "patch").expect("a patch artifact must exist");
        assert_eq!(patch.name, format!("T-{}.patch", task.id));
        let (_, bytes) = r.store.get_artifact(&patch.id).unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("+// relay edit"));
        // Zero-MCP auto-report completed the mission.
        assert_eq!(r.store.task(task.id).unwrap().status, "done");
        server.abort();
        drop(rt_tokio);
    }

    #[test]
    fn relay_worktree_is_prepared_on_the_relay_not_on_main() {
        // B1: an isolated relay task's worktree is prepared by the
        // relay, in the relay-side repo — main's own checkout gains
        // no worktree, and the relay agent runs inside the relay
        // worktree. Two repos prove the split: the task's workspace
        // (local_repo) is not the relay's repo (relay_repo).
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_root = relay_dir.path().join("relay-state");
        let relay_store = crate::store::Store::open(&relay_root).unwrap();
        let (relay_key, _) = crate::auth::generate_relay_key(&relay_store, "main-test").unwrap();
        let relay_state = crate::relay::server::RelayState::new(
            relay_store.clone(),
            relay_root.clone(),
            crate::relay::server::relay_id(&relay_store).unwrap(),
        );
        let rt_tokio = tokio::runtime::Runtime::new().unwrap();
        let listener = rt_tokio
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = rt_tokio.spawn(crate::relay::server::serve_relay_on(listener, relay_state));

        let (r, dir) = queue_fixture();
        let make_repo = |name: &str| {
            let repo = dir.path().join(name);
            std::fs::create_dir_all(&repo).unwrap();
            let run_git = |args: &[&str]| {
                assert!(crate::util::helper_command("git").arg("-C").arg(&repo).args(args).status().unwrap().success());
            };
            run_git(&["init", "-q"]);
            std::fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
            run_git(&["add", "."]);
            run_git(&["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "-m", "init"]);
            repo
        };
        let local_repo = make_repo("local-repo");
        let relay_repo = make_repo("relay-repo");
        let fake = dir.path().join("fake-cli.sh");
        std::fs::write(&fake, "#!/bin/sh\nIFS= read -r line\necho \"// relay edit\" >> main.rs\necho \"Done: $line\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = r
            .store
            .create_runtime(
                &json!({"name": "Relay Box", "driver": "relay", "config": {
                    "url": format!("http://127.0.0.1:{port}"),
                    "secret": relay_key,
                    "cli": fake.to_string_lossy(),
                    "default_workdir": relay_repo.to_string_lossy(),
                }}),
                "operator",
            )
            .unwrap();
        // Isolated task with the engineering pack: the worktree must
        // be prepared on the relay, never in local_repo.
        let task = r
            .store
            .create_tasks(vec![NewTask {
                workspace: local_repo.to_string_lossy().to_string(),
                title: "Fix main.rs".into(),
                brief: "Append a relay edit comment to main.rs.".into(),
                done_when: Some("main.rs contains a relay edit comment.".into()),
                priority: "p2".into(),
                created_by: "operator".into(),
                isolation: Some("worktree".into()),
                extra_addons: vec!["engineering".into()],
                ..Default::default()
            }])
            .unwrap()
            .remove(0);
        r.store
            .db()
            .execute("UPDATE tasks SET status='active' WHERE id=?1", rusqlite::params![task.id])
            .unwrap();
        let s = r
            .store
            .create_session(NewSession {
                id: None,
                name: "relay-lead".into(),
                workspace: local_repo.to_string_lossy().to_string(),
                origin: "launched".into(),
                tool: runtime.id.clone(),
                model: None,
                permissions: "guarded".into(),
                parent_id: None,
                task_id: Some(task.id),
                schedule_id: None,
                env: None,
                prompt: None,
                agent_id: Some("writer".into()),
                ..Default::default()
            })
            .unwrap();
        r.store.take_pending(&s.id).unwrap();
        r.launch(&s.id, "start", "Fix main.rs", false, None).unwrap();

        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while r.is_running(&s.id) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!r.is_running(&s.id), "relay run must finish");
        let branch = format!("krino/t{}-fix-main-rs", task.id);
        let worktree = relay_repo
            .parent()
            .unwrap()
            .join("relay-repo.worktrees")
            .join(branch.replace('/', "-"));
        assert!(worktree.join("main.rs").is_file(), "relay worktree must exist: {}", worktree.display());
        assert!(
            std::fs::read_to_string(worktree.join("main.rs")).unwrap().contains("// relay edit"),
            "the relay edit must land in the relay worktree, not the shared checkout"
        );
        assert!(
            !std::fs::read_to_string(relay_repo.join("main.rs")).unwrap().contains("// relay edit"),
            "the shared relay checkout must stay untouched"
        );
        // Main never prepared a worktree in its own checkout.
        assert!(
            !local_repo.parent().unwrap().join("local-repo.worktrees").exists(),
            "main must not prepare a worktree locally for a relay run"
        );
        assert!(
            !std::fs::read_to_string(local_repo.join("main.rs")).unwrap().contains("// relay edit")
        );
        // The session now runs in the relay worktree.
        assert_eq!(r.store.session(&s.id).unwrap().workspace, worktree.to_string_lossy());
        assert_eq!(r.store.task(task.id).unwrap().status, "done");
        server.abort();
        drop(rt_tokio);
    }

    #[test]
    fn relay_zero_mcp_report_does_not_complete_without_the_claimed_deliverable() {
        // N2 (T-3): a relay turn that replies DONE without creating
        // the brief-named file must not auto-report the mission done.
        // The run fails with the missing deliverable named, the task
        // stays active, and the session needs the operator.
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_root = relay_dir.path().join("relay-state");
        let relay_store = crate::store::Store::open(&relay_root).unwrap();
        let (relay_key, _) = crate::auth::generate_relay_key(&relay_store, "main-test").unwrap();
        let relay_state = crate::relay::server::RelayState::new(
            relay_store.clone(),
            relay_root.clone(),
            crate::relay::server::relay_id(&relay_store).unwrap(),
        );
        let rt_tokio = tokio::runtime::Runtime::new().unwrap();
        let listener = rt_tokio
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = rt_tokio.spawn(crate::relay::server::serve_relay_on(listener, relay_state));

        let (r, dir) = queue_fixture();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        // Fake CLI: reads the prompt's first line, claims DONE, and
        // creates nothing — the stand-in shape from live T-3.
        let fake = dir.path().join("fake-cli.sh");
        std::fs::write(&fake, "#!/bin/sh\nIFS= read -r line\necho \"DONE\"\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = r
            .store
            .create_runtime(
                &json!({"name": "Relay Box", "driver": "relay", "config": {
                    "url": format!("http://127.0.0.1:{port}"),
                    "secret": relay_key,
                    "cli": fake.to_string_lossy(),
                    "default_workdir": repo.to_string_lossy(),
                }}),
                "operator",
            )
            .unwrap();
        let task = r
            .store
            .create_tasks(vec![NewTask {
                workspace: repo.to_string_lossy().to_string(),
                title: "Write the greeting file".into(),
                brief: "Create relay-hello2.txt in the workspace with a greeting.".into(),
                done_when: Some("relay-hello2.txt exists with a greeting.".into()),
                priority: "p2".into(),
                created_by: "operator".into(),
                ..Default::default()
            }])
            .unwrap()
            .remove(0);
        r.store
            .db()
            .execute("UPDATE tasks SET status='active' WHERE id=?1", rusqlite::params![task.id])
            .unwrap();
        let s = r
            .store
            .create_session(NewSession {
                id: None,
                name: "relay-lead".into(),
                workspace: repo.to_string_lossy().to_string(),
                origin: "launched".into(),
                tool: runtime.id.clone(),
                model: None,
                permissions: "guarded".into(),
                parent_id: None,
                task_id: Some(task.id),
                schedule_id: None,
                env: None,
                prompt: None,
                agent_id: Some("writer".into()),
                ..Default::default()
            })
            .unwrap();
        r.store.take_pending(&s.id).unwrap();
        r.launch(&s.id, "start", "Write the greeting file", false, None).unwrap();

        let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while r.is_running(&s.id) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!r.is_running(&s.id), "relay run must finish");
        assert!(!repo.join("relay-hello2.txt").exists(), "the stand-in must not create the file");
        assert_eq!(r.store.task(task.id).unwrap().status, "active", "unverified mission must not report done");
        let runs = r.store.runs(&s.id).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].exit_code, Some(1), "unverified deliverable fails the run");
        let session = r.store.session(&s.id).unwrap();
        assert_eq!(session.state, "needs_you");
        assert_eq!(session.waiting.as_deref(), Some("failed"));
        let events: Vec<String> = {
            let db = r.store.db();
            let mut st = db.prepare("SELECT data FROM events WHERE session_id=?1 ORDER BY id").unwrap();
            st.query_map([&s.id], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<std::result::Result<Vec<_>, _>>()
                .unwrap()
        };
        assert!(
            events.iter().any(|e| e.contains("RUN_ERROR") && e.contains("relay-hello2.txt")),
            "the missing deliverable must be named in the failure: {events:?}"
        );
        server.abort();
        drop(rt_tokio);
    }

    #[test]
    fn relay_abandoned_launch_aborts_the_relay_child() {
        // N1: when main abandons a relay run after dispatching it
        // (here the prepared-run record fails: the relay answered
        // with so many profile-file hashes that the 32KiB prepared
        // bound trips), the relay child must be aborted — not left
        // running as an orphan the way the T-2 hold left two
        // relay-cli.sh processes behind.
        use std::io::{BufRead, BufReader, Read, Write};
        let abort_seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let abort_flag = abort_seen.clone();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mock = std::thread::spawn(move || {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
            let mut handled = 0;
            while handled < 2 && std::time::Instant::now() < until {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                    continue;
                };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).unwrap_or(0) == 0 {
                    continue;
                }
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
                if first.starts_with("POST /relay/v1/runs ") {
                    // Far more file hashes than the 32KiB prepared
                    // record can hold: the launch must fail after
                    // dispatch, and then abort the relay run.
                    let mut hashes = String::new();
                    for i in 0..400 {
                        hashes.push_str(&format!("{{\"path\":\"profile-{i:03}.md\",\"sha256\":\"{}\"}}", "a".repeat(64)));
                        hashes.push(',');
                    }
                    hashes.pop();
                    let body = format!("{{\"relay_run_id\":\"rr-abort-1\",\"file_hashes\":[{hashes}],\"status\":\"running\"}}");
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                } else if first.starts_with("POST /relay/v1/runs/rr-abort-1/abort") {
                    abort_flag.store(true, std::sync::atomic::Ordering::Release);
                    let body = r#"{"ok":true,"status":"aborted"}"#;
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                }
                let _ = stream.flush();
                handled += 1;
            }
        });

        let (r, dir) = queue_fixture();
        let runtime = r
            .store
            .create_runtime(
                &json!({"name": "Relay Box", "driver": "relay", "config": {
                    "url": format!("http://127.0.0.1:{port}"),
                    "secret": "krino_relay_mock-secret",
                    "cli": "/bin/true",
                    "default_workdir": dir.path().to_string_lossy(),
                }}),
                "operator",
            )
            .unwrap();
        let s = r
            .store
            .create_session(NewSession {
                id: None,
                name: "relay-lead".into(),
                workspace: dir.path().to_string_lossy().to_string(),
                origin: "launched".into(),
                tool: runtime.id.clone(),
                model: None,
                permissions: "guarded".into(),
                parent_id: None,
                task_id: None,
                schedule_id: None,
                env: None,
                prompt: None,
                agent_id: Some("writer".into()),
                ..Default::default()
            })
            .unwrap();
        r.store.take_pending(&s.id).unwrap();
        let err = r.launch(&s.id, "start", "Do it", false, None).unwrap_err();
        assert!(err.message.contains("Prepared native authority exceeds its private bound"), "launch error: {err:?}");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !abort_seen.load(std::sync::atomic::Ordering::Acquire) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(abort_seen.load(std::sync::atomic::Ordering::Acquire), "abandoned relay run was not aborted");
        let _ = mock.join();
    }

    #[test]
    fn relay_abort_kills_a_blocked_child_and_its_group() {
        // N1, relay side: abort must kill the child's whole process
        // group — a child blocked on stdin (the live-test orphan
        // shape: relay-cli.sh blocked in `cat`) must not survive it.
        let relay_dir = tempfile::tempdir().unwrap();
        let relay_root = relay_dir.path().join("relay-state");
        let relay_store = crate::store::Store::open(&relay_root).unwrap();
        let (relay_key, _) = crate::auth::generate_relay_key(&relay_store, "main-test").unwrap();
        let relay_state = crate::relay::server::RelayState::new(
            relay_store.clone(),
            relay_root.clone(),
            crate::relay::server::relay_id(&relay_store).unwrap(),
        );
        let rt_tokio = tokio::runtime::Runtime::new().unwrap();
        let listener = rt_tokio
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = rt_tokio.spawn(crate::relay::server::serve_relay_on(listener, relay_state));

        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let fake = dir.path().join("blocking-cli.sh");
        std::fs::write(&fake, "#!/bin/sh\necho $$ > child.pid\ncat > /dev/null\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let endpoint = crate::relay::client::RelayEndpoint::from_parts(&format!("http://127.0.0.1:{port}"), &relay_key).unwrap();
        let dispatched = crate::relay::client::dispatch_run(
            &endpoint,
            &crate::relay::protocol::RelayRunRequest {
                run_id: 7,
                session_id: "s-blocked".into(),
                cwd: repo.to_string_lossy().to_string(),
                argv: vec![fake.to_string_lossy().to_string()],
                env: vec![],
                profile_files: vec![],
                prompt: "Do it".into(),
                model: None,
                flags: vec![],
                allowed_dirs: vec![],
                lease: None,
                worker: None,
            },
        )
        .unwrap();
        let pid_file = repo.join("child.pid");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let pid: u32 = loop {
            if let Ok(text) = std::fs::read_to_string(&pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    break pid;
                }
            }
            assert!(std::time::Instant::now() < until, "blocked relay child never started");
            std::thread::sleep(std::time::Duration::from_millis(10));
        };
        crate::relay::client::abort_run(&endpoint, &dispatched.relay_run_id).unwrap();
        let status = crate::relay::client::fetch_run_status(&endpoint, &dispatched.relay_run_id).unwrap();
        assert_eq!(status["status"], "aborted");
        #[cfg(unix)]
        {
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                let alive = unsafe { libc::kill(pid as i32, 0) } == 0;
                if !alive {
                    break;
                }
                assert!(std::time::Instant::now() < until, "aborted relay child {pid} still alive");
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        server.abort();
        drop(rt_tokio);
    }

    #[test]
    fn unmapped_tier_blocks_instead_of_falling_back() {
        let (r, dir) = queue_fixture();
        r.store.update_settings(&json!({"copilot_path":dir.path().join("no-cli.exe")})).unwrap();
        r.store.update_agent("coder",&json!({"model":"gpt-x"}),"operator").unwrap();
        let task = r.store.create_tasks(vec![NewTask {
            workspace:dir.path().display().to_string(), title:"Review".into(), priority:"p2".into(),
            agent_id:Some("coder".into()), model:Some("tier:workhorse".into()), auto:true,
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        r.tick().unwrap();
        let blocked = r.store.task(task.id).unwrap();
        assert_eq!(blocked.status, "blocked");
        assert_eq!(blocked.note.as_deref(),Some("Workhorse isn't set up. Set it in Settings → Models, or pick another model."));
        assert!(!blocked.auto && blocked.owner_session.is_none());
        assert!(!r.store.task_has_run(task.id).unwrap());
        assert_eq!(r.busy(),0);
        r.store.update_settings(&json!({"model_tiers":{"workhorse":"mai-code-2"}})).unwrap();
        r.store.task_action(task.id,"start").unwrap();
        let ready = r.store.dispatch_candidate(task.id).unwrap().unwrap();
        let bound = r.store.bind_queued_task(&ready, |_,_| "Review".into()).unwrap();
        assert_eq!(bound.model.as_deref(),Some("mai-code-2"));
    }

    #[test]
    fn mapped_tier_resolves() {
        let (r, _dir) = queue_fixture();
        r.store.update_settings(&json!({"model_tiers":{"workhorse":"mai-code-2"}})).unwrap();
        let coder = r.store.update_agent("coder",&json!({"model":"tier:workhorse"}),"operator").unwrap();
        let preview = r.agent_preview(&coder).unwrap();
        assert!(preview["flags"].as_array().unwrap().windows(2).any(|w| w == ["--model","mai-code-2"]));
    }

    #[test]
    fn a_runtime_instance_prepares_its_driver_not_its_id() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let rt = store.create_runtime(&json!({"name":"Copilot Work","driver":"copilot"}), "operator").unwrap();
        assert_eq!(rt.id, "copilot-work");
        store.update_agent("coder", &json!({"tool": rt.id}), "operator").unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = store.create_session(NewSession {
            name: "lead".into(),
            workspace: d.path().to_string_lossy().to_string(),
            origin: "launched",
            tool: rt.id.clone(),
            permissions: "guarded".into(),
            agent_id: Some("coder".into()),
            ..Default::default()
        }).unwrap();
        store.take_pending(&s.id).unwrap();
        let input = store.native_launch_inputs(&s).unwrap();
        let launch = r.profile_for(&input).unwrap().expect("coder has a profile");
        // The instance keeps its own id, but everything that branches on CLI behaviour uses
        // the driver: otherwise a second Copilot runtime would be treated as an unknown CLI.
        assert_eq!(launch.preview["driver"], json!("copilot"));
        let preview = r.agent_preview(&store.agent("coder").unwrap()).unwrap();
        assert_eq!(preview["tool"], json!("copilot-work"));
        assert_eq!(preview["runtime_driver"], json!("copilot"));
        assert_eq!(preview["capabilities"]["transport"], json!("copilot-jsonl"));
    }

    #[test]
    fn an_agent_whose_runtime_disappeared_fails_with_runtime_missing() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        store.update_agent("coder", &json!({"tool":"ghost"}), "operator").unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let err = r.agent_preview(&store.agent("coder").unwrap()).unwrap_err();
        assert_eq!(err.code, "RUNTIME_MISSING");
        assert!(err.message.contains("ghost"), "{}", err.message);
        // No ephemeral row is created and no built-in CLI is substituted.
        assert!(store.runtime("ghost").is_err());
    }

    #[test]
    fn m5_harness_unknown_provider_never_uses_configured_copilot() {
        let (runner, _dir) = queue_fixture();
        let settings = Settings { copilot_path:Some(std::env::current_exe().unwrap().display().to_string()), ..Settings::default() };
        assert!(runner.exe_for("server",&settings).is_err());
    }

    fn command_instructions(cmd: &Command) -> PathBuf {
        let dirs=cmd.get_envs().find(|(k,_)|*k=="COPILOT_CUSTOM_INSTRUCTIONS_DIRS")
            .unwrap().1.unwrap().to_string_lossy();
        profile::instructions_file(std::path::Path::new(dirs.rsplit(',').next().unwrap()),"writer")
    }

    #[test]
    #[cfg(windows)]
    fn m5_step_profile_native_processes_receive_distinct_ids_and_profiles() {
        let (r, dir) = queue_fixture();
        r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap(),
            "agency_path":std::env::current_exe().unwrap(),
            "model_tiers":{"workhorse":"builder","frontier":"reviewer"}})).unwrap();
        let coder = r.store.update_agent("coder",&json!({"mode":"standing"}),"operator").unwrap();
        let extra = dir.path().join("native-extra");
        std::fs::create_dir(&extra).unwrap();
        let project = r.store.workspace_id(dir.path().to_str().unwrap()).unwrap();
        let workspace = canonicalize_existing_dir(dir.path().to_str().unwrap()).unwrap();
        let extra = canonicalize_existing_dir(extra.to_str().unwrap()).unwrap();
        r.store.set_workspace_allowed_dirs(project,&[workspace.clone(),extra.clone()],"operator").unwrap();
        let captured = Arc::new(Mutex::new(Vec::new()));
        for (tool,spec,model,permissions) in [("copilot","tier:workhorse","builder","guarded"),("agency","tier:frontier","reviewer","read-only")] {
            let task = r.store.create_tasks(vec![NewTask {
                workspace:dir.path().display().to_string(), title:model.into(), priority:"p2".into(), auto:true,
                agent_id:Some(coder.id.clone()), tool:Some(tool.into()), model:Some(spec.into()), permissions:Some(permissions.into()),
                created_by:"operator".into(), ..Default::default()
            }]).unwrap().remove(0);
            let candidate = r.store.dispatch_candidate(task.id).unwrap().unwrap();
            let mut input = Store::profile_inputs_in(&r.store.db(),&coder).unwrap();
            input.allowed_dirs = r.store.effective_grants_for_run(&candidate.session_id,Some(task.id),project,Some("coder"),now_ms()).unwrap().allowed_dirs;
            input.agent.project = Some(workspace.clone());
            let preview = r.composed_preview(input,&r.store.settings().unwrap(),&task.tool,&task.model,&task.permissions).unwrap();
            let preview_dirs:Vec<String> = preview["flags"].as_array().unwrap().windows(2)
                .filter(|w|w[0]=="--add-dir").map(|w|w[1].as_str().unwrap().into()).collect();
            assert_eq!(preview_dirs,std::slice::from_ref(&extra));
            let id = candidate.session_id.clone();
            let expected = id.clone();
            let capture = captured.clone();
            *r.before_release.lock().unwrap()=Some(Box::new(move |cmd| {
                let args: Vec<_> = cmd.get_args().filter_map(|s| s.to_str()).collect();
                assert_eq!(args.first(),Some(&if tool=="agency" { "copilot" } else { "--session-id" }));
                assert!(args.windows(2).any(|w| w==["--model",model]));
                assert!(args.windows(2).any(|w| w==["--session-id",&expected]));
                assert_eq!(args.windows(2).filter(|w|w[0]=="--add-dir").map(|w|w[1]).collect::<Vec<_>>(),preview_dirs);
                assert_eq!(args.windows(2).any(|w| w==["--deny-tool","write"]), permissions=="read-only");
                let dirs = cmd.get_envs().find(|(k,_)| *k=="COPILOT_CUSTOM_INSTRUCTIONS_DIRS")
                    .unwrap().1.unwrap().to_str().unwrap();
                let path = PathBuf::from(dirs.rsplit(',').next().unwrap());
                assert!(profile::instructions_file(&path,"coder").is_file());
                capture.lock().unwrap().push((expected,path));
            }));
            assert!(r.dispatch_task(candidate).unwrap());
            wait_native_exit(&r,&id);
            let runs = r.store.runs(&id).unwrap();
            assert_eq!(runs.len(),1);
            assert!(runs[0].activated_at.is_some());
            assert_eq!(runs[0].resolved_model.as_deref(),Some(model));
        }
        let launched = captured.lock().unwrap();
        assert_ne!(launched[0].0,launched[1].0);
        assert_ne!(launched[0].1,launched[1].1);
        assert_eq!(r.store.agent("coder").unwrap(),coder);
    }

    #[test]
    #[cfg(windows)]
    fn structural_directory_argv_keeps_snapshot_operand_during_aba() {
        let (r,dir)=queue_fixture();
        r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
        let original=dir.path().join("grant");
        let saved=dir.path().join("saved");
        let substituted=dir.path().join("substituted");
        std::fs::create_dir(&original).unwrap();
        std::fs::create_dir(&substituted).unwrap();
        let s=r.store.create_session(NewSession{name:"Directory ABA".into(),workspace:dir.path().to_string_lossy().into(),
            origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
        let a=r.store.request_approval(NewApproval{scope_kind:"dir_access".into(),target:original.to_string_lossy().into(),
            session_id:Some(s.id.clone()),workspace_id:Some(s.workspace_id),agent_id:Some("writer".into()),
            task_id:None,reason:"Immutable operand".into(),minutes:None}).unwrap();
        r.store.decide_approval(&a.id,&a.decision_id,ApprovalDecision::Approve{
            expires_at:None,max_uses:None,add_to_project_dirs:false},now_ms()).unwrap();
        r.store.take_pending(&s.id).unwrap();
        let expected=canonicalize_existing_dir(original.to_str().unwrap()).unwrap();
        let (o,b,d)=(original.clone(),saved.clone(),substituted.clone());
        *r.during_profile.lock().unwrap()=Some(Box::new(move || {
            std::fs::rename(&o,&b).unwrap();
            assert!(quiet_test_command("cmd.exe").args(["/c","mklink","/J"]).arg(&o).arg(&d).output().unwrap().status.success());
        }));
        let o=original.clone();
        *r.before_release.lock().unwrap()=Some(Box::new(move |cmd| {
            // Restore before the endpoint authority/grant checks, but inspect the real assembled argv.
            std::fs::remove_dir(&o).unwrap();
            std::fs::rename(&saved,&o).unwrap();
            let args=cmd.get_args().map(|a|a.to_string_lossy().into_owned()).collect::<Vec<_>>();
            assert!(args.windows(2).any(|w|w==["--add-dir",&expected]),
                "during-assembly resolution must not replace the validated canonical operand: {args:?}");
        }));
        r.launch(&s.id,"start","Read approved directory",false,None).unwrap();
        wait_native_exit(&r,&s.id);
        assert!(r.store.runs(&s.id).unwrap()[0].activated_at.is_some());
        assert_eq!(r.store.approval(&a.id).unwrap().uses,1);
        let grants:Value=serde_json::from_str(&r.store.meta(&format!("run-grants:{}",r.store.runs(&s.id).unwrap()[0].id)).unwrap().unwrap()).unwrap();
        assert_eq!(grants["allowed_dirs"],json!([canonicalize_existing_dir(original.to_str().unwrap()).unwrap()]));
    }

    #[test]
    fn structural_same_agent_profiles_are_owned_before_hash_and_after_release() {
        for interval in ["before_hash","after_hash"] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            r.store.update_agent("writer",&json!({"instructions":"PROFILE_FIRST_PRIVATE"}),"operator").unwrap();
            let make=|name:&str|r.store.create_session(NewSession{name:name.into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            let first=make("First captured profile");
            let second=make("Second captured profile");
            let rr=r.clone();
            let interleave=move || {
                rr.store.update_agent("writer",&json!({"instructions":"PROFILE_SECOND_PRIVATE"}),"operator").unwrap();
                *rr.before_release.lock().unwrap()=Some(Box::new(|cmd| {
                    let text=std::fs::read_to_string(command_instructions(cmd)).unwrap();
                    assert!(text.contains("PROFILE_SECOND_PRIVATE") && !text.contains("PROFILE_FIRST_PRIVATE"));
                }));
                rr.launch(&second.id,"start","Second profile",false,None).unwrap();
                assert!(rr.store.runs(&second.id).unwrap()[0].activated_at.is_some());
                rr.store.update_agent("writer",&json!({"instructions":"PROFILE_FIRST_PRIVATE"}),"operator").unwrap();
            };
            if interval=="before_hash" {
                let rr=r.clone();
                *r.after_profile.lock().unwrap()=Some(Box::new(move || {
                    interleave();
                    *rr.before_release.lock().unwrap()=Some(Box::new(|cmd| {
                        let text=std::fs::read_to_string(command_instructions(cmd)).unwrap();
                        assert!(text.contains("PROFILE_FIRST_PRIVATE") && !text.contains("PROFILE_SECOND_PRIVATE"),
                            "first preparation read another launch's bytes before initial hash");
                    }));
                }));
            } else {
                *r.before_release.lock().unwrap()=Some(Box::new(move |cmd| {
                    let file=command_instructions(cmd);
                    let before=std::fs::read(&file).unwrap();
                    interleave();
                    assert_eq!(std::fs::read(file).unwrap(),before,"later release must not mutate first launch's profile");
                }));
            }
            r.launch(&first.id,"start","First profile",false,None).unwrap();
            wait_native_exit(&r,&first.id);
            assert!(r.store.runs(&first.id).unwrap()[0].activated_at.is_some());
            r.shutdown();
        }
    }

    #[test]
    fn structural_consumed_input_retires_only_its_successful_turn() {
        for later in [false,true] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let s=r.store.create_session(NewSession{name:"Input lifecycle".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
            Store::with_mutation_authority(Some(scope.clone()),||r.store.queue_operator_message(&s.id,"STAMPED_FIRST",true,|m|m.join("\n"))).unwrap();
            r.store.set_pending(&s.id,"resume","Conflicting publishing",true).unwrap();
            r.tick().unwrap();
            assert_eq!(r.store.session(&s.id).unwrap().waiting.as_deref(),Some("approval_context"));
            r.store.queue_operator_resume(&s.id,"Recover safely","Recover safely").unwrap();
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                if later {
                    let mut scope=Store::mutation_authority_in(&rr.store.db()).unwrap();scope["approved"]=json!(true);
                    Store::with_mutation_authority(Some(scope),||rr.store.queue_operator_message(&sid,"STAMPED_LATER",true,|m|m.join("\n"))).unwrap();
                }
                rr.store.finish_run(run,Some(0),"ok",|_,_|panic!("unbound")).unwrap();
            }));
            let pending=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"resume",&pending.prompt,false,Some(&pending)).unwrap();
            wait_native_exit(&r,&s.id);
            let refs=r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().unwrap_or_else(||"[]".into());
            let refs:Vec<Value>=serde_json::from_str(&refs).unwrap();
            assert_eq!(refs.len(),usize::from(later),"retire exactly the successful turn, not the conversation");
            r.store.queue_operator_resume(&s.id,"Independent operator request","Independent operator request").unwrap();
            r.store.set_pending(&s.id,"answers","Explicit independent allow_publish",true).unwrap();
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            assert!(p.publish,"old consumed references must not strip an independent authorization");
            let result=r.launch(&s.id,"answers",&p.prompt,true,Some(&p));
            if later {
                assert_eq!(result.unwrap_err().code,"APPROVAL_CONTEXT_CHANGED");
                assert!(r.store.peek_pending(&s.id).unwrap().unwrap().prompt.contains("STAMPED_LATER"));
            } else {
                result.unwrap();
                wait_native_exit(&r,&s.id);
                assert!(r.store.runs(&s.id).unwrap().iter().any(|run|run.permissions.as_deref()==Some("guarded+publish") && run.activated_at.is_some()));
                r.open_terminal(&s.id).unwrap();
                wait_native_exit(&r,&s.id);
                assert!(r.store.runs(&s.id).unwrap().iter().any(|run|run.kind=="interactive" && run.activated_at.is_some()));
            }
            r.shutdown();
        }
    }

    #[test]
    fn structural_removed_ordinary_schedule_allows_resume_and_open_without_env() {
        for historical in [false,true] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let sc=r.store.create_schedule(NewSchedule{name:"Ordinary".into(),prompt:"Scheduled".into(),
                workspace:dir.path().to_string_lossy().into(),spec:json!({"every":"5m","env":{"NODE_OPTIONS":"--old-schedule","PLAIN_OLD_ENV":"old"}}),
                made_by:Some("operator".into()),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            r.store.db().execute("UPDATE schedules SET next_run_at=0 WHERE id=?1",[&sc.id]).unwrap();
            r.tick().unwrap();
            let sid=r.store.schedule(&sc.id).unwrap().session_id.unwrap();
            wait_native_exit(&r,&sid);
            if historical {r.store.db().execute("DELETE FROM schedules WHERE id=?1",[&sc.id]).unwrap();}
            else {assert!(r.store.remove_schedule(&sc.id).unwrap());}
            r.store.queue_operator_resume(&sid,"Resume retained conversation","Resume retained conversation").unwrap();
            *r.before_release.lock().unwrap()=Some(Box::new(|cmd| {
                assert!(!cmd.get_envs().any(|(k,_)|k=="NODE_OPTIONS" || k=="PLAIN_OLD_ENV"),
                    "removed schedule must not supply environment privileges");
                assert!(!cmd.get_args().any(|a|a=="--allow-all"));
            }));
            let p=r.store.peek_pending(&sid).unwrap().unwrap();
            r.launch(&sid,"resume",&p.prompt,false,Some(&p)).unwrap();
            wait_native_exit(&r,&sid);
            r.open_terminal(&sid).unwrap();
            wait_native_exit(&r,&sid);
            assert!(r.store.runs(&sid).unwrap().iter().any(|run|run.kind=="interactive" && run.activated_at.is_some()));
        }
    }

    #[test]
    fn structural_schedule_removal_after_preparation_and_stamped_orphans_stay_fenced() {
        for stamped in [false,true] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let sc=r.store.create_schedule(NewSchedule{name:"Removal fence".into(),prompt:"Scheduled".into(),
                workspace:dir.path().to_string_lossy().into(),spec:json!({"every":"5m"}),
                made_by:Some("operator".into()),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            if stamped {
                let fingerprint=Store::execution_authority_in(&r.store.db(),&format!("schedule:{}",sc.id)).unwrap();
                r.store.set_meta(&format!("approved-work:schedule:{}",sc.id),&fingerprint).unwrap();
            }
            let s=r.store.create_schedule_session(NewSession{name:"Retained".into(),workspace:dir.path().to_string_lossy().into(),
                schedule_id:Some(sc.id.clone()),origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),
                agent_id:Some("writer".into()),..Default::default()},&sc.id).unwrap();
            let store=r.store.clone();
            *r.before_release.lock().unwrap()=Some(Box::new(move |_| {store.remove_schedule(&sc.id).unwrap();}));
            let error=r.launch(&s.id,"start","Prepared before removal",false,None).unwrap_err();
            assert_eq!(error.code,"APPROVAL_CONTEXT_CHANGED");
            assert!(r.store.runs(&s.id).unwrap().iter().all(|run|run.activated_at.is_none()));
            if stamped {
                r.store.queue_operator_resume(&s.id,"Recover conversation only","Recover conversation only").unwrap();
                let p=r.store.peek_pending(&s.id).unwrap().unwrap();
                let error=r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap_err();
                assert_eq!(error.code,"APPROVAL_CONTEXT_CHANGED","missing stamped schedule cannot inherit ordinary absence");
            }
        }
    }

    #[test]
    fn structural_native_mail_delivery_and_interrupted_recovery_keep_exact_sources() {
        for outcome in ["ok","interrupted"] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let s=r.store.create_session(NewSession{name:"Native delivery lifecycle".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            r.store.take_pending(&s.id).unwrap();
            let source=stamped_mail(&r,&s,Some(&s.id),"EXACT_NATIVE_SOURCE");
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                let delivered=native_call(&rr,&sid,run,"messages",json!({}));
                assert!(delivered.to_string().contains("EXACT_NATIVE_SOURCE"));
                // This unread source arrived after the consumed inbox delivery; it is not owned by that delivery.
                let later=stamped_mail(&rr,&rr.store.session(&sid).unwrap(),Some(&sid),"UNCONSUMED_LATER_SOURCE");
                assert_ne!(later,source);
                rr.store.finish_run(run,if outcome=="ok" {Some(0)} else {None},outcome,|_,_|panic!("unbound")).unwrap();
            }));
            r.launch(&s.id,"start","Read stamped inbox",false,None).unwrap();
            wait_native_exit(&r,&s.id);
            let run=r.store.runs(&s.id).unwrap()[0].id;
            let refs=r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().unwrap();
            let refs:Vec<Value>=serde_json::from_str(&refs).unwrap();
            if outcome=="ok" {
                assert!(refs.is_empty(),"actual read source retires only on successful turn");
            } else {
                assert_eq!(refs.len(),1);
                assert_eq!(refs[0]["id"],source);
                assert_eq!(refs[0]["run"],run);
                r.store.queue_operator_resume(&s.id,"Explicit interrupted recovery","Explicit interrupted recovery").unwrap();
                let rr=r.clone();let sid=s.id.clone();
                *r.after_release.lock().unwrap()=Some(Box::new(move |retry| {
                    let refs:Vec<Value>=serde_json::from_str(&rr.store.meta(&format!("pending-inputs:{sid}")).unwrap().unwrap()).unwrap();
                    assert_eq!(refs[0]["run"],run,"recovery must retain the original delivery identity");
                    assert_eq!(refs[0]["recovery_run"],retry);
                    rr.store.finish_run(retry,Some(0),"ok",|_,_|panic!("unbound")).unwrap();
                }));
                let p=r.store.peek_pending(&s.id).unwrap().unwrap();
                r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();
                wait_native_exit(&r,&s.id);
                assert_eq!(r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().as_deref(),Some("[]"));
            }
            let history=r.store.session_mail(&s.id,100).unwrap();
            assert!(history.iter().any(|m|m["body"]=="UNCONSUMED_LATER_SOURCE"));
            assert!(r.store.meta(&format!("input-authority:mail:{source}")).unwrap().is_some(),"source stamp remains durable history");
        }
    }

    #[test]
    fn structural_generic_reconcile_preserves_each_approval_context_producer() {
        for producer in ["materialization","prelaunch","unreleased","legacy"] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let s=r.store.create_session(NewSession{name:"Durable producer hold".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            r.store.take_pending(&s.id).unwrap();
            let separate=r.store.request_approval(NewApproval{scope_kind:"dir_access".into(),target:dir.path().to_string_lossy().into(),
                session_id:Some(s.id.clone()),task_id:None,workspace_id:Some(s.workspace_id),agent_id:Some("writer".into()),
                reason:"Separate pending approval".into(),minutes:None}).unwrap();
            r.store.db().execute("UPDATE sessions SET state='idle',waiting=NULL WHERE id=?1",[&s.id]).unwrap();
            match producer {
                "materialization"=>{
                    let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
                    Store::with_mutation_authority(Some(scope),||r.store.queue_operator_message(&s.id,"HELD_INPUT",false,|m|m.join("\n"))).unwrap();
                    r.store.update_agent("writer",&json!({"instructions":"changed"}),"operator").unwrap();
                    assert!(!r.store.inbox_to_pending(&s.id,|m|m.join("\n")).unwrap());
                }
                "prelaunch"=>{
                    let fingerprint=Store::execution_authority_in(&r.store.db(),&format!("session:{}",s.id)).unwrap();
                    r.store.set_meta(&format!("approved-work:session:{}",s.id),&fingerprint).unwrap();
                    r.store.update_agent("writer",&json!({"instructions":"changed"}),"operator").unwrap();
                    assert!(r.store.hold_stale_authorized_work("session",&s.id).unwrap());
                }
                "unreleased"=>{
                    let attempt=r.store.launch_attempt(&s.id,None).unwrap();
                    r.store.hold_launch_if_current(&s.id,&attempt).unwrap();
                }
                _=>{r.store.db().execute("UPDATE sessions SET state='needs_you',waiting='approval_context' WHERE id=?1",[&s.id]).unwrap();}
            }
            r.store.db().execute("UPDATE approvals SET expires_at=1 WHERE id=?1",[&separate.id]).unwrap();
            r.store.reconcile_expired_approvals(now_ms()).unwrap();
            assert!(r.store.peek_pending(&s.id).unwrap().unwrap().prompt.contains("expired"));
            assert_eq!(r.store.session(&s.id).unwrap().waiting.as_deref(),Some("approval_context"),"{producer}");
            r.store.update_agent("writer",&json!({"instructions":""}),"operator").unwrap();
            r.tick().unwrap();
            let reopened=Store::open(&r.store.root).unwrap();
            reopened.recover_interrupted().unwrap();
            let restarted=Runner::new(reopened,Arc::new(Tokens::default()),1);
            restarted.tick().unwrap();
            assert!(restarted.store.runs(&s.id).unwrap().is_empty(),"{producer}: restored configuration is not recovery");
            restarted.store.queue_operator_resume(&s.id,"Blank is not recovery","").unwrap();
            restarted.tick().unwrap();
            assert!(restarted.store.runs(&s.id).unwrap().is_empty(),"{producer}: blank Resume is not recovery");
            restarted.store.queue_operator_resume(&s.id,"Explicit safe recovery","Explicit safe recovery").unwrap();
            restarted.store.inbox_to_pending(&s.id,|m|m.join("\n")).unwrap();
            let p=restarted.store.peek_pending(&s.id).unwrap().unwrap();
            restarted.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();
            wait_native_exit(&restarted,&s.id);
            assert!(restarted.store.runs(&s.id).unwrap()[0].activated_at.is_some(),"{producer}");
        }
    }

    #[test]
    fn structural_fix1_native_delivery_survives_stop_and_failed_recovery_start() {
        for kind in ["mail","operator"] {
            for stopped in [true,false] {
                let (r,dir)=queue_fixture();
                let executable=std::env::current_exe().unwrap();
                r.store.update_settings(&json!({"copilot_path":executable})).unwrap();
                let s=r.store.create_session(NewSession{name:"Typed delivery recovery".into(),workspace:dir.path().to_string_lossy().into(),
                    origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
                r.store.take_pending(&s.id).unwrap();
                if kind=="mail" {stamped_mail(&r,&s,Some(&s.id),"DELIVERED_RECOVERY_SOURCE");}
                else {
                    let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
                    Store::with_mutation_authority(Some(scope),||r.store.queue_operator_message(&s.id,"DELIVERED_RECOVERY_SOURCE",false,|m|m.join("\n"))).unwrap();
                }
                let rr=r.clone();let sid=s.id.clone();
                *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                    assert!(native_call(&rr,&sid,run,"messages",json!({})).to_string().contains("DELIVERED_RECOVERY_SOURCE"));
                    rr.store.finish_run(run,None,if stopped {"stopped"} else {"interrupted"},|_,_|panic!("unbound")).unwrap();
                }));
                r.launch(&s.id,"start","Read once",false,None).unwrap();
                wait_native_exit(&r,&s.id);
                let original=r.store.runs(&s.id).unwrap()[0].id;
                r.store.queue_operator_resume(&s.id,"Safe explicit recovery","Safe explicit recovery").unwrap();
                if !stopped {
                    r.store.update_settings(&json!({"copilot_path":dir.path().join("unavailable.exe")})).unwrap();
                    r.tick().unwrap();
                    assert_eq!(r.store.runs(&s.id).unwrap().len(),1,"failure must precede start_run");
                    r.store.update_settings(&json!({"copilot_path":executable})).unwrap();
                }
                let reopened=Store::open(&r.store.root).unwrap();
                reopened.recover_interrupted().unwrap();
                reopened.queue_operator_resume(&s.id,"Retry safe recovery","Retry safe recovery").unwrap();
                let next=dir.runner(reopened);
                let rr=next.clone();let sid=s.id.clone();
                *next.after_release.lock().unwrap()=Some(Box::new(move |run| {
                    let refs:Vec<Value>=serde_json::from_str(&rr.store.meta(&format!("pending-inputs:{sid}")).unwrap().unwrap()).unwrap();
                    assert_eq!(refs[0]["run"],original);
                    rr.store.finish_run(run,Some(0),"ok",|_,_|panic!("unbound")).unwrap();
                }));
                let p=next.store.peek_pending(&s.id).unwrap().unwrap();
                next.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();
                wait_native_exit(&next,&s.id);
                assert_eq!(next.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().as_deref(),Some("[]"),
                    "{kind}, stopped={stopped}: successful recovery must retire its exact delivered source");
                next.store.set_pending(&s.id,"answers","Separate publication",true).unwrap();
                let p=next.store.peek_pending(&s.id).unwrap().unwrap();
                next.launch(&s.id,"answers",&p.prompt,true,Some(&p)).unwrap();
                wait_native_exit(&next,&s.id);
                next.open_terminal(&s.id).unwrap();
                wait_native_exit(&next,&s.id);
            }
        }
    }

    #[test]
    fn structural_fix1_interrupted_channel_recovery_is_exact_and_recipient_local() {
        let (r,dir)=queue_fixture();
        r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
        let make=|name:&str|r.store.create_session(NewSession{name:name.into(),workspace:dir.path().to_string_lossy().into(),
            origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
        let reader=make("Proved reader");let unread=make("Eligible unread receiver");
        r.store.take_pending(&reader.id).unwrap();r.store.take_pending(&unread.id).unwrap();
        let task=queue_task(&r,dir.path(),"Original unread assignment");
        let owner=queue_bind(&r,&task);
        let p=r.store.peek_pending(&owner.id).unwrap().unwrap();
        let run=r.store.start_run(&owner.id,"start",&p.prompt,"guarded","",Some(&p)).unwrap();
        r.store.activate_run(&owner.id,run,false,||Ok(())).unwrap();
        r.store.complete_task(task.id,Some(&owner.id),"Original unread assignment complete").unwrap();
        r.store.tx(|c|Store::accept_task_in(c,&Store::task_in(c,task.id)?,now_ms())).unwrap();
        r.settle_run(&owner.id,run,Some(0),"").unwrap();
        let source=stamped_mail(&r,&reader,None,"READ_CHANNEL_SOURCE");
        let original_stamp=r.store.meta(&format!("input-authority:mail:{source}")).unwrap();
        let rr=r.clone();let sid=reader.id.clone();
        *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
            assert!(native_call(&rr,&sid,run,"messages",json!({})).to_string().contains("READ_CHANNEL_SOURCE"));
            rr.store.finish_run(run,None,"interrupted",|_,_|panic!("unbound")).unwrap();
        }));
        r.launch(&reader.id,"start","Read channel",false,None).unwrap();wait_native_exit(&r,&reader.id);
        let outstanding=r.store.meta(&format!("pending-inputs:{}",reader.id)).unwrap().unwrap();
        let later=stamped_mail(&r,&reader,None,"UNREAD_CHANNEL_SOURCE");
        let other=dir.path().join("unrelated-project");std::fs::create_dir(&other).unwrap();
        r.store.workspace_id(other.to_str().unwrap()).unwrap();
        let new=make("New uncovered receiver");
        let next_task=queue_task(&r,dir.path(),"Rebound unread assignment");
        let rebound=queue_bind(&r,&next_task);
        assert_eq!(rebound.id,owner.id);
        r.store.queue_operator_resume(&reader.id,"Explicit safe channel recovery","Explicit safe channel recovery").unwrap();
        let rr=r.clone();let sid=reader.id.clone();
        *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
            for tool in ["state","messages"] {
                let result=native_call(&rr,&sid,run,tool,json!({})).to_string();
                assert!(!result.contains("UNREAD_CHANNEL_SOURCE"));
            }
            rr.store.finish_run(run,Some(0),"ok",|_,_|panic!("unbound")).unwrap();
        }));
        let p=r.store.peek_pending(&reader.id).unwrap().unwrap();
        r.launch(&reader.id,"resume",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&reader.id);
        assert_eq!(r.store.meta(&format!("pending-inputs:{}",reader.id)).unwrap().as_deref(),Some("[]"));
        assert_eq!(r.store.meta(&format!("input-authority:mail:{source}")).unwrap(),original_stamp,"never renew the broadcast");
        for receiver in [unread,new,rebound] {
            r.store.queue_operator_resume(&receiver.id,"Safe receiver control","Safe receiver control").unwrap();
            let rr=r.clone();let sid=receiver.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                for tool in ["state","messages"] {
                    let result=native_call(&rr,&sid,run,tool,json!({})).to_string();
                    assert!(!result.contains("READ_CHANNEL_SOURCE") && !result.contains("UNREAD_CHANNEL_SOURCE"));
                }
            }));
            let p=r.store.peek_pending(&receiver.id).unwrap().unwrap();
            r.launch(&receiver.id,"resume",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&receiver.id);
        }
        let foreign=make("Foreign recovery owner");
        r.store.set_meta(&format!("pending-inputs:{}",foreign.id),&outstanding).unwrap();
        r.store.queue_operator_resume(&foreign.id,"Cannot adopt another reader","Cannot adopt another reader").unwrap();
        let p=r.store.peek_pending(&foreign.id).unwrap().unwrap();
        assert_eq!(r.launch(&foreign.id,"resume",&p.prompt,false,Some(&p)).unwrap_err().code,"APPROVAL_CONTEXT_CHANGED");
        assert!(!r.store.db().query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1)",[later],|row|row.get::<_,bool>(0)).unwrap());
        r.store.set_pending(&reader.id,"answers","Separate publication",true).unwrap();
        let p=r.store.peek_pending(&reader.id).unwrap().unwrap();
        r.launch(&reader.id,"answers",&p.prompt,true,Some(&p)).unwrap();wait_native_exit(&r,&reader.id);
        r.open_terminal(&reader.id).unwrap();wait_native_exit(&r,&reader.id);
    }

    #[test]
    fn structural_fix1_delivery_recovery_does_not_cross_assignment_or_attempt() {
        for changed in ["assignment","attempt"] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let task=queue_task(&r,dir.path(),"Exact delivery assignment");
            let s=queue_bind(&r,&task);
            stamped_mail(&r,&s,Some(&s.id),"ASSIGNMENT_DELIVERY");
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                assert!(native_call(&rr,&sid,run,"messages",json!({})).to_string().contains("ASSIGNMENT_DELIVERY"));
                rr.store.finish_run(run,None,"interrupted",|_,_|"".into()).unwrap();
            }));
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"start",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            if changed=="assignment" {
                r.store.set_meta(&format!("task-assignment:{}",task.id),"new-assignment").unwrap();
            } else {
                let run=r.store.runs(&s.id).unwrap()[0].id;
                let mut identity=Store::native_receipt_identity_in(&r.store.db(),run).unwrap();
                identity["workflow_attempt"]=json!(999);
                r.store.set_meta(&format!("native-identity:{run}"),&identity.to_string()).unwrap();
            }
            let result=r.store.queue_operator_resume(&s.id,"Explicit but different owner","Explicit but different owner");
            if changed=="assignment" {assert_eq!(result.unwrap_err().code,"TASK_REASSIGNED");}
            else {result.unwrap();}
            let refs:Vec<Value>=serde_json::from_str(&r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().unwrap()).unwrap();
            assert!(refs[0]["recovery"].is_null(),"{changed}: old delivery must not be adopted");
        }
    }

    #[test]
    fn structural_fix2_failed_prompt_delivery_retains_typed_recovery_owner() {
        for outcome in ["failed","timeout"] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let s=r.store.create_session(NewSession{name:"Consumed prompt recovery".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            r.store.take_pending(&s.id).unwrap();
            let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
            Store::with_mutation_authority(Some(scope),||r.store.queue_operator_message(&s.id,"EXACT_FAILED_PROMPT_SOURCE",true,|m|m.join("\n"))).unwrap();
            let rr=r.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                rr.store.finish_run(run,Some(7),outcome,|_,_|panic!("unbound")).unwrap();
            }));
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"message",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            let original=r.store.runs(&s.id).unwrap()[0].id;
            r.store.queue_operator_resume(&s.id,"Explicit safe prompt recovery","Explicit safe prompt recovery").unwrap();
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                let refs:Vec<Value>=serde_json::from_str(&rr.store.meta(&format!("pending-inputs:{sid}")).unwrap().unwrap()).unwrap();
                assert_eq!(refs[0]["run"],original);
                assert_eq!(refs[0]["recovery_run"],run,"prompt-delivered source must have typed recovery ownership");
                if outcome=="timeout" {
                    let mut scope=Store::mutation_authority_in(&rr.store.db()).unwrap();scope["approved"]=json!(true);
                    Store::with_mutation_authority(Some(scope),||rr.store.queue_operator_message(&sid,"LATER_FAILED_PROMPT_SOURCE",true,|m|m.join("\n"))).unwrap();
                }
                rr.store.finish_run(run,Some(0),"ok",|_,_|panic!("unbound")).unwrap();
            }));
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            if outcome=="timeout" {
                let refs:Vec<Value>=serde_json::from_str(&r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().unwrap()).unwrap();
                assert_eq!(refs.len(),1,"a later source must survive the earlier recovery's retirement");
                assert!(refs[0]["run"].is_null());
                assert_eq!(r.open_terminal(&s.id).unwrap_err().code,"APPROVAL_CONTEXT_CHANGED");
                r.store.queue_operator_resume(&s.id,"A separate request still cannot publish this source","A separate request still cannot publish this source").unwrap();
                r.store.set_pending(&s.id,"answers","Cannot publish the later protected source",true).unwrap();
                let p=r.store.peek_pending(&s.id).unwrap().unwrap();
                assert_eq!(r.launch(&s.id,"answers",&p.prompt,true,Some(&p)).unwrap_err().code,"APPROVAL_CONTEXT_CHANGED");
                r.store.queue_operator_resume(&s.id,"Consume the later source safely","Consume the later source safely").unwrap();
                let rr=r.clone();
                *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                    rr.store.finish_run(run,Some(0),"ok",|_,_|panic!("unbound")).unwrap();
                }));
                let p=r.store.peek_pending(&s.id).unwrap().unwrap();
                r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            }
            assert_eq!(r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().as_deref(),Some("[]"));
            r.store.set_pending(&s.id,"answers","Separate independent publication",true).unwrap();
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"answers",&p.prompt,true,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            r.open_terminal(&s.id).unwrap();wait_native_exit(&r,&s.id);
        }
    }

    #[test]
    fn structural_fix2_manual_claim_delivery_separates_receipt_and_effective_assignment() {
        for channel in [false,true] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let task=r.store.create_tasks(vec![NewTask{workspace:dir.path().to_string_lossy().into(),
                title:"Manually claimed before reader launch".into(),auto:false,priority:"p2".into(),
                created_by:"operator".into(),..Default::default()}]).unwrap().remove(0);
            let s=r.store.create_session(NewSession{name:"Taskless native manual owner".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            r.store.take_pending(&s.id).unwrap();
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                native_call(&rr,&sid,run,"take_mission",json!({"mission":task.id}));
                rr.store.finish_run(run,Some(0),"ok",|_,_|"".into()).unwrap();
            }));
            r.launch(&s.id,"start","Claim supported manual mission",false,None).unwrap();wait_native_exit(&r,&s.id);
            assert!(r.store.session(&s.id).unwrap().task_id.is_none());
            assert_eq!(r.store.task(task.id).unwrap().owner_session.as_deref(),Some(s.id.as_str()));
            let source=stamped_mail(&r,&s,if channel {None} else {Some(&s.id)},"MANUAL_CLAIM_DELIVERY");
            let stamp=r.store.meta(&format!("input-authority:mail:{source}")).unwrap();
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                assert!(native_call(&rr,&sid,run,"messages",json!({})).to_string().contains("MANUAL_CLAIM_DELIVERY"));
                assert!(rr.store.runs(&sid).unwrap().last().unwrap().task_id.is_none());
                rr.store.finish_run(run,Some(7),"failed",|_,_|"".into()).unwrap();
            }));
            r.launch(&s.id,"resume","Read manual mission source",false,None).unwrap();wait_native_exit(&r,&s.id);
            if channel {
                let other=dir.path().join("unrelated-manual-project");std::fs::create_dir(&other).unwrap();
                r.store.workspace_id(other.to_str().unwrap()).unwrap();
            }
            r.store.queue_operator_resume(&s.id,"Explicit safe manual recovery","Explicit safe manual recovery").unwrap();
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                rr.store.finish_run(run,Some(0),"ok",|_,_|"".into()).unwrap();
                assert_eq!(rr.store.meta(&format!("pending-inputs:{sid}")).unwrap().as_deref(),Some("[]"));
            }));
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            assert_eq!(r.store.meta(&format!("input-authority:mail:{source}")).unwrap(),stamp);
            r.store.set_pending(&s.id,"answers","Separate publication after manual recovery",true).unwrap();
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"answers",&p.prompt,true,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            r.open_terminal(&s.id).unwrap();wait_native_exit(&r,&s.id);
        }
    }

    #[test]
    fn structural_fix3_bound_stopped_delivery_recovers_before_reclaim() {
        for (routine,drift) in [(false,"none"),(true,"none"),(false,"before_consume"),
            (false,"before_release"),(false,"reassign_reclaim")] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let (occurrence,s)=if routine {
                let row=r.store.create_routine(&json!({"name":"Stopped delivery routine",
                    "workspace":dir.path().to_str().unwrap(),"agent":"writer","enabled":false,"conversation":"continue",
                    "mission":{"title":"Bound routine reader","brief":"Read stamped source","done_when":"Reported"},
                    "repeat":{"kind":"interval","every_minutes":5}}),0,&crate::clock::local::OsLocalZone).unwrap();
                let occurrence=r.store.run_routine_now(&row.id,row.revision,"bound-read",100).unwrap();
                let task=r.store.task(occurrence.task_id).unwrap();
                (Some(occurrence),queue_bind(&r,&task))
            } else {
                let task=queue_task(&r,dir.path(),"Bound stopped reader");
                (None,queue_bind(&r,&task))
            };
            let task=s.task_id.unwrap();
            let epoch=Store::assignment_epoch_in(&r.store.db(),task).unwrap();
            stamped_mail(&r,&s,Some(&s.id),"BOUND_STOPPED_DELIVERY");
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                assert!(native_call(&rr,&sid,run,"messages",json!({})).to_string().contains("BOUND_STOPPED_DELIVERY"));
                rr.stop(&sid).unwrap();
            }));
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"start",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            let native=r.store.runs(&s.id).unwrap()[0].id;
            assert!(r.store.task(task).unwrap().owner_session.is_none());
            assert_eq!(Store::assignment_epoch_in(&r.store.db(),task).unwrap(),epoch);
            let before=r.store.task(task).unwrap();
            if drift=="reassign_reclaim" {
                r.reassign_task(task,"writer",None).unwrap();
                let rebound=queue_bind(&r,&r.store.task(task).unwrap());
                assert_ne!(rebound.id,s.id);
                assert_ne!(Store::assignment_epoch_in(&r.store.db(),task).unwrap(),epoch);
                assert_eq!(r.resume(&s.id,Some("Former assignment cannot recover")).unwrap_err().code,"TASK_REASSIGNED");
                let refs:Vec<Value>=serde_json::from_str(&r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().unwrap()).unwrap();
                assert!(refs[0]["recovery"].is_null());
                continue;
            }
            r.resume(&s.id,Some("One explicit safe recovery before ordinary reclaim")).unwrap();
            let refs:Vec<Value>=serde_json::from_str(&r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().unwrap()).unwrap();
            assert_eq!(refs[0]["recovery"]["delivery"]["native"]["run_id"],native,
                "routine={routine}: same-epoch bound ownerless continuation must adopt before reclaim");
            assert!(r.store.task(task).unwrap().owner_session.is_none());
            if drift!="none" {
                let other=r.store.create_session(NewSession{name:"Different actual owner".into(),
                    workspace:dir.path().to_string_lossy().into(),origin:"launched",tool:"copilot".into(),
                    permissions:"guarded".into(),..Default::default()}).unwrap();
                if drift=="before_consume" {
                    r.store.claim_task_for_run(task,&other.id,None).unwrap();
                } else {
                    let store=r.store.clone();let sid=s.id.clone();let foreign=other.id.clone();
                    *r.before_release.lock().unwrap()=Some(Box::new(move |_| {
                        store.unassign_task(task,&sid).unwrap();
                        store.claim_task_for_run(task,&foreign,None).unwrap();
                    }));
                }
                let p=r.store.peek_pending(&s.id).unwrap().unwrap();
                let error=r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap_err();
                assert!(matches!(error.code.as_str(),"TASK_REASSIGNED" | "PENDING_CHANGED" | "APPROVAL_CONTEXT_CHANGED"),
                    "{drift}: {error}");
                assert_eq!(r.store.task(task).unwrap().owner_session.as_deref(),Some(other.id.as_str()));
                assert!(!r.store.runs(&s.id).unwrap().iter().any(|run|run.id!=native && run.activated_at.is_some()));
                assert_ne!(r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().as_deref(),Some("[]"));
                continue;
            }
            let rr=r.clone();let sid=s.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                assert_eq!(rr.store.task(task).unwrap().owner_session.as_deref(),if routine {None}else{Some(sid.as_str())});
                rr.store.finish_run(run,Some(0),"ok",|_,_|"".into()).unwrap();
            }));
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"resume",&p.prompt,false,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            assert_eq!(r.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().as_deref(),Some("[]"));
            r.store.set_pending(&s.id,"answers","Independent post-stop publication",true).unwrap();
            let p=r.store.peek_pending(&s.id).unwrap().unwrap();
            r.launch(&s.id,"answers",&p.prompt,true,Some(&p)).unwrap();wait_native_exit(&r,&s.id);
            r.open_terminal(&s.id).unwrap();wait_native_exit(&r,&s.id);
            if let Some(occurrence)=occurrence {
                assert_eq!(r.store.task(task).unwrap(),before,"ordinary terminal follow-up must not reclaim or reopen");
                assert_eq!(r.store.routine_run(occurrence.id).unwrap().status,"cancelled");
            }
            drop(dir);
        }
    }

    fn native_call(r: &Arc<Runner>, session: &str, run: i64, tool: &str, args: Value) -> Value {
        let app=Arc::new(crate::app::App{store:r.store.clone(),runner:r.clone(),tokens:r.tokens.clone(),port:1,
            operator_token:"x".into(),stream_tickets:Default::default(),closing:tokio::sync::watch::channel(false).1});
        let result=crate::mcp::handle(&app,crate::app::Bound::Native{session:session.into(),run},
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool,"arguments":args}})).unwrap();
        assert_eq!(result["result"]["isError"],false,"{result}");
        serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn stamped_mail(r: &Runner, target: &SessionRow, to: Option<&str>, body: &str) -> i64 {
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        Store::with_mutation_authority(Some(scope),||r.store.send_mail(Some(target.workspace_id),None,to,"Receipt",body)).unwrap()
    }

    #[test]
    fn round5_channel_send_time_recipients_survive_only_unchanged_authority() {
        for transition in ["unchanged","environment","new","rebound","bounded","legacy"] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let mut original=if transition=="rebound" {
                let task=queue_task(&r,dir.path(),"Original channel recipient");
                let owner=queue_bind(&r,&task);
                let p=r.store.peek_pending(&owner.id).unwrap().unwrap();
                let run=r.store.start_run(&owner.id,"start",&p.prompt,"guarded","",Some(&p)).unwrap();
                r.store.activate_run(&owner.id,run,false,||Ok(())).unwrap();
                r.store.complete_task(task.id,Some(&owner.id),"Old work complete").unwrap();
                r.store.tx(|c|Store::accept_task_in(c,&Store::task_in(c,task.id)?,now_ms())).unwrap();
                r.settle_run(&owner.id,run,Some(0),"").unwrap();
                r.store.session(&owner.id).unwrap()
            } else {
                r.store.create_session(NewSession{name:"Channel recipient".into(),workspace:dir.path().to_string_lossy().into(),
                    origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap()
            };
            r.store.take_pending(&original.id).unwrap();
            r.store.db().execute("UPDATE sessions SET env='{\"ROUND5_PRIVATE_ENV\":\"private-recipient-value\"}' WHERE id=?1",[&original.id]).unwrap();
            original=r.store.session(&original.id).unwrap();
            if transition=="bounded" {
                for index in 0..128 {
                    r.store.create_session(NewSession{name:format!("Covered candidate {index}"),workspace:dir.path().to_string_lossy().into(),
                        origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),..Default::default()}).unwrap();
                }
            }
            let stamped=stamped_mail(&r,&original,None,"SEND_TIME_CHANNEL_PAYLOAD");
            let receipt=r.store.meta(&format!("input-authority:mail:{stamped}")).unwrap().unwrap();
            assert!(receipt.len()<=32_768);
            assert!(!receipt.contains("ROUND5_PRIVATE_ENV") && !receipt.contains("private-recipient-value"));
            if transition=="legacy" {
                r.store.db().execute("UPDATE meta SET value=json_remove(value,'$.recipients') WHERE key=?1",
                    [format!("input-authority:mail:{stamped}")]).unwrap();
            }
            let ordinary=r.store.send_mail(Some(original.workspace_id),None,None,"Ordinary","ORDINARY_CHANNEL_CONTROL").unwrap();
            if transition=="rebound" {
                r.store.update_agent("writer",&json!({"permissions":"autopilot"}),"operator").unwrap();
                let task=r.store.create_tasks(vec![NewTask{workspace:dir.path().to_string_lossy().into(),
                    title:"Stronger assignment".into(),agent_id:Some("writer".into()),
                    auto:true,priority:"p2".into(),created_by:"operator".into(),..Default::default()}]).unwrap().remove(0);
                let rebound=queue_bind(&r,&task);
                assert_eq!(rebound.id,original.id);
                assert_eq!(rebound.permissions,"autopilot");
                original=rebound;
            } else if transition=="new" {
                original=r.store.create_session(NewSession{name:"Not covered at send time".into(),workspace:dir.path().to_string_lossy().into(),
                    origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            } else if transition=="environment" {
                r.store.db().execute("UPDATE sessions SET env='{\"ROUND5_PRIVATE_ENV\":\"new\"}' WHERE id=?1",[&original.id]).unwrap();
            }
            let rr=r.clone();let sid=original.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                let state=native_call(&rr,&sid,run,"state",json!({}));
                assert_eq!(state.to_string().contains("SEND_TIME_CHANNEL_PAYLOAD"),transition=="unchanged","{transition}");
                let messages=native_call(&rr,&sid,run,"messages",json!({}));
                assert!(!messages.to_string().contains("SEND_TIME_CHANNEL_PAYLOAD") || transition=="unchanged");
                assert!(state.to_string().contains("ORDINARY_CHANNEL_CONTROL"));
                assert!(rr.store.project_mail(original.workspace_id,true,100).unwrap().iter().any(|m|m["id"]==stamped));
                assert!(rr.store.db().query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1)",[ordinary],|row|row.get::<_,bool>(0)).unwrap());
            }));
            let pending=r.store.peek_pending(&original.id).unwrap();
            r.launch(&original.id,"resume","Read channel",false,pending.as_ref()).unwrap();
            r.shutdown();
        }
    }

    #[test]
    fn round5_profile_assembly_aba_uses_one_immutable_launch_input() {
        for aba in [false,true] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            r.store.update_agent("writer",&json!({"mcp_off":["must-stay-disabled"]}),"operator").unwrap();
            let s=r.store.create_session(NewSession{name:"Assembly ABA".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            let store=r.store.clone();
            *r.during_profile.lock().unwrap()=Some(Box::new(move || {
                if aba {store.update_agent("writer",&json!({"mcp_off":[]}),"operator").unwrap();}
            }));
            let store=r.store.clone();
            *r.before_release.lock().unwrap()=Some(Box::new(move |cmd| {
                if aba {store.update_agent("writer",&json!({"mcp_off":["must-stay-disabled"]}),"operator").unwrap();}
                let args=cmd.get_args().map(|a|a.to_string_lossy().into_owned()).collect::<Vec<_>>();
                assert!(args.windows(2).any(|w|w==["--disable-mcp-server","must-stay-disabled"]),
                    "ABA during actual assembly must not broaden the prepared command under its old label");
            }));
            r.launch(&s.id,"start","Immutable profile",false,None).unwrap();
            r.shutdown();
        }
    }

    #[test]
    fn round5_actual_launch_directory_accounting_preserves_mail_and_fences_changes() {
        for (limit,change,deliver) in [(None,"none",true),(Some(3),"none",true),(Some(1),"none",false),
            (None,"expiry",false),(Some(3),"revoke",false)] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let external=dir.path().join("directory-grant");
            std::fs::create_dir(&external).unwrap();
            let s=r.store.create_session(NewSession{name:"Grant recipient".into(),workspace:dir.path().to_string_lossy().into(),
                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            let approval=r.store.request_approval(NewApproval{scope_kind:"dir_access".into(),target:external.to_string_lossy().into(),
                session_id:Some(s.id.clone()),task_id:None,workspace_id:Some(s.workspace_id),agent_id:Some("writer".into()),
                reason:"Actual launch grant".into(),minutes:None}).unwrap();
            r.store.decide_approval(&approval.id,&approval.decision_id,ApprovalDecision::Approve{
                expires_at:None,max_uses:limit,add_to_project_dirs:false},now_ms()).unwrap();
            r.store.take_pending(&s.id).unwrap();
            let mail=stamped_mail(&r,&s,Some(&s.id),"PRE_LAUNCH_GRANT_MAIL");
            let rr=r.clone();let sid=s.id.clone();let aid=approval.id.clone();
            *r.after_release.lock().unwrap()=Some(Box::new(move |run| {
                assert_eq!(rr.store.approval(&aid).unwrap().uses,1);
                if change=="expiry" {
                    rr.store.db().execute("UPDATE approvals SET expires_at=1 WHERE id=?1",[&aid]).unwrap();
                } else if change=="revoke" {
                    let a=rr.store.approval(&aid).unwrap();
                    rr.store.decide_approval(&a.id,&a.decision_id,ApprovalDecision::Revoke,now_ms()).unwrap();
                }
                let state=native_call(&rr,&sid,run,"state",json!({}));
                assert_eq!(state.to_string().contains("PRE_LAUNCH_GRANT_MAIL"),deliver,"{limit:?}/{change}");
                let messages=native_call(&rr,&sid,run,"messages",json!({}));
                assert!(!messages.to_string().contains("PRE_LAUNCH_GRANT_MAIL") || deliver);
                assert_eq!(rr.store.db().query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1)",[mail],|row|row.get::<_,bool>(0)).unwrap(),deliver);
            }));
            r.launch(&s.id,"start","Use grant",false,None).unwrap();
            r.shutdown();
            if limit==Some(1) || change!="none" {
                let next=r.store.effective_grants_for_run(&s.id,None,s.workspace_id,Some("writer"),now_ms()).unwrap();
                assert!(next.allowed_dirs.is_empty(),"exhaustion/expiry/revocation must fence future launches");
                let until=std::time::Instant::now()+Duration::from_secs(5);
                while r.is_running(&s.id) && std::time::Instant::now()<until {std::thread::sleep(Duration::from_millis(5));}
                assert!(!r.is_running(&s.id));
                r.store.queue_operator_resume(&s.id,"New run without expired/exhausted grant","New run without grant").unwrap();
                *r.before_release.lock().unwrap()=Some(Box::new(|cmd| {
                    assert!(!cmd.get_args().any(|arg|arg=="--add-dir"),"future actual command must omit unavailable grants");
                }));
                let pending=r.store.peek_pending(&s.id).unwrap().unwrap();
                r.launch(&s.id,"resume",&pending.prompt,false,Some(&pending)).unwrap();
                r.shutdown();
            }
        }
    }

    #[test]
    fn round5_publication_conflict_is_a_durable_unreleased_hold_with_safe_recovery() {
        let (r,dir)=queue_fixture();
        r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
        let task=queue_task(&r,dir.path(),"Held mission");
        let s=queue_bind(&r,&task);
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        Store::with_mutation_authority(Some(scope),||r.store.queue_operator_message(&s.id,
            "STAMPED_UNTRUSTED_PENDING",true,|m|m.join("\n"))).unwrap();
        r.store.set_pending(&s.id,"resume","Separately authorized publishing",true).unwrap();
        r.tick().unwrap();
        r.tick().unwrap();
        let count=r.store.db().query_row("SELECT COUNT(*) FROM runs WHERE session_id=?1",[&s.id],|row|row.get::<_,i64>(0)).unwrap();
        assert_eq!(count,1,"hold must stop repeated spawn/reject cycles");
        let run=r.store.runs(&s.id).unwrap().remove(0);
        assert!(run.activated_at.is_none());
        assert_eq!(run.outcome.as_deref(),Some("held"));
        assert_eq!(r.store.session(&s.id).unwrap().waiting.as_deref(),Some("approval_context"));
        assert_eq!(r.store.task(task.id).unwrap().status,"active");
        let reopened=Store::open(&r.store.root).unwrap();
        reopened.recover_interrupted().unwrap();
        let restarted=Runner::new(reopened,Arc::new(Tokens::default()),1);
        restarted.tick().unwrap();restarted.tick().unwrap();
        assert_eq!(restarted.store.runs(&s.id).unwrap().len(),1);
        assert!(restarted.store.task_recovery_receipts(task.id).unwrap().is_empty());
        restarted.store.queue_operator_resume(&s.id,"Generic resume","").unwrap();
        restarted.tick().unwrap();
        assert_eq!(restarted.store.runs(&s.id).unwrap().len(),1,"empty acknowledgment cannot bypass hold");
        assert_eq!(restarted.store.session(&s.id).unwrap().waiting.as_deref(),Some("approval_context"));
        restarted.store.queue_operator_resume(&s.id,"Recover without publishing","Recover without publishing").unwrap();
        let pending=restarted.store.peek_pending(&s.id).unwrap().unwrap();
        assert!(pending.prompt.contains("STAMPED_UNTRUSTED_PENDING"));
        assert!(!pending.publish,"recovery must resolve conflict by removing publication, not its stamp");
        assert!(restarted.store.meta(&format!("pending-inputs:{}",s.id)).unwrap().is_some());
        restarted.launch(&s.id,"resume",&pending.prompt,false,Some(&pending)).unwrap();
        restarted.shutdown();
    }

    #[test]
    fn round5_quarantined_history_allows_real_routine_and_workflow_settlement() {
        for kind in ["routine","workflow"] {
            let (r,dir)=queue_fixture();
            let (definition,old_task)=if kind=="routine" {
                let routine=r.store.create_routine(&json!({"name":"Lifecycle","workspace":dir.path(),"agent":"writer",
                    "mission":{"title":"Occurrence","brief":"Do work","done_when":"Reported"},"conversation":"continue",
                    "repeat":{"kind":"interval","every_minutes":60}}),now_ms(),&crate::clock::local::OsLocalZone).unwrap();
                let occurrence=r.store.run_routine_now(&routine.id,1,"first",now_ms()).unwrap();
                (routine.id,occurrence.task_id)
            } else {
                let workflow=r.store.create_workflow(&json!({"name":"Lifecycle","definition":{"steps":[
                    {"key":"work","kind":"mission","agent":"writer","title":"Work","brief":"Do work","done_when":"Reported"}
                ]}}),now_ms()).unwrap();
                let run=r.store.start_workflow_run(&workflow.id,dir.path().to_str().unwrap(),&json!({}),"first",now_ms()).unwrap();
                let task=r.store.workflow_run(&run.id).unwrap()["steps"][0]["task_id"].as_i64().unwrap();
                (workflow.id,task)
            };
            let owner=queue_bind(&r,&r.store.task(old_task).unwrap());
            let p=r.store.peek_pending(&owner.id).unwrap().unwrap();
            let old_run=r.store.start_run(&owner.id,"start",&p.prompt,"guarded","",Some(&p)).unwrap();
            r.store.activate_run(&owner.id,old_run,false,||Ok(())).unwrap();
            let old_direct=stamped_mail(&r,&owner,Some(&owner.id),"HISTORICAL_DIRECT");
            let old_mission=stamped_mail(&r,&owner,Some(&code(old_task)),"HISTORICAL_MISSION");
            r.store.complete_task_with_outcome(old_task,Some(&owner.id),"Accepted old work",
                if kind=="workflow" {ReportOutcome::Partial} else {ReportOutcome::Completed}).unwrap();
            if kind=="workflow" {
                r.settle_run(&owner.id,old_run,Some(0),"").unwrap();
                let card = r.store.desk().unwrap()["needs_you"].as_array().unwrap().iter()
                    .find(|card|card["kind"]=="review" && card["task_id"]==old_task).unwrap().clone();
                r.close_task_with_review(old_task,"accept",card["review_identity"].as_str()).unwrap();
                r.store.advance_workflow_runs(now_ms()).unwrap();
            } else {
                r.store.task_action(old_task,"accept").unwrap();
                r.settle_run(&owner.id,old_run,Some(0),"").unwrap();
            }
            let (container,task)=if kind=="routine" {
                let occurrence=r.store.run_routine_now(&definition,1,"second",now_ms()).unwrap();
                (occurrence.id.to_string(),occurrence.task_id)
            } else {
                let run=r.store.start_workflow_run(&definition,dir.path().to_str().unwrap(),&json!({}),"second",now_ms()).unwrap();
                let task=r.store.workflow_run(&run.id).unwrap()["steps"][0]["task_id"].as_i64().unwrap();
                (run.id,task)
            };
            let next=queue_bind(&r,&r.store.task(task).unwrap());
            assert_eq!(next.id,owner.id,"exercise actual {kind} conversation reuse");
            let p=r.store.peek_pending(&next.id).unwrap().unwrap();
            let run=r.store.start_run(&next.id,"start",&p.prompt,"guarded","",Some(&p)).unwrap();
            r.store.activate_run(&next.id,run,false,||Ok(())).unwrap();
            r.settle_run(&next.id,run,Some(0),"").unwrap();
            assert_eq!(r.store.peek_pending(&next.id).unwrap().unwrap().kind,"nudge");
            let p=r.store.peek_pending(&next.id).unwrap().unwrap();
            let report=r.store.start_run(&next.id,"resume",&p.prompt,"guarded","",Some(&p)).unwrap();
            r.store.activate_run(&next.id,report,false,||Ok(())).unwrap();
            let valid=r.store.send_mail(Some(next.workspace_id),None,Some(&next.id),"Current","VALID_CURRENT_MAIL").unwrap();
            let messages=native_call(&r,&next.id,report,"messages",json!({}));
            assert!(messages.to_string().contains("VALID_CURRENT_MAIL"));
            assert!(!messages.to_string().contains("HISTORICAL_"));
            native_call(&r,&next.id,report,"report",json!({"mission":task,"result":"Current work complete"}));
            r.settle_run(&next.id,report,Some(0),"").unwrap();
            for mail in [old_direct,old_mission] {
                assert!(r.store.meta(&format!("input-quarantine:mail:{mail}")).unwrap().is_some());
                assert!(!r.store.db().query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1)",[mail],|r|r.get::<_,bool>(0)).unwrap());
            }
            assert!(r.store.session_mail(&next.id,100).unwrap().iter().any(|m|m["id"]==old_direct));
            assert!(r.store.db().query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1)",[valid],|r|r.get::<_,bool>(0)).unwrap());
            // Both ordinary direct and mission-addressed unread work must still block settlement.
            for to in [next.id.clone(),code(task)] {
                let ordinary=r.store.send_mail(Some(next.workspace_id),None,Some(&to),"Ordinary","UNREAD_CONTROL").unwrap();
                r.store.reconcile_routines(now_ms()).unwrap();
                r.store.advance_workflow_runs(now_ms()).unwrap();
                if kind=="routine" {
                    assert_eq!(r.store.routine_run(container.parse().unwrap()).unwrap().status,"open");
                } else {
                    assert_eq!(r.store.workflow_run(&container).unwrap()["status"],"running");
                }
                assert!(r.store.queue_mail_wake(&next.id).unwrap());
                let p=r.store.peek_pending(&next.id).unwrap().unwrap();
                let delivery=r.store.start_run(&next.id,"resume",&p.prompt,"guarded","",Some(&p)).unwrap();
                r.store.activate_run(&next.id,delivery,false,||Ok(())).unwrap();
                assert!(native_call(&r,&next.id,delivery,"messages",json!({})).to_string().contains("UNREAD_CONTROL"));
                r.settle_run(&next.id,delivery,Some(0),"").unwrap();
                assert!(r.store.db().query_row("SELECT EXISTS(SELECT 1 FROM mail_reads WHERE mail_id=?1)",[ordinary],|r|r.get::<_,bool>(0)).unwrap());
            }
            r.store.reconcile_routines(now_ms()).unwrap();
            r.store.advance_workflow_runs(now_ms()).unwrap();
            if kind=="routine" {
                assert_eq!(r.store.routine_run(container.parse().unwrap()).unwrap().status,"succeeded");
            } else {
                assert_eq!(r.store.workflow_run(&container).unwrap()["status"],"completed");
            }
        }
    }

    #[test]
    fn round4_actual_prepared_profile_cannot_be_relabeled_at_release() {
        for drift in ["profile","mcp_file","instructions","environment","permissions","none"] {
        for (permissions, publish) in [("guarded",false),("guarded",true),("autopilot",false),("read-only",true)] {
            let (r,dir)=queue_fixture();
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            r.store.update_agent("writer",&json!({"permissions":"autopilot","mcp_off":[],"addons":["engineering"]}),"operator").unwrap();
            let target=r.store.create_session(NewSession{name:"Prepared authority".into(),
                workspace:dir.path().to_string_lossy().into(),origin:"launched",tool:"copilot".into(),
                permissions:permissions.into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
            r.store.take_pending(&target.id).unwrap();
            let store=r.store.clone();
            let sid=target.id.clone();
            *r.before_release.lock().unwrap()=Some(Box::new(move |cmd| {
                let args=cmd.get_args().map(|s|s.to_string_lossy().into_owned()).collect::<Vec<_>>();
                assert!(args.contains(&"--additional-mcp-config".into()));
                assert!(args.contains(&if permissions=="autopilot" {"--allow-all".into()}else{"--allow-all-tools".into()}));
                assert_eq!(args.contains(&"shell(git push)".into()),permissions!="autopilot" && !publish);
                assert!(cmd.get_envs().any(|(key,_)|key=="COPILOT_CUSTOM_INSTRUCTIONS_DIRS"));
                match drift {
                    "profile"=>{store.update_agent("writer",&json!({"permissions":"read-only","mcp_off":["restricted-before-release"]}),"operator").unwrap();},
                    "mcp_file"=>{
                        let cfg=args[args.iter().position(|v|v=="--additional-mcp-config").unwrap()+1].trim_start_matches('@');
                        std::fs::write(cfg,"{\"mcpServers\":{}}").unwrap();
                    },
                    "instructions"=>{std::fs::write(command_instructions(cmd),"Restricted profile").unwrap();},
                    "environment"=>{store.db().execute("UPDATE sessions SET env='{\"ROUND4_ENV\":\"restricted\"}' WHERE id=?1",[&sid]).unwrap();},
                    "permissions"=>{store.db().execute("UPDATE sessions SET permissions='read-only' WHERE id=?1",[&sid]).unwrap();},
                    _=>{},
                }
            }));
            let result=r.launch(&target.id,"start","Never release stale prepared authority",publish,None);
            r.shutdown();
            if drift=="none" || (drift=="permissions" && permissions=="read-only") {
                result.unwrap();
                let receipt:Value=serde_json::from_str(&r.store.db().query_row(
                    "SELECT value FROM meta WHERE key LIKE 'native-input-authority:%'",[],|row|row.get::<_,String>(0)).unwrap()).unwrap();
                assert_eq!(receipt["allow_publish"],publish);
                assert_eq!(receipt["permissions"],if publish && permissions!="autopilot" {format!("{permissions}+publish")}else{permissions.into()});
                assert_eq!(receipt["delivery"],!publish);
                assert_eq!(receipt["command_sha256"].as_str().unwrap().len(),64);
                continue;
            }
            assert_eq!(result.unwrap_err().code,"APPROVAL_CONTEXT_CHANGED",
                "actual prepared {permissions}/allow_publish={publish} must not acquire a later DB label");
            assert_eq!(r.store.db().query_row("SELECT COUNT(*) FROM runs WHERE session_id=?1 AND activated_at IS NOT NULL",
                [&target.id],|row|row.get::<_,i64>(0)).unwrap(),0);
        }
        }
    }

    #[test]
    fn agency_run_disables_the_legacy_krino_server() {
        for tool in ["copilot", "agency"] {
            let (r, dir) = queue_fixture();
            let exe = std::env::current_exe().unwrap();
            r.store.update_settings(&json!({"copilot_path": exe, "agency_path": exe})).unwrap();
            let target = r.store.create_session(NewSession { name: "Legacy server".into(),
                workspace: dir.path().to_string_lossy().into(), origin: "launched", tool: tool.into(),
                permissions: "guarded".into(), agent_id: Some("writer".into()), ..Default::default() }).unwrap();
            r.store.take_pending(&target.id).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let capture = seen.clone();
            *r.before_release.lock().unwrap() = Some(Box::new(move |cmd| {
                *capture.lock().unwrap() = cmd.get_args().map(|s| s.to_string_lossy().into_owned()).collect();
            }));
            let result = r.launch(&target.id, "start", "Disable the legacy server", false, None);
            r.shutdown();
            result.unwrap();
            let args = seen.lock().unwrap().clone();
            assert!(args.contains(&"--additional-mcp-config".to_string()),
                "{tool} run lost its MCP config: {args:?}");
            assert_eq!(args.windows(2).any(|w| w == ["--disable-mcp-server", "krino"]), tool == "agency",
                "{tool} run should disable the legacy krino server only under Agency: {args:?}");
        }
    }

    #[test]
    fn round4_stamped_pending_input_cannot_inherit_per_run_publication() {
        let (r,dir)=queue_fixture();
        r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
        let target=r.store.create_session(NewSession{name:"Per-run authority".into(),
            workspace:dir.path().to_string_lossy().into(),origin:"launched",tool:"copilot".into(),
            permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
        r.store.take_pending(&target.id).unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        Store::with_mutation_authority(Some(scope),||r.store.queue_operator_message(&target.id,
            "STAMPED_PENDING_INPUT",true,|m|m.join("\n"))).unwrap();
        r.store.set_pending(&target.id,"resume","Separately authorized run-wide publishing",true).unwrap();
        let pending=r.store.peek_pending(&target.id).unwrap().unwrap();
        assert!(pending.publish && pending.prompt.contains("STAMPED_PENDING_INPUT"));
        let result=r.launch(&target.id,"resume",&pending.prompt,false,Some(&pending));
        r.shutdown();
        assert_eq!(result.unwrap_err().code,"APPROVAL_CONTEXT_CHANGED",
            "a live-tool filter alone cannot protect already materialized prompt text");
    }

    #[test]
    fn round4_stale_assignment_mail_does_not_poison_later_clean_exit_wake() {
        for historical in ["reassigned_mission","closed_mission","old_direct"] {
        let (r,dir)=queue_fixture();
        let task=queue_task(&r,dir.path(),"Former assignment");
        let target=queue_bind(&r,&task);
        let pending=r.store.peek_pending(&target.id).unwrap().unwrap();
        let run=r.store.start_run(&target.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&target.id,run,false,||Ok(())).unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        let destination=if historical=="old_direct" {target.id.clone()}else{task.code()};
        let old=Store::with_mutation_authority(Some(scope),||r.store.send_mail(Some(target.workspace_id),None,
            Some(&destination),"Historical receipt","OLD_ASSIGNMENT_PRIVATE_TEXT")).unwrap();
        if historical=="old_direct" {
            let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
            Store::with_mutation_authority(Some(scope),|| {
                for _ in 0..105 {
                    r.store.send_mail(Some(target.workspace_id),None,Some(&destination),"Historical backlog","OLD_BACKLOG")?;
                }
                Ok(())
            }).unwrap();
        }
        if historical=="reassigned_mission" {
            r.store.reassign_task(task.id,"writer",None,"operator",|_|SessionClose::Keep).unwrap();
        } else {
            r.store.complete_task(task.id,Some(&target.id),"Complete old assignment").unwrap();
            r.store.tx(|c|Store::accept_task_in(c,&Store::task_in(c,task.id)?,now_ms())).unwrap();
        }
        r.settle_run(&target.id,run,Some(0),"").unwrap();
        let next_task=if historical=="reassigned_mission" {r.store.task(task.id).unwrap()}
            else {queue_task(&r,dir.path(),"New standing assignment")};
        let next=queue_bind(&r,&next_task);
        let pending=r.store.peek_pending(&next.id).unwrap().unwrap();
        let fresh=r.store.start_run(&next.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&next.id,fresh,false,||Ok(())).unwrap();
        r.settle_run(&next.id,fresh,Some(0),"").unwrap();
        assert_eq!(r.store.peek_pending(&next.id).unwrap().map(|p|p.kind),Some("nudge".into()),
            "quarantined history cannot suppress a clean-exit nudge");
        r.store.take_pending(&next.id).unwrap();
        let valid=r.store.send_mail(Some(next.workspace_id),None,Some(&next.id),"Current","VALID_ORDINARY_TEXT").unwrap();
        assert!(r.store.queue_mail_wake(&next.id).unwrap(),"one historical row cannot park a new assignment");
        let pending=r.store.peek_pending(&next.id).unwrap().unwrap();
        let delivery=r.store.start_run(&next.id,"resume",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&next.id,delivery,false,||Ok(())).unwrap();
        let app=Arc::new(crate::app::App{store:r.store.clone(),runner:r.clone(),tokens:r.tokens.clone(),port:1,
            operator_token:"x".into(),stream_tickets:Default::default(),closing:tokio::sync::watch::channel(false).1});
        let result=crate::mcp::handle(&app,crate::app::Bound::Native{session:next.id.clone(),run:delivery},
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"messages","arguments":{}}})).unwrap();
        assert_eq!(result["result"]["isError"],false);
        let body:Value=serde_json::from_str(result["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let mail=body["messages"].as_array().unwrap();
        assert_eq!(mail.iter().map(|m|m["id"].as_i64().unwrap()).collect::<Vec<_>>(),[valid]);
        assert!(r.store.session_mail(&next.id,500).unwrap().iter().any(|m|m["id"]==old));
        assert_eq!(r.store.db().query_row("SELECT COUNT(*) FROM mail_reads WHERE mail_id=?1",[old],|row|row.get::<_,i64>(0)).unwrap(),0);
        assert!(r.store.meta(&format!("input-quarantine:mail:{old}")).unwrap().is_some());
        native_call(&r,&next.id,delivery,"report",json!({"mission":next_task.id,"result":"Current work complete"}));
        r.settle_run(&next.id,delivery,Some(0),"").unwrap();
        assert!(!r.store.tx(|c|Store::has_task_tree_direct_mail_in(c,next_task.id)).unwrap(),
            "quarantined history is not unfinished mission work");
        }
    }

    #[test]
    fn m5_script_queued_behind_native_slot_cannot_launch_after_definition_edit() {
        let (r,dir) = queue_fixture();
        r.store.update_settings(&json!({"max_agents":1})).unwrap();
        r.reserve("occupied", false).unwrap();
        let wf = r.store.create_workflow(&health_blueprint().unwrap(),1).unwrap();
        let workspace = dir.path().to_str().unwrap();
        let run = r.store.start_workflow_run_checked(&wf.id,workspace,&json!({}),"queued",1,|_,row|
            Ok(Some(json!({"workspace":workspace,"revision":row.revision,"definition":row.definition})))).unwrap();
        r.tick().unwrap();
        assert_eq!(r.store.script_attempts(true).unwrap().len(),1);
        r.store.patch_workflow(&wf.id,1,&json!({"name":"Edited"}),2).unwrap();
        r.release("occupied",0);
        r.tick().unwrap();
        assert_eq!(r.store.workflow_run(&run.id).unwrap()["status"],"failed");
    }

    #[test]
    fn m5_script_uncertain_cleanup_fences_dispatch_until_confirmed() {
        use std::sync::atomic::Ordering;
        let (r,dir) = queue_fixture();
        r.store.update_settings(&json!({"max_agents":1})).unwrap();
        let workspace = dir.path().to_str().unwrap();
        let wf = r.store.create_workflow(&json!({"name":"Cleanup check","definition":{"steps":[
            {"kind":"script","key":"inspect","command":std::env::current_exe().unwrap(),"args":["--list"]},
            {"kind":"gate","key":"review","depends_on":["inspect"],"prompt":"Review","send_back_targets":[]},
            {"kind":"gate","key":"prepare","prompt":"Prepare?","send_back_targets":[]},
            {"kind":"gate","key":"control","depends_on":["prepare"],"prompt":"Continue?","send_back_targets":["prepare"]}
        ]}}),1).unwrap();
        let start = |request| r.store.start_workflow_run_checked(&wf.id,workspace,&json!({}),request,1,|_,row|
            Ok(Some(json!({"workspace":workspace,"revision":row.revision,"definition":row.definition})))).unwrap().id;
        let first = start("first");
        let second = start("second");
        let step = |run: &str, key: &str| r.store.workflow_run(run).unwrap()["steps"].as_array().unwrap()
            .iter().find(|s| s["step_key"] == key).unwrap().clone();
        let prepare = step(&first,"prepare");
        r.store.decide_workflow_gate(&first,"prepare",prepare["decision_id"].as_str().unwrap(),
            GateAction::Approve {route:None,note:None},now_ms()).unwrap();
        r.script_probe_failures.store(usize::MAX,Ordering::Release);
        // Always allow the worker to finish if an assertion fails.
        struct Reset<'a>(&'a std::sync::atomic::AtomicUsize);
        impl Drop for Reset<'_> { fn drop(&mut self) { self.0.store(0,Ordering::Release); } }
        let _reset = Reset(&r.script_probe_failures);
        r.tick().unwrap();
        let until = std::time::Instant::now() + Duration::from_secs(5);
        while r.script_probe_failures.load(Ordering::Acquire) > usize::MAX-2 && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(step(&first,"inspect")["status"],"waiting_for_cleanup");
        assert!(r.script_probe_failures.load(Ordering::Acquire) <= usize::MAX-2);
        assert!(step(&first,"inspect")["script_receipt"].is_null());
        r.tick().unwrap();
        assert_eq!(r.busy(),1);
        assert_eq!(step(&second,"inspect")["status"],"ready");
        assert_eq!(step(&first,"review")["status"],"waiting");
        let control = step(&first,"control");
        for action in [GateAction::Approve {route:None,note:None},GateAction::SendBack {target_step:"prepare".into(),note:None,override_attempt_limit:false}] {
            assert_eq!(r.store.decide_workflow_gate(&first,"control",control["decision_id"].as_str().unwrap(),
                action,now_ms()).unwrap_err().code,"SCRIPT_CLEANUP_PENDING");
        }
        r.script_probe_failures.store(0,Ordering::Release);
        let until = std::time::Instant::now() + Duration::from_secs(10);
        while step(&second,"review")["status"] != "gate" && std::time::Instant::now() < until {
            r.tick().unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        for run in [&first,&second] {
            assert_eq!(step(run,"inspect")["script_receipt"]["exit_code"],0);
            assert_eq!(step(run,"review")["status"],"gate");
        }
        assert_eq!(r.busy(),0);
    }

    #[cfg(windows)]
    #[derive(Default)]
    pub(super) struct FixtureJobs(pub(super) Mutex<Vec<Arc<process::Job>>>);

    #[cfg(windows)]
    impl Drop for FixtureJobs {
        fn drop(&mut self) {
            for job in self.0.get_mut().unwrap_or_else(|e| e.into_inner()) { job.terminate(); }
        }
    }

    struct FixtureDir {
        #[cfg(windows)]
        jobs: Arc<FixtureJobs>,
        dir: tempfile::TempDir,
    }

    impl FixtureDir {
        fn path(&self) -> &std::path::Path { self.dir.path() }

        fn runner(&self, store: Db) -> Arc<Runner> {
            let runner = Runner::new(store, Arc::new(Tokens::default()), 1);
            #[cfg(windows)]
            let runner = {
                let mut runner = runner;
                Arc::get_mut(&mut runner).unwrap().fixture_jobs = Some(Arc::downgrade(&self.jobs));
                runner
            };
            runner
        }
    }

    fn queue_fixture() -> (Arc<Runner>, FixtureDir) {
        let (store, dir) = crate::store::test_store();
        store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        store.update_agent("writer", &json!({"mode":"standing"}), "operator").unwrap();
        let dir = FixtureDir { dir, #[cfg(windows)] jobs: Default::default() };
        (dir.runner(store), dir)
    }

    #[cfg(windows)]
    #[test]
    fn quiet_fixture_unwind_ends_owned_interactive_tree() {
        use std::{panic::{catch_unwind, AssertUnwindSafe}, time::Instant};
        struct Fallback(Arc<process::Job>);
        impl Drop for Fallback {
            fn drop(&mut self) { self.0.terminate(); }
        }

        let (r, dir) = queue_fixture();
        let script = dir.path().join("held.cmd");
        std::fs::write(&script, "@echo off\r\npowershell.exe -NoProfile -NonInteractive -Command \"[IO.File]::WriteAllText('descendant.pid', [string]$PID); Start-Sleep -Seconds 30\"\r\n").unwrap();
        r.store.update_settings(&json!({"copilot_path":script})).unwrap();
        let session = launched(&r.store, dir.path(), None);
        r.open_terminal(&session.id).unwrap();
        let fallback = Fallback(r.procs.lock().unwrap()[&session.id].job.clone().unwrap());
        let marker = dir.path().join("descendant.pid");
        let until = Instant::now() + Duration::from_secs(10);
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&marker).ok().and_then(|v| v.parse::<u32>().ok()) { break pid; }
            assert!(Instant::now() < until, "held descendant did not start");
            std::thread::sleep(Duration::from_millis(10));
        };
        r.shutdown();
        assert!(fallback.0.active().unwrap(), "ordinary shutdown must preserve interactive jobs");
        let failure = catch_unwind(AssertUnwindSafe(move || {
            let _fixture = (r, dir);
            panic!("controlled fixture failure");
        })).unwrap_err();
        assert_eq!(failure.downcast_ref::<&str>(), Some(&"controlled fixture failure"));
        let until = Instant::now() + Duration::from_secs(2);
        while fallback.0.active().unwrap() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        let active = fallback.0.active().unwrap();
        eprintln!("fixture descendant pid={pid}, pinned job active after unwind={active}");
        assert!(!active, "fixture left its interactive job active");
    }

    #[test]
    fn m5_workflow_handoff_starts_with_all_bound_refs_available() {
        let mut boundary = Command::new("fixture.exe");
        boundary.args(["-p", &"\u{1f4cb}".repeat(16_370)]);
        assert!(harness::workflow_command_representable(&boundary));
        boundary.args(["--label", r#"quoted "folder\""#]);
        assert!(!harness::workflow_command_representable(&boundary));
        let (r,dir) = queue_fixture();
        r.store.update_agent("writer",&json!({"mode":"fresh"}),"operator").unwrap();
        r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
        let def = r.store.create_workflow(&json!({"name":"Handoff","definition":{"steps":[
            {"kind":"mission","key":"source","agent":"writer","brief":"Source","title":"Source","done_when":"Reported"},
            {"kind":"mission","key":"review","agent":"writer","brief":"Review","title":"Review","done_when":"Read","depends_on":["source"]}
        ]}}),0).unwrap();
        for count in [1,50] {
            let run = r.store.start_workflow_run(&def.id,dir.path().to_str().unwrap(),&json!({}),&count.to_string(),1).unwrap();
            let task = |key:&str| r.store.workflow_run(&run.id).unwrap()["steps"].as_array().unwrap()
                .iter().find(|s|s["step_key"]==key).unwrap()["task_id"].as_i64().unwrap();
            let source = task("source");
            let owner = r.store.bind_queued_task(&r.store.dispatch_candidate(source).unwrap().unwrap(),|_,_|"Source".into()).unwrap();
            let pending = r.store.peek_pending(&owner.id).unwrap().unwrap();
            let native = r.store.start_run(&owner.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
            r.store.activate_run(&owner.id,native,false,||Ok(())).unwrap();
            let marker = if count==1 {"sample \"one\"".into()} else {"a\\\"".repeat(1000)};
            let refs:Vec<_> = (0..count).map(|n|json!({"kind":"branch","label":"fixture","value":format!("{n}:{marker}")})).collect();
            r.store.report_task_with_output(source,Some(&owner.id),"Reported",None,Some(&json!(refs)),None).unwrap();
            r.store.finish_run(native,Some(0),"ok",prompts::nudge).unwrap();
            r.store.advance_workflow_runs(2).unwrap();
            let review = task("review");
            let (prompt,state) = launched_review(&r, review);
            let brief = state["mission"]["brief"].as_str().unwrap();
            for reference in &refs { assert!(brief.contains(reference["value"].as_str().unwrap())); }
            if count==1 {assert!(prompt.contains("0:sample \"one\""));} else {
                assert!(prompt.contains("krino-state") && prompt.contains(&format!("T-{review}")) && prompt.len()<4096);
            }
        }
    }

    fn launched_review(r: &Arc<Runner>, review: i64) -> (String,Value) {
        let candidate = r.store.dispatch_candidate(review).unwrap().unwrap();
        let id = candidate.session_id.clone();
        let sent = Arc::new(Mutex::new(String::new()));
        let capture = sent.clone();
        *r.before_release.lock().unwrap()=Some(Box::new(move |cmd| {
            assert!(cmd.get_args().all(|arg| !arg.as_encoded_bytes().contains(&0)));
            *capture.lock().unwrap()=cmd.get_args().skip_while(|arg|*arg!="-p").nth(1).unwrap().to_string_lossy().into_owned();
        }));
        let state = Arc::new(Mutex::new(None));
        let captured = state.clone();
        let store = r.store.clone();
        let session_id = id.clone();
        *r.after_release.lock().unwrap()=Some(Box::new(move |native| {
            *captured.lock().unwrap()=Some(store.agent_state_for_run(&session_id,Some(native),Some(review)));
        }));
        assert!(r.dispatch_task(candidate).unwrap());
        wait_native_exit(r,&id);
        assert!(r.store.runs(&id).unwrap()[0].activated_at.is_some());
        let state = state.lock().unwrap().take().unwrap().unwrap();
        assert_eq!(state["mission"]["id"],review);
        let prompt = sent.lock().unwrap().clone();
        (prompt,state)
    }

    #[test]
    fn m5_workflow_handoff_preserves_short_verifier_diagnostic() {
        let (r,dir) = queue_fixture();
        let exe = std::env::current_exe().unwrap();
        r.store.update_agent("writer",&json!({"mode":"fresh"}),"operator").unwrap();
        r.store.update_settings(&json!({"copilot_path":exe})).unwrap();
        let def = r.store.create_workflow(&json!({"name":"Diagnostic","definition":{"steps":[
            {"kind":"script","key":"verify","command":exe},
            {"kind":"mission","key":"review","agent":"writer","title":"Review","done_when":"Read",
             "brief":"Inspect {{steps.verify.summary}}","depends_on":["verify"]}
        ]}}),0).unwrap();
        let workspace = dir.path().to_str().unwrap();
        for (request,stdout,direct) in [("wide","O\0K\0",false),("plain","OK",true)] {
            let run = r.store.start_workflow_run_checked(&def.id,workspace,&json!({}),request,10,|_,w|
                Ok(Some(json!({"revision":w.revision,"definition":w.definition,"workspace":workspace})))).unwrap();
            let step = |key:&str| r.store.workflow_run(&run.id).unwrap()["steps"].as_array().unwrap()
                .iter().find(|s|s["step_key"]==key).unwrap().clone();
            let verify = step("verify")["id"].as_i64().unwrap();
            assert!(r.store.claim_script(verify).unwrap());
            r.store.finish_script(verify,&json!({"exit_code":0,"stdout":stdout,"output":null}),stdout,None).unwrap();
            r.store.advance_workflow_runs(20).unwrap();
            let review = step("review")["task_id"].as_i64().unwrap();
            let brief = r.store.task(review).unwrap().brief;
            let framed = format!("[BEGIN UNTRUSTED STEP OUTPUT: verify]\n{stdout}\n[END UNTRUSTED STEP OUTPUT]");
            assert!(brief.contains(&framed));
            // `workflow_command_representable` can only spot the NUL bytes on
            // Windows. On Unix, `Command::get_args()` replaces a NUL-containing
            // arg with the literal placeholder `<string-with-nul>`, so the
            // preflight can never see the byte it guards against and the
            // launcher inlines the framed text instead of falling back to a
            // state file. The representability and fallback assertions are
            // therefore Windows-only; every platform still checks the framed
            // brief above and the launched mission state below.
            #[cfg(windows)]
            {
                let mut probe = Command::new("fixture.exe");
                probe.args(["-p",&brief]);
                assert_eq!(harness::workflow_command_representable(&probe),direct, "in-memory preflight");
                if !direct {
                    let mut other_field = Command::new("fixture.exe");
                    other_field.args(["-p","Read the owned mission","--name",stdout]);
                    assert!(!harness::workflow_command_representable(&other_field));
                }
                let (prompt,state) = launched_review(&r,review);
                assert_eq!(state["mission"]["brief"],brief);
                assert_eq!(prompt.contains(&framed),direct);
                if !direct { assert!(prompt.contains(&format!("krino-state for mission T-{review}"))); }
            }
            #[cfg(not(windows))]
            {
                // The wide case cannot launch here at all: a NUL-containing
                // prompt makes `Command::spawn` fail on Unix ("nul byte found
                // in provided data"), and the representability preflight
                // cannot see the NUL through `get_args()` to route around it,
                // so there is no Linux equivalent of the Windows state-file
                // fallback to exercise. Only the plain case launches.
                if direct {
                    let (prompt, state) = launched_review(&r, review);
                    assert_eq!(state["mission"]["brief"], brief);
                    assert!(prompt.contains(&framed));
                }
            }
        }
    }

    #[test]
    fn closure_operator_message_after_exit_before_slot_opens_survives_accept() {
        let (r,dir) = queue_fixture();
        r.store.update_settings(&json!({"max_agents":1})).unwrap();
        r.store.update_agent("writer",&json!({"mode":"fresh"}),"operator").unwrap();
        let def = r.store.create_workflow(&json!({"name":"Occupied slot","definition":{"steps":[
            {"key":"source","kind":"mission","agent":"writer","title":"Source","brief":"Work","done_when":"Done"},
            {"key":"next","kind":"gate","prompt":"Review","depends_on":["source"],"send_back_targets":[]}
        ]}}),0).unwrap();
        let run = r.store.start_workflow_run(&def.id,dir.path().to_str().unwrap(),&json!({}),"queued",1).unwrap();
        let task = r.store.workflow_run(&run.id).unwrap()["steps"].as_array().unwrap().iter()
            .find(|step|step["step_key"]=="source").unwrap()["task_id"].as_i64().unwrap();
        let candidate = r.store.dispatch_candidate(task).unwrap().unwrap();
        let owner = r.store.bind_queued_task(&candidate,|_,_|"Work".into()).unwrap();
        let pending = r.store.peek_pending(&owner.id).unwrap().unwrap();
        let receipt = r.store.start_run(&owner.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&owner.id,receipt,false,||Ok(())).unwrap();
        r.store.complete_task_with_outcome(task,Some(&owner.id),"Partial",ReportOutcome::Partial).unwrap();
        r.store.finish_run(receipt,Some(0),"ok",|_,_|String::new()).unwrap();
        let occupied = r.store.create_session(NewSession { name:"Other slot".into(),workspace:owner.workspace.clone(),
            origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),..Default::default()
        }).unwrap();
        r.reserve(&occupied.id,false).unwrap();
        assert_eq!(r.procs.lock().unwrap().len(),r.store.settings().unwrap().max_agents as usize);
        assert_eq!(r.message(&owner.id,"Keep these exact queued operator words").unwrap(),"resume");
        let queued = r.store.peek_pending(&owner.id).unwrap().unwrap();
        assert!(queued.prompt.contains("Keep these exact queued operator words"));
        let before = r.store.session(&owner.id).unwrap();
        let review = Store::task_review_in(&r.store.db(),task).unwrap();
        assert_eq!(r.close_task_with_review(task,"accept",review["review_identity"].as_str()).unwrap_err().code,"QUEUE_BUSY");
        assert!(!r.store.task(task).unwrap().reviewed);
        let after = r.store.session(&owner.id).unwrap();
        assert_eq!((after.state,after.pending_prompt),(before.state,before.pending_prompt));
        assert!(!r.stopping.lock().unwrap().contains(&owner.id));
        r.release(&occupied.id,0);
        assert_eq!(r.store.peek_pending(&owner.id).unwrap().unwrap().prompt,queued.prompt);
        r.store.advance_workflow_runs(50).unwrap();
        assert!(!r.store.workflow_run(&run.id).unwrap()["steps"].as_array().unwrap().iter()
            .any(|step|step["step_key"]=="next" && step["status"]=="gate"));
    }

    #[test]
    fn task2_workflow_accept_waits_for_native_reservation_release() {
        for descendant in [false,true] {
            let (r,dir) = queue_fixture();
            r.store.update_agent("writer",&json!({"mode":"fresh"}),"operator").unwrap();
            let def = r.store.create_workflow(&json!({"name":"Accept boundary","definition":{"steps":[
                {"key":"source","kind":"mission","agent":"writer","title":"Source","brief":"Work","done_when":"Done"},
                {"key":"next","kind":"gate","prompt":"Review","send_back_targets":[],"depends_on":["source"]}
            ]}}),0).unwrap();
            let run = r.store.start_workflow_run(&def.id,dir.path().to_str().unwrap(),&json!({}),"accept",1).unwrap();
            let view = r.store.workflow_run(&run.id).unwrap();
            let task = view["steps"].as_array().unwrap().iter().find(|step|step["step_key"]=="source")
                .unwrap()["task_id"].as_i64().unwrap();
            let candidate = r.store.dispatch_candidate(task).unwrap().unwrap();
            let owner = r.store.bind_queued_task(&candidate,|_,_|"Work".into()).unwrap();
            let pending = r.store.peek_pending(&owner.id).unwrap().unwrap();
            let receipt = r.store.start_run(&owner.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
            r.store.activate_run(&owner.id,receipt,false,||Ok(())).unwrap();
            r.store.complete_task_with_outcome(task,Some(&owner.id),"Partial",ReportOutcome::Partial).unwrap();
            r.store.finish_run(receipt,Some(0),"ok",|_,_|String::new()).unwrap();
            let reserved = if descendant {
                r.store.create_session(NewSession {
                    name:"Unstarted native child".into(),workspace:owner.workspace.clone(),origin:"launched",
                    tool:"copilot".into(),permissions:"guarded".into(),parent_id:Some(owner.id.clone()),..Default::default()
                }).unwrap()
            } else { owner.clone() };
            r.reserve(&reserved.id,false).unwrap();
            assert_eq!(r.close_task(task,"accept").unwrap_err().code,"SESSION_WORKING");
            assert!(!r.store.task(task).unwrap().reviewed);
            assert_ne!(r.store.session(&reserved.id).unwrap().state,"stopped");
            assert!(!r.stopping.lock().unwrap().contains(&reserved.id),"refusal cannot queue a stop");
            r.release(&reserved.id,0);
            let review = Store::task_review_in(&r.store.db(),task).unwrap();
            r.close_task_with_review(task,"accept",review["review_identity"].as_str()).unwrap();
            r.store.advance_workflow_runs(50).unwrap();
            assert!(r.store.workflow_run(&run.id).unwrap()["steps"].as_array().unwrap().iter()
                .any(|step|step["step_key"]=="next" && step["status"]=="gate"));
        }
    }

    #[test]
    fn m4_workflow_run_runner_fences_reservations_and_drains_gate_stop() {
        let (r, dir) = queue_fixture();
        r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap();
        r.store.db().execute("UPDATE meta SET value=json_set(value,'$.max_agents',0) WHERE key='settings'", []).unwrap();
        let def = r.store.create_workflow(&json!({"name":"Runtime","definition":{"steps":[
            {"key":"work","kind":"mission","agent":"writer","title":"Work","brief":"Do it","done_when":"Done"},
            {"key":"gate","kind":"gate","prompt":"Review","send_back_targets":["work"],"depends_on":["work"]},
            {"key":"other","kind":"mission","agent":"writer","title":"Other","brief":"Do it","done_when":"Done"}
        ]}}), 0).unwrap();
        let run = r.store.start_workflow_run(&def.id, dir.path().to_str().unwrap(), &json!({}), "req", 1).unwrap();
        let view = r.store.workflow_run(&run.id).unwrap();
        let steps = view["steps"].as_array().unwrap();
        let task = steps.iter().find(|s| s["step_key"] == "work").unwrap()["task_id"].as_i64().unwrap();
        let other = steps.iter().find(|s| s["step_key"] == "other").unwrap()["task_id"].as_i64().unwrap();
        let bind = |task| {
            let candidate = r.store.dispatch_candidate(task).unwrap().unwrap();
            let session = r.store.bind_queued_task(&candidate, |_, _| "Work".into()).unwrap();
            r.reserve(&session.id, false).unwrap();
            let pending = r.store.peek_pending(&session.id).unwrap().unwrap();
            let native = r.store.start_run(&session.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            r.store.activate_run(&session.id, native, false, || Ok(())).unwrap();
            r.procs.lock().unwrap().get_mut(&session.id).unwrap().run_id = native;
            (session, native)
        };
        let (owner, native) = bind(task);
        let (other_owner, other_native) = bind(other);
        let child = r.store.create_session(NewSession {
            name:"Native descendant".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            parent_id:Some(other_owner.id.clone()), ..Default::default()
        }).unwrap();
        r.reserve(&child.id, false).unwrap();
        let child_native = r.store.start_run(&child.id, "start", "Child", "guarded", "", None).unwrap();
        r.store.activate_run(&child.id, child_native, false, || Ok(())).unwrap();
        r.procs.lock().unwrap().get_mut(&child.id).unwrap().run_id = child_native;
        r.store.complete_task(task, Some(&owner.id), "Reported").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        r.tick().unwrap();
        assert!(r.store.desk().unwrap()["needs_you"].as_array().unwrap().iter().all(|c| c["kind"] != "workflow_gate"));
        r.release_after_run(&owner.id, native).unwrap();
        r.tick().unwrap();
        let card = r.store.desk().unwrap()["needs_you"].as_array().unwrap().iter()
            .find(|c| c["kind"] == "workflow_gate").unwrap().clone();
        r.store.decide_workflow_gate(&run.id, "gate", card["decision_id"].as_str().unwrap(),
            GateAction::Stop { note:Some("Stop all".into()) }, 50).unwrap();
        r.tick().unwrap();
        assert_eq!(r.store.workflow_run(&run.id).unwrap()["status"], "cancelled");
        assert_eq!(r.store.task(other).unwrap().status, "cancelled");
        assert_eq!(r.store.session(&other_owner.id).unwrap().state, "stopped");
        assert!(r.stopping.lock().unwrap().contains(&other_owner.id));
        assert_eq!(r.store.session(&child.id).unwrap().state, "stopped");
        assert!(r.stopping.lock().unwrap().contains(&child.id));
        r.settle_run(&child.id, child_native, Some(0), "").unwrap();
        r.release_after_run(&child.id, child_native).unwrap();
        r.settle_run(&other_owner.id, other_native, Some(0), "").unwrap();
        r.release_after_run(&other_owner.id, other_native).unwrap();
        assert_eq!(r.store.workflow_run(&run.id).unwrap()["status"], "cancelled");
    }

    #[test]
    #[cfg(windows)]
    fn m4_workflow_run_materialization_failure_does_not_starve_other_work() {
        let (r, dir) = queue_fixture();
        r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap();
        let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        r.store.update_settings(&json!({"copilot_path":exe,"max_agents":8})).unwrap();
        let mission = |key: &str, agent: &str, deps: &[&str]| json!({
            "key":key,"kind":"mission","agent":agent,"title":key,
            "brief":"Work","done_when":"Verified","depends_on":deps
        });
        let blocked_def = r.store.create_workflow(&json!({"name":"Affected","definition":{"steps":[
            mission("a","writer",&[]), mission("b","analyst",&["a"])
        ]}}), 0).unwrap();
        let other_def = r.store.create_workflow(&json!({"name":"Unaffected","definition":{"steps":[
            mission("a","writer",&[]), mission("b","writer",&["a"])
        ]}}), 0).unwrap();
        let blocked = r.store.start_workflow_run(&blocked_def.id, dir.path().to_str().unwrap(), &json!({}), "req", 1).unwrap();
        let other = r.store.start_workflow_run(&other_def.id, dir.path().to_str().unwrap(), &json!({}), "req", 2).unwrap();
        let step = |run: &str, key: &str| r.store.workflow_run(run).unwrap()["steps"].as_array().unwrap()
            .iter().find(|s| s["step_key"] == key).unwrap().clone();
        let mut completed = vec![];
        for run in [&blocked.id, &other.id] {
            let task = step(run, "a")["task_id"].as_i64().unwrap();
            let candidate = r.store.dispatch_candidate(task).unwrap().unwrap();
            let owner = r.store.bind_queued_task(&candidate, |_, _| "Work".into()).unwrap();
            let pending = r.store.peek_pending(&owner.id).unwrap().unwrap();
            let native = r.store.start_run(&owner.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            r.store.activate_run(&owner.id, native, false, || Ok(())).unwrap();
            r.store.complete_task(task, Some(&owner.id), "Complete").unwrap();
            r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
            completed.push(task);
        }
        r.store.set_agent_archived("analyst", true, "operator").unwrap();
        let ordinary = r.store.create_tasks(vec![NewTask {
            workspace:dir.path().to_str().unwrap().into(), title:"Ordinary dispatch".into(),
            agent_id:Some("writer".into()), auto:true, priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        let tick = r.tick();
        r.shutdown();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let notified = r.store.wake.notified();
                    if r.procs.lock().unwrap().is_empty() { break; }
                    notified.await;
                }
            }).await.unwrap();
        });
        tick.unwrap();
        let affected = r.store.workflow_run(&blocked.id).unwrap();
        assert_eq!(affected["status"], "blocked");
        assert!(affected["error"].as_str().unwrap().contains("archived"));
        assert!(affected["error"].as_str().unwrap().contains("b"));
        assert_eq!(step(&blocked.id, "b")["status"], "blocked");
        assert!(step(&blocked.id, "b")["task_id"].is_null());
        assert!(completed.iter().all(|id| r.store.task(*id).unwrap().reviewed));
        let downstream = step(&other.id, "b")["task_id"].as_i64().unwrap();
        for task in [ordinary.id, downstream] {
            let owner = r.store.task(task).unwrap().owner_session.unwrap();
            assert!(!r.store.runs(&owner).unwrap().is_empty(),
                "ordinary and unaffected workflow missions reach native dispatch");
        }
        let count = r.store.tasks().unwrap().len();
        r.tick().unwrap();
        assert_eq!(r.store.tasks().unwrap().len(), count);
        r.store.set_agent_archived("analyst", false, "operator").unwrap();
        r.store.advance_workflow_runs(now_ms()).unwrap();
        assert!(step(&blocked.id, "b")["task_id"].is_i64());
        assert_eq!(r.store.workflow_run(&blocked.id).unwrap()["status"], "running");
        assert!(r.store.workflow_run(&blocked.id).unwrap()["error"].is_null());
    }

    #[test]
    fn hardening_stale_closed_pending_clears_without_tick_loop() {
        for action in ["accept", "cancel", "reassign"] {
            let (r, dir) = queue_fixture();
            r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap();
            let task = queue_task(&r, dir.path(), "Legacy pending");
            let session = queue_bind(&r, &task);
            r.store.take_pending(&session.id).unwrap();
            if action == "reassign" {
                r.reassign_task(task.id, "analyst", None).unwrap();
                r.store.db().execute("UPDATE tasks SET auto=0 WHERE id=?1", [task.id]).unwrap();
            } else {
                if action == "accept" { r.store.complete_task(task.id, None, "Evidence").unwrap(); }
                r.store.task_action(task.id, action).unwrap();
            }
            // Simulate an old database row queued before continuation eligibility was enforced.
            r.store.db().execute("UPDATE sessions SET state='idle',pending_prompt='stale message',
                pending_kind='message',pending_parts=NULL WHERE id=?1", [&session.id]).unwrap();
            assert!(r.store.session(&session.id).unwrap().pending_prompt.is_some());
            r.tick().unwrap();
            let after = r.store.session(&session.id).unwrap();
            assert!(after.pending_prompt.is_none(), "{action}: dead work must be removed");
            let parts: Option<String> = r.store.db().query_row(
                "SELECT pending_parts FROM sessions WHERE id=?1", [&session.id], |row| row.get(0)).unwrap();
            assert!(parts.is_none());
            assert_eq!(r.store.run_count(&session.id).unwrap(), 0);
            r.tick().unwrap();
            assert!(r.store.sessions_with_pending().unwrap().is_empty());
            assert!(!r.is_running(&session.id));
        }
    }

    #[test]
    fn hardening_mission_guidance_does_not_report_blocked_work_as_done() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "Guard completion");
        let session = queue_bind(&r, &task);
        let guidance = prompts::mission_start(&names("Operator"), &task, &session, true);
        assert!(guidance.contains("ONLY when") && guidance.contains("done_when"), "{guidance}");
        for action in ["krino-update", "blocked", "krino-publish_questions", "krino-set_attention", "end your turn"] {
            assert!(guidance.contains(action), "missing {action}: {guidance}");
        }
    }

    fn queue_task(r: &Runner, folder: &std::path::Path, title: &str) -> TaskRow {
        r.store.create_tasks(vec![NewTask {
            workspace:folder.to_string_lossy().into(), title:title.into(),
            agent_id:Some("writer".into()), auto:true, priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0)
    }

    fn queue_bind(r: &Runner, t: &TaskRow) -> SessionRow {
        let candidate = r.store.dispatch_candidate(t.id).unwrap().unwrap();
        r.store.bind_queued_task(&candidate, |task, _| format!("original {} prompt", task.title)).unwrap()
    }

    fn routing_edge(r: &Runner, task: i64, dependency: i64) {
        r.store.db().execute("INSERT INTO task_deps(task_id,depends_on) VALUES(?1,?2)",
            rusqlite::params![task, dependency]).unwrap();
    }

    fn routing_child(r: &Runner, folder: &std::path::Path, parent: i64) -> TaskRow {
        r.store.create_tasks(vec![NewTask {
            workspace:folder.to_string_lossy().into(), title:"child".into(), parent_id:Some(parent),
            agent_id:Some("writer".into()), auto:true, priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0)
    }

    #[test]
    fn m3_routing_existing_root_dependency_escapes_occupied_lane() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let primary_lane_session = queue_bind(&r, &a).id;
        let c = routing_child(&r, dir.path(), a.id);
        let d = queue_task(&r, dir.path(), "D");
        routing_edge(&r, c.id, d.id);
        let candidate_d = r.store.dispatch_candidate(d.id).unwrap().unwrap();
        assert_eq!(candidate_d.route, DispatchRoute::DependencyEscape);
        assert_eq!(r.store.dependency_escape_tasks().unwrap(), std::collections::HashSet::from([d.id]));
        let fresh_d = r.store.bind_queued_task(&candidate_d, |_, _| "D".into()).unwrap();
        assert_ne!(fresh_d.id, primary_lane_session);
        assert_eq!(r.store.lane("writer", a.workspace_id).unwrap().session_id, Some(primary_lane_session));
        let lane = r.store.lane("writer", a.workspace_id).unwrap();
        r.queue_action("writer", a.workspace_id, lane.revision, "pause").unwrap();
        let e = queue_task(&r, dir.path(), "E");
        routing_edge(&r, c.id, e.id);
        let paused_d_candidate = r.store.dispatch_candidate(e.id).unwrap();
        assert!(paused_d_candidate.is_none());
        assert!(r.store.dependency_escape_tasks().unwrap().is_empty());
    }

    #[test]
    fn m3_routing_parent_cycle_with_ready_prerequisite_terminates_and_binds_safely() {
        fn bounded<T>(store: &Store, action: impl FnOnce() -> Result<T>) -> T {
            let interrupt = store.db().get_interrupt_handle();
            let (done, completion) = std::sync::mpsc::channel();
            let watchdog = std::thread::spawn(move || {
                let timed_out = matches!(completion.recv_timeout(Duration::from_secs(3)),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout));
                if timed_out {
                    interrupt.interrupt();
                }
                timed_out
            });
            let result = action();
            let _ = done.send(());
            assert!(!watchdog.join().unwrap(), "parent-cycle traversal exceeded its bound; SQLite interrupted");
            result.unwrap_or_else(|e| panic!("parent-cycle traversal failed: {e}"))
        }

        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let primary = queue_bind(&r, &a);
        let c = routing_child(&r, dir.path(), a.id);
        let d = queue_task(&r, dir.path(), "ready D");
        routing_edge(&r, c.id, d.id);
        r.store.db().execute("UPDATE tasks SET parent_id=?2 WHERE id=?1",
            rusqlite::params![a.id, c.id]).unwrap();
        assert!(r.store.task(d.id).unwrap().depends_on.is_empty());
        assert_eq!(bounded(&r.store, || r.store.dependency_escape_tasks()),
            std::collections::HashSet::from([d.id]));
        let candidate = bounded(&r.store, || r.store.dispatch_candidate(d.id)).unwrap();
        assert_eq!(candidate.route, DispatchRoute::DependencyEscape);
        let queues = bounded(&r.store, || r.store.agent_queues("writer"));
        let entry = queues["lanes"][0]["entries"].as_array().unwrap().iter()
            .find(|e| e["id"] == d.id).unwrap();
        assert_eq!(entry["ready"], true);
        assert_eq!(entry["route"], json!(DispatchRoute::DependencyEscape));
        let fresh = bounded(&r.store, || r.store.bind_queued_task(&candidate, |_, _| "ready D".into()));
        assert_ne!(fresh.id, primary.id);
        assert_eq!(r.store.task(d.id).unwrap().owner_session.as_deref(), Some(fresh.id.as_str()));
        assert_eq!(r.store.lane("writer", d.workspace_id).unwrap().session_id, Some(primary.id.clone()));
        assert_eq!(r.store.session(&primary.id).unwrap().task_id, Some(a.id));
        assert_eq!(bounded(&r.store, || Store::unfinished_child_in(&r.store.db(), a.id)), Some(a.id));
        assert!(!bounded(&r.store, || Store::task_team_closed_in(&r.store.db(), a.id)));
        // Reassignment reaches both subtree and current-session traversals.
        bounded(&r.store, || r.reassign_task(a.id, "writer", None));
        assert_eq!(r.store.task(d.id).unwrap().owner_session.as_deref(), Some(fresh.id.as_str()));
    }

    #[test]
    fn m3_routing_long_cross_lane_chain_and_cycles_preserve_real_dependencies() {
        let (r, dir) = queue_fixture();
        r.store.update_agent("coder", &json!({"mode":"standing"}), "operator").unwrap();
        let a = queue_task(&r, dir.path(), "A");
        queue_bind(&r, &a);
        let occupied = queue_task(&r, dir.path(), "coder occupied");
        r.store.edit_task(occupied.id, &json!({"agent":"coder"}), "operator").unwrap();
        queue_bind(&r, &r.store.task(occupied.id).unwrap());
        let c = routing_child(&r, dir.path(), a.id);
        let d = queue_task(&r, dir.path(), "D");
        let e = queue_task(&r, dir.path(), "E");
        let f = queue_task(&r, dir.path(), "F");
        r.store.edit_task(f.id, &json!({"agent":"coder"}), "operator").unwrap();
        routing_edge(&r, c.id, d.id);
        routing_edge(&r, d.id, e.id);
        routing_edge(&r, e.id, f.id);
        assert!(r.store.dispatch_candidate(d.id).unwrap().is_none());
        assert!(r.store.dispatch_candidate(e.id).unwrap().is_none());
        assert_eq!(r.store.dispatch_candidate(f.id).unwrap().unwrap().route, DispatchRoute::DependencyEscape);
        routing_edge(&r, f.id, d.id);
        assert!(r.store.dependency_escape_tasks().unwrap().is_empty());
        assert!(r.store.dispatch_candidate(f.id).unwrap().is_none());
        // Even a corrupt historical parent cycle must terminate the graph walk.
        r.store.db().execute("UPDATE tasks SET parent_id=?2 WHERE id=?1", rusqlite::params![a.id,c.id]).unwrap();
        assert!(r.store.dependency_escape_tasks().unwrap().is_empty());
    }

    #[test]
    fn m3_routing_escape_revalidated_when_graph_or_pause_changes() {
        for change in ["edge", "pause", "dependency", "lane"] {
            let (r, dir) = queue_fixture();
            let a = queue_task(&r, dir.path(), "A");
            let primary = queue_bind(&r, &a);
            let c = routing_child(&r, dir.path(), a.id);
            let d = queue_task(&r, dir.path(), "D");
            routing_edge(&r, c.id, d.id);
            let candidate = r.store.dispatch_candidate(d.id).unwrap().unwrap();
            match change {
                "edge" => { r.store.db().execute("DELETE FROM task_deps WHERE task_id=?1", [c.id]).unwrap(); }
                "pause" => {
                    let lane = r.store.lane("writer", a.workspace_id).unwrap();
                    r.queue_action("writer", a.workspace_id, lane.revision, "pause").unwrap();
                }
                "dependency" => { routing_edge(&r, d.id, c.id); }
                "lane" => {
                    r.store.db().execute("UPDATE tasks SET status='cancelled' WHERE id IN (?1,?2)",
                        rusqlite::params![a.id,c.id]).unwrap();
                    r.store.take_pending(&primary.id).unwrap();
                }
                _ => unreachable!(),
            }
            assert!(r.store.bind_queued_task(&candidate, |_, _| "stale".into()).is_err(), "{change}");
            assert!(r.store.task(d.id).unwrap().owner_session.is_none(), "{change}");
            assert_eq!(r.store.sessions().unwrap().len(), 1, "{change}");
        }
    }

    #[test]
    fn m3_routing_read_model_orders_ready_entries_and_reports_blockers() {
        let (r, dir) = queue_fixture();
        let dependency = queue_task(&r, dir.path(), "manual prerequisite");
        r.store.db().execute("UPDATE tasks SET auto=0 WHERE id=?1", [dependency.id]).unwrap();
        let blocked = queue_task(&r, dir.path(), "blocked p0");
        r.store.edit_task(blocked.id, &json!({"priority":"p0"}), "operator").unwrap();
        routing_edge(&r, blocked.id, dependency.id);
        let older_p2 = queue_task(&r, dir.path(), "older p2");
        let newer_p2 = queue_task(&r, dir.path(), "newer p2");
        let p0 = queue_task(&r, dir.path(), "ready p0");
        r.store.edit_task(p0.id, &json!({"priority":"p0"}), "operator").unwrap();
        let other_project = dir.path().join("other project");
        std::fs::create_dir(&other_project).unwrap();
        let other = queue_task(&r, &other_project, "other project p0");
        r.store.edit_task(other.id, &json!({"priority":"p0"}), "operator").unwrap();
        let queues = r.store.agent_queues("writer").unwrap();
        assert_eq!(queues["lanes"].as_array().unwrap().iter().map(|l| l["project_id"].as_i64().unwrap())
            .collect::<Vec<_>>(), vec![p0.workspace_id, other.workspace_id]);
        let lane = &queues["lanes"][0];
        assert_eq!(lane["project_id"], p0.workspace_id);
        assert_eq!(lane["agent_id"], "writer");
        assert_eq!(lane["revision"], 0);
        let entries = lane["entries"].as_array().unwrap();
        let ordered_ready_ids: Vec<i64> = entries.iter().filter(|e| e["ready"] == true)
            .map(|e| e["id"].as_i64().unwrap()).collect();
        assert_eq!(ordered_ready_ids, vec![p0.id, older_p2.id, newer_p2.id]);
        let held = entries.iter().find(|e| e["id"] == blocked.id).unwrap();
        assert_eq!(held["waiting_on"], json!([dependency.id]));
        assert!(held["held_reason"].as_str().unwrap().contains("depend"));
        assert!(r.store.dispatch_candidate(blocked.id).unwrap().is_none());
        let bound = queue_bind(&r, &r.store.task(p0.id).unwrap());
        let queues = r.store.agent_queues("writer").unwrap();
        assert_eq!(queues["lanes"][0]["session_id"], bound.id);
        assert_eq!(queues["lanes"][0]["current_mission"]["id"], p0.id);
        assert!(queues["lanes"][0]["updated_at"].as_str().unwrap().ends_with('Z'));
        assert!(queues["lanes"][0]["entries"].as_array().unwrap().iter()
            .all(|e| e["created_at"].as_str().unwrap().ends_with('Z')));
    }

    #[test]
    fn m3_routing_exceptions_keep_busy_primary_and_explain_first_prompt() {
        for (change, route) in [
            ("team", DispatchRoute::Team), ("isolated", DispatchRoute::Isolated),
            ("harness", DispatchRoute::HarnessOverride), ("reassigned", DispatchRoute::Reassigned),
        ] {
            let (r, dir) = queue_fixture();
            let a = queue_task(&r, dir.path(), "primary");
            let primary = queue_bind(&r, &a);
            let task = if change == "team" { routing_child(&r, dir.path(), a.id) }
                else { queue_task(&r, dir.path(), "exception") };
            match change {
                "isolated" => { r.store.db().execute("UPDATE tasks SET isolation='worktree' WHERE id=?1", [task.id]).unwrap(); }
                "harness" => { r.store.edit_task(task.id, &json!({"tool":"agency"}), "operator").unwrap(); }
                "reassigned" => { r.reassign_task(task.id, "writer", None).unwrap(); }
                _ => {}
            }
            let candidate = r.store.dispatch_candidate(task.id).unwrap().unwrap();
            assert_eq!(candidate.route, route);
            let s = r.store.bind_queued_task(&candidate, |t,s| prompts::routed_start(
                prompts::mission_start(&names("operator"), t, s, true), candidate.route)).unwrap();
            assert_ne!(s.id, primary.id);
            assert!(s.pending_prompt.as_deref().unwrap().contains(route.explanation()), "{change}");
            let queues = r.store.agent_queues("writer").unwrap();
            let entry = queues["lanes"][0]["entries"].as_array().unwrap().iter()
                .find(|e| e["id"] == task.id).unwrap();
            assert_eq!(entry["route"], json!(route));
            assert_eq!(entry["route_reason"], route.explanation());
            assert_eq!(r.store.lane("writer", a.workspace_id).unwrap().session_id, Some(primary.id));
        }
    }

    #[test]
    fn m3_routing_routine_policy_precedes_exceptions_and_general_pause() {
        let (r, dir) = queue_fixture();
        let root = queue_task(&r, dir.path(), "primary");
        let primary = queue_bind(&r, &root);
        let lane = r.store.lane("writer", root.workspace_id).unwrap();
        r.queue_action("writer", root.workspace_id, lane.revision, "pause").unwrap();
        for (conversation, expected) in [("fresh", DispatchRoute::RoutineFresh), ("continue", DispatchRoute::RoutineContinue)] {
            let routine = r.store.create_routine(&json!({
                "name":conversation, "workspace":dir.path().to_string_lossy(), "agent":"writer",
                "mission":{"title":"routine", "brief":"work", "done_when":"done"},
                "repeat":{"kind":"interval","every_minutes":5}, "conversation":conversation
            }), now_ms(), &crate::clock::local::OsLocalZone).unwrap();
            let occurrence = r.store.run_routine_now(&routine.id, routine.revision, conversation, now_ms()).unwrap();
            // The harness comes from the agent; the occurrence itself has no requested overlay.
            r.store.update_agent("writer",&json!({"tool":"agency"}),"operator").unwrap();
            r.store.db().execute("UPDATE tasks SET isolation='worktree' WHERE id=?1", [occurrence.task_id]).unwrap();
            let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
            assert_eq!(candidate.route, expected);
            assert_eq!(candidate.settings.tool,"agency");
            let session = r.store.bind_queued_task(&candidate, |_,_| "routine".into()).unwrap();
            assert_ne!(session.id, primary.id);
            let other = queue_task(&r, dir.path(), "manual steal");
            if conversation == "continue" {
                assert_eq!(r.store.claim_task(other.id, &session.id).err().unwrap().code, "QUEUE_BUSY");
                // Explicitly selecting even the current permission must not select the existing pointer.
                r.store.db().execute("UPDATE tasks SET permissions=?2 WHERE id=?1",
                    rusqlite::params![occurrence.task_id,session.permissions]).unwrap();
                let overlay = Store::dispatch_snapshot_in(&r.store.db(),occurrence.task_id).unwrap();
                assert_eq!(overlay.owner,ConversationOwner::Fresh);
                assert_ne!(overlay.session_id,session.id);
            }
            assert!(!expected.explanation().is_empty());
        }
    }

    #[test]
    fn m3_routing_fresh_switch_preserves_pause_and_stopped_history() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "old");
        let old = queue_bind(&r, &a);
        r.stop(&old.id).unwrap();
        let lane = r.store.lane("writer", a.workspace_id).unwrap();
        r.queue_action("writer", a.workspace_id, lane.revision, "pause").unwrap();
        r.store.update_agent("writer", &json!({"mode":"fresh","tool":"agency"}), "operator").unwrap();
        let b = queue_task(&r, dir.path(), "later");
        assert!(r.store.dispatch_candidate(b.id).unwrap().is_none());
        assert_eq!(r.store.session(&old.id).unwrap().state, "stopped");
        let lane = r.store.lane("writer", a.workspace_id).unwrap();
        r.queue_action("writer", a.workspace_id, lane.revision, "resume").unwrap();
        let candidate = r.store.dispatch_candidate(b.id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::Fresh);
        assert_ne!(candidate.session_id, old.id);
        let session = r.store.bind_queued_task(&candidate, |_,_| "fresh".into()).unwrap();
        assert_ne!(session.id, old.id);
        assert_eq!(r.store.session(&old.id).unwrap().state, "stopped");
    }

    #[test]
    fn m3_routing_queue_revision_revalidated_for_nonprimary_roots() {
        for route in ["escape", "harness", "reassigned", "fresh"] {
            let (r, dir) = queue_fixture();
            let a = queue_task(&r, dir.path(), "A");
            let primary = queue_bind(&r, &a);
            let d = queue_task(&r, dir.path(), "D");
            match route {
                "escape" => {
                    let c = routing_child(&r, dir.path(), a.id);
                    routing_edge(&r, c.id, d.id);
                }
                "harness" => { r.store.edit_task(d.id, &json!({"tool":"agency"}), "operator").unwrap(); }
                "reassigned" => { r.reassign_task(d.id, "writer", None).unwrap(); }
                "fresh" => { r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap(); }
                _ => unreachable!(),
            }
            let candidate = r.store.dispatch_candidate(d.id).unwrap().unwrap();
            let lane = r.store.lane("writer", d.workspace_id).unwrap();
            r.queue_action("writer", d.workspace_id, lane.revision, "pause").unwrap();
            let lane = r.store.lane("writer", d.workspace_id).unwrap();
            r.queue_action("writer", d.workspace_id, lane.revision, "resume").unwrap();
            assert_eq!(r.store.bind_queued_task(&candidate, |_,_| "stale".into()).unwrap_err().code,
                "REVISION_CHANGED", "{route}");
            assert!(r.store.task(d.id).unwrap().owner_session.is_none());
            assert_eq!(r.store.lane("writer", d.workspace_id).unwrap().session_id, Some(primary.id));
            let current = r.store.dispatch_candidate(d.id).unwrap().unwrap();
            r.store.bind_queued_task(&current, |_,_| "current".into()).unwrap();
        }
    }

    #[test]
    fn m3_routing_only_needed_ready_roots_escape_and_idle_lane_is_reused() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let primary = queue_bind(&r, &a);
        let c = routing_child(&r, dir.path(), a.id);
        let d = queue_task(&r, dir.path(), "D");
        let unrelated = queue_task(&r, dir.path(), "unrelated");
        assert!(r.store.dispatch_candidate(unrelated.id).unwrap().is_none());
        routing_edge(&r, c.id, d.id);
        let escape = r.store.dispatch_candidate(d.id).unwrap().unwrap();
        assert_eq!(escape.route, DispatchRoute::DependencyEscape);
        r.store.db().execute("DELETE FROM task_deps WHERE task_id=?1", [c.id]).unwrap();
        let mut forged = escape;
        forged.task = unrelated.clone();
        assert!(r.store.bind_queued_task(&forged, |_,_| "unauthorized escape".into()).is_err());
        r.store.take_pending(&primary.id).unwrap();
        r.store.complete_task(c.id, None, "done").unwrap();
        r.store.complete_task(a.id, Some(&primary.id), "done").unwrap();
        let candidate = r.store.dispatch_candidate(d.id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::Standing);
        assert_eq!(candidate.session_id, primary.id);
        assert!(r.store.dependency_escape_tasks().unwrap().is_empty());
    }

    #[test]
    fn m3_routing_managed_native_claims_cannot_steal_but_wired_claims_remain() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let primary = queue_bind(&r, &a);
        let b = queue_task(&r, dir.path(), "B");
        let run = r.store.start_run(&primary.id, "start", "A", "guarded", "", None).unwrap();
        let denied = r.store.claim_task_for_run(b.id, &primary.id, Some(run)).err().unwrap();
        assert_eq!(denied.code, "QUEUE_BUSY");
        assert!(r.store.task(b.id).unwrap().owner_session.is_none());
        let wired = r.store.create_session(NewSession {
            name:"wired".into(), workspace:dir.path().to_string_lossy().into(), origin:"wired",
            tool:"copilot".into(), permissions:"guarded".into(), agent_id:Some("writer".into()),
            ..Default::default()
        }).unwrap();
        assert!(matches!(r.store.claim_task(b.id, &wired.id).unwrap(), ClaimOutcome::Claimed));
    }

    #[test]
    fn m3_routing_runner_persists_dependency_escape_explanation_before_native_start() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let primary = queue_bind(&r, &a);
        let c = routing_child(&r, dir.path(), a.id);
        let d = queue_task(&r, dir.path(), "D");
        routing_edge(&r, c.id, d.id);
        r.store.update_settings(&json!({"copilot_path":dir.path().join("missing.exe")})).unwrap();
        let candidate = r.store.dispatch_candidate(d.id).unwrap().unwrap();
        let id = candidate.session_id.clone();
        assert!(r.dispatch_task(candidate).is_err());
        let pending = r.store.peek_pending(&id).unwrap().unwrap();
        assert!(pending.prompt.contains("dependency-escape worker"));
        assert!(pending.prompt.contains("ordinary standing lane is occupied"));
        assert!(pending.prompt.contains(&d.code()));
        assert_eq!(r.store.task(d.id).unwrap().owner_session.as_deref(), Some(id.as_str()));
        assert_eq!(r.store.lane("writer", d.workspace_id).unwrap().session_id, Some(primary.id));
        assert!(!r.is_running(&id));
    }

    #[test]
    #[cfg(windows)]
    fn m3_review_unpreparable_task_does_not_starve_projects_or_schedules() {
        let (r, dir) = queue_fixture();
        let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        r.store.update_settings(&json!({"copilot_path":exe,"max_agents":8})).unwrap();
        let bad = r.store.create_tasks(vec![NewTask {
            workspace:dir.path().to_string_lossy().into(), title:"non git isolated".into(),
            agent_id:Some("coder".into()), auto:true, isolation:Some("worktree".into()),
            priority:"p0".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        let second = dir.path().join("second");
        std::fs::create_dir(&second).unwrap();
        let good = queue_task(&r, &second, "healthy other project");
        let schedule = r.store.create_schedule(NewSchedule {
            name:"due legacy".into(), prompt:"legacy".into(),
            workspace:second.to_string_lossy().into(), spec:json!({"every":"5m"}),
            made_by:Some("operator".into()), agent_id:Some("writer".into()), ..Default::default()
        }).unwrap();
        r.store.db().execute("UPDATE schedules SET next_run_at=0 WHERE id=?1", [&schedule.id]).unwrap();
        let tick = r.tick();
        r.shutdown();
        assert!(tick.is_ok(), "{:?}", tick.err());
        let failed = r.store.task(bad.id).unwrap();
        assert_eq!(failed.status, "blocked");
        assert!(!failed.auto);
        assert!(failed.owner_session.is_none());
        assert!(failed.note.unwrap().contains("worktree"));
        let retried = r.store.task_action(bad.id, "start").unwrap();
        assert_eq!(retried.status, "open", "explicit Start must recover a preparation hold");
        assert!(retried.auto);
        let owner = r.store.task(good.id).unwrap().owner_session.unwrap();
        assert!(!r.store.runs(&owner).unwrap().is_empty());
        let scheduled = r.store.schedule(&schedule.id).unwrap();
        assert!(!r.store.runs(scheduled.session_id.as_deref().unwrap()).unwrap().is_empty());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let notified = r.store.wake.notified();
                    if r.procs.lock().unwrap().is_empty() { break; }
                    notified.await;
                }
            }).await.unwrap();
        });
    }

    #[test]
    #[cfg(windows)]
    fn m3_queue_review_archived_assigned_work_does_not_block_later_dispatch() {
        let (r, dir) = queue_fixture();
        let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        r.store.update_settings(&json!({"copilot_path":exe,"max_agents":8})).unwrap();
        let assigned = queue_task(&r, dir.path(), "assigned before archive");
        r.store.set_agent_archived("writer", true, "operator").unwrap();
        let later = r.store.create_tasks(vec![NewTask {
            workspace:dir.path().to_string_lossy().into(), title:"later ready mission".into(),
            agent_id:Some("coder".into()), auto:true, priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        let schedule = r.store.create_schedule(NewSchedule {
            name:"legacy schedule".into(), prompt:"legacy scheduled work".into(),
            workspace:dir.path().to_string_lossy().into(), spec:json!({"every":"5m"}),
            made_by:Some("operator".into()), agent_id:Some("coder".into()), ..Default::default()
        }).unwrap();
        r.store.db().execute("UPDATE schedules SET next_run_at=0 WHERE id=?1", [&schedule.id]).unwrap();
        r.tick().unwrap();
        for task in [assigned, later] {
            let task = r.store.task(task.id).unwrap();
            let owner = task.owner_session.unwrap();
            assert!(!r.store.runs(&owner).unwrap().is_empty(), "{} must dispatch", task.title);
            assert_eq!(r.store.session(&owner).unwrap().agent_id, task.agent_id);
        }
        let scheduled = r.store.schedule(&schedule.id).unwrap();
        assert!(!r.store.runs(scheduled.session_id.as_deref().unwrap()).unwrap().is_empty());
        assert_ne!(r.store.default_agent().unwrap().unwrap().id, "writer");
        assert!(r.store.create_routine(&json!({
            "name":"new", "workspace":dir.path().to_string_lossy(), "agent":"writer",
            "mission":{"title":"new","brief":"new work","done_when":"done"},
            "repeat":{"kind":"interval","every_minutes":5}
        }), now_ms(), &crate::clock::local::OsLocalZone).is_err());
        r.shutdown();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let notified = r.store.wake.notified();
                    if r.procs.lock().unwrap().is_empty() { break; }
                    notified.await;
                }
            }).await.unwrap();
        });
    }

    #[test]
    #[cfg(windows)]
    fn m3_queue_review_isolated_prompt_uses_final_worktree_and_restores_exactly() {
        let (r, dir) = queue_fixture();
        let repo = dir.path().join("shared");
        std::fs::create_dir_all(&repo).unwrap();
        let init = Command::new("git").args(["init", "-q"]).arg(&repo).output().unwrap();
        assert!(init.status.success(), "{}", String::from_utf8_lossy(&init.stderr));
        let commit = Command::new("git").arg("-C").arg(&repo)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "commit", "-q", "--allow-empty", "-m", "init"])
            .output().unwrap();
        assert!(commit.status.success(), "{}", String::from_utf8_lossy(&commit.stderr));
        let t = r.store.create_tasks(vec![NewTask {
            workspace:repo.to_string_lossy().into(), title:"isolated work".into(), brief:"change only this worktree".into(),
            agent_id:Some("coder".into()), auto:true, isolation:Some("worktree".into()),
            priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        r.store.update_settings(&json!({"copilot_path":dir.path().join("missing.exe")})).unwrap();
        let candidate = r.store.dispatch_candidate(t.id).unwrap().unwrap();
        let id = candidate.session_id.clone();
        assert!(r.dispatch_task(candidate).is_err(), "native setup failure leaves durable first input");
        let s = r.store.session(&id).unwrap();
        assert_ne!(s.workspace, t.workspace);
        assert!(std::path::Path::new(&s.workspace).join(".git").exists());
        let pending = r.store.peek_pending(&id).unwrap().unwrap();
        assert!(pending.prompt.contains(&s.workspace), "{}", pending.prompt);
        assert!(pending.prompt.contains("isolated execution workspace"));
        assert!(!pending.prompt.contains(&format!("Project folder: {}\n", t.workspace)), "{}", pending.prompt);
        assert_eq!(r.store.session_project(&s).unwrap(), (t.workspace_id, t.workspace.clone()));
        assert!(!r.is_running(&id));
        let original = pending.prompt.clone();
        r.resume(&id, None).unwrap();
        let pending = r.store.peek_pending(&id).unwrap().unwrap();
        let run = r.store.start_run(&id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let lane = r.store.lane("coder", t.workspace_id).unwrap();
        r.queue_action("coder", t.workspace_id, lane.revision, "pause").unwrap();
        let denied = r.store.activate_run(&id, run, false, || Ok(())).unwrap_err();
        assert_eq!(denied.code, "QUEUE_PAUSED");
        r.reject_startup(run, denied, std::path::Path::new("unused"));
        let restored = r.store.peek_pending(&id).unwrap().unwrap();
        assert_eq!(restored.prompt.matches(&original).count(), 1);
        assert!(restored.prompt.contains(&s.workspace));
        let lane = r.store.lane("coder", t.workspace_id).unwrap();
        r.queue_action("coder", t.workspace_id, lane.revision, "resume").unwrap();
        let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        r.store.update_settings(&json!({"copilot_path":exe})).unwrap();
        r.launch(&id, &restored.kind, &restored.prompt, restored.publish, Some(&restored)).unwrap();
        let receipt = r.store.runs(&id).unwrap().remove(0);
        assert!(receipt.prompt.contains(&s.workspace), "{}", receipt.prompt);
        assert!(!receipt.prompt.contains(&format!("Project folder: {}\n", t.workspace)));
        assert_eq!(receipt.prompt.matches(&original).count(), 1);
        r.shutdown();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let notified = r.store.wake.notified();
                    if !r.is_running(&id) { break; }
                    notified.await;
                }
            }).await.unwrap();
        });
    }

    #[test]
    fn m3_review_bound_unactivated_paused_queue_has_explicit_status() {
        for route in ["standing", "override", "reassigned"] {
            let (r, dir) = queue_fixture();
            let task = queue_task(&r, dir.path(), "B");
            if route == "override" {
                r.store.db().execute("UPDATE tasks SET tool='agency' WHERE id=?1", [task.id]).unwrap();
            } else if route == "reassigned" {
                r.reassign_task(task.id, "writer", None).unwrap();
            }
            let candidate = r.store.dispatch_candidate(task.id).unwrap().unwrap();
            let session = r.store.bind_queued_task(&candidate, |_, _| "B original".into()).unwrap();
            let pending = r.store.peek_pending(&session.id).unwrap().unwrap();
            let run = r.store.start_run(&session.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            let lane = r.store.lane("writer", task.workspace_id).unwrap();
            r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
            let queues = r.store.agent_queues("writer").unwrap();
            let lane = &queues["lanes"][0];
            let entry = &lane["entries"][0];
            assert_eq!(entry["activated"], false, "{route}: {entry}");
            assert_eq!(entry["queue_state"], "queued_not_started");
            assert_eq!(entry["held_reason"], "Queued \u{2014} not started; queue paused");
            if route == "standing" {
                assert_eq!(lane["current_mission"]["activated"], false);
                assert_eq!(lane["current_mission"]["queue_state"], "queued_not_started");
                assert_eq!(lane["current_mission"]["held_reason"], entry["held_reason"]);
            }
            let lane = r.store.lane("writer", task.workspace_id).unwrap();
            r.queue_action("writer", task.workspace_id, lane.revision, "resume").unwrap();
            r.store.activate_run(&session.id, run, false, || Ok(())).unwrap();
            let queues = r.store.agent_queues("writer").unwrap();
            assert_eq!(queues["lanes"][0]["entries"][0]["activated"], true);
        }
    }

    #[test]
    fn m3_review_startup_rejection_rolls_back_receipt_if_restore_fails() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "B");
        let session = queue_bind(&r, &task);
        let pending = r.store.peek_pending(&session.id).unwrap().unwrap();
        let run = r.store.start_run(&session.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.db().execute_batch(
            "CREATE TRIGGER reject_restore BEFORE UPDATE ON sessions
             BEGIN SELECT RAISE(ABORT,'injected restoration failure'); END;").unwrap();
        let error = r.reject_startup(run, conflict("QUEUE_PAUSED", "paused"), std::path::Path::new("unused"));
        assert_eq!(error.code, "INTERNAL");
        assert!(r.store.run(run).unwrap().outcome.is_none(), "receipt must roll back with restoration");
        assert_eq!(r.store.session(&session.id).unwrap().state, "running");
        r.store.db().execute_batch("DROP TRIGGER reject_restore").unwrap();
        r.reject_startup(run, conflict("QUEUE_PAUSED", "paused"), std::path::Path::new("unused"));
        assert_eq!(r.store.run(run).unwrap().outcome.as_deref(), Some("held"));
        assert_eq!(r.store.session(&session.id).unwrap().state, "idle");
        assert_eq!(r.store.peek_pending(&session.id).unwrap().unwrap().prompt, pending.prompt);
    }

    #[test]
    fn m3_review_recover_committed_rejection_restores_exact_prefix() {
        for outcome in ["held", "superseded"] {
            let (r, dir) = queue_fixture();
            let task = queue_task(&r, dir.path(), "B");
            let session = queue_bind(&r, &task);
            let pending = r.store.peek_pending(&session.id).unwrap().unwrap();
            let run = r.store.start_run(&session.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            let lane = r.store.lane("writer", task.workspace_id).unwrap();
            r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
            r.store.end_run(run, None, outcome).unwrap();
            r.store.set_pending(&session.id, "message", "later operator input", false).unwrap();
            let root = r.store.root.clone();
            drop(r);
            let store = Store::open(&root).unwrap();
            assert!(store.recover_interrupted().unwrap().is_empty());
            assert!(store.recover_interrupted().unwrap().is_empty());
            assert_eq!(store.session(&session.id).unwrap().state, "idle");
            let restored = store.peek_pending(&session.id).unwrap().unwrap();
            assert_eq!(restored.prompt.matches("original B prompt").count(), 1);
            assert_eq!(restored.prompt.matches("later operator input").count(), 1);
            assert!(restored.prompt.find("original B prompt") < restored.prompt.find("later operator input"));
            let r = Runner::new(store, Arc::new(Tokens::default()), 1);
            let lane = r.store.lane("writer", task.workspace_id).unwrap();
            r.queue_action("writer", task.workspace_id, lane.revision, "resume").unwrap();
            assert!(r.store.sessions_with_pending().unwrap().iter().any(|s| s.id == session.id));
            let retry = r.store.start_run(&session.id, &restored.kind, &restored.prompt, "guarded", "", Some(&restored)).unwrap();
            r.store.activate_run(&session.id, retry, false, || Ok(())).unwrap();
        }
    }

    #[test]
    fn m3_queue_reuses_settled_lane_and_pause_preserves_first_prompt() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let session_a = queue_bind(&r, &a);
        r.store.take_pending(&session_a.id).unwrap();
        let run_a = r.store.start_run(&session_a.id, "start", "A", "guarded", "", None).unwrap();
        r.store.activate_run(&session_a.id, run_a, false, || Ok(())).unwrap();
        r.store.complete_task(a.id, Some(&session_a.id), "A done").unwrap();
        r.store.finish_run(run_a, Some(0), "ok", prompts::nudge).unwrap();
        let b = queue_task(&r, dir.path(), "B");
        let session_b = queue_bind(&r, &b);
        assert_eq!(session_a.id, session_b.id);
        let original_b_prompt = "original B prompt";
        assert_eq!(session_b.pending_prompt.as_deref(), Some(original_b_prompt));
        let pending = r.store.peek_pending(&session_b.id).unwrap().unwrap();
        let run_b = r.store.start_run(&session_b.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let lane = r.store.lane("writer", b.workspace_id).unwrap();
        let paused = r.queue_action("writer", b.workspace_id, lane.revision, "pause").unwrap();
        assert_eq!(paused["paused"], true);
        let denied: Result<()> = r.store.activate_run(&session_b.id, run_b, false, || panic!("paused B released"));
        assert_eq!(denied.unwrap_err().code, "QUEUE_PAUSED");
        let error = r.reject_startup(run_b, conflict("QUEUE_PAUSED", "paused"), std::path::Path::new("unused"));
        assert_eq!(error.code, "QUEUE_PAUSED");
        assert_eq!(r.store.session(&session_b.id).unwrap().state, "idle");
        let paused_resume = r.resume(&session_b.id, None);
        assert_eq!(paused_resume.unwrap_err().code, "QUEUE_PAUSED");
        assert_eq!(r.open_terminal(&session_b.id).unwrap_err().code, "QUEUE_PAUSED");
        assert_eq!(r.store.peek_pending(&session_b.id).unwrap().unwrap().prompt, original_b_prompt);
        assert_eq!(r.store.task(b.id).unwrap().owner_session.as_deref(), Some(session_b.id.as_str()));
        r.stop(&session_b.id).unwrap();
        let revision = r.store.lane("writer", b.workspace_id).unwrap().revision;
        r.queue_action("writer", b.workspace_id, revision, "resume").unwrap();
        assert_eq!(r.store.session(&session_b.id).unwrap().state, "stopped");
    }

    fn settlement_runner_fixture() -> (Arc<Runner>, FixtureDir, RoutineRunRow, SessionRow, i64) {
        let (r, dir) = queue_fixture();
        let row = r.store.create_routine(&json!({
            "name":"Settlement", "workspace":dir.path().to_str().unwrap(), "agent":"writer",
            "enabled":false, "conversation":"continue",
            "mission":{"title":"Routine work","brief":"Do work","done_when":"Reported"},
            "repeat":{"kind":"interval","every_minutes":5}
        }), 0, &crate::clock::local::OsLocalZone).unwrap();
        let occurrence = r.store.run_routine_now(&row.id, row.revision, "test", 100).unwrap();
        let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        let s = r.store.bind_queued_task(&candidate, |_, _| "First prompt".into()).unwrap();
        r.reserve(&s.id, false).unwrap();
        let pending = r.store.peek_pending(&s.id).unwrap().unwrap();
        let native = r.store.start_run(&s.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&s.id, native, false, || Ok(())).unwrap();
        r.procs.lock().unwrap().get_mut(&s.id).unwrap().run_id = native;
        (r, dir, occurrence, s, native)
    }

    #[test]
    fn m3_settlement_runner_reservation_fences_clean_receipts_until_release() {
        let (r, _dir, occurrence, s, native) = settlement_runner_fixture();
        r.store.complete_task(occurrence.task_id, Some(&s.id), "Clean result").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        r.procs.lock().unwrap().get_mut(&s.id).unwrap().draining = true;
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "open");
        r.release_after_run(&s.id, native).unwrap();
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "succeeded");
        assert_eq!(r.store.session(&s.id).unwrap().state, "idle");
        assert!(!r.stopping.lock().unwrap().contains(&s.id));
    }

    #[test]
    fn m3_settlement_reusable_accept_does_not_create_stop_or_erase_later_stop() {
        for later_stop in [false, true] {
            let (r, _dir, occurrence, s, native) = settlement_runner_fixture();
            r.store.complete_task(occurrence.task_id, Some(&s.id), "Accepted result").unwrap();
            r.close_task(occurrence.task_id, "accept").unwrap();
            assert!(!r.stopping.lock().unwrap().contains(&s.id), "result acceptance is not Stop");
            assert_eq!(r.store.session(&s.id).unwrap().state, "idle");
            if later_stop { r.stop(&s.id).unwrap(); }
            r.finish(&s.id, native, Some(2), "Terminated after Accept").unwrap();
            let session = r.store.session(&s.id).unwrap();
            assert_eq!(session.state, if later_stop {"stopped"} else {"idle"});
            assert_eq!(session.waiting, None);
            assert_eq!(r.store.routine_run(occurrence.id).unwrap().reason.as_deref(), Some("operator_accepted"));
            assert_eq!(r.store.run(native).unwrap().outcome.as_deref(), Some(if later_stop {"stopped"} else {"settled"}));
        }
    }

    #[test]
    fn m3_settlement_admitted_callback_must_drain_before_success() {
        let (r, _dir, occurrence, s, native) = settlement_runner_fixture();
        r.store.complete_task(occurrence.task_id, Some(&s.id), "Reported").unwrap();
        let token = r.tokens.mint(&s.id);
        r.tokens.bind_run(&token, &s.id, native).unwrap();
        let admission = r.tokens.lookup(&token).unwrap();
        let callback = admission.admit().unwrap();
        r.procs.lock().unwrap().get_mut(&s.id).unwrap().admission = Some(admission);
        {
            use futures_util::FutureExt;
            while r.store.wake.notified().now_or_never().is_some() {}
        }
        let worker = {
            let r = r.clone();
            let id = s.id.clone();
            std::thread::spawn(move || r.finish(&id, native, Some(0), "").unwrap())
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), r.store.wake.notified()).await.unwrap();
        });
        assert!(r.is_draining(&s.id));
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "open");
        assert!(!r.store.task(occurrence.task_id).unwrap().reviewed);
        drop(callback);
        worker.join().unwrap();
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "succeeded");
    }

    #[test]
    fn m3_settlement_child_supervisor_reservation_must_also_drain() {
        let (r, dir, occurrence, s, native) = settlement_runner_fixture();
        let child = r.store.create_session(NewSession {
            name:"Child".into(), workspace:dir.path().to_str().unwrap().into(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), parent_id:Some(s.id.clone()),
            ..Default::default()
        }).unwrap();
        r.reserve(&child.id, false).unwrap();
        r.procs.lock().unwrap().get_mut(&child.id).unwrap().draining = true;
        r.store.complete_task(occurrence.task_id, Some(&s.id), "Root result").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        r.release_after_run(&s.id, native).unwrap();
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "open");
        r.release(&child.id, 0);
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "succeeded");
    }

    #[test]
    fn m3_settlement_terminal_resume_is_ordinary_but_cannot_cross_reassignment() {
        for reassign in [false, true] {
            let (r, _dir, occurrence, s, native) = settlement_runner_fixture();
            r.stop(&s.id).unwrap();
            r.finish(&s.id, native, Some(0), "").unwrap();
            if reassign { r.reassign_task(occurrence.task_id, "analyst", None).unwrap(); }
            let before = r.store.task(occurrence.task_id).unwrap();
            let resumed = r.resume(&s.id, Some("Ordinary recovery"));
            if reassign {
                assert_eq!(resumed.unwrap_err().code, "TASK_REASSIGNED");
                assert!(r.store.peek_pending(&s.id).unwrap().is_none());
                assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "cancelled");
                continue;
            }
            resumed.unwrap();
            let pending = r.store.peek_pending(&s.id).unwrap().unwrap();
            let retry = r.store.start_run(&s.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            r.store.activate_run(&s.id, retry, false, || Ok(())).unwrap();
            r.store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
            assert_eq!(r.store.task(occurrence.task_id).unwrap(), before);
            assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "cancelled");
        }
    }

    #[test]
    fn m3_review_terminal_occurrences_explicit_reassignment_is_ordinary() {
        for succeeded in [false, true] {
            let (r, _dir, occurrence, private, native) = settlement_runner_fixture();
            let project = r.store.task(occurrence.task_id).unwrap().workspace_id;
            if succeeded {
                r.store.complete_task(occurrence.task_id, Some(&private.id), "Historical success").unwrap();
            }
            r.store.finish_run(native, Some(if succeeded {0} else {1}), if succeeded {"ok"} else {"failed"}, prompts::nudge).unwrap();
            r.release_after_run(&private.id, native).unwrap();
            r.store.reconcile_routines(now_ms()).unwrap();
            let retired = r.store.routine_run(occurrence.id).unwrap().to_json();
            assert_eq!(retired["status"], if succeeded {"succeeded"} else {"failed"});
            let routine_before = r.store.routine(&occurrence.routine_id).unwrap().to_json();
            let posts = r.store.project_mail(project, true, 100).unwrap();
            r.reassign_task(occurrence.task_id, "analyst", None).unwrap();
            assert!(!r.store.task(occurrence.task_id).unwrap().auto);
            assert!(r.store.dispatch_candidate(occurrence.task_id).unwrap().is_none());
            r.store.task_action(occurrence.task_id, "start").unwrap();
            let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().expect("explicit reassignment must select");
            assert_eq!(candidate.route, DispatchRoute::Reassigned);
            assert_eq!(candidate.owner, ConversationOwner::Fresh);
            assert_ne!(candidate.session_id, private.id);
            r.queue_action("analyst", project, 0, "pause").unwrap();
            assert!(r.store.dispatch_candidate(occurrence.task_id).unwrap().is_none());
            assert!(r.store.bind_queued_task(&candidate, |_, _| "stale".into()).is_err());
            let lane = r.store.lane("analyst", project).unwrap();
            r.queue_action("analyst", project, lane.revision, "resume").unwrap();
            let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
            let worker = r.store.bind_queued_task(&candidate, |_, _| "Ordinary work".into()).unwrap();
            let pending = r.store.peek_pending(&worker.id).unwrap().unwrap();
            let retry = r.store.start_run(&worker.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            let lane = r.store.lane("analyst", project).unwrap();
            r.queue_action("analyst", project, lane.revision, "pause").unwrap();
            assert_eq!(r.store.activate_run(&worker.id, retry, false, || Ok(())).unwrap_err().code, "QUEUE_PAUSED");
            let lane = r.store.lane("analyst", project).unwrap();
            r.queue_action("analyst", project, lane.revision, "resume").unwrap();
            r.store.activate_run(&worker.id, retry, false, || Ok(())).unwrap();
            r.store.complete_task(occurrence.task_id, Some(&worker.id), "Ordinary result").unwrap();
            r.store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
            r.store.reconcile_routines(now_ms()).unwrap();
            assert_eq!(r.store.routine_run(occurrence.id).unwrap().to_json(), retired);
            assert_eq!(r.store.routine(&occurrence.routine_id).unwrap().to_json(), routine_before);
            assert_eq!(r.store.project_mail(project, true, 100).unwrap(), posts);
        }
    }

    #[test]
    fn m3_settlement_retired_reassignment_explicit_start_uses_general_queue_and_fresh_worker() {
        let (r, _dir, occurrence, private, native) = settlement_runner_fixture();
        let project = r.store.task(occurrence.task_id).unwrap().workspace_id;
        r.store.update_task(occurrence.task_id, Some(&private.id), "Work so far", None).unwrap();
        r.reassign_task(occurrence.task_id, "analyst", Some("Continue carefully")).unwrap();
        r.finish(&private.id, native, Some(0), "").unwrap();
        let retired = r.store.routine_run(occurrence.id).unwrap().to_json();
        assert_eq!(retired["status"], "cancelled");
        assert!(!r.store.task(occurrence.task_id).unwrap().auto);
        assert!(r.store.task(occurrence.task_id).unwrap().brief.contains("Work so far"));
        assert!(r.store.dispatch_candidate(occurrence.task_id).unwrap().is_none());
        let routine_before = r.store.routine(&occurrence.routine_id).unwrap().to_json();
        assert_eq!(routine_before["failures"], 0);
        let private_before = r.store.session_json(&r.store.session(&private.id).unwrap()).unwrap();

        r.store.task_action(occurrence.task_id, "start").unwrap();
        assert!(r.store.task(occurrence.task_id).unwrap().auto);
        let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap()
            .expect("explicitly restarted retired work must be dispatchable");
        assert_eq!(candidate.route, DispatchRoute::Reassigned);
        assert_eq!(candidate.owner, ConversationOwner::Fresh);
        assert_ne!(candidate.session_id, private.id);
        assert_eq!(candidate.queue_revision, Some(0));
        r.queue_action("analyst", project, 0, "pause").unwrap();
        assert!(r.store.dispatch_candidate(occurrence.task_id).unwrap().is_none());
        assert_eq!(r.store.bind_queued_task(&candidate, |_, _| "stale".into()).unwrap_err().code, "REVISION_CHANGED");
        let lane = r.store.lane("analyst", project).unwrap();
        r.queue_action("analyst", project, lane.revision, "resume").unwrap();
        let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::Reassigned);
        let worker = r.store.bind_queued_task(&candidate, |_, _| "Ordinary restarted work".into()).unwrap();
        assert_ne!(worker.id, private.id);
        assert_eq!(worker.agent_id.as_deref(), Some("analyst"));
        let pending = r.store.peek_pending(&worker.id).unwrap().unwrap();
        let retry = r.store.start_run(&worker.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let lane = r.store.lane("analyst", project).unwrap();
        r.queue_action("analyst", project, lane.revision, "pause").unwrap();
        assert_eq!(r.store.activate_run(&worker.id, retry, false,
            || -> Result<()> { panic!("paused restarted work activated") }).unwrap_err().code, "QUEUE_PAUSED");
        assert_eq!(r.resume(&worker.id, None).unwrap_err().code, "QUEUE_PAUSED");
        let lane = r.store.lane("analyst", project).unwrap();
        r.queue_action("analyst", project, lane.revision, "resume").unwrap();
        r.store.activate_run(&worker.id, retry, false, || Ok(())).unwrap();
        r.store.complete_task(occurrence.task_id, Some(&worker.id), "Ordinary work finished").unwrap();
        r.store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().to_json(), retired);
        assert_eq!(r.store.routine(&occurrence.routine_id).unwrap().to_json(), routine_before);
        assert_eq!(r.store.session_json(&r.store.session(&private.id).unwrap()).unwrap(), private_before);
        assert!(r.store.project_mail(project, true, 100).unwrap().is_empty());
    }

    #[test]
    fn m3_settlement_retired_stop_cannot_borrow_private_activation_for_general_queue() {
        let (r, _dir, occurrence, private, native) = settlement_runner_fixture();
        let project = r.store.task(occurrence.task_id).unwrap().workspace_id;
        r.stop(&private.id).unwrap();
        r.finish(&private.id, native, Some(0), "").unwrap();
        r.store.task_action(occurrence.task_id, "start").unwrap();
        let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::Standing);
        assert_ne!(candidate.session_id, private.id);
        let worker = r.store.bind_queued_task(&candidate, |_, _| "Operator restarted mission".into()).unwrap();
        let pending = r.store.peek_pending(&worker.id).unwrap().unwrap();
        let retry = r.store.start_run(&worker.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let lane = r.store.lane("writer", project).unwrap();
        r.queue_action("writer", project, lane.revision, "pause").unwrap();
        assert_eq!(r.store.activate_run(&worker.id, retry, false,
            || -> Result<()> { panic!("old private activation bypassed general Queue Pause") }).unwrap_err().code, "QUEUE_PAUSED");
        let lane = r.store.lane("writer", project).unwrap();
        r.queue_action("writer", project, lane.revision, "resume").unwrap();
        r.store.activate_run(&worker.id, retry, false, || Ok(())).unwrap();
        r.store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "cancelled");
        assert_eq!(r.store.routine(&occurrence.routine_id).unwrap().session_id.as_deref(), Some(private.id.as_str()));
    }

    fn settlement_child_release_gap() -> (Arc<Runner>, FixtureDir, RoutineRunRow, SessionRow, SessionRow) {
        let (r, dir, occurrence, parent, native) = settlement_runner_fixture();
        let child = r.store.create_session(NewSession {
            name:"A child result".into(), workspace:dir.path().to_str().unwrap().into(), origin:"launched",
            tool:"copilot".into(), permissions:"guarded".into(), parent_id:Some(parent.id.clone()),
            ..Default::default()
        }).unwrap();
        r.reserve(&child.id, false).unwrap();
        let child_run = r.store.start_run(&child.id, "start", "Child work", "guarded", "", None).unwrap();
        r.store.activate_run(&child.id, child_run, false, || Ok(())).unwrap();
        r.procs.lock().unwrap().get_mut(&child.id).unwrap().run_id = child_run;
        r.store.complete_task(occurrence.task_id, Some(&parent.id), "A report").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        r.release_after_run(&parent.id, native).unwrap();
        r.settle_run(&child.id, child_run, Some(0), "").unwrap();
        // Deterministically stop at finish's exact release-before-parent-wake boundary.
        r.release_after_run(&child.id, child_run).unwrap();
        (r, dir, occurrence, parent, child)
    }

    #[test]
    fn m3_settlement_child_release_gap_keeps_durable_join_before_acceptance() {
        let (r, _dir, occurrence, parent, _child) = settlement_child_release_gap();
        assert!(!r.is_running(&parent.id));
        assert!(r.store.session(&parent.id).unwrap().pending_prompt.is_none());
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "open");
        assert!(!r.store.task(occurrence.task_id).unwrap().reviewed);
        r.maybe_wake_parent(&parent.id).unwrap();
        let pending = r.store.peek_pending(&parent.id).unwrap().unwrap();
        assert_eq!(pending.kind, "children");
        assert!(pending.prompt.contains("A child result"));
        let saved: Value = r.store.db().query_row("SELECT pending_parts FROM sessions WHERE id=?1",
            [&parent.id], |row| row.get::<_, String>(0)).map(|v| serde_json::from_str(&v).unwrap()).unwrap();
        assert_eq!(saved[0]["context"]["Mission"]["task_id"], occurrence.task_id);
        let join = r.store.start_run(&parent.id, "children", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&parent.id, join, false, || Ok(())).unwrap();
        r.store.finish_run(join, Some(0), "ok", prompts::nudge).unwrap();
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "succeeded");
    }

    #[test]
    fn m3_settlement_late_a_child_join_cannot_attach_to_private_b() {
        let (r, _dir, occurrence, parent, _child) = settlement_child_release_gap();
        r.close_task(occurrence.task_id, "accept").unwrap();
        let routine = r.store.routine(&occurrence.routine_id).unwrap();
        let b = r.store.run_routine_now(&routine.id, routine.revision, "B", now_ms()).unwrap();
        let candidate = r.store.dispatch_candidate(b.task_id).unwrap().unwrap();
        let owner = r.store.bind_queued_task(&candidate, |_, _| "B original input".into()).unwrap();
        assert_eq!(owner.id, parent.id);
        let before = r.store.session_json(&owner).unwrap();
        r.maybe_wake_parent(&parent.id).unwrap();
        assert_eq!(r.store.session_json(&r.store.session(&owner.id).unwrap()).unwrap(), before);
        let pending = r.store.peek_pending(&owner.id).unwrap().unwrap();
        assert_eq!(pending.prompt, "B original input");
        assert!(!pending.prompt.contains("A child result"));
    }

    #[test]
    fn m3_settlement_restart_replays_durable_join_handoff_not_the_child_run() {
        let (r, dir, occurrence, parent, child) = settlement_child_release_gap();
        let store = Store::open(&dir.path().join("state")).unwrap();
        store.recover_interrupted().unwrap();
        let restarted = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        store.update_settings(&json!({"max_agents":1})).unwrap();
        restarted.reserve("test-capacity", false).unwrap();
        let before = store.run_count(&child.id).unwrap();
        restarted.tick().unwrap();
        let pending = store.peek_pending(&parent.id).unwrap().expect("restart must hand off the durable child join");
        assert_eq!(pending.kind, "children");
        assert!(pending.prompt.contains("A child result"));
        assert_eq!(store.routine_run(occurrence.id).unwrap().status, "open");
        assert_eq!(store.run_count(&child.id).unwrap(), before);
        restarted.release("test-capacity", 0);
        drop(r);
    }

    #[test]
    fn m3_settlement_round3_nested_mail_keeps_its_original_occurrence() {
        let (r, dir, a, parent, child) = settlement_child_release_gap();
        let old_grandchild = r.store.create_session(NewSession {
            name:"A grandchild".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            parent_id:Some(child.id.clone()), ..Default::default()
        }).unwrap();
        let old_run = r.store.start_run(&old_grandchild.id, "start", "Nested A", "guarded", "", None).unwrap();
        r.store.activate_run(&old_grandchild.id, old_run, false, || Ok(())).unwrap();
        r.store.finish_run(old_run, Some(0), "ok", prompts::nudge).unwrap();
        r.maybe_wake_parent(&child.id).unwrap();
        let pending = r.store.peek_pending(&child.id).unwrap().expect("nested A join");
        let join = r.store.start_run(&child.id, "children", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&child.id, join, false, || Ok(())).unwrap();
        r.store.finish_run(join, Some(0), "ok", prompts::nudge).unwrap();
        r.store.send_mail(Some(parent.workspace_id), Some("peer"), Some(&old_grandchild.id),
            "A grandchild history", "Must stay in A").unwrap();
        r.close_task(a.task_id, "accept").unwrap();
        let routine = r.store.routine(&a.routine_id).unwrap();
        let b = r.store.run_routine_now(&routine.id, routine.revision, "B", now_ms()).unwrap();
        let candidate = r.store.dispatch_candidate(b.task_id).unwrap().unwrap();
        let owner = r.store.bind_queued_task(&candidate, |_, _| "B original input".into()).unwrap();
        assert_eq!(owner.id, parent.id);
        r.maybe_wake_parent(&parent.id).unwrap();
        let pending = r.store.peek_pending(&parent.id).unwrap().unwrap();
        let native = r.store.start_run(&parent.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&parent.id, native, false, || Ok(())).unwrap();
        let b_child = child;
        let b_native = r.store.start_run(&b_child.id, "resume", "Child reused for B", "guarded", "", None).unwrap();
        r.store.activate_run(&b_child.id, b_native, false, || Ok(())).unwrap();
        let grandchild = r.store.create_session(NewSession {
            name:"B grandchild".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            parent_id:Some(b_child.id.clone()), ..Default::default()
        }).unwrap();
        let nested = r.store.start_run(&grandchild.id, "start", "Nested B", "guarded", "", None).unwrap();
        r.store.activate_run(&grandchild.id, nested, false, || Ok(())).unwrap();
        r.store.finish_run(nested, Some(0), "ok", prompts::nudge).unwrap();
        r.store.finish_run(b_native, Some(0), "ok", prompts::nudge).unwrap();
        r.maybe_wake_parent(&b_child.id).unwrap();
        let pending = r.store.peek_pending(&b_child.id).unwrap().expect("nested B join");
        let join = r.store.start_run(&b_child.id, "children", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&b_child.id, join, false, || Ok(())).unwrap();
        r.store.finish_run(join, Some(0), "ok", prompts::nudge).unwrap();
        r.maybe_wake_parent(&parent.id).unwrap();
        let pending = r.store.peek_pending(&parent.id).unwrap().expect("B child join");
        r.store.complete_task(b.task_id, Some(&parent.id), "B report").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        let join = r.store.start_run(&parent.id, "children", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&parent.id, join, false, || Ok(())).unwrap();
        r.store.finish_run(join, Some(0), "ok", prompts::nudge).unwrap();
        r.store.send_mail(Some(parent.workspace_id), Some("peer"), Some(&grandchild.id),
            "B grandchild clarification", "Must fence B").unwrap();
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(b.id).unwrap().status, "open");
        r.store.unread_mail(&grandchild, true).unwrap();
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(b.id).unwrap().status, "succeeded");
        assert_eq!(r.store.unread_direct_mail(&old_grandchild).unwrap().len(), 1);
        assert_eq!(r.store.routine_run(a.id).unwrap().reason.as_deref(), Some("operator_accepted"));
    }

    #[test]
    fn m3_settlement_round2_taskless_descendant_mail_fences_acceptance() {
        for nested in [false, true] {
            let (r, dir, occurrence, parent, child) = settlement_child_release_gap();
            r.maybe_wake_parent(&parent.id).unwrap();
            let pending = r.store.peek_pending(&parent.id).unwrap().unwrap();
            let join = r.store.start_run(&parent.id, "children", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            r.store.activate_run(&parent.id, join, false, || Ok(())).unwrap();
            r.store.finish_run(join, Some(0), "ok", prompts::nudge).unwrap();
            let recipient = if nested {
                r.store.create_session(NewSession {
                    name:"Nested compatibility child".into(), workspace:dir.path().to_str().unwrap().into(),
                    origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
                    parent_id:Some(child.id.clone()), ..Default::default()
                }).unwrap()
            } else { child };
            r.store.send_mail(Some(parent.workspace_id), Some("peer"), Some(&recipient.id),
                "Required child clarification", "Unread direct child mail").unwrap();
            let budget = r.store.message_budget_context(&recipient).unwrap();
            r.store.reconcile_routines(now_ms()).unwrap();
            assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "open");
            assert!(!r.store.task(occurrence.task_id).unwrap().reviewed);
            assert_eq!(r.store.message_budget_context(&recipient).unwrap(), budget);
            assert_eq!(r.store.unread_mail(&recipient, true).unwrap().len(), 1);
            r.store.reconcile_routines(now_ms()).unwrap();
            assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "succeeded");
        }
    }

    #[test]
    fn m3_settlement_round2_reused_child_captures_each_parent_occurrence() {
        let (r, dir, a, parent, child) = settlement_child_release_gap();
        let historical = r.store.create_session(NewSession {
            name:"A-only compatibility child".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            parent_id:Some(parent.id.clone()), ..Default::default()
        }).unwrap();
        r.store.send_mail(Some(parent.workspace_id), Some("peer"), Some(&historical.id),
            "A-only mail", "Must not fence unrelated occurrence B").unwrap();
        r.close_task(a.task_id, "accept").unwrap();
        let routine = r.store.routine(&a.routine_id).unwrap();
        let b = r.store.run_routine_now(&routine.id, routine.revision, "B", now_ms()).unwrap();
        let candidate = r.store.dispatch_candidate(b.task_id).unwrap().unwrap();
        let owner = r.store.bind_queued_task(&candidate, |_, _| "B original input".into()).unwrap();
        assert_eq!(owner.id, parent.id);
        r.maybe_wake_parent(&parent.id).unwrap();
        assert_eq!(r.store.peek_pending(&parent.id).unwrap().unwrap().prompt, "B original input");
        let pending = r.store.peek_pending(&parent.id).unwrap().unwrap();
        let native = r.store.start_run(&parent.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&parent.id, native, false, || Ok(())).unwrap();
        let again = r.store.start_run(&child.id, "resume", "Child work for B", "guarded", "", None).unwrap();
        r.store.activate_run(&child.id, again, false, || Ok(())).unwrap();
        r.store.complete_task(b.task_id, Some(&parent.id), "B report").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        r.store.finish_run(again, Some(0), "ok", prompts::nudge).unwrap();
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(b.id).unwrap().status, "open");
        r.maybe_wake_parent(&parent.id).unwrap();
        let pending = r.store.peek_pending(&parent.id).unwrap().expect("reused child must hand off B's join");
        assert_eq!(pending.kind, "children");
        let saved: Value = r.store.db().query_row("SELECT pending_parts FROM sessions WHERE id=?1",
            [&parent.id], |row| row.get::<_, String>(0)).map(|v| serde_json::from_str(&v).unwrap()).unwrap();
        assert_eq!(saved[0]["context"]["Mission"]["task_id"], b.task_id);
        let join = r.store.start_run(&parent.id, "children", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&parent.id, join, false, || Ok(())).unwrap();
        r.store.finish_run(join, Some(0), "ok", prompts::nudge).unwrap();
        r.store.reconcile_routines(now_ms()).unwrap();
        assert_eq!(r.store.routine_run(b.id).unwrap().status, "succeeded");
        assert_eq!(r.store.routine_run(a.id).unwrap().reason.as_deref(), Some("operator_accepted"));
        assert_eq!(r.store.unread_direct_mail(&historical).unwrap().len(), 1);
    }

    #[test]
    fn m3_settlement_round2_restart_hands_off_interrupted_taskless_child() {
        let (r, dir, occurrence, parent, native) = settlement_runner_fixture();
        let child = r.store.create_session(NewSession {
            name:"Interrupted compatibility child".into(), workspace:dir.path().to_str().unwrap().into(),
            origin:"launched", tool:"copilot".into(), permissions:"guarded".into(),
            parent_id:Some(parent.id.clone()), ..Default::default()
        }).unwrap();
        let child_run = r.store.start_run(&child.id, "start", "Child work", "guarded", "", None).unwrap();
        r.store.activate_run(&child.id, child_run, false, || Ok(())).unwrap();
        r.store.complete_task(occurrence.task_id, Some(&parent.id), "Parent report").unwrap();
        r.store.finish_run(native, Some(0), "ok", prompts::nudge).unwrap();
        r.release_after_run(&parent.id, native).unwrap();
        let store = Store::open(&dir.path().join("state")).unwrap();
        let interrupted = store.recover_interrupted().unwrap();
        assert!(interrupted.contains(&child.id));
        let restarted = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        store.update_settings(&json!({"max_agents":1})).unwrap();
        restarted.reserve("test-capacity", false).unwrap();
        restarted.tick().unwrap();
        let pending = store.peek_pending(&parent.id).unwrap().expect("interrupted child must hand off its durable join");
        assert_eq!(pending.kind, "children");
        assert!(pending.prompt.contains("Interrupted compatibility child"));
        let saved: Value = store.db().query_row("SELECT pending_parts FROM sessions WHERE id=?1",
            [&parent.id], |row| row.get::<_, String>(0)).map(|v| serde_json::from_str(&v).unwrap()).unwrap();
        assert_eq!(saved[0]["context"]["Mission"]["task_id"], occurrence.task_id);
        assert_eq!(store.session(&child.id).unwrap().waiting.as_deref(), Some("interrupted"));
        assert_eq!(store.run(child_run).unwrap().outcome.as_deref(), Some("interrupted"));
        assert_eq!(store.run_count(&child.id).unwrap(), 1);
        assert_eq!(store.routine_run(occurrence.id).unwrap().status, "open");
        restarted.release("test-capacity", 0);
    }

    #[test]
    fn m3_settlement_mail_arriving_after_native_exit_is_held_on_next_tick() {
        let (r, _dir, occurrence, parent, native) = settlement_runner_fixture();
        r.store.complete_task(occurrence.task_id, Some(&parent.id), "Reported").unwrap();
        r.finish(&parent.id, native, Some(0), "").unwrap();
        r.store.db().execute("INSERT INTO message_budgets(scope,used,allowance) VALUES(?1,10,10)",
            [format!("mission:{}", occurrence.task_id)]).unwrap();
        r.store.send_mail(Some(parent.workspace_id), Some("peer"), Some(&parent.id),
            "After native exit", "Relevant direct clarification").unwrap();
        r.tick().unwrap();
        assert_eq!(r.store.routine_run(occurrence.id).unwrap().status, "open");
        assert!(!r.store.task(occurrence.task_id).unwrap().reviewed);
        assert_eq!(r.store.session(&parent.id).unwrap().waiting.as_deref(), Some("message_budget"));
        let budget = r.store.task_message_budget(occurrence.task_id).unwrap();
        assert_eq!(budget["used"], 10);
        assert_eq!(budget["limit"], 10);
        assert!(!r.is_running(&parent.id));
    }

    #[test]
    fn m3_queue_busy_controls_revisions_and_project_scope() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        assert_eq!(r.store.lane("writer", a.workspace_id).unwrap().revision, 0);
        let s = queue_bind(&r, &a);
        let lane = r.store.lane("writer", a.workspace_id).unwrap();
        assert_eq!(lane.revision, 1);
        let busy_rotation = r.queue_action("writer", a.workspace_id, lane.revision, "fresh_next");
        assert_eq!(busy_rotation.unwrap_err().code, "QUEUE_BUSY");
        r.store.take_pending(&s.id).unwrap();
        r.store.complete_task(a.id, Some(&s.id), "done").unwrap();
        r.reserve(&s.id, true).unwrap();
        assert_eq!(r.queue_action("writer", a.workspace_id, lane.revision, "fresh_next").unwrap_err().code, "QUEUE_BUSY");
        r.release(&s.id, 0);
        r.store.queue_operator_message(&s.id, "continue A", false, |_| "continue A".into()).unwrap();
        assert_eq!(r.queue_action("writer", a.workspace_id, lane.revision, "fresh_next").unwrap_err().code, "QUEUE_BUSY");
        r.store.db().execute("DELETE FROM operator_messages WHERE session_id=?1", [&s.id]).unwrap();
        r.queue_action("writer", a.workspace_id, lane.revision, "fresh_next").unwrap();
        assert_eq!(r.queue_action("writer", a.workspace_id, lane.revision, "pause").unwrap_err().code, "REVISION_CHANGED");
        assert!(r.store.meta(&format!("conversation-route:{}", s.id)).unwrap().is_some());
        r.store.set_pending(&s.id, "nudge", "stale A", false).unwrap();
        assert!(!r.store.sessions_with_pending().unwrap().iter().any(|old| old.id == s.id));
        let revision = r.store.lane("writer", a.workspace_id).unwrap().revision;
        r.queue_action("writer", a.workspace_id, revision, "pause").unwrap();
        let other = dir.path().join("other");
        std::fs::create_dir(&other).unwrap();
        let b = queue_task(&r, &other, "B");
        assert_ne!(queue_bind(&r, &b).id, s.id);
        assert!(r.store.lane("writer", a.workspace_id).unwrap().paused);
        let paused = r.store.lane("writer", a.workspace_id).unwrap();
        r.queue_action("writer", a.workspace_id, paused.revision, "pause").unwrap();
        assert_eq!(r.store.lane("writer", a.workspace_id).unwrap().revision, paused.revision);
    }

    #[test]
    fn m3_queue_atomic_revalidation_and_no_arbitrary_adoption() {
        let (r, dir) = queue_fixture();
        let arbitrary = launched(&r.store, dir.path(), None);
        let a = queue_task(&r, dir.path(), "A");
        let candidate = r.store.dispatch_candidate(a.id).unwrap().unwrap();
        r.store.edit_task(a.id, &json!({"brief":"changed"}), "operator").unwrap();
        assert!(r.store.bind_queued_task(&candidate, |_, _| "stale".into()).is_err());
        assert!(r.store.task(a.id).unwrap().owner_session.is_none());
        assert_eq!(r.store.sessions().unwrap().len(), 1);
        let candidate = r.store.dispatch_candidate(a.id).unwrap().unwrap();
        let s = r.store.bind_queued_task(&candidate, |_, _| "current".into()).unwrap();
        assert_ne!(s.id, arbitrary.id);
        assert!(r.store.bind_queued_task(&candidate, |_, _| "duplicate".into()).is_err());
        assert_eq!(r.store.peek_pending(&s.id).unwrap().unwrap().prompt, "current");
        let b = queue_task(&r, dir.path(), "B");
        assert!(r.store.dispatch_candidate(b.id).unwrap().is_none());
        assert!(r.store.task(b.id).unwrap().owner_session.is_none());
    }

    #[test]
    fn m3_queue_reservation_wins_before_store_binding() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let s = queue_bind(&r, &a);
        r.store.take_pending(&s.id).unwrap();
        r.store.complete_task(a.id, Some(&s.id), "done").unwrap();
        let b = queue_task(&r, dir.path(), "B");
        let candidate = r.store.dispatch_candidate(b.id).unwrap().unwrap();
        r.reserve(&s.id, false).unwrap();
        r.procs.lock().unwrap().get_mut(&s.id).unwrap().draining = true;
        assert!(!r.dispatch_task(candidate).unwrap());
        assert!(r.store.task(b.id).unwrap().owner_session.is_none());
        r.release(&s.id, 0);
    }

    #[test]
    fn m3_queue_private_routine_fresh_noop_and_busy_revision() {
        let (r, dir) = queue_fixture();
        let routine = r.store.create_routine(&json!({
            "name":"private", "workspace":dir.path().to_string_lossy(), "agent":"writer",
            "mission":{"title":"routine work","brief":"do routine work","done_when":"done"}, "repeat":{"kind":"interval","every_minutes":5},
            "conversation":"continue"
        }), now_ms(), &crate::clock::local::OsLocalZone).unwrap();
        assert_eq!(r.fresh_routine(&routine.id, routine.revision).unwrap().revision, routine.revision);
        let occurrence = r.store.run_routine_now(&routine.id, routine.revision, "one", now_ms()).unwrap();
        let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::RoutineContinue);
        let s = r.store.bind_queued_task(&candidate, |_, _| "routine".into()).unwrap();
        assert!(r.store.lane("writer", routine.workspace_id).unwrap().session_id.is_none());
        assert_eq!(r.fresh_routine(&routine.id, routine.revision).unwrap_err().code, "ROUTINE_BUSY");
        r.store.take_pending(&s.id).unwrap();
        r.store.complete_task(occurrence.task_id, Some(&s.id), "done").unwrap();
        r.reserve(&s.id, true).unwrap();
        assert_eq!(r.fresh_routine(&routine.id, routine.revision).unwrap_err().code, "ROUTINE_BUSY");
        r.release(&s.id, 0);
        let fresh = r.fresh_routine(&routine.id, routine.revision).unwrap();
        assert!(fresh.session_id.is_none());
        assert_eq!(fresh.revision, routine.revision + 1);
        assert_eq!(r.fresh_routine(&routine.id, routine.revision).unwrap_err().code, "REVISION_CHANGED");
    }

    #[test]
    fn m3_queue_reassignment_cannot_borrow_previous_activation() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "A");
        let s = queue_bind(&r, &task);
        r.store.take_pending(&s.id).unwrap();
        let run = r.store.start_run(&s.id, "start", "A", "guarded", "", None).unwrap();
        r.store.activate_run(&s.id, run, false, || Ok(())).unwrap();
        r.store.finish_run(run, Some(0), "ok", prompts::nudge).unwrap();
        r.reassign_task(task.id, "writer", None).unwrap();
        let candidate = r.store.dispatch_candidate(task.id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::Reassigned);
        let reassigned = r.store.bind_queued_task(&candidate, |_, _| "new assignment".into()).unwrap();
        let lane = r.store.lane("writer", task.workspace_id).unwrap();
        r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
        assert_eq!(r.resume(&reassigned.id, None).unwrap_err().code, "QUEUE_PAUSED");
        assert_eq!(r.open_terminal(&reassigned.id).unwrap_err().code, "QUEUE_PAUSED");
    }

    #[test]
    fn m3_queue_retired_history_can_resume_explicitly_but_not_automatically() {
        let (r, dir) = queue_fixture();
        let t = queue_task(&r, dir.path(), "A");
        let s = queue_bind(&r, &t);
        r.store.take_pending(&s.id).unwrap();
        let run = r.store.start_run(&s.id, "start", "A", "guarded", "", None).unwrap();
        r.store.activate_run(&s.id, run, false, || Ok(())).unwrap();
        r.store.complete_task(t.id, Some(&s.id), "done").unwrap();
        r.store.finish_run(run, Some(0), "ok", prompts::nudge).unwrap();
        let lane = r.store.lane("writer", t.workspace_id).unwrap();
        r.queue_action("writer", t.workspace_id, lane.revision, "fresh_next").unwrap();
        r.store.set_pending(&s.id, "nudge", "stale automatic nudge", false).unwrap();
        assert!(!r.store.sessions_with_pending().unwrap().iter().any(|row| row.id == s.id));
        r.resume(&s.id, Some("answer about A")).unwrap();
        assert!(r.store.sessions_with_pending().unwrap().iter().any(|row| row.id == s.id));
    }

    #[test]
    fn m3_queue_later_stop_wins_over_paused_startup_rejection() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "A");
        let s = queue_bind(&r, &task);
        r.reserve(&s.id, false).unwrap();
        let pending = r.store.peek_pending(&s.id).unwrap().unwrap();
        let run = r.store.start_run(&s.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let lane = r.store.lane("writer", task.workspace_id).unwrap();
        r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
        let denied = r.store.activate_run(&s.id, run, false, || Ok(())).unwrap_err();
        r.stop(&s.id).unwrap();
        r.reject_startup(run, denied, std::path::Path::new("unused"));
        assert_eq!(r.store.session(&s.id).unwrap().state, "stopped");
        assert!(r.store.peek_pending(&s.id).unwrap().is_none());
        r.release(&s.id, 0);
    }

    #[test]
    fn m3_queue_pause_restore_is_idempotent() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "A");
        let s = queue_bind(&r, &task);
        let pending = r.store.peek_pending(&s.id).unwrap().unwrap();
        let run = r.store.start_run(&s.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let lane = r.store.lane("writer", task.workspace_id).unwrap();
        r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
        let error = r.store.activate_run(&s.id, run, false, || Ok(())).unwrap_err();
        r.reject_startup(run, error, std::path::Path::new("unused"));
        r.store.restore_run_pending(run).unwrap();
        assert_eq!(r.store.peek_pending(&s.id).unwrap().unwrap().prompt, "original A prompt");
    }

    #[test]
    fn m3_queue_fresh_manual_claims_remain_compatible() {
        let (r, dir) = queue_fixture();
        r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap();
        let a = queue_task(&r, dir.path(), "A");
        let s = queue_bind(&r, &a);
        let b = queue_task(&r, dir.path(), "B");
        assert!(matches!(r.store.claim_task(b.id, &s.id).unwrap(), ClaimOutcome::Claimed));
    }

    #[test]
    fn m3_queue_competing_binders_and_claims_leave_no_half_bound_work() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let b = queue_task(&r, dir.path(), "B");
        let candidates = [r.store.dispatch_candidate(a.id).unwrap().unwrap(), r.store.dispatch_candidate(b.id).unwrap().unwrap()];
        let barrier = Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = candidates.into_iter().map(|candidate| {
            let store = r.store.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store.bind_queued_task(&candidate, |t, _| t.title.clone())
            })
        }).collect();
        barrier.wait();
        let results: Vec<_> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        assert_eq!(results.iter().filter(|v| v.is_ok()).count(), 1);
        assert_eq!(r.store.sessions().unwrap().len(), 1);
        assert_eq!(r.store.tasks().unwrap().iter().filter(|t| t.owner_session.is_some()).count(), 1);
        let unbound = r.store.tasks().unwrap().into_iter().find(|t| t.owner_session.is_none()).unwrap();
        assert!(r.store.dispatch_candidate(unbound.id).unwrap().is_none());
        r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap();
        let candidate = r.store.dispatch_candidate(unbound.id).unwrap().unwrap();
        let manual = launched(&r.store, dir.path(), None);
        r.store.claim_task(unbound.id, &manual.id).unwrap();
        assert!(r.store.bind_queued_task(&candidate, |_, _| "stale".into()).is_err());
        assert_eq!(r.store.sessions().unwrap().len(), 2);
    }

    #[test]
    fn round3_deferred_mail_and_busy_inbox_hold_original_authority() {
        for kind in ["mail","message"] {
            for drift in ["none","profile","default","mcp"] {
                let (r,dir)=queue_fixture();
                r.store.update_settings(&json!({"copilot_path":dir.path().join("missing.exe")})).unwrap();
                let target=r.store.create_session(NewSession{
                    name:"Previously unstamped reusable recipient".into(),workspace:dir.path().to_string_lossy().into(),
                    origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),
                    ..Default::default()
                }).unwrap();
                r.store.take_pending(&target.id).unwrap();
                let run=r.store.start_run(&target.id,"start","Existing turn","guarded","",None).unwrap();
                r.store.activate_run(&target.id,run,false,||Ok(())).unwrap();
                assert!(r.store.meta(&format!("approved-work:session:{}",target.id)).unwrap().is_none());
                let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
                Store::with_mutation_authority(Some(scope),|| {
                    if kind=="mail" {
                        r.store.send_mail(Some(target.workspace_id),None,Some(&target.id),"Directed","Original instruction")?;
                    } else {
                        r.store.queue_operator_message(&target.id,"Original instruction",false,|m|m.join("\n"))?;
                    }
                    Ok(())
                }).unwrap();
                match drift {
                    "profile"=>{r.store.update_agent("writer",&json!({"permissions":"autopilot"}),"operator").unwrap();},
                    "default"=>{r.store.update_settings(&json!({"default_model":"new-model"})).unwrap();},
                    "mcp"=>{r.store.update_agent("writer",&json!({"mcp_off":["changed"]}),"operator").unwrap();},
                    _=>{}
                }
                r.settle_run(&target.id,run,Some(0),"").unwrap();
                let other=queue_task(&r,dir.path(),"Unrelated ordinary task");
                if let Err(error)=r.tick() { assert_eq!(error.code,"BAD_REQUEST","only the intentional missing CLI may fail"); }
                if drift=="none" {
                    assert!(r.store.peek_pending(&target.id).unwrap().is_some(),"valid deferred input materializes");
                    assert!(r.store.meta(&format!("approved-work:session:{}",target.id)).unwrap().is_some(),
                        "input authority must transfer to the native pending release");
                } else {
                    assert_eq!(r.store.runs(&target.id).unwrap().len(),1,"no new stale native receipt: {kind}/{drift}");
                    assert_eq!(r.store.session(&target.id).unwrap().waiting.as_deref(),Some("approval_context"),
                        "hold {kind}/{drift} before materialization");
                }
                assert!(r.store.task(other.id).unwrap().owner_session.is_some(),"held input cannot starve ordinary work");
                if drift=="mcp" {
                    r.store.queue_operator_resume(&target.id,"Explicit recovery","Use the original queued input under the current profile").unwrap();
                    r.store.inbox_to_pending(&target.id,|m|m.join("\n")).unwrap();
                    let pending=r.store.peek_pending(&target.id).unwrap().unwrap();
                    let fresh=r.store.start_run(&target.id,"resume",&pending.prompt,"guarded","",Some(&pending)).unwrap();
                    r.store.activate_run(&target.id,fresh,false,||Ok(())).unwrap();
                    if kind=="mail" {
                        assert_eq!(r.store.take_tool_messages(&target.id,Some(fresh)).unwrap().0.len(),1,
                            "explicit same-assignment recovery must remain usable");
                    } else {assert!(pending.prompt.contains("Original instruction"));}
                }
                r.shutdown();
            }
        }
    }

    #[test]
    fn round3_stamped_input_cannot_enter_an_uncovered_running_turn() {
        let (r,dir)=queue_fixture();
        let target=r.store.create_session(NewSession{name:"Running".into(),workspace:dir.path().to_string_lossy().into(),
            origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),agent_id:Some("writer".into()),..Default::default()}).unwrap();
        r.store.take_pending(&target.id).unwrap();
        let run=r.store.start_run(&target.id,"start","Work","guarded","",None).unwrap();
        r.store.activate_run(&target.id,run,false,||Ok(())).unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        Store::with_mutation_authority(Some(scope),||{
            r.store.send_mail(Some(target.workspace_id),None,Some(&target.id),"Covered","COVERED_MAIL")?;
            r.store.send_mail(Some(target.workspace_id),None,None,"Covered channel","COVERED_CHANNEL")?;
            r.store.queue_operator_message(&target.id,"COVERED_MESSAGE",false,|m|m.join("\n"))
        }).unwrap();
        let (mail,messages)=r.store.take_tool_messages(&target.id,Some(run)).unwrap();
        assert_eq!(mail.len(),2,"covered directed and channel mail retains normal delivery");
        assert_eq!(messages,["COVERED_MESSAGE"]);
        r.store.update_agent("writer",&json!({"mcp_off":["changed-after-release"]}),"operator").unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        Store::with_mutation_authority(Some(scope),||{
            r.store.send_mail(Some(target.workspace_id),None,Some(&target.id),"Later ceiling","MAIL_BOUND")?;
            r.store.send_mail(Some(target.workspace_id),None,None,"Later channel","CHANNEL_BOUND")?;
            r.store.queue_operator_message(&target.id,"MESSAGE_BOUND",false,|m|m.join("\n"))
        }).unwrap();
        let (mail,messages)=r.store.take_tool_messages(&target.id,Some(run)).unwrap();
        assert!(mail.is_empty() && messages.is_empty(),"newly approved input cannot borrow an older running ceiling");
        assert_eq!(r.store.unread_mail(&r.store.session(&target.id).unwrap(),false).unwrap().len(),2);
        assert!(r.store.has_operator_messages(&target.id).unwrap());
    }

    #[test]
    fn round3_unavailable_unrelated_directory_does_not_block_ordinary_activation() {
        for directory_grant in [false,true] {
            let (r,dir)=queue_fixture();
            let unrelated=dir.path().join("unrelated-project");
            std::fs::create_dir(&unrelated).unwrap();
            let workspace=r.store.workspace_id(unrelated.to_str().unwrap()).unwrap();
            if directory_grant {
                let approval=r.store.request_approval(NewApproval{
                    scope_kind:"dir_access".into(),target:unrelated.to_string_lossy().into(),
                    workspace_id:Some(workspace),reason:"Unrelated dependency".into(),
                    session_id:None,task_id:None,agent_id:None,minutes:None
                }).unwrap();
                r.store.decide_approval(&approval.id,&approval.decision_id,ApprovalDecision::Approve{
                    expires_at:None,max_uses:None,add_to_project_dirs:false
                },now_ms()).unwrap();
            }
            std::fs::remove_dir(&unrelated).unwrap();
            let task=queue_task(&r,dir.path(),"Unrelated ordinary control");
            let target=queue_bind(&r,&task);
            let pending=r.store.peek_pending(&target.id).unwrap().unwrap();
            let run=r.store.start_run(&target.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
            let mut released=false;
            r.store.activate_run(&target.id,run,false,||{released=true;Ok(())}).unwrap();
            assert!(released,"private equality must encode unrelated unavailability, not acquire a launch dependency");
            if directory_grant {
                assert!(r.store.effective_grants_for_run(&target.id,None,workspace,None,now_ms()).is_err(),
                    "the same unavailable grant must still fail closed when it actually applies");
            }
        }
    }

    #[test]
    fn round3_deferred_input_rechecks_release_and_assignment_handoff() {
        let (r,dir)=queue_fixture();
        let task=queue_task(&r,dir.path(),"Recipient");
        let target=queue_bind(&r,&task);
        let pending=r.store.peek_pending(&target.id).unwrap().unwrap();
        let run=r.store.start_run(&target.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&target.id,run,false,||Ok(())).unwrap();
        r.store.complete_task(task.id,Some(&target.id),"Initial completion").unwrap();
        r.settle_run(&target.id,run,Some(0),"").unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        Store::with_mutation_authority(Some(scope),|| {
            r.store.send_mail(Some(target.workspace_id),None,Some(&task.code()),"Exact assignment","Original input")?;
            Ok(())
        }).unwrap();
        assert!(r.store.queue_mail_wake(&target.id).unwrap());
        let pending=r.store.peek_pending(&target.id).unwrap().unwrap();
        let fresh=r.store.start_run(&target.id,"resume",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.update_agent("writer",&json!({"mcp_off":["after-materialization"]}),"operator").unwrap();
        let mut released=false;
        assert_eq!(r.store.activate_run(&target.id,fresh,false,||{released=true;Ok(())}).unwrap_err().code,
            "APPROVAL_CONTEXT_CHANGED");
        assert!(!released);
        r.store.end_run(fresh,None,"held").unwrap();
        r.store.reassign_task(task.id,"writer",None,"operator",|_|SessionClose::Keep).unwrap();
        let next=queue_bind(&r,&r.store.task(task.id).unwrap());
        assert_ne!(next.id,target.id);
        let pending=r.store.peek_pending(&next.id).unwrap().unwrap();
        let run=r.store.start_run(&next.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&next.id,run,false,||Ok(())).unwrap();
        assert!(r.store.take_tool_messages(&next.id,Some(run)).unwrap().0.is_empty(),
            "deferred instructions for a former assignment cannot transfer implicitly");
    }

    #[test]
    fn round3_quiescent_standing_handoff_replaces_only_former_ceiling() {
        let (r,dir)=queue_fixture();
        r.store.update_settings(&json!({"copilot_path":dir.path().join("missing.exe")})).unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        let first=Store::with_mutation_authority(Some(scope),||Ok(queue_task(&r,dir.path(),"Stamped first"))).unwrap();
        let owner=queue_bind(&r,&first);
        let pending=r.store.peek_pending(&owner.id).unwrap().unwrap();
        let run=r.store.start_run(&owner.id,"start",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&owner.id,run,false,||Ok(())).unwrap();
        r.store.complete_task(first.id,Some(&owner.id),"Done").unwrap();
        r.settle_run(&owner.id,run,Some(0),"").unwrap();
        let ordinary=queue_task(&r,dir.path(),"Ordinary next");
        let candidate=r.store.dispatch_candidate(ordinary.id).unwrap().unwrap();
        assert_eq!(candidate.session_id,owner.id,"exercise actual standing reuse");
        if let Err(error)=r.dispatch_task(candidate) { assert_eq!(error.code,"BAD_REQUEST"); }
        assert_eq!(r.store.session(&owner.id).unwrap().waiting.as_deref(),Some("failed"),
            "launch_reserved must reach the intentional missing CLI, not an old authority hold");
        assert!(r.store.meta(&format!("approved-work:session:{}",owner.id)).unwrap().is_none());
        r.store.queue_operator_resume(&owner.id,"Retry ordinary work after intentional missing CLI","").unwrap();
        let pending=r.store.peek_pending(&owner.id).unwrap().unwrap();
        let run=r.store.start_run(&owner.id,"resume",&pending.prompt,"guarded","",Some(&pending)).unwrap();
        r.store.activate_run(&owner.id,run,false,||Ok(())).unwrap();
        r.store.complete_task(ordinary.id,Some(&owner.id),"Ordinary done").unwrap();
        r.settle_run(&owner.id,run,Some(0),"").unwrap();
        let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();scope["approved"]=json!(true);
        let third=Store::with_mutation_authority(Some(scope),||Ok(queue_task(&r,dir.path(),"Stamped third"))).unwrap();
        let next=queue_bind(&r,&third);
        assert_eq!(next.id,owner.id);
        r.store.update_agent("writer",&json!({"mcp_off":["changed"]}),"operator").unwrap();
        assert!(r.store.hold_stale_authorized_work("session",&owner.id).unwrap(),
            "handoff cleanup must not erase the new stamped task's ceiling");
        r.shutdown();
    }

    #[test]
    fn round2_due_and_pending_authority_drift_is_held_without_starvation() {
        for kind in ["schedule","session","mission"] {
            for drift in ["agent","default","mcp","workspace"] {
                if drift=="workspace" && !cfg!(windows) { continue; }
                let (r,dir)=queue_fixture();
                #[cfg(windows)]
                let exe=PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
                #[cfg(not(windows))]
                let exe=PathBuf::from("/bin/false");
                r.store.update_settings(&json!({"copilot_path":exe})).unwrap();
                let project=dir.path().join("approved");
                let replacement=dir.path().join("replacement");
                std::fs::create_dir(&project).unwrap();
                std::fs::create_dir(&replacement).unwrap();
                let mut scope=Store::mutation_authority_in(&r.store.db()).unwrap();
                scope["approved"]=json!(true);
                scope["operands"]=json!([[project,Store::canonical_folder(project.to_str().unwrap()).unwrap()]]);
                let mut scheduled=None;
                let mut pending=None;
                let mut mission=None;
                Store::with_mutation_authority(Some(scope),|| {
                    match kind {
                        "schedule" => {
                            scheduled=Some(r.store.create_schedule(NewSchedule {
                                name:"Approved later".into(),prompt:"Work".into(),workspace:project.to_string_lossy().into(),
                                spec:json!({"kind":"interval","every":"5m"}),tool:None,model:None,permissions:None,
                                made_by:Some("operator".into()),creator_session:None,agent_id:Some("writer".into()),
                                ..Default::default()
                            })?.id);
                        },
                        "session" => {
                            pending=Some(r.store.create_session(NewSession {
                                name:"Approved pending".into(),workspace:project.to_string_lossy().into(),
                                origin:"launched",tool:"copilot".into(),permissions:"guarded".into(),
                                agent_id:Some("writer".into()),prompt:Some("Work".into()),..Default::default()
                            })?.id);
                        },
                        _ => {
                            mission=Some(r.store.create_tasks(vec![NewTask {
                                workspace:project.to_string_lossy().into(),title:"Approved queued".into(),
                                auto:true,priority:"p2".into(),agent_id:Some("writer".into()),..Default::default()
                            }])?.remove(0).id);
                        }
                    }
                    Ok(())
                }).unwrap();
                match drift {
                    "agent" => { r.store.update_agent("writer",&json!({"permissions":"autopilot"}),"operator").unwrap(); },
                    "default" => { r.store.update_settings(&json!({"default_permissions":"autopilot"})).unwrap(); },
                    "mcp" => { r.store.update_agent("writer",&json!({"mcp_off":["private"]}),"operator").unwrap(); },
                    _ => {
                        #[cfg(windows)] {
                            std::fs::remove_dir(&project).unwrap();
                            assert!(quiet_test_command("cmd").args(["/c","mklink","/J"])
                                .arg(&project).arg(&replacement).output().unwrap().status.success());
                        }
                    }
                }
                if let Some(id)=&scheduled { r.store.db().execute("UPDATE schedules SET next_run_at=0 WHERE id=?1",[id]).unwrap(); }
                let unrelated=queue_task(&r,dir.path(),"Unrelated operator work");
                r.tick().unwrap();
                if let Some(id)=&scheduled {
                    assert!(!r.store.sessions().unwrap().iter().any(|s|s.schedule_id.as_ref()==Some(id)),
                        "stale due authority must be rejected before creating a worker: {drift}");
                    assert!(!r.store.schedule(id).unwrap().enabled);
                }
                if let Some(id)=&pending {
                    assert!(r.store.runs(id).unwrap().is_empty(),"stale pending authority released: {drift}");
                    assert_eq!(r.store.session(id).unwrap().waiting.as_deref(),Some("approval_context"));
                }
                if let Some(id)=mission {
                    assert!(r.store.task(id).unwrap().owner_session.is_none(),"stale mission was bound: {drift}");
                }
                assert!(r.store.task(unrelated.id).unwrap().owner_session.is_some(),
                    "one held item must not starve unrelated dispatch");
                r.shutdown();
                #[cfg(windows)] if drift=="workspace" { std::fs::remove_dir(&project).unwrap(); }
            }
        }
    }

    #[test]
    fn m3_queue_changed_defaults_templates_assignment_and_mode_are_revalidated() {
        for change in ["settings", "template", "mode", "assignment", "default_agent"] {
            let (r, dir) = queue_fixture();
            let mut t = queue_task(&r, dir.path(), "A");
            if change == "default_agent" {
                r.store.db().execute("UPDATE tasks SET agent_id=NULL WHERE id=?1", [t.id]).unwrap();
                t = r.store.task(t.id).unwrap();
            }
            let candidate = r.store.dispatch_candidate(t.id).unwrap().unwrap();
            match change {
                "settings" => { r.store.update_settings(&json!({"default_model":"new-model"})).unwrap(); }
                "template" => { r.store.update_agent("writer", &json!({"instructions":"changed template"}), "operator").unwrap(); }
                "mode" => { r.store.update_agent("writer", &json!({"mode":"fresh"}), "operator").unwrap(); }
                "assignment" => { r.reassign_task(t.id, "coder", None).unwrap(); }
                "default_agent" => { r.store.update_settings(&json!({"default_agent":"writer"})).unwrap(); }
                _ => unreachable!(),
            }
            assert!(r.store.bind_queued_task(&candidate, |_, _| "stale".into()).is_err(), "{change}");
            assert!(r.store.task(t.id).unwrap().owner_session.is_none(), "{change}");
            assert!(r.store.sessions().unwrap().is_empty(), "{change}");
        }
    }

    #[test]
    fn m3_queue_harness_rotation_respects_old_reservation_and_preserves_history() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "A");
        let old = queue_bind(&r, &a);
        r.store.take_pending(&old.id).unwrap();
        r.store.complete_task(a.id, Some(&old.id), "done").unwrap();
        r.store.update_agent("writer", &json!({"tool":"agency","model":"new-model","permissions":"read-only"}), "operator").unwrap();
        let b = queue_task(&r, dir.path(), "B");
        let candidate = r.store.dispatch_candidate(b.id).unwrap().unwrap();
        assert_ne!(candidate.session_id, old.id);
        r.reserve(&old.id, true).unwrap();
        assert!(!r.dispatch_task(candidate.clone()).unwrap());
        assert!(r.store.task(b.id).unwrap().owner_session.is_none());
        assert!(!r.is_running(&candidate.session_id));
        r.release(&old.id, 0);
        let new = r.store.bind_queued_task(&candidate, |_, _| "B".into()).unwrap();
        assert_ne!(new.id, old.id);
        assert_eq!(new.tool, "agency");
        assert_eq!(new.model.as_deref(), Some("new-model"));
        assert_eq!(new.permissions, "read-only");
        assert_eq!(r.store.session(&old.id).unwrap().task_id, Some(a.id));
        assert_eq!(r.store.lane("writer", b.workspace_id).unwrap().revision, 2);
        assert!(r.store.meta(&format!("conversation-route:{}", old.id)).unwrap().is_some());
    }

    #[test]
    fn m3_queue_override_pause_and_team_routine_exemptions() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "override");
        r.store.edit_task(a.id, &json!({"tool":"agency"}), "operator").unwrap();
        let candidate = r.store.dispatch_candidate(a.id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::HarnessOverride);
        let s = r.store.bind_queued_task(&candidate, |_, _| "override prompt".into()).unwrap();
        r.queue_action("writer", a.workspace_id, 0, "pause").unwrap();
        assert_eq!(r.resume(&s.id, None).unwrap_err().code, "QUEUE_PAUSED");
        assert_eq!(r.open_terminal(&s.id).unwrap_err().code, "QUEUE_PAUSED");
        let queued = queue_task(&r, dir.path(), "queued");
        assert!(r.store.dispatch_candidate(queued.id).unwrap().is_none());
        let child = r.store.create_tasks(vec![NewTask {
            workspace:dir.path().to_string_lossy().into(), title:"child".into(), brief:"child work".into(),
            parent_id:Some(a.id), agent_id:Some("writer".into()), auto:true, priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap().remove(0);
        let child_session = queue_bind(&r, &child);
        r.store.check_queue_activation(&child_session.id).unwrap();
        let routine = r.store.create_routine(&json!({
            "name":"routine", "workspace":dir.path().to_string_lossy(), "agent":"writer",
            "mission":{"title":"routine","brief":"routine work","done_when":"done"},
            "repeat":{"kind":"interval","every_minutes":5}, "conversation":"continue"
        }), now_ms(), &crate::clock::local::OsLocalZone).unwrap();
        let occurrence = r.store.run_routine_now(&routine.id, routine.revision, "paused queue", now_ms()).unwrap();
        r.store.patch_routine(&routine.id, routine.revision, &json!({"enabled":false,"conversation":"fresh"}),
            now_ms(), &crate::clock::local::OsLocalZone).unwrap();
        let candidate = r.store.dispatch_candidate(occurrence.task_id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::RoutineContinue);
        let routine_session = r.store.bind_queued_task(&candidate, |_, _| "frozen".into()).unwrap();
        r.store.check_queue_activation(&routine_session.id).unwrap();
        assert_ne!(routine_session.id, child_session.id);
        assert_ne!(routine_session.id, s.id);
    }

    #[test]
    fn m3_queue_pause_survives_reopen_without_adopting_old_sessions() {
        let (r, dir) = queue_fixture();
        let arbitrary = launched(&r.store, dir.path(), None);
        let task = queue_task(&r, dir.path(), "queued");
        r.queue_action("writer", task.workspace_id, 0, "pause").unwrap();
        let root = r.store.root.clone();
        drop(r);
        for _ in 0..2 {
            let store = Store::open(&root).unwrap();
            let lane = store.lane("writer", task.workspace_id).unwrap();
            assert!(lane.paused);
            assert_eq!(lane.revision, 1);
            assert!(lane.session_id.is_none());
            assert_eq!(store.session(&arbitrary.id).unwrap().task_id, None);
            assert!(store.dispatch_candidate(task.id).unwrap().is_none());
        }
    }

    #[test]
    fn m3_queue_does_not_adopt_wired_assistant_or_unmanaged_conversations() {
        let (r, dir) = queue_fixture();
        let mut protected = vec![launched(&r.store, dir.path(), None).id];
        for (origin, agent) in [("wired", "writer"), ("launched", ASSISTANT)] {
            protected.push(r.store.create_session(NewSession {
                name:"existing history".into(), workspace:dir.path().to_string_lossy().into(),
                origin, tool:"copilot".into(), permissions:"guarded".into(), agent_id:Some(agent.into()),
                ..Default::default()
            }).unwrap().id);
        }
        let task = queue_task(&r, dir.path(), "new");
        let s = queue_bind(&r, &task);
        assert!(!protected.contains(&s.id));
        for id in protected {
            assert!(r.store.session(&id).unwrap().task_id.is_none());
            assert!(r.store.meta(&format!("conversation-route:{id}")).unwrap().is_none());
        }
    }

    #[test]
    fn m3_queue_dependency_escape_binding_keeps_lane_and_pause_authority() {
        let (r, dir) = queue_fixture();
        let a = queue_task(&r, dir.path(), "occupied");
        let primary = queue_bind(&r, &a);
        let b = queue_task(&r, dir.path(), "escape");
        let child = routing_child(&r, dir.path(), a.id);
        routing_edge(&r, child.id, b.id);
        let candidate = r.store.dispatch_candidate(b.id).unwrap().unwrap();
        assert_eq!(candidate.route, DispatchRoute::DependencyEscape);
        let escape = r.store.bind_queued_task(&candidate, |_, _| "escape".into()).unwrap();
        assert_ne!(primary.id, escape.id);
        let lane = r.store.lane("writer", b.workspace_id).unwrap();
        assert_eq!(lane.session_id.as_deref(), Some(primary.id.as_str()));
        r.queue_action("writer", b.workspace_id, lane.revision, "pause").unwrap();
        assert_eq!(r.resume(&escape.id, None).unwrap_err().code, "QUEUE_PAUSED");
        assert_eq!(r.open_terminal(&escape.id).unwrap_err().code, "QUEUE_PAUSED");
    }

    #[test]
    #[cfg(windows)]
    fn m3_queue_pause_rejects_real_native_release_and_releases_reservation() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "A");
        let candidate = r.store.dispatch_candidate(task.id).unwrap().unwrap();
        r.reserve(&candidate.session_id, false).unwrap();
        let s = r.store.bind_queued_task(&candidate, |_, _| "original first prompt".into()).unwrap();
        let pending = r.store.peek_pending(&s.id).unwrap().unwrap();
        let run = r.store.start_run(&s.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let canary = dir.path().join("must-not-run");
        let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
        let mut cmd = Command::new(exe);
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            &format!("Set-Content -LiteralPath '{}' -Value running", canary.display())])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let suspended = process::spawn_suspended(&mut cmd, false, true).unwrap();
        let lane = r.store.lane("writer", task.workspace_id).unwrap();
        r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
        let denied = match r.attach(&s.id, run, suspended, None) {
            Ok(mut native) => { native.child.wait().unwrap(); panic!("paused native process released"); }
            Err(error) => error,
        };
        assert_eq!(denied.code, "QUEUE_PAUSED");
        r.reject_startup(run, denied, std::path::Path::new("unused"));
        r.release(&s.id, 0);
        assert!(!canary.exists());
        assert!(!r.is_running(&s.id));
        assert_eq!(r.store.peek_pending(&s.id).unwrap().unwrap().prompt, "original first prompt");
        let lane = r.store.lane("writer", task.workspace_id).unwrap();
        r.queue_action("writer", task.workspace_id, lane.revision, "resume").unwrap();
        let pending = r.store.peek_pending(&s.id).unwrap().unwrap();
        let retry = r.store.start_run(&s.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.store.activate_run(&s.id, retry, false, || Ok(())).unwrap();
        r.store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
        let lane = r.store.lane("writer", task.workspace_id).unwrap();
        r.queue_action("writer", task.workspace_id, lane.revision, "pause").unwrap();
        r.resume(&s.id, Some("A can still answer")).unwrap();
    }

    #[test]
    fn m3_admission_quarantine_survives_callback_activity_in_http_read_models() {
        use tower::ServiceExt;
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for terminal in [false, true] {
            let (store, dir) = crate::store::test_store();
            store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
            let runner = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&runner);
            let s = launched(&store, dir.path(), None);
            store.db().execute("UPDATE sessions SET agent_id='writer' WHERE id=?1", [&s.id]).unwrap();
            runner.reserve(&s.id, terminal).unwrap();
            let run = store.start_run(&s.id, if terminal { "interactive" } else { "start" },
                "work", "guarded", "", None).unwrap();
            let token = runner.tokens.mint(&s.id);
            runner.tokens.bind_run(&token, &s.id, run).unwrap();
            let handle = runner.tokens.lookup(&token).unwrap();
            let stalled_body = handle.admit().unwrap();
            let callback = handle.admit().unwrap();
            {
                let mut procs = runner.procs.lock().unwrap();
                let p = procs.get_mut(&s.id).unwrap();
                p.run_id = run;
                p.admission = Some(handle);
            }
            {
                use futures_util::FutureExt;
                while store.wake.notified().now_or_never().is_some() {}
            }
            let (finished, drain_finished) = std::sync::mpsc::channel();
            let r = runner.clone();
            let id = s.id.clone();
            let worker = std::thread::spawn(move || {
                if terminal {
                    r.finish_terminal(&id, run, Some(0));
                } else {
                    r.finish(&id, run, Some(0), "").unwrap();
                }
                finished.send(()).unwrap();
            });
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), store.wake.notified()).await.unwrap();
            });
            // An admitted callback is allowed to update progress, but cannot hide a stalled body.
            store.set_activity(&s.id, "Workflow says normal progress").unwrap();
            drop(callback);
            assert!(drain_finished.try_recv().is_err());
            assert!(runner.is_draining(&s.id));
            let read = |method: &str, path: &str| runtime.block_on(async {
                let request = axum::http::Request::builder().method(method).uri(path)
                    .header("host", "127.0.0.1:1").header("authorization", "Bearer test")
                    .body(axum::body::Body::empty()).unwrap();
                let response = crate::web::router(app.clone()).oneshot(request).await.unwrap();
                assert_eq!(response.status().as_u16(), 200);
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()
            });
            for path in [format!("/api/sessions/{}", s.id), "/api/desk".into(), "/api/agents/writer".into()] {
                let body = read("GET", &path);
                let session = if path.starts_with("/api/sessions/") {
                    &body["session"]
                } else {
                    body["sessions"].as_array().unwrap().iter().find(|row| row["id"] == s.id).unwrap()
                };
                assert_eq!(session["draining"], true, "{path}: {body}");
                assert_eq!(session["quarantine_reason"], "Stopping: waiting for admitted Krino calls", "{path}: {body}");
                assert_eq!(session["activity"], "Stopping: waiting for admitted Krino calls", "{path}: {body}");
            }
            let action = read("POST", &format!("/api/sessions/{}/clear-attention", s.id));
            assert_eq!(action["draining"], true, "{action}");
            assert!(drain_finished.try_recv().is_err());
            drop(stalled_body);
            drain_finished.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
            assert!(!runner.is_draining(&s.id));
            for path in [format!("/api/sessions/{}", s.id), "/api/desk".into()] {
                let body = read("GET", &path);
                let session = if path.starts_with("/api/sessions/") {
                    &body["session"]
                } else {
                    body["sessions"].as_array().unwrap().iter().find(|row| row["id"] == s.id).unwrap()
                };
                assert_eq!(session["draining"], false, "{body}");
                assert!(session["quarantine_reason"].is_null(), "{body}");
                assert_eq!(session["activity"], if terminal { "Terminal closed" } else { "Workflow says normal progress" }, "{body}");
            }
        }
    }

    #[test]
    fn m3_admission_quarantine_survives_settlement_failure() {
        for terminal in [false, true] {
            let (store, dir) = crate::store::test_store();
            let runner = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let s = launched(&store, dir.path(), None);
            runner.reserve(&s.id, terminal).unwrap();
            let run = store.start_run(&s.id, "start", "work", "guarded", "", None).unwrap();
            let token = runner.tokens.mint(&s.id);
            runner.tokens.bind_run(&token, &s.id, run).unwrap();
            {
                let mut procs = runner.procs.lock().unwrap();
                let p = procs.get_mut(&s.id).unwrap();
                p.run_id = run;
                p.admission = runner.tokens.lookup(&token);
            }
            store.db().execute_batch("CREATE TRIGGER reject_settlement BEFORE UPDATE ON runs
                BEGIN SELECT RAISE(FAIL, 'test settlement failure'); END;").unwrap();
            if terminal {
                runner.finish_terminal(&s.id, run, Some(0));
            } else {
                assert!(runner.finish(&s.id, run, Some(0), "").is_err());
            }
            assert!(runner.is_running(&s.id));
            assert!(runner.is_draining(&s.id), "failed settlement must retain visible quarantine with its reservation");
        }
    }

    #[test]
    fn m3_admission_supervisors_quarantine_until_callbacks_and_body_drop() {
        for terminal in [false, true] {
            let (store, dir) = crate::store::test_store();
            let runner = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let s = launched(&store, dir.path(), None);
            runner.reserve(&s.id, terminal).unwrap();
            let run = store.start_run(&s.id, "start", "work", "guarded", "", None).unwrap();
            let token = runner.tokens.mint(&s.id);
            runner.tokens.bind_run(&token, &s.id, run).unwrap();
            let handle = runner.tokens.lookup(&token).unwrap();
            let lease = handle.admit().unwrap();
            {
                let mut procs = runner.procs.lock().unwrap();
                let p = procs.get_mut(&s.id).unwrap();
                p.run_id = run;
                p.admission = Some(handle.clone());
            }

            // Stop acknowledges while its caller still owns a lease.
            assert!(runner.stop(&s.id).unwrap());
            assert!(handle.admit().is_none());
            let (entered, waiting) = std::sync::mpsc::channel();
            let (finished, drain_finished) = std::sync::mpsc::channel();
            let r = runner.clone();
            let id = s.id.clone();
            let worker = std::thread::spawn(move || {
                entered.send(()).unwrap();
                if terminal {
                    r.finish_terminal(&id, run, Some(0));
                } else {
                    r.finish(&id, run, Some(0), "").unwrap();
                }
                finished.send(()).unwrap();
            });
            waiting.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(drain_finished.try_recv().is_err());
            assert!(runner.is_running(&s.id));
            assert_eq!(runner.reserve(&s.id, false).unwrap_err().code, "SESSION_WORKING");
            assert!(store.runs(&s.id).unwrap()[0].ended_at.is_none());
            let other = runner.tokens.mint("other");
            assert!(runner.tokens.lookup(&other).unwrap().admit().is_some());
            drop(lease);
            drain_finished.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
            assert!(!runner.is_running(&s.id));
            assert_eq!(store.session(&s.id).unwrap().state, "stopped");
        }
    }

    #[test]
    fn m3_admission_native_exit_drains_without_locks_or_stale_quarantine() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for (terminal, stop_during_drain) in [(false, false), (true, false), (false, true), (true, true)] {
            let (store, dir) = crate::store::test_store();
            let runner = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let s = launched(&store, dir.path(), None);
            runner.reserve(&s.id, terminal).unwrap();
            let run = store.start_run(&s.id, if terminal { "interactive" } else { "start" },
                "work", "guarded", "", None).unwrap();
            store.set_activity(&s.id, "Last native progress").unwrap();
            let token = runner.tokens.mint(&s.id);
            runner.tokens.bind_run(&token, &s.id, run).unwrap();
            let handle = runner.tokens.lookup(&token).unwrap();
            let lease = handle.admit().unwrap();
            {
                let mut procs = runner.procs.lock().unwrap();
                let p = procs.get_mut(&s.id).unwrap();
                p.run_id = run;
                p.admission = Some(handle.clone());
            }
            {
                use futures_util::FutureExt;
                while store.wake.notified().now_or_never().is_some() {}
            }
            let (finished, drain_finished) = std::sync::mpsc::channel();
            let r = runner.clone();
            let id = s.id.clone();
            let worker = std::thread::spawn(move || {
                if terminal {
                    r.finish_terminal(&id, run, Some(0));
                } else {
                    r.finish(&id, run, Some(0), "").unwrap();
                }
                finished.send(()).unwrap();
            });
            runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(5), store.wake.notified()).await.unwrap();
            });
            assert!(handle.admit().is_none());
            assert!(drain_finished.try_recv().is_err());
            assert_eq!(store.session(&s.id).unwrap().activity.as_deref(), Some("Stopping: waiting for admitted Krino calls"));
            assert!(runner.is_running(&s.id));
            assert!(store.runs(&s.id).unwrap()[0].ended_at.is_none());
            let other = runner.tokens.mint("other");
            assert!(runner.tokens.lookup(&other).unwrap().admit().is_some());
            if stop_during_drain {
                let app = test_app(&runner);
                let id = s.id.clone();
                let callback_lease = lease.clone();
                let runtime = runtime.handle().clone();
                let (reply, replied) = std::sync::mpsc::channel();
                let callback = std::thread::spawn(move || {
                    use tower::ServiceExt;
                    let _lease = callback_lease;
                    let request = axum::http::Request::builder().method("POST").uri(format!("/api/sessions/{id}/stop"))
                        .header("host", "127.0.0.1:1").header("authorization", "Bearer test")
                        .body(axum::body::Body::empty()).unwrap();
                    let response = runtime.block_on(crate::web::router(app).oneshot(request)).unwrap();
                    reply.send(response.status().as_u16()).unwrap();
                });
                let status = replied.recv_timeout(Duration::from_secs(5))
                    .expect("an admitted Stop must return while the supervisor is draining");
                assert_eq!(status, 200);
                callback.join().unwrap();
                assert!(drain_finished.try_recv().is_err());
            }
            drop(lease);
            drain_finished.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
            assert!(!runner.is_running(&s.id));
            assert_eq!(store.session(&s.id).unwrap().state, if stop_during_drain { "stopped" } else { "idle" });
            assert_eq!(store.session(&s.id).unwrap().activity.as_deref(),
                Some(if stop_during_drain { "Stopped by the operator" } else if terminal { "Terminal closed" } else { "Last native progress" }));
            assert_eq!(store.runs(&s.id).unwrap()[0].outcome.as_deref(), Some(if stop_during_drain { "stopped" } else { "ok" }));
        }
    }

    #[test]
    fn m3_occurrence_tick_materializes_before_capacity_returns() {
        let (store, dir) = crate::store::test_store();
        store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        store.update_settings(&json!({"max_agents":1})).unwrap();
        let row = store.create_routine(&json!({
            "name":"Due", "workspace":dir.path().to_str().unwrap(), "agent":"coder",
            "mission":{"title":"Queued","brief":"Review","done_when":"Done"},
            "repeat":{"kind":"interval","every_minutes":5}
        }), 0, &crate::clock::local::OsLocalZone).unwrap();
        let runner = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        runner.reserve("occupied", false).unwrap();
        runner.tick().unwrap();
        let runs = store.routine_runs(&row.id, 10).unwrap();
        assert_eq!(runs.len(), 1);
        let task = store.task(runs[0].task_id).unwrap();
        assert_eq!(task.status, "open");
        assert_eq!(task.owner_session, None);
        runner.tick().unwrap();
        assert_eq!(store.routine_runs(&row.id, 10).unwrap().len(), 1);
    }

    #[test]
    fn permission_modes() {
        let g = permission_args("guarded", &["shell(gh pr)".into()], false, true);
        assert!(g.contains(&"--allow-all-tools".to_string()));
        assert!(g.windows(2).any(|w| w[0] == "--deny-tool" && w[1] == "shell(git push)"));
        assert!(g.windows(2).any(|w| w[0] == "--deny-tool" && w[1] == "shell(gh pr)"));
        let r = permission_args("read-only", &[], false, true);
        assert!(r.windows(2).any(|w| w[0] == "--deny-tool" && w[1] == "write"));
        assert_eq!(permission_args("autopilot", &["x".into()], false, true), vec!["--allow-all".to_string()]);
        // Publishing lifts only the push denial.
        let p = permission_args("read-only", &["shell(gh pr)".into()], true, true);
        assert!(!p.iter().any(|a| a == "shell(git push)"));
        assert!(p.windows(2).any(|w| w[1] == "write"));
        assert!(p.windows(2).any(|w| w[1] == "shell(gh pr)"));
        assert!(!p.iter().any(|a| a == "--allow-all"));
        // Without the engineering pack there are no git-specific flags.
        let w = permission_args("guarded", &[], false, false);
        assert!(!w.iter().any(|a| a.contains("git push")));
    }

    #[test]
    fn a_session_slot_is_exclusive() {
        let (store, _d) = crate::store::test_store();
        let r = Runner::new(store, Arc::new(Tokens::default()), 1);
        r.reserve("s1", false).unwrap();
        assert_eq!(r.reserve("s1", true).unwrap_err().code, "SESSION_WORKING");
        r.release("s1", 42); // someone else's run id: no effect
        assert!(r.is_running("s1"));
        r.release("s1", 0);
        assert!(!r.is_running("s1"));
    }

    #[test]
    fn the_agent_preview_shows_the_model_its_runs_get() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        store.update_settings(&json!({"default_model": "house-model"})).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let model = |agent: &str| {
            let flags: Vec<String> = serde_json::from_value(r.agent_preview(&store.agent(agent).unwrap()).unwrap()["flags"].clone()).unwrap();
            flags.windows(2).find(|w| w[0] == "--model").map(|w| w[1].clone())
        };
        // Like run_settings: an agent without a model of its own runs with the settings' model.
        assert_eq!(model("writer").as_deref(), Some("house-model"));
        store.update_agent("writer", &json!({"model": "own-model"}), "t").unwrap();
        assert_eq!(model("writer").as_deref(), Some("own-model"));
    }

    #[test]
    fn closure_native_profile_uses_effective_mission_not_unavailable_home_grants() {
        for applicable in ["unrelated","project","agent","project_retargeted","agent_retargeted"] {
            #[cfg(not(windows))]
            if applicable.ends_with("_retargeted") { continue; }
            let (r,dir) = queue_fixture();
            let home = dir.path().join("home-a");
            let mission = dir.path().join("mission-b");
            let extra = dir.path().join("was-valid");
            for path in [&home,&mission,&extra] { std::fs::create_dir(path).unwrap(); }
            let canonical = canonicalize_existing_dir(extra.to_str().unwrap()).unwrap();
            let home_id = r.store.tx(|c|Store::workspace_id_in(c,home.to_str().unwrap())).unwrap();
            let mission_id = r.store.tx(|c|Store::workspace_id_in(c,mission.to_str().unwrap())).unwrap();
            r.store.update_agent("writer",&json!({"project":home,"mode":"fresh"}),"operator").unwrap();
            r.store.set_workspace_allowed_dirs(home_id,std::slice::from_ref(&canonical),"operator").unwrap();
            if applicable.starts_with("project") {
                r.store.set_workspace_allowed_dirs(mission_id,std::slice::from_ref(&canonical),"operator").unwrap();
            } else if applicable.starts_with("agent") {
                r.store.set_agent_allowed_dirs("writer",std::slice::from_ref(&canonical),"operator").unwrap();
            }
            assert_eq!(r.agent_preview(&r.store.agent("writer").unwrap()).unwrap()["allowed_dirs"],json!([canonical]));
            let task = queue_task(&r,&mission,"Ordinary B mission");
            let owner = queue_bind(&r,&task);
            std::fs::remove_dir(&extra).unwrap();
            #[cfg(windows)]
            if applicable.ends_with("_retargeted") {
                let replacement = dir.path().join("replacement");
                std::fs::create_dir(&replacement).unwrap();
                let status = quiet_test_command("cmd.exe").args(["/c","mklink","/J"])
                    .arg(&extra).arg(&replacement).output().unwrap();
                assert!(status.status.success(),"{}",String::from_utf8_lossy(&status.stderr));
            }
            let prepared = r.store.native_launch_inputs(&owner).and_then(|input| {
                let launch = r.profile_for(&input)?;
                let flags = launch_grant_args(&input.session,&input.settings,&input.grants,false,true)?;
                Ok((launch,flags))
            });
            if applicable=="unrelated" {
                let (launch,flags) = prepared.expect("unrelated unavailable home preview must not veto native preparation");
                assert!(!flags.iter().any(|flag|flag==&canonical));
                assert!(!launch.unwrap().args.iter().any(|flag|flag==&canonical));
                r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
                *r.before_release.lock().unwrap() = Some(Box::new(move |cmd| {
                    let args = cmd.get_args().map(|arg|arg.to_string_lossy().into_owned()).collect::<Vec<_>>();
                    assert!(!args.iter().any(|arg|arg==&canonical),"home A must not enter actual B argv");
                }));
                let pending = r.store.peek_pending(&owner.id).unwrap().unwrap();
                r.launch(&owner.id,"start",&pending.prompt,false,Some(&pending)).unwrap();
                wait_native_exit(&r,&owner.id);
                assert!(r.store.runs(&owner.id).unwrap()[0].activated_at.is_some(),
                    "real native preparation and activation must reach the disposable test executable");
            } else {
                assert!(prepared.is_err(),"missing applicable {applicable} grant must fail closed");
            }
            #[cfg(windows)]
            if applicable.ends_with("_retargeted") { std::fs::remove_dir(&extra).unwrap(); }
        }
    }

    #[test]
    fn m4_launch_approval_preview_discloses_directory_trust_and_recovery_protocol() {
        let (store, dir) = crate::store::test_store();
        store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let canonical = canonicalize_existing_dir(dir.path().to_str().unwrap()).unwrap();
        store.set_agent_allowed_dirs("coder", std::slice::from_ref(&canonical), "operator").unwrap();
        let agent = store.agent("coder").unwrap();
        let launch = profile::prepare(&store, &agent, "copilot", &names("Operator"), false, false).unwrap();
        assert_eq!(launch.preview["allowed_dirs"], json!([canonical]));
        let notes = launch.preview["trust_notes"].to_string();
        for text in ["read", "write", ".github/skills", ".github/agents"] {
            assert!(notes.contains(text), "{notes}");
        }
        let protocol = profile::protocol(&names("Operator"));
        for text in ["headless", "guarded", "krino-request_approval", "dir_access", "Inbox"] {
            assert!(protocol.contains(text), "{text}");
        }
    }

    #[test]
    fn m4_launch_approval_injects_add_dir_and_preserves_readonly() {
        let (store, dir) = crate::store::test_store();
        let mut session = launched(&store, dir.path(), None);
        session.permissions = "read-only".into();
        let extra = dir.path().join("dependency");
        std::fs::create_dir(&extra).unwrap();
        let canonical = canonicalize_existing_dir(extra.to_str().unwrap()).unwrap();
        let now = now_ms();
        {
            let approval = store.request_approval(NewApproval {
                scope_kind:"dir_access".into(), target:canonical.clone(), reason:"Access for assigned work".into(),
                session_id:Some(session.id.clone()), task_id:None, workspace_id:None, agent_id:None, minutes:None,
            }).unwrap();
            store.decide_approval(&approval.id, &approval.decision_id, ApprovalDecision::Approve {
                expires_at:Some(now + 60_000), max_uses:Some(1), add_to_project_dirs:false,
            }, now).unwrap();
        }
        store.set_workspace_allowed_dirs(session.workspace_id, &[canonical.clone(), session.workspace.clone()], "operator").unwrap();
        let grants = store.effective_grants_for_run(&session.id, None, session.workspace_id, None, now).unwrap();
        let args = launch_grant_args(&session, &store.settings().unwrap(), &grants, false, true).unwrap();
        assert_eq!(args.iter().filter(|a| a.as_str() == "--add-dir").count(), 1);
        assert!(args.windows(2).any(|w| w == ["--add-dir", canonical.as_str()]));
        assert!(args.windows(2).any(|w| w == ["--deny-tool", "write"]));
        assert!(!args.iter().any(|a| a == "--allow-all-paths"));
        assert!(args.windows(2).any(|w| w == ["--deny-tool", "shell(git push)"]));
        let expired = store.effective_grants_for_run(&session.id, None, session.workspace_id, None, now + 60_000).unwrap();
        let args = launch_grant_args(&session, &store.settings().unwrap(), &expired, false, true).unwrap();
        assert!(args.windows(2).any(|w| w == ["--deny-tool", "shell(git push)"]));
        store.set_workspace_allowed_dirs(session.workspace_id, &[], "operator").unwrap();
        store.consume_run_grants(&grants.consumed_approval_ids, now).unwrap();
        let next = store.effective_grants_for_run(&session.id, None, session.workspace_id, None, now).unwrap();
        let args = launch_grant_args(&session, &store.settings().unwrap(), &next, false, true).unwrap();
        assert!(!args.iter().any(|a| a == "--add-dir"));
        assert!(args.windows(2).any(|w| w == ["--deny-tool", "shell(git push)"]));
        let args = launch_grant_args(&session, &store.settings().unwrap(), &next, true, true).unwrap();
        assert!(!args.iter().any(|a| a == "shell(git push)"), "Legacy allow_publish remains supported");
    }

    #[test]
    fn m4_launch_approval_recovery_updates_current_owner_but_busy_followup_is_atomic() {
        let (r, dir) = queue_fixture();
        let task = queue_task(&r, dir.path(), "Recover this mission");
        let owner = queue_bind(&r, &task);
        r.store.take_pending(&owner.id).unwrap();
        r.store.complete_task(task.id, None, "Earlier evidence retained").unwrap();
        let task = r.store.task(task.id).unwrap();
        let workspace = dir.path().join("correct-project");
        std::fs::create_dir(&workspace).unwrap();
        let body = json!({"action":"follow_up","text":"Continue in the corrected project","workspace":workspace,"permissions":"read-only"});
        let recovery = TaskRecovery::from_action(&body).unwrap();
        r.reserve(&owner.id, false).unwrap();
        assert_eq!(r.recover_task_action(task.id, &body, &recovery).unwrap_err().code, "SESSION_WORKING");
        assert_eq!(r.store.task(task.id).unwrap(), task);
        assert_eq!(r.store.session(&owner.id).unwrap().workspace, owner.workspace);
        r.release(&owner.id, 0);
        r.recover_task_action(task.id, &body, &recovery).unwrap();
        let updated = r.store.task(task.id).unwrap();
        let session = r.store.session(&owner.id).unwrap();
        assert_eq!(updated.result, task.result);
        assert_eq!(updated.owner_session.as_deref(), Some(owner.id.as_str()));
        assert_eq!(updated.workspace, canonicalize_existing_dir(workspace.to_str().unwrap()).unwrap());
        assert_eq!(session.workspace, updated.workspace);
        assert_eq!(session.permissions, "read-only");
        assert_eq!(updated.permissions.as_deref(), Some("read-only"));
    }

    #[test]
    fn m4_launch_approval_consumes_only_at_successful_activation_and_fences_expiry() {
        for scenario in ["activate", "failed_release", "expired", "revoked", "new_hold", "workspace_changed", "directory_removed", "uncertain_activation"] {
            let (store, dir) = crate::store::test_store();
            let session = launched(&store, dir.path(), None);
            let dependency = dir.path().join("dependency");
            std::fs::create_dir(&dependency).unwrap();
            let approval = store.request_approval(NewApproval {
                scope_kind:"dir_access".into(),
                target:dependency.to_string_lossy().into(),
                reason:"Access for assigned change".into(),
                session_id:Some(session.id.clone()), task_id:None, workspace_id:None, agent_id:None, minutes:None,
            }).unwrap();
            let now = now_ms();
            store.decide_approval(&approval.id, &approval.decision_id, ApprovalDecision::Approve {
                expires_at:Some(now + 60_000), max_uses:Some(1), add_to_project_dirs:false,
            }, now).unwrap();
            let pending = store.peek_pending(&session.id).unwrap().unwrap();
            let mut run = store.start_run(&session.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            let grants = store.effective_grants_for_run(&session.id, None, session.workspace_id, None, now).unwrap();
            store.record_run_grants(run, &grants).unwrap();
            if scenario == "expired" {
                store.db().execute("UPDATE approvals SET expires_at=?2 WHERE id=?1", rusqlite::params![approval.id, now - 1]).unwrap();
            } else if scenario == "revoked" {
                store.decide_approval(&approval.id, &approval.decision_id, ApprovalDecision::Revoke, now).unwrap();
            } else if scenario == "new_hold" {
                store.set_attention(&session.id, "Stop before native release", None).unwrap();
            } else if scenario == "workspace_changed" {
                store.set_session_workspace(&session.id, dependency.to_str().unwrap()).unwrap();
            } else if scenario == "directory_removed" {
                std::fs::remove_dir(&dependency).unwrap();
            } else if scenario == "uncertain_activation" {
                store.set_meta(&format!("activation-pending:{run}"), "release not yet receipted").unwrap();
                store.end_run(run, None, "interrupted").unwrap();
                store.queue_operator_resume(&session.id, "Retry after uncertain native release", "").unwrap();
                let pending = store.peek_pending(&session.id).unwrap().unwrap();
                run = store.start_run(&session.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                store.record_run_grants(run, &grants).unwrap();
            }
            let mut released = false;
            let result = store.activate_run(&session.id, run, false, || {
                released = true;
                if scenario == "failed_release" { Err(internal("native release failed")) } else { Ok(()) }
            });
            if ["expired", "revoked", "new_hold", "workspace_changed", "directory_removed", "uncertain_activation"].contains(&scenario) {
                assert!(result.is_err(), "{scenario}");
                assert!(!released);
            } else if scenario == "failed_release" {
                assert!(result.is_err());
            } else {
                result.unwrap();
                assert!(released);
            }
            assert_eq!(store.approval(&approval.id).unwrap().uses, i64::from(scenario == "activate"), "{scenario}");
            if scenario != "directory_removed" {
                assert_eq!(!store.effective_grants_for_run(&session.id, None, session.workspace_id, None, now_ms()).unwrap().allowed_dirs.is_empty(),
                    ["failed_release", "new_hold", "workspace_changed", "uncertain_activation"].contains(&scenario), "{scenario}");
            }
        }
    }

    fn launched(store: &Store, dir: &std::path::Path, task: Option<i64>) -> SessionRow {
        let s = store
            .create_session(NewSession {
                id: None,
                name: "lead".into(),
                workspace: dir.to_string_lossy().to_string(),
                origin: "launched",
                tool: "copilot".into(),
                model: None,
                permissions: "guarded".into(),
                parent_id: None,
                task_id: task,
                schedule_id: None,
                env: None,
                prompt: None,
                ..Default::default()
            })
            .unwrap();
        store.take_pending(&s.id).unwrap();
        s
    }

    fn test_app(r: &Arc<Runner>) -> crate::app::Shared {
        Arc::new(crate::app::App {
            store:r.store.clone(), runner:r.clone(), tokens:r.tokens.clone(), port:1, operator_token:"test".into(),
            stream_tickets:Default::default(), closing:tokio::sync::watch::channel(false).1,
        })
    }

    fn call_mcp(app: &crate::app::Shared, session: &str, name: &str, arguments: Value) {
        let response = crate::mcp::handle(app, crate::app::Bound::Session(session.into()), json!({
            "jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}
        })).unwrap();
        assert_eq!(response["result"]["isError"], false, "{response}");
    }

    /// A bounded fake remote agent: its interrupt waits for a gate (or fails), like a slow or broken
    /// OpenCode Server. It counts steers so a fenced session can be shown never to receive one.
    struct FakeRemote {
        gate: Mutex<bool>,
        open: std::sync::Condvar,
        fail: std::sync::atomic::AtomicBool,
        aborts: AtomicUsize,
        steers: AtomicUsize,
    }

    impl FakeRemote {
        fn new(fail: bool) -> Arc<Self> {
            Arc::new(Self { gate: Mutex::new(false), open: Default::default(), fail: fail.into(), aborts: Default::default(), steers: Default::default() })
        }
        fn release(&self) {
            *self.gate.lock().unwrap() = true;
            self.open.notify_all();
        }
    }

    impl runtime::LiveControl for FakeRemote {
        fn steer(&self, _: &str) -> Result<bool> {
            self.steers.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }

        fn abort(&self) -> Result<()> {
            self.aborts.fetch_add(1, Ordering::SeqCst);
            let gate = self.gate.lock().unwrap();
            let (_gate, timeout) = self.open.wait_timeout_while(gate, Duration::from_secs(20), |open| !*open).unwrap();
            assert!(!timeout.timed_out(), "the fake remote was never released");
            if self.fail.load(Ordering::SeqCst) { Err(internal("remote unreachable")) } else { Ok(()) }
        }
    }

    fn audit_count(store: &Store, action: &str, subject: &str) -> i64 {
        store.db().query_row("SELECT COUNT(*) FROM audit WHERE action=?1 AND subject=?2", [action, subject], |r| r.get(0)).unwrap()
    }

    fn wait_for_abort(r: &Runner, id: &str, want: impl Fn(&AbortState) -> bool) -> AbortState {
        let begun = std::time::Instant::now();
        loop {
            if let Some(state) = r.abort_state(id).filter(|s| want(s)) { return state; }
            assert!(begun.elapsed() < Duration::from_secs(10), "the abort never settled");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// B2: Cancel of a remote-controlled mission must not wait on the remote, must not stall other
    /// work, and must fence the session until the interrupt settles, so it can never stop a newer turn.
    fn remote_cancel(fail: bool) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let mk = |title: &str| store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:title.into(),
            priority:"p2".into(), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let (task, other) = (mk("Remote mission"), mk("Unrelated mission"));
        let target = launched(&store, d.path(), Some(task));
        store.claim_task(task, &target.id).unwrap();
        r.reserve(&target.id, false).unwrap();
        let run = store.start_run(&target.id, "start", "Earlier turn", "guarded", "", None).unwrap();
        store.activate_run(&target.id, run, false, || Ok(())).unwrap();
        let remote = FakeRemote::new(fail);
        {
            let mut procs = r.procs.lock().unwrap();
            let p = procs.get_mut(&target.id).unwrap();
            p.run_id = run;
            p.live_control = Some(remote.clone());
        }
        let began = std::time::Instant::now();
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/tasks/{task}/action"), Some(&json!({"action":"cancel"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["task"]["status"], "cancelled");
        assert!(began.elapsed() < Duration::from_secs(5), "Cancel must not wait for the remote");
        // The remote is still deciding: the stop is pending, and recorded as pending (not as sent or done).
        wait_for_abort(&r, &target.id, |s| *s == AbortState::Pending);
        let begun = std::time::Instant::now();
        while store.meta(&format!("remote-stop:{}", target.id)).unwrap().is_none() {
            assert!(begun.elapsed() < Duration::from_secs(10), "the pending mark must be stored before the remote answers");
            std::thread::sleep(Duration::from_millis(5));
        }
        let begun = std::time::Instant::now();
        while audit_count(&store, "session.abort_pending", &target.id) == 0 {
            assert!(begun.elapsed() < Duration::from_secs(10), "the pending stop was never audited");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(audit_count(&store, "session.abort_confirmed", &target.id) + audit_count(&store, "session.abort_failed", &target.id), 0);
        // Unrelated writes proceed meanwhile.
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/tasks/{other}/action"), Some(&json!({"action":"cancel"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        mk("Created while the abort is pending");
        // A steer to the session being stopped is held back; it is queued, never sent to the remote.
        let _ = r.send_message(Some(&target.id), &json!({"text": "carry on"}));
        assert_eq!(remote.steers.load(Ordering::SeqCst), 0, "no steer may reach a session whose interrupt is settling");
        // The old run ends and its slot frees, yet a newer turn on the same session is fenced.
        r.release(&target.id, run);
        assert_eq!(r.reserve(&target.id, false).unwrap_err().code, "SESSION_STOPPING");
        assert_eq!(remote.aborts.load(Ordering::SeqCst), 1);
        remote.release();
        let settled = wait_for_abort(&r, &target.id, |s| *s != AbortState::Pending);
        if fail {
            assert_eq!(settled, AbortState::Failed("remote unreachable".into()));
            assert_eq!(audit_count(&store, "session.abort_failed", &target.id), 1);
            assert_eq!(audit_count(&store, "session.abort_confirmed", &target.id), 0);
        } else {
            assert_eq!(settled, AbortState::Confirmed);
            assert_eq!(audit_count(&store, "session.abort_confirmed", &target.id), 1);
            assert_eq!(audit_count(&store, "session.abort_failed", &target.id), 0);
        }
        if fail {
            // An unconfirmed stop keeps THIS session fenced (the old turn may still run), is visible on the
            // session, survives as a durable mark, and never holds unrelated sessions.
            assert_eq!(r.reserve(&target.id, false).unwrap_err().code, "REMOTE_STOP_UNCONFIRMED");
            assert!(store.meta(&format!("remote-stop:{}", target.id)).unwrap().is_some());
            let shown = store.session_json(&store.session(&target.id).unwrap()).unwrap();
            assert_eq!(shown["remote_stop"], "remote unreachable");
            assert_eq!(store.task(task).unwrap().status, "cancelled", "the mission stays logically cancelled");
            let unrelated = launched(&store, d.path(), None);
            r.reserve(&unrelated.id, false).unwrap();
            // Stop again retries the interrupt; once the remote confirms, the session is free.
            remote.fail.store(false, Ordering::SeqCst);
            r.stop(&target.id).unwrap();
            assert_eq!(wait_for_abort(&r, &target.id, |s| *s != AbortState::Pending), AbortState::Confirmed);
            assert_eq!(remote.aborts.load(Ordering::SeqCst), 2);
            assert!(store.meta(&format!("remote-stop:{}", target.id)).unwrap().is_none());
        }
        r.reserve(&target.id, false).unwrap();
        assert!(r.abort_state(&target.id).is_none());
    }

    /// A restart loses the in-memory fence and every live handle. A pending mark (the request may have
    /// been mid-flight) and a failed mark both keep the session blocked: Retry stop has nothing to send,
    /// says so, and never erases the mark. A distinct fresh session is unaffected.
    #[test]
    fn an_unconfirmed_stop_survives_a_restart_and_a_retry_without_a_handle_clears_nothing() {
        for mark in ["The stop request was sent and no answer was recorded", "remote unreachable"] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let s = launched(&store, d.path(), None);
            store.set_meta(&format!("remote-stop:{}", s.id), mark).unwrap();
            assert_eq!(r.reserve(&s.id, false).unwrap_err().code, "REMOTE_STOP_UNCONFIRMED");
            let err = r.stop(&s.id).unwrap_err();
            assert_eq!(err.code, "REMOTE_STOP_UNCONFIRMED");
            assert!(err.message.contains("nothing was sent"), "{}", err.message);
            assert_eq!(store.meta(&format!("remote-stop:{}", s.id)).unwrap().as_deref(), Some(mark), "the mark must survive");
            assert_eq!(store.session_json(&store.session(&s.id).unwrap()).unwrap()["remote_stop"], mark);
            assert_eq!(r.reserve(&s.id, false).unwrap_err().code, "REMOTE_STOP_UNCONFIRMED", "the same session is never reused");
            assert_eq!(audit_count(&store, "session.abort_confirmed", &s.id), 0);
            let fresh = launched(&store, d.path(), None);
            r.reserve(&fresh.id, false).unwrap();
        }
    }

    /// A thread that cannot be started must not touch the store its caller holds, and must not claim a stop.
    #[test]
    fn a_spawn_failure_records_an_unconfirmed_stop_without_deadlocking() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        let remote = FakeRemote::new(false);
        remote.release();
        {
            let _held = store.db(); // what a cancel transaction holds
            r.abort_fenced_with(&s.id, remote.clone(), |_| Err(std::io::Error::other("no threads")));
            assert!(matches!(r.aborts.lock().unwrap().get(&s.id).map(|f| f.state.lock().unwrap().clone()), Some(AbortState::Failed(_))));
        }
        assert_eq!(remote.aborts.load(Ordering::SeqCst), 0);
        assert!(matches!(r.abort_state(&s.id), Some(AbortState::Failed(_))));
        assert_eq!(audit_count(&store, "session.abort_failed", &s.id), 1);
        assert_eq!(audit_count(&store, "session.abort_confirmed", &s.id), 0);
        assert!(store.meta(&format!("remote-stop:{}", s.id)).unwrap().is_some());
        assert_eq!(r.reserve(&s.id, false).unwrap_err().code, "REMOTE_STOP_UNCONFIRMED");
    }

    #[test]
    fn a_deadline_aborts_a_remote_turn_exactly_once() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        r.reserve(&s.id, false).unwrap();
        let run = store.start_run(&s.id, "start", "turn", "guarded", "", None).unwrap();
        store.activate_run(&s.id, run, false, || Ok(())).unwrap();
        let remote = FakeRemote::new(false);
        remote.release();
        {
            let mut procs = r.procs.lock().unwrap();
            let p = procs.get_mut(&s.id).unwrap();
            p.run_id = run;
            p.live_control = Some(remote.clone());
            p.deadline = Some(1);
        }
        r.enforce_deadlines();
        wait_for_abort(&r, &s.id, |s| *s == AbortState::Confirmed);
        r.enforce_deadlines();
        r.enforce_deadlines();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(remote.aborts.load(Ordering::SeqCst), 1, "later ticks must not abort again");
    }

    #[test]
    fn a_delayed_remote_abort_fences_the_session_without_stalling_other_work() {
        remote_cancel(false);
    }

    #[test]
    fn a_failed_remote_abort_is_recorded_as_failed_not_sent() {
        remote_cancel(true);
    }

    #[cfg(unix)]
    mod unix_cancel {
        use super::*;

        /// Cancel through the public route must stop the exact running attempt of an isolated
        /// active mission, report the mission as cancelled, and leave other missions running.
        #[test]
        fn cancelling_an_isolated_active_mission_stops_its_running_attempt() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let mk = |title: &str| store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:title.into(),
                priority:"p2".into(), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            let (task, bystander_task) = (mk("Cancel me"), mk("Leave me alone"));
            let target = launched(&store, d.path(), Some(task));
            let bystander = launched(&store, d.path(), Some(bystander_task));
            store.claim_task(task, &target.id).unwrap();
            store.claim_task(bystander_task, &bystander.id).unwrap();
            let start = |session: &SessionRow, name: &str| {
                r.reserve(&session.id, false).unwrap();
                store.set_pending(&session.id, "resume", "work", false).unwrap();
                let pending = store.peek_pending(&session.id).unwrap().unwrap();
                let run = store.start_run(&session.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                let canary = d.path().join(name);
                let mut cmd = Command::new("sh");
                cmd.arg("-c").arg(format!("echo up > '{}'; exec sleep 60", canary.display()))
                    .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
                let suspended = process::spawn_suspended(&mut cmd, false, true).unwrap();
                let native = r.attach(&session.id, run, suspended, None).unwrap();
                let begun = std::time::Instant::now();
                while !canary.exists() && begun.elapsed() < Duration::from_secs(10) {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(canary.exists(), "the attempt must be running before it is cancelled");
                native
            };
            let mut native = start(&target, "target.txt");
            let mut other = start(&bystander, "bystander.txt");
            let asked = std::time::Instant::now();
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/tasks/{task}/action"),
                Some(&json!({"action":"cancel"}))).unwrap();
            eprintln!("CANCEL ROUTE TOOK {:?}", asked.elapsed());
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["task"]["status"], "cancelled");
            let began = std::time::Instant::now();
            let code = native.child.wait().unwrap();
            assert!(began.elapsed() < Duration::from_secs(10) && !code.success(), "the exact attempt must be killed");
            assert_eq!(store.session(&target.id).unwrap().state, "stopped");
            assert_eq!(store.task(task).unwrap().status, "cancelled");
            assert!(other.child.try_wait().unwrap().is_none(), "another mission's attempt must keep running");
            assert_ne!(store.task(bystander_task).unwrap().status, "cancelled");
            other.job.terminate();
            other.child.wait().unwrap();
        }
    }

    #[cfg(windows)]
    mod native_attempt_isolation {
        use super::*;

        fn suspended_native(script: &str) -> process::Suspended {
            let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
            let mut cmd = Command::new(exe);
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", script])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            process::spawn_suspended(&mut cmd, false, true).unwrap()
        }

        fn canary_script(path: &std::path::Path) -> String {
            format!("Set-Content -LiteralPath '{}' -Value running; Start-Sleep -Seconds 60", path.to_string_lossy().replace('\'', "''"))
        }

        fn wait_for_canary(path: &std::path::Path) {
            let start = std::time::Instant::now();
            while !path.exists() && start.elapsed() < Duration::from_secs(10) {
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(path.exists(), "the owned native process must execute before testing its interruption");
        }

        fn operator_post(app: &crate::app::Shared, path: &str, body: Value) -> (u16, Value) {
            use axum::{body::{Body, to_bytes}, http::Request};
            use tower::ServiceExt;
            let request = Request::builder().method("POST").uri(path)
                .header("Host", format!("127.0.0.1:{}", app.port))
                .header("Authorization", format!("Bearer {}", app.operator_token))
                .header("Content-Type", "application/json").body(Body::from(body.to_string())).unwrap();
            tokio::runtime::Handle::current().block_on(async {
                let response = crate::web::router(app.clone()).oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                (status, serde_json::from_slice(&bytes).unwrap())
            })
        }

        #[test]
        fn m5_step_profile_isolated_preview_dirs_match_native_argv() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _enter = runtime.enter();
            let (r, dir) = queue_fixture();
            let repo = dir.path().join("repo");
            assert!(Command::new("git").args(["init","-q"]).arg(&repo).status().unwrap().success());
            assert!(Command::new("git").current_dir(&repo)
                .args(["-c","user.name=Fixture","-c","user.email=fixture@example.invalid","-c","core.hooksPath=NUL",
                    "commit","-q","--allow-empty","--no-gpg-sign","-m","Initial"]).status().unwrap().success());
            r.store.update_settings(&json!({"copilot_path":std::env::current_exe().unwrap()})).unwrap();
            let logical = canonicalize_existing_dir(repo.to_str().unwrap()).unwrap();
            let project = r.store.workspace_id(&logical).unwrap();
            r.store.set_workspace_allowed_dirs(project,std::slice::from_ref(&logical),"operator").unwrap();
            let workflow = r.store.create_workflow(&json!({"name":"Isolated","definition":{"steps":[{
                "key":"build","kind":"mission","title":"Build","brief":"Work","done_when":"Done",
                "agent":"coder","isolation":"worktree"}]}}),0).unwrap();
            let (status, body) = operator_post(&test_app(&r),&format!("/api/workflows/{}/preview-step",workflow.id),
                json!({"step_key":"build","project_id":project}));
            assert_eq!(status,200);
            let dirs: Vec<_> = body["preview"]["flags"].as_array().unwrap().windows(2)
                .filter(|w|w[0]=="--add-dir").map(|w|w[1].as_str().unwrap().to_owned()).collect();
            assert_eq!(dirs,std::slice::from_ref(&logical));
            let run = r.store.start_workflow_run(&workflow.id,&logical,&json!({}),"isolated",now_ms()).unwrap();
            let task = r.store.workflow_run(&run.id).unwrap()["steps"][0]["task_id"].as_i64().unwrap();
            let candidate = r.store.dispatch_candidate(task).unwrap().unwrap();
            let id = candidate.session_id.clone();
            *r.before_release.lock().unwrap() = Some(Box::new(move |cmd| {
                let args: Vec<_> = cmd.get_args().map(|arg|arg.to_str().unwrap()).collect();
                assert_eq!(args.windows(2).filter(|w|w[0]=="--add-dir").map(|w|w[1]).collect::<Vec<_>>(),dirs);
            }));
            assert!(r.dispatch_task(candidate).unwrap());
            wait_native_exit(&r,&id);
            assert!(r.before_release.lock().unwrap().is_none());
            let execution = r.store.session(&id).unwrap().workspace;
            assert_ne!(execution,logical);
            assert!(PathBuf::from(execution).join(".git").is_file());
            assert!(r.store.runs(&id).unwrap()[0].activated_at.is_some());
        }

        #[test]
        fn assistant_first_input_commits_its_continuation_before_open_and_stop() {
            use std::{future::Future, sync::{atomic::{AtomicBool, Ordering}, mpsc}, task::{Context, Wake, Waker}};
            struct PauseNotification {
                once: AtomicBool,
                entered: mpsc::Sender<()>,
                release: Mutex<mpsc::Receiver<()>>,
            }
            impl Wake for PauseNotification {
                fn wake(self: Arc<Self>) {
                    if !self.once.swap(true, Ordering::SeqCst) {
                        let _ = self.entered.send(());
                        let _ = self.release.lock().unwrap().recv_timeout(Duration::from_secs(10));
                    }
                }
            }
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (store, d) = crate::store::test_store();
            store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
            store.update_settings(&json!({"copilot_path":d.path().join("missing.exe").to_string_lossy()})).unwrap();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let target = r.assistant_conversation().unwrap();
            r.stop(&target.id).unwrap();
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let waker = Waker::from(Arc::new(PauseNotification {
                once:AtomicBool::new(false), entered:entered_tx, release:Mutex::new(release_rx),
            }));
            let mut context = Context::from_waker(&waker);
            let mut notified = Box::pin(store.wake.notified());
            if notified.as_mut().poll(&mut context).is_ready() {
                notified = Box::pin(store.wake.notified());
            }
            assert!(notified.as_mut().poll(&mut context).is_pending());
            let asking = {
                let app = app.clone();
                let handle = runtime.handle().clone();
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    operator_post(&app, "/api/assistant/message", json!({"text":"First assistant instruction"}))
                })
            };
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let queued_state = store.session(&target.id).unwrap().state;
            let queued = store.peek_pending(&target.id).unwrap().unwrap().prompt;
            let (stopped_tx, stopped_rx) = mpsc::channel();
            let controlling = {
                let app = app.clone();
                let id = target.id.clone();
                let handle = runtime.handle().clone();
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    let opened = operator_post(&app, "/api/assistant/open", json!({}));
                    let stopped = operator_post(&app, &format!("/api/sessions/{id}/stop"), json!({}));
                    let _ = stopped_tx.send(());
                    (opened, stopped)
                })
            };
            let _ = stopped_rx.recv_timeout(Duration::from_millis(100));
            release_tx.send(()).unwrap();
            let (status, body) = asking.join().unwrap();
            let ((opened, _), (stopped, _)) = controlling.join().unwrap();
            drop(notified);
            assert_eq!(status, 200, "{body}");
            assert_eq!(body["delivery"], "start");
            assert_ne!(opened, 200, "the intentionally missing CLI cannot open a terminal");
            assert_eq!(stopped, 200);
            assert!(queued.contains("First assistant instruction"));
            assert_eq!(queued_state, "idle", "the first dispatcher notification must expose input and its continuation together");
            assert_eq!(store.session(&target.id).unwrap().state, "stopped");
            assert!(store.peek_pending(&target.id).unwrap().is_none());
            assert_eq!(store.run_count(&target.id).unwrap(), 0);
            drop(app);
            drop(r);
            drop(store);
            let store = Store::open(&d.path().join("state")).unwrap();
            store.recover_interrupted().unwrap();
            assert_eq!(store.session(&target.id).unwrap().state, "stopped");
        }

        #[test]
        fn recovery_requires_a_new_acknowledgment_after_an_accepted_startup_failure() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (store, d) = crate::store::test_store();
            store.update_settings(&json!({"copilot_path":d.path().join("missing.exe").to_string_lossy()})).unwrap();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let target = launched(&store, d.path(), None);
            r.message(&target.id, "Earlier operator instruction").unwrap();
            let pending = store.peek_pending(&target.id).unwrap().unwrap();
            r.launch_or_fail(&target.id, &pending.kind, &pending.prompt, pending.publish, Some(&pending));
            assert_eq!(store.session(&target.id).unwrap().waiting.as_deref(), Some("failed"));
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/message", target.id),
                Some(&json!({"text":format!("Later accepted instruction: {}", "x".repeat(9000))}))).unwrap();
            assert_eq!(status, 200, "{body}");
            let first = store.peek_pending(&target.id).unwrap().unwrap();
            assert!(first.prompt.contains("Earlier operator instruction") && !first.prompt.contains("Later accepted instruction"));
            r.reserve(&target.id, false).unwrap();
            let run = store.start_run(&target.id, &first.kind, &first.prompt, "guarded", "", Some(&first)).unwrap();
            let canary = d.path().join("interrupted-native.txt");
            let mut native = r.attach(&target.id, run, suspended_native(&canary_script(&canary)), None).unwrap();
            wait_for_canary(&canary);
            call_mcp(&app, &target.id, "publish_questions", json!({
                "title":"Question before restart","questions":[{"id":"q","headline":"Which choice?"}]
            }));
            let set = store.session_question_sets(&target.id).unwrap()[0].id.clone();
            native.job.terminate();
            native.child.wait().unwrap();
            r.release(&target.id, run);
            let restarted = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&restarted);
            assert!(store.recover_interrupted().unwrap().contains(&target.id));
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/answers"),
                Some(&json!({"answers":[{"question_id":"q","kind":"own","words":"Resolve only the question"}]}))).unwrap();
            assert_eq!(status, 200, "{body}");
            assert!(!store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
                "an acknowledgment of the old startup error must not authorize the newly interrupted turn");
            assert_eq!(store.session(&target.id).unwrap().waiting.as_deref(), Some("interrupted"));
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/resume", target.id),
                Some(&json!({"text":"Acknowledge this restart"}))).unwrap();
            assert_eq!(status, 200, "{body}");
            assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id));
            assert!(store.peek_pending(&target.id).unwrap().unwrap().prompt.contains("Later accepted instruction"));
        }

        #[test]
        fn an_oversized_resume_authorizes_the_original_public_conversation_prompt() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (store, d) = crate::store::test_store();
            store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
            store.update_settings(&json!({"copilot_path":d.path().join("missing.exe").to_string_lossy()})).unwrap();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let (status, body) = crate::web::operator_call(&app, "POST", "/api/sessions", Some(&json!({
                "name":"New conversation","workspace":d.path().to_string_lossy(),"agent":"writer",
                "tool":"copilot","prompt":"Original operator request"
            }))).unwrap();
            assert_eq!(status, 200, "{body}");
            let id = body["session"]["id"].as_str().unwrap();
            let original = store.peek_pending(id).unwrap().unwrap();
            r.launch_or_fail(id, &original.kind, &original.prompt, original.publish, Some(&original));
            assert_eq!(store.session(id).unwrap().waiting.as_deref(), Some("failed"));
            let retry = format!("Explicit retry after the failed launch: {}", "x".repeat(9000));
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{id}/resume"),
                Some(&json!({"text":retry}))).unwrap();
            assert_eq!(status, 200, "{body}");
            let first = store.peek_pending(id).unwrap().unwrap();
            assert_eq!(first.prompt, "Original operator request");
            assert!(!first.publish);
            r.reserve(id, false).unwrap();
            let run = store.start_run(id, &first.kind, &first.prompt, "guarded", "", Some(&first))
                .expect("explicit Resume must authorize the original operator prompt even when the retry words need another batch");
            let mut native = r.attach(id, run, suspended_native("exit 0"), None).unwrap();
            let code = native.child.wait().unwrap().code().map(i64::from);
            assert_eq!(code, Some(0));
            r.finish(id, run, code, "").unwrap();
            let remaining = store.peek_pending(id).unwrap().unwrap();
            assert!(remaining.prompt.contains(&retry) && !remaining.publish);
        }

        #[test]
        fn a_deadline_sweep_during_settlement_cannot_time_out_the_next_clean_run() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let target = launched(&store, d.path(), None);
            r.reserve(&target.id, false).unwrap();
            let run = store.start_run(&target.id, "start", "First native turn", "guarded", "", None).unwrap();
            let canary = d.path().join("deadline-native.txt");
            let mut native = r.attach(&target.id, run, suspended_native(&canary_script(&canary)), Some(now_ms() - 1)).unwrap();
            wait_for_canary(&canary);
            r.enforce_deadlines();
            let code = native.child.wait().unwrap().code().map(i64::from);
            r.settle_run(&target.id, run, code, "").unwrap();
            assert_eq!(store.run(run).unwrap().outcome.as_deref(), Some("timeout"));
            r.enforce_deadlines();
            r.release_after_run(&target.id, run).unwrap();
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/resume", target.id),
                Some(&json!({"text":"Continue after the timed-out turn"}))).unwrap();
            assert_eq!(status, 200, "{body}");
            r.reserve(&target.id, false).unwrap();
            let next = store.peek_pending(&target.id).unwrap().unwrap();
            let run = store.start_run(&target.id, &next.kind, &next.prompt, "guarded", "", Some(&next)).unwrap();
            let mut native = r.attach(&target.id, run, suspended_native("exit 0"), None).unwrap();
            let code = native.child.wait().unwrap().code().map(i64::from);
            assert_eq!(code, Some(0));
            r.finish(&target.id, run, code, "").unwrap();
            assert_eq!(store.run(run).unwrap().outcome.as_deref(), Some("ok"),
                "the old slot's repeated timeout must not contaminate the next native turn");
            assert_ne!(store.session(&target.id).unwrap().waiting.as_deref(), Some("failed"));
        }

        #[test]
        fn stopping_before_activation_preserves_mission_editability_but_a_native_start_does_not() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            for terminal in [false, true] {
                for activated in [true, false] {
                    let (store, d) = crate::store::test_store();
                    let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&r);
                    let task = store.create_tasks(vec![NewTask {
                        workspace:d.path().to_string_lossy().to_string(), title:"Not yet executed".into(),
                        priority:"p2".into(), created_by:"operator".into(), ..Default::default()
                    }]).unwrap()[0].id;
                    let target = launched(&store, d.path(), Some(task));
                    let peer = launched(&store, d.path(), None);
                    store.claim_task(task, &target.id).unwrap();
                    store.send_mail(Some(target.workspace_id), Some(&peer.id), Some(&target.id), "Unread context", "Keep this message").unwrap();
                    store.set_pending(&target.id, "resume", "Queued operator work", false).unwrap();
                    r.reserve(&target.id, terminal).unwrap();
                    let pending = store.peek_pending(&target.id).unwrap().unwrap();
                    let canary = d.path().join("stopped-native.txt");
                    let suspended = suspended_native(&canary_script(&canary));
                    let run = store.start_run(&target.id, if terminal { "interactive" } else { "resume" },
                        &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                    let stop = || {
                        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/stop", target.id), Some(&json!({}))).unwrap();
                        assert_eq!(status, 200, "{body}");
                        assert_eq!(body["was_running"], true);
                    };
                    if activated {
                        let mut native = r.attach(&target.id, run, suspended, None).unwrap();
                        wait_for_canary(&canary);
                        stop();
                        let code = native.child.wait().unwrap().code().map(i64::from);
                        if terminal {
                            r.finish_terminal(&target.id, run, code);
                        } else {
                            r.finish(&target.id, run, code, "").unwrap();
                        }
                    } else {
                        stop();
                        let error = match r.attach(&target.id, run, suspended, None) {
                            Err(e) => e,
                            Ok(mut native) => {
                                native.job.terminate();
                                native.child.wait().unwrap();
                                panic!("Stop must not release the suspended native thread");
                            }
                        };
                        assert_eq!(error.code, "SESSION_STOPPED");
                        r.reject_startup(run, error, std::path::Path::new("powershell.exe"));
                        r.release(&target.id, 0);
                        assert!(!canary.exists(), "the stopped process must never execute");
                    }
                    assert_eq!(store.session(&target.id).unwrap().state, "stopped");
                    assert!(store.peek_pending(&target.id).unwrap().is_none());
                    assert_eq!(store.unread_mail(&store.session(&target.id).unwrap(), false).unwrap().len(), 1);
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{task}/action"),
                        Some(&json!({"action":"reopen"}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{task}"),
                        Some(&json!({"title":"Still editable before a native start"}))).unwrap();
                    assert_eq!(status, if activated { 409 } else { 200 },
                        "terminal={terminal}/activated={activated}: editability must follow actual native execution: {body}");
                    assert_eq!(store.run_count(&target.id).unwrap(), i64::from(activated));
                    assert_eq!(store.task_has_run(task).unwrap(), activated);
                }
            }
        }

        fn stopped_attempt_survives_recovery(action: &str) {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            for terminal in [false, true] {
                for activated in [false, true] {
                    let (store, d) = crate::store::test_store();
                    let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&r);
                    let task = store.create_tasks(vec![NewTask {
                        workspace:d.path().to_string_lossy().to_string(), title:"Durably stopped".into(),
                        priority:"p2".into(), created_by:"operator".into(), ..Default::default()
                    }]).unwrap()[0].id;
                    let target = launched(&store, d.path(), Some(task));
                    let peer = launched(&store, d.path(), None);
                    store.claim_task(task, &target.id).unwrap();
                    store.send_mail(Some(target.workspace_id), Some(&peer.id), Some(&target.id), "Unread context", "Keep this message").unwrap();
                    store.set_pending(&target.id, "resume", "Queued operator work", false).unwrap();
                    r.reserve(&target.id, terminal).unwrap();
                    let pending = store.peek_pending(&target.id).unwrap().unwrap();
                    let canary = d.path().join("stopped-before-recovery.txt");
                    let mut suspended = Some(suspended_native(&canary_script(&canary)));
                    let run = store.start_run(&target.id, if terminal { "interactive" } else { "resume" },
                        &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                    let mut native = if activated {
                        let native = r.attach(&target.id, run, suspended.take().unwrap(), None).unwrap();
                        wait_for_canary(&canary);
                        Some(native)
                    } else {
                        None
                    };
                    let (path, body) = if action == "stop" {
                        (format!("/api/sessions/{}/stop", target.id), json!({}))
                    } else {
                        (format!("/api/missions/{task}/action"), json!({"action":action}))
                    };
                    let (status, body) = crate::web::operator_call(&app, "POST", &path, Some(&body)).unwrap();
                    assert_eq!(status, 200, "{body}");
                    assert_eq!(store.session(&target.id).unwrap().state, "stopped");
                    if let Some(native) = &mut native {
                        native.child.wait().unwrap();
                    }
                    if let Some(suspended) = suspended {
                        suspended.abandon();
                    }
                    drop(native);
                    drop(app);
                    drop(r);
                    drop(store);
                    let store = Store::open(&d.path().join("state")).unwrap();
                    let restarted = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&restarted);
                    let recovered = store.recover_interrupted().unwrap();
                    assert_eq!(store.session(&target.id).unwrap().state, "stopped",
                        "{action}/terminal={terminal}/activated={activated}: recovery must preserve the acknowledged Stop without waiting for its old callback");
                    assert!(!recovered.contains(&target.id));
                    assert_eq!(canary.exists(), activated);
                    assert!(store.peek_pending(&target.id).unwrap().is_none());
                    assert_eq!(store.unread_mail(&store.session(&target.id).unwrap(), false).unwrap().len(), 1);
                    assert!(!store.queue_mail_wake(&target.id).unwrap());
                    assert_eq!(store.run_count(&target.id).unwrap(), i64::from(activated));
                    assert_eq!(store.task_has_run(task).unwrap(), activated);
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{task}/action"),
                        Some(&json!({"action":"reopen"}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{task}"),
                        Some(&json!({"title":"Editable only before native activation"}))).unwrap();
                    assert_eq!(status, if activated { 409 } else { 200 }, "{body}");
                }
            }
        }

        #[test]
        fn public_stop_before_callback_survives_recovery() {
            stopped_attempt_survives_recovery("stop");
        }

        #[test]
        fn public_cancel_before_callback_survives_recovery() {
            stopped_attempt_survives_recovery("cancel");
        }

        #[test]
        fn public_reopen_before_callback_survives_recovery() {
            stopped_attempt_survives_recovery("reopen");
        }

        #[test]
        fn a_public_open_cannot_clear_a_stop_after_its_slot_was_reserved() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            let (store, d) = crate::store::test_store();
            store.update_settings(&json!({"copilot_path":d.path().join("missing.exe").to_string_lossy()})).unwrap();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let target = launched(&store, d.path(), None);
            r.stop(&target.id).unwrap();
            r.reserve(&target.id, true).unwrap();
            assert_eq!(store.session(&target.id).unwrap().state, "idle",
                "terminal continuation must be recorded before exposing its reservation to Stop");
            assert!(r.stop(&target.id).unwrap());
            r.release(&target.id, 0);
            let mut violation = None;
            for attempt in 0..64 {
                let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/stop", target.id), Some(&json!({}))).unwrap();
                assert_eq!(status, 200, "{body}");
                let opening = {
                    let app = app.clone();
                    let id = target.id.clone();
                    let handle = runtime.handle().clone();
                    std::thread::spawn(move || {
                        let _entered = handle.enter();
                        crate::web::operator_call(&app, "POST", &format!("/api/sessions/{id}/open"), Some(&json!({})))
                    })
                };
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !r.is_running(&target.id) && !opening.is_finished() && std::time::Instant::now() < deadline {
                    std::thread::yield_now();
                }
                if r.is_running(&target.id) {
                    r.stop(&target.id).unwrap();
                    while !opening.is_finished() {
                        let state = store.session(&target.id).unwrap().state;
                        if state != "stopped" {
                            violation = Some((attempt, state));
                            break;
                        }
                        std::thread::yield_now();
                    }
                }
                let (status, body) = opening.join().unwrap().unwrap();
                assert_ne!(status, 200, "the intentionally missing CLI cannot open a terminal: {body}");
                if violation.is_some() {
                    break;
                }
            }
            assert!(violation.is_none(), "a stale Open persisted a new state after Stop returned: {violation:?}");
        }

        #[test]
        fn parent_reopen_persists_child_unassignment_before_callback_recovery() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            for terminal in [false, true] {
                for activated in [false, true] {
                    let (store, d) = crate::store::test_store();
                    let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&r);
                    let parent = store.create_tasks(vec![NewTask {
                        workspace:d.path().to_string_lossy().to_string(), title:"Parent to reopen".into(),
                        priority:"p2".into(), created_by:"operator".into(), ..Default::default()
                    }]).unwrap()[0].id;
                    let child = store.create_tasks(vec![NewTask {
                        workspace:d.path().to_string_lossy().to_string(), title:"Unassigned on Stop".into(),
                        priority:"p2".into(), created_by:"operator".into(), parent_id:Some(parent), auto:true, ..Default::default()
                    }]).unwrap()[0].id;
                    let target = launched(&store, d.path(), Some(child));
                    store.claim_task(child, &target.id).unwrap();
                    store.set_pending(&target.id, "resume", "Child work", false).unwrap();
                    r.reserve(&target.id, terminal).unwrap();
                    let pending = store.peek_pending(&target.id).unwrap().unwrap();
                    let canary = d.path().join("parent-reopen-child.txt");
                    let mut suspended = Some(suspended_native(&canary_script(&canary)));
                    let run = store.start_run(&target.id, if terminal { "interactive" } else { "resume" },
                        &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                    let mut native = if activated {
                        let native = r.attach(&target.id, run, suspended.take().unwrap(), None).unwrap();
                        wait_for_canary(&canary);
                        Some(native)
                    } else {
                        None
                    };
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{parent}/action"),
                        Some(&json!({"action":"reopen"}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                    if let Some(native) = &mut native {
                        native.child.wait().unwrap();
                    }
                    if let Some(suspended) = suspended {
                        suspended.abandon();
                    }
                    drop(native);
                    drop(app);
                    drop(r);
                    drop(store);
                    let store = Store::open(&d.path().join("state")).unwrap();
                    store.recover_interrupted().unwrap();
                    let restarted = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&restarted);
                    assert_eq!(store.session(&target.id).unwrap().state, "stopped");
                    assert_eq!(canary.exists(), activated);
                    let unassigned = store.task(child).unwrap();
                    assert_eq!(unassigned.status, "open", "parent reopen must durably release its stopped child before callback loss");
                    assert!(unassigned.owner_session.is_none() && !unassigned.auto);
                    assert_eq!(store.task_has_run(child).unwrap(), activated);
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{child}"),
                        Some(&json!({"title":"Editable only if never activated"}))).unwrap();
                    assert_eq!(status, if activated { 409 } else { 200 }, "{body}");
                    let replacement = launched(&store, d.path(), Some(child));
                    assert!(matches!(store.claim_task(child, &replacement.id).unwrap(), ClaimOutcome::Claimed),
                        "another conversation must be able to claim the stopped child's work");
                }
            }

        }

        #[test]
        fn parent_reopen_releases_only_the_selected_unbound_mission_before_recovery() {
            let runtime = tokio::runtime::Runtime::new().unwrap();
            let _entered = runtime.enter();
            for claim_parent in [false, true] {
                let (store, d) = crate::store::test_store();
                store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
                let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                let app = test_app(&r);
                let task = |title: &str, parent_id| NewTask {
                    workspace:d.path().to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
                    parent_id, created_by:"operator".into(), ..Default::default()
                };
                let other = store.create_tasks(vec![task("Unrelated older ownership", None)]).unwrap()[0].id;
                let parent = store.create_tasks(vec![task("Parent to reopen", None)]).unwrap()[0].id;
                let child = store.create_tasks(vec![task("Manually claimed child", Some(parent))]).unwrap()[0].id;
                let selected = if claim_parent { parent } else { child };
                let (status, body) = crate::web::operator_call(&app, "POST", "/api/sessions", Some(&json!({
                    "workspace":d.path().to_string_lossy(),"agent":"writer","prompt":"Manual conversation"
                }))).unwrap();
                assert_eq!(status, 200, "{body}");
                let id = body["session"]["id"].as_str().unwrap().to_owned();
                assert!(store.session(&id).unwrap().task_id.is_none());
                call_mcp(&app, &id, "take_mission", json!({"mission":other}));
                call_mcp(&app, &id, "take_mission", json!({"mission":selected}));
                assert_eq!(store.current_task(&store.session(&id).unwrap()).unwrap().unwrap().id, selected);
                r.reserve(&id, false).unwrap();
                let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{parent}/action"),
                    Some(&json!({"action":"reopen"}))).unwrap();
                assert_eq!(status, 200, "{body}");
                drop(app);
                drop(r);
                drop(store);
                let store = Store::open(&d.path().join("state")).unwrap();
                store.recover_interrupted().unwrap();
                let restarted = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                let app = test_app(&restarted);
                assert_eq!(store.session(&id).unwrap().state, "stopped");
                let released = store.task(selected).unwrap();
                assert_eq!(released.status, "open");
                assert!(released.owner_session.is_none() && !released.auto,
                    "the selected unbound mission must be released before its old callback can be lost");
                assert_eq!(store.task(other).unwrap().owner_session.as_deref(), Some(id.as_str()),
                    "closing the selected mission must not release unrelated older ownership");
                let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{selected}"),
                    Some(&json!({"title":"Unstarted and editable"}))).unwrap();
                assert_eq!(status, 200, "{body}");
                let replacement = launched(&store, d.path(), None);
                call_mcp(&app, &replacement.id, "take_mission", json!({"mission":selected}));
                assert_eq!(store.task(selected).unwrap().owner_session.as_deref(), Some(replacement.id.as_str()));
            }
        }
    }

    fn queued_team_wake(r: &Arc<Runner>, dir: &std::path::Path, kind: &str) -> SessionRow {
        let store = &r.store;
        let parent = store.create_tasks(vec![NewTask {
            workspace:dir.to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let lead = launched(store, dir, Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        let initial = store.start_run(&lead.id, "start", "Initial work", "guarded", "", None).unwrap();
        store.end_run(initial, Some(0), "ok").unwrap();
        store.set_state(&lead.id, "idle", None).unwrap();
        if kind == "subtasks" {
            let child = store.create_tasks(vec![NewTask {
                workspace:dir.to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
                parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            r.on_task_completed(&store.complete_task(child, None, "Research result").unwrap());
        } else {
            let sender = launched(store, dir, None);
            store.send_mail(None, Some(&sender.id), Some(&format!("T-{parent}")), "Peer reply", "New evidence").unwrap();
            assert!(store.queue_mail_wake(&lead.id).unwrap());
        }
        lead
    }

    fn turn_with_questions(r: &Arc<Runner>, app: &crate::app::Shared, dir: &std::path::Path, settled: bool, terminal: bool) -> (SessionRow, i64, String) {
        let target = launched(&r.store, dir, None);
        r.reserve(&target.id, terminal).unwrap();
        let run = r.store.start_run(&target.id, if terminal { "interactive" } else { "start" }, "Native work", "guarded", "", None).unwrap();
        r.procs.lock().unwrap().get_mut(&target.id).unwrap().run_id = run;
        call_mcp(app, &target.id, "publish_questions", json!({
            "title":"Native decision","questions":[{"id":"q","headline":"Which option?"}]
        }));
        let set = r.store.session_waiting_set(&target.id).unwrap().unwrap().id;
        if settled {
            call_mcp(app, &target.id, "settle_questions", json!({"setId":set,"summary":"Ready","brief":"Apply the agreed plan"}));
        }
        (target, run, set)
    }

    fn superseded_join(r: &Arc<Runner>, app: &crate::app::Shared, dir: &std::path::Path, had_native_turn: bool, budget: bool) -> (SessionRow, i64, Option<Value>) {
        let store = &r.store;
        store.ensure_builtins("copilot", &dir.join("assistant")).unwrap();
        let task = |title: &str, parent_id| NewTask {
            workspace:dir.to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
            parent_id, created_by:"operator".into(), ..Default::default()
        };
        let parent = store.create_tasks(vec![task("Lead", None)]).unwrap()[0].id;
        let lead = launched(store, dir, Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        if had_native_turn {
            let first = store.start_run(&lead.id, "start", "Earlier work", "guarded", "", None).unwrap();
            store.end_run(first, Some(0), "ok").unwrap();
            store.set_state(&lead.id, "idle", None).unwrap();
        }
        let card = if budget {
            let other = store.create_tasks(vec![task("Other owned mission", None)]).unwrap()[0].id;
            store.claim_task(other, &lead.id).unwrap();
            store.complete_task(other, Some(&lead.id), "Other result").unwrap();
            store.db().execute("INSERT INTO message_budgets(scope,used) VALUES(?1,10)", [format!("mission:{other}")]).unwrap();
            let peer = launched(store, dir, None);
            store.send_mail(None, Some(&peer.id), Some(&format!("T-{other}")), "Other context", "Preserve the displayed decision").unwrap();
            assert!(!store.queue_mail_wake(&lead.id).unwrap());
            Some(store.message_budget_card(&lead.id).unwrap().unwrap())
        } else { None };
        let child = store.create_tasks(vec![task("Final child", Some(parent))]).unwrap()[0].id;
        let (status, body) = crate::web::operator_call(app, "POST", &format!("/api/missions/{child}/action"), Some(&json!({"action":"cancel"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        let selected = store.peek_pending(&lead.id).unwrap().unwrap();
        r.reserve(&lead.id, false).unwrap();
        let run = store.start_run(&lead.id, if had_native_turn { "resume" } else { "start" }, &selected.prompt, "guarded", "", Some(&selected)).unwrap();
        let (status, body) = crate::web::operator_call(app, "POST", "/api/missions", Some(&json!({
            "workspace":dir.to_string_lossy(),"title":"New manual child","parent_id":parent,"agent":"writer","auto":false
        }))).unwrap();
        assert_eq!(status, 200, "{body}");
        let veto = store.activate_run(&lead.id, run, false, || Ok(())).unwrap_err();
        assert_eq!(veto.code, "PENDING_CHANGED");
        r.reject_startup(run, veto, std::path::Path::new("copilot.exe"));
        r.release(&lead.id, 0);
        (lead, parent, card)
    }

    #[test]
    fn terminal_slot_release_closes_its_native_input_receipt() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let target = launched(&store, d.path(), None);
        r.reserve(&target.id, true).unwrap();
        let run = store.start_run(&target.id, "interactive", "Terminal", "interactive", "", None).unwrap();
        r.procs.lock().unwrap().get_mut(&target.id).unwrap().run_id = run;
        let token = r.tokens.mint(&target.id);
        r.tokens.bind_run(&token, &target.id, run).unwrap();
        let actor = r.tokens.lookup(&token).unwrap().admit().unwrap().bound().clone();
        r.tokens.revoke(&token);
        let closed = {
            let r = r.clone();
            let id = target.id.clone();
            std::thread::spawn(move || r.finish_terminal(&id, run, Some(0)))
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while r.is_running(&target.id) {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        let (status, body) = crate::web::operator_call(&app, "POST", "/api/mail", Some(&json!({
            "workspace":target.workspace,"to":target.id,"subject":"Later input","body":"For the next native run"
        }))).unwrap();
        assert_eq!(status, 200, "{body}");
        let response = crate::mcp::handle(&app, actor, json!({
            "jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"messages","arguments":{}}
        })).unwrap();
        closed.join().unwrap();
        assert!(!response.to_string().contains("For the next native run"));
        assert_eq!(store.unread_mail(&target, false).unwrap().len(), 1);
    }

    #[test]
    fn causal_input_during_clean_exit_cannot_leave_an_obsolete_question_hold() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for action in ["answers", "start"] {
            for publish in [false, true] {
                for attempt in 0..128 {
                    let (store, d) = crate::store::test_store();
                    let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&r);
                    let (target, run, set) = turn_with_questions(&r, &app, d.path(), action == "start", false);
                    let finished = {
                        let r = r.clone();
                        let id = target.id.clone();
                        std::thread::spawn(move || r.finish(&id, run, Some(0), "").unwrap())
                    };
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while store.run(run).unwrap().outcome.is_none() {
                        assert!(std::time::Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/{action}"),
                        Some(&json!({"allow_publish":publish,"answers":[{"question_id":"q","kind":"own","words":"Exit boundary answer"}]}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                    finished.join().unwrap();
                    store.inbox_to_pending(&target.id, |msgs| prompts::messages(&names("Operator"), msgs)).unwrap();
                    assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
                        "{action}/publish={publish}/attempt={attempt}: resolved input must remain dispatchable after clean exit");
                }
            }
        }
    }

    #[test]
    fn resolving_a_question_does_not_acknowledge_a_failed_native_turn() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for terminal in [false, true] {
            for action in ["answers", "start"] {
                for publish in [false, true] {
                    let (store, d) = crate::store::test_store();
                    let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&r);
                    let (target, run, set) = turn_with_questions(&r, &app, d.path(), action == "start", terminal);
                    if terminal {
                        r.finish_terminal(&target.id, run, Some(2));
                    } else {
                        r.settle_run(&target.id, run, Some(2), "Native failure").unwrap();
                    }
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/{action}"),
                        Some(&json!({"allow_publish":publish,"answers":[{"question_id":"q","kind":"own","words":"Resolve the question only"}]}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                    assert!(!store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
                        "terminal={terminal}/{action}/publish={publish}: a causal answer cannot release native failure");
                    assert!(store.peek_pending(&target.id).unwrap().is_some() || store.has_operator_messages(&target.id).unwrap(),
                        "the input must remain durable");
                    let retry_text = format!("Retry after acknowledging the native error: {}", "x".repeat(9000));
                    if terminal {
                        r.resume(&target.id, Some(&retry_text)).unwrap();
                    } else {
                        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/message", target.id),
                            Some(&json!({"text":retry_text}))).unwrap();
                        assert_eq!(status, 200, "{body}");
                        r.release_after_run(&target.id, run).unwrap();
                    }
                    assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
                        "the acknowledgment must authorize existing earlier input even when its own words need a later batch");
                    r.reserve(&target.id, false).unwrap();
                    let pending = store.peek_pending(&target.id).unwrap().unwrap();
                    let retry = store.start_run(&target.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                    call_mcp(&app, &target.id, "set_attention", json!({"message":"New attention during the retry"}));
                    let veto = store.activate_run(&target.id, retry, false, || Ok(())).unwrap_err();
                    r.reject_startup(retry, veto, std::path::Path::new("copilot.exe"));
                    r.release(&target.id, 0);
                    store.clear_attention(&target.id).unwrap();
                    assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
                        "clearing a newer attention veto must not reinstate the acknowledged old failure");
                }
            }
        }
    }

    #[test]
    fn an_older_live_message_precedes_a_newer_publish_approved_brief() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let (target, run, set) = turn_with_questions(&r, &app, d.path(), true, false);
        let earlier = format!("Earlier operator instruction: {}", "x".repeat(9000));
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/message", target.id), Some(&json!({"text":earlier}))).unwrap();
        assert_eq!(status, 200, "{body}");
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/start"), Some(&json!({"allow_publish":true}))).unwrap();
        assert_eq!(status, 200, "{body}");
        r.finish(&target.id, run, Some(0), "").unwrap();
        let first = store.peek_pending(&target.id).unwrap().unwrap();
        assert!(first.prompt.contains("Earlier operator instruction"), "older inbox input must precede the newer queued brief");
        assert!(!first.publish, "the older batch must not borrow a later part's publishing approval");
        let run = store.start_run(&target.id, "resume", &first.prompt, "guarded", "", Some(&first)).unwrap();
        store.end_run(run, Some(0), "ok").unwrap();
        let next = store.peek_pending(&target.id).unwrap().unwrap();
        assert!(next.prompt.contains("Apply the agreed plan") && next.publish);
    }

    #[test]
    fn a_later_selected_brief_cannot_start_ahead_of_older_inbox_input() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let (target, run, set) = turn_with_questions(&r, &app, d.path(), true, false);
        r.message(&target.id, "Earlier undelivered operator words").unwrap();
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/start"), Some(&json!({"allow_publish":true}))).unwrap();
        assert_eq!(status, 200, "{body}");
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&target.id, "idle", None).unwrap();
        r.release(&target.id, run);
        let later = store.peek_pending(&target.id).unwrap().unwrap();
        let error = store.start_run(&target.id, "resume", &later.prompt, "guarded", "", Some(&later)).unwrap_err();
        assert_eq!(error.code, "PENDING_CHANGED");
        assert!(store.has_operator_messages(&target.id).unwrap());
    }

    #[test]
    fn a_startup_veto_recovers_earlier_input_under_a_later_oversized_retry() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let target = launched(&store, d.path(), None);
        r.message(&target.id, "Earlier operator instruction").unwrap();
        let earlier = store.peek_pending(&target.id).unwrap().unwrap();
        r.reserve(&target.id, false).unwrap();
        let run = store.start_run(&target.id, "start", &earlier.prompt, "guarded", "", Some(&earlier)).unwrap();
        call_mcp(&app, &target.id, "publish_questions", json!({
            "title":"New startup hold","questions":[{"id":"q","headline":"Proceed?"}]
        }));
        let veto = store.activate_run(&target.id, run, false, || Ok(())).unwrap_err();
        assert_eq!(veto.code, "SESSION_HELD");
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/message", target.id),
            Some(&json!({"text":format!("Proceed with the queued input: {}", "x".repeat(9000))}))).unwrap();
        assert_eq!(status, 200, "{body}");
        call_mcp(&app, &target.id, "publish_questions", json!({
            "title":"Later causal input","questions":[{"id":"later","headline":"Another choice?"}]
        }));
        let later: String = store.db().query_row("SELECT id FROM question_sets WHERE session_id=?1 AND title='Later causal input'",
            [&target.id], |r| r.get(0)).unwrap();
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{later}/answers"),
            Some(&json!({"allow_publish":true,"answers":[{"question_id":"later","kind":"own","words":"Input after the retry"}]}))).unwrap();
        assert_eq!(status, 200, "{body}");
        r.reject_startup(run, veto, std::path::Path::new("copilot.exe"));
        r.release(&target.id, 0);
        assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
            "the explicit retry must also cover earlier input restored from the unstarted run");
        let recovered = store.peek_pending(&target.id).unwrap().unwrap();
        assert!(recovered.prompt.contains("Earlier operator instruction"));
        assert!(!recovered.prompt.contains("Proceed with the queued input") && !recovered.publish);
        let retry = store.start_run(&target.id, "start", &recovered.prompt, "guarded", "", Some(&recovered)).unwrap();
        store.activate_run(&target.id, retry, false, || Ok(())).unwrap();
        store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
        let continuation = store.peek_pending(&target.id).unwrap().unwrap();
        assert!(continuation.prompt.contains("Proceed with the queued input") && !continuation.publish);
        let retry = store.start_run(&target.id, "resume", &continuation.prompt, "guarded", "", Some(&continuation)).unwrap();
        store.activate_run(&target.id, retry, false, || Ok(())).unwrap();
        store.finish_run(retry, Some(0), "ok", prompts::nudge).unwrap();
        assert!(store.peek_pending(&target.id).unwrap().unwrap().prompt.contains("Input after the retry"));
        assert!(!store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id),
            "later causal input must not borrow the earlier retry's acknowledgment of a different live hold");
    }

    #[test]
    fn superseded_joins_do_not_replace_the_last_successful_mail_wake() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let (lead, _, _) = superseded_join(&r, &app, d.path(), true, false);
        let peer = launched(&store, d.path(), None);
        call_mcp(&app, &peer.id, "message", json!({"to":lead.id,"subject":"New context","body":"Resume to coordinate the new child"}));
        assert!(store.queue_mail_wake(&lead.id).unwrap(), "a non-native veto must not hide the preceding successful turn");
    }

    #[test]
    fn superseded_joins_preserve_an_independent_displayed_budget_decision() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let (lead, _, before) = superseded_join(&r, &app, d.path(), true, true);
        let before = before.unwrap();
        let after = store.message_budget_card(&lead.id).unwrap().expect("a vetoed join did not consume the other mission's decision");
        assert_eq!(after["decision_id"], before["decision_id"]);
        assert_eq!(after["scope"], before["scope"]);
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/message-wakes", lead.id),
            Some(&json!({"action":"dismiss","scope":before["scope"],"decision_id":before["decision_id"]}))).unwrap();
        assert_eq!(status, 200, "{body}");
    }

    #[test]
    fn a_mission_with_only_superseded_attempts_remains_editable_after_reopen() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let (lead, parent, _) = superseded_join(&r, &app, d.path(), false, false);
        assert_eq!(store.run_count(&lead.id).unwrap(), 0);
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{parent}/action"), Some(&json!({"action":"reopen"}))).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["task"]["has_run"], false);
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{parent}"), Some(&json!({"title":"Still editable"}))).unwrap();
        assert_eq!(status, 200, "{body}");
    }

    #[test]
    fn a_reply_wait_ends_without_a_stall_nudge() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let task = store.create_tasks(vec![NewTask {
            workspace: d.path().to_string_lossy().to_string(), title: "Wait".into(),
            priority: "p2".into(), created_by: "operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let s = launched(&store, d.path(), Some(task));
        store.claim_task(task, &s.id).unwrap();
        let run = store.start_run(&s.id, "start", "work", "guarded", "", None).unwrap();
        store.set_state(&s.id, "running", Some("reply")).unwrap();
        r.settle_run(&s.id, run, Some(0), "").unwrap();
        let after = store.session(&s.id).unwrap();
        assert_eq!((after.state.as_str(), after.waiting.as_deref()), ("idle", Some("reply")));
        assert!(after.pending_kind.is_none());
        assert_eq!(after.nudges, 0);
    }

    #[test]
    fn direct_mail_left_at_turn_end_queues_one_durable_wake() {
        let (store, d) = crate::store::test_store();
        store.update_settings(&json!({"copilot_path": d.path().join("missing.exe").to_string_lossy()})).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        let sender = launched(&store, d.path(), None);
        let run = store.start_run(&target.id, "start", "work", "guarded", "", None).unwrap();
        store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Quarter", "Fiscal").unwrap();
        r.settle_run(&target.id, run, Some(0), "").unwrap();
        r.tick().unwrap();
        let queued = store.session(&target.id).unwrap();
        assert!(queued.pending_prompt.is_some());
        assert_eq!(store.unread_mail(&queued, false).unwrap()[0]["body"], "Fiscal");
        assert_eq!(queued.waiting.as_deref(), Some("failed"), "the intentionally missing CLI leaves this batch queued");
        assert_eq!(store.session_json(&queued).unwrap()["message_budget"]["used"], 1);
        r.tick().unwrap();
        assert_eq!(store.session_json(&store.session(&target.id).unwrap()).unwrap()["message_budget"]["used"], 1);
    }

    #[test]
    fn message_wakes_coalesce_and_stop_at_ten() {
        let (store, d) = crate::store::test_store();
        store.update_settings(&json!({"copilot_path": d.path().join("missing.exe").to_string_lossy()})).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        let sender = launched(&store, d.path(), None);
        let run = store.start_run(&target.id, "start", "work", "guarded", "", None).unwrap();
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&target.id, "idle", None).unwrap();
        for n in 1..=10 {
            for subject in ["Question", "Context"] {
                store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), subject, "Please reply").unwrap();
            }
            r.tick().unwrap();
            let s = store.session(&target.id).unwrap();
            assert!(s.pending_prompt.is_some());
            let delivered = store.unread_mail(&s, true).unwrap();
            assert_eq!(delivered.iter().map(|m| m["subject"].as_str().unwrap()).collect::<Vec<_>>(), vec!["Question", "Context"]);
            assert_eq!(store.session_json(&s).unwrap()["message_budget"]["used"], n, "one resume per batch, not per message");
            store.take_pending(&target.id).unwrap();
            store.set_state(&target.id, "idle", None).unwrap();
        }
        store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Eleventh", "Needs your approval").unwrap();
        r.tick().unwrap();
        let s = store.session(&target.id).unwrap();
        assert_eq!((s.state.as_str(), s.waiting.as_deref()), ("needs_you", Some("message_budget")));
        assert!(s.pending_prompt.is_none());
        assert_eq!(store.unread_mail(&s, false).unwrap().len(), 1);
        let desk = store.desk().unwrap();
        let requests: Vec<_> = desk["needs_you"].as_array().unwrap().iter().filter(|n| n["kind"] == "message_budget").collect();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0]["used"], 10);
        assert_eq!(requests[0]["limit"], 10);
    }

    #[test]
    fn queued_agent_mail_does_not_override_operator_holds() {
        let (store, d) = crate::store::test_store();
        store.update_settings(&json!({"copilot_path": d.path().join("missing.exe").to_string_lossy()})).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        for (state, waiting) in [
            ("stopped", None), ("needs_you", Some("interrupted")), ("needs_you", Some("failed")),
            ("needs_you", Some("questions")), ("needs_you", Some("settled")), ("needs_you", Some("attention")),
        ] {
            store.take_pending(&s.id).unwrap();
            store.set_pending(&s.id, "agent_message", "A queued message", false).unwrap();
            store.set_state(&s.id, state, waiting).unwrap();
            r.tick().unwrap();
            let after = store.session(&s.id).unwrap();
            assert_eq!((after.state.as_str(), after.waiting.as_deref()), (state, waiting));
            assert_eq!(after.pending_prompt.as_deref(), Some("A queued message"));
            assert_eq!(store.run_count(&s.id).unwrap(), 0);
        }
    }

    #[test]
    fn stopping_a_queued_wake_preserves_mail_for_explicit_continuation() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        let sender = launched(&store, d.path(), None);
        let run = store.start_run(&target.id, "initial", "Work", "guarded", "", None).unwrap();
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&target.id, "idle", None).unwrap();
        store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Evidence", "Do not lose this").unwrap();
        assert!(store.queue_mail_wake(&target.id).unwrap());
        r.stop(&target.id).unwrap();
        assert!(store.peek_pending(&target.id).unwrap().is_none());
        r.resume(&target.id, None).unwrap();
        let pending = store.peek_pending(&target.id).unwrap().unwrap();
        store.start_run(&target.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        let delivered = store.unread_mail(&target, true).unwrap();
        assert_eq!(delivered.len(), 1, "Stop before launch must preserve the unread batch");
        assert_eq!(delivered[0]["body"], "Do not lose this");
        assert!(store.unread_mail(&target, true).unwrap().is_empty());
        assert_eq!(store.message_budget_context(&target).unwrap().1["used"], 1);
    }

    #[test]
    fn large_mail_bodies_stay_out_of_windows_launch_arguments() {
        let (store, d) = crate::store::test_store();
        let target = launched(&store, d.path(), None);
        let sender = launched(&store, d.path(), None);
        let run = store.start_run(&target.id, "initial", "Work", "guarded", "", None).unwrap();
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&target.id, "idle", None).unwrap();
        for body in ["a".repeat(20_000), "b".repeat(20_000)] {
            store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Large", &body).unwrap();
        }
        assert!(store.queue_mail_wake(&target.id).unwrap());
        let pending = store.peek_pending(&target.id).unwrap().unwrap();
        assert!(pending.prompt.encode_utf16().count() < 1024, "mail must not overflow the Windows command line");
        let inbox = store.unread_mail(&target, true).unwrap();
        assert_eq!(inbox.len(), 2);
        assert_eq!(inbox[0]["body"].as_str().unwrap(), "a".repeat(20_000));
        assert_eq!(inbox[1]["body"].as_str().unwrap(), "b".repeat(20_000));
    }

    #[test]
    fn attention_cannot_mask_a_failed_run_or_release_it_for_mail() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        let sender = launched(&store, d.path(), None);
        let run = store.start_run(&target.id, "initial", "Work", "guarded", "", None).unwrap();
        store.end_run(run, Some(0), "ok").unwrap();
        let failed = store.start_run(&target.id, "resume", "Continue", "guarded", "", None).unwrap();
        store.set_attention(&target.id, "Look here", None).unwrap();
        r.settle_run(&target.id, failed, Some(2), "failed").unwrap();
        assert_eq!(store.session(&target.id).unwrap().waiting.as_deref(), Some("failed"));
        store.clear_attention(&target.id).unwrap();
        store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Reply", "Later").unwrap();
        assert!(!store.queue_mail_wake(&target.id).unwrap());
        assert_eq!(store.session(&target.id).unwrap().waiting.as_deref(), Some("failed"));
    }

    #[test]
    fn mail_requires_the_latest_run_to_have_succeeded() {
        let (store, d) = crate::store::test_store();
        let target = launched(&store, d.path(), None);
        let sender = launched(&store, d.path(), None);
        for outcome in ["ok", "failed"] {
            let run = store.start_run(&target.id, "resume", "Work", "guarded", "", None).unwrap();
            store.end_run(run, Some(if outcome == "ok" { 0 } else { 2 }), outcome).unwrap();
        }
        store.set_state(&target.id, "idle", None).unwrap();
        store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Reply", "Must wait").unwrap();
        assert!(!store.queue_mail_wake(&target.id).unwrap(), "an old successful run does not authorize another automatic run");
        assert!(store.peek_pending(&target.id).unwrap().is_none());
    }

    #[test]
    fn late_startup_callbacks_do_not_overwrite_stop() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let attempt = store.launch_attempt(&target.id, None).unwrap();
        let callback = {
            let r = r.clone();
            let barrier = barrier.clone();
            let id = target.id.clone();
            std::thread::spawn(move || {
                barrier.wait();
                r.fail_launch(&id, "A delayed startup failure", &attempt);
            })
        };
        r.stop(&target.id).unwrap();
        barrier.wait();
        callback.join().unwrap();
        assert_eq!(store.session(&target.id).unwrap().state, "stopped");
        assert!(store.peek_pending(&target.id).unwrap().is_none());
    }

    #[test]
    fn a_failed_start_cannot_requeue_after_stop() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        store.set_pending(&target.id, "resume", "Undelivered startup work", false).unwrap();
        let pending = store.peek_pending(&target.id).unwrap().unwrap();
        let run = store.start_run(&target.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        r.stop(&target.id).unwrap();
        store.end_run(run, None, "failed_to_start").unwrap();
        store.restore_run_pending(run).unwrap();
        assert!(store.peek_pending(&target.id).unwrap().is_none());
    }

    #[test]
    fn a_stop_during_startup_survives_a_failed_process_resume() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let target = launched(&store, d.path(), None);
        r.reserve(&target.id, false).unwrap();
        store.set_pending(&target.id, "resume", "Queued work", false).unwrap();
        let pending = store.peek_pending(&target.id).unwrap().unwrap();
        let mut attempt = store.launch_attempt(&target.id, Some(&pending)).unwrap();
        let run = store.start_run(&target.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        attempt.record_run(run);
        assert!(r.stop(&target.id).unwrap(), "the reserved process has not attached its job yet");
        store.end_run(run, None, "failed_to_start").unwrap();
        store.restore_run_pending(run).unwrap();
        r.release(&target.id, 0);
        r.fail_launch(&target.id, "The suspended process could not resume", &attempt);
        assert_eq!(store.session(&target.id).unwrap().state, "stopped");
        assert!(store.peek_pending(&target.id).unwrap().is_none());
        assert!(!r.is_running(&target.id));
    }

    #[test]
    #[cfg(windows)]
    fn operator_holds_never_release_the_suspended_process() {
        for (hold, expected_error) in [("stop", "SESSION_STOPPED"), ("questions", "SESSION_HELD")] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let target = launched(&store, d.path(), None);
            r.reserve(&target.id, false).unwrap();
            let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
            let mut cmd = Command::new(exe);
            cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", "exit 0"])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let suspended = process::spawn_suspended(&mut cmd, false, true).unwrap();
            store.set_pending(&target.id, "resume", "Undelivered work", false).unwrap();
            let selected = store.peek_pending(&target.id).unwrap().unwrap();
            let token = r.tokens.mint(&target.id);
            let bound = r.tokens.lookup(&token).unwrap().admit().unwrap().bound().clone();
            r.tokens.revoke(&token);
            let run = store.start_run(&target.id, "start", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let startup = {
                let r = r.clone();
                let id = target.id.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    let released = match r.attach(&id, run, suspended, None) {
                        Ok(mut owned) => {
                            owned.child.wait().unwrap();
                            true
                        }
                        Err(e) => {
                            assert_eq!(e.code, expected_error);
                            false
                        }
                    };
                    r.store.end_run(run, None, if hold == "stop" { "stopped" } else { "failed_to_start" }).unwrap();
                    r.store.restore_run_pending(run).unwrap();
                    r.release(&id, run);
                    r.release(&id, 0);
                    released
                })
            };
            if hold == "stop" {
                assert!(r.stop(&target.id).unwrap());
            } else {
                let app = Arc::new(crate::app::App {
                    store:store.clone(), runner:r.clone(), tokens:r.tokens.clone(), port:1, operator_token:"x".into(),
                    stream_tickets:Default::default(), closing:tokio::sync::watch::channel(false).1,
                });
                let response = crate::mcp::handle(&app, bound, json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call", "params":{
                        "name":"publish_questions", "arguments":{"title":"Late question","questions":[{"id":"q","headline":"Fiscal?"}]}
                    }
                })).unwrap();
                assert_eq!(response["result"]["isError"], false, "{response}");
                assert_eq!(store.session(&target.id).unwrap().state, "running");
            }
            barrier.wait();
            assert!(!startup.join().unwrap(), "The operator hold arrived before startup continued; the native thread must never be released");
            assert_eq!(store.session(&target.id).unwrap().state, if hold == "stop" { "stopped" } else { "needs_you" });
            if hold == "questions" {
                assert_eq!(store.session_waiting_set(&target.id).unwrap().unwrap().state, "open");
                assert_eq!(store.peek_pending(&target.id).unwrap().unwrap().prompt, selected.prompt);
            }
            assert!(!r.is_running(&target.id));
        }
    }

    #[test]
    fn operator_resumes_override_existing_but_not_new_question_holds() {
        for action in ["resume", "message", "new_question", "settle", "attention"] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let target = launched(&store, d.path(), None);
            store.publish_questions(&target.id, &json!({
                "title":"Existing question","questions":[{"id":"q1","headline":"Which option?"}]
            })).unwrap();
            let set = store.session_waiting_set(&target.id).unwrap().unwrap().id;
            store.set_state(&target.id, "needs_you", Some("questions")).unwrap();
            if action == "message" {
                r.message(&target.id, "Continue with the conservative option").unwrap();
            } else {
                r.resume(&target.id, Some("Continue with the conservative option")).unwrap();
            }
            let pending = store.peek_pending(&target.id).unwrap().unwrap();
            let run = store.start_run(&target.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            if action == "new_question" {
                store.publish_questions(&target.id, &json!({
                    "setId":set,"title":"Existing question","questions":[{"id":"q2","headline":"One more decision?"}]
                })).unwrap();
            } else if action == "settle" {
                store.settle_questions(&target.id, &set, "Plan ready", "Implement after approval").unwrap();
            } else if action == "attention" {
                call_mcp(&test_app(&r), &target.id, "set_attention", json!({"message":"New operator decision"}));
            }
            let activation = store.activate_run(&target.id, run, false, || Ok(()));
            if matches!(action, "new_question" | "settle" | "attention") {
                assert_eq!(activation.unwrap_err().code, "SESSION_HELD");
                assert_eq!(store.session(&target.id).unwrap().state, "needs_you");
            } else {
                assert!(activation.is_ok(), "{action} must still override an existing hold: {activation:?}");
            }
            assert_eq!(store.session_waiting_set(&target.id).unwrap().unwrap().id, set);
        }
    }

    #[test]
    fn explicit_operator_continuations_pass_restored_team_wakes() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for kind in ["subtasks", "agent_message"] {
            for action in ["resume", "message", "message_during_cleanup", "follow_up"] {
                let (store, d) = crate::store::test_store();
                let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                let app = test_app(&r);
                let lead = queued_team_wake(&r, d.path(), kind);
                r.reserve(&lead.id, false).unwrap();
                let selected = store.peek_pending(&lead.id).unwrap().unwrap();
                let run = store.start_run(&lead.id, kind, &selected.prompt, "guarded", "", Some(&selected)).unwrap();
                call_mcp(&app, &lead.id, "publish_questions", json!({
                    "title":"Late question","questions":[{"id":"q","headline":"Which option?"}]
                }));
                let veto = store.activate_run(&lead.id, run, false, || Ok(())).unwrap_err();
                let continue_operator = || {
                    if action == "follow_up" {
                        let (status, body) = crate::web::operator_call(&app, "POST",
                            &format!("/api/missions/{}/action", lead.task_id.unwrap()),
                            Some(&json!({"action":"follow_up","text":"Continue with the conservative option"}))).unwrap();
                        assert_eq!(status, 200, "{body}");
                        return;
                    }
                    let route = if action == "resume" { "resume" } else { "message" };
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/{route}", lead.id),
                        Some(&json!({"text":"Continue with the conservative option"}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                };
                if action == "message_during_cleanup" {
                    continue_operator();
                }
                assert_eq!(r.reject_startup(run, veto, std::path::Path::new("copilot.exe")).code, "SESSION_HELD");
                r.release(&lead.id, 0);
                if action != "message_during_cleanup" {
                    continue_operator();
                }
                assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == lead.id),
                    "{kind}/{action}: accepted operator words must not remain behind a held automatic part");
                let pending = store.peek_pending(&lead.id).unwrap().unwrap();
                assert!(pending.prompt.contains("Continue with the conservative option"));
                let run = store.start_run(&lead.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                store.activate_run(&lead.id, run, false, || Ok(())).unwrap();
                assert!(store.session_waiting_set(&lead.id).unwrap().is_some());
            }
        }
    }

    #[test]
    fn answers_during_native_veto_cleanup_recover_without_a_manual_resume() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for action in ["answers", "start", "new_question"] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let lead = queued_team_wake(&r, d.path(), "subtasks");
            r.reserve(&lead.id, false).unwrap();
            let selected = store.peek_pending(&lead.id).unwrap().unwrap();
            let run = store.start_run(&lead.id, "subtasks", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
            call_mcp(&app, &lead.id, "publish_questions", json!({
                "title":"Late question","questions":[{"id":"q","headline":"Which option?"}]
            }));
            let set = store.session_waiting_set(&lead.id).unwrap().unwrap().id;
            if action == "start" {
                call_mcp(&app, &lead.id, "settle_questions", json!({
                    "setId":set,"summary":"Plan ready","brief":"Delivery during cleanup"
                }));
            }
            let veto = store.activate_run(&lead.id, run, false, || Ok(())).unwrap_err();
            assert_eq!(veto.code, "SESSION_HELD");
            let route = if action == "start" { "start" } else { "answers" };
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/{route}"),
                Some(&json!({"answers":[{"question_id":"q","kind":"own","words":"Delivery during cleanup"}]}))).unwrap();
            assert_eq!(status, 200, "{body}");
            if action == "new_question" {
                call_mcp(&app, &lead.id, "publish_questions", json!({
                    "title":"New hold","questions":[{"id":"q2","headline":"Another decision?"}]
                }));
            }
            assert_eq!(r.reject_startup(run, veto, std::path::Path::new("copilot.exe")).code, "SESSION_HELD");
            r.release(&lead.id, 0);
            for id in store.sessions_with_inbox().unwrap() {
                if !r.is_running(&id) {
                    store.inbox_to_pending(&id, |msgs| prompts::messages(&names("Operator"), msgs)).unwrap();
                }
            }
            assert!(store.peek_pending(&lead.id).unwrap().unwrap().prompt.contains("Delivery during cleanup"));
            let ready = store.sessions_with_pending().unwrap().iter().any(|s| s.id == lead.id);
            assert_eq!(ready, action != "new_question", "{action}: reconcile only the obsolete question hold");
            if ready {
                let pending = store.peek_pending(&lead.id).unwrap().unwrap();
                let next = store.start_run(&lead.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                store.activate_run(&lead.id, next, false, || Ok(())).unwrap();
            }
        }
    }

    #[test]
    fn delayed_sibling_reports_do_not_repeat_a_consumed_join() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let task = |title: &str, parent_id| NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
            parent_id, created_by:"operator".into(), ..Default::default()
        };
        let parent = store.create_tasks(vec![task("Lead", None)]).unwrap()[0].id;
        let lead = launched(&store, d.path(), Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        let children = store.create_tasks(vec![task("First", Some(parent)), task("Second", Some(parent))]).unwrap();
        let first = store.complete_task(children[0].id, None, "First result").unwrap();
        let second = launched(&store, d.path(), Some(children[1].id));
        store.claim_task(children[1].id, &second.id).unwrap();
        call_mcp(&app, &second.id, "report", json!({"result":"Second result"}));
        let selected = store.peek_pending(&lead.id).unwrap().unwrap();
        let run = store.start_run(&lead.id, "subtasks", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
        r.on_task_completed(&first);
        assert!(store.peek_pending(&lead.id).unwrap().is_none(), "a delayed report callback must not repeat the consumed generation");
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&lead.id, "idle", None).unwrap();
        r.close_task(first.id, "reopen").unwrap();
        r.on_task_completed(&store.complete_task(first.id, None, "New first result").unwrap());
        assert!(store.peek_pending(&lead.id).unwrap().is_some(), "new child work still gets a fresh join");
    }

    #[test]
    fn new_mcp_holds_after_operator_intent_veto_selection_before_start() {
        for hold in ["questions", "settled", "attention"] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let target = launched(&store, d.path(), None);
            store.publish_questions(&target.id, &json!({
                "title":"Existing question","questions":[{"id":"q","headline":"Which option?"}]
            })).unwrap();
            let set = store.session_waiting_set(&target.id).unwrap().unwrap().id;
            store.set_state(&target.id, "needs_you", Some("questions")).unwrap();
            r.resume(&target.id, Some("Continue past the existing question")).unwrap();
            let selected = store.peek_pending(&target.id).unwrap().unwrap();
            match hold {
                "questions" => call_mcp(&app, &target.id, "publish_questions", json!({
                    "setId":set,"title":"Existing question","questions":[{"id":"q2","headline":"A newer decision?"}]
                })),
                "settled" => call_mcp(&app, &target.id, "settle_questions", json!({"setId":set,"summary":"Ready","brief":"Wait for approval"})),
                _ => call_mcp(&app, &target.id, "set_attention", json!({"message":"A newer decision"})),
            }
            assert_eq!(store.start_run(&target.id, "resume", &selected.prompt, "guarded", "", Some(&selected)).unwrap_err().code,
                "SESSION_HELD", "{hold}: an older operator intent cannot override a newer hold");
            assert_eq!(store.peek_pending(&target.id).unwrap().unwrap().prompt, selected.prompt);
        }
    }

    #[test]
    fn causal_answers_preserve_second_holds_and_previous_operator_overrides() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut failures = vec![];
        for action in ["answers", "start"] {
            for other in ["question", "attention", "overridden_attention", "overridden_question"] {
                for publish in [false, true] {
                    let (store, d) = crate::store::test_store();
                    let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
                    let app = test_app(&r);
                    let lead = queued_team_wake(&r, d.path(), "subtasks");
                    if other == "overridden_attention" {
                        store.set_attention(&lead.id, "Old attention", None).unwrap();
                        r.resume(&lead.id, Some("Continue despite that old attention")).unwrap();
                    } else if other == "overridden_question" {
                        call_mcp(&app, &lead.id, "publish_questions", json!({
                            "title":"Old question","questions":[{"id":"old","headline":"Old decision?"}]
                        }));
                        r.resume(&lead.id, Some("Continue despite that old question")).unwrap();
                    }
                    r.reserve(&lead.id, false).unwrap();
                    let selected = store.peek_pending(&lead.id).unwrap().unwrap();
                    let run = store.start_run(&lead.id, &selected.kind, &selected.prompt, "guarded", "", Some(&selected)).unwrap();
                    call_mcp(&app, &lead.id, "publish_questions", json!({
                        "title":"New question","questions":[{"id":"q","headline":"Which option?"}]
                    }));
                    let set = store.session_question_sets(&lead.id).unwrap().into_iter()
                        .find(|s| s.title == "New question").unwrap().id;
                    if action == "start" {
                        call_mcp(&app, &lead.id, "settle_questions", json!({"setId":set,"summary":"Ready","brief":"Apply the agreed plan"}));
                    }
                    if other == "question" {
                        call_mcp(&app, &lead.id, "publish_questions", json!({
                            "title":"Independent question","questions":[{"id":"other","headline":"Another decision?"}]
                        }));
                    } else if other == "attention" {
                        call_mcp(&app, &lead.id, "set_attention", json!({"message":"Independent new attention"}));
                    }
                    let veto = store.activate_run(&lead.id, run, false, || Ok(())).unwrap_err();
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/{action}"),
                        Some(&json!({"allow_publish":publish,"answers":[{"question_id":"q","kind":"own","words":"Agreed choice"}]}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                    r.reject_startup(run, veto, std::path::Path::new("copilot.exe"));
                    r.release(&lead.id, 0);
                    store.inbox_to_pending(&lead.id, |msgs| prompts::messages(&names("Operator"), msgs)).unwrap();
                    let ready = store.sessions_with_pending().unwrap().iter().any(|s| s.id == lead.id);
                    let expected = other.starts_with("overridden_");
                    if ready != expected {
                        failures.push(format!("{action}/{other}/publish={publish}:ready={ready}"));
                    } else if ready {
                        let pending = store.peek_pending(&lead.id).unwrap().unwrap();
                        let next = store.start_run(&lead.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
                        if let Err(e) = store.activate_run(&lead.id, next, false, || Ok(())) {
                            failures.push(format!("{action}/{other}/publish={publish}:{}", e.code));
                        }
                    }
                }
            }
        }
        assert!(failures.is_empty(), "causal hold ownership failed: {failures:?}");
    }

    #[test]
    fn public_message_cannot_clear_a_hold_published_after_its_words_commit() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        for attempt in 0..256 {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let target = launched(&store, d.path(), None);
            store.publish_questions(&target.id, &json!({
                "title":"Existing question","questions":[{"id":"q","headline":"Which option?"}]
            })).unwrap();
            let set = store.session_waiting_set(&target.id).unwrap().unwrap().id;
            let sender = {
                let app = app.clone();
                let id = target.id.clone();
                let handle = runtime.handle().clone();
                std::thread::spawn(move || {
                    let _entered = handle.enter();
                    let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{id}/message"),
                        Some(&json!({"text":"Earlier operator intent"}))).unwrap();
                    assert_eq!(status, 200, "{body}");
                })
            };
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !store.peek_pending(&target.id).unwrap().is_some_and(|p| p.prompt.contains("Earlier operator intent")) {
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
            store.publish_questions(&target.id, &json!({
                "setId":set,"title":"Existing question","questions":[{"id":"new","headline":"A later decision?"}]
            })).unwrap();
            sender.join().unwrap();
            assert_eq!(store.session(&target.id).unwrap().state, "needs_you",
                "attempt {attempt}: committing earlier words cannot erase the later real hold");
        }
    }

    #[test]
    fn clearing_an_attention_veto_does_not_invent_a_failed_native_run() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let target = launched(&store, d.path(), None);
        r.resume(&target.id, Some("Queued work")).unwrap();
        r.reserve(&target.id, false).unwrap();
        let pending = store.peek_pending(&target.id).unwrap().unwrap();
        let run = store.start_run(&target.id, "resume", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        call_mcp(&app, &target.id, "set_attention", json!({"message":"Decide first"}));
        let veto = store.activate_run(&target.id, run, false, || Ok(())).unwrap_err();
        r.reject_startup(run, veto, std::path::Path::new("copilot.exe"));
        r.release(&target.id, 0);
        let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/sessions/{}/clear-attention", target.id), None).unwrap();
        assert_eq!(status, 200, "{body}");
        assert_eq!(store.session(&target.id).unwrap().state, "idle", "a held suspended run never failed natively");
        assert!(store.sessions_with_pending().unwrap().iter().any(|s| s.id == target.id));
    }

    #[test]
    fn an_old_bound_reply_cannot_take_a_later_runs_undelivered_answer() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        let mut failures = vec![];
        for tool in ["recall", "state", "messages"] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let lead = queued_team_wake(&r, d.path(), "subtasks");
            let old = store.start_run(&lead.id, "resume", "Earlier native run", "guarded", "", None).unwrap();
            let token = r.tokens.mint(&lead.id);
            r.tokens.bind_run(&token, &lead.id, old).unwrap();
            let actor = r.tokens.lookup(&token).unwrap().admit().unwrap().bound().clone();
            r.tokens.revoke(&token);
            store.end_run(old, Some(0), "ok").unwrap();
            store.set_state(&lead.id, "idle", None).unwrap();
            r.reserve(&lead.id, false).unwrap();
            let selected = store.peek_pending(&lead.id).unwrap().unwrap();
            let run = store.start_run(&lead.id, "subtasks", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
            call_mcp(&app, &lead.id, "publish_questions", json!({
                "title":"New question","questions":[{"id":"q","headline":"Which option?"}]
            }));
            let set = store.session_waiting_set(&lead.id).unwrap().unwrap().id;
            let veto = store.activate_run(&lead.id, run, false, || Ok(())).unwrap_err();
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/questions/{set}/answers"),
                Some(&json!({"answers":[{"question_id":"q","kind":"own","words":"Answer for the next run only"}]}))).unwrap();
            assert_eq!(status, 200, "{body}");
            r.reject_startup(run, veto, std::path::Path::new("copilot.exe"));
            r.release(&lead.id, 0);
            let peer = launched(&store, d.path(), None);
            store.send_mail(None, Some(&peer.id), Some(&lead.id), "Later reply", "Team response for the next run only").unwrap();
            let response = crate::mcp::handle(&app, actor, json!({
                "jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":tool,"arguments":{}}
            })).unwrap();
            if response.to_string().contains("Team response for the next run only") {
                failures.push(format!("{tool}: stale reply returned later direct mail"));
            }
            store.inbox_to_pending(&lead.id, |msgs| prompts::messages(&names("Operator"), msgs)).unwrap();
            if !store.peek_pending(&lead.id).unwrap().unwrap().prompt.contains("Answer for the next run only") {
                failures.push(format!("{tool}: stale reply consumed the later answer"));
            }
            if store.unread_mail(&store.session(&lead.id).unwrap(), false).unwrap().is_empty() {
                failures.push(format!("{tool}: stale reply consumed later direct mail"));
            }
        }
        assert!(failures.is_empty(), "native receipt ownership failed: {failures:?}");
    }

    #[test]
    fn a_reply_rechecks_run_ownership_at_the_destructive_delivery_boundary() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let app = test_app(&r);
        let target = launched(&store, d.path(), None);
        let old = store.start_run(&target.id, "start", "Earlier native run", "guarded", "", None).unwrap();
        let token = r.tokens.mint(&target.id);
        r.tokens.bind_run(&token, &target.id, old).unwrap();
        let actor = r.tokens.lookup(&token).unwrap().admit().unwrap().bound().clone();
        let slot = r.procs.lock().unwrap();
        let reply = {
            let app = app.clone();
            std::thread::spawn(move || crate::mcp::handle(&app, actor, json!({
                "jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"remember",
                    "arguments":{"title":"Before boundary","body":"Earlier run reached its tool body"}}
            })).unwrap())
        };
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while store.search_project_knowledge(target.workspace_id, "Before boundary", 5).unwrap().is_empty() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        store.end_run(old, Some(0), "ok").unwrap();
        store.set_state(&target.id, "idle", None).unwrap();
        let current = store.start_run(&target.id, "resume", "Next native run", "guarded", "", None).unwrap();
        store.publish_questions(&target.id, &json!({
            "title":"Next run question","questions":[{"id":"q","headline":"Which option?"}]
        })).unwrap();
        let set = store.session_waiting_set(&target.id).unwrap().unwrap().id;
        store.answer_and_deliver(&set, &[json!({"question_id":"q","kind":"own","words":"Later choice"})],
            true, false, |_| "Later causal answer".into()).unwrap();
        let peer = launched(&store, d.path(), None);
        store.send_mail(None, Some(&peer.id), Some(&target.id), "Later reply", "Later direct mail").unwrap();
        drop(slot);
        let response = reply.join().unwrap();
        assert!(!response.to_string().contains("Later causal answer"), "run ownership must be rechecked after the tool body");
        assert!(store.has_operator_messages(&target.id).unwrap());
        assert_eq!(store.unread_mail(&target, false).unwrap().len(), 1);
        let token = r.tokens.mint(&target.id);
        r.tokens.bind_run(&token, &target.id, current).unwrap();
        let actor = r.tokens.lookup(&token).unwrap().admit().unwrap().bound().clone();
        let received = crate::mcp::handle(&app, actor, json!({
            "jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"messages","arguments":{}}
        })).unwrap();
        assert!(received.to_string().contains("Later causal answer") && received.to_string().contains("Later direct mail"));
        assert!(!store.has_operator_messages(&target.id).unwrap());
        assert!(store.unread_mail(&target, false).unwrap().is_empty());
        store.end_run(current, Some(0), "ok").unwrap();
    }

    #[test]
    fn child_closure_and_finished_team_follow_up_leave_the_lead_launchable() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _entered = runtime.enter();
        for action in ["cancel_child", "follow_up_team"] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let app = test_app(&r);
            let task = |title: &str, parent_id| NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
                parent_id, created_by:"operator".into(), ..Default::default()
            };
            let parent = store.create_tasks(vec![task("Lead", None)]).unwrap()[0].id;
            let lead = launched(&store, d.path(), Some(parent));
            store.claim_task(parent, &lead.id).unwrap();
            let child = store.create_tasks(vec![task("Research", Some(parent))]).unwrap()[0].id;
            let (target, body) = if action == "cancel_child" {
                (child, json!({"action":"cancel"}))
            } else {
                store.complete_task(child, None, "Research result").unwrap();
                store.complete_task(parent, Some(&lead.id), "Integrated result").unwrap();
                (parent, json!({"action":"follow_up","text":"Extend the integrated result"}))
            };
            let (status, body) = crate::web::operator_call(&app, "POST", &format!("/api/missions/{target}/action"), Some(&body)).unwrap();
            assert_eq!(status, 200, "{body}");
            let pending = store.peek_pending(&lead.id).unwrap().unwrap();
            let run = store.start_run(&lead.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            store.activate_run(&lead.id, run, false, || Ok(())).unwrap();
        }
    }

    #[test]
    fn reopening_current_work_cannot_strand_a_failed_startup() {
        let (store, d) = crate::store::test_store();
        let task = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Bound work".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let owner = launched(&store, d.path(), Some(task));
        store.claim_task(task, &owner.id).unwrap();
        store.set_pending(&owner.id, "resume", "Queued work", false).unwrap();
        let selected = store.peek_pending(&owner.id).unwrap().unwrap();
        let run = store.start_run(&owner.id, "resume", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
        store.task_action(task, "reopen").unwrap();
        store.end_run(run, None, "failed_to_start").unwrap();
        store.restore_run_pending(run).unwrap();
        assert_eq!(store.session(&owner.id).unwrap().state, "idle", "clean up the dead startup even when restoring its old work is forbidden");
        assert!(store.peek_pending(&owner.id).unwrap().is_none());
        assert!(store.task(task).unwrap().owner_session.is_none());
    }

    #[test]
    fn a_startup_error_cannot_overwrite_a_newer_terminal_run() {
        let (store, d) = crate::store::test_store();
        let owner = launched(&store, d.path(), None);
        store.set_pending(&owner.id, "resume", "Unchanged queued work", false).unwrap();
        let selected = store.peek_pending(&owner.id).unwrap().unwrap();
        let attempt = store.launch_attempt(&owner.id, Some(&selected)).unwrap();
        let terminal = store.start_run(&owner.id, "interactive", "Terminal", "interactive", "", None).unwrap();
        store.end_run(terminal, Some(0), "ok").unwrap();
        store.set_state(&owner.id, "idle", None).unwrap();
        assert!(!store.fail_launch_if_current(&owner.id, "The older workspace preparation failed", &attempt).unwrap());
        assert_eq!(store.session(&owner.id).unwrap().state, "idle");
        assert_eq!(store.peek_pending(&owner.id).unwrap().unwrap().prompt, selected.prompt);
    }

    #[test]
    fn failed_start_restoration_preserves_a_new_question_hold() {
        let (store, d) = crate::store::test_store();
        let owner = launched(&store, d.path(), None);
        store.set_pending(&owner.id, "resume", "Undelivered work", false).unwrap();
        let selected = store.peek_pending(&owner.id).unwrap().unwrap();
        let mut attempt = store.launch_attempt(&owner.id, Some(&selected)).unwrap();
        let run = store.start_run(&owner.id, "resume", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
        attempt.record_run(run);
        store.set_state(&owner.id, "needs_you", Some("questions")).unwrap();
        store.end_run(run, None, "failed_to_start").unwrap();
        store.restore_run_pending(run).unwrap();
        assert_eq!(store.peek_pending(&owner.id).unwrap().unwrap().prompt, selected.prompt);
        assert!(!store.fail_launch_if_current(&owner.id, "An older startup error", &attempt).unwrap());
        let after = store.session(&owner.id).unwrap();
        assert_eq!((after.state.as_str(), after.waiting.as_deref()), ("needs_you", Some("questions")));
    }

    #[test]
    fn reopening_a_child_invalidates_its_parents_selected_join() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let parent = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let owner = launched(&store, d.path(), Some(parent));
        store.claim_task(parent, &owner.id).unwrap();
        let child = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
            parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        r.on_task_completed(&store.complete_task(child, None, "First result").unwrap());
        let selected = store.peek_pending(&owner.id).unwrap().unwrap();
        store.task_action(child, "reopen").unwrap();
        r.on_task_completed(&store.complete_task(child, None, "Corrected result").unwrap());
        let fresh = store.peek_pending(&owner.id).unwrap().unwrap();
        assert_eq!(store.start_run(&owner.id, "subtasks", &selected.prompt, "guarded", "", Some(&selected)).unwrap_err().code, "PENDING_CHANGED");
        store.start_run(&owner.id, "subtasks", &fresh.prompt, "guarded", "", Some(&fresh)).unwrap();
    }

    #[test]
    fn new_child_work_invalidates_ready_join_generations() {
        let mut stale = vec![];
        for action in ["follow_up", "reassign", "delegate"] {
            let (store, d) = crate::store::test_store();
            store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let task = |title: &str, parent_id| NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:title.into(), priority:"p2".into(),
                parent_id, created_by:"operator".into(), ..Default::default()
            };
            let parent = store.create_tasks(vec![task("Lead", None)]).unwrap()[0].id;
            let lead = launched(&store, d.path(), Some(parent));
            store.claim_task(parent, &lead.id).unwrap();
            let child = store.create_tasks(vec![task("Research", Some(parent))]).unwrap()[0].id;
            let worker = launched(&store, d.path(), Some(child));
            store.claim_task(child, &worker.id).unwrap();
            r.on_task_completed(&store.complete_task(child, Some(&worker.id), "First result").unwrap());
            let selected = store.peek_pending(&lead.id).unwrap().unwrap();
            let unfinished = match action {
                "follow_up" => { r.follow_up_task(child, "Check again").unwrap(); child }
                "reassign" => { r.reassign_task(child, "analyst", None).unwrap(); child }
                _ => store.create_tasks(vec![task("Additional research", Some(parent))]).unwrap()[0].id,
            };
            r.on_task_completed(&store.complete_task(unfinished, None, "Current result").unwrap());
            match store.start_run(&lead.id, "subtasks", &selected.prompt, "guarded", "", Some(&selected)) {
                Ok(_) => { stale.push(action); continue; }
                Err(e) => assert_eq!(e.code, "PENDING_CHANGED"),
            }
            let fresh = store.peek_pending(&lead.id).unwrap().unwrap();
            store.start_run(&lead.id, "subtasks", &fresh.prompt, "guarded", "", Some(&fresh)).unwrap();
        }
        assert!(stale.is_empty(), "old joins survived new child work: {stale:?}");
    }

    #[test]
    #[cfg(windows)]
    fn consumed_team_work_is_revalidated_before_native_release() {
        for action in ["cancel", "reassign", "reopen-child"] {
            let (store, d) = crate::store::test_store();
            store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let owner = launched(&store, d.path(), None);
            let a = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"A".into(), priority:"p2".into(),
                created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            store.claim_task(a, &owner.id).unwrap();
            let child = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"A child".into(), priority:"p2".into(),
                parent_id:Some(a), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            r.on_task_completed(&store.complete_task(child, None, "First result").unwrap());
            let join_hint = store.peek_pending(&owner.id).unwrap().unwrap().prompt;
            let b = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"B".into(), priority:"p2".into(),
                created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            store.claim_task(b, &owner.id).unwrap();
            store.set_pending(&owner.id, "resume", "B's approved guidance", true).unwrap();
            let selected = store.peek_pending(&owner.id).unwrap().unwrap();
            assert!(selected.prompt.contains(&join_hint), "the consumed batch must exercise A's team-work revalidation");
            assert!(!selected.publish, "historical A work must not acquire B's publishing approval");
            assert!(!selected.prompt.contains("B's approved guidance"));
            r.reserve(&owner.id, false).unwrap();
            let exe = PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32\\WindowsPowerShell\\v1.0\\powershell.exe");
            let mut cmd = Command::new(exe);
            cmd.args(["-NoLogo","-NoProfile","-NonInteractive","-Command","exit 0"])
                .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            let suspended = process::spawn_suspended(&mut cmd, false, true).unwrap();
            let run = store.start_run(&owner.id, "subtasks", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
            match action {
                "cancel" => { r.close_task(a, "cancel").unwrap(); }
                "reassign" => { r.reassign_task(a, "analyst", None).unwrap(); }
                _ => {
                    r.close_task(child, "reopen").unwrap();
                    r.on_task_completed(&store.complete_task(child, None, "New result").unwrap());
                }
            }
            let denied = match r.attach(&owner.id, run, suspended, None) {
                Ok(mut owned) => { owned.child.wait().unwrap(); false }
                Err(e) => { assert_eq!(e.code, "PENDING_CHANGED"); true }
            };
            store.end_run(run, None, "failed_to_start").unwrap();
            store.restore_run_pending(run).unwrap();
            r.release(&owner.id, run);
            r.release(&owner.id, 0);
            assert!(denied, "{action}: never release consumed stale team work");
            assert_eq!(store.current_task(&store.session(&owner.id).unwrap()).unwrap().unwrap().id, b);
            let remaining = store.peek_pending(&owner.id).unwrap().unwrap();
            assert!(remaining.prompt.contains("B's approved guidance") && remaining.publish);
            assert!(!remaining.prompt.contains(&join_hint), "B's publishing approval cannot cover A's historical join");
            if action == "reopen-child" {
                let approved = store.start_run(&owner.id, &remaining.kind, &remaining.prompt, "guarded", "", Some(&remaining)).unwrap();
                store.end_run(approved, Some(0), "ok").unwrap();
                let historical = store.peek_pending(&owner.id).unwrap().unwrap();
                assert!(!historical.publish);
                assert_eq!(historical.prompt.matches(&join_hint).count(), 1, "one fresh join, not both generations");
            } else {
                assert_eq!(remaining.prompt, "B's approved guidance");
            }
        }
    }

    #[test]
    fn joining_and_closing_a_team_linearize() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        for _ in 0..64 {
            let parent = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
                created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            let lead = launched(&store, d.path(), Some(parent));
            store.claim_task(parent, &lead.id).unwrap();
            let child = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Child".into(), priority:"p2".into(),
                parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            let completed = store.complete_task(child, None, "Evidence").unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let callback = {
                let r = r.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    r.on_task_completed(&completed);
                })
            };
            barrier.wait();
            store.task_action(parent, "cancel").unwrap();
            callback.join().unwrap();
            assert!(store.peek_pending(&lead.id).unwrap().is_none(), "a cancelled team cannot acquire a late join prompt");
        }
    }

    #[test]
    fn a_done_mission_can_answer_until_its_team_is_closed() {
        let (store, d) = crate::store::test_store();
        let sender = launched(&store, d.path(), None);
        for action in ["accept", "cancel"] {
            let task = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
                created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            let s = launched(&store, d.path(), Some(task));
            store.claim_task(task, &s.id).unwrap();
            let run = store.start_run(&s.id, "initial", "Work", "guarded", "", None).unwrap();
            store.complete_task(task, Some(&s.id), "Original evidence").unwrap();
            store.end_run(run, Some(0), "ok").unwrap();
            store.set_state(&s.id, "idle", None).unwrap();
            store.send_mail(Some(s.workspace_id), Some(&sender.id), Some(&format!("T-{task}")), "Clarify", "Fiscal?").unwrap();
            assert!(store.queue_mail_wake(&s.id).unwrap());
            let pending = store.peek_pending(&s.id).unwrap().unwrap();
            let run = store.start_run(&s.id, "agent_message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            let t = store.task(task).unwrap();
            assert_eq!(t.status, "done");
            assert_eq!(t.result.as_deref(), Some("Original evidence"));
            store.end_run(run, Some(0), "ok").unwrap();
            store.set_state(&s.id, "idle", None).unwrap();
            store.task_action(task, action).unwrap();
            assert_eq!(store.start_run(&s.id, "agent_message", "A late queued batch", "guarded", "", None).unwrap_err().code,
                "TASK_CLOSED", "{action} closes the conversation to late launches");
        }
    }

    #[test]
    fn an_unprofiled_manual_owner_can_answer_its_finished_missions_mail() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let task = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Research".into(), priority:"p2".into(),
            agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let target = launched(&store, d.path(), None);
        store.claim_task(task, &target.id).unwrap();
        let run = store.start_run(&target.id, "initial", "Work", "guarded", "", None).unwrap();
        store.complete_task(task, Some(&target.id), "Original result").unwrap();
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&target.id, "idle", None).unwrap();
        let sender = launched(&store, d.path(), None);
        store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&format!("T-{task}")), "Clarify", "Fiscal?").unwrap();
        assert!(store.queue_mail_wake(&target.id).unwrap());
        let pending = store.peek_pending(&target.id).unwrap().unwrap();
        store.start_run(&target.id, "agent_message", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        assert_eq!(store.unread_mail(&target, true).unwrap()[0]["body"], "Fiscal?");
        assert_eq!(store.message_budget_context(&target).unwrap().1["used"], 1);
        assert_eq!(store.task(task).unwrap().result.as_deref(), Some("Original result"));
    }

    #[test]
    fn a_manually_claimed_parent_gets_its_join_without_a_profile() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let parent = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
            agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let lead = launched(&store, d.path(), None);
        store.claim_task(parent, &lead.id).unwrap();
        let child = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Child".into(), priority:"p2".into(),
            parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let completed = store.complete_task(child, None, "Evidence").unwrap();
        r.on_task_completed(&completed);
        assert_eq!(store.session(&lead.id).unwrap().pending_kind.as_deref(), Some("subtasks"));
    }

    #[test]
    fn a_large_team_join_keeps_full_results_in_state_not_windows_arguments() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let parent = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let lead = launched(&store, d.path(), Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        let result = "e".repeat(3000);
        let mut last = None;
        for _ in 0..11 {
            let child = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Child".into(), priority:"p2".into(),
                parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            last = Some(store.complete_task(child, None, &result).unwrap());
        }
        r.on_task_completed(&last.unwrap());
        let pending = store.peek_pending(&lead.id).unwrap().unwrap();
        assert!(pending.prompt.encode_utf16().count() < 1024, "valid child results must not overflow Windows launch arguments");
        let state = store.agent_state(&lead.id, None).unwrap();
        let subs = state["mission"]["subtasks"].as_array().unwrap();
        assert_eq!(subs.len(), 11);
        assert!(subs.iter().all(|t| t["result"].as_str() == Some(result.as_str())));
    }

    #[test]
    fn legacy_child_join_arguments_are_bounded_too() {
        let kids = vec![("Child".into(), "done".into(), "r".repeat(3000)); 30];
        assert!(prompts::children(&kids).encode_utf16().count() < 8192);
    }

    #[test]
    fn a_replaced_pending_snapshot_cannot_start_a_run() {
        for replacement in [None, Some("New operator follow-up")] {
            let (store, d) = crate::store::test_store();
            let owner = launched(&store, d.path(), None);
            store.set_pending(&owner.id, "agent_message", "Old clarification", false).unwrap();
            let selected = store.peek_pending(&owner.id).unwrap().unwrap();
            store.take_pending(&owner.id).unwrap();
            if let Some(text) = replacement {
                store.set_pending(&owner.id, "resume", text, false).unwrap();
            }
            let before = store.session(&owner.id).unwrap();
            assert_eq!(store.start_run(&owner.id, "agent_message", &selected.prompt, "guarded", "", Some(&selected)).unwrap_err().code, "PENDING_CHANGED");
            let after = store.session(&owner.id).unwrap();
            assert_eq!(after.pending_prompt, before.pending_prompt);
            assert_eq!(after.state, before.state);
            assert_eq!(store.run_count(&owner.id).unwrap(), 0);
        }
    }

    #[test]
    fn a_first_start_keeps_the_selected_resume_queue_identity() {
        let (store, d) = crate::store::test_store();
        let s = launched(&store, d.path(), None);
        store.set_pending(&s.id, "resume", "Retry after fixing the CLI path", false).unwrap();
        let pending = store.peek_pending(&s.id).unwrap().unwrap();
        let run = store.start_run(&s.id, "start", &pending.prompt, "guarded", "", Some(&pending)).unwrap();
        assert_eq!(store.runs(&s.id).unwrap()[0].kind, "start");
        assert!(store.peek_pending(&s.id).unwrap().is_none());
        store.end_run(run, Some(0), "ok").unwrap();
    }

    #[test]
    fn same_text_replacement_cannot_reuse_an_old_publish_snapshot() {
        for approved in [false, true] {
            let (store, d) = crate::store::test_store();
            let s = launched(&store, d.path(), None);
            store.set_pending(&s.id, "implementation", "Identical implementation brief", true).unwrap();
            let selected = store.peek_pending(&s.id).unwrap().unwrap();
            assert!(selected.publish);
            store.take_pending(&s.id).unwrap();
            store.set_pending(&s.id, "implementation", "Identical implementation brief", approved).unwrap();
            let error = store.start_run(&s.id, "implementation", &selected.prompt, "guarded+publish", "", Some(&selected)).unwrap_err();
            assert_eq!(error.code, "PENDING_CHANGED");
            assert_eq!(store.run_count(&s.id).unwrap(), 0);
            assert_eq!(store.session(&s.id).unwrap().state, "idle");
            assert_eq!(store.peek_pending(&s.id).unwrap().unwrap().publish, approved);
        }
    }

    #[test]
    fn late_startup_failure_cannot_pause_a_new_queue_generation() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        store.set_pending(&s.id, "resume", "Same operator instructions", false).unwrap();
        let selected = store.peek_pending(&s.id).unwrap().unwrap();
        let attempt = store.launch_attempt(&s.id, Some(&selected)).unwrap();
        r.stop(&s.id).unwrap();
        r.resume(&s.id, Some(&selected.prompt)).unwrap();
        assert!(!store.fail_launch_if_current(&s.id, "An older startup failed", &attempt).unwrap());
        assert_eq!(store.session(&s.id).unwrap().state, "idle");
        assert_eq!(store.peek_pending(&s.id).unwrap().unwrap().prompt, selected.prompt);
    }

    #[test]
    fn a_new_protected_hold_vetoes_an_already_selected_automatic_prompt() {
        for hold in ["questions", "settled", "attention", "failed", "interrupted"] {
            let (store, d) = crate::store::test_store();
            let owner = launched(&store, d.path(), None);
            store.set_pending(&owner.id, "agent_message", "A previously eligible wake", false).unwrap();
            let selected = store.peek_pending(&owner.id).unwrap().unwrap();
            store.set_state(&owner.id, "needs_you", Some(hold)).unwrap();
            let error = store.start_run(&owner.id, "agent_message", &selected.prompt, "guarded", "", Some(&selected)).unwrap_err();
            assert_eq!(error.code, "SESSION_HELD");
            let after = store.session(&owner.id).unwrap();
            assert_eq!((after.state.as_str(), after.waiting.as_deref()), ("needs_you", Some(hold)));
            assert_eq!(store.run_count(&owner.id).unwrap(), 0);
            assert_eq!(store.peek_pending(&owner.id).unwrap().unwrap().prompt, selected.prompt);
        }
    }

    #[test]
    fn terminal_exit_status_controls_subsequent_mail_wakes() {
        for (code, stopped, state, wake) in [
            (Some(0), false, "idle", true), (Some(3), false, "needs_you", false),
            (None, false, "needs_you", false), (Some(0), true, "stopped", false),
        ] {
            let (store, d) = crate::store::test_store();
            let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
            let target = launched(&store, d.path(), None);
            let sender = launched(&store, d.path(), None);
            r.reserve(&target.id, true).unwrap();
            let run = store.start_run(&target.id, "interactive", "Terminal", "interactive", "", None).unwrap();
            r.procs.lock().unwrap().get_mut(&target.id).unwrap().run_id = run;
            if stopped {
                assert!(r.stop(&target.id).unwrap());
            }
            r.finish_terminal(&target.id, run, code);
            store.send_mail(Some(target.workspace_id), Some(&sender.id), Some(&target.id), "Reply", "Full context").unwrap();
            assert_eq!(store.queue_mail_wake(&target.id).unwrap(), wake, "code={code:?}, stopped={stopped}");
            assert_eq!(store.session(&target.id).unwrap().state, state);
        }
    }

    #[test]
    fn a_busy_follow_up_leaves_the_finished_subtree_reviewable() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let parent = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let lead = launched(&store, d.path(), Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        let child = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Child".into(), priority:"p2".into(),
            parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        store.complete_task(child, None, "Child result").unwrap();
        store.complete_task(parent, Some(&lead.id), "Original report").unwrap();
        r.reserve(&lead.id, false).unwrap();
        store.start_run(&lead.id, "agent_message", "Clarify the report", "guarded", "", None).unwrap();
        assert_eq!(r.follow_up_task(parent, "Add detail").unwrap_err().code, "SESSION_WORKING");
        let after = store.task(parent).unwrap();
        assert_eq!(after.status, "done");
        assert!(!after.reviewed);
        assert_eq!(after.result.as_deref(), Some("Original report"));
        assert!(!store.task(child).unwrap().reviewed);
        assert!(store.peek_pending(&lead.id).unwrap().is_none());
    }

    #[test]
    fn following_up_a_team_closes_old_child_clarifications_before_resuming_the_lead() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let parent = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
            created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let lead = launched(&store, d.path(), Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        let child = store.create_tasks(vec![NewTask {
            workspace:d.path().to_string_lossy().to_string(), title:"Child".into(), priority:"p2".into(),
            parent_id:Some(parent), created_by:"operator".into(), ..Default::default()
        }]).unwrap()[0].id;
        let owner = launched(&store, d.path(), Some(child));
        store.claim_task(child, &owner.id).unwrap();
        store.complete_task(child, Some(&owner.id), "Child result").unwrap();
        store.complete_task(parent, Some(&lead.id), "Parent result").unwrap();
        r.reserve(&owner.id, false).unwrap();
        store.start_run(&owner.id, "agent_message", "Clarify old result", "guarded", "", None).unwrap();
        r.follow_up_task(parent, "New work").unwrap();
        assert_eq!(store.session(&owner.id).unwrap().state, "stopped");
        assert!(r.stopping.lock().unwrap().contains(&owner.id));
        assert!(store.task(child).unwrap().reviewed);
        assert_eq!(store.task(parent).unwrap().status, "active");
        assert!(store.peek_pending(&lead.id).unwrap().unwrap().prompt.contains("New work"));
    }

    #[test]
    fn reassignment_cannot_stop_an_owner_after_losing_to_parent_completion() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        for _ in 0..64 {
            let parent = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Lead".into(), priority:"p2".into(),
                agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            let lead = launched(&store, d.path(), None);
            store.claim_task(parent, &lead.id).unwrap();
            let child = store.create_tasks(vec![NewTask {
                workspace:d.path().to_string_lossy().to_string(), title:"Child".into(), priority:"p2".into(),
                parent_id:Some(parent), agent_id:Some("writer".into()), created_by:"operator".into(), ..Default::default()
            }]).unwrap()[0].id;
            let owner = launched(&store, d.path(), None);
            store.claim_task(child, &owner.id).unwrap();
            store.complete_task(child, Some(&owner.id), "Original child result").unwrap();
            store.set_state(&owner.id, "idle", None).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let action = {
                let r = r.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    r.reassign_task(child, "analyst", None)
                })
            };
            barrier.wait();
            let completed = store.complete_task(parent, Some(&lead.id), "Parent result");
            match action.join().unwrap() {
                Ok(()) => assert_eq!(completed.unwrap_err().code, "TASK_WAITING"),
                Err(e) => {
                    assert_eq!(e.code, "TASK_CLOSED");
                    assert!(completed.is_ok());
                    assert_eq!(store.task(child).unwrap().status, "done");
                    assert_eq!(store.session(&owner.id).unwrap().state, "idle", "a refused action must not stop the owner");
                }
            }
        }
    }

    #[test]
    fn following_up_old_manual_work_does_not_replace_the_current_mission() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let tasks = store.create_tasks(vec![
            NewTask { workspace:d.path().to_string_lossy().to_string(), title:"Old".into(), priority:"p2".into(), created_by:"operator".into(), ..Default::default() },
            NewTask { workspace:d.path().to_string_lossy().to_string(), title:"Current".into(), priority:"p2".into(), created_by:"operator".into(), ..Default::default() },
        ]).unwrap();
        let owner = launched(&store, d.path(), None);
        store.claim_task(tasks[0].id, &owner.id).unwrap();
        store.complete_task(tasks[0].id, Some(&owner.id), "Old result").unwrap();
        store.claim_task(tasks[1].id, &owner.id).unwrap();
        r.follow_up_task(tasks[0].id, "New old-work detail").unwrap();
        assert_eq!(store.task(tasks[0].id).unwrap().status, "done");
        assert!(store.task(tasks[0].id).unwrap().reviewed);
        assert_eq!(store.current_task(&store.session(&owner.id).unwrap()).unwrap().unwrap().id, tasks[1].id);
        assert!(store.peek_pending(&owner.id).unwrap().is_none());
        assert_eq!(store.tasks().unwrap().len(), 3, "new work needs its own conversation after the old owner moved on");
    }

    #[test]
    fn subtask_join_is_queued_even_while_the_lead_works() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let ws = d.path().to_string_lossy().to_string();
        let mk = |title: &str, parent: Option<i64>| NewTask {
            workspace: ws.clone(), title: title.into(), brief: String::new(), priority: "p2".into(), parent_id: parent,
            auto: false, tool: None, model: None, permissions: None, depends_on: vec![], created_by: "operator".into(), isolation: None,
            ..Default::default()
        };
        let parent = store.create_tasks(vec![mk("lead", None)]).unwrap()[0].id;
        let lead = launched(&store, d.path(), Some(parent));
        store.claim_task(parent, &lead.id).unwrap();
        let subs = store.create_tasks(vec![mk("a", Some(parent)), mk("b", Some(parent))]).unwrap();
        r.reserve(&lead.id, false).unwrap(); // the lead is busy
        store.claim_task(subs[0].id, "x").unwrap();
        let done = store.complete_task(subs[0].id, Some("x"), "a done").unwrap();
        r.on_task_completed(&done);
        assert!(store.session(&lead.id).unwrap().pending_kind.is_none(), "b is still open");
        let cancelled = store.task_action(subs[1].id, "cancel").unwrap();
        r.on_task_completed(&cancelled);
        assert_eq!(store.session(&lead.id).unwrap().pending_kind.as_deref(), Some("subtasks"));
    }

    #[test]
    fn a_failed_launch_keeps_the_queued_work() {
        let (store, d) = crate::store::test_store();
        store.update_settings(&json!({"copilot_path": d.path().join("missing.exe").to_string_lossy()})).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        store.set_pending(&s.id, "answers", "the answers", false).unwrap();
        let pending = store.peek_pending(&s.id).unwrap().unwrap();
        r.launch_or_fail(&s.id, "answers", "the answers", false, Some(&pending));
        let after = store.session(&s.id).unwrap();
        assert_eq!((after.state.as_str(), after.waiting.as_deref()), ("needs_you", Some("failed")));
        assert_eq!(after.pending_prompt.as_deref(), Some("the answers"));
        assert!(!r.is_running(&s.id));
        assert!(store.sessions_with_pending().unwrap().is_empty(), "no retry loop until the operator resumes");
        r.resume(&s.id, None).unwrap();
        assert_eq!(store.sessions_with_pending().unwrap().len(), 1);
    }

    #[test]
    fn a_run_consumes_only_the_prompt_it_delivers() {
        let (store, d) = crate::store::test_store();
        let s = launched(&store, d.path(), None);
        store.set_pending(&s.id, "answers", "first", true).unwrap(); // approved to publish
        let first = store.peek_pending(&s.id).unwrap().unwrap();
        store.set_pending(&s.id, "message", "second", false).unwrap(); // arrives after the peek
        store.start_run(&s.id, "answers", &first.prompt, "guarded", "", Some(&first)).unwrap();
        let rest = store.peek_pending(&s.id).unwrap().unwrap();
        assert_eq!((rest.prompt.as_str(), rest.publish), ("second", false), "the approval went with the delivered prompt");
        // An approval that came with a later part stays with that part.
        store.take_pending(&s.id).unwrap();
        store.set_pending(&s.id, "answers", "A", true).unwrap();
        let first = store.peek_pending(&s.id).unwrap().unwrap();
        store.set_pending(&s.id, "answers", "B", true).unwrap(); // arrives after the peek
        store.set_state(&s.id, "idle", None).unwrap();
        store.start_run(&s.id, "answers", &first.prompt, "guarded", "", Some(&first)).unwrap();
        assert!(store.peek_pending(&s.id).unwrap().unwrap().publish, "B keeps its own approval");
        store.set_state(&s.id, "stopped", None).unwrap();
        assert_eq!(store.start_run(&s.id, "resume", "x", "guarded", "", None).unwrap_err().code, "SESSION_STOPPED");
    }

    #[test]
    fn work_that_never_started_goes_back_in_front() {
        let (store, d) = crate::store::test_store();
        let s = launched(&store, d.path(), None);
        store.set_pending(&s.id, "resume", "A", false).unwrap();
        let first = store.peek_pending(&s.id).unwrap().unwrap();
        store.set_pending(&s.id, "message", "B", true).unwrap(); // queued while A was starting
        let run = store.start_run(&s.id, "resume", &first.prompt, "guarded", "", Some(&first)).unwrap();
        store.end_run(run, None, "failed_to_start").unwrap();
        store.restore_run_pending(run).unwrap(); // A's process could not start
        let restored = store.peek_pending(&s.id).unwrap().unwrap();
        assert_eq!((restored.kind.as_str(), restored.prompt.as_str(), restored.publish), ("resume", "A\n\nB", true));
        // B's approval is still B's: delivering A alone doesn't take it.
        store.set_state(&s.id, "idle", None).unwrap();
        store.start_run(&s.id, "resume", &first.prompt, "guarded", "", Some(&first)).unwrap();
        assert!(store.peek_pending(&s.id).unwrap().unwrap().publish);
    }

    #[test]
    fn a_backlog_is_delivered_in_launchable_batches_without_borrowing_later_approval() {
        let (store, d) = crate::store::test_store();
        let s = launched(&store, d.path(), None);
        for i in 0..48 {
            store.set_pending(&s.id, "subtasks", &format!("Join {i}: {}", "x".repeat(900)), i == 47).unwrap();
        }
        let mut delivered = 0;
        while let Some(pending) = store.peek_pending(&s.id).unwrap() {
            assert!(pending.prompt.encode_utf16().count() < 24_000, "automatic work must fit Windows' command line with CLI flags");
            assert_eq!(pending.publish, pending.prompt.contains("Join 47:"), "later operator approval must not widen an earlier batch");
            delivered += pending.prompt.matches("Join ").count();
            let run = store.start_run(&s.id, &pending.kind, &pending.prompt, "guarded", "", Some(&pending)).unwrap();
            store.end_run(run, Some(0), "ok").unwrap();
            store.set_state(&s.id, "idle", None).unwrap();
        }
        assert_eq!(delivered, 48, "batching must not lose or repeat queued work");
    }

    #[test]
    fn operator_inbox_backlogs_are_drained_into_launchable_batches() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let owner = launched(&store, d.path(), None);
        r.reserve(&owner.id, false).unwrap();
        let run = store.start_run(&owner.id, "start", "Work", "guarded", "", None).unwrap();
        let messages = (0..20).map(|i| format!("op-{i:02}: {}", "x".repeat(1000))).collect::<Vec<_>>();
        for text in &messages {
            assert_eq!(r.message(&owner.id, text).unwrap(), "next_tool_result");
        }
        store.end_run(run, Some(0), "ok").unwrap();
        store.set_state(&owner.id, "idle", None).unwrap();
        r.release(&owner.id, 0);
        store.inbox_to_pending(&owner.id, |msgs| prompts::messages(&names("Operator"), msgs)).unwrap();
        let mut delivered = String::new();
        while let Some(selected) = store.peek_pending(&owner.id).unwrap() {
            assert!(selected.prompt.encode_utf16().count() <= 8192, "the real inbox drain must not create one oversized Windows argument");
            delivered.push_str(&selected.prompt);
            let run = store.start_run(&owner.id, "message", &selected.prompt, "guarded", "", Some(&selected)).unwrap();
            store.end_run(run, Some(0), "ok").unwrap();
            store.set_state(&owner.id, "idle", None).unwrap();
        }
        for text in messages {
            assert_eq!(delivered.matches(&text).count(), 1, "operator words must survive exactly once");
        }
        assert!(!store.has_operator_messages(&owner.id).unwrap());
    }

    #[derive(Default)]
    struct MessageSteerProbe(AtomicUsize);

    impl runtime::LiveControl for MessageSteerProbe {
        fn steer(&self, _: &str) -> Result<bool> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(true)
        }

        fn abort(&self) -> Result<()> { Ok(()) }
    }

    fn mcp_assistant_message_fixture() -> (Arc<Runner>, tempfile::TempDir, String) {
        let (store, dir) = crate::store::test_store();
        store.ensure_builtins("copilot", &dir.path().join("assistant")).unwrap();
        let (_, key) = crate::auth::generate_operator_mcp_key(&store, "fixture").unwrap();
        (Runner::new(store, Arc::new(Tokens::default()), 1), dir, key)
    }

    fn mcp_assistant_live_fixture(r: &Runner) -> (SessionRow, Arc<MessageSteerProbe>) {
        let s = r.assistant_conversation().unwrap();
        r.reserve(&s.id, false).unwrap();
        let run = r.store.start_run(&s.id, "start", "Earlier turn", "guarded", "", None).unwrap();
        r.store.activate_run(&s.id, run, false, || Ok(())).unwrap();
        let control = Arc::new(MessageSteerProbe::default());
        let mut procs = r.procs.lock().unwrap();
        let p = procs.get_mut(&s.id).unwrap();
        p.run_id = run;
        p.live_control = Some(control.clone());
        (s, control)
    }

    fn mcp_watch_message_scope(r: &Runner, key: &str, body: &Value) -> (Value, String) {
        let (_, required) = r.store.operator_mcp_assistant_message_authority(key, body).unwrap();
        let a = required.expect("current watch must require its own approval");
        r.store.decide_approval(&a.id, &a.decision_id, ApprovalDecision::Approve {
            expires_at: None, max_uses: Some(1), add_to_project_dirs: false,
        }, now_ms()).unwrap();
        let (scope, required) = r.store.operator_mcp_assistant_message_authority(key, body).unwrap();
        assert!(required.is_none());
        (scope, a.id)
    }

    fn mcp_assistant_message_rows(r: &Runner) -> (i64, i64, i64) {
        r.store.db().query_row("SELECT (SELECT COUNT(*) FROM operator_messages),
            (SELECT COUNT(*) FROM message_receipts), (SELECT COUNT(*) FROM message_intents)",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap()
    }

    #[test]
    fn operator_mcp_assistant_message_fences_first_conversation_selection() {
        let (r, _dir, key) = mcp_assistant_message_fixture();
        let body = json!({"request_id":"first", "text":"Hello"});
        let (scope, required) = r.store.operator_mcp_assistant_message_authority(&key, &body).unwrap();
        assert!(required.is_none());
        let s = r.assistant_conversation().unwrap();
        let error = Store::with_mutation_authority(Some(scope), || r.send_message(None, &body)).unwrap_err();
        assert_eq!(error.code, "APPROVAL_CONTEXT_CHANGED");
        assert!(r.store.peek_pending(&s.id).unwrap().is_none());
        assert_eq!(mcp_assistant_message_rows(&r), (0, 0, 0));
    }

    #[test]
    fn operator_mcp_assistant_message_rechecks_key_before_using_its_watch_grant() {
        let (r, _dir, key) = mcp_assistant_message_fixture();
        let (s, control) = mcp_assistant_live_fixture(&r);
        r.store.tx(|c| Store::mark_assistant_watch_in(c, &s.id)).unwrap();
        let body = json!({"request_id":"revoked-key", "text":"Do not send"});
        let (scope, grant) = mcp_watch_message_scope(&r, &key, &body);
        assert!(crate::auth::revoke_operator_mcp_key(&r.store, &key).unwrap());
        let error = Store::with_mutation_authority(Some(scope), || r.send_message(None, &body)).unwrap_err();
        assert_eq!(error.code, "NOT_ALLOWED");
        assert_eq!(r.store.approval(&grant).unwrap().uses, 0);
        assert_eq!(control.0.load(Ordering::SeqCst), 0);
        assert_eq!(mcp_assistant_message_rows(&r), (0, 0, 0));
    }

    #[test]
    fn operator_mcp_assistant_message_fences_watch_advances_on_enqueue_and_replay() {
        let (r, _dir, key) = mcp_assistant_message_fixture();
        let (s, control) = mcp_assistant_live_fixture(&r);
        let old = json!({"request_id":"old", "text":"Before the watch"});
        let new = json!({"request_id":"new", "text":"After the watch"});
        let admit = |body| r.store.operator_mcp_assistant_message_authority(&key, body).unwrap().0;
        let wake = || r.store.tx(|c| Store::mark_assistant_watch_in(c, &s.id)).unwrap();
        let first = Store::with_mutation_authority(Some(admit(&old)), || r.send_message(None, &old)).unwrap();
        assert_eq!(first.1, "steered");
        let stale_replay = admit(&old);
        let stale_send = admit(&new);
        wake();
        for (scope, body) in [(stale_replay, &old), (stale_send, &new)] {
            let error = Store::with_mutation_authority(Some(scope), || r.send_message(None, body)).unwrap_err();
            assert_eq!(error.code, "APPROVAL_CONTEXT_CHANGED");
        }

        let (scope, grant) = mcp_watch_message_scope(&r, &key, &new);
        wake();
        let error = Store::with_mutation_authority(Some(scope), || r.send_message(None, &new)).unwrap_err();
        assert_eq!(error.code, "APPROVAL_CONTEXT_CHANGED");
        let (_, current) = r.store.operator_mcp_assistant_message_authority(&key, &new).unwrap();
        assert_ne!(current.unwrap().id, grant);
        assert_eq!(r.store.approval(&grant).unwrap().uses, 0);
        assert_eq!(r.store.meta(&format!("assistant-watch-ack:{}", s.id)).unwrap(), None);
        assert_eq!(control.0.load(Ordering::SeqCst), 1, "only the initial unguarded send may steer");
        assert_eq!(mcp_assistant_message_rows(&r), (0, 1, 0));
    }

    #[test]
    fn operator_mcp_assistant_message_rechecks_invalid_grants_before_delivery() {
        for change in ["expired", "spent", "revoked", "legacy binding"] {
            let (r, _dir, key) = mcp_assistant_message_fixture();
            let (s, control) = mcp_assistant_live_fixture(&r);
            r.store.tx(|c| Store::mark_assistant_watch_in(c, &s.id)).unwrap();
            let body = json!({"request_id":"invalid", "text":"Hold until approved"});
            let (scope, grant) = mcp_watch_message_scope(&r, &key, &body);
            match change {
                "legacy binding" => {
                    let mut old = Store::mutation_authority_in(&r.store.db()).unwrap();
                    old["operands"] = json!([]);
                    let old = sha256_hex(&format!("POST /api/assistant/message\n{body}\n{old}"));
                    r.store.set_meta(&format!("approval-binding:{grant}"), &old).unwrap();
                }
                _ => {
                    let update = match change {
                        "expired" => "UPDATE approvals SET expires_at=0 WHERE id=?1",
                        "spent" => "UPDATE approvals SET uses=max_uses WHERE id=?1",
                        "revoked" => "UPDATE approvals SET status='revoked' WHERE id=?1",
                        _ => unreachable!(),
                    };
                    r.store.db().execute(update, [&grant]).unwrap();
                }
            }
            let uses = r.store.approval(&grant).unwrap().uses;
            let error = Store::with_mutation_authority(Some(scope), || r.send_message(None, &body)).unwrap_err();
            assert_eq!(error.code, "APPROVAL_CLOSED", "{change}");
            let (_, required) = r.store.operator_mcp_assistant_message_authority(&key, &body).unwrap();
            assert_ne!(required.unwrap().id, grant, "{change}");
            assert_eq!(r.store.approval(&grant).unwrap().uses, uses, "{change}");
            assert_eq!(control.0.load(Ordering::SeqCst), 0, "{change}");
            assert_eq!(mcp_assistant_message_rows(&r), (0, 0, 0), "{change}");
        }
    }

    #[test]
    fn operator_mcp_assistant_message_grant_and_queue_commit_together_without_live_steering() {
        let (r, _dir, key) = mcp_assistant_message_fixture();
        let (s, control) = mcp_assistant_live_fixture(&r);
        r.store.tx(|c| Store::mark_assistant_watch_in(c, &s.id)).unwrap();
        let body = json!({"request_id":"consume", "text":"Durable input"});
        let (scope, grant) = mcp_watch_message_scope(&r, &key, &body);
        r.store.db().execute_batch("CREATE TEMP TRIGGER fail_grant_use BEFORE UPDATE OF uses ON approvals
            BEGIN SELECT RAISE(ABORT, 'fixture grant use failure'); END;").unwrap();
        assert!(Store::with_mutation_authority(Some(scope.clone()), || r.send_message(None, &body)).is_err());
        assert_eq!(r.store.approval(&grant).unwrap().uses, 0);
        assert_eq!(r.store.meta(&format!("assistant-watch-ack:{}", s.id)).unwrap(), None);
        assert_eq!(control.0.load(Ordering::SeqCst), 0);
        assert_eq!(mcp_assistant_message_rows(&r), (0, 0, 0));

        r.store.db().execute_batch("DROP TRIGGER fail_grant_use").unwrap();
        let receipt = Store::with_mutation_authority(Some(scope), || r.send_message(None, &body)).unwrap();
        assert_eq!(receipt, (s.id.clone(), "next_tool_result".into()));
        let (retry, required) = r.store.operator_mcp_assistant_message_authority(&key, &body).unwrap();
        assert!(required.is_none());
        assert_eq!(Store::with_mutation_authority(Some(retry), || r.send_message(None, &body)).unwrap(), receipt);
        assert_eq!(r.store.approval(&grant).unwrap().uses, 1);
        assert_eq!(control.0.load(Ordering::SeqCst), 0);
        assert_eq!(mcp_assistant_message_rows(&r), (1, 1, 0));
    }

    #[test]
    fn m5_queue_live_steer_rejects_a_location_bound_reference() {
        let (r, dir) = queue_fixture();
        let s = launched(&r.store, dir.path(), None);
        r.reserve(&s.id, false).unwrap();
        let run = r.store.start_run(&s.id, "start", "Work", "guarded", "", None).unwrap();
        r.store.activate_run(&s.id, run, false, || Ok(())).unwrap();
        r.procs.lock().unwrap().get_mut(&s.id).unwrap().run_id = run;
        let mut scope = Store::mutation_authority_in(&r.store.db()).unwrap();
        scope["approved"] = json!(true);
        Store::with_mutation_authority(Some(scope), ||
            r.store.queue_operator_message(&s.id, "Typed input", false, |_| unreachable!())).unwrap();
        r.store.inbox_to_pending(&s.id, |m| prompts::messages(&names("Operator"), m)).unwrap();
        let key = r.store.queued_messages(&s.id).unwrap().pop().unwrap().id;
        let refs = format!("pending-inputs:{}", s.id);
        let before = r.store.meta(&refs).unwrap().unwrap();
        assert!(before.contains(&key));
        let sequence = format!("operator-sequence:{}", s.id);
        let order = r.store.meta(&sequence).unwrap();
        assert_eq!(r.change_queued_message(&s.id, &key, QueueChange::Steer { interrupt:false }).unwrap_err().code, "QUEUE_STEER_UNSAFE");
        assert_eq!(r.store.meta(&refs).unwrap().unwrap(), before);
        assert_eq!(r.store.meta(&sequence).unwrap(), order);
        assert_eq!(r.store.queued_messages(&s.id).unwrap()[0].id, key);
        assert!(r.store.take_tool_messages(&s.id, Some(run)).unwrap().1.is_empty());
    }

    #[test]
    fn m5_queue_live_steer_moves_only_selected_pending_words_to_inbox() {
        let (r, dir) = queue_fixture();
        let s = launched(&r.store, dir.path(), None);
        r.reserve(&s.id, false).unwrap();
        let run = r.store.start_run(&s.id, "start", "Work", "guarded", "", None).unwrap();
        r.store.activate_run(&s.id, run, false, || Ok(())).unwrap();
        r.procs.lock().unwrap().get_mut(&s.id).unwrap().run_id = run;
        r.message(&s.id, "selected").unwrap();
        r.store.inbox_to_pending(&s.id, |m| prompts::messages(&names("Operator"), m)).unwrap();
        let old = r.store.queued_messages(&s.id).unwrap().pop().unwrap().id;
        r.message(&s.id, "ordinary").unwrap();
        r.change_queued_message(&s.id, &old, QueueChange::Steer { interrupt:false }).unwrap();
        assert_eq!(r.change_queued_message(&s.id, &old, QueueChange::Remove).unwrap_err().code, "MESSAGE_ALREADY_DELIVERED");
        assert_eq!(r.store.take_tool_messages(&s.id, Some(run)).unwrap().1, ["selected","ordinary"]);
        assert!(r.store.peek_pending(&s.id).unwrap().is_none());
        assert!(!r.procs.lock().unwrap()[&s.id].steered);
    }

    #[test]
    fn m5_queue_interrupt_settles_only_the_matching_turn() {
        for (exit_first, code, expected) in [(false, 0, "ok"), (false, 7, "failed"),
            (false, process::STEER_EXIT, "stopped"), (true, 0, "ok")] {
            let (r, dir) = queue_fixture();
            let task = queue_task(&r, dir.path(), "Keep the assignment");
            let s = queue_bind(&r, &task);
            r.reserve(&s.id, false).unwrap();
            let start = r.store.peek_pending(&s.id).unwrap().unwrap();
            let run = r.store.start_run(&s.id, &start.kind, &start.prompt, "guarded", "", Some(&start)).unwrap();
            r.store.activate_run(&s.id, run, false, || Ok(())).unwrap();
            let token = r.tokens.mint(&s.id);
            r.tokens.bind_run(&token, &s.id, run).unwrap();
            let handle = r.tokens.lookup(&token).unwrap();
            {
                let mut procs = r.procs.lock().unwrap();
                let p = procs.get_mut(&s.id).unwrap();
                p.run_id = run;
                p.admission = Some(handle.clone());
            }
            r.message(&s.id, "ordinary").unwrap();
            r.message(&s.id, "redirect").unwrap();
            let key = r.store.queued_messages(&s.id).unwrap().pop().unwrap().id;
            let steer = || r.change_queued_message(&s.id, &key, QueueChange::Steer { interrupt:true }).unwrap();
            let lease = handle.admit().unwrap();
            if !exit_first {
                assert!(steer());
                assert!(handle.admit().is_none(), "interrupt closes admission before returning");
            }
            let finisher = {
                let r = r.clone();
                let id = s.id.clone();
                std::thread::spawn(move || r.finish(&id, run, Some(code), ""))
            };
            if exit_first {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while !r.is_draining(&s.id) {
                    assert!(std::time::Instant::now() < deadline, "exit never reached the admission fence");
                    std::thread::yield_now();
                }
                assert!(!steer());
            }
            assert!(r.is_running(&s.id), "admitted call holds the old reservation");
            drop(lease);
            finisher.join().unwrap().unwrap();
            assert_eq!(r.store.runs(&s.id).unwrap()[0].outcome.as_deref(), Some(expected));
            assert_eq!(r.store.task(task.id).unwrap().owner_session.as_deref(), Some(s.id.as_str()));
            let dispatchable = r.store.sessions_with_pending().unwrap().iter().any(|row| row.id == s.id);
            if expected == "failed" {
                assert!(!dispatchable);
                assert_eq!(r.store.session(&s.id).unwrap().waiting.as_deref(), Some("failed"));
                assert_eq!(r.store.queued_messages(&s.id).unwrap().len(), 2);
                continue;
            }
            assert!(dispatchable);
            let next = r.store.peek_pending(&s.id).unwrap().unwrap();
            assert!(next.prompt.find("redirect").unwrap() < next.prompt.find("ordinary").unwrap());
            assert_eq!(next.prompt.matches("redirect").count(), 1);
            let successor = r.store.start_run(&s.id, &next.kind, &next.prompt, "guarded", "", Some(&next)).unwrap();
            r.store.activate_run(&s.id, successor, false, || Ok(())).unwrap();
            assert!(r.store.queued_messages(&s.id).unwrap().is_empty());
            assert!(r.store.peek_pending(&s.id).unwrap().is_none());
        }
    }

    #[test]
    fn a_stop_racing_the_end_of_a_run_still_applies() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        store.set_state(&s.id, "running", None).unwrap();
        r.reserve(&s.id, false).unwrap();
        assert!(r.stop(&s.id).unwrap(), "seen running: the stop is left for the run");
        store.set_state(&s.id, "idle", None).unwrap(); // the run settled meanwhile
        assert!(r.release_after_run(&s.id, 0).unwrap(), "the late stop is finalized with the old slot");
        assert_eq!(store.session(&s.id).unwrap().state, "stopped");
        r.resume(&s.id, Some("A newer operator instruction")).unwrap();
        assert!(store.session(&s.id).unwrap().pending_prompt.unwrap().contains("A newer operator instruction"));
        // A stop that finds the slot already gone applies itself.
        let t = launched(&store, d.path(), None);
        store.set_state(&t.id, "running", None).unwrap();
        assert!(!r.stop(&t.id).unwrap());
        assert_eq!(store.session(&t.id).unwrap().state, "stopped");
    }

    #[test]
    fn stopping_a_settled_run_keeps_cleanup_inside_its_reservation() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        r.reserve(&s.id, false).unwrap();
        store.set_state(&s.id, "idle", None).unwrap();
        store.set_pending(&s.id, "resume", "Old work", false).unwrap();
        let slot = r.procs.lock().unwrap();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let stopping = {
            let r = r.clone();
            let id = s.id.clone();
            std::thread::spawn(move || {
                started_tx.send(()).unwrap();
                done_tx.send(r.stop(&id).unwrap()).unwrap();
            })
        };
        started_rx.recv().unwrap();
        let completed_early = done_rx.recv_timeout(Duration::from_millis(200)).is_ok();
        let during = store.session(&s.id).unwrap().state;
        drop(slot);
        stopping.join().unwrap();
        assert!(!completed_early, "Stop must serialize with the old run's slot, even after its state settled");
        assert_eq!(during, "idle", "no stop cleanup can race past a held reservation");
        r.release_after_run(&s.id, 0).unwrap();
        r.resume(&s.id, Some("New work")).unwrap();
        assert!(store.peek_pending(&s.id).unwrap().unwrap().prompt.contains("New work"));
    }

    #[test]
    fn a_stopped_session_whose_task_moved_on_cannot_run() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let t = store.create_tasks(vec![NewTask {
            workspace: d.path().to_string_lossy().to_string(), title: "A".into(), brief: String::new(),
            priority: "p2".into(), parent_id: None, auto: false, tool: None, model: None, permissions: None,
            depends_on: vec![], created_by: "operator".into(), isolation: None,
            ..Default::default()
        }]).unwrap()[0].id;
        let old = launched(&store, d.path(), Some(t));
        store.claim_task(t, &old.id).unwrap();
        assert!(!r.stop(&old.id).unwrap());
        assert!(store.task(t).unwrap().owner_session.is_none(), "stopping gives the task up");
        // Resumed while nobody owns it: it takes its task back.
        store.set_state(&old.id, "idle", None).unwrap();
        store.start_run(&old.id, "resume", "x", "guarded", "", None).unwrap();
        assert_eq!(store.task(t).unwrap().owner_session.as_deref(), Some(old.id.as_str()));
        // Once another session owns it, the old one can't run, and stopping it leaves the task alone.
        store.set_state(&old.id, "stopped", None).unwrap();
        store.unassign_task(t, &old.id).unwrap();
        let new = launched(&store, d.path(), Some(t));
        store.claim_task(t, &new.id).unwrap();
        store.set_state(&old.id, "idle", None).unwrap();
        assert_eq!(store.start_run(&old.id, "resume", "x", "guarded", "", None).unwrap_err().code, "TASK_REASSIGNED");
        r.stop(&old.id).unwrap();
        assert_eq!(store.task(t).unwrap().owner_session.as_deref(), Some(new.id.as_str()));
    }

    #[test]
    fn words_left_in_the_inbox_become_the_next_prompt() {
        let (store, d) = crate::store::test_store();
        store.update_settings(&json!({"copilot_path": d.path().join("missing.exe").to_string_lossy()})).unwrap();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let s = launched(&store, d.path(), None);
        store.queue_operator_message(&s.id, "use plan B", false, |msgs| prompts::messages(&names("Operator"), msgs)).unwrap(); // reached the inbox as the run ended
        r.tick().unwrap();
        assert!(!store.has_operator_messages(&s.id).unwrap());
        assert!(store.session(&s.id).unwrap().pending_prompt.unwrap().contains("use plan B"));
    }

    #[test]
    fn a_schedule_that_cannot_start_counts_toward_pausing() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let sc = store.create_schedule(crate::store::NewSchedule {
            name: "loop".into(), prompt: "check".into(), workspace: d.path().to_string_lossy().to_string(),
            spec: json!({"every": "15m", "pause_after_failures": 1}), tool: None, model: None, permissions: None,
            made_by: Some("operator".into()), creator_session: None,
            ..Default::default()
        }).unwrap();
        let s = store.create_session(NewSession {
            id: None, name: "loop".into(), workspace: d.path().to_string_lossy().to_string(), origin: "launched",
            tool: "copilot".into(), model: None, permissions: "guarded".into(), parent_id: None, task_id: None,
            schedule_id: Some(sc.id.clone()), env: None, prompt: None,
            ..Default::default()
        }).unwrap();
        let attempt = store.launch_attempt(&s.id, None).unwrap();
        r.fail_launch(&s.id, "The GitHub Copilot CLI was not found.", &attempt);
        assert!(!store.schedule(&sc.id).unwrap().enabled);
    }

    #[test]
    fn a_task_session_that_never_started_keeps_the_operators_words() {
        let (store, d) = crate::store::test_store();
        let r = Runner::new(store.clone(), Arc::new(Tokens::default()), 1);
        let t = store.create_tasks(vec![NewTask {
            workspace: d.path().to_string_lossy().to_string(), title: "fix the parser".into(), brief: "the brief".into(),
            priority: "p2".into(), parent_id: None, auto: false, tool: None, model: None, permissions: None,
            depends_on: vec![], created_by: "operator".into(), isolation: None,
            ..Default::default()
        }]).unwrap()[0].id;
        let s = launched(&store, d.path(), Some(t));
        let text = r.run_text("Ana", &s, "message", "Message from Ana: use plan B", true).unwrap();
        assert!(text.contains("the brief") && text.ends_with("use plan B"), "{text}");
        let plain = r.run_text(
            "Ana",
            &s,
            "resume",
            &prompts::resume(&names("Ana"), None, false),
            true,
        ).unwrap();
        assert!(plain.contains("the brief") && !plain.contains("Continue where you left off"), "{plain}");
        assert_eq!(r.run_text("Ana", &s, "message", "later", false).unwrap(), "later");
    }

    #[test]
    fn a_mission_given_to_another_agent_stays_with_it() {
        let (store, d) = crate::store::test_store();
        store.ensure_builtins("copilot", &d.path().join("assistant")).unwrap();
        let ws = d.path().to_string_lossy().to_string();
        let t = store.create_tasks(vec![NewTask { workspace: ws.clone(), title: "A".into(), priority: "p2".into(),
            created_by: "operator".into(), agent_id: Some("writer".into()), ..Default::default() }]).unwrap()[0].id;
        let old = store.create_session(NewSession { name: "w".into(), workspace: ws, origin: "launched", tool: "copilot".into(),
            permissions: "guarded".into(), task_id: Some(t), agent_id: Some("writer".into()), ..Default::default() }).unwrap();
        store.take_pending(&old.id).unwrap();
        let run = store.start_run(&old.id, "start", "go", "guarded", "", None).unwrap();
        store.end_run(run, Some(0), "finished").unwrap();
        store.unassign_task(t, &old.id).unwrap(); // stopped: back on the board
        // It has run, so editing it would be silently ignored by its conversation: refused.
        assert_eq!(store.edit_task(t, &json!({"permissions": "read-only"}), "operator").unwrap_err().code, "TASK_STARTED");
        store.reassign_task(t, "analyst", None, "operator", |_| SessionClose::Stop).unwrap();
        store.set_state(&old.id, "idle", None).unwrap();
        assert_eq!(store.start_run(&old.id, "resume", "x", "guarded", "", None).unwrap_err().code, "TASK_REASSIGNED");
    }
}
