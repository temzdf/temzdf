//! Code blocks highlighted with syntect, as highlight groups (the scripts'
//! colour scheme gives them colours): Vim's standard names.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxSet};

fn syntaxes() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// Scope prefixes and the groups they show as, the most specific first.
const GROUPS: &[(&str, &str)] = &[
    ("comment", "Comment"),
    ("string", "String"),
    ("constant.numeric", "Number"),
    ("constant.character.escape", "Special"),
    ("constant", "Constant"),
    ("keyword.operator", "Operator"),
    ("keyword", "Keyword"),
    // Keywords some syntaxes scope as types (Rust's `fn`, `struct`).
    ("storage.type.function", "Keyword"),
    ("storage.type.struct", "Keyword"),
    ("storage.type.enum", "Keyword"),
    ("storage.type.impl", "Keyword"),
    ("storage.type.trait", "Keyword"),
    ("storage.type.module", "Keyword"),
    ("storage.type.type", "Keyword"),
    ("storage.type.class", "Keyword"),
    ("storage.type", "Type"),
    ("storage", "Keyword"),
    ("entity.name.function", "Function"),
    ("support.function", "Function"),
    ("entity.name.type", "Type"),
    ("entity.name.class", "Type"),
    ("entity.name.struct", "Type"),
    ("entity.name.enum", "Type"),
    ("support.type", "Type"),
    ("support.class", "Type"),
    ("entity.name.tag", "Keyword"),
    ("entity.other.attribute-name", "Type"),
    ("meta.preprocessor", "PreProc"),
    ("variable.language", "Constant"),
];

/// The group scope `s` shows as, if any: the first of [`GROUPS`] that is
/// its name or a prefix of it ending at a dot.
fn scope_group(s: &Scope) -> Option<&'static str> {
    let name = s.build_string();
    GROUPS.iter().find(|(prefix, _)| name == *prefix || name.starts_with(&format!("{prefix}."))).map(|(_, g)| *g)
}

/// The group of the innermost scope of `stack` that has one; each scope's
/// group looked up once in `known` (a block has few scopes, used by
/// every token).
fn group(stack: &ScopeStack, known: &mut HashMap<Scope, Option<&'static str>>) -> Option<&'static str> {
    stack.as_slice().iter().rev().find_map(|s| *known.entry(*s).or_insert_with(|| scope_group(s)))
}

/// `code` in `lang` (a fence's info word: a name or an extension) as lines
/// of pieces and their groups; plain lines when the language is unknown.
pub fn highlight(lang: &str, code: &str) -> Highlighted {
    let mut known = HashMap::new();
    highlight_with(lang, code, |stack| group(stack, &mut known))
}

/// [`highlight`] with `group` telling a scope stack's group.
fn highlight_with(lang: &str, code: &str, mut group: impl FnMut(&ScopeStack) -> Option<&'static str>) -> Highlighted {
    let plain = || code.split('\n').map(|l| vec![(l.to_owned(), None)]).collect();
    if lang.is_empty() {
        return plain();
    }
    let set = syntaxes();
    let Some(syntax) = set.find_syntax_by_token(lang) else { return plain() };
    let mut state = ParseState::new(syntax);
    let mut stack = ScopeStack::new();
    let mut out = Vec::new();
    for line in code.split('\n') {
        let with_nl = format!("{line}\n");
        let Ok(ops) = state.parse_line(&with_nl, set) else { return plain() };
        let mut pieces: Vec<(String, Option<&'static str>)> = Vec::new();
        let mut at = 0;
        let mut push = |text: &str, g: Option<&'static str>| {
            if text.is_empty() {
                return;
            }
            match pieces.last_mut() {
                Some((t, last)) if *last == g => t.push_str(text),
                _ => pieces.push((text.to_owned(), g)),
            }
        };
        for (i, op) in ops {
            let i = i.min(line.len());
            push(&line[at..i], group(&stack));
            at = at.max(i);
            if stack.apply(&op).is_err() {
                return plain();
            }
        }
        push(&line[at..], group(&stack));
        out.push(pieces);
    }
    out
}

/// A code block highlighted: its lines, as pieces and their groups.
pub type Highlighted = Vec<Vec<(String, Option<&'static str>)>>;

/// Code blocks highlighted, kept by a document for its renders: a block
/// is highlighted once, not once a width (it is not wrapped, so its
/// highlighting depends on its language and code only), and not again on
/// a reload when unchanged. Keyed by the language and the code themselves.
#[derive(Default)]
pub struct HighlightCache {
    /// Language, then code.
    map: HashMap<String, HashMap<String, Entry>>,
    /// Blocks highlighted so far.
    highlights: usize,
}

struct Entry {
    lines: Arc<Highlighted>,
    /// Used since [`HighlightCache::begin_sweep`].
    used: bool,
}

impl HighlightCache {
    /// `code` in `lang` highlighted: kept, or highlighted now.
    pub fn get(&mut self, lang: &str, code: &str) -> Arc<Highlighted> {
        let by_code = self.map.entry(lang.to_owned()).or_default();
        if let Some(e) = by_code.get_mut(code) {
            e.used = true;
            return Arc::clone(&e.lines);
        }
        self.highlights += 1;
        let lines = Arc::new(highlight(lang, code));
        by_code.insert(code.to_owned(), Entry { lines: Arc::clone(&lines), used: true });
        lines
    }

    /// How many blocks were highlighted so far (for tests).
    pub fn highlights(&self) -> usize {
        self.highlights
    }

    /// How many blocks it keeps.
    pub fn len(&self) -> usize {
        self.map.values().map(HashMap::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Start telling which blocks are still drawn: none is marked used.
    pub fn begin_sweep(&mut self) {
        for e in self.map.values_mut().flat_map(HashMap::values_mut) {
            e.used = false;
        }
    }

    /// Drop the blocks not used since [`Self::begin_sweep`]: after every
    /// render of a document read again was made, those it no longer has.
    pub fn end_sweep(&mut self) {
        for by_code in self.map.values_mut() {
            by_code.retain(|_, e| e.used);
        }
        self.map.retain(|_, by_code| !by_code.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "slow under Miri (loading the syntaxes)")]
    fn groups_looked_up_by_scope_are_those_of_the_scope_names() {
        // The groups as they were found before: every scope of the stack
        // by its name, at every token.
        let by_name = |stack: &ScopeStack| stack.as_slice().iter().rev().find_map(scope_group);
        let code = [
            (
                "rust",
                "use std::fmt;\n/// Doc.\n#[derive(Debug)]\npub struct S<'a> { x: &'a str, n: u32 }\nimpl S<'_> {\n    pub fn f(&self) -> Option<String> { let v = vec![1, 2.5e3]; Some(format!(\"{}\\n\", self.x)) } // c\n}\nenum E { A }\ntrait T {}\nmod m {}\ntype U = u8;\nconst C: char = '\\'';",
            ),
            (
                // syntect's syntaxes have no TypeScript: JavaScript.
                "js",
                "import { a } from \"./a\";\nexport class C extends B {\n  #x = 0x1f;\n  async f(y = null) { return this.g(`t ${y}`); } // c\n}\nfunction g(...r) { return typeof r === \"object\" && !undefined; }\nconst re = /a+b/g;\nlet n = new Map([[1, 'b']]);",
            ),
            (
                "python",
                "import os\n@decorator\nclass C(Base):\n    \"\"\"Doc.\"\"\"\n    def f(self, x: int = 3) -> str:\n        return f\"{x!r} {self}\" if x else None  # c\nlambda y: y ** 2\nprint(True, 1.5e-3, b'\\x00')",
            ),
            (
                "sh",
                "#!/bin/sh\nset -eu\nfor f in *.md; do\n  if [ -n \"$f\" ]; then echo \"${f%.md}\" | tr a-z A-Z > /dev/null 2>&1; fi\ndone\nf() { local x=$(( 1 + 2 )); return $x; } # c\ncase $1 in a) exit 0 ;; esac",
            ),
        ];
        for (lang, code) in code {
            let cached = highlight(lang, code);
            assert_eq!(cached, highlight_with(lang, code, by_name), "{lang}");
            let groups: std::collections::BTreeSet<_> = cached.iter().flatten().filter_map(|p| p.1).collect();
            assert!(groups.len() >= 4, "{lang}: {groups:?}");
        }
    }

    #[test]
    #[cfg_attr(miri, ignore = "slow under Miri (loading the syntaxes)")]
    fn rust_comes_out_as_groups() {
        let lines = highlight("rust", "fn main() { // hi\n    let s = \"x\";\n}");
        assert_eq!(lines.len(), 3);
        let groups: Vec<_> = lines[0].iter().map(|(t, g)| (t.as_str(), *g)).collect();
        assert!(groups.contains(&("fn", Some("Keyword"))), "{groups:?}");
        assert!(groups.contains(&("main", Some("Function"))), "{groups:?}");
        assert!(groups.iter().any(|(t, g)| t.contains("// hi") && *g == Some("Comment")), "{groups:?}");
        assert!(lines[1].iter().any(|(t, g)| t == "\"x\"" && *g == Some("String")), "{:?}", lines[1]);
        // The text is all there.
        let text: Vec<String> = lines.iter().map(|l| l.iter().map(|p| p.0.as_str()).collect()).collect();
        assert_eq!(text, ["fn main() { // hi", "    let s = \"x\";", "}"]);
    }

    #[test]
    fn unknown_languages_are_plain() {
        assert_eq!(highlight("no-such-language", "a\nb"), [vec![("a".to_owned(), None)], vec![("b".to_owned(), None)]]);
    }
}
