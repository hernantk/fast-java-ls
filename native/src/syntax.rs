//! tree-sitter helpers: parsing, a file's package and imports, its declared types,
//! zero-allocation child traversal, and a fast lexer-based source scanner for indexing.

use std::cell::RefCell;
use tree_sitter::{Node, Parser, Tree};

thread_local! {
    static PARSER: RefCell<Parser> = RefCell::new({
        let mut p = Parser::new();
        p.set_language(&tree_sitter_java::LANGUAGE.into()).expect("java grammar");
        p
    });
}

pub fn parse(text: &str) -> Tree {
    PARSER.with(|p| p.borrow_mut().parse(text, None)).expect("parse")
}

#[inline]
pub fn text<'a>(n: Node, src: &'a str) -> &'a str {
    &src[n.start_byte()..n.end_byte()]
}

#[inline]
pub fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

#[inline]
pub fn is_comment(kind: &str) -> bool {
    matches!(kind, "line_comment" | "block_comment")
}

/// Zero-allocation iteration over named children excluding comments.
#[inline]
pub fn for_each_named<'t>(n: Node<'t>, mut f: impl FnMut(Node<'t>)) {
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            if ch.is_named() && !is_comment(ch.kind()) {
                f(ch);
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
}

/// First named child excluding comments (zero allocation).
#[inline]
pub fn first_named<'t>(n: Node<'t>) -> Option<Node<'t>> {
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            if ch.is_named() && !is_comment(ch.kind()) {
                return Some(ch);
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

/// Last named child excluding comments (zero allocation).
#[inline]
pub fn last_named<'t>(n: Node<'t>) -> Option<Node<'t>> {
    let mut c = n.walk();
    let mut last = None;
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            if ch.is_named() && !is_comment(ch.kind()) {
                last = Some(ch);
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    last
}

/// Find first named child matching predicate (excluding comments, zero allocation).
#[inline]
pub fn find_named<'t>(n: Node<'t>, mut pred: impl FnMut(Node<'t>) -> bool) -> Option<Node<'t>> {
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            if ch.is_named() && !is_comment(ch.kind()) && pred(ch) {
                return Some(ch);
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    None
}

/// Count named children excluding comments (zero allocation).
#[inline]
pub fn named_count(n: Node<'_>) -> usize {
    let mut count = 0;
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            if ch.is_named() && !is_comment(ch.kind()) {
                count += 1;
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    count
}

/// Whether any direct child (named or unnamed) has `kind` (zero allocation).
#[inline]
pub fn has_child_kind(n: Node<'_>, kind: &str) -> bool {
    let mut c = n.walk();
    if c.goto_first_child() {
        loop {
            if c.node().kind() == kind {
                return true;
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    false
}

/// Named children without comments: a comment between arguments is not an argument.
pub fn named_children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut out = Vec::with_capacity(n.named_child_count());
    for_each_named(n, |ch| out.push(ch));
    out
}

#[inline]
pub fn is_type_decl(kind: &str) -> bool {
    matches!(kind, "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration")
}

/// Code without whitespace or comments: `java.util . List` -> `java.util.List`.
pub fn compact(s: &str) -> String {
    if !s.bytes().any(|b| b.is_ascii_whitespace()) && s.is_ascii() {
        return s.to_string();
    }
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Runs of whitespace as one space: `(int a,   int b)` -> `(int a, int b)`.
pub fn compact_spaces(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for (i, w) in s.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(w);
    }
    out
}

/// What a file's names resolve against.
#[derive(Default, Clone, Debug)]
pub struct FileCtx {
    pub package: String,
    /// `import a.b.C;` as written (dots).
    pub single: Vec<String>,
    /// `import a.b.*;` -> `a.b`.
    pub on_demand: Vec<String>,
    /// `import static a.b.C.m;` -> (`a.b.C`, `m`), `*` for on-demand.
    pub statics: Vec<(String, String)>,
    /// Byte offset where a new import line goes, and whether the file has imports.
    pub import_insert: usize,
    pub has_imports: bool,
    pub has_package: bool,
}

pub fn file_ctx(root: Node, src: &str) -> FileCtx {
    let mut ctx = FileCtx::default();
    for_each_named(root, |c| match c.kind() {
        "package_declaration" => {
            ctx.has_package = true;
            ctx.import_insert = c.end_byte();
            if let Some(n) = find_named(c, |n| matches!(n.kind(), "scoped_identifier" | "identifier")) {
                ctx.package = compact(text(n, src));
            }
        }
        "import_declaration" => {
            ctx.has_imports = true;
            ctx.import_insert = c.end_byte();
            let is_static = has_child_kind(c, "static");
            let star = has_child_kind(c, "asterisk");
            let Some(n) = find_named(c, |n| matches!(n.kind(), "scoped_identifier" | "identifier")) else { return };
            let name = compact(text(n, src));
            match (is_static, star) {
                (false, false) => ctx.single.push(name),
                (false, true) => ctx.on_demand.push(name),
                (true, true) => ctx.statics.push((name, "*".into())),
                (true, false) => {
                    if let Some(i) = name.rfind('.') {
                        ctx.statics.push((name[..i].to_string(), name[i + 1..].to_string()));
                    }
                }
            }
        }
        _ => {}
    });
    ctx
}

/// Binary names of the types a file declares, with their declaration nodes' byte ranges.
pub fn declared_types(root: Node, src: &str, package: &str) -> Vec<(String, usize, usize)> {
    fn walk(n: Node, src: &str, prefix: &str, out: &mut Vec<(String, usize, usize)>) {
        for_each_named(n, |c| {
            if is_type_decl(c.kind()) {
                let Some(name) = field(c, "name") else { return };
                let bin = format!("{prefix}{}", text(name, src));
                out.push((bin.clone(), c.start_byte(), c.end_byte()));
                if let Some(body) = field(c, "body") {
                    let sub_prefix = format!("{bin}$");
                    walk(body, src, &sub_prefix, out);
                    // enum bodies keep members under enum_body_declarations
                    for_each_named(body, |b| {
                        if b.kind() == "enum_body_declarations" {
                            walk(b, src, &sub_prefix, out);
                        }
                    });
                }
            }
        });
    }
    let mut out = Vec::new();
    let prefix = if package.is_empty() { String::new() } else { format!("{package}.") };
    walk(root, src, &prefix, &mut out);
    out
}

/// Fast single-pass lexer scanner for indexing: extracts `(package, declared_binary_names)`
/// without running tree-sitter over method bodies (~20-50x faster than full parsing).
pub fn fast_scan_source(src: &str) -> (String, Vec<String>) {
    let b = src.as_bytes();
    let len = b.len();
    let mut i = 0usize;

    #[inline]
    fn is_id_start(c: u8) -> bool {
        c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80
    }
    #[inline]
    fn is_id_cont(c: u8) -> bool {
        c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
    }

    let skip_ws_comments = |i: &mut usize| {
        while *i < len {
            let c = b[*i];
            if c.is_ascii_whitespace() {
                *i += 1;
            } else if c == b'/' && *i + 1 < len {
                let n = b[*i + 1];
                if n == b'/' {
                    *i += 2;
                    while *i < len && b[*i] != b'\n' {
                        *i += 1;
                    }
                } else if n == b'*' {
                    *i += 2;
                    while *i + 1 < len && !(b[*i] == b'*' && b[*i + 1] == b'/') {
                        *i += 1;
                    }
                    *i = (*i + 2).min(len);
                } else {
                    break;
                }
            } else {
                break;
            }
        }
    };

    let skip_string_or_char = |i: &mut usize| {
        let q = b[*i];
        // Text block """..."""
        if q == b'"' && *i + 2 < len && b[*i + 1] == b'"' && b[*i + 2] == b'"' {
            *i += 3;
            while *i + 2 < len {
                if b[*i] == b'\\' {
                    *i += 2;
                } else if b[*i] == b'"' && b[*i + 1] == b'"' && b[*i + 2] == b'"' {
                    *i += 3;
                    return;
                } else {
                    *i += 1;
                }
            }
            *i = len;
            return;
        }
        *i += 1;
        while *i < len {
            let c = b[*i];
            if c == b'\\' {
                *i = (*i + 2).min(len);
            } else if c == q {
                *i += 1;
                return;
            } else {
                *i += 1;
            }
        }
    };

    let skip_balanced = |i: &mut usize, open: u8, close: u8| {
        let mut depth = 0i32;
        while *i < len {
            skip_ws_comments(i);
            if *i >= len {
                break;
            }
            let c = b[*i];
            if c == b'"' || c == b'\'' {
                skip_string_or_char(i);
            } else if c == open {
                depth += 1;
                *i += 1;
            } else if c == close {
                depth -= 1;
                *i += 1;
                if depth <= 0 {
                    break;
                }
            } else {
                *i += 1;
            }
        }
    };

    let read_ident = |i: &mut usize| -> &str {
        let s = *i;
        while *i < len && is_id_cont(b[*i]) {
            *i += 1;
        }
        &src[s..*i]
    };

    let mut package = String::new();
    let mut declared = Vec::with_capacity(4);
    // Stack of open type bodies: (binary_name, is_enum, in_enum_constants)
    let mut stack: Vec<(String, bool, bool)> = Vec::new();
    let mut pending_type: Option<(String, bool)> = None;
    let mut prev_was_dot = false;
    let mut prev_was_at = false;
    let mut in_field_init = false;

    while i < len {
        skip_ws_comments(&mut i);
        if i >= len {
            break;
        }
        let c = b[i];
        if c == b'"' || c == b'\'' {
            skip_string_or_char(&mut i);
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b'{' {
            if let Some((bin, is_enum)) = pending_type.take() {
                declared.push(bin.clone());
                stack.push((bin, is_enum, is_enum));
                i += 1;
            } else {
                // Method body, initializer block, array init, anonymous class, or enum constant body: skip entirely!
                skip_balanced(&mut i, b'{', b'}');
            }
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b'}' {
            stack.pop();
            pending_type = None;
            in_field_init = false;
            i += 1;
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b'(' {
            skip_balanced(&mut i, b'(', b')');
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b'<' && pending_type.is_some() {
            skip_balanced(&mut i, b'<', b'>');
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b';' {
            pending_type = None;
            in_field_init = false;
            if let Some(top) = stack.last_mut() {
                if top.1 && top.2 {
                    top.2 = false; // past enum constants into enum_body_declarations
                }
            }
            i += 1;
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b'=' {
            if pending_type.is_none() {
                in_field_init = true;
            }
            i += 1;
            prev_was_dot = false;
            prev_was_at = false;
            continue;
        }
        if c == b'.' {
            prev_was_dot = true;
            prev_was_at = false;
            i += 1;
            continue;
        }
        if c == b'@' {
            prev_was_at = true;
            prev_was_dot = false;
            i += 1;
            continue;
        }
        if is_id_start(c) {
            let tok = read_ident(&mut i);
            let was_dot = prev_was_dot;
            let was_at = prev_was_at;
            prev_was_dot = false;
            prev_was_at = false;

            if stack.is_empty() && package.is_empty() && !was_dot && !was_at && tok == "package" {
                let mut pkg = String::new();
                while i < len {
                    skip_ws_comments(&mut i);
                    if i >= len || b[i] == b';' {
                        if i < len {
                            i += 1;
                        }
                        break;
                    }
                    if b[i] == b'.' {
                        pkg.push('.');
                        i += 1;
                    } else if is_id_start(b[i]) {
                        pkg.push_str(read_ident(&mut i));
                    } else {
                        i += 1;
                    }
                }
                package = pkg;
                continue;
            }

            if stack.is_empty() && !was_dot && !was_at && tok == "import" {
                while i < len && b[i] != b';' {
                    if b[i] == b'/' {
                        skip_ws_comments(&mut i);
                    } else {
                        i += 1;
                    }
                }
                if i < len {
                    i += 1;
                }
                continue;
            }

            // Inside enum constants section before `;`, no nested types can be declared.
            if stack.last().map_or(false, |t| t.1 && t.2) {
                continue;
            }
            if in_field_init || was_dot || pending_type.is_some() {
                continue;
            }

            let is_type_kw = match tok {
                "class" | "enum" => !was_at,
                "interface" => true, // both `interface` and `@interface`
                "record" if !was_at => {
                    // Contextual keyword: `record Name` followed by `<` or `(`
                    let mut probe = i;
                    skip_ws_comments(&mut probe);
                    if probe < len && is_id_start(b[probe]) {
                        while probe < len && is_id_cont(b[probe]) {
                            probe += 1;
                        }
                        skip_ws_comments(&mut probe);
                        probe < len && (b[probe] == b'(' || b[probe] == b'<')
                    } else {
                        false
                    }
                }
                _ => false,
            };

            if is_type_kw {
                skip_ws_comments(&mut i);
                if i < len && is_id_start(b[i]) {
                    let name = read_ident(&mut i);
                    let bin = match stack.last() {
                        Some((outer, _, _)) => format!("{outer}${name}"),
                        None if package.is_empty() => name.to_string(),
                        None => format!("{package}.{name}"),
                    };
                    pending_type = Some((bin, tok == "enum"));
                }
            }
            continue;
        }
        prev_was_dot = false;
        prev_was_at = false;
        i += 1;
    }

    (package, declared)
}

/// The innermost node of `kind` around `n` (including `n`).
#[inline]
pub fn ancestor<'t>(n: Node<'t>, pred: impl Fn(&str) -> bool) -> Option<Node<'t>> {
    let mut cur = Some(n);
    while let Some(c) = cur {
        if pred(c.kind()) {
            return Some(c);
        }
        cur = c.parent();
    }
    None
}

/// Modifier keywords and annotation names of a declaration.
pub struct Mods {
    pub keywords: Vec<String>,
    /// (simple or qualified name, arguments text)
    pub annotations: Vec<(String, String)>,
}

impl Mods {
    pub fn has(&self, k: &str) -> bool {
        self.keywords.iter().any(|x| x == k)
    }
    pub fn annotation(&self, simple: &str) -> Option<&str> {
        self.annotations
            .iter()
            .find(|(n, _)| n == simple || n.rsplit('.').next() == Some(simple))
            .map(|(_, a)| a.as_str())
    }
}

/// Fast zero-allocation check for a specific modifier keyword (e.g. `"static"`, `"final"`).
#[inline]
pub fn has_modifier(decl: Node, src: &str, keyword: &str) -> bool {
    let mut c = decl.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            let k = ch.kind();
            if k == "modifiers" {
                let mut mc = ch.walk();
                if mc.goto_first_child() {
                    loop {
                        let m = mc.node();
                        if !matches!(m.kind(), "marker_annotation" | "annotation") && text(m, src) == keyword {
                            return true;
                        }
                        if !mc.goto_next_sibling() {
                            break;
                        }
                    }
                }
                return false;
            }
            if !is_comment(k) {
                return false;
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    false
}

/// Fast zero-allocation check for a specific annotation by simple name (e.g. `"Deprecated"`).
#[inline]
pub fn has_annotation(decl: Node, src: &str, simple: &str) -> bool {
    let mut c = decl.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            let k = ch.kind();
            if k == "modifiers" {
                let mut mc = ch.walk();
                if mc.goto_first_child() {
                    loop {
                        let m = mc.node();
                        if matches!(m.kind(), "marker_annotation" | "annotation") {
                            if let Some(n) = field(m, "name") {
                                let raw = text(n, src);
                                if raw == simple || raw.rsplit('.').next().map(|s| s.trim()) == Some(simple) {
                                    return true;
                                }
                            }
                        }
                        if !mc.goto_next_sibling() {
                            break;
                        }
                    }
                }
                return false;
            }
            if !is_comment(k) {
                return false;
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    false
}

pub fn modifiers(decl: Node, src: &str) -> Mods {
    let mut m = Mods { keywords: Vec::new(), annotations: Vec::new() };
    let mut c = decl.walk();
    if c.goto_first_child() {
        loop {
            let ch = c.node();
            if ch.kind() == "modifiers" {
                let mut mc = ch.walk();
                if mc.goto_first_child() {
                    loop {
                        let k = mc.node();
                        match k.kind() {
                            "marker_annotation" | "annotation" => {
                                let name = field(k, "name").map(|n| compact(text(n, src))).unwrap_or_default();
                                let args = field(k, "arguments").map(|a| text(a, src).to_string()).unwrap_or_default();
                                m.annotations.push((name, args));
                            }
                            _ => m.keywords.push(text(k, src).to_string()),
                        }
                        if !mc.goto_next_sibling() {
                            break;
                        }
                    }
                }
            }
            if !c.goto_next_sibling() {
                break;
            }
        }
    }
    m
}

/// The javadoc right before a declaration (its modifiers included), as plain text.
pub fn javadoc(decl: Node, src: &str) -> Option<String> {
    let mut prev = decl.prev_sibling();
    while let Some(p) = prev {
        if p.kind() == "block_comment" && text(p, src).starts_with("/**") {
            return Some(clean_javadoc(text(p, src)));
        }
        if p.kind() == "line_comment" {
            prev = p.prev_sibling();
            continue;
        }
        break;
    }
    None
}

/// `/** Foo {@code x}.\n * @param a b */` -> markdown-ish text.
pub fn clean_javadoc(c: &str) -> String {
    let body = c.trim_start_matches("/**").trim_end_matches("*/");
    let mut lines = Vec::new();
    for l in body.lines() {
        let t = l.trim_start();
        let t = t.strip_prefix('*').map(|s| s.strip_prefix(' ').unwrap_or(s)).unwrap_or(t);
        lines.push(t.trim_end().to_string());
    }
    let mut s = lines.join("\n").trim().to_string();
    // inline tags
    for (tag, wrap) in [("{@code ", "`"), ("{@literal ", ""), ("{@link ", "`"), ("{@linkplain ", "`"), ("{@value ", "`")] {
        while let Some(i) = s.find(tag) {
            let rest = &s[i + tag.len()..];
            let Some(e) = rest.find('}') else { break };
            let inner = rest[..e].trim().replace('#', ".");
            s = format!("{}{wrap}{inner}{wrap}{}", &s[..i], &rest[e + 1..]);
        }
    }
    // a few HTML tags
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    let mut tag = String::new();
    for ch in s.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let t = tag.trim_start_matches('/').split_whitespace().next().unwrap_or("").to_lowercase();
                match t.as_str() {
                    "p" | "br" => out.push_str("\n\n"),
                    "li" => out.push_str("\n- "),
                    "pre" => out.push_str("\n```\n"),
                    "code" | "tt" => out.push('`'),
                    "b" | "strong" => out.push_str("**"),
                    "em" | "i" => out.push('*'),
                    _ => {}
                }
                tag.clear();
            } else {
                tag.push(ch);
            }
        } else if ch == '<' {
            in_tag = true;
        } else {
            out.push(ch);
        }
    }
    let out = out.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&").replace("&nbsp;", " ");
    // block tags as a list
    let mut res = String::new();
    for l in out.lines() {
        let t = l.trim_start();
        if let Some(rest) = t.strip_prefix("@param ") {
            let mut sp = rest.splitn(2, ' ');
            let n = sp.next().unwrap_or("");
            res.push_str(&format!("\n- `{n}` {}", sp.next().unwrap_or("")));
        } else if let Some(rest) = t.strip_prefix("@return ") {
            res.push_str(&format!("\n- returns {rest}"));
        } else if let Some(rest) = t.strip_prefix("@throws ").or_else(|| t.strip_prefix("@exception ")) {
            res.push_str(&format!("\n- throws {rest}"));
        } else if t.starts_with("@since") || t.starts_with("@see") || t.starts_with("@author") || t.starts_with("@jls") || t.starts_with("@implNote") || t.starts_with("@apiNote") || t.starts_with("@implSpec") {
            res.push_str(&format!("\n\n*{}*", t.trim_start_matches('@')));
        } else {
            res.push('\n');
            res.push_str(l);
        }
    }
    res.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fast_scan_matches_tree_sitter() {
        let samples = [
            r#"
            package com.example.demo;
            import java.util.*;
            @Deprecated
            public class Outer<T extends Comparable<T>> {
                private final Class<?> cls = String.class;
                private final String record = "class Fake {}";
                private final String block = """
                    class AlsoFake {}
                    """;
                Runnable r = new Runnable() {
                    public void run() { class Local {} }
                };
                public static class Inner {
                    interface Deep {}
                }
                public record Pair<A, B>(A first, B second) {
                    public record NestedRec(int x) {}
                }
                public enum Color {
                    RED { void f() { class LocalInEnum {} } },
                    BLUE;
                    public static class EnumHelper {}
                }
                public @interface MyAnno {
                    String value() default "";
                }
                void method() {
                    class LocalClass {}
                    record LocalRec(int a) {}
                }
            }
            "#,
            r#"
            class DefaultPkg {
                void record(int x) {}
                int record = 1;
            }
            "#,
        ];
        for src in samples {
            let tree = parse(src);
            let ctx = file_ctx(tree.root_node(), src);
            let expected: Vec<String> = declared_types(tree.root_node(), src, &ctx.package).into_iter().map(|d| d.0).collect();
            let (pkg, actual) = fast_scan_source(src);
            assert_eq!(pkg, ctx.package);
            assert_eq!(actual, expected);
        }
    }
}
