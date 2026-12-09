//! fast-java-ls (native): a Java language server without a JVM.

macro_rules! log {
    ($($t:tt)*) => { eprintln!("[fjls] {}", format!($($t)*)) };
}

mod analysis;
mod check;
mod classfile;
mod fast;
mod features;
mod index;
mod model;
mod project;
mod server;
mod syntax;
mod text;
mod zip;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(|s| s.as_str()) {
        Some("--version") => println!("fast-java-ls {}", env!("CARGO_PKG_VERSION")),
        Some("--dump") => dump(&args[2]),
        _ => server::run(),
    }
}

/// Prints a file's syntax tree (for development).
fn dump(path: &str) {
    let src = std::fs::read_to_string(path).unwrap_or_default();
    let t = syntax::parse(&src);
    fn walk(n: tree_sitter::Node, src: &str, d: usize, f: Option<&str>) {
        let txt: String = syntax::text(n, src).chars().take(40).collect::<String>().replace('\n', " ");
        println!("{}{}{} {:?}", "  ".repeat(d), f.map(|f| format!("{f}: ")).unwrap_or_default(), n.kind(), txt);
        let mut c = n.walk();
        for (i, ch) in n.children(&mut c).enumerate() {
            if ch.is_named() {
                walk(ch, src, d + 1, n.field_name_for_child(i as u32));
            }
        }
    }
    walk(t.root_node(), &src, 0, None);
}
