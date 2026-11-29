//! # corral — local model corral
//!
//! Headless engine/config registry, lifecycle supervisor and code-launch
//! helpers for the local-LLM stack (the `ie-serve` custom server and the
//! `llama.cpp` forks behind it). The GPUI dashboard consumes this library on a
//! background thread; a small CLI binary ([`supervisor`] + `src/bin/corral.rs`)
//! lets the same logic be exercised without a GUI.
//!
//! # What it owns
//!
//! * **Registry** ([`store`]): a SQLite database (`~/.local/share/corral/corral.db`
//!   by default, see [`store::default_db_path`]) holding the known engines, the
//!   launch configs, and a history of runs.
//! * **Discovery** ([`discover`]): scanning the known engine build outputs in a
//!   project root and seeding the registry without clobbering user edits.
//! * **Lifecycle** ([`supervisor`]): starting exactly one engine at a time on its
//!   configured port, waiting for it to answer its health endpoint, and stopping
//!   it again — while guaranteeing that only the process group this crate
//!   actually started is ever signalled.
//! * **Services** ([`services`]): the `ie-sidecar` guard proxy and the Claude
//!   proxy, supervised with the same safety rules.
//! * **Stack** ([`stack`]): engine + sidecar + proxy as one unit (`up`/`down`).
//! * **Code launchers** ([`code`]): the `code` subcommand that replaces
//!   `code.sh`.
//!
//! Every public call returns a typed [`ControlError`]; nothing here panics on bad
//! input. The only `unsafe` in the crate is the handful of `libc` process/signal
//! calls required by the task (`setsid`/`setrlimit` in the spawn `pre_exec`,
//! `kill`/`killpg`/`waitpid` for status and teardown, and `exec` in the code
//! launcher); each is confined to a documented helper in [`proc`] / [`code`].

#![warn(missing_docs)]

pub mod code;
pub mod discover;
pub mod error;
pub mod proc;
pub mod seed;
pub mod services;
pub mod stack;
pub mod store;
pub mod supervisor;

pub use discover::{discover_engines, seed_engines, DiscoveredEngine};
pub use error::{ControlError, UpStep};
pub use seed::{first_gguf, seed_stack, SeedReport};
pub use store::{
    default_db_path, default_log_dir, default_settings, project_root, Config, Engine, Run, Store,
    DEFAULT_PORT, PROXY_PORT,
};
pub use supervisor::{build_command, substitute_template, Status, Supervisor};

/// Current wall-clock time as Unix seconds (never panics; `0` if the clock is
/// unavailable, which is only possible on a broken system).
pub(crate) fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}
