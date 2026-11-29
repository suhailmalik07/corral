//! Engine lifecycle: start one engine at a time, wait for readiness, stop it.
//!
//! The process is launched in its own session/process group (`setsid`) with core
//! dumps disabled (`RLIMIT_CORE` 0, so a GPU crash does not write a ~15 GB
//! `gpucore.<pid>` file). stdout/stderr are redirected to a per-run log file.
//! All of those primitives live in [`crate::proc`] and are shared with the
//! service supervisors (sidecar + proxy).
//!
//! # Safety (process identity)
//!
//! To guarantee this crate only ever signals the process group it actually
//! started, each run records `pid` plus the `/proc/<pid>/stat` field 22
//! (`start_ticks`). A process "matches" a run only when the current ticks equal
//! the recorded ones; if a pid has been recycled (or the process has become a
//! zombie), the run is treated as not-running and is never signalled.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::ControlError;
use crate::now_unix;
use crate::proc;
use crate::store::{
    Config, Engine, Run, Store, RUN_FAILED, RUN_KIND_ENGINE, RUN_READY, RUN_STARTING, RUN_STOPPED,
};

const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(300);
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(240);
const UNLOAD_GRACE: Duration = Duration::from_secs(20);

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

/// Owns a borrowed store handle and launches/stops engines. Use from a single
/// thread.
pub struct Supervisor<'a> {
    store: &'a Store,
    log_dir: PathBuf,
    poll_interval: Duration,
    ready_timeout: Duration,
    health_override: Option<HealthTarget>,
}

impl<'a> Supervisor<'a> {
    /// Create a supervisor with the default poll interval (300 ms) and readiness
    /// timeout (240 s).
    pub fn new(store: &'a Store, log_dir: PathBuf) -> Self {
        Self::with_timeouts(store, log_dir, DEFAULT_POLL_INTERVAL, DEFAULT_READY_TIMEOUT)
    }

    /// Create a supervisor with explicit poll interval and readiness timeout
    /// (used by the tests to keep them fast).
    pub fn with_timeouts(
        store: &'a Store,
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
        self.store
    }

    /// Load (start) the engine for `config_id` and wait until its health
    /// endpoint answers 2xx. Returns the ready [`Run`], or a typed error.
    ///
    /// * Refuses with [`ControlError::AlreadyRunning`] if an active run's
    ///   process still matches, and [`ControlError::PortBusy`] if the port is
    ///   already listening (protecting a hand-started engine).
    /// * Validates the program (and model, unless a template config) exists,
    ///   then builds the command via [`build_command`] (no shell), puts the
    ///   child in its own process group with core dumps disabled, and redirects
    ///   its output to a log.
    /// * Polls the health endpoint; on child exit, timeout, or readiness, marks
    ///   the run accordingly.
    pub fn load(&self, config_id: i64) -> Result<Run, ControlError> {
        let config = self.store.get_config(config_id)?;
        let engine = self.store.get_engine(config.engine_id)?;

        // 1a. Refuse if an active run still matches (pid + start ticks).
        if let Some(active) = self.store.active_run()? {
            if proc::pid_matches(active.pid, active.start_ticks) {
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
        if proc::is_port_busy(config.port) {
            return Err(ControlError::PortBusy(config.port));
        }

        // 2. Validate the program (and model, unless a template config whose
        // model_path is informational) exists.
        if proc::looks_like_path(&engine.program) && !Path::new(&engine.program).exists() {
            return Err(ControlError::NotFound(format!(
                "engine program not found: {}",
                engine.program
            )));
        }
        if config.arg_template.is_none() && !Path::new(&config.model_path).exists() {
            return Err(ControlError::NotFound(format!(
                "model file not found: {}",
                config.model_path
            )));
        }

        let (program, args, env) = build_command(&engine, &config)?;

        // Reserve the run row first so its id can name the log file.
        let started_at = now_unix();
        let run_id = self.store.insert_run(&Run {
            id: None,
            config_id,
            kind: RUN_KIND_ENGINE.to_string(),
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
        let workdir = config
            .workdir
            .as_deref()
            .map(Path::new)
            .or_else(|| engine.workdir.as_deref().map(Path::new));
        let mut child =
            proc::spawn_owned(&program, &args, &env, workdir, log_file).map_err(|e| {
                let _ = self
                    .store
                    .finish_run(run_id, RUN_FAILED, Some(&format!("spawn: {e}")));
                ControlError::Spawn(format!("{program}: {e}"))
            })?;
        let pid = child.id();
        // `setsid` makes the child its own process-group leader, so pgid == pid.
        let pgid = pid;
        let start_ticks = proc::read_start_ticks(pid);
        self.store
            .update_run_start(run_id, pid, pgid, start_ticks, &log_path_str)?;

        let health = self.health_target(&engine, &config);
        let deadline = Instant::now() + self.ready_timeout;

        // 4. Poll the health endpoint until 2xx, child exit, or timeout.
        loop {
            if let Some(status) = child.try_wait()? {
                let reason = proc::exit_reason(status);
                let tail = proc::tail_of(&log_path, 40);
                let _ = self.store.finish_run(run_id, RUN_FAILED, Some(&reason));
                return Err(ControlError::EngineExited {
                    reason,
                    log_tail: tail,
                });
            }
            if proc::http_ok(&health.host, health.port, &health.path) {
                let _ = self.store.finish_run(run_id, RUN_READY, None);
                return Ok(Run {
                    id: Some(run_id),
                    config_id,
                    kind: RUN_KIND_ENGINE.to_string(),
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
        if !proc::pid_matches(run.pid, run.start_ticks) {
            self.store
                .finish_run(id, RUN_STOPPED, Some("process already gone"))?;
            return Ok(());
        }

        let pgid = run.pgid.unwrap_or(run.pid);
        proc::terminate(run.pid, pgid, run.start_ticks, UNLOAD_GRACE);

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
            Some(r) => (proc::pid_matches(r.pid, r.start_ticks), Some(r.pid)),
            None => (false, None),
        };

        let config = match &run {
            Some(r) => self.store.get_config(r.config_id).ok(),
            None => None,
        };

        let port_open = config
            .as_ref()
            .map(|c| proc::is_port_busy(c.port))
            .unwrap_or(false);

        let health_ok = if health_probe {
            match (&config, &run) {
                (Some(c), Some(_)) => match self.store.get_engine(c.engine_id).ok() {
                    Some(engine) => {
                        let t = self.health_target(&engine, c);
                        proc::http_ok(&t.host, t.port, &t.path)
                    }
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
}

/// The placeholders understood by [`substitute_template`] / [`build_command`].
const PLACEHOLDERS: [&str; 4] = ["model", "ctx", "port", "workdir"];

/// Build the command line for an engine + config, as a pure function.
///
/// `(program, args, env)` for one launch, before spawning.
pub type CommandParts = (String, Vec<String>, Vec<(String, String)>);

/// Returns `(program, args, env)`. When `config.arg_template` is set, `args` is
/// the template with placeholders substituted (empty optionals dropped) and the
/// default `--model/--ctx/--port` construction is not used; otherwise `args` is
/// `base_args`, then `--model <path>`, `--ctx <n>` (when set), `--port <n>`,
/// then `extra_args`. Nothing is shell-parsed.
pub fn build_command(engine: &Engine, config: &Config) -> Result<CommandParts, ControlError> {
    let workdir = config.workdir.as_deref().or(engine.workdir.as_deref());
    let args = match &config.arg_template {
        Some(template) => substitute_template(
            template,
            &config.model_path,
            config.ctx,
            config.port,
            workdir,
        )?,
        None => {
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
            args
        }
    };

    let env: Vec<(String, String)> = config
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();

    Ok((engine.program.clone(), args, env))
}

/// Substitute `{model}`, `{ctx}`, `{port}` and `{workdir}` placeholders in a
/// template, one token at a time.
///
/// * `{model}` → `model_path` (a token whose value is empty is dropped).
/// * `{ctx}` → `ctx` (dropped when `None`).
/// * `{port}` → `port` (always present).
/// * `{workdir}` → `workdir` (dropped when `None`).
/// * Any other `{name}` is a [`ControlError::Invalid`].
pub fn substitute_template(
    template: &[String],
    model_path: &str,
    ctx: Option<i64>,
    port: u16,
    workdir: Option<&str>,
) -> Result<Vec<String>, ControlError> {
    let mut out = Vec::with_capacity(template.len());
    for token in template {
        // An empty optional placeholder drops the token entirely.
        if let Some(expanded) = expand_token(token, model_path, ctx, port, workdir)? {
            out.push(expanded);
        }
    }
    Ok(out)
}

/// Expand a single template token, or `None` if it resolves to an empty value
/// and must be dropped.
fn expand_token(
    token: &str,
    model_path: &str,
    ctx: Option<i64>,
    port: u16,
    workdir: Option<&str>,
) -> Result<Option<String>, ControlError> {
    if !token.contains('{') {
        return Ok(Some(token.to_string()));
    }
    // Validate placeholders before substituting anything.
    for name in placeholder_names(token) {
        if !PLACEHOLDERS.contains(&name) {
            return Err(ControlError::Invalid(format!(
                "unknown template placeholder {{{name}}}"
            )));
        }
    }

    let mut s = token.to_string();
    for (name, value) in [
        ("model", Some(model_path.to_string())),
        ("ctx", ctx.map(|c| c.to_string())),
        ("port", Some(port.to_string())),
        ("workdir", workdir.map(str::to_string)),
    ] {
        let marker = format!("{{{name}}}");
        if !s.contains(&marker) {
            continue;
        }
        match value {
            None => return Ok(None),
            Some(v) if v.is_empty() => return Ok(None),
            Some(v) => s = s.replace(&marker, &v),
        }
    }
    Ok(Some(s))
}

/// The placeholder names inside a token, in order (`"a{b}{c}"` → `["b", "c"]`).
fn placeholder_names(token: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut rest = token;
    while let Some(start) = rest.find('{') {
        match rest[start..].find('}') {
            Some(end) => {
                names.push(&rest[start + 1..start + end]);
                rest = &rest[start + end + 1..];
            }
            None => break, // unterminated '{': treat the rest literally
        }
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn engine(program: &str) -> Engine {
        Engine {
            id: None,
            name: "e".into(),
            program: program.into(),
            workdir: None,
            base_args: Vec::new(),
            health_path: "/v1/models".into(),
            notes: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    fn config(model: &str) -> Config {
        Config {
            id: None,
            name: "c".into(),
            engine_id: 1,
            model_path: model.into(),
            ctx: None,
            port: 18090,
            extra_args: Vec::new(),
            env: BTreeMap::new(),
            arg_template: None,
            workdir: None,
            proxy_effort: None,
            created_at: 0,
            updated_at: 0,
        }
    }

    #[test]
    fn template_substitutes_all_placeholders() {
        let template = vec![
            "{model}".to_string(),
            "--port".into(),
            "{port}".into(),
            "--ctx".into(),
            "{ctx}".into(),
            "--workdir".into(),
            "{workdir}".into(),
        ];
        let args =
            substitute_template(&template, "/m.gguf", Some(204800), 18090, Some("/wd")).unwrap();
        assert_eq!(
            args,
            vec![
                "/m.gguf",
                "--port",
                "18090",
                "--ctx",
                "204800",
                "--workdir",
                "/wd",
            ]
        );
    }

    #[test]
    fn template_drops_missing_ctx() {
        let template = vec![
            "--port".to_string(),
            "{port}".to_string(),
            "{ctx}".to_string(),
            "--tail".to_string(),
        ];
        let args = substitute_template(&template, "/m.gguf", None, 18090, None).unwrap();
        assert_eq!(args, vec!["--port", "18090", "--tail"]);
    }

    #[test]
    fn template_drops_empty_model_and_workdir() {
        let template = vec!["{model}".to_string(), "{workdir}".to_string()];
        let args = substitute_template(&template, "", None, 18090, None).unwrap();
        assert!(args.is_empty());
    }

    #[test]
    fn template_unknown_placeholder_is_error() {
        let template = vec!["--x".to_string(), "{nope}".to_string()];
        let err = substitute_template(&template, "/m.gguf", None, 18090, None).unwrap_err();
        assert!(matches!(err, ControlError::Invalid(_)), "got {err:?}");
    }

    #[test]
    fn build_command_uses_template_instead_of_defaults() {
        let mut c = config("/m.gguf");
        c.arg_template = Some(vec!["{model}".into(), "--port".into(), "{port}".into()]);
        let (program, args, _env) = build_command(&engine("/bin/ie-serve"), &c).unwrap();
        assert_eq!(program, "/bin/ie-serve");
        assert_eq!(args, vec!["/m.gguf", "--port", "18090"]);
    }
}
