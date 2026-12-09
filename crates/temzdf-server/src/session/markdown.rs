//! Markdown viewer panes (`doc/design/markdown-viewer.md`). A document is
//! read once per file and shared by the panes on it; its text mode is
//! drawn into `nomodifiable` text buffers, one per width the panes on it
//! have, so panes of one width share a buffer and a pane that changes
//! width moves to another (keeping its place by the source line). Those
//! drawings are internal: the buffer scripts see, in either mode, is the
//! document (`Session::kind_buffer`).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use temzdf_markdown::{Deco, Document, Rendered};
use temzdf_mdview::{Strip, StripJob, StripKey};
use temzdf_protocol::script::ScriptValue;
use temzdf_scene::Effect;
use temzdf_scene::tiles::{self, TileCache, Want, WorkPool};
use temzdf_texteditor::{MarkSpec, Text};

use super::text::TextView;
use super::{BufferId, Kind, Outcome, PaneId, Session, SessionEvent, Spot};

pub(super) type MdId = u32;

/// Bytes of painted strips a document keeps (32 strips of a 1800 pixel
/// wide page, about).
const STRIP_BUDGET: usize = 64 << 20;

/// Files a viewer pane remembers to go back to (`markdown.back`), as a PDF
/// pane remembers places: the oldest go.
pub(super) const HISTORY_LIMIT: usize = 100;

/// A Markdown file shown in panes.
pub(super) struct MdDoc {
    pub path: PathBuf,
    pub name: String,
    pub doc: Document,
    /// The text it was read from (lines map through a diff on a reload).
    source: String,
    /// The text mode drawn at each width a pane has.
    pub renders: Vec<MdRender>,
    /// Its code blocks highlighted, once for all the widths (and again on
    /// a reload only when changed).
    pub highlights: temzdf_markdown::HighlightCache,
    /// The file's modification time when read.
    mtime: Option<std::time::SystemTime>,
    /// Its images read so far (by the URL or path written): their ids in
    /// the session's loaded images.
    pub(super) images: std::collections::HashMap<String, u64>,
    /// Remote images fetched (`markdown.loadRemoteImages`), for the
    /// graphics mode's pages.
    pub(super) fetched: std::collections::HashMap<String, std::sync::Arc<Vec<u8>>>,
    /// Its images decoded for the graphics mode's pages, once for all of
    /// them.
    pub(super) decoded: temzdf_mdview::ImageCache,
    /// The graphics mode's HTML (made when a page first needs it, again
    /// only when the source changed: fetched images reach pages apart).
    body: Option<String>,
    /// HTML bodies made so far (for tests).
    #[cfg(test)]
    pub bodies: usize,
    /// The graphics mode laid out for each width and zoom panes have.
    pub pages: Vec<temzdf_mdview::Page>,
    /// Pages laid out so far (for tests).
    #[cfg(test)]
    pub layouts: usize,
    /// The pages' painted strips (and those being painted), shared by the
    /// panes on them.
    pub strips: TileCache<StripKey>,
    /// The source line at the top of its last pane when no pane showed it
    /// any more: where it shows again (`md_open_doc`).
    pub hidden_line: Option<usize>,
    _watcher: Option<temzdf_watchfs::FileWatcher>,
}

impl MdDoc {
    /// The page laid out at `key` (width, zoom), if made.
    pub fn page(&self, key: (u32, f32)) -> Option<&temzdf_mdview::Page> {
        self.pages.iter().find(|p| (p.width, p.zoom) == key)
    }

    /// The page at `key`, laid out now if it was not.
    pub fn page_mut(&mut self, key: (u32, f32)) -> Option<&mut temzdf_mdview::Page> {
        if let Some(i) = self.pages.iter().position(|p| (p.width, p.zoom) == key) {
            return self.pages.get_mut(i);
        }
        let body = self.body.get_or_insert_with(|| {
            #[cfg(test)]
            {
                self.bodies += 1;
            }
            temzdf_markdown::html::body(&self.doc, &temzdf_mdview::math::svg)
        });
        let dir = self.path.parent().unwrap_or(Path::new("/"));
        let fetched: temzdf_mdview::Fetched = std::sync::Arc::new(self.fetched.clone());
        self.pages.push(temzdf_mdview::Page::new(body, dir, key.0, 1000, key.1, fetched, &self.decoded));
        #[cfg(test)]
        {
            self.layouts += 1;
        }
        self.pages.last_mut()
    }

    /// The page at `key` (laid out now if it was not) and the strips.
    pub fn page_and_strips(&mut self, key: (u32, f32)) -> Option<(&mut temzdf_mdview::Page, &mut TileCache<StripKey>)> {
        self.page_mut(key)?;
        let i = self.pages.iter().position(|p| (p.width, p.zoom) == key)?;
        Some((&mut self.pages[i], &mut self.strips))
    }

    /// These pages go, and their strips.
    fn drop_pages(&mut self, gone: Vec<temzdf_mdview::Page>, images: &mut temzdf_scene::Images) {
        let ids: Vec<_> = gone.iter().map(|p| p.id).collect();
        self.strips.drop_tiles(images, |k| ids.contains(&k.page));
    }

    /// Pages laid out again (its images changed), from the same HTML.
    fn relayout(&mut self, images: &mut temzdf_scene::Images) {
        let gone = std::mem::take(&mut self.pages);
        self.drop_pages(gone, images);
    }
}

pub(super) struct MdRender {
    pub width: usize,
    pub buf: BufferId,
    pub drawn: Rendered,
}

/// Math as text for the text mode (libtexprintf).
fn math(tex: &str) -> Option<Vec<String>> {
    libtexprintf::render(tex)
}

fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "markdown"))
}

impl Session {
    pub(super) fn markdown_command(
        &mut self,
        name: &str,
        args: &[ScriptValue],
        now: Instant,
    ) -> Option<Result<(ScriptValue, Outcome), String>> {
        let opts = args.iter().find(|v| matches!(v, ScriptValue::Map(_)));
        let pane_opt = |i: usize| -> PaneId {
            args.get(i)
                .and_then(ScriptValue::as_num)
                .or_else(|| opts.and_then(|o| o.get("pane")).and_then(ScriptValue::as_num))
                .map_or(self.focus(), |p| p as PaneId)
        };
        Some(match name {
            "markdown.open" => (|| {
                let path = args.first().and_then(ScriptValue::as_str).ok_or("markdown.open: which file?")?;
                let spot = match opts.and_then(|o| o.get("pane")).and_then(ScriptValue::as_num) {
                    Some(p) => Spot::Replace(p as PaneId),
                    None => self.next_spot(),
                };
                let pane = self.md_open(Path::new(path), spot)?;
                Ok((ScriptValue::Num(pane as f64), Outcome::Redraw))
            })(),
            "markdown.follow" => {
                let pane = pane_opt(0);
                (|| {
                    let at = self.md_cursor(pane).ok_or("markdown.follow: not a Markdown viewer")?;
                    let followed = self.md_follow_at(pane, at)?;
                    Ok((ScriptValue::Bool(followed), Outcome::Redraw))
                })()
            }
            "markdown.back" => {
                let pane = pane_opt(0);
                self.md_back(pane).map(|b| (ScriptValue::Bool(b), Outcome::Redraw))
            }
            "markdown.goto" => {
                let pane = pane_opt(1);
                (|| {
                    let anchor = args.first().and_then(ScriptValue::as_str).ok_or("markdown.goto: which anchor?")?;
                    self.md_goto(pane, anchor)?;
                    Ok((ScriptValue::Null, Outcome::Redraw))
                })()
            }
            "markdown.set-mode" => {
                let pane = pane_opt(1);
                (|| {
                    let mode = args.first().and_then(ScriptValue::as_str).ok_or("markdown.setMode: which mode?")?;
                    self.md_set_mode(pane, mode)?;
                    Ok((ScriptValue::Null, Outcome::Redraw))
                })()
            }
            "markdown.mode" => {
                let pane = pane_opt(0);
                Ok((self.md_mode(pane).map_or(ScriptValue::Null, |m| ScriptValue::Str(m.into())), Outcome::None))
            }
            "markdown.copy" | "markdown.clear-selection" => {
                let pane = pane_opt(0);
                let Some((p, page)) = self.md_graphics(pane) else {
                    return Some(Err(format!("{name}: not a Markdown viewer in its graphics mode")));
                };
                let had = if name == "markdown.copy" { p.copy_selection(page) } else { p.clear_selection() };
                let out = self.md_requests(pane);
                Ok((ScriptValue::Bool(had), out.merge(Outcome::Redraw)))
            }
            "markdown.scroll"
            | "markdown.page"
            | "markdown.top"
            | "markdown.bottom"
            | "markdown.zoom"
            | "markdown.search-next" => {
                let numeric = matches!(name, "markdown.scroll" | "markdown.page" | "markdown.search-next");
                let pane = pane_opt(if numeric || name == "markdown.zoom" { 1 } else { 0 });
                let n = args.first().and_then(ScriptValue::as_num).unwrap_or(1.0);
                let row = f64::from(self.geometry.cell.height);
                if name == "markdown.zoom" {
                    let dir = match args.first().and_then(ScriptValue::as_str) {
                        Some("in") => 1,
                        Some("out") => -1,
                        Some("reset") => 0,
                        _ => return Some(Err("markdown.zoom: in, out or reset?".into())),
                    };
                    return Some(self.md_zoom(pane, dir, 1).map(|()| (ScriptValue::Null, Outcome::Redraw)));
                }
                let Some((p, page)) = self.md_graphics(pane) else {
                    return Some(Err(format!("{name}: not a Markdown viewer in its graphics mode")));
                };
                let result = match name {
                    "markdown.scroll" => {
                        p.scroll_by(page, n * row, now);
                        ScriptValue::Null
                    }
                    "markdown.page" => {
                        p.page_by(page, n, now);
                        ScriptValue::Null
                    }
                    "markdown.top" => {
                        p.glide_to(page, 0.0, now);
                        ScriptValue::Null
                    }
                    "markdown.bottom" => {
                        p.glide_to(page, f64::MAX, now);
                        ScriptValue::Null
                    }
                    _ => ScriptValue::Bool(p.search_next(page, if n < 0.0 { -1 } else { 1 })),
                };
                let _ = self.md_requests(pane);
                Ok((result, Outcome::Redraw))
            }
            "markdown.load-remote-images" => {
                let pane = pane_opt(0);
                self.md_load_remote(pane).map(|n| (ScriptValue::Num(n as f64), Outcome::None))
            }
            "markdown.outline" => {
                let pane = pane_opt(0);
                (|| {
                    let md = self.md_of_pane(pane).ok_or("markdown.outline: not a Markdown viewer")?;
                    let list = self.md_docs[&md]
                        .doc
                        .headings
                        .iter()
                        .map(|h| {
                            ScriptValue::map([
                                ("level", ScriptValue::Num(f64::from(h.level))),
                                ("text", ScriptValue::Str(h.text.clone())),
                                ("anchor", ScriptValue::Str(h.anchor.clone())),
                                ("line", ScriptValue::Num(h.lines.start as f64)),
                            ])
                        })
                        .collect();
                    Ok((ScriptValue::List(list), Outcome::None))
                })()
            }
            _ => return None,
        })
    }

    /// Hand a frame's strips to paint (from every viewer, most urgent
    /// first) to the threads; strips asked for twice are painted once.
    /// Strips over each document's budget go.
    pub(super) fn md_dispatch(&mut self, wants: Vec<Want<StripJob>>) {
        if wants.is_empty() && self.md_pool.is_none() {
            return;
        }
        if self.md_pool.is_none() {
            let events = self.events.clone();
            match WorkPool::new(
                "temzdf-markdown",
                tiles::default_threads(),
                Arc::new(move |s| events(SessionEvent::MarkdownStrip(s))),
            ) {
                Ok(pool) => self.md_pool = Some(pool),
                Err(e) => {
                    self.message(&format!("markdown: no threads to paint with: {e}"));
                    return;
                }
            }
        }
        let docs = &mut self.md_docs;
        let wants = tiles::claim(wants, |j| docs.get_mut(&j.tag).is_none_or(|d| d.strips.mark_in_flight(j.key)));
        let dropped = self.md_pool.as_ref().map(|p| p.replace_wanted(wants)).unwrap_or_default();
        for (md, key) in dropped {
            if let Some(d) = self.md_docs.get_mut(&md) {
                d.strips.cancelled(key);
            }
        }
        for d in self.md_docs.values_mut() {
            d.strips.evict(&mut self.images);
        }
    }

    /// A strip was painted: shown, unless its page went meanwhile.
    pub(super) fn md_strip_painted(&mut self, s: Strip) -> Outcome {
        let Some(d) = self.md_docs.get_mut(&s.tag) else { return Outcome::None };
        if !d.pages.iter().any(|p| p.id == s.key.page) {
            d.strips.cancelled(s.key);
            return Outcome::None;
        }
        if d.strips.rendered(&mut self.images, s.key, s.width, s.rows, s.pixels) {
            Outcome::Redraw
        } else {
            Outcome::None
        }
    }

    /// Open `path` in the viewer at `spot`; returns the pane.
    pub(super) fn md_open(&mut self, path: &Path, spot: Spot) -> Result<PaneId, String> {
        let md = self.md_doc(path)?;
        self.md_open_doc(md, spot)
    }

    /// Open document `md` in the viewer at `spot` (`showBuffer` too);
    /// returns the pane. A hidden document shows where its last pane was.
    pub(super) fn md_open_doc(&mut self, md: MdId, spot: Spot) -> Result<PaneId, String> {
        let hidden_line = if self.shown(md) { None } else { self.md_docs.get(&md).and_then(|d| d.hidden_line) };
        // A width to start with; the pane's own once it is laid out
        // (`md_fit`).
        let width = match spot {
            Spot::Replace(p) => self.panes.get(&p).map_or(80, |e| e.content().w as usize),
            _ => self.geometry.cols as usize,
        };
        let buf = self.md_buffer(md, width.max(1));
        // A viewer goes on in its mode; others as the option says.
        let graphics = match spot {
            Spot::Replace(p) if self.md_mode(p).is_some() => self.md_mode(p) == Some("graphics"),
            _ => self.options.markdownmode == "graphics",
        };
        // (Laying the pane out fits the drawing to its width.)
        let pane = self.add_pane(buf, spot)?.expect("a drawing shows at once");
        // (The graphics mode takes the text mode's line.)
        if let Some(line) = hidden_line {
            self.md_place_text(pane, line);
        }
        if graphics {
            self.md_set_mode(pane, "graphics")?;
        }
        Ok(pane)
    }

    /// Lay `md`'s pages out again after `change`, its graphics panes at the
    /// same source lines.
    fn md_relayout_keeping_place(&mut self, md: MdId, change: impl FnOnce(&mut MdDoc)) {
        let tops: Vec<(PaneId, usize)> = self
            .panes
            .iter()
            .filter_map(|(&id, e)| match &e.kind {
                Kind::Markdown { pane, doc } if *doc == md => {
                    self.md_docs.get(&md)?.page(pane.page_key()).map(|p| (id, pane.top_line(p)))
                }
                _ => None,
            })
            .collect();
        let Some(d) = self.md_docs.get_mut(&md) else { return };
        change(d);
        d.relayout(&mut self.images);
        for (id, line) in tops {
            if let Some((pane, page)) = self.md_graphics(id) {
                pane.show_line(page, line);
            }
        }
    }

    /// Carry out what graphics-mode pane `pane` asked for: follow a link,
    /// zoom, copy its selection, say its search found nothing.
    pub(super) fn md_requests(&mut self, pane: PaneId) -> Outcome {
        let (requests, doc) = match self.panes.get_mut(&pane).map(|e| &mut e.kind) {
            Some(Kind::Markdown { pane: p, doc }) => (p.take_requests(), *doc),
            _ => return Outcome::None,
        };
        let mut out = Outcome::None;
        for r in requests {
            let done = match r {
                temzdf_mdview::Request::Follow(target) => self.md_follow(pane, &target),
                temzdf_mdview::Request::Zoom(n) => self.md_zoom(pane, n.signum(), n.unsigned_abs()),
                temzdf_mdview::Request::Copy(text) => {
                    self.pane_copied(doc, text, temzdf_scene::CopyKind::Char, None);
                    Ok(())
                }
                temzdf_mdview::Request::NotFound(query) => {
                    self.not_found(&query);
                    Ok(())
                }
            };
            if let Err(e) = done {
                self.notify(super::notices::Kind::Error, &e);
            }
            out = Outcome::Redraw;
        }
        out
    }

    /// Graphics pane `id` and its page (laid out if it was not).
    pub(super) fn md_graphics(&mut self, id: PaneId) -> Option<(&mut temzdf_mdview::MdPane, &mut temzdf_mdview::Page)> {
        let Kind::Markdown { pane, doc } = &mut self.panes.get_mut(&id)?.kind else { return None };
        let page = self.md_docs.get_mut(doc)?.page_mut(pane.page_key())?;
        Some((pane, page))
    }

    /// Pane `id`'s size in device pixels.
    fn pane_pixels(&self, id: PaneId) -> Option<(u32, u32)> {
        let c = self.panes.get(&id)?.content();
        let cell = self.geometry.cell;
        Some((c.w * cell.width, c.h * cell.height))
    }

    /// A graphics pane follows its size: laid out again for a new width,
    /// at the same source line; a new height keeps the page and its place.
    pub(super) fn md_fit_graphics(&mut self, id: PaneId) {
        let Some((w, h)) = self.pane_pixels(id) else { return };
        let Some(Kind::Markdown { pane, doc }) = self.panes.get(&id).map(|e| &e.kind) else { return };
        if (pane.width, pane.height) == (w, h) {
            return;
        }
        let (doc, key) = (*doc, pane.page_key());
        let line = self.md_docs.get(&doc).and_then(|d| d.page(key)).map(|p| pane.top_line(p));
        let mut same_page = false;
        if let Some(Kind::Markdown { pane, .. }) = self.panes.get_mut(&id).map(|e| &mut e.kind) {
            pane.resize(w, h);
            same_page = pane.page_key() == key;
        }
        // (A source line's place is its block's top: going there would jump
        // back to the start of a long block.)
        if !same_page && let (Some(line), Some((pane, page))) = (line, self.md_graphics(id)) {
            pane.show_line(page, line);
        }
        self.md_collect(doc);
    }

    /// Show viewer `pane` in `mode` ("text" or "graphics"), at the same
    /// source line.
    pub(super) fn md_set_mode(&mut self, pane: PaneId, mode: &str) -> Result<(), String> {
        let md = match self.panes.get(&pane).map(|e| &e.kind) {
            Some(Kind::Markdown { doc, .. }) => *doc,
            Some(Kind::Text { buf, .. }) => {
                self.texts.get(buf).and_then(|t| t.markdown).ok_or("not a Markdown viewer")?
            }
            _ => return Err("not a Markdown viewer".into()),
        };
        match (mode, self.md_mode(pane)) {
            ("text", Some("text")) | ("graphics", Some("graphics")) => return Ok(()),
            ("text" | "graphics", _) => {}
            (other, _) => return Err(format!("no mode {other:?} (text, graphics)")),
        }
        let line = self.md_top_line(pane).unwrap_or(0);
        if mode == "graphics" {
            let (w, h) = self.pane_pixels(pane).ok_or("no pane")?;
            let mut view = temzdf_mdview::MdPane::new(w, h);
            view.set_scroll_config(self.options.scroll());
            let kind = Kind::Markdown { pane: Box::new(view), doc: md };
            let e = self.panes.get_mut(&pane).ok_or("no pane")?;
            let old = std::mem::replace(&mut e.kind, kind);
            if let Some((p, page)) = self.md_graphics(pane) {
                p.show_line(page, line);
            }
            self.hide(old);
            if pane == self.focus() {
                self.reset_mode(self.focus());
            }
        } else {
            let width = self.panes.get(&pane).map_or(80, |e| e.content().w as usize);
            let buf = self.md_buffer(md, width.max(1));
            self.show_in(pane, buf)?;
            self.md_fit(pane);
            self.md_place_text(pane, line);
        }
        Ok(())
    }

    /// Show source line `line` at the top of text-mode viewer `pane`, the
    /// cursor on it.
    pub(super) fn md_place_text(&mut self, pane: PaneId, line: usize) {
        if let Some(Kind::Text { buf, view }) = self.panes.get_mut(&pane).map(|e| &mut e.kind)
            && let Some(t) = self.texts.get(buf)
            && let Some(md) = t.markdown
            && let Some(r) = self.md_docs.get(&md).and_then(|d| d.renders.iter().find(|r| r.buf == *buf))
        {
            place_view(view, &t.buf, &r.drawn, line, line);
        }
    }

    /// Zoom graphics pane `pane` `steps` steps (`dir` > 0 in, < 0 out, 0
    /// back to 100%), at the same place: laid out once, at the last zoom.
    pub(super) fn md_zoom(&mut self, pane: PaneId, dir: i32, steps: u32) -> Result<(), String> {
        let line = self.md_top_line(pane);
        let Some(Kind::Markdown { pane: p, doc }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) else {
            return Err("markdown.zoom: not a Markdown viewer in its graphics mode".into());
        };
        for _ in 0..steps {
            p.zoom_step(dir);
        }
        let doc = *doc;
        if let (Some(line), Some((p, page))) = (line, self.md_graphics(pane)) {
            p.show_line(page, line);
        }
        self.md_collect(doc);
        Ok(())
    }

    /// Search in graphics pane `pane` (`searchFor`, `searchPreview`,
    /// `searchCancel` there): `None` when it is not one.
    pub(super) fn md_search(&mut self, pane: PaneId, how: &str, query: &str) -> Option<bool> {
        let (p, page) = self.md_graphics(pane)?;
        let found = match how {
            "search-for" => p.search_for(page, query),
            "search-preview" => p.preview(page, query),
            _ => {
                p.search_cancel(page);
                true
            }
        };
        let _ = self.md_requests(pane);
        Some(found)
    }

    /// The mode viewer `pane` is in.
    pub(super) fn md_mode(&self, pane: PaneId) -> Option<&'static str> {
        match &self.panes.get(&pane)?.kind {
            Kind::Markdown { .. } => Some("graphics"),
            Kind::Text { buf, .. } if self.texts.get(buf)?.markdown.is_some() => Some("text"),
            _ => None,
        }
    }

    /// The source line at the top of viewer `pane`, in either mode.
    pub(super) fn md_top_line(&self, pane: PaneId) -> Option<usize> {
        self.md_kind_top_line(&self.panes.get(&pane)?.kind)
    }

    /// The source line at the top of a viewer showing `kind`, in either
    /// mode.
    fn md_kind_top_line(&self, kind: &Kind) -> Option<usize> {
        match kind {
            Kind::Markdown { pane: p, doc } => self.md_docs.get(doc)?.page(p.page_key()).map(|page| p.top_line(page)),
            Kind::Text { buf, view } => {
                let r = self.md_render_of(*buf)?;
                let t = self.texts.get(buf)?;
                r.drawn.sources.get(t.buf.text().line_of(view.view.top)).copied()
            }
            _ => None,
        }
    }

    /// A viewer showing `kind` of document `md` closed or shows something
    /// else: when no pane shows `md` any more, it keeps the line that one
    /// showed (call before `md_collect` drops its drawings and pages).
    pub(super) fn md_hidden(&mut self, md: MdId, kind: &Kind) {
        if self.shown(md) {
            return;
        }
        let line = self.md_kind_top_line(kind);
        if let Some(d) = self.md_docs.get_mut(&md) {
            d.hidden_line = line;
        }
    }

    /// The status line of a graphics pane ([`temzdf_mdview::MdPane::status`]).
    pub(super) fn md_status(&self, pane: &temzdf_mdview::MdPane, doc: MdId) -> termpix_ui::StatusBar {
        let Some(d) = self.md_docs.get(&doc) else { return termpix_ui::StatusBar::default() };
        pane.status(d.page(pane.page_key()), &d.name)
    }

    /// The document of `path`: the one open, or read now.
    pub(super) fn md_doc(&mut self, path: &Path) -> Result<MdId, String> {
        let canonical = crate::paths::canonical(path);
        let open = self.md_docs.iter().map(|(&id, d)| (id, d.path.as_path()));
        if let Some(id) = temzdf_paths::find(&canonical, open, self.options.fileignorecase) {
            return Ok(id);
        }
        let source = std::fs::read_to_string(&canonical).map_err(|e| format!("{}: {e}", path.display()))?;
        let mtime = std::fs::metadata(&canonical).and_then(|m| m.modified()).ok();
        let id = self.alloc_id();
        let watcher = self.md_watch(id, &canonical);
        let name = crate::paths::display_name(&canonical);
        self.md_docs.insert(
            id,
            MdDoc {
                path: canonical,
                name,
                doc: Document::parse(&source),
                source,
                renders: Vec::new(),
                highlights: Default::default(),
                mtime,
                images: Default::default(),
                fetched: Default::default(),
                decoded: Default::default(),
                body: None,
                #[cfg(test)]
                bodies: 0,
                pages: Vec::new(),
                #[cfg(test)]
                layouts: 0,
                strips: TileCache::new(STRIP_BUDGET, temzdf_mdview::pane::STRIP_LAYERS),
                hidden_line: None,
                _watcher: watcher,
            },
        );
        self.md_load_local(id);
        self.buffer_created(id);
        Ok(id)
    }

    /// Watch document `md`'s file at `path`: changes come as
    /// `SessionEvent::Markdown`. A failure is said.
    fn md_watch(&mut self, md: MdId, path: &Path) -> Option<temzdf_watchfs::FileWatcher> {
        let events = self.events.clone();
        match temzdf_watchfs::watch_file(path, move || {
            events(SessionEvent::Markdown(md));
        }) {
            Ok(w) => Some(w),
            Err(e) => {
                if let Some(m) = super::text::watch_failed(path, &e) {
                    self.message(&m);
                }
                None
            }
        }
    }

    /// `reload()` of document `md`: watched again (a watcher stopped comes
    /// back; the new one made before the old one goes, so that its
    /// directories stay watched meanwhile) and read again now, changed or
    /// not, each pane at the same source lines.
    pub(super) fn md_reload_now(&mut self, md: MdId) -> Result<Outcome, String> {
        let path = self.md_docs.get(&md).ok_or_else(|| format!("no Markdown document {md}"))?.path.clone();
        let watcher = self.md_watch(md, &path);
        if let Some(d) = self.md_docs.get_mut(&md) {
            d._watcher = watcher;
        }
        self.md_reload(md, true)
    }

    /// Read the local images of `md` not read yet (those that fail show
    /// their alt text).
    fn md_load_local(&mut self, md: MdId) {
        let Some(d) = self.md_docs.get(&md) else { return };
        let dir = d.path.parent().unwrap_or(Path::new("/")).to_owned();
        let urls: Vec<String> =
            d.doc.image_urls().into_iter().filter(|u| !d.images.contains_key(u) && !is_remote(u)).collect();
        for url in urls {
            let path = if url.get(..5).is_some_and(|s| s.eq_ignore_ascii_case("file:")) {
                let Some(p) = temzdf_paths::file_uri_path(&url) else { continue };
                p
            } else {
                dir.join(percent_decode(&url))
            };
            if let Ok(id) = self.load_image(&path) {
                self.md_docs.get_mut(&md).expect("open").images.insert(url, id);
            }
        }
    }

    /// The images of `md` as decorations need them: URL, id and size.
    fn md_image_sizes(&self, md: MdId) -> std::collections::HashMap<String, (u64, u32, u32)> {
        self.md_docs[&md]
            .images
            .iter()
            .filter_map(|(url, id)| self.loaded_images.get(id).map(|l| (url.clone(), (*id, l.width, l.height))))
            .collect()
    }

    /// Every drawing of `md` decorated again (its images changed).
    fn md_redecorate(&mut self, md: MdId) {
        let sizes = self.md_image_sizes(md);
        let Some(d) = self.md_docs.get(&md) else { return };
        for r in &d.renders {
            if let Some(t) = self.texts.get_mut(&r.buf) {
                t.buf.marks_mut().clear("markdown");
                decorate(&mut t.buf, &r.drawn, &sizes);
            }
        }
    }

    /// Fetch the remote images of the document `pane` shows, in the
    /// background (`markdown.loadRemoteImages`): each shows as it arrives.
    fn md_load_remote(&mut self, pane: PaneId) -> Result<usize, String> {
        let md = self.md_of_pane(pane).ok_or("not a Markdown viewer")?;
        let d = &self.md_docs[&md];
        let urls: Vec<String> =
            d.doc.image_urls().into_iter().filter(|u| is_remote(u) && !d.images.contains_key(u)).collect();
        let n = urls.len();
        if n > 0 {
            let events = self.events.clone();
            std::thread::Builder::new()
                .name("markdown-images".into())
                .spawn(move || {
                    for url in urls {
                        let got = fetch(&url);
                        if !events(SessionEvent::MarkdownImage(md, url, got)) {
                            break;
                        }
                    }
                })
                .map_err(|e| e.to_string())?;
        }
        Ok(n)
    }

    /// A remote image of `md` arrived (or failed to).
    pub(super) fn md_image_fetched(&mut self, md: MdId, url: String, got: Result<Vec<u8>, String>) -> Outcome {
        if !self.md_docs.contains_key(&md) {
            return Outcome::None;
        }
        let mut fetched_bytes = got.as_ref().ok().cloned();
        let decoded = got.and_then(|bytes| {
            super::images::decode(
                &bytes,
                url.split(['?', '#']).next().is_some_and(|p| p.to_ascii_lowercase().ends_with(".svg")),
            )
            .ok_or_else(|| "not an image".to_owned())
        });
        match decoded {
            Ok((w, h, rgba)) => {
                let id = self.add_loaded(PathBuf::from(&url), w, h, rgba);
                self.md_docs.get_mut(&md).expect("open").images.insert(url.clone(), id);
                self.md_redecorate(md);
                self.md_relayout_keeping_place(md, |d| {
                    if let Some(bytes) = fetched_bytes.take() {
                        d.fetched.insert(url, std::sync::Arc::new(bytes));
                    }
                });
                Outcome::Redraw
            }
            Err(e) => {
                self.message(&format!("{url}: {e}"));
                Outcome::Redraw
            }
        }
    }

    /// The buffer showing document `md` at `width`: the one drawn, or drawn
    /// now.
    pub(super) fn md_buffer(&mut self, md: MdId, width: usize) -> BufferId {
        if let Some(r) = self.md_docs[&md].renders.iter().find(|r| r.width == width) {
            return r.buf;
        }
        let d = self.md_docs.get_mut(&md).expect("open");
        let drawn = temzdf_markdown::render(&d.doc, width, &math, &mut d.highlights);
        let name = d.name.clone();
        let sizes = self.md_image_sizes(md);
        let buf = self.new_text_buffer(Text::from(drawn.text.as_str()), None);
        let t = self.texts.get_mut(&buf).expect("made");
        t.attrs = ["nofile", "unlisted", "nomodifiable"].map(str::to_owned).to_vec();
        t.name = name;
        t.markdown = Some(md);
        decorate(&mut t.buf, &drawn, &sizes);
        self.md_docs.get_mut(&md).expect("open").renders.push(MdRender { width, buf, drawn });
        buf
    }

    /// The document pane `pane` shows, if a viewer.
    pub(super) fn md_of_pane(&self, pane: PaneId) -> Option<MdId> {
        match &self.panes.get(&pane)?.kind {
            Kind::Text { buf, .. } => self.texts.get(buf)?.markdown,
            Kind::Markdown { doc, .. } => Some(*doc),
            _ => None,
        }
    }

    fn md_render_of(&self, buf: BufferId) -> Option<&MdRender> {
        let md = self.texts.get(&buf)?.markdown?;
        self.md_docs.get(&md)?.renders.iter().find(|r| r.buf == buf)
    }

    /// A viewer pane follows its width: drawn again at it when it changed.
    pub(super) fn md_fit(&mut self, pane: PaneId) {
        let Some(e) = self.panes.get(&pane) else { return };
        let Kind::Text { buf, view } = &e.kind else { return };
        let Some(t) = self.texts.get(buf) else { return };
        let Some(md) = t.markdown else { return };
        let width = view.view.text_width(t.buf.text());
        let old = *buf;
        if self.md_render_of(old).is_some_and(|r| r.width == width) {
            return;
        }
        let new = self.md_buffer(md, width);
        self.md_move(pane, old, new);
        self.md_collect(md);
    }

    /// Pane `pane` shows buffer `new` (another drawing of the same
    /// document) in place of `old`, at the same source lines.
    fn md_move(&mut self, pane: PaneId, old: BufferId, new: BufferId) {
        let (Some(from), Some(to)) = (self.md_render_of(old), self.md_render_of(new)) else { return };
        let (from, to) = (from.drawn.sources.clone(), to.drawn.clone());
        let Some(t_old) = self.texts.get(&old) else { return };
        let old_text = t_old.buf.text().clone();
        let Some(e) = self.panes.get_mut(&pane) else { return };
        let Kind::Text { buf, view } = &mut e.kind else { return };
        let src = |offset: usize| from.get(old_text.line_of(offset)).copied().unwrap_or(0);
        let (cursor_src, top_src) = (src(view.view.cursor.pos), src(view.view.top));
        *buf = new;
        let Some(t) = self.texts.get(&new) else { return };
        let text = t.buf.text();
        view.view.cursor =
            temzdf_texteditor::Cursor::at(text.line_start(to.line_of_source(cursor_src).min(text.line_count() - 1)));
        view.view.top = text.line_start(to.line_of_source(top_src).min(text.line_count() - 1));
        view.view.top_skip = 0;
        view.view.relayout(&t.buf);
    }

    /// Forget the drawings and pages of `md` no pane shows (all of them
    /// once no pane shows the document, which stays, hidden, till
    /// `md_remove`).
    pub(super) fn md_collect(&mut self, md: MdId) {
        let shown: Vec<BufferId> = self
            .panes
            .values()
            .filter_map(|e| match &e.kind {
                Kind::Text { buf, .. } => Some(*buf),
                _ => None,
            })
            .collect();
        let keys: Vec<(u32, f32)> = self
            .panes
            .values()
            .filter_map(|e| match &e.kind {
                Kind::Markdown { pane, doc } if *doc == md => Some(pane.page_key()),
                _ => None,
            })
            .collect();
        let Some(d) = self.md_docs.get_mut(&md) else { return };
        let (keep, gone): (Vec<MdRender>, Vec<MdRender>) = d.renders.drain(..).partition(|r| shown.contains(&r.buf));
        d.renders = keep;
        let (pages, unused): (Vec<_>, Vec<_>) = d.pages.drain(..).partition(|p| keys.contains(&(p.width, p.zoom)));
        d.pages = pages;
        d.drop_pages(unused, &mut self.images);
        for r in gone {
            self.remove_buffer(r.buf);
        }
    }

    /// Document `md`, which no pane shows, goes (`deleteBuffer`), with its
    /// drawings, strips and images.
    pub(super) fn md_remove(&mut self, md: MdId) {
        self.md_collect(md);
        if let Some(mut d) = self.md_docs.remove(&md) {
            d.strips.clear(&mut self.images);
            // Its images, unless another document shows them or a script
            // read them.
            for id in d.images.into_values() {
                self.drop_image_if_unused(id);
            }
            self.event("BufferDeleted", vec![ScriptValue::Num(md as f64)]);
        }
    }

    /// Forget the images `md` no longer shows (its text changed): their
    /// bytes fetched, their pixels decoded, and the images themselves
    /// unless another document shows them or a script read them, as
    /// `md_remove` does.
    fn md_drop_unshown_images(&mut self, md: MdId) {
        let Some(d) = self.md_docs.get_mut(&md) else { return };
        let urls = d.doc.image_urls();
        d.decoded.retain(d.path.parent().unwrap_or(Path::new("/")), &urls);
        let shown: std::collections::HashSet<String> = urls.into_iter().collect();
        d.fetched.retain(|url, _| shown.contains(url));
        let mut gone = Vec::new();
        d.images.retain(|url, id| {
            let keep = shown.contains(url);
            if !keep {
                gone.push(*id);
            }
            keep
        });
        for id in gone {
            self.drop_image_if_unused(id);
        }
    }

    /// The watcher saw `md`'s file change: read and drawn again, each pane
    /// at the same source lines (when its modification time changed).
    pub(super) fn md_file_changed(&mut self, md: MdId) -> Outcome {
        self.md_reload(md, false).unwrap_or(Outcome::None)
    }

    /// Read `md`'s file again and draw it again, each pane at the same
    /// source lines: only when its modification time changed, unless
    /// `force`.
    fn md_reload(&mut self, md: MdId, force: bool) -> Result<Outcome, String> {
        let Some(d) = self.md_docs.get(&md) else { return Ok(Outcome::None) };
        let mtime = std::fs::metadata(&d.path).and_then(|m| m.modified()).ok();
        if !force && (mtime.is_none() || mtime == d.mtime) {
            return Ok(Outcome::None);
        }
        let source = std::fs::read_to_string(&d.path).map_err(|e| format!("{}: {e}", d.name))?;
        let doc = Document::parse(&source);
        let d = self.md_docs.get_mut(&md).expect("open");
        let new_source = source.clone();
        let old_source = std::mem::replace(&mut d.source, source);
        // Source lines of the old text in the new one.
        let moved = |line: usize| temzdf_markdown::map_line(&old_source, &new_source, line);
        d.mtime = mtime;
        d.doc = doc;
        // A hidden one shows again at the same source line.
        d.hidden_line = d.hidden_line.map(moved);
        let renders: Vec<(usize, BufferId, Vec<usize>)> =
            d.renders.iter().map(|r| (r.width, r.buf, r.drawn.sources.clone())).collect();
        // Graphics panes: where they are, then laid out again.
        let tops: Vec<(PaneId, usize)> = self
            .panes
            .iter()
            .filter_map(|(&id, e)| match &e.kind {
                Kind::Markdown { pane, doc } if *doc == md => {
                    self.md_docs[&md].page(pane.page_key()).map(|p| (id, moved(pane.top_line(p))))
                }
                _ => None,
            })
            .collect();
        self.md_drop_unshown_images(md);
        let d = self.md_docs.get_mut(&md).expect("open");
        d.body = None;
        d.relayout(&mut self.images);
        for (id, line) in tops {
            if let Some((pane, page)) = self.md_graphics(id) {
                pane.show_line(page, line);
            }
        }
        self.md_load_local(md);
        let sizes = self.md_image_sizes(md);
        // The code blocks drawn again are those it still has.
        self.md_docs.get_mut(&md).expect("open").highlights.begin_sweep();
        for (width, buf, old_sources) in renders {
            // Where each pane on it is, as source lines.
            let mut places = Vec::new();
            for (&pane, e) in &self.panes {
                if let Kind::Text { buf: b, view } = &e.kind
                    && *b == buf
                    && let Some(t) = self.texts.get(&buf)
                {
                    let text = t.buf.text();
                    let src = |o: usize| old_sources.get(text.line_of(o)).copied().unwrap_or(0);
                    places.push((pane, moved(src(view.view.cursor.pos)), moved(src(view.view.top))));
                }
            }
            let d = self.md_docs.get_mut(&md).expect("open");
            let drawn = temzdf_markdown::render(&d.doc, width, &math, &mut d.highlights);
            let Some(t) = self.texts.get_mut(&buf) else { continue };
            t.buf = temzdf_texteditor::Buffer::new(Text::from(drawn.text.as_str()), temzdf_texteditor::LineEnding::Lf);
            decorate(&mut t.buf, &drawn, &sizes);
            for (pane, cursor_src, top_src) in places {
                let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) else { continue };
                place_view(view, &t.buf, &drawn, cursor_src, top_src);
            }
            if let Some(r) = self.md_docs.get_mut(&md).and_then(|d| d.renders.iter_mut().find(|r| r.buf == buf)) {
                r.drawn = drawn;
            }
        }
        if let Some(d) = self.md_docs.get_mut(&md) {
            d.highlights.end_sweep();
        }
        Ok(Outcome::Redraw)
    }

    /// The cursor's offset in viewer `pane`.
    fn md_cursor(&self, pane: PaneId) -> Option<usize> {
        self.md_of_pane(pane)?;
        match &self.panes.get(&pane)?.kind {
            Kind::Text { view, .. } => Some(view.view.cursor.pos),
            _ => None,
        }
    }

    /// Follow the link at offset `at` of viewer `pane`, if there is one.
    pub(super) fn md_follow_at(&mut self, pane: PaneId, at: usize) -> Result<bool, String> {
        let Some(Kind::Text { buf, .. }) = self.panes.get(&pane).map(|e| &e.kind) else { return Ok(false) };
        let Some(r) = self.md_render_of(*buf) else { return Ok(false) };
        let target = r.drawn.decos.iter().find_map(|d| match d {
            Deco::Link { start, end, target } if (*start..*end).contains(&at) => Some(target.clone()),
            _ => None,
        });
        let Some(target) = target else { return Ok(false) };
        self.md_follow(pane, &target)?;
        Ok(true)
    }

    /// Follow link `target` from viewer `pane`.
    pub(super) fn md_follow(&mut self, pane: PaneId, target: &str) -> Result<(), String> {
        if let Some(anchor) = target.strip_prefix('#') {
            return self.md_goto(pane, anchor);
        }
        let is_uri = target.contains("://") || target.starts_with("mailto:");
        let md = self.md_of_pane(pane).ok_or("not a Markdown viewer")?;
        if is_uri {
            self.effects.push(Effect::OpenUri { uri: target.to_owned(), command: None });
            return Ok(());
        }
        // A file beside this one (and maybe an anchor in it).
        let (file, anchor) = target.split_once('#').map_or((target, None), |(f, a)| (f, Some(a)));
        let file = percent_decode(file);
        let here = self.md_docs[&md].path.clone();
        let path = here.parent().unwrap_or(Path::new("/")).join(&file);
        let is_pdf = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("pdf"));
        if !is_markdown(&path) && !is_pdf {
            let uri = temzdf_paths::file_uri(&path);
            self.effects.push(Effect::OpenUri { uri, command: None });
            return Ok(());
        }
        let line = self.md_top_line(pane).unwrap_or(0);
        if is_pdf {
            self.open_at(&path, Spot::Replace(pane)).map_err(|e| format!("{e:#}"))?;
        } else {
            self.md_open(&path, Spot::Replace(pane))?;
            if let Some(a) = anchor {
                let _ = self.md_goto(pane, a);
            }
        }
        let history = self.md_history.entry(pane).or_default();
        history.push((here, line));
        if history.len() > HISTORY_LIMIT {
            history.remove(0);
        }
        self.md_collect(md);
        Ok(())
    }

    /// Back to the file pane `pane` showed before following a link.
    fn md_back(&mut self, pane: PaneId) -> Result<bool, String> {
        let Some((path, line)) = self.md_history.get_mut(&pane).and_then(Vec::pop) else { return Ok(false) };
        let before = self.md_of_pane(pane);
        self.md_open(&path, Spot::Replace(pane))?;
        if let Some((p, page)) = self.md_graphics(pane) {
            p.show_line(page, line);
        }
        if let Some(Kind::Text { buf, view }) = self.panes.get_mut(&pane).map(|e| &mut e.kind)
            && let Some(t) = self.texts.get(buf)
        {
            let md = t.markdown.expect("a viewer");
            if let Some(r) = self.md_docs[&md].renders.iter().find(|r| r.buf == *buf) {
                place_view(view, &t.buf, &r.drawn, line, line);
            }
        }
        if let Some(md) = before {
            self.md_collect(md);
        }
        Ok(true)
    }

    /// Show the heading `anchor` names at the top of viewer `pane`.
    fn md_goto(&mut self, pane: PaneId, anchor: &str) -> Result<(), String> {
        if matches!(self.panes.get(&pane).map(|e| &e.kind), Some(Kind::Markdown { .. })) {
            let (p, page) = self.md_graphics(pane).ok_or("not a Markdown viewer")?;
            return if p.show_anchor(page, anchor) { Ok(()) } else { Err(format!("no heading #{anchor}")) };
        }
        let Some(Kind::Text { buf, view }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) else {
            return Err("not a Markdown viewer".into());
        };
        let t = self.texts.get(buf).ok_or("not a Markdown viewer")?;
        let md = t.markdown.ok_or("not a Markdown viewer")?;
        let r = self.md_docs[&md].renders.iter().find(|r| r.buf == *buf).ok_or("not a Markdown viewer")?;
        let line = r.drawn.anchor_line(anchor).ok_or_else(|| format!("no heading #{anchor}"))?;
        let at = t.buf.text().line_start(line);
        view.view.set_cursor(&t.buf, at, false);
        view.view.reveal(&t.buf, at, temzdf_texteditor::Reveal::Top);
        Ok(())
    }
}

/// The view at source lines `cursor` and `top` of a drawing.
fn place_view(view: &mut TextView, buf: &temzdf_texteditor::Buffer, drawn: &Rendered, cursor: usize, top: usize) {
    let text = buf.text();
    let last = text.line_count() - 1;
    view.view.cursor = temzdf_texteditor::Cursor::at(text.line_start(drawn.line_of_source(cursor).min(last)));
    view.view.top = text.line_start(drawn.line_of_source(top).min(last));
    view.view.top_skip = 0;
    view.view.relayout(buf);
}

/// The drawing's styles and images as decorations of `buf`; `images`: the
/// images read, by URL (id, width, height).
fn decorate(
    buf: &mut temzdf_texteditor::Buffer,
    drawn: &Rendered,
    images: &std::collections::HashMap<String, (u64, u32, u32)>,
) {
    use temzdf_texteditor::{Conceal, VirtImage, VirtLines};
    let marks = buf.marks_mut();
    let spec = || MarkSpec { namespace: "markdown".into(), ..Default::default() };
    for d in &drawn.decos {
        match d {
            Deco::Style { start, end, group } => {
                marks.add(*start, *end, MarkSpec { style: Some((*group).to_owned()), ..spec() });
            }
            Deco::Image { start, end, url, alt, block } => {
                let Some(&(id, width, height)) = images.get(url) else { continue };
                let image = VirtImage { id, width, height, alt: alt.clone(), ..Default::default() };
                let s = if *block {
                    // Below its line, the alt text there hidden (shown on
                    // the cursor's line).
                    MarkSpec {
                        conceal: Some(Conceal::default()),
                        virt_lines: Some(VirtLines { text: Vec::new(), image: Some(image), above: false }),
                        ..spec()
                    }
                } else {
                    MarkSpec { conceal: Some(Conceal { image: Some(image), ..Conceal::default() }), ..spec() }
                };
                marks.add(*start, *end, s);
            }
            Deco::Link { .. } => {}
        }
    }
}

fn is_remote(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// Images fetched over the network are at most this large.
const MAX_FETCH: u64 = 32 << 20;

/// Fetch `url` (an image), within a time and size limit.
fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let agent: ureq::Agent =
        ureq::Agent::config_builder().timeout_global(Some(std::time::Duration::from_secs(20))).build().into();
    let mut response = agent.get(url).call().map_err(|e| e.to_string())?;
    response.body_mut().with_config().limit(MAX_FETCH).read_to_vec().map_err(|e| e.to_string())
}

/// `%xx` escapes in a link's path decoded.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(h) = s.get(i + 1..i + 3).and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(h);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
