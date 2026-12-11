//! Web pages in panes (a prototype, doc/design/webview.md): buffers of the
//! kind `webview`, each a target of the session's one headless Chromium
//! (`temzdf_webview`), started by the first page and ended with the last.
//! Its frames are images shown whole; the mouse goes to it; keys of the
//! `webview` mode act through the actions below. A pinch magnifies it as
//! Chrome's trackpad pinch does: the last frame scaled here while the
//! fingers move, Chromium told once they leave (it draws it sharp).

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use temzdf_protocol::script::ScriptValue;
use temzdf_scene::{CopyKind, Frame, ImageKey, Layer, Rect};
use temzdf_webview::{Browser, Incoming, MAX_MAGNIFY, Out, Page, Scroll, View, cdp};
use termpix_core::geom::CellSize;
use termpix_core::input::{
    Modifiers, MouseButton, MouseEvent, MouseEventKind, PinchPhase, ScrollDirection, ScrollUnit,
};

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

/// Whether `a` and `b` show the same (as far as rounding goes: Chromium
/// reports positions rounded to whole CSS pixels in places).
fn same_view(a: View, b: View) -> bool {
    (a.scale - b.scale).abs() < 1e-3 && (a.x - b.x).abs() < 1.0 && (a.y - b.y).abs() < 1.0
}

/// `from` magnified `to` times (kept between 1 and [`MAX_MAGNIFY`]) about
/// pane pixel `at`, the page drawn `zoom` times larger: the page's point
/// there stays.
fn magnified(from: View, to: f64, at: (f64, f64), zoom: f64) -> View {
    let to = to.clamp(1.0, MAX_MAGNIFY);
    let moved = |a: f64| a / zoom * (1.0 / from.scale - 1.0 / to);
    View { scale: to, x: from.x + moved(at.0), y: from.y + moved(at.1) }
}

/// Where a frame showing `from` goes to show `view` instead: pane pixel
/// `t + p * r` for its pixel `p`, as (`r`, `t`).
fn placement(view: View, from: View, zoom: f64) -> (f64, (f64, f64)) {
    let k = zoom * view.scale;
    (view.scale / from.scale, ((from.x - view.x) * k, (from.y - view.y) * k))
}

/// The pane pixel a pinch of Chromium (showing `from`) is about for it to
/// show `to`: `None` when the magnification stays.
fn pinch_anchor(from: View, to: View, zoom: f64) -> Option<(f64, f64)> {
    let d = 1.0 / from.scale - 1.0 / to.scale;
    (d.abs() > 1e-9).then_some(((to.x - from.x) * zoom / d, (to.y - from.y) * zoom / d))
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
    /// What the last frame shows (the pinch's magnification, where).
    shown: View,
    /// What to show instead, the last frame scaled: a pinch's, until
    /// frames show it (or Chromium says what it did instead).
    view: Option<View>,
    /// Fingers are on the trackpad.
    pinching: bool,
}

impl WebviewEntry {
    /// The image of its last frame.
    #[cfg(test)]
    pub(super) fn image_key(&self) -> Option<ImageKey> {
        self.image.map(|(k, _, _)| k)
    }

    fn new(page: Page, sized_for: PaneId) -> Self {
        Self {
            page,
            image: None,
            gone: None,
            last_press: None,
            sized_for: Some(sized_for),
            shown: View::default(),
            view: None,
            pinching: false,
        }
    }

    /// The pinch's magnification, as shown.
    fn magnify(&self) -> f64 {
        self.view.unwrap_or(self.shown).scale
    }

    /// Magnify it `to` times about pane pixel `at`, from what it shows.
    fn magnify_about(&mut self, to: f64, at: (f64, f64)) {
        let from = self.view.unwrap_or(self.shown);
        self.view = Some(magnified(from, to, at, self.page.zoom()));
    }

    /// Tell Chromium the magnification shown, for it to draw that; what is
    /// shown goes back to its frames when it would change nothing.
    fn settle(&mut self, b: &dyn cdp::Send) {
        let Some(v) = self.view else { return };
        let at = pinch_anchor(self.shown, v, self.page.zoom());
        let sent = at.is_some_and(|at| self.page.pinch(b, v.scale, at).unwrap_or(false));
        if !sent {
            self.view = None;
        }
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
        if let Some(v) = e.view.filter(|v| !same_view(*v, e.shown)) {
            let layers = placed(image, (iw, ih), placement(v, e.shown, e.page.zoom()), (w, h));
            return Frame { layers: layers.into_iter().collect(), ..Frame::default() };
        }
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

/// An image of `size` pixels placed at (`r`, `t`) ([`placement`]) in a pane
/// of `pane` pixels: the part inside it.
fn placed(image: ImageKey, size: (u32, u32), (r, t): (f64, (f64, f64)), pane: (u32, u32)) -> Option<Layer> {
    let axis = |t: f64, len: u32, room: u32| {
        let (a, b) = (t.max(0.0), (t + f64::from(len) * r).min(f64::from(room)));
        let (d0, d1) = (a.round(), b.round());
        let (s0, s1) = (((a - t) / r).round().max(0.0), ((b - t) / r).round().min(f64::from(len)));
        (d1 > d0 && s1 > s0).then_some((d0 as i32, (d1 - d0) as u32, s0 as i32, (s1 - s0) as u32))
    };
    let (dx, dw, sx, sw) = axis(t.0, size.0, pane.0)?;
    let (dy, dh, sy, sh) = axis(t.1, size.1, pane.1)?;
    Some(Layer { key: 0, image, src: Rect::new(sx, sy, sw, sh), dst: Rect::new(dx, dy, dw, dh), z: 0 })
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
            self.drop_browser();
        }
        let page = Page::open(self.browser(exe)?, url, size, 1.0).map_err(|e| e.to_string())?;
        let buf = self.alloc_id();
        self.webviews.insert(buf, WebviewEntry::new(page, pane));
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
        // (Laid out is not shown: every tab's panes and every float are
        // laid out; `webview_visibility` says whether it draws.)
        let _ = e.page.resize(b, size);
    }

    /// Pages draw only while a pane on screen shows them and a client is
    /// attached to see them: the others' frames stop (and their windows
    /// are minimised, `Page::set_shown`), and start again once shown.
    /// Called whenever what is on screen may have changed. A page just
    /// opened is told before the browser attached it (its `show_in` lays
    /// it out): one not to be shown does not start at all.
    pub(super) fn webview_visibility(&mut self) {
        self.webview_shown(true);
    }

    /// Stop the pages not to be shown, start none: before the panes are
    /// laid out, so that a page going out of sight is not resized (its
    /// screencast restarted) first.
    pub(super) fn webview_stop_unseen(&mut self) {
        self.webview_shown(false);
    }

    /// [`Session::webview_visibility`], starting pages only if `start`.
    fn webview_shown(&mut self, start: bool) {
        let Some(b) = self.browser.as_ref() else { return };
        let here: Vec<BufferId> = self.here_panes().into_iter().filter_map(|p| self.pane_buffer(p)).collect();
        for (buf, e) in &mut self.webviews {
            let shown = self.attached && here.contains(buf);
            if start || !shown {
                let _ = e.page.set_shown(b, shown);
            }
        }
    }

    /// Whether any client is attached (the daemon says when that
    /// changes; a frontend of its own is attached from the start): with
    /// none, no page draws.
    pub fn clients_attached(&mut self, any: bool) -> Outcome {
        if self.attached != any {
            self.attached = any;
            self.webview_visibility();
        }
        Outcome::None
    }

    /// End the browser, and forget what it was to answer.
    fn drop_browser(&mut self) {
        self.browser = None;
        self.webviews_closing.clear();
    }

    /// A page's buffer goes: its target closes (once made, if the browser
    /// has not said yet), and the browser with the last page.
    pub(super) fn webview_remove(&mut self, buf: BufferId) {
        let Some(mut e) = self.webviews.remove(&buf) else { return };
        if let Some(b) = self.browser.as_ref() {
            let _ = e.page.close(b);
        }
        if let Some(id) = e.page.creating() {
            self.webviews_closing.insert(id);
        }
        if let Some((key, _, _)) = e.image {
            self.images.remove(key);
        }
        if self.webviews.is_empty() {
            self.drop_browser();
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
                    // A page closed before the browser made it: made now.
                    if self.webviews_closing.remove(&id)
                        && let Some(b) = self.browser.as_ref()
                        && let Err(err) = temzdf_webview::page::close_created(b, result)
                    {
                        eprintln!("temzdf: webview: {err}");
                    }
                    return Outcome::None;
                };
                let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else {
                    return Outcome::None;
                };
                let outs = e.page.reply(b, id, result).unwrap_or_else(|err| vec![Out::Failed(err.to_string())]);
                self.webview_outs(buf, outs)
            }
            Incoming::Frame { session, ack, frame, view } => {
                let Some(buf) = self.webview_by_session(session.as_deref()) else { return Outcome::None };
                let Some(e) = self.webviews.get_mut(&buf) else { return Outcome::None };
                e.shown = view;
                e.page.framed(&view);
                // The magnification shown is Chromium's now.
                if !e.pinching && e.view.is_some_and(|v| same_view(v, view)) {
                    e.view = None;
                }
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
                // Let go at once (reaped, its profile removed), not when
                // the next page opens or the last one closes; the pages
                // keep saying it went.
                self.drop_browser();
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
                // What Chromium did is what is shown (the page may have
                // cancelled the pinch, an edge may have held).
                Out::Pinched(did) => {
                    if let Some(e) = self.webviews.get_mut(&buf).filter(|e| !e.pinching && e.view.is_some()) {
                        e.view = did.filter(|v| !same_view(*v, e.shown));
                        out = Outcome::Redraw;
                    }
                }
                Out::Navigated => {
                    if let Some(e) = self.webviews.get_mut(&buf) {
                        e.view = None;
                        out = Outcome::Redraw;
                    }
                }
            }
        }
        out
    }

    /// A mouse event at device pixel `px` of pane `pane`'s content, showing
    /// page `buf`. A wheel turned with Ctrl held is not the page's: it is
    /// the `CtrlWheel` event (the shipped keys zoom with it).
    pub(super) fn webview_mouse(&mut self, pane: PaneId, buf: BufferId, px: &MouseEvent, now: Instant) -> Outcome {
        if let MouseEventKind::Pinch { delta, phase } = px.kind {
            return self.webview_pinch(buf, delta, phase, (f64::from(px.x), f64::from(px.y)));
        }
        if px.modifiers.contains(Modifiers::CTRL) && px.kind.is_scroll() {
            if let Some(notches) = ctrl_wheel_notches(&px.kind) {
                let args = [pane as f64, notches, f64::from(px.x), f64::from(px.y)].map(ScriptValue::Num);
                self.event("CtrlWheel", args.to_vec());
            }
            return Outcome::None;
        }
        let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else { return Outcome::None };
        // What the page gets moves Chromium's view: its frames are shown.
        let mut out = Outcome::None;
        let moves = matches!(px.kind, MouseEventKind::Press(_)) || px.kind.is_scroll();
        if moves && !e.pinching && e.view.take().is_some() {
            out = Outcome::Redraw;
        }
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
        out
    }

    /// A pinch at pane pixel `at` over page `buf`: the magnification times
    /// `1 + delta / 10000` (kept between 1 and [`MAX_MAGNIFY`]), the page's
    /// point under the fingers staying there, as the Markdown viewer's
    /// (`crates/temzdf-mdview/src/pane.rs`). Shown by scaling the last
    /// frame; when the fingers leave it is rounded to hundredths and
    /// Chromium is told.
    fn webview_pinch(&mut self, buf: BufferId, delta: i32, phase: PinchPhase, at: (f64, f64)) -> Outcome {
        let (Some(e), Some(b)) = (self.webviews.get_mut(&buf), self.browser.as_ref()) else { return Outcome::None };
        e.pinching = phase != PinchPhase::End;
        let mut to = e.magnify() * (1.0 + f64::from(delta) / 10_000.0);
        if !e.pinching {
            to = (to.clamp(1.0, MAX_MAGNIFY) * 100.0).round() / 100.0;
        }
        e.magnify_about(to, at);
        if !e.pinching {
            e.settle(b);
        }
        Outcome::Redraw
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
            "magnify" => Ok((ScriptValue::Num(e.magnify()), Outcome::None)),
            "set-magnify" => match args.first().and_then(ScriptValue::as_num).filter(|m| m.is_finite()) {
                Some(m) => {
                    let (w, h) = e.page.size();
                    e.magnify_about(m, (f64::from(w) / 2.0, f64::from(h) / 2.0));
                    e.settle(b);
                    Ok((ScriptValue::Null, Outcome::Redraw))
                }
                None => Err(format!("{name}: a magnification (1 is none, up to {MAX_MAGNIFY})")),
            },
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

    use super::super::Spot;
    use super::super::floats::FloatSpec;
    use super::*;

    /// What would be sent to a browser; ids from 1.
    #[derive(Default)]
    pub(in crate::session) struct Sent(pub(super) Mutex<Vec<(Option<String>, String, Value)>>);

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
            // Its enables answered: gone to its URL.
            let enables: Vec<u64> = (sent.0.lock().unwrap().iter().enumerate())
                .filter(|(_, (_, m, _))| m == "Page.enable" || m == "Runtime.enable")
                .map(|(i, _)| i as u64 + 1)
                .collect();
            for id in enables {
                page.reply(&*sent, id, Ok(json!({}))).unwrap();
            }
            self.browser = Some(Engine::Fake(sent.clone()));
            let buf = self.alloc_id();
            self.webviews.insert(buf, WebviewEntry::new(page, pane));
            self.buffer_created(buf);
            self.show_in(pane, buf).unwrap();
            (buf, sent)
        }
    }

    /// A page in the focused pane of a session, its first frame (unmagnified)
    /// shown: the session, its events, what is sent, the pane's size.
    fn shown_page() -> (Session, std::sync::mpsc::Receiver<SessionEvent>, Arc<Sent>, (u32, u32)) {
        let (mut s, rx) = super::super::tests::session();
        let pane = s.focus();
        let (buf, sent) = s.fake_webview(pane);
        let size = s.webviews[&buf].page.size();
        frame_of(&mut s, size, View::default());
        (s, rx, sent, size)
    }

    /// A frame of `size` showing `view` comes.
    fn frame_of(s: &mut Session, size: (u32, u32), view: View) {
        let frame =
            Ok(temzdf_webview::Frame { width: size.0, height: size.1, rgba: vec![0; (size.0 * size.1 * 4) as usize] });
        s.webview_incoming(Incoming::Frame { session: Some("S1".into()), ack: 1, frame, view });
    }

    /// The page's layer.
    fn page_layer(s: &mut Session) -> Option<Layer> {
        let buf = s.pane_buffer(s.focus()).unwrap();
        let key = s.webviews[&buf].image_key().unwrap();
        s.frame().layers.into_iter().find(|l| l.image == key)
    }

    /// A pinch at pane pixel `at`.
    fn pinch(s: &mut Session, delta: i32, phase: PinchPhase, at: (i32, i32)) {
        let (c, cell) = (s.panes[&s.focus()].content(), s.geometry.cell);
        let (x, y) = (c.x * cell.width as i32 + at.0, c.y * cell.height as i32 + at.1);
        let kind = MouseEventKind::Pinch { delta, phase };
        let unit = termpix_core::input::CoordUnit::Pixel;
        s.mouse(&MouseEvent { kind, x, y, unit, modifiers: Modifiers::NONE }, Instant::now());
    }

    /// Answer the last command sent with `result`.
    fn answer(s: &mut Session, sent: &Sent, result: Value) {
        let id = sent.0.lock().unwrap().len() as u64;
        s.webview_incoming(Incoming::Reply { id, result: Ok(result) });
    }

    fn magnify(s: &mut Session) -> ScriptValue {
        s.run_command("webview.magnify", &[], Instant::now()).unwrap().0
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_pinch_scales_the_last_frame_about_the_fingers_then_tells_chromium() {
        let (mut s, _rx, sent, (w, h)) = shown_page();
        assert_eq!(page_layer(&mut s).unwrap().src, Rect::new(0, 0, w, h));
        // Twice as large about (200, 100): the frame's quarter there fills the pane.
        pinch(&mut s, 0, PinchPhase::Begin, (200, 100));
        pinch(&mut s, 10_000, PinchPhase::Change, (200, 100));
        let l = page_layer(&mut s).unwrap();
        assert_eq!(l.src, Rect::new(100, 50, w / 2, h / 2), "{l:?}");
        assert_eq!((l.dst.w, l.dst.h), (w, h));
        assert!(sent.of("Input.synthesizePinchGesture").is_empty(), "not while the fingers move");
        // Leaving rounds it to hundredths (2.0006 is 2) and tells Chromium,
        // about the same point.
        pinch(&mut s, 3, PinchPhase::End, (200, 100));
        assert_eq!(magnify(&mut s), ScriptValue::Num(2.0));
        let told = sent.of("Input.synthesizePinchGesture");
        assert_eq!(told.len(), 1);
        assert_eq!((told[0]["x"].as_f64(), told[0]["y"].as_f64()), (Some(200.0), Some(100.0)));
        assert_eq!(told[0]["scaleFactor"], 2.0);
        // The page cancelled it: what Chromium shows is shown.
        answer(&mut s, &sent, json!({}));
        answer(&mut s, &sent, json!({ "cssVisualViewport": { "scale": 1.0, "pageX": 0.0, "pageY": 0.0 } }));
        assert_eq!(page_layer(&mut s).unwrap().src, Rect::new(0, 0, w, h));
        assert_eq!(magnify(&mut s), ScriptValue::Num(1.0));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn shrinking_leaves_blank_until_chromium_s_frame_shows_the_magnification() {
        let (mut s, _rx, sent, (w, h)) = shown_page();
        frame_of(&mut s, (w, h), View { scale: 2.0, x: 100.0, y: 50.0 });
        // Half as large about (200, 100): the frame in a quarter of the pane.
        pinch(&mut s, -5_000, PinchPhase::End, (200, 100));
        let l = page_layer(&mut s).unwrap();
        assert_eq!(l.src, Rect::new(0, 0, w, h));
        let (c, cell) = (s.panes[&s.focus()].content(), s.geometry.cell);
        let at = (c.x * cell.width as i32, c.y * cell.height as i32);
        assert_eq!(l.dst, Rect::new(at.0 + 100, at.1 + 50, w / 2, h / 2), "about the fingers");
        assert_eq!(sent.of("Input.synthesizePinchGesture")[0]["scaleFactor"], 0.5);
        // Chromium's frame at the magnification is shown as it is.
        frame_of(&mut s, (w, h), View { scale: 1.0, x: 0.0, y: 0.0 });
        let l = page_layer(&mut s).unwrap();
        assert_eq!((l.src, l.dst.w), (Rect::new(0, 0, w, h), w));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn set_magnify_is_about_the_middle_kept_to_chromium_s_limits_and_another_page_drops_it() {
        let (mut s, _rx, sent, (w, h)) = shown_page();
        let set =
            |s: &mut Session, m: f64| s.run_command("webview.set-magnify", &[ScriptValue::Num(m)], Instant::now());
        set(&mut s, 9.0).unwrap();
        assert_eq!(magnify(&mut s), ScriptValue::Num(MAX_MAGNIFY));
        let told = sent.of("Input.synthesizePinchGesture");
        assert_eq!(told[0]["scaleFactor"], MAX_MAGNIFY);
        assert_eq!(
            (told[0]["x"].as_f64(), told[0]["y"].as_f64()),
            (Some(f64::from(w) / 2.0), Some(f64::from(h) / 2.0))
        );
        assert!(set(&mut s, f64::NAN).is_err());
        // Another page: unmagnified.
        let nav = json!({ "frame": { "id": "F", "url": "http://x.test/other" } });
        s.webview_incoming(Incoming::Event {
            session: Some("S1".into()),
            method: "Page.frameNavigated".into(),
            params: nav,
        });
        assert_eq!(magnify(&mut s), ScriptValue::Num(1.0));
        assert_eq!(page_layer(&mut s).unwrap().src, Rect::new(0, 0, w, h));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn the_wheel_shows_chromium_s_frames_again() {
        let (mut s, _rx, sent, (w, h)) = shown_page();
        pinch(&mut s, 10_000, PinchPhase::End, (200, 100));
        answer(&mut s, &sent, json!({}));
        assert_ne!(page_layer(&mut s).unwrap().src, Rect::new(0, 0, w, h), "the magnification waits for frames");
        let (c, cell) = (s.panes[&s.focus()].content(), s.geometry.cell);
        let kind = MouseEventKind::Scroll(ScrollDirection::Down);
        let (x, y) = (c.x * cell.width as i32 + 5, c.y * cell.height as i32 + 5);
        let unit = termpix_core::input::CoordUnit::Pixel;
        s.mouse(&MouseEvent { kind, x, y, unit, modifiers: Modifiers::NONE }, Instant::now());
        assert_eq!(page_layer(&mut s).unwrap().src, Rect::new(0, 0, w, h));
        assert_eq!(sent.of("Input.dispatchMouseEvent").len(), 1, "the wheel is the page's");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_page_closed_before_the_browser_made_it_is_closed_once_made_and_nothing_else() {
        let (mut s, _rx) = super::super::tests::session();
        let pane = s.focus();
        // Another page keeps the browser running.
        let (_, sent) = s.fake_webview(pane);
        let open = |s: &mut Session| {
            let page = Page::open(&*sent, "http://y.test/", (800, 600), 1.0).unwrap();
            let id = sent.0.lock().unwrap().len() as u64;
            let buf = s.alloc_id();
            s.webviews.insert(buf, WebviewEntry::new(page, pane));
            s.buffer_created(buf);
            (buf, id)
        };
        let delete = |s: &mut Session, buf: BufferId| {
            s.run_command("delete-buffer", &[ScriptValue::Num(f64::from(buf))], Instant::now()).unwrap();
        };
        let (buf, create) = open(&mut s);
        delete(&mut s, buf);
        let before = sent.0.lock().unwrap().len();
        s.webview_incoming(Incoming::Reply { id: create, result: Ok(json!({ "targetId": "T2" })) });
        let methods: Vec<(String, Value)> =
            sent.0.lock().unwrap()[before..].iter().map(|(_, m, p)| (m.clone(), p.clone())).collect();
        assert_eq!(methods, [("Target.closeTarget".to_owned(), json!({ "targetId": "T2" }))]);
        // Once: a reply taken is not answered again.
        s.webview_incoming(Incoming::Reply { id: create, result: Ok(json!({ "targetId": "T2" })) });
        assert_eq!(sent.0.lock().unwrap().len(), before + 1);
        // A failed one made nothing to close.
        let (buf, create) = open(&mut s);
        delete(&mut s, buf);
        let before = sent.0.lock().unwrap().len();
        s.webview_incoming(Incoming::Reply { id: create, result: Err("no".into()) });
        assert_eq!(sent.0.lock().unwrap().len(), before);
        // Dropped with the browser.
        let (buf, _) = open(&mut s);
        delete(&mut s, buf);
        assert_eq!(s.webviews_closing.len(), 1);
        // (Its pane is the session's last: the buffer goes without it.)
        let last = s.webviews.keys().copied().next().unwrap();
        s.webview_remove(last);
        assert!(s.browser.is_none() && s.webviews_closing.is_empty());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_browser_that_went_is_let_go_at_once_its_pages_saying_so() {
        let (mut s, _rx, _sent, _) = shown_page();
        let buf = s.pane_buffer(s.focus()).unwrap();
        s.webviews_closing.insert(99);
        s.webview_incoming(Incoming::Closed("it crashed".into()));
        assert!(s.browser.is_none(), "let go");
        assert!(s.webviews_closing.is_empty());
        let text = super::super::tests::screen_text(&s.frame(), s.geometry);
        assert!(text.iter().any(|r| r.contains("the browser exited: it crashed")), "{text:#?}");
        // The page goes with nothing to tell.
        s.webview_remove(buf);
        assert!(s.webviews.is_empty() && s.browser.is_none());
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

    /// How many screencasts start and stop while `f` runs.
    fn screencasts(s: &mut Session, sent: &Sent, f: impl FnOnce(&mut Session)) -> (usize, usize) {
        let mark = sent.0.lock().unwrap().len();
        f(s);
        let v = sent.0.lock().unwrap();
        let count = |m: &str| v[mark..].iter().filter(|(_, x, _)| x == m).count();
        (count("Page.startScreencast"), count("Page.stopScreencast"))
    }

    /// The session's PDF document (its first pane's).
    fn pdf_buf(s: &Session) -> BufferId {
        *s.docs.keys().next().unwrap()
    }

    const STARTS: (usize, usize) = (1, 0);
    const STOPS: (usize, usize) = (0, 1);
    const NOTHING: (usize, usize) = (0, 0);

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_page_on_another_tab_stops_drawing_until_its_tab_is_current_again() {
        let (mut s, _rx, sent, _) = shown_page();
        let doc = pdf_buf(&s);
        assert_eq!(
            screencasts(&mut s, &sent, |s| {
                s.add_pane(doc, Spot::NewTab).unwrap();
            }),
            STOPS
        );
        // Laid out again (every tab's panes are), it stays stopped.
        assert_eq!(screencasts(&mut s, &sent, |s| s.relayout()), NOTHING);
        assert_eq!(screencasts(&mut s, &sent, |s| s.enter_tab(0)), STARTS);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_page_shown_on_two_tabs_draws_on_either() {
        let (mut s, _rx, sent, _) = shown_page();
        let page = s.pane_buffer(s.focus()).unwrap();
        s.add_pane(page, Spot::NewTab).unwrap();
        assert_eq!(s.cur_ws().tab, 1);
        let (_, stops) = screencasts(&mut s, &sent, |s| {
            s.enter_tab(0);
            s.enter_tab(1);
        });
        assert_eq!(stops, 0, "stopped on the way");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_page_in_hidden_floats_stops_drawing_until_they_show_again() {
        let (mut s, _rx, sent, _) = shown_page();
        let tiled = s.focus();
        let page = s.pane_buffer(tiled).unwrap();
        s.add_pane(page, Spot::Float(FloatSpec::default())).unwrap();
        s.show_in(tiled, pdf_buf(&s)).unwrap();
        assert_eq!(screencasts(&mut s, &sent, |s| s.toggle_floats().unwrap()), STOPS);
        assert_eq!(screencasts(&mut s, &sent, |s| s.toggle_floats().unwrap()), STARTS);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn pages_stop_drawing_while_no_client_is_attached() {
        let (mut s, _rx, sent, _) = shown_page();
        assert_eq!(
            screencasts(&mut s, &sent, |s| {
                s.clients_attached(false);
            }),
            STOPS
        );
        // Laid out again (a resize), nobody sees it still.
        assert_eq!(screencasts(&mut s, &sent, |s| s.relayout()), NOTHING);
        assert_eq!(
            screencasts(&mut s, &sent, |s| {
                s.clients_attached(true);
            }),
            STARTS
        );
        assert_eq!(
            screencasts(&mut s, &sent, |s| {
                s.clients_attached(true);
            }),
            NOTHING,
            "attached already"
        );
    }
}
