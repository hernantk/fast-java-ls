//! LSP features on top of the analysis.

use crate::analysis::{acc_has, find_type_decl, ExprTy, MethodEntry, Sym, Unit, World};
use crate::classfile::{ACC_ABSTRACT, ACC_FINAL, ACC_PRIVATE, ACC_PROTECTED, ACC_PUBLIC, ACC_STATIC};
use crate::fast::{fx_map_cap, fx_set, FxHashSet};
use crate::index::Loc;
use crate::model::{self, Kind, Method, Ty};
use crate::syntax::{self, field, find_named, for_each_named};
use crate::text::{self, range_json};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::rc::Rc;
use tree_sitter::Node;

const KEYWORDS: &[&str] = &[
    "abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "continue", "default", "do", "double", "else", "enum", "extends", "final",
    "finally", "float", "for", "if", "implements", "import", "instanceof", "int", "interface", "long", "new", "package", "private", "protected", "public", "return",
    "short", "static", "super", "switch", "synchronized", "this", "throw", "throws", "transient", "try", "void", "volatile", "while", "var", "record", "yield",
    "true", "false", "null",
];

// LSP kinds
const K_METHOD: u32 = 2;
const K_FIELD: u32 = 5;
const K_VAR: u32 = 6;
const K_CLASS: u32 = 7;
const K_INTERFACE: u32 = 8;
const K_MODULE: u32 = 9;
const K_KEYWORD: u32 = 14;
const K_ENUM: u32 = 13;
const K_CONST: u32 = 21;
const K_ENUM_MEMBER: u32 = 20;

/// The identifier node at (or just before) an offset.
pub fn ident_at(u: &Unit, off: usize) -> Option<Node<'_>> {
    let is_ident = |n: &Node| matches!(n.kind(), "identifier" | "type_identifier");
    let a = u.root().descendant_for_byte_range(off, off)?;
    if is_ident(&a) {
        return Some(a);
    }
    if off > 0 {
        let b = u.root().descendant_for_byte_range(off - 1, off - 1)?;
        if is_ident(&b) {
            return Some(b);
        }
    }
    None
}

#[inline]
pub fn pos_offset(u: &Unit, p: &Value) -> usize {
    u.lines.offset(&u.text, text::as_usize(&p["line"]), text::as_usize(&p["character"]))
}

#[inline]
fn range(u: &Unit, s: usize, e: usize) -> Value {
    range_json(&u.lines, &u.text, s, e)
}

// ------------------------------------------------------------------ diagnostics

pub fn diagnostics(w: &World, u: &Unit, check_types: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let root = u.root();
    if root.has_error() {
        let mut stack = Vec::with_capacity(64);
        stack.push(root);
        while let Some(n) = stack.pop() {
            if out.len() > 100 {
                break;
            }
            if n.is_error() {
                let (s, e) = (n.start_byte(), n.end_byte());
                let first_line_end = u.text[s..e].find('\n').map_or(e, |i| s + i);
                out.push(diag(u, s, first_line_end.max(s + 1).min(u.text.len()), "Syntax error", "syntax"));
                continue;
            }
            if n.is_missing() {
                let s = n.start_byte();
                let what = n.kind();
                out.push(diag(u, s.saturating_sub(1), s, &format!("'{what}' expected"), "syntax"));
                continue;
            }
            if !n.has_error() {
                continue;
            }
            let mut c = n.walk();
            if c.goto_first_child() {
                loop {
                    stack.push(c.node());
                    if !c.goto_next_sibling() {
                        break;
                    }
                }
            }
        }
    } else if check_types {
        crate::check::Checker::run_all(w, u, &mut out);
    }
    for (s, e) in crate::check::unused_imports(u) {
        let mut d = crate::check::diag(u, s, e, 4, "fjls.unused.import", "Unused import");
        d["tags"] = json!([1]);
        out.push(d);
    }
    out
}

fn diag(u: &Unit, s: usize, e: usize, msg: &str, code: &str) -> Value {
    crate::check::diag(u, s, e, 1, code, msg)
}

// ------------------------------------------------------------------ code actions

pub fn code_actions(w: &World, u: &Unit, diags: &[Value], only: Option<&Vec<Value>>) -> Vec<Value> {
    let wants = |prefix: &str| only.map_or(true, |o| o.iter().any(|k| k.as_str().map_or(false, |k| k.starts_with(prefix))));
    let mut out = Vec::new();
    if wants("quickfix") {
        let mut seen = fx_set();
        for d in diags {
            let code = d["code"].as_str().unwrap_or("");
            let s = pos_offset(u, &d["range"]["start"]);
            let e = pos_offset(u, &d["range"]["end"]);
            if code.starts_with("compiler.err.cant.resolve") || code == "compiler.err.cant.apply.symbol" {
                let Some(name) = u.text.get(s.min(e)..e.max(s)).map(|x| x.trim().to_string()) else { continue };
                if !name.starts_with(|c: char| c.is_uppercase()) || !name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$') {
                    continue;
                }
                let mut n = 0;
                for fq in import_candidates(w, &name) {
                    if !seen.insert(fq.clone()) {
                        continue;
                    }
                    let dotted = fq.replace('$', ".");
                    out.push(json!({
                        "title": format!("Import '{dotted}'"),
                        "kind": "quickfix",
                        "diagnostics": [d],
                        "isPreferred": n == 0,
                        "edit": {"changes": {u.uri.clone(): [import_edit(u, &dotted)]}}
                    }));
                    n += 1;
                    if n >= 10 {
                        break;
                    }
                }
            } else if code == "fjls.unused.import" {
                out.push(json!({
                    "title": "Remove unused import",
                    "kind": "quickfix",
                    "diagnostics": [d],
                    "edit": {"changes": {u.uri.clone(): [remove_line(u, s, e)]}}
                }));
            }
        }
    }
    if wants("source") {
        let unused = crate::check::unused_imports(u);
        if !unused.is_empty() {
            let edits: Vec<Value> = unused.iter().map(|(s, e)| remove_line(u, *s, *e)).collect();
            out.push(json!({"title": "Remove unused imports", "kind": "source.organizeImports", "edit": {"changes": {u.uri.clone(): edits}}}));
        }
    }
    out
}

/// Deletes `s..e`, with its whole line when nothing else is on it.
fn remove_line(u: &Unit, s: usize, e: usize) -> Value {
    let t = u.text.as_bytes();
    let ls = u.text[..s].rfind('\n').map_or(0, |i| i + 1);
    let mut le = e;
    while le < t.len() && t[le] != b'\n' {
        le += 1;
    }
    if le < t.len() {
        le += 1;
    }
    let only = u.text[ls..s].trim().is_empty();
    let (a, b) = if only { (ls, le) } else { (s, e) };
    json!({"range": range(u, a, b), "newText": ""})
}

fn import_candidates(w: &World, simple: &str) -> Vec<String> {
    let mut c: Vec<String> = w.index.by_simple.get(simple).cloned().unwrap_or_default();
    let rank = |b: &str| -> u8 {
        if matches!(w.index.classes.get(b), Some(Loc::Source(_))) {
            0
        } else if b.starts_with("java.") {
            1
        } else if b.starts_with("javax.") || b.starts_with("jakarta.") {
            2
        } else if b.starts_with("sun.") || b.starts_with("com.sun.") || b.contains(".internal.") || b.contains(".impl.") {
            4
        } else {
            3
        }
    };
    c.sort_unstable_by(|a, b| rank(a).cmp(&rank(b)).then_with(|| a.cmp(b)));
    c.truncate(20);
    c
}

pub fn import_edit(u: &Unit, dotted: &str) -> Value {
    let at = u.ctx.import_insert;
    let new_text = if u.ctx.has_imports {
        format!("\nimport {dotted};")
    } else if u.ctx.has_package {
        format!("\n\nimport {dotted};")
    } else {
        format!("import {dotted};\n\n")
    };
    json!({"range": range(u, at, at), "newText": new_text})
}

fn needs_import(w: &World, u: &Unit, bin: &str) -> bool {
    let pkg = model::package_of(bin);
    if bin.contains('$') || pkg == "java.lang" || pkg == u.ctx.package {
        return false;
    }
    let simple = model::simple_name(bin);
    // Covers both "already imported" and "different class with same simple name already imported"!
    if u.single_by_simple.contains_key(simple) || u.ctx.on_demand.iter().any(|s| s == pkg) {
        return false;
    }
    w.index.has(bin)
}

// ------------------------------------------------------------------ completion

struct Items {
    items: Vec<Value>,
    seen: FxHashSet<String>,
    incomplete: bool,
}

impl Items {
    fn push(&mut self, key: String, v: Value) {
        if self.seen.insert(key) {
            self.items.push(v);
        }
    }
}

pub fn completion(w: &World, u: &Unit, off: usize, snippets: bool) -> Value {
    let mut start = off;
    let b = u.text.as_bytes();
    while start > 0 {
        let prev = b[start - 1];
        if prev < 128 {
            if !text::is_ident_byte(prev) {
                break;
            }
            start -= 1;
        } else {
            let c = u.text[..start].chars().next_back().unwrap();
            if !text::is_ident_char(c) {
                break;
            }
            start -= c.len_utf8();
        }
    }
    let prefix = &u.text[start..off];
    let before = u.text[..start].chars().next_back();
    let edit_range = range(u, start, off);
    let next_is_paren = u.text[off..].trim_start_matches(text::is_ident_char).starts_with('(');
    let mut it = Items { items: Vec::with_capacity(64), seen: fx_set(), incomplete: false };
    let ctx = CompletionCtx { w, u, prefix, edit_range: &edit_range, snippets, next_is_paren };
    if before == Some('.') {
        member_completion(&ctx, start - 1, &mut it);
    } else if before == Some(':') && u.text[..start].ends_with("::") {
        if let Some(recv) = w.receiver_before(u, start - 2) {
            let ty = match w.type_of(u, recv) {
                ExprTy::Val(t) => Some(t),
                ExprTy::Type(c) => Some(Ty::class(&c)),
                _ => None,
            };
            if let Some(t) = ty {
                for (owner, m, env) in w.methods_of(&t).iter() {
                    if text::matches(&m.name, prefix) {
                        it.push(format!("m:{}", m.name), ctx.method_item(owner, m, env, false, true));
                    }
                }
                it.push("new".into(), json!({"label": "new", "kind": K_KEYWORD, "sortText": "0new"}));
            }
        }
    } else {
        let annotation = before == Some('@');
        let scope = u.root().descendant_for_byte_range(start.saturating_sub(1), start.saturating_sub(1)).unwrap_or(u.root());
        let in_import = syntax::ancestor(scope, |k| k == "import_declaration").is_some();
        if !annotation && !in_import {
            scope_completion(&ctx, scope, &mut it);
        }
        if !prefix.is_empty() || annotation {
            type_completion(&ctx, &mut it, annotation);
        }
        if !annotation && !prefix.is_empty() {
            for k in KEYWORDS.iter().filter(|k| k.starts_with(prefix)) {
                it.push(format!("k:{k}"), json!({"label": k, "kind": K_KEYWORD, "sortText": format!("9{k}")}));
            }
        }
    }
    json!({"isIncomplete": it.incomplete || true, "items": it.items})
}

struct CompletionCtx<'a> {
    w: &'a World,
    u: &'a Unit,
    prefix: &'a str,
    edit_range: &'a Value,
    snippets: bool,
    next_is_paren: bool,
}

impl<'a> CompletionCtx<'a> {
    fn method_item(&self, owner: &str, m: &Method, env: &crate::analysis::Env, from_object: bool, bare: bool) -> Value {
        let mut params = String::new();
        for i in 0..m.params.len() {
            if i > 0 {
                params.push_str(", ");
            }
            params.push_str(&m.param_label(i, env));
        }
        let ret = m.ret.subst(env).display();
        let insert = if bare || self.next_is_paren {
            m.name.clone()
        } else if m.params.is_empty() {
            format!("{}()", m.name)
        } else if self.snippets {
            format!("{}($0)", m.name)
        } else {
            format!("{}(", m.name)
        };
        let sort = if from_object { "3" } else if m.lombok.is_some() { "1" } else { "2" };
        let mut v = json!({
            "label": m.name,
            "labelDetails": {"detail": format!("({params})"), "description": ret},
            "kind": K_METHOD,
            "detail": format!("{ret} {}({params})", m.name),
            "sortText": format!("{sort}{}", m.name),
            "filterText": m.name,
            "textEdit": {"range": self.edit_range, "newText": insert},
            "insertTextFormat": if self.snippets { 2 } else { 1 },
            "data": {"owner": owner},
        });
        if !params.is_empty() && !bare && self.snippets {
            v["command"] = json!({"title": "Signature help", "command": "editor.action.triggerParameterHints"});
        }
        if acc_has(m.access, crate::classfile::ACC_X_DEPRECATED) {
            v["tags"] = json!([1]);
        }
        v
    }

    fn field_item(&self, f: &model::Field, env: &crate::analysis::Env) -> Value {
        let t = f.ty.subst(env).upper().display();
        let kind = if f.enum_constant {
            K_ENUM_MEMBER
        } else if acc_has(f.access, ACC_STATIC) && acc_has(f.access, ACC_FINAL) {
            K_CONST
        } else {
            K_FIELD
        };
        let mut v = json!({
            "label": f.name,
            "labelDetails": {"description": t},
            "kind": kind,
            "detail": format!("{t} {}", f.name),
            "sortText": format!("1{}", f.name),
            "textEdit": {"range": self.edit_range, "newText": f.name},
        });
        if acc_has(f.access, crate::classfile::ACC_X_DEPRECATED) {
            v["tags"] = json!([1]);
        }
        v
    }

    fn type_item(&self, bin: &str, import: bool) -> Value {
        let simple = model::simple_name(bin);
        let pkg = model::package_of(bin);
        let kind = match self.w.model(bin).map(|m| m.kind) {
            Some(Kind::Interface) | Some(Kind::Annotation) => K_INTERFACE,
            Some(Kind::Enum) => K_ENUM,
            _ => K_CLASS,
        };
        let rank = if simple.starts_with(self.prefix) { 0 } else { 1 } + if pkg == "java.lang" || pkg == self.u.ctx.package { 0 } else { 2 };
        let detail = bin.replace('$', ".");
        let mut v = json!({
            "label": simple,
            "labelDetails": {"description": pkg},
            "kind": kind,
            "detail": detail,
            "sortText": format!("5{rank}{:03}{simple}", simple.len()),
            "textEdit": {"range": self.edit_range, "newText": simple},
        });
        if import {
            v["additionalTextEdits"] = json!([import_edit(self.u, &detail)]);
        }
        v
    }
}

fn member_completion(c: &CompletionCtx, dot: usize, it: &mut Items) {
    let (w, u) = (c.w, c.u);
    let Some(recv) = w.receiver_before(u, dot) else { return };
    let in_import = syntax::ancestor(recv, |k| k == "import_declaration" || k == "package_declaration").is_some();
    let rt = if in_import {
        let dotted = syntax::compact(u.t(recv)).trim_start_matches("static").to_string();
        match w.index.lookup_dotted(&dotted) {
            Some(b) => ExprTy::Type(b),
            None => ExprTy::Pkg(dotted),
        }
    } else {
        w.type_of(u, recv)
    };
    match rt {
        ExprTy::Val(t) => {
            for (_, f, env) in w.fields_of(&t).iter() {
                if text::matches(&f.name, c.prefix) && (!acc_has(f.access, ACC_PRIVATE) || f.decl.is_some()) {
                    it.push(format!("f:{}", f.name), c.field_item(f, env));
                }
            }
            for (owner, m, env) in w.methods_of(&t).iter() {
                if text::matches(&m.name, c.prefix) && (!acc_has(m.access, ACC_PRIVATE) || m.decl.is_some()) {
                    let key = format!("m:{}({})", m.name, m.params.iter().map(|p| p.subst(env).display()).collect::<Vec<_>>().join(","));
                    it.push(key, c.method_item(owner, m, env, owner == "java.lang.Object", false));
                }
            }
        }
        ExprTy::Type(cls) => {
            let ty = Ty::class(&cls);
            for (_, f, env) in w.fields_of(&ty).iter() {
                if acc_has(f.access, ACC_STATIC) && text::matches(&f.name, c.prefix) {
                    it.push(format!("f:{}", f.name), c.field_item(f, env));
                }
            }
            for (owner, m, env) in w.methods_of(&ty).iter() {
                if m.is_static() && text::matches(&m.name, c.prefix) {
                    let key = format!("m:{}({})", m.name, m.params.iter().map(|p| p.display()).collect::<Vec<_>>().join(","));
                    it.push(key, c.method_item(owner, m, env, false, false));
                }
            }
            if let Some(m) = w.model(&cls) {
                for n in &m.nested {
                    let s = model::simple_name(n);
                    if text::matches(s, c.prefix) {
                        it.push(format!("t:{n}"), c.type_item(n, false));
                    }
                }
            }
            for k in ["class", "this", "super"] {
                if k.starts_with(c.prefix) {
                    it.push(format!("k:{k}"), json!({"label": k, "kind": K_KEYWORD, "sortText": format!("8{k}")}));
                }
            }
        }
        ExprTy::Pkg(p) => {
            // O(1) subpackage & class lookup via pre-indexed maps!
            if let Some(subs) = w.index.subpackages.get(&p) {
                for seg in subs {
                    if text::matches(seg, c.prefix) {
                        it.push(format!("p:{seg}"), json!({"label": seg, "kind": K_MODULE, "sortText": format!("6{seg}"), "textEdit": {"range": c.edit_range, "newText": seg}}));
                    }
                }
            }
            if let Some(classes) = w.index.by_package.get(&p) {
                for b in classes {
                    let simple = model::simple_name(b);
                    if text::matches(simple, c.prefix) {
                        it.push(format!("t:{b}"), c.type_item(b, false));
                    }
                }
            }
        }
        ExprTy::None => {}
    }
}

/// Locals, members of the enclosing classes and static imports.
fn scope_completion(c: &CompletionCtx, scope: Node, it: &mut Items) {
    let (w, u) = (c.w, c.u);
    for name in visible_local_names(u, scope) {
        if text::matches(&name, c.prefix) {
            let ty = match w.find_local(u, scope, &name, 0) {
                Some(Sym::Local { ty, .. }) => ty.display(),
                _ => String::new(),
            };
            it.push(
                format!("l:{name}"),
                json!({"label": name, "kind": K_VAR, "labelDetails": {"description": ty}, "detail": format!("{ty} {name}"), "sortText": format!("0{name}"), "textEdit": {"range": c.edit_range, "newText": name}}),
            );
        }
    }
    let encl = w.enclosing_classes(u, scope);
    for cls in encl.iter() {
        let Some(m) = w.model(cls) else { continue };
        let ty = m.this_type();
        for (_, f, env) in w.fields_of(&ty).iter() {
            if text::matches(&f.name, c.prefix) {
                it.push(format!("f:{}", f.name), c.field_item(f, env));
            }
        }
        for (owner, x, env) in w.methods_of(&ty).iter() {
            if text::matches(&x.name, c.prefix) {
                let key = format!("m:{}({})", x.name, x.params.iter().map(|p| p.subst(env).display()).collect::<Vec<_>>().join(","));
                it.push(key, c.method_item(owner, x, env, owner == "java.lang.Object", false));
            }
        }
        for n in &m.nested {
            let s = model::simple_name(n);
            if text::matches(s, c.prefix) {
                it.push(format!("t:{n}"), c.type_item(n, false));
            }
        }
    }
    for (cls, mem) in &u.ctx.statics {
        let Some(b) = w.index.lookup_dotted(cls) else { continue };
        let ty = Ty::class(&b);
        for (_, f, env) in w.fields_of(&ty).iter() {
            if acc_has(f.access, ACC_STATIC) && (mem == "*" || *mem == f.name) && text::matches(&f.name, c.prefix) {
                it.push(format!("f:{}", f.name), c.field_item(f, env));
            }
        }
        for (owner, x, env) in w.methods_of(&ty).iter() {
            if x.is_static() && (mem == "*" || *mem == x.name) && text::matches(&x.name, c.prefix) {
                it.push(format!("m:{}({})", x.name, x.params.len()), c.method_item(owner, x, env, false, false));
            }
        }
    }
}

fn visible_local_names(u: &Unit, n: Node) -> Vec<String> {
    let pos = n.start_byte();
    let mut out = Vec::new();
    let mut cur = Some(n);
    while let Some(c) = cur {
        match c.kind() {
            "block" | "constructor_body" | "switch_block_statement_group" | "for_statement" => {
                let mut wc = c.walk();
                if wc.goto_first_child() {
                    loop {
                        let s = wc.node();
                        if s.is_named() {
                            if s.start_byte() >= pos {
                                break;
                            }
                            if s.kind() == "local_variable_declaration" {
                                for_each_named(s, |v| {
                                    if v.kind() == "variable_declarator" {
                                        if let Some(nn) = field(v, "name") {
                                            out.push(u.t(nn).to_string());
                                        }
                                    }
                                });
                            }
                        }
                        if !wc.goto_next_sibling() {
                            break;
                        }
                    }
                }
            }
            "enhanced_for_statement" => {
                if let Some(nn) = field(c, "name") {
                    out.push(u.t(nn).to_string());
                }
            }
            "catch_clause" => {
                for_each_named(c, |p| {
                    if p.kind() == "catch_formal_parameter" {
                        if let Some(nn) = field(p, "name") {
                            out.push(u.t(nn).to_string());
                        }
                    }
                });
            }
            "lambda_expression" => {
                if let Some(ps) = field(c, "parameters") {
                    if ps.kind() == "identifier" {
                        out.push(u.t(ps).to_string());
                    } else {
                        for_each_named(ps, |p| match p.kind() {
                            "identifier" => out.push(u.t(p).to_string()),
                            _ => {
                                if let Some(nn) = field(p, "name") {
                                    out.push(u.t(nn).to_string());
                                }
                            }
                        });
                    }
                }
            }
            "method_declaration" | "constructor_declaration" => {
                if let Some(ps) = field(c, "parameters") {
                    for_each_named(ps, |p| {
                        let nn = match p.kind() {
                            "formal_parameter" => field(p, "name"),
                            "spread_parameter" => find_named(p, |k| k.kind() == "variable_declarator").and_then(|v| field(v, "name")),
                            _ => None,
                        };
                        if let Some(nn) = nn {
                            out.push(u.t(nn).to_string());
                        }
                    });
                }
                break;
            }
            "class_body" => break,
            _ => {}
        }
        cur = c.parent();
    }
    out.dedup();
    out
}

fn type_completion(c: &CompletionCtx, it: &mut Items, annotation: bool) {
    let (w, u) = (c.w, c.u);
    if c.prefix.is_empty() && !annotation {
        return;
    }
    let cur_pkg = u.ctx.package.as_str();
    let mut found: Vec<(bool, u8, usize, &str)> = Vec::new();
    for (simple, bins) in &w.index.by_simple {
        if text::matches(simple, c.prefix) {
            let exact = !simple.starts_with(c.prefix);
            let slen = simple.len();
            for b in bins {
                let pkg = model::package_of(b);
                let r = if pkg == "java.lang" || pkg == cur_pkg {
                    0
                } else if u.single_by_simple.get(simple.as_str()).map_or(false, |x| x == b) {
                    0
                } else if matches!(w.index.classes.get(b.as_str()), Some(Loc::Source(_))) {
                    1
                } else if pkg.starts_with("java.") {
                    2
                } else if pkg.contains("internal") || pkg.starts_with("sun.") || pkg.starts_with("jdk.") || pkg.starts_with("com.sun.") {
                    5
                } else {
                    3
                };
                found.push((exact, r, slen, b.as_str()));
            }
        }
    }
    if found.len() > 80 {
        found.select_nth_unstable(80);
        found.truncate(80);
        it.incomplete = true;
    }
    found.sort_unstable();
    for (_, _, _, b) in found {
        let import = needs_import(w, u, b);
        it.push(format!("t:{b}"), c.type_item(b, import));
    }
}

// ------------------------------------------------------------------ hover & definition

pub fn hover(w: &World, u: &Unit, off: usize) -> Value {
    let Some(n) = ident_at(u, off) else { return Value::Null };
    let Some(sym) = w.sym_of_ident(u, n) else { return Value::Null };
    let mut md = format!("```java\n{}\n```", signature(w, &sym));
    if let Some(doc) = locate(w, &sym).and_then(|l| l.doc) {
        if !doc.is_empty() {
            md.push_str("\n\n---\n\n");
            md.push_str(&doc);
        }
    }
    json!({"contents": {"kind": "markdown", "value": md}, "range": range(u, n.start_byte(), n.end_byte())})
}

fn mods_text(access: u16, iface_member: bool) -> String {
    let mut s = String::new();
    for (f, k) in [(ACC_PUBLIC, "public "), (ACC_PROTECTED, "protected "), (ACC_PRIVATE, "private "), (ACC_STATIC, "static "), (ACC_FINAL, "final ")] {
        if acc_has(access, f) && !(iface_member && f == ACC_PUBLIC) {
            s.push_str(k);
        }
    }
    if acc_has(access, ACC_ABSTRACT) && !iface_member {
        s.push_str("abstract ");
    }
    s
}

pub fn signature(w: &World, sym: &Sym) -> String {
    match sym {
        Sym::Local { name, ty, .. } => format!("{} {name}", ty.qualified()),
        Sym::Field { owner, field, env } => {
            format!("{}\n{}{} {}", model::dotted(owner), mods_text(field.access, false), field.ty.subst(env).upper().qualified(), field.name)
        }
        Sym::Method { owner, method, env, .. } => {
            let params = (0..method.params.len()).map(|i| method.param_label(i, env)).collect::<Vec<_>>().join(", ");
            let tp = if method.tparams.is_empty() { String::new() } else { format!("<{}> ", method.tparams.iter().map(|(v, _)| v.as_str()).collect::<Vec<_>>().join(", ")) };
            let lombok = method.lombok.map(|l| format!("// generated by Lombok @{l}\n")).unwrap_or_default();
            if method.is_ctor() {
                format!("{lombok}{}{}({params})", mods_text(method.access, false), model::dotted(owner))
            } else {
                format!("{lombok}{}\n{}{tp}{} {}({params})", model::dotted(owner), mods_text(method.access, false), method.ret.subst(env).qualified(), method.name)
            }
        }
        Sym::Type(b) => {
            let m = w.model(b);
            let kind = match m.as_ref().map(|m| m.kind) {
                Some(Kind::Interface) => "interface",
                Some(Kind::Enum) => "enum",
                Some(Kind::Record) => "record",
                Some(Kind::Annotation) => "@interface",
                _ => "class",
            };
            let tp = m.as_ref().filter(|m| !m.tparams.is_empty()).map(|m| format!("<{}>", m.tparams.iter().map(|(v, _)| v.as_str()).collect::<Vec<_>>().join(", "))).unwrap_or_default();
            let mut s = format!("{}{kind} {}{tp}", m.as_ref().map(|m| mods_text(m.access & !ACC_STATIC, false)).unwrap_or_default(), model::dotted(b));
            if let Some(m) = &m {
                if let Some(sup) = m.sup.as_ref().filter(|s| s.class_name() != Some("java.lang.Object") && m.kind == Kind::Class) {
                    s.push_str(&format!(" extends {}", sup.display()));
                }
                if !m.ifaces.is_empty() && m.kind != Kind::Annotation {
                    let kw = if m.kind == Kind::Interface { "extends" } else { "implements" };
                    s.push_str(&format!(" {kw} {}", m.ifaces.iter().map(|t| t.display()).collect::<Vec<_>>().join(", ")));
                }
            }
            s
        }
        Sym::Pkg(p) => format!("package {p}"),
    }
}

pub struct Located {
    pub path: PathBuf,
    pub start: usize,
    pub end: usize,
    pub doc: Option<String>,
    pub unit: Option<Rc<Unit>>,
}

/// Where a symbol is declared: the project's source, the JDK's src.zip, or a -sources.jar.
pub fn locate(w: &World, sym: &Sym) -> Option<Located> {
    let (owner, member): (String, Option<(&str, Option<usize>, bool)>) = match sym {
        Sym::Local { .. } | Sym::Pkg(_) => return None,
        Sym::Field { owner, field, .. } => {
            if let Some(d) = &field.decl {
                return from_decl(w, &d.path, d.start, d.end);
            }
            (owner.clone(), Some((field.name.as_str(), None, true)))
        }
        Sym::Method { owner, method, .. } => {
            if let Some(d) = &method.decl {
                return from_decl(w, &d.path, d.start, d.end);
            }
            let name = if method.is_ctor() { model::simple_name(owner) } else { method.name.as_str() };
            (owner.clone(), Some((name, Some(method.params.len()), false)))
        }
        Sym::Type(b) => {
            if let Some(d) = w.model(b).and_then(|m| m.decl.clone()) {
                return from_decl(w, &d.path, d.start, d.end);
            }
            (b.clone(), None)
        }
    };
    let path = external_source(w, &owner)?;
    let unit = w.external_unit(&path)?;
    let cls = find_type_decl(&unit, &owner)?;
    let target = match member {
        None => cls,
        Some((name, arity, is_field)) => find_member(&unit, cls, name, arity, is_field).unwrap_or(cls),
    };
    let name = field(target, "name")
        .or_else(|| find_named(target, |k| k.kind() == "variable_declarator").and_then(|v| field(v, "name")))
        .unwrap_or(target);
    let doc = syntax::javadoc(target, &unit.text);
    Some(Located { path, start: name.start_byte(), end: name.end_byte(), doc, unit: Some(unit.clone()) })
}

fn find_member<'t>(u: &'t Unit, cls: Node<'t>, name: &str, arity: Option<usize>, is_field: bool) -> Option<Node<'t>> {
    let body = field(cls, "body")?;
    let mut members = Vec::new();
    for_each_named(body, |c| {
        if c.kind() == "enum_body_declarations" {
            for_each_named(c, |x| members.push(x));
        } else {
            members.push(c);
        }
    });
    let mut fallback = None;
    for c in members {
        match c.kind() {
            "field_declaration" | "constant_declaration" if is_field => {
                let mut found = false;
                for_each_named(c, |v| {
                    if !found && v.kind() == "variable_declarator" && field(v, "name").map_or(false, |n| u.t(n) == name) {
                        found = true;
                    }
                });
                if found {
                    return Some(c);
                }
            }
            "enum_constant" if is_field => {
                if field(c, "name").map_or(false, |n| u.t(n) == name) {
                    return Some(c);
                }
            }
            "method_declaration" | "constructor_declaration" if !is_field => {
                if field(c, "name").map_or(false, |n| u.t(n) == name) {
                    let mut n_params = 0usize;
                    if let Some(p) = field(c, "parameters") {
                        for_each_named(p, |k| {
                            if k.kind() != "receiver_parameter" {
                                n_params += 1;
                            }
                        });
                    }
                    if arity.map_or(true, |a| a == n_params) {
                        return Some(c);
                    }
                    fallback.get_or_insert(c);
                }
            }
            _ => {}
        }
    }
    fallback
}

fn from_decl(w: &World, path: &PathBuf, start: usize, end: usize) -> Option<Located> {
    let unit = w.docs.get(&text::key(path)).cloned().or_else(|| w.index.file_id(path).and_then(|id| w.unit_of_file(id)))?;
    let n = unit.root().descendant_for_byte_range(start, end)?;
    let decl = syntax::ancestor(n, |k| {
        matches!(
            k,
            "field_declaration" | "constant_declaration" | "method_declaration" | "constructor_declaration" | "enum_constant" | "formal_parameter" | "annotation_type_element_declaration"
        ) || syntax::is_type_decl(k)
    });
    let doc = decl.and_then(|d| syntax::javadoc(d, &unit.text));
    Some(Located { path: path.clone(), start, end, doc, unit: Some(unit.clone()) })
}

/// Extracts the source file of a library class into the cache, once.
/// Uses a cached src.zip central-directory index so JDK hover/definition never re-scans src.zip!
fn external_source(w: &World, bin: &str) -> Option<PathBuf> {
    let top = bin.split('$').next()?;
    let rel = format!("{}.java", top.replace('.', "/"));
    let (container, entry_name, direct_entry) = match w.index.classes.get(top)? {
        Loc::CtSym(_) => {
            let src = w.src_zip.clone()?;
            let mut idx_ref = w.src_zip_index.borrow_mut();
            let idx = idx_ref.get_or_insert_with(|| {
                let mut map = fx_map_cap(16_384);
                let _ = crate::zip::for_each(&src, |n, e| {
                    if let Some((_, after_mod)) = n.split_once('/') {
                        if after_mod.ends_with(".java") {
                            map.entry(after_mod.to_string()).or_insert_with(|| (n.to_string(), e));
                        }
                    }
                });
                map
            });
            let (name, entry) = idx.get(&rel).cloned()?;
            (src, name, Some(entry))
        }
        Loc::Jar(..) => {
            let jar = w.index.jar_of(top)?;
            let stem = jar.file_stem()?.to_string_lossy().into_owned();
            let sources = jar.with_file_name(format!("{stem}-sources.jar"));
            if !sources.is_file() {
                return None;
            }
            (sources, rel, None)
        }
        _ => return None,
    };
    let dest = w.src_cache.join(text::hash_hex(&text::key(&container))).join(&entry_name);
    if !dest.is_file() {
        let bytes = match direct_entry {
            Some(e) => crate::zip::read(&container, e).ok()?,
            None => crate::zip::read_named(&container, &entry_name).ok()??,
        };
        std::fs::create_dir_all(dest.parent()?).ok()?;
        std::fs::write(&dest, bytes).ok()?;
    }
    Some(dest)
}

pub fn definition(w: &World, u: &Unit, off: usize) -> Value {
    let Some(n) = ident_at(u, off) else { return Value::Null };
    let Some(sym) = w.sym_of_ident(u, n) else { return Value::Null };
    if let Sym::Local { decl, .. } = &sym {
        return json!([{"uri": u.uri, "range": range(u, decl.0, decl.1)}]);
    }
    match locate(w, &sym) {
        Some(l) => {
            let unit = l.unit.unwrap();
            json!([{"uri": text::path_to_uri(&l.path), "range": range_json(&unit.lines, &unit.text, l.start, l.end)}])
        }
        None => Value::Null,
    }
}

// ------------------------------------------------------------------ references & rename

fn same_symbol(w: &World, a: &Sym, b: &Sym) -> bool {
    match (a, b) {
        (Sym::Local { decl: d1, .. }, Sym::Local { decl: d2, .. }) => d1 == d2,
        (Sym::Field { owner: o1, field: f1, .. }, Sym::Field { owner: o2, field: f2, .. }) => f1.name == f2.name && o1 == o2,
        (Sym::Method { owner: o1, method: m1, .. }, Sym::Method { owner: o2, method: m2, all, .. }) => {
            m1.name == m2.name
                && m1.params.len() == m2.params.len()
                && (o1 == o2 || w.is_subclass(o1, o2) || w.is_subclass(o2, o1) || all.iter().any(|(o, m, _)| o == o1 && m.params.len() == m1.params.len()))
        }
        (Sym::Type(x), Sym::Type(y)) => x == y,
        _ => false,
    }
}

fn is_declaration(n: Node) -> bool {
    let Some(p) = n.parent() else { return false };
    let is_name = field(p, "name").map_or(false, |x| x.id() == n.id());
    is_name && (syntax::is_type_decl(p.kind()) || matches!(p.kind(), "method_declaration" | "constructor_declaration" | "variable_declarator" | "enum_constant" | "formal_parameter"))
}

/// Every place the symbol at `off` is used: (unit, start, end).
/// Scans candidate files in parallel and jumps directly to word offsets instead of walking entire ASTs!
pub fn references(w: &World, u: &Rc<Unit>, off: usize, include_decl: bool) -> Option<Vec<(Rc<Unit>, usize, usize)>> {
    let n = ident_at(u, off)?;
    let sym = w.sym_of_ident(u, n)?;
    let name = u.t(n).to_string();
    let name = match &sym {
        Sym::Type(b) => model::simple_name(b).to_string(),
        Sym::Method { method, owner, .. } if method.is_ctor() => model::simple_name(owner).to_string(),
        _ => name,
    };
    let mut out = Vec::new();
    let units: Vec<Rc<Unit>> = match &sym {
        Sym::Local { .. } => vec![u.clone()],
        _ => {
            let mut v = Vec::new();
            let mut to_read: Vec<(u32, &PathBuf)> = Vec::new();
            for id in 0..w.index.files.len() as u32 {
                let path = &w.index.files[id as usize];
                if let Some(open) = w.docs.get(&text::key(path)) {
                    if text::contains_word(&open.text, &name) {
                        v.push(open.clone());
                    }
                    continue;
                }
                if let Some(cached) = w.cached_disk_unit(id) {
                    if text::contains_word(&cached.text, &name) {
                        v.push(cached);
                    }
                    continue;
                }
                to_read.push((id, path));
            }
            if !to_read.is_empty() {
                let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(12).min(to_read.len());
                let chunk_sz = (to_read.len() + threads - 1) / threads;
                let word = name.as_str();
                let matched: Vec<(u32, String)> = std::thread::scope(|s| {
                    let mut handles = Vec::with_capacity(threads);
                    for chunk in to_read.chunks(chunk_sz) {
                        handles.push(s.spawn(move || {
                            let mut local = Vec::new();
                            for &(id, path) in chunk {
                                if let Ok(t) = std::fs::read_to_string(path) {
                                    if text::contains_word(&t, word) {
                                        local.push((id, t));
                                    }
                                }
                            }
                            local
                        }));
                    }
                    let mut all = Vec::new();
                    for h in handles {
                        if let Ok(part) = h.join() {
                            all.extend(part);
                        }
                    }
                    all
                });
                for (id, t) in matched {
                    let path = &w.index.files[id as usize];
                    // Reuse cached disk_unit if present, else parse directly from `t` (no second disk read!)
                    if let Some(existing) = w.unit_of_file(id).filter(|eu| eu.text == t) {
                        v.push(existing);
                    } else {
                        let unit = Rc::new(Unit::new(path.clone(), text::path_to_uri(path), t, 0));
                        w.cache_disk_unit(id, unit.clone());
                        v.push(unit);
                    }
                }
            }
            v
        }
    };
    for unit in units {
        // Jump directly to byte offsets where `name` appears as a whole identifier!
        text::for_each_word(&unit.text, &name, |s, e| {
            let Some(x) = unit.root().descendant_for_byte_range(s, e) else { return };
            if x.start_byte() != s || x.end_byte() != e || !matches!(x.kind(), "identifier" | "type_identifier") {
                return;
            }
            if !include_decl && is_declaration(x) {
                return;
            }
            if let Some(sym2) = w.sym_of_ident(&unit, x) {
                if same_symbol(w, &sym, &sym2) {
                    out.push((unit.clone(), s, e));
                }
            }
        });
    }
    Some(out)
}

pub fn locations(refs: &[(Rc<Unit>, usize, usize)]) -> Value {
    Value::Array(refs.iter().map(|(u, s, e)| json!({"uri": u.uri, "range": range(u, *s, *e)})).collect())
}

pub fn prepare_rename(w: &World, u: &Unit, off: usize) -> Value {
    let Some(n) = ident_at(u, off) else { return Value::Null };
    match w.sym_of_ident(u, n) {
        Some(Sym::Local { .. }) => json!({"range": range(u, n.start_byte(), n.end_byte()), "placeholder": u.t(n)}),
        Some(Sym::Field { field, .. }) if field.decl.is_some() && field.lombok.is_none() => json!({"range": range(u, n.start_byte(), n.end_byte()), "placeholder": u.t(n)}),
        Some(Sym::Method { method, .. }) if method.decl.is_some() && method.lombok.is_none() => json!({"range": range(u, n.start_byte(), n.end_byte()), "placeholder": u.t(n)}),
        Some(Sym::Type(b)) if matches!(w.index.classes.get(&b), Some(Loc::Source(_))) => json!({"range": range(u, n.start_byte(), n.end_byte()), "placeholder": u.t(n)}),
        _ => Value::Null,
    }
}

pub fn rename(w: &World, u: &Rc<Unit>, off: usize, new_name: &str) -> Value {
    let Some(refs) = references(w, u, off, true) else { return Value::Null };
    let mut changes = serde_json::Map::new();
    for (unit, s, e) in refs {
        let edits = changes.entry(unit.uri.clone()).or_insert_with(|| json!([]));
        edits.as_array_mut().unwrap().push(json!({"range": range(&unit, s, e), "newText": new_name}));
    }
    json!({"changes": changes})
}

pub fn highlights(w: &World, u: &Rc<Unit>, off: usize) -> Value {
    let Some(n) = ident_at(u, off) else { return json!([]) };
    let name = u.t(n);
    let Some(sym) = w.sym_of_ident(u, n) else { return json!([]) };
    let mut out = Vec::new();
    text::for_each_word(&u.text, name, |s, e| {
        let Some(x) = u.root().descendant_for_byte_range(s, e) else { return };
        if x.start_byte() != s || x.end_byte() != e || !matches!(x.kind(), "identifier" | "type_identifier") {
            return;
        }
        if let Some(s2) = w.sym_of_ident(u, x) {
            if same_symbol(w, &sym, &s2) {
                out.push(json!({"range": range(u, s, e), "kind": if is_declaration(x) { 3 } else { 2 }}));
            }
        }
    });
    Value::Array(out)
}

// ------------------------------------------------------------------ symbols

pub fn document_symbols(u: &Unit) -> Value {
    fn members(u: &Unit, body: Node) -> Vec<Value> {
        let mut out = Vec::new();
        let mut list = Vec::new();
        for_each_named(body, |c| {
            if c.kind() == "enum_body_declarations" {
                for_each_named(c, |x| list.push(x));
            } else {
                list.push(c);
            }
        });
        for c in list {
            match c.kind() {
                k if syntax::is_type_decl(k) => {
                    if let Some(s) = type_symbol(u, c) {
                        out.push(s);
                    }
                }
                "method_declaration" | "constructor_declaration" | "annotation_type_element_declaration" => {
                    let Some(n) = field(c, "name") else { continue };
                    let params = field(c, "parameters").map(|p| syntax::compact_spaces(u.t(p))).unwrap_or_else(|| "()".into());
                    let ret = field(c, "type").map(|t| u.t(t)).unwrap_or("");
                    let kind = if c.kind() == "constructor_declaration" { 9 } else { 6 };
                    out.push(sym(u, &format!("{}{params}", u.t(n)), kind, c, n, ret, vec![]));
                }
                "field_declaration" | "constant_declaration" => {
                    let ty = field(c, "type").map(|t| u.t(t)).unwrap_or("");
                    for_each_named(c, |v| {
                        if v.kind() == "variable_declarator" {
                            if let Some(n) = field(v, "name") {
                                out.push(sym(u, u.t(n), 8, c, n, ty, vec![]));
                            }
                        }
                    });
                }
                "enum_constant" => {
                    if let Some(n) = field(c, "name") {
                        out.push(sym(u, u.t(n), 22, c, n, "", vec![]));
                    }
                }
                _ => {}
            }
        }
        out
    }
    fn type_symbol(u: &Unit, c: Node) -> Option<Value> {
        let n = field(c, "name")?;
        let kind = match c.kind() {
            "interface_declaration" | "annotation_type_declaration" => 11,
            "enum_declaration" => 10,
            "record_declaration" => 23,
            _ => 5,
        };
        let mut children = Vec::new();
        if c.kind() == "record_declaration" {
            if let Some(ps) = field(c, "parameters") {
                for_each_named(ps, |p| {
                    if let Some(pn) = field(p, "name") {
                        children.push(sym(u, u.t(pn), 8, p, pn, field(p, "type").map(|t| u.t(t)).unwrap_or(""), vec![]));
                    }
                });
            }
        }
        if let Some(b) = field(c, "body") {
            children.extend(members(u, b));
        }
        Some(sym(u, u.t(n), kind, c, n, "", children))
    }
    fn sym(u: &Unit, name: &str, kind: u32, full: Node, sel: Node, detail: &str, children: Vec<Value>) -> Value {
        json!({"name": name, "kind": kind, "detail": detail, "range": range(u, full.start_byte(), full.end_byte()), "selectionRange": range(u, sel.start_byte(), sel.end_byte()), "children": children})
    }
    let mut out = Vec::new();
    for_each_named(u.root(), |c| {
        if syntax::is_type_decl(c.kind()) {
            if let Some(s) = type_symbol(u, c) {
                out.push(s);
            }
        }
    });
    Value::Array(out)
}

pub fn workspace_symbols(w: &World, query: &str) -> Value {
    let mut out = Vec::new();
    let q_lower = query.to_lowercase();
    // Iterate only project source classes instead of all 30,000+ JDK/jar classes!
    let mut names: Vec<(&str, u32)> = Vec::new();
    for (id, classes) in w.index.file_classes.iter().enumerate() {
        for b in classes {
            let simple = model::simple_name(b);
            if text::matches(simple, query) || simple.to_lowercase().contains(&q_lower) {
                names.push((b.as_str(), id as u32));
            }
        }
    }
    names.sort_unstable();
    for (b, id) in names {
        if out.len() >= 100 {
            break;
        }
        let simple = model::simple_name(b);
        let Some(unit) = w.unit_of_file(id) else { continue };
        let Some(node) = find_type_decl(&unit, b) else { continue };
        let n = field(node, "name").unwrap_or(node);
        let kind = match node.kind() {
            "interface_declaration" | "annotation_type_declaration" => 11,
            "enum_declaration" => 10,
            _ => 5,
        };
        out.push(json!({
            "name": simple,
            "kind": kind,
            "containerName": model::package_of(b),
            "location": {"uri": unit.uri, "range": range(&unit, n.start_byte(), n.end_byte())}
        }));
    }
    Value::Array(out)
}

// ------------------------------------------------------------------ signature help

pub fn signature_help(w: &World, u: &Unit, off: usize) -> Value {
    let b = u.text.as_bytes();
    let mut depth = 0i32;
    let mut commas = 0;
    let mut i = off.min(b.len());
    let mut paren = None;
    let mut in_str: Option<u8> = None;
    while i > 0 {
        i -= 1;
        let c = b[i];
        if let Some(q) = in_str {
            if c == q && (i == 0 || b[i - 1] != b'\\') {
                in_str = None;
            }
            continue;
        }
        match c {
            b'"' | b'\'' => in_str = Some(c),
            b')' | b']' | b'}' => depth += 1,
            b'(' | b'[' | b'{' => {
                if depth == 0 {
                    if c == b'(' {
                        paren = Some(i);
                    }
                    break;
                }
                depth -= 1;
            }
            b',' if depth == 0 => commas += 1,
            b';' if depth == 0 => break,
            _ => {}
        }
    }
    let Some(p) = paren else { return Value::Null };
    let mut e = p;
    while e > 0 && (b[e - 1] as char).is_whitespace() {
        e -= 1;
    }
    let Some((ns, ne)) = text::word_at(&u.text, e).filter(|(_, ne)| *ne == e) else { return Value::Null };
    let name = &u.text[ns..ne];
    let mut k = ns;
    while k > 0 && (b[k - 1] as char).is_whitespace() {
        k -= 1;
    }
    let before_word = u.text[..k].trim_end();
    let methods: Rc<Vec<MethodEntry>> = if before_word.ends_with("new") && !text::is_ident_char(before_word[..before_word.len() - 3].chars().next_back().unwrap_or(' ')) {
        let Some(node) = u.root().descendant_for_byte_range(ns, ne) else { return Value::Null };
        match w.ty_of_type(u, node) {
            Ty::Class(c, _) => Rc::new(w.constructors_of(&c).into_iter().map(|m| (c.clone(), m, w.empty_env.clone())).collect()),
            _ => Rc::new(vec![]),
        }
    } else if k > 0 && b[k - 1] == b'.' {
        let Some(recv) = w.receiver_before(u, k - 1) else { return Value::Null };
        let ty = match w.type_of(u, recv) {
            ExprTy::Val(t) => t,
            ExprTy::Type(c) => Ty::class(&c),
            _ => return Value::Null,
        };
        w.find_methods_named(&ty, name, false)
    } else {
        let Some(node) = u.root().descendant_for_byte_range(ns, ne) else { return Value::Null };
        let mut found: Rc<Vec<MethodEntry>> = Rc::new(Vec::new());
        for c in w.enclosing_classes(u, node).iter() {
            if let Some(m) = w.model(c) {
                found = w.find_methods_named(&m.this_type(), name, false);
                if !found.is_empty() {
                    break;
                }
                if name == "this" || name == "super" {
                    let target = if name == "this" { Some(c.clone()) } else { m.sup.as_ref().and_then(|s| s.class_name().map(String::from)) };
                    if let Some(t) = target {
                        found = Rc::new(w.constructors_of(&t).into_iter().map(|x| (t.clone(), x, w.empty_env.clone())).collect());
                    }
                    break;
                }
            }
        }
        found
    };
    if methods.is_empty() {
        return Value::Null;
    }
    let mut sigs = Vec::new();
    let mut active_sig = None;
    for (i, (owner, m, env)) in methods.iter().enumerate() {
        let shown = if m.is_ctor() { model::simple_name(owner) } else { m.name.as_str() };
        let mut label = format!("{shown}(");
        let mut params = Vec::new();
        for j in 0..m.params.len() {
            if j > 0 {
                label.push_str(", ");
            }
            let pl = m.param_label(j, env);
            let s = if label.is_ascii() { label.len() } else { label.encode_utf16().count() };
            label.push_str(&pl);
            let e = if label.is_ascii() { label.len() } else { label.encode_utf16().count() };
            params.push(json!({"label": [s, e]}));
        }
        label.push(')');
        if !m.is_ctor() {
            label.push_str(&format!(" : {}", m.ret.subst(env).display()));
        }
        if active_sig.is_none() && (m.params.len() > commas || (m.varargs && !m.params.is_empty())) {
            active_sig = Some(i);
        }
        sigs.push(json!({"label": label, "parameters": params}));
    }
    let active = active_sig.unwrap_or(0);
    let np = methods[active].1.params.len();
    let ap = if methods[active].1.varargs && np > 0 { commas.min(np - 1) } else { commas };
    json!({"signatures": sigs, "activeSignature": active, "activeParameter": ap})
}
