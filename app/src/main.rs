//! ztoolbox — phase 1: floating capsule skeleton.
//!
//! Goal: prove the minimal loop works, and answer one open question that decides
//! the architecture of every badge update in this project:
//!
//!   **Is a front-end `setInterval(1000)` throttled while the capsule window is
//!   unfocused?** The capsule is unfocused ~99% of the time. If the browser
//!   throttles unfocused timers, every metric refresh must be pushed from Rust.
//!
//! So this binary does both things at once and compares them:
//!   - Rust pushes `metrics` every second (the candidate authoritative path)
//!   - the front-end independently measures its own 1s timer and reports back
//!
//! It also re-verifies, programmatically, the two properties the AppBar route
//! failed: the capsule must NOT reserve work-area space, and it must really be
//! painted on screen.
//!
//! All Win32 access is raw FFI, so the only dependencies are tauri + serde.

#![allow(non_snake_case, non_camel_case_types, dead_code)]
// Desktop app: GUI subsystem so double-click / Run never allocates a console
// window (PE Subsystem=3/CUI was the black window on startup). Debug too —
// self-tests still capture stdout via pipe redirect; ZT_LOG file still works.
#![windows_subsystem = "windows"]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};

mod raytoken;
mod favorites;
mod todos;
mod daily;
mod calendar;
mod timer;
mod appearance;
mod opencode;
mod web;
mod ai;
mod traffic;

// ---------------------------------------------------------------- win32 types

type HWND = isize;
type HDC = isize;
type BOOL = i32;
type DWORD = u32;
type UINT = u32;
type WPARAM = usize;
type LPARAM = isize;
type LRESULT = isize;
type ULONGLONG = u64;
type COLORREF = u32;

// ------------------------------------------------------------- win32 constants

const SPI_GETWORKAREA: UINT = 0x0030;
const WM_NCLBUTTONDOWN: UINT = 0x00A1;
const HTCAPTION: WPARAM = 2;
const CLR_INVALID: COLORREF = 0xFFFF_FFFF;

/// `MonitorFromRect/Window` - fall back to the monitor nearest the rect. The
/// capsule can live on any display, so "nearest" is always the right answer.
const MONITOR_DEFAULTTONEAREST: u32 = 0x0000_0002;
/// `DwmGetWindowAttribute` - visible bounds, i.e. `GetWindowRect` minus the
/// hidden non-client border (§七 #14E).
const DWMWA_EXTENDED_FRAME_BOUNDS: u32 = 9;

const SM_CXMINTRACK: i32 = 34;
const SM_CYMINTRACK: i32 = 35;

const SWP_NOACTIVATE: UINT = 0x0010;
const SWP_NOZORDER: UINT = 0x0004;
const SWP_NOMOVE: UINT = 0x0002;
const SWP_NOSIZE: UINT = 0x0001;
const SWP_SHOWWINDOW: UINT = 0x0040;
const SWP_HIDEWINDOW: UINT = 0x0080;

const MOUSEEVENTF_LEFTDOWN: DWORD = 0x0002;
const MOUSEEVENTF_LEFTUP: DWORD = 0x0004;

/// Target capsule size in **logical** pixels (vertical / idle).
/// Physical = logical × window scale_factor (PLAN 纪律 6). At 100% these equal
/// the physical size; at 175% (DpiValue=3) setup's LogicalSize yields 98×333.
const CAPSULE_W: i32 = 56;
const CAPSULE_H: i32 = 190;
/// Horizontal shape while a countdown owns the capsule (width x height swapped).
const CAPSULE_TIMER_W: i32 = 160;
const CAPSULE_TIMER_H: i32 = 48;

/// Physical pixel size for a logical capsule dimension at the live scale factor.
fn phys_len(logical: i32, scale: f64) -> i32 {
    (logical as f64 * scale).round() as i32
}

/// Capsule physical (w, h) for a logical pair, from the live window scale.
fn capsule_phys(app: &AppHandle, logical_w: i32, logical_h: i32) -> (i32, i32) {
    let scale = app
        .get_webview_window("capsule")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    (phys_len(logical_w, scale), phys_len(logical_h, scale))
}

const GWL_EXSTYLE: i32 = -20;
const WS_EX_NOACTIVATE: isize = 0x0800_0000;
const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
/// `GetAncestor` - the root top-level window an hwnd belongs to, so a popup
/// (native `<select>` list, WebView2 tooltip) resolves back to its owner.
const GA_ROOT: UINT = 2;

const HWND_TOPMOST: HWND = -1;

/// Gradient capsule centre (`#121826` from ui/index.html mid-stop), as COLORREF
/// (0x00BBGGRR). Phase-1 solid `#1b1e24` (27,30,36) is superseded by #7.
const EXPECTED_BG: COLORREF = 0x0026_1812;
/// #121826 mid-stop vs screen sample: DWM at 175% pushed blue +15 (text-shadow
/// glow + composition); 18 keeps a real match while ignoring glow bleed.
const COLOR_TOLERANCE: i32 = 18;
/// Panel content centre after #7 dark theme (`#0d1117`).
const EXPECTED_PANEL_R: i32 = 13;
const EXPECTED_PANEL_G: i32 = 17;
const EXPECTED_PANEL_B: i32 = 23;

// --------------------------------------------------------------- probe config

const TICK_MS: u64 = 1000;
const SELFTEST_AT_TICK: u32 = 10;
const DEFAULT_EXIT_AT_TICK: u32 = 16;

// -------------------------------------------------------------- win32 structs

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
struct RECT {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FILETIME {
    dwLowDateTime: DWORD,
    dwHighDateTime: DWORD,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct POINT {
    x: i32,
    y: i32,
}

/// `GetMonitorInfoW` out-param: monitor + work rect + flags (`cbSize` must be
/// filled in by the caller, hence the manual `Default` below).
#[repr(C)]
#[derive(Clone, Copy)]
struct MONITORINFO {
    cbSize: DWORD,
    rcMonitor: RECT,
    rcWork: RECT,
    dwFlags: DWORD,
}

impl Default for MONITORINFO {
    fn default() -> Self {
        MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as DWORD,
            rcMonitor: RECT::default(),
            rcWork: RECT::default(),
            dwFlags: 0,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MEMORYSTATUSEX {
    dwLength: DWORD,
    dwMemoryLoad: DWORD,
    ullTotalPhys: ULONGLONG,
    ullAvailPhys: ULONGLONG,
    ullTotalPageFile: ULONGLONG,
    ullAvailPageFile: ULONGLONG,
    ullTotalVirtual: ULONGLONG,
    ullAvailVirtual: ULONGLONG,
    ullAvailExtendedVirtual: ULONGLONG,
}

// --------------------------------------------------------------- win32 imports

#[link(name = "user32")]
extern "system" {
    fn ReleaseCapture() -> BOOL;
    fn SendMessageW(hwnd: HWND, msg: UINT, wparam: WPARAM, lparam: LPARAM) -> LRESULT;
    fn SystemParametersInfoW(
        uiAction: UINT,
        uiParam: UINT,
        pvParam: *mut c_void,
        fWinIni: UINT,
    ) -> BOOL;
    fn GetWindowRect(hwnd: HWND, lpRect: *mut RECT) -> BOOL;
    fn SetWindowPos(
        hwnd: HWND,
        hwndInsertAfter: HWND,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        uFlags: UINT,
    ) -> BOOL;
    fn GetSystemMetrics(nIndex: i32) -> i32;
    fn GetCursorPos(lpPoint: *mut POINT) -> BOOL;
    fn WindowFromPoint(Point: POINT) -> HWND;
    fn GetAncestor(hwnd: HWND, gaFlags: UINT) -> HWND;
    fn SetCursorPos(x: i32, y: i32) -> BOOL;
    fn mouse_event(dwFlags: DWORD, dx: DWORD, dy: DWORD, dwData: DWORD, dwExtraInfo: usize);
    fn GetDesktopWindow() -> HWND;
    fn SetForegroundWindow(hwnd: HWND) -> BOOL;
    fn GetForegroundWindow() -> HWND;
    fn IsWindowVisible(hwnd: HWND) -> BOOL;
    fn GetDC(hwnd: HWND) -> HDC;
    fn ReleaseDC(hwnd: HWND, hdc: HDC) -> i32;
    fn SetWindowLongPtrW(hwnd: HWND, nIndex: i32, dwNewLong: isize) -> isize;
    fn MonitorFromRect(lprc: *const RECT, dwFlags: u32) -> isize;
    fn MonitorFromWindow(hwnd: HWND, dwFlags: u32) -> HWND;
    fn GetMonitorInfoW(hMonitor: isize, lpmi: *mut MONITORINFO) -> BOOL;
}

// `DWMWA_EXTENDED_FRAME_BOUNDS` returns the *visible* window rect, i.e.
// `GetWindowRect` minus the invisible resize border DWM keeps for hit-testing.
#[link(name = "dwmapi")]
extern "system" {
    fn DwmGetWindowAttribute(
        hwnd: HWND,
        dwAttribute: DWORD,
        pvAttribute: *mut c_void,
        cbAttribute: DWORD,
    ) -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn GetPixel(hdc: HDC, x: i32, y: i32) -> COLORREF;
}

#[link(name = "kernel32")]
extern "system" {
    fn GetSystemTimes(
        lpIdleTime: *mut FILETIME,
        lpKernelTime: *mut FILETIME,
        lpUserTime: *mut FILETIME,
    ) -> BOOL;
    fn GlobalMemoryStatusEx(lpBuffer: *mut MEMORYSTATUSEX) -> BOOL;
}

// System sound for timer completion. `SND_ALIAS` resolves "SystemExclamation"
// through the registry so we ship no audio assets.
#[link(name = "winmm")]
extern "system" {
    fn PlaySoundW(pszSound: *const u16, hmod: isize, fdwAction: DWORD) -> BOOL;
}

const SND_ALIAS: DWORD = 0x0001_0000;
const SND_ASYNC: DWORD = 0x0000_0001;
const SND_NODEFAULT: DWORD = 0x0000_0002;

// ------------------------------------------------------------------- payloads

#[derive(Clone, Serialize)]
struct Metrics {
    cpu: u32,
    mem: u32,
    mem_used_mb: u64,
    mem_total_mb: u64,
    /// Capsule row 1: CPU ("12%").
    cpu_label: String,
    /// Capsule row 2: memory percent ("48%").
    mem_label: String,
    /// Capsule row 3: used memory ("15.3G").
    used_label: String,
    // /// Capsule row 1: today's token total with its unit ("143.76M").
    // tokens: Option<String>,
    // /// Capsule row 2: today's request count ("1.3K").
    // requests: Option<String>,
    // /// Capsule row 3: today's cost ("¥59.1").
    // cost: Option<String>,
    /// Full detail for the panel. None until the first fetch resolves.
    /// (API temporarily disabled: poller not spawned, so this stays None.)
    spend: Option<raytoken::SpendInfo>,
    /// OpenCode Go 5h/weekly/monthly windows. None until the first fetch.
    go: Option<opencode::GoUsage>,
    /// "system" (CPU/mem/used) or "opencode" (5h/week/month %).
    capsule_source: String,
    /// Countdown view for the capsule / panel. None (absent) when idle.
    timer: Option<timer::TimerView>,
    /// Global NIC speed, labels already formatted Rust-side (G3).
    /// `None` = warm-up (first second) → the capsule shows "—".
    net: Option<(String, String)>,
}

#[derive(Clone, Default)]
struct Heartbeat {
    gaps: Vec<f64>,
    received: u32,
    hidden: bool,
    focused: bool,
    nominal: f64,
    reports: u32,
}

// ---------------------------------------------------------------------- state

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());
static HEARTBEAT: Mutex<Option<Heartbeat>> = Mutex::new(None);
static EMITTED: AtomicU32 = AtomicU32::new(0);
static BOOTED: AtomicU32 = AtomicU32::new(0);
static CLICKS: AtomicU32 = AtomicU32::new(0);
static MOUSEDOWNS: AtomicU32 = AtomicU32::new(0);
static MOVES: AtomicU32 = AtomicU32::new(0);
/// Every `start_drag` call, so [P8] can prove that clicking the titlebar 📌/🌐
/// buttons never enters the Win32 drag loop (their mousedown is excluded).
static DRAG_REQ: AtomicU32 = AtomicU32::new(0);
static LAST_POS: Mutex<(i32, i32)> = Mutex::new((0, 0));

/// N5: what the capsule actually painted for the net speed row, as reported by its
/// own DOM. "Rust sent a speed" and "the capsule shows a speed" are different
/// claims; this is the second one, arriving from the front-end on change only.
static LAST_NET: Mutex<Option<String>> = Mutex::new(None);

#[tauri::command]
fn report_net(text: String) {
    if let Ok(mut slot) = LAST_NET.lock() {
        *slot = Some(text.clone());
    }
    log(format!("[NET ROWS] {text}"));
}

/// Counts successful panel builds, so the automated test can prove the panel was
/// actually created even if it later gets toggled closed.
static PANEL_OPENED: AtomicU32 = AtomicU32::new(0);

/// When the blur rule last hid the panel. A capsule click arriving inside
/// `PANEL_HIDDEN_TTL` of this moment is the click that caused the blur, so
/// `toggle_panel_inner` must CLOSE instead of reopening it (§七 #15).
static PANEL_HIDDEN_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Bumped on every open (build *and* reopen), so a blur watcher from an earlier
/// generation knows its window is no longer its own and exits (§七 #15).
static PANEL_GEN: AtomicU32 = AtomicU32::new(0);

/// Set by the panel's first `Focused(true)`, and cleared on every open: the blur
/// watcher only dismisses a panel that has actually held focus (§七 #15).
static PANEL_ARMED: AtomicBool = AtomicBool::new(false);

/// The 📌 pin (R4). While true the blur watcher skips its hide, so focus loss
/// leaves the panel up; only ✕ or a capsule click closes it. Deliberately NOT
/// persisted (REQUIREMENTS §6): a fresh window is always unpinned, and the build
/// branch below resets it.
static PANEL_PINNED: AtomicBool = AtomicBool::new(false);

/// Set on every Moved event; the background tick drains it, so a drag that emits
/// hundreds of moves results in one write rather than hundreds.
static POS_DIRTY: AtomicBool = AtomicBool::new(false);

/// Counts metric frames the PANEL reported receiving. The capsule's equivalent is
/// `HEARTBEAT`; this one proves the panel is fed by the same push.
static PANEL_METRICS: AtomicU32 = AtomicU32::new(0);
static PANEL_LAST: Mutex<Option<(u32, u32, u64, u64)>> = Mutex::new(None);

/// The capsule reports the rows it actually painted, joined by "|". Same purpose
/// as `PANEL_METRICS`: it proves the fetched numbers reached the UI, not merely
/// that the fetch returned.
static CAPSULE_ROWS: Mutex<Option<String>> = Mutex::new(None);

/// The widest value the capsule actually laid out, plus the capsule's inner width.
/// This answers a question no string comparison can: does the text FIT?
static CAPSULE_GEOM: Mutex<Option<(i32, f64, String)>> = Mutex::new(None);

/// The three labels Rust last pushed for the capsule (cpu|mem|used). T7 compares
/// this against what the capsule reports it painted.
static LAST_LABELS: Mutex<Option<(String, String, String)>> = Mutex::new(None);

/// Pre-created toast window (timer done). Created once in setup, hidden; only
/// show/hide thereafter — creating on demand steals focus (see PLAN 二·补二 #3).
static TOAST_HWND: Mutex<Option<isize>> = Mutex::new(None);

/// Last metrics snapshot so command-side pushes (timer start/stop) can re-emit
/// without waiting for the next 1s tick.
static LAST_METRICS: Mutex<Option<Metrics>> = Mutex::new(None);

/// Elapsed-milliseconds prefix. Synthetic-input tests are timing sensitive, and
/// "which stage did this event actually belong to" is only answerable with
/// timestamps - without them a late arrival and an extra event look identical.
static BOOT_AT: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn log(line: impl AsRef<str>) {
    let t = BOOT_AT
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_millis();
    let line = format!("[{t:>6}ms] {}", line.as_ref());
    // GUI subsystem: stdout may be an invalid handle when not redirected.
    // println! would panic; ignore the write error (memory buffer + flush_log
    // at exit still carry the lines, and pipe redirect still captures them).
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{line}");
    if let Ok(mut v) = LOG.lock() {
        v.push(line);
    }
}

fn log_path() -> String {
    std::env::var("ZT_LOG").unwrap_or_else(|_| "phase1-capsule.log".to_string())
}

fn flush_log() {
    let body = LOG
        .lock()
        .map(|v| v.join("\n"))
        .unwrap_or_else(|_| "<log poisoned>".to_string());
    let _ = std::fs::write(log_path(), format!("{body}\n"));
}

// ------------------------------------------------------ timer shape / notify

/// Build a Metrics payload from the last tick's labels + current timer view.
fn build_metrics(_app: &AppHandle) -> Option<Metrics> {
    let labels = LAST_LABELS.lock().ok().and_then(|s| s.clone())?;
    let spend = raytoken::current();
    let go = opencode::current();
    let capsule_source = opencode::settings().capsule_source;
    let v = timer::view();
    let timer = if v.active { Some(v) } else { None };
    let (cpu_label, mem_label, used_label) = labels;
    let cpu = cpu_label.trim_end_matches('%').parse().unwrap_or(0);
    let mem = mem_label.trim_end_matches('%').parse().unwrap_or(0);
    let used_mb = used_label
        .trim_end_matches('G')
        .parse::<f64>()
        .map(|g| (g * 1024.0) as u64)
        .unwrap_or(0);
    // mem_total is only for the panel bars; re-read is cheap enough on the
    // rare command-side push. The 1s tick still carries the fresh value.
    let (_, _, total_mb) = mem_stats();
    Some(Metrics {
        cpu,
        mem,
        mem_used_mb: used_mb,
        mem_total_mb: total_mb,
        cpu_label,
        mem_label,
        used_label,
        spend,
        go,
        capsule_source,
        timer,
        net: traffic::snapshot(),
    })
}

/// Immediate metrics push (timer command side-effects). No-ops until the first
/// background tick has produced labels.
pub(crate) fn push_metrics_now(app: &AppHandle) {
    if let Some(m) = build_metrics(app) {
        if let Ok(mut slot) = LAST_METRICS.lock() {
            *slot = Some(m.clone());
        }
        if let Err(e) = app.emit("metrics", m) {
            log(format!("[WARN] push_metrics_now failed: {e}"));
        }
    }
}

fn capsule_center(app: &AppHandle) -> (i32, i32) {
    if let Some(win) = app.get_webview_window("capsule") {
        if let Ok(h) = win.hwnd() {
            let mut r = RECT::default();
            unsafe { GetWindowRect(h.0 as isize, &mut r) };
            if r.right > r.left {
                return ((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            }
        }
    }
    (0, 0)
}

/// Notify timer completion: system sound + pre-created toast (no focus steal).
pub(crate) fn notify_timer_done(app: &AppHandle) {
    let name: Vec<u16> = "SystemExclamation"
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        PlaySoundW(name.as_ptr(), 0, SND_ALIAS | SND_ASYNC | SND_NODEFAULT);
    }

    let hwnd = TOAST_HWND.lock().ok().and_then(|s| *s);
    match hwnd {
        Some(h) if h != 0 => {
            let (cx, cy) = capsule_center(app);
            let tw = 260;
            let th = 90;
            let mut x = cx - tw / 2;
            let mut y = cy - th - 12;
            // Clamp against the capsule's own monitor: a primary-only work area
            // shoved the toast back to the main screen when the capsule was on a
            // second display (§七 #14A).
            let wa = monitor_work_area(&RECT {
                left: cx,
                top: cy,
                right: cx + 1,
                bottom: cy + 1,
            });
            if x + tw > wa.right {
                x = wa.right - tw;
            }
            if x < wa.left {
                x = wa.left;
            }
            if y < wa.top {
                y = cy + 24;
            }
            unsafe {
                SetWindowPos(h, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_NOACTIVATE);
                SetWindowPos(
                    h,
                    0,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
            log(format!("[TIMER] toast shown at ({x},{y}) hwnd={h}"));
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                if let Some(h) = TOAST_HWND.lock().ok().and_then(|s| *s) {
                    unsafe {
                        SetWindowPos(
                            h,
                            0,
                            0,
                            0,
                            0,
                            0,
                            SWP_NOMOVE
                                | SWP_NOSIZE
                                | SWP_NOZORDER
                                | SWP_NOACTIVATE
                                | SWP_HIDEWINDOW,
                        );
                    }
                }
            });
        }
        _ => log("[TIMER] toast hwnd missing - sound only".to_string()),
    }
}

/// Swap the capsule between vertical (56x190) and horizontal timer (160x48).
/// Keeps the geometric centre, then clamps the new rect into the work area of
/// the monitor the capsule is on.
/// Uses SetWindowPos (size+position atomically) — not set_size — so the
/// SM_CXMINTRACK creation clamp cannot apply.
pub(crate) fn set_capsule_shape(app: &AppHandle, horizontal: bool) {
    let already = timer::is_horizontal();
    if already == horizontal {
        return;
    }
    let Some(win) = app.get_webview_window("capsule") else {
        return;
    };
    let Ok(h) = win.hwnd() else { return };
    let hwnd = h.0 as isize;

    let scale = win.scale_factor().unwrap_or(1.0);
    let (new_w, new_h) = if horizontal {
        (phys_len(CAPSULE_TIMER_W, scale), phys_len(CAPSULE_TIMER_H, scale))
    } else {
        (phys_len(CAPSULE_W, scale), phys_len(CAPSULE_H, scale))
    };

    let mut r = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut r) };
    let cx = (r.left + r.right) / 2;
    let cy = (r.top + r.bottom) / 2;

    let mut x = cx - new_w / 2;
    let mut y = cy - new_h / 2;
    // Clamp into the work area of the monitor the capsule is on - the primary-
    // only answer used before dragged the capsule back to the main screen every
    // time a countdown started on a second display (§七 #14A).
    let wa = monitor_work_area(&r);
    if x + new_w > wa.right {
        x = wa.right - new_w;
    }
    if y + new_h > wa.bottom {
        y = wa.bottom - new_h;
    }
    if x < wa.left {
        x = wa.left;
    }
    if y < wa.top {
        y = wa.top;
    }

    let ok = unsafe { SetWindowPos(hwnd, 0, x, y, new_w, new_h, SWP_NOACTIVATE | SWP_NOZORDER) };
    timer::mark_horizontal(horizontal);
    let shape = if horizontal { "horizontal" } else { "vertical" };
    log(format!(
        "[TIMER SHAPE] {shape} -> {new_w}x{new_h} at ({x},{y}) center=({cx},{cy}) SetWindowPos={ok}"
    ));
    follow_panel(app);
    if let Ok(mut p) = LAST_POS.lock() {
        *p = (x, y);
    }
    POS_DIRTY.store(true, Ordering::SeqCst);
}

// ------------------------------------------------------------------ metrics

fn filetime_u64(ft: &FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
}

fn cpu_times() -> (u64, u64) {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetSystemTimes(&mut idle, &mut kernel, &mut user);
    }
    // kernel time INCLUDES idle time, so total = kernel + user.
    let idle_t = filetime_u64(&idle);
    let total = filetime_u64(&kernel) + filetime_u64(&user);
    (idle_t, total)
}

fn cpu_percent(prev: (u64, u64), now: (u64, u64)) -> u32 {
    let d_idle = now.0.saturating_sub(prev.0) as f64;
    let d_total = now.1.saturating_sub(prev.1) as f64;
    if d_total <= 0.0 {
        return 0;
    }
    let busy = (d_total - d_idle).max(0.0);
    ((busy / d_total) * 100.0).round().clamp(0.0, 100.0) as u32
}

/// Physical memory as (load percent, used MiB, total MiB). The byte counts are
/// what let the panel show real numbers instead of only a percentage.
fn mem_stats() -> (u32, u64, u64) {
    let mut ms = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as DWORD,
        ..Default::default()
    };
    unsafe {
        if GlobalMemoryStatusEx(&mut ms) == 0 {
            return (0, 0, 0);
        }
    }
    const MIB: u64 = 1024 * 1024;
    let used = (ms.ullTotalPhys.saturating_sub(ms.ullAvailPhys)) / MIB;
    (ms.dwMemoryLoad, used, ms.ullTotalPhys / MIB)
}

fn work_area() -> RECT {
    let mut r = RECT::default();
    unsafe {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut c_void, 0);
    }
    r
}

/// Work area of the monitor **nearest `r`**.
///
/// `work_area()` answers with the primary monitor only (`SPI_GETWORKAREA`), so
/// on a capsule dragged to a second display it anchored the panel, the toast and
/// the horizontal shape clamp back onto the main screen (§七 #14A). Falls back to
/// `work_area()` when the monitor query fails.
fn monitor_work_area(r: &RECT) -> RECT {
    let h = unsafe { MonitorFromRect(r, MONITOR_DEFAULTTONEAREST) };
    if h != 0 {
        let mut mi = MONITORINFO::default();
        if unsafe { GetMonitorInfoW(h, &mut mi) } != 0 && mi.rcWork.right > mi.rcWork.left {
            return mi.rcWork;
        }
    }
    work_area()
}

fn rect_str(r: &RECT) -> String {
    format!(
        "L{} T{} R{} B{} ({}x{})",
        r.left,
        r.top,
        r.right,
        r.bottom,
        r.right - r.left,
        r.bottom - r.top
    )
}

// --------------------------------------------------- autostart (registry Run)

// `tauri-plugin-autostart` is absent from the offline cargo cache, so autostart
// is a direct registry write.
//
// HKEY_CURRENT_USER must be the SIGN-EXTENDED value. On 64-bit it is
// `-2147483647i32 as isize` (0xFFFFFFFF80000001), verified against the local
// `windows` crate source; using the bare 0x80000001 fails at runtime.
const HKEY_CURRENT_USER: isize = -2147483647i32 as isize;
const KEY_QUERY_VALUE: u32 = 0x0001;
const KEY_SET_VALUE: u32 = 0x0002;
const REG_SZ: u32 = 1;
const ERROR_SUCCESS: i32 = 0;
const ERROR_FILE_NOT_FOUND: i32 = 2;

const AUTOSTART_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const AUTOSTART_VALUE: &str = "ztoolbox";

#[link(name = "advapi32")]
extern "system" {
    fn RegOpenKeyExW(
        hKey: isize,
        lpSubKey: *const u16,
        ulOptions: u32,
        samDesired: u32,
        phkResult: *mut isize,
    ) -> i32;
    fn RegCreateKeyExW(
        hKey: isize,
        lpSubKey: *const u16,
        Reserved: u32,
        lpClass: *const u16,
        dwOptions: u32,
        samDesired: u32,
        lpSecurityAttributes: *const c_void,
        phkResult: *mut isize,
        lpdwDisposition: *mut u32,
    ) -> i32;
    fn RegSetValueExW(
        hKey: isize,
        lpValueName: *const u16,
        Reserved: u32,
        dwType: u32,
        lpData: *const u8,
        cbData: u32,
    ) -> i32;
    fn RegQueryValueExW(
        hKey: isize,
        lpValueName: *const u16,
        lpReserved: *mut u32,
        lpType: *mut u32,
        lpData: *mut u8,
        lpcbData: *mut u32,
    ) -> i32;
    fn RegDeleteValueW(hKey: isize, lpValueName: *const u16) -> i32;
    fn RegCloseKey(hKey: isize) -> i32;
}

fn reg_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The command line Windows runs at logon. Quoted, because the path may contain
/// spaces.
fn autostart_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    Ok(format!("\"{}\"", exe.display()))
}

fn autostart_is_enabled() -> bool {
    unsafe {
        let mut hkey: isize = 0;
        let sub = reg_wide(AUTOSTART_KEY);
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            KEY_QUERY_VALUE,
            &mut hkey,
        ) != ERROR_SUCCESS
        {
            return false;
        }
        let name = reg_wide(AUTOSTART_VALUE);
        let mut buf = [0u8; 2048];
        let mut len = buf.len() as u32;
        let status = RegQueryValueExW(
            hkey,
            name.as_ptr(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            buf.as_mut_ptr(),
            &mut len,
        );
        RegCloseKey(hkey);
        status == ERROR_SUCCESS
    }
}

fn autostart_set(enabled: bool) -> Result<(), String> {
    let cmd = autostart_command()?;
    unsafe {
        let mut hkey: isize = 0;
        let sub = reg_wide(AUTOSTART_KEY);
        let rc = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            sub.as_ptr(),
            0,
            std::ptr::null(),
            0,
            KEY_SET_VALUE | KEY_QUERY_VALUE,
            std::ptr::null(),
            &mut hkey,
            std::ptr::null_mut(),
        );
        if rc != ERROR_SUCCESS {
            return Err(format!("RegCreateKeyExW failed 0x{rc:08X}"));
        }

        let name = reg_wide(AUTOSTART_VALUE);
        let rc = if enabled {
            let data: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            RegSetValueExW(
                hkey,
                name.as_ptr(),
                0,
                REG_SZ,
                data.as_ptr() as *const u8,
                (data.len() * 2) as u32,
            )
        } else {
            RegDeleteValueW(hkey, name.as_ptr())
        };
        RegCloseKey(hkey);

        // Deleting a value that was never there is success for our purposes.
        if rc == ERROR_SUCCESS || (rc == ERROR_FILE_NOT_FOUND && !enabled) {
            Ok(())
        } else {
            Err(format!("registry write failed 0x{rc:08X}"))
        }
    }
}

// ----------------------------------------------------------------- tray icon

fn toggle_capsule(app: &AppHandle) {
    let Some(win) = app.get_webview_window("capsule") else {
        log("[CAPSULE] window missing".to_string());
        return;
    };
    match win.is_visible() {
        Ok(true) => {
            let _ = win.hide();
            log("[CAPSULE] hidden from the tray".to_string());
        }
        Ok(false) => {
            let _ = win.show();
            log("[CAPSULE] shown from the tray".to_string());
        }
        Err(e) => log(format!("[CAPSULE] visibility query failed: {e}")),
    }
}

fn setup_tray(app: &AppHandle) -> Result<(), String> {
    use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
    use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or("no window icon available")?;

    let open = MenuItem::with_id(app, "open_panel", "打开面板", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let toggle = MenuItem::with_id(app, "toggle_capsule", "显示 / 隐藏胶囊", true, None::<&str>)
        .map_err(|e| e.to_string())?;
    let auto = CheckMenuItem::with_id(
        app,
        "autostart",
        "开机自启",
        true,
        autostart_is_enabled(),
        None::<&str>,
    )
    .map_err(|e| e.to_string())?;
    let sep = PredefinedMenuItem::separator(app).map_err(|e| e.to_string())?;
    let quit = MenuItem::with_id(app, "quit", "退出 ztoolbox", true, None::<&str>)
        .map_err(|e| e.to_string())?;

    let menu = Menu::with_items(app, &[&open, &toggle, &sep, &auto, &quit])
        .map_err(|e| e.to_string())?;

    // The check state lives in the native menu, so the handler needs its own
    // handle to update it after a successful registry write.
    let auto_for_handler = auto.clone();

    let tray = TrayIconBuilder::new()
        .icon(icon)
        .tooltip("ztoolbox")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(move |app, event| match event.id().as_ref() {
            "open_panel" => toggle_panel(app),
            "toggle_capsule" => toggle_capsule(app),
            "autostart" => {
                let want = !autostart_is_enabled();
                match autostart_set(want) {
                    Ok(()) => {
                        let _ = auto_for_handler.set_checked(want);
                        log(format!("[AUTOSTART] toggled -> {want}"));
                    }
                    Err(e) => log(format!("[AUTOSTART] toggle failed: {e}")),
                }
            }
            "quit" => {
                log("[TRAY] quit requested".to_string());
                flush_log();
                app.exit(0);
            }
            other => log(format!("[TRAY] unhandled menu id {other}")),
        })
        .on_tray_icon_event(|tray, event| {
            // Left click on the icon opens the panel; the menu stays on right click.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                toggle_panel(tray.app_handle());
            }
        })
        .build(app)
        .map_err(|e| e.to_string())?;

    // `TrayIcon` is reference-counted and the icon is REMOVED when the last
    // instance drops (tauri src/tray/mod.rs:394). Handing it to the app's state
    // is what keeps it on screen for the process lifetime; a local binding would
    // make the icon vanish as soon as this function returns.
    let probe = tray.clone();
    app.manage(tray);

    // Evidence that the OS really holds the icon - "build() returned Ok" only
    // proves the handle was constructed, not that the icon still exists later.
    // A rect query after the initial churn settles only answers if the shell
    // really has it in the notification area.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        match probe.rect() {
            Ok(Some(r)) => log(format!("[TRAY] icon alive: {r:?}")),
            Ok(None) => log("[TRAY] icon handle exists but the shell reports no rect".to_string()),
            Err(e) => log(format!("[TRAY] rect query failed: {e}")),
        }
    });

    Ok(())
}

// -------------------------------------------------------------------- panel

/// Requested panel size (logical px). 380x560 was too small to read, so it went
/// to 440x680 on 2026-09-28 (§七 #15); the measured window is ~16px wider and
/// ~9px taller than the request because of the invisible DWM border.
const PANEL_W: i32 = 440;
const PANEL_H: i32 = 680;
/// Rendered gap between the capsule and the panel's *visible* edge (§七 #14E).
const PANEL_GAP: i32 = 10;
/// A blur this soon after the panel was shown is ignored: `[PANEL PIXEL]`
/// samples the screen at show+700ms, and hiding any earlier would make it read
/// desktop pixels and fail (§七 #15).
const PANEL_BLUR_GRACE: Duration = Duration::from_millis(1500);
/// How long after the blur rule hid the panel a capsule click still counts as
/// "the click that blurred it" - i.e. a close, not a reopen (§七 #15).
const PANEL_HIDDEN_TTL: Duration = Duration::from_millis(700);

/// How far inside the panel's `GetWindowRect` its visible (extended-frame) rect
/// starts, per side, in physical px.
///
/// The measured rect carries an invisible DWM resize border, so anchoring with
/// it while aiming for a `PANEL_GAP` gap renders `PANEL_GAP + dx` instead of 10.
/// Returns 0 whenever the query fails or there is no hidden border - both leave
/// the gap exactly as written.
fn panel_frame_dx(app: &AppHandle) -> i32 {
    let Some(panel) = app.panel() else {
        return 0;
    };
    let Ok(h) = panel.hwnd() else { return 0 };
    let hwnd = h.0 as isize;
    let mut get = RECT::default();
    let mut ext = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut get) == 0 || get.right <= get.left {
            return 0;
        }
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as DWORD,
        );
        if hr != 0 || ext.right <= ext.left {
            return 0;
        }
    }
    (ext.left - get.left).max(0)
}

/// `GetWindowRect` vs DWM visible bounds, as log text for `[PANEL FRAME]`.
fn panel_frame_str(panel: &tauri::WebviewWindow) -> String {
    let Ok(h) = panel.hwnd() else {
        return "panel hwnd unavailable".to_string();
    };
    let hwnd = h.0 as isize;
    let mut get = RECT::default();
    let mut ext = RECT::default();
    unsafe {
        if GetWindowRect(hwnd, &mut get) == 0 || get.right <= get.left {
            return "GetWindowRect failed".to_string();
        }
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut ext as *mut RECT as *mut c_void,
            std::mem::size_of::<RECT>() as DWORD,
        );
        if hr != 0 || ext.right <= ext.left {
            return format!(
                "get={} ext=n/a (hr={hr:#x})",
                rect_str(&get)
            );
        }
    }
    format!(
        "get={} ext={} dx={} dy={}",
        rect_str(&get),
        rect_str(&ext),
        ext.left - get.left,
        ext.top - get.top
    )
}

/// Where the panel should appear: beside the capsule, on the side that has room,
/// kept fully inside the work area of the capsule's own monitor.
///
/// `panel_w` / `panel_h` are the panel's MEASURED outer size, not the requested
/// inner size - the two differ by the invisible DWM border (a 440x680 request
/// measures ~456x689), and anchoring with the requested numbers overlapped the
/// capsule.
fn panel_anchor(app: &AppHandle, panel_w: i32, panel_h: i32) -> Option<(i32, i32)> {
    let cap = app.get_webview_window("capsule")?;
    let hwnd = cap.hwnd().ok()?.0 as isize;
    let mut cr = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut cr) };
    if cr.right <= cr.left {
        return None;
    }

    // Work area of the monitor the CAPSULE is on. The primary-only answer used
    // before anchored panels to the wrong display whenever the capsule sat on a
    // second one (§七 #14A).
    let vs = monitor_work_area(&cr);
    // Back out the invisible border so the *rendered* gap stays PANEL_GAP.
    let gap = (PANEL_GAP - panel_frame_dx(app)).max(0);

    // The side with room wins; when both fit, take the roomier one (a fixed
    // left-first rule walked the panel across the screen while free space sat
    // next to the capsule), and when neither fits, clamp onto the roomier side.
    let left_room = cr.left - vs.left;
    let right_room = vs.right - cr.right;
    let left_fits = left_room >= panel_w + gap;
    let right_fits = right_room >= panel_w + gap;
    let use_left = if left_fits != right_fits {
        left_fits
    } else {
        left_room >= right_room // both fit, or neither does: roomier side
    };

    let mut x = if use_left {
        cr.left - panel_w - gap
    } else {
        cr.right + gap
    };
    if x < vs.left {
        x = vs.left;
    }
    if x + panel_w > vs.right {
        x = vs.right - panel_w;
    }
    if x < vs.left {
        x = vs.left; // work area narrower than the panel: hug its left edge
    }

    let mut y = cr.top;
    if y + panel_h > vs.bottom {
        y = vs.bottom - panel_h;
    }
    if y < vs.top {
        y = vs.top;
    }

    Some((x, y))
}

/// The panel's real outer size, measured off its HWND. `inner_size()` and the
/// resulting window rect differ by 16x8 here, so anchoring must use the measured
/// value.
///
/// Takes a raw handle rather than a window type on purpose: the panel is a
/// `WebviewWindow` while it is being created and a `Panel` afterwards (see
/// `Panel`), and this measurement does not care which.
fn panel_outer_size(hwnd: isize) -> (i32, i32) {
    if hwnd != 0 {
        let mut r = RECT::default();
        unsafe { GetWindowRect(hwnd, &mut r) };
        if r.right > r.left && r.bottom > r.top {
            return (r.right - r.left, r.bottom - r.top);
        }
    }
    (PANEL_W, PANEL_H)
}

/// Keeps the panel glued to the capsule. Without this the panel stays where it was
/// opened and the capsule walks away from it.
fn follow_panel(app: &AppHandle) {
    let Some(panel) = app.panel() else {
        return;
    };
    let (pw, ph) = panel_outer_size(panel.hwnd().ok().map(|h| h.0).unwrap_or(0));
    if let Some((x, y)) = panel_anchor(app, pw, ph) {
        let _ = panel.set_position(tauri::PhysicalPosition::new(x, y));
    }
}

/// Watches the open panel and hides it once focus has really moved to something
/// that is neither the panel nor the capsule (§七 #15).
///
/// A poll rather than a `Focused` handler: a focus event is a *transition*, so
/// when focus first goes to the capsule (a click or a drag there) there is no
/// second event when the user subsequently leaves - the panel would then stay on
/// screen unfocused forever. `PANEL_BLUR_GRACE` keeps `[PANEL PIXEL]` (sampled at
/// show+700ms) safe, two consecutive unfocused polls keep a transient popup from
/// hiding the panel, and `PANEL_ARMED` (set by the first `Focused(true)`) keeps a
/// panel that never got focus from being dismissed on sight.
fn spawn_blur_watch(app: &AppHandle) {
    let app = app.clone();
    let gen = PANEL_GEN.load(Ordering::SeqCst);
    std::thread::spawn(move || {
        let opened_at = std::time::Instant::now();
        let mut unfocused = 0u32;
        let mut last_seen: Option<String> = None;
        let mut pinned_seen = false;
        log(format!("[PANEL WATCH] started gen={gen}"));
        loop {
            std::thread::sleep(Duration::from_millis(400));
            if PANEL_GEN.load(Ordering::SeqCst) != gen {
                log(format!("[PANEL WATCH] gen={gen} superseded"));
                return; // reopened: the newer watcher owns the window now
            }
            let Some(panel) = app.panel() else {
                log(format!("[PANEL WATCH] gen={gen} panel gone"));
                return;
            };
            if !panel.is_visible().unwrap_or(false) {
                log(format!("[PANEL WATCH] gen={gen} panel not visible"));
                return; // closed, or already hidden - nothing left to watch
            }
            if opened_at.elapsed() < PANEL_BLUR_GRACE || !PANEL_ARMED.load(Ordering::SeqCst) {
                continue;
            }
            // 📌 pinned (R4): suspend the hide and KEEP WATCHING, so an unpin is
            // picked up by the very next poll instead of needing a new trigger.
            // Placed after the grace check so a pinned panel behaves exactly like
            // an unpinned one until it has actually held focus.
            if PANEL_PINNED.load(Ordering::SeqCst) {
                if !pinned_seen {
                    log(format!("[PANEL WATCH] gen={gen} pinned -> blur rule suspended"));
                    pinned_seen = true;
                }
                unfocused = 0;
                continue;
            }
            if pinned_seen {
                log(format!("[PANEL WATCH] gen={gen} unpinned -> blur rule live again"));
                pinned_seen = false;
            }
            let Ok(h) = panel.hwnd() else { return };
            let fg = unsafe { GetForegroundWindow() };
            // A NULL foreground is a real state, not a failure: Windows reports it
            // when the desktop owns focus (which is what the focus-steal test does),
            // and the panel is definitionally unfocused then.
            // `GetAncestor(.., GA_ROOT)` resolves popups (a native <select> list, a
            // WebView2 tooltip) back to their owner, so they count as "still in the
            // panel" instead of looking like the user leaving.
            let root = if fg == 0 {
                0
            } else {
                unsafe { GetAncestor(fg, GA_ROOT) }
            };
            let capsule_hwnd = app
                .get_webview_window("capsule")
                .and_then(|c| c.hwnd().ok())
                .map(|c| c.0 as isize)
                .unwrap_or(0);
            let reason = if fg == 0 {
                "none".to_string()
            } else if root == h.0 as isize {
                "panel".to_string()
            } else if capsule_hwnd != 0 && root == capsule_hwnd {
                "capsule".to_string()
            } else {
                format!("other root={root:#x}")
            };
            if last_seen.as_deref() != Some(reason.as_str()) {
                log(format!("[PANEL WATCH] foreground={reason} unfocused_polls={unfocused}"));
                last_seen = Some(reason.clone());
            }
            if reason == "panel" || reason == "capsule" {
                unfocused = 0;
                continue;
            }
            unfocused += 1;
            if unfocused < 2 {
                continue; // ~800ms must pass without focus, so a flash cannot hide it
            }
            match panel.hide() {
                Ok(()) => {
                    log("[PANEL] auto-hidden after focus loss".to_string());
                    if let Ok(mut t) = PANEL_HIDDEN_AT.lock() {
                        *t = Some(std::time::Instant::now());
                    }
                }
                Err(e) => log(format!("[PANEL] auto-hide failed: {e}")),
            }
            return;
        }
    });
}

/// Open the panel, or close it if it is already open.
fn toggle_panel(app: &AppHandle) {
    log("[PANEL] toggle requested".to_string());

    // Window creation must NOT run on the main thread from inside a command
    // handler. On Windows Tauri dispatches window creation to the main thread and
    // waits for it to be serviced, while the main thread is busy running this very
    // command - both sides then wait forever. A worker thread leaves the main
    // thread free to service that dispatch.
    let app = app.clone();
    std::thread::spawn(move || toggle_panel_inner(&app));
}

/// Builds, closes or reopens the panel. Must run OFF the main thread - see
/// `toggle_panel`.
fn toggle_panel_inner(app: &AppHandle) {
    if let Some(existing) = app.panel() {
        // Visible: the capsule click closes it, as it always did.
        //
        // Hidden: the blur rule got there first (§七 #15). If that hide happened
        // moments ago, this very click is the click that blurred the panel, so
        // close; otherwise the panel has been sitting hidden and the click means
        // "open it again" - without this branch the first click after an
        // auto-hide would appear to do nothing.
        let visible = existing.is_visible().unwrap_or(false);
        let just_hidden = PANEL_HIDDEN_AT
            .lock()
            .ok()
            .and_then(|t| *t)
            .map_or(false, |t| t.elapsed() < PANEL_HIDDEN_TTL);
        if let Ok(mut hidden_at) = PANEL_HIDDEN_AT.lock() {
            *hidden_at = None;
        }
        if visible || just_hidden {
            log(if visible {
                "[PANEL] already open -> closing".to_string()
            } else {
                "[PANEL] hidden by focus loss just now -> closing".to_string()
            });
            let _ = existing.close();
            return;
        }

        log("[PANEL] hidden by focus loss -> reopening".to_string());
        PANEL_GEN.fetch_add(1, Ordering::SeqCst);
        PANEL_ARMED.store(false, Ordering::SeqCst);
        follow_panel(app); // the capsule may have moved while the panel was hidden
        let _ = existing.show();
        let _ = existing.set_focus();
        spawn_blur_watch(app);
        return;
    }

            match WebviewWindowBuilder::new(app, "panel", WebviewUrl::App("panel.html".into()))
        .inner_size(PANEL_W as f64, PANEL_H as f64)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .title("ztoolbox")
        // #7 dark theme: CSS alpha on the panel needs a transparent window
        // background or the desktop has nothing to blend with.
        .transparent(true)
        // Born hidden. Creating it visible and positioning afterwards made the
        // panel flash at the OS default position before snapping beside the
        // capsule - a user-visible defect that sampling the FINAL position could
        // never catch, because the final position was always correct.
        .visible(false)
        .build()
    {
        Ok(panel) => {
            PANEL_OPENED.fetch_add(1, Ordering::SeqCst);
            PANEL_GEN.fetch_add(1, Ordering::SeqCst);
            PANEL_ARMED.store(false, Ordering::SeqCst);
            // R4: pin state belongs to the window, never to the process or disk,
            // so a brand-new panel is always unpinned (P5).
            PANEL_PINNED.store(false, Ordering::SeqCst);

            // Attach the event hook FIRST. The window can receive Focused during
            // build(), and window events are not replayed, so a handler registered
            // afterwards silently misses them - which would look exactly like
            // "the panel never took focus".
            //
            // Logging only. The hide-on-blur rule (§七 #15) lives in
            // `spawn_blur_watch`: a Focused event is a *transition*, so if focus
            // moved to the capsule first (a click or drag on it) there is no
            // second event when the user then leaves, and the panel would stay
            // visible-but-unfocused forever.
            panel.on_window_event(|event| {
                if let tauri::WindowEvent::Focused(f) = event {
                    log(format!("[PANEL] focused={f}"));
                    if *f {
                        PANEL_ARMED.store(true, Ordering::SeqCst);
                    }
                }
            });

            // Measure and place it while it is still hidden, then reveal.
            let panel_hwnd = panel.hwnd().map(|h| h.0 as isize).unwrap_or(0);
            let visible_before_show = unsafe { IsWindowVisible(panel_hwnd) };
            let (pw, ph) = panel_outer_size(panel.hwnd().map(|h| h.0 as isize).unwrap_or(0));
            let anchor = panel_anchor(app, pw, ph);
            if let Some((x, y)) = anchor {
                let _ = panel.set_position(tauri::PhysicalPosition::new(x, y));
            }

            log(format!(
                "[PANEL CREATE] requested {}x{}, measured {}x{}, visible_before_show={}, anchor={anchor:?}",
                PANEL_W, PANEL_H, pw, ph, visible_before_show
            ));
            log(format!(
                "[PANEL CREATE VERDICT] {}",
                if visible_before_show == 0 {
                    "PASS - positioned while hidden, so it cannot be seen in the wrong place"
                } else {
                    "FAIL - it was already visible before being positioned (a flash is possible)"
                }
            ));

            // Is the requested size arriving as a bigger window (the invisible DWM
            // border), or as the request itself? Only the former means the anchored
            // gap is not the gap that renders (§七 #14E).
            log(format!("[PANEL FRAME] {}", panel_frame_str(&panel)));
            let frame_dx = panel_frame_dx(app);
            log(format!(
                "[PANEL FRAME VERDICT] {}",
                if frame_dx > 0 {
                    format!(
                        "invisible border dx={frame_dx}px -> anchor gap = PANEL_GAP - dx = {} so the rendered gap stays {PANEL_GAP}",
                        (PANEL_GAP - frame_dx).max(0)
                    )
                } else {
                    format!("no invisible border -> anchor gap = rendered gap = PANEL_GAP = {PANEL_GAP}")
                }
            ));

            // Reveal it, already in its final position.
            let _ = panel.show();
            spawn_blur_watch(app);
            log(format!(
                "[PANEL] opened at {:?}",
                panel.outer_position().map(|p| (p.x, p.y))
            ));

            // Prove the panel really paints, rather than merely existing.
            let sampler = app.clone();
            // Capture the HWND of *this* panel now. After the 700ms sleep a
            // selftest may already have closed this window and built the next
            // one; sampling the replacement reads a frame that has not been
            // positioned yet (rect at the cascade origin) and reports a
            // phantom colour MISMATCH against a panel it was never meant for.
            let sampled_hwnd = panel.hwnd().ok().map(|h| h.0 as isize);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(700));
                let Some(p) = sampler.panel() else {
                    return;
                };
                let Ok(ph) = p.hwnd() else { return };
                if sampled_hwnd != Some(ph.0 as isize) {
                    log(
                        "[PANEL PIXEL] skipped - the panel was replaced while this sample was pending"
                            .to_string(),
                    );
                    return;
                }
                let mut r = RECT::default();
                unsafe { GetWindowRect(ph.0 as isize, &mut r) };
                let w = r.right - r.left;
                let h = r.bottom - r.top;
                // Sample the lower-middle of the CONTENT area rather than the exact
                // centre. The centre drifts as tabs gain content, and this check is
                // about "is the webview painting its background at all", not about
                // layout - so it must not break every time a card is added.
                let cx = r.left + w / 2;
                let cy = r.top + h * 3 / 4;
                // #7: force the panel opaque BEFORE sampling — a CSS alpha
                // background blends with the desktop and would make the
                // expected colour meaningless. Restore after the check.
                let prev_opacity = appearance::get().panel_opacity;
                if prev_opacity < 1.0 {
                    let _ = p.eval(
                        "document.documentElement.style.setProperty('--panel-opacity','1')",
                    );
                    std::thread::sleep(Duration::from_millis(80));
                }
                let sdc = unsafe { GetDC(0) };
                // The window can be destroyed while this sampler sleeps (a close
                // from a selftest, or ✕ from the user): sampling at a dead rect
                // reads the desktop and reports a phantom colour mismatch.
                if sampler.panel().is_none() {
                    unsafe { ReleaseDC(0, sdc) };
                    log("[PANEL PIXEL] skipped - the panel is gone".to_string());
                    return;
                }
                let px = unsafe { GetPixel(sdc, cx, cy) };
                unsafe { ReleaseDC(0, sdc) };
                let (rr, gg, bb) = rgb(px);
                let near_panel = (rr as i32 - EXPECTED_PANEL_R).abs() <= 12
                    && (gg as i32 - EXPECTED_PANEL_G).abs() <= 12
                    && (bb as i32 - EXPECTED_PANEL_B).abs() <= 12;
                log(format!(
                    "[PANEL PIXEL] rect={} center=0x{px:08X} rgb=({rr},{gg},{bb}) expect ({EXPECTED_PANEL_R},{EXPECTED_PANEL_G},{EXPECTED_PANEL_B}) forced_opaque={}",
                    rect_str(&r),
                    prev_opacity < 1.0
                ));
                log(format!(
                    "[PANEL PIXEL VERDICT] {}",
                    if near_panel {
                        "PASS - dark panel background is painted at the expected colour"
                    } else {
                        "MISMATCH - panel pixel is not #0d1117 (or opacity was not forced)"
                    }
                ));
                if prev_opacity < 1.0 {
                    let _ = p.eval(&format!(
                        "document.documentElement.style.setProperty('--panel-opacity','{prev_opacity}')"
                    ));
                }

                // The panel is always-on-top, so it must stay inside the work area
                // or it will cover the taskbar. Judge against the work area of the
                // monitor the PANEL landed on - the primary-only answer flagged a
                // correctly placed secondary-display panel as FAIL (§七 #14A).
                let wa = monitor_work_area(&r);
                let inside = r.left >= wa.left
                    && r.top >= wa.top
                    && r.right <= wa.right
                    && r.bottom <= wa.bottom;
                log(format!(
                    "[PANEL BOUNDS] panel={} workarea={} -> {}",
                    rect_str(&r),
                    rect_str(&wa),
                    if inside {
                        "PASS - fully inside the work area, no taskbar overlap"
                    } else {
                        "FAIL - the panel covers the taskbar or runs off screen"
                    }
                ));
            });
        }
        Err(e) => log(format!("[PANEL] failed to open: {e}")),
    }
}

// ------------------------------------------------------------------ commands

/// Drag the capsule. `data-tauri-drag-region` does not work on decorations:false
/// windows, so this is the Win32 path.
///
/// Click detection happens here rather than in JS on purpose: `SendMessageW`
/// enters Windows' modal move loop and blocks, and during that loop the
/// non-client drag owns the mouse capture, so the webview never receives a
/// `mouseup`. A JS-side click test is therefore impossible. This call returns
/// only when the loop ends (mouse-up), so comparing the window rect before and
/// after is a reliable click-vs-drag discriminator.
#[tauri::command]
fn start_drag(app: AppHandle, window: tauri::WebviewWindow) -> Result<(), String> {
    DRAG_REQ.fetch_add(1, Ordering::SeqCst);
    log("[DRAG-REQ] start_drag invoked".to_string());
    let hwnd = window.hwnd().map_err(|e| e.to_string())?.0 as isize;

    let mut before = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut before) };

    unsafe {
        ReleaseCapture();
        SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION, 0);
    }

    let mut after = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut after) };

    if before.left == after.left && before.top == after.top {
        let n = CLICKS.fetch_add(1, Ordering::SeqCst) + 1;
        log(format!(
            "[CLICK] click #{n} - gesture ended where it started ({}x{})",
            after.left, after.top
        ));
        toggle_panel(&app);
    } else {
        log(format!(
            "[DRAG] moved ({},{}) -> ({},{})",
            before.left, before.top, after.left, after.top
        ));
    }
    Ok(())
}

/// Close the panel from inside the panel (the close button and Esc both land
/// here). Focus loss only HIDES the panel (§七 #15), which is reversible, so
/// this stays the one call that actually destroys the window.
#[tauri::command]
fn close_panel(app: AppHandle) {
    log("[PANEL] close requested from the UI".to_string());
    if let Some(p) = app.panel() {
        let _ = p.close();
    }
}

/// 📌 pin (R4). With `pinned` omitted it is a pure query, which is how the panel
/// syncs its button when it loads; with a value it sets the pin and returns the
/// value actually stored. Never persisted: see `PANEL_PINNED`.
#[tauri::command]
fn panel_pin(pinned: Option<bool>) -> bool {
    if let Some(v) = pinned {
        PANEL_PINNED.store(v, Ordering::SeqCst);
    }
    let current = PANEL_PINNED.load(Ordering::SeqCst);
    log(format!(
        "[PIN] {} -> {current}",
        if pinned.is_some() { "set" } else { "query" }
    ));
    current
}

/// Diagnostic seam, same family as `report_heartbeat`: lets the panel prove it is
/// actually being fed real values instead of rendering its own placeholder.
#[tauri::command]
fn report_panel_metrics(cpu: u32, mem: u32, used_mb: u64, total_mb: u64) {
    PANEL_METRICS.fetch_add(1, Ordering::SeqCst);
    if let Ok(mut l) = PANEL_LAST.lock() {
        *l = Some((cpu, mem, used_mb, total_mb));
    }
}

/// The capsule reports what it actually painted, only when that changes, so this
/// is not a per-second chatty seam.
#[tauri::command]
fn report_capsule_rows(text: String) {
    if let Ok(mut slot) = CAPSULE_ROWS.lock() {
        *slot = Some(text);
    }
}

#[tauri::command]
fn report_capsule_geometry(viewport: i32, widest: f64, text: String) {
    if let Ok(mut slot) = CAPSULE_GEOM.lock() {
        *slot = Some((viewport, widest, text));
    }
}

/// Manual refresh from the panel. Returns immediately: a synchronous Tauri command
/// runs on the main thread, and blocking it for up to 20s of HTTP would freeze the
/// whole app. The new value arrives with the next `metrics` tick.
///
/// API temporarily disabled: poller is not spawned, so refresh is a no-op.
#[tauri::command]
fn refresh_token_usage() {
    // log("[TOKEN] manual refresh requested".to_string());
    // raytoken::refresh_async();
    log("[TOKEN] refresh disabled (API temporarily unavailable)".to_string());
}

#[tauri::command]
fn report_boot() {
    BOOTED.fetch_add(1, Ordering::SeqCst);
    log("[FRONTEND] booted (JS executed, __TAURI__ available)");
}

/// Diagnostic seam: proves a mousedown actually reached the webview, which is
/// otherwise indistinguishable from "the synthetic input never arrived".
#[tauri::command]
fn report_mousedown() {
    let n = MOUSEDOWNS.fetch_add(1, Ordering::SeqCst) + 1;
    log(format!("[MOUSEDOWN] webview received mousedown #{n}"));
}

#[tauri::command]
fn report_heartbeat(
    gaps: Vec<f64>,
    received: u32,
    hidden: bool,
    focused: bool,
    nominal: f64,
) {
    if let Ok(mut hb) = HEARTBEAT.lock() {
        let h = hb.get_or_insert_with(Heartbeat::default);
        h.gaps = gaps;
        h.received = received;
        h.hidden = hidden;
        h.focused = focused;
        h.nominal = nominal;
        h.reports += 1;
    }
}

/// Shared by the mid-run self test and the exit summary. The exit summary
/// matters: the mid-run one runs at T+10s, which is BEFORE any human
/// interaction, so reading moves/clicks from it alone proves nothing.
fn misc_summary() -> String {
    format!(
        "booted={} clicks={} moves={} last_pos=({},{})",
        BOOTED.load(Ordering::SeqCst),
        CLICKS.load(Ordering::SeqCst),
        MOVES.load(Ordering::SeqCst),
        LAST_POS.lock().map(|p| p.0).unwrap_or(0),
        LAST_POS.lock().map(|p| p.1).unwrap_or(0)
    )
}

// ------------------------------------------------------------------ self-test

fn rgb(c: COLORREF) -> (u32, u32, u32) {
    (c & 0xFF, (c >> 8) & 0xFF, (c >> 16) & 0xFF)
}

fn self_test(app: &AppHandle, hwnd: HWND, baseline: RECT) {
    log("---- SELF TEST ----".to_string());

    // 1. Geometry, measured BEFORE anything touches the size, so this genuinely
    //    tests the post-creation resize applied in setup().
    //    CAPSULE_* are logical; GetWindowRect is physical — compare scaled.
    let scale = app
        .get_webview_window("capsule")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let exp_w = phys_len(CAPSULE_W, scale);
    let exp_h = phys_len(CAPSULE_H, scale);
    let mut wr = RECT::default();
    unsafe {
        GetWindowRect(hwnd, &mut wr);
    }
    let mut w = wr.right - wr.left;
    let mut h = wr.bottom - wr.top;
    let visible = unsafe { IsWindowVisible(hwnd) };
    log(format!(
        "[T1 GEOMETRY] IsWindowVisible={visible} rect={} -> {w}x{h} (expected {exp_w}x{exp_h} = {CAPSULE_W}x{CAPSULE_H} logical × scale {scale:.2})",
        rect_str(&wr)
    ));
    if w != exp_w || h != exp_h {
        // Windows clamps the *creation* size to SM_CXMINTRACK (136px on this
        // machine). SetWindowPos after creation is not subject to that clamp, so
        // it doubles as the repair path if setup()'s resize ever stops working.
        let cxmin = unsafe { GetSystemMetrics(SM_CXMINTRACK) };
        let cymin = unsafe { GetSystemMetrics(SM_CYMINTRACK) };
        log(format!(
            "[T1 REPAIR] size is wrong; SM_CXMINTRACK={cxmin} SM_CYMINTRACK={cymin} -> forcing"
        ));
        let ok = unsafe {
            SetWindowPos(
                hwnd,
                0,
                wr.left,
                wr.top,
                exp_w,
                exp_h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            )
        };
        unsafe { GetWindowRect(hwnd, &mut wr) };
        w = wr.right - wr.left;
        h = wr.bottom - wr.top;
        log(format!(
            "[T1 REPAIR] SetWindowPos returned {ok} -> {} => {}",
            rect_str(&wr),
            if w == exp_w && h == exp_h {
                format!("repaired to {exp_w}x{exp_h}")
            } else {
                "STILL WRONG".to_string()
            }
        ));
    } else {
        log(format!(
            "[T1 VERDICT] PASS - post-creation resize produced a true {exp_w}px capsule"
        ));
    }

    // 2. the property AppBar violated: work area must be untouched
    let now_wa = work_area();
    let unchanged = now_wa.left == baseline.left
        && now_wa.top == baseline.top
        && now_wa.right == baseline.right
        && now_wa.bottom == baseline.bottom;
    log(format!(
        "[T2 WORKAREA] baseline={} now={} -> {}",
        rect_str(&baseline),
        rect_str(&now_wa),
        if unchanged {
            "PASS - capsule reserves no work-area space"
        } else {
            "FAIL - work area changed"
        }
    ));

    // 3. is it really painted?
    // #7: gradient + CSS alpha means the raw desktop pixel may blend with
    // whatever is underneath. Force `--opacity:1` for the sample, then restore.
    let prev_capsule_opacity = appearance::get().capsule_opacity;
    if prev_capsule_opacity < 1.0 {
        if let Some(cw) = app.get_webview_window("capsule") {
            let _ = cw.eval("document.documentElement.style.setProperty('--opacity','1')");
            std::thread::sleep(Duration::from_millis(80));
        }
        log(format!(
            "[T3 PIXEL] forced opaque (was {:.2}) for sampling",
            prev_capsule_opacity
        ));
    }
    let sdc = unsafe { GetDC(0) };
    if sdc == 0 {
        log("[T3 PIXEL] GetDC(screen) returned NULL");
    } else {
        let cx = wr.left + w / 2;
        let cy = wr.top + h / 2;
        let ox = wr.left - 120; // control: left of the capsule
        let (er, eg, eb) = rgb(EXPECTED_BG);
        // Prefer the upper background band (below radius, above first row text)
        // so text-shadow blue glow cannot dominate the verdict; keep the centre
        // as one probe so a fully blank capsule still passes.
        let band_y = wr.top + h / 6;
        let probes: [(i32, i32); 5] = [
            (0, 0),
            (-8, band_y - cy),
            (8, band_y - cy),
            (0, band_y - cy),
            (-4, band_y - cy + 4),
        ];
        let mut hits = 0u32;
        let mut first = CLR_INVALID;
        for (i, (dx, dy)) in probes.iter().enumerate() {
            let px = unsafe { GetPixel(sdc, cx + dx, cy + dy) };
            if i == 0 {
                first = px;
            }
            if px == CLR_INVALID {
                continue;
            }
            let (pr, pg, pb) = rgb(px);
            let near = (pr as i32 - er as i32).abs() <= COLOR_TOLERANCE
                && (pg as i32 - eg as i32).abs() <= COLOR_TOLERANCE
                && (pb as i32 - eb as i32).abs() <= COLOR_TOLERANCE;
            if near {
                hits += 1;
            }
        }
        let outside = unsafe { GetPixel(sdc, ox, cy) };
        unsafe { ReleaseDC(0, sdc) };

        let (cr, cg, cb) = rgb(outside);
        let (ir, ig, ib) = rgb(first);
        let near_expected = hits >= 3; // majority of the cross
        log(format!(
            "[T3 PIXEL] inside=0x{first:08X} rgb=({ir},{ig},{ib}) expect=0x{EXPECTED_BG:08X} ({er},{eg},{eb}) hits={hits}/5"
        ));
        log(format!(
            "[T3 PIXEL] control({ox},{cy})=0x{outside:08X} rgb=({cr},{cg},{cb})"
        ));
        log(format!(
            "[T3 PIXEL VERDICT] {}",
            if first == CLR_INVALID {
                "FAIL - CLR_INVALID"
            } else if near_expected {
                "PASS - capsule background is rendered on screen"
            } else {
                "MISMATCH - capsule pixel is not the expected background"
            }
        ));
    }
    if prev_capsule_opacity < 1.0 {
        if let Some(cw) = app.get_webview_window("capsule") {
            let _ = cw.eval(&format!(
                "document.documentElement.style.setProperty('--opacity','{prev_capsule_opacity}')"
            ));
        }
    }

    // 4. the open question: is the front-end timer throttled while unfocused?
    let hb = HEARTBEAT.lock().ok().and_then(|h| h.clone());
    match &hb {
        Some(h) if !h.gaps.is_empty() => {
            let min = h.gaps.iter().cloned().fold(f64::INFINITY, f64::min);
            let max = h.gaps.iter().cloned().fold(0.0, f64::max);
            let avg = h.gaps.iter().sum::<f64>() / h.gaps.len() as f64;
            log(format!(
                "[T4 HEARTBEAT] nominal={:.0}ms  measured min={:.0} max={:.0} avg={:.0}  (last {} gaps)",
                h.nominal,
                min,
                max,
                avg,
                h.gaps.len()
            ));
            log(format!(
                "[T4 HEARTBEAT] document.hidden={} document.hasFocus()={} reports={}",
                h.hidden, h.focused, h.reports
            ));
            let ratio = avg / h.nominal.max(1.0);
            log(format!(
                "[T4 THROTTLE VERDICT] {}",
                if ratio < 1.2 {
                    "NOT throttled - front-end timers are usable"
                } else if ratio < 2.0 {
                    "MILDLY throttled - prefer Rust-side push anyway"
                } else {
                    "HEAVILY throttled - metric refresh MUST live in Rust"
                }
            ));
        }
        _ => log("[T4 HEARTBEAT] no report received from the front-end"),
    }

    // 5. does the Rust->front-end push actually land while unfocused?
    let emitted = EMITTED.load(Ordering::SeqCst);
    let received = hb.as_ref().map(|h| h.received).unwrap_or(0);
    log(format!(
        "[T5 PUSH] Rust emitted {emitted}, front-end received {received} -> {}",
        if received > 0 {
            "PASS - emit() reaches the unfocused webview"
        } else {
            "FAIL - nothing reached the webview"
        }
    ));
    log(format!(
        "[T6 MISC] {}  (NOTE: measured at T+10s, before any human interaction)",
        misc_summary()
    ));

    // 7. system monitoring: did Rust push the three labels, and did the capsule
    //    actually render those same labels? Proving the push alone would leave
    //    "the capsule shows --" indistinguishable from success.
    let shown = CAPSULE_ROWS.lock().ok().and_then(|s| s.clone());
    let labels = LAST_LABELS.lock().ok().and_then(|s| s.clone());
    let expected = labels.as_ref().map(|(c, m, u)| format!("{c}|{m}|{u}"));
    if let Some((c, m, u)) = &labels {
        log(format!("[T7 SYSTEM] pushed labels cpu={c} mem={m} used={u}"));
    } else {
        log("[T7 SYSTEM] no labels pushed yet".to_string());
    }
    log(format!(
        "[T7 CAPSULE] rendered [{}], expected [{}]",
        shown.as_deref().unwrap_or("(nothing reported)"),
        expected.as_deref().unwrap_or("(no labels pushed)")
    ));
    let matched = shown.is_some() && shown == expected;
    log(format!(
        "[T7 VERDICT] {}",
        if matched {
            "PASS - system metrics were pushed and the capsule rendered the same rows"
        } else if expected.is_some() {
            "MISMATCH - the labels were pushed but the capsule rows do not match"
        } else {
            "NO NUMBER - the capsule shows a placeholder; no labels were pushed"
        }
    ));

    // 8. does the widest value FIT? A string being in the DOM says nothing about
    //    whether it is clipped, and clipping is the one failure every other check
    //    here would happily pass.
    match CAPSULE_GEOM.lock().ok().and_then(|s| s.clone()) {
        Some((viewport, widest, text)) => {
            log(format!(
                "[T8 FIT] capsule inner width={viewport}px, widest value \"{text}\" measures {widest}px"
            ));
            log(format!(
                "[T8 VERDICT] {}",
                if widest <= viewport as f64 {
                    "PASS - every value renders inside the capsule"
                } else {
                    "FAIL - a value is wider than the capsule and would be clipped"
                }
            ));
        }
        None => log("[T8 FIT] the capsule reported no geometry".to_string()),
    }
}

// -------------------------------------------------------------- input sim

/// Fully automated interaction test (`ZT_SIM=1`).
///
/// Synthesises a real drag, a real click, and a real focus steal, so that drag /
/// click-vs-drag detection / panel open / panel auto-hide on focus loss / the
/// reopen that must follow that auto-hide are all verified without a human at
/// the machine.
fn simulate_input(hwnd: HWND, app: AppHandle) {
    fn center(h: HWND) -> (i32, i32) {
        let mut r = RECT::default();
        unsafe { GetWindowRect(h, &mut r) };
        (r.left + (r.right - r.left) / 2, r.top + (r.bottom - r.top) / 2)
    }

    /// Asks the OS where the cursor really is and which top-level window owns that
    /// point. Without this, "the synthetic click did nothing" is unattributable:
    /// the cursor may never have moved, or something else may be on top.
    fn where_is_the_cursor(tag: &str, capsule: HWND) {
        let mut p = POINT::default();
        if unsafe { GetCursorPos(&mut p) } == 0 {
            log(format!("[SIM CURSOR {tag}] GetCursorPos failed"));
            return;
        }
        let under = unsafe { WindowFromPoint(p) };
        // WindowFromPoint can return a child (the webview); compare roots.
        let root = unsafe { GetAncestor(under, 2) };
        log(format!(
            "[SIM CURSOR {tag}] cursor=({},{}) child_under={under} root_under={root} capsule={capsule} on_capsule={}",
            p.x,
            p.y,
            root == capsule
        ));
    }

    let nap = |ms: u64| std::thread::sleep(Duration::from_millis(ms));

    // --- stage 1: drag. Must produce Moved events and a [DRAG] log line.
    //     Retried: the very first click on a capsule that is not yet focused is
    //     swallowed by activation, which previously made this stage report a false
    //     failure. A flaky harness is worse than no harness, so retry until the
    //     drag actually registers.
    for attempt in 1..=3 {
        let (cx, cy) = center(hwnd);
        log(format!("[SIM 1/3] synthetic drag #{attempt} from ({cx},{cy})"));
        unsafe { SetCursorPos(cx, cy) };
        nap(300);
        where_is_the_cursor(&format!("1/3 #{attempt}"), hwnd);

        let before = MOVES.load(Ordering::SeqCst);
        unsafe { mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0) };
        nap(150);
        for step in 1..=12 {
            unsafe { SetCursorPos(cx - step * 25, cy + step * 4) };
            nap(40);
        }
        unsafe { mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0) };
        nap(800);

        if MOVES.load(Ordering::SeqCst) > before {
            break;
        }
        log(format!(
            "[SIM 1/3] drag #{attempt} moved nothing (the click was swallowed) -> retrying"
        ));
    }

    // --- stage 2: click with zero movement. Must be reported as a click, not a
    //     drag, and must open the panel.
    let (cx2, cy2) = center(hwnd);
    unsafe { SetCursorPos(cx2, cy2) };
    nap(500);
    for attempt in 1..=3 {
        if app.panel().is_some() {
            break;
        }
        log(format!("[SIM 2/3] synthetic click #{attempt} at ({cx2},{cy2})"));
        where_is_the_cursor(&format!("2/3 #{attempt}"), hwnd);
        unsafe { mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0) };
        nap(250);
        unsafe { mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0) };
        nap(1400);
    }

    // Does the panel actually hold focus? Esc depends on it, so measure it rather
    // than inferring it from the event log.
    if let Some(p) = app.panel() {
        if let Ok(ph) = p.hwnd() {
            let fg = unsafe { GetForegroundWindow() };
            log(format!(
                "[SIM] panel hwnd={} foreground_hwnd={} -> panel_has_focus={}",
                ph.0 as isize,
                fg,
                fg == ph.0 as isize
            ));
        }
    }

    // --- stage 3: with the panel OPEN, drag the capsule and require the panel to
    //     follow. Stages 1 and 2 never exercised "panel open while the capsule
    //     moves", which is exactly the combination that turned out to be broken.
    let rect_of = |label: &str| -> Option<RECT> {
        let w = app.get_webview_window(label)?;
        let h = w.hwnd().ok()?;
        let mut r = RECT::default();
        unsafe { GetWindowRect(h.0 as isize, &mut r) };
        Some(r)
    };

    // The panel sits on whichever side of the capsule has room, so the gap and the
    // side must both be read from the actual rects rather than assumed.
    let gap_of = |c: &RECT, p: &RECT| -> i32 {
        if p.right <= c.left {
            c.left - p.right
        } else if p.left >= c.right {
            p.left - c.right
        } else {
            -1 // overlapping; never acceptable
        }
    };
    let side_of = |c: &RECT, p: &RECT| -> &'static str {
        if p.right <= c.left {
            "left"
        } else {
            "right"
        }
    };

    let mut followed = false;
    match (rect_of("capsule"), rect_of("panel")) {
        (Some(_), Some(_)) => {
            // Retried for the same reason stage 1 is: the first synthetic click can
            // be swallowed (here, right after the panel took focus, so the capsule's
            // webview never received the mousedown and start_drag was never called).
            // A harness that reports a false failure is worse than no harness. The
            // attempt number is logged so that a flaky run stays VISIBLE rather than
            // being quietly papered over by the retry.
            for attempt in 1..=3 {
                let (cb, pb) = match (rect_of("capsule"), rect_of("panel")) {
                    (Some(c), Some(p)) => (c, p),
                    _ => break,
                };
                let gap_before = gap_of(&cb, &pb);
                let side_before = side_of(&cb, &pb);
                let (cx3, cy3) = center(hwnd);
                log(format!(
                    "[SIM 3/5] drag with the panel open, attempt #{attempt} from ({cx3},{cy3})"
                ));
                unsafe { SetCursorPos(cx3, cy3) };
                nap(300);
                where_is_the_cursor(&format!("3/5 #{attempt}"), hwnd);

                let moves_before = MOVES.load(Ordering::SeqCst);
                unsafe { mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0) };
                nap(150);
                for step in 1..=8 {
                    unsafe { SetCursorPos(cx3 - step * 25, cy3) };
                    nap(40);
                }
                unsafe { mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0) };
                nap(900);

                let (ca, pa) = match (rect_of("capsule"), rect_of("panel")) {
                    (Some(c), Some(p)) => (c, p),
                    _ => break,
                };
                let cap_dx = ca.left - cb.left;
                let pan_dx = pa.left - pb.left;
                let gap_after = gap_of(&ca, &pa);
                let side_after = side_of(&ca, &pa);
                // "Followed" must NOT be written as "moved by the same dx".
                // `panel_anchor` deliberately flips the panel to the other side when
                // the capsule is dragged so far left that the preferred side no
                // longer has room, and a flip is a correct follow - it just produces
                // a different dx. Requiring equal dx made that correct flip look
                // like a failure, and only when the capsule happened to start near
                // the left edge, so it read as intermittent flakiness instead of a
                // bad assertion.
                let flipped = side_before != side_after;
                let tracks_y = pa.top == pb.top;
                let moved = MOVES.load(Ordering::SeqCst) > moves_before && cap_dx != 0;

                if !moved {
                    log(format!(
                        "[SIM 3/5] attempt #{attempt} moved nothing (the click was swallowed) -> retrying"
                    ));
                    continue;
                }

                followed = gap_after == gap_before && (pan_dx == cap_dx || flipped) && tracks_y;
                log(format!(
                    "[SIM 3/5 FOLLOW] attempt #{attempt} capsule dx={cap_dx} panel dx={pan_dx} side {side_before}->{side_after} gap {gap_before}->{gap_after} top {}=={}",
                    pa.top, pb.top
                ));
                log(format!(
                    "[SIM 3/5 VERDICT] {}",
                    if followed {
                        "PASS - the panel tracked the capsule (a side flip is allowed) and the gap is unchanged"
                    } else {
                        "FAIL - the panel did not follow the capsule correctly"
                    }
                ));
                break;
            }

            if !followed {
                log(
                    "[SIM 3/5 VERDICT] FAIL - the capsule never moved across 3 attempts, so following was never exercised"
                        .to_string(),
                );
            }
        }
        _ => log("[SIM 3/5 VERDICT] SKIPPED - the panel was not open".to_string()),
    }

    // --- stage 4: focus steal. Product decision CHANGED on 2026-09-28 (§七 #15):
    //     the panel used to float until explicitly dismissed; it now HIDES when it
    //     loses focus, so this expectation flipped from true to false.
    //     Show and focus it first: stage 3 dragged the capsule, which can leave the
    //     panel visible-but-unfocused, and this assertion is about THIS steal.
    let panel_before = match app.panel() {
        Some(p) => {
            let _ = p.show();
            let _ = p.set_focus();
            nap(600);
            p.is_visible().unwrap_or(false)
        }
        None => false,
    };
    log(format!("[SIM 4/5] panel visible before focus steal: {panel_before}"));
    unsafe { SetForegroundWindow(GetDesktopWindow()) };
    // Long enough to clear PANEL_BLUR_GRACE (1.5s) plus two unfocused polls (~0.8s).
    nap(3000);
    let fg_after_steal = unsafe { GetForegroundWindow() };
    let panel_hwnd_after = app
        .panel()
        .and_then(|p| p.hwnd().ok())
        .map(|h| h.0 as isize)
        .unwrap_or(0);
    log(format!(
        "[SIM 4/5] foreground after steal={fg_after_steal:#x} panel={panel_hwnd_after:#x}"
    ));
    let panel_after = app
        .panel()
        .map(|w| w.is_visible().unwrap_or(false))
        .unwrap_or(false);
    log(format!(
        "[SIM 4/5] panel visible after focus steal: {panel_after} (must be false - it now auto-hides on blur)"
    ));

    // --- stage 4b: hiding must be reversible. After the auto-hide a fresh click
    //     on the capsule has to bring the panel back (toggle's "hidden -> reopen"
    //     branch), otherwise the new blur behaviour would make the panel
    //     unreachable until the app restarts. Stage 5 closes a *visible* panel
    //     this way, which is the normal close path again.
    let mut reopened = false;
    if !panel_after && app.panel().is_some() {
        // Already >700ms past the hide (stage 4 waits 3000ms), so this click is
        // past PANEL_HIDDEN_TTL and must reopen rather than count as a close.
        // Retried like stages 1-3: stray input at the machine (a human click, a
        // second harness) can land between our click and the check and leave the
        // panel closed again, which would report a false failure.
        for attempt in 1..=3 {
            let (cx4, cy4) = center(hwnd);
            log(format!("[SIM 4b] reopen click #{attempt} at ({cx4},{cy4})"));
            unsafe { SetCursorPos(cx4, cy4) };
            nap(300);
            unsafe { mouse_event(MOUSEEVENTF_LEFTDOWN, 0, 0, 0, 0) };
            nap(250);
            unsafe { mouse_event(MOUSEEVENTF_LEFTUP, 0, 0, 0, 0) };
            nap(1500);
            let visible_now = app
                .panel()
                .map(|w| w.is_visible().unwrap_or(false))
                .unwrap_or(false);
            log(format!(
                "[SIM 4b] attempt #{attempt} panel visible after reopen click: {visible_now}"
            ));
            if visible_now {
                reopened = true;
                break;
            }
            log(format!(
                "[SIM 4b] attempt #{attempt} did not leave the panel open (stray input?) -> retrying"
            ));
        }
    }

    // --- stage 5: explicit close, which still destroys the window (hiding is
    //     reversible, closing is not). Retried for the same reason as 4b.
    let mut closed = false;
    for attempt in 1..=3 {
        if let Some(p) = app.panel() {
            let _ = p.close();
        }
        nap(700);
        if app.panel().is_none() {
            closed = true;
            break;
        }
        log(format!(
            "[SIM 5/5] attempt #{attempt} the panel is still there (stray input?) -> retrying"
        ));
    }
    log(format!("[SIM 5/5] explicit close worked: {closed}"));

    let moves = MOVES.load(Ordering::SeqCst);
    let clicks = CLICKS.load(Ordering::SeqCst);
    let downs = MOUSEDOWNS.load(Ordering::SeqCst);
    let opened = PANEL_OPENED.load(Ordering::SeqCst);
    let hides_on_blur = !panel_after;
    log(format!(
        "[SIM VERDICT] drag_moves={moves} mousedowns={downs} clicks={clicks} panel_opened={opened} panel_follows={followed} panel_visible_before={panel_before} panel_hides_on_focus_loss={hides_on_blur} panel_reopens_after_hide={reopened} explicit_close={closed} => {}",
        if moves > 0
            && clicks > 0
            && opened > 0
            && followed
            && panel_before
            && hides_on_blur
            && reopened
            && closed
        {
            "PASS - drag, click, panel open, panel follows the capsule, auto-hides on focus loss, reopens on the next click, explicit close"
        } else {
            "INCOMPLETE - see the individual lines above"
        }
    ));
}

const PANEL_LABEL: &str = "panel";

/// The panel window's two handles, fetched together.
///
/// They have to be fetched **separately** from now on. The AI view (R9) uses
/// `Window::add_child` to embed a site webview *inside* the panel, and from that
/// moment the panel window holds **two** webviews. `Manager::get_webview_window()`
/// decides by `Window::is_webview_window()`, i.e. "exactly one webview per window"
/// (`tauri-2.11.5/src/lib.rs:576`), so it answers `None` for the panel while a
/// view is open - and the panel's whole core (focus-loss auto-hide,
/// `toggle_panel`, the pixel sampler, `arm_panel`) is built on that query.
///
/// The window and its own webview both stay alive and keep working, so the panel
/// is reached through `panel()`: window operations on `win`, DOM on `wv`.
/// Measured 2026-10-16: `get_window`/`get_webview` both `Some`, and
/// `hide`/`show`/`is_visible`/`outer_position` all behave while a child is attached.
/// `Panel::hwnd` hands back this instead of a bare `isize` so every call site
/// keeps the `.hwnd().ok().map(|h| h.0 as isize)` shape it had with
/// `WebviewWindow`, rather than each one having to be rewritten.
struct PanelHwnd(isize);

#[derive(Clone)]
struct Panel {
    win: tauri::Window,
    wv: tauri::Webview,
}

impl Panel {
    fn show(&self) -> tauri::Result<()> {
        self.win.show()
    }
    fn hide(&self) -> tauri::Result<()> {
        self.win.hide()
    }
    fn close(&self) -> tauri::Result<()> {
        self.win.close()
    }
    fn destroy(&self) -> tauri::Result<()> {
        self.win.destroy()
    }
    fn set_focus(&self) -> tauri::Result<()> {
        self.win.set_focus()
    }
    fn is_visible(&self) -> tauri::Result<bool> {
        self.win.is_visible()
    }
    fn outer_position(&self) -> tauri::Result<tauri::PhysicalPosition<i32>> {
        self.win.outer_position()
    }
    fn set_position(&self, p: tauri::PhysicalPosition<i32>) -> tauri::Result<()> {
        self.win.set_position(p)
    }
    fn scale_factor(&self) -> tauri::Result<f64> {
        self.win.scale_factor()
    }
    fn set_always_on_top(&self, on: bool) -> tauri::Result<()> {
        self.win.set_always_on_top(on)
    }
    fn set_ignore_cursor_events(&self, on: bool) -> tauri::Result<()> {
        self.win.set_ignore_cursor_events(on)
    }
    fn start_dragging(&self) -> tauri::Result<()> {
        self.win.start_dragging()
    }
    fn hwnd(&self) -> tauri::Result<PanelHwnd> {
        self.win.hwnd().map(|h| PanelHwnd(h.0 as isize))
    }
    fn eval(&self, js: &str) -> tauri::Result<()> {
        self.wv.eval(js)
    }
    /// The raw window, for the one thing this type cannot wrap: `add_child`,
    /// which is how the AI view (R9) gets embedded.
    fn window(&self) -> &tauri::Window {
        &self.win
    }
}

/// Every panel lookup goes through this. See `Panel` for why the old
/// `get_webview_window("panel")` cannot be used once an AI view is open.
trait PanelAccess {
    fn panel(&self) -> Option<Panel>;
}

impl PanelAccess for AppHandle {
    fn panel(&self) -> Option<Panel> {
        Some(Panel {
            win: self.get_window(PANEL_LABEL)?,
            wv: self.get_webview(PANEL_LABEL)?,
        })
    }
}

/// `eval_string`/`js_str` used to take a `&WebviewWindow`. With an AI view open
/// the panel is no longer one, and an AI view itself is a bare `Webview`, so eval
/// is expressed against whichever handle is at hand instead of one concrete type.
trait DomEval {
    fn eval_js(
        &self,
        js: String,
        cb: Box<dyn Fn(String) + Send + 'static>,
    ) -> tauri::Result<()>;
}

impl DomEval for tauri::WebviewWindow {
    fn eval_js(
        &self,
        js: String,
        cb: Box<dyn Fn(String) + Send + 'static>,
    ) -> tauri::Result<()> {
        self.eval_with_callback(js, cb)
    }
}

impl DomEval for tauri::Webview {
    fn eval_js(
        &self,
        js: String,
        cb: Box<dyn Fn(String) + Send + 'static>,
    ) -> tauri::Result<()> {
        self.eval_with_callback(js, cb)
    }
}

impl DomEval for Panel {
    fn eval_js(
        &self,
        js: String,
        cb: Box<dyn Fn(String) + Send + 'static>,
    ) -> tauri::Result<()> {
        self.wv.eval_with_callback(js, cb)
    }
}

/// One JS expression, with its string result. Used by `pin_selftest` to click the
/// real 📌 button and to read its `aria-pressed` back - claims about the DOM can
/// only be settled by the DOM.
fn eval_string<W: DomEval + ?Sized>(window: &W, js: &str) -> Option<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    window
        .eval_js(
            js.to_string(),
            Box::new(move |s| {
                let _ = tx.send(s);
            }),
        )
        .ok()?;
    rx.recv_timeout(Duration::from_secs(3)).ok()
}

/// [P1]–[P9] (docs/REQUIREMENTS.md): the 📌 pin (R4).
///
/// State transitions are driven through the Rust side; the button itself is
/// clicked through the panel's DOM for [P8], [P4] and [P7], because "the handler
/// is wired to the button" and "clicking 📌 must not start a window drag" are
/// claims no direct call can settle. [P9] reads the *computed* transform, so it
/// settles "the pin really turned" the same way.
fn pin_selftest(app: AppHandle) {
    let nap = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
    log("---- PIN SELFTEST (P1-P9) ----".to_string());

    let pinned = || PANEL_PINNED.load(Ordering::SeqCst);
    let visible = |app: &AppHandle| -> bool {
        app.panel()
            .map(|w| w.is_visible().unwrap_or(false))
            .unwrap_or(false)
    };
    let gone = |app: &AppHandle| -> bool { app.panel().is_none() };
    let position = |app: &AppHandle| -> (i32, i32) {
        app.panel()
            .and_then(|w| w.outer_position().ok())
            .map(|p| (p.x, p.y))
            .unwrap_or((0, 0))
    };
    let report = |label: &str, ok: bool, detail: String| {
        log(format!(
            "[{label} VERDICT] {} - {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
    };

    // Bring the panel up and prove the watcher is ARMED: every "it stayed
    // visible" below would otherwise pass vacuously on an unarmed watcher.
    let arm = |app: &AppHandle| -> bool {
        for _ in 0..30 {
            if visible(app) {
                break;
            }
            toggle_panel(app);
            nap(500);
        }
        let Some(p) = app.panel() else {
            return false;
        };
        let _ = p.show();
        let _ = p.set_focus();
        for _ in 0..15 {
            if PANEL_ARMED.load(Ordering::SeqCst) {
                return true;
            }
            nap(100);
        }
        PANEL_ARMED.load(Ordering::SeqCst)
    };

    // The same focus steal [SIM 4/5] uses; returns whether the panel survived it.
    let steal = |app: &AppHandle| -> bool {
        unsafe { SetForegroundWindow(GetDesktopWindow()) };
        // PANEL_BLUR_GRACE (1.5s) + two unfocused polls (~0.8s) + headroom.
        nap(3000);
        visible(app)
    };

    // Click 📌 through the panel's own DOM, then wait for the invoke round-trip.
    // Returns the pin state that actually landed.
    let click_pin = |app: &AppHandle| -> bool {
        let Some(p) = app.panel() else {
            return pinned();
        };
        let mut ready = false;
        for _ in 0..25 {
            // eval_with_callback hands back the JSON form, so a JS string arrives
            // as "\"true\"" - compare on the unquoted text.
            let probe = eval_string(&p, "String(!!document.getElementById('pin'))")
                .map(|s| s.trim_matches('"').to_string());
            if probe.as_deref() == Some("true") {
                ready = true;
                break;
            }
            nap(150);
        }
        if !ready {
            log("[P8] the #pin button never appeared in the panel DOM".to_string());
            return pinned();
        }
        let before = pinned();
        eval_string(
            &p,
            "(() => { const el = document.getElementById('pin'); el.dispatchEvent(new MouseEvent('mousedown', {bubbles:true, button:0})); el.dispatchEvent(new MouseEvent('click', {bubbles:true, button:0})); return 'clicked'; })()",
        );
        let want = !before;
        for _ in 0..30 {
            if pinned() == want {
                break;
            }
            nap(100);
        }
        pinned()
    };

    // The computed transform of 📌: `none` while unpinned, a rotation matrix
    // while pinned (R5). `eval_with_callback` hands the value back JSON-encoded,
    // so the surrounding quotes are stripped before it is compared.
    let transform = |app: &AppHandle| -> Option<String> {
        app.panel()
            .and_then(|p| {
                eval_string(&p, "getComputedStyle(document.getElementById('pin')).transform")
            })
            .map(|s| s.trim_matches('"').to_string())
    };

    // --- [P1] a fresh panel is unpinned by default, and it is armed.
    let armed = arm(&app);
    let p1 = !pinned() && armed;
    report("P1", p1, format!("pinned={} armed={armed}", pinned()));

    // --- baseline for [P7]: unpinned, a focus steal HIDES the panel.
    let base_before = visible(&app);
    let base_after = steal(&app);
    let baseline = base_before && !base_after;
    log(format!(
        "[PIN BASELINE] visible_before={base_before} visible_after_steal={base_after} (must hide: [P7] has to return here)"
    ));

    // --- [P8] clicking 📌 pins it and must not touch the drag path or the frame.
    arm(&app);
    let drag0 = DRAG_REQ.load(Ordering::SeqCst);
    let opened0 = PANEL_OPENED.load(Ordering::SeqCst);
    let pos0 = position(&app);
    let p8_pin = click_pin(&app);
    let pressed = app
        .panel()
        .and_then(|p| eval_string(&p, "document.getElementById('pin').getAttribute('aria-pressed')"))
        .map(|s| s.trim_matches('"').to_string());
    nap(400);
    let drag1 = DRAG_REQ.load(Ordering::SeqCst);
    let opened1 = PANEL_OPENED.load(Ordering::SeqCst);
    let pos1 = position(&app);
    let p8 = p8_pin
        && pressed.as_deref() == Some("true")
        && drag1 == drag0
        && pos1 == pos0
        && opened1 == opened0;
    report(
        "P8",
        p8,
        format!(
            "pinned={p8_pin} aria-pressed={pressed:?} start_drag {drag0}->{drag1} pos {pos0:?}->{pos1:?} panel_opened {opened0}->{opened1}"
        ),
    );

    // --- [P9] pinned has to read as a SHAPE change, not only a tint: the pin
    //     turns. Read once the 0.15s transition has settled.
    nap(400);
    let t_on = transform(&app);
    let p9_on = t_on
        .as_deref()
        .map(|t| t != "none" && !t.is_empty())
        .unwrap_or(false);

    // --- [P2] pinned: the very same focus steal leaves it visible.
    let p2_vis = steal(&app);
    let p2 = p2_vis && pinned();
    report(
        "P2",
        p2,
        format!("still visible after focus loss={p2_vis} (pinned={})", pinned()),
    );

    // --- [P3] while pinned, ✕ (close_panel) still destroys the window.
    let mut p3 = false;
    for _ in 0..3 {
        close_panel(app.clone());
        nap(700);
        if gone(&app) {
            p3 = true;
            break;
        }
    }
    report(
        "P3",
        p3,
        "window destroyed by close_panel while pinned".to_string(),
    );

    // --- [P5] reopening builds a NEW window, and pin state is per window.
    arm(&app);
    let p5 = !pinned();
    report(
        "P5",
        p5,
        format!("pinned right after reopen = {}", pinned()),
    );

    // --- [P4] pinned again, a capsule toggle still takes the close branch.
    let p4_pin = click_pin(&app);
    let vis_before_toggle = visible(&app);
    toggle_panel(&app);
    let mut p4_gone = false;
    for _ in 0..15 {
        if gone(&app) {
            p4_gone = true;
            break;
        }
        nap(300);
    }
    report(
        "P4",
        p4_pin && vis_before_toggle && p4_gone,
        format!("pinned={p4_pin} visible_before_toggle={vis_before_toggle} window_gone={p4_gone}"),
    );

    // --- [P6] Esc still closes: the key handler is wired to close_panel.
    arm(&app);
    if let Some(p) = app.panel() {
        eval_string(
            &p,
            "window.dispatchEvent(new KeyboardEvent('keydown', {key: 'Escape', bubbles: true}))",
        );
    }
    let mut p6 = false;
    for _ in 0..15 {
        if gone(&app) {
            p6 = true;
            break;
        }
        nap(300);
    }
    report("P6", p6, "window destroyed by an Escape keydown".to_string());

    // --- [P7] unpinning (a second 📌 click) restores the auto-hide.
    arm(&app);
    let p7_first = click_pin(&app);
    let p7_second = click_pin(&app);
    // [P9] second half: unpinning has to put the pin back where it started.
    nap(400);
    let t_off = transform(&app);
    let p9_off = t_off.as_deref() == Some("none");
    let vis_before_steal = visible(&app);
    let vis_after_steal = steal(&app);
    let p7 = p7_first && !p7_second && vis_before_steal && !vis_after_steal;
    report(
        "P7",
        p7,
        format!(
            "pin {p7_first}->{p7_second} visible_before_steal={vis_before_steal} visible_after_steal={vis_after_steal}"
        ),
    );

    // --- [P9] the pin turned while pinned and turned back when released.
    let p9 = p9_on && p9_off;
    report(
        "P9",
        p9,
        format!(
            "transform pinned={t_on:?} unpinned={t_off:?} (want a rotation matrix, then none)"
        ),
    );

    let all = p1 && baseline && p2 && p3 && p4_gone && p4_pin && p5 && p6 && p7 && p8 && p9;
    log(format!(
        "[PIN SELFTEST VERDICT] {} => P1={} P2={} P3={} P4={} P5={} P6={} P7={} P8={} P9={} baseline_hides={baseline}",
        if all { "PASS" } else { "FAIL" },
        yes(p1),
        yes(p2),
        yes(p3),
        yes(p4_pin && p4_gone),
        yes(p5),
        yes(p6),
        yes(p7),
        yes(p8),
        yes(p9),
    ));
}

fn yes(ok: bool) -> &'static str {
    if ok {
        "PASS"
    } else {
        "FAIL"
    }
}

// ------------------------------------------------------------- persistence

/// Plain `x,y` text: the whole payload is two integers, so no JSON dependency is
/// warranted.
fn position_file(app: &AppHandle) -> Option<std::path::PathBuf> {
    app.path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("capsule-position.txt"))
}

fn save_position(app: &AppHandle, x: i32, y: i32) {
    let Some(path) = position_file(app) else {
        log("[POS] save skipped: no config dir".to_string());
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    match std::fs::write(&path, format!("{x},{y}\n")) {
        Ok(_) => log(format!("[POS] saved ({x},{y}) -> {}", path.display())),
        Err(e) => log(format!("[POS] save failed: {e}")),
    }
}

fn load_position(app: &AppHandle) -> Option<(i32, i32)> {
    let path = position_file(app)?;
    let text = std::fs::read_to_string(&path).ok()?;
    let (xs, ys) = text.trim().split_once(',')?;
    Some((xs.trim().parse().ok()?, ys.trim().parse().ok()?))
}

// `virtual_screen()` and `position_is_usable()` - the rule that a saved position
// only had to overlap the virtual screen by 24px - are gone. Restore now clamps
// into the nearest monitor's work area (§七 #14B), which covers a removed display
// and a capsule stranded under the taskbar with a single rule instead of two,
// and actually moves the window instead of silently accepting a sliver.

// ----------------------------------------------------------- favorites selftest

/// ZT_FAV=1: exercise [F1]–[F5] against the real store and clipboard, then the
/// caller exits the process. F3 deliberately reads the clipboard from an
/// external powershell so "we wrote it" is not the only evidence.
fn favorites_selftest(app: AppHandle) {
    // Start from a clean slate so counts are deterministic.
    let path = app
        .path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("favorites.json"));
    if let Some(p) = &path {
        let _ = std::fs::remove_file(p);
    }

    // [F1] add -> list N+1
    let r = favorites::favorites_add(app.clone(), "hello fav".into());
    let after_add = match r {
        Ok(items) => items,
        Err(e) => {
            log(format!("[F1 VERDICT] FAIL - add error: {e}"));
            return;
        }
    };
    let f1 = after_add.len() == 1 && after_add[0].text == "hello fav";
    log(format!(
        "[F1 VERDICT] {} - list has {} item(s)",
        if f1 { "PASS" } else { "FAIL" },
        after_add.len()
    ));

    // [F2] empty and oversized rejected
    let empty = favorites::favorites_add(app.clone(), String::new());
    let big = favorites::favorites_add(app.clone(), "x".repeat(64 * 1024 + 1));
    let after_bad = favorites::favorites_list(app.clone());
    let f2 = empty.is_err() && big.is_err() && after_bad.len() == 1;
    log(format!(
        "[F2 VERDICT] {} - empty_rejected={} oversize_rejected={} list_len={}",
        if f2 { "PASS" } else { "FAIL" },
        empty.is_err(),
        big.is_err(),
        after_bad.len()
    ));

    // [F4] remove -> one fewer, file in sync
    let id = after_bad[0].id.clone();
    let after_rm = favorites::favorites_remove(app.clone(), id.clone());
    let f4 = matches!(&after_rm, Ok(items) if items.is_empty());
    let file_empty = favorites::favorites_list(app.clone()).is_empty();
    log(format!(
        "[F4 VERDICT] {} - remove ok={} file_empty={}",
        if f4 && file_empty { "PASS" } else { "FAIL" },
        f4,
        file_empty
    ));

    // Re-seed one item for F3/F5
    let seeded = favorites::favorites_add(app.clone(), "copy-me-αβ".into())
        .expect("re-seed add must succeed");
    let copy_id = seeded[0].id.clone();

    // [F3] copy -> external process reads the same bytes
    match favorites::favorites_copy(app.clone(), copy_id.clone()) {
        Ok(()) => {
            let out = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-Clipboard -Raw",
                ])
                .output();
            let (got, stderr_len) = match &out {
                Ok(o) => {
                    let s = String::from_utf8_lossy(&o.stdout);
                    (
                        s.trim_end_matches(['\r', '\n']).to_string(),
                        o.stderr.len(),
                    )
                }
                Err(e) => {
                    log(format!("[F3 VERDICT] FAIL - powershell error: {e}"));
                    (String::new(), 0)
                }
            };
            let f3 = got == "copy-me-αβ";
            log(format!(
                "[F3 VERDICT] {} - external clipboard {:?} (stderr_len={stderr_len})",
                if f3 { "PASS" } else { "FAIL" },
                got
            ));
        }
        Err(e) => log(format!("[F3 VERDICT] FAIL - copy error: {e}")),
    }

    // [F5] persistence round-trip: list re-reads from disk (load_store is called
    // on every command, so a fresh list already proves the file parses).
    let reloaded = favorites::favorites_list(app.clone());
    let f5 = reloaded.len() == 1 && reloaded[0].text == "copy-me-αβ";
    log(format!(
        "[F5 VERDICT] {} - reload len={} text_ok={}",
        if f5 { "PASS" } else { "FAIL" },
        reloaded.len(),
        reloaded.first().map(|i| i.text.as_str()) == Some("copy-me-αβ")
    ));

    // Leave the store clean for the user's real data.
    let _ = favorites::favorites_remove(app, copy_id);
    let _ = path.map(|p| std::fs::remove_file(p));
    log("[FAV SELFTEST] done".to_string());
}

// ------------------------------------------------------------ todos selftest

/// ZT_TODO=1: exercise [D1]–[D5] against the real store. Uses a fixed far-future
/// date so real "today" data is never touched; cleans up the whole file at the end.
fn todos_selftest(app: AppHandle) {
    const D: &str = "2099-01-01";
    const OTHER: &str = "2099-01-02";

    let path = app
        .path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("todos.json"));
    if let Some(p) = &path {
        let _ = std::fs::remove_file(p);
    }

    // [D1] add -> list N+1 on that day
    let r = todos::todos_add(app.clone(), D.into(), "task alpha".into());
    let after_add = match r {
        Ok(items) => items,
        Err(e) => {
            log(format!("[D1 VERDICT] FAIL - add error: {e}"));
            return;
        }
    };
    let d1 = after_add.len() == 1 && !after_add[0].done;
    log(format!(
        "[D1 VERDICT] {} - list has {} item(s)",
        if d1 { "PASS" } else { "FAIL" },
        after_add.len()
    ));

    // [D2] empty and oversized rejected
    let empty = todos::todos_add(app.clone(), D.into(), String::new());
    let big = todos::todos_add(app.clone(), D.into(), "x".repeat(64 * 1024 + 1));
    let after_bad = todos::todos_list(app.clone(), D.into()).unwrap_or_default();
    let d2 = empty.is_err() && big.is_err() && after_bad.len() == 1;
    log(format!(
        "[D2 VERDICT] {} - empty_rejected={} oversize_rejected={} list_len={}",
        if d2 { "PASS" } else { "FAIL" },
        empty.is_err(),
        big.is_err(),
        after_bad.len()
    ));

    // [D3] toggle sets done + done_at, second toggle clears both
    let id = after_bad[0].id.clone();
    let t1 = todos::todos_toggle(app.clone(), D.into(), id.clone());
    let done_true = matches!(&t1, Ok(items) if items[0].done && items[0].done_at.is_some());
    let t2 = todos::todos_toggle(app.clone(), D.into(), id.clone());
    let done_false = matches!(&t2, Ok(items) if !items[0].done && items[0].done_at.is_none());
    let d3 = done_true && done_false;
    log(format!(
        "[D3 VERDICT] {} - first_done={} second_undone={}",
        if d3 { "PASS" } else { "FAIL" },
        done_true,
        done_false
    ));

    // [D4] remove -> empty for that day, file in sync
    let after_rm = todos::todos_remove(app.clone(), D.into(), id.clone());
    let d4 = matches!(&after_rm, Ok(items) if items.is_empty());
    let file_ok = todos::todos_list(app.clone(), D.into()).unwrap_or_default().is_empty();
    log(format!(
        "[D4 VERDICT] {} - remove_empty={} file_empty={}",
        if d4 && file_ok { "PASS" } else { "FAIL" },
        d4,
        file_ok
    ));

    // [D5] date isolation: a different day is empty even after seeding D
    let _ = todos::todos_add(app.clone(), D.into(), "seed-for-isolation".into());
    let other = todos::todos_list(app.clone(), OTHER.into()).unwrap_or_default();
    let d5 = other.is_empty();
    log(format!(
        "[D5 VERDICT] {} - other_day_len={}",
        if d5 { "PASS" } else { "FAIL" },
        other.len()
    ));

    // Cleanup: drop the whole file (only contains fixed test dates).
    let _ = path.map(|p| std::fs::remove_file(p));
    log("[TODO SELFTEST] done".to_string());
}

// ------------------------------------------------------- calendar selftest

/// `eval_with_callback` hands values back JSON-encoded, so a JS string arrives
/// quoted; strip exactly one level of quoting (and its escapes). Fingerprints
/// returned to this fn are deliberately quote-free, so one pass is enough.
fn js_str<W: DomEval + ?Sized>(window: &W, js: &str) -> Option<String> {
    let raw = eval_string(window, js)?;
    let s = raw.trim().to_string();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        Some(s[1..s.len() - 1].replace("\\\"", "\"").replace("\\\\", "\\"))
    } else {
        Some(s)
    }
}

/// Brings the panel up and waits for its seven nav buttons — the precondition
/// for every DOM assertion in [C3]/[C5]/[C6]/[A7]. A missing window is a failure
/// the caller reports, never a panic.
///
/// The count is 7 since the AI tab (R9) landed. It tracks the navigation, so it
/// moves with it: 5 → 6 (日历) → 7 (AI). It is not a pixel expectation and it is
/// not a tolerance to loosen when something breaks.
fn arm_panel(app: &AppHandle) -> Option<Panel> {
    for _ in 0..30 {
        let visible = app
            .panel()
            .and_then(|w| w.is_visible().ok())
            .unwrap_or(false);
        if visible {
            break;
        }
        toggle_panel(app);
        std::thread::sleep(Duration::from_millis(500));
    }
    let p = app.panel()?;
    let _ = p.show();
    let _ = p.set_focus();
    for _ in 0..40 {
        if eval_string(&p, "String(document.querySelectorAll('#nav button').length)")
            .map(|s| s.trim_matches('"') == "7")
            .unwrap_or(false)
        {
            return Some(p);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Some(p)
}

/// ZT_CAL=1: [C1] lunar/term/holiday anchors, [C2] out-of-range degrade,
/// [C4] the `daily.json` round-trip, then [C3]/[C5]/[C6] settled by the panel's
/// own DOM (nav, list render, grid render, grid→list jump, the real 400ms
/// autosave). [C7] is the regression run wrapped around this seam.
fn cal_selftest(app: AppHandle) {
    let nap = |ms: u64| std::thread::sleep(Duration::from_millis(ms));
    let mut passes = 0usize;
    let mut fails = 0usize;
    let mut ck = |label: &str, ok: bool, detail: String| {
        if ok {
            passes += 1;
        } else {
            fails += 1;
        }
        log(format!(
            "[{label} VERDICT] {} - {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
    };

    log("---- CALENDAR SELFTEST (C1-C6) ----".to_string());

    // [C1] anchors --------------------------------------------------------
    let lunar_anchors: &[(&str, u32, u32, u32, &str)] = &[
        ("cny-2024", 2024, 2, 10, "正月初一"),
        ("cny-2025", 2025, 1, 29, "正月初一"),
        ("cny-2026", 2026, 2, 17, "正月初一"),
        ("cny-2027", 2027, 2, 6, "正月初一"),
        ("cny-2028", 2028, 1, 26, "正月初一"),
        ("leap-2025", 2025, 7, 25, "闰六月初一"),
        ("bayue-1", 2026, 9, 11, "八月初一"),
        ("jiuyue-1", 2026, 10, 10, "九月初一"),
        ("jiuyue-30", 2026, 11, 8, "九月三十"),
        ("mid-autumn-2025", 2025, 10, 6, "八月十五"),
    ];
    let term_anchors: &[(&str, u32, u32, u32, &str)] = &[
        ("bailu-2024", 2024, 9, 7, "白露"),
        ("chunfen-2026", 2026, 3, 20, "春分"),
        ("liqiu-2027", 2027, 8, 8, "立秋"),
        ("hanlu-2027", 2027, 10, 8, "寒露"),
        ("lidong-2026", 2026, 11, 7, "立冬"),
        ("dongzhi-2026", 2026, 12, 22, "冬至"),
    ];
    let rest_anchors: &[(&str, u32, u32, u32, Option<bool>)] = &[
        ("cny-2026-10-01", 2026, 10, 1, Some(true)),
        ("cny-2026-10-07", 2026, 10, 7, Some(true)),
        ("makeup-2026-10-10", 2026, 10, 10, Some(false)),
        ("cny-2025-01-28", 2025, 1, 28, Some(true)),
        ("cny-2025-02-04", 2025, 2, 4, Some(true)),
        ("makeup-2025-01-26", 2025, 1, 26, Some(false)),
        ("gq-2025-10-01", 2025, 10, 1, Some(true)),
        ("gq-2025-10-08", 2025, 10, 8, Some(true)),
        ("makeup-2025-10-11", 2025, 10, 11, Some(false)),
        ("no-table-2026-09-30", 2026, 9, 30, None),
    ];

    let mut a_total = 0usize;
    let mut a_bad = 0usize;
    for (label, y, m, d, want) in lunar_anchors {
        a_total += 1;
        let got = match calendar::lunar_of(*y, *m, *d) {
            Some((mo, dy, _)) => format!("{mo}{dy}"),
            None => "<none>".to_string(),
        };
        let ok = got == *want;
        if !ok {
            a_bad += 1;
        }
        log(format!(
            "[C1] lunar {label} {y:04}-{m:02}-{d:02} = {got} (want {want}) {}",
            if ok { "PASS" } else { "FAIL" }
        ));
    }
    for (label, y, m, d, want) in term_anchors {
        a_total += 1;
        let got = calendar::term_of(*y, *m, *d).unwrap_or("<none>");
        let ok = got == *want;
        if !ok {
            a_bad += 1;
        }
        log(format!(
            "[C1] term {label} {y:04}-{m:02}-{d:02} = {got} (want {want}) {}",
            if ok { "PASS" } else { "FAIL" }
        ));
    }
    for (label, y, m, d, want) in rest_anchors {
        a_total += 1;
        let got = calendar::rest_kind(*y, *m, *d);
        let ok = got == *want;
        if !ok {
            a_bad += 1;
        }
        log(format!(
            "[C1] holiday {label} {y:04}-{m:02}-{d:02} = {got:?} (want {want:?}) {}",
            if ok { "PASS" } else { "FAIL" }
        ));
    }
    ck(
        "C1",
        a_bad == 0,
        format!("{a_total} anchors, {} mismatched", a_bad),
    );

    // [C2] out-of-range degrades ------------------------------------------
    let no_lunar = calendar::lunar_of(2023, 12, 31).is_none()
        && calendar::lunar_of(2029, 2, 14).is_none()
        && calendar::lunar_of(2026, 9, 30).is_some();
    let no_rest = calendar::rest_kind(2024, 10, 1).is_none()
        && calendar::rest_kind(2027, 10, 1).is_none()
        && calendar::rest_kind(2028, 10, 1).is_none();
    let bad_month = calendar::cal_month(2026, 0).is_err()
        && calendar::cal_month(2026, 13).is_err()
        && calendar::cal_month(2101, 9).is_err();
    let sep26 = calendar::cal_month(2026, 9);
    // 2026 HAS a built-in table (unlike 2024/2027/2028): September holds the
    // 09-25..09-27 中秋 break plus the 09-20 班 makeup day.
    let sep26_ok = matches!(&sep26, Ok(mm)
        if mm.days.len() == 30
            && mm.days[0].date == "2026-09-01"
            && mm.holiday_table
            && mm.rest_count == 3
            && mm.work_count == 1
            && mm.days[0].wd == 1
            && mm.days[29].date == "2026-09-30");
    let no_table_27 = matches!(&calendar::cal_month(2027, 10), Ok(mm)
        if !mm.holiday_table
            && mm.rest_count == 0
            && mm.work_count == 0
            && mm.days[0].rest.is_none());
    let sep25_ok = matches!(&calendar::cal_month(2025, 9), Ok(mm)
        if mm.holiday_table && mm.rest_count == 0 && mm.work_count == 1);
    ck(
        "C2",
        no_lunar && no_rest && bad_month && sep26_ok && no_table_27 && sep25_ok,
        format!(
            "lunar_out={} table_out={} month_err={} sep26={:?} no_table_2027={} sep25={}",
            no_lunar,
            no_rest,
            bad_month,
            sep26.as_ref().map(|m| (m.days.len(), m.holiday_table)),
            no_table_27,
            sep25_ok
        ),
    );

    // [C4] daily.json round-trip ------------------------------------------
    const D: &str = "2099-01-03";
    let todos_path = app
        .path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("todos.json"));
    let todos_before = todos_path.as_ref().and_then(|p| std::fs::read(p).ok());
    let _ = daily::daily_set(app.clone(), D.into(), String::new());

    let probe = "ZT_CAL autosave probe";
    let set = daily::daily_set(app.clone(), D.into(), probe.into());
    let got = daily::daily_get(app.clone(), D.into());
    let r1 = matches!(&set, Ok(s) if s == probe) && matches!(&got, Ok(s) if s == probe);
    log(format!(
        "[C4] set/get {D} -> {:?}",
        got.as_ref().map(|s| s.len())
    ));

    let r2 = matches!(&daily::daily_month(app.clone(), 2099, 1), Ok(map) if map.get(D) == Some(&probe.to_string()));
    let big = daily::daily_set(app.clone(), D.into(), "x".repeat(64 * 1024 + 1));
    let r3 = big.is_err()
        && matches!(&daily::daily_get(app.clone(), D.into()), Ok(s) if s == probe);
    let r4 = daily::daily_get(app.clone(), "2099/01/03".into()).is_err()
        && daily::daily_set(app.clone(), "nope".into(), "x".into()).is_err()
        && daily::daily_month(app.clone(), 2099, 13).is_err();
    let cleared = daily::daily_set(app.clone(), D.into(), String::new());
    let r5 = matches!(&cleared, Ok(s) if s.is_empty())
        && matches!(&daily::daily_get(app.clone(), D.into()), Ok(s) if s.is_empty())
        && matches!(&daily::daily_month(app.clone(), 2099, 1), Ok(map) if map.is_empty());
    let todos_after = todos_path.as_ref().and_then(|p| std::fs::read(p).ok());
    let r6 = todos_before == todos_after;
    ck(
        "C4",
        r1 && r2 && r3 && r4 && r5 && r6,
        format!(
            "roundtrip={} month={} oversize={} bad_date={} cleared={} todos_untouched={}",
            r1, r2, r3, r4, r5, r6
        ),
    );

    // [C3] [C5] [C6]: claims about the panel can only be settled by the DOM.
    match arm_panel(&app) {
        None => {
            for label in ["C3", "C5", "C6"] {
                ck(label, false, "the panel window never became available".to_string());
            }
        }
        Some(p) => {
            // [C3] seven nav items: AI (R9) sits right after 收藏夹.
            let nav = js_str(
                &p,
                "Array.from(document.querySelectorAll('#nav button')).map(b=>b.textContent).join(',')",
            )
            .unwrap_or_default();
            ck(
                "C3",
                nav == "监控,收藏夹,AI,待办,日历,计时器,启动",
                format!("nav = {nav}"),
            );

            // Open 日历 through the real nav button, then wait for the month.
            let _ = js_str(&p, "(()=>{const b=Array.from(document.querySelectorAll('#nav button')).find(x=>x.dataset.tab==='calendar');if(b)b.click();return 'ok';})()");
            let mut first = String::new();
            for _ in 0..60 {
                first = js_str(&p, "(()=>{const c=document.querySelector('.cal-card');return c?c.dataset.k:'';})()")
                    .unwrap_or_default();
                if !first.is_empty() {
                    break;
                }
                nap(200);
            }
            let parts: Vec<&str> = first.split('-').collect();
            let y = parts
                .first()
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let m = parts
                .get(1)
                .and_then(|s| s.parse::<u32>().ok())
                .unwrap_or(0);
            let month = if (1900..=2100).contains(&y) && (1..=12).contains(&m) {
                calendar::cal_month(y, m)
            } else {
                Err(format!("panel rendered an unreadable first date: {first}"))
            };
            let (days_len, first_date, lead) = match &month {
                Ok(mm) => (
                    mm.days.len(),
                    format!("{:04}-{:02}-01", mm.y, mm.m),
                    calendar::wd_mon0(mm.y, mm.m, 1) as usize,
                ),
                Err(_) => (0usize, String::new(), 0usize),
            };
            let month_ok = month.is_ok();

            let cards = js_str(&p, "String(document.querySelectorAll('.cal-card').length)")
                .unwrap_or_default();
            let vis = js_str(
                &p,
                "(()=>{const l=document.querySelector('.cal-list');if(!l)return '-1';const lr=l.getBoundingClientRect();let n=0;for(const c of l.querySelectorAll('.cal-card')){const r=c.getBoundingClientRect();if(r.bottom>lr.top+4&&r.top<lr.bottom-4)n++;}return String(n);})()",
            )
            .unwrap_or_default();
            // Entering 日历 must land on today: the selected card is today's,
            // and the one-shot jump put it fully inside the 3-card window
            // (day 8 would otherwise sit below the fold).
            let today_jump = js_str(
                &p,
                "(()=>{const s=document.querySelector('.cal-card.sel');const l=document.querySelector('.cal-list');if(!s||!l)return 'missing';const d=new Date();const pad=n=>String(n).padStart(2,'0');const want=d.getFullYear()+'-'+pad(d.getMonth()+1)+'-'+pad(d.getDate());const r=s.getBoundingClientRect(),lr=l.getBoundingClientRect();const vis=r.top>=lr.top-2&&r.bottom<=lr.bottom+2;return (s.dataset.k===want?'ok':'sel='+s.dataset.k)+'|'+(vis?'ok':'out');})()",
            )
            .unwrap_or_default();
            let list_ok = month_ok
                && first == first_date
                && cards == days_len.to_string()
                && vis == "3"
                && today_jump == "ok|ok";
            ck(
                "C6",
                list_ok,
                format!(
                    "month={y:04}-{m:02} first={first} (want {first_date}) cards={cards} (want {days_len}) visible={vis} (want 3) today_jump={today_jump} (want ok|ok)"
                ),
            );

            // Expand the first card: the 150px report box must really be there,
            // and its 400ms autosave must land in daily.json.
            let orig = daily::daily_get(app.clone(), first_date.clone()).unwrap_or_default();
            let _ = js_str(&p, "(()=>{const c=document.querySelector('.cal-card');if(c)c.click();return 'ok';})()");
            let mut opened = false;
            for _ in 0..30 {
                opened = js_str(&p, "String(!!document.querySelector('.cal-card.open textarea'))")
                    .unwrap_or_default()
                    == "true";
                if opened {
                    break;
                }
                nap(150);
            }
            let _ = js_str(&p, "(()=>{const ta=document.querySelector('.cal-card.open textarea');if(!ta)return 'no';ta.value='ZT_CAL autosave probe';ta.dispatchEvent(new Event('input',{bubbles:true}));return 'ok';})()");
            nap(1000);
            let saved = daily::daily_get(app.clone(), first_date.clone()).unwrap_or_default();
            let cnt = js_str(
                &p,
                "(()=>{const c=document.querySelector('.cal-card.open .cal-cnt');return c?c.textContent:'';})()",
            )
            .unwrap_or_default();
            // Put the day back exactly as we found it (it may hold real notes).
            let _ = daily::daily_set(app.clone(), first_date.clone(), orig.clone());
            ck(
                "C6",
                opened && saved == probe && cnt.contains("已自动保存"),
                format!(
                    "textarea={} stored={} counter={:?}",
                    opened,
                    saved == probe,
                    cnt
                ),
            );

            // [C5] grid view: header, cell count, then a real click on a day.
            let _ = js_str(&p, "(()=>{document.getElementById('cal-tgl').click();return 'ok';})()");
            let mut grid = false;
            for _ in 0..30 {
                grid = js_str(&p, "String(document.querySelectorAll('.cal-grid').length)")
                    .unwrap_or_default()
                    == "1";
                if grid {
                    break;
                }
                nap(150);
            }
            let head = js_str(
                &p,
                "Array.from(document.querySelectorAll('.cal-wdrow span')).map(s=>s.textContent).join('')",
            )
            .unwrap_or_default();
            let cells = js_str(&p, "String(document.querySelectorAll('.cal-gcell').length)")
                .unwrap_or_default();
            let blanks = js_str(&p, "String(document.querySelectorAll('.cal-gcell.blank').length)")
                .unwrap_or_default();
            let real = js_str(&p, "String(document.querySelectorAll('.cal-gcell:not(.blank)').length)")
                .unwrap_or_default();
            let grid_ok = grid
                && month_ok
                && head == "一二三四五六日"
                && cells == (days_len + lead).to_string()
                && blanks == lead.to_string()
                && real == days_len.to_string();
            ck(
                "C6",
                grid_ok,
                format!(
                    "grid={grid} head={head} cells={cells} (want {}) blanks={blanks} (want {lead}) days={real} (want {days_len})",
                    days_len + lead
                ),
            );

            // [C5] clicking a cell jumps back to the list with that day selected.
            let day = std::cmp::min(15, days_len);
            let target = format!("{y:04}-{m:02}-{day:02}");
            let _ = js_str(
                &p,
                &format!(
                    "(()=>{{const c=document.querySelector('.cal-gcell[data-k=\"{target}\"]');if(!c)return 'missing';c.click();return 'ok';}})()"
                ),
            );
            let mut jump = String::new();
            for _ in 0..40 {
                jump = js_str(
                    &p,
                    "(()=>{const g=document.querySelectorAll('.cal-grid').length;const s=document.querySelector('.cal-card.sel');return g+'|'+(s?s.dataset.k:'');})()",
                )
                .unwrap_or_default();
                if jump.starts_with("0|") {
                    break;
                }
                nap(150);
            }
            ck(
                "C5",
                jump == format!("0|{target}"),
                format!("grid|selected = {jump} (want 0|{target})"),
            );

            // Leave the panel where it was.
            let _ = js_str(
                &p,
                "(()=>{const b=Array.from(document.querySelectorAll('#nav button')).find(x=>x.dataset.tab==='monitor');if(b)b.click();return 'ok';})()",
            );
        }
    }

    log(format!(
        "[CAL SELFTEST VERDICT] {} - {passes} passed, {fails} failed (C1..C6)",
        if fails == 0 { "PASS" } else { "FAIL" }
    ));
}


// ---------------------------------------------------------- timer selftest

/// ZT_TIMER=1: exercise [K1]–[K7] then leave Idle + vertical. Short countdowns
/// only; the background loop is NOT required — we call `timer::tick` directly.
fn timer_selftest(app: AppHandle) {
    log("---- TIMER SELFTEST ----".to_string());
    let _ = timer::timer_stop(app.clone());

    // [K1] start 5s -> running, remaining ≈5
    let r = timer::timer_start(app.clone(), 5);
    let k1 = match &r {
        Ok(v) => v.active && v.running && v.remaining_secs >= 3 && v.remaining_secs <= 5,
        Err(_) => false,
    };
    log(format!(
        "[K1 VERDICT] {} - start(5) -> {:?}",
        if k1 { "PASS" } else { "FAIL" },
        r.as_ref().map(|v| (v.active, v.remaining_secs)).map_err(|e| e.clone())
    ));

    // [K6] shape: should be horizontal logical 160x48 (physical × scale)
    std::thread::sleep(Duration::from_millis(200));
    let scale_k = app
        .get_webview_window("capsule")
        .and_then(|w| w.scale_factor().ok())
        .unwrap_or(1.0);
    let exp_tw = phys_len(CAPSULE_TIMER_W, scale_k);
    let exp_th = phys_len(CAPSULE_TIMER_H, scale_k);
    let mut wr = RECT::default();
    if let Some(win) = app.get_webview_window("capsule") {
        if let Ok(h) = win.hwnd() {
            unsafe { GetWindowRect(h.0 as isize, &mut wr) };
        }
    }
    let ww = wr.right - wr.left;
    let wh = wr.bottom - wr.top;
    let k6 = ww == exp_tw && wh == exp_th && timer::is_horizontal();
    log(format!(
        "[K6 VERDICT] {} - rect={ww}x{wh} horizontal={} (want {exp_tw}x{exp_th} = {CAPSULE_TIMER_W}x{CAPSULE_TIMER_H} logical × {scale_k:.2})",
        if k6 { "PASS" } else { "FAIL" },
        timer::is_horizontal()
    ));

    // [K2] wall-clock advances: after ~2s remaining drops
    std::thread::sleep(Duration::from_millis(2100));
    let v2 = timer::view();
    let k2 = v2.active && v2.remaining_secs <= 3;
    log(format!(
        "[K2 VERDICT] {} - remaining after ~2s = {} (want <=3)",
        if k2 { "PASS" } else { "FAIL" },
        v2.remaining_secs
    ));

    // [K3] pause freezes, resume continues
    let paused = timer::timer_pause(app.clone());
    let rem_paused = paused.as_ref().map(|v| v.remaining_secs).unwrap_or(999);
    std::thread::sleep(Duration::from_millis(1200));
    let still = timer::view();
    let frozen = still.paused && still.remaining_secs == rem_paused;
    let resumed = timer::timer_resume(app.clone());
    let k3 = frozen && resumed.as_ref().map(|v| v.running).unwrap_or(false);
    log(format!(
        "[K3 VERDICT] {} - pause froze at {rem_paused}s still={} resume_running={}",
        if k3 { "PASS" } else { "FAIL" },
        still.remaining_secs,
        resumed.as_ref().map(|v| v.running).unwrap_or(false)
    ));

    // Drain any accidental fire from the short window, then [K4] stop -> idle
    let _ = timer::take_fired();
    let stopped = timer::timer_stop(app.clone());
    let k4 = stopped.as_ref().map(|v| !v.active).unwrap_or(false) && !timer::is_horizontal();
    log(format!(
        "[K4 VERDICT] {} - stop -> active={} horizontal={}",
        if k4 { "PASS" } else { "FAIL" },
        stopped.as_ref().map(|v| v.active).unwrap_or(true),
        timer::is_horizontal()
    ));

    // Shape back to vertical logical 48x160 (physical × scale)
    std::thread::sleep(Duration::from_millis(100));
    let (exp_bw, exp_bh) = capsule_phys(&app, CAPSULE_W, CAPSULE_H);
    let mut wr2 = RECT::default();
    if let Some(win) = app.get_webview_window("capsule") {
        if let Ok(h) = win.hwnd() {
            unsafe { GetWindowRect(h.0 as isize, &mut wr2) };
        }
    }
    let vw = wr2.right - wr2.left;
    let vh = wr2.bottom - wr2.top;
    let k6b = vw == exp_bw && vh == exp_bh;
    log(format!(
        "[K6b VERDICT] {} - restored {vw}x{vh} (want {exp_bw}x{exp_bh})",
        if k6b { "PASS" } else { "FAIL" }
    ));

    // [K5] run 1s countdown to completion -> FIRED + idle
    let _ = timer::timer_stop(app.clone());
    let _ = timer::timer_start(app.clone(), 1);
    std::thread::sleep(Duration::from_millis(1400));
    let done_view = timer::tick(&app);
    let fired = timer::take_fired();
    let k5 = fired && !done_view.active;
    log(format!(
        "[K5 VERDICT] {} - fired={} active_after={}",
        if k5 { "PASS" } else { "FAIL" },
        fired,
        done_view.active
    ));

    // [K7] geometry report path: push a fake timer label and ensure format is sane
    let label = timer::format_label(125); // 2:05
    let k7 = label == "02:05";
    log(format!(
        "[K7 VERDICT] {} - format_label(125)={label}",
        if k7 { "PASS" } else { "FAIL" }
    ));

    // Leave clean
    let _ = timer::timer_stop(app.clone());
    log("[TIMER SELFTEST] done".to_string());
}

// ------------------------------------------------------------------ background

fn background(app: AppHandle, hwnd: HWND, baseline: RECT) {
    let mut prev = cpu_times();

    // Auto-exit and the self test are PROBE behaviours, not product behaviour.
    // Without an explicit ZT_SECS this is a resident desktop tool: it must keep
    // running until the user quits it from the tray. Defaulting to an auto-exit
    // made the capsule vanish ~16s after launch, which reads as a crash.
    let exit_at: Option<u32> = std::env::var("ZT_SECS").ok().and_then(|s| s.parse().ok());

    // With ZT_SIM=1 the whole interaction test runs itself, so the self test has
    // to wait until it has finished.
    let sim = std::env::var("ZT_SIM").map(|v| v == "1").unwrap_or(false);
    let probing = exit_at.is_some() || sim;
    let selftest_at = if sim { 18 } else { SELFTEST_AT_TICK };
    if sim {
        log("[SIM] automated interaction test enabled".to_string());
    }
    log(format!(
        "[MODE] {}",
        if probing {
            format!("probe mode (exit after {:?} ticks)", exit_at)
        } else {
            "resident mode - runs until quit from the tray".to_string()
        }
    ));

    // Resident mode is effectively unbounded; the loop is left by the tray or by
    // an explicit ZT_SECS.
    let last_tick = exit_at.unwrap_or(u32::MAX / 2);

    for tick in 1..=last_tick {
        std::thread::sleep(Duration::from_millis(TICK_MS));

        let now = cpu_times();
        let cpu = cpu_percent(prev, now);
        prev = now;
        let (mem, mem_used_mb, mem_total_mb) = mem_stats();
        // Global NIC counters (§9.14.7, G4): kernel-side read, microseconds; the
        // rate math keeps the last good speed across dropped samples (G1).
        traffic::tick_sample();

        EMITTED.fetch_add(1, Ordering::SeqCst);
        // Today's spend comes from a cached snapshot refreshed by its own
        // 5-minute poller, so this 1s tick never does network work.
        // API temporarily disabled: poller not spawned, so this is always None.
        let spend = raytoken::current();
        let go = opencode::current();
        let capsule_source = opencode::settings().capsule_source;
        // let (tokens, requests, cost) = match &spend {
        //     Some(info) => (
        //         Some(info.token_label.clone()),
        //         Some(info.request_label.clone()),
        //         Some(info.label.clone()),
        //     ),
        //     None => (None, None, None),
        // };
        let cpu_label = format!("{cpu}%");
        let mem_label = format!("{mem}%");
        let used_label = format!("{:.1}G", mem_used_mb as f64 / 1024.0);
        if let Ok(mut slot) = LAST_LABELS.lock() {
            *slot = Some((cpu_label.clone(), mem_label.clone(), used_label.clone()));
        }
        // Countdown advances on this same tick (Rust is authoritative). On the
        // zero-crossing this also fires sound/toast and restores the vertical shape.
        let timer_view = timer::tick(&app);
        let timer_payload = if timer_view.active {
            Some(timer_view)
        } else {
            None
        };
        // Broadcast rather than targeting the capsule: the panel subscribes to the
        // same event, so one emit serves every window that happens to be open.
        let payload = Metrics {
            cpu,
            mem,
            mem_used_mb,
            mem_total_mb,
            cpu_label,
            mem_label,
            used_label,
            // tokens,
            // requests,
            // cost,
            spend,
            go,
            capsule_source,
            timer: timer_payload,
            net: traffic::snapshot(),
        };
        if let Ok(mut slot) = LAST_METRICS.lock() {
            *slot = Some(payload.clone());
        }
        if let Err(e) = app.emit("metrics", payload) {
            log(format!("[WARN] emit failed at tick {tick}: {e}"));
        }

        // Persist the position at most once per tick, however many Moved events
        // the drag produced.
        if POS_DIRTY.swap(false, Ordering::SeqCst) {
            if let Ok(p) = LAST_POS.lock() {
                let (x, y) = *p;
                drop(p);
                save_position(&app, x, y);
            }
        }

        if sim && tick == 3 {
            let handle = app.clone();
            std::thread::spawn(move || simulate_input(hwnd, handle));
        }

        if probing && tick == selftest_at {
            self_test(&app, hwnd, baseline);
        }
    }

    // Final position write, in case the last move happened after the last tick.
    if POS_DIRTY.swap(false, Ordering::SeqCst) {
        if let Ok(p) = LAST_POS.lock() {
            let (x, y) = *p;
            drop(p);
            save_position(&app, x, y);
        }
    }

    log(format!("[SUMMARY] {}", misc_summary()));

    // Evidence that the panel received real metric frames, rather than the panel
    // merely looking populated in a screenshot.
    let frames = PANEL_METRICS.load(Ordering::SeqCst);
    let last = PANEL_LAST.lock().ok().and_then(|l| *l);
    log(format!(
        "[T5b PANEL METRICS] panel received {frames} frame(s), last = {}",
        match last {
            Some((cpu, mem, used, total)) => {
                format!("cpu {cpu}% / mem {mem}% ({used} of {total} MiB)")
            }
            None => "none".to_string(),
        }
    ));
    log(format!(
        "[T5b VERDICT] {}",
        if frames > 0 {
            "PASS - the panel is fed by the same Rust push as the capsule"
        } else {
            "NO FRAMES - the panel never received a metrics event (was it open during a tick?)"
        }
    ));

    log(format!(
        "[SUMMARY VERDICT] drag={} click={}",
        if MOVES.load(Ordering::SeqCst) > 0 {
            "WORKED (Moved events received)"
        } else {
            "NO MOVE EVENTS (either nobody dragged, or the drag is broken)"
        },
        if CLICKS.load(Ordering::SeqCst) > 0 {
            "WORKED (press without movement detected)"
        } else {
            "no click recorded"
        }
    ));
    log("[EXIT] phase 1 run complete".to_string());
    flush_log();
    app.exit(0);
}

// ------------------------------------------------------------------------ main

fn main() {
    log("=== ztoolbox phase 1: floating capsule ===".to_string());

    let app = tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            start_drag,
            report_boot,
            report_mousedown,
            report_heartbeat,
            close_panel,
            report_panel_metrics,
            report_capsule_rows,
            report_capsule_geometry,
            refresh_token_usage,
            // refresh_token_usage kept registered so panel invoke does not error;
            // its body is a no-op while the API is disabled.
            favorites::favorites_list,
            favorites::favorites_add,
            favorites::favorites_remove,
            favorites::favorites_copy,
            todos::todos_list,
            todos::todos_add,
            todos::todos_toggle,
            todos::todos_remove,
            calendar::cal_month,
            daily::daily_get,
            daily::daily_set,
            daily::daily_month,
            timer::timer_start,
            timer::timer_pause,
            timer::timer_resume,
            timer::timer_stop,
            timer::timer_status,
            appearance::appearance_get,
            appearance::appearance_set,
            web::web_url_get,
            web::web_url_set,
            web::open_web,
            ai::ai_list,
            ai::open_ai,
            ai::close_ai,
            report_net,
            panel_pin,
            opencode::opencode_get,
            opencode::opencode_set,
            opencode::opencode_refresh
        ])
        .setup(|app| {
            let win = app
                .get_webview_window("capsule")
                .ok_or("capsule window missing")?;
            let hwnd = win.hwnd().map_err(|e| e.to_string())?.0 as isize;

            // Appearance must be on disk before any window paints or any
            // pixel self-test samples an opacity-blended background.
            appearance::init(app.handle());
            // OpenCode Go settings + 300s poller (no-op network until OC_key set).
            opencode::init(app.handle());
            opencode::spawn_poller_once();

            // Global NIC traffic (§9.14.7): sampled on the 1s metrics tick
            // (traffic::tick_sample), no poller thread needed.

            // The `UA` menu on the browser window (R6) dispatches through one
            // global listener; the window rebuild it triggers runs on a worker
            // thread, never on the event loop this callback runs on.
            web::register_menu_handler(app.handle().clone());

            // Windows clamps the *creation* size to SM_CXMINTRACK (136px here),
            // so a 48px capsule is born 136px wide. Config min sizes do not help:
            // Tauri applies them after creation, once the clamp has already
            // happened. Re-applying the size post-creation does work.
            win.set_size(tauri::LogicalSize::new(CAPSULE_W as f64, CAPSULE_H as f64))
                .map_err(|e| e.to_string())?;

            // Restore the last position, clamped into the work area of the monitor
            // it belongs to (§七 #14B/C). The old rule either accepted a saved
            // position that merely poked 24px onto the virtual screen - letting the
            // capsule sit under the taskbar or half on a display that had gone -
            // or threw the whole position away and fell back to the hardcoded
            // config coordinate.
            match load_position(app.handle()) {
                Some((x, y)) => {
                    let (cw, ch) = capsule_phys(app.handle(), CAPSULE_W, CAPSULE_H);
                    let saved = RECT {
                        left: x,
                        top: y,
                        right: x + cw,
                        bottom: y + ch,
                    };
                    let wa = monitor_work_area(&saved);
                    let nx = x.clamp(wa.left, (wa.right - cw).max(wa.left));
                    let ny = y.clamp(wa.top, (wa.bottom - ch).max(wa.top));
                    if (nx, ny) != (x, y) {
                        log(format!(
                            "[POS] clamped ({x},{y}) -> ({nx},{ny}) inside {}",
                            rect_str(&wa)
                        ));
                        save_position(app.handle(), nx, ny);
                    }
                    win.set_position(tauri::PhysicalPosition::new(nx, ny))
                        .map_err(|e| e.to_string())?;
                    log(format!("[POS] restored ({nx},{ny})"));
                }
                None => {
                    // First run: the right edge, upper third of the monitor the
                    // capsule was created on (§七 #14C). Persist it so every later
                    // start takes the clamped branch above instead of recomputing.
                    let mut r = RECT::default();
                    unsafe { GetWindowRect(hwnd, &mut r) };
                    let (cw, ch) = capsule_phys(app.handle(), CAPSULE_W, CAPSULE_H);
                    let wa = monitor_work_area(&r);
                    let x = (wa.right - cw - 24).max(wa.left);
                    let y = (wa.top + ((wa.bottom - wa.top) - ch) / 3).max(wa.top);
                    win.set_position(tauri::PhysicalPosition::new(x, y))
                        .map_err(|e| e.to_string())?;
                    save_position(app.handle(), x, y);
                    log(format!(
                        "[POS] no saved position yet -> default right edge upper third ({x},{y}) inside {}",
                        rect_str(&wa)
                    ));
                }
            }

            // Drag evidence, and the position persistence builds on this.
            let capsule_handle = app.handle().clone();
            win.on_window_event(move |event| match event {
                tauri::WindowEvent::Moved(pos) => {
                    let n = MOVES.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Ok(mut p) = LAST_POS.lock() {
                        *p = (pos.x, pos.y);
                    }
                    POS_DIRTY.store(true, Ordering::SeqCst);
                    if n <= 3 || n % 25 == 0 {
                        log(format!("[WINDOW] moved #{n} -> ({}, {})", pos.x, pos.y));
                    }
                    // Keep the panel glued to the capsule while it is open.
                    follow_panel(&capsule_handle);
                }
                tauri::WindowEvent::Focused(f) => log(format!("[WINDOW] focused={f}")),
                _ => {}
            });
            let baseline = work_area();
            log(format!("[SETUP] capsule hwnd = {hwnd}"));
            log(format!(
                "[SETUP] work area baseline = {}",
                rect_str(&baseline)
            ));

            // Test seam, same family as ZT_SIM/ZT_SECS/ZT_LOG: apply an autostart
            // state so an external process can verify the registry write
            // independently of whatever this binary reports.
            if let Ok(v) = std::env::var("ZT_AUTOSTART") {
                let want = v == "1" || v.eq_ignore_ascii_case("true");
                match autostart_set(want) {
                    Ok(()) => log(format!(
                        "[AUTOSTART] ZT_AUTOSTART={v} applied -> enabled={}",
                        autostart_is_enabled()
                    )),
                    Err(e) => log(format!("[AUTOSTART] ZT_AUTOSTART={v} FAILED: {e}")),
                }
            }

            match setup_tray(app.handle()) {
                Ok(()) => log("[TRAY] created and held in app state".to_string()),
                Err(e) => log(format!("[TRAY] setup failed: {e}")),
            }

            // Timer-done toast: create ONCE while nobody is typing, keep hidden.
            // Creating on show steals focus even with WS_EX_NOACTIVATE applied
            // afterwards (PLAN 二·补二 #3) — only visibility toggles thereafter.
            match WebviewWindowBuilder::new(app.handle(), "toast", WebviewUrl::App("toast.html".into()))
                .inner_size(260.0, 90.0)
                .decorations(false)
                .always_on_top(true)
                .skip_taskbar(true)
                .resizable(false)
                .focused(false)
                .visible(false)
                .transparent(true)
                .build()
            {
                Ok(toast) => {
                    if let Ok(th) = toast.hwnd() {
                        let h = th.0 as isize;
                        unsafe {
                            SetWindowLongPtrW(h, GWL_EXSTYLE, WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW);
                        }
                        if let Ok(mut slot) = TOAST_HWND.lock() {
                            *slot = Some(h);
                        }
                        log(format!("[TOAST] pre-created hwnd={h} (hidden)"));
                    } else {
                        log("[TOAST] no hwnd - timer will only beep".to_string());
                    }
                }
                Err(e) => log(format!("[TOAST] create failed: {e} - sound only")),
            }

            // Favorites self-test seam (ZT_FAV=1): runs [F1]–[F5] then exits.
            // F3 reads the clipboard from an EXTERNAL powershell process so the
            // assertion is not self-referential.
            if std::env::var("ZT_FAV").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    favorites_selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // Todos self-test seam (ZT_TODO=1): runs [D1]–[D5] then exits.
            if std::env::var("ZT_TODO").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    todos_selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // Calendar self-test seam (ZT_CAL=1): runs [C1]–[C6] then exits.
            if std::env::var("ZT_CAL").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    cal_selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // Timer self-test seam (ZT_TIMER=1): runs [K1]–[K7] then exits.
            // Uses short countdowns (1–5s) and leaves state Idle + vertical.
            if std::env::var("ZT_TIMER").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    timer_selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // Appearance self-test seam (ZT_THEME=1): runs [V1]–[V3] then exits.
            if std::env::var("ZT_THEME").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    appearance::selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // OpenCode Go self-test seam (ZT_GO=1): runs [G1]–[G4] then exits.
            if std::env::var("ZT_GO").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    opencode::selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // Global NIC traffic seam (ZT_NET=1, #22 §9.14.7): G1–G3 pure parts
            // plus G4's live sampling (in-session provable — no webview), then
            // G5 rides the real 1s pipeline in a user session (capsule paint +
            // DOM report).
            if std::env::var("ZT_NET").map(|v| v == "1").unwrap_or(false) {
                std::thread::spawn(move || {
                    traffic::selftest();
                    // G5 rides the real 1s metrics pipeline: give the tick time
                    // to land several samples and the capsule time to paint +
                    // report (only meaningful in a user session).
                    std::thread::sleep(Duration::from_secs(7));
                    let snap = traffic::snapshot();
                    let reported: Option<String> =
                        LAST_NET.lock().ok().and_then(|s| s.clone());
                    let g5 = matches!(&reported, Some(text) if !text.is_empty());
                    crate::log(format!(
                        "[G5 VERDICT] {} - snapshot={snap:?} capsule painted {reported:?}",
                        if g5 { "PASS" } else { "FAIL" }
                    ));
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // AI aggregation menu seam (ZT_AI=1, R9): runs [A1]–[A10] then exits.
            // [A8] is the regression run wrapped around this seam.
            if std::env::var("ZT_AI").map(|v| v == "1").unwrap_or(false) {
                let h = app.handle().clone();
                std::thread::spawn(move || {
                    ai::selftest(h);
                    std::thread::sleep(Duration::from_millis(200));
                    flush_log();
                    std::process::exit(0);
                });
            }

            // External web window + 📌 pin seam:
            //   ZT_WEB=1 -> [W1]–[W6] + [U1]–[U5] then [P1]–[P9], writes the
            //               [W8] probe cookie, restores web.json, then exits.
            //   ZT_WEB=2 -> [W8]: the probe cookie written by phase A must still
            //               be in the profile after a real restart.
            //   ZT_WEB=3 -> web half only (fast iteration on [W1]–[W6]/[U1]–[U5]).
            if let Ok(mode) = std::env::var("ZT_WEB") {
                if mode == "1" || mode == "2" || mode == "3" {
                    let h = app.handle().clone();
                    std::thread::spawn(move || {
                        match mode.as_str() {
                            "2" => web::survival_check(h.clone()),
                            "3" => web::selftest(h.clone()),
                            _ => {
                                web::selftest(h.clone());
                                pin_selftest(h.clone());
                            }
                        }
                        std::thread::sleep(Duration::from_millis(200));
                        flush_log();
                        // Graceful on purpose: std::process::exit kills WebView2
                        // before it flushes its cookie store to disk, and [W8] is
                        // precisely a claim about that disk state.
                        h.exit(0);
                    });
                }
            }

            // Today's spend: one fetch now, then every 5 minutes. Runs off the UI
            // thread; a failure only leaves the capsule's third row as "--".
            // API temporarily disabled: poller not spawned.
            // raytoken::spawn_poller();
            // log("[TOKEN] poller started (refresh every 300s)".to_string());
            log("[TOKEN] poller disabled (API temporarily unavailable)".to_string());
            // OpenCode Go poller already started above (opencode::spawn_poller_once).

            let handle = app.handle().clone();
            std::thread::spawn(move || background(handle, hwnd, baseline));
            Ok(())
        })
        .run(tauri::generate_context!());

    log(format!("[RUN RETURNED] {:?}", app.map(|_| "ok")));
    flush_log();
}
