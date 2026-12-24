//! 跨会话、跨设备全局记忆。
//!
//! 设计原则：
//! - **有界防膨胀**：单条记忆硬限 140 字（按 Unicode 字符数），每个主题独立配额；
//!   满额时拒绝盲目追加并列出该主题现有条目，引导 Agent 用 `update` 合并或 `del` 清理。
//! - **默认全局抽象**：不设 `local` 逃生舱，引导模型沉淀跨设备可复用的原则、偏好、
//!   长期项目约定与设备分工，而不是把现查即得的单机路径/临时报错塞进记忆库。
//! - **两层注入保缓存**：新会话首轮冻结注入一次核心记忆（`user` + `preference` +
//!   置顶条目）和其他主题目录摘要，不改 `system_prompt` 常量，不破坏 prompt cache。
//! - **轻量多端同步**：基于 SQLite + UUID + `updated_at`（LWW）+ `deleted_at` 软删除墓碑，
//!   复用现有 `machines.rs` / `tunnel.rs` 的配对加密通道双向同步。

use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::db::{Db, MemoryRow};
use crate::state::AppState;

/// 单条记忆的最大字符数（按 Unicode 标量值计数，中英文统一算 1 字）。
pub const MAX_CHARS: usize = 140;

/// 新会话首轮冻结注入的最大总字符数，避免记忆过多挤占上下文。
pub const MAX_INJECT_CHARS: usize = 2000;

/// 同步时保留多长时间以内的软删除墓碑（90 天），防止离线设备把旧删条目复活。
const TOMBSTONE_KEEP_MS: u64 = 90 * 24 * 3600 * 1000;

/// 固定主题定义：既限制总规模，又方便按主题分批检视与合并。
#[derive(Clone, Copy, Debug)]
pub struct TopicSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub limit: usize,
    /// 是否默认随新会话首轮上下文常驻注入（非常驻主题仅注入条数目录，按需查询）。
    pub always_inject: bool,
    pub desc: &'static str,
}

pub const TOPICS: &[TopicSpec] = &[
    TopicSpec {
        id: "user",
        label: "用户背景",
        limit: 10,
        always_inject: true,
        desc: "称呼、身份、常用语言、沟通习惯",
    },
    TopicSpec {
        id: "preference",
        label: "偏好习惯",
        limit: 15,
        always_inject: true,
        desc: "代码/界面/工具偏好、工作流习惯与禁忌",
    },
    TopicSpec {
        id: "project",
        label: "长期项目",
        limit: 15,
        always_inject: false,
        desc: "长期项目目标、架构约定、核心仓库",
    },
    TopicSpec {
        id: "device",
        label: "设备分工",
        limit: 10,
        always_inject: false,
        desc: "手机/Mac/Linux 等多台设备的角色与协作方式",
    },
    TopicSpec {
        id: "lesson",
        label: "避坑经验",
        limit: 15,
        always_inject: false,
        desc: "可复用的排障原则、跨会话踩坑总结",
    },
];

pub fn topic_spec(raw: &str) -> Option<&'static TopicSpec> {
    let key = raw.trim().to_ascii_lowercase();
    let canonical = match key.as_str() {
        "user" | "profile" | "用户" | "用户背景" => "user",
        "preference" | "preferences" | "pref" | "prefs" | "偏好" | "偏好习惯" => "preference",
        "project" | "projects" | "项目" | "长期项目" => "project",
        "device" | "devices" | "machine" | "machines" | "设备" | "设备分工" => "device",
        "lesson" | "lessons" | "rule" | "rules" | "经验" | "避坑" | "避坑经验" => "lesson",
        _ => return None,
    };
    TOPICS.iter().find(|t| t.id == canonical)
}

fn topic_order(topic: &str) -> usize {
    TOPICS
        .iter()
        .position(|t| t.id == topic)
        .unwrap_or(TOPICS.len())
}

fn valid_topics_hint() -> String {
    TOPICS
        .iter()
        .map(|t| format!("{}({})", t.id, t.label))
        .collect::<Vec<_>>()
        .join(" / ")
}

/// 折叠空白与换行成单行，并做 140 字硬校验。
pub fn normalize_content(raw: &str) -> Result<String> {
    let cleaned = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if cleaned.is_empty() {
        bail!("记忆内容不能为空");
    }
    let count = cleaned.chars().count();
    if count > MAX_CHARS {
        bail!("单条记忆最多 {MAX_CHARS} 字（当前 {count} 字），请精简后重试");
    }
    Ok(cleaned)
}

pub fn short_id(id: &str) -> &str {
    prefix_of(id, MIN_PREFIX)
}

/// 展示用最短前缀的下限。
const MIN_PREFIX: usize = 8;

fn prefix_of(id: &str, n: usize) -> &str {
    match id.char_indices().nth(n) {
        Some((idx, _)) => &id[..idx],
        None => id,
    }
}

/// 一批记忆的展示用前缀表：每条取**能唯一区分**的最短前缀（≥8 位）。
///
/// 为什么不能固定取 8 位：记忆 ID 曾用 UUIDv7，前 8 位只是时间戳的高位，同一秒内连续
/// 保存的多条会撞成同一个前缀，复制 `agent memory list` 里的 ID 去 `update`/`del` 就会
/// 报「匹配到多条」。撞了就把这条的前缀加长到能唯一定位为止，保证展示出来的 ID 直接可用。
pub struct DisplayIds {
    map: std::collections::HashMap<String, String>,
}

impl DisplayIds {
    pub fn new(rows: &[MemoryRow]) -> Self {
        let mut map = std::collections::HashMap::with_capacity(rows.len());
        for r in rows {
            let mut n = MIN_PREFIX;
            let total = r.id.chars().count();
            while n < total {
                let prefix = prefix_of(&r.id, n);
                let dup = rows
                    .iter()
                    .any(|o| o.id != r.id && o.id.starts_with(prefix));
                if !dup {
                    break;
                }
                n += 1;
            }
            map.insert(r.id.clone(), prefix_of(&r.id, n).to_string());
        }
        Self { map }
    }

    pub fn get<'a>(&'a self, id: &'a str) -> &'a str {
        self.map.get(id).map(String::as_str).unwrap_or(short_id(id))
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn resolve_active<'a>(rows: &'a [MemoryRow], id_or_prefix: &str) -> Result<&'a MemoryRow> {
    let key = id_or_prefix.trim();
    if key.is_empty() {
        bail!("请提供记忆 ID（或前几位前缀）");
    }
    if let Some(exact) = rows.iter().find(|r| r.id == key) {
        return Ok(exact);
    }
    let matches: Vec<&MemoryRow> = rows.iter().filter(|r| r.id.starts_with(key)).collect();
    match matches.len() {
        0 => bail!("没找到 ID 为 `{key}` 的记忆（可用 agent memory list 查看）"),
        1 => Ok(matches[0]),
        _ => {
            let shown: Vec<MemoryRow> = matches.iter().map(|r| (*r).clone()).collect();
            let ids = DisplayIds::new(&shown);
            let candidates = matches
                .iter()
                .map(|r| format!("{}({})", ids.get(&r.id), r.topic))
                .collect::<Vec<_>>()
                .join(", ");
            bail!("前缀 `{key}` 匹配到多条记忆：{candidates}，请多写几位 ID");
        }
    }
}

fn format_topic_items(rows: &[MemoryRow], topic: &str) -> String {
    let mut out = String::new();
    let ids = DisplayIds::new(rows);
    for r in rows.iter().filter(|r| r.topic == topic) {
        let pin = if r.pinned { " [置顶]" } else { "" };
        let _ = writeln!(out, "- [{}]{pin} {}", ids.get(&r.id), r.content);
    }
    out.trim_end().to_string()
}

/// 写入新记忆的结果。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Created(MemoryRow),
    /// 同一主题下已有完全相同的内容，直接刷新时间戳（不重复占用配额）。
    Refreshed(MemoryRow),
}

pub fn save_memory(
    db: &Db,
    topic_raw: &str,
    content_raw: &str,
    pinned: bool,
) -> Result<SaveOutcome> {
    let spec = topic_spec(topic_raw)
        .ok_or_else(|| anyhow!("未知主题 `{topic_raw}`，可选主题：{}", valid_topics_hint()))?;
    let content = normalize_content(content_raw)?;
    let active = db.list_memories(false)?;
    let now = now_ms();

    if let Some(existing) = active
        .iter()
        .find(|r| r.topic == spec.id && r.content == content)
    {
        let mut updated = existing.clone();
        updated.updated_at = now.max(existing.updated_at + 1);
        if pinned {
            updated.pinned = true;
        }
        db.upsert_memory(&updated)?;
        return Ok(SaveOutcome::Refreshed(updated));
    }

    let topic_count = active.iter().filter(|r| r.topic == spec.id).count();
    if topic_count >= spec.limit {
        let existing_list = format_topic_items(&active, spec.id);
        bail!(
            "主题 {}（{}）已达配额上限（{}/{}）。请先用 `agent memory update <id> <新内容>` 合并替换旧条，或 `agent memory del <id>` 腾出空位：\n{}",
            spec.id,
            spec.label,
            topic_count,
            spec.limit,
            existing_list
        );
    }

    let row = MemoryRow {
        // v4 随机：前缀天然不撞（v7 的时间戳前缀会让同秒连续写入的多条显示成同一个短 ID）
        id: Uuid::new_v4().to_string(),
        topic: spec.id.to_string(),
        content,
        pinned,
        created_at: now,
        updated_at: now,
        deleted_at: None,
    };
    db.upsert_memory(&row)?;
    Ok(SaveOutcome::Created(row))
}

pub fn update_memory(
    db: &Db,
    id_or_prefix: &str,
    content_raw: Option<&str>,
    new_topic_raw: Option<&str>,
    pinned: Option<bool>,
) -> Result<MemoryRow> {
    let active = db.list_memories(false)?;
    let cur = resolve_active(&active, id_or_prefix)?;
    let mut next = cur.clone();

    if let Some(raw) = content_raw {
        next.content = normalize_content(raw)?;
    }
    if let Some(t_raw) = new_topic_raw {
        let spec = topic_spec(t_raw)
            .ok_or_else(|| anyhow!("未知主题 `{t_raw}`，可选主题：{}", valid_topics_hint()))?;
        if spec.id != cur.topic {
            let target_count = active.iter().filter(|r| r.topic == spec.id).count();
            if target_count >= spec.limit {
                bail!(
                    "目标主题 {}（{}）已达配额上限（{}/{}），无法移入",
                    spec.id,
                    spec.label,
                    target_count,
                    spec.limit
                );
            }
            next.topic = spec.id.to_string();
        }
    }
    if let Some(p) = pinned {
        next.pinned = p;
    }

    let now = now_ms();
    next.updated_at = now.max(cur.updated_at + 1);
    db.upsert_memory(&next)?;
    Ok(next)
}

pub fn delete_memory(db: &Db, id_or_prefix: &str) -> Result<MemoryRow> {
    let active = db.list_memories(false)?;
    let cur = resolve_active(&active, id_or_prefix)?;
    let now = now_ms();
    let ts = now.max(cur.updated_at + 1);
    let mut deleted = cur.clone();
    deleted.updated_at = ts;
    deleted.deleted_at = Some(ts);
    db.upsert_memory(&deleted)?;
    Ok(deleted)
}

pub fn search_memories(db: &Db, query: &str, topic_raw: Option<&str>) -> Result<Vec<MemoryRow>> {
    let topic_filter = match topic_raw {
        Some(t) => Some(
            topic_spec(t)
                .ok_or_else(|| anyhow!("未知主题 `{t}`，可选主题：{}", valid_topics_hint()))?
                .id,
        ),
        None => None,
    };
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|s| s.to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if terms.is_empty() {
        bail!("请提供搜索关键词");
    }
    let active = db.list_memories(false)?;
    let hits = active
        .into_iter()
        .filter(|r| topic_filter.is_none_or(|t| r.topic == t))
        .filter(|r| {
            let hay = format!("{} {}", r.topic, r.content).to_lowercase();
            terms.iter().all(|term| hay.contains(term))
        })
        .collect();
    Ok(hits)
}

/// 新会话首轮冻结注入的记忆摘要（空库返回 `None`，不占任何 Token）。
///
/// 策略：
/// - 常驻注入：`user`、`preference` 以及任意主题里手动 `--pin` 的条目，总长封顶 `MAX_INJECT_CHARS`。
/// - 按需目录：其余有数据的主题只列一行条数统计，提示模型需要时用 `agent memory list/search` 查。
pub fn render_session_context(db: &Db) -> Option<String> {
    let mut active = db.list_memories(false).ok()?;
    if active.is_empty() {
        return None;
    }
    active.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| topic_order(&a.topic).cmp(&topic_order(&b.topic)))
            .then_with(|| b.updated_at.cmp(&a.updated_at))
    });

    let ids = DisplayIds::new(&active);
    let mut core_lines = Vec::new();
    let mut used_chars = 0usize;
    let mut omitted_core = 0usize;

    for r in &active {
        let always = topic_spec(&r.topic).is_some_and(|t| t.always_inject);
        if !always && !r.pinned {
            continue;
        }
        let pin = if r.pinned { "*" } else { "" };
        let line = format!("- [{}]({}{pin}) {}", ids.get(&r.id), r.topic, r.content);
        let len = line.chars().count() + 1;
        if used_chars + len > MAX_INJECT_CHARS {
            omitted_core += 1;
            continue;
        }
        used_chars += len;
        core_lines.push(line);
    }

    let mut other_parts = Vec::new();
    for spec in TOPICS.iter().filter(|t| !t.always_inject) {
        let total = active.iter().filter(|r| r.topic == spec.id).count();
        if total > 0 {
            other_parts.push(format!("{}({}/{})", spec.id, total, spec.limit));
        }
    }

    if core_lines.is_empty() && other_parts.is_empty() {
        return None;
    }

    let mut out = String::from("跨会话记忆（全局有效）：\n");
    for line in core_lines {
        let _ = writeln!(out, "{line}");
    }
    if omitted_core > 0 {
        let _ = writeln!(
            out,
            "（另有 {omitted_core} 条核心记忆未展开，可用 `agent memory list` 查看）"
        );
    }
    if !other_parts.is_empty() {
        let _ = writeln!(
            out,
            "其他主题（按需用 `agent memory list <主题>` 或 `agent memory search <词>` 查看）：{}",
            other_parts.join("、")
        );
    }
    Some(out.trim_end().to_string())
}

// ---------------------------------------------------------------------------
// 跨端 LWW 同步协议
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncRequest {
    #[serde(default)]
    pub memories: Vec<MemoryRow>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyncResponse {
    pub memories: Vec<MemoryRow>,
    pub applied: usize,
    pub active_count: usize,
}

/// 打包本端待同步记忆（包含有效记忆 + 90 天内的软删除墓碑）。
pub fn export_for_sync(db: &Db) -> Result<Vec<MemoryRow>> {
    let cutoff = now_ms().saturating_sub(TOMBSTONE_KEEP_MS);
    let rows = db.list_memories(true)?;
    Ok(rows
        .into_iter()
        .filter(|r| r.deleted_at.is_none_or(|ts| ts >= cutoff))
        .collect())
}

/// 接收对端记忆并做 LWW 合并，返回本端合并后的全集供对端反合。
pub fn handle_sync(db: &Db, req: SyncRequest) -> Result<SyncResponse> {
    let applied = db.merge_memories(&req.memories)?;
    let memories = export_for_sync(db)?;
    let active_count = memories.iter().filter(|r| r.deleted_at.is_none()).count();
    Ok(SyncResponse {
        memories,
        applied,
        active_count,
    })
}

/// REST 查看接口返回的汇总结构。
#[derive(Serialize)]
pub struct MemoryListJson {
    pub max_chars: usize,
    pub topics: Vec<TopicQuotaJson>,
    pub memories: Vec<MemoryRow>,
}

#[derive(Serialize)]
pub struct TopicQuotaJson {
    pub id: &'static str,
    pub label: &'static str,
    pub count: usize,
    pub limit: usize,
    pub always_inject: bool,
    pub desc: &'static str,
}

pub fn list_json(db: &Db) -> Result<MemoryListJson> {
    let memories = db.list_memories(false)?;
    let topics = TOPICS
        .iter()
        .map(|t| TopicQuotaJson {
            id: t.id,
            label: t.label,
            count: memories.iter().filter(|m| m.topic == t.id).count(),
            limit: t.limit,
            always_inject: t.always_inject,
            desc: t.desc,
        })
        .collect();
    Ok(MemoryListJson {
        max_chars: MAX_CHARS,
        topics,
        memories,
    })
}

// ---------------------------------------------------------------------------
// `agent memory ...` CLI 分发
// ---------------------------------------------------------------------------

pub const CLI_USAGE: &str = "\
用法：agent memory <子命令> [参数…]

  agent memory list [主题]                     查看全部或指定主题的记忆与配额
  agent memory search <关键词…> [--topic 主题]  按关键词检索记忆
  agent memory save <主题> <内容> [--pin]       保存一条全局记忆（≤140字）
  agent memory update <ID> <新内容> [--topic 主题] [--pin|--unpin]  合并/修改旧记忆
  agent memory del <ID>                        删除记忆（跨端同步删除）
  agent memory pin <ID> / unpin <ID>           置顶/取消置顶（置顶会常驻首轮上下文）
  agent memory topics                          查看支持的主题与配额
  agent memory sync                            立即与当前已连接的配对设备双向同步";

pub async fn cli_run(st: Arc<AppState>, argv: Vec<String>) -> Result<String> {
    let db = st
        .db()
        .ok_or_else(|| anyhow!("当前运行模式未启用本地数据库，无法使用记忆功能"))?;

    let cmd = argv.first().map(String::as_str).unwrap_or("list");
    match cmd {
        "help" | "-h" | "--help" => Ok(CLI_USAGE.to_string()),
        "topics" => Ok(format_topics_overview(&db)?),
        "list" | "ls" => {
            let topic = argv.get(1).map(String::as_str);
            format_list(&db, topic)
        }
        "search" | "find" => {
            let mut topic: Option<String> = None;
            let mut words: Vec<String> = Vec::new();
            let mut i = 1;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--topic" | "-t" => {
                        let Some(val) = argv.get(i + 1) else {
                            bail!("--topic 后面需要主题名");
                        };
                        topic = Some(val.clone());
                        i += 2;
                    }
                    other => {
                        words.push(other.to_string());
                        i += 1;
                    }
                }
            }
            let q = words.join(" ");
            let hits = search_memories(&db, &q, topic.as_deref())?;
            if hits.is_empty() {
                return Ok(format!("没有找到包含「{q}」的记忆。"));
            }
            let ids = DisplayIds::new(&hits);
            let mut out = format!("找到 {} 条相关记忆：\n", hits.len());
            for r in hits {
                let pin = if r.pinned { " [置顶]" } else { "" };
                let _ = writeln!(
                    out,
                    "- [{}] ({}){pin} {}",
                    ids.get(&r.id),
                    r.topic,
                    r.content
                );
            }
            Ok(out.trim_end().to_string())
        }
        "save" | "add" => {
            let mut pinned = false;
            let mut positional: Vec<String> = Vec::new();
            for arg in argv.iter().skip(1) {
                if arg == "--pin" {
                    pinned = true;
                } else {
                    positional.push(arg.clone());
                }
            }
            if positional.len() < 2 {
                bail!(
                    "用法：agent memory save <主题> <内容> [--pin]\n可选主题：{}",
                    valid_topics_hint()
                );
            }
            let topic = &positional[0];
            let content = positional[1..].join(" ");
            let outcome = save_memory(&db, topic, &content, pinned)?;
            trigger_bg_sync(&st);
            match outcome {
                SaveOutcome::Created(r) => {
                    let all = db.list_memories(false)?;
                    let ids = DisplayIds::new(&all);
                    let count = all.iter().filter(|m| m.topic == r.topic).count();
                    let limit = topic_spec(&r.topic).map_or(0, |t| t.limit);
                    Ok(format!(
                        "已保存 [{}] ({} {count}/{limit}){}：{}",
                        ids.get(&r.id),
                        r.topic,
                        if r.pinned { " [置顶]" } else { "" },
                        r.content
                    ))
                }
                SaveOutcome::Refreshed(r) => {
                    let ids = DisplayIds::new(&db.list_memories(false)?);
                    Ok(format!(
                        "已有相同记忆 [{}] ({})，已刷新时间：{}",
                        ids.get(&r.id),
                        r.topic,
                        r.content
                    ))
                }
            }
        }
        "update" | "edit" => {
            let Some(id) = argv.get(1) else {
                bail!("用法：agent memory update <ID> <新内容> [--topic 主题] [--pin|--unpin]");
            };
            let mut new_topic: Option<String> = None;
            let mut pinned: Option<bool> = None;
            let mut words: Vec<String> = Vec::new();
            let mut i = 2;
            while i < argv.len() {
                match argv[i].as_str() {
                    "--topic" | "-t" => {
                        let Some(val) = argv.get(i + 1) else {
                            bail!("--topic 后面需要主题名");
                        };
                        new_topic = Some(val.clone());
                        i += 2;
                    }
                    "--pin" => {
                        pinned = Some(true);
                        i += 1;
                    }
                    "--unpin" => {
                        pinned = Some(false);
                        i += 1;
                    }
                    other => {
                        words.push(other.to_string());
                        i += 1;
                    }
                }
            }
            let content = (!words.is_empty()).then(|| words.join(" "));
            if content.is_none() && new_topic.is_none() && pinned.is_none() {
                bail!("请至少提供新内容、--topic 或 --pin/--unpin 之一");
            }
            let r = update_memory(&db, id, content.as_deref(), new_topic.as_deref(), pinned)?;
            trigger_bg_sync(&st);
            let ids = DisplayIds::new(&db.list_memories(false)?);
            Ok(format!(
                "已更新 [{}] ({}){}：{}",
                ids.get(&r.id),
                r.topic,
                if r.pinned { " [置顶]" } else { "" },
                r.content
            ))
        }
        "del" | "delete" | "rm" => {
            let Some(id) = argv.get(1) else {
                bail!("用法：agent memory del <ID>");
            };
            let r = delete_memory(&db, id)?;
            trigger_bg_sync(&st);
            let ids = DisplayIds::new(&db.list_memories(false)?);
            Ok(format!(
                "已删除 [{}] ({})：{}",
                ids.get(&r.id),
                r.topic,
                r.content
            ))
        }
        "pin" => {
            let Some(id) = argv.get(1) else {
                bail!("用法：agent memory pin <ID>");
            };
            let r = update_memory(&db, id, None, None, Some(true))?;
            trigger_bg_sync(&st);
            let ids = DisplayIds::new(&db.list_memories(false)?);
            Ok(format!(
                "已置顶 [{}] ({})：{}",
                ids.get(&r.id),
                r.topic,
                r.content
            ))
        }
        "unpin" => {
            let Some(id) = argv.get(1) else {
                bail!("用法：agent memory unpin <ID>");
            };
            let r = update_memory(&db, id, None, None, Some(false))?;
            trigger_bg_sync(&st);
            let ids = DisplayIds::new(&db.list_memories(false)?);
            Ok(format!(
                "已取消置顶 [{}] ({})：{}",
                ids.get(&r.id),
                r.topic,
                r.content
            ))
        }
        "sync" => {
            let Some(machines) = st.machines() else {
                return Ok("当前未启用多端配对模块，无需同步。".to_string());
            };
            match machines.sync_memories_now().await? {
                Some(sum) => Ok(format!(
                    "已与「{}」双向同步记忆：本端采纳 {} 条，对端采纳 {} 条，当前共 {} 条有效记忆。",
                    sum.peer_name, sum.local_applied, sum.peer_applied, sum.active_total
                )),
                None => Ok("当前未连接其他已配对设备；下次连上已配对电脑/手机时会自动双向同步。".to_string()),
            }
        }
        other => bail!("不认识的子命令 `{other}`。\n{CLI_USAGE}"),
    }
}

fn trigger_bg_sync(st: &Arc<AppState>) {
    if let Some(machines) = st.machines() {
        tokio::spawn(async move {
            let _ = machines.sync_memories_now().await;
        });
    }
}

fn format_topics_overview(db: &Db) -> Result<String> {
    let active = db.list_memories(false)?;
    let mut out = format!("跨会话记忆主题与配额（单条 ≤ {MAX_CHARS} 字）：\n");
    for t in TOPICS {
        let count = active.iter().filter(|r| r.topic == t.id).count();
        let mode = if t.always_inject {
            "常驻首轮"
        } else {
            "按需查询"
        };
        let _ = writeln!(
            out,
            "- {}（{}）：{}/{} [{}] — {}",
            t.id, t.label, count, t.limit, mode, t.desc
        );
    }
    Ok(out.trim_end().to_string())
}

fn format_list(db: &Db, topic_raw: Option<&str>) -> Result<String> {
    let active = db.list_memories(false)?;
    if let Some(t_raw) = topic_raw {
        let spec = topic_spec(t_raw)
            .ok_or_else(|| anyhow!("未知主题 `{t_raw}`，可选主题：{}", valid_topics_hint()))?;
        let items: Vec<&MemoryRow> = active.iter().filter(|r| r.topic == spec.id).collect();
        let over = if items.len() > spec.limit {
            "（离线同步超额，下次写入前请合并或删除旧条）"
        } else {
            ""
        };
        if items.is_empty() {
            return Ok(format!(
                "主题 {}（{}）暂无记忆（0/{}）。",
                spec.id, spec.label, spec.limit
            ));
        }
        let mut out = format!(
            "主题 {}（{}）{}/{}{over}：\n",
            spec.id,
            spec.label,
            items.len(),
            spec.limit
        );
        let ids = DisplayIds::new(&active);
        for r in items {
            let pin = if r.pinned { " [置顶]" } else { "" };
            let _ = writeln!(out, "- [{}]{pin} {}", ids.get(&r.id), r.content);
        }
        return Ok(out.trim_end().to_string());
    }

    if active.is_empty() {
        return Ok(format!(
            "当前还没有跨会话记忆。\n{}",
            format_topics_overview(db)?
        ));
    }

    let ids = DisplayIds::new(&active);
    let mut out = String::new();
    for spec in TOPICS {
        let items: Vec<&MemoryRow> = active.iter().filter(|r| r.topic == spec.id).collect();
        let over = if items.len() > spec.limit {
            " [超额]"
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "## {}（{} {}/{}{over}）",
            spec.id,
            spec.label,
            items.len(),
            spec.limit
        );
        if items.is_empty() {
            let _ = writeln!(out, "（空）");
        } else {
            for r in items {
                let pin = if r.pinned { " [置顶]" } else { "" };
                let _ = writeln!(out, "- [{}]{pin} {}", ids.get(&r.id), r.content);
            }
        }
    }
    Ok(out.trim_end().to_string())
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn mem_db() -> Db {
        Db::in_memory().unwrap()
    }

    #[test]
    fn enforces_140_char_limit_by_unicode_chars() {
        let db = mem_db();
        let ok_140 = "测".repeat(140);
        assert!(save_memory(&db, "user", &ok_140, false).is_ok());

        let too_long = "测".repeat(141);
        let err = save_memory(&db, "user", &too_long, false).unwrap_err();
        assert!(err.to_string().contains("140"));
        assert!(err.to_string().contains("141"));
    }

    #[test]
    fn enforces_topic_quota_and_lists_existing_items_when_full() {
        let db = mem_db();
        for i in 0..10 {
            save_memory(&db, "user", &format!("用户事实 {i}"), false).unwrap();
        }
        let err = save_memory(&db, "user", "第 11 条超额事实", false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("已达配额上限（10/10）"), "err={msg}");
        assert!(msg.contains("用户事实 0"), "err={msg}");
    }

    #[test]
    fn deduplicates_identical_content_in_same_topic() {
        let db = mem_db();
        let first = match save_memory(&db, "preference", "喜欢简洁回复", false).unwrap() {
            SaveOutcome::Created(r) => r,
            _ => panic!("expected Created"),
        };
        let second = match save_memory(&db, "preference", "喜欢简洁回复", true).unwrap() {
            SaveOutcome::Refreshed(r) => r,
            _ => panic!("expected Refreshed"),
        };
        assert_eq!(first.id, second.id);
        assert!(second.pinned);
        assert_eq!(db.list_memories(false).unwrap().len(), 1);
    }

    #[test]
    fn display_ids_stay_unique_when_short_prefixes_collide() {
        let db = mem_db();
        // 模拟旧 UUIDv7 同秒连续写入：前 8 位完全相同
        for (i, (tail, topic)) in [
            ("2330-7014-b0ce-7f9ba337baa8", "project"),
            ("2342-7072-afe5-03b075413202", "preference"),
            ("2354-7426-93c4-833d66541501", "device"),
        ]
        .iter()
        .enumerate()
        {
            db.upsert_memory(&MemoryRow {
                id: format!("01a2a289-{tail}"),
                topic: topic.to_string(),
                content: format!("条目 {i}"),
                pinned: false,
                created_at: 1,
                updated_at: 1 + i as u64,
                deleted_at: None,
            })
            .unwrap();
        }
        let active = db.list_memories(false).unwrap();
        let ids = DisplayIds::new(&active);
        let mut shown: Vec<&str> = active.iter().map(|r| ids.get(&r.id)).collect();
        shown.sort();
        shown.dedup();
        assert_eq!(shown.len(), 3, "展示前缀应互不相同：{shown:?}");

        // 每个展示前缀都能唯一定位，且用它能精确改到那一条
        for r in &active {
            let p = ids.get(&r.id);
            let hits: Vec<&MemoryRow> = active.iter().filter(|o| o.id.starts_with(p)).collect();
            assert_eq!(hits.len(), 1, "前缀 {p} 不唯一");
            assert_eq!(hits[0].id, r.id);
        }
        let target = active.iter().find(|r| r.content == "条目 1").unwrap();
        let updated =
            update_memory(&db, ids.get(&target.id), Some("改过的条目 1"), None, None).unwrap();
        assert_eq!(updated.id, target.id);
    }

    #[test]
    fn new_memories_use_random_v4_ids() {
        let db = mem_db();
        for i in 0..5 {
            save_memory(&db, "lesson", &format!("经验 {i}"), false).unwrap();
        }
        let active = db.list_memories(false).unwrap();
        let mut prefixes: Vec<&str> = active.iter().map(|r| short_id(&r.id)).collect();
        prefixes.sort();
        prefixes.dedup();
        assert_eq!(prefixes.len(), 5, "前 8 位不应撞（v7 时间戳前缀会撞）");
    }

    #[test]
    fn update_and_delete_work_with_short_prefix_and_tombstone() {
        let db = mem_db();
        let row = match save_memory(&db, "lesson", "浏览器用完记得关标签页", false).unwrap()
        {
            SaveOutcome::Created(r) => r,
            _ => unreachable!(),
        };
        let prefix = short_id(&row.id).to_string();
        let updated = update_memory(
            &db,
            &prefix,
            Some("每个任务只用一个 session 并关闭标签页"),
            None,
            Some(true),
        )
        .unwrap();
        assert_eq!(updated.id, row.id);
        assert!(updated.pinned);
        assert!(updated.updated_at > row.updated_at);

        delete_memory(&db, &prefix).unwrap();
        assert!(db.list_memories(false).unwrap().is_empty());
        let all = db.list_memories(true).unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].deleted_at.is_some());
    }

    #[test]
    fn render_session_context_injects_core_and_pinned_plus_directory() {
        let db = mem_db();
        assert!(render_session_context(&db).is_none());

        save_memory(&db, "user", "常用中文沟通", false).unwrap();
        save_memory(&db, "project", "android-agent 使用 Rust + Svelte", false).unwrap();
        save_memory(&db, "device", "Linux 桌面端配有 RTX 3080", true).unwrap();

        let ctx = render_session_context(&db).unwrap();
        assert!(ctx.contains("常用中文沟通"));
        assert!(ctx.contains("RTX 3080"));
        assert!(!ctx.contains("Rust + Svelte"));
        assert!(ctx.contains("project(1/15)"));
    }

    #[test]
    fn bidirectional_lww_sync_merges_updates_and_deletions_without_dropping_offline_writes() {
        let phone = mem_db();
        let linux = mem_db();

        let shared = match save_memory(&phone, "preference", "旧偏好", false).unwrap() {
            SaveOutcome::Created(r) => r,
            _ => unreachable!(),
        };
        // 首次同步：phone -> linux
        let req = SyncRequest {
            memories: export_for_sync(&phone).unwrap(),
        };
        let resp = handle_sync(&linux, req).unwrap();
        phone.merge_memories(&resp.memories).unwrap();
        assert_eq!(linux.list_memories(false).unwrap().len(), 1);

        // 离线分叉：linux 更新了 shared，同时 phone 删除了另一条并新增一条
        update_memory(&linux, &shared.id, Some("更新后的偏好"), None, None).unwrap();
        let phone_only = match save_memory(&phone, "device", "Linux 配有 3080", false).unwrap() {
            SaveOutcome::Created(r) => r,
            _ => unreachable!(),
        };
        let to_del = match save_memory(&linux, "lesson", "待删经验", false).unwrap() {
            SaveOutcome::Created(r) => r,
            _ => unreachable!(),
        };
        delete_memory(&linux, &to_del.id).unwrap();

        // 再次双向同步
        let req2 = SyncRequest {
            memories: export_for_sync(&phone).unwrap(),
        };
        let resp2 = handle_sync(&linux, req2).unwrap();
        phone.merge_memories(&resp2.memories).unwrap();

        let phone_active = phone.list_memories(false).unwrap();
        let linux_active = linux.list_memories(false).unwrap();
        assert_eq!(phone_active.len(), 2);
        assert_eq!(linux_active.len(), 2);
        assert!(phone_active
            .iter()
            .any(|r| r.id == shared.id && r.content == "更新后的偏好"));
        assert!(linux_active.iter().any(|r| r.id == phone_only.id));
        assert!(!phone_active.iter().any(|r| r.id == to_del.id));
    }
}
