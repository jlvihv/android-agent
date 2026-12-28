//! 定时任务（Scheduled Tasks）与会话唤醒引擎。
//!
//! 设计要点：
//! - 零新增外部 crate：本地时间换算直接用 `libc::localtime_r` + `libc::mktime`，
//!   支持 `once` / `interval` / `daily` / `weekly` / 5 段 `cron`。
//! - 会话唤醒：支持 `reuse`（唤醒指定会话，自动 `ensure_loaded` 从 SQLite 恢复被淘汰的
//!   历史；空闲时直接 `begin_turn` + `run_turn`，忙碌时 `enqueue` + `continue_with_queued`）
//!   与 `new`（每次触发新建 `[定时] <名称>` 会话）。
//! - 防重入：通过 `AppState::schedule_running` 按任务 ID 去重，避免慢任务堆积重复执行。
//! - 过期补救：一次性任务超过 15 分钟未触发标为 `missed` 并停用；周期任务直接跳到下一个未来槽位。

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::agent::{self, now_ms};
use crate::db::ScheduleRow;
use crate::state::{AppState, QueuedMsg};
use crate::Core;

/// 一次性任务允许的启动/休眠延迟宽限（15 分钟）。超过则记为 missed。
pub const MISFIRE_GRACE_MS: u64 = 15 * 60 * 1000;

/// 调度循环最大休眠间隔（秒）：及时感知系统休眠唤醒或时钟调整。
const MAX_SLEEP_SECS: u64 = 60;

/// 周期任务的最小间隔（秒）。
const MIN_INTERVAL_SECS: u64 = 60;

/// 事件唤醒条件脚本的执行超时（秒）。
const CONDITION_TIMEOUT_SECS: u64 = 30;

/// 注入到 AI 唤醒消息中的条件脚本输出最大字符数。
const CONDITION_OUTPUT_MAX_CHARS: usize = 4000;

/// HTTP 响应里的定时任务视图。
#[derive(Clone, Debug, Serialize)]
pub struct ScheduleView {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub kind: String,
    pub spec: String,
    pub session_mode: String,
    pub session_id: Option<String>,
    pub session_title: Option<String>,
    pub condition_cmd: Option<String>,
    pub auto_delete: bool,
    pub enabled: bool,
    pub running: bool,
    pub created_at: u64,
    pub updated_at: u64,
    pub next_run_ms: Option<u64>,
    pub last_run_ms: Option<u64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub run_count: u64,
}

/// 创建或更新定时任务的请求体。
#[derive(Clone, Debug, Deserialize)]
pub struct ScheduleInput {
    pub name: String,
    pub prompt: String,
    pub kind: String,
    pub spec: String,
    #[serde(default = "default_session_mode")]
    pub session_mode: String,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub condition_cmd: Option<String>,
    #[serde(default)]
    pub auto_delete: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_session_mode() -> String {
    "reuse".to_string()
}

fn default_true() -> bool {
    true
}

static ID_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

/// 生成简短唯一的定时任务 ID（时间戳前缀 + 递增序号）。
fn gen_id() -> String {
    let ts = now_ms();
    let seq = next_seq();
    format!("sch_{ts:x}_{seq:04x}")
}

fn next_seq() -> u32 {
    ID_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// 本地时间与触发表达式计算（零新增 crate）
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct LocalParts {
    year: i32,
    month: u32, // 1..=12
    day: u32,   // 1..=31
    hour: u32,  // 0..=23
    min: u32,   // 0..=59
    sec: u32,   // 0..=59
    /// 周一=1 .. 周日=7
    weekday: u32,
}

fn unix_secs_to_local(secs: i64) -> Option<LocalParts> {
    let t = secs as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: `t` and `out` are valid aligned pointers for the duration of the call.
    let ptr = unsafe { libc::localtime_r(&t, &mut out) };
    if ptr.is_null() {
        return None;
    }
    let weekday = match out.tm_wday {
        0 => 7,
        d @ 1..=6 => d as u32,
        _ => 1,
    };
    Some(LocalParts {
        year: out.tm_year + 1900,
        month: (out.tm_mon + 1) as u32,
        day: out.tm_mday as u32,
        hour: out.tm_hour as u32,
        min: out.tm_min as u32,
        sec: out.tm_sec as u32,
        weekday,
    })
}

fn local_to_unix_secs(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    min: u32,
    sec: u32,
) -> Option<i64> {
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    tm.tm_year = year - 1900;
    tm.tm_mon = month as i32 - 1;
    tm.tm_mday = day as i32;
    tm.tm_hour = hour as i32;
    tm.tm_min = min as i32;
    tm.tm_sec = sec as i32;
    tm.tm_isdst = -1; // 让系统自动判断夏令时
                      // SAFETY: `tm` is a valid initialized `libc::tm` struct.
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 {
        return None;
    }
    Some(t as i64)
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0);
            if leap {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// 解析 `HH:MM`（24 小时制）。
fn parse_hhmm(s: &str) -> Result<(u32, u32), String> {
    let s = s.trim();
    let (h, m) = s
        .split_once(':')
        .ok_or_else(|| format!("时间格式应为 HH:MM，收到：{s}"))?;
    let hour: u32 = h.parse().map_err(|_| format!("小时无效：{h}"))?;
    let min: u32 = m.parse().map_err(|_| format!("分钟无效：{m}"))?;
    if hour > 23 || min > 59 {
        return Err(format!("时间超出范围（00:00–23:59）：{s}"));
    }
    Ok((hour, min))
}

/// 解析间隔表达，返回秒数（>= 60）。支持 `30`（默认分钟）、`30m`、`2h`、`1d`、`90s`。
pub fn parse_interval_secs(spec: &str) -> Result<u64, String> {
    let s = spec.trim().to_ascii_lowercase();
    if s.is_empty() {
        return Err("间隔不能为空".into());
    }
    let (num_str, mult) = if let Some(n) = s.strip_suffix('s') {
        (n, 1u64)
    } else if let Some(n) = s.strip_suffix('m') {
        (n, 60u64)
    } else if let Some(n) = s.strip_suffix('h') {
        (n, 3600u64)
    } else if let Some(n) = s.strip_suffix('d') {
        (n, 86400u64)
    } else {
        (s.as_str(), 60u64)
    };
    let n: u64 = num_str
        .trim()
        .parse()
        .map_err(|_| format!("间隔数值无效：{spec}"))?;
    let secs = n
        .checked_mul(mult)
        .ok_or_else(|| format!("间隔过大：{spec}"))?;
    if secs < MIN_INTERVAL_SECS {
        return Err(format!("间隔不能小于 {MIN_INTERVAL_SECS} 秒（1 分钟）"));
    }
    Ok(secs)
}

/// 解析一次性触发时间，返回 Unix 毫秒。
/// 支持：Unix 毫秒、`YYYY-MM-DD HH:MM[:SS]`、`YYYY-MM-DDTHH:MM[:SS]`、`HH:MM`（今天或明天）。
pub fn parse_once_ms(spec: &str, now: u64) -> Result<u64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("触发时间不能为空".into());
    }
    // 纯数字：视为 Unix 毫秒（10 位视为秒并转毫秒）
    if s.chars().all(|c| c.is_ascii_digit()) {
        let v: u64 = s.parse().map_err(|_| format!("时间戳无效：{s}"))?;
        let ms = if v < 10_000_000_000 {
            v.saturating_mul(1000)
        } else {
            v
        };
        return Ok(ms);
    }
    // 仅 HH:MM：取今天该时刻，若已过则取明天
    if s.len() <= 5 && s.contains(':') {
        let (h, m) = parse_hhmm(s)?;
        let cur = unix_secs_to_local((now / 1000) as i64)
            .ok_or_else(|| "无法获取本地时间".to_string())?;
        let today = local_to_unix_secs(cur.year, cur.month, cur.day, h, m, 0)
            .ok_or_else(|| "无法换算本地时间".to_string())?;
        let mut target_ms = (today as u64).saturating_mul(1000);
        if target_ms <= now {
            let tomorrow = local_to_unix_secs(cur.year, cur.month, cur.day + 1, h, m, 0)
                .ok_or_else(|| "无法换算次日时间".to_string())?;
            target_ms = (tomorrow as u64).saturating_mul(1000);
        }
        return Ok(target_ms);
    }
    // YYYY-MM-DD HH:MM[:SS] 或 YYYY-MM-DDTHH:MM[:SS]
    let normalized = s.replace('T', " ");
    let (date_part, time_part) = normalized
        .split_once(' ')
        .ok_or_else(|| format!("时间格式应为 YYYY-MM-DD HH:MM 或 HH:MM，收到：{s}"))?;
    let mut dp = date_part.split('-');
    let year: i32 = dp
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("年份无效：{date_part}"))?;
    let month: u32 = dp
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("月份无效：{date_part}"))?;
    let day: u32 = dp
        .next()
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| format!("日期无效：{date_part}"))?;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(format!("日期无效：{date_part}"));
    }
    let tp: Vec<&str> = time_part.trim().split(':').collect();
    if tp.len() != 2 && tp.len() != 3 {
        return Err(format!("时间部分无效：{time_part}"));
    }
    let hour: u32 = tp[0].parse().map_err(|_| format!("小时无效：{}", tp[0]))?;
    let min: u32 = tp[1].parse().map_err(|_| format!("分钟无效：{}", tp[1]))?;
    let sec: u32 = if tp.len() == 3 {
        tp[2].parse().map_err(|_| format!("秒数无效：{}", tp[2]))?
    } else {
        0
    };
    if hour > 23 || min > 59 || sec > 59 {
        return Err(format!("时间超出范围：{time_part}"));
    }
    let secs = local_to_unix_secs(year, month, day, hour, min, sec)
        .ok_or_else(|| format!("无法换算本地时间：{s}"))?;
    if secs < 0 {
        return Err(format!("时间早于 1970 年：{s}"));
    }
    Ok((secs as u64).saturating_mul(1000))
}

/// 解析 weekly spec：`<days> <HH:MM>`，如 `1,3,5 09:00`（1=周一..7=周日，0 视作 7）。
fn parse_weekly(spec: &str) -> Result<(Vec<u32>, u32, u32), String> {
    let mut parts = spec.split_whitespace();
    let days_part = parts
        .next()
        .ok_or_else(|| "每周规则缺少星期（例如：1,3,5 09:00）".to_string())?;
    let time_part = parts
        .next()
        .ok_or_else(|| "每周规则缺少时间（例如：1,3,5 09:00）".to_string())?;
    if parts.next().is_some() {
        return Err(format!("每周规则格式多余：{spec}"));
    }
    let (h, m) = parse_hhmm(time_part)?;
    let mut days = Vec::new();
    for tok in days_part.split(',') {
        let tok = tok.trim();
        if tok.is_empty() {
            continue;
        }
        let d: u32 = tok
            .parse()
            .map_err(|_| format!("星期值无效（应为 1-7）：{tok}"))?;
        let d = if d == 0 { 7 } else { d };
        if !(1..=7).contains(&d) {
            return Err(format!("星期值超出范围（1-7）：{tok}"));
        }
        if !days.contains(&d) {
            days.push(d);
        }
    }
    if days.is_empty() {
        return Err("至少选择一个星期（1-7）".into());
    }
    days.sort_unstable();
    Ok((days, h, m))
}

/// 5 段 cron 字段位图。
#[derive(Clone, Debug)]
struct CronExpr {
    mins: u64,   // bit 0..=59
    hours: u32,  // bit 0..=23
    doms: u32,   // bit 1..=31
    months: u16, // bit 1..=12
    dows: u8,    // bit 1..=7 (Mon=1..Sun=7)
    dom_wild: bool,
    dow_wild: bool,
}

fn parse_cron_field(
    field: &str,
    min_v: u32,
    max_v: u32,
    is_dow: bool,
) -> Result<(u64, bool), String> {
    let field = field.trim();
    if field.is_empty() {
        return Err("cron 字段不能为空".into());
    }
    let is_wild = field == "*";
    let mut mask = 0u64;
    for part in field.split(',') {
        let (range_part, step) = if let Some((r, st)) = part.split_once('/') {
            let s: u32 = st.parse().map_err(|_| format!("cron 步长无效：{part}"))?;
            if s == 0 {
                return Err(format!("cron 步长不能为 0：{part}"));
            }
            (r, s)
        } else {
            (part, 1u32)
        };
        let (start, end) = if range_part == "*" {
            (min_v, max_v)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let sa: u32 = a
                .parse()
                .map_err(|_| format!("cron 范围起点无效：{part}"))?;
            let sb: u32 = b
                .parse()
                .map_err(|_| format!("cron 范围终点无效：{part}"))?;
            (sa, sb)
        } else {
            let v: u32 = range_part
                .parse()
                .map_err(|_| format!("cron 数值无效：{part}"))?;
            if part.contains('/') {
                (v, max_v)
            } else {
                (v, v)
            }
        };
        let check_min = if is_dow { 0 } else { min_v };
        if start < check_min || end > max_v || start > end {
            return Err(format!("cron 值超出范围（{check_min}-{max_v}）：{part}"));
        }
        let mut v = start;
        while v <= end {
            let bit = if is_dow && v == 0 { 7 } else { v };
            mask |= 1u64 << bit;
            v = v.saturating_add(step);
        }
    }
    if mask == 0 {
        return Err(format!("cron 字段未匹配任何值：{field}"));
    }
    Ok((mask, is_wild))
}

fn parse_cron(spec: &str) -> Result<CronExpr, String> {
    let fields: Vec<&str> = spec.split_whitespace().collect();
    if fields.len() != 5 {
        return Err(format!(
            "cron 表达式需要 5 段（分 时 日 月 周），当前 {} 段",
            fields.len()
        ));
    }
    let (mins, _) = parse_cron_field(fields[0], 0, 59, false)?;
    let (hours, _) = parse_cron_field(fields[1], 0, 23, false)?;
    let (doms, dom_wild) = parse_cron_field(fields[2], 1, 31, false)?;
    let (months, _) = parse_cron_field(fields[3], 1, 12, false)?;
    let (dows, dow_wild) = parse_cron_field(fields[4], 1, 7, true)?;
    Ok(CronExpr {
        mins,
        hours: hours as u32,
        doms: doms as u32,
        months: months as u16,
        dows: dows as u8,
        dom_wild,
        dow_wild,
    })
}

impl CronExpr {
    fn day_matches(&self, day: u32, weekday: u32) -> bool {
        let dom_hit = (self.doms & (1u32 << day)) != 0;
        let dow_hit = (self.dows & (1u8 << weekday)) != 0;
        match (self.dom_wild, self.dow_wild) {
            (true, true) => true,
            (true, false) => dow_hit,
            (false, true) => dom_hit,
            // 标准 Vixie cron：日与周都非 `*` 时取并集
            (false, false) => dom_hit || dow_hit,
        }
    }

    fn next_after(&self, after_ms: u64) -> Option<u64> {
        // 从下一整分钟开始搜索
        let start_secs = ((after_ms / 1000) / 60 + 1) * 60;
        let cur = unix_secs_to_local(start_secs as i64)?;
        let max_year = cur.year + 8; // 覆盖闰年 2 月 29 日
        let mut year = cur.year;
        let mut month = cur.month;
        let mut day = cur.day;
        let mut hour = cur.hour;
        let mut min = cur.min;

        while year <= max_year {
            if (self.months & (1u16 << month)) == 0 {
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                day = 1;
                hour = 0;
                min = 0;
                continue;
            }
            let dim = days_in_month(year, month);
            if day > dim {
                month += 1;
                if month > 12 {
                    month = 1;
                    year += 1;
                }
                day = 1;
                hour = 0;
                min = 0;
                continue;
            }
            // 计算该日星期
            let day_secs = local_to_unix_secs(year, month, day, 12, 0, 0)?;
            let wd = unix_secs_to_local(day_secs)?.weekday;
            if !self.day_matches(day, wd) {
                day += 1;
                hour = 0;
                min = 0;
                continue;
            }
            let mut found_hour = None;
            for h in hour..24 {
                if (self.hours & (1u32 << h)) != 0 {
                    let start_m = if h == hour { min } else { 0 };
                    for m in start_m..60 {
                        if (self.mins & (1u64 << m)) != 0 {
                            found_hour = Some((h, m));
                            break;
                        }
                    }
                    if found_hour.is_some() {
                        break;
                    }
                }
            }
            if let Some((h, m)) = found_hour {
                if let Some(secs) = local_to_unix_secs(year, month, day, h, m, 0) {
                    let ms = (secs as u64).saturating_mul(1000);
                    if ms > after_ms {
                        return Some(ms);
                    }
                }
                // 极端夏令时跳变场景：往前推 1 分钟继续
                min += 1;
                if min >= 60 {
                    min = 0;
                    hour += 1;
                    if hour >= 24 {
                        hour = 0;
                        day += 1;
                    }
                }
            } else {
                day += 1;
                hour = 0;
                min = 0;
            }
        }
        None
    }
}

/// 校验并规范化 `(kind, spec)`，返回规范化后的 `spec`。
pub fn normalize_trigger(kind: &str, spec: &str, now: u64) -> Result<String, String> {
    let spec = spec.trim();
    match kind {
        "once" => {
            let ms = parse_once_ms(spec, now)?;
            Ok(ms.to_string())
        }
        "interval" => {
            let secs = parse_interval_secs(spec)?;
            if secs % 3600 == 0 {
                Ok(format!("{}h", secs / 3600))
            } else if secs % 60 == 0 {
                Ok(format!("{}m", secs / 60))
            } else {
                Ok(format!("{secs}s"))
            }
        }
        "daily" => {
            let (h, m) = parse_hhmm(spec)?;
            Ok(format!("{h:02}:{m:02}"))
        }
        "weekly" => {
            let (days, h, m) = parse_weekly(spec)?;
            let ds = days
                .iter()
                .map(|d| d.to_string())
                .collect::<Vec<_>>()
                .join(",");
            Ok(format!("{ds} {h:02}:{m:02}"))
        }
        "cron" => {
            let _ = parse_cron(spec)?;
            Ok(spec.split_whitespace().collect::<Vec<_>>().join(" "))
        }
        other => Err(format!(
            "不支持的定时类型：{other}（支持 once / interval / daily / weekly / cron）"
        )),
    }
}

/// 计算 `after_ms` 之后的下一次触发时间（Unix 毫秒）。
pub fn compute_next_run(kind: &str, spec: &str, after_ms: u64) -> Result<Option<u64>, String> {
    match kind {
        "once" => {
            let ms = parse_once_ms(spec, after_ms)?;
            if ms > after_ms {
                Ok(Some(ms))
            } else {
                Ok(None)
            }
        }
        "interval" => {
            let secs = parse_interval_secs(spec)?;
            Ok(Some(after_ms.saturating_add(secs.saturating_mul(1000))))
        }
        "daily" => {
            let (h, m) = parse_hhmm(spec)?;
            let cur = unix_secs_to_local((after_ms / 1000) as i64)
                .ok_or_else(|| "无法获取本地时间".to_string())?;
            for delta in 0..=2u32 {
                if let Some(secs) =
                    local_to_unix_secs(cur.year, cur.month, cur.day + delta, h, m, 0)
                {
                    let ms = (secs as u64).saturating_mul(1000);
                    if ms > after_ms {
                        return Ok(Some(ms));
                    }
                }
            }
            Ok(None)
        }
        "weekly" => {
            let (days, h, m) = parse_weekly(spec)?;
            let cur = unix_secs_to_local((after_ms / 1000) as i64)
                .ok_or_else(|| "无法获取本地时间".to_string())?;
            for delta in 0..=14u32 {
                if let Some(secs) =
                    local_to_unix_secs(cur.year, cur.month, cur.day + delta, h, m, 0)
                {
                    let ms = (secs as u64).saturating_mul(1000);
                    if ms <= after_ms {
                        continue;
                    }
                    if let Some(p) = unix_secs_to_local(secs) {
                        if days.contains(&p.weekday) {
                            return Ok(Some(ms));
                        }
                    }
                }
            }
            Ok(None)
        }
        "cron" => {
            let expr = parse_cron(spec)?;
            Ok(expr.next_after(after_ms))
        }
        other => Err(format!("不支持的定时类型：{other}")),
    }
}

/// 格式化 Unix 毫秒为本地 `YYYY-MM-DD HH:MM`。
pub fn format_local_ms(ms: u64) -> String {
    if let Some(p) = unix_secs_to_local((ms / 1000) as i64) {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            p.year, p.month, p.day, p.hour, p.min
        )
    } else {
        ms.to_string()
    }
}

// ---------------------------------------------------------------------------
// CRUD 与视图构造
// ---------------------------------------------------------------------------

async fn to_view(st: &AppState, row: ScheduleRow) -> ScheduleView {
    let running = st
        .schedule_running
        .lock()
        .map(|g| g.contains(&row.id))
        .unwrap_or(false);
    let session_title = if let Some(sid) = row.session_id.as_deref() {
        let store = st.chat.read().await;
        store.get(sid).map(|s| s.title.clone())
    } else {
        None
    };
    ScheduleView {
        id: row.id,
        name: row.name,
        prompt: row.prompt,
        kind: row.kind,
        spec: row.spec,
        session_mode: row.session_mode,
        session_id: row.session_id,
        session_title,
        condition_cmd: row.condition_cmd,
        auto_delete: row.auto_delete,
        enabled: row.enabled,
        running,
        created_at: row.created_at,
        updated_at: row.updated_at,
        next_run_ms: row.next_run_ms,
        last_run_ms: row.last_run_ms,
        last_status: row.last_status,
        last_error: row.last_error,
        run_count: row.run_count,
    }
}

struct ValidatedSchedule {
    name: String,
    prompt: String,
    spec: String,
    session_id: Option<String>,
    condition_cmd: Option<String>,
    auto_delete: bool,
    next_run_ms: Option<u64>,
}

async fn validate_input(
    st: &AppState,
    input: &ScheduleInput,
    now: u64,
) -> Result<ValidatedSchedule, String> {
    let name = input.name.trim().to_string();
    if name.is_empty() {
        return Err("任务名称不能为空".into());
    }
    let prompt = input.prompt.trim().to_string();
    if prompt.is_empty() {
        return Err("执行内容（prompt）不能为空".into());
    }
    let kind = input.kind.trim().to_ascii_lowercase();
    let spec = normalize_trigger(&kind, &input.spec, now)?;

    let mode = input.session_mode.trim().to_ascii_lowercase();
    let session_id = match mode.as_str() {
        "reuse" => {
            let sid = input
                .session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .ok_or_else(|| "唤醒已有会话模式必须指定 session_id".to_string())?;
            let exists = st.chat.read().await.get(&sid).is_some();
            if !exists {
                return Err(format!("指定的会话不存在：{sid}"));
            }
            Some(sid)
        }
        "new" => None,
        other => {
            return Err(format!("不支持的会话模式：{other}（支持 reuse / new）"));
        }
    };

    let condition_cmd = input
        .condition_cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // 一次性任务默认执行后自动删除；周期任务按 auto_delete 决定是否在首次唤醒后自动删除。
    let auto_delete = kind == "once" || input.auto_delete;

    let next_run_ms = if input.enabled {
        let next = compute_next_run(&kind, &spec, now)?;
        if kind == "once" && next.is_none() {
            return Err("一次性任务的触发时间必须晚于当前时间".into());
        }
        next
    } else {
        None
    };

    Ok(ValidatedSchedule {
        name,
        prompt,
        spec,
        session_id,
        condition_cmd,
        auto_delete,
        next_run_ms,
    })
}

pub async fn list_views(st: &AppState) -> Result<Vec<ScheduleView>, String> {
    let Some(db) = st.db() else {
        return Ok(Vec::new());
    };
    let rows = db.schedules().map_err(|e| e.to_string())?;
    let mut out = Vec::with_capacity(rows.len());
    for r in rows {
        out.push(to_view(st, r).await);
    }
    Ok(out)
}

pub async fn create(st: &AppState, input: ScheduleInput) -> Result<ScheduleView, String> {
    let db = st.db().ok_or_else(|| "数据库未就绪".to_string())?;
    let now = now_ms();
    let kind = input.kind.trim().to_ascii_lowercase();
    let v = validate_input(st, &input, now).await?;
    let session_mode = input.session_mode.trim().to_ascii_lowercase();

    let row = ScheduleRow {
        id: gen_id(),
        name: v.name,
        prompt: v.prompt,
        kind,
        spec: v.spec,
        session_mode,
        session_id: v.session_id,
        condition_cmd: v.condition_cmd,
        auto_delete: v.auto_delete,
        enabled: input.enabled,
        created_at: now,
        updated_at: now,
        next_run_ms: v.next_run_ms,
        last_run_ms: None,
        last_status: None,
        last_error: None,
        run_count: 0,
    };
    db.put_schedule(&row).map_err(|e| e.to_string())?;
    st.notify_schedules();
    Ok(to_view(st, row).await)
}

pub async fn update(st: &AppState, id: &str, input: ScheduleInput) -> Result<ScheduleView, String> {
    let db = st.db().ok_or_else(|| "数据库未就绪".to_string())?;
    let mut existing = db
        .get_schedule(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("定时任务不存在：{id}"))?;
    let now = now_ms();
    let kind = input.kind.trim().to_ascii_lowercase();
    let v = validate_input(st, &input, now).await?;
    let session_mode = input.session_mode.trim().to_ascii_lowercase();

    existing.name = v.name;
    existing.prompt = v.prompt;
    existing.kind = kind;
    existing.spec = v.spec;
    existing.session_mode = session_mode;
    existing.session_id = v.session_id;
    existing.condition_cmd = v.condition_cmd;
    existing.auto_delete = v.auto_delete;
    existing.enabled = input.enabled;
    existing.updated_at = now;
    existing.next_run_ms = v.next_run_ms;

    db.put_schedule(&existing).map_err(|e| e.to_string())?;
    st.notify_schedules();
    Ok(to_view(st, existing).await)
}

pub async fn toggle(
    st: &AppState,
    id: &str,
    enabled: Option<bool>,
) -> Result<ScheduleView, String> {
    let db = st.db().ok_or_else(|| "数据库未就绪".to_string())?;
    let mut row = db
        .get_schedule(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("定时任务不存在：{id}"))?;
    let now = now_ms();
    let target = enabled.unwrap_or(!row.enabled);
    row.enabled = target;
    row.updated_at = now;
    if target {
        if row.session_mode == "reuse" {
            let ok = row
                .session_id
                .as_deref()
                .is_some_and(|sid| st.chat.try_read().map_or(true, |g| g.get(sid).is_some()));
            if !ok {
                return Err("绑定的目标会话已删除，请重新绑定或改为新建会话".into());
            }
        }
        let next = compute_next_run(&row.kind, &row.spec, now)?;
        if row.kind == "once" && next.is_none() {
            return Err("该一次性任务的触发时间已过，请先修改触发时间".into());
        }
        row.next_run_ms = next;
    } else {
        row.next_run_ms = None;
    }
    db.put_schedule(&row).map_err(|e| e.to_string())?;
    st.notify_schedules();
    Ok(to_view(st, row).await)
}

pub async fn delete(st: &AppState, id: &str) -> Result<bool, String> {
    let db = st.db().ok_or_else(|| "数据库未就绪".to_string())?;
    let removed = db.delete_schedule(id).map_err(|e| e.to_string())?;
    if removed {
        st.notify_schedules();
    }
    Ok(removed)
}

/// 立即触发一次定时任务（不改变其原本的定时排期）。
pub async fn trigger_now(core: Core, id: &str) -> Result<ScheduleView, String> {
    let st = &core.state;
    let db = st.db().ok_or_else(|| "数据库未就绪".to_string())?;
    let row = db
        .get_schedule(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("定时任务不存在：{id}"))?;
    {
        let g = st
            .schedule_running
            .lock()
            .map_err(|_| "状态锁异常".to_string())?;
        if g.contains(id) {
            return Err("该定时任务正在执行中".into());
        }
    }
    let id_owned = id.to_string();
    let core_bg = core.clone();
    tokio::spawn(async move {
        // 手动「立即执行」不触发自动删除，避免提前测试把任务删掉。
        execute_schedule(core_bg, id_owned, false).await;
    });
    Ok(to_view(st, row).await)
}

// ---------------------------------------------------------------------------
// 后台调度循环与会话唤醒执行
// ---------------------------------------------------------------------------

struct RunningGuard {
    state: Arc<AppState>,
    id: String,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if let Ok(mut g) = self.state.schedule_running.lock() {
            g.remove(&self.id);
        }
    }
}

/// 后台定时任务调度主循环。在 `Core::serve_on` 启动。
pub async fn run_loop(core: Core) {
    let st = core.state.clone();
    loop {
        let sleep_dur = tick_once(&core).await;
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = st.schedule_notify.notified() => {}
        }
    }
}

/// 扫描到期任务并派发执行，返回下一次需要醒来的等待时长。
async fn tick_once(core: &Core) -> Duration {
    let st = &core.state;
    let Some(db) = st.db() else {
        return Duration::from_secs(MAX_SLEEP_SECS);
    };
    let Ok(rows) = db.schedules() else {
        return Duration::from_secs(MAX_SLEEP_SECS);
    };
    let now = now_ms();
    let mut earliest_future: Option<u64> = None;

    for mut row in rows {
        if !row.enabled {
            continue;
        }
        // 补算缺失的 next_run_ms
        let due = match row.next_run_ms {
            Some(t) => t,
            None => match compute_next_run(&row.kind, &row.spec, now) {
                Ok(Some(t)) => {
                    row.next_run_ms = Some(t);
                    let _ = db.put_schedule(&row);
                    t
                }
                _ => {
                    row.enabled = false;
                    row.next_run_ms = None;
                    let _ = db.put_schedule(&row);
                    continue;
                }
            },
        };

        if due > now {
            earliest_future = Some(match earliest_future {
                Some(prev) => prev.min(due),
                None => due,
            });
            continue;
        }

        // 到期处理
        if row.kind == "once" && now.saturating_sub(due) > MISFIRE_GRACE_MS {
            row.enabled = false;
            row.next_run_ms = None;
            row.last_status = Some("missed".to_string());
            row.last_error = Some("已错过触发时间（超过 15 分钟）".to_string());
            row.updated_at = now;
            let _ = db.put_schedule(&row);
            st.log(
                "warn",
                format!("定时任务 [{}] 已错过触发时间，自动停用", row.name),
            );
            continue;
        }

        // 先推进排期并落库，防止重复触发
        if row.kind == "once" {
            row.enabled = false;
            row.next_run_ms = None;
        } else {
            match compute_next_run(&row.kind, &row.spec, now) {
                Ok(Some(next)) => {
                    row.next_run_ms = Some(next);
                    earliest_future = Some(match earliest_future {
                        Some(prev) => prev.min(next),
                        None => next,
                    });
                }
                _ => {
                    row.enabled = false;
                    row.next_run_ms = None;
                }
            }
        }
        row.updated_at = now;
        let _ = db.put_schedule(&row);

        let core_bg = core.clone();
        tokio::spawn(async move {
            execute_schedule(core_bg, row.id, true).await;
        });
    }

    match earliest_future {
        Some(t) => {
            let wait_ms = t.saturating_sub(now_ms()).max(200);
            Duration::from_millis(wait_ms.min(MAX_SLEEP_SECS * 1000))
        }
        None => Duration::from_secs(MAX_SLEEP_SECS),
    }
}

fn update_status(
    st: &AppState,
    id: &str,
    status: &str,
    err: Option<String>,
    touch_last_run: bool,
    bump_count: bool,
    disable: bool,
) {
    let Some(db) = st.db() else {
        return;
    };
    let Ok(Some(mut row)) = db.get_schedule(id) else {
        return;
    };
    let now = now_ms();
    if touch_last_run {
        row.last_run_ms = Some(now);
    }
    if bump_count {
        row.run_count = row.run_count.saturating_add(1);
    }
    row.last_status = Some(status.to_string());
    row.last_error = err;
    row.updated_at = now;
    if disable {
        row.enabled = false;
        row.next_run_ms = None;
    }
    let _ = db.put_schedule(&row);
}

fn truncate_condition_output(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= CONDITION_OUTPUT_MAX_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(CONDITION_OUTPUT_MAX_CHARS).collect();
    out.push_str("\n…(输出已截断)");
    out
}

/// 正常到期触发结束后，按规则自动删除任务：
/// - 一次性任务（`once`）：成功（`ok`/`queued`）或未触发（`skipped`）自动删除；出错（`error`）保留以便排查与重试。
/// - 周期任务配置了 `auto_delete`（`--once`）：仅在真正唤醒 AI（`ok`/`queued`）后自动删除；`skipped` 时继续下一轮轮询。
fn maybe_auto_delete(st: &AppState, id: &str, scheduled: bool, outcome: &str) {
    if !scheduled {
        return;
    }
    let Some(db) = st.db() else {
        return;
    };
    let Ok(Some(row)) = db.get_schedule(id) else {
        return;
    };
    let should_delete = if row.kind == "once" {
        matches!(outcome, "ok" | "queued" | "skipped")
    } else {
        row.auto_delete && matches!(outcome, "ok" | "queued")
    };
    if should_delete && db.delete_schedule(id).unwrap_or(false) {
        st.notify_schedules();
        st.log(
            "info",
            format!("定时任务 [{}] 已完成（{outcome}），自动删除", row.name),
        );
    }
}

/// 执行单次定时任务：若配置了事件条件脚本，先运行脚本（仅退出码 0 才唤醒 AI），
/// 再唤醒已有会话或新建会话并运行一轮 agent。
/// `scheduled` 为 true 表示由调度循环正常到期触发（满足条件时执行自动删除）；
/// false 表示用户手动点击「立即执行」，不自动删除。
async fn execute_schedule(core: Core, id: String, scheduled: bool) {
    let st = core.state.clone();
    // 按任务 ID 防重入
    {
        let Ok(mut g) = st.schedule_running.lock() else {
            return;
        };
        if !g.insert(id.clone()) {
            st.log(
                "info",
                format!("定时任务 {id} 上一次尚未结束，跳过本次触发"),
            );
            return;
        }
    }
    let _guard = RunningGuard {
        state: st.clone(),
        id: id.clone(),
    };

    let Some(db) = st.db() else {
        return;
    };
    let Ok(Some(row)) = db.get_schedule(&id) else {
        return;
    };

    if st.sandbox_maintenance() {
        update_status(
            &st,
            &id,
            "error",
            Some("沙箱正在维护，跳过本次执行".into()),
            true,
            false,
            false,
        );
        return;
    }

    // 事件唤醒：若配置了条件脚本，先在沙箱/宿主中执行；退出码非 0 则静默跳过，不消耗 LLM token。
    let mut event_output: Option<String> = None;
    let is_event = row
        .condition_cmd
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if let Some(cmd) = row
        .condition_cmd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let (sess_arg, workdir) = if row.session_mode == "reuse" {
            let sid = row.session_id.as_deref().filter(|s| !s.is_empty());
            let wd = if let Some(s) = sid {
                st.chat
                    .read()
                    .await
                    .get(s)
                    .and_then(|sess| sess.workdir.clone())
                    .map(std::path::PathBuf::from)
            } else {
                None
            };
            (sid, wd)
        } else {
            (None, None)
        };

        match core
            .run_linux_in(
                cmd,
                Duration::from_secs(CONDITION_TIMEOUT_SECS),
                sess_arg,
                workdir.as_deref(),
            )
            .await
        {
            Ok(res) if res.timed_out => {
                update_status(
                    &st,
                    &id,
                    "error",
                    Some(format!("条件脚本执行超时（{CONDITION_TIMEOUT_SECS}s）")),
                    true,
                    false,
                    false,
                );
                return;
            }
            Ok(res) if res.code != 0 => {
                update_status(&st, &id, "skipped", None, true, false, false);
                maybe_auto_delete(&st, &id, scheduled, "skipped");
                return;
            }
            Ok(res) => {
                let out = truncate_condition_output(&res.stdout);
                if !out.is_empty() {
                    event_output = Some(out);
                }
            }
            Err(e) => {
                update_status(
                    &st,
                    &id,
                    "error",
                    Some(format!("条件脚本执行失败：{e}")),
                    true,
                    false,
                    false,
                );
                return;
            }
        }
    }

    let Some(provider) = st.llm() else {
        update_status(
            &st,
            &id,
            "error",
            Some("未配置模型，无法执行定时任务".into()),
            true,
            false,
            false,
        );
        return;
    };

    let wake_text = if is_event {
        match event_output {
            Some(out) => format!(
                "[事件唤醒 · {}]\n{}\n\n[触发脚本输出]\n{}",
                row.name, row.prompt, out
            ),
            None => format!("[事件唤醒 · {}]\n{}", row.name, row.prompt),
        }
    } else {
        format!("[定时唤醒 · {}]\n{}", row.name, row.prompt)
    };

    if row.session_mode == "reuse" {
        let Some(sid) = row.session_id.clone().filter(|s| !s.is_empty()) else {
            update_status(
                &st,
                &id,
                "error",
                Some("未绑定目标会话".into()),
                true,
                false,
                true,
            );
            return;
        };

        let exists = st.chat.read().await.get(&sid).is_some();
        if !exists {
            update_status(
                &st,
                &id,
                "error",
                Some("目标会话已删除".into()),
                true,
                false,
                true,
            );
            st.log(
                "warn",
                format!("定时任务 [{}] 目标会话 {sid} 已删除，已自动停用", row.name),
            );
            return;
        }

        if let Err(e) = st.ensure_loaded(&sid).await {
            update_status(
                &st,
                &id,
                "error",
                Some(format!("恢复目标会话失败：{e}")),
                true,
                false,
                false,
            );
            return;
        }

        if let Some(turn) = st.begin_turn(&sid) {
            update_status(&st, &id, "running", None, true, true, false);
            st.log("info", format!("定时任务 [{}] 唤醒会话 {sid}", row.name));
            match agent::run_turn(&core, &provider, &wake_text, vec![], &sid, turn).await {
                Ok(()) => {
                    update_status(&st, &id, "ok", None, false, false, false);
                    maybe_auto_delete(&st, &id, scheduled, "ok");
                }
                Err(e) => {
                    update_status(&st, &id, "error", Some(e.to_string()), false, false, false)
                }
            }
        } else {
            // 会话正忙：排入该会话的消息队列，当前回合结束后自动接力执行
            let qid = format!("schq_{:x}_{:04x}", now_ms(), next_seq());
            let qm = QueuedMsg {
                id: qid,
                text: wake_text,
                attachments: vec![],
            };
            match st.enqueue(&sid, qm) {
                Ok(()) => {
                    {
                        let mut store = st.chat.write().await;
                        if let Some(sess) = store.get_mut(&sid) {
                            sess.sort_at = crate::agent::now_ms();
                        }
                    }
                    st.mark_sessions_dirty();
                    agent::continue_with_queued(&core, &provider, &sid);
                    update_status(&st, &id, "queued", None, true, true, false);
                    st.log(
                        "info",
                        format!(
                            "定时任务 [{}] 目标会话 {sid} 正忙，已排入会话队列",
                            row.name
                        ),
                    );
                    maybe_auto_delete(&st, &id, scheduled, "queued");
                }
                Err(_) => {
                    update_status(
                        &st,
                        &id,
                        "error",
                        Some("目标会话排队已满".into()),
                        true,
                        false,
                        false,
                    );
                }
            }
        }
    } else {
        // 新建独立会话
        let sid = {
            let mut store = st.chat.write().await;
            let id_new = store.create();
            if let Some(sess) = store.get_mut(&id_new) {
                sess.title = format!("[定时] {}", row.name);
            }
            id_new
        };
        st.mark_sessions_dirty();

        let Some(turn) = st.begin_turn(&sid) else {
            update_status(
                &st,
                &id,
                "error",
                Some("新建会话启动失败".into()),
                true,
                false,
                false,
            );
            return;
        };
        update_status(&st, &id, "running", None, true, true, false);
        st.log("info", format!("定时任务 [{}] 新建会话 {sid}", row.name));
        match agent::run_turn(&core, &provider, &wake_text, vec![], &sid, turn).await {
            Ok(()) => {
                update_status(&st, &id, "ok", None, false, false, false);
                maybe_auto_delete(&st, &id, scheduled, "ok");
            }
            Err(e) => update_status(&st, &id, "error", Some(e.to_string()), false, false, false),
        }
    }
}

// ---------------------------------------------------------------------------
// Agent CLI：`agent schedule <list|add|toggle|delete|run>`
// ---------------------------------------------------------------------------

const CLI_USAGE: &str = "\
用法：
  agent schedule list
  agent schedule add --name <名称> --prompt <内容> <触发条件> [--check <脚本>] [--once] [--session <id> | --new-session]
    触发条件（五选一）：
      --in <时长>                 如 30m / 2h（一次性，执行完自动删除）
      --at <时间>                 如 \"2026-12-15 09:00\" 或 \"09:30\"（一次性，执行完自动删除）
      --every <间隔>              如 30m / 2h（固定间隔，最小 1m）
      --daily <HH:MM>             每天固定时刻，如 09:00
      --weekly <星期> <HH:MM>     每周固定时刻，如 \"1,3,5\" 09:00（1=周一..7=周日）
      --cron <5段表达式>          如 \"0 9 * * 1-5\"
    事件唤醒与自动删除（可选）：
      --check <脚本>              到点先执行 Shell 脚本，仅退出码为 0 时才唤醒 AI 并附带 stdout（非 0 静默跳过）
      --once                      周期任务首次成功唤醒 AI 后自动删除（未触发时不删，适合等待一次性事件）
    会话绑定（默认唤醒当前会话 $AGENT_SESSION_ID）：
      --session <id>              唤醒指定会话
      --new-session               每次触发新建会话
    示例：
      agent schedule add --name \"10分钟后复查\" --in 10m --prompt \"检查部署结果\"
      agent schedule add --name \"等构建完成\" --every 2m --check \"test -f /tmp/build.done\" --once --prompt \"继续发布流程\"
  agent schedule toggle <id> [on|off]
  agent schedule delete <id>
  agent schedule run <id>";

pub async fn cli_run(
    core: Core,
    argv: Vec<String>,
    current_session: Option<String>,
) -> Result<String, String> {
    let st = &core.state;
    let sub = argv.first().map(String::as_str).unwrap_or("list");
    match sub {
        "help" | "-h" | "--help" => Ok(CLI_USAGE.to_string()),
        "list" | "ls" => {
            let items = list_views(st).await?;
            if items.is_empty() {
                return Ok("当前没有定时任务。".into());
            }
            let mut lines = Vec::with_capacity(items.len());
            for it in items {
                let state = if it.running {
                    "运行中"
                } else if it.enabled {
                    "启用"
                } else {
                    "停用"
                };
                let next = it
                    .next_run_ms
                    .map(format_local_ms)
                    .unwrap_or_else(|| "-".into());
                let target = if it.session_mode == "reuse" {
                    format!(
                        "唤醒会话({})",
                        it.session_title
                            .as_deref()
                            .or(it.session_id.as_deref())
                            .unwrap_or("?")
                    )
                } else {
                    "新建会话".into()
                };
                let event_tag = if it.condition_cmd.is_some() {
                    "[事件]"
                } else {
                    ""
                };
                let auto_del_tag = if it.auto_delete && it.kind != "once" {
                    "[唤醒即删]"
                } else {
                    ""
                };
                let last = match (it.last_status.as_deref(), it.last_error.as_deref()) {
                    (Some(s), Some(e)) => format!(" | 上次:{s}({e})"),
                    (Some(s), None) => format!(" | 上次:{s}"),
                    _ => String::new(),
                };
                lines.push(format!(
                    "{} [{}]{}{} {} | {}:{} | {} | 下次:{} | 次数:{}{}",
                    it.id,
                    state,
                    event_tag,
                    auto_del_tag,
                    it.name,
                    it.kind,
                    it.spec,
                    target,
                    next,
                    it.run_count,
                    last
                ));
            }
            Ok(lines.join("\n"))
        }
        "add" => {
            let mut name = String::new();
            let mut prompt = String::new();
            let mut kind = String::new();
            let mut spec = String::new();
            let mut condition_cmd: Option<String> = None;
            let mut auto_delete = false;
            let mut new_session = false;
            let mut session_id = current_session.filter(|s| !s.trim().is_empty());

            let mut i = 1usize;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--name" | "-n" => {
                        i += 1;
                        name = argv.get(i).cloned().ok_or("--name 缺少参数")?;
                    }
                    "--prompt" | "-p" => {
                        i += 1;
                        prompt = argv.get(i).cloned().ok_or("--prompt 缺少参数")?;
                    }
                    "--check" | "--if" | "--condition" => {
                        i += 1;
                        let script = argv.get(i).cloned().ok_or("--check 缺少条件脚本")?;
                        condition_cmd = Some(script);
                    }
                    "--once" | "--auto-delete" => {
                        auto_delete = true;
                    }
                    "--in" => {
                        i += 1;
                        let dur = argv.get(i).ok_or("--in 缺少时长，如 30m")?;
                        let secs = parse_interval_secs(dur)?;
                        kind = "once".into();
                        spec = now_ms()
                            .saturating_add(secs.saturating_mul(1000))
                            .to_string();
                    }
                    "--at" => {
                        i += 1;
                        let at = argv.get(i).ok_or("--at 缺少时间")?;
                        kind = "once".into();
                        spec = at.clone();
                    }
                    "--every" => {
                        i += 1;
                        let ev = argv.get(i).ok_or("--every 缺少间隔")?;
                        kind = "interval".into();
                        spec = ev.clone();
                    }
                    "--daily" => {
                        i += 1;
                        let t = argv.get(i).ok_or("--daily 缺少时间 HH:MM")?;
                        kind = "daily".into();
                        spec = t.clone();
                    }
                    "--weekly" => {
                        i += 1;
                        let d = argv.get(i).ok_or("--weekly 缺少星期")?;
                        // 允许 `--weekly "1,3,5 09:00"` 或 `--weekly 1,3,5 09:00`
                        if d.contains(' ') {
                            kind = "weekly".into();
                            spec = d.clone();
                        } else {
                            i += 1;
                            let t = argv.get(i).ok_or("--weekly 缺少时间 HH:MM")?;
                            kind = "weekly".into();
                            spec = format!("{d} {t}");
                        }
                    }
                    "--cron" => {
                        i += 1;
                        let c = argv.get(i).ok_or("--cron 缺少 5 段表达式")?;
                        kind = "cron".into();
                        spec = c.clone();
                    }
                    "--session" | "-s" => {
                        i += 1;
                        let sid = argv.get(i).ok_or("--session 缺少会话 ID")?;
                        session_id = Some(sid.clone());
                        new_session = false;
                    }
                    "--new-session" => {
                        new_session = true;
                        session_id = None;
                    }
                    other => {
                        return Err(format!("未知参数：{other}\n{CLI_USAGE}"));
                    }
                }
                i += 1;
            }

            if kind.is_empty() {
                return Err(format!("请指定触发条件（--in / --at / --every / --daily / --weekly / --cron）\n{CLI_USAGE}"));
            }
            if name.trim().is_empty() {
                // 若未填名称，取 prompt 前 18 个字符
                name = prompt.trim().chars().take(18).collect();
            }
            let session_mode = if new_session || session_id.is_none() {
                "new".to_string()
            } else {
                "reuse".to_string()
            };

            let view = create(
                st,
                ScheduleInput {
                    name,
                    prompt,
                    kind,
                    spec,
                    session_mode,
                    session_id,
                    condition_cmd,
                    auto_delete,
                    enabled: true,
                },
            )
            .await?;

            let next = view
                .next_run_ms
                .map(format_local_ms)
                .unwrap_or_else(|| "-".into());
            let mode_str = if view.session_mode == "reuse" {
                format!("唤醒会话 {}", view.session_id.as_deref().unwrap_or(""))
            } else {
                "每次新建会话".into()
            };
            let cond_str = if view.condition_cmd.is_some() {
                "，事件唤醒条件已配置"
            } else {
                ""
            };
            let del_str = if view.kind == "once" {
                "，执行完自动删除"
            } else if view.auto_delete {
                "，首次唤醒后自动删除"
            } else {
                ""
            };
            Ok(format!(
                "已创建定时任务 {} [{}]（{}:{}，{}{}{}，下次执行：{}）",
                view.id, view.name, view.kind, view.spec, mode_str, cond_str, del_str, next
            ))
        }
        "toggle" => {
            let id = argv
                .get(1)
                .ok_or("用法：agent schedule toggle <id> [on|off]")?;
            let state = match argv.get(2).map(String::as_str) {
                Some("on" | "enable" | "1" | "true") => Some(true),
                Some("off" | "disable" | "0" | "false") => Some(false),
                None => None,
                Some(other) => return Err(format!("无效状态：{other}（请用 on 或 off）")),
            };
            let view = toggle(st, id, state).await?;
            let status = if view.enabled {
                "已启用"
            } else {
                "已停用"
            };
            Ok(format!("{status}定时任务 {} [{}]", view.id, view.name))
        }
        "delete" | "rm" => {
            let id = argv.get(1).ok_or("用法：agent schedule delete <id>")?;
            if delete(st, id).await? {
                Ok(format!("已删除定时任务 {id}"))
            } else {
                Err(format!("定时任务不存在：{id}"))
            }
        }
        "run" => {
            let id = argv.get(1).ok_or("用法：agent schedule run <id>")?;
            let view = trigger_now(core, id).await?;
            Ok(format!("已触发定时任务 {} [{}]", view.id, view.name))
        }
        other => Err(format!("未知子命令：{other}\n{CLI_USAGE}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_parsing_and_normalization() {
        assert_eq!(parse_interval_secs("30").unwrap(), 1800);
        assert_eq!(parse_interval_secs("30m").unwrap(), 1800);
        assert_eq!(parse_interval_secs("2h").unwrap(), 7200);
        assert_eq!(parse_interval_secs("90s").unwrap(), 90);
        assert!(parse_interval_secs("30s").is_err());
        assert_eq!(normalize_trigger("interval", "120m", 0).unwrap(), "2h");
        assert_eq!(normalize_trigger("interval", "45", 0).unwrap(), "45m");
    }

    #[test]
    fn daily_and_weekly_compute_next_run_in_future() {
        let now = now_ms();
        let d_next = compute_next_run("daily", "09:30", now).unwrap().unwrap();
        assert!(d_next > now);
        assert!(d_next - now <= 25 * 3600 * 1000);

        let w_spec = normalize_trigger("weekly", "0,1,3,1 08:15", now).unwrap();
        assert_eq!(w_spec, "1,3,7 08:15");
        let w_next = compute_next_run("weekly", &w_spec, now).unwrap().unwrap();
        assert!(w_next > now);
        let p = unix_secs_to_local((w_next / 1000) as i64).unwrap();
        assert!(matches!(p.weekday, 1 | 3 | 7));
        assert_eq!((p.hour, p.min), (8, 15));
    }

    #[test]
    fn cron_five_field_expression_finds_next_slot() {
        let now = now_ms();
        let next = compute_next_run("cron", "*/15 * * * *", now)
            .unwrap()
            .unwrap();
        assert!(next > now);
        assert!(next - now <= 16 * 60 * 1000);
        let p = unix_secs_to_local((next / 1000) as i64).unwrap();
        assert_eq!(p.min % 15, 0);

        // 仅工作日 09:00
        let wd_next = compute_next_run("cron", "0 9 * * 1-5", now)
            .unwrap()
            .unwrap();
        assert!(wd_next > now);
        let p2 = unix_secs_to_local((wd_next / 1000) as i64).unwrap();
        assert!((1..=5).contains(&p2.weekday));
        assert_eq!((p2.hour, p2.min), (9, 0));

        assert!(parse_cron("0 9 * *").is_err());
        assert!(parse_cron("60 9 * * *").is_err());
    }

    #[test]
    fn once_past_time_returns_none() {
        let now = now_ms();
        let past = now - 60_000;
        assert_eq!(
            compute_next_run("once", &past.to_string(), now).unwrap(),
            None
        );
        let future = now + 60_000;
        assert_eq!(
            compute_next_run("once", &future.to_string(), now).unwrap(),
            Some(future)
        );
    }

    #[tokio::test]
    async fn event_condition_skips_on_nonzero_and_proceeds_on_zero() {
        let dir = std::env::temp_dir().join(format!("agent-sch-evt-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::new();
        core.set_data_dir(dir.clone());
        core.state
            .set_linux(Arc::new(crate::linux::LinuxSandbox::native(dir.clone())));

        // 1. CLI 创建带 --check 的事件任务
        let msg = cli_run(
            core.clone(),
            vec![
                "add".into(),
                "--name".into(),
                "监听完成标记".into(),
                "--prompt".into(),
                "继续后续流程".into(),
                "--every".into(),
                "5m".into(),
                "--check".into(),
                "exit 1".into(),
                "--new-session".into(),
            ],
            None,
        )
        .await
        .unwrap();
        assert!(msg.contains("事件唤醒条件已配置"), "{msg}");

        let list_out = cli_run(core.clone(), vec!["list".into()], None)
            .await
            .unwrap();
        assert!(list_out.contains("[启用][事件]"), "{list_out}");

        let items = list_views(&core.state).await.unwrap();
        assert_eq!(items.len(), 1);
        let id = items[0].id.clone();

        // 2. 条件脚本返回非 0：应记录 skipped 且不递增 run_count，也不报错缺模型
        execute_schedule(core.clone(), id.clone(), true).await;
        let row = core.state.db().unwrap().get_schedule(&id).unwrap().unwrap();
        assert_eq!(row.last_status.as_deref(), Some("skipped"));
        assert_eq!(row.last_error, None);
        assert!(row.last_run_ms.is_some());
        assert_eq!(row.run_count, 0);

        // 3. 条件脚本返回 0：通过条件闸门并进入唤醒步骤（此处未配置模型，应报缺模型错误）
        update(
            &core.state,
            &id,
            ScheduleInput {
                name: row.name,
                prompt: row.prompt,
                kind: row.kind,
                spec: row.spec,
                session_mode: row.session_mode,
                session_id: row.session_id,
                condition_cmd: Some("echo 'ready!'; exit 0".into()),
                auto_delete: true,
                enabled: true,
            },
        )
        .await
        .unwrap();
        execute_schedule(core.clone(), id.clone(), true).await;
        let row2 = core.state.db().unwrap().get_schedule(&id).unwrap().unwrap();
        assert_eq!(row2.last_status.as_deref(), Some("error"));
        assert!(
            row2.last_error
                .as_deref()
                .is_some_and(|e| e.contains("未配置模型")),
            "应通过条件检查并进入唤醒流程：{:?}",
            row2.last_error
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_delete_rules_for_once_and_recurring_tasks() {
        let dir = std::env::temp_dir().join(format!("agent-sch-del-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let core = Core::new();
        core.set_data_dir(dir.clone());
        core.state
            .set_linux(Arc::new(crate::linux::LinuxSandbox::native(dir.clone())));

        // 1. 一次性任务（--in）：默认 auto_delete=true；手动触发（scheduled=false）不删，到期触发 skipped 自动删
        let msg = cli_run(
            core.clone(),
            vec![
                "add".into(),
                "--name".into(),
                "一次性检查".into(),
                "--prompt".into(),
                "汇报".into(),
                "--in".into(),
                "10m".into(),
                "--check".into(),
                "exit 1".into(),
                "--new-session".into(),
            ],
            None,
        )
        .await
        .unwrap();
        assert!(msg.contains("执行完自动删除"), "{msg}");
        let once_id = list_views(&core.state).await.unwrap()[0].id.clone();

        // 手动触发不删除
        execute_schedule(core.clone(), once_id.clone(), false).await;
        assert!(core
            .state
            .db()
            .unwrap()
            .get_schedule(&once_id)
            .unwrap()
            .is_some());

        // 正常到期触发 skipped 自动删除
        execute_schedule(core.clone(), once_id.clone(), true).await;
        assert!(core
            .state
            .db()
            .unwrap()
            .get_schedule(&once_id)
            .unwrap()
            .is_none());

        // 2. 周期事件任务加 --once：skipped 不删，ok 自动删，error 不删
        let msg2 = cli_run(
            core.clone(),
            vec![
                "add".into(),
                "--name".into(),
                "等构建完成".into(),
                "--prompt".into(),
                "继续发布".into(),
                "--every".into(),
                "2m".into(),
                "--check".into(),
                "exit 1".into(),
                "--once".into(),
                "--new-session".into(),
            ],
            None,
        )
        .await
        .unwrap();
        assert!(msg2.contains("首次唤醒后自动删除"), "{msg2}");
        let list_out = cli_run(core.clone(), vec!["list".into()], None)
            .await
            .unwrap();
        assert!(list_out.contains("[事件][唤醒即删]"), "{list_out}");
        let rec_id = list_views(&core.state).await.unwrap()[0].id.clone();

        // skipped 时保留继续轮询
        execute_schedule(core.clone(), rec_id.clone(), true).await;
        assert!(core
            .state
            .db()
            .unwrap()
            .get_schedule(&rec_id)
            .unwrap()
            .is_some());

        // error 不删；ok 时自动删
        maybe_auto_delete(&core.state, &rec_id, true, "error");
        assert!(core
            .state
            .db()
            .unwrap()
            .get_schedule(&rec_id)
            .unwrap()
            .is_some());
        maybe_auto_delete(&core.state, &rec_id, true, "ok");
        assert!(core
            .state
            .db()
            .unwrap()
            .get_schedule(&rec_id)
            .unwrap()
            .is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
