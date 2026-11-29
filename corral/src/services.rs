//! Service supervisors: the `ie-sidecar` guard proxy and the Claude proxy.
//!
//! Both are supervised with the same safety rules as the engine
//! ([`crate::supervisor`]): launched in their own session/process group with
//! core dumps disabled, identified by pid + `/proc` start-ticks, and only ever
//! signalled when that identity still matches. A port that is already answering
//! from an *unmanaged* process (for example the `model.sh` sidecar) is reported
//! as external and is never adopted or killed.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::ControlError;
use crate::now_unix;
use crate::proc;
use crate::store::{
    Run, Store, RUN_FAILED, RUN_KIND_PROXY, RUN_KIND_SIDECAR, RUN_READY, RUN_STARTING, RUN_STOPPED,
};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(300);
const SIDECAR_READY_TIMEOUT: Duration = Duration::from_secs(60);
const PROXY_READY_TIMEOUT: Duration = Duration::from_secs(30);
const BUILD_TIMEOUT: Duration = Duration::from_secs(600);
const STOP_GRACE: Duration = Duration::from_secs(10);

/// A snapshot of one service's state.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ServiceStatus {
    /// [`RUN_KIND_SIDECAR`] or [`RUN_KIND_PROXY`].
    pub kind: String,
    /// Whether an active managed run's process is alive and identity-matching.
    pub managed: bool,
    /// The managed process pid, when there is one.
    pub pid: Option<u32>,
    /// The port this service fronts (front port for the sidecar, proxy port for
    /// the proxy).
    pub port: u16,
    /// Whether that port answered `/v1/models` (2xx) right now.
    pub health_ok: bool,
    /// Whether the port is answered by a process this crate did not start.
    pub external: bool,
}

/// Supervises the sidecar and proxy services, borrowing the shared store.
pub struct ServiceManager<'a> {
    store: &'a Store,
    log_dir: PathBuf,
    poll_interval: Duration,
    sidecar_timeout: Duration,
    proxy_timeout: Duration,
    build_timeout: Duration,
}

impl<'a> ServiceManager<'a> {
    /// Create a manager with default poll interval (300 ms) and readiness
    /// timeouts (sidecar 60 s, proxy 30 s).
    pub fn new(store: &'a Store, log_dir: PathBuf) -> Self {
        Self::with_timeouts(
            store,
            log_dir,
            DEFAULT_POLL_INTERVAL,
            SIDECAR_READY_TIMEOUT,
            PROXY_READY_TIMEOUT,
        )
    }

    /// Create a manager with explicit timeouts (used by the tests).
    pub fn with_timeouts(
        store: &'a Store,
        log_dir: PathBuf,
        poll_interval: Duration,
        sidecar_timeout: Duration,
        proxy_timeout: Duration,
    ) -> Self {
        ServiceManager {
            store,
            log_dir,
            poll_interval,
            sidecar_timeout,
            proxy_timeout,
            build_timeout: BUILD_TIMEOUT,
        }
    }

    /// Start the sidecar (`ie-sidecar`), building it first if the binary is
    /// missing. Returns `Ok(None)` when the front port is already answered by an
    /// external process (never adopted), `Ok(Some(run))` on success.
    ///
    /// `engine_port` is the port the engine is actually serving on (its config
    /// port), used for `IE_SIDECAR_UPSTREAM`.
    pub fn start_sidecar(
        &self,
        config_id: i64,
        engine_port: u16,
    ) -> Result<Option<Run>, ControlError> {
        let front_port = self.port_setting("front_port")?;
        if proc::http_ok("127.0.0.1", front_port, "/v1/models") {
            return Ok(None);
        }

        let sidecar_bin = self.store.setting("sidecar_bin")?;
        if !Path::new(&sidecar_bin).exists() {
            self.build_sidecar()?;
        }

        let env = vec![
            (
                "IE_SIDECAR_LISTEN".to_string(),
                format!("127.0.0.1:{front_port}"),
            ),
            (
                "IE_SIDECAR_UPSTREAM".to_string(),
                format!("http://127.0.0.1:{engine_port}"),
            ),
            ("RUST_LOG".to_string(), "info".to_string()),
        ];

        self.start_service(
            RUN_KIND_SIDECAR,
            "sidecar",
            config_id,
            &sidecar_bin,
            &[],
            &env,
            None,
            "127.0.0.1",
            front_port,
            self.sidecar_timeout,
        )
        .map(Some)
    }

    /// Start the Claude proxy (`python3 -I <proxy_script>`). Returns `Ok(None)`
    /// when the proxy port is already answered externally, `Ok(Some(run))` on
    /// success.
    pub fn start_proxy(&self, config_id: i64, effort: &str) -> Result<Option<Run>, ControlError> {
        let proxy_port = self.port_setting("proxy_port")?;
        let front_port = self.port_setting("front_port")?;
        if proc::http_ok("127.0.0.1", proxy_port, "/v1/models") {
            return Ok(None);
        }

        let proxy_script = self.store.setting("proxy_script")?;
        let mut env = vec![
            ("PROXY_DEBUG".to_string(), "1".to_string()),
            ("REASONING_EFFORT".to_string(), effort.to_string()),
            ("PORT".to_string(), proxy_port.to_string()),
            (
                "UPSTREAM".to_string(),
                format!("http://127.0.0.1:{front_port}/v1"),
            ),
        ];
        // PROXY_DUMP passes through from the environment when set.
        if let Ok(dump) = std::env::var("PROXY_DUMP") {
            if !dump.is_empty() {
                env.push(("PROXY_DUMP".to_string(), dump));
            }
        }
        let args = vec!["-I".to_string(), proxy_script];

        self.start_service(
            RUN_KIND_PROXY,
            "proxy",
            config_id,
            "python3",
            &args,
            &env,
            None,
            "127.0.0.1",
            proxy_port,
            self.proxy_timeout,
        )
        .map(Some)
    }

    /// Stop the running service of `kind` (sidecar or proxy). Only signals a
    /// pid + start-ticks match; an external process is never touched.
    pub fn stop(&self, kind: &str) -> Result<(), ControlError> {
        let Some(run) = self.store.active_run_by_kind(kind)? else {
            return Ok(());
        };
        let Some(id) = run.id else {
            return Ok(());
        };
        if !proc::pid_matches(run.pid, run.start_ticks) {
            self.store
                .finish_run(id, RUN_STOPPED, Some("process already gone"))?;
            return Ok(());
        }
        let pgid = run.pgid.unwrap_or(run.pid);
        proc::terminate(run.pid, pgid, run.start_ticks, STOP_GRACE);
        self.store.finish_run(id, RUN_STOPPED, None)?;
        Ok(())
    }

    /// Snapshot of a service's state.
    pub fn status(&self, kind: &str, port: u16) -> ServiceStatus {
        let run = self.store.active_run_by_kind(kind).ok().flatten();
        let (managed, pid) = match &run {
            Some(r) => (proc::pid_matches(r.pid, r.start_ticks), Some(r.pid)),
            None => (false, None),
        };
        let health_ok = proc::http_ok("127.0.0.1", port, "/v1/models");
        let external = health_ok && !managed;
        ServiceStatus {
            kind: kind.to_string(),
            managed,
            pid,
            port,
            health_ok,
            external,
        }
    }

    /// Build the sidecar binary in `sidecar_dir`, capturing output to a log.
    fn build_sidecar(&self) -> Result<(), ControlError> {
        let sidecar_dir = self.store.setting("sidecar_dir")?;
        let sidecar_bin = self.store.setting("sidecar_bin")?;
        std::fs::create_dir_all(&self.log_dir)?;
        let log_path = self
            .log_dir
            .join(format!("sidecar-build-{}.log", now_unix()));
        let log_file = std::fs::File::create(&log_path)?;

        let args = vec![
            "build".to_string(),
            "--release".to_string(),
            "--quiet".to_string(),
        ];
        let mut child =
            proc::spawn_owned("cargo", &args, &[], Some(Path::new(&sidecar_dir)), log_file)
                .map_err(|e| ControlError::Spawn(format!("cargo build: {e}")))?;

        let deadline = Instant::now() + self.build_timeout;
        let outcome = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let pid = child.id();
                        proc::kill_group(pid, libc::SIGKILL);
                        let _ = child.wait();
                        return Err(ControlError::Build {
                            log_tail: format!("timed out after {} s", self.build_timeout.as_secs()),
                        });
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                Err(e) => return Err(ControlError::Spawn(format!("cargo build wait: {e}"))),
            }
        };

        if !outcome.success() {
            let tail = proc::tail_of(&log_path, 40);
            return Err(ControlError::Build { log_tail: tail });
        }
        if !Path::new(&sidecar_bin).exists() {
            return Err(ControlError::NotFound(format!(
                "sidecar binary still missing after build: {sidecar_bin}"
            )));
        }
        Ok(())
    }

    /// Shared spawn + wait-for-ready + record for both services.
    #[allow(clippy::too_many_arguments)]
    fn start_service(
        &self,
        kind: &str,
        service: &'static str,
        config_id: i64,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        workdir: Option<&Path>,
        host: &str,
        port: u16,
        timeout: Duration,
    ) -> Result<Run, ControlError> {
        let started_at = now_unix();
        let run_id = self.store.insert_run(&Run {
            id: None,
            config_id,
            kind: kind.to_string(),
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
            .join(format!("{kind}-{run_id}-{started_at}.log"));
        let log_file = std::fs::File::create(&log_path)?;
        let log_path_str = log_path.to_string_lossy().into_owned();

        let mut child = proc::spawn_owned(program, args, env, workdir, log_file).map_err(|e| {
            let _ = self
                .store
                .finish_run(run_id, RUN_FAILED, Some(&format!("spawn: {e}")));
            ControlError::Spawn(format!("{program}: {e}"))
        })?;
        let pid = child.id();
        let pgid = pid;
        let start_ticks = proc::read_start_ticks(pid);
        self.store
            .update_run_start(run_id, pid, pgid, start_ticks, &log_path_str)?;

        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = child.try_wait()? {
                let reason = proc::exit_reason(status);
                let tail = proc::tail_of(&log_path, 40);
                let _ = self.store.finish_run(run_id, RUN_FAILED, Some(&reason));
                return Err(ControlError::ServiceExited {
                    service,
                    reason,
                    log_tail: tail,
                });
            }
            if proc::http_ok(host, port, "/v1/models") {
                let _ = self.store.finish_run(run_id, RUN_READY, None);
                return Ok(Run {
                    id: Some(run_id),
                    config_id,
                    kind: kind.to_string(),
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
                proc::terminate(pid, pgid, start_ticks, Duration::from_millis(100));
                let tail = proc::tail_of(&log_path, 40);
                let _ = self.store.finish_run(
                    run_id,
                    RUN_FAILED,
                    Some("timed out waiting for readiness"),
                );
                return Err(ControlError::ServiceTimeout {
                    service,
                    log_tail: tail,
                });
            }
            std::thread::sleep(self.poll_interval);
        }
    }

    fn port_setting(&self, key: &str) -> Result<u16, ControlError> {
        let v = self.store.setting(key)?;
        v.parse::<u16>()
            .map_err(|_| ControlError::Invalid(format!("setting {key} is not a valid port: {v}")))
    }
}
