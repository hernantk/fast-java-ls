//! Every class the project can see, by binary name: the JDK (ct.sym), the dependency jars and
//! class folders, and the project's sources. Only names and where to read them are kept; the
//! classes themselves are read on demand.

use crate::fast::{fx_map, fx_map_cap, fx_set, fx_set_cap, FxHashMap, FxHashSet};
use crate::project::{release_letter, Project};
use crate::{syntax, text, zip};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Clone, Copy, Debug)]
pub enum Loc {
    CtSym(zip::Entry),
    Jar(u16, zip::Entry),
    ClassFile(u32),
    Source(u32),
}

pub struct Index {
    pub classes: FxHashMap<String, Loc>,
    /// Simple name of top-level classes -> binary names.
    pub by_simple: FxHashMap<String, Vec<String>>,
    pub packages: FxHashSet<String>,
    /// All package prefixes (`java`, `java.util`, ...) for O(1) prefix checks.
    pub pkg_prefixes: FxHashSet<String>,
    /// Package -> immediate subpackage names (`java` -> `lang`, `util`, ...).
    pub subpackages: FxHashMap<String, Vec<String>>,
    /// Package -> top-level binary class names in that package.
    pub by_package: FxHashMap<String, Vec<String>>,
    pub jars: Vec<PathBuf>,
    pub class_files: Vec<PathBuf>,
    pub ct_sym: Option<PathBuf>,
    pub files: Vec<PathBuf>,
    pub file_ids: FxHashMap<String, u32>,
    /// Classes each source file declares.
    pub file_classes: Vec<Vec<String>>,
    /// Packages that hold project sources.
    pub source_packages: FxHashSet<String>,
}

impl Default for Index {
    fn default() -> Self {
        Index {
            classes: fx_map(),
            by_simple: fx_map(),
            packages: fx_set(),
            pkg_prefixes: fx_set(),
            subpackages: fx_map(),
            by_package: fx_map(),
            jars: Vec::new(),
            class_files: Vec::new(),
            ct_sym: None,
            files: Vec::new(),
            file_ids: fx_map(),
            file_classes: Vec::new(),
            source_packages: fx_set(),
        }
    }
}

#[inline]
fn skip_class(bin: &str) -> bool {
    // anonymous and local classes: Foo$1, Foo$1Local
    if bin.ends_with("module-info") || bin.ends_with("package-info") {
        return true;
    }
    if !bin.contains('$') {
        return false;
    }
    bin.split('$').skip(1).any(|p| p.as_bytes().first().map_or(false, u8::is_ascii_digit))
}

impl Index {
    fn register_package(&mut self, pkg: &str) {
        if self.packages.contains(pkg) {
            return;
        }
        self.packages.insert(pkg.to_string());
        if pkg.is_empty() {
            return;
        }
        // Register all prefixes and parent -> child edges
        let mut cur = pkg;
        loop {
            if !self.pkg_prefixes.insert(cur.to_string()) {
                // Prefix already registered, so all its ancestors are too!
                if let Some((parent, seg)) = cur.rsplit_once('.') {
                    let v = self.subpackages.entry(parent.to_string()).or_default();
                    if !v.iter().any(|s| s == seg) {
                        v.push(seg.to_string());
                    }
                }
                break;
            }
            match cur.rsplit_once('.') {
                Some((parent, seg)) => {
                    let v = self.subpackages.entry(parent.to_string()).or_default();
                    if !v.iter().any(|s| s == seg) {
                        v.push(seg.to_string());
                    }
                    cur = parent;
                }
                None => break,
            }
        }
    }

    pub fn add_class(&mut self, bin: String, loc: Loc) {
        if skip_class(&bin) {
            return;
        }
        let is_new = match self.classes.get_mut(&bin) {
            Some(existing) => {
                *existing = loc;
                false
            }
            None => true,
        };
        if !is_new {
            return;
        }
        let pkg = crate::model::package_of(&bin);
        if !self.packages.contains(pkg) {
            self.register_package(pkg);
        }
        if !bin.contains('$') {
            let simple = crate::model::simple_name(&bin);
            match self.by_simple.get_mut(simple) {
                Some(v) => v.push(bin.clone()),
                None => {
                    self.by_simple.insert(simple.to_string(), vec![bin.clone()]);
                }
            }
            match self.by_package.get_mut(pkg) {
                Some(v) => v.push(bin.clone()),
                None => {
                    self.by_package.insert(pkg.to_string(), vec![bin.clone()]);
                }
            }
        }
        self.classes.insert(bin, loc);
    }

    fn remove_class(&mut self, bin: &str) {
        if self.classes.remove(bin).is_none() {
            return;
        }
        if !bin.contains('$') {
            if let Some(v) = self.by_simple.get_mut(crate::model::simple_name(bin)) {
                v.retain(|b| b != bin);
            }
            let pkg = crate::model::package_of(bin);
            if let Some(v) = self.by_package.get_mut(pkg) {
                v.retain(|b| b != bin);
            }
        }
    }

    #[inline]
    pub fn is_package_prefix(&self, name: &str) -> bool {
        self.pkg_prefixes.contains(name)
    }

    pub fn build(project: &Project) -> Index {
        let t0 = Instant::now();
        let root_key = text::key(&project.root);
        let root_prefix = format!("{root_key}/");

        let mut jar_paths: Vec<PathBuf> = Vec::new();
        let mut class_dirs: Vec<PathBuf> = Vec::new();
        for cp in &project.classpath {
            if cp.is_dir() {
                if text::key(cp).starts_with(&root_prefix) {
                    continue; // a module of this project: its sources are indexed
                }
                class_dirs.push(cp.clone());
            } else if cp.extension().map_or(false, |x| x == "jar") {
                jar_paths.push(cp.clone());
            }
        }

        let ct_sym = project.jdk.as_ref().and_then(|j| j.ct_sym.clone());
        let letter = release_letter(project.release);
        let source_files = project.source_files();

        let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(16);

        // Scan jars, class dirs, ct.sym, and source files in parallel using std::thread::scope!
        let (jar_results, dir_results, jdk_results, src_results) = std::thread::scope(|s| {
            // 1. ct.sym in its own task
            let ct_ref = ct_sym.as_deref();
            let jdk_handle = s.spawn(move || -> Vec<(String, zip::Entry)> {
                let Some(ct) = ct_ref else { return Vec::new() };
                let mut found = Vec::with_capacity(8192);
                let _ = zip::for_each(ct, |name, e| {
                    let Some((dirs, rest)) = name.split_once('/') else { return };
                    if !dirs.contains(letter) || dirs.contains('-') {
                        return;
                    }
                    let Some((_, path)) = rest.split_once('/') else { return };
                    if let Some(c) = path.strip_suffix(".sig") {
                        found.push((c.replace('/', "."), e));
                    }
                });
                found
            });

            // 2. Class dirs in a task
            let dirs_ref = &class_dirs;
            let dir_handle = s.spawn(move || -> Vec<(String, PathBuf)> {
                let mut out = Vec::new();
                for dir in dirs_ref {
                    walk_class_dir(dir, dir, &mut out);
                }
                out
            });

            // 3. Jars in parallel chunks
            let jar_workers = threads.min(jar_paths.len().max(1));
            let jar_chunk = (jar_paths.len() + jar_workers - 1) / jar_workers.max(1);
            let mut jar_handles = Vec::new();
            for (ci, chunk) in jar_paths.chunks(jar_chunk.max(1)).enumerate() {
                let base_id = ci * jar_chunk.max(1);
                jar_handles.push(s.spawn(move || {
                    let mut out: Vec<(u16, Vec<(String, zip::Entry)>)> = Vec::with_capacity(chunk.len());
                    for (offset, cp) in chunk.iter().enumerate() {
                        let id = (base_id + offset) as u16;
                        let mut found = Vec::new();
                        let _ = zip::for_each(cp, |name, e| {
                            if let Some(c) = name.strip_suffix(".class") {
                                if !c.starts_with("META-INF/") {
                                    found.push((c.replace('/', "."), e));
                                }
                            }
                        });
                        out.push((id, found));
                    }
                    out
                }));
            }

            // 4. Source files in parallel chunks using fast_scan_source
            let src_workers = threads.min(source_files.len().max(1));
            let src_chunk = (source_files.len() + src_workers - 1) / src_workers.max(1);
            let mut src_handles = Vec::new();
            for (ci, chunk) in source_files.chunks(src_chunk.max(1)).enumerate() {
                let base_id = ci * src_chunk.max(1);
                src_handles.push(s.spawn(move || {
                    let mut out: Vec<(u32, String, Vec<String>)> = Vec::with_capacity(chunk.len());
                    for (offset, path) in chunk.iter().enumerate() {
                        let id = (base_id + offset) as u32;
                        if let Ok(src) = fs::read_to_string(path) {
                            let (pkg, declared) = syntax::fast_scan_source(&src);
                            out.push((id, pkg, declared));
                        } else {
                            out.push((id, String::new(), Vec::new()));
                        }
                    }
                    out
                }));
            }

            let mut jar_all = Vec::new();
            for h in jar_handles {
                if let Ok(v) = h.join() {
                    jar_all.extend(v);
                }
            }
            let dir_all = dir_handle.join().unwrap_or_default();
            let jdk_all = jdk_handle.join().unwrap_or_default();
            let mut src_all = Vec::new();
            for h in src_handles {
                if let Ok(v) = h.join() {
                    src_all.extend(v);
                }
            }
            (jar_all, dir_all, jdk_all, src_all)
        });

        let scan_ms = t0.elapsed().as_millis();

        let est_classes: usize = jar_results.iter().map(|(_, v)| v.len()).sum::<usize>()
            + dir_results.len()
            + jdk_results.len()
            + src_results.len() * 2;

        let mut ix = Index {
            classes: fx_map_cap(est_classes),
            by_simple: fx_map_cap(est_classes / 2),
            packages: fx_set_cap((est_classes / 16).max(64)),
            pkg_prefixes: fx_set_cap((est_classes / 8).max(128)),
            subpackages: fx_map_cap((est_classes / 16).max(64)),
            by_package: fx_map_cap((est_classes / 16).max(64)),
            jars: jar_paths,
            class_files: Vec::with_capacity(dir_results.len()),
            ct_sym,
            files: source_files,
            file_ids: fx_map_cap(src_results.len()),
            file_classes: vec![Vec::new(); src_results.len()],
            source_packages: fx_set_cap(64),
        };

        // Precedence order: dependencies -> JDK -> project sources
        for (c, p) in dir_results {
            let id = ix.class_files.len() as u32;
            ix.class_files.push(p);
            ix.add_class(c, Loc::ClassFile(id));
        }
        for (id, found) in jar_results {
            for (c, e) in found {
                ix.add_class(c, Loc::Jar(id, e));
            }
        }
        for (c, e) in jdk_results {
            ix.add_class(c, Loc::CtSym(e));
        }
        for (id, path) in ix.files.iter().enumerate() {
            ix.file_ids.insert(text::key(path), id as u32);
        }
        for (id, pkg, declared) in src_results {
            ix.source_packages.insert(pkg);
            for c in &declared {
                ix.add_class(c.clone(), Loc::Source(id));
            }
            ix.file_classes[id as usize] = declared;
        }

        log!(
            "index: {} classes, {} jars, {} source files; scan {}ms, total {}ms",
            ix.classes.len(),
            ix.jars.len(),
            ix.files.len(),
            scan_ms,
            t0.elapsed().as_millis()
        );
        ix
    }

    #[inline]
    pub fn file_id(&self, path: &Path) -> Option<u32> {
        self.file_ids.get(&text::key(path)).copied()
    }

    #[inline]
    pub fn file_id_by_key(&self, key: &str) -> Option<u32> {
        self.file_ids.get(key).copied()
    }

    /// Re-reads the classes a source file declares (`text` when open, else from disk;
    /// a missing file is removed). Uses the fast lexer scanner.
    pub fn update_source(&mut self, path: &Path, text_now: Option<&str>) {
        let owned;
        let src = match text_now {
            Some(t) => t,
            None => match fs::read_to_string(path) {
                Ok(t) => {
                    owned = t;
                    &owned
                }
                Err(_) => {
                    // File deleted: remove its declared classes
                    if let Some(id) = self.file_id(path) {
                        for c in std::mem::take(&mut self.file_classes[id as usize]) {
                            if matches!(self.classes.get(&c), Some(Loc::Source(i)) if *i == id) {
                                self.remove_class(&c);
                            }
                        }
                    }
                    return;
                }
            },
        };
        let (pkg, declared) = syntax::fast_scan_source(src);
        self.update_source_declared(path, &pkg, declared);
    }

    /// Updates the index from already-parsed `(package, declared)` without re-parsing!
    /// Returns `true` if the set of declared classes actually changed.
    pub fn update_source_declared(&mut self, path: &Path, package: &str, declared: Vec<String>) -> bool {
        let key = text::key(path);
        let (id, is_new) = match self.file_ids.get(&key) {
            Some(id) => (*id, false),
            None => {
                let id = self.files.len() as u32;
                self.files.push(path.to_path_buf());
                self.file_classes.push(Vec::new());
                self.file_ids.insert(key, id);
                (id, true)
            }
        };
        if !is_new && self.file_classes[id as usize] == declared {
            if !self.source_packages.contains(package) {
                self.source_packages.insert(package.to_string());
            }
            return false;
        }
        for c in std::mem::take(&mut self.file_classes[id as usize]) {
            if matches!(self.classes.get(&c), Some(Loc::Source(i)) if *i == id) {
                self.remove_class(&c);
            }
        }
        if !self.source_packages.contains(package) {
            self.source_packages.insert(package.to_string());
        }
        for c in &declared {
            self.add_class(c.clone(), Loc::Source(id));
        }
        self.file_classes[id as usize] = declared;
        true
    }

    /// The bytes of a class file or ct.sym entry.
    pub fn class_bytes(&self, loc: Loc) -> Option<Vec<u8>> {
        match loc {
            Loc::CtSym(e) => zip::read(self.ct_sym.as_ref()?, e).ok(),
            Loc::Jar(j, e) => zip::read(self.jars.get(j as usize)?, e).ok(),
            Loc::ClassFile(i) => fs::read(self.class_files.get(i as usize)?).ok(),
            Loc::Source(_) => None,
        }
    }

    /// The jar a class comes from.
    pub fn jar_of(&self, bin: &str) -> Option<&PathBuf> {
        match self.classes.get(bin)? {
            Loc::Jar(j, _) => self.jars.get(*j as usize),
            _ => None,
        }
    }

    #[inline]
    pub fn has(&self, bin: &str) -> bool {
        self.classes.contains_key(bin)
    }

    /// `a.b.Outer.Inner` (as written in source) -> `a.b.Outer$Inner` when that class exists.
    pub fn lookup_dotted(&self, dotted: &str) -> Option<String> {
        if self.has(dotted) {
            return Some(dotted.to_string());
        }
        let mut s = dotted.to_string();
        while let Some(i) = s.rfind('.') {
            // SAFETY: replacing single ASCII '.' with single ASCII '$' preserves UTF-8.
            unsafe {
                s.as_bytes_mut()[i] = b'$';
            }
            if self.has(&s) {
                return Some(s);
            }
            // stop once the part before is a known package
            if self.packages.contains(&s[..i]) {
                break;
            }
        }
        None
    }
}

fn walk_class_dir(d: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = fs::read_dir(d) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            walk_class_dir(&p, base, out);
        } else if p.extension().map_or(false, |x| x == "class") {
            if let Ok(rel) = p.strip_prefix(base) {
                let s = rel.to_string_lossy().replace(['\\', '/'], ".");
                out.push((s.trim_end_matches(".class").to_string(), p));
            }
        }
    }
}
