//! Todos: tasks saved per day, completed items struck through in place.
//!
//! Design (user decision 2026-09-24): single plaintext JSON file at
//! app_config_dir()/todos.json, keyed by local YYYY-MM-DD. No encryption,
//! no reminders, no drag-sort. Pattern mirrors favorites.rs.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use tauri::Manager;

const MAX_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Todo {
    pub id: String,
    pub text: String,
    pub done: bool,
    pub created_at: u64,
    pub done_at: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Store {
    version: u32,
    /// Key = local date "YYYY-MM-DD".
    days: std::collections::BTreeMap<String, Vec<Todo>>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            version: 1,
            days: std::collections::BTreeMap::new(),
        }
    }
}

// -------------------------------------------------------------------- storage

fn store_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("todos.json"))
}

fn load_store(app: &AppHandle) -> Store {
    let Some(path) = store_path(app) else {
        crate::log("[TODO] load skipped: no config dir".to_string());
        return Store::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Store::default(),
        Err(e) => {
            crate::log(format!("[TODO] read failed: {e}"));
            return Store::default();
        }
    };
    match serde_json::from_str::<Store>(&text) {
        Ok(s) => s,
        Err(e) => {
            crate::log(format!("[TODO] parse failed, treating as empty: {e}"));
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

fn next_id(store: &Store) -> String {
    let max = store
        .days
        .values()
        .flat_map(|v| v.iter())
        .filter_map(|t| t.id.parse::<u64>().ok())
        .max()
        .unwrap_or(0);
    (max + 1).to_string()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Format a civil date as YYYY-MM-DD without pulling in chrono.
/// Accepts any valid-looking string; callers pass today or a shifted day.
/// `pub` so daily.rs reuses the exact same rule instead of drifting.
pub fn validate_date(date: &str) -> Result<(), String> {
    let b = date.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return Err("日期格式应为 YYYY-MM-DD".to_string());
    }
    if !b.iter().enumerate().all(|(i, c)| {
        matches!(i, 4 | 7) || c.is_ascii_digit()
    }) {
        return Err("日期格式应为 YYYY-MM-DD".to_string());
    }
    Ok(())
}

// ------------------------------------------------------------------ commands

#[tauri::command]
pub fn todos_list(app: AppHandle, date: String) -> Result<Vec<Todo>, String> {
    validate_date(&date)?;
    let store = load_store(&app);
    Ok(store.days.get(&date).cloned().unwrap_or_default())
}

#[tauri::command]
pub fn todos_add(app: AppHandle, date: String, text: String) -> Result<Vec<Todo>, String> {
    validate_date(&date)?;
    if text.is_empty() {
        return Err("空内容不能添加".to_string());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("内容超过 {} KB", MAX_TEXT_BYTES / 1024));
    }
    let mut store = load_store(&app);
    let id = next_id(&store);
    store.days.entry(date.clone()).or_default().push(Todo {
        id,
        text,
        done: false,
        created_at: now_secs(),
        done_at: None,
    });
    save_store(&app, &store)?;
    let items = store.days.get(&date).cloned().unwrap_or_default();
    crate::log(format!(
        "[TODO] add {date} -> total={}",
        items.len()
    ));
    Ok(items)
}

#[tauri::command]
pub fn todos_toggle(app: AppHandle, date: String, id: String) -> Result<Vec<Todo>, String> {
    validate_date(&date)?;
    let mut store = load_store(&app);
    let Some(items) = store.days.get_mut(&date) else {
        return Err("not found".to_string());
    };
    let Some(item) = items.iter_mut().find(|t| t.id == id) else {
        return Err("not found".to_string());
    };
    item.done = !item.done;
    item.done_at = if item.done { Some(now_secs()) } else { None };
    save_store(&app, &store)?;
    let items = store.days.get(&date).cloned().unwrap_or_default();
    crate::log(format!(
        "[TODO] toggle {date}/{id} -> done={}",
        items.iter().find(|t| t.id == id).map(|t| t.done).unwrap_or(false)
    ));
    Ok(items)
}

#[tauri::command]
pub fn todos_remove(app: AppHandle, date: String, id: String) -> Result<Vec<Todo>, String> {
    validate_date(&date)?;
    let mut store = load_store(&app);
    let Some(items) = store.days.get_mut(&date) else {
        return Err("not found".to_string());
    };
    let before = items.len();
    items.retain(|t| t.id != id);
    if items.len() == before {
        return Err("not found".to_string());
    }
    if items.is_empty() {
        store.days.remove(&date);
    }
    save_store(&app, &store)?;
    let items = store.days.get(&date).cloned().unwrap_or_default();
    crate::log(format!(
        "[TODO] remove {date}/{id} -> total={}",
        items.len()
    ));
    Ok(items)
}
