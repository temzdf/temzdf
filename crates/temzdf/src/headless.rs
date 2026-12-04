//! `--render-frame`: render one screen of the viewer into a PNG without a
//! terminal. Runs the same `Session` as the interactive mode (with its worker
//! threads), waits until all work is done after each key, and replays the
//! compositor output through termpix's mock terminal, so the image is what a
//! kitty-compatible terminal would show.
//!
//! Input comes as keys (`--keys`, each run to its end) or as a timeline of
//! keys, mouse events and forward searches (`--events`, see
//! [`parse_events`]) replayed on a simulated clock: wheel acceleration,
//! easing, link previews and other timers see the same times as in the run
//! that was recorded.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use temzdf_scene::Hints;
use temzdf_server::forward::Forward;
use temzdf_server::session::{Session, SessionEvent};
use temzdf_tty::Presenter;
use termpix::compositor::{Backend, Compositor};
use termpix::geom::Geometry;
use termpix::graphics::Medium;
use termpix::input::{CoordUnit, KeyEvent, Modifiers, MouseButton, MouseEvent, MouseEventKind, ScrollDirection};
use termpix::mock::MockTerminal;

pub struct FrameOptions {
    pub geometry: Geometry,
    /// 0-based page to scroll to.
    pub page: Option<usize>,
    /// Zoom (pixels per point); fit width when `None`.
    pub scale: Option<f32>,
    /// Keys to press before rendering (see [`parse_keys`]).
    pub keys: Option<String>,
    /// Or a timeline of input to replay (see [`parse_events`]).
    pub events: Option<Vec<Timed>>,
    /// Blend translucent layers in linear light (as kitty does).
    pub linear_blending: bool,
    /// Write the text of the screen here (as `render-session --text`).
    pub text: Option<PathBuf>,
    /// Write a mask of the cells the terminal draws itself here (as
    /// `render-session --mask`).
    pub mask: Option<PathBuf>,
    /// Write the cells the terminal draws as bytes here, and a mask of those
    /// to compare with a terminal's drawing of them (as `render-session
    /// --ansi` and `--cells`).
    pub ansi: Option<PathBuf>,
    pub cells: Option<PathBuf>,
    /// This configuration script on top of the shipped defaults (never the
    /// user's own).
    pub config: Option<PathBuf>,
}

/// Parse keys in Vim's `feedkeys` notation (`jjj++02G/needle<CR>`).
pub fn parse_keys(spec: &str) -> Result<Vec<KeyEvent>> {
    if spec.is_empty() {
        return Ok(Vec::new());
    }
    Ok(temzdf_server::keymap::notation::parse(spec)?.into_iter().map(|k| k.event()).collect())
}

/// An input of a replay, at a time since the start.
#[derive(Debug)]
pub struct Timed {
    pub at: Duration,
    pub input: Input,
}

#[derive(Debug)]
pub enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
    /// A SyncTeX forward search (as `temzdf --forward` sends).
    Forward(Forward),
    /// Render the screen as it is at this time.
    End,
}

/// The first word of `s` and the rest after the blanks that follow it.
fn first_word(s: &str) -> (&str, &str) {
    let s = s.trim_start();
    let end = s.find(char::is_whitespace).unwrap_or(s.len());
    (&s[..end], s[end..].trim_start())
}

/// Parse a timeline, one input per line, times in milliseconds since the
/// start, coordinates in pixels of the screen (`#` starts a comment):
///
/// ```text
/// 0     key jj<C-f>             keys in Vim's feedkeys notation
/// 120   press 160 412 left      press, release, drag: X Y BUTTON [MODS]
/// 150   drag 160 430 left
/// 180   release 160 430 left
/// 200   move 300 200            move, leave: X Y [MODS]
/// 230   wheel down 300 200 C    wheel up|down|left|right X Y [MODS]
/// 900   forward 12 0 a b.tex    forward search: LINE COLUMN FILE
/// 1500  end                     render at this time (else when settled)
/// ```
///
/// MODS are letters: C (Ctrl), S (Shift), A (Alt). A forward search's FILE
/// is the rest of the line, blanks and `#` included.
pub fn parse_events(text: &str) -> Result<Vec<Timed>> {
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let bad = || anyhow::anyhow!("line {}: {:?}", n + 1, line.trim());
        let (ms, rest) = first_word(line);
        if let ("forward", rest) = first_word(rest) {
            let at = Duration::from_millis(ms.parse().map_err(|_| bad())?);
            let (line_no, rest) = first_word(rest);
            let (column, file) = first_word(rest);
            let (Ok(line_no), Ok(column)) = (line_no.parse(), column.parse()) else { return Err(bad()) };
            if file.is_empty() {
                return Err(bad());
            }
            let file = PathBuf::from(file);
            out.push(Timed { at, input: Input::Forward(Forward { file, line: line_no, column }) });
            continue;
        }
        // A comment is a word that starts with `#` (keys may be `#`).
        let words_of = |line: &str| -> Vec<String> {
            let mut words: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
            let keys_at = (words.get(1).map(String::as_str) == Some("key")).then_some(2);
            if let Some(i) = words.iter().enumerate().position(|(i, w)| w.starts_with('#') && Some(i) != keys_at) {
                words.truncate(i);
            }
            words
        };
        let all = words_of(line);
        if all.is_empty() {
            continue;
        }
        let mut words = all.iter().map(String::as_str);
        let at = Duration::from_millis(words.next().and_then(|w| w.parse().ok()).ok_or_else(bad)?);
        let what = words.next().ok_or_else(bad)?;
        if what == "key" {
            // Key notation has no spaces: the keys are one word.
            let keys = words.next().unwrap_or("");
            out.extend(parse_keys(keys)?.into_iter().map(|k| Timed { at, input: Input::Key(k) }));
            continue;
        }
        if what == "end" {
            out.push(Timed { at, input: Input::End });
            continue;
        }
        let words: Vec<&str> = words.collect();
        let (dir, rest) = match what {
            "wheel" => (words.first().copied(), words.get(1..).unwrap_or(&[])),
            _ => (None, &words[..]),
        };
        let num = |i: usize| rest.get(i).and_then(|w| w.parse::<i32>().ok()).ok_or_else(bad);
        let (x, y) = (num(0)?, num(1)?);
        let button = || match rest.get(2).copied() {
            Some("left") => Ok(MouseButton::Left),
            Some("middle") => Ok(MouseButton::Middle),
            Some("right") => Ok(MouseButton::Right),
            _ => Err(bad()),
        };
        let (kind, mods) = match what {
            "press" => (MouseEventKind::Press(button()?), rest.get(3)),
            "release" => (MouseEventKind::Release(button()?), rest.get(3)),
            "drag" => (MouseEventKind::Drag(button()?), rest.get(3)),
            "move" => (MouseEventKind::Move, rest.get(2)),
            "leave" => (MouseEventKind::Leave, rest.get(2)),
            "wheel" => {
                let dir = match dir {
                    Some("up") => ScrollDirection::Up,
                    Some("down") => ScrollDirection::Down,
                    Some("left") => ScrollDirection::Left,
                    Some("right") => ScrollDirection::Right,
                    _ => return Err(bad()),
                };
                (MouseEventKind::Scroll(dir), rest.get(2))
            }
            _ => return Err(bad()),
        };
        let mut modifiers = Modifiers::NONE;
        for c in mods.copied().unwrap_or("").chars() {
            modifiers |= match c {
                'C' => Modifiers::CTRL,
                'S' => Modifiers::SHIFT,
                'A' => Modifiers::ALT,
                _ => return Err(bad()),
            };
        }
        out.push(Timed { at, input: Input::Mouse(MouseEvent { kind, x, y, unit: CoordUnit::Pixel, modifiers }) });
    }
    Ok(out)
}

/// Writes the input an interactive viewer handles, as a timeline for
/// [`parse_events`] (`TEMZDF_RECORD_INPUT=FILE`): with the viewer's own clock
/// and the terminal's own coordinates, so a replay sees what the viewer saw
/// (not what a test sent: terminals deliver late, batch, or offset).
pub struct Recorder {
    out: std::io::BufWriter<std::fs::File>,
    start: Instant,
}

impl Recorder {
    /// From `TEMZDF_RECORD_INPUT`, if set.
    pub fn from_env() -> Result<Option<Self>> {
        let Some(path) = std::env::var_os("TEMZDF_RECORD_INPUT") else { return Ok(None) };
        let file = std::fs::File::create(&path).with_context(|| format!("TEMZDF_RECORD_INPUT={path:?}"))?;
        Ok(Some(Self { out: std::io::BufWriter::new(file), start: Instant::now() }))
    }

    fn line(&mut self, now: Instant, what: &str) {
        use std::io::Write;
        let ms = now.saturating_duration_since(self.start).as_millis();
        let _ = writeln!(self.out, "{ms} {what}");
        let _ = self.out.flush();
    }

    /// A forward search, as it came (`temzdf --forward`, or the viewer's
    /// own `--forward`).
    pub fn forward(&mut self, req: &Forward, now: Instant) {
        self.line(now, &format!("forward {} {} {}", req.line, req.column, req.file.display()));
    }

    pub fn key(&mut self, k: &KeyEvent, now: Instant) {
        if k.kind == termpix::input::KeyEventKind::Release || matches!(k.code, termpix::input::KeyCode::Modifier(_)) {
            return;
        }
        let keys = temzdf_server::keymap::Stroke::of(k).notation();
        self.line(now, &format!("key {keys}"));
    }

    /// Mouse events in pixels (cells, as inside multiplexers, are not
    /// recorded: a replay needs the pixel).
    pub fn mouse(&mut self, m: &MouseEvent, now: Instant) {
        if m.unit != CoordUnit::Pixel {
            return;
        }
        let button = |b: &MouseButton| match b {
            MouseButton::Left => Some("left"),
            MouseButton::Middle => Some("middle"),
            MouseButton::Right => Some("right"),
            _ => None,
        };
        let what = match &m.kind {
            MouseEventKind::Press(b) => button(b).map(|b| format!("press {} {} {b}", m.x, m.y)),
            MouseEventKind::Release(b) => button(b).map(|b| format!("release {} {} {b}", m.x, m.y)),
            MouseEventKind::Drag(b) => button(b).map(|b| format!("drag {} {} {b}", m.x, m.y)),
            MouseEventKind::Move => Some(format!("move {} {}", m.x, m.y)),
            MouseEventKind::Leave => Some(format!("leave {} {}", m.x, m.y)),
            // Only GUI clients send amounts and pinches; this viewer runs in a terminal.
            MouseEventKind::ScrollBy { .. } | MouseEventKind::Pinch { .. } => None,
            MouseEventKind::Scroll(d) => {
                let d = match d {
                    ScrollDirection::Up => "up",
                    ScrollDirection::Down => "down",
                    ScrollDirection::Left => "left",
                    ScrollDirection::Right => "right",
                };
                Some(format!("wheel {d} {} {}", m.x, m.y))
            }
        };
        let Some(mut what) = what else { return };
        let mods: String = [(Modifiers::CTRL, 'C'), (Modifiers::SHIFT, 'S'), (Modifiers::ALT, 'A')]
            .into_iter()
            .filter(|(f, _)| m.modifiers.contains(*f))
            .map(|(_, c)| c)
            .collect();
        if !mods.is_empty() {
            what = format!("{what} {mods}");
        }
        self.line(now, &what);
    }
}

/// The simulated clock's step while time passes in a replay (a frame).
const STEP: Duration = Duration::from_millis(16);

/// Let simulated time pass until `to`: timers, animations, whatever the
/// workers finished meanwhile, and a frame each step with the work it asks
/// for done (the pages it shows loaded), as a terminal's viewer draws while
/// time passes. An autoscrolling selection then reaches the text of the
/// pages it scrolls onto.
fn advance(session: &mut Session, rx: &Receiver<SessionEvent>, now: &mut Instant, to: Instant) -> Result<()> {
    while *now < to {
        *now = (*now + STEP).min(to);
        session.poll(*now);
        // Events no work waits for (the file watcher's) come too.
        while let Ok(ev) = rx.try_recv() {
            session.handle(ev, *now);
        }
        settle(session, rx, *now)?;
    }
    Ok(())
}

/// Run animations started by an input to their end (at most 3.2 s).
fn run_out(session: &mut Session, now: &mut Instant) {
    for _ in 0..200 {
        if !session.is_animating() {
            break;
        }
        *now += STEP;
        session.tick(*now);
    }
}

/// Longest wait for the worker threads.
const WORK_TIMEOUT: Duration = Duration::from_secs(20);

pub fn render_frame(pdf_path: &Path, out: &Path, opts: &FrameOptions) -> Result<()> {
    let name = crate::app::session_name(pdf_path);
    let (tx, rx) = mpsc::channel::<SessionEvent>();
    let sink = crate::app::sink(&tx, |e| e);
    // The shipped default configuration maps the keys (no user
    // configuration), with --config's script if given.
    let mut script = match &opts.config {
        Some(config) => crate::config::script_settings(false, Some(config))?,
        None => crate::config::script_settings(true, None)?,
    };
    // A frame rendered keeps nothing: the scripts' storage.local in memory.
    if let Some(s) = &mut script {
        s.clean = true;
    }
    let settings = crate::config::settings(false, script);
    // A Layered terminal over inline transfers, like the mock terminal.
    let mut session = Session::new(name, opts.geometry, Hints::default(), settings, sink);
    // The frames rendered are its client's.
    session.clients_attached(true);
    session.start(temzdf_server::action::PaneSpec::File(pdf_path.to_owned()), None)?;
    // Simulated clock, so animations started by keys settle deterministically.
    let mut now = Instant::now();
    while session.is_starting() {
        let ev = rx.recv_timeout(WORK_TIMEOUT).context("opening the document")?;
        session.handle(ev, now);
    }
    if let Some(e) = session.error() {
        bail!("{e}");
    }
    crate::app::apply_view(&mut session, opts.page, opts.scale, now);
    let mut comp = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, opts.geometry);
    let mut presenter = Presenter::new();
    // The first screen is up (its pages and links loaded, the
    // configuration's hooks run) before any input, as in a terminal: a key
    // held for a running script would be replayed with no time to animate.
    settle(&mut session, &rx, now)?;
    for key in parse_keys(opts.keys.as_deref().unwrap_or(""))? {
        session.key(&key, now);
        // Mapped functions run in the script host: what they start begins
        // once settled, then runs to its end.
        settle(&mut session, &rx, now)?;
        run_out(&mut session, &mut now);
        // Later keys may depend on the results (search hits, loaded pages).
        settle(&mut session, &rx, now)?;
    }
    if let Some(events) = &opts.events {
        let start = now;
        let mut ended = false;
        for t in events {
            advance(&mut session, &rx, &mut now, start + t.at)?;
            match &t.input {
                Input::Key(k) => {
                    session.key(k, now);
                }
                Input::Mouse(m) => {
                    session.mouse(m, now);
                }
                Input::Forward(req) => {
                    session.forward(req.clone(), now);
                }
                Input::End => {
                    ended = true;
                    break;
                }
            }
            settle(&mut session, &rx, now)?;
        }
        if !ended {
            run_out(&mut session, &mut now);
        }
    }
    let frame = settle(&mut session, &rx, now)?;
    presenter.sync(&mut comp, session.images());
    let mut bytes = Vec::new();
    comp.present(&presenter.layers(&frame.layers), &mut bytes)?;
    let mut term = MockTerminal::new(opts.geometry, [0, 0, 0, 255]);
    if opts.linear_blending {
        term.set_blending(termpix::raster::Blending::Linear);
    }
    term.feed(&bytes);
    let outputs = crate::snapshot::Outputs {
        text: opts.text.as_deref(),
        mask: opts.mask.as_deref(),
        ansi: opts.ansi.as_deref(),
        cells: opts.cells.as_deref(),
    };
    crate::snapshot::write_outputs(&term.render(), &frame, opts.geometry, out, outputs)
}

/// Build frames and handle the workers' results until nothing is left to do;
/// returns the final frame.
fn settle(session: &mut Session, rx: &Receiver<SessionEvent>, now: Instant) -> Result<temzdf_scene::Frame> {
    loop {
        // Requests (searches) go to the workers; effects have nowhere to go.
        session.take_effects();
        let frame = session.frame();
        if session.is_idle() {
            return Ok(frame);
        }
        let ev = rx.recv_timeout(WORK_TIMEOUT).context("waiting for the document's threads")?;
        session.handle(ev, now);
        while let Ok(ev) = rx.try_recv() {
            session.handle(ev, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot create files outside its isolation")]
    fn timelines_with_aligned_columns_and_hashes() {
        let keys = |text: &str| -> Vec<String> {
            parse_events(text)
                .unwrap()
                .into_iter()
                .filter_map(|t| match t.input {
                    Input::Key(k) => Some(temzdf_server::keymap::Stroke::of(&k).notation()),
                    _ => None,
                })
                .collect()
        };
        // As the doc comment writes them: columns aligned with spaces.
        assert_eq!(keys("0     key jj<C-f>\n"), ["j", "j", "<C-f>"]);
        assert_eq!(keys("0\tkey\tG   # to the end\n# a comment\n"), ["G"]);
        assert_eq!(keys("0 key #\n"), ["#"]);
        // A forward search needs its line, column and file.
        for bad in ["0 forward 12 0\n", "0 forward 12 x a.tex\n", "0 forward\n", "x forward 1 0 a.tex\n"] {
            assert!(parse_events(bad).is_err(), "{bad:?}");
        }
        // What the recorder writes for '#' and Alt+'#' replays as those keys.
        let path = std::env::temp_dir().join(format!("temzdf-record-hash-{}.txt", std::process::id()));
        let start = Instant::now();
        let mut r = Recorder { out: std::io::BufWriter::new(std::fs::File::create(&path).unwrap()), start };
        let hash = KeyEvent::new(termpix::input::KeyCode::Char('#'), Modifiers::NONE);
        let alt_hash = KeyEvent::new(termpix::input::KeyCode::Char('#'), Modifiers::ALT);
        r.key(&hash, start);
        r.key(&alt_hash, start);
        drop(r);
        let back = keys(&std::fs::read_to_string(&path).unwrap());
        std::fs::remove_file(&path).unwrap();
        assert_eq!(back, ["#", "<M-#>"]);
    }

    #[test]
    fn what_the_recorder_writes_replays_as_the_same_input() {
        let path = std::env::temp_dir().join(format!("temzdf-record-{}.txt", std::process::id()));
        let file = std::fs::File::create(&path).unwrap();
        let start = Instant::now();
        let mut r = Recorder { out: std::io::BufWriter::new(file), start };
        let at = |ms| start + Duration::from_millis(ms);
        let mouse = |kind, modifiers| MouseEvent { kind, x: 451, y: 301, unit: CoordUnit::Pixel, modifiers };
        let input = [
            (0, Input::Key(parse_keys("<C-f>").unwrap()[0].clone())),
            (5, Input::Key(parse_keys("<lt>").unwrap()[0].clone())),
            (30, Input::Mouse(mouse(MouseEventKind::Scroll(ScrollDirection::Down), Modifiers::CTRL))),
            (60, Input::Mouse(mouse(MouseEventKind::Press(MouseButton::Left), Modifiers::NONE))),
            (90, Input::Mouse(mouse(MouseEventKind::Drag(MouseButton::Left), Modifiers::SHIFT))),
            (95, Input::Mouse(mouse(MouseEventKind::Release(MouseButton::Left), Modifiers::NONE))),
            (99, Input::Mouse(mouse(MouseEventKind::Leave, Modifiers::NONE))),
            // The file's blanks and `#` are its own.
            (110, Input::Forward(Forward { file: "dir with  blanks/#1 a.tex".into(), line: 12, column: 3 })),
        ];
        for (ms, i) in &input {
            match i {
                Input::Key(k) => r.key(k, at(*ms)),
                Input::Mouse(m) => r.mouse(m, at(*ms)),
                Input::Forward(f) => r.forward(f, at(*ms)),
                Input::End => {}
            }
        }
        // Cells (inside multiplexers) are left out.
        r.mouse(&MouseEvent { unit: CoordUnit::Cell, ..mouse(MouseEventKind::Move, Modifiers::NONE) }, at(120));
        drop(r);
        let back = parse_events(&std::fs::read_to_string(&path).unwrap()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(back.len(), input.len());
        for ((ms, want), got) in input.iter().zip(&back) {
            assert_eq!(got.at, Duration::from_millis(*ms));
            match (want, &got.input) {
                (Input::Key(a), Input::Key(b)) => assert_eq!((a.code, a.modifiers), (b.code, b.modifiers)),
                (Input::Mouse(a), Input::Mouse(b)) => assert_eq!(a, b),
                (Input::Forward(a), Input::Forward(b)) => assert_eq!(a, b),
                other => panic!("{other:?}"),
            }
        }
    }
}
