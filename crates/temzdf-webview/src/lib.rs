//! Web pages in temzdf panes (doc/design/webview.md): a headless Chromium
//! of the user's, driven over the DevTools protocol through a pipe
//! ([`browser`], [`cdp`]), one target per page ([`page`]), its frames a
//! screencast of PNGs decoded on the reading thread. A prototype: no
//! keyboard input, no new windows. Panes produce scenes; this
//! crate knows nothing of terminals.

pub mod browser;
pub mod cdp;
pub mod page;

pub use browser::{Browser, Sink};
pub use cdp::{Frame, Incoming, View};
pub use page::{MAX_MAGNIFY, Out, Page, Scroll};
