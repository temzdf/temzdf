//! One web page: a browser target (a tab) attached in flat mode, its
//! viewport sized to a pane and scaled by a zoom (as the browser's own
//! zoom: the page laid out narrower and drawn larger), its frames coming as
//! a screencast, magnified by pinches as Chrome's trackpad pinch does (the
//! visual viewport scaled, nothing laid out again). Commands go out
//! through [`cdp::Send`]; replies and events
//! come back through [`Page::reply`] and [`Page::event`], which say what
//! the session should do about them ([`Out`]).

use std::collections::HashMap;
use std::io;

use serde_json::{Value, json};
use termpix_core::input::{Modifiers, MouseButton, MouseEvent, MouseEventKind, ScrollDirection, ScrollUnit};

use crate::cdp::{self, View};

/// The most a pinch magnifies: Chromium's limit for pages not laid out as
/// mobile ones (`Emulation.setPageScaleFactor` and pinches stop at 4).
pub const MAX_MAGNIFY: f64 = 4.0;

/// How fast `Input.synthesizePinchGesture` moves its fingers (pixels a
/// second): about a tenth of a second for a doubling, where its default
/// (800) takes a third.
const PINCH_SPEED: u32 = 100_000;

/// What a reply or an event asks of the session.
#[derive(Debug, PartialEq)]
pub enum Out {
    /// The selection's text, read for copying (empty: none).
    Copied(String),
    /// The title or the URL changed.
    Renamed,
    /// Something failed (a command's error).
    Failed(String),
    /// A pinch sent ([`Page::pinch`]) is over: what the page shows now
    /// (`None`: unknown, it could not be read). The page may have
    /// cancelled it (its `wheel` events with `ctrlKey`).
    Pinched(Option<View>),
    /// The top frame went to another page (or loaded again): not
    /// magnified any more.
    Navigated,
}

/// What a sent command's reply is for.
#[derive(Debug)]
enum Pending {
    Create,
    Attach,
    /// `Page.enable` or `Runtime.enable`: the page goes to its URL once
    /// both have replied ([`Page::go_to_url`]).
    Enable,
    /// The target's window (`Browser.getWindowForTarget`).
    Window,
    Selection,
    /// `document.title`, read after a load.
    Title,
    History(i32),
    /// A pinch: the view is read once it is over.
    Pinch,
    /// The view, read after a pinch.
    Magnified,
    /// Nothing to do but report an error.
    Other,
}

/// A page's keyboard scrolling.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scroll {
    Down,
    Up,
    HalfDown,
    HalfUp,
    PageDown,
    PageUp,
    Top,
    Bottom,
}

impl Scroll {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "down" => Self::Down,
            "up" => Self::Up,
            "halfDown" => Self::HalfDown,
            "halfUp" => Self::HalfUp,
            "pageDown" => Self::PageDown,
            "pageUp" => Self::PageUp,
            "top" => Self::Top,
            "bottom" => Self::Bottom,
            _ => return None,
        })
    }

    fn script(self) -> &'static str {
        match self {
            Self::Down => "window.scrollBy(0, 40)",
            Self::Up => "window.scrollBy(0, -40)",
            Self::HalfDown => "window.scrollBy(0, innerHeight / 2)",
            Self::HalfUp => "window.scrollBy(0, -innerHeight / 2)",
            Self::PageDown => "window.scrollBy(0, innerHeight * 0.9)",
            Self::PageUp => "window.scrollBy(0, -innerHeight * 0.9)",
            Self::Top => "window.scrollTo(0, 0)",
            Self::Bottom => "window.scrollTo(0, document.scrollingElement.scrollHeight)",
        }
    }
}

/// A web page.
#[derive(Debug)]
pub struct Page {
    target: Option<String>,
    session: Option<String>,
    /// Its window's id, minimised while the page is hidden.
    window: Option<i64>,
    /// Where it was asked to go; the URL it is at once it says.
    url: String,
    title: String,
    zoom: f64,
    /// The pinch's magnification as the last frame showed it.
    magnify: f64,
    /// The viewport in device pixels (the pane's content).
    size: (u32, u32),
    /// Whether frames should come (it is shown).
    shown: bool,
    /// `Page.enable` and `Runtime.enable` not replied to yet.
    enabling: u32,
    /// Whether it was sent to its URL: its screencast starts then (if
    /// shown), not before.
    navigated: bool,
    pending: HashMap<u64, Pending>,
}

impl Page {
    /// Open `url` in a new target, `size` device pixels at `zoom`.
    pub fn open(conn: &dyn cdp::Send, url: &str, size: (u32, u32), zoom: f64) -> io::Result<Self> {
        let mut page = Self {
            target: None,
            session: None,
            window: None,
            url: url.to_owned(),
            title: String::new(),
            zoom,
            magnify: 1.0,
            size,
            shown: true,
            enabling: 0,
            navigated: false,
            pending: HashMap::new(),
        };
        // A window of its own: as tabs of one window, Chromium stops the ones
        // not in front, and another page opened stopped this one's frames.
        let id = conn.send(None, "Target.createTarget", json!({ "url": "about:blank", "newWindow": true }))?;
        page.pending.insert(id, Pending::Create);
        Ok(page)
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn zoom(&self) -> f64 {
        self.zoom
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The pinch's magnification (1 is none) as the last frame showed it.
    pub fn magnify(&self) -> f64 {
        self.magnify
    }

    /// A frame showing `view` came.
    pub fn framed(&mut self, view: &View) {
        self.magnify = view.scale;
    }

    /// The target's id, once created.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// The session its events carry, once attached.
    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Whether the reply to `id` is this page's.
    pub fn owns(&self, id: u64) -> bool {
        self.pending.contains_key(&id)
    }

    /// Send to the attached target; nothing before it is (what it would set
    /// is applied when it attaches).
    fn send(&mut self, conn: &dyn cdp::Send, method: &str, params: Value, what: Pending) -> io::Result<()> {
        let Some(s) = self.session.clone() else { return Ok(()) };
        let id = conn.send(Some(&s), method, params)?;
        self.pending.insert(id, what);
        Ok(())
    }

    /// The reply to one of this page's commands.
    pub fn reply(&mut self, conn: &dyn cdp::Send, id: u64, result: Result<Value, String>) -> io::Result<Vec<Out>> {
        let Some(what) = self.pending.remove(&id) else { return Ok(Vec::new()) };
        if let Pending::Pinch = what {
            // Over, done or not: what it left is read.
            self.send(conn, "Page.getLayoutMetrics", json!({}), Pending::Magnified)?;
            return Ok(result.err().map(Out::Failed).into_iter().collect());
        }
        if let Pending::Enable = what {
            // Answered, failed or not: a failed one is not waited for.
            self.enabling = self.enabling.saturating_sub(1);
            if self.enabling == 0 {
                self.go_to_url(conn)?;
            }
            return Ok(result.err().map(Out::Failed).into_iter().collect());
        }
        if let (Pending::Magnified, Err(e)) = (&what, &result) {
            return Ok(vec![Out::Failed(e.clone()), Out::Pinched(None)]);
        }
        let r = match result {
            Ok(r) => r,
            Err(e) => return Ok(vec![Out::Failed(e)]),
        };
        match what {
            Pending::Create => {
                let target = r.get("targetId").and_then(Value::as_str).unwrap_or_default().to_owned();
                let id = conn.send(None, "Target.attachToTarget", json!({ "targetId": target, "flatten": true }))?;
                self.pending.insert(id, Pending::Attach);
                let id = conn.send(None, "Browser.getWindowForTarget", json!({ "targetId": target }))?;
                self.pending.insert(id, Pending::Window);
                self.target = Some(target);
            }
            Pending::Window => {
                self.window = r.get("windowId").and_then(Value::as_i64);
                if !self.shown {
                    self.window_state(conn, "minimized")?;
                }
            }
            Pending::Attach => {
                self.session = r.get("sessionId").and_then(Value::as_str).map(str::to_owned);
                // The URL waits for the enables: sent at once, the navigation
                // could commit and load before Chromium applied them, and
                // none of the events the title is read on would come.
                if self.session.is_some() {
                    self.enabling = 2;
                }
                self.send(conn, "Page.enable", json!({}), Pending::Enable)?;
                self.send(conn, "Runtime.enable", json!({}), Pending::Enable)?;
                self.send(conn, "Emulation.setScrollbarsHidden", json!({ "hidden": true }), Pending::Other)?;
                self.metrics(conn)?;
            }
            Pending::Title => {
                let title = r.pointer("/result/value").and_then(Value::as_str).unwrap_or_default();
                if title != self.title {
                    self.title = title.to_owned();
                    return Ok(vec![Out::Renamed]);
                }
            }
            Pending::Selection => {
                let text = r.pointer("/result/value").and_then(Value::as_str).unwrap_or_default();
                return Ok(vec![Out::Copied(text.to_owned())]);
            }
            Pending::History(delta) => {
                let at = r.get("currentIndex").and_then(Value::as_i64).unwrap_or(0) + i64::from(delta);
                let entry = r.get("entries").and_then(Value::as_array).and_then(|e| e.get(usize::try_from(at).ok()?));
                if let Some(id) = entry.and_then(|e| e.get("id")).and_then(Value::as_i64) {
                    self.send(conn, "Page.navigateToHistoryEntry", json!({ "entryId": id }), Pending::Other)?;
                }
            }
            Pending::Magnified => {
                let v = &r["cssVisualViewport"];
                let num = |k: &str| v.get(k).and_then(Value::as_f64);
                let view = match (num("scale"), num("pageX"), num("pageY")) {
                    (Some(scale), Some(x), Some(y)) if scale > 0.0 => Some(View { scale, x, y }),
                    _ => None,
                };
                if let Some(v) = view {
                    self.magnify = v.scale;
                }
                return Ok(vec![Out::Pinched(view)]);
            }
            Pending::Pinch | Pending::Enable | Pending::Other => {}
        }
        Ok(Vec::new())
    }

    /// Go to its URL, the enables replied to; shown, its screencast starts
    /// first: started on about:blank it carries over to the URL's page
    /// (another renderer process), where one sent while the browser swaps
    /// them failed ("Not attached to an active page") and no frame came.
    fn go_to_url(&mut self, conn: &dyn cdp::Send) -> io::Result<()> {
        self.navigated = true;
        if self.shown {
            self.start(conn)?;
        }
        let url = self.url.clone();
        self.send(conn, "Page.navigate", json!({ "url": url }), Pending::Other)
    }

    /// An event: one of its session's, or `Target.targetInfoChanged` about
    /// its target (the session decides which page an event is for). The
    /// title is read from the page once it loads: headless Chromium's
    /// target info keeps the host as the title.
    pub fn event(&mut self, conn: &dyn cdp::Send, method: &str, params: &Value) -> io::Result<Vec<Out>> {
        // A page restored from the back-forward cache fires no load event:
        // the top frame's navigation reads it too. The top frame stopping
        // loading (sent by the browser process, not the page's) reads it
        // as well, should the page's own events not come. The top frame's
        // id is its target's.
        let top_navigated = method == "Page.frameNavigated" && params["frame"].get("parentId").is_none();
        let top_stopped = method == "Page.frameStoppedLoading"
            && params.get("frameId").and_then(Value::as_str).is_some_and(|f| Some(f) == self.target.as_deref());
        if top_navigated || top_stopped || matches!(method, "Page.loadEventFired" | "Page.navigatedWithinDocument") {
            let read = json!({ "expression": "document.title", "returnByValue": true });
            self.send(conn, "Runtime.evaluate", read, Pending::Title)?;
        }
        let mut out = self.info(method, params);
        // Chromium shows another page unmagnified.
        if top_navigated {
            self.magnify = 1.0;
            out.push(Out::Navigated);
        }
        Ok(out)
    }

    fn info(&mut self, method: &str, params: &Value) -> Vec<Out> {
        match method {
            "Target.targetInfoChanged" => {
                let info = &params["targetInfo"];
                if info.get("targetId").and_then(Value::as_str) != self.target.as_deref() {
                    return Vec::new();
                }
                let url = info.get("url").and_then(Value::as_str).unwrap_or_default();
                // about:blank before the first navigation tells nothing.
                if url == "about:blank" || url == self.url {
                    return Vec::new();
                }
                self.url = url.to_owned();
                vec![Out::Renamed]
            }
            "Page.frameNavigated" => {
                let frame = &params["frame"];
                // The top frame only (no parentId).
                if frame.get("parentId").is_some() {
                    return Vec::new();
                }
                match frame.get("url").and_then(Value::as_str) {
                    Some(url) if url != self.url => {
                        self.url = url.to_owned();
                        vec![Out::Renamed]
                    }
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    /// Frame `ack` is shown: the next may come.
    pub fn shown_frame(&mut self, conn: &dyn cdp::Send, ack: i64) -> io::Result<()> {
        self.send(conn, "Page.screencastFrameAck", json!({ "sessionId": ack }), Pending::Other)
    }

    /// The viewport and its scale, for `size` and `zoom`; the view (what
    /// frames show) `size` device pixels.
    fn metrics(&mut self, conn: &dyn cdp::Send) -> io::Result<()> {
        let params = metrics(self.size, self.zoom);
        self.send(conn, "Emulation.setDeviceMetricsOverride", params, Pending::Other)?;
        let (width, height) = self.size;
        self.send(conn, "Emulation.setVisibleSize", json!({ "width": width, "height": height }), Pending::Other)
    }

    fn start(&mut self, conn: &dyn cdp::Send) -> io::Result<()> {
        let (w, h) = self.size;
        let params = json!({ "format": "png", "maxWidth": w, "maxHeight": h, "everyNthFrame": 1 });
        self.send(conn, "Page.startScreencast", params, Pending::Other)
    }

    /// The pane is `size` device pixels now.
    pub fn resize(&mut self, conn: &dyn cdp::Send, size: (u32, u32)) -> io::Result<()> {
        if size == self.size || size.0 == 0 || size.1 == 0 {
            return Ok(());
        }
        self.size = size;
        self.metrics(conn)?;
        // Before the URL, the screencast starts at the size then.
        if self.shown && self.navigated {
            // The frames' size limit follows.
            self.send(conn, "Page.stopScreencast", json!({}), Pending::Other)?;
            self.start(conn)?;
        }
        Ok(())
    }

    /// Lay the page out at `zoom` (1 is 100%).
    pub fn set_zoom(&mut self, conn: &dyn cdp::Send, zoom: f64) -> io::Result<()> {
        self.zoom = zoom;
        self.metrics(conn)
    }

    /// Magnify the page `to` times (kept between 1 and [`MAX_MAGNIFY`]) as
    /// a trackpad pinch does, about device pixel `at` of the viewport (the
    /// page's point there stays; kept inside it): `Input.synthesizePinchGesture`
    /// as a mouse's (a trackpad's), which Chromium plays over about a tenth
    /// of a second and gives the page as `wheel` events with `ctrlKey`
    /// first (it may cancel them). Its position is in CSS pixels of what is
    /// shown, its factor relative to the magnification now; within 100 CSS
    /// pixels of an edge Chromium keeps that edge where it is instead.
    /// [`Out::Pinched`] follows. Whether it was sent (not when nothing
    /// changes or before the target is attached).
    pub fn pinch(&mut self, conn: &dyn cdp::Send, to: f64, at: (f64, f64)) -> io::Result<bool> {
        let to = if to.is_finite() { to.clamp(1.0, MAX_MAGNIFY) } else { 1.0 };
        if self.session.is_none() || (to - self.magnify).abs() < 1e-6 {
            return Ok(false);
        }
        let k = scale(self.zoom) * self.magnify;
        let inside = |v: f64, size: u32| v.clamp(0.0, (f64::from(size) - 1.0).max(0.0)) / k;
        let params = json!({
            "x": inside(at.0, self.size.0), "y": inside(at.1, self.size.1), "scaleFactor": to / self.magnify,
            "relativeSpeed": PINCH_SPEED, "gestureSourceType": "mouse",
        });
        self.send(conn, "Input.synthesizePinchGesture", params, Pending::Pinch)?;
        Ok(true)
    }

    /// Show frames again, or stop them (no pane shows the page). Hidden,
    /// its window is minimised too: with only the screencast stopped the
    /// page still sees itself visible and goes on drawing (github.com took
    /// more CPU so than shown), and minimised it is `hidden` and its
    /// animations stop. Freezing it (`Page.setWebLifecycleState`) did not
    /// come back: active again, it stayed hidden and sent no frames. The
    /// window is restored before the screencast starts again. Before the
    /// page goes to its URL, only the window follows: the screencast starts
    /// then if it is shown.
    pub fn set_shown(&mut self, conn: &dyn cdp::Send, shown: bool) -> io::Result<()> {
        if shown == self.shown {
            return Ok(());
        }
        self.shown = shown;
        if shown {
            self.window_state(conn, "normal")?;
            if self.navigated { self.start(conn) } else { Ok(()) }
        } else {
            if self.navigated {
                self.send(conn, "Page.stopScreencast", json!({}), Pending::Other)?;
            }
            self.window_state(conn, "minimized")
        }
    }

    /// Minimise or restore its window, once known (a browser command, sent
    /// without a session).
    fn window_state(&mut self, conn: &dyn cdp::Send, state: &str) -> io::Result<()> {
        let Some(w) = self.window else { return Ok(()) };
        let params = json!({ "windowId": w, "bounds": { "windowState": state } });
        let id = conn.send(None, "Browser.setWindowBounds", params)?;
        self.pending.insert(id, Pending::Other);
        Ok(())
    }

    pub fn scroll(&mut self, conn: &dyn cdp::Send, how: Scroll) -> io::Result<()> {
        self.send(conn, "Runtime.evaluate", json!({ "expression": how.script() }), Pending::Other)
    }

    /// Back (`-1`) or forward (`1`) in its history.
    pub fn go(&mut self, conn: &dyn cdp::Send, delta: i32) -> io::Result<()> {
        self.send(conn, "Page.getNavigationHistory", json!({}), Pending::History(delta))
    }

    /// Read the selection: an [`Out::Copied`] follows.
    pub fn copy(&mut self, conn: &dyn cdp::Send) -> io::Result<()> {
        let params = json!({ "expression": "String(getSelection())", "returnByValue": true });
        self.send(conn, "Runtime.evaluate", params, Pending::Selection)
    }

    /// A mouse event at device pixel (`x`, `y`) of the viewport; `clicks`
    /// counts presses in a row (double clicks).
    pub fn mouse(&mut self, conn: &dyn cdp::Send, ev: &MouseEvent, clicks: u32) -> io::Result<()> {
        match mouse_params(ev, self.zoom, self.magnify, clicks) {
            Some(p) => self.send(conn, "Input.dispatchMouseEvent", p, Pending::Other),
            None => Ok(()),
        }
    }

    /// The id of its `Target.createTarget` while the reply has not come:
    /// closed meanwhile, it has no target to close yet, and the one the
    /// browser then makes is closed by [`close_created`].
    pub fn creating(&self) -> Option<u64> {
        self.pending.iter().find(|(_, p)| matches!(p, Pending::Create)).map(|(id, _)| *id)
    }

    /// Close its target (see [`Page::creating`] for one not made yet).
    pub fn close(&mut self, conn: &dyn cdp::Send) -> io::Result<()> {
        if let Some(t) = self.target.take() {
            conn.send(None, "Target.closeTarget", json!({ "targetId": t }))?;
        }
        self.session = None;
        self.window = None;
        Ok(())
    }
}

/// The reply to the `Target.createTarget` of a page closed before it came
/// ([`Page::creating`]): the target made is closed, and nothing else is
/// done (no attach, no window, no navigation); a failed one made none.
pub fn close_created(conn: &dyn cdp::Send, result: Result<Value, String>) -> io::Result<()> {
    let Ok(r) = result else { return Ok(()) };
    let Some(target) = r.get("targetId").and_then(Value::as_str) else { return Ok(()) };
    conn.send(None, "Target.closeTarget", json!({ "targetId": target }))?;
    Ok(())
}

/// A zoom factor, 1 when it is not one.
fn scale(zoom: f64) -> f64 {
    if zoom.is_finite() && zoom > 0.0 { zoom } else { 1.0 }
}

/// `Emulation.setDeviceMetricsOverride` for a viewport of `size` device
/// pixels at `zoom`: the page is laid out `1 / zoom` as wide and drawn
/// `zoom` times larger, as the browser's own zoom does. Screencast frames
/// are the view's size in its own pixels, the CSS viewport's (a page at
/// 200% came half the pane's size, drawn sharp then shrunk): `scale`
/// scales that image back up to `size`, and the view keeps the size
/// `Emulation.setVisibleSize` gives it (`dontSetVisibleSize`).
pub fn metrics(size: (u32, u32), zoom: f64) -> Value {
    let z = scale(zoom);
    let w = (f64::from(size.0) / z).round().max(1.0);
    let h = (f64::from(size.1) / z).round().max(1.0);
    json!({
        "width": w, "height": h, "deviceScaleFactor": z, "mobile": false,
        "screenWidth": w, "screenHeight": h, "scale": z, "dontSetVisibleSize": true,
    })
}

/// `Input.dispatchMouseEvent`'s parameters for `ev` (device pixels, in the
/// viewport) at `zoom`, magnified `magnify` times by a pinch; `None` for
/// what the page does not take. Chromium takes positions as device pixels
/// divided by the magnification: it divides them by the zoom itself (the
/// view's image is scaled by it, [`metrics`]) and adds where the magnified
/// view is, not the magnification. Wheel amounts are CSS pixels.
pub fn mouse_params(ev: &MouseEvent, zoom: f64, magnify: f64, clicks: u32) -> Option<Value> {
    let m = scale(magnify);
    let z = scale(zoom) * m;
    let (x, y) = (f64::from(ev.x) / m, f64::from(ev.y) / m);
    let modifiers = cdp_modifiers(ev.modifiers);
    let button = |b: MouseButton| match b {
        MouseButton::Left => ("left", 1),
        MouseButton::Right => ("right", 2),
        MouseButton::Middle => ("middle", 4),
        MouseButton::Other(8) => ("back", 8),
        MouseButton::Other(9) => ("forward", 16),
        MouseButton::Other(_) => ("none", 0),
    };
    let base = |kind: &str| json!({ "type": kind, "x": x, "y": y, "modifiers": modifiers });
    Some(match ev.kind {
        MouseEventKind::Press(b) | MouseEventKind::Release(b) => {
            let (name, bits) = button(b);
            let pressed = matches!(ev.kind, MouseEventKind::Press(_));
            let mut p = base(if pressed { "mousePressed" } else { "mouseReleased" });
            p["button"] = json!(name);
            p["buttons"] = json!(if pressed { bits } else { 0 });
            p["clickCount"] = json!(clicks.max(1));
            p
        }
        MouseEventKind::Drag(b) => {
            let (name, bits) = button(b);
            let mut p = base("mouseMoved");
            p["button"] = json!(name);
            p["buttons"] = json!(bits);
            p
        }
        MouseEventKind::Move => base("mouseMoved"),
        MouseEventKind::Scroll(d) => {
            // A notch as Chromium takes a wheel's: 100 CSS pixels.
            let (dx, dy) = match d {
                ScrollDirection::Up => (0.0, -100.0),
                ScrollDirection::Down => (0.0, 100.0),
                ScrollDirection::Left => (-100.0, 0.0),
                ScrollDirection::Right => (100.0, 0.0),
            };
            wheel(base("mouseWheel"), dx, dy)
        }
        MouseEventKind::ScrollBy { dx, dy, unit, .. } => {
            let per = match unit {
                // Screen pixels, as the page's CSS pixels at this zoom and
                // magnification.
                ScrollUnit::Pixel => 1.0 / z,
                ScrollUnit::Line => 100.0,
            };
            wheel(base("mouseWheel"), f64::from(dx) / 100.0 * per, f64::from(dy) / 100.0 * per)
        }
        MouseEventKind::Leave | MouseEventKind::Pinch { .. } => return None,
    })
}

fn wheel(mut p: Value, dx: f64, dy: f64) -> Value {
    p["deltaX"] = json!(dx);
    p["deltaY"] = json!(dy);
    p
}

/// The protocol's modifier bits: Alt 1, Ctrl 2, Meta 4, Shift 8.
fn cdp_modifiers(m: Modifiers) -> u32 {
    let mut bits = 0;
    if m.contains(Modifiers::ALT) {
        bits |= 1;
    }
    if m.contains(Modifiers::CTRL) {
        bits |= 2;
    }
    if m.contains(Modifiers::SUPER) || m.contains(Modifiers::META) {
        bits |= 4;
    }
    if m.contains(Modifiers::SHIFT) {
        bits |= 8;
    }
    bits
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use termpix_core::input::{CoordUnit, ScrollPhase};

    use super::*;

    /// Records what is sent; ids from 1.
    #[derive(Default)]
    struct Rec(Mutex<Vec<(Option<String>, String, Value)>>);

    impl cdp::Send for Rec {
        fn send(&self, session: Option<&str>, method: &str, params: Value) -> io::Result<u64> {
            let mut v = self.0.lock().unwrap();
            v.push((session.map(str::to_owned), method.to_owned(), params));
            Ok(v.len() as u64)
        }
    }

    impl Rec {
        fn methods(&self) -> Vec<String> {
            self.0.lock().unwrap().iter().map(|(_, m, _)| m.clone()).collect()
        }
        fn last(&self, method: &str) -> (Option<String>, Value) {
            let v = self.0.lock().unwrap();
            let (s, _, p) = v.iter().rev().find(|(_, m, _)| m == method).unwrap_or_else(|| panic!("no {method}"));
            (s.clone(), p.clone())
        }
        fn len(&self) -> u64 {
            self.0.lock().unwrap().len() as u64
        }
    }

    /// A page opened and attached as session `S1` of target `T1`.
    fn attached(rec: &Rec) -> Page {
        let mut p = Page::open(rec, "http://x.test/", (800, 600), 1.0).unwrap();
        p.reply(rec, 1, Ok(json!({ "targetId": "T1" }))).unwrap();
        p.reply(rec, 2, Ok(json!({ "sessionId": "S1" }))).unwrap();
        p
    }

    /// `Page.enable` and `Runtime.enable` (sent fourth and fifth, on the
    /// attach) answered.
    fn enabled(rec: &Rec, p: &mut Page) {
        assert_eq!(rec.methods()[3..5], ["Page.enable", "Runtime.enable"]);
        p.reply(rec, 4, Ok(json!({}))).unwrap();
        p.reply(rec, 5, Ok(json!({}))).unwrap();
    }

    /// A page attached as [`attached`], its enables answered: gone to its
    /// URL.
    fn navigated(rec: &Rec) -> Page {
        let mut p = attached(rec);
        enabled(rec, &mut p);
        p
    }

    fn count(rec: &Rec, method: &str) -> usize {
        rec.methods().iter().filter(|m| *m == method).count()
    }

    #[test]
    fn a_page_creates_attaches_then_sets_up_its_session() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        assert_eq!((p.target(), p.session()), (Some("T1"), Some("S1")));
        assert_eq!(
            rec.methods(),
            [
                "Target.createTarget",
                "Target.attachToTarget",
                "Browser.getWindowForTarget",
                "Page.enable",
                "Runtime.enable",
                "Emulation.setScrollbarsHidden",
                "Emulation.setDeviceMetricsOverride",
                "Emulation.setVisibleSize",
            ],
            "not to its URL before the enables reply"
        );
        assert_eq!(rec.last("Target.createTarget").1["newWindow"], true, "a window of its own, not a tab");
        assert_eq!(rec.last("Target.attachToTarget").1, json!({ "targetId": "T1", "flatten": true }));
        assert_eq!(rec.last("Browser.getWindowForTarget"), (None, json!({ "targetId": "T1" })), "a browser command");
        // One enable answered: still waiting.
        let sent = rec.len() as usize;
        assert!(p.reply(&rec, 5, Ok(json!({}))).unwrap().is_empty());
        assert_eq!(rec.len() as usize, sent);
        // Both: the screencast starts on about:blank, then the page goes.
        assert!(p.reply(&rec, 4, Ok(json!({}))).unwrap().is_empty());
        assert_eq!(rec.methods()[sent..], ["Page.startScreencast", "Page.navigate"]);
        let (s, nav) = rec.last("Page.navigate");
        assert_eq!((s.as_deref(), nav), (Some("S1"), json!({ "url": "http://x.test/" })));
        assert_eq!(rec.last("Page.startScreencast").1["maxWidth"], 800);
        // A late reply taken again changes nothing.
        let sent = rec.len();
        p.reply(&rec, 4, Ok(json!({}))).unwrap();
        assert_eq!(rec.len(), sent);
    }

    #[test]
    fn a_failed_enable_is_reported_and_the_page_still_goes_to_its_url() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        assert_eq!(p.reply(&rec, 4, Err("no".into())).unwrap(), [Out::Failed("no".into())]);
        assert_eq!(count(&rec, "Page.navigate"), 0);
        assert!(p.reply(&rec, 5, Ok(json!({}))).unwrap().is_empty());
        assert_eq!(count(&rec, "Page.navigate"), 1);
        assert_eq!(count(&rec, "Page.startScreencast"), 1);
    }

    #[test]
    fn a_hidden_page_goes_to_its_url_without_frames_and_starts_them_once_shown() {
        // Hidden before the URL, shown after.
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.set_shown(&rec, false).unwrap();
        assert_eq!(count(&rec, "Page.stopScreencast"), 0, "none started");
        enabled(&rec, &mut p);
        assert_eq!(count(&rec, "Page.navigate"), 1);
        assert_eq!(count(&rec, "Page.startScreencast"), 0);
        p.set_shown(&rec, true).unwrap();
        assert_eq!(count(&rec, "Page.startScreencast"), 1);
        // Hidden and shown again while waiting, resized too: started once,
        // when it goes, at the size then.
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.set_shown(&rec, false).unwrap();
        p.set_shown(&rec, true).unwrap();
        p.resize(&rec, (400, 300)).unwrap();
        assert_eq!((count(&rec, "Page.startScreencast"), count(&rec, "Page.stopScreencast")), (0, 0));
        enabled(&rec, &mut p);
        assert_eq!((count(&rec, "Page.startScreencast"), count(&rec, "Page.stopScreencast")), (1, 0));
        assert_eq!(rec.last("Page.startScreencast").1["maxWidth"], 400);
        let m = rec.methods();
        assert_eq!(m[m.len() - 2..], ["Page.startScreencast", "Page.navigate"]);
    }

    #[test]
    fn what_comes_before_the_url_is_sent_as_it_comes() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.set_zoom(&rec, 2.0).unwrap();
        p.scroll(&rec, Scroll::Down).unwrap();
        p.go(&rec, -1).unwrap();
        assert_eq!(rec.last("Emulation.setDeviceMetricsOverride").1["deviceScaleFactor"], 2.0);
        assert_eq!(count(&rec, "Runtime.evaluate"), 1);
        assert_eq!(count(&rec, "Page.getNavigationHistory"), 1);
        assert_eq!(count(&rec, "Page.navigate"), 0);
        enabled(&rec, &mut p);
        assert_eq!(rec.last("Page.navigate").1, json!({ "url": "http://x.test/" }));
    }

    #[test]
    fn nothing_is_sent_to_a_session_before_it_is_attached() {
        let rec = Rec::default();
        let mut p = Page::open(&rec, "http://x.test/", (800, 600), 1.0).unwrap();
        p.set_zoom(&rec, 2.0).unwrap();
        p.scroll(&rec, Scroll::Down).unwrap();
        assert_eq!(rec.methods(), ["Target.createTarget"]);
        p.reply(&rec, 1, Ok(json!({ "targetId": "T1" }))).unwrap();
        p.reply(&rec, 2, Ok(json!({ "sessionId": "S1" }))).unwrap();
        // The zoom asked for meanwhile is what it attaches with.
        assert_eq!(rec.last("Emulation.setDeviceMetricsOverride").1["deviceScaleFactor"], 2.0);
    }

    #[test]
    fn zoom_lays_the_page_out_narrower_and_draws_it_larger() {
        assert_eq!(
            metrics((800, 600), 2.0),
            json!({ "width": 400.0, "height": 300.0, "deviceScaleFactor": 2.0, "mobile": false,
                "screenWidth": 400.0, "screenHeight": 300.0, "scale": 2.0, "dontSetVisibleSize": true })
        );
        assert_eq!(metrics((800, 600), 0.5)["width"], 1600.0);
        assert_eq!(metrics((800, 600), f64::NAN)["deviceScaleFactor"], 1.0, "a bad zoom is 100%");
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.set_zoom(&rec, 1.25).unwrap();
        assert_eq!(rec.last("Emulation.setDeviceMetricsOverride").1["width"], 640.0);
        assert_eq!(rec.last("Emulation.setVisibleSize").1, json!({ "width": 800, "height": 600 }), "the pane's size");
        assert_eq!(p.zoom(), 1.25);
    }

    #[test]
    fn mouse_events_become_the_protocol_s_at_the_zoom() {
        let ev = |kind, x, y| MouseEvent { kind, x, y, unit: CoordUnit::Pixel, modifiers: Modifiers::NONE };
        // Device pixels at 200%: Chromium divides them by the zoom itself
        // (the view's image is scaled by it, `metrics`).
        let p = mouse_params(&ev(MouseEventKind::Press(MouseButton::Left), 100, 50), 2.0, 1.0, 2).unwrap();
        assert_eq!(
            p,
            json!({ "type": "mousePressed", "x": 100.0, "y": 50.0, "modifiers": 0, "button": "left",
                "buttons": 1, "clickCount": 2 })
        );
        let r = mouse_params(&ev(MouseEventKind::Release(MouseButton::Left), 10, 10), 1.0, 1.0, 1).unwrap();
        assert_eq!((r["type"].as_str(), r["buttons"].as_u64()), (Some("mouseReleased"), Some(0)));
        let d = mouse_params(&ev(MouseEventKind::Drag(MouseButton::Left), 10, 10), 1.0, 1.0, 1).unwrap();
        assert_eq!((d["type"].as_str(), d["buttons"].as_u64()), (Some("mouseMoved"), Some(1)));
        let w = mouse_params(&ev(MouseEventKind::Scroll(ScrollDirection::Down), 0, 0), 1.0, 1.0, 1).unwrap();
        assert_eq!((w["type"].as_str(), w["deltaY"].as_f64()), (Some("mouseWheel"), Some(100.0)));
        let by = MouseEventKind::ScrollBy { dx: 0, dy: 3000, unit: ScrollUnit::Pixel, phase: ScrollPhase::Touch };
        assert_eq!(mouse_params(&ev(by, 0, 0), 2.0, 1.0, 1).unwrap()["deltaY"], 15.0, "30 screen px at 200%");
        // Magnified by a pinch too: positions divided by the magnification
        // (Chromium adds where the magnified view is), a trackpad's pixels
        // by the zoom times the magnification (CSS pixels).
        let rec = Rec::default();
        let mut page = attached(&rec);
        page.set_zoom(&rec, 2.0).unwrap();
        page.framed(&View { scale: 1.5, x: 50.0, y: 0.0 });
        page.mouse(&rec, &ev(MouseEventKind::Press(MouseButton::Left), 300, 150), 1).unwrap();
        let (x, y) = {
            let p = rec.last("Input.dispatchMouseEvent").1;
            (p["x"].clone(), p["y"].clone())
        };
        assert_eq!((x, y), (json!(200.0), json!(100.0)), "divided by the magnification");
        page.mouse(&rec, &ev(by, 0, 0), 1).unwrap();
        assert_eq!(rec.last("Input.dispatchMouseEvent").1["deltaY"], 10.0, "30 screen px at 300%");
        let mut shifted = ev(MouseEventKind::Move, 0, 0);
        shifted.modifiers = Modifiers::from_bits(Modifiers::SHIFT.bits() | Modifiers::CTRL.bits());
        assert_eq!(mouse_params(&shifted, 1.0, 1.0, 1).unwrap()["modifiers"], 10);
        assert!(mouse_params(&ev(MouseEventKind::Leave, 0, 0), 1.0, 1.0, 1).is_none());
    }

    #[test]
    fn a_pinch_is_chromium_s_about_the_point_in_css_pixels_of_what_is_shown() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.set_zoom(&rec, 2.0).unwrap();
        p.framed(&View { scale: 1.5, x: 10.0, y: 20.0 });
        // Device pixel (300, 120) at 200% and 1.5 times is CSS (100, 40).
        assert!(p.pinch(&rec, 3.0, (300.0, 120.0)).unwrap());
        let (s, params) = rec.last("Input.synthesizePinchGesture");
        assert_eq!(s.as_deref(), Some("S1"));
        assert_eq!(
            params,
            json!({ "x": 100.0, "y": 40.0, "scaleFactor": 2.0, "relativeSpeed": PINCH_SPEED,
                "gestureSourceType": "mouse" })
        );
        // Kept inside the view, and within Chromium's limits.
        p.framed(&View::default());
        assert!(p.pinch(&rec, 9.0, (900.0, -5.0)).unwrap());
        let params = rec.last("Input.synthesizePinchGesture").1;
        assert_eq!((params["x"].as_f64(), params["y"].as_f64()), (Some(399.5), Some(0.0)));
        assert_eq!(params["scaleFactor"], MAX_MAGNIFY);
        let sent = rec.len();
        assert!(!p.pinch(&rec, 1.0, (10.0, 10.0)).unwrap(), "nothing to change");
        assert_eq!(rec.len(), sent);
    }

    #[test]
    fn a_pinch_over_reads_what_the_page_shows_then() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.pinch(&rec, 2.0, (400.0, 300.0)).unwrap();
        let id = rec.len();
        // Over (the page may have cancelled it): the view is read.
        assert!(p.reply(&rec, id, Ok(json!({}))).unwrap().is_empty());
        assert_eq!(rec.methods().last().unwrap(), "Page.getLayoutMetrics");
        let id = rec.len();
        let metrics =
            json!({ "cssVisualViewport": { "scale": 2.0, "pageX": 200.0, "pageY": 150.0, "offsetX": 200.0 } });
        let out = p.reply(&rec, id, Ok(metrics)).unwrap();
        assert_eq!(out, [Out::Pinched(Some(View { scale: 2.0, x: 200.0, y: 150.0 }))]);
        assert_eq!(p.magnify(), 2.0);
        // A failed pinch is read too; a view that cannot be read is unknown.
        p.pinch(&rec, 3.0, (400.0, 300.0)).unwrap();
        let id = rec.len();
        assert_eq!(
            p.reply(&rec, id, Err("Position out of bounds".into())).unwrap(),
            [Out::Failed("Position out of bounds".into())]
        );
        let id = rec.len();
        assert_eq!(p.reply(&rec, id, Err("gone".into())).unwrap(), [Out::Failed("gone".into()), Out::Pinched(None)]);
    }

    #[test]
    fn another_page_is_not_magnified() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.framed(&View { scale: 2.5, x: 1.0, y: 2.0 });
        let child = json!({ "frame": { "id": "G", "parentId": "F", "url": "http://ads/" } });
        assert!(p.event(&rec, "Page.frameNavigated", &child).unwrap().is_empty());
        assert_eq!(p.magnify(), 2.5, "a frame inside the page does not count");
        let nav = json!({ "frame": { "id": "F", "url": "http://x.test/" } });
        assert_eq!(p.event(&rec, "Page.frameNavigated", &nav).unwrap(), [Out::Navigated], "the same URL again");
        assert_eq!(p.magnify(), 1.0);
    }

    #[test]
    fn titles_and_urls_follow_the_target() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        let info = |id: &str, url: &str, title: &str| json!({ "targetInfo": { "targetId": id, "url": url, "title": title, "type": "page" } });
        let ev = |p: &mut Page, m: &str, v: &Value| p.event(&rec, m, v).unwrap();
        assert!(ev(&mut p, "Target.targetInfoChanged", &info("T2", "http://other/", "Other")).is_empty());
        assert_eq!(ev(&mut p, "Target.targetInfoChanged", &info("T1", "http://x.test/a", "x.test")), [Out::Renamed]);
        assert_eq!(p.url(), "http://x.test/a");
        let nav = json!({ "frame": { "id": "F", "url": "http://x.test/b" } });
        assert_eq!(ev(&mut p, "Page.frameNavigated", &nav), [Out::Renamed, Out::Navigated]);
        assert_eq!(p.url(), "http://x.test/b");
        let child = json!({ "frame": { "id": "G", "parentId": "F", "url": "http://ads/" } });
        assert!(ev(&mut p, "Page.frameNavigated", &child).is_empty(), "frames inside the page do not count");
        // The title is read from the page once it loads.
        assert!(ev(&mut p, "Page.loadEventFired", &json!({})).is_empty());
        let (s, read) = rec.last("Runtime.evaluate");
        assert_eq!((s.as_deref(), read["expression"].as_str()), (Some("S1"), Some("document.title")));
        let id = rec.len();
        let out = p.reply(&rec, id, Ok(json!({ "result": { "type": "string", "value": "A page" } }))).unwrap();
        assert_eq!((out, p.title()), (vec![Out::Renamed], "A page"));
        // And when the top frame (its id the target's) stops loading; read
        // the same, nothing changed.
        let sent = rec.len();
        assert!(ev(&mut p, "Page.frameStoppedLoading", &json!({ "frameId": "G" })).is_empty());
        assert_eq!(rec.len(), sent, "frames inside the page do not count");
        assert!(ev(&mut p, "Page.frameStoppedLoading", &json!({ "frameId": "T1" })).is_empty());
        assert_eq!(rec.last("Runtime.evaluate").1["expression"], "document.title");
        let id = rec.len();
        assert_eq!(id, sent + 1);
        let out = p.reply(&rec, id, Ok(json!({ "result": { "type": "string", "value": "A page" } }))).unwrap();
        assert!(out.is_empty(), "the same title");
    }

    #[test]
    fn frames_are_acknowledged_in_its_session_and_hidden_pages_stop_them() {
        let rec = Rec::default();
        let mut p = navigated(&rec);
        p.shown_frame(&rec, 42).unwrap();
        assert_eq!(rec.last("Page.screencastFrameAck"), (Some("S1".into()), json!({ "sessionId": 42 })));
        p.set_shown(&rec, false).unwrap();
        assert_eq!(rec.methods().last().unwrap(), "Page.stopScreencast");
        p.set_shown(&rec, true).unwrap();
        assert_eq!(rec.methods().last().unwrap(), "Page.startScreencast");
        p.resize(&rec, (400, 300)).unwrap();
        assert_eq!(rec.last("Page.startScreencast").1["maxWidth"], 400, "the frames follow the size");
    }

    #[test]
    fn a_hidden_page_s_window_is_minimised_and_restored_before_frames_start() {
        let rec = Rec::default();
        let mut p = navigated(&rec);
        // The window's id (asked for third, after the attach).
        assert!(p.reply(&rec, 3, Ok(json!({ "windowId": 7, "bounds": {} }))).unwrap().is_empty());
        let sent = rec.len() as usize;
        p.set_shown(&rec, false).unwrap();
        assert_eq!(rec.methods()[sent..], ["Page.stopScreencast", "Browser.setWindowBounds"]);
        let bounds = json!({ "windowId": 7, "bounds": { "windowState": "minimized" } });
        assert_eq!(rec.last("Browser.setWindowBounds"), (None, bounds));
        let sent = rec.len() as usize;
        p.set_shown(&rec, true).unwrap();
        assert_eq!(rec.methods()[sent..], ["Browser.setWindowBounds", "Page.startScreencast"], "restored first");
        assert_eq!(rec.last("Browser.setWindowBounds").1["bounds"]["windowState"], "normal");
        // A failed one is reported.
        let id = rec.len() - 1;
        assert_eq!(p.reply(&rec, id, Err("no window".into())).unwrap(), [Out::Failed("no window".into())]);
    }

    #[test]
    fn a_page_hidden_before_its_window_is_known_is_minimised_when_it_is() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.set_shown(&rec, false).unwrap();
        assert!(!rec.methods().contains(&"Browser.setWindowBounds".to_owned()), "no window yet");
        p.reply(&rec, 3, Ok(json!({ "windowId": 7, "bounds": {} }))).unwrap();
        let bounds = json!({ "windowId": 7, "bounds": { "windowState": "minimized" } });
        assert_eq!(rec.last("Browser.setWindowBounds"), (None, bounds));
        // Shown when it comes: left as it is.
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.reply(&rec, 3, Ok(json!({ "windowId": 7, "bounds": {} }))).unwrap();
        assert!(!rec.methods().contains(&"Browser.setWindowBounds".to_owned()));
    }

    #[test]
    fn the_selection_and_history_come_back_through_replies() {
        let rec = Rec::default();
        let mut p = attached(&rec);
        p.copy(&rec).unwrap();
        let id = rec.len();
        assert!(p.owns(id));
        let out = p.reply(&rec, id, Ok(json!({ "result": { "type": "string", "value": "hello" } }))).unwrap();
        assert_eq!(out, [Out::Copied("hello".into())]);
        p.go(&rec, -1).unwrap();
        let id = rec.len();
        let hist = json!({ "currentIndex": 1, "entries": [{ "id": 10 }, { "id": 11 }] });
        p.reply(&rec, id, Ok(hist)).unwrap();
        assert_eq!(rec.last("Page.navigateToHistoryEntry").1, json!({ "entryId": 10 }));
        p.scroll(&rec, Scroll::Bottom).unwrap();
        assert!(rec.last("Runtime.evaluate").1["expression"].as_str().unwrap().contains("scrollHeight"));
        let id = rec.len();
        assert_eq!(p.reply(&rec, id, Err("boom".into())).unwrap(), [Out::Failed("boom".into())]);
        assert!(!p.owns(id), "a reply is taken once");
    }
}
