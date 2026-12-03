//! The script host's commands (`temzdf/process`), run natively on the
//! server's side of the guest as its file access is ([`crate::native_fs`],
//! whose [`crate::native_fs::Workers`] start them): finding a command as
//! Vim's `exepath()` does, and running one to its end with its output
//! collected. No shell. Commands still running when the host stops are
//! killed ([`Children::kill_all`]). Never panics: it runs inside the server.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use temzdf_protocol::script_fs::{Exit, FsError, FsErrorKind, FsResult, RunSpec};

/// The most a command may write to each of its stdout and stderr: as a
/// file read at once ([`crate::native_fs::READ_LIMIT`]).
pub const OUTPUT_LIMIT: u64 = crate::native_fs::READ_LIMIT;

/// The commands running, by operation id, to kill.
#[derive(Default)]
pub struct Children {
    running: Mutex<HashMap<u64, Arc<Proc>>>,
    /// Set by [`Children::kill_all`]: nothing starts after it.
    closed: AtomicBool,
    /// Held (shared) by each command being started until it is kept, which
    /// [`Children::kill_all`] waits for: one started meanwhile is killed,
    /// not left behind (on Windows, suspended for ever) when the server
    /// ends at once.
    starting: RwLock<()>,
}

impl Children {
    /// Kill the command operation `id` runs, if it does (with its
    /// descendants unless it was started with `kill_tree` false).
    pub fn kill(&self, id: u64) {
        let proc = self.running.lock().ok().and_then(|r| r.get(&id).cloned());
        if let Some(proc) = proc {
            proc.stop();
        }
    }

    /// Kill every command running, and any started later (the host stops).
    pub fn kill_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        drop(self.starting.write());
        let all: Vec<_> = self.running.lock().map(|r| r.values().cloned().collect()).unwrap_or_default();
        for proc in all {
            proc.stop();
        }
    }

    /// Keep `proc` as operation `id`'s; false (and killed) once closed.
    fn add(&self, id: u64, proc: &Arc<Proc>) -> bool {
        if let Ok(mut running) = self.running.lock()
            && !self.closed.load(Ordering::SeqCst)
        {
            running.insert(id, proc.clone());
            return true;
        }
        proc.stop();
        false
    }

    fn remove(&self, id: u64) {
        if let Ok(mut running) = self.running.lock() {
            running.remove(&id);
        }
    }
}

/// A command started, until its output was waited for: what stopping it
/// kills, and its end. Stopping and reaping take the same lock, so that a
/// process group is never signalled once its number may be someone else's.
struct Proc {
    state: Mutex<State>,
    /// When someone first asked it to stop (a timeout, its output too
    /// large, a kill): its output is waited for `wait_delay` from then.
    stopped: Mutex<Option<Instant>>,
}

struct State {
    child: Child,
    /// It ended (on Unix with `Tree::Group`, not reaped yet: its process
    /// group's number stays its own).
    exited: bool,
    /// Its status taken ([`Proc::reap`]): nothing left to stop.
    reaped: bool,
    tree: Tree,
}

/// What stopping a command kills.
enum Tree {
    /// The command only (`kill_tree` false, or no Job object).
    Child,
    /// Its process group (`process_group(0)`: the group's number is its
    /// pid), which its descendants are in unless they left it.
    #[cfg(unix)]
    Group,
    /// The Job object it was put in suspended, which its descendants are
    /// in unless they broke away (closed when it is reaped).
    #[cfg(windows)]
    Job(std::os::windows::io::OwnedHandle),
}

impl Proc {
    fn new(child: Child, tree: Tree) -> Arc<Self> {
        let state = State { child, exited: false, reaped: false, tree };
        Arc::new(Self { state: Mutex::new(state), stopped: Mutex::new(None) })
    }

    /// Kill it: its group or Job, even after it ended until it is reaped;
    /// the command alone only while it runs.
    fn stop(&self) {
        if let Ok(mut at) = self.stopped.lock() {
            at.get_or_insert_with(Instant::now);
        }
        let Ok(mut st) = self.state.lock() else { return };
        if st.reaped || (st.exited && matches!(st.tree, Tree::Child)) {
            return;
        }
        match &st.tree {
            Tree::Child => {}
            #[cfg(unix)]
            Tree::Group => {
                // Not reaped: the group's number is still the child's.
                let group = rustix::process::Pid::from_child(&st.child);
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
                return;
            }
            #[cfg(windows)]
            Tree::Job(job) => {
                if job::terminate(job) {
                    return;
                }
            }
        }
        let _ = st.child.kill();
    }

    /// Whether it ended, its status left to [`Proc::reap`]; an error when
    /// that cannot be told.
    fn exited(&self) -> std::io::Result<bool> {
        let mut st = self.state.lock().map_err(|_| std::io::Error::other("poisoned"))?;
        if st.exited {
            return Ok(true);
        }
        st.exited = match st.tree {
            // Looked at, not reaped (WNOWAIT): the group stays its own.
            #[cfg(unix)]
            Tree::Group => {
                use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
                let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
                waitid(WaitId::Pid(Pid::from_child(&st.child)), options)?.is_some()
            }
            _ => st.child.try_wait()?.is_some(),
        };
        Ok(st.exited)
    }

    fn stopped_at(&self) -> Option<Instant> {
        self.stopped.lock().ok().and_then(|at| *at)
    }

    /// Its status once it ended (waited for if not), nothing left to stop.
    fn reap(&self) -> Option<std::process::ExitStatus> {
        let mut st = self.state.lock().ok()?;
        let status = st.child.wait().ok();
        st.reaped = true;
        st.tree = Tree::Child;
        status
    }
}

/// Where command `name` is, as [`run`] finds it: the server's `PATH`.
pub fn exepath(name: &str) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok()?;
    exepath_in(name, std::env::var_os("PATH").as_deref(), std::env::var_os("PATHEXT").as_deref(), &cwd)
}

/// Where command `name` is with `path` as `PATH` (and on Windows `pathext`
/// as `PATHEXT`): a name with a directory in it is that file (relative ones
/// from `cwd`), any other the first in `path`'s directories; on Unix a
/// regular file someone may execute, on Windows one with an extension of
/// `pathext`'s (added when the name has none of them).
pub fn exepath_in(name: &str, path: Option<&OsStr>, pathext: Option<&OsStr>, cwd: &Path) -> Option<PathBuf> {
    if name.is_empty() {
        return None;
    }
    let exts = extensions(pathext);
    let found = |base: PathBuf| candidates(base, &exts).into_iter().find(|p| executable(p));
    let separated = name.contains('/') || (cfg!(windows) && (name.contains('\\') || name.contains(':')));
    if separated {
        return found(cwd.join(name));
    }
    std::env::split_paths(path?).find_map(|dir| found(cwd.join(dir).join(name)))
}

/// `PATHEXT`'s extensions, lower case (Windows; none elsewhere).
fn extensions(pathext: Option<&OsStr>) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    let list = pathext.map_or_else(|| ".COM;.EXE;.BAT;.CMD".into(), |p| p.to_string_lossy().into_owned());
    list.split(';').filter(|e| !e.is_empty()).map(str::to_ascii_lowercase).collect()
}

/// The files `base` may be: itself on Unix; on Windows itself when it has
/// one of `exts`, else itself with each.
fn candidates(base: PathBuf, exts: &[String]) -> Vec<PathBuf> {
    if !cfg!(windows) {
        return vec![base];
    }
    let has = base
        .extension()
        .is_some_and(|e| exts.iter().any(|x| x.trim_start_matches('.') == e.to_string_lossy().to_ascii_lowercase()));
    if has {
        return vec![base];
    }
    exts.iter()
        .map(|e| {
            let mut s = OsString::from(base.as_os_str());
            s.push(e);
            PathBuf::from(s)
        })
        .collect()
}

#[cfg(unix)]
fn executable(p: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn executable(p: &Path) -> bool {
    std::fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn fail(kind: FsErrorKind, message: String) -> FsError {
    FsError { kind, message }
}

/// Run `spec` to its end as operation `id` (killed by `children`), its
/// output at most [`OUTPUT_LIMIT`] each.
pub fn run(id: u64, spec: &RunSpec, children: &Children) -> FsResult {
    run_with(id, spec, children, OUTPUT_LIMIT)
}

/// [`run`] with another output limit (tests).
pub fn run_with(id: u64, spec: &RunSpec, children: &Children, limit: u64) -> FsResult {
    let name = &spec.program;
    let cwd = match &spec.cwd {
        Some(d) if Path::new(d).is_absolute() => PathBuf::from(d),
        Some(d) => return Err(fail(FsErrorKind::NotAbsolute, format!("{d}: not an absolute path"))),
        None => std::env::current_dir().map_err(|e| fail(FsErrorKind::Other, format!("no working directory: {e}")))?,
    };
    // The command is looked for in the PATH it is given, if any.
    let given = |key: &str| {
        spec.env
            .iter()
            .rev()
            .find(|(k, _)| if cfg!(windows) { k.eq_ignore_ascii_case(key) } else { k == key })
            .map(|(_, v)| OsString::from(v))
    };
    let path = given("PATH").or_else(|| std::env::var_os("PATH"));
    let pathext = given("PATHEXT").or_else(|| std::env::var_os("PATHEXT"));
    let Some(program) = exepath_in(name, path.as_deref(), pathext.as_deref(), &cwd) else {
        return Err(fail(FsErrorKind::NotFound, format!("{name}: command not found")));
    };
    let mut cmd = Command::new(&program);
    cmd.args(&spec.args)
        .current_dir(&cwd)
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .stdin(if spec.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    if spec.kill_tree {
        // A process group of its own, its descendants in it.
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    }
    #[cfg(unix)]
    if cfg!(target_os = "macos") {
        // Its standard streams and nothing else (`close_inherited`).
        let end = fd_table_end();
        // SAFETY: `close_inherited` makes only async-signal-safe calls,
        // in the child between fork and exec as it asks.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut cmd, move || {
                close_inherited(3, end);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // The server has no console: without this, each console program
        // would open a window of its own. Suspended to be put in its Job
        // object before it can start anything.
        let suspended = if spec.kill_tree { job::CREATE_SUSPENDED } else { 0 };
        cmd.creation_flags(job::CREATE_NO_WINDOW | suspended);
    }
    let spawned = |e: std::io::Error| {
        let kind = match e.kind() {
            std::io::ErrorKind::NotFound => FsErrorKind::NotFound,
            std::io::ErrorKind::PermissionDenied => FsErrorKind::PermissionDenied,
            _ => FsErrorKind::Other,
        };
        fail(kind, format!("{name}: {e}"))
    };
    // Until it is kept (or killed): see `Children::starting`.
    let starting = children.starting.read();
    let mut child = cmd.spawn().map_err(spawned)?;
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    #[cfg(unix)]
    let tree = if spec.kill_tree { Tree::Group } else { Tree::Child };
    #[cfg(windows)]
    let tree = if spec.kill_tree {
        match job::contain(&child) {
            Ok(Some(job)) => Tree::Job(job),
            Ok(None) => Tree::Child,
            Err(e) => {
                // Left suspended it would never end.
                let _ = child.kill();
                let _ = child.wait();
                return Err(fail(FsErrorKind::Other, format!("{name}: could not be started: {e}")));
            }
        }
    } else {
        Tree::Child
    };
    #[cfg(not(any(unix, windows)))]
    let tree = Tree::Child;
    let proc = Proc::new(child, tree);
    if !children.add(id, &proc) {
        proc.reap();
        return Err(fail(FsErrorKind::Other, format!("{name}: the script host stopped")));
    }
    drop(starting);
    if let (Some(mut pipe), Some(input)) = (stdin, spec.stdin.clone()) {
        // A command that stops reading early closes the pipe: not an error.
        let _ = std::thread::Builder::new().name("temzdf-process-stdin".into()).spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let deadline = spec.timeout_ms.map(|ms| Instant::now() + Duration::from_millis(ms));
    let too_large = Arc::new(AtomicBool::new(false));
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        let output = Arc::new(Output::default());
        let (proc, too_large, into) = (proc.clone(), too_large.clone(), output.clone());
        let read = move || {
            if let Some(pipe) = pipe {
                let mut pipe = pipe.take(limit + 1);
                let mut chunk = vec![0; 64 * 1024];
                loop {
                    let n = match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => n,
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    if let Ok(mut buf) = into.buf.lock() {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.len() as u64 > limit {
                            buf.truncate(limit as usize);
                            too_large.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                }
            }
            if too_large.load(Ordering::SeqCst) {
                proc.stop();
            }
            into.done.store(true, Ordering::SeqCst);
        };
        // No thread: no output.
        if std::thread::Builder::new().name("temzdf-process-output".into()).spawn(read).is_err() {
            output.done.store(true, Ordering::SeqCst);
        }
        output
    };
    let out = reader(stdout.map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = reader(stderr.map(|p| Box::new(p) as Box<dyn Read + Send>));
    let waited = wait(&proc, &[&out, &err], deadline, spec.wait_delay_ms.map(Duration::from_millis));
    let status = if waited.ended { proc.reap() } else { None };
    // Kept until here: a kill meanwhile still reaches its descendants.
    children.remove(id);
    let (stdout, stderr) = (out.take(), err.take());
    if too_large.load(Ordering::SeqCst) {
        return Err(fail(FsErrorKind::TooLarge, format!("{name}: wrote more than {} bytes", limit)));
    }
    if waited.timed_out {
        let ms = spec.timeout_ms.unwrap_or_default();
        return Err(fail(FsErrorKind::TimedOut, format!("{name}: still running after {ms} ms")));
    }
    let status = status.ok_or_else(|| fail(FsErrorKind::Other, format!("{name}: its end could not be told")))?;
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None;
    Ok(temzdf_protocol::script_fs::FsReply::Exited(Exit {
        code: status.code(),
        signal,
        stdout,
        stderr,
        incomplete: waited.incomplete,
    }))
}

/// What a command's stdout or stderr gave, as a thread reads it.
#[derive(Default)]
struct Output {
    buf: Mutex<Vec<u8>>,
    /// Read to its end (or past the limit): nothing more comes.
    done: AtomicBool,
}

impl Output {
    fn done(&self) -> bool {
        self.done.load(Ordering::SeqCst)
    }

    /// What was read so far (all of it once done).
    fn take(&self) -> Vec<u8> {
        self.buf.lock().map(|mut b| std::mem::take(&mut *b)).unwrap_or_default()
    }
}

/// How waiting for a command went.
struct Waited {
    /// It ended (false if that could not be told).
    ended: bool,
    /// Its deadline passed before its output was read (it was stopped).
    timed_out: bool,
    /// Its output was given up `wait_delay` after it ended or was stopped.
    incomplete: bool,
}

/// Wait for `proc` to end and `outputs` to be read to their end, as Go's
/// `cmd.Wait` does: past `deadline` (its output waited for too) it is
/// stopped; with a `wait_delay`, its output is given up that long after it
/// ended or was stopped (it is stopped if it still runs; what it left
/// running after ending normally is not). Polled, the lock taken only for
/// a moment, so that [`Children::kill`] can take it meanwhile.
fn wait(proc: &Proc, outputs: &[&Output], deadline: Option<Instant>, wait_delay: Option<Duration>) -> Waited {
    let mut pause = Duration::from_millis(1);
    let mut timed_out = false;
    let mut ended_at = None;
    loop {
        if ended_at.is_none() {
            match proc.exited() {
                Ok(true) => ended_at = Some(Instant::now()),
                Ok(false) => {}
                Err(_) => return Waited { ended: false, timed_out, incomplete: false },
            }
        }
        let read = outputs.iter().all(|o| o.done());
        if ended_at.is_some() && read {
            return Waited { ended: true, timed_out, incomplete: false };
        }
        let now = Instant::now();
        if !timed_out && deadline.is_some_and(|d| now >= d) {
            timed_out = true;
            proc.stop();
        }
        let since = match (ended_at, proc.stopped_at()) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        };
        if let Some(delay) = wait_delay
            && since.is_some_and(|t| now >= t + delay)
        {
            if ended_at.is_none() {
                // Stopped, yet running: stopped again, waited for.
                proc.stop();
                let ended = until_exited(proc);
                return Waited { ended, timed_out, incomplete: !outputs.iter().all(|o| o.done()) };
            }
            return Waited { ended: true, timed_out, incomplete: !read };
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Wait for `proc` to end: false if that cannot be told.
fn until_exited(proc: &Proc) -> bool {
    let mut pause = Duration::from_millis(1);
    loop {
        match proc.exited() {
            Ok(true) => return true,
            Ok(false) => {}
            Err(_) => return false,
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Windows' Job objects: a command started suspended is put in one of its
/// own before it runs, so that stopping it ends what it started too.
#[cfg(windows)]
mod job {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::process::Child;

    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_BREAKAWAY_OK,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    pub use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

    /// Put `child`, started suspended, in a Job object of its own and
    /// resume it: the Job, or none when it could not be put in one (where
    /// Job objects may not nest, say: then only it is killed). An error,
    /// with `child` still suspended, when it could not be resumed.
    ///
    /// Its descendants may break away (`CREATE_BREAKAWAY_FROM_JOB`), and
    /// closing the Job kills nothing: what a command left running after it
    /// ended normally goes on. Until it is resumed, though, closing the Job
    /// kills it: a server ending meanwhile (its handles closed with it)
    /// does not leave it suspended for ever, holding what it inherited.
    pub fn contain(child: &Child) -> std::io::Result<Option<OwnedHandle>> {
        let job = create();
        let job = job.filter(|job| {
            // SAFETY: both handles are valid and open for the call.
            unsafe { AssignProcessToJobObject(job.as_raw_handle(), child.as_raw_handle()) != 0 }
        });
        resume(child.id())?;
        let Some(job) = job else { return Ok(None) };
        if limit(&job, JOB_OBJECT_LIMIT_BREAKAWAY_OK) {
            return Ok(Some(job));
        }
        // Still killing on close: left open (a handle lost), as closing it
        // would end what the command leaves running after it.
        std::mem::forget(job);
        Ok(None)
    }

    /// A new Job object whose processes may break away and are killed when
    /// it is closed, if it can be made.
    fn create() -> Option<OwnedHandle> {
        // SAFETY: no security attributes, no name; the handle returned,
        // when not null, is ours to own.
        let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a valid handle nothing else owns.
        let job = unsafe { OwnedHandle::from_raw_handle(raw) };
        limit(&job, JOB_OBJECT_LIMIT_BREAKAWAY_OK | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE).then_some(job)
    }

    /// Set `job`'s limits to `flags`: whether it could be.
    fn limit(job: &OwnedHandle, flags: JOB_OBJECT_LIMIT) -> bool {
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = flags;
        // SAFETY: `info` is the structure this class takes, its size given,
        // alive for the call; `job` a valid Job object handle.
        unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            ) != 0
        }
    }

    /// Resume the thread of process `pid` (started suspended, it has one).
    fn resume(pid: u32) -> std::io::Result<()> {
        // SAFETY: a snapshot of every thread; closed below.
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE {
            return Err(std::io::Error::last_os_error());
        }
        let mut resumed = 0;
        let mut e = THREADENTRY32 { dwSize: size_of::<THREADENTRY32>() as u32, ..Default::default() };
        // SAFETY: `snap` is a valid snapshot and `e` an entry with its size
        // set, as the calls require.
        let mut more = unsafe { Thread32First(snap, &mut e) } != 0;
        while more {
            if e.th32OwnerProcessID == pid {
                // SAFETY: on success the handle is ours, closed below.
                let thread = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID) };
                if !thread.is_null() {
                    // ResumeThread answers the suspend count it had: the
                    // thread runs once that was 1 (or 0); more, and it is
                    // still suspended (u32::MAX: it failed).
                    // SAFETY: a valid thread handle, closed once.
                    unsafe {
                        loop {
                            match ResumeThread(thread) {
                                u32::MAX => break,
                                0 | 1 => {
                                    resumed += 1;
                                    break;
                                }
                                _ => {}
                            }
                        }
                        CloseHandle(thread);
                    }
                }
            }
            // SAFETY: as above.
            more = unsafe { Thread32Next(snap, &mut e) } != 0;
        }
        // SAFETY: the snapshot's handle, closed once.
        unsafe { CloseHandle(snap) };
        if resumed == 0 {
            return Err(std::io::Error::other(format!("no thread of process {pid} to resume")));
        }
        Ok(())
    }

    /// End every process in `job`: whether it could be.
    pub fn terminate(job: &OwnedHandle) -> bool {
        // SAFETY: a valid Job object handle.
        unsafe { TerminateJobObject(job.as_raw_handle(), 1) != 0 }
    }
}

/// Where descriptors end (`getdtablesize`), for [`close_inherited`]:
/// taken in the parent, so the child has nothing to ask but `fcntl`.
#[cfg(unix)]
fn fd_table_end() -> libc::c_int {
    // SAFETY: no arguments, nothing shared.
    unsafe { libc::getdtablesize() }
}

/// In a child between fork and exec: close each descriptor from `first`
/// up to `end` that exec would pass on (not close-on-exec), so it starts
/// with only those it is given. For macOS, which has no `pipe2`,
/// `SOCK_CLOEXEC` or `accept4`: a pipe or socket is made, then marked
/// close-on-exec (by std too), and a command another thread starts in
/// between gets it; holding another command's pipe, it keeps that one's
/// output from ending (Rust #95584), and descriptors libraries leave
/// unmarked go along too. Linux and the BSDs mark them as they are made,
/// so they keep `posix_spawn`, which `pre_exec` gives up. Those marked
/// are left for exec to close, std's own that tells a failed exec among
/// them. Only async-signal-safe calls (`fcntl`, `close`), as in
/// `temzdf-webview`'s browser.
///
/// # Safety
///
/// Only in `pre_exec`: it closes descriptors other code owns.
#[cfg(unix)]
unsafe fn close_inherited(first: libc::c_int, end: libc::c_int) {
    for fd in first..end {
        // SAFETY: plain calls on a number, whether open or not; the caller
        // is about to exec.
        unsafe {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
                libc::close(fd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use temzdf_protocol::script_fs::FsReply;

    fn exited(r: FsResult) -> Exit {
        match r {
            Ok(FsReply::Exited(e)) => e,
            other => panic!("not an exit: {other:?}"),
        }
    }

    /// A directory of its own for a test, removed after it.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("temzdf-native-process-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(&d).unwrap();
            Self(d)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn kind(r: FsResult) -> FsErrorKind {
        r.expect_err("an error").kind
    }

    #[cfg(unix)]
    fn sh(script: &str) -> RunSpec {
        RunSpec { program: "sh".into(), args: vec!["-c".into(), script.into()], ..RunSpec::default() }
    }

    /// A descriptor not close-on-exec (a file's, so that the commands
    /// other tests start meanwhile are not held up by it).
    #[cfg(unix)]
    fn unmarked_fd() -> std::os::fd::OwnedFd {
        use std::os::fd::{AsRawFd, FromRawFd};
        let null = std::fs::File::open("/dev/null").unwrap();
        // SAFETY: a plain call on a descriptor we own.
        let fd = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 100) };
        assert!(fd >= 0, "{}", std::io::Error::last_os_error());
        // SAFETY: the copy just made, nobody else's.
        unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn closing_what_a_child_inherits_leaves_its_standard_streams_and_std_s_own() {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let leaked = unmarked_fd();
        let n = leaked.as_raw_fd();
        let command = |closing: bool| {
            let mut c = Command::new("sh");
            c.args(["-c", &format!("echo out; echo err >&2; test -e /dev/fd/{n} && echo leaked")]);
            if closing {
                let end = fd_table_end();
                // SAFETY: as in `run`.
                unsafe {
                    c.pre_exec(move || {
                        close_inherited(3, end);
                        Ok(())
                    });
                }
            }
            c.stdin(Stdio::null()).output().unwrap()
        };
        let out = |o: &std::process::Output| {
            (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned())
        };
        assert_eq!(out(&command(false)), ("out\nleaked\n".into(), "err\n".into()), "it would get it otherwise");
        assert_eq!(out(&command(true)), ("out\n".into(), "err\n".into()));
        // A failed exec is still told (through std's pipe, left open).
        let dir = Scratch::new("cloexec");
        let file = dir.path().join("not-executable");
        std::fs::write(&file, "").unwrap();
        let end = fd_table_end();
        let mut c = Command::new(&file);
        // SAFETY: as in `run`.
        unsafe {
            c.pre_exec(move || {
                close_inherited(3, end);
                Ok(())
            });
        }
        let err = c.spawn().expect_err("cannot be run");
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{err}");
    }

    /// On macOS through `run` itself (elsewhere a descriptor not marked
    /// close-on-exec is passed on, as std does).
    #[cfg(target_os = "macos")]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn commands_start_with_only_their_standard_streams() {
        use std::os::fd::AsRawFd;
        let leaked = unmarked_fd();
        let e = exited(run(
            1,
            &sh(&format!("test -e /dev/fd/{} && echo leaked; echo done", leaked.as_raw_fd())),
            &Children::default(),
        ));
        assert_eq!(String::from_utf8_lossy(&e.stdout), "done\n");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn commands_are_found_where_they_may_be_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = Scratch::new("found");
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let file = |p: &Path, mode: u32| {
            std::fs::write(p, "").unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        file(&a.join("tool"), 0o644);
        file(&b.join("tool"), 0o755);
        file(&a.join("first"), 0o700);
        file(&b.join("first"), 0o755);
        let path = std::env::join_paths([&a, &b]).unwrap();
        let find = |name: &str| exepath_in(name, Some(&path), None, dir.path());
        assert_eq!(find("tool"), Some(b.join("tool")), "past the one nobody may execute");
        assert_eq!(find("first"), Some(a.join("first")), "the first directory's");
        assert_eq!(find("none"), None);
        assert_eq!(find(""), None);
        assert_eq!(find("b/tool"), Some(dir.path().join("b/tool")), "a directory in the name: from cwd");
        assert_eq!(find("a/tool"), None, "not executable");
        assert_eq!(find(&b.join("tool").display().to_string()), Some(b.join("tool")));
        assert_eq!(exepath_in("tool", None, None, dir.path()), None, "no PATH");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn commands_run_to_their_end_with_their_output() {
        let children = Children::default();
        let mut spec = sh("cat; echo err >&2; exit 3");
        spec.stdin = Some(b"in\n".to_vec());
        let e = exited(run(1, &spec, &children));
        assert_eq!((e.code, e.signal), (Some(3), None));
        assert_eq!((e.stdout.as_slice(), e.stderr.as_slice()), (&b"in\n"[..], &b"err\n"[..]));
        // No stdin: an empty one, not the server's.
        assert_eq!(exited(run(2, &sh("cat"), &children)).stdout, b"");
        // The environment and the directory given.
        let dir = Scratch::new("run");
        let real = std::fs::canonicalize(dir.path()).unwrap();
        let mut spec = sh("echo \"$K\"; pwd -P");
        spec.env = vec![("K".into(), "v".into())];
        spec.cwd = Some(real.display().to_string());
        assert_eq!(
            String::from_utf8(exited(run(3, &spec, &children)).stdout).unwrap(),
            format!("v\n{}\n", real.display())
        );
        spec.cwd = Some("relative".into());
        assert_eq!(kind(run(4, &spec, &children)), FsErrorKind::NotAbsolute);
        let missing = RunSpec { program: "temzdf-no-such-command".into(), ..RunSpec::default() };
        assert_eq!(kind(run(5, &missing, &children)), FsErrorKind::NotFound);
        assert!(children.running.lock().unwrap().is_empty(), "none left");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn commands_are_stopped_past_their_limits() {
        let children = Children::default();
        assert_eq!(kind(run_with(1, &sh("head -c 2000 /dev/zero"), &children, 1000)), FsErrorKind::TooLarge);
        assert_eq!(exited(run_with(2, &sh("head -c 1000 /dev/zero"), &children, 1000)).stdout.len(), 1000);
        let mut slow = sh("sleep 30");
        slow.timeout_ms = Some(50);
        let start = Instant::now();
        assert_eq!(kind(run(3, &slow, &children)), FsErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn commands_are_killed_one_or_all() {
        let children = Arc::new(Children::default());
        let started = |id: u64| {
            let c = children.clone();
            let t = std::thread::spawn(move || run(id, &sh("exec sleep 30"), &c));
            while !children.running.lock().unwrap().contains_key(&id) {
                std::thread::sleep(Duration::from_millis(5));
            }
            t
        };
        let one = started(1);
        children.kill(1);
        let e = exited(one.join().unwrap());
        assert_eq!((e.code, e.signal), (None, Some(9)), "killed");
        let (two, three) = (started(2), started(3));
        children.kill_all();
        for t in [two, three] {
            assert_eq!(exited(t.join().unwrap()).signal, Some(9));
        }
        let after = run(4, &sh("true"), &children);
        assert_eq!(kind(after), FsErrorKind::Other, "nothing starts after");
    }

    /// The processes a test left running, killed after it (passed or not),
    /// with their process group when it is not the tests'.
    #[cfg(unix)]
    #[derive(Default)]
    struct Leftovers(Mutex<Vec<i32>>);

    #[cfg(unix)]
    impl Leftovers {
        fn add(&self, pid: i32) -> i32 {
            self.0.lock().unwrap().push(pid);
            pid
        }
    }

    #[cfg(unix)]
    impl Drop for Leftovers {
        fn drop(&mut self) {
            for &pid in self.0.lock().unwrap().iter() {
                use rustix::process::{Pid, Signal, getpgid, getpgrp, kill_process, kill_process_group};
                if let Some(pid) = Pid::from_raw(pid) {
                    if let Ok(group) = getpgid(Some(pid))
                        && group != getpgrp()
                    {
                        let _ = kill_process_group(group, Signal::KILL);
                    }
                    let _ = kill_process(pid, Signal::KILL);
                }
            }
        }
    }

    /// The pid a command wrote to `file`, once it did.
    #[cfg(unix)]
    fn pid_in(file: &Path) -> i32 {
        let start = Instant::now();
        loop {
            if let Ok(s) = std::fs::read_to_string(file)
                && let Ok(pid) = s.trim().parse()
            {
                return pid;
            }
            assert!(start.elapsed() < Duration::from_secs(10), "no pid in {file:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(unix)]
    fn alive(pid: i32) -> bool {
        rustix::process::Pid::from_raw(pid).is_some_and(|p| rustix::process::test_kill_process(p).is_ok())
    }

    /// Whether process `pid` is gone within a few seconds (once killed, it
    /// is reaped by whoever it was left to).
    #[cfg(unix)]
    fn gone(pid: i32) -> bool {
        let start = Instant::now();
        while alive(pid) {
            if start.elapsed() > Duration::from_secs(5) {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// `spec` run as operation `id` on a thread, its result waited for at
    /// most `within` (a run that does not end fails the test, not hangs it).
    fn started(children: &Arc<Children>, id: u64, spec: RunSpec) -> impl FnOnce(Duration) -> FsResult + use<> {
        let (tx, rx) = std::sync::mpsc::channel();
        let c = children.clone();
        std::thread::spawn(move || {
            let _ = tx.send(run(id, &spec, &c));
        });
        move |within| rx.recv_timeout(within).expect("the run ended in time")
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn a_timeout_kills_the_descendants_too() {
        let (dir, left) = (Scratch::new("timeout-tree"), Leftovers::default());
        let file = dir.path().join("pid");
        let mut spec = sh(&format!("sleep 30 & echo $! > '{}'; exec sleep 30", file.display()));
        spec.timeout_ms = Some(200);
        let start = Instant::now();
        let result = started(&Arc::new(Children::default()), 1, spec);
        let grandchild = left.add(pid_in(&file));
        assert_eq!(kind(result(Duration::from_secs(10))), FsErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(1), "not waiting for its pipe: {:?}", start.elapsed());
        assert!(gone(grandchild), "the descendant killed");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn without_kill_tree_only_the_command_is_killed() {
        let (dir, left) = (Scratch::new("child-only"), Leftovers::default());
        let file = dir.path().join("pid");
        let mut spec = sh(&format!("sleep 30 & echo $! > '{}'; exec sleep 30", file.display()));
        (spec.kill_tree, spec.wait_delay_ms) = (false, Some(200));
        let children = Arc::new(Children::default());
        let result = started(&children, 1, spec);
        let grandchild = left.add(pid_in(&file));
        children.kill(1);
        let e = exited(result(Duration::from_secs(10)));
        assert_eq!(e.signal, Some(9), "the command killed");
        assert!(e.incomplete, "its output given up: the descendant holds it");
        assert!(alive(grandchild), "the descendant left alone");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn output_is_read_to_its_end_after_the_command_ends() {
        let e = exited(run(1, &sh("(sleep 1; echo late) &"), &Children::default()));
        assert_eq!((e.code, e.stdout.as_slice(), e.incomplete), (Some(0), &b"late\n"[..], false));
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn wait_delay_gives_output_up_and_kills_nothing() {
        let (dir, left) = (Scratch::new("wait-delay"), Leftovers::default());
        let file = dir.path().join("pid");
        let mut spec = sh(&format!("echo early; (sleep 5; echo late) & echo $! > '{}'", file.display()));
        spec.wait_delay_ms = Some(100);
        let start = Instant::now();
        let e = exited(run(1, &spec, &Children::default()));
        let descendant = left.add(pid_in(&file));
        assert!(start.elapsed() < Duration::from_secs(2), "{:?}", start.elapsed());
        assert_eq!((e.code, e.stdout.as_slice(), e.incomplete), (Some(0), &b"early\n"[..], true));
        assert!(alive(descendant), "left running after a normal end: not killed");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn a_kill_after_the_command_ended_kills_its_descendants() {
        let (dir, left) = (Scratch::new("kill-after"), Leftovers::default());
        let file = dir.path().join("pid");
        let spec = sh(&format!("(sleep 30; echo late) & echo $! > '{}'", file.display()));
        let children = Arc::new(Children::default());
        let result = started(&children, 1, spec);
        let descendant = left.add(pid_in(&file));
        let ended = || {
            let proc = children.running.lock().unwrap().get(&1).cloned();
            proc.is_some_and(|p| p.state.lock().unwrap().exited)
        };
        let start = Instant::now();
        while !ended() {
            assert!(start.elapsed() < Duration::from_secs(10), "the command did not end");
            std::thread::sleep(Duration::from_millis(5));
        }
        children.kill(1);
        let e = exited(result(Duration::from_secs(10)));
        assert_eq!((e.code, e.stdout.as_slice(), e.incomplete), (Some(0), &b""[..], false));
        assert!(gone(descendant), "the descendant killed");
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot run commands")]
    fn a_timeout_counts_the_time_output_is_waited_for() {
        let (dir, left) = (Scratch::new("timeout-output"), Leftovers::default());
        let file = dir.path().join("pid");
        let mut spec = sh(&format!("(sleep 30; echo late) & echo $! > '{}'", file.display()));
        spec.timeout_ms = Some(300);
        let start = Instant::now();
        let result = started(&Arc::new(Children::default()), 1, spec);
        let descendant = left.add(pid_in(&file));
        assert_eq!(kind(result(Duration::from_secs(10))), FsErrorKind::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        assert!(gone(descendant), "the descendant killed");
    }

    #[cfg(windows)]
    #[test]
    fn commands_are_found_with_pathext_and_run() {
        let dir = Scratch::new("pathext");
        std::fs::write(dir.path().join("tool.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(dir.path().join("tool.txt"), "").unwrap();
        let path = dir.path().as_os_str();
        let exts = OsStr::new(".EXE;.CMD");
        let find = |name: &str| exepath_in(name, Some(path), Some(exts), dir.path());
        assert_eq!(find("tool"), Some(dir.path().join("tool.cmd")), "the extension added");
        assert_eq!(find("TOOL.CMD"), Some(dir.path().join("TOOL.CMD")), "one it has");
        assert_eq!(find("tool.txt"), None, "not one of PATHEXT's");
        let found = exepath("cmd").expect("cmd.exe on PATH");
        assert!(found.to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"), "{found:?}");
        let children = Children::default();
        let spec =
            RunSpec { program: "cmd".into(), args: vec!["/C".into(), "echo hi& exit 3".into()], ..RunSpec::default() };
        let e = exited(run(1, &spec, &children));
        assert_eq!((e.code, String::from_utf8_lossy(&e.stdout).trim()), (Some(3), "hi"));
    }

    /// Windows' processes by id, for the tests: found by their parent,
    /// waited for, ended.
    #[cfg(windows)]
    mod win {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};

        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
        };
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
        };

        /// The ids of the processes `parent` started that run `exe`.
        pub fn children(parent: u32, exe: &str) -> Vec<u32> {
            let mut found = Vec::new();
            // SAFETY: a snapshot of every process; closed below.
            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
            assert!(snap != INVALID_HANDLE_VALUE, "{}", std::io::Error::last_os_error());
            let mut e = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            // SAFETY: `snap` is a valid snapshot and `e` an entry with its
            // size set, as the calls require.
            let mut more = unsafe { Process32FirstW(snap, &mut e) } != 0;
            while more {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let name = String::from_utf16_lossy(&e.szExeFile[..len]);
                if e.th32ParentProcessID == parent && name.eq_ignore_ascii_case(exe) {
                    found.push(e.th32ProcessID);
                }
                // SAFETY: as above.
                more = unsafe { Process32NextW(snap, &mut e) } != 0;
            }
            // SAFETY: the snapshot's handle, closed once.
            unsafe { CloseHandle(snap) };
            found
        }

        /// A process by its id, ended when dropped (a test's leftovers).
        pub struct Process(OwnedHandle);

        impl Process {
            pub fn open(pid: u32) -> Self {
                // SAFETY: on success the handle is ours to own.
                let h = unsafe { OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, 0, pid) };
                assert!(!h.is_null(), "process {pid}: {}", std::io::Error::last_os_error());
                // SAFETY: a valid handle nothing else owns.
                Self(unsafe { OwnedHandle::from_raw_handle(h) })
            }

            /// Whether it ends within `ms` milliseconds.
            pub fn ends(&self, ms: u32) -> bool {
                // SAFETY: a valid process handle.
                unsafe { WaitForSingleObject(self.0.as_raw_handle(), ms) == WAIT_OBJECT_0 }
            }
        }

        impl Drop for Process {
            fn drop(&mut self) {
                // SAFETY: a valid process handle; ending one that ended
                // already only fails.
                unsafe { TerminateProcess(self.0.as_raw_handle(), 1) };
            }
        }
    }

    /// The id of the command operation `id` runs, once it does.
    #[cfg(windows)]
    fn command_pid(children: &Children, id: u64) -> u32 {
        let start = Instant::now();
        loop {
            if let Some(proc) = children.running.lock().unwrap().get(&id) {
                return proc.state.lock().unwrap().child.id();
            }
            assert!(start.elapsed() < Duration::from_secs(10), "operation {id} did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_kill_ends_the_descendants_too() {
        let script = "start /b ping -n 30 127.0.0.1 >nul & ping -n 30 127.0.0.1 >nul";
        let spec = RunSpec { program: "cmd".into(), args: vec!["/C".into(), script.into()], ..RunSpec::default() };
        let children = Arc::new(Children::default());
        let result = started(&children, 1, spec);
        let cmd = command_pid(&children, 1);
        let start = Instant::now();
        let pings = loop {
            let found = win::children(cmd, "ping.exe");
            if found.len() == 2 {
                break found.into_iter().map(win::Process::open).collect::<Vec<_>>();
            }
            assert!(start.elapsed() < Duration::from_secs(10), "pings started: {found:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        children.kill(1);
        let e = exited(result(Duration::from_secs(10)));
        assert_eq!(e.code, Some(1), "ended by its Job object");
        for p in &pings {
            assert!(p.ends(5000), "the descendant ended too");
        }
    }

    #[cfg(windows)]
    #[test]
    fn wait_delay_gives_output_up_and_ends_nothing() {
        let script = "echo early& start /b ping -n 30 127.0.0.1";
        let mut spec = RunSpec { program: "cmd".into(), args: vec!["/C".into(), script.into()], ..RunSpec::default() };
        spec.wait_delay_ms = Some(500);
        let children = Arc::new(Children::default());
        let start = Instant::now();
        let result = started(&children, 1, spec);
        let cmd = command_pid(&children, 1);
        let e = exited(result(Duration::from_secs(10)));
        let pings: Vec<_> = win::children(cmd, "ping.exe").into_iter().map(win::Process::open).collect();
        assert!(start.elapsed() < Duration::from_secs(10), "{:?}", start.elapsed());
        assert_eq!(e.code, Some(0));
        assert!(e.incomplete, "the descendant holds its output");
        assert!(String::from_utf8_lossy(&e.stdout).starts_with("early"), "{:?}", String::from_utf8_lossy(&e.stdout));
        assert_eq!(pings.len(), 1, "the descendant");
        assert!(!pings[0].ends(0), "left running after a normal end: not ended");
    }
}
