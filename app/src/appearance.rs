//! Appearance: capsule / panel background opacity (CSS alpha only — text stays
//! opaque). Persisted as plaintext JSON at app_config_dir()/appearance.json.
//!
//! Design (user decision 2026-09-24, PLAN §7 #7): dark tech theme with a
//! gradient capsule; opacity is user-adjustable via the panel titlebar gear.
//! Capsule range 0.60–1.00 (default 0.92), panel 0.80–1.00 (default 0.96).
//! Values are clamped to two decimal places on write.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Appearance {
    pub version: u32,
    pub capsule_opacity: f64,
    pub panel_opacity: f64,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            version: 1,
            capsule_opacity: 0.92,
            panel_opacity: 0.96,
        }
    }
}

static CURRENT: Mutex<Appearance> = Mutex::new(Appearance {
    version: 1,
    capsule_opacity: 0.92,
    panel_opacity: 0.96,
});

const CAPSULE_MIN: f64 = 0.60;
const CAPSULE_MAX: f64 = 1.00;
const PANEL_MIN: f64 = 0.80;
const PANEL_MAX: f64 = 1.00;

fn clamp_round(v: f64, min: f64, max: f64) -> f64 {
    let c = if !v.is_finite() { min } else { v.clamp(min, max) };
    (c * 100.0).round() / 100.0
}

fn store_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("appearance.json"))
}

fn load(app: &AppHandle) -> Appearance {
    let Some(path) = store_path(app) else {
        crate::log("[APPEARANCE] load skipped: no config dir".to_string());
        return Appearance::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Appearance::default(),
        Err(e) => {
            crate::log(format!("[APPEARANCE] read failed: {e}"));
            return Appearance::default();
        }
    };
    match serde_json::from_str::<Appearance>(&text) {
        Ok(mut a) => {
            a.capsule_opacity = clamp_round(a.capsule_opacity, CAPSULE_MIN, CAPSULE_MAX);
            a.panel_opacity = clamp_round(a.panel_opacity, PANEL_MIN, PANEL_MAX);
            a
        }
        Err(e) => {
            crate::log(format!(
                "[APPEARANCE] parse failed, using defaults: {e}"
            ));
            Appearance::default()
        }
    }
}

fn save(app: &AppHandle, a: &Appearance) -> Result<(), String> {
    let path = store_path(app).ok_or("no config dir")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(a).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

/// Called once from setup() so both windows start from disk state.
pub fn init(app: &AppHandle) {
    let a = load(app);
    crate::log(format!(
        "[APPEARANCE] loaded capsule={:.2} panel={:.2}",
        a.capsule_opacity, a.panel_opacity
    ));
    if let Ok(mut c) = CURRENT.lock() {
        *c = a;
    }
}

pub fn get() -> Appearance {
    CURRENT.lock().map(|c| *c).unwrap_or_default()
}

fn broadcast(app: &AppHandle, a: Appearance) {
    if let Err(e) = app.emit("appearance-changed", a) {
        crate::log(format!("[APPEARANCE] emit failed: {e}"));
    }
}

#[tauri::command]
pub fn appearance_get() -> Appearance {
    get()
}

#[tauri::command]
pub fn appearance_set(app: AppHandle, capsule: f64, panel: f64) -> Result<Appearance, String> {
    let a = Appearance {
        version: 1,
        capsule_opacity: clamp_round(capsule, CAPSULE_MIN, CAPSULE_MAX),
        panel_opacity: clamp_round(panel, PANEL_MIN, PANEL_MAX),
    };
    save(&app, &a)?;
    if let Ok(mut c) = CURRENT.lock() {
        *c = a;
    }
    crate::log(format!(
        "[APPEARANCE] set capsule={:.2} panel={:.2}",
        a.capsule_opacity, a.panel_opacity
    ));
    broadcast(&app, a);
    Ok(a)
}

/// ZT_THEME=1: exercise [V1]–[V3] then restore the user's original values.
pub fn selftest(app: AppHandle) {
    crate::log("---- APPEARANCE SELFTEST ----".to_string());
    let original = get();

    // [V1] set -> get round-trip within range
    let set_ok = appearance_set(app.clone(), 0.85, 0.90).is_ok();
    let g = get();
    let v1 = set_ok
        && (g.capsule_opacity - 0.85).abs() < 1e-6
        && (g.panel_opacity - 0.90).abs() < 1e-6;
    crate::log(format!(
        "[V1 VERDICT] {} - set(0.85,0.90) -> ({:.2},{:.2})",
        if v1 { "PASS" } else { "FAIL" },
        g.capsule_opacity,
        g.panel_opacity
    ));

    // [V2] out-of-range clamped to bounds
    let _ = appearance_set(app.clone(), 0.20, 1.50);
    let g2 = get();
    let v2 = (g2.capsule_opacity - CAPSULE_MIN).abs() < 1e-6
        && (g2.panel_opacity - PANEL_MAX).abs() < 1e-6;
    crate::log(format!(
        "[V2 VERDICT] {} - set(0.20,1.50) -> ({:.2},{:.2}) want ({CAPSULE_MIN:.2},{PANEL_MAX:.2})",
        if v2 { "PASS" } else { "FAIL" },
        g2.capsule_opacity,
        g2.panel_opacity
    ));

    // [V3] file on disk parses back to the same values
    let mut v3 = false;
    if let Some(path) = store_path(&app) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<Appearance>(&text) {
                v3 = (parsed.capsule_opacity - g2.capsule_opacity).abs() < 1e-6
                    && (parsed.panel_opacity - g2.panel_opacity).abs() < 1e-6;
            }
        }
    }
    crate::log(format!(
        "[V3 VERDICT] {} - appearance.json round-trip matches in-memory",
        if v3 { "PASS" } else { "FAIL" }
    ));

    // Restore whatever the user had before the probe.
    let _ = appearance_set(
        app,
        original.capsule_opacity,
        original.panel_opacity,
    );
    crate::log("[APPEARANCE SELFTEST] done (original restored)".to_string());
}
