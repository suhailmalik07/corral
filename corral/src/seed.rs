//! One-shot stack seeding: launcher-script engines and the four template
//! configs that mirror `model.sh`'s per-model launch branches.
//!
//! Seeding is idempotent by name and never clobbers user edits: an existing
//! engine or config is left untouched. The five engine build outputs are seeded
//! separately by [`crate::discover::seed_engines`], which [`seed_stack`] calls.

use std::path::Path;

use crate::discover::seed_engines;
use crate::error::ControlError;
use crate::store::{Config, Engine, Store, DEFAULT_PORT};

/// How many rows each part of [`seed_stack`] added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeedReport {
    /// Engine build outputs added (from [`seed_engines`]).
    pub engines_added: usize,
    /// Launcher-script engines added.
    pub launchers_added: usize,
    /// Template configs added.
    pub configs_added: usize,
}

/// The launcher scripts, as `(engine name, path relative to the root)`.
///
/// These are the programs `model.sh` `exec`s per model; the template configs
/// launch them directly (they do their own `cd`, so no `workdir` is needed).
const LAUNCHERS: &[(&str, &str)] = &[
    ("serve-bonsai", "serve-bonsai.sh"),
    ("serve-qwen38-llama", "serve-qwen38-llama.sh"),
    ("serve-inkling2", "rdna4-amd-infer/serve-inkling2.sh"),
    ("serve-qwen38-ie", "rdna4-amd-infer/serve-qwen38.sh"),
];

/// The four template configs, as
/// `(name, launcher engine, template, ctx, proxy effort)`.
const CONFIG_SEEDS: &[(&str, &str, &[&str], i64, &str)] = &[
    (
        "inkling-200k",
        "serve-inkling2",
        &["--port", "{port}", "--no-dspark"],
        204800,
        "high",
    ),
    (
        "qwen38-200k",
        "serve-qwen38-llama",
        &["--port", "{port}"],
        204800,
        "medium",
    ),
    (
        "bonsai-128k",
        "serve-bonsai",
        &["--port", "{port}"],
        131072,
        "medium",
    ),
    (
        "qwen38ie-legacy",
        "serve-qwen38-ie",
        &["--port", "{port}"],
        204800,
        "medium",
    ),
];

/// Seed engines, launcher engines, and the four template configs. Idempotent by
/// name; existing rows are never overwritten.
pub fn seed_stack(store: &Store, root: &Path) -> Result<SeedReport, ControlError> {
    let engines_added = seed_engines(store, root)?;
    let launchers_added = seed_launchers(store, root)?;
    let configs_added = seed_configs(store, root)?;
    Ok(SeedReport {
        engines_added,
        launchers_added,
        configs_added,
    })
}

/// Ensure the launcher-script engines exist (by name).
fn seed_launchers(store: &Store, root: &Path) -> Result<usize, ControlError> {
    let mut added = 0;
    for (name, rel) in LAUNCHERS {
        if store.get_engine_by_name(name)?.is_none() {
            let engine = Engine {
                id: None,
                name: (*name).to_string(),
                program: root.join(rel).to_string_lossy().into_owned(),
                workdir: None,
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

/// Ensure the four template configs exist (by name), extracting the
/// informational `model_path` from the launcher script.
fn seed_configs(store: &Store, root: &Path) -> Result<usize, ControlError> {
    let mut added = 0;
    for (name, launcher, template, ctx, effort) in CONFIG_SEEDS {
        if store.get_config_by_name(name)?.is_some() {
            continue;
        }
        let engine = store
            .get_engine_by_name(launcher)?
            .ok_or_else(|| ControlError::NotFound(format!("launcher engine {launcher}")))?;
        let engine_id = engine.id.ok_or_else(|| {
            ControlError::Invalid(format!("launcher engine {launcher} has no id"))
        })?;
        let model_path = launcher_model(store, root, launcher);

        let config = Config {
            id: None,
            name: (*name).to_string(),
            engine_id,
            model_path,
            ctx: Some(*ctx),
            port: DEFAULT_PORT,
            extra_args: Vec::new(),
            env: std::collections::BTreeMap::new(),
            arg_template: Some(template.iter().map(|s| s.to_string()).collect()),
            workdir: None,
            proxy_effort: Some((*effort).to_string()),
            created_at: 0,
            updated_at: 0,
        };
        store.save_config(&config)?;
        added += 1;
    }
    Ok(added)
}

/// The first `*.gguf` path mentioned in a launcher script, as written (relative
/// to the script's own directory). Empty string when none is found.
fn launcher_model(store: &Store, root: &Path, launcher: &str) -> String {
    let engine = store.get_engine_by_name(launcher).ok().flatten();
    let path = match engine {
        Some(e) => Path::new(&e.program).to_path_buf(),
        None => root.join(
            LAUNCHERS
                .iter()
                .find(|(n, _)| *n == launcher)
                .map(|(_, rel)| *rel)
                .unwrap_or(""),
        ),
    };
    std::fs::read_to_string(&path)
        .ok()
        .as_deref()
        .and_then(first_gguf)
        .unwrap_or_default()
}

/// Extract the first `*.gguf` path token from a launcher script's text.
pub fn first_gguf(text: &str) -> Option<String> {
    let mut s = text;
    while let Some(end_idx) = s.find(".gguf") {
        let end = end_idx + ".gguf".len();
        let head = &s[..end];
        // Walk back to the start of the path token (stop at whitespace, quotes,
        // `$`, `{`, `=`, `:` — which also strips a `${MODEL:-…}` shell default).
        let start = head
            .rfind(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '$' | '{' | '=' | ':')
            })
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = head[start..end]
            .trim_matches(|c: char| matches!(c, '"' | '\'' | '`'))
            .trim_start_matches('-'); // `${MODEL:-…}` leaves the dash behind
        if !token.is_empty() && token.contains('/') {
            return Some(token.to_string());
        }
        s = &s[end..];
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_first_gguf_from_model_default() {
        let text = "MODEL=${MODEL:-models/Inkling-2-Mini-AD-IQ3_XXS.gguf}\n\
                    for f in models/DSpark/Inkling-2-Mini-DSpark-Q4_K.gguf; do :; done";
        assert_eq!(
            first_gguf(text).as_deref(),
            Some("models/Inkling-2-Mini-AD-IQ3_XXS.gguf")
        );
    }

    #[test]
    fn extracts_nested_gguf_path() {
        let text = "MODEL=${MODEL:-models/bonsai/Ternary-Bonsai-2.5-27B-PQ2_0-mtp.gguf}";
        assert_eq!(
            first_gguf(text).as_deref(),
            Some("models/bonsai/Ternary-Bonsai-2.5-27B-PQ2_0-mtp.gguf")
        );
    }

    #[test]
    fn no_gguf_returns_none() {
        assert_eq!(first_gguf("no models here"), None);
    }
}
