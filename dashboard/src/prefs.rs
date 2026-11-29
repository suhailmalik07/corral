//! Tiny persisted theme preference (`$XDG_CONFIG_HOME/corral-dashboard/theme`).
//!
//! Deliberately dependency-free and silent on failure: a missing/unreadable file
//! means "use the default", and a failed write never interrupts the UI.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::theme::ThemeChoice;

const APP_DIR: &str = "corral-dashboard";
const FILE: &str = "theme";

/// Read the remembered theme, if any.
pub fn load() -> Option<ThemeChoice> {
    let dir = config_dir()?;
    read_from(&dir)
}

/// Persist the theme. Returns `true` only if the write succeeded.
pub fn save(choice: ThemeChoice) -> bool {
    config_dir()
        .map(|dir| write_to(&dir, choice).is_ok())
        .unwrap_or(false)
}

/// `$XDG_CONFIG_HOME/corral-dashboard` or `$HOME/.config/corral-dashboard`.
pub fn config_dir() -> Option<PathBuf> {
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    let home = std::env::var_os("HOME");
    config_dir_from(xdg.as_deref(), home.as_deref())
}

fn config_dir_from(xdg: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    let base = match xdg {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => PathBuf::from(home?).join(".config"),
    };
    Some(base.join(APP_DIR))
}

fn read_from(dir: &Path) -> Option<ThemeChoice> {
    let text = std::fs::read_to_string(dir.join(FILE)).ok()?;
    ThemeChoice::parse(&text)
}

fn write_to(dir: &Path, choice: ThemeChoice) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join(FILE), choice.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("corral-prefs-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp config dir");
        dir
    }

    #[test]
    fn theme_round_trips() {
        let dir = temp_dir("roundtrip");
        assert_eq!(read_from(&dir), None);
        write_to(&dir, ThemeChoice::Dark).expect("write dark");
        assert_eq!(read_from(&dir), Some(ThemeChoice::Dark));
        write_to(&dir, ThemeChoice::Light).expect("write light");
        assert_eq!(read_from(&dir), Some(ThemeChoice::Light));
        write_to(&dir, ThemeChoice::System).expect("write system");
        assert_eq!(read_from(&dir), Some(ThemeChoice::System));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn unknown_contents_are_ignored() {
        let dir = temp_dir("unknown");
        std::fs::write(dir.join(FILE), "sepia\n").expect("write junk");
        assert_eq!(read_from(&dir), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_dir_prefers_xdg_then_home() {
        let xdg = config_dir_from(Some(OsStr::new("/tmp/xdg")), Some(OsStr::new("/home/u")))
            .expect("xdg path");
        assert_eq!(xdg, PathBuf::from("/tmp/xdg").join(APP_DIR));
        let home = config_dir_from(None, Some(OsStr::new("/home/u"))).expect("home path");
        assert_eq!(home, PathBuf::from("/home/u").join(".config").join(APP_DIR));
        let empty = config_dir_from(Some(OsStr::new("")), Some(OsStr::new("/home/u")))
            .expect("empty xdg falls back");
        assert_eq!(empty, PathBuf::from("/home/u/.config").join(APP_DIR));
        assert_eq!(config_dir_from(None, None), None);
    }
}
