//! The build script of every crate with a module: it embeds each message
//! catalogue in the crate's `i18n/` folder (`de.json`, `fr.json`, any
//! `<locale>.json`), for `erpcraft_kernel::catalogues!()`. A new language
//! is a new file there; nothing in the code names it. Crates name this
//! file as their `build` in Cargo.toml.

use std::path::PathBuf;

fn main() {
    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let dir = root.join("i18n");
    // A file added to the folder, or changed in it, embeds it again.
    println!("cargo:rerun-if-changed={}", dir.display());
    let mut found: Vec<(String, PathBuf)> = std::fs::read_dir(&dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .filter_map(|path| {
            let locale = path.file_stem()?.to_str()?.to_owned();
            let valid = !locale.is_empty()
                && locale != "en"
                && locale
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-');
            valid.then_some((locale, path))
        })
        .collect();
    found.sort();
    let mut out = String::from("&[\n");
    for (locale, path) in found {
        out.push_str(&format!(
            "    ({locale:?}, include_str!({:?})),\n",
            path.display().to_string()
        ));
    }
    out.push(']');
    let target = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("catalogues.rs");
    std::fs::write(target, out).expect("writing the embedded catalogues");
}
