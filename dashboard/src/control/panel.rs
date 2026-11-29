//! egui rendering for the control panel (the reserved footer area).
//!
//! Pure view: it mutates [`PanelState`] and returns an optional [`Intent`]; the
//! caller (ui.rs) maps intents to control-thread commands and metrics-poll
//! pause/resume. No process spawning and no `unload` ever runs here.

use std::time::Duration;

use eframe::egui::{self, Color32, RichText};

use super::state::{ConfigOption, EngineOption, PanelState, Phase, ServiceState};

const GREEN: Color32 = Color32::from_rgb(0x4c, 0xaf, 0x50);
const AMBER: Color32 = Color32::from_rgb(0xff, 0xb7, 0x4d);
const RED: Color32 = Color32::from_rgb(0xe5, 0x73, 0x73);

/// What the caller should do after this frame's interaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Intent {
    Load(i64),
    Unload,
    RefreshOptions,
}

/// Render the panel. Returns the [`Intent`] to execute, if any.
pub fn show(
    state: &mut PanelState,
    control_available: bool,
    notice: &Option<String>,
    ui: &mut egui::Ui,
) -> Option<Intent> {
    let mut intent = None;

    // Row 1: pickers + buttons.
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("engine").weak());
        engine_picker(state, ui);
        ui.label(RichText::new("config").weak());
        config_picker(state, ui);
        ui.separator();

        if ui
            .add_enabled(
                control_available && state.load_enabled(),
                egui::Button::new("Load"),
            )
            .clicked()
        {
            if let Some((id, _name)) = state.begin_load() {
                intent = Some(Intent::Load(id));
            }
        }
        if ui
            .add_enabled(
                control_available && state.unload_enabled(),
                egui::Button::new("Unload"),
            )
            .clicked()
            && state.request_unload() == super::state::UnloadAction::Unload
        {
            intent = Some(Intent::Unload);
        }
        if ui
            .add_enabled(control_available, egui::Button::new("Refresh"))
            .clicked()
        {
            intent = Some(Intent::RefreshOptions);
        }
    });

    // Row 2: live state.
    ui.horizontal_wrapped(|ui| {
        service_label(
            ui,
            "engine",
            &state.live.engine,
            state.live.engine_pid,
            state.live.engine_port,
        );
        service_label(
            ui,
            "sidecar",
            &state.live.sidecar,
            state.live.sidecar_pid,
            state.live.sidecar_port,
        );
        service_label(
            ui,
            "proxy",
            &state.live.proxy,
            state.live.proxy_pid,
            state.live.proxy_port,
        );
    });

    // Row 3: phase / progress / error / notice.
    phase_line(state, ui);
    if let Some(n) = notice {
        ui.label(RichText::new(n).color(RED).small());
    } else if !control_available {
        ui.label(RichText::new("engine controls unavailable").weak().small());
    }

    // Row 4: recent runs.
    recent_strip(state, ui);

    // Confirmation modal.
    if state.confirm_unload {
        if let Some(i) = unload_modal(state, ui) {
            intent = Some(i);
        }
    }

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
        .selected_text(text)
        .width(200.0)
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
        .selected_text(text)
        .width(320.0)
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
    format!("{} — engine #{}, {}", c.name, c.engine_id, ctx)
}

fn service_label(
    ui: &mut egui::Ui,
    name: &str,
    st: &ServiceState,
    pid: Option<u32>,
    port: Option<u16>,
) {
    let color = service_color(*st);
    ui.horizontal(|ui| {
        ui.colored_label(color, name);
        ui.colored_label(color, st.label());
        if let Some(pid) = pid {
            ui.label(RichText::new(format!("pid {pid}")).monospace().small());
        }
        if let Some(port) = port {
            ui.label(RichText::new(format!(":{port}")).monospace().small());
        }
        ui.separator();
    });
}

fn service_color(st: ServiceState) -> Color32 {
    match st {
        ServiceState::Up => GREEN,
        ServiceState::External => AMBER,
        ServiceState::Down => Color32::from_gray(0x88),
    }
}

fn phase_line(state: &PanelState, ui: &mut egui::Ui) {
    match &state.phase {
        Phase::Idle => {
            ui.label(RichText::new("idle").weak().small());
        }
        Phase::Loading { name, since, .. } => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new(format!("loading — starting {name}…")).strong());
                ui.label(RichText::new(format!("{} elapsed", fmt_elapsed(since.elapsed()))).weak());
            });
        }
        Phase::Unloading => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("unloading…").strong());
            });
        }
        Phase::Ready { name, .. } => {
            ui.horizontal(|ui| {
                ui.colored_label(GREEN, "ready");
                ui.label(RichText::new(name).strong());
            });
        }
        Phase::Error { message } => {
            let (headline, tail) = split_log(message);
            ui.label(RichText::new(headline).color(RED).strong());
            if let Some(tail) = tail {
                egui::ScrollArea::vertical()
                    .id_salt("error_log")
                    .max_height(120.0)
                    .show(ui, |ui| {
                        ui.label(RichText::new(tail).monospace().small());
                    });
            }
        }
    }
}

fn recent_strip(state: &PanelState, ui: &mut egui::Ui) {
    if state.recent.is_empty() {
        return;
    }
    ui.add_space(2.0);
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new("recent:").small().weak());
        for r in &state.recent {
            ui.label(
                RichText::new(format!(
                    "cfg#{} {} {} {}",
                    r.config_id,
                    r.kind,
                    r.status,
                    fmt_hms(r.started_at)
                ))
                .small()
                .monospace(),
            );
            ui.separator();
        }
    });
}

fn unload_modal(state: &mut PanelState, ui: &mut egui::Ui) -> Option<Intent> {
    let name = state
        .running_name()
        .unwrap_or_else(|| "the model".to_string());
    let ctx = ui.ctx().clone();
    let mut do_unload = false;
    let mut cancel = false;
    let resp = egui::Modal::new(egui::Id::unique("unload_confirm")).show(&ctx, |ui| {
        ui.heading(format!("Unload {name}?"));
        ui.label("This frees VRAM.");
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Yes").clicked() {
                do_unload = true;
            }
            if ui.button("Cancel").clicked() {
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

fn fmt_hms(unix: i64) -> String {
    let secs = unix.rem_euclid(86400);
    format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn fmt_hms_utc() {
        assert_eq!(fmt_hms(0), "00:00:00");
        assert_eq!(fmt_hms(3_723), "01:02:03");
    }
}
