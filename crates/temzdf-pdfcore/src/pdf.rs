//! Thin layer over the `mupdf` crate: opening documents, page geometry, display
//! lists and tile rasterisation.
//!
//! Threading: `mupdf::Document` is not `Send`, so it lives on one thread (see
//! `workers::spawn_document`). `DisplayList` is `Send + Sync`; tiles are
//! rasterised from display lists on worker threads (the tile jobs in
//! `workers.rs`, run by `temzdf_scene::tiles::WorkPool`).

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use mupdf::pdf::PdfDocument;
use mupdf::text_page::SearchHitResponse;
use mupdf::{Colorspace, DestinationKind, Device, DisplayList, IRect, Matrix, Pixmap, TextPageFlags};

/// Page bounds in PDF points (MuPDF page space, y down).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageBounds {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

impl PageBounds {
    pub fn width(&self) -> f32 {
        self.x1 - self.x0
    }

    pub fn height(&self) -> f32 {
        self.y1 - self.y0
    }

    /// Pixel size of the whole page at `scale`.
    pub fn pixel_size(&self, scale: f32) -> (u32, u32) {
        ((self.width() * scale).ceil().max(1.0) as u32, (self.height() * scale).ceil().max(1.0) as u32)
    }
}

/// The document type we work with. `PdfDocument` derefs to `mupdf::Document`
/// and adds PDF-only features (page labels).
pub type Doc = PdfDocument;

/// Open `path` as it is now: read whole, and opened from memory. MuPDF reads
/// pages lazily; from the file, a page first needed while TeX rewrites it
/// would come from a mix of two versions ("found object X instead of Y", or
/// the wrong page after repair).
pub fn open(path: &Path) -> Result<Doc> {
    open_bytes(&read(path)?).with_context(|| format!("cannot open {}", path.display()))
}

/// The bytes of `path`, for [`open_bytes`].
pub fn read(path: &Path) -> Result<std::sync::Arc<[u8]>> {
    Ok(std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?.into())
}

/// A document from its bytes (MuPDF keeps its own copy).
pub fn open_bytes(bytes: &[u8]) -> Result<Doc> {
    Ok(PdfDocument::from_bytes(bytes)?)
}

/// Bytes of padding (whitespace, NULs) after `%%EOF` that [`looks_complete`]
/// looks past.
const PADDING: u64 = 64 * 1024;

/// Whether a PDF file looks completely written: `%%EOF` appears within its last
/// 1024 bytes (the PDF spec allows it anywhere there), not counting padding
/// of whitespace and NULs after it. This catches most files still being
/// written by TeX, before trying to parse them; it is a hint for waiting, not
/// a test of validity. Learned from Skim.
pub fn looks_complete(path: &Path) -> std::io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let tail = len.min(1024 + PADDING);
    f.seek(SeekFrom::Start(len - tail))?;
    let mut buf = Vec::with_capacity(tail as usize);
    f.read_to_end(&mut buf)?;
    let end = buf.iter().rposition(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | 0)).map_or(0, |i| i + 1);
    let body = &buf[..end];
    Ok(body[body.len().saturating_sub(1024)..].windows(5).any(|w| w == b"%%EOF"))
}

/// Whether a file does not start like a PDF (`%PDF-` in its first 1024
/// bytes) although it has some: not one still being written, so not worth
/// waiting for.
pub fn not_a_pdf(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut head = Vec::with_capacity(1024);
    std::fs::File::open(path)?.take(1024).read_to_end(&mut head)?;
    Ok(head.len() >= 5 && !head.windows(5).any(|w| w == b"%PDF-"))
}

/// A point to jump to: a page and an optional y in page space (points from the
/// top of the page).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Target {
    pub page: usize,
    pub y: Option<f32>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OutlineEntry {
    pub title: String,
    pub depth: usize,
    pub target: Option<Target>,
    /// Number of entries nested below this one (they follow it directly).
    pub descendants: usize,
}

/// Static information about a document, gathered once when it is opened.
#[derive(Clone, Debug, PartialEq)]
pub struct DocInfo {
    pub bounds: Vec<PageBounds>,
    /// Page labels (e.g. "iv", "12"); the 1-based number when the PDF has none.
    pub labels: Vec<String>,
    /// Outline flattened in document order.
    pub outline: Vec<OutlineEntry>,
}

pub fn doc_info(doc: &Doc) -> Result<DocInfo> {
    let bounds = page_bounds(doc)?;
    let labels = (0..bounds.len())
        .map(|i| doc.page_label(i).ok().filter(|l| !l.is_empty()).unwrap_or_else(|| (i + 1).to_string()))
        .collect();
    let mut outline = Vec::new();
    flatten_outline(&doc.outlines()?, 0, bounds.len(), &mut outline);
    Ok(DocInfo { bounds, labels, outline })
}

fn flatten_outline(items: &[mupdf::Outline], depth: usize, pages: usize, out: &mut Vec<OutlineEntry>) {
    for item in items {
        let index = out.len();
        let target = item.dest.and_then(|d| internal_target(&d, pages));
        out.push(OutlineEntry { title: item.title.trim().to_owned(), depth, target, descendants: 0 });
        flatten_outline(&item.down, depth + 1, pages, out);
        out[index].descendants = out.len() - index - 1;
    }
}

/// Where a destination leads, if it is a page of the document (one MuPDF
/// cannot resolve has page -1, read as u32::MAX: not the last page).
fn internal_target(d: &mupdf::link::LinkDestination, pages: usize) -> Option<Target> {
    let page = d.loc.page_number as usize;
    (page < pages).then(|| Target { page, y: dest_top(&d.kind) })
}

/// The vertical position a destination asks for, in page space, if any.
pub fn dest_top(kind: &DestinationKind) -> Option<f32> {
    match *kind {
        DestinationKind::XYZ { top, .. } => top,
        DestinationKind::FitH { top } | DestinationKind::FitBH { top } => top,
        DestinationKind::FitR { top, bottom, .. } => Some(top.min(bottom)),
        _ => None,
    }
}

pub fn page_bounds(doc: &Doc) -> Result<Vec<PageBounds>> {
    let n = doc.page_count()?;
    (0..n)
        .map(|i| {
            let r = doc.load_page(i)?.bounds()?;
            Ok(PageBounds { x0: r.x0, y0: r.y0, x1: r.x1, y1: r.y1 })
        })
        .collect()
}

/// A rectangle in page space (points from the page's top-left).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageRect {
    pub x0: f32,
    pub y0: f32,
    pub x1: f32,
    pub y1: f32,
}

/// One search match: its rectangles in reading order, one per line of text
/// (MuPDF's structured text lines, as a selection has) it covers; never
/// empty.
#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub rects: Vec<PageRect>,
}

impl SearchHit {
    /// The top of the highest rectangle: where the match is on the page.
    pub fn top(&self) -> f32 {
        self.rects.iter().map(|r| r.y0).fold(f32::INFINITY, f32::min)
    }
}

impl From<PageRect> for SearchHit {
    fn from(r: PageRect) -> Self {
        Self { rects: vec![r] }
    }
}

/// Upper bound on hits reported per page.
const MAX_HITS_PER_PAGE: usize = 500;

/// Find `needle` on one page (MuPDF matching: case-insensitive, whitespace
/// normalised), in reading order. MuPDF reports a match as quads, starting a
/// new one where the next character moves up or down (the LaTeX logo is five,
/// overlapping each other) or onto another line; a `SearchHit` keeps one
/// rectangle per line.
pub fn search_page(doc: &Doc, page: usize, bounds: PageBounds, needle: &str) -> Result<Vec<SearchHit>> {
    if needle.trim().is_empty() {
        return Ok(Vec::new());
    }
    // The options `fz_search_page` uses.
    let text = doc.load_page(page as i32)?.to_text_page(TextPageFlags::DEHYPHENATE)?;
    let lines: Vec<PageRect> = text
        .blocks()
        .flat_map(|b| b.lines().map(|l| l.bounds()).collect::<Vec<_>>())
        .map(|r| PageRect { x0: r.x0 - bounds.x0, y0: r.y0 - bounds.y0, x1: r.x1 - bounds.x0, y1: r.y1 - bounds.y0 })
        .collect();
    let mut hits: Vec<SearchHit> = Vec::new();
    text.search_cb(needle, &mut hits, |hits, quads| {
        let rects: Vec<PageRect> = quads
            .iter()
            .map(|q| {
                let xs = [q.ul.x, q.ur.x, q.ll.x, q.lr.x];
                let ys = [q.ul.y, q.ur.y, q.ll.y, q.lr.y];
                PageRect {
                    x0: xs.iter().copied().fold(f32::INFINITY, f32::min) - bounds.x0,
                    y0: ys.iter().copied().fold(f32::INFINITY, f32::min) - bounds.y0,
                    x1: xs.iter().copied().fold(f32::NEG_INFINITY, f32::max) - bounds.x0,
                    y1: ys.iter().copied().fold(f32::NEG_INFINITY, f32::max) - bounds.y0,
                }
            })
            .collect();
        let rects = merge_by_line(rects, &lines);
        if !rects.is_empty() {
            hits.push(SearchHit { rects });
        }
        if hits.len() < MAX_HITS_PER_PAGE { SearchHitResponse::ContinueSearch } else { SearchHitResponse::AbortSearch }
    })?;
    Ok(hits)
}

/// Rectangles whose centres are on the same line (the first of `lines` that
/// holds the centre) become one, their union, where the first of them was;
/// those on no line stay as they are.
fn merge_by_line(rects: Vec<PageRect>, lines: &[PageRect]) -> Vec<PageRect> {
    let line_of = |r: &PageRect| {
        let (x, y) = ((r.x0 + r.x1) / 2.0, (r.y0 + r.y1) / 2.0);
        lines.iter().position(|l| x >= l.x0 && x <= l.x1 && y >= l.y0 && y <= l.y1)
    };
    let mut out: Vec<(Option<usize>, PageRect)> = Vec::new();
    for r in rects {
        let line = line_of(&r);
        match out.iter_mut().find(|(l, _)| line.is_some() && *l == line) {
            Some((_, u)) => {
                *u = PageRect { x0: u.x0.min(r.x0), y0: u.y0.min(r.y0), x1: u.x1.max(r.x1), y1: u.y1.max(r.y1) }
            }
            None => out.push((line, r)),
        }
    }
    out.into_iter().map(|(_, r)| r).collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    Internal(Target),
    External(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Link {
    pub rect: PageRect,
    pub target: LinkTarget,
}

/// Links on a page, with rectangles in page space.
pub fn page_links(doc: &Doc, page: usize, bounds: PageBounds) -> Result<Vec<Link>> {
    let pages = doc.page_count()?.max(0) as usize;
    let p = doc.load_page(page as i32)?;
    // mupdf-rs unwraps while resolving destinations; never let a malformed link
    // take the document thread down.
    let links = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.links().map(|it| it.collect::<Vec<_>>())))
        .map_err(|_| anyhow::anyhow!("malformed link on page {}", page + 1))??;
    Ok(links
        .into_iter()
        .filter_map(|l| {
            let r = l.bounds;
            let rect =
                PageRect { x0: r.x0 - bounds.x0, y0: r.y0 - bounds.y0, x1: r.x1 - bounds.x0, y1: r.y1 - bounds.y0 };
            let target = match l.dest {
                Some(d) => LinkTarget::Internal(internal_target(&d, pages)?),
                None if !l.uri.is_empty() && !l.uri.starts_with('#') => LinkTarget::External(l.uri),
                None => return None,
            };
            Some(Link { rect, target })
        })
        .collect())
}

pub fn display_list(doc: &Doc, page: usize) -> Result<Arc<DisplayList>> {
    let page = doc.load_page(page as i32)?;
    Ok(Arc::new(page.to_display_list(true)?))
}

/// A rectangle in page pixels at some scale (origin = page top-left).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

/// Rasterise part of a page: `area` in page pixels at `scale`, white background,
/// returned as straight RGBA8.
pub fn render(list: &DisplayList, bounds: PageBounds, scale: f32, area: PixelRect) -> Result<Vec<u8>> {
    let rect = IRect::new(area.x as i32, area.y as i32, (area.x + area.w) as i32, (area.y + area.h) as i32);
    // With alpha, so the samples are RGBA already: on an opaque white
    // background premultiplied equals straight alpha, and the tile is copied
    // out instead of converted pixel by pixel (that conversion was about half
    // the time of a text tile).
    let mut pixmap = Pixmap::new_with_rect(&Colorspace::device_rgb(), rect, true)?;
    pixmap.clear_with(255)?;
    {
        let device = Device::from_pixmap(&pixmap)?;
        let mut ctm = Matrix::new_translate(-bounds.x0, -bounds.y0);
        ctm.concat(Matrix::new_scale(scale, scale));
        let clip = mupdf::Rect::new(rect.x0 as f32, rect.y0 as f32, rect.x1 as f32, rect.y1 as f32);
        list.run(&device, &ctm, clip)?;
    }
    let row = area.w as usize * 4;
    let stride = pixmap.stride() as usize;
    let samples = pixmap.samples();
    if stride == row {
        return Ok(samples[..row * area.h as usize].to_vec());
    }
    let mut out = Vec::with_capacity(row * area.h as usize);
    for y in 0..area.h as usize {
        out.extend_from_slice(&samples[y * stride..y * stride + row]);
    }
    Ok(out)
}

/// A test fixture. LaTeX sources live in `tests/fixtures/`; everything built from
/// them (PDF, SyncTeX) is generated into `target/fixtures/` by
/// `temzdf_fixtures::build` on first use and never committed.
#[cfg(any(test, feature = "test-support"))]
pub fn fixture(name: &str) -> std::path::PathBuf {
    // TEMZDF_TEST_ROOT where the tests run on another machine than they
    // were built on (scripts/windows-vm.sh test).
    let root = std::env::var_os("TEMZDF_TEST_ROOT")
        .map_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."), std::path::PathBuf::from);
    let root = std::fs::canonicalize(root).expect("repository root");
    if name.ends_with(".tex") {
        return root.join("tests/fixtures").join(name);
    }
    static BUILD: std::sync::Once = std::sync::Once::new();
    BUILD.call_once(|| {
        if let Err(e) = temzdf_fixtures::build(&root, false) {
            panic!("building the test fixtures failed: {e}");
        }
    });
    root.join("target/fixtures").join(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdf_writer::{Content, Finish, Name, Pdf, Rect, Ref, Str, TextStr};

    #[test]
    fn destinations_outside_the_document_lead_nowhere() {
        let dest = |page_number| mupdf::link::LinkDestination {
            loc: mupdf::document::Location { chapter: 0, page_in_chapter: page_number, page_number },
            kind: DestinationKind::Fit,
        };
        assert_eq!(internal_target(&dest(2), 3).map(|t| t.page), Some(2));
        assert_eq!(internal_target(&dest(3), 3), None);
        // MuPDF's "unresolved", -1, read as u32.
        assert_eq!(internal_target(&dest(u32::MAX), 3), None);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn an_open_document_does_not_read_the_file_again() {
        // TeX rewriting the file while pages are still to load.
        let path = std::env::temp_dir().join(format!("temzdf-snapshot-{}.pdf", std::process::id()));
        std::fs::copy(fixture("sample.pdf"), &path).unwrap();
        let doc = open(&path).unwrap();
        let pages = doc_info(&doc).unwrap().bounds.len();
        std::fs::write(&path, b"%PDF-1.5 half written").unwrap();
        for p in 0..pages {
            display_list(&doc, p).unwrap_or_else(|e| panic!("page {p}: {e:#}"));
        }
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn opens_fixture_and_reads_a4_pages() {
        let doc = open(&fixture("sample.pdf")).unwrap();
        let pages = page_bounds(&doc).unwrap();
        assert!(pages.len() >= 3, "{} pages", pages.len());
        assert!((pages[0].width() - 595.3).abs() < 1.0);
        assert!((pages[0].height() - 841.9).abs() < 1.0);
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn outline_and_labels() {
        let doc = open(&fixture("sample.pdf")).unwrap();
        let info = doc_info(&doc).unwrap();
        assert_eq!(info.labels, ["1", "2", "3"]);
        let titles: Vec<_> = info.outline.iter().map(|e| (e.title.as_str(), e.depth)).collect();
        assert_eq!(
            titles,
            [
                ("Introduction", 0),
                ("Mathematics", 0),
                ("Filler", 0),
                ("First part", 1),
                ("Second part", 1),
                ("Conclusion", 0)
            ]
        );
        assert_eq!(info.outline[2].descendants, 2);
        let filler = info.outline[2].target.unwrap();
        assert_eq!(filler.page, 1);
        let y = filler.y.expect("hyperref outline entries carry a position");
        assert!(y > 0.0 && y < 300.0, "Section 3 starts near the top of page 2, y={y}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn search_finds_needles_on_every_page() {
        let doc = open(&fixture("sample.pdf")).unwrap();
        let bounds = page_bounds(&doc).unwrap();
        let counts: Vec<usize> =
            (0..bounds.len()).map(|p| search_page(&doc, p, bounds[p], "needle").unwrap().len()).collect();
        assert_eq!(counts, [2, 1, 1], "per-page hits");
        let hit = &search_page(&doc, 0, bounds[0], "NEEDLE").unwrap()[0];
        let [r] = hit.rects[..] else { panic!("one line: {hit:?}") };
        assert!(r.x1 > r.x0 && r.y1 > r.y0 && r.y1 < bounds[0].height(), "{hit:?}");
        assert!(search_page(&doc, 0, bounds[0], "  ").unwrap().is_empty());
    }

    /// A one-page PDF, 300x200 points, drawn by `draw`; font `/F1` is
    /// Helvetica.
    fn one_page(draw: impl FnOnce(&mut Content)) -> Vec<u8> {
        let (catalog, tree, page, font, content) = (Ref::new(1), Ref::new(2), Ref::new(3), Ref::new(4), Ref::new(5));
        let mut pdf = Pdf::new();
        pdf.catalog(catalog).pages(tree);
        pdf.pages(tree).kids([page]).count(1);
        let mut p = pdf.page(page);
        p.parent(tree).media_box(Rect::new(0.0, 0.0, 300.0, 200.0)).contents(content);
        p.resources().fonts().pair(Name(b"F1"), font);
        p.finish();
        pdf.type1_font(font).base_font(Name(b"Helvetica"));
        let mut c = Content::new();
        draw(&mut c);
        pdf.stream(content, &c.finish());
        pdf.finish()
    }

    #[test]
    #[cfg_attr(miri, ignore = "MuPDF is foreign code")]
    fn search_through_actualtext_that_ends_before_its_glyphs() {
        // An ActualText that is all of the start of its glyphs ("Ab" over
        // "Abc"): a debug build of MuPDF failed an assertion extracting the
        // text (stext-device.c, `z != 0`) and aborted the session.
        let doc = open_bytes(&one_page(|c| {
            c.begin_marked_content_with_properties(Name(b"Span")).properties().actual_text(TextStr("Ab"));
            c.begin_text().set_font(Name(b"F1"), 24.0).next_line(20.0, 100.0).show(Str(b"Abc")).end_text();
            c.end_marked_content();
        }))
        .unwrap();
        let bounds = page_bounds(&doc).unwrap();
        assert_eq!(search_page(&doc, 0, bounds[0], "Ab").unwrap().len(), 1);
    }

    #[test]
    #[cfg_attr(miri, ignore = "MuPDF is foreign code")]
    fn a_match_whose_letters_move_up_and_down_is_one_hit() {
        // As in the LaTeX logo: letters raised and lowered, so MuPDF's
        // search makes a quad of each.
        let doc = open_bytes(&one_page(|c| {
            c.begin_text().set_font(Name(b"F1"), 24.0).next_line(20.0, 100.0);
            for (letter, rise) in [(b"L", 0.0), (b"A", 6.0), (b"T", 0.0), (b"E", -6.0), (b"X", 0.0)] {
                c.set_rise(rise).show(Str(letter));
            }
            c.end_text();
        }))
        .unwrap();
        let bounds = page_bounds(&doc).unwrap();
        let hits = search_page(&doc, 0, bounds[0], "latex").unwrap();
        let [hit] = &hits[..] else { panic!("one hit: {hits:?}") };
        // One rectangle, around every letter: no overlapping ones that
        // would tint where they overlap twice.
        let [r] = hit.rects[..] else { panic!("one rectangle: {hit:?}") };
        let l = &search_page(&doc, 0, bounds[0], "l").unwrap()[0].rects[0];
        let x = &search_page(&doc, 0, bounds[0], "x").unwrap()[0].rects[0];
        let a = &search_page(&doc, 0, bounds[0], "a").unwrap()[0].rects[0];
        let e = &search_page(&doc, 0, bounds[0], "e").unwrap()[0].rects[0];
        assert_eq!((r.x0, r.x1), (l.x0, x.x1), "{hit:?}");
        assert_eq!((r.y0, r.y1), (a.y0, e.y1), "from the raised A to the lowered E: {hit:?}");
    }

    #[test]
    #[cfg_attr(miri, ignore = "MuPDF is foreign code")]
    fn a_match_over_a_line_break_keeps_a_rectangle_per_line() {
        let doc = open_bytes(&one_page(|c| {
            c.begin_text().set_font(Name(b"F1"), 24.0);
            c.next_line(20.0, 150.0).show(Str(b"foo"));
            c.next_line(0.0, -40.0).show(Str(b"bar"));
            c.end_text();
        }))
        .unwrap();
        let bounds = page_bounds(&doc).unwrap();
        let hits = search_page(&doc, 0, bounds[0], "foo bar").unwrap();
        let [hit] = &hits[..] else { panic!("one hit: {hits:?}") };
        let [a, b] = hit.rects[..] else { panic!("two rectangles: {hit:?}") };
        assert!(a.y1 <= b.y0, "foo above bar: {hit:?}");
    }

    #[test]
    fn rectangles_merge_by_the_line_their_centre_is_on() {
        let r = |x0, y0, x1, y1| PageRect { x0, y0, x1, y1 };
        let lines = [r(0.0, 0.0, 100.0, 10.0), r(0.0, 20.0, 100.0, 30.0)];
        let rects =
            vec![r(0.0, 1.0, 10.0, 8.0), r(8.0, 3.0, 20.0, 12.0), r(0.0, 20.0, 5.0, 30.0), r(200.0, 0.0, 210.0, 5.0)];
        assert_eq!(
            merge_by_line(rects, &lines),
            [r(0.0, 1.0, 20.0, 12.0), r(0.0, 20.0, 5.0, 30.0), r(200.0, 0.0, 210.0, 5.0)],
            "one per line, the one on no line as it was"
        );
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn links_internal_and_external() {
        let doc = open(&fixture("sample.pdf")).unwrap();
        let bounds = page_bounds(&doc).unwrap();
        let links = page_links(&doc, 0, bounds[0]).unwrap();
        assert!(links.iter().any(|l| l.target == LinkTarget::External("https://example.com/".into())), "{links:?}");
        // The TOC and \ref links point inside the document; "Filler" is on page 2.
        assert!(links.iter().any(|l| matches!(l.target, LinkTarget::Internal(Target { page: 1, .. }))), "{links:?}");
        for l in &links {
            assert!(l.rect.x1 > l.rect.x0 && l.rect.y1 > l.rect.y0);
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn completeness_check() {
        let dir = std::env::temp_dir().join(format!("temzdf-complete-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let full = std::fs::read(fixture("sample.pdf")).unwrap();
        let p = dir.join("a.pdf");
        std::fs::write(&p, &full).unwrap();
        assert!(looks_complete(&p).unwrap());
        std::fs::write(&p, &full[..full.len() / 2]).unwrap();
        assert!(!looks_complete(&p).unwrap(), "truncated file");
        std::fs::write(&p, b"").unwrap();
        assert!(!looks_complete(&p).unwrap());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    #[cfg_attr(miri, ignore = "Miri cannot spawn processes (fixtures, programs)")]
    fn tiles_match_full_render() {
        let doc = open(&fixture("sample.pdf")).unwrap();
        let bounds = page_bounds(&doc).unwrap()[0];
        let list = display_list(&doc, 0).unwrap();
        let scale = 1.5;
        let (w, h) = bounds.pixel_size(scale);
        let full = render(&list, bounds, scale, PixelRect { x: 0, y: 0, w, h }).unwrap();
        assert!(full.as_chunks::<4>().0.iter().any(|p| p[0] < 128), "page has dark (text) pixels");
        let tile = PixelRect { x: 200, y: 300, w: 128, h: 96 };
        let part = render(&list, bounds, scale, tile).unwrap();
        for row in 0..tile.h as usize {
            let a = &part[row * tile.w as usize * 4..(row + 1) * tile.w as usize * 4];
            let start = ((tile.y as usize + row) * w as usize + tile.x as usize) * 4;
            assert_eq!(a, &full[start..start + tile.w as usize * 4], "row {row}");
        }
    }
}

/// Bytes on the wire for one rendered tile at different zlib levels and pixel
/// formats. Run with `cargo test -p temzdf-pdfcore tile_wire_size -- --ignored --nocapture`.
#[cfg(test)]
#[test]
#[ignore = "measurement, prints a table"]
fn tile_wire_size() {
    use std::io::Write;
    use std::time::Instant;
    let doc = open(&fixture("sample.pdf")).unwrap();
    let bounds = page_bounds(&doc).unwrap();
    let list = display_list(&doc, 1).unwrap();
    let rgba = render(&list, bounds[1], 1.5, PixelRect { x: 0, y: 0, w: 512, h: 512 }).unwrap();
    let rgb: Vec<u8> = rgba.as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect();
    println!("raw rgba {} rgb {}", rgba.len(), rgb.len());
    for level in [1, 2, 4, 6, 9] {
        for (name, data) in [("rgba", &rgba), ("rgb", &rgb)] {
            let t = Instant::now();
            let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::new(level));
            e.write_all(data).unwrap();
            let z = e.finish().unwrap();
            println!("level {level} {name:4} {:>7} bytes  {:>5.1} ms", z.len(), t.elapsed().as_secs_f64() * 1e3);
        }
    }
}
