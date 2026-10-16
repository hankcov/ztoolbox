//! OpenCode Go plan usage: 5h / weekly / monthly percent windows.
//!
//! Endpoint and response shape verified against the official plugin
//! (davidaayers/opencode-go-usage-plugin): GET /zen/go/v1/usage with Bearer
//! auth returns `{usage:{rolling,weekly,monthly}}`, each window
//! `{status, percent, resetsAt}`. `percent` is already 0–100 used — no client
//! math. This API does NOT return token counts or dollar amounts.
//!
//! Key: process env `OC_key`, fallback HKCU\Environment (same pattern as
//! RayToken's WR_KEY). Settings live in app_config_dir()/opencode.json.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::{log, HKEY_CURRENT_USER, KEY_QUERY_VALUE};

const BASE: &str = "https://opencode.ai/zen/go/v1";
const ENV_NAME: &str = "OC_key";
const REFRESH_SECS: u64 = 300;
const TIMEOUT_SECS: u64 = 10;

// ------------------------------------------------------------------- payloads

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Window {
    pub status: String,
    pub percent: f64,
    pub resets_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GoUsage {
    pub rolling: Option<Window>,
    pub weekly: Option<Window>,
    pub monthly: Option<Window>,
    pub age_secs: u64,
    pub error: Option<String>,
}

impl Default for GoUsage {
    fn default() -> Self {
        Self {
            rolling: None,
            weekly: None,
            monthly: None,
            age_secs: 0,
            error: Some("not fetched".to_string()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OpSettings {
    pub version: u32,
    /// "system" | "opencode"
    pub capsule_source: String,
    /// USD→CNY; 0 = disabled (show USD only).
    pub usd_cny_rate: f64,
    /// Go card value mode: "percent" | "usage" (USD derived from monthly limit).
    #[serde(default = "default_go_display")]
    pub go_display: String,
    /// Monthly USD limit for usage-mode conversion (5h=20%, week=50% of this).
    #[serde(default = "default_monthly_limit")]
    pub monthly_limit_usd: f64,
}

fn default_go_display() -> String {
    "percent".to_string()
}

fn default_monthly_limit() -> f64 {
    60.0
}

impl Default for OpSettings {
    fn default() -> Self {
        Self {
            version: 1,
            capsule_source: "system".to_string(),
            usd_cny_rate: 0.0,
            go_display: default_go_display(),
            monthly_limit_usd: default_monthly_limit(),
        }
    }
}

/// What the panel needs in one response.
#[derive(Clone, Serialize)]
pub struct OpState {
    pub settings: OpSettings,
    pub usage: Option<GoUsage>,
}

static USAGE: Mutex<Option<GoUsage>> = Mutex::new(None);
static SETTINGS: Mutex<OpSettings> = Mutex::new(OpSettings {
    version: 1,
    capsule_source: String::new(), // empty = not inited; init() fills it
    usd_cny_rate: 0.0,
    go_display: String::new(),
    monthly_limit_usd: 60.0,
});
static FETCHED_AT: Mutex<Option<Instant>> = Mutex::new(None);
static POLLER_STARTED: Mutex<bool> = Mutex::new(false);

// -------------------------------------------------------------------- key read

/// Same two-stage lookup as raytoken: process env first, then HKCU\Environment.
/// A variable created with `setx` is invisible to an already-running process.
fn api_key() -> Option<String> {
    if let Ok(value) = std::env::var(ENV_NAME) {
        let trimmed = value.trim().to_string();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    read_user_env(ENV_NAME)
}

fn read_user_env(name: &str) -> Option<String> {
    unsafe {
        let mut hkey: isize = 0;
        let sub = crate::reg_wide("Environment");
        if crate::RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        ) != crate::ERROR_SUCCESS
        {
            return None;
        }
        let value_name = crate::reg_wide(name);
        let mut buf = vec![0u16; 2048];
        let mut len = (buf.len() * 2) as u32;
        let rc = crate::RegQueryValueExW(
            hkey,
            value_name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut u8,
            &mut len,
        );
        crate::RegCloseKey(hkey);
        if rc != crate::ERROR_SUCCESS {
            return None;
        }
        let units = (len as usize / 2).min(buf.len());
        let mut wide = buf[..units].to_vec();
        while wide.last() == Some(&0) {
            wide.pop();
        }
        let text = String::from_utf16_lossy(&wide).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

// -------------------------------------------------------------------- settings

fn store_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("opencode.json"))
}

fn clamp_settings(mut s: OpSettings) -> OpSettings {
    if s.capsule_source != "system" && s.capsule_source != "opencode" {
        s.capsule_source = "system".to_string();
    }
    if !s.usd_cny_rate.is_finite() || s.usd_cny_rate < 0.0 {
        s.usd_cny_rate = 0.0;
    }
    // Two decimals is enough for a manual FX reference.
    s.usd_cny_rate = (s.usd_cny_rate * 100.0).round() / 100.0;
    if s.go_display != "percent" && s.go_display != "usage" {
        s.go_display = "percent".to_string();
    }
    if !s.monthly_limit_usd.is_finite() || s.monthly_limit_usd < 0.0 {
        s.monthly_limit_usd = 60.0;
    }
    // One decimal covers $0.10-style plan limits; keeps JSON tidy.
    s.monthly_limit_usd = (s.monthly_limit_usd * 10.0).round() / 10.0;
    s.version = 1;
    s
}

fn load_settings(app: &AppHandle) -> OpSettings {
    let Some(path) = store_path(app) else {
        return OpSettings::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return OpSettings::default(),
        Err(e) => {
            log(format!("[GO] settings read failed: {e}"));
            return OpSettings::default();
        }
    };
    match serde_json::from_str::<OpSettings>(&text) {
        Ok(s) => clamp_settings(s),
        Err(e) => {
            log(format!("[GO] settings parse failed, defaults: {e}"));
            OpSettings::default()
        }
    }
}

fn save_settings(app: &AppHandle, s: &OpSettings) -> Result<(), String> {
    let path = store_path(app).ok_or("no config dir")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

pub fn settings() -> OpSettings {
    match SETTINGS.lock() {
        Ok(s) => {
            if s.capsule_source.is_empty() {
                OpSettings::default()
            } else {
                s.clone()
            }
        }
        Err(_) => OpSettings::default(),
    }
}

pub fn init(app: &AppHandle) {
    let s = load_settings(app);
    log(format!(
        "[GO] loaded source={} rate={:.2} display={} limit={:.1}",
        s.capsule_source, s.usd_cny_rate, s.go_display, s.monthly_limit_usd
    ));
    if let Ok(mut c) = SETTINGS.lock() {
        *c = s;
    }
}

fn broadcast_settings(app: &AppHandle, s: OpSettings) {
    if let Err(e) = app.emit("opencode-changed", get_state(s)) {
        log(format!("[GO] emit failed: {e}"));
    }
    // Also re-push metrics so the capsule repaints immediately on source switch.
    crate::push_metrics_now(app);
}

// -------------------------------------------------------------------- fetching

fn brief(body: &str) -> String {
    let flattened = body.replace(['\n', '\r'], " ");
    let head: String = flattened.chars().take(200).collect();
    if flattened.chars().count() > 200 {
        format!("{head}...")
    } else {
        head
    }
}

fn parse_window(v: Option<&serde_json::Value>) -> Option<Window> {
    let obj = v?.as_object()?;
    let percent = obj.get("percent")?.as_f64()?;
    if !percent.is_finite() {
        return None;
    }
    Some(Window {
        status: obj
            .get("status")
            .and_then(|s| s.as_str())
            .unwrap_or("ok")
            .to_string(),
        percent: percent.clamp(0.0, 100.0),
        resets_at: obj
            .get("resetsAt")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
    })
}

fn fetch_once() -> Result<GoUsage, String> {
    let key = api_key().ok_or_else(|| {
        format!("{ENV_NAME} not set (checked the process environment and HKCU\\Environment)")
    })?;
    let started = Instant::now();

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .user_agent("ztoolbox/0.1")
        .build()
        .map_err(|e| format!("client: {e}"))?;

    let url = format!("{BASE}/usage");
    let resp = client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .map_err(|e| format!("GET {url}: {e}"))?;
    let status = resp.status();
    let body = resp.text().map_err(|e| format!("body: {e}"))?;
    if !status.is_success() {
        return Err(format!("GET {url} -> {status}: {}", brief(&body)));
    }
    let payload: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("bad JSON: {e}: {}", brief(&body)))?;

    let usage = payload
        .get("usage")
        .ok_or_else(|| format!("no usage node: {}", brief(&body)))?;
    let rolling = parse_window(usage.get("rolling"));
    let weekly = parse_window(usage.get("weekly"));
    let monthly = parse_window(usage.get("monthly"));
    if rolling.is_none() && weekly.is_none() && monthly.is_none() {
        return Err(format!("unexpected response shape: {}", brief(&body)));
    }

    let took = started.elapsed().as_millis();
    log(format!(
        "[GO] fetch ok in {took}ms rolling={} weekly={} monthly={}",
        rolling
            .as_ref()
            .map(|w| format!("{:.1}%", w.percent))
            .unwrap_or_else(|| "--".into()),
        weekly
            .as_ref()
            .map(|w| format!("{:.1}%", w.percent))
            .unwrap_or_else(|| "--".into()),
        monthly
            .as_ref()
            .map(|w| format!("{:.1}%", w.percent))
            .unwrap_or_else(|| "--".into()),
    ));

    Ok(GoUsage {
        rolling,
        weekly,
        monthly,
        age_secs: 0,
        error: None,
    })
}

fn store(result: Result<GoUsage, String>) {
    match result {
        Ok(mut info) => {
            if let Ok(mut slot) = FETCHED_AT.lock() {
                *slot = Some(Instant::now());
            }
            info.age_secs = 0;
            if let Ok(mut slot) = USAGE.lock() {
                *slot = Some(info);
            }
        }
        Err(err) => {
            log(format!("[GO] fetch failed: {err}"));
            // Keep last good numbers; flag the error rather than blanking.
            if let Ok(mut slot) = USAGE.lock() {
                match slot.as_mut() {
                    Some(info) => info.error = Some(err),
                    None => {
                        *slot = Some(GoUsage {
                            error: Some(err),
                            ..GoUsage::default()
                        })
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------- public API

/// Current snapshot with age recomputed.
pub fn current() -> Option<GoUsage> {
    let mut info = USAGE.lock().ok()?.clone()?;
    if let Ok(age) = FETCHED_AT
        .lock()
        .map(|t| t.map(|i| i.elapsed().as_secs()))
    {
        info.age_secs = age.unwrap_or(0);
    }
    Some(info)
}

pub fn refresh_async() {
    std::thread::spawn(|| store(fetch_once()));
}

/// Start the 300s poller once. Called from setup; safe to call repeatedly.
pub fn spawn_poller_once() {
    let mut started = match POLLER_STARTED.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if *started {
        return;
    }
    *started = true;
    drop(started);
    std::thread::spawn(|| {
        store(fetch_once());
        loop {
            std::thread::sleep(Duration::from_secs(REFRESH_SECS));
            store(fetch_once());
        }
    });
    log(format!("[GO] poller started (refresh every {REFRESH_SECS}s)"));
}

/// Compact percent for the 48px capsule: "22%", "100%", "<1%", "0%".
/// Missing window (no OC_key / not fetched) → "0%" placeholder.
/// Widest is 4 glyphs — well inside the measured 6-glyph budget ([T8 FIT]).
pub fn compact_pct(w: Option<&Window>) -> String {
    match w {
        None => "0%".to_string(),
        Some(w) => {
            if w.percent < 1.0 && w.percent >= 0.0 {
                "<1%".to_string()
            } else {
                format!("{:.0}%", w.percent.clamp(0.0, 100.0))
            }
        }
    }
}

fn get_state(s: OpSettings) -> OpState {
    OpState {
        settings: s,
        usage: current(),
    }
}

// ------------------------------------------------------------------- commands

#[tauri::command]
pub fn opencode_get(app: AppHandle) -> OpState {
    get_state(settings_with_app(&app))
}

fn settings_with_app(app: &AppHandle) -> OpSettings {
    // Prefer in-memory; if never inited (edge), load once.
    let s = settings();
    if s.version == 0 {
        init(app);
        return settings();
    }
    s
}

#[tauri::command]
pub fn opencode_set(
    app: AppHandle,
    source: String,
    rate: f64,
    display: String,
    monthly_limit: f64,
) -> Result<OpState, String> {
    let s = clamp_settings(OpSettings {
        version: 1,
        capsule_source: source,
        usd_cny_rate: rate,
        go_display: display,
        monthly_limit_usd: monthly_limit,
    });
    save_settings(&app, &s)?;
    if let Ok(mut c) = SETTINGS.lock() {
        *c = s.clone();
    }
    log(format!(
        "[GO] set source={} rate={:.2} display={} limit={:.1}",
        s.capsule_source, s.usd_cny_rate, s.go_display, s.monthly_limit_usd
    ));
    broadcast_settings(&app, s.clone());
    Ok(get_state(s))
}

#[tauri::command]
pub fn opencode_refresh() {
    log("[GO] manual refresh requested".to_string());
    refresh_async();
}

// ---------------------------------------------------------------- self-test

/// ZT_GO=1: exercise [G1]–[G4] (and [G6] is checked on the metrics side)
/// then restore the user's original settings. [G7] is UI-side (goCard usage).
pub fn selftest(app: AppHandle) {
    log("---- OPENCODE SELFTEST ----".to_string());
    let original = settings_with_app(&app);

    // [G1] defaults after a clean init path
    let g1 = original.capsule_source == "system" || original.capsule_source == "opencode";
    // Re-read via command to prove the getter works.
    let st = opencode_get(app.clone());
    let g1b = st.settings.capsule_source == original.capsule_source;
    log(format!(
        "[G1 VERDICT] {} - get returns source={} rate={:.2} display={} limit={:.1}",
        if g1 && g1b { "PASS" } else { "FAIL" },
        st.settings.capsule_source,
        st.settings.usd_cny_rate,
        st.settings.go_display,
        st.settings.monthly_limit_usd
    ));

    // [G2] set -> get round-trip + file persists (incl. go_display / limit)
    let set_ok =
        opencode_set(app.clone(), "opencode".to_string(), 7.25, "usage".to_string(), 30.0).is_ok();
    let g = opencode_get(app.clone());
    let mut g2 = set_ok
        && g.settings.capsule_source == "opencode"
        && (g.settings.usd_cny_rate - 7.25).abs() < 1e-6
        && g.settings.go_display == "usage"
        && (g.settings.monthly_limit_usd - 30.0).abs() < 1e-6;
    if let Some(path) = store_path(&app) {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<OpSettings>(&text) {
                g2 = g2
                    && parsed.capsule_source == "opencode"
                    && (parsed.usd_cny_rate - 7.25).abs() < 1e-6
                    && parsed.go_display == "usage"
                    && (parsed.monthly_limit_usd - 30.0).abs() < 1e-6;
            } else {
                g2 = false;
            }
        } else {
            g2 = false;
        }
    } else {
        g2 = false;
    }
    log(format!(
        "[G2 VERDICT] {} - set(opencode,7.25,usage,30) round-trip + file",
        if g2 { "PASS" } else { "FAIL" }
    ));

    // [G3] invalid source / rate / display / limit clamped
    let _ = opencode_set(
        app.clone(),
        "bogus".to_string(),
        -1.0,
        "tokens".to_string(),
        -5.0,
    );
    let g3s = opencode_get(app.clone()).settings;
    let g3 = g3s.capsule_source == "system"
        && g3s.usd_cny_rate == 0.0
        && g3s.go_display == "percent"
        && (g3s.monthly_limit_usd - 60.0).abs() < 1e-6;
    log(format!(
        "[G3 VERDICT] {} - set(bogus,-1,tokens,-5) -> source={} rate={:.2} display={} limit={:.1}",
        if g3 { "PASS" } else { "FAIL" },
        g3s.capsule_source,
        g3s.usd_cny_rate,
        g3s.go_display,
        g3s.monthly_limit_usd
    ));

    // [G4] missing key produces an Err, not a panic.
    // We only assert the error path shape when the key is absent; if the key
    // is present, a real fetch may succeed — still PASS (no panic either way).
    let g4 = match fetch_once() {
        Err(e) => e.contains(ENV_NAME) || e.contains("GET") || e.contains("status"),
        Ok(u) => {
            // Real data: percent must be in range.
            [u.rolling.as_ref(), u.weekly.as_ref(), u.monthly.as_ref()]
                .iter()
                .flatten()
                .all(|w| (0.0..=100.0).contains(&w.percent))
        }
    };
    log(format!(
        "[G4 VERDICT] {} - fetch_once without/with key does not panic",
        if g4 { "PASS" } else { "FAIL" }
    ));

    // Restore whatever the user had.
    let _ = opencode_set(
        app,
        original.capsule_source,
        original.usd_cny_rate,
        original.go_display,
        original.monthly_limit_usd,
    );
    log("[OPENCODE SELFTEST] done (original restored)".to_string());
}
