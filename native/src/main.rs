//! fast-java-ls (native): a Java language server without a JVM.

macro_rules! log {
    ($($t:tt)*) => { eprintln!("[fjls] {}", format!($($t)*)) };
}

mod analysis;
mod classfile;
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
        _ => server::run(),
    }
}
