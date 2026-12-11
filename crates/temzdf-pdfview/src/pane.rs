//! Everything the viewer shows and how it reacts to input, independent of the
//! terminal and of threads: the page viewer, the UI chrome (status bar, ...),
//! and the key/mouse bindings. `app.rs` drives it interactively; headless mode
//! and tests drive it directly.

use std::cell::Ref;
use std::collections::HashMap;
use std::time::{Duration, Instant};

use temzdf_scene::{Frame, ImageKey, Images, Layer, Pointer, Swatches, theme};
use termpix_core::geom::{Geometry, Rect};
use termpix_core::input::{
    KeyCode, KeyEvent, KeyEventKind, Modifiers, MouseButton, MouseEvent, MouseEventKind, ScrollDirection, ScrollPhase,
    ScrollUnit,
};
use termpix_core::viewport::{EdgeScroll, Input, is_click};
use termpix_ui::{Canvas, ListView, StatusBar, Text, Theme};

#[cfg(test)]
use crate::document::Document;
use crate::document::{self, SharedDocument};
use crate::keys::Command;
use crate::outline::{self, OutlinePanel};
use crate::pdf::{DocInfo, Link, LinkTarget, PageRect, SearchHit, Target};
use crate::search::SearchState;
use crate::selection::{Caret, PageText, Selection};
use crate::synctex::PdfBox;
use crate::viewer::{LAYER_KEYS_END, Need, Peek, Viewer};

pub const ZOOM_STEP: f32 = 1.1;
/// UI layers sit above page tiles but, like them, below terminal text.
const Z_UI: i32 = -1_073_741_800;
const KEY_SIDEBAR: u32 = LAYER_KEYS_END + 1;
const KEY_PREVIEW: u32 = LAYER_KEYS_END + 3;
/// Link previews float above the UI (still below terminal text).
const Z_PREVIEW: i32 = Z_UI + 10;
/// Link preview size as a fraction of the page area, its border, and how long
/// the pointer may be off both the link and the preview before it closes (time
/// to move from one to the other).
const PREVIEW_WIDTH: f32 = 0.6;
const PREVIEW_HEIGHT: f32 = 0.35;
const PREVIEW_BORDER: u32 = 2;
const PREVIEW_GRACE: Duration = Duration::from_millis(300);
pub const DEFAULT_PREVIEW_DELAY: Duration = Duration::from_millis(300);
/// Overlays (search hits, selection) use keys from here on, one per rectangle.
const KEY_OVERLAYS: u32 = LAYER_KEYS_END + 0x1000;
/// Overlays: above page tiles, below UI.
const Z_OVERLAY: i32 = -1_073_741_850;
/// Forward-search target, shown briefly.
const FLASH_COLOR: [u8; 4] = [255, 70, 70, 80];

/// How long a forward search's highlight stays (`o.forwardflash`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashLength {
    /// This long (none when zero).
    For(Duration),
    /// Until the next key or mouse input (not a pointer move: the caller
    /// decides what counts, see [`PdfPane::input_arrived`]).
    UntilInput,
}

pub const DEFAULT_FLASH: FlashLength = FlashLength::For(Duration::from_millis(1500));
/// How long a text reload anchor waits for the pages around it to load.
const TEXT_ANCHOR_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// A line of text from before a reload (`o.reloadanchor = "text"`), with its
/// neighbours to tell repeated lines apart and its place on screen.
#[derive(Clone, Debug)]
struct TextAnchor {
    line: String,
    prev: String,
    next: String,
    page: usize,
    /// Doc-space y (points) of the line in the old document.
    doc_y: f32,
    screen_y: f32,
    deadline: Instant,
}

/// An internal link under the pointer, previewed once the pointer rests there
/// until `due`.
#[derive(Clone, Debug)]
struct HoverLink {
    page: usize,
    rect: PageRect,
    target: Target,
    due: Instant,
}

/// An open link preview: a [`Peek`] window at the link's target.
#[derive(Clone, Debug)]
struct Preview {
    /// The link it previews: its page and page-space rectangle.
    page: usize,
    link: PageRect,
    peek: Peek,
    /// When the pointer left both the link and the preview.
    left_at: Option<Instant>,
}

/// Work the session asks the caller to do (on a worker, or inline).
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Search {
        generation: u64,
        query: String,
        start_page: usize,
        doc_generation: u32,
    },
    /// Open an external link with the system handler.
    OpenUri(String),
    /// Copy `id` ([`PdfPane::copy`]): the text, for the session's copy
    /// history and clipboard (empty: nothing to copy); `note` says what was
    /// left out (the session's notice shows it).
    Copy {
        id: u64,
        text: String,
        note: Option<String>,
    },
    /// A copy waits for the text of these pages, never shown (the host
    /// reads them one at a time, [`DocCmd::LoadText`]).
    ///
    /// [`DocCmd::LoadText`]: temzdf_pdfcore::workers::DocCmd::LoadText
    ReadText(Vec<usize>),
    /// Copy `id` reads `pages` pages first (the session's notice says so).
    Copying {
        id: u64,
        pages: usize,
    },
    /// Copy `id` will not come.
    CopyDropped {
        id: u64,
        why: CopyDropped,
    },
    /// The search found nothing (the session's notice says so).
    NotFound(String),
    /// SyncTeX inverse search at a page-space point.
    Inverse {
        page: usize,
        x: f32,
        y: f32,
    },
}

/// Why a copy waiting for pages' text will not come.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyDropped {
    /// A newer copy of the pane took its place.
    Replaced,
    /// The document was reloaded (its selection went too).
    Reloaded,
}

impl std::fmt::Display for CopyDropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Replaced => "another copy took its place",
            Self::Reloaded => "the document changed",
        })
    }
}

/// A copy waiting for the text of pages never shown.
#[derive(Debug)]
struct PendingCopy {
    id: u64,
    /// The selection when it was asked for.
    selection: Selection,
    /// Pages whose text was asked for and has not come.
    waiting: std::collections::BTreeSet<usize>,
    /// Pages whose text could not be read: left out.
    failed: std::collections::BTreeSet<usize>,
}

const HISTORY_LIMIT: usize = 100;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    None,
    Redraw,
    Quit,
}

/// The state a widget image was rendered from; re-rendered when it changes.
#[derive(Clone, Debug, PartialEq)]
enum WidgetState {
    List(ListView, u32),
    /// The border around a link preview.
    Frame,
}

struct WidgetImage {
    image: ImageKey,
    state: WidgetState,
    size: (u32, u32),
}

pub struct PdfPane {
    pub viewer: Viewer,
    pub info: DocInfo,
    pub name: String,
    geometry: Geometry,
    text: Text,
    theme: Theme,
    widgets: HashMap<u32, WidgetImage>,
    /// Error shown in the status bar until the next key press.
    pub message: Option<String>,
    /// Informational message, shown the same way in a calmer colour.
    notice: Option<String>,
    outline: OutlinePanel,
    sidebar_open: bool,
    pub search: SearchState,
    /// Search generations start here, so panes sharing a document's search
    /// thread tell their results apart.
    search_base: u64,
    /// Where the view was when the search began (it goes on the back
    /// history, or back to it when a preview is cancelled).
    search_origin: Option<(Target, f32, f32)>,
    /// A search is being previewed (typed: `search_preview`): each query
    /// shows its first hit after `search_origin`.
    previewing: bool,
    /// A search began before any hit was selected (results arrive from a
    /// worker): select the first one after this position once it is found.
    pending_first_hit: Option<Target>,
    requests: Vec<Request>,
    /// Copies made so far (each copy's id is the count then).
    copies: u64,
    /// A copy waiting for pages' text.
    pending_copy: Option<PendingCopy>,
    /// The overlays' solid images.
    swatches: Swatches,
    selection: Option<Selection>,
    /// A left drag is extending the selection.
    selecting: bool,
    /// A selecting drag past the top or bottom edge scrolls on by itself.
    autoscroll: EdgeScroll,
    /// `o.reloadanchor = "text"`: keep the line being read in place on reload.
    pub anchor_by_text: bool,
    /// A line from before the last reload, still to be found in the new text.
    text_anchor: Option<TextAnchor>,
    /// Search hit to re-select once a re-run search (after reload) reaches it.
    restore_hit: Option<(usize, usize)>,
    /// The file changed and a reload is pending (shown in the status bar).
    pub reloading: bool,
    /// Forward-search result highlighted until the deadline (`None`: until
    /// the next input).
    flash: Option<(Vec<PdfBox>, Option<Instant>)>,
    /// How long that highlight stays.
    pub flash_length: FlashLength,
    pointer_shape: Pointer,
    /// `[links] preview`: preview internal links after the pointer rests on
    /// them this long (`None`: never).
    pub preview_delay: Option<Duration>,
    hover: Option<HoverLink>,
    preview: Option<Preview>,
    /// The external link under the pointer, shown in the status bar.
    hover_uri: Option<String>,
    /// Outline state kept across a reload (see [`PdfPane::before_reload`]).
    reload_state: Option<(Vec<Vec<String>>, Option<String>)>,
    /// Where the left button went down (screen pixels).
    press: Option<(f32, f32)>,
    /// Jump history: positions (with horizontal scroll) to go back / forward to.
    back: Vec<(Target, f32)>,
    forward: Vec<(Target, f32)>,
    // Input state
    pointer: (f32, f32),
    drag: Option<((f32, f32), (f32, f32))>,
}

impl PdfPane {
    #[cfg(test)]
    pub fn new(name: String, info: DocInfo, geometry: Geometry) -> Self {
        let doc = Document::shared(info.bounds.clone());
        Self::with_document(name, info, doc, geometry)
    }

    /// A pane on a document other panes may show too (`doc` must be `info`'s).
    pub fn with_document(name: String, info: DocInfo, doc: SharedDocument, geometry: Geometry) -> Self {
        let (w, h) = page_area(geometry);
        let outline = OutlinePanel::new(&info.outline, &info.labels);
        let pages = info.bounds.len();
        Self {
            outline,
            sidebar_open: false,
            search: SearchState::new(pages),
            search_base: 0,
            search_origin: None,
            previewing: false,
            pending_first_hit: None,
            requests: Vec::new(),
            copies: 0,
            pending_copy: None,
            swatches: Swatches::default(),
            selection: None,
            selecting: false,
            autoscroll: EdgeScroll::default(),
            anchor_by_text: false,
            text_anchor: None,
            restore_hit: None,
            reloading: false,
            flash: None,
            flash_length: DEFAULT_FLASH,
            pointer_shape: Pointer::Default,
            preview_delay: Some(DEFAULT_PREVIEW_DELAY),
            hover: None,
            preview: None,
            hover_uri: None,
            reload_state: None,
            press: None,
            back: Vec::new(),
            forward: Vec::new(),
            viewer: Viewer::with_document(doc, w, h),
            info,
            name,
            geometry,
            text: Text::new(),
            theme: Theme::dark(),
            widgets: HashMap::new(),
            message: None,
            notice: None,
            pointer: (0.0, 0.0),
            drag: None,
        }
    }

    /// See `search_base`. Call before any search.
    pub fn set_search_base(&mut self, base: u64) {
        self.search_base = base;
        self.search.generation = base;
    }

    /// The pane is closed: drop its own images (UI, overlays, stand-ins) from
    /// the store; the document's tiles stay with the document.
    pub fn release(&mut self, images: &mut Images) {
        for (_, w) in self.widgets.drain() {
            images.remove(w.image);
        }
        self.swatches.release(images);
        self.viewer.release(images);
    }

    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub fn resize(&mut self, geometry: Geometry) {
        self.geometry = geometry;
        self.close_preview();
        self.apply_area();
    }

    /// Fit the page area to the screen, right of the sidebar when it is open.
    fn apply_area(&mut self) {
        let (w, h) = page_area(self.geometry);
        let side = if self.sidebar_open { self.sidebar_width() } else { 0 };
        self.viewer.set_area(side as i32, w.saturating_sub(side).max(1), h);
    }

    fn row_height(&self) -> u32 {
        (self.geometry.cell.height as f32 * 1.3).round() as u32
    }

    fn sidebar_width(&self) -> u32 {
        let w = self.geometry.width_px();
        (w as f32 * 0.3).clamp(180.0_f32.min(w as f32 / 2.0), 420.0) as u32
    }

    /// Where the outline sidebar is drawn when open: the left side, with the
    /// page area pushed to its right.
    fn sidebar_rect(&self) -> Rect {
        Rect::new(0, 0, self.sidebar_width(), self.viewer.view.screen_h as u32)
    }

    pub fn toggle_sidebar(&mut self) {
        self.close_preview();
        self.sidebar_open = !self.sidebar_open;
        self.apply_area();
        if self.sidebar_open {
            self.outline.select_position(&self.info.outline, self.viewer.top_position());
            let r = self.sidebar_rect();
            let rh = self.row_height();
            self.outline.list.reveal_selected(r.h, rh);
        }
    }

    /// Jump to the selected outline entry.
    fn open_selected_entry(&mut self, now: Instant) {
        if let Some(t) = self.outline.selected_entry().and_then(|i| self.info.outline[i].target) {
            self.push_history();
            self.viewer.goto(t, true, now);
        }
    }

    fn sidebar_key(&mut self, k: &KeyEvent, now: Instant) -> Option<Action> {
        let entries = &self.info.outline;
        let labels = &self.info.labels;
        let r = self.sidebar_rect();
        let rh = self.row_height();
        let p = &mut self.outline;
        match k.code {
            KeyCode::Tab | KeyCode::Escape => {
                self.toggle_sidebar();
                return Some(Action::Redraw);
            }
            KeyCode::Char('j') | KeyCode::Down => p.move_selection(1),
            KeyCode::Char('k') | KeyCode::Up => p.move_selection(-1),
            KeyCode::Char('g') | KeyCode::Home => p.select_first(),
            KeyCode::Char('G') | KeyCode::End => p.select_last(),
            KeyCode::PageDown => p.move_selection(p.list.visible_rows(r.h, rh) as isize),
            KeyCode::PageUp => p.move_selection(-(p.list.visible_rows(r.h, rh) as isize)),
            KeyCode::Char('l') | KeyCode::Right => {
                if let Some(i) = p.selected_entry() {
                    p.set_expanded(entries, labels, i, true);
                }
            }
            KeyCode::Char('h') | KeyCode::Left => {
                if let Some(i) = p.selected_entry() {
                    if p.is_expanded(i) && entries[i].descendants > 0 {
                        p.set_expanded(entries, labels, i, false);
                    } else if let Some(parent) = outline::parent(entries, i) {
                        let row = p.list.items.len();
                        p.move_selection(-(row as isize));
                        while p.selected_entry() != Some(parent) && p.list.selected < Some(row) {
                            p.move_selection(1);
                        }
                    }
                }
            }
            KeyCode::Enter | KeyCode::Char(' ') => {
                self.open_selected_entry(now);
                return Some(Action::Redraw);
            }
            KeyCode::Char('q') => return Some(Action::Quit),
            _ => return None,
        }
        self.outline.list.reveal_selected(r.h, rh);
        Some(Action::Redraw)
    }

    /// Mouse over the open sidebar. Returns true when it needs redrawing.
    fn sidebar_mouse(&mut self, m: &MouseEvent, now: Instant) -> Option<bool> {
        let r = self.sidebar_rect();
        let (x, y) = self.pointer;
        let rh = self.row_height();
        let row = self.outline.list.hit(y - r.y as f32, rh);
        Some(match m.kind {
            MouseEventKind::Move => {
                let changed = self.outline.list.hover != row;
                self.outline.list.hover = row;
                changed
            }
            MouseEventKind::Scroll(ScrollDirection::Down) => {
                self.outline.list.scroll_by(3, r.h, rh);
                true
            }
            MouseEventKind::Scroll(ScrollDirection::Up) => {
                self.outline.list.scroll_by(-3, r.h, rh);
                true
            }
            MouseEventKind::Press(MouseButton::Left) => {
                let Some(row) = row else { return Some(false) };
                let Some(i) = self.outline.entry_at_row(row) else { return Some(false) };
                let e = &self.info.outline[i];
                // Clicking the arrow toggles; clicking the title jumps.
                let arrow_end = r.x as f32 + rh as f32 * (0.5 + e.depth as f32 * 0.9 + 0.9);
                if e.descendants > 0 && x < arrow_end {
                    let open = !self.outline.is_expanded(i);
                    self.outline.set_expanded(&self.info.outline, &self.info.labels, i, open);
                } else {
                    self.outline.list.selected = Some(row);
                    self.open_selected_entry(now);
                }
                true
            }
            _ => false,
        })
    }

    /// Current page as "label (n/N)".
    pub fn page_text(&self) -> String {
        let p = self.viewer.current_page();
        let n = self.viewer.page_count();
        let label = self.info.labels.get(p).cloned().unwrap_or_else(|| (p + 1).to_string());
        if label == (p + 1).to_string() { format!("{label} / {n}") } else { format!("{label} ({} / {n})", p + 1) }
    }

    /// This frame (layers, text cursor, pointer shape, title) and the work
    /// still needed.
    pub fn frame(&mut self, images: &mut Images) -> (Frame, Vec<Need>) {
        self.viewer.peek = self.preview.as_ref().map(|p| p.peek);
        let (mut layers, needs) = self.viewer.frame(images);
        self.overlay_layers(images, &mut layers);
        if self.sidebar_open {
            let r = self.sidebar_rect();
            let state = WidgetState::List(self.outline.list.clone(), self.row_height());
            layers.push(self.widget(images, KEY_SIDEBAR, state, r));
        }
        if let Some(r) = self.preview.as_ref().map(|p| p.peek.rect) {
            let b = PREVIEW_BORDER;
            let outer = Rect::new(r.x - b as i32, r.y - b as i32, r.w + 2 * b, r.h + 2 * b);
            layers.push(Layer { z: Z_PREVIEW, ..self.widget(images, KEY_PREVIEW, WidgetState::Frame, outer) });
        }
        let title = format!("{} — {}", self.name, self.page_text());
        (Frame { layers, pointer: self.pointer_shape, title, ..Default::default() }, needs)
    }

    /// What the pane's status line (drawn by the session below it) says:
    /// the file name, or an error or a notice (a link's address under the
    /// pointer) in its place; on the right a reload under way, the search,
    /// the page and the zoom.
    pub fn status(&self) -> StatusBar {
        // Zoom as a percentage of 96 dpi ("100%" = actual size on a typical screen).
        let zoom = (self.viewer.view.scale * 72.0 / 96.0 * 100.0).round();
        let mut right = format!("{}   {zoom}%", self.page_text());
        if self.search.is_active() {
            right = format!("/{} {}   {right}", self.search.query, self.search_hint());
        }
        if self.reloading {
            right = format!("reloading…   {right}");
        }
        let notice = self.hover_uri.clone().or_else(|| self.notice.clone());
        StatusBar { left: self.name.clone(), right, error: self.message.clone(), notice }
    }

    fn widget(&mut self, images: &mut Images, key: u32, state: WidgetState, rect: Rect) -> Layer {
        // A canvas is at least 1x1 (a tiny pane can leave a widget no
        // room): the image must be as large as what was drawn.
        let rect = Rect { w: rect.w.max(1), h: rect.h.max(1), ..rect };
        let size = (rect.w, rect.h);
        let fresh = self.widgets.get(&key).is_some_and(|w| w.state == state && w.size == size);
        if !fresh {
            let px = match &state {
                WidgetState::List(l, rh) => l.render(&mut self.text, &self.theme, rect.w, rect.h, *rh),
                WidgetState::Frame => {
                    let mut c = Canvas::new(rect.w, rect.h);
                    c.fill_rect(0.0, 0.0, rect.w as f32, rect.h as f32, self.theme.accent);
                    c.finish()
                }
            };
            let image = match self.widgets.get(&key) {
                Some(w) => {
                    images.replace(w.image, rect.w, rect.h, px);
                    w.image
                }
                None => images.add(rect.w, rect.h, px),
            };
            self.widgets.insert(key, WidgetImage { image, state, size });
        }
        let image = self.widgets[&key].image;
        Layer { key, image, src: Rect::new(0, 0, rect.w, rect.h), dst: rect, z: Z_UI }
    }

    /// "k/N" for the status line.
    fn search_hint(&self) -> String {
        if !self.search.is_active() {
            return String::new();
        }
        temzdf_scene::search::hit_count(self.search.current_ordinal(), self.search.total(), self.search.is_complete())
    }

    /// The line nearest a third of the way down the screen, with its neighbours,
    /// as an anchor to find again after a reload.
    fn capture_text_anchor(&mut self, now: Instant) -> Option<TextAnchor> {
        let v = &self.viewer;
        let (page, _, y) = v.screen_to_page_clamped(v.origin_x() as f32 + v.view.screen_w / 2.0, v.view.screen_h / 3.0);
        let text = self.text_of_page(page)?.clone();
        let line = |i: usize| -> String {
            text.lines
                .get(i)
                .map(|l| text.chars[l.start..l.end].iter().map(|c| c.c).collect::<String>())
                .unwrap_or_default()
        };
        // A line with enough letters to be recognisable, nearest the anchor point.
        let i = (0..text.lines.len())
            .filter(|&i| line(i).chars().filter(|c| c.is_alphanumeric()).count() >= 8)
            .min_by(|&a, &b| (text.lines[a].rect.y0 - y).abs().total_cmp(&(text.lines[b].rect.y0 - y).abs()))?;
        let y0 = text.lines[i].rect.y0;
        let (_, screen_y) = self.viewer.page_to_screen(page, 0.0, y0);
        Some(TextAnchor {
            line: line(i),
            prev: if i > 0 { line(i - 1) } else { String::new() },
            next: line(i + 1),
            page,
            doc_y: self.viewer.layout.pages[page].y + y0,
            screen_y,
            deadline: now + TEXT_ANCHOR_WAIT,
        })
    }

    /// Look for the remembered line in the pages around its old page once they
    /// have all loaded (or, with `force`, in those loaded so far), and put it
    /// back at the same height on screen. Returns true when the view moved.
    fn resolve_text_anchor(&mut self, force: bool) -> bool {
        let Some(a) = self.text_anchor.clone() else { return false };
        let n = self.viewer.page_count();
        let mut best: Option<(u32, f32, usize, f32)> = None; // (score, distance, page, y0)
        let pages = a.page.saturating_sub(2)..(a.page + 3).min(n);
        if !force && pages.clone().any(|p| self.viewer.display_list(p).is_none()) {
            return false;
        }
        self.text_anchor = None;
        for p in pages {
            let Some(text) = self.text_of_page(p).map(|t| t.clone()) else { continue };
            let line = |i: usize| -> String {
                text.lines
                    .get(i)
                    .map(|l| text.chars[l.start..l.end].iter().map(|c| c.c).collect::<String>())
                    .unwrap_or_default()
            };
            for (i, l) in text.lines.iter().enumerate() {
                if line(i) != a.line {
                    continue;
                }
                let prev = if i > 0 { line(i - 1) } else { String::new() };
                let score = u32::from(prev == a.prev) + u32::from(line(i + 1) == a.next);
                let dist = (self.viewer.layout.pages[p].y + l.rect.y0 - a.doc_y).abs();
                if best.is_none_or(|b| (score, -dist) > (b.0, -b.1)) {
                    best = Some((score, dist, p, l.rect.y0));
                }
            }
        }
        let Some((_, _, p, y0)) = best else { return false };
        let (_, sy) = self.viewer.page_to_screen(p, 0.0, y0);
        let v = &mut self.viewer;
        v.jump_to(v.view.scroll_x, v.view.scroll_y + (sy - a.screen_y));
        true
    }

    /// A page of the current document finished loading. Returns true when the
    /// view moved (a pending reload anchor was found).
    pub fn page_ready(&mut self) -> bool {
        self.resolve_text_anchor(false)
    }

    #[cfg(test)]
    pub fn page_links(&mut self, page: usize, links: Vec<Link>) {
        self.viewer.doc.borrow_mut().set_links(page, links);
    }

    pub fn pointer(&self) -> Pointer {
        self.pointer_shape
    }

    /// The link at a page-space point.
    fn link_on_page(&self, page: usize, x: f32, y: f32) -> Option<Link> {
        self.viewer.doc.borrow().link_at(page, x, y).cloned()
    }

    /// The link under a screen pixel in the page view, and its page.
    fn link_at(&self, sx: f32, sy: f32) -> Option<(usize, Link)> {
        let (page, x, y) = self.viewer.screen_to_page(sx, sy)?;
        Some((page, self.link_on_page(page, x, y)?))
    }

    /// Track the link under the pointer in the page view: an external link's
    /// URI goes to the status bar; resting on an internal link opens its
    /// preview after the delay. Returns true when the status bar changed.
    fn update_hover(&mut self, m: &MouseEvent, now: Instant) -> bool {
        let (x, y) = self.pointer;
        let hit = if self.drag.is_none() && !self.selecting { self.link_at(x, y) } else { None };
        let hit = hit.map(|(page, l)| (page, l.clone()));
        let uri = match &hit {
            Some((_, Link { target: LinkTarget::External(u), .. })) => Some(u.clone()),
            _ => None,
        };
        let changed = self.hover_uri != uri;
        self.hover_uri = uri;
        match (hit, self.preview_delay) {
            (Some((page, Link { rect, target: LinkTarget::Internal(target) })), Some(delay))
                if m.kind == MouseEventKind::Move =>
            {
                let same = |p: usize, r: &PageRect| p == page && *r == rect;
                let shown = self.preview.as_ref().is_some_and(|p| same(p.page, &p.link));
                if !shown && !self.hover.as_ref().is_some_and(|h| same(h.page, &h.rect)) {
                    self.hover = Some(HoverLink { page, rect, target, due: now + delay });
                }
            }
            _ => self.hover = None,
        }
        changed
    }

    /// Open the preview of a hovered link: below the link (above it when there
    /// is no room), showing what following the link would put at the top of
    /// the screen, with the page's columns where the page view has them.
    fn open_preview(&mut self, h: HoverLink) {
        let v = &self.viewer;
        let s = v.view.scale;
        let area = Rect::new(v.origin_x(), 0, v.view.screen_w as u32, v.view.screen_h as u32);
        let b = PREVIEW_BORDER as i32;
        let target_page = h.target.page.min(v.page_count() - 1);
        let pb = v.layout.pages[target_page];
        let page_w = pb.w * s;
        let w = ((area.w as f32 * PREVIEW_WIDTH).min(page_w) as i32).min(area.w as i32 - 2 * b).max(1);
        let ht = ((area.h as f32 * PREVIEW_HEIGHT) as i32).min(area.h as i32 - 2 * b).max(1);
        let (_, link_top) = v.page_to_screen(h.page, h.rect.x0, h.rect.y0);
        let (_, link_bottom) = v.page_to_screen(h.page, h.rect.x1, h.rect.y1);
        let x = (self.pointer.0 as i32 - w / 2).clamp(area.x + b, (area.right() as i32 - w - b).max(area.x + b));
        let below = link_bottom.ceil() as i32 + b;
        let y = if below + ht + b <= area.bottom() as i32 { below } else { (link_top.floor() as i32 - b - ht).max(b) };
        let page_left = v.page_to_screen(target_page, 0.0, 0.0).0;
        let scroll_x = (pb.x * s + (x as f32 - page_left)).clamp(0.0, (v.layout.width * s - w as f32).max(0.0));
        let scroll_y = (v.target_top(h.target) * s).max(0.0);
        let peek = Peek { rect: Rect::new(x, y, w as u32, ht as u32), scroll_x, scroll_y, z: Z_PREVIEW + 1 };
        self.preview = Some(Preview { page: h.page, link: h.rect, peek, left_at: None });
    }

    /// Close the link preview (and forget a pending one). Returns true if one was open.
    fn close_preview(&mut self) -> bool {
        self.hover = None;
        self.preview.take().is_some()
    }

    /// Mouse events while a link preview is open. Over the preview it takes
    /// them all (`Some`, with whether to redraw): the wheel scrolls it, a click
    /// on a link follows it (external links open, the preview stays) and a
    /// click elsewhere jumps to what it shows. Elsewhere (`None`) the page view
    /// handles them; pressing a button or the wheel there closes the preview,
    /// and so does leaving both it and its link for `PREVIEW_GRACE`.
    fn preview_mouse(&mut self, m: &MouseEvent, now: Instant) -> Option<bool> {
        let p = self.preview.as_mut()?;
        let (x, y) = self.pointer;
        let r = p.peek.rect;
        let b = PREVIEW_BORDER as i32;
        let outer = Rect::new(r.x - b, r.y - b, r.w + 2 * b as u32, r.h + 2 * b as u32);
        if !outer.contains(x as i32, y as i32) {
            let (page, link) = (p.page, p.link);
            let on_link =
                self.viewer.screen_to_page(x, y).is_some_and(|(pg, px, py)| pg == page && contains(&link, px, py));
            let p = self.preview.as_mut()?;
            match m.kind {
                _ if on_link => p.left_at = None,
                MouseEventKind::Move => {
                    p.left_at.get_or_insert(now);
                }
                MouseEventKind::Press(_) | MouseEventKind::Scroll(_) => {
                    self.close_preview();
                }
                _ => {}
            }
            return None;
        }
        p.left_at = None;
        let peek = p.peek;
        self.hover = None;
        let link = self
            .viewer
            .peek_to_page(&peek, x, y)
            .and_then(|(page, px, py)| self.link_on_page(page, px, py))
            .map(|l| l.target.clone());
        self.pointer_shape = if link.is_some() { Pointer::Link } else { Pointer::Default };
        let uri = match &link {
            Some(LinkTarget::External(u)) => Some(u.clone()),
            _ => None,
        };
        let mut redraw = self.hover_uri != uri;
        self.hover_uri = uri;
        let ctrl = m.modifiers.contains(Modifiers::CTRL);
        match m.kind {
            MouseEventKind::Scroll(dir) if !ctrl => {
                let step = 3.0 * self.geometry.cell.height as f32;
                let d = match dir {
                    ScrollDirection::Down => step,
                    ScrollDirection::Up => -step,
                    _ => return Some(redraw),
                };
                let v = &self.viewer;
                let max = (v.layout.height * v.view.scale - peek.rect.h as f32).max(0.0);
                let p = self.preview.as_mut()?;
                p.peek.scroll_y = (p.peek.scroll_y + d).clamp(0.0, max);
                redraw = true;
            }
            MouseEventKind::Press(MouseButton::Left) => self.press = Some((x, y)),
            MouseEventKind::Release(MouseButton::Left) => {
                let clicked =
                    self.press.take().is_some_and(|(px, py)| is_click((px.into(), py.into()), (x.into(), y.into())));
                if clicked && !ctrl {
                    match link {
                        Some(uri @ LinkTarget::External(_)) => self.follow(uri, now),
                        Some(target) => {
                            self.close_preview();
                            self.follow(target, now);
                        }
                        None => {
                            let target = self.peek_top(&peek);
                            self.close_preview();
                            self.follow(LinkTarget::Internal(target), now);
                        }
                    }
                    redraw = true;
                }
            }
            _ => {}
        }
        Some(redraw)
    }

    /// The jump target that puts what a peek window shows at the top of the screen.
    fn peek_top(&self, peek: &Peek) -> Target {
        let v = &self.viewer;
        let dy = peek.scroll_y / v.view.scale + crate::viewer::TARGET_MARGIN;
        let page = v.layout.page_at(dy);
        let b = v.layout.pages[page];
        Target { page, y: Some((dy - b.y).clamp(0.0, b.h)) }
    }

    /// Remember the current position before a jump.
    fn push_history(&mut self) {
        let here = (self.viewer.top_position(), self.viewer.view.scroll_x);
        if self
            .back
            .last()
            .is_some_and(|(t, _)| t.page == here.0.page && (t.y.unwrap_or(0.0) - here.0.y.unwrap_or(0.0)).abs() < 1.0)
        {
            return;
        }
        self.push_back(here);
    }

    /// Put a place on the back history (the oldest goes past
    /// `HISTORY_LIMIT`); the forward history is gone.
    fn push_back(&mut self, place: (Target, f32)) {
        self.back.push(place);
        if self.back.len() > HISTORY_LIMIT {
            self.back.remove(0);
        }
        self.forward.clear();
    }

    fn history(&mut self, backwards: bool, now: Instant) {
        let (from, to) =
            if backwards { (&mut self.back, &mut self.forward) } else { (&mut self.forward, &mut self.back) };
        let Some((pos, sx)) = from.pop() else {
            self.notice = Some(
                if backwards { "Already at the oldest position" } else { "Already at the newest position" }.into(),
            );
            return;
        };
        to.push((self.viewer.top_position(), self.viewer.view.scroll_x));
        // Positions were recorded at the screen top; go there exactly.
        let v = &mut self.viewer;
        let b = v.layout.pages[pos.page.min(v.page_count() - 1)];
        let y = (b.y + pos.y.unwrap_or(0.0)) * v.view.scale;
        v.viewport.x.jump_to(sx as f64);
        let dy = y as f64 - v.viewport.y.target();
        key_scroll(v, dy, now);
    }

    fn follow(&mut self, target: LinkTarget, now: Instant) {
        match target {
            LinkTarget::Internal(t) => {
                self.push_history();
                self.viewer.goto(t, true, now);
            }
            LinkTarget::External(uri) => {
                self.notice = Some(format!("Opening {uri}"));
                self.requests.push(Request::OpenUri(uri));
            }
        }
    }

    /// Requests for the caller (searches to run).
    pub fn take_requests(&mut self) -> Vec<Request> {
        std::mem::take(&mut self.requests)
    }

    /// Results for one page. Returns true when the screen should be redrawn.
    pub fn search_hits(&mut self, generation: u64, page: usize, hits: Vec<SearchHit>, now: Instant) -> bool {
        if !self.search.add(generation, page, hits) {
            return false;
        }
        // After a reload, re-select the hit that was current if it still exists.
        if let Some((p, i)) = self.restore_hit
            && p == page
        {
            self.restore_hit = None;
            if self.search.hits[p].get(i).is_some() {
                self.search.current = Some((p, i));
            }
        }
        // The first match after where the search began, if none is selected
        // yet (while previewing, after where the preview began).
        let from = match self.search_origin.filter(|_| self.previewing) {
            Some(o) => Some(o.0),
            None => self.pending_first_hit,
        };
        if self.search.current.is_none()
            && let Some(from) = from
            && let Some(hit) = self.search.find_from(from, true)
            && self.search.hits[hit.0].get(hit.1).is_some()
            && (self.search.is_complete() || (hit.0 == page && !self.wrapped(from, hit, true)))
        {
            self.search.current = Some(hit);
            if self.pending_first_hit.take().is_some() {
                self.clear_searching();
            }
            self.reveal_hit(hit, now);
        }
        // A preview found nothing: back where it began (as Vim's incsearch).
        if self.previewing && self.search.is_complete() && self.search.total() == 0 {
            self.back_to_search_origin();
        }
        // Done: what was waited for (Enter, `n`, `N`) found nothing, or the
        // "Searching" message is out of date.
        if self.search.is_complete() {
            let waited = self.pending_first_hit.take().is_some() || self.searching_shown();
            self.clear_searching();
            if waited && self.search.total() == 0 {
                self.not_found();
            }
        }
        true
    }

    /// Whether `hit`, found from `from`, was found by wrapping around (it is
    /// before `from` going `forward`): only right when every page is
    /// searched, else later pages may have one still.
    fn wrapped(&self, from: Target, hit: (usize, usize), forward: bool) -> bool {
        let y = self.search.hits[hit.0].get(hit.1).map_or(0.0, SearchHit::top);
        let (hit, from) = ((hit.0, y), (from.page, from.y.unwrap_or(0.0)));
        if forward { hit < from } else { hit > from }
    }

    /// Whether the status bar says `step_search`'s "Searching" message.
    fn searching_shown(&self) -> bool {
        self.message.as_deref().and_then(|m| m.strip_prefix("Searching: ")) == Some(self.search.query.as_str())
    }

    /// Drop the "Searching" message: the hit came.
    fn clear_searching(&mut self) {
        if self.searching_shown() {
            self.message = None;
        }
    }

    /// Nothing was found: the session says so ([`Request::NotFound`]).
    fn not_found(&mut self) {
        self.clear_searching();
        self.requests.push(Request::NotFound(self.search.query.clone()));
    }

    /// Search hit `hit` in sight ([`PdfPane::reveal`]).
    fn reveal_hit(&mut self, hit: (usize, usize), now: Instant) {
        if let Some(Target { page, y: Some(y) }) = self.search.target(hit) {
            self.reveal(page, y, now);
        }
    }

    /// Show page-space `y` of `page` (a search hit, a forward search's
    /// place): unless it is already comfortably on screen (10-85 % down),
    /// scroll to put it 30 % down. Whether it scrolled; the scroll is
    /// animated, so the view is still where it was for the caller to note
    /// (the back history).
    fn reveal(&mut self, page: usize, y: f32, now: Instant) -> bool {
        let (_, sy) = self.viewer.page_to_screen(page, 0.0, y);
        let h = self.viewer.view.screen_h;
        if (h * 0.1..=h * 0.85).contains(&sy) {
            return false;
        }
        let offset = h * 0.3 / self.viewer.view.scale;
        self.viewer.goto(Target { page, y: Some((y - offset).max(0.0)) }, true, now);
        true
    }

    /// Start a search for `query`: a blank one stops the pane's search in
    /// the search thread.
    fn run_search(&mut self, query: String) {
        let generation = self.search.start(&query);
        let start_page = self.search_origin.map_or_else(|| self.viewer.top_position().page, |o| o.0.page);
        let doc_generation = self.viewer.generation();
        self.requests.push(Request::Search { generation, query, start_page, doc_generation });
    }

    /// Drop the search, here and in the search thread.
    fn clear_search(&mut self) {
        self.run_search(String::new());
    }

    /// Show a forward-search result: jump to the first box (unless it is already
    /// comfortably visible) and highlight the boxes briefly.
    pub fn forward_result(&mut self, mut boxes: Vec<PdfBox>, now: Instant) {
        // A SyncTeX file older than the PDF (written after it, or left from
        // a build without SyncTeX) can name pages it no longer has.
        let pages = self.viewer.page_count();
        boxes.retain(|b| b.page < pages);
        let Some(first) = boxes.first().copied() else { return };
        // The editor's position wins over a reload anchor still waiting for pages.
        self.text_anchor = None;
        if self.reveal(first.page, first.rect.y0, now) {
            self.push_history();
        }
        self.flash = match self.flash_length {
            FlashLength::For(d) if d.is_zero() => None,
            FlashLength::For(d) => Some((boxes, Some(now + d))),
            FlashLength::UntilInput => Some((boxes, None)),
        };
    }

    /// A key or mouse input arrived: a highlight shown until then goes.
    /// Returns true when the screen changed.
    pub fn input_arrived(&mut self) -> bool {
        self.flash.take_if(|f| f.1.is_none()).is_some()
    }

    /// When the screen next needs redrawing without any input (a highlight
    /// expiring), if ever.
    /// Move the selection head to the caret under the pointer.
    fn extend_selection(&mut self) -> bool {
        let (sx, sy) = self.pointer;
        let Some(head) = self.caret_at(sx, sy) else { return false };
        let Some(sel) = self.selection.as_mut() else { return false };
        let changed = sel.head != head;
        sel.head = head;
        changed
    }

    /// Whether anything is moving on its own (scroll animation, selection
    /// auto-scroll), so the caller should keep ticking.
    pub fn is_animating(&self) -> bool {
        self.viewer.is_animating() || self.autoscroll.is_active()
    }

    /// Advance animations to `now`. Returns true when the view changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = self.viewer.tick(now);
        if let Some(h) = self.hover.as_mut().filter(|h| now >= h.due) {
            if self.viewer.is_animating() {
                // The link is moving; wait until the page stands still.
                h.due = now + self.preview_delay.unwrap_or(DEFAULT_PREVIEW_DELAY);
            } else if let Some(h) = self.hover.take() {
                self.open_preview(h);
                changed = true;
            }
        }
        if self.preview.as_ref().and_then(|p| p.left_at).is_some_and(|t| now >= t + PREVIEW_GRACE) {
            changed |= self.close_preview();
        }
        if self.text_anchor.as_ref().is_some_and(|a| now >= a.deadline) {
            changed |= self.resolve_text_anchor(true);
        }
        // The forward-search highlight ends on the caller's clock (a replay's
        // simulated one too), not the wall clock.
        if self.flash.as_ref().and_then(|f| f.1).is_some_and(|end| now >= end) {
            self.flash = None;
            changed = true;
        }
        if self.autoscroll.is_active() {
            let by = self.autoscroll.step(now) as f32;
            let v = &mut self.viewer;
            let before = v.view.scroll_y;
            v.jump_to(v.view.scroll_x, before + by);
            changed |= self.viewer.view.scroll_y != before;
            changed |= self.extend_selection();
        }
        changed
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        let flash = self.flash.as_ref().and_then(|f| f.1);
        let anchor = self.text_anchor.as_ref().map(|a| a.deadline);
        let hover = self.hover.as_ref().map(|h| h.due);
        let leave = self.preview.as_ref().and_then(|p| p.left_at).map(|t| t + PREVIEW_GRACE);
        [flash, anchor, hover, leave].into_iter().flatten().min()
    }

    /// The file changed and the document thread has the new version. Keep the
    /// reading position (see `Viewer::document_replaced`), sidebar state, outline
    /// expansion and the search query (re-run on the new text); drop the text
    /// selection and per-page caches. History entries are clamped to the new
    /// page count. See doc/design/reload.md.
    #[cfg(test)]
    pub fn reload(&mut self, images: &mut Images, info: DocInfo) {
        self.before_reload();
        self.viewer.doc.borrow_mut().replace(images, info.bounds.clone());
        self.after_reload(images, info);
    }

    /// First half of [`PdfPane::reload`] for documents shared by several panes:
    /// call it on every pane while the old document is still there, then
    /// [`Document::replace`] once, then [`PdfPane::after_reload`] on every pane.
    pub fn before_reload(&mut self) {
        // The pages it waits for are of the old version.
        if let Some(old) = self.pending_copy.take() {
            self.requests.push(Request::CopyDropped { id: old.id, why: CopyDropped::Reloaded });
        }
        let collapsed = self.outline.collapsed_paths(&self.info.outline);
        let selected_title = self.outline.selected_entry().map(|i| self.info.outline[i].title.clone());
        // Remember the line being read while the old text is still there.
        self.text_anchor = if self.anchor_by_text { self.capture_text_anchor(Instant::now()) } else { None };
        self.reload_state = Some((collapsed, selected_title));
    }

    /// Second half of [`PdfPane::reload`], after the document was replaced.
    pub fn after_reload(&mut self, images: &mut Images, info: DocInfo) {
        let (collapsed, selected_title) = self.reload_state.take().unwrap_or_default();
        self.close_preview();
        self.hover_uri = None;
        self.viewer.document_replaced(images, info.bounds.clone());
        let pages = info.bounds.len();
        self.selection = None;
        self.selecting = false;
        for (t, _) in self.back.iter_mut().chain(self.forward.iter_mut()) {
            t.page = t.page.min(pages - 1);
        }
        self.outline = OutlinePanel::new(&info.outline, &info.labels);
        self.outline.restore_collapsed(&info.outline, &info.labels, &collapsed);
        self.info = info;
        if let Some(title) = selected_title
            && let Some(i) = self.info.outline.iter().position(|e| e.title == title)
        {
            self.outline.select_entry(i);
        }
        let query = self.search.query.clone();
        let current = self.search.current;
        // Generations only go up: a search from before an earlier reload
        // must not pass for the new one.
        let generation = self.search.generation.max(self.search_base);
        self.search = SearchState::new(pages);
        self.search.generation = generation;
        if !query.is_empty() {
            self.run_search(query);
            // Remember which hit was current; it is restored as results arrive.
            self.restore_hit = current;
        }
    }

    /// Search for `query` (the `search-for` command): the place it starts
    /// from goes on the back history, and the first hit is shown once it is
    /// known. An empty query clears the search. After a preview of it
    /// (`search_preview`) the search goes on from there: where the preview
    /// began is the place, the hit shown stays.
    pub fn search_for(&mut self, query: &str) -> Action {
        let query = query.replace(['\n', '\r'], " ");
        let previewed = std::mem::take(&mut self.previewing);
        if !(previewed && self.search_origin.is_some() && self.search.query == query) {
            if !previewed || self.search_origin.is_none() {
                let v = &self.viewer;
                self.search_origin = Some((v.top_position(), v.view.scroll_x, v.view.scroll_y));
            }
            self.search.clear();
            self.pending_first_hit = None;
            self.run_search(query);
        }
        self.submit_search();
        Action::Redraw
    }

    /// Preview a search for `query` as it is typed (Vim's incsearch; the
    /// `search-preview` command): the first hit after where the preview
    /// began is shown once known; nothing found (or an empty query), the
    /// view goes back there. `search_for` ends it, `search_cancel` drops it.
    pub fn search_preview(&mut self, query: &str) -> Action {
        let query = query.replace(['\n', '\r'], " ");
        if !self.previewing || self.search_origin.is_none() {
            let v = &self.viewer;
            self.search_origin = Some((v.top_position(), v.view.scroll_x, v.view.scroll_y));
            self.previewing = true;
        }
        if query == self.search.query && self.search.is_active() {
            return Action::None;
        }
        self.pending_first_hit = None;
        self.message = None;
        self.run_search(query);
        if !self.search.is_active() {
            self.back_to_search_origin();
        }
        Action::Redraw
    }

    /// Drop the search; a preview's view goes back where it began (the
    /// `search-cancel` command).
    pub fn search_cancel(&mut self) -> Action {
        if std::mem::take(&mut self.previewing) {
            self.back_to_search_origin();
        }
        self.search_origin = None;
        self.pending_first_hit = None;
        self.clear_search();
        self.clear_searching();
        Action::Redraw
    }

    /// Back to where the search began, exactly (the view has not changed
    /// size or document since: it is typed meanwhile).
    fn back_to_search_origin(&mut self) {
        if let Some((_, sx, sy)) = self.search_origin {
            self.viewer.jump_to(sx, sy);
        }
    }

    /// A search began: remember where (back history), and go to the first
    /// hit when it comes.
    fn submit_search(&mut self) {
        let origin = self.search_origin.take();
        if let Some((pos, sx, _)) = origin {
            self.push_back((pos, sx));
        }
        if self.search.is_active() && self.search.current.is_none() {
            self.pending_first_hit = Some(origin.map_or_else(|| self.viewer.top_position(), |o| o.0));
        }
        if self.search.is_active() && self.search.total() == 0 && self.search.is_complete() {
            self.not_found();
        }
    }

    fn step_search(&mut self, forward: bool, now: Instant) {
        if !self.search.is_active() {
            return;
        }
        // From the current hit while it is in sight (once the scrolling to
        // it ends), else from the view, as Vim's `n` goes from the cursor:
        // after `gg`, the first hit from the top.
        let in_sight = self
            .search
            .current
            .and_then(|h| self.search.target(h))
            .is_some_and(|t| self.viewer.in_sight_at_rest(t.page, t.y.unwrap_or(0.0)));
        let hit = match self.search.current {
            Some(_) if in_sight => self.search.step(forward),
            _ => {
                let from = self.viewer.rest_top_position();
                let h = self.search.find_from(from, forward);
                // Wrapped while pages are still searched: wait instead.
                let h = h.filter(|&h| self.search.is_complete() || !self.wrapped(from, h, forward));
                self.search.current = h;
                h
            }
        };
        match hit {
            Some(h) => self.reveal_hit(h, now),
            // Not found yet: say so, and (forward) go to the first hit
            // when it comes, as after Enter.
            None if !self.search.is_complete() => {
                if forward {
                    self.pending_first_hit = Some(self.viewer.rest_top_position());
                }
                self.message = Some(format!("Searching: {}", self.search.query));
            }
            None => self.not_found(),
        }
    }

    /// Overlay layers on visible pages: search hits and the text selection.
    fn overlay_layers(&mut self, images: &mut Images, layers: &mut Vec<Layer>) {
        // Bound the overlay image cache (sizes change with zoom), before
        // the layers name its images, so none this frame shows goes.
        self.swatches.trim(images);
        let mut rects: Vec<(usize, PageRect, [u8; 4])> = Vec::new();
        for page in self.viewer.visible_pages() {
            if self.search.is_active() {
                for (i, hit) in self.search.hits[page].iter().enumerate() {
                    let color = if self.search.current == Some((page, i)) { theme::CURRENT_HIT } else { theme::HIT };
                    rects.extend(hit.rects.iter().map(|r| (page, *r, color)));
                }
            }
            if let Some(sel) = self.selection
                && let Some(Some(text)) = self.viewer.doc.borrow().texts.get(page)
            {
                rects.extend(sel.rects(page, text).into_iter().map(|r| (page, r, theme::SELECTION)));
            }
            if let Some((boxes, _)) = &self.flash {
                rects.extend(boxes.iter().filter(|b| b.page == page).map(|b| (page, b.rect, FLASH_COLOR)));
            }
        }
        let scale = self.viewer.view.scale;
        let area =
            Rect::new(self.viewer.origin_x(), 0, self.viewer.view.screen_w as u32, self.viewer.view.screen_h as u32);
        for (key, (page, r, color)) in (KEY_OVERLAYS..).zip(rects) {
            let (x0, y0) = self.viewer.page_to_screen(page, r.x0, r.y0);
            let w = ((r.x1 - r.x0) * scale).round().max(1.0) as u32;
            let h = ((r.y1 - r.y0) * scale).round().max(1.0) as u32;
            let dst = Rect::new(x0.round() as i32, y0.round() as i32, w, h);
            // Clip to the page area so overlays never cover the UI.
            let Some(vis) = dst.intersect(&area) else { continue };
            let image = self.swatches.get(images, w, h, color);
            let src = Rect::new(vis.x - dst.x, vis.y - dst.y, vis.w, vis.h);
            layers.push(Layer { key, image, src, dst: vis, z: Z_OVERLAY });
        }
    }

    /// Text of a page, extracted on first use from its display list.
    fn text_of_page(&self, page: usize) -> Option<Ref<'_, PageText>> {
        document::text_of_page(&self.viewer.doc, page)
    }

    /// The caret nearest a screen point, on the page under it (or the nearest page).
    fn caret_at(&mut self, sx: f32, sy: f32) -> Option<Caret> {
        let (page, x, y) = self.viewer.screen_to_page_clamped(sx, sy);
        Some((page, self.text_of_page(page)?.caret_at(x, y)))
    }

    /// Copy the selection: its id, `None` when nothing is selected. The
    /// text comes as [`Request::Copy`] with that id, at once when every
    /// page of it was shown, else once the text of the others was read
    /// ([`Request::ReadText`], [`PdfPane::text_arrived`]); a copy still
    /// waiting is dropped ([`Request::CopyDropped`]).
    pub fn copy(&mut self) -> Option<u64> {
        let selection = self.selection.filter(|s| !s.is_empty())?;
        self.copies += 1;
        let id = self.copies;
        if let Some(old) = self.pending_copy.take() {
            self.requests.push(Request::CopyDropped { id: old.id, why: CopyDropped::Replaced });
        }
        let empty = std::collections::BTreeSet::new();
        self.pending_copy = Some(PendingCopy { id, selection, waiting: empty.clone(), failed: empty });
        self.finish_copy();
        Some(id)
    }

    /// The pending copy's text, if every page of it is there (or could not
    /// be read); else the pages still missing are asked for.
    fn finish_copy(&mut self) {
        let Some(mut pending) = self.pending_copy.take() else { return };
        let ((p0, _), (p1, _)) = pending.selection.ordered();
        // Text comes from pages' display lists (shown pages) or was read
        // alone; pages never shown are read first. (Again after the host
        // forgot the text, which it does when nothing shows the document.)
        let missing: std::collections::BTreeSet<usize> =
            (p0..=p1).filter(|p| !pending.failed.contains(p) && self.text_of_page(*p).is_none()).collect();
        if !missing.is_empty() {
            self.requests.push(Request::ReadText(missing.iter().copied().collect()));
            if pending.waiting.is_empty() {
                self.requests.push(Request::Copying { id: pending.id, pages: missing.len() });
            }
            pending.waiting = missing;
            self.pending_copy = Some(pending);
            return;
        }
        let text = pending.selection.text(&self.viewer.doc.borrow().texts);
        let failed = pending.failed.len();
        let note = (failed > 0).then(|| format!("{failed} page(s) could not be read were left out"));
        self.requests.push(Request::Copy { id: pending.id, text, note });
    }

    /// The text of `page` was read (`ok`), or could not be: a copy waiting
    /// for it goes on.
    pub fn text_arrived(&mut self, page: usize, ok: bool) {
        let Some(pending) = &mut self.pending_copy else { return };
        if !pending.waiting.remove(&page) {
            return;
        }
        if !ok {
            pending.failed.insert(page);
        }
        if pending.waiting.is_empty() {
            self.finish_copy();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_selection(&mut self, selection: Selection) {
        self.selection = Some(selection);
    }

    /// Whether a copy waits for pages' text (for tests).
    pub fn copy_pending(&self) -> bool {
        self.pending_copy.is_some()
    }

    /// The keys the pane handles itself, before mappings: any key closes a
    /// link preview, the search prompt takes all keys, the outline its own.
    /// `None`: the key is for mappings (and the pane may need a redraw if
    /// `redraw` became true).
    pub fn key_first(&mut self, k: &KeyEvent, now: Instant, redraw: &mut bool) -> Option<Action> {
        if k.kind == KeyEventKind::Release || matches!(k.code, KeyCode::Modifier(_)) {
            return Some(Action::None);
        }
        if self.close_preview() {
            if k.code == KeyCode::Escape {
                return Some(Action::Redraw);
            }
            *redraw = true;
        }
        self.message = None;
        // The reader moved on; a pending reload anchor would pull them back.
        self.text_anchor = None;
        self.notice = None;
        if self.sidebar_open
            && let Some(action) = self.sidebar_key(k, now)
        {
            return Some(action);
        }
        None
    }

    /// Run a page-view command (see `keys::Command`), with an optional count.
    pub fn command(&mut self, cmd: Command, count: Option<usize>, now: Instant) -> Action {
        // How many times (counts saturate; more than 100 is never meant).
        let n = count.unwrap_or(1).clamp(1, 100);
        let v = &mut self.viewer;
        let page = v.view.screen_h as f64 * 0.9 * n as f64;
        let half = v.view.screen_h as f64 * 0.5 * n as f64;
        let centre = (v.view.screen_w / 2.0, v.view.screen_h / 2.0);
        match cmd {
            Command::Cancel if self.selection.is_some() => self.selection = None,
            Command::Cancel if self.search.is_active() => self.clear_search(),
            Command::Cancel => return Action::Quit,
            Command::Copy => {
                self.copy();
            }
            Command::ToggleSidebar => self.toggle_sidebar(),
            Command::ScrollDown => key_steps(v, false, 1.0, n, now),
            Command::ScrollUp => key_steps(v, false, -1.0, n, now),
            Command::ScrollRight => key_steps(v, true, 1.0, n, now),
            Command::ScrollLeft => key_steps(v, true, -1.0, n, now),
            Command::PageDown => key_scroll(v, page, now),
            Command::PageUp => key_scroll(v, -page, now),
            Command::HalfPageDown => key_scroll(v, half, now),
            Command::HalfPageUp => key_scroll(v, -half, now),
            Command::FirstPage => {
                self.push_history();
                let animate = self.viewer.viewport.y.config.animate_keys;
                self.viewer.goto_page(count.map_or(0, |c| c.saturating_sub(1)), animate, now);
            }
            Command::LastPage => {
                self.push_history();
                let animate = self.viewer.viewport.y.config.animate_keys;
                match count {
                    Some(c) => self.viewer.goto_page(c.saturating_sub(1), animate, now),
                    None => key_scroll(&mut self.viewer, f64::INFINITY, now),
                }
            }
            Command::Back => (0..n).for_each(|_| self.history(true, now)),
            Command::Forward => (0..n).for_each(|_| self.history(false, now)),
            Command::ZoomIn => v.zoom(ZOOM_STEP.powi(n as i32), centre),
            Command::ZoomOut => v.zoom(1.0 / ZOOM_STEP.powi(n as i32), centre),
            Command::FitWidth => v.fit_width(),
            Command::NextMatch => (0..n).for_each(|_| self.step_search(true, now)),
            Command::PrevMatch => (0..n).for_each(|_| self.step_search(false, now)),
        }
        Action::Redraw
    }

    /// Returns true when the view changed.
    pub fn mouse(&mut self, m: &MouseEvent, now: Instant) -> bool {
        self.pointer = m.pixel_pos(self.geometry.cell);
        if matches!(m.kind, MouseEventKind::Press(_)) || m.kind.is_scroll() {
            self.text_anchor = None;
        }
        if let MouseEventKind::ScrollBy { dx, dy, unit, phase } = m.kind {
            return self.scroll_by(m, (dx, dy), unit, phase, now);
        }
        // A pinch zooms about the pointer, as Ctrl and the wheel do, but by
        // its own amount.
        if let MouseEventKind::Pinch { delta, .. } = m.kind {
            if delta == 0 {
                return false;
            }
            let v = &mut self.viewer;
            let pointer = (self.pointer.0 - v.origin_x() as f32, self.pointer.1);
            v.zoom(1.0 + delta as f32 / 10_000.0, pointer);
            return true;
        }
        let had_preview = self.preview.is_some();
        if let Some(redraw) = self.preview_mouse(m, now) {
            return redraw;
        }
        let closed = had_preview && self.preview.is_none();
        let (x, y) = self.pointer;
        // A selection or drag that moved over the sidebar is still the page's.
        let over_sidebar = self.sidebar_open
            && self.drag.is_none()
            && !self.selecting
            && self.sidebar_rect().contains(x as i32, y as i32);
        if over_sidebar {
            self.hover = None;
            let uri_cleared = self.hover_uri.take().is_some();
            return self.sidebar_mouse(m, now).unwrap_or(false) || closed || uri_cleared;
        }
        // Below the page (the session's status line under the pane) is not
        // the page: no links, no selection or drag starts there (the wheel
        // still scrolls; a drag or selection begun on the page goes on).
        let over_status =
            y >= self.viewer.view.screen_h && self.drag.is_none() && !self.selecting && !m.kind.is_scroll();
        if over_status {
            self.hover = None;
            self.pointer_shape = Pointer::Default;
            self.press = None;
            let uri_cleared = self.hover_uri.take().is_some();
            // (The sidebar's highlight too: the pointer may come from there.)
            let left_sidebar = self.outline.list.hover.take().is_some();
            return closed || uri_cleared || left_sidebar;
        }
        // Leaving the sidebar clears its hover highlight.
        let mut redraw = self.outline.list.hover.take().is_some() || closed;
        let (x, y) = self.pointer;
        // Links: pointer shape and preview on hover, follow on click (press and
        // release in place).
        self.pointer_shape =
            if self.drag.is_none() && self.link_at(x, y).is_some() { Pointer::Link } else { Pointer::Default };
        redraw |= self.update_hover(m, now);
        match m.kind {
            MouseEventKind::Press(MouseButton::Left) => self.press = Some((x, y)),
            MouseEventKind::Release(MouseButton::Left) => {
                let clicked =
                    self.press.take().is_some_and(|(px, py)| is_click((px.into(), py.into()), (x.into(), y.into())));
                if clicked
                    && !m.modifiers.contains(Modifiers::CTRL)
                    && let Some(target) = self.link_at(x, y).map(|(_, l)| l.target.clone())
                {
                    self.close_preview();
                    self.drag = None;
                    self.follow(target, now);
                    return true;
                }
            }
            MouseEventKind::Press(MouseButton::Other(8)) => {
                self.history(true, now);
                return true;
            }
            MouseEventKind::Press(MouseButton::Other(9)) => {
                self.history(false, now);
                return true;
            }
            _ => {}
        }
        self.page_mouse(m, now) || redraw
    }

    /// Scrolling by an amount (see [`MouseEventKind::ScrollBy`]). Wheel
    /// notches add up and each whole one is a wheel step (outline, preview,
    /// Ctrl to zoom as for the wheel). Pixels from fingers or the system's
    /// inertia move the page exactly, with no easing (the system has its
    /// own); from a wheel they ease. Over the outline or a preview, pixels
    /// count as notches of three rows.
    fn scroll_by(
        &mut self,
        m: &MouseEvent,
        (dx, dy): (i32, i32),
        unit: ScrollUnit,
        phase: ScrollPhase,
        now: Instant,
    ) -> bool {
        let (dx, dy) = (f64::from(dx) / 100.0, f64::from(dy) / 100.0);
        let (x, y) = self.pointer;
        let row = 3.0 * f64::from(self.geometry.cell.height.max(1));
        let over_list =
            self.preview.is_some() || (self.sidebar_open && self.sidebar_rect().contains(x as i32, y as i32));
        let mods = m.modifiers;
        if unit == ScrollUnit::Line || over_list || mods.contains(Modifiers::CTRL) {
            // Wheel steps, to whatever is under the pointer.
            let (sx, sy) = self.viewer.viewport.notches(dx, dy, unit, row);
            let mut redraw = false;
            for (n, pos, neg) in
                [(sy, ScrollDirection::Down, ScrollDirection::Up), (sx, ScrollDirection::Right, ScrollDirection::Left)]
            {
                let dir = if n > 0 { pos } else { neg };
                for _ in 0..n.unsigned_abs() {
                    redraw |= self.mouse(&MouseEvent { kind: MouseEventKind::Scroll(dir), ..*m }, now);
                }
            }
            return redraw;
        }
        self.viewer.viewport.pixels(dx, dy, phase, mods, now);
        self.viewer.sync_view();
        true
    }

    fn page_mouse(&mut self, m: &MouseEvent, now: Instant) -> bool {
        let v = &mut self.viewer;
        // Pointer in page-area coordinates.
        let pointer = (self.pointer.0 - v.origin_x() as f32, self.pointer.1);
        let mods = m.modifiers;
        match m.kind {
            MouseEventKind::Scroll(dir) => match v.viewport.wheel(dir, mods, now) {
                Input::Zoom(n) if n > 0 => v.zoom(ZOOM_STEP.powi(n), pointer),
                Input::Zoom(n) => v.zoom(1.0 / ZOOM_STEP.powi(-n), pointer),
                Input::Scrolled => {}
                Input::Ignored => return false,
            },
            // Left drag over text selects; elsewhere (and with the middle or
            // right button) it pans. Pressing on a link does neither (it is a click).
            // Ctrl+click: SyncTeX inverse search (open the source in the editor).
            MouseEventKind::Press(MouseButton::Left) if mods.contains(Modifiers::CTRL) => {
                let (sx, sy) = self.pointer;
                if let Some((page, x, y)) = self.viewer.screen_to_page(sx, sy) {
                    self.requests.push(Request::Inverse { page, x, y });
                }
                return false;
            }
            MouseEventKind::Press(MouseButton::Left) => {
                let (sx, sy) = self.pointer;
                let had_selection = self.selection.take().is_some();
                if self.link_at(sx, sy).is_some() {
                    return had_selection;
                }
                let over_text = self
                    .viewer
                    .screen_to_page(sx, sy)
                    .is_some_and(|(page, x, y)| self.text_of_page(page).is_some_and(|t| t.has_text_at(x, y)));
                if over_text && let Some(caret) = self.caret_at(sx, sy) {
                    self.selection = Some(Selection { anchor: caret, head: caret });
                    self.selecting = true;
                    return true;
                }
                let v = &self.viewer;
                self.drag = Some((self.pointer, (v.view.scroll_x, v.view.scroll_y)));
                return had_selection;
            }
            MouseEventKind::Press(MouseButton::Middle | MouseButton::Right) => {
                self.drag = Some((self.pointer, (v.view.scroll_x, v.view.scroll_y)));
                return false;
            }
            MouseEventKind::Drag(MouseButton::Left) if self.selecting => {
                let (y, h) = (self.pointer.1.into(), self.viewer.view.screen_h.into());
                self.autoscroll.drag(y, h, self.geometry.cell.height, now);
                return self.extend_selection();
            }
            MouseEventKind::Drag(_) => {
                let Some((p0, s0)) = self.drag else { return false };
                v.jump_to(s0.0 - (self.pointer.0 - p0.0), s0.1 - (self.pointer.1 - p0.1));
            }
            MouseEventKind::Release(_) => {
                self.drag = None;
                self.autoscroll.stop();
                if std::mem::take(&mut self.selecting) {
                    if self.selection.is_some_and(|s| s.is_empty()) {
                        self.selection = None;
                    } else {
                        self.copy();
                    }
                    return true;
                }
                return false;
            }
            _ => return false,
        }
        true
    }
}

fn contains(r: &PageRect, x: f32, y: f32) -> bool {
    x >= r.x0 && x <= r.x1 && y >= r.y0 && y <= r.y1
}

/// Pixel size of the page area: the whole pane.
fn page_area(g: Geometry) -> (u32, u32) {
    (g.width_px(), g.height_px().max(1))
}

/// `n` line steps from keys (`ScrollConfig::animate_keys` says whether they
/// animate), sideways or down (`dir` 1.0) or up.
fn key_steps(v: &mut Viewer, sideways: bool, dir: f64, n: usize, now: Instant) {
    let axis = if sideways { &mut v.viewport.x } else { &mut v.viewport.y };
    for _ in 0..n {
        axis.key_step(dir, now);
    }
    v.sync_view();
}

/// Scroll down by `dy` pixels (up when negative) for a key.
fn key_scroll(v: &mut Viewer, dy: f64, now: Instant) {
    v.viewport.y.key_scroll_by(dy, now);
    v.sync_view();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pdf;
    use termpix_core::geom::CellSize;
    use termpix_core::input::{CoordUnit, MouseEvent, MouseEventKind};
    use termpix_core::scroll::ScrollConfig;

    /// A session on the fixture with every page loaded, at 900x600 pixels.
    fn session() -> PdfPane {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let info = pdf::doc_info(&doc).unwrap();
        let geometry = Geometry { cols: 90, rows: 30, cell: CellSize { width: 10, height: 20 } };
        let mut s = PdfPane::new("sample.pdf".into(), info, geometry);
        for p in 0..s.viewer.page_count() {
            s.viewer.page_loaded(0, p, pdf::display_list(&doc, p).unwrap());
            s.page_links(p, pdf::page_links(&doc, p, s.info.bounds[p]).unwrap());
        }
        s
    }

    fn mouse(s: &mut PdfPane, kind: MouseEventKind, (x, y): (f32, f32)) -> bool {
        let ev = MouseEvent { kind, x: x as i32, y: y as i32, unit: CoordUnit::Pixel, modifiers: Modifiers::NONE };
        s.mouse(&ev, Instant::now())
    }

    /// Screen position of the middle of the first character of `needle` on page 0.
    fn char_pos(s: &mut PdfPane, needle: &str, offset: usize) -> (f32, f32) {
        let text = s.text_of_page(0).unwrap().clone();
        let all: String = text.chars.iter().map(|c| c.c).collect();
        let i = all[..all.find(needle).unwrap()].chars().count() + offset;
        let r = text.chars[i].rect;
        s.viewer.page_to_screen(0, (r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0)
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn forward_search_scrolls_as_search_does_only_outside_10_to_85_percent() {
        let mut s = session();
        let h = s.viewer.view.screen_h;
        let x = s.viewer.origin_x() as f32 + s.viewer.view.screen_w / 2.0;
        let place = |s: &PdfPane, at: f32| {
            let (page, _, y) = s.viewer.screen_to_page(x, h * at).unwrap();
            PdfBox { page, rect: PageRect { x0: 10.0, y0: y, x1: 50.0, y1: y + 10.0 } }
        };
        let top = s.viewer.view_state().top;
        let b = place(&s, 0.83);
        s.forward_result(vec![b], Instant::now());
        assert!(!s.viewer.is_animating() && s.viewer.view_state().top == top, "83 % down: in sight already");
        assert!(s.back.is_empty(), "no jump, nothing to go back to");
        let b = place(&s, 0.9);
        s.forward_result(vec![b], Instant::now());
        assert!(s.viewer.is_animating(), "90 % down: scrolled");
        assert_eq!(s.back.len(), 1, "where it was, for going back");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn forward_results_past_the_last_page_are_ignored() {
        let mut s = session();
        let pages = s.viewer.page_count();
        let rect = PageRect { x0: 10.0, y0: 10.0, x1: 50.0, y1: 20.0 };
        let top = s.viewer.view_state().top;
        s.forward_result(vec![PdfBox { page: pages + 3, rect }], Instant::now());
        assert!(s.flash.is_none());
        assert_eq!(s.viewer.view_state().top.page, top.page, "no jump");
        // Valid boxes after an invalid one still count.
        let now = Instant::now();
        s.forward_result(vec![PdfBox { page: pages, rect }, PdfBox { page: pages - 1, rect }], now);
        assert_eq!(s.flash.as_ref().map(|f| f.0.len()), Some(1));
        // The highlight goes when the given clock passes its end, however
        // long the test itself took.
        s.frame(&mut temzdf_scene::Images::new());
        assert!(s.flash.is_some(), "drawn while it lasts");
        assert!(s.tick(now + Duration::from_millis(1500)));
        assert!(s.flash.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn forward_highlights_last_as_long_as_configured() {
        let mut s = session();
        let rect = PageRect { x0: 10.0, y0: 10.0, x1: 50.0, y1: 20.0 };
        let boxes = || vec![PdfBox { page: 0, rect }];
        let now = Instant::now();
        let ms = Duration::from_millis;
        // A length: gone at that time, not before; input does not end it.
        s.flash_length = FlashLength::For(ms(200));
        s.forward_result(boxes(), now);
        assert!(!s.input_arrived());
        assert_eq!(s.next_deadline(), Some(now + ms(200)));
        s.tick(now + ms(199));
        assert!(s.flash.is_some());
        assert!(s.tick(now + ms(200)));
        assert!(s.flash.is_none());
        // Zero: none at all.
        s.flash_length = FlashLength::For(Duration::ZERO);
        s.forward_result(boxes(), now);
        assert!(s.flash.is_none());
        // Until input: no time ends it (nor wakes the viewer for it), the
        // next input does.
        s.flash_length = FlashLength::UntilInput;
        s.forward_result(boxes(), now);
        assert_eq!(s.next_deadline(), None);
        s.tick(now + Duration::from_secs(3600));
        assert!(s.flash.is_some());
        assert!(s.input_arrived());
        assert!(s.flash.is_none());
        assert!(!s.input_arrived(), "nothing more to take away");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn next_match_before_the_search_finished_waits_for_it() {
        let mut s = session();
        let now = Instant::now();
        s.search_for("x");
        let generation = match s.take_requests().last() {
            Some(Request::Search { generation, .. }) => *generation,
            other => panic!("{other:?}"),
        };
        s.pending_first_hit = None;
        s.command(Command::NextMatch, None, now);
        assert!(s.message.as_deref().is_some_and(|m| m.starts_with("Searching")), "{:?}", s.message);
        let rect = PageRect { x0: 10.0, y0: 100.0, x1: 50.0, y1: 110.0 };
        s.search_hits(generation, 0, vec![rect.into()], now);
        assert_eq!(s.search.current, Some((0, 0)), "the hit it waited for");
        assert_eq!(s.message, None, "found: no longer searching");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn next_match_does_not_wrap_while_later_pages_are_searched() {
        let mut s = session();
        let now = Instant::now();
        assert!(s.viewer.page_count() > 2);
        s.search_for("x");
        let generation = match s.take_requests().last() {
            Some(Request::Search { generation, .. }) => *generation,
            other => panic!("{other:?}"),
        };
        s.pending_first_hit = None;
        // Page 0 has a hit and is done; the pages after the view are not.
        let rect = PageRect { x0: 10.0, y0: 100.0, x1: 50.0, y1: 110.0 };
        s.search_hits(generation, 0, vec![rect.into()], now);
        s.viewer.goto(Target { page: 1, y: None }, false, now);
        s.command(Command::NextMatch, None, now);
        assert_eq!(s.search.current, None, "no jump back to page 0");
        assert!(s.message.as_deref().is_some_and(|m| m.starts_with("Searching")), "{:?}", s.message);
        // The later pages have nothing: then it wraps.
        for p in 1..s.viewer.page_count() {
            s.search_hits(generation, p, Vec::new(), now);
        }
        assert_eq!(s.search.current, Some((0, 0)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn next_and_prev_match_go_from_the_view_once_the_current_hit_is_out_of_sight() {
        let mut s = session();
        let now = Instant::now();
        assert!(s.viewer.page_count() > 2);
        s.search_for("x");
        let generation = match s.take_requests().last() {
            Some(Request::Search { generation, .. }) => *generation,
            other => panic!("{other:?}"),
        };
        s.pending_first_hit = None;
        // Hits on page 0 and two on page 2; every page searched.
        let hit = |y0: f32| PageRect { x0: 10.0, y0, x1: 50.0, y1: y0 + 10.0 }.into();
        for p in 0..s.viewer.page_count() {
            let hits = match p {
                0 => vec![hit(100.0)],
                2 => vec![hit(100.0), hit(200.0)],
                _ => Vec::new(),
            };
            s.search_hits(generation, p, hits, now);
        }
        s.viewer.goto(Target { page: 2, y: None }, false, now);
        s.search.current = Some((2, 1));

        // `gg`, then `n`: the first hit from the top, not the one after (2, 1).
        s.viewer.goto(Target { page: 0, y: None }, false, now);
        s.command(Command::NextMatch, None, now);
        assert_eq!(s.search.current, Some((0, 0)));

        // `n` again while the view still scrolls to the hit it shows: from
        // that hit, in sight once the scrolling ends.
        s.command(Command::NextMatch, None, now);
        assert_eq!(s.search.current, Some((2, 0)));
        assert!(s.viewer.is_animating(), "the view still scrolls to it");
        s.command(Command::NextMatch, None, now);
        assert_eq!(s.search.current, Some((2, 1)), "the next on the same page");

        // Up to page 1, then `N`: the last hit before the top.
        s.viewer.goto(Target { page: 1, y: None }, false, now);
        s.command(Command::PrevMatch, None, now);
        assert_eq!(s.search.current, Some((0, 0)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn searches_keep_the_back_history_bounded() {
        let mut s = session();
        for i in 0..HISTORY_LIMIT + 20 {
            s.search_for(&format!("q{i}"));
        }
        assert_eq!(s.back.len(), HISTORY_LIMIT);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_search_that_finished_empty_says_so() {
        // Right after searching, after next-match, and after prev-match.
        for step in [None, Some(Command::NextMatch), Some(Command::PrevMatch)] {
            let mut s = session();
            let now = Instant::now();
            s.search_for("x");
            let generation = match s.take_requests().last() {
                Some(Request::Search { generation, .. }) => *generation,
                other => panic!("{other:?}"),
            };
            if let Some(cmd) = step {
                // (No first hit awaited from Enter, as after a reload.)
                s.pending_first_hit = None;
                s.command(cmd, None, now);
            }
            for p in 0..s.viewer.page_count() {
                s.search_hits(generation, p, Vec::new(), now);
            }
            assert_eq!(s.take_requests(), vec![Request::NotFound("x".into())], "{step:?}");
            assert_eq!(s.message, None, "{step:?}: not in the status line");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn the_status_bar_is_not_the_page_under_it() {
        let mut s = session();
        let y = s.viewer.view.screen_h + 5.0;
        let x = s.viewer.origin_x() as f32 + s.viewer.view.screen_w / 2.0;
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), (x, y));
        assert!(s.drag.is_none() && !s.selecting, "nothing starts there");
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), (x, y));
        assert!(s.take_requests().is_empty(), "no link followed");
        // From the outline straight down into the status bar: its hover goes.
        s.toggle_sidebar();
        let side = s.sidebar_rect();
        let x = (side.x + 5) as f32;
        let first_row = s.row_height() as f32 * (f32::from(u8::from(s.outline.list.title.is_some())) + 0.5);
        mouse(&mut s, MouseEventKind::Move, (x, first_row));
        assert!(s.outline.list.hover.is_some(), "the first outline row is hovered");
        mouse(&mut s, MouseEventKind::Move, (x, y));
        assert!(s.outline.list.hover.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn frames_name_no_overlay_image_trimmed_from_the_cache() {
        let mut s = session();
        assert!(s.text_of_page(0).is_some(), "text the selection covers");
        s.selection = Some(crate::selection::Selection { anchor: (0, 0), head: (0, 40) });
        let mut images = temzdf_scene::Images::new();
        // A cache full of sizes from other zoom levels, about to be trimmed.
        for i in 0..=256 {
            s.swatches.get(&mut images, 1000 + i, 1, [0; 4]);
        }
        let (frame, _) = s.frame(&mut images);
        let overlays: Vec<_> = frame.layers.iter().filter(|l| l.z == Z_OVERLAY).collect();
        assert!(!overlays.is_empty(), "the selection is drawn");
        for l in overlays {
            assert!(images.get(l.image).is_some(), "overlay layer {} names a removed image", l.key);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn copies_of_pages_never_shown_wait_for_their_text() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let info = pdf::doc_info(&doc).unwrap();
        let geometry = Geometry { cols: 90, rows: 30, cell: CellSize { width: 10, height: 20 } };
        let selection = crate::selection::Selection { anchor: (0, 0), head: (2, 5) };
        // A pane whose `shown` pages were shown, the selection made.
        let pane = |shown: &[usize]| {
            let mut s = PdfPane::new("sample.pdf".into(), info.clone(), geometry);
            for &p in shown {
                s.viewer.page_loaded(0, p, pdf::display_list(&doc, p).unwrap());
            }
            s.selection = Some(selection);
            s
        };
        let text_of = |p: usize| {
            PageText::extract(&pdf::display_list(&doc, p).unwrap(), pdf::page_bounds(&doc).unwrap()[p]).unwrap()
        };
        // Every page shown: the copy is there at once.
        let mut all = pane(&[0, 1, 2]);
        let id = all.copy().unwrap();
        let [Request::Copy { id: got, text: expected, note: None }] = &all.take_requests()[..] else {
            panic!("a copy at once")
        };
        assert_eq!(*got, id);
        assert!(!all.copy_pending());

        // Page 1 never shown: its text is asked for, then the copy comes.
        let mut s = pane(&[0, 2]);
        let id = s.copy().unwrap();
        assert_eq!(s.take_requests(), vec![Request::ReadText(vec![1]), Request::Copying { id, pages: 1 }]);
        s.text_arrived(0, true);
        assert!(s.take_requests().is_empty(), "not a page it waits for");
        s.viewer.doc.borrow_mut().set_text(1, text_of(1));
        s.text_arrived(1, true);
        assert_eq!(s.take_requests(), vec![Request::Copy { id, text: expected.clone(), note: None }]);
        assert!(!s.copy_pending());

        // A page that could not be read is left out, and said so.
        let mut s = pane(&[0, 2]);
        let id = s.copy().unwrap();
        s.take_requests();
        s.text_arrived(1, false);
        let [Request::Copy { id: got, note: Some(note), .. }] = &s.take_requests()[..] else {
            panic!("a copy with a note")
        };
        assert_eq!((*got, note.as_str()), (id, "1 page(s) could not be read were left out"));

        // A newer copy, or a reload, drops the one waiting.
        let mut s = pane(&[0, 2]);
        let first = s.copy().unwrap();
        s.take_requests();
        let second = s.copy().unwrap();
        assert_eq!(
            s.take_requests(),
            vec![
                Request::CopyDropped { id: first, why: CopyDropped::Replaced },
                Request::ReadText(vec![1]),
                Request::Copying { id: second, pages: 1 },
            ]
        );
        s.before_reload();
        assert_eq!(s.take_requests(), vec![Request::CopyDropped { id: second, why: CopyDropped::Reloaded }]);
        s.text_arrived(1, true);
        assert!(s.take_requests().is_empty(), "nothing waits any more");
        // Nothing selected: no copy.
        s.selection = None;
        assert_eq!(s.copy(), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn tiny_panes_draw_without_panicking() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let info = pdf::doc_info(&doc).unwrap();
        for (cols, rows, cw, ch) in [(1, 1, 1, 1), (2, 1, 10, 20), (90, 1, 10, 1)] {
            let geometry = Geometry { cols, rows, cell: CellSize { width: cw, height: ch } };
            let mut s = PdfPane::new("sample.pdf".into(), info.clone(), geometry);
            s.sidebar_open = true;
            let mut images = Images::new();
            s.frame(&mut images);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn page_view_commands_take_counts() {
        let mut s = session();
        let now = Instant::now();
        let scale = s.viewer.view.scale;
        s.command(Command::ZoomIn, Some(2), now);
        assert!((s.viewer.view.scale - scale * ZOOM_STEP * ZOOM_STEP).abs() < 1e-3, "two steps");
        let page = s.viewer.view.screen_h as f64 * 0.9;
        let from = s.viewer.viewport.y.target();
        s.command(Command::PageDown, Some(2), now);
        let moved = s.viewer.viewport.y.target() - from;
        assert!(moved > page * 1.5, "two pages, not one: {moved} vs {page}");
        // The jump history too (Vim's 3<C-o>): three jumps, then back two
        // entries and forward two.
        let mut t = now;
        for page in [1, 2, 3] {
            s.command(Command::LastPage, Some(page), t);
            // The jump done: positions are recorded where the view is.
            t += Duration::from_secs(2);
            s.tick(t);
        }
        let back = s.back.len();
        s.command(Command::Back, Some(2), now);
        assert_eq!((s.back.len(), s.forward.len()), (back - 2, 2), "two entries back");
        s.command(Command::Forward, Some(2), now);
        assert_eq!((s.back.len(), s.forward.len()), (back, 0));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn scrolling_keys_move_at_once_when_they_do_not_animate() {
        let mut s = session();
        let config = ScrollConfig { animate_keys: false, ..Default::default() };
        s.viewer.viewport.set_config(config);
        let t0 = Instant::now();
        let y = |s: &PdfPane| {
            assert!(!s.viewer.is_animating());
            s.viewer.view.scroll_y
        };
        // Held down (key repeat, quicker than a flick): the same step each time.
        for i in 1..=10 {
            s.command(Command::ScrollDown, None, t0 + Duration::from_millis(20 * i));
            assert_eq!(y(&s), config.step as f32 * i as f32);
        }
        let half = s.viewer.view.screen_h * 0.5;
        s.command(Command::HalfPageUp, None, t0);
        // (Inside the first page: the jump history keeps places on pages.)
        assert_eq!(y(&s), 10.0 * config.step as f32 - half);
        let before = y(&s);
        s.command(Command::LastPage, None, t0);
        assert!(y(&s) > before);
        s.command(Command::FirstPage, None, t0);
        assert_eq!(y(&s), 0.0);
        s.command(Command::Back, None, t0);
        assert!(y(&s) > before, "back at the bottom");
        s.command(Command::Back, None, t0);
        assert!((y(&s) - before).abs() < 0.01, "{} vs {before}", y(&s));
        // The wheel still eases.
        mouse(&mut s, MouseEventKind::Scroll(ScrollDirection::Down), (450.0, 300.0));
        assert!(s.viewer.is_animating());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_selection_released_over_the_sidebar_ends_and_copies() {
        let mut s = session();
        let a = char_pos(&mut s, "temzdf sample", 0);
        s.sidebar_open = true;
        let side = s.sidebar_rect();
        let over = ((side.x + 5) as f32, a.1);
        assert!(a.0 > over.0, "the text is right of the sidebar");
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), (a.0 + 1.0, a.1));
        mouse(&mut s, MouseEventKind::Drag(MouseButton::Left), (a.0 + 40.0, a.1));
        mouse(&mut s, MouseEventKind::Drag(MouseButton::Left), over);
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), over);
        assert!(!s.selecting, "the release reached the page");
        assert!(matches!(s.take_requests()[..], [Request::Copy { .. }]));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn drag_over_text_selects_and_copies() {
        let mut s = session();
        let a = char_pos(&mut s, "temzdf sample", 0);
        let b = char_pos(&mut s, "temzdf sample document", "temzdf sample document".len() - 1);
        // Pressing a few pixels left of the text still selects (the e2e case).
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), (a.0 - 8.0, a.1));
        mouse(&mut s, MouseEventKind::Drag(MouseButton::Left), ((a.0 + b.0) / 2.0, a.1));
        mouse(&mut s, MouseEventKind::Drag(MouseButton::Left), (b.0 + 4.0, b.1));
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), (b.0 + 4.0, b.1));
        let [Request::Copy { text, note: None, .. }] = &s.take_requests()[..] else { panic!("a copy") };
        assert_eq!(text, "temzdf sample document");
        // The session says it copied, not the status bar.
        assert_eq!(s.status().notice, None);
    }

    fn info(name: &str) -> DocInfo {
        pdf::doc_info(&pdf::open(&pdf::fixture(name)).unwrap()).unwrap()
    }

    fn comp() -> Images {
        Images::new()
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn reload_keeps_the_reading_position() {
        let mut s = session();
        let mut c = comp();
        let b = s.viewer.layout.pages[1];
        // Top of the screen 40% into page 2.
        s.viewer.jump_to(0.0, (b.y + 0.4 * b.h) * s.viewer.view.scale);
        let before = s.viewer.top_position();
        s.reload(&mut c, info("sample.pdf"));
        let after = s.viewer.top_position();
        assert_eq!(after.page, before.page);
        assert!((after.y.unwrap() - before.y.unwrap()).abs() < 0.5, "{before:?} {after:?}");
        assert_eq!(s.viewer.generation(), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn text_anchor_keeps_the_line_in_place_when_text_is_inserted_above() {
        let mut s = session();
        s.anchor_by_text = true;
        let mut c = comp();
        let b = s.viewer.layout.pages[0];
        s.viewer.jump_to(0.0, (b.y + 0.3 * b.h) * s.viewer.view.scale);
        s.reload(&mut c, info("sample-insert.pdf"));
        let anchor = s.text_anchor.clone().expect("a line to anchor on");
        // A line of the introduction's paragraph (which line depends on the
        // pane's height).
        let intro = [&anchor.prev, &anchor.line, &anchor.next].iter().any(|l| l.contains("example.com"));
        assert!(intro, "below the inserted text: {anchor:?}");
        let position_based = s.viewer.view.scroll_y;
        let doc = pdf::open(&pdf::fixture("sample-insert.pdf")).unwrap();
        for p in 0..s.viewer.page_count() {
            s.viewer.page_loaded(1, p, pdf::display_list(&doc, p).unwrap());
            s.page_ready();
        }
        assert!(s.text_anchor.is_none());
        assert_ne!(s.viewer.view.scroll_y, position_based, "the inserted text moved the line");
        // The same line is back at the same height on screen.
        let (page, _, y) = s.viewer.screen_to_page_clamped(450.0, anchor.screen_y + 1.0);
        let text = s.text_of_page(page).unwrap().clone();
        let line = text
            .lines
            .iter()
            .find(|l| text.chars[l.start..l.end].iter().map(|c| c.c).collect::<String>() == anchor.line)
            .expect("the line is on the page under its old height");
        assert!((line.rect.y0 - y).abs() < 2.0, "{} vs {y}", line.rect.y0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn input_cancels_a_pending_text_anchor() {
        let mut s = session();
        s.anchor_by_text = true;
        let mut c = comp();
        s.reload(&mut c, info("sample-insert.pdf"));
        assert!(s.text_anchor.is_some());
        mouse(&mut s, MouseEventKind::Scroll(ScrollDirection::Down), (450.0, 300.0));
        assert!(s.text_anchor.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn reload_clamps_to_the_last_page_and_keeps_the_fraction() {
        let mut s = session();
        let mut c = comp();
        let b = s.viewer.layout.pages[2];
        s.viewer.jump_to(0.0, (b.y + 0.25 * b.h) * s.viewer.view.scale);
        s.reload(&mut c, info("sample-short.pdf"));
        assert_eq!(s.viewer.page_count(), 2);
        let after = s.viewer.top_position();
        // Page 3 no longer exists: last page, same fraction (unless the view is
        // clamped at the end of the document).
        assert_eq!(after.page, 1);
        let h = s.viewer.layout.pages[1].h;
        let at_end = s.viewer.view.scroll_y >= s.viewer.view.max_scroll_y(&s.viewer.layout) - 0.5;
        assert!(at_end || (after.y.unwrap() / h - 0.25).abs() < 0.01, "{after:?}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn reload_reruns_the_search_and_keeps_the_sidebar() {
        let mut s = session();
        let mut c = comp();
        let now = Instant::now();
        s.command(Command::ToggleSidebar, None, now);
        s.search_for("needle");
        let first = match s.take_requests().last() {
            Some(Request::Search { generation, .. }) => *generation,
            other => panic!("{other:?}"),
        };
        s.reload(&mut c, info("sample-short.pdf"));
        assert!(s.sidebar_open);
        let second = match s.take_requests().as_slice() {
            [Request::Search { query, doc_generation: 1, generation, .. }] => {
                assert_eq!(query, "needle");
                *generation
            }
            other => panic!("{other:?}"),
        };
        // Each reload's search is new: results of an earlier one are stale.
        s.reload(&mut c, info("sample-short.pdf"));
        let third = match s.take_requests().as_slice() {
            [Request::Search { generation, .. }] => *generation,
            other => panic!("{other:?}"),
        };
        assert!(first < second && second < third, "{first} {second} {third}");
        assert!(!s.search_hits(second, 0, Vec::new(), now), "the previous reload's results");
    }

    fn scroll_by(s: &mut PdfPane, dy: i32, unit: ScrollUnit, phase: ScrollPhase, now: Instant) -> bool {
        let kind = MouseEventKind::ScrollBy { dx: 0, dy, unit, phase };
        s.mouse(&MouseEvent { kind, x: 450, y: 300, unit: CoordUnit::Pixel, modifiers: Modifiers::NONE }, now)
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn fingers_move_the_page_exactly_and_wheel_amounts_ease() {
        let mut s = session();
        let now = Instant::now();
        let y0 = s.viewer.view.scroll_y;
        // Fingers and the system's inertia: followed at once, no easing; one
        // 120 px move or four of 30 px end in the same place.
        scroll_by(&mut s, 12000, ScrollUnit::Pixel, ScrollPhase::Touch, now);
        assert_eq!((s.viewer.view.scroll_y - y0, s.is_animating()), (120.0, false));
        for _ in 0..4 {
            scroll_by(&mut s, 3000, ScrollUnit::Pixel, ScrollPhase::Momentum, now);
        }
        assert_eq!((s.viewer.view.scroll_y - y0, s.is_animating()), (240.0, false));
        // A wheel's pixels ease to the same amount.
        scroll_by(&mut s, -24000, ScrollUnit::Pixel, ScrollPhase::Wheel, now);
        assert!(s.is_animating());
        s.tick(now + std::time::Duration::from_secs(5));
        assert_eq!(s.viewer.view.scroll_y, y0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn wheel_notches_add_up_to_wheel_steps() {
        let (mut a, mut b) = (session(), session());
        let now = Instant::now();
        let later = now + std::time::Duration::from_secs(5);
        mouse(&mut a, MouseEventKind::Scroll(ScrollDirection::Down), (450.0, 300.0));
        a.tick(later);
        // Half a notch does nothing yet; the second half is the step.
        let y0 = b.viewer.view.scroll_y;
        scroll_by(&mut b, 50, ScrollUnit::Line, ScrollPhase::Wheel, now);
        b.tick(later);
        assert_eq!(b.viewer.view.scroll_y, y0);
        scroll_by(&mut b, 50, ScrollUnit::Line, ScrollPhase::Wheel, now);
        b.tick(later);
        assert_eq!(b.viewer.view.scroll_y, a.viewer.view.scroll_y);
        assert!(b.viewer.view.scroll_y > y0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn ctrl_wheel_zooms_around_the_pointer() {
        let mut s = session();
        let ctrl_wheel = |s: &mut PdfPane, dir, at: (f32, f32)| {
            let ev = MouseEvent {
                kind: MouseEventKind::Scroll(dir),
                x: at.0 as i32,
                y: at.1 as i32,
                unit: CoordUnit::Pixel,
                modifiers: Modifiers::CTRL,
            };
            s.mouse(&ev, Instant::now());
            s.tick(Instant::now() + std::time::Duration::from_secs(5));
        };
        for (dir, at) in [
            (ScrollDirection::Up, (700.0, 400.0)),
            (ScrollDirection::Up, (150.0, 100.0)),
            (ScrollDirection::Down, (600.0, 300.0)),
        ] {
            let before = s.viewer.screen_to_page(at.0, at.1).unwrap();
            ctrl_wheel(&mut s, dir, at);
            let after = s.viewer.screen_to_page(at.0, at.1).unwrap();
            assert_eq!(before.0, after.0, "{dir:?} at {at:?}");
            assert!(
                (before.1 - after.1).abs() < 0.5 && (before.2 - after.2).abs() < 0.5,
                "{dir:?} at {at:?}: {before:?} -> {after:?}"
            );
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_pinch_zooms_by_its_amount_around_the_pointer() {
        use termpix_core::input::PinchPhase;
        let mut s = session();
        let pinch = |s: &mut PdfPane, delta, phase, at: (f32, f32)| {
            let ev = MouseEvent {
                kind: MouseEventKind::Pinch { delta, phase },
                x: at.0 as i32,
                y: at.1 as i32,
                unit: CoordUnit::Pixel,
                modifiers: Modifiers::NONE,
            };
            s.mouse(&ev, Instant::now())
        };
        let at = (700.0, 400.0);
        let scale = s.viewer.view.scale;
        let before = s.viewer.screen_to_page(at.0, at.1).unwrap();
        assert!(!pinch(&mut s, 0, PinchPhase::Begin, at));
        for _ in 0..3 {
            assert!(pinch(&mut s, 1000, PinchPhase::Change, at));
        }
        assert!(!pinch(&mut s, 0, PinchPhase::End, at));
        assert!((s.viewer.view.scale / scale - 1.1f32.powi(3)).abs() < 1e-3, "{} -> {}", scale, s.viewer.view.scale);
        let after = s.viewer.screen_to_page(at.0, at.1).unwrap();
        assert_eq!(before.0, after.0);
        assert!((before.1 - after.1).abs() < 0.5 && (before.2 - after.2).abs() < 0.5, "{before:?} -> {after:?}");
        // Out again, about another point (one the scrolling limits let
        // stay where it is).
        let at = (600.0, 300.0);
        let before = s.viewer.screen_to_page(at.0, at.1).unwrap();
        assert!(pinch(&mut s, -500, PinchPhase::Change, at));
        let after = s.viewer.screen_to_page(at.0, at.1).unwrap();
        assert!((before.1 - after.1).abs() < 0.5 && (before.2 - after.2).abs() < 0.5, "{before:?} -> {after:?}");
    }

    /// The generation of the one search `s` asked for since the last call.
    fn search_generation(s: &mut PdfPane) -> u64 {
        match s.take_requests().as_slice() {
            [.., Request::Search { generation, .. }] => *generation,
            other => panic!("{other:?}"),
        }
    }

    fn rect(y: f32) -> PageRect {
        PageRect { x0: 10.0, y0: y, x1: 50.0, y1: y + 10.0 }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_cleared_search_stops_in_the_search_thread() {
        let mut s = session();
        let now = Instant::now();
        let blank = |s: &mut PdfPane| match s.take_requests().as_slice() {
            [Request::Search { generation, query, .. }] if query.is_empty() => *generation,
            other => panic!("{other:?}"),
        };
        // Cancelled, by the command or Escape, or emptied: a blank query
        // goes to the thread, a newer generation than the search.
        let clears: [fn(&mut PdfPane, Instant) -> Action; 3] =
            [|s, _| s.search_cancel(), |s, now| s.command(Command::Cancel, None, now), |s, _| s.search_for("")];
        for clear in clears {
            s.search_for("x");
            let searched = search_generation(&mut s);
            clear(&mut s, now);
            assert!(blank(&mut s) > searched);
            assert!(!s.search.is_active());
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_preview_does_not_wrap_to_an_earlier_hit_before_the_rest_is_searched() {
        let mut s = session();
        let now = Instant::now();
        s.viewer.goto(Target { page: 1, y: Some(400.0) }, false, now);
        s.search_preview("x");
        let generation = match s.take_requests().as_slice() {
            [Request::Search { generation, start_page: 1, .. }] => *generation,
            other => panic!("{other:?}"),
        };
        // The page the search started on comes first: its only hit is above
        // where the search began.
        s.search_hits(generation, 1, vec![rect(10.0).into()], now);
        assert_eq!(s.search.current, None, "a later page may have one");
        s.search_hits(generation, 2, vec![rect(100.0).into()], now);
        assert_eq!(s.search.current, Some((2, 0)));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_preview_goes_back_when_cancelled_emptied_or_not_found() {
        let mut s = session();
        let later = Instant::now() + Duration::from_secs(10);
        let now = Instant::now();
        s.viewer.goto(Target { page: 1, y: Some(400.0) }, false, now);
        let origin = s.viewer.top_position();
        let page = |s: &PdfPane| s.viewer.top_position().page;
        let preview = |s: &mut PdfPane, query: &str, hits: Vec<SearchHit>| {
            s.search_preview(query);
            let generation = search_generation(s);
            for p in 0..s.viewer.page_count() {
                s.search_hits(generation, p, if p == 2 { hits.clone() } else { vec![] }, now);
            }
            s.tick(later);
        };
        // Each query shows its first hit after where the preview began (low
        // on page 3: off screen from there).
        for cancel in ["cancel", "empty", "nothing found"] {
            preview(&mut s, "ab", vec![rect(700.0).into()]);
            assert_eq!(page(&s), 2, "at the hit");
            match cancel {
                "cancel" => {
                    s.search_cancel();
                    assert!(!s.search.is_active());
                }
                "empty" => {
                    s.search_preview("");
                    s.tick(later);
                    assert_eq!(s.viewer.top_position(), origin, "back when emptied");
                    s.search_cancel();
                }
                _ => {
                    preview(&mut s, "abz", vec![]);
                    assert!(s.message.is_none(), "no message while typing: {:?}", s.message);
                    assert_eq!(s.viewer.top_position(), origin, "back when nothing is found");
                    s.search_cancel();
                }
            }
            s.tick(later);
            assert_eq!(s.viewer.top_position(), origin, "back after {cancel}");
        }
        assert!(s.back.is_empty(), "nothing on the back history");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_preview_confirmed_keeps_its_hit_and_where_it_began() {
        let mut s = session();
        let now = Instant::now();
        let later = now + Duration::from_secs(10);
        s.viewer.goto(Target { page: 1, y: Some(400.0) }, false, now);
        let origin = s.viewer.top_position();
        s.search_preview("ab");
        let generation = search_generation(&mut s);
        for p in 0..s.viewer.page_count() {
            s.search_hits(
                generation,
                p,
                if p == 2 { vec![rect(100.0).into(), rect(300.0).into()] } else { vec![] },
                now,
            );
        }
        s.tick(later);
        s.search_for("ab");
        assert!(s.take_requests().is_empty(), "the same search goes on");
        assert_eq!(s.search.current, Some((2, 0)));
        assert_eq!(s.back.last().map(|b| b.0), Some(origin), "where the preview began, for Back");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn confirming_a_preview_before_the_results_arrive_still_selects_the_first_hit() {
        let mut s = session();
        let now = Instant::now();
        for n in 1..="needle".len() {
            s.search_preview(&"needle"[..n]);
        }
        // Typed quickly (or through a slow link): Enter comes before any hit.
        s.search_for("needle");
        let Some(Request::Search { generation, query, .. }) = s.take_requests().pop() else { panic!("a search") };
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        for p in 0..s.viewer.page_count() {
            let rects = pdf::search_page(&doc, p, s.info.bounds[p], &query).unwrap();
            s.search_hits(generation, p, rects, now);
        }
        assert_eq!(s.search.current, Some((0, 0)));
        assert!(s.search_hint().contains("1/4"), "{}", s.search_hint());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn search_for_searches_and_selects_the_first_hit() {
        let mut s = session();
        let now = Instant::now();
        let start = s.viewer.top_position();
        // Before any result, as from a script or `temzdf action`.
        s.search_for("needle");
        assert_eq!(s.back.last().map(|b| b.0), Some(start), "where it started, for Back");
        let Some(Request::Search { generation, query, .. }) = s.take_requests().pop() else { panic!("a search") };
        assert_eq!(query, "needle");
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        for p in 0..s.viewer.page_count() {
            let rects = pdf::search_page(&doc, p, s.info.bounds[p], &query).unwrap();
            s.search_hits(generation, p, rects, now);
        }
        assert_eq!(s.search.current, Some((0, 0)), "the first hit, once known");
        assert!(s.search_hint().contains("1/4"), "{}", s.search_hint());
        // An empty query clears it.
        s.search_for("");
        assert!(!s.search.is_active());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn selection_drag_at_the_edge_scrolls_by_itself() {
        let mut s = session();
        let a = char_pos(&mut s, "temzdf sample", 0);
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), (a.0, a.1));
        // Into the bottom edge zone, then hold still.
        let bottom = s.viewer.view.screen_h - 5.0;
        mouse(&mut s, MouseEventKind::Drag(MouseButton::Left), (a.0, bottom));
        assert!(s.is_animating(), "auto-scroll started");
        let before = s.viewer.view.scroll_y;
        let head_before = s.selection.unwrap().head;
        let t0 = Instant::now();
        for i in 1..=30 {
            s.tick(t0 + std::time::Duration::from_millis(16 * i));
        }
        assert!(s.viewer.view.scroll_y > before + 100.0, "scrolled {}", s.viewer.view.scroll_y - before);
        assert!(s.selection.unwrap().head > head_before, "selection grew with the scroll");
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), (a.0, bottom));
        assert!(!s.is_animating());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn drag_in_margin_pans() {
        let mut s = session();
        let before = s.viewer.view.scroll_y;
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), (20.0, 400.0));
        mouse(&mut s, MouseEventKind::Drag(MouseButton::Left), (20.0, 300.0));
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), (20.0, 300.0));
        assert_eq!(s.viewer.view.scroll_y, before + 100.0);
        assert!(s.take_requests().is_empty());
    }

    /// Rest the pointer on the first internal link from a later page back to
    /// page 1 (scrolled to `height` as a fraction of the screen) until its preview
    /// opens. Returns where the pointer is.
    fn open_back_link_preview(s: &mut PdfPane, height: f32) -> (f32, f32) {
        let (page, rect) = (1..s.viewer.page_count())
            .find_map(|p| {
                let doc = s.viewer.doc.borrow();
                let l =
                    doc.links(p)?.iter().find(|l| matches!(l.target, LinkTarget::Internal(Target { page: 0, .. })))?;
                Some((p, l.rect))
            })
            .expect("a link back to page 1");
        let b = s.viewer.layout.pages[page];
        let scale = s.viewer.view.scale;
        let y = ((b.y + rect.y0) * scale - s.viewer.view.screen_h * height).max(0.0);
        s.viewer.jump_to(s.viewer.view.scroll_x, y);
        let at = s.viewer.page_to_screen(page, (rect.x0 + rect.x1) / 2.0, (rect.y0 + rect.y1) / 2.0);
        mouse(s, MouseEventKind::Move, at);
        assert!(s.preview.is_none(), "not before the delay");
        let due = s.next_deadline().expect("a pending preview");
        assert!(s.tick(due + Duration::from_millis(1)));
        assert!(s.preview.is_some());
        at
    }

    /// Screen position of a page-space point in the open preview.
    fn in_preview(s: &PdfPane, page: usize, x: f32, y: f32) -> (f32, f32) {
        let p = s.preview.as_ref().unwrap().peek;
        let b = s.viewer.layout.pages[page];
        let scale = s.viewer.view.scale;
        (p.rect.x as f32 + (b.x + x) * scale - p.scroll_x, p.rect.y as f32 + (b.y + y) * scale - p.scroll_y)
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn resting_on_a_link_previews_its_target_with_clickable_urls() {
        let mut s = session();
        open_back_link_preview(&mut s, 0.33);
        let mut c = comp();
        let (frame, needs) = s.frame(&mut c);
        let layers = frame.layers;
        assert!(layers.iter().any(|l| l.z == Z_PREVIEW), "the border");
        assert!(layers.iter().any(|l| l.z == Z_PREVIEW + 1), "the window");
        assert!(matches!(&needs[0], Need::Render(j) if j.key.page == 0), "the preview's tiles first");

        let url = s
            .viewer
            .doc
            .borrow()
            .links(0)
            .unwrap()
            .iter()
            .find(|l| l.target == LinkTarget::External("https://example.com/".into()))
            .expect("the URL on page 1")
            .rect;
        let r = s.preview.as_ref().unwrap().peek.rect;
        let mut at = in_preview(&s, 0, (url.x0 + url.x1) / 2.0, (url.y0 + url.y1) / 2.0);
        for _ in 0..20 {
            if r.contains(at.0 as i32, at.1 as i32) {
                break;
            }
            mouse(&mut s, MouseEventKind::Scroll(ScrollDirection::Down), (r.x as f32 + 5.0, r.y as f32 + 5.0));
            at = in_preview(&s, 0, (url.x0 + url.x1) / 2.0, (url.y0 + url.y1) / 2.0);
        }
        mouse(&mut s, MouseEventKind::Move, at);
        assert_eq!(s.pointer(), Pointer::Link);
        assert_eq!(s.hover_uri.as_deref(), Some("https://example.com/"), "shown in the status bar");
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), at);
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), at);
        assert_eq!(s.take_requests(), vec![Request::OpenUri("https://example.com/".into())]);
        assert!(s.preview.is_some(), "stays open");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn previews_go_below_the_link_or_above_it_near_the_bottom() {
        let mut s = session();
        let (_, y) = open_back_link_preview(&mut s, 0.33);
        assert!(s.preview.as_ref().unwrap().peek.rect.y as f32 > y);
        let mut s = session();
        let (_, y) = open_back_link_preview(&mut s, 0.9);
        let r = s.preview.as_ref().unwrap().peek.rect;
        assert!((r.bottom() as f32) < y, "{r:?} above {y}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn the_wheel_over_a_preview_scrolls_it_not_the_page() {
        let mut s = session();
        open_back_link_preview(&mut s, 0.33);
        let page_y = s.viewer.view.scroll_y;
        let peek = s.preview.as_ref().unwrap().peek;
        let centre = (peek.rect.x as f32 + peek.rect.w as f32 / 2.0, peek.rect.y as f32 + peek.rect.h as f32 / 2.0);
        assert!(mouse(&mut s, MouseEventKind::Scroll(ScrollDirection::Down), centre));
        assert!(s.preview.as_ref().unwrap().peek.scroll_y > peek.scroll_y);
        assert_eq!(s.viewer.view.scroll_y, page_y);
        assert!(!s.viewer.is_animating());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn clicking_a_preview_jumps_there_and_keys_close_it() {
        let mut s = session();
        open_back_link_preview(&mut s, 0.33);
        let r = s.preview.as_ref().unwrap().peek.rect;
        let blank = (r.x as f32 + 2.0, r.y as f32 + 2.0);
        mouse(&mut s, MouseEventKind::Press(MouseButton::Left), blank);
        mouse(&mut s, MouseEventKind::Release(MouseButton::Left), blank);
        assert!(s.preview.is_none());
        s.tick(Instant::now() + Duration::from_secs(5));
        assert_eq!(s.viewer.top_position().page, 0);
        assert_eq!(s.back.len(), 1, "back returns to the link");

        let mut s = session();
        open_back_link_preview(&mut s, 0.33);
        let esc = KeyEvent::new(KeyCode::Escape, Modifiers::NONE);
        assert_eq!(s.key_first(&esc, Instant::now(), &mut false), Some(Action::Redraw), "closes, does not quit");
        assert!(s.preview.is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn previews_wait_for_the_pointer_and_close_after_it_leaves() {
        let mut s = session();
        let at = open_back_link_preview(&mut s, 0.33);
        // Away from both the link and the preview: closes after a grace period.
        mouse(&mut s, MouseEventKind::Move, (at.0, 2.0));
        let now = Instant::now();
        s.tick(now + Duration::from_millis(50));
        assert!(s.preview.is_some(), "time to reach the preview");
        s.tick(now + PREVIEW_GRACE + Duration::from_millis(50));
        assert!(s.preview.is_none());

        // Passing over the link does not open it.
        mouse(&mut s, MouseEventKind::Move, at);
        mouse(&mut s, MouseEventKind::Move, (at.0, 2.0));
        assert!(s.next_deadline().is_none());
        s.tick(Instant::now() + Duration::from_secs(1));
        assert!(s.preview.is_none());

        // Turned off in the config.
        s.preview_delay = None;
        mouse(&mut s, MouseEventKind::Move, at);
        assert!(s.next_deadline().is_none());
    }

    /// Do a pane's rendering work inline until its frame needs nothing more.
    fn settle(s: &mut PdfPane, images: &mut Images) {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        loop {
            let (_, needs) = s.frame(images);
            if needs.is_empty() {
                return;
            }
            for need in needs {
                match need {
                    Need::LoadPage(p) => s.viewer.page_loaded(0, p, pdf::display_list(&doc, p).unwrap()),
                    Need::Render(job) => {
                        let pixels = pdf::render(&job.list, job.bounds, job.scale, job.area).unwrap();
                        let r =
                            crate::doc_cache::Rendered { key: job.key, width: job.area.w, height: job.area.h, pixels };
                        s.viewer.rendered(images, r);
                    }
                    Need::Queued(_) => {}
                }
            }
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn panes_on_one_document_share_its_tiles_and_links() {
        let mut a = session();
        let mut images = comp();
        settle(&mut a, &mut images);
        let shown = images.len();
        let mut b = PdfPane::with_document("sample.pdf".into(), a.info.clone(), a.viewer.doc.clone(), a.geometry());
        let (frame, needs) = b.frame(&mut images);
        assert!(needs.is_empty(), "the second view needs no new tiles");
        assert!(frame.layers.len() > 1);
        // Only its own UI images (status bar) were added.
        assert!(images.len() <= shown + 2, "{} vs {shown}", images.len());
        let link = a.viewer.doc.borrow().links(0).unwrap()[0].clone();
        let (x, y) = ((link.rect.x0 + link.rect.x1) / 2.0, (link.rect.y0 + link.rect.y1) / 2.0);
        assert_eq!(b.link_on_page(0, x, y), Some(link), "links loaded once serve both");
    }
}
