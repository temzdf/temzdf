//! Workspaces: bundles of tab pages, each with its own current tab page and
//! floats; panes and buffers are the session's, shared by all of them
//! (`doc/design/workspaces.md`). The session has one workspace for now.

use super::Session;
use super::floats::Float;
use super::tabs::{Tab, TabId};

pub(super) type WorkspaceId = u32;

pub(super) struct Workspace {
    /// Its variables' owner (`VarOwner::Workspace`).
    pub id: WorkspaceId,
    // (Nothing names a workspace yet.)
    #[allow(dead_code)]
    pub name: Option<String>,
    /// The tab pages, and the current one's index.
    pub tabs: Vec<Tab>,
    pub tab: usize,
    /// Floating panes, bottom to top (whether they are hidden: each tab's).
    pub floats: Vec<Float>,
}

impl Workspace {
    /// A workspace with one empty tab page, `tab`.
    pub(super) fn new(id: WorkspaceId, tab: TabId) -> Self {
        Self { id, name: None, tabs: vec![Tab::new(tab)], tab: 0, floats: Vec::new() }
    }
}

impl Session {
    /// The current workspace. (The only place, with `cur_ws_mut`, that
    /// picks it: the current workspace may become each client's.)
    pub(super) fn cur_ws(&self) -> &Workspace {
        &self.workspaces[self.workspace]
    }

    /// The current workspace, to change.
    pub(super) fn cur_ws_mut(&mut self) -> &mut Workspace {
        let i = self.workspace;
        &mut self.workspaces[i]
    }

    /// Every tab page of every workspace.
    pub(super) fn all_tabs(&self) -> impl Iterator<Item = &Tab> {
        self.workspaces.iter().flat_map(|w| &w.tabs)
    }
}
