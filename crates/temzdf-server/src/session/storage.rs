//! The scripts' key-value storage (`temzdf/storage`, doc/design/storage.md):
//! the actions `storage.get`, `storage.set`, `storage.remove` and
//! `storage.clear` on an area (`"session"`: the server's memory, kept
//! across configuration reloads; `"local"`: a file per namespace under the
//! state directory, shared by every session) and a namespace. Values cross
//! the action as JSON text, so that `null` stays `null` (the session's
//! answers otherwise reach scripts with their nulls as undefined).
//!
//! `storage.local` reads its file at every `get` and, at every write, takes
//! the namespace's lock, reads the file, changes only the keys named and
//! writes it back (pretty, readable by the user only): sessions writing
//! other keys keep each other's. The files are read and written on a thread
//! of the session's own, in the order asked; the answer is a Promise
//! settled when the thread is done. Without a directory (`--clean`, no state
//! directory, unit tests unless they set one) `storage.local` is kept in
//! the server's memory as `storage.session` is.

use std::collections::HashMap;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::mpsc;

use serde_json::{Map, Value};
use temzdf_protocol::script::ScriptValue;

use super::files::{create_private_dir, write_private};
use super::{Outcome, Session, SessionEvent, notices};

/// The most a namespace holds: its text as written (pretty), in bytes.
pub(super) const LIMIT: usize = 10 * 1024 * 1024;

/// A namespace's keys and values.
pub(super) type Items = Map<String, Value>;

/// The keys `get` asks for (as browsers' `StorageArea.get` takes them).
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Keys {
    /// Everything (no keys, or null).
    All,
    /// These keys (one, or a list); those not there are left out.
    Some(Vec<String>),
    /// These keys, with the value given for each one not there.
    Defaults(Items),
}

/// What an action does to a namespace.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Op {
    Get(Keys),
    Set(Items),
    Remove(Vec<String>),
    Clear,
}

/// The session's storage.
#[derive(Default)]
pub(super) struct Storage {
    /// `storage.session`, by namespace.
    session: HashMap<String, Items>,
    /// `storage.local` without a directory, by namespace.
    memory: HashMap<String, Items>,
    /// The state directory (`temzdf_protocol::state_dir`; none in unit
    /// tests, which set their own).
    pub state: Option<PathBuf>,
    /// The session was started with `--clean`: `storage.local` in memory,
    /// the disk neither read nor written (as Neovim's `--clean` and ShaDa).
    pub clean: bool,
    /// The thread reading and writing `storage.local`'s files (once
    /// needed).
    worker: Option<mpsc::Sender<Job>>,
    /// The answers given (unit tests have no script host to settle
    /// Promises in).
    #[cfg(test)]
    pub resolved: Vec<(u64, Result<ScriptValue, String>)>,
}

impl Storage {
    pub(super) fn new(clean: bool, state: Option<PathBuf>) -> Self {
        Self { state, clean, ..Self::default() }
    }

    /// Where `storage.local`'s files are; none: it is kept in memory.
    fn dir(&self) -> Option<PathBuf> {
        if self.clean {
            return None;
        }
        self.state.as_ref().map(|d| d.join("storage"))
    }
}

/// A file operation for the worker thread.
struct Job {
    generation: u32,
    promise: u64,
    dir: PathBuf,
    namespace: String,
    op: Op,
}

/// What the worker thread did for a `storage.local` action
/// (`SessionEvent::Storage`).
pub struct StorageDone {
    /// The script host that asked (an older one's Promise is not settled).
    generation: u32,
    promise: u64,
    /// The answer (`get`: the items as JSON text), or why not.
    result: Result<Option<String>, String>,
    /// To be said: a broken file moved away.
    notice: Option<String>,
}

/// Whether `name` is a namespace's name: ASCII letters, digits, `-`, `_`
/// and `.`, at least one.
pub(super) fn check_namespace(name: &str) -> Result<(), String> {
    let ok = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.');
    if name.is_empty() || !name.chars().all(ok) {
        return Err(format!("namespace {name:?}: letters, digits, '-', '_' and '.' only"));
    }
    Ok(())
}

/// The keys of `get` from their JSON text (none or null: all).
fn parse_keys(json: Option<&str>) -> Result<Keys, String> {
    let Some(json) = json else { return Ok(Keys::All) };
    match serde_json::from_str::<Value>(json).map_err(|e| format!("keys: {e}"))? {
        Value::Null => Ok(Keys::All),
        Value::Object(defaults) => Ok(Keys::Defaults(defaults)),
        v => strings(v).map(Keys::Some),
    }
}

/// A key or a list of keys.
fn strings(v: Value) -> Result<Vec<String>, String> {
    match v {
        Value::String(k) => Ok(vec![k]),
        Value::Array(l) => l
            .into_iter()
            .map(|k| match k {
                Value::String(k) => Ok(k),
                k => Err(format!("keys: {k} is not a string")),
            })
            .collect(),
        v => Err(format!("keys: {v} is not a key or a list of keys")),
    }
}

/// What `get` gives from `items`.
fn get(items: &Items, keys: &Keys) -> Items {
    match keys {
        Keys::All => items.clone(),
        Keys::Some(keys) => keys.iter().filter_map(|k| Some((k.clone(), items.get(k)?.clone()))).collect(),
        Keys::Defaults(defaults) => {
            defaults.iter().map(|(k, d)| (k.clone(), items.get(k).unwrap_or(d).clone())).collect()
        }
    }
}

/// A namespace's text as written: pretty, two spaces.
fn text_of(items: &Items) -> String {
    let mut text = serde_json::to_string_pretty(items).expect("JSON values serialize");
    text.push('\n');
    text
}

/// `items` after the write `op`, with their text, or why not (more than
/// [`LIMIT`]).
fn write(items: &Items, op: &Op) -> Result<(Items, String), String> {
    let mut after = items.clone();
    match op {
        Op::Set(new) => after.extend(new.iter().map(|(k, v)| (k.clone(), v.clone()))),
        Op::Remove(keys) => {
            for k in keys {
                after.remove(k);
            }
        }
        Op::Clear => after.clear(),
        Op::Get(_) => unreachable!("a write"),
    }
    let text = text_of(&after);
    if text.len() > LIMIT {
        return Err(format!("{} bytes, more than a namespace holds ({LIMIT})", text.len()));
    }
    Ok((after, text))
}

/// Run `op` on a namespace kept in memory: `get`'s items as JSON text.
fn in_memory(items: &mut Items, op: &Op) -> Result<Option<String>, String> {
    match op {
        Op::Get(keys) => Ok(Some(Value::Object(get(items, keys)).to_string())),
        _ => {
            *items = write(items, op)?.0;
            Ok(None)
        }
    }
}

/// The file of namespace `namespace` in `dir`.
pub(super) fn file_of(dir: &Path, namespace: &str) -> PathBuf {
    dir.join(format!("{namespace}.json"))
}

/// `path` with `suffix` added to its name.
fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut p = path.as_os_str().to_owned();
    p.push(suffix);
    PathBuf::from(p)
}

/// Take the namespace's lock (`PATH.lock`, readable by the user only): the
/// data file itself is replaced by renaming, so it cannot hold one. Held
/// until the file is dropped.
fn lock(path: &Path) -> Result<File, String> {
    let lock = with_suffix(path, ".lock");
    let mut open = std::fs::OpenOptions::new();
    open.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
    let f = open.open(&lock).map_err(|e| format!("{}: {e}", lock.display()))?;
    f.lock().map_err(|e| format!("{}: {e}", lock.display()))?;
    Ok(f)
}

/// Read a namespace's file (under its lock): none is empty; one that is not
/// a JSON object is moved to `PATH.broken` (`.broken.1`, ... when taken),
/// and what to say about it comes with the empty items.
fn read(path: &Path) -> Result<(Items, Option<String>), String> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Items::new(), None)),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    if let Ok(Value::Object(items)) = serde_json::from_slice(&bytes) {
        return Ok((items, None));
    }
    let broken = (0..)
        .map(|n| with_suffix(path, &if n == 0 { ".broken".to_owned() } else { format!(".broken.{n}") }))
        .find(|p| !p.exists())
        .expect("a free name");
    std::fs::rename(path, &broken).map_err(|e| format!("{}: {e}", path.display()))?;
    let notice = format!("storage: {} was not a JSON object; moved to {}", path.display(), broken.display());
    Ok((Items::new(), Some(notice)))
}

/// Run `op` on namespace `namespace`'s file in `dir`: `get`'s items as JSON
/// text, or why not; and what to say (a broken file moved away). A `get`
/// without a file makes nothing.
pub(super) fn on_disk(dir: &Path, namespace: &str, op: &Op) -> (Result<Option<String>, String>, Option<String>) {
    let path = file_of(dir, namespace);
    let mut notice = None;
    let result = (|| {
        if let Op::Get(keys) = op {
            if !path.exists() {
                return Ok(Some(Value::Object(get(&Items::new(), keys)).to_string()));
            }
            let _lock = lock(&path)?;
            let items;
            (items, notice) = read(&path)?;
            return Ok(Some(Value::Object(get(&items, keys)).to_string()));
        }
        create_private_dir(dir)?;
        let _lock = lock(&path)?;
        let items;
        (items, notice) = read(&path)?;
        let (_, text) = write(&items, op)?;
        write_private(&path, text.as_bytes())?;
        Ok(None)
    })();
    (result, notice)
}

impl Session {
    /// The actions `storage.*`.
    pub(super) fn storage_command(
        &mut self,
        name: &str,
        args: &[ScriptValue],
    ) -> Option<Result<(ScriptValue, Outcome), String>> {
        let what = name.strip_prefix("storage.")?;
        Some(self.storage_action(what, args).map_err(|e| format!("{name}: {e}")))
    }

    fn storage_action(&mut self, what: &str, args: &[ScriptValue]) -> Result<(ScriptValue, Outcome), String> {
        let o = args
            .first()
            .filter(|o| matches!(o, ScriptValue::Map(_)))
            .ok_or("which area and namespace ({ area, namespace })?")?;
        let text = |k: &str| match o.get(k) {
            None | Some(ScriptValue::Null) => Ok(None),
            Some(ScriptValue::Str(s)) => Ok(Some(s.as_str())),
            Some(v) => Err(format!("{k} is a string, not {v:?}")),
        };
        let local = match text("area")? {
            Some("local") => true,
            Some("session") => false,
            other => return Err(format!("area {other:?} is not \"local\" or \"session\"")),
        };
        let namespace = text("namespace")?.ok_or("which namespace?")?.to_owned();
        check_namespace(&namespace)?;
        let op = match what {
            "get" => Op::Get(parse_keys(text("keys")?)?),
            "set" => {
                let json = text("items")?.ok_or("which items (as JSON)?")?;
                match serde_json::from_str(json).map_err(|e| format!("items: {e}"))? {
                    Value::Object(items) => Op::Set(items),
                    v => return Err(format!("items: {v} is not an object")),
                }
            }
            "remove" => {
                let json = text("keys")?.ok_or("which keys (as JSON)?")?;
                Op::Remove(strings(serde_json::from_str(json).map_err(|e| format!("keys: {e}"))?)?)
            }
            "clear" => Op::Clear,
            _ => return Err(super::commands::NO_ACTION.to_owned()),
        };
        let answer = |r: Option<String>| r.map_or(ScriptValue::Null, ScriptValue::Str);
        let dir = if local { self.storage.dir() } else { None };
        let Some(dir) = dir else {
            let areas = if local { &mut self.storage.memory } else { &mut self.storage.session };
            let items = areas.entry(namespace).or_default();
            return in_memory(items, &op).map(|r| (answer(r), Outcome::None));
        };
        let promise = self.script.new_promise();
        let job = Job { generation: self.script.generation, promise, dir, namespace, op };
        if let Err(mpsc::SendError(job)) = self.storage_worker().send(job) {
            // The thread is gone (it panicked): another one.
            self.storage.worker = None;
            self.storage_worker().send(job).map_err(|_| "cannot start the storage thread")?;
        }
        Ok((ScriptValue::map([("$promise", ScriptValue::Num(promise as f64))]), Outcome::None))
    }

    /// The thread reading and writing `storage.local`'s files, started
    /// once needed; it ends with the session.
    fn storage_worker(&mut self) -> &mpsc::Sender<Job> {
        let events = self.events.clone();
        self.storage.worker.get_or_insert_with(|| {
            let (tx, rx) = mpsc::channel::<Job>();
            let spawned = std::thread::Builder::new().name("temzdf-storage".into()).spawn(move || {
                for job in rx {
                    let (result, notice) = on_disk(&job.dir, &job.namespace, &job.op);
                    let done = StorageDone { generation: job.generation, promise: job.promise, result, notice };
                    if !events(SessionEvent::Storage(done)) {
                        break;
                    }
                }
            });
            if let Err(e) = spawned {
                eprintln!("temzdf: cannot start the storage thread: {e}");
            }
            tx
        })
    }

    /// The worker thread did a `storage.local` action: its Promise settled
    /// (if the host that asked still runs), a broken file said.
    pub(super) fn storage_done(&mut self, done: StorageDone) -> Outcome {
        let mut out = Outcome::None;
        if let Some(n) = &done.notice {
            self.notify(notices::Kind::Error, n);
            out = Outcome::Redraw;
        }
        if done.generation == self.script.generation {
            let result = done.result.map(|r| r.map_or(ScriptValue::Null, ScriptValue::Str));
            #[cfg(test)]
            self.storage.resolved.push((done.promise, result.clone()));
            self.resolve_promise(done.promise, result);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::GEOMETRY;
    use crate::session::{EventSink, Settings};
    use std::time::{Duration, Instant};
    use temzdf_scene::Hints;
    use temzdf_scene::sink::channel_sink;

    /// A fresh directory for one test (removed when dropped).
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("temzdf-storage-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn items(json: &str) -> Items {
        match serde_json::from_str(json).unwrap() {
            Value::Object(m) => m,
            v => panic!("{v}"),
        }
    }

    fn ok(r: (Result<Option<String>, String>, Option<String>)) -> Option<String> {
        assert_eq!(r.1, None, "nothing said");
        r.0.unwrap()
    }

    fn get_json(dir: &Path, ns: &str, keys: Keys) -> Value {
        serde_json::from_str(&ok(on_disk(dir, ns, &Op::Get(keys))).unwrap()).unwrap()
    }

    #[test]
    fn namespaces_are_letters_digits_and_three_signs() {
        for good in ["builtin-history", "a.b_c-9", "X"] {
            assert_eq!(check_namespace(good), Ok(()), "{good}");
        }
        for bad in ["", "a/b", "../x", "a b", "名前", "a\\b", "a:b"] {
            assert!(check_namespace(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn keys_in_the_four_shapes() {
        assert_eq!(parse_keys(None), Ok(Keys::All));
        assert_eq!(parse_keys(Some("null")), Ok(Keys::All));
        assert_eq!(parse_keys(Some(r#""a""#)), Ok(Keys::Some(vec!["a".into()])));
        assert_eq!(parse_keys(Some(r#"["a","b"]"#)), Ok(Keys::Some(vec!["a".into(), "b".into()])));
        assert_eq!(parse_keys(Some(r#"{"a":1}"#)), Ok(Keys::Defaults(items(r#"{"a":1}"#))));
        assert!(parse_keys(Some("3")).is_err());
        assert!(parse_keys(Some(r#"["a",1]"#)).is_err());
    }

    #[test]
    #[cfg_attr(miri, ignore = "the file system")]
    fn local_set_get_remove_clear() {
        let dir = TempDir::new("ops");
        let d = &dir.0.join("storage");
        assert_eq!(get_json(d, "n", Keys::All), serde_json::json!({}));
        let defaults = Keys::Defaults(items(r#"{"a":0}"#));
        assert_eq!(get_json(d, "n", defaults), serde_json::json!({"a":0}), "defaults without a file");
        assert!(!d.exists(), "a get makes nothing");
        ok(on_disk(d, "n", &Op::Set(items(r#"{"a":1,"b":[1,null],"c":{"x":"y"}}"#))));
        assert_eq!(get_json(d, "n", Keys::All), serde_json::json!({"a":1,"b":[1,null],"c":{"x":"y"}}));
        assert_eq!(get_json(d, "n", Keys::Some(vec!["a".into(), "none".into()])), serde_json::json!({"a":1}));
        assert_eq!(
            get_json(d, "n", Keys::Defaults(items(r#"{"a":0,"z":"default"}"#))),
            serde_json::json!({"a":1,"z":"default"})
        );
        ok(on_disk(d, "n", &Op::Set(items(r#"{"a":2}"#))));
        assert_eq!(get_json(d, "n", Keys::Some(vec!["a".into()])), serde_json::json!({"a":2}), "replaced");
        ok(on_disk(d, "n", &Op::Remove(vec!["a".into(), "b".into()])));
        assert_eq!(get_json(d, "n", Keys::All), serde_json::json!({"c":{"x":"y"}}));
        ok(on_disk(d, "other", &Op::Set(items(r#"{"k":true}"#))));
        ok(on_disk(d, "n", &Op::Clear));
        assert_eq!(get_json(d, "n", Keys::All), serde_json::json!({}));
        assert_eq!(get_json(d, "other", Keys::All), serde_json::json!({"k":true}), "only its namespace");
    }

    #[test]
    #[cfg_attr(miri, ignore = "the file system")]
    fn files_are_pretty_and_the_users_alone() {
        let dir = TempDir::new("files");
        let d = &dir.0.join("storage");
        ok(on_disk(d, "n", &Op::Set(items(r#"{"a":[1,2]}"#))));
        let text = std::fs::read_to_string(file_of(d, "n")).unwrap();
        assert_eq!(text, "{\n  \"a\": [\n    1,\n    2\n  ]\n}\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(d), 0o700, "the directory");
            assert_eq!(mode(&file_of(d, "n")), 0o600, "the file");
            assert_eq!(mode(&with_suffix(&file_of(d, "n"), ".lock")), 0o600, "the lock");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "the file system, threads")]
    fn writers_change_only_their_keys() {
        // Two sessions on one file: each reads it at its write, so neither
        // loses the other's key (the second does not write what it had).
        let dir = TempDir::new("merge");
        let d = &dir.0.join("storage");
        let mut a = test_session(&dir.0);
        let mut b = test_session(&dir.0);
        let set = |(s, rx): &mut (Session, mpsc::Receiver<SessionEvent>), json: &str| {
            let o = local("n", &[("items", json)]);
            let r = s.run_command("storage.set", &[o], Instant::now()).unwrap().0;
            assert!(r.get("$promise").is_some(), "{r:?}");
            assert_eq!(answer(s, rx), Ok(ScriptValue::Null));
        };
        set(&mut a, r#"{"a":1}"#);
        set(&mut b, r#"{"b":2}"#);
        set(&mut a, r#"{"a":3}"#);
        assert_eq!(get_json(d, "n", Keys::All), serde_json::json!({"a":3,"b":2}));
        let (s, rx) = &mut b;
        let o = local("n", &[("keys", r#"["a"]"#)]);
        s.run_command("storage.get", &[o], Instant::now()).unwrap();
        assert_eq!(answer(s, rx), Ok(ScriptValue::Str(r#"{"a":3}"#.into())), "a get reads the file");
    }

    #[test]
    #[cfg_attr(miri, ignore = "the file system")]
    fn clean_keeps_local_in_memory() {
        let dir = TempDir::new("clean");
        let (mut s, _rx) = test_session(&dir.0);
        s.storage.clean = true;
        let o = local("n", &[("items", r#"{"a":1}"#)]);
        assert_eq!(s.run_command("storage.set", &[o], Instant::now()).unwrap().0, ScriptValue::Null, "at once");
        let got = s.run_command("storage.get", &[local("n", &[])], Instant::now()).unwrap().0;
        assert_eq!(got, ScriptValue::Str(r#"{"a":1}"#.into()));
        assert!(!dir.0.join("storage").exists(), "nothing on disk");
        let got = s.run_command("storage.get", &[area("session", "n", &[])], Instant::now()).unwrap().0;
        assert_eq!(got, ScriptValue::Str("{}".into()), "apart from the session's area");
    }

    #[test]
    fn arguments_are_checked() {
        let (mut s, _rx) = test_session(Path::new("/nonexistent"));
        let mut run = |name: &str, o: ScriptValue| s.run_command(name, &[o], Instant::now());
        assert!(run("storage.get", area("disk", "n", &[])).unwrap_err().contains("area"));
        assert!(run("storage.get", area("session", "a/b", &[])).unwrap_err().contains("namespace"));
        assert!(run("storage.set", area("session", "n", &[("items", "[1]")])).unwrap_err().contains("object"));
        assert!(run("storage.set", area("session", "n", &[])).unwrap_err().contains("items"));
        assert!(run("storage.remove", area("session", "n", &[("keys", "{}")])).is_err());
    }

    /// `{ area, namespace, ...fields }`.
    fn area(area: &str, namespace: &str, fields: &[(&str, &str)]) -> ScriptValue {
        let mut o = vec![("area", area), ("namespace", namespace)];
        o.extend_from_slice(fields);
        ScriptValue::map(o.into_iter().map(|(k, v)| (k, ScriptValue::Str(v.into()))))
    }

    fn local(namespace: &str, fields: &[(&str, &str)]) -> ScriptValue {
        area("local", namespace, fields)
    }

    /// A session without a script host whose state directory is `state`.
    fn test_session(state: &Path) -> (Session, mpsc::Receiver<SessionEvent>) {
        let (tx, rx) = mpsc::channel();
        let sink: EventSink = channel_sink(tx, |e| e);
        let settings = Settings { serve_forward: false, script: None };
        let mut s = Session::new("storage".into(), GEOMETRY, Hints::default(), settings, sink);
        s.storage.state = Some(state.to_owned());
        (s, rx)
    }

    /// The worker's next answer, handled by the session.
    fn answer(s: &mut Session, rx: &mpsc::Receiver<SessionEvent>) -> Result<ScriptValue, String> {
        let before = s.storage.resolved.len();
        while s.storage.resolved.len() == before {
            let ev = rx.recv_timeout(Duration::from_secs(20)).expect("an answer");
            s.handle(ev, Instant::now());
        }
        s.storage.resolved.last().unwrap().1.clone()
    }

    #[test]
    #[cfg_attr(miri, ignore = "the file system")]
    fn more_than_the_limit_is_refused_and_nothing_written() {
        let dir = TempDir::new("limit");
        let d = &dir.0.join("storage");
        ok(on_disk(d, "n", &Op::Set(items(r#"{"a":1}"#))));
        let before = std::fs::read(file_of(d, "n")).unwrap();
        let big = Items::from_iter([("big".to_owned(), Value::String("x".repeat(LIMIT)))]);
        let (r, _) = on_disk(d, "n", &Op::Set(big.clone()));
        assert!(r.unwrap_err().contains("more than a namespace holds"));
        assert_eq!(std::fs::read(file_of(d, "n")).unwrap(), before, "unchanged");
        let mut mem = Items::new();
        assert!(in_memory(&mut mem, &Op::Set(big)).is_err(), "the session's area too");
        assert!(mem.is_empty());
    }

    #[test]
    #[cfg_attr(miri, ignore = "the file system")]
    fn a_broken_file_is_moved_away_and_storage_starts_empty() {
        let dir = TempDir::new("broken");
        let d = &dir.0.join("storage");
        std::fs::create_dir_all(d).unwrap();
        let path = file_of(d, "n");
        std::fs::write(&path, "{ not json").unwrap();
        let (r, notice) = on_disk(d, "n", &Op::Get(Keys::All));
        assert_eq!(r, Ok(Some("{}".into())));
        let broken = with_suffix(&path, ".broken");
        assert!(notice.unwrap().contains(&broken.display().to_string()));
        assert_eq!(std::fs::read_to_string(&broken).unwrap(), "{ not json");
        assert!(!path.exists());
        // Broken again (not an object this time): the next free name; a
        // write goes on from empty.
        std::fs::write(&path, "[1]").unwrap();
        let (r, notice) = on_disk(d, "n", &Op::Set(items(r#"{"a":1}"#)));
        assert_eq!(r, Ok(None));
        assert!(notice.unwrap().contains(".broken.1"));
        assert_eq!(std::fs::read_to_string(with_suffix(&path, ".broken.1")).unwrap(), "[1]");
        assert_eq!(get_json(d, "n", Keys::All), serde_json::json!({"a":1}));
    }
}
