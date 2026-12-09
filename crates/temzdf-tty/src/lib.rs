//! The terminal frontend: shows a pane's scene (`temzdf-scene` images and
//! frames) through termpix. [`Presenter`] mirrors the image store into a
//! [`Compositor`] and maps layers; [`Screen`] turns a [`Frame`] into the bytes
//! for the terminal (title, images, text cursor); [`pointer_sequence`] and
//! [`copy_sequence`] cover the pointer shape and the clipboard.

use std::collections::HashMap;
use std::io;

mod frontend;
mod notices;
mod text;
pub use frontend::{Input, Presented, TtyFrontend};
pub use text::{TextScreen, Wanted};

use temzdf_scene::{CursorShape, Frame, ImageKey, ImageUpdate, Images, Layer, Pointer, TextGrid};
use termpix::compositor::{self, Compositor, ImageId};

#[derive(Debug, Default)]
pub struct Presenter {
    ids: HashMap<ImageKey, ImageId>,
}

impl Presenter {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply the store's changes since the last call to the compositor.
    pub fn sync(&mut self, comp: &mut Compositor, images: &mut Images) {
        self.apply(comp, images.take_updates());
    }

    /// Apply changes of an image store kept elsewhere (another process).
    pub fn apply(&mut self, comp: &mut Compositor, updates: Vec<ImageUpdate>) {
        for update in updates {
            match update {
                ImageUpdate::Set(key, img) => match self.ids.get(&key) {
                    Some(&id) => comp.replace_image(id, img.width, img.height, img.pixels),
                    None => {
                        let id = comp.add_image(img.width, img.height, img.pixels);
                        self.ids.insert(key, id);
                    }
                },
                ImageUpdate::Remove(key) => {
                    if let Some(id) = self.ids.remove(&key) {
                        comp.remove_image(id);
                    }
                }
            }
        }
    }

    /// Compositor layers for scene layers (after [`Presenter::sync`]). Layers
    /// whose image is unknown are skipped.
    pub fn layers(&self, layers: &[Layer]) -> Vec<compositor::Layer> {
        layers
            .iter()
            .filter_map(|l| {
                let image = *self.ids.get(&l.image)?;
                Some(compositor::Layer { key: l.key, image, src: l.src, dst: l.dst, z: l.z })
            })
            .collect()
    }
}

/// What was last written to the terminal besides images.
#[derive(Debug, Default)]
pub struct Screen {
    out: Vec<u8>,
    title: String,
    cursor: Option<(u16, u16)>,
    shape: CursorShape,
    text: TextScreen,
    /// Screen size the text was written for.
    size: (u16, u16),
}

impl Screen {
    pub fn new() -> Self {
        Self::default()
    }

    /// The bytes for one frame: the window title when it changed, the
    /// compositor's commands with the text cells that changed, and the text
    /// cursor (shown only where text is typed, where IME preedit follows it).
    /// Empty when nothing changed.
    pub fn render(&mut self, frame: &Frame, presenter: &Presenter, comp: &mut Compositor) -> io::Result<&[u8]> {
        self.out.clear();
        self.title(frame);
        let g = comp.geometry();
        if (g.cols, g.rows) != self.size {
            // The terminal may have reflowed or dropped our text: start clean.
            self.size = (g.cols, g.rows);
            self.text.resize(g.cols, g.rows);
            self.out.extend_from_slice(b"\x1b[2J");
        }
        let want = self.text.wanted(&frame.text);
        let before = self.text.clear_gone(&want);
        let text = &mut self.text;
        let (shape, shown) = (&mut self.shape, &mut self.cursor);
        comp.present_with(
            &presenter.layers(&frame.layers),
            &before,
            |placed| {
                text.redraw_wide(placed);
                let mut out = text.render(&want);
                // Placing images and writing text move the cursor.
                let moved = !out.is_empty() || !placed.is_empty() || !before.is_empty();
                out.extend(cursor(shape, shown, frame, moved));
                out
            },
            &mut self.out,
        )?;
        Ok(&self.out)
    }

    /// Like [`Screen::render`], but leaves the images as they are: for a
    /// frame whose images have to wait (the frame-rate cap) while its text
    /// (a shell echoing keys) should not. `None` when text and images must
    /// change together: a new screen size.
    pub fn render_text(&mut self, frame: &Frame, comp: &mut Compositor) -> Option<&[u8]> {
        let g = comp.geometry();
        if (g.cols, g.rows) != self.size {
            return None;
        }
        let want = self.text.wanted(&frame.text);
        self.out.clear();
        self.title(frame);
        let mut text = self.text.render(&want);
        let moved = !text.is_empty();
        text.extend(cursor(&mut self.shape, &mut self.cursor, frame, moved));
        comp.present_text(&text, &mut self.out);
        Some(&self.out)
    }

    /// The bytes for one frame on a terminal without images: its text over
    /// `under` (its fallback text) and under `over` (the client's own
    /// messages), and the cursor; no graphics commands at all.
    pub fn render_plain(
        &mut self,
        frame: &Frame,
        under: &[TextGrid],
        over: &[TextGrid],
        comp: &mut Compositor,
    ) -> &[u8] {
        self.out.clear();
        self.title(frame);
        let g = comp.geometry();
        let mut text = Vec::new();
        if (g.cols, g.rows) != self.size {
            self.size = (g.cols, g.rows);
            self.text.resize(g.cols, g.rows);
            text.extend_from_slice(b"\x1b[2J");
        }
        let want = self.text.wanted(under.iter().chain(&frame.text).chain(over));
        text.extend(self.text.clear_gone(&want));
        text.extend(self.text.render(&want));
        let moved = !text.is_empty();
        text.extend(cursor(&mut self.shape, &mut self.cursor, frame, moved));
        comp.present_text(&text, &mut self.out);
        &self.out
    }

    fn title(&mut self, frame: &Frame) {
        if frame.title != self.title {
            // Control characters would end the OSC early.
            let clean: String = frame.title.chars().filter(|c| !c.is_control()).collect();
            self.out.extend_from_slice(format!("\x1b]2;{clean}\x1b\\").as_bytes());
            self.title = frame.title.clone();
        }
    }
}

/// The text cursor's shape, place and visibility for `frame`, after what
/// `moved` it (text written, images placed): the cursor goes back. Written
/// inside the frame's synchronized update, so the terminal never draws it
/// where the text was written (a program rewriting the line above its
/// prompt made it blink at the end of that line).
fn cursor(shape: &mut CursorShape, shown: &mut Option<(u16, u16)>, frame: &Frame, moved: bool) -> Vec<u8> {
    let mut out = Vec::new();
    if frame.cursor_shape != *shape {
        let n = match frame.cursor_shape {
            CursorShape::Default => 0,
            CursorShape::Block { blink } => 2 - blink as u8,
            CursorShape::Underline { blink } => 4 - blink as u8,
            CursorShape::Bar { blink } => 6 - blink as u8,
        };
        out.extend_from_slice(format!("\x1b[{n} q").as_bytes());
        *shape = frame.cursor_shape;
    }
    if frame.cursor != *shown {
        match frame.cursor {
            Some((col, row)) => out.extend_from_slice(format!("\x1b[{};{}H\x1b[?25h", row + 1, col + 1).as_bytes()),
            None => out.extend_from_slice(b"\x1b[?25l"),
        }
        *shown = frame.cursor;
    } else if let Some((col, row)) = frame.cursor
        && moved
    {
        out.extend_from_slice(format!("\x1b[{};{}H", row + 1, col + 1).as_bytes());
    }
    out
}

/// OSC 22: set the mouse pointer shape.
pub fn pointer_sequence(pointer: Pointer) -> Vec<u8> {
    let name = match pointer {
        Pointer::Default => "default",
        Pointer::Link => "pointer",
        Pointer::ResizeColumns => "ew-resize",
        Pointer::ResizeRows => "ns-resize",
        Pointer::Move => "move",
        Pointer::ResizeNwse => "nwse-resize",
        Pointer::ResizeNesw => "nesw-resize",
    };
    format!("\x1b]22;{name}\x1b\\").into_bytes()
}

/// OSC 52: put `text` on the clipboard.
pub fn copy_sequence(text: &str) -> Vec<u8> {
    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(text.as_bytes());
    format!("\x1b]52;c;{b64}\x1b\\").into_bytes()
}

/// OSC 52 query: ask the terminal for its clipboard (`primary`: the primary
/// selection).
pub fn clipboard_query(primary: bool) -> Vec<u8> {
    format!("\x1b]52;{};?\x1b\\", if primary { 'p' } else { 'c' }).into_bytes()
}

/// The text of an OSC 52 answer's body (`52;c;BASE64`).
pub fn clipboard_reply(body: &[u8]) -> Result<String, String> {
    use base64::Engine;
    let body = std::str::from_utf8(body).map_err(|_| "the terminal's clipboard answer is not text".to_owned())?;
    let data = body.splitn(3, ';').nth(2).ok_or("the terminal's clipboard answer has no data")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data.trim())
        .map_err(|e| format!("the terminal's clipboard answer: {e}"))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use temzdf_scene::{Cell, TextGrid};
    use termpix::compositor::Backend;
    use termpix::geom::{CellSize, Geometry};
    use termpix::graphics::Medium;

    #[test]
    fn screen_writes_title_and_cursor_only_when_they_change() {
        let g = Geometry { cols: 10, rows: 5, cell: CellSize { width: 8, height: 16 } };
        let mut comp = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, g);
        let mut images = Images::new();
        let mut presenter = Presenter::new();
        let key = images.add(1, 1, vec![255; 4]);
        presenter.sync(&mut comp, &mut images);
        let layer = Layer {
            key: 1,
            image: key,
            src: termpix::geom::Rect::new(0, 0, 1, 1),
            dst: termpix::geom::Rect::new(0, 0, 8, 8),
            z: 0,
        };
        let mut frame =
            Frame { layers: vec![layer], cursor: Some((2, 3)), title: "a\x07b".into(), ..Default::default() };
        let mut screen = Screen::new();
        let first = String::from_utf8_lossy(screen.render(&frame, &presenter, &mut comp).unwrap()).into_owned();
        assert!(first.starts_with("\x1b]2;ab\x1b\\"), "title without control characters: {first:?}");
        assert!(first.contains("a=T") || first.contains("a=t"), "the image: {first:?}");
        assert!(first.contains("\x1b[4;3H\x1b[?25h\x1b[?2026l"), "cursor shown, inside the update: {first:?}");
        assert!(screen.render(&frame, &presenter, &mut comp).unwrap().is_empty(), "nothing changed");
        frame.cursor = None;
        let hidden = String::from_utf8_lossy(screen.render(&frame, &presenter, &mut comp).unwrap()).into_owned();
        assert!(hidden.starts_with("\x1b[?2026h\x1b[?25l\x1b[?2026l"), "{hidden:?}");
    }

    #[test]
    fn plain_frames_are_text_over_the_fallback_and_under_messages() {
        let g = Geometry { cols: 10, rows: 3, cell: CellSize { width: 8, height: 16 } };
        let mut comp = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, g);
        let row = |col: u16, row: u16, s: &str| TextGrid {
            col,
            row,
            rows: vec![s.chars().map(|c| Cell { text: c.to_string(), width: 1, ..Cell::default() }).collect()],
        };
        let image = Images::new().add(1, 1, vec![255; 4]);
        let layer = Layer {
            key: 1,
            image,
            src: termpix::geom::Rect::new(0, 0, 1, 1),
            dst: termpix::geom::Rect::new(0, 0, 8, 8),
            z: 0,
        };
        let frame = Frame {
            layers: vec![layer],
            text: vec![row(0, 0, "text")],
            fallback_text: vec![row(0, 0, "under-----"), row(0, 1, "fallback")],
            ..Default::default()
        };
        let mut screen = Screen::new();
        let out =
            String::from_utf8_lossy(screen.render_plain(&frame, &frame.fallback_text, &[row(6, 2, "msg")], &mut comp))
                .into_owned();
        assert!(!out.contains("\x1b_G"), "no graphics: {out:?}");
        assert!(out.starts_with("\x1b[?2026h\x1b[2J"), "a clean start: {out:?}");
        // The frame's text wins over the fallback, the messages over both.
        assert!(out.contains("text") && out.contains("fallback") && out.contains("msg"), "{out:?}");
        assert!(out.contains("textr-----"), "the fallback under the text: {out:?}");
        assert!(screen.render_plain(&frame, &frame.fallback_text, &[row(6, 2, "msg")], &mut comp).is_empty());
        // The message gone: its cells are cleared.
        let out =
            String::from_utf8_lossy(screen.render_plain(&frame, &frame.fallback_text, &[], &mut comp)).into_owned();
        assert!(out.contains("\x1b[3;7H"), "{out:?}");
    }

    #[test]
    fn text_goes_out_alone_while_images_wait() {
        let g = Geometry { cols: 10, rows: 5, cell: CellSize { width: 8, height: 16 } };
        let mut comp = Compositor::new(Backend::composited(), Medium::Direct { compress: false }, g);
        let mut images = Images::new();
        let mut presenter = Presenter::new();
        let key = images.add(1, 1, vec![255; 4]);
        presenter.sync(&mut comp, &mut images);
        let layer = |x| Layer {
            key: 1,
            image: key,
            src: termpix::geom::Rect::new(0, 0, 1, 1),
            dst: termpix::geom::Rect::new(x, 0, 8, 8),
            z: 0,
        };
        let text = |s: &str| {
            let cell = Cell { text: s.into(), width: 1, ..Cell::default() };
            vec![TextGrid { col: 0, row: 1, rows: vec![vec![cell]] }]
        };
        let mut frame = Frame { layers: vec![layer(0)], text: text("a"), ..Default::default() };
        let mut screen = Screen::new();
        assert!(screen.render_text(&frame, &mut comp).is_none(), "the first frame writes everything");
        screen.render(&frame, &presenter, &mut comp).unwrap();
        // The image moved and the text changed: the text alone, no graphics.
        frame.layers = vec![layer(8)];
        frame.text = text("b");
        let alone = String::from_utf8_lossy(screen.render_text(&frame, &mut comp).unwrap()).into_owned();
        assert!(alone.contains('b') && !alone.contains("\x1b_G"), "{alone:?}");
        // Later the images catch up, without writing the text again.
        let rest = String::from_utf8_lossy(screen.render(&frame, &presenter, &mut comp).unwrap()).into_owned();
        assert!(rest.contains("\x1b_G") && !rest.contains('b'), "{rest:?}");
    }

    #[test]
    fn text_that_goes_is_blanked_before_the_images_and_wide_text_after_them() {
        // WezTerm draws an image over a wide character in both its halves, and
        // drops the wide characters (and the image under text) where it places
        // one: the screen's image is sent again when a float opens over text.
        let g = Geometry { cols: 10, rows: 5, cell: CellSize { width: 8, height: 16 } };
        let mut comp = Compositor::new(Backend::composited(), Medium::Direct { compress: false }, g);
        let mut images = Images::new();
        let mut presenter = Presenter::new();
        let key = images.add(1, 1, vec![255; 4]);
        presenter.sync(&mut comp, &mut images);
        let layer = |x| Layer {
            key: 1,
            image: key,
            src: termpix::geom::Rect::new(0, 0, 1, 1),
            dst: termpix::geom::Rect::new(x, 0, 8, 8),
            z: 0,
        };
        let wide = |t: &str| Cell { text: t.into(), width: 2, ..Cell::default() };
        let spacer = Cell { width: 0, ..Cell::default() };
        let row = vec![wide("い"), spacer.clone(), wide("ろ"), spacer];
        let mut frame = Frame {
            layers: vec![layer(0)],
            text: vec![TextGrid { col: 0, row: 0, rows: vec![row] }],
            ..Default::default()
        };
        let mut screen = Screen::new();
        screen.render(&frame, &presenter, &mut comp).unwrap();
        // A float over ろ: its cells lose their text, and the image changes.
        frame.layers = vec![layer(8)];
        frame.text[0].rows[0].truncate(2);
        let out = String::from_utf8_lossy(screen.render(&frame, &presenter, &mut comp).unwrap()).into_owned();
        let image = out.find("\x1b_G").expect("the image is sent again");
        let blank = out.find("\x1b[1;3H  ").expect("ろ blanked");
        let again = out.rfind('い').expect("い written again");
        assert!(blank < image && image < again, "{out:?}");
    }

    #[test]
    fn the_cursor_never_shows_where_the_text_was_written() {
        // A program rewriting the line above its prompt (a progress line):
        // the terminal may draw whenever it is not inside a synchronized
        // update, and the cursor blinked at the end of that line.
        let g = Geometry { cols: 20, rows: 3, cell: CellSize { width: 8, height: 16 } };
        let mut comp = Compositor::new(Backend::Layered, Medium::Direct { compress: false }, g);
        let presenter = Presenter::new();
        let line = |s: &str| s.chars().map(|c| Cell { text: c.to_string(), width: 1, ..Cell::default() }).collect();
        let frame = |first: &str| Frame {
            text: vec![TextGrid { col: 0, row: 0, rows: vec![line(first), line("input> ")] }],
            cursor: Some((7, 1)),
            ..Default::default()
        };
        let mut screen = Screen::new();
        let mut term = termpix::mock::MockTerminal::new(g, [0, 0, 0, 255]);
        term.feed(b"\x1b[?25l");
        term.feed(screen.render(&frame("line 1"), &presenter, &mut comp).unwrap());
        term.take_shown_cursors();
        for i in 0..3 {
            term.feed(screen.render(&frame(&format!("line 1: {i}")), &presenter, &mut comp).unwrap());
        }
        assert_eq!(term.text_rows()[0], "line 1: 2");
        assert_eq!(term.take_shown_cursors(), [] as [(u32, u32); 0], "only at the prompt, where it was");
        // The same for text sent ahead of a frame's images.
        for i in 3..6 {
            term.feed(screen.render_text(&frame(&format!("line 1: {i}")), &mut comp).unwrap());
        }
        assert_eq!(term.text_rows()[0], "line 1: 5");
        assert_eq!(term.take_shown_cursors(), [] as [(u32, u32); 0], "text alone");
    }

    #[test]
    fn clipboard_queries_and_answers() {
        assert_eq!(clipboard_query(false), b"\x1b]52;c;?\x1b\\");
        assert_eq!(clipboard_query(true), b"\x1b]52;p;?\x1b\\");
        assert_eq!(clipboard_reply(b"52;c;aGVsbG8K"), Ok("hello\n".to_owned()));
        assert_eq!(clipboard_reply(b"52;c;"), Ok(String::new()));
        assert!(clipboard_reply(b"52;c;!!").is_err());
        assert!(clipboard_reply(b"52").is_err());
    }

    #[test]
    fn pointer_and_clipboard_sequences() {
        assert_eq!(pointer_sequence(Pointer::Link), b"\x1b]22;pointer\x1b\\");
        assert_eq!(pointer_sequence(Pointer::ResizeRows), b"\x1b]22;ns-resize\x1b\\");
        assert_eq!(pointer_sequence(Pointer::ResizeNesw), b"\x1b]22;nesw-resize\x1b\\");
        assert_eq!(copy_sequence("hi"), b"\x1b]52;c;aGk=\x1b\\");
    }
}
