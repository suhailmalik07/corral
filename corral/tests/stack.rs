//! Stack orchestration: engine + sidecar + proxy as one unit, rollback on a
//! failed step, and the rule that an externally-started service is never
//! adopted or killed.
//!
//! The real services are replaced by fakes that answer `GET /v1/models` with
//! 200, so readiness is reached without a GPU, a model, or the network beyond
//! loopback.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::{config, engine, temp_dir};

use corral::error::{ControlError, UpStep};
use corral::services::ServiceManager;
use corral::stack::Stack;
use corral::store::{Engine, Store, RUN_KIND_PROXY, RUN_KIND_SIDECAR};
use corral::supervisor::Supervisor;

/// A loopback HTTP server that answers 200 to any GET. `argv[1]` (or `$PORT`)
/// is the port.
const OK_SERVER: &str = r#"
import os, sys
from http.server import BaseHTTPRequestHandler, HTTPServer

port = int(sys.argv[1]) if len(sys.argv) > 1 else int(os.environ["PORT"])

class H(BaseHTTPRequestHandler):
    def do_GET(self):
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.end_headers()
    def log_message(self, *a):
        pass

HTTPServer(("127.0.0.1", port), H).serve_forever()
"#;

fn unused_port() -> u16 {
    let probe = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = probe.local_addr().unwrap().port();
    drop(probe);
    port
}

fn port_answers(port: u16) -> bool {
    match TcpStream::connect_timeout(
        &format!("127.0.0.1:{port}").parse().unwrap(),
        Duration::from_millis(200),
    ) {
        Ok(mut s) => {
            let _ = s.write_all(b"GET /v1/models HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
            let mut buf = [0u8; 64];
            // Python's BaseHTTPRequestHandler answers HTTP/1.0, our stub answers
            // HTTP/1.1; only the status code matters here.
            matches!(s.read(&mut buf), Ok(n) if buf[..n].windows(3).any(|w| w == b"200"))
        }
        Err(_) => false,
    }
}

/// Write the shared fake HTTP server and return its path.
fn write_ok_server(dir: &Path) -> PathBuf {
    let path = dir.join("ok_server.py");
    std::fs::write(&path, OK_SERVER).unwrap();
    path
}

/// A shell launcher that runs the fake server on a fixed port (the sidecar is
/// started with no arguments, so the port is baked into the script).
fn write_sidecar_script(dir: &Path, python: &Path, port: u16) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-sidecar.sh");
    std::fs::write(
        &path,
        format!("#!/bin/sh\nexec python3 \"{}\" {port}\n", python.display()),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

/// A fake engine that stays alive until signalled.
fn long_running_engine() -> Engine {
    Engine {
        base_args: vec![
            "-c".into(),
            "trap 'exit 0' TERM; while :; do sleep 0.1; done".into(),
        ],
        program: "/bin/sh".into(),
        ..engine("fake-engine", "/bin/sh")
    }
}

struct Fixture {
    dir: PathBuf,
    store: Store,
    config_id: i64,
    front_port: u16,
    proxy_port: u16,
    engine_port: u16,
    health_port: u16,
}

impl Fixture {
    fn new(tag: &str, sidecar_bin: Option<&Path>, serve_sidecar_externally: bool) -> Self {
        let dir = temp_dir(tag);
        let python = write_ok_server(&dir);
        let front_port = unused_port();
        let proxy_port = unused_port();
        let engine_port = unused_port();
        let health_port = unused_port();

        let sidecar_program = match sidecar_bin {
            Some(p) => p.to_path_buf(),
            None => write_sidecar_script(&dir, &python, front_port),
        };

        let store = Store::open(&dir.join("stack.db")).unwrap();
        store.set_setting("use_sidecar", "1").unwrap();
        store
            .set_setting("front_port", &front_port.to_string())
            .unwrap();
        store
            .set_setting("engine_port", &engine_port.to_string())
            .unwrap();
        store
            .set_setting("proxy_port", &proxy_port.to_string())
            .unwrap();
        store
            .set_setting("sidecar_bin", &sidecar_program.to_string_lossy())
            .unwrap();
        store
            .set_setting("proxy_script", &python.to_string_lossy())
            .unwrap();
        store.set_setting("proxy_effort", "high").unwrap();

        let model = dir.join("model.gguf");
        std::fs::write(&model, "dummy").unwrap();
        let eid = store.upsert_engine(&long_running_engine()).unwrap();
        let mut c = config("cfg", eid, model.to_string_lossy().as_ref(), engine_port);
        c.proxy_effort = Some("high".into());
        let config_id = store.save_config(&c).unwrap();

        let _ = serve_sidecar_externally;
        Fixture {
            dir,
            store,
            config_id,
            front_port,
            proxy_port,
            engine_port,
            health_port,
        }
    }

    fn stack(&self) -> Stack<'_> {
        let logs = self.dir.join("logs");
        let sup = Supervisor::with_timeouts(
            &self.store,
            logs.clone(),
            Duration::from_millis(40),
            Duration::from_secs(15),
        )
        .with_health_override("127.0.0.1", self.health_port, "/v1/models");
        let services = ServiceManager::with_timeouts(
            &self.store,
            logs,
            Duration::from_millis(40),
            Duration::from_secs(15),
            Duration::from_secs(15),
        );
        Stack::new(sup, services)
    }
}

#[test]
fn up_starts_everything_and_down_stops_in_reverse() {
    // The engine's health endpoint is a separate server; its own port never listens.
    let mut f = Fixture::new("stack-up", None, false);
    f.health_port = unused_port();
    let health_listener = TcpListener::bind(("127.0.0.1", f.health_port)).unwrap();
    let health_port = f.health_port;
    std::thread::spawn(move || {
        for c in health_listener.incoming() {
            let Ok(mut s) = c else { return };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    let stack = f.stack();
    stack.up(f.config_id).unwrap();

    assert!(port_answers(f.front_port), "sidecar must be answering");
    assert!(port_answers(f.proxy_port), "proxy must be answering");
    assert!(port_answers(health_port), "engine health must answer");
    let status = stack.status(true);
    assert!(status.engine.engine_running);
    assert!(
        status.sidecar.as_ref().unwrap().managed,
        "sidecar is managed"
    );
    assert!(status.proxy.managed, "proxy is managed");
    assert!(!status.proxy.external);

    stack.down().unwrap();

    assert!(
        !port_answers(f.front_port),
        "sidecar still answering after down"
    );
    assert!(
        !port_answers(f.proxy_port),
        "proxy still answering after down"
    );
    assert!(
        !stack.status(false).engine.engine_running,
        "engine still running"
    );

    let runs = f.store.recent_runs(10).unwrap();
    assert!(runs
        .iter()
        .any(|r| r.kind == RUN_KIND_SIDECAR && r.status == "stopped"));
    assert!(runs
        .iter()
        .any(|r| r.kind == RUN_KIND_PROXY && r.status == "stopped"));
}

#[test]
fn sidecar_failure_rolls_back_the_engine() {
    let dir = temp_dir("stack-rollback");
    let health_port = unused_port();
    // Never answers, so `up` fails on the engine before reaching the sidecar —
    // except we want the *sidecar* step to fail, so give the engine health.
    let listener = TcpListener::bind(("127.0.0.1", health_port)).unwrap();
    std::thread::spawn(move || {
        for c in listener.incoming() {
            let Ok(mut s) = c else { return };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    let mut f = Fixture::new("stack-rollback", Some(Path::new("/bin/false")), false);
    f.health_port = health_port;
    let engine_port = f.engine_port;

    let stack = f.stack();
    let err = stack.up(f.config_id).unwrap_err();
    match err {
        ControlError::StackUp { step, .. } => assert_eq!(step, UpStep::Sidecar),
        other => panic!("expected StackUp(Sidecar), got {other:?}"),
    }

    // The engine was started for the attempt and must be torn down again.
    assert!(
        !stack.status(false).engine.engine_running,
        "engine left running after sidecar failure"
    );
    assert!(!port_answers(engine_port), "engine port still answering");
    let runs = f.store.recent_runs(10).unwrap();
    assert!(
        !runs
            .iter()
            .any(|r| r.kind == "engine" && r.status == "ready"),
        "engine left in `ready`: {runs:?}"
    );
    let _ = dir;
}

#[test]
fn external_sidecar_is_reported_and_never_killed() {
    // Someone else (model.sh) already answers on the front port.
    let front_port = unused_port();
    let listener = TcpListener::bind(("127.0.0.1", front_port)).unwrap();
    std::thread::spawn(move || {
        for c in listener.incoming() {
            let Ok(mut s) = c else { return };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    let health_port = unused_port();
    let h = TcpListener::bind(("127.0.0.1", health_port)).unwrap();
    std::thread::spawn(move || {
        for c in h.incoming() {
            let Ok(mut s) = c else { return };
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ =
                s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });

    let mut f = Fixture::new("stack-external", None, true);
    f.health_port = health_port;
    f.front_port = front_port;
    f.store
        .set_setting("front_port", &front_port.to_string())
        .unwrap();

    let stack = f.stack();
    stack.up(f.config_id).unwrap();

    let status = stack.status(true);
    let sidecar = status.sidecar.expect("sidecar slot present");
    assert!(sidecar.external, "external sidecar must be flagged");
    assert!(!sidecar.managed, "external sidecar must not be managed");

    // No sidecar run row was created for the external process.
    let runs = f.store.recent_runs(10).unwrap();
    assert!(
        !runs.iter().any(|r| r.kind == RUN_KIND_SIDECAR),
        "external sidecar must not be recorded as ours: {runs:?}"
    );

    stack.down().unwrap();
    assert!(
        port_answers(front_port),
        "down must not kill an externally started sidecar"
    );
}
