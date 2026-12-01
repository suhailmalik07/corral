//! The eframe/egui dashboard UI, styled as a light "Unsloth Desktop" surface.
//!
//! Polling runs on a dedicated `std::thread` (`corral-poll`) that calls the
//! synchronous [`corral_dashboard::model::Collector::poll`] and publishes each
//! [`Snapshot`] over an `mpsc` channel. The UI thread never blocks: it drains the
//! channel with `try_recv` and repaints via `egui::Context::request_repaint()`.
//!
//! Pause/resume is exposed through [`PollControl`] — the seam the `corral`
//! control panel uses to halt polling while a model loads.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontId, Frame, Layout, Margin, Pos2, Rect,
    RichText, Sense, Stroke, StrokeKind, UiBuilder, Vec2,
};

use corral_dashboard::model::http::Client as SidecarClient;
use corral_dashboard::model::{
    Collector, RequestRecord, Snapshot, StatusClass, SPARKLINE_CAPACITY,
};

use crate::control::panel::{self, Intent};
use crate::control::thread;
use crate::control::{ControlHandle, Event, PanelState, UnloadAction};
use crate::detect;
use crate::gpu::{self, GpuStats};
use crate::prefs;
use crate::requests_view::{self, RequestsView, SortKey, StatusFilter};
use crate::theme::{self, ThemeChoice, ThemeKind, T};

/// CLI/launch configuration for the app.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub base_url: String,
    pub demo: bool,
    pub interval: Duration,
    /// `overview|requests|logs` from `--tab` / `IE_DASHBOARD_TAB`.
    pub initial_tab: String,
    /// Initial choice from `--theme` / env / the remembered preference.
    pub theme: ThemeChoice,
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Status {
    Up,
    Degraded,
    Down,
    Connecting,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Up => "online",
            Status::Degraded => "degraded",
            Status::Down => "metrics offline",
            Status::Connecting => "connecting",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Status::Up => T.ok,
            Status::Degraded => T.warn,
            Status::Down => T.err,
            Status::Connecting => T.muted,
        }
    }
}

/// Pure status determination (unit-tested).
fn status_for(has_state: bool, connected: bool, degraded: bool) -> Status {
    if !has_state {
        Status::Connecting
    } else if connected {
        Status::Up
    } else if degraded {
        Status::Degraded
    } else {
        Status::Down
    }
}

fn status_color(class: StatusClass) -> Color32 {
    match class {
        StatusClass::Success => T.ok,
        StatusClass::ClientError => T.warn,
        StatusClass::ServerError | StatusClass::Error => T.err,
        StatusClass::Unknown => T.unknown,
    }
}

// ---------------------------------------------------------------------------
// Poll control + background thread
// ---------------------------------------------------------------------------

enum Cmd {
    /// Pause polling while a model loads.
    Pause,
    /// Resume polling after a load finishes or fails.
    Resume,
    PollNow,
}

/// Handle for steering the poll thread. Cloneable; the control panel keeps one
/// to pause the metrics poll during a load and resume it afterwards.
#[derive(Clone)]
pub struct PollControl {
    tx: Sender<Cmd>,
}

impl PollControl {
    /// Stop polling while a model loads.
    pub fn pause(&self) {
        let _ = self.tx.send(Cmd::Pause);
    }

    /// Resume polling after a model load finishes or fails.
    pub fn resume(&self) {
        let _ = self.tx.send(Cmd::Resume);
    }

    /// Force an immediate poll (honoured only while not paused).
    pub fn refresh(&self) {
        let _ = self.tx.send(Cmd::PollNow);
    }
}

/// What the poll thread publishes each cycle.
struct UiState {
    snapshot: Snapshot,
    /// Metrics reachable but `/v1/models` failed (the "degraded" state).
    degraded: bool,
}

/// Spawn the poll thread. Returns the snapshot receiver, a control handle, and a
/// `Some(msg)` if the thread could not be spawned (never panics).
fn spawn_poll(
    cfg: AppConfig,
    ctx: egui::Context,
) -> (Receiver<UiState>, PollControl, Option<String>) {
    let (snap_tx, snap_rx) = mpsc::channel();
    let (cmd_tx, cmd_rx) = mpsc::channel();

    let handle = std::thread::Builder::new()
        .name("corral-poll".to_string())
        .spawn(move || {
            let mut collector = if cfg.demo {
                Collector::demo(&cfg.base_url)
            } else {
                Collector::live(&cfg.base_url)
            };
            let probe = SidecarClient::new(&cfg.base_url);
            let mut paused = false;

            loop {
                match cmd_rx.recv_timeout(cfg.interval) {
                    Ok(Cmd::Pause) => {
                        paused = true;
                        continue;
                    }
                    Ok(Cmd::Resume) => {
                        paused = false;
                        continue;
                    }
                    Ok(Cmd::PollNow) => {}
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                if paused {
                    continue;
                }

                let snapshot = collector.poll();
                let degraded = !snapshot.connected && probe.get_metrics().is_ok();
                if snap_tx.send(UiState { snapshot, degraded }).is_ok() {
                    ctx.request_repaint();
                }
            }
        });

    match handle {
        Ok(_) => (snap_rx, PollControl { tx: cmd_tx }, None),
        Err(e) => (
            snap_rx,
            PollControl { tx: cmd_tx },
            Some(format!("failed to start poll thread: {e}")),
        ),
    }
}

// ---------------------------------------------------------------------------
// Small UI state
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Requests,
    Logs,
}

impl Tab {
    const ALL: [Tab; 3] = [Tab::Overview, Tab::Requests, Tab::Logs];

    fn from_arg(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "requests" | "request" | "req" => Tab::Requests,
            "logs" | "log" => Tab::Logs,
            _ => Tab::Overview,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Overview => "Overview",
            Tab::Requests => "Requests",
            Tab::Logs => "Logs",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogKind {
    Engine,
    Sidecar,
    Proxy,
}

impl LogKind {
    const ALL: [LogKind; 3] = [LogKind::Engine, LogKind::Sidecar, LogKind::Proxy];

    fn label(self) -> &'static str {
        match self {
            LogKind::Engine => "engine",
            LogKind::Sidecar => "sidecar",
            LogKind::Proxy => "proxy",
        }
    }

    fn store_kind(self) -> &'static str {
        match self {
            LogKind::Engine => corral::store::RUN_KIND_ENGINE,
            LogKind::Sidecar => corral::store::RUN_KIND_SIDECAR,
            LogKind::Proxy => corral::store::RUN_KIND_PROXY,
        }
    }
}

/// UI-side histories for the KPI mini-sparklines (the snapshot only carries the
/// decode tok/s ring).
struct UiHistory {
    req_per_min: VecDeque<f64>,
    ttft: VecDeque<f64>,
    reasoning: VecDeque<f64>,
}

impl UiHistory {
    fn new() -> Self {
        UiHistory {
            req_per_min: VecDeque::with_capacity(SPARKLINE_CAPACITY),
            ttft: VecDeque::with_capacity(SPARKLINE_CAPACITY),
            reasoning: VecDeque::with_capacity(SPARKLINE_CAPACITY),
        }
    }

    fn push(&mut self, snapshot: &Snapshot) {
        push_cap(
            &mut self.req_per_min,
            snapshot.rates.requests_per_min.unwrap_or(0.0),
        );
        push_cap(&mut self.ttft, snapshot.ttft_last_ms.unwrap_or(0.0));
        push_cap(
            &mut self.reasoning,
            snapshot.reasoning_share_pct().unwrap_or(0.0),
        );
    }
}

fn push_cap(queue: &mut VecDeque<f64>, value: f64) {
    if queue.len() >= SPARKLINE_CAPACITY {
        queue.pop_front();
    }
    queue.push_back(value);
}

struct LogsState {
    kind: LogKind,
    text: String,
    path: Option<String>,
    error: Option<String>,
    follow: bool,
    last_fetch: Option<Instant>,
    updated_at: Option<Instant>,
    /// A TailLogs request is in flight on the control thread (which may be busy
    /// with a long load); don't queue more behind it.
    pending: bool,
}

impl LogsState {
    fn new() -> Self {
        LogsState {
            kind: LogKind::Engine,
            text: String::new(),
            path: None,
            error: None,
            follow: true,
            last_fetch: None,
            updated_at: None,
            pending: false,
        }
    }

    fn reset_for(&mut self, kind: LogKind) {
        self.kind = kind;
        self.text.clear();
        self.path = None;
        self.error = None;
        self.last_fetch = None;
        self.updated_at = None;
        self.pending = false;
    }
}

// ---------------------------------------------------------------------------
// The app
// ---------------------------------------------------------------------------

pub struct CorralApp {
    cfg: AppConfig,
    rx: Receiver<UiState>,
    poll_control: PollControl,
    state: Option<UiState>,
    spawn_error: Option<String>,
    // Control panel.
    panel: PanelState,
    control_rx: Option<Receiver<Event>>,
    control_handle: Option<ControlHandle>,
    control_notice: Option<String>,
    // Presentation state.
    tab: Tab,
    choice: ThemeChoice,
    system_dark: bool,
    detect_tx: Option<Sender<()>>,
    detect_rx: Option<Receiver<Option<bool>>>,
    detect_pending: bool,
    last_detect: Option<Instant>,
    view: RequestsView,
    logs: LogsState,
    gpu: GpuStats,
    gpu_at: Option<Instant>,
    history: UiHistory,
    last_poll_count: u64,
    copied_at: Option<Instant>,
}

impl CorralApp {
    pub fn new(cc: &eframe::CreationContext<'_>, cfg: AppConfig) -> Self {
        let choice = cfg.theme;
        theme::set_theme_kind(choice.resolve(false));
        theme::apply(&cc.egui_ctx);
        let initial_tab = Tab::from_arg(&cfg.initial_tab);
        let (detect_tx, detect_rx) = detect::spawn();
        let ctx = cc.egui_ctx.clone();
        let (rx, poll_control, spawn_error) = spawn_poll(cfg.clone(), ctx);

        // The control thread owns the SQLite store; the UI only drains events.
        let (control_rx, control_handle, control_notice) = match corral::Store::open_default() {
            Ok(store) => match thread::spawn(store) {
                Ok((event_rx, handle)) => (Some(event_rx), Some(handle), None),
                Err(e) => (None, None, Some(e)),
            },
            Err(e) => (
                None,
                None,
                Some(format!("cannot open corral database: {e}")),
            ),
        };

        Self {
            cfg,
            rx,
            poll_control,
            state: None,
            spawn_error,
            panel: PanelState::new(),
            control_rx,
            control_handle,
            control_notice,
            tab: initial_tab,
            choice,
            system_dark: false,
            detect_tx,
            detect_rx: Some(detect_rx),
            detect_pending: false,
            last_detect: None,
            view: RequestsView::default(),
            logs: LogsState::new(),
            gpu: GpuStats::default(),
            gpu_at: None,
            history: UiHistory::new(),
            last_poll_count: 0,
            copied_at: None,
        }
    }

    fn drain(&mut self) {
        let mut latest = None;
        while let Ok(st) = self.rx.try_recv() {
            latest = Some(st);
        }
        if let Some(st) = latest {
            if st.snapshot.poll_count != self.last_poll_count {
                self.last_poll_count = st.snapshot.poll_count;
                self.history.push(&st.snapshot);
            }
            self.state = Some(st);
        }
    }

    fn drain_control(&mut self) {
        let events: Vec<Event> = match &self.control_rx {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        };
        for ev in events {
            self.handle_control_event(ev);
        }
    }

    fn handle_control_event(&mut self, ev: Event) {
        match ev {
            Event::Options { engines, configs } => self.panel.apply_options(engines, configs),
            Event::Status { live } => self.panel.apply_live(live),
            Event::Recent { runs } => self.panel.apply_recent(runs),
            Event::LoadSucceeded { config_id, name } => {
                self.panel.load_succeeded(config_id, name);
                self.poll_control.resume();
            }
            Event::LoadFailed { message } => {
                self.panel.load_failed(message);
                self.poll_control.resume();
            }
            Event::Unloaded => self.panel.unload_finished(),
            Event::Error { message } => self.control_notice = Some(message),
            Event::LogTail {
                kind,
                path,
                text,
                error,
            } => {
                if kind == self.logs.kind.store_kind() {
                    self.logs.path = path;
                    self.logs.text = text;
                    self.logs.error = error;
                    self.logs.updated_at = Some(Instant::now());
                    self.logs.pending = false;
                }
            }
        }
    }

    /// Begin a load for `config_id`: send the command and pause the metrics poll.
    fn do_load(&mut self, config_id: i64) {
        if let Some(h) = &self.control_handle {
            h.load(config_id);
        }
        self.poll_control.pause();
        self.control_notice = None;
    }

    /// Begin an unload: send the command.
    fn do_unload(&mut self) {
        if let Some(h) = &self.control_handle {
            h.unload();
        }
        self.control_notice = None;
    }

    fn resolved_theme(&self) -> ThemeKind {
        self.choice.resolve(self.system_dark)
    }

    fn apply_theme(&mut self, ctx: &egui::Context) {
        theme::set_theme_kind(self.resolved_theme());
        theme::apply(ctx);
    }

    fn toggle_theme(&mut self, ctx: &egui::Context) {
        self.choice = self.choice.toggled();
        self.last_detect = None;
        self.detect_pending = false;
        self.apply_theme(ctx);
        let _ = prefs::save(self.choice);
        ctx.request_repaint();
    }

    fn drain_detection(&mut self, ctx: &egui::Context) {
        let results: Vec<Option<bool>> = match &self.detect_rx {
            Some(rx) => rx.try_iter().collect(),
            None => Vec::new(),
        };
        if results.is_empty() {
            return;
        }
        self.detect_pending = false;
        let mut changed = false;
        for dark in results.into_iter().flatten() {
            if dark != self.system_dark {
                self.system_dark = dark;
                changed = true;
            }
        }
        if changed && self.choice == ThemeChoice::System {
            self.apply_theme(ctx);
            ctx.request_repaint();
        }
    }

    fn poll_system_theme(&mut self) {
        if self.choice != ThemeChoice::System || self.detect_pending {
            return;
        }
        let due = self
            .last_detect
            .map(|t| t.elapsed() >= Duration::from_secs(5))
            .unwrap_or(true);
        if !due {
            return;
        }
        let Some(tx) = &self.detect_tx else {
            return;
        };
        if tx.send(()).is_ok() {
            self.detect_pending = true;
            self.last_detect = Some(Instant::now());
        }
    }

    fn apply_intent(&mut self, intent: Option<Intent>) {
        match intent {
            Some(Intent::Load(id)) => self.do_load(id),
            Some(Intent::Unload) => self.do_unload(),
            Some(Intent::RefreshOptions) => {
                if let Some(h) = &self.control_handle {
                    h.refresh_options();
                }
            }
            None => {}
        }
    }

    fn status(&self) -> Status {
        let (has_state, connected, degraded) = match &self.state {
            None => (false, false, false),
            Some(st) => (true, st.snapshot.connected, st.degraded),
        };
        status_for(has_state, connected, degraded)
    }

    fn model_label(&self) -> String {
        match &self.state {
            Some(st) => st
                .snapshot
                .model_id
                .clone()
                .unwrap_or_else(|| "—".to_string()),
            None => "—".to_string(),
        }
    }

    fn uptime_secs(&self) -> u64 {
        self.state
            .as_ref()
            .map(|s| s.snapshot.uptime_secs)
            .unwrap_or(0)
    }

    fn last_poll(&self) -> Option<SystemTime> {
        self.state.as_ref().map(|s| s.snapshot.fetched_at)
    }

    // -- shell --------------------------------------------------------------

    fn top_bar(&self, ui: &mut egui::Ui) -> (bool, bool) {
        let mut refresh = false;
        let mut toggle_theme = false;
        let frame = Frame::new()
            .fill(Color32::TRANSPARENT)
            .inner_margin(Margin {
                left: 24,
                right: 20,
                top: 0,
                bottom: 0,
            });
        egui::Panel::top("topbar")
            .exact_size(theme::TOPBAR_H)
            .resizable(false)
            .show_separator_line(false)
            .frame(frame)
            .show(ui, |ui| {
                ui.horizontal_centered(|ui| {
                    brand(ui);
                    ui.add_space(theme::S3);
                    ui.label(theme::section_label("model"));
                    let _ = theme::pill(
                        ui,
                        fit(&self.model_label(), 28),
                        T.text,
                        T.inset,
                        Some(T.border),
                    );

                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), 32.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            let status = self.status();
                            let _ =
                                theme::dot_pill(ui, status.label(), status.color()).on_hover_text(
                                    format!("session uptime {}", fmt_dur(self.uptime_secs())),
                                );
                            ui.add_space(theme::S3);
                            let up = if self.state.is_some() {
                                format!("up {}", fmt_uptime_short(self.uptime_secs()))
                            } else {
                                "up —".to_string()
                            };
                            ui.label(theme::body_muted(up).size(theme::FONT_SECTION));
                            ui.add_space(theme::S3);
                            let ago = fmt_ago(self.last_poll().and_then(|t| t.elapsed().ok()));
                            ui.label(
                                theme::body_muted(format!("polled {ago}"))
                                    .size(theme::FONT_SECTION),
                            );
                            ui.add_space(theme::S2);
                            let refresh_resp = icon_button(ui, "Refresh (r)");
                            if activated(ui, &refresh_resp) {
                                refresh = true;
                            }
                            let theme_resp = theme_button(ui, self.choice, self.resolved_theme());
                            if activated(ui, &theme_resp) {
                                toggle_theme = true;
                            }
                            if self.cfg.demo {
                                ui.add_space(theme::S2);
                                let _ = theme::pill(
                                    ui,
                                    "demo metrics",
                                    T.accent,
                                    T.tint(T.accent, T.tint_alpha),
                                    Some(T.tint(T.accent, T.tint_border_alpha)),
                                );
                            }
                        },
                    );
                });
            });
        (refresh, toggle_theme)
    }

    fn main(&mut self, ui: &mut egui::Ui) {
        self.tab_bar(ui);
        ui.add_space(theme::S6);
        self.page_heading(ui);
        ui.add_space(theme::S4);
        match self.tab {
            Tab::Overview => {
                let budget = ui.available_height().max(200.0);
                egui::ScrollArea::vertical()
                    .id_salt("overview_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_min_height(budget);
                        self.overview(ui, budget);
                    });
            }
            Tab::Requests => self.requests_tab(ui),
            Tab::Logs => self.logs_tab(ui),
        }
    }

    fn page_heading(&self, ui: &mut egui::Ui) {
        let (title, subtitle) = match self.tab {
            Tab::Overview => {
                let sub = match &self.state {
                    Some(st) => format!(
                        "updated {} · {} poll",
                        fmt_ago(st.snapshot.fetched_at.elapsed().ok()),
                        fmt_poll(self.cfg.interval)
                    ),
                    None => format!(
                        "waiting for the sidecar · {} poll",
                        fmt_poll(self.cfg.interval)
                    ),
                };
                ("Overview", sub)
            }
            Tab::Requests => ("Requests", String::new()),
            Tab::Logs => (
                "Logs",
                format!("{} log · follows the active run", self.logs.kind.label()),
            ),
        };
        ui.horizontal(|ui| {
            ui.label(theme::heading(title));
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 26.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    if !subtitle.is_empty() {
                        ui.label(theme::body_muted(fit(&subtitle, 52)).size(theme::FONT_SECTION));
                    }
                },
            );
        });
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        let active = self.tab;
        let mut next = active;
        let height = 40.0;
        let pad = 4.0;
        let seg_w = 128.0;
        let total_w = seg_w * 3.0 + pad * 2.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, height), Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(theme::RADIUS_PILL), T.inset);
        for (i, tab) in Tab::ALL.iter().enumerate() {
            let seg = Rect::from_min_size(
                Pos2::new(rect.left() + pad + i as f32 * seg_w, rect.top() + pad),
                Vec2::new(seg_w, height - pad * 2.0),
            );
            let resp = ui.interact(seg, ui.scope_id().with(("tab", i)), Sense::click());
            resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Tab, true, tab.label()));
            if activated(ui, &resp) {
                next = *tab;
            }
            let selected = *tab == active;
            if selected {
                let shadow = egui::epaint::Shadow {
                    offset: [0, 1],
                    blur: 3,
                    spread: 0,
                    color: T.shadow_tight,
                };
                p.add(shadow.as_shape(seg, CornerRadius::same(theme::RADIUS_PILL)));
                p.rect_filled(seg, CornerRadius::same(theme::RADIUS_PILL), T.surface);
            } else if resp.hovered() {
                p.rect_filled(seg, CornerRadius::same(theme::RADIUS_PILL), T.hover);
            }
            p.text(
                seg.center(),
                Align2::CENTER_CENTER,
                tab.label(),
                FontId::proportional(theme::FONT_BODY),
                if selected { T.text } else { T.muted },
            );
            if resp.has_focus() {
                p.rect_stroke(
                    seg,
                    CornerRadius::same(theme::RADIUS_PILL),
                    Stroke::new(2.0, T.accent),
                    StrokeKind::Inside,
                );
            }
        }
        if next != active {
            self.tab = next;
            if next == Tab::Logs {
                self.logs.last_fetch = None;
            }
        }
    }

    // -- overview -----------------------------------------------------------

    fn overview(&mut self, ui: &mut egui::Ui, budget: f32) {
        let mut go_requests = false;
        let mut select_id = None;
        {
            let Some(state) = &self.state else {
                self.connection_card(
                    ui,
                    "Connecting to the sidecar",
                    &self.cfg.base_url,
                    self.spawn_error.as_deref(),
                    true,
                );
                return;
            };
            if !state.snapshot.connected {
                self.connection_card(
                    ui,
                    "Metrics endpoint unreachable",
                    &self.cfg.base_url,
                    state.snapshot.error.as_deref(),
                    true,
                );
                return;
            }
            let snap = &state.snapshot;
            let t = &snap.totals;
            let has_banner = t.stripped_tags > 0;
            // The page uses explicit 12px gaps; zero implicit spacing makes the
            // budget calculation match the real layout.
            ui.spacing_mut().item_spacing.y = 0.0;

            let (chart_h, recent_h) = overview_heights(budget, has_banner);

            let tps_samples: Vec<f64> = snap
                .sparkline
                .iter()
                .rev()
                .take(60)
                .rev()
                .copied()
                .collect();
            // A rolling mean over the visible window keeps the KPI meaningful
            // between bursts; the instantaneous counter delta is usually 0 while
            // the engine is idle or has only just started emitting.
            let tps_stats = spark_stats(&tps_samples);
            let avg_tps = tps_stats.map(|(_, mean, _)| mean).or(t.decode_tps_mean);
            let peak_tps = tps_stats.map(|(_, _, max)| max);
            let tiles = vec![
                Tile {
                    label: "requests",
                    value: fmt_count(t.requests),
                    sub: match snap.rates.requests_per_min {
                        Some(v) => format!("{v:.1} /min"),
                        None => "— /min".to_string(),
                    },
                    samples: self.history.req_per_min.iter().copied().collect(),
                },
                Tile {
                    label: "avg tok/s",
                    value: fmt_rate(avg_tps),
                    sub: match peak_tps {
                        Some(v) => format!("peak {}", fmt_rate(Some(v))),
                        None => format!("mean {}", fmt_rate(t.decode_tps_mean)),
                    },
                    samples: tps_samples,
                },
                Tile {
                    label: "ttft",
                    value: fmt_req_ms(snap.ttft_last_ms.unwrap_or(0.0)),
                    sub: format!("mean {}", fmt_req_ms(t.ttft_mean_ms.unwrap_or(0.0))),
                    samples: self.history.ttft.iter().copied().collect(),
                },
                Tile {
                    label: "reasoning share",
                    value: fmt_pct(snap.reasoning_share_pct()),
                    sub: format!("{} tok", fmt_count(t.reasoning_tokens)),
                    samples: self.history.reasoning.iter().copied().collect(),
                },
            ];
            hero_row(ui, &tiles);

            ui.add_space(theme::S3);
            let req: Vec<f64> = self.history.req_per_min.iter().copied().collect();
            throughput_card(ui, &snap.sparkline, &req, self.cfg.interval, chart_h);

            ui.add_space(theme::S3);
            stat_strip(ui, snap);

            if has_banner {
                ui.add_space(theme::S2);
                info_banner(
                    ui,
                    &format!(
                        "{} control tokens stripped — guard active",
                        fmt_count(t.stripped_tags)
                    ),
                );
            }

            ui.add_space(theme::S3);
            recent_card(
                ui,
                &snap.requests,
                recent_h,
                &mut go_requests,
                &mut select_id,
            );
        }

        if let Some(id) = select_id {
            self.view.selected = Some(id);
            go_requests = true;
        }
        if go_requests {
            self.tab = Tab::Requests;
        }
    }

    // -- requests -----------------------------------------------------------

    fn requests_tab(&mut self, ui: &mut egui::Ui) {
        let Some(state) = &self.state else {
            self.connection_card(
                ui,
                "Connecting to the sidecar",
                &self.cfg.base_url,
                self.spawn_error.as_deref(),
                true,
            );
            return;
        };
        if !state.snapshot.connected {
            self.connection_card(
                ui,
                "Metrics endpoint unreachable",
                &self.cfg.base_url,
                state.snapshot.error.as_deref(),
                true,
            );
            return;
        }
        let requests = state.snapshot.requests.clone();

        if requests.is_empty() {
            empty_state(
                ui,
                "No requests yet",
                &format!(
                    "no requests yet — send one through :{}",
                    port_of(&self.cfg.base_url)
                ),
            );
            return;
        }

        let counts = ChipCounts::from(&requests);
        let shown = requests_view::visible(&requests, &self.view).len();
        self.request_toolbar(ui, &counts, shown);
        ui.add_space(theme::S3);

        let rows: Vec<RequestRecord> = requests_view::visible(&requests, &self.view)
            .into_iter()
            .cloned()
            .collect();

        if rows.is_empty() {
            let mut clear = false;
            empty_state_action(
                ui,
                "No matching requests",
                "Try clearing the search or the status filter.",
                "Clear filters",
                &mut clear,
            );
            if clear {
                self.view.search.clear();
                self.view.filter = StatusFilter::All;
            }
            return;
        }

        let selected = self
            .view
            .selected
            .as_ref()
            .and_then(|id| requests.iter().find(|r| &r.id == id).cloned());
        if self.view.selected.is_some() && selected.is_none() {
            self.view.selected = None;
        }

        let avail = ui.available_size();
        if let Some(rec) = selected {
            let table_w = (avail.x - theme::DRAWER_W - theme::S4).max(300.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.allocate_ui_with_layout(
                    Vec2::new(table_w, avail.y),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(table_w);
                        self.table(ui, &rows);
                    },
                );
                ui.add_space(theme::S4);
                ui.allocate_ui_with_layout(
                    Vec2::new(theme::DRAWER_W, avail.y),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(theme::DRAWER_W);
                        self.drawer(ui, &rec);
                    },
                );
            });
        } else {
            self.table(ui, &rows);
        }
    }

    fn request_toolbar(&mut self, ui: &mut egui::Ui, counts: &ChipCounts, shown: usize) {
        ui.horizontal_wrapped(|ui| {
            search_field(ui, &mut self.view.search, 236.0);
            ui.add_space(theme::S3);
            for filter in StatusFilter::ALL {
                let n = counts.get(filter);
                let resp = filter_chip(ui, filter, self.view.filter == filter, n);
                if activated(ui, &resp) {
                    self.view.filter = filter;
                }
                ui.add_space(theme::S2);
            }
        });
        ui.add_space(theme::S1);
        ui.horizontal(|ui| {
            ui.label(
                theme::body_muted(format!("{shown} of {} shown", counts.all))
                    .size(theme::FONT_SECTION),
            );
            if !self.view.search.is_empty() {
                ui.add_space(theme::S2);
                ui.label(
                    theme::body_muted(format!("\"{}\"", self.view.search))
                        .size(theme::FONT_SECTION),
                );
            }
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 20.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let sort_label = format!(
                        "sorted by {} {}",
                        self.view.sort.label(),
                        if self.view.desc { "↓" } else { "↑" }
                    );
                    ui.label(theme::body_muted(sort_label).size(theme::FONT_SECTION));
                },
            );
        });
    }

    fn table(&mut self, ui: &mut egui::Ui, rows: &[RequestRecord]) {
        let layout = requests_view::table_layout(ui.available_width());
        if let Some(key) = table_header(ui, &self.view, &layout) {
            self.view.sort_by(key);
        }
        ui.add_space(theme::S2);

        egui::ScrollArea::vertical()
            .id_salt("requests_table")
            .auto_shrink([false, false])
            .max_height(ui.available_height().max(80.0))
            .show(ui, |ui| {
                for (i, rec) in rows.iter().enumerate() {
                    let selected = self.view.selected.as_deref().is_some_and(|id| id == rec.id);
                    let resp = table_row(ui, rec, i, selected, &layout);
                    if activated(ui, &resp) {
                        self.view.selected = Some(rec.id.clone());
                    }
                }
            });
    }

    fn drawer(&mut self, ui: &mut egui::Ui, rec: &RequestRecord) {
        // 20px card padding top + bottom.
        let height = (ui.available_height() - 40.0).max(160.0);
        theme::card(ui, |ui| {
            ui.set_width(theme::DRAWER_W - 40.0);
            ui.set_height(height);
            egui::ScrollArea::vertical()
                .id_salt("request_drawer")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(theme::rail_label("Request"));
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 24.0),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                if theme::ghost_button(ui, "Close", true).clicked() {
                                    self.view.selected = None;
                                }
                            },
                        );
                    });
                    ui.add_space(theme::S2);
                    ui.horizontal(|ui| {
                        let _ = theme::dot_pill(
                            ui,
                            dash(&rec.status),
                            status_color(rec.status_class()),
                        );
                        ui.label(theme::body_muted(dash(&rec.client)));
                    });
                    ui.add_space(theme::S4);

                    ui.label(theme::section_label("id"));
                    ui.add(egui::Label::new(theme::mono(&rec.id)).wrap());
                    ui.add_space(theme::S3);

                    let copied = self
                        .copied_at
                        .map(|t| t.elapsed() < Duration::from_secs(2))
                        .unwrap_or(false);
                    let label = if copied { "Copied" } else { "Copy id" };
                    if theme::outline_button(ui, label, true, false, ui.available_width()).clicked()
                    {
                        ui.ctx().copy_text(rec.id.clone());
                        self.copied_at = Some(Instant::now());
                    }
                    ui.add_space(theme::S4);

                    detail_row(ui, "time", &fmt_epoch_ms(rec.at_ms));
                    field_block(ui, "model", dash(&rec.model));
                    field_block(ui, "path", dash(&rec.path));
                    detail_row(ui, "stream", if rec.stream { "yes" } else { "no" });
                    detail_row(ui, "total", &fmt_req_ms(rec.ms));
                    detail_row(ui, "ttft", &fmt_req_ms(rec.ttft_ms));
                    detail_row(
                        ui,
                        "decode",
                        &format!("{} tok/s", fmt_req_tps(rec.decode_tps)),
                    );
                    detail_row(ui, "prompt tok", &fmt_count(rec.prompt_tokens));
                    detail_row(
                        ui,
                        "prompt t/s",
                        &fmt_req_tps(rec.prompt_tps().unwrap_or(0.0)),
                    );
                    detail_row(ui, "completion", &fmt_count(rec.completion_tokens));
                    detail_row(ui, "reasoning", &fmt_count(rec.reasoning_tokens));
                    detail_row(ui, "retries", &rec.retries.to_string());
                    detail_row(ui, "stripped", &rec.stripped.to_string());
                    ui.add_space(theme::S3);
                    theme::rule(ui);
                    ui.add_space(theme::S2);
                    ui.label(theme::mono_muted(format!("at_ms {}", rec.at_ms)));
                });
        });
    }

    // -- logs ---------------------------------------------------------------

    fn logs_tab(&mut self, ui: &mut egui::Ui) {
        let Some(handle) = self.control_handle.clone() else {
            self.connection_card(
                ui,
                "Engine controls unavailable",
                &self.cfg.base_url,
                self.control_notice.as_deref(),
                false,
            );
            return;
        };

        ui.horizontal_wrapped(|ui| {
            for kind in LogKind::ALL {
                let resp = choice_chip(ui, kind.label(), self.logs.kind == kind);
                if activated(ui, &resp) {
                    self.logs.reset_for(kind);
                }
                ui.add_space(theme::S2);
            }
            ui.add_space(theme::S3);
            let _ = toggle_chip(ui, "follow", &mut self.logs.follow);
            ui.add_space(theme::S3);
            if theme::ghost_button(ui, "refresh", true).clicked() && !self.logs.pending {
                handle.tail_logs(self.logs.kind.store_kind(), 400);
                self.logs.last_fetch = Some(Instant::now());
                self.logs.pending = true;
            }
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 26.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let label = self
                        .logs
                        .path
                        .as_deref()
                        .map(base_name)
                        .unwrap_or_else(|| "no active run".to_string());
                    ui.label(theme::mono_muted(label));
                    if let Some(updated) = self.logs.updated_at {
                        ui.add_space(theme::S3);
                        ui.label(
                            theme::body_muted(format!(
                                "updated {}",
                                fmt_ago(Some(updated.elapsed()))
                            ))
                            .size(theme::FONT_SECTION),
                        );
                    }
                },
            );
        });
        ui.add_space(theme::S3);

        if let Some(err) = &self.logs.error {
            info_banner_error(ui, err);
            ui.add_space(theme::S3);
        }

        if self.logs.path.is_none() {
            empty_state(
                ui,
                &format!("No active {} run", self.logs.kind.label()),
                "Start a stack from the rail to see its log.",
            );
            return;
        }

        let height = ui.available_height().max(160.0);
        Frame::new()
            .fill(T.inset)
            .corner_radius(CornerRadius::same(theme::RADIUS_BLOCK))
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_min_size(Vec2::new(ui.available_width(), height - 24.0));
                ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Wrap);
                egui::ScrollArea::vertical()
                    .id_salt("log_tail")
                    .auto_shrink([false, false])
                    .stick_to_bottom(self.logs.follow)
                    .show(ui, |ui| {
                        if self.logs.text.is_empty() {
                            ui.label(
                                RichText::new("log is empty")
                                    .monospace()
                                    .size(theme::FONT_LOG)
                                    .color(T.muted),
                            );
                        } else {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&self.logs.text)
                                        .monospace()
                                        .size(theme::FONT_LOG)
                                        .color(T.muted),
                                )
                                .wrap(),
                            );
                        }
                    });
            });
    }

    // -- shared states ------------------------------------------------------

    fn connection_card(
        &self,
        ui: &mut egui::Ui,
        title: &str,
        url: &str,
        detail: Option<&str>,
        retry: bool,
    ) {
        ui.add_space(theme::S8);
        ui.vertical_centered(|ui| {
            ui.set_max_width(520.0);
            theme::card(ui, |ui| {
                ui.set_width(460.0_f32.min(ui.available_width()));
                ui.label(theme::section_label("sidecar"));
                ui.add_space(theme::S2);
                ui.label(theme::heading(title));
                ui.add_space(theme::S2);
                ui.label(theme::mono_muted(url));
                if let Some(detail) = detail {
                    ui.add_space(theme::S2);
                    ui.add(
                        egui::Label::new(
                            RichText::new(detail)
                                .color(T.muted)
                                .size(theme::FONT_SECTION),
                        )
                        .wrap(),
                    );
                }
                ui.add_space(theme::S4);
                ui.horizontal(|ui| {
                    if retry {
                        if theme::primary_button(ui, "Retry", true, 120.0).clicked() {
                            self.poll_control.refresh();
                        }
                        ui.label(
                            theme::body_muted(format!(
                                "polling {} every {}",
                                url,
                                fmt_interval(self.cfg.interval)
                            ))
                            .size(theme::FONT_SECTION),
                        );
                    } else {
                        ui.label(
                            theme::body_muted("run `corral up <config>` in a terminal")
                                .size(theme::FONT_SECTION),
                        );
                    }
                });
            });
        });
    }
}

impl eframe::App for CorralApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();
        self.drain_control();
        self.drain_detection(ctx);
        self.poll_system_theme();

        // GPU sysfs values change slowly; sample at most once a second.
        let gpu_due = self
            .gpu_at
            .map(|t| t.elapsed() >= Duration::from_secs(1))
            .unwrap_or(true);
        if gpu_due {
            self.gpu = gpu::read_default();
            self.gpu_at = Some(Instant::now());
        }

        // Tail the selected log once a second while the Logs tab is visible.
        // Only one request is in flight: the control thread may be busy loading
        // a model, and queueing a tail per second behind it would pile up.
        if self.tab == Tab::Logs && !self.logs.pending {
            let due = self
                .logs
                .last_fetch
                .map(|t| t.elapsed() >= Duration::from_secs(1))
                .unwrap_or(true);
            if due {
                if let Some(h) = &self.control_handle {
                    h.tail_logs(self.logs.kind.store_kind(), 400);
                    self.logs.last_fetch = Some(Instant::now());
                    self.logs.pending = true;
                }
            }
        }

        let (quit, refresh) =
            ctx.input(|i| (i.key_pressed(egui::Key::Q), i.key_pressed(egui::Key::R)));
        let escape = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if escape {
            if self.view.selected.is_some() {
                self.view.selected = None;
            } else {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
        if quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
        if refresh {
            self.poll_control.refresh();
            ctx.request_repaint();
        }

        // Control-panel keys, only when no text field has focus.
        let has_focus = ctx.memory(|m| m.focused().is_some());
        if !has_focus {
            let (load_key, unload_key, status_key, theme_key) = ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::L),
                    i.key_pressed(egui::Key::U),
                    i.key_pressed(egui::Key::F5),
                    i.key_pressed(egui::Key::T),
                )
            });
            if theme_key {
                self.toggle_theme(ctx);
            }
            if load_key {
                if let Some((id, _name)) = self.panel.begin_load() {
                    self.do_load(id);
                }
                ctx.request_repaint();
            }
            if unload_key {
                if self.panel.request_unload() == UnloadAction::Unload {
                    self.do_unload();
                }
                ctx.request_repaint();
            }
            if status_key {
                if let Some(h) = &self.control_handle {
                    h.refresh_status();
                }
            }
        }

        // Backstop so "polled 0.4s ago" and spinners stay live.
        ctx.request_repaint_after(Duration::from_millis(250));
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain(); // idempotent; ensures a fresh snapshot even if `logic` was skipped

        let full = ui.max_rect();
        let app_rect = if full.width() > 200.0 && full.height() > 200.0 {
            full.shrink(20.0)
        } else {
            full
        };
        theme::paint_backdrop(ui.painter(), full);
        theme::paint_app_surface(ui.painter(), app_rect);

        let mut refresh = false;
        let mut toggle_theme = false;
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(app_rect.shrink(1.0))
                .layout(Layout::top_down(Align::Min)),
            |ui| {
                ui.set_clip_rect(app_rect.shrink(2.0));
                let (wants_refresh, wants_theme) = self.top_bar(ui);
                refresh = wants_refresh;
                toggle_theme = wants_theme;

                let intent = {
                    let rail = egui::Panel::left("rail")
                        .exact_size(theme::RAIL_W)
                        .resizable(false)
                        .show_separator_line(false)
                        .frame(
                            Frame::new()
                                .fill(Color32::TRANSPARENT)
                                .inner_margin(Margin {
                                    left: 20,
                                    right: 16,
                                    top: 10,
                                    bottom: 20,
                                }),
                        )
                        .show(ui, |ui| {
                            let control_available = self.control_handle.is_some();
                            let notice = self.control_notice.clone();
                            let gpu = self.gpu.clone();
                            let model = self.model_label();
                            panel::show(
                                &mut self.panel,
                                control_available,
                                &notice,
                                &gpu,
                                &model,
                                self.cfg.demo,
                                ui,
                            )
                        });
                    let r = rail.response.rect;
                    ui.painter().line_segment(
                        [
                            Pos2::new(r.right() - 0.5, r.top() + 16.0),
                            Pos2::new(r.right() - 0.5, r.bottom() - 16.0),
                        ],
                        Stroke::new(1.0, T.border),
                    );
                    rail.inner
                };
                self.apply_intent(intent);

                let frame = Frame::new()
                    .fill(Color32::TRANSPARENT)
                    .inner_margin(Margin {
                        left: 24,
                        right: 24,
                        top: 14,
                        bottom: 20,
                    });
                egui::CentralPanel::default()
                    .frame(frame)
                    .show(ui, |ui| self.main(ui));
            },
        );

        if refresh {
            self.poll_control.refresh();
        }
        if toggle_theme {
            self.toggle_theme(ui.ctx());
        }
    }
}

// ---------------------------------------------------------------------------
// Overview widgets
// ---------------------------------------------------------------------------

/// Split the viewport budget between the throughput chart and the recent card.
/// Fixed parts: tile row, gaps, chart card chrome, stat strip, optional banner.
/// Below the minima the page scrolls instead.
fn overview_fixed_height(has_banner: bool) -> f32 {
    // Measured real heights (after the explicit Y spacing is zeroed):
    // tile row 132, chart card chrome 88, stat strip 34, gaps 12/12/12,
    // guard banner 8+36.
    132.0
        + theme::S3
        + 88.0
        + theme::S3
        + 34.0
        + if has_banner { theme::S2 + 36.0 } else { 0.0 }
        + theme::S3
}

fn overview_heights(budget: f32, has_banner: bool) -> (f32, f32) {
    let fixed = overview_fixed_height(has_banner);
    // 6px safety for card borders/shadows so a miscalculation cannot clip the
    // last row before the ScrollArea can react.
    let usable = (budget - 6.0).max(0.0);
    let available = (usable - fixed).max(0.0);
    // Let the chart grow first, up to a 340px card, then give the rest to the
    // recent card. At 1040p: ~298px chart card + ~222px recent card.
    let chart_h = (available - 222.0).clamp(theme::CHART_H, 266.0);
    let recent_h = (available - chart_h).max(200.0);
    (chart_h, recent_h)
}

#[allow(dead_code)] // used by the budget regression test
fn overview_content_height(budget: f32, has_banner: bool) -> f32 {
    let (chart, recent) = overview_heights(budget, has_banner);
    overview_fixed_height(has_banner) + chart + recent
}

struct Tile {
    label: &'static str,
    value: String,
    sub: String,
    samples: Vec<f64>,
}

fn hero_row(ui: &mut egui::Ui, tiles: &[Tile]) {
    let avail = ui.available_width().max(200.0);
    let cols: usize = if avail >= 660.0 {
        4
    } else if avail >= 340.0 {
        2
    } else {
        1
    };
    let gap = theme::S4;
    let width = ((avail - gap * (cols.saturating_sub(1)) as f32) / cols as f32).max(120.0);
    let rows = tiles.len().div_ceil(cols);
    for (row, chunk) in tiles.chunks(cols).enumerate() {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (i, tile) in chunk.iter().enumerate() {
                if i > 0 {
                    ui.add_space(gap);
                }
                ui.allocate_ui_with_layout(
                    Vec2::new(width, theme::TILE_H),
                    Layout::top_down(Align::Min),
                    |ui| {
                        ui.set_width(width);
                        theme::kpi_tile(
                            ui,
                            tile.label,
                            &tile.value,
                            &tile.sub,
                            &tile.samples,
                            T.accent,
                        );
                    },
                );
            }
        });
        if row + 1 < rows {
            ui.add_space(gap);
        }
    }
}

fn throughput_card(ui: &mut egui::Ui, tps: &[f64], req: &[f64], interval: Duration, chart_h: f32) {
    theme::card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Throughput")
                    .font(FontId::proportional(15.0))
                    .strong()
                    .color(T.text),
            );
            ui.add_space(theme::S3);
            legend(ui, "decode tok/s", T.accent);
            ui.add_space(theme::S3);
            legend(ui, "req/min", T.info);
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 22.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    let n = tps.len().max(req.len());
                    let span = interval.as_secs_f64() * n.saturating_sub(1) as f64;
                    let caption = if n < 2 {
                        "no history yet".to_string()
                    } else {
                        format!("last {:.0}s", span)
                    };
                    ui.label(theme::body_muted(caption).size(theme::FONT_SECTION));
                },
            );
        });
        ui.add_space(theme::S3);
        throughput_chart(ui, tps, req, interval.as_secs_f64(), chart_h);
    });
}

const RECENT_COLS: [(&str, f32, bool); 7] = [
    ("time", 0.13, false),
    ("status", 0.13, false),
    ("client", 0.17, false),
    ("ms", 0.10, true),
    ("tok/s", 0.10, true),
    ("prompt", 0.27, true),
    ("tokens", 0.10, true),
];

fn recent_col_bounds(rect: Rect, index: usize) -> (f32, f32) {
    let mut left = 0.0_f32;
    for (_, frac, _) in RECENT_COLS.iter().take(index) {
        left += frac;
    }
    let right = left + RECENT_COLS[index].1;
    (
        rect.left() + left * rect.width(),
        rect.left() + right * rect.width(),
    )
}

fn recent_header(ui: &mut egui::Ui) {
    let width = ui.available_width().max(200.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 20.0), Sense::hover());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(8), T.inset);
    for (i, (name, _, numeric)) in RECENT_COLS.iter().enumerate() {
        let (left, right) = recent_col_bounds(rect, i);
        let cell = Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom()));
        if *numeric {
            p.with_clip_rect(cell).text(
                Pos2::new(cell.right() - 10.0, cell.center().y),
                Align2::RIGHT_CENTER,
                name.to_uppercase(),
                FontId::proportional(theme::FONT_LABEL),
                T.muted,
            );
        } else {
            p.with_clip_rect(cell).text(
                Pos2::new(cell.left() + 10.0, cell.center().y),
                Align2::LEFT_CENTER,
                name.to_uppercase(),
                FontId::proportional(theme::FONT_LABEL),
                T.muted,
            );
        }
    }
}

fn recent_row(ui: &mut egui::Ui, rec: &RequestRecord) -> egui::Response {
    let width = ui.available_width().max(200.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, RECENT_ROW_H), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::labeled(
            egui::Role::Button,
            true,
            format!("request {} {}", rec.short_id(), rec.status),
        )
    });
    let p = ui.painter_at(rect);
    if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(8), T.hover);
    }
    for (i, _) in RECENT_COLS.iter().enumerate() {
        let (left, right) = recent_col_bounds(rect, i);
        let cell = Rect::from_min_max(Pos2::new(left, rect.top()), Pos2::new(right, rect.bottom()));
        let cp = p.with_clip_rect(cell);
        match i {
            0 => {
                cp.text(
                    Pos2::new(cell.left() + 10.0, cell.center().y),
                    Align2::LEFT_CENTER,
                    fmt_hms_ms(rec.at_ms),
                    FontId::monospace(11.0),
                    T.muted,
                );
            }
            1 => {
                let pill_w = (cell.width() - 12.0).clamp(30.0, 58.0);
                let pill = Rect::from_min_size(
                    Pos2::new(cell.left() + 10.0, cell.center().y - 9.0),
                    Vec2::new(pill_w, 18.0),
                );
                let sc = status_color(rec.status_class());
                theme::paint_pill(
                    &cp,
                    pill,
                    dash(&rec.status),
                    FontId::monospace(10.0),
                    sc,
                    T.tint(sc, T.tint_alpha),
                    None,
                );
            }
            2 => {
                cp.text(
                    Pos2::new(cell.left() + 10.0, cell.center().y),
                    Align2::LEFT_CENTER,
                    dash(&rec.client),
                    FontId::proportional(theme::FONT_BODY),
                    T.muted,
                );
            }
            3 => {
                cp.text(
                    Pos2::new(cell.right() - 10.0, cell.center().y),
                    Align2::RIGHT_CENTER,
                    fmt_req_ms(rec.ms),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            4 => {
                cp.text(
                    Pos2::new(cell.right() - 10.0, cell.center().y),
                    Align2::RIGHT_CENTER,
                    fmt_req_tps(rec.decode_tps),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            5 => {
                cp.text(
                    Pos2::new(cell.right() - 10.0, cell.center().y),
                    Align2::RIGHT_CENTER,
                    fit_to_width(&fmt_prompt_processed(rec), cell.width(), 11.0),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            _ => {
                cp.text(
                    Pos2::new(cell.right() - 10.0, cell.center().y),
                    Align2::RIGHT_CENTER,
                    format!("{}/{}", rec.prompt_tokens, rec.completion_tokens),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
        }
    }
    resp
}

const RECENT_ROW_H: f32 = 25.0;
const RECENT_FOOTER_H: f32 = 16.0;

/// How many whole recent rows fit, reserving one footer line only if the
/// request count actually needs truncating. Clamped to 3..=5.
fn recent_row_plan(space: f32, total: usize) -> (usize, usize) {
    if total == 0 {
        return (0, 0);
    }
    let fit = (space / RECENT_ROW_H).floor() as usize;
    let mut rows = fit.clamp(3, 5).min(total);
    if total > rows {
        rows = (((space - RECENT_FOOTER_H) / RECENT_ROW_H).floor() as usize)
            .clamp(3, 5)
            .min(total);
        while rows > 3 && rows as f32 * RECENT_ROW_H + RECENT_FOOTER_H > space {
            rows -= 1;
        }
    }
    (rows, total - rows)
}

/// Recent card: the newest five requests, with a link to the full tab.
fn recent_card(
    ui: &mut egui::Ui,
    requests: &[RequestRecord],
    height: f32,
    go_requests: &mut bool,
    select: &mut Option<String>,
) {
    theme::card(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.set_height((height - 40.0).max(80.0));
        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Recent requests")
                    .font(FontId::proportional(15.0))
                    .strong()
                    .color(T.text),
            );
            ui.allocate_ui_with_layout(
                Vec2::new(ui.available_width(), 24.0),
                Layout::right_to_left(Align::Center),
                |ui| {
                    if theme::ghost_button(ui, "View all →", true).clicked() {
                        *go_requests = true;
                    }
                },
            );
        });
        ui.add_space(6.0);
        if requests.is_empty() {
            ui.add_space(theme::S3);
            ui.label(theme::body_muted("no requests yet"));
            return;
        }
        recent_header(ui);
        ui.add_space(2.0);
        let row_space = ui.available_height().max(0.0);
        let (shown, hidden) = recent_row_plan(row_space, requests.len());
        for rec in requests.iter().take(shown) {
            let resp = recent_row(ui, rec);
            if activated(ui, &resp) {
                *select = Some(rec.id.clone());
                *go_requests = true;
            }
        }
        if hidden > 0 && ui.link(format!("+{hidden} more in Requests →")).clicked() {
            *go_requests = true;
        }
    });
}

fn legend(ui: &mut egui::Ui, label: &str, color: Color32) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::new(14.0, 2.0), Sense::hover());
        ui.painter().rect_filled(rect, CornerRadius::same(1), color);
        ui.label(
            RichText::new(label)
                .color(T.muted)
                .size(theme::FONT_SECTION),
        );
    });
}

fn throughput_chart(ui: &mut egui::Ui, tps: &[f64], req: &[f64], step_secs: f64, chart_h: f32) {
    let width = ui.available_width().max(240.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, chart_h.max(80.0)), Sense::hover());
    let p = ui.painter_at(rect);
    let plot = Rect::from_min_max(
        Pos2::new(rect.left() + 44.0, rect.top() + 8.0),
        Pos2::new(rect.right() - 44.0, rect.bottom() - 22.0),
    );
    if plot.width() < 20.0 || plot.height() < 20.0 {
        return;
    }

    let tps_max = spark_stats(tps)
        .map(|(_, _, hi)| hi)
        .unwrap_or(0.0)
        .max(1.0);
    let req_max = spark_stats(req)
        .map(|(_, _, hi)| hi)
        .unwrap_or(0.0)
        .max(1.0);

    // 4 horizontal gridlines + left/right value labels.
    for i in 0..4 {
        let f = i as f32 / 3.0;
        let y = plot.bottom() - f * plot.height();
        p.line_segment(
            [Pos2::new(plot.left(), y), Pos2::new(plot.right(), y)],
            Stroke::new(1.0, T.border),
        );
        p.text(
            Pos2::new(plot.left() - 8.0, y),
            Align2::RIGHT_CENTER,
            fmt_axis(tps_max * f as f64),
            FontId::monospace(10.0),
            T.muted,
        );
        p.text(
            Pos2::new(plot.right() + 8.0, y),
            Align2::LEFT_CENTER,
            fmt_axis(req_max * f as f64),
            FontId::monospace(10.0),
            T.info,
        );
    }

    let n = tps.len().max(req.len()).max(2);
    let step = plot.width() / (n - 1) as f32;
    let x_of = |idx: usize, len: usize| plot.left() + (n - len + idx) as f32 * step;

    if tps.len() >= 2 {
        let pts: Vec<Pos2> = tps
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let t = (v / tps_max).clamp(0.0, 1.0) as f32;
                Pos2::new(x_of(i, tps.len()), plot.bottom() - t * plot.height())
            })
            .collect();
        paint_area(&p, plot, &pts, T.accent);
        p.add(egui::Shape::line(pts, Stroke::new(2.0, T.accent)));
    }
    if req.len() >= 2 {
        let pts: Vec<Pos2> = req
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let t = (v / req_max).clamp(0.0, 1.0) as f32;
                Pos2::new(x_of(i, req.len()), plot.bottom() - t * plot.height())
            })
            .collect();
        p.add(egui::Shape::line(pts, Stroke::new(1.4, T.info)));
    }

    // x labels at even fractions of the *actual* span, e.g. -30/-20/-10/now.
    let span = step_secs * (n - 1) as f64;
    for secs in chart_ticks(span) {
        let f = if span > 0.0 {
            (secs / span).clamp(0.0, 1.0) as f32
        } else {
            1.0
        };
        let x = plot.right() - f * plot.width();
        let label = if secs <= 0.05 {
            "now".to_string()
        } else if secs < 1.0 {
            format!("-{secs:.1}s")
        } else {
            format!("-{secs:.0}s")
        };
        let anchor = if secs <= 0.05 {
            Align2::RIGHT_TOP
        } else if f >= 0.98 {
            Align2::LEFT_TOP
        } else {
            Align2::CENTER_TOP
        };
        p.text(
            Pos2::new(x, plot.bottom() + 8.0),
            anchor,
            label,
            FontId::monospace(10.0),
            T.muted,
        );
    }

    // Hover crosshair + tooltip.
    if let Some(pos) = resp.hover_pos() {
        if plot.contains(pos) {
            let idx = ((pos.x - plot.left()) / step.max(0.001)).round() as isize;
            let idx = idx.clamp(0, (n - 1) as isize) as usize;
            let x = plot.left() + idx as f32 * step;
            p.line_segment(
                [Pos2::new(x, plot.top()), Pos2::new(x, plot.bottom())],
                Stroke::new(1.0, T.border_strong),
            );
            let tps_i = idx as isize - (n - tps.len()) as isize;
            let req_i = idx as isize - (n - req.len()) as isize;
            let tps_val = if tps_i >= 0 {
                tps.get(tps_i as usize).copied()
            } else {
                None
            };
            let req_val = if req_i >= 0 {
                req.get(req_i as usize).copied()
            } else {
                None
            };
            if let Some(v) = tps_val {
                let y = plot.bottom() - (v / tps_max).clamp(0.0, 1.0) as f32 * plot.height();
                p.circle_filled(Pos2::new(x, y), 3.0, T.accent);
            }
            let age = span * ((n - 1 - idx) as f64 / (n - 1) as f64);
            let text = format!(
                "{{\"t\": -{:.0}s, \"tok/s\": {}, \"req/min\": {}}}",
                age,
                tps_val
                    .map(|v| format!("{v:.0}"))
                    .unwrap_or_else(|| "—".into()),
                req_val
                    .map(|v| format!("{v:.1}"))
                    .unwrap_or_else(|| "—".into())
            );
            let font = FontId::monospace(11.0);
            let galley = p.layout_no_wrap(text, font, T.text);
            let size = galley.size() + Vec2::new(20.0, 14.0);
            let max_x = rect.right() - size.x - 6.0;
            let min_x = rect.left() + 6.0;
            let cx = (x + 12.0).clamp(min_x, max_x.max(min_x));
            let cy = (pos.y - size.y - 10.0).max(rect.top() + 4.0);
            let tooltip = Rect::from_min_size(Pos2::new(cx, cy), size);
            theme::paint_card_shadow(&p, tooltip, 8);
            p.rect_filled(tooltip, CornerRadius::same(8), T.surface);
            p.rect_stroke(
                tooltip,
                CornerRadius::same(8),
                Stroke::new(1.0, T.border),
                StrokeKind::Inside,
            );
            p.galley(tooltip.min + Vec2::new(10.0, 7.0), galley, T.text);
        }
    }
}

fn paint_area(p: &egui::Painter, plot: Rect, pts: &[Pos2], color: Color32) {
    if pts.len() < 2 {
        return;
    }
    let fill = T.tint(color, T.spark_fill_alpha);
    let mut mesh = egui::Mesh::default();
    for pt in pts {
        mesh.colored_vertex(*pt, fill);
    }
    for i in 0..pts.len() - 1 {
        let bl = mesh.vertices.len() as u32;
        mesh.colored_vertex(Pos2::new(pts[i].x, plot.bottom()), fill);
        mesh.colored_vertex(Pos2::new(pts[i + 1].x, plot.bottom()), fill);
        let a = i as u32;
        let b = a + 1;
        mesh.add_triangle(a, b, bl);
        mesh.add_triangle(b, bl + 1, bl);
    }
    p.add(egui::Shape::mesh(mesh));
}

fn stat_strip(ui: &mut egui::Ui, snap: &Snapshot) {
    let t = &snap.totals;
    // One flat row: nested horizontal Uis add row height and made the Overview
    // budget optimistic.
    ui.horizontal(|ui| {
        stat_pair(ui, "prompt tok", &fmt_count(t.prompt_tokens));
        ui.add_space(theme::S6);
        stat_pair(ui, "completion tok", &fmt_count(t.completion_tokens));
        ui.add_space(theme::S6);
        stat_pair(ui, "stripped tags", &fmt_count(t.stripped_tags));
        ui.add_space(theme::S6);
        stat_pair(ui, "retries", &fmt_count(t.retries));
        ui.add_space(theme::S6);
        stat_pair(ui, "req mean", &fmt_ms(t.request_ms_mean));
    });
}

fn stat_pair(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(theme::section_label(label));
    ui.label(theme::mono(value));
}

fn info_banner(ui: &mut egui::Ui, text: &str) {
    let width = ui.available_width().max(200.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 36.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(
        rect,
        CornerRadius::same(theme::RADIUS_BLOCK),
        T.tint(T.info, T.tint_alpha),
    );
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS_BLOCK),
        Stroke::new(1.0, T.tint(T.info, T.tint_border_alpha)),
        StrokeKind::Inside,
    );
    theme::dot(
        p,
        Pos2::new(rect.left() + 18.0, rect.center().y),
        4.0,
        T.info,
    );
    p.text(
        Pos2::new(rect.left() + 30.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(theme::FONT_BODY),
        T.info,
    );
}

fn info_banner_error(ui: &mut egui::Ui, text: &str) {
    let width = ui.available_width().max(200.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 36.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(
        rect,
        CornerRadius::same(theme::RADIUS_BLOCK),
        T.tint(T.err, T.tint_alpha),
    );
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS_BLOCK),
        Stroke::new(1.0, T.tint(T.err, T.tint_border_alpha)),
        StrokeKind::Inside,
    );
    theme::dot(
        p,
        Pos2::new(rect.left() + 18.0, rect.center().y),
        4.0,
        T.err,
    );
    p.text(
        Pos2::new(rect.left() + 30.0, rect.center().y),
        Align2::LEFT_CENTER,
        text,
        FontId::proportional(theme::FONT_BODY),
        T.err,
    );
}

// ---------------------------------------------------------------------------
// Requests widgets
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct ChipCounts {
    all: usize,
    ok: usize,
    client: usize,
    server: usize,
    err: usize,
}

impl ChipCounts {
    fn from(records: &[RequestRecord]) -> Self {
        let mut c = ChipCounts {
            all: records.len(),
            ..ChipCounts::default()
        };
        for r in records {
            match r.status_class() {
                StatusClass::Success => c.ok += 1,
                StatusClass::ClientError => c.client += 1,
                StatusClass::ServerError => c.server += 1,
                StatusClass::Error => c.err += 1,
                StatusClass::Unknown => {}
            }
        }
        c
    }

    fn get(&self, filter: StatusFilter) -> usize {
        match filter {
            StatusFilter::All => self.all,
            StatusFilter::Ok => self.ok,
            StatusFilter::Client => self.client,
            StatusFilter::Server => self.server,
            StatusFilter::Error => self.err,
        }
    }
}

fn search_field(ui: &mut egui::Ui, text: &mut String, width: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 38.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(theme::RADIUS_PILL), T.inset);
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS_PILL),
        Stroke::new(1.0, T.border),
        StrokeKind::Inside,
    );
    // Magnifier glyph.
    let c = Pos2::new(rect.left() + 18.0, rect.center().y - 1.0);
    p.circle_stroke(c, 5.0, Stroke::new(1.5, T.faint));
    p.line_segment(
        [c + Vec2::new(3.5, 3.5), c + Vec2::new(7.0, 7.0)],
        Stroke::new(1.5, T.faint),
    );
    let content = Rect::from_min_max(
        Pos2::new(rect.left() + 34.0, rect.top() + 8.0),
        Pos2::new(rect.right() - 12.0, rect.bottom() - 8.0),
    );
    ui.put(
        content,
        egui::TextEdit::singleline(text)
            .hint_text("search id / client / status")
            .frame(Frame::new().fill(Color32::TRANSPARENT))
            .margin(Margin::ZERO)
            .desired_width(content.width())
            .font(FontId::proportional(theme::FONT_BODY)),
    );
}

fn filter_chip(
    ui: &mut egui::Ui,
    filter: StatusFilter,
    selected: bool,
    count: usize,
) -> egui::Response {
    let label = format!("{}  {}", filter.label(), count);
    let font = FontId::proportional(theme::FONT_SECTION);
    let text_w = ui.fonts_mut(|f| {
        f.layout_no_wrap(label.clone(), font.clone(), T.text)
            .size()
            .x
    });
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(text_w + 36.0, 30.0), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::RadioButton,
            true,
            selected,
            format!("{} filter", filter.label()),
        )
    });
    let p = ui.painter();
    let dot = match filter {
        StatusFilter::All => T.muted,
        StatusFilter::Ok => T.ok,
        StatusFilter::Client => T.warn,
        StatusFilter::Server => T.err,
        StatusFilter::Error => T.err,
    };
    let (bg, border, fg) = if selected {
        (
            T.tint(T.accent, T.tint_alpha),
            T.tint(T.accent, T.tint_border_alpha),
            T.accent,
        )
    } else {
        (T.inset, T.border, T.muted)
    };
    p.rect_filled(rect, CornerRadius::same(theme::RADIUS_PILL), bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS_PILL),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    if filter != StatusFilter::All {
        theme::dot(p, Pos2::new(rect.left() + 13.0, rect.center().y), 3.0, dot);
    }
    p.text(
        Pos2::new(
            rect.left()
                + if filter == StatusFilter::All {
                    14.0
                } else {
                    22.0
                },
            rect.center().y,
        ),
        Align2::LEFT_CENTER,
        label,
        font,
        fg,
    );
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            CornerRadius::same(theme::RADIUS_PILL),
            Stroke::new(2.0, T.accent),
            StrokeKind::Outside,
        );
    }
    resp
}

/// A pill toggle (mint when on) used for "follow".
fn toggle_chip(ui: &mut egui::Ui, label: &str, value: &mut bool) -> egui::Response {
    let font = FontId::proportional(theme::FONT_SECTION);
    let text_w = ui.fonts_mut(|f| {
        f.layout_no_wrap(label.to_string(), font.clone(), T.text)
            .size()
            .x
    });
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(text_w + 34.0, 30.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, *value, label));
    if resp.clicked()
        || (resp.has_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space)))
    {
        *value = !*value;
    }
    let p = ui.painter();
    let on = *value;
    let fg = if on { T.accent } else { T.muted };
    let border = if on {
        T.tint(T.accent, T.tint_border_alpha)
    } else {
        T.border
    };
    p.rect_filled(
        rect,
        CornerRadius::same(theme::RADIUS_PILL),
        if on {
            T.tint(T.accent, T.tint_alpha)
        } else {
            T.inset
        },
    );
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS_PILL),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    theme::dot(
        p,
        Pos2::new(rect.left() + 14.0, rect.center().y),
        3.0,
        if on { T.accent } else { T.muted },
    );
    p.text(
        Pos2::new(rect.left() + 23.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        fg,
    );
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            CornerRadius::same(theme::RADIUS_PILL),
            Stroke::new(2.0, T.accent),
            StrokeKind::Outside,
        );
    }
    resp
}

fn choice_chip(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let font = FontId::proportional(theme::FONT_SECTION);
    let text_w = ui.fonts_mut(|f| {
        f.layout_no_wrap(label.to_string(), font.clone(), T.text)
            .size()
            .x
    });
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(text_w + 28.0, 30.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, selected, label));
    let p = ui.painter();
    let (bg, border, fg) = if selected {
        (
            T.tint(T.accent, T.tint_alpha),
            T.tint(T.accent, T.tint_border_alpha),
            T.accent,
        )
    } else {
        (T.inset, T.border, T.muted)
    };
    p.rect_filled(rect, CornerRadius::same(theme::RADIUS_PILL), bg);
    p.rect_stroke(
        rect,
        CornerRadius::same(theme::RADIUS_PILL),
        Stroke::new(1.0, border),
        StrokeKind::Inside,
    );
    p.text(rect.center(), Align2::CENTER_CENTER, label, font, fg);
    if resp.has_focus() {
        p.rect_stroke(
            rect.expand(2.0),
            CornerRadius::same(theme::RADIUS_PILL),
            Stroke::new(2.0, T.accent),
            StrokeKind::Outside,
        );
    }
    resp
}

fn table_header(
    ui: &mut egui::Ui,
    view: &RequestsView,
    layout: &requests_view::TableLayout,
) -> Option<SortKey> {
    let width = layout.content_width;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 38.0), Sense::click());
    let p = ui.painter_at(rect);
    p.rect_filled(rect, CornerRadius::same(theme::RADIUS_BLOCK), T.inset);

    let mut x = rect.left();
    let mut clicked = None;
    let pointer = resp.interact_pointer_pos();
    for spec in &layout.columns {
        let cell = Rect::from_min_size(
            Pos2::new(x, rect.top()),
            Vec2::new(spec.width, rect.height()),
        );
        x += spec.width;
        if resp.clicked() {
            if let (Some(pt), Some(key)) = (pointer, spec.sort) {
                if cell.contains(pt) {
                    clicked = Some(key);
                }
            }
        }
        if spec.header.is_empty() {
            continue;
        }
        let active = spec.sort.is_some_and(|k| k == view.sort);
        let label = if active {
            format!("{} {}", spec.header, if view.desc { "↓" } else { "↑" })
        } else {
            spec.header.to_string()
        };
        let (pos, anchor) = if spec.numeric {
            (
                Pos2::new(cell.right() - 10.0, cell.center().y),
                Align2::RIGHT_CENTER,
            )
        } else if spec.column == requests_view::Column::Status {
            (cell.center(), Align2::CENTER_CENTER)
        } else {
            (
                Pos2::new(cell.left() + 10.0, cell.center().y),
                Align2::LEFT_CENTER,
            )
        };
        p.with_clip_rect(cell).text(
            pos,
            anchor,
            label,
            FontId::proportional(theme::FONT_LABEL),
            if active { T.accent } else { T.muted },
        );
    }
    clicked
}

/// Fit text to a pixel width for the mono 11/12 table cells.
fn fit_to_width(text: &str, width: f32, font_size: f32) -> String {
    let usable = (width - 20.0).max(10.0);
    let max_chars = (usable / (font_size * 0.62)).floor() as usize;
    fit(text, max_chars.max(4))
}

fn table_row(
    ui: &mut egui::Ui,
    rec: &RequestRecord,
    index: usize,
    selected: bool,
    layout: &requests_view::TableLayout,
) -> egui::Response {
    let width = layout.content_width;
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, theme::ROW_H), Sense::click());
    resp.widget_info(|| {
        egui::WidgetInfo::selected(
            egui::Role::ListBoxOption,
            true,
            selected,
            format!("request {} {}", rec.short_id(), rec.status),
        )
    });
    let p = ui.painter_at(rect);

    let bg = if selected {
        T.selected
    } else if resp.hovered() {
        T.hover
    } else if index % 2 == 1 {
        T.row_alt
    } else {
        Color32::TRANSPARENT
    };
    if bg != Color32::TRANSPARENT {
        p.rect_filled(rect, CornerRadius::same(theme::RADIUS_BLOCK), bg);
    }
    if selected {
        let bar = Rect::from_min_size(
            Pos2::new(rect.left() + 2.0, rect.top() + 10.0),
            Vec2::new(3.0, rect.height() - 20.0),
        );
        p.rect_filled(bar, CornerRadius::same(2), T.accent);
    }
    if resp.has_focus() && !selected {
        p.rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(theme::RADIUS_BLOCK),
            Stroke::new(2.0, T.accent),
            StrokeKind::Inside,
        );
    }

    let mut x = rect.left();
    for spec in &layout.columns {
        let cell = Rect::from_min_size(
            Pos2::new(x, rect.top()),
            Vec2::new(spec.width, rect.height()),
        );
        x += spec.width;
        let cp = p.with_clip_rect(cell);
        let (pos, anchor) = if spec.numeric {
            (
                Pos2::new(cell.right() - 10.0, cell.center().y),
                Align2::RIGHT_CENTER,
            )
        } else {
            (
                Pos2::new(cell.left() + 10.0, cell.center().y),
                Align2::LEFT_CENTER,
            )
        };
        match spec.column {
            requests_view::Column::Time => {
                cp.text(
                    pos,
                    anchor,
                    fmt_clock_ms(rec.at_ms),
                    FontId::monospace(11.0),
                    T.muted,
                );
            }
            requests_view::Column::Id => {
                cp.text(
                    pos,
                    anchor,
                    fit_to_width(&rec.id, spec.width, 12.0),
                    FontId::monospace(12.0),
                    T.text,
                );
            }
            requests_view::Column::Client => {
                cp.text(
                    pos,
                    anchor,
                    fit_to_width(dash(&rec.client), spec.width, theme::FONT_BODY),
                    FontId::proportional(theme::FONT_BODY),
                    T.muted,
                );
            }
            requests_view::Column::Status => {
                let pill = Rect::from_center_size(cell.center(), Vec2::new(44.0, 22.0));
                let sc = status_color(rec.status_class());
                theme::paint_pill(
                    &cp,
                    pill,
                    dash(&rec.status),
                    FontId::monospace(11.0),
                    sc,
                    T.tint(sc, T.tint_alpha),
                    None,
                );
            }
            requests_view::Column::Ms => {
                cp.text(
                    pos,
                    anchor,
                    fmt_req_ms(rec.ms),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            requests_view::Column::Ttft => {
                cp.text(
                    pos,
                    anchor,
                    fmt_req_ms(rec.ttft_ms),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            requests_view::Column::Tps => {
                cp.text(
                    pos,
                    anchor,
                    fmt_req_tps(rec.decode_tps),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            requests_view::Column::Prompt => {
                cp.text(
                    pos,
                    anchor,
                    fit_to_width(&fmt_prompt_processed(rec), spec.width, 11.0),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            requests_view::Column::Tokens => {
                cp.text(
                    pos,
                    anchor,
                    format!("{} / {}", rec.prompt_tokens, rec.completion_tokens),
                    FontId::monospace(11.0),
                    T.text,
                );
            }
            requests_view::Column::Ret => {
                cp.text(
                    pos,
                    anchor,
                    rec.retries.to_string(),
                    FontId::monospace(11.0),
                    if rec.retries == 0 { T.muted } else { T.warn },
                );
            }
        }
    }

    resp.on_hover_text(format!(
        "{}\n{} · {} · {}\n{}",
        rec.id,
        rec.client,
        rec.path,
        rec.model,
        fmt_epoch_ms(rec.at_ms)
    ))
}

fn dash(value: &str) -> &str {
    if value.is_empty() {
        "—"
    } else {
        value
    }
}

fn field_block(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.label(theme::section_label(label));
    ui.add(egui::Label::new(theme::mono(value)).wrap());
    ui.add_space(theme::S2);
}

fn detail_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.label(theme::section_label(label));
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 20.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.label(theme::mono(fit(value, 28)));
            },
        );
    });
    ui.add_space(theme::S1 + 2.0);
}

fn empty_state(ui: &mut egui::Ui, title: &str, detail: &str) {
    ui.add_space(theme::S8);
    ui.vertical_centered(|ui| {
        ui.set_max_width(480.0);
        theme::card(ui, |ui| {
            ui.set_width(420.0_f32.min(ui.available_width()));
            ui.label(theme::rail_label(title));
            ui.add_space(theme::S2);
            ui.add(
                egui::Label::new(RichText::new(detail).color(T.muted).size(theme::FONT_BODY))
                    .wrap(),
            );
        });
    });
}

fn empty_state_action(
    ui: &mut egui::Ui,
    title: &str,
    detail: &str,
    action: &str,
    clicked: &mut bool,
) {
    ui.add_space(theme::S8);
    ui.vertical_centered(|ui| {
        ui.set_max_width(480.0);
        theme::card(ui, |ui| {
            ui.set_width(420.0_f32.min(ui.available_width()));
            ui.label(theme::rail_label(title));
            ui.add_space(theme::S2);
            ui.label(RichText::new(detail).color(T.muted).size(theme::FONT_BODY));
            ui.add_space(theme::S4);
            if theme::outline_button(ui, action, true, false, 140.0).clicked() {
                *clicked = true;
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Chrome widgets
// ---------------------------------------------------------------------------

fn brand(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::new(18.0, 18.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(5), T.accent);
    let glyph = T.on_accent;
    // Fence posts + rails, centred in the mark.
    for i in 0..3 {
        let x = rect.left() + 5.0 + i as f32 * 4.0;
        p.line_segment(
            [
                Pos2::new(x, rect.top() + 5.0),
                Pos2::new(x, rect.bottom() - 5.0),
            ],
            Stroke::new(1.2, glyph),
        );
    }
    for y in [rect.top() + 7.5, rect.bottom() - 7.5] {
        p.line_segment(
            [
                Pos2::new(rect.left() + 4.0, y),
                Pos2::new(rect.right() - 4.0, y),
            ],
            Stroke::new(1.2, glyph),
        );
    }
    ui.add_space(theme::S2);
    ui.label(
        RichText::new("corral")
            .font(FontId::proportional(17.0))
            .strong()
            .color(T.text),
    );
}

fn theme_button(ui: &mut egui::Ui, choice: ThemeChoice, resolved: ThemeKind) -> egui::Response {
    let dark = resolved.is_dark();
    let tooltip = match choice {
        ThemeChoice::Light => "light theme · click for dark (t)".to_string(),
        ThemeChoice::Dark => "dark theme · click for system (t)".to_string(),
        ThemeChoice::System => {
            format!("system · {} (t)", if dark { "dark" } else { "light" })
        }
    };
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(32.0, 32.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tooltip.clone()));
    let p = ui.painter();
    let bg = if resp.hovered() || resp.has_focus() {
        T.inset
    } else {
        T.surface
    };
    if resp.hovered() || resp.has_focus() {
        p.rect_filled(rect, CornerRadius::same(theme::RADIUS_PILL), T.inset);
    }
    let c = rect.center();
    let fg = T.muted;
    match choice {
        ThemeChoice::Light => {
            // Sun.
            p.circle_filled(c, 4.0, fg);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let dir = Vec2::new(a.cos(), a.sin());
                p.line_segment([c + dir * 6.5, c + dir * 8.5], Stroke::new(1.3, fg));
            }
        }
        ThemeChoice::Dark => {
            // Crescent.
            p.circle_filled(c + Vec2::new(-0.6, 0.0), 6.0, fg);
            p.circle_filled(c + Vec2::new(2.8, -2.4), 5.4, bg);
        }
        ThemeChoice::System => {
            // Monitor with a half-disc inside.
            let screen = Rect::from_center_size(c + Vec2::new(0.0, -1.0), Vec2::new(15.0, 10.0));
            p.rect_stroke(
                screen,
                CornerRadius::same(2),
                Stroke::new(1.3, fg),
                StrokeKind::Inside,
            );
            p.line_segment(
                [c + Vec2::new(0.0, 4.0), c + Vec2::new(0.0, 6.5)],
                Stroke::new(1.3, fg),
            );
            p.line_segment(
                [c + Vec2::new(-4.0, 6.5), c + Vec2::new(4.0, 6.5)],
                Stroke::new(1.3, fg),
            );
            let mut half = Vec::new();
            for i in 0..=8 {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 8.0;
                half.push(c + Vec2::new(a.cos(), a.sin()) * 2.8);
            }
            p.add(egui::Shape::convex_polygon(half, fg, Stroke::NONE));
        }
    }
    if resp.has_focus() {
        p.rect_stroke(
            rect.shrink(1.0),
            CornerRadius::same(theme::RADIUS_PILL),
            Stroke::new(2.0, T.accent),
            StrokeKind::Inside,
        );
    }
    resp.on_hover_text(tooltip)
}

fn icon_button(ui: &mut egui::Ui, tooltip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(32.0, 32.0), Sense::click());
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, tooltip));
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(rect, CornerRadius::same(theme::RADIUS_PILL), T.inset);
    }
    let c = rect.center();
    let r = 7.0;
    let pts: Vec<Pos2> = (0..=22)
        .map(|i| {
            let a = -2.2 + i as f32 / 22.0 * 5.0;
            c + Vec2::new(a.cos(), a.sin()) * r
        })
        .collect();
    let end = *pts.last().unwrap_or(&c);
    p.add(egui::Shape::line(pts, Stroke::new(1.6, T.muted)));
    let tangent = Vec2::new(-(end.y - c.y), end.x - c.x).normalized();
    let normal = Vec2::new(-tangent.y, tangent.x);
    p.add(egui::Shape::convex_polygon(
        vec![
            end + tangent * 3.5,
            end - tangent * 1.0 + normal * 3.0,
            end - tangent * 1.0 - normal * 3.0,
        ],
        T.muted,
        Stroke::NONE,
    ));
    resp.on_hover_text(tooltip)
}

/// A round tick step targeting three intervals across `span`.
fn nice_tick_step(span: f64) -> f64 {
    let raw = (span / 3.0).max(0.01);
    let mut best = 1.0;
    let mut best_err = f64::INFINITY;
    for candidate in [
        1.0, 2.0, 5.0, 10.0, 15.0, 20.0, 30.0, 60.0, 120.0, 300.0, 600.0,
    ] {
        let err = (candidate - raw).abs();
        if err < best_err {
            best = candidate;
            best_err = err;
        }
    }
    best
}

/// Ascending tick offsets from "now": 0, step, 2*step, …, and the left edge.
fn chart_ticks(span: f64) -> Vec<f64> {
    if span <= 0.0 {
        return vec![0.0];
    }
    let step = nice_tick_step(span);
    let mut ticks = vec![0.0];
    let mut at = step;
    while at < span - step * 0.35 {
        ticks.push(at);
        at += step;
    }
    if span - ticks.last().copied().unwrap_or(0.0) > step * 0.6 {
        ticks.push(span);
    }
    ticks
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

/// `(min, mean, max)` of a non-empty slice.
fn spark_stats(samples: &[f64]) -> Option<(f64, f64, f64)> {
    let mut it = samples.iter().copied();
    let first = it.next()?;
    let (mut lo, mut hi, mut sum) = (first, first, first);
    let mut n = 1.0f64;
    for v in it {
        lo = lo.min(v);
        hi = hi.max(v);
        sum += v;
        n += 1.0;
    }
    Some((lo, sum / n, hi))
}

/// Pointer click or keyboard activation (Enter/Space) on a focused widget.
fn activated(ui: &egui::Ui, resp: &egui::Response) -> bool {
    resp.clicked()
        || (resp.has_focus()
            && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space)))
}

fn fmt_req_ms(v: f64) -> String {
    if v > 0.0 {
        fmt_ms(Some(v))
    } else {
        "—".to_string()
    }
}

fn fmt_req_tps(v: f64) -> String {
    if v > 0.0 {
        fmt_rate(Some(v))
    } else {
        "—".to_string()
    }
}

/// Compact prompt-processing summary: `512 tok·2.4k/s·210ms` (tokens, prefill
/// rate, prefill time). Missing values render as `—`.
fn fmt_prompt_processed(rec: &RequestRecord) -> String {
    let tokens = format!("{} tok", fmt_count(rec.prompt_tokens));
    let rate = match rec.prompt_tps() {
        Some(v) if v >= 1_000.0 => format!("{:.1}k/s", v / 1_000.0),
        Some(v) => format!("{v:.0}/s"),
        None => "—".to_string(),
    };
    format!("{tokens}·{rate}·{}", fmt_req_ms(rec.ttft_ms))
}

fn fmt_axis(v: f64) -> String {
    if v < 10.0 {
        format!("{v:.1}")
    } else {
        format!("{v:.0}")
    }
}

fn fmt_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn fmt_ms(v: Option<f64>) -> String {
    match v {
        None => "—".to_string(),
        Some(x) if x >= 1000.0 => format!("{:.2}s", x / 1000.0),
        Some(x) => format!("{:.0}ms", x),
    }
}

fn fmt_rate(v: Option<f64>) -> String {
    match v {
        None => "—".to_string(),
        Some(x) => format!("{:.1}", x),
    }
}

fn fmt_pct(v: Option<f64>) -> String {
    match v {
        None => "—".to_string(),
        Some(x) => format!("{:.1}%", x),
    }
}

fn fmt_dur(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

fn fmt_uptime_short(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h {m:02}m")
    } else if m > 0 {
        format!("{m}m {s:02}s")
    } else {
        format!("{s}s")
    }
}

fn fmt_ago(d: Option<Duration>) -> String {
    let Some(d) = d else {
        return "—".to_string();
    };
    let secs = d.as_secs_f64();
    if secs < 1.0 {
        format!("{secs:.1}s ago")
    } else if secs < 60.0 {
        format!("{secs:.0}s ago")
    } else if secs < 3600.0 {
        format!("{:.0}m ago", secs / 60.0)
    } else {
        format!("{:.1}h ago", secs / 3600.0)
    }
}

fn fmt_poll(d: Duration) -> String {
    if d.as_secs_f64() < 1.0 {
        format!("{} ms", d.as_millis())
    } else {
        format!("{:.1} s", d.as_secs_f64())
    }
}

fn fmt_interval(d: Duration) -> String {
    if d.as_secs_f64() < 1.0 {
        format!("{}ms", d.as_millis())
    } else {
        format!("{:.1}s", d.as_secs_f64())
    }
}

/// Unix milliseconds → `YYYY-MM-DD HH:MM:SS UTC`.
fn fmt_epoch_ms(ms: u64) -> String {
    let secs = (ms / 1000) as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, mo, d) = civil_from_days(days);
    format!(
        "{y:04}-{mo:02}-{d:02} {:02}:{:02}:{:02} UTC",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Full time-of-day, for the recent-requests card.
fn fmt_hms_ms(ms: u64) -> String {
    let sod = ((ms / 1000) % 86_400) as i64;
    format!("{:02}:{:02}:{:02}", sod / 3600, (sod % 3600) / 60, sod % 60)
}

/// Time-of-day only, for dense table rows.
fn fmt_clock_ms(ms: u64) -> String {
    let sod = ((ms / 1000) % 86_400) as i64;
    format!("{:02}:{:02}", sod / 3600, (sod % 3600) / 60)
}

/// Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn port_of(url: &str) -> u16 {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let host = rest.split('/').next().unwrap_or(rest);
    host.rsplit(':')
        .next()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8090)
}

fn base_name(path: &str) -> String {
    path.rsplit('/').next().unwrap_or(path).to_string()
}

/// Shorten a string to `max` chars with an ellipsis, on a char boundary.
fn fit(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_logic() {
        assert_eq!(status_for(false, false, false), Status::Connecting);
        assert_eq!(status_for(true, true, false), Status::Up);
        assert_eq!(status_for(true, false, true), Status::Degraded);
        assert_eq!(status_for(true, false, false), Status::Down);
        // degraded is ignored when connected
        assert_eq!(status_for(true, true, true), Status::Up);
    }

    #[test]
    fn status_colors_map() {
        assert_eq!(status_color(StatusClass::Success), T.ok);
        assert_eq!(status_color(StatusClass::ClientError), T.warn);
        assert_eq!(status_color(StatusClass::ServerError), T.err);
        assert_eq!(status_color(StatusClass::Error), T.err);
        assert_eq!(status_color(StatusClass::Unknown), T.unknown);
    }

    #[test]
    fn status_labels_are_operator_words() {
        assert_eq!(Status::Up.label(), "online");
        assert_eq!(Status::Degraded.label(), "degraded");
        assert_eq!(Status::Down.label(), "metrics offline");
        assert_eq!(Status::Connecting.label(), "connecting");
    }

    #[test]
    fn spark_stats_min_mean_max() {
        assert_eq!(spark_stats(&[2.0, 4.0, 6.0]), Some((2.0, 4.0, 6.0)));
        assert_eq!(spark_stats(&[5.0]), Some((5.0, 5.0, 5.0)));
        assert_eq!(spark_stats(&[]), None);
    }

    #[test]
    fn fmt_count_thresholds() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1_500), "1.5k");
        assert_eq!(fmt_count(2_000_000), "2.0M");
    }

    #[test]
    fn fmt_ms_formats() {
        assert_eq!(fmt_ms(None), "—");
        assert_eq!(fmt_ms(Some(210.0)), "210ms");
        assert_eq!(fmt_ms(Some(1234.0)), "1.23s");
    }

    #[test]
    fn fmt_dur_formats() {
        assert_eq!(fmt_dur(0), "0s");
        assert_eq!(fmt_dur(65), "1m05s");
        assert_eq!(fmt_dur(3_723), "1h02m03s");
    }

    #[test]
    fn uptime_short_omits_seconds_once_hours_are_known() {
        assert_eq!(fmt_uptime_short(0), "0s");
        assert_eq!(fmt_uptime_short(65), "1m 05s");
        assert_eq!(fmt_uptime_short(8_040), "2h 14m");
    }

    #[test]
    fn ago_has_one_decimal_below_a_second() {
        assert_eq!(fmt_ago(None), "—");
        assert_eq!(fmt_ago(Some(Duration::from_millis(400))), "0.4s ago");
        assert_eq!(fmt_ago(Some(Duration::from_secs(12))), "12s ago");
        assert_eq!(fmt_ago(Some(Duration::from_secs(180))), "3m ago");
        assert_eq!(fmt_ago(Some(Duration::from_secs(5_400))), "1.5h ago");
    }

    #[test]
    fn epoch_ms_formats_utc() {
        assert_eq!(fmt_epoch_ms(0), "1970-01-01 00:00:00 UTC");
        assert_eq!(fmt_epoch_ms(1_700_000_000_000), "2023-11-14 22:13:20 UTC");
        assert_eq!(
            fmt_epoch_ms(1_700_000_000_000),
            fmt_epoch_ms(1_700_000_000_999)
        );
    }

    #[test]
    fn hms_ms_includes_seconds() {
        assert_eq!(fmt_hms_ms(0), "00:00:00");
        assert_eq!(fmt_hms_ms(1_700_000_000_000), "22:13:20");
    }

    fn measure_overview(budget: f32, has_banner: bool, width: f32) -> f32 {
        theme::set_theme_kind(ThemeKind::Light);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut collector = Collector::demo("http://127.0.0.1:8090");
        let snap = collector.poll();
        let (chart_h, recent_h) = overview_heights(budget, has_banner);
        let tiles = vec![
            Tile {
                label: "requests",
                value: "6".into(),
                sub: "8.0 /min".into(),
                samples: vec![1.0, 2.0],
            },
            Tile {
                label: "avg tok/s",
                value: "104".into(),
                sub: "peak 140".into(),
                samples: vec![1.0, 2.0],
            },
            Tile {
                label: "ttft",
                value: "180ms".into(),
                sub: "mean 240ms".into(),
                samples: vec![1.0, 2.0],
            },
            Tile {
                label: "reasoning share",
                value: "18.8%".into(),
                sub: "320 tok".into(),
                samples: vec![1.0, 2.0],
            },
        ];
        let mut height = 0.0;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 2000.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            ui.set_width(width);
            ui.spacing_mut().item_spacing.y = 0.0;
            let top = ui.min_rect().top();
            hero_row(ui, &tiles);
            ui.add_space(theme::S3);
            let req: Vec<f64> = snap.sparkline.clone();
            throughput_card(
                ui,
                &snap.sparkline,
                &req,
                Duration::from_millis(500),
                chart_h,
            );
            ui.add_space(theme::S3);
            stat_strip(ui, &snap);
            if has_banner {
                ui.add_space(theme::S2);
                info_banner(ui, "28 control tokens stripped — guard active");
            }
            ui.add_space(theme::S3);
            let mut go = false;
            let mut select = None;
            recent_card(ui, &snap.requests, recent_h, &mut go, &mut select);
            height = ui.min_rect().bottom() - top;
        });
        out.drop_without_applying_deltas();
        height
    }

    #[test]
    fn recent_rows_never_leave_a_half_row() {
        assert_eq!(recent_row_plan(130.0, 5), (5, 0));
        assert_eq!(recent_row_plan(130.0, 6), (4, 2));
        assert_eq!(recent_row_plan(108.0, 5), (3, 2));
        assert_eq!(recent_row_plan(108.0, 3), (3, 0));
        assert_eq!(recent_row_plan(200.0, 10), (5, 5));
        for space in [60.0_f32, 80.0, 108.0, 130.0, 160.0] {
            for total in 0..=8 {
                let (rows, hidden) = recent_row_plan(space, total);
                assert!(rows <= total);
                assert_eq!(rows + hidden, total);
                if rows > 0 {
                    assert!(rows as f32 * RECENT_ROW_H <= space.max(75.0));
                    if hidden > 0 {
                        assert!(
                            rows as f32 * RECENT_ROW_H + RECENT_FOOTER_H
                                <= space.max(75.0 + RECENT_FOOTER_H)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn overview_content_height_fits_the_1040p_budget() {
        let actual = measure_overview(772.0, true, 1572.0);
        assert!(
            actual <= 772.0,
            "overview content was {actual}px for a 772px budget"
        );
        let actual_812 = measure_overview(812.0, true, 1572.0);
        assert!(
            actual_812 <= 812.0,
            "overview content was {actual_812}px for an 812px budget"
        );
        // At 820p the page is allowed to scroll rather than clip.
        let actual_min = measure_overview(552.0, true, 752.0);
        assert!(actual_min > 552.0, "expected the 820p page to scroll");
    }

    #[test]
    fn overview_grows_into_extra_height() {
        let (chart, recent) = overview_heights(812.0, true);
        assert_eq!(chart, 250.0);
        assert_eq!(recent, 222.0);
        assert!(overview_content_height(812.0, true) <= 812.0);
        // ~1040p: ~316px chart card and enough recent-card height for 5 rows.
        let (chart_1040, recent_1040) = overview_heights(772.0, true);
        assert!((chart_1040 + 88.0 - 298.0).abs() < 0.1);
        assert_eq!(recent_1040, 222.0);
        assert!(overview_content_height(772.0, true) <= 772.0);
        // Recent-card row rule: 1040p fits five whole rows; the small window
        // truncates whole rows and reserves the "+N more" line.
        let (_, recent_rows_at_1040) = overview_heights(772.0, true);
        let space_1040 = recent_rows_at_1040 - 40.0 - 52.0;
        assert_eq!(recent_row_plan(space_1040, 6), (4, 2));
        let (small_chart, small_recent) = overview_heights(552.0, true);
        assert_eq!(small_chart, theme::CHART_H);
        assert_eq!(small_recent, 200.0);
        let plan = recent_row_plan(small_recent - 40.0 - 52.0, 6);
        assert!((3..=5).contains(&plan.0));
        assert_eq!(plan.0 + plan.1, 6);
        assert!(overview_content_height(552.0, true) > 552.0);
    }

    #[test]
    fn chart_ticks_use_even_round_steps() {
        assert_eq!(chart_ticks(30.0), vec![0.0, 10.0, 20.0, 30.0]);
        assert_eq!(chart_ticks(7.0), vec![0.0, 2.0, 4.0, 6.0]);
        let sixty = chart_ticks(59.5);
        assert_eq!(sixty, vec![0.0, 20.0, 40.0, 59.5]);
        assert_eq!(nice_tick_step(30.0), 10.0);
    }

    #[test]
    fn poll_interval_has_a_space() {
        assert_eq!(fmt_poll(Duration::from_millis(500)), "500 ms");
        assert_eq!(fmt_poll(Duration::from_secs(2)), "2.0 s");
    }

    #[test]
    fn clock_ms_is_time_of_day() {
        assert_eq!(fmt_clock_ms(0), "00:00");
        assert_eq!(fmt_clock_ms(1_700_000_000_000), "22:13");
    }

    #[test]
    fn port_parsing() {
        assert_eq!(port_of("http://127.0.0.1:8090"), 8090);
        assert_eq!(port_of("http://127.0.0.1:18090/"), 18090);
        assert_eq!(port_of("127.0.0.1"), 8090);
        assert_eq!(port_of("http://localhost"), 8090);
    }

    #[test]
    fn interval_formatting() {
        assert_eq!(fmt_interval(Duration::from_millis(500)), "500ms");
        assert_eq!(fmt_interval(Duration::from_secs(1)), "1.0s");
    }

    #[test]
    fn fit_is_char_safe() {
        assert_eq!(fit("short", 8), "short");
        assert_eq!(fit("0123456789", 6), "01234…");
        assert_eq!(fit("héllo", 3), "hé…");
    }

    #[test]
    fn request_zero_values_render_as_dashes() {
        assert_eq!(fmt_req_ms(0.0), "—");
        assert_eq!(fmt_req_ms(210.0), "210ms");
        assert_eq!(fmt_req_tps(0.0), "—");
        assert_eq!(fmt_req_tps(32.5), "32.5");
        assert_eq!(dash(""), "—");
        assert_eq!(dash("qwen"), "qwen");
    }

    #[test]
    fn axis_labels_keep_a_decimal_for_small_ranges() {
        assert_eq!(fmt_axis(0.0), "0.0");
        assert_eq!(fmt_axis(4.5), "4.5");
        assert_eq!(fmt_axis(104.0), "104");
    }

    #[test]
    fn prompt_processed_shows_tokens_rate_and_time() {
        let recs = corral_dashboard::model::parse_requests(
            r#"[{"id":"a","ttft_ms":200,"prompt_tokens":2400},
                {"id":"b","ttft_ms":0,"prompt_tokens":512}]"#,
        )
        .expect("fixture");
        assert_eq!(fmt_prompt_processed(&recs[0]), "2.4k tok·12.0k/s·200ms");
        assert_eq!(fmt_prompt_processed(&recs[1]), "512 tok·—·—");
    }

    fn collect_shape_colors(shape: &egui::Shape, out: &mut Vec<Color32>) {
        match shape {
            egui::Shape::Text(text) => {
                if let Some(c) = text.override_text_color {
                    out.push(c);
                }
                out.extend(text.galley.job.sections.iter().map(|s| s.format.color));
                out.push(text.fallback_color);
            }
            egui::Shape::Vec(shapes) => {
                for s in shapes {
                    collect_shape_colors(s, out);
                }
            }
            _ => {}
        }
    }

    fn representative_text_colors(kind: ThemeKind) -> Vec<Color32> {
        theme::set_theme_kind(kind);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let recs = corral_dashboard::model::parse_requests(
            r#"[{"id":"ie-1a2b3c4d","client":"opencode","status":200,"ms":1200,"ttft_ms":210,"decode_tps":32.5,"prompt_tokens":512,"completion_tokens":300,"at_ms":1700000000000}]"#,
        )
        .expect("fixture");
        let view = RequestsView::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 700.0))),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            ui.set_width(760.0);
            theme::kpi_tile(ui, "requests", "12", "4.0 /min", &[1.0, 2.0], T.accent);
            let _ = theme::pill(ui, "online", T.ok, T.tint(T.ok, T.tint_alpha), None);
            let _ = theme::dot_pill(ui, "degraded", T.warn);
            throughput_card(
                ui,
                &[12.0, 18.0, 9.0],
                &[1.0, 2.0, 1.0],
                Duration::from_millis(500),
                theme::CHART_H,
            );
            let layout = requests_view::table_layout(ui.available_width());
            let _ = table_header(ui, &view, &layout);
            let _ = table_row(ui, &recs[0], 0, true, &layout);
        });
        let mut colors = Vec::new();
        for clipped in &out.shapes {
            collect_shape_colors(&clipped.shape, &mut colors);
        }
        out.drop_without_applying_deltas();
        colors
    }

    #[test]
    fn text_colors_are_themed_in_both_modes() {
        for kind in [ThemeKind::Light, ThemeKind::Dark] {
            let active = *kind.theme();
            let colors = representative_text_colors(kind);
            assert!(!colors.is_empty(), "no text was rendered");
            for c in colors {
                // Placeholder / fully transparent text is not a real glyph color.
                if c.a() == 0 {
                    continue;
                }
                assert_ne!(c, active.canvas_top, "text painted in the canvas colour");
                assert_ne!(c, active.canvas_bottom, "text painted in the canvas colour");
                assert_ne!(c, active.surface, "text painted in the surface colour");
                assert_ne!(c, active.inset, "text painted in the inset colour");
                assert!(
                    theme::contrast_ratio(c, active.surface) > 1.5,
                    "text {c:?} is effectively invisible on the surface"
                );
                let allowed = [
                    active.text,
                    active.muted,
                    active.faint,
                    active.accent,
                    active.on_accent,
                    active.ok,
                    active.warn,
                    active.err,
                    active.info,
                    active.unknown,
                ];
                assert!(
                    allowed.contains(&c),
                    "text {c:?} is not one of the {:?} theme tokens",
                    if active.dark { "dark" } else { "light" }
                );
            }
        }
        theme::set_theme_kind(ThemeKind::Light);
    }

    /// Headless layout smoke test: draw the Overview and Requests widgets at the
    /// minimum main width and a comfortable width. Catches division-by-zero and
    /// layout panics without a window.
    #[test]
    fn widgets_layout_headless() {
        theme::set_theme_kind(ThemeKind::Light);
        let recs = corral_dashboard::model::parse_requests(
            r#"[{"id":"ie-1a2b3c4d","client":"opencode","model":"m","path":"/v1/chat/completions","stream":true,"status":200,"ms":1234.5,"ttft_ms":210.0,"decode_tps":32.5,"prompt_tokens":512,"completion_tokens":300,"reasoning_tokens":120,"retries":0,"stripped":1,"at_ms":1700000000000}]"#,
        )
        .expect("fixture parses");
        let mut collector = Collector::demo("http://127.0.0.1:8090");
        let snap = collector.poll();

        for width in [420.0_f32, 760.0] {
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let mut search = String::new();
            let view = RequestsView::default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, 700.0))),
                ..Default::default()
            };
            let out = ctx.run_ui(input, |ui| {
                ui.set_width(width);
                let tiles = vec![
                    Tile {
                        label: "requests",
                        value: "12".into(),
                        sub: "4.0 /min".into(),
                        samples: vec![1.0, 2.0, 1.5],
                    },
                    Tile {
                        label: "ttft",
                        value: "210ms".into(),
                        sub: "mean 200ms".into(),
                        samples: vec![0.0, 0.0],
                    },
                ];
                hero_row(ui, &tiles);
                throughput_card(
                    ui,
                    &[12.0, 18.0, 9.0],
                    &[1.0, 2.0, 1.0],
                    Duration::from_millis(500),
                    theme::CHART_H,
                );
                stat_strip(ui, &snap);
                search_field(ui, &mut search, 236.0);
                let counts = ChipCounts::from(&recs);
                for f in StatusFilter::ALL {
                    let _ = filter_chip(ui, f, false, counts.get(f));
                }
                let layout = requests_view::table_layout(ui.available_width());
                let _ = table_header(ui, &view, &layout);
                let _ = table_row(ui, &recs[0], 0, true, &layout);
                let _ = table_row(ui, &recs[0], 1, false, &layout);
            });
            out.drop_without_applying_deltas();
        }
    }

    // --- threading seam (windowless: egui::Context::default() is valid headless) ---

    #[test]
    fn poll_thread_publishes_demo_snapshots() {
        let cfg = AppConfig {
            base_url: "http://127.0.0.1:8090".to_string(),
            demo: true,
            interval: Duration::from_millis(10),
            initial_tab: "overview".to_string(),
            theme: ThemeChoice::Light,
        };
        let (rx, _ctl, err) = spawn_poll(cfg, egui::Context::default());
        assert!(err.is_none(), "spawn should succeed: {err:?}");

        let st = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("demo poll thread should publish a snapshot");
        assert!(st.snapshot.connected);
        assert!(st.snapshot.demo);
    }

    #[test]
    fn poll_thread_honors_pause_and_resume() {
        let cfg = AppConfig {
            base_url: "http://127.0.0.1:8090".to_string(),
            demo: true,
            interval: Duration::from_millis(20),
            initial_tab: "overview".to_string(),
            theme: ThemeChoice::Light,
        };
        let (rx, ctl, err) = spawn_poll(cfg, egui::Context::default());
        assert!(err.is_none());

        rx.recv_timeout(Duration::from_secs(2))
            .expect("first snapshot");

        // Pause, drain in-flight, then assert nothing arrives for 200 ms
        // (well over the 20 ms interval).
        ctl.pause();
        std::thread::sleep(Duration::from_millis(60));
        while rx.try_recv().is_ok() {}

        let mut received_while_paused = false;
        let deadline = Instant::now() + Duration::from_millis(200);
        while Instant::now() < deadline {
            if rx.try_recv().is_ok() {
                received_while_paused = true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !received_while_paused,
            "no snapshots should arrive while paused"
        );

        // Resume and expect a fresh snapshot.
        ctl.resume();
        let st = rx
            .recv_timeout(Duration::from_secs(2))
            .expect("snapshot after resume");
        assert!(st.snapshot.connected);
    }
}
