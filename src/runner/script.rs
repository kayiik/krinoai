//! Literal local operations. A process group owns lifetime, not filesystem authority.
use super::*;
use std::{fs, io, path::Path, thread, time::Instant};

const LIMIT: usize = 64 * 1024;

fn capture(mut stream: impl Read) -> io::Result<String> {
    let mut bytes = Vec::new();
    stream.by_ref().take(LIMIT as u64).read_to_end(&mut bytes)?;
    io::copy(&mut stream, &mut io::sink())?;
    let mut text = String::from_utf8_lossy(&bytes).into_owned();
    if text.len() > LIMIT {
        let mut end = LIMIT;
        while !text.is_char_boundary(end) { end -= 1; }
        text.truncate(end);
    }
    Ok(text)
}

fn structured(file: &fs::File) -> Result<Value> {
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.is_empty() { return Ok(Value::Null); }
    if bytes.len() > LIMIT { return Err(bad("Script output file exceeds 64 KiB")); }
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| bad("Invalid script output JSON"))?;
    if !v.as_object().is_some_and(|o| o.keys().all(|k| matches!(&**k,"summary"|"route"|"refs")))
        || v.get("summary").is_some_and(|x| !x.is_string())
        || check_step_output(v.get("refs"), v.get("route")).is_err() {
        return Err(bad("Invalid script output fields"));
    }
    Ok(v)
}

struct Execution {
    owned: process::Owned,
    file: tempfile::NamedTempFile,
    _brief_file: tempfile::NamedTempFile,
    deadline: Instant,
}

impl Execution {
    fn start(kind: &StepKind, workspace: &str, brief: &str) -> Result<Self> {
        let StepKind::Script { command,args,timeout_seconds,cwd_subdir,.. } = kind else {
            return Err(internal("Not a script step"));
        };
        let root = Path::new(workspace);
        let cwd = root.join(cwd_subdir.as_deref().unwrap_or(""));
        if !local_absolute(root) || Path::new(&Store::canonical_folder(cwd.to_str().ok_or_else(|| bad("Invalid cwd"))?)?) != cwd {
            return Err(bad("Script working directory must remain inside the approved workspace without redirection"));
        }
        let exe = fs::canonicalize(command)?;
        if !local_absolute(&exe) { return Err(bad("Script executable must be local")); }
        #[cfg(windows)]
        if !exe.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("exe")) {
            return Err(bad("Script path must resolve to a native .exe"));
        }
        let file = tempfile::NamedTempFile::new()?;
        let brief_file = tempfile::NamedTempFile::new_in(
            file.path().parent().ok_or_else(|| internal("Script output file has no parent"))?,
        )?;
        fs::write(brief_file.path(), brief)?;
        let mut cmd = process::suspended_command(exe);
        cmd.args(args).current_dir(cwd).env_clear()
            .envs(crate::compat::OUTPUT_FILE_VARS.map(|key| (key,file.path())))
            .envs(crate::compat::STEP_BRIEF_FILE_VARS.map(|key| (key,brief_file.path())))
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") { cmd.env("SystemRoot",root); }
        let owned = process::spawn_suspended(&mut cmd,false,true)?.resume()?;
        Ok(Self { owned,file,_brief_file:brief_file,deadline:Instant::now()+Duration::from_secs((*timeout_seconds).into()) })
    }

    fn wait(mut self, runner: &Runner, id: i64) -> Result<(Value, String, Option<String>)> {
        let stdout = self.owned.child.stdout.take().expect("piped stdout");
        let stderr = self.owned.child.stderr.take().expect("piped stderr");
        let out = thread::spawn(move || capture(stdout));
        let err = thread::spawn(move || capture(stderr));
        let mut timed_out = false;
        let waited = loop {
            match self.owned.script_root_exited() {
                Ok(true) => break Ok(()),
                Err(e) => break Err(e.into()),
                _ => {}
            }
            if Instant::now() >= self.deadline { timed_out = true; break Ok(()); }
            match runner.store.script_cancelled(id) {
                Ok(true) => break Ok(()),
                Err(e) => break Err(e),
                _ => {}
            }
            thread::sleep(Duration::from_millis(20));
        };
        self.owned.job.terminate_script();
        // Do not release the slot or publish a result while descendants can still write.
        let cleanup_deadline = Instant::now() + Duration::from_secs(5);
        let mut announced = false;
        let status = loop {
            let stopped = self.owned.child.try_wait().and_then(|status| match status {
                Some(code) => runner.script_job_active(&self.owned.job).map(|active| (!active).then_some(code)),
                None => Ok(None),
            });
            if let Ok(Some(code)) = stopped { break code; }
            if announced || stopped.is_err() || Instant::now() >= cleanup_deadline {
                if !announced {
                    match runner.store.mark_script_cleanup_pending(id) {
                        Ok(()) => announced = true,
                        Err(e) => eprintln!("krino: recording pending script cleanup {id}: {e}"),
                    }
                }
                thread::sleep(Duration::from_secs(1));
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        };
        let stdout = out.join().map_err(|_| internal("Script stdout reader stopped"))??;
        let stderr = err.join().map_err(|_| internal("Script stderr reader stopped"))??;
        waited?;
        let mut error = if timed_out { Some("Script timed out".to_owned()) }
            else if !status.success() { Some(format!("Script exited with {status}")) } else { None };
        let output = if error.is_none() {
            match self.file.reopen().map_err(Into::into).and_then(|file| structured(&file)) {
                Ok(v) => v,
                Err(e) => { error = Some(e.message); Value::Null }
            }
        } else { Value::Null };
        let summary = output["summary"].as_str().unwrap_or(&stdout).to_owned();
        Ok((json!({"exit_code":process::exit_code(status),"timed_out":timed_out,
            "stdout":stdout,"stderr":stderr,"output":output}),summary,error))
    }
}

impl Runner {
    pub(super) fn script_job_active(&self, job: &process::Job) -> io::Result<bool> {
        #[cfg(test)]
        if self.script_probe_failures.try_update(std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire, |n| n.checked_sub(1)).is_ok() {
            return Err(io::Error::other("Injected cleanup probe error"));
        }
        job.active()
    }

    pub(super) fn dispatch_scripts(self: &Arc<Self>, max: usize) -> Result<()> {
        let helper = self.store.assistant_session()?;
        let mut slots = self.procs.lock().unwrap();
        if self.scripts_closing.load(std::sync::atomic::Ordering::Acquire) { return Ok(()); }
        for id in self.store.script_attempts(false)? {
            if !slots.contains_key(&format!("script:{id}")) {
                self.store.finish_script(id,&Value::Null,"",Some("Interrupted script attempt; not replayed"))?;
            }
        }
        for id in self.store.script_attempts(true)? {
            if Self::occupied_slots(&slots,helper.as_deref()) >= max { break; }
            if !self.store.claim_script(id)? { continue; }
            // Slice 3.11: a retry whose intent is already confirmed
            // reuses the recorded reference and does not act again.
            if self.store.reuse_confirmed_script_intent(id)? { continue; }
            let execution = match self.store.launch_script(id, Execution::start) {
                Ok(x) => x,
                Err(e) if e.code == "INTENT_ALREADY_CONFIRMED" => {
                    // Slice 3.11: the effect already happened; settle
                    // from its recorded reference instead of acting.
                    let _ = self.store.reuse_confirmed_script_intent(id);
                    continue;
                }
                Err(e) => { self.store.finish_script(id,&Value::Null,"",Some(&e.message))?; continue; }
            };
            let key = format!("script:{id}");
            slots.insert(key.clone(),Proc { run_id:id,job:Some(execution.owned.job.clone()),live_control:None,interactive:false,
                timed_out:false,draining:false,steered:false,deadline:None,admission:None });
            let runner = self.clone();
            thread::spawn(move || {
                let (mut receipt,summary,error) = execution.wait(&runner,id)
                    .unwrap_or_else(|e| (json!({"error":e.message}),String::new(),Some(e.message)));
                // Slice 3.11: script receipts carry the intent key.
                if let Ok(key) = runner.store.script_intent_key(id) {
                    receipt["intent_key"] = json!(key);
                }
                let mut slots = runner.procs.lock().unwrap();
                if let Err(e) = runner.store.finish_script(id,&receipt,&summary,error.as_deref()) {
                    eprintln!("krino: settling script attempt {id}: {e}");
                }
                slots.remove(&key);
            });
        }
        Ok(())
    }
}
