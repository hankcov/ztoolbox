//! Global NIC live traffic for the capsule — `REQUIREMENTS.md` §9.14.7,
//! criteria G1–G6, seam `ZT_NET=1`.
//!
//! 2026-11-23: replaced the FlClash (mihomo) poller with **whole-machine**
//! traffic. Data source is the kernel's per-interface octet counters via
//! iphlpapi: `GetIfTable` (v1, layout proven 25 years stable) enumerates the
//! ifIndexes, then one `GetIfEntry2` per index fills a `MIB_IF_ROW2` whose
//! layout was pinned by the `probe/nic4` byte-dump — `Type@1128`,
//! `InOctets@1208`, `OutOctets@1280` (u64), byte-for-byte equal to the v1
//! counters, so no header file and no memory-guessing is involved.
//!
//! Two machine facts the probe found (all written down in §9.14.7.1 first):
//!   * This machine registers the physical NIC several times — "以太网-WFP
//!     Native MAC Layer ... Filter" rows whose counters mirror the adapter's,
//!     and whose count changes between runs (4, then 5). Blind summation would
//!     multiply the real traffic. Dedup key = **physical address**: the probe
//!     showed every mirror shares the adapter's MAC (structural, not
//!     coincidental). An earlier identical-counter dedup was tried and retired:
//!     per-row reads are not atomic, so a mirror's counters永远 lag the
//!     adapter's by the read skew and the pairs never compare equal again —
//!     the adapter got double-counted from the second sample on (seen live as
//!     a sustained ~2× display).
//!   * Loopback (`Type=24`) is excluded, which also un-double-counts FlClash's
//!     system-proxy path. TUN mode still double counts (accepted; same as
//!     Task Manager).
//!
//! Sampling runs on the existing 1s metrics tick (a plain worker thread — the
//! §9.12 rule about the event-loop thread is moot here, nothing touches
//! windows), replacing the dedicated reqwest poller. Formatting stays Rust-side
//! (G3), the front-end only renders.

use std::sync::Mutex;
use std::time::{Duration, Instant};

// ------------------------------------------------------------------- raw FFI

/// v1 `MIB_IFROW` — layout stable since forever; verified on this machine by
/// matching counters against `Get-NetAdapterStatistics` (`probe/nic.log`).
#[repr(C)]
#[derive(Clone, Copy)]
struct MibIfRow {
    name: [u16; 256],
    index: u32,
    kind: u32,
    _mtu: u32,
    _speed: u32,
    _phys_len: u32,
    _phys: [u8; 8],
    _admin: u32,
    _oper: u32,
    _last_change: u32,
    _in_octets: u32,
    _in_ucast_pkts: u32,
    _in_nucast_pkts: u32,
    _in_discards: u32,
    _in_errors: u32,
    _in_unknown_protos: u32,
    _out_octets: u32,
    _out_ucast_pkts: u32,
    _out_nucast_pkts: u32,
    _out_discards: u32,
    _out_errors: u32,
    _out_qlen: u32,
    _descr_len: u32,
    _descr: [u8; 256],
}

#[repr(C)]
struct MibIfTable {
    num_entries: u32,
    // ANY_SIZE — rows are addressed by stride, starting after NumEntries.
    _table: [MibIfRow; 1],
}

/// `MIB_IF_ROW2`, rebuilt with **probe-verified offsets** (`probe/nic4.log`,
/// 2026-11-23). Fields we don't consume are named `_skip*` and carry the exact
/// byte counts so every following offset is honest. Do NOT reorder.
#[repr(C)]
struct MibIfRow2 {
    _luid: u64,               // @0    (input: set before GetIfEntry2)
    _interface_index: u32,    // @8
    _guid: [u8; 16],          // @12
    _alias: [u16; 257],       // @28
    _description: [u16; 257], // @542
    _phys_len: u32,           // @1056
    _phys: [u8; 32],          // @1060
    _skip: [u32; 8],          // @1092 (incl. a MAC-byte copy the probe found)
    _mtu: u32,                // @1124
    kind: u32,                // @1128 (IFTYPE; 24 = softwareLoopback)
    _tunnel: u32,             // @1132
    _a: u32,                  // @1136
    _b: u32,                  // @1140
    _c: u32,                  // @1144
    _d: u32,                  // @1148
    _e: u32,                  // @1152
    _f: u32,                  // @1156
    _g: u32,                  // @1160
    _h: u32,                  // @1164
    _network_guid: [u8; 16],  // @1168
    _connection_type: u32,    // @1184
    _pad: u32,                // @1188
    _tx_speed: u64,           // @1192
    _rx_speed: u64,           // @1200
    in_octets: u64,           // @1208 (probe: equals v1 dwInOctets)
    _in_ucast_pkts: u64,      // @1216
    _in_nucast_pkts: u64,     // @1224
    _in_discards: u64,        // @1232
    _in_errors: u64,          // @1240
    _in_unknown_protos: u64,  // @1248
    _in_ucast_octets: u64,    // @1256
    _in_multicast_octets: u64, // @1264
    _in_broadcast_octets: u64, // @1272
    out_octets: u64,          // @1280 (probe: equals v1 dwOutOctets)
}

#[link(name = "iphlpapi")]
extern "system" {
    fn GetIfTable(table: *mut MibIfTable, size: *mut u32, order: i32) -> u32;
    fn ConvertInterfaceIndexToLuid(index: u32, luid: *mut u64) -> u32;
    fn GetIfEntry2(row: *mut MibIfRow2) -> u32;
}

const IF_TYPE_LOOPBACK: u32 = 24;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// One interface, reduced to what the sum needs. `phys` is the raw physical
/// address (the dedup key); empty for interfaces that don't have one.
pub struct NicRow {
    pub kind: u32,
    pub phys: Vec<u8>,
    pub input: u64,
    pub output: u64,
}

/// G2. The pure core, so the selftest can assert filter + dedup without any
/// system call. Loopback excluded; rows sharing a physical address are ONE
/// adapter (WFP mirrors) — keep the most advanced counters and count once.
pub fn sum_rows<'a>(rows: impl Iterator<Item = &'a NicRow>) -> (u64, u64) {
    // MAC -> (in, out), keeping the max per key (monotonic counters, so max =
    // the most recent read among the copies).
    let mut per_mac: Vec<(Vec<u8>, u64, u64)> = Vec::new();
    for r in rows {
        if r.kind == IF_TYPE_LOOPBACK {
            continue;
        }
        let slot = per_mac.iter_mut().find(|(mac, _, _)| *mac == r.phys);
        match slot {
            Some((_, input, output)) => {
                *input = (*input).max(r.input);
                *output = (*output).max(r.output);
            }
            None => per_mac.push((r.phys.clone(), r.input, r.output)),
        }
    }
    let mut totals = (0u64, 0u64);
    for (_, input, output) in per_mac {
        totals.0 += input;
        totals.1 += output;
    }
    totals
}

/// G2. One pass over all interfaces → the machine's global `(in, out)` octet
/// totals. Loopback is excluded; WFP mirror rows collapse via MAC-keyed dedup.
/// `None` only if the system APIs fail outright (never on this side of an
/// adapter reset — the rate layer owns that).
pub fn global_totals() -> Option<(u64, u64)> {
    unsafe { global_totals_impl() }
}

unsafe fn global_totals_impl() -> Option<(u64, u64)> {
    // v1 pass: enumerate ifIndexes.
    let mut size: u32 = 0;
    let rc = GetIfTable(std::ptr::null_mut(), &mut size, 0);
    if rc != ERROR_INSUFFICIENT_BUFFER && rc != 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    let tbl = buf.as_mut_ptr() as *mut MibIfTable;
    let rc = GetIfTable(tbl, &mut size, 0);
    if rc != 0 {
        return None;
    }
    let n = (*tbl).num_entries as usize;
    let stride = std::mem::size_of::<MibIfRow>();
    let base = (tbl as *const u8).add(std::mem::size_of::<u32>());
    let mut indexes: Vec<u32> = Vec::with_capacity(n);
    for i in 0..n {
        let row = &*(base.add(i * stride) as *const MibIfRow);
        if row.kind != IF_TYPE_LOOPBACK {
            indexes.push(row.index);
        }
    }
    // v2 pass: one ROW2 per index; u64 counters; MAC-keyed dedup.
    let mut rows: Vec<NicRow> = Vec::with_capacity(indexes.len());
    for index in indexes {
        let mut luid: u64 = 0;
        if ConvertInterfaceIndexToLuid(index, &mut luid) != 0 {
            continue;
        }
        let mut row2: MibIfRow2 = std::mem::zeroed();
        row2._luid = luid;
        if GetIfEntry2(&mut row2) != 0 {
            continue;
        }
        let len = row2._phys_len as usize;
        let phys = if len > 0 && len <= row2._phys.len() {
            row2._phys[..len].to_vec()
        } else {
            Vec::new()
        };
        rows.push(NicRow {
            kind: row2.kind,
            phys,
            input: row2.in_octets,
            output: row2.out_octets,
        });
    }
    Some(sum_rows(rows.iter()))
}

// ------------------------------------------------------------------ rate math

/// G1. Pure rate computation between two cumulative samples. A decreasing
/// counter (adapter reset / driver reload) drops the sample — the display keeps
/// the last good speed rather than showing garbage. `dt <= 0` is None too.
pub fn rate(dt_secs: f64, prev: (u64, u64), now: (u64, u64)) -> Option<(f64, f64)> {
    if dt_secs <= 0.0 {
        return None;
    }
    let up_delta = now.0.checked_sub(prev.0)?;
    let down_delta = now.1.checked_sub(prev.1)?;
    Some((up_delta as f64 / dt_secs, down_delta as f64 / dt_secs))
}

/// G3. Compact speed for a 56px capsule row: "512B", "2.0K", "20K", "1.8M".
/// `/s` is omitted — the colour-coded "up / down" row is the per-second
/// semantics. Same rules as the demo (`demo-traffic.html`), and tabular digits
/// are the front-end's job.
pub fn fmt(bps: f64) -> String {
    if bps < 1024.0 {
        return format!("{}B", bps.round() as u64);
    }
    if bps < 1024.0 * 1024.0 {
        let kb = bps / 1024.0;
        // Below 10K one decimal keeps small speeds legible; above,整数够用.
        if kb < 10.0 {
            return format!("{kb:.1}K");
        }
        return format!("{kb:.0}K");
    }
    format!("{:.1}M", bps / (1024.0 * 1024.0))
}

// ----------------------------------------------------------------- tick state

struct Sample {
    at: Instant,
    totals: (u64, u64),
}

struct State {
    /// Last good per-second rate (B/s), or None until two samples landed.
    speed: Option<(f64, f64)>,
    last: Option<Sample>,
}

static STATE: Mutex<State> = Mutex::new(State {
    speed: None,
    last: None,
});

/// What the metrics tick consumes. `None` = warm-up (first sample not in yet);
/// the capsule shows "—" only for that first second, then always real data.
pub fn snapshot() -> Option<(String, String)> {
    let st = STATE.lock().ok()?;
    let (up, down) = st.speed?;
    Some((fmt(up), fmt(down)))
}

/// G4. Called once per 1s metrics tick. An API failure keeps the previous
/// state untouched (a single bad read must not blank the display).
pub fn tick_sample() {
    let Some(totals) = global_totals() else {
        return;
    };
    let now = Sample {
        at: Instant::now(),
        totals,
    };
    let mut st = STATE.lock().expect("net state");
    if let Some(prev) = &st.last {
        let dt = now.at.duration_since(prev.at).as_secs_f64();
        if let Some(sp) = rate(dt, prev.totals, now.totals) {
            st.speed = Some(sp);
        }
        // A dropped sample (reset or dt<=0) keeps the last speed.
    }
    st.last = Some(now);
}

// ------------------------------------------------------------------- selftest

/// `ZT_NET=1`: G1–G3 are pure and run everywhere; G4's live half samples the
/// real kernel counters twice — **this works in-session** (no webview involved,
/// unlike the FlClash version). G5/G6 ride the real pipeline in a user session.
pub fn selftest() {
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

    crate::log("---- NET SELFTEST (G1-G4) ----".to_string());

    // [G1] rate math: normal, reset, dt<=0.
    let ok = rate(1.0, (100, 200), (2100, 4200));
    let reset = rate(1.0, (5000, 5000), (10, 10));
    let dt0 = rate(0.0, (1, 1), (2, 2));
    let g1 = ok == Some((2000.0, 4000.0)) && reset.is_none() && dt0.is_none();
    ck(
        "G1",
        g1,
        format!("1s delta -> {ok:?} (want (2000,4000)), counter reset -> None, dt=0 -> None"),
    );

    // [G2] filter + dedup on synthetic rows. The ethernet adapter and its WFP
    // mirror share a MAC -> counted once (max counters). Loopback excluded.
    // A second REAL adapter (own MAC) is NOT collapsed — regression guard
    // against over-dedup. Idle adapters add zeros, harmless.
    let mac_a = vec![0x24u8, 0xfb, 0xe3, 0x43, 0x65, 0xfd];
    let mac_w = vec![0xaau8, 0xbb, 0xcc, 0xdd, 0xee, 0xff];
    let mac_d = vec![0x11u8, 0x22, 0x33, 0x44, 0x55, 0x66];
    let rows = [
        NicRow { kind: 6, phys: mac_a.clone(), input: 100, output: 200 },
        NicRow { kind: 24, phys: vec![0x00, 0x00], input: 999, output: 999 }, // loopback
        NicRow { kind: 6, phys: mac_a.clone(), input: 90, output: 190 },      // WFP mirror (older read)
        NicRow { kind: 71, phys: mac_w.clone(), input: 0, output: 0 },        // idle WLAN
        NicRow { kind: 6, phys: mac_d.clone(), input: 10, output: 20 },       // second real adapter
    ];
    let g2 = sum_rows(rows.iter()) == (110, 220);
    ck(
        "G2",
        g2,
        format!("5 synthetic rows (mirror+loopback+idle+2nd adapter) -> {:?} (want (110,220))", sum_rows(rows.iter())),
    );

    // [G3] exact rendering table (byte for byte).
    let table = [
        (512.0, "512B"),
        (2048.0, "2.0K"),
        (20480.0, "20K"),
        (1_887_436.8, "1.8M"),
    ];
    let g3_bad: Vec<String> = table
        .iter()
        .filter(|(v, want)| &fmt(*v) != want)
        .map(|(v, want)| format!("fmt({v})={} want {want}", fmt(*v)))
        .collect();
    ck(
        "G3",
        g3_bad.is_empty(),
        if g3_bad.is_empty() {
            format!("{} cases exact: {:?}", table.len(), table.iter().map(|(v, _)| fmt(*v)).collect::<Vec<_>>())
        } else {
            g3_bad.join("; ")
        },
    );

    // [G4 live] the real kernel counters, twice. In-session this is already the
    // full sampling chain — only the capsule's paint (G5) stays for a user run.
    let t1 = global_totals();
    std::thread::sleep(Duration::from_secs(1));
    let t2 = global_totals();
    let g4 = match (t1, t2) {
        (Some(a), Some(b)) => {
            let din = b.0.checked_sub(a.0);
            let dout = b.1.checked_sub(a.1);
            crate::log(format!(
                "[G4 SAMPLE] totals {a:?} -> {b:?}, 1s delta in={din:?} out={dout:?}"
            ));
            true
        }
        _ => false,
    };
    ck("G4", g4, format!("two real GetIfEntry2 passes 1s apart -> t1={t1:?} t2={t2:?}"));

    crate::log(format!(
        "[NET SELFTEST VERDICT] {} - {passes} passed, {fails} failed",
        if fails == 0 { "PASS" } else { "FAIL" }
    ));
}
