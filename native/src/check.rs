//! What javac reports beyond syntax and unknown types, for the cases a source model can
//! decide for sure: unknown variables, methods and fields, calls with the wrong number of
//! arguments, plainly incompatible initializers, and the lint the Java server turns on
//! (deprecation, removal, divzero, empty, fallthrough, finally, static, cast).
//!
//! Every check stays silent when it cannot be sure: a supertype it cannot load, a Lombok
//! annotation it does not emulate, an import it cannot see, an anonymous class body.

use crate::analysis::{acc_has, Env, ExprTy, Sym, Unit, World};
use crate::classfile::{ACC_X_DEPRECATED, ACC_X_REMOVAL};
use crate::index::Loc;
use crate::model::{self, Method, Ty};
use crate::syntax::{self, field, named_children};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use tree_sitter::Node;

pub const SOURCE: &str = "fast-java-ls";

/// Lombok annotations whose effect the model reproduces (or that add no members).
const LOMBOK_KNOWN: &[&str] = &[
    "Getter", "Setter", "Data", "Value", "Builder", "Default", "NoArgsConstructor", "AllArgsConstructor",
    "RequiredArgsConstructor", "Slf4j", "Log4j2", "Log", "CommonsLog", "XSlf4j", "Log4j", "Flogger", "JBossLog",
    "With", "ToString", "EqualsAndHashCode", "Include", "Exclude", "NonNull", "Generated", "SneakyThrows",
    "Cleanup", "Synchronized", "Locked",
];

pub fn diag(u: &Unit, s: usize, e: usize, severity: u8, code: &str, message: &str) -> Value {
    let mut v = json!({
        "range": crate::text::range_json(&u.lines, &u.text, s, e),
        "severity": severity, "source": SOURCE, "code": code, "message": message
    });
    if code.contains("deprecat") {
        v["tags"] = json!([2]);
    }
    v
}

/// Is there a `lombok.config` in the project? It can rename accessors, so classes that
/// use Lombok are not checked.
pub fn has_lombok_config(root: &Path) -> bool {
    fn walk(d: &Path, depth: u32) -> bool {
        if depth > 8 {
            return false;
        }
        let Ok(rd) = std::fs::read_dir(d) else { return false };
        for e in rd.flatten() {
            let name = e.file_name();
            let name = name.to_string_lossy();
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_file() && name == "lombok.config" {
                return true;
            }
            if ft.is_dir() && !name.starts_with('.') && !matches!(name.as_ref(), "target" | "build" | "node_modules" | "out" | "bin") && walk(&e.path(), depth + 1) {
                return true;
            }
        }
        false
    }
    walk(root, 0)
}

fn fits(m: &Method, n: usize) -> bool {
    m.params.len() == n || (m.varargs && n + 1 >= m.params.len())
}

fn method_label(m: &Method, owner: &str) -> String {
    let name = if m.is_ctor() { model::simple_name(owner).to_string() } else { m.name.clone() };
    let params: Vec<String> = m.params.iter().map(|p| p.display()).collect();
    format!("{name}({})", params.join(","))
}

/// Does the type mention one of these type variables?
fn mentions(t: &Ty, vars: &HashSet<&str>) -> bool {
    match t {
        Ty::Var(v) => vars.contains(v.as_str()),
        Ty::Class(_, args) => args.iter().any(|a| mentions(a, vars)),
        Ty::Array(e) => mentions(e, vars),
        Ty::Wild(Some((_, b))) => mentions(b, vars),
        _ => false,
    }
}

fn top_level(bin: &str) -> &str {
    bin.split('$').next().unwrap_or(bin)
}

pub struct Checker<'a> {
    w: &'a World,
    u: &'a Unit,
    out: Vec<Value>,
    opaque: RefCell<HashMap<String, bool>>,
    sure: RefCell<HashMap<String, bool>>,
}

impl<'a> Checker<'a> {
    pub fn run(w: &'a World, u: &'a Unit) -> Vec<Value> {
        let mut c = Checker { w, u, out: Vec::new(), opaque: RefCell::new(HashMap::new()), sure: RefCell::new(HashMap::new()) };
        let mut stack = vec![u.root()];
        while let Some(n) = stack.pop() {
            if c.out.len() > 100 {
                break;
            }
            if n.is_error() || n.is_missing() || matches!(n.kind(), "import_declaration" | "package_declaration" | "line_comment" | "block_comment") {
                continue;
            }
            if !n.has_error() {
                c.check(n);
            }
            let mut cur = n.walk();
            stack.extend(n.children(&mut cur));
        }
        c.out
    }

    fn t(&self, n: Node) -> &'a str {
        self.u.t(n)
    }

    fn push(&mut self, n: Node, severity: u8, code: &str, message: String) {
        self.out.push(diag(self.u, n.start_byte(), n.end_byte(), severity, code, &message));
    }

    fn check(&mut self, n: Node) {
        match n.kind() {
            "method_invocation" => self.call(n),
            "field_access" => self.field_access(n),
            "identifier" => self.name(n),
            "object_creation_expression" => self.new_object(n),
            "local_variable_declaration" => {
                self.duplicate_local(n);
                self.declaration(n);
            }
            "field_declaration" => {
                self.record_field(n);
                self.declaration(n);
            }
            "assignment_expression" => {
                self.final_assign(n);
                self.assignment(n);
            }
            "binary_expression" => self.divzero(n),
            "if_statement" => {
                if field(n, "consequence").map_or(false, |c| c.kind() == ";") {
                    let cond = field(n, "condition").unwrap_or(n);
                    self.push(cond, 2, "compiler.warn.empty.if", "empty statement after if".into());
                }
            }
            "switch_block" => self.fallthrough(n),
            "finally_clause" => {
                if let Some(b) = named_children(n).into_iter().find(|b| b.kind() == "block") {
                    let last = named_children(b).into_iter().filter(|s| !s.kind().ends_with("comment")).last();
                    if last.map_or(false, |s| matches!(s.kind(), "return_statement" | "throw_statement" | "break_statement" | "continue_statement")) {
                        self.push(b, 2, "compiler.warn.finally.cannot.complete", "finally clause cannot complete normally".into());
                    }
                }
            }
            "cast_expression" => self.redundant_cast(n),
            "method_declaration" => self.missing_return(n),
            "block" => self.unreachable(n),
            "return_statement" => self.return_value(n),
            "update_expression" => self.final_assign(n),
            _ => {}
        }
    }

    // ------------------------------------------------------------------ certainty

    /// Inside an anonymous class or an enum constant's body, unqualified names may be
    /// inherited from a type the enclosing-class chain does not show.
    fn in_anonymous(&self, n: Node) -> bool {
        let mut cur = n.parent();
        while let Some(c) = cur {
            if c.kind() == "class_body" && c.parent().map_or(false, |p| matches!(p.kind(), "object_creation_expression" | "enum_constant")) {
                return true;
            }
            cur = c.parent();
        }
        false
    }

    /// A class whose members the model may not show: it uses a Lombok annotation the model
    /// does not emulate, or the project has a lombok.config, or it is a Lombok builder.
    fn opaque(&self, bin: &str) -> bool {
        if let Some(v) = self.opaque.borrow().get(bin) {
            return *v;
        }
        let v = self.compute_opaque(bin);
        self.opaque.borrow_mut().insert(bin.to_string(), v);
        v
    }

    fn compute_opaque(&self, bin: &str) -> bool {
        let w = self.w;
        let Some(m) = w.model(bin) else { return true };
        if m.methods.iter().any(|x| x.lombok == Some("Builder")) && bin.ends_with("Builder") {
            return true;
        }
        let Some(Loc::Source(id)) = w.index.classes.get(top_level(bin)).copied() else { return false };
        let Some(unit) = w.unit_of_file(id) else { return true };
        if !World::uses_lombok(&unit.ctx) {
            return false;
        }
        if w.lombok_config {
            return true;
        }
        let Some(decl) = crate::analysis::find_type_decl(&unit, bin) else { return true };
        let mut stack = vec![decl];
        while let Some(n) = stack.pop() {
            if matches!(n.kind(), "marker_annotation" | "annotation") {
                let name = field(n, "name").map(|x| syntax::compact(unit.t(x))).unwrap_or_default();
                let simple = name.rsplit('.').next().unwrap_or("");
                let lombok = name.starts_with("lombok.")
                    || unit.ctx.single.iter().any(|s| s.starts_with("lombok.") && s.rsplit('.').next() == Some(simple))
                    || (unit.ctx.on_demand.iter().any(|s| s == "lombok" || s.starts_with("lombok."))
                        && (w.index.has(&format!("lombok.{simple}")) || w.index.has(&format!("lombok.experimental.{simple}"))));
                if lombok && !LOMBOK_KNOWN.contains(&simple) {
                    return true;
                }
                continue;
            }
            let mut c = n.walk();
            stack.extend(n.children(&mut c));
        }
        false
    }

    /// Does the model show every member of the type? Every supertype loads and none is opaque.
    fn sure(&self, ty: &Ty) -> bool {
        let name = match ty {
            Ty::Array(_) => return true,
            Ty::Class(n, _) => n.clone(),
            _ => return false,
        };
        if let Some(v) = self.sure.borrow().get(&name) {
            return *v;
        }
        let mut ok = true;
        let mut seen = HashSet::new();
        let mut queue = vec![name.clone()];
        while let Some(c) = queue.pop() {
            if !seen.insert(c.clone()) {
                continue;
            }
            if seen.len() > 64 || self.opaque(&c) {
                ok = false;
                break;
            }
            let Some(m) = self.w.model(&c) else {
                ok = false;
                break;
            };
            for s in m.sup.iter().chain(&m.ifaces) {
                match s.class_name() {
                    Some(sn) => queue.push(sn.to_string()),
                    None => {
                        ok = false;
                        break;
                    }
                }
            }
        }
        self.sure.borrow_mut().insert(name, ok);
        ok
    }

    /// How surely the type of an expression is known, independent of the heuristics type_of
    /// uses for overloads, lambdas and inferred generics: 0 not, 1 its class, 2 its class and
    /// type arguments.
    fn cert(&self, n: Node, d: u32) -> u8 {
        if d > 40 {
            return 0;
        }
        let d = d + 1;
        match n.kind() {
            "null_literal" => 0,
            "this" => {
                if self.in_anonymous(n) {
                    0
                } else {
                    2
                }
            }
            k if k.ends_with("literal") || matches!(k, "text_block" | "true" | "false" | "array_creation_expression" | "cast_expression" | "instanceof_expression") => 2,
            "identifier" => match self.w.resolve_name(self.u, n, self.t(n), 0) {
                Some(Sym::Local { decl, .. }) => self.local_cert(decl, d),
                Some(Sym::Field { .. }) | Some(Sym::Type(_)) | Some(Sym::Pkg(_)) => 2,
                Some(Sym::Method { .. }) => 0,
                None => 0,
            },
            "parenthesized_expression" => named_children(n).first().map_or(0, |x| self.cert(*x, d)),
            "object_creation_expression" => {
                if has_class_body(n) {
                    0
                } else if field(n, "type").map_or(false, |t| self.t(t).replace(' ', "").ends_with("<>")) {
                    1
                } else {
                    2
                }
            }
            "field_access" => {
                let Some(o) = field(n, "object") else { return 0 };
                let Some(fname) = field(n, "field") else { return 0 };
                let (t, c) = match self.w.type_of(self.u, o) {
                    ExprTy::Pkg(_) => return 2,
                    ExprTy::Type(c) => (Ty::class(&c), 2),
                    ExprTy::Val(t) => (t, self.cert(o, d)),
                    ExprTy::None => return 0,
                };
                if c == 0 {
                    return 0;
                }
                let name = self.t(fname);
                match self.w.fields_of(&t).into_iter().find(|(_, f, _)| f.name == name) {
                    Some((_, f, _)) if f.ty.contains_var() => {
                        if c == 2 {
                            2
                        } else {
                            0
                        }
                    }
                    Some(_) => 2,
                    // a member class in a qualified name
                    None => 2,
                }
            }
            "method_invocation" => {
                let Some(name) = field(n, "name").map(|x| self.t(x)) else { return 0 };
                let nargs = field(n, "arguments").map(|a| named_children(a).len()).unwrap_or(0);
                let c = match field(n, "object") {
                    Some(o) if o.kind() == "super" => 2,
                    Some(o) => match self.w.type_of(self.u, o) {
                        ExprTy::Type(_) => 2,
                        _ => self.cert(o, d),
                    },
                    None => {
                        if self.in_anonymous(n) {
                            0
                        } else {
                            2
                        }
                    }
                };
                if c == 0 {
                    return 0;
                }
                let cands: Vec<_> = self.w.call_candidates(self.u, n, name, 0).into_iter().filter(|(_, m, _)| fits(m, nargs)).collect();
                if cands.len() != 1 {
                    return 0;
                }
                let m = &cands[0].1;
                let own: HashSet<&str> = m.tparams.iter().map(|(v, _)| v.as_str()).collect();
                if mentions(&m.ret, &own) {
                    return 0;
                }
                if m.ret.contains_var() {
                    if c == 2 {
                        2
                    } else {
                        0
                    }
                } else {
                    2
                }
            }
            "array_access" => {
                if field(n, "array").map_or(0, |a| self.cert(a, d)) == 2 {
                    2
                } else {
                    0
                }
            }
            "binary_expression" => {
                let op = field(n, "operator").map(|o| self.t(o)).unwrap_or("");
                if matches!(op, "==" | "!=" | "<" | ">" | "<=" | ">=" | "&&" | "||") {
                    return 2;
                }
                let both = [field(n, "left"), field(n, "right")].iter().all(|x| x.map_or(false, |x| self.cert(x, d) >= 1));
                if both {
                    2
                } else {
                    0
                }
            }
            "unary_expression" => {
                if field(n, "operator").map_or(false, |o| self.t(o) == "!") {
                    2
                } else {
                    field(n, "operand").map_or(0, |o| self.cert(o, d))
                }
            }
            _ => 0,
        }
    }

    /// How surely a local's type is known, from its declaration (`decl` is its name).
    fn local_cert(&self, decl: (usize, usize), d: u32) -> u8 {
        let Some(nn) = self.u.root().descendant_for_byte_range(decl.0, decl.1) else { return 0 };
        let Some(p) = nn.parent() else { return 0 };
        let written = |t: Option<Node>| match t {
            Some(t) if self.t(t) != "var" && !self.t(t).contains('|') => 2,
            _ => 0,
        };
        match p.kind() {
            "variable_declarator" => {
                let Some(g) = p.parent() else { return 0 };
                match field(g, "type") {
                    Some(t) if self.t(t) == "var" => field(p, "value").map_or(0, |v| self.cert(v, d)),
                    Some(_) => 2,
                    None => 0,
                }
            }
            "formal_parameter" | "spread_parameter" | "enhanced_for_statement" | "resource" => written(field(p, "type")),
            "catch_formal_parameter" => {
                if named_children(p).iter().any(|c| c.kind() == "catch_type" && self.t(*c).contains('|')) {
                    0
                } else {
                    2
                }
            }
            "type_pattern" | "instanceof_expression" | "record_pattern_component" => 2,
            _ => 0,
        }
    }

    /// A value's type when the model surely knows its members.
    fn sure_value(&self, obj: Node) -> Option<(Ty, bool)> {
        if self.cert(obj, 0) == 0 {
            return None;
        }
        let (t, is_type) = match self.w.type_of(self.u, obj) {
            ExprTy::Val(t) => (t.upper(), false),
            ExprTy::Type(c) => (Ty::class(&c), true),
            _ => return None,
        };
        match &t {
            Ty::Class(..) | Ty::Array(_) if self.sure(&t) => Some((t, is_type)),
            _ => None,
        }
    }

    /// The names a simple name could come from are all known: every enclosing class and
    /// every static import loads.
    fn scope_sure(&self, n: Node, name: &str) -> bool {
        if self.in_anonymous(n) {
            return false;
        }
        for (c, mem) in &self.u.ctx.statics {
            if mem == name || mem == "*" {
                match self.w.index.lookup_dotted(c) {
                    Some(b) if self.sure(&Ty::class(&b)) => {}
                    _ => return false,
                }
            }
        }
        let classes = self.w.enclosing_classes(self.u, n);
        !classes.is_empty() && classes.iter().all(|c| self.w.model(c).map_or(false, |m| self.sure(&m.this_type())))
    }

    /// javac does not warn about deprecated things used inside the same outermost class,
    /// nor inside something itself deprecated.
    fn deprecation_applies(&self, n: Node, owner: &str) -> bool {
        let here = self.w.enclosing_classes(self.u, n);
        if here.last().map_or(false, |t| top_level(t) == top_level(owner)) {
            return false;
        }
        let mut cur = n.parent();
        while let Some(c) = cur {
            if matches!(c.kind(), "method_declaration" | "constructor_declaration" | "field_declaration") || syntax::is_type_decl(c.kind()) {
                if syntax::modifiers(c, &self.u.text).annotation("Deprecated").is_some() {
                    return false;
                }
            }
            cur = c.parent();
        }
        true
    }

    fn deprecated(&mut self, at: Node, access: u16, what: String, owner: &str) {
        if !acc_has(access, ACC_X_DEPRECATED) || !self.deprecation_applies(at, owner) {
            return;
        }
        let owner = model::dotted(owner);
        if acc_has(access, ACC_X_REMOVAL) {
            self.push(at, 2, "compiler.warn.has.been.deprecated.for.removal", format!("{what} in {owner} has been deprecated and marked for removal"));
        } else {
            self.push(at, 2, "compiler.warn.has.been.deprecated", format!("{what} in {owner} has been deprecated"));
        }
    }

    // ------------------------------------------------------------------ members

    fn call(&mut self, n: Node) {
        let Some(name_n) = field(n, "name") else { return };
        let name = self.t(name_n).to_string();
        let args = field(n, "arguments").map(named_children).unwrap_or_default();
        let obj = field(n, "object");
        let (cands, location, via_value): (Vec<(String, Method, Env)>, String, bool) = match obj {
            Some(o) => {
                if o.kind() == "super" || (o.kind() == "this" && self.in_anonymous(n)) {
                    return;
                }
                let Some((t, is_type)) = self.sure_value(o) else { return };
                let c = self.w.methods_of(&t).into_iter().filter(|(_, m, _)| m.name == name).collect();
                let loc = if is_type { format!("class {}", t.display()) } else { format!("variable of type {}", t.display()) };
                (c, loc, !is_type)
            }
            None => {
                if !self.scope_sure(n, &name) {
                    return;
                }
                let loc = self.w.enclosing_classes(self.u, n).first().map(|c| format!("class {}", model::dotted(c))).unwrap_or_default();
                (self.w.call_candidates(self.u, n, &name, 0), loc, false)
            }
        };
        if cands.is_empty() {
            self.push(name_n, 1, "compiler.err.cant.resolve.location.args", format!("cannot find symbol\n  symbol:   method {name}\n  location: {location}"));
            return;
        }
        let fitting: Vec<&(String, Method, Env)> = cands.iter().filter(|(_, m, _)| fits(m, args.len())).collect();
        if fitting.is_empty() {
            if cands.len() == 1 {
                let (owner, m, _) = &cands[0];
                self.push(name_n, 1, "compiler.err.cant.apply.symbol", format!(
                    "method {name} in {} cannot be applied to given types;\n  reason: actual and formal argument lists differ in length",
                    model::dotted(owner)
                ));
                let _ = m;
            } else {
                self.push(name_n, 1, "compiler.err.cant.apply.symbols", format!("no suitable method found for {name} with {} arguments", args.len()));
            }
            return;
        }
        if fitting.iter().all(|(_, m, _)| acc_has(m.access, ACC_X_DEPRECATED)) {
            let (owner, m, _) = fitting[0].clone();
            self.deprecated(name_n, m.access & fitting.iter().fold(0xFFFF, |a, (_, x, _)| a & x.access), method_label(&m, &owner), &owner);
        }
        if via_value && fitting.iter().all(|(_, m, _)| m.is_static()) {
            let owner = model::simple_name(&fitting[0].0).to_string();
            self.push(n, 2, "compiler.warn.static.not.qualified.by.type", format!("static method should be qualified by type name, {owner}, instead of by an expression"));
        }
        let here = self.w.enclosing_classes(self.u, n);
        let (owner, m, _) = fitting[0].clone();
        if fitting.iter().all(|(_, m, _)| acc_has(m.access, crate::classfile::ACC_PRIVATE)) && here.last().map_or(false, |t| top_level(t) != top_level(&owner)) {
            self.push(name_n, 1, "compiler.err.report.access", format!("{} has private access in {}", method_label(&m, &owner), model::dotted(&owner)));
            return;
        }
        if obj.is_none() && here.first() == Some(&owner) && fitting.iter().all(|(_, m, _)| !m.is_static()) && self.static_context(n) {
            self.push(name_n, 1, "compiler.err.non-static.cant.be.ref", format!("non-static method {} cannot be referenced from a static context", method_label(&m, &owner)));
            return;
        }
        let applicable: Vec<&Method> = fitting.iter().map(|(_, c, _)| c).filter(|c| self.may_apply(c, &args)).collect();
        let th = common_throws(applicable.iter().map(|c| &c.throws));
        self.unreported(n, &th);
        // one method of that name: its parameter types decide
        if cands.len() == 1 && !m.varargs && m.tparams.is_empty() {
            for (p, a) in m.params.iter().zip(&args) {
                if p.contains_var() {
                    continue;
                }
                if let Some(at) = self.certain_type(*a) {
                    if let Some(msg) = self.incompatible(p, &at, *a) {
                        let reason = msg.trim_start_matches("incompatible types: ").to_string();
                        self.push(*a, 1, "compiler.err.cant.apply.symbol", format!(
                            "method {name} in {} cannot be applied to given types;\n  reason: argument mismatch; {reason}",
                            model::dotted(&owner)
                        ));
                        return;
                    }
                }
            }
        }
    }

    /// Is `n` in a static method, static initializer or static field initializer of its class?
    fn static_context(&self, n: Node) -> bool {
        let mut cur = n.parent();
        while let Some(c) = cur {
            match c.kind() {
                "class_body" | "interface_body" | "enum_body" | "enum_body_declarations" | "constructor_declaration" | "compact_constructor_declaration" => return false,
                "static_initializer" => return true,
                "method_declaration" | "field_declaration" => return syntax::modifiers(c, &self.u.text).has("static"),
                _ => {}
            }
            cur = c.parent();
        }
        false
    }

    /// The enclosing method's declaration, unless a lambda is closer.
    fn enclosing_method(&self, n: Node) -> Option<Node<'a>> {
        let mut cur = n.parent();
        while let Some(c) = cur {
            match c.kind() {
                "lambda_expression" | "class_body" | "constructor_declaration" | "static_initializer" => return None,
                "method_declaration" => {
                    // SAFETY of lifetimes: nodes of self.u's tree live as long as 'a
                    return self.u.root().descendant_for_byte_range(c.start_byte(), c.end_byte()).filter(|x| x.kind() == "method_declaration" && x.start_byte() == c.start_byte());
                }
                _ => {}
            }
            cur = c.parent();
        }
        None
    }

    fn missing_return(&mut self, n: Node) {
        let (Some(t), Some(body)) = (field(n, "type"), field(n, "body")) else { return };
        if t.kind() == "void_type" {
            return;
        }
        if self.completes_normally(body) == Some(true) {
            let e = body.end_byte();
            self.out.push(diag(self.u, e.saturating_sub(1), e, 1, "compiler.err.missing.ret.stmt", "missing return statement"));
        }
    }

    fn unreachable(&mut self, n: Node) {
        let stmts: Vec<Node> = named_children(n);
        for pair in stmts.windows(2) {
            if matches!(pair[0].kind(), "return_statement" | "throw_statement" | "break_statement" | "continue_statement" | "yield_statement") {
                self.push(pair[1], 1, "compiler.err.unreachable.stmt", "unreachable statement".into());
                return;
            }
        }
    }

    fn return_value(&mut self, n: Node) {
        let Some(m) = self.enclosing_method(n) else { return };
        let Some(t) = field(m, "type") else { return };
        let value = named_children(n).into_iter().next();
        match (t.kind() == "void_type", value) {
            (true, Some(v)) => self.push(v, 1, "compiler.err.prob.found.req", "incompatible types: unexpected return value".into()),
            (false, None) => self.push(n, 1, "compiler.err.prob.found.req", "missing return value".into()),
            (false, Some(v)) => {
                let d = self.w.ty_of_type(self.u, t);
                if let Some(vt) = self.certain_type(v) {
                    if let Some(msg) = self.incompatible(&d, &vt, v) {
                        self.push(v, 1, "compiler.err.prob.found.req", msg);
                    }
                }
            }
            (true, None) => {}
        }
    }

    /// Records cannot declare instance fields.
    fn record_field(&mut self, n: Node) {
        let in_record = n.parent().filter(|b| b.kind() == "class_body").and_then(|b| b.parent()).map_or(false, |r| r.kind() == "record_declaration");
        if in_record && !syntax::modifiers(n, &self.u.text).has("static") {
            self.push(n, 1, "compiler.err.record.cannot.declare.instance.fields", "field declaration must be static
  (consider replacing field with record component)".into());
        }
    }

    /// `int x` where a local or parameter `x` of the same method is already in scope.
    fn duplicate_local(&mut self, n: Node) {
        // the class member this statement is in
        let mut member = n;
        while let Some(p) = member.parent() {
            if matches!(p.kind(), "class_body" | "enum_body_declarations" | "interface_body" | "program") {
                break;
            }
            member = p;
        }
        if member.id() == n.id() {
            return;
        }
        for d in named_children(n).into_iter().filter(|c| c.kind() == "variable_declarator") {
            let Some(nn) = field(d, "name") else { continue };
            let name = self.t(nn).to_string();
            let Some(Sym::Local { decl, .. }) = self.w.find_local(self.u, n, &name, 0) else { continue };
            if decl.0 < member.start_byte() || decl.1 > member.end_byte() {
                continue;
            }
            let Some(prev) = self.u.root().descendant_for_byte_range(decl.0, decl.1) else { continue };
            let Some(pp) = prev.parent() else { continue };
            if !matches!(pp.kind(), "variable_declarator" | "formal_parameter" | "catch_formal_parameter" | "enhanced_for_statement" | "resource") {
                continue;
            }
            // nothing between the two that starts a new class (anonymous or local)
            let mut cur = n.parent();
            let mut crosses = false;
            while let Some(c) = cur {
                if c.start_byte() <= decl.0 && c.end_byte() >= decl.1 {
                    break;
                }
                if matches!(c.kind(), "class_body" | "class_declaration" | "record_declaration" | "enum_declaration" | "interface_declaration") {
                    crosses = true;
                }
                cur = c.parent();
            }
            if crosses {
                continue;
            }
            let owner = match member.kind() {
                "method_declaration" => {
                    let mname = field(member, "name").map(|x| self.t(x).to_string()).unwrap_or_default();
                    let params: Vec<String> = field(member, "parameters")
                        .map(named_children)
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|p| field(p, "type").map(|t| self.t(t).to_string()))
                        .collect();
                    format!("method {mname}({})", params.join(","))
                }
                "constructor_declaration" => {
                    let cname = field(member, "name").map(|x| self.t(x).to_string()).unwrap_or_default();
                    format!("constructor {cname}")
                }
                _ => "this scope".to_string(),
            };
            self.push(nn, 1, "compiler.err.already.defined", format!("variable {name} is already defined in {owner}"));
        }
    }

    /// `x = ...` or `x++` on a final local or parameter.
    fn final_assign(&mut self, n: Node) {
        let target = match n.kind() {
            "assignment_expression" => field(n, "left"),
            _ => named_children(n).into_iter().find(|c| c.kind() == "identifier"),
        };
        let Some(l) = target.filter(|l| l.kind() == "identifier") else { return };
        let Some(Sym::Local { decl, .. }) = self.w.find_local(self.u, l, self.t(l), 0) else { return };
        let Some(nn) = self.u.root().descendant_for_byte_range(decl.0, decl.1) else { return };
        let Some(p) = nn.parent() else { return };
        let is_final = match p.kind() {
            "variable_declarator" => field(p, "value").is_some() && p.parent().map_or(false, |g| syntax::modifiers(g, &self.u.text).has("final")),
            "formal_parameter" | "catch_formal_parameter" => syntax::modifiers(p, &self.u.text).has("final"),
            _ => false,
        };
        if is_final {
            let name = self.t(l).to_string();
            self.push(l, 1, "compiler.err.cant.assign.val.to.var", format!("cannot assign a value to final variable {name}"));
        }
    }

    fn field_access(&mut self, n: Node) {
        let Some(fname) = field(n, "field").filter(|f| f.kind() == "identifier") else { return };
        let Some(obj) = field(n, "object") else { return };
        if obj.kind() == "super" || (obj.kind() == "this" && self.in_anonymous(n)) {
            return;
        }
        let name = self.t(fname).to_string();
        let Some((t, is_type)) = self.sure_value(obj) else { return };
        if let Some((owner, f, _)) = self.w.fields_of(&t).into_iter().find(|(_, f, _)| f.name == name) {
            self.deprecated(fname, f.access, name.clone(), &owner);
            if !is_type && acc_has(f.access, crate::classfile::ACC_STATIC) && !f.enum_constant && t.class_name().is_some() {
                let owner = model::simple_name(&owner).to_string();
                self.push(n, 2, "compiler.warn.static.not.qualified.by.type", format!("static variable should be qualified by type name, {owner}, instead of by an expression"));
            }
            return;
        }
        if is_type {
            if let Some(c) = t.class_name() {
                if self.w.member_type(c, &name, 0).is_some() {
                    return;
                }
            }
        }
        // `a.b` that is the start of a qualified type name in an expression: leave it
        if n.parent().map_or(false, |p| p.kind() == "field_access" && field(p, "object") == Some(n)) && is_type {
            return;
        }
        self.push(fname, 1, "compiler.err.cant.resolve.location", format!("cannot find symbol\n  symbol:   variable {name}\n  location: {}", if is_type { format!("class {}", t.display()) } else { format!("variable of type {}", t.display()) }));
    }

    fn name(&mut self, n: Node) {
        let Some(p) = n.parent() else { return };
        let checked = match p.kind() {
            "argument_list" | "binary_expression" | "assignment_expression" | "return_statement" | "parenthesized_expression"
            | "update_expression" | "array_access" | "ternary_expression" | "array_initializer" | "throw_statement"
            | "expression_statement" | "yield_statement" => true,
            "unary_expression" => field(p, "operand") == Some(n),
            "variable_declarator" => field(p, "value") == Some(n),
            "method_invocation" | "field_access" => field(p, "object") == Some(n),
            "cast_expression" | "enhanced_for_statement" => field(p, "value") == Some(n),
            "instanceof_expression" => field(p, "left") == Some(n),
            "lambda_expression" => field(p, "body") == Some(n),
            _ => false,
        };
        if !checked {
            return;
        }
        let name = self.t(n).to_string();
        if let Some(sym) = self.w.resolve_name(self.u, n, &name, 0) {
            if let Sym::Field { owner, field: f, .. } = sym {
                if p.kind() != "variable_declarator" || field(p, "name") != Some(n) {
                    self.deprecated(n, f.access, name, &owner);
                }
            }
            return;
        }
        if self.w.resolve_simple(self.u, n, &name) == Err(true) || !self.scope_sure(n, &name) {
            return;
        }
        let loc = self.w.enclosing_classes(self.u, n).first().map(|c| model::dotted(c)).unwrap_or_default();
        self.push(n, 1, "compiler.err.cant.resolve.location", format!("cannot find symbol\n  symbol:   variable {name}\n  location: class {loc}"));
    }

    fn new_object(&mut self, n: Node) {
        if has_class_body(n) {
            return;
        }
        let Some(tn) = field(n, "type") else { return };
        let Ty::Class(bin, _) = self.w.ty_of_type(self.u, tn) else { return };
        if self.opaque(&bin) {
            return;
        }
        let Some(m) = self.w.model(&bin) else { return };
        if m.kind == model::Kind::Interface || (m.kind == model::Kind::Class && acc_has(m.access, crate::classfile::ACC_ABSTRACT)) {
            let simple = model::dotted(&bin);
            self.push(tn, 1, "compiler.err.abstract.cant.be.instantiated", format!("{simple} is abstract; cannot be instantiated"));
            return;
        }
        if m.kind != model::Kind::Class && m.kind != model::Kind::Record {
            return;
        }
        let ctors: Vec<Method> = m.methods.iter().filter(|x| x.is_ctor()).cloned().collect();
        if ctors.is_empty() || ctors.iter().any(|c| c.lombok.is_some()) {
            return;
        }
        let nargs = field(n, "arguments").map(|a| named_children(a).len()).unwrap_or(0);
        let fitting: Vec<&Method> = ctors.iter().filter(|c| fits(c, nargs)).collect();
        let simple = model::simple_name(&bin).to_string();
        if fitting.is_empty() {
            if ctors.len() == 1 {
                self.push(tn, 1, "compiler.err.cant.apply.symbol", format!(
                    "constructor {simple} in class {} cannot be applied to given types;\n  reason: actual and formal argument lists differ in length",
                    model::dotted(&bin)
                ));
            } else {
                self.push(tn, 1, "compiler.err.cant.apply.symbols", format!("no suitable constructor found for {simple} with {nargs} arguments"));
            }
            return;
        }
        if fitting.iter().all(|c| acc_has(c.access, ACC_X_DEPRECATED)) {
            let access = fitting.iter().fold(0xFFFF, |a, c| a & c.access);
            self.deprecated(tn, access, method_label(fitting[0], &bin), &bin);
        }
        let args = field(n, "arguments").map(named_children).unwrap_or_default();
        let applicable: Vec<&Method> = fitting.iter().copied().filter(|c| self.may_apply(c, &args)).collect();
        let th = common_throws(applicable.iter().map(|c| &c.throws));
        self.unreported(n, &th);
    }

    /// False when an argument of certain type surely cannot be passed to its parameter.
    fn may_apply(&self, m: &Method, args: &[Node]) -> bool {
        if m.varargs || !m.tparams.is_empty() {
            return true;
        }
        for (p, a) in m.params.iter().zip(args) {
            if p.contains_var() {
                continue;
            }
            let Some(at) = self.certain_type(*a) else { continue };
            if self.incompatible(p, &at, *a).is_some() {
                return false;
            }
            if let (Some(pc), Some(ac), Ty::Class(..), Ty::Class(..)) = (p.class_name(), at.class_name(), p, &at) {
                if self.w.model(pc).is_some() && self.sure(&at) && !self.w.is_subclass(ac, pc) {
                    return false;
                }
            }
        }
        true
    }

    /// A checked exception a call throws that no enclosing `catch` or `throws` covers.
    fn unreported(&mut self, at: Node, throws: &[Ty]) {
        for t in throws {
            let Some(c) = t.class_name().map(str::to_string) else { continue };
            if t.contains_var() || !self.sure(t) {
                continue;
            }
            if !self.w.is_subclass(&c, "java.lang.Throwable") || self.w.is_subclass(&c, "java.lang.RuntimeException") || self.w.is_subclass(&c, "java.lang.Error") {
                continue;
            }
            match self.handled(at, &c) {
                Some(false) => {
                    self.push(at, 1, "compiler.err.unreported.exception.need.to.catch.or.throw", format!(
                        "unreported exception {}; must be caught or declared to be thrown",
                        model::dotted(&c)
                    ));
                    return;
                }
                _ => {}
            }
        }
    }

    /// Some(true) when a catch or throws clause covers `exc` at `at`, Some(false) when
    /// surely none does, None when unsure (lambdas, initializers, unknown types).
    fn handled(&self, at: Node, exc: &str) -> Option<bool> {
        let covers = |types: Vec<Node>| -> Option<bool> {
            let mut unsure = false;
            for tn in types {
                match self.w.ty_of_type(self.u, tn).class_name() {
                    Some(k) if self.w.model(k).is_some() => {
                        if self.w.is_subclass(exc, k) {
                            return Some(true);
                        }
                    }
                    _ => unsure = true,
                }
            }
            if unsure { None } else { Some(false) }
        };
        let mut child = at;
        let mut cur = at.parent();
        while let Some(c) = cur {
            match c.kind() {
                "lambda_expression" | "class_body" | "static_initializer" | "enum_body" | "interface_body" | "record_declaration" | "compact_constructor_declaration" => return None,
                "try_statement" | "try_with_resources_statement" => {
                    if !matches!(child.kind(), "catch_clause" | "finally_clause") {
                        for cc in named_children(c).into_iter().filter(|x| x.kind() == "catch_clause") {
                            let Some(p) = named_children(cc).into_iter().find(|x| x.kind() == "catch_formal_parameter") else { return None };
                            let Some(ct) = named_children(p).into_iter().find(|x| x.kind() == "catch_type") else { return None };
                            match covers(named_children(ct)) {
                                Some(true) => return Some(true),
                                None => return None,
                                Some(false) => {}
                            }
                        }
                    }
                }
                "method_declaration" | "constructor_declaration" => {
                    let mods = syntax::modifiers(c, &self.u.text);
                    if self.u.text[c.start_byte()..c.end_byte()].split('{').next().unwrap_or("").contains("SneakyThrows") || mods.has("native") {
                        return None;
                    }
                    let types: Vec<Node> = named_children(c).into_iter().filter(|x| x.kind() == "throws").flat_map(named_children).collect();
                    return covers(types);
                }
                _ => {}
            }
            child = c;
            cur = c.parent();
        }
        None
    }

    // ------------------------------------------------------------------ types

    /// The type of an expression when it is certain: a literal, a local or field with a
    /// declared type, or a call whose every candidate returns the same plain type.
    fn certain_type(&self, v: Node) -> Option<Ty> {
        let lit = |s: &'static str| Some(Ty::Prim(s));
        match v.kind() {
            "string_literal" | "text_block" => Some(Ty::string()),
            "true" | "false" => lit("boolean"),
            "character_literal" => lit("char"),
            "decimal_integer_literal" | "hex_integer_literal" | "octal_integer_literal" | "binary_integer_literal" => {
                if self.t(v).ends_with(['l', 'L']) {
                    lit("long")
                } else {
                    lit("int")
                }
            }
            "decimal_floating_point_literal" | "hex_floating_point_literal" => {
                if self.t(v).ends_with(['f', 'F']) {
                    lit("float")
                } else {
                    lit("double")
                }
            }
            "parenthesized_expression" => named_children(v).first().and_then(|x| self.certain_type(*x)),
            "identifier" | "field_access" | "method_invocation" | "array_access" if self.cert(v, 0) == 2 => match self.w.type_of(self.u, v) {
                ExprTy::Val(t) if t.is_known() && !t.contains_var() => Some(t),
                _ => None,
            },
            _ => None,
        }
    }

    fn category(t: &Ty) -> Option<&'static str> {
        match t {
            Ty::Prim("boolean") => Some("boolean"),
            Ty::Prim("void") => None,
            Ty::Prim(_) => Some("number"),
            Ty::Class(c, _) => match c.as_str() {
                "java.lang.String" => Some("String"),
                "java.lang.Boolean" => Some("boolean"),
                "java.lang.Integer" | "java.lang.Long" | "java.lang.Short" | "java.lang.Byte" | "java.lang.Character" | "java.lang.Double"
                | "java.lang.Float" => Some("number"),
                _ => None,
            },
            _ => None,
        }
    }

    fn rank(p: &str) -> Option<u8> {
        Some(match p {
            "byte" => 1,
            "short" | "char" => 2,
            "int" => 3,
            "long" => 4,
            "float" => 5,
            "double" => 6,
            _ => return None,
        })
    }

    /// javac's message when a value of `v` cannot initialize a `d`, if it surely cannot.
    fn incompatible(&self, d: &Ty, v: &Ty, value: Node) -> Option<String> {
        let (dc, vc) = (Self::category(d)?, Self::category(v)?);
        let (dn, vn) = (d.display(), v.display());
        if dc != vc {
            return Some(format!("incompatible types: {vn} cannot be converted to {dn}"));
        }
        match (d, v) {
            (Ty::Prim(dp), Ty::Prim(vp)) if dc == "number" => {
                let (r1, r2) = (Self::rank(dp)?, Self::rank(vp)?);
                // an int constant fits a narrower type: leave int sources alone
                if r2 > r1 && *vp != "int" && !(*dp == "char" && *vp == "short") {
                    return Some(format!("incompatible types: possible lossy conversion from {vp} to {dp}"));
                }
                None
            }
            (Ty::Class(dcn, _), Ty::Prim(vp)) if dc == "number" => {
                let boxed = v.boxed();
                let literal = value.kind().ends_with("literal");
                let ok = boxed.class_name() == Some(dcn.as_str())
                    || (literal && *vp == "int" && matches!(dcn.as_str(), "java.lang.Short" | "java.lang.Byte" | "java.lang.Character"));
                if ok {
                    None
                } else {
                    Some(format!("incompatible types: {vn} cannot be converted to {dn}"))
                }
            }
            _ => None,
        }
    }

    fn declaration(&mut self, n: Node) {
        let Some(tn) = field(n, "type") else { return };
        if self.t(tn) == "var" {
            return;
        }
        let d = self.w.ty_of_type(self.u, tn);
        for decl in named_children(n).into_iter().filter(|c| c.kind() == "variable_declarator") {
            if field(decl, "dimensions").is_some() {
                continue;
            }
            let Some(v) = field(decl, "value") else { continue };
            if let Some(vt) = self.certain_type(v) {
                if let Some(msg) = self.incompatible(&d, &vt, v) {
                    self.push(v, 1, "compiler.err.prob.found.req", msg);
                }
            }
        }
    }

    fn assignment(&mut self, n: Node) {
        let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) else { return };
        if l.kind() != "identifier" || self.t(field(n, "operator").unwrap_or(n)) != "=" {
            return;
        }
        let Some(ty) = self.certain_type(l) else { return };
        if let Some(vt) = self.certain_type(r) {
            if let Some(msg) = self.incompatible(&ty, &vt, r) {
                self.push(r, 1, "compiler.err.prob.found.req", msg);
            }
        }
    }

    // ------------------------------------------------------------------ lint

    fn divzero(&mut self, n: Node) {
        let op = field(n, "operator").map(|o| self.t(o)).unwrap_or("");
        if op != "/" && op != "%" {
            return;
        }
        let (Some(l), Some(r)) = (field(n, "left"), field(n, "right")) else { return };
        if r.kind() != "decimal_integer_literal" || !matches!(self.t(r), "0" | "0L" | "0l") {
            return;
        }
        let lt = self.certain_type(l).or_else(|| match self.w.type_of(self.u, l) {
            ExprTy::Val(t) => Some(t),
            _ => None,
        });
        if matches!(lt, Some(Ty::Prim("int" | "long" | "short" | "byte" | "char"))) {
            self.push(n, 2, "compiler.warn.div.zero", "division by zero".into());
        }
    }

    fn completes_normally(&self, s: Node) -> Option<bool> {
        match s.kind() {
            "expression_statement" | "local_variable_declaration" => Some(true),
            "return_statement" | "throw_statement" | "break_statement" | "continue_statement" | "yield_statement" => Some(false),
            "block" => match named_children(s).into_iter().filter(|x| !x.kind().ends_with("comment")).last() {
                None => Some(true),
                Some(l) => self.completes_normally(l),
            },
            "if_statement" => {
                let c = field(s, "consequence")?;
                match field(s, "alternative") {
                    None => Some(true),
                    Some(a) => Some(self.completes_normally(c)? || self.completes_normally(a)?),
                }
            }
            _ => None,
        }
    }

    fn fallthrough(&mut self, n: Node) {
        let groups: Vec<Node> = named_children(n).into_iter().filter(|g| g.kind() == "switch_block_statement_group").collect();
        for pair in groups.windows(2) {
            let stmts: Vec<Node> = named_children(pair[0]).into_iter().filter(|s| s.kind() != "switch_label" && !s.kind().ends_with("comment")).collect();
            let Some(last) = stmts.last() else { continue };
            if self.completes_normally(*last) == Some(true) {
                let label = named_children(pair[1]).into_iter().find(|l| l.kind() == "switch_label").unwrap_or(pair[1]);
                self.push(label, 2, "compiler.warn.possible.fall-through.into.case", "possible fall-through into case".into());
            }
        }
    }

    fn redundant_cast(&mut self, n: Node) {
        let (Some(tn), Some(v)) = (field(n, "type"), field(n, "value")) else { return };
        let target = self.w.ty_of_type(self.u, tn);
        if v.kind() != "identifier" && !v.kind().ends_with("literal") {
            return;
        }
        let Some(vt) = self.certain_type(v) else { return };
        let plain = |t: &Ty| matches!(t, Ty::Prim(_)) || matches!(t, Ty::Class(_, a) if a.is_empty());
        if plain(&target) && plain(&vt) && target == vt {
            self.push(n, 2, "compiler.warn.redundant.cast", format!("redundant cast to {}", target.display()));
        }
    }
}

/// Imports whose simple name never appears after the imports: (start, end) byte ranges.
pub fn unused_imports(u: &Unit) -> Vec<(usize, usize)> {
    let imports: Vec<Node> = named_children(u.root()).into_iter().filter(|c| c.kind() == "import_declaration").collect();
    let Some(last) = imports.last() else { return vec![] };
    let rest = &u.text[last.end_byte().min(u.text.len())..];
    let mut out = Vec::new();
    for i in &imports {
        if syntax::children(*i).iter().any(|k| k.kind() == "asterisk") || i.has_error() {
            continue;
        }
        let Some(q) = named_children(*i).into_iter().find(|k| matches!(k.kind(), "scoped_identifier" | "identifier")) else { continue };
        let q = syntax::compact(u.t(q));
        let name = q.rsplit('.').next().unwrap_or(&q);
        if !crate::text::contains_word(rest, name) {
            out.push((i.start_byte(), i.end_byte()));
        }
    }
    out
}

/// `new X(...) { ... }`: the anonymous class body is a plain child, not a field.
fn has_class_body(n: Node) -> bool {
    named_children(n).iter().any(|c| c.kind() == "class_body")
}

/// The exceptions every overload declares.
fn common_throws<'b>(mut all: impl Iterator<Item = &'b Vec<Ty>>) -> Vec<Ty> {
    let Some(first) = all.next() else { return Vec::new() };
    let rest: Vec<&Vec<Ty>> = all.collect();
    first.iter().filter(|t| rest.iter().all(|r| r.iter().any(|x| x.class_name() == t.class_name()))).cloned().collect()
}
