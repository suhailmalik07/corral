//! Supervisor tests: arg building, port-busy refusal, load/unload against a
//! fake engine, timeout, and pid-identity. No GPU, no real model.

mod common;

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::time::Duration;

use corral::error::ControlError;
use corral::store::{Config, Engine, Run, Store};
use corral::supervisor::{build_command, Supervisor};

use common::{config, engine, temp_dir};

// ---- arg building ----

#[test]
fn build_command_args_without_ctx() {
    let e = Engine {
        base_args: vec!["--alias".into(), "x".into()],
        ..engine("e", "/bin/llama-server")
    };
    let c = Config {
        extra_args: vec!["--effort".into(), "high".into()],
        env: BTreeMap::from([("A".to_string(), "1".to_string())]),
        ..config("c", 1, "/m.gguf", 18090)
    };

    let (program, args, env) = build_command(&e, &c).expect("command builds");
    assert_eq!(program, "/bin/llama-server");
    assert_eq!(
        args,
        vec!["--alias", "x", "--model", "/m.gguf", "--port", "18090", "--effort", "high"]
    );
    assert_eq!(env, vec![("A".to_string(), "1".to_string())]);
}

#[test]
fn build_command_args_with_ctx_and_extra_order() {
    let e = engine("e", "/bin/llama-server");
    let mut c = config("c", 1, "/m.gguf", 18091);
    c.ctx = Some(204800);
    c.extra_args = vec!["--effort".into(), "high".into()];

    let (_, args, _) = build_command(&e, &c).expect("command builds");
    // base_args (empty), --model, --ctx, --port, then extra_args.
    assert_eq!(
        args,
        vec!["--model", "/m.gguf", "--ctx", "204800", "--port", "18091", "--effort", "high",]
    );
}

// ---- port busy ----

#[test]
fn load_refuses_busy_port() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let dir = temp_dir("busy");
    let model = dir.join("m.gguf");
    std::fs::write(&model, "x").unwrap();

    let store = Store::open(&dir.join("busy.db")).unwrap();
    let eid = store.upsert_engine(&engine("e", "/bin/true")).unwrap();
    let cid = store
        .save_config(&config("c", eid, model.to_string_lossy().as_ref(), port))
        .unwrap();

    let sup = Supervisor::new(&store, dir.join("logs"));
    let err = sup.load(cid).unwrap_err();
    assert!(
        matches!(err, ControlError::PortBusy(p) if p == port),
        "got {err:?}"
    );
    drop(listener);
}

// ---- load + unload against a fake engine ----

/// Spawn a tiny loopback HTTP server that answers 200 to any GET, returning its
/// port. Used as the health endpoint so `load` can reach `ready` while the fake
/// engine itself never listens.
fn spawn_health_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let mut s = match conn {
                Ok(s) => s,
                Err(_) => return,
            };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = s.flush();
        }
    });
    port
}

fn unused_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    port
}

#[test]
fn load_then_unload_fake_engine() {
    let health_port = spawn_health_server();
    let engine_port = unused_port();

    let dir = temp_dir("fake");
    let model = dir.join("model.gguf");
    std::fs::write(&model, "dummy").unwrap();

    let store = Store::open(&dir.join("fake.db")).unwrap();
    let eid = store
        .upsert_engine(&Engine {
            base_args: vec![
                "-c".into(),
                "echo fake-engine-up >&2; trap 'exit 0' TERM; while :; do sleep 0.1; done".into(),
            ],
            program: "/bin/sh".into(),
            ..engine("fake", "/bin/sh")
        })
        .unwrap();
    let cid = store
        .save_config(&config(
            "fake-cfg",
            eid,
            model.to_string_lossy().as_ref(),
            engine_port,
        ))
        .unwrap();

    let sup = Supervisor::with_timeouts(
        &store,
        dir.join("logs"),
        Duration::from_millis(50),
        Duration::from_secs(15),
    )
    .with_health_override("127.0.0.1", health_port, "/health");

    let run = sup.load(cid).unwrap();
    assert_eq!(run.status, "ready");
    let pid = run.pid;
    let log_path = run.log_path.clone().unwrap();
    assert!(Path::new(&log_path).exists());

    // Still running, identity intact.
    let st = sup.status(false);
    assert!(st.engine_running);
    assert_eq!(st.pid, Some(pid));

    // The log captured the fake engine's stderr.
    std::thread::sleep(Duration::from_millis(100));
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(log.contains("fake-engine-up"), "log was: {log:?}");

    sup.unload().unwrap();

    // Run row is stopped and the process is gone (reaped, not just a zombie).
    let runs = sup.store().recent_runs(1).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "stopped");
    assert!(!sup.status(false).engine_running);
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "pid {pid} should be gone"
    );
}

// ---- timeout ----

#[test]
fn load_timeout_kills_engine_and_marks_failed() {
    let engine_port = unused_port();

    let dir = temp_dir("timeout");
    let model = dir.join("m.gguf");
    std::fs::write(&model, "x").unwrap();

    let store = Store::open(&dir.join("t.db")).unwrap();
    let eid = store
        .upsert_engine(&Engine {
            base_args: vec!["-c".into(), "while :; do sleep 0.1; done".into()],
            program: "/bin/sh".into(),
            ..engine("fake", "/bin/sh")
        })
        .unwrap();
    let cid = store
        .save_config(&config(
            "c",
            eid,
            model.to_string_lossy().as_ref(),
            engine_port,
        ))
        .unwrap();

    // No health server, so the engine never becomes ready; 200 ms timeout.
    let sup = Supervisor::with_timeouts(
        &store,
        dir.join("logs"),
        Duration::from_millis(20),
        Duration::from_millis(200),
    );

    let err = sup.load(cid).unwrap_err();
    assert!(matches!(err, ControlError::Timeout { .. }), "got {err:?}");

    let runs = sup.store().recent_runs(1).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, "failed");
    let pid = runs[0].pid;
    assert!(
        !Path::new(&format!("/proc/{pid}")).exists(),
        "pid {pid} should be gone"
    );
}

// ---- pid identity ----

#[test]
fn stale_start_ticks_are_not_killed() {
    let dir = temp_dir("identity");
    let store = Store::open(&dir.join("i.db")).unwrap();

    // A real, harmless process we own (never to be killed by the supervisor).
    let mut child = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg("exec sleep 60")
        .spawn()
        .unwrap();
    let pid = child.id();

    let eid = store.upsert_engine(&engine("e", "/bin/true")).unwrap();
    let cid = store
        .save_config(&config("c", eid, "/nonexistent.gguf", 18090))
        .unwrap();

    // A run row whose recorded start_ticks is definitely wrong.
    store
        .insert_run(&Run {
            id: None,
            config_id: cid,
            kind: "engine".into(),
            pid,
            pgid: Some(pid),
            start_ticks: Some(1),
            status: "ready".into(),
            log_path: None,
            started_at: 0,
            stopped_at: None,
            exit_note: None,
        })
        .unwrap();

    let sup = Supervisor::new(&store, dir.join("logs"));
    assert!(
        !sup.status(false).engine_running,
        "stale ticks must read as not-running"
    );

    // Unload must not signal the mismatched process.
    sup.unload().unwrap();

    // The process is still alive.
    assert!(
        matches!(child.try_wait(), Ok(None)),
        "the process must have survived unload"
    );

    // Clean up our own process.
    child.kill().ok();
    let _ = child.wait();
}

// ---- log file ----

#[test]
fn log_file_is_created_and_contains_output() {
    // Covered by load_then_unload_fake_engine, but assert a failed run also
    // leaves its log behind and that the error carries a tail.
    let engine_port = unused_port();
    let dir = temp_dir("log");
    let model = dir.join("m.gguf");
    std::fs::write(&model, "x").unwrap();

    let store = Store::open(&dir.join("l.db")).unwrap();
    let eid = store
        .upsert_engine(&Engine {
            base_args: vec!["-c".into(), "echo starting-up >&2; exit 3".into()],
            program: "/bin/sh".into(),
            ..engine("fake", "/bin/sh")
        })
        .unwrap();
    let cid = store
        .save_config(&config(
            "c",
            eid,
            model.to_string_lossy().as_ref(),
            engine_port,
        ))
        .unwrap();

    let sup = Supervisor::with_timeouts(
        &store,
        dir.join("logs"),
        Duration::from_millis(20),
        Duration::from_secs(5),
    );

    let err = sup.load(cid).unwrap_err();
    match err {
        ControlError::EngineExited { reason, log_tail } => {
            assert!(reason.contains("exit code 3"), "reason: {reason}");
            assert!(log_tail.contains("starting-up"), "tail: {log_tail:?}");
        }
        other => panic!("expected EngineExited, got {other:?}"),
    }

    let runs = sup.store().recent_runs(1).unwrap();
    assert_eq!(runs[0].status, "failed");
    let log_path = runs[0].log_path.clone().unwrap();
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    assert!(log.contains("starting-up"));
}
