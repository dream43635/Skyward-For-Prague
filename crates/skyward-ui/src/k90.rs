//! K90 Max built-in plugin: a small, Prague-only hardware laboratory.
//!
//! This is deliberately not a generic AERA runtime. It is a built-in plugin
//! hosted by the recovery UI and only reads interfaces belonging to Prague
//! (K90 Max): its fuel gauge, charger and Wi-Fi thermal zones, panel/touch
//! identification and CPU frequency policies. The only state it changes is
//! the temporary recovery CPU governor; restarting returns to Android's
//! policies.

use skyward_info::Battery;
use std::fs;
use std::path::PathBuf;

pub const PLUGIN_ID: &str = "org.skyward.prague.k90lab";
pub const PLUGIN_NAME: &str = "K90 Max Hardware Lab";
pub const PLUGIN_VERSION: &str = "1.0.0";
pub const TARGET_CODENAME: &str = "prague";

/// One snapshot of the hardware interfaces available in recovery.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub battery: Option<Battery>,
    /// Magnitude of the fuel gauge current, in milliamps.
    pub current_ma: Option<u64>,
    /// Magnitude of battery-side electrical power, in watts.
    pub power_w: Option<f32>,
    pub battery_zone_c: Option<f32>,
    pub charger_zone_c: Option<f32>,
    pub wifi_zone_c: Option<f32>,
    /// Positive thermal zones not grouped above: `(driver type, °C)`.
    pub other_zones: Vec<(String, f32)>,
    pub panel_vendor: Option<String>,
    pub panel_display: Option<String>,
    pub touch_vendor: Option<String>,
    pub governors: Vec<String>,
}

impl Report {
    pub fn performance(&self) -> bool {
        !self.governors.is_empty() && self.governors.iter().all(|g| g == "performance")
    }
}

fn text(path: &str) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

fn number<T: std::str::FromStr>(path: &str) -> Option<T> {
    text(path)?.parse().ok()
}

fn policies() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/devices/system/cpu/cpufreq") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("policy") && entry.path().is_dir() {
                out.push(entry.path());
            }
        }
    }
    out.sort();
    out
}

/// Read the K90 Max hardware information that the recovery exposes.
pub fn read() -> Report {
    let battery = skyward_info::battery_now().ok().flatten();
    let current_ua: Option<i64> = number("/sys/class/power_supply/battery/current_now");
    let voltage_uv: Option<u64> = battery
        .as_ref()
        .and_then(|b| b.voltage)
        .or_else(|| number("/sys/class/power_supply/battery/voltage_now"));
    let current_ma = current_ua.map(|v| v.unsigned_abs() / 1000);
    let power_w = current_ua.zip(voltage_uv).map(|(i, v)| (i.unsigned_abs() as f64 * v as f64 / 1.0e12) as f32);

    let (mut battery_zone_c, mut charger_zone_c, mut wifi_zone_c) = (None, None, None);
    let mut other_zones = Vec::new();
    if let Ok(entries) = fs::read_dir("/sys/class/thermal") {
        let mut zones: Vec<_> = entries.flatten().map(|e| e.path()).filter(|p| {
            p.file_name().is_some_and(|n| n.to_string_lossy().starts_with("thermal_zone"))
        }).collect();
        zones.sort();
        for zone in zones {
            let Some(kind) = text(&zone.join("type").to_string_lossy()) else { continue };
            let Some(raw): Option<i32> = number(&zone.join("temp").to_string_lossy()) else { continue };
            // Zero is what this kernel reports for an absent/disabled sensor.
            if raw <= 0 {
                continue;
            }
            let c = raw as f32 / 1000.0;
            let k = kind.to_ascii_lowercase();
            if k.contains("battery") || k.contains("bms") || k.contains("gauge") {
                battery_zone_c = Some(battery_zone_c.map_or(c, |old: f32| old.max(c)));
            } else if k.contains("charger") || k.contains("chg") {
                charger_zone_c = Some(charger_zone_c.map_or(c, |old: f32| old.max(c)));
            } else if k.starts_with("wifi") {
                wifi_zone_c = Some(wifi_zone_c.map_or(c, |old: f32| old.max(c)));
            } else {
                other_zones.push((kind, c));
            }
        }
    }

    let governors = policies()
        .iter()
        .filter_map(|p| text(&p.join("scaling_governor").to_string_lossy()))
        .collect();

    Report {
        battery,
        current_ma,
        power_w,
        battery_zone_c,
        charger_zone_c,
        wifi_zone_c,
        other_zones,
        panel_vendor: text("/sys/class/touch/touch_dev/panel_vendor"),
        panel_display: text("/sys/class/touch/touch_dev/panel_display"),
        touch_vendor: text("/sys/class/touch/touch_dev/touch_vendor"),
        governors,
    }
}

/// Temporarily switch every CPU cluster between performance and schedutil.
/// This changes the current recovery boot only. On a partial failure the
/// policies already written are restored.
pub fn set_performance(on: bool) -> Result<(), String> {
    let wanted = if on { "performance" } else { "schedutil" };
    let ps = policies();
    if ps.is_empty() {
        return Err("CPU frequency scaling is not available".into());
    }
    let mut previous = Vec::new();
    for p in &ps {
        let available = text(&p.join("scaling_available_governors").to_string_lossy()).unwrap_or_default();
        if !available.split_whitespace().any(|g| g == wanted) {
            return Err(format!("{wanted} is not available for {}", p.display()));
        }
        let old = text(&p.join("scaling_governor").to_string_lossy()).ok_or_else(|| format!("cannot read {}", p.display()))?;
        previous.push((p.clone(), old));
    }
    let mut written: Vec<(PathBuf, String)> = Vec::new();
    for (p, old) in &previous {
        if old == wanted {
            continue;
        }
        if let Err(e) = fs::write(p.join("scaling_governor"), wanted) {
            for (done, old) in written.iter().rev() {
                let _ = fs::write(done.join("scaling_governor"), old);
            }
            return Err(format!("{}: {e}", p.display()));
        }
        written.push((p.clone(), old.clone()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_is_prague_only() {
        assert_eq!(TARGET_CODENAME, "prague");
        assert_eq!(PLUGIN_ID, "org.skyward.prague.k90lab");
    }
}
