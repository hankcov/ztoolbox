//! External web window (R1) plus shared-profile cookie reading (R3).
//! Requirements, judging criteria and the four decided points live in
//! `docs/REQUIREMENTS.md`; the pass/fail lines are W1–W8 there.
//!
//! R1: the panel's 🌐 button opens the URL stored at `app_config_dir()/web.json`
//!     in a persistent window labelled `browser`; a second click reuses it.
//! R2 (why this file must NOT touch `WebviewBuilder` options): every window of
//!     this app shares one WebView2 profile, because `data_directory` is never
//!     set and `incognito` is never enabled. Setting either one silently detaches
//!     the cookie store and destroys logins across restarts.
//! R3: `cookie_header_for` renders the cookies that apply to a URL as a request
//!     header, including HttpOnly cookies that page JS can never read.
//!
//! Threading: `cookies_for_url` / `cookies` round-trip synchronously through the
//! event loop, so they are only safe on a command or worker thread. Calling them
//! from the event-loop thread waits for the loop to service a message the loop is
//! itself waiting on = deadlock.

use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tauri::menu::{CheckMenuItem, Menu, MenuItemKind, Submenu};
use tauri::webview::cookie::time::Duration as CookieDuration;
use tauri::webview::Cookie;
use tauri::{AppHandle, Manager, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

/// The value is trimmed first, then bounded: past this the address is a paste
/// accident or an attack, not a URL a person typed.
const MAX_URL_LEN: usize = 2048;

/// R6: the two mobile presets. Complete, current strings - a site chooses its
/// mobile layout off these tokens, so a shortened "looks like a phone" string
/// would silently fall back to the desktop page and the test could not tell.
/// `IPHONE_UA` is also what the AI view (R9) always uses: that view is ~341px
/// wide, and a desktop UA there makes the site render its desktop breakpoint
/// squeezed into a phone. The Android preset stays for the browser's menu.
pub const ANDROID_UA: &str = "Mozilla/5.0 (Linux; Android 14; Pixel 8) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Mobile Safari/537.36";
pub const IPHONE_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_5 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.5 Mobile/15E148 Safari/604.1";

/// The three menu states. Desktop deliberately carries **no** `user_agent`
/// call: the browser must keep WebView2's own UA rather than a hand-copied
/// desktop string that would rot within months.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UaId {
    Desktop,
    Android,
    Iphone,
}

impl UaId {
    fn id(self) -> &'static str {
        match self {
            UaId::Desktop => "ua:desktop",
            UaId::Android => "ua:android",
            UaId::Iphone => "ua:iphone",
        }
    }

    fn label(self) -> &'static str {
        match self {
            UaId::Desktop => "桌面",
            UaId::Android => "Chrome·Android",
            UaId::Iphone => "Safari·iPhone",
        }
    }

    /// `None` = leave WebView2's user agent alone (desktop).
    fn ua(self) -> Option<&'static str> {
        match self {
            UaId::Desktop => None,
            UaId::Android => Some(ANDROID_UA),
            UaId::Iphone => Some(IPHONE_UA),
        }
    }

    /// R6 decision 3: the phone presets also frame the window as a portrait
    /// phone, otherwise a responsive site still lays out for 1280px.
    fn size(self) -> (f64, f64) {
        match self {
            UaId::Desktop => (1280.0, 900.0),
            UaId::Android | UaId::Iphone => (390.0, 844.0),
        }
    }
}

/// Process-wide and never written to disk (R6 decision 4): a restart comes
/// back in desktop mode, the same rule the pin follows.
static UA_STATE: Mutex<UaId> = Mutex::new(UaId::Desktop);

fn current_ua() -> UaId {
    *UA_STATE.lock().unwrap_or_else(|e| e.into_inner())
}

fn set_ua(id: UaId) {
    *UA_STATE.lock().unwrap_or_else(|e| e.into_inner()) = id;
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WebSettings {
    pub version: u32,
    pub url: String,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            version: 1,
            url: String::new(),
        }
    }
}

fn store_path(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("web.json"))
}

fn load(app: &AppHandle) -> WebSettings {
    let Some(path) = store_path(app) else {
        return WebSettings::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return WebSettings::default(),
        Err(e) => {
            crate::log(format!("[WEB] read failed: {e}"));
            return WebSettings::default();
        }
    };
    match serde_json::from_str::<WebSettings>(&text) {
        Ok(s) => s,
        Err(e) => {
            crate::log(format!("[WEB] parse failed, no url stored: {e}"));
            WebSettings::default()
        }
    }
}

fn save(app: &AppHandle, s: &WebSettings) -> Result<(), String> {
    let path = store_path(app).ok_or("no config dir")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let json = serde_json::to_string_pretty(s).map_err(|e| e.to_string())?;
    std::fs::write(&path, json).map_err(|e| e.to_string())
}

/// Every acceptance check runs through this one gate: a scheme allow-list, a
/// non-empty host and a length bound. Rejected input never reaches the store and
/// never reaches a window builder (W2).
///
/// The AI menu (R9) routes its table through the same gate: the table is ours,
/// but a typo in it would still be a live bug, and one gate means one answer.
pub fn validate(raw: &str) -> Result<Url, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err("网址为空".to_string());
    }
    if raw.len() > MAX_URL_LEN {
        return Err(format!("网址过长（>{MAX_URL_LEN}）"));
    }
    let url = Url::parse(raw).map_err(|e| format!("无法解析：{e}"))?;
    match url.scheme() {
        "http" | "https" => {}
        other => return Err(format!("只支持 http/https，收到 {other}")),
    }
    if url.host_str().unwrap_or("").is_empty() {
        return Err("网址缺少主机名".to_string());
    }
    Ok(url)
}

#[tauri::command]
pub fn web_url_get(app: AppHandle) -> String {
    load(&app).url
}

#[tauri::command]
pub fn web_url_set(app: AppHandle, url: String) -> Result<String, String> {
    let parsed = validate(&url)?;
    save(&app, &WebSettings {
        version: 1,
        url: parsed.to_string(),
    })?;
    crate::log(format!("[WEB] url saved: {parsed}"));
    Ok(parsed.to_string())
}

/// R1: open the stored URL. A live `browser` window is reused (W4), so the
/// panel's 🌐 button behaves like "go there", not "spawn tabs". A window that
/// has to be *built* takes the current UA, geometry and menu with it (R6).
///
/// `async` is load-bearing, not decoration: a sync command runs on the
/// event-loop thread, and on Windows a window build round-trips through that very
/// thread — so the first 🌐 click (the one that has to build) would wait on a
/// thread that is waiting for it. `PLAN.md` §五.3 records this exact deadlock for
/// the panel, and tauri 2.11.5's `WebviewWindowBuilder` says the same: "on
/// Windows, this function deadlocks when used in a synchronous command … use
/// async commands and separate threads". The `async` attribute keeps this a plain
/// sync fn for Rust callers and only moves the IPC path off the loop. Note that
/// W1–W6 could never have caught it: they call `open_web` from a worker thread,
/// which is the one context where the sync form is safe.
#[tauri::command(async)]
pub fn open_web(app: AppHandle) -> Result<String, String> {
    let stored = load(&app).url;
    let url = validate(&stored).map_err(|e| format!("还没有可用的网址：{e}"))?;
    let title = url.host_str().unwrap_or("web").to_string();
    open_in_window(&app, "browser", &title, &url, true, "WEB")?;
    Ok(url.to_string())
}

/// One window per label: reuse it if it is alive, otherwise build it.
///
/// Shared by the panel's 🌐 (`browser`, R1) and the AI menu (`ai-<key>`, R9), so
/// "the second click reuses the window" has exactly one implementation. `tag`
/// only shapes the log line; `with_menu` is `true` for `browser` alone — the
/// UA menu (R6) belongs to that window, and `switch_ua` only knows `browser`.
///
/// Callers must not be on the event-loop thread: building a window round-trips
/// through the loop, the same deadlock class as `cookies_for_url`.
pub fn open_in_window(
    app: &AppHandle,
    label: &str,
    title: &str,
    url: &Url,
    with_menu: bool,
    tag: &str,
) -> Result<(), String> {
    if let Some(existing) = app.get_webview_window(label) {
        existing.navigate(url.clone()).map_err(|e| e.to_string())?;
        let _ = existing.show();
        let _ = existing.set_focus();
        crate::log(format!("[{tag}] {label} window reused -> {url}"));
        return Ok(());
    }

    let ua = current_ua();
    // A window that was *just* destroyed keeps its label reserved until the
    // event loop has processed the destroy, and a build in that gap fails with
    // "a webview with label `x` already exists" (the same hazard `switch_ua`
    // waits out by hand). Closing a site's window and clicking its card again is
    // one continuous user gesture, so the build gets a short bounded retry
    // rather than handing that internal detail back as the user's error. The
    // retry cannot mask a real failure: whatever the last error was is what
    // still gets returned after the fifth attempt.
    let mut last_err = String::new();
    for attempt in 0..5 {
        match build_window(app, label, title, url, ua, with_menu) {
            Ok(window) => {
                let (w, h) = window.inner_size().map(|s| (s.width, s.height)).unwrap_or((0, 0));
                crate::log(format!(
                    "[{tag}] {label} window created {w}x{h} ({}) -> {url}",
                    ua.label()
                ));
                return Ok(());
            }
            Err(e) => {
                last_err = e;
                if attempt < 4 {
                    crate::log(format!(
                        "[{tag}] {label} build attempt {} failed, retrying: {last_err}",
                        attempt + 1
                    ));
                    nap(120);
                }
            }
        }
    }
    Err(last_err)
}

/// The `UA` menu, rebuilt from `UA_STATE` every time a browser window is
/// built, so the checkmarks can never disagree with the window's real UA.
fn browser_menu(app: &AppHandle) -> Result<Menu<tauri::Wry>, String> {
    let now = current_ua();
    let item = |id: &'static str, text: &'static str| {
        CheckMenuItem::with_id(app, id, text, true, now.id() == id, None::<&str>)
            .map_err(|e| e.to_string())
    };
    let desktop = item(UaId::Desktop.id(), "桌面")?;
    let android = item(UaId::Android.id(), "Chrome · Android")?;
    let iphone = item(UaId::Iphone.id(), "Safari · iPhone")?;
    let mobile = Submenu::new(app, "手机", true).map_err(|e| e.to_string())?;
    mobile.append(&android).map_err(|e| e.to_string())?;
    mobile.append(&iphone).map_err(|e| e.to_string())?;
    let menu = Menu::new(app).map_err(|e| e.to_string())?;
    menu.append(&desktop).map_err(|e| e.to_string())?;
    menu.append(&mobile).map_err(|e| e.to_string())?;
    crate::log(format!("[WEB UA] menu built for {}", now.label()));
    Ok(menu)
}

/// Walk the *live* menu and report whether the item with `id` is ticked. Only
/// this counts as evidence for U5: the state variable can claim anything, the
/// menu is what the user actually sees.
fn menu_checked(win: &WebviewWindow, id: &str) -> Option<bool> {
    let menu = win.menu()?;
    let items = menu.items().ok()?;
    for item in items {
        match item {
            MenuItemKind::Check(c) if c.id() == id => return c.is_checked().ok(),
            MenuItemKind::Submenu(sub) => {
                for child in sub.items().ok()? {
                    if let MenuItemKind::Check(c) = child {
                        if c.id() == id {
                            return c.is_checked().ok();
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn build_browser(app: &AppHandle, url: &Url, ua: UaId) -> Result<WebviewWindow, String> {
    let title = url.host_str().unwrap_or("web").to_string();
    build_window(app, "browser", &title, url, ua, true)
}

/// The one place a web window is built. The `browser` window passes
/// `with_menu: true` (R6); the AI windows (R9) pass `false`, so the UA menu
/// stays a property of `browser` and `switch_ua` keeps meaning what it says.
fn build_window(
    app: &AppHandle,
    label: &str,
    title: &str,
    url: &Url,
    ua: UaId,
    with_menu: bool,
) -> Result<WebviewWindow, String> {
    let (w, h) = ua.size();
    let mut builder = WebviewWindowBuilder::new(app, label, WebviewUrl::External(url.clone()))
        .title(title)
        // R1 decision (REQUIREMENTS §6): a real desktop window.
        .inner_size(w, h)
        .focused(true);
    if with_menu {
        builder = builder.menu(browser_menu(app)?);
    }
    if let Some(s) = ua.ua() {
        builder = builder.user_agent(s);
    }
    builder.build().map_err(|e| e.to_string())
}

/// R6: rebuild the browser window under a different UA. The UA is written at
/// creation time (wry `webview2/mod.rs:576` → `ICoreWebView2Settings2::SetUserAgent`,
/// which is **per webview**, not per environment), so switching means
/// destroy + rebuild: same label, same URL, same profile, same cookies.
pub fn switch_ua(app: &AppHandle, want: UaId) -> Result<(), String> {
    let url = validate(&load(app).url).map_err(|e| format!("还没有可用的网址：{e}"))?;
    if let Some(win) = app.get_webview_window("browser") {
        // destroy(), not close(): a close can be vetoed by the page (beforeunload)
        // or by the user, and a menu action has to be deterministic.
        win.destroy().map_err(|e| e.to_string())?;
        // The label stays reserved until the event loop has processed the
        // destroy; building straight away fails with "label already in use".
        let mut gone = false;
        for _ in 0..80 {
            if app.get_webview_window("browser").is_none() {
                gone = true;
                break;
            }
            nap(25);
        }
        if !gone {
            return Err("browser window did not go away".to_string());
        }
    }
    set_ua(want);
    build_browser(app, &url, want)?;
    let (visible, url_ok) = wait_browser(app, &url, "UA");
    crate::log(format!(
        "[WEB UA] switched to {} -> {url} visible={visible} url_ok={url_ok}",
        want.label()
    ));
    Ok(())
}

/// Registered exactly once from `setup()`. The rebuild runs on its own thread:
/// window creation round-trips through the event loop, and this callback *is*
/// the event loop - the same deadlock class as calling `cookies_for_url` there.
pub fn register_menu_handler(app: AppHandle) {
    let handle = app.clone();
    app.on_menu_event(move |_app, event| {
        let want = if event.id() == UaId::Desktop.id() {
            UaId::Desktop
        } else if event.id() == UaId::Android.id() {
            UaId::Android
        } else if event.id() == UaId::Iphone.id() {
            UaId::Iphone
        } else {
            return;
        };
        let handle = handle.clone();
        std::thread::spawn(move || {
            if let Err(e) = switch_ua(&handle, want) {
                crate::log(format!("[WEB UA] switch to {} failed: {e}", want.label()));
            }
        });
    });
}

/// R3: the `Cookie` request header for `url`, from whichever window is alive.
/// All windows read one profile, so the answer does not depend on which one.
pub fn cookie_header_for(app: &AppHandle, url: &str) -> Option<String> {
    let window = app
        .get_webview_window("browser")
        .or_else(|| app.get_webview_window("capsule"))
        .or_else(|| app.get_webview_window("panel"))?;
    cookie_header_from(&window, url)
}

/// Same as `cookie_header_for`, pinned to one window: the selftest compares the
/// browser and capsule answers to prove the profile really is shared (W5).
pub fn cookie_header_from(window: &WebviewWindow, url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    let cookies = window.cookies_for_url(parsed).ok()?;
    if cookies.is_empty() {
        return None;
    }
    Some(
        cookies
            .iter()
            .map(|c| format!("{}={}", c.name(), c.value()))
            .collect::<Vec<_>>()
            .join("; "),
    )
}

fn nap(ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Cookie pairs sorted, so two windows of the same profile compare equal even
/// when the store hands them back in a different order.
fn normalize(header: &Option<String>) -> Option<Vec<String>> {
    let h = header.as_ref()?;
    let mut parts: Vec<String> = h.split(';').map(|s| s.trim().to_string()).collect();
    parts.sort();
    Some(parts)
}

fn window_count(app: &AppHandle) -> usize {
    app.webview_windows().len()
}

fn close_browser(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("browser") {
        let _ = w.destroy();
    }
}

/// Poll `want` on the browser window until it is visible and on the target URL,
/// or the deadline passes. Page CONTENT is never asserted: a sandboxed or offline
/// machine must still be able to pass W3/W4. The URL is logged as it moves so a
/// stalled first navigation is visible rather than guessed at.
fn wait_browser(app: &AppHandle, want: &Url, label: &str) -> (bool, bool) {
    wait_window(app, "browser", want, label)
}

/// `wait_browser` for any label — the AI menu's seam (A3/A4/A5/A7) needs the same
/// polling on `ai-<key>`. Same deadline, same logging, same "never assert page
/// content" rule.
///
/// A window that is not there *yet* is not the same thing as one that is gone.
/// When the caller is the panel (A7), the window is built by an async round trip
/// — DOM click -> `invoke` -> Rust command -> `build_window` — so the first poll
/// legitimately runs before the window exists. Absence therefore keeps the loop
/// alive until the deadline; only the deadline decides. A window that really
/// vanished still fails, it just takes the full 12s to say so.
pub fn wait_window(app: &AppHandle, which: &str, want: &Url, label: &str) -> (bool, bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(12);
    let mut last_logged: Option<String> = None;
    let mut next_beat = std::time::Instant::now();
    let mut seen = false;
    let mut visible = false;
    let mut url_ok = false;
    loop {
        if let Some(win) = app.get_webview_window(which) {
            seen = true;
            visible = win.is_visible().unwrap_or(false);
            let url = win.url().map(|u| u.to_string()).unwrap_or_default();
            url_ok = win.url().map(|u| u == *want).unwrap_or(false);
            let now = std::time::Instant::now();
            if last_logged.as_deref() != Some(url.as_str()) || now >= next_beat {
                crate::log(format!("[{label}] poll: visible={visible} url={url}"));
                last_logged = Some(url);
                next_beat = now + std::time::Duration::from_secs(3);
            }
            if visible && url_ok {
                return (true, true);
            }
        }
        if std::time::Instant::now() > deadline {
            let last = app
                .get_webview_window(which)
                .and_then(|w| w.url().ok())
                .map(|u| u.to_string())
                .unwrap_or_else(|| {
                    if seen {
                        "<gone>".to_string()
                    } else {
                        "<never appeared>".to_string()
                    }
                });
            crate::log(format!(
                "[{label}] timeout after 12s: visible={visible} url={last} want={want}"
            ));
            return (visible, url_ok);
        }
        nap(100);
    }
}

/// ZT_WEB=1: W1–W6, then write the W8 probe cookie (phase A). Restores whatever
/// url was stored and closes the probe window, so the run leaves no residue.
pub fn selftest(app: AppHandle) {
    crate::log("---- WEB SELFTEST ----".to_string());
    let original = load(&app);
    let had_file = store_path(&app).map(|p| p.exists()).unwrap_or(false);

    close_browser(&app);
    nap(300);
    // W1/W2 need a clean slate: no stored url, no browser window.
    if let Some(path) = store_path(&app) {
        let _ = std::fs::remove_file(path);
    }

    // [W1] no stored url -> Err, and no window is created as a side effect.
    let r1 = open_web(app.clone());
    let no_url_err = r1.as_ref().err().map(|e| e.clone()).unwrap_or_default();
    let w1 = r1.is_err() && app.get_webview_window("browser").is_none();
    crate::log(format!(
        "[W1 VERDICT] {} - no stored url -> Err({no_url_err}), browser window created={}",
        if w1 { "PASS" } else { "FAIL" },
        app.get_webview_window("browser").is_some()
    ));

    // [W2] rejected input is never persisted and never opens a window.
    let mut w2 = true;
    for bad in [
        "javascript:alert(1)",
        "file:///C:/Windows/notepad.exe",
        "ftp://ftp.example.com/pub",
        "data:text/html,<h1>x</h1>",
        "https://",
        "   ",
    ] {
        match web_url_set(app.clone(), bad.to_string()) {
            Ok(v) => {
                w2 = false;
                crate::log(format!("[W2] REJECTED-BUT-ACCEPTED {bad:?} -> {v}"));
            }
            Err(e) => crate::log(format!("[W2] rejected {bad:?}: {e}")),
        }
    }
    let long = format!("https://example.com/{}", "a".repeat(2100));
    if web_url_set(app.clone(), long).is_ok() {
        w2 = false;
        crate::log("[W2] REJECTED-BUT-ACCEPTED an over-long url".to_string());
    }
    let untouched = web_url_get(app.clone()).is_empty()
        && !store_path(&app).map(|p| p.exists()).unwrap_or(false);
    let w2 = w2
        && untouched
        && app.get_webview_window("browser").is_none();
    crate::log(format!(
        "[W2 VERDICT] {} - bad urls rejected, nothing written={untouched}, no window",
        if w2 { "PASS" } else { "FAIL" }
    ));

    // [W3] a valid url opens a visible window already showing it.
    let target = "https://example.com/";
    let w3_set = web_url_set(app.clone(), target.to_string()).is_ok();
    let w3_open = open_web(app.clone());
    let (w3_vis, w3_url) = wait_browser(&app, &Url::parse(target).unwrap(), "W3");
    let w3 = w3_set && w3_open.is_ok() && w3_vis && w3_url;
    crate::log(format!(
        "[W3 VERDICT] {} - open(https://example.com) -> visible={w3_vis} url_matches={w3_url}",
        if w3 { "PASS" } else { "FAIL" }
    ));

    // [W4] the second open reuses the same window: same HWND, same window count.
    let hwnd1 = app
        .get_webview_window("browser")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize)
        .unwrap_or(0);
    let count_before = window_count(&app);
    let target2 = "https://example.org/docs?x=1";
    let w4_set = web_url_set(app.clone(), target2.to_string()).is_ok();
    let w4_open = open_web(app.clone());
    let count_after = window_count(&app);
    let hwnd2 = app
        .get_webview_window("browser")
        .and_then(|w| w.hwnd().ok())
        .map(|h| h.0 as isize)
        .unwrap_or(0);
    let (w4_vis, w4_url) = wait_browser(&app, &Url::parse(target2).unwrap(), "W4");
    let reused = hwnd1 != 0 && hwnd1 == hwnd2 && count_after == count_before;
    let w4 = w4_set && w4_open.is_ok() && reused && w4_vis && w4_url;
    crate::log(format!(
        "[W4 VERDICT] {} - hwnd {hwnd1} -> {hwnd2}, windows {count_before} -> {count_after}, url_matches={w4_url}",
        if w4 { "PASS" } else { "FAIL" }
    ));

    // [W5] HttpOnly-capable read, identical from two windows of one profile.
    let probe = Cookie::build(("zt_w5_probe", "1"))
        .domain(".example.com")
        .path("/")
        .max_age(CookieDuration::hours(1))
        .build();
    let browser = app.get_webview_window("browser");
    let capsule = app.get_webview_window("capsule");
    let mut set_ok = false;
    if let Some(w) = &browser {
        set_ok = w.set_cookie(probe).is_ok();
    }
    let header_browser = browser
        .as_ref()
        .and_then(|w| cookie_header_from(w, "https://example.com/"));
    let header_capsule = capsule
        .as_ref()
        .and_then(|w| cookie_header_from(w, "https://example.com/"));
    let elsewhere = browser
        .as_ref()
        .and_then(|w| cookie_header_from(w, "https://other.example/"));
    let has_probe = header_browser
        .as_deref()
        .map(|h| h.contains("zt_w5_probe=1"))
        .unwrap_or(false);
    // Cookie ORDER is not part of a Cookie header: WebView2 returns them in
    // store order, which legitimately differs per window, so compare as sets.
    let same_cookies = normalize(&header_browser) == normalize(&header_capsule);
    let w5 = set_ok
        && has_probe
        && header_browser.is_some()
        && same_cookies
        && elsewhere.is_none();
    crate::log(format!(
        "[W5 VERDICT] {} - set={set_ok} browser={header_browser:?} capsule={header_capsule:?} same_set={same_cookies} other_host={elsewhere:?}",
        if w5 { "PASS" } else { "FAIL" }
    ));

    // [W6] web.json on disk parses back to what the selftest just stored.
    let parsed = store_path(&app)
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<WebSettings>(&t).ok());
    let w6 = parsed
        .as_ref()
        .map(|p| p.url == target2)
        .unwrap_or(false);
    crate::log(format!(
        "[W6 VERDICT] {} - web.json round-trip = {:?}",
        if w6 { "PASS" } else { "FAIL" },
        parsed.as_ref().map(|p| p.url.as_str())
    ));

    // [U1]–[U5] the UA menu (R6): the browser window must be able to become a
    // phone without the rest of the app noticing. Runs after W6 and before the
    // W8 probe write, and leaves the window on the same url in desktop mode.
    let target_url = Url::parse(target2).expect("target2 is a literal url");
    let [u1, u2, u3, u4, u5] = ua_selftest(&app, &target_url);

    // [W8 phase A] a persistent (max-age) cookie that phase B must find after a
    // real process restart. `ZT_WEB=2` runs phase B. The handle has to be
    // fetched here: [U2] destroyed and rebuilt the window above.
    let session_probe = Cookie::build(("ztoolbox_probe", "1"))
        .domain(".example.com")
        .path("/")
        .max_age(CookieDuration::hours(48))
        .build();
    let browser_now = app.get_webview_window("browser");
    let mut probe_set = false;
    if let Some(w) = &browser_now {
        probe_set = w.set_cookie(session_probe).is_ok();
    }
    let probe_read = cookie_header_for(&app, "https://example.com/")
        .map(|h| h.contains("ztoolbox_probe=1"))
        .unwrap_or(false);
    crate::log(format!(
        "[W8 PHASE A] set={probe_set} readable_now={probe_read} - expect ZT_WEB=2 to read it back after restart"
    ));

    // Leave the machine as it was: no probe window, original url restored.
    close_browser(&app);
    if had_file {
        let _ = save(&app, &original);
    } else if let Some(path) = store_path(&app) {
        let _ = std::fs::remove_file(path);
    }

    let all = w1 && w2 && w3 && w4 && w5 && w6 && u1 && u2 && u3 && u4 && u5;
    crate::log(format!(
        "[WEB SELFTEST VERDICT] {} => W1={} W2={} W3={} W4={} W5={} W6={} U1={} U2={} U3={} U4={} U5={} (W8 phase B: ZT_WEB=2)",
        if all { "PASS" } else { "FAIL" },
        pass(w1),
        pass(w2),
        pass(w3),
        pass(w4),
        pass(w5),
        pass(w6),
        pass(u1),
        pass(u2),
        pass(u3),
        pass(u4),
        pass(u5)
    ));
}

/// [U1]–[U5] (docs/REQUIREMENTS.md §7): the `browser` window's mobile-UA menu.
///
/// The browser document itself is never asserted - only `navigator.userAgent`,
/// the geometry and the cookie store - so this passes offline. Every JS read
/// polls first, because a freshly rebuilt window is still loading its document.
fn ua_selftest(app: &AppHandle, target: &Url) -> [bool; 5] {
    crate::log("---- UA MENU SELFTEST (U1-U5) ----".to_string());
    let eval = |win: &WebviewWindow, js: &str| -> Option<String> {
        for _ in 0..24 {
            if let Some(raw) = crate::eval_string(win, js) {
                let s = raw.trim_matches('"').to_string();
                if !s.is_empty() && s != "null" && s != "undefined" {
                    return Some(s);
                }
            }
            nap(150);
        }
        None
    };
    let size_of = |win: &WebviewWindow| -> Option<(u32, u32)> {
        win.inner_size().ok().map(|s| (s.width, s.height))
    };
    // The menu bar may or may not be counted in `inner_size` depending on how
    // the frame is measured, so the height gets ±24px of room. The width is
    // exact, and the two bands (804..868 vs 876..924) never overlap, so a
    // wrong preset still cannot pass.
    let size_ok = |got: Option<(u32, u32)>, w: u32, h: u32| -> bool {
        match got {
            Some((gw, gh)) => gw == w && (gh as i64 - h as i64).abs() <= 24,
            None => false,
        }
    };

    let Some(browser) = app.get_webview_window("browser") else {
        crate::log("[U1 VERDICT] FAIL - no browser window to inspect".to_string());
        return [false; 5];
    };

    // [U1] the window really carries a native menu.
    let u1 = browser.menu().is_some();
    crate::log(format!(
        "[U1 VERDICT] {} - browser.window menu present = {}",
        pass(u1),
        browser.menu().is_some()
    ));

    let before = cookie_header_from(&browser, "https://example.com/");
    let count_before = window_count(app);

    // [U2] phone UA lands, on the same label, with the same window count.
    if let Err(e) = switch_ua(app, UaId::Android) {
        crate::log(format!("[U2] switch to Android failed: {e}"));
    }
    let (u2_vis, u2_url) = wait_browser(app, target, "U2");
    let phone = app.get_webview_window("browser");
    let ua_phone = phone.as_ref().and_then(|w| eval(w, "navigator.userAgent"));
    let label_ok = phone.as_ref().map(|w| w.label() == "browser").unwrap_or(false);
    let count_after = window_count(app);
    let phone_size = phone.as_ref().and_then(|w| size_of(w));
    let ua_phone_ok = ua_phone
        .as_deref()
        .map(|s| s.contains("Android") && s.contains("Mobile"))
        .unwrap_or(false);
    let u2 = u2_vis && u2_url && ua_phone_ok && label_ok && count_after == count_before && size_ok(phone_size, 390, 844);
    crate::log(format!(
        "[U2 VERDICT] {} - ua={ua_phone:?} label_ok={label_ok} windows {count_before}->{count_after} size={phone_size:?} url_ok={u2_url}",
        pass(u2)
    ));

    // [U3] the rebuild did not detach the profile: same cookies, same url.
    let after = phone
        .as_ref()
        .and_then(|w| cookie_header_from(w, "https://example.com/"));
    let url_now = phone.as_ref().and_then(|w| w.url().ok());
    let same_cookies = normalize(&before) == normalize(&after);
    let probe_kept = after
        .as_deref()
        .map(|h| h.contains("zt_w5_probe=1"))
        .unwrap_or(false);
    let u3 = url_now.as_ref() == Some(target) && same_cookies && probe_kept;
    crate::log(format!(
        "[U3 VERDICT] {} - url={url_now:?} same_cookie_set={same_cookies} probe_kept={probe_kept} cookies={after:?}",
        pass(u3)
    ));

    // [U4] the negative control: only the browser window may change. A mobile
    // UA here would mean the string went into the shared environment instead
    // of this one webview, and every window in the app would be a phone. A
    // panel that is not open simply cannot violate it, so only the capsule is
    // required to exist.
    let capsule_ua = app
        .get_webview_window("capsule")
        .and_then(|w| eval(&w, "navigator.userAgent"));
    let panel_ua = app
        .get_webview_window("panel")
        .and_then(|w| eval(&w, "navigator.userAgent"));
    let mobileish = |s: &Option<String>| {
        s.as_deref()
            .map(|s| s.contains("Mobile") || s.contains("Android"))
            .unwrap_or(false)
    };
    let capsule_mobile = mobileish(&capsule_ua);
    let panel_mobile = mobileish(&panel_ua);
    let u4 = capsule_ua.is_some() && !capsule_mobile && !panel_mobile;
    crate::log(format!(
        "[U4 VERDICT] {} - capsule_mobile={capsule_mobile} panel_mobile={panel_mobile} capsule_ua={capsule_ua:?}",
        pass(u4)
    ));

    // [U5] back to desktop: WebView2's own UA, geometry restored, checks moved.
    if let Err(e) = switch_ua(app, UaId::Desktop) {
        crate::log(format!("[U5] switch back to desktop failed: {e}"));
    }
    let (u5_vis, _) = wait_browser(app, target, "U5");
    let home = app.get_webview_window("browser");
    let ua_home = home.as_ref().and_then(|w| eval(w, "navigator.userAgent"));
    let ua_home_ok = ua_home
        .as_deref()
        .map(|s| !s.contains("Mobile") && !s.contains("Android"))
        .unwrap_or(false);
    let home_size = home.as_ref().and_then(|w| size_of(w));
    let checks = home.as_ref().map(|w| {
        (
            menu_checked(w, UaId::Desktop.id()),
            menu_checked(w, UaId::Android.id()),
            menu_checked(w, UaId::Iphone.id()),
        )
    });
    let checks_ok = checks == Some((Some(true), Some(false), Some(false)));
    let u5 = u5_vis
        && ua_home_ok
        && size_ok(home_size, 1280, 900)
        && checks_ok
        && current_ua() == UaId::Desktop;
    crate::log(format!(
        "[U5 VERDICT] {} - ua_desktop={ua_home:?} size={home_size:?} checks={checks:?} state={:?}",
        pass(u5),
        current_ua()
    ));

    [u1, u2, u3, u4, u5]
}

/// ZT_WEB=2: [W8] the probe cookie written by phase A must still be in the
/// profile after the process died and came back. That is R2's actual claim.
pub fn survival_check(app: AppHandle) {
    crate::log("---- WEB SURVIVAL CHECK (W8 phase B) ----".to_string());
    let window = app
        .get_webview_window("capsule")
        .or_else(|| app.get_webview_window("panel"));
    let Some(window) = window else {
        crate::log("[W8 VERDICT] FAIL - no window to read the profile cookie store from".to_string());
        return;
    };
    let cookies = match window.cookies() {
        Ok(c) => c,
        Err(e) => {
            crate::log(format!("[W8 VERDICT] FAIL - cookies() errored: {e}"));
            return;
        }
    };
    let survived = cookies
        .iter()
        .any(|c| c.name() == "ztoolbox_probe" && c.value() == "1");
    let names: Vec<&str> = cookies.iter().map(|c| c.name()).collect();
    crate::log(format!(
        "[W8 VERDICT] {} - ztoolbox_probe={} after restart, {} cookies in profile: {names:?}",
        if survived { "PASS" } else { "FAIL" },
        if survived { "present" } else { "MISSING" },
        cookies.len()
    ));
}

fn pass(ok: bool) -> &'static str {
    if ok {
        "PASS"
    } else {
        "FAIL"
    }
}
