//! The files of the sockets a server listens on: the session's
//! (`daemon.rs`) and the forward-search ones (`forward.rs`). Each is
//! removed when its server is done with it, but only while it is still the
//! one that server made: a cleaner of the runtime directory may have
//! removed it, and another server made a new one at the same path.

use std::path::{Path, PathBuf};

use temzdf_protocol::{self as proto, Listener};

/// Listen at `path` (nothing may be there), the file marked to be kept
/// ([`keep_from_cleaners`]) and removed when the returned guard goes.
pub(crate) fn listen(path: &Path) -> std::io::Result<(Listener, RemoveOnDrop)> {
    let listener = Listener::bind(path)?;
    keep_from_cleaners(path);
    Ok((listener, RemoveOnDrop::new(path)))
}

/// The sticky bit on the socket file at `path` (Unix), as zellij does:
/// systemd-tmpfiles' age-based cleaning of the runtime and temporary
/// directories leaves files with it alone. Only added to the mode the
/// file has. Where it cannot be set (BSD systems, macOS among them, may
/// refuse it on anything but a directory unless the user is root; not
/// checked), the file goes without: the server
/// listens again when its file goes (the session's: `daemon.rs`; the
/// forward-search ones: `Session::serve_free_forward_sockets`).
#[cfg(unix)]
pub(crate) fn keep_from_cleaners(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(m) = std::fs::symlink_metadata(path) {
        let mode = m.permissions().mode() | 0o1000;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
    }
}

#[cfg(not(unix))]
pub(crate) fn keep_from_cleaners(_: &Path) {}

/// Removes the socket file when dropped, unless another one replaced it
/// meanwhile (a server that lost its socket must not take the new one's).
#[derive(Debug)]
pub(crate) struct RemoveOnDrop {
    path: PathBuf,
    id: Option<proto::FileId>,
}

impl RemoveOnDrop {
    pub(crate) fn new(path: &Path) -> Self {
        Self { path: path.to_owned(), id: proto::file_id(path) }
    }

    /// The socket is still there, and the one this server bound.
    pub(crate) fn still_ours(&self) -> bool {
        self.id.is_some() && proto::file_id(&self.path) == self.id
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if self.still_ours() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

// (Linux only: other systems may refuse the sticky bit on sockets.)
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "Miri has no Unix sockets")]
    fn socket_files_have_the_sticky_bit() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("temzdf-sticky-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let (_listener, file) = listen(&path).unwrap();
        let mode = std::fs::symlink_metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o1000, 0o1000, "{mode:o}");
        drop(file);
        assert!(path.symlink_metadata().is_err(), "removed: still ours");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
