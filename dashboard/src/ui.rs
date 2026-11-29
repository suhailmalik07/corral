//! The eframe/egui dashboard UI.
//!
//! Polling runs on a dedicated `std::thread` (`corral-poll`) that calls the
//! synchronous [`corral_dashboard::model::Collector::poll`] and publishes each
//! [`Snapshot`] over an `mpsc` channel. The UI thread never blocks: it drains the
//! channel with `try_recv` and repaints via `egui::Context::request_repaint()`.
//!
//! Pause/resume is exposed through [`PollControl`] — the seam the phase-2
//! `corral` control panel uses to halt polling while a model loads.

use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eframe::egui::{self, Color32, CornerRadius, Pos2, RichText, Sense, Stroke, Vec2};

use corral_dashboard::model::http::Client as SidecarClient;
use corral_dashboard::model::{Collector, RequestRecord, Snapshot, StatusClass, SPARKLINE_DRAW};

use crate::control::panel::{self, Intent};
use crate::control::thread;
use crate::control::{ControlHandle, Event, PanelState, UnloadAction};

/// CLI/launch configuration for the app.
#[derive(Clone, Debug)]
pub struct AppConfig {
    pub base_url: String,
    pub demo: bool,
    pub interval: Duration,
}

// ---------------------------------------------------------------------------
// Status + colours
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
            Status::Up => "up",
            Status::Degraded => "degraded",
            Status::Down => "down",
            Status::Connecting => "connecting",
        }
    }

    fn color(self) -> Color32 {
        match self {
            Status::Up => GREEN,
            Status::Degraded => AMBER,
            Status::Down => RED,
            Status::Connecting => Color32::from_gray(0x88),
        }
    }
}

const GREEN: Color32 = Color32::from_rgb(0x4c, 0xaf, 0x50);
const AMBER: Color32 = Color32::from_rgb(0xff, 0xb7, 0x4d);
const RED: Color32 = Color32::from_rgb(0xe5, 0x73, 0x73);
const ACCENT: Color32 = Color32::from_rgb(0x4f, 0xc3, 0xf7);
const CARD_BG: Color32 = Color32::from_gray(28);
const PLOT_BG: Color32 = Color32::from_gray(20);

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
        StatusClass::Success => GREEN,
        StatusClass::ClientError => AMBER,
        StatusClass::ServerError | StatusClass::Error => RED,
        StatusClass::Unknown => Color32::from_gray(0x88),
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
// The app
// ---------------------------------------------------------------------------

pub struct CorralApp {
    cfg: AppConfig,
    rx: Receiver<UiState>,
    poll_control: PollControl,
    state: Option<UiState>,
    spawn_error: Option<String>,
    // Phase 2 — engine/config control panel.
    panel: PanelState,
    control_rx: Option<Receiver<Event>>,
    control_handle: Option<ControlHandle>,
    control_notice: Option<String>,
}

impl CorralApp {
    pub fn new(cc: &eframe::CreationContext<'_>, cfg: AppConfig) -> Self {
        cc.egui_ctx.set_visuals(egui::Visuals::dark());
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
        }
    }

    fn drain(&mut self) {
        while let Ok(st) = self.rx.try_recv() {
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

    fn header_error(&self) -> Option<String> {
        if let Some(e) = &self.spawn_error {
            return Some(e.clone());
        }
        self.state.as_ref().and_then(|s| s.snapshot.error.clone())
    }

    // -- panels -------------------------------------------------------------

    fn header(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(6.0);
            let status = self.status();
            ui.horizontal(|ui| {
                // status dot
                let (dot, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                ui.painter()
                    .circle_filled(dot.center(), 5.0, status.color());
                ui.label(RichText::new(status.label()).color(status.color()).strong());
                if self.cfg.demo {
                    ui.label(RichText::new("· synthetic demo").italics().weak());
                }
                ui.separator();
                ui.label(format!("base {}", self.cfg.base_url));
                ui.separator();
                ui.label(format!("model {}", self.model_label()));
                ui.separator();
                ui.label(format!("up {}", fmt_dur(self.uptime_secs())));
                ui.separator();
                ui.label(format!("last poll {}", fmt_time(self.last_poll())));
            });
            if let Some(err) = self.header_error() {
                ui.label(RichText::new(err).color(RED).small());
            }
            ui.add_space(6.0);
        });
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        egui::Panel::bottom("footer").show(ui, |ui| {
            ui.add_space(4.0);
            let control_available = self.control_handle.is_some();
            let intent = panel::show(&mut self.panel, control_available, &self.control_notice, ui);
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
            ui.add_space(4.0);
        });
    }

    fn body(&mut self, ui: &mut egui::Ui) {
        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    ui.add_space(10.0);
                    self.cards(ui);
                    ui.add_space(14.0);
                    self.sparkline(ui);
                    ui.add_space(14.0);
                    self.table(ui);
                    ui.add_space(10.0);
                });
        });
    }

    fn cards(&mut self, ui: &mut egui::Ui) {
        let Some(state) = &self.state else {
            ui.label(RichText::new("waiting for the first poll…").weak());
            return;
        };
        let s = &state.snapshot;
        let t = &s.totals;

        let cards = [
            Card::new("requests", &fmt_count(t.requests))
                .sub(&format!("{} /min", fmt_rate(s.rates.requests_per_min))),
            Card::new("prompt tok", &fmt_count(t.prompt_tokens)),
            Card::new("completion tok", &fmt_count(t.completion_tokens)),
            Card::new("reasoning tok", &fmt_count(t.reasoning_tokens))
                .sub(&format!("{} share", fmt_pct(s.reasoning_share_pct()))),
            Card::new("stripped tags", &fmt_count(t.stripped_tags)),
            Card::new("retries", &fmt_count(t.retries)),
            Card::new(
                "ttft",
                &format!("{} / {}", fmt_ms(s.ttft_last_ms), fmt_ms(t.ttft_mean_ms)),
            )
            .sub("last / mean"),
            Card::new("decode", &format!("{} tok/s", fmt_rate(t.decode_tps_mean))),
        ];

        // Responsive grid: columns by available width.
        let cols = ((ui.available_width() / 190.0).floor() as usize).clamp(1, 4);
        for chunk in cards.chunks(cols) {
            ui.columns(chunk.len(), |cols_ui| {
                for (i, card) in chunk.iter().enumerate() {
                    card_ui(&mut cols_ui[i], card);
                }
            });
            ui.add_space(6.0);
        }
    }

    fn sparkline(&mut self, ui: &mut egui::Ui) {
        let data: Vec<f64> = match &self.state {
            Some(st) => st
                .snapshot
                .sparkline
                .iter()
                .rev()
                .take(SPARKLINE_DRAW)
                .rev()
                .copied()
                .collect(),
            None => Vec::new(),
        };

        if data.len() < 2 {
            ui.label(RichText::new("decode tok/s — waiting for samples…").weak());
            return;
        }

        let (min, mean, max) = spark_stats(&data).unwrap_or((0.0, 0.0, 0.0));
        ui.horizontal(|ui| {
            ui.label(RichText::new("decode tok/s").strong());
            ui.label(
                RichText::new(format!(
                    "min {} · mean {} · max {}",
                    fmt_rate(Some(min)),
                    fmt_rate(Some(mean)),
                    fmt_rate(Some(max))
                ))
                .weak(),
            );
        });

        let size = Vec2::new(ui.available_width(), 80.0);
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, CornerRadius::ZERO, PLOT_BG);

        let range = if max > min { max - min } else { 1.0 };
        let n = data.len();
        let step = rect.width() / (n - 1) as f32;
        let y_of = |v: f64| {
            let t = (((v - min) / range) as f32).clamp(0.0, 1.0);
            rect.bottom() - 4.0 - t * (rect.height() - 8.0)
        };

        let pts: Vec<Pos2> = data
            .iter()
            .enumerate()
            .map(|(i, &v)| Pos2::new(rect.left() + i as f32 * step, y_of(v)))
            .collect();

        // Filled baseline.
        let mut poly = pts.clone();
        poly.push(Pos2::new(rect.right(), rect.bottom()));
        poly.push(Pos2::new(rect.left(), rect.bottom()));
        painter.add(egui::Shape::convex_polygon(
            poly,
            Color32::from_rgba_unmultiplied(0x4f, 0xc3, 0xf7, 40),
            Stroke::NONE,
        ));
        // Line.
        painter.add(egui::Shape::line(pts, Stroke::new(1.5, ACCENT)));
    }

    fn table(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("recent requests").strong());
        ui.add_space(4.0);

        let requests: Vec<RequestRecord> = match &self.state {
            Some(st) => st.snapshot.requests.iter().take(50).cloned().collect(),
            None => Vec::new(),
        };
        if requests.is_empty() {
            ui.label(RichText::new("no requests yet").weak());
            return;
        }

        egui::ScrollArea::vertical()
            .max_height(ui.available_height())
            .show(ui, |ui| {
                egui::Grid::new("requests")
                    .striped(true)
                    .spacing([10.0, 4.0])
                    .show(ui, |ui| {
                        for h in [
                            "id", "client", "status", "ms", "ttft", "tok/s", "tokens", "ret", "str",
                        ] {
                            ui.label(RichText::new(h).small().strong());
                        }
                        ui.end_row();

                        for r in &requests {
                            ui.label(RichText::new(r.short_id()).monospace());
                            ui.label(&r.client);
                            ui.colored_label(status_color(r.status_class()), &r.status);
                            ui.label(fmt_ms(Some(r.ms)));
                            ui.label(fmt_ms(Some(r.ttft_ms)));
                            ui.label(fmt_rate(Some(r.decode_tps)));
                            ui.label(format!("{}/{}", r.prompt_tokens, r.completion_tokens));
                            ui.label(r.retries.to_string());
                            ui.label(r.stripped.to_string());
                            ui.end_row();
                        }
                    });
            });
    }
}

impl eframe::App for CorralApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();
        self.drain_control();

        let (quit, refresh) = ctx.input(|i| {
            (
                i.key_pressed(egui::Key::Q) || i.key_pressed(egui::Key::Escape),
                i.key_pressed(egui::Key::R),
            )
        });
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
            let (load_key, unload_key, status_key) = ctx.input(|i| {
                (
                    i.key_pressed(egui::Key::L),
                    i.key_pressed(egui::Key::U),
                    i.key_pressed(egui::Key::F5),
                )
            });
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

        // Backstop so the UI keeps draining the channels even if publishes stop.
        ctx.request_repaint_after(self.cfg.interval);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.drain(); // idempotent; ensures a fresh snapshot even if `logic` was skipped
        self.drain_control();
        self.header(ui);
        self.footer(ui);
        self.body(ui);
    }
}

// ---------------------------------------------------------------------------
// Widgets + formatting
// ---------------------------------------------------------------------------

struct Card {
    label: &'static str,
    value: String,
    sub: Option<String>,
}

impl Card {
    fn new(label: &'static str, value: &str) -> Self {
        Card {
            label,
            value: value.to_string(),
            sub: None,
        }
    }

    fn sub(mut self, sub: &str) -> Self {
        self.sub = Some(sub.to_string());
        self
    }
}

fn card_ui(ui: &mut egui::Ui, card: &Card) {
    egui::Frame::group(ui.style())
        .fill(CARD_BG)
        .corner_radius(CornerRadius::same(6))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(RichText::new(card.label).small().weak());
            ui.label(RichText::new(&card.value).size(20.0).strong());
            if let Some(sub) = &card.sub {
                ui.label(RichText::new(sub).small().weak());
            }
        });
}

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

fn fmt_time(t: Option<SystemTime>) -> String {
    match t {
        None => "—".to_string(),
        Some(t) => {
            let secs = t
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            let (h, m, s) = (secs % 86400 / 3600, secs % 3600 / 60, secs % 60);
            format!("{h:02}:{m:02}:{s:02}Z")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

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
        assert_eq!(status_color(StatusClass::Success), GREEN);
        assert_eq!(status_color(StatusClass::ClientError), AMBER);
        assert_eq!(status_color(StatusClass::ServerError), RED);
        assert_eq!(status_color(StatusClass::Error), RED);
        assert_eq!(status_color(StatusClass::Unknown), Color32::from_gray(0x88));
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

    // --- threading seam (windowless: egui::Context::default() is valid headless) ---

    #[test]
    fn poll_thread_publishes_demo_snapshots() {
        let cfg = AppConfig {
            base_url: "http://127.0.0.1:8090".to_string(),
            demo: true,
            interval: Duration::from_millis(10),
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
