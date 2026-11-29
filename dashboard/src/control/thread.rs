//! The dedicated control thread: owns the `corral::store::Store` and, per
//! command, builds `Supervisor`/`ServiceManager`/`Stack` by borrowing its own
//! store. Commands go in over `mpsc`, events come out; the UI thread only drains.
//!
//! `Store`/`rusqlite::Connection` is `Send` but not `Sync`, and `Stack` borrows
//! the store, so nothing here is shared across threads: the store lives inside
//! this thread only.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use corral::services::{ServiceManager, ServiceStatus};
use corral::stack::{Stack, StackStatus};
use corral::store::{Config, Engine, Run, Store};
use corral::supervisor::{Status, Supervisor};

use super::state::{ConfigOption, EngineOption, LiveState, RecentRun, ServiceState};

/// Commands the UI sends to the control thread.
#[derive(Debug, Clone)]
pub enum Cmd {
    Load {
        config_id: i64,
    },
    Unload,
    RefreshOptions,
    RefreshStatus,
    /// Read the tail of the active run's log for one service.
    TailLogs {
        kind: String,
        lines: usize,
    },
}

/// Events the control thread sends back to the UI.
#[derive(Debug, Clone)]
pub enum Event {
    Options {
        engines: Vec<EngineOption>,
        configs: Vec<ConfigOption>,
    },
    Status {
        live: LiveState,
    },
    Recent {
        runs: Vec<RecentRun>,
    },
    LoadSucceeded {
        config_id: i64,
        name: String,
    },
    LoadFailed {
        message: String,
    },
    Unloaded,
    Error {
        message: String,
    },
    /// Result of [`Cmd::TailLogs`]. `path` is `None` when no run is active for
    /// that service; `error` is set when the file could not be read.
    LogTail {
        kind: String,
        path: Option<String>,
        text: String,
        error: Option<String>,
    },
}

/// Process-level actions, abstracted so tests can stub them (no process spawn).
pub trait Actions {
    fn up(&self, config_id: i64) -> Result<(), String>;
    fn down(&self) -> Result<(), String>;
    fn status(&self) -> Option<StackStatus>;
}

/// Real actions: borrows the store and builds a fresh [`Stack`] per call.
pub struct RealActions<'a> {
    store: &'a Store,
}

impl<'a> RealActions<'a> {
    pub fn new(store: &'a Store) -> Self {
        RealActions { store }
    }

    fn stack(&self) -> Stack<'a> {
        let log_dir = corral::default_log_dir();
        Stack::new(
            Supervisor::new(self.store, log_dir.clone()),
            ServiceManager::new(self.store, log_dir),
        )
    }
}

impl Actions for RealActions<'_> {
    fn up(&self, config_id: i64) -> Result<(), String> {
        self.stack().up(config_id).map_err(|e| e.to_string())
    }

    fn down(&self) -> Result<(), String> {
        self.stack().down().map_err(|e| e.to_string())
    }

    fn status(&self) -> Option<StackStatus> {
        Some(self.stack().status(true))
    }
}

/// Handle for steering the control thread (commands only).
#[derive(Clone)]
pub struct ControlHandle {
    tx: Sender<Cmd>,
}

impl ControlHandle {
    pub fn load(&self, config_id: i64) {
        let _ = self.tx.send(Cmd::Load { config_id });
    }

    pub fn unload(&self) {
        let _ = self.tx.send(Cmd::Unload);
    }

    pub fn refresh_options(&self) {
        let _ = self.tx.send(Cmd::RefreshOptions);
    }

    pub fn refresh_status(&self) {
        let _ = self.tx.send(Cmd::RefreshStatus);
    }

    /// Ask the control thread for the last `lines` lines of `kind`'s log.
    pub fn tail_logs(&self, kind: &str, lines: usize) {
        let _ = self.tx.send(Cmd::TailLogs {
            kind: kind.to_string(),
            lines,
        });
    }
}

/// Spawn the control thread, returning the event receiver and a handle. Returns
/// `Err` (with a message) if the thread cannot be spawned — never panics.
pub fn spawn(store: Store) -> Result<(Receiver<Event>, ControlHandle), String> {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let handle = std::thread::Builder::new()
        .name("corral-control".to_string())
        .spawn(move || {
            let actions = RealActions::new(&store);
            run_loop(&store, actions, cmd_rx, event_tx);
        });
    match handle {
        Ok(_) => Ok((event_rx, ControlHandle { tx: cmd_tx })),
        Err(e) => Err(format!("failed to start control thread: {e}")),
    }
}

/// The control loop. Parameterized over [`Actions`] so tests can stub it.
pub fn run_loop<A: Actions>(
    store: &Store,
    actions: A,
    cmd_rx: Receiver<Cmd>,
    event_tx: Sender<Event>,
) {
    // Initial catalog + status.
    emit_options(store, &event_tx);
    emit_recent(store, &event_tx);
    if let Some(st) = actions.status() {
        let _ = event_tx.send(Event::Status {
            live: live_from(st),
        });
    }

    let mut last_status = Instant::now();
    loop {
        match cmd_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(Cmd::Load { config_id }) => {
                let name = store
                    .get_config(config_id)
                    .map(|c| c.name)
                    .unwrap_or_else(|_| format!("#{config_id}"));
                match actions.up(config_id) {
                    Ok(()) => {
                        let _ = event_tx.send(Event::LoadSucceeded { config_id, name });
                    }
                    Err(message) => {
                        let _ = event_tx.send(Event::LoadFailed { message });
                    }
                }
                last_status = Instant::now();
                if let Some(st) = actions.status() {
                    let _ = event_tx.send(Event::Status {
                        live: live_from(st),
                    });
                }
                emit_recent(store, &event_tx);
            }
            Ok(Cmd::Unload) => {
                match actions.down() {
                    Ok(()) => {
                        let _ = event_tx.send(Event::Unloaded);
                    }
                    Err(message) => {
                        let _ = event_tx.send(Event::Error { message });
                    }
                }
                last_status = Instant::now();
                if let Some(st) = actions.status() {
                    let _ = event_tx.send(Event::Status {
                        live: live_from(st),
                    });
                }
                emit_recent(store, &event_tx);
            }
            Ok(Cmd::RefreshOptions) => {
                emit_options(store, &event_tx);
                emit_recent(store, &event_tx);
            }
            Ok(Cmd::RefreshStatus) => {
                if let Some(st) = actions.status() {
                    let _ = event_tx.send(Event::Status {
                        live: live_from(st),
                    });
                }
                last_status = Instant::now();
            }
            Ok(Cmd::TailLogs { kind, lines }) => {
                let (path, text, error) = tail_active(store, &kind, lines);
                let _ = event_tx.send(Event::LogTail {
                    kind,
                    path,
                    text,
                    error,
                });
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Poll status once a second while idle.
        if last_status.elapsed() >= Duration::from_secs(1) {
            if let Some(st) = actions.status() {
                let _ = event_tx.send(Event::Status {
                    live: live_from(st),
                });
            }
            last_status = Instant::now();
        }
    }
}

fn emit_options(store: &Store, tx: &Sender<Event>) {
    let engines = store
        .list_engines()
        .unwrap_or_default()
        .into_iter()
        .map(engine_option)
        .collect();
    let configs = store
        .list_configs()
        .unwrap_or_default()
        .into_iter()
        .map(config_option)
        .collect();
    let _ = tx.send(Event::Options { engines, configs });
}

fn emit_recent(store: &Store, tx: &Sender<Event>) {
    let runs = store
        .recent_runs(5)
        .unwrap_or_default()
        .into_iter()
        .map(recent_run)
        .collect();
    let _ = tx.send(Event::Recent { runs });
}

fn engine_option(e: Engine) -> EngineOption {
    EngineOption {
        id: e.id.unwrap_or(0),
        name: e.name,
        missing: !program_exists(&e.program),
    }
}

fn config_option(c: Config) -> ConfigOption {
    ConfigOption {
        id: c.id.unwrap_or(0),
        name: c.name,
        engine_id: c.engine_id,
        ctx: c.ctx,
    }
}

fn recent_run(r: Run) -> RecentRun {
    RecentRun {
        config_id: r.config_id,
        kind: r.kind,
        status: r.status,
        started_at: r.started_at,
    }
}

fn live_from(st: StackStatus) -> LiveState {
    LiveState {
        engine: engine_state(&st.engine),
        engine_pid: st.engine.pid,
        engine_port: st.engine.config.as_ref().map(|c| c.port),
        engine_name: st.engine.config.as_ref().map(|c| c.name.clone()),
        sidecar: st
            .sidecar
            .as_ref()
            .map(service_state)
            .unwrap_or(ServiceState::Down),
        sidecar_pid: st.sidecar.as_ref().and_then(|s| s.pid),
        sidecar_port: st.sidecar.as_ref().map(|s| s.port),
        proxy: service_state(&st.proxy),
        proxy_pid: st.proxy.pid,
        proxy_port: Some(st.proxy.port),
    }
}

fn engine_state(s: &Status) -> ServiceState {
    if s.engine_running {
        ServiceState::Up
    } else if s.port_open {
        ServiceState::External
    } else {
        ServiceState::Down
    }
}

fn service_state(s: &ServiceStatus) -> ServiceState {
    if s.managed {
        ServiceState::Up
    } else if s.external {
        ServiceState::External
    } else {
        ServiceState::Down
    }
}

/// Whether an engine's program exists (absolute path, or resolvable via `$PATH`).
fn program_exists(program: &str) -> bool {
    if program.contains('/') {
        Path::new(program).is_file()
    } else {
        std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).any(|dir| dir.join(program).is_file()))
            .unwrap_or(false)
    }
}

/// Maximum bytes read from a log tail in one request. Bounded so a runaway
/// engine log never turns into a huge allocation on the control thread.
const TAIL_MAX_BYTES: u64 = 256 * 1024;

/// Look up the active run for `kind` and read its tail. Never blocks the UI:
/// this runs on the control thread and the file read is byte-capped + deadline
/// checked.
fn tail_active(
    store: &Store,
    kind: &str,
    lines: usize,
) -> (Option<String>, String, Option<String>) {
    let run = match store.active_run_by_kind(kind) {
        Ok(Some(run)) => run,
        Ok(None) => return (None, String::new(), None),
        Err(e) => return (None, String::new(), Some(e.to_string())),
    };
    let Some(path) = run.log_path else {
        return (None, String::new(), None);
    };
    let lines = lines.clamp(1, 2_000);
    match tail_text(Path::new(&path), lines, Duration::from_millis(250)) {
        Ok(text) => (Some(path), text, None),
        Err(e) => (Some(path), String::new(), Some(e)),
    }
}

/// Read at most [`TAIL_MAX_BYTES`] from the end of `path` and return the last
/// `lines` lines. Returns `Err` if the deadline expires after the read.
fn tail_text(path: &Path, lines: usize, budget: Duration) -> Result<String, String> {
    let deadline = Instant::now() + budget;
    let len = std::fs::metadata(path)
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
        .len();
    let start = len.saturating_sub(TAIL_MAX_BYTES);
    let mut file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("cannot seek {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take(TAIL_MAX_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if Instant::now() > deadline {
        return Err("log tail timed out".to_string());
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines_vec: Vec<&str> = text.lines().collect();
    // A mid-line seek leaves a partial first line; drop it.
    if start > 0 && !lines_vec.is_empty() {
        lines_vec.remove(0);
    }
    let from = lines_vec.len().saturating_sub(lines);
    Ok(lines_vec[from..].join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// Stubbed actions: no process is ever spawned.
    struct FakeActions {
        up_result: Result<(), String>,
        status: StackStatus,
    }

    impl Actions for FakeActions {
        fn up(&self, _id: i64) -> Result<(), String> {
            self.up_result.clone()
        }
        fn down(&self) -> Result<(), String> {
            Ok(())
        }
        fn status(&self) -> Option<StackStatus> {
            Some(self.status.clone())
        }
    }

    fn fake_status() -> StackStatus {
        StackStatus {
            engine: Status {
                engine_running: false,
                pid: None,
                config: None,
                run: None,
                port_open: false,
                health_ok: false,
            },
            sidecar: None,
            proxy: ServiceStatus {
                kind: "proxy".to_string(),
                managed: false,
                pid: None,
                port: 8090,
                health_ok: false,
                external: false,
            },
        }
    }

    fn temp_db_path() -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "corral-dashboard-ctl-{}-{nanos}.db",
            std::process::id()
        ))
    }

    fn seed_store(path: &Path) -> Store {
        let store = Store::open(path).expect("open temp db");
        let engine_id = store
            .upsert_engine(&Engine {
                id: None,
                name: "fake-engine".into(),
                program: "/bin/true".into(),
                workdir: None,
                base_args: vec![],
                health_path: "/health".into(),
                notes: None,
                created_at: 0,
                updated_at: 0,
            })
            .expect("seed engine");
        store
            .save_config(&Config {
                id: None,
                name: "fake-config".into(),
                engine_id,
                model_path: "/tmp/fake-model.gguf".into(),
                ctx: Some(2048),
                port: 18090,
                extra_args: vec![],
                env: Default::default(),
                arg_template: None,
                workdir: None,
                proxy_effort: None,
                created_at: 0,
                updated_at: 0,
            })
            .expect("seed config");
        store
    }

    #[test]
    fn command_channel_load_flow() {
        let path = temp_db_path();
        let store = seed_store(&path);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let actions = FakeActions {
            up_result: Ok(()),
            status: fake_status(),
        };
        let handle = std::thread::spawn(move || run_loop(&store, actions, cmd_rx, event_tx));

        cmd_tx.send(Cmd::Load { config_id: 1 }).expect("send load");

        let mut saw_options = false;
        let mut saw_succeeded = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::Options { engines, configs }) => {
                    saw_options = true;
                    assert_eq!(engines.len(), 1);
                    assert_eq!(engines[0].name, "fake-engine");
                    assert!(!engines[0].missing, "/bin/true exists");
                    assert_eq!(configs.len(), 1);
                    assert_eq!(configs[0].name, "fake-config");
                    assert_eq!(configs[0].engine_id, engines[0].id);
                }
                Ok(Event::LoadSucceeded { config_id, name }) => {
                    assert_eq!(config_id, 1);
                    assert_eq!(name, "fake-config");
                    saw_succeeded = true;
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert!(saw_options, "should receive the initial options event");
        assert!(saw_succeeded, "should receive LoadSucceeded");

        drop(cmd_tx);
        handle
            .join()
            .expect("control thread joins after channel closes");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn command_channel_load_failure() {
        let path = temp_db_path();
        let store = seed_store(&path);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();

        let actions = FakeActions {
            up_result: Err("engine exited before becoming ready; last log lines:\nboom".to_string()),
            status: fake_status(),
        };
        let handle = std::thread::spawn(move || run_loop(&store, actions, cmd_rx, event_tx));

        cmd_tx.send(Cmd::Load { config_id: 1 }).expect("send load");

        let mut failed = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(Event::LoadFailed { message }) => {
                    failed = Some(message);
                    break;
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
        assert_eq!(
            failed.as_deref(),
            Some("engine exited before becoming ready; last log lines:\nboom"),
            "failure message preserved verbatim"
        );

        drop(cmd_tx);
        handle.join().expect("control thread joins");

        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("db-wal"));
        let _ = std::fs::remove_file(path.with_extension("db-shm"));
    }

    #[test]
    fn program_exists_detects_absolute_and_path() {
        assert!(program_exists("/bin/true"));
        assert!(program_exists("/bin/sh"));
        assert!(!program_exists("/no/such/program-xyz"));
        assert!(program_exists("sh"), "resolvable via PATH");
        assert!(!program_exists("definitely-not-a-real-binary-xyz"));
    }

    #[test]
    fn tail_text_returns_the_last_lines() {
        let path = std::env::temp_dir().join(format!(
            "corral-tail-{}-{}.log",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").expect("write log");
        let tail = tail_text(&path, 2, Duration::from_secs(1)).expect("tail");
        assert_eq!(tail, "three\nfour");
        let missing = tail_text(Path::new("/no/such/corral.log"), 2, Duration::from_secs(1));
        assert!(missing.is_err());
        let _ = std::fs::remove_file(&path);
    }
}
