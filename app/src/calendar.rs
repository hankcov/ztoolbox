//! 日历 tab data (docs/REQUIREMENTS.md §8 / R7): lunar dates for 2024–2028,
//! the 24 solar terms for 2024–2028, the State Council holiday / 调休 tables
//! for 2025 and 2026, plus the fixed Gregorian festivals. Everything is
//! compiled in — the panel never hits the network and no crate is added.
//!
//! Lunar month lengths come from cn.nongli.info's year pages (2024–2029) and
//! are chain-checked: CNY + Σ(month lengths) equals the next year's CNY for
//! all five years; the holiday tables are transcribed from gov.cn
//! 国办发明电〔2024〕12号 and 〔2025〕7号.

use serde::Serialize;

// --------------------------------------------------------- civil date math

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`). The whole
/// calendar is a handful of table lookups, so chrono is not worth a dependency.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn is_leap(y: u32) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        2 => 28,
        _ => 0,
    }
}

/// 0 = Monday .. 6 = Sunday, the grid's week-start-Monday layout.
pub fn wd_mon0(y: u32, m: u32, d: u32) -> u8 {
    (days_from_civil(y as i64, m as i64, d as i64) + 3).rem_euclid(7) as u8
}

// ------------------------------------------------------------------- lunar

const MONTH_NAMES: [&str; 12] = [
    "正月", "二月", "三月", "四月", "五月", "六月", "七月", "八月", "九月", "十月", "十一月", "腊月",
];

const DAY_NAMES: [&str; 30] = [
    "初一", "初二", "初三", "初四", "初五", "初六", "初七", "初八", "初九", "初十", "十一", "十二",
    "十三", "十四", "十五", "十六", "十七", "十八", "十九", "二十", "廿一", "廿二", "廿三", "廿四",
    "廿五", "廿六", "廿七", "廿八", "廿九", "三十",
];

struct LunarYear {
    /// Gregorian year the lunar year starts in (its 正月初一).
    year: u32,
    /// (month, day) of 正月初一 in `year`.
    cny: (u32, u32),
    /// 0 = no leap month; otherwise the 0-based index of the base month that
    /// the leap month repeats (5 = 六月 is repeated as 闰六月).
    leap: usize,
    /// Month lengths in order, leap month inserted after its base month.
    lens: &'static [u8],
}

const LUNAR: [LunarYear; 5] = [
    LunarYear {
        year: 2024,
        cny: (2, 10),
        leap: 0,
        lens: &[29, 30, 29, 29, 30, 29, 30, 30, 29, 30, 30, 29],
    },
    LunarYear {
        year: 2025,
        cny: (1, 29),
        leap: 5,
        lens: &[30, 29, 30, 29, 29, 30, 29, 30, 29, 30, 30, 30, 29],
    },
    LunarYear {
        year: 2026,
        cny: (2, 17),
        leap: 0,
        lens: &[30, 29, 30, 29, 29, 30, 29, 29, 30, 30, 30, 29],
    },
    LunarYear {
        year: 2027,
        cny: (2, 6),
        leap: 0,
        lens: &[30, 30, 29, 30, 29, 29, 30, 29, 29, 30, 30, 29],
    },
    LunarYear {
        year: 2028,
        cny: (1, 26),
        leap: 4,
        lens: &[30, 30, 30, 29, 30, 29, 29, 30, 29, 29, 30, 30, 29],
    },
];

/// Lunar 2028 runs into January 2029, past the last table row; this bounds it
/// so 2029-02-13 (the next 春节) is the first day with no lunar label [C2].
const CNY_2029: (u32, u32, u32) = (2029, 2, 13);

/// (month name, day name, is it a month start). `None` outside lunar
/// 2024..=2028 — the panel then shows the weekday/weekend and no lunar text.
pub fn lunar_of(y: u32, m: u32, d: u32) -> Option<(String, String, bool)> {
    let z = days_from_civil(y as i64, m as i64, d as i64);
    let first = days_from_civil(LUNAR[0].year as i64, LUNAR[0].cny.0 as i64, LUNAR[0].cny.1 as i64);
    let last = days_from_civil(CNY_2029.0 as i64, CNY_2029.1 as i64, CNY_2029.2 as i64);
    if z < first || z >= last {
        return None;
    }
    for ly in &LUNAR {
        let cny = days_from_civil(ly.year as i64, ly.cny.0 as i64, ly.cny.1 as i64);
        let span: i64 = ly.lens.iter().map(|l| *l as i64).sum();
        if z < cny || z >= cny + span {
            continue;
        }
        let off = (z - cny) as usize;
        let mut cum = 0usize;
        for (pos, len) in ly.lens.iter().enumerate() {
            let len = *len as usize;
            if off < cum + len {
                let day = off - cum + 1;
                // Position -> name index, undoing the leap month's insertion.
                let (name_idx, leap) = if ly.leap == 0 || pos <= ly.leap {
                    (pos, false)
                } else if pos == ly.leap + 1 {
                    (ly.leap, true)
                } else {
                    (pos - 1, false)
                };
                let month = if leap {
                    format!("闰{}", MONTH_NAMES[name_idx])
                } else {
                    MONTH_NAMES[name_idx].to_string()
                };
                return Some((month, DAY_NAMES[day - 1].to_string(), day == 1));
            }
            cum += len;
        }
    }
    None
}

// ----------------------------------------------------------- solar terms

/// (year, month, day, name) for 2024–2028, sorted. Three rows carry a
/// festival and the term in one cell on the source page and were pulled out
/// separately and cross-checked against independent almanacs: 春分 2026-03-20,
/// 立秋 2027-08-08, 寒露 2027-10-08.
const TERMS: &[(u32, u32, u32, &str)] = &[
        (2024, 1, 6, "小寒"),
        (2024, 1, 20, "大寒"),
        (2024, 2, 4, "立春"),
        (2024, 2, 19, "雨水"),
        (2024, 3, 5, "惊蛰"),
        (2024, 3, 20, "春分"),
        (2024, 4, 4, "清明"),
        (2024, 4, 19, "谷雨"),
        (2024, 5, 5, "立夏"),
        (2024, 5, 20, "小满"),
        (2024, 6, 5, "芒种"),
        (2024, 6, 21, "夏至"),
        (2024, 7, 6, "小暑"),
        (2024, 7, 22, "大暑"),
        (2024, 8, 7, "立秋"),
        (2024, 8, 22, "处暑"),
        (2024, 9, 7, "白露"),
        (2024, 9, 22, "秋分"),
        (2024, 10, 8, "寒露"),
        (2024, 10, 23, "霜降"),
        (2024, 11, 7, "立冬"),
        (2024, 11, 22, "小雪"),
        (2024, 12, 6, "大雪"),
        (2024, 12, 21, "冬至"),
        (2025, 1, 5, "小寒"),
        (2025, 1, 20, "大寒"),
        (2025, 2, 3, "立春"),
        (2025, 2, 18, "雨水"),
        (2025, 3, 5, "惊蛰"),
        (2025, 3, 20, "春分"),
        (2025, 4, 4, "清明"),
        (2025, 4, 20, "谷雨"),
        (2025, 5, 5, "立夏"),
        (2025, 5, 21, "小满"),
        (2025, 6, 5, "芒种"),
        (2025, 6, 21, "夏至"),
        (2025, 7, 7, "小暑"),
        (2025, 7, 22, "大暑"),
        (2025, 8, 7, "立秋"),
        (2025, 8, 23, "处暑"),
        (2025, 9, 7, "白露"),
        (2025, 9, 23, "秋分"),
        (2025, 10, 8, "寒露"),
        (2025, 10, 23, "霜降"),
        (2025, 11, 7, "立冬"),
        (2025, 11, 22, "小雪"),
        (2025, 12, 7, "大雪"),
        (2025, 12, 21, "冬至"),
        (2026, 1, 5, "小寒"),
        (2026, 1, 20, "大寒"),
        (2026, 2, 4, "立春"),
        (2026, 2, 18, "雨水"),
        (2026, 3, 5, "惊蛰"),
        (2026, 3, 20, "春分"),
        (2026, 4, 5, "清明"),
        (2026, 4, 20, "谷雨"),
        (2026, 5, 5, "立夏"),
        (2026, 5, 21, "小满"),
        (2026, 6, 5, "芒种"),
        (2026, 6, 21, "夏至"),
        (2026, 7, 7, "小暑"),
        (2026, 7, 23, "大暑"),
        (2026, 8, 7, "立秋"),
        (2026, 8, 23, "处暑"),
        (2026, 9, 7, "白露"),
        (2026, 9, 23, "秋分"),
        (2026, 10, 8, "寒露"),
        (2026, 10, 23, "霜降"),
        (2026, 11, 7, "立冬"),
        (2026, 11, 22, "小雪"),
        (2026, 12, 7, "大雪"),
        (2026, 12, 22, "冬至"),
        (2027, 1, 5, "小寒"),
        (2027, 1, 20, "大寒"),
        (2027, 2, 4, "立春"),
        (2027, 2, 19, "雨水"),
        (2027, 3, 6, "惊蛰"),
        (2027, 3, 21, "春分"),
        (2027, 4, 5, "清明"),
        (2027, 4, 20, "谷雨"),
        (2027, 5, 6, "立夏"),
        (2027, 5, 21, "小满"),
        (2027, 6, 6, "芒种"),
        (2027, 6, 21, "夏至"),
        (2027, 7, 7, "小暑"),
        (2027, 7, 23, "大暑"),
        (2027, 8, 8, "立秋"),
        (2027, 8, 23, "处暑"),
        (2027, 9, 8, "白露"),
        (2027, 9, 23, "秋分"),
        (2027, 10, 8, "寒露"),
        (2027, 10, 23, "霜降"),
        (2027, 11, 7, "立冬"),
        (2027, 11, 22, "小雪"),
        (2027, 12, 7, "大雪"),
        (2027, 12, 22, "冬至"),
        (2028, 1, 6, "小寒"),
        (2028, 1, 20, "大寒"),
        (2028, 2, 4, "立春"),
        (2028, 2, 19, "雨水"),
        (2028, 3, 5, "惊蛰"),
        (2028, 3, 20, "春分"),
        (2028, 4, 4, "清明"),
        (2028, 4, 19, "谷雨"),
        (2028, 5, 5, "立夏"),
        (2028, 5, 20, "小满"),
        (2028, 6, 5, "芒种"),
        (2028, 6, 21, "夏至"),
        (2028, 7, 6, "小暑"),
        (2028, 7, 22, "大暑"),
        (2028, 8, 7, "立秋"),
        (2028, 8, 22, "处暑"),
        (2028, 9, 7, "白露"),
        (2028, 9, 22, "秋分"),
        (2028, 10, 8, "寒露"),
        (2028, 10, 23, "霜降"),
        (2028, 11, 7, "立冬"),
        (2028, 11, 22, "小雪"),
        (2028, 12, 6, "大雪"),
        (2028, 12, 21, "冬至"),
];

pub fn term_of(y: u32, m: u32, d: u32) -> Option<&'static str> {
    TERMS
        .iter()
        .find(|(yy, mm, dd, _)| *yy == y && *mm == m && *dd == d)
        .map(|(_, _, _, name)| *name)
}

// -------------------------------------------------------------- festivals

/// Fixed Gregorian festivals, applied to every year in range.
const SOLAR_FESTS: &[(u32, u32, &str)] = &[
    (1, 1, "元旦"),
    (3, 8, "妇女节"),
    (3, 12, "植树节"),
    (5, 4, "青年节"),
    (6, 1, "儿童节"),
    (7, 1, "建党节"),
    (8, 1, "建军节"),
    (9, 10, "教师节"),
    (10, 1, "国庆节"),
];

/// Lunar festivals by Gregorian date, 2024–2028 (春节 / 除夕 / 端午 / 中秋 …).
const LUNAR_FESTS: &[(u32, u32, u32, &str)] = &[
        (2024, 1, 18, "腊八节"),
        (2024, 2, 9, "除夕"),
        (2024, 2, 10, "春节"),
        (2024, 2, 24, "元宵节"),
        (2024, 3, 11, "龙抬头"),
        (2024, 6, 10, "端午节"),
        (2024, 8, 10, "七夕"),
        (2024, 8, 18, "中元节"),
        (2024, 9, 17, "中秋节"),
        (2024, 10, 11, "重阳节"),
        (2025, 1, 7, "腊八节"),
        (2025, 1, 28, "除夕"),
        (2025, 1, 29, "春节"),
        (2025, 2, 12, "元宵节"),
        (2025, 3, 1, "龙抬头"),
        (2025, 5, 31, "端午节"),
        (2025, 8, 29, "七夕"),
        (2025, 9, 6, "中元节"),
        (2025, 10, 6, "中秋节"),
        (2025, 10, 29, "重阳节"),
        (2026, 1, 26, "腊八节"),
        (2026, 2, 16, "除夕"),
        (2026, 2, 17, "春节"),
        (2026, 3, 3, "元宵节"),
        (2026, 3, 20, "龙抬头"),
        (2026, 6, 19, "端午节"),
        (2026, 8, 19, "七夕"),
        (2026, 8, 27, "中元节"),
        (2026, 9, 25, "中秋节"),
        (2026, 10, 18, "重阳节"),
        (2027, 1, 15, "腊八节"),
        (2027, 2, 5, "除夕"),
        (2027, 2, 6, "春节"),
        (2027, 2, 20, "元宵节"),
        (2027, 3, 9, "龙抬头"),
        (2027, 6, 9, "端午节"),
        (2027, 8, 8, "七夕"),
        (2027, 8, 16, "中元节"),
        (2027, 9, 15, "中秋节"),
        (2027, 10, 8, "重阳节"),
        (2028, 1, 4, "腊八节"),
        (2028, 1, 25, "除夕"),
        (2028, 1, 26, "春节"),
        (2028, 2, 9, "元宵节"),
        (2028, 2, 26, "龙抬头"),
        (2028, 5, 28, "端午节"),
        (2028, 8, 26, "七夕"),
        (2028, 9, 3, "中元节"),
        (2028, 10, 3, "中秋节"),
        (2028, 10, 26, "重阳节"),
];

pub fn fest_of(y: u32, m: u32, d: u32) -> Option<&'static str> {
    let lunar = LUNAR_FESTS
        .iter()
        .find(|(yy, mm, dd, _)| *yy == y && *mm == m && *dd == d)
        .map(|(_, _, _, name)| *name);
    if lunar.is_some() {
        return lunar;
    }
    if (2024..=2028).contains(&y) {
        SOLAR_FESTS
            .iter()
            .find(|(mm, dd, _)| *mm == m && *dd == d)
            .map(|(_, _, name)| *name)
    } else {
        None
    }
}

// ----------------------------------------------------- holiday / 调休 tables

/// Rest spans as (m1, d1, m2, d2) within one year — 元旦 … 国庆中秋.
const REST_2025: &[[u32; 4]] = &[
    [1, 1, 1, 1],
    [1, 28, 2, 4],
    [4, 4, 4, 6],
    [5, 1, 5, 5],
    [5, 31, 6, 2],
    [10, 1, 10, 8],
];

/// Days that are ordinary weekends off are NOT in here; these are the
/// 调休上班 days (Saturdays/Sundays you have to work).
const WORK_2025: &[[u32; 4]] = &[
    [1, 26, 1, 26],
    [2, 8, 2, 8],
    [4, 27, 4, 27],
    [9, 28, 9, 28],
    [10, 11, 10, 11],
];

const REST_2026: &[[u32; 4]] = &[
    [1, 1, 1, 3],
    [2, 15, 2, 23],
    [4, 4, 4, 6],
    [5, 1, 5, 5],
    [6, 19, 6, 21],
    [9, 25, 9, 27],
    [10, 1, 10, 7],
];

const WORK_2026: &[[u32; 4]] = &[
    [1, 4, 1, 4],
    [2, 14, 2, 14],
    [2, 28, 2, 28],
    [5, 9, 5, 9],
    [9, 20, 9, 20],
    [10, 10, 10, 10],
];

/// Years whose holiday table is built in; every other year degrades to
/// "该年放假安排未内置" [C2].
pub const HOLIDAY_YEARS: [u32; 2] = [2025, 2026];

/// `Some(true)` = 法定放假, `Some(false)` = 调休上班, `None` = 未内置.
pub fn rest_kind(y: u32, m: u32, d: u32) -> Option<bool> {
    let (rest, work): (&[[u32; 4]], &'static [[u32; 4]]) = match y {
        2025 => (REST_2025, WORK_2025),
        2026 => (REST_2026, WORK_2026),
        _ => return None,
    };
    let z = days_from_civil(y as i64, m as i64, d as i64);
    if rest.iter().any(|s| in_span(y, z, s)) {
        return Some(true);
    }
    if work.iter().any(|s| in_span(y, z, s)) {
        return Some(false);
    }
    None
}

fn in_span(y: u32, z: i64, s: &[u32; 4]) -> bool {
    let a = days_from_civil(y as i64, s[0] as i64, s[1] as i64);
    let b = days_from_civil(y as i64, s[2] as i64, s[3] as i64);
    z >= a && z <= b
}

// ----------------------------------------------------------------- command

#[derive(Clone, Serialize)]
pub struct CalDay {
    /// "2026-09-30"
    pub date: String,
    /// 0 = Monday .. 6 = Sunday (weekend = 5 | 6)
    pub wd: u8,
    /// Lunar month name; "" when the date is outside 2024..=2028.
    pub lunar_month: String,
    pub lunar_day: String,
    /// True on 初一 and on the 1st of the Gregorian month: the panel shows
    /// "七月二十" instead of a bare "二十" on those days only.
    pub month_start: bool,
    pub festival: String,
    pub term: String,
    /// Some(true) = 休, Some(false) = 班, None = not in a built-in table.
    pub rest: Option<bool>,
}

#[derive(Clone, Serialize)]
pub struct CalMonth {
    pub y: u32,
    pub m: u32,
    pub days: Vec<CalDay>,
    pub rest_count: u32,
    pub work_count: u32,
    /// False for years outside 2025/2026 → panel shows「该年放假安排未内置」.
    pub holiday_table: bool,
}

#[tauri::command]
pub fn cal_month(y: u32, m: u32) -> Result<CalMonth, String> {
    if !(1..=12).contains(&m) {
        return Err(format!("月份应为 1-12，收到 {m}"));
    }
    if !(1900..=2100).contains(&y) {
        return Err(format!("年份应在 1900-2100，收到 {y}"));
    }
    let total = days_in_month(y, m);
    let mut days = Vec::with_capacity(total as usize);
    let mut rest_count = 0u32;
    let mut work_count = 0u32;
    for d in 1..=total {
        let (lunar_month, lunar_day, month_start) =
            lunar_of(y, m, d).unwrap_or_else(|| (String::new(), String::new(), false));
        let rest = rest_kind(y, m, d);
        match rest {
            Some(true) => rest_count += 1,
            Some(false) => work_count += 1,
            None => {}
        }
        days.push(CalDay {
            date: format!("{y:04}-{m:02}-{d:02}"),
            wd: wd_mon0(y, m, d),
            lunar_month,
            lunar_day,
            month_start,
            festival: fest_of(y, m, d).unwrap_or_default().to_string(),
            term: term_of(y, m, d).unwrap_or_default().to_string(),
            rest,
        });
    }
    Ok(CalMonth {
        y,
        m,
        days,
        rest_count,
        work_count,
        holiday_table: HOLIDAY_YEARS.contains(&y),
    })
}
