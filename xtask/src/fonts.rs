//! The fonts temzdf-gui embeds: the list (`crates/temzdf-gui/fonts.toml`),
//! fetching them, checking them, and moving them to newer releases.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail};
use read_fonts::types::{NameId, Tag};
use read_fonts::{FontRef, TableProvider};
use serde::Deserialize;
use sha2::{Digest, Sha256};

/// The largest font we accept (Noto Color Emoji is about 11 MB).
const MAX_BYTES: u64 = 64 << 20;

#[derive(Debug, Deserialize)]
struct Manifest {
    font: Vec<Font>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Font {
    pub file: String,
    pub repo: String,
    pub tag: String,
    url: String,
    pub sha256: String,
    /// The family name the font's name table gives.
    pub family: String,
    /// The color glyph tables it has, for a color font.
    pub color: Option<Color>,
}

/// How a color font holds its glyphs (`color` in the list).
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Color {
    /// Bitmaps: the CBDT and CBLC tables.
    Cbdt,
    /// Layers: the COLR table.
    Colr,
}

impl Color {
    /// The value in the list.
    fn name(self) -> &'static str {
        match self {
            Color::Cbdt => "cbdt",
            Color::Colr => "colr",
        }
    }

    fn tables(self) -> &'static [&'static [u8; 4]] {
        match self {
            Color::Cbdt => &[b"CBDT", b"CBLC"],
            Color::Colr => &[b"COLR"],
        }
    }
}

impl Font {
    /// The URL of the font at release `tag`.
    fn url_at(&self, tag: &str) -> String {
        self.url.replace("{tag}", tag)
    }
}

/// Whether `bytes` are the font the list describes: an OpenType font (not
/// a Git LFS pointer, a page of text, WOFF or a collection) whose family
/// name (name ID 1, else 16) is `family`, with the tables `color` asks for.
/// A raw URL answers 200 with any of those, so its sha256 alone says
/// nothing until the list holds it.
pub fn verify(font: &Font, bytes: &[u8]) -> Result<()> {
    let file = &font.file;
    if let Some(what) = not_a_font(bytes) {
        bail!("{file}: {what}, not a font");
    }
    let f = FontRef::new(bytes).map_err(|e| anyhow!("{file}: not a font ({e}, {} bytes)", bytes.len()))?;
    let name = f.name().map_err(|e| anyhow!("{file}: no name table ({e})"))?;
    let names = |id: NameId| -> Vec<String> {
        let mut v: Vec<String> = name
            .name_record()
            .iter()
            .filter(|r| r.name_id() == id)
            .filter_map(|r| Some(r.string(name.string_data()).ok()?.to_string()))
            .collect();
        v.dedup();
        v
    };
    let mut family = names(NameId::FAMILY_NAME);
    if family.is_empty() {
        family = names(NameId::TYPOGRAPHIC_FAMILY_NAME);
    }
    if !family.contains(&font.family) {
        bail!("{file}: family {family:?}, expected {:?}", font.family);
    }
    if let Some(color) = font.color {
        for &t in color.tables() {
            if f.table_data(Tag::new(t)).is_none() {
                let t = String::from_utf8_lossy(t);
                bail!("{file}: no {t} table, which color = {:?} expects", color.name());
            }
        }
    }
    Ok(())
}

/// What `bytes` are when they are plainly no font file.
fn not_a_font(bytes: &[u8]) -> Option<String> {
    if bytes.starts_with(b"version https://git-lfs.github.com/spec/") {
        return Some(format!("a Git LFS pointer ({} bytes)", bytes.len()));
    }
    let magic: [(&[u8], &str); 3] =
        [(b"wOFF", "a WOFF file"), (b"wOF2", "a WOFF2 file"), (b"ttcf", "a font collection (TTC)")];
    if let Some((_, what)) = magic.iter().find(|(m, _)| bytes.starts_with(m)) {
        return Some((*what).to_owned());
    }
    // A font's header always holds zero bytes, a page of text none.
    if bytes.len() < 64 << 10
        && !bytes.contains(&0)
        && let Ok(text) = std::str::from_utf8(bytes)
    {
        let start: String = text.chars().take(60).collect();
        return Some(format!("text ({} bytes: {start:?})", bytes.len()));
    }
    None
}

fn read(manifest: &Path) -> Result<(String, Vec<Font>)> {
    let text = fs::read_to_string(manifest).with_context(|| format!("reading {}", manifest.display()))?;
    let fonts = parse(&text).with_context(|| format!("parsing {}", manifest.display()))?;
    Ok((text, fonts))
}

fn parse(text: &str) -> Result<Vec<Font>> {
    Ok(toml::from_str::<Manifest>(text)?.font)
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect()
}

/// Downloads a URL, with an `Accept` header if given: `get`, or a stand-in
/// in the tests.
type Fetch<'a> = dyn FnMut(&str, Option<&str>) -> Result<Vec<u8>> + 'a;

fn get(url: &str, accept: Option<&str>) -> Result<Vec<u8>> {
    let mut req = ureq::get(url);
    if let Some(a) = accept {
        req = req.header("Accept", a);
    }
    if url.starts_with("https://api.github.com/")
        && let Ok(token) = std::env::var("GITHUB_TOKEN")
    {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }
    let mut resp = req.call().with_context(|| format!("fetching {url}"))?;
    resp.body_mut().with_config().limit(MAX_BYTES).read_to_vec().with_context(|| format!("reading {url}"))
}

/// Write `bytes` to `dir/file` through a temporary file, so a reader never
/// sees half a font.
fn put(dir: &Path, file: &str, bytes: &[u8]) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(".{file}.part"));
    fs::write(&tmp, bytes).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, dir.join(file)).with_context(|| format!("writing {}", dir.join(file).display()))
}

/// `cargo xtask fetch-fonts`.
pub fn fetch(manifest: &Path, dir: &Path) -> Result<()> {
    let (_, fonts) = read(manifest)?;
    for f in &fonts {
        let path = dir.join(&f.file);
        if fs::read(&path).is_ok_and(|b| sha256_hex(&b) == f.sha256) {
            println!("kept    {}", path.display());
            continue;
        }
        let url = f.url_at(&f.tag);
        let bytes = get(&url, None)?;
        let got = sha256_hex(&bytes);
        if got != f.sha256 {
            bail!("{}: sha256 {got} from {url}, expected {} ({})", f.file, f.sha256, manifest.display());
        }
        verify(f, &bytes).with_context(|| format!("from {url}"))?;
        put(dir, &f.file, &bytes)?;
        println!("fetched {}", path.display());
    }
    println!("cargo build -p temzdf-gui embeds them (without TEMZDF_BUNDLED_FONTS set)");
    Ok(())
}

/// `cargo xtask update-fonts`.
pub fn update(manifest: &Path, dir: &Path, tags: &[(String, String)], check: bool) -> Result<()> {
    update_with(manifest, dir, tags, check, &mut get)
}

/// A font to move: its index in the list, the new tag, sha256 and bytes.
type Change = (usize, String, String, Vec<u8>);

/// `update` with `fetch` for the network. Each repository moves on its own:
/// all its fonts downloaded and verified, or none of them moves (so that
/// one repository's fonts keep one tag). A failing repository (no latest
/// release, a download, `verify`) is shown and skipped; the others are
/// written, then the failures make the error.
fn update_with(manifest: &Path, dir: &Path, tags: &[(String, String)], check: bool, fetch: &mut Fetch) -> Result<()> {
    let (text, fonts) = read(manifest)?;
    if let Some((r, _)) = tags.iter().find(|(r, _)| !fonts.iter().any(|f| f.repo == *r)) {
        bail!("{r} is not a repository in {}", manifest.display());
    }
    let mut repos: Vec<&str> = Vec::new();
    for f in &fonts {
        if !repos.contains(&f.repo.as_str()) {
            repos.push(&f.repo);
        }
    }
    let mut failures = Vec::new();
    let mut changes: Vec<Change> = Vec::new();
    for repo in repos {
        let tag = match tags.iter().find(|(r, _)| r == repo) {
            Some((_, t)) => t.clone(),
            None => match latest_tag(repo, fetch) {
                Ok(t) => t,
                Err(e) => {
                    println!("{repo}: failed: {e:#}");
                    failures.push(format!("{repo}: {e:#}"));
                    continue;
                }
            },
        };
        let mut shown: Vec<&str> = Vec::new();
        for f in fonts.iter().filter(|f| f.repo == repo) {
            if !shown.contains(&f.tag.as_str()) {
                shown.push(&f.tag);
                let note = if tag == f.tag { "up to date" } else { "update" };
                println!("{repo}: {} -> {tag} ({note})", f.tag);
            }
        }
        if check {
            continue;
        }
        match download(&fonts, repo, &tag, fetch) {
            Ok(c) => changes.extend(c),
            Err(e) => {
                println!("{repo}: failed: {e:#}");
                failures.push(format!("{repo}: {e:#}"));
            }
        }
    }
    if !check && changes.is_empty() && failures.is_empty() {
        println!("nothing to change");
    }
    if !changes.is_empty() {
        let edits: Vec<_> = changes.iter().map(|(i, t, h, _)| (*i, t.as_str(), h.as_str())).collect();
        let out = set_versions(&text, &edits)?;
        fs::write(manifest, out).with_context(|| format!("writing {}", manifest.display()))?;
        for (i, _, _, bytes) in &changes {
            put(dir, &fonts[*i].file, bytes)?;
        }
        for (i, tag, _, _) in &changes {
            println!("updated {} to {tag}", fonts[*i].file);
        }
        println!("check `git diff {}`, run the tests, then commit", manifest.display());
    }
    if !failures.is_empty() {
        bail!("not updated:\n  {}", failures.join("\n  "));
    }
    Ok(())
}

/// The fonts of `repo` not at `tag` yet, downloaded at `tag` and verified;
/// an error if any of them fails.
fn download(fonts: &[Font], repo: &str, tag: &str, fetch: &mut Fetch) -> Result<Vec<Change>> {
    let mut changes = Vec::new();
    for (i, f) in fonts.iter().enumerate() {
        if f.repo != repo || f.tag == tag {
            continue;
        }
        let url = f.url_at(tag);
        let bytes = fetch(&url, None).with_context(|| format!("{} at {tag}", f.file))?;
        verify(f, &bytes).with_context(|| format!("from {url}"))?;
        changes.push((i, tag.to_owned(), sha256_hex(&bytes), bytes));
    }
    Ok(changes)
}

fn latest_tag(repo: &str, fetch: &mut Fetch) -> Result<String> {
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let body = fetch(&url, Some("application/vnd.github+json"))?;
    let v: serde_json::Value = serde_json::from_slice(&body).with_context(|| format!("parsing {url}"))?;
    v["tag_name"].as_str().map(str::to_owned).with_context(|| format!("no tag_name in {url}"))
}

/// The list with font `i`'s `tag` and `sha256` replaced, for each `(i, tag,
/// sha256)`; comments and everything else stay as they are.
fn set_versions(text: &str, edits: &[(usize, &str, &str)]) -> Result<String> {
    let mut doc: toml_edit::DocumentMut = text.parse()?;
    let fonts = doc["font"].as_array_of_tables_mut().context("no [[font]] tables")?;
    for &(i, tag, sha256) in edits {
        let t = fonts.get_mut(i).with_context(|| format!("no font {i}"))?;
        t["tag"] = toml_edit::value(tag);
        t["sha256"] = toml_edit::value(sha256);
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIST: &str = include_str!("../../crates/temzdf-gui/fonts.toml");

    #[test]
    fn the_list_is_well_formed() {
        let fonts = parse(LIST).unwrap();
        assert_eq!(fonts.len(), 6);
        for (i, f) in fonts.iter().enumerate() {
            assert!(fonts[..i].iter().all(|g| g.file != f.file), "{} twice", f.file);
            assert!(f.sha256.len() == 64 && f.sha256.bytes().all(|b| b.is_ascii_hexdigit()), "{f:?}");
            assert!(f.url.contains("{tag}") && f.url.ends_with(&f.file), "{f:?}");
        }
    }

    #[test]
    fn a_url_takes_the_tag() {
        let f = &parse(LIST).unwrap()[0];
        assert_eq!(
            f.url_at("v9"),
            "https://raw.githubusercontent.com/JetBrains/JetBrainsMono/v9/fonts/ttf/JetBrainsMono-Regular.ttf"
        );
    }

    #[test]
    fn sha256_is_lowercase_hex() {
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn updating_changes_tag_and_sha256_only() {
        let hash = "0".repeat(64);
        let out = set_versions(LIST, &[(4, "v3.0", &hash)]).unwrap();
        let (old, new) = (parse(LIST).unwrap(), parse(&out).unwrap());
        assert_eq!((new[4].tag.as_str(), new[4].sha256.as_str()), ("v3.0", hash.as_str()));
        assert_eq!(new[4].url, old[4].url);
        for i in [0, 1, 2, 3, 5] {
            assert_eq!((&new[i].tag, &new[i].sha256), (&old[i].tag, &old[i].sha256));
        }
        assert!(out.starts_with("# The fonts temzdf-gui embeds"), "comments stay");
        assert_eq!(out.lines().count(), LIST.lines().count());
    }

    /// A font file made by hand: a name table giving `family` (name ID 1)
    /// and an empty table for each of `tables`.
    fn sfnt(family: &str, tables: &[&[u8; 4]]) -> Vec<u8> {
        let be = |v: &mut Vec<u8>, xs: &[u16]| xs.iter().for_each(|x| v.extend(x.to_be_bytes()));
        let string: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
        let mut name = Vec::new();
        // Format 0, one record, strings after it; Windows, Unicode BMP,
        // en-US, name ID 1, its length, at 0.
        be(&mut name, &[0, 1, 18, 3, 1, 0x409, 1, string.len() as u16, 0]);
        name.extend(string);
        let mut all: Vec<([u8; 4], Vec<u8>)> = tables.iter().map(|t| (**t, vec![0; 4])).collect();
        all.push((*b"name", name));
        all.sort();
        let mut out = Vec::new();
        be(&mut out, &[1, 0, all.len() as u16, 0, 0, 0]);
        let mut offset = 12 + 16 * all.len();
        for (tag, data) in &all {
            out.extend(tag);
            out.extend(0u32.to_be_bytes());
            out.extend((offset as u32).to_be_bytes());
            out.extend((data.len() as u32).to_be_bytes());
            offset += data.len().next_multiple_of(4);
        }
        for (_, data) in &all {
            out.extend(data);
            out.resize(out.len().next_multiple_of(4), 0);
        }
        out
    }

    fn font(family: &str, color: Option<Color>) -> Font {
        Font {
            file: "F.ttf".into(),
            repo: "r/r".into(),
            tag: "v1".into(),
            url: "https://example.invalid/{tag}/F.ttf".into(),
            sha256: "0".repeat(64),
            family: family.into(),
            color,
        }
    }

    fn rejected(f: &Font, bytes: &[u8]) -> String {
        format!("{:#}", verify(f, bytes).unwrap_err())
    }

    #[test]
    fn verify_takes_the_font_the_list_describes() {
        verify(&font("Some Sans", None), &sfnt("Some Sans", &[])).unwrap();
        verify(&font("Some Emoji", Some(Color::Cbdt)), &sfnt("Some Emoji", &[b"CBDT", b"CBLC"])).unwrap();
        verify(&font("Some Emoji", Some(Color::Colr)), &sfnt("Some Emoji", &[b"COLR", b"CPAL"])).unwrap();
    }

    #[test]
    fn verify_rejects_another_family() {
        let e = rejected(&font("Some Sans", None), &sfnt("Other Sans", &[]));
        assert!(e.contains(r#"family ["Other Sans"], expected "Some Sans""#), "{e}");
    }

    #[test]
    fn verify_rejects_a_color_font_without_its_tables() {
        let e = rejected(&font("Some Emoji", Some(Color::Cbdt)), &sfnt("Some Emoji", &[b"CBDT"]));
        assert!(e.contains("no CBLC table"), "{e}");
        let e = rejected(&font("Some Emoji", Some(Color::Colr)), &sfnt("Some Emoji", &[b"CBDT", b"CBLC"]));
        assert!(e.contains("no COLR table"), "{e}");
    }

    #[test]
    fn verify_rejects_what_is_no_font() {
        let f = font("Some Sans", None);
        let lfs = "version https://git-lfs.github.com/spec/v1\noid sha256:0123\nsize 11\n";
        assert!(rejected(&f, lfs.as_bytes()).contains("a Git LFS pointer"));
        assert!(rejected(&f, b"404: Not Found").contains(r#"text (14 bytes: "404: Not Found")"#));
        assert!(rejected(&f, b"wOF2\0\x01\0\0").contains("a WOFF2 file"));
        assert!(rejected(&f, b"\0\x01\0\0\xff\xff\xff").contains("not a font"));
        let mut cut = sfnt("Some Sans", &[]);
        cut.truncate(30);
        let e = rejected(&f, &cut);
        assert!(e.contains("not a font") || e.contains("no name table"), "{e}");
    }

    #[test]
    fn the_list_rejects_an_unknown_color() {
        let list = LIST.replace(r#"color = "cbdt""#, r#"color = "sbix""#);
        assert!(parse(&list).is_err());
    }

    /// The font files at hand (the dev shell's `TEMZDF_BUNDLED_FONTS`, else
    /// target/fonts/) pass `verify`. Their sha256 is not checked: a dev
    /// shell started before the list moved still has the older files.
    #[test]
    fn the_fonts_at_hand_are_what_the_list_says() {
        let paths: Vec<std::path::PathBuf> = match std::env::var("TEMZDF_BUNDLED_FONTS") {
            Ok(v) if !v.is_empty() => v.split(':').filter(|p| !p.is_empty()).map(Into::into).collect(),
            _ => fs::read_dir(crate::target_dir().join("fonts"))
                .map(|d| d.filter_map(|e| Some(e.ok()?.path())).collect())
                .unwrap_or_default(),
        };
        let mut missing = Vec::new();
        for f in parse(LIST).unwrap() {
            // A Nix store path is named HASH-FILE.
            let named = |p: &&std::path::PathBuf| {
                p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n == f.file || n.ends_with(&format!("-{}", f.file)))
            };
            match paths.iter().find(named) {
                Some(p) => verify(&f, &fs::read(p).unwrap()).unwrap(),
                None => missing.push(f.file),
            }
        }
        if !missing.is_empty() {
            eprintln!("not checked (neither in TEMZDF_BUNDLED_FONTS nor in target/fonts/): {}", missing.join(", "));
        }
    }

    const TEST_LIST: &str = r#"
[[font]]
file = "A-Regular.ttf"
repo = "a/a"
tag = "v1"
url = "https://example.invalid/a/{tag}/A-Regular.ttf"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
family = "A"

[[font]]
file = "A-Bold.ttf"
repo = "a/a"
tag = "v1"
url = "https://example.invalid/a/{tag}/A-Bold.ttf"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
family = "A"

[[font]]
file = "B.ttf"
repo = "b/b"
tag = "v1"
url = "https://example.invalid/b/{tag}/B.ttf"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
family = "B"
color = "cbdt"

[[font]]
file = "C.ttf"
repo = "c/c"
tag = "v1"
url = "https://example.invalid/c/{tag}/C.ttf"
sha256 = "0000000000000000000000000000000000000000000000000000000000000000"
family = "C"
"#;

    /// Runs `update_with` on `TEST_LIST` in a new directory, `files` answering
    /// for the font URLs (`None`: 404) and every repository's latest release
    /// being v2 but c/c's, which fails; the list after it, the files put in
    /// the font directory and the error.
    fn update_test(name: &str, files: &[(&str, Option<Vec<u8>>)]) -> (Vec<Font>, Vec<String>, String) {
        let dir = std::env::temp_dir().join(format!("xtask-fonts-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let manifest = dir.join("fonts.toml");
        fs::write(&manifest, TEST_LIST).unwrap();
        let mut fetch = |url: &str, _: Option<&str>| -> Result<Vec<u8>> {
            if url == "https://api.github.com/repos/c/c/releases/latest" {
                bail!("fetching {url}: http status: 403");
            }
            if url.starts_with("https://api.github.com/repos/") {
                return Ok(br#"{"tag_name": "v2"}"#.to_vec());
            }
            match files.iter().find(|(u, _)| *u == url) {
                Some((_, Some(b))) => Ok(b.clone()),
                _ => bail!("fetching {url}: http status: 404"),
            }
        };
        let err = update_with(&manifest, &dir.join("fonts"), &[], false, &mut fetch).unwrap_err();
        let list = parse(&fs::read_to_string(&manifest).unwrap()).unwrap();
        let mut put: Vec<String> = fs::read_dir(dir.join("fonts"))
            .map(|d| d.filter_map(|e| e.ok()?.file_name().into_string().ok()).collect())
            .unwrap_or_default();
        put.sort();
        fs::remove_dir_all(&dir).unwrap();
        (list, put, format!("{err:#}"))
    }

    fn tags(list: &[Font]) -> Vec<&str> {
        list.iter().map(|f| f.tag.as_str()).collect()
    }

    #[test]
    fn a_font_failing_verify_stops_only_its_repository() {
        let a = sfnt("A", &[]);
        let (list, put, err) = update_test(
            "verify",
            &[
                ("https://example.invalid/a/v2/A-Regular.ttf", Some(a.clone())),
                ("https://example.invalid/a/v2/A-Bold.ttf", Some(a.clone())),
                // No CBLC.
                ("https://example.invalid/b/v2/B.ttf", Some(sfnt("B", &[b"CBDT"]))),
            ],
        );
        assert_eq!(tags(&list), ["v2", "v2", "v1", "v1"]);
        assert_eq!(list[0].sha256, sha256_hex(&a));
        assert_eq!(list[2].sha256, "0".repeat(64));
        assert_eq!(put, ["A-Bold.ttf", "A-Regular.ttf"]);
        assert!(err.contains("b/b: from https://example.invalid/b/v2/B.ttf: B.ttf: no CBLC table"), "{err}");
        assert!(err.contains("c/c: fetching https://api.github.com/repos/c/c/releases/latest"), "{err}");
    }

    #[test]
    fn a_repository_moves_only_when_all_its_fonts_do() {
        let b = sfnt("B", &[b"CBDT", b"CBLC"]);
        let (list, put, err) = update_test(
            "partial",
            &[
                ("https://example.invalid/a/v2/A-Regular.ttf", Some(sfnt("A", &[]))),
                ("https://example.invalid/a/v2/A-Bold.ttf", None),
                ("https://example.invalid/b/v2/B.ttf", Some(b.clone())),
            ],
        );
        assert_eq!(tags(&list), ["v1", "v1", "v2", "v1"]);
        assert_eq!(list[2].sha256, sha256_hex(&b));
        assert_eq!(put, ["B.ttf"]);
        assert!(err.contains("a/a: A-Bold.ttf at v2: fetching https://example.invalid/a/v2/A-Bold.ttf"), "{err}");
        assert!(!err.contains("b/b"), "{err}");
    }
}
