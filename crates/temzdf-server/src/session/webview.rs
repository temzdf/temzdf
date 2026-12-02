//! Web pages in panes (a prototype, doc/design/webview.md): buffers of the
//! kind `webview`, each a target of the session's one headless Chromium
//! (`temzdf_webview`), started by the first page and ended with the last.
//! Its frames are images shown whole; the mouse goes to it; keys of the
//! `webview` mode act through the actions below.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use temzdf_protocol::script::ScriptValue;
use temzdf_scene::{CopyKind, Frame, ImageKey, Layer, Rect};
use temzdf_webview::{Browser, Incoming, Out, Page, Scroll, cdp};
use termpix_core::geom::CellSize;
use termpix_core::input::{Modifiers, MouseButton, MouseEvent, MouseEventKind, ScrollDirection, ScrollUnit};

use super::{BufferId, Kind, Outcome, PaneId, Session, SessionEvent, statusline};

/// Presses this close in time, at about the same place, count as one
/// double (or triple) click: what `clickCount` tells the page.
const CLICK_TIME: Duration = Duration::from_millis(400);
const CLICK_SLOP: i32 = 4;

/// What draws the pages: the session's browser, or in tests a recorder of
/// what would be sent to one.
pub(super) enum Engine {
    Browser(Browser),
    #[cfg(test)]
    Fake(Arc<tests::Sent>),
}

impl cdp::Send for Engine {
    fn send(&self, session: Option<&str>, method: &str, params: serde_json::Value) -> std::io::Result<u64> {
        match self {
            Self::Browser(b) => b.send(session, method, params),
            #[cfg(test)]
            Self::Fake(f) => f.send(session, method, params),
        }
    }
}

/// A wheel turned with Ctrl held, as the `CtrlWheel` event's amount: wheel
/// notches, positive in (the wheel turned up), screen pixels 100 to the
/// notch. `None` for other events and sideways scrolling.
pub(super) fn ctrl_wheel_notches(kind: &MouseEventKind) -> Option<f64> {
    let notches = match *kind {
        MouseEventKind::Scroll(ScrollDirection::Up) => 1.0,
        MouseEventKind::Scroll(ScrollDirection::Down) => -1.0,
        // Hundredths of a notch, or of a pixel.
        MouseEventKind::ScrollBy { dy, unit: ScrollUnit::Line, .. } => -f64::from(dy) / 100.0,
        MouseEventKind::ScrollBy { dy, unit: ScrollUnit::Pixel, .. } => -f64::from(dy) / 10_000.0,
        _ => return None,
    };
    (notches != 0.0).then_some(notches)
}

/// A web page's buffer.
pub(super) struct WebviewEntry {
    page: Page,
    /// The last frame shown, and its size.
    image: Option<(ImageKey, u32, u32)>,
    /// Why the browser went (shown instead of the page).
    gone: Option<String>,
    /// The last press, for counting clicks: where, when, how many.
    last_press: Option<(i32, i32, Instant, u32)>,
    /// The pane its viewport was last sized for.
    sized_for: Option<PaneId>,
}

impl WebviewEntry {
    /// The image of its last frame.
    #[cfg(test)]
    pub(super) fn image_key(&self) -> Option<ImageKey> {
        self.image.map(|(k, _, _)| k)
    }

    /// Its name as scripts see it: the title, else the URL.
    pub(super) fn name(&self) -> String {
        if self.page.title().is_empty() { self.page.url().to_owned() } else { self.page.title().to_owned() }
    }
}

/// What a page's pane shows: its last frame, or what it waits for.
pub(super) fn frame(entry: Option<&WebviewEntry>, content: Rect, cell: CellSize) -> Frame {
    let Some(e) = entry else { return Frame::default() };
    let (w, h) = (content.w * cell.width, content.h * cell.height);
    if let (None, Some((image, iw, ih))) = (&e.gone, e.image) {
        let layer =
            Layer { key: 0, image, src: Rect::new(0, 0, iw, ih), dst: Rect::new(0, 0, iw.min(w), ih.min(h)), z: 0 };
        // The frame at its own size: the viewport follows the pane, and a
        // frame of the old size shows cut rather than stretched meanwhile.
        let src = Rect::new(0, 0, layer.dst.w, layer.dst.h);
        return Frame { layers: vec![Layer { src, ..layer }], ..Frame::default() };
    }
    let what = match &e.gone {
        Some(why) => format!("the browser exited: {why}"),
        None => format!("{} loading…", e.page.url()),
    };
    let local = Rect::new(0, 0, content.w, content.h);
    Frame { text: vec![statusline::centred(&what, local)], ..Frame::default() }
}

/// A page's status line (nothing of its own yet).
pub(super) fn status(_: Option<&WebviewEntry>) -> termpix_ui::StatusBar {
    termpix_ui::StatusBar::default()
}

impl Session {
    /// The browser, started now if none runs (`exe`).
    fn browser(&mut self, exe: &Path) -> Result<&Engine, String> {
        if self.browser.is_none() {
            let events = self.events.clone();
            let sink: temzdf_webview::Sink = Arc::new(move |m| {
                events(SessionEvent::Webview(m));
            });
            let b = Browser::launch(exe, sink).map_err(|e| e.to_string())?;
            self.browser = Some(Engine::Browser(b));
        }
        Ok(self.browser.as_ref().expect("started"))
    }

    /// Open `url` in a new page shown in pane `pane` instead of what it
    /// shows, the browser being `exe`.
    fn webview_open(&mut self, url: &str, exe: &Path, pane: PaneId) -> Result<PaneId, String> {
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err(format!("not an http(s) URL: {url}"));
        }
        if !self.panes.contains_key(&pane) {
            return Err(format!("no pane {pane}"));
        }
        let size = self.webview_pixels(pane).unwrap_or((800, 600));
        // A browser that went is started again.
        if self.webviews.values().all(|e| e.gone.is_some()) {
            self.browser = None;
        }
        let page = Page::open(self.browser(exe)?, url, size, 1.0).map_err(|e| e.to_string())?;
        let buf = self.alloc_id();
        let entry = WebviewEntry { page, image: None, gone: None, last_press: None, sized_for: Some(pane) };
        self.webviews.insert(buf, entry);
        self.buffer_created(buf);
        self.show_in(pane, buf)?;
        Ok(pane)
    }

    /// Pane `id`'s content in device pixels.
    fn webview_pixels(&self, id: PaneId) -> Option<(u32, u32)> {
        let c = self.panes.get(&id)?.content();
        let cell = self.geometry.cell;
        Some((c.w * cell.width, c.h * cell.height)).filter(|&(w, h)| w > 0 && h > 0)
    }

    /// Pane `id` was laid out: a page's viewport follows it (the pane
    /// focused last, when several show the page).
    pub(super) fn webview_fit(&mut self, id: PaneId) {
        let Some(Kind::Webview { buf }) = self.panes.get(&id).map(|e| &e.kind) else { return };
        let buf = *buf;
        let others_focused = self.panes_showing(buf).len() > 1 && id != self.focus();
        let Some(size) = self.webview_pixels(id) else { return };
        let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else { return };
        if others_focused && e.sized_for.is_some_and(|p| p != id) {
            return;
        }
        e.sized_for = Some(id);
        let _ = e.page.set_shown(b, true);
        let _ = e.page.resize(b, size);
    }

    /// A page no pane shows any more: its frames stop.
    pub(super) fn webview_hidden(&mut self, buf: BufferId) {
        if self.shown(buf) {
            return;
        }
        if let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) {
            let _ = e.page.set_shown(b, false);
        }
    }

    /// A page's buffer goes: its target closes, and the browser with the
    /// last page.
    pub(super) fn webview_remove(&mut self, buf: BufferId) {
        let Some(mut e) = self.webviews.remove(&buf) else { return };
        if let Some(b) = self.browser.as_ref() {
            let _ = e.page.close(b);
        }
        if let Some((key, _, _)) = e.image {
            self.images.remove(key);
        }
        if self.webviews.is_empty() {
            self.browser = None;
        }
    }

    /// The buffer whose page sent `session`'s messages.
    fn webview_by_session(&self, session: Option<&str>) -> Option<BufferId> {
        let s = session?;
        self.webviews.iter().find(|(_, e)| e.page.session() == Some(s)).map(|(b, _)| *b)
    }

    /// A message from the browser.
    pub(super) fn webview_incoming(&mut self, m: Incoming) -> Outcome {
        match m {
            Incoming::Reply { id, result } => {
                let Some(buf) = self.webviews.iter().find(|(_, e)| e.page.owns(id)).map(|(b, _)| *b) else {
                    return Outcome::None;
                };
                let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else {
                    return Outcome::None;
                };
                let outs = e.page.reply(b, id, result).unwrap_or_else(|err| vec![Out::Failed(err.to_string())]);
                self.webview_outs(buf, outs)
            }
            Incoming::Frame { session, ack, frame } => {
                let Some(buf) = self.webview_by_session(session.as_deref()) else { return Outcome::None };
                let Some(e) = self.webviews.get_mut(&buf) else { return Outcome::None };
                match frame {
                    Ok(f) => match e.image {
                        Some((key, _, _)) => {
                            self.images.replace(key, f.width, f.height, f.rgba);
                            e.image = Some((key, f.width, f.height));
                        }
                        None => {
                            let key = self.images.add(f.width, f.height, f.rgba);
                            e.image = Some((key, f.width, f.height));
                        }
                    },
                    Err(why) => eprintln!("temzdf: webview: a frame could not be read: {why}"),
                }
                if let Some(b) = self.browser.as_ref() {
                    let _ = e.page.shown_frame(b, ack);
                }
                Outcome::Redraw
            }
            Incoming::Event { session, method, params } => {
                // Target events name their target; the others their session.
                let buf = match session {
                    Some(s) => self.webview_by_session(Some(&s)),
                    None => {
                        let target = params.pointer("/targetInfo/targetId").and_then(|v| v.as_str());
                        self.webviews
                            .iter()
                            .find(|(_, e)| target.is_some() && e.page.target() == target)
                            .map(|(b, _)| *b)
                    }
                };
                let Some(buf) = buf else { return Outcome::None };
                let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else {
                    return Outcome::None;
                };
                let outs = e.page.event(b, &method, &params).unwrap_or_else(|err| vec![Out::Failed(err.to_string())]);
                self.webview_outs(buf, outs)
            }
            Incoming::Closed(why) => {
                for e in self.webviews.values_mut() {
                    e.gone = Some(why.clone());
                }
                Outcome::Redraw
            }
        }
    }

    /// Do what a page's reply or event asks.
    fn webview_outs(&mut self, buf: BufferId, outs: Vec<Out>) -> Outcome {
        let mut out = Outcome::None;
        for o in outs {
            match o {
                Out::Copied(text) if !text.is_empty() => {
                    self.pane_copied(buf, text, CopyKind::Char, None);
                    out = Outcome::Redraw;
                }
                Out::Copied(_) => {}
                Out::Renamed => out = Outcome::Redraw,
                Out::Failed(why) => eprintln!("temzdf: webview: {why}"),
            }
        }
        out
    }

    /// A mouse event at device pixel `px` of pane `pane`'s content, showing
    /// page `buf`. A wheel turned with Ctrl held is not the page's: it is
    /// the `CtrlWheel` event (the shipped keys zoom with it).
    pub(super) fn webview_mouse(&mut self, pane: PaneId, buf: BufferId, px: &MouseEvent, now: Instant) -> Outcome {
        if px.modifiers.contains(Modifiers::CTRL) && px.kind.is_scroll() {
            if let Some(notches) = ctrl_wheel_notches(&px.kind) {
                let args = [pane as f64, notches, f64::from(px.x), f64::from(px.y)].map(ScriptValue::Num);
                self.event("CtrlWheel", args.to_vec());
            }
            return Outcome::None;
        }
        let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else { return Outcome::None };
        let clicks = match px.kind {
            MouseEventKind::Press(_) => {
                let n = match e.last_press {
                    Some((x, y, t, n))
                        if now.duration_since(t) <= CLICK_TIME
                            && (x - px.x).abs() <= CLICK_SLOP
                            && (y - px.y).abs() <= CLICK_SLOP =>
                    {
                        n % 3 + 1
                    }
                    _ => 1,
                };
                e.last_press = Some((px.x, px.y, now, n));
                n
            }
            _ => e.last_press.map_or(1, |(_, _, _, n)| n),
        };
        let _ = e.page.mouse(b, px, clicks);
        // Releasing the button copies what it selected.
        if let MouseEventKind::Release(MouseButton::Left) = px.kind {
            let _ = e.page.copy(b);
        }
        Outcome::None
    }

    /// The page pane `pane` shows.
    fn webview_of(&self, pane: PaneId) -> Option<BufferId> {
        match self.panes.get(&pane).map(|e| &e.kind) {
            Some(Kind::Webview { buf }) => Some(*buf),
            _ => None,
        }
    }

    /// The `webview.` actions.
    pub(super) fn webview_command(
        &mut self,
        name: &str,
        args: &[ScriptValue],
    ) -> Option<Result<(ScriptValue, Outcome), String>> {
        if !name.starts_with("webview.") {
            return None;
        }
        let opts = args.iter().find(|v| matches!(v, ScriptValue::Map(_)));
        let pane = opts.and_then(|o| o.get("pane")).and_then(ScriptValue::as_num).map_or(self.focus(), |p| p as PaneId);
        if name == "webview.open" {
            return Some((|| {
                let url = args.first().and_then(ScriptValue::as_str).ok_or("webview.open: which URL?")?;
                let exe = opts
                    .and_then(|o| o.get("executable"))
                    .and_then(ScriptValue::as_str)
                    .ok_or("webview.open: which browser (executable)?")?;
                let pane = self.webview_open(url, Path::new(exe), pane).map_err(|e| format!("webview.open: {e}"))?;
                Ok((ScriptValue::Num(pane as f64), Outcome::Redraw))
            })());
        }
        let short = &name["webview.".len()..];
        let Some(buf) = self.webview_of(pane) else {
            return Some(Err(format!("{name}: pane {pane} shows no web page")));
        };
        let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else {
            return Some(Err(format!("{name}: the browser is not running")));
        };
        let done =
            |r: std::io::Result<()>| r.map(|()| (ScriptValue::Null, Outcome::None)).map_err(|e| format!("{name}: {e}"));
        Some(match short {
            "zoom" => Ok((ScriptValue::Num(e.page.zoom()), Outcome::None)),
            "set-zoom" => match args.first().and_then(ScriptValue::as_num).filter(|z| z.is_finite() && *z > 0.0) {
                Some(z) => done(e.page.set_zoom(b, z)),
                None => Err(format!("{name}: a zoom factor (1 is 100%)")),
            },
            "scroll" => match args.first().and_then(ScriptValue::as_str).and_then(Scroll::parse) {
                Some(how) => done(e.page.scroll(b, how)),
                None => Err(format!("{name}: down, up, halfDown, halfUp, pageDown, pageUp, top or bottom")),
            },
            "back" => done(e.page.go(b, -1)),
            "forward" => done(e.page.go(b, 1)),
            "copy" => done(e.page.copy(b)),
            _ => return None,
        })
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::Mutex;

    use serde_json::{Value, json};
    use termpix_core::input::ScrollPhase;

    use super::*;

    /// What would be sent to a browser; ids from 1.
    #[derive(Default)]
    pub(in crate::session) struct Sent(Mutex<Vec<(Option<String>, String, Value)>>);

    impl cdp::Send for Sent {
        fn send(&self, session: Option<&str>, method: &str, params: Value) -> std::io::Result<u64> {
            let mut v = self.0.lock().unwrap();
            v.push((session.map(str::to_owned), method.to_owned(), params));
            Ok(v.len() as u64)
        }
    }

    impl Sent {
        /// The parameters of each `method` sent, oldest first.
        pub(in crate::session) fn of(&self, method: &str) -> Vec<Value> {
            self.0.lock().unwrap().iter().filter(|(_, m, _)| m == method).map(|(_, _, p)| p.clone()).collect()
        }
    }

    impl Session {
        /// A web page shown in pane `pane`, attached (as session `S1`) to a
        /// browser that records what is sent to it.
        pub(in crate::session) fn fake_webview(&mut self, pane: PaneId) -> (BufferId, Arc<Sent>) {
            let sent = Arc::new(Sent::default());
            let size = self.webview_pixels(pane).unwrap_or((800, 600));
            let mut page = Page::open(&*sent, "http://x.test/", size, 1.0).unwrap();
            page.reply(&*sent, 1, Ok(json!({ "targetId": "T1" }))).unwrap();
            page.reply(&*sent, 2, Ok(json!({ "sessionId": "S1" }))).unwrap();
            self.browser = Some(Engine::Fake(sent.clone()));
            let buf = self.alloc_id();
            let entry = WebviewEntry { page, image: None, gone: None, last_press: None, sized_for: Some(pane) };
            self.webviews.insert(buf, entry);
            self.buffer_created(buf);
            self.show_in(pane, buf).unwrap();
            (buf, sent)
        }
    }

    #[test]
    fn ctrl_wheel_amounts_are_notches_in_positive() {
        let by = |dx, dy, unit| MouseEventKind::ScrollBy { dx, dy, unit, phase: ScrollPhase::Touch };
        assert_eq!(ctrl_wheel_notches(&MouseEventKind::Scroll(ScrollDirection::Up)), Some(1.0));
        assert_eq!(ctrl_wheel_notches(&MouseEventKind::Scroll(ScrollDirection::Down)), Some(-1.0));
        assert_eq!(ctrl_wheel_notches(&by(0, -150, ScrollUnit::Line)), Some(1.5), "a notch and a half up");
        assert_eq!(ctrl_wheel_notches(&by(0, 2500, ScrollUnit::Pixel)), Some(-0.25), "25 px down");
        assert_eq!(ctrl_wheel_notches(&MouseEventKind::Scroll(ScrollDirection::Left)), None);
        assert_eq!(ctrl_wheel_notches(&by(300, 0, ScrollUnit::Pixel)), None, "sideways only");
        assert_eq!(ctrl_wheel_notches(&MouseEventKind::Move), None);
    }
}
