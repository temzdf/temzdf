//! Viewer state independent of threads and the terminal: layout, view, scroll
//! animation and the tile cache. Each frame it produces the layers to show and
//! the work still needed (display lists to load, tiles to rasterise); the caller
//! performs that work (on threads interactively, inline in headless mode) and
//! feeds results back.

use std::cell::RefMut;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use mupdf::DisplayList;
use temzdf_scene::tiles::{self, Schedule};
use temzdf_scene::{ImageKey, Images, Layer};
use termpix_core::geom::Rect;
use termpix_core::raster::{RgbaImage, RgbaRef, blit};
use termpix_core::viewport::Viewport;

use crate::doc_cache::{BACKGROUND_KEYS, DocCache, LAYER_BACKGROUND, dequantize, quantize};
pub use crate::doc_cache::{LAYER_KEYS_END, Need, RenderJob, Rendered, TILE, TileKey, TileKind};
use crate::document::{Document, SharedDocument};
use crate::layout::{Layout, View};
use crate::pdf::{PageBounds, PixelRect, Target};

/// Thumbnail width in pixels, shown scaled while sharp tiles are missing (and
/// no tiles of an earlier scale cover them).
const THUMB_WIDTH: f32 = 320.0;
/// A thumbnail's longest side at most: very narrow, very tall pages would
/// otherwise make one of gigabytes.
const THUMB_MAX: f32 = 2048.0;

/// The scale of a page's thumbnail.
fn thumb_scale(bounds: PageBounds) -> f32 {
    (THUMB_WIDTH / bounds.width().max(1.0)).min(THUMB_MAX / bounds.height().max(1.0))
}
/// Points kept above a jump target, so the context above it stays visible.
pub const TARGET_MARGIN: f32 = 4.0 * crate::layout::GAP_PT;
pub const MIN_SCALE: f32 = 0.1;

/// A view's position and zoom, independent of the pane's size.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewState {
    /// The page and page-space y at the top of the screen.
    pub top: Target,
    /// Doc-space x (points) at the left edge.
    pub left: f32,
    /// The zoom relative to fitting the width; `None` fits the width.
    pub zoom: Option<f32>,
    /// The zoom itself (pixels per point) when the state was taken.
    pub scale: f32,
}
pub const MAX_SCALE: f32 = 8.0;

// Everything we draw sits below text (and below cells with a background colour),
// so UI drawn in terminal cells would cover it.
const Z_BACKGROUND: i32 = -1_073_741_900;
const Z_THUMB: i32 = -1_073_741_890;
/// Tiles of an earlier scale, scaled, while tiles at the current scale render.
const Z_STAND_IN: i32 = -1_073_741_885;
const Z_TILE: i32 = -1_073_741_880;
const BACKGROUND: [u8; 4] = [0x3a, 0x3a, 0x3a, 0xff];
/// Layers of the [`Peek`] window: a tile shown there and in the page view
/// needs a second layer key. Its background takes the first
/// `BACKGROUND_KEYS`, its tiles the ones after.
const LAYER_PEEK: u32 = 0xf800_0000;

/// A second window onto the document, drawn from the same tiles at the same
/// scale (link previews). `rect` (screen pixels) shows the document from
/// doc-space pixels `(scroll_x, scroll_y)` at its top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Peek {
    pub rect: Rect,
    pub scroll_x: f32,
    pub scroll_y: f32,
    /// The background goes at `z`, tiles at `z + 1`.
    pub z: i32,
}

/// Cover `area` with the background image (`TILE` square) placed unscaled
/// in a grid from its top-left corner, the pieces along the right and bottom
/// edges cut to fit; their layer keys go from `key` (at most
/// `BACKGROUND_KEYS`, which cover any screen there is).
fn background_grid(image: ImageKey, area: Rect, key: u32, z: i32, layers: &mut Vec<Layer>) {
    let mut n = 0;
    for y in (0..area.h).step_by(TILE as usize) {
        for x in (0..area.w).step_by(TILE as usize) {
            if n == BACKGROUND_KEYS {
                return;
            }
            let (w, h) = (TILE.min(area.w - x), TILE.min(area.h - y));
            let dst = Rect::new(area.x + x as i32, area.y + y as i32, w, h);
            layers.push(Layer { key: key + n, image, src: Rect::new(0, 0, w, h), dst, z });
            n += 1;
        }
    }
}

pub struct Viewer {
    /// Tells views of one document apart (see `TileCache::begin_frame`).
    id: u64,
    /// Display lists and tiles (shareable between views of one document).
    pub doc: SharedDocument,
    pub layout: Layout,
    pub view: View,
    /// The scrolling (its sizes follow `view` and `layout`).
    pub viewport: Viewport,
    /// Frames built so far (stand-ins not shown in the latest one are dropped).
    frame_no: u64,
    /// The background: one `TILE`-sized square of `BACKGROUND`, made once and
    /// placed unscaled in a grid over the page area (see
    /// [`background_grid`]). Not a scaled 1x1 image: terminals filter scaled
    /// images against a transparent border (kitty darkens half a source
    /// pixel along each edge, i.e. half the screen). Nor one the size of the
    /// page area: 14.7 MB at 2560x1440, in the session and again in the
    /// terminal, made and sent again at every step of a resize.
    background: Option<ImageKey>,
    /// Left edge of the page area on screen (pixels), e.g. right of a sidebar.
    origin_x: i32,
    /// Keep the zoom at fit-width when the page area changes.
    fit_mode: bool,
    /// See [`Viewer::is_complete`].
    complete: bool,
    /// How pages are covered right after a zoom (see [`StandIn`]).
    pub stand_in_mode: StandIn,
    /// `StandIn::Composed` images by page.
    composed: HashMap<usize, Composed>,
    /// Shown above the page view while set; its tiles are rendered first.
    pub peek: Option<Peek>,
}

/// What covers a page while its tiles at the current scale render (just after
/// a zoom), on top of the page thumbnail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StandIn {
    /// Only the thumbnail.
    Thumbnail,
    /// The tiles of the previous scale, as scaled layers. Exact where the
    /// compositor scales (Composited backends); the Layered backend rounds
    /// scaled placements to whole cells, which misplaces them by up to half a cell.
    ScaledTiles,
    /// One image per page composed from the previous scale's tiles. Costs an
    /// upload per zoom step, so only for fast transports (shm, files).
    Composed,
}

impl StandIn {
    /// The best stand-in for a frontend.
    pub fn for_hints(hints: temzdf_scene::Hints) -> Self {
        match (hints.exact_scaling, hints.fast_uploads) {
            (true, _) => Self::ScaledTiles,
            (false, true) => Self::Composed,
            (false, false) => Self::Thumbnail,
        }
    }
}

struct Composed {
    /// Current scale, old scale, screen rect.
    id: (u32, u32, Rect),
    image: ImageKey,
    layer: u32,
    used: u64,
}

impl Viewer {
    /// `width` x `height` is the pixel size of the page area (the screen minus UI bars).
    pub fn new(bounds: Vec<PageBounds>, width: u32, height: u32) -> Self {
        Self::with_document(Document::shared(bounds), width, height)
    }

    /// A view of a document that other views may show too.
    pub fn with_document(doc: SharedDocument, width: u32, height: u32) -> Self {
        let bounds = doc.borrow().cache.bounds.clone();
        let layout = Layout::new(&bounds.iter().map(|b| (b.width(), b.height())).collect::<Vec<_>>());
        let screen_w = width as f32;
        let view = View {
            scale: View::fit_width_scale(&layout, screen_w).clamp(MIN_SCALE, MAX_SCALE),
            scroll_x: 0.0,
            scroll_y: 0.0,
            screen_w,
            screen_h: height as f32,
        };
        static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let mut v = Self {
            id: IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            doc,
            layout,
            view,
            viewport: Viewport::default(),
            frame_no: 0,
            background: None,
            origin_x: 0,
            fit_mode: true,
            complete: false,
            stand_in_mode: StandIn::Thumbnail,
            composed: HashMap::new(),
            peek: None,
        };
        v.update_scroll_bounds();
        v
    }

    /// The view is closed: drop its own images (background, stand-ins).
    pub fn release(&mut self, images: &mut Images) {
        if let Some(id) = self.background.take() {
            images.remove(id);
        }
        for (_, c) in self.composed.drain() {
            images.remove(c.image);
        }
    }

    /// The shared tile cache, borrowed for one call.
    fn cache(&self) -> RefMut<'_, DocCache> {
        RefMut::map(self.doc.borrow_mut(), |d| &mut d.cache)
    }

    pub fn page_count(&self) -> usize {
        self.cache().page_count()
    }

    /// The page at the vertical centre of the screen.
    pub fn current_page(&self) -> usize {
        let (_, y) = self.view.screen_to_doc(&self.layout, 0.0, self.view.screen_h / 2.0);
        self.layout.page_at(y)
    }

    pub fn is_animating(&self) -> bool {
        self.viewport.is_animating()
    }

    /// Advance scroll animations. Returns true if the view moved.
    pub fn tick(&mut self, now: Instant) -> bool {
        let moved = self.viewport.tick(now);
        self.sync_view();
        moved
    }

    pub(crate) fn sync_view(&mut self) {
        self.view.scroll_x = self.viewport.x.offset() as f32;
        self.view.scroll_y = self.viewport.y.offset() as f32;
    }

    /// After `view` was changed directly (zoom, resize, new layout): update the
    /// scroll limits and move the scrollers to the view's position (clamped),
    /// ending any animation. The view is the source of truth here; reading the
    /// scrollers back instead would undo the change (zooming then anchored at
    /// the top-left corner instead of the pointer).
    fn update_scroll_bounds(&mut self) {
        let (x, y) = (self.view.scroll_x, self.view.scroll_y);
        let v = self.view;
        self.viewport.set_sizes(
            (f64::from(v.screen_w), f64::from(v.screen_h)),
            (f64::from(self.layout.width * v.scale), f64::from(self.layout.height * v.scale)),
        );
        self.jump_to(x, y);
    }

    /// Jump (no animation) so the view's top-left is at the given doc-space pixels.
    pub fn jump_to(&mut self, scroll_x: f32, scroll_y: f32) {
        self.viewport.jump_to(f64::from(scroll_x), f64::from(scroll_y));
        self.sync_view();
    }

    /// Scroll so the top of `page` (0-based) is at the top of the screen.
    pub fn goto_page(&mut self, page: usize, animate: bool, now: Instant) {
        self.goto(Target { page, y: None }, animate, now);
    }

    /// Scroll to a target: the page top, or a position inside the page (placed a
    /// little below the top of the screen so the context above stays visible).
    pub fn goto(&mut self, target: Target, animate: bool, now: Instant) {
        if self.layout.pages.is_empty() {
            return;
        }
        let px = (self.target_top(target) * self.view.scale) as f64;
        if animate {
            self.viewport.y.scroll_by(px - self.viewport.y.target(), now);
        } else {
            self.viewport.y.jump_to(px);
            self.sync_view();
        }
    }

    /// The doc-space y (points) that [`Viewer::goto`] puts at the top of the
    /// screen for `target` (unclamped). The document must have pages.
    pub fn target_top(&self, target: Target) -> f32 {
        let b = self.layout.pages[target.page.min(self.page_count() - 1)];
        match target.y {
            Some(y) => b.y + y.clamp(0.0, b.h) - TARGET_MARGIN,
            None => b.y - crate::layout::GAP_PT,
        }
    }

    /// Screen pixel of a page-space point (points from the page's top-left).
    pub fn page_to_screen(&self, page: usize, x: f32, y: f32) -> (f32, f32) {
        let b = self.layout.pages[page];
        let (sx, sy) = self.view.doc_to_screen(&self.layout, b.x + x, b.y + y);
        (sx + self.origin_x as f32, sy)
    }

    /// The page under a screen pixel, and the page-space point there.
    pub fn screen_to_page(&self, sx: f32, sy: f32) -> Option<(usize, f32, f32)> {
        let (dx, dy) = self.view.screen_to_doc(&self.layout, sx - self.origin_x as f32, sy);
        let page = self.layout.page_at(dy);
        let b = self.layout.pages.get(page)?;
        let (x, y) = (dx - b.x, dy - b.y);
        (x >= 0.0 && y >= 0.0 && x <= b.w && y <= b.h).then_some((page, x, y))
    }

    /// Like [`Viewer::screen_to_page`], but points off any page map to the
    /// nearest page, clamped into it (for dragging selections past edges).
    pub fn screen_to_page_clamped(&self, sx: f32, sy: f32) -> (usize, f32, f32) {
        let (dx, dy) = self.view.screen_to_doc(&self.layout, sx - self.origin_x as f32, sy);
        let page = self.layout.page_at(dy);
        let b = self.layout.pages[page];
        (page, (dx - b.x).clamp(0.0, b.w), (dy - b.y).clamp(0.0, b.h))
    }

    pub fn display_list(&self, page: usize) -> Option<Arc<DisplayList>> {
        self.cache().display_list(page)
    }

    /// Pages intersecting the page area.
    pub fn visible_pages(&self) -> std::ops::Range<usize> {
        let top = self.view.scroll_y / self.view.scale;
        self.layout.pages_in(top, top + self.view.screen_h / self.view.scale)
    }

    /// The page and page-space y at the top of the screen.
    pub fn top_position(&self) -> Target {
        let (_, y) = self.view.screen_to_doc(&self.layout, 0.0, 0.0);
        let page = self.layout.page_at(y);
        let b = self.layout.pages[page];
        Target { page, y: Some((y - b.y).clamp(0.0, b.h)) }
    }

    /// The page and page-space y at the top of the screen once the
    /// scrolling under way ends (where it is when nothing scrolls).
    pub fn rest_top_position(&self) -> Target {
        let y = self.rest_top();
        let page = self.layout.page_at(y);
        let b = self.layout.pages[page];
        Target { page, y: Some((y - b.y).clamp(0.0, b.h)) }
    }

    /// Whether page-space `y` of `page` is on screen once the scrolling
    /// under way ends.
    pub fn in_sight_at_rest(&self, page: usize, y: f32) -> bool {
        let Some(b) = self.layout.pages.get(page) else { return false };
        let top = self.rest_top();
        (top..top + self.view.screen_h / self.view.scale).contains(&(b.y + y))
    }

    /// The doc-space y at the top of the screen once the scrolling ends.
    fn rest_top(&self) -> f32 {
        self.viewport.y.target() as f32 / self.view.scale
    }

    /// Where the view is, to show the document the same way in another pane
    /// later (see [`Viewer::restore`]).
    pub fn view_state(&self) -> ViewState {
        let fit = View::fit_width_scale(&self.layout, self.view.screen_w);
        ViewState {
            top: self.top_position(),
            left: self.view.scroll_x / self.view.scale,
            zoom: (!self.fit_mode).then_some(self.view.scale / fit),
            scale: self.view.scale,
        }
    }

    /// Show `state` (in a pane of perhaps another size): the same zoom relative
    /// to the width, the same point at the top.
    pub fn restore(&mut self, state: &ViewState) {
        if self.layout.pages.is_empty() {
            return;
        }
        match state.zoom {
            None => self.fit_width(),
            Some(z) => self.set_scale(z * View::fit_width_scale(&self.layout, self.view.screen_w), (0.0, 0.0)),
        }
        self.show_place(state);
    }

    /// Show `state` at the same zoom itself, not relative to the width (a
    /// split beside the pane it came from); fit-width mode fits this width.
    pub fn restore_same_scale(&mut self, state: &ViewState) {
        if self.layout.pages.is_empty() {
            return;
        }
        match state.zoom {
            None => self.fit_width(),
            Some(_) => self.set_scale(state.scale, (0.0, 0.0)),
        }
        self.show_place(state);
    }

    /// Put `state`'s point at the top left.
    fn show_place(&mut self, state: &ViewState) {
        let b = self.layout.pages[state.top.page.min(self.page_count() - 1)];
        let y = b.y + state.top.y.unwrap_or(0.0);
        self.jump_to(state.left * self.view.scale, y * self.view.scale);
    }

    /// Multiply the zoom by `factor`, keeping the screen point `anchor` fixed.
    pub fn zoom(&mut self, factor: f32, anchor: (f32, f32)) {
        self.set_scale(self.view.scale * factor, anchor);
    }

    /// Set an explicit zoom; this leaves fit-width mode.
    pub fn set_scale(&mut self, scale: f32, anchor: (f32, f32)) {
        self.fit_mode = false;
        self.apply_scale(scale, anchor);
    }

    fn apply_scale(&mut self, scale: f32, anchor: (f32, f32)) {
        // Settle any animation first so the anchor maths uses the displayed position.
        self.jump_to(self.view.scroll_x, self.view.scroll_y);
        self.view.zoom_at(&self.layout, scale.clamp(MIN_SCALE, MAX_SCALE), anchor.0, anchor.1);
        self.update_scroll_bounds();
    }

    /// Zoom so the widest page fills the page area, and keep doing so when the
    /// area changes size, until the zoom is set explicitly.
    pub fn fit_width(&mut self) {
        self.fit_mode = true;
        let scale = View::fit_width_scale(&self.layout, self.view.screen_w);
        self.apply_scale(scale, (self.view.screen_w / 2.0, 0.0));
    }

    /// Place the page area at `x` with the given size (see [`Viewer::resize`]).
    pub fn set_area(&mut self, x: i32, width: u32, height: u32) {
        self.origin_x = x;
        self.resize(width, height);
    }

    pub fn origin_x(&self) -> i32 {
        self.origin_x
    }

    /// The page area was resized: keep the doc point at the top-left in place
    /// (and re-fit the width in fit-width mode). A scroll on its way (a page
    /// jump, a forward search) ends where it was going first: settling the
    /// new size ends animations, and it would have stopped where it was.
    pub fn resize(&mut self, width: u32, height: u32) {
        self.jump_to(self.viewport.x.target() as f32, self.viewport.y.target() as f32);
        let (dx, dy) = self.view.screen_to_doc(&self.layout, 0.0, 0.0);
        self.view.screen_w = width as f32;
        self.view.screen_h = height as f32;
        let (sx, sy) = self.view.doc_to_screen(&self.layout, dx, dy);
        self.view.scroll_x += sx;
        self.view.scroll_y += sy;
        self.view.clamp(&self.layout);
        self.update_scroll_bounds();
        if self.fit_mode {
            let scale = View::fit_width_scale(&self.layout, self.view.screen_w);
            self.apply_scale(scale, (0.0, 0.0));
        }
    }

    /// Generation of the document being shown (see [`TileKey::generation`]).
    pub fn generation(&self) -> u32 {
        self.cache().generation()
    }

    /// A display list arrived, for a document only this view shows (see
    /// [`DocCache::page_loaded`]; with several views, `DocumentHost` collects
    /// every view's [`Viewer::retention`]).
    pub fn page_loaded(&mut self, generation: u32, page: usize, list: Arc<DisplayList>) {
        let (current, in_use) = self.retention();
        self.cache().page_loaded(generation, page, list, &[current], &[in_use]);
    }

    /// The page being read, and the pages this view needs whatever their
    /// distance from it (those in the peek window).
    pub fn retention(&self) -> (usize, std::ops::Range<usize>) {
        (self.current_page(), self.peek.map_or(0..0, |p| self.peek_pages(&p)))
    }

    /// A page failed to load: not asked for again until the document
    /// changes.
    pub fn page_failed(&mut self, generation: u32, page: usize) {
        self.cache().page_failed(generation, page);
    }

    /// The document was replaced by a new version (after the file changed, see
    /// [`Document::replace`]): lay out the new pages keeping the reading
    /// position: the page at the top of the screen and the position within it
    /// as a fraction of the page height, so small layout changes still land in
    /// the right place. If the page count shrank, the last page is used with
    /// the same fraction. Zoom, fit-width mode and horizontal scroll stay.
    pub fn document_replaced(&mut self, images: &mut Images, bounds: Vec<PageBounds>) {
        let top = self.top_position();
        let fraction = top.y.unwrap_or(0.0) / self.layout.pages[top.page].h.max(1.0);
        let scroll_x = self.view.scroll_x;

        self.layout = Layout::new(&bounds.iter().map(|b| (b.width(), b.height())).collect::<Vec<_>>());
        for (_, c) in self.composed.drain() {
            images.remove(c.image);
        }
        if bounds.is_empty() {
            return;
        }
        if self.fit_mode {
            self.view.scale = View::fit_width_scale(&self.layout, self.view.screen_w).clamp(MIN_SCALE, MAX_SCALE);
        }
        let page = top.page.min(self.page_count() - 1);
        let b = self.layout.pages[page];
        self.view.scroll_x = scroll_x;
        self.view.scroll_y = (b.y + fraction * b.h) * self.view.scale;
        self.view.clamp(&self.layout);
        self.update_scroll_bounds();
    }

    pub fn mark_requested(&mut self, need: &Need) {
        self.cache().mark_requested(need);
    }

    /// A render job was dropped before it ran.
    pub fn render_cancelled(&mut self, key: TileKey) {
        self.cache().tiles.cancelled(key);
    }

    pub fn rendered(&mut self, images: &mut Images, r: Rendered) {
        self.cache().rendered(images, r);
    }

    /// Build this frame's layers and the outstanding work, most urgent first.
    pub fn frame(&mut self, images: &mut Images) -> (Vec<Layer>, Vec<Need>) {
        self.frame_no += 1;
        let id = self.id;
        self.cache().tiles.begin_frame(id);
        self.sync_view();
        let view = self.view;
        let ox = self.origin_x;
        let screen = Rect::new(ox, 0, view.screen_w as u32, view.screen_h as u32);
        let mut layers = Vec::new();

        let bg = *self
            .background
            .get_or_insert_with(|| images.add(TILE, TILE, BACKGROUND.repeat(TILE as usize * TILE as usize)));
        background_grid(bg, screen, LAYER_BACKGROUND, Z_BACKGROUND, &mut layers);

        let top = view.scroll_y / view.scale;
        let bottom = (view.scroll_y + view.screen_h) / view.scale;
        let margin = view.screen_h / view.scale;
        let visible = self.layout.pages_in(top, bottom);
        let prefetch = self.layout.pages_in(top - margin, bottom + margin);

        let scale_q = quantize(view.scale);
        let scale = dequantize(scale_q);
        let mut work = Schedule::new();
        let centre = (view.screen_w / 2.0, view.screen_h / 2.0);

        let mut complete = true;
        for page in prefetch.clone() {
            let is_visible = visible.contains(&page);
            let Some(list) = self.cache().display_list(page) else {
                // (One that failed is not waited for, nor asked for again.)
                let failed = self.cache().page_has_failed(page);
                complete &= !is_visible || failed;
                if !self.cache().is_requested(page) && !failed {
                    work.push(is_visible, 0.0, Need::LoadPage(page));
                }
                continue;
            };
            let bounds = self.cache().bounds[page];
            let pb = self.layout.pages[page];
            let (sx, sy) = view.doc_to_screen(&self.layout, pb.x, pb.y);
            let (sx, sy) = (sx.round() as i32 + ox, sy.round() as i32);
            let (pw, ph) = bounds.pixel_size(scale);
            let page_rect = Rect::new(sx, sy, pw, ph);

            // Thumbnail first: it is cheap and covers the page while tiles render.
            let thumb_key = TileKey { generation: self.cache().generation(), page: page as u32, kind: TileKind::Thumb };
            let thumb_scale = thumb_scale(bounds);
            let thumb_cached = self.cache().tiles.touch(thumb_key);
            if thumb_cached.is_none() && !self.cache().tile_has_failed(thumb_key) {
                let need = if self.cache().tiles.is_in_flight(thumb_key) {
                    Need::Queued(thumb_key)
                } else {
                    let (tw, th) = bounds.pixel_size(thumb_scale);
                    let area = PixelRect { x: 0, y: 0, w: tw, h: th };
                    Need::Render(RenderJob { key: thumb_key, list: list.clone(), bounds, scale: thumb_scale, area })
                };
                work.push(is_visible, -1.0, need);
            }

            let mut missing_on_screen = false;
            // On the screen, and within a screen of it every way to paint ahead
            // (wide pages at a high zoom would otherwise fetch whole rows of tiles).
            for cell in tiles::grid((sx, sy), (pw, ph), (TILE, TILE), screen) {
                let (x, y, w, h) = cell.area;
                let (area, dst, on_screen) = (PixelRect { x, y, w, h }, cell.dst, cell.on_screen);
                let key = TileKey {
                    generation: self.cache().generation(),
                    page: page as u32,
                    kind: TileKind::Tile { scale_q, tx: cell.tx, ty: cell.ty },
                };
                let cached = self.cache().tiles.touch(key);
                match cached {
                    Some((image, layer)) => {
                        if on_screen {
                            layers.push(Layer {
                                key: layer,
                                image,
                                src: Rect::new(0, 0, area.w, area.h),
                                dst,
                                z: Z_TILE,
                            });
                        }
                    }
                    None if self.cache().tile_has_failed(key) => {}
                    None => {
                        missing_on_screen |= on_screen;
                        let cx = dst.x as f32 + dst.w as f32 / 2.0 - centre.0;
                        let cy = dst.y as f32 + dst.h as f32 / 2.0 - centre.1;
                        let need = if self.cache().tiles.is_in_flight(key) {
                            Need::Queued(key)
                        } else {
                            Need::Render(RenderJob { key, list: list.clone(), bounds, scale, area })
                        };
                        work.push(on_screen, cx.hypot(cy), need);
                    }
                }
            }
            complete &= !missing_on_screen;
            if missing_on_screen {
                self.stand_in(images, page, scale_q, (sx, sy), &screen, &mut layers);
            }
            if missing_on_screen && let Some((image, layer)) = thumb_cached {
                let (tw, th) = bounds.pixel_size(thumb_scale);
                layers.push(Layer { key: layer, image, src: Rect::new(0, 0, tw, th), dst: page_rect, z: Z_THUMB });
            }
        }
        self.complete = complete;

        // The peek window's work goes first, and only once.
        let mut peek_needs = Vec::new();
        if let Some(peek) = self.peek {
            self.peek_frame(&peek, bg, scale_q, &mut layers, &mut peek_needs);
            let dup = |n: &Need| {
                peek_needs.iter().any(|p| match (p, n) {
                    (Need::LoadPage(a), Need::LoadPage(b)) => a == b,
                    (Need::Render(a), Need::Render(b)) => a.key == b.key,
                    (Need::Queued(a), Need::Queued(b)) => a == b,
                    _ => false,
                })
            };
            work.retain(|n| !dup(n));
        }
        let needs = peek_needs.into_iter().chain(work.into_sorted()).collect();
        // Composed stand-ins not shown this frame are done with.
        let frame = self.frame_no;
        self.composed.retain(|_, c| {
            let keep = c.used == frame;
            if !keep {
                images.remove(c.image);
            }
            keep
        });
        self.cache().tiles.evict(images);
        (layers, needs)
    }

    /// Pages intersecting the peek window.
    fn peek_pages(&self, p: &Peek) -> std::ops::Range<usize> {
        let s = self.view.scale;
        self.layout.pages_in(p.scroll_y / s, (p.scroll_y + p.rect.h as f32) / s)
    }

    /// The page under a screen pixel inside the peek window, and the page-space point there.
    pub fn peek_to_page(&self, p: &Peek, sx: f32, sy: f32) -> Option<(usize, f32, f32)> {
        if !p.rect.contains(sx as i32, sy as i32) {
            return None;
        }
        let s = self.view.scale;
        let dx = (sx - p.rect.x as f32 + p.scroll_x) / s;
        let dy = (sy - p.rect.y as f32 + p.scroll_y) / s;
        let page = self.layout.page_at(dy);
        let b = self.layout.pages.get(page)?;
        let (x, y) = (dx - b.x, dy - b.y);
        (x >= 0.0 && y >= 0.0 && x <= b.w && y <= b.h).then_some((page, x, y))
    }

    /// Layers of the peek window: the background, then the visible parts of
    /// the tiles under it; missing tiles and display lists become needs.
    fn peek_frame(&mut self, p: &Peek, bg: ImageKey, scale_q: u32, layers: &mut Vec<Layer>, needs: &mut Vec<Need>) {
        let r = p.rect;
        background_grid(bg, r, LAYER_PEEK, p.z, layers);
        let scale = dequantize(scale_q);
        let mut key = LAYER_PEEK + BACKGROUND_KEYS;
        for page in self.peek_pages(p) {
            let Some(list) = self.cache().display_list(page) else {
                if !self.cache().is_requested(page) {
                    needs.push(Need::LoadPage(page));
                }
                continue;
            };
            let bounds = self.cache().bounds[page];
            let pb = self.layout.pages[page];
            let ox = r.x + (pb.x * scale - p.scroll_x).round() as i32;
            let oy = r.y + (pb.y * scale - p.scroll_y).round() as i32;
            let (pw, ph) = bounds.pixel_size(scale);
            // The range of tiles overlapping the window.
            let span = |from: i64, to: i64, size: u32| {
                let a = from.clamp(0, size as i64) as u32;
                let b = to.clamp(0, size as i64) as u32;
                a / TILE..b.div_ceil(TILE)
            };
            for ty in span(r.y as i64 - oy as i64, r.bottom() - oy as i64, ph) {
                for tx in span(r.x as i64 - ox as i64, r.right() - ox as i64, pw) {
                    let area = PixelRect {
                        x: tx * TILE,
                        y: ty * TILE,
                        w: TILE.min(pw - tx * TILE),
                        h: TILE.min(ph - ty * TILE),
                    };
                    let dst = Rect::new(ox + area.x as i32, oy + area.y as i32, area.w, area.h);
                    let Some(vis) = dst.intersect(&r) else { continue };
                    let tile = TileKey {
                        generation: self.cache().generation(),
                        page: page as u32,
                        kind: TileKind::Tile { scale_q, tx, ty },
                    };
                    let cached = self.cache().tiles.touch(tile);
                    match cached {
                        Some((image, _)) => {
                            let src = Rect::new(vis.x - dst.x, vis.y - dst.y, vis.w, vis.h);
                            layers.push(Layer { key, image, src, dst: vis, z: p.z + 1 });
                            key += 1;
                        }
                        None if self.cache().tiles.is_in_flight(tile) => needs.push(Need::Queued(tile)),
                        None => {
                            needs.push(Need::Render(RenderJob { key: tile, list: list.clone(), bounds, scale, area }));
                        }
                    }
                }
            }
        }
    }

    /// Whether the last frame showed every visible page at full resolution
    /// (no missing tiles, no placeholder thumbnails).
    pub fn is_complete(&self) -> bool {
        self.complete
    }

    /// While tiles at the current scale are missing (just after a zoom), show
    /// the page's tiles from the scale it was last shown at, scaled to the
    /// current one: much sharper than the thumbnail. Current tiles cover them as
    /// they arrive. `origin` is the page's top-left on screen.
    fn stand_in(
        &mut self,
        images: &mut Images,
        page: usize,
        scale_q: u32,
        origin: (i32, i32),
        screen: &Rect,
        layers: &mut Vec<Layer>,
    ) {
        let generation = self.cache().generation();
        // The other scale used most recently for this page.
        let Some(old_q) = self.cache().latest_other_scale(page, scale_q) else { return };
        let bounds = self.cache().bounds[page];
        let (opw, oph) = bounds.pixel_size(dequantize(old_q));
        let f = dequantize(scale_q) as f64 / dequantize(old_q) as f64;
        let at = |v: u32| (v as f64 * f).round() as i32;
        // Old tiles on screen: (image, source size, destination).
        let mut parts = Vec::new();
        for ty in 0..oph.div_ceil(TILE) {
            for tx in 0..opw.div_ceil(TILE) {
                let (x0, y0) = (tx * TILE, ty * TILE);
                let (x1, y1) = ((x0 + TILE).min(opw), (y0 + TILE).min(oph));
                let dst = Rect::new(
                    origin.0 + at(x0),
                    origin.1 + at(y0),
                    (at(x1) - at(x0)).max(1) as u32,
                    (at(y1) - at(y0)).max(1) as u32,
                );
                if dst.intersect(screen).is_none() {
                    continue;
                }
                let key = TileKey { generation, page: page as u32, kind: TileKind::Tile { scale_q: old_q, tx, ty } };
                let cached = self.cache().tiles.touch(key);
                if let Some((image, layer)) = cached {
                    parts.push((image, layer, Rect::new(0, 0, x1 - x0, y1 - y0), dst));
                }
            }
        }
        if parts.is_empty() {
            return;
        }
        match self.stand_in_mode {
            StandIn::Thumbnail => {}
            StandIn::ScaledTiles => {
                for (image, layer, src, dst) in parts {
                    layers.push(Layer { key: layer, image, src, dst, z: Z_STAND_IN });
                }
            }
            StandIn::Composed => {
                // One unscaled image of the page's visible part, composed here:
                // terminals scaling images themselves (Layered) snap to cells.
                let page_rect = Rect::new(origin.0, origin.1, at(opw).max(1) as u32, at(oph).max(1) as u32);
                let Some(vis) = page_rect.intersect(screen) else { return };
                let id = (scale_q, old_q, vis);
                let frame = self.frame_no;
                if let Some(c) = self.composed.get_mut(&page)
                    && c.id == id
                {
                    c.used = frame;
                    layers.push(Layer {
                        key: c.layer,
                        image: c.image,
                        src: Rect::new(0, 0, vis.w, vis.h),
                        dst: vis,
                        z: Z_STAND_IN,
                    });
                    return;
                }
                let mut img = RgbaImage::new(vis.w, vis.h, [0, 0, 0, 0]);
                for (image, _, src, dst) in &parts {
                    if let Some(px) = images.get(*image) {
                        let px = RgbaRef { width: px.width, height: px.height, data: &px.pixels };
                        let at = Rect::new(dst.x - vis.x, dst.y - vis.y, dst.w, dst.h);
                        blit(&mut img, at, px, *src);
                    }
                }
                let image = images.add(vis.w, vis.h, img.data);
                let layer = self.cache().tiles.alloc_layer();
                if let Some(old) = self.composed.insert(page, Composed { id, image, layer, used: frame }) {
                    images.remove(old.image);
                }
                layers.push(Layer { key: layer, image, src: Rect::new(0, 0, vis.w, vis.h), dst: vis, z: Z_STAND_IN });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thumbnails_stay_small_for_any_page_shape() {
        let a4 = PageBounds { x0: 0.0, y0: 0.0, x1: 595.0, y1: 842.0 };
        assert!((320..=321).contains(&a4.pixel_size(thumb_scale(a4)).0), "as wide as before");
        let ribbon = PageBounds { x0: 0.0, y0: 0.0, x1: 10.0, y1: 14_400.0 };
        let (w, h) = ribbon.pixel_size(thumb_scale(ribbon));
        assert!(w <= 320 && h <= 2048, "{w}x{h}");
    }
    use crate::pdf;
    use termpix_core::geom::{CellSize, Geometry};
    // The mock terminal.
    use {
        temzdf_tty::Presenter,
        termpix::compositor::{Backend, Compositor},
        termpix::graphics::Medium,
        termpix::mock::MockTerminal,
    };

    const GEOMETRY: Geometry = Geometry { cols: 90, rows: 30, cell: CellSize { width: 10, height: 20 } };

    /// Do the viewer's work inline until it needs nothing more.
    fn settle(v: &mut Viewer, images: &mut Images, doc: &pdf::Doc) {
        loop {
            let (_, needs) = v.frame(images);
            if needs.is_empty() {
                return;
            }
            for need in needs {
                match need {
                    Need::LoadPage(p) => v.page_loaded(v.generation(), p, pdf::display_list(doc, p).unwrap()),
                    Need::Render(job) => {
                        let pixels = pdf::render(&job.list, job.bounds, job.scale, job.area).unwrap();
                        v.rendered(images, Rendered { key: job.key, width: job.area.w, height: job.area.h, pixels });
                    }
                    Need::Queued(_) => {}
                }
            }
        }
    }

    /// `layers` cover `area` exactly (no gaps, no overlaps), each its image
    /// from the top-left corner, unscaled.
    fn assert_cover(layers: &[Layer], area: Rect) {
        let mut covered = 0u64;
        for (i, a) in layers.iter().enumerate() {
            assert_eq!((a.src.x, a.src.y, a.src.w, a.src.h), (0, 0, a.dst.w, a.dst.h), "unscaled: {a:?}");
            assert_eq!(a.dst.intersect(&area), Some(a.dst), "inside {area:?}: {a:?}");
            for b in &layers[i + 1..] {
                assert!(a.dst.intersect(&b.dst).is_none(), "overlap: {a:?} {b:?}");
            }
            covered += a.dst.w as u64 * a.dst.h as u64;
        }
        assert_eq!(covered, area.w as u64 * area.h as u64, "gaps in {area:?}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn the_background_is_one_small_image_in_a_grid_made_once() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds, 1300, 700);
        let mut images = Images::new();
        let mut image = None;
        // Odd sizes and a page area right of a sidebar, not on a cell edge.
        for (x, w, h) in [(0, 1300, 700), (37, 1263, 700), (37, 2560, 1440), (0, 300, 200), (5, 7680, 4320)] {
            v.set_area(x, w, h);
            let (layers, _) = v.frame(&mut images);
            let bg: Vec<Layer> = layers.iter().filter(|l| l.z == Z_BACKGROUND).copied().collect();
            assert_cover(&bg, Rect::new(x, 0, w, h));
            let keys: std::collections::HashSet<u32> = bg.iter().map(|l| l.key).collect();
            assert_eq!(keys.len(), bg.len(), "keys unique");
            assert!(keys.iter().all(|k| (LAYER_BACKGROUND..LAYER_BACKGROUND + BACKGROUND_KEYS).contains(k)));
            let first = bg[0].image;
            assert!(bg.iter().all(|l| l.image == first), "one image");
            let img = images.get(first).unwrap();
            assert_eq!((img.width, img.height), (TILE, TILE));
            assert_eq!(*image.get_or_insert(first), first, "the same image at every size");
            // Made once: no update of it after the first frame.
            let updates = images.take_updates();
            let again = updates.iter().filter(|u| match u {
                temzdf_scene::ImageUpdate::Set(k, _) | temzdf_scene::ImageUpdate::Remove(k) => *k == first,
            });
            assert_eq!(again.count(), usize::from(x == 0 && w == 1300), "{w}x{h}");
        }
        v.release(&mut images);
        assert!(images.get(image.unwrap()).is_none(), "released with the view");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn the_peek_windows_background_covers_it_in_its_own_keys() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds, 1300, 700);
        let mut images = Images::new();
        let rect = Rect::new(103, 51, 777, 555);
        v.peek = Some(Peek { rect, scroll_x: 20.0, scroll_y: 30.0, z: 5 });
        settle(&mut v, &mut images, &doc);
        let (layers, _) = v.frame(&mut images);
        let bg: Vec<Layer> = layers.iter().filter(|l| l.z == 5).copied().collect();
        assert_cover(&bg, rect);
        let main_bg = layers.iter().find(|l| l.z == Z_BACKGROUND).unwrap().image;
        assert!(bg.iter().all(|l| l.image == main_bg), "the view's background");
        assert!(bg.iter().all(|l| (LAYER_PEEK..LAYER_PEEK + BACKGROUND_KEYS).contains(&l.key)));
        let tiles: Vec<&Layer> = layers.iter().filter(|l| l.z == 6).collect();
        assert!(!tiles.is_empty(), "the peek window shows tiles");
        assert!(tiles.iter().all(|l| l.key >= LAYER_PEEK + BACKGROUND_KEYS), "after the background's keys");
        // The page view's tiles too.
        let tiles: Vec<&Layer> = layers.iter().filter(|l| l.z == Z_TILE).collect();
        assert!(!tiles.is_empty(), "the page view shows tiles");
        assert!(tiles.iter().all(|l| l.key >= LAYER_BACKGROUND + BACKGROUND_KEYS), "after the background's keys");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn the_background_grid_shows_no_seams_in_the_mock_terminal() {
        // 1263x800 from x = 37: pieces cut on both edges, none on a cell edge.
        let g = Geometry { cols: 130, rows: 40, cell: CellSize { width: 10, height: 20 } };
        let area = Rect::new(37, 0, 1263, 800);
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        for backend in [Backend::Layered, Backend::composited()] {
            let mut v = Viewer::new(bounds.clone(), area.w, area.h);
            v.set_area(area.x, area.w, area.h);
            let mut images = Images::new();
            let (layers, _) = v.frame(&mut images);
            // The background alone (pages would cover it).
            let bg: Vec<Layer> = layers.into_iter().filter(|l| l.z == Z_BACKGROUND).collect();
            let mut comp = Compositor::new(backend, Medium::Direct { compress: false }, g);
            let mut presenter = Presenter::new();
            presenter.sync(&mut comp, &mut images);
            let mut out = Vec::new();
            comp.present(&presenter.layers(&bg), &mut out).unwrap();
            let mut term = MockTerminal::new(g, [0, 0, 0, 255]);
            term.feed(&out);
            let screen = term.render();
            for y in 0..g.height_px() {
                for x in 0..g.width_px() {
                    let want = if (x as i32) < area.x { [0, 0, 0, 255] } else { BACKGROUND };
                    assert_eq!(screen.pixel(x, y), want, "{backend:?} at ({x}, {y})");
                }
            }
        }
    }

    /// Mean absolute difference per channel after averaging 4x4 blocks: how far
    /// the content is from where it should be, mostly regardless of how sharp it
    /// is (the mock terminal scales with nearest neighbour, so scaled tiles are
    /// jagged and the blurry thumbnail would win a per-pixel comparison).
    fn diff(a: &termpix::raster::RgbaImage, b: &termpix::raster::RgbaImage) -> f64 {
        let block = |img: &termpix::raster::RgbaImage, bx: u32, by: u32, ch: usize| -> f64 {
            let mut sum = 0u32;
            for y in by * 4..by * 4 + 4 {
                for x in bx * 4..bx * 4 + 4 {
                    sum += img.pixel(x, y)[ch] as u32;
                }
            }
            sum as f64 / 16.0
        };
        let (bw, bh) = (a.width / 4, a.height / 4);
        let mut total = 0.0;
        for by in 0..bh {
            for bx in 0..bw {
                for ch in 0..3 {
                    total += (block(a, bx, by, ch) - block(b, bx, by, ch)).abs();
                }
            }
        }
        total / (bw * bh * 3) as f64
    }

    /// The screen right after zooming in (before any new tile arrives), and once
    /// everything is rendered, and how many stand-in layers the first one had.
    fn zoom_frames(backend: Backend, mode: StandIn) -> (termpix::raster::RgbaImage, termpix::raster::RgbaImage, usize) {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds, GEOMETRY.width_px(), GEOMETRY.height_px());
        v.stand_in_mode = mode;
        let mut comp = Compositor::new(backend, Medium::Direct { compress: false }, GEOMETRY);
        let mut images = Images::new();
        let mut presenter = Presenter::new();
        let mut term = MockTerminal::new(GEOMETRY, [0, 0, 0, 255]);
        let mut out = Vec::new();
        let mut present = |layers: &[Layer], images: &mut Images, out: &mut Vec<u8>| {
            presenter.sync(&mut comp, images);
            comp.present(&presenter.layers(layers), out).unwrap();
        };
        settle(&mut v, &mut images, &doc);
        let (layers, _) = v.frame(&mut images);
        present(&layers, &mut images, &mut out);
        v.zoom(1.7, (300.0, 200.0));
        let (layers, _) = v.frame(&mut images);
        let stand_ins = layers.iter().filter(|l| l.z == Z_STAND_IN).count();
        present(&layers, &mut images, &mut out);
        term.feed(&out);
        let early = term.render();
        settle(&mut v, &mut images, &doc);
        let (layers, _) = v.frame(&mut images);
        assert!(!layers.iter().any(|l| l.z == Z_STAND_IN), "stand-ins go once tiles are in");
        out.clear();
        present(&layers, &mut images, &mut out);
        term.feed(&out);
        (early, term.render(), stand_ins)
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_resize_does_not_drop_a_scroll_on_its_way() {
        // A forward search to page 3 of a new session, then its first client
        // attaching at another size (as on a single CPU, where the PDF opens
        // first): the session ended on page 1.
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds, 900, 560);
        v.fit_width();
        v.goto_page(2, true, Instant::now());
        v.set_area(0, 1000, 580);
        assert_eq!(v.current_page(), 2, "where the scroll was going");
        assert!(!v.is_animating());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn resizing_keeps_the_top_left_doc_point() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds, 900, 560);
        v.set_scale(2.0, (0.0, 0.0));
        v.jump_to(300.0, 1500.0);
        let before = v.view.screen_to_doc(&v.layout, 0.0, 0.0);
        v.resize(700, 400);
        let after = v.view.screen_to_doc(&v.layout, 0.0, 0.0);
        assert!((before.0 - after.0).abs() < 0.01 && (before.1 - after.1).abs() < 0.01, "{before:?} {after:?}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn a_view_state_restores_in_a_pane_of_another_width() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds.clone(), 900, 560);
        v.goto(Target { page: 1, y: Some(200.0) }, false, Instant::now());
        let fitted = v.view_state();
        assert_eq!(fitted.zoom, None);
        let mut w = Viewer::new(bounds.clone(), 450, 560);
        w.restore(&fitted);
        assert_eq!(w.top_position().page, 1);
        let (got, want) = (w.top_position(), fitted.top);
        assert!((got.y.unwrap() - want.y.unwrap()).abs() < 0.5, "{got:?} {want:?} pages {}", w.page_count());
        assert!((w.view.scale - v.view.scale / 2.0).abs() < 1e-4, "still fits the width");

        v.set_scale(v.view.scale * 2.0, (0.0, 0.0));
        let zoomed = v.view_state();
        assert!((zoomed.zoom.unwrap() - 2.0).abs() < 1e-3);
        let mut w = Viewer::new(bounds, 450, 560);
        w.restore(&zoomed);
        assert!((w.view.scale - v.view.scale / 2.0).abs() < 1e-4, "twice the width-fitting zoom");
        assert_eq!(w.top_position().page, zoomed.top.page);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn display_lists_far_from_the_view_are_dropped_and_reloaded() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds, GEOMETRY.width_px(), GEOMETRY.height_px());
        v.doc.borrow_mut().cache.max_lists = 2;
        for p in 0..3 {
            v.page_loaded(0, p, pdf::display_list(&doc, p).unwrap());
        }
        // Reading page 1: page 3 is the farthest.
        assert!(v.display_list(0).is_some() && v.display_list(1).is_some());
        assert!(v.display_list(2).is_none());
        // Going there asks for it again (and drops page 1's).
        v.goto_page(2, false, Instant::now());
        let (_, needs) = v.frame(&mut Images::new());
        assert!(needs.iter().any(|n| matches!(n, Need::LoadPage(2))));
        v.page_loaded(0, 2, pdf::display_list(&doc, 2).unwrap());
        assert!(v.display_list(2).is_some() && v.display_list(0).is_none());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn what_failed_is_not_asked_for_again_until_the_document_changes() {
        let doc = pdf::open(&pdf::fixture("sample.pdf")).unwrap();
        let bounds = pdf::doc_info(&doc).unwrap().bounds;
        let mut v = Viewer::new(bounds.clone(), GEOMETRY.width_px(), GEOMETRY.height_px());
        let ask = |v: &mut Viewer| {
            let (_, needs) = v.frame(&mut Images::new());
            for n in &needs {
                v.doc.borrow_mut().cache.mark_requested(n);
            }
            needs
        };
        assert!(ask(&mut v).iter().any(|n| matches!(n, Need::LoadPage(0))));
        v.page_failed(0, 0);
        assert!(!ask(&mut v).iter().any(|n| matches!(n, Need::LoadPage(0))), "asked again at once");
        // A tile of a page that loaded fails to render.
        v.page_loaded(0, 1, pdf::display_list(&doc, 1).unwrap());
        v.goto_page(1, false, Instant::now());
        let jobs: Vec<TileKey> = ask(&mut v)
            .into_iter()
            .filter_map(|n| match n {
                Need::Render(j) if j.key.page == 1 => Some(j.key),
                _ => None,
            })
            .collect();
        let thumb = *jobs.iter().find(|k| k.kind == TileKind::Thumb).expect("its thumbnail");
        let tile = *jobs.iter().find(|k| k.kind != TileKind::Thumb).expect("a tile");
        for key in [thumb, tile] {
            v.doc.borrow_mut().cache.render_failed(key);
            assert!(
                !ask(&mut v).iter().any(|n| matches!(n, Need::Render(j) if j.key == key)),
                "rendered again at once"
            );
        }
        // A new version: asked for again.
        v.doc.borrow_mut().cache.replace(&mut Images::new(), bounds);
        assert!(!v.doc.borrow().cache.page_has_failed(0));
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    #[cfg_attr(not(unix), ignore = "the fixtures need TeX (none on Windows yet)")]
    fn zooming_shows_old_tiles_scaled_until_new_ones_arrive() {
        for (backend, mode) in [(Backend::composited(), StandIn::ScaledTiles), (Backend::Layered, StandIn::Composed)] {
            let (early, done, count) = zoom_frames(backend, mode);
            assert!(count > 0, "{mode:?}: old-scale tiles stand in");
            let (thumb_early, thumb_done, _) = zoom_frames(backend, StandIn::Thumbnail);
            assert_eq!(diff(&done, &thumb_done), 0.0, "the final frames agree");
            let with = diff(&early, &done);
            let without = diff(&thumb_early, &done);
            assert!(with < without * 0.5, "{mode:?}: stand-ins {with:.3} vs thumbnail {without:.3}");
        }
    }
}
