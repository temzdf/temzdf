//! The script host: runs the user's JavaScript/TypeScript configuration in
//! QuickJS (rquickjs) and talks to the session over
//! `temzdf_protocol::script`. The server runs it as a WebAssembly guest
//! (crates/temzdf-script-guest, crates/temzdf-script-runner). See
//! doc/design/script-host.md.

#[cfg(feature = "host")]
mod eval;
#[cfg(feature = "host")]
mod host;
#[cfg(feature = "host")]
pub mod link;
pub mod native_fs;
pub mod native_process;
#[cfg(feature = "host")]
mod paths;
#[cfg(feature = "host")]
pub mod strip;
#[cfg(feature = "host")]
mod text_codec;
pub mod types;

#[cfg(feature = "host")]
pub use host::{run_link, run_stream, run_with_log};
