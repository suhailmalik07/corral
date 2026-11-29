//! Binary entry point: parse CLI args, run the eframe app.

use std::time::Duration;

use ui::{AppConfig, CorralApp};

mod control;
mod ui;

const DEFAULT_URL: &str = "http://127.0.0.1:8090";

fn main() -> eframe::Result {
    let cfg = parse_args();
    let title = "corral — local LLM";
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size([1100.0, 780.0])
            .with_min_inner_size([1100.0, 780.0]),
        ..Default::default()
    };
    eframe::run_native(
        title,
        options,
        Box::new(move |cc| Ok(Box::new(CorralApp::new(cc, cfg)))),
    )
}

fn parse_args() -> AppConfig {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut demo = false;
    let mut url = std::env::var("IE_DASHBOARD_URL").unwrap_or_else(|_| DEFAULT_URL.to_string());
    let mut interval = Duration::from_millis(500);

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--demo" | "-d" => {
                demo = true;
                i += 1;
            }
            "--url" | "-u" if i + 1 < args.len() => {
                url = args[i + 1].clone();
                i += 2;
            }
            "--interval" | "-i" if i + 1 < args.len() => {
                interval = Duration::from_millis(args[i + 1].parse().unwrap_or(500));
                i += 2;
            }
            _ => i += 1,
        }
    }

    AppConfig {
        base_url: url,
        demo,
        interval,
    }
}
