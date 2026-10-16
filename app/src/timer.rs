//! Countdown timer. In-memory only — no persistence, no restore on restart.
//!
//! Design (user decision 2026-09-24): countdown only; while running the whole
//! capsule becomes a horizontal 160x48 timer; on zero -> sound + toast, then
//! back to vertical system monitor. State machine lives here (Rust is
//! authoritative); the 1s `background` loop calls `tick` and pushes the view
//! inside the existing `metrics` payload.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tauri::AppHandle;

const MIN_SECS: u64 = 1;
const MAX_SECS: u64 = 180 * 60;

#[derive(Clone, Debug)]
enum State {
    Idle,
    Running { end_at: Instant, total: u64 },
    Paused { remaining: u64 },
}

static STATE: std::sync::Mutex<State> = std::sync::Mutex::new(State::Idle);

/// Set by `tick` when a countdown just hit zero (sound/toast fire once).
static FIRED: AtomicBool = AtomicBool::new(false);

/// Shape flag: true = horizontal (timer visible). Only `main` mutates the
/// window; this mirrors it so `tick` can avoid redundant resizes.
static HORIZONTAL: AtomicBool = AtomicBool::new(false);

/// What the capsule / panel paint. `active` distinguishes idle from a frozen
/// paused state that still owns the capsule shape.
#[derive(Clone, Serialize)]
pub struct TimerView {
    pub active: bool,
    pub paused: bool,
    pub running: bool,
    /// "12:34" / "1:02:03"; empty when idle.
    pub label: String,
    /// Capsule tag: "计时" / "暂停" / "".
    pub tag: String,
    pub remaining_secs: u64,
    pub total_secs: u64,
}

fn now_remaining(s: &State) -> u64 {
    match s {
        State::Idle => 0,
        State::Running { end_at, .. } => end_at
            .duration_since(Instant::now())
            .as_secs()
            .min(MAX_SECS),
        State::Paused { remaining } => *remaining,
    }
}

/// `MM:SS`, or `H:MM:SS` once an hour has passed.
pub fn format_label(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn view() -> TimerView {
    let st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match &*st {
        State::Idle => TimerView {
            active: false,
            paused: false,
            running: false,
            label: String::new(),
            tag: String::new(),
            remaining_secs: 0,
            total_secs: 0,
        },
        State::Running { total, .. } => {
            let r = now_remaining(&st);
            TimerView {
                active: true,
                paused: false,
                running: true,
                label: format_label(r),
                tag: "计时".into(),
                remaining_secs: r,
                total_secs: *total,
            }
        }
        State::Paused { remaining } => TimerView {
            active: true,
            paused: true,
            running: false,
            label: format_label(*remaining),
            tag: "暂停".into(),
            remaining_secs: *remaining,
            total_secs: *remaining,
        },
    }
}

/// Called once per second from `background`. Returns `Some(view)` when the
/// view should be pushed (always, so the capsule stays fed); also handles the
/// zero-crossing (notify + shape restore) exactly once.
pub fn tick(app: &AppHandle) -> TimerView {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let State::Running { end_at, .. } = *st {
        if Instant::now() >= end_at {
            *st = State::Idle;
            FIRED.store(true, Ordering::SeqCst);
            crate::log("[TIMER] done - firing sound + toast".to_string());
            drop(st);
            crate::set_capsule_shape(app, false);
            crate::notify_timer_done(app);
            return view();
        }
    }
    drop(st);
    view()
}

/// Drain the once-per-completion flag (self-test / diagnostics).
pub fn take_fired() -> bool {
    FIRED.swap(false, Ordering::SeqCst)
}

pub fn is_horizontal() -> bool {
    HORIZONTAL.load(Ordering::SeqCst)
}

pub fn mark_horizontal(v: bool) {
    HORIZONTAL.store(v, Ordering::SeqCst);
}

fn emit_now(app: &AppHandle) {
    // Shape + immediate metrics push so the capsule does not wait up to 1s.
    let v = view();
    crate::set_capsule_shape(app, v.active);
    crate::push_metrics_now(app);
}

#[tauri::command]
pub fn timer_start(app: AppHandle, secs: u64) -> Result<TimerView, String> {
    if secs < MIN_SECS || secs > MAX_SECS {
        return Err(format!("时长需在 1–{} 秒之间", MAX_SECS));
    }
    {
        let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
        *st = State::Running {
            end_at: Instant::now() + Duration::from_secs(secs),
            total: secs,
        };
    }
    crate::log(format!("[TIMER] start {secs}s"));
    emit_now(&app);
    Ok(view())
}

#[tauri::command]
pub fn timer_pause(app: AppHandle) -> Result<TimerView, String> {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match *st {
        State::Running { end_at, total } => {
            let remaining = end_at
                .duration_since(Instant::now())
                .as_secs()
                .min(total);
            *st = State::Paused { remaining };
            crate::log(format!("[TIMER] pause remaining={remaining}s"));
            drop(st);
            emit_now(&app);
            Ok(view())
        }
        State::Paused { .. } => Ok(view()),
        State::Idle => Err("没有正在进行的计时".into()),
    }
}

#[tauri::command]
pub fn timer_resume(app: AppHandle) -> Result<TimerView, String> {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match *st {
        State::Paused { remaining } => {
            let total = remaining.max(1);
            *st = State::Running {
                end_at: Instant::now() + Duration::from_secs(remaining),
                total,
            };
            crate::log(format!("[TIMER] resume remaining={remaining}s"));
            drop(st);
            emit_now(&app);
            Ok(view())
        }
        State::Running { .. } => Ok(view()),
        State::Idle => Err("没有已暂停的计时".into()),
    }
}

#[tauri::command]
pub fn timer_stop(app: AppHandle) -> Result<TimerView, String> {
    let mut st = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let was = !matches!(*st, State::Idle);
    *st = State::Idle;
    drop(st);
    crate::log(format!(
        "[TIMER] stop (was_active={was}) -> idle"
    ));
    emit_now(&app);
    Ok(view())
}

#[tauri::command]
pub fn timer_status() -> Result<TimerView, String> {
    Ok(view())
}
