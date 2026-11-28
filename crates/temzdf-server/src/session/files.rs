//! Files the session keeps for the user alone (swap files, undo files, the
//! scripts' storage): readable by the user only, replaced whole.

use std::path::{Path, PathBuf};

/// Make `dir` (and its parents) if missing, a new one readable by the user
/// only (0700).
pub(super) fn create_private_dir(dir: &Path) -> Result<(), String> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir).map_err(|e| format!("{}: {e}", dir.display()))
}

/// Write `bytes` to `path` for the user's eyes only, replaced whole: its
/// directory made (0700) if missing, the bytes written to `PATH.tmp` (0600)
/// and renamed over `path`.
pub(super) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    create_private_dir(path.parent().expect("in a directory"))?;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut open = std::fs::OpenOptions::new();
    open.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let written = open.open(&tmp).and_then(|mut w| w.write_all(bytes).and_then(|()| w.sync_all()));
    written.and_then(|()| std::fs::rename(&tmp, path)).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", path.display())
    })
}
