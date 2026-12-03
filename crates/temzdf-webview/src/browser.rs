//! A headless Chromium of the user's, as a child process spoken to through
//! two pipes (`--remote-debugging-pipe`: it reads commands on its fd 3 and
//! writes on its fd 4), so no port is opened that other local users could
//! reach. Its profile is a temporary directory, removed when it ends; its
//! sandbox stays on. On Unix the pipes become fds 3 and 4 in `pre_exec`
//! (on macOS, with nothing else: `close_inherited`); on
//! Windows Chromium takes them as the C runtime's descriptors 3 and 4,
//! which a parent passes in `STARTUPINFOW.lpReserved2` (as libuv does for
//! Puppeteer and Playwright), so it is started with `CreateProcessW`,
//! inheriting only its pipes and the null device (an attribute's handle
//! list). Ending it never waits on its reading thread for long
//! (`Reader::stop`).

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::cdp::{self, Incoming};

/// Where the browser's messages go (on its reading thread).
pub type Sink = Arc<dyn Fn(Incoming) + std::marker::Send + Sync>;

/// A running browser.
pub struct Browser {
    conn: cdp::Conn<File>,
    proc: Proc,
    profile: PathBuf,
    reader: Option<Reader>,
}

impl cdp::Send for Browser {
    fn send(&self, session: Option<&str>, method: &str, params: Value) -> io::Result<u64> {
        self.conn.send(session, method, params)
    }
}

impl Browser {
    /// Start `exe` headless, its messages going to `sink`.
    pub fn launch(exe: &Path, sink: Sink) -> io::Result<Self> {
        let profile = new_profile()?;
        let (proc, commands, replies) = match spawn(exe, &args(&profile)) {
            Ok(started) => started,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(io::Error::new(e.kind(), format!("cannot start {}: {e}", exe.display())));
            }
        };
        // Made before its reader, so that if that cannot start, dropping it
        // closes the browser (killed, reaped) and removes the profile.
        let mut browser = Self { conn: cdp::Conn::new(commands), proc, profile, reader: None };
        browser.reader = Some(Reader::start(replies, sink)?);
        // Targets' URLs come as Target.targetInfoChanged.
        cdp::Send::send(&browser, None, "Target.setDiscoverTargets", json!({ "discover": true }))?;
        Ok(browser)
    }

    /// The child's process id.
    pub fn pid(&self) -> u32 {
        self.proc.pid()
    }
}

/// The thread reading the browser's messages, and whether they still go
/// anywhere.
struct Reader {
    thread: JoinHandle<()>,
    muted: Arc<AtomicBool>,
}

impl Reader {
    fn start(replies: impl io::Read + std::marker::Send + 'static, sink: Sink) -> io::Result<Self> {
        let muted = Arc::new(AtomicBool::new(false));
        let m = Arc::clone(&muted);
        let thread = std::thread::Builder::new().name("webview-cdp".into()).spawn(move || {
            cdp::read_loop(replies, |msg| {
                if !m.load(Ordering::Acquire) {
                    sink(msg);
                }
            })
        })?;
        Ok(Self { thread, muted })
    }

    /// Pass nothing on from now, then end the thread within `wait`: true
    /// if it ended. Its stream ends only once every copy of the pipe's
    /// writing end is closed, and a process started meanwhile by another
    /// thread may hold one (on Windows std's spawns inherit every
    /// inheritable handle, ours too while `spawn` runs). On Windows its
    /// read is cancelled; otherwise, or if that fails, the thread is let
    /// go at the deadline: muted, it reports nothing (not even the end,
    /// which would mark a later browser's pages gone), and it ends, with
    /// its pipe and buffer, when the last writing end closes.
    fn stop(self, wait: Duration) -> bool {
        self.muted.store(true, Ordering::Release);
        let deadline = Instant::now() + wait;
        loop {
            if self.thread.is_finished() {
                let _ = self.thread.join();
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            // Again each time: the thread may not have been in its read.
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                // SAFETY: the thread's handle, open while `self.thread` is.
                unsafe { windows_sys::Win32::System::IO::CancelSynchronousIo(self.thread.as_raw_handle()) };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// What Chromium is started with.
fn args(profile: &Path) -> Vec<String> {
    vec![
        "--headless".into(),
        "--remote-debugging-pipe".into(),
        format!("--user-data-dir={}", profile.display()),
        "--no-first-run".into(),
        "--no-default-browser-check".into(),
        // Headless Chromium on Linux draws with SwiftShader (on the CPU)
        // unless asked for the GPU: about 8 cores for a page that animates.
        // Without a GPU it draws without one by itself
        // (doc/design/webview.md, "The GPU").
        "--enable-gpu".into(),
        "--hide-scrollbars".into(),
        "--mute-audio".into(),
        "about:blank".into(),
    ]
}

/// A new directory for the browser's profile (private on Unix; on Windows
/// the user's temporary directory's ACL keeps others out). Those sessions
/// left behind go first.
fn new_profile() -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let base = std::env::temp_dir();
    remove_stale_profiles(&base, process_alive);
    loop {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("{PROFILE_PREFIX}{}-{n}", std::process::id()));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// The prefix of profiles' directory names: `temzdf-webview-<pid>-<n>`.
const PROFILE_PREFIX: &str = "temzdf-webview-";

/// The pid in a profile's directory name `temzdf-webview-<pid>-<n>`.
fn profile_pid(name: &str) -> Option<u32> {
    let (pid, n) = name.strip_prefix(PROFILE_PREFIX)?.split_once('-')?;
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (digits(pid) && digits(n)).then(|| pid.parse().ok()).flatten()
}

/// Remove the profiles in `dir` that sessions which ended without
/// cleaning up left behind (killed, crashed): those of a process that is
/// not `alive` any more (nor this one), owned by this user, whose browser
/// (the pid its `SingletonLock` names) is gone too. What cannot be removed
/// (in use, on Windows) stays.
fn remove_stale_profiles(dir: &Path, alive: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(profile_pid) else { continue };
        if pid == std::process::id() || alive(pid) {
            continue;
        }
        let path = entry.path();
        // Not followed: a link in the shared temporary directory is not ours.
        let Ok(meta) = path.symlink_metadata() else { continue };
        if !meta.is_dir() || !owned_by_us(&meta) {
            continue;
        }
        if browser_pid(&path).is_some_and(&alive) {
            continue;
        }
        let _ = std::fs::remove_dir_all(&path);
    }
}

#[cfg(unix)]
fn owned_by_us(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    meta.uid() == rustix::process::getuid().as_raw()
}

/// On Windows the user's temporary directory is the user's own.
#[cfg(not(unix))]
fn owned_by_us(_: &std::fs::Metadata) -> bool {
    true
}

/// The pid of the Chromium that has `profile` open, as its
/// `SingletonLock` names it (a link to `<host>-<pid>`; on Windows it is a
/// file, held open while in use: none).
fn browser_pid(profile: &Path) -> Option<u32> {
    let target = std::fs::read_link(profile.join("SingletonLock")).ok()?;
    target.to_str()?.rsplit_once('-')?.1.parse().ok()
}

/// Whether process `pid` exists (one of another user's counts).
#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Some(pid) = i32::try_from(pid).ok().and_then(rustix::process::Pid::from_raw) else { return false };
    !matches!(rustix::process::test_kill_process(pid), Err(rustix::io::Errno::SRCH))
}

/// Whether process `pid` exists and has not ended.
#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, GetLastError, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    // SAFETY: plain calls; the handle is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            // Refused: it exists (another user's, or protected).
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        let got = GetExitCodeProcess(handle, &mut code);
        CloseHandle(handle);
        got != 0 && code == STILL_ACTIVE as u32
    }
}

/// Start `exe` with `args`, its fd 3 reading what we write to the first
/// file and its fd 4 writing what we read from the second.
#[cfg(unix)]
fn spawn(exe: &Path, args: &[String]) -> io::Result<(Proc, File, File)> {
    use std::os::fd::{AsRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;
    let (cmd_read, cmd_write) = io::pipe()?;
    let (reply_read, reply_write) = io::pipe()?;
    let (from, to) = (cmd_read.as_raw_fd(), reply_write.as_raw_fd());
    let mut command = std::process::Command::new(exe);
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let end = fd_table_end();
    // SAFETY: only async-signal-safe calls (fcntl, dup2, close) between
    // fork and exec, on descriptors this process owns until `spawn`
    // returns. The copies first go above 4, so neither dup2 overwrites the
    // other's source; dup2's copies are not close-on-exec, the temporary
    // ones are (and so are left by `close_inherited`).
    unsafe {
        command.pre_exec(move || {
            let a = libc::fcntl(from, libc::F_DUPFD_CLOEXEC, 10);
            let b = libc::fcntl(to, libc::F_DUPFD_CLOEXEC, 10);
            if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            if cfg!(target_os = "macos") {
                close_inherited(5, end);
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    // Ours no longer: the child holds its copies.
    drop((cmd_read, reply_write));
    Ok((Proc(child), File::from(OwnedFd::from(cmd_write)), File::from(OwnedFd::from(reply_read))))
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
/// `temzdf-script`'s commands.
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

/// A pipe, its ends owned; `inherit_read`: which end a child gets (made
/// inheritable; the other never is).
#[cfg(windows)]
fn pipe(inherit_read: bool) -> io::Result<(std::os::windows::io::OwnedHandle, std::os::windows::io::OwnedHandle)> {
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: plain out-parameters and an attributes struct alive here.
    if unsafe { CreatePipe(&mut r, &mut w, &sa, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: CreatePipe made both handles; we own them from here.
    let (r, w) = unsafe { (OwnedHandle::from_raw_handle(r), OwnedHandle::from_raw_handle(w)) };
    // The parent's end is not inherited (by this child or any other).
    let ours = if inherit_read { &w } else { &r };
    // SAFETY: a handle we own.
    if unsafe { SetHandleInformation(ours.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((r, w))
}

/// Start `exe` with `args`, the pipes passed as the C runtime's
/// descriptors 3 and 4 (see the module's comment).
#[cfg(windows)]
fn spawn(exe: &Path, args: &[String]) -> io::Result<(Proc, File, File)> {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROCESS_INFORMATION,
        STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
    };

    /// An attribute list, deleted when dropped (its memory pointer-aligned).
    struct Attributes(Vec<usize>);
    impl Attributes {
        fn ptr(&mut self) -> *mut c_void {
            self.0.as_mut_ptr().cast()
        }
    }
    impl Drop for Attributes {
        fn drop(&mut self) {
            // SAFETY: initialised by InitializeProcThreadAttributeList
            // (an Attributes exists only then), deleted once.
            unsafe { DeleteProcThreadAttributeList(self.ptr()) };
        }
    }

    // Commands: we write, it reads on its descriptor 3. Replies: it writes
    // on 4, we read.
    let (cmd_read, cmd_write) = pipe(true)?;
    let (reply_read, reply_write) = pipe(false)?;
    // Its standard handles: the null device, inherited.
    let null = File::options().read(true).write(true).open("NUL")?;
    // SAFETY: a handle we own.
    if unsafe { SetHandleInformation(null.as_raw_handle(), HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // It inherits these three and nothing else: not what another thread's
    // spawn has made inheritable meanwhile (std's stdio pipes, say). Ours
    // are inheritable until this returns, so such a spawn, which inherits
    // every inheritable handle, may still take them: Reader::stop copes.
    // Declared before the list, which points at it, so dropped after.
    let inherited: [HANDLE; 3] = [cmd_read.as_raw_handle(), reply_write.as_raw_handle(), null.as_raw_handle()];
    let mut size = 0usize;
    // SAFETY: asks for the size only (failing with ERROR_INSUFFICIENT_BUFFER,
    // as documented); nothing is written but `size`.
    unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
    let mut buffer = vec![0usize; size.div_ceil(size_of::<usize>())];
    // SAFETY: `buffer` holds `size` bytes, pointer-aligned.
    if unsafe { InitializeProcThreadAttributeList(buffer.as_mut_ptr().cast(), 1, 0, &mut size) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut attributes = Attributes(buffer);
    // SAFETY: an initialised list; `inherited` outlives it (see above) and
    // holds open, inheritable handles, none null or a pseudo handle.
    if unsafe {
        UpdateProcThreadAttribute(
            attributes.ptr(),
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            inherited.as_ptr().cast(),
            size_of_val(&inherited),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    // The C runtime's inherited descriptors: their count, a flag byte each
    // (FOPEN | FPIPE for 3 and 4; 0, not open, for 0 to 2: those come from
    // the standard handles), then a handle each.
    const FOPEN_FPIPE: u8 = 0x01 | 0x08;
    let handles: [HANDLE; 5] = [
        INVALID_HANDLE_VALUE,
        INVALID_HANDLE_VALUE,
        INVALID_HANDLE_VALUE,
        cmd_read.as_raw_handle(),
        reply_write.as_raw_handle(),
    ];
    let mut reserved = Vec::new();
    reserved.extend_from_slice(&5u32.to_le_bytes());
    reserved.extend_from_slice(&[0, 0, 0, FOPEN_FPIPE, FOPEN_FPIPE]);
    for h in handles {
        reserved.extend_from_slice(&(h as usize).to_le_bytes());
    }
    let mut command_line: Vec<u16> = std::iter::once(quote(&exe.to_string_lossy()))
        .chain(args.iter().map(|a| quote(a)))
        .collect::<Vec<_>>()
        .join(" ")
        .encode_utf16()
        .chain([0])
        .collect();
    let app: Vec<u16> = exe.as_os_str().encode_wide().chain([0]).collect();
    let si = STARTUPINFOEXW {
        StartupInfo: STARTUPINFOW {
            cb: size_of::<STARTUPINFOEXW>() as u32,
            dwFlags: STARTF_USESTDHANDLES,
            cbReserved2: reserved.len() as u16,
            lpReserved2: reserved.as_mut_ptr(),
            hStdInput: null.as_raw_handle(),
            hStdOutput: null.as_raw_handle(),
            hStdError: null.as_raw_handle(),
            ..Default::default()
        },
        lpAttributeList: attributes.ptr(),
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: NUL-terminated wide strings, the attribute list and the
    // structs alive for the call; the inherited handles are ours and open.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW | EXTENDED_STARTUPINFO_PRESENT,
            std::ptr::null(),
            std::ptr::null(),
            &si.StartupInfo,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    drop(attributes);
    // SAFETY: CreateProcessW made both handles; we own them from here.
    let (process, _thread) =
        unsafe { (OwnedHandle::from_raw_handle(pi.hProcess), OwnedHandle::from_raw_handle(pi.hThread)) };
    // Ours no longer: the child holds its copies.
    drop((cmd_read, reply_write, null));
    Ok((Proc { process, pid: pi.dwProcessId }, File::from(cmd_write), File::from(reply_read)))
}

/// `arg` quoted for a Windows command line, as `CommandLineToArgvW` and the
/// C runtime split it again.
#[cfg_attr(not(windows), allow(dead_code))]
fn quote(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        return arg.to_owned();
    }
    let mut out = String::from("\"");
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // Backslashes before a quote are doubled, and it is escaped.
                out.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                out.push('"');
                backslashes = 0;
            }
            c => {
                out.extend(std::iter::repeat_n('\\', backslashes));
                out.push(c);
                backslashes = 0;
            }
        }
    }
    // Backslashes before the closing quote are doubled.
    out.extend(std::iter::repeat_n('\\', backslashes * 2));
    out.push('"');
    out
}

/// The browser's process.
#[cfg(unix)]
struct Proc(std::process::Child);

#[cfg(unix)]
impl Proc {
    fn pid(&self) -> u32 {
        self.0.id()
    }
    fn exited(&mut self) -> bool {
        !matches!(self.0.try_wait(), Ok(None))
    }
    fn kill(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(windows)]
struct Proc {
    process: std::os::windows::io::OwnedHandle,
    pid: u32,
}

#[cfg(windows)]
impl Proc {
    fn pid(&self) -> u32 {
        self.pid
    }
    fn exited(&mut self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: a process handle we own.
        unsafe { WaitForSingleObject(self.process.as_raw_handle(), 0) == WAIT_OBJECT_0 }
    }
    fn kill(&mut self) {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::{INFINITE, TerminateProcess, WaitForSingleObject};
        // SAFETY: a process handle we own.
        unsafe {
            TerminateProcess(self.process.as_raw_handle(), 1);
            WaitForSingleObject(self.process.as_raw_handle(), INFINITE);
        }
    }
}

/// How long dropping a browser waits for its reading thread.
const READER_WAIT: Duration = Duration::from_secs(1);

impl Drop for Browser {
    fn drop(&mut self) {
        // Muted before it is closed: the end of its stream, which closing
        // brings, would otherwise be passed on (`Incoming::Closed`) and,
        // taken later, mark a later browser's pages gone.
        if let Some(r) = &self.reader {
            r.muted.store(true, Ordering::Release);
        }
        // Asked to close first, so it writes no crash report; then made to.
        let _ = cdp::Send::send(self, None, "Browser.close", json!({}));
        let deadline = Instant::now() + Duration::from_secs(2);
        while !self.proc.exited() {
            if Instant::now() >= deadline {
                self.proc.kill();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if let Some(r) = self.reader.take() {
            r.stop(READER_WAIT);
        }
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

#[cfg(test)]
mod tests {
    use super::{Reader, quote};

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "processes and the file system")]
    fn only_profiles_of_ended_sessions_and_browsers_are_removed() {
        use std::process::Command;
        let dir = std::env::temp_dir().join(format!("temzdf-profiles-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut ended = Command::new("true").spawn().unwrap();
        ended.wait().unwrap();
        let mut running = Command::new("sleep").arg("60").spawn().unwrap();
        let profile = |name: String| {
            let p = dir.join(name);
            std::fs::create_dir(&p).unwrap();
            p
        };
        let gone = profile(format!("temzdf-webview-{}-0", ended.id()));
        let ours = profile(format!("temzdf-webview-{}-0", std::process::id()));
        let alive = profile(format!("temzdf-webview-{}-1", running.id()));
        // Its session ended, its browser still runs.
        let in_use = profile(format!("temzdf-webview-{}-1", ended.id()));
        std::os::unix::fs::symlink(format!("host-{}", running.id()), in_use.join("SingletonLock")).unwrap();
        let other = profile(format!("temzdf-webview-{}", ended.id()));
        super::remove_stale_profiles(&dir, super::process_alive);
        let _ = running.kill();
        let _ = running.wait();
        assert!(!gone.exists());
        for kept in [&ours, &alive, &in_use, &other] {
            assert!(kept.exists(), "{}", kept.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "processes")]
    fn closing_what_the_browser_inherits_leaves_its_pipes_and_streams() {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        let null = std::fs::File::open("/dev/null").unwrap();
        // Not close-on-exec; a file's, so that the processes other tests
        // start meanwhile are not held up by it.
        // SAFETY: a copy of a descriptor we own, owned from here.
        let leaked = unsafe { OwnedFd::from_raw_fd(libc::fcntl(null.as_raw_fd(), libc::F_DUPFD, 100)) };
        let (n, src) = (leaked.as_raw_fd(), null.as_raw_fd());
        let seen = |closing: bool| {
            let mut c = std::process::Command::new("sh");
            c.args(["-c", &format!("for f in 0 1 2 3 4 {n}; do test -e /dev/fd/$f && printf '%s ' $f; done")]);
            let end = super::fd_table_end();
            // SAFETY: as in `spawn`, whose steps these are (`src` may be
            // 3 or 4 itself: copied above them first).
            unsafe {
                c.pre_exec(move || {
                    let a = libc::fcntl(src, libc::F_DUPFD_CLOEXEC, 10);
                    if a < 0 || libc::dup2(a, 3) < 0 || libc::dup2(a, 4) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    if closing {
                        super::close_inherited(5, end);
                    }
                    Ok(())
                });
            }
            String::from_utf8(c.stdin(std::process::Stdio::null()).output().unwrap().stdout).unwrap()
        };
        assert_eq!(seen(false), format!("0 1 2 3 4 {n} "), "it would get it otherwise");
        assert_eq!(seen(true), "0 1 2 3 4 ");
    }

    #[test]
    fn profile_names_are_read_strictly() {
        assert_eq!(super::profile_pid("temzdf-webview-12-3"), Some(12));
        for name in ["temzdf-webview-12", "temzdf-webview--3", "temzdf-webview-12-", "temzdf-webview-1x-3", "x-12-3"] {
            assert_eq!(super::profile_pid(name), None, "{name}");
        }
    }
    use crate::cdp::Incoming;
    use std::io::{self, Read, Write};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    /// A pipe as `spawn` makes them: (reading end, writing end).
    fn pipe() -> (std::fs::File, std::fs::File) {
        #[cfg(windows)]
        {
            let (r, w) = super::pipe(false).unwrap();
            (r.into(), w.into())
        }
        #[cfg(not(windows))]
        {
            let (r, w) = io::pipe().unwrap();
            (std::os::fd::OwnedFd::from(r).into(), std::os::fd::OwnedFd::from(w).into())
        }
    }

    /// `r`, saying on `ended` when its reads end (the end, or an error).
    struct Watched<R> {
        r: R,
        ended: mpsc::Sender<()>,
    }

    impl<R: Read> Read for Watched<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.r.read(buf);
            if !matches!(n, Ok(1..)) {
                let _ = self.ended.send(());
            }
            n
        }
    }

    #[test]
    fn a_reader_stops_in_time_though_another_holds_the_writing_end_and_says_nothing_after() {
        let (r, mut w) = pipe();
        let (ended, end) = mpsc::channel();
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = Arc::clone(&got);
        let reader =
            Reader::start(Watched { r, ended }, Arc::new(move |m: Incoming| g.lock().unwrap().push(m))).unwrap();
        // Messages pass while it runs.
        w.write_all(br#"{"id":1,"result":{}}"#).unwrap();
        w.write_all(&[0]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while got.lock().unwrap().is_empty() {
            assert!(Instant::now() < deadline, "the message never came");
            std::thread::sleep(Duration::from_millis(5));
        }
        // `w` stays open, as if a process started meanwhile held a copy.
        let start = Instant::now();
        let ended_itself = reader.stop(Duration::from_millis(300));
        assert!(start.elapsed() < Duration::from_secs(2), "stop waited {:?}", start.elapsed());
        // Windows cancels the read; elsewhere the thread is let go.
        assert_eq!(ended_itself, cfg!(windows));
        if !ended_itself {
            // What comes after, and the end, go nowhere.
            w.write_all(br#"{"id":2,"result":{}}"#).unwrap();
            w.write_all(&[0]).unwrap();
            drop(w);
            end.recv_timeout(Duration::from_secs(5)).expect("the reads never ended");
            std::thread::sleep(Duration::from_millis(50));
        }
        let got = got.lock().unwrap();
        assert_eq!(got.len(), 1, "passed on after stop: {:?}", &got[1..]);
        assert!(matches!(got[0], Incoming::Reply { id: 1, .. }));
    }

    #[test]
    fn windows_arguments_are_quoted_as_the_runtime_splits_them() {
        assert_eq!(quote("--headless"), "--headless");
        assert_eq!(quote(r"--user-data-dir=C:\Users\A B\tmp"), r#""--user-data-dir=C:\Users\A B\tmp""#);
        assert_eq!(quote(r"C:\a b\"), r#""C:\a b\\""#, "a trailing backslash is doubled");
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(""), r#""""#);
    }

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "processes")]
    fn a_browser_dropped_says_nothing_of_its_end() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("temzdf-fake-browser-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Ends at its second command (`Browser.close`), as Chromium does.
        let exe = dir.join("browser");
        let script = "#!/usr/bin/env bash\nwhile IFS= read -r -d '' _ <&3; do n=$((n + 1)); [ $n = 2 ] && exit; done\n";
        std::fs::write(&exe, script).unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = Arc::clone(&got);
        let browser = super::Browser::launch(&exe, Arc::new(move |m: Incoming| g.lock().unwrap().push(m))).unwrap();
        let start = Instant::now();
        drop(browser);
        assert!(start.elapsed() < Duration::from_secs(2), "it ended when asked");
        // Whatever its reader was about to pass on.
        std::thread::sleep(Duration::from_millis(100));
        let closed = got.lock().unwrap().iter().filter(|m| matches!(m, Incoming::Closed(_))).count();
        assert_eq!(closed, 0, "its end would mark a later browser's pages gone");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
