//! PDF documents of the session: opening them, the panes waiting for one to
//! open, and forward search.

use super::*;

pub(super) struct DocEntry {
    pub(super) path: PathBuf,
    pub(super) name: String,
    pub(super) host: Option<DocumentHost>,
    pub(super) opening: Option<Opening>,
    /// Panes to create once it opened.
    pub(super) waiting: Vec<Waiting>,
    forward: Option<forward::Server>,
    /// A forward search that came while it opened (its socket listens from
    /// the start: `temzdf --forward` sends one to the session it started).
    pub(super) forward_waiting: Option<Forward>,
    /// How the last pane showed it, for the next one.
    pub(super) view: Option<ViewState>,
}

/// A pane waiting for its document to open: where it goes, the tab it was
/// asked for (see `Session::pin_spot`) and the pane focused then (its
/// `PaneOpened`'s `from`).
pub(super) struct Waiting {
    pub(super) spot: Spot,
    pub(super) tab: tabs::TabId,
    pub(super) from: Option<PaneId>,
}

/// A file opens as a PDF by its extension, otherwise as text.
fn is_pdf(path: &Path) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf"))
}

impl Session {
    /// An inverse search (a Ctrl+click) on document `doc` found `loc`: the
    /// scripts' `SynctexInverse` hooks get it with the pane that asked (the
    /// first `panes_of` gives: the focused one), or that pane says where
    /// it is when nothing hooks it.
    pub(super) fn inverse_found(&mut self, doc: DocId, loc: temzdf_pdfview::host::SourceLocation) {
        let here = self.here_panes();
        let mut ids: Vec<PaneId> = self
            .panes
            .iter()
            .filter_map(|(id, e)| matches!(&e.kind, Kind::Pdf { doc: d, .. } if *d == doc).then_some(*id))
            .collect();
        ids.sort_by_key(|id| (*id != self.focus(), !here.contains(id), *id));
        let Some(&pane) = ids.first() else { return };
        let file = loc.file.display().to_string();
        if self.hooked("SynctexInverse") {
            let mut info = vec![
                ("file".to_owned(), ScriptValue::Str(file)),
                ("line".to_owned(), ScriptValue::Num(loc.line.into())),
            ];
            // 0: unknown (TeX rarely records columns), left out.
            if loc.column > 0 {
                info.push(("column".to_owned(), ScriptValue::Num(loc.column.into())));
            }
            self.event("SynctexInverse", vec![ScriptValue::Num(pane as f64), ScriptValue::Map(info)]);
        } else if let Some(PaneEntry { kind: Kind::Pdf { pane, .. }, .. }) = self.panes.get_mut(&pane) {
            pane.message = Some(format!("{file}:{} (hook SynctexInverse in the config to open it)", loc.line));
        }
    }

    /// `reload()` of document `doc`: read again now (once, however many
    /// panes show it) and watched again, as
    /// [`DocumentHost::reload_now`] does.
    pub(super) fn pdf_reload_now(&mut self, doc: DocId, now: Instant) -> Result<(), String> {
        let here = self.here_panes();
        let focus = self.focus();
        let host = self.docs.get_mut(&doc).and_then(|d| d.host.as_mut()).ok_or("the document is not open yet")?;
        let mut panes = Self::panes_of(&mut self.panes, doc, focus, &here);
        host.reload_now(&mut panes, now);
        Ok(())
    }

    /// Open `path` in a new pane: the first one, or beside the focused pane.
    /// A file already open is shared, not opened again.
    pub fn open(&mut self, path: &Path) -> Result<()> {
        self.open_at(path, self.next_spot())
    }

    pub(super) fn open_at(&mut self, path: &Path, spot: Spot) -> Result<()> {
        if !is_pdf(path) {
            return self.open_text(path, spot, true).map(drop);
        }
        let canonical = crate::paths::canonical(path);
        let open = self.docs.iter().map(|(&id, d)| (id, d.path.as_path()));
        if let Some(id) = temzdf_paths::find(&canonical, open, self.options.fileignorecase) {
            if self.docs[&id].host.is_some() {
                self.add_pdf_pane(id, spot);
            } else {
                let spot = self.pin_spot(spot);
                self.docs.get_mut(&id).expect("found").waiting.push(spot);
            }
            return Ok(());
        }
        let id = self.alloc_id();
        let events = self.events.clone();
        let sink: temzdf_pdfcore::workers::Sink = Arc::new(move |e| events(SessionEvent::Doc(id, e)));
        let opening = Opening::start(path, sink)?;
        let forward_server = match &self.forward_hub {
            Some(hub) if self.settings.serve_forward => {
                let events = self.events.clone();
                // A second viewer of the same file goes without, until the
                // first closes it (serve_free_forward_sockets).
                forward::serve(hub, path, move |req| events(SessionEvent::Forward(id, req))).ok()
            }
            _ => None,
        };
        let name = crate::paths::display_name(path);
        let spot = self.pin_spot(spot);
        self.docs.insert(
            id,
            DocEntry {
                path: canonical,
                name,
                host: None,
                opening: Some(opening),
                waiting: vec![spot],
                forward: forward_server,
                forward_waiting: None,
                view: None,
            },
        );
        Ok(())
    }

    /// `spot` as asked for now, to wait for a document: a float goes to the
    /// current tab rather than the one current once the file opened, a
    /// pane in the layout to this tab's layout, and it comes from the pane
    /// it would come from now.
    pub(super) fn pin_spot(&self, spot: Spot) -> Waiting {
        let from = self.spot_origin(&spot);
        let spot = match spot {
            Spot::Float(spec) if spec.tab.is_none() => {
                Spot::Float(floats::FloatSpec { tab: Some(tabs::FloatTab::Only(self.tab_id())), ..spec })
            }
            spot => spot,
        };
        Waiting { spot, tab: self.tab_id(), from }
    }

    /// A pane that waited for document `doc` to open: in the tab it was
    /// asked for (see `pin_spot`), without taking the focus from this one.
    pub(super) fn add_waiting_pane(&mut self, doc: DocId, w: Waiting) {
        let Waiting { spot, tab, from } = w;
        if !matches!(spot, Spot::Split { .. }) || tab == self.tab_id() {
            let focus = self.takes_focus(&spot);
            self.add_pdf_pane_focused(doc, spot, focus, from);
            return;
        }
        // Its tab closed meanwhile: so did the pane.
        let Some(i) = self.tab_index(tab) else { return };
        // As `add_pdf_pane_focused` and `open_pane` do, in that tab.
        if self.docs.get(&doc).is_some_and(|d| d.host.is_some()) {
            self.dragging = None;
            self.float_drag = None;
            let id = self.alloc_id();
            let placed = self.place_in(i, id, spot).map_err(|e| format!("{e:#}"));
            match placed.and_then(|rect| self.insert_pane(id, rect, doc, false, from)) {
                // The pane that tab shows focused when entered.
                Ok(()) => {
                    let tab = &mut self.cur_ws_mut().tabs[i];
                    (tab.focus, tab.tiled_focus) = (id, id);
                }
                Err(e) => self.message(&e),
            }
        }
        self.relayout();
    }

    /// Create a pane on an open document (or show it in a pane).
    pub(super) fn add_pdf_pane(&mut self, doc: DocId, spot: Spot) -> Option<PaneId> {
        let focus = self.takes_focus(&spot);
        let from = self.spot_origin(&spot);
        self.add_pdf_pane_focused(doc, spot, focus, from)
    }

    /// `add_pdf_pane`, the new pane focused if `focus` and coming from
    /// `from`. Unlike `add_pane`, what goes wrong is a message (the
    /// document opened in the background, nobody waits for an answer).
    fn add_pdf_pane_focused(&mut self, doc: DocId, spot: Spot, focus: bool, from: Option<PaneId>) -> Option<PaneId> {
        self.docs.get(&doc)?.host.as_ref()?;
        if let Spot::Replace(p) = spot {
            if let Err(e) = self.show_in(p, doc) {
                self.message(&e);
            }
            return Some(p);
        }
        match self.open_pane_from(doc, spot, focus, from) {
            Ok(id) => Some(id),
            Err(e) => {
                self.message(&e);
                None
            }
        }
    }

    /// Listen for forward searches about documents another viewer had the
    /// socket of, once it is free (that viewer closed the file or ended):
    /// else `temzdf --forward` would find nobody and start a new session.
    /// A socket of this session's whose file went is made again, or given
    /// up to another viewer that made one at its path meanwhile
    /// (`forward::Server::keep`). The server asks every few seconds.
    pub fn serve_free_forward_sockets(&mut self) {
        let Some(hub) = self.forward_hub.clone().filter(|_| self.settings.serve_forward) else { return };
        for (&id, d) in self.docs.iter_mut() {
            if d.forward.as_mut().is_some_and(|s| !s.keep()) {
                d.forward = None;
            }
            if d.forward.is_none() {
                let events = self.events.clone();
                d.forward = forward::serve_if_free(&hub, &d.path, move |req| events(SessionEvent::Forward(id, req)));
            }
        }
    }

    /// Forward-search sockets are listened on by `hub` (the session
    /// server's accept hub, or the standalone viewer's); without one,
    /// documents get none (`Settings::serve_forward` asks for them too).
    pub fn set_forward_hub(&mut self, hub: crate::accept::HubHandle) {
        self.forward_hub = Some(hub);
    }

    /// Ask for a forward search in the focused pane's document.
    pub fn forward(&mut self, req: Forward, now: Instant) {
        if let Some(doc) = self.panes.get(&self.focus()).and_then(PaneEntry::doc) {
            self.handle(SessionEvent::Forward(doc, req), now);
        }
    }
}
