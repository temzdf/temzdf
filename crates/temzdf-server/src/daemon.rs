//! The session server process: one [`Session`] shown to every attached client
//! over a Unix socket (see `temzdf-protocol`). The latest client to attach or
//! send input (not mere hovering, see [`hovers_elsewhere`]) decides the session's size (tmux's `window-size latest`); every
//! client gets the same frames, each paced by its own acknowledgements, with
//! image changes queued per client (latest wins) so a slow client never holds
//! up the others and catches up with the current state.

use std::collections::{HashMap, VecDeque};
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use temzdf_protocol::{self as proto, ClientMsg, ExitReason, Listener, ServerMsg, SessionInfo, Stream};
use temzdf_scene::sink::channel_sink;
use temzdf_scene::{Frame, Hints, ImageKey, ImageUpdate, Pointer};
use termpix_core::geom::{CellSize, Geometry};
use termpix_core::input::MouseEventKind;

use crate::accept::{Handoff, Hub};
use crate::action::PaneSpec;
use crate::session::{EventSink, Outcome, Session, SessionEvent, Settings};
use crate::socket_file::{RemoveOnDrop, listen};

const FRAME: Duration = Duration::from_millis(16);
/// How long a due frame may wait while events already queued are handled
/// first (`drain_first`).
const DRAIN_LIMIT: Duration = Duration::from_millis(4);
/// Until a client says otherwise.
const DEFAULT_GEOMETRY: Geometry = Geometry { cols: 80, rows: 24, cell: CellSize { width: 10, height: 20 } };

type ClientId = u64;

enum Event {
    Session(SessionEvent),
    Connected(Stream),
    Msg(ClientId, ClientMsg),
    Gone(ClientId),
    /// SIGTERM, SIGHUP or SIGINT came (Unix).
    #[cfg_attr(not(unix), allow(dead_code))]
    Signal(i32),
}

struct Client {
    tx: Sender<ServerMsg>,
    /// Said Hello: shows the session (others make one request and go).
    attached: bool,
    /// Image changes not sent yet (the latest for each image).
    pending: HashMap<ImageKey, ImageUpdate>,
    /// When a frame was sent that is not acknowledged yet.
    awaiting: Option<Instant>,
    /// It takes pixels in shared memory (its Hello said so); read by its
    /// writer thread.
    shared_memory: Arc<AtomicBool>,
    /// The sequence number of the last frame sent.
    shown: u64,
    /// Its terminal's size and frontend, as last reported: they apply
    /// whenever it becomes the latest client.
    geometry: Option<Geometry>,
    hints: Option<Hints>,
    /// Whether its window has the focus, once it said so.
    focused: Option<bool>,
    /// The session whose pane it runs in.
    inside: Option<String>,
}

impl Client {
    fn queue(&mut self, updates: &[ImageUpdate]) {
        for u in updates {
            let key = match u {
                ImageUpdate::Set(k, _) | ImageUpdate::Remove(k) => *k,
            };
            self.pending.insert(key, u.clone());
        }
    }
}

pub use temzdf_protocol::discovery::{Listing, list, list_all, probe};

/// Run the session `name`, starting with a pane showing `first`, until it
/// ends. Returns once the last pane closed or the session was killed.
/// `log` is where the server's output goes (reported to `temzdf ls`).
pub fn run(name: &str, first: &PaneSpec, log: Option<PathBuf>, settings: Settings) -> Result<()> {
    if !proto::valid_name(name) {
        bail!("invalid session name {name:?}");
    }
    let socket = proto::socket_path(name)?;
    let (lock, listener, cleanup) = claim_socket(name, &socket)?;
    eprintln!("temzdf server: session {name} on {} (pid {})", socket.display(), std::process::id());
    serve(name, &socket, (lock, listener, cleanup), first, log, settings, true)
}

/// The session `name` on its claimed socket (`claim_socket`'s lock,
/// listener and cleanup), until it ends; with `catch_signals`, SIGTERM,
/// SIGHUP and SIGINT end it as `kill-session --force` does (not in tests:
/// the test process's own signals).
fn serve(
    name: &str,
    socket: &Path,
    claimed: (std::fs::File, Listener, RemoveOnDrop),
    first: &PaneSpec,
    log: Option<PathBuf>,
    settings: Settings,
    catch_signals: bool,
) -> Result<()> {
    let (mut lock, listener, mut cleanup) = claimed;
    let (tx, rx) = mpsc::channel::<Event>();
    let events: EventSink = channel_sink(tx.clone(), Event::Session);
    // Accepts on the session's socket and the documents' forward-search
    // ones. Dropped before `cleanup` (on an early return too): the
    // sockets are closed before their files go.
    let mut hub = Hub::start().context("cannot start accepting connections")?;
    let session_socket = {
        let tx = tx.clone();
        let take = Handoff::Here(Box::new(move |stream| tx.send(Event::Connected(stream)).is_ok()));
        hub.handle().add(listener, "the session's socket", take).context("cannot listen")?
    };
    #[cfg(test)]
    tests::served(socket, &hub);
    if catch_signals {
        signals(tx.clone());
    }
    let mut session = Session::new(name.to_owned(), DEFAULT_GEOMETRY, Hints::default(), settings, events);
    session.set_forward_hub(hub.handle());
    session.start(first.clone(), None)?;
    let mut clients: HashMap<ClientId, Client> = HashMap::new();
    let mut next_client: ClientId = 1;
    let mut latest: Option<ClientId> = None;
    // What the programs were told last about the clients' focus.
    let mut told_focus: Option<bool> = None;
    // Whether the session was told last that a client is attached.
    let mut told_attached = false;
    let mut last_frame: Option<(u64, Arc<Frame>, bool)> = None;
    // How GUI clients look, as last sent.
    let mut looks = session.appearance();
    let mut seq = 0u64;
    let mut dirty = true;
    let mut shown_pointer = Pointer::Default;
    // `temzdf action` and `temzdf eval` requests that arrived while a
    // script ran.
    let mut queued: VecDeque<(ClientId, Request)> = VecDeque::new();
    // `temzdf eval`s running, by the session's number for each: the
    // client waiting for it.
    let mut evaluating: HashMap<u64, ClientId> = HashMap::new();
    // An action that started scripts ("before" hooks): answered when they
    // are done, with why one cancelled it if one did.
    let mut answering: Option<ClientId> = None;
    // When frames may be made: busy terminals get at most one per FRAME,
    // but what typing shows does not wait.
    let mut pacing = Pacing::new(Instant::now());
    // An event taken off the queue before a frame, handled before it; and
    // since when the due frame has waited for the queue.
    let mut stash: Option<Event> = None;
    let mut deferred_since: Option<Instant> = None;
    let mut socket_checked = Instant::now();
    // A signal ended it: swap files of unsaved changes stay.
    let mut by_signal = false;

    loop {
        // A session whose socket went (a cleaner of /tmp or of the
        // runtime directory, a client that took it for stale) listens
        // again where it was, attached clients or not: its programs must
        // not die with a file. One nobody is attached to ends when another
        // server answers there (the name is that server's now) or when it
        // cannot listen again (nobody could reach it).
        if socket_checked.elapsed() >= SOCKET_CHECK {
            socket_checked = Instant::now();
            session.serve_free_forward_sockets();
            let attached = clients.values().filter(|c| c.attached).count();
            let answered = || Stream::connect(socket).is_ok();
            match socket_check(cleanup.still_ours(), attached, answered) {
                SocketCheck::Fine => {}
                SocketCheck::End => {
                    eprintln!("temzdf server: the socket is gone; ending session {name}");
                    for c in clients.values() {
                        let _ = c.tx.send(ServerMsg::Exit(ExitReason::SessionEnded));
                    }
                    break;
                }
                // In place of the old one, which the hub closes.
                SocketCheck::Rebind => {
                    let listening = match rebind(name, socket, &mut lock) {
                        Ok((listener, c)) => match hub.handle().replace(session_socket, listener) {
                            Ok(()) => {
                                cleanup = c;
                                eprintln!(
                                    "temzdf server: the socket was gone; listening again on {}",
                                    socket.display()
                                );
                                true
                            }
                            Err(e) => {
                                eprintln!("temzdf server: the socket was gone; cannot listen again: {e:#}");
                                false
                            }
                        },
                        Err(e) => {
                            eprintln!("temzdf server: the socket is gone and cannot be made again: {e:#}");
                            false
                        }
                    };
                    if !listening && attached == 0 {
                        eprintln!("temzdf server: nobody can reach it; ending session {name}");
                        for c in clients.values() {
                            let _ = c.tx.send(ServerMsg::Exit(ExitReason::SessionEnded));
                        }
                        break;
                    }
                }
            }
        }
        // A new frame when something changed and a client can take it; clients
        // still busy with an earlier one get the latest when they acknowledge.
        if !session.is_starting() && session.error().is_none() {
            if dirty
                && pacing.gap(Instant::now()).is_zero()
                && !session.holds_frames()
                && clients.values().any(|c| c.attached && c.awaiting.is_none())
                && !{
                    // Output a program wrote at once arrives in several
                    // reads: what is queued is handled first, so the frame
                    // does not show the screen half drawn.
                    if stash.is_none() {
                        // Gone senders: the wait below ends the loop.
                        stash = rx.try_recv().ok();
                    }
                    let now = Instant::now();
                    let defer = drain_first(stash.is_some(), deferred_since, now);
                    if defer {
                        deferred_since.get_or_insert(now);
                    }
                    defer
                }
            {
                pacing.made_frame(Instant::now());
                deferred_since = None;
                let frame = session.frame();
                let updates = session.images().take_updates();
                for c in clients.values_mut().filter(|c| c.attached) {
                    c.queue(&updates);
                }
                seq += 1;
                shown_pointer = frame.pointer;
                last_frame = Some((seq, Arc::new(frame), session.is_complete()));
                dirty = false;
            } else if !clients.values().any(|c| c.attached) {
                // Nobody to send them to; attaching clients get a snapshot.
                session.images().take_updates();
            }
            if let Some((seq, frame, complete)) = &last_frame {
                for c in clients.values_mut().filter(|c| c.attached && c.awaiting.is_none() && c.shown < *seq) {
                    let updates = c.pending.drain().map(|(_, u)| u).collect();
                    let msg = ServerMsg::Frame {
                        seq: *seq,
                        updates,
                        frame: Arc::clone(frame),
                        complete: *complete,
                        shared: Vec::new(),
                        trailing: Vec::new(),
                    };
                    c.awaiting = c.tx.send(msg).is_ok().then(Instant::now);
                    c.shown = *seq;
                }
            }
        }
        // What a paste answered here let go (the input it held).
        let mut answered = Outcome::None;
        for effect in session.take_effects() {
            match latest.and_then(|id| clients.get(&id)) {
                Some(c) => {
                    let _ = c.tx.send(ServerMsg::Effect(effect));
                }
                // Nobody to read a clipboard from (a paste's answer lets
                // the input it holds go).
                None => match effect {
                    temzdf_scene::Effect::ReadClipboard { ticket, .. } => {
                        session.clipboard_answer(ticket, Err("no client is attached to read the clipboard of".into()));
                    }
                    temzdf_scene::Effect::Paste { ticket, .. } => {
                        answered =
                            answered.merge(session.clipboard_answer(ticket, Err("no client to paste from".into())));
                        dirty = true;
                    }
                    _ => {}
                },
            }
        }
        // The configuration changed how GUI clients look.
        let now_looks = session.appearance();
        if now_looks != looks {
            for c in clients.values().filter(|c| c.attached) {
                let _ = c.tx.send(ServerMsg::Appearance(now_looks.clone()));
            }
            looks = now_looks;
        }
        let can_send = can_send(&session, &clients);
        let now = Instant::now();
        let timeout = wait_for(dirty, session.is_animating(), can_send, pacing.gap(now), session.next_deadline(), now)
            .min(SOCKET_CHECK);
        let event = match stash.take() {
            Some(e) => Ok(e),
            // The queue was empty: the next frame waits for a new run of events.
            None => {
                deferred_since = None;
                rx.recv_timeout(timeout)
            }
        };
        let event = match event {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        let now = Instant::now();
        let mut outcome = Outcome::None;
        match event {
            None => {}
            Some(Event::Session(ev)) => outcome = session.handle(ev, now),
            Some(Event::Connected(stream)) => {
                let id = next_client;
                next_client += 1;
                connected(&mut clients, id, stream, &tx, set_up);
            }
            Some(Event::Gone(id)) => {
                clients.remove(&id);
            }
            Some(Event::Signal(signal)) => {
                eprintln!("temzdf server: signal {signal}: ending session {name}");
                by_signal = true;
                outcome = session.end_by_signal();
            }
            Some(Event::Msg(id, msg)) => match msg {
                ClientMsg::Hello { version, geometry, hints, inside, shared_memory } => {
                    let Some(c) = clients.get_mut(&id) else { continue };
                    if version != proto::VERSION {
                        let why = format!("client version {version}, server version {}", proto::VERSION);
                        let _ = c.tx.send(ServerMsg::Exit(ExitReason::Error(why)));
                        clients.remove(&id);
                        continue;
                    }
                    let _ = c.tx.send(ServerMsg::Appearance(session.appearance()));
                    c.attached = true;
                    c.inside = inside;
                    c.shared_memory.store(shared_memory, Ordering::Relaxed);
                    c.pending = session.images().snapshot().into_iter().map(|u| (key_of(&u), u)).collect();
                    (c.geometry, c.hints) = (usable(geometry), Some(hints));
                    // Its first frame is the next one, made for its size
                    // (the last one was for the size before, and its images
                    // may be gone from the snapshot): made at once.
                    c.shown = seq;
                    become_latest(&mut session, &mut latest, &clients, id);
                    pacing.typed(now);
                    dirty = true;
                }
                ClientMsg::Key(k) => {
                    pacing.typed(now);
                    dirty |= become_latest(&mut session, &mut latest, &clients, id);
                    outcome = session.key(&k, now);
                    if outcome == Outcome::Detach {
                        outcome = detach(&mut clients, id);
                    }
                }
                ClientMsg::Mouse(m) if hovers_elsewhere(m.kind, latest, id) => {}
                ClientMsg::Mouse(m) => {
                    dirty |= become_latest(&mut session, &mut latest, &clients, id);
                    outcome = session.mouse(&m, now);
                    dirty |= session.pointer() != shown_pointer;
                }
                ClientMsg::Paste(text) => {
                    pacing.typed(now);
                    dirty |= become_latest(&mut session, &mut latest, &clients, id);
                    outcome = session.paste(&text);
                }
                ClientMsg::Text(text) => {
                    pacing.typed(now);
                    dirty |= become_latest(&mut session, &mut latest, &clients, id);
                    outcome = session.text(&text, Instant::now());
                }
                ClientMsg::Focus(gained) => {
                    if let Some(c) = clients.get_mut(&id) {
                        c.focused = Some(gained);
                    }
                }
                ClientMsg::Resize(g) => dirty |= resized(&mut session, latest, &mut clients, id, g),
                ClientMsg::FrameAck(seq) => {
                    if let Some(sent) = clients.get_mut(&id).and_then(|c| c.awaiting.take())
                        && proto::timing()
                    {
                        eprintln!(
                            "timing: client {id} acknowledged frame {seq} {:.2} ms after it was queued",
                            proto::ms(sent.elapsed())
                        );
                    }
                }
                ClientMsg::Report(m) => {
                    session.report(m);
                    dirty = true;
                }
                ClientMsg::Detach => outcome = detach(&mut clients, id),
                ClientMsg::Clipboard { ticket, result } => outcome = session.clipboard_answer(ticket, result),
                ClientMsg::Copy { text, register, kind } => {
                    outcome = session.cli_copy(text, register, kind);
                    if let Some(c) = clients.remove(&id) {
                        let _ = c.tx.send(ServerMsg::Done(Ok(())));
                    }
                }
                ClientMsg::GetCopy { register, index } => {
                    if let Some(c) = clients.remove(&id) {
                        let _ = c.tx.send(ServerMsg::Copied(session.cli_get_copy(register.as_deref(), index)));
                    }
                }
                ClientMsg::Info { .. } => {
                    if let Some(c) = clients.remove(&id) {
                        let info = SessionInfo {
                            version: proto::VERSION,
                            name: name.to_owned(),
                            pid: std::process::id(),
                            clients: clients.values().filter(|c| c.attached).count(),
                            log: log.clone(),
                            shown_in: shown_in(&clients),
                        };
                        let _ = c.tx.send(ServerMsg::Info(info));
                    }
                }
                ClientMsg::GetAppearance => {
                    if let Some(c) = clients.remove(&id) {
                        let _ = c.tx.send(ServerMsg::Appearance(session.appearance()));
                    }
                }
                ClientMsg::Kill => {
                    if let Some(c) = clients.remove(&id) {
                        let _ = c.tx.send(ServerMsg::Done(Ok(())));
                    }
                    for c in clients.values() {
                        let _ = c.tx.send(ServerMsg::Exit(ExitReason::Killed));
                    }
                    break;
                }
                ClientMsg::Action(words) => {
                    // Scripts run synchronously: actions wait, like input.
                    if session.holds_input() || answering.is_some() {
                        queued.push_back((id, Request::Action(words)));
                    } else {
                        outcome = run_action(&mut session, &mut clients, &mut answering, id, &words, now);
                    }
                }
                // As actions, in turn with them.
                ClientMsg::Eval(code) => {
                    if session.holds_input() || answering.is_some() {
                        queued.push_back((id, Request::Eval(code)));
                    } else {
                        start_eval(&mut session, &mut clients, &mut evaluating, id, code);
                    }
                }
            },
        }
        if !session.holds_input()
            && let Some(id) = answering.take()
            && let Some(c) = clients.remove(&id)
        {
            let _ = c.tx.send(ServerMsg::Done(session.take_cli_answer()));
        }
        while !session.holds_input()
            && answering.is_none()
            && let Some((id, request)) = queued.pop_front()
        {
            match request {
                Request::Action(words) => {
                    let o = run_action(&mut session, &mut clients, &mut answering, id, &words, Instant::now());
                    outcome = outcome.merge(o);
                }
                Request::Eval(code) => start_eval(&mut session, &mut clients, &mut evaluating, id, code),
            }
        }
        for (eval, result) in session.take_evaluated() {
            if let Some(c) = evaluating.remove(&eval).and_then(|id| clients.remove(&id)) {
                let _ = c.tx.send(ServerMsg::Evaluated(result));
            }
        }
        outcome = outcome.merge(answered).merge(session.poll(Instant::now()));
        // The latest client left (went, detached): another takes over.
        dirty |= hand_over(&mut session, &mut latest, &clients);
        // Programs are told about focus as the clients together have it.
        if let Some(gained) = focus_change(&clients, &mut told_focus) {
            outcome = outcome.merge(session.client_focus(gained));
        }
        // Pages draw only while someone can see them.
        if let Some(any) = attached_change(&clients, &mut told_attached) {
            outcome = outcome.merge(session.clients_attached(any));
        }
        match outcome {
            Outcome::Quit => {
                // What it asked for happened (the session ends with it).
                if let Some(c) = answering.take().and_then(|id| clients.remove(&id)) {
                    let _ = c.tx.send(ServerMsg::Done(Ok(())));
                }
                // The first pane could not open: the clients say why.
                let reason = match session.error() {
                    Some(e) => {
                        eprintln!("temzdf server: {e}");
                        ExitReason::Error(e.to_owned())
                    }
                    None if session.was_killed() => ExitReason::Killed,
                    None => ExitReason::SessionEnded,
                };
                for c in clients.values() {
                    let _ = c.tx.send(ServerMsg::Exit(reason.clone()));
                }
                break;
            }
            // A script asked to detach: the operating client goes.
            Outcome::Detach => {
                if let Some(id) = latest {
                    detach(&mut clients, id);
                }
                dirty = true;
            }
            Outcome::Redraw => dirty = true,
            Outcome::None => {}
        }
    }
    // No more connections: every socket is closed (their files go with
    // `cleanup` and the documents).
    hub.stop();
    // A normal end: the swap files go (a crash leaves them); a signal
    // leaves those of unsaved changes.
    session.end_swaps(by_signal);
    // Let writer threads deliver the last messages.
    drop(clients);
    std::thread::sleep(Duration::from_millis(100));
    Ok(())
}

/// How often the server checks that its socket is still there and its own
/// (and its forward-search sockets: `serve_free_forward_sockets`).
const SOCKET_CHECK: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(2) };

/// How long a new connection has to send its first message.
const FIRST_MESSAGE_WITHIN: Duration = Duration::from_secs(10);

/// How long the main loop may wait for events. A pending frame (`dirty`)
/// or an animation only shortens the wait while a client can take a frame:
/// otherwise the next frame waits for an event anyway (an acknowledgement,
/// a client attaching), and waking up for it would spin.
/// Whether a frame could go out now: some client takes one, and the session
/// has one to show (not while it starts: no frame is made then, and waiting
/// on `dirty` alone would spin).
fn can_send(session: &Session, clients: &HashMap<ClientId, Client>) -> bool {
    !session.is_starting()
        && session.error().is_none()
        && clients.values().any(|c| c.attached && c.awaiting.is_none())
        && !session.holds_frames()
}

/// Whether a due frame waits for an event already queued (`pending`) to be
/// handled first: yes, until it has waited `DRAIN_LIMIT` (`deferred_since`),
/// so a program writing all the time still gets frames.
fn drain_first(pending: bool, deferred_since: Option<Instant>, now: Instant) -> bool {
    pending && deferred_since.is_none_or(|t| now.saturating_duration_since(t) < DRAIN_LIMIT)
}

/// Frames typing calls for that may go out without waiting for `FRAME`
/// since the last one: the echo, and a redraw right after it (fish colours
/// the line it echoed).
const QUICK_FRAMES: u8 = 2;
/// How long after a key such frames may come (an echo over SSH comes a
/// round trip later).
const TYPED_WINDOW: Duration = Duration::from_millis(200);

/// When the next frame may be made. At most one per `FRAME`, so a program
/// writing all the time costs little; but right after typing (keys, pastes,
/// committed text) `QUICK_FRAMES` go out at once, as kitty ignores its
/// `repaint_delay` while there is input to handle. Mouse events do not
/// count: they come too often (drags, pixel motion).
struct Pacing {
    made: Instant,
    typed: Option<Instant>,
    quick_left: u8,
}

impl Pacing {
    fn new(now: Instant) -> Self {
        Self { made: now - FRAME, typed: None, quick_left: 0 }
    }

    /// The user typed.
    fn typed(&mut self, now: Instant) {
        self.typed = Some(now);
        self.quick_left = QUICK_FRAMES;
    }

    /// How long until a frame may be made (zero: now).
    fn gap(&self, now: Instant) -> Duration {
        let quick = self.quick_left > 0 && self.typed.is_some_and(|t| now.saturating_duration_since(t) < TYPED_WINDOW);
        if quick { Duration::ZERO } else { FRAME.saturating_sub(now.saturating_duration_since(self.made)) }
    }

    /// A frame was made; one made before `FRAME` was up used a quick one.
    fn made_frame(&mut self, now: Instant) {
        if now.saturating_duration_since(self.made) < FRAME {
            self.quick_left = self.quick_left.saturating_sub(1);
        }
        self.made = now;
    }
}

/// How long the main loop waits; `gap` is how long until a frame may be
/// made (`Pacing::gap`).
fn wait_for(
    dirty: bool,
    animating: bool,
    can_send: bool,
    gap: Duration,
    deadline: Option<Instant>,
    now: Instant,
) -> Duration {
    let mut timeout = if animating && can_send { FRAME } else { Duration::from_secs(3600) };
    if dirty && can_send {
        timeout = timeout.min(gap);
    }
    if let Some(due) = deadline {
        timeout = timeout.min(due.saturating_duration_since(now));
    }
    timeout
}

/// A request waiting while scripts run.
enum Request {
    Action(Vec<String>),
    Eval(temzdf_protocol::script::Code),
}

/// Start `temzdf eval`'s code for client `id`: answered once it ends
/// (`evaluating` maps the session's number for it to the client), or now
/// when it cannot start.
fn start_eval(
    session: &mut Session,
    clients: &mut HashMap<ClientId, Client>,
    evaluating: &mut HashMap<u64, ClientId>,
    id: ClientId,
    code: temzdf_protocol::script::Code,
) {
    match session.start_eval(code) {
        Ok(eval) => {
            evaluating.insert(eval, id);
        }
        Err(e) => {
            if let Some(c) = clients.remove(&id) {
                let result = temzdf_protocol::script::CodeResult { printed: Vec::new(), result: Err(e) };
                let _ = c.tx.send(ServerMsg::Evaluated(result));
            }
        }
    }
}

/// Run `temzdf action` words for client `id` and answer it.
fn run_action(
    session: &mut Session,
    clients: &mut HashMap<ClientId, Client>,
    answering: &mut Option<ClientId>,
    id: ClientId,
    words: &[String],
    now: Instant,
) -> Outcome {
    let _ = now;
    let result = session.run_cli(words);
    let action_outcome = *result.as_ref().unwrap_or(&Outcome::Redraw);
    // It started scripts: the answer waits for them (they may cancel it).
    if result.is_ok() && session.holds_input() && action_outcome != Outcome::Quit {
        *answering = Some(id);
        return action_outcome;
    }
    let result = result.map(|_| ()).map_err(|e| format!("{e:#}")).and(session.take_cli_answer());
    if let Some(c) = clients.remove(&id) {
        let _ = c.tx.send(ServerMsg::Done(result));
    }
    // A detach detaches the operating (latest) client, as from a mapping.
    action_outcome
}

/// A client's terminal size, if it is one to lay panes out in (a client
/// reporting no rows, columns or cell size is ignored).
fn usable(g: Geometry) -> Option<Geometry> {
    (g.cols > 0 && g.rows > 0 && g.cell.width > 0 && g.cell.height > 0).then_some(g)
}

/// Client `id` drives the session now (it attached, typed, pointed or
/// resized): the session takes its size, and its frontend's hints when it
/// was not the latest before. Returns whether anything changed.
fn become_latest(
    session: &mut Session,
    latest: &mut Option<ClientId>,
    clients: &HashMap<ClientId, Client>,
    id: ClientId,
) -> bool {
    let Some(c) = clients.get(&id).filter(|c| c.attached) else { return false };
    let new = *latest != Some(id);
    let mut changed = new;
    if let Some(g) = c.geometry
        && g != session.geometry()
    {
        session.resize(g);
        changed = true;
    }
    if new && let Some(h) = c.hints {
        session.set_hints(h);
    }
    *latest = Some(id);
    changed
}

/// The sessions whose panes attached clients run in (see `SessionInfo`).
fn shown_in(clients: &HashMap<ClientId, Client>) -> Vec<String> {
    let mut names: Vec<String> = clients.values().filter(|c| c.attached).filter_map(|c| c.inside.clone()).collect();
    names.sort();
    names.dedup();
    names
}

/// Client `id`'s window changed size: kept for when it is the latest, and
/// applied now if it is. Resizing is no use of a client (a tiling window
/// manager resizes windows in the background): it does not make it the
/// latest. Returns whether anything changed.
fn resized(
    session: &mut Session,
    latest: Option<ClientId>,
    clients: &mut HashMap<ClientId, Client>,
    id: ClientId,
    g: Geometry,
) -> bool {
    let Some(c) = clients.get_mut(&id) else { return false };
    let Some(g) = usable(g) else { return false };
    c.geometry = Some(g);
    if latest != Some(id) || !c.attached || g == session.geometry() {
        return false;
    }
    session.resize(g);
    true
}

/// The focus the programs should be told about, when it changed since
/// `told`: gained while any attached client's window has the focus, lost
/// when none has. Several windows switching the focus report it over
/// separate connections in no fixed order, so one client losing it says
/// nothing alone. Nothing while no client said either.
fn focus_change(clients: &HashMap<ClientId, Client>, told: &mut Option<bool>) -> Option<bool> {
    let reported = clients.values().filter(|c| c.attached).filter_map(|c| c.focused);
    let mut any = None;
    for f in reported {
        any = Some(any.unwrap_or(false) || f);
    }
    // No client attached any more: programs lose the focus (as tmux tells
    // panes when the last client detaches).
    if !clients.values().any(|c| c.attached) && *told == Some(true) {
        any = Some(false);
    }
    let now = any?;
    (*told != Some(now)).then(|| {
        *told = Some(now);
        now
    })
}

/// Whether any client is attached, when that changed since `told`: the
/// first attached, the last detached or gone.
fn attached_change(clients: &HashMap<ClientId, Client>, told: &mut bool) -> Option<bool> {
    let any = clients.values().any(|c| c.attached);
    (any != *told).then(|| {
        *told = any;
        any
    })
}

/// Whether a mouse event from client `id` is only the pointer passing over
/// another client than the latest. Terminals report it over windows that are
/// not focused (and the GUI's window may be in front), so it is no use of the
/// client: it must not take the session's size, and its position is on that
/// client's grid, not the session's. Ignored.
fn hovers_elsewhere(kind: MouseEventKind, latest: Option<ClientId>, id: ClientId) -> bool {
    matches!(kind, MouseEventKind::Move | MouseEventKind::Leave) && latest != Some(id)
}

/// The latest client is gone: the attached client that came last takes
/// over (its size; effects such as copies go to it). Returns whether
/// anything changed.
fn hand_over(session: &mut Session, latest: &mut Option<ClientId>, clients: &HashMap<ClientId, Client>) -> bool {
    if latest.is_some_and(|id| clients.get(&id).is_some_and(|c| c.attached)) {
        return false;
    }
    *latest = None;
    match clients.iter().filter(|(_, c)| c.attached).map(|(id, _)| *id).max() {
        Some(id) => become_latest(session, latest, clients, id),
        None => false,
    }
}

fn key_of(u: &ImageUpdate) -> ImageKey {
    match u {
        ImageUpdate::Set(k, _) | ImageUpdate::Remove(k) => *k,
    }
}

/// The client `id` detaches (its key press asked to).
fn detach(clients: &mut HashMap<ClientId, Client>, id: ClientId) -> Outcome {
    if let Some(c) = clients.remove(&id) {
        let _ = c.tx.send(ServerMsg::Exit(ExitReason::Detached));
    }
    Outcome::Redraw
}

/// Take connection `stream` as client `id`, set up by `set_up` (its
/// reader and writer threads). One that cannot be set up (no threads or
/// descriptors to spare) is dropped, logged: the session and the other
/// clients carry on. Returns whether it was taken.
fn connected(
    clients: &mut HashMap<ClientId, Client>,
    id: ClientId,
    stream: Stream,
    tx: &Sender<Event>,
    set_up: impl FnOnce(ClientId, &Stream, Sender<Event>) -> Result<Client>,
) -> bool {
    match set_up(id, &stream, tx.clone()) {
        Ok(client) => {
            clients.insert(id, client);
            true
        }
        Err(e) => {
            eprintln!("temzdf server: cannot take a connection: {e:#}");
            // Closed for every handle on it: a reader thread already
            // started holds one, and must not go on reading requests for a
            // client that is not there. It ends and sends Gone for `id`,
            // which is not in `clients`: nothing to do.
            let _ = stream.shutdown(std::net::Shutdown::Both);
            false
        }
    }
}

/// A new connection's threads: the reader sends its messages into the
/// event loop, the writer sends what the returned client's `tx` gets.
fn set_up(id: ClientId, stream: &Stream, tx: Sender<Event>) -> Result<Client> {
    let out = stream.try_clone().context("cannot clone the socket")?;
    start_reader(id, stream, tx)?;
    let (ctx, crx) = mpsc::channel::<ServerMsg>();
    let shared_memory = Arc::new(AtomicBool::new(false));
    start_writer(out, crx, shared_memory.clone())?;
    Ok(Client {
        tx: ctx,
        attached: false,
        pending: HashMap::new(),
        awaiting: None,
        shared_memory,
        shown: 0,
        geometry: None,
        hints: None,
        focused: None,
        inside: None,
    })
}

fn start_reader(id: ClientId, stream: &Stream, tx: Sender<Event>) -> Result<()> {
    // A connection that says nothing goes after a while (each holds a
    // thread); once it spoke, it may stay quiet as long as it likes.
    // On the handle it reads through: on Windows a clone of the socket
    // (uds_windows) has a timeout of its own, so clearing it on another
    // clone left this one timing out.
    let mut r = BufReader::new(stream.try_clone()?);
    r.get_ref().set_read_timeout(Some(FIRST_MESSAGE_WITHIN))?;
    std::thread::Builder::new().name(format!("temzdf-client-{id}")).spawn(move || {
        loop {
            match proto::recv::<ClientMsg>(&mut r) {
                Ok(Some(msg)) => {
                    let _ = r.get_ref().set_read_timeout(None);
                    if tx.send(Event::Msg(id, msg)).is_err() {
                        return;
                    }
                }
                _ => {
                    let _ = tx.send(Event::Gone(id));
                    return;
                }
            }
        }
    })?;
    Ok(())
}

fn start_writer(stream: Stream, rx: mpsc::Receiver<ServerMsg>, shared_memory: Arc<AtomicBool>) -> Result<()> {
    std::thread::Builder::new().name("temzdf-client-out".into()).spawn(move || {
        for msg in rx {
            let exit =
                matches!(msg, ServerMsg::Exit(_) | ServerMsg::Info(_) | ServerMsg::Done(_) | ServerMsg::Evaluated(_));
            let size = proto::timing().then(|| proto::frame_size(&msg)).flatten();
            let start = Instant::now();
            let sent = proto::send_server(&stream, msg, shared_memory.load(Ordering::Relaxed));
            if let Some((seq, images, bytes)) = size {
                let ms = proto::ms(start.elapsed());
                eprintln!("timing: sent frame {seq} ({images} images, {bytes} bytes of pixels) in {ms:.2} ms");
            }
            if sent.is_err() || exit {
                let _ = stream.shutdown(std::net::Shutdown::Both);
                return;
            }
        }
    })?;
    Ok(())
}

/// SIGTERM, SIGHUP and SIGINT into the event loop, which ends the session
/// and cleans up (swap files, the socket, browsers and their profiles). A
/// second one ends the process at once, as without this.
#[cfg(unix)]
fn signals(tx: Sender<Event>) {
    use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
    let started = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT]).and_then(|mut signals| {
        std::thread::Builder::new().name("temzdf-signals".into()).spawn(move || {
            let mut first = true;
            for signal in signals.forever() {
                if std::mem::take(&mut first) && tx.send(Event::Signal(signal)).is_ok() {
                    continue;
                }
                let _ = signal_hook::low_level::emulate_default_handler(signal);
            }
        })
    });
    if let Err(e) = started {
        eprintln!("temzdf server: cannot handle signals (they end it without cleaning up): {e}");
    }
}

#[cfg(not(unix))]
fn signals(_: Sender<Event>) {}

/// What the periodic socket check does.
#[derive(Debug, PartialEq)]
enum SocketCheck {
    Fine,
    /// Gone: listen at the path again.
    Rebind,
    End,
}

/// The socket check, once the socket is not the session's own any more:
/// where something else answers at the path (another server), a session
/// in use carries on and one nobody is attached to ends; where nothing
/// answers, the session listens there again, attached clients or not.
fn socket_check(still_ours: bool, attached: usize, answered: impl FnOnce() -> bool) -> SocketCheck {
    if still_ours {
        SocketCheck::Fine
    } else if !answered() {
        SocketCheck::Rebind
    } else if attached == 0 {
        SocketCheck::End
    } else {
        SocketCheck::Fine
    }
}

/// Listen for session `name` again at `socket` after it was removed. The
/// lock (`NAME.lock`) is taken again if its file went too, so no other
/// server gets the name meanwhile.
fn rebind(name: &str, socket: &Path, lock: &mut std::fs::File) -> Result<(Listener, RemoveOnDrop)> {
    // The directory too, if it is gone.
    if let Some(dir) = socket.parent() {
        proto::private_dir(dir).with_context(|| format!("cannot make {}", dir.display()))?;
    }
    let lock_path = socket.with_extension("lock");
    let held = proto::file_id_of(lock);
    if proto::file_id(&lock_path) != held {
        let new = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)
            .with_context(|| format!("cannot open {}", lock_path.display()))?;
        match lock_held_briefly(&new) {
            Ok(()) => *lock = new,
            Err(std::fs::TryLockError::WouldBlock) => bail!("another server took session {name:?}"),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).context(format!("cannot lock {}", lock_path.display()));
            }
        }
    }
    let _ = std::fs::remove_file(socket);
    listen(socket).with_context(|| format!("cannot listen on {}", socket.display()))
}

/// Lock a session's lock file, waiting a moment if it is held: clients
/// probing a session that does not answer yet take the lock for an instant
/// to see whether a server holds it, holding it while they remove a stale
/// socket (`discovery::probe`), and a server starting then must not take
/// that for another server.
fn lock_held_briefly(file: &std::fs::File) -> Result<(), std::fs::TryLockError> {
    let deadline = Instant::now() + Duration::from_millis(200);
    loop {
        match file.try_lock() {
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            result => return result,
        }
    }
}

/// Take the socket of session `name`: lock the session (`NAME.lock`, held
/// for the server's life, so two servers started at once cannot both
/// think the name free and unlink each other's socket), refuse a socket
/// something answers on (a live session, maybe of another version), and
/// replace only a stale one. The lock file stays when the session ends, on
/// purpose: removed while held, a server waiting on the old file and one
/// making a new one could both take the name (todo.md: an action removing
/// those nobody holds).
fn claim_socket(name: &str, socket: &Path) -> Result<(std::fs::File, Listener, RemoveOnDrop)> {
    let lock_path = socket.with_extension("lock");
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("cannot open {}", lock_path.display()))?;
    match lock_held_briefly(&lock) {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => bail!("session {name:?} already exists (or is starting)"),
        Err(std::fs::TryLockError::Error(e)) => return Err(e).context(format!("cannot lock {}", lock_path.display())),
    }
    if Stream::connect(socket).is_ok() {
        if probe(socket).is_some() {
            bail!("session {name:?} already exists");
        }
        bail!("a session {name:?} of another temzdf version is running (end it with that version)");
    }
    let _ = std::fs::remove_file(socket);
    let (listener, cleanup) = listen(socket).with_context(|| format!("cannot listen on {}", socket.display()))?;
    Ok((lock, listener, cleanup))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The accept hubs of the sessions tests run in this process, by
    /// socket: what they listen on, and whether their thread runs.
    type Served = (PathBuf, crate::accept::HubHandle, std::sync::Weak<()>);
    static SERVED: std::sync::Mutex<Vec<Served>> = std::sync::Mutex::new(Vec::new());

    fn served_list() -> std::sync::MutexGuard<'static, Vec<Served>> {
        SERVED.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn served(socket: &Path, hub: &Hub) {
        served_list().push((socket.to_owned(), hub.handle(), hub.running()));
    }

    /// The hub of the session serving at `socket`, once it started.
    fn hub_of(socket: &Path) -> (crate::accept::HubHandle, std::sync::Weak<()>) {
        let mut found = None;
        let started = wait_until(|| {
            let served = served_list();
            found = served.iter().rev().find(|(s, ..)| s == socket).map(|(_, h, r)| (h.clone(), r.clone()));
            found.is_some()
        });
        assert!(started, "no session serves at {}", socket.display());
        found.expect("found")
    }

    /// Wait (10 s at most) until `done`.
    fn wait_until(mut done: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_session_in_use_listens_again_where_its_socket_went_on_its_one_accept_thread() {
        let dir = std::env::temp_dir().join(format!("temzdf-rebind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.txt");
        std::fs::write(&file, "x\n").unwrap();
        let socket = dir.join("r.sock");
        let claimed = claim_socket("r", &socket).unwrap();
        let server = {
            let socket = socket.clone();
            let settings = Settings { serve_forward: false, script: None };
            std::thread::spawn(move || serve("r", &socket, claimed, &PaneSpec::File(file), None, settings, false))
        };
        // In use: an attached client.
        let mut client = Stream::connect(&socket).unwrap();
        let hello = ClientMsg::Hello {
            version: proto::VERSION,
            geometry: DEFAULT_GEOMETRY,
            hints: Hints::default(),
            inside: None,
            shared_memory: false,
        };
        proto::send(&mut client, &hello).unwrap();
        let (hub, running) = hub_of(&socket);
        for _ in 0..2 {
            assert!(wait_until(|| probe(&socket).is_some_and(|i| i.clients == 1)), "attached");
            std::fs::remove_file(&socket).unwrap();
            assert!(wait_until(|| proto::file_id(&socket).is_some()), "made again");
            // Listening on the new socket in place of the old one.
            assert_eq!(hub.listeners(), 1);
            assert!(probe(&socket).is_some(), "the new socket answers");
        }
        let mut s = Stream::connect(&socket).unwrap();
        proto::send(&mut s, &ClientMsg::Kill).unwrap();
        assert!(matches!(proto::recv::<ServerMsg>(&mut s), Ok(Some(ServerMsg::Done(Ok(()))))));
        server.join().unwrap().unwrap();
        // The session ended its accept thread before it returned.
        assert!(running.upgrade().is_none(), "the accept thread ended");
        assert!(socket.symlink_metadata().is_err(), "the socket made again is removed");
        drop(client);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_session_outlives_its_socket_unless_another_server_answers_there() {
        let never = || -> bool { panic!("not asked") };
        assert_eq!(socket_check(true, 0, never), SocketCheck::Fine);
        assert_eq!(socket_check(false, 0, || false), SocketCheck::Rebind, "nobody attached: listen again");
        assert_eq!(socket_check(false, 1, || false), SocketCheck::Rebind, "in use: listen again");
        assert_eq!(socket_check(false, 0, || true), SocketCheck::End, "another server there, nobody attached");
        assert_eq!(socket_check(false, 2, || true), SocketCheck::Fine, "another server there: carry on");
    }

    /// A session nobody is attached to, serving at `socket` in this
    /// process: its thread.
    fn idle_session(name: &str, dir: &Path, socket: &Path) -> std::thread::JoinHandle<Result<()>> {
        let file = dir.join(format!("{name}.txt"));
        std::fs::write(&file, "x\n").unwrap();
        let claimed = claim_socket(name, socket).unwrap();
        let (name, socket) = (name.to_owned(), socket.to_owned());
        let settings = Settings { serve_forward: false, script: None };
        std::thread::spawn(move || serve(&name, &socket, claimed, &PaneSpec::File(file), None, settings, false))
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_session_nobody_is_attached_to_listens_again_where_its_socket_went() {
        let dir = std::env::temp_dir().join(format!("temzdf-rebind-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("i.sock");
        let server = idle_session("i", &dir, &socket);
        assert!(wait_until(|| probe(&socket).is_some()), "started");
        let first = proto::file_id(&socket);
        std::fs::remove_file(&socket).unwrap();
        assert!(wait_until(|| proto::file_id(&socket).is_some_and(|id| Some(id) != first)), "made again");
        let info = probe(&socket).expect("the new socket answers");
        assert_eq!((info.name.as_str(), info.clients), ("i", 0));
        let mut s = Stream::connect(&socket).unwrap();
        proto::send(&mut s, &ClientMsg::Kill).unwrap();
        assert!(matches!(proto::recv::<ServerMsg>(&mut s), Ok(Some(ServerMsg::Done(Ok(()))))));
        server.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_session_nobody_is_attached_to_ends_when_it_cannot_listen_again() {
        let dir = std::env::temp_dir().join(format!("temzdf-unreachable-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("u.sock");
        let server = idle_session("u", &dir, &socket);
        assert!(wait_until(|| probe(&socket).is_some()), "started");
        // Socket and lock file gone, a new lock file held by another
        // server starting (not listening yet).
        std::fs::remove_file(&socket).unwrap();
        std::fs::remove_file(socket.with_extension("lock")).unwrap();
        let theirs = std::fs::File::create(socket.with_extension("lock")).unwrap();
        theirs.lock().unwrap();
        assert!(wait_until(|| server.is_finished()), "ended");
        server.join().unwrap().unwrap();
        assert!(socket.symlink_metadata().is_err(), "nothing made at the path");
        drop(theirs);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_session_nobody_is_attached_to_ends_when_another_server_answers_where_its_socket_was() {
        let dir = std::env::temp_dir().join(format!("temzdf-replaced-idle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("o.sock");
        let server = idle_session("o", &dir, &socket);
        assert!(wait_until(|| probe(&socket).is_some()), "started");
        std::fs::remove_file(&socket).unwrap();
        // Takes connections (the kernel's backlog).
        let other = Listener::bind(&socket).unwrap();
        assert!(wait_until(|| server.is_finished()), "ended");
        server.join().unwrap().unwrap();
        assert!(socket.symlink_metadata().is_ok(), "the other server's socket stays");
        drop(other);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_starting_session_waits_instead_of_spinning() {
        let sink: crate::session::EventSink = std::sync::Arc::new(|_| true);
        let settings = crate::session::Settings { serve_forward: false, script: None };
        let geometry = Geometry { cols: 80, rows: 24, cell: termpix_core::geom::CellSize { width: 10, height: 20 } };
        // No pane yet: starting.
        let session = Session::new("t".into(), geometry, Hints::default(), settings, sink);
        assert!(session.is_starting());
        let client = Client {
            tx: mpsc::channel().0,
            attached: true,
            pending: HashMap::new(),
            awaiting: None,
            shared_memory: Default::default(),
            shown: 0,
            geometry: None,
            hints: None,
            focused: None,
            inside: None,
        };
        let clients = HashMap::from([(1, client)]);
        let now = Instant::now();
        let t = wait_for(true, false, can_send(&session, &clients), Duration::ZERO, session.next_deadline(), now);
        assert!(t > Duration::from_millis(100), "{t:?}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn sockets_are_claimed_once_and_never_taken_from_a_live_server() {
        let dir = std::env::temp_dir().join(format!("temzdf-claim-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("s.sock");
        // A client probing a session that does not answer yet holds the
        // lock for a moment (`discovery::probe`): not another server.
        let probing = std::fs::File::create(socket.with_extension("lock")).unwrap();
        probing.lock().unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            drop(probing);
        });
        let first = claim_socket("s", &socket).unwrap();
        release.join().unwrap();
        // A second server for the same name, started at the same time.
        let e = claim_socket("s", &socket).unwrap_err();
        assert!(e.to_string().contains("already exists"), "{e}");
        drop(first);
        assert!(socket.symlink_metadata().is_err(), "the server's own socket goes with it");
        // Something listens that does not answer as this version: kept.
        let other = Listener::bind(&socket).unwrap();
        let e = claim_socket("s", &socket).unwrap_err();
        assert!(e.to_string().contains("another temzdf version"), "{e}");
        assert!(socket.symlink_metadata().is_ok());
        drop(other);
        // Stale (nobody listens): replaced.
        let (lock, listener, cleanup) = claim_socket("s", &socket).unwrap();
        // Another server's socket replaced ours meanwhile: ours does not
        // take it along when it ends.
        std::fs::remove_file(&socket).unwrap();
        let _theirs = Listener::bind(&socket).unwrap();
        drop((lock, listener, cleanup));
        assert!(socket.symlink_metadata().is_ok(), "the new socket stays");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A client not attached, its messages going nowhere.
    fn idle_client() -> Client {
        Client {
            tx: mpsc::channel().0,
            attached: false,
            pending: HashMap::new(),
            awaiting: None,
            shared_memory: Default::default(),
            shown: 0,
            geometry: None,
            hints: None,
            focused: None,
            inside: None,
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_connection_that_cannot_be_set_up_is_dropped_and_the_session_carries_on() {
        use std::io::Read;
        let (tx, _rx) = mpsc::channel();
        let mut clients = HashMap::from([(1, idle_client())]);
        let (ours, peer) = Stream::pair().unwrap();
        // Out of threads after the reader started: it holds a handle on
        // the socket.
        let mut reader = None;
        let taken = connected(&mut clients, 2, ours, &tx, |_, s, _| {
            reader = Some(s.try_clone()?);
            bail!("no thread to spare")
        });
        assert!(!taken);
        assert_eq!(clients.keys().copied().collect::<Vec<_>>(), [1], "the others stay");
        // Closed for that handle too: the client hears so at once.
        peer.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        assert_eq!((&peer).read(&mut [0; 1]).unwrap(), 0);
        drop(reader);
        // One that can be set up is taken.
        let (ours, _peer) = Stream::pair().unwrap();
        assert!(connected(&mut clients, 3, ours, &tx, set_up));
        assert!(clients.contains_key(&3));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn a_session_outlives_connections_that_come_and_go() {
        let dir = std::env::temp_dir().join(format!("temzdf-churn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("t.txt");
        std::fs::write(&file, "x\n").unwrap();
        let socket = dir.join("c.sock");
        let claimed = claim_socket("c", &socket).unwrap();
        let server = {
            let socket = socket.clone();
            let settings = Settings { serve_forward: false, script: None };
            std::thread::spawn(move || serve("c", &socket, claimed, &PaneSpec::File(file), None, settings, false))
        };
        // Connections closed at once, before saying anything (as from a
        // probe that gave up, or a peer gone before the server set it up).
        for _ in 0..100 {
            drop(Stream::connect(&socket).unwrap());
        }
        let info = probe(&socket).expect("the session still answers");
        assert_eq!(info.name, "c");
        let mut s = Stream::connect(&socket).unwrap();
        proto::send(&mut s, &ClientMsg::Kill).unwrap();
        assert!(matches!(proto::recv::<ServerMsg>(&mut s), Ok(Some(ServerMsg::Done(Ok(()))))));
        server.join().unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_sizes_are_ignored() {
        assert!(usable(DEFAULT_GEOMETRY).is_some());
        assert!(usable(Geometry { cols: 0, ..DEFAULT_GEOMETRY }).is_none());
        let no_cell = Geometry { cell: CellSize { width: 0, height: 20 }, ..DEFAULT_GEOMETRY };
        assert!(usable(no_cell).is_none());
    }

    #[test]
    fn the_remaining_client_takes_over_size_and_effects() {
        let sink: EventSink = Arc::new(|_| true);
        let settings = Settings { serve_forward: false, script: None };
        let mut session = Session::new("t".into(), DEFAULT_GEOMETRY, Hints::default(), settings, sink);
        let client = |cols, rows| Client {
            tx: mpsc::channel().0,
            attached: true,
            pending: HashMap::new(),
            awaiting: None,
            shared_memory: Default::default(),
            shown: 0,
            geometry: Some(Geometry { cols, rows, ..DEFAULT_GEOMETRY }),
            hints: Some(Hints::default()),
            focused: None,
            inside: None,
        };
        let mut clients = HashMap::from([(1, client(80, 24)), (2, client(200, 60))]);
        let mut latest = None;
        assert!(become_latest(&mut session, &mut latest, &clients, 1));
        assert!(become_latest(&mut session, &mut latest, &clients, 2));
        assert_eq!((latest, session.geometry().cols), (Some(2), 200));
        assert!(!hand_over(&mut session, &mut latest, &clients), "still there");
        // The big one detaches: the small one's size applies again.
        clients.remove(&2);
        assert!(hand_over(&mut session, &mut latest, &clients));
        assert_eq!((latest, session.geometry().cols, session.geometry().rows), (Some(1), 80, 24));
        clients.remove(&1);
        assert!(!hand_over(&mut session, &mut latest, &clients));
        assert_eq!(latest, None, "nobody to send effects to");
    }

    #[test]
    fn resizing_a_client_does_not_make_it_the_latest() {
        let sink: EventSink = Arc::new(|_| true);
        let settings = Settings { serve_forward: false, script: None };
        let mut session = Session::new("t".into(), DEFAULT_GEOMETRY, Hints::default(), settings, sink);
        let client = |cols| Client {
            tx: mpsc::channel().0,
            attached: true,
            pending: HashMap::new(),
            awaiting: None,
            shared_memory: Default::default(),
            shown: 0,
            geometry: Some(Geometry { cols, ..DEFAULT_GEOMETRY }),
            hints: Some(Hints::default()),
            focused: None,
            inside: None,
        };
        let mut clients = HashMap::from([(1, client(80)), (2, client(100))]);
        let mut latest = None;
        become_latest(&mut session, &mut latest, &clients, 1);
        // A background window resized: kept for later, the session keeps
        // the latest client's size.
        assert!(!resized(&mut session, latest, &mut clients, 2, Geometry { cols: 120, ..DEFAULT_GEOMETRY }));
        assert_eq!((latest, session.geometry().cols), (Some(1), 80));
        // The latest client resized: the session follows.
        assert!(resized(&mut session, latest, &mut clients, 1, Geometry { cols: 90, ..DEFAULT_GEOMETRY }));
        assert_eq!(session.geometry().cols, 90);
        // An empty size changes nothing.
        assert!(!resized(&mut session, latest, &mut clients, 1, Geometry { cols: 0, ..DEFAULT_GEOMETRY }));
        assert_eq!(session.geometry().cols, 90);
        // Using the other one later brings its new size.
        become_latest(&mut session, &mut latest, &clients, 2);
        assert_eq!(session.geometry().cols, 120);
    }

    #[test]
    fn programs_have_the_focus_while_any_client_has_it() {
        let client = |attached, focused| Client {
            tx: mpsc::channel().0,
            attached,
            pending: HashMap::new(),
            awaiting: None,
            shared_memory: Default::default(),
            shown: 0,
            geometry: None,
            hints: None,
            focused,
            inside: None,
        };
        let mut told = None;
        let mut clients = HashMap::from([(1, client(true, None)), (2, client(false, Some(true)))]);
        assert_eq!(focus_change(&clients, &mut told), None, "no attached client said");
        clients.get_mut(&1).unwrap().focused = Some(true);
        assert_eq!(focus_change(&clients, &mut told), Some(true));
        assert_eq!(focus_change(&clients, &mut told), None, "told already");
        // Switching windows: the new one gains it before the old one loses
        // it, or after; either way the programs keep the focus.
        clients.insert(3, client(true, Some(true)));
        clients.get_mut(&1).unwrap().focused = Some(false);
        assert_eq!(focus_change(&clients, &mut told), None);
        clients.get_mut(&3).unwrap().focused = Some(false);
        assert_eq!(focus_change(&clients, &mut told), Some(false), "none has it");
        clients.get_mut(&1).unwrap().focused = Some(true);
        assert_eq!(focus_change(&clients, &mut told), Some(true));
        // The focused client goes.
        clients.remove(&1);
        assert_eq!(focus_change(&clients, &mut told), Some(false));
        // The last attached client detaches while it has the focus.
        clients.get_mut(&3).unwrap().focused = Some(true);
        assert_eq!(focus_change(&clients, &mut told), Some(true));
        clients.get_mut(&3).unwrap().attached = false;
        assert_eq!(focus_change(&clients, &mut told), Some(false), "nobody has it");
        assert_eq!(focus_change(&clients, &mut told), None, "told already");
    }

    #[test]
    fn the_session_hears_when_the_first_client_attaches_and_the_last_goes() {
        let client = |attached| Client {
            tx: mpsc::channel().0,
            attached,
            pending: HashMap::new(),
            awaiting: None,
            shared_memory: Default::default(),
            shown: 0,
            geometry: None,
            hints: None,
            focused: None,
            inside: None,
        };
        let mut told = false;
        let mut clients = HashMap::from([(1, client(false))]);
        assert_eq!(attached_change(&clients, &mut told), None, "connected, not attached yet");
        clients.get_mut(&1).unwrap().attached = true;
        assert_eq!(attached_change(&clients, &mut told), Some(true), "the first attached");
        clients.insert(2, client(true));
        assert_eq!(attached_change(&clients, &mut told), None, "another");
        clients.get_mut(&1).unwrap().attached = false;
        assert_eq!(attached_change(&clients, &mut told), None, "one detached, one stays");
        clients.remove(&2);
        assert_eq!(attached_change(&clients, &mut told), Some(false), "the last went");
        assert_eq!(attached_change(&clients, &mut told), None, "told already");
        clients.get_mut(&1).unwrap().attached = true;
        assert_eq!(attached_change(&clients, &mut told), Some(true), "attached again");
        clients.get_mut(&1).unwrap().attached = false;
        assert_eq!(attached_change(&clients, &mut told), Some(false), "the last detached");
    }

    #[test]
    fn only_using_a_client_makes_it_the_latest() {
        use termpix_core::input::{MouseButton, ScrollDirection};
        // The pointer passing over another client's window: ignored.
        assert!(hovers_elsewhere(MouseEventKind::Move, Some(1), 2));
        assert!(hovers_elsewhere(MouseEventKind::Leave, Some(1), 2));
        // Over the latest client's: hover effects as usual.
        assert!(!hovers_elsewhere(MouseEventKind::Move, Some(1), 1));
        assert!(!hovers_elsewhere(MouseEventKind::Leave, Some(1), 1));
        // Clicks and scrolling are using the client, wherever they come from.
        for kind in [
            MouseEventKind::Press(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Release(MouseButton::Left),
            MouseEventKind::Scroll(ScrollDirection::Down),
        ] {
            assert!(!hovers_elsewhere(kind, Some(1), 2), "{kind:?}");
        }
    }

    #[test]
    fn a_due_frame_waits_for_queued_events_but_not_for_long() {
        let now = Instant::now();
        // Nothing queued: the frame goes now.
        assert!(!drain_first(false, None, now));
        assert!(!drain_first(false, Some(now), now));
        // Queued events go first, while the frame has not waited long.
        assert!(drain_first(true, None, now));
        assert!(drain_first(true, Some(now - DRAIN_LIMIT / 2), now));
        // A program writing all the time still gets frames.
        assert!(!drain_first(true, Some(now - DRAIN_LIMIT), now));
    }

    #[test]
    fn nothing_to_send_means_no_short_waits() {
        let now = Instant::now();
        let gap = Duration::ZERO;
        let long = Duration::from_secs(3600);
        // A frame is due and a client can take it: right away.
        assert_eq!(wait_for(true, false, true, gap, None, now), Duration::ZERO);
        // Not yet: until it may be made.
        assert_eq!(wait_for(true, false, true, FRAME / 2, None, now), FRAME / 2);
        // Nobody can take it (detached, or all awaiting acknowledgements):
        // no busy loop.
        assert_eq!(wait_for(true, false, false, gap, None, now), long);
        assert_eq!(wait_for(false, true, false, gap, None, now), long);
        assert_eq!(wait_for(false, true, true, gap, None, now), FRAME);
        // Deadlines (timers, debounces) still count.
        assert_eq!(wait_for(true, true, false, gap, Some(now + FRAME), now), FRAME);
    }

    #[test]
    fn frames_wait_for_the_interval_unless_the_user_just_typed() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let mut p = Pacing::new(t0);
        // Nothing for a while: at once; then one per FRAME.
        assert_eq!(p.gap(t0), Duration::ZERO);
        p.made_frame(t0);
        assert_eq!(p.gap(t0 + ms(1)), FRAME - ms(1));
        // A key: its echo and one redraw after it go out at once.
        p.typed(t0 + ms(2));
        assert_eq!(p.gap(t0 + ms(3)), Duration::ZERO);
        p.made_frame(t0 + ms(3));
        assert_eq!(p.gap(t0 + ms(5)), Duration::ZERO);
        p.made_frame(t0 + ms(5));
        // A third waits for the interval.
        assert_eq!(p.gap(t0 + ms(6)), FRAME - ms(1));
        // A frame after the interval leaves the quick ones alone.
        p.typed(t0 + ms(30));
        p.made_frame(t0 + ms(30));
        assert_eq!(p.gap(t0 + ms(31)), Duration::ZERO);
        // Long after the key, the interval holds again.
        p.typed(t0 + ms(40));
        p.made_frame(t0 + ms(40) + TYPED_WINDOW - ms(5));
        assert_eq!(p.gap(t0 + ms(40) + TYPED_WINDOW), FRAME - ms(5));
    }
}
