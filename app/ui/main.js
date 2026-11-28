// Capsule front-end.
//
// Phase 1 responsibilities:
//   1. Render the numbers pushed from Rust (the authoritative update path).
//   2. Independently measure whether a front-end setInterval is throttled while
//      this window is unfocused — the open question that decides where metric
//      refresh must live.
//   3. Drag the window (ReleaseCapture path in Rust).
//   4. Report measurements back to Rust so they land in the probe log.

const { invoke } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

const el = {
  cpu: document.getElementById("v-cpu"),
  mem: document.getElementById("v-mem"),
  used: document.getElementById("v-used"),
  netUp: document.getElementById("v-up"),
  netDown: document.getElementById("v-down"),
  t1: document.getElementById("t-cpu"),
  t2: document.getElementById("t-mem"),
  t3: document.getElementById("t-used"),
  live: document.getElementById("live"),
  timerTag: document.getElementById("timer-tag"),
  timerVal: document.getElementById("v-timer"),
  capsule: document.getElementById("capsule"),
  timerBarFill: document.querySelector("#timer-bar i"),
};

// ---------------------------------------------------------------- appearance

function applyAppearance(a) {
  if (!a) return;
  const cap = Number(a.capsule_opacity);
  if (Number.isFinite(cap)) {
    document.documentElement.style.setProperty("--opacity", String(cap));
  }
}

invoke("appearance_get")
  .then(applyAppearance)
  .catch((e) => console.error("appearance_get failed", e));

listen("appearance-changed", (event) => applyAppearance(event.payload)).catch(
  (e) => console.error("listen appearance failed", e)
);

// ---------------------------------------------------------------- metrics in

let metricsReceived = 0;
let lastMetricsAt = 0;
let lastRows = null;
let lastNet = null;
let timerMode = false;

// Compact percent for a 48px capsule row. Mirrors opencode.rs::compact_pct:
// widest is "100%" (4 glyphs) — inside the measured 6-glyph budget.
// No key / no fetch yet → placeholder is 0% (not "--").
function fmtGoPct(w) {
  if (!w || typeof w.percent !== "number" || !Number.isFinite(w.percent)) {
    return "0%";
  }
  if (w.percent < 1) return "<1%";
  return Math.round(Math.min(100, Math.max(0, w.percent))) + "%";
}

function setTimerMode(on, tag, label) {
  if (on) {
    if (!timerMode) {
      el.capsule.classList.add("timer-mode");
      timerMode = true;
      lastRows = null; // force rows/geometry re-report after mode switch
    }
    if (tag != null) el.timerTag.textContent = tag;
    if (label != null) el.timerVal.textContent = label;
  } else if (timerMode) {
    el.capsule.classList.remove("timer-mode");
    timerMode = false;
    lastRows = null;
  }
}

function onMetrics(payload) {
  metricsReceived++;
  lastMetricsAt = performance.now();

  // Three rows: system (CPU%/mem%/used) or OpenCode Go (5h/week/month %).
  // Source is chosen in the panel gear and pushed with every metrics frame.
  // Labels (.tag) follow the source too — values stay percent on the capsule.
  const src = payload.capsule_source || "system";
  const go = payload.go;
  let cpu, mem, used, tags;
  if (src === "opencode") {
    tags = ["5h", "周", "月"];
    cpu = fmtGoPct(go && go.rolling);
    mem = fmtGoPct(go && go.weekly);
    used = fmtGoPct(go && go.monthly);
  } else {
    tags = ["CPU", "内存", "已用"];
    cpu = payload.cpu_label == null ? "--" : `${payload.cpu_label}`;
    mem = payload.mem_label == null ? "--" : `${payload.mem_label}`;
    used = payload.used_label == null ? "--" : `${payload.used_label}`;
  }

  el.t1.textContent = tags[0];
  el.t2.textContent = tags[1];
  el.t3.textContent = tags[2];
  el.cpu.textContent = cpu;
  el.mem.textContent = mem;
  el.used.textContent = used;
  el.live.classList.remove("stale");

  // FlClash speed (#22 §9.14): labels are pre-formatted Rust-side (N3). null =
  // controller unreachable/absent — rows go idle-grey with "—". The live dot
  // keeps its own meaning (metrics pipeline is alive either way).
  const net = payload.net;
  const netUp = net ? net[0] : "—";
  const netDown = net ? net[1] : "—";
  el.netUp.textContent = netUp;
  el.netDown.textContent = netDown;
  el.netUp.classList.toggle("idle", !net);
  el.netDown.classList.toggle("idle", !net);

  // N5 seam: what the capsule actually painted, on change only. Sent before the
  // timer branch so the report never depends on which mode is active. A net
  // change also re-reports geometry — the widest "1.88M" must be measured too,
  // not just the three rows above.
  const netRow = `${netUp}|${netDown}`;
  if (netRow !== lastNet) {
    lastNet = netRow;
    invoke("report_net", { text: netRow }).catch(() => {});
    reportGeometry();
  }

  // Countdown owns the whole capsule while active (horizontal 160x48).
  const t = payload.timer;
  if (t && t.active) {
    setTimerMode(true, t.tag || "计时", t.label || "00:00");
    if (el.timerBarFill) {
      const total = t.total_secs || 1;
      const remaining = Math.max(0, Math.min(total, t.remaining_secs || 0));
      const pct = Math.round((remaining / total) * 100);
      el.timerBarFill.style.width = pct + "%";
    }
    const rows = `T|${t.tag}|${t.label}`;
    if (rows !== lastRows) {
      lastRows = rows;
      invoke("report_capsule_rows", { text: rows }).catch(() => {});
      reportGeometry();
    }
    return;
  }
  setTimerMode(false);

  // Seam: tells Rust the rows this capsule actually painted. Without it, "the
  // push worked" and "the capsule shows the number" are indistinguishable.
  // Tags are part of the key so a source-only flip still re-reports (T7 still
  // compares values only via LAST_LABELS — tags ride along for [G8] visibility).
  // Only sent on change, so it is not a per-second call.
  const tagRow = tags.join(",");
  const valRow = [cpu, mem, used].join("|");
  const rows = `${tagRow}=${valRow}`;
  if (rows !== lastRows) {
    lastRows = rows;
    invoke("report_capsule_rows", { text: valRow }).catch(() => {});
    reportGeometry();
  }
}

// A string reaching the DOM is not the same as a string being legible. "3.02M" is
// the widest value this capsule has ever had to draw, and at 48px the failure mode
// is silent clipping - every other assertion here would still pass. So measure the
// rendered boxes and let Rust compare them against the capsule's inner width.
function reportGeometry() {
  const vw = document.getElementById("capsule").clientWidth;
  let widest = 0;
  let widestText = "";
  const nodes = timerMode
    ? [el.timerVal, el.timerTag]
    : [el.cpu, el.mem, el.used, el.netUp, el.netDown];
  for (const node of nodes) {
    if (!node) continue;
    const r = node.getBoundingClientRect();
    if (r.width > widest) {
      widest = r.width;
      widestText = node.textContent;
    }
  }
  invoke("report_capsule_geometry", {
    viewport: vw,
    widest: +widest.toFixed(1),
    text: widestText,
  }).catch(() => {});
}

listen("metrics", (event) => onMetrics(event.payload)).catch((e) =>
  console.error("listen failed", e)
);

// Liveness: if nothing arrives for 3s, dim the dot.
setInterval(() => {
  if (performance.now() - lastMetricsAt > 3000) el.live.classList.add("stale");
}, 1000);

// -------------------------------------------------- throttling measurement

// Nominal 1000ms. If the webview throttles unfocused timers, the measured gaps
// will be much larger than 1000 and the metrics must be pushed from Rust.
const HEARTBEAT_NOMINAL = 1000;
const gaps = [];
let lastTick = performance.now();
let ticksSinceReport = 0;

setInterval(() => {
  const now = performance.now();
  gaps.push(now - lastTick);
  lastTick = now;
  ticksSinceReport++;

  if (ticksSinceReport >= 2) {
    ticksSinceReport = 0;
    invoke("report_heartbeat", {
      gaps: gaps.slice(-5),
      received: metricsReceived,
      hidden: document.hidden,
      focused: document.hasFocus(),
      nominal: HEARTBEAT_NOMINAL,
    }).catch((e) => console.error("report_heartbeat failed", e));
  }
}, HEARTBEAT_NOMINAL);

// ------------------------------------------------------------------- drag

// Known constraint: data-tauri-drag-region does not work on decorations:false
// windows (zero Moved events), so the drag goes through Win32 ReleaseCapture.
//
// Click-vs-drag is decided in Rust, NOT here: start_drag blocks inside Windows'
// modal move loop, which owns the mouse capture, so the webview never receives a
// mouseup. Any JS-side click test would silently never fire.
document.getElementById("capsule").addEventListener("mousedown", (e) => {
  if (e.button !== 0) return;
  // Diagnostic seam: without this, "synthetic input never arrived" and "invoke
  // failed" look identical in the log.
  invoke("report_mousedown").catch(() => {});
  invoke("start_drag").catch((err) => console.error("start_drag failed", err));
});

// Report boot so the log shows the front-end actually executed.
invoke("report_boot").catch((e) => console.error("report_boot failed", e));
