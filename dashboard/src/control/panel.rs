//! The left rail: engine/config control, live services, GPU, loaded model and
//! recent runs.
//!
//! Pure view: it mutates [`PanelState`] and returns an optional [`Intent`]; the
//! caller (ui.rs) maps intents to control-thread commands and metrics-poll
//! pause/resume. No process spawning and no `unload` ever runs here. The state
//! machine in [`super::state`] is unchanged; only the skin is new.

use std::time::Duration;

use eframe::egui::{self, Align, Color32, FontId, Layout, Pos2, RichText, Sense, Vec2};

use crate::gpu::GpuStats;
use crate::theme::{self, T};

use super::state::{ConfigOption, EngineOption, PanelState, Phase, ServiceState};

/// What the caller should do after this frame's interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Load(i64),
    Unload,
    RefreshOptions,
}

/// Render the rail. Returns the [`Intent`] to execute, if any.
pub fn show(
    state: &mut PanelState,
    control_available: bool,
    notice: &Option<String>,
    gpu: &GpuStats,
    model_name: &str,
    demo: bool,
    ui: &mut egui::Ui,
) -> Option<Intent> {
    let mut intent = egui::ScrollArea::vertical()
        .id_salt("rail_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            rail_contents(state, control_available, notice, gpu, model_name, demo, ui)
        })
        .inner;

    // Confirmation modal.
    if state.confirm_unload {
        if let Some(i) = unload_modal(state, ui) {
            intent = Some(i);
        }
    }

    intent
}

/// The rail body without the scroll container. Kept separate so a headless test
/// can measure its intrinsic height (regression: a vertical `with_layout` used
/// to absorb the whole available height).
fn rail_contents(
    state: &mut PanelState,
    control_available: bool,
    notice: &Option<String>,
    gpu: &GpuStats,
    model_name: &str,
    demo: bool,
    ui: &mut egui::Ui,
) -> Option<Intent> {
    let mut intent = None;
    ui.set_width(ui.available_width().max(80.0));
    // The rail is dense by design; the explicit section gaps below provide the
    // breathing room, so keep the implicit widget spacing tight.
    ui.spacing_mut().item_spacing.y = 4.0;

    rail_section(ui, "Stack", demo, true);

    ui.label(theme::section_label("engine"));
    ui.add_space(theme::S1);
    engine_picker(state, ui);
    ui.add_space(theme::S2);

    ui.label(theme::section_label("config"));
    ui.add_space(theme::S1);
    config_picker(state, ui);
    ui.add_space(theme::S3);

    let width = ui.available_width();
    let load_enabled = control_available && state.load_enabled();
    if theme::primary_button(ui, "Load", load_enabled, width).clicked() {
        if let Some((id, _name)) = state.begin_load() {
            intent = Some(Intent::Load(id));
        }
    }
    ui.add_space(theme::S2);

    let unload_enabled = control_available && state.unload_enabled();
    let ready = matches!(state.phase, Phase::Ready { .. });
    if theme::outline_button(ui, "Unload", unload_enabled, ready, width).clicked()
        && state.request_unload() == super::state::UnloadAction::Unload
    {
        intent = Some(Intent::Unload);
    }

    ui.add_space(theme::S1);
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 30.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            if theme::ghost_button(ui, "refresh options", control_available).clicked() {
                intent = Some(Intent::RefreshOptions);
            }
        },
    );

    ui.add_space(theme::S3);
    phase_line(state, ui);
    if let Some(n) = notice {
        ui.add_space(theme::S1);
        ui.add(egui::Label::new(RichText::new(n).color(T.err).size(theme::FONT_SECTION)).wrap());
    } else if !control_available {
        ui.add_space(theme::S1);
        ui.label(
            RichText::new("engine controls unavailable")
                .color(T.muted)
                .size(theme::FONT_SECTION),
        );
    }

    ui.add_space(theme::S3);
    service_row(ui, "engine", &state.live.engine, state.live.engine_pid);
    service_row(ui, "sidecar", &state.live.sidecar, state.live.sidecar_pid);
    service_row(ui, "proxy", &state.live.proxy, state.live.proxy_pid);

    gpu_section(ui, gpu, demo);
    model_section(ui, state, model_name, demo);
    recent_runs(ui, state);

    intent
}

fn engine_picker(state: &mut PanelState, ui: &mut egui::Ui) {
    let engines = state.engines.clone();
    let mut sel = state.selected_engine;
    let text = engines
        .iter()
        .find(|e| Some(e.id) == sel)
        .map(engine_label)
        .unwrap_or_else(|| "—".to_string());
    egui::ComboBox::from_id_salt("engine")
        .selected_text(RichText::new(fit(&text, 26)).size(theme::FONT_BODY))
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut sel, None, "—");
            for e in &engines {
                ui.selectable_value(&mut sel, Some(e.id), engine_label(e));
            }
        });
    if sel != state.selected_engine {
        state.select_engine(sel);
    }
}

fn config_picker(state: &mut PanelState, ui: &mut egui::Ui) {
    let configs = state.configs.clone();
    let mut sel = state.selected_config;
    let text = configs
        .iter()
        .find(|c| Some(c.id) == sel)
        .map(config_label)
        .unwrap_or_else(|| "—".to_string());
    egui::ComboBox::from_id_salt("config")
        .selected_text(RichText::new(fit(&text, 26)).size(theme::FONT_BODY))
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            ui.selectable_value(&mut sel, None, "—");
            for c in &configs {
                ui.selectable_value(&mut sel, Some(c.id), config_label(c));
            }
        });
    if sel != state.selected_config {
        state.select_config(sel);
    }
}

fn engine_label(e: &EngineOption) -> String {
    if e.missing {
        format!("{} (MISSING)", e.name)
    } else {
        e.name.clone()
    }
}

fn config_label(c: &ConfigOption) -> String {
    let ctx = c
        .ctx
        .map(|x| format!("{x} ctx"))
        .unwrap_or_else(|| "default ctx".to_string());
    format!("{} · {}", c.name, ctx)
}

fn service_row(ui: &mut egui::Ui, name: &str, st: &ServiceState, pid: Option<u32>) {
    let width = ui.available_width().max(80.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 26.0), Sense::hover());
    let p = ui.painter();
    let color = match st {
        ServiceState::Up => T.ok,
        ServiceState::External => T.warn,
        ServiceState::Down => T.muted,
    };
    let label = st.label();
    theme::dot(p, Pos2::new(rect.left() + 5.0, rect.center().y), 3.5, color);
    p.text(
        Pos2::new(rect.left() + 15.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        name,
        FontId::proportional(theme::FONT_BODY),
        T.text,
    );
    if let Some(pid) = pid {
        p.text(
            Pos2::new(
                rect.left() + 15.0 + name.len() as f32 * 6.6 + 6.0,
                rect.center().y,
            ),
            egui::Align2::LEFT_CENTER,
            pid.to_string(),
            FontId::monospace(theme::FONT_LOG),
            T.muted,
        );
    }
    p.text(
        Pos2::new(rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        label,
        FontId::proportional(theme::FONT_SECTION),
        color,
    );
}

fn rail_section(ui: &mut egui::Ui, label: &str, demo: bool, first: bool) {
    if !first {
        ui.add_space(theme::S6);
    }
    let resp = ui.label(theme::rail_label(label));
    if demo {
        // Painted inline so the tag cannot add a row and push sections down.
        let tag = egui::Rect::from_min_size(
            Pos2::new(resp.rect.right() + 6.0, resp.rect.center().y - 8.0),
            Vec2::new(30.0, 16.0),
        );
        theme::paint_tag(ui.painter(), tag, "live");
    }
    ui.add_space(theme::S2);
}

fn gpu_section(ui: &mut egui::Ui, gpu: &GpuStats, demo: bool) {
    rail_section(ui, "GPU", demo, false);
    if gpu.is_empty() {
        ui.label(
            RichText::new("no GPU data")
                .color(T.muted)
                .size(theme::FONT_SECTION),
        );
        return;
    }
    ui.horizontal(|ui| {
        ui.label(theme::section_label("vram"));
        ui.allocate_ui_with_layout(
            Vec2::new(ui.available_width(), 18.0),
            Layout::right_to_left(Align::Center),
            |ui| {
                ui.label(theme::mono(gpu.vram_label()));
            },
        );
    });
    ui.add_space(theme::S1);
    let color = match gpu.vram_frac() {
        Some(f) if f >= 0.92 => T.err,
        Some(f) if f >= 0.80 => T.warn,
        Some(_) => T.ok,
        None => T.muted,
    };
    theme::meter(ui, gpu.vram_frac(), color, 6.0);
    ui.add_space(theme::S2);
    ui.horizontal(|ui| {
        let _ = theme::pill(ui, gpu.temp_label(), T.muted, T.inset, Some(T.border));
        let _ = theme::pill(ui, gpu.power_label(), T.muted, T.inset, Some(T.border));
    });
}

fn model_section(ui: &mut egui::Ui, state: &PanelState, model_name: &str, demo: bool) {
    rail_section(ui, "Model", demo, false);
    // Prefer the running/loading config for ctx; fall back to the selection.
    let config_id = match &state.phase {
        Phase::Loading { config_id, .. } | Phase::Ready { config_id, .. } => Some(*config_id),
        _ => state.selected_config,
    };
    let ctx = config_id
        .and_then(|id| state.configs.iter().find(|c| c.id == id))
        .and_then(|c| c.ctx);
    let loaded = state.running_name().unwrap_or_else(|| "—".to_string());
    let port = state
        .live
        .engine_port
        .map(|p| format!(":{p}"))
        .unwrap_or_else(|| "—".to_string());
    let engine_name = state
        .live
        .engine_name
        .clone()
        .unwrap_or_else(|| "—".to_string());
    kv_row(ui, "model", model_name);
    kv_row(ui, "engine", &engine_name);
    kv_row(
        ui,
        "ctx",
        &ctx.map(|c| c.to_string())
            .unwrap_or_else(|| "—".to_string()),
    );
    kv_row(ui, "port", &port);
    kv_row(ui, "loaded", &loaded);
}

fn recent_runs(ui: &mut egui::Ui, state: &PanelState) {
    theme::section_header(ui, "Recent runs");
    if state.recent.is_empty() {
        ui.label(
            RichText::new("no runs yet")
                .color(T.muted)
                .size(theme::FONT_SECTION),
        );
        return;
    }
    for r in state.recent.iter().take(4) {
        let (rect, _) = ui.allocate_exact_size(
            Vec2::new(ui.available_width().max(80.0), 24.0),
            Sense::hover(),
        );
        let p = ui.painter();
        p.text(
            Pos2::new(rect.left(), rect.center().y),
            egui::Align2::LEFT_CENTER,
            fmt_hm(r.started_at),
            FontId::monospace(theme::FONT_LOG),
            T.muted,
        );
        p.text(
            Pos2::new(rect.left() + 48.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            &r.kind,
            FontId::proportional(theme::FONT_SECTION),
            T.muted,
        );
        p.text(
            Pos2::new(rect.right(), rect.center().y),
            egui::Align2::RIGHT_CENTER,
            &r.status,
            FontId::proportional(theme::FONT_SECTION),
            run_status_color(&r.status),
        );
    }
}

/// Label left (11px faint), value right (mono 12).
fn kv_row(ui: &mut egui::Ui, label: &str, value: &str) {
    let (rect, _) = ui.allocate_exact_size(
        Vec2::new(ui.available_width().max(80.0), 22.0),
        Sense::hover(),
    );
    let p = ui.painter();
    p.text(
        Pos2::new(rect.left(), rect.center().y),
        egui::Align2::LEFT_CENTER,
        label,
        FontId::proportional(theme::FONT_LABEL),
        T.muted,
    );
    p.text(
        Pos2::new(rect.right(), rect.center().y),
        egui::Align2::RIGHT_CENTER,
        fit(value, 22),
        FontId::monospace(theme::FONT_MONO),
        T.text,
    );
}

fn phase_line(state: &PanelState, ui: &mut egui::Ui) {
    match &state.phase {
        Phase::Idle => {
            ui.label(
                RichText::new("Idle")
                    .color(T.muted)
                    .size(theme::FONT_SECTION),
            );
        }
        Phase::Loading { name, since, .. } => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new(format!("Loading {}", fit(name, 18)))
                        .color(T.text)
                        .strong()
                        .size(theme::FONT_SECTION),
                );
                ui.allocate_ui_with_layout(
                    Vec2::new(ui.available_width(), 20.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.label(
                            RichText::new(fmt_elapsed(since.elapsed()))
                                .color(T.muted)
                                .size(theme::FONT_SECTION),
                        );
                    },
                );
            });
        }
        Phase::Unloading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new("Unloading…")
                        .color(T.text)
                        .strong()
                        .size(theme::FONT_SECTION),
                );
            });
        }
        Phase::Ready { name, .. } => {
            ui.horizontal(|ui| {
                let (rect, _) = ui.allocate_exact_size(Vec2::splat(10.0), Sense::hover());
                theme::dot(ui.painter(), rect.center(), 3.5, T.ok);
                ui.label(
                    RichText::new("Ready")
                        .color(T.ok)
                        .strong()
                        .size(theme::FONT_SECTION),
                );
                ui.label(
                    RichText::new(fit(name, 20))
                        .color(T.muted)
                        .size(theme::FONT_SECTION),
                );
            });
        }
        Phase::Error { message } => {
            let (headline, tail) = split_log(message);
            ui.add(
                egui::Label::new(
                    RichText::new(headline)
                        .color(T.err)
                        .strong()
                        .size(theme::FONT_SECTION),
                )
                .wrap(),
            );
            if let Some(tail) = tail {
                ui.add_space(theme::S1);
                theme::inset_block(ui, |ui| {
                    egui::ScrollArea::vertical()
                        .id_salt("error_log")
                        .max_height(100.0)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(tail)
                                    .monospace()
                                    .size(theme::FONT_LOG)
                                    .color(T.muted),
                            );
                        });
                });
            }
        }
    }
}

fn unload_modal(state: &mut PanelState, ui: &mut egui::Ui) -> Option<Intent> {
    let name = state
        .running_name()
        .unwrap_or_else(|| "the model".to_string());
    let ctx = ui.ctx().clone();
    let mut do_unload = false;
    let mut cancel = false;
    let resp = egui::Modal::new(egui::Id::unique("unload_confirm")).show(&ctx, |ui| {
        ui.set_width(360.0);
        ui.label(theme::heading(format!("Unload {name}?")));
        ui.add_space(theme::S2);
        ui.label(theme::body_muted("This frees VRAM."));
        ui.add_space(theme::S6);
        ui.horizontal(|ui| {
            if theme::primary_button(ui, "Unload", true, 120.0).clicked() {
                do_unload = true;
            }
            if theme::ghost_button(ui, "Cancel", true).clicked() {
                cancel = true;
            }
        });
    });
    if resp.backdrop_response.clicked() {
        cancel = true;
    }
    if do_unload {
        if state.confirm_unload() {
            return Some(Intent::Unload);
        }
    } else if cancel {
        state.cancel_unload();
    }
    None
}

/// Split a `ControlError` message at its "last log lines:" marker, if present.
fn split_log(message: &str) -> (&str, Option<&str>) {
    const MARKER: &str = "last log lines:\n";
    match message.find(MARKER) {
        Some(pos) => (
            message[..pos].trim_end(),
            Some(&message[pos + MARKER.len()..]),
        ),
        None => (message, None),
    }
}

fn run_status_color(status: &str) -> Color32 {
    let s = status.to_ascii_lowercase();
    if s.contains("ready") || s.contains("ok") || s.contains("success") {
        T.ok
    } else if s.contains("fail") || s.contains("error") || s.contains("crash") {
        T.err
    } else if s.contains("stop") || s.contains("down") {
        T.muted
    } else {
        T.warn
    }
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

fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}h{:02}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m{:02}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

fn fmt_hm(unix: i64) -> String {
    let secs = unix.rem_euclid(86400);
    format!("{:02}:{:02}", secs / 3600, (secs % 3600) / 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::state::RecentRun;

    fn measure_rail(available_h: f32) -> f32 {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut state = PanelState::new();
        state.apply_options(
            vec![EngineOption {
                id: 10,
                name: "ie-serve".into(),
                missing: false,
            }],
            vec![ConfigOption {
                id: 1,
                name: "inkling-200k".into(),
                engine_id: 10,
                ctx: Some(204_800),
            }],
        );
        state.select_config(Some(1));
        state.live.engine = ServiceState::Up;
        state.live.engine_pid = Some(1234);
        state.live.engine_port = Some(18090);
        state.recent = (0..4)
            .map(|i| RecentRun {
                config_id: 1,
                kind: "engine".into(),
                status: "ready".into(),
                started_at: 1_700_000_000 + i,
            })
            .collect();
        let gpu = GpuStats {
            card: Some("card1".into()),
            vram_used: Some(10 * 1024 * 1024 * 1024),
            vram_total: Some(16 * 1024 * 1024 * 1024),
            temp_c: Some(62.0),
            power_w: Some(181.0),
        };
        let mut height = 0.0;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(224.0, available_h),
            )),
            ..Default::default()
        };
        let out = ctx.run_ui(input, |ui| {
            ui.set_width(224.0);
            let top = ui.min_rect().top();
            let _ = rail_contents(&mut state, true, &None, &gpu, "inkling2-mini", false, ui);
            height = ui.min_rect().bottom() - top;
        });
        out.drop_without_applying_deltas();
        height
    }

    #[test]
    fn rail_content_height_does_not_track_the_window_height() {
        // Regression: a vertical `with_layout(right_to_left, Align::Center)`
        // after Unload consumed the remaining height and pushed every section
        // below the fold. The intrinsic rail height must be stable (and small)
        // regardless of how tall the rail is.
        let tall = measure_rail(900.0);
        let taller = measure_rail(1400.0);
        assert!(
            tall < 930.0,
            "rail content was {tall}px tall in a 900px rail (with_layout trap?)"
        );
        assert!(
            (taller - tall).abs() < 40.0,
            "rail content height tracked the window: {tall}px at 900, {taller}px at 1400"
        );
    }

    #[test]
    fn split_log_separates_tail() {
        let (head, tail) = split_log("engine exited (code 1); last log lines:\nline1\nline2");
        assert_eq!(head, "engine exited (code 1);");
        assert_eq!(tail, Some("line1\nline2"));
    }

    #[test]
    fn split_log_without_marker() {
        let (head, tail) = split_log("port 8090 is already in use");
        assert_eq!(head, "port 8090 is already in use");
        assert_eq!(tail, None);
    }

    #[test]
    fn fmt_elapsed_shapes() {
        assert_eq!(fmt_elapsed(Duration::from_secs(0)), "0s");
        assert_eq!(fmt_elapsed(Duration::from_secs(12)), "12s");
        assert_eq!(fmt_elapsed(Duration::from_secs(83)), "1m23s");
        assert_eq!(fmt_elapsed(Duration::from_secs(3_723)), "1h02m");
    }

    #[test]
    fn fmt_hm_utc() {
        assert_eq!(fmt_hm(0), "00:00");
        assert_eq!(fmt_hm(3_723), "01:02");
    }

    #[test]
    fn fit_is_char_safe() {
        assert_eq!(fit("short", 8), "short");
        assert_eq!(fit("0123456789", 6), "01234…");
        assert_eq!(fit("héllo", 3), "hé…");
    }
}
