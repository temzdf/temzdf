//! temzdf sessions. [`session::Session`] holds the panes, their documents,
//! layout and focus and composes the frame clients show; it has no sockets or
//! terminal, so the standalone viewer, headless rendering and the session
//! server share it. See doc/design/session-server.md.

pub mod accept;
pub mod action;
mod clip;
pub mod daemon;
pub mod forward;
pub mod keymap;
pub mod layout;
mod paths;
pub mod session;
mod socket_file;
pub mod watchdog;
