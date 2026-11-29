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

/// The five known build outputs, as `(name, candidate paths relative to the
/// root, in preference order)`. The first candidate that exists on disk wins;
/// if none exists the preferred (first) path is reported with `exists == false`.
///
/// `llama.cpp-kvstream` prefers its ROCm build (`build-rocm/bin/llama-server`)
/// and falls back to the stock `build/bin`; `llama.cpp-prism` is what
/// `serve-bonsai.sh` actually runs (`build/bin/llama-server`).
const KNOWN_ENGINES: &[(&str, &[&str])] = &[
    ("llama.cpp", &["llama.cpp/build/bin/llama-server"]),
    (
        "llama.cpp-prism",
        &["llama.cpp-prism/build/bin/llama-server"],
    ),
    (
        "llama.cpp-sensenova",
        &["llama.cpp-sensenova/build/bin/llama-server"],
    ),
    (
        "llama.cpp-kvstream",
        &[
            "llama.cpp-kvstream/build-rocm/bin/llama-server",
            "llama.cpp-kvstream/build/bin/llama-server",
        ],
    ),
    ("ie-serve", &["rdna4-amd-infer/engine/build/ie-serve"]),
];

/// The working directory each engine is launched from (`None` means the parent
/// process's cwd). `ie-serve` resolves its shortlist/data files relative to the
/// `rdna4-amd-infer` checkout, so it must run there when launched directly.
fn engine_workdir(name: &str, root: &Path) -> Option<PathBuf> {
    match name {
        "ie-serve" => Some(root.join("rdna4-amd-infer")),
        _ => None,
    }
}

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
        .map(|(name, rels)| {
            // First candidate that exists, else the preferred path.
            let chosen = rels
                .iter()
                .map(|rel| root.join(rel))
                .find(|p| p.is_file())
                .unwrap_or_else(|| root.join(rels[0]));
            let exists = chosen.is_file();
            let mtime = if exists {
                std::fs::metadata(&chosen)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
            } else {
                None
            };
            DiscoveredEngine {
                name: (*name).to_string(),
                program: chosen,
                exists,
                mtime,
            }
        })
        .collect()
}

/// Seed the store with the discovered engines that are not yet registered.
///
/// Only missing engines are inserted (matched by name), so user edits to an
/// existing engine's `program`/`base_args`/`workdir` are never clobbered. Base
/// args are empty for every engine — flags live in the configs. Returns how
/// many engines were added.
pub fn seed_engines(store: &Store, root: &Path) -> Result<usize, ControlError> {
    let mut added = 0;
    for d in discover_engines(root) {
        if store.get_engine_by_name(&d.name)?.is_none() {
            let workdir = engine_workdir(&d.name, root).map(|p| p.to_string_lossy().into_owned());
            let engine = Engine {
                id: None,
                name: d.name,
                program: d.program.to_string_lossy().into_owned(),
                workdir,
                base_args: Vec::new(),
                health_path: "/v1/models".to_string(),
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
