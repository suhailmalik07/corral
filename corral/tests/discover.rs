//! Discovery and seeding tests (no GPU, no real model).

mod common;

use std::path::PathBuf;

use corral::discover::{discover_engines, seed_engines};
use corral::store::Store;

use common::temp_dir;

const KNOWN: [&str; 5] = [
    "llama.cpp/build/bin/llama-server",
    "llama.cpp-prism/build/bin/llama-server",
    "llama.cpp-sensenova/build/bin/llama-server",
    "llama.cpp-kvstream/build/bin/llama-server",
    "rdna4-amd-infer/engine/build/ie-serve",
];

/// Create a fake project root containing all five known build outputs.
fn make_root(tag: &str) -> PathBuf {
    let root = temp_dir(tag);
    for rel in KNOWN {
        let p = root.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, "x").unwrap();
    }
    root
}

#[test]
fn discover_returns_all_five_with_mtime() {
    let root = make_root("discover");
    let found = discover_engines(&root);
    assert_eq!(found.len(), 5);
    for d in &found {
        assert!(d.exists, "{} should exist", d.name);
        assert!(d.mtime.is_some(), "{} should have an mtime", d.name);
        assert!(
            d.program.is_absolute(),
            "{} program should be absolute",
            d.name
        );
    }
    // Names are stable.
    let names: Vec<&str> = found.iter().map(|d| d.name.as_str()).collect();
    assert!(names.contains(&"ie-serve"));
    assert!(names.contains(&"llama.cpp-kvstream"));
}

#[test]
fn discover_marks_missing() {
    let root = temp_dir("discover-miss");
    std::fs::create_dir_all(root.join("llama.cpp/build/bin")).unwrap();
    std::fs::write(root.join("llama.cpp/build/bin/llama-server"), "x").unwrap();
    // Every other engine is missing (never created).

    let found = discover_engines(&root);
    let llama = found.iter().find(|d| d.name == "llama.cpp").unwrap();
    assert!(llama.exists);
    assert!(llama.mtime.is_some());

    let prism = found.iter().find(|d| d.name == "llama.cpp-prism").unwrap();
    assert!(!prism.exists);
    assert!(prism.mtime.is_none());
}

#[test]
fn seed_adds_but_does_not_clobber() {
    let root = make_root("seed");
    let db = root.join("seed.db");
    let store = Store::open(&db).unwrap();

    assert_eq!(seed_engines(&store, &root).unwrap(), 5);
    assert_eq!(store.list_engines().unwrap().len(), 5);

    // Seeding again adds nothing.
    assert_eq!(seed_engines(&store, &root).unwrap(), 0);

    // A user edit to `program` survives a re-seed.
    let mut ie = store.get_engine_by_name("ie-serve").unwrap().unwrap();
    ie.program = "/custom/ie-serve".into();
    store.upsert_engine(&ie).unwrap();

    assert_eq!(seed_engines(&store, &root).unwrap(), 0);
    assert_eq!(
        store
            .get_engine_by_name("ie-serve")
            .unwrap()
            .unwrap()
            .program,
        "/custom/ie-serve"
    );

    // And the seeded base_args are empty (flags live in configs).
    let llama = store.get_engine_by_name("llama.cpp").unwrap().unwrap();
    assert!(llama.base_args.is_empty());
    assert_eq!(llama.health_path, "/v1/models");
}

#[test]
fn seed_is_independent_of_program_existence() {
    // Discovery seeds even missing build outputs, so the registry knows about
    // every checkout (the CLI then marks them MISSING).
    let root = temp_dir("seed-empty");
    let store = Store::open(&root.join("s.db")).unwrap();
    assert_eq!(seed_engines(&store, &root).unwrap(), 5);
    assert_eq!(store.list_engines().unwrap().len(), 5);
}
