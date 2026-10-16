//! Today's spend from the RayToken open API.
//!
//! Everything here was verified against the live service before this file was
//! written. Two findings shape the code, and both would have produced a silently
//! wrong number if the published docs had been trusted:
//!
//!   1. The docs describe the token fields as `input` / `output`. The API really
//!      returns `input_tokens` / `output_tokens`. Reading the documented names
//!      yields a permanent, quiet 0 - no error, just a wrong number.
//!   2. `GET /openapi/v1/keys` returns `data` as a bare array, not `data.keys`.
//!
//! The date filter was confirmed with a positive and a negative control: asking
//! for today returns real data, asking for a distant past date returns exactly 0,
//! and the response echoes back the requested period. Without that check a
//! silently-ignored filter would have shown month-to-date figures labelled "today".

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::{log, HKEY_CURRENT_USER, KEY_QUERY_VALUE};

const BASE: &str = "https://ai.rosz.cn";
const REFRESH_SECS: u64 = 300;
const TIMEOUT_SECS: u64 = 20;
const ENV_NAME: &str = "WR_KEY";

/// What the UI needs to know about today's usage.
#[derive(Clone, Serialize)]
pub struct SpendInfo {
    /// Today's cost, compact form for the 48px capsule ("¥59.1").
    pub label: String,
    /// Today's total tokens, compact form with a unit ("143.76M").
    pub token_label: String,
    /// Today's request count, compact form ("1.3K").
    pub request_label: String,
    pub charge_cny: f64,
    /// input + output + cache_creation + cache_read. See `total_tokens`.
    pub tokens: u64,
    /// Every component is kept separately so the panel can show where the total
    /// comes from, instead of asking the user to trust one opaque number.
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    pub cache_read_tokens: u64,
    pub reasoning_tokens: u64,
    pub requests: u64,
    pub keys: usize,
    pub day: String,
    /// Seconds since this snapshot was fetched, so the UI can mark stale data.
    pub age_secs: u64,
    pub error: Option<String>,
}

static SNAPSHOT: Mutex<Option<SpendInfo>> = Mutex::new(None);
static FETCHES: AtomicU32 = AtomicU32::new(0);
static FAILURES: AtomicU32 = AtomicU32::new(0);
static LAST_TAKEN_MS: AtomicU32 = AtomicU32::new(0);

// ------------------------------------------------------------------- platform

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemTime {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetLocalTime(lpSystemTime: *mut SystemTime);
}

/// Today's date as YYYY-MM-DD, in local time. Taken from the OS rather than
/// computed, so it agrees with the wall clock the user sees.
fn today() -> String {
    let mut st = SystemTime::default();
    unsafe { GetLocalTime(&mut st) };
    format!("{:04}-{:02}-{:02}", st.year, st.month, st.day)
}

/// The API key. The process environment is the normal path - a process started at
/// logon inherits the user's variables. The registry fallback exists because a
/// variable created with `setx` is invisible to any process that was already
/// running, which is exactly how the probe script first reported "key not found"
/// while the key was sitting in the registry the whole time.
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

// -------------------------------------------------------------------- fetching

/// Shorten a response body for an error message so a failure is diagnosable
/// without dumping a whole payload into the log.
fn brief(body: &str) -> String {
    let flattened = body.replace(['\n', '\r'], " ");
    let head: String = flattened.chars().take(200).collect();
    if flattened.chars().count() > 200 {
        format!("{head}...")
    } else {
        head
    }
}

fn fetch_today() -> Result<SpendInfo, String> {
    let key = api_key().ok_or_else(|| {
        format!("{ENV_NAME} not set (checked the process environment and HKCU\\Environment)")
    })?;
    let day = today();
    let started = Instant::now();

    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(TIMEOUT_SECS))
        .user_agent("ztoolbox/0.1")
        .build()
        .map_err(|e| format!("client: {e}"))?;

    let get = |url: String| -> Result<serde_json::Value, String> {
        let resp = client
            .get(&url)
            .bearer_auth(&key)
            .send()
            .map_err(|e| format!("GET {url}: {e}"))?;
        let status = resp.status();
        let body = resp.text().map_err(|e| format!("body: {e}"))?;
        if !status.is_success() {
            // The error envelope is {error:{code,message,type}} - a different
            // shape from the success envelope, so surface it verbatim.
            return Err(format!("GET {url} -> {status}: {}", brief(&body)));
        }
        serde_json::from_str(&body).map_err(|e| format!("GET {url}: bad JSON: {e}"))
    };

    // 1. The key list. `data` is a bare array.
    let listed = get(format!("{BASE}/openapi/v1/keys"))?;
    let items = listed
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| format!("no data array in /keys: {}", brief(&listed.to_string())))?;

    let ids: Vec<i64> = items
        .iter()
        .filter_map(|item| item.get("id").and_then(|v| v.as_i64()))
        .collect();
    if ids.is_empty() {
        return Err("the key list is empty".to_string());
    }

    // 2. One billing summary per key, summed client-side.
    let mut charge = 0.0f64;
    let mut requests = 0u64;
    let mut input = 0u64;
    let mut output = 0u64;
    let mut cache_creation = 0u64;
    let mut cache_read = 0u64;
    let mut reasoning = 0u64;

    for id in &ids {
        let url = format!(
            "{BASE}/openapi/v1/keys/{id}/billing/summary?period_start={day}&period_end={day}"
        );
        let payload = get(url)?;
        let data = payload
            .get("data")
            .ok_or_else(|| format!("no data node for key {id}"))?;

        charge += data
            .get("total_charge_cny")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let key_requests = data
            .get("request_count")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        requests += key_requests;

        if let Some(t) = data.get("tokens") {
            // Accept both spellings: the API uses the _tokens suffix, the docs
            // use the bare names. Tolerating both means a future API revision
            // reverting either way cannot silently reintroduce the 0.
            let pick = |bare: &str, suffixed: &str| {
                t.get(suffixed)
                    .or_else(|| t.get(bare))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(0)
            };
            let (ki, ko) = (
                pick("input", "input_tokens"),
                pick("output", "output_tokens"),
            );
            let (kc, kr) = (
                pick("cache_creation", "cache_creation_tokens"),
                pick("cache_read", "cache_read_tokens"),
            );
            input += ki;
            output += ko;
            cache_creation += kc;
            cache_read += kr;
            reasoning += pick("reasoning", "reasoning_tokens");

            // Per-key breakdown. If this account ever gains a key that the /keys
            // list omits, the total here stops matching the provider's own
            // dashboard - and these lines are what makes that visible instead of
            // silently under-reporting.
            log(format!(
                "[TOKEN key {id}] requests={key_requests} input={ki} output={ko} cache_creation={kc} cache_read={kr}"
            ));
        }
    }

    let tokens = total_tokens(input, output, cache_creation, cache_read);
    let took = started.elapsed().as_millis();
    LAST_TAKEN_MS.store(took.min(u32::MAX as u128) as u32, Ordering::SeqCst);
    Ok(SpendInfo {
        label: compact_cny(charge),
        token_label: compact_count(tokens),
        request_label: compact_count(requests),
        charge_cny: charge,
        tokens,
        input_tokens: input,
        output_tokens: output,
        cache_creation_tokens: cache_creation,
        cache_read_tokens: cache_read,
        reasoning_tokens: reasoning,
        requests,
        keys: ids.len(),
        day,
        age_secs: 0,
        error: None,
    })
}

/// The token total the user asked for: **input + output + cache**.
///
/// `cache_creation` is included alongside `cache_read` because "cache" names the
/// category rather than one field; on this account `cache_creation` happens to
/// be 0, so the choice costs nothing either way.
///
/// `reasoning_tokens` is deliberately EXCLUDED. The live data shows it is NOT a
/// subset of output - one key reports 592,241 reasoning against 450,912 output -
/// so it is a genuinely separate quantity, but the user's definition did not
/// include it. The panel lists every component so this stays auditable.
pub fn total_tokens(input: u64, output: u64, cache_creation: u64, cache_read: u64) -> u64 {
    input + output + cache_creation + cache_read
}

/// Format a count for a 48px-wide capsule, e.g. "144.9M".
///
/// Two constraints drive this:
///   * The unit is mandatory. A bare "144881838" forces the reader to count
///     digits to judge the magnitude, which is the whole complaint this solves.
///   * 48px at this font fits **six glyphs and no more**. `[T8 FIT]` measured the
///     two-decimal form "144.88M" (7 glyphs) at 49.4px - over the edge, and it
///     would have been silently clipped. So the M/B tiers carry ONE decimal.
///     Every tier therefore tops out at six characters ("999.9M"), and the T
///     tier exists so the property survives past a trillion.
pub fn compact_count(value: u64) -> String {
    const K: f64 = 1_000.0;
    const M: f64 = 1_000_000.0;
    const B: f64 = 1_000_000_000.0;
    const T: f64 = 1_000_000_000_000.0;
    let v = value as f64;
    if v >= T {
        format!("{:.1}T", v / T)
    } else if v >= B {
        format!("{:.1}B", v / B)
    } else if v >= M {
        format!("{:.1}M", v / M)
    } else if v >= K {
        format!("{:.1}K", v / K)
    } else {
        value.to_string()
    }
}

/// Format CNY for a 48px-wide capsule. Width, not precision, is the constraint:
/// the value font is 11px, so the string has to stay short. The trailing ".0" is
/// dropped because on a 48px capsule those two characters cost real legibility.
pub fn compact_cny(value: f64) -> String {
    if value >= 1000.0 {
        return format!("¥{:.1}k", value / 1000.0);
    }
    if value >= 100.0 {
        return format!("¥{value:.0}");
    }
    let one = format!("{value:.1}");
    if one.ends_with(".0") {
        format!("¥{value:.0}")
    } else {
        format!("¥{one}")
    }
}

// ------------------------------------------------------------------ public API

fn store(result: Result<SpendInfo, String>) {
    match result {
        Ok(info) => {
            FETCHES.fetch_add(1, Ordering::SeqCst);
            if let Ok(mut slot) = FETCHED_AT.lock() {
                *slot = Some(Instant::now());
            }
            log(format!(
                "[TOKEN] {} -> ¥{:.2} ({} tokens, {} requests, {} keys) in {}ms",
                info.day, info.charge_cny, info.tokens, info.requests, info.keys,
                LAST_TAKEN_MS.load(Ordering::SeqCst)
            ));
            if let Ok(mut slot) = SNAPSHOT.lock() {
                *slot = Some(info);
            }
        }
        Err(err) => {
            FAILURES.fetch_add(1, Ordering::SeqCst);
            log(format!("[TOKEN] fetch failed: {err}"));
            // Keep the last good numbers but flag them, rather than blanking the
            // capsule on a transient network hiccup.
            if let Ok(mut slot) = SNAPSHOT.lock() {
                match slot.as_mut() {
                    Some(info) => info.error = Some(err),
                    None => {
                        *slot = Some(SpendInfo {
                            label: "--".to_string(),
                            token_label: "--".to_string(),
                            request_label: "--".to_string(),
                            charge_cny: 0.0,
                            tokens: 0,
                            input_tokens: 0,
                            output_tokens: 0,
                            cache_creation_tokens: 0,
                            cache_read_tokens: 0,
                            reasoning_tokens: 0,
                            requests: 0,
                            keys: 0,
                            day: today(),
                            age_secs: 0,
                            error: Some(err),
                        })
                    }
                }
            }
        }
    }
}

/// Fetch once for the caller, without touching the shared snapshot. Used by the
/// self test, which must be able to report the outcome directly.
pub fn fetch_once() -> Result<SpendInfo, String> {
    fetch_today()
}

/// One-shot refresh that does the network work off the UI thread. The command
/// layer must never block: a synchronous command runs on the main thread, and a
/// 20s HTTP timeout there would freeze the whole app.
pub fn refresh_async() {
    std::thread::spawn(|| store(fetch_today()));
}

/// Startup fetch, then a refresh every REFRESH_SECS.
pub fn spawn_poller() {
    std::thread::spawn(|| {
        loop {
            store(fetch_today());
            std::thread::sleep(Duration::from_secs(REFRESH_SECS));
        }
    });
}

/// The current snapshot, with `age_secs` recomputed so the UI can tell fresh data
/// from data that merely looks fresh.
pub fn current() -> Option<SpendInfo> {
    let mut info = SNAPSHOT.lock().ok()?.clone()?;
    if let Ok(age) = FETCHED_AT
        .lock()
        .map(|t| t.map(|i| i.elapsed().as_secs()))
    {
        info.age_secs = age.unwrap_or(0);
    }
    Some(info)
}

static FETCHED_AT: Mutex<Option<Instant>> = Mutex::new(None);

pub fn counters() -> (u32, u32) {
    (
        FETCHES.load(Ordering::SeqCst),
        FAILURES.load(Ordering::SeqCst),
    )
}
