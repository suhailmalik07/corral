//! OS appearance detection for `ThemeChoice::System` (Linux, no new crates).
//!
//! Resolution order: XDG portal → GNOME color-scheme → GTK theme name → light.
//! Command execution happens on a dedicated background thread; the parsers and
//! precedence rule are pure and unit-tested.

use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

/// The detected appearance, if any command produced an answer.
pub fn detect_once() -> Option<bool> {
    let mut ran = false;

    if let Some(out) = run(
        "dbus-send",
        &[
            "--session",
            "--print-reply=literal",
            "--dest=org.freedesktop.portal.Desktop",
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings.Read",
            "string:org.freedesktop.appearance",
            "string:color-scheme",
        ],
    ) {
        ran = true;
        if let Some(dark) = parse_portal(&out) {
            return Some(dark);
        }
    }

    if let Some(out) = run(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "color-scheme"],
    ) {
        ran = true;
        if let Some(dark) = parse_color_scheme(&out) {
            return Some(dark);
        }
    }

    if let Some(out) = run(
        "gsettings",
        &["get", "org.gnome.desktop.interface", "gtk-theme"],
    ) {
        ran = true;
        if let Some(dark) = parse_gtk_theme(&out) {
            return Some(dark);
        }
    }

    // Commands ran but none expressed a preference → light. If none ran at all,
    // return None so the caller can keep its last known value.
    if ran {
        Some(false)
    } else {
        None
    }
}

/// Portal `Read` literal output: `1` dark, `2` light, `0` no preference.
///
/// Accepts bare integers and variant-wrapped output such as
/// `variant       int32 1`.
pub fn parse_portal(output: &str) -> Option<bool> {
    let mut last = None;
    for token in output.split(|c: char| !c.is_ascii_alphanumeric() && c != '-') {
        if let Ok(value) = token.parse::<i32>() {
            last = Some(value);
        }
    }
    match last {
        Some(1) => Some(true),
        Some(2) => Some(false),
        _ => None,
    }
}

/// `gsettings get ... color-scheme`: `'prefer-dark'` / `'default'`.
pub fn parse_color_scheme(output: &str) -> Option<bool> {
    let value = unquote(output).to_ascii_lowercase();
    match value.as_str() {
        "prefer-dark" => Some(true),
        "default" | "prefer-light" => Some(false),
        _ => None,
    }
}

/// `gsettings get ... gtk-theme`: any name containing "dark" is dark.
pub fn parse_gtk_theme(output: &str) -> Option<bool> {
    let value = unquote(output);
    if value.is_empty() {
        None
    } else {
        Some(value.to_ascii_lowercase().contains("dark"))
    }
}

fn unquote(text: &str) -> String {
    text.trim()
        .trim_matches('\'')
        .trim_matches('"')
        .trim()
        .to_string()
}

/// First answer wins: portal > color-scheme > gtk-theme > light.
#[allow(dead_code)] // pure precedence helper, exercised by the parser tests
pub fn choose(portal: Option<bool>, scheme: Option<bool>, gtk: Option<bool>) -> bool {
    portal.or(scheme).or(gtk).unwrap_or(false)
}

fn run(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new(program).args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Spawn the detector thread. The UI sends `()` at most once per 5 s; the
/// thread replies with `Some(dark)` or `None` (no answer, keep the last value).
pub fn spawn() -> (Option<Sender<()>>, Receiver<Option<bool>>) {
    let (request_tx, request_rx) = mpsc::channel::<()>();
    let (result_tx, result_rx) = mpsc::channel::<Option<bool>>();
    let spawned = std::thread::Builder::new()
        .name("corral-theme-detect".to_string())
        .spawn(move || {
            while request_rx.recv().is_ok() {
                if result_tx.send(detect_once()).is_err() {
                    break;
                }
            }
        });
    match spawned {
        Ok(_) => (Some(request_tx), result_rx),
        // No detector thread: the UI keeps the light fallback.
        Err(_) => (None, result_rx),
    }
}

/// Resolve at most once per interval. Used by the caching test and available to
/// any caller that wants a blocking resolver off the render path.
#[allow(dead_code)]
pub struct Resolver<F> {
    detect: F,
    interval: Duration,
    last_check: Option<Instant>,
    dark: bool,
}

#[allow(dead_code)]
impl<F: FnMut() -> Option<bool>> Resolver<F> {
    pub fn new(interval: Duration, detect: F) -> Self {
        Resolver {
            detect,
            interval,
            last_check: None,
            dark: false,
        }
    }

    pub fn resolve(&mut self, now: Instant) -> bool {
        let due = self
            .last_check
            .map(|last| now.saturating_duration_since(last) >= self.interval)
            .unwrap_or(true);
        if due {
            if let Some(dark) = (self.detect)() {
                self.dark = dark;
            }
            self.last_check = Some(now);
        }
        self.dark
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn portal_parses_bare_and_variant_values() {
        assert_eq!(parse_portal("1\n"), Some(true));
        assert_eq!(parse_portal("2\n"), Some(false));
        assert_eq!(parse_portal("0\n"), None);
        assert_eq!(parse_portal("variant       int32 1\n"), Some(true));
        assert_eq!(parse_portal("variant uint32 2"), Some(false));
        assert_eq!(
            parse_portal("   variant       variant          uint32 1\n"),
            Some(true)
        );
        assert_eq!(parse_portal("garbage"), None);
        assert_eq!(parse_portal(""), None);
    }

    #[test]
    fn color_scheme_parses_quoted_and_bare() {
        assert_eq!(parse_color_scheme("'prefer-dark'\n"), Some(true));
        assert_eq!(parse_color_scheme("prefer-dark"), Some(true));
        assert_eq!(parse_color_scheme("'default'\n"), Some(false));
        assert_eq!(parse_color_scheme("'prefer-light'\n"), Some(false));
        assert_eq!(parse_color_scheme("'weird'"), None);
        assert_eq!(parse_color_scheme(""), None);
    }

    #[test]
    fn gtk_theme_detects_dark_in_the_name() {
        assert_eq!(parse_gtk_theme("'Adwaita-dark'\n"), Some(true));
        assert_eq!(parse_gtk_theme("Adwaita-Dark"), Some(true));
        assert_eq!(parse_gtk_theme("'Adwaita'\n"), Some(false));
        assert_eq!(parse_gtk_theme(""), None);
        assert_eq!(parse_gtk_theme("garbage"), Some(false));
    }

    #[test]
    fn precedence_is_portal_then_scheme_then_gtk_then_light() {
        assert!(choose(Some(true), Some(false), Some(false)));
        assert!(!choose(Some(false), Some(true), Some(true)));
        // Portal 0 / missing falls through.
        assert!(choose(
            parse_portal("0"),
            parse_color_scheme("'prefer-dark'"),
            parse_gtk_theme("'Adwaita'")
        ));
        assert!(choose(None, Some(true), Some(false)));
        assert!(!choose(None, Some(false), Some(true)));
        assert!(!choose(None, None, None));
    }

    #[test]
    fn resolution_is_cached_for_the_interval() {
        let calls = Cell::new(0);
        let mut resolver = Resolver::new(Duration::from_secs(5), || {
            calls.set(calls.get() + 1);
            Some(calls.get() % 2 == 0)
        });
        let t0 = Instant::now();
        assert!(!resolver.resolve(t0));
        assert_eq!(calls.get(), 1);
        // Inside the interval: no new detection call.
        assert!(!resolver.resolve(t0 + Duration::from_secs(2)));
        assert_eq!(calls.get(), 1);
        // After 5 s: detect again.
        assert!(resolver.resolve(t0 + Duration::from_secs(6)));
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn failed_detection_keeps_the_last_value() {
        let mut flip = false;
        let mut resolver = Resolver::new(Duration::from_secs(5), || {
            flip = !flip;
            if flip {
                Some(true)
            } else {
                None
            }
        });
        let t0 = Instant::now();
        assert!(resolver.resolve(t0));
        assert!(resolver.resolve(t0 + Duration::from_secs(6)));
    }
}
