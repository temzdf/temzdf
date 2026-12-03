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
//! directory and name they carry. The directories' parents are watched
//! too (shared and counted the same way): a directory removed or renamed
//! away (`rm -rf build`, `mv build build.old`) is watched again once it is
//! made again, waited for in its nearest ancestor that is there when its
//! parents went with it. It is always unwatched and watched again then,
//! never kept for looking the same (a directory made again can have the
//! inode number of the one removed). Whenever that happens, the other
//! directories the same files are watched through are looked at too, and
//! those gone or with another identity are watched again as well: Windows
//! does not report a watched directory's own removal, so a parent removed
//! with the directory is heard of only through the directory.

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
/// the file (its modification time) before reloading. When the file's
/// directory was removed or renamed away and is made again, it is watched
/// again and `on_change` is called once, for what was written before.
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

/// A directory watched, the hub's own key for it: the same while the
/// directory is watched, whatever happens to the directory (its identity
/// changes when it is made again).
type DirKey = u64;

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
    dirs: HashMap<DirKey, Dir>,
    /// The directories' paths given to the watcher, to route events.
    by_path: HashMap<PathBuf, DirKey>,
    /// The directories' identities, so that another path to one shares its
    /// watch, and to route events that name it otherwise (macOS reports
    /// real paths, `/private/var` for `/var`).
    by_id: HashMap<FileId, DirKey>,
    next_dir: DirKey,
    regs: HashMap<u64, Reg>,
    next_id: u64,
    /// Tests: the removals and renames naming these paths are dropped, as
    /// Windows drops a watched directory's own.
    #[cfg(test)]
    deaf_to: Vec<PathBuf>,
}

/// A directory watched: one with watched files in it, or the parent of
/// one (its anchor), where it is seen going and coming back.
struct Dir {
    /// The path given to the watcher (canonical).
    path: PathBuf,
    /// Its identity when it was watched.
    id: FileId,
    /// Registrations holding it (each once, for its files or names).
    holders: usize,
}

/// A registration: the files of one [`watch_file`].
struct Reg {
    /// The path given (absolute), planned again when what it is in changes.
    abs: PathBuf,
    bound: Binding,
    on_change: Callback,
}

/// What a registration wants watched now, planned from its path
/// ([`plan`]): a file in a directory, or a name in a directory.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Want {
    /// The directory (canonical).
    dir: PathBuf,
    name: OsString,
    /// Whether case is ignored when names are compared.
    fold: bool,
    kind: WantKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WantKind {
    /// Events about file `name` in `dir` are about the registration's file.
    File,
    /// `name` made, removed or renamed in `dir` (a directory on the way to
    /// the file, or one waited for) makes the registration be watched
    /// again.
    Entry,
}

/// The directories a registration holds and what in them it listens for.
#[derive(Default)]
struct Binding {
    /// What it was made from, to see whether planning again changes it.
    plan: Vec<Want>,
    /// The directories it holds, each once.
    dirs: Vec<DirKey>,
    files: Vec<(DirKey, OsString, bool)>,
    entries: Vec<(DirKey, OsString, bool)>,
}

impl Binding {
    /// Whether an event about file `name` in directory `dir` is about one
    /// of its files.
    fn hears(&self, dir: DirKey, name: &OsStr) -> bool {
        names_match(&self.files, dir, name)
    }

    /// Whether `name` made, removed or renamed in `dir` watches it again.
    fn waits_on(&self, dir: DirKey, name: &OsStr) -> bool {
        names_match(&self.entries, dir, name)
    }
}

fn names_match(names: &[(DirKey, OsString, bool)], dir: DirKey, name: &OsStr) -> bool {
    use temzdf_paths::fold as f;
    names.iter().any(|(d, m, fold)| *d == dir && (m == name || (*fold && f(Path::new(m)) == f(Path::new(name)))))
}

/// The paths watched for a file: `abs` and, when it goes through a
/// symlink, the file the links lead to.
fn targets(abs: &Path) -> Vec<PathBuf> {
    let mut targets = vec![abs.to_owned()];
    // Canonical without Windows' `\\?\` (`dunce`).
    let real = temzdf_paths::canonical(abs);
    if real != abs {
        targets.push(real);
    }
    targets
}

/// What watching `abs` takes now, for each of its [`targets`]: when its
/// directory is there, the directory's name in its parent (and the name of
/// the path as given in its own parent, when that goes through a symlink),
/// then the file in the directory; when it is not, the first missing
/// directory's name in the nearest ancestor that is there, to step down
/// once it is made. Names in parents come first: watched first, they see
/// the directory replaced while it is being watched.
fn plan(abs: &Path) -> Vec<Want> {
    let mut entries = Vec::new();
    let mut files = Vec::new();
    let mut entry = |dir: PathBuf, name: &OsStr| {
        let w = Want { fold: temzdf_paths::fs_ignores_case(&dir), dir, name: name.to_owned(), kind: WantKind::Entry };
        if !entries.contains(&w) {
            entries.push(w);
        }
    };
    for t in targets(abs) {
        let (Some(name), Some(parent)) = (t.file_name(), t.parent()) else { continue };
        let dir = temzdf_paths::canonical(parent);
        if temzdf_paths::file_id(&dir).is_some() {
            for d in [dir.as_path(), parent] {
                if let (Some(n), Some(up)) = (d.file_name(), d.parent()) {
                    entry(temzdf_paths::canonical(up), n);
                }
            }
            let w = Want { fold: temzdf_paths::fs_ignores_case(&t), dir, name: name.to_owned(), kind: WantKind::File };
            if !files.contains(&w) {
                files.push(w);
            }
            continue;
        }
        let mut missing = parent;
        while let Some(up) = missing.parent() {
            let up_real = temzdf_paths::canonical(up);
            if temzdf_paths::file_id(&up_real).is_some() {
                if let Some(n) = missing.file_name() {
                    entry(up_real, n);
                }
                break;
            }
            missing = up;
        }
    }
    entries.extend(files);
    entries
}

impl State {
    /// The directory watched at `dir`, or with its identity.
    fn key_of(&self, dir: &Path) -> Option<DirKey> {
        self.by_path.get(dir).copied().or_else(|| self.by_id.get(&temzdf_paths::file_id(dir)?).copied())
    }

    fn insert_dir(&mut self, path: PathBuf, id: FileId) -> DirKey {
        let key = self.next_dir;
        self.next_dir += 1;
        self.by_path.insert(path.clone(), key);
        self.by_id.insert(id, key);
        self.dirs.insert(key, Dir { path, id, holders: 0 });
        key
    }

    /// Forget directory `key`; returns its path to unwatch.
    fn forget(&mut self, key: DirKey) -> Option<PathBuf> {
        let d = self.dirs.remove(&key)?;
        if self.by_path.get(&d.path) == Some(&key) {
            self.by_path.remove(&d.path);
        }
        if self.by_id.get(&d.id) == Some(&key) {
            self.by_id.remove(&d.id);
        }
        Some(d.path)
    }

    /// Hold what `plan` wants among the directories watched.
    fn bind(&mut self, plan: &[Want]) -> Binding {
        let mut b = Binding { plan: plan.to_vec(), ..Binding::default() };
        for w in plan {
            let Some(key) = self.key_of(&w.dir) else { continue };
            if !b.dirs.contains(&key) {
                b.dirs.push(key);
                self.dirs.get_mut(&key).expect("keyed").holders += 1;
            }
            let names = match w.kind {
                WantKind::File => &mut b.files,
                WantKind::Entry => &mut b.entries,
            };
            names.push((key, w.name.clone(), w.fold));
        }
        b
    }

    /// Let go of what `b` holds; returns the paths no longer held, to
    /// unwatch.
    fn release(&mut self, b: &Binding) -> Vec<PathBuf> {
        let mut gone = Vec::new();
        for k in &b.dirs {
            let Some(d) = self.dirs.get_mut(k) else { continue };
            d.holders -= 1;
            if d.holders == 0 {
                gone.extend(self.forget(*k));
            }
        }
        gone
    }

    /// Unwatch `unwatch`, then watch `add` (macOS: one restart of the
    /// event stream); returns how watching each of `add` went.
    fn apply(&mut self, unwatch: &[PathBuf], add: &[PathBuf]) -> Vec<Result<()>> {
        let Some(watcher) = self.watcher.as_mut() else {
            return add.iter().map(|_| Err(Error::generic("no file watcher"))).collect();
        };
        if unwatch.is_empty() && add.is_empty() {
            return Vec::new();
        }
        let mut paths = watcher.paths_mut();
        for p in unwatch {
            // Already gone with the directory, or notify let it go on its
            // parent's event: nothing left to undo.
            let _ = paths.remove(p);
        }
        let mut results: Vec<Result<()>> = add.iter().map(|p| paths.add(p, RecursiveMode::NonRecursive)).collect();
        if let Err(e) = paths.commit() {
            let mut paths = watcher.paths_mut();
            for (p, r) in add.iter().zip(&mut results) {
                if r.is_ok() {
                    let _ = paths.remove(p);
                    *r = Err(Error::generic(&e.to_string()).add_path(p.clone()));
                }
            }
            let _ = paths.commit();
        }
        results
    }

    /// Watch again what registrations `regs` (and those holding `stale`)
    /// want, after unwatching and forgetting the directories `stale`, and
    /// those of the directories they hold that are no longer there or have
    /// another identity now: directories `stale` are watched again whether
    /// or not they look the same (a directory made again may have the
    /// identity of the one removed, and the watch may follow one renamed
    /// away); another identity only adds to them. Planned from their
    /// paths: what is missing is waited for in its nearest ancestor, and
    /// after each watch the plan is made again, so that what was made
    /// meanwhile (a directory waited for, the next one of `mkdir -p`) is
    /// watched in the next round. Returns the registrations watched again,
    /// and what could not be watched.
    fn rebind(&mut self, regs: &[u64], stale: &[DirKey]) -> (Vec<u64>, Vec<(PathBuf, Error)>) {
        let mut regs = regs.to_vec();
        let mut stale = stale.to_vec();
        loop {
            for (id, r) in &self.regs {
                if r.bound.dirs.iter().any(|d| stale.contains(d)) {
                    regs.push(*id);
                }
            }
            regs.sort_unstable();
            regs.dedup();
            regs.retain(|id| self.regs.contains_key(id));
            // A directory they hold that is gone or another one now went
            // unheard (Windows does not report a watched directory's own
            // removal, so its parent's watch can be the old one's): stale
            // too, and so are the registrations holding it.
            let mut more: Vec<DirKey> = regs
                .iter()
                .flat_map(|id| &self.regs[id].bound.dirs)
                .copied()
                .filter(|k| !stale.contains(k))
                .filter(|k| self.dirs.get(k).is_some_and(|d| temzdf_paths::file_id(&d.path) != Some(d.id)))
                .collect();
            if more.is_empty() {
                break;
            }
            more.sort_unstable();
            more.dedup();
            stale.extend(more);
        }
        let mut unwatch: Vec<PathBuf> = stale.iter().filter_map(|k| self.forget(*k)).collect();
        let mut errors = Vec::new();
        let mut todo: Vec<(u64, Vec<Want>)> = regs.iter().map(|id| (*id, plan(&self.regs[id].abs))).collect();
        // A step down per round at most: as many as the deepest path has
        // parts, and one more to see that nothing changed.
        let rounds = regs.iter().map(|id| self.regs[id].abs.components().count()).max().unwrap_or(0) + 2;
        for _ in 0..rounds {
            if todo.is_empty() {
                break;
            }
            let mut add: Vec<PathBuf> = Vec::new();
            for w in todo.iter().flat_map(|(_, plan)| plan) {
                if self.key_of(&w.dir).is_none() && !add.contains(&w.dir) {
                    add.push(w.dir.clone());
                }
            }
            let results = self.apply(&unwatch, &add);
            unwatch.clear();
            let mut made = Vec::new();
            for (path, res) in add.into_iter().zip(results) {
                if let Err(e) = res {
                    errors.push((path, e));
                    continue;
                }
                // Watched first, then looked at: gone meanwhile, it is
                // waited for in the next round.
                match temzdf_paths::file_id(&path) {
                    Some(id) => made.push(self.insert_dir(path, id)),
                    None => {
                        unwatch.push(path.clone());
                        errors.push((path.clone(), Error::path_not_found().add_path(path)));
                    }
                }
            }
            // Everything held anew before anything is let go: a directory
            // one lets go and another wants stays watched.
            let mut old = Vec::new();
            for (id, plan) in &todo {
                let bound = self.bind(plan);
                old.push(std::mem::replace(&mut self.regs.get_mut(id).expect("kept").bound, bound));
            }
            for b in &old {
                unwatch.extend(self.release(b));
            }
            for k in made {
                if self.dirs.get(&k).is_some_and(|d| d.holders == 0) {
                    unwatch.extend(self.forget(k));
                }
            }
            todo.retain_mut(|(id, plan)| {
                let now = crate::plan(&self.regs[id].abs);
                let changed = now != *plan;
                *plan = now;
                changed
            });
        }
        self.apply(&unwatch, &[]);
        (regs, errors)
    }

    /// What event `ev` asks for: the registrations whose files it is about,
    /// those to watch again, and the directories watched it says were
    /// removed or renamed (or made again).
    fn route(&self, ev: &notify::Event) -> (Vec<u64>, Vec<u64>, Vec<DirKey>) {
        use notify::EventKind as K;
        // A name made, removed or renamed: a directory watched or waited
        // for by that name may be another one now.
        let comes_or_goes =
            matches!(ev.kind, K::Create(_) | K::Remove(_) | K::Modify(notify::event::ModifyKind::Name(_)) | K::Any);
        let (mut heard, mut rebind, mut stale) = (Vec::new(), Vec::new(), Vec::new());
        for p in &ev.paths {
            // The directory itself (inotify: removed or renamed away, with
            // no name) or its name in its parent.
            if comes_or_goes && let Some(&k) = self.by_path.get(p) {
                stale.push(k);
            }
            let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else { continue };
            let Some(key) = self.key_of(dir) else { continue };
            for (id, r) in &self.regs {
                if r.bound.hears(key, name) {
                    heard.push(*id);
                }
                if comes_or_goes && r.bound.waits_on(key, name) {
                    rebind.push(*id);
                }
            }
        }
        (heard, rebind, stale)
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
        for t in targets(abs) {
            let Some(parent) = t.parent() else { continue };
            let dir = temzdf_paths::canonical(parent);
            if temzdf_paths::file_id(&dir).is_none() {
                return Err(Error::path_not_found().add_path(dir));
            }
        }
        let mut st = self.lock();
        if st.watcher.is_none() {
            st.watcher = Some(self.make_watcher()?);
            st.watchers_made += 1;
        }
        let id = st.next_id;
        st.next_id += 1;
        let reg = Reg { abs: abs.to_owned(), bound: Binding::default(), on_change: Arc::new(Mutex::new(on_change)) };
        st.regs.insert(id, reg);
        let (_, errors) = st.rebind(&[id], &[]);
        let bound = &st.regs[&id].bound;
        if bound.files.len() >= bound.plan.iter().filter(|w| w.kind == WantKind::File).count() {
            return Ok(id);
        }
        // A directory of its files could not be watched (its parent's
        // need not be: that only watches it again once it is made again).
        let reg = st.regs.remove(&id).expect("inserted");
        let gone = st.release(&reg.bound);
        st.apply(&gone, &[]);
        let file_dirs: Vec<&Path> =
            reg.bound.plan.iter().filter(|w| w.kind == WantKind::File).map(|w| w.dir.as_path()).collect();
        drop(st);
        let e = errors.into_iter().find(|(p, _)| file_dirs.contains(&p.as_path())).map(|(_, e)| e);
        Err(e.unwrap_or_else(|| Error::path_not_found().add_path(abs.to_owned())))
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
        let gone = st.release(&reg.bound);
        st.apply(&gone, &[]);
        drop(st);
        // Unlocked: the callback may own watchers, which lock on drop.
        drop(reg);
    }

    /// Call the callbacks of the files `res` is about (all of them when
    /// events were lost or the watcher failed), with the hub unlocked;
    /// watch again what a directory removed, renamed or made affects.
    fn dispatch(&self, res: Result<notify::Event>) {
        let calls: Vec<Callback> = {
            let mut st = self.lock();
            #[cfg(test)]
            if let Ok(ev) = &res
                && matches!(
                    ev.kind,
                    notify::EventKind::Remove(_) | notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
                )
                && ev.paths.iter().any(|p| st.deaf_to.contains(p))
            {
                return;
            }
            let (mut call, rebind, stale) = match &res {
                Err(e) => {
                    eprintln!("temzdf: file watcher: {e}");
                    (st.regs.keys().copied().collect(), Vec::new(), Vec::new())
                }
                // Events were lost: whatever was removed and made again
                // is watched again.
                Ok(ev) if ev.need_rescan() => {
                    (Vec::new(), st.regs.keys().copied().collect(), st.dirs.keys().copied().collect())
                }
                Ok(ev) if ev.kind.is_access() => (Vec::new(), Vec::new(), Vec::new()),
                Ok(ev) => st.route(ev),
            };
            let (rebound, errors) = if rebind.is_empty() && stale.is_empty() {
                (Vec::new(), Vec::new())
            } else {
                st.rebind(&rebind, &stale)
            };
            for (_, e) in errors.iter().filter(|(_, e)| !matches!(e.kind, ErrorKind::PathNotFound)) {
                eprintln!("temzdf: file watcher: {e}");
            }
            // Watched again: called once, as what was written before the
            // new watch was there was heard by nobody.
            call.extend(rebound);
            call.sort_unstable();
            call.dedup();
            call.iter().filter_map(|id| st.regs.get(id)).map(|r| r.on_change.clone()).collect()
        };
        for c in calls {
            let f = c.lock().unwrap_or_else(PoisonError::into_inner);
            f();
        }
    }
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
