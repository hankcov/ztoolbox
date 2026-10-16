//! Daily report (docs/REQUIREMENTS.md §8 / R8): one free-form note per local
//! date. Same shape as todos.rs — plaintext JSON at app_config_dir()/daily.json
//! (its own file, `todos.json` is never touched), no encryption, no reminders.
//! Saving is driven entirely from the panel: type, pause 400ms, invoke.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tauri::AppHandle;
use tauri::Manager;

const MAX_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
struct Store {
    version: u32,
    /// Key = local date "YYYY-MM-DD"; an empty text means the key is absent.
    days: BTreeMap<String, String>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            version: 1,
            days: BTreeMap::new(),
        }
    }
}

// -------------------------------------------------------------------- storage

fn store_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("daily.json"))
}

fn load_store(app: &AppHandle) -> Store {
    let Some(path) = store_path(app) else {
        crate::log("[DAILY] load skipped: no config dir".to_string());
        return Store::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Store::default(),
        Err(e) => {
            crate::log(format!("[DAILY] read failed: {e}"));
            return Store::default();
        }
    };
    match serde_json::from_str::<Store>(&text) {
        Ok(s) => s,
        Err(e) => {
            crate::log(format!("[DAILY] parse failed, treating as empty: {e}"));
            Store::default()
        }
    }
}

fn save_store(app: &AppHandle, store: &Store) -> Result<(), String> {
    let path = store_path(app).ok_or("no config dir")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(store).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

// ------------------------------------------------------------------ commands

/// The note for one day; "" when there is none (or the text was cleared).
#[tauri::command]
pub fn daily_get(app: AppHandle, date: String) -> Result<String, String> {
    crate::todos::validate_date(&date)?;
    Ok(load_store(&app).days.get(&date).cloned().unwrap_or_default())
}

/// Saves a day's note. Empty text deletes the key — the panel treats that as
/// "no report", so a cleared box never leaves `""` behind on disk [C4].
/// Returns the text that is now stored.
#[tauri::command]
pub fn daily_set(app: AppHandle, date: String, text: String) -> Result<String, String> {
    crate::todos::validate_date(&date)?;
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("内容超过 {} KB", MAX_TEXT_BYTES / 1024));
    }
    let mut store = load_store(&app);
    let kept = if text.is_empty() {
        store.days.remove(&date);
        String::new()
    } else {
        store.days.insert(date.clone(), text.clone());
        text
    };
    save_store(&app, &store)?;
    crate::log(format!(
        "[DAILY] set {date} -> {}",
        if kept.is_empty() {
            "removed".to_string()
        } else {
            format!("{} bytes", kept.len())
        }
    ));
    Ok(kept)
}

/// Every non-empty note in one month, as date → text. The panel uses it for
/// the card preview text and the "has a report" dot in the month grid.
#[tauri::command]
pub fn daily_month(app: AppHandle, y: u32, m: u32) -> Result<BTreeMap<String, String>, String> {
    if !(1..=12).contains(&m) {
        return Err(format!("月份应为 1-12，收到 {m}"));
    }
    let prefix = format!("{y:04}-{m:02}-");
    Ok(load_store(&app)
        .days
        .into_iter()
        .filter(|(k, v)| k.starts_with(&prefix) && !v.is_empty())
        .collect())
}
