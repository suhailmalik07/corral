//! Pure panel state machine for the engine/config control panel.
//!
//! No egui, no `corral`, no threads, no I/O — just the data the panel needs and
//! the transitions between its phases, so the whole thing can be unit-tested
//! without spawning anything.

use std::time::Instant;

/// Coarse per-service state for the live line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ServiceState {
    Up,
    External,
    #[default]
    Down,
}

impl ServiceState {
    pub fn label(self) -> &'static str {
        match self {
            ServiceState::Up => "up",
            ServiceState::External => "external",
            ServiceState::Down => "down",
        }
    }
}

/// Snapshot of engine + sidecar + proxy, as reported by `corral::stack::Stack`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveState {
    pub engine: ServiceState,
    pub engine_pid: Option<u32>,
    pub engine_port: Option<u16>,
    pub engine_name: Option<String>,
    pub sidecar: ServiceState,
    pub sidecar_pid: Option<u32>,
    pub sidecar_port: Option<u16>,
    pub proxy: ServiceState,
    pub proxy_pid: Option<u32>,
    pub proxy_port: Option<u16>,
}

impl LiveState {
    /// Whether any of the three services is up (or external).
    pub fn anything_running(&self) -> bool {
        self.engine != ServiceState::Down
            || self.sidecar != ServiceState::Down
            || self.proxy != ServiceState::Down
    }
}

/// A picker entry for an engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineOption {
    pub id: i64,
    pub name: String,
    /// `true` when the configured program does not exist (shown as MISSING).
    pub missing: bool,
}

/// A picker entry for a config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigOption {
    pub id: i64,
    pub name: String,
    pub engine_id: i64,
    pub ctx: Option<i64>,
}

/// A recent-run history row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRun {
    pub config_id: i64,
    pub kind: String,
    pub status: String,
    /// Unix seconds.
    pub started_at: i64,
}

/// The lifecycle phase of the control panel.
#[derive(Debug, Clone, PartialEq)]
pub enum Phase {
    Idle,
    Loading {
        config_id: i64,
        name: String,
        since: Instant,
    },
    Unloading,
    Ready {
        config_id: i64,
        name: String,
    },
    Error {
        message: String,
    },
}

/// Outcome of a user pressing Unload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnloadAction {
    /// Nothing to unload.
    None,
    /// Ask the user to confirm first (`confirm_unload` is now set).
    NeedConfirm,
    /// Unload should proceed immediately.
    Unload,
}

/// All the state the control panel renders and mutates.
#[derive(Debug, Clone)]
pub struct PanelState {
    pub phase: Phase,
    pub live: LiveState,
    pub engines: Vec<EngineOption>,
    pub configs: Vec<ConfigOption>,
    pub selected_config: Option<i64>,
    pub selected_engine: Option<i64>,
    pub recent: Vec<RecentRun>,
    pub confirm_unload: bool,
}

impl Default for PanelState {
    fn default() -> Self {
        Self::new()
    }
}

impl PanelState {
    pub fn new() -> Self {
        PanelState {
            phase: Phase::Idle,
            live: LiveState::default(),
            engines: Vec::new(),
            configs: Vec::new(),
            selected_config: None,
            selected_engine: None,
            recent: Vec::new(),
            confirm_unload: false,
        }
    }

    // -- events from the control thread --------------------------------------

    pub fn apply_options(&mut self, engines: Vec<EngineOption>, configs: Vec<ConfigOption>) {
        if let Some(id) = self.selected_config {
            if !configs.iter().any(|c| c.id == id) {
                self.selected_config = None;
                self.selected_engine = None;
            }
        }
        if let Some(id) = self.selected_engine {
            if !engines.iter().any(|e| e.id == id) {
                self.selected_engine = None;
            }
        }
        self.engines = engines;
        self.configs = configs;
    }

    pub fn apply_recent(&mut self, runs: Vec<RecentRun>) {
        self.recent = runs;
    }

    pub fn apply_live(&mut self, live: LiveState) {
        self.live = live;
    }

    // -- picker selection ----------------------------------------------------

    /// Select a config; also preselects its engine.
    pub fn select_config(&mut self, id: Option<i64>) {
        self.selected_config = id;
        if let Some(id) = id {
            if let Some(c) = self.configs.iter().find(|c| c.id == id) {
                self.selected_engine = Some(c.engine_id);
            }
        }
    }

    pub fn select_engine(&mut self, id: Option<i64>) {
        self.selected_engine = id;
    }

    // -- enablement ----------------------------------------------------------

    pub fn load_enabled(&self) -> bool {
        matches!(self.phase, Phase::Idle | Phase::Error { .. })
            && self.selected_config.is_some()
            && !self.live.anything_running()
    }

    pub fn unload_enabled(&self) -> bool {
        matches!(self.phase, Phase::Loading { .. } | Phase::Ready { .. })
            || self.live.anything_running()
    }

    // -- actions -------------------------------------------------------------

    /// Begin loading the selected config. Returns `(config_id, name)` when
    /// allowed and transitions to `Loading`.
    pub fn begin_load(&mut self) -> Option<(i64, String)> {
        if !self.load_enabled() {
            return None;
        }
        let id = self.selected_config?;
        let name = self.configs.iter().find(|c| c.id == id)?.name.clone();
        self.phase = Phase::Loading {
            config_id: id,
            name: name.clone(),
            since: Instant::now(),
        };
        self.confirm_unload = false;
        Some((id, name))
    }

    /// Handle an Unload press.
    ///
    /// While `Loading`, nothing is ready yet (no VRAM to free), so it proceeds
    /// immediately to `Unloading`. Otherwise — a run is ready or something is
    /// running — it gates on confirmation.
    pub fn request_unload(&mut self) -> UnloadAction {
        match self.phase {
            Phase::Loading { .. } => {
                self.phase = Phase::Unloading;
                UnloadAction::Unload
            }
            _ => {
                if !self.unload_enabled() {
                    return UnloadAction::None;
                }
                self.confirm_unload = true;
                UnloadAction::NeedConfirm
            }
        }
    }

    /// The user confirmed the unload dialog. Transitions to `Unloading` and
    /// returns `true` (the caller should issue the unload command).
    pub fn confirm_unload(&mut self) -> bool {
        if !self.confirm_unload {
            return false;
        }
        self.confirm_unload = false;
        self.phase = Phase::Unloading;
        true
    }

    pub fn cancel_unload(&mut self) {
        self.confirm_unload = false;
    }

    // -- events from the control thread --------------------------------------

    pub fn load_succeeded(&mut self, config_id: i64, name: String) {
        if matches!(self.phase, Phase::Unloading) {
            // An unload was requested while the load was in flight; the queued
            // unload will run next.
            return;
        }
        self.phase = Phase::Ready { config_id, name };
    }

    pub fn load_failed(&mut self, message: String) {
        if matches!(self.phase, Phase::Unloading) {
            return;
        }
        self.phase = Phase::Error { message };
    }

    pub fn unload_finished(&mut self) {
        self.phase = Phase::Idle;
    }

    /// The name to show in the unload confirmation dialog, if any.
    pub fn running_name(&self) -> Option<String> {
        match &self.phase {
            Phase::Ready { name, .. } | Phase::Loading { name, .. } => Some(name.clone()),
            _ => self.live.engine_name.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn engines() -> Vec<EngineOption> {
        vec![
            EngineOption {
                id: 10,
                name: "ie-serve".into(),
                missing: false,
            },
            EngineOption {
                id: 11,
                name: "llama-server".into(),
                missing: true,
            },
        ]
    }

    fn configs() -> Vec<ConfigOption> {
        vec![ConfigOption {
            id: 1,
            name: "inkling-200k".into(),
            engine_id: 10,
            ctx: Some(204_800),
        }]
    }

    #[test]
    fn idle_loading_ready() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        assert_eq!(
            s.selected_engine,
            Some(10),
            "selecting a config preselects its engine"
        );
        assert!(matches!(s.phase, Phase::Idle));
        assert!(s.load_enabled());

        let (id, name) = s.begin_load().expect("load should begin");
        assert_eq!(id, 1);
        assert_eq!(name, "inkling-200k");
        assert!(matches!(s.phase, Phase::Loading { .. }));
        assert!(!s.load_enabled(), "load is disabled while loading");

        s.load_succeeded(1, name.clone());
        assert_eq!(s.phase, Phase::Ready { config_id: 1, name });
    }

    #[test]
    fn idle_loading_error_message_preserved() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.begin_load().unwrap();

        let msg = "engine exited before becoming ready (code 1); last log lines:\nboom".to_string();
        s.load_failed(msg.clone());
        match &s.phase {
            Phase::Error { message } => {
                assert_eq!(message, &msg, "error message preserved verbatim")
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn unload_confirmation_gating() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.begin_load().unwrap();
        s.load_succeeded(1, "inkling-200k".into());
        assert!(matches!(s.phase, Phase::Ready { .. }));
        assert!(s.unload_enabled());

        // First press asks once, and does not unload yet.
        assert_eq!(s.request_unload(), UnloadAction::NeedConfirm);
        assert!(s.confirm_unload);
        assert!(
            matches!(s.phase, Phase::Ready { .. }),
            "still ready until confirmed"
        );

        // Confirming proceeds.
        assert!(s.confirm_unload());
        assert_eq!(s.phase, Phase::Unloading);
        assert!(!s.confirm_unload);

        s.unload_finished();
        assert_eq!(s.phase, Phase::Idle);
    }

    #[test]
    fn cancel_unload_leaves_ready() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.begin_load().unwrap();
        s.load_succeeded(1, "inkling-200k".into());
        s.request_unload();
        s.cancel_unload();
        assert!(!s.confirm_unload);
        assert!(matches!(s.phase, Phase::Ready { .. }));
    }

    #[test]
    fn unload_during_loading_proceeds_without_confirmation() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.begin_load().unwrap();
        assert!(matches!(s.phase, Phase::Loading { .. }));
        // Nothing is loaded yet, so no confirmation is required.
        assert_eq!(s.request_unload(), UnloadAction::Unload);
        assert_eq!(s.phase, Phase::Unloading);
    }

    #[test]
    fn load_disabled_while_engine_running() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.live.engine = ServiceState::Up;
        assert!(!s.load_enabled(), "cannot load while an engine is up");
        assert!(s.unload_enabled());
    }

    #[test]
    fn load_reenabled_after_error() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.begin_load().unwrap();
        s.load_failed("boom".into());
        assert!(matches!(s.phase, Phase::Error { .. }));
        // The stack was rolled back, so load is available again.
        assert!(s.load_enabled());
    }

    #[test]
    fn selection_cleared_when_options_removed() {
        let mut s = PanelState::new();
        s.apply_options(engines(), configs());
        s.select_config(Some(1));
        s.apply_options(engines(), vec![]);
        assert_eq!(s.selected_config, None);
        assert_eq!(s.selected_engine, None);
    }

    #[test]
    fn running_name_falls_back_to_live() {
        let mut s = PanelState::new();
        s.live.engine_name = Some("live-engine".into());
        assert_eq!(s.running_name(), Some("live-engine".into()));
    }
}
