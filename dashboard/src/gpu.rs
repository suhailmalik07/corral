//! Tolerant sysfs reader for the discrete GPU (VRAM, temperature, board power).
//!
//! On this box the dGPU is `card1`, but we never assume that: every `cardN`
//! directory under `/sys/class/drm` is scanned and the one with the largest
//! `mem_info_vram_total` wins. `IE_DASHBOARD_GPU_CARD` (for example `card1` or
//! `1`) overrides the scan.
//!
//! Every read is optional: missing files, unreadable values and absent hwmon
//! nodes all degrade to `None`, never a panic.

use std::path::{Path, PathBuf};

/// Sysfs root used in production.
const DEFAULT_DRM_ROOT: &str = "/sys/class/drm";
/// Read at most this much of a sysfs value.
const VALUE_CAP: u64 = 64;

/// One GPU snapshot. All values are optional.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuStats {
    /// Directory name, e.g. `card1`.
    pub card: Option<String>,
    /// Bytes.
    pub vram_used: Option<u64>,
    /// Bytes.
    pub vram_total: Option<u64>,
    /// Degrees Celsius.
    pub temp_c: Option<f32>,
    /// Watts.
    pub power_w: Option<f32>,
}

impl GpuStats {
    /// Used fraction of VRAM, clamped to 0..=1.
    pub fn vram_frac(&self) -> Option<f32> {
        match (self.vram_used, self.vram_total) {
            (Some(used), Some(total)) if total > 0 => {
                Some((used as f32 / total as f32).clamp(0.0, 1.0))
            }
            _ => None,
        }
    }

    /// `10.4 / 16.0 GB`, or `—` when nothing is readable.
    pub fn vram_label(&self) -> String {
        match (self.vram_used, self.vram_total) {
            (Some(used), Some(total)) if total > 0 => {
                format!("{} / {} GB", gb_value(used), gb_value(total))
            }
            (None, Some(total)) if total > 0 => {
                format!("— / {} GB", gb_value(total))
            }
            _ => "—".to_string(),
        }
    }

    /// `62 °C` / `—`.
    pub fn temp_label(&self) -> String {
        match self.temp_c {
            Some(t) => format!("{t:.0} °C"),
            None => "—".to_string(),
        }
    }

    /// `181 W` / `—`.
    pub fn power_label(&self) -> String {
        match self.power_w {
            Some(w) => format!("{w:.0} W"),
            None => "—".to_string(),
        }
    }

    /// Whether anything at all was readable.
    pub fn is_empty(&self) -> bool {
        self.card.is_none()
            && self.vram_used.is_none()
            && self.vram_total.is_none()
            && self.temp_c.is_none()
            && self.power_w.is_none()
    }
}

/// Read using the production sysfs root and `IE_DASHBOARD_GPU_CARD`.
pub fn read_default() -> GpuStats {
    let root = std::env::var_os("IE_DASHBOARD_GPU_SYSFS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DRM_ROOT));
    let wanted = std::env::var("IE_DASHBOARD_GPU_CARD")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    read(&root, wanted.as_deref())
}

/// Pure, testable reader over a sysfs-shaped directory.
pub fn read(root: &Path, card_override: Option<&str>) -> GpuStats {
    let cards = card_dirs(root);
    if cards.is_empty() {
        return GpuStats::default();
    }

    let chosen = card_override
        .and_then(|spec| {
            cards
                .iter()
                .find(|(name, _)| card_matches(name, spec))
                .cloned()
        })
        .or_else(|| pick_largest_vram(&cards));

    let Some((name, dir)) = chosen else {
        return GpuStats::default();
    };

    let vram_used = read_u64(&dir.join("device/mem_info_vram_used"));
    let vram_total = read_u64(&dir.join("device/mem_info_vram_total"));
    let (temp_c, power_w) = read_hwmon(&dir);

    GpuStats {
        card: Some(name),
        vram_used,
        vram_total,
        temp_c,
        power_w,
    }
}

fn pick_largest_vram(cards: &[(String, PathBuf)]) -> Option<(String, PathBuf)> {
    // `max_by_key` would pick the last card on a tie; fold explicitly so the
    // lowest card index wins, deterministically.
    let mut best: Option<(u64, usize, String, PathBuf)> = None;
    for (name, dir) in cards {
        let total = read_u64(&dir.join("device/mem_info_vram_total")).unwrap_or(0);
        let idx = card_index(name).unwrap_or(usize::MAX);
        let replace = match &best {
            None => true,
            Some((best_total, best_idx, _, _)) => {
                total > *best_total || (total == *best_total && idx < *best_idx)
            }
        };
        if replace {
            best = Some((total, idx, name.clone(), dir.clone()));
        }
    }
    best.map(|(_, _, name, dir)| (name, dir))
}

fn card_dirs(root: &Path) -> Vec<(String, PathBuf)> {
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut cards: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if card_index(&name).is_some() {
                Some((name, entry.path()))
            } else {
                None
            }
        })
        .collect();
    cards.sort_by_key(|(name, _)| card_index(name).unwrap_or(usize::MAX));
    cards
}

/// `card12` → `Some(12)`; `card0-DP-1` and `renderD128` → `None`.
fn card_index(name: &str) -> Option<usize> {
    let rest = name.strip_prefix("card")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse().ok()
}

fn card_matches(name: &str, spec: &str) -> bool {
    let spec = spec.trim();
    if spec == name {
        return true;
    }
    match (card_index(name), spec.parse::<usize>()) {
        (Some(idx), Ok(want)) => idx == want,
        _ => false,
    }
}

fn read_hwmon(card: &Path) -> (Option<f32>, Option<f32>) {
    let hwmon_root = card.join("device/hwmon");
    let Ok(entries) = std::fs::read_dir(&hwmon_root) else {
        return (None, None);
    };
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("hwmon"))
        })
        .collect();
    dirs.sort();

    let mut temp = None;
    let mut power = None;
    for dir in dirs {
        if temp.is_none() {
            temp = read_f64(&dir.join("temp1_input")).map(|v| (v / 1000.0) as f32);
        }
        if power.is_none() {
            power = read_f64(&dir.join("power1_average"))
                .or_else(|| read_f64(&dir.join("power1_input")))
                .map(|v| (v / 1_000_000.0) as f32);
        }
        if temp.is_some() && power.is_some() {
            break;
        }
    }
    (temp, power)
}

fn read_text(path: &Path) -> Option<String> {
    use std::io::Read;
    let file = std::fs::File::open(path).ok()?;
    let mut buf = String::new();
    file.take(VALUE_CAP).read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn read_u64(path: &Path) -> Option<u64> {
    read_text(path)?.trim().parse().ok()
}

fn read_f64(path: &Path) -> Option<f64> {
    read_text(path)?.trim().parse().ok()
}

/// One decimal place, GiB. `16.0` for a 16 GiB card.
fn gb_value(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    struct TempRoot(PathBuf);

    impl TempRoot {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir()
                .join(format!("corral-gpu-{tag}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp sysfs root");
            TempRoot(path)
        }

        fn write(&self, rel: &str, value: &str) {
            let path = self.0.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("create parent");
            }
            fs::write(path, value).expect("write sysfs value");
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn picks_the_card_with_the_largest_vram() {
        let root = TempRoot::new("largest");
        root.write("card0/device/mem_info_vram_total", &(8 * GIB).to_string());
        root.write("card0/device/mem_info_vram_used", &(2 * GIB).to_string());
        root.write("card1/device/mem_info_vram_total", &(16 * GIB).to_string());
        root.write("card1/device/mem_info_vram_used", &(10 * GIB).to_string());
        root.write("card1/device/hwmon/hwmon2/temp1_input", "62000");
        root.write("card1/device/hwmon/hwmon2/power1_average", "181000000");

        let gpu = read(&root.0, None);
        assert_eq!(gpu.card.as_deref(), Some("card1"));
        assert_eq!(gpu.vram_total, Some(16 * GIB));
        assert_eq!(gpu.vram_used, Some(10 * GIB));
        assert_eq!(gpu.temp_label(), "62 °C");
        assert_eq!(gpu.power_label(), "181 W");
        assert!((gpu.vram_frac().unwrap() - 0.625).abs() < 1e-6);
        assert_eq!(gpu.vram_label(), "10.0 / 16.0 GB");
    }

    #[test]
    fn override_wins_even_for_a_smaller_card() {
        let root = TempRoot::new("override");
        root.write("card0/device/mem_info_vram_total", &(8 * GIB).to_string());
        root.write("card0/device/temp", "x");
        root.write("card1/device/mem_info_vram_total", &(16 * GIB).to_string());

        let gpu = read(&root.0, Some("card0"));
        assert_eq!(gpu.card.as_deref(), Some("card0"));
        assert_eq!(gpu.vram_total, Some(8 * GIB));

        let numeric = read(&root.0, Some("1"));
        assert_eq!(numeric.card.as_deref(), Some("card1"));
    }

    #[test]
    fn missing_files_degrade_to_none() {
        let root = TempRoot::new("missing");
        root.write("card2/device/mem_info_vram_total", &(16 * GIB).to_string());
        let gpu = read(&root.0, None);
        assert_eq!(gpu.card.as_deref(), Some("card2"));
        assert_eq!(gpu.vram_used, None);
        assert_eq!(gpu.temp_c, None);
        assert_eq!(gpu.power_w, None);
        assert_eq!(gpu.vram_frac(), None);
        assert_eq!(gpu.temp_label(), "—");
        assert_eq!(gpu.power_label(), "—");
    }

    #[test]
    fn empty_root_is_empty_stats() {
        let root = TempRoot::new("empty");
        let gpu = read(&root.0, None);
        assert!(gpu.is_empty());
        assert_eq!(gpu.vram_label(), "—");
    }

    #[test]
    fn ignores_connector_and_render_directories() {
        let root = TempRoot::new("names");
        root.write(
            "card0-DP-1/device/mem_info_vram_total",
            &(64 * GIB).to_string(),
        );
        root.write(
            "renderD128/device/mem_info_vram_total",
            &(64 * GIB).to_string(),
        );
        root.write("card1/device/mem_info_vram_total", &(16 * GIB).to_string());
        let gpu = read(&root.0, None);
        assert_eq!(gpu.card.as_deref(), Some("card1"));
    }

    #[test]
    fn power_input_is_the_fallback() {
        let root = TempRoot::new("power");
        root.write("card0/device/mem_info_vram_total", &(16 * GIB).to_string());
        root.write("card0/device/hwmon/hwmon0/temp1_input", "48000");
        root.write("card0/device/hwmon/hwmon0/power1_input", "99000000");
        let gpu = read(&root.0, None);
        assert_eq!(gpu.temp_label(), "48 °C");
        assert_eq!(gpu.power_label(), "99 W");
    }

    #[test]
    fn vram_frac_clamps_and_handles_zero_total() {
        let gpu = GpuStats {
            vram_used: Some(20),
            vram_total: Some(10),
            ..GpuStats::default()
        };
        assert_eq!(gpu.vram_frac(), Some(1.0));
        let zero = GpuStats {
            vram_used: Some(1),
            vram_total: Some(0),
            ..GpuStats::default()
        };
        assert_eq!(zero.vram_frac(), None);
    }

    /// Real-sysfs smoke test: skipped on machines without `/sys/class/drm`.
    #[test]
    fn real_sysfs_reads_this_machine_when_present() {
        let root = Path::new("/sys/class/drm");
        if !root.exists() {
            return;
        }
        let gpu = read(root, None);
        if gpu.card.is_none() {
            return;
        }
        assert!(!gpu.is_empty());
        if let Some(total) = gpu.vram_total {
            assert!(total > 0, "a selected card should report VRAM total");
        }
    }
}
