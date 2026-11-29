//! Binary entry point: parse CLI args, run the eframe app.

use std::time::Duration;

use theme::ThemeChoice;
use ui::{AppConfig, CorralApp};

mod control;
mod detect;
mod gpu;
mod prefs;
mod requests_view;
mod theme;
mod ui;

const DEFAULT_URL: &str = "http://127.0.0.1:8090";

fn main() -> eframe::Result {
    let cfg = parse_args();
    let title = "corral — local LLM";
    // `--maximized` / IE_DASHBOARD_MAXIMIZED=1: fill the output. Handy on a
    // 1920×1080 desktop (and for screenshots, where a partly off-screen window
    // is uncapturable).
    let maximized = std::env::args().any(|a| a == "--maximized")
        || std::env::var("IE_DASHBOARD_MAXIMIZED")
            .map(|v| v == "1")
            .unwrap_or(false);
    let mut viewport = eframe::egui::ViewportBuilder::default()
        .with_title(title)
        .with_inner_size([1240.0, 820.0])
        .with_min_inner_size([1100.0, 780.0]);
    if maximized {
        viewport = viewport.with_maximized(true);
    }
    let options = eframe::NativeOptions {
        viewport,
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
    let env_url = std::env::var("IE_DASHBOARD_URL").ok();
    let env_theme = std::env::var("IE_DASHBOARD_THEME")
        .ok()
        .and_then(|v| ThemeChoice::parse(&v));
    let env_tab = std::env::var("IE_DASHBOARD_TAB").ok();
    parse_args_from(&args, env_url, env_theme, env_tab, prefs::load())
}

/// Pure CLI/env resolution (tested): CLI flags beat env, env beats the
/// remembered preference, and system/overview are the defaults.
fn parse_args_from(
    args: &[String],
    env_url: Option<String>,
    env_theme: Option<ThemeChoice>,
    env_tab: Option<String>,
    saved_theme: Option<ThemeChoice>,
) -> AppConfig {
    let mut demo = false;
    let mut url = env_url.unwrap_or_else(|| DEFAULT_URL.to_string());
    let mut interval = Duration::from_millis(500);
    let mut theme = env_theme.or(saved_theme).unwrap_or(ThemeChoice::System);
    let mut tab = env_tab.unwrap_or_else(|| "overview".to_string());

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if let Some(value) = arg.strip_prefix("--theme=") {
            if let Some(kind) = ThemeChoice::parse(value) {
                theme = kind;
            }
            i += 1;
        } else if let Some(value) = arg.strip_prefix("--tab=") {
            tab = value.to_string();
            i += 1;
        } else {
            match arg {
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
                "--theme" if i + 1 < args.len() => {
                    if let Some(kind) = ThemeChoice::parse(&args[i + 1]) {
                        theme = kind;
                    }
                    i += 2;
                }
                "--tab" | "-t" if i + 1 < args.len() => {
                    tab = args[i + 1].clone();
                    i += 2;
                }
                _ => i += 1,
            }
        }
    }

    AppConfig {
        base_url: url,
        demo,
        interval,
        initial_tab: tab,
        theme,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn cli_overrides_env_and_saved_theme() {
        let cfg = parse_args_from(
            &args(&["--theme", "dark", "--tab", "logs", "--url", "http://x:1"]),
            Some("http://env:2".into()),
            Some(ThemeChoice::Light),
            Some("requests".into()),
            Some(ThemeChoice::Light),
        );
        assert_eq!(cfg.theme, ThemeChoice::Dark);
        assert_eq!(cfg.initial_tab, "logs");
        assert_eq!(cfg.base_url, "http://x:1");
    }

    #[test]
    fn cli_equals_form_overrides_env_and_saved() {
        let cfg = parse_args_from(
            &args(&["--theme=dark", "--tab=requests"]),
            None,
            Some(ThemeChoice::Light),
            None,
            Some(ThemeChoice::System),
        );
        assert_eq!(cfg.theme, ThemeChoice::Dark);
        assert_eq!(cfg.initial_tab, "requests");
    }

    #[test]
    fn env_theme_beats_the_saved_choice() {
        let cfg = parse_args_from(
            &[],
            None,
            Some(ThemeChoice::Light),
            None,
            Some(ThemeChoice::System),
        );
        assert_eq!(cfg.theme, ThemeChoice::Light);
    }

    #[test]
    fn env_tab_is_used_and_cli_overrides_it() {
        let env = parse_args_from(&[], None, None, Some("logs".into()), None);
        assert_eq!(env.initial_tab, "logs");
        let cli = parse_args_from(
            &args(&["--tab", "overview"]),
            None,
            None,
            Some("logs".into()),
            None,
        );
        assert_eq!(cli.initial_tab, "overview");
    }

    #[test]
    fn theme_flag_accepts_system() {
        let cfg = parse_args_from(
            &args(&["--theme", "system"]),
            None,
            Some(ThemeChoice::Dark),
            None,
            Some(ThemeChoice::Dark),
        );
        assert_eq!(cfg.theme, ThemeChoice::System);
    }

    #[test]
    fn defaults_are_system_and_overview() {
        let cfg = parse_args_from(&[], None, None, None, None);
        assert_eq!(cfg.theme, ThemeChoice::System);
        assert_eq!(cfg.initial_tab, "overview");
        assert!(!cfg.demo);
        assert_eq!(cfg.interval, Duration::from_millis(500));
    }

    #[test]
    fn invalid_theme_flag_keeps_env_theme() {
        let cfg = parse_args_from(
            &args(&["--theme", "sepia"]),
            None,
            None,
            None,
            Some(ThemeChoice::Dark),
        );
        assert_eq!(cfg.theme, ThemeChoice::Dark);
    }
}
