//! Discovery of the known engine build outputs and one-shot registry seeding.

use std::path::{Path, PathBuf};

use crate::error::ControlError;
use crate::store::{Engine, Store};

/// One known build output, with whether it currently exists on disk.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DiscoveredEngine {
    /// Registry name (checkout basename, or `ie-serve` for the custom server).
    pub name: String,
    /// Absolute path to the program.
    pub program: PathBuf,
    /// Whether the file exists right now.
    pub exists: bool,
    /// Last-modified time in Unix seconds, if the file exists.
    pub mtime: Option<i64>,
}

/// The five known build outputs, as `(name, program relative to the root)`.
const KNOWN_ENGINES: &[(&str, &str)] = &[
    ("llama.cpp", "llama.cpp/build/bin/llama-server"),
    ("llama.cpp-prism", "llama.cpp-prism/build/bin/llama-server"),
    (
        "llama.cpp-sensenova",
        "llama.cpp-sensenova/build/bin/llama-server",
    ),
    (
        "llama.cpp-kvstream",
        "llama.cpp-kvstream/build/bin/llama-server",
    ),
    ("ie-serve", "rdna4-amd-infer/engine/build/ie-serve"),
];

/// Scan `root` for the known engine binaries.
///
/// A missing build output simply reports `exists == false`; the absence of
/// `build/bin/llama-cli` (present in some checkouts, absent in others) is never
/// an error because discovery only looks for `llama-server` / `ie-serve`.
pub fn discover_engines(root: &Path) -> Vec<DiscoveredEngine> {
    // Resolve symlinks where possible so the reported path is stable/absolute.
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    KNOWN_ENGINES
        .iter()
        .map(|(name, rel)| {
            let program = root.join(rel);
            let exists = program.is_file();
            let mtime = if exists {
                std::fs::metadata(&program)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
            } else {
                None
            };
            DiscoveredEngine {
                name: (*name).to_string(),
                program,
                exists,
                mtime,
            }
        })
        .collect()
}

/// Seed the store with the discovered engines that are not yet registered.
///
/// Only missing engines are inserted (matched by name), so user edits to an
/// existing engine's `program`/`base_args` are never clobbered. Base args are
/// empty for every engine — flags live in the configs. Returns how many engines
/// were added.
pub fn seed_engines(store: &Store, root: &Path) -> Result<usize, ControlError> {
    let mut added = 0;
    for d in discover_engines(root) {
        if store.get_engine_by_name(&d.name)?.is_none() {
            let engine = Engine {
                id: None,
                name: d.name,
                program: d.program.to_string_lossy().into_owned(),
                workdir: None,
                base_args: Vec::new(),
                health_path: "/health".to_string(),
                notes: None,
                created_at: 0,
                updated_at: 0,
            };
            store.upsert_engine(&engine)?;
            added += 1;
        }
    }
    Ok(added)
}
