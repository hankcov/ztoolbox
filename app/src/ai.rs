//! AI aggregation menu (R9) — `docs/REQUIREMENTS.md` §9, criteria A1–A10.
//!
//! One panel tab listing the AI sites. Clicking one shows it **inside the panel**
//! as a phone-proportioned view; three decisions the user took on 2026-10-16,
//! before any of this was written:
//!   1. **no separate window** — the view is a `Window::add_child` webview inside
//!      the panel window (the earlier "one window per site" design is superseded,
//!      `REQUIREMENTS.md` §9.13);
//!   2. it always carries `web::IPHONE_UA` — the frame is ~341px wide, and a
//!      desktop UA there makes the site lay out its desktop breakpoint squeezed
//!      into a phone (user: "不然样式就乱了");
//!   3. **single instance** — showing another site closes the first one. Each
//!      webview is a whole process tree, and a floating gadget is not worth three
//!      of them; the conversations live on the sites' servers anyway.
//!
//! What this file must NOT do: it never writes `web.json`, and it never builds or
//! navigates the `browser` window. The one WebView2 profile is shared, which is
//! what makes a login made in this narrow view count everywhere (R2's red lines
//! hold: no `data_directory`, no `incognito`).
//!
//! The view's *frame* is read from the panel's own DOM (`.ai-view-slot`) rather
//! than computed here, so the chrome's layout stays the single source of truth
//! for where the view goes — Rust only has to know which box to fill.

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use tauri::{AppHandle, Manager, Url};

use crate::{js_str, Panel, PanelAccess};

/// One row = one site. Adding a site is adding a row: no front-end change, no
/// migration, no store version to bump.
#[derive(Clone, Serialize)]
pub struct AiEntry {
    pub key: &'static str,
    pub name: &'static str,
    pub url: &'static str,
    pub note: &'static str,
    pub group: &'static str,
}

/// Canonical entry points, verified 2026-10-16 (the old `kimi.moonshot.cn`
/// now 302s to `kimi.com`, so the new domain is what gets stored).
const SITES: &[AiEntry] = &[
    AiEntry {
        key: "deepseek",
        name: "DeepSeek",
        url: "https://chat.deepseek.com/",
        note: "深度思考 · 联网搜索",
        group: "国内",
    },
    AiEntry {
        key: "kimi",
        name: "Kimi",
        url: "https://www.kimi.com/",
        note: "月之暗面 · 长文本",
        group: "国内",
    },
    AiEntry {
        key: "chatgpt",
        name: "ChatGPT",
        url: "https://chatgpt.com/",
        note: "OpenAI",
        group: "国际",
    },
];

fn find(key: &str) -> Option<&'static AiEntry> {
    SITES.iter().find(|s| s.key == key)
}

fn nap(ms: u64) {
    std::thread::sleep(std::time::Duration::from_millis(ms));
}

/// Bring the panel up if it is not there, and hand back its handles.
///
/// `app.panel()` alone is not enough for a command that can be reached before the
/// panel exists: the `ZT_AI` seam calls `open_ai` directly at startup, and the
/// panel is created on demand. The view is embedded *in* the panel, so the
/// command has to be able to summon it. `toggle_panel` is only safe when the
/// window is genuinely absent — its name says what it does, so it would *close* a
/// panel that is already up — and that is exactly the branch taken here.
fn ensure_panel(app: &AppHandle) -> Option<Panel> {
    if let Some(p) = app.panel() {
        return Some(p);
    }
    crate::toggle_panel(app);
    for _ in 0..60 {
        if let Some(p) = app.panel() {
            return Some(p);
        }
        nap(100);
    }
    None
}

/// Chrome numbers mirrored from `panel.html`, used **only** by the fallback in
/// `read_slot`. The panel owns these; the copies exist so that a document which
/// cannot answer yet still gets a sane box instead of "打开失败". Every real
/// click takes the measured path, which is what [A10] checks.
const NAV_W: f64 = 96.0;
const TITLEBAR_H: f64 = 38.0;
const VIEW_BAR_H: f64 = 34.0;
const PANEL_BORDER: f64 = 1.0;

/// The box the panel reserves for the view, straight from its DOM. A view up
/// means `.ai-view-slot`; no view means the content pane, so the seam can drive
/// `open_ai` from a panel sitting on another tab and still get a sane frame.
#[derive(Deserialize)]
struct Slot {
    x: f64,
    y: f64,
    w: f64,
    h: f64,
}

fn dom_slot(panel: &Panel) -> Option<Slot> {
    let js = "(()=>{const s=document.querySelector('.ai-view-slot');\
              const el=s||document.getElementById('content');\
              if(!el)return '';const r=el.getBoundingClientRect();\
              return JSON.stringify({x:r.x,y:r.y,w:r.width,h:r.height});})()";
    serde_json::from_str::<Slot>(&js_str(panel, js)?).ok()
}

/// `dom_slot`, with the mirrored chrome as a last resort. The fallback is why a
/// document that has not painted yet degrades to a view in a box that may be a
/// pixel or two off, instead of no view at all.
fn read_slot(panel: &Panel) -> Slot {
    if let Some(s) = dom_slot(panel) {
        return s;
    }
    crate::log("[AI] panel DOM did not answer; using the mirrored fallback frame".to_string());
    Slot {
        x: NAV_W + PANEL_BORDER,
        y: TITLEBAR_H + PANEL_BORDER,
        w: crate::PANEL_W as f64 - NAV_W - 2.0 * PANEL_BORDER,
        h: crate::PANEL_H as f64 - TITLEBAR_H - VIEW_BAR_H - 2.0 * PANEL_BORDER,
    }
}

/// The view that is currently up: its label, and which site it shows.
///
/// The label is `ai-view-<n>` with `n` from `VIEW_SEQ`. A **fresh** label every
/// time rather than one fixed name: `switch_ua` records the hazard this avoids —
/// a label stays reserved until the event loop has processed the destroy, so a
/// fixed name fails with "label already in use" when a close and a build land
/// back to back, which is exactly what switching sites is.
static VIEW: Mutex<Option<(String, String)>> = Mutex::new(None);
static VIEW_SEQ: AtomicU32 = AtomicU32::new(0);

fn current() -> Option<(String, String)> {
    VIEW.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Close whatever view is up and wait until it is really gone.
///
/// The wait is what lets a criterion assert "the previous site's view is gone";
/// it is not needed for the *next* build to succeed, because labels are never
/// reused.
fn close_view(app: &AppHandle) -> bool {
    let Some((label, _)) = VIEW.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return true;
    };
    if let Some(wv) = app.get_webview(&label) {
        let _ = wv.close();
    }
    for _ in 0..60 {
        if app.get_webview(&label).is_none() {
            return true;
        }
        nap(50);
    }
    false
}

#[tauri::command]
pub fn ai_list() -> Vec<AiEntry> {
    SITES.to_vec()
}

/// Show one site in the panel's content area.
///
/// `async` is not a style choice — it is what keeps the click working. Tauri runs
/// a *sync* command on the event-loop thread, and on Windows creating a webview
/// hands the request to that same thread and waits for it, so an embed issued
/// from a sync command waits on a thread that is itself waiting: mutual wait,
/// forever. This is the deadlock the project already hit for the panel
/// (`PLAN.md` §五.3) and again for the first `open_ai` design (§9.12); it is what
/// `WebviewWindowBuilder` warns about in tauri 2.11.5. The `async` attribute
/// leaves this a plain sync fn for Rust callers (the selftest calls it directly,
/// off the loop, where nothing deadlocks) and only changes how IPC runs it.
#[tauri::command(async)]
pub fn open_ai(app: AppHandle, key: String) -> Result<String, String> {
    let Some(site) = find(&key) else {
        let e = format!("没有这个条目：{key}");
        crate::log(format!("[AI] open rejected: {e}"));
        return Err(e);
    };
    // The table is ours, but a typo in it would be a live bug and `open_web`
    // already knows what a valid address is — one gate, one answer.
    let url = crate::web::validate(site.url).map_err(|e| format!("{} 的网址无效：{e}", site.name))?;

    // Same site already up: keep it. Rebuilding would reload the page and throw
    // away whatever is half-typed in it.
    if let Some((label, cur)) = current() {
        if cur == site.key && app.get_webview(&label).is_some() {
            crate::log(format!("[AI] {} already up in {label}", site.name));
            return Ok(url.to_string());
        }
    }

    close_view(&app);

    let Some(panel) = ensure_panel(&app) else {
        let e = "面板窗口不在".to_string();
        crate::log(format!("[AI] {e}"));
        return Err(e);
    };
    let slot = read_slot(&panel);

    let label = format!("ai-view-{}", VIEW_SEQ.fetch_add(1, Ordering::SeqCst) + 1);
    crate::log(format!(
        "[AI] embedding {label} at ({:.0}, {:.0}) {:.0}x{:.0} for {}",
        slot.x, slot.y, slot.w, slot.h, site.name
    ));
    // The build goes on its own thread, not on this one. `open_ai` runs on
    // tauri's blocking pool (`#[tauri::command(async)]`), and a webview build
    // issued from there never comes back — the same mutual-wait shape §9.12
    // recorded, one layer down. A plain worker thread is what the `ZT_EMBED`
    // probe used on this machine, and it works.
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let win = panel.window().clone();
    let (lbl, u) = (label.clone(), url.clone());
    let (x, y, w, h) = (slot.x, slot.y, slot.w, slot.h);
    std::thread::spawn(move || {
        let builder = tauri::webview::WebviewBuilder::new(lbl, tauri::WebviewUrl::External(u))
            .user_agent(crate::web::IPHONE_UA);
        let r = win
            .add_child(
                builder,
                tauri::LogicalPosition::new(x, y),
                tauri::LogicalSize::new(w, h),
            )
            .map(|_| ())
            .map_err(|e| e.to_string());
        let _ = tx.send(r);
    });
    let built = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .unwrap_or_else(|_| Err("嵌入超时（30s 没有回话）".to_string()));
    crate::log(format!("[AI] add_child returned {built:?}"));
    match built {
        Err(e) => {
            let e = format!("嵌入失败：{e}");
            crate::log(format!("[AI] {e}"));
            Err(e)
        }
        Ok(()) => {
            *VIEW.lock().unwrap_or_else(|e| e.into_inner()) =
                Some((label.clone(), site.key.to_string()));
            crate::log(format!(
                "[AI] {} -> {url} in {label} at ({:.0}, {:.0}) {:.0}x{:.0} (iPhone UA)",
                site.name, slot.x, slot.y, slot.w, slot.h
            ));
            Ok(url.to_string())
        }
    }
}

/// Take the view down and give the panel its content area back. The panel's own
/// chrome decides what that looks like; this only removes the webview.
#[tauri::command(async)]
pub fn close_ai(app: AppHandle) -> Result<(), String> {
    close_view(&app);
    Ok(())
}

// ------------------------------------------------------------------- selftest

/// `ZT_AI=1`: [A1]–[A10]. [A8] is the regression run wrapped around this seam.
///
/// A5 is the point of the round: showing a second site must **destroy** the
/// first one's view (single instance) while never adding a window. An
/// implementation that spawned a window per site, or kept all three views alive,
/// passes everything else and dies there.
pub fn selftest(app: AppHandle) {
    let mut passes = 0usize;
    let mut fails = 0usize;
    let mut ck = |label: &str, ok: bool, detail: String| {
        if ok {
            passes += 1;
        } else {
            fails += 1;
        }
        crate::log(format!(
            "[{label} VERDICT] {} - {detail}",
            if ok { "PASS" } else { "FAIL" }
        ));
    };

    crate::log("---- AI SELFTEST (A1-A10) ----".to_string());

    // Setup, not expectation. The view lives *in* the panel window, and an
    // auto-hidden panel (R4) suspends its child webview mid-navigation — the
    // window is not on screen, so nothing gets painted and the document never
    // settles. Pin the panel for the duration of the seam so the frames exist to
    // be measured at all; the pin is lifted again before the verdict. It also
    // puts the panel up-front, so the baseline counts below are taken against a
    // panel that already exists rather than counting its birth as a view.
    if let Some(p) = ensure_panel(&app) {
        let _ = p.show();
        let _ = p.set_focus();
    }
    let _ = crate::panel_pin(Some(true));
    nap(300);

    let store = app
        .path()
        .app_config_dir()
        .ok()
        .map(|d| d.join("web.json"));
    let web_bytes_before = store.as_ref().and_then(|p| std::fs::read(p).ok());
    // Windows, not `webview_windows()`. The latter means "a window with exactly
    // one webview", so the panel drops out of that count the moment a view is
    // embedded in it — the count would move for the very reason this round
    // exists. `windows()` is the honest "how many windows are there" question,
    // and "no new window" is this round's core claim.
    let windows_before = app.windows().len();
    let views_before = app.webviews().len();

    // [A1] the table, anchor by anchor, and each URL through the same gate the
    // address bar uses (a row with a bad scheme must fail here, not in a view).
    let anchors: [(&str, &str, &str, &str); 3] = [
        ("deepseek", "DeepSeek", "https://chat.deepseek.com/", "国内"),
        ("kimi", "Kimi", "https://www.kimi.com/", "国内"),
        ("chatgpt", "ChatGPT", "https://chatgpt.com/", "国际"),
    ];
    let list = ai_list();
    let mut a1_bad: Vec<String> = Vec::new();
    if list.len() != anchors.len() {
        a1_bad.push(format!("len={} want {}", list.len(), anchors.len()));
    }
    for (i, (key, name, url, group)) in anchors.iter().enumerate() {
        match list.get(i) {
            None => a1_bad.push(format!("missing #{i} {key}")),
            Some(e) => {
                if e.key != *key || e.name != *name || e.url != *url || e.group != *group {
                    a1_bad.push(format!(
                        "#{i} got {}|{}|{}|{} want {key}|{name}|{url}|{group}",
                        e.key, e.name, e.url, e.group
                    ));
                }
                if crate::web::validate(e.url).is_err() {
                    a1_bad.push(format!("{} url rejected by validate", e.key));
                }
            }
        }
    }
    ck(
        "A1",
        a1_bad.is_empty(),
        format!(
            "ai_list() = {} entries, {}",
            list.len(),
            if a1_bad.is_empty() {
                "every anchor and URL matched".to_string()
            } else {
                a1_bad.join("; ")
            }
        ),
    );

    // [A2] an unknown key is a refusal, and a refusal opens nothing.
    let bad = open_ai(app.clone(), "__none__".to_string());
    let wins = app.windows().len();
    let views = app.webviews().len();
    ck(
        "A2",
        bad.is_err() && wins == windows_before && views == views_before,
        format!(
            "open_ai(__none__) -> {:?}, windows {windows_before}->{wins}, webviews {views_before}->{views}",
            bad.as_ref().err()
        ),
    );

    // [A3] the site appears as a webview **inside the panel**, and the number of
    // windows does not move. That is the whole point of this round: an
    // implementation that opens a window passes on URL alone and fails here.
    let deep = find("deepseek").expect("deepseek is in SITES");
    let want = crate::web::validate(deep.url).expect("the table's url passes validate");
    let opened = open_ai(app.clone(), "deepseek".to_string());
    let label = current().map(|(l, _)| l).unwrap_or_default();
    let (a3_present, a3_host) = wait_view(&app, &label, &want, "A3");
    let wins = app.windows().len();
    let views = app.webviews().len();
    let panel_there = app.get_window(crate::PANEL_LABEL).is_some();
    ck(
        "A3",
        opened.is_ok()
            && !label.is_empty()
            && a3_present
            && a3_host
            && wins == windows_before
            && views == views_before + 1
            && panel_there,
        format!(
            "open_ai(deepseek) -> {label:?} present={a3_present} host_matches={a3_host}; windows {windows_before}->{wins} (want =), webviews {views_before}->{views} (want +1), panel window there={panel_there}"
        ),
    );

    // [A4] asking again keeps the view that is up: same label, no new webview.
    let label_before_a4 = current().map(|(l, _)| l).unwrap_or_default();
    let views_before_a4 = app.webviews().len();
    let again = open_ai(app.clone(), "deepseek".to_string());
    let label_after_a4 = current().map(|(l, _)| l).unwrap_or_default();
    let views_after_a4 = app.webviews().len();
    ck(
        "A4",
        again.is_ok()
            && label_after_a4 == label_before_a4
            && views_after_a4 == views_before_a4,
        format!(
            "label {label_before_a4:?} -> {label_after_a4:?} (want same), webviews {views_before_a4}->{views_after_a4} (want =)"
        ),
    );

    // [A5] the negative control that gives the round its meaning: showing a
    // second site must take the first one's view down, and still add no window.
    //
    // "The old view is gone" is judged by `get_webview(old_label)`, not by the
    // URL: a live page rewrites its own document a moment after load (DeepSeek
    // observed doing it on 2026-10-16), so URL equality would fail while the app
    // behaves perfectly — the same false negative the previous round's A5 had to
    // be rewritten to stop making.
    let old_label = label_after_a4.clone();
    let kimi = find("kimi").expect("kimi is in SITES");
    let k_want = crate::web::validate(kimi.url).expect("the table's url passes validate");
    let k_opened = open_ai(app.clone(), "kimi".to_string());
    let new_label = current().map(|(l, _)| l).unwrap_or_default();
    let (a5_present, a5_host) = wait_view(&app, &new_label, &k_want, "A5");
    let old_gone = !old_label.is_empty() && app.get_webview(&old_label).is_none();
    let wins = app.windows().len();
    let views = app.webviews().len();
    ck(
        "A5",
        k_opened.is_ok()
            && new_label != old_label
            && a5_present
            && a5_host
            && old_gone
            && wins == windows_before
            && views == views_before + 1,
        format!(
            "open_ai(kimi) -> {new_label:?} present={a5_present} host_matches={a5_host}; previous {old_label:?} gone={old_gone} (want true); windows {windows_before}->{wins} (want =), webviews {views} (want {})",
            views_before + 1
        ),
    );

    // [A6] the view really is a phone, and 🌐's world is untouched. The UA is the
    // user's explicit requirement for this round: without it the site renders
    // its desktop breakpoint into a 341px frame.
    //
    // The probe reports more than the UA string, and that is deliberate: setting
    // the UA moves `navigator.userAgent`, but a site may instead read the client
    // hints (`userAgentData`) or merely its own viewport width — the two ways a
    // page can still show a desktop-looking layout while the UA is correct. Those
    // extra fields are **diagnostics**; the criterion below still stands on the
    // UA string alone.
    let probe_js = "JSON.stringify({ua:navigator.userAgent,\
         mobile:(navigator.userAgentData||{}).mobile,\
         brands:((navigator.userAgentData||{}).brands||[]).map(b=>b.brand+'/'+b.brandVersion).join(' '),\
         w:window.innerWidth,h:window.innerHeight,dpr:window.devicePixelRatio})";
    let mut probe: Option<serde_json::Value> = None;
    {
        // A cold webview answers `null` until its document exists, and "the UA is
        // null" is not a finding about the app. Poll instead of sampling once.
        for _ in 0..15 {
            probe = app
                .get_webview(&new_label)
                .and_then(|w| js_str(&w, probe_js))
                .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok());
            if probe.is_some() {
                break;
            }
            nap(400);
        }
    }
    let ua = probe
        .as_ref()
        .and_then(|v| v.get("ua"))
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let ua_ok = ua
        .as_deref()
        .map(|s| s.contains("iPhone") && s.contains("Mobile"))
        .unwrap_or(false);
    let hints = probe
        .as_ref()
        .map(|v| {
            let f = |k: &str| v.get(k).map(|x| x.to_string()).unwrap_or_else(|| "?".into());
            format!(
                "uaMobile={} brands=[{}] viewport={}x{} dpr={}",
                f("mobile"),
                v.get("brands").and_then(|b| b.as_str()).unwrap_or("?"),
                f("w"),
                f("h"),
                f("dpr")
            )
        })
        .unwrap_or_else(|| "<no answer>".to_string());
    let browser_absent = app.get_webview_window("browser").is_none();
    let web_bytes_after = store.as_ref().and_then(|p| std::fs::read(p).ok());
    let before_len = web_bytes_before.as_ref().map(|b| b.len()).unwrap_or(0);
    let after_len = web_bytes_after.as_ref().map(|b| b.len()).unwrap_or(0);
    ck(
        "A6",
        ua_ok && browser_absent && web_bytes_before == web_bytes_after,
        format!(
            "userAgent iPhone+Mobile={ua_ok} ({ua:?}), browser window absent={browser_absent}, web.json unchanged={} ({before_len} -> {after_len} bytes); hints[{hints}]",
            web_bytes_before == web_bytes_after
        ),
    );

    // [A9] the view can be taken down and put back. `close_ai` is what the
    // panel's own ← button calls, so this is a real user action, and it is the
    // one path that exercises building *twice* in one process.
    let closing = close_ai(app.clone());
    let gone = current().is_none() && app.get_webview(&new_label).is_none();
    // A person's reaction time lives here in real use: the ← button, then a
    // second click on a card. Closing a webview and building the next one in the
    // same breath is not something the UI can do, so the seam should not race it
    // either — the gap is setup, not a relaxed expectation.
    nap(600);
    let reopen = open_ai(app.clone(), "deepseek".to_string());
    let back_label = current().map(|(l, _)| l).unwrap_or_default();
    let (a9_present, a9_host) = wait_view(&app, &back_label, &want, "A9");
    ck(
        "A9",
        closing.is_ok()
            && gone
            && reopen.is_ok()
            && !back_label.is_empty()
            && back_label != new_label
            && a9_present
            && a9_host,
        format!(
            "close_ai -> gone={gone}; reopen deepseek -> {back_label:?} (was {new_label:?}) present={a9_present} host_matches={a9_host}"
        ),
    );

    // [A7] claims about the panel can only be settled by the panel. It clicks a
    // site no earlier check opened (ChatGPT), so a view appearing afterwards can
    // only have come from the click itself.
    let mut a7_detail = String::from("the panel window never became available");
    match crate::arm_panel(&app) {
        None => ck("A7", false, a7_detail),
        Some(p) => {
            // Let the panel's pixel sampler (spawned at creation, waking 700ms
            // later) take its reading while the default 监控 tab is up. It
            // samples the *content* area, so rendering the AI tab first would
            // print an unrelated MISMATCH. Test ordering, not an expectation
            // change.
            nap(1500);
            let nav = js_str(
                &p,
                "Array.from(document.querySelectorAll('#nav button')).map(b=>b.textContent).join(',')",
            )
            .unwrap_or_default();
            // The panel hides itself when it loses focus (R4) and a hidden
            // WebView2 may throttle the document. Putting it back on screen and
            // focused is setup, not expectation.
            let _ = p.show();
            let _ = p.set_focus();
            nap(200);
            let _ = js_str(&p, "(()=>{const b=Array.from(document.querySelectorAll('#nav button')).find(x=>x.dataset.tab==='ai');if(b)b.click();return 'ok';})()");
            let mut cards = String::new();
            for _ in 0..40 {
                cards = js_str(&p, "String(document.querySelectorAll('.ai-card').length)")
                    .unwrap_or_default();
                if cards == "3" {
                    break;
                }
                nap(200);
            }
            let names = js_str(
                &p,
                "Array.from(document.querySelectorAll('.ai-card .ai-name')).map(n=>n.textContent).join(',')",
            )
            .unwrap_or_default();
            // A real click through the delegated handler, not a direct call. The
            // view it builds is an async round trip — DOM click -> invoke -> Rust
            // command -> add_child — so it cannot be expected to exist the instant
            // `eval` returns. Wait for the effect first, then judge it.
            let old = current().map(|(l, _)| l).unwrap_or_default();
            let wins_before_click = app.windows().len();
            let views_before_click = app.webviews().len();
            let clicked = js_str(
                &p,
                "(()=>{const c=Array.from(document.querySelectorAll('.ai-card')).find(x=>x.dataset.ai==='chatgpt');if(!c)return 'no-card';c.click();return 'clicked';})()",
            )
            .unwrap_or_default();
            let mut new_label = String::new();
            let mut appeared = false;
            for _ in 0..60 {
                let cur = current().map(|(l, _)| l).unwrap_or_default();
                if !cur.is_empty() && cur != old && app.get_webview(&cur).is_some() {
                    new_label = cur;
                    appeared = true;
                    break;
                }
                nap(100);
            }
            // What the panel itself said, so a refused invoke is readable here
            // instead of invisible.
            let status = js_str(
                &p,
                "String((document.querySelector('.ai-status')||{}).textContent||'')",
            )
            .unwrap_or_default();
            let wins_after_click = app.windows().len();
            let views_after_click = app.webviews().len();
            // [A10] the frame the view actually got, against the box the panel
            // reserved for it. Read while the view is up, and only meaningful
            // when it is — so it rides on [A7]'s click rather than guessing.
            let scale = app
                .get_window(crate::PANEL_LABEL)
                .and_then(|w| w.scale_factor().ok())
                .unwrap_or(1.0);
            let got = app
                .get_webview(&new_label)
                .and_then(|w| w.size().ok())
                .map(|s| (s.width as f64 / scale, s.height as f64 / scale));
            // Straight from the DOM, not through `read_slot`'s fallback: [A10]
            // pits two independent sources against each other, and the mirrored
            // constants are the one thing that would let it agree with itself.
            let slot = app
                .panel()
                .and_then(|p| dom_slot(&p))
                .map(|s| (s.x, s.y, s.w, s.h));
            let near = |a: f64, b: f64| (a - b).abs() <= 2.0;
            let a10 = match (got, slot) {
                (Some((gw, gh)), Some((_, _, sw, sh))) => near(gw, sw) && near(gh, sh),
                _ => false,
            };
            ck(
                "A10",
                a10,
                format!(
                    "view frame (logical) = {got:?}, panel slot (x,y,w,h) = {slot:?} (want size within 2px)"
                ),
            );
            let nav_ok = nav == "监控,收藏夹,AI,待办,日历,计时器,启动";
            let names_ok = names == "DeepSeek,Kimi,ChatGPT";
            a7_detail = format!(
                "nav={nav:?} cards={cards} (want 3) names={names:?} clicked={clicked:?} -> {new_label:?} appeared={appeared} status={status:?}; windows {wins_before_click}->{wins_after_click} (want =), webviews {views_before_click}->{views_after_click} (want =: the click replaces whichever view was up)"
            );
            ck(
                "A7",
                nav_ok
                    && cards == "3"
                    && names_ok
                    && clicked == "clicked"
                    && appeared
                    && wins_after_click == wins_before_click
                    // Replacing, not adding: whatever view was up (this seam leaves
                    // DeepSeek's) is taken down as ChatGPT's goes up, so the count
                    // holds. Equality here is the single-instance rule seen from the
                    // click path.
                    && views_after_click == views_before_click,
                a7_detail,
            );
        }
    }

    // Leave nothing behind: the seam must not add windows or views to the next run.
    let _ = crate::panel_pin(Some(false));
    close_view(&app);
    crate::log(format!(
        "[AI SELFTEST VERDICT] {} - {passes} passed, {fails} failed",
        if fails == 0 { "PASS" } else { "FAIL" }
    ));
}

/// Wait until the view exists and has landed on the site's host.
///
/// `host_matches`, not URL equality: a live page rewrites its own document
/// shortly after load, which is the site filling its own frame, not this app
/// touching it (see the note on [A5]).
fn wait_view(app: &AppHandle, label: &str, want: &Url, tag: &str) -> (bool, bool) {
    let (mut present, mut host_ok) = (false, false);
    for _ in 0..100 {
        if let Some(wv) = app.get_webview(label) {
            present = true;
            host_ok = wv
                .url()
                .ok()
                .map(|u| u.host_str() == want.host_str())
                .unwrap_or(false);
            if host_ok {
                break;
            }
        }
        nap(150);
    }
    crate::log(format!(
        "[{tag}] view {label}: present={present} host_matches={host_ok}"
    ));
    (present, host_ok)
}
