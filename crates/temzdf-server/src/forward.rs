//! Talking to a running viewer: `temzdf --forward LINE:FILE doc.pdf` sends a
//! forward-search request to the viewer that has `doc.pdf` open.
//!
//! Each viewer listens on a Unix domain socket (also on Windows) at
//! `<runtime dir>/temzdf/<hash of the canonical PDF path>.sock`, the runtime
//! directory being `temzdf_protocol::runtime_dir`: `$XDG_RUNTIME_DIR`, else
//! the per-user temp dir on macOS, else `<temp dir>/temzdf-<uid>` (on Windows
//! `%LOCALAPPDATA%`). The protocol
//! is one line per request:
//! `forward\t<line>\t<column>\t<source file>\n`, answered with `ok\n`.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub use temzdf_pdfview::host::Forward;
use temzdf_protocol::Stream;

use crate::accept::{Handoff, HubHandle, ListenerId};
use crate::socket_file::{RemoveOnDrop, listen};

/// Parse `LINE[:COLUMN]:FILE` (the file may itself contain colons, not
/// a line break: the request is one line).
pub fn parse_spec(spec: &str) -> Option<Forward> {
    if spec.contains(['\n', '\r']) {
        return None;
    }
    let (line, rest) = spec.split_once(':')?;
    let line = line.parse().ok()?;
    let (column, file) = match rest.split_once(':') {
        Some((c, f)) if c.parse::<u32>().is_ok() && !f.is_empty() => (c.parse().ok()?, f),
        _ => (0, rest),
    };
    (!file.is_empty()).then(|| Forward { file: PathBuf::from(file), line, column })
}

fn encode(req: &Forward) -> String {
    format!("forward\t{}\t{}\t{}\n", req.line, req.column, req.file.display())
}

fn decode(line: &str) -> Option<Forward> {
    let mut it = line.trim_end_matches('\n').splitn(4, '\t');
    if it.next()? != "forward" {
        return None;
    }
    let line = it.next()?.parse().ok()?;
    let column = it.next()?.parse().ok()?;
    let file = PathBuf::from(it.next()?);
    Some(Forward { file, line, column })
}

/// The socket a viewer of `pdf` listens on.
pub fn socket_path(pdf: &Path) -> PathBuf {
    // FNV-1a: a stable hash, so every build of temzdf agrees on socket names.
    let hash = temzdf_texteditor::fnv1a(crate::paths::canonical(pdf).as_os_str().as_encoded_bytes().iter().copied());
    temzdf_protocol::runtime_dir().join("temzdf").join(format!("{hash}.sock"))
}

/// Send a request to the viewer of `pdf`. `Ok(false)` when no viewer is running.
pub fn send_forward(pdf: &Path, req: &Forward) -> std::io::Result<bool> {
    send_to(&socket_path(pdf), req)
}

fn send_to(socket: &Path, req: &Forward) -> std::io::Result<bool> {
    let Ok(mut stream) = Stream::connect(socket) else { return Ok(false) };
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.write_all(encode(req).as_bytes())?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply)?;
    Ok(reply.trim() == "ok")
}

/// A forward-search socket the session's accept hub listens on; dropped,
/// the hub closes it and its file is removed (if it is still this one).
pub struct Server {
    hub: HubHandle,
    id: ListenerId,
    file: RemoveOnDrop,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.hub.remove(self.id);
    }
}

impl Server {
    /// The periodic check (`Session::serve_free_forward_sockets`): a
    /// socket whose file went (a cleaner of the runtime directory) is made
    /// again, so that `temzdf --forward` finds it; false when it cannot
    /// be, or another viewer made one there meanwhile: the socket is the
    /// other's, this one is to be dropped and wait until it is free, as
    /// [`serve_if_free`] does.
    pub fn keep(&mut self) -> bool {
        if self.file.still_ours() {
            return true;
        }
        let path = self.file.path().to_owned();
        if path.symlink_metadata().is_ok() {
            return false;
        }
        let made = path.parent().map_or(Ok(()), temzdf_protocol::private_dir).and_then(|()| listen(&path));
        match made.and_then(|(listener, file)| self.hub.replace(self.id, listener).map(|()| file)) {
            Ok(file) => {
                self.file = file;
                true
            }
            Err(_) => false,
        }
    }
}

/// How long a request waits for the viewer's answer.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);

/// How long one connection may take to send its request (others wait).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Where requests go: false once nobody listens any more.
type Deliver = Arc<dyn Fn(Forward) -> bool + Send + Sync>;

/// Listen for requests about `pdf` on `hub`, handing them to `deliver` (which
/// returns false once nobody listens any more). Another live viewer of the
/// same file keeps its socket (an error here); a stale socket left by a
/// crashed viewer is replaced.
pub fn serve(
    hub: &HubHandle,
    pdf: &Path,
    deliver: impl Fn(Forward) -> bool + Send + Sync + 'static,
) -> std::io::Result<Server> {
    serve_at(hub, socket_path(pdf), Arc::new(deliver))
}

/// [`serve`] once no socket is there any more (the viewer that had it
/// closed the file): `None` while one is. Cheap enough to ask every few
/// seconds; never connects to a live viewer (that would hold its listener
/// up for a request timeout).
pub fn serve_if_free(
    hub: &HubHandle,
    pdf: &Path,
    deliver: impl Fn(Forward) -> bool + Send + Sync + 'static,
) -> Option<Server> {
    serve_if_free_at(hub, socket_path(pdf), Arc::new(deliver))
}

fn serve_if_free_at(hub: &HubHandle, path: PathBuf, deliver: Deliver) -> Option<Server> {
    if path.symlink_metadata().is_ok() {
        return None;
    }
    serve_at(hub, path, deliver).ok()
}

fn serve_at(hub: &HubHandle, path: PathBuf, deliver: Deliver) -> std::io::Result<Server> {
    if let Some(dir) = path.parent() {
        temzdf_protocol::private_dir(dir)?;
    }
    if Stream::connect(&path).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, "another viewer has this file open"));
    }
    let _ = std::fs::remove_file(&path);
    let (listener, file) = listen(&path)?;
    // On the hub's worker thread, one request after another.
    let handle = Arc::new(move |stream: Stream| answer(&stream, &*deliver));
    let id = hub.add(listener, "a forward-search socket", Handoff::Worker(handle))?;
    Ok(Server { hub: hub.clone(), id, file })
}

/// Read one request from `stream`, hand it to `deliver` and answer.
fn answer(mut stream: &Stream, deliver: &dyn Fn(Forward) -> bool) {
    // A client that sends nothing must not hold the others up.
    let _ = stream.set_read_timeout(Some(REQUEST_TIMEOUT));
    let _ = stream.set_write_timeout(Some(REQUEST_TIMEOUT));
    let mut line = String::new();
    let ok = BufReader::new(stream).read_line(&mut line).is_ok();
    let reply = match decode(&line).filter(|_| ok) {
        Some(req) => {
            if !deliver(req) {
                return;
            }
            "ok\n"
        }
        None => "error\n",
    };
    let _ = stream.write_all(reply.as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::accept::Hub;

    #[test]
    fn parse_specs() {
        let r = parse_spec("12:main.tex").unwrap();
        assert_eq!((r.line, r.column, r.file.to_str().unwrap()), (12, 0, "main.tex"));
        let r = parse_spec("12:5:/a/b:c.tex").unwrap();
        assert_eq!((r.line, r.column, r.file.to_str().unwrap()), (12, 5, "/a/b:c.tex"));
        assert!(parse_spec("x:main.tex").is_none());
        assert!(parse_spec("3:").is_none());
        assert!(parse_spec("3:a\nb.tex").is_none(), "a line break would cut the request");
        let req = Forward { file: "a b.tex".into(), line: 3, column: 1 };
        assert_eq!(decode(&encode(&req)), Some(req));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri isolates the file system (canonicalize, the runtime directory)")]
    fn socket_names_stay_as_they_were() {
        // Viewers of other builds must find each other: the name is the
        // FNV-1a of the canonical (here: absolute, missing) path (on
        // Windows it is on the current drive, so another hash).
        let socket = socket_path(Path::new("/nonexistent-temzdf/doc.pdf"));
        #[cfg(unix)]
        assert_eq!(socket.file_name().unwrap(), "3af4a6028ebd1343.sock");
        assert_eq!(socket.parent().unwrap(), temzdf_protocol::runtime_dir().join("temzdf"));
    }

    /// A private directory for a test's socket (`temzdf/doc.sock` in
    /// it), so tests never touch a real viewer's.
    fn test_dir(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("temzdf-ipc-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Requests delivered into a channel.
    fn into(tx: std::sync::mpsc::Sender<Forward>) -> Deliver {
        Arc::new(move |r| tx.send(r).is_ok())
    }

    const WAIT: Duration = Duration::from_secs(10);

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn round_trip_through_the_socket() {
        let dir = test_dir("test");
        let socket = dir.join("temzdf").join("doc.sock");
        let hub = Hub::start().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let server = serve_at(&hub.handle(), socket.clone(), into(tx)).unwrap();
        assert!(serve_at(&hub.handle(), socket.clone(), Arc::new(|_| true)).is_err(), "second viewer");
        let req = Forward { file: "main.tex".into(), line: 42, column: 0 };
        assert!(send_to(&socket, &req).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), req);
        // A client that connects and sends nothing does not hold others up:
        // while it stays connected, the next one is answered (once its
        // REQUEST_TIMEOUT ran out; no wall-clock bound here, CI machines
        // are slow, but the patient reply's own timeout is far above it).
        let _silent = Stream::connect(&socket).unwrap();
        assert!(send_to_patiently(&socket, &req));
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), req);
        drop(server);
        assert!(!send_to(&socket, &req).unwrap(), "socket removed");
        // The hub let it go: the delivery function (and its sender) is gone.
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected));
        // Opening and closing documents leaves nothing behind.
        for _ in 0..3 {
            drop(serve_at(&hub.handle(), socket.clone(), Arc::new(|_| true)).unwrap());
        }
        assert_eq!(hub.handle().listeners(), 0);
        drop(hub);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_second_viewer_takes_the_socket_over_once_the_first_closes() {
        let dir = test_dir("takeover");
        let socket = dir.join("temzdf").join("doc.sock");
        let hub = Hub::start().unwrap();
        let first = serve_at(&hub.handle(), socket.clone(), Arc::new(|_| true)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let second = || serve_if_free_at(&hub.handle(), socket.clone(), into(tx.clone()));
        assert!(second().is_none(), "the first has it");
        drop(first);
        let server = second().expect("free now");
        let req = Forward { file: "main.tex".into(), line: 7, column: 0 };
        assert!(send_to(&socket, &req).unwrap());
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), req);
        drop(server);
        drop(hub);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn closing_never_touches_the_socket_another_viewer_made_at_the_path() {
        let dir = test_dir("theirs");
        let socket = dir.join("temzdf").join("doc.sock");
        let hub = Hub::start().unwrap();
        let ours = serve_at(&hub.handle(), socket.clone(), Arc::new(|_| true)).unwrap();
        // A cleaner removed our file; another viewer listens there now.
        std::fs::remove_file(&socket).unwrap();
        let theirs = temzdf_protocol::Listener::bind(&socket).unwrap();
        theirs.set_nonblocking(true).unwrap();
        drop(ours);
        assert_eq!(hub.handle().listeners(), 0, "ours is closed");
        assert!(socket.symlink_metadata().is_ok(), "their file stays");
        assert!(
            matches!(theirs.accept(), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
            "nobody connected to them"
        );
        drop(hub);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_socket_whose_file_went_is_made_again() {
        let dir = test_dir("remade");
        let socket = dir.join("temzdf").join("doc.sock");
        let hub = Hub::start().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let mut server = serve_at(&hub.handle(), socket.clone(), into(tx)).unwrap();
        assert!(server.keep(), "still ours");
        let req = Forward { file: "main.tex".into(), line: 3, column: 0 };
        for _ in 0..2 {
            // A cleaner of the runtime directory removed it (the
            // directory too).
            std::fs::remove_dir_all(socket.parent().unwrap()).unwrap();
            assert!(!send_to(&socket, &req).unwrap(), "unreachable");
            assert!(server.keep(), "made again");
            assert_eq!(hub.handle().listeners(), 1, "in place of the old one");
            assert!(send_to(&socket, &req).unwrap());
            assert_eq!(rx.recv_timeout(WAIT).unwrap(), req);
        }
        drop(server);
        assert!(socket.symlink_metadata().is_err(), "the file made again is ours: removed");
        drop(hub);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_socket_another_viewer_took_meanwhile_is_given_up() {
        let dir = test_dir("given-up");
        let socket = dir.join("temzdf").join("doc.sock");
        let hub = Hub::start().unwrap();
        let mut ours = serve_at(&hub.handle(), socket.clone(), Arc::new(|_| true)).unwrap();
        std::fs::remove_file(&socket).unwrap();
        // Another session saw the path free and took it.
        let other = Hub::start().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let theirs = serve_if_free_at(&other.handle(), socket.clone(), into(tx)).expect("free");
        assert!(!ours.keep(), "given up");
        drop(ours);
        assert_eq!(hub.handle().listeners(), 0);
        let req = Forward { file: "main.tex".into(), line: 5, column: 0 };
        assert!(send_to(&socket, &req).unwrap());
        assert_eq!(rx.recv_timeout(WAIT).unwrap(), req, "requests reach the other");
        drop(theirs);
        drop((hub, other));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// send_to, waiting longer for the reply than it does.
    fn send_to_patiently(socket: &Path, req: &Forward) -> bool {
        let mut stream = Stream::connect(socket).unwrap();
        stream.set_read_timeout(Some(REQUEST_TIMEOUT * 15)).unwrap();
        stream.write_all(encode(req).as_bytes()).unwrap();
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).unwrap();
        reply.trim() == "ok"
    }
}
