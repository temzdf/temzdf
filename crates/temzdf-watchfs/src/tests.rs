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
    /// How many registrations hold directory `dir` (none: not watched).
    fn users(&self, dir: &Path) -> Option<usize> {
        let st = self.lock();
        let key = st.key_of(&temzdf_paths::canonical(dir))?;
        st.dirs.get(&key).map(|d| d.holders)
    }

    /// Whether the directory at `dir` now is the one watched there.
    fn watches_now(&self, dir: &Path) -> bool {
        let dir = temzdf_paths::canonical(dir);
        let st = self.lock();
        st.by_path.get(&dir).and_then(|k| st.dirs.get(k)).is_some_and(|d| Some(d.id) == temzdf_paths::file_id(&dir))
    }
}

/// Wait until `dir`, made again, is watched again: its file heard (the
/// directory going, or the call after watching again), the directory now
/// there watched, and nothing more heard for a while.
fn settle(hub: &Hub, rx: &Receiver<()>, dir: &Path) {
    assert!(heard(rx, HEARD), "the directory going was heard");
    let deadline = std::time::Instant::now() + HEARD;
    while !hub.watches_now(dir) {
        assert!(std::time::Instant::now() < deadline, "{} was not watched again", dir.display());
        std::thread::sleep(Duration::from_millis(10));
    }
    while rx.recv_timeout(QUIET).is_ok() {}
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
    assert_eq!(hub.lock().dirs.len(), 2, "one watch for the directory, one for its parent");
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
    assert_eq!(hub.lock().dirs.len(), 2, "the directory and the parent of both paths");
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

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_directory_removed_and_made_again_is_watched_again_and_no_watch_is_left_over() {
    let base = scratch("remade");
    let dir = base.join("build");
    std::fs::create_dir(&dir).unwrap();
    let f = dir.join("out.pdf");
    std::fs::write(&f, "0").unwrap();
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &f);
    for round in 1..=3 {
        // `rm -rf build && mkdir build`, as a typesetter or `git checkout`.
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        settle(&hub, &rx, &dir);
        std::fs::write(&f, round.to_string()).unwrap();
        assert!(heard(&rx, HEARD), "written after the directory was made again ({round})");
    }
    let st = hub.lock();
    assert_eq!((st.dirs.len(), st.by_path.len(), st.by_id.len()), (2, 2, 2), "the directory and its parent");
    drop(st);
    assert_eq!((hub.users(&dir), hub.users(&base)), (Some(1), Some(1)));
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_directory_renamed_away_and_made_again_is_watched_again_and_not_the_one_moved() {
    let base = scratch("renamed");
    let (dir, old) = (base.join("build"), base.join("build.old"));
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("out.pdf"), "0").unwrap();
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &dir.join("out.pdf"));
    std::fs::rename(&dir, &old).unwrap();
    std::fs::create_dir(&dir).unwrap();
    settle(&hub, &rx, &dir);
    std::fs::write(old.join("out.pdf"), "moved").unwrap();
    assert!(!heard(&rx, QUIET), "the directory moved away is no longer watched");
    std::fs::write(dir.join("out.pdf"), "new").unwrap();
    assert!(heard(&rx, HEARD), "the new directory is watched");
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
#[cfg_attr(windows, ignore = "a race on Windows: doc/dev/known-issues.md, Watching files")]
fn a_directory_made_again_with_its_parents_is_watched_again() {
    let base = scratch("parents");
    let dir = base.join("a").join("b");
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("out.pdf");
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &f);
    // `mkdir -p`: the next directory is there before it is waited for.
    std::fs::remove_dir_all(base.join("a")).unwrap();
    std::fs::create_dir_all(&dir).unwrap();
    settle(&hub, &rx, &dir);
    std::fs::write(&f, "1").unwrap();
    assert!(heard(&rx, HEARD), "written after `mkdir -p`");
    // One at a time, each waited for in the one above.
    std::fs::remove_dir_all(base.join("a")).unwrap();
    assert!(heard(&rx, HEARD), "the directories going were heard");
    while rx.recv_timeout(QUIET).is_ok() {}
    std::fs::create_dir(base.join("a")).unwrap();
    while rx.recv_timeout(QUIET).is_ok() {}
    std::fs::create_dir(&dir).unwrap();
    settle(&hub, &rx, &dir);
    std::fs::write(&f, "2").unwrap();
    assert!(heard(&rx, HEARD), "written after the directories were made one at a time");
    assert_eq!(hub.lock().dirs.len(), 2, "the directory and its parent, not the ones above");
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn a_parent_removed_unheard_with_the_directory_is_watched_again_too() {
    let base = scratch("parent-unheard");
    let (parent, dir) = (base.join("a"), base.join("a").join("b"));
    std::fs::create_dir_all(&dir).unwrap();
    let f = dir.join("out.pdf");
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &f);
    // As on Windows: the parent's own removal is not reported, only the
    // directory's, by the parent's watch.
    hub.lock().deaf_to.push(temzdf_paths::canonical(&parent));
    {
        // Both made again before the directory's removal is dispatched.
        let _held = hub.lock();
        if cfg!(windows) {
            // A directory with a watched one in it cannot be renamed.
            std::fs::remove_dir_all(&parent).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
        } else {
            // Made while the old ones are still there (moved aside), so
            // that the new ones cannot have their inode numbers.
            let aside = base.join("aside");
            std::fs::rename(&parent, &aside).unwrap();
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::remove_dir_all(&aside).unwrap();
        }
    }
    settle(&hub, &rx, &dir);
    assert!(hub.watches_now(&parent), "the parent made again is watched, not the one removed");
    std::fs::write(&f, "1").unwrap();
    assert!(heard(&rx, HEARD), "written after the directories were made again");
    assert_eq!(hub.lock().dirs.len(), 2, "the directory and its parent");
}

#[test]
#[cfg_attr(miri, ignore = "inotify")]
fn what_is_written_before_the_directory_is_watched_again_is_heard() {
    let base = scratch("written-before");
    let dir = base.join("build");
    std::fs::create_dir(&dir).unwrap();
    // Not there yet: removing the directory says nothing of it.
    let f = dir.join("out.pdf");
    let hub = Hub::new();
    let (_w, rx) = watch(&hub, &f);
    {
        // The hub cannot watch the new directory before the file is written.
        let _held = hub.lock();
        std::fs::remove_dir(&dir).unwrap();
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&f, "1").unwrap();
    }
    assert!(heard(&rx, HEARD), "called once the directory was watched again");
}

#[cfg(unix)]
#[test]
#[cfg_attr(miri, ignore = "the file system")]
fn a_directory_reached_through_a_symlink_is_watched_again_by_both_names() {
    let base = scratch("linked-dir");
    let real = base.join("out");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, base.join("build")).unwrap();
    let base = temzdf_paths::canonical(&base);
    let entries: Vec<(PathBuf, OsString)> = plan(&base.join("build").join("doc.pdf"))
        .into_iter()
        .filter(|w| w.kind == WantKind::Entry)
        .map(|w| (w.dir, w.name))
        .collect();
    assert!(entries.contains(&(base.clone(), "out".into())), "{entries:?}");
    assert!(entries.contains(&(base.clone(), "build".into())), "the link replaced: {entries:?}");
}
