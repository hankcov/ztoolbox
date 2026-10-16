//! Favorites: manual add + click-to-copy. Replaces the old auto clipboard history.
//!
//! Design (user decision 2026-09-24): plaintext JSON, no encryption, no clipboard
//! polling, no toast. Single file at app_config_dir()/favorites.json.

use serde::{Deserialize, Serialize};
use tauri::AppHandle;
use tauri::Manager;

const MAX_TEXT_BYTES: usize = 64 * 1024;

#[derive(Clone, Serialize, Deserialize)]
pub struct Favorite {
    pub id: String,
    pub text: String,
    pub created_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Store {
    version: u32,
    items: Vec<Favorite>,
}

impl Default for Store {
    fn default() -> Self {
        Self {
            version: 1,
            items: Vec::new(),
        }
    }
}

// ------------------------------------------------------------------ win32 FFI

type HWND = isize;
type BOOL = i32;

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(hWndNewOwner: HWND) -> BOOL;
    fn CloseClipboard() -> BOOL;
    fn EmptyClipboard() -> BOOL;
    fn SetClipboardData(uFormat: u32, hMem: isize) -> isize;
    fn GetLastError() -> u32;
}

#[link(name = "kernel32")]
extern "system" {
    fn GlobalAlloc(uFlags: u32, dwBytes: usize) -> isize;
    fn GlobalLock(hMem: isize) -> *mut std::ffi::c_void;
    fn GlobalUnlock(hMem: isize) -> BOOL;
    fn GlobalFree(hMem: isize) -> isize;
}

// -------------------------------------------------------------------- storage

fn store_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("favorites.json"))
}

fn load_store(app: &AppHandle) -> Store {
    let Some(path) = store_path(app) else {
        crate::log("[FAV] load skipped: no config dir".to_string());
        return Store::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Store::default(),
        Err(e) => {
            crate::log(format!("[FAV] read failed: {e}"));
            return Store::default();
        }
    };
    match serde_json::from_str::<Store>(&text) {
        Ok(s) => s,
        Err(e) => {
            crate::log(format!("[FAV] parse failed, treating as empty: {e}"));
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
        .items
        .iter()
        .filter_map(|i| i.id.parse::<u64>().ok())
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

// ------------------------------------------------------------------ clipboard

/// Write `text` as CF_UNICODETEXT. Returns Ok(()) only if every step succeeded,
/// including CloseClipboard (a failed close would leave the clipboard held by us
/// and every later open would fail with err=5 — the clip-read probe's trap).
unsafe fn write_clipboard(text: &str) -> Result<(), String> {
    if OpenClipboard(0) == 0 {
        return Err(format!("OpenClipboard failed err={}", GetLastError()));
    }

    let mut ok = true;
    if EmptyClipboard() == 0 {
        ok = false;
        crate::log(format!(
            "[FAV] EmptyClipboard failed err={}",
            GetLastError()
        ));
    }

    let utf16: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = utf16.len() * 2;
    let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
    if h == 0 {
        ok = false;
        crate::log("[FAV] GlobalAlloc failed".to_string());
    } else {
        let p = GlobalLock(h) as *mut u16;
        if p.is_null() {
            GlobalFree(h);
            ok = false;
            crate::log("[FAV] GlobalLock failed".to_string());
        } else {
            std::ptr::copy_nonoverlapping(utf16.as_ptr(), p, utf16.len());
            GlobalUnlock(h);
            if SetClipboardData(CF_UNICODETEXT, h) == 0 {
                GlobalFree(h);
                ok = false;
                crate::log(format!(
                    "[FAV] SetClipboardData failed err={}",
                    GetLastError()
                ));
            }
            // On success ownership of h passes to the clipboard; do not free.
        }
    }

    if CloseClipboard() == 0 {
        crate::log(format!(
            "[FAV] CloseClipboard FAILED err={} - clipboard may stay held",
            GetLastError()
        ));
        return Err(format!(
            "CloseClipboard failed err={}",
            GetLastError()
        ));
    }

    if ok {
        Ok(())
    } else {
        Err("clipboard write incomplete (see log)".to_string())
    }
}

// ------------------------------------------------------------------ commands

#[tauri::command]
pub fn favorites_list(app: AppHandle) -> Vec<Favorite> {
    load_store(&app).items
}

#[tauri::command]
pub fn favorites_add(app: AppHandle, text: String) -> Result<Vec<Favorite>, String> {
    if text.is_empty() {
        return Err("空内容不能收藏".to_string());
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(format!("内容超过 {} KB", MAX_TEXT_BYTES / 1024));
    }
    let mut store = load_store(&app);
    let id = next_id(&store);
    store.items.insert(
        0,
        Favorite {
            id,
            text,
            created_at: now_secs(),
        },
    );
    save_store(&app, &store)?;
    crate::log(format!("[FAV] add ok, total={}", store.items.len()));
    Ok(store.items)
}

#[tauri::command]
pub fn favorites_remove(app: AppHandle, id: String) -> Result<Vec<Favorite>, String> {
    let mut store = load_store(&app);
    let before = store.items.len();
    store.items.retain(|i| i.id != id);
    if store.items.len() == before {
        return Err("not found".to_string());
    }
    save_store(&app, &store)?;
    crate::log(format!("[FAV] remove {id}, total={}", store.items.len()));
    Ok(store.items)
}

#[tauri::command]
pub fn favorites_copy(app: AppHandle, id: String) -> Result<(), String> {
    let store = load_store(&app);
    let Some(item) = store.items.iter().find(|i| i.id == id) else {
        return Err("not found".to_string());
    };
    let text = item.text.clone();
    // Write on this command thread: it is short (no HTTP), and Tauri sync
    // commands already run off the main UI thread for the webview.
    let result = unsafe { write_clipboard(&text) };
    match &result {
        Ok(()) => crate::log(format!("[FAV] copy {id} ok ({} bytes)", text.len())),
        Err(e) => crate::log(format!("[FAV] copy {id} failed: {e}")),
    }
    result
}
