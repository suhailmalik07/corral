//! Shared helpers for the integration tests.
//!
//! Each integration test file is its own crate and pulls in only the helpers it
//! needs, so the rest would read as dead code there.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::PathBuf;

use corral::store::{Config, Engine};

/// A fresh, unique scratch directory under the system temp dir.
pub fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("corral-test-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A scratch database path.
pub fn temp_db(tag: &str) -> PathBuf {
    temp_dir(tag).join("test.db")
}

/// A minimal engine row.
pub fn engine(name: &str, program: &str) -> Engine {
    Engine {
        id: None,
        name: name.to_string(),
        program: program.to_string(),
        workdir: None,
        base_args: Vec::new(),
        health_path: "/health".to_string(),
        notes: None,
        created_at: 0,
        updated_at: 0,
    }
}

/// A minimal config row.
pub fn config(name: &str, engine_id: i64, model_path: &str, port: u16) -> Config {
    Config {
        id: None,
        name: name.to_string(),
        engine_id,
        model_path: model_path.to_string(),
        ctx: None,
        port,
        extra_args: Vec::new(),
        env: BTreeMap::new(),
        arg_template: None,
        workdir: None,
        proxy_effort: None,
        created_at: 0,
        updated_at: 0,
    }
}
