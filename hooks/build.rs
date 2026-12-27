//! Compiles every `src/*.rs` file (except lib.rs) in as a module and
//! generates the `register` function that calls each one's: drop a file in,
//! rebuild, done.

use std::fmt::Write;
use std::path::Path;
use std::{env, fs, io};

fn main() -> io::Result<()> {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");

    let root = env::var("CARGO_MANIFEST_DIR").map_err(io::Error::other)?;
    let mut files = Vec::new();
    for entry in fs::read_dir(Path::new(&root).join("src"))? {
        let path = entry?.path();
        if path.extension().is_some_and(|e| e == "rs") && path.file_name().is_some_and(|n| n != "lib.rs") {
            files.push(path);
        }
    }
    files.sort();

    let mut mods = String::new();
    let mut calls = String::new();
    for path in &files {
        let name = module_name(&path.file_stem().unwrap_or_default().to_string_lossy());
        _ = writeln!(mods, "#[path = {path:?}]\nmod {name};");
        _ = writeln!(calls, "    {name}::register(r);");
    }
    // Without any file the parameter is unused.
    let code = format!(
        "{mods}\n/// Registers the custom code of every file in `hooks/src/`.\n\
         pub fn register(r: &mut gqlgate::Registry) {{\n    _ = &r;\n{calls}}}\n"
    );
    fs::write(Path::new(&env::var("OUT_DIR").map_err(io::Error::other)?).join("hooks.rs"), code)
}

/// `my-hook.rs` becomes `my_hook`; a raw identifier, as a file may well be
/// called `type.rs`.
fn module_name(stem: &str) -> String {
    let mut name: String = stem.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '_' }).collect();
    if name.starts_with(|c: char| c.is_ascii_digit()) {
        name.insert(0, '_');
    }
    format!("r#{name}")
}
