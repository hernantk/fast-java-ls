//! The workspace: modules, source roots, Java release, dependency classpath, JDK, cache folder.

use crate::text;
use std::collections::{HashMap, HashSet};
use std::env;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

pub struct Jdk {
    pub home: PathBuf,
    pub version: u32,
    pub ct_sym: Option<PathBuf>,
    pub src_zip: Option<PathBuf>,
}

pub struct Project {
    pub root: PathBuf,
    pub cache_dir: PathBuf,
    pub modules: Vec<PathBuf>,
    pub source_roots: Vec<PathBuf>,
    /// Annotation processor output (MapStruct, QueryDSL...): indexed, never edited.
    pub generated_roots: Vec<PathBuf>,
    pub release: u32,
    pub classpath: Vec<PathBuf>,
    pub classpath_origin: &'static str,
    pub jdk: Option<Jdk>,
}

const SKIP_DIRS: [&str; 11] = ["target", "build", "out", "bin", "node_modules", ".git", ".idea", ".mvn", ".gradle", ".svn", "dist"];

pub fn cache_home() -> PathBuf {
    if let Ok(c) = env::var("FJLS_CACHE") {
        if !c.trim().is_empty() {
            return PathBuf::from(c);
        }
    }
    if cfg!(windows) {
        if let Some(d) = env::var_os("LOCALAPPDATA") {
            return PathBuf::from(d).join("fast-java-ls");
        }
    }
    let home = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(env::temp_dir);
    home.join("fast-java-ls")
}

impl Project {
    pub fn new(root: PathBuf) -> Project {
        let cache_dir = cache_home().join("native").join(text::hash_hex(&text::key(&root)));
        let _ = fs::create_dir_all(&cache_dir);
        let _ = fs::write(cache_dir.join("root.txt"), root.to_string_lossy().as_bytes());
        let mut p = Project {
            root,
            cache_dir,
            modules: Vec::new(),
            source_roots: Vec::new(),
            generated_roots: Vec::new(),
            release: 0,
            classpath: Vec::new(),
            classpath_origin: "none",
            jdk: find_jdk(),
        };
        p.find_modules();
        p.release = p.detect_release();
        p
    }

    fn find_modules(&mut self) {
        fn walk(dir: &Path, root: &Path, depth: u32, out: &mut Vec<PathBuf>) {
            let name = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            if dir != root && (SKIP_DIRS.contains(&name.as_str()) || name.starts_with('.')) {
                return;
            }
            if ["pom.xml", "build.gradle", "build.gradle.kts"].iter().any(|f| dir.join(f).is_file()) {
                out.push(dir.to_path_buf());
            }
            if name == "src" || depth >= 5 {
                return;
            }
            if let Ok(rd) = fs::read_dir(dir) {
                for e in rd.flatten() {
                    if e.file_type().map_or(false, |t| t.is_dir()) {
                        walk(&e.path(), root, depth + 1, out);
                    }
                }
            }
        }
        walk(&self.root.clone(), &self.root, 0, &mut self.modules);
        if self.modules.is_empty() {
            self.modules.push(self.root.clone());
        }
        for m in &self.modules {
            for s in ["src/main/java", "src/test/java", "src/integrationTest/java"] {
                let p = m.join(s);
                if p.is_dir() {
                    self.source_roots.push(p);
                }
            }
            for s in ["target/generated-sources", "target/generated-test-sources", "build/generated/sources"] {
                let p = m.join(s);
                if p.is_dir() {
                    self.generated_roots.push(p);
                }
            }
        }
        if self.source_roots.is_empty() {
            let src = self.root.join("src");
            self.source_roots.push(if src.is_dir() { src } else { self.root.clone() });
        }
        log!("modules={} sourceRoots={:?}", self.modules.len(), self.source_roots);
    }

    pub fn is_maven(&self) -> bool {
        self.modules.iter().any(|m| m.join("pom.xml").is_file())
    }

    /// All Java files of the project (generated ones last).
    pub fn source_files(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            let Ok(rd) = fs::read_dir(dir) else { return };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(t) = e.file_type() else { continue };
                if t.is_dir() {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if !(SKIP_DIRS.contains(&n.as_str()) || n.starts_with('.')) {
                        walk(&p, out);
                    }
                } else if p.extension().map_or(false, |x| x == "java") {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        for r in self.source_roots.iter().chain(&self.generated_roots) {
            walk(r, &mut out);
        }
        out
    }

    pub fn is_source(&self, file: &Path) -> bool {
        let k = text::key(file);
        self.source_roots.iter().any(|r| k.starts_with(&(text::key(r) + "/")))
    }

    fn detect_release(&self) -> u32 {
        let host = self.jdk.as_ref().map_or(21, |j| j.version);
        let keys = ["maven.compiler.release", "release", "maven.compiler.target", "maven.compiler.source", "java.version"];
        let mut best = 0;
        for m in &self.modules {
            let Ok(xml) = fs::read_to_string(m.join("pom.xml")) else { continue };
            let mut props: HashMap<String, String> = HashMap::new();
            for k in keys {
                let open = format!("<{k}>");
                if let Some(i) = xml.find(&open) {
                    let rest = &xml[i + open.len()..];
                    if let Some(e) = rest.find('<') {
                        props.insert(k.to_string(), rest[..e].trim().to_string());
                    }
                }
            }
            for k in keys {
                let Some(mut v) = props.get(k).cloned() else { continue };
                if let Some(inner) = v.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
                    v = props.get(inner).cloned().unwrap_or_default();
                }
                let v = v.strip_prefix("1.").unwrap_or(&v).to_string();
                if let Ok(r) = v.parse::<u32>() {
                    best = best.max(r);
                    break;
                }
            }
        }
        if best == 0 || best > host {
            best = host;
        }
        best.max(8)
    }

    /// The dependency classpath: cached while the build files are unchanged, else from Maven.
    pub fn resolve_classpath(&mut self) {
        let stamp = self.build_files_stamp();
        let cp_file = self.cache_dir.join("classpath.txt");
        let stamp_file = self.cache_dir.join("classpath.stamp");
        let sep = if cfg!(windows) { ';' } else { ':' };
        if fs::read_to_string(&stamp_file).ok().as_deref() == Some(stamp.as_str()) {
            if let Ok(s) = fs::read_to_string(&cp_file) {
                let cached: Vec<PathBuf> = s.split(sep).filter(|p| !p.trim().is_empty()).map(|p| PathBuf::from(p.trim())).collect();
                if cached.iter().all(|p| p.exists()) {
                    log!("classpath from cache: {} entries", cached.len());
                    self.classpath = cached;
                    self.classpath_origin = "cache";
                    return;
                }
            }
        }
        let mut cp = None;
        if self.is_maven() {
            cp = self.maven_classpath(true).or_else(|| self.maven_classpath(false));
            if cp.is_some() {
                self.classpath_origin = "maven";
            }
        }
        let cp = cp.unwrap_or_else(|| {
            self.classpath_origin = "lib";
            self.lib_jars()
        });
        let joined = cp.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>().join(&sep.to_string());
        let _ = fs::write(&cp_file, joined);
        let _ = fs::write(&stamp_file, &stamp);
        log!("classpath ({}): {} entries", self.classpath_origin, cp.len());
        self.classpath = cp;
    }

    fn build_files_stamp(&self) -> String {
        let mut b = String::new();
        for m in &self.modules {
            for f in ["pom.xml", "build.gradle", "build.gradle.kts"] {
                let p = m.join(f);
                if let Ok(md) = fs::metadata(&p) {
                    let t = md.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_millis());
                    b.push_str(&format!("{}{}{}\n", p.display(), md.len(), t));
                }
            }
        }
        if self.root.join("lib").is_dir() {
            b.push_str("lib");
        }
        text::hash_hex(&b)
    }

    fn lib_jars(&self) -> Vec<PathBuf> {
        fn walk(d: &Path, out: &mut Vec<PathBuf>) {
            let Ok(rd) = fs::read_dir(d) else { return };
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else if p.extension().map_or(false, |x| x == "jar") {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        for m in &self.modules {
            walk(&m.join("lib"), &mut out);
        }
        out
    }

    fn maven_classpath(&self, offline: bool) -> Option<Vec<PathBuf>> {
        let Some(mut cmd) = self.maven_command() else {
            log!("no Maven found (mvnw, ~/.m2/wrapper/dists or mvn on PATH)");
            return None;
        };
        if offline {
            cmd.arg("-o");
        }
        cmd.args(["-B", "-fae", "-Dstyle.color=never", "-DincludeScope=test", "-Dmdep.includeScope=test", "dependency:build-classpath"]);
        cmd.current_dir(&self.root).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        if let Some(j) = &self.jdk {
            cmd.env("JAVA_HOME", &j.home);
        }
        cmd.env("MAVEN_OPTS", "-XX:+UseSerialGC -XX:TieredStopAtLevel=1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        log!("running {:?}", cmd);
        let t0 = Instant::now();
        let mut child = cmd.spawn().ok()?;
        let out = child.stdout.take()?;
        let sep = if cfg!(windows) { ';' } else { ':' };
        let mut cp: Vec<PathBuf> = Vec::new();
        let mut seen = HashSet::new();
        let mut next = false;
        let mut errors = String::new();
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if next {
                next = false;
                if !line.starts_with('[') {
                    for p in line.split(sep).filter(|p| !p.trim().is_empty()) {
                        if seen.insert(p.trim().to_string()) {
                            cp.push(PathBuf::from(p.trim()));
                        }
                    }
                    continue;
                }
            }
            if line.contains("Dependencies classpath:") {
                next = true;
            }
            if line.contains("ERROR") {
                errors.push_str(&line);
                errors.push('\n');
            }
        }
        let status = child.wait().ok()?;
        log!("maven {}finished in {}ms, {status}, {} entries", if offline { "offline " } else { "" }, t0.elapsed().as_millis(), cp.len());
        if cp.is_empty() && !status.success() {
            log!("maven failed:\n{errors}");
            return None;
        }
        Some(cp.into_iter().filter(|p| p.exists()).collect())
    }

    fn maven_command(&self) -> Option<Command> {
        if cfg!(windows) {
            let w = self.root.join("mvnw.cmd");
            let cmd_of = |p: &Path| {
                let mut c = Command::new("cmd.exe");
                c.arg("/c").arg(p);
                c
            };
            if w.is_file() {
                return Some(cmd_of(&w));
            }
            // the wrapper unpacks Maven to dists/<name>-bin/<hash>/apache-maven-x/bin/mvn.cmd: depth 5
            if let Some(home) = env::var_os("USERPROFILE") {
                let dists = PathBuf::from(home).join(".m2").join("wrapper").join("dists");
                let mut found = Vec::new();
                find_file(&dists, "mvn.cmd", 5, &mut found);
                found.retain(|p| p.parent().and_then(|d| d.file_name()).map_or(false, |n| n == "bin"));
                found.sort_by_key(|p| version_key(&p.to_string_lossy()));
                if let Some(best) = found.last() {
                    return Some(cmd_of(best));
                }
            }
            if let Some(path) = env::var_os("PATH") {
                for d in env::split_paths(&path) {
                    let c = d.join("mvn.cmd");
                    if c.is_file() {
                        return Some(cmd_of(&c));
                    }
                }
            }
            return None;
        }
        let w = self.root.join("mvnw");
        if w.is_file() {
            let mut c = Command::new("sh");
            c.arg(w);
            return Some(c);
        }
        Some(Command::new("mvn"))
    }

    pub fn lombok_jar(&self) -> Option<&PathBuf> {
        self.classpath.iter().find(|p| {
            let n = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            n.starts_with("lombok-") && n.ends_with(".jar") && !n.starts_with("lombok-mapstruct")
        })
    }
}

fn find_file(dir: &Path, name: &str, depth: u32, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            if depth > 1 {
                find_file(&p, name, depth - 1, out);
            }
        } else if e.file_name() == name {
            out.push(p);
        }
    }
}

/// "apache-maven-3.9.16" sorts after "apache-maven-3.9.9".
fn version_key(s: &str) -> Vec<u32> {
    let mut best = Vec::new();
    for part in s.split(|c: char| !(c.is_ascii_digit() || c == '.')) {
        let nums: Vec<u32> = part.split('.').filter_map(|x| x.parse().ok()).collect();
        if nums.len() >= 3 {
            best = nums;
        }
    }
    best
}

// ------------------------------------------------------------------ JDK

/// The JDK whose ct.sym and src.zip describe the platform classes. Same search as the launcher.
pub fn find_jdk() -> Option<Jdk> {
    let mk = |home: PathBuf, version: u32| {
        let ct = home.join("lib").join("ct.sym");
        let src = home.join("lib").join("src.zip");
        Jdk { ct_sym: ct.is_file().then_some(ct), src_zip: src.is_file().then_some(src), home, version }
    };
    if let Some(h) = env::var_os("FJLS_JAVA_HOME") {
        return check(Path::new(&h)).map(|(h, v)| mk(h, v));
    }
    let mut roots = Vec::new();
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        roots.push(PathBuf::from(local).join("ai.l0ng.openidea").join("language-server-runtimes"));
    }
    if let Some(j) = newest_in(&roots) {
        return Some(mk(j.0, j.1));
    }
    if let Some(h) = env::var_os("JAVA_HOME") {
        if let Some((h, v)) = check(Path::new(&h)) {
            return Some(mk(h, v));
        }
    }
    let mut roots = Vec::new();
    if cfg!(windows) {
        for base in [env::var_os("ProgramFiles"), env::var_os("ProgramW6432")].into_iter().flatten() {
            for vendor in ["Java", "Eclipse Adoptium", "Microsoft", "Zulu", "Amazon Corretto", "BellSoft"] {
                roots.push(PathBuf::from(&base).join(vendor));
            }
        }
    } else {
        roots.push(PathBuf::from("/usr/lib/jvm"));
        roots.push(PathBuf::from("/Library/Java/JavaVirtualMachines"));
    }
    if let Some(home) = env::var_os("USERPROFILE").or_else(|| env::var_os("HOME")) {
        roots.push(PathBuf::from(home).join(".jdks"));
    }
    newest_in(&roots).map(|(h, v)| mk(h, v))
}

fn newest_in(roots: &[PathBuf]) -> Option<(PathBuf, u32)> {
    let mut best: Option<(PathBuf, u32)> = None;
    for root in roots {
        let Ok(rd) = fs::read_dir(root) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            for c in [p.clone(), p.join("Contents").join("Home")] {
                if let Some((h, v)) = check(&c) {
                    if best.as_ref().map_or(true, |(_, bv)| v > *bv) {
                        best = Some((h, v));
                    }
                }
            }
        }
    }
    best
}

/// A JDK with ct.sym (any JDK 9+); returns its feature version.
fn check(home: &Path) -> Option<(PathBuf, u32)> {
    let release = fs::read_to_string(home.join("release")).ok()?;
    let version = release.lines().find_map(|l| l.strip_prefix("JAVA_VERSION=")).map(|v| v.trim().trim_matches('"').to_string())?;
    let nums: Vec<u32> = version.split(|c: char| !c.is_ascii_digit()).filter_map(|s| s.parse().ok()).collect();
    let major = match nums.as_slice() {
        [1, m, ..] => *m,
        [m, ..] => *m,
        [] => 0,
    };
    (major >= 9 && home.join("lib").join("ct.sym").is_file()).then(|| (home.to_path_buf(), major))
}

/// The letter ct.sym uses for a release: 8, 9, A (10) ... P (25).
pub fn release_letter(r: u32) -> char {
    if r < 10 {
        char::from_digit(r, 10).unwrap_or('8')
    } else {
        (b'A' + (r - 10) as u8) as char
    }
}
