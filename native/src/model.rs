//! Types and class members, from class files and from source.
//!
//! Class names are binary names with dots: `java.util.Map$Entry`.

use crate::classfile::{self, RawClass, RawMember};
use crate::fast::{fx_map_cap, FxHashMap};
use std::path::PathBuf;
use std::rc::Rc;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Prim(&'static str),
    Class(String, Vec<Ty>),
    Array(Box<Ty>),
    Var(String),
    /// `?` (None), `? extends T` (true), `? super T` (false)
    Wild(Option<(bool, Box<Ty>)>),
    Null,
    /// A type name that does not resolve; kept for display.
    Unresolved(String),
    Unknown,
}

pub const PRIMS: [&str; 9] = ["int", "long", "boolean", "double", "float", "char", "byte", "short", "void"];

#[inline]
pub fn prim(name: &str) -> Option<Ty> {
    PRIMS.iter().find(|p| **p == name).map(|p| Ty::Prim(p))
}

impl Ty {
    #[inline]
    pub fn class(name: &str) -> Ty {
        Ty::Class(name.to_string(), Vec::new())
    }

    #[inline]
    pub fn object() -> Ty {
        Ty::class("java.lang.Object")
    }

    #[inline]
    pub fn string() -> Ty {
        Ty::class("java.lang.String")
    }

    #[inline]
    pub fn is_known(&self) -> bool {
        !matches!(self, Ty::Unknown | Ty::Unresolved(_))
    }

    /// The class name of a class type, after wildcards and boxing.
    #[inline]
    pub fn class_name(&self) -> Option<&str> {
        match self {
            Ty::Class(n, _) => Some(n),
            Ty::Wild(Some((_, b))) => b.class_name(),
            _ => None,
        }
    }

    /// Short display: `List<String>`, `Map.Entry<K, V>`, `int[]`.
    pub fn display(&self) -> String {
        match self {
            Ty::Prim(p) => p.to_string(),
            Ty::Class(n, args) => {
                let mut s = if let Some(outer_end) = n.rfind('$') {
                    let outer = &n[..outer_end];
                    format!("{}.{}", simple_name(outer), simple_name(&n[outer_end + 1..]))
                } else {
                    simple_name(n).to_string()
                };
                if !args.is_empty() {
                    s.push('<');
                    for (i, a) in args.iter().enumerate() {
                        if i > 0 {
                            s.push_str(", ");
                        }
                        s.push_str(&a.display());
                    }
                    s.push('>');
                }
                s
            }
            Ty::Array(e) => format!("{}[]", e.display()),
            Ty::Var(v) => v.clone(),
            Ty::Wild(None) => "?".into(),
            Ty::Wild(Some((true, b))) => format!("? extends {}", b.display()),
            Ty::Wild(Some((false, b))) => format!("? super {}", b.display()),
            Ty::Null => "null".into(),
            Ty::Unresolved(n) => n.clone(),
            Ty::Unknown => "?".into(),
        }
    }

    /// Fully qualified display: `java.util.List<java.lang.String>`.
    pub fn qualified(&self) -> String {
        match self {
            Ty::Class(n, args) if !args.is_empty() => {
                let mut out = dotted(n);
                out.push('<');
                for (i, a) in args.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&a.qualified());
                }
                out.push('>');
                out
            }
            Ty::Class(n, _) => dotted(n),
            Ty::Array(e) => format!("{}[]", e.qualified()),
            _ => self.display(),
        }
    }

    /// Replaces type variables.
    pub fn subst(&self, env: &FxHashMap<String, Ty>) -> Ty {
        if env.is_empty() {
            return self.clone();
        }
        match self {
            Ty::Var(v) => env.get(v).cloned().unwrap_or_else(|| self.clone()),
            Ty::Class(n, args) => {
                if args.is_empty() {
                    return Ty::Class(n.clone(), Vec::new());
                }
                Ty::Class(n.clone(), args.iter().map(|a| a.subst(env)).collect())
            }
            Ty::Array(e) => Ty::Array(Box::new(e.subst(env))),
            Ty::Wild(Some((ext, b))) => Ty::Wild(Some((*ext, Box::new(b.subst(env))))),
            _ => self.clone(),
        }
    }

    /// What a value of this type reads as: `? extends T` -> T, `?` -> Object.
    #[inline]
    pub fn upper(&self) -> Ty {
        match self {
            Ty::Wild(Some((_, b))) => b.upper(),
            Ty::Wild(None) => Ty::object(),
            _ => self.clone(),
        }
    }

    pub fn boxed(&self) -> Ty {
        match self {
            Ty::Prim(p) => Ty::class(match *p {
                "int" => "java.lang.Integer",
                "long" => "java.lang.Long",
                "boolean" => "java.lang.Boolean",
                "double" => "java.lang.Double",
                "float" => "java.lang.Float",
                "char" => "java.lang.Character",
                "byte" => "java.lang.Byte",
                "short" => "java.lang.Short",
                _ => "java.lang.Void",
            }),
            _ => self.clone(),
        }
    }

    #[inline]
    pub fn contains_var(&self) -> bool {
        match self {
            Ty::Var(_) => true,
            Ty::Class(_, a) => a.iter().any(|t| t.contains_var()),
            Ty::Array(e) => e.contains_var(),
            Ty::Wild(Some((_, b))) => b.contains_var(),
            _ => false,
        }
    }
}

/// `java.util.Map$Entry` -> `Entry`, `java.lang.String` -> `String`.
#[inline]
pub fn simple_name(n: &str) -> &str {
    let n = n.split('#').next().unwrap_or(n);
    let i = n.rfind(['.', '$']).map_or(0, |i| i + 1);
    &n[i..]
}

/// `a.B$C#120` (a local class) -> `a.B.C`.
pub fn dotted(n: &str) -> String {
    if !n.contains(['$', '#']) {
        return n.to_string();
    }
    let mut out = String::with_capacity(n.len());
    let mut skip = false;
    for ch in n.chars() {
        match ch {
            '#' => skip = true,
            '$' | '.' => {
                skip = false;
                out.push('.');
            }
            _ if skip => {}
            _ => out.push(ch),
        }
    }
    out
}

#[inline]
pub fn package_of(n: &str) -> &str {
    let top = n.find('$').map_or(n, |i| &n[..i]);
    top.rfind('.').map_or("", |i| &top[..i])
}

#[derive(Clone, Debug)]
pub struct Decl {
    pub path: PathBuf,
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Kind {
    Class,
    Interface,
    Enum,
    Record,
    Annotation,
}

#[derive(Clone, Debug)]
pub struct Field {
    pub name: String,
    pub ty: Ty,
    pub access: u16,
    pub enum_constant: bool,
    pub decl: Option<Decl>,
    /// Which Lombok annotation made it, if any.
    pub lombok: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct Method {
    pub name: String,
    pub tparams: Vec<(String, Ty)>,
    pub params: Vec<Ty>,
    pub param_names: Vec<String>,
    pub ret: Ty,
    pub access: u16,
    pub varargs: bool,
    pub decl: Option<Decl>,
    pub lombok: Option<&'static str>,
    /// Exceptions in its `throws` clause.
    pub throws: Vec<Ty>,
}

impl Method {
    #[inline]
    pub fn is_ctor(&self) -> bool {
        self.name == "<init>"
    }
    #[inline]
    pub fn is_static(&self) -> bool {
        self.access & classfile::ACC_STATIC != 0
    }
    pub fn param_label(&self, i: usize, env: &FxHashMap<String, Ty>) -> String {
        let mut t = self.params[i].subst(env).display();
        if self.varargs && i + 1 == self.params.len() {
            if let Some(s) = t.strip_suffix("[]") {
                t = format!("{s}...");
            }
        }
        match self.param_names.get(i).filter(|n| !n.is_empty()) {
            Some(n) => format!("{t} {n}"),
            None => t,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ClassModel {
    pub name: String,
    pub kind: Kind,
    pub access: u16,
    pub tparams: Vec<(String, Ty)>,
    pub sup: Option<Ty>,
    pub ifaces: Vec<Ty>,
    pub fields: Vec<Rc<Field>>,
    pub methods: Vec<Rc<Method>>,
    /// Binary names of member classes.
    pub nested: Vec<String>,
    pub decl: Option<Decl>,
    /// Is it a static member class (or top level)?
    #[allow(dead_code)] // kept for nested-class completion
    pub is_static: bool,
    /// O(1) field lookup by name -> index in `fields`.
    pub fields_by_name: FxHashMap<String, usize>,
    /// O(1) method lookup by name -> indices in `methods`.
    pub methods_by_name: FxHashMap<String, Vec<usize>>,
}

impl ClassModel {
    /// Builds the O(1) member lookup maps once after all fields/methods (including Lombok) are added.
    pub fn build_indices(&mut self) {
        self.fields_by_name = fx_map_cap(self.fields.len());
        for (i, f) in self.fields.iter().enumerate() {
            self.fields_by_name.entry(f.name.clone()).or_insert(i);
        }
        self.methods_by_name = fx_map_cap(self.methods.len());
        for (i, m) in self.methods.iter().enumerate() {
            self.methods_by_name.entry(m.name.clone()).or_default().push(i);
        }
    }

    #[inline]
    pub fn field_by_name(&self, name: &str) -> Option<&Rc<Field>> {
        self.fields_by_name.get(name).map(|&i| &self.fields[i])
    }

    #[inline]
    pub fn methods_named(&self, name: &str) -> &[usize] {
        self.methods_by_name.get(name).map_or(&[], Vec::as_slice)
    }

    /// The type of `this` inside the class: `Foo<T>` with its own variables.
    pub fn this_type(&self) -> Ty {
        Ty::Class(self.name.clone(), self.tparams.iter().map(|(n, _)| Ty::Var(n.clone())).collect())
    }
}

// ------------------------------------------------------------------ signatures

struct Sig<'a> {
    b: &'a [u8],
    i: usize,
}

impl<'a> Sig<'a> {
    #[inline]
    fn peek(&self) -> u8 {
        *self.b.get(self.i).unwrap_or(&0)
    }
    fn ident(&mut self, stops: &[u8]) -> String {
        let s = self.i;
        while self.i < self.b.len() && !stops.contains(&self.b[self.i]) {
            self.i += 1;
        }
        match std::str::from_utf8(&self.b[s..self.i]) {
            Ok(v) => v.to_string(),
            Err(_) => String::from_utf8_lossy(&self.b[s..self.i]).into_owned(),
        }
    }

    fn tparams(&mut self) -> Vec<(String, Ty)> {
        let mut out = Vec::new();
        if self.peek() != b'<' {
            return out;
        }
        self.i += 1;
        while self.i < self.b.len() && self.peek() != b'>' {
            let name = self.ident(b":");
            let mut bound = None;
            while self.peek() == b':' {
                self.i += 1;
                if matches!(self.peek(), b'L' | b'T' | b'[') {
                    let t = self.ty();
                    if bound.is_none() {
                        bound = Some(t);
                    }
                }
            }
            out.push((name, bound.unwrap_or_else(Ty::object)));
        }
        self.i += 1;
        out
    }

    fn ty(&mut self) -> Ty {
        let c = self.peek();
        self.i += 1;
        match c {
            b'B' => Ty::Prim("byte"),
            b'C' => Ty::Prim("char"),
            b'D' => Ty::Prim("double"),
            b'F' => Ty::Prim("float"),
            b'I' => Ty::Prim("int"),
            b'J' => Ty::Prim("long"),
            b'S' => Ty::Prim("short"),
            b'Z' => Ty::Prim("boolean"),
            b'V' => Ty::Prim("void"),
            b'[' => Ty::Array(Box::new(self.ty())),
            b'T' => {
                let n = self.ident(b";");
                self.i += 1;
                Ty::Var(n)
            }
            b'L' => {
                let mut name = self.ident(b"<;.");
                let mut args = Vec::new();
                loop {
                    if self.peek() == b'<' {
                        self.i += 1;
                        args.clear();
                        while self.i < self.b.len() && self.peek() != b'>' {
                            args.push(match self.peek() {
                                b'*' => {
                                    self.i += 1;
                                    Ty::Wild(None)
                                }
                                b'+' => {
                                    self.i += 1;
                                    Ty::Wild(Some((true, Box::new(self.ty()))))
                                }
                                b'-' => {
                                    self.i += 1;
                                    Ty::Wild(Some((false, Box::new(self.ty()))))
                                }
                                _ => self.ty(),
                            });
                        }
                        self.i += 1;
                    }
                    if self.peek() == b'.' {
                        self.i += 1;
                        name.push('$');
                        name.push_str(&self.ident(b"<;."));
                        continue;
                    }
                    break;
                }
                self.i += 1; // ';'
                slash_to_dot(&mut name);
                Ty::Class(name, args)
            }
            _ => Ty::Unknown,
        }
    }
}

#[inline]
fn slash_to_dot(s: &mut String) {
    // SAFETY: replacing ASCII '/' with ASCII '.' preserves UTF-8 validity.
    unsafe {
        for b in s.as_bytes_mut() {
            if *b == b'/' {
                *b = b'.';
            }
        }
    }
}

fn parse_method_sig(s: &str) -> (Vec<(String, Ty)>, Vec<Ty>, Ty) {
    let mut p = Sig { b: s.as_bytes(), i: 0 };
    let tparams = p.tparams();
    let mut params = Vec::new();
    if p.peek() == b'(' {
        p.i += 1;
        while p.i < p.b.len() && p.peek() != b')' {
            params.push(p.ty());
        }
        p.i += 1;
    }
    let ret = p.ty();
    (tparams, params, ret)
}

pub fn parse_field_sig(s: &str) -> Ty {
    Sig { b: s.as_bytes(), i: 0 }.ty()
}

fn binary(n: &str) -> String {
    let mut s = n.to_string();
    slash_to_dot(&mut s);
    s
}

/// Builds the model of a class file.
pub fn from_class(raw: RawClass) -> ClassModel {
    use classfile::*;
    let name = binary(&raw.name);
    let kind = if raw.access & ACC_ANNOTATION != 0 {
        Kind::Annotation
    } else if raw.access & ACC_INTERFACE != 0 {
        Kind::Interface
    } else if raw.access & ACC_ENUM != 0 {
        Kind::Enum
    } else if raw.super_name.as_deref() == Some("java/lang/Record") {
        Kind::Record
    } else {
        Kind::Class
    };
    let (tparams, sup, ifaces) = match &raw.signature {
        Some(s) => {
            let mut p = Sig { b: s.as_bytes(), i: 0 };
            let tp = p.tparams();
            let sup = p.ty();
            let mut ifs = Vec::new();
            while p.i < p.b.len() {
                ifs.push(p.ty());
            }
            (tp, Some(sup), ifs)
        }
        None => (
            Vec::new(),
            raw.super_name.as_deref().map(|s| Ty::class(&binary(s))),
            raw.interfaces.iter().map(|i| Ty::class(&binary(i))).collect(),
        ),
    };
    let mut access = raw.access;
    let mut is_static = true;
    let mut nested = Vec::new();
    for (inner, outer, fl) in &raw.inner {
        if *inner == raw.name {
            access = *fl;
            is_static = fl & ACC_STATIC != 0 || fl & ACC_INTERFACE != 0;
        } else if outer.as_deref() == Some(raw.name.as_str()) && fl & ACC_SYNTHETIC == 0 {
            nested.push(binary(inner));
        }
    }
    let visible = |m: &RawMember| m.access & (ACC_SYNTHETIC | ACC_BRIDGE) == 0 && m.access & ACC_PRIVATE == 0;
    let fields = raw
        .fields
        .iter()
        .filter(|f| visible(f))
        .map(|f| {
            Rc::new(Field {
                name: f.name.clone(),
                ty: parse_field_sig(f.signature.as_deref().unwrap_or(&f.desc)),
                access: f.access,
                enum_constant: f.access & ACC_ENUM != 0,
                decl: None,
                lombok: None,
            })
        })
        .collect();
    let methods = raw
        .methods
        .iter()
        .filter(|m| visible(m) && m.name != "<clinit>")
        .map(|m| {
            let (mut tp, mut params, ret) = parse_method_sig(&m.desc);
            if let Some(s) = &m.signature {
                let (stp, sparams, sret) = parse_method_sig(s);
                // a signature may leave out synthetic parameters (enum and inner class constructors)
                if sparams.len() == params.len() || m.name != "<init>" {
                    tp = stp;
                    params = sparams;
                    return Rc::new(mk_method(m, tp, params, sret));
                }
            }
            Rc::new(mk_method(m, tp, params, ret))
        })
        .collect();
    let mut m = ClassModel {
        name,
        kind,
        access,
        tparams,
        sup,
        ifaces,
        fields,
        methods,
        nested,
        decl: None,
        is_static,
        fields_by_name: fx_map_cap(0),
        methods_by_name: fx_map_cap(0),
    };
    m.build_indices();
    m
}

fn mk_method(m: &RawMember, tparams: Vec<(String, Ty)>, params: Vec<Ty>, ret: Ty) -> Method {
    let mut names = m.param_names.clone();
    if names.len() != params.len() {
        names.clear();
    }
    Method {
        name: m.name.clone(),
        tparams,
        params,
        param_names: names,
        ret,
        access: m.access,
        varargs: m.access & classfile::ACC_VARARGS != 0,
        decl: None,
        lombok: None,
        throws: if m.signature.as_deref().map_or(false, |s| s.contains('^')) {
            Vec::new()
        } else {
            m.throws.iter().map(|t| Ty::class(&binary(t))).collect()
        },
    }
}
