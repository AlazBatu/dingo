//! Repository map: walk a repo and extract symbol signatures using
//! tree-sitter AST parsing for Rust, Python, TypeScript/TSX/JS, and Go,
//! falling back to per-language regular expressions for other languages.

use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use ignore::WalkBuilder;
use regex::Regex;

/// Maximum size of a single source file we are willing to scan.
const MAX_FILE_BYTES: u64 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    Python,
    Ts,
    Tsx,
    Go,
    Java,
    Kotlin,
    Swift,
    Cpp,
}

fn lang_for(ext: &str) -> Option<Lang> {
    match ext {
        "rs" => Some(Lang::Rust),
        "py" => Some(Lang::Python),
        "ts" | "js" | "mjs" | "cjs" => Some(Lang::Ts),
        "tsx" | "jsx" => Some(Lang::Tsx),
        "go" => Some(Lang::Go),
        "java" => Some(Lang::Java),
        "kt" => Some(Lang::Kotlin),
        "swift" => Some(Lang::Swift),
        "c" | "h" | "cpp" => Some(Lang::Cpp),
        _ => None,
    }
}

fn tree_sitter_language(lang: Lang) -> Option<tree_sitter::Language> {
    match lang {
        Lang::Rust => Some(tree_sitter_rust::LANGUAGE.into()),
        Lang::Python => Some(tree_sitter_python::LANGUAGE.into()),
        Lang::Ts => Some(tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()),
        Lang::Tsx => Some(tree_sitter_typescript::LANGUAGE_TSX.into()),
        Lang::Go => Some(tree_sitter_go::LANGUAGE.into()),
        Lang::Java | Lang::Kotlin | Lang::Swift | Lang::Cpp => None,
    }
}

fn is_ast_symbol_node(lang: Lang, kind: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            kind,
            "function_item"
                | "struct_item"
                | "enum_item"
                | "trait_item"
                | "impl_item"
                | "mod_item"
                | "type_item"
                | "const_item"
                | "static_item"
                | "macro_definition"
        ),
        Lang::Python => matches!(kind, "function_definition" | "class_definition"),
        Lang::Ts | Lang::Tsx => matches!(
            kind,
            "function_declaration"
                | "class_declaration"
                | "abstract_class_declaration"
                | "interface_declaration"
                | "type_alias_declaration"
                | "enum_declaration"
                | "method_definition"
        ),
        Lang::Go => matches!(
            kind,
            "function_declaration" | "method_declaration" | "type_declaration"
        ),
        _ => false,
    }
}

/// Returns `true` for container nodes whose children may declare nested symbols
/// (e.g. methods inside `impl` blocks or classes, exports, namespaces).
/// Function bodies are intentionally excluded so local helpers do not clutter the map.
fn should_descend_ast(lang: Lang, kind: &str) -> bool {
    match lang {
        Lang::Rust => matches!(
            kind,
            "source_file" | "mod_item" | "declaration_list" | "impl_item" | "trait_item"
        ),
        Lang::Python => matches!(
            kind,
            "module" | "class_definition" | "block" | "decorated_definition"
        ),
        Lang::Ts | Lang::Tsx => matches!(
            kind,
            "program"
                | "export_statement"
                | "class_declaration"
                | "abstract_class_declaration"
                | "class_body"
                | "internal_module"
                | "statement_block"
        ),
        Lang::Go => matches!(kind, "source_file"),
        _ => false,
    }
}

fn extract_symbols_tree_sitter(source: &str, lang: Lang) -> Option<Vec<(usize, String)>> {
    let ts_lang = tree_sitter_language(lang)?;
    let mut parser = tree_sitter::Parser::new();
    parser.set_language(&ts_lang).ok()?;
    let tree = parser.parse(source, None)?;
    let lines: Vec<&str> = source.lines().collect();

    let mut out: Vec<(usize, String)> = Vec::new();
    let mut stack = vec![tree.root_node()];
    while let Some(node) = stack.pop() {
        let kind = node.kind();
        if is_ast_symbol_node(lang, kind) {
            let row = node.start_position().row;
            if let Some(line) = lines.get(row) {
                let line_no = row + 1;
                let trimmed = line.trim();
                if !trimmed.is_empty() && out.last().map(|(l, _)| *l) != Some(line_no) {
                    out.push((line_no, trimmed.to_owned()));
                }
            }
        }
        // Only descend into containers (and skip Python `block` inside function bodies).
        let skip_body = (lang == Lang::Python && kind == "function_definition")
            || (matches!(lang, Lang::Ts | Lang::Tsx) && kind == "statement_block");
        let descend = !skip_body && should_descend_ast(lang, kind);
        if descend {
            let mut cursor = node.walk();
            let children: Vec<_> = node.children(&mut cursor).collect();
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
    }
    Some(out)
}

fn patterns(lang: Lang) -> &'static [&'static str] {
    match lang {
        Lang::Rust => &[
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+",
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|impl|mod|type)\s+",
            r"^(?:pub(?:\([^)]*\))?\s+)?(?:const|static)\s+",
            r"^use\s+",
            r"^macro_rules!\s+",
        ],
        Lang::Python => &[r"^(?:async\s+)?def\s+", r"^class\s+"],
        Lang::Ts | Lang::Tsx => &[
            r"^(?:export\s+(?:default\s+)?)?(?:async\s+)?function\s+",
            r"^(?:export\s+(?:default\s+)?)?(?:abstract\s+)?class\s+",
            r"^(?:export\s+)?(?:interface|type|enum)\s+",
            r"^(?:export\s+)?(?:const|let|var)\s+[A-Za-z_$][\w$]*\s*=\s*(?:async\s*)?\(?",
        ],
        Lang::Go => &[r"^func\s+", r"^type\s+", r"^(?:var|const)\s+"],
        Lang::Java => &[
            r"^(?:public|private|protected)?\s*(?:abstract\s+)?(?:static\s+)?(?:final\s+)?(?:class|interface|enum|record)\s+",
            r"^(?:public|private|protected)\s+(?:static\s+)?(?:final\s+)?(?:synchronized\s+)?(?:[\w<>\[\],\s?]+\s+)?[A-Za-z_$][\w$]*\s*\([^)]*\)",
        ],
        Lang::Kotlin => &[
            r"^(?:public|private|protected|internal)?\s*(?:data\s+|sealed\s+|abstract\s+|open\s+)*(?:class|interface|object)\s+",
            r"^(?:public|private|protected|internal)?\s*(?:suspend\s+)?fun\s+",
        ],
        Lang::Swift => &[
            r"^(?:public|private|internal|fileprivate|open)?\s*(?:final\s+)?(?:class|struct|enum|protocol|extension)\s+",
            r"^(?:public|private|internal|fileprivate|open)?\s*(?:static\s+)?(?:override\s+)?func\s+",
        ],
        Lang::Cpp => &[
            r"^(?:template\s*<[^>]*>\s*)?(?:class|struct|enum|union|namespace)\s+",
            r"^typedef\s+",
            r"^#define\s+",
            r"^(?:static\s+|inline\s+|virtual\s+|const\s+|extern\s+|unsigned\s+|signed\s+|struct\s+|class\s+)*[\w:]+(?:\s+[\w:]+)*\s+[A-Za-z_]\w*\s*\([^;{}]*\)\s*(?:const\s*)?(?:override\s*)?(?:noexcept[^;{]*)?\{?",
        ],
    }
}

fn regexes_for(lang: Lang) -> &'static [Regex] {
    static CACHE: OnceLock<Vec<(Lang, Vec<Regex>)>> = OnceLock::new();
    let all = CACHE.get_or_init(|| {
        [
            Lang::Rust,
            Lang::Python,
            Lang::Ts,
            Lang::Tsx,
            Lang::Go,
            Lang::Java,
            Lang::Kotlin,
            Lang::Swift,
            Lang::Cpp,
        ]
        .into_iter()
        .map(|lang| {
            let regexes = patterns(lang)
                .iter()
                .map(|pat| Regex::new(pat).expect("repomap regex must compile"))
                .collect();
            (lang, regexes)
        })
        .collect()
    });
    all.iter()
        .find(|(l, _)| *l == lang)
        .map(|(_, re)| re.as_slice())
        .unwrap_or(&[])
}

fn extract_symbols(path: &Path, lang: Lang) -> Vec<(usize, String)> {
    let read = || {
        let mut file = fs::File::open(path)?;
        let private = crate::sandbox::global_sandbox().private;
        private.check_open(&file)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        std::io::Result::Ok(bytes)
    };
    let Ok(bytes) = read() else {
        return Vec::new();
    };
    if bytes.iter().take(4096).any(|&b| b == 0) {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    if let Some(ast_syms) = extract_symbols_tree_sitter(&text, lang) {
        return ast_syms;
    }
    let regexes = regexes_for(lang);
    let mut out = Vec::new();
    for (idx, line) in text.lines().enumerate() {
        if regexes.iter().any(|re| re.is_match(line)) {
            out.push((idx + 1, line.trim().to_owned()));
        }
    }
    out
}

fn clip_to_max_bytes(lines: Vec<String>, max_bytes: usize) -> String {
    let total = lines.len();
    let mut out = String::new();
    let mut kept = 0usize;
    let mut truncated = false;
    for line in lines {
        let next = out.len() + line.len() + 1;
        if next > max_bytes {
            truncated = true;
            break;
        }
        out.push_str(&line);
        out.push('\n');
        kept += 1;
    }
    if truncated {
        out.push_str(&format!(
            "[repo map truncated: {kept}/{total} lines, {} bytes]\n",
            out.len()
        ));
    }
    out
}

/// Build a compact repository map: one `path:` line per source file followed by
/// indented `  L<line> <signature>` lines, ranked by symbol count, clipped to
/// `max_bytes` at a line boundary.
pub fn build_repo_map(root: &Path, max_bytes: usize) -> String {
    let mut builder = WalkBuilder::new(root);
    builder
        .hidden(true)
        .ignore(true)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .parents(true)
        .require_git(false)
        .follow_links(false)
        .sort_by_file_path(|a, b| a.cmp(b));
    let private = crate::sandbox::global_sandbox().private;
    builder.filter_entry(move |entry| !private.holds(entry.path()));

    let mut per_file: Vec<(String, Vec<(usize, String)>)> = Vec::new();

    for entry in builder.build().flatten() {
        if entry.depth() == 0 {
            continue;
        }
        let Some(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        let rel = match path.strip_prefix(root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => path.to_string_lossy().replace('\\', "/"),
        };
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let Some(lang) = lang_for(&ext.to_lowercase()) else {
            continue;
        };
        if let Ok(meta) = fs::metadata(path) {
            if meta.len() > MAX_FILE_BYTES {
                continue;
            }
        }
        let syms = extract_symbols(path, lang);
        if syms.is_empty() {
            continue;
        }
        per_file.push((rel, syms));
    }

    per_file.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));

    let mut lines: Vec<String> = Vec::new();
    for (rel, syms) in &per_file {
        lines.push(format!("{rel}:"));
        for (line_no, sig) in syms {
            lines.push(format!("  L{line_no} {sig}"));
        }
    }

    clip_to_max_bytes(lines, max_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(prefix: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("{prefix}-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn write(&self, rel: &str, content: &str) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent dir");
            }
            fs::write(path, content).expect("write test file");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn extracts_symbols_for_rs_py_ts() {
        let dir = TempDir::new("dingo-repomap-symbols");
        dir.write("a.rs", "pub fn foo() {}\nstruct Bar;\nfn private() {}\n");
        dir.write(
            "b.py",
            "def hello():\n    pass\n\nclass Greeter:\n    pass\n",
        );
        dir.write(
            "c.ts",
            "export function go() {}\ninterface User {}\nclass Widget {}\n",
        );
        dir.write("notes.txt", "fn not_a_symbol\n");

        let map = build_repo_map(&dir.0, 4096);

        assert!(map.contains("a.rs:"), "map: {map}");
        assert!(map.contains("L1 pub fn foo()"));
        assert!(map.contains("L2 struct Bar"));
        assert!(map.contains("L3 fn private()"));

        assert!(map.contains("b.py:"));
        assert!(map.contains("L1 def hello()"));
        assert!(map.contains("L4 class Greeter"));

        assert!(map.contains("c.ts:"));
        assert!(map.contains("L1 export function go()"));
        assert!(map.contains("L2 interface User"));

        assert!(!map.contains("notes.txt"), "map: {map}");
    }

    #[test]
    fn ranks_files_by_symbol_count_deterministically() {
        let dir = TempDir::new("dingo-repomap-rank");
        dir.write("small.rs", "pub fn one() {}\n");
        dir.write("big.rs", "pub fn a() {}\npub fn b() {}\npub fn c() {}\n");
        dir.write("tie.rs", "pub fn x() {}\npub fn y() {}\npub fn z() {}\n");

        let first = build_repo_map(&dir.0, 4096);
        let second = build_repo_map(&dir.0, 4096);
        assert_eq!(first, second, "output must be deterministic");

        let big_pos = first.find("big.rs:").expect("big.rs present");
        let small_pos = first.find("small.rs:").expect("small.rs present");
        let tie_pos = first.find("tie.rs:").expect("tie.rs present");

        assert!(
            big_pos < small_pos,
            "3-symbol file ranks before 1-symbol file"
        );
        assert!(
            big_pos < tie_pos || tie_pos < big_pos,
            "ties sorted by path"
        );
        // big.rs and tie.rs both have 3 symbols; tie-break is lexicographic path.
        assert!(
            big_pos < tie_pos,
            "big.rs sorts before tie.rs lexicographically"
        );
    }

    #[test]
    fn truncates_with_marker_at_line_boundary() {
        let dir = TempDir::new("dingo-repomap-trunc");
        dir.write(
            "big.rs",
            "pub fn a() {}\npub fn b() {}\npub fn c() {}\npub fn d() {}\n",
        );

        let map = build_repo_map(&dir.0, 32);
        assert!(
            map.contains("[repo map truncated:"),
            "expected truncation marker, got: {map}"
        );
    }

    #[test]
    fn respects_gitignore() {
        let dir = TempDir::new("dingo-repomap-gitignore");
        dir.write(".gitignore", "ignored.rs\n");
        dir.write("ignored.rs", "pub fn hidden() {}\n");
        dir.write("kept.rs", "pub fn visible() {}\n");

        let map = build_repo_map(&dir.0, 4096);
        assert!(map.contains("kept.rs:"), "map: {map}");
        assert!(!map.contains("ignored.rs"), "map: {map}");
    }

    #[test]
    fn tree_sitter_ignores_comments_and_strings_and_captures_impl_methods() {
        let dir = TempDir::new("dingo-repomap-ast");
        dir.write(
            "lib.rs",
            r#"
// fn fake_in_comment() {}
/*
struct FakeInBlockComment;
*/
const DOC: &str = "
fn fake_in_string() {}
";

pub struct Engine;

impl Engine {
    pub fn run(&self) {}
    fn helper(&self) {
        fn local_inner() {}
    }
}
"#,
        );
        dir.write(
            "app.py",
            r#"
"""
def fake_in_docstring():
    pass
"""

class Service:
    def start(self):
        def inner_closure():
            pass
"#,
        );

        let map = build_repo_map(&dir.0, 4096);
        assert!(!map.contains("fake_in_comment"), "map: {map}");
        assert!(!map.contains("FakeInBlockComment"), "map: {map}");
        assert!(!map.contains("fake_in_string"), "map: {map}");
        assert!(!map.contains("local_inner"), "map: {map}");
        assert!(map.contains("pub struct Engine"), "map: {map}");
        assert!(map.contains("impl Engine"), "map: {map}");
        assert!(map.contains("pub fn run(&self)"), "map: {map}");

        assert!(!map.contains("fake_in_docstring"), "map: {map}");
        assert!(!map.contains("inner_closure"), "map: {map}");
        assert!(map.contains("class Service:"), "map: {map}");
        assert!(map.contains("def start(self):"), "map: {map}");
    }
}
