//! What a pane shows, independent of the frontend that draws it.
//!
//! A pane (the PDF viewer today; terminals and web pages later) owns an
//! [`Images`] store and produces a [`Frame`] of [`Layer`]s referencing images in
//! it. A frontend (the terminal one in `temzdf-tty`, a GUI later) mirrors the
//! store by applying [`Images::take_updates`] and draws the layers. Image pixels
//! are shared ([`Pixels`]), so mirroring them costs no copies.
//!
//! See `doc/design/session-server.md` for where this is going (several panes, clients
//! attached through a socket).

use std::collections::HashMap;

pub use termpix_core::geom::Rect;
pub use termpix_core::input;
pub use termpix_core::raster::Pixels;

pub mod notice;
pub mod search;
pub mod sink;
mod swatches;
pub mod theme;
pub mod tiles;
mod width;

pub use swatches::Swatches;
pub use width::{grapheme_width, graphemes, str_width};

/// An image in an [`Images`] store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct ImageKey(u64);

impl ImageKey {
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// Straight-alpha RGBA8 pixels, row-major, `width * height * 4` bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Image {
    pub width: u32,
    pub height: u32,
    #[cfg_attr(feature = "serde", serde(with = "bytes"))]
    pub pixels: Pixels,
}

/// Pixels as one byte string on the wire, not a sequence of numbers.
#[cfg(feature = "serde")]
mod bytes {
    use super::Pixels;

    pub fn serialize<S: serde::Serializer>(v: &Pixels, s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(&**v, s)
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Pixels, D::Error> {
        let buf: serde_bytes::ByteBuf = serde::Deserialize::deserialize(d)?;
        Ok(buf.into_vec().into())
    }
}

/// A change to an [`Images`] store, for frontends mirroring it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum ImageUpdate {
    /// A new image, or new pixels (possibly another size) for an existing one.
    Set(ImageKey, Image),
    Remove(ImageKey),
}

/// The images a pane shows, with the changes since the last
/// [`Images::take_updates`].
#[derive(Debug, Default)]
pub struct Images {
    images: HashMap<ImageKey, Image>,
    next: u64,
    updates: Vec<ImageUpdate>,
}

impl Images {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, width: u32, height: u32, pixels: impl Into<Pixels>) -> ImageKey {
        let key = ImageKey(self.next);
        self.next += 1;
        self.set(key, width, height, pixels.into());
        key
    }

    /// Replace the pixels of an image (it may change size).
    pub fn replace(&mut self, key: ImageKey, width: u32, height: u32, pixels: impl Into<Pixels>) {
        if self.images.contains_key(&key) {
            self.set(key, width, height, pixels.into());
        }
    }

    fn set(&mut self, key: ImageKey, width: u32, height: u32, pixels: Pixels) {
        debug_assert_eq!(pixels.len(), width as usize * height as usize * 4);
        let image = Image { width, height, pixels };
        self.images.insert(key, image.clone());
        self.forget_update(key);
        self.updates.push(ImageUpdate::Set(key, image));
    }

    pub fn remove(&mut self, key: ImageKey) {
        if self.images.remove(&key).is_some() {
            self.forget_update(key);
            self.updates.push(ImageUpdate::Remove(key));
        }
    }

    /// Drop an earlier update of `key` not taken yet: only the latest of a
    /// key matters, and a frontend that takes them late (every client
    /// awaiting an acknowledgement) would otherwise get every frame of a
    /// moving image, pixels and all. Keys are never reused, so a `Set`
    /// never follows a `Remove` of its key.
    fn forget_update(&mut self, key: ImageKey) {
        self.updates.retain(|u| match u {
            ImageUpdate::Set(k, _) | ImageUpdate::Remove(k) => *k != key,
        });
    }

    pub fn get(&self, key: ImageKey) -> Option<&Image> {
        self.images.get(&key)
    }

    pub fn len(&self) -> usize {
        self.images.len()
    }

    pub fn is_empty(&self) -> bool {
        self.images.is_empty()
    }

    /// Every image, as updates that recreate the store from nothing (for a
    /// frontend that starts mirroring it late).
    pub fn snapshot(&self) -> Vec<ImageUpdate> {
        let mut keys: Vec<_> = self.images.keys().copied().collect();
        keys.sort();
        keys.into_iter().map(|k| ImageUpdate::Set(k, self.images[&k].clone())).collect()
    }

    /// The changes since the last call, in order.
    pub fn take_updates(&mut self) -> Vec<ImageUpdate> {
        std::mem::take(&mut self.updates)
    }
}

/// One image placed on screen: `src` (image pixels) shown at `dst` (screen
/// pixels, may extend past the edges; scaled when the sizes differ). Higher `z`
/// is drawn on top. `key` identifies the placement across frames, so a frontend
/// can move it instead of re-creating it; keys are unique within a frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Layer {
    pub key: u32,
    pub image: ImageKey,
    pub src: Rect,
    pub dst: Rect,
    pub z: i32,
}

impl Layer {
    /// The part of the layer inside `clip` (screen pixels), its source cropped
    /// to match (proportionally for scaled layers, rounded to whole pixels).
    pub fn clipped(&self, clip: &Rect) -> Option<Layer> {
        let vis = self.dst.intersect(clip)?;
        if vis == self.dst {
            return Some(*self);
        }
        let fx = self.src.w as f64 / self.dst.w.max(1) as f64;
        let fy = self.src.h as f64 / self.dst.h.max(1) as f64;
        let x0 = (self.src.x as f64 + (vis.x - self.dst.x) as f64 * fx).round() as i32;
        let y0 = (self.src.y as f64 + (vis.y - self.dst.y) as f64 * fy).round() as i32;
        let x1 = (self.src.x as f64 + (vis.right() - self.dst.x as i64) as f64 * fx).round() as i32;
        let y1 = (self.src.y as f64 + (vis.bottom() - self.dst.y as i64) as f64 * fy).round() as i32;
        let src = Rect::new(x0, y0, (x1 - x0).max(1) as u32, (y1 - y0).max(1) as u32);
        Some(Layer { src, dst: vis, ..*self })
    }
}

/// Mouse pointer shapes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Pointer {
    #[default]
    Default,
    /// Over something clickable (a link).
    Link,
    /// Over a border between panes side by side: drag sideways.
    ResizeColumns,
    /// Over a border between stacked panes: drag up or down.
    ResizeRows,
    /// Over what moves something (a floating pane's title edge).
    Move,
    /// Over a top-left or bottom-right corner: drag diagonally.
    ResizeNwse,
    /// Over a top-right or bottom-left corner.
    ResizeNesw,
}

/// Everything a pane shows at one moment.
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Frame {
    pub layers: Vec<Layer>,
    /// Text in cells (terminal panes), drawn above the layers. Cells outside
    /// every grid show the layers below.
    pub text: Vec<TextGrid>,
    /// Text cursor cell (column, row), shown where text is typed (a terminal
    /// pane, a prompt) so that input method preedit appears there.
    pub cursor: Option<(u16, u16)>,
    pub cursor_shape: CursorShape,
    pub pointer: Pointer,
    /// Window title.
    pub title: String,
    /// The panes shown, for frontends that draw no images (terminals without
    /// the kitty graphics protocol): where each is and whether it has images.
    pub regions: Vec<Region>,
    /// Text such frontends draw below `text`, where images would be (a PDF
    /// pane's "viewer disabled" line); the others ignore it.
    pub fallback_text: Vec<TextGrid>,
}

/// A pane of a frame (see [`Frame::regions`]).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Region {
    pub pane: u32,
    /// Its content, in cells.
    pub rect: Rect,
    pub kind: RegionKind,
    /// It shows images (a PDF pane always; a terminal pane once a program
    /// sent one that is on screen).
    pub images: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum RegionKind {
    Pdf,
    Terminal,
    Input,
}

/// A rectangle of text cells at (`col`, `row`) of the screen; every row has
/// the same number of cells.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct TextGrid {
    pub col: u16,
    pub row: u16,
    pub rows: Vec<Vec<Cell>>,
}

impl TextGrid {
    pub fn width(&self) -> u16 {
        self.rows.first().map_or(0, |r| r.len() as u16)
    }
}

/// One text cell. A wide character takes two cells: the second is a spacer
/// (`width` 0, empty text).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Cell {
    /// The grapheme; empty for a blank cell or a spacer.
    pub text: String,
    /// 1, 2 for a wide character, 0 for the spacer after one.
    pub width: u8,
    pub fg: Color,
    pub bg: Color,
    pub attrs: Attrs,
}

/// A text colour. Palette colours stay indices, so the user's terminal shows
/// them in its own theme.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Color {
    /// The terminal's default foreground or background.
    #[default]
    Default,
    /// An index into the 256-colour palette.
    Indexed(u8),
    Rgb([u8; 3]),
}

impl Cell {
    pub fn blank() -> Self {
        Self { width: 1, ..Default::default() }
    }

    /// A blank cell in this cell's colours.
    pub fn blanked(&self) -> Self {
        Self { text: String::new(), width: 1, ..self.clone() }
    }
}

/// After a row was cut or written over: a wide character without its
/// spacer, or a spacer without its character, becomes a blank cell (a wide
/// character in the last column would wrap, or scroll the screen).
pub fn mend_wide(row: &mut [Cell]) {
    for i in 0..row.len() {
        let lone_wide = row[i].width == 2 && row.get(i + 1).is_none_or(|n| n.width != 0);
        let lone_spacer = row[i].width == 0 && (i == 0 || row[i - 1].width != 2);
        if lone_wide || lone_spacer {
            row[i] = row[i].blanked();
        }
    }
}

/// Text attributes, as SGR knows them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Attrs {
    pub bold: bool,
    pub faint: bool,
    pub italic: bool,
    pub underline: Underline,
    pub blink: bool,
    pub inverse: bool,
    pub invisible: bool,
    pub strikethrough: bool,
    pub overline: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Underline {
    #[default]
    None,
    Single,
    Double,
    Curly,
    Dotted,
    Dashed,
}

/// How the text cursor looks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CursorShape {
    /// Whatever the user's terminal shows by default.
    #[default]
    Default,
    Block {
        blink: bool,
    },
    Underline {
        blink: bool,
    },
    Bar {
        blink: bool,
    },
}

/// What a frontend is good at, so panes can choose how to draw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Hints {
    /// Scaled layers are shown exactly where asked (a terminal compositing
    /// frames itself, or a GPU); otherwise they may snap to cells.
    pub exact_scaling: bool,
    /// New images reach the screen cheaply (shared memory, files, a GPU), so
    /// short-lived images are fine.
    pub fast_uploads: bool,
}

/// How a client that draws text itself (a GUI) should look: the colours
/// the scene leaves to the frontend (`Color::Default`, `Color::Indexed`)
/// and the font. `None` and missing palette entries: the client's own.
/// Terminal clients ignore it (their terminal decides).
#[derive(Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct Appearance {
    pub foreground: Option<[u8; 3]>,
    pub background: Option<[u8; 3]>,
    /// Colours of the first palette indices.
    pub palette: Vec<[u8; 3]>,
    /// The fonts, the first that is installed first, the rest as
    /// fallbacks for what it lacks (before the client's own).
    pub font: Vec<FontEntry>,
    /// Fonts tried first for wide (CJK) characters; empty: none.
    pub font_wide: Vec<FontEntry>,
    /// Whether a narrow character may be drawn into the next cell.
    pub glyph_overflow: GlyphOverflow,
}

/// Whether a character one cell wide is drawn into the next cell too, as
/// a Nerd Font icon whose picture is wider than its advance needs
/// (`o.guiglyphoverflow`; WezTerm's `allow_square_glyphs_to_overflow_width`).
/// The cells themselves stay as they are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum GlyphOverflow {
    /// Cut at its own cell.
    Never,
    /// Into the next cell when that is blank.
    #[default]
    BeforeSpace,
    /// Into the next cell whatever is there.
    Always,
}

/// A font of a list (`o.guifont`).
#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub struct FontEntry {
    pub family: String,
    /// In points; `None`: as [`base_points`] says.
    pub size: Option<f32>,
}

/// Points when no font names a size.
pub const DEFAULT_FONT_POINTS: f32 = 14.0;

/// The size of fonts that name none: that of the first font of `font`
/// (`o.guifont`), else [`DEFAULT_FONT_POINTS`].
pub fn base_points(font: &[FontEntry]) -> f32 {
    font.first().and_then(|f| f.size).unwrap_or(DEFAULT_FONT_POINTS)
}

/// What copied text is, as Vim's register types: characters, whole lines,
/// or a block (a rectangle, one line of it per line).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum CopyKind {
    #[default]
    Char,
    Line,
    Block,
}

impl CopyKind {
    pub fn name(self) -> &'static str {
        match self {
            CopyKind::Char => "char",
            CopyKind::Line => "line",
            CopyKind::Block => "block",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "char" => CopyKind::Char,
            "line" => CopyKind::Line,
            "block" => CopyKind::Block,
            _ => return None,
        })
    }
}

/// Something a frontend does on a pane's behalf, in the frontend's own
/// environment (its clipboard, its `DISPLAY`, its user's editor).
#[derive(Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
pub enum Effect {
    /// Put text on the clipboard.
    Copy(String),
    /// A pane copied text (pane to session, never sent to clients): the
    /// session records it in its copy history and puts it on the client's
    /// clipboard as `o.clipboard` says (doc/design/registers.md), and says
    /// so in a notice, `note` after the count (what was left out).
    Copied { text: String, kind: CopyKind, note: Option<String> },
    /// Read the client's clipboard (`primary`: the X11/Wayland primary
    /// selection), answered with `ClientMsg::Clipboard` carrying `ticket`.
    ReadClipboard { ticket: u64, primary: bool },
    /// Open an external link: with `command` (the URI appended), else the
    /// system handler (`xdg-open`, `open`).
    OpenUri { uri: String, command: Option<Vec<String>> },
    /// Paste what the client's clipboard holds (`primary`: the X11/Wayland
    /// primary selection), answered with `ClientMsg::Clipboard` carrying
    /// `ticket` (the text, or why there is none). The session holds the
    /// input that follows until then, so that it comes after the text.
    Paste { ticket: u64, primary: bool },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn halves_of_wide_characters_go_blank() {
        let c = |text: &str, width| Cell { text: text.into(), width, fg: Color::Indexed(2), ..Cell::default() };
        let mut row = vec![c("", 0), c("a", 1), c("数", 2), c("", 0), c("字", 2)];
        mend_wide(&mut row);
        let shown: Vec<_> = row.iter().map(|x| (x.text.as_str(), x.width)).collect();
        assert_eq!(shown, [("", 1), ("a", 1), ("数", 2), ("", 0), ("", 1)]);
        assert_eq!(row[4].fg, Color::Indexed(2), "the colours stay");
    }

    #[test]
    fn clipping_crops_the_source_to_match() {
        let l =
            Layer { key: 1, image: ImageKey(0), src: Rect::new(0, 0, 100, 50), dst: Rect::new(10, 10, 100, 50), z: 0 };
        assert_eq!(l.clipped(&Rect::new(0, 0, 500, 500)), Some(l));
        let c = l.clipped(&Rect::new(50, 0, 30, 30)).unwrap();
        assert_eq!((c.dst, c.src), (Rect::new(50, 10, 30, 20), Rect::new(40, 0, 30, 20)));
        assert!(l.clipped(&Rect::new(200, 0, 10, 10)).is_none());
        // Scaled 2x: the source shrinks by half.
        let s = Layer { src: Rect::new(0, 0, 50, 25), ..l };
        let c = s.clipped(&Rect::new(60, 10, 50, 50)).unwrap();
        assert_eq!((c.dst, c.src), (Rect::new(60, 10, 50, 50), Rect::new(25, 0, 25, 25)));
    }

    #[test]
    fn updates_mirror_the_store() {
        let mut images = Images::new();
        let a = images.add(1, 1, vec![1, 2, 3, 4]);
        let b = images.add(1, 1, vec![5, 6, 7, 8]);
        images.replace(a, 2, 1, vec![0; 8]);
        images.remove(b);
        images.remove(b);
        images.replace(b, 1, 1, vec![0; 4]);
        let updates = images.take_updates();
        assert_eq!(updates.len(), 2, "{updates:?}");
        assert!(matches!(&updates[0], ImageUpdate::Set(k, img) if *k == a && img.width == 2));
        assert_eq!(updates[1], ImageUpdate::Remove(b));
        assert!(images.take_updates().is_empty());
        assert_eq!(images.len(), 1);
        assert_eq!(images.get(a).unwrap().pixels.len(), 8);
    }

    #[test]
    fn untaken_updates_keep_only_the_latest_of_each_image() {
        let mut images = Images::new();
        let a = images.add(1, 1, vec![0; 4]);
        let b = images.add(1, 1, vec![0; 4]);
        for i in 0..100u8 {
            images.replace(a, 1, 1, vec![i; 4]);
        }
        let c = images.add(1, 1, vec![9; 4]);
        let updates = images.take_updates();
        let keys: Vec<_> = updates
            .iter()
            .map(|u| match u {
                ImageUpdate::Set(k, _) | ImageUpdate::Remove(k) => *k,
            })
            .collect();
        assert_eq!(keys, [b, a, c], "the other images and the order stay");
        assert!(matches!(&updates[1], ImageUpdate::Set(_, img) if img.pixels[0] == 99), "the latest pixels");

        images.replace(b, 1, 1, vec![1; 4]);
        images.remove(b);
        assert_eq!(images.take_updates(), [ImageUpdate::Remove(b)], "a removal drops the replacement before it");
    }
}
