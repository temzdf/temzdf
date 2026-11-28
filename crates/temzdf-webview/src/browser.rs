//! A headless Chromium of the user's, as a child process spoken to through
//! two pipes (`--remote-debugging-pipe`: it reads commands on fd 3 and
//! writes on fd 4), so no port is opened that other local users could
//! reach. Its profile is a temporary directory, removed when it ends; its
//! sandbox stays on. Unix only for now: on Windows Chromium wants the pipes
//! as CRT descriptors 3 and 4, which `std::process` cannot pass.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::thread::JoinHandle;

use serde_json::{Value, json};

use crate::cdp::{self, Incoming};

/// Where the browser's messages go (on its reading thread).
pub type Sink = Arc<dyn Fn(Incoming) + std::marker::Send + Sync>;

/// A running browser.
pub struct Browser {
    conn: cdp::Conn<std::io::PipeWriter>,
    child: Child,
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
    #[cfg(unix)]
    pub fn launch(exe: &Path, sink: Sink) -> io::Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::process::CommandExt;
        let profile = new_profile()?;
        // Commands: we write, it reads on fd 3. Replies: it writes on fd 4.
        let (cmd_read, cmd_write) = io::pipe()?;
        let (reply_read, reply_write) = io::pipe()?;
        let (from, to) = (cmd_read.as_raw_fd(), reply_write.as_raw_fd());
        let mut command = std::process::Command::new(exe);
        command
            .args(args(&profile))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // SAFETY: only async-signal-safe calls (dup, dup2) between fork and
        // exec, on descriptors this process owns until `spawn` returns. The
        // copies first go above 4, so neither dup2 overwrites the other's
        // source; the copies are not close-on-exec (dup2's are not) except
        // the temporary ones, which are.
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
        let child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_dir_all(&profile);
                return Err(io::Error::new(e.kind(), format!("cannot start {}: {e}", exe.display())));
            }
        };
        // Ours no longer: the child holds its copies.
        drop((cmd_read, reply_write));
        let reader = std::thread::Builder::new()
            .name("webview-cdp".into())
            .spawn(move || cdp::read_loop(reply_read, |m| sink(m)))?;
        let browser = Self { conn: cdp::Conn::new(cmd_write), child, profile, reader: Some(reader) };
        // Targets' titles and URLs come as Target.targetInfoChanged.
        cdp::Send::send(&browser, None, "Target.setDiscoverTargets", json!({ "discover": true }))?;
        Ok(browser)
    }

    /// Start `exe`: not on this platform yet.
    #[cfg(not(unix))]
    pub fn launch(_exe: &Path, _sink: Sink) -> io::Result<Self> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "web pages need a pipe to Chromium, not done on Windows yet"))
    }

    /// The child's process id.
    pub fn pid(&self) -> u32 {
        self.child.id()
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

/// A new private directory for the browser's profile.
#[cfg(unix)]
fn new_profile() -> io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let base = std::env::temp_dir();
    loop {
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = base.join(format!("temzdf-webview-{}-{n}", std::process::id()));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

impl Drop for Browser {
    fn drop(&mut self) {
        // Asked to close first, so it writes no crash report; then made to.
        let _ = cdp::Send::send(self, None, "Browser.close", json!({}));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) | Err(_) => break,
                Ok(None) if std::time::Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    break;
                }
                Ok(None) => std::thread::sleep(std::time::Duration::from_millis(20)),
            }
        }
        if let Some(r) = self.reader.take() {
            let _ = r.join();
        }
        let _ = std::fs::remove_dir_all(&self.profile);
    }
}
