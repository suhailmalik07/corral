//! Store tests: migration, constraints, JSON validation, and round-trips.

mod common;

use std::collections::BTreeMap;

use corral::error::ControlError;
use corral::store::Store;

use common::{config, engine, temp_db};

#[test]
fn migration_is_idempotent() {
    let db = temp_db("migrate");
    {
        let s = Store::open(&db).unwrap();
        assert!(s.list_engines().unwrap().is_empty());
        assert!(s.list_configs().unwrap().is_empty());
    }
    // Opening again (same file) must not re-run or error.
    {
        let s = Store::open(&db).unwrap();
        s.list_engines().unwrap();
        s.list_configs().unwrap();
    }
}

#[test]
fn config_requires_existing_engine() {
    let s = Store::open(&temp_db("fk")).unwrap();
    let c = config("c", 999, "/tmp/x.gguf", 18090);
    let err = s.save_config(&c).unwrap_err();
    assert!(matches!(err, ControlError::NotFound(_)), "got {err:?}");
}

#[test]
fn engine_and_config_roundtrip() {
    let s = Store::open(&temp_db("rt")).unwrap();

    let mut e = engine("e1", "/bin/true");
    e.base_args = vec!["--foo".into(), "--bar".into()];
    e.notes = Some("a note".into());
    let eid = s.upsert_engine(&e).unwrap();
    e.id = Some(eid);

    let got = s.get_engine(eid).unwrap();
    assert_eq!(got.name, "e1");
    assert_eq!(got.base_args, vec!["--foo", "--bar"]);
    assert_eq!(got.notes.as_deref(), Some("a note"));

    // Update by id.
    e.program = "/bin/false".into();
    s.upsert_engine(&e).unwrap();
    assert_eq!(s.get_engine(eid).unwrap().program, "/bin/false");

    // Config save, update, read back.
    let mut c = config("c1", eid, "/tmp/m.gguf", 18090);
    c.ctx = Some(204800);
    c.extra_args = vec!["--effort".into(), "high".into()];
    c.env = BTreeMap::from([("A".to_string(), "1".to_string())]);
    let cid = s.save_config(&c).unwrap();
    c.id = Some(cid);
    c.port = 18091;
    s.save_config(&c).unwrap();

    let got = s.get_config(cid).unwrap();
    assert_eq!(got.port, 18091);
    assert_eq!(got.ctx, Some(204800));
    assert_eq!(got.extra_args, vec!["--effort", "high"]);
    assert_eq!(got.env.get("A").map(String::as_str), Some("1"));

    // Deletes.
    s.delete_config(cid).unwrap();
    assert!(matches!(s.get_config(cid), Err(ControlError::NotFound(_))));
    s.delete_engine(eid).unwrap();
    assert!(matches!(s.get_engine(eid), Err(ControlError::NotFound(_))));
}

#[test]
fn delete_engine_restricted_by_config() {
    let s = Store::open(&temp_db("restrict")).unwrap();
    let eid = s.upsert_engine(&engine("e", "/bin/true")).unwrap();
    s.save_config(&config("c", eid, "/tmp/m.gguf", 18090))
        .unwrap();
    let err = s.delete_engine(eid).unwrap_err();
    assert!(matches!(err, ControlError::Invalid(_)), "got {err:?}");
}

#[test]
fn port_validation() {
    let s = Store::open(&temp_db("port")).unwrap();
    let eid = s.upsert_engine(&engine("e", "/bin/true")).unwrap();

    let err = s
        .save_config(&config("zero", eid, "/tmp/m", 0))
        .unwrap_err();
    assert!(matches!(err, ControlError::Invalid(_)));

    // 8090 is the ie-sidecar proxy port.
    let err = s
        .save_config(&config("proxy", eid, "/tmp/m", 8090))
        .unwrap_err();
    assert!(matches!(err, ControlError::Invalid(_)));
}

#[test]
fn settings_roundtrip() {
    let s = Store::open(&temp_db("settings")).unwrap();
    assert_eq!(s.get_setting("k").unwrap(), None);
    s.set_setting("k", "v1").unwrap();
    assert_eq!(s.get_setting("k").unwrap().as_deref(), Some("v1"));
    s.set_setting("k", "v2").unwrap();
    assert_eq!(s.get_setting("k").unwrap().as_deref(), Some("v2"));
}

#[test]
fn active_and_recent_runs() {
    let s = Store::open(&temp_db("runs")).unwrap();
    let eid = s.upsert_engine(&engine("e", "/bin/true")).unwrap();
    let cid = s.save_config(&config("c", eid, "/tmp/m", 18090)).unwrap();

    let mk = |pid: u32, status: &str| corral::store::Run {
        id: None,
        config_id: cid,
        kind: corral::store::RUN_KIND_ENGINE.to_string(),
        pid,
        pgid: Some(pid),
        start_ticks: Some(100),
        status: status.to_string(),
        log_path: None,
        started_at: 0,
        stopped_at: None,
        exit_note: None,
    };

    assert!(s.active_run().unwrap().is_none());

    let r1 = s.insert_run(&mk(1111, "starting")).unwrap();
    let r2 = s.insert_run(&mk(2222, "starting")).unwrap();

    let active = s.active_run().unwrap().unwrap();
    assert_eq!(active.id, Some(r2)); // newest first

    s.finish_run(r2, "ready", None).unwrap();
    let active = s.active_run().unwrap().unwrap();
    assert_eq!(active.id, Some(r2));
    assert_eq!(active.status, "ready");
    // A live run is not finished: `stopped_at` must stay unset.
    assert_eq!(active.stopped_at, None, "ready run must not look stopped");

    s.finish_run(r2, "stopped", Some("done")).unwrap();
    let done = s.recent_runs(1).unwrap().pop().unwrap();
    assert!(done.stopped_at.is_some(), "stopped run needs a timestamp");
    // Only r1 remains active.
    let active = s.active_run().unwrap().unwrap();
    assert_eq!(active.id, Some(r1));

    let recent = s.recent_runs(10).unwrap();
    assert_eq!(recent.len(), 2);
    assert_eq!(recent[0].id, Some(r2));
    assert_eq!(recent[0].status, "stopped");
}
