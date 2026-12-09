//! The real thing: a Chromium found on PATH (skipped, saying so, without
//! one), a page served from a socket of this test's, driven as a pane
//! drives it: frames come, scrolling changes them, the selection is read,
//! a link clicked goes to its page, zoom lays it out narrower; a pinch
//! magnifies it, the wheel then moving inside the magnified view first and
//! clicks hitting what is shown.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde_json::json;
use temzdf_webview::cdp::Send as _;
use temzdf_webview::{Browser, Frame, Incoming, Out, Page, Scroll, View};
use termpix_core::input::{
    CoordUnit, Modifiers, MouseButton, MouseEvent, MouseEventKind, ScrollDirection, ScrollPhase, ScrollUnit,
};

/// A Chromium-based browser, as `:browser` looks for one: on PATH, then
/// where Windows or macOS installs them.
fn chromium() -> Option<std::path::PathBuf> {
    let names = ["chromium", "chromium-browser", "google-chrome-stable", "google-chrome", "msedge", "chrome"];
    let ext = if cfg!(windows) { ".exe" } else { "" };
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = names
        .iter()
        .find_map(|n| std::env::split_paths(&path).map(|d| d.join(format!("{n}{ext}"))).find(|p| p.is_file()));
    let installed: &[&str] = if cfg!(windows) {
        &[
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Microsoft\Edge\Application\msedge.exe",
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
        ]
    } else if cfg!(target_os = "macos") {
        &[
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
        ]
    } else {
        &[]
    };
    on_path.or_else(|| installed.iter().map(std::path::PathBuf::from).find(|p| p.is_file()))
}

const FIRST: &str = r#"<!doctype html><title>First</title>
<style>body{margin:0;font:20px sans-serif} p{height:400px;margin:0} #l{position:fixed;top:0;left:0;width:300px;height:120px;background:#ccf;display:block}</style>
<a id="l" href="/second">to the second</a>
<p id="t">selected words</p><p style="background:#fcc">red</p><p style="background:#cfc">green</p><p style="background:#ccf">blue</p><p>end</p>"#;
const SECOND: &str = "<!doctype html><title>Second</title><p>the second page</p>";
/// A red square at (300, 200) CSS px, 100 px wide, in a page larger than
/// the view both ways; what a press hits is `hit`, where in the page `at`.
const GRID: &str = r#"<!doctype html><title>Grid</title>
<style>body{margin:0;width:1600px;height:3000px;position:relative} #a{position:absolute;left:300px;top:200px;width:100px;height:100px;background:#f00}</style>
<div id="a"></div>
<script>addEventListener('mousedown', e => { window.hit = e.target.id || e.target.tagName; window.at = [Math.round(e.pageX), Math.round(e.pageY)]; });</script>"#;

/// Serve FIRST at / and SECOND at /second until the test ends, each
/// connection on a thread of its own and given 5 s to ask: Chromium opens
/// connections it may send nothing on, which held up the next one's page
/// when one thread read them in turn.
fn serve() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            std::thread::spawn(move || {
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                let mut req = [0; 2048];
                let n = s.read(&mut req).unwrap_or(0);
                let line = String::from_utf8_lossy(&req[..n]);
                let body = if line.starts_with("GET /second") {
                    SECOND
                } else if line.starts_with("GET /grid") {
                    GRID
                } else {
                    FIRST
                };
                let _ = write!(
                    s,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    format!("http://{addr}/")
}

/// A page and what came for it.
struct Driver {
    browser: Browser,
    page: Page,
    rx: mpsc::Receiver<Incoming>,
    frame: Option<Frame>,
    frames: usize,
    copied: Option<String>,
    /// What the last pinch left (`Out::Pinched`).
    pinched: Option<Option<View>>,
    /// Replies to commands of the test's own.
    replies: std::collections::HashMap<u64, serde_json::Value>,
}

impl Driver {
    /// Handle what comes until `done` holds (or panic after 60 s: a browser
    /// started cold on a busy CI runner took 17 s).
    fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done(self) {
            let left = deadline.checked_duration_since(Instant::now()).unwrap_or_else(|| panic!("no {what} in time"));
            let Ok(m) = self.rx.recv_timeout(left) else { panic!("no {what} in time") };
            if std::env::var_os("WEBVIEW_TEST_DEBUG").is_some() {
                match &m {
                    Incoming::Frame { .. } => eprintln!("frame"),
                    Incoming::Event { method, params, .. } if method == "Target.targetInfoChanged" => {
                        let i = &params["targetInfo"];
                        eprintln!("info {} {} {}", i["targetId"], i["url"], i["title"]);
                    }
                    other => eprintln!("{:.200}", format!("{other:?}")),
                }
            }
            match m {
                Incoming::Reply { id, result } if self.page.owns(id) => {
                    for o in self.page.reply(&self.browser, id, result).unwrap() {
                        match o {
                            Out::Copied(t) => self.copied = Some(t),
                            Out::Pinched(v) => self.pinched = Some(v),
                            _ => {}
                        }
                    }
                }
                Incoming::Reply { id, result } => {
                    self.replies.insert(id, result.unwrap_or_default());
                }
                Incoming::Event { method, params, .. } => {
                    self.page.event(&self.browser, &method, &params).unwrap();
                }
                Incoming::Frame { ack, frame, session, view } if session.as_deref() == self.page.session() => {
                    self.page.framed(&view);
                    self.frame = Some(frame.unwrap());
                    self.frames += 1;
                    self.page.shown_frame(&self.browser, ack).unwrap();
                }
                Incoming::Closed(why) => panic!("the browser went: {why}"),
                _ => {}
            }
        }
    }

    /// Run `js` in the page; its value is not waited for.
    fn eval(&self, js: &str) {
        let s = self.page.session().unwrap().to_owned();
        self.browser.send(Some(&s), "Runtime.evaluate", json!({ "expression": js })).unwrap();
    }

    /// Run `js` in the page and wait for its value, as text.
    fn value(&mut self, js: &str) -> String {
        let s = self.page.session().unwrap().to_owned();
        let params = json!({ "expression": format!("String({js})"), "returnByValue": true });
        let id = self.browser.send(Some(&s), "Runtime.evaluate", params).unwrap();
        self.until("a value", |d| d.replies.contains_key(&id));
        self.replies[&id].pointer("/result/value").and_then(|v| v.as_str()).unwrap_or_default().to_owned()
    }

    /// Wait until `js`'s value is `want` (or panic after 20 s).
    #[track_caller]
    fn value_becomes(&mut self, js: &str, want: &str) {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let v = self.value(js);
            if v == want {
                return;
            }
            assert!(Instant::now() < deadline, "{js} is {v}, not {want}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// The colour of frame pixel (`x`, `y`).
    fn pixel(&self, x: u32, y: u32) -> [u8; 3] {
        let f = self.frame.as_ref().unwrap();
        let i = ((y * f.width + x) * 4) as usize;
        [f.rgba[i], f.rgba[i + 1], f.rgba[i + 2]]
    }

    fn click(&mut self, x: i32, y: i32) {
        for kind in [MouseEventKind::Press(MouseButton::Left), MouseEventKind::Release(MouseButton::Left)] {
            let ev = MouseEvent { kind, x, y, unit: CoordUnit::Pixel, modifiers: Modifiers::NONE };
            self.page.mouse(&self.browser, &ev, 1).unwrap();
        }
    }
}

#[test]
fn a_page_in_chromium_shows_scrolls_copies_follows_links_and_zooms() {
    let Some(exe) = chromium() else {
        eprintln!("skipped: no Chromium-based browser found");
        return;
    };
    let url = serve();
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let browser = Browser::launch(&exe, std::sync::Arc::new(move |m| drop(tx.lock().unwrap().send(m)))).unwrap();
    let page = Page::open(&browser, &url, (800, 600), 1.0).unwrap();
    let mut d =
        Driver { browser, page, rx, frame: None, frames: 0, copied: None, pinched: None, replies: Default::default() };

    // Frames come, at the viewport's size, once the page is there.
    d.until("frame", |d| d.frame.is_some());
    d.until("title", |d| d.page.title() == "First");
    let f = d.frame.clone().unwrap();
    assert_eq!((f.width, f.height), (800, 600));

    // Scrolling changes them.
    let before = d.frames;
    d.page.scroll(&d.browser, Scroll::PageDown).unwrap();
    d.until("frame after scrolling", |d| d.frames > before && d.frame.as_ref().unwrap().rgba != f.rgba);

    // The selection is read.
    d.eval("getSelection().selectAllChildren(document.getElementById('t'))");
    d.page.copy(&d.browser).unwrap();
    d.until("selection", |d| d.copied.is_some());
    assert_eq!(d.copied.as_deref(), Some("selected words"));

    // Zoom lays it out narrower: 800 device px at 200% are 400 CSS px,
    // drawn into frames of the pane's size (not the CSS viewport's).
    d.page.set_zoom(&d.browser, 2.0).unwrap();
    // (The first frames after a zoom can be drawn before it settled: those
    // that came meanwhile are handled before the value.)
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(d.value("innerWidth"), "400");
    d.eval("window.scrollBy(0, 1)");
    let before = d.frame.clone().unwrap();
    d.until("frame at 200%", |d| d.frame.as_ref() != Some(&before));
    let f = d.frame.clone().unwrap();
    assert_eq!((f.width, f.height), (800, 600), "a frame at 200% fills the pane");
    // Drawn twice as large: the link (fixed, 300 by 120 CSS px at the top
    // left) reaches device pixel (450, 180).
    let px = |x: u32, y: u32| f.rgba[((y * f.width + x) * 4) as usize..][..3].to_vec();
    assert_eq!(px(450, 180), [0xcc, 0xcc, 0xff], "the link drawn at 200%");
    d.page.set_zoom(&d.browser, 1.0).unwrap();

    // A link clicked goes to its page (the link is fixed at the top left).
    d.click(100, 50);
    d.until("second page", |d| d.page.url().ends_with("/second") && d.page.title() == "Second");
}

#[test]
fn a_pinch_in_chromium_magnifies_the_page_moves_inside_it_first_and_clicks_hit_what_is_shown() {
    let Some(exe) = chromium() else {
        eprintln!("skipped: no Chromium-based browser found");
        return;
    };
    let url = format!("{}grid", serve());
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let browser = Browser::launch(&exe, std::sync::Arc::new(move |m| drop(tx.lock().unwrap().send(m)))).unwrap();
    let page = Page::open(&browser, &url, (800, 600), 1.0).unwrap();
    let mut d =
        Driver { browser, page, rx, frame: None, frames: 0, copied: None, pinched: None, replies: Default::default() };
    d.until("title", |d| d.page.title() == "Grid");
    d.until("the page's frame", |d| d.frame.is_some() && d.pixel(350, 250) == [255, 0, 0]);
    const RED: [u8; 3] = [255, 0, 0];
    assert_ne!(d.pixel(220, 120), RED);

    // Twice as large about (400, 300): page point (310, 210) is drawn at
    // (220, 120), (410, 310) at (420, 320).
    assert!(d.page.pinch(&d.browser, 2.0, (400.0, 300.0)).unwrap());
    d.until("the pinch over", |d| d.pinched.is_some());
    assert_eq!(d.pinched, Some(Some(View { scale: 2.0, x: 200.0, y: 150.0 })), "about the point");
    d.until("a magnified frame", |d| d.page.magnify() == 2.0 && d.pixel(220, 120) == RED);
    assert_ne!(d.pixel(420, 320), RED);
    assert_eq!(d.value("innerWidth"), "800", "nothing laid out again");

    // A notch moves inside the magnified view (100 CSS px), the page not
    // scrolled.
    let ev = MouseEvent {
        kind: MouseEventKind::Scroll(ScrollDirection::Down),
        x: 400,
        y: 300,
        unit: CoordUnit::Pixel,
        modifiers: Modifiers::NONE,
    };
    d.page.mouse(&d.browser, &ev, 1).unwrap();
    d.value_becomes("[scrollY, visualViewport.pageTop]", "0,250");

    // The square (page 300..400, 200..300) is drawn at y -100..100 now: a
    // press at (300, 50) is on it.
    d.value_becomes("window.hit = 'none'", "none");
    d.click(300, 50);
    d.value_becomes("window.hit", "a");
    d.click(300, 150);
    d.value_becomes("window.hit", "BODY");

    // At 200% (the pinch undone): the square is drawn at 600..800 by
    // 400..600; a notch moves the page 100 CSS px, 30 screen px of a
    // trackpad 15.
    assert!(d.page.pinch(&d.browser, 1.0, (400.0, 300.0)).unwrap());
    d.pinched = None;
    d.until("the pinch over", |d| d.pinched.is_some());
    d.eval("scrollTo(0, 0)");
    d.page.set_zoom(&d.browser, 2.0).unwrap();
    d.value_becomes("[innerWidth, scrollY]", "400,0");
    d.value_becomes("window.hit = 'none'", "none");
    d.click(700, 500);
    d.value_becomes("window.hit", "a");
    d.page.mouse(&d.browser, &ev, 1).unwrap();
    d.value_becomes("scrollY", "100");
    let by = MouseEventKind::ScrollBy { dx: 0, dy: 3000, unit: ScrollUnit::Pixel, phase: ScrollPhase::Touch };
    d.page.mouse(&d.browser, &MouseEvent { kind: by, ..ev }, 1).unwrap();
    d.value_becomes("scrollY", "115");
    d.eval("scrollTo(0, 0)");
    d.value_becomes("scrollY", "0");
    // And magnified twice about (400, 300) at 200%: page point (100, 75)
    // at the top left, 4 device pixels to a CSS pixel.
    d.pinched = None;
    assert!(d.page.pinch(&d.browser, 2.0, (400.0, 300.0)).unwrap());
    d.until("the pinch over", |d| d.pinched.is_some());
    assert_eq!(d.pinched, Some(Some(View { scale: 2.0, x: 100.0, y: 75.0 })), "about the point at 200%");
    d.until("a magnified frame", |d| d.page.magnify() == 2.0);
    d.value_becomes("window.at = 'none'", "none");
    d.click(400, 300);
    d.value_becomes("window.at", "200,150");
    d.click(80, 40);
    d.value_becomes("window.at", "120,85");
}

/// A page no pane shows is hidden to itself (its window minimised) and
/// stops animating; shown again it is visible and its frames come again.
#[test]
fn a_hidden_page_sees_itself_hidden_and_stops_animating() {
    let Some(exe) = chromium() else {
        eprintln!("skipped: no Chromium-based browser found");
        return;
    };
    let url = format!("{}second", serve());
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let browser = Browser::launch(&exe, std::sync::Arc::new(move |m| drop(tx.lock().unwrap().send(m)))).unwrap();
    let page = Page::open(&browser, &url, (400, 300), 1.0).unwrap();
    let mut d =
        Driver { browser, page, rx, frame: None, frames: 0, copied: None, pinched: None, replies: Default::default() };
    d.until("frame", |d| d.frame.is_some());
    d.value_becomes("document.visibilityState", "visible");
    d.eval("window.n = 0; (function f() { window.n++; requestAnimationFrame(f); })()");

    d.page.set_shown(&d.browser, false).unwrap();
    d.value_becomes("document.visibilityState", "hidden");
    let n = d.value("window.n");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(d.value("window.n"), n, "no animation frames while hidden");

    d.page.set_shown(&d.browser, true).unwrap();
    d.value_becomes("document.visibilityState", "visible");
    let before = d.frames;
    d.eval("document.body.style.background = 'rgb(255, 0, 0)'");
    d.until("a frame shown again", |d| d.frames > before && d.pixel(395, 295) == [255, 0, 0]);
}

/// Two pages of one browser both draw: a page opened after another must
/// not stop it (as tabs of one window, the one not in front stopped).
#[test]
fn two_pages_of_one_browser_both_draw() {
    let Some(exe) = chromium() else {
        eprintln!("skipped: no Chromium-based browser found");
        return;
    };
    let url = format!("{}second", serve());
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let browser = Browser::launch(&exe, std::sync::Arc::new(move |m| drop(tx.lock().unwrap().send(m)))).unwrap();
    let mut pages =
        [Page::open(&browser, &url, (400, 300), 1.0).unwrap(), Page::open(&browser, &url, (400, 300), 1.0).unwrap()];
    let mut last: [Option<Frame>; 2] = [None, None];
    // Replies to commands of the test's own.
    let mut replies = std::collections::HashMap::new();
    // A pixel away from the text, as RGB.
    let corner = |f: &Frame| {
        let i = (((f.height - 5) * f.width + f.width - 5) * 4) as usize;
        [f.rgba[i], f.rgba[i + 1], f.rgba[i + 2]]
    };
    type Replies = std::collections::HashMap<u64, Result<serde_json::Value, String>>;
    type Done<'a> = dyn Fn(&[Page; 2], &[Option<Frame>; 2], &Replies) -> bool + 'a;
    // Handle what comes until `done` holds for the pages, the frames last
    // seen and the replies.
    let until =
        |pages: &mut [Page; 2], last: &mut [Option<Frame>; 2], replies: &mut Replies, what: &str, done: &Done<'_>| {
            let deadline = Instant::now() + Duration::from_secs(60);
            while !done(pages, last, replies) {
                let m = deadline.checked_duration_since(Instant::now()).and_then(|left| rx.recv_timeout(left).ok());
                let Some(m) = m else {
                    let corners = last.each_ref().map(|f| f.as_ref().map(corner));
                    panic!("no {what} in time (the corners last drawn: {corners:?})")
                };
                match m {
                    Incoming::Reply { id, result } => {
                        if let Some(p) = pages.iter_mut().find(|p| p.owns(id)) {
                            p.reply(&browser, id, result).unwrap();
                        } else {
                            replies.insert(id, result);
                        }
                    }
                    Incoming::Event { method, params, .. } => {
                        for p in pages.iter_mut() {
                            p.event(&browser, &method, &params).unwrap();
                        }
                    }
                    Incoming::Frame { ack, frame, session, view } => {
                        if let Some(i) =
                            pages.iter().position(|p| session.is_some() && p.session() == session.as_deref())
                        {
                            pages[i].framed(&view);
                            last[i] = Some(frame.unwrap());
                            pages[i].shown_frame(&browser, ack).unwrap();
                        }
                    }
                    Incoming::Closed(why) => panic!("the browser went: {why}"),
                }
            }
        };
    // Both pages' own documents first: the first frames can be about:blank's
    // (the screencast starts with the navigation), which has no body yet.
    until(&mut pages, &mut last, &mut replies, "both pages loaded and drawn", &|p, l, _| {
        (0..2).all(|i| p[i].title() == "Second" && l[i].is_some())
    });
    // Both still: the first page changes again after the second did.
    for (what, i, color) in
        [("page 0 red", 0, [255, 0, 0]), ("page 1 blue", 1, [0, 0, 255]), ("page 0 green", 0, [0, 255, 0])]
    {
        let s = pages[i].session().unwrap().to_owned();
        let css = format!("document.body.style.background = 'rgb({}, {}, {})'", color[0], color[1], color[2]);
        let id = browser.send(Some(&s), "Runtime.evaluate", json!({ "expression": css })).unwrap();
        until(&mut pages, &mut last, &mut replies, &format!("reply colouring {what}"), &|_, _, r| r.contains_key(&id));
        // (A script that threw is answered too, with exceptionDetails.)
        match &replies[&id] {
            Ok(r) if r.get("exceptionDetails").is_none() => {}
            other => panic!("colouring {what} failed: {other:?}"),
        }
        until(&mut pages, &mut last, &mut replies, &format!("{what} drawn"), &|_, l, _| {
            l[i].as_ref().is_some_and(|f| corner(f) == color)
        });
    }
}
