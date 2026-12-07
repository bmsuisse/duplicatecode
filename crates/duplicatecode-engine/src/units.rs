//! Unit extraction: functions, methods, classes and components, with a normalized token stream.

use crate::fingerprint::kgram_hashes;
use crate::lang::Lang;
use crate::naming::split_identifier;
use std::collections::{BTreeMap, BTreeSet};
use tree_sitter::{Node, Parser};

pub const KGRAM: usize = 4;

/// One normalized statement of a unit.
#[derive(Clone, Copy, Debug)]
pub struct FragStmt {
    pub hash: u64,
    pub tokens: u32,
    pub start: u32,
    pub end: u32,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Unit {
    pub file: String,
    pub lang: Lang,
    pub name: String,
    pub kind: String,
    /// 1-based inclusive line range.
    pub start_line: u32,
    pub end_line: u32,
    /// Identifier/literal-normalized leaf tokens (comments, docstrings, type annotations dropped).
    #[serde(skip)]
    pub tokens: Vec<String>,
    /// Lower-cased names of called functions/methods.
    pub callees: BTreeSet<String>,
    #[serde(skip)]
    pub fingerprint: Vec<u64>,
    /// Looser fingerprint: 2-grams of the same token stream.
    #[serde(skip)]
    pub fingerprint2: Vec<u64>,
    /// Notable literals (numbers, short strings), excluding trivial ones like 0/1/"".
    #[serde(skip)]
    pub literals: BTreeSet<String>,
    /// Called function names plus accessed attribute/member names, lower-cased.
    #[serde(skip)]
    pub api: BTreeSet<String>,
    /// Sorted hashes of `callees`, `literals` and `api` (what scoring intersects).
    #[serde(skip)]
    pub callees_h: Vec<u64>,
    #[serde(skip)]
    pub literals_h: Vec<u64>,
    #[serde(skip)]
    pub api_h: Vec<u64>,
    /// Histogram of syntax-node kinds (bag of structure).
    #[serde(skip)]
    pub kinds: Vec<(u64, u32)>,
    /// Euclidean norm of `kinds`, cached for the cosine.
    #[serde(skip)]
    pub kinds_norm: f64,
    /// Multiset of normalized statement hashes (order-insensitive, header-only for compound statements).
    #[serde(skip)]
    pub stmts_exact: BTreeMap<u64, u32>,
    /// Multiset of coarse statement shapes (e.g. `expression_statement>assignment>call`).
    #[serde(skip)]
    pub stmts_shape: BTreeMap<u64, u32>,
    /// Statement shapes in source order (for order-aware alignment).
    #[serde(skip)]
    pub shape_seq: Vec<u64>,
    /// Constructors, dunder methods, field-only classes and similar: high similarity there is
    /// expected noise.
    pub boilerplate: bool,
    /// Lives in test code (path or name convention).
    pub is_test: bool,
    /// Number of source lines.
    pub lines: u32,
    /// Unit-length embedding of the name (only when embeddings are enabled).
    #[serde(skip)]
    pub name_vec: Option<std::sync::Arc<[f32]>>,
    #[serde(skip)]
    pub name_parts: BTreeSet<String>,
    /// Normalized statements in source order (for fragment-level clone search).
    #[serde(skip)]
    pub frag: Vec<FragStmt>,
    /// Source text of the unit (embedded as a whole when code embeddings are enabled).
    #[serde(skip)]
    pub text: std::sync::Arc<str>,
    /// Unit-length embedding of `text` (only when code embeddings are enabled).
    #[serde(skip)]
    pub vec: Option<std::sync::Arc<[f32]>>,
}

impl Unit {
    pub fn token_count(&self) -> usize {
        self.tokens.len()
    }
}

/// Tree walks recurse once per nesting level, so one deeply nested expression (hundreds of
/// thousands of parentheses in a generated file) would overflow the default stack and abort the
/// whole scan. Run the extraction on a thread with a large stack instead.
fn on_big_stack<T: Send>(f: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        match std::thread::Builder::new()
            .stack_size(256 << 20)
            .spawn_scoped(scope, f)
        {
            Ok(handle) => handle
                .join()
                .unwrap_or_else(|e| std::panic::resume_unwind(e)),
            Err(e) => panic!("cannot start the extraction thread: {e}"),
        }
    })
}

pub fn extract_units(file: &str, lang: Lang, source: &str) -> Vec<Unit> {
    on_big_stack(|| extract_units_inner(file, lang, source))
}

fn extract_units_inner(file: &str, lang: Lang, source: &str) -> Vec<Unit> {
    let mut parser = Parser::new();
    if parser.set_language(&lang.ts_language()).is_err() {
        return Vec::new();
    }
    let Some(tree) = parser.parse(source, None) else {
        return Vec::new();
    };
    let mut units = Vec::new();
    let mut ctx = Ctx {
        local: sql_locals(lang, tree.root_node(), source.as_bytes()),
        keep_output: false,
        file,
        lang,
        src: source.as_bytes(),
        units: &mut units,
    };
    ctx.walk(tree.root_node());
    units
}

#[derive(Default)]
struct Features {
    tokens: Vec<String>,
    callees: BTreeSet<String>,
    literals: BTreeSet<String>,
    api: BTreeSet<String>,
    kinds: BTreeMap<String, u32>,
}

/// The whole file as a single unit (all top-level and nested code together).
pub fn extract_file_unit(file: &str, lang: Lang, source: &str) -> Option<Unit> {
    on_big_stack(|| extract_file_unit_inner(file, lang, source))
}

fn extract_file_unit_inner(file: &str, lang: Lang, source: &str) -> Option<Unit> {
    let mut parser = Parser::new();
    parser.set_language(&lang.ts_language()).ok()?;
    let inlined = inline_entry_point(&mut parser, lang, source);
    let pruned = prune_dead_toplevel(&mut parser, lang, &inlined);
    let source = pruned.as_str();
    let tree = parser.parse(source, None)?;
    let mut units = Vec::new();
    let mut ctx = Ctx {
        local: sql_locals(lang, tree.root_node(), source.as_bytes()),
        keep_output: true,
        file,
        lang,
        src: source.as_bytes(),
        units: &mut units,
    };
    ctx.emit("file", file_stem(file), tree.root_node());
    units.pop()
}

/// Expression without side effects: literals, names, operators over them, containers of them and
/// calls to a few pure builtins (`float('inf')`).
fn is_pure_expr(node: Node, src: &[u8]) -> bool {
    const PURE_CALLS: &[&str] = &[
        "int", "float", "str", "bool", "list", "set", "dict", "tuple", "range",
    ];
    match node.kind() {
        "integer"
        | "float"
        | "string"
        | "true"
        | "false"
        | "none"
        | "null"
        | "number"
        | "template_string"
        | "identifier"
        | "unary_operator"
        | "binary_operator"
        | "unary_expression"
        | "binary_expression"
        | "parenthesized_expression"
        | "tuple"
        | "list"
        | "dictionary"
        | "set"
        | "pair"
        | "array"
        | "object"
        | "string_content"
        | "string_start"
        | "string_end"
        | "escape_sequence" => node
            .named_children(&mut node.walk())
            .all(|c| is_pure_expr(c, src)),
        "call" => {
            let f = node.child_by_field_name("function");
            let name = f.and_then(|f| f.utf8_text(src).ok()).unwrap_or("");
            PURE_CALLS.contains(&name)
                && node.child_by_field_name("arguments").is_none_or(|a| {
                    a.named_children(&mut a.walk())
                        .all(|c| is_pure_expr(c, src))
                })
        }
        _ => false,
    }
}

/// Whole-file Python scripts: `sys.setrecursionlimit(..)` and rebinding aliases such as
/// `input = sys.stdin.readline` say nothing about the algorithm.
fn is_script_noise(node: Node, lang: Lang, src: &[u8]) -> bool {
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    if lang != Lang::Python || node.kind() != "expression_statement" {
        return false;
    }
    let Some(e) = node.named_child(0) else {
        return false;
    };
    match e.kind() {
        "call" => e
            .child_by_field_name("function")
            .is_some_and(|f| text(f) == "sys.setrecursionlimit"),
        // `input = sys.stdin.readline` at module level; inside a function `x = o.val` is real code
        "assignment" if node.parent().is_some_and(|p| p.kind() == "module") => {
            let (l, r) = (
                e.child_by_field_name("left"),
                e.child_by_field_name("right"),
            );
            l.is_some_and(|l| l.kind() == "identifier")
                && r.is_some_and(|r| r.kind() == "attribute" && !text(r).contains(['(', '[']))
        }
        _ => false,
    }
}

/// Names a top-level statement introduces (function/class names, import bindings); empty when the
/// statement must be kept (executable code, wildcard imports, ...).
fn defined_names(node: Node, lang: Lang, src: &[u8]) -> Vec<String> {
    let text = |n: Node| n.utf8_text(src).unwrap_or("").to_string();
    let field = |n: Node, f: &str| n.child_by_field_name(f).map(text);
    match (lang, node.kind()) {
        (
            _,
            "function_definition"
            | "class_definition"
            | "function_declaration"
            | "class_declaration",
        ) => field(node, "name").into_iter().collect(),
        (Lang::Python, "decorated_definition") => node
            .child_by_field_name("definition")
            .map(|d| defined_names(d, lang, src))
            .unwrap_or_default(),
        // `MOD = 10**9 + 7` / `INF = float('inf')`: pure module-level constants nobody reads
        (Lang::Python, "expression_statement") => node
            .named_child(0)
            .filter(|c| c.kind() == "assignment")
            .and_then(|a| {
                let l = a.child_by_field_name("left")?;
                let r = a.child_by_field_name("right")?;
                (l.kind() == "identifier" && is_pure_expr(r, src)).then(|| vec![text(l)])
            })
            .unwrap_or_default(),
        (Lang::Python, "import_statement" | "import_from_statement") => {
            if node
                .children(&mut node.walk())
                .any(|c| c.kind() == "wildcard_import")
            {
                return Vec::new();
            }
            let mut cur = node.walk();
            node.children_by_field_name("name", &mut cur)
                .flat_map(|n| {
                    if n.kind() == "aliased_import" {
                        field(n, "alias")
                    } else {
                        text(n).split('.').next().map(str::to_string)
                    }
                })
                .collect()
        }
        (Lang::TypeScript | Lang::Tsx, "lexical_declaration") => {
            let mut cur = node.walk();
            let mut out = Vec::new();
            for d in node.named_children(&mut cur) {
                let removable = d.child_by_field_name("value").is_some_and(|v| {
                    matches!(v.kind(), "arrow_function" | "function_expression")
                        || is_pure_expr(v, src)
                });
                match (removable, field(d, "name")) {
                    (true, Some(n)) => out.push(n),
                    _ => return Vec::new(), // top-level state/side effects stay
                }
            }
            out
        }
        (Lang::TypeScript | Lang::Tsx, "import_statement") => descendants(node)
            .filter(|n| n.kind() == "identifier")
            .map(text)
            .collect(),
        _ => Vec::new(),
    }
}

/// Python: `def main(): <body>` called once from top level (directly or under
/// `if __name__ == "__main__":`) is the same program as `<body>` at top level, so inline it.
fn inline_entry_point(parser: &mut Parser, lang: Lang, source: &str) -> String {
    if lang != Lang::Python {
        return source.to_string();
    }
    let Some(tree) = parser.parse(source, None) else {
        return source.to_string();
    };
    let src = source.as_bytes();
    let root = tree.root_node();
    let text = |n: Node| n.utf8_text(src).unwrap_or("");
    let is_bare_call = |n: Node, name: &str| {
        n.kind() == "expression_statement"
            && n.named_child(0).is_some_and(|c| {
                c.kind() == "call"
                    && c.child_by_field_name("function")
                        .is_some_and(|f| text(f) == name)
                    && c.child_by_field_name("arguments")
                        .is_some_and(|a| a.named_child_count() == 0)
            })
    };
    let idents = identifier_leaves(root, src);
    for def in root.named_children(&mut root.walk()) {
        if def.kind() != "function_definition" {
            continue;
        }
        let (Some(name), Some(params), Some(body)) = (
            def.child_by_field_name("name"),
            def.child_by_field_name("parameters"),
            def.child_by_field_name("body"),
        ) else {
            continue;
        };
        let name = text(name);
        if params.named_child_count() != 0 {
            continue;
        }
        // all identifier uses of the name: the definition plus exactly one top-level call
        if idents.iter().filter(|(t, _)| *t == name).count() != 2 {
            continue;
        }
        // the call, bare or as the only statement of a `__name__ == "__main__"` guard
        let mut call_range = None;
        for st in root.named_children(&mut root.walk()) {
            let guarded = st.kind() == "if_statement"
                && st.child_by_field_name("alternative").is_none()
                && st.child_by_field_name("condition").is_some_and(|c| {
                    let t = text(c);
                    t.contains("__name__") && t.contains("__main__") && !t.contains("!=")
                })
                && st
                    .child_by_field_name("consequence")
                    .filter(|b| b.named_child_count() == 1)
                    .and_then(|b| b.named_child(0))
                    .is_some_and(|c| is_bare_call(c, name));
            if is_bare_call(st, name) || guarded {
                call_range = Some((st.start_byte(), st.end_byte()));
            }
        }
        let Some((cs, ce)) = call_range else { continue };
        if cs < def.end_byte() {
            continue; // call before the definition: keep the order as written
        }
        // dedent the body by the indentation of its first line
        let first = body.start_position().column;
        let body_text = &source[body.start_byte() - first..body.end_byte()];
        let dedented: String = body_text
            .lines()
            // strip at most the body's indentation: a continuation line of a multi-line string
            // that starts further left keeps its text
            .map(|l| &l[(l.len() - l.trim_start().len()).min(first)..])
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = String::with_capacity(source.len());
        out.push_str(&source[..def.start_byte()]);
        out.push_str(&dedented);
        out.push_str(&source[def.end_byte()..cs]);
        out.push_str(&source[ce..]);
        return out;
    }
    source.to_string()
}

/// Blank out top-level functions, classes and imports that nothing else in the file references
/// (competitive-programming templates, unused helpers), repeating until nothing more is dead, so
/// that whole-file comparison looks at the code that actually runs. Line structure is kept.
fn prune_dead_toplevel(parser: &mut Parser, lang: Lang, source: &str) -> String {
    let mut cur = source.to_string();
    for _ in 0..4 {
        let Some(tree) = parser.parse(&cur, None) else {
            break;
        };
        let src = cur.as_bytes();
        let root = tree.root_node();
        // byte offsets of every identifier occurrence, by name
        let mut occurrences: std::collections::HashMap<&str, Vec<usize>> = Default::default();
        for (t, at) in identifier_leaves(root, src) {
            occurrences.entry(t).or_default().push(at);
        }
        let mut dead: Vec<(usize, usize)> = Vec::new();
        for c in root.named_children(&mut root.walk()) {
            if is_script_noise(c, lang, src) {
                dead.push((c.start_byte(), c.end_byte()));
                continue;
            }
            let names = defined_names(c, lang, src);
            if names.is_empty() {
                continue;
            }
            let span = c.start_byte()..c.end_byte();
            let used = names.iter().any(|name| {
                occurrences
                    .get(name.as_str())
                    .is_some_and(|at| at.iter().any(|a| !span.contains(a)))
            });
            if !used {
                dead.push((c.start_byte(), c.end_byte()));
            }
        }
        if dead.is_empty() {
            break;
        }
        let mut bytes = cur.into_bytes();
        for (a, b) in dead {
            for x in &mut bytes[a..b] {
                if *x != b'\n' {
                    *x = b' ';
                }
            }
        }
        cur = String::from_utf8(bytes).unwrap_or_default();
    }
    cur
}

/// `dir/permissions_report.sql` -> `permissions_report`.
fn file_stem(file: &str) -> String {
    let name = file.rsplit('/').next().unwrap_or(file);
    name.split('.').next().unwrap_or(name).to_string()
}

/// Every node below (and including) `root`, in pre-order.
fn descendants(root: Node) -> impl Iterator<Item = Node> {
    let mut stack = vec![root];
    std::iter::from_fn(move || {
        let n = stack.pop()?;
        let mut kids: Vec<_> = n.children(&mut n.walk()).collect();
        kids.reverse();
        stack.extend(kids);
        Some(n)
    })
}

/// Every identifier leaf below `root` as (text, byte offset).
fn identifier_leaves<'a>(root: Node<'a>, src: &'a [u8]) -> Vec<(&'a str, usize)> {
    descendants(root)
        .filter(|n| n.child_count() == 0 && n.kind().ends_with("identifier"))
        .map(|n| (n.utf8_text(src).unwrap_or(""), n.start_byte()))
        .collect()
}

fn strip_quotes(t: &str) -> &str {
    t.trim_matches(|c| matches!(c, '"' | '\'' | '`' | '[' | ']'))
}

/// Lower-cased, unquoted text of an SQL name node.
fn sql_name(n: Node, src: &[u8]) -> String {
    strip_quotes(n.utf8_text(src).unwrap_or("")).to_lowercase()
}

/// Alias and CTE names of a SQL file (lower-cased).
fn sql_locals(lang: Lang, root: Node, src: &[u8]) -> std::collections::HashSet<String> {
    if lang != Lang::Sql {
        return Default::default();
    }
    descendants(root)
        .flat_map(|n| {
            let alias = n.child_by_field_name("alias");
            let cte = (n.kind() == "cte")
                .then(|| n.named_child(0).filter(|c| c.kind() == "identifier"))
                .flatten();
            [alias, cte]
        })
        .flatten()
        .map(|n| sql_name(n, src))
        .collect()
}

struct Ctx<'a> {
    /// SQL: lower-cased alias and CTE names; they are abstracted like local variables.
    local: std::collections::HashSet<String>,
    /// Whole-file (script) mode: print/console output is the program's result, not debug noise.
    keep_output: bool,
    file: &'a str,
    lang: Lang,
    src: &'a [u8],
    units: &'a mut Vec<Unit>,
}

impl Ctx<'_> {
    fn text(&self, n: Node) -> String {
        n.utf8_text(self.src).unwrap_or("").to_string()
    }

    fn walk(&mut self, node: Node) {
        // bodyless signatures (interfaces) and enums are not code units
        if self.lang == Lang::CSharp
            && matches!(node.kind(), "interface_declaration" | "enum_declaration")
        {
            return;
        }
        if let Some((kind, name, unit_node)) = self.classify(node) {
            self.emit(kind, name, unit_node);
            // Only classes are searched for member units; nested functions belong to their parent.
            if kind == "class" {
                for i in 0..node.child_count() {
                    if let Some(c) = node.child(i) {
                        self.walk_class_members(c);
                    }
                }
            }
            return;
        }
        for i in 0..node.child_count() {
            if let Some(c) = node.child(i) {
                self.walk(c);
            }
        }
    }

    fn walk_class_members(&mut self, node: Node) {
        if let Some((kind, name, unit_node)) = self.classify(node) {
            if kind != "class" {
                self.emit("method", name, unit_node);
            }
            return;
        }
        for i in 0..node.child_count() {
            if let Some(c) = node.child(i) {
                self.walk_class_members(c);
            }
        }
    }

    /// Returns (kind, name, node whose span/tokens make up the unit).
    fn classify<'t>(&self, node: Node<'t>) -> Option<(&'static str, String, Node<'t>)> {
        let field_name = |n: Node| n.child_by_field_name("name").map(|x| self.text(x));
        match (self.lang, node.kind()) {
            (Lang::Sql, "statement") => {
                // DDL/DML statements are named after their target (checked first so queries skip the
                // tree walk); a plain query is named like its file, as a view is: giving every
                // SELECT the same name would make any two queries look alike by name
                let name = node
                    .named_child(0)
                    .filter(|c| c.kind().starts_with("create") || c.kind().starts_with("insert"))
                    .and_then(|_| descendants(node).find(|n| n.kind() == "object_reference"))
                    .map_or_else(|| file_stem(self.file), |o| sql_name(o, self.src));
                Some(("statement", name, node))
            }
            (Lang::Python, "function_definition") => Some(("function", field_name(node)?, node)),
            (Lang::Python, "class_definition") => Some(("class", field_name(node)?, node)),
            (_, "function_declaration" | "generator_function_declaration") => {
                Some(("function", field_name(node)?, node))
            }
            (_, "class_declaration" | "abstract_class_declaration") => {
                Some(("class", field_name(node)?, node))
            }
            (_, "method_definition") => Some(("function", field_name(node)?, node)),
            (
                Lang::CSharp,
                "struct_declaration" | "record_declaration" | "record_struct_declaration",
            ) => Some(("class", field_name(node)?, node)),
            (Lang::CSharp, "method_declaration" | "local_function_statement") => {
                Some(("function", field_name(node)?, node))
            }
            (Lang::CSharp, "constructor_declaration") => {
                Some(("function", "constructor".into(), node))
            }
            (Lang::Rust, "function_item") => Some(("function", field_name(node)?, node)),
            // `impl [Trait for] Type { .. }` plays the part of the class; structs, enums and
            // bodyless trait signatures are declarations, not code
            (Lang::Rust, "impl_item") => Some(("class", self.rust_impl_type(node)?, node)),
            // const foo = () => ... / const foo = function () {...}; also class fields
            (Lang::TypeScript | Lang::Tsx, "variable_declarator" | "public_field_definition") => {
                let value = node.child_by_field_name("value")?;
                if matches!(
                    value.kind(),
                    "arrow_function" | "function_expression" | "function"
                ) {
                    Some(("function", field_name(node)?, node))
                } else if node.kind() == "variable_declarator"
                    && matches!(
                        value.kind(),
                        "new_expression" | "call_expression" | "object"
                    )
                    && is_module_level(node)
                {
                    // e.g. `export const queryClient = new QueryClient({...})`
                    Some(("value", field_name(node)?, node))
                } else {
                    None
                }
            }
            (Lang::Python, "expression_statement")
                if node.parent().is_some_and(|p| p.kind() == "module") =>
            {
                let asg = node.named_child(0).filter(|a| a.kind() == "assignment")?;
                let left = asg
                    .child_by_field_name("left")
                    .filter(|l| l.kind() == "identifier")?;
                let right = asg.child_by_field_name("right")?;
                matches!(right.kind(), "call" | "dictionary" | "list" | "set")
                    .then(|| ("value", self.text(left), node))
            }
            _ => None,
        }
    }

    /// Name of the type an `impl` block is for (`impl<T> Trait for Foo<T>` -> `Foo`).
    fn rust_impl_type(&self, impl_item: Node) -> Option<String> {
        let mut ty = impl_item.child_by_field_name("type")?;
        while let Some(inner) = ty.child_by_field_name("type") {
            ty = inner; // generic_type / reference_type wrap the named type
        }
        Some(self.text(ty))
    }

    /// Last path segment of the trait an `impl` block implements.
    fn rust_impl_trait(&self, impl_item: Node) -> Option<String> {
        let mut t = impl_item.child_by_field_name("trait")?;
        if t.kind() == "generic_type" {
            t = t.child_by_field_name("type").unwrap_or(t); // From<Input> -> From
        }
        let t = t.child_by_field_name("name").unwrap_or(t); // std::convert::From -> From
        Some(
            self.text(t)
                .split('<')
                .next()
                .unwrap_or("")
                .trim()
                .to_string(),
        )
    }

    /// Methods of derive-like trait impls (`Display`, `From`, `Default`, ...) read alike by design.
    fn is_rust_boilerplate(&self, node: Node) -> bool {
        const TRAITS: &[&str] = &[
            "Default",
            "Clone",
            "Copy",
            "PartialEq",
            "Eq",
            "PartialOrd",
            "Ord",
            "Hash",
            "Debug",
            "Display",
            "From",
            "Into",
            "Deref",
            "DerefMut",
            "Drop",
            "AsRef",
            "Borrow",
        ];
        let impl_item = if node.kind() == "impl_item" {
            Some(node)
        } else {
            node.parent()
                .filter(|p| p.kind() == "declaration_list")
                .and_then(|p| p.parent())
                .filter(|p| p.kind() == "impl_item")
        };
        impl_item
            .and_then(|i| self.rust_impl_trait(i))
            .is_some_and(|t| TRAITS.contains(&t.as_str()))
    }

    /// Whether an `attribute_item` marks test code: `#[test]`, `#[some::test(..)]` or a `#[cfg(..)]`
    /// that mentions `test`. Only the attribute path and `cfg` arguments are looked at, never
    /// string contents (`#[doc = "see #[test]"]`).
    fn is_rust_test_attr(&self, item: Node) -> bool {
        let Some(attr) = item.named_child(0).filter(|a| a.kind() == "attribute") else {
            return false;
        };
        let Some(path) = attr.named_child(0) else {
            return false;
        };
        let path = self.text(path).replace(char::is_whitespace, "");
        if path == "test" || path.ends_with("::test") {
            return true;
        }
        path == "cfg"
            && attr
                .child_by_field_name("arguments")
                .is_some_and(|args| self.cfg_args_imply_test(args))
    }

    /// Whether the predicate of a `cfg(..)` token tree can only hold in test builds: `test`,
    /// `all(.., test, ..)` or `any(..)` with every branch such; never `not(..)`.
    fn cfg_args_imply_test(&self, args: Node) -> bool {
        self.cfg_args(args).iter().any(|g| self.cfg_implies_test(g))
    }

    /// The comma-separated predicates inside a token tree's parentheses.
    fn cfg_args<'t>(&self, tree: Node<'t>) -> Vec<Vec<Node<'t>>> {
        let mut groups: Vec<Vec<Node>> = vec![Vec::new()];
        for c in tree.children(&mut tree.walk()) {
            match c.kind() {
                "(" | ")" => {}
                "," => groups.push(Vec::new()),
                _ => groups.last_mut().expect("never empty").push(c),
            }
        }
        groups.retain(|g| !g.is_empty());
        groups
    }

    fn cfg_implies_test(&self, g: &[Node]) -> bool {
        match (g.first(), g.get(1)) {
            (Some(n), None) if n.kind() == "identifier" => self.text(*n) == "test",
            (Some(n), Some(t)) if n.kind() == "identifier" && t.kind() == "token_tree" => {
                let args = self.cfg_args(*t);
                match self.text(*n).as_str() {
                    "all" => args.iter().any(|a| self.cfg_implies_test(a)),
                    "any" => !args.is_empty() && args.iter().all(|a| self.cfg_implies_test(a)),
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// `#[test]` functions and everything in a `#[cfg(test)]` module or impl.
    fn is_rust_test(&self, node: Node) -> bool {
        let marks_test = |n: Node| {
            let mut prev = n.prev_sibling();
            while let Some(a) = prev.filter(|a| a.kind() == "attribute_item" || is_rust_comment(*a))
            {
                if a.kind() == "attribute_item" && self.is_rust_test_attr(a) {
                    return true;
                }
                prev = a.prev_sibling();
            }
            false
        };
        let mut cur = Some(node);
        while let Some(n) = cur {
            if matches!(
                n.kind(),
                "function_item" | "mod_item" | "impl_item" | "trait_item"
            ) && marks_test(n)
            {
                return true;
            }
            // `#![cfg(test)]` at the top of a file or module body
            let body = match n.kind() {
                "source_file" => Some(n),
                "mod_item" => n.child_by_field_name("body"),
                _ => None,
            };
            if body.is_some_and(|b| {
                b.children(&mut b.walk())
                    .any(|c| c.kind() == "inner_attribute_item" && self.is_rust_test_attr(c))
            }) {
                return true;
            }
            cur = n.parent();
        }
        false
    }

    /// The final expression of a Rust function body (`x` in `{ let x = 1; x }`) returns its value.
    fn is_rust_tail(&self, node: Node) -> bool {
        self.lang == Lang::Rust
            && node.is_named()
            && !is_rust_comment(node)
            && {
                let mut next = node.next_sibling();
                while next.is_some_and(is_rust_comment) {
                    next = next.and_then(|n| n.next_sibling());
                }
                next.is_some_and(|n| n.kind() == "}")
            }
            && node.parent().is_some_and(|b| {
                b.kind() == "block" && b.parent().is_some_and(|f| f.kind() == "function_item")
            })
            && !matches!(
                node.kind(),
                "expression_statement"
                    | "let_declaration"
                    | "empty_statement"
                    | "if_expression"
                    | "match_expression"
                    | "for_expression"
                    | "while_expression"
                    | "loop_expression"
                    | "block"
                    | "unsafe_block"
                    | "comment"
                    | "line_comment"
                    | "block_comment"
                    | "function_item"
                    | "use_declaration"
                    | "macro_definition"
                    | "attribute_item"
            )
    }

    /// Rust type positions (`x: T`, `-> T`, `as T`) carry no behaviour, like TypeScript annotations.
    fn is_rust_type_syntax(&self, node: Node) -> bool {
        matches!(
            node.kind(),
            "where_clause" | "lifetime" | "mutable_specifier" | "visibility_modifier"
        ) || matches!(node.kind(), "attribute_item" | "inner_attribute_item")
            // the `:` of `let x: T` and the `->` of a return type go with the type
            || (matches!(node.kind(), ":" | "->")
                && node
                    .parent()
                    .is_some_and(|p| matches!(p.kind(), "let_declaration" | "function_item")))
            || node.parent().is_some_and(|p| {
                // patterns like `Some(x)` name their constructor in a `type` field too
                !matches!(p.kind(), "tuple_struct_pattern" | "struct_pattern")
                    && ["type", "return_type"].iter().any(|f| {
                    p.child_by_field_name(f)
                        .is_some_and(|t| t.id() == node.id())
                })
            })
    }

    fn emit(&mut self, kind: &str, name: String, node: Node) {
        // one-line module constants (`_DSN = ...`) repeat everywhere and mean nothing
        if kind == "value" && node.end_position().row - node.start_position().row + 1 < 4 {
            return;
        }
        let mut f = Features::default();
        self.collect_features(node, &mut f);
        self.norm_tokens(node, &mut f.tokens, false);
        let Features {
            tokens,
            callees,
            literals,
            api,
            kinds,
        } = f;
        let kinds = crate::similarity::hashed_histogram(&kinds);
        let callees_h = crate::similarity::hashed_set(&callees);
        let literals_h = crate::similarity::hashed_set(&literals);
        let api_h = crate::similarity::hashed_set(&api);
        let fingerprint = kgram_hashes(&tokens, KGRAM);
        let fingerprint2 = kgram_hashes(&tokens, 2);
        let mut stmts = Vec::new();
        self.statements(node, &mut stmts);
        let frag = stmts
            .iter()
            .map(|st| FragStmt {
                hash: hash_of(&st.tokens),
                tokens: st.tokens.len() as u32,
                start: st.lines.0,
                end: st.lines.1,
            })
            .collect();
        let mut stmts_exact = BTreeMap::new();
        let mut stmts_shape = BTreeMap::new();
        let mut shape_seq = Vec::new();
        for st in &stmts {
            *stmts_exact.entry(hash_of(&st.tokens)).or_insert(0) += 1;
            let sh = hash_of(&st.shape);
            *stmts_shape.entry(sh).or_insert(0) += 1;
            shape_seq.push(sh);
        }
        let boilerplate = is_boilerplate(&name)
            || (kind == "class" && self.fields_only(node))
            || (self.lang == Lang::Rust && self.is_rust_boilerplate(node));
        let is_test = is_test_path(self.file)
            || name.starts_with("test_")
            || name.starts_with("Test")
            || (self.lang == Lang::Rust && self.is_rust_test(node));
        let name_parts = split_identifier(&name).into_iter().collect();
        self.units.push(Unit {
            file: self.file.to_string(),
            lang: self.lang,
            name,
            kind: kind.to_string(),
            start_line: node.start_position().row as u32 + 1,
            end_line: node.end_position().row as u32 + 1,
            tokens,
            callees,
            fingerprint,
            fingerprint2,
            literals,
            api,
            callees_h,
            literals_h,
            api_h,
            kinds_norm: crate::similarity::norm(&kinds),
            kinds,
            stmts_exact,
            stmts_shape,
            shape_seq,
            boilerplate,
            is_test,
            lines: (node.end_position().row - node.start_position().row + 1) as u32,
            name_vec: None,
            name_parts,
            frag,
            text: node.utf8_text(self.src).unwrap_or("").into(),
            vec: None,
        });
    }

    /// A class that only declares fields (data model / DTO): no methods, no logic.
    fn fields_only(&self, class: Node) -> bool {
        let Some(body) = class.child_by_field_name("body") else {
            return false;
        };
        let mut fields = 0;
        for i in 0..body.named_child_count() {
            let Some(m) = body.named_child(i as u32) else {
                continue;
            };
            match m.kind() {
                "comment" | "pass_statement" | "decorator" => {}
                "expression_statement" => match m.named_child(0).map(|e| e.kind()) {
                    Some("assignment" | "string" | "ellipsis" | "concatenated_string") => {
                        fields += 1
                    }
                    _ => return false,
                },
                "field_declaration" | "property_declaration" if self.lang == Lang::CSharp => {
                    if m.children(&mut m.walk())
                        .any(|c| c.kind() == "arrow_expression_clause")
                        || m.children(&mut m.walk()).any(|c| {
                            c.kind() == "accessor_list"
                                && c.children(&mut c.walk()).any(|a| {
                                    a.kind() == "accessor_declaration"
                                        && a.child_by_field_name("body").is_some()
                                })
                        })
                    {
                        return false;
                    }
                    fields += 1;
                }
                "public_field_definition" | "property_signature" => {
                    if m.child_by_field_name("value").is_some_and(|v| {
                        matches!(
                            v.kind(),
                            "arrow_function" | "function_expression" | "function"
                        )
                    }) {
                        return false;
                    }
                    fields += 1;
                }
                _ => return false,
            }
        }
        fields > 0
    }

    // ---- normalization -------------------------------------------------------------------

    /// Nodes that never take part in comparison: comments, type-level syntax, docstrings and
    /// debug output (print/logging/console calls).
    fn is_ignored(&self, node: Node) -> bool {
        let kind = node.kind();
        TYPE_KINDS.contains(&kind)
            || (self.lang == Lang::Rust && self.is_rust_type_syntax(node))
            || (self.lang == Lang::Python && kind == "expression_statement" && is_docstring(node))
            || if self.keep_output {
                is_script_noise(node, self.lang, self.src)
            } else {
                self.is_debug(node)
            }
    }

    fn is_debug(&self, node: Node) -> bool {
        match node.kind() {
            "debugger_statement" => true,
            "expression_statement" if self.lang == Lang::CSharp => {
                // Console.WriteLine(..), Debug.WriteLine(..), _logger.LogInformation(..)
                let Some(f) = node
                    .named_child(0)
                    .filter(|e| e.kind() == "invocation_expression")
                    .and_then(|e| e.child_by_field_name("function"))
                    .filter(|f| f.kind() == "member_access_expression")
                else {
                    return false;
                };
                let obj = f
                    .child_by_field_name("expression")
                    .map(|o| match o.kind() {
                        "member_access_expression" => o
                            .child_by_field_name("name")
                            .map(|x| self.text(x))
                            .unwrap_or_default(),
                        _ => self.text(o),
                    })
                    .unwrap_or_default();
                let method = f
                    .child_by_field_name("name")
                    .map(|x| self.text(x))
                    .unwrap_or_default();
                matches!(
                    obj.to_lowercase().as_str(),
                    "console" | "debug" | "trace" | "logger" | "_logger" | "log" | "_log"
                ) && (method.starts_with("Write") || method.starts_with("Log"))
            }
            // println!(..), eprintln!(..), dbg!(..), log::info!(..), tracing::debug!(..); a
            // brace-delimited `println!{..}` statement has no expression_statement around it
            "expression_statement" | "macro_invocation" if self.lang == Lang::Rust => {
                let mac = if node.kind() == "macro_invocation" {
                    // only a function's returned value (`dbg!(x)` as tail) is not debug output
                    Some(node).filter(|m| {
                        m.parent().is_some_and(|p| p.kind() == "block") && !self.is_rust_tail(*m)
                    })
                } else {
                    node.named_child(0)
                        .filter(|e| e.kind() == "macro_invocation")
                };
                let Some(m) = mac.and_then(|e| e.child_by_field_name("macro")) else {
                    return false;
                };
                let m = m.child_by_field_name("name").unwrap_or(m);
                matches!(
                    self.text(m).as_str(),
                    "println"
                        | "print"
                        | "eprintln"
                        | "eprint"
                        | "dbg"
                        | "trace"
                        | "debug"
                        | "info"
                        | "warn"
                        | "error"
                )
            }
            "expression_statement" => {
                let Some(e) = node.named_child(0) else {
                    return false;
                };
                if !matches!(e.kind(), "call" | "call_expression") {
                    return false;
                }
                let Some(f) = e.child_by_field_name("function") else {
                    return false;
                };
                match f.kind() {
                    "identifier" => matches!(self.text(f).as_str(), "print" | "pprint"),
                    "attribute" | "member_expression" => {
                        let Some(obj) = f.child_by_field_name("object") else {
                            return false;
                        };
                        let name = match obj.kind() {
                            "identifier" => self.text(obj),
                            "attribute" | "member_expression" => obj
                                .child_by_field_name(if obj.kind() == "attribute" {
                                    "attribute"
                                } else {
                                    "property"
                                })
                                .map(|x| self.text(x))
                                .unwrap_or_default(),
                            _ => String::new(),
                        };
                        matches!(
                            name.to_lowercase().as_str(),
                            "logging" | "logger" | "log" | "console" | "_logger" | "_log"
                        )
                    }
                    _ => false,
                }
            }
            _ => false,
        }
    }

    /// `x = expr` immediately followed by `return x`  ==>  the value expression of `return expr`.
    fn temp_return<'t>(&self, a: Node<'t>, b: Node<'t>) -> Option<Node<'t>> {
        if self.lang == Lang::Rust {
            // `let r = expr; r` / `let r = expr; return r;`
            if a.kind() != "let_declaration" {
                return None;
            }
            let (name, value) = (
                a.child_by_field_name("pattern")?,
                a.child_by_field_name("value")?,
            );
            let ret = if b.kind() == "expression_statement" || b.kind() == "return_expression" {
                // `return r;` with or without the semicolon
                let r = if b.kind() == "return_expression" {
                    b
                } else {
                    b.named_child(0)?
                };
                (r.kind() == "return_expression" && r.named_child_count() == 1)
                    .then(|| r.named_child(0))??
            } else if self.is_rust_tail(b) {
                b
            } else {
                return None;
            };
            return (name.kind() == "identifier"
                && ret.kind() == "identifier"
                && self.text(name) == self.text(ret))
            .then_some(value);
        }
        if self.lang == Lang::CSharp || b.kind() != "return_statement" || b.named_child_count() != 1
        {
            return None;
        }
        let (name, value) = if self.lang == Lang::Python {
            if a.kind() != "expression_statement" {
                return None;
            }
            let asg = a.named_child(0).filter(|x| x.kind() == "assignment")?;
            (
                asg.child_by_field_name("left")?,
                asg.child_by_field_name("right")?,
            )
        } else {
            if a.kind() != "lexical_declaration" || a.named_child_count() != 1 {
                return None;
            }
            let d = a
                .named_child(0)
                .filter(|x| x.kind() == "variable_declarator")?;
            (
                d.child_by_field_name("name")?,
                d.child_by_field_name("value")?,
            )
        };
        if matches!(
            value.kind(),
            "list_comprehension" | "set_comprehension" | "dictionary_comprehension"
        ) {
            return None; // keep the loop-shaped form (see comprehension_tokens)
        }
        let ret = b.named_child(0)?;
        (name.kind() == "identifier"
            && ret.kind() == "identifier"
            && self.text(name) == self.text(ret))
        .then_some(value)
    }

    /// Normalized leaf tokens of `node`. Identifiers/literals are abstracted; comprehensions are
    /// rendered as the equivalent loop; augmented assignment as plain assignment; a temp variable
    /// returned right after its definition is inlined. With `skip_blocks`, nested blocks are left
    /// out (statement headers).
    fn norm_tokens(&self, node: Node, out: &mut Vec<String>, skip_blocks: bool) {
        let kind = node.kind();
        if self.is_ignored(node) || (skip_blocks && matches!(kind, "block" | "statement_block")) {
            return;
        }
        match kind {
            _ if self.lang == Lang::Sql && node.child_count() == 0 => self.sql_leaf(node, out),
            "string"
            | "template_string"
            | "string_literal"
            | "concatenated_string"
            | "verbatim_string_literal"
            | "raw_string_literal"
            | "interpolated_string_expression"
            | "char_literal" => out.push("STR".into()),
            "integer" | "float" | "number" | "integer_literal" | "real_literal"
            | "float_literal" => out.push("NUM".into()),
            "identifier"
            | "property_identifier"
            | "shorthand_property_identifier"
            | "shorthand_property_identifier_pattern"
            | "type_identifier"
            | "field_identifier"
            | "shorthand_field_identifier"
            | "private_property_identifier" => out.push("ID".into()),
            "generic_name" if self.lang == Lang::CSharp => out.push("ID".into()),
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => self.comprehension_tokens(node, out),
            // `return [e for ...]` reads like `r = []; for ...: r.append(e); return r`
            "return_statement"
                if self.lang == Lang::Python
                    && node.named_child(0).is_some_and(|e| {
                        matches!(
                            e.kind(),
                            "list_comprehension" | "set_comprehension" | "dictionary_comprehension"
                        )
                    }) =>
            {
                out.extend(["ID", "="].map(String::from));
                if let Some(e) = node.named_child(0) {
                    self.comprehension_tokens(e, out);
                }
                out.extend(["return", "ID"].map(String::from));
            }
            "augmented_assignment"
            | "augmented_assignment_expression"
            | "compound_assignment_expr" => {
                match (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("operator"),
                    node.child_by_field_name("right"),
                ) {
                    (Some(l), Some(op), Some(r)) => {
                        self.norm_tokens(l, out, skip_blocks);
                        out.push("=".into());
                        self.norm_tokens(l, out, skip_blocks);
                        out.push(norm_leaf(op.kind().trim_end_matches('=')).to_string());
                        self.norm_tokens(r, out, skip_blocks);
                    }
                    _ => self.norm_children(node, out, skip_blocks),
                }
            }
            "block" | "statement_block" | "module" | "program" | "compilation_unit"
            | "source_file" => {
                let n = node.child_count();
                let mut i = 0;
                while i < n {
                    let Some(c) = node.child(i) else { break };
                    if let Some((j, v)) = next_code(node, i)
                        .and_then(|(j, next)| Some((j, self.temp_return(c, next)?)))
                    {
                        out.push("return".into());
                        self.norm_tokens(v, out, skip_blocks);
                        if matches!(self.lang, Lang::CSharp | Lang::Rust) {
                            out.push(";".into());
                        }
                        i = j + 1;
                        continue;
                    }
                    if self.is_rust_tail(c) {
                        // the tail expression reads like `return expr;`
                        if c.kind() != "return_expression" {
                            out.push("return".into());
                        }
                        self.norm_tokens(c, out, skip_blocks);
                        out.push(";".into());
                        i += 1;
                        continue;
                    }
                    self.norm_tokens(c, out, skip_blocks);
                    i += 1;
                }
            }
            // statement terminators are optional in JS/TS (ASI): `a=1;` and `a=1` are the same code
            ";" if matches!(self.lang, Lang::TypeScript | Lang::Tsx) => {}
            // block braces are optional around single statements
            "{" | "}"
                if matches!(self.lang, Lang::TypeScript | Lang::Tsx)
                    && node.parent().is_some_and(|p| p.kind() == "statement_block") => {}
            _ if node.child_count() == 0 => out.push(norm_leaf(kind).to_string()),
            _ => self.norm_children(node, out, skip_blocks),
        }
    }

    /// SQL leaves: keywords lower-cased, aliases/CTE names/qualifiers abstracted, and table,
    /// column and function names kept (in SQL they are the semantics).
    fn sql_leaf(&self, node: Node, out: &mut Vec<String>) {
        let kind = node.kind();
        if let Some(k) = kind.strip_prefix("keyword_") {
            out.push(k.to_string());
            return;
        }
        match kind {
            "identifier" => {
                let low = sql_name(node, self.src);
                let qualifier = node.parent().is_some_and(|p| {
                    p.kind() == "object_reference"
                        && p.parent().is_some_and(|g| g.kind() == "field")
                });
                if qualifier || self.local.contains(&low) {
                    out.push("ID".into());
                } else {
                    out.push(low);
                }
            }
            "literal" => {
                let t = self.text(node);
                let first = t.chars().next().unwrap_or(' ');
                if first.is_ascii_digit() || first == '-' || first == '.' {
                    out.push("NUM".into());
                } else if first == '\'' || first == '"' {
                    out.push("STR".into());
                } else {
                    out.push(t.to_lowercase());
                }
            }
            ";" => {} // statement terminators carry no meaning
            _ => out.push(norm_leaf(kind).to_string()),
        }
    }

    /// SQL features (callees, referenced tables/columns, literals); true = do not descend.
    fn sql_features(&self, node: Node, f: &mut Features) -> bool {
        let name_of = |n: Node| sql_name(n, self.src);
        // the referenced name of an invocation/relation: its leading object_reference
        let target = || {
            node.named_child(0)
                .filter(|c| c.kind() == "object_reference")
                .map(name_of)
        };
        match node.kind() {
            "invocation" => {
                if let Some(n) = target() {
                    f.api.insert(n.clone());
                    f.callees.insert(n);
                }
            }
            "relation" => {
                if let Some(n) = target().filter(|n| !self.local.contains(n)) {
                    f.api.insert(n);
                }
            }
            "field" => {
                if let Some(n) = node
                    .child_by_field_name("name")
                    .map(name_of)
                    .filter(|n| !self.local.contains(n))
                {
                    f.api.insert(n);
                }
            }
            "literal" => {
                let t = self.text(node);
                let t = strip_quotes(&t);
                if !t.is_empty() && t.len() <= 24 && !matches!(t, "0" | "1" | "2" | "-1") {
                    f.literals.insert(t.to_lowercase());
                }
                return true;
            }
            _ => {}
        }
        false
    }

    fn norm_children(&self, node: Node, out: &mut Vec<String>, skip_blocks: bool) {
        for i in 0..node.child_count() {
            if let Some(c) = node.child(i) {
                self.norm_tokens(c, out, skip_blocks);
            }
        }
    }

    /// `[e for x in xs if c]` is rendered like `r = []; for x in xs: if c: r.append(e)`.
    fn comprehension_tokens(&self, node: Node, out: &mut Vec<String>) {
        let open: &[&str] = match node.kind() {
            "set_comprehension" => &["set", "(", ")"],
            "dictionary_comprehension" => &["{", "}"],
            _ => &["[", "]"],
        };
        out.extend(open.iter().map(|t| t.to_string()));
        for i in 0..node.child_count() {
            let Some(c) = node.child(i) else { continue };
            match c.kind() {
                "for_in_clause" => self.for_header(c, out),
                "if_clause" => self.if_header(c, out),
                _ => {}
            }
        }
        if let Some(body) = node.child_by_field_name("body") {
            self.append_stmt(node.kind(), body, out);
        }
    }

    fn for_header(&self, clause: Node, out: &mut Vec<String>) {
        out.push("for".into());
        if let Some(l) = clause.child_by_field_name("left") {
            self.norm_tokens(l, out, false);
        }
        out.push("in".into());
        if let Some(r) = clause.child_by_field_name("right") {
            self.norm_tokens(r, out, false);
        }
        out.push(":".into());
    }

    fn if_header(&self, clause: Node, out: &mut Vec<String>) {
        out.push("if".into());
        if let Some(c) = clause.named_child(0) {
            self.norm_tokens(c, out, false);
        }
        out.push(":".into());
    }

    fn append_stmt(&self, comp_kind: &str, body: Node, out: &mut Vec<String>) {
        if comp_kind == "dictionary_comprehension" {
            out.extend(["ID", "["].map(String::from));
            if let Some(k) = body.child_by_field_name("key") {
                self.norm_tokens(k, out, false);
            }
            out.extend(["]", "="].map(String::from));
            if let Some(v) = body.child_by_field_name("value") {
                self.norm_tokens(v, out, false);
            }
        } else {
            out.extend(["ID", ".", "ID", "("].map(String::from));
            self.norm_tokens(body, out, false);
            out.push(")".into());
        }
    }

    // ---- statements ------------------------------------------------------------------------

    /// Statements of a unit in source order: every child of a block, at any depth. A statement
    /// holds the tokens of its own header (nested blocks are their own statements).
    fn statements(&self, node: Node, out: &mut Vec<Stmt>) {
        let blockish = matches!(
            node.kind(),
            "block" | "statement_block" | "module" | "program" | "compilation_unit" | "source_file"
        ) || (self.lang == Lang::Sql
            && matches!(node.kind(), "statement" | "select" | "from" | "cte"));
        let n = node.child_count();
        let mut i = 0;
        while i < n {
            let Some(c) = node.child(i) else { break };
            if self.is_ignored(c) {
                i += 1;
                continue;
            }
            let first = out.len();
            let span = |a: Node, b: Node| {
                (
                    a.start_position().row as u32 + 1,
                    b.end_position().row as u32 + 1,
                )
            };
            if blockish && c.is_named() {
                if let Some((j, v)) =
                    next_code(node, i).and_then(|(j, next)| Some((j, self.temp_return(c, next)?)))
                {
                    let mut tokens = vec!["return".to_string()];
                    self.norm_tokens(v, &mut tokens, true);
                    if matches!(self.lang, Lang::CSharp | Lang::Rust) {
                        tokens.push(";".into());
                    }
                    let mut shape = vec!["return_statement".to_string()];
                    shape.extend(shape_of(v).into_iter().take(3));
                    out.push(Stmt {
                        lines: (0, 0),
                        tokens,
                        shape,
                    });
                    if let Some(next) = node.child(j) {
                        for st in &mut out[first..] {
                            st.lines = span(c, next);
                        }
                    }
                    i = j + 1;
                    continue;
                }
                if !self.comprehension_stmts(c, out) {
                    let mut tokens = Vec::new();
                    if self.is_rust_tail(c) && c.kind() != "return_expression" {
                        tokens.push("return".to_string());
                    }
                    self.norm_tokens(c, &mut tokens, true);
                    if self.is_rust_tail(c) {
                        tokens.push(";".into());
                    }
                    out.push(Stmt {
                        lines: (0, 0),
                        tokens,
                        shape: shape_of(c),
                    });
                }
            } else if node.kind() == "arrow_function"
                && node
                    .child_by_field_name("body")
                    .is_some_and(|b| b.id() == c.id())
                && c.kind() != "statement_block"
            {
                // expression-bodied arrow function: the body expression acts as a statement
                let mut tokens = Vec::new();
                self.norm_tokens(c, &mut tokens, true);
                out.push(Stmt {
                    lines: (0, 0),
                    tokens,
                    shape: vec!["return".into(), shape_of(c).join(">")],
                });
            }
            // tokens of a compound statement are its header only, so its lines are too
            let header = (
                c.start_position().row as u32 + 1,
                match c
                    .child_by_field_name("body")
                    .or_else(|| c.child_by_field_name("consequence"))
                {
                    Some(b) if b.start_position().row > c.start_position().row => {
                        b.start_position().row as u32
                    }
                    Some(_) => c.start_position().row as u32 + 1,
                    None => c.end_position().row as u32 + 1,
                },
            );
            for st in &mut out[first..] {
                if st.lines == (0, 0) {
                    st.lines = header;
                }
            }
            self.statements(c, out);
            i += 1;
        }
    }

    /// Python `x = [e for ...]` / `return [e for ...]` as the statements of the equivalent loop.
    fn comprehension_stmts(&self, c: Node, out: &mut Vec<Stmt>) -> bool {
        if self.lang != Lang::Python {
            return false;
        }
        let is_comp = |k: &str| {
            matches!(
                k,
                "list_comprehension" | "set_comprehension" | "dictionary_comprehension"
            )
        };
        let (target, comp, is_return) = match c.kind() {
            "expression_statement" => {
                let Some(a) = c.named_child(0).filter(|a| a.kind() == "assignment") else {
                    return false;
                };
                let (Some(l), Some(r)) = (
                    a.child_by_field_name("left"),
                    a.child_by_field_name("right"),
                ) else {
                    return false;
                };
                (Some(l), r, false)
            }
            "return_statement" => {
                let Some(e) = c.named_child(0) else {
                    return false;
                };
                (None, e, true)
            }
            _ => return false,
        };
        if !is_comp(comp.kind()) {
            return false;
        }
        let mut tokens = Vec::new();
        match target {
            Some(l) => self.norm_tokens(l, &mut tokens, true),
            None => tokens.push("ID".into()),
        }
        tokens.extend(["=", "[", "]"].map(String::from));
        out.push(Stmt {
            lines: (0, 0),
            tokens,
            shape: ["expression_statement", "assignment", "list"]
                .map(String::from)
                .to_vec(),
        });
        for i in 0..comp.child_count() {
            let Some(cl) = comp.child(i) else { continue };
            let mut tokens = Vec::new();
            let mut shape;
            match cl.kind() {
                "for_in_clause" => {
                    self.for_header(cl, &mut tokens);
                    shape = vec!["for_statement".to_string()];
                    shape.extend(
                        cl.child_by_field_name("right")
                            .map(shape_of)
                            .unwrap_or_default()
                            .into_iter()
                            .take(3),
                    );
                }
                "if_clause" => {
                    self.if_header(cl, &mut tokens);
                    shape = vec!["if_statement".to_string()];
                    shape.extend(
                        cl.named_child(0)
                            .map(shape_of)
                            .unwrap_or_default()
                            .into_iter()
                            .take(3),
                    );
                }
                _ => continue,
            }
            out.push(Stmt {
                lines: (0, 0),
                tokens,
                shape,
            });
        }
        if let Some(body) = comp.child_by_field_name("body") {
            let mut tokens = Vec::new();
            self.append_stmt(comp.kind(), body, &mut tokens);
            out.push(Stmt {
                lines: (0, 0),
                tokens,
                shape: ["expression_statement", "call", "attribute"]
                    .map(String::from)
                    .to_vec(),
            });
        }
        if is_return {
            out.push(Stmt {
                lines: (0, 0),
                tokens: vec!["return".into(), "ID".into()],
                shape: vec!["return_statement".into()],
            });
        }
        true
    }

    // ---- features (API names, literals, node-kind histogram) ---------------------------------

    fn collect_features(&self, node: Node, f: &mut Features) {
        let kind = node.kind();
        if self.is_ignored(node) {
            return;
        }
        if self.lang == Lang::Sql && self.sql_features(node, f) {
            return;
        }
        match kind {
            "macro_invocation" => {
                if let Some(m) = node.child_by_field_name("macro") {
                    let m = m.child_by_field_name("name").unwrap_or(m);
                    let n = self.text(m).to_lowercase();
                    f.api.insert(n.clone());
                    f.callees.insert(n);
                }
            }
            "call" | "call_expression" | "invocation_expression" => {
                if let Some(func) = node.child_by_field_name("function") {
                    if let Some(n) = callee_name(func, self.src) {
                        let n = n.to_lowercase();
                        f.api.insert(n.clone());
                        f.callees.insert(n);
                    }
                }
            }
            "attribute" | "member_expression" | "member_access_expression" | "field_expression" => {
                let field = match kind {
                    "attribute" => "attribute",
                    "member_access_expression" => "name",
                    "field_expression" => "field",
                    _ => "property",
                };
                if let Some(a) = node.child_by_field_name(field) {
                    f.api.insert(self.text(a).to_lowercase());
                }
            }
            "string"
            | "template_string"
            | "string_literal"
            | "concatenated_string"
            | "verbatim_string_literal"
            | "raw_string_literal"
            | "char_literal" => {
                let t = self.text(node);
                let t = t.trim_matches(|c| c == '"' || c == '\'' || c == '`');
                if !t.is_empty() && t.len() <= 24 && !t.contains('{') {
                    f.literals.insert(t.to_lowercase());
                }
                return;
            }
            "integer" | "float" | "number" | "integer_literal" | "real_literal"
            | "float_literal" => {
                let t = self.text(node);
                if !matches!(t.as_str(), "0" | "1" | "2" | "-1") {
                    f.literals.insert(t);
                }
                return;
            }
            _ => {}
        }
        if node.child_count() == 0 {
            return;
        }
        // comprehensions count as the loop/branch nodes of their expanded form
        match kind {
            "list_comprehension"
            | "set_comprehension"
            | "dictionary_comprehension"
            | "generator_expression" => {}
            "for_in_clause" => *f.kinds.entry("for_statement".into()).or_insert(0) += 1,
            "if_clause" => *f.kinds.entry("if_statement".into()).or_insert(0) += 1,
            _ if node.is_named() => *f.kinds.entry(kind.to_string()).or_insert(0) += 1,
            _ => {}
        }
        for i in 0..node.child_count() {
            if let Some(c) = node.child(i) {
                self.collect_features(c, f);
            }
        }
    }
}

const TYPE_KINDS: &[&str] = &[
    "comment",
    // Rust comments
    "line_comment",
    "block_comment",
    // TypeScript type-level syntax
    "type_annotation",
    "type_parameters",
    "type_arguments",
    "type_predicate_annotation",
    "asserts_annotation",
    // C# type-level syntax
    "type_argument_list",
    "type_parameter_list",
    "type_parameter_constraints_clause",
    "nullable_type",
    "modifier",
    "predefined_type",
    // Python annotations
    "type",
    "type_parameter",
];

/// Operator/keyword spellings that mean the same across (and within) the supported languages.
fn norm_leaf(kind: &str) -> &str {
    match kind {
        "===" => "==",
        "!==" => "!=",
        "is" => "==",
        "and" => "&&",
        "or" => "||",
        "not" => "!",
        "none" => "null",
        "var" | "const" => "let",
        other => other,
    }
}

struct Stmt {
    /// 1-based inclusive source lines of the statement the entry was derived from.
    lines: (u32, u32),
    tokens: Vec<String>,
    /// Coarse kind path, e.g. [expression_statement, assignment, call].
    shape: Vec<String>,
}

fn hash_of<T: std::hash::Hash + ?Sized>(t: &T) -> u64 {
    use std::hash::Hasher;
    let mut h = std::collections::hash_map::DefaultHasher::new();
    t.hash(&mut h);
    h.finish()
}

/// Kind path of a statement, following the most informative child (skipping bare identifiers,
/// comments and blocks) up to three levels deep.
fn shape_of(node: Node) -> Vec<String> {
    let mut path = vec![node.kind().to_string()];
    let mut cur = node;
    for _ in 0..3 {
        let next = ["right", "value", "argument", "condition"]
            .iter()
            .find_map(|f| cur.child_by_field_name(f))
            .or_else(|| {
                (0..cur.named_child_count())
                    .filter_map(|i| cur.named_child(i as u32))
                    .find(|c| {
                        !matches!(
                            c.kind(),
                            "identifier" | "comment" | "block" | "statement_block"
                        )
                    })
            });
        match next {
            Some(n) if !matches!(n.kind(), "block" | "statement_block") => {
                path.push(n.kind().to_string());
                cur = n;
            }
            _ => break,
        }
    }
    path
}

/// `const x = ...` / `export const x = ...` directly at the top level of a TS/JS file.
fn is_module_level(declarator: Node) -> bool {
    let Some(decl) = declarator
        .parent()
        .filter(|d| d.kind() == "lexical_declaration")
    else {
        return false;
    };
    let Some(up) = decl.parent() else {
        return false;
    };
    up.kind() == "program"
        || (up.kind() == "export_statement" && up.parent().is_some_and(|p| p.kind() == "program"))
}

fn is_test_path(file: &str) -> bool {
    let f = file.replace('\\', "/");
    let base = f.rsplit('/').next().unwrap_or(&f);
    f.split('/').any(|c| {
        matches!(c, "tests" | "test" | "__tests__" | "e2e" | "spec")
            || c.ends_with(".Tests")
            || c.ends_with(".Test")
    }) || base.ends_with("Tests.cs")
        || base.ends_with("Test.cs")
        || base.ends_with("Spec.cs")
        || base.ends_with("_test.rs")
        || base == "tests.rs"
        || base.starts_with("test_")
        || base == "conftest.py"
        || base.ends_with("_test.py")
        || [".test.", ".spec."].iter().any(|m| base.contains(m))
}

fn is_boilerplate(name: &str) -> bool {
    (name.starts_with("__") && name.ends_with("__")) || name == "constructor"
}

fn is_docstring(node: Node) -> bool {
    node.named_child_count() == 1 && node.named_child(0).is_some_and(|c| c.kind() == "string")
}

/// The next child of `node` after index `i` that is not a (Rust) comment, with its index.
fn next_code(node: Node, i: u32) -> Option<(u32, Node)> {
    (i + 1..node.child_count())
        .filter_map(|j| node.child(j).map(|c| (j, c)))
        .find(|(_, c)| !is_rust_comment(*c))
}

fn is_rust_comment(n: Node) -> bool {
    matches!(n.kind(), "line_comment" | "block_comment")
}

fn callee_name(f: Node, src: &[u8]) -> Option<String> {
    let text = |n: Node| n.utf8_text(src).ok().map(str::to_string);
    match f.kind() {
        "identifier" | "property_identifier" => text(f),
        "attribute" => f.child_by_field_name("attribute").and_then(text),
        "member_access_expression" => f.child_by_field_name("name").and_then(text),
        "member_expression" => f.child_by_field_name("property").and_then(text),
        // Rust: `foo::bar(..)`, `x.method(..)`, `parse::<T>(..)`
        "scoped_identifier" => f.child_by_field_name("name").and_then(text),
        "field_expression" => f.child_by_field_name("field").and_then(text),
        "generic_function" => f
            .child_by_field_name("function")
            .and_then(|g| callee_name(g, src)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn attribute_reads_inside_functions_are_not_script_noise() {
        let f = |src: &str| extract_file_unit("a.py", Lang::Python, src).unwrap().tokens;
        let with_read =
            f("def f(o):\n    x = o.val\n    y = x * 2\n    return y + 1\nprint(f(1))\n");
        let without = f("def f(o):\n    y = o * 2\n    return y + 1\nprint(f(1))\n");
        assert_ne!(
            with_read, without,
            "x = o.val is real code inside a function"
        );
        // the module-level alias is still ignored
        let alias = f("import sys\ninput = sys.stdin.readline\nn = int(input())\nprint(n)\n");
        assert_eq!(alias, f("n = int(input())\nprint(n)\n"));
    }

    #[test]
    fn plain_sql_queries_are_named_like_their_file() {
        let name = |file: &str, src: &str| extract_units(file, Lang::Sql, src).remove(0).name;
        assert_eq!(
            name("report/sales_by_region.sql", "select a from t;"),
            "sales_by_region"
        );
        assert_eq!(
            name("v.sql", "create view customer_totals as select 1;"),
            "customer_totals"
        );
        assert_ne!(
            name("a.sql", "select a from t;"),
            name("b.sql", "select a from t;")
        );
    }

    #[test]
    fn main_guard_with_else_or_negation_is_not_inlined_and_strings_keep_their_text() {
        let f = |src: &str| extract_file_unit("a.py", Lang::Python, src).unwrap().tokens;
        let flat = f("a = int(input())\nprint(a)\n");
        let with_else = f("def main():\n    a = int(input())\n    print(a)\n\nif __name__ == '__main__':\n    main()\nelse:\n    z = foo(1)\n    bar(z)\n");
        assert_ne!(flat, with_else, "the else branch must survive");
        let negated = f("def main():\n    a = int(input())\n    print(a)\n\nif __name__ != '__main__':\n    main()\n");
        assert_ne!(flat, negated);
        // a multi-line string inside main() keeps its continuation lines
        let s = f("def main():\n    s = \"\"\"abc\ndefgh\nij\"\"\"\n    print(s)\nmain()\n");
        assert_eq!(s, f("s = \"\"\"abc\ndefgh\nij\"\"\"\nprint(s)\n"));
    }

    #[test]
    fn deeply_nested_input_does_not_overflow_the_stack() {
        let depth = 30_000;
        let sql = format!("select {}1{} from t;", "(".repeat(depth), ")".repeat(depth));
        let _ = extract_units("deep.sql", Lang::Sql, &sql);
        let py = format!("x = {}1{}\n", "(".repeat(depth), ")".repeat(depth));
        let _ = extract_units("deep.py", Lang::Python, &py);
    }

    #[test]
    fn a_compound_statement_spans_only_its_header() {
        let u = extract_units(
            "a.py",
            Lang::Python,
            "def f(x):\n    if x and x > 1:\n        a = 1\n        b = 2\n    return x\n",
        )
        .remove(0);
        let header = u
            .frag
            .iter()
            .find(|s| s.start == 2)
            .expect("the if statement");
        assert_eq!(
            header.end, 2,
            "the body lines belong to the statements inside it"
        );
    }

    #[test]
    fn react_components_in_plain_js_files_are_parsed() {
        let path = std::path::Path::new("Card.js");
        let lang = Lang::from_path(path).unwrap();
        let src = "export function Card(props) { const t = props.title; return <div>{t}</div>; }\n";
        assert_eq!(extract_units("Card.js", lang, src).len(), 1);
    }

    #[test]
    fn python_script_noise_is_ignored_in_file_units() {
        let f = |src: &str| extract_file_unit("a.py", Lang::Python, src).unwrap().tokens;
        let plain = f("n = int(input())\nprint(n)\n");
        let noisy = f("import sys\nsys.setrecursionlimit(10**6)\ninput = sys.stdin.readline\nn = int(input())\nprint(n)\n");
        assert_eq!(plain, noisy);
    }

    #[test]
    fn python_main_wrapper_equals_top_level_code() {
        let f = |src: &str| extract_file_unit("a.py", Lang::Python, src).unwrap().tokens;
        let flat = f("n = int(input())\nprint(n * 2)\n");
        let wrapped = f("def main():\n    n = int(input())\n    print(n * 2)\n\nif __name__ == '__main__':\n    main()\n");
        let called = f("def solve():\n    n = int(input())\n    print(n * 2)\n\nsolve()\n");
        assert_eq!(flat, wrapped);
        assert_eq!(flat, called);
        // functions with parameters or used twice are real functions, not entry points
        assert_ne!(flat, f("def main(x):\n    print(x)\n\nmain(1)\n"));
        assert_ne!(
            flat,
            f("def main():\n    n = int(input())\n    print(n * 2)\n\nmain()\nmain()\n")
        );
    }

    #[test]
    fn sql_ignores_case_aliases_and_formatting_but_not_tables() {
        let f = |src: &str| extract_file_unit("q.sql", Lang::Sql, src).unwrap().tokens;
        let a = f("SELECT o.id, SUM(i.amt) AS total FROM orders o JOIN items i ON o.id = i.oid WHERE o.status = 'x' GROUP BY o.id;");
        let b = f("select\n  a.id,\n  sum(b.amt) as t\nfrom orders a\njoin items b on a.id = b.oid\nwhere a.status = 'y'\ngroup by a.id");
        assert_eq!(a, b);
        let c = f("SELECT o.id, SUM(i.amt) AS total FROM invoices o JOIN items i ON o.id = i.oid WHERE o.status = 'x' GROUP BY o.id;");
        assert_ne!(a, c);
        let u = extract_units(
            "q.sql",
            Lang::Sql,
            "SELECT 1 FROM t;\nCREATE VIEW v AS SELECT a FROM t;",
        );
        assert_eq!(u.len(), 2);
        assert_eq!(u[1].name, "v");
    }

    #[test]
    fn file_unit_ignores_unused_helpers_and_imports() {
        let core = "def main():\n    s = input()\n    print(s[::-1])\n\nmain()\n";
        let noisy = format!(
            "import math\nfrom heapq import heappush\n\ndef gcd(a, b):\n    return a if not b else gcd(b, a % b)\n\n\
             def lcm(a, b):\n    return a * b // gcd(a, b)\n\n{core}"
        );
        let a = extract_file_unit("a.py", Lang::Python, core).unwrap();
        let b = extract_file_unit("b.py", Lang::Python, &noisy).unwrap();
        assert_eq!(a.tokens, b.tokens);
        // helpers that are used stay
        let used = "def f(x):\n    return x + 1\n\nprint(f(2))\n";
        let u = extract_file_unit("c.py", Lang::Python, used).unwrap();
        assert!(u.tokens.len() > 8);
        let js = "import fs from 'fs';\nconst unused = () => 1;\nconsole.log(2);\n";
        let j = extract_file_unit("a.js", Lang::TypeScript, js).unwrap();
        let j2 = extract_file_unit("b.js", Lang::TypeScript, "console.log(2);\n").unwrap();
        assert_eq!(j.tokens, j2.tokens);
    }

    use super::*;

    #[test]
    fn python_functions_methods_and_classes() {
        let src = "def f(a: int) -> int:\n    \"\"\"doc\"\"\"\n    return g(a) + 1\n\nclass C:\n    def m(self):\n        return 2\n";
        let u = extract_units("x.py", Lang::Python, src);
        let names: Vec<_> = u
            .iter()
            .map(|u| (u.kind.as_str(), u.name.as_str()))
            .collect();
        assert_eq!(names, [("function", "f"), ("class", "C"), ("method", "m")]);
        assert!(u[0].callees.contains("g"));
        // docstring and annotations are dropped
        assert!(!u[0].tokens.iter().any(|t| t == "STR"));
    }

    #[test]
    fn typescript_arrow_and_class() {
        let src =
            "export const f = (a: number): number => g(a) + 1;\nexport class K { m(): void {} }\n";
        let u = extract_units("x.ts", Lang::TypeScript, src);
        let names: Vec<_> = u
            .iter()
            .map(|u| (u.kind.as_str(), u.name.as_str()))
            .collect();
        assert_eq!(names, [("function", "f"), ("class", "K"), ("method", "m")]);
    }

    #[test]
    fn csharp_skips_interfaces_and_keeps_logic_properties() {
        let src = "interface I { int Foo(int x); }\nenum E { A, B }\nclass P { public int X { get { return Compute(); } } }\nclass Q { public int X { get; set; } }\n";
        let u = extract_units("p.cs", Lang::CSharp, src);
        let n: Vec<_> = u.iter().map(|x| (x.name.as_str(), x.boilerplate)).collect();
        assert_eq!(n, [("P", false), ("Q", true)]);
    }

    #[test]
    fn csharp_classes_methods_and_normalization() {
        let src = "namespace N {\n  public class Calc {\n    public int Add(int a, int b) {\n      Console.WriteLine(\"x\");\n      return Helper(a) + b;\n    }\n    public Calc() { }\n  }\n  public record Dto(int Id);\n}\n";
        let u = extract_units("Calc.cs", Lang::CSharp, src);
        let names: Vec<_> = u
            .iter()
            .map(|x| (x.kind.as_str(), x.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("class", "Calc"),
                ("method", "Add"),
                ("method", "constructor"),
                ("class", "Dto")
            ]
        );
        let add = &u[1];
        assert!(add.callees.contains("helper") && !add.callees.contains("writeline"));
        let renamed = "class Other {\n int Plus(int x, int y) {\n return Foo(x) + y;\n }\n}\n";
        let b = extract_units("o.cs", Lang::CSharp, renamed);
        assert_eq!(add.tokens, b[1].tokens);
        assert!(u[2].boilerplate);
    }

    fn rs_toks(src: &str) -> Vec<String> {
        extract_units("x.rs", Lang::Rust, src).remove(0).tokens
    }

    #[test]
    fn rust_functions_impls_and_traits() {
        let src = "use std::fmt;\n\
            pub struct P { x: i32 }\n\
            pub enum E { A, B }\n\
            impl P {\n    pub fn total(&self, items: &[i32]) -> i32 {\n        let mut sum = 0;\n        for i in items { sum += i; }\n        sum\n    }\n}\n\
            impl fmt::Display for P {\n    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result { write!(f, \"{}\", self.x) }\n}\n\
            trait T { fn sig(&self); fn dflt(&self) -> i32 { 1 } }\n\
            mod inner { pub fn nested() -> i32 { 2 } }\n\
            fn free() {}\n";
        let u = extract_units("p.rs", Lang::Rust, src);
        let names: Vec<_> = u
            .iter()
            .map(|x| (x.kind.as_str(), x.name.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("class", "P"),
                ("method", "total"),
                ("class", "P"),
                ("method", "fmt"),
                ("function", "dflt"),
                ("function", "nested"),
                ("function", "free"),
            ]
        );
        // Display impl and its method are derive-like boilerplate, inherent methods are not
        assert!(!u[0].boilerplate && !u[1].boilerplate);
        assert!(u[2].boilerplate && u[3].boilerplate);
    }

    #[test]
    fn rust_renames_types_and_debug_output_do_not_matter() {
        let a = "fn total(items: &[i32]) -> i32 {\n    let mut sum: i32 = 0;\n    for item in items {\n        if *item > 0 {\n            sum += item;\n        }\n    }\n    sum\n}\n";
        let b = "pub fn summe<'a>(values: &'a [u64]) -> u64 {\n    let mut acc = 0;\n    println!(\"start {}\", acc);\n    for v in values {\n        if *v > 0 {\n            acc = acc + v;\n        }\n    }\n    log::info!(\"done\");\n    return acc;\n}\n";
        assert_eq!(rs_toks(a), rs_toks(b));
        assert!(extract_units("a.rs", Lang::Rust, b)[0].callees.is_empty());
        let c = "fn other(items: &[i32]) -> i32 {\n    items.iter().map(|x| x * 2).sum()\n}\n";
        assert_ne!(rs_toks(a), rs_toks(c));
    }

    #[test]
    fn rust_temp_variable_before_tail_reads_like_returning_the_value() {
        let temp = "fn f(x: i32) -> i32 {\n    let r = helper(x) + 1;\n    r\n}\n";
        let temp_ret = "fn f(x: i32) -> i32 {\n    let r = helper(x) + 1;\n    return r;\n}\n";
        let direct = "fn f(x: i32) -> i32 {\n    helper(x) + 1\n}\n";
        assert_eq!(rs_toks(temp), rs_toks(direct));
        assert_eq!(rs_toks(temp_ret), rs_toks(direct));
    }

    #[test]
    fn rust_review_regressions() {
        // comments (line/block, also after the tail expression) are ignored
        let plain = "fn f(x: i32) -> i32 {\n    let y = g(x);\n    y + 1\n}\n";
        let commented =
            "fn f(x: i32) -> i32 {\n    // note\n    let y = g(x); /* c */\n    y + 1 // tail\n}\n";
        assert_eq!(rs_toks(plain), rs_toks(commented));
        // explicit return without semicolon equals tail expression and `return x;`
        let tail = "fn f() -> i32 { 42 }\n";
        assert_eq!(rs_toks(tail), rs_toks("fn f() -> i32 { return 42 }\n"));
        assert_eq!(rs_toks(tail), rs_toks("fn f() -> i32 { return 42; }\n"));
        let temp = "fn f() -> i32 { let r = h(); return r }\n";
        assert_eq!(rs_toks(temp), rs_toks("fn f() -> i32 { h() }\n"));
        // brace-delimited debug macros are dropped
        let a = "fn f() {\n    work();\n}\n";
        let b = "fn f() {\n    println!{\"debug\"}\n    work();\n}\n";
        assert_eq!(rs_toks(a), rs_toks(b));
        assert!(extract_units("b.rs", Lang::Rust, b)[0].callees.len() == 1);
        // qualified generic trait impls are boilerplate
        let imp = "impl std::convert::From<In> for Out {\n    fn from(i: In) -> Out { Out { v: i.v } }\n}\n";
        let u = extract_units("c.rs", Lang::Rust, imp);
        assert!(
            u.iter().all(|x| x.boilerplate),
            "{:?}",
            u.iter().map(|x| &x.name).collect::<Vec<_>>()
        );
        // `#[tokio::test(..)]` and attributes separated by comments mark test code
        let t = "#[tokio::test(flavor = \"current_thread\")]\nasync fn runs() {}\n#[test]\n// why\nfn adds() {}\n";
        assert!(extract_units("src/lib.rs", Lang::Rust, t)
            .iter()
            .all(|x| x.is_test));
    }

    #[test]
    fn rust_review2_regressions() {
        // comments mentioning #[test] do not make code test code; cfg(test) impls do
        let src = "// #[test] and cfg(test) in a comment\nfn real() {}\n#[cfg(test)]\nimpl Foo {\n    fn helper() {}\n}\n";
        let flags: Vec<_> = extract_units("src/lib.rs", Lang::Rust, src)
            .iter()
            .map(|x| (x.name.clone(), x.is_test))
            .collect();
        assert_eq!(
            flags,
            [
                ("real".to_string(), false),
                ("Foo".into(), true),
                ("helper".into(), true)
            ]
        );
        // a returned dbg!(..) followed by a comment is still the returned value
        let with = "fn f() -> i32 { dbg!(calc()) /* note */ }\n";
        let without = "fn f() -> i32 { dbg!(calc()) }\n";
        assert_eq!(rs_toks(with), rs_toks(without));
        // FromStr parsers carry logic and are not boilerplate
        let imp =
            "impl FromStr for P {\n    fn from_str(s: &str) -> Self { P { v: s.len() } }\n}\n";
        assert!(extract_units("p.rs", Lang::Rust, imp)
            .iter()
            .all(|x| !x.boilerplate));
    }

    #[test]
    fn rust_test_attributes_are_read_structurally() {
        let src = "#[doc = \"See #[test]\"]\nfn a() {}\n#[ test ]\nfn b() {}\n#[cfg(all(test, unix))]\nfn c() {}\n#[cfg(not(test))]\nfn d() {}\n#[cfg(feature = \"test\")]\nfn e() {}\n";
        let flags: Vec<_> = extract_units("src/lib.rs", Lang::Rust, src)
            .iter()
            .map(|x| (x.name.clone(), x.is_test))
            .collect();
        let want = [
            ("a", false),
            ("b", true),
            ("c", true),
            ("d", false),
            ("e", false),
        ];
        assert_eq!(flags, want.map(|(n, t)| (n.to_string(), t)));
    }

    #[test]
    fn rust_review4_regressions() {
        // cfg predicates are evaluated, not scanned
        let src = "#[cfg(any(test, feature = \"x\"))]\nfn a() {}\n#[cfg(all(test, not(windows)))]\nfn b() {}\n#[cfg(any(test, all(test, unix)))]\nfn c() {}\n#[cfg(all(unix, not(test)))]\nfn d() {}\n";
        let flags: Vec<_> = extract_units("src/lib.rs", Lang::Rust, src)
            .iter()
            .map(|x| (x.name.clone(), x.is_test))
            .collect();
        let want = [("a", false), ("b", true), ("c", true), ("d", false)];
        assert_eq!(flags, want.map(|(n, t)| (n.to_string(), t)));
        // inner `#![cfg(test)]` marks a whole file or module
        let file = "#![cfg(test)]\nfn a() {}\nmod m {\n    fn b() {}\n}\n";
        assert!(extract_units("src/checks.rs", Lang::Rust, file)
            .iter()
            .all(|x| x.is_test));
        let module = "fn a() {}\nmod m {\n    #![cfg(test)]\n    fn b() {}\n}\n";
        let flags: Vec<_> = extract_units("src/x.rs", Lang::Rust, module)
            .iter()
            .map(|x| (x.name.clone(), x.is_test))
            .collect();
        assert_eq!(flags, [("a".to_string(), false), ("b".into(), true)]);
        // a comment between a temp variable and its return does not block the folding
        let folded = "fn f() -> i32 { let r = h(); r }\n";
        let commented = "fn f() -> i32 {\n    let r = h();\n    /* explanation */\n    r\n}\n";
        assert_eq!(rs_toks(folded), rs_toks(commented));
        let u = extract_units("f.rs", Lang::Rust, commented);
        assert_eq!(u[0].frag.len(), 1);
    }

    #[test]
    fn rust_review_final_regressions() {
        let a = "fn f(v: bool) {\n    if v {\n        work();\n    }\n}\n";
        let b = "fn f(v: bool) {\n    if v {\n        println!(\"x\")\n        ;\n        work();\n    }\n}\n";
        let c = "fn f(v: bool) {\n    if v {\n        work();\n        println!(\"x\")\n    }\n}\n";
        assert_eq!(rs_toks(a), rs_toks(b));
        assert_eq!(rs_toks(a), rs_toks(c));
        let ok = "fn f(r: R) { match r { Ok(v) => g(v), _ => h() } }\n";
        assert!(
            rs_toks(ok).len() > rs_toks("fn f(r: R) { match r { v => g(v), _ => h() } }\n").len()
        );
    }

    #[test]
    fn rust_callees_literals_and_macros() {
        let src = "fn f(s: &str) -> usize {\n    let n = s.trim().parse::<usize>().unwrap_or(42);\n    let v = vec![1, 2, 3];\n    util::scale(n, v.len(), 'x', 2.5)\n}\n";
        let u = &extract_units("f.rs", Lang::Rust, src)[0];
        for c in ["trim", "parse", "unwrap_or", "scale", "len", "vec"] {
            assert!(u.callees.contains(c), "{c}: {:?}", u.callees);
        }
        assert!(
            u.literals.contains("42") && u.literals.contains("2.5") && u.literals.contains("x")
        );
    }

    #[test]
    fn rust_test_functions_are_flagged() {
        let src = "fn real() -> i32 { 1 }\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() { assert_eq!(1, 1); }\n    fn helper() -> i32 { 2 }\n}\n#[test]\nfn top() {}\n";
        let u = extract_units("src/lib.rs", Lang::Rust, src);
        let flags: Vec<_> = u.iter().map(|x| (x.name.as_str(), x.is_test)).collect();
        assert_eq!(
            flags,
            [
                ("real", false),
                ("adds", true),
                ("helper", true),
                ("top", true)
            ]
        );
        assert!(extract_units("tests/it.rs", Lang::Rust, "fn a() {}\n")[0].is_test);
    }

    fn toks(src: &str) -> Vec<String> {
        extract_units("x.py", Lang::Python, src).remove(0).tokens
    }

    #[test]
    fn debug_statements_are_dropped() {
        let plain = "def f(x):\n    y = g(x)\n    return y + 1\n";
        let noisy = "def f(x):\n    print(x)\n    logger.info('a')\n    y = g(x)\n    self.log.debug(y)\n    return y + 1\n";
        assert_eq!(toks(plain), toks(noisy));
        let u = extract_units("x.py", Lang::Python, noisy).remove(0);
        assert!(!u.callees.contains("print") && !u.callees.contains("info"));
        assert_eq!(
            extract_units(
                "x.ts",
                Lang::TypeScript,
                "function f(x: number) { console.log(x); return g(x) + 1; }"
            )[0]
            .tokens,
            extract_units(
                "x.ts",
                Lang::TypeScript,
                "function f(x: number) { return g(x) + 1; }"
            )[0]
            .tokens
        );
    }

    #[test]
    fn comprehension_equals_loop() {
        let loop_form = "def f(xs):\n    out = []\n    for x in xs:\n        if x > 0:\n            out.append(x * 2)\n    return out\n";
        let comp = "def f(xs):\n    out = [x * 2 for x in xs if x > 0]\n    return out\n";
        let comp_ret = "def f(xs):\n    return [x * 2 for x in xs if x > 0]\n";
        assert_eq!(toks(loop_form), toks(comp));
        assert_eq!(toks(loop_form), toks(comp_ret));
        // statement-level view agrees too
        let a = extract_units("a.py", Lang::Python, loop_form).remove(0);
        let b = extract_units("b.py", Lang::Python, comp_ret).remove(0);
        assert_eq!(a.stmts_exact, b.stmts_exact);
        assert_eq!(a.shape_seq, b.shape_seq);
    }

    #[test]
    fn augmented_assignment_and_temp_return() {
        assert_eq!(
            toks("def f(x):\n    x += 1\n    y = g(x)\n    return y\n"),
            toks("def f(x):\n    x = x + 1\n    y = g(x)\n    return y\n")
        );
        assert_eq!(
            toks("def f(a, b):\n    r = a + b\n    return r\n"),
            toks("def f(a, b):\n    return a + b\n")
        );
        let ts1 = extract_units(
            "a.ts",
            Lang::TypeScript,
            "function f(a: number) { const r = a * 2; return r; }",
        );
        let ts2 = extract_units(
            "b.ts",
            Lang::TypeScript,
            "function f(a: number) { return a * 2; }",
        );
        assert_eq!(ts1[0].tokens, ts2[0].tokens);
        assert_eq!(ts1[0].shape_seq, ts2[0].shape_seq);
    }

    #[test]
    fn field_only_classes_are_boilerplate_and_tests_are_flagged() {
        let dto = "class Item(BaseModel):\n    id: int\n    name: str\n    price: float = 0.0\n";
        let u = extract_units("x.py", Lang::Python, dto);
        assert!(u[0].boilerplate);
        let logic = "class Item:\n    id: int\n\n    def total(self):\n        return self.id\n";
        assert!(!extract_units("x.py", Lang::Python, logic)[0].boilerplate);
        let t = extract_units(
            "tests/test_a.py",
            Lang::Python,
            "def helper():\n    return 1\n",
        );
        assert!(t[0].is_test);
        assert!(
            !extract_units("src/a.py", Lang::Python, "def helper():\n    return 1\n")[0].is_test
        );
    }

    #[test]
    fn renaming_does_not_change_tokens() {
        let a = extract_units("a.py", Lang::Python, "def f(x):\n    return x + 1\n");
        let b = extract_units(
            "b.py",
            Lang::Python,
            "def other(value):\n    return value + 2\n",
        );
        assert_eq!(a[0].tokens, b[0].tokens);
    }
}
