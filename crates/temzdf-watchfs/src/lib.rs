//! Watching a file for changes made elsewhere: a document a typesetter
//! rewrites, a text or Markdown buffer's file edited in another program.
//!
//! One notify watcher serves the whole process (made the first time a file
//! is watched): on Linux each watcher is an inotify instance, and the
//! instances (`fs.inotify.max_user_instances`, often 128) are shared by
//! every program of the user, while one instance can watch tens of
//! thousands of directories. Files are watched through their parent
//! directories, each watched once however many files in it are
//! (counted by the directory's identity, so another path to the same
//! directory shares the watch too), and events go to the files whose
//! directory and name they carry.

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};

use notify::{RecursiveMode, Watcher};
use temzdf_paths::FileId;

pub use notify::{Error, ErrorKind, Result};

/// A file being watched; dropped, the watching ends.
pub struct FileWatcher {
    hub: Arc<Hub>,
    id: u64,
}

impl std::fmt::Debug for FileWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileWatcher").field("id", &self.id).finish_non_exhaustive()
    }
}

impl Drop for FileWatcher {
    fn drop(&mut self) {
        self.hub.unregister(self.id);
    }
}

/// Watch `path` for changes: `on_change` hears each change (not accesses),
/// several for one write, and is called on a thread of the watcher's own
/// (it may watch other files, or drop watchers). That thread calls every
/// watched file's `on_change`, one after another: return at once (send
/// the news on, as the session's callbacks do) and never panic, or every
/// file's watching stops with it. Tools rewrite the file in
/// place or replace it (write a new file, rename over the old one), so the
/// parent directory is watched and events are filtered by directory and
/// file name; that survives the inode changing. Symlinks are resolved and
/// their target is watched as well. Where the file system ignores the case
/// of names, names are compared ignoring it ([`temzdf_paths::fold`]):
/// events may name the file in another case than `path`. When the system
/// dropped events (they overflowed) or the watcher reported an error,
/// every watched file's `on_change` is called: compare what you know of
/// the file (its modification time) before reloading.
pub fn watch_file(path: &Path, on_change: impl Fn() + Send + 'static) -> Result<FileWatcher> {
    let abs = std::path::absolute(path)?;
    if let Some(e) = testing::injected_failure(&abs) {
        return Err(e);
    }
    let hub = global();
    let id = hub.register(&abs, Box::new(on_change))?;
    Ok(FileWatcher { hub: hub.clone(), id })
}

/// Why watching failed, for the user: auto-reload is off, the reason, and
/// the system's setting to raise when a limit was reached.
pub fn describe(e: &Error) -> String {
    let hint = limit_setting(e).map(|s| format!(" (raise {s})")).unwrap_or_default();
    format!("auto-reload is off: {e}{hint}")
}

/// The system's setting whose limit `e` says was reached, if it is one.
pub fn limit_setting(e: &Error) -> Option<&'static str> {
    // EMFILE and ENOSPC are 24 and 28 on Linux, the BSDs and macOS.
    const EMFILE: i32 = 24;
    const ENOSPC: i32 = 28;
    let linux = cfg!(any(target_os = "linux", target_os = "android"));
    match &e.kind {
        ErrorKind::MaxFilesWatch if linux => Some("fs.inotify.max_user_watches"),
        ErrorKind::Io(io) if linux && io.raw_os_error() == Some(ENOSPC) => Some("fs.inotify.max_user_watches"),
        // inotify_init: too many instances (or too many open files).
        ErrorKind::Io(io) if linux && io.raw_os_error() == Some(EMFILE) => {
            Some("fs.inotify.max_user_instances, or the limit of open files")
        }
        ErrorKind::Io(io) if io.raw_os_error() == Some(EMFILE) => Some("the limit of open files"),
        _ => None,
    }
}

/// The process's hub.
fn global() -> &'static Arc<Hub> {
    static HUB: OnceLock<Arc<Hub>> = OnceLock::new();
    HUB.get_or_init(Hub::new)
}

type Callback = Arc<Mutex<Box<dyn Fn() + Send>>>;

/// One notify watcher and what it watches for whom. Its watcher's events
/// go through a channel to a thread of the hub's own, which routes them
/// and calls the callbacks with the hub unlocked: notify's thread never
/// waits on the hub (its `watch` waits on that thread, and is called with
/// the hub locked), and a callback may watch or unwatch.
struct Hub {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Made the first time something is watched (again after it failed).
    watcher: Option<notify::RecommendedWatcher>,
    /// Watchers made, to check that there is one.
    #[cfg_attr(not(test), allow(dead_code))]
    watchers_made: usize,
    dirs: HashMap<FileId, Dir>,
    /// The directories' paths (the one watched and others registered for
    /// the same directory) to their identity, to route events.
    by_path: HashMap<PathBuf, FileId>,
    regs: HashMap<u64, Reg>,
    next_id: u64,
}

/// A directory watched.
struct Dir {
    /// The path given to the watcher.
    path: PathBuf,
    /// Registrations with a file in it.
    users: usize,
}

/// A registration: the files of one [`watch_file`].
struct Reg {
    /// The directories it counts in (each once).
    dirs: Vec<FileId>,
    /// Its files: their directory, name and whether case is ignored.
    names: Vec<(FileId, OsString, bool)>,
    on_change: Callback,
}

impl Reg {
    /// Whether an event about file `name` in directory `dir` is about one
    /// of its files.
    fn hears(&self, dir: FileId, name: &OsStr) -> bool {
        use temzdf_paths::fold as f;
        self.names
            .iter()
            .any(|(d, m, fold)| *d == dir && (m == name || (*fold && f(Path::new(m)) == f(Path::new(name)))))
    }
}

impl Hub {
    fn new() -> Arc<Hub> {
        Arc::new(Hub { state: Mutex::new(State::default()) })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Watch `abs` (an absolute path) and its symlinks' target; returns the
    /// registration's id.
    fn register(self: &Arc<Self>, abs: &Path, on_change: Box<dyn Fn() + Send>) -> Result<u64> {
        let mut targets = vec![abs.to_owned()];
        // Canonical without Windows' `\\?\` (`dunce`).
        let real = temzdf_paths::canonical(abs);
        if real != abs {
            targets.push(real);
        }
        let mut names = Vec::new();
        let mut dirs: Vec<(FileId, PathBuf)> = Vec::new();
        for t in &targets {
            let (Some(name), Some(parent)) = (t.file_name(), t.parent()) else { continue };
            let dir = temzdf_paths::canonical(parent);
            let id = temzdf_paths::file_id(&dir).ok_or_else(|| Error::path_not_found().add_path(dir.clone()))?;
            names.push((id, name.to_owned(), temzdf_paths::fs_ignores_case(t)));
            if !dirs.iter().any(|(d, _)| *d == id) {
                dirs.push((id, dir));
            }
        }
        let mut st = self.lock();
        if st.watcher.is_none() {
            st.watcher = Some(self.make_watcher()?);
            st.watchers_made += 1;
        }
        let new: Vec<&Path> =
            dirs.iter().filter(|(id, _)| !st.dirs.contains_key(id)).map(|(_, p)| p.as_path()).collect();
        if !new.is_empty() {
            let watcher = st.watcher.as_mut().expect("made above");
            add_dirs(watcher, &new)?;
        }
        for (id, path) in &dirs {
            st.dirs.entry(*id).or_insert_with(|| Dir { path: path.clone(), users: 0 }).users += 1;
            st.by_path.insert(path.clone(), *id);
        }
        let reg_id = st.next_id;
        st.next_id += 1;
        let reg =
            Reg { dirs: dirs.iter().map(|(id, _)| *id).collect(), names, on_change: Arc::new(Mutex::new(on_change)) };
        st.regs.insert(reg_id, reg);
        Ok(reg_id)
    }

    /// The watcher, its events sent to a new thread that dispatches them
    /// for as long as the hub is there.
    fn make_watcher(self: &Arc<Self>) -> Result<notify::RecommendedWatcher> {
        let (tx, rx) = mpsc::channel::<Result<notify::Event>>();
        let watcher = notify::recommended_watcher(tx)?;
        let hub = Arc::downgrade(self);
        std::thread::Builder::new()
            .name("temzdf-watchfs".into())
            .spawn(move || {
                // Ends when the watcher (and with it the sender) is dropped.
                for res in rx {
                    let Some(hub) = hub.upgrade() else { break };
                    hub.dispatch(res);
                }
            })
            .map_err(Error::io)?;
        Ok(watcher)
    }

    fn unregister(&self, id: u64) {
        let mut st = self.lock();
        let Some(reg) = st.regs.remove(&id) else { return };
        let mut gone = Vec::new();
        for d in &reg.dirs {
            let Some(dir) = st.dirs.get_mut(d) else { continue };
            dir.users -= 1;
            if dir.users == 0 {
                let dir = st.dirs.remove(d).expect("just seen");
                st.by_path.retain(|_, v| v != d);
                gone.push(dir.path);
            }
        }
        if !gone.is_empty()
            && let Some(w) = st.watcher.as_mut()
        {
            let mut paths = w.paths_mut();
            for p in &gone {
                // Already gone with the directory: nothing left to undo.
                let _ = paths.remove(p);
            }
            let _ = paths.commit();
        }
        drop(st);
        // Unlocked: the callback may own watchers, which lock on drop.
        drop(reg);
    }

    /// Call the callbacks of the files `res` is about (all of them when
    /// events were lost or the watcher failed), with the hub unlocked.
    fn dispatch(&self, res: Result<notify::Event>) {
        let calls: Vec<Callback> = {
            let st = self.lock();
            let all = || st.regs.values().map(|r| r.on_change.clone()).collect();
            match &res {
                Err(e) => {
                    eprintln!("temzdf: file watcher: {e}");
                    all()
                }
                Ok(ev) if ev.need_rescan() => all(),
                Ok(ev) if ev.kind.is_access() => Vec::new(),
                Ok(ev) => {
                    let about: Vec<(FileId, &OsStr)> = ev
                        .paths
                        .iter()
                        .filter_map(|p| {
                            let (dir, name) = (p.parent()?, p.file_name()?);
                            // macOS reports real paths, which may not be
                            // the ones watched (`/private/var`, `/var`).
                            let id = st.by_path.get(dir).copied().or_else(|| temzdf_paths::file_id(dir))?;
                            Some((id, name))
                        })
                        .collect();
                    st.regs
                        .values()
                        .filter(|r| about.iter().any(|(d, n)| r.hears(*d, n)))
                        .map(|r| r.on_change.clone())
                        .collect()
                }
            }
        };
        for c in calls {
            let f = c.lock().unwrap_or_else(PoisonError::into_inner);
            f();
        }
    }
}

/// Watch `dirs` (not watched yet) at once (macOS: one restart of the
/// event stream); on failure none of them is left watched.
fn add_dirs(watcher: &mut notify::RecommendedWatcher, dirs: &[&Path]) -> Result<()> {
    let mut paths = watcher.paths_mut();
    let mut failed = None;
    for (i, d) in dirs.iter().enumerate() {
        if let Err(e) = paths.add(d, RecursiveMode::NonRecursive) {
            failed = Some((i, e));
            break;
        }
    }
    let Some((added, e)) = failed else {
        let Err(e) = paths.commit() else { return Ok(()) };
        let mut paths = watcher.paths_mut();
        for d in dirs {
            let _ = paths.remove(d);
        }
        let _ = paths.commit();
        return Err(e);
    };
    for d in &dirs[..added] {
        let _ = paths.remove(d);
    }
    let _ = paths.commit();
    Err(e)
}

/// For other crates' tests: make watching fail.
#[doc(hidden)]
pub mod testing {
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, PoisonError};

    use crate::{Error, ErrorKind};

    static FAILING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

    /// While the guard lives, watching a file under `dir` fails as if the
    /// system's limit of watches was reached.
    pub fn fail_under(dir: &Path) -> FailGuard {
        let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_owned());
        FAILING.lock().unwrap_or_else(PoisonError::into_inner).push(dir.clone());
        FailGuard(dir)
    }

    pub struct FailGuard(PathBuf);

    impl Drop for FailGuard {
        fn drop(&mut self) {
            FAILING.lock().unwrap_or_else(PoisonError::into_inner).retain(|d| *d != self.0);
        }
    }

    pub(crate) fn injected_failure(abs: &Path) -> Option<Error> {
        let failing = FAILING.lock().unwrap_or_else(PoisonError::into_inner);
        failing
            .iter()
            .any(|d| abs.starts_with(d))
            .then(|| Error::new(ErrorKind::MaxFilesWatch).add_path(abs.to_owned()))
    }
}

#[cfg(test)]
mod tests;
