//! A headless Chromium of the user's, as a child process spoken to through
//! two pipes (`--remote-debugging-pipe`: it reads commands on its fd 3 and
//! writes on its fd 4), so no port is opened that other local users could
//! reach. Its profile is a temporary directory, removed when it ends; its
//! sandbox stays on. On Unix the pipes become fds 3 and 4 in `pre_exec`; on
//! Windows Chromium takes them as the C runtime's descriptors 3 and 4,
//! which a parent passes in `STARTUPINFOW.lpReserved2` (as libuv does for
//! Puppeteer and Playwright), so it is started with `CreateProcessW`.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    reader: Option<JoinHandle<()>>,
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
        let reader = std::thread::Builder::new()
            .name("webview-cdp".into())
            .spawn(move || cdp::read_loop(replies, |m| sink(m)))?;
        let browser = Self { conn: cdp::Conn::new(commands), proc, profile, reader: Some(reader) };
        // Targets' URLs come as Target.targetInfoChanged.
        cdp::Send::send(&browser, None, "Target.setDiscoverTargets", json!({ "discover": true }))?;
        Ok(browser)
    }

    /// The child's process id.
    pub fn pid(&self) -> u32 {
        self.proc.pid()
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
        "--disable-gpu".into(),
        "--hide-scrollbars".into(),
        "--mute-audio".into(),
        "about:blank".into(),
    ]
}

/// A new directory for the browser's profile (private on Unix; on Windows
/// the user's temporary directory's ACL keeps others out).
fn new_profile() -> io::Result<PathBuf> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let base = std::env::temp_dir();
    loop {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("temzdf-webview-{}-{n}", std::process::id()));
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
    // SAFETY: only async-signal-safe calls (fcntl, dup2) between fork and
    // exec, on descriptors this process owns until `spawn` returns. The
    // copies first go above 4, so neither dup2 overwrites the other's
    // source; dup2's copies are not close-on-exec, the temporary ones are.
    unsafe {
        command.pre_exec(move || {
            let a = libc::fcntl(from, libc::F_DUPFD_CLOEXEC, 10);
            let b = libc::fcntl(to, libc::F_DUPFD_CLOEXEC, 10);
            if a < 0 || b < 0 || libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command.spawn()?;
    // Ours no longer: the child holds its copies.
    drop((cmd_read, reply_write));
    Ok((Proc(child), File::from(OwnedFd::from(cmd_write)), File::from(OwnedFd::from(reply_read))))
}

/// Start `exe` with `args`, the pipes passed as the C runtime's
/// descriptors 3 and 4 (see the module's comment).
#[cfg(windows)]
fn spawn(exe: &Path, args: &[String]) -> io::Result<(Proc, File, File)> {
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::{HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Pipes::CreatePipe;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessW, PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOW,
    };

    /// A pipe, its ends owned; `inherit_read`: which end the child gets.
    fn pipe(inherit_read: bool) -> io::Result<(OwnedHandle, OwnedHandle)> {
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
    let si = STARTUPINFOW {
        cb: size_of::<STARTUPINFOW>() as u32,
        dwFlags: STARTF_USESTDHANDLES,
        cbReserved2: reserved.len() as u16,
        lpReserved2: reserved.as_mut_ptr(),
        hStdInput: null.as_raw_handle(),
        hStdOutput: null.as_raw_handle(),
        hStdError: null.as_raw_handle(),
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    // SAFETY: NUL-terminated wide strings and structs alive for the call;
    // the inherited handles are ours and open. Handles another thread makes
    // inheritable meanwhile would be inherited too (std's own spawns make
    // none); ours are inheritable only until this returns.
    let ok = unsafe {
        CreateProcessW(
            app.as_ptr(),
            command_line.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW,
            std::ptr::null(),
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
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

impl Drop for Browser {
    fn drop(&mut self) {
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
            let _ = r.join();
        }
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}

#[cfg(test)]
mod tests {
    use super::quote;

    #[test]
    fn windows_arguments_are_quoted_as_the_runtime_splits_them() {
        assert_eq!(quote("--headless"), "--headless");
        assert_eq!(quote(r"--user-data-dir=C:\Users\A B\tmp"), r#""--user-data-dir=C:\Users\A B\tmp""#);
        assert_eq!(quote(r"C:\a b\"), r#""C:\a b\\""#, "a trailing backslash is doubled");
        assert_eq!(quote(r#"say "hi""#), r#""say \"hi\"""#);
        assert_eq!(quote(""), r#""""#);
    }
}
