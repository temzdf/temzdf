//! Finding the sessions: the sockets in [`crate::sessions_dir`] and what
//! their servers say about themselves (clients and the server share this).

use std::io;
use std::path::Path;
use std::time::Duration;

use crate::{ClientMsg, ServerMsg, SessionInfo, Stream, VERSION};

/// Is a session with this socket alive? Stale sockets are removed
/// ([`remove_if_stale`]).
pub fn probe(socket: &Path) -> Option<SessionInfo> {
    match probe_detail(socket) {
        Probe::Info(info) => Some(info),
        _ => None,
    }
}

/// [`probe`] that never removes anything: for a client waiting for the
/// server it started, which does not answer until it has set up (another
/// client's [`probe`] holds the session's lock while it removes a socket,
/// so that server's is kept; this one keeps out of the way all the same).
pub fn probe_without_cleanup(socket: &Path) -> Option<SessionInfo> {
    match ask(socket, Duration::from_secs(2)) {
        Probe::Info(info) => Some(info),
        _ => None,
    }
}

/// What a session's socket said to [`probe_detail`].
#[derive(Debug)]
pub enum Probe {
    Info(SessionInfo),
    /// It answered in a form this version does not understand: a server of
    /// another temzdf version.
    Other,
    /// It took the connection but did not answer in time: busy (its main
    /// loop held up), not necessarily another version.
    NoAnswer,
    /// Nothing listens (a stale socket is removed if no server holds its
    /// session's lock and its lock file is there: [`remove_if_stale`]).
    Gone,
}

/// [`probe`], telling a server that did not answer in time from one that
/// answered in another form.
pub fn probe_detail(socket: &Path) -> Probe {
    probe_within(socket, Duration::from_secs(2))
}

fn probe_within(socket: &Path, timeout: Duration) -> Probe {
    let answer = ask(socket, timeout);
    if !matches!(answer, Probe::Info(_)) && Stream::connect(socket).is_err() {
        return match remove_if_stale(socket, || {}) {
            Stale::Kept => answer,
            Stale::Removed | Stale::CannotTell => Probe::Gone,
        };
    }
    answer
}

/// What the server at `socket` says about itself.
fn ask(socket: &Path, timeout: Duration) -> Probe {
    let Ok(mut s) = Stream::connect(socket) else { return Probe::Gone };
    if s.set_read_timeout(Some(timeout)).is_err() || crate::send(&mut s, &ClientMsg::Info { version: VERSION }).is_err()
    {
        return Probe::Other;
    }
    match crate::recv::<ServerMsg>(&mut s) {
        Ok(Some(ServerMsg::Info(info))) => Probe::Info(info),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Probe::NoAnswer,
        _ => Probe::Other,
    }
}

/// What [`remove_if_stale`] did.
#[derive(Debug, PartialEq)]
enum Stale {
    Removed,
    /// A server holds the session's lock (starting: locked, maybe bound,
    /// not answering yet), or something accepts on the socket after all.
    Kept,
    /// Its lock file is not there (or cannot be opened): whether a server
    /// holds the lock cannot be told, as a live server may hold the lock of
    /// a file removed since. Left for the next server of that name, which
    /// removes it once it holds the lock (`claim_socket` in
    /// `crates/temzdf-server/src/daemon.rs`).
    CannotTell,
}

/// Remove the socket of a session that nothing answers on, only while
/// holding the session's lock (`NAME.lock` next to it, not made here): a
/// server starting meanwhile waits for it (`lock_held_briefly` in
/// `crates/temzdf-server/src/daemon.rs`) and binds after, so its socket is
/// never the one removed. `before_removing` runs while the lock is held,
/// right before the removal (tests put a starting server there).
fn remove_if_stale(socket: &Path, before_removing: impl FnOnce()) -> Stale {
    let lock = match session_lock(socket) {
        Lock::Held => return Stale::Kept,
        Lock::CannotTell => return Stale::CannotTell,
        Lock::Taken(lock) => lock,
    };
    if Stream::connect(socket).is_ok() {
        return Stale::Kept;
    }
    before_removing();
    let _ = std::fs::remove_file(socket);
    drop(lock);
    Stale::Removed
}

/// Whether a server holds the lock of session `name` (it may be starting:
/// locked, not listening yet). A missing lock file counts as not held.
pub fn name_locked(name: &str) -> bool {
    crate::socket_path(name).is_ok_and(|s| matches!(session_lock(&s), Lock::Held))
}

/// The lock of the session whose socket is `socket`, as [`session_lock`]
/// finds it.
enum Lock {
    /// A server holds it.
    Held,
    /// Nobody did: taken here, held until this file is dropped.
    Taken(std::fs::File),
    /// No lock file (or it cannot be opened or locked).
    CannotTell,
}

/// Try to take the lock of the session whose socket is `socket`
/// (`NAME.lock` next to it), never making its file.
fn session_lock(socket: &Path) -> Lock {
    let Ok(f) = std::fs::OpenOptions::new().write(true).open(socket.with_extension("lock")) else {
        return Lock::CannotTell;
    };
    match f.try_lock() {
        Ok(()) => Lock::Taken(f),
        Err(std::fs::TryLockError::WouldBlock) => Lock::Held,
        Err(std::fs::TryLockError::Error(_)) => Lock::CannotTell,
    }
}

/// Every live session, by name.
pub fn list() -> io::Result<Vec<SessionInfo>> {
    Ok(list_all()?.sessions)
}

/// The live sessions, as [`list_all`] finds them.
#[derive(Debug, Default)]
pub struct Listing {
    /// Sessions of this version, by name.
    pub sessions: Vec<SessionInfo>,
    /// Names of live sessions that answered in a form this version does not
    /// understand (servers of another temzdf version).
    pub other: Vec<String>,
    /// Names of live sessions that did not answer in time (busy).
    pub silent: Vec<String>,
}

impl Listing {
    /// Every name in use.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.sessions.iter().map(|i| i.name.as_str()).chain(self.other.iter().chain(&self.silent).map(String::as_str))
    }
}

/// Every live session: those that answered, those of another version, and
/// those that did not answer in time.
pub fn list_all() -> io::Result<Listing> {
    let dir = crate::sessions_dir()?;
    let mut out = Listing::default();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "sock") {
            continue;
        }
        let name = || path.file_stem().map(|n| n.to_string_lossy().into_owned());
        match probe_detail(&path) {
            Probe::Info(info) => out.sessions.push(info),
            Probe::Other => out.other.extend(name()),
            Probe::NoAnswer => out.silent.extend(name()),
            Probe::Gone => {}
        }
    }
    out.sessions.sort_by(|a, b| a.name.cmp(&b.name));
    out.other.sort();
    out.silent.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether something is at `path` (`exists` follows links, and Windows
    /// cannot follow its AF_UNIX sockets).
    fn there(path: &Path) -> bool {
        path.symlink_metadata().is_ok()
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_server_too_busy_to_answer_is_not_another_version() {
        let dir = std::env::temp_dir().join(format!("temzdf-probe-busy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Takes connections (the kernel's backlog) and never answers.
        let busy = dir.join("busy.sock");
        let _listener = crate::Listener::bind(&busy).unwrap();
        assert!(matches!(probe_within(&busy, Duration::from_millis(100)), Probe::NoAnswer));
        assert!(there(&busy));
        // Answers with something else: another version.
        let other = dir.join("other.sock");
        let listener = crate::Listener::bind(&other).unwrap();
        // (Kept listening: a socket nothing listens on is stale.)
        let _kept = listener.try_clone().unwrap();
        std::thread::spawn(move || {
            let mut s = listener.accept().unwrap();
            let mut len = [0u8; 4];
            std::io::Read::read_exact(&mut s, &mut len).unwrap();
            std::io::Write::write_all(&mut s, &[3, 0, 0, 0, 0xff, 0xff, 0xff]).unwrap();
        });
        assert!(matches!(probe_within(&other, Duration::from_secs(5)), Probe::Other));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn probing_keeps_the_socket_of_a_session_whose_lock_is_held() {
        let dir = std::env::temp_dir().join(format!("temzdf-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        // A socket nothing answers on (its listener gone).
        drop(crate::Listener::bind(&socket).unwrap());
        let lock = std::fs::File::create(socket.with_extension("lock")).unwrap();
        lock.lock().unwrap();
        assert!(probe(&socket).is_none());
        assert!(there(&socket), "its server holds the lock: starting, not stale");
        drop(lock);
        assert!(probe(&socket).is_none());
        assert!(!there(&socket), "stale");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A server starting for the session of `socket` while a client removes
    /// its stale socket: `remove_if_stale`, with a server that takes the
    /// lock (waiting for it, as `lock_held_briefly` in temzdf-server's
    /// `daemon.rs` does), removes what is at the path and binds, started
    /// between the client's check and its removal. Its socket must
    /// survive, with or without a lock file left by an earlier session.
    fn a_server_starting_during_a_probe(name: &str, lock_file_there: bool) {
        let dir = std::env::temp_dir().join(format!("temzdf-probe-race-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        let lock_path = socket.with_extension("lock");
        // Stale: nothing listens on it.
        drop(crate::Listener::bind(&socket).unwrap());
        if lock_file_there {
            std::fs::File::create(&lock_path).unwrap();
        }
        let mut server = None;
        let result = remove_if_stale(&socket, || {
            let (bound_tx, bound_rx) = std::sync::mpsc::channel();
            let (socket, lock_path) = (socket.clone(), lock_path.clone());
            server = Some(std::thread::spawn(move || {
                let lock =
                    std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&lock_path).unwrap();
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while let Err(std::fs::TryLockError::WouldBlock) = lock.try_lock() {
                    assert!(std::time::Instant::now() < deadline, "the client kept the lock");
                    std::thread::sleep(Duration::from_millis(5));
                }
                let _ = std::fs::remove_file(&socket);
                let listener = crate::Listener::bind(&socket).unwrap();
                let _ = bound_tx.send(());
                (lock, listener)
            }));
            // The server, if it can, binds before the client goes on.
            let _ = bound_rx.recv_timeout(Duration::from_millis(300));
        });
        match server {
            Some(server) => {
                assert_eq!(result, Stale::Removed);
                let _held = server.join().unwrap();
                assert!(Stream::connect(&socket).is_ok(), "the starting server's socket survives");
            }
            None => {
                assert!(!lock_file_there, "a stale socket whose lock file is there is removed");
                assert_eq!(result, Stale::CannotTell);
                assert!(there(&socket), "no lock file: nothing removed");
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_stale_socket_is_removed_only_while_its_sessions_lock_is_held() {
        a_server_starting_during_a_probe("lock", true);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn probing_without_cleanup_removes_nothing() {
        let dir = std::env::temp_dir().join(format!("temzdf-probe-only-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        // Stale, its lock file there and free: `probe` would remove it.
        drop(crate::Listener::bind(&socket).unwrap());
        std::fs::File::create(socket.with_extension("lock")).unwrap();
        assert!(probe_without_cleanup(&socket).is_none());
        assert!(there(&socket));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_stale_socket_without_a_lock_file_is_kept() {
        a_server_starting_during_a_probe("nolock", false);
    }
}
