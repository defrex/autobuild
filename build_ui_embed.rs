use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub struct GeneratedUiAssets {
    pub has_embedded_ui: bool,
    pub rerun_paths: Vec<String>,
    pub asset_keys: Vec<String>,
    pub rust_source: String,
}

/// Scans `<manifest_dir>/web/dist` and generates Rust source for compile-time
/// embedded SPA assets. Requires only stdlib so it works in `build.rs` with zero
/// extra build-dependencies and compiles cleanly without Node/npm.
pub fn generate_embedded_ui_assets(manifest_dir: &Path) -> Result<GeneratedUiAssets, String> {
    let mut rerun_paths = vec!["web/dist".to_string(), "web/dist/index.html".to_string()];

    let dist_dir = manifest_dir.join("web").join("dist");
    let index_path = dist_dir.join("index.html");

    let index_is_regular = fs::symlink_metadata(&index_path)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false);

    if !index_is_regular {
        let rust_source = String::from(
            "pub const HAS_EMBEDDED_UI: bool = false;\n\
             pub static EMBEDDED_UI_ASSETS: &[(&str, &[u8])] = &[];\n",
        );
        return Ok(GeneratedUiAssets {
            has_embedded_ui: false,
            rerun_paths,
            asset_keys: Vec::new(),
            rust_source,
        });
    }

    let canonical_dist = fs::canonicalize(&dist_dir)
        .map_err(|e| format!("failed to canonicalize {}: {e}", dist_dir.display()))?;
    let canonical_index = fs::canonicalize(&index_path)
        .map_err(|e| format!("failed to canonicalize {}: {e}", index_path.display()))?;
    if !canonical_index.starts_with(&canonical_dist) {
        let rust_source = String::from(
            "pub const HAS_EMBEDDED_UI: bool = false;\n\
             pub static EMBEDDED_UI_ASSETS: &[(&str, &[u8])] = &[];\n",
        );
        return Ok(GeneratedUiAssets {
            has_embedded_ui: false,
            rerun_paths,
            asset_keys: Vec::new(),
            rust_source,
        });
    }

    let mut files: Vec<(String, PathBuf)> = Vec::new();
    collect_dist_files(&canonical_dist, &dist_dir, "", &mut rerun_paths, &mut files)?;

    files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut rust_source = String::from(
        "pub const HAS_EMBEDDED_UI: bool = true;\n\
         pub static EMBEDDED_UI_ASSETS: &[(&str, &[u8])] = &[\n",
    );
    let mut asset_keys = Vec::with_capacity(files.len());
    for (key, abs_path) in &files {
        asset_keys.push(key.clone());
        let path_str = abs_path.to_str().ok_or_else(|| {
            format!(
                "non-UTF-8 path in web/dist is unsupported: {}",
                abs_path.display()
            )
        })?;
        rust_source.push_str(&format!("    ({key:?}, include_bytes!({path_str:?})),\n"));
    }
    rust_source.push_str("];\n");

    Ok(GeneratedUiAssets {
        has_embedded_ui: true,
        rerun_paths,
        asset_keys,
        rust_source,
    })
}

fn collect_dist_files(
    canonical_root: &Path,
    dir: &Path,
    rel_prefix: &str,
    rerun_paths: &mut Vec<String>,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), String> {
    let mut entries: Vec<_> = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory {}: {e}", dir.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to read entry in {}: {e}", dir.display()))?;
    entries.sort_by_key(|e| e.file_name());

    for entry in entries {
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)
            .map_err(|e| format!("failed to stat {}: {e}", path.display()))?;
        let ft = meta.file_type();
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let rel_key = if rel_prefix.is_empty() {
            name_str.to_string()
        } else {
            format!("{rel_prefix}/{name_str}")
        };
        let rerun_rel = format!("web/dist/{rel_key}");

        if ft.is_dir() {
            let canonical_dir = fs::canonicalize(&path)
                .map_err(|e| format!("failed to canonicalize {}: {e}", path.display()))?;
            if !canonical_dir.starts_with(canonical_root) {
                continue;
            }
            rerun_paths.push(rerun_rel);
            collect_dist_files(canonical_root, &path, &rel_key, rerun_paths, out)?;
        } else if ft.is_file() {
            let canonical_file = fs::canonicalize(&path)
                .map_err(|e| format!("failed to canonicalize {}: {e}", path.display()))?;
            if !canonical_file.starts_with(canonical_root) {
                continue;
            }
            if rerun_rel != "web/dist/index.html" {
                rerun_paths.push(rerun_rel);
            }
            out.push((rel_key, canonical_file));
        }
    }

    Ok(())
}
