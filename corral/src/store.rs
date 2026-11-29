//! SQLite-backed registry: engines, launch configs, run history, and settings.
//!
//! The database lives at `$CORRAL_DB`, else `$XDG_DATA_HOME/corral/corral.db`,
//! else `~/.local/share/corral/corral.db` (see [`default_db_path`]). It is
//! opened with WAL journaling and foreign keys, and migrated via
//! `PRAGMA user_version` (currently version 1).
//!
//! The JSON-ish columns (`base_args`, `extra_args`, `env`) are stored as JSON
//! text but represented by typed `Vec<String>` / `BTreeMap<String, String>`
//! values in the structs: writing always serialises a valid value, and reading
//! re-validates so a row corrupted out-of-band surfaces as
//! [`ControlError::Serde`] instead of a panic or an accidental shell parse.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::error::ControlError;
use crate::now_unix;

/// The port the `ie-sidecar` proxy listens on. Engines must not bind it.
pub const PROXY_PORT: u16 = 8090;
/// Default engine port (`:18090`), matching the sidecar's upstream.
pub const DEFAULT_PORT: u16 = 18090;

/// Run status constants (stored in the `runs.status` column).
pub const RUN_STARTING: &str = "starting";
/// Run status constants (stored in the `runs.status` column).
pub const RUN_READY: &str = "ready";
/// Run status constants (stored in the `runs.status` column).
pub const RUN_FAILED: &str = "failed";
/// Run status constants (stored in the `runs.status` column).
pub const RUN_STOPPED: &str = "stopped";
/// Run status constants (stored in the `runs.status` column).
pub const RUN_CRASHED: &str = "crashed";

/// Run-kind constants (stored in the `runs.kind` column).
pub const RUN_KIND_ENGINE: &str = "engine";
/// Run-kind constants (stored in the `runs.kind` column).
pub const RUN_KIND_SIDECAR: &str = "sidecar";
/// Run-kind constants (stored in the `runs.kind` column).
pub const RUN_KIND_PROXY: &str = "proxy";

const SCHEMA_VERSION: i32 = 2;

/// The v2 schema, applied to a fresh database (version 0). Existing v1
/// databases are upgraded in place by [`MIGRATE_V1_TO_V2`].
const SCHEMA_V2: &str = "
CREATE TABLE engines (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE,
  program TEXT NOT NULL, workdir TEXT, base_args TEXT NOT NULL DEFAULT '[]',
  health_path TEXT NOT NULL DEFAULT '/health', notes TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE configs (
  id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE, engine_id INTEGER NOT NULL REFERENCES engines(id) ON DELETE RESTRICT,
  model_path TEXT NOT NULL, ctx INTEGER, port INTEGER NOT NULL DEFAULT 18090,
  extra_args TEXT NOT NULL DEFAULT '[]', env TEXT NOT NULL DEFAULT '{}',
  arg_template TEXT, workdir TEXT, proxy_effort TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
);
CREATE TABLE runs (
  id INTEGER PRIMARY KEY, config_id INTEGER NOT NULL REFERENCES configs(id) ON DELETE RESTRICT,
  kind TEXT NOT NULL DEFAULT 'engine',
  pid INTEGER NOT NULL, pgid INTEGER, start_ticks INTEGER,
  status TEXT NOT NULL,
  log_path TEXT, started_at INTEGER NOT NULL, stopped_at INTEGER, exit_note TEXT
);
CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// Additive, idempotent v1 → v2 upgrade: new nullable config columns and the
/// `runs.kind` column (defaulting to `engine`, so existing rows keep working).
const MIGRATE_V1_TO_V2: &str = "
ALTER TABLE configs ADD COLUMN arg_template TEXT;
ALTER TABLE configs ADD COLUMN workdir TEXT;
ALTER TABLE configs ADD COLUMN proxy_effort TEXT;
ALTER TABLE runs ADD COLUMN kind TEXT NOT NULL DEFAULT 'engine';
";

/// A known engine binary (one of the llama.cpp `llama-server` forks or the
/// custom `ie-serve`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Engine {
    /// Row id; `None` until inserted.
    pub id: Option<i64>,
    /// Unique human name.
    pub name: String,
    /// Absolute path to the executable (or a bare name resolved via `$PATH`).
    pub program: String,
    /// Working directory for the child, if any.
    pub workdir: Option<String>,
    /// JSON array of strings passed before the model/port flags.
    pub base_args: Vec<String>,
    /// Health-check path (default `/health`).
    pub health_path: String,
    /// Free-form notes.
    pub notes: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
}

/// A launch config: which engine, which model, and how to serve it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Config {
    /// Row id; `None` until inserted.
    pub id: Option<i64>,
    /// Unique human name.
    pub name: String,
    /// References [`Engine::id`].
    pub engine_id: i64,
    /// Absolute path to the model file.
    pub model_path: String,
    /// Context size, if set.
    pub ctx: Option<i64>,
    /// Engine port (1..=65535, never [`PROXY_PORT`]).
    pub port: u16,
    /// JSON array of strings appended after `--model/--ctx/--port`.
    pub extra_args: Vec<String>,
    /// JSON object of strings exported into the child environment.
    pub env: BTreeMap<String, String>,
    /// JSON array of strings used verbatim (after placeholder substitution) in
    /// place of the default `--model/--ctx/--port` construction, when set.
    pub arg_template: Option<Vec<String>>,
    /// Working-directory override for the launch (overrides the engine's).
    pub workdir: Option<String>,
    /// The `REASONING_EFFORT` value for the Claude proxy when this config is
    /// loaded (falls back to the `proxy_effort` setting when absent).
    pub proxy_effort: Option<String>,
    /// Unix seconds.
    pub created_at: i64,
    /// Unix seconds.
    pub updated_at: i64,
}

/// One launch attempt: pid/pgid identity, status, and the log file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Run {
    /// Row id; `None` until inserted.
    pub id: Option<i64>,
    /// References [`Config::id`].
    pub config_id: i64,
    /// Which service this run belongs to: [`RUN_KIND_ENGINE`],
    /// [`RUN_KIND_SIDECAR`], or [`RUN_KIND_PROXY`].
    pub kind: String,
    /// Engine process id.
    pub pid: u32,
    /// Process-group id (equals the pid because the child calls `setsid`).
    pub pgid: Option<u32>,
    /// `/proc/<pid>/stat` field 22, used to prove pid identity across recycles.
    pub start_ticks: Option<i64>,
    /// One of [`RUN_STARTING`], [`RUN_READY`], [`RUN_FAILED`], [`RUN_STOPPED`],
    /// [`RUN_CRASHED`].
    pub status: String,
    /// Absolute path to the engine log.
    pub log_path: Option<String>,
    /// Unix seconds.
    pub started_at: i64,
    /// Unix seconds, set when the run finishes.
    pub stopped_at: Option<i64>,
    /// Free-form exit note (error summary, crash reason, ...).
    pub exit_note: Option<String>,
}

/// Open database handle. `Send` but not `Sync`: use it from one thread (the
/// dashboard's background thread is fine).
pub struct Store {
    conn: Connection,
    path: PathBuf,
}

impl Store {
    /// Open (creating parent dirs) and migrate the database at `path`.
    pub fn open(path: &Path) -> Result<Self, ControlError> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut conn = Connection::open(path)?;
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        conn.execute_batch("PRAGMA foreign_keys=ON;")?;
        conn.execute_batch("PRAGMA busy_timeout=5000;")?;
        migrate(&mut conn)?;
        Ok(Store {
            conn,
            path: path.to_path_buf(),
        })
    }

    /// Open the database at [`default_db_path`].
    pub fn open_default() -> Result<Self, ControlError> {
        Self::open(&default_db_path())
    }

    /// The database file path this store was opened on.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Insert a new engine (`id == None`) or update the row `id` points at.
    /// Returns the row id.
    pub fn upsert_engine(&self, engine: &Engine) -> Result<i64, ControlError> {
        let now = now_unix();
        let base_args = serde_json::to_string(&engine.base_args)?;
        match engine.id {
            Some(id) => {
                let n = self.conn.execute(
                    "UPDATE engines SET name=?1, program=?2, workdir=?3, base_args=?4, \
                     health_path=?5, notes=?6, updated_at=?7 WHERE id=?8",
                    params![
                        engine.name,
                        engine.program,
                        engine.workdir,
                        base_args,
                        engine.health_path,
                        engine.notes,
                        now,
                        id
                    ],
                )?;
                if n == 0 {
                    return Err(ControlError::NotFound(format!("engine {id} not found")));
                }
                Ok(id)
            }
            None => {
                self.conn.execute(
                    "INSERT INTO engines (name, program, workdir, base_args, health_path, notes, created_at, updated_at) \
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                    params![
                        engine.name,
                        engine.program,
                        engine.workdir,
                        base_args,
                        engine.health_path,
                        engine.notes,
                        now,
                        now
                    ],
                )?;
                Ok(self.conn.last_insert_rowid())
            }
        }
    }

    /// All engines, ordered by name.
    pub fn list_engines(&self) -> Result<Vec<Engine>, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, program, workdir, base_args, health_path, notes, created_at, updated_at \
             FROM engines ORDER BY name",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(engine_from_row(row)?);
        }
        Ok(out)
    }

    /// Fetch an engine by id, or [`ControlError::NotFound`].
    pub fn get_engine(&self, id: i64) -> Result<Engine, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, program, workdir, base_args, health_path, notes, created_at, updated_at \
             FROM engines WHERE id=?1",
        )?;
        let mut rows = stmt.query([id])?;
        match rows.next()? {
            Some(row) => engine_from_row(row),
            None => Err(ControlError::NotFound(format!("engine {id} not found"))),
        }
    }

    /// Fetch an engine by name (`None` if absent).
    pub fn get_engine_by_name(&self, name: &str) -> Result<Option<Engine>, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, program, workdir, base_args, health_path, notes, created_at, updated_at \
             FROM engines WHERE name=?1",
        )?;
        let mut rows = stmt.query([name])?;
        match rows.next()? {
            Some(row) => Ok(Some(engine_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Delete an engine. Fails with [`ControlError::Invalid`] if a config still
    /// references it (`ON DELETE RESTRICT`).
    pub fn delete_engine(&self, id: i64) -> Result<(), ControlError> {
        match self.conn.execute("DELETE FROM engines WHERE id=?1", [id]) {
            Ok(0) => Err(ControlError::NotFound(format!("engine {id} not found"))),
            Ok(_) => Ok(()),
            Err(e) => Err(map_constraint(e)),
        }
    }

    /// Insert a new config (`id == None`) or update the row `id` points at.
    /// Validates the port, that the engine exists, and the model/arg-template
    /// combination. Returns the row id.
    pub fn save_config(&self, config: &Config) -> Result<i64, ControlError> {
        validate_port(config.port)?;
        self.get_engine(config.engine_id)?;
        // A config without an arg template must name a real model file; a
        // template config may leave the model empty (it is informational).
        if config.arg_template.is_none() && config.model_path.is_empty() {
            return Err(ControlError::Invalid(
                "model_path must be non-empty unless arg_template is set".into(),
            ));
        }
        let now = now_unix();
        let extra_args = serde_json::to_string(&config.extra_args)?;
        let env = serde_json::to_string(&config.env)?;
        let arg_template = config
            .arg_template
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        match config.id {
            Some(id) => {
                let n = self.conn.execute(
                    "UPDATE configs SET name=?1, engine_id=?2, model_path=?3, ctx=?4, port=?5, \
                     extra_args=?6, env=?7, arg_template=?8, workdir=?9, proxy_effort=?10, \
                     updated_at=?11 WHERE id=?12",
                    params![
                        config.name,
                        config.engine_id,
                        config.model_path,
                        config.ctx,
                        config.port,
                        extra_args,
                        env,
                        arg_template,
                        config.workdir,
                        config.proxy_effort,
                        now,
                        id
                    ],
                )?;
                if n == 0 {
                    return Err(ControlError::NotFound(format!("config {id} not found")));
                }
                Ok(id)
            }
            None => {
                self.conn.execute(
                    "INSERT INTO configs (name, engine_id, model_path, ctx, port, extra_args, env, \
                     arg_template, workdir, proxy_effort, created_at, updated_at) \
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                    params![
                        config.name,
                        config.engine_id,
                        config.model_path,
                        config.ctx,
                        config.port,
                        extra_args,
                        env,
                        arg_template,
                        config.workdir,
                        config.proxy_effort,
                        now,
                        now
                    ],
                )?;
                Ok(self.conn.last_insert_rowid())
            }
        }
    }

    /// All configs, ordered by name.
    pub fn list_configs(&self) -> Result<Vec<Config>, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, engine_id, model_path, ctx, port, extra_args, env, \
             arg_template, workdir, proxy_effort, created_at, updated_at \
             FROM configs ORDER BY name",
        )?;
        let mut rows = stmt.query([])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(config_from_row(row)?);
        }
        Ok(out)
    }

    /// Fetch a config by id, or [`ControlError::NotFound`].
    pub fn get_config(&self, id: i64) -> Result<Config, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, engine_id, model_path, ctx, port, extra_args, env, \
             arg_template, workdir, proxy_effort, created_at, updated_at \
             FROM configs WHERE id=?1",
        )?;
        let mut rows = stmt.query([id])?;
        match rows.next()? {
            Some(row) => config_from_row(row),
            None => Err(ControlError::NotFound(format!("config {id} not found"))),
        }
    }

    /// Fetch a config by name (`None` if absent).
    pub fn get_config_by_name(&self, name: &str) -> Result<Option<Config>, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, engine_id, model_path, ctx, port, extra_args, env, \
             arg_template, workdir, proxy_effort, created_at, updated_at \
             FROM configs WHERE name=?1",
        )?;
        let mut rows = stmt.query([name])?;
        match rows.next()? {
            Some(row) => Ok(Some(config_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// Delete a config. Fails with [`ControlError::Invalid`] if a run still
    /// references it (`ON DELETE RESTRICT`).
    pub fn delete_config(&self, id: i64) -> Result<(), ControlError> {
        match self.conn.execute("DELETE FROM configs WHERE id=?1", [id]) {
            Ok(0) => Err(ControlError::NotFound(format!("config {id} not found"))),
            Ok(_) => Ok(()),
            Err(e) => Err(map_constraint(e)),
        }
    }

    /// Insert a run row and return its id.
    pub fn insert_run(&self, run: &Run) -> Result<i64, ControlError> {
        self.conn.execute(
            "INSERT INTO runs (config_id, kind, pid, pgid, start_ticks, status, log_path, started_at, stopped_at, exit_note) \
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![
                run.config_id,
                run.kind,
                run.pid,
                run.pgid,
                run.start_ticks,
                run.status,
                run.log_path,
                run.started_at,
                run.stopped_at,
                run.exit_note
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Backfill the pid/pgid/start-ticks/log-path after a successful spawn.
    pub fn update_run_start(
        &self,
        id: i64,
        pid: u32,
        pgid: u32,
        start_ticks: Option<i64>,
        log_path: &str,
    ) -> Result<(), ControlError> {
        let n = self.conn.execute(
            "UPDATE runs SET pid=?1, pgid=?2, start_ticks=?3, log_path=?4 WHERE id=?5",
            params![pid, pgid, start_ticks, log_path, id],
        )?;
        if n == 0 {
            return Err(ControlError::NotFound(format!("run {id} not found")));
        }
        Ok(())
    }

    /// Mark a run finished: set status, `stopped_at`, and an optional note.
    /// End a run: set its status and, for a terminal status, its `stopped_at`.
    ///
    /// `ready` is not terminal, so a healthy run keeps `stopped_at` NULL.
    pub fn finish_run(
        &self,
        id: i64,
        status: &str,
        exit_note: Option<&str>,
    ) -> Result<(), ControlError> {
        let stopped_at = if status == RUN_READY {
            None
        } else {
            Some(now_unix())
        };
        let n = self.conn.execute(
            "UPDATE runs SET status=?1, stopped_at=?2, exit_note=?3 WHERE id=?4",
            params![status, stopped_at, exit_note, id],
        )?;
        if n == 0 {
            return Err(ControlError::NotFound(format!("run {id} not found")));
        }
        Ok(())
    }

    /// The most recent engine run whose status is still `starting` or `ready`.
    pub fn active_run(&self) -> Result<Option<Run>, ControlError> {
        self.active_run_by_kind(RUN_KIND_ENGINE)
    }

    /// The most recent run of `kind` whose status is still `starting` or `ready`.
    pub fn active_run_by_kind(&self, kind: &str) -> Result<Option<Run>, ControlError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, config_id, kind, pid, pgid, start_ticks, status, log_path, started_at, stopped_at, exit_note \
             FROM runs WHERE kind=?1 AND status IN ('starting','ready') ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query([kind])?;
        match rows.next()? {
            Some(row) => Ok(Some(run_from_row(row)?)),
            None => Ok(None),
        }
    }

    /// The `limit` most recent runs, newest first.
    pub fn recent_runs(&self, limit: usize) -> Result<Vec<Run>, ControlError> {
        let limit = limit.clamp(1, 10000) as i64;
        let mut stmt = self.conn.prepare(
            "SELECT id, config_id, kind, pid, pgid, start_ticks, status, log_path, started_at, stopped_at, exit_note \
             FROM runs ORDER BY id DESC LIMIT ?1",
        )?;
        let mut rows = stmt.query(params![limit])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(run_from_row(row)?);
        }
        Ok(out)
    }

    /// Read a settings value (`None` if unset).
    pub fn get_setting(&self, key: &str) -> Result<Option<String>, ControlError> {
        Ok(self
            .conn
            .query_row("SELECT value FROM settings WHERE key=?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    /// Insert or update a settings value.
    pub fn set_setting(&self, key: &str, value: &str) -> Result<(), ControlError> {
        self.conn.execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Read a settings value, falling back to [`default_settings`] when the key
    /// is not stored. Errors with [`ControlError::Invalid`] for an unknown key.
    pub fn setting(&self, key: &str) -> Result<String, ControlError> {
        if let Some(v) = self.get_setting(key)? {
            return Ok(v);
        }
        default_settings()
            .remove(key)
            .ok_or_else(|| ControlError::Invalid(format!("unknown setting '{key}'")))
    }
}

/// The project root: the parent directory of this crate (the directory that
/// holds `model.sh`, `serve-*.sh`, `sidecar/`, `claude-local/`, ...).
pub fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The default settings values, used when a key is not stored in the database.
/// Path-valued defaults are resolved against [`project_root`].
pub fn default_settings() -> BTreeMap<String, String> {
    let root = project_root();
    let mut m = BTreeMap::new();
    m.insert("use_sidecar".into(), "1".into());
    m.insert("front_port".into(), "8090".into());
    m.insert("engine_port".into(), "18090".into());
    m.insert("proxy_port".into(), "8091".into());
    m.insert(
        "proxy_script".into(),
        root.join("claude-local/anthropic_proxy.py")
            .to_string_lossy()
            .into_owned(),
    );
    m.insert(
        "sidecar_bin".into(),
        root.join("sidecar/target/release/ie-sidecar")
            .to_string_lossy()
            .into_owned(),
    );
    m.insert(
        "sidecar_dir".into(),
        root.join("sidecar").to_string_lossy().into_owned(),
    );
    m.insert("proxy_effort".into(), "high".into());
    m
}

/// The default database path.
///
/// `$CORRAL_DB` if set and non-empty, else `$XDG_DATA_HOME/corral/corral.db`,
/// else `~/.local/share/corral/corral.db`.
pub fn default_db_path() -> PathBuf {
    if let Some(p) = env_path("CORRAL_DB") {
        return p;
    }
    data_home().join("corral").join("corral.db")
}

/// The default log directory (`~/.local/share/corral/logs`), overridable via
/// `$CORRAL_LOG_DIR`.
pub fn default_log_dir() -> PathBuf {
    if let Some(p) = env_path("CORRAL_LOG_DIR") {
        return p;
    }
    data_home().join("corral").join("logs")
}

/// Validate a port: non-zero and not the reserved proxy port.
pub fn validate_port(port: u16) -> Result<(), ControlError> {
    if port == 0 {
        return Err(ControlError::Invalid(
            "port must be between 1 and 65535".into(),
        ));
    }
    if port == PROXY_PORT {
        return Err(ControlError::Invalid(format!(
            "port {PROXY_PORT} is reserved for the ie-sidecar proxy; choose another"
        )));
    }
    Ok(())
}

fn data_home() -> PathBuf {
    if let Some(p) = env_path("XDG_DATA_HOME") {
        return p;
    }
    if let Some(h) = env_path("HOME") {
        return h.join(".local").join("share");
    }
    PathBuf::from(".local").join("share")
}

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn migrate(conn: &mut Connection) -> Result<(), ControlError> {
    let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version < 1 {
        // Fresh database: create the current schema.
        let tx = conn.transaction()?;
        tx.execute_batch(SCHEMA_V2)?;
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        tx.commit()?;
        return Ok(());
    }
    if version < 2 {
        // v1 → v2: additive columns only; existing rows keep their data.
        let tx = conn.transaction()?;
        tx.execute_batch(MIGRATE_V1_TO_V2)?;
        tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
        tx.commit()?;
    }
    Ok(())
}

fn map_constraint(e: rusqlite::Error) -> ControlError {
    if e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation) {
        ControlError::Invalid(
            "operation would break a database constraint (the row is referenced elsewhere)".into(),
        )
    } else {
        ControlError::Sqlite(e)
    }
}

fn engine_from_row(row: &rusqlite::Row<'_>) -> Result<Engine, ControlError> {
    let base_args: String = row.get(4)?;
    Ok(Engine {
        id: row.get(0)?,
        name: row.get(1)?,
        program: row.get(2)?,
        workdir: row.get(3)?,
        base_args: serde_json::from_str(&base_args)?,
        health_path: row.get(5)?,
        notes: row.get(6)?,
        created_at: row.get(7)?,
        updated_at: row.get(8)?,
    })
}

fn config_from_row(row: &rusqlite::Row<'_>) -> Result<Config, ControlError> {
    let port: i64 = row.get(5)?;
    let extra_args: String = row.get(6)?;
    let env: String = row.get(7)?;
    let arg_template: Option<String> = row.get(8)?;
    let port = u16::try_from(port)
        .map_err(|_| ControlError::Invalid(format!("stored port {port} is out of range")))?;
    Ok(Config {
        id: row.get(0)?,
        name: row.get(1)?,
        engine_id: row.get(2)?,
        model_path: row.get(3)?,
        ctx: row.get(4)?,
        port,
        extra_args: serde_json::from_str(&extra_args)?,
        env: serde_json::from_str(&env)?,
        arg_template: arg_template
            .as_deref()
            .map(serde_json::from_str)
            .transpose()?,
        workdir: row.get(9)?,
        proxy_effort: row.get(10)?,
        created_at: row.get(11)?,
        updated_at: row.get(12)?,
    })
}

fn run_from_row(row: &rusqlite::Row<'_>) -> Result<Run, ControlError> {
    Ok(Run {
        id: row.get(0)?,
        config_id: row.get(1)?,
        kind: row.get(2)?,
        pid: row.get(3)?,
        pgid: row.get(4)?,
        start_ticks: row.get(5)?,
        status: row.get(6)?,
        log_path: row.get(7)?,
        started_at: row.get(8)?,
        stopped_at: row.get(9)?,
        exit_note: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_db(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "corral-unit-{tag}-{}-{nanos}.db",
            std::process::id()
        ))
    }

    #[test]
    fn json_columns_reject_invalid_values() {
        let s = Store::open(&tmp_db("json")).unwrap();

        // base_args must be a JSON array of strings.
        s.conn
            .execute(
                "INSERT INTO engines (name, program, base_args, health_path, created_at, updated_at) \
                 VALUES ('bad','/bin/true','not-json','/health',0,0)",
                [],
            )
            .unwrap();
        assert!(matches!(s.list_engines(), Err(ControlError::Serde(_))));

        // A JSON object is also wrong for base_args.
        s.conn
            .execute(
                "INSERT INTO engines (name, program, base_args, health_path, created_at, updated_at) \
                 VALUES ('bad2','/bin/true','{\"a\":1}','/health',0,0)",
                [],
            )
            .unwrap();
        assert!(matches!(s.list_engines(), Err(ControlError::Serde(_))));
    }

    #[test]
    fn config_json_columns_reject_invalid_values() {
        let s = Store::open(&tmp_db("cfgjson")).unwrap();
        s.conn
            .execute(
                "INSERT INTO engines (name, program, created_at, updated_at) VALUES ('e','/bin/true',0,0)",
                [],
            )
            .unwrap();
        let eid = s.conn.last_insert_rowid();

        // extra_args must be an array of strings (here: an array of numbers).
        s.conn
            .execute(
                "INSERT INTO configs (name, engine_id, model_path, port, extra_args, env, created_at, updated_at) \
                 VALUES ('c', ?1, '/tmp/m.gguf', 18090, '[1,2]', '{}', 0, 0)",
                [eid],
            )
            .unwrap();
        assert!(matches!(s.list_configs(), Err(ControlError::Serde(_))));
    }
}
