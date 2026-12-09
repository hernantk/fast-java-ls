//! Every class the project can see, by binary name: the JDK (ct.sym), the dependency jars and
//! class folders, and the project's sources. Only names and where to read them are kept; the
//! classes themselves are read on demand.

use crate::project::{release_letter, Project};
use crate::{syntax, text, zip};
use std::collections::{HashMap, HashSet};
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

#[derive(Default)]
pub struct Index {
    pub classes: HashMap<String, Loc>,
    /// Simple name of top-level classes -> binary names.
    pub by_simple: HashMap<String, Vec<String>>,
    pub packages: HashSet<String>,
    pub jars: Vec<PathBuf>,
    pub class_files: Vec<PathBuf>,
    pub ct_sym: Option<PathBuf>,
    pub files: Vec<PathBuf>,
    pub file_ids: HashMap<String, u32>,
    /// Classes each source file declares.
    pub file_classes: Vec<Vec<String>>,
    /// Packages that hold project sources.
    pub source_packages: HashSet<String>,
}

fn skip_class(bin: &str) -> bool {
    // anonymous and local classes: Foo$1, Foo$1Local
    bin.split('$').skip(1).any(|p| p.starts_with(|c: char| c.is_ascii_digit())) || bin.ends_with("module-info") || bin.ends_with("package-info")
}

impl Index {
    pub fn add_class(&mut self, bin: String, loc: Loc) {
        if skip_class(&bin) {
            return;
        }
        let pkg = crate::model::package_of(&bin).to_string();
        if !bin.contains('$') {
            let simple = crate::model::simple_name(&bin).to_string();
            let v = self.by_simple.entry(simple).or_default();
            if !v.contains(&bin) {
                v.push(bin.clone());
            }
        }
        self.packages.insert(pkg);
        self.classes.insert(bin, loc);
    }

    fn remove_class(&mut self, bin: &str) {
        self.classes.remove(bin);
        if !bin.contains('$') {
            if let Some(v) = self.by_simple.get_mut(crate::model::simple_name(bin)) {
                v.retain(|b| b != bin);
            }
        }
    }

    pub fn build(project: &Project) -> Index {
        let t0 = Instant::now();
        let mut ix = Index::default();
        // dependencies first: the JDK and the project's own classes win
        let root_key = text::key(&project.root);
        for cp in &project.classpath {
            if cp.is_dir() {
                if text::key(cp).starts_with(&(root_key.clone() + "/")) {
                    continue; // a module of this project: its sources are indexed
                }
                ix.add_class_dir(cp);
            } else if cp.extension().map_or(false, |x| x == "jar") {
                let id = ix.jars.len() as u16;
                ix.jars.push(cp.clone());
                let mut found = Vec::new();
                let _ = zip::for_each(cp, |name, e| {
                    if let Some(c) = name.strip_suffix(".class") {
                        if !c.starts_with("META-INF/") {
                            found.push((c.replace('/', "."), e));
                        }
                    }
                });
                for (c, e) in found {
                    ix.add_class(c, Loc::Jar(id, e));
                }
            }
        }
        let jars_ms = t0.elapsed().as_millis();
        if let Some(ct) = project.jdk.as_ref().and_then(|j| j.ct_sym.clone()) {
            let letter = release_letter(project.release);
            let mut found = Vec::new();
            let _ = zip::for_each(&ct, |name, e| {
                let Some((dirs, rest)) = name.split_once('/') else { return };
                if !dirs.contains(letter) || dirs.contains('-') {
                    return;
                }
                // <releases>/<module>/<package path>/<Class>.sig
                let Some((_, path)) = rest.split_once('/') else { return };
                if let Some(c) = path.strip_suffix(".sig") {
                    found.push((c.replace('/', "."), e));
                }
            });
            for (c, e) in found {
                ix.add_class(c, Loc::CtSym(e));
            }
            ix.ct_sym = Some(ct);
        }
        let jdk_ms = t0.elapsed().as_millis();
        let files = project.source_files();
        for f in files {
            ix.update_source(&f, None);
        }
        log!(
            "index: {} classes, {} jars, {} source files; jars {}ms, jdk {}ms, sources {}ms",
            ix.classes.len(),
            ix.jars.len(),
            ix.files.len(),
            jars_ms,
            jdk_ms - jars_ms,
            t0.elapsed().as_millis() - jdk_ms
        );
        ix
    }

    fn add_class_dir(&mut self, dir: &Path) {
        fn walk(d: &Path, base: &Path, out: &mut Vec<(String, PathBuf)>) {
            let Ok(rd) = fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, base, out);
                } else if p.extension().map_or(false, |x| x == "class") {
                    if let Ok(rel) = p.strip_prefix(base) {
                        let s = rel.to_string_lossy().replace(['\\', '/'], ".");
                        out.push((s.trim_end_matches(".class").to_string(), p));
                    }
                }
            }
        }
        let mut found = Vec::new();
        walk(dir, dir, &mut found);
        for (c, p) in found {
            let id = self.class_files.len() as u32;
            self.class_files.push(p);
            self.add_class(c, Loc::ClassFile(id));
        }
    }

    pub fn file_id(&self, path: &Path) -> Option<u32> {
        self.file_ids.get(&text::key(path)).copied()
    }

    /// Re-reads the classes a source file declares (`text` when open, else from disk;
    /// a missing file is removed).
    pub fn update_source(&mut self, path: &Path, text_now: Option<&str>) {
        let key = text::key(path);
        let id = match self.file_ids.get(&key) {
            Some(id) => *id,
            None => {
                let id = self.files.len() as u32;
                self.files.push(path.to_path_buf());
                self.file_classes.push(Vec::new());
                self.file_ids.insert(key, id);
                id
            }
        };
        for c in std::mem::take(&mut self.file_classes[id as usize]) {
            if matches!(self.classes.get(&c), Some(Loc::Source(i)) if *i == id) {
                self.remove_class(&c);
            }
        }
        let owned;
        let src = match text_now {
            Some(t) => t,
            None => match fs::read_to_string(path) {
                Ok(t) => {
                    owned = t;
                    &owned
                }
                Err(_) => return,
            },
        };
        let tree = syntax::parse(src);
        let ctx = syntax::file_ctx(tree.root_node(), src);
        let declared: Vec<String> = syntax::declared_types(tree.root_node(), src, &ctx.package).into_iter().map(|d| d.0).collect();
        self.source_packages.insert(ctx.package.clone());
        for c in &declared {
            self.add_class(c.clone(), Loc::Source(id));
        }
        self.file_classes[id as usize] = declared;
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
            s.replace_range(i..i + 1, "$");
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
