//! Engine lifecycle: start one engine at a time, wait for readiness, stop it.
//!
//! The process is launched in its own session/process group (`setsid`) with core
//! dumps disabled (`RLIMIT_CORE` 0, so a GPU crash does not write a ~15 GB
//! `gpucore.<pid>` file). stdout/stderr are redirected to a per-run log file.
//!
//! # Safety (process identity)
//!
//! To guarantee this crate only ever signals the process group it actually
//! started, each run records `pid` plus the `/proc/<pid>/stat` field 22
//! (`start_ticks`). A process "matches" a run only when the current ticks equal
//! the recorded ones; if a pid has been recycled (or the process has become a
//! zombie), the run is treated as not-running and is never signalled.
//!
//! The few `unsafe` blocks are the unavoidable `libc` process/signal calls:
//! `setsid`/`setrlimit` in the spawn `pre_exec`, and `kill`/`killpg`/`waitpid`
//! for status and teardown. Each is a direct, memory-safe syscall wrapper with
//! a `// SAFETY:` note; no other unsafe exists in the crate.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::error::ControlError;
use crate::now_unix;
use crate::store::{Config, Engine, Run, Store, RUN_FAILED, RUN_READY, RUN_STARTING, RUN_STOPPED};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(300);
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(240);
const UNLOAD_GRACE: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);
const HEALTH_READ_TIMEOUT: Duration = Duration::from_secs(1);

/// A snapshot of what is (or is not) running, for the dashboard.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    /// Whether an active run's process is alive and identity-matching.
    pub engine_running: bool,
    /// The engine pid, when there is an active run.
    pub pid: Option<u32>,
    /// The config of the active run (its launch parameters).
    pub config: Option<Config>,
    /// The active run row itself.
    pub run: Option<Run>,
    /// Whether the configured port accepts a TCP connection right now.
    pub port_open: bool,
    /// Whether the health endpoint answered 2xx (only when probed).
    pub health_ok: bool,
}

/// Endpoint the health check targets. Defaults to `127.0.0.1:<config.port>` +
/// the engine's health path; tests can override all three parts.
#[derive(Debug, Clone)]
struct HealthTarget {
    host: String,
    port: u16,
    path: String,
}

/// Owns the store and launches/stops engines. Use from a single thread.
pub struct Supervisor {
    store: Store,
    log_dir: PathBuf,
    poll_interval: Duration,
    ready_timeout: Duration,
    health_override: Option<HealthTarget>,
}

impl Supervisor {
    /// Create a supervisor with the default poll interval (300 ms) and readiness
    /// timeout (240 s).
    pub fn new(store: Store, log_dir: PathBuf) -> Self {
        Self::with_timeouts(store, log_dir, DEFAULT_POLL_INTERVAL, DEFAULT_READY_TIMEOUT)
    }

    /// Create a supervisor with explicit poll interval and readiness timeout
    /// (used by the tests to keep them fast).
    pub fn with_timeouts(
        store: Store,
        log_dir: PathBuf,
        poll_interval: Duration,
        ready_timeout: Duration,
    ) -> Self {
        Supervisor {
            store,
            log_dir,
            poll_interval,
            ready_timeout,
            health_override: None,
        }
    }

    /// Override the health-check endpoint `(host, port, path)`. Only the tests
    /// need this: it decouples the health probe from the engine's own serve
    /// port so a fake engine (which never listens) can still reach `ready`.
    pub fn with_health_override(mut self, host: &str, port: u16, path: &str) -> Self {
        self.health_override = Some(HealthTarget {
            host: host.to_string(),
            port,
            path: path.to_string(),
        });
        self
    }

    /// Borrow the underlying store (for queries from the same thread).
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Load (start) the engine for `config_id` and wait until its health
    /// endpoint answers 2xx. Returns the ready [`Run`], or a typed error.
    ///
    /// * Refuses with [`ControlError::AlreadyRunning`] if an active run's
    ///   process still matches, and [`ControlError::PortBusy`] if the port is
    ///   already listening (protecting a hand-started engine).
    /// * Validates the program and model files exist, then builds the command
    ///   via [`build_command`] (no shell), puts the child in its own process
    ///   group with core dumps disabled, and redirects its output to a log.
    /// * Polls the health endpoint; on child exit, timeout, or readiness, marks
    ///   the run accordingly.
    pub fn load(&self, config_id: i64) -> Result<Run, ControlError> {
        let config = self.store.get_config(config_id)?;
        let engine = self.store.get_engine(config.engine_id)?;

        // 1a. Refuse if an active run still matches (pid + start ticks).
        if let Some(active) = self.store.active_run()? {
            if self.pid_matches(active.pid, active.start_ticks) {
                return Err(ControlError::AlreadyRunning { pid: active.pid });
            }
            // Stale active row (process gone/recycled): close it out first.
            if let Some(id) = active.id {
                let _ = self.store.finish_run(
                    id,
                    RUN_FAILED,
                    Some("stale run: process no longer matches"),
                );
            }
        }

        // 1b. Refuse if the port is already listening.
        if Self::is_port_busy(config.port) {
            return Err(ControlError::PortBusy(config.port));
        }

        // 2. Validate the program and model exist.
        if looks_like_path(&engine.program) && !Path::new(&engine.program).exists() {
            return Err(ControlError::NotFound(format!(
                "engine program not found: {}",
                engine.program
            )));
        }
        if !Path::new(&config.model_path).exists() {
            return Err(ControlError::NotFound(format!(
                "model file not found: {}",
                config.model_path
            )));
        }

        let (program, args, env) = build_command(&engine, &config);

        // Reserve the run row first so its id can name the log file.
        let started_at = now_unix();
        let run_id = self.store.insert_run(&Run {
            id: None,
            config_id,
            pid: 0,
            pgid: None,
            start_ticks: None,
            status: RUN_STARTING.to_string(),
            log_path: None,
            started_at,
            stopped_at: None,
            exit_note: None,
        })?;

        std::fs::create_dir_all(&self.log_dir)?;
        let log_path = self
            .log_dir
            .join(format!("engine-{run_id}-{started_at}.log"));
        let log_file = std::fs::File::create(&log_path)?;
        let log_path_str = log_path.to_string_lossy().into_owned();

        // 3. Spawn: own process group, no core dumps, output to the log.
        let mut cmd = Command::new(&program);
        cmd.args(&args)
            .stdout(Stdio::from(log_file.try_clone()?))
            .stderr(Stdio::from(log_file));
        if let Some(wd) = &engine.workdir {
            cmd.current_dir(wd);
        }
        for (k, v) in &env {
            cmd.env(k, v);
        }
        // SAFETY: `pre_exec` must be `unsafe` by signature; the closure only
        // calls `setsid` (new session/process group so we can signal the whole
        // group) and `setrlimit` (disable core dumps). Both are async-signal-
        // safe and memory-safe; errors propagate to `spawn`.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                let rl = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                if libc::setrlimit(libc::RLIMIT_CORE, &rl) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|e| {
            let _ = self
                .store
                .finish_run(run_id, RUN_FAILED, Some(&format!("spawn: {e}")));
            ControlError::Spawn(format!("{program}: {e}"))
        })?;
        let pid = child.id();
        // `setsid` makes the child its own process-group leader, so pgid == pid.
        let pgid = pid;
        let start_ticks = read_start_ticks(pid);
        self.store
            .update_run_start(run_id, pid, pgid, start_ticks, &log_path_str)?;

        let health = self.health_target(&engine, &config);
        let deadline = Instant::now() + self.ready_timeout;

        // 4. Poll the health endpoint until 2xx, child exit, or timeout.
        loop {
            if let Some(status) = child.try_wait()? {
                let reason = exit_reason(status);
                let tail = tail_of(&log_path, 40);
                let _ = self.store.finish_run(run_id, RUN_FAILED, Some(&reason));
                return Err(ControlError::EngineExited {
                    reason,
                    log_tail: tail,
                });
            }
            if probe_health(&health) {
                let _ = self.store.finish_run(run_id, RUN_READY, None);
                return Ok(Run {
                    id: Some(run_id),
                    config_id,
                    pid,
                    pgid: Some(pgid),
                    start_ticks,
                    status: RUN_READY.to_string(),
                    log_path: Some(log_path_str),
                    started_at,
                    stopped_at: None,
                    exit_note: None,
                });
            }
            if Instant::now() >= deadline {
                kill_group(pgid, libc::SIGTERM);
                std::thread::sleep(Duration::from_millis(100));
                if self.pid_matches(pid, start_ticks) {
                    kill_group(pgid, libc::SIGKILL);
                }
                let _ = child.wait(); // reap the direct child (we are its parent)
                let tail = tail_of(&log_path, 40);
                let _ = self.store.finish_run(
                    run_id,
                    RUN_FAILED,
                    Some("timed out waiting for readiness"),
                );
                return Err(ControlError::Timeout { log_tail: tail });
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    /// Stop the running engine (if any). Only a run whose pid + start ticks
    /// still match is signalled: a recycled pid or a process this crate did not
    /// start is never touched. SIGTERMs the process group, waits up to 20 s,
    /// then SIGKILLs, then marks the run `stopped`. Idempotent when nothing is
    /// running.
    pub fn unload(&self) -> Result<(), ControlError> {
        let Some(run) = self.store.active_run()? else {
            return Ok(());
        };
        let Some(id) = run.id else {
            return Ok(());
        };

        // Never signal a process we cannot positively identify.
        if !self.pid_matches(run.pid, run.start_ticks) {
            self.store
                .finish_run(id, RUN_STOPPED, Some("process already gone"))?;
            return Ok(());
        }

        let pgid = run.pgid.unwrap_or(run.pid);
        kill_group(pgid, libc::SIGTERM);

        let deadline = Instant::now() + UNLOAD_GRACE;
        loop {
            // The leader's identity is the authority: once it no longer matches
            // (gone, or a recycled pid we must not signal), stop signalling.
            if !self.pid_matches(run.pid, run.start_ticks) {
                break;
            }
            if Instant::now() >= deadline {
                kill_group(pgid, libc::SIGKILL);
                for _ in 0..20 {
                    if !self.pid_matches(run.pid, run.start_ticks) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }

        // Reap the direct child (we are its parent) so no zombie is left behind.
        reap(run.pid);

        self.store.finish_run(id, RUN_STOPPED, None)?;
        Ok(())
    }

    /// Snapshot of the current state. `health_probe` optionally performs a live
    /// HTTP probe (otherwise `health_ok` is `false`).
    pub fn status(&self, health_probe: bool) -> Status {
        let run = match self.store.active_run() {
            Ok(Some(r)) => Some(r),
            _ => None,
        };

        let (engine_running, pid) = match &run {
            Some(r) => (self.pid_matches(r.pid, r.start_ticks), Some(r.pid)),
            None => (false, None),
        };

        let config = match &run {
            Some(r) => self.store.get_config(r.config_id).ok(),
            None => None,
        };

        let port_open = config
            .as_ref()
            .map(|c| Self::is_port_busy(c.port))
            .unwrap_or(false);

        let health_ok = if health_probe {
            match (&config, &run) {
                (Some(c), Some(_)) => match self.store.get_engine(c.engine_id).ok() {
                    Some(engine) => probe_health(&self.health_target(&engine, c)),
                    None => false,
                },
                _ => false,
            }
        } else {
            false
        };

        Status {
            engine_running,
            pid,
            config,
            run,
            port_open,
            health_ok,
        }
    }

    /// Whether a TCP listener is accepting connections on `127.0.0.1:<port>`.
    pub fn is_port_busy(port: u16) -> bool {
        let addr = format!("127.0.0.1:{port}");
        let addrs = match addr.to_socket_addrs() {
            Ok(a) => a,
            Err(_) => return false,
        };
        for a in addrs {
            if let Ok(stream) = TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
                drop(stream);
                return true;
            }
        }
        false
    }

    fn health_target(&self, engine: &Engine, config: &Config) -> HealthTarget {
        match &self.health_override {
            Some(t) => t.clone(),
            None => HealthTarget {
                host: "127.0.0.1".to_string(),
                port: config.port,
                path: engine.health_path.clone(),
            },
        }
    }

    fn pid_matches(&self, pid: u32, start_ticks: Option<i64>) -> bool {
        match start_ticks {
            None => false,
            Some(t) => match read_start_ticks(pid) {
                Some(current) => current == t,
                None => false,
            },
        }
    }
}

/// Build the command line for an engine + config, as a pure function.
///
/// Returns `(program, args, env)` where `args` is `base_args`, then
/// `--model <path>`, `--ctx <n>` (when set), `--port <n>`, then `extra_args`,
/// and `env` is the config's environment map. Nothing is shell-parsed.
pub fn build_command(
    engine: &Engine,
    config: &Config,
) -> (String, Vec<String>, Vec<(String, String)>) {
    let mut args: Vec<String> = Vec::new();
    args.extend(engine.base_args.iter().cloned());
    args.push("--model".to_string());
    args.push(config.model_path.clone());
    if let Some(ctx) = config.ctx {
        args.push("--ctx".to_string());
        args.push(ctx.to_string());
    }
    args.push("--port".to_string());
    args.push(config.port.to_string());
    args.extend(config.extra_args.iter().cloned());

    let env: Vec<(String, String)> = config
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    (engine.program.clone(), args, env)
}

/// A bare program name (no path separator) is resolved via `$PATH`; anything
/// with a separator is treated as a path we can check for existence.
fn looks_like_path(program: &str) -> bool {
    program.contains('/')
}

/// Read `/proc/<pid>/stat` field 22 (start time in clock ticks), used to prove
/// pid identity. Returns `None` if the process is gone, unreadable, or has
/// already become a zombie/dead (those retain their `starttime`, so they must be
/// excluded here to avoid treating an exited child as still running).
fn read_start_ticks(pid: u32) -> Option<i64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = stat.rfind(')')?;
    let rest = stat.get(close + 1..)?;
    let mut it = rest.split_whitespace();
    // After the comm field: [0]=state(3) .. [18]=itrealvalue(21), [19]=starttime(22).
    let state = it.next()?.chars().next()?;
    if state == 'Z' || state == 'X' {
        return None;
    }
    for _ in 0..18 {
        it.next()?;
    }
    let ticks = it.next()?;
    ticks.parse::<i64>().ok()
}

// SAFETY: `killpg(2)` with a numeric pgid and signal is always memory-safe;
// the return value only reports whether a process in the group was signalled.
fn kill_group(pgid: u32, sig: i32) {
    unsafe {
        libc::killpg(pgid as libc::pid_t, sig);
    }
}

// SAFETY: `waitpid(2)` with WNOHANG is a non-blocking, memory-safe reap of the
// given child; we ignore the status because the run row already records it.
fn reap(pid: u32) {
    unsafe {
        let mut status: libc::c_int = 0;
        libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG);
    }
}

/// Whether an engine exited normally (code) or via a signal.
fn exit_reason(status: std::process::ExitStatus) -> String {
    match status.code() {
        Some(c) => format!("exit code {c}"),
        None => match status.signal() {
            Some(s) => format!("signal {s}"),
            None => "abnormal exit".to_string(),
        },
    }
}

/// Last `n` lines of a file, joined; empty string on any read failure.
fn tail_of(path: &Path, n: usize) -> String {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return String::new(),
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// Hand-rolled HTTP/1.1 GET; returns true iff the response status is 2xx.
fn probe_health(target: &HealthTarget) -> bool {
    let host_header = format!("{}:{}", target.host, target.port);
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        target.path, host_header
    );
    let addr = format!("{}:{}", target.host, target.port);
    let addrs = match addr.to_socket_addrs() {
        Ok(a) => a,
        Err(_) => return false,
    };
    for a in addrs {
        let mut stream = match TcpStream::connect_timeout(&a, CONNECT_TIMEOUT) {
            Ok(s) => s,
            Err(_) => continue,
        };
        if stream.set_read_timeout(Some(HEALTH_READ_TIMEOUT)).is_err() {
            continue;
        }
        if stream.write_all(req.as_bytes()).is_err() {
            continue;
        }
        let mut resp = String::new();
        if stream.read_to_string(&mut resp).is_err() {
            continue;
        }
        return matches!(first_line_status(&resp), Some(200..=299));
    }
    false
}

/// Parse the status code from the first line of an HTTP response ("HTTP/1.1 200 OK").
fn first_line_status(resp: &str) -> Option<u16> {
    let first = resp.lines().next()?;
    let mut parts = first.split_whitespace();
    let _version = parts.next()?;
    let code = parts.next()?;
    code.parse::<u16>().ok()
}
