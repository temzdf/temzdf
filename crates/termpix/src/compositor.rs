//! Layered compositing on top of the kitty graphics protocol.
//!
//! The application owns images (uploaded once) and, every frame, submits the
//! list of [`Layer`]s to show. The compositor turns that into the minimal set of
//! kitty commands, wrapped in synchronized output.
//!
//! Two backends:
//! - [`Backend::Layered`]: each layer is a kitty placement. Moving a layer only
//!   re-places it (a few dozen bytes); pixels are never re-sent. For kitty and Ghostty.
//! - [`Backend::Composited`]: layers are blended on the CPU into one screen-sized
//!   frame that is re-sent whenever it changes. For terminals whose placement
//!   handling is unreliable (WezTerm).

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Write};
use std::time::{Duration, Instant};

use crate::geom::{Geometry, Rect};
use crate::graphics::{Delete, Encoder, Medium, PixelFormat, Pixels, Placement};
use crate::input::GraphicsReply;
use crate::raster::{self, RgbaImage, RgbaRef};

const FIRST_IMAGE_ID: u32 = 2;
/// The image id of the composited frame (ids from here to the fence ids are
/// never handed out).
const FRAME_ID: u32 = 0x7e_1000;

pub const SYNC_BEGIN: &[u8] = b"\x1b[?2026h";
pub const SYNC_END: &[u8] = b"\x1b[?2026l";

/// Handle to an image owned by a [`Compositor`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ImageId(u32);

impl ImageId {
    pub fn raw(self) -> u32 {
        self.0
    }
}

/// One thing to show this frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layer {
    /// Stable, non-zero identity of this layer across frames (it becomes the kitty
    /// placement id). Keep it the same while the layer moves so it is re-placed
    /// instead of deleted and recreated.
    pub key: u32,
    pub image: ImageId,
    /// Part of the image to show, in image pixels.
    pub src: Rect,
    /// Where to show it, in screen pixels. May extend past the screen edges; it is
    /// cropped. If the size differs from `src`, the image is scaled (in `Layered`
    /// mode the scaled size is rounded to whole cells).
    pub dst: Rect,
    /// Stacking order; higher is on top.
    pub z: i32,
}

impl Backend {
    /// Composited, one whole-screen image per frame (most compatible).
    pub const fn composited() -> Self {
        Self::Composited { background: [0, 0, 0, 0] }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Backend {
    Layered,
    /// The screen composited into one image, sent again when its pixels
    /// change.
    Composited {
        background: [u8; 4],
    },
}

#[derive(Debug)]
struct StoredImage {
    width: u32,
    height: u32,
    data: raster::Pixels,
    uploaded: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placed {
    image: u32,
    col: u32,
    row: u32,
    placement: Placement,
}

#[derive(Debug)]
pub struct Compositor {
    backend: Backend,
    encoder: Encoder,
    geometry: Geometry,
    images: HashMap<u32, StoredImage>,
    next_id: u32,
    placed: HashMap<u32, Placed>,
    /// Commands that must be emitted with the next frame (deletions).
    pending: Vec<u8>,
    last_frame: Option<RgbaImage>,
    /// The buffer the next frame is composed into: the frame before
    /// `last_frame`, or a forgotten one, kept so that a present does not
    /// allocate (and fault in) a screen of pixels.
    spare_frame: RgbaImage,
    /// The layers `last_frame` was composited from, and the images added,
    /// replaced or removed since: with neither changed, the frame is the same.
    last_layers: Vec<Layer>,
    changed_images: HashSet<u32>,
    /// Images added but maybe not uploaded yet, oldest first (Layered only).
    not_uploaded: VecDeque<u32>,
    /// Unanswered fence queries (id, when sent); see [`Compositor::is_congested`].
    fences: VecDeque<(u32, Instant)>,
    next_fence: u32,
    /// The cells the placements written by the present in progress cover.
    placed_cells: Vec<CellRange>,
}

/// Cells of the screen: `cols` x `rows` from (`col`, `row`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CellRange {
    pub col: u32,
    pub row: u32,
    pub cols: u32,
    pub rows: u32,
}

/// Image ids used for fence queries (never stored by the terminal).
const FENCE_IDS: std::ops::Range<u32> = 0x7f_0000..0x7f_ffff;
/// With this many frames unacknowledged, hold back new ones.
const MAX_FENCES: usize = 2;
/// Shared memory and files made for the last this many frames, and for this
/// long, stay (the terminal may not have read them yet; at 60 frames a
/// second, 16 frames are a quarter of a second for a terminal falling
/// behind); older ones it did not consume go.
const KEEP_SHM_FRAMES: u64 = 16;
const KEEP_SHM_FOR: Duration = Duration::from_secs(2);
/// A fence not answered within this time no longer counts (lost reply).
const FENCE_TIMEOUT: Duration = Duration::from_secs(2);

impl Compositor {
    pub fn new(backend: Backend, medium: Medium, geometry: Geometry) -> Self {
        Self {
            backend,
            encoder: Encoder::new(medium),
            geometry,
            images: HashMap::new(),
            next_id: FIRST_IMAGE_ID,
            placed: HashMap::new(),
            pending: Vec::new(),
            last_frame: None,
            spare_frame: RgbaImage::new(0, 0, [0; 4]),
            last_layers: Vec::new(),
            changed_images: HashSet::new(),
            not_uploaded: VecDeque::new(),
            fences: VecDeque::new(),
            next_fence: FENCE_IDS.start,
            placed_cells: Vec::new(),
        }
    }

    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn geometry(&self) -> Geometry {
        self.geometry
    }

    pub fn encoder_mut(&mut self) -> &mut Encoder {
        &mut self.encoder
    }

    /// Update the terminal geometry (after a resize or font size change). All
    /// placements are redone on the next frame.
    pub fn set_geometry(&mut self, geometry: Geometry) {
        if geometry == self.geometry {
            return;
        }
        self.geometry = geometry;
        self.forget_placements();
    }

    /// Add an RGBA image (straight alpha). It is uploaded lazily, the first time a
    /// frame uses it.
    pub fn add_image(&mut self, width: u32, height: u32, data: impl Into<raster::Pixels>) -> ImageId {
        let id = self.free_id();
        self.insert_image(id, width, height, data.into());
        ImageId(id)
    }

    /// The next image id: never one of the ids kept for the frame and fences,
    /// nor one still in use after the ids went all the way round.
    ///
    /// (After the round, an id removed with its delete still queued for the
    /// next frame could be handed out, and `upload_ahead` send the new image
    /// before that delete, which then removes it. That takes some 4·10⁹
    /// images; sending queued deletes ahead would show frames with images
    /// gone that are still placed, so it is left.)
    fn free_id(&mut self) -> u32 {
        loop {
            let id = self.next_id;
            self.next_id = id.checked_add(1).unwrap_or(FIRST_IMAGE_ID);
            if !(FRAME_ID..FENCE_IDS.end).contains(&id) && !self.images.contains_key(&id) {
                return id;
            }
        }
    }

    /// Replace the pixels of an existing image (it may change size).
    pub fn replace_image(&mut self, id: ImageId, width: u32, height: u32, data: impl Into<raster::Pixels>) {
        // The terminal's version goes now, placements and all: waiting for
        // the new one's transmission (which would drop them too) leaves it
        // showing if the image is removed first, or not shown next.
        if self.images.get(&id.0).is_some_and(|i| i.uploaded) {
            self.encoder.delete(&mut self.pending, Delete::Image { id: id.0, free: true });
        }
        self.placed.retain(|_, p| p.image != id.0);
        self.insert_image(id.0, width, height, data.into());
    }

    pub fn remove_image(&mut self, id: ImageId) {
        self.image_changed(id.0);
        if let Some(img) = self.images.remove(&id.0)
            && img.uploaded
        {
            self.encoder.delete(&mut self.pending, Delete::Image { id: id.0, free: true });
        }
        self.placed.retain(|_, p| p.image != id.0);
    }

    fn insert_image(&mut self, id: u32, width: u32, height: u32, data: raster::Pixels) {
        assert_eq!(data.len(), width as usize * height as usize * 4, "image data must be RGBA8");
        self.images.insert(id, StoredImage { width, height, data, uploaded: false });
        self.image_changed(id);
        if matches!(self.backend, Backend::Layered) {
            self.not_uploaded.push_back(id);
        }
    }

    fn image_changed(&mut self, id: u32) {
        if !matches!(self.backend, Backend::Layered) {
            self.changed_images.insert(id);
        }
    }

    /// Whether some images were added but not sent to the terminal yet.
    pub fn has_pending_uploads(&self) -> bool {
        self.not_uploaded.iter().any(|id| self.images.get(id).is_some_and(|i| !i.uploaded))
    }

    /// Send images that are not shown yet (e.g. pre-rendered neighbours), oldest
    /// first, up to about `budget` raw bytes. Call this when idle and not
    /// congested: on a slow link the transfer then happens before the images are
    /// scrolled into view, and showing them later is only a placement. Returns
    /// whether more remain. Layered backend only.
    pub fn upload_ahead(&mut self, out: &mut Vec<u8>, budget: usize) -> io::Result<bool> {
        let mut sent = 0;
        let mut body = Vec::new();
        let mut scratch = Vec::new();
        while sent < budget {
            let Some(id) = self.not_uploaded.pop_front() else { break };
            let Some(img) = self.images.get_mut(&id) else { continue };
            if img.uploaded {
                continue;
            }
            let px = wire_pixels(img.width, img.height, &img.data, &mut scratch);
            self.encoder.transmit(&mut body, id, px, None)?;
            img.uploaded = true;
            sent += img.data.len();
        }
        if !body.is_empty() {
            out.extend_from_slice(&body);
            self.fence(out)?;
        }
        Ok(self.has_pending_uploads())
    }

    /// Append a fence query for inline transfers (see `is_congested`).
    fn fence(&mut self, out: &mut Vec<u8>) -> io::Result<()> {
        if matches!(self.encoder.medium(), Medium::Direct { .. }) {
            let id = self.next_fence;
            self.next_fence = if id + 1 >= FENCE_IDS.end { FENCE_IDS.start } else { id + 1 };
            crate::graphics::query(out, id, Medium::Direct { compress: false })?;
            self.fences.push_back((id, Instant::now()));
        }
        Ok(())
    }

    /// React to a graphics reply from the terminal. Returns true when the frame
    /// must be presented again (an image was evicted and will be re-uploaded).
    pub fn handle_reply(&mut self, reply: &GraphicsReply) -> bool {
        if let Some(id) = reply.image_id
            && FENCE_IDS.contains(&id)
        {
            let before = self.fences.len();
            self.fences.retain(|(f, _)| *f != id);
            // A frame was acknowledged: a held-back frame may go out now.
            return self.fences.len() < before;
        }
        if reply.error_code() != Some("ENOENT") {
            return false;
        }
        let Some(id) = reply.image_id else { return false };
        let Some(img) = self.images.get_mut(&id) else { return false };
        img.uploaded = false;
        self.placed.retain(|_, p| p.image != id);
        true
    }

    /// Forget every placement so the next frame re-places all layers. Use after
    /// the screen was cleared or the terminal was reset.
    pub fn forget_placements(&mut self) {
        if matches!(self.backend, Backend::Layered) && !self.placed.is_empty() {
            self.encoder.delete(&mut self.pending, Delete::All { free: false });
        }
        self.placed.clear();
        self.forget_last_frame();
    }

    /// The next composited frame is sent whole; its buffer is kept for reuse.
    fn forget_last_frame(&mut self) {
        if let Some(frame) = self.last_frame.take() {
            self.spare_frame = frame;
        }
    }

    /// True while the terminal has not yet processed recent inline frames. Do not
    /// present new frames then; a reply ([`Compositor::handle_reply`] returns
    /// true) or [`FENCE_TIMEOUT`] ends the congestion. Only inline (direct)
    /// transfers are fenced; shared memory and files are read locally.
    pub fn is_congested(&mut self, now: Instant) -> bool {
        while self.fences.front().is_some_and(|(_, t)| now.duration_since(*t) > FENCE_TIMEOUT) {
            self.fences.pop_front();
        }
        self.fences.len() >= MAX_FENCES
    }

    /// Whether showing `layers` means compositing and sending pixels again
    /// (Composited backend): false when only text changes.
    pub fn would_resend(&self, layers: &[Layer]) -> bool {
        match self.backend {
            Backend::Layered => false,
            Backend::Composited { .. } => {
                let layers = &self.within_images(layers);
                self.last_frame.is_none()
                    || layers != &self.last_layers
                    || layers.iter().any(|l| self.changed_images.contains(&l.image.0))
            }
        }
    }

    /// Emit the commands that make the terminal show `layers`. Writes nothing when
    /// the screen would not change.
    pub fn present(&mut self, layers: &[Layer], out: &mut Vec<u8>) -> io::Result<()> {
        self.present_with(layers, &[], |_| Vec::new(), out)
    }

    /// Like [`Compositor::present`], with text (the application's own text
    /// output: cursor moves, SGR, characters) in the same synchronized update,
    /// so text and images change together: `before` ahead of the graphics,
    /// `text` after them. Text that goes away belongs in `before`: WezTerm
    /// draws an image placed over a wide character twice (in both halves),
    /// and drops the image in a cell text is written to. `text` gets the
    /// cells this frame placed images on: WezTerm also drops the wide
    /// characters there, which then have to be written again.
    pub fn present_with(
        &mut self,
        layers: &[Layer],
        before: &[u8],
        text: impl FnOnce(&[CellRange]) -> Vec<u8>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        let mut body = std::mem::take(&mut self.pending);
        self.placed_cells.clear();
        let layers = &self.within_images(layers);
        match self.backend {
            Backend::Layered => self.present_layered(layers, &mut body)?,
            Backend::Composited { background } => self.present_composited(layers, background, &mut body)?,
        }
        let text = text(&self.placed_cells);
        if !body.is_empty() || !text.is_empty() || !before.is_empty() {
            out.extend_from_slice(SYNC_BEGIN);
            out.extend_from_slice(before);
            out.extend_from_slice(&body);
            out.extend_from_slice(&text);
            out.extend_from_slice(SYNC_END);
            // Inline transfers can outpace a slow link (SSH): ask the terminal to
            // acknowledge this frame, so callers can wait (see is_congested).
            self.fence(out)?;
        }
        // Shared memory of recent frames stays: the terminal may not have read it yet.
        self.encoder.end_frame(KEEP_SHM_FRAMES, KEEP_SHM_FOR);
        Ok(())
    }

    /// Text alone, in a synchronized update, leaving the images as they are
    /// (for text that should not wait for a frame's images).
    pub fn present_text(&mut self, text: &[u8], out: &mut Vec<u8>) {
        if !text.is_empty() {
            out.extend_from_slice(SYNC_BEGIN);
            out.extend_from_slice(text);
            out.extend_from_slice(SYNC_END);
        }
    }

    /// Each layer with its source inside its image and its screen rectangle
    /// shrunk to match: a source past the image's edge shows nothing there,
    /// in every backend (Layered stretched the rest over it, Composited left
    /// it transparent).
    fn within_images(&self, layers: &[Layer]) -> Vec<Layer> {
        layers
            .iter()
            .filter_map(|l| match self.images.get(&l.image.0) {
                Some(img) => within_image(l, img.width, img.height),
                // Not added (yet): as it is, skipped where it is drawn.
                None => Some(*l),
            })
            .collect()
    }

    fn present_layered(&mut self, layers: &[Layer], out: &mut Vec<u8>) -> io::Result<()> {
        let screen = self.geometry.screen_rect();
        let cell = self.geometry.cell;
        let mut seen = HashSet::new();
        for layer in layers {
            debug_assert!(layer.key != 0, "layer keys must be non-zero");
            let Some(img) = self.images.get(&layer.image.0) else { continue };
            let img_size = (img.width, img.height);
            let src = layer.src.intersect(&Rect::new(0, 0, img.width, img.height));
            let (Some(src), Some(vis)) = (src, layer.dst.intersect(&screen)) else { continue };
            seen.insert(layer.key);

            // Map a part of dst back to the source.
            let sx = src.w as f64 / layer.dst.w as f64;
            let sy = src.h as f64 / layer.dst.h as f64;
            let crop_of = |part: Rect| {
                let x0 = (src.x as f64 + (part.x - layer.dst.x) as f64 * sx).round().max(src.x as f64);
                let y0 = (src.y as f64 + (part.y - layer.dst.y) as f64 * sy).round().max(src.y as f64);
                let x1 =
                    (src.x as f64 + (part.right() - layer.dst.x as i64) as f64 * sx).round().min(src.right() as f64);
                let y1 =
                    (src.y as f64 + (part.bottom() - layer.dst.y as i64) as f64 * sy).round().min(src.bottom() as f64);
                Rect::new(x0 as i32, y0 as i32, ((x1 - x0) as u32).max(1), ((y1 - y0) as u32).max(1))
            };
            let scaled = layer.dst.w != src.w || layer.dst.h != src.h;
            let (col, row, placement) = if scaled {
                // kitty scales into whole cells only. Snap the visible part to the
                // cell grid first and show the source matching the snapped area,
                // so neighbouring scaled images (tiles) meet without gaps or
                // overlaps and the content stays where it belongs.
                let snap = |v: i64, size: u32| ((v as f64 / size as f64).round() as i64).max(0) as u32;
                let (c0, c1) = (snap(vis.x as i64, cell.width), snap(vis.right(), cell.width));
                let (r0, r1) = (snap(vis.y as i64, cell.height), snap(vis.bottom(), cell.height));
                if c1 <= c0 || r1 <= r0 {
                    // Less than half a cell visible: rounds away (and an
                    // earlier placement of it is deleted below).
                    seen.remove(&layer.key);
                    continue;
                }
                let snapped = Rect::new(
                    (c0 * cell.width) as i32,
                    (r0 * cell.height) as i32,
                    (c1 - c0) * cell.width,
                    (r1 - r0) * cell.height,
                );
                (
                    c0,
                    r0,
                    Placement {
                        placement_id: layer.key,
                        src: Some(crop_of(snapped)),
                        cells: Some((c1 - c0, r1 - r0)),
                        offset: (0, 0),
                        z: layer.z,
                        virtual_placement: false,
                    },
                )
            } else {
                let crop = crop_of(vis);
                let col = vis.x as u32 / cell.width;
                let row = vis.y as u32 / cell.height;
                let offset = (vis.x as u32 - col * cell.width, vis.y as u32 - row * cell.height);
                (
                    col,
                    row,
                    Placement { placement_id: layer.key, src: Some(crop), offset, z: layer.z, ..Default::default() },
                )
            };
            let placed = Placed { image: layer.image.0, col, row, placement };

            if !img.uploaded {
                let mut scratch = Vec::new();
                let px = wire_pixels(img.width, img.height, &img.data, &mut scratch);
                self.encoder.transmit(out, layer.image.0, px, None)?;
                self.images.get_mut(&layer.image.0).expect("present").uploaded = true;
            }
            match self.placed.get(&layer.key) {
                Some(prev) if *prev == placed => continue,
                Some(prev) if prev.image != placed.image => {
                    self.encoder.delete(out, Delete::Placement { id: prev.image, placement_id: layer.key });
                }
                _ => {}
            }
            write!(out, "\x1b[{};{}H", row + 1, col + 1)?;
            self.encoder.place(out, layer.image.0, &placement);
            let (cols, rows) = placement.cells.unwrap_or_else(|| {
                // Unscaled: the source's pixels from the offset on.
                let size = placement.src.map_or(img_size, |r| (r.w, r.h));
                (
                    (placement.offset.0 + size.0).div_ceil(cell.width.max(1)),
                    (placement.offset.1 + size.1).div_ceil(cell.height.max(1)),
                )
            });
            self.placed_cells.push(CellRange { col, row, cols, rows });
            self.placed.insert(layer.key, placed);
        }
        let gone: Vec<u32> = self.placed.keys().copied().filter(|k| !seen.contains(k)).collect();
        for key in gone {
            let prev = self.placed.remove(&key).expect("key from map");
            self.encoder.delete(out, Delete::Placement { id: prev.image, placement_id: key });
        }
        // Images shown at once were uploaded here, and only upload_ahead
        // takes ids off the queue: keep the ones still waiting, once each.
        let mut queued = HashSet::new();
        let images = &self.images;
        self.not_uploaded.retain(|id| images.get(id).is_some_and(|i| !i.uploaded) && queued.insert(*id));
        Ok(())
    }

    #[cfg(test)]
    fn queued_uploads(&self) -> usize {
        self.not_uploaded.len()
    }

    fn present_composited(&mut self, layers: &[Layer], background: [u8; 4], out: &mut Vec<u8>) -> io::Result<()> {
        // Blending and comparing a screen of pixels costs milliseconds; text
        // typed into a terminal pane should not pay for it.
        if !self.would_resend(layers) {
            return Ok(());
        }
        let (w, h) = (self.geometry.width_px(), self.geometry.height_px());
        // The last frame stays for the comparison below; the one before it
        // is the buffer for this one.
        let mut frame = std::mem::replace(&mut self.spare_frame, RgbaImage::new(0, 0, [0; 4]));
        frame.reset(w, h, background);
        let mut order: Vec<&Layer> = layers.iter().collect();
        order.sort_by_key(|l| l.z);
        for layer in order {
            let Some(img) = self.images.get(&layer.image.0) else { continue };
            let src = RgbaRef { width: img.width, height: img.height, data: &img.data };
            raster::blit(&mut frame, layer.dst, src, layer.src);
        }
        // Sent only when its pixels changed since the last frame.
        let unchanged = self.last_frame.as_ref().is_some_and(|last| last.data == frame.data);
        if !unchanged {
            let mut scratch = Vec::new();
            let px = wire_pixels(w, h, &frame.data, &mut scratch);
            out.extend_from_slice(b"\x1b[1;1H");
            let ch = self.geometry.cell.height.max(1);
            self.placed_cells.push(CellRange { col: 0, row: 0, cols: self.geometry.cols as u32, rows: h.div_ceil(ch) });
            // Re-transmitting an id replaces the image and its placement in place.
            let place = Placement { placement_id: 1, ..Default::default() };
            self.encoder.transmit(out, FRAME_ID, px, Some(&place))?;
        }
        if let Some(old) = self.last_frame.replace(frame) {
            self.spare_frame = old;
        }
        self.last_layers = layers.to_vec();
        self.changed_images.clear();
        Ok(())
    }
}

/// `layer` with its source cut to an image of `w` x `h` and its screen
/// rectangle cut the same way; `None` when no part of the source is in it.
fn within_image(layer: &Layer, w: u32, h: u32) -> Option<Layer> {
    let src = layer.src.intersect(&Rect::new(0, 0, w, h))?;
    if src == layer.src {
        return Some(*layer);
    }
    let fx = layer.dst.w as f64 / layer.src.w.max(1) as f64;
    let fy = layer.dst.h as f64 / layer.src.h.max(1) as f64;
    let x0 = (layer.dst.x as f64 + (src.x - layer.src.x) as f64 * fx).round();
    let y0 = (layer.dst.y as f64 + (src.y - layer.src.y) as f64 * fy).round();
    let x1 = (layer.dst.x as f64 + (src.right() - layer.src.x as i64) as f64 * fx).round();
    let y1 = (layer.dst.y as f64 + (src.bottom() - layer.src.y as i64) as f64 * fy).round();
    let dst = Rect::new(x0 as i32, y0 as i32, ((x1 - x0) as u32).max(1), ((y1 - y0) as u32).max(1));
    Some(Layer { src, dst, ..*layer })
}

/// Opaque RGBA goes out as RGB (`f=24`), a quarter fewer bytes to send; images
/// with any transparency stay RGBA.
fn wire_pixels<'a>(width: u32, height: u32, rgba: &'a [u8], scratch: &'a mut Vec<u8>) -> Pixels<'a> {
    let (px, _) = rgba.as_chunks::<4>();
    if px.iter().all(|p| p[3] == 255) {
        scratch.clear();
        scratch.reserve(px.len() * 3);
        scratch.extend(px.iter().flat_map(|&[r, g, b, _]| [r, g, b]));
        Pixels { width, height, format: PixelFormat::Rgb, data: scratch }
    } else {
        Pixels { width, height, format: PixelFormat::Rgba, data: rgba }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::CellSize;
    use crate::mock::MockTerminal;

    fn geometry() -> Geometry {
        Geometry { cols: 8, rows: 4, cell: CellSize { width: 10, height: 20 } }
    }

    /// A 30x30 image: left half red, right half blue.
    fn test_image() -> Vec<u8> {
        let mut v = Vec::new();
        for _y in 0..30 {
            for x in 0..30 {
                v.extend_from_slice(if x < 15 { &[255, 0, 0, 255] } else { &[0, 0, 255, 255] });
            }
        }
        v
    }

    fn layer(img: ImageId, x: i32, y: i32) -> Layer {
        Layer { key: 7, image: img, src: Rect::new(0, 0, 30, 30), dst: Rect::new(x, y, 30, 30), z: 0 }
    }

    #[test]
    fn layered_places_with_pixel_offsets() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut out = Vec::new();
        c.present(&[layer(img, 13, 25)], &mut out).unwrap();
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        term.feed(&out);
        let screen = term.render();
        assert_eq!(screen.pixel(12, 25), [0, 0, 0, 255]);
        assert_eq!(screen.pixel(13, 25), [255, 0, 0, 255]);
        assert_eq!(screen.pixel(13 + 15, 30), [0, 0, 255, 255]);
        assert_eq!(screen.pixel(13 + 30, 30), [0, 0, 0, 255]);
    }

    #[test]
    fn a_replaced_image_leaves_nothing_behind_when_removed_or_not_shown() {
        for remove in [true, false] {
            let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
            let img = c.add_image(30, 30, test_image());
            let mut out = Vec::new();
            c.present(&[layer(img, 0, 0)], &mut out).unwrap();
            c.replace_image(img, 30, 30, [0, 255, 0, 255].repeat(900));
            if remove {
                c.remove_image(img);
            }
            c.present(&[], &mut out).unwrap();
            let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
            term.feed(&out);
            assert_eq!(term.placement_count(), 0, "remove: {remove}");
            assert_eq!(term.render().pixel(5, 5), [0, 0, 0, 255], "remove: {remove}");
        }
    }

    #[test]
    fn layered_scaled_neighbours_snap_to_shared_cell_edges() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let red = c.add_image(10, 10, [255, 0, 0, 255].repeat(100));
        let blue = c.add_image(10, 10, [0, 0, 255, 255].repeat(100));
        // Scaled 2.5x, edges off the 10x20 cell grid: 3..28 and 28..53.
        let a = Layer { key: 1, image: red, src: Rect::new(0, 0, 10, 10), dst: Rect::new(3, 0, 25, 40), z: 0 };
        let b = Layer { key: 2, image: blue, src: Rect::new(0, 0, 10, 10), dst: Rect::new(28, 0, 25, 40), z: 0 };
        let mut out = Vec::new();
        c.present(&[a, b], &mut out).unwrap();
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        term.feed(&out);
        let screen = term.render();
        // Both meet at x=30 (28 rounded to a cell edge), and b ends at 50, not
        // a whole number of its own cells further.
        assert_eq!(screen.pixel(29, 10), [255, 0, 0, 255]);
        assert_eq!(screen.pixel(30, 10), [0, 0, 255, 255]);
        assert_eq!(screen.pixel(49, 10), [0, 0, 255, 255]);
        assert_eq!(screen.pixel(50, 10), [0, 0, 0, 255]);
    }

    #[test]
    fn opaque_images_are_sent_as_rgb() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let opaque = c.add_image(30, 30, test_image());
        let mut translucent = test_image();
        translucent[3] = 128;
        let translucent = c.add_image(30, 30, translucent);
        let mut out = Vec::new();
        let mut second = layer(translucent, 40, 0);
        second.key = 8;
        c.present(&[layer(opaque, 0, 0), second], &mut out).unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains(&format!("i={},f=24,", opaque.0)), "{text}");
        assert!(text.contains(&format!("i={},f=32,", translucent.0)), "{text}");
        // The pixels arrive intact.
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        term.feed(&out);
        assert_eq!(term.render().pixel(20, 10), [0, 0, 255, 255]);
    }

    #[test]
    fn layered_moves_without_reupload() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut first = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut first).unwrap();
        let mut second = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut second).unwrap();
        assert!(second.is_empty(), "unchanged frame must emit nothing");
        let mut third = Vec::new();
        c.present(&[layer(img, 5, 3)], &mut third).unwrap();
        let text = String::from_utf8(third).unwrap();
        assert!(text.contains("a=p,"));
        assert!(!text.contains("a=t,"), "moving must not re-send pixels: {text}");
    }

    #[test]
    fn layered_crops_offscreen_parts() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut out = Vec::new();
        // 20 px off the left edge: only the blue half and 5 px of red remain.
        c.present(&[layer(img, -10, 0)], &mut out).unwrap();
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        term.feed(&out);
        let screen = term.render();
        assert_eq!(screen.pixel(0, 0), [255, 0, 0, 255]);
        assert_eq!(screen.pixel(5, 0), [0, 0, 255, 255]);
        assert_eq!(screen.pixel(20, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn removed_layers_are_deleted() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut out = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut out).unwrap();
        c.present(&[], &mut out).unwrap();
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        term.feed(&out);
        assert_eq!(term.placement_count(), 0);
        assert_eq!(term.render().pixel(0, 0), [0, 0, 0, 255]);
    }

    #[test]
    fn evicted_image_is_reuploaded() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        let mut out = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut out).unwrap();
        term.feed(&out);
        term.evict(img.raw());
        // Moving the layer now fails with ENOENT.
        let mut out = Vec::new();
        c.present(&[layer(img, 10, 0)], &mut out).unwrap();
        term.feed(&out);
        let replies = crate::input::Parser::new().feed(&term.take_replies());
        let reply = replies
            .iter()
            .find_map(|e| match e {
                crate::input::Event::Graphics(g) if g.error_code() == Some("ENOENT") => Some(g),
                _ => None,
            })
            .unwrap_or_else(|| panic!("{replies:?}"));
        assert!(c.handle_reply(reply));
        let mut out = Vec::new();
        c.present(&[layer(img, 10, 0)], &mut out).unwrap();
        term.feed(&out);
        assert_eq!(term.render().pixel(10, 0), [255, 0, 0, 255]);
    }

    #[test]
    fn composited_matches_layered() {
        let layers_for = |img| {
            [
                Layer { key: 1, image: img, src: Rect::new(0, 0, 30, 30), dst: Rect::new(-7, 3, 30, 30), z: 0 },
                Layer { key: 2, image: img, src: Rect::new(10, 0, 20, 10), dst: Rect::new(40, 50, 20, 10), z: 1 },
                // Its source half past the image's right edge: only the
                // left half shows, in every backend.
                Layer { key: 3, image: img, src: Rect::new(20, 10, 20, 10), dst: Rect::new(0, 60, 20, 10), z: 2 },
            ]
        };
        let mut screens = Vec::new();
        for backend in [Backend::Layered, Backend::composited()] {
            let mut c = Compositor::new(backend, Medium::Direct { compress: true }, geometry());
            let img = c.add_image(30, 30, test_image());
            let mut out = Vec::new();
            c.present(&layers_for(img), &mut out).unwrap();
            let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
            term.feed(&out);
            screens.push(term.render());
        }
        for (i, s) in screens.iter().enumerate().skip(1) {
            assert!(*s == screens[0], "backend {i} differs from Layered");
        }
    }

    #[test]
    fn inline_frames_are_fenced() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: true }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        let now = Instant::now();
        for x in [0, 10] {
            let mut out = Vec::new();
            c.present(&[layer(img, x, 0)], &mut out).unwrap();
            term.feed(&out);
        }
        assert!(c.is_congested(now), "two frames unacknowledged");
        let replies = crate::input::Parser::new().feed(&term.take_replies());
        let mut released = false;
        for r in &replies {
            if let crate::input::Event::Graphics(g) = r {
                released |= c.handle_reply(g);
            }
        }
        assert!(released && !c.is_congested(now));
        // Lost replies stop counting after the timeout.
        let mut out = Vec::new();
        c.present(&[layer(img, 20, 0)], &mut out).unwrap();
        c.present(&[layer(img, 25, 0)], &mut out).unwrap();
        let after = Instant::now();
        assert!(c.is_congested(after));
        assert!(!c.is_congested(after + FENCE_TIMEOUT + Duration::from_millis(1)));
    }

    #[test]
    fn images_can_be_uploaded_ahead_of_use() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: true }, geometry());
        let a = c.add_image(30, 30, test_image());
        let _b = c.add_image(30, 30, test_image());
        assert!(c.has_pending_uploads());
        let mut out = Vec::new();
        // A budget smaller than one image still sends one.
        assert!(c.upload_ahead(&mut out, 1).unwrap(), "one image left");
        assert!(c.upload_ahead(&mut out, 1 << 20).is_ok_and(|more| !more));
        let mut term = MockTerminal::new(geometry(), [0, 0, 0, 255]);
        term.feed(&out);
        assert_eq!(term.image_count(), 2);
        // Showing an uploaded image now is only a placement.
        let mut frame = Vec::new();
        c.present(&[layer(a, 0, 0)], &mut frame).unwrap();
        let text = String::from_utf8_lossy(&frame);
        assert!(text.contains("a=p,") && !text.contains("a=t,"), "{text}");
    }

    #[test]
    fn images_shown_at_once_leave_nothing_queued_to_upload_ahead() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let a = c.add_image(30, 30, test_image());
        let ahead = c.add_image(30, 30, test_image());
        let mut out = Vec::new();
        for _ in 0..50 {
            c.replace_image(a, 30, 30, test_image());
            c.replace_image(a, 30, 30, test_image());
            c.replace_image(ahead, 30, 30, test_image());
            out.clear();
            c.present(&[layer(a, 0, 0)], &mut out).unwrap();
        }
        assert_eq!(c.queued_uploads(), 1, "only the image not shown yet waits");
        assert!(c.has_pending_uploads());
        c.remove_image(ahead);
        c.present(&[layer(a, 0, 0)], &mut out).unwrap();
        assert_eq!(c.queued_uploads(), 0);
        assert!(!c.has_pending_uploads());
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot use shared memory")]
    #[cfg_attr(not(unix), ignore = "no POSIX shared memory on Windows")]
    fn shared_memory_frames_are_not_fenced() {
        let mut c = Compositor::new(Backend::Layered, Medium::SharedMemory, geometry());
        let img = c.add_image(30, 30, test_image());
        for x in [0, 10, 20] {
            c.present(&[layer(img, x, 0)], &mut Vec::new()).unwrap();
        }
        assert!(!c.is_congested(Instant::now()));
        c.encoder_mut().cleanup_shm();
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[cfg_attr(miri, ignore = "Miri cannot use shared memory")]
    fn shared_memory_stays_while_frames_go_fast() {
        let _names = crate::graphics::NAMES_FOR_TESTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut c = Compositor::new(Backend::Layered, Medium::SharedMemory, geometry());
        let img = c.add_image(30, 30, test_image());
        c.present(&[layer(img, 0, 0)], &mut Vec::new()).unwrap();
        let first = c.encoder_mut().shm_names()[0].clone();
        // A kinetic scroll's frames, more than KEEP_SHM_FRAMES, in less
        // time than a terminal behind may take to read the first.
        for x in 0..2 * KEEP_SHM_FRAMES as i32 {
            c.present(&[layer(img, x % 20, 0)], &mut Vec::new()).unwrap();
        }
        let on_disk = std::path::Path::new("/dev/shm").join(first.trim_start_matches('/'));
        assert!(on_disk.exists(), "gone after {} frames in a moment", 2 * KEEP_SHM_FRAMES);
        c.encoder_mut().cleanup_shm();
        assert!(!on_disk.exists());
    }

    #[test]
    fn composited_frames_reuse_two_buffers() {
        let g = geometry();
        let mut c = Compositor::new(Backend::composited(), Medium::Direct { compress: false }, g);
        let img = c.add_image(30, 30, test_image());
        let mut term = MockTerminal::new(g, [0, 0, 0, 255]);
        let mut buffers = HashSet::new();
        for x in 0..6 {
            let mut out = Vec::new();
            c.present(&[layer(img, x, 0)], &mut out).unwrap();
            term.feed(&out);
            buffers.insert(c.last_frame.as_ref().unwrap().data.as_ptr());
            assert_eq!(term.render().pixel(x as u32, 0), [255, 0, 0, 255], "frame {x}");
            assert_eq!(term.render().pixel(x as u32 + 30, 0), [0, 0, 0, 255], "frame {x}: nothing left over");
        }
        assert_eq!(buffers.len(), 2, "the last frame and the one being built");
        // A forgotten frame's buffer is reused too.
        c.forget_placements();
        let mut out = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut out).unwrap();
        assert!(buffers.contains(&c.last_frame.as_ref().unwrap().data.as_ptr()));
    }

    #[test]
    fn image_ids_skip_the_reserved_ones_and_those_in_use() {
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        c.next_id = FRAME_ID - 1;
        assert_eq!(c.add_image(1, 1, vec![0; 4]).raw(), FRAME_ID - 1);
        assert_eq!(c.add_image(1, 1, vec![0; 4]).raw(), FENCE_IDS.end, "past the frame and fences");
        // All the way round: the first ids are still in use.
        c.next_id = FIRST_IMAGE_ID;
        let a = c.add_image(1, 1, vec![0; 4]).raw();
        c.next_id = u32::MAX;
        assert_eq!(c.add_image(1, 1, vec![0; 4]).raw(), u32::MAX);
        assert_eq!(c.add_image(1, 1, vec![0; 4]).raw(), a + 1, "{a} is taken");
    }

    #[test]
    fn composited_skips_identical_frames() {
        let mut c = Compositor::new(Backend::composited(), Medium::Direct { compress: true }, geometry());
        let img = c.add_image(30, 30, test_image());
        let mut out = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut out).unwrap();
        assert!(!out.is_empty());
        let mut again = Vec::new();
        c.present(&[layer(img, 0, 0)], &mut again).unwrap();
        assert!(again.is_empty());
    }

    #[test]
    fn composited_resends_only_for_changed_layers_or_their_images() {
        let mut c = Compositor::new(Backend::composited(), Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let layers = [layer(img, 0, 0)];
        assert!(c.would_resend(&layers), "nothing shown yet");
        c.present(&layers, &mut Vec::new()).unwrap();
        assert!(!c.would_resend(&layers), "only text would change");
        let other = c.add_image(30, 30, test_image());
        assert!(!c.would_resend(&layers), "an image not shown changed");
        assert!(c.would_resend(&[layer(other, 0, 0)]), "other layers");
        c.replace_image(img, 30, 30, test_image());
        assert!(c.would_resend(&layers), "a shown image changed");
        c.present(&layers, &mut Vec::new()).unwrap();
        c.set_geometry(Geometry { cols: 20, ..geometry() });
        assert!(c.would_resend(&layers), "the screen size changed");
        let layered = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        assert!(!layered.would_resend(&layers), "layered frames only place images");
    }

    #[test]
    fn text_learns_the_cells_this_frame_placed_images_on() {
        let cells = |c: &mut Compositor, layers: &[Layer]| {
            let mut got = Vec::new();
            c.present_with(
                layers,
                &[],
                |placed| {
                    got = placed.to_vec();
                    Vec::new()
                },
                &mut Vec::new(),
            )
            .unwrap();
            got
        };
        let mut c = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        // 30x30 px from (13, 25): columns 1-4 and rows 1-2 of 10x20 px cells.
        assert_eq!(cells(&mut c, &[layer(img, 13, 25)]), [CellRange { col: 1, row: 1, cols: 4, rows: 2 }]);
        assert_eq!(cells(&mut c, &[layer(img, 13, 25)]), [], "nothing placed again");
        let mut c = Compositor::new(Backend::composited(), Medium::Direct { compress: false }, geometry());
        let img = c.add_image(30, 30, test_image());
        let whole = [CellRange { col: 0, row: 0, cols: 8, rows: 4 }];
        assert_eq!(cells(&mut c, &[layer(img, 13, 25)]), whole, "the screen as one image");
        assert_eq!(cells(&mut c, &[layer(img, 13, 25)]), [], "the same frame is not sent again");
    }
}
