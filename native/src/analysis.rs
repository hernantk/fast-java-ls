//! Name and type resolution over tree-sitter trees: class models (with Lombok), type names,
//! expression types, generic substitution, and the symbol under a position.

use crate::classfile::{self, ACC_ABSTRACT, ACC_FINAL, ACC_PRIVATE, ACC_PROTECTED, ACC_PUBLIC, ACC_STATIC};
use crate::index::{Index, Loc};
use crate::model::{self, ClassModel, Decl, Field, Kind, Method, Ty};
use crate::syntax::{self, field, named_children, text, FileCtx};
use crate::text::Lines;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use tree_sitter::{Node, Tree};

pub type Env = HashMap<String, Ty>;

/// A parsed file: an open document or a file read from disk.
pub struct Unit {
    pub path: PathBuf,
    pub uri: String,
    pub text: String,
    pub tree: Tree,
    pub ctx: FileCtx,
    pub lines: Lines,
    pub version: i64,
}

impl Unit {
    pub fn new(path: PathBuf, uri: String, text: String, version: i64) -> Unit {
        let tree = syntax::parse(&text);
        let ctx = syntax::file_ctx(tree.root_node(), &text);
        let lines = Lines::new(&text);
        Unit { path, uri, text, tree, ctx, lines, version }
    }
    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }
    pub fn t(&self, n: Node) -> &str {
        text(n, &self.text)
    }
}

#[derive(Clone, Debug)]
pub enum ExprTy {
    Val(Ty),
    Type(String),
    Pkg(String),
    None,
}

/// What a name or a position refers to.
#[derive(Clone, Debug)]
pub enum Sym {
    Local { name: String, ty: Ty, decl: (usize, usize) },
    Field { owner: String, field: Field, env: Env },
    Method { owner: String, method: Method, env: Env, all: Vec<(String, Method, Env)> },
    Type(String),
    Pkg(String),
}

pub struct World {
    pub index: Index,
    pub ready: bool,
    pub docs: HashMap<String, Rc<Unit>>,
    models: RefCell<HashMap<String, Option<Rc<ClassModel>>>>,
    building: RefCell<HashSet<String>>,
    disk_units: RefCell<HashMap<u32, Rc<Unit>>>,
    pub src_cache: PathBuf,
    pub src_zip: Option<PathBuf>,
    /// A lombok.config somewhere in the project: Lombok classes are not checked.
    pub lombok_config: bool,
}

const OBJECT: &str = "java.lang.Object";

impl World {
    pub fn new(src_cache: PathBuf) -> World {
        World {
            index: Index::default(),
            ready: false,
            docs: HashMap::new(),
            models: RefCell::new(HashMap::new()),
            building: RefCell::new(HashSet::new()),
            disk_units: RefCell::new(HashMap::new()),
            src_cache,
            src_zip: None,
            lombok_config: false,
        }
    }

    /// Forget what was derived from a source file.
    pub fn invalidate_file(&self, path: &std::path::Path) {
        let Some(id) = self.index.file_id(path) else { return };
        self.disk_units.borrow_mut().remove(&id);
        let mut m = self.models.borrow_mut();
        for c in &self.index.file_classes[id as usize] {
            m.remove(c);
            let builder_prefix = format!("{c}$");
            // Lombok builders and local classes (`Outer$Name#offset`) come from this file too
            m.retain(|k, _| !(k.starts_with(&builder_prefix) && (k.ends_with("Builder") || k.contains('#'))));
        }
    }

    pub fn clear_models(&self) {
        self.models.borrow_mut().clear();
        self.disk_units.borrow_mut().clear();
    }

    /// The unit of a source file: the open document, else the file on disk.
    pub fn unit_of_file(&self, id: u32) -> Option<Rc<Unit>> {
        let path = self.index.files.get(id as usize)?;
        if let Some(u) = self.docs.get(&crate::text::key(path)) {
            return Some(u.clone());
        }
        if let Some(u) = self.disk_units.borrow().get(&id) {
            return Some(u.clone());
        }
        let text = std::fs::read_to_string(path).ok()?;
        let u = Rc::new(Unit::new(path.clone(), crate::text::path_to_uri(path), text, 0));
        let mut cache = self.disk_units.borrow_mut();
        if cache.len() > 64 {
            cache.clear();
        }
        cache.insert(id, u.clone());
        Some(u)
    }

    // ------------------------------------------------------------------ models

    pub fn model(&self, bin: &str) -> Option<Rc<ClassModel>> {
        if let Some(m) = self.models.borrow().get(bin) {
            return m.clone();
        }
        if self.building.borrow().contains(bin) {
            return None;
        }
        self.building.borrow_mut().insert(bin.to_string());
        let built = self.build_model(bin).map(Rc::new);
        self.building.borrow_mut().remove(bin);
        // building an outer class may have made synthetic members (Lombok builders)
        if let Some(m) = self.models.borrow().get(bin) {
            if m.is_some() {
                return m.clone();
            }
        }
        let mut cache = self.models.borrow_mut();
        if cache.len() > 4000 {
            cache.clear();
        }
        cache.insert(bin.to_string(), built.clone());
        built
    }

    fn build_model(&self, bin: &str) -> Option<ClassModel> {
        match self.index.classes.get(bin).copied() {
            Some(Loc::Source(id)) => {
                let unit = self.unit_of_file(id)?;
                let node = find_type_decl(&unit, bin)?;
                Some(self.source_model(&unit, node, bin))
            }
            Some(loc) => {
                let bytes = self.index.class_bytes(loc)?;
                Some(model::from_class(classfile::parse(&bytes)?))
            }
            None if bin.contains('#') => {
                // a local class: Outer$Name#offset
                let top = bin.split('$').next()?;
                let Some(Loc::Source(id)) = self.index.classes.get(top).copied() else { return None };
                let unit = self.unit_of_file(id)?;
                let off: usize = bin.rsplit('#').next()?.parse().ok()?;
                let leaf = unit.root().descendant_for_byte_range(off, off)?;
                let node = syntax::ancestor(leaf, |k| syntax::is_type_decl(k)).filter(|d| d.start_byte() == off)?;
                Some(self.source_model(&unit, node, bin))
            }
            None => {
                // a Lombok builder of a source class
                let (outer, _) = bin.rsplit_once('$')?;
                if bin.ends_with("Builder") && matches!(self.index.classes.get(outer), Some(Loc::Source(_))) {
                    self.model(outer)?;
                    return self.models.borrow().get(bin).cloned().flatten().map(|m| (*m).clone());
                }
                None
            }
        }
    }

    pub fn uses_lombok(ctx: &FileCtx) -> bool {
        ctx.single.iter().any(|s| s.starts_with("lombok.")) || ctx.on_demand.iter().any(|s| s == "lombok" || s.starts_with("lombok."))
    }

    fn source_model(&self, u: &Unit, decl: Node, bin: &str) -> ClassModel {
        let kind = match decl.kind() {
            "interface_declaration" => Kind::Interface,
            "enum_declaration" => Kind::Enum,
            "record_declaration" => Kind::Record,
            "annotation_type_declaration" => Kind::Annotation,
            _ => Kind::Class,
        };
        let mods = syntax::modifiers(decl, &u.text);
        let mut access = access_of(&mods);
        let in_interface = decl.parent().and_then(|p| p.parent()).map_or(false, |g| matches!(g.kind(), "interface_declaration" | "annotation_type_declaration"));
        let top_level = decl.parent().map_or(true, |p| p.kind() == "program");
        let is_static = top_level || mods.has("static") || kind != Kind::Class || in_interface;
        if in_interface {
            access |= ACC_PUBLIC | ACC_STATIC;
        }
        let tparams = self.type_params(u, field(decl, "type_parameters"));
        let this_ty = Ty::Class(bin.to_string(), tparams.iter().map(|(n, _)| Ty::Var(n.clone())).collect());
        let mut sup = None;
        let mut ifaces = Vec::new();
        for c in named_children(decl) {
            match c.kind() {
                "superclass" => sup = named_children(c).first().map(|t| self.ty_of_type(u, *t)),
                "super_interfaces" | "extends_interfaces" => {
                    for tl in named_children(c) {
                        for t in named_children(tl) {
                            ifaces.push(self.ty_of_type(u, t));
                        }
                    }
                }
                _ => {}
            }
        }
        if sup.is_none() {
            sup = match kind {
                Kind::Enum => Some(Ty::Class("java.lang.Enum".into(), vec![this_ty.clone()])),
                Kind::Record => Some(Ty::class("java.lang.Record")),
                Kind::Class if bin != OBJECT => Some(Ty::object()),
                Kind::Annotation => {
                    ifaces.push(Ty::class("java.lang.annotation.Annotation"));
                    None
                }
                _ => None,
            };
        }
        let decl_of = |n: Node| Some(Decl { path: u.path.clone(), start: n.start_byte(), end: n.end_byte() });
        let mut m = ClassModel {
            name: bin.to_string(),
            kind,
            access,
            tparams,
            sup,
            ifaces,
            fields: Vec::new(),
            methods: Vec::new(),
            nested: Vec::new(),
            decl: field(decl, "name").and_then(decl_of),
            is_static,
        };
        let iface = matches!(kind, Kind::Interface | Kind::Annotation);
        let mut has_ctor = false;
        // record components
        if kind == Kind::Record {
            let mut comps = Vec::new();
            if let Some(ps) = field(decl, "parameters") {
                for p in named_children(ps) {
                    if let (Some(t), Some(n)) = (field(p, "type"), field(p, "name")) {
                        comps.push((u.t(n).to_string(), self.ty_of_type(u, t), n));
                    }
                }
            }
            for (name, ty, n) in &comps {
                m.fields.push(Field { name: name.clone(), ty: ty.clone(), access: ACC_PRIVATE | ACC_FINAL, enum_constant: false, decl: decl_of(*n), lombok: None });
                m.methods.push(Method {
                    name: name.clone(),
                    tparams: vec![],
                    params: vec![],
                    param_names: vec![],
                    ret: ty.clone(),
                    access: ACC_PUBLIC,
                    varargs: false,
                    decl: decl_of(*n),
                    lombok: None,
                    throws: vec![],
                });
            }
            m.methods.push(Method {
                name: "<init>".into(),
                tparams: vec![],
                params: comps.iter().map(|c| c.1.clone()).collect(),
                param_names: comps.iter().map(|c| c.0.clone()).collect(),
                ret: Ty::Prim("void"),
                access: ACC_PUBLIC,
                varargs: false,
                decl: field(decl, "name").and_then(decl_of),
                lombok: None,
                throws: vec![],
            });
        }
        let Some(body) = field(decl, "body") else { return m };
        let mut members: Vec<Node> = Vec::new();
        for c in named_children(body) {
            if c.kind() == "enum_body_declarations" {
                members.extend(named_children(c));
            } else {
                members.push(c);
            }
        }
        for c in members {
            match c.kind() {
                "enum_constant" => {
                    if let Some(n) = field(c, "name") {
                        m.fields.push(Field {
                            name: u.t(n).to_string(),
                            ty: this_ty.clone(),
                            access: ACC_PUBLIC | ACC_STATIC | ACC_FINAL,
                            enum_constant: true,
                            decl: decl_of(n),
                            lombok: None,
                        });
                    }
                }
                "field_declaration" | "constant_declaration" => {
                    let fm = syntax::modifiers(c, &u.text);
                    let mut acc = access_of(&fm);
                    if iface {
                        acc |= ACC_PUBLIC | ACC_STATIC | ACC_FINAL;
                    }
                    let Some(tn) = field(c, "type") else { continue };
                    let base = self.ty_of_type(u, tn);
                    for d in named_children(c).into_iter().filter(|d| d.kind() == "variable_declarator") {
                        let Some(n) = field(d, "name") else { continue };
                        let ty = with_dims(base.clone(), field(d, "dimensions").map_or(0, |x| u.t(x).matches('[').count()));
                        m.fields.push(Field { name: u.t(n).to_string(), ty, access: acc, enum_constant: false, decl: decl_of(n), lombok: None });
                    }
                }
                "method_declaration" | "annotation_type_element_declaration" => {
                    let fm = syntax::modifiers(c, &u.text);
                    let mut acc = access_of(&fm);
                    if iface {
                        if !acc_has(acc, ACC_PRIVATE) {
                            acc |= ACC_PUBLIC;
                        }
                        if field(c, "body").is_none() && !fm.has("static") {
                            acc |= ACC_ABSTRACT;
                        }
                    } else if fm.has("abstract") {
                        acc |= ACC_ABSTRACT;
                    }
                    let Some(n) = field(c, "name") else { continue };
                    let tparams = self.type_params(u, field(c, "type_parameters"));
                    let ret = field(c, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                    let ret = with_dims(ret, field(c, "dimensions").map_or(0, |x| u.t(x).matches('[').count()));
                    let (params, names, varargs) = self.params(u, field(c, "parameters"));
                    m.methods.push(Method { name: u.t(n).to_string(), tparams, params, param_names: names, ret, access: acc, varargs, decl: decl_of(n), lombok: None, throws: self.throws_of(u, c) });
                }
                "constructor_declaration" | "compact_constructor_declaration" => {
                    has_ctor = true;
                    if c.kind() == "compact_constructor_declaration" {
                        continue;
                    }
                    let fm = syntax::modifiers(c, &u.text);
                    let (params, names, varargs) = self.params(u, field(c, "parameters"));
                    m.methods.push(Method {
                        name: "<init>".into(),
                        tparams: self.type_params(u, field(c, "type_parameters")),
                        params,
                        param_names: names,
                        ret: Ty::Prim("void"),
                        access: access_of(&fm),
                        varargs,
                        decl: field(c, "name").and_then(decl_of),
                        lombok: None,
                        throws: self.throws_of(u, c),
                    });
                }
                k if syntax::is_type_decl(k) => {
                    if let Some(n) = field(c, "name") {
                        m.nested.push(format!("{bin}${}", u.t(n)));
                    }
                }
                _ => {}
            }
        }
        if kind == Kind::Enum {
            let arr = Ty::Array(Box::new(this_ty.clone()));
            m.methods.push(synthetic("values", vec![], vec![], arr, ACC_PUBLIC | ACC_STATIC, None));
            m.methods.push(synthetic("valueOf", vec![Ty::string()], vec!["name".into()], this_ty.clone(), ACC_PUBLIC | ACC_STATIC, None));
        }
        if Self::uses_lombok(&u.ctx) || mods.annotations.iter().any(|(n, _)| n.starts_with("lombok.")) {
            self.lombok(u, decl, &mods, &mut m, &this_ty, &mut has_ctor);
        }
        if !has_ctor && matches!(kind, Kind::Class | Kind::Enum) && !m.methods.iter().any(|x| x.is_ctor()) {
            m.methods.push(synthetic("<init>", vec![], vec![], Ty::Prim("void"), ACC_PUBLIC, None));
        }
        m
    }

    /// Members Lombok generates, from the annotations on the class and its fields.
    fn lombok(&self, u: &Unit, decl: Node, mods: &syntax::Mods, m: &mut ClassModel, this_ty: &Ty, has_ctor: &mut bool) {
        let class_has = |n: &str| mods.annotation(n).is_some();
        let data = class_has("Data");
        let value = class_has("Value");
        let fields_info: Vec<(Field, syntax::Mods, bool)> = {
            let mut out = Vec::new();
            if let Some(body) = field(decl, "body") {
                for c in named_children(body).into_iter().filter(|c| c.kind() == "field_declaration") {
                    let fm = syntax::modifiers(c, &u.text);
                    for d in named_children(c).into_iter().filter(|d| d.kind() == "variable_declarator") {
                        let Some(n) = field(d, "name") else { continue };
                        if let Some(f) = m.fields.iter().find(|f| f.name == u.t(n)) {
                            out.push((f.clone(), syntax::modifiers(c, &u.text), field(d, "value").is_some()));
                        }
                    }
                    let _ = fm;
                }
            }
            out
        };
        let inst: Vec<&(Field, syntax::Mods, bool)> = fields_info.iter().filter(|(f, _, _)| !acc_has(f.access, ACC_STATIC) && !f.name.starts_with('$')).collect();
        let none_level = |a: Option<&str>| a.map_or(false, |s| s.contains("NONE"));
        let class_getter = class_has("Getter") || data || value;
        let class_setter = (class_has("Setter") || data) && !value;
        for (f, fm, _) in &inst {
            let cap = capitalize(&f.name);
            let final_ = acc_has(f.access, ACC_FINAL) || value;
            let g = fm.annotation("Getter");
            if (class_getter || g.is_some()) && !none_level(g) && !none_level(mods.annotation("Getter").filter(|_| g.is_none())) {
                let boolean = f.ty == Ty::Prim("boolean");
                let name = if boolean {
                    if f.name.starts_with("is") && f.name[2..].starts_with(|c: char| c.is_uppercase()) { f.name.clone() } else { format!("is{cap}") }
                } else {
                    format!("get{cap}")
                };
                if !m.methods.iter().any(|x| x.name == name && x.params.is_empty()) {
                    m.methods.push(synthetic(&name, vec![], vec![], f.ty.clone(), ACC_PUBLIC, f.decl.clone()).lombok("Getter"));
                }
            }
            let s = fm.annotation("Setter");
            if (class_setter || s.is_some()) && !final_ && !none_level(s) {
                let base = if f.ty == Ty::Prim("boolean") && f.name.starts_with("is") && f.name[2..].starts_with(|c: char| c.is_uppercase()) { capitalize(&f.name[2..]) } else { cap.clone() };
                let name = format!("set{base}");
                if !m.methods.iter().any(|x| x.name == name && x.params.len() == 1) {
                    m.methods.push(synthetic(&name, vec![f.ty.clone()], vec![f.name.clone()], Ty::Prim("void"), ACC_PUBLIC, f.decl.clone()).lombok("Setter"));
                }
            }
            if class_has("With") || fm.annotation("With").is_some() {
                m.methods.push(synthetic(&format!("with{cap}"), vec![f.ty.clone()], vec![f.name.clone()], this_ty.clone(), ACC_PUBLIC, f.decl.clone()).lombok("With"));
            }
        }
        let ctor = |fs: Vec<&Field>, tag: &'static str| {
            synthetic("<init>", fs.iter().map(|f| f.ty.clone()).collect(), fs.iter().map(|f| f.name.clone()).collect(), Ty::Prim("void"), ACC_PUBLIC, m.decl.clone()).lombok(tag)
        };
        let mut ctors = Vec::new();
        if class_has("NoArgsConstructor") {
            ctors.push(ctor(vec![], "NoArgsConstructor"));
        }
        if class_has("AllArgsConstructor") || (value && !class_has("NoArgsConstructor")) || (class_has("Builder") && !class_has("NoArgsConstructor") && !*has_ctor) {
            ctors.push(ctor(inst.iter().map(|(f, _, _)| f).collect(), "AllArgsConstructor"));
        }
        if class_has("RequiredArgsConstructor") || (data && !class_has("AllArgsConstructor") && !class_has("NoArgsConstructor") && !*has_ctor) {
            let req: Vec<&Field> = inst.iter().filter(|(f, fm, init)| (acc_has(f.access, ACC_FINAL) && !init) || fm.annotation("NonNull").is_some()).map(|(f, _, _)| f).collect();
            ctors.push(ctor(req, "RequiredArgsConstructor"));
        }
        for c in ctors {
            if !m.methods.iter().any(|x| x.is_ctor() && x.params == c.params) {
                m.methods.push(c);
                *has_ctor = true;
            }
        }
        let loggers = [
            ("Slf4j", "org.slf4j.Logger"),
            ("Log4j2", "org.apache.logging.log4j.Logger"),
            ("Log4j", "org.apache.log4j.Logger"),
            ("Log", "java.util.logging.Logger"),
            ("CommonsLog", "org.apache.commons.logging.Log"),
            ("XSlf4j", "org.slf4j.ext.XLogger"),
            ("JBossLog", "org.jboss.logging.Logger"),
            ("Flogger", "com.google.common.flogger.FluentLogger"),
            ("CustomLog", "java.lang.Object"),
        ];
        for (a, t) in loggers {
            if class_has(a) {
                m.fields.push(Field { name: "log".into(), ty: Ty::class(t), access: ACC_PRIVATE | ACC_STATIC | ACC_FINAL, enum_constant: false, decl: m.decl.clone(), lombok: Some("Slf4j") });
                break;
            }
        }
        if class_has("Builder") || class_has("SuperBuilder") {
            let simple = model::simple_name(&m.name).to_string();
            let bname = format!("{}${simple}Builder", m.name);
            let bty = Ty::class(&bname);
            m.methods.push(synthetic("builder", vec![], vec![], bty.clone(), ACC_PUBLIC | ACC_STATIC, m.decl.clone()).lombok("Builder"));
            if class_has("Builder") && mods.annotation("Builder").map_or(false, |a| a.contains("toBuilder") && a.contains("true")) {
                m.methods.push(synthetic("toBuilder", vec![], vec![], bty.clone(), ACC_PUBLIC, m.decl.clone()).lombok("Builder"));
            }
            let mut b = ClassModel {
                name: bname.clone(),
                kind: Kind::Class,
                access: ACC_PUBLIC | ACC_STATIC,
                tparams: vec![],
                sup: Some(Ty::object()),
                ifaces: vec![],
                fields: vec![],
                methods: vec![],
                nested: vec![],
                decl: m.decl.clone(),
                is_static: true,
            };
            for (f, _, _) in &inst {
                b.methods.push(synthetic(&f.name, vec![f.ty.clone()], vec![f.name.clone()], bty.clone(), ACC_PUBLIC, f.decl.clone()).lombok("Builder"));
            }
            b.methods.push(synthetic("build", vec![], vec![], this_ty.clone(), ACC_PUBLIC, m.decl.clone()).lombok("Builder"));
            m.nested.push(bname.clone());
            self.models.borrow_mut().insert(bname, Some(Rc::new(b)));
        }
    }

    /// The types in a declaration's `throws` clause.
    fn throws_of(&self, u: &Unit, decl: Node) -> Vec<Ty> {
        named_children(decl)
            .into_iter()
            .filter(|c| c.kind() == "throws")
            .flat_map(named_children)
            .map(|t| self.ty_of_type(u, t))
            .collect()
    }

    fn type_params(&self, u: &Unit, tp: Option<Node>) -> Vec<(String, Ty)> {
        let Some(tp) = tp else { return vec![] };
        named_children(tp)
            .into_iter()
            .filter(|p| p.kind() == "type_parameter")
            .filter_map(|p| {
                let kids = named_children(p);
                let name = kids.iter().find(|k| k.kind() == "type_identifier" || k.kind() == "identifier")?;
                let bound = kids
                    .iter()
                    .find(|k| k.kind() == "type_bound")
                    .and_then(|b| named_children(*b).first().map(|t| self.ty_of_type(u, *t)))
                    .unwrap_or_else(Ty::object);
                Some((u.t(*name).to_string(), bound))
            })
            .collect()
    }

    fn params(&self, u: &Unit, ps: Option<Node>) -> (Vec<Ty>, Vec<String>, bool) {
        let mut tys = Vec::new();
        let mut names = Vec::new();
        let mut varargs = false;
        let Some(ps) = ps else { return (tys, names, varargs) };
        for p in named_children(ps) {
            match p.kind() {
                "formal_parameter" => {
                    let t = field(p, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                    let t = with_dims(t, field(p, "dimensions").map_or(0, |x| u.t(x).matches('[').count()));
                    tys.push(t);
                    names.push(field(p, "name").map(|n| u.t(n).to_string()).unwrap_or_default());
                }
                "spread_parameter" => {
                    let kids = named_children(p);
                    let t = kids.iter().find(|k| is_type_kind(k.kind())).map_or(Ty::Unknown, |t| self.ty_of_type(u, *t));
                    tys.push(Ty::Array(Box::new(t)));
                    let n = kids.iter().find(|k| k.kind() == "variable_declarator").and_then(|d| field(*d, "name"));
                    names.push(n.map(|n| u.t(n).to_string()).unwrap_or_default());
                    varargs = true;
                }
                _ => {}
            }
        }
        (tys, names, varargs)
    }

    // ------------------------------------------------------------------ type names

    /// Binary names of the classes around a node, innermost first. A local class is
    /// `Outer$Name#offset`.
    pub fn enclosing_classes(&self, u: &Unit, n: Node) -> Vec<String> {
        let mut chain = Vec::new();
        let mut cur = Some(n);
        while let Some(c) = cur {
            if syntax::is_type_decl(c.kind()) && field(c, "name").is_some() {
                chain.push(c);
            }
            cur = c.parent();
        }
        let mut out: Vec<String> = Vec::new();
        for c in chain.iter().rev() {
            let name = u.t(field(*c, "name").unwrap());
            let local = c.parent().map_or(false, |p| !matches!(p.kind(), "program" | "class_body" | "interface_body" | "enum_body" | "enum_body_declarations" | "annotation_type_body"));
            let bin = match out.last() {
                None => {
                    if u.ctx.package.is_empty() {
                        name.to_string()
                    } else {
                        format!("{}.{name}", u.ctx.package)
                    }
                }
                Some(prev) if local => format!("{prev}${name}#{}", c.start_byte()),
                Some(prev) => format!("{prev}${name}"),
            };
            out.push(bin);
        }
        out.reverse();
        out
    }

    /// A class declared in a block before `n`: `record Row(...)` inside a method.
    fn local_type(&self, u: &Unit, n: Node, name: &str) -> Option<String> {
        let pos = n.start_byte();
        let mut cur = n.parent();
        while let Some(c) = cur {
            if matches!(c.kind(), "block" | "constructor_body" | "switch_block_statement_group") {
                for s in named_children(c) {
                    if s.start_byte() > pos {
                        break;
                    }
                    if syntax::is_type_decl(s.kind()) && field(s, "name").map_or(false, |x| u.t(x) == name) {
                        return self.enclosing_classes(u, s).into_iter().next();
                    }
                }
            }
            cur = c.parent();
        }
        None
    }

    fn type_var_in_scope(&self, u: &Unit, n: Node, name: &str) -> bool {
        let mut cur = Some(n);
        while let Some(c) = cur {
            if let Some(tp) = field(c, "type_parameters") {
                for p in named_children(tp) {
                    if named_children(p).first().map_or(false, |k| u.t(*k) == name) {
                        return true;
                    }
                }
            }
            cur = c.parent();
        }
        false
    }

    /// A member class named `name` of `owner` or of its supertypes.
    pub fn member_type(&self, owner: &str, name: &str, depth: u32) -> Option<String> {
        let cand = format!("{owner}${name}");
        if self.index.has(&cand) || self.models.borrow().get(&cand).map_or(false, |m| m.is_some()) {
            return Some(cand);
        }
        if depth > 6 {
            return None;
        }
        let m = self.model(owner)?;
        if m.nested.iter().any(|x| x == &cand) {
            return Some(cand);
        }
        for s in m.sup.iter().chain(&m.ifaces) {
            if let Some(sn) = s.class_name() {
                if let Some(r) = self.member_type(sn, name, depth + 1) {
                    return Some(r);
                }
            }
        }
        None
    }

    /// Resolves a simple type name used at `n`. `Err(true)` when the name could still exist
    /// (an import or a package we cannot see), `Err(false)` when it surely does not.
    pub fn resolve_simple(&self, u: &Unit, n: Node, name: &str) -> Result<Ty, bool> {
        if self.type_var_in_scope(u, n, name) {
            return Ok(Ty::Var(name.to_string()));
        }
        if let Some(l) = self.local_type(u, n, name) {
            return Ok(Ty::class(&l));
        }
        for e in self.enclosing_classes(u, n) {
            if model::simple_name(&e) == name {
                return Ok(Ty::class(&e));
            }
            if let Some(m) = self.member_type(&e, name, 0) {
                return Ok(Ty::class(&m));
            }
        }
        let suffix = format!(".{name}");
        for s in &u.ctx.single {
            if s.ends_with(&suffix) || s == name {
                return match self.index.lookup_dotted(s) {
                    Some(b) => Ok(Ty::class(&b)),
                    None => Ok(Ty::class(s)),
                };
            }
        }
        let same = if u.ctx.package.is_empty() { name.to_string() } else { format!("{}.{name}", u.ctx.package) };
        if self.index.has(&same) {
            return Ok(Ty::class(&same));
        }
        let mut maybe = false;
        for p in &u.ctx.on_demand {
            if let Some(b) = self.index.lookup_dotted(&format!("{p}.{name}")) {
                return Ok(Ty::class(&b));
            }
            // `import a.b.*` of a package we know nothing about, or of a class's members
            if !self.index.packages.contains(p) && self.index.lookup_dotted(p).is_none() {
                maybe = true;
            } else if let Some(c) = self.index.lookup_dotted(p) {
                if let Some(m) = self.member_type(&c, name, 0) {
                    return Ok(Ty::class(&m));
                }
            }
        }
        let lang = format!("java.lang.{name}");
        if self.index.has(&lang) {
            return Ok(Ty::class(&lang));
        }
        Err(maybe)
    }

    /// A type written in source.
    pub fn ty_of_type(&self, u: &Unit, n: Node) -> Ty {
        match n.kind() {
            "integral_type" | "floating_point_type" | "boolean_type" | "void_type" => model::prim(u.t(n)).unwrap_or(Ty::Unknown),
            "type_identifier" | "identifier" => {
                let name = u.t(n);
                if name == "var" {
                    return Ty::Unknown;
                }
                self.resolve_simple(u, n, name).unwrap_or_else(|_| Ty::Unresolved(name.to_string()))
            }
            "scoped_type_identifier" | "scoped_identifier" => {
                let parts: Vec<Node> = named_children(n).into_iter().filter(|k| matches!(k.kind(), "type_identifier" | "identifier" | "scoped_type_identifier" | "scoped_identifier")).collect();
                let dotted = syntax::compact(&parts.iter().map(|p| u.t(*p)).collect::<Vec<_>>().join("."));
                self.resolve_dotted(u, n, &dotted)
            }
            "generic_type" => {
                let kids = named_children(n);
                let base = kids.first().map_or(Ty::Unknown, |b| self.ty_of_type(u, *b));
                let args = kids
                    .iter()
                    .find(|k| k.kind() == "type_arguments")
                    .map(|ta| named_children(*ta).into_iter().map(|a| self.ty_of_type(u, a)).collect())
                    .unwrap_or_default();
                match base {
                    Ty::Class(name, _) => Ty::Class(name, args),
                    other => other,
                }
            }
            "array_type" => {
                let e = field(n, "element").map_or(Ty::Unknown, |e| self.ty_of_type(u, e));
                with_dims(e, field(n, "dimensions").map_or(1, |d| u.t(d).matches('[').count()))
            }
            "annotated_type" => named_children(n).into_iter().rev().find(|k| is_type_kind(k.kind())).map_or(Ty::Unknown, |t| self.ty_of_type(u, t)),
            "wildcard" => {
                let kids = syntax::children(n);
                let ext = !kids.iter().any(|k| k.kind() == "super");
                match named_children(n).into_iter().find(|k| is_type_kind(k.kind())) {
                    Some(t) => Ty::Wild(Some((ext, Box::new(self.ty_of_type(u, t))))),
                    None => Ty::Wild(None),
                }
            }
            "catch_type" => named_children(n).first().map_or(Ty::Unknown, |t| self.ty_of_type(u, *t)),
            _ => Ty::Unknown,
        }
    }

    pub fn resolve_dotted(&self, u: &Unit, n: Node, dotted: &str) -> Ty {
        let (first, rest) = dotted.split_once('.').unwrap_or((dotted, ""));
        if let Ok(Ty::Class(b, _)) = self.resolve_simple(u, n, first) {
            let mut cur = b;
            for seg in rest.split('.').filter(|s| !s.is_empty()) {
                match self.member_type(&cur, seg, 0) {
                    Some(x) => cur = x,
                    None => return Ty::Unresolved(dotted.to_string()),
                }
            }
            return Ty::class(&cur);
        }
        match self.index.lookup_dotted(dotted) {
            Some(b) => Ty::class(&b),
            None => Ty::Unresolved(dotted.to_string()),
        }
    }

    // ------------------------------------------------------------------ members

    fn env_of(&self, m: &ClassModel, args: &[Ty]) -> Env {
        // `?` and raw types read as the variable's bound, its own variables left as `?`
        let own: Env = m.tparams.iter().map(|(v, _)| (v.clone(), Ty::Wild(None))).collect();
        let mut env = Env::new();
        for (i, (v, bound)) in m.tparams.iter().enumerate() {
            let t = match args.get(i) {
                Some(Ty::Wild(None)) | None => bound.subst(&own),
                // a lambda for `Consumer<? super T>` takes a T
                Some(Ty::Wild(Some((false, b)))) => (**b).clone(),
                Some(a) => a.clone(),
            };
            env.insert(v.clone(), t);
        }
        env
    }

    /// The type and its supertypes, each with the substitution of its type variables.
    pub fn hierarchy(&self, ty: &Ty) -> Vec<(Rc<ClassModel>, Env)> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = std::collections::VecDeque::new();
        let start = match ty.upper() {
            Ty::Array(_) | Ty::Var(_) => Ty::object(),
            Ty::Prim(_) => return out,
            t => t,
        };
        queue.push_back(start);
        let mut interface_seen = false;
        while let Some(t) = queue.pop_front() {
            let Ty::Class(name, args) = t else { continue };
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(m) = self.model(&name) else { continue };
            let env = self.env_of(&m, &args);
            if m.kind == Kind::Interface || m.kind == Kind::Annotation {
                interface_seen = true;
            }
            for s in m.sup.iter().chain(&m.ifaces) {
                queue.push_back(s.subst(&env));
            }
            out.push((m, env));
            if out.len() > 64 {
                break;
            }
        }
        if interface_seen && !seen.contains(OBJECT) {
            if let Some(o) = self.model(OBJECT) {
                out.push((o, Env::new()));
            }
        }
        out
    }

    pub fn is_subclass(&self, sub: &str, sup: &str) -> bool {
        sub == sup || self.hierarchy(&Ty::class(sub)).iter().any(|(m, _)| m.name == sup)
    }

    /// The fields visible on a type: (owner, field, env).
    pub fn fields_of(&self, ty: &Ty) -> Vec<(String, Field, Env)> {
        let mut out: Vec<(String, Field, Env)> = Vec::new();
        if matches!(ty, Ty::Array(_)) {
            out.push((OBJECT.into(), Field { name: "length".into(), ty: Ty::Prim("int"), access: ACC_PUBLIC | ACC_FINAL, enum_constant: false, decl: None, lombok: None }, Env::new()));
        }
        for (m, env) in self.hierarchy(ty) {
            for f in &m.fields {
                if !out.iter().any(|(_, g, _)| g.name == f.name) {
                    out.push((m.name.clone(), f.clone(), env.clone()));
                }
            }
        }
        out
    }

    /// The methods visible on a type, overridden ones once: (owner, method, env).
    pub fn methods_of(&self, ty: &Ty) -> Vec<(String, Method, Env)> {
        let mut out: Vec<(String, Method, Env)> = Vec::new();
        let mut keys = HashSet::new();
        for (m, env) in self.hierarchy(ty) {
            for x in &m.methods {
                if x.is_ctor() {
                    continue;
                }
                let key = format!("{}({})", x.name, x.params.iter().map(|p| erasure(&p.subst(&env))).collect::<Vec<_>>().join(","));
                if keys.insert(key) {
                    out.push((m.name.clone(), x.clone(), env.clone()));
                }
            }
        }
        if let Ty::Array(_) = ty {
            out.push((OBJECT.into(), synthetic("clone", vec![], vec![], ty.clone(), ACC_PUBLIC, None), Env::new()));
        }
        out
    }

    pub fn constructors_of(&self, bin: &str) -> Vec<Method> {
        self.model(bin).map(|m| m.methods.iter().filter(|x| x.is_ctor()).cloned().collect()).unwrap_or_default()
    }

    /// The single abstract method of a functional interface type, with its env.
    pub fn sam(&self, ty: &Ty) -> Option<(Method, Env)> {
        let mut found: Option<(Method, Env)> = None;
        for (m, env) in self.hierarchy(ty) {
            if m.kind != Kind::Interface {
                continue;
            }
            for x in &m.methods {
                if acc_has(x.access, ACC_ABSTRACT) && !acc_has(x.access, ACC_STATIC) && !matches!(x.name.as_str(), "equals" | "hashCode" | "toString") {
                    match &found {
                        Some((f, _)) if f.name != x.name => return None,
                        Some(_) => {}
                        None => found = Some((x.clone(), env.clone())),
                    }
                }
            }
        }
        found
    }

    // ------------------------------------------------------------------ expressions

    pub fn type_of(&self, u: &Unit, n: Node) -> ExprTy {
        self.type_of_d(u, n, 0)
    }

    fn val(&self, u: &Unit, n: Node, d: u32) -> Ty {
        match self.type_of_d(u, n, d) {
            ExprTy::Val(t) => t,
            _ => Ty::Unknown,
        }
    }

    fn type_of_d(&self, u: &Unit, n: Node, d: u32) -> ExprTy {
        if d > 40 {
            return ExprTy::None;
        }
        let d = d + 1;
        let lit = |s: &str| ExprTy::Val(Ty::class(s));
        match n.kind() {
            "identifier" => match self.resolve_name(u, n, u.t(n), d) {
                Some(Sym::Local { ty, .. }) => ExprTy::Val(ty),
                Some(Sym::Field { field, env, .. }) => ExprTy::Val(field.ty.subst(&env).upper()),
                Some(Sym::Type(t)) => ExprTy::Type(t),
                Some(Sym::Pkg(p)) => ExprTy::Pkg(p),
                _ => ExprTy::None,
            },
            "field_access" => {
                let (Some(obj), Some(f)) = (field(n, "object"), field(n, "field")) else { return ExprTy::None };
                let name = u.t(f);
                match self.type_of_d(u, obj, d) {
                    ExprTy::Val(t) => self
                        .fields_of(&t)
                        .into_iter()
                        .find(|(_, x, _)| x.name == name)
                        .map_or(ExprTy::None, |(_, x, env)| ExprTy::Val(x.ty.subst(&env).upper())),
                    ExprTy::Type(c) => {
                        if name == "this" {
                            return ExprTy::Val(Ty::class(&c));
                        }
                        if let Some((_, x, env)) = self.fields_of(&Ty::class(&c)).into_iter().find(|(_, x, _)| x.name == name) {
                            return ExprTy::Val(x.ty.subst(&env).upper());
                        }
                        self.member_type(&c, name, 0).map_or(ExprTy::None, ExprTy::Type)
                    }
                    ExprTy::Pkg(p) => {
                        let q = format!("{p}.{name}");
                        if self.index.has(&q) {
                            ExprTy::Type(q)
                        } else {
                            ExprTy::Pkg(q)
                        }
                    }
                    ExprTy::None => ExprTy::None,
                }
            }
            "method_invocation" => match self.call_target(u, n, d) {
                Some((_, m, env, args)) => {
                    let menv = self.infer(u, &m, &env, &args, d);
                    let mut ret = m.ret.subst(&env).subst(&menv);
                    if m.name == "getClass" && m.params.is_empty() {
                        if let Some(o) = field(n, "object") {
                            ret = Ty::Class("java.lang.Class".into(), vec![Ty::Wild(Some((true, Box::new(self.val(u, o, d)))))]);
                        }
                    }
                    ExprTy::Val(erase_unbound(&ret.upper(), &m))
                }
                None => ExprTy::None,
            },
            "object_creation_expression" => match field(n, "type") {
                Some(t) => {
                    let ty = self.ty_of_type(u, t);
                    if let Ty::Class(name, args) = &ty {
                        if args.is_empty() && u.t(t).ends_with("<>") {
                            return ExprTy::Val(self.diamond(u, n, name, d));
                        }
                    }
                    ExprTy::Val(ty)
                }
                None => ExprTy::None,
            },
            "type_identifier" | "scoped_type_identifier" | "generic_type" => match self.ty_of_type(u, n) {
                Ty::Class(c, _) => ExprTy::Type(c),
                _ => ExprTy::None,
            },
            "this" => self.enclosing_classes(u, n).first().and_then(|c| self.model(c)).map_or(ExprTy::None, |m| ExprTy::Val(m.this_type())),
            "super" => self
                .enclosing_classes(u, n)
                .first()
                .and_then(|c| self.model(c))
                .and_then(|m| m.sup.clone())
                .map_or(ExprTy::None, ExprTy::Val),
            "string_literal" | "text_block" | "template_expression" => lit("java.lang.String"),
            "character_literal" => ExprTy::Val(Ty::Prim("char")),
            "decimal_integer_literal" | "hex_integer_literal" | "octal_integer_literal" | "binary_integer_literal" => {
                ExprTy::Val(Ty::Prim(if u.t(n).ends_with(['l', 'L']) { "long" } else { "int" }))
            }
            "decimal_floating_point_literal" | "hex_floating_point_literal" => ExprTy::Val(Ty::Prim(if u.t(n).ends_with(['f', 'F']) { "float" } else { "double" })),
            "true" | "false" => ExprTy::Val(Ty::Prim("boolean")),
            "null_literal" => ExprTy::Val(Ty::Null),
            "class_literal" => {
                let t = named_children(n).first().map_or(Ty::Unknown, |t| self.ty_of_type(u, *t));
                ExprTy::Val(Ty::Class("java.lang.Class".into(), vec![t.boxed()]))
            }
            "parenthesized_expression" => named_children(n).first().map_or(ExprTy::None, |c| self.type_of_d(u, *c, d)),
            "cast_expression" => field(n, "type").map_or(ExprTy::None, |t| ExprTy::Val(self.ty_of_type(u, t))),
            "array_access" => match field(n, "array").map(|a| self.val(u, a, d)) {
                Some(Ty::Array(e)) => ExprTy::Val(*e),
                _ => ExprTy::None,
            },
            "ternary_expression" => {
                let c = field(n, "consequence").map_or(Ty::Unknown, |x| self.val(u, x, d));
                if c.is_known() && c != Ty::Null {
                    ExprTy::Val(c)
                } else {
                    field(n, "alternative").map_or(ExprTy::None, |x| self.type_of_d(u, x, d))
                }
            }
            "binary_expression" => {
                let op = field(n, "operator").map(|o| u.t(o)).unwrap_or("");
                match op {
                    "==" | "!=" | "<" | ">" | "<=" | ">=" | "&&" | "||" => ExprTy::Val(Ty::Prim("boolean")),
                    _ => {
                        let l = field(n, "left").map_or(Ty::Unknown, |x| self.val(u, x, d));
                        let r = field(n, "right").map_or(Ty::Unknown, |x| self.val(u, x, d));
                        if op == "+" && (l == Ty::string() || r == Ty::string()) {
                            return lit("java.lang.String");
                        }
                        ExprTy::Val(numeric(&l, &r))
                    }
                }
            }
            "unary_expression" => {
                let op = field(n, "operator").map(|o| u.t(o)).unwrap_or("");
                if op == "!" {
                    ExprTy::Val(Ty::Prim("boolean"))
                } else {
                    field(n, "operand").map_or(ExprTy::None, |x| self.type_of_d(u, x, d))
                }
            }
            "update_expression" => named_children(n).first().map_or(ExprTy::None, |x| self.type_of_d(u, *x, d)),
            "instanceof_expression" => ExprTy::Val(Ty::Prim("boolean")),
            "assignment_expression" => field(n, "left").map_or(ExprTy::None, |x| self.type_of_d(u, x, d)),
            "array_creation_expression" => {
                let base = field(n, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                let dims: usize = named_children(n).iter().filter(|k| matches!(k.kind(), "dimensions_expr" | "dimensions")).map(|k| u.t(*k).matches('[').count()).sum();
                ExprTy::Val(with_dims(base, dims.max(1)))
            }
            _ => ExprTy::None,
        }
    }

    /// `new Foo<>(...)`: the type arguments come from the declared type of the variable.
    fn diamond(&self, u: &Unit, n: Node, name: &str, d: u32) -> Ty {
        let target = n.parent().and_then(|p| match p.kind() {
            "variable_declarator" => p.parent().and_then(|lv| field(lv, "type")).map(|t| self.ty_of_type(u, t)),
            "assignment_expression" => field(p, "left").map(|l| self.val(u, l, d)),
            _ => None,
        });
        if let Some(Ty::Class(tn, targs)) = &target {
            if tn == name {
                return Ty::Class(name.into(), targs.clone());
            }
            // ArrayList<> assigned to List<String>: find List in ArrayList's hierarchy
            if let Some(m) = self.model(name) {
                let own = m.this_type();
                for (h, env) in self.hierarchy(&own) {
                    if &h.name == tn {
                        let mut bind = Env::new();
                        for (i, (v, _)) in h.tparams.iter().enumerate() {
                            if let (Some(Ty::Var(ov)), Some(a)) = (env.get(v), targs.get(i)) {
                                bind.insert(ov.clone(), a.clone());
                            }
                        }
                        return own.subst(&bind);
                    }
                }
            }
        }
        Ty::class(name)
    }

    /// The method a call refers to, the receiver env, and the argument nodes.
    pub fn call_target<'t>(&self, u: &'t Unit, n: Node<'t>, d: u32) -> Option<(String, Method, Env, Vec<Node<'t>>)> {
        let name = u.t(field(n, "name")?);
        let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();
        let cands = self.call_candidates(u, n, name, d);
        let best = self.choose(u, cands, &args, d)?;
        Some((best.0, best.1, best.2, args))
    }

    /// All methods a call by `name` could mean, given its receiver.
    pub fn call_candidates(&self, u: &Unit, call: Node, name: &str, d: u32) -> Vec<(String, Method, Env)> {
        let by_name = |ty: &Ty, statics_only: bool| -> Vec<(String, Method, Env)> {
            self.methods_of(ty).into_iter().filter(|(_, m, _)| m.name == name && (!statics_only || m.is_static())).collect()
        };
        match field(call, "object") {
            Some(obj) => match self.type_of_d(u, obj, d) {
                ExprTy::Val(t) => by_name(&t, false),
                ExprTy::Type(c) => by_name(&Ty::class(&c), false),
                _ => vec![],
            },
            None => {
                for c in self.enclosing_classes(u, call) {
                    let Some(m) = self.model(&c) else { continue };
                    let found = by_name(&m.this_type(), false);
                    if !found.is_empty() {
                        return found;
                    }
                }
                let mut out = Vec::new();
                for (c, mem) in &u.ctx.statics {
                    if mem == name || mem == "*" {
                        if let Some(b) = self.index.lookup_dotted(c) {
                            out.extend(by_name(&Ty::class(&b), true));
                        }
                    }
                }
                out
            }
        }
    }

    fn choose(&self, u: &Unit, cands: Vec<(String, Method, Env)>, args: &[Node], d: u32) -> Option<(String, Method, Env)> {
        if cands.len() <= 1 {
            return cands.into_iter().next();
        }
        let n = args.len();
        let fits = |m: &Method| m.params.len() == n || (m.varargs && n + 1 >= m.params.len());
        let fitting: Vec<_> = cands.iter().filter(|(_, m, _)| fits(m)).cloned().collect();
        if fitting.len() == 1 {
            return fitting.into_iter().next();
        }
        let pool = if fitting.is_empty() { cands } else { fitting };
        let arg_tys: Vec<Ty> = args.iter().map(|a| if a.kind() == "lambda_expression" { Ty::Unknown } else { self.val(u, *a, d) }).collect();
        pool.into_iter()
            .map(|c| {
                let mut score = if c.1.params.len() == n { 1 } else { 0 };
                for (i, at) in arg_tys.iter().enumerate() {
                    let Some(p) = c.1.params.get(i.min(c.1.params.len().saturating_sub(1))) else { break };
                    let p = p.subst(&c.2);
                    score += self.compat(&p, at);
                }
                (score, c)
            })
            .max_by_key(|(s, _)| *s)
            .map(|(_, c)| c)
    }

    fn compat(&self, p: &Ty, a: &Ty) -> i32 {
        match (p, a) {
            (_, Ty::Unknown) | (_, Ty::Unresolved(_)) => 0,
            (Ty::Prim(x), Ty::Prim(y)) => {
                if x == y {
                    3
                } else {
                    1
                }
            }
            (Ty::Class(pn, _), Ty::Class(an, _)) => {
                if pn == an {
                    3
                } else if self.is_subclass(an, pn) {
                    2
                } else {
                    -2
                }
            }
            (Ty::Class(pn, _), Ty::Prim(_)) => {
                if a.boxed().class_name() == Some(pn) || pn == OBJECT {
                    1
                } else {
                    -2
                }
            }
            (Ty::Prim(_), Ty::Class(an, _)) => {
                if p.boxed().class_name() == Some(an) {
                    1
                } else {
                    -2
                }
            }
            (Ty::Var(_), _) => 1,
            (Ty::Array(_), Ty::Array(_)) => 2,
            (_, Ty::Null) => 1,
            _ => 0,
        }
    }

    /// Bindings of a generic method's own type variables, from its arguments.
    fn infer(&self, u: &Unit, m: &Method, env: &Env, args: &[Node], d: u32) -> Env {
        let mut out = Env::new();
        if m.tparams.is_empty() || d > 20 {
            return out;
        }
        let vars: HashSet<String> = m.tparams.iter().map(|(v, _)| v.clone()).collect();
        for (i, a) in args.iter().enumerate() {
            let Some(p) = m.params.get(i.min(m.params.len().saturating_sub(1))) else { break };
            let mut p = p.subst(env);
            if m.varargs && i + 1 >= m.params.len() {
                if let Ty::Array(e) = &p {
                    if args.len() != m.params.len() || !matches!(self.val(u, *a, d), Ty::Array(_)) {
                        p = (**e).clone();
                    }
                }
            }
            if a.kind() == "lambda_expression" {
                // the lambda's result binds the functional interface's result variable
                let Some((sam, senv)) = self.sam(&p.upper()) else { continue };
                let Some(body) = field(*a, "body") else { continue };
                if body.kind() == "block" {
                    continue;
                }
                let bt = self.val(u, body, d);
                self.unify(&sam.ret.subst(&senv), &bt, &vars, &mut out);
                continue;
            }
            let at = self.val(u, *a, d);
            self.unify(&p, &at, &vars, &mut out);
        }
        for (v, b) in &m.tparams {
            out.entry(v.clone()).or_insert_with(|| if b.contains_var() { Ty::object() } else { b.clone() });
        }
        out
    }

    fn unify(&self, p: &Ty, a: &Ty, vars: &HashSet<String>, out: &mut Env) {
        if !a.is_known() || *a == Ty::Null {
            return;
        }
        match p {
            Ty::Var(v) if vars.contains(v) => {
                out.entry(v.clone()).or_insert_with(|| a.boxed());
            }
            Ty::Wild(Some((_, b))) => self.unify(b, a, vars, out),
            Ty::Array(pe) => {
                if let Ty::Array(ae) = a {
                    self.unify(pe, ae, vars, out);
                }
            }
            Ty::Class(pn, pargs) if !pargs.is_empty() => {
                let view = match a {
                    Ty::Class(an, _) if an == pn => Some(a.clone()),
                    Ty::Class(..) => self.hierarchy(a).into_iter().find(|(m, _)| &m.name == pn).map(|(m, env)| m.this_type().subst(&env)),
                    _ => None,
                };
                if let Some(Ty::Class(_, aargs)) = view {
                    for (pp, aa) in pargs.iter().zip(aargs.iter()) {
                        self.unify(pp, &aa.upper(), vars, out);
                    }
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------ names

    /// What a simple name used at `n` refers to: local, field, type or package.
    pub fn resolve_name(&self, u: &Unit, n: Node, name: &str, d: u32) -> Option<Sym> {
        if let Some(l) = self.find_local(u, n, name, d) {
            return Some(l);
        }
        for c in self.enclosing_classes(u, n) {
            let Some(m) = self.model(&c) else { continue };
            if let Some((owner, f, env)) = self.fields_of(&m.this_type()).into_iter().find(|(_, f, _)| f.name == name) {
                return Some(Sym::Field { owner, field: f, env });
            }
        }
        for (c, mem) in &u.ctx.statics {
            if mem == name || mem == "*" {
                if let Some(b) = self.index.lookup_dotted(c) {
                    if let Some((owner, f, env)) = self.fields_of(&Ty::class(&b)).into_iter().find(|(_, f, _)| f.name == name && acc_has(f.access, ACC_STATIC)) {
                        return Some(Sym::Field { owner, field: f, env });
                    }
                }
            }
        }
        if let Ok(Ty::Class(c, _)) = self.resolve_simple(u, n, name) {
            return Some(Sym::Type(c));
        }
        let prefix = format!("{name}.");
        if self.index.packages.contains(name) || self.index.packages.iter().any(|p| p.starts_with(&prefix)) {
            return Some(Sym::Pkg(name.to_string()));
        }
        None
    }

    /// A local variable or parameter named `name` visible at `n`.
    pub fn find_local(&self, u: &Unit, n: Node, name: &str, d: u32) -> Option<Sym> {
        let pos = n.start_byte();
        let mut cur = n.parent();
        let mut child = n;
        let local = |ty: Ty, decl: Node| Some(Sym::Local { name: name.to_string(), ty, decl: (decl.start_byte(), decl.end_byte()) });
        while let Some(c) = cur {
            match c.kind() {
                "block" | "constructor_body" | "switch_block_statement_group" | "program" => {
                    for s in named_children(c) {
                        if s.start_byte() >= pos {
                            break;
                        }
                        if s.kind() == "local_variable_declaration" {
                            if let Some(r) = self.declarator_local(u, s, name, d, pos) {
                                return Some(r);
                            }
                        }
                    }
                }
                "for_statement" => {
                    for s in named_children(c) {
                        if s.kind() == "local_variable_declaration" && s.end_byte() <= pos {
                            if let Some(r) = self.declarator_local(u, s, name, d, pos) {
                                return Some(r);
                            }
                        }
                    }
                }
                "enhanced_for_statement" => {
                    if let Some(nn) = field(c, "name").filter(|x| u.t(*x) == name) {
                        if child.id() != nn.id() {
                            let t = field(c, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                            let t = if t.is_known() { t } else { field(c, "value").map_or(Ty::Unknown, |v| self.element_type(&self.val(u, v, d))) };
                            return local(t, nn);
                        }
                    }
                }
                "catch_clause" => {
                    for p in named_children(c).into_iter().filter(|p| p.kind() == "catch_formal_parameter") {
                        if let Some(nn) = field(p, "name").filter(|x| u.t(*x) == name) {
                            let t = named_children(p).into_iter().find(|k| k.kind() == "catch_type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                            return local(t, nn);
                        }
                    }
                }
                "try_with_resources_statement" => {
                    if let Some(rs) = field(c, "resources") {
                        for r in named_children(rs) {
                            if r.start_byte() >= pos {
                                break;
                            }
                            if let Some(nn) = field(r, "name").filter(|x| u.t(*x) == name) {
                                let t = field(r, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                                let t = if t.is_known() { t } else { field(r, "value").map_or(Ty::Unknown, |v| self.val(u, v, d)) };
                                return local(t, nn);
                            }
                        }
                    }
                }
                "lambda_expression" => {
                    if let Some(ps) = field(c, "parameters") {
                        let list: Vec<Node> = match ps.kind() {
                            "identifier" => vec![ps],
                            _ => named_children(ps),
                        };
                        for (i, p) in list.iter().enumerate() {
                            let (nn, declared) = match p.kind() {
                                "identifier" => (Some(*p), None),
                                "formal_parameter" => (field(*p, "name"), field(*p, "type")),
                                _ => (None, None),
                            };
                            if let Some(nn) = nn.filter(|x| u.t(*x) == name) {
                                let t = declared.map(|t| self.ty_of_type(u, t)).filter(|t| t.is_known()).unwrap_or_else(|| self.lambda_param(u, c, i, d));
                                return local(t, nn);
                            }
                        }
                    }
                }
                "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" => {
                    if let Some(ps) = field(c, "parameters") {
                        for p in named_children(ps) {
                            let nn = match p.kind() {
                                "formal_parameter" => field(p, "name"),
                                "spread_parameter" => named_children(p).into_iter().find(|k| k.kind() == "variable_declarator").and_then(|v| field(v, "name")),
                                _ => None,
                            };
                            if let Some(nn) = nn.filter(|x| u.t(*x) == name) {
                                let (tys, _, _) = self.params(u, Some(ps));
                                let idx = named_children(ps).iter().position(|k| k.id() == p.id()).unwrap_or(0);
                                return local(tys.get(idx).cloned().unwrap_or(Ty::Unknown), nn);
                            }
                        }
                    }
                    if c.kind() == "compact_constructor_declaration" {
                        // the record's components
                    }
                    // pattern variables anywhere earlier in the body
                    if let Some(body) = field(c, "body") {
                        if let Some(r) = self.pattern_local(u, body, name, pos) {
                            return Some(r);
                        }
                    }
                    return None;
                }
                "class_body" | "interface_body" | "enum_body" => {
                    // initializer blocks and field initializers: pattern variables only
                    return None;
                }
                _ => {}
            }
            child = c;
            cur = c.parent();
        }
        None
    }

    fn declarator_local(&self, u: &Unit, decl: Node, name: &str, d: u32, pos: usize) -> Option<Sym> {
        for v in named_children(decl).into_iter().filter(|v| v.kind() == "variable_declarator") {
            let Some(nn) = field(v, "name") else { continue };
            if u.t(nn) != name || nn.start_byte() >= pos {
                continue;
            }
            let t = field(decl, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
            let t = if t.is_known() || field(decl, "type").map_or(true, |t| u.t(t) != "var") {
                with_dims(t, field(v, "dimensions").map_or(0, |x| u.t(x).matches('[').count()))
            } else {
                field(v, "value").map_or(Ty::Unknown, |x| self.val(u, x, d))
            };
            return Some(Sym::Local { name: name.to_string(), ty: t, decl: (nn.start_byte(), nn.end_byte()) });
        }
        None
    }

    fn pattern_local(&self, u: &Unit, body: Node, name: &str, pos: usize) -> Option<Sym> {
        let mut stack = vec![body];
        while let Some(n) = stack.pop() {
            if n.start_byte() > pos {
                continue;
            }
            match n.kind() {
                "instanceof_expression" => {
                    if let (Some(nn), Some(t)) = (field(n, "name"), field(n, "right")) {
                        if u.t(nn) == name && nn.end_byte() <= pos {
                            return Some(Sym::Local { name: name.into(), ty: self.ty_of_type(u, t), decl: (nn.start_byte(), nn.end_byte()) });
                        }
                    }
                }
                "type_pattern" => {
                    let kids = named_children(n);
                    if let (Some(t), Some(nn)) = (kids.first(), kids.last()) {
                        if nn.kind() == "identifier" && u.t(*nn) == name && nn.end_byte() <= pos {
                            return Some(Sym::Local { name: name.into(), ty: self.ty_of_type(u, *t), decl: (nn.start_byte(), nn.end_byte()) });
                        }
                    }
                }
                _ => {}
            }
            stack.extend(named_children(n));
        }
        None
    }

    /// Element type of an array or Iterable.
    pub fn element_type(&self, t: &Ty) -> Ty {
        if let Ty::Array(e) = t {
            return (**e).clone();
        }
        for (m, env) in self.hierarchy(t) {
            if m.name == "java.lang.Iterable" {
                return env.get("T").cloned().map_or(Ty::object(), |x| x.upper());
            }
        }
        Ty::Unknown
    }

    /// The type of a lambda's i-th parameter, from where the lambda is passed or assigned.
    fn lambda_param(&self, u: &Unit, lambda: Node, i: usize, d: u32) -> Ty {
        let target = self.lambda_target(u, lambda, d);
        let Some(t) = target else { return Ty::Unknown };
        match self.sam(&t.upper()) {
            Some((m, env)) => m.params.get(i).map_or(Ty::Unknown, |p| {
                let r = p.subst(&env).upper();
                if r.contains_var() {
                    Ty::Unknown
                } else {
                    r
                }
            }),
            None => Ty::Unknown,
        }
    }

    fn lambda_target(&self, u: &Unit, lambda: Node, d: u32) -> Option<Ty> {
        let p = lambda.parent()?;
        match p.kind() {
            "argument_list" => {
                let call = p.parent()?;
                let idx = named_children(p).iter().position(|k| k.id() == lambda.id())?;
                let args = named_children(p);
                let (cands, recv_env): (Vec<(String, Method, Env)>, Option<Env>) = match call.kind() {
                    "method_invocation" => (self.call_candidates(u, call, u.t(field(call, "name")?), d), None),
                    "object_creation_expression" => {
                        let t = self.ty_of_type(u, field(call, "type")?);
                        let name = t.class_name()?.to_string();
                        let m = self.model(&name)?;
                        let env = self.env_of(&m, if let Ty::Class(_, a) = &t { a } else { &[] });
                        (self.constructors_of(&name).into_iter().map(|c| (name.clone(), c, env.clone())).collect(), Some(env))
                    }
                    _ => return None,
                };
                let _ = recv_env;
                let fitting: Vec<_> = cands
                    .into_iter()
                    .filter(|(_, m, _)| m.params.len() == args.len() || (m.varargs && args.len() + 1 >= m.params.len()))
                    .collect();
                let (_, m, env) = fitting.into_iter().find(|(_, m, env)| {
                    m.params.get(idx).map_or(false, |pt| self.sam(&pt.subst(env).upper()).is_some())
                })?;
                // method type variables bound by the other arguments
                let others: Vec<Node> = args.iter().enumerate().filter(|(j, _)| *j != idx).map(|(_, a)| *a).filter(|a| a.kind() != "lambda_expression").collect();
                let mut menv = Env::new();
                if !m.tparams.is_empty() {
                    let vars: HashSet<String> = m.tparams.iter().map(|(v, _)| v.clone()).collect();
                    for a in others {
                        let j = args.iter().position(|k| k.id() == a.id()).unwrap_or(0);
                        if let Some(pt) = m.params.get(j) {
                            let at = self.val(u, a, d);
                            self.unify(&pt.subst(&env), &at, &vars, &mut menv);
                        }
                    }
                }
                Some(m.params.get(idx)?.subst(&env).subst(&menv))
            }
            "variable_declarator" => {
                let lv = p.parent()?;
                let t = self.ty_of_type(u, field(lv, "type")?);
                t.is_known().then_some(t)
            }
            "assignment_expression" => Some(self.val(u, field(p, "left")?, d)),
            "return_statement" => {
                let md = syntax::ancestor(p, |k| k == "method_declaration")?;
                Some(self.ty_of_type(u, field(md, "type")?))
            }
            "parenthesized_expression" | "cast_expression" => {
                if p.kind() == "cast_expression" {
                    return Some(self.ty_of_type(u, field(p, "type")?));
                }
                self.lambda_target(u, p, d)
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------ positions

    /// The receiver expression ending right before a `.` at `dot` (handles incomplete code).
    pub fn receiver_before<'t>(&self, u: &'t Unit, dot: usize) -> Option<Node<'t>> {
        if dot == 0 {
            return None;
        }
        // `x\n    .foo()`: the receiver may end before whitespace
        let mut dot = dot;
        while dot > 0 && u.text.as_bytes()[dot - 1].is_ascii_whitespace() {
            dot -= 1;
        }
        if dot == 0 {
            return None;
        }
        let mut n = u.root().descendant_for_byte_range(dot - 1, dot)?;
        if n.end_byte() != dot {
            // the leaf may be the `.` itself or whitespace: try the byte before
            n = u.root().descendant_for_byte_range(dot - 1, dot - 1)?;
        }
        if n.end_byte() != dot || n.kind() == "." {
            return None;
        }
        while let Some(p) = n.parent() {
            let expr = matches!(
                p.kind(),
                "field_access"
                    | "method_invocation"
                    | "argument_list"
                    | "type_arguments"
                    | "parenthesized_expression"
                    | "array_access"
                    | "object_creation_expression"
                    | "scoped_identifier"
                    | "cast_expression"
                    | "class_literal"
                    | "string_literal"
                    | "character_literal"
                    | "array_creation_expression"
                    | "generic_type"
                    | "scoped_type_identifier"
            );
            if p.end_byte() == dot && expr {
                n = p;
            } else {
                break;
            }
        }
        Some(n)
    }

    pub fn sym_of_ident<'t>(&self, u: &'t Unit, n: Node<'t>) -> Option<Sym> {
        let name = u.t(n);
        let parent = n.parent()?;
        let is = |f: &str| field(parent, f).map_or(false, |x| x.id() == n.id());
        match parent.kind() {
            "method_invocation" if is("name") => {
                let all = self.call_candidates(u, parent, name, 0);
                let args: Vec<Node> = field(parent, "arguments").map(named_children).unwrap_or_default();
                let (owner, method, env) = self.choose(u, all.clone(), &args, 0)?;
                Some(Sym::Method { owner, method, env, all })
            }
            "field_access" if is("field") => {
                let obj = field(parent, "object")?;
                match self.type_of(u, obj) {
                    ExprTy::Val(t) => self.fields_of(&t).into_iter().find(|(_, f, _)| f.name == name).map(|(owner, field, env)| Sym::Field { owner, field, env }),
                    ExprTy::Type(c) => {
                        if let Some((owner, field, env)) = self.fields_of(&Ty::class(&c)).into_iter().find(|(_, f, _)| f.name == name) {
                            return Some(Sym::Field { owner, field, env });
                        }
                        self.member_type(&c, name, 0).map(Sym::Type)
                    }
                    ExprTy::Pkg(p) => {
                        let q = format!("{p}.{name}");
                        Some(if self.index.has(&q) { Sym::Type(q) } else { Sym::Pkg(q) })
                    }
                    ExprTy::None => None,
                }
            }
            "method_declaration" | "constructor_declaration" | "annotation_type_element_declaration" if is("name") => {
                let owner = self.enclosing_classes(u, parent).into_iter().next()?;
                let m = self.model(&owner)?;
                let method = m.methods.iter().find(|x| x.decl.as_ref().map_or(false, |dd| dd.start == n.start_byte() && dd.path == u.path))?.clone();
                Some(Sym::Method { owner, method: method.clone(), env: Env::new(), all: vec![] })
            }
            "variable_declarator" if is("name") => {
                let g = parent.parent()?;
                if matches!(g.kind(), "field_declaration" | "constant_declaration") {
                    let owner = self.enclosing_classes(u, g).into_iter().next()?;
                    let m = self.model(&owner)?;
                    let f = m.fields.iter().find(|f| f.name == name)?.clone();
                    return Some(Sym::Field { owner, field: f, env: Env::new() });
                }
                self.find_local(u, n, name, 0).or_else(|| {
                    let t = field(g, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                    Some(Sym::Local { name: name.into(), ty: t, decl: (n.start_byte(), n.end_byte()) })
                })
            }
            "enum_constant" if is("name") => {
                let owner = self.enclosing_classes(u, parent).into_iter().next()?;
                let f = self.model(&owner)?.fields.iter().find(|f| f.name == name)?.clone();
                Some(Sym::Field { owner, field: f, env: Env::new() })
            }
            "formal_parameter" | "catch_formal_parameter" | "enhanced_for_statement" | "resource" | "inferred_parameters" | "lambda_expression" | "instanceof_expression" | "type_pattern" => {
                // a declaration: look it up from just after it
                let probe = n;
                self.find_local_decl(u, probe, name)
            }
            k if syntax::is_type_decl(k) && is("name") => self.enclosing_classes(u, n).into_iter().next().map(Sym::Type),
            "record_declaration" => None,
            "method_reference" => {
                let kids = named_children(parent);
                if kids.last().map(|l| l.id()) == Some(n.id()) && kids.len() >= 2 {
                    let recv = kids[0];
                    let ty = match self.type_of(u, recv) {
                        ExprTy::Val(t) => t,
                        ExprTy::Type(c) => Ty::class(&c),
                        _ => match self.ty_of_type(u, recv) {
                            Ty::Class(c, a) => Ty::Class(c, a),
                            _ => return None,
                        },
                    };
                    let all: Vec<_> = self.methods_of(&ty).into_iter().filter(|(_, m, _)| m.name == name).collect();
                    let (owner, method, env) = all.first()?.clone();
                    return Some(Sym::Method { owner, method, env, all });
                }
                match self.type_of(u, n) {
                    ExprTy::Type(c) => Some(Sym::Type(c)),
                    _ => self.resolve_name(u, n, name, 0),
                }
            }
            "scoped_identifier" | "scoped_type_identifier" if syntax::ancestor(parent, |k| k == "import_declaration" || k == "package_declaration").is_some() => {
                let dotted = syntax::compact(&u.text[parent_root(parent).start_byte()..n.end_byte()]);
                let dotted = dotted.trim_start_matches("static");
                match self.index.lookup_dotted(dotted) {
                    Some(b) => Some(Sym::Type(b)),
                    None => {
                        // a static member: Foo.bar
                        if let Some((c, mem)) = dotted.rsplit_once('.') {
                            if let Some(b) = self.index.lookup_dotted(c) {
                                let ty = Ty::class(&b);
                                if let Some((owner, field, env)) = self.fields_of(&ty).into_iter().find(|(_, f, _)| f.name == mem) {
                                    return Some(Sym::Field { owner, field, env });
                                }
                                let all: Vec<_> = self.methods_of(&ty).into_iter().filter(|(_, m, _)| m.name == mem).collect();
                                if let Some((owner, method, env)) = all.first().cloned() {
                                    return Some(Sym::Method { owner, method, env, all });
                                }
                            }
                        }
                        Some(Sym::Pkg(dotted.to_string()))
                    }
                }
            }
            "scoped_type_identifier" => {
                let dotted = syntax::compact(&u.text[parent_root(parent).start_byte()..n.end_byte()]);
                match self.resolve_dotted(u, n, &dotted) {
                    Ty::Class(c, _) => Some(Sym::Type(c)),
                    _ => None,
                }
            }
            "marker_annotation" | "annotation" => match self.resolve_simple(u, n, name) {
                Ok(Ty::Class(c, _)) => Some(Sym::Type(c)),
                _ => None,
            },
            _ => {
                if n.kind() == "type_identifier" {
                    return match self.ty_of_type(u, n) {
                        Ty::Class(c, _) => Some(Sym::Type(c)),
                        _ => None,
                    };
                }
                if parent.kind() == "object_creation_expression" {
                    return None;
                }
                // `new Foo(...)` has its name as a type; a bare identifier is an expression
                self.resolve_name(u, n, name, 0)
            }
        }
    }

    fn find_local_decl(&self, u: &Unit, n: Node, name: &str) -> Option<Sym> {
        // pretend the use is right after the declaration, inside the same scope
        let scope = syntax::ancestor(n, |k| matches!(k, "block" | "lambda_expression" | "method_declaration" | "constructor_declaration" | "catch_clause" | "enhanced_for_statement" | "try_with_resources_statement"))?;
        let probe = descendant_after(scope, n.end_byte()).unwrap_or(n);
        match self.find_local(u, probe, name, 0) {
            Some(s @ Sym::Local { .. }) => Some(s),
            _ => {
                let t = n.parent().and_then(|p| field(p, "type")).map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                Some(Sym::Local { name: name.into(), ty: t, decl: (n.start_byte(), n.end_byte()) })
            }
        }
    }
}

fn descendant_after(scope: Node, pos: usize) -> Option<Node> {
    let mut stack = vec![scope];
    let mut best: Option<Node> = None;
    while let Some(n) = stack.pop() {
        if n.end_byte() <= pos {
            continue;
        }
        if n.start_byte() >= pos && n.child_count() == 0 {
            if best.map_or(true, |b| n.start_byte() < b.start_byte()) {
                best = Some(n);
            }
            continue;
        }
        let mut c = n.walk();
        stack.extend(n.children(&mut c));
    }
    best
}

fn parent_root(n: Node) -> Node {
    let mut cur = n;
    while let Some(p) = cur.parent() {
        if matches!(p.kind(), "scoped_identifier" | "scoped_type_identifier") {
            cur = p;
        } else {
            break;
        }
    }
    // leftmost leaf
    let mut l = cur;
    while let Some(c) = l.named_child(0) {
        l = c;
    }
    l
}

pub fn find_type_decl<'t>(u: &'t Unit, bin: &str) -> Option<Node<'t>> {
    let rest = if u.ctx.package.is_empty() { bin } else { bin.strip_prefix(&format!("{}.", u.ctx.package))? };
    let mut scope = u.root();
    let mut found = None;
    for part in rest.split('$') {
        let mut next = None;
        let mut bodies = vec![scope];
        if let Some(b) = field(scope, "body") {
            bodies = vec![b];
            for x in named_children(b) {
                if x.kind() == "enum_body_declarations" {
                    bodies.push(x);
                }
            }
        }
        for b in bodies {
            for c in named_children(b) {
                if syntax::is_type_decl(c.kind()) && field(c, "name").map_or(false, |n| u.t(n) == part) {
                    next = Some(c);
                }
            }
        }
        scope = next?;
        found = Some(scope);
    }
    found
}

pub fn is_type_kind(k: &str) -> bool {
    matches!(
        k,
        "type_identifier" | "scoped_type_identifier" | "generic_type" | "array_type" | "integral_type" | "floating_point_type" | "boolean_type" | "void_type" | "annotated_type"
    )
}

pub fn with_dims(t: Ty, dims: usize) -> Ty {
    (0..dims).fold(t, |acc, _| Ty::Array(Box::new(acc)))
}

pub fn acc_has(a: u16, f: u16) -> bool {
    a & f != 0
}

fn access_of(m: &syntax::Mods) -> u16 {
    let mut a = 0;
    for (k, f) in [("public", ACC_PUBLIC), ("private", ACC_PRIVATE), ("protected", ACC_PROTECTED), ("static", ACC_STATIC), ("final", ACC_FINAL), ("abstract", ACC_ABSTRACT)] {
        if m.has(k) {
            a |= f;
        }
    }
    if let Some(args) = m.annotation("Deprecated") {
        a |= crate::classfile::ACC_X_DEPRECATED;
        if syntax::compact(args).contains("forRemoval=true") {
            a |= crate::classfile::ACC_X_REMOVAL;
        }
    }
    a
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn synthetic(name: &str, params: Vec<Ty>, names: Vec<String>, ret: Ty, access: u16, decl: Option<Decl>) -> Method {
    Method { name: name.into(), tparams: vec![], params, param_names: names, ret, access, varargs: false, decl, lombok: None, throws: vec![] }
}

trait Tag {
    fn lombok(self, tag: &'static str) -> Self;
}

impl Tag for Method {
    fn lombok(mut self, tag: &'static str) -> Self {
        self.lombok = Some(tag);
        self
    }
}

pub fn erasure(t: &Ty) -> String {
    match t {
        Ty::Class(n, _) => n.clone(),
        Ty::Array(e) => format!("{}[]", erasure(e)),
        Ty::Var(_) => OBJECT.into(),
        other => other.display(),
    }
}

fn numeric(l: &Ty, r: &Ty) -> Ty {
    let rank = |t: &Ty| match t.clone() {
        Ty::Prim(p) => ["byte", "short", "char", "int", "long", "float", "double"].iter().position(|x| *x == p).map_or(3, |i| i.max(3)),
        Ty::Class(n, _) => match n.as_str() {
            "java.lang.Long" => 4,
            "java.lang.Float" => 5,
            "java.lang.Double" => 6,
            _ => 3,
        },
        _ => 3,
    };
    let r = rank(l).max(rank(r));
    Ty::Prim(["byte", "short", "char", "int", "long", "float", "double"][r])
}

/// A method's own type variables left unbound read as Object.
fn erase_unbound(t: &Ty, m: &Method) -> Ty {
    if m.tparams.is_empty() {
        return t.clone();
    }
    let env: Env = m.tparams.iter().map(|(v, _)| (v.clone(), Ty::object())).collect();
    t.subst(&env)
}
