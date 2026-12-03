//! What every temzdf client shares (the terminal client in `crates/temzdf`,
//! the GUI in `crates/temzdf-gui`): finding sessions and starting their
//! servers, the connection to a session, where logs go, and carrying out
//! effects the session asks for in the client's environment (links, inverse
//! search). No terminal and no window code.

mod connection;

pub use connection::{
    Connection, FromServer, REQUEST_TIMEOUT, Settling, connect, exit_message, lost_message, request, settle,
};

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use temzdf_protocol as proto;
pub use temzdf_protocol::state_dir;

/// Names given to sessions started without one, in order (the NATO phonetic
/// alphabet, ICAO spellings).
const NAMES: [&str; 26] = [
    "alfa", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliett", "kilo", "lima",
    "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango", "uniform", "victor", "whiskey", "xray",
    "yankee", "zulu",
];

/// A name for a new session nobody named: the first of [`NAMES`] not taken.
pub fn auto_name() -> Result<String> {
    let is_taken = taken_names()?;
    Ok(pick_name(|n| is_taken(n)))
}

/// Whether a session name is in use: a live session (of this temzdf version
/// or another: its server would refuse the name too), or a server that holds
/// its lock (starting, not listening yet).
fn taken_names() -> Result<impl Fn(&str) -> bool> {
    let listing = proto::discovery::list_all()?;
    let live: Vec<String> = listing.names().map(str::to_owned).collect();
    Ok(move |n: &str| live.iter().any(|l| l == n) || proto::discovery::name_locked(n))
}

/// The first of [`NAMES`] not taken; then `alfa-2`, `bravo-2`, ...,
/// `alfa-3`, and so on.
fn pick_name(taken: impl Fn(&str) -> bool) -> String {
    (1..)
        .flat_map(|round| NAMES.iter().map(move |n| if round == 1 { (*n).to_owned() } else { format!("{n}-{round}") }))
        .find(|n| !taken(n))
        .expect("names never run out")
}

/// `spawn_server` found the name taken by another server (one started at
/// the same time may win it).
#[derive(Debug)]
pub struct NameTaken(pub String);

impl std::fmt::Display for NameTaken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "session {:?} already exists (attach with `temzdf attach {}`)", self.0, self.0)
    }
}

impl std::error::Error for NameTaken {}

/// Start a session under a name `choose` gives: again with the next name
/// when another server took it meanwhile (`retry`, for names temzdf picks),
/// or the error. Returns the name. See [`spawn_server`].
pub fn spawn_named(
    choose: impl Fn() -> Result<String>,
    retry: bool,
    spawn: impl Fn(&str) -> Result<()>,
) -> Result<String> {
    for _ in 0..20 {
        let name = choose()?;
        match spawn(&name) {
            Ok(()) => return Ok(name),
            Err(e) if retry && e.downcast_ref::<NameTaken>().is_some() => continue,
            Err(e) => return Err(e),
        }
    }
    bail!("no free session name (other servers keep taking them)")
}

/// Whether `info` is the server `spawn_server` started (process `pid`), not
/// another one that took the name at the same time.
fn started(info: &proto::SessionInfo, pid: u32) -> bool {
    info.pid == pid
}

/// A session name from a file name: its stem with characters outside
/// `[A-Za-z0-9._-]` replaced, and a number appended while the name is taken.
pub fn name_for(file: &Path) -> Result<String> {
    let stem = file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut base: String =
        stem.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '-' }).collect();
    // Room for "-N" while the socket path still fits.
    let room = proto::max_name_len()?.saturating_sub(4).max(1);
    // (Not an option look-alike: the server takes the name as an argument.)
    base = base.trim_start_matches(['.', '-']).chars().take(room.min(56)).collect();
    if base.is_empty() {
        base = "temzdf".into();
    }
    let taken = taken_names()?;
    let mut name = base.clone();
    let mut n = 2;
    while taken(&name) {
        name = format!("{base}-{n}");
        n += 1;
    }
    Ok(name)
}

/// Whether a missing `file` cannot be opened: a PDF (by its extension, as
/// the server decides) must exist; a text file that does not is a new one.
pub fn must_exist(file: &Path) -> bool {
    file.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")) && !file.exists()
}

/// What a new session's first pane shows, as `new-pane` takes it: `file`
/// (made absolute), or a shell.
pub fn first_pane(file: Option<&Path>) -> Result<Vec<String>> {
    Ok(match file {
        // Checked here: the server finds out in the background, too late
        // to fail the command.
        Some(f) if must_exist(f) => bail!("{}: no such file", f.display()),
        Some(f) => vec![utf8(&std::path::absolute(f)?)?],
        None => Vec::new(),
    })
}

/// Start a server for session `name` whose first pane shows `pane` (see
/// [`first_pane`]) with the `temzdf` executable, in the background, and wait
/// until it listens. Its output goes to `<log dir>/<name>.log`.
pub fn spawn_server(temzdf: &Path, name: &str, pane: &[String], config_path: Option<&Path>, clean: bool) -> Result<()> {
    std_handles_not_inherited();
    if !proto::valid_name(name) {
        bail!("invalid session name {name:?} (letters, digits, '.', '_' and '-', not first '.' or '-')");
    }
    let socket = proto::socket_path(name)?;
    if proto::discovery::probe(&socket).is_some() {
        return Err(NameTaken(name.to_owned()).into());
    }
    let log = log_dir().map(|d| d.join(format!("{name}.log")));
    // The server reports it to clients (`ls`): it could not, and would look
    // like another version's.
    if let Some(p) = &log {
        utf8(p).context("see TEMZDF_LOG_DIR and XDG_STATE_HOME")?;
    }
    let open_log = |p: &Path| -> Result<std::fs::File> {
        open_log(p).with_context(|| format!("cannot write the session's log {} (see TEMZDF_LOG_DIR)", p.display()))
    };
    // Where this run's output starts (for the lines shown if it fails).
    let mut start = 0;
    let (out, err) = match &log {
        Some(p) => {
            if let Some(dir) = p.parent() {
                make_log_dir(dir)
                    .with_context(|| format!("cannot make the log directory {} (see TEMZDF_LOG_DIR)", dir.display()))?;
            }
            rotate_log(p);
            start = std::fs::metadata(p).map_or(0, |m| m.len());
            (std::process::Stdio::from(open_log(p)?), std::process::Stdio::from(open_log(p)?))
        }
        None => (std::process::Stdio::null(), std::process::Stdio::null()),
    };
    let mut cmd = std::process::Command::new(temzdf);
    cmd.arg("server");
    if let Some(p) = &log {
        cmd.arg("--log").arg(std::path::absolute(p)?);
    }
    // As the log: the server is told absolute paths.
    if let Some(c) = config_path {
        cmd.arg("--config").arg(std::path::absolute(c)?);
    }
    if clean {
        cmd.arg("--clean");
    }
    cmd.arg(name).arg("--").args(pane);
    // Not tied to this console: it outlives the client and its window
    // (on Unix the server calls setsid itself).
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let mut child = cmd.stdin(std::process::Stdio::null()).stdout(out).stderr(err).spawn()?;
    for _ in 0..200 {
        // Never removing anything: the server may be bound and not answer
        // yet.
        match proto::discovery::probe_without_cleanup(&socket) {
            Some(info) if started(&info, child.id()) => return Ok(()),
            // Another server started at the same time won the name.
            Some(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(NameTaken(name.to_owned()).into());
            }
            None => {}
        }
        if let Some(status) = child.try_wait()? {
            if proto::discovery::name_locked(name) {
                return Err(NameTaken(name.to_owned()).into());
            }
            let last = log.map(|p| last_lines(&p, start, 3)).unwrap_or_default();
            bail!("the session server exited ({status}):\n{last}");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    // Not listening in time: it must not linger (nor stay a zombie).
    let _ = child.kill();
    let _ = child.wait();
    bail!("the session server did not start listening")
}

/// A log over this size starts afresh; the last one stays as `NAME.log.1`.
pub const LOG_LIMIT: u64 = 1 << 20;

pub fn rotate_log(path: &Path) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_LIMIT) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        let _ = std::fs::rename(path, &old);
        let _ = make_private(Path::new(&old), 0o600);
    }
}

/// Logs are the user's alone: they name the files opened and where the
/// sessions' sockets are. A log directory made here is 0700; the default one
/// (`$XDG_STATE_HOME/temzdf`) becomes 0700 if it is not, while a
/// `TEMZDF_LOG_DIR` the user made keeps its mode.
pub fn make_log_dir(dir: &Path) -> std::io::Result<()> {
    let default =
        std::env::var_os("TEMZDF_LOG_DIR").is_none_or(|d| d.is_empty()) && state_dir().as_deref() == Some(dir);
    private_dir(dir, default)
}

/// `dir` and its parents; `dir` itself 0700 when made here, or when it is
/// there already and `tighten`.
/// On Windows just made: the user's profile's ACL keeps it private.
fn private_dir(dir: &Path, tighten: bool) -> std::io::Result<()> {
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    #[cfg(not(unix))]
    let builder = &mut builder;
    match builder.create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => {
            if tighten {
                make_private(dir, 0o700)
            } else {
                Ok(())
            }
        }
        Err(e) => Err(e),
    }
}

/// Take group's and others' permissions away from `path` (ours), leaving at
/// most `mode`. Nothing on Windows (ACLs, inherited from the profile).
#[cfg(not(unix))]
fn make_private(_: &Path, _: u32) -> std::io::Result<()> {
    Ok(())
}

/// Take group's and others' permissions away from `path` (ours), leaving at
/// most `mode`. Nothing on Windows (ACLs, inherited from the profile).
#[cfg(unix)]
fn make_private(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let now = std::fs::metadata(path)?.permissions().mode() & 0o7777;
    if now & !mode != 0 {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(now & mode))?;
    }
    Ok(())
}

/// Open log `path` for appending: made 0600, or made so if it was readable
/// by others (logs written before temzdf made them private).
pub fn open_log(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options.create(true).append(true).open(path)?;
    make_private(path, 0o600)?;
    Ok(file)
}

/// The last `n` lines written to `path` after byte `start`.
pub fn last_lines(path: &Path, start: u64, n: usize) -> String {
    let text = std::fs::read(path).unwrap_or_default();
    let text = String::from_utf8_lossy(text.get(start as usize..).unwrap_or_default());
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// The session whose pane this process runs in (`TEMZDF_SESSION_NAME`).
pub fn current_session() -> Option<String> {
    std::env::var("TEMZDF_SESSION_NAME").ok()
}

/// `resolve` for a command: `name`, else the session this runs in, else the
/// only one.
pub fn resolve_here(name: Option<String>) -> Result<String> {
    resolve(name.or_else(current_session).as_deref())
}

/// The message for several sessions and no name (`hint`: how to name one).
pub fn several_sessions(hint: &str, names: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    let names: Vec<String> = names.into_iter().map(|n| n.as_ref().to_owned()).collect();
    format!("several sessions, {hint}: {}", names.join(", "))
}

/// The session to attach to: `name`, or the only one.
pub fn resolve(name: Option<&str>) -> Result<String> {
    if let Some(n) = name {
        return Ok(n.to_owned());
    }
    let sessions = proto::discovery::list()?;
    match sessions.as_slice() {
        [one] => Ok(one.name.clone()),
        [] => bail!("no sessions (start one with `temzdf [FILE]`)"),
        many => bail!("{}", several_sessions("name one", many.iter().map(|i| &i.name))),
    }
}

/// Keep this process's standard handles from the programs it starts (a
/// server, a link's handler, inverse search) on Windows, where a program
/// starts with every inheritable handle of its parent, whatever its own
/// standard handles are: a session server started by a client would hold
/// the client's output open as long as it runs (a pipe a script or an
/// editor waits on for its end, a file redirected to). The programs that
/// are meant to get them still do (`Stdio::inherit` duplicates them for
/// the child). Nothing to do on Unix, where a child's standard handles
/// replace the parent's.
pub fn std_handles_not_inherited() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
        let handles =
            [std::io::stdin().as_raw_handle(), std::io::stdout().as_raw_handle(), std::io::stderr().as_raw_handle()];
        for h in handles {
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                // SAFETY: a plain Win32 call on this process's own handle;
                // a handle that is not valid makes it fail, which is ignored.
                unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
            }
        }
    }
}

/// The executable `name` next to the running one, if there is a file.
pub fn sibling_exe(name: &str) -> Option<PathBuf> {
    std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join(name))).filter(|p| p.is_file())
}

/// A path as the protocol carries it (UTF-8): one that is not would arrive
/// as another path, so it is an error.
pub fn utf8(p: &Path) -> Result<String> {
    p.to_str().map(str::to_owned).with_context(|| format!("{}: paths must be UTF-8 for sessions", p.display()))
}

/// Where logs go: `$TEMZDF_LOG_DIR`, else the state directory.
pub fn log_dir() -> Option<PathBuf> {
    proto::log_dir()
}

/// Where the viewer's (or a client's) own output goes while it runs:
/// `<log dir>/temzdf.log`.
pub fn log_path() -> Option<PathBuf> {
    let dir = log_dir()?;
    let _ = make_log_dir(&dir);
    let path = dir.join("temzdf.log");
    // Made private here; the caller opens it again.
    let _ = open_log(&path);
    Some(path)
}

/// The system's handler for links (`OpenUri` without a command). On
/// Windows `url.dll`'s handler through rundll32: `explorer URI` exits with 1
/// when it worked (reported as a failure here), and `cmd /C start` would
/// read `&` and `|` in a link as cmd's own.
fn default_opener() -> Vec<String> {
    if cfg!(windows) {
        return vec!["rundll32".to_owned(), "url.dll,FileProtocolHandler".to_owned()];
    }
    vec![if cfg!(target_os = "macos") { "open" } else { "xdg-open" }.to_owned()]
}

/// What following a link does.
#[derive(Debug, PartialEq)]
enum Link {
    /// The opener gets this URI.
    Open(String),
    /// Windows: Explorer shows the file, selected, and does not open it.
    #[cfg(windows)]
    Reveal(PathBuf),
    /// Nothing happens, for this reason.
    Refuse(String),
}

/// Links that may be opened: URIs (a scheme first, so never something an
/// opener could take for an option) of schemes meant for viewing. They come
/// from documents and from programs in terminal panes, neither trusted, so a
/// `file:` link must name a document, not something the opener would run
/// (see [`file_link`]).
pub fn openable(uri: &str) -> bool {
    matches!(link(uri), Link::Open(_))
}

fn link(uri: &str) -> Link {
    let refuse = || {
        Link::Refuse(format!("not opening {uri}: only http, https, mailto, ftp links and file links to documents open"))
    };
    let Some((scheme, _)) = uri.split_once(':') else { return refuse() };
    match scheme.to_ascii_lowercase().as_str() {
        "http" | "https" | "mailto" | "ftp" => Link::Open(uri.to_owned()),
        "file" => file_link(uri).unwrap_or_else(refuse),
        _ => refuse(),
    }
}

/// A `file:` link to a local file that is safe to hand to the opener: a
/// regular file (not a directory: macOS `.app` bundles are those), not
/// executable, and not of a kind openers launch (`.desktop` on Linux,
/// `.command` on macOS, ...).
#[cfg(unix)]
fn file_link(uri: &str) -> Option<Link> {
    const LAUNCHED: &[&str] = &[
        "app", "appimage", "bat", "bin", "cmd", "com", "command", "desktop", "exe", "fish", "inetloc", "jar", "js",
        "lnk", "msi", "pkg", "pl", "ps1", "py", "rb", "run", "scpt", "sh", "terminal", "tool", "url", "vbs", "webloc",
        "workflow", "zsh", "bash",
    ];
    let path = temzdf_paths::file_uri_path(uri)?;
    let meta = std::fs::metadata(&path).ok()?;
    let executable = std::os::unix::fs::PermissionsExt::mode(&meta.permissions()) & 0o111 != 0;
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    let viewable = meta.is_file() && !executable && ext.is_none_or(|e| !LAUNCHED.contains(&e.as_str()));
    viewable.then(|| Link::Open(uri.to_owned()))
}

/// A `file:` link on Windows: a document (by its extension, [`DOCUMENTS`])
/// opens, anything else that is there is shown in Explorer. What Windows
/// runs is up to the extension and what is associated with it, which no
/// list of what runs keeps up with, hence a list of what views. The path
/// is a plain drive path ([`temzdf_paths::file_uri_path`]) made canonical
/// (links and short names resolved), and only that goes on, as a URI made
/// again from it. One on another computer (UNC, a network drive) is
/// refused: opening it would connect there, giving it the user's
/// credentials. (The file can change between the look and the opener's;
/// whoever can do that can run programs here anyway.)
#[cfg(windows)]
fn file_link(uri: &str) -> Option<Link> {
    let path = temzdf_paths::canonical(&temzdf_paths::file_uri_path(uri)?);
    if path.as_os_str().to_string_lossy().starts_with(r"\\") {
        return None;
    }
    let meta = std::fs::metadata(&path).ok()?;
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    Some(if meta.is_file() && ext.is_some_and(|e| DOCUMENTS.contains(&e.as_str())) {
        Link::Open(temzdf_paths::file_uri(&path))
    } else {
        Link::Reveal(path)
    })
}

/// What `file:` links open on Windows: documents and pictures, which
/// viewers (or a browser, for HTML and SVG) show without running anything.
/// Not documents with macros, disk images or XML (which can be associated
/// with programs).
#[cfg(windows)]
const DOCUMENTS: &[&str] = &[
    "pdf", "txt", "md", "markdown", "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "svg", "csv", "log",
    "tex", "bib", "typ", "html", "htm",
];

/// Explorer's window on the folder of `path`, `path` selected.
#[cfg(windows)]
fn reveal(path: &Path, on_failure: impl Fn(String) + Send + 'static) {
    use std::os::windows::process::CommandExt;
    std_handles_not_inherited();
    // `/select,"PATH"` as Explorer reads it, not quoted as a whole as std
    // would (a path has no `"`). Its exit code says nothing (1 when it
    // worked), so only a failure to start is reported.
    let child = std::process::Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    match child {
        Err(e) => on_failure(format!("cannot show {} in Explorer: {e}", path.display())),
        Ok(mut child) => {
            std::thread::spawn(move || child.wait());
        }
    }
}

/// Open a URI with the configured handler (none or empty: the system's), detached from the terminal. A
/// handler that cannot start or exits with an error (e.g. `xdg-open` over SSH
/// without a display) is reported through `on_failure`. A `file:` link
/// that is not a document is shown in Explorer on Windows, and said so.
pub fn open_uri(command: Option<Vec<String>>, uri: &str, on_failure: impl Fn(String) + Send + 'static) {
    let target = match link(uri) {
        Link::Open(target) => target,
        Link::Refuse(why) => return on_failure(why),
        #[cfg(windows)]
        Link::Reveal(path) => {
            on_failure(format!("not opening {uri}, not a document: showing it in Explorer"));
            return reveal(&path, on_failure);
        }
    };
    let command = command.filter(|c| !c.is_empty()).unwrap_or_else(default_opener);
    let Some((program, args)) = command.split_first() else { return };
    std_handles_not_inherited();
    let child = std::process::Command::new(program)
        .args(args)
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn();
    let uri = uri.to_owned();
    let fail = move |why: String| on_failure(format!("cannot open {uri}: {why}"));
    match child {
        Err(e) => fail(format!("{program}: {e}")),
        Ok(mut child) => {
            let program = program.clone();
            std::thread::spawn(move || match child.wait() {
                Ok(status) if !status.success() => fail(format!("{program} failed ({status})")),
                _ => {}
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(windows)]
    #[test]
    fn standard_handles_are_not_inherited_after() {
        use windows_sys::Win32::Foundation::{GetHandleInformation, HANDLE_FLAG_INHERIT, SetHandleInformation};
        use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
        // Reads the handles through GetStdHandle, not std, so this checks that what the
        // function set through std reaches the process's real standard handles.
        let handles = [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE].map(|w| unsafe { GetStdHandle(w) });
        let inherited = |h| {
            let mut flags = 0;
            // SAFETY: this process's own standard handle.
            assert_ne!(unsafe { GetHandleInformation(h, &mut flags) }, 0);
            flags & HANDLE_FLAG_INHERIT != 0
        };
        // Inheritable first, as a parent's redirection leaves them.
        for h in handles {
            // SAFETY: as above.
            assert_ne!(unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT) }, 0);
            assert!(inherited(h));
        }
        std_handles_not_inherited();
        for h in handles {
            assert!(!inherited(h));
        }
    }

    #[test]
    fn unnamed_sessions_take_the_first_free_word() {
        let taken = |names: &'static [&'static str]| move |n: &str| names.contains(&n);
        assert_eq!(pick_name(taken(&[])), "alfa");
        assert_eq!(pick_name(taken(&["alfa", "charlie", "mine"])), "bravo");
        assert_eq!(pick_name(|n| NAMES.contains(&n)), "alfa-2");
        assert_eq!(pick_name(|n| NAMES.contains(&n) || n == "alfa-2"), "bravo-2");
        // Each fits a session name.
        assert!(NAMES.iter().all(|n| proto::valid_name(n)));
    }

    #[test]
    fn another_server_on_the_socket_is_not_ours() {
        let info = |pid| proto::SessionInfo {
            version: proto::VERSION,
            name: "alfa".into(),
            pid,
            clients: 0,
            log: None,
            shown_in: vec![],
        };
        assert!(started(&info(42), 42));
        assert!(!started(&info(41), 42), "a server started at the same time");
        // A name another server took is retried with the next one.
        let names = std::cell::RefCell::new(vec!["bravo", "alfa"]);
        let spawned = std::cell::RefCell::new(Vec::new());
        let got = spawn_named(
            || Ok(names.borrow_mut().pop().unwrap().to_owned()),
            true,
            |n| {
                spawned.borrow_mut().push(n.to_owned());
                if n == "alfa" { Err(NameTaken(n.into()).into()) } else { Ok(()) }
            },
        )
        .unwrap();
        assert_eq!((got.as_str(), spawned.borrow().len()), ("bravo", 2));
        // A name the user gave is not.
        let e = spawn_named(|| Ok("alfa".into()), false, |n| Err(NameTaken(n.into()).into())).unwrap_err();
        assert!(e.to_string().contains("already exists"));
    }

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "Miri cannot set file permissions")]
    fn logs_are_the_users_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let tmp = std::env::temp_dir().join(format!("temzdf-private-logs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        // Made here: the directory 0700 (its missing parents as usual), the
        // file 0600.
        let dir = tmp.join("state/temzdf");
        private_dir(&dir, false).unwrap();
        assert_eq!(mode(&dir), 0o700);
        let log = dir.join("s.log");
        drop(open_log(&log).unwrap());
        assert_eq!(mode(&log), 0o600);
        // Written before temzdf made them private: the default directory and
        // the logs become so; a directory the user chose keeps its mode.
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        private_dir(&dir, false).unwrap();
        assert_eq!(mode(&dir), 0o755, "the user's choice");
        private_dir(&dir, true).unwrap();
        assert_eq!(mode(&dir), 0o700, "the default one");
        drop(open_log(&log).unwrap());
        assert_eq!(mode(&log), 0o600);
        // A rotated log stays private too.
        std::fs::set_permissions(&log, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::write(&log, vec![b'x'; LOG_LIMIT as usize + 1]).unwrap();
        rotate_log(&log);
        assert_eq!(mode(&dir.join("s.log.1")), 0o600);
        std::fs::remove_dir_all(&tmp).unwrap();
    }

    #[test]
    fn only_viewing_schemes_open() {
        for uri in ["https://example.org", "HTTP://x", "mailto:a@b", "ftp://h/f"] {
            assert!(openable(uri), "{uri}");
        }
        for uri in ["--help", "-x", "javascript:alert(1)", "smb://h/s", "vscode://cmd", "relative/path", ""] {
            assert!(!openable(uri), "{uri}");
        }
    }

    #[test]
    #[cfg(unix)]
    #[cfg_attr(miri, ignore = "Miri cannot set file permissions")]
    fn file_links_open_documents_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("temzdf-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("Run.app")).unwrap();
        let file = |name: &str, mode: u32| {
            let p = dir.join(name);
            std::fs::write(&p, "x").unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
            format!("file://{}", p.display())
        };
        let doc = file("paper with space.pdf", 0o644);
        assert!(openable(&doc), "{doc}");
        assert!(openable(&doc.replace(' ', "%20")), "percent-encoded");
        assert!(openable(&doc.replace("file://", "file://localhost")));
        for bad in [
            file("x.command", 0o644),
            file("app.desktop", 0o644),
            file("run.SH", 0o644),
            file("tool", 0o755),
            format!("file://{}", dir.join("Run.app").display()),
            format!("file://{}", dir.join("missing.pdf").display()),
            doc.replace("file://", "file://elsewhere"),
        ] {
            assert!(!openable(&bad), "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn file_links_on_windows_open_documents_and_reveal_the_rest() {
        let dir = temzdf_paths::canonical(&std::env::temp_dir()).join(format!("temzdf-links-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("folder.pdf")).unwrap();
        for name in ["paper #1.PDF", "evil.exe", "a.lnk", "a.hta", "a.docm", "noext", "long name.pdfx"] {
            std::fs::write(dir.join(name), "x").unwrap();
        }
        let uri = |name: &str| temzdf_paths::file_uri(&dir.join(name));
        // A document opens, by the URI of its canonical path.
        let doc = uri("paper #1.PDF");
        assert_eq!(link(&doc), Link::Open(doc.clone()));
        let upper = doc.replacen("file:///", "file://LOCALHOST/", 1).replace("paper", "PAPER");
        assert_eq!(link(&upper), Link::Open(doc), "the name as it is on disk");
        assert!(openable("https://example.com"));
        // Anything else there is shown, not opened.
        for name in ["evil.exe", "a.lnk", "a.hta", "a.docm", "noext", "long name.pdfx", "folder.pdf"] {
            assert_eq!(link(&uri(name)), Link::Reveal(dir.join(name)), "{name}");
        }
        // A short name is the long one (8.3 names may be off on the volume:
        // then nothing is there).
        let short = link(&uri("LONGNA~1.PDF"));
        assert!(matches!(short, Link::Reveal(_) | Link::Refuse(_)), "{short:?}");
        // What Windows would read as another name, or as another place:
        // nothing at all.
        let exe = uri("evil.exe");
        for bad in [
            format!("{exe}."),
            format!("{exe}%20"),
            format!("{exe}::$DATA"),
            format!("{exe}%3A%3A%24DATA"),
            uri("missing.pdf"),
            uri("NUL.pdf"),
            doc_on("//localhost/C$", &dir, "paper #1.PDF"),
            doc_on("/", &dir, "paper #1.PDF").replacen("file:///", "file://elsewhere/", 1),
            format!("file:///{}", dir.join("paper #1.PDF").display()).replace('#', "%23"),
        ] {
            assert!(matches!(link(&bad), Link::Refuse(_)), "{bad}: {:?}", link(&bad));
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// The URI of `dir/name` with its drive (`C:`) replaced by `root`.
    #[cfg(windows)]
    fn doc_on(root: &str, dir: &Path, name: &str) -> String {
        let uri = temzdf_paths::file_uri(&dir.join(name));
        format!("file://{root}{}", &uri["file:///C:".len()..])
    }

    #[test]
    fn logs_rotate_and_failures_show_this_runs_lines() {
        let dir = std::env::temp_dir().join(format!("temzdf-logs-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("s.log");
        std::fs::write(&log, vec![b'x'; LOG_LIMIT as usize + 1]).unwrap();
        rotate_log(&log);
        assert!(!log.exists() && dir.join("s.log.1").exists(), "the big log moved aside");
        std::fs::write(&log, "old run\nold error\n").unwrap();
        let start = std::fs::metadata(&log).unwrap().len();
        std::fs::OpenOptions::new().append(true).open(&log).unwrap().write_all(b"a\nb\nc\nd\n").unwrap();
        assert_eq!(last_lines(&log, start, 3), "b\nc\nd");
        assert_eq!(last_lines(&log, start + 6, 3), "d", "only this run's");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
