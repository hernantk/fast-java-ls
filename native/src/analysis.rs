//! Name and type resolution over tree-sitter trees: class models (with Lombok), type names,
//! expression types, generic substitution, and the symbol under a position.

use crate::classfile::{self, ACC_ABSTRACT, ACC_FINAL, ACC_PRIVATE, ACC_PROTECTED, ACC_PUBLIC, ACC_STATIC};
use crate::fast::{fx_map, fx_map_cap, fx_set, fx_set_cap, FxHashMap, FxHashSet};
use crate::index::{Index, Loc};
use crate::model::{self, ClassModel, Decl, Field, Kind, Method, Ty};
use crate::syntax::{self, field, find_named, first_named, for_each_named, has_child_kind, named_children, text, FileCtx};
use crate::text::Lines;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::rc::Rc;
use tree_sitter::{Node, Tree};

pub type Env = FxHashMap<String, Ty>;
pub type Hierarchy = Vec<(Rc<ClassModel>, Rc<Env>)>;
pub type FieldEntry = (String, Rc<Field>, Rc<Env>);
pub type MethodEntry = (String, Rc<Method>, Rc<Env>);

/// Type declaration scope collected once via O(N) TreeCursor walk (eliminates `Node::parent()`!).
#[derive(Clone, Debug)]
pub struct TypeScope {
    pub node_id: usize,
    pub start: usize,
    pub end: usize,
    pub bin: String,
    pub simple: String,
    pub is_local: bool,
}

/// Generic type-parameter scope collected once per Unit.
#[derive(Clone, Debug)]
pub struct TypeParamScope {
    pub start: usize,
    pub end: usize,
    pub names: Vec<String>,
}

/// Local variable / parameter / lambda / pattern declaration collected once per Unit.
#[derive(Clone, Copy, Debug)]
pub enum LocalKind {
    VarDecl { decl_start: usize, decl_end: usize, declarator_start: usize, declarator_end: usize, is_var: bool, dims: usize },
    FormalParam { param_start: usize, param_end: usize, is_spread: bool, dims: usize },
    EnhancedFor { stmt_start: usize, stmt_end: usize },
    CatchParam { param_start: usize, param_end: usize },
    Resource { res_start: usize, res_end: usize },
    LambdaParam { lambda_start: usize, lambda_end: usize, index: usize, has_type: bool, param_start: usize, param_end: usize },
    Pattern { type_start: usize, type_end: usize },
}

#[derive(Clone, Debug)]
pub struct LocalDecl {
    pub name_start: usize,
    pub name_end: usize,
    pub vis_start: usize,
    pub vis_end: usize,
    pub owner_body: (usize, usize),
    pub is_pattern: bool,
    pub kind: LocalKind,
}

/// Single-pass O(N) TreeCursor scope index for a `Unit`.
/// Eliminates all expensive O(depth²) `tree_sitter::Node::parent()` walks!
pub struct UnitScopeIndex {
    pub type_scopes: Vec<TypeScope>,
    pub has_local_types: bool,
    pub type_param_scopes: Vec<TypeParamScope>,
    pub anon_bodies: Vec<(usize, usize)>,
    pub body_ranges: Vec<(usize, usize)>,
    pub locals_by_name: FxHashMap<String, Vec<LocalDecl>>,
}

impl UnitScopeIndex {
    pub fn build(root: Node, src: &str, package: &str) -> UnitScopeIndex {
        let mut idx = UnitScopeIndex {
            type_scopes: Vec::with_capacity(4),
            has_local_types: false,
            type_param_scopes: Vec::new(),
            anon_bodies: Vec::new(),
            body_ranges: Vec::with_capacity(4),
            locals_by_name: fx_map_cap(32),
        };
        let mut type_stack: Vec<String> = Vec::new();
        let mut body_stack: Vec<(usize, usize)> = vec![(0, usize::MAX)];
        let mut block_stack: Vec<(usize, usize)> = vec![(root.start_byte(), root.end_byte())];
        let mut method_body_stack: Vec<Option<(usize, usize)>> = Vec::new();
        Self::walk(root, "", src, package, &mut type_stack, &mut body_stack, &mut block_stack, &mut method_body_stack, &mut idx);
        idx
    }

    #[allow(clippy::too_many_arguments)]
    fn walk(
        n: Node,
        parent_kind: &str,
        src: &str,
        package: &str,
        type_stack: &mut Vec<String>,
        body_stack: &mut Vec<(usize, usize)>,
        block_stack: &mut Vec<(usize, usize)>,
        method_body_stack: &mut Vec<Option<(usize, usize)>>,
        idx: &mut UnitScopeIndex,
    ) {
        let kind = n.kind();
        if matches!(kind, "import_declaration" | "package_declaration" | "line_comment" | "block_comment") {
            return;
        }
        let owner_body = *body_stack.last().unwrap();

        // 1. Type parameters on any declaration
        if let Some(tp) = field(n, "type_parameters") {
            let mut names = Vec::new();
            for_each_named(tp, |p| {
                if p.kind() == "type_parameter" {
                    if let Some(k) = first_named(p) {
                        names.push(text(k, src).to_string());
                    }
                }
            });
            if !names.is_empty() {
                idx.type_param_scopes.push(TypeParamScope { start: n.start_byte(), end: n.end_byte(), names });
            }
        }

        // 2. Type declarations
        let mut pushed_type = false;
        if syntax::is_type_decl(kind) {
            if let Some(name_n) = field(n, "name") {
                let simple = text(name_n, src);
                let is_local = !matches!(parent_kind, "" | "program" | "class_body" | "interface_body" | "enum_body" | "enum_body_declarations" | "annotation_type_body");
                let bin = match type_stack.last() {
                    None => {
                        if package.is_empty() {
                            simple.to_string()
                        } else {
                            format!("{package}.{simple}")
                        }
                    }
                    Some(prev) if is_local => format!("{prev}${simple}#{}", n.start_byte()),
                    Some(prev) => format!("{prev}${simple}"),
                };
                if is_local {
                    idx.has_local_types = true;
                }
                idx.type_scopes.push(TypeScope {
                    node_id: n.id(),
                    start: n.start_byte(),
                    end: n.end_byte(),
                    bin: bin.clone(),
                    simple: simple.to_string(),
                    is_local,
                });
                type_stack.push(bin);
                pushed_type = true;
            }
        }

        // 3. Class/interface/enum bodies & anonymous class bodies
        let mut pushed_body = false;
        if matches!(kind, "class_body" | "interface_body" | "enum_body") {
            let r = (n.start_byte(), n.end_byte());
            idx.body_ranges.push(r);
            body_stack.push(r);
            pushed_body = true;
            if kind == "class_body" && matches!(parent_kind, "object_creation_expression" | "enum_constant") {
                idx.anon_bodies.push(r);
            }
        }

        // 4. Lexical blocks for local variables
        let mut pushed_block = false;
        if matches!(kind, "block" | "constructor_body" | "switch_block_statement_group" | "for_statement") {
            block_stack.push((n.start_byte(), n.end_byte()));
            pushed_block = true;
        }

        // 5. Method/constructor body scope for pattern variables + formal parameters
        let mut pushed_mbody = false;
        match kind {
            "method_declaration" | "constructor_declaration" | "compact_constructor_declaration" => {
                let mb = field(n, "body").map(|b| (b.start_byte(), b.end_byte()));
                method_body_stack.push(mb);
                pushed_mbody = true;
                if let Some(ps) = field(n, "parameters") {
                    for_each_named(ps, |p| match p.kind() {
                        "formal_parameter" => {
                            if let Some(nn) = field(p, "name") {
                                let dims = field(p, "dimensions").map_or(0, |x| text(x, src).matches('[').count());
                                idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                    name_start: nn.start_byte(),
                                    name_end: nn.end_byte(),
                                    vis_start: n.start_byte(),
                                    vis_end: n.end_byte(),
                                    owner_body,
                                    is_pattern: false,
                                    kind: LocalKind::FormalParam { param_start: p.start_byte(), param_end: p.end_byte(), is_spread: false, dims },
                                });
                            }
                        }
                        "spread_parameter" => {
                            if let Some(nn) = find_named(p, |k| k.kind() == "variable_declarator").and_then(|v| field(v, "name")) {
                                idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                    name_start: nn.start_byte(),
                                    name_end: nn.end_byte(),
                                    vis_start: n.start_byte(),
                                    vis_end: n.end_byte(),
                                    owner_body,
                                    is_pattern: false,
                                    kind: LocalKind::FormalParam { param_start: p.start_byte(), param_end: p.end_byte(), is_spread: true, dims: 0 },
                                });
                            }
                        }
                        _ => {}
                    });
                }
            }
            "local_variable_declaration" => {
                let is_var = field(n, "type").map_or(false, |t| text(t, src) == "var");
                let enclosing_end = block_stack.last().map_or(n.end_byte(), |b| b.1);
                let is_for_init = parent_kind == "for_statement";
                for_each_named(n, |v| {
                    if v.kind() == "variable_declarator" {
                        if let Some(nn) = field(v, "name") {
                            let dims = field(v, "dimensions").map_or(0, |x| text(x, src).matches('[').count());
                            let vis_start = if is_for_init { n.end_byte() } else { nn.start_byte() + 1 };
                            idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                name_start: nn.start_byte(),
                                name_end: nn.end_byte(),
                                vis_start,
                                vis_end: enclosing_end,
                                owner_body,
                                is_pattern: false,
                                kind: LocalKind::VarDecl {
                                    decl_start: n.start_byte(),
                                    decl_end: n.end_byte(),
                                    declarator_start: v.start_byte(),
                                    declarator_end: v.end_byte(),
                                    is_var,
                                    dims,
                                },
                            });
                        }
                    }
                });
            }
            "enhanced_for_statement" => {
                if let Some(nn) = field(n, "name") {
                    idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                        name_start: nn.start_byte(),
                        name_end: nn.end_byte(),
                        vis_start: n.start_byte(),
                        vis_end: n.end_byte(),
                        owner_body,
                        is_pattern: false,
                        kind: LocalKind::EnhancedFor { stmt_start: n.start_byte(), stmt_end: n.end_byte() },
                    });
                }
            }
            "catch_clause" => {
                for_each_named(n, |p| {
                    if p.kind() == "catch_formal_parameter" {
                        if let Some(nn) = field(p, "name") {
                            idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                name_start: nn.start_byte(),
                                name_end: nn.end_byte(),
                                vis_start: n.start_byte(),
                                vis_end: n.end_byte(),
                                owner_body,
                                is_pattern: false,
                                kind: LocalKind::CatchParam { param_start: p.start_byte(), param_end: p.end_byte() },
                            });
                        }
                    }
                });
            }
            "try_with_resources_statement" => {
                if let Some(rs) = field(n, "resources") {
                    for_each_named(rs, |r| {
                        if let Some(nn) = field(r, "name") {
                            idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                name_start: nn.start_byte(),
                                name_end: nn.end_byte(),
                                vis_start: r.start_byte() + 1,
                                vis_end: n.end_byte(),
                                owner_body,
                                is_pattern: false,
                                kind: LocalKind::Resource { res_start: r.start_byte(), res_end: r.end_byte() },
                            });
                        }
                    });
                }
            }
            "lambda_expression" => {
                if let Some(ps) = field(n, "parameters") {
                    if ps.kind() == "identifier" {
                        idx.locals_by_name.entry(text(ps, src).to_string()).or_default().push(LocalDecl {
                            name_start: ps.start_byte(),
                            name_end: ps.end_byte(),
                            vis_start: n.start_byte(),
                            vis_end: n.end_byte(),
                            owner_body,
                            is_pattern: false,
                            kind: LocalKind::LambdaParam {
                                lambda_start: n.start_byte(),
                                lambda_end: n.end_byte(),
                                index: 0,
                                has_type: false,
                                param_start: ps.start_byte(),
                                param_end: ps.end_byte(),
                            },
                        });
                    } else {
                        let mut pi = 0usize;
                        for_each_named(ps, |p| {
                            let (nn, has_type) = match p.kind() {
                                "identifier" => (Some(p), false),
                                "formal_parameter" => (field(p, "name"), field(p, "type").is_some()),
                                _ => (None, false),
                            };
                            if let Some(nn) = nn {
                                idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                    name_start: nn.start_byte(),
                                    name_end: nn.end_byte(),
                                    vis_start: n.start_byte(),
                                    vis_end: n.end_byte(),
                                    owner_body,
                                    is_pattern: false,
                                    kind: LocalKind::LambdaParam {
                                        lambda_start: n.start_byte(),
                                        lambda_end: n.end_byte(),
                                        index: pi,
                                        has_type,
                                        param_start: p.start_byte(),
                                        param_end: p.end_byte(),
                                    },
                                });
                            }
                            pi += 1;
                        });
                    }
                }
            }
            "instanceof_expression" => {
                if let (Some(nn), Some(t)) = (field(n, "name"), field(n, "right")) {
                    if let Some(Some((_, mb_end))) = method_body_stack.last() {
                        idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                            name_start: nn.start_byte(),
                            name_end: nn.end_byte(),
                            vis_start: nn.end_byte(),
                            vis_end: *mb_end,
                            owner_body,
                            is_pattern: true,
                            kind: LocalKind::Pattern { type_start: t.start_byte(), type_end: t.end_byte() },
                        });
                    }
                }
            }
            "type_pattern" => {
                if let (Some(t), Some(nn)) = (first_named(n), syntax::last_named(n)) {
                    if nn.kind() == "identifier" {
                        if let Some(Some((_, mb_end))) = method_body_stack.last() {
                            idx.locals_by_name.entry(text(nn, src).to_string()).or_default().push(LocalDecl {
                                name_start: nn.start_byte(),
                                name_end: nn.end_byte(),
                                vis_start: nn.end_byte(),
                                vis_end: *mb_end,
                                owner_body,
                                is_pattern: true,
                                kind: LocalKind::Pattern { type_start: t.start_byte(), type_end: t.end_byte() },
                            });
                        }
                    }
                }
            }
            _ => {}
        }

        // Recurse into named children using stack-based TreeCursor (O(1) per node, ZERO Node::parent()!)
        let mut c = n.walk();
        if c.goto_first_child() {
            loop {
                let ch = c.node();
                if ch.is_named() {
                    Self::walk(ch, kind, src, package, type_stack, body_stack, block_stack, method_body_stack, idx);
                }
                if !c.goto_next_sibling() {
                    break;
                }
            }
        }

        if pushed_mbody {
            method_body_stack.pop();
        }
        if pushed_block {
            block_stack.pop();
        }
        if pushed_body {
            body_stack.pop();
        }
        if pushed_type {
            type_stack.pop();
        }
    }

    #[inline]
    pub fn in_anonymous(&self, pos: usize) -> bool {
        self.anon_bodies.iter().any(|&(s, e)| s <= pos && pos <= e)
    }

    #[inline]
    pub fn innermost_body(&self, pos: usize) -> (usize, usize) {
        let mut best = (0, usize::MAX);
        for &(s, e) in &self.body_ranges {
            if s <= pos && pos <= e && (e - s) < (best.1 - best.0) {
                best = (s, e);
            }
        }
        best
    }

    #[inline]
    pub fn innermost_type_id(&self, pos: usize) -> usize {
        let mut best_id = 0usize;
        let mut best_len = usize::MAX;
        for ts in &self.type_scopes {
            if ts.start <= pos && pos <= ts.end && (ts.end - ts.start) < best_len {
                best_id = ts.node_id;
                best_len = ts.end - ts.start;
            }
        }
        best_id
    }

    #[inline]
    pub fn type_var_in_scope(&self, pos: usize, name: &str) -> bool {
        if self.type_param_scopes.is_empty() {
            return false;
        }
        self.type_param_scopes
            .iter()
            .any(|tp| tp.start <= pos && pos <= tp.end && tp.names.iter().any(|v| v == name))
    }

    #[inline]
    pub fn local_type_at(&self, pos: usize, name: &str) -> Option<&str> {
        if !self.has_local_types {
            return None;
        }
        let body = self.innermost_body(pos);
        // Find a local type named `name` declared before `pos` inside the same body
        self.type_scopes
            .iter()
            .rev()
            .find(|ts| ts.is_local && ts.simple == name && ts.start <= pos && ts.start >= body.0 && ts.end <= body.1)
            .map(|ts| ts.bin.as_str())
    }
}

/// Per-Unit memoization cache, automatically invalidated when `World::epoch` advances.
pub struct UnitCache {
    pub epoch: u64,
    pub expr_ty: FxHashMap<usize, ExprTy>,
    pub type_ty: FxHashMap<usize, Ty>,
    pub ident_sym: FxHashMap<usize, Option<Sym>>,
    pub local_ty: FxHashMap<(usize, usize), Ty>,
    pub lambda_param: FxHashMap<(usize, usize), Ty>,
    pub simple_type: FxHashMap<(usize, String), Result<Ty, bool>>,
    pub enclosing: FxHashMap<usize, Rc<Vec<String>>>,
}

impl Default for UnitCache {
    fn default() -> Self {
        UnitCache {
            epoch: u64::MAX,
            expr_ty: fx_map(),
            type_ty: fx_map(),
            ident_sym: fx_map(),
            local_ty: fx_map(),
            lambda_param: fx_map(),
            simple_type: fx_map(),
            enclosing: fx_map(),
        }
    }
}

impl UnitCache {
    #[inline]
    pub fn ensure_epoch(&mut self, epoch: u64) {
        if self.epoch != epoch {
            self.epoch = epoch;
            self.expr_ty.clear();
            self.type_ty.clear();
            self.ident_sym.clear();
            self.local_ty.clear();
            self.lambda_param.clear();
            self.simple_type.clear();
            self.enclosing.clear();
        }
    }
}

/// A parsed file: an open document or a file read from disk.
pub struct Unit {
    pub path: PathBuf,
    pub uri: String,
    pub text: String,
    pub tree: Tree,
    pub ctx: FileCtx,
    /// O(1) lookup of single-type imports by simple name -> dotted name as written.
    pub single_by_simple: FxHashMap<String, String>,
    pub lines: Lines,
    pub version: i64,
    /// Lazily-built O(1) scope index (eliminates all `Node::parent()` walks!).
    pub scopes: std::cell::OnceCell<UnitScopeIndex>,
    pub cache: RefCell<UnitCache>,
}

impl Unit {
    pub fn new(path: PathBuf, uri: String, text: String, version: i64) -> Unit {
        let tree = syntax::parse(&text);
        let ctx = syntax::file_ctx(tree.root_node(), &text);
        let mut single_by_simple = fx_map_cap(ctx.single.len());
        for s in &ctx.single {
            let simple = s.rsplit('.').next().unwrap_or(s);
            single_by_simple.entry(simple.to_string()).or_insert_with(|| s.clone());
        }
        let lines = Lines::new(&text);
        Unit {
            path,
            uri,
            text,
            tree,
            ctx,
            single_by_simple,
            lines,
            version,
            scopes: std::cell::OnceCell::new(),
            cache: RefCell::new(UnitCache::default()),
        }
    }
    #[inline]
    pub fn scopes(&self) -> &UnitScopeIndex {
        self.scopes.get_or_init(|| UnitScopeIndex::build(self.tree.root_node(), &self.text, &self.ctx.package))
    }
    #[inline]
    pub fn root(&self) -> Node<'_> {
        self.tree.root_node()
    }
    #[inline]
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
    Field { owner: String, field: Rc<Field>, env: Rc<Env> },
    Method { owner: String, method: Rc<Method>, env: Rc<Env>, all: Rc<Vec<MethodEntry>> },
    Type(String),
    Pkg(String),
}

pub struct World {
    pub index: Index,
    pub ready: bool,
    pub docs: FxHashMap<String, Rc<Unit>>,
    /// Monotonic version counter incremented when models/index change; invalidates per-Unit caches.
    pub epoch: Cell<u64>,
    models: RefCell<FxHashMap<String, Option<Rc<ClassModel>>>>,
    /// Outer class binary name -> synthetic/local model keys (Lombok builders, local classes) for O(1) invalidation.
    extra_models: RefCell<FxHashMap<String, Vec<String>>>,
    /// Cached hierarchies for both raw AND parameterized class types!
    hierarchies: RefCell<FxHashMap<Ty, Rc<Hierarchy>>>,
    /// Cached targeted method lookups: `(Ty, method_name, statics_only)` -> `Rc<Vec<MethodEntry>>`.
    method_lookup_cache: RefCell<FxHashMap<(Ty, String, bool), Rc<Vec<MethodEntry>>>>,
    /// Cached targeted field lookups: `(Ty, field_name)` -> `Option<FieldEntry>`.
    field_lookup_cache: RefCell<FxHashMap<(Ty, String), Option<FieldEntry>>>,
    /// Cached all-methods list per type (for instant member completion).
    all_methods_cache: RefCell<FxHashMap<Ty, Rc<Vec<MethodEntry>>>>,
    /// Cached all-fields list per type (for instant member completion).
    all_fields_cache: RefCell<FxHashMap<Ty, Rc<Vec<FieldEntry>>>>,
    /// Cached SAM lookups for functional interface types.
    sam_cache: RefCell<FxHashMap<Ty, Option<(Rc<Method>, Rc<Env>)>>>,
    /// Cached raw ancestor sets for O(1) `is_subclass(sub, sup)`.
    ancestors: RefCell<FxHashMap<String, Rc<FxHashSet<String>>>>,
    /// Cross-file caches for `Checker::opaque` and `Checker::sure`.
    pub opaque_cache: RefCell<FxHashMap<String, bool>>,
    pub sure_cache: RefCell<FxHashMap<String, bool>>,
    /// Shared empty Env and empty MethodEntry list to avoid allocations.
    pub empty_env: Rc<Env>,
    empty_methods: Rc<Vec<MethodEntry>>,
    building: RefCell<FxHashSet<String>>,
    disk_units: RefCell<FxHashMap<u32, Rc<Unit>>>,
    disk_order: RefCell<VecDeque<u32>>,
    /// Content hash of each source file when its ClassModel was built (avoids false invalidation on didOpen!).
    file_model_hashes: RefCell<FxHashMap<u32, u64>>,
    /// Cached parsed units for external sources (JDK src.zip, -sources.jar).
    pub external_units: RefCell<FxHashMap<PathBuf, Rc<Unit>>>,
    /// Cached src.zip entry lookup: `java/util/UUID.java` -> `(full_zip_entry_name, zip::Entry)`.
    pub src_zip_index: RefCell<Option<FxHashMap<String, (String, crate::zip::Entry)>>>,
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
            docs: fx_map(),
            epoch: Cell::new(1),
            models: RefCell::new(fx_map_cap(1024)),
            extra_models: RefCell::new(fx_map()),
            hierarchies: RefCell::new(fx_map_cap(1024)),
            method_lookup_cache: RefCell::new(fx_map_cap(2048)),
            field_lookup_cache: RefCell::new(fx_map_cap(1024)),
            all_methods_cache: RefCell::new(fx_map_cap(256)),
            all_fields_cache: RefCell::new(fx_map_cap(256)),
            sam_cache: RefCell::new(fx_map_cap(256)),
            ancestors: RefCell::new(fx_map_cap(512)),
            opaque_cache: RefCell::new(fx_map_cap(512)),
            sure_cache: RefCell::new(fx_map_cap(512)),
            empty_env: Rc::new(fx_map()),
            empty_methods: Rc::new(Vec::new()),
            building: RefCell::new(fx_set()),
            disk_units: RefCell::new(fx_map_cap(256)),
            disk_order: RefCell::new(VecDeque::with_capacity(256)),
            file_model_hashes: RefCell::new(fx_map_cap(256)),
            external_units: RefCell::new(fx_map_cap(16)),
            src_zip_index: RefCell::new(None),
            src_cache,
            src_zip: None,
            lombok_config: false,
        }
    }

    #[inline]
    pub fn bump_epoch(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    fn clear_derived_caches(&self) {
        self.hierarchies.borrow_mut().clear();
        self.method_lookup_cache.borrow_mut().clear();
        self.field_lookup_cache.borrow_mut().clear();
        self.all_methods_cache.borrow_mut().clear();
        self.all_fields_cache.borrow_mut().clear();
        self.sam_cache.borrow_mut().clear();
        self.ancestors.borrow_mut().clear();
        self.opaque_cache.borrow_mut().clear();
        self.sure_cache.borrow_mut().clear();
    }

    /// Whether a class binary name comes from immutable JDK/JAR libraries (never invalidated by source edits).
    #[inline]
    fn is_lib_class(&self, bin: &str) -> bool {
        matches!(self.index.classes.get(bin), Some(Loc::CtSym(_) | Loc::Jar(..)))
    }

    /// Whether every class referenced in `ty` is an immutable JDK/JAR library class.
    fn is_lib_ty(&self, ty: &Ty) -> bool {
        match ty {
            Ty::Prim(_) | Ty::Null => true,
            Ty::Class(n, args) => self.is_lib_class(n) && args.iter().all(|a| self.is_lib_ty(a)),
            Ty::Array(e) => self.is_lib_ty(e),
            Ty::Wild(Some((_, b))) => self.is_lib_ty(b),
            Ty::Wild(None) => true,
            _ => false,
        }
    }

    /// Invalidates only project-source derived caches, keeping all JDK/JAR caches 100% hot!
    fn clear_source_derived_caches(&self) {
        self.hierarchies.borrow_mut().retain(|ty, _| self.is_lib_ty(ty));
        self.method_lookup_cache.borrow_mut().retain(|(ty, _, _), _| self.is_lib_ty(ty));
        self.field_lookup_cache.borrow_mut().retain(|(ty, _), _| self.is_lib_ty(ty));
        self.all_methods_cache.borrow_mut().retain(|ty, _| self.is_lib_ty(ty));
        self.all_fields_cache.borrow_mut().retain(|ty, _| self.is_lib_ty(ty));
        self.sam_cache.borrow_mut().retain(|ty, _| self.is_lib_ty(ty));
        self.ancestors.borrow_mut().retain(|bin, _| self.is_lib_class(bin));
        self.opaque_cache.borrow_mut().retain(|bin, _| self.is_lib_class(bin));
        self.sure_cache.borrow_mut().retain(|bin, _| self.is_lib_class(bin));
    }

    /// Forget what was derived from a source file. O(classes in file) instead of scanning all models.
    pub fn invalidate_file(&self, path: &std::path::Path) {
        let Some(id) = self.index.file_id(path) else { return };
        let had_disk = self.disk_units.borrow_mut().remove(&id).is_some();
        self.file_model_hashes.borrow_mut().remove(&id);
        let mut had_model = false;
        let mut m = self.models.borrow_mut();
        let mut extras = self.extra_models.borrow_mut();
        for c in &self.index.file_classes[id as usize] {
            if m.remove(c).is_some() {
                had_model = true;
            }
            if let Some(sub_keys) = extras.remove(c) {
                for k in sub_keys {
                    if m.remove(&k).is_some() {
                        had_model = true;
                    }
                }
            }
        }
        drop(extras);
        drop(m);
        if had_model {
            self.clear_source_derived_caches();
            self.bump_epoch();
        } else if had_disk {
            self.bump_epoch();
        }
    }

    pub fn clear_models(&self) {
        self.models.borrow_mut().clear();
        self.extra_models.borrow_mut().clear();
        self.file_model_hashes.borrow_mut().clear();
        self.clear_derived_caches();
        self.disk_units.borrow_mut().clear();
        self.disk_order.borrow_mut().clear();
        self.bump_epoch();
    }

    /// Stores an already-parsed unit into `disk_units` (used on clean `didClose` so we keep it warm).
    pub fn cache_disk_unit(&self, id: u32, unit: Rc<Unit>) {
        let mut cache = self.disk_units.borrow_mut();
        if cache.contains_key(&id) {
            cache.insert(id, unit);
            return;
        }
        let mut order = self.disk_order.borrow_mut();
        if cache.len() >= 256 {
            if let Some(old) = order.pop_front() {
                cache.remove(&old);
            }
        }
        order.push_back(id);
        cache.insert(id, unit);
    }

    /// Returns the cached disk unit without reading from disk.
    pub fn cached_disk_unit(&self, id: u32) -> Option<Rc<Unit>> {
        self.disk_units.borrow().get(&id).cloned()
    }

    /// Whether a cached model for `id` was built from text matching `text_hash`.
    pub fn file_model_matches_hash(&self, id: u32, text_hash: u64) -> bool {
        self.file_model_hashes.borrow().get(&id).copied() == Some(text_hash)
    }

    /// Whether any class declared by `path` currently has a cached model.
    pub fn has_model_for_file(&self, path: &std::path::Path) -> bool {
        let Some(id) = self.index.file_id(path) else { return false };
        let m = self.models.borrow();
        self.index.file_classes[id as usize].iter().any(|c| m.contains_key(c))
    }

    /// The unit of a source file: the open document, else the file on disk.
    pub fn unit_of_file(&self, id: u32) -> Option<Rc<Unit>> {
        let path = self.index.files.get(id as usize)?;
        if !self.docs.is_empty() {
            if let Some(u) = self.docs.get(&crate::text::key(path)) {
                return Some(u.clone());
            }
        }
        if let Some(u) = self.disk_units.borrow().get(&id) {
            return Some(u.clone());
        }
        let text = std::fs::read_to_string(path).ok()?;
        let u = Rc::new(Unit::new(path.clone(), crate::text::path_to_uri(path), text, 0));
        self.cache_disk_unit(id, u.clone());
        Some(u)
    }

    /// Returns a cached parsed Unit for an external source file (JDK / -sources.jar).
    pub fn external_unit(&self, path: &PathBuf) -> Option<Rc<Unit>> {
        if let Some(u) = self.external_units.borrow().get(path) {
            return Some(u.clone());
        }
        let text = std::fs::read_to_string(path).ok()?;
        let u = Rc::new(Unit::new(path.clone(), crate::text::path_to_uri(path), text, 0));
        let mut cache = self.external_units.borrow_mut();
        if cache.len() >= 24 {
            cache.clear();
        }
        cache.insert(path.clone(), u.clone());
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
        if let Some(m) = self.models.borrow().get(bin) {
            if m.is_some() {
                return m.clone();
            }
        }
        if bin.contains('#') {
            if let Some(top) = bin.split('$').next() {
                self.extra_models.borrow_mut().entry(top.to_string()).or_default().push(bin.to_string());
            }
        }
        let mut cache = self.models.borrow_mut();
        if cache.len() > 16_000 {
            cache.clear();
            self.extra_models.borrow_mut().clear();
            self.clear_derived_caches();
        }
        cache.insert(bin.to_string(), built.clone());
        built
    }

    fn build_model(&self, bin: &str) -> Option<ClassModel> {
        match self.index.classes.get(bin).copied() {
            Some(Loc::Source(id)) => {
                let unit = self.unit_of_file(id)?;
                self.file_model_hashes.borrow_mut().insert(id, crate::text::hash_u64_norm(&unit.text));
                let node = find_type_decl(&unit, bin)?;
                Some(self.source_model(&unit, node, bin))
            }
            Some(loc) => {
                let bytes = self.index.class_bytes(loc)?;
                Some(model::from_class(classfile::parse(&bytes)?))
            }
            None if bin.contains('#') => {
                let top = bin.split('$').next()?;
                let Some(Loc::Source(id)) = self.index.classes.get(top).copied() else { return None };
                let unit = self.unit_of_file(id)?;
                let off: usize = bin.rsplit('#').next()?.parse().ok()?;
                let leaf = unit.root().descendant_for_byte_range(off, off)?;
                let node = syntax::ancestor(leaf, syntax::is_type_decl).filter(|d| d.start_byte() == off)?;
                Some(self.source_model(&unit, node, bin))
            }
            None => {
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
        for_each_named(decl, |c| match c.kind() {
            "superclass" => sup = first_named(c).map(|t| self.ty_of_type(u, t)),
            "super_interfaces" | "extends_interfaces" => {
                for_each_named(c, |tl| {
                    for_each_named(tl, |t| {
                        ifaces.push(self.ty_of_type(u, t));
                    });
                });
            }
            _ => {}
        });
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
            fields_by_name: fx_map(),
            methods_by_name: fx_map(),
        };
        let iface = matches!(kind, Kind::Interface | Kind::Annotation);
        let mut has_ctor = false;
        if kind == Kind::Record {
            let mut comps = Vec::new();
            if let Some(ps) = field(decl, "parameters") {
                for_each_named(ps, |p| {
                    if let (Some(t), Some(n)) = (field(p, "type"), field(p, "name")) {
                        comps.push((u.t(n).to_string(), self.ty_of_type(u, t), n));
                    }
                });
            }
            for (name, ty, n) in &comps {
                m.fields.push(Rc::new(Field { name: name.clone(), ty: ty.clone(), access: ACC_PRIVATE | ACC_FINAL, enum_constant: false, decl: decl_of(*n), lombok: None }));
                m.methods.push(Rc::new(Method {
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
                }));
            }
            m.methods.push(Rc::new(Method {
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
            }));
        }
        let Some(body) = field(decl, "body") else {
            m.build_indices();
            return m;
        };
        let mut members: Vec<Node> = Vec::new();
        for_each_named(body, |c| {
            if c.kind() == "enum_body_declarations" {
                for_each_named(c, |x| members.push(x));
            } else {
                members.push(c);
            }
        });
        for c in members {
            match c.kind() {
                "enum_constant" => {
                    if let Some(n) = field(c, "name") {
                        m.fields.push(Rc::new(Field {
                            name: u.t(n).to_string(),
                            ty: this_ty.clone(),
                            access: ACC_PUBLIC | ACC_STATIC | ACC_FINAL,
                            enum_constant: true,
                            decl: decl_of(n),
                            lombok: None,
                        }));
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
                    for_each_named(c, |d| {
                        if d.kind() == "variable_declarator" {
                            if let Some(n) = field(d, "name") {
                                let ty = with_dims(base.clone(), field(d, "dimensions").map_or(0, |x| u.t(x).matches('[').count()));
                                m.fields.push(Rc::new(Field { name: u.t(n).to_string(), ty, access: acc, enum_constant: false, decl: decl_of(n), lombok: None }));
                            }
                        }
                    });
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
                    m.methods.push(Rc::new(Method { name: u.t(n).to_string(), tparams, params, param_names: names, ret, access: acc, varargs, decl: decl_of(n), lombok: None, throws: self.throws_of(u, c) }));
                }
                "constructor_declaration" | "compact_constructor_declaration" => {
                    has_ctor = true;
                    if c.kind() == "compact_constructor_declaration" {
                        continue;
                    }
                    let fm = syntax::modifiers(c, &u.text);
                    let (params, names, varargs) = self.params(u, field(c, "parameters"));
                    m.methods.push(Rc::new(Method {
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
                    }));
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
            m.methods.push(Rc::new(synthetic("values", vec![], vec![], arr, ACC_PUBLIC | ACC_STATIC, None)));
            m.methods.push(Rc::new(synthetic("valueOf", vec![Ty::string()], vec!["name".into()], this_ty.clone(), ACC_PUBLIC | ACC_STATIC, None)));
        }
        if Self::uses_lombok(&u.ctx) || mods.annotations.iter().any(|(n, _)| n.starts_with("lombok.")) {
            self.lombok(u, decl, &mods, &mut m, &this_ty, &mut has_ctor);
        }
        if !has_ctor && matches!(kind, Kind::Class | Kind::Enum) && !m.methods.iter().any(|x| x.is_ctor()) {
            m.methods.push(Rc::new(synthetic("<init>", vec![], vec![], Ty::Prim("void"), ACC_PUBLIC, None)));
        }
        m.build_indices();
        m
    }

    /// Members Lombok generates, from the annotations on the class and its fields.
    fn lombok(&self, u: &Unit, decl: Node, mods: &syntax::Mods, m: &mut ClassModel, this_ty: &Ty, has_ctor: &mut bool) {
        let class_has = |n: &str| mods.annotation(n).is_some();
        let data = class_has("Data");
        let value = class_has("Value");
        let mut fields_info: Vec<(Rc<Field>, syntax::Mods, bool)> = Vec::new();
        if let Some(body) = field(decl, "body") {
            for_each_named(body, |c| {
                if c.kind() == "field_declaration" {
                    for_each_named(c, |d| {
                        if d.kind() == "variable_declarator" {
                            if let Some(n) = field(d, "name") {
                                if let Some(f) = m.fields.iter().find(|f| f.name == u.t(n)) {
                                    fields_info.push((f.clone(), syntax::modifiers(c, &u.text), field(d, "value").is_some()));
                                }
                            }
                        }
                    });
                }
            });
        }
        let inst: Vec<&(Rc<Field>, syntax::Mods, bool)> = fields_info.iter().filter(|(f, _, _)| !acc_has(f.access, ACC_STATIC) && !f.name.starts_with('$')).collect();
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
                    m.methods.push(Rc::new(synthetic(&name, vec![], vec![], f.ty.clone(), ACC_PUBLIC, f.decl.clone()).lombok("Getter")));
                }
            }
            let s = fm.annotation("Setter");
            if (class_setter || s.is_some()) && !final_ && !none_level(s) {
                let base = if f.ty == Ty::Prim("boolean") && f.name.starts_with("is") && f.name[2..].starts_with(|c: char| c.is_uppercase()) { capitalize(&f.name[2..]) } else { cap.clone() };
                let name = format!("set{base}");
                if !m.methods.iter().any(|x| x.name == name && x.params.len() == 1) {
                    m.methods.push(Rc::new(synthetic(&name, vec![f.ty.clone()], vec![f.name.clone()], Ty::Prim("void"), ACC_PUBLIC, f.decl.clone()).lombok("Setter")));
                }
            }
            if class_has("With") || fm.annotation("With").is_some() {
                m.methods.push(Rc::new(synthetic(&format!("with{cap}"), vec![f.ty.clone()], vec![f.name.clone()], this_ty.clone(), ACC_PUBLIC, f.decl.clone()).lombok("With")));
            }
        }
        let ctor = |fs: Vec<&Field>, tag: &'static str| {
            Rc::new(synthetic("<init>", fs.iter().map(|f| f.ty.clone()).collect(), fs.iter().map(|f| f.name.clone()).collect(), Ty::Prim("void"), ACC_PUBLIC, m.decl.clone()).lombok(tag))
        };
        let mut ctors = Vec::new();
        if class_has("NoArgsConstructor") {
            ctors.push(ctor(vec![], "NoArgsConstructor"));
        }
        if class_has("AllArgsConstructor") || (value && !class_has("NoArgsConstructor")) || (class_has("Builder") && !class_has("NoArgsConstructor") && !*has_ctor) {
            ctors.push(ctor(inst.iter().map(|(f, _, _)| f.as_ref()).collect(), "AllArgsConstructor"));
        }
        if class_has("RequiredArgsConstructor") || (data && !class_has("AllArgsConstructor") && !class_has("NoArgsConstructor") && !*has_ctor) {
            let req: Vec<&Field> = inst.iter().filter(|(f, fm, init)| (acc_has(f.access, ACC_FINAL) && !init) || fm.annotation("NonNull").is_some()).map(|(f, _, _)| f.as_ref()).collect();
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
                m.fields.push(Rc::new(Field { name: "log".into(), ty: Ty::class(t), access: ACC_PRIVATE | ACC_STATIC | ACC_FINAL, enum_constant: false, decl: m.decl.clone(), lombok: Some("Slf4j") }));
                break;
            }
        }
        if class_has("Builder") || class_has("SuperBuilder") {
            let simple = model::simple_name(&m.name).to_string();
            let bname = format!("{}${simple}Builder", m.name);
            let bty = Ty::class(&bname);
            m.methods.push(Rc::new(synthetic("builder", vec![], vec![], bty.clone(), ACC_PUBLIC | ACC_STATIC, m.decl.clone()).lombok("Builder")));
            if class_has("Builder") && mods.annotation("Builder").map_or(false, |a| a.contains("toBuilder") && a.contains("true")) {
                m.methods.push(Rc::new(synthetic("toBuilder", vec![], vec![], bty.clone(), ACC_PUBLIC, m.decl.clone()).lombok("Builder")));
            }
            let mut b = ClassModel {
                name: bname.clone(),
                kind: Kind::Class,
                access: ACC_PUBLIC | ACC_STATIC,
                tparams: vec![],
                sup: Some(Ty::object()),
                ifaces: vec![],
                fields: vec![],
                methods: Vec::with_capacity(inst.len() + 1),
                nested: vec![],
                decl: m.decl.clone(),
                is_static: true,
                fields_by_name: fx_map(),
                methods_by_name: fx_map(),
            };
            for (f, _, _) in &inst {
                b.methods.push(Rc::new(synthetic(&f.name, vec![f.ty.clone()], vec![f.name.clone()], bty.clone(), ACC_PUBLIC, f.decl.clone()).lombok("Builder")));
            }
            b.methods.push(Rc::new(synthetic("build", vec![], vec![], this_ty.clone(), ACC_PUBLIC, m.decl.clone()).lombok("Builder")));
            b.build_indices();
            m.nested.push(bname.clone());
            self.extra_models.borrow_mut().entry(m.name.clone()).or_default().push(bname.clone());
            self.models.borrow_mut().insert(bname, Some(Rc::new(b)));
        }
    }

    /// The types in a declaration's `throws` clause.
    fn throws_of(&self, u: &Unit, decl: Node) -> Vec<Ty> {
        let mut out = Vec::new();
        for_each_named(decl, |c| {
            if c.kind() == "throws" {
                for_each_named(c, |t| out.push(self.ty_of_type(u, t)));
            }
        });
        out
    }

    fn type_params(&self, u: &Unit, tp: Option<Node>) -> Vec<(String, Ty)> {
        let Some(tp) = tp else { return vec![] };
        let mut out = Vec::new();
        for_each_named(tp, |p| {
            if p.kind() == "type_parameter" {
                let mut name = None;
                let mut bound = None;
                for_each_named(p, |k| match k.kind() {
                    "type_identifier" | "identifier" if name.is_none() => name = Some(u.t(k).to_string()),
                    "type_bound" if bound.is_none() => bound = first_named(k).map(|t| self.ty_of_type(u, t)),
                    _ => {}
                });
                if let Some(n) = name {
                    out.push((n, bound.unwrap_or_else(Ty::object)));
                }
            }
        });
        out
    }

    fn params(&self, u: &Unit, ps: Option<Node>) -> (Vec<Ty>, Vec<String>, bool) {
        let mut tys = Vec::new();
        let mut names = Vec::new();
        let mut varargs = false;
        let Some(ps) = ps else { return (tys, names, varargs) };
        for_each_named(ps, |p| match p.kind() {
            "formal_parameter" => {
                let t = field(p, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                let t = with_dims(t, field(p, "dimensions").map_or(0, |x| u.t(x).matches('[').count()));
                tys.push(t);
                names.push(field(p, "name").map(|n| u.t(n).to_string()).unwrap_or_default());
            }
            "spread_parameter" => {
                let mut t = Ty::Unknown;
                let mut nm = String::new();
                for_each_named(p, |k| {
                    if !t.is_known() && is_type_kind(k.kind()) {
                        t = self.ty_of_type(u, k);
                    } else if k.kind() == "variable_declarator" {
                        if let Some(n) = field(k, "name") {
                            nm = u.t(n).to_string();
                        }
                    }
                });
                tys.push(Ty::Array(Box::new(t)));
                names.push(nm);
                varargs = true;
            }
            _ => {}
        });
        (tys, names, varargs)
    }

    // ------------------------------------------------------------------ type names

    /// Binary names of the classes around a node, innermost first. O(1) via `UnitScopeIndex` (ZERO `Node::parent()`!).
    pub fn enclosing_classes(&self, u: &Unit, n: Node) -> Rc<Vec<String>> {
        let pos = n.start_byte();
        let scopes = u.scopes();
        let cache_key = scopes.innermost_type_id(pos);
        let epoch = self.epoch.get();
        {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.enclosing.get(&cache_key) {
                return hit.clone();
            }
        }
        let mut matching: Vec<&TypeScope> = scopes.type_scopes.iter().filter(|ts| ts.start <= pos && pos <= ts.end).collect();
        // Innermost first (smallest span first)
        matching.sort_unstable_by_key(|ts| ts.end - ts.start);
        let out: Vec<String> = matching.into_iter().map(|ts| ts.bin.clone()).collect();
        let rc = Rc::new(out);
        let mut cache = u.cache.borrow_mut();
        cache.ensure_epoch(epoch);
        cache.enclosing.insert(cache_key, rc.clone());
        rc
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

    /// Resolves a simple type name used at `n`. O(1) via `UnitScopeIndex` + `UnitCache::simple_type` (ZERO `Node::parent()`!).
    pub fn resolve_simple(&self, u: &Unit, n: Node, name: &str) -> Result<Ty, bool> {
        let pos = n.start_byte();
        let scopes = u.scopes();
        if scopes.type_var_in_scope(pos, name) {
            return Ok(Ty::Var(name.to_string()));
        }
        if let Some(l) = scopes.local_type_at(pos, name) {
            return Ok(Ty::class(l));
        }
        let td_id = scopes.innermost_type_id(pos);
        let epoch = self.epoch.get();
        {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.simple_type.get(&(td_id, name.to_string())) {
                return hit.clone();
            }
        }
        let res = self.compute_resolve_simple(u, n, name);
        let mut cache = u.cache.borrow_mut();
        cache.ensure_epoch(epoch);
        cache.simple_type.insert((td_id, name.to_string()), res.clone());
        res
    }

    fn compute_resolve_simple(&self, u: &Unit, n: Node, name: &str) -> Result<Ty, bool> {
        let encl = self.enclosing_classes(u, n);
        for e in encl.iter() {
            if model::simple_name(e) == name {
                return Ok(Ty::class(e));
            }
            if let Some(m) = self.member_type(e, name, 0) {
                return Ok(Ty::class(&m));
            }
        }
        if let Some(s) = u.single_by_simple.get(name) {
            return match self.index.lookup_dotted(s) {
                Some(b) => Ok(Ty::class(&b)),
                None => Ok(Ty::class(s)),
            };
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
            if !self.index.packages.contains(p) {
                if let Some(c) = self.index.lookup_dotted(p) {
                    if let Some(m) = self.member_type(&c, name, 0) {
                        return Ok(Ty::class(&m));
                    }
                } else {
                    maybe = true;
                }
            }
        }
        let lang = format!("java.lang.{name}");
        if self.index.has(&lang) {
            return Ok(Ty::class(&lang));
        }
        Err(maybe)
    }

    /// A type written in source (memoized per AST node in `u.cache`).
    pub fn ty_of_type(&self, u: &Unit, n: Node) -> Ty {
        let id = n.id();
        let epoch = self.epoch.get();
        {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.type_ty.get(&id) {
                return hit.clone();
            }
        }
        let ty = self.compute_ty_of_type(u, n);
        let mut cache = u.cache.borrow_mut();
        cache.ensure_epoch(epoch);
        cache.type_ty.insert(id, ty.clone());
        ty
    }

    fn compute_ty_of_type(&self, u: &Unit, n: Node) -> Ty {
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
                let mut dotted = String::new();
                for_each_named(n, |k| {
                    if matches!(k.kind(), "type_identifier" | "identifier" | "scoped_type_identifier" | "scoped_identifier") {
                        if !dotted.is_empty() {
                            dotted.push('.');
                        }
                        dotted.push_str(&syntax::compact(u.t(k)));
                    }
                });
                self.resolve_dotted(u, n, &dotted)
            }
            "generic_type" => {
                let mut base = Ty::Unknown;
                let mut args = Vec::new();
                let mut first = true;
                for_each_named(n, |k| {
                    if first {
                        first = false;
                        base = self.ty_of_type(u, k);
                    } else if k.kind() == "type_arguments" {
                        for_each_named(k, |a| args.push(self.ty_of_type(u, a)));
                    }
                });
                match base {
                    Ty::Class(name, _) => Ty::Class(name, args),
                    other => other,
                }
            }
            "array_type" => {
                let e = field(n, "element").map_or(Ty::Unknown, |e| self.ty_of_type(u, e));
                with_dims(e, field(n, "dimensions").map_or(1, |d| u.t(d).matches('[').count()))
            }
            "annotated_type" => {
                let mut last = None;
                for_each_named(n, |k| {
                    if is_type_kind(k.kind()) {
                        last = Some(k);
                    }
                });
                last.map_or(Ty::Unknown, |t| self.ty_of_type(u, t))
            }
            "wildcard" => {
                let ext = !has_child_kind(n, "super");
                match find_named(n, |k| is_type_kind(k.kind())) {
                    Some(t) => Ty::Wild(Some((ext, Box::new(self.ty_of_type(u, t))))),
                    None => Ty::Wild(None),
                }
            }
            "catch_type" => first_named(n).map_or(Ty::Unknown, |t| self.ty_of_type(u, t)),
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

    fn env_of(&self, m: &ClassModel, args: &[Ty]) -> Rc<Env> {
        if m.tparams.is_empty() {
            return self.empty_env.clone();
        }
        let mut env = fx_map_cap(m.tparams.len());
        let mut own: Option<Env> = None;
        for (i, (v, bound)) in m.tparams.iter().enumerate() {
            let t = match args.get(i) {
                Some(Ty::Wild(None)) | None => {
                    if bound.contains_var() {
                        let own_ref = own.get_or_insert_with(|| m.tparams.iter().map(|(tv, _)| (tv.clone(), Ty::Wild(None))).collect());
                        bound.subst(own_ref)
                    } else {
                        bound.clone()
                    }
                }
                Some(Ty::Wild(Some((false, b)))) => (**b).clone(),
                Some(a) => a.clone(),
            };
            env.insert(v.clone(), t);
        }
        Rc::new(env)
    }

    /// Cached hierarchy for ANY type (both raw AND parameterized like `List<Order5>`, `FluentQuery<Order5>`!).
    pub fn hierarchy_rc(&self, ty: &Ty) -> Rc<Hierarchy> {
        let start = match ty {
            Ty::Class(..) => {
                if let Some(hit) = self.hierarchies.borrow().get(ty) {
                    return hit.clone();
                }
                ty.clone()
            }
            Ty::Array(_) | Ty::Var(_) => return self.hierarchy_rc(&Ty::object()),
            Ty::Prim(_) => return Rc::new(Vec::new()),
            Ty::Wild(..) => {
                let u = ty.upper();
                return self.hierarchy_rc(&u);
            }
            _ => return Rc::new(Vec::new()),
        };
        let h = Rc::new(self.compute_hierarchy(start.clone()));
        let mut cache = self.hierarchies.borrow_mut();
        if cache.len() > 16_000 {
            cache.clear();
        }
        cache.insert(start, h.clone());
        h
    }

    fn compute_hierarchy(&self, start: Ty) -> Hierarchy {
        let mut out = Vec::with_capacity(8);
        let mut seen = fx_set_cap(16);
        let mut queue = VecDeque::with_capacity(8);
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
                queue.push_back(if env.is_empty() { s.clone() } else { s.subst(&env) });
            }
            out.push((m, env));
            if out.len() > 64 {
                break;
            }
        }
        if interface_seen && !seen.contains(OBJECT) {
            if let Some(o) = self.model(OBJECT) {
                out.push((o, self.empty_env.clone()));
            }
        }
        out
    }

    /// Cached ancestor name set for O(1) `is_subclass` checks (zero generic substitution!).
    fn ancestors_of(&self, bin: &str) -> Rc<FxHashSet<String>> {
        if let Some(hit) = self.ancestors.borrow().get(bin) {
            return hit.clone();
        }
        let mut seen = fx_set_cap(16);
        let mut queue = VecDeque::with_capacity(8);
        queue.push_back(bin.to_string());
        let mut interface_seen = false;
        let mut count = 0usize;
        while let Some(name) = queue.pop_front() {
            if !seen.insert(name.clone()) {
                continue;
            }
            let Some(m) = self.model(&name) else { continue };
            if m.kind == Kind::Interface || m.kind == Kind::Annotation {
                interface_seen = true;
            }
            for s in m.sup.iter().chain(&m.ifaces) {
                if let Some(sn) = s.class_name() {
                    if !seen.contains(sn) {
                        queue.push_back(sn.to_string());
                    }
                }
            }
            count += 1;
            if count > 64 {
                break;
            }
        }
        if interface_seen {
            seen.insert(OBJECT.to_string());
        }
        let rc = Rc::new(seen);
        self.ancestors.borrow_mut().insert(bin.to_string(), rc.clone());
        rc
    }

    #[inline]
    pub fn is_subclass(&self, sub: &str, sup: &str) -> bool {
        sub == sup || self.ancestors_of(sub).contains(sup)
    }

    /// Cached O(1) targeted field lookup (zero deep clones!).
    pub fn find_field(&self, ty: &Ty, name: &str) -> Option<FieldEntry> {
        if name == "length" && matches!(ty, Ty::Array(_)) {
            return Some((
                OBJECT.into(),
                Rc::new(Field { name: "length".into(), ty: Ty::Prim("int"), access: ACC_PUBLIC | ACC_FINAL, enum_constant: false, decl: None, lombok: None }),
                self.empty_env.clone(),
            ));
        }
        let key = (ty.clone(), name.to_string());
        if let Some(hit) = self.field_lookup_cache.borrow().get(&key) {
            return hit.clone();
        }
        let h = self.hierarchy_rc(ty);
        let mut res = None;
        for (m, env) in h.iter() {
            if let Some(f) = m.field_by_name(name) {
                res = Some((m.name.clone(), f.clone(), env.clone()));
                break;
            }
        }
        let mut cache = self.field_lookup_cache.borrow_mut();
        if cache.len() > 16_000 {
            cache.clear();
        }
        cache.insert(key, res.clone());
        res
    }

    /// Cached O(1) targeted method lookup by exact `name` (zero Method/Env deep clones!).
    pub fn find_methods_named(&self, ty: &Ty, name: &str, statics_only: bool) -> Rc<Vec<MethodEntry>> {
        let key = (ty.clone(), name.to_string(), statics_only);
        if let Some(hit) = self.method_lookup_cache.borrow().get(&key) {
            return hit.clone();
        }
        let mut out: Vec<MethodEntry> = Vec::new();
        let mut keys: Option<FxHashSet<String>> = None;
        let mut first_key_owner: Option<(Rc<ClassModel>, usize, Rc<Env>)> = None;

        let h = self.hierarchy_rc(ty);
        for (m, env) in h.iter() {
            let idxs = m.methods_named(name);
            if idxs.is_empty() {
                continue;
            }
            for &idx in idxs {
                let x = &m.methods[idx];
                if x.is_ctor() {
                    continue;
                }
                if first_key_owner.is_none() && keys.is_none() {
                    first_key_owner = Some((m.clone(), idx, env.clone()));
                    if !statics_only || x.is_static() {
                        out.push((m.name.clone(), x.clone(), env.clone()));
                    }
                    continue;
                }
                let set = keys.get_or_insert_with(|| {
                    let mut s = fx_set_cap(4);
                    if let Some((fm, fidx, fenv)) = first_key_owner.take() {
                        s.insert(method_erasure_key(&fm.methods[fidx], &fenv));
                    }
                    s
                });
                let ek = method_erasure_key(x, env);
                if set.insert(ek) && (!statics_only || x.is_static()) {
                    out.push((m.name.clone(), x.clone(), env.clone()));
                }
            }
        }
        if name == "clone" && matches!(ty, Ty::Array(_)) && !statics_only {
            out.push((OBJECT.into(), Rc::new(synthetic("clone", vec![], vec![], ty.clone(), ACC_PUBLIC, None)), self.empty_env.clone()));
        }
        let rc = if out.is_empty() { self.empty_methods.clone() } else { Rc::new(out) };
        let mut cache = self.method_lookup_cache.borrow_mut();
        if cache.len() > 24_000 {
            cache.clear();
        }
        cache.insert(key, rc.clone());
        rc
    }

    /// The fields visible on a type: (owner, field, env). Cached for instant member completion.
    pub fn fields_of(&self, ty: &Ty) -> Rc<Vec<FieldEntry>> {
        if let Some(hit) = self.all_fields_cache.borrow().get(ty) {
            return hit.clone();
        }
        let mut out: Vec<FieldEntry> = Vec::new();
        let mut seen = fx_set();
        if matches!(ty, Ty::Array(_)) {
            seen.insert("length".to_string());
            out.push((OBJECT.into(), Rc::new(Field { name: "length".into(), ty: Ty::Prim("int"), access: ACC_PUBLIC | ACC_FINAL, enum_constant: false, decl: None, lombok: None }), self.empty_env.clone()));
        }
        let h = self.hierarchy_rc(ty);
        for (m, env) in h.iter() {
            for f in &m.fields {
                if seen.insert(f.name.clone()) {
                    out.push((m.name.clone(), f.clone(), env.clone()));
                }
            }
        }
        let rc = Rc::new(out);
        let mut cache = self.all_fields_cache.borrow_mut();
        if cache.len() > 2000 {
            cache.clear();
        }
        cache.insert(ty.clone(), rc.clone());
        rc
    }

    /// The methods visible on a type, overridden ones once: (owner, method, env). Cached for instant member completion.
    pub fn methods_of(&self, ty: &Ty) -> Rc<Vec<MethodEntry>> {
        if let Some(hit) = self.all_methods_cache.borrow().get(ty) {
            return hit.clone();
        }
        let mut out: Vec<MethodEntry> = Vec::new();
        let mut keys = fx_set_cap(64);
        let h = self.hierarchy_rc(ty);
        for (m, env) in h.iter() {
            for x in &m.methods {
                if x.is_ctor() {
                    continue;
                }
                let key = method_erasure_key(x, env);
                if keys.insert(key) {
                    out.push((m.name.clone(), x.clone(), env.clone()));
                }
            }
        }
        if let Ty::Array(_) = ty {
            out.push((OBJECT.into(), Rc::new(synthetic("clone", vec![], vec![], ty.clone(), ACC_PUBLIC, None)), self.empty_env.clone()));
        }
        let rc = Rc::new(out);
        let mut cache = self.all_methods_cache.borrow_mut();
        if cache.len() > 2000 {
            cache.clear();
        }
        cache.insert(ty.clone(), rc.clone());
        rc
    }

    pub fn constructors_of(&self, bin: &str) -> Vec<Rc<Method>> {
        self.model(bin).map(|m| m.methods_named("<init>").iter().map(|&i| m.methods[i].clone()).collect()).unwrap_or_default()
    }

    /// Cached single abstract method of a functional interface type, with its env.
    pub fn sam(&self, ty: &Ty) -> Option<(Rc<Method>, Rc<Env>)> {
        if let Some(hit) = self.sam_cache.borrow().get(ty) {
            return hit.clone();
        }
        let mut found: Option<(Rc<Method>, Rc<Env>)> = None;
        let h = self.hierarchy_rc(ty);
        'outer: for (m, env) in h.iter() {
            if m.kind != Kind::Interface {
                continue;
            }
            for x in &m.methods {
                if acc_has(x.access, ACC_ABSTRACT) && !acc_has(x.access, ACC_STATIC) && !matches!(x.name.as_str(), "equals" | "hashCode" | "toString") {
                    match &found {
                        Some((f, _)) if f.name != x.name => {
                            found = None;
                            break 'outer;
                        }
                        Some(_) => {}
                        None => found = Some((x.clone(), env.clone())),
                    }
                }
            }
        }
        let mut cache = self.sam_cache.borrow_mut();
        if cache.len() > 4000 {
            cache.clear();
        }
        cache.insert(ty.clone(), found.clone());
        found
    }

    // ------------------------------------------------------------------ expressions

    #[inline]
    pub fn type_of(&self, u: &Unit, n: Node) -> ExprTy {
        self.type_of_d(u, n, 0)
    }

    #[inline]
    fn val(&self, u: &Unit, n: Node, d: u32) -> Ty {
        match self.type_of_d(u, n, d) {
            ExprTy::Val(t) => t,
            _ => Ty::Unknown,
        }
    }

    fn type_of_d(&self, u: &Unit, n: Node, d: u32) -> ExprTy {
        let id = n.id();
        let epoch = self.epoch.get();
        {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.expr_ty.get(&id) {
                return hit.clone();
            }
        }
        if d > 40 {
            return ExprTy::None;
        }
        let res = self.compute_type_of_d(u, n, d + 1);
        if d < 38 {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            cache.expr_ty.insert(id, res.clone());
        }
        res
    }

    fn compute_type_of_d(&self, u: &Unit, n: Node, d: u32) -> ExprTy {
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
                        .find_field(&t, name)
                        .map_or(ExprTy::None, |(_, x, env)| ExprTy::Val(x.ty.subst(&env).upper())),
                    ExprTy::Type(c) => {
                        if name == "this" {
                            return ExprTy::Val(Ty::class(&c));
                        }
                        if let Some((_, x, env)) = self.find_field(&Ty::class(&c), name) {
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
                let t = first_named(n).map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                ExprTy::Val(Ty::Class("java.lang.Class".into(), vec![t.boxed()]))
            }
            "parenthesized_expression" => first_named(n).map_or(ExprTy::None, |c| self.type_of_d(u, c, d)),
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
                        if op == "+" && (matches!(&l, Ty::Class(s, _) if s == "java.lang.String") || matches!(&r, Ty::Class(s, _) if s == "java.lang.String")) {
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
            "update_expression" => first_named(n).map_or(ExprTy::None, |x| self.type_of_d(u, x, d)),
            "instanceof_expression" => ExprTy::Val(Ty::Prim("boolean")),
            "assignment_expression" => field(n, "left").map_or(ExprTy::None, |x| self.type_of_d(u, x, d)),
            "array_creation_expression" => {
                let base = field(n, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                let mut dims = 0usize;
                for_each_named(n, |k| {
                    if matches!(k.kind(), "dimensions_expr" | "dimensions") {
                        dims += u.t(k).matches('[').count();
                    }
                });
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
            if let Some(m) = self.model(name) {
                let own = m.this_type();
                let hier = self.hierarchy_rc(&own);
                for (h, env) in hier.iter() {
                    if &h.name == tn {
                        let mut bind = fx_map();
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
    pub fn call_target<'t>(&self, u: &'t Unit, n: Node<'t>, d: u32) -> Option<(String, Rc<Method>, Rc<Env>, Vec<Node<'t>>)> {
        let name = u.t(field(n, "name")?);
        let args: Vec<Node> = field(n, "arguments").map(named_children).unwrap_or_default();
        let cands = self.call_candidates(u, n, name, d);
        let best = self.choose(u, &cands, &args, d)?;
        Some((best.0, best.1, best.2, args))
    }

    /// All methods a call by `name` could mean, given its receiver.
    pub fn call_candidates(&self, u: &Unit, call: Node, name: &str, d: u32) -> Rc<Vec<MethodEntry>> {
        match field(call, "object") {
            Some(obj) => match self.type_of_d(u, obj, d) {
                ExprTy::Val(t) => self.find_methods_named(&t, name, false),
                ExprTy::Type(c) => self.find_methods_named(&Ty::class(&c), name, false),
                _ => self.empty_methods.clone(),
            },
            None => {
                let encl = self.enclosing_classes(u, call);
                for c in encl.iter() {
                    let Some(m) = self.model(c) else { continue };
                    let found = self.find_methods_named(&m.this_type(), name, false);
                    if !found.is_empty() {
                        return found;
                    }
                }
                let mut out = Vec::new();
                for (c, mem) in &u.ctx.statics {
                    if mem == name || mem == "*" {
                        if let Some(b) = self.index.lookup_dotted(c) {
                            let ms = self.find_methods_named(&Ty::class(&b), name, true);
                            out.extend(ms.iter().cloned());
                        }
                    }
                }
                if out.is_empty() { self.empty_methods.clone() } else { Rc::new(out) }
            }
        }
    }

    fn choose(&self, u: &Unit, cands: &[MethodEntry], args: &[Node], d: u32) -> Option<MethodEntry> {
        if cands.len() <= 1 {
            return cands.first().cloned();
        }
        let n = args.len();
        let fits = |m: &Method| m.params.len() == n || (m.varargs && n + 1 >= m.params.len());
        let mut fit_count = 0usize;
        let mut first_fit = 0usize;
        for (i, (_, m, _)) in cands.iter().enumerate() {
            if fits(m) {
                if fit_count == 0 {
                    first_fit = i;
                }
                fit_count += 1;
            }
        }
        if fit_count == 1 {
            return Some(cands[first_fit].clone());
        }
        let arg_tys: Vec<Ty> = args.iter().map(|a| if a.kind() == "lambda_expression" { Ty::Unknown } else { self.val(u, *a, d) }).collect();
        let mut best_score = i32::MIN;
        let mut best_idx = None;
        for (idx, c) in cands.iter().enumerate() {
            if fit_count > 0 && !fits(&c.1) {
                continue;
            }
            let mut score = if c.1.params.len() == n { 1 } else { 0 };
            for (i, at) in arg_tys.iter().enumerate() {
                let Some(p) = c.1.params.get(i.min(c.1.params.len().saturating_sub(1))) else { break };
                let p = if c.2.is_empty() { p.clone() } else { p.subst(&c.2) };
                score += self.compat(&p, at);
            }
            if score >= best_score {
                best_score = score;
                best_idx = Some(idx);
            }
        }
        best_idx.map(|i| cands[i].clone())
    }

    fn compat(&self, p: &Ty, a: &Ty) -> i32 {
        match (p, a) {
            (_, Ty::Unknown) | (_, Ty::Unresolved(_)) => 0,
            (Ty::Prim(x), Ty::Prim(y)) => {
                if x == y { 3 } else { 1 }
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
                if a.boxed().class_name() == Some(pn) || pn == OBJECT { 1 } else { -2 }
            }
            (Ty::Prim(_), Ty::Class(an, _)) => {
                if p.boxed().class_name() == Some(an) { 1 } else { -2 }
            }
            (Ty::Var(_), _) => 1,
            (Ty::Array(_), Ty::Array(_)) => 2,
            (_, Ty::Null) => 1,
            _ => 0,
        }
    }

    /// Bindings of a generic method's own type variables, from its arguments.
    fn infer(&self, u: &Unit, m: &Method, env: &Env, args: &[Node], d: u32) -> Env {
        let mut out = fx_map();
        if m.tparams.is_empty() || d > 20 {
            return out;
        }
        let vars: FxHashSet<&str> = m.tparams.iter().map(|(v, _)| v.as_str()).collect();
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

    fn unify(&self, p: &Ty, a: &Ty, vars: &FxHashSet<&str>, out: &mut Env) {
        if !a.is_known() || *a == Ty::Null {
            return;
        }
        match p {
            Ty::Var(v) if vars.contains(v.as_str()) => {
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
                    Ty::Class(..) => self.hierarchy_rc(a).iter().find(|(m, _)| &m.name == pn).map(|(m, env)| m.this_type().subst(env)),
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
    /// Memoized per identifier AST node in `UnitCache::ident_sym`!
    pub fn resolve_name(&self, u: &Unit, n: Node, name: &str, d: u32) -> Option<Sym> {
        let id = n.id();
        let epoch = self.epoch.get();
        if d < 35 {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.ident_sym.get(&id) {
                return hit.clone();
            }
        }
        let res = self.compute_resolve_name(u, n, name, d);
        if d < 35 {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            cache.ident_sym.insert(id, res.clone());
        }
        res
    }

    fn compute_resolve_name(&self, u: &Unit, n: Node, name: &str, d: u32) -> Option<Sym> {
        if let Some(l) = self.find_local(u, n, name, d) {
            return Some(l);
        }
        let encl = self.enclosing_classes(u, n);
        for c in encl.iter() {
            let Some(m) = self.model(c) else { continue };
            if let Some((owner, f, env)) = self.find_field(&m.this_type(), name) {
                return Some(Sym::Field { owner, field: f, env });
            }
        }
        for (c, mem) in &u.ctx.statics {
            if mem == name || mem == "*" {
                if let Some(b) = self.index.lookup_dotted(c) {
                    if let Some((owner, f, env)) = self.find_field(&Ty::class(&b), name) {
                        if acc_has(f.access, ACC_STATIC) {
                            return Some(Sym::Field { owner, field: f, env });
                        }
                    }
                }
            }
        }
        if let Ok(Ty::Class(c, _)) = self.resolve_simple(u, n, name) {
            return Some(Sym::Type(c));
        }
        if self.index.is_package_prefix(name) {
            return Some(Sym::Pkg(name.to_string()));
        }
        None
    }

    /// A local variable or parameter named `name` visible at `n`.
    /// O(1) lookup via `UnitScopeIndex::locals_by_name` — ZERO `Node::parent()` calls!
    pub fn find_local(&self, u: &Unit, n: Node, name: &str, d: u32) -> Option<Sym> {
        let scopes = u.scopes();
        let decls = scopes.locals_by_name.get(name)?;
        let pos = n.start_byte();
        let n_end = n.end_byte();
        let owner_body = scopes.innermost_body(pos);

        // Pick the innermost visible declaration in the same class body (non-pattern beats pattern).
        let mut best: Option<&LocalDecl> = None;
        for cand in decls {
            if cand.owner_body != owner_body {
                continue;
            }
            if pos < cand.vis_start || pos > cand.vis_end {
                continue;
            }
            // Don't match an enhanced-for variable on its own declaration name
            if matches!(cand.kind, LocalKind::EnhancedFor { .. }) && pos == cand.name_start && n_end == cand.name_end {
                continue;
            }
            match best {
                None => best = Some(cand),
                Some(b) => {
                    let cand_better = match (b.is_pattern, cand.is_pattern) {
                        (true, false) => true,
                        (false, true) => false,
                        _ => (cand.vis_end - cand.vis_start) < (b.vis_end - b.vis_start),
                    };
                    if cand_better {
                        best = Some(cand);
                    }
                }
            }
        }
        let decl = best?;
        let key = (decl.name_start, decl.name_end);
        let epoch = self.epoch.get();
        {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.local_ty.get(&key) {
                return Some(Sym::Local { name: name.to_string(), ty: hit.clone(), decl: key });
            }
        }
        let ty = self.resolve_local_decl_ty(u, decl, d);
        if d < 35 {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            cache.local_ty.insert(key, ty.clone());
        }
        Some(Sym::Local { name: name.to_string(), ty, decl: key })
    }

    fn resolve_local_decl_ty(&self, u: &Unit, decl: &LocalDecl, d: u32) -> Ty {
        let root = u.root();
        match decl.kind {
            LocalKind::VarDecl { decl_start, decl_end, declarator_start, declarator_end, is_var, dims } => {
                let Some(dn) = root.descendant_for_byte_range(decl_start, decl_end) else { return Ty::Unknown };
                let t = field(dn, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                if t.is_known() || !is_var {
                    with_dims(t, dims)
                } else {
                    root.descendant_for_byte_range(declarator_start, declarator_end)
                        .and_then(|v| field(v, "value"))
                        .map_or(Ty::Unknown, |x| self.val(u, x, d))
                }
            }
            LocalKind::FormalParam { param_start, param_end, is_spread, dims } => {
                let Some(p) = root.descendant_for_byte_range(param_start, param_end) else { return Ty::Unknown };
                if is_spread {
                    let t = find_named(p, |k| is_type_kind(k.kind())).map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                    Ty::Array(Box::new(t))
                } else {
                    let t = field(p, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                    with_dims(t, dims)
                }
            }
            LocalKind::EnhancedFor { stmt_start, stmt_end } => {
                let Some(c) = root.descendant_for_byte_range(stmt_start, stmt_end) else { return Ty::Unknown };
                let t = field(c, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                if t.is_known() {
                    t
                } else {
                    field(c, "value").map_or(Ty::Unknown, |v| self.element_type(&self.val(u, v, d)))
                }
            }
            LocalKind::CatchParam { param_start, param_end } => {
                let Some(p) = root.descendant_for_byte_range(param_start, param_end) else { return Ty::Unknown };
                find_named(p, |k| k.kind() == "catch_type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t))
            }
            LocalKind::Resource { res_start, res_end } => {
                let Some(r) = root.descendant_for_byte_range(res_start, res_end) else { return Ty::Unknown };
                let t = field(r, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                if t.is_known() { t } else { field(r, "value").map_or(Ty::Unknown, |v| self.val(u, v, d)) }
            }
            LocalKind::LambdaParam { lambda_start, lambda_end, index, has_type, param_start, param_end } => {
                if has_type {
                    if let Some(p) = root.descendant_for_byte_range(param_start, param_end) {
                        if let Some(tn) = field(p, "type") {
                            let t = self.ty_of_type(u, tn);
                            if t.is_known() {
                                return t;
                            }
                        }
                    }
                }
                let Some(lam) = root.descendant_for_byte_range(lambda_start, lambda_end) else { return Ty::Unknown };
                self.lambda_param(u, lam, index, d)
            }
            LocalKind::Pattern { type_start, type_end } => {
                root.descendant_for_byte_range(type_start, type_end).map_or(Ty::Unknown, |t| self.ty_of_type(u, t))
            }
        }
    }

    /// Element type of an array or Iterable.
    pub fn element_type(&self, t: &Ty) -> Ty {
        if let Ty::Array(e) = t {
            return (**e).clone();
        }
        let h = self.hierarchy_rc(t);
        for (m, env) in h.iter() {
            if m.name == "java.lang.Iterable" {
                return env.get("T").cloned().map_or(Ty::object(), |x| x.upper());
            }
        }
        Ty::Unknown
    }

    /// The type of a lambda's i-th parameter, from where the lambda is passed or assigned.
    /// Memoized per `(lambda.id(), i)` in `UnitCache`!
    fn lambda_param(&self, u: &Unit, lambda: Node, i: usize, d: u32) -> Ty {
        let key = (lambda.id(), i);
        let epoch = self.epoch.get();
        if d < 35 {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            if let Some(hit) = cache.lambda_param.get(&key) {
                return hit.clone();
            }
        }
        let res = match self.lambda_target(u, lambda, d) {
            None => Ty::Unknown,
            Some(t) => match self.sam(&t.upper()) {
                Some((m, env)) => m.params.get(i).map_or(Ty::Unknown, |p| {
                    let r = p.subst(&env).upper();
                    if r.contains_var() { Ty::Unknown } else { r }
                }),
                None => Ty::Unknown,
            },
        };
        if d < 35 {
            let mut cache = u.cache.borrow_mut();
            cache.ensure_epoch(epoch);
            cache.lambda_param.insert(key, res.clone());
        }
        res
    }

    fn lambda_target(&self, u: &Unit, lambda: Node, d: u32) -> Option<Ty> {
        let p = lambda.parent()?;
        match p.kind() {
            "argument_list" => {
                let call = p.parent()?;
                let args = named_children(p);
                let idx = args.iter().position(|k| k.id() == lambda.id())?;
                let cands: Rc<Vec<MethodEntry>> = match call.kind() {
                    "method_invocation" => self.call_candidates(u, call, u.t(field(call, "name")?), d),
                    "object_creation_expression" => {
                        let t = self.ty_of_type(u, field(call, "type")?);
                        let name = t.class_name()?.to_string();
                        let m = self.model(&name)?;
                        let env = self.env_of(&m, if let Ty::Class(_, a) = &t { a } else { &[] });
                        Rc::new(self.constructors_of(&name).into_iter().map(|c| (name.clone(), c, env.clone())).collect())
                    }
                    _ => return None,
                };
                let (_, m, env) = cands.iter().find(|(_, m, env)| {
                    (m.params.len() == args.len() || (m.varargs && args.len() + 1 >= m.params.len()))
                        && m.params.get(idx).map_or(false, |pt| self.sam(&pt.subst(env).upper()).is_some())
                })?;
                let mut menv = fx_map();
                if !m.tparams.is_empty() {
                    let vars: FxHashSet<&str> = m.tparams.iter().map(|(v, _)| v.as_str()).collect();
                    for (j, &a) in args.iter().enumerate() {
                        if j != idx && a.kind() != "lambda_expression" {
                            if let Some(pt) = m.params.get(j) {
                                let at = self.val(u, a, d);
                                self.unify(&pt.subst(env), &at, &vars, &mut menv);
                            }
                        }
                    }
                }
                Some(m.params.get(idx)?.subst(env).subst(&menv))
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
        let mut dot = dot;
        while dot > 0 && u.text.as_bytes()[dot - 1].is_ascii_whitespace() {
            dot -= 1;
        }
        if dot == 0 {
            return None;
        }
        let mut n = u.root().descendant_for_byte_range(dot - 1, dot)?;
        if n.end_byte() != dot {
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
                let (owner, method, env) = self.choose(u, &all, &args, 0)?;
                Some(Sym::Method { owner, method, env, all })
            }
            "field_access" if is("field") => {
                let obj = field(parent, "object")?;
                match self.type_of(u, obj) {
                    ExprTy::Val(t) => self.find_field(&t, name).map(|(owner, field, env)| Sym::Field { owner, field, env }),
                    ExprTy::Type(c) => {
                        if let Some((owner, field, env)) = self.find_field(&Ty::class(&c), name) {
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
                let owner = self.enclosing_classes(u, parent).first()?.clone();
                let m = self.model(&owner)?;
                let method = m.methods.iter().find(|x| x.decl.as_ref().map_or(false, |dd| dd.start == n.start_byte() && dd.path == u.path))?.clone();
                Some(Sym::Method { owner, method, env: self.empty_env.clone(), all: self.empty_methods.clone() })
            }
            "variable_declarator" if is("name") => {
                let g = parent.parent()?;
                if matches!(g.kind(), "field_declaration" | "constant_declaration") {
                    let owner = self.enclosing_classes(u, g).first()?.clone();
                    let m = self.model(&owner)?;
                    let f = m.field_by_name(name)?.clone();
                    return Some(Sym::Field { owner, field: f, env: self.empty_env.clone() });
                }
                self.find_local(u, n, name, 0).or_else(|| {
                    let t = field(g, "type").map_or(Ty::Unknown, |t| self.ty_of_type(u, t));
                    Some(Sym::Local { name: name.into(), ty: t, decl: (n.start_byte(), n.end_byte()) })
                })
            }
            "enum_constant" if is("name") => {
                let owner = self.enclosing_classes(u, parent).first()?.clone();
                let f = self.model(&owner)?.field_by_name(name)?.clone();
                Some(Sym::Field { owner, field: f, env: self.empty_env.clone() })
            }
            "formal_parameter" | "catch_formal_parameter" | "enhanced_for_statement" | "resource" | "inferred_parameters" | "lambda_expression" | "instanceof_expression" | "type_pattern" => {
                self.find_local_decl(u, n, name)
            }
            k if syntax::is_type_decl(k) && is("name") => self.enclosing_classes(u, n).first().cloned().map(Sym::Type),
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
                    let all = self.find_methods_named(&ty, name, false);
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
                        if let Some((c, mem)) = dotted.rsplit_once('.') {
                            if let Some(b) = self.index.lookup_dotted(c) {
                                let ty = Ty::class(&b);
                                if let Some((owner, field, env)) = self.find_field(&ty, mem) {
                                    return Some(Sym::Field { owner, field, env });
                                }
                                let all = self.find_methods_named(&ty, mem, false);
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
                self.resolve_name(u, n, name, 0)
            }
        }
    }

    fn find_local_decl(&self, u: &Unit, n: Node, name: &str) -> Option<Sym> {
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

#[inline]
fn method_erasure_key(x: &Method, env: &Env) -> String {
    if x.params.is_empty() {
        let mut s = String::with_capacity(x.name.len() + 2);
        s.push_str(&x.name);
        s.push_str("()");
        return s;
    }
    let mut s = String::with_capacity(x.name.len() + x.params.len() * 16 + 2);
    s.push_str(&x.name);
    s.push('(');
    for (i, p) in x.params.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        push_erasure(&mut s, p, env);
    }
    s.push(')');
    s
}

fn push_erasure(out: &mut String, t: &Ty, env: &Env) {
    match t {
        Ty::Var(v) => match env.get(v) {
            Some(mapped) => push_erasure_plain(out, mapped),
            None => out.push_str(OBJECT),
        },
        Ty::Class(n, _) => out.push_str(n),
        Ty::Array(e) => {
            push_erasure(out, e, env);
            out.push_str("[]");
        }
        Ty::Prim(p) => out.push_str(p),
        _ => out.push_str(&erasure(&t.subst(env))),
    }
}

fn push_erasure_plain(out: &mut String, t: &Ty) {
    match t {
        Ty::Class(n, _) => out.push_str(n),
        Ty::Array(e) => {
            push_erasure_plain(out, e);
            out.push_str("[]");
        }
        Ty::Var(_) => out.push_str(OBJECT),
        Ty::Prim(p) => out.push_str(p),
        other => out.push_str(&other.display()),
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
        if c.goto_first_child() {
            loop {
                stack.push(c.node());
                if !c.goto_next_sibling() {
                    break;
                }
            }
        }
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
    let mut l = cur;
    while let Some(c) = l.named_child(0) {
        l = c;
    }
    l
}

pub fn find_type_decl<'t>(u: &'t Unit, bin: &str) -> Option<Node<'t>> {
    let rest = if u.ctx.package.is_empty() {
        bin
    } else {
        bin.strip_prefix(u.ctx.package.as_str())?.strip_prefix('.')?
    };
    let mut scope = u.root();
    let mut found = None;
    for part in rest.split('$') {
        let mut next = None;
        let mut bodies = Vec::with_capacity(2);
        if let Some(b) = field(scope, "body") {
            bodies.push(b);
            for_each_named(b, |x| {
                if x.kind() == "enum_body_declarations" {
                    bodies.push(x);
                }
            });
        } else {
            bodies.push(scope);
        }
        for b in bodies {
            for_each_named(b, |c| {
                if syntax::is_type_decl(c.kind()) && field(c, "name").map_or(false, |n| u.t(n) == part) {
                    next = Some(c);
                }
            });
        }
        scope = next?;
        found = Some(scope);
    }
    found
}

#[inline]
pub fn is_type_kind(k: &str) -> bool {
    matches!(
        k,
        "type_identifier" | "scoped_type_identifier" | "generic_type" | "array_type" | "integral_type" | "floating_point_type" | "boolean_type" | "void_type" | "annotated_type"
    )
}

#[inline]
pub fn with_dims(t: Ty, dims: usize) -> Ty {
    (0..dims).fold(t, |acc, _| Ty::Array(Box::new(acc)))
}

#[inline]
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
    let rank = |t: &Ty| match t {
        Ty::Prim(p) => ["byte", "short", "char", "int", "long", "float", "double"].iter().position(|x| x == p).map_or(3, |i| i.max(3)),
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
    if m.tparams.is_empty() || !t.contains_var() {
        return t.clone();
    }
    let env: Env = m.tparams.iter().map(|(v, _)| (v.clone(), Ty::object())).collect();
    t.subst(&env)
}
