//! Accepting connections: one thread per session, the accept hub, waits
//! (`poll`, `WSAPoll` on Windows) on every socket the session listens on
//! (its own, `daemon.rs`, and the forward-search ones, `forward.rs`)
//! together with a wake socket, and hands each connection on: the session
//! socket's to the event loop, the forward-search ones' to one worker
//! thread that answers them in turn.
//!
//! Sockets are added, replaced (a socket made again where its file went)
//! and removed through a channel, a byte on the wake socket telling the
//! hub to look. A replaced or removed listener is closed at once, as tmux
//! does when it makes its socket again: nothing is left waiting on a
//! socket nobody can reach.

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use temzdf_protocol::{Listener, Stream};

/// The wait after the first of failed accepts in a row; it doubles with
/// each further one up to [`MAX_WAIT`] (as Go's net/http server waits).
const FIRST_WAIT: Duration = Duration::from_millis(5);
const MAX_WAIT: Duration = Duration::from_secs(1);

/// How long a listener whose accepts fail rests: a failed accept (out of
/// descriptors: the connection stays queued, and accepting again fails at
/// once) makes it wait, longer while they keep failing, so the hub does
/// not spin; only the first failure of a run is logged.
#[derive(Debug, Default)]
pub(crate) struct Backoff {
    /// The wait after the next failure; none: the last accept worked.
    next: Option<Duration>,
}

impl Backoff {
    /// An accept failed: how long to wait, and whether it is the first
    /// failure of a run (to be logged).
    pub(crate) fn failed(&mut self) -> (Duration, bool) {
        let (delay, first) = match self.next {
            None => (FIRST_WAIT, true),
            Some(d) => (d, false),
        };
        self.next = Some((delay * 2).min(MAX_WAIT));
        (delay, first)
    }

    /// An accept worked.
    pub(crate) fn succeeded(&mut self) {
        self.next = None;
    }
}

/// The log of a failed accept on `what`.
pub(crate) fn log_accept_error(what: &str, e: &io::Error) {
    eprintln!("temzdf server: cannot accept a connection on {what}: {e} (trying again)");
}

/// What the hub waits on: a listening socket (a stand-in in tests).
#[cfg(unix)]
pub(crate) trait Source: Send + std::os::fd::AsFd {
    fn accept(&self) -> io::Result<Stream>;
}

/// What the hub waits on: a listening socket (a stand-in in tests).
#[cfg(windows)]
pub(crate) trait Source: Send + std::os::windows::io::AsRawSocket {
    fn accept(&self) -> io::Result<Stream>;
}

impl Source for Listener {
    fn accept(&self) -> io::Result<Stream> {
        Listener::accept(self)
    }
}

/// Where a listener's connections go.
pub(crate) enum Handoff {
    /// Called on the hub's thread, so it must not wait (it sends the
    /// connection on); false: nobody takes them any more, the listener
    /// goes.
    Here(Box<dyn FnMut(Stream) -> bool + Send>),
    /// Called on the hub's worker thread, one connection after another.
    Worker(Arc<dyn Fn(Stream) + Send + Sync>),
}

/// A listener of the hub, to replace or remove it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ListenerId(u64);

enum Request {
    Add {
        id: ListenerId,
        source: Box<dyn Source>,
        handoff: Handoff,
        what: &'static str,
    },
    Replace {
        id: ListenerId,
        source: Box<dyn Source>,
    },
    Remove(ListenerId),
    Stop,
    #[cfg(test)]
    Count(Sender<usize>),
}

/// Asks the hub to add, replace and remove listeners; cheap to clone.
/// Once the hub stopped, requests do nothing.
#[derive(Clone)]
pub struct HubHandle {
    tx: Sender<Request>,
    /// The writing end of the wake socket (non-blocking: when it is full,
    /// the hub has a wake-up waiting already).
    wake: Arc<Stream>,
    next_id: Arc<AtomicU64>,
}

impl HubHandle {
    fn send(&self, request: Request) {
        if self.tx.send(request).is_ok() {
            let _ = (&*self.wake).write(&[1]);
        }
    }

    fn new_id(&self) -> ListenerId {
        ListenerId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Accept connections on `listener` for `handoff` (`what` names it in
    /// the log).
    pub(crate) fn add(&self, listener: Listener, what: &'static str, handoff: Handoff) -> io::Result<ListenerId> {
        listener.set_nonblocking(true)?;
        Ok(self.add_source(Box::new(listener), what, handoff))
    }

    pub(crate) fn add_source(&self, source: Box<dyn Source>, what: &'static str, handoff: Handoff) -> ListenerId {
        let id = self.new_id();
        self.send(Request::Add { id, source, handoff, what });
        id
    }

    /// Listener `id` accepts on `listener` from now on, for the same
    /// handoff; its old socket is closed. (Nothing happens if it is gone.)
    pub(crate) fn replace(&self, id: ListenerId, listener: Listener) -> io::Result<()> {
        listener.set_nonblocking(true)?;
        self.send(Request::Replace { id, source: Box::new(listener) });
        Ok(())
    }

    /// Stop listening with `id`: its socket is closed.
    pub(crate) fn remove(&self, id: ListenerId) {
        self.send(Request::Remove(id));
    }

    /// How many listeners the hub has (none once it stopped).
    #[cfg(test)]
    pub(crate) fn listeners(&self) -> usize {
        let (tx, rx) = mpsc::channel();
        self.send(Request::Count(tx));
        rx.recv_timeout(Duration::from_secs(10)).unwrap_or(0)
    }
}

/// The accept hub: its thread, stopped and joined when dropped.
pub struct Hub {
    handle: HubHandle,
    thread: Option<JoinHandle<()>>,
    /// Held by the thread while it runs.
    #[cfg(test)]
    running: std::sync::Weak<()>,
}

impl Hub {
    /// Start the hub's thread, listening on nothing yet.
    pub fn start() -> io::Result<Self> {
        let (wake_read, wake_write) = Stream::pair()?;
        wake_read.set_nonblocking(true)?;
        wake_write.set_nonblocking(true)?;
        let (tx, rx) = mpsc::channel();
        let token = Arc::new(());
        #[cfg(test)]
        let running = Arc::downgrade(&token);
        let thread = std::thread::Builder::new().name("temzdf-accept".into()).spawn(move || {
            let _token = token;
            run(&rx, &wake_read);
        })?;
        let handle = HubHandle { tx, wake: Arc::new(wake_write), next_id: Arc::new(AtomicU64::new(1)) };
        Ok(Self {
            handle,
            thread: Some(thread),
            #[cfg(test)]
            running,
        })
    }

    pub fn handle(&self) -> HubHandle {
        self.handle.clone()
    }

    /// Close every listener and wait for the thread to end (again: nothing).
    pub fn stop(&mut self) {
        if let Some(thread) = self.thread.take() {
            self.handle.send(Request::Stop);
            let _ = thread.join();
        }
    }

    /// Something that lives as long as the hub's thread.
    #[cfg(test)]
    pub(crate) fn running(&self) -> std::sync::Weak<()> {
        self.running.clone()
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Entry {
    id: ListenerId,
    source: Box<dyn Source>,
    handoff: Handoff,
    what: &'static str,
    backoff: Backoff,
    /// Left out of `poll` until then: its accepts failed.
    resting: Option<Instant>,
}

/// A connection for the worker and what to do with it.
type Job = (Stream, Arc<dyn Fn(Stream) + Send + Sync>);

/// The hub's thread: requests, then waiting, then one accept on each
/// listener that has a connection waiting.
fn run(rx: &Receiver<Request>, wake: &Stream) {
    let mut entries: Vec<Entry> = Vec::new();
    // Started at the first connection it gets; it ends when this sender
    // goes (the hub stopped).
    let mut worker: Option<Sender<Job>> = None;
    loop {
        loop {
            match rx.try_recv() {
                Ok(Request::Stop) | Err(TryRecvError::Disconnected) => return,
                Ok(request) => apply(&mut entries, request),
                Err(TryRecvError::Empty) => break,
            }
        }
        let now = Instant::now();
        let ready: Vec<usize> = (0..entries.len()).filter(|&i| entries[i].resting.is_none_or(|t| t <= now)).collect();
        let timeout = entries.iter().filter_map(|e| e.resting).filter(|&t| t > now).min().map(|t| t - now);
        let sources: Vec<&dyn Source> = ready.iter().map(|&i| &*entries[i].source).collect();
        let readable = match wait(wake, &sources, timeout) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                // Not seen; rather than spin, try again in a while.
                eprintln!("temzdf server: cannot wait for connections: {e}");
                std::thread::sleep(MAX_WAIT);
                continue;
            }
        };
        if readable.wake {
            let mut buf = [0u8; 64];
            while matches!((&*wake).read(&mut buf), Ok(n) if n > 0) {}
        }
        let mut gone = Vec::new();
        for i in readable.sources.iter().zip(&ready).filter(|(r, _)| **r).map(|(_, &i)| i) {
            let e = &mut entries[i];
            match e.source.accept() {
                Ok(stream) => {
                    e.backoff.succeeded();
                    // Accepted on a non-blocking listener, it may be one
                    // too (Windows, macOS): its readers wait.
                    if let Err(err) = stream.set_nonblocking(false) {
                        log_accept_error(e.what, &err);
                        continue;
                    }
                    match &mut e.handoff {
                        Handoff::Here(take) => {
                            if !take(stream) {
                                gone.push(e.id);
                            }
                        }
                        Handoff::Worker(handle) => hand_to_worker(&mut worker, (stream, handle.clone())),
                    }
                }
                Err(err) if matches!(err.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted) => {}
                Err(err) => {
                    let (delay, first) = e.backoff.failed();
                    if first {
                        log_accept_error(e.what, &err);
                    }
                    e.resting = Some(Instant::now() + delay);
                }
            }
        }
        entries.retain(|e| !gone.contains(&e.id));
    }
}

fn apply(entries: &mut Vec<Entry>, request: Request) {
    match request {
        Request::Add { id, source, handoff, what } => {
            entries.push(Entry { id, source, handoff, what, backoff: Backoff::default(), resting: None });
        }
        Request::Replace { id, source } => {
            if let Some(e) = entries.iter_mut().find(|e| e.id == id) {
                // The old socket is closed here.
                drop(std::mem::replace(&mut e.source, source));
                (e.backoff, e.resting) = (Backoff::default(), None);
            }
        }
        Request::Remove(id) => entries.retain(|e| e.id != id),
        Request::Stop => {}
        #[cfg(test)]
        Request::Count(tx) => {
            let _ = tx.send(entries.len());
        }
    }
}

/// Give the worker a connection, starting it if there is none (or it
/// could not be started before: then it is tried again).
fn hand_to_worker(worker: &mut Option<Sender<Job>>, job: Job) {
    let job = match worker {
        Some(tx) => match tx.send(job) {
            Ok(()) => return,
            Err(mpsc::SendError(job)) => job,
        },
        None => job,
    };
    let (tx, jobs) = mpsc::channel::<Job>();
    let started = std::thread::Builder::new().name("temzdf-ipc".into()).spawn(move || {
        for (stream, handle) in jobs {
            handle(stream);
        }
    });
    match started {
        Ok(_) => {
            let _ = tx.send(job);
            *worker = Some(tx);
        }
        Err(e) => {
            eprintln!("temzdf server: cannot start a thread for forward searches: {e}");
            *worker = None;
        }
    }
}

/// What `wait` found readable.
struct Readable {
    wake: bool,
    sources: Vec<bool>,
}

/// Wait until the wake socket or one of `sources` is readable, or
/// `timeout` passed (none: no limit).
#[cfg(unix)]
fn wait(wake: &Stream, sources: &[&dyn Source], timeout: Option<Duration>) -> io::Result<Readable> {
    use rustix::event::{PollFd, PollFlags, Timespec, poll};
    use std::os::fd::AsFd;
    let mut fds = Vec::with_capacity(sources.len() + 1);
    fds.push(PollFd::from_borrowed_fd(wake.as_fd(), PollFlags::IN));
    fds.extend(sources.iter().map(|s| PollFd::from_borrowed_fd(s.as_fd(), PollFlags::IN)));
    let timeout = timeout
        .map(|d| Timespec { tv_sec: d.as_secs().try_into().unwrap_or(i64::MAX), tv_nsec: d.subsec_nanos().into() });
    poll(&mut fds, timeout.as_ref())?;
    // Errors and hang-ups too: accepting says what they are.
    let mut readable = fds.iter().map(|f| !f.revents().is_empty());
    Ok(Readable { wake: readable.next().unwrap_or(false), sources: readable.collect() })
}

/// Wait until the wake socket or one of `sources` is readable, or
/// `timeout` passed (none: no limit).
#[cfg(windows)]
fn wait(wake: &Stream, sources: &[&dyn Source], timeout: Option<Duration>) -> io::Result<Readable> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        POLLRDNORM, SOCKET, SOCKET_ERROR, WSAGetLastError, WSAPOLLFD, WSAPoll,
    };
    let fd = |s: u64| WSAPOLLFD { fd: s as SOCKET, events: POLLRDNORM, revents: 0 };
    let mut fds = Vec::with_capacity(sources.len() + 1);
    fds.push(fd(wake.as_raw_socket()));
    fds.extend(sources.iter().map(|s| fd(s.as_raw_socket())));
    // Whole milliseconds, rounded up (rounded down, a wait shorter than
    // one would not wait at all).
    let ms = timeout.map_or(-1, |d| i32::try_from(d.as_micros().div_ceil(1000)).unwrap_or(i32::MAX));
    let count = u32::try_from(fds.len()).map_err(|_| io::Error::other("too many sockets to wait on"))?;
    // SAFETY: `fds` holds `count` initialised WSAPOLLFDs, which WSAPoll
    // reads and writes the `revents` of while it runs, and nothing else;
    // the sockets stay open meanwhile (borrowed from `wake` and `sources`).
    let n = unsafe { WSAPoll(fds.as_mut_ptr(), count, ms) };
    if n == SOCKET_ERROR {
        // SAFETY: no arguments; reads the calling thread's last error.
        return Err(io::Error::from_raw_os_error(unsafe { WSAGetLastError() }));
    }
    // Errors and hang-ups too: accepting says what they are.
    let mut readable = fds.iter().map(|f| f.revents != 0);
    Ok(Readable { wake: readable.next().unwrap_or(false), sources: readable.collect() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// What a `Backoff` waits and logs for `results` (true: a connection).
    fn run_backoff(results: &[bool]) -> (Vec<Duration>, usize) {
        let (mut waits, mut logged, mut backoff) = (Vec::new(), 0, Backoff::default());
        for &ok in results {
            if ok {
                backoff.succeeded();
            } else {
                let (delay, first) = backoff.failed();
                waits.push(delay);
                logged += usize::from(first);
            }
        }
        (waits, logged)
    }

    #[test]
    fn failing_accepts_wait_longer_and_longer_up_to_a_second() {
        let (waits, logged) = run_backoff(&[false; 11]);
        let expected: Vec<Duration> = [5, 10, 20, 40, 80, 160, 320, 640, 1000, 1000, 1000].map(ms).to_vec();
        assert_eq!(waits, expected);
        assert_eq!(logged, 1, "only the first of a run is logged");
    }

    #[test]
    fn a_connection_resets_the_wait() {
        let (waits, logged) = run_backoff(&[false, false, false, true, false, false, true]);
        assert_eq!(waits, [5, 10, 20, 5, 10].map(ms));
        assert_eq!(logged, 2);
    }

    /// A private directory for a test's sockets.
    fn test_dir(what: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("temzdf-hub-{what}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Connections accepted, into a channel.
    fn into(tx: Sender<Stream>) -> Handoff {
        Handoff::Here(Box::new(move |s| tx.send(s).is_ok()))
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_replaced_socket_is_closed_and_the_new_one_accepts() {
        let dir = test_dir("replace");
        let mut hub = Hub::start().unwrap();
        let (tx, rx) = mpsc::channel();
        let (old, new) = (dir.join("old.sock"), dir.join("new.sock"));
        let id = hub.handle().add(Listener::bind(&old).unwrap(), "a test socket", into(tx)).unwrap();
        let _first = Stream::connect(&old).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("accepted");
        for _ in 0..2 {
            let _ = std::fs::remove_file(&new);
            hub.handle().replace(id, Listener::bind(&new).unwrap()).unwrap();
            assert_eq!(hub.handle().listeners(), 1);
            // The old file is still there, its socket closed: refused (a
            // listener left open would queue it).
            assert!(Stream::connect(&old).is_err(), "the old socket is closed");
            let _s = Stream::connect(&new).unwrap();
            rx.recv_timeout(Duration::from_secs(10)).expect("the new socket accepts");
        }
        hub.handle().remove(id);
        assert_eq!(hub.handle().listeners(), 0);
        assert!(Stream::connect(&new).is_err(), "a removed socket is closed");
        let running = hub.running();
        hub.stop();
        assert!(running.upgrade().is_none(), "the thread ended");
        assert_eq!(hub.handle().listeners(), 0, "a stopped hub takes nothing");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn stopping_closes_every_socket() {
        let dir = test_dir("stop");
        let mut hub = Hub::start().unwrap();
        let path = dir.join("s.sock");
        let (tx, _rx) = mpsc::channel();
        hub.handle().add(Listener::bind(&path).unwrap(), "a test socket", into(tx)).unwrap();
        assert_eq!(hub.handle().listeners(), 1);
        hub.stop();
        assert!(Stream::connect(&path).is_err());
        hub.stop();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A listener whose accepts all fail (as when out of descriptors),
    /// counting them; its socket has a connection waiting, so `poll`
    /// says it is readable all along.
    struct Failing {
        listener: Listener,
        tries: Arc<AtomicUsize>,
    }

    #[cfg(unix)]
    impl std::os::fd::AsFd for Failing {
        fn as_fd(&self) -> std::os::fd::BorrowedFd<'_> {
            self.listener.as_fd()
        }
    }

    #[cfg(windows)]
    impl std::os::windows::io::AsRawSocket for Failing {
        fn as_raw_socket(&self) -> std::os::windows::io::RawSocket {
            self.listener.as_raw_socket()
        }
    }

    impl Source for Failing {
        fn accept(&self) -> io::Result<Stream> {
            self.tries.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("too many open files (a test)"))
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_failing_listener_rests_while_the_others_carry_on() {
        let dir = test_dir("failing");
        let hub = Hub::start().unwrap();
        let (bad, good) = (dir.join("bad.sock"), dir.join("good.sock"));
        let listener = Listener::bind(&bad).unwrap();
        listener.set_nonblocking(true).unwrap();
        let tries = Arc::new(AtomicUsize::new(0));
        let source = Failing { listener, tries: tries.clone() };
        let _queued = Stream::connect(&bad).unwrap();
        let (tx, rx) = mpsc::channel();
        hub.handle().add_source(Box::new(source), "a failing test socket", into(tx.clone()));
        hub.handle().add(Listener::bind(&good).unwrap(), "a test socket", into(tx)).unwrap();
        let start = Instant::now();
        // Meanwhile the other socket accepts.
        let _s = Stream::connect(&good).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("the other socket accepts");
        std::thread::sleep(ms(300));
        let (n, elapsed) = (tries.load(Ordering::SeqCst), start.elapsed());
        // Resting 5, 10, 20, 40, 80, 160, 320 ms: 7 tries in the first
        // 300 ms, 13 in 5 s (a slow machine); spinning, thousands.
        assert!((1..=13).contains(&n), "{n} accepts in {elapsed:?}");
        drop(hub);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_connection_the_worker_is_busy_with_does_not_hold_the_others_up() {
        let dir = test_dir("busy");
        let hub = Hub::start().unwrap();
        let (slow, quick) = (dir.join("slow.sock"), dir.join("quick.sock"));
        // The worker waits until told to go on.
        let (go, wait) = mpsc::channel::<()>();
        let wait = std::sync::Mutex::new(wait);
        let (started_tx, started) = mpsc::channel();
        let handle: Arc<dyn Fn(Stream) + Send + Sync> = Arc::new(move |_| {
            let _ = started_tx.send(());
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(60));
        });
        hub.handle().add(Listener::bind(&slow).unwrap(), "a busy test socket", Handoff::Worker(handle)).unwrap();
        let (tx, rx) = mpsc::channel();
        hub.handle().add(Listener::bind(&quick).unwrap(), "a test socket", into(tx)).unwrap();
        let _silent = Stream::connect(&slow).unwrap();
        started.recv_timeout(Duration::from_secs(10)).expect("the worker took it");
        let _s = Stream::connect(&quick).unwrap();
        rx.recv_timeout(Duration::from_secs(10)).expect("accepted while the worker is busy");
        go.send(()).unwrap();
        drop(hub);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
