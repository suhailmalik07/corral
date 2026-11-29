//! Command-line interface for the corral library: the same engine/config
//! registry and lifecycle supervisor the dashboard uses, without a GUI.
//!
//! ```
//! corral engines                                # list engines, mark missing programs
//! corral seed [--root PATH]                     # register discovered engines
//! corral configs                                # list configs
//! corral config-save --name N --engine E --model M [--ctx N] [--port 18090] \
//!     [--extra '["--effort","high"]'] [--env '{"A":"1"}']
//! corral load <id>                              # start the engine for a config
//! corral unload                                 # stop the running engine
//! corral status [--json]                        # show what is running
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use corral::discover::seed_engines;
use corral::error::ControlError;
use corral::store::{default_log_dir, Config, Store, DEFAULT_PORT};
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
    let added = seed_engines(&store, &root)?;
    println!("seeded {added} engine(s) from {}", root.display());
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
        println!("(no configs; run `corral config-save ...`)");
    }
    for c in &configs {
        let id = c.id.unwrap_or(0);
        let ctx = c.ctx.map(|v| v.to_string()).unwrap_or_else(|| "-".into());
        println!(
            "{:<4} {:<24} engine {:<4} ctx {:<8} port {:<6} {}",
            id, c.name, c.engine_id, ctx, c.port, c.model_path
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
    let model = model.ok_or_else(|| ControlError::Invalid("--model is required".into()))?;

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
    let sup = supervisor()?;
    let run = sup.load(id)?;
    println!("loaded config {id}: pid {} ({})", run.pid, run.status);
    Ok(())
}

fn cmd_unload(_args: &[String]) -> Result<(), ControlError> {
    let sup = supervisor()?;
    sup.unload()?;
    println!("unloaded");
    Ok(())
}

fn cmd_status(args: &[String]) -> Result<(), ControlError> {
    let json = has_flag(args, "--json");
    let sup = supervisor()?;
    let st = sup.status(true);
    if json {
        println!("{}", serde_json::to_string_pretty(&st)?);
        return Ok(());
    }

    match (&st.run, st.engine_running) {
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
    if let Some(c) = &st.config {
        println!("model  : {} (port {})", c.model_path, c.port);
    }
    println!("port   : {}", if st.port_open { "open" } else { "closed" });
    println!("health : {}", if st.health_ok { "ok" } else { "not ok" });
    Ok(())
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

fn supervisor() -> Result<Supervisor, ControlError> {
    let store = Store::open_default()?;
    Ok(Supervisor::new(store, default_log_dir()))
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
  corral seed [--root PATH]                     register discovered engines
  corral configs                                list configs
  corral config-save --name N --engine E --model M
                [--ctx N] [--port 18090]
                [--extra '["--effort","high"]'] [--env '{"A":"1"}']
  corral load <id>                              start the engine for a config
  corral unload                                 stop the running engine
  corral status [--json]                        show what is running
"#;
