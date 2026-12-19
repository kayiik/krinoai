//! Owned agent processes. On Windows each run lives in a Job so stopping it ends its whole tree.
use std::{
    io,
    process::Command,
};

#[cfg(not(windows))]
use std::process::Child;
#[cfg(not(windows))]
type ProcessChild = Child;
#[cfg(windows)]
pub use windows_job::ProcessChild;
#[cfg(windows)]
pub use windows_job::into_std_child;

// Distinguish job termination for steer from an ordinary CLI failure (including exit 1).
#[cfg(windows)]
pub(super) const STEER_EXIT: i64 = 0x425253;
#[cfg(not(windows))]
pub(super) const STEER_EXIT: i64 = -9;

pub(super) fn exit_code(status: std::process::ExitStatus) -> Option<i64> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if status.signal() == Some(9) { return Some(STEER_EXIT); }
    }
    status.code().map(i64::from)
}

pub struct Owned {
    pub child: ProcessChild,
    pub job: std::sync::Arc<Job>,
}

impl Owned {
    pub(super) fn script_root_exited(&mut self) -> io::Result<bool> {
        #[cfg(windows)]
        { self.child.try_wait().map(|s| s.is_some()) }
        #[cfg(unix)]
        {
            // Leave the leader waitable: its PID/PGID cannot be recycled before our final signal.
            let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
            let result = unsafe { libc::waitid(libc::P_PID, self.child.id(), &mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT) };
            if result != 0 { return Err(io::Error::last_os_error()); }
            Ok(unsafe { info.si_pid() } != 0)
        }
    }
}

/// A process created inside its job but not yet running (not one instruction of the
/// agent has run: `CREATE_SUSPENDED` on Windows, a shell that stops itself before
/// exec'ing the program on Unix).
pub struct Suspended {
    child: ProcessChild,
    job: Job,
}

impl Suspended {
    /// Let it run.
    pub fn resume(self) -> io::Result<Owned> {
        let Suspended { child, job } = self;
        if let Err(e) = job.start(&child) {
            let mut c = child;
            let _ = c.kill();
            let _ = c.wait();
            return Err(e);
        }
        Ok(Owned { child, job: std::sync::Arc::new(job) })
    }

    /// Discard it without letting it run.
    pub fn abandon(self) {
        self.job.terminate();
        let mut c = self.child;
        let _ = c.kill();
        let _ = c.wait();
    }
}

/// Build a command for a child that must not run until `resume` releases it.
///
/// On Windows this is just `Command::new(program)`: `spawn_suspended` uses
/// `CREATE_SUSPENDED` there. On Unix there is no equivalent flag, so the
/// command is a shell that stops itself (`kill -STOP $$`) before exec'ing
/// the real program; `resume` SIGCONTs it, the shell execs the program
/// (same pid), and the agent only ever runs after release. The shell exec
/// satisfies std's spawn handshake, which a SIGSTOP in `pre_exec` would
/// deadlock, and because the wrap is the command itself, std still applies
/// the env, cwd and stdio the caller configures afterwards — a re-exec in
/// `pre_exec` would lose the command's env.
///
/// Callers keep appending the real program's arguments (and env/cwd/stdio)
/// to the returned command exactly as they would to `Command::new`: the
/// wrapper's fixed arguments come first, so appended arguments land as the
/// real program's arguments. Only use this for children `spawn_suspended`
/// will suspend (`kill_on_close=true`); interactive consoles are built with
/// plain `Command::new` and run at once, like Windows new consoles.
pub fn suspended_command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    #[cfg(not(windows))]
    {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "kill -STOP $$; exec \"$@\"", "sh"]).arg(program);
        cmd
    }
    #[cfg(windows)]
    {
        Command::new(program)
    }
}

/// Create `cmd` inside a new job without letting it run yet (`resume` starts it).
/// `kill_on_close`: the tree dies when Krino exits.
pub fn spawn_suspended(cmd: &mut Command, new_console: bool, kill_on_close: bool) -> io::Result<Suspended> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const CREATE_SUSPENDED: u32 = 0x0000_0004;
        let job = Job::new(kill_on_close)?;
        let child = if new_console {
            ProcessChild::new_console(cmd)?
        } else {
            cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED);
            ProcessChild::from(cmd.spawn()?)
        };
        if let Err(e) = job.attach(&child) {
            let mut c = child;
            let _ = c.kill();
            let _ = c.wait();
            return Err(e);
        }
        Ok(Suspended { child, job })
    }
    #[cfg(not(windows))]
    {
        // `kill_on_close` is the Linux half of the Windows job: when the tree must die with
        // Krino, the child asks for SIGKILL on parent death (PR_SET_PDEATHSIG). Without it a
        // killed or restarted server orphans its agents, which keep running (and looking
        // alive to waiters) under init.
        //
        // The child stops before running the agent: that is the Unix half of
        // Windows `CREATE_SUSPENDED`. Without it the child would exec at once
        // and a launch held at activation would still have run — consuming a
        // script turn, sending MCP traffic, and acting on the prompt before
        // the hold. The stop itself lives in the command (see
        // `suspended_command`): a SIGSTOP in `pre_exec` cannot do it, because
        // std's `spawn()` blocks on an error-pipe handshake until the child
        // execs, so a child that stops before exec deadlocks `spawn()` itself;
        // and a re-exec in `pre_exec` would run before std applies the
        // command's env, so the child would lose it. `resume` SIGCONTs only
        // after observing the stopped state, so a SIGCONT can never race
        // ahead of the SIGSTOP and park the child forever. (Interactive
        // consoles pass `kill_on_close=false`, like Windows new consoles,
        // and are not suspended.)
        use std::os::unix::process::CommandExt;
        let _ = new_console;
        cmd.process_group(0);
        if kill_on_close {
            // The wrapper shell defers the real exec until `resume`, so a
            // missing agent binary would no longer fail the spawn — it would
            // surface as the shell's exit (127) after the run started.
            // Validate the program up front so a pre-start executable
            // failure still fails here, before any run is recorded.
            validate_executable(suspended_program(cmd))?;
            // PR_SET_PDEATHSIG is Linux-only; on other Unix (macOS) there is
            // no equivalent, so the child simply does not ask for it — the
            // same gating src/relay/server.rs already uses.
            #[cfg(target_os = "linux")]
            unsafe {
                cmd.pre_exec(|| {
                    if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let child = cmd.spawn()?;
        let pid = child.id();
        Ok(Suspended { child, job: Job { pid, signals_closed: Default::default(), suspended: kill_on_close } })
    }
}

#[cfg(not(windows))]
pub struct Job {
    pid: u32,
    signals_closed: std::sync::Mutex<bool>,
    /// True when the child stops itself before running the agent (see
    /// `suspended_command`) and needs a SIGCONT to run.
    suspended: bool,
}
#[cfg(not(windows))]
impl Job {
    fn start(&self, _child: &Child) -> io::Result<()> {
        if !self.suspended {
            return Ok(());
        }
        // Only SIGCONT once the child is actually stopped: a SIGCONT
        // sent before the shell stops itself would let the later SIGSTOP
        // park it forever. The shell stops right after exec, so this is
        // quick; a child that already exited (bad executable) surfaces
        // when it is reaped, not here.
        let pid = self.pid;
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
                Ok(stat) => {
                    if proc_state(&stat) == Some(b'T') {
                        break;
                    }
                }
                Err(_) => return Ok(()),
            }
            if std::time::Instant::now() >= until {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        unsafe {
            libc::kill(pid as i32, libc::SIGCONT);
        }
        Ok(())
    }
    pub fn terminate(&self) {
        let closed = self.signals_closed.lock().unwrap();
        if !*closed { let _ = self.signal(9); }
    }
    pub fn terminate_script(&self) {
        // Serialize shutdown with the final group signal, before the worker reaps the leader.
        let mut closed = self.signals_closed.lock().unwrap();
        if !*closed { let _ = self.signal(9); }
        *closed = true;
    }
    fn signal(&self, signal: i32) -> io::Result<bool> {
        unsafe extern "C" { fn kill(pid: i32, sig: i32) -> i32; }
        if unsafe { kill(-(self.pid as i32), signal) } == 0 { return Ok(true); }
        let e = io::Error::last_os_error();
        if e.raw_os_error() == Some(3) { Ok(false) } else { Err(e) } // ESRCH: group is gone
    }
    pub fn active(&self) -> io::Result<bool> { self.signal(0) }
    pub fn terminate_for_steer(&self) { self.terminate(); }
}

/// Extract the std child from an owned process when it wraps one.
/// On Unix the owned child already is a std child; on Windows only
/// non-console spawns wrap one — a console child has no stdio pipes
/// to hand to the ACP driver. Used by ACP launches, which drive the
/// child over stdio after the suspended spawn is released.
#[cfg(not(windows))]
pub fn into_std_child(child: ProcessChild) -> Option<std::process::Child> {
    Some(child)
}

/// The real program a (possibly wrapped) suspended command will exec: the
/// wrapper shell's fourth argument, when the command was built by
/// `suspended_command`, else the command's own program.
#[cfg(not(windows))]
fn suspended_program(cmd: &Command) -> &std::ffi::OsStr {
    if cmd.get_program() == "sh" {
        let args: Vec<_> = cmd.get_args().collect();
        if args.len() >= 4
            && args[0] == "-c"
            && args[1] == "kill -STOP $$; exec \"$@\""
            && args[2] == "sh"
        {
            return args[3];
        }
    }
    cmd.get_program()
}

/// Check `program` is an executable file before a suspended spawn: the
/// wrapper shell only execs it after `resume`, so without this a missing
/// binary would not fail the spawn. A bare name is resolved through PATH,
/// like execvp; a name that exists but is not executable keeps searching.
#[cfg(not(windows))]
fn validate_executable(program: &std::ffi::OsStr) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    fn check(path: &std::path::Path) -> io::Result<()> {
        let md = std::fs::metadata(path)?;
        if !md.is_file() || md.permissions().mode() & 0o111 == 0 {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied,
                format!("{} is not an executable file", path.display())));
        }
        Ok(())
    }
    if program.as_encoded_bytes().contains(&b'/') {
        return check(std::path::Path::new(program));
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        if check(&dir.join(program)).is_ok() {
            return Ok(());
        }
    }
    Err(io::Error::new(io::ErrorKind::NotFound,
        format!("{} not found on PATH", program.to_string_lossy())))
}

/// The state letter of `/proc/<pid>/stat` (`T` = stopped). The comm field may
/// contain spaces and parentheses, so it is read after the last `)`.
#[cfg(not(windows))]
fn proc_state(stat: &str) -> Option<u8> {
    let after = stat.rfind(')')?;
    stat[after + 1..].split_ascii_whitespace().next()?.as_bytes().first().copied()
}

#[cfg(windows)]
pub use windows_job::Job;

#[cfg(windows)]
mod windows_job {
    use std::{
        cmp::Ordering,
        ffi::{c_void, OsStr},
        io,
        mem::{size_of, size_of_val},
        os::windows::{
            ffi::OsStrExt,
            io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle},
            process::{ChildExt, ExitStatusExt},
        },
        path::Path,
        process::{Child, ChildStderr, ChildStdout, Command, ExitStatus},
        ptr,
    };

    #[repr(C)]
    #[derive(Default)]
    struct StartupInfo {
        size: u32,
        reserved: *mut u16,
        desktop: *mut u16,
        title: *mut u16,
        x: u32,
        y: u32,
        x_size: u32,
        y_size: u32,
        x_chars: u32,
        y_chars: u32,
        fill: u32,
        flags: u32,
        show: u16,
        reserved_size: u16,
        reserved_bytes: *mut u8,
        stdin: RawHandle,
        stdout: RawHandle,
        stderr: RawHandle,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ProcessInfo {
        process: RawHandle,
        thread: RawHandle,
        pid: u32,
        tid: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct BasicLimits {
        times: [i64; 2],
        flags: u32,
        working_set: [usize; 2],
        process_count: u32,
        affinity: usize,
        priority: u32,
        scheduling: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct ExtendedLimits {
        basic: BasicLimits,
        io_counters: [u64; 6],
        memory: [usize; 4],
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateProcessW(
            application: *const u16, command: *mut u16, process_attributes: *const c_void,
            thread_attributes: *const c_void, inherit: i32, flags: u32, environment: *const c_void,
            directory: *const u16, startup: *const StartupInfo, info: *mut ProcessInfo,
        ) -> i32;
        fn WaitForSingleObject(handle: RawHandle, timeout: u32) -> u32;
        fn GetExitCodeProcess(process: RawHandle, code: *mut u32) -> i32;
        fn TerminateProcess(process: RawHandle, code: u32) -> i32;
        fn CompareStringOrdinal(a: *const u16, a_len: i32, b: *const u16, b_len: i32, ignore_case: i32) -> i32;
        fn CreateJobObjectW(attributes: *const c_void, name: *const u16) -> RawHandle;
        fn SetInformationJobObject(job: RawHandle, class: i32, limits: *const c_void, size: u32) -> i32;
        fn AssignProcessToJobObject(job: RawHandle, process: RawHandle) -> i32;
        fn ResumeThread(thread: RawHandle) -> u32;
        fn TerminateJobObject(job: RawHandle, exit_code: u32) -> i32;
        fn QueryInformationJobObject(job: RawHandle, class: i32, info: *mut c_void, size: u32, written: *mut u32) -> i32;
    }

    enum ChildHandle {
        Standard(Child),
        Console { process: OwnedHandle, thread: OwnedHandle, pid: u32, status: Option<ExitStatus> },
    }

    pub struct ProcessChild {
        handle: ChildHandle,
        pub stdout: Option<ChildStdout>,
        pub stderr: Option<ChildStderr>,
    }

    impl From<Child> for ProcessChild {
        fn from(mut child: Child) -> Self {
            Self { stdout: child.stdout.take(), stderr: child.stderr.take(), handle: ChildHandle::Standard(child) }
        }
    }

    impl ProcessChild {
        pub(super) fn new_console(cmd: &Command) -> io::Result<Self> {
            let mut command = command_line(cmd)?;
            let environment = environment(cmd)?;
            let directory = cmd.get_current_dir().map(|p| wide(p.as_os_str())).transpose()?;
            let startup = StartupInfo {
                size: size_of::<StartupInfo>() as u32,
                #[cfg(test)]
                flags: 1, // STARTF_USESHOWWINDOW
                #[cfg(test)]
                show: 0, // SW_HIDE, without redirecting the console handles
                ..StartupInfo::default()
            };
            let mut info = ProcessInfo::default();
            // No STARTF_USESTDHANDLES and no inherited handles: Windows supplies console stdio.
            let ok = unsafe {
                CreateProcessW(
                    ptr::null(), command.as_mut_ptr(), ptr::null(), ptr::null(), 0,
                    0x10 | 0x4 | 0x400, // CREATE_NEW_CONSOLE | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT
                    environment.as_ptr().cast(), directory.as_ref().map_or(ptr::null(), |d| d.as_ptr()),
                    &startup, &mut info,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                handle: ChildHandle::Console {
                    process: unsafe { OwnedHandle::from_raw_handle(info.process) },
                    thread: unsafe { OwnedHandle::from_raw_handle(info.thread) },
                    pid: info.pid,
                    status: None,
                },
                stdout: None,
                stderr: None,
            })
        }

        pub fn id(&self) -> u32 {
            match &self.handle {
                ChildHandle::Standard(c) => c.id(),
                ChildHandle::Console { pid, .. } => *pid,
            }
        }

        pub fn wait(&mut self) -> io::Result<ExitStatus> {
            match &mut self.handle {
                ChildHandle::Standard(c) => c.wait(),
                ChildHandle::Console { process, status, .. } => {
                    if let Some(status) = status {
                        return Ok(*status);
                    }
                    if unsafe { WaitForSingleObject(process.as_raw_handle(), u32::MAX) } != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let mut code = 0;
                    if unsafe { GetExitCodeProcess(process.as_raw_handle(), &mut code) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    let result = ExitStatus::from_raw(code);
                    *status = Some(result);
                    Ok(result)
                }
            }
        }

        pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            match &mut self.handle {
                ChildHandle::Standard(c) => c.try_wait(),
                ChildHandle::Console { process, status, .. } => {
                    if let Some(status) = status {
                        return Ok(Some(*status));
                    }
                    match unsafe { WaitForSingleObject(process.as_raw_handle(), 0) } {
                        0 => self.wait().map(Some),
                        258 => Ok(None), // WAIT_TIMEOUT (not the process's exit code)
                        _ => Err(io::Error::last_os_error()),
                    }
                }
            }
        }

        pub fn kill(&mut self) -> io::Result<()> {
            match &mut self.handle {
                ChildHandle::Standard(c) => c.kill(),
                ChildHandle::Console { process, status, .. } => {
                    if status.is_some() || unsafe { TerminateProcess(process.as_raw_handle(), 1) } != 0 {
                        return Ok(());
                    }
                    let error = io::Error::last_os_error();
                    if self.try_wait()?.is_some() { Ok(()) } else { Err(error) }
                }
            }
        }

        fn process_handle(&self) -> RawHandle {
            match &self.handle {
                ChildHandle::Standard(c) => c.as_raw_handle(),
                ChildHandle::Console { process, .. } => process.as_raw_handle(),
            }
        }

        fn thread_handle(&self) -> RawHandle {
            match &self.handle {
                ChildHandle::Standard(c) => c.main_thread_handle().as_raw_handle(),
                ChildHandle::Console { thread, .. } => thread.as_raw_handle(),
            }
        }
    }

    /// Extract the std child from an owned process when it wraps one:
    /// only non-console spawns do — a console child has no stdio
    /// pipes to hand to the ACP driver.
    pub fn into_std_child(child: ProcessChild) -> Option<Child> {
        match child.handle {
            ChildHandle::Standard(c) => Some(c),
            ChildHandle::Console { .. } => None,
        }
    }

    fn wide(value: &OsStr) -> io::Result<Vec<u16>> {
        let mut result: Vec<_> = value.encode_wide().collect();
        if result.contains(&0) || result.len() >= i32::MAX as usize {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Windows process string"));
        }
        result.push(0);
        Ok(result)
    }

    fn compare_keys(a: &[u16], b: &[u16]) -> Ordering {
        // Both keys are NUL-terminated; ordinal ignore-case matches Windows environment names.
        match unsafe { CompareStringOrdinal(a.as_ptr(), -1, b.as_ptr(), -1, 1) } {
            1 => Ordering::Less,
            2 => Ordering::Equal,
            3 => Ordering::Greater,
            _ => unreachable!("valid UTF-16 environment keys"),
        }
    }

    fn environment(cmd: &Command) -> io::Result<Vec<u16>> {
        let mut entries = std::env::vars_os()
            .map(|(k, v)| Ok((wide(&k)?, wide(&v)?)))
            .collect::<io::Result<Vec<_>>>()?;
        for (key, value) in cmd.get_envs() {
            let key = wide(key)?;
            entries.retain(|(k, _)| compare_keys(k, &key) != Ordering::Equal);
            if let Some(value) = value {
                entries.push((key, wide(value)?));
            }
        }
        entries.sort_by(|(a, _), (b, _)| compare_keys(a, b));
        let mut block = Vec::new();
        for (key, value) in entries {
            block.extend_from_slice(&key[..key.len() - 1]);
            block.push(b'=' as u16);
            block.extend(value);
        }
        if block.is_empty() {
            block.push(0);
        }
        block.push(0);
        Ok(block)
    }

    fn quote_argument(out: &mut Vec<u16>, arg: &OsStr, batch: bool) -> io::Result<()> {
        let encoded = wide(arg)?;
        out.push(b'"' as u16);
        let mut slashes = 0;
        for &ch in &encoded[..encoded.len() - 1] {
            match ch {
                92 => slashes += 1,
                34 => {
                    out.extend(std::iter::repeat_n(92, slashes * 2 + usize::from(!batch)));
                    out.extend_from_slice(if batch { &[34, 34] } else { &[34] });
                    slashes = 0;
                }
                _ => {
                    if batch && (ch == 10 || ch == 13) {
                        return Err(io::Error::new(io::ErrorKind::InvalidInput, "newline in batch argument"));
                    }
                    out.extend(std::iter::repeat_n(92, slashes));
                    slashes = 0;
                    if batch && ch == 37 {
                        // Prevent cmd.exe from expanding %VARIABLE% while retaining a literal %.
                        out.extend("%%cd:~,".encode_utf16());
                    }
                    out.push(ch);
                }
            }
        }
        out.extend(std::iter::repeat_n(92, slashes * 2));
        out.push(b'"' as u16);
        Ok(())
    }

    fn command_line(cmd: &Command) -> io::Result<Vec<u16>> {
        let program = cmd.get_program();
        let batch = Path::new(program).extension().is_some_and(|ext|
            ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        let mut line = Vec::new();
        if batch {
            let script = wide(program)?;
            if script.iter().any(|c| [34, 37, 94].contains(c)) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid batch script path"));
            }
            let shell = std::env::var_os("ComSpec").unwrap_or_else(|| "cmd.exe".into());
            quote_argument(&mut line, &shell, false)?;
            line.extend(" /e:ON /v:OFF /d /s /c \"".encode_utf16());
        }
        // argv[0] uses literal backslashes; program names cannot contain quotes.
        let program = wide(program)?;
        if program.contains(&34) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "quote in executable path"));
        }
        line.push(34);
        line.extend_from_slice(&program[..program.len() - 1]);
        line.push(34);
        for arg in cmd.get_args() {
            line.push(32);
            quote_argument(&mut line, arg, batch)?;
        }
        if batch {
            line.push(34);
        }
        line.push(0);
        Ok(line)
    }

    pub struct Job(OwnedHandle);

    impl Job {
        pub fn active(&self) -> io::Result<bool> {
            #[repr(C)]
            #[derive(Default)]
            struct Accounting { times: [i64; 4], faults: u32, total: u32, active: u32, terminated: u32 }
            let mut info = Accounting::default();
            if unsafe { QueryInformationJobObject(self.0.as_raw_handle(), 1, (&raw mut info).cast(),
                size_of_val(&info) as u32, ptr::null_mut()) } == 0 { return Err(io::Error::last_os_error()); }
            Ok(info.active != 0)
        }
        pub fn new(kill_on_close: bool) -> io::Result<Self> {
            let raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
            if raw.is_null() {
                return Err(io::Error::last_os_error());
            }
            let job = Self(unsafe { OwnedHandle::from_raw_handle(raw) });
            if kill_on_close {
                let mut limits = ExtendedLimits::default();
                limits.basic.flags = 0x2000; // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                let ok = unsafe {
                    SetInformationJobObject(raw, 9, (&raw const limits).cast(), size_of_val(&limits) as u32)
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(job)
        }

        /// Put the (suspended) process in the job before its first instruction runs.
        pub fn attach(&self, child: &ProcessChild) -> io::Result<()> {
            if unsafe { AssignProcessToJobObject(self.0.as_raw_handle(), child.process_handle()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        /// Let the suspended process run.
        pub(super) fn start(&self, child: &ProcessChild) -> io::Result<()> {
            if unsafe { ResumeThread(child.thread_handle()) } == u32::MAX {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub fn terminate(&self) {
            unsafe { TerminateJobObject(self.0.as_raw_handle(), 1) };
        }
        pub fn terminate_script(&self) { self.terminate(); }
        pub fn terminate_for_steer(&self) {
            unsafe { TerminateJobObject(self.0.as_raw_handle(), super::STEER_EXIT as u32) };
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};

        #[link(name = "shell32")]
        unsafe extern "system" {
            fn CommandLineToArgvW(command: *const u16, count: *mut i32) -> *mut *mut u16;
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn LocalFree(memory: *mut c_void) -> *mut c_void;
            fn GetStartupInfoW(info: *mut StartupInfo);
        }

        #[test]
        fn console_probe_child() {
            use std::io::IsTerminal;
            let Some(path) = std::env::var_os("KRINO_TEST_STARTUP_RECORD") else { return };
            let mut info = StartupInfo::default();
            unsafe { GetStartupInfoW(&mut info) };
            let record = serde_json::json!({"pid": std::process::id(), "flags": info.flags, "show": info.show,
                "tty": [io::stdin().is_terminal(), io::stdout().is_terminal(), io::stderr().is_terminal()]});
            std::fs::write(path, record.to_string()).unwrap();
        }

        #[test]
        fn quiet_fixture_console_requests_hidden_with_terminal_stdio() {
            use std::time::{Duration, Instant};
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("startup.json");
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "runner::process::windows_job::tests::console_probe_child", "--nocapture"])
                .env("KRINO_TEST_STARTUP_RECORD", &path);
            let mut owned = super::super::spawn_suspended(&mut cmd, true, true).unwrap().resume().unwrap();
            let until = Instant::now() + Duration::from_secs(10);
            loop {
                if let Some(status) = owned.child.try_wait().unwrap() { assert!(status.success()); break; }
                assert!(Instant::now() < until, "startup probe timed out"); // kill-on-close job
                std::thread::sleep(Duration::from_millis(10));
            }
            let record: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            eprintln!("console startup: {record}");
            assert_eq!(record["pid"], owned.child.id());
            assert_eq!(record["tty"], serde_json::json!([true, true, true]));
            assert_ne!(record["flags"].as_u64().unwrap() & 1, 0, "missing STARTF_USESHOWWINDOW");
            assert_eq!(record["show"], 0, "expected SW_HIDE");
        }

        #[test]
        fn console_arguments_round_trip_windows_parser() {
            let args = [
                OsString::from(""),
                OsString::from("space and\ttab"),
                OsString::from(r#"a\"b\\"c"#),
                OsString::from(r"trailing space \"),
                OsString::from(r"%OS% ! ^ & | < >"),
                OsString::from("caf\u{e9} \u{1f600}"),
                OsString::from_wide(&[0xd800]),
            ];
            let mut cmd = Command::new(r"C:\Program Files\agent.exe");
            cmd.args(&args);
            let line = command_line(&cmd).unwrap();
            let mut count = 0;
            let parsed = unsafe { CommandLineToArgvW(line.as_ptr(), &mut count) };
            assert!(!parsed.is_null());
            let actual: Vec<_> = unsafe { std::slice::from_raw_parts(parsed, count as usize) }.iter().map(|&p| {
                let mut len = 0;
                while unsafe { *p.add(len) } != 0 { len += 1; }
                OsString::from_wide(unsafe { std::slice::from_raw_parts(p, len) })
            }).collect();
            unsafe { LocalFree(parsed.cast()) };
            let expected: Vec<_> = [OsString::from(r"C:\Program Files\agent.exe")].into_iter().chain(args).collect();
            assert_eq!(actual, expected);
        }

        #[test]
        fn console_environment_merges_case_insensitively_in_utf16_order() {
            let mut cmd = Command::new("unused.exe");
            cmd.env("pAtH", "replacement").env_remove("oS")
                .env("KRINO_ORDER_\u{e000}", "last")
                .env("KRINO_ORDER_\u{10000}", "first");
            let block = environment(&cmd).unwrap();
            assert!(block.ends_with(&[0, 0]));
            let entries: Vec<_> = block.split(|&c| c == 0).filter(|e| !e.is_empty()).map(String::from_utf16_lossy).collect();
            let paths: Vec<_> = entries.iter().filter(|e| e.split_once('=').is_some_and(|(k, _)| k.eq_ignore_ascii_case("PATH"))).collect();
            assert_eq!(paths.len(), 1);
            assert_eq!(paths[0].split_once('=').unwrap().1, "replacement");
            assert!(!entries.iter().any(|e| e.split_once('=').is_some_and(|(k, _)| k.eq_ignore_ascii_case("OS"))));
            let ordered: Vec<_> = entries.iter().filter(|e| e.starts_with("KRINO_ORDER_")).map(String::as_str).collect();
            assert_eq!(ordered, ["KRINO_ORDER_\u{10000}=first", "KRINO_ORDER_\u{e000}=last"]);
        }
    }

}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{io::IsTerminal, process::Stdio};

    fn lifecycle_child(cmd: &mut Command) -> Suspended {
        spawn_suspended(cmd, false, true).unwrap()
    }

    #[test]
    fn hardening_lifecycle_children_keep_redirected_io() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("redirected");
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "[IO.File]::WriteAllText($env:KRINO_TEST_IO, [Console]::IsOutputRedirected.ToString()); exit 0"])
            .env("KRINO_TEST_IO", &output).stdout(Stdio::null());
        let mut child = lifecycle_child(&mut cmd).resume().unwrap();
        assert_eq!(child.child.wait().unwrap().code(), Some(0));
        assert_eq!(std::fs::read_to_string(output).unwrap(), "True",
            "lifecycle children must honor redirected IO, not open a new console");
    }

    #[test]
    fn new_console_has_tty_from_redirected_parent() {
        let output = crate::runner::quiet_test_command(std::env::current_exe().unwrap())
            .args(["--exact", "runner::process::tests::redirected_console_parent", "--nocapture"])
            .env("KRINO_TEST_REDIRECTED_CONSOLE_PARENT", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }

    #[test]
    fn redirected_console_parent() {
        if std::env::var_os("KRINO_TEST_REDIRECTED_CONSOLE_PARENT").is_none() {
            return;
        }
        assert!(!io::stdin().is_terminal());
        assert!(!io::stdout().is_terminal());
        assert!(!io::stderr().is_terminal());
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "if ([Console]::IsInputRedirected -or [Console]::IsOutputRedirected -or [Console]::IsErrorRedirected) { exit 2 } else { exit 0 }"]);
        let mut owned = spawn_suspended(&mut cmd, true, true).unwrap().resume().unwrap();
        assert_eq!(owned.child.wait().unwrap().code(), Some(0), "new console inherited redirected stdio");
    }

    #[test]
    fn new_console_preserves_environment_and_directory() {
        let dir = tempfile::Builder::new().prefix("krino console ").tempdir().unwrap();
        let output = dir.path().join("environment.json");
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "$info = @{directory=(Get-Location).Path; value=$env:KRINO_CONSOLE_VALUE; removed=$env:OS; inherited=$env:SystemRoot}; [IO.File]::WriteAllText($env:KRINO_CONSOLE_OUTPUT, (ConvertTo-Json -Compress $info))"]);
        let value = "spaces \"quotes\" %OS% \u{e9}\u{1f600}";
        cmd.current_dir(dir.path()).env("kRiNo_cOnSoLe_VaLuE", value)
            .env("KRINO_CONSOLE_OUTPUT", &output).env_remove("oS");
        let mut owned = spawn_suspended(&mut cmd, true, true).unwrap().resume().unwrap();
        assert!(owned.child.wait().unwrap().success());
        let actual: serde_json::Value = serde_json::from_slice(&std::fs::read(output).unwrap()).unwrap();
        assert_eq!(actual["value"], value);
        assert!(actual["removed"].is_null());
        assert_eq!(actual["inherited"].as_str(), std::env::var("SystemRoot").ok().as_deref());
        assert_eq!(std::fs::canonicalize(actual["directory"].as_str().unwrap()).unwrap(),
            std::fs::canonicalize(dir.path()).unwrap());
    }

    #[test]
    fn new_console_stays_suspended_until_resume_and_can_be_discarded() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let mut cmd = Command::new("powershell.exe");
        cmd.args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command",
            "[IO.File]::WriteAllText($env:KRINO_CONSOLE_MARKER, 'started')"])
            .env("KRINO_CONSOLE_MARKER", &marker);
        let mut suspended = spawn_suspended(&mut cmd, true, true).unwrap();
        assert!(suspended.child.try_wait().unwrap().is_none());
        assert!(!marker.exists());
        let mut owned = suspended.resume().unwrap();
        let status = owned.child.wait().unwrap();
        assert!(status.success());
        assert_eq!(owned.child.try_wait().unwrap(), Some(status));
        assert_eq!(owned.child.wait().unwrap(), status);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "started");
        std::fs::remove_file(&marker).unwrap();

        lifecycle_child(&mut cmd).abandon();
        assert!(!marker.exists());
        let mut suspended = lifecycle_child(&mut cmd);
        suspended.job.terminate();
        assert_eq!(suspended.child.wait().unwrap().code(), Some(1));
        assert!(!marker.exists());
        let mut suspended = lifecycle_child(&mut cmd);
        suspended.child.kill().unwrap();
        assert_eq!(suspended.child.wait().unwrap().code(), Some(1));
        assert!(!marker.exists());
    }

    #[test]
    fn new_console_batch_scripts_forward_arguments() {
        let dir = tempfile::Builder::new().prefix("krino batch ").tempdir().unwrap();
        let output = dir.path().join("arguments.json");
        let args = [
            "--exact", "runner::process::tests::batch_console_child", "--nocapture",
            "--skip", "space value", "--skip", r#"a" & echo injected & "b"#,
            "--skip", r"trailing space \", "--skip", "%OS%",
            "--skip", "!OS!^&|<>", "--skip", "caf\u{e9}\u{1f600}",
        ];
        for extension in ["cmd", "bat"] {
            let script = dir.path().join(format!("terminal helper.{extension}"));
            std::fs::write(&script, "@echo off\r\n\"%KRINO_CONSOLE_TEST_EXE%\" %*\r\nexit /b %errorlevel%\r\n").unwrap();
            let mut cmd = Command::new(&script);
            cmd.args(args).env("KRINO_CONSOLE_TEST_EXE", std::env::current_exe().unwrap())
                .env("KRINO_CONSOLE_ARGUMENTS", &output);
            let mut owned = spawn_suspended(&mut cmd, true, true).unwrap().resume().unwrap();
            assert!(owned.child.wait().unwrap().success(), "{extension} helper failed");
            let actual: Vec<String> = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
            assert_eq!(actual, args, "{extension} changed arguments");
            std::fs::remove_file(&output).unwrap();
        }
    }

    #[test]
    fn batch_console_child() {
        if let Some(output) = std::env::var_os("KRINO_CONSOLE_ARGUMENTS") {
            let args: Vec<_> = std::env::args().skip(1).collect();
            std::fs::write(output, serde_json::to_vec(&args).unwrap()).unwrap();
        }
    }
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use std::process::Stdio;

    #[test]
    fn pdeathsig_parent() {
        if std::env::var_os("KRINO_TEST_PDEATHSIG").is_none() {
            return;
        }
        let dir = std::env::var_os("KRINO_TEST_PDEATHSIG_DIR").unwrap();
        let pid_file = std::path::PathBuf::from(dir).join("sleeper.pid");
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &format!("echo $$ > {}; sleep 30", pid_file.display())]);
        let _suspended = spawn_suspended(&mut cmd, false, true).unwrap();
        // Stay alive until the sleeper has recorded its pid: exiting at once can kill it
        // (that is the point of the test) before it has written the file.
        // Poll the content, not just existence: `> file` creates the
        // file empty and the reader can otherwise catch it before
        // `echo` writes the pid (flaky under a loaded full suite).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let ready = std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .is_some();
            if ready {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "sleeper never wrote its pid");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Return without waiting: exiting this process must kill the sleeper.
    }

    #[test]
    fn suspended_child_stays_stopped_until_resume_and_can_be_discarded() {
        // Unix mirror of the Windows suspension test: a held launch must
        // not run a single instruction before activation releases it.
        // (This failed before the pre_exec SIGSTOP: the child execed at
        // once, so a held run consumed a script turn and sent MCP traffic.)
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("started");
        let mut cmd = suspended_command("sh");
        cmd.args(["-c", "echo started > \"$KRINO_MARKER\""]).env("KRINO_MARKER", &marker);
        let mut suspended = spawn_suspended(&mut cmd, false, true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(suspended.child.try_wait().unwrap().is_none());
        assert!(!marker.exists(), "suspended child must not run before resume");
        let mut owned = suspended.resume().unwrap();
        assert!(owned.child.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "started\n");
        std::fs::remove_file(&marker).unwrap();
        spawn_suspended(&mut cmd, false, true).unwrap().abandon();
        assert!(!marker.exists(), "abandoned child must never run");
    }

    #[test]
    fn kill_on_close_dies_with_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "runner::process::tests::pdeathsig_parent", "--nocapture"])
            .env("KRINO_TEST_PDEATHSIG", "1")
            .env("KRINO_TEST_PDEATHSIG_DIR", dir.path())
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null())
            .output()
            .unwrap();
        assert!(output.status.success(), "pdeathsig parent failed: {}", String::from_utf8_lossy(&output.stderr));
        let pid: i32 = std::fs::read_to_string(dir.path().join("sleeper.pid")).unwrap().trim().parse().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "sleeper {pid} survived its parent's death");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }
}
