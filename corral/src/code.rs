//! Code-agent launcher helpers, replacing `code.sh`.
//!
//! The model/context selection and the env-map construction are pure functions
//! (unit-tested); [`run`] wires them to the live model server and either execs
//! the chosen agent or prints a `--dry-run`.

use std::collections::BTreeMap;
use std::os::unix::process::CommandExt;

use crate::error::ControlError;
use crate::proc;
use crate::store::Store;

/// Which local model `model.sh` loaded on the front port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelKind {
    /// Qwen3.8-27B (`qwen38-27b`).
    Qwen38,
    /// Ternary-Bonsai-2.5-27B (`bonsai`).
    Bonsai,
    /// Inkling-2-Mini (`inkling2-mini`), the fallback.
    Inkling,
}

impl ModelKind {
    /// The model id each tool uses (`inkling/<id>`).
    pub fn model_name(self) -> &'static str {
        match self {
            ModelKind::Qwen38 => "qwen38-27b",
            ModelKind::Bonsai => "bonsai",
            ModelKind::Inkling => "inkling2-mini",
        }
    }

    /// The context-window fallback used when the server does not report one.
    pub fn fallback_ctx(self) -> i64 {
        match self {
            ModelKind::Qwen38 => 122880,
            ModelKind::Bonsai => 120000,
            ModelKind::Inkling => 190000,
        }
    }

    /// The default reasoning-effort level for `pi`.
    pub fn thinking(self) -> &'static str {
        match self {
            ModelKind::Qwen38 => "medium",
            ModelKind::Bonsai => "medium",
            ModelKind::Inkling => "low",
        }
    }
}

/// Detect the loaded model from a `/v1/models` body, exactly as `code.sh` does:
/// `"qwen38-27b"` → Qwen38, `"bonsai"` → Bonsai, anything else → Inkling.
pub fn detect_model(models_body: &str) -> ModelKind {
    if models_body.contains("\"qwen38-27b\"") {
        ModelKind::Qwen38
    } else if models_body.contains("\"bonsai\"") {
        ModelKind::Bonsai
    } else {
        ModelKind::Inkling
    }
}

/// Parse the first `"n_ctx": <digits>` from a `/props` body, or `None`.
pub fn parse_n_ctx(props_body: &str) -> Option<i64> {
    let idx = props_body.find("\"n_ctx\"")?;
    let rest = &props_body[idx + "\"n_ctx\"".len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    let digits: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

/// The Claude context to use: `n_ctx - 8192` when the server reports a context
/// above 16384 (room for the 8K reply), else the model's fallback.
pub fn compute_ctx(kind: ModelKind, n_ctx: Option<i64>) -> i64 {
    match n_ctx {
        Some(n) if n > 16384 => n - 8192,
        _ => kind.fallback_ctx(),
    }
}

/// The `ANTHROPIC_*` / `CLAUDE_CODE_*` environment `code.sh` exports for Claude
/// Code, minus the `CLAUDE_CODE_MAX_CONTEXT_TOKENS` passthrough (the caller
/// resolves that against the environment and passes `max_ctx`).
pub fn claude_env(base_url: &str, model: &str, max_ctx: i64) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("ANTHROPIC_BASE_URL".into(), base_url.into());
    m.insert("ANTHROPIC_AUTH_TOKEN".into(), "local-dummy".into());
    m.insert("ANTHROPIC_MODEL".into(), model.into());
    m.insert("ANTHROPIC_DEFAULT_OPUS_MODEL".into(), model.into());
    m.insert("ANTHROPIC_DEFAULT_SONNET_MODEL".into(), model.into());
    m.insert("ANTHROPIC_DEFAULT_HAIKU_MODEL".into(), model.into());
    m.insert("ANTHROPIC_DEFAULT_FABLE_MODEL".into(), model.into());
    m.insert("CLAUDE_CODE_SUBAGENT_MODEL".into(), model.into());
    m.insert("CLAUDE_CODE_SUBAGENT_MODEL_FORCE".into(), "1".into());
    m.insert("CLAUDE_CODE_MAX_CONTEXT_TOKENS".into(), max_ctx.to_string());
    m.insert("CLAUDE_CODE_MAX_OUTPUT_TOKENS".into(), "8192".into());
    m.insert(
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".into(),
        "1".into(),
    );
    m.insert("DISABLE_ERROR_REPORTING".into(), "1".into());
    m.insert("CLAUDE_CODE_DISABLE_EXPERIMENTAL_BETAS".into(), "1".into());
    m.insert("CLAUDE_CODE_ATTRIBUTION_HEADER".into(), "0".into());
    m.insert("API_TIMEOUT_MS".into(), "1800000".into());
    m
}

/// Claude Code args: `--dangerously-skip-permissions` then the user args.
pub fn claude_args(user_args: &[String]) -> Vec<String> {
    let mut a = vec!["--dangerously-skip-permissions".to_string()];
    a.extend(user_args.iter().cloned());
    a
}

/// OpenCode args, replicating `code.sh`'s `--standalone` rule: an empty first
/// arg, a `-*` flag, or the `run` subcommand gets `--standalone` inserted after
/// the first arg; any other subcommand (`models`, `session`, ...) passes
/// through untouched.
pub fn opencode_args(user_args: &[String]) -> Vec<String> {
    let mut a = Vec::new();
    match user_args.first().map(String::as_str) {
        None => a.push("--standalone".to_string()),
        Some("") => {
            a.push("--standalone".to_string());
            a.extend(user_args.iter().skip(1).cloned());
        }
        Some(first) if first.starts_with('-') => {
            a.push(first.to_string());
            a.push("--standalone".to_string());
            a.extend(user_args.iter().skip(1).cloned());
        }
        Some("run") => {
            a.push("run".to_string());
            a.push("--standalone".to_string());
            a.extend(user_args.iter().skip(1).cloned());
        }
        Some(_) => a.extend(user_args.iter().cloned()),
    }
    a
}

/// The `--model inkling/<M>` / `--thinking <level>` prefix `pi` adds (the caller
/// appends the user args). `--thinking` is only added when it is not already
/// among the user args.
pub fn pi_args(model: &str, thinking: &str, user_args: &[String]) -> Vec<String> {
    let mut a = vec!["--model".to_string(), format!("inkling/{model}")];
    if !user_args.iter().any(|x| x == "--thinking") {
        a.push("--thinking".to_string());
        a.push(thinking.to_string());
    }
    a
}

/// Run the `code` subcommand: detect the loaded model and exec (or dry-run) the
/// chosen agent.
pub fn run(tool: &str, user_args: &[String], dry_run: bool) -> Result<(), ControlError> {
    let store = Store::open_default()?;
    let front_port = parse_port(&store, "front_port")?;
    let proxy_port = parse_port(&store, "proxy_port")?;

    let front_url = format!("http://127.0.0.1:{front_port}/v1/models");
    let models_body = proc::http_get(&front_url).ok_or_else(|| {
        ControlError::Invalid("model server is not running, run `corral up`".into())
    })?;

    let kind = detect_model(&models_body);
    let model = kind.model_name();
    let n_ctx = proc::http_get(&format!("http://127.0.0.1:{front_port}/props"))
        .as_deref()
        .and_then(parse_n_ctx);
    let ctx = compute_ctx(kind, n_ctx);

    match tool {
        "claude" => {
            let proxy_url = format!("http://127.0.0.1:{proxy_port}/v1/models");
            if proc::http_get(&proxy_url).is_none() {
                return Err(ControlError::Invalid(
                    "the Claude proxy is not running, run `corral up`".into(),
                ));
            }
            // Leave room for the environment to override the context ceiling.
            let max_ctx = std::env::var("CLAUDE_CODE_MAX_CONTEXT_TOKENS")
                .ok()
                .filter(|v| !v.is_empty())
                .and_then(|v| v.parse::<i64>().ok())
                .unwrap_or(ctx);
            let env: Vec<(String, String)> =
                claude_env(&format!("http://127.0.0.1:{proxy_port}"), model, max_ctx)
                    .into_iter()
                    .collect();
            let args = claude_args(user_args);
            exec_or_dry_run("claude", &args, &env, dry_run)
        }
        "opencode" => {
            let env = vec![(
                "OPENCODE_CONFIG_CONTENT".to_string(),
                format!("{{\"model\":\"inkling/{model}\"}}"),
            )];
            let args = opencode_args(user_args);
            exec_or_dry_run("opencode", &args, &env, dry_run)
        }
        "pi" => {
            let thinking = std::env::var("PI_THINKING")
                .ok()
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| kind.thinking().to_string());
            let (program, mut argv) = pi_command();
            argv.extend(pi_args(model, &thinking, user_args));
            argv.extend(user_args.iter().cloned());
            exec_or_dry_run(&program, &argv, &[], dry_run)
        }
        other => Err(ControlError::Invalid(format!(
            "unknown code tool: {other} (claude|opencode|pi)"
        ))),
    }
}

fn parse_port(store: &Store, key: &str) -> Result<u16, ControlError> {
    let v = store.setting(key)?;
    v.parse::<u16>()
        .map_err(|_| ControlError::Invalid(format!("setting {key} is not a valid port: {v}")))
}

/// Resolve the `pi` launcher: `pi` from `$PATH`, else `node` running the global
/// npm package's CLI bundle.
fn pi_command() -> (String, Vec<String>) {
    if command_exists("pi") {
        return ("pi".to_string(), Vec::new());
    }
    let prefix = npm_global_prefix();
    (
        "node".to_string(),
        vec![format!(
            "{prefix}/lib/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
        )],
    )
}

/// Whether `cmd` is an executable on `$PATH`.
fn command_exists(cmd: &str) -> bool {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|p| p.join(cmd).is_file()))
        .unwrap_or(false)
}

/// `npm prefix -g`, best-effort (empty string on failure).
fn npm_global_prefix() -> String {
    match std::process::Command::new("npm")
        .args(["prefix", "-g"])
        .output()
    {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        _ => String::new(),
    }
}

/// Exec `program args…` with `env`, replacing this process; or print a
/// `--dry-run` (env as `KEY=VALUE` lines, then the argv on one line).
fn exec_or_dry_run(
    program: &str,
    args: &[String],
    env: &[(String, String)],
    dry_run: bool,
) -> Result<(), ControlError> {
    if dry_run {
        for (k, v) in env {
            println!("{k}={v}");
        }
        let mut line = program.to_string();
        for a in args {
            line.push(' ');
            line.push_str(a);
        }
        println!("{line}");
        return Ok(());
    }

    let mut cmd = std::process::Command::new(program);
    cmd.args(args);
    for (k, v) in env {
        cmd.env(k, v);
    }
    // SAFETY: `exec` replaces this process; it returns only on failure.
    let err = cmd.exec();
    Err(ControlError::Spawn(format!("exec {program}: {err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_model_discriminates() {
        assert_eq!(
            detect_model(r#"{"data":[{"id":"qwen38-27b"}]}"#),
            ModelKind::Qwen38
        );
        assert_eq!(
            detect_model(r#"{"data":[{"id":"bonsai"}]}"#),
            ModelKind::Bonsai
        );
        assert_eq!(
            detect_model(r#"{"data":[{"id":"inkling2-mini"}]}"#),
            ModelKind::Inkling
        );
        assert_eq!(detect_model(""), ModelKind::Inkling);
    }

    #[test]
    fn parse_n_ctx_reads_first_value() {
        assert_eq!(parse_n_ctx(r#"{"n_ctx": 204800, "x": 1}"#), Some(204800));
        assert_eq!(parse_n_ctx(r#""n_ctx":16384"#), Some(16384));
        assert_eq!(parse_n_ctx("{}"), None);
        assert_eq!(parse_n_ctx("nope"), None);
    }

    #[test]
    fn compute_ctx_uses_n_ctx_minus_reply_room() {
        assert_eq!(compute_ctx(ModelKind::Qwen38, Some(204800)), 196608);
        assert_eq!(compute_ctx(ModelKind::Qwen38, Some(16384)), 122880); // below threshold
        assert_eq!(compute_ctx(ModelKind::Bonsai, None), 120000);
        assert_eq!(compute_ctx(ModelKind::Inkling, None), 190000);
    }

    #[test]
    fn claude_env_sets_everything() {
        let env = claude_env("http://127.0.0.1:8091", "bonsai", 120000);
        assert_eq!(env["ANTHROPIC_BASE_URL"], "http://127.0.0.1:8091");
        assert_eq!(env["ANTHROPIC_MODEL"], "bonsai");
        assert_eq!(env["ANTHROPIC_DEFAULT_HAIKU_MODEL"], "bonsai");
        assert_eq!(env["CLAUDE_CODE_SUBAGENT_MODEL_FORCE"], "1");
        assert_eq!(env["CLAUDE_CODE_MAX_CONTEXT_TOKENS"], "120000");
        assert_eq!(env["CLAUDE_CODE_MAX_OUTPUT_TOKENS"], "8192");
        assert_eq!(env["API_TIMEOUT_MS"], "1800000");
    }

    #[test]
    fn opencode_standalone_rule() {
        assert_eq!(opencode_args(&[]), vec!["--standalone"]);
        assert_eq!(opencode_args(&["run".into()]), vec!["run", "--standalone"]);
        assert_eq!(opencode_args(&["-x".into()]), vec!["-x", "--standalone"]);
        assert_eq!(
            opencode_args(&["-x".into(), "foo".into()]),
            vec!["-x", "--standalone", "foo"]
        );
        assert_eq!(opencode_args(&["models".into()]), vec!["models"]);
        assert_eq!(
            opencode_args(&["session".into(), "list".into()]),
            vec!["session", "list"]
        );
    }

    #[test]
    fn pi_args_adds_thinking_unless_present() {
        assert_eq!(
            pi_args("bonsai", "medium", &[]),
            vec!["--model", "inkling/bonsai", "--thinking", "medium"]
        );
        assert_eq!(
            pi_args("qwen38-27b", "medium", &["--thinking".into(), "low".into()]),
            vec!["--model", "inkling/qwen38-27b"]
        );
    }

    #[test]
    fn claude_args_prepends_flag() {
        assert_eq!(
            claude_args(&["-p".into(), "hi".into()]),
            vec!["--dangerously-skip-permissions", "-p", "hi"]
        );
    }
}
