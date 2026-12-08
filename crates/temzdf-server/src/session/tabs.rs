//! Tab pages, as in Vim: each has its own layout, focus and floats shown or
//! hidden; buffers are shared. Every tab keeps its own state in its [`Tab`],
//! the current one included: switching only changes which tab is current.
//! Tabs belong to a workspace (`workspaces`); "the tabs" here are the
//! current workspace's.

use temzdf_protocol::script::ScriptValue;
use temzdf_scene::{Attrs, Cell, Color, TextGrid, grapheme_width, graphemes, str_width};
use termpix_core::input::{MouseButton, MouseEvent, MouseEventKind};

use super::{BACKGROUND, Outcome, PaneEntry, Session, ShowTabline};
use crate::layout::{Layout, PaneId};

pub(super) type TabId = u32;

/// Which tabs a float shows on (Vim's popup `tabpage`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FloatTab {
    Only(TabId),
    All,
}

pub(super) struct Tab {
    pub id: TabId,
    /// Set with `rename-tab`; the tab line shows the focused buffer else.
    pub name: Option<String>,
    /// The tiled panes (`None`: none yet).
    pub layout: Option<Layout>,
    /// The focused pane.
    pub focus: PaneId,
    /// The tiled pane focused last (where the focus goes when floats hide).
    pub tiled_focus: PaneId,
    /// Whether the floats that take the focus are hidden.
    pub floats_hidden: bool,
}

impl Tab {
    pub(super) fn new(id: TabId) -> Self {
        Self { id, name: None, layout: None, focus: 0, tiled_focus: 0, floats_hidden: false }
    }
}

impl Session {
    /// The current tab.
    pub(super) fn cur_tab(&self) -> &Tab {
        &self.cur_ws().tabs[self.cur_ws().tab]
    }

    /// The current tab, to change.
    pub(super) fn cur_tab_mut(&mut self) -> &mut Tab {
        let ws = self.cur_ws_mut();
        &mut ws.tabs[ws.tab]
    }

    /// The current tab's id.
    pub(super) fn tab_id(&self) -> TabId {
        self.cur_tab().id
    }

    /// Every tab's layout (index, layout) in the current workspace, the
    /// current tab's included.
    pub(super) fn layouts(&self) -> impl Iterator<Item = (usize, &Layout)> {
        self.cur_ws().tabs.iter().enumerate().filter_map(|(i, t)| t.layout.as_ref().map(|l| (i, l)))
    }

    /// Whether tab `i`'s floats are hidden.
    pub(super) fn tab_floats_hidden(&self, i: usize) -> bool {
        self.cur_ws().tabs[i].floats_hidden
    }

    /// Show tab `i`'s floats (a new one opened there).
    pub(super) fn show_tab_floats(&mut self, i: usize) {
        if let Some(t) = self.cur_ws_mut().tabs.get_mut(i) {
            t.floats_hidden = false;
        }
    }

    /// The index of tab `id`.
    pub(super) fn tab_index(&self, id: TabId) -> Option<usize> {
        self.cur_ws().tabs.iter().position(|t| t.id == id)
    }

    /// Whether a float on `tab` shows on the current tab (shown or hidden).
    pub(super) fn here(&self, tab: FloatTab) -> bool {
        self.on_tab(tab, self.cur_ws().tab)
    }

    /// Whether a float on `tab` shows on tab `i` (shown or hidden).
    pub(super) fn on_tab(&self, tab: FloatTab, i: usize) -> bool {
        tab == FloatTab::All || tab == FloatTab::Only(self.cur_ws().tabs[i].id)
    }

    /// Whether `pane` is on screen in some tab of some workspace: a tiled
    /// pane of any tab, or a float its tab shows (a float on all tabs: its
    /// workspace's current tab's say).
    pub(super) fn shown_anywhere(&self, pane: PaneId) -> bool {
        for w in &self.workspaces {
            if let Some(f) = w.floats.iter().find(|f| f.pane == pane) {
                return match f.tab {
                    FloatTab::All => !w.tabs[w.tab].floats_hidden || !f.focusable,
                    FloatTab::Only(t) => {
                        w.tabs.iter().find(|x| x.id == t).is_some_and(|x| !x.floats_hidden || !f.focusable)
                    }
                };
            }
        }
        self.all_tabs().any(|t| t.layout.as_ref().is_some_and(|l| l.panes().contains(&pane)))
    }

    /// The tab of the current workspace `pane` is in: its layout's, or the
    /// tabs a float shows on (the current one for a float on all tabs).
    /// `None` for a pane of another workspace.
    pub(super) fn tab_of(&self, pane: PaneId) -> Option<usize> {
        if let Some(f) = self.cur_ws().floats.iter().find(|f| f.pane == pane) {
            return match f.tab {
                FloatTab::All => Some(self.cur_ws().tab),
                FloatTab::Only(t) => self.tab_index(t),
            };
        }
        self.layouts().find(|(_, l)| l.panes().contains(&pane)).map(|(i, _)| i)
    }

    /// Whether `pane` is in tab `i`: in its layout, or a float it shows
    /// (a float on all tabs is in every tab).
    pub(super) fn in_tab(&self, i: usize, pane: PaneId) -> bool {
        match self.cur_ws().floats.iter().find(|f| f.pane == pane) {
            Some(f) => self.on_tab(f.tab, i),
            None => self.cur_ws().tabs[i].layout.as_ref().is_some_and(|l| l.panes().contains(&pane)),
        }
    }

    /// Tab `i`'s focused pane.
    fn tab_focus(&self, i: usize) -> PaneId {
        self.cur_ws().tabs[i].focus
    }

    /// What the tab line shows for tab `i`: its name, else its focused
    /// pane's buffer name.
    pub(super) fn tab_label(&self, i: usize) -> String {
        self.cur_ws().tabs[i].name.clone().unwrap_or_else(|| self.pane_name(self.tab_focus(i)))
    }

    /// Every tab's label ([`Session::tab_label`]), in order.
    pub(super) fn tab_labels(&self) -> Vec<String> {
        (0..self.cur_ws().tabs.len()).map(|i| self.tab_label(i)).collect()
    }

    /// Tell a terminal shown in `pane` that it gained or lost the focus.
    pub(super) fn term_focus(&mut self, pane: PaneId, gained: bool) {
        if let Some(t) = self.panes.get(&pane).and_then(PaneEntry::term).and_then(|b| self.terms.get_mut(&b)) {
            t.term.focus(gained);
        }
    }

    /// Tab `i`'s focus on a pane it shows (after its panes changed while it
    /// was not current): the tiled pane focused last, else the first.
    fn fix_focus(&mut self, i: usize) {
        let tiled = self.cur_ws().tabs[i].layout.as_ref().map(|l| l.panes()).unwrap_or_default();
        if !tiled.contains(&self.cur_ws().tabs[i].tiled_focus) {
            self.cur_ws_mut().tabs[i].tiled_focus = tiled.first().copied().unwrap_or(0);
        }
        let focus = self.cur_ws().tabs[i].focus;
        let shown = tiled.contains(&focus) || self.shown_floats_of(i).iter().any(|f| f.pane == focus);
        if !shown {
            self.cur_ws_mut().tabs[i].focus = self.cur_ws().tabs[i].tiled_focus;
        }
    }

    /// Go to tab `i`: its focused pane gets the focus (and the mode).
    pub(super) fn enter_tab(&mut self, i: usize) {
        self.enter_tab_numbered(i, i);
    }

    /// `enter_tab`, with `TabEntered` naming index `number` (what `i` will
    /// be once a tab before it is gone).
    fn enter_tab_numbered(&mut self, i: usize, number: usize) {
        if i == self.cur_ws().tab || i >= self.cur_ws().tabs.len() {
            return;
        }
        let old = self.focus();
        self.term_focus(old, false);
        self.cur_ws_mut().tab = i;
        self.fix_focus(i);
        // Pointer state belonged to the other tab's panes.
        self.dragging = None;
        self.float_drag = None;
        self.hovered = None;
        self.captured = None;
        self.focus_click = false;
        self.over_border = None;
        self.over_frame = None;
        let focus = self.focus();
        self.term_focus(focus, true);
        self.event("TabEntered", vec![ScriptValue::Num((number + 1) as f64)]);
        if self.panes.contains_key(&focus) && focus != old {
            self.used(focus);
            self.event("PaneFocused", vec![ScriptValue::Num(focus as f64)]);
        }
        self.reset_mode(focus);
        self.relayout();
    }

    /// A new, empty tab after the current one, made current (its first
    /// pane goes in next).
    pub(super) fn open_tab(&mut self) {
        let id = self.next_tab;
        self.next_tab += 1;
        let ws = self.cur_ws_mut();
        ws.tabs.insert(ws.tab + 1, Tab::new(id));
        self.enter_tab(self.cur_ws().tab + 1);
    }

    /// The panes that go with tab `i`: its tiled ones and its own floats.
    pub(super) fn tab_panes(&self, i: usize) -> Vec<PaneId> {
        let id = self.cur_ws().tabs[i].id;
        let mut panes = self.layouts().find(|(t, _)| *t == i).map(|(_, l)| l.panes()).unwrap_or_default();
        panes.extend(self.cur_ws().floats.iter().filter(|f| f.tab == FloatTab::Only(id)).map(|f| f.pane));
        panes
    }

    /// Close tab `i` with its panes (its own floats included); their buffers
    /// stay, hidden. The tab after it becomes current if it was (Vim). The
    /// last tab: the session ends.
    pub(super) fn remove_tab(&mut self, i: usize) -> Outcome {
        if self.cur_ws().tabs.len() <= 1 {
            return Outcome::Quit;
        }
        if i == self.cur_ws().tab {
            // (Hooks see the tab numbered as it is after the close.)
            if i + 1 < self.cur_ws().tabs.len() {
                self.enter_tab_numbered(i + 1, i);
            } else {
                self.enter_tab(i - 1);
            }
        }
        let id = self.cur_ws().tabs[i].id;
        let panes = self.tab_panes(i);
        self.cur_ws_mut().floats.retain(|f| f.tab != FloatTab::Only(id));
        self.cur_ws_mut().tabs.remove(i);
        if i < self.cur_ws().tab {
            self.cur_ws_mut().tab -= 1;
        }
        for p in panes {
            self.discard_pane(p);
        }
        self.event("TabClosed", vec![ScriptValue::Num((i + 1) as f64)]);
        self.relayout();
        Outcome::Redraw
    }

    /// Forget pane `id` (already out of its layout or the floats): its
    /// buffer is hidden unless shown elsewhere.
    pub(super) fn discard_pane(&mut self, id: PaneId) {
        // Its own decorations go with it, wherever they are (ids are never
        // reused: nothing else could show them).
        for t in self.texts.values_mut() {
            // Only where it has some (marks_mut takes a new stamp).
            if t.buf.marks().iter().any(|m| m.spec.pane == Some(id)) {
                t.buf.marks_mut().remove_pane(id);
            }
        }
        if let Some(e) = self.panes.remove(&id) {
            if id == self.focus()
                && let Some(t) = e.term().and_then(|b| self.terms.get_mut(&b))
            {
                t.term.focus(false);
            }
            self.hide(e.kind);
        }
        self.md_history.remove(&id);
        self.event("PaneClosed", vec![ScriptValue::Num(id as f64)]);
        for p in [&mut self.hovered, &mut self.captured] {
            if *p == Some(id) {
                *p = None;
            }
        }
    }

    /// Close pane `id` of tab `i`, not the current one: as [`Session::close`]
    /// there, without moving the focus (the tab fixes it when entered).
    pub(super) fn close_in_tab(&mut self, i: usize, id: PaneId) -> Outcome {
        let mut gone = false;
        if self.is_float(id) {
            self.cur_ws_mut().floats.retain(|f| f.pane != id);
        } else {
            // Its own shown float takes the place of its last tiled pane.
            let tab = FloatTab::Only(self.cur_ws().tabs[i].id);
            let top = (!self.cur_ws().tabs[i].floats_hidden)
                .then(|| self.cur_ws().floats.iter().rev().find(|f| f.tab == tab && f.focusable).map(|f| f.pane))
                .flatten();
            let ws = self.cur_ws_mut();
            if let Some(layout) = ws.tabs[i].layout.as_mut() {
                if layout.panes().len() <= 1 {
                    // Else the tab closes.
                    match top {
                        Some(top) => {
                            layout.replace(id, top);
                            ws.floats.retain(|f| f.pane != top);
                        }
                        None => gone = true,
                    }
                } else {
                    layout.remove(id);
                }
            }
        }
        if gone {
            return self.remove_tab(i);
        }
        // Not focused there any more: forget it as that tab's focus too.
        if self.cur_ws().tabs[i].focus == id {
            self.cur_ws_mut().tabs[i].focus = 0;
        }
        self.fix_focus(i);
        let focus = self.focus();
        self.cur_tab_mut().focus = 0;
        self.discard_pane(id);
        self.cur_tab_mut().focus = focus;
        self.relayout();
        Outcome::Redraw
    }

    /// Move `pane` (of the current tab) to a new tab after it (Vim's
    /// `<C-w>T`). A tab's only tiled pane stays.
    pub(super) fn break_pane(&mut self, pane: PaneId) -> Result<(), String> {
        if !self.panes.contains_key(&pane) || self.tab_of(pane) != Some(self.cur_ws().tab) {
            return Err(format!("no pane {pane} in this tab"));
        }
        if self.is_float(pane) {
            self.cur_ws_mut().floats.retain(|f| f.pane != pane);
        } else {
            let tab = self.cur_tab_mut();
            let layout = tab.layout.as_mut().ok_or("no tiled pane")?;
            if layout.panes().len() <= 1 {
                return Err("the tab's only tiled pane stays".into());
            }
            layout.remove(pane);
            if tab.tiled_focus == pane {
                tab.tiled_focus = layout.panes()[0];
            }
        }
        // The tab left behind keeps a focus it shows.
        self.term_focus(pane, false);
        let tab = self.cur_tab_mut();
        tab.focus = tab.tiled_focus;
        self.open_tab();
        self.cur_tab_mut().layout = Some(Layout::new(pane));
        self.set_focus(pane);
        self.relayout();
        Ok(())
    }

    /// Move the current tab as Vim's `:tabmove`: after tab `to` (counted
    /// from 1; 0: first), or by `+N`/`-N` places; `None`: last.
    pub(super) fn move_tab(&mut self, to: Option<&str>) -> Result<(), String> {
        let last = self.cur_ws().tabs.len() - 1;
        let target = match to.map(str::trim) {
            None | Some("") | Some("$") => last,
            Some(s) if s.starts_with('+') || s.starts_with('-') => {
                let n: i64 = s.parse().map_err(|_| format!("{s:?} is not +N or -N"))?;
                (self.cur_ws().tab as i64 + n).clamp(0, last as i64) as usize
            }
            Some(s) => {
                let n: usize = s.parse().map_err(|_| format!("{s:?} is not a tab number"))?;
                // After tab N, counted before the move.
                if n > self.cur_ws().tab { n.min(self.cur_ws().tabs.len()) - 1 } else { n }
            }
        };
        let ws = self.cur_ws_mut();
        let t = ws.tabs.remove(ws.tab);
        ws.tabs.insert(target, t);
        ws.tab = target;
        Ok(())
    }

    /// The tabs, for `tabs()`.
    pub(super) fn tab_list(&self) -> ScriptValue {
        let list = (0..self.cur_ws().tabs.len())
            .map(|i| {
                let id = self.cur_ws().tabs[i].id;
                let mut panes = self.layouts().find(|(t, _)| *t == i).map(|(_, l)| l.panes()).unwrap_or_default();
                panes.extend(self.cur_ws().floats.iter().filter(|f| f.tab == FloatTab::Only(id)).map(|f| f.pane));
                ScriptValue::map([
                    ("index", ScriptValue::Num((i + 1) as f64)),
                    ("name", self.cur_ws().tabs[i].name.clone().map_or(ScriptValue::Null, ScriptValue::Str)),
                    ("label", ScriptValue::Str(self.tab_label(i))),
                    ("current", ScriptValue::Bool(i == self.cur_ws().tab)),
                    ("panes", ScriptValue::List(panes.into_iter().map(|p| ScriptValue::Num(p as f64)).collect())),
                ])
            })
            .collect();
        ScriptValue::List(list)
    }

    /// The panes on screen: the current tab's tiled panes and shown floats.
    pub(super) fn here_panes(&self) -> Vec<PaneId> {
        let mut v = self.cur_tab().layout.as_ref().map(|l| l.panes()).unwrap_or_default();
        v.extend(self.shown_floats().iter().map(|f| f.pane));
        v
    }

    /// A float's `tabpage` as Vim's popups take it: 0 the current tab, -1
    /// every tab, N tab page N.
    pub(super) fn float_tab(&self, v: &ScriptValue) -> Result<FloatTab, String> {
        let n = match v {
            ScriptValue::Num(n) => *n as i64,
            ScriptValue::Str(s) => s.trim().parse().map_err(|_| format!("tabpage: {s:?} is not a number"))?,
            other => return Err(format!("tabpage: {other:?} is not a number")),
        };
        Ok(match n {
            -1 => FloatTab::All,
            0 => FloatTab::Only(self.tab_id()),
            n if n > 0 => FloatTab::Only(self.cur_ws().tabs[self.tab_number(n)?].id),
            n => return Err(format!("tabpage: {n} is not -1, 0 or a tab page")),
        })
    }

    /// The index of tab page `n` (counted from 1).
    pub(super) fn tab_number(&self, n: impl TryInto<usize> + std::fmt::Display + Copy) -> Result<usize, String> {
        match n.try_into().ok().and_then(|n: usize| n.checked_sub(1)) {
            Some(i) if i < self.cur_ws().tabs.len() => Ok(i),
            _ => Err(format!("no tab page {n} (there are {})", self.cur_ws().tabs.len())),
        }
    }

    /// Whether the tab line takes the top row.
    pub(super) fn tabline_shown(&self) -> bool {
        let wanted = match self.options.showtabline {
            ShowTabline::Never => false,
            ShowTabline::Auto => self.cur_ws().tabs.len() > 1,
            ShowTabline::Always => true,
        };
        wanted && self.geometry.rows > 1
    }

    /// The tab line, and the columns each tab takes on it.
    pub(super) fn tabline(&self) -> Option<(TextGrid, Vec<(usize, usize)>)> {
        if !self.tabline_shown() {
            return None;
        }
        let labels: Vec<(String, String)> =
            self.tab_labels().into_iter().enumerate().map(|(i, l)| (format!(" {} ", i + 1), l)).collect();
        let (row, spans) = tabline_cells(&labels, self.cur_ws().tab, self.geometry.cols as usize);
        Some((TextGrid { col: 0, row: 0, rows: vec![row] }, spans))
    }

    /// Clicks on the tab line: the left button goes to the tab, the middle
    /// one closes it. `Some` when the event was the tab line's.
    pub(super) fn tabline_mouse(&mut self, m: &MouseEvent, col: i32, row: i32) -> Option<Outcome> {
        if row != 0 || self.captured.is_some() || self.dragging.is_some() || self.float_drag.is_some() {
            return None;
        }
        let (_, spans) = self.tabline()?;
        let tab = spans.iter().position(|&(a, b)| (a..b).contains(&(col.max(0) as usize)));
        Some(match (m.kind, tab) {
            (MouseEventKind::Press(MouseButton::Left), Some(i)) => {
                self.enter_tab(i);
                Outcome::Redraw
            }
            (MouseEventKind::Press(MouseButton::Middle), Some(i)) if self.cur_ws().tabs.len() > 1 => {
                self.request_close_tab(i)
            }
            _ => Outcome::None,
        })
    }
}

/// The tab line's cells for tabs (number, label), `current` highlighted,
/// `cols` wide, and the columns each tab takes. Labels shrink to fit, as
/// far as the numbers still do.
fn tabline_cells(tabs: &[(String, String)], current: usize, cols: usize) -> (Vec<Cell>, Vec<(usize, usize)>) {
    let full: usize = tabs.iter().map(|(n, l)| str_width(n) + str_width(l) + 1).sum();
    // Room per label when they do not all fit.
    let room = if full <= cols {
        usize::MAX
    } else {
        let numbers: usize = tabs.iter().map(|(n, _)| str_width(n) + 1).sum();
        cols.saturating_sub(numbers) / tabs.len().max(1)
    };
    let bg = Color::Rgb([BACKGROUND[0], BACKGROUND[1], BACKGROUND[2]]);
    let mut row = Vec::new();
    let mut spans = Vec::new();
    for (i, (number, label)) in tabs.iter().enumerate() {
        let on = i == current;
        let fg = if on { Color::Rgb([0xee, 0xee, 0xee]) } else { Color::Rgb([0xaa, 0xaa, 0xaa]) };
        let bg = if on { Color::Rgb([0x5f, 0x5f, 0x66]) } else { bg };
        let attrs = Attrs { bold: on, ..Attrs::default() };
        let start = row.len();
        let mut used = 0;
        let label: String = label.chars().filter(|c| !c.is_control()).collect();
        let numbers = graphemes(number).count();
        for (j, g) in graphemes(number).chain(graphemes(&label)).enumerate() {
            let w = grapheme_width(g);
            if j >= numbers && used + w > room {
                break;
            }
            if j >= numbers {
                used += w;
            }
            row.push(Cell { text: g.to_owned(), width: w as u8, fg, bg, attrs });
            if w == 2 {
                row.push(Cell { text: String::new(), width: 0, fg, bg, attrs });
            }
        }
        row.push(Cell { text: " ".into(), width: 1, fg, bg, attrs });
        spans.push((start, row.len()));
    }
    // Cut at the screen's edge (a wide character there goes blank), then
    // fill the rest of the row.
    row.truncate(cols);
    if row.last().is_some_and(|c| c.width == 2) {
        let c = row.last_mut().expect("checked");
        (c.text, c.width) = (" ".into(), 1);
    }
    let blank = Cell { text: " ".into(), width: 1, fg: Color::Default, bg, attrs: Attrs::default() };
    row.resize(cols, blank);
    (row, spans)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(row: &[Cell]) -> String {
        row.iter().map(|c| c.text.as_str()).collect::<String>().trim_end().to_owned()
    }

    #[test]
    fn the_tab_line_shows_numbers_and_labels_and_shrinks_them_to_fit() {
        let tabs = |l: &[&str]| -> Vec<(String, String)> {
            l.iter().enumerate().map(|(i, s)| (format!(" {} ", i + 1), (*s).to_owned())).collect()
        };
        let (row, spans) = tabline_cells(&tabs(&["shell", "paper.pdf"]), 1, 40);
        assert_eq!(text(&row), " 1 shell  2 paper.pdf");
        assert_eq!(spans, [(0, 9), (9, 22)]);
        assert_eq!(row.len(), 40);
        assert!(row[10].attrs.bold && !row[1].attrs.bold, "the current tab stands out");
        // Too narrow: the labels shrink, the numbers stay.
        let (row, spans) = tabline_cells(&tabs(&["abcdefgh", "ijklmnop"]), 0, 16);
        assert_eq!(text(&row), " 1 abcd  2 ijkl");
        assert_eq!(spans, [(0, 8), (8, 16)]);
        // Wide characters keep their spacer cell.
        let (row, _) = tabline_cells(&tabs(&["数式"]), 0, 20);
        assert_eq!(text(&row), " 1 数式");
        assert_eq!((row[3].width, row[4].width), (2, 0));
    }
}
