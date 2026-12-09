//! Text editing panes (`edit`): buffers of `temzdf-texteditor`, the panes
//! showing them, and the `text.*` primitives scripts build editors from
//! (doc/design/text-editor.md). The pane kind and its default mode are
//! `edit`; typed text goes into the buffer in pass-through modes, as an
//! input pane's does.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use temzdf_protocol::script::ScriptValue;
use temzdf_scene::{CursorShape, Frame, TextGrid};
use temzdf_texteditor::file::{self, FileInfo};
use temzdf_texteditor::{
    Buffer, Cursor, Edited, Found, Highlights, LineEnding, Origin, Pattern, Position, Range, Reveal, SearchOptions,
    SelectionKind, StepKind, Text, TextEdit, View, ViewUnit,
};

use super::{BufferId, Kind, Outcome, PaneId, Session, Spot};

/// The buffer lines a text pane shows (`PaneScrolled`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Shown {
    buf: BufferId,
    first: usize,
    last: usize,
}

/// A text buffer and its file.
pub(super) struct TextEntry {
    pub buf: Buffer,
    pub file: Option<FileInfo>,
    /// What lists and the status line call it.
    pub name: String,
    /// The invocation its undo tree last heard of (a new one ends a step).
    invocation: u64,
    /// The base mode of panes showing it, chosen when it was made.
    pub basemode: Option<String>,
    /// Watches its file (kept alive here).
    watcher: Option<temzdf_watchfs::FileWatcher>,
    /// Why watching its file failed last, said once.
    watch_error: Option<String>,
    /// The modification time last told in FileChangedOnDisk (once per
    /// change, however many events it makes).
    disk_seen: Option<std::time::SystemTime>,
    /// Its attributes (Vim's buftype, several at once): [`BUFFER_ATTRS`].
    pub attrs: Vec<String>,
    /// Its swap file (o.swapfile), and one of a session gone found when its
    /// file was opened (waiting for SwapExists to be answered).
    pub swap: Option<super::swap::Swap>,
    pub found: Option<super::swap::Found>,
    /// A Markdown viewer's drawing of this document.
    pub markdown: Option<super::markdown::MdId>,
}

/// The attributes a text buffer may have, and what each does.
pub(super) const BUFFER_ATTRS: &[(&str, &str)] = &[
    ("nofile", "tied to no file: never modified (nothing to lose), written only to a path given"),
    ("unlisted", "for a script's own use: buffers() leaves it out (buffers({ all: true }) lists it)"),
    ("readonly", "written only with force (Vim's 'readonly')"),
    (
        "nomodifiable",
        "its text cannot be changed: edits, undo and reload fail (Vim's 'nomodifiable'; the Markdown viewer's text)",
    ),
];

/// What to tell the user when watching `path` failed: auto-reload is off
/// and why. Nothing when its directory is not there (a new file in a
/// directory still to make): it is watched again once written.
pub(super) fn watch_failed(path: &std::path::Path, e: &temzdf_watchfs::Error) -> Option<String> {
    if matches!(e.kind, temzdf_watchfs::ErrorKind::PathNotFound) {
        return None;
    }
    Some(format!("{}: {}", crate::paths::display_name(path), temzdf_watchfs::describe(e)))
}

/// The error an edit of a `nomodifiable` buffer gets (Vim's E21).
pub(super) const NOT_MODIFIABLE: &str = "the buffer is not modifiable";

/// Attributes from a script's list, each known.
pub(super) fn parse_attrs(v: Option<&ScriptValue>) -> Result<Vec<String>, String> {
    let Some(v) = v.filter(|v| **v != ScriptValue::Null) else { return Ok(Vec::new()) };
    let ScriptValue::List(l) = v else { return Err("attrs: a list of names".into()) };
    let mut out = Vec::new();
    for a in l {
        let a = a.as_str().ok_or("attrs: a list of names")?;
        if !BUFFER_ATTRS.iter().any(|(n, _)| *n == a) {
            let known: Vec<_> = BUFFER_ATTRS.iter().map(|(n, _)| *n).collect();
            return Err(format!("no buffer attribute {a:?} (known: {})", known.join(", ")));
        }
        if !out.iter().any(|o| o == a) {
            out.push(a.to_owned());
        }
    }
    Ok(out)
}

impl TextEntry {
    pub(super) fn has(&self, attr: &str) -> bool {
        self.attrs.iter().any(|a| a == attr)
    }

    /// Unsaved changes (a `nofile` buffer has none to lose).
    pub(super) fn modified(&self) -> bool {
        !self.has("nofile") && self.buf.modified()
    }

    pub(super) fn attrs_value(&self) -> ScriptValue {
        ScriptValue::List(self.attrs.iter().map(|a| ScriptValue::Str(a.clone())).collect())
    }
}

/// A text pane: its view of the buffer, its cursor's shape, and the
/// options it sets for itself.
pub(super) struct TextView {
    pub view: View,
    pub shape: CursorShape,
    pub local: LocalOptions,
    /// Where the left button went down (a Markdown viewer's link click).
    pub press: Option<usize>,
    /// Wheel rows not yet scrolled.
    pub wheel: termpix_core::input::WheelAccumulator,
}

/// Options a pane sets for itself over the session's (Vim's window-local
/// options; `text.setOptions`): a prompt goes without wrapping and numbers.
#[derive(Clone, Debug, Default)]
pub(super) struct LocalOptions {
    pub wrap: Option<bool>,
    pub number: Option<temzdf_texteditor::NumberMode>,
    pub cursorline: Option<bool>,
    pub scrolloff: Option<usize>,
    /// Highlight groups drawn as others in the pane (Neovim's
    /// `winhighlight`; the session has none).
    pub highlights: HashMap<String, String>,
}

impl TextView {
    /// The session's options `o`, then the pane's own over them.
    pub(super) fn apply(&mut self, o: &super::TextOptions) {
        let v = &mut self.view;
        v.layout = o.layout.clone();
        v.layout.wrap = self.local.wrap.unwrap_or(o.layout.wrap);
        v.number = self.local.number.unwrap_or(o.number);
        v.cursorline = self.local.cursorline.unwrap_or(o.cursorline);
        v.scrolloff = self.local.scrolloff.unwrap_or(o.scrolloff);
        v.highlights.clone_from(&self.local.highlights);
    }
}

/// Where text buffers' undo files go (o.undofile): `undo` in the state
/// directory ([`temzdf_protocol::state_dir`]).
pub(super) fn undo_dir() -> Option<PathBuf> {
    temzdf_protocol::state_dir().map(|d| d.join("undo"))
}

/// A directory option's value (`o.undodir`, `o.directory`): null or ""
/// the `default`, `~/` the home directory, a relative path from where the
/// server runs (made absolute).
pub(super) fn dir_option(value: Option<String>, default: fn() -> Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    let Some(v) = value.filter(|v| !v.is_empty()) else { return Ok(default()) };
    let path = match v.strip_prefix("~/").or(if v == "~" { Some("") } else { None }) {
        Some(rest) => {
            let home = std::env::var_os("HOME").ok_or("~: HOME is not set")?;
            PathBuf::from(home).join(rest)
        }
        None => PathBuf::from(&v),
    };
    std::path::absolute(&path).map(Some).map_err(|e| format!("{v}: {e}"))
}

/// The undo file of `file` in `dir` (its path hashed; the file names the
/// path inside too, so a collision is no mistake).
pub(super) fn undo_file_of(dir: &Path, file: &Path) -> PathBuf {
    let name = temzdf_texteditor::fnv1a(file.as_os_str().as_encoded_bytes().iter().copied());
    dir.join(format!("{name}.json"))
}

/// Write `buf`'s undo tree as the undo file of `file` (just saved): only the
/// user may read it (deleted text is in it), and it is replaced whole.
fn write_undo_file(dir: Option<&Path>, buf: &Buffer, file: &Path) -> Result<(), String> {
    let dir = dir.ok_or("no state directory (HOME and XDG_STATE_HOME unset)")?;
    let json = buf.undo_tree().to_file(buf.text(), file);
    super::files::write_private(&undo_file_of(dir, file), json.as_bytes())
}

/// The undo tree kept for `file`, read as `text`; none when there is none,
/// or it is for other text (changed elsewhere since) or broken (said in the
/// log).
fn read_undo_file(dir: Option<&Path>, text: &Text, file: &Path) -> Option<temzdf_texteditor::UndoTree> {
    let path = undo_file_of(dir?, file);
    let json = std::fs::read_to_string(&path).ok()?;
    match temzdf_texteditor::UndoTree::from_file(&json, text, file) {
        Ok(tree) => Some(tree),
        Err(e) => {
            if !e.contains("changed since") {
                eprintln!("temzdf: {}: {e}", path.display());
            }
            None
        }
    }
}

/// What a text buffer's name is followed by: `[+]` unsaved changes, `[RO]`
/// read-only (as Neovim's).
fn flags(t: &TextEntry) -> &'static str {
    match (t.modified(), t.has("readonly")) {
        (true, true) => " [+][RO]",
        (true, false) => " [+]",
        (false, true) => " [RO]",
        (false, false) => "",
    }
}

/// A number column's mode by name.
/// The option `number`'s values, used both ways (setting it, a pane's own
/// with `setLocal`, and reading it).
pub(super) const NUMBER_MODES: &[(&str, temzdf_texteditor::NumberMode)] = {
    use temzdf_texteditor::NumberMode;
    &[
        ("off", NumberMode::Off),
        ("absolute", NumberMode::Absolute),
        ("relative", NumberMode::Relative),
        ("both", NumberMode::Both),
    ]
};

pub(super) fn number_mode(name: Option<&str>) -> Option<temzdf_texteditor::NumberMode> {
    super::options::by_name(NUMBER_MODES, name)
}

/// A text buffer's name: its file's, or `[No Name]` without one (as Vim's).
fn name_of(path: Option<&Path>) -> String {
    path.map_or_else(|| "[No Name]".into(), crate::paths::display_name)
}

/// `{ line, character }` from a script.
pub(super) fn position(v: &ScriptValue) -> Option<Position> {
    let n = |k: &str| v.get(k)?.as_num().map(|n| n.max(0.0) as usize);
    Some(Position { line: n("line")?, character: n("character")? })
}

fn range(v: &ScriptValue) -> Option<Range> {
    Some(Range { start: position(v.get("start")?)?, end: position(v.get("end")?)? })
}

pub(super) fn position_value(p: Position) -> ScriptValue {
    ScriptValue::map([("line", ScriptValue::Num(p.line as f64)), ("character", ScriptValue::Num(p.character as f64))])
}

fn range_value(text: &Text, a: usize, b: usize) -> ScriptValue {
    ScriptValue::map([("start", position_value(text.position(a))), ("end", position_value(text.position(b)))])
}

/// Virtual text: a list of `{ text, style? }` or plain strings.
fn virt_chunks(v: Option<&ScriptValue>, what: &str) -> Result<Vec<temzdf_texteditor::VirtChunk>, String> {
    use temzdf_texteditor::VirtChunk;
    match v {
        None | Some(ScriptValue::Null) => Ok(Vec::new()),
        Some(ScriptValue::List(l)) => l
            .iter()
            .map(|c| match c {
                ScriptValue::Str(s) => Ok(VirtChunk { text: s.clone(), style: None }),
                c => Ok(VirtChunk {
                    text: c
                        .get("text")
                        .and_then(ScriptValue::as_str)
                        .ok_or(format!("{what}: {{ text, style? }}"))?
                        .to_owned(),
                    style: c.get("style").and_then(ScriptValue::as_str).map(str::to_owned),
                }),
            })
            .collect(),
        Some(_) => Err(format!("{what}: a list of {{ text, style? }}")),
    }
}

/// Virtual text as a plain string or a list of chunks.
fn virt_text_or_str(v: Option<&ScriptValue>, what: &str) -> Result<Vec<temzdf_texteditor::VirtChunk>, String> {
    match v {
        Some(ScriptValue::Str(s)) => Ok(vec![temzdf_texteditor::VirtChunk { text: s.clone(), style: None }]),
        v => virt_chunks(v, what),
    }
}

/// An image read with loadImage: `{ image, alt?, maxCols?, maxRows? }`.
fn parse_virt_image(
    loaded: &super::images::LoadedImages,
    v: Option<&ScriptValue>,
    what: &str,
) -> Result<Option<temzdf_texteditor::VirtImage>, String> {
    let Some(v) = v.filter(|v| !matches!(v, ScriptValue::Null)) else { return Ok(None) };
    let id = v.get("image").and_then(ScriptValue::as_num).ok_or(format!("{what}: {{ image, alt?, maxCols? }}"))? as u64;
    let l = loaded.get(&id).ok_or_else(|| format!("{what}: no image {id} (loadImage)"))?;
    Ok(Some(temzdf_texteditor::VirtImage {
        id,
        width: l.width,
        height: l.height,
        alt: v.get("alt").and_then(ScriptValue::as_str).unwrap_or("").to_owned(),
        max_cols: v.get("maxCols").and_then(ScriptValue::as_num).map(|n| n.max(1.0) as usize),
        max_rows: v.get("maxRows").and_then(ScriptValue::as_num).map(|n| n.max(1.0) as usize),
        missing: false,
    }))
}

fn kind_name(k: SelectionKind) -> &'static str {
    match k {
        SelectionKind::Char => "char",
        SelectionKind::Line => "line",
        SelectionKind::Block => "block",
    }
}

fn selection_kind(name: Option<&str>) -> Result<SelectionKind, String> {
    Ok(match name {
        None | Some("char") => SelectionKind::Char,
        Some("line") => SelectionKind::Line,
        Some("block") => SelectionKind::Block,
        Some(other) => return Err(format!("no selection kind {other:?} (char, line, block)")),
    })
}

fn cursor_shape(name: &str) -> Result<CursorShape, String> {
    let blink = name.ends_with("-blink");
    Ok(match name.trim_end_matches("-blink") {
        "default" => CursorShape::Default,
        "block" => CursorShape::Block { blink },
        "bar" => CursorShape::Bar { blink },
        "underline" => CursorShape::Underline { blink },
        other => return Err(format!("no cursor style {other:?} (block, bar, underline, default; -blink)")),
    })
}

impl Session {
    /// The view a new pane on `buf` starts with: the options, and the
    /// cursor of another pane on it (a split shows the same place).
    pub(super) fn text_view_for(&self, buf: BufferId, pane: PaneId) -> TextView {
        let mut tv = self.text_view(pane);
        if let Some(other) = self.panes.values().find_map(|e| match &e.kind {
            Kind::Text { buf: b, view } if *b == buf => Some(view.view.cursor),
            _ => None,
        }) {
            tv.view.cursor = Cursor { anchor: None, ..other };
        }
        tv
    }

    /// The view a new text pane starts with, from the options.
    fn text_view(&self, pane: PaneId) -> TextView {
        // Decorations shown only in it count there (inline virtual text).
        let view = View { pane: Some(pane), ..View::default() };
        let mut tv = TextView {
            view,
            shape: CursorShape::Default,
            local: LocalOptions::default(),
            press: None,
            wheel: Default::default(),
        };
        tv.apply(&self.options.text);
        tv
    }

    /// Open `path` as text in a new pane at `spot`: the buffer already
    /// showing it if any. A missing file is a new one when `create`.
    pub(super) fn open_text(&mut self, path: &Path, spot: Spot, create: bool) -> anyhow::Result<PaneId> {
        self.open_text_as(path, spot, create, None)
    }

    /// [`open_text`](Self::open_text) in `encoding` (an Encoding Standard
    /// label), for a file that is not UTF-8.
    pub(super) fn open_text_as(
        &mut self,
        path: &Path,
        spot: Spot,
        create: bool,
        encoding: Option<&str>,
    ) -> anyhow::Result<PaneId> {
        let canonical = crate::paths::canonical(path);
        let open = self.texts.iter().filter_map(|(&id, t)| Some((id, t.file.as_ref()?.path.as_path())));
        let buf = match temzdf_paths::find(&canonical, open, self.options.fileignorecase) {
            Some(id) => id,
            None => {
                let (text, info) = match file::read_as(&canonical, encoding) {
                    Ok(read) => read,
                    Err(_) if create && !canonical.exists() => (
                        Text::default(),
                        FileInfo { path: canonical.clone(), encoding: "utf-8".into(), ..FileInfo::default() },
                    ),
                    Err(e) => anyhow::bail!(e),
                };
                // Its undo tree, kept when it was written (o.undofile).
                let undo = self
                    .options
                    .undofile
                    .then(|| read_undo_file(self.undo_dir.as_deref(), &text, &info.path))
                    .flatten();
                let buf = self.add_text_buffer(text, Some(info));
                if let Some(tree) = undo {
                    *self.texts.get_mut(&buf).expect("made").buf.undo_tree_mut() = tree;
                }
                self.swap_opened(buf);
                buf
            }
        };
        // Into an existing pane (`:e`) it shows the buffer instead.
        let pane = self.add_pane(buf, spot).map_err(anyhow::Error::msg)?;
        Ok(pane.expect("a text shows at once"))
    }

    /// A new text buffer (no pane), with its file if any.
    pub(super) fn add_text_buffer(&mut self, text: Text, file: Option<FileInfo>) -> BufferId {
        let id = self.new_text_buffer(text, file);
        self.buffer_created(id);
        id
    }

    /// A new text buffer, without `BufferCreated` (a Markdown viewer's
    /// drawing: scripts see its document).
    pub(super) fn new_text_buffer(&mut self, text: Text, file: Option<FileInfo>) -> BufferId {
        let id = self.alloc_id();
        let buf = Buffer::new(text, file.as_ref().map_or(LineEnding::Lf, |f| f.line_ending));
        let name = name_of(file.as_ref().map(|f| f.path.as_path()));
        self.texts.insert(
            id,
            TextEntry {
                buf,
                file,
                name,
                invocation: 0,
                basemode: None,
                watcher: None,
                watch_error: None,
                disk_seen: None,
                attrs: Vec::new(),
                swap: None,
                found: None,
                markdown: None,
            },
        );
        self.watch_text(id);
        id
    }

    /// The history starts again from `pane`'s base mode (it gained the focus,
    /// or its base changed).
    pub(super) fn reset_mode(&mut self, pane: PaneId) {
        let old = self.history.current().to_owned();
        let mode = self.pane_mode(pane);
        self.history.reset(&mode);
        self.mode_changed(&old);
    }

    /// Leave the current mode, back to the one below it.
    pub(super) fn leave_mode(&mut self) {
        let old = self.history.current().to_owned();
        self.history.pop();
        self.mode_changed(&old);
    }

    /// Pane `id`'s view follows its size.
    pub(super) fn fit_text_view(&mut self, id: PaneId) {
        let Some(e) = self.panes.get_mut(&id) else { return };
        let content = e.content();
        if let Kind::Text { buf, view } = &mut e.kind
            && let Some(t) = self.texts.get(buf)
        {
            let (w, h) = (content.w.max(1) as u16, content.h.max(1) as u16);
            let cell = (self.geometry.cell.width, self.geometry.cell.height);
            if (view.view.width, view.view.height, view.view.cell) != (w, h, cell) {
                (view.view.width, view.view.height, view.view.cell) = (w, h, cell);
                view.view.relayout(&t.buf);
            }
        }
        // A Markdown viewer is drawn for its width.
        self.md_fit(id);
    }

    /// The text pane `pane` (the focused one for `None`) and its buffer.
    pub(super) fn text_target(&self, pane: Option<PaneId>) -> Result<(PaneId, BufferId), String> {
        let pane = pane.unwrap_or(self.focus());
        match self.panes.get(&pane).map(|e| &e.kind) {
            Some(Kind::Text { buf, .. }) => Ok((pane, *buf)),
            Some(_) => Err(format!("pane {pane} is not a text pane")),
            None => Err(format!("no pane {pane}")),
        }
    }

    fn view_mut(&mut self, pane: PaneId) -> Option<&mut TextView> {
        match self.panes.get_mut(&pane).map(|e| &mut e.kind) {
            Some(Kind::Text { view, .. }) => Some(view),
            _ => None,
        }
    }

    /// Apply edits to `buf` from `pane`, as one batch: every pane on it
    /// follows, and `pane` keeps its cursor in sight.
    pub(super) fn text_apply(
        &mut self,
        pane: PaneId,
        buf: BufferId,
        edits: Vec<TextEdit>,
        kind: StepKind,
    ) -> Result<(), String> {
        let cursor = self.view_mut(pane).map(|v| v.view.cursor).unwrap_or_default();
        let invocation = self.invocation;
        let t = self.texts.get_mut(&buf).ok_or("its buffer is gone")?;
        if t.has("nomodifiable") {
            return Err(NOT_MODIFIABLE.into());
        }
        if t.invocation != invocation {
            t.invocation = invocation;
            t.buf.undo_tree_mut().invocation();
        }
        let edited = t.buf.edit(edits, Origin { kind, pane: Some(pane), cursor }).map_err(|e| e.to_string())?;
        self.text_follow(buf, &edited, pane);
        let cause = if kind == StepKind::Typing { "typing" } else { "script" };
        self.text_changed(buf, &edited, cause);
        Ok(())
    }

    /// `TextChanged(buffer, { changes, version, cause, invocation })`: the
    /// changes in positions before them, with the invocation they happened
    /// in (none from hooks, timers or tasks).
    pub(super) fn text_changed(&mut self, buf: BufferId, edited: &Edited, cause: &str) {
        if edited.reported.is_empty() || !self.script.hooks_on("TextChanged") {
            return;
        }
        let Some(t) = self.texts.get(&buf) else { return };
        let changes = edited
            .reported
            .iter()
            .map(|r| {
                ScriptValue::map([
                    (
                        "range",
                        ScriptValue::map([
                            ("start", position_value(r.range.start)),
                            ("end", position_value(r.range.end)),
                        ]),
                    ),
                    ("rangeLength", ScriptValue::Num(r.range_length as f64)),
                    ("text", ScriptValue::Str(r.text.clone())),
                ])
            })
            .collect();
        let invocation = match self.current_invocation {
            Some(n) if !self.script.in_hook() => ScriptValue::Num(n as f64),
            _ => ScriptValue::Null,
        };
        let info = ScriptValue::map([
            ("changes", ScriptValue::List(changes)),
            ("version", ScriptValue::Num(t.buf.version() as f64)),
            ("cause", ScriptValue::Str(cause.into())),
            ("invocation", invocation),
        ]);
        self.event("TextChanged", vec![ScriptValue::Num(buf as f64), info]);
    }

    /// The lines every text pane shows now (those on other tab pages and
    /// hidden floats too: what they would show).
    fn lines_in_sight(&self) -> HashMap<PaneId, Shown> {
        self.panes
            .iter()
            .filter_map(|(id, e)| {
                let Kind::Text { buf, view } = &e.kind else { return None };
                let (first, last) = view.view.visible_lines(&self.texts.get(buf)?.buf);
                Some((*id, Shown { buf: *buf, first, last }))
            })
            .collect()
    }

    /// The first `PaneScrolled` hook: what the panes show now is no news.
    pub(super) fn watch_scrolled(&mut self) {
        if self.scrolled.is_none() {
            self.scrolled = Some(self.lines_in_sight());
        }
    }

    /// `PaneScrolled(pane, { buffer, first, last, previous })` for each text
    /// pane whose lines in sight changed since the last look (at the safe
    /// point, so once for everything an invocation and its hooks did):
    /// `previous` the lines then, undefined when the pane is new or showed
    /// another buffer.
    pub(super) fn scrolled_events(&mut self) -> Vec<(String, Vec<ScriptValue>)> {
        if !self.script.hooks_on("PaneScrolled") {
            self.scrolled = None;
            return Vec::new();
        }
        let now = self.lines_in_sight();
        let before = self.scrolled.replace(now.clone()).unwrap_or_default();
        let mut changed: Vec<(PaneId, Shown)> = now.into_iter().filter(|(id, s)| before.get(id) != Some(s)).collect();
        changed.sort_by_key(|(id, _)| *id);
        let lines =
            |s: &Shown| [("first", ScriptValue::Num(s.first as f64)), ("last", ScriptValue::Num(s.last as f64))];
        changed
            .into_iter()
            .map(|(id, s)| {
                let previous = before
                    .get(&id)
                    .filter(|p| p.buf == s.buf)
                    .map_or(ScriptValue::Null, |p| ScriptValue::map(lines(p)));
                let [first, last] = lines(&s);
                let info =
                    ScriptValue::map([("buffer", ScriptValue::Num(s.buf as f64)), first, last, ("previous", previous)]);
                ("PaneScrolled".to_owned(), vec![ScriptValue::Num(id as f64), info])
            })
            .collect()
    }

    /// The panes on `buf` follow what changed; the cursor undo or redo
    /// restores goes to its pane (or `by`'s when that one is gone).
    fn text_follow(&mut self, buf: BufferId, edited: &Edited, by: PaneId) {
        self.swap_changed(buf);
        let Some(t) = self.texts.get(&buf) else { return };
        let restore = edited.cursor.map(|(p, c)| {
            let p = p
                .filter(|p| matches!(self.panes.get(p).map(|e| &e.kind), Some(Kind::Text { buf: b, .. }) if *b == buf));
            (p.unwrap_or(by), c)
        });
        for (id, e) in &mut self.panes {
            let Kind::Text { buf: b, view } = &mut e.kind else { continue };
            if *b != buf {
                continue;
            }
            for batch in &edited.batches {
                view.view.follow(&t.buf, batch);
            }
            if let Some((p, c)) = restore
                && p == *id
            {
                view.view.cursor = c;
            }
            if *id == by || restore.is_some_and(|(p, _)| p == *id) {
                let pos = view.view.cursor.pos;
                view.view.reveal(&t.buf, pos, Reveal::Minimal);
            }
        }
    }

    /// Typed text (keys no mapping took, input-method text, pastes) into
    /// the focused text pane, replacing its selection.
    pub(super) fn text_type(&mut self, s: &str) -> Result<Outcome, String> {
        let (pane, buf) = self.text_target(None)?;
        if s.is_empty() {
            return Ok(Outcome::None);
        }
        // Before the selection collapses.
        if self.texts.get(&buf).is_some_and(|t| t.has("nomodifiable")) {
            return Err(NOT_MODIFIABLE.into());
        }
        let c = self.view_mut(pane).map(|v| v.view.cursor).unwrap_or_default();
        let (a, b) = match c.selection() {
            Some((a, b, SelectionKind::Char)) => (a, b),
            _ => (c.pos, c.pos),
        };
        if let Some(v) = self.view_mut(pane) {
            v.view.cursor = Cursor::at(a);
        }
        self.text_apply(pane, buf, vec![TextEdit::new(a, b, s)], StepKind::Typing)?;
        // After what was typed (a replaced selection's start stays before
        // the replacement otherwise).
        let after = a + s.chars().count();
        if let Some(t) = self.texts.get(&buf)
            && let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind)
        {
            view.view.set_cursor(&t.buf, after, false);
        }
        Ok(Outcome::Redraw)
    }

    /// Write `buf` (to `path`, which becomes its file, when given).
    fn text_write(&mut self, buf: BufferId, path: Option<PathBuf>, force: bool) -> Result<(), String> {
        let t = self.texts.get_mut(&buf).ok_or_else(|| format!("no text buffer {buf}"))?;
        if !force && t.has("readonly") {
            return Err("the buffer is read-only (write with force)".into());
        }
        if path.is_none() && t.has("nofile") {
            return Err("a nofile buffer is written only to a path given (write({ path }))".into());
        }
        let mut info = match (path, &t.file) {
            (Some(p), Some(f)) => FileInfo { path: crate::paths::canonical(&p), mtime: None, ..f.clone() },
            (Some(p), None) => FileInfo {
                path: crate::paths::canonical(&p),
                encoding: "utf-8".into(),
                line_ending: t.buf.line_ending,
                ..FileInfo::default()
            },
            (None, Some(f)) => f.clone(),
            (None, None) => return Err("no file name (write({ path }))".into()),
        };
        info.line_ending = t.buf.line_ending;
        info.mtime = file::write(t.buf.text(), &info, force)?;
        // There now: its canonical name (a part that was missing, or the
        // case the file system keeps), which its undo and swap files and
        // other sessions go by.
        info.path = crate::paths::canonical(&info.path);
        t.name = name_of(Some(&info.path));
        t.file = Some(info);
        t.buf.undo_tree_mut().mark_saved();
        // Its undo tree beside it (o.undofile): a failure there is said,
        // the file is written all the same.
        let undo = (self.options.undofile && !t.has("nofile"))
            .then(|| t.file.as_ref().map(|f| write_undo_file(self.undo_dir.as_deref(), &t.buf, &f.path)))
            .flatten();
        // Its file may be another one now.
        self.watch_text(buf);
        if let Err(e) = self.write_swap(buf) {
            eprintln!("temzdf: swap file: {e}");
        }
        if let Some(Err(e)) = undo {
            self.message(&format!("undo file: {e}"));
        }
        Ok(())
    }

    /// Watch text buffer `buf`'s file (if it has one): changes made
    /// elsewhere come as `SessionEvent::TextFile`.
    fn watch_text(&mut self, buf: BufferId) {
        let events = self.events.clone();
        let Some(t) = self.texts.get_mut(&buf) else { return };
        let Some(f) = &t.file else {
            t.watcher = None;
            return;
        };
        let (watcher, error) = match temzdf_watchfs::watch_file(&f.path, move || {
            events(super::SessionEvent::TextFile(buf));
        }) {
            Ok(w) => (Some(w), None),
            Err(e) => (None, watch_failed(&f.path, &e)),
        };
        t.watcher = watcher;
        // Said once, not again at each write while it keeps failing alike.
        let say = error.is_some() && error != t.watch_error;
        t.watch_error = error.clone();
        if say && let Some(m) = error {
            self.message(&m);
        }
    }

    /// A watcher saw `buf`'s file change: when it differs from what was
    /// read or written (its modification time), `FileChangedOnDisk(buf)`,
    /// once per change. Reloading is the scripts' policy.
    pub(super) fn text_file_changed(&mut self, buf: BufferId) {
        let Some(t) = self.texts.get_mut(&buf) else { return };
        let Some(f) = &t.file else { return };
        let Ok(now) = std::fs::metadata(&f.path).and_then(|m| m.modified()) else { return };
        if Some(now) == f.mtime || Some(now) == t.disk_seen {
            return;
        }
        t.disk_seen = Some(now);
        self.event("FileChangedOnDisk", vec![ScriptValue::Num(buf as f64)]);
    }

    /// Read `buf`'s file again: the difference as one undoable edit (marks
    /// and cursors outside it stay), then it is the saved state; and watch
    /// it again (`reload()`: a watcher stopped comes back), a failure said
    /// again even when it fails alike (asked for, it is news).
    /// `diff_timeout` limits the diff (see `Buffer::reload`).
    pub(super) fn text_reload(&mut self, buf: BufferId, diff_timeout: Option<Duration>) -> Result<(), String> {
        let t = self.texts.get(&buf).ok_or_else(|| format!("no text buffer {buf}"))?;
        if t.has("nomodifiable") {
            return Err(NOT_MODIFIABLE.into());
        }
        let path = t.file.as_ref().map(|f| f.path.clone()).ok_or("the buffer has no file")?;
        let encoding = t.file.as_ref().map(|f| f.encoding.clone()).filter(|e| e != "utf-8");
        let (text, info) = file::read_as(&path, encoding.as_deref())?;
        let pane = self.panes.iter().find_map(|(id, e)| match &e.kind {
            Kind::Text { buf: b, .. } if *b == buf => Some(*id),
            _ => None,
        });
        let cursor = pane.and_then(|p| self.view_mut(p)).map(|v| v.view.cursor).unwrap_or_default();
        let t = self.texts.get_mut(&buf).expect("found");
        let edited = t
            .buf
            .reload(&text.to_string(), Origin { kind: StepKind::Other, pane, cursor }, diff_timeout)
            .map_err(|e| e.to_string())?;
        t.buf.line_ending = info.line_ending;
        (t.file, t.disk_seen) = (Some(info), None);
        if let Some(p) = pane {
            self.text_follow(buf, &edited, p);
        }
        self.text_changed(buf, &edited, "reload");
        if let Some(t) = self.texts.get_mut(&buf) {
            t.watch_error = None;
        }
        self.watch_text(buf);
        Ok(())
    }

    /// A text pane's frame and status bar.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn text_frame(
        t: Option<&TextEntry>,
        tv: &TextView,
        pane: PaneId,
        focused: bool,
        hl: &Highlights,
        patterns: &[(String, Pattern, String)],
        images: &super::images::LoadedImages,
        cell: termpix_core::geom::CellSize,
    ) -> Frame {
        let Some(t) = t else { return Frame::default() };
        let painted: Vec<(&Pattern, &str)> = patterns.iter().map(|(_, p, s)| (p, s.as_str())).collect();
        let drawn = temzdf_texteditor::render(&t.buf, &tv.view, hl, Some(pane), focused, &painted);
        // Images over holes in the text; their alt text where they cannot be.
        let (layers, holes, fallback_text) = super::images::image_layers(&drawn.images, images, cell);
        let text = crate::clip::text_pieces(TextGrid { col: 0, row: 0, rows: drawn.rows }, &holes);
        Frame {
            layers,
            fallback_text,
            text,
            cursor: drawn.cursor,
            cursor_shape: tv.shape,
            title: Self::text_title(t),
            ..Frame::default()
        }
    }

    /// What a text pane's frame is titled: the buffer's name and flags.
    pub(super) fn text_title(t: &TextEntry) -> String {
        format!("{}{}", t.name, flags(t))
    }

    pub(super) fn text_status(t: Option<&TextEntry>, tv: &TextView, mode: &str) -> termpix_ui::StatusBar {
        let Some(t) = t else { return termpix_ui::StatusBar::default() };
        let text = t.buf.text();
        let pos = text.position(tv.view.cursor.pos);
        let lines = text.line_count();
        let pct = if lines <= 1 { 100 } else { (pos.line * 100) / (lines - 1) };
        let (enc, eol) = (
            t.file.as_ref().map_or("utf-8", |f| f.encoding.as_str()),
            match t.buf.line_ending {
                LineEnding::Lf => "lf",
                LineEnding::CrLf => "crlf",
            },
        );
        let bom = if t.file.as_ref().is_some_and(|f| f.bom) { "-bom" } else { "" };
        termpix_ui::StatusBar {
            left: format!("{}{}", t.name, flags(t)),
            right: format!("{mode}  {enc}{bom} {eol}  {}:{}  {pct}%", pos.line + 1, pos.character + 1),
            ..Default::default()
        }
    }

    /// The `text.*` and `buffer.*` commands (and the file commands of text buffers);
    /// `None` for other names.
    pub(super) fn text_command(
        &mut self,
        name: &str,
        args: &[ScriptValue],
    ) -> Option<Result<(ScriptValue, Outcome), String>> {
        let result = match name {
            "open-file" | "new-buffer" | "write" => self.text_file_command(name, args),
            "set-buffer-attrs" => self.set_buffer_attrs(args),
            "swap-info" | "use-swap" | "delete-swap" | "text.recover" => self.swap_command(name, args),
            "load-image" | "unload-image" => self.image_command(name, args),
            "highlight-pattern" => self.highlight_pattern(args),
            "highlight" => self.define_highlight(args),
            "get-var" | "set-var" => self.var_command(name, args),
            n if n.starts_with("text.") => self.text_primitive(&n["text.".len()..], args),
            n if n.starts_with("buffer.") => self.buffer_primitive(&n["buffer.".len()..], args),
            _ => return None,
        };
        Some(result.map_err(|e| format!("{}: {e}", camel(name))))
    }

    /// `highlightPattern(ns, pattern, style)`: paint `pattern`'s matches in
    /// every text pane (null: no more); one pattern per namespace.
    fn highlight_pattern(&mut self, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        let ns = args.first().and_then(ScriptValue::as_str).ok_or("which namespace?")?.to_owned();
        self.patterns.retain(|(n, _, _)| *n != ns);
        if let Some(p) = args.get(1).and_then(ScriptValue::as_str) {
            let style = args.get(2).and_then(ScriptValue::as_str).unwrap_or("Search").to_owned();
            self.patterns.push((ns, Pattern::new(p)?, style));
        }
        Ok((ScriptValue::Null, Outcome::Redraw))
    }

    /// `highlight(name, { fg, bg, bold, ... })`: define a highlight group
    /// (colours "#rrggbb", a palette index, or "default").
    fn define_highlight(&mut self, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        use temzdf_scene::{Attrs, Color, Underline};
        let name = args.first().and_then(ScriptValue::as_str).ok_or("which group?")?;
        let spec = args.get(1).ok_or("which style?")?;
        let color = |k: &str| -> Result<Option<Color>, String> {
            Ok(match spec.get(k) {
                None | Some(ScriptValue::Null) => None,
                Some(ScriptValue::Num(n)) if (0.0..=255.0).contains(n) => Some(Color::Indexed(*n as u8)),
                Some(ScriptValue::Str(s)) if s == "default" => Some(Color::Default),
                Some(ScriptValue::Str(s)) if s.len() == 7 && s.starts_with('#') => {
                    let v = u32::from_str_radix(&s[1..], 16).map_err(|_| format!("{k}: {s:?} is no colour"))?;
                    Some(Color::Rgb([(v >> 16) as u8, (v >> 8) as u8, v as u8]))
                }
                Some(other) => return Err(format!("{k}: {other:?} is no colour (\"#rrggbb\", 0-255, \"default\")")),
            })
        };
        let flag = |k: &str| spec.get(k) == Some(&ScriptValue::Bool(true));
        let names = ["bold", "italic", "underline", "undercurl", "inverse", "strikethrough", "faint", "overline"];
        let any_attr = names.iter().any(|k| spec.get(k).is_some());
        let attrs = any_attr.then(|| Attrs {
            bold: flag("bold"),
            italic: flag("italic"),
            faint: flag("faint"),
            inverse: flag("inverse"),
            strikethrough: flag("strikethrough"),
            overline: flag("overline"),
            underline: if flag("undercurl") {
                Underline::Curly
            } else if flag("underline") {
                Underline::Single
            } else {
                Underline::None
            },
            ..Attrs::default()
        });
        let style = temzdf_texteditor::Style { fg: color("fg")?, bg: color("bg")?, attrs };
        self.highlights.set(name, style);
        Ok((ScriptValue::Null, Outcome::Redraw))
    }

    /// `getVar(scope, name, id?)`, `setVar(scope, name, value, id?)`: a
    /// buffer's, pane's, tab page's or the current workspace's variable
    /// (the focused one's; tabs by number from 1; workspaces take no `id`
    /// yet), held by the server (it outlives script host restarts), gone
    /// with its owner.
    fn var_command(&mut self, name: &str, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        let scope = args.first().and_then(ScriptValue::as_str).ok_or("which scope?")?;
        let var = args.get(1).and_then(ScriptValue::as_str).ok_or("which variable?")?.to_owned();
        let id_arg = if name == "set-var" { args.get(3) } else { args.get(2) };
        let id = id_arg.and_then(ScriptValue::as_num).map(|n| n as u32);
        let owner = match scope {
            "buffer" => {
                let b = id.unwrap_or_else(|| self.pane_buffer(self.focus()).unwrap_or(0));
                self.has_buffer(b).then_some(super::VarOwner::Buffer(b))
            }
            "pane" => {
                let p = id.unwrap_or(self.focus());
                self.panes.contains_key(&p).then_some(super::VarOwner::Pane(p))
            }
            "tab" => {
                let i = id.map_or(self.cur_ws().tab, |n| (n as usize).wrapping_sub(1));
                self.cur_ws().tabs.get(i).map(|t| super::VarOwner::Tab(t.id))
            }
            // (Nothing names a workspace yet: the current one's.)
            "workspace" if id_arg.is_some_and(|v| *v != ScriptValue::Null) => {
                return Err("a workspace takes no id (only the current one has variables)".into());
            }
            "workspace" => Some(super::VarOwner::Workspace(self.cur_ws().id)),
            other => return Err(format!("no scope {other:?} (buffer, pane, tab, workspace)")),
        }
        .ok_or_else(|| format!("no {scope} {}", id.map_or("focused".into(), |i| i.to_string())))?;
        // Owners are never reused: forget those that went.
        let live: Vec<super::VarOwner> =
            self.vars.keys().map(|(o, _)| *o).filter(|o| self.var_owner_lives(*o)).collect();
        self.vars.retain(|(o, _), _| live.contains(o));
        if name == "get-var" {
            return Ok((self.vars.get(&(owner, var)).cloned().unwrap_or(ScriptValue::Null), Outcome::None));
        }
        match args.get(2) {
            None | Some(ScriptValue::Null) => self.vars.remove(&(owner, var)),
            Some(v) => self.vars.insert((owner, var), v.clone()),
        };
        Ok((ScriptValue::Null, Outcome::None))
    }

    fn var_owner_lives(&self, o: super::VarOwner) -> bool {
        match o {
            super::VarOwner::Buffer(b) => self.has_buffer(b),
            super::VarOwner::Pane(p) => self.panes.contains_key(&p),
            super::VarOwner::Tab(t) => self.tab_index(t).is_some(),
            super::VarOwner::Workspace(w) => self.workspaces.iter().any(|ws| ws.id == w),
        }
    }

    /// Drop decorations whose time is up; whether any were.
    pub(super) fn expire_decorations(&mut self, now: std::time::Instant) -> bool {
        let mut any = false;
        for t in self.texts.values_mut() {
            // Only those with a decoration due (marks_mut takes a new
            // stamp, so its panes are drawn again).
            if t.buf.marks().next_expiry().is_some_and(|due| due <= now) {
                any |= t.buf.marks_mut().expire(now);
            }
        }
        any
    }

    /// When the next decoration's time is up.
    pub(super) fn decorations_deadline(&self) -> Option<std::time::Instant> {
        self.texts.values().filter_map(|t| t.buf.marks().next_expiry()).min()
    }

    fn set_buffer_attrs(&mut self, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        let buf = args.first().and_then(ScriptValue::as_num).ok_or("which buffer?")? as BufferId;
        let attrs = parse_attrs(args.get(1))?;
        let t = self.texts.get_mut(&buf).ok_or_else(|| format!("no text buffer {buf}"))?;
        t.attrs = attrs;
        Ok((ScriptValue::Null, Outcome::Redraw))
    }

    fn text_file_command(&mut self, name: &str, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        let opts = args.get(1).or(args.first()).filter(|v| matches!(v, ScriptValue::Map(_)));
        let opt_str = |k: &str| opts.and_then(|o| o.get(k)).and_then(ScriptValue::as_str).map(str::to_owned);
        match name {
            "open-file" => {
                let path = args.first().and_then(ScriptValue::as_str).ok_or("which file?")?;
                let known: Vec<BufferId> = self.texts.keys().copied().collect();
                let encoding = opt_str("encoding");
                let into = opts.and_then(|o| o.get("pane")).and_then(ScriptValue::as_num);
                let spot = into.map_or_else(|| self.next_spot(), |p| Spot::Replace(p as PaneId));
                let id = self
                    .open_text_as(Path::new(path), spot, false, encoding.as_deref())
                    .map_err(|e| format!("{e:#}"))?;
                // A buffer it made takes the base mode asked for.
                if let Some(mode) = opt_str("basemode")
                    && let Some(Kind::Text { buf, .. }) = self.panes.get(&id).map(|e| &e.kind)
                    && !known.contains(buf)
                {
                    let buf = *buf;
                    self.texts.get_mut(&buf).expect("made").basemode = Some(mode);
                    self.reset_mode(self.focus());
                }
                Ok((ScriptValue::Num(id as f64), Outcome::Redraw))
            }
            "new-buffer" => {
                let text = opt_str("text").unwrap_or_default();
                let path = opt_str("path").map(PathBuf::from);
                let info = path.map(|p| FileInfo {
                    path: crate::paths::canonical(&p),
                    encoding: "utf-8".into(),
                    ..FileInfo::default()
                });
                let attrs = parse_attrs(opts.and_then(|o| o.get("attrs")))?;
                let buf = self.add_text_buffer(Text::from(text.as_str()), info);
                let t = self.texts.get_mut(&buf).expect("made");
                t.basemode = opt_str("basemode");
                t.attrs = attrs;
                Ok((ScriptValue::Num(buf as f64), Outcome::None))
            }
            _ => {
                let buf = match opts.and_then(|o| o.get("buffer")).and_then(ScriptValue::as_num) {
                    Some(b) => b as BufferId,
                    None => self.text_target(None)?.1,
                };
                let force = opts.and_then(|o| o.get("force")).is_some_and(|v| *v == ScriptValue::Bool(true));
                self.text_write(buf, opt_str("path").map(PathBuf::from), force)?;
                Ok((ScriptValue::Null, Outcome::Redraw))
            }
        }
    }

    /// The `buffer.*` commands: a text buffer's decorations, the buffer
    /// named by `buffer`, else the one pane `pane` shows (a Markdown
    /// viewer's drawing), else the focused pane's. With `pane`, those of
    /// the pane: added as its own (shown only there, gone when it closes),
    /// listed and cleared alone.
    fn buffer_primitive(&mut self, name: &str, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        // The options object, last (a position or range is not one).
        let opts = args
            .last()
            .filter(|v| matches!(v, ScriptValue::Map(_)) && v.get("line").is_none() && v.get("start").is_none());
        let pane = opts.and_then(|o| o.get("pane")).and_then(ScriptValue::as_num).map(|p| p as PaneId);
        let buffer = opts.and_then(|o| o.get("buffer")).and_then(ScriptValue::as_num).map(|b| b as BufferId);
        let buf = self.decoration_target(pane, buffer)?;
        let arg_range = |i: usize| args.get(i).and_then(range);
        let num = |i: usize| args.get(i).and_then(ScriptValue::as_num);
        let t = &self.texts[&buf];
        let text = t.buf.text();
        let none = |v: ScriptValue| Ok((v, Outcome::None));
        let redrawn = Ok((ScriptValue::Null, Outcome::Redraw));
        match name {
            // Decorations and marks (a mark: no width, no style).
            "add-decoration" => {
                let (a, b) = text.offsets(arg_range(0).ok_or("which range?")?);
                let get = |k: &str| opts.and_then(|o| o.get(k));
                let gravity = |k: &str| match get(k).and_then(ScriptValue::as_str) {
                    Some("after") => temzdf_texteditor::Gravity::After,
                    _ => temzdf_texteditor::Gravity::Before,
                };
                use temzdf_texteditor::VirtPos;
                let virt_text = virt_chunks(get("virtText"), "virtText")?;
                let virt_pos = match get("virtTextPos").and_then(ScriptValue::as_str) {
                    None | Some("inline") => VirtPos::Inline,
                    Some("eol") => VirtPos::Eol,
                    Some("overlay") => VirtPos::Overlay,
                    Some(other) => return Err(format!("virtTextPos: no {other:?} (inline, eol, overlay)")),
                };
                let virt_image = parse_virt_image(&self.loaded_images, get("virtImage"), "virtImage")?;
                let conceal = match get("conceal") {
                    None | Some(ScriptValue::Null) => None,
                    Some(c @ ScriptValue::Map(_)) => {
                        if text.line_of(a) != text.line_of(b) {
                            return Err("conceal: a range within one line".into());
                        }
                        Some(temzdf_texteditor::Conceal {
                            text: virt_text_or_str(c.get("text"), "conceal.text")?,
                            image: parse_virt_image(&self.loaded_images, c.get("image"), "conceal.image")?,
                            cursor_line: matches!(c.get("cursorLine"), Some(ScriptValue::Bool(true))),
                        })
                    }
                    Some(_) => return Err("conceal: { text?, image?, cursorLine? }".into()),
                };
                let virt_lines = match get("virtLines") {
                    None | Some(ScriptValue::Null) => None,
                    Some(v @ ScriptValue::Map(_)) => Some(temzdf_texteditor::VirtLines {
                        text: match v.get("text") {
                            None | Some(ScriptValue::Null) => Vec::new(),
                            Some(ScriptValue::List(l)) => l
                                .iter()
                                .map(|line| virt_text_or_str(Some(line), "virtLines.text"))
                                .collect::<Result<_, _>>()?,
                            Some(_) => return Err("virtLines.text: a list of lines".into()),
                        },
                        image: parse_virt_image(&self.loaded_images, v.get("image"), "virtLines.image")?,
                        above: matches!(v.get("above"), Some(ScriptValue::Bool(true))),
                    }),
                    Some(_) => return Err("virtLines: { text?, image?, above? }".into()),
                };
                let spec = temzdf_texteditor::MarkSpec {
                    namespace: get("namespace").and_then(ScriptValue::as_str).unwrap_or("").to_owned(),
                    style: get("style").and_then(ScriptValue::as_str).map(str::to_owned),
                    priority: get("priority").and_then(ScriptValue::as_num).map_or(0, |p| p as i32),
                    pane,
                    start_gravity: gravity("startGravity"),
                    end_gravity: gravity("endGravity"),
                    expires: get("ttl")
                        .and_then(ScriptValue::as_num)
                        .map(|ms| std::time::Instant::now() + std::time::Duration::from_millis(ms.max(0.0) as u64)),
                    virt_text,
                    virt_pos,
                    virt_image,
                    conceal,
                    virt_lines,
                };
                let id = self.texts.get_mut(&buf).expect("found").buf.marks_mut().add(a, b, spec);
                Ok((ScriptValue::Num(id as f64), Outcome::Redraw))
            }
            "decoration" | "decorations" => {
                let value = |m: &temzdf_texteditor::Mark| {
                    ScriptValue::map([
                        ("id", ScriptValue::Num(m.id as f64)),
                        ("range", range_value(text, m.start, m.end)),
                        ("deleted", ScriptValue::Bool(m.deleted)),
                        ("namespace", ScriptValue::Str(m.spec.namespace.clone())),
                        ("style", m.spec.style.clone().map_or(ScriptValue::Null, ScriptValue::Str)),
                        (
                            "virtText",
                            ScriptValue::List(
                                m.spec
                                    .virt_text
                                    .iter()
                                    .map(|c| {
                                        ScriptValue::map([
                                            ("text", ScriptValue::Str(c.text.clone())),
                                            ("style", c.style.clone().map_or(ScriptValue::Null, ScriptValue::Str)),
                                        ])
                                    })
                                    .collect(),
                            ),
                        ),
                        (
                            "virtTextPos",
                            ScriptValue::Str(
                                match m.spec.virt_pos {
                                    temzdf_texteditor::VirtPos::Inline => "inline",
                                    temzdf_texteditor::VirtPos::Eol => "eol",
                                    temzdf_texteditor::VirtPos::Overlay => "overlay",
                                }
                                .into(),
                            ),
                        ),
                    ])
                };
                if name == "decoration" {
                    let id = num(0).ok_or("which decoration?")? as u64;
                    return none(t.buf.marks().get(id).map_or(ScriptValue::Null, value));
                }
                let ns = opts.and_then(|o| o.get("namespace")).and_then(ScriptValue::as_str);
                let (a, b) = opts
                    .and_then(|o| o.get("range"))
                    .and_then(range)
                    .map_or((0, text.len_chars()), |r| text.offsets(r));
                // With a pane, its own alone.
                let mut list: Vec<&temzdf_texteditor::Mark> = t
                    .buf
                    .marks()
                    .touching(a, b)
                    .filter(|m| ns.is_none_or(|n| m.spec.namespace == n) && pane.is_none_or(|p| m.spec.pane == Some(p)))
                    .collect();
                list.sort_by_key(|m| (m.start, m.id));
                none(ScriptValue::List(list.into_iter().map(value).collect()))
            }
            "move-decoration" => {
                let id = num(0).ok_or("which decoration?")? as u64;
                let (a, b) = text.offsets(arg_range(1).ok_or("to which range?")?);
                if !self.texts.get_mut(&buf).expect("found").buf.marks_mut().set(id, a, b) {
                    return Err(format!("no decoration {id}"));
                }
                redrawn
            }
            "delete-decoration" => {
                let id = num(0).ok_or("which decoration?")? as u64;
                self.texts.get_mut(&buf).expect("found").buf.marks_mut().remove(id);
                redrawn
            }
            "clear-namespace" => {
                let ns = args.first().and_then(ScriptValue::as_str).ok_or("which namespace?")?.to_owned();
                let marks = self.texts.get_mut(&buf).expect("found").buf.marks_mut();
                match pane {
                    // Only the pane's own.
                    Some(p) => {
                        let gone: Vec<u64> = marks
                            .iter()
                            .filter(|m| m.spec.namespace == ns && m.spec.pane == Some(p))
                            .map(|m| m.id)
                            .collect();
                        for id in gone {
                            marks.remove(id);
                        }
                    }
                    None => marks.clear(&ns),
                }
                redrawn
            }
            other => Err(format!("{} buffer.{other}", super::commands::NO_ACTION)),
        }
    }

    /// The text buffer `buffer.*` works on (see [`Session::buffer_primitive`]).
    fn decoration_target(&self, pane: Option<PaneId>, buffer: Option<BufferId>) -> Result<BufferId, String> {
        match (pane, buffer) {
            (None, None) => Ok(self.text_target(None)?.1),
            (None, Some(b)) => match self.texts.get(&b) {
                // (A Markdown viewer's drawing is not one scripts name.)
                Some(t) if t.markdown.is_none() => Ok(b),
                _ if self.has_buffer(b) => Err(format!("buffer {b} is not a text buffer")),
                _ => Err(format!("no buffer {b}")),
            },
            (Some(p), b) => {
                let (_, shown) = self.text_target(Some(p))?;
                // Against the buffer scripts see it show (a viewer's
                // document, not its drawing).
                match (b, self.pane_buffer(p)) {
                    (Some(b), Some(seen)) if b != seen => Err(format!("pane {p} shows buffer {seen}, not {b}")),
                    _ => Ok(shown),
                }
            }
        }
    }

    fn text_primitive(&mut self, name: &str, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        // The options object, last, may name the pane (a position or range
        // is not one).
        let opts = args
            .last()
            .filter(|v| matches!(v, ScriptValue::Map(_)) && v.get("line").is_none() && v.get("start").is_none());
        let pane = opts.and_then(|o| o.get("pane")).and_then(ScriptValue::as_num).map(|p| p as PaneId);
        let (pane, buf) = self.text_target(pane)?;
        let flag = |k: &str| opts.and_then(|o| o.get(k)).is_some_and(|v| *v == ScriptValue::Bool(true));
        let arg_pos = |i: usize| args.get(i).and_then(position);
        let arg_range = |i: usize| args.get(i).and_then(range);
        let num = |i: usize| args.get(i).and_then(ScriptValue::as_num);
        // A move of the cursor ends a typing step.
        if matches!(name, "move" | "set-cursor" | "set-selection" | "clear-selection") {
            self.texts.get_mut(&buf).expect("found").buf.undo_tree_mut().cursor_moved();
        }
        let t = &self.texts[&buf];
        let text = t.buf.text();
        let tv = match self.panes.get(&pane).map(|e| &e.kind) {
            Some(Kind::Text { view, .. }) => view,
            _ => return Err("not a text pane".into()),
        };
        let cursor = tv.view.cursor;
        let none = |v: ScriptValue| Ok((v, Outcome::None));
        let redrawn = Ok((ScriptValue::Null, Outcome::Redraw));
        match name {
            // Queries.
            "line-count" => none(ScriptValue::Num(text.line_count() as f64)),
            "line" => none(ScriptValue::Str(text.line(num(0).ok_or("which line?")? as usize))),
            "get-text" => {
                let (a, b) = arg_range(0).map_or((0, text.len_chars()), |r| text.offsets(r));
                none(ScriptValue::Str(text.slice(a, b)))
            }
            "cursor" => none(position_value(text.position(cursor.pos))),
            "selection" => none(match cursor.anchor {
                Some((a, kind)) => ScriptValue::map([
                    ("anchor", position_value(text.position(a))),
                    ("active", position_value(text.position(cursor.pos))),
                    ("kind", ScriptValue::Str(kind_name(kind).into())),
                ]),
                None => ScriptValue::Null,
            }),
            "offset-at" => none(ScriptValue::Num(text.utf16_offset(text.offset(arg_pos(0).ok_or("where?")?)) as f64)),
            "position-at" => {
                let units = num(0).ok_or("which offset?")?.max(0.0) as usize;
                none(position_value(text.position(text.from_utf16_offset(units))))
            }
            "info" => none(ScriptValue::map([
                // A Markdown viewer's is its document, not the drawing.
                ("buffer", ScriptValue::Num(t.markdown.unwrap_or(buf) as f64)),
                ("path", t.file.as_ref().map_or(ScriptValue::Null, |f| ScriptValue::Str(f.path.display().to_string()))),
                ("name", ScriptValue::Str(t.name.clone())),
                ("modified", ScriptValue::Bool(t.modified())),
                ("attrs", t.attrs_value()),
                ("encoding", ScriptValue::Str(t.file.as_ref().map_or("utf-8".into(), |f| f.encoding.clone()))),
                (
                    "lineEnding",
                    ScriptValue::Str(if t.buf.line_ending == LineEnding::CrLf { "crlf" } else { "lf" }.into()),
                ),
                ("version", ScriptValue::Num(t.buf.version() as f64)),
            ])),
            "position-of" => {
                let from = text.offset(arg_pos(0).ok_or("from where?")?);
                let unit = args.get(1).and_then(ScriptValue::as_str).ok_or("which unit?")?;
                let unit = ViewUnit::from_name(unit).ok_or_else(|| format!("no unit {unit:?}"))?;
                let n = num(2).unwrap_or(1.0) as i64;
                none(position_value(text.position(tv.view.position_of(&t.buf, from, unit, n).0)))
            }
            "search" | "search-all" => {
                let pattern = Pattern::new(args.first().and_then(ScriptValue::as_str).ok_or("which pattern?")?)?;
                let get = |k: &str| opts.and_then(|o| o.get(k));
                let mut so = SearchOptions {
                    from: get("from").and_then(position).map_or(cursor.pos, |p| text.offset(p)),
                    backward: flag("backward"),
                    wrap: flag("wrap"),
                    group: get("group").and_then(ScriptValue::as_num).map_or(0, |g| g as usize),
                    word: flag("word"),
                    lines: None,
                };
                if let Some(ScriptValue::List(l)) = get("lines")
                    && let [a, b] = l.as_slice()
                {
                    so.lines = Some((a.as_num().unwrap_or(0.0) as usize, b.as_num().unwrap_or(0.0) as usize));
                }
                let found = |m: &Found| {
                    ScriptValue::map([
                        ("range", range_value(text, m.start, m.end)),
                        (
                            "groups",
                            ScriptValue::List(
                                m.groups
                                    .iter()
                                    .map(|g| g.map_or(ScriptValue::Null, |(a, b)| range_value(text, a, b)))
                                    .collect(),
                            ),
                        ),
                    ])
                };
                if name == "search" {
                    let m = temzdf_texteditor::search(text, &pattern, &so, &t.buf.wordchars);
                    return none(m.as_ref().map_or(ScriptValue::Null, found));
                }
                let (a, b) = get("range").and_then(range).map_or((0, text.len_chars()), |r| text.offsets(r));
                let all = temzdf_texteditor::find_all(text, &pattern, a, b, &so, &t.buf.wordchars);
                none(ScriptValue::List(all.iter().map(found).collect()))
            }
            "find-pair" => {
                let at = arg_pos(0).map_or(cursor.pos, |p| text.offset(p));
                let ch =
                    |k: &str| opts.and_then(|o| o.get(k)).and_then(ScriptValue::as_str).and_then(|s| s.chars().next());
                let (open, close) = (ch("open").unwrap_or('('), ch("close").unwrap_or(')'));
                let dir = match opts.and_then(|o| o.get("direction")).and_then(ScriptValue::as_str) {
                    Some("forward") => Some(true),
                    Some("backward") => Some(false),
                    _ => None,
                };
                let found = temzdf_texteditor::find_pair(text, at, open, close, dir);
                none(found.map_or(ScriptValue::Null, |o| position_value(text.position(o))))
            }
            "wordchars" => none(ScriptValue::Str(t.buf.wordchars.class().to_owned())),
            "set-wordchars" => {
                let class = args.first().and_then(ScriptValue::as_str).ok_or("which class?")?;
                let w = temzdf_texteditor::WordChars::new(class)?;
                self.texts.get_mut(&buf).expect("found").buf.wordchars = w;
                none(ScriptValue::Null)
            }
            "visible-range" => {
                let (a, b) = tv.view.visible_range(&t.buf);
                none(range_value(text, a, b))
            }
            // In the cells floats are placed in (below the tab line), as
            // the cursor there would be drawn; null when not on screen.
            "screen-position" => {
                let at = arg_pos(0).map_or(cursor.pos, |p| text.offset(p));
                let content = self.panes[&pane].content();
                let area = self.area();
                let cell =
                    (content.h > 0 && self.here_panes().contains(&pane)).then(|| tv.view.cell_of(&t.buf, at)).flatten();
                none(cell.map_or(ScriptValue::Null, |(x, y)| {
                    ScriptValue::map([
                        ("col", ScriptValue::Num(f64::from(content.x - area.x) + x as f64)),
                        ("row", ScriptValue::Num(f64::from(content.y - area.y) + y as f64)),
                    ])
                }))
            }
            // Edits.
            "edit" | "insert" | "delete" | "replace" => {
                let edits: Vec<TextEdit> = match name {
                    "edit" => match args.first() {
                        Some(ScriptValue::List(list)) => list
                            .iter()
                            .map(|e| {
                                let r = e.get("range").and_then(range).ok_or("an edit needs a range")?;
                                let new =
                                    e.get("newText").and_then(ScriptValue::as_str).ok_or("an edit needs newText")?;
                                let (a, b) = text.offsets(r);
                                Ok(TextEdit::new(a, b, new))
                            })
                            .collect::<Result<_, String>>()?,
                        _ => return Err("edits: [{ range, newText }, ...]".into()),
                    },
                    "insert" => {
                        let s = args.first().and_then(ScriptValue::as_str).ok_or("what text?")?;
                        let at = arg_pos(1).map_or(cursor.pos, |p| text.offset(p));
                        vec![TextEdit::new(at, at, s)]
                    }
                    "delete" => {
                        let (a, b) = text.offsets(arg_range(0).ok_or("which range?")?);
                        vec![TextEdit::new(a, b, "")]
                    }
                    _ => {
                        let (a, b) = text.offsets(arg_range(0).ok_or("which range?")?);
                        vec![TextEdit::new(a, b, args.get(1).and_then(ScriptValue::as_str).unwrap_or(""))]
                    }
                };
                self.text_apply(pane, buf, edits, StepKind::Other)?;
                redrawn
            }
            // What typing does: replace the selection, else insert.
            "type" => {
                let s = args.first().and_then(ScriptValue::as_str).ok_or("what text?")?.to_owned();
                let focus = self.focus();
                self.cur_tab_mut().focus = pane;
                let out = self.text_type(&s);
                self.cur_tab_mut().focus = focus;
                out.map(|o| (ScriptValue::Null, o))
            }
            // Delete the selection, else from the cursor `count` units.
            "erase" => {
                let (a, b) = match cursor.selection() {
                    Some((a, b, SelectionKind::Char)) => (a, b),
                    _ => {
                        let unit = args.first().and_then(ScriptValue::as_str).unwrap_or("grapheme");
                        let unit = ViewUnit::from_name(unit).ok_or_else(|| format!("no unit {unit:?}"))?;
                        let n = num(1).unwrap_or(1.0) as i64;
                        let to = tv.view.position_of(&t.buf, cursor.pos, unit, n).0;
                        (cursor.pos.min(to), cursor.pos.max(to))
                    }
                };
                if let Some(v) = self.view_mut(pane) {
                    v.view.cursor = Cursor::at(a);
                }
                self.text_apply(pane, buf, vec![TextEdit::new(a, b, "")], StepKind::Other)?;
                redrawn
            }
            // The cursor and the selection.
            "move" => {
                let unit = args.first().and_then(ScriptValue::as_str).ok_or("which unit?")?;
                let unit = ViewUnit::from_name(unit).ok_or_else(|| format!("no unit {unit:?}"))?;
                let n = num(1).unwrap_or(1.0) as i64;
                let select = flag("select");
                let b = &self.texts[&buf].buf;
                if let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) {
                    view.view.move_cursor(b, unit, n, select);
                }
                redrawn
            }
            "set-cursor" => {
                let at = text.offset(arg_pos(0).ok_or("where?")?);
                let (select, keep) = (flag("select"), flag("keepColumn"));
                let b = &self.texts[&buf].buf;
                if let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) {
                    let want = view.view.cursor.want_col;
                    view.view.set_cursor(b, at, select);
                    if keep {
                        view.view.cursor.want_col = want;
                    }
                }
                redrawn
            }
            "set-selection" => {
                let (a, b) = (text.offset(arg_pos(0).ok_or("anchor?")?), text.offset(arg_pos(1).ok_or("active?")?));
                let kind = selection_kind(args.get(2).and_then(ScriptValue::as_str))?;
                let tb = &self.texts[&buf].buf;
                if let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) {
                    view.view.set_cursor(tb, b, false);
                    view.view.cursor.anchor = Some((a, kind));
                }
                redrawn
            }
            "clear-selection" => {
                if let Some(v) = self.view_mut(pane) {
                    v.view.cursor.anchor = None;
                }
                redrawn
            }
            "set-options" => {
                let o = args.first().ok_or("which options?")?;
                let flag = |k: &str| match o.get(k) {
                    None | Some(ScriptValue::Null) => Ok(None),
                    Some(ScriptValue::Bool(b)) => Ok(Some(*b)),
                    Some(_) => Err(format!("{k}: true or false")),
                };
                let mut local = self.view_mut(pane).map(|v| v.local.clone()).unwrap_or_default();
                if let Some(w) = flag("wrap")? {
                    local.wrap = Some(w);
                }
                if let Some(c) = flag("cursorline")? {
                    local.cursorline = Some(c);
                }
                if let Some(n) = o.get("number") {
                    local.number =
                        Some(number_mode(n.as_str()).ok_or("number: \"off\", \"absolute\", \"relative\" or \"both\"")?);
                }
                if let Some(n) = o.get("scrolloff") {
                    local.scrolloff = Some(n.as_num().ok_or("scrolloff: a number")? as usize);
                }
                match o.get("highlights") {
                    None => {}
                    Some(ScriptValue::Map(m)) => {
                        local.highlights = m
                            .iter()
                            .map(|(k, v)| match v.as_str() {
                                Some(to) => Ok((k.clone(), to.to_owned())),
                                None => Err(format!("highlights: {k}: a group's name")),
                            })
                            .collect::<Result<_, _>>()?;
                    }
                    Some(_) => return Err("highlights: an object of groups' names".into()),
                }
                let text_opts = self.options.text.clone();
                let b = &self.texts[&buf].buf;
                if let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) {
                    view.local = local;
                    view.apply(&text_opts);
                    view.view.relayout(b);
                }
                redrawn
            }
            "set-cursor-style" => {
                let shape = cursor_shape(args.first().and_then(ScriptValue::as_str).ok_or("which style?")?)?;
                if let Some(v) = self.view_mut(pane) {
                    v.shape = shape;
                }
                redrawn
            }
            // The view.
            "scroll" => {
                let n = num(0).ok_or("how many rows?")? as i64;
                let b = &self.texts[&buf].buf;
                if let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) {
                    view.view.scroll(b, n);
                }
                redrawn
            }
            "reveal" => {
                let at = arg_pos(0).map_or(cursor.pos, |p| text.offset(p));
                let how = match args.get(1).and_then(ScriptValue::as_str) {
                    None | Some("minimal") => Reveal::Minimal,
                    Some("center") => Reveal::Center,
                    Some("top") => Reveal::Top,
                    Some(other) => return Err(format!("no way {other:?} (minimal, center, top)")),
                };
                let b = &self.texts[&buf].buf;
                if let Some(Kind::Text { view, .. }) = self.panes.get_mut(&pane).map(|e| &mut e.kind) {
                    view.view.reveal(b, at, how);
                }
                redrawn
            }
            // Undo.
            "undo" | "redo" => {
                if self.texts.get(&buf).is_some_and(|t| t.has("nomodifiable")) {
                    return Err(NOT_MODIFIABLE.into());
                }
                let mut changed = Vec::new();
                'step: {
                    let t = self.texts.get_mut(&buf).expect("found");
                    let Some(edited) = (if name == "undo" { t.buf.undo() } else { t.buf.redo() }) else { break 'step };
                    // The ranges it changed, in the text now.
                    let text = t.buf.text();
                    if let Some(last) = edited.batches.last() {
                        let mut delta = 0isize;
                        for c in last {
                            let start = (c.start as isize + delta) as usize;
                            changed.push(range_value(text, start, start + c.inserted_chars()));
                            delta += c.inserted_chars() as isize - c.removed_chars() as isize;
                        }
                    }
                    self.text_follow(buf, &edited, pane);
                    self.text_changed(buf, &edited, name);
                }
                Ok((ScriptValue::List(changed), Outcome::Redraw))
            }
            "undo-begin" => {
                self.texts.get_mut(&buf).expect("found").buf.undo_tree_mut().begin();
                none(ScriptValue::Null)
            }
            "undo-end" => {
                self.texts.get_mut(&buf).expect("found").buf.undo_tree_mut().end();
                none(ScriptValue::Null)
            }
            "undo-boundary" => {
                self.texts.get_mut(&buf).expect("found").buf.undo_tree_mut().split();
                none(ScriptValue::Null)
            }
            other => Err(format!("{} text.{other}", super::commands::NO_ACTION)),
        }
    }
}

/// The mouse in a text pane (`m` in its content's coordinates): a click
/// puts the cursor there, dragging selects, the wheel scrolls three rows.
pub(super) fn mouse(
    t: &mut TextEntry,
    tv: &mut TextView,
    m: &termpix_core::input::MouseEvent,
    cell: termpix_core::geom::CellSize,
) -> Outcome {
    use termpix_core::input::{MouseButton, MouseEventKind, ScrollDirection, WHEEL_ROWS};
    let (col, row) = m.cell_pos(cell);
    let (col, row) = (col.max(0) as usize, row.max(0) as usize);
    match m.kind {
        MouseEventKind::Press(MouseButton::Left) | MouseEventKind::Drag(MouseButton::Left) => {
            let select = matches!(m.kind, MouseEventKind::Drag(_));
            let at = tv.view.offset_at_cell(&t.buf, col, row);
            tv.view.set_cursor(&t.buf, at, select);
            t.buf.undo_tree_mut().cursor_moved();
            Outcome::Redraw
        }
        MouseEventKind::Scroll(d @ (ScrollDirection::Up | ScrollDirection::Down)) => {
            let rows = WHEEL_ROWS as i64;
            tv.view.scroll(&t.buf, if d == ScrollDirection::Up { -rows } else { rows });
            Outcome::Redraw
        }
        // Fractions add up (a touchpad's small deltas), as in a terminal.
        MouseEventKind::ScrollBy { .. } => {
            tv.wheel.add(m.kind.wheel_rows(cell.height).unwrap_or(0.0));
            match tv.wheel.take(1.0) {
                0 => Outcome::None,
                rows => {
                    tv.view.scroll(&t.buf, rows as i64);
                    Outcome::Redraw
                }
            }
        }
        _ => Outcome::None,
    }
}

/// A left click on one character: its offset (on the release), for a
/// Markdown viewer's links.
pub(super) fn click(
    t: &TextEntry,
    tv: &mut TextView,
    m: &termpix_core::input::MouseEvent,
    cell: termpix_core::geom::CellSize,
) -> Option<usize> {
    use termpix_core::input::{MouseButton, MouseEventKind};
    let (col, row) = m.cell_pos(cell);
    let at = tv.view.offset_at_cell(&t.buf, col.max(0) as usize, row.max(0) as usize);
    match m.kind {
        MouseEventKind::Press(MouseButton::Left) => {
            tv.press = Some(at);
            None
        }
        MouseEventKind::Drag(_) => {
            tv.press = tv.press.filter(|p| *p == at);
            None
        }
        MouseEventKind::Release(MouseButton::Left) => tv.press.take().filter(|p| *p == at),
        _ => None,
    }
}

/// `text.set-cursor` as scripts write it (`text.setCursor`), for errors.
fn camel(name: &str) -> String {
    let mut out = String::new();
    let mut up = false;
    for c in name.chars() {
        match c {
            '-' => up = true,
            c if up => {
                out.extend(c.to_uppercase());
                up = false;
            }
            c => out.push(c),
        }
    }
    out
}
