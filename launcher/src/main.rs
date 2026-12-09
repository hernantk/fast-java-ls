//! Launcher for fast-java-ls.
//!
//! Finds a JDK 21 or newer that has the javac module, then runs
//! `java <flags> -jar fast-java-ls.jar` with the editor's stdin/stdout, so the
//! editor talks LSP to the Java process directly. Exits with the server's exit code.
//!
//! JDK search order:
//!   1. FJLS_JAVA_HOME
//!   2. the newest JDK under %LOCALAPPDATA%\ai.l0ng.openidea\language-server-runtimes
//!   3. JAVA_HOME
//!   4. the newest JDK under C:\Program Files\{Java,Eclipse Adoptium,Microsoft,Zulu,Amazon Corretto}
//!      and ~/.jdks
//!
//! The jar is looked up next to this executable, then in ../server/build (development tree).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{exit, Command};

const MIN_JAVA: u32 = 21;
const JAR: &str = "fast-java-ls.jar";

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.iter().any(|a| a == "--launcher-info") {
        info();
        return;
    }
    let jar = match find_jar() {
        Some(j) => j,
        None => fail(&format!("{JAR} not found next to the launcher")),
    };
    let (home, version) = match find_jdk() {
        Some(j) => j,
        None => fail(&format!(
            "no JDK {MIN_JAVA}+ with the jdk.compiler module found; set FJLS_JAVA_HOME"
        )),
    };
    let java = home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });

    let mut cmd = Command::new(&java);
    // JVM log lines default to stdout, which carries the LSP stream: send them to stderr.
    cmd.arg("-Xlog:disable").arg("-Xlog:all=warning:stderr");
    if let Some(dir) = cache_dir() {
        if fs::create_dir_all(&dir).is_ok() {
            // Class data sharing archive: created on the first run, then ~30% faster startup.
            let name = format!("fjls-{}-{}.jsa", version.replace(['.', '+'], "_"), jar_stamp(&jar));
            // archives of older jars or JDKs are never used again
            if let Ok(entries) = fs::read_dir(&dir) {
                for e in entries.flatten() {
                    let n = e.file_name().to_string_lossy().into_owned();
                    if n.starts_with("fjls-") && n.ends_with(".jsa") && n != name {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
            let jsa = dir.join(name);
            cmd.arg(format!("-XX:SharedArchiveFile={}", jsa.display()));
            cmd.arg("-XX:+AutoCreateSharedArchive");
        }
    }
    // The javac internals the server uses are opened by the jar manifest (Add-Exports):
    // on the command line they would turn off CDS's archived module graph.
    if major(&version) >= 23 {
        cmd.arg("--sun-misc-unsafe-memory-access=allow");
    }
    cmd.args([
        "-Xss4m",
        // Memory: the heap shrinks after the idle full GC the server runs (free ratios) and
        // G1's periodic GC is a backstop. C1 only: the C2 compiler costs hundreds of MB during
        // the project build, for no measurable gain in latency (javac work is short).
        "-XX:+UseG1GC",
        "-XX:MinHeapFreeRatio=10",
        "-XX:MaxHeapFreeRatio=30",
        "-XX:G1PeriodicGCInterval=60000",
        "-XX:TieredStopAtLevel=1",
        "-Dfile.encoding=UTF-8",
        "-Dstdout.encoding=UTF-8",
        "-Dstderr.encoding=UTF-8",
    ]);
    if let Ok(extra) = env::var("FJLS_JAVA_OPTS") {
        cmd.args(extra.split_whitespace());
    }
    cmd.arg("-jar").arg(&jar).args(&args);

    match cmd.status() {
        Ok(status) => exit(status.code().unwrap_or(1)),
        Err(e) => fail(&format!("cannot start {}: {e}", java.display())),
    }
}

fn fail(msg: &str) -> ! {
    eprintln!("fast-java-ls: {msg}");
    exit(2);
}

fn info() {
    println!("jar: {:?}", find_jar());
    println!("jdk: {:?}", find_jdk());
    println!("cache: {:?}", cache_dir());
}

fn exe_dir() -> Option<PathBuf> {
    env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn find_jar() -> Option<PathBuf> {
    let dir = exe_dir()?;
    [dir.join(JAR), dir.join("..").join("..").join("..").join("server").join("build").join(JAR)]
        .into_iter()
        .find(|p| p.is_file())
}

/// Changes when the jar is replaced, so a stale CDS archive is never reused.
fn jar_stamp(jar: &Path) -> String {
    fs::metadata(jar)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| format!("{:x}", d.as_secs()))
        .unwrap_or_else(|| "0".into())
}

fn cache_dir() -> Option<PathBuf> {
    if let Ok(c) = env::var("FJLS_CACHE") {
        return Some(PathBuf::from(c));
    }
    if cfg!(windows) {
        env::var_os("LOCALAPPDATA").map(|d| PathBuf::from(d).join("fast-java-ls"))
    } else {
        env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
            .map(|d| d.join("fast-java-ls"))
    }
}

/// Returns the JDK home and its version string ("25.0.5").
fn find_jdk() -> Option<(PathBuf, String)> {
    if let Some(h) = env::var_os("FJLS_JAVA_HOME") {
        return check(Path::new(&h));
    }
    if let Some(local) = env::var_os("LOCALAPPDATA") {
        let runtimes = PathBuf::from(local).join("ai.l0ng.openidea").join("language-server-runtimes");
        if let Some(j) = newest_in(&[runtimes]) {
            return Some(j);
        }
    }
    if let Some(h) = env::var_os("JAVA_HOME") {
        if let Some(j) = check(Path::new(&h)) {
            return Some(j);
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
    newest_in(&roots)
}

fn newest_in(roots: &[PathBuf]) -> Option<(PathBuf, String)> {
    let mut best: Option<(PathBuf, String)> = None;
    for root in roots {
        let Ok(entries) = fs::read_dir(root) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            // macOS layout: <jdk>/Contents/Home
            let candidates = [p.clone(), p.join("Contents").join("Home")];
            for c in candidates {
                if let Some((h, v)) = check(&c) {
                    if best.as_ref().map_or(true, |(_, bv)| newer(&v, bv)) {
                        best = Some((h, v));
                    }
                }
            }
        }
    }
    best
}

/// A usable JDK: `release` says version >= MIN_JAVA and lists jdk.compiler.
fn check(home: &Path) -> Option<(PathBuf, String)> {
    let release = fs::read_to_string(home.join("release")).ok()?;
    let field = |name: &str| -> Option<String> {
        release.lines().find_map(|l| {
            let v = l.strip_prefix(name)?.strip_prefix('=')?;
            Some(v.trim().trim_matches('"').to_string())
        })
    };
    let version = field("JAVA_VERSION")?;
    if major(&version) < MIN_JAVA {
        return None;
    }
    if let Some(modules) = field("MODULES") {
        if !modules.split_whitespace().any(|m| m == "jdk.compiler") {
            return None;
        }
    }
    let java = home.join("bin").join(if cfg!(windows) { "java.exe" } else { "java" });
    java.is_file().then(|| (home.to_path_buf(), version))
}

fn parts(v: &str) -> Vec<u32> {
    v.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok()).collect()
}

fn major(v: &str) -> u32 {
    let p = parts(v);
    match p.as_slice() {
        [1, m, ..] => *m, // 1.8
        [m, ..] => *m,
        [] => 0,
    }
}

fn newer(a: &str, b: &str) -> bool {
    parts(a) > parts(b)
}
