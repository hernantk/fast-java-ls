//! tree-sitter helpers: parsing, a file's package and imports, its declared types.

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

pub fn text<'a>(n: Node, src: &'a str) -> &'a str {
    &src[n.start_byte()..n.end_byte()]
}

pub fn field<'t>(n: Node<'t>, name: &str) -> Option<Node<'t>> {
    n.child_by_field_name(name)
}

/// Named children without comments: a comment between arguments is not an argument.
pub fn named_children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.named_children(&mut c).filter(|x| !matches!(x.kind(), "line_comment" | "block_comment")).collect()
}

pub fn children<'t>(n: Node<'t>) -> Vec<Node<'t>> {
    let mut c = n.walk();
    n.children(&mut c).collect()
}

pub fn is_type_decl(kind: &str) -> bool {
    matches!(kind, "class_declaration" | "interface_declaration" | "enum_declaration" | "record_declaration" | "annotation_type_declaration")
}

/// Code without whitespace or comments: `java.util . List` -> `java.util.List`.
pub fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Runs of whitespace as one space: `(int a,   int b)` -> `(int a, int b)`.
pub fn compact_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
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
    for c in named_children(root) {
        match c.kind() {
            "package_declaration" => {
                ctx.has_package = true;
                ctx.import_insert = c.end_byte();
                if let Some(n) = named_children(c).into_iter().find(|n| matches!(n.kind(), "scoped_identifier" | "identifier")) {
                    ctx.package = compact(text(n, src));
                }
            }
            "import_declaration" => {
                ctx.has_imports = true;
                ctx.import_insert = c.end_byte();
                let is_static = children(c).iter().any(|k| k.kind() == "static");
                let star = children(c).iter().any(|k| k.kind() == "asterisk");
                let Some(n) = named_children(c).into_iter().find(|n| matches!(n.kind(), "scoped_identifier" | "identifier")) else { continue };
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
        }
    }
    ctx
}

/// Binary names of the types a file declares, with their declaration nodes' byte ranges.
pub fn declared_types(root: Node, src: &str, package: &str) -> Vec<(String, usize, usize)> {
    fn walk(n: Node, src: &str, prefix: &str, out: &mut Vec<(String, usize, usize)>) {
        for c in named_children(n) {
            if is_type_decl(c.kind()) {
                let Some(name) = field(c, "name") else { continue };
                let bin = format!("{prefix}{}", text(name, src));
                out.push((bin.clone(), c.start_byte(), c.end_byte()));
                if let Some(body) = field(c, "body") {
                    walk(body, src, &format!("{bin}$"), out);
                    // enum bodies keep members under enum_body_declarations
                    for b in named_children(body) {
                        if b.kind() == "enum_body_declarations" {
                            walk(b, src, &format!("{bin}$"), out);
                        }
                    }
                }
            }
        }
    }
    let mut out = Vec::new();
    let prefix = if package.is_empty() { String::new() } else { format!("{package}.") };
    walk(root, src, &prefix, &mut out);
    out
}

/// The innermost node of `kind` around `n` (including `n`).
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

pub fn modifiers(decl: Node, src: &str) -> Mods {
    let mut m = Mods { keywords: Vec::new(), annotations: Vec::new() };
    for c in children(decl) {
        if c.kind() != "modifiers" {
            continue;
        }
        for k in children(c) {
            match k.kind() {
                "marker_annotation" | "annotation" => {
                    let name = field(k, "name").map(|n| compact(text(n, src))).unwrap_or_default();
                    let args = field(k, "arguments").map(|a| text(a, src).to_string()).unwrap_or_default();
                    m.annotations.push((name, args));
                }
                _ => m.keywords.push(text(k, src).to_string()),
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
