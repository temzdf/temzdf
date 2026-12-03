use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::*;

/// Long enough for an event to arrive on a loaded machine.
const HEARD: Duration = Duration::from_secs(10);
/// How long a file not written to is given to (wrongly) hear something:
/// the event that should not reach it was dispatched with one that did.
const QUIET: Duration = Duration::from_millis(300);

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("temzdf-watchfs-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Watch `path` on `hub`; each change sends on the receiver.
fn watch(hub: &Arc<Hub>, path: &Path) -> (FileWatcher, Receiver<()>) {
    let (tx, rx) = channel();
    let tx = Mutex::new(tx);
    let id = hub
        .register(
            &std::path::absolute(path).unwrap(),
            Box::new(move || {
                let _ = tx.lock().unwrap().send(());
            }),
        )
        .unwrap();
    (FileWatcher { hub: hub.clone(), id }, rx)
}

/// Whether `rx` heard a change (draining what came with it).
fn heard(rx: &Receiver<()>, wait: Duration) -> bool {
    let got = rx.recv_timeout(wait).is_ok();
    while rx.try_recv().is_ok() {}
    got
}

impl Hub {
    /// How many registrations use directory `dir` (none: not watched).
    fn users(&self, dir: &Path) -> Option<usize> {
        let id = temzdf_paths::file_id(dir)?;
        self.lock().dirs.get(&id).map(|d| d.users)
    }
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn files_in_one_directory_share_its_watch_until_the_last_is_dropped() {
    let dir = scratch("shared");
    let (a, b) = (dir.join("a.txt"), dir.join("b.txt"));
    std::fs::write(&a, "a").unwrap();
    std::fs::write(&b, "b").unwrap();
    let hub = Hub::new();
    let (wa, ra) = watch(&hub, &a);
    let (wb, rb) = watch(&hub, &b);
    assert_eq!(hub.users(&dir), Some(2));
    assert_eq!(hub.lock().dirs.len(), 1, "one watch for the directory");
    drop(wa);
    assert_eq!(hub.users(&dir), Some(1));
    std::fs::write(&b, "b2").unwrap();
    assert!(heard(&rb, HEARD), "the other file still heard");
    std::fs::write(&a, "a2").unwrap();
    assert!(!heard(&ra, QUIET), "a dropped watcher hears nothing");
    drop(wb);
    assert_eq!(hub.users(&dir), None, "the directory is no longer watched");
    assert!(hub.lock().by_path.is_empty());
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_file_of_the_same_name_in_another_directory_hears_nothing() {
    let (d1, d2) = (scratch("same-name-1"), scratch("same-name-2"));
    let (f1, f2) = (d1.join("main.tex"), d2.join("main.tex"));
    std::fs::write(&f1, "1").unwrap();
    std::fs::write(&f2, "2").unwrap();
    let hub = Hub::new();
    let (_w1, r1) = watch(&hub, &f1);
    let (_w2, r2) = watch(&hub, &f2);
    std::fs::write(&f1, "1b").unwrap();
    assert!(heard(&r1, HEARD));
    assert!(!heard(&r2, QUIET), "only the file written hears");
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_file_replaced_by_a_rename_is_heard() {
    let dir = scratch("atomic");
    let f = dir.join("doc.pdf");
    std::fs::write(&f, "old").unwrap();
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &f);
    let tmp = dir.join(".doc.pdf.tmp");
    std::fs::write(&tmp, "new").unwrap();
    // The temporary file's own events may come: start counting after.
    while rx.recv_timeout(QUIET).is_ok() {}
    std::fs::rename(&tmp, &f).unwrap();
    assert!(heard(&rx, HEARD));
    // And again: the new inode is watched through the directory too.
    std::fs::write(&f, "newer").unwrap();
    assert!(heard(&rx, HEARD));
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_symlinks_target_changing_is_heard() {
    let (links, targets) = (scratch("link-dir"), scratch("target-dir"));
    let target = targets.join("real.md");
    std::fs::write(&target, "x").unwrap();
    let link = links.join("link.md");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &link);
    std::fs::write(&target, "y").unwrap();
    assert!(heard(&rx, HEARD));
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_directory_through_a_symlink_is_watched_once() {
    let real = scratch("dir-real");
    let alias = real.with_file_name(format!("{}-alias", real.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_file(&alias);
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    std::fs::write(real.join("a"), "a").unwrap();
    std::fs::write(real.join("b"), "b").unwrap();
    let hub = Hub::new();
    let (_wa, ra) = watch(&hub, &real.join("a"));
    let (wb, rb) = watch(&hub, &alias.join("b"));
    assert_eq!(hub.users(&real), Some(2));
    assert_eq!(hub.lock().dirs.len(), 1);
    std::fs::write(alias.join("b"), "b2").unwrap();
    assert!(heard(&rb, HEARD));
    drop(wb);
    std::fs::write(real.join("a"), "a2").unwrap();
    assert!(heard(&ra, HEARD), "dropping the other path's file kept the watch");
    let _ = std::fs::remove_file(&alias);
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn lost_events_and_errors_reach_every_file() {
    let (d1, d2) = (scratch("rescan-1"), scratch("rescan-2"));
    let hub = Hub::new();
    let (_w1, r1) = watch(&hub, &d1.join("one"));
    let (_w2, r2) = watch(&hub, &d2.join("two"));
    let overflow = notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
    hub.dispatch(Ok(overflow));
    assert!(heard(&r1, Duration::ZERO) && heard(&r2, Duration::ZERO));
    hub.dispatch(Err(Error::generic("test")));
    assert!(heard(&r1, Duration::ZERO) && heard(&r2, Duration::ZERO));
    // An event about another file reaches neither.
    let other = notify::Event::new(notify::EventKind::Any).add_path(d1.join("three"));
    hub.dispatch(Ok(other));
    assert!(!heard(&r1, Duration::ZERO) && !heard(&r2, Duration::ZERO));
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_callback_may_watch_and_drop_watchers() {
    let dir = scratch("reentrant");
    let (a, b) = (dir.join("a"), dir.join("b"));
    std::fs::write(&a, "a").unwrap();
    let hub = Hub::new();
    let weak = Arc::downgrade(&hub);
    let (tx, rx) = channel();
    let tx = Mutex::new(tx);
    let b2 = b.clone();
    let id = hub
        .register(
            &a,
            Box::new(move || {
                let Some(hub) = weak.upgrade() else { return };
                let id = hub.register(&b2, Box::new(|| {})).unwrap();
                drop(FileWatcher { hub, id });
                let _ = tx.lock().unwrap().send(());
            }),
        )
        .unwrap();
    let _w = FileWatcher { hub: hub.clone(), id };
    std::fs::write(&a, "a2").unwrap();
    assert!(heard(&rx, HEARD), "the callback ran to its end");
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn many_files_take_one_watcher() {
    let base = scratch("many");
    let watchers: Vec<FileWatcher> = (0..200)
        .map(|i| {
            let dir = base.join(format!("d{i}"));
            std::fs::create_dir(&dir).unwrap();
            watch_file(&dir.join("f.txt"), || {}).unwrap()
        })
        .collect();
    assert_eq!(global().lock().watchers_made, 1);
    drop(watchers);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn a_missing_directory_is_an_error() {
    let dir = std::env::temp_dir().join(format!("temzdf-watchfs-{}-missing", std::process::id()));
    let e = Hub::new().register(&dir.join("f"), Box::new(|| {})).unwrap_err();
    assert!(matches!(e.kind, ErrorKind::PathNotFound), "{e:?}");
}

#[test]
fn a_limit_reached_names_the_setting_to_raise() {
    let full = describe(&Error::new(ErrorKind::MaxFilesWatch));
    assert!(full.starts_with("auto-reload is off: "), "{full}");
    if cfg!(target_os = "linux") {
        assert!(full.contains("fs.inotify.max_user_watches"), "{full}");
        let instances = describe(&Error::io(std::io::Error::from_raw_os_error(24)));
        assert!(instances.contains("fs.inotify.max_user_instances"), "{instances}");
    }
    assert_eq!(limit_setting(&Error::path_not_found()), None);
}

#[test]
#[cfg_attr(miri, ignore = "the file system")]
fn watching_fails_under_a_directory_made_to_fail() {
    let dir = scratch("injected");
    let guard = testing::fail_under(&dir);
    let e = watch_file(&dir.join("f"), || {}).unwrap_err();
    assert!(matches!(e.kind, ErrorKind::MaxFilesWatch), "{e:?}");
    drop(guard);
    watch_file(&dir.join("f"), || {}).unwrap();
}
