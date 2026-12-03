use std::env;
use std::fs;
use std::path::PathBuf;

mod build_ui_embed;

fn main() {
    let manifest_dir =
        PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR not set"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set"));

    let generated = build_ui_embed::generate_embedded_ui_assets(&manifest_dir)
        .unwrap_or_else(|e| panic!("failed to generate embedded UI assets: {e}"));

    for path in &generated.rerun_paths {
        println!("cargo:rerun-if-changed={path}");
    }

    let out_path = out_dir.join("embedded_ui_assets.rs");
    fs::write(&out_path, generated.rust_source).unwrap_or_else(|e| {
        panic!("failed to write {}: {e}", out_path.display());
    });
}
