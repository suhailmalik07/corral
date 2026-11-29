//! Command-line interface for the corral library: the same engine/config
//! registry and lifecycle supervisor the dashboard uses, without a GUI.
//!
//! ```
//! corral engines                                # list engines, mark missing programs
//! corral seed [--root PATH]                     # register discovered engines + configs
//! corral configs                                # list configs
//! corral config-save --name N --engine E --model M [--ctx N] [--port 18090] \
//!     [--extra '["--effort","high"]'] [--env '{"A":"1"}'] \
//!     [--template '["--port","{port}"]'] [--workdir DIR] [--effort high]
//! corral load <id>                              # start the engine for a config
//! corral unload                                 # stop the running engine
//! corral up [name|id]                           # engine + sidecar + proxy
//! corral down                                   # stop proxy, sidecar, engine
//! corral services [--json]                      # show sidecar + proxy state
//! corral status [--json]                        # show engine + services
//! corral code <claude|opencode|pi> [--dry-run] [args...]
//! corral logs                                   # tail the current run logs
//! ```

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitCode;

use corral::error::ControlError;
use corral::seed::seed_stack;
use corral::services::{ServiceManager, ServiceStatus};
use corral::stack::Stack;
use corral::store::{
    default_log_dir, Config, Store, DEFAULT_PORT, RUN_KIND_ENGINE, RUN_KIND_PROXY, RUN_KIND_SIDECAR,
};
use corral::supervisor::Supervisor;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: &[String]) -> Result<(), ControlError> {
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        print_usage();
        return Ok(());
    };
    match cmd {
        "engines" => cmd_engines(&args[1..]),
        "seed" => cmd_seed(&args[1..]),
        "configs" => cmd_configs(&args[1..]),
        "config-save" => cmd_config_save(&args[1..]),
        "load" => cmd_load(&args[1..]),
        "unload" => cmd_unload(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "up" => cmd_up(&args[1..]),
        "down" => cmd_down(&args[1..]),
        "services" => cmd_services(&args[1..]),
        "code" => cmd_code(&args[1..]),
        "settings" => cmd_settings(&args[1..]),
        "logs" => cmd_logs(&args[1..]),
        "help" | "--help" | "-h" => {
            print_usage();
            Ok(())
        }
        other => Err(ControlError::Invalid(format!("unknown command: {other}"))),
    }
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

/// Fetch the value following a `--flag` (advancing `i` past both).
fn take_value(args: &[String], i: &mut usize, flag: &str) -> Result<String, ControlError> {
    let v = args
        .get(*i + 1)
        .ok_or_else(|| ControlError::Invalid(format!("{flag} needs a value")))?;
    *i += 2;
    Ok(v.clone())
}

/// Build the engine supervisor + service manager stack over `store`.
fn stack<'a>(store: &'a Store) -> Stack<'a> {
    let supervisor = Supervisor::new(store, default_log_dir());
    let services = ServiceManager::new(store, default_log_dir());
    Stack::new(supervisor, services)
}

fn cmd_engines(args: &[String]) -> Result<(), ControlError> {
    let json = has_flag(args, "--json");
    let store = Store::open_default()?;
    let engines = store.list_engines()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&engines)?);
        return Ok(());
    }

    if engines.is_empty() {
        println!("(no engines registered; run `corral seed`)");
    }
    for e in &engines {
        // Mark based on the stored program path (seeded engines store absolute
        // paths, so this is the authoritative existence check).
        let exists = std::path::Path::new(&e.program).exists();
        let mark = if exists { "ok" } else { "MISSING" };
        println!("{:<28} {:<8} {}", e.name, mark, e.program);
    }
    Ok(())
}

fn cmd_seed(args: &[String]) -> Result<(), ControlError> {
    let mut root = current_root();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--root" => root = PathBuf::from(take_value(args, &mut i, "--root")?),
            other => {
                return Err(ControlError::Invalid(format!(
                    "unexpected argument: {other}"
                )))
            }
        }
    }
    let store = Store::open_default()?;
    let report = seed_stack(&store, &root)?;
    println!(
        "seeded {} engine(s), {} launcher(s), {} config(s) from {}",
        report.engines_added,
        report.launchers_added,
        report.configs_added,
        root.display()
    );
    Ok(())
}

fn cmd_configs(args: &[String]) -> Result<(), ControlError> {
    let json = has_flag(args, "--json");
    let store = Store::open_default()?;
    let configs = store.list_configs()?;

    if json {
        println!("{}", serde_json::to_string_pretty(&configs)?);
        return Ok(());
    }

    if configs.is_empty() {
        println!("(no configs; run `corral seed` or `corral config-save ...`)");
    }
    for c in &configs {
        let id = c.id.unwrap_or(0);
        let ctx = c.ctx.map(|v| v.to_string()).unwrap_or_else(|| "-".into());
        let template = if c.arg_template.is_some() {
            "template"
        } else {
            "-"
        };
        println!(
            "{:<4} {:<22} engine {:<4} ctx {:<8} port {:<6} {:<8} {}",
            id, c.name, c.engine_id, ctx, c.port, template, c.model_path
        );
    }
    Ok(())
}

fn cmd_config_save(args: &[String]) -> Result<(), ControlError> {
    let mut name: Option<String> = None;
    let mut engine_ref: Option<String> = None;
    let mut model: Option<String> = None;
    let mut ctx: Option<i64> = None;
    let mut port: u16 = DEFAULT_PORT;
    let mut extra: Vec<String> = Vec::new();
    let mut env: BTreeMap<String, String> = BTreeMap::new();
    let mut arg_template: Option<Vec<String>> = None;
    let mut workdir: Option<String> = None;
    let mut proxy_effort: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let flag = args[i].clone();
        match flag.as_str() {
            "--name" => name = Some(take_value(args, &mut i, "--name")?),
            "--engine" => engine_ref = Some(take_value(args, &mut i, "--engine")?),
            "--model" => model = Some(take_value(args, &mut i, "--model")?),
            "--ctx" => {
                let v = take_value(args, &mut i, "--ctx")?;
                ctx = Some(
                    v.parse()
                        .map_err(|_| ControlError::Invalid(format!("invalid --ctx: {v}")))?,
                );
            }
            "--port" => {
                let v = take_value(args, &mut i, "--port")?;
                port = v
                    .parse()
                    .map_err(|_| ControlError::Invalid(format!("invalid --port: {v}")))?;
            }
            "--extra" => {
                let v = take_value(args, &mut i, "--extra")?;
                extra = serde_json::from_str(&v)
                    .map_err(|e| ControlError::Invalid(format!("invalid --extra JSON: {e}")))?;
            }
            "--env" => {
                let v = take_value(args, &mut i, "--env")?;
                env = serde_json::from_str(&v)
                    .map_err(|e| ControlError::Invalid(format!("invalid --env JSON: {e}")))?;
            }
            "--template" => {
                let v = take_value(args, &mut i, "--template")?;
                arg_template =
                    Some(serde_json::from_str(&v).map_err(|e| {
                        ControlError::Invalid(format!("invalid --template JSON: {e}"))
                    })?);
            }
            "--workdir" => workdir = Some(take_value(args, &mut i, "--workdir")?),
            "--effort" => proxy_effort = Some(take_value(args, &mut i, "--effort")?),
            other => {
                return Err(ControlError::Invalid(format!(
                    "unexpected argument: {other}"
                )))
            }
        }
    }

    let name = name.ok_or_else(|| ControlError::Invalid("--name is required".into()))?;
    let engine_ref =
        engine_ref.ok_or_else(|| ControlError::Invalid("--engine is required".into()))?;
    let model = model.unwrap_or_default();

    let store = Store::open_default()?;
    let engine_id = resolve_engine(&store, &engine_ref)?;
    let existing = store.get_config_by_name(&name)?;

    let config = Config {
        id: existing.as_ref().and_then(|c| c.id),
        name: name.clone(),
        engine_id,
        model_path: model,
        ctx,
        port,
        extra_args: extra,
        env,
        arg_template,
        workdir,
        proxy_effort,
        created_at: existing.map(|c| c.created_at).unwrap_or(0),
        updated_at: 0,
    };
    let id = store.save_config(&config)?;
    println!("saved config {id} ({name})");
    Ok(())
}

fn cmd_load(args: &[String]) -> Result<(), ControlError> {
    let id_str = args
        .first()
        .ok_or_else(|| ControlError::Invalid("load needs a config id".into()))?;
    let id: i64 = id_str
        .parse()
        .map_err(|_| ControlError::Invalid(format!("invalid config id: {id_str}")))?;
    let store = Store::open_default()?;
    let sup = Supervisor::new(&store, default_log_dir());
    let run = sup.load(id)?;
    println!("loaded config {id}: pid {} ({})", run.pid, run.status);
    Ok(())
}

fn cmd_unload(_args: &[String]) -> Result<(), ControlError> {
    let store = Store::open_default()?;
    let sup = Supervisor::new(&store, default_log_dir());
    sup.unload()?;
    println!("unloaded");
    Ok(())
}

fn cmd_up(args: &[String]) -> Result<(), ControlError> {
    let name = args
        .first()
        .ok_or_else(|| ControlError::Invalid("up needs a config name or id".into()))?;
    let store = Store::open_default()?;
    let config_id = resolve_config(&store, name)?;
    stack(&store).up(config_id)?;
    println!("stack up");
    Ok(())
}

fn cmd_down(_args: &[String]) -> Result<(), ControlError> {
    let store = Store::open_default()?;
    stack(&store).down()?;
    println!("stack down");
    Ok(())
}

fn cmd_services(args: &[String]) -> Result<(), ControlError> {
    let json = has_flag(args, "--json");
    let store = Store::open_default()?;
    let status = stack(&store).status(true);

    if json {
        let v = serde_json::json!({
            "sidecar": status.sidecar,
            "proxy": status.proxy,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }

    print_service("sidecar", status.sidecar.as_ref());
    print_service("proxy", Some(&status.proxy));
    Ok(())
}

fn cmd_status(args: &[String]) -> Result<(), ControlError> {
    let json = has_flag(args, "--json");
    let store = Store::open_default()?;
    let status = stack(&store).status(true);

    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
        return Ok(());
    }

    match (&status.engine.run, status.engine.engine_running) {
        (Some(run), true) => {
            println!(
                "engine : running (config {}, pid {}, status {})",
                run.config_id, run.pid, run.status
            );
        }
        (Some(run), false) => {
            println!(
                "engine : stale run #{} (pid {}, not running)",
                run.id.unwrap_or(0),
                run.pid
            );
        }
        _ => println!("engine : down"),
    }
    if let Some(c) = &status.engine.config {
        println!("model  : {} (port {})", c.model_path, c.port);
    }
    print_service("sidecar", status.sidecar.as_ref());
    print_service("proxy", Some(&status.proxy));
    Ok(())
}

fn cmd_code(args: &[String]) -> Result<(), ControlError> {
    // `--dry-run` may appear before or after the tool; never forward it to the
    // agent (none of them understand it).
    let mut rest: Vec<String> = Vec::with_capacity(args.len());
    let mut dry_run = false;
    for a in args {
        if a == "--dry-run" {
            dry_run = true;
        } else {
            rest.push(a.clone());
        }
    }
    let tool = rest
        .first()
        .ok_or_else(|| ControlError::Invalid("code needs a tool (claude|opencode|pi)".into()))?;
    corral::code::run(tool, &rest[1..], dry_run)
}

fn cmd_logs(_args: &[String]) -> Result<(), ControlError> {
    let store = Store::open_default()?;
    let mut files = Vec::new();
    for kind in [RUN_KIND_ENGINE, RUN_KIND_SIDECAR, RUN_KIND_PROXY] {
        if let Some(run) = store.active_run_by_kind(kind)? {
            if let Some(path) = run.log_path {
                files.push(path);
            }
        }
    }
    if files.is_empty() {
        println!("(no running services; nothing to tail)");
        return Ok(());
    }

    // Replace this process with `tail -F <log>…`.
    let mut cmd = std::process::Command::new("tail");
    cmd.arg("-F").args(&files);
    // SAFETY: `exec` replaces this process; it returns only on failure.
    let err = cmd.exec();
    Err(ControlError::Spawn(format!("exec tail: {err}")))
}

fn cmd_settings(args: &[String]) -> Result<(), ControlError> {
    let store = Store::open_default()?;
    let keys = [
        "use_sidecar",
        "front_port",
        "engine_port",
        "proxy_port",
        "proxy_effort",
        "proxy_script",
        "sidecar_bin",
        "sidecar_dir",
    ];

    if !args.iter().any(|a| a == "--set") {
        for key in keys {
            match store.get_setting(key)? {
                Some(v) => println!("{key}={v}"),
                None => println!("{key}={} (default)", store.setting(key).unwrap_or_default()),
            }
        }
        return Ok(());
    }

    let mut i = 0;
    while i < args.len() {
        if args[i] != "--set" {
            i += 1;
            continue;
        }
        let kv = args
            .get(i + 1)
            .ok_or_else(|| ControlError::Invalid("--set needs KEY=VALUE".into()))?;
        let (key, value) = kv
            .split_once('=')
            .ok_or_else(|| ControlError::Invalid(format!("expected KEY=VALUE, got {kv}")))?;
        if !keys.contains(&key) {
            return Err(ControlError::Invalid(format!(
                "unknown setting '{key}' (one of: {})",
                keys.join(", ")
            )));
        }
        match key {
            "use_sidecar" => {
                let ok = matches!(value, "0" | "1" | "true" | "false");
                if !ok {
                    return Err(ControlError::Invalid("use_sidecar must be 0 or 1".into()));
                }
            }
            "front_port" | "engine_port" | "proxy_port" => {
                let port: u16 = value
                    .parse()
                    .map_err(|_| ControlError::Invalid(format!("{key} is not a port")))?;
                if port == 8090 && key != "front_port" {
                    return Err(ControlError::Invalid(format!(
                        "{key} cannot be the client port 8090"
                    )));
                }
            }
            "proxy_effort" => {
                let ok = matches!(
                    value,
                    "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "none"
                );
                if !ok {
                    return Err(ControlError::Invalid(
                        "proxy_effort must be minimal|low|medium|high|xhigh".into(),
                    ));
                }
            }
            _ => {}
        }
        store.set_setting(key, value)?;
        println!("{key}={value}");
        i += 2;
    }
    Ok(())
}

fn print_service(name: &str, s: Option<&ServiceStatus>) {
    match s {
        None => println!("{name}: disabled"),
        Some(s) => {
            let state = if s.external {
                "external"
            } else if s.managed {
                "running"
            } else {
                "down"
            };
            let pid = s.pid.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
            println!("{name}: {state} (pid {pid}, port {})", s.port);
        }
    }
}

fn resolve_engine(store: &Store, s: &str) -> Result<i64, ControlError> {
    if let Ok(id) = s.parse::<i64>() {
        if store.get_engine(id).is_ok() {
            return Ok(id);
        }
    }
    match store.get_engine_by_name(s)? {
        Some(e) => Ok(e.id.unwrap_or(0)),
        None => Err(ControlError::NotFound(format!(
            "engine '{s}' not found (run `corral seed` first?)"
        ))),
    }
}

fn resolve_config(store: &Store, s: &str) -> Result<i64, ControlError> {
    if let Ok(id) = s.parse::<i64>() {
        if store.get_config(id).is_ok() {
            return Ok(id);
        }
    }
    match store.get_config_by_name(s)? {
        Some(c) => Ok(c.id.unwrap_or(0)),
        None => Err(ControlError::NotFound(format!(
            "config '{s}' not found (run `corral seed` first?)"
        ))),
    }
}

fn current_root() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn print_usage() {
    println!("{USAGE}");
}

const USAGE: &str = r#"corral — local model corral: engine/config registry, lifecycle supervisor and
code-launch helpers for the ie-serve / llama.cpp stack.

usage:
  corral engines                                list engines (mark missing programs)
  corral seed [--root PATH]                     register discovered engines + configs
  corral configs                                list configs
  corral config-save --name N --engine E --model M
                [--ctx N] [--port 18090]
                [--extra '["--effort","high"]'] [--env '{"A":"1"}']
                [--template '["--port","{port}"]'] [--workdir DIR] [--effort high]
  corral load <id>                              start the engine for a config
  corral unload                                 stop the running engine
  corral up [name|id]                           engine + sidecar + proxy
  corral down                                   stop proxy, sidecar, engine
  corral services [--json]                      show sidecar + proxy state
  corral status [--json]                        show engine + services
  corral code <claude|opencode|pi> [--dry-run] [args...]
  corral settings [--set KEY=VALUE ...]         show or change ports/flags
  corral logs                                   tail the current run logs
"#;
