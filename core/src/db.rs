//! 会话持久化。
//!
//! # 为什么用 SQLite 而不是 JSON 文件
//!
//! 把整个 `SessionStore` 序列化成一个 JSON、每 2 秒重写一次的话，有两个问题：
//!
//! 1. **全量重写**。一次 agent 会话 100 条消息、每条平均 2KB（`bash` 输出
//!    很大）就是 200KB；10 个会话 2MB。流式输出时每 2 秒重写 2MB，
//!    相当于持续 ~1MB/s 的闪存写入。手机闪存会磨损，而且卡。
//! 2. **崩溃丢全部**。虽然用了「写 .tmp 再 rename」保证不产生半截文件，
//!    但一次都没写成功的话，所有会话一起没。
//!
//! SQLite 的追加是一条 `INSERT`，成本 O(新增)。而且我们运气好：
//! **消息是只追加不改的**（assistant 消息在整轮完成后才 push，工具结果
//! 也是追加），所以一个 `saved_count` 水位线就能做增量落盘。
//!
//! `bundled` feature 把 SQLite 源码一起编进来 —— Android 上没有
//! `libsqlite3.so` 可链（`bundled` 让 .so 大约多 53 KB）。

use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result};
use rusqlite::{params, Connection};

use crate::agent::{ChatMessage, ChatSession, SessionStore, Stub};

const SCHEMA: &str = r"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
-- checkpoint 之后把 WAL 截回 1MB：默认不截，文件一直停在历史最高点（一次大写入之后
-- WAL 比主库还大，实测 8MB 对 6MB）
PRAGMA journal_size_limit = 1048576;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS meta (
  k TEXT PRIMARY KEY,
  v TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS sessions (
  id               TEXT PRIMARY KEY,
  title            TEXT NOT NULL,
  created_at       INTEGER NOT NULL,
  updated_at       INTEGER NOT NULL,
  provider_session TEXT NOT NULL,
  workdir          TEXT,
  unread           INTEGER NOT NULL DEFAULT 0,
  sort_at          INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS messages (
  session_id TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  payload    TEXT NOT NULL,
  PRIMARY KEY (session_id, seq)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_sessions_updated ON sessions(updated_at DESC);

-- 配置按列存，不往一个值里塞 JSON。`meta` 只放单个的值（instance_id、token……）。

-- 当前在用的 LLM（只有一行）
CREATE TABLE IF NOT EXISTS llm (
  id               INTEGER PRIMARY KEY CHECK (id = 1),
  name             TEXT NOT NULL,
  base_url         TEXT NOT NULL,
  model            TEXT NOT NULL,
  api_key          TEXT NOT NULL,
  supports_images  INTEGER NOT NULL,
  supports_files   INTEGER NOT NULL,
  api_style        TEXT NOT NULL,
  reasoning_effort TEXT
);

-- 各家服务商的 Key（base_url 只有「其他」那家用）
CREATE TABLE IF NOT EXISTS providers (
  id       TEXT PRIMARY KEY,
  api_key  TEXT NOT NULL,
  base_url TEXT NOT NULL
);

-- 每家服务商选的协议（auto | responses | chat）。不在表里 = 用预设的（providers.rs）
CREATE TABLE IF NOT EXISTS provider_api_style (
  id        TEXT PRIMARY KEY,
  api_style TEXT NOT NULL
);

-- 远程 MCP 服务（见 mcp.rs）。headers 是 JSON 对象（一般就是 Authorization）
CREATE TABLE IF NOT EXISTS mcp_servers (
  name    TEXT PRIMARY KEY,
  url     TEXT NOT NULL,
  headers TEXT NOT NULL
);

-- 停用的东西：kind = 'mcp'（服务名）| 'skill'（skill 的目录名）。不在表里 = 启用。
-- skill 是磁盘上的文件，开关只能记在这儿；MCP 跟着用同一张表
CREATE TABLE IF NOT EXISTS disabled (
  kind TEXT NOT NULL,
  name TEXT NOT NULL,
  PRIMARY KEY (kind, name)
);

-- 收藏的页面（AI 在沙箱里做的网页，抽屉里点一下直达）。
--
-- `path` 存的是**沙箱里的绝对路径**（`/workspace/report/index.html`），不带
-- `/sandbox/<钥匙>` 那一段 —— 钥匙每次运行/每台机器都不一样，存完整 URL
-- 换台机器、重开一次就废了。要打开时前端自己拼（`sandboxPath`）。
-- `title` 是收藏那一刻从页面 `<title>` 里取的；取不到就是文件名。
CREATE TABLE IF NOT EXISTS favorites (
  path       TEXT PRIMARY KEY,
  title      TEXT NOT NULL,
  created_at INTEGER NOT NULL
);

-- 这些端点不支持 Responses API（`base_url|model`），直接走 Chat Completions
CREATE TABLE IF NOT EXISTS responses_unsupported (
  endpoint TEXT PRIMARY KEY
);

-- 手机：配对过的电脑（见 machines.rs）
CREATE TABLE IF NOT EXISTS machines (
  id          TEXT PRIMARY KEY,
  name        TEXT NOT NULL,
  token       TEXT NOT NULL,
  fingerprint TEXT NOT NULL,
  relay_addr  TEXT,
  relay_key   TEXT,
  lan         TEXT
);

-- 电脑：手机交来的中继（只有一行，见 remote.rs）
CREATE TABLE IF NOT EXISTS relay (
  id   INTEGER PRIMARY KEY CHECK (id = 1),
  addr TEXT NOT NULL,
  key  TEXT NOT NULL
);

-- 每次 LLM 调用的用量（一步一行，见 agent.rs 的 `stream_one`）。
--
-- 只追加：删会话、清空会话都**不删**这些行（拿来做分析的 —— 花在哪、缓存命中多少）。
-- 清空会话只把它的行标成 `cleared = 1`：输入框那个上下文圆环只算没清掉的那些。
-- `cached`（缓存读取）/ `cache_write`（缓存写入）/ `reasoning` 是 NULL = 服务商
-- 没报这个字段（和 0 不是一回事）。
CREATE TABLE IF NOT EXISTS usage (
  id          INTEGER PRIMARY KEY,
  session_id  TEXT NOT NULL,
  at          INTEGER NOT NULL,   -- 这一步结束的时刻（毫秒）
  provider    TEXT NOT NULL,
  model       TEXT NOT NULL,
  input       INTEGER NOT NULL,   -- 输入总量（含缓存 = 未缓存 + 缓存读 + 缓存写）
  output      INTEGER NOT NULL,   -- completion_tokens
  cached      INTEGER,            -- 缓存读取（命中）
  cache_write INTEGER,            -- 缓存写入（创建；OpenAI 系不报）
  reasoning   INTEGER,
  finish     TEXT,               -- 模型报的结束原因（stop / tool_calls / length……）
  ms         INTEGER NOT NULL,   -- 这一步从发请求到流完花了多久（含重试）
  cleared    INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_usage_session ON usage(session_id, id);

-- 远端资源的缓存（models.dev 的模型目录）：原样存下响应和抓取时刻
CREATE TABLE IF NOT EXISTS http_cache (
  url        TEXT PRIMARY KEY,
  body       TEXT NOT NULL,
  fetched_at INTEGER NOT NULL
);

-- 定时任务（唤醒已有会话或新建会话按时执行；可选 condition_cmd 做事件唤醒，auto_delete 触发一次后自动删除）
CREATE TABLE IF NOT EXISTS schedules (
  id            TEXT PRIMARY KEY,
  name          TEXT NOT NULL,
  prompt        TEXT NOT NULL,
  kind          TEXT NOT NULL,
  spec          TEXT NOT NULL,
  session_mode  TEXT NOT NULL,
  session_id    TEXT,
  condition_cmd TEXT,
  auto_delete   INTEGER NOT NULL DEFAULT 0,
  enabled       INTEGER NOT NULL DEFAULT 1,
  created_at    INTEGER NOT NULL,
  updated_at    INTEGER NOT NULL,
  next_run_ms   INTEGER,
  last_run_ms   INTEGER,
  last_status   TEXT,
  last_error    TEXT,
  run_count     INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_schedules_next ON schedules(enabled, next_run_ms);

-- 跨会话、跨设备全局记忆（单条 <= 140 字，按主题限额；软删除留墓碑供多端 LWW 同步）
CREATE TABLE IF NOT EXISTS memories (
  id         TEXT PRIMARY KEY,
  topic      TEXT NOT NULL,
  content    TEXT NOT NULL,
  pinned     INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  deleted_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_memories_topic ON memories(topic, updated_at DESC);
";

/// 当前在用的 LLM（`llm` 表那一行）。
#[derive(Clone, Debug, serde::Deserialize)]
pub struct LlmConfig {
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub api_key: String,
    #[serde(default = "crate::llm::default_supports_images")]
    pub supports_images: bool,
    #[serde(default)]
    pub supports_files: bool,
    #[serde(default)]
    pub api_style: crate::llm::ApiStyle,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
}

/// `favorites` 表的一行（一个收藏的页面）。
///
/// `path` 是沙箱里的绝对路径，`created_at` 是毫秒。标题只是显示用的，
/// 打开页面靠 `path`（拼上当前的 `/sandbox/<钥匙>`）。
#[derive(Clone, Debug, PartialEq)]
pub struct Favorite {
    pub path: String,
    pub title: String,
    pub created_at: u64,
}

/// `usage` 表的一行（一次 LLM 调用）。
#[derive(Clone, Debug, Default)]
pub struct UsageRow {
    pub session_id: String,
    /// 毫秒
    pub at: u64,
    pub provider: String,
    pub model: String,
    /// 输入总量（含缓存 = 未缓存 + 缓存读 + 缓存写）
    pub input: u32,
    pub output: u32,
    /// 缓存读取（NULL = 服务商没报；和 0 不是一回事）
    pub cached: Option<u32>,
    /// 缓存写入（OpenAI 系不报，一般是 NULL）
    pub cache_write: Option<u32>,
    pub reasoning: Option<u32>,
    pub finish: Option<String>,
    pub ms: u64,
}

/// `memories` 表的一行（跨会话、跨设备全局记忆）。
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MemoryRow {
    pub id: String,
    pub topic: String,
    pub content: String,
    #[serde(default)]
    pub pinned: bool,
    pub created_at: u64,
    pub updated_at: u64,
    #[serde(default)]
    pub deleted_at: Option<u64>,
}

/// `schedules` 表的一行（定时任务定义与执行状态）。
#[derive(Clone, Debug, PartialEq)]
pub struct ScheduleRow {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub kind: String,
    pub spec: String,
    pub session_mode: String,
    pub session_id: Option<String>,
    pub condition_cmd: Option<String>,
    pub auto_delete: bool,
    pub enabled: bool,
    pub created_at: u64,
    pub updated_at: u64,
    pub next_run_ms: Option<u64>,
    pub last_run_ms: Option<u64>,
    pub last_status: Option<String>,
    pub last_error: Option<String>,
    pub run_count: u64,
}

struct Inner {
    conn: Connection,
    /// session_id -> 上次落盘时的样子。
    /// 有它才能只追加新增的消息、只更新改过的会话，而不是每次全量重写。
    saved: HashMap<String, Saved>,
    /// 上次落盘时的活动会话
    saved_active: Option<String>,
    /// 水位线被整个换掉的次数（`load_sessions` / `wipe`）。`plan` 记下它，`write`
    /// 时对不上就放弃这一份：那是对着旧水位线算出来的。
    generation: u64,
}

/// 一个会话上次落盘时的状态。和内存里一样就整条跳过（不发任何 SQL）。
#[derive(Clone, PartialEq)]
struct Saved {
    /// 已经落盘的消息条数（水位线）
    len: usize,
    /// 落盘时的清空次数（`ChatSession::epoch`）。变了 = 整段换过
    epoch: u32,
    updated_at: u64,
    title: String,
    provider_session: String,
    workdir: Option<String>,
    unread: bool,
    sort_at: u64,
}

/// `Saved` 的公开快照：在**锁外**算、在**锁外**比。
///
/// 为什么要有它：`is_synced` 会去 `inner.lock()` —— 而 `Db` 那把是**同步** Mutex，
/// 写在事务里会按住它几十毫秒。调用方（`AppState::evict_idle`）如果持着别的锁等它，
/// 就把整条流式输出堵住了。有了这个快照，比对可以挪到锁外。
#[derive(Clone, PartialEq)]
pub struct SavedStamp(Saved);

impl SavedStamp {
    pub fn of(s: &ChatSession) -> Self {
        Self(Saved::of(s))
    }
}

impl Saved {
    fn of(s: &ChatSession) -> Self {
        Self {
            len: s.message_count(),
            epoch: s.epoch,
            updated_at: s.updated_at,
            title: s.title.clone(),
            provider_session: s.provider_session.clone(),
            workdir: s.workdir.clone(),
            unread: s.unread,
            sort_at: s.sort_at,
        }
    }
}

/// 一次落盘要写的东西（`Db::plan` 算、`Db::write` 写）。
pub struct SyncPlan {
    generation: u64,
    sessions: Vec<PlannedSession>,
    gone: Vec<String>,
    /// 活动会话变了才有
    active: Option<String>,
}

struct PlannedSession {
    id: String,
    title: String,
    created_at: u64,
    updated_at: u64,
    provider_session: String,
    workdir: Option<String>,
    unread: bool,
    sort_at: u64,
    /// 消息不在内存里的会话只更新会话头：`None`
    messages: Option<PlannedMessages>,
    /// 写成之后的水位线
    saved: Saved,
}

struct PlannedMessages {
    /// 先把这个会话库里的消息全删了（清空过）
    rewrite: bool,
    /// `rows[0]` 的 seq
    from: usize,
    rows: Vec<String>,
}

/// `Db::usage_summary` 的结果。
#[derive(Debug, Default)]
pub struct UsageSummary {
    pub by_day: Vec<(String, i64, i64, i64, i64)>,
    pub by_model: Vec<(String, i64, i64, i64, i64)>,
}

pub struct Db {
    inner: Mutex<Inner>,
}

/// 幂等补列迁移：老库升级时自动补齐新增列。
fn migrate(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
    let cols: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !cols.iter().any(|c| c == "workdir") {
        conn.execute("ALTER TABLE sessions ADD COLUMN workdir TEXT", [])
            .context("sessions 补列 workdir")?;
    }
    if !cols.iter().any(|c| c == "unread") {
        conn.execute(
            "ALTER TABLE sessions ADD COLUMN unread INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("sessions 补列 unread")?;
    }
    if !cols.iter().any(|c| c == "sort_at") {
        // 老库没有这个列：拿 `created_at` 播种（老会话此前按创建时间排，顺序不变）。
        // 之后再聊时 `sort_at` 才被拨到提交那一刻。
        conn.execute(
            "ALTER TABLE sessions ADD COLUMN sort_at INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("sessions 补列 sort_at")?;
        conn.execute(
            "UPDATE sessions SET sort_at = created_at WHERE sort_at = 0",
            [],
        )
        .context("sessions 播种 sort_at")?;
    }
    let mut sch_stmt = conn.prepare("PRAGMA table_info(schedules)")?;
    let sch_cols: Vec<String> = sch_stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<_>>()?;
    if !sch_cols.iter().any(|c| c == "condition_cmd") {
        conn.execute("ALTER TABLE schedules ADD COLUMN condition_cmd TEXT", [])
            .context("schedules 补列 condition_cmd")?;
    }
    if !sch_cols.iter().any(|c| c == "auto_delete") {
        conn.execute(
            "ALTER TABLE schedules ADD COLUMN auto_delete INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .context("schedules 补列 auto_delete")?;
    }
    Ok(())
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).ok();
        }
        let conn = Connection::open(path).with_context(|| format!("打开 {}", path.display()))?;
        conn.execute_batch(SCHEMA).context("建表")?;
        migrate(&conn).context("迁移表结构")?;
        Ok(Self {
            inner: Mutex::new(Inner {
                conn,
                saved: HashMap::new(),
                saved_active: None,
                generation: 0,
            }),
        })
    }

    /// 内存里的库（测试用；也给没有数据目录的场合）。
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        migrate(&conn)?;
        Ok(Self {
            inner: Mutex::new(Inner {
                conn,
                saved: HashMap::new(),
                saved_active: None,
                generation: 0,
            }),
        })
    }

    /// 启动时读会话：**全部会话的元数据 + 活动会话的消息**。只在启动时调一次。
    ///
    /// 别的会话只留摘要（`ChatSession::stub`），要用时 `load_messages` 再读 ——
    /// 全读进来的话，历史一多就是几十 MB 常驻内存，而大部分会话再也不会打开。
    pub fn load(&self) -> Result<SessionStore> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;

        // 查询期间只借用 &*g；结束后才动 g.saved。
        // 不分开的话「借用 (*g).conn」和「可变借用 (*g).saved」会打架。
        // 增量落盘只认识读进内存的会话：库里那些不会被读出来的行（空会话、
        // 没有会话头的孤儿消息）以后就没人删了，读之前先清掉。
        g.conn.execute_batch(
            "DELETE FROM sessions WHERE id NOT IN (SELECT DISTINCT session_id FROM messages);
             DELETE FROM messages WHERE session_id NOT IN (SELECT id FROM sessions);",
        )?;

        let store = {
            let g = &*g;
            // 不再从库里读那个 `active`：服务端已经没有「当前会话」这个概念了
            //（归界面的地址栏）。老库里的 `meta.active` 行留着不动 —— 它只是一
            // 条没人读的旧数据，删它就得写一次 schema 迁移，不值当。
            let mut store = SessionStore::default();

            // 用户消息条数靠 payload 的开头认：`ChatMessage` 是外部标签的枚举，
            // 用户消息序列化出来是 `{"User":…`（有测试盯着）。
            let mut stmt = g.conn.prepare(
                r#"SELECT s.id, s.title, s.created_at, s.updated_at, s.provider_session, s.workdir, s.unread, s.sort_at,
                          COUNT(m.seq), COALESCE(SUM(m.payload LIKE '{"User%'), 0)
                   FROM sessions s JOIN messages m ON m.session_id = s.id
                   GROUP BY s.id
                   ORDER BY s.sort_at DESC"#,
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, i64>(6)?,
                    r.get::<_, i64>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                ))
            })?;

            for row in rows {
                let (
                    id,
                    title,
                    created_at,
                    updated_at,
                    provider_session,
                    workdir,
                    unread,
                    sort_at,
                    len,
                    users,
                ) = row?;
                let s = ChatSession {
                    id,
                    title,
                    created_at: created_at.max(0) as u64,
                    updated_at: updated_at.max(0) as u64,
                    messages: Vec::new(),
                    provider_session,
                    workdir,
                    unread: unread != 0,
                    sort_at: sort_at.max(0) as u64,
                    stub: Some(Stub {
                        len: len.max(0) as usize,
                        users: users.max(0) as usize,
                    }),
                    loaded_at: None,
                    epoch: 0,
                };
                // 一条都不预读：以前会把「活动会话」直接读进内存（用户一打开就
                // 能看到），现在没有「活动会话」了，谁被打开谁再 `ensure_loaded`。
                // 冷启动落在空对话，本来也不需要预读。
                store.sessions.push(s);
            }
            store
        };

        // 水位线 = 刚读出来的样子，这样下次 sync 只写新增的
        g.generation += 1;
        g.saved.clear();
        for s in &store.sessions {
            g.saved.insert(s.id.clone(), Saved::of(s));
        }
        g.saved_active = None;

        Ok(store)
    }

    /// 读一个会话的全部消息（按需加载用）。
    ///
    /// **任何一条解析不了就整个报错**，不跳过：跳过的话内存里比库里少，水位线
    /// 跟着变小，下次落盘从那个位置 `INSERT OR REPLACE`，就把库里后面的消息
    /// 覆盖了。典型场景是装回旧版本 —— 新版本写的变体旧版本认不出来。
    pub fn load_messages(&self, id: &str) -> Result<Vec<ChatMessage>> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        Self::messages_of(&g.conn, id)
    }

    fn messages_of(conn: &Connection, id: &str) -> Result<Vec<ChatMessage>> {
        let mut stmt =
            conn.prepare("SELECT seq, payload FROM messages WHERE session_id = ?1 ORDER BY seq")?;
        let rows = stmt.query_map([id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, payload) = row?;
            let m = serde_json::from_str(&payload).with_context(|| {
                format!("第 {seq} 条消息解析不了（可能是新版本写的，当前版本不认识）")
            })?;
            out.push(m);
        }
        Ok(out)
    }

    /// 库里所有**带文件**的消息（附件、工具返回的图片），给启动清扫算「哪些
    /// 文件还有人引用」（见 `gc`）。
    ///
    /// 只挑可能带文件的那几行来解析，不把整个库读一遍：`attachments` 非空的
    /// `User`、`images` 非空的 `Tool`（字段按声明顺序序列化，没附件 / 没图的那行
    /// 一定以 `"attachments":[]}}` / `"images":[]}}` 结尾，有测试盯着）。
    /// 任何一行解析不了就整个报错 —— 调用方据此**不清扫**，宁可留着。
    pub fn messages_with_files(&self) -> Result<Vec<ChatMessage>> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        let mut stmt = g.conn.prepare(
            r#"SELECT payload FROM messages
               WHERE (payload LIKE '{"User"%' AND payload NOT LIKE '%"attachments":[]}}')
                  OR (payload LIKE '{"Tool"%' AND payload NOT LIKE '%"images":[]}}')"#,
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(serde_json::from_str(&row?).context("消息解析不了")?);
        }
        Ok(out)
    }

    /// 这个会话内存里的样子是不是都已经落盘了（放掉消息之前要确认这一点）。
    pub fn is_synced(&self, s: &ChatSession) -> bool {
        self.is_synced_stamp(&s.id, &SavedStamp::of(s))
    }

    /// 同 `is_synced`，但比的是**提前算好的快照**（可以在别的锁外面算）。
    ///
    /// 注意它自己还是会 `inner.lock()` —— 调用方**别**持着 `chat` 之类的锁调它。
    pub fn is_synced_stamp(&self, id: &str, stamp: &SavedStamp) -> bool {
        self.inner
            .lock()
            .is_ok_and(|g| g.saved.get(id) == Some(&stamp.0))
    }

    /// 增量落盘。每 2 秒被定时器调一次（有改动时）。
    ///
    /// 只写改过的：没变的会话一条 SQL 都不发；变了的只追加
    /// `messages[水位线..]` —— 这是用 SQLite 而不是 JSON 的全部意义所在。
    /// 给**每个**会话都发一条 UPSERT、再拼一条 `NOT IN (全部 id)` 的话，
    /// 会话一多就是每 2 秒白写一遍。
    ///
    /// 分两步（`plan` + `write`）：调用方拿着会话的读锁时只做 `plan`（比对 + 序列化），
    /// 放开锁再 `write`。写盘（事务 + fsync，手机闪存上可能几十毫秒）期间回合照样能
    /// 往会话里追加 —— 不然每 2 秒回合就要等一次盘。
    pub fn sync(&self, store: &SessionStore) -> Result<()> {
        match self.plan(store)? {
            Some(p) => self.write(p),
            None => Ok(()),
        }
    }

    /// 算出这一次要写什么（不碰盘）。没什么要写的是 `None`。
    pub fn plan(&self, store: &SessionStore) -> Result<Option<SyncPlan>> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;

        // 空会话不落盘（也把它上次可能写进去的旧行清掉，见下面的 gone）：
        // 「新对话」点了没说话、或 `/api/reset` 清空过，重启后不该又冒出来。
        let keep: Vec<&ChatSession> = store.sessions.iter().filter(|s| s.has_content()).collect();
        let gone: Vec<String> = g
            .saved
            .keys()
            .filter(|id| !keep.iter().any(|s| &s.id == *id))
            .cloned()
            .collect();
        // 不再往库里写「当前会话」（服务端没这个概念了）。见 `load` 那段。
        let active: Option<String> = None;

        let mut sessions = Vec::new();
        for s in keep {
            let now = Saved::of(s);
            let prev = g.saved.get(&s.id);
            if prev == Some(&now) {
                continue;
            }
            // 会话被清空过（/api/reset）：消息变少了。不处理的话水位线还停在
            // 旧长度，新消息的 seq 从 0 开始会被跳过不落盘，而库里的旧消息还在 ——
            // 重启后清掉的对话又回来了。变少只可能是整个清空过，前缀也不可信，整段重写。
            //
            // 消息不在内存里的会话只可能改了会话头（改名、换 provider session），
            // 消息一条都不能动 —— 空的 `messages` 在这里会被当成「清空过」。
            let messages = if s.resident() {
                let mut from = prev.map_or(0, |x| x.len);
                let rewrite = s.messages.len() < from || prev.is_some_and(|x| x.epoch != s.epoch);
                if rewrite {
                    from = 0;
                }
                let rows = s.messages[from.min(s.messages.len())..]
                    .iter()
                    .map(serde_json::to_string)
                    .collect::<serde_json::Result<Vec<_>>>()?;
                Some(PlannedMessages {
                    rewrite,
                    from,
                    rows,
                })
            } else {
                None
            };
            sessions.push(PlannedSession {
                id: s.id.clone(),
                title: s.title.clone(),
                created_at: s.created_at,
                updated_at: s.updated_at,
                provider_session: s.provider_session.clone(),
                workdir: s.workdir.clone(),
                unread: s.unread,
                sort_at: s.sort_at,
                messages,
                saved: now,
            });
        }

        if sessions.is_empty() && gone.is_empty() && active.is_none() {
            return Ok(None);
        }
        Ok(Some(SyncPlan {
            generation: g.generation,
            sessions,
            gone,
            active,
        }))
    }

    /// 把 `plan` 算好的写进库，水位线记成**算计划那一刻**的样子（不是现在内存里的）。
    pub fn write(&self, plan: SyncPlan) -> Result<()> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        anyhow::ensure!(
            g.generation == plan.generation,
            "算计划之后库被重置过，这一份作废（下次重来）"
        );

        let tx = g.conn.transaction()?;
        for s in &plan.sessions {
            tx.execute(
                "INSERT INTO sessions(id, title, created_at, updated_at, provider_session, workdir, unread, sort_at)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(id) DO UPDATE SET
                   title = excluded.title,
                   updated_at = excluded.updated_at,
                   provider_session = excluded.provider_session,
                   workdir = excluded.workdir,
                   unread = excluded.unread,
                   sort_at = excluded.sort_at",
                params![
                    s.id,
                    s.title,
                    s.created_at as i64,
                    s.updated_at as i64,
                    s.provider_session,
                    s.workdir,
                    s.unread as i64,
                    s.sort_at as i64
                ],
            )?;
            let Some(m) = &s.messages else { continue };
            if m.rewrite {
                tx.execute("DELETE FROM messages WHERE session_id = ?1", [&s.id])?;
            }
            if !m.rows.is_empty() {
                let mut ins = tx.prepare(
                    "INSERT OR REPLACE INTO messages(session_id, seq, payload) VALUES(?1, ?2, ?3)",
                )?;
                for (i, row) in m.rows.iter().enumerate() {
                    ins.execute(params![s.id, (m.from + i) as i64, row])?;
                }
            }
        }

        // 删掉的会话（以及变空的会话），连带消息一起清
        for id in &plan.gone {
            tx.execute("DELETE FROM messages WHERE session_id = ?1", [id])?;
            tx.execute("DELETE FROM sessions WHERE id = ?1", [id])?;
        }

        if let Some(active) = &plan.active {
            tx.execute(
                "INSERT INTO meta(k, v) VALUES('active', ?1)
                 ON CONFLICT(k) DO UPDATE SET v = excluded.v",
                [active],
            )?;
        }
        tx.commit()?;

        for s in plan.sessions {
            g.saved.insert(s.id, s.saved);
        }
        for id in &plan.gone {
            g.saved.remove(id);
        }
        if let Some(active) = plan.active {
            g.saved_active = Some(active);
        }
        Ok(())
    }

    /// 读一条设置（`meta` 表）。provider 配置、访问凭据都在这里。
    pub fn get_meta(&self, k: &str) -> Result<Option<String>> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        let v = g
            .conn
            .query_row("SELECT v FROM meta WHERE k = ?1", [k], |r| {
                r.get::<_, String>(0)
            });
        match v {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 只给测试用：直接跑一条 SQL。
    ///
    /// 用来**造真的坏库**（`DROP TABLE meta` 之后 `get_meta` 返回 `Err` 而不是
    /// `Ok(None)`）—— 「读失败不能当成没有」这类保证，光靠在正常库上调用是
    /// 测不出来的。
    #[cfg(test)]
    pub fn exec_for_test(&self, sql: &str) -> Result<()> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        g.conn.execute_batch(sql)?;
        Ok(())
    }

    /// 只给测试用：跑一条返回单值单列的查询。
    #[cfg(test)]
    pub fn query_for_test(&self, sql: &str) -> Result<Option<String>> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        let v = g.conn.query_row(sql, [], |r| r.get::<_, String>(0));
        match v {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// 删一条设置。
    pub fn delete_meta(&self, k: &str) -> Result<()> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        g.conn.execute("DELETE FROM meta WHERE k = ?1", [k])?;
        Ok(())
    }

    /// 写一条设置。单条 UPSERT，原子的。
    pub fn set_meta(&self, k: &str, v: &str) -> Result<()> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        g.conn.execute(
            "INSERT INTO meta(k, v) VALUES(?1, ?2) ON CONFLICT(k) DO UPDATE SET v = excluded.v",
            [k, v],
        )?;
        Ok(())
    }

    fn with<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T> {
        let g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        Ok(f(&g.conn)?)
    }

    // —— 配置（按列存，见 SCHEMA）——

    pub fn llm(&self) -> Result<Option<LlmConfig>> {
        self.with(|c| {
            let r = c.query_row(
                "SELECT name, base_url, model, api_key, supports_images, supports_files, api_style, reasoning_effort FROM llm WHERE id = 1",
                [],
                |r| {
                    Ok(LlmConfig {
                        name: r.get(0)?,
                        base_url: r.get(1)?,
                        model: r.get(2)?,
                        api_key: r.get(3)?,
                        supports_images: r.get(4)?,
                        supports_files: r.get(5)?,
                        api_style: crate::llm::ApiStyle::parse(&r.get::<_, String>(6)?),
                        reasoning_effort: r.get(7)?,
                    })
                },
            );
            match r {
                Ok(v) => Ok(Some(v)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    pub fn set_llm(&self, l: Option<&LlmConfig>) -> Result<()> {
        self.with(|c| match l {
            None => c.execute("DELETE FROM llm", []).map(|_| ()),
            Some(l) => c
                .execute(
                    "INSERT OR REPLACE INTO llm(id, name, base_url, model, api_key, supports_images, supports_files, api_style, reasoning_effort) VALUES(1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    params![
                        l.name,
                        l.base_url,
                        l.model,
                        l.api_key,
                        l.supports_images,
                        l.supports_files,
                        l.api_style.as_str(),
                        l.reasoning_effort
                    ],
                )
                .map(|_| ()),
        })
    }

    pub fn providers(&self) -> Result<crate::providers::Store> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, api_key, base_url FROM providers")?;
            let rows = st.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    crate::providers::Creds {
                        api_key: r.get(1)?,
                        base_url: r.get(2)?,
                    },
                ))
            })?;
            rows.collect()
        })
    }

    /// 存 / 删一家的 Key（`None` = 删）。
    pub fn set_provider(&self, id: &str, creds: Option<&crate::providers::Creds>) -> Result<()> {
        self.with(|c| match creds {
            None => c
                .execute("DELETE FROM providers WHERE id = ?1", [id])
                .map(|_| ()),
            Some(k) => c
                .execute(
                    "INSERT OR REPLACE INTO providers(id, api_key, base_url) VALUES(?1, ?2, ?3)",
                    params![id, k.api_key, k.base_url],
                )
                .map(|_| ()),
        })
    }

    pub fn mcp_servers(&self) -> Result<Vec<crate::mcp::Server>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT name, url, headers FROM mcp_servers ORDER BY name")?;
            let rows = st.query_map([], |r| {
                let headers: String = r.get(2)?;
                Ok(crate::mcp::Server {
                    name: r.get(0)?,
                    url: r.get(1)?,
                    headers: serde_json::from_str(&headers).unwrap_or_default(),
                })
            })?;
            rows.collect()
        })
    }

    /// 每家服务商选的协议：(服务商 id, auto | responses | chat)。
    pub fn api_styles(&self) -> Result<Vec<(String, String)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT id, api_style FROM provider_api_style")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        })
    }

    /// 存 / 删（`None` = 回到预设的）一家的协议。
    pub fn set_api_style(&self, id: &str, style: Option<&str>) -> Result<()> {
        self.with(|c| match style {
            None => c
                .execute("DELETE FROM provider_api_style WHERE id = ?1", [id])
                .map(|_| ()),
            Some(s) => c
                .execute(
                    "INSERT OR REPLACE INTO provider_api_style(id, api_style) VALUES(?1, ?2)",
                    [id, s],
                )
                .map(|_| ()),
        })
    }

    /// 停用名单：(kind, name)。
    pub fn disabled(&self) -> Result<Vec<(String, String)>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT kind, name FROM disabled")?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect()
        })
    }

    pub fn set_disabled(&self, kind: &str, name: &str, disabled: bool) -> Result<()> {
        self.with(|c| {
            if disabled {
                c.execute(
                    "INSERT OR IGNORE INTO disabled(kind, name) VALUES(?1, ?2)",
                    [kind, name],
                )
            } else {
                c.execute(
                    "DELETE FROM disabled WHERE kind = ?1 AND name = ?2",
                    [kind, name],
                )
            }
            .map(|_| ())
        })
    }

    /// 存 / 删一个 MCP 服务（`None` = 删）。
    pub fn set_mcp_server(&self, name: &str, srv: Option<&crate::mcp::Server>) -> Result<()> {
        self.with(|c| match srv {
            None => c
                .execute("DELETE FROM mcp_servers WHERE name = ?1", [name])
                .map(|_| ()),
            Some(s) => c
                .execute(
                    "INSERT OR REPLACE INTO mcp_servers(name, url, headers) VALUES(?1, ?2, ?3)",
                    params![
                        s.name,
                        s.url,
                        serde_json::to_string(&s.headers).unwrap_or_else(|_| "{}".into())
                    ],
                )
                .map(|_| ()),
        })
    }

    /// 收藏的页面，最近收的在前。
    pub fn favorites(&self) -> Result<Vec<Favorite>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT path, title, created_at FROM favorites ORDER BY created_at DESC, path",
            )?;
            let rows = st.query_map([], |r| {
                Ok(Favorite {
                    path: r.get(0)?,
                    title: r.get(1)?,
                    // SQLite 里是 INTEGER；rusqlite 不给 u64 实现 FromSql（见会话那几个同理）
                    created_at: r.get::<_, i64>(2)? as u64,
                })
            })?;
            rows.collect()
        })
    }

    /// 收藏 / 取消收藏（`None` = 取消）。
    ///
    /// 同一个 path 再收一次只更新标题（比如页面改名了再点一次星），**不动**
    /// `created_at` —— 否则抽屉里那一行会莫名其妙跳到最上面。
    pub fn set_favorite(&self, path: &str, title: Option<&str>) -> Result<()> {
        self.with(|c| match title {
            None => c
                .execute("DELETE FROM favorites WHERE path = ?1", [path])
                .map(|_| ()),
            Some(t) => c
                .execute(
                    "INSERT INTO favorites(path, title, created_at) VALUES(?1, ?2, ?3)
                     ON CONFLICT(path) DO UPDATE SET title = excluded.title",
                    params![path, t, crate::agent::now_ms() as i64],
                )
                .map(|_| ()),
        })
    }

    pub fn responses_unsupported(&self) -> Result<Vec<String>> {
        self.with(|c| {
            let mut st = c.prepare("SELECT endpoint FROM responses_unsupported")?;
            let rows = st.query_map([], |r| r.get(0))?;
            rows.collect()
        })
    }

    pub fn add_responses_unsupported(&self, endpoint: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR IGNORE INTO responses_unsupported(endpoint) VALUES(?1)",
                [endpoint],
            )
            .map(|_| ())
        })
    }

    pub fn machines(&self) -> Result<Vec<crate::machines::Machine>> {
        self.with(|c| {
            let mut st = c.prepare(
                "SELECT id, name, token, fingerprint, relay_addr, relay_key, lan FROM machines ORDER BY rowid",
            )?;
            let rows = st.query_map([], |r| {
                let addr: Option<String> = r.get(4)?;
                let key: Option<String> = r.get(5)?;
                Ok(crate::machines::Machine {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    token: r.get(2)?,
                    fingerprint: r.get(3)?,
                    relay: addr
                        .zip(key)
                        .map(|(addr, key)| crate::state::RelayAddr { addr, key }),
                    lan: r.get(6)?,
                })
            })?;
            rows.collect()
        })
    }

    pub fn put_machine(&self, m: &crate::machines::Machine) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO machines(id, name, token, fingerprint, relay_addr, relay_key, lan) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET name = excluded.name, token = excluded.token, fingerprint = excluded.fingerprint,
                   relay_addr = excluded.relay_addr, relay_key = excluded.relay_key, lan = excluded.lan",
                params![
                    m.id,
                    m.name,
                    m.token,
                    m.fingerprint,
                    m.relay.as_ref().map(|r| &r.addr),
                    m.relay.as_ref().map(|r| &r.key),
                    m.lan
                ],
            )
            .map(|_| ())
        })
    }

    pub fn delete_machine(&self, id: &str) -> Result<()> {
        self.with(|c| {
            c.execute("DELETE FROM machines WHERE id = ?1", [id])
                .map(|_| ())
        })
    }

    pub fn relay(&self) -> Result<Option<crate::state::RelayAddr>> {
        self.with(|c| {
            let r = c.query_row("SELECT addr, key FROM relay WHERE id = 1", [], |r| {
                Ok(crate::state::RelayAddr {
                    addr: r.get(0)?,
                    key: r.get(1)?,
                })
            });
            match r {
                Ok(v) => Ok(Some(v)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    pub fn set_relay(&self, r: &crate::state::RelayAddr) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO relay(id, addr, key) VALUES(1, ?1, ?2)",
                [&r.addr, &r.key],
            )
            .map(|_| ())
        })
    }

    // —— 用量（见 SCHEMA 里 `usage` 那张表）——

    pub fn add_usage(&self, r: &UsageRow) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO usage(session_id, at, provider, model, input, output, cached, cache_write, reasoning, finish, ms)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    r.session_id,
                    r.at as i64,
                    r.provider,
                    r.model,
                    r.input,
                    r.output,
                    r.cached,
                    r.cache_write,
                    r.reasoning,
                    r.finish,
                    r.ms as i64
                ],
            )
            .map(|_| ())
        })
    }

    /// 这个会话（上次清空之后）的用量：累计 + 最近那一次。一次都没有是 `None`。
    pub fn session_usage(&self, sid: &str) -> Result<Option<crate::state::UsageStats>> {
        self.with(|c| {
            #[allow(clippy::type_complexity)]
            let (calls, input, uncached, output, cache_read, cache_write, reasoning, reported): (
                i64,
                i64,
                i64,
                i64,
                i64,
                i64,
                i64,
                i64,
            ) = c.query_row(
                // 最后一列：报了缓存字段（`cached` 不是 NULL）的那些调用的输入 ——
                // 累计命中率的分母，见 `openai::cache_hit_ratio`
                "SELECT COUNT(*), COALESCE(SUM(input), 0),
                        COALESCE(SUM(input - COALESCE(cached, 0) - COALESCE(cache_write, 0)), 0),
                        COALESCE(SUM(output), 0), COALESCE(SUM(cached), 0),
                        COALESCE(SUM(cache_write), 0), COALESCE(SUM(reasoning), 0),
                        COALESCE(SUM(CASE WHEN cached IS NOT NULL THEN input END), 0)
                 FROM usage WHERE session_id = ?1 AND cleared = 0",
                [sid],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                        r.get(7)?,
                    ))
                },
            )?;
            if calls == 0 {
                return Ok(None);
            }
            // 最近那次：从存下来的桶重建 UsageView（命中率的算法只有那一处）
            let last = c.query_row(
                "SELECT input, output, cached, cache_write, reasoning FROM usage
                 WHERE session_id = ?1 AND cleared = 0 ORDER BY id DESC LIMIT 1",
                [sid],
                |r| {
                    let input: u32 = r.get(0)?;
                    let output: u32 = r.get(1)?;
                    let cached: Option<u32> = r.get(2)?;
                    let cache_write: Option<u32> = r.get(3)?;
                    let reasoning: Option<u32> = r.get(4)?;
                    Ok(crate::openai::UsageView::from_buckets(
                        input,
                        cached.unwrap_or(0),
                        cache_write.unwrap_or(0),
                        output,
                        reasoning.unwrap_or(0),
                        cached.is_some(),
                    ))
                },
            )?;
            Ok(Some(crate::state::UsageStats {
                last: Some(last),
                input: input as u64,
                uncached_input: uncached as u64,
                cache_read: cache_read as u64,
                cache_write: cache_write as u64,
                output: output as u64,
                reasoning: reasoning as u64,
                calls: calls as u64,
                cache_reported_input: reported as u64,
                cache_hit_ratio: crate::openai::cache_hit_ratio(cache_read as u64, reported as u64),
            }))
        })
    }

    /// 用量汇总（设置页「用量」）：全部历史（包括清空过、删掉的会话 —— 行一直留着）。
    ///
    /// `by_day` 是最近 `days` 天、按本地日期分组（最新在前）；`by_model` 是全部历史按
    /// 服务商 + 模型分组（用得多的在前）。一行：`(键, 次数, 输入, 缓存读, 输出)`，
    /// 输入含缓存（和 `usage.input` 同一个口径）。
    pub fn usage_summary(&self, days: u32) -> Result<UsageSummary> {
        type Row = (String, i64, i64, i64, i64);
        let since_ms = crate::agent::now_ms().saturating_sub(u64::from(days) * 86_400_000) as i64;
        self.with(|c| {
            let collect = |sql: &str, p: &[&dyn rusqlite::ToSql]| -> rusqlite::Result<Vec<Row>> {
                let mut st = c.prepare(sql)?;
                let rows = st.query_map(p, |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                rows.collect()
            };
            let by_day = collect(
                "SELECT date(at / 1000, 'unixepoch', 'localtime') AS d, COUNT(*), SUM(input),
                        COALESCE(SUM(cached), 0), SUM(output)
                 FROM usage WHERE at >= ?1 GROUP BY d ORDER BY d DESC",
                &[&since_ms],
            )?;
            let by_model = collect(
                "SELECT provider || ' / ' || model AS m, COUNT(*), SUM(input),
                        COALESCE(SUM(cached), 0), SUM(output)
                 FROM usage GROUP BY m ORDER BY SUM(input) + SUM(output) DESC",
                &[],
            )?;
            Ok(UsageSummary { by_day, by_model })
        })
    }

    /// 会话清空了：它之前的用量不再算进「当前上下文」（行留着，见 SCHEMA）。
    pub fn clear_usage(&self, sid: &str) -> Result<()> {
        self.with(|c| {
            c.execute(
                "UPDATE usage SET cleared = 1 WHERE session_id = ?1 AND cleared = 0",
                [sid],
            )
            .map(|_| ())
        })
    }

    /// 缓存的响应，和抓取时刻（秒）。
    pub fn cached(&self, url: &str) -> Result<Option<(String, u64)>> {
        self.with(|c| {
            let r = c.query_row(
                "SELECT body, fetched_at FROM http_cache WHERE url = ?1",
                [url],
                |r| Ok((r.get(0)?, r.get::<_, i64>(1)? as u64)),
            );
            match r {
                Ok(v) => Ok(Some(v)),
                Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
                Err(e) => Err(e),
            }
        })
    }

    pub fn put_cached(&self, url: &str, body: &str, fetched_at: u64) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO http_cache(url, body, fetched_at) VALUES(?1, ?2, ?3)",
                params![url, body, fetched_at as i64],
            )
            .map(|_| ())
        })
    }

    fn row_to_schedule(r: &rusqlite::Row<'_>) -> rusqlite::Result<ScheduleRow> {
        Ok(ScheduleRow {
            id: r.get(0)?,
            name: r.get(1)?,
            prompt: r.get(2)?,
            kind: r.get(3)?,
            spec: r.get(4)?,
            session_mode: r.get(5)?,
            session_id: r.get(6)?,
            condition_cmd: r.get(7)?,
            auto_delete: r.get::<_, i64>(8)? != 0,
            enabled: r.get::<_, i64>(9)? != 0,
            created_at: r.get::<_, i64>(10)?.max(0) as u64,
            updated_at: r.get::<_, i64>(11)?.max(0) as u64,
            next_run_ms: r.get::<_, Option<i64>>(12)?.map(|v| v.max(0) as u64),
            last_run_ms: r.get::<_, Option<i64>>(13)?.map(|v| v.max(0) as u64),
            last_status: r.get(14)?,
            last_error: r.get(15)?,
            run_count: r.get::<_, i64>(16)?.max(0) as u64,
        })
    }

    /// 列出全部定时任务（按创建时间倒序）。
    pub fn schedules(&self) -> Result<Vec<ScheduleRow>> {
        self.with(|c| {
            let mut stmt = c.prepare(
                "SELECT id, name, prompt, kind, spec, session_mode, session_id, condition_cmd,
                        auto_delete, enabled, created_at, updated_at, next_run_ms, last_run_ms,
                        last_status, last_error, run_count
                 FROM schedules ORDER BY created_at DESC",
            )?;
            let rows = stmt
                .query_map([], Self::row_to_schedule)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// 按 ID 读取单条定时任务。
    pub fn get_schedule(&self, id: &str) -> Result<Option<ScheduleRow>> {
        use rusqlite::OptionalExtension;
        self.with(|c| {
            c.query_row(
                "SELECT id, name, prompt, kind, spec, session_mode, session_id, condition_cmd,
                        auto_delete, enabled, created_at, updated_at, next_run_ms, last_run_ms,
                        last_status, last_error, run_count
                 FROM schedules WHERE id = ?1",
                params![id],
                Self::row_to_schedule,
            )
            .optional()
        })
    }

    /// 新增或更新一条定时任务。
    pub fn put_schedule(&self, s: &ScheduleRow) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT OR REPLACE INTO schedules(
                   id, name, prompt, kind, spec, session_mode, session_id, condition_cmd,
                   auto_delete, enabled, created_at, updated_at, next_run_ms, last_run_ms,
                   last_status, last_error, run_count
                 ) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17)",
                params![
                    s.id,
                    s.name,
                    s.prompt,
                    s.kind,
                    s.spec,
                    s.session_mode,
                    s.session_id,
                    s.condition_cmd,
                    if s.auto_delete { 1i64 } else { 0i64 },
                    if s.enabled { 1i64 } else { 0i64 },
                    s.created_at as i64,
                    s.updated_at as i64,
                    s.next_run_ms.map(|v| v as i64),
                    s.last_run_ms.map(|v| v as i64),
                    s.last_status,
                    s.last_error,
                    s.run_count as i64,
                ],
            )
            .map(|_| ())
        })
    }

    /// 删除一条定时任务，返回是否确实删除了行。
    pub fn delete_schedule(&self, id: &str) -> Result<bool> {
        self.with(|c| {
            let n = c.execute("DELETE FROM schedules WHERE id = ?1", params![id])?;
            Ok(n > 0)
        })
    }

    /// 列出记忆行（`include_deleted = false` 只返回未删除的有效记忆）。
    pub fn list_memories(&self, include_deleted: bool) -> Result<Vec<MemoryRow>> {
        self.with(|c| {
            let sql = if include_deleted {
                "SELECT id, topic, content, pinned, created_at, updated_at, deleted_at
                 FROM memories
                 ORDER BY pinned DESC, updated_at DESC, id ASC"
            } else {
                "SELECT id, topic, content, pinned, created_at, updated_at, deleted_at
                 FROM memories
                 WHERE deleted_at IS NULL
                 ORDER BY pinned DESC, updated_at DESC, id ASC"
            };
            let mut stmt = c.prepare(sql)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok(MemoryRow {
                        id: r.get(0)?,
                        topic: r.get(1)?,
                        content: r.get(2)?,
                        pinned: r.get::<_, i64>(3)? != 0,
                        created_at: r.get::<_, i64>(4)?.max(0) as u64,
                        updated_at: r.get::<_, i64>(5)?.max(0) as u64,
                        deleted_at: r.get::<_, Option<i64>>(6)?.map(|v| v.max(0) as u64),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
    }

    /// 写入或覆盖单条记忆（按 `id` 主键）。
    pub fn upsert_memory(&self, row: &MemoryRow) -> Result<()> {
        self.with(|c| {
            c.execute(
                "INSERT INTO memories (id, topic, content, pinned, created_at, updated_at, deleted_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(id) DO UPDATE SET
                   topic = excluded.topic,
                   content = excluded.content,
                   pinned = excluded.pinned,
                   created_at = MIN(memories.created_at, excluded.created_at),
                   updated_at = excluded.updated_at,
                   deleted_at = excluded.deleted_at",
                params![
                    row.id,
                    row.topic,
                    row.content,
                    i64::from(row.pinned),
                    row.created_at as i64,
                    row.updated_at as i64,
                    row.deleted_at.map(|v| v as i64),
                ],
            )?;
            Ok(())
        })
    }

    /// 按 LWW（`updated_at` 谁新谁赢；同时刻删除墓碑优先）合并远端同步来的记忆，返回本端采纳的条数。
    pub fn merge_memories(&self, incoming: &[MemoryRow]) -> Result<usize> {
        if incoming.is_empty() {
            return Ok(0);
        }
        self.with(|c| {
            let tx = c.unchecked_transaction()?;
            let mut applied = 0usize;
            for row in incoming {
                if row.id.trim().is_empty() || row.topic.trim().is_empty() {
                    continue;
                }
                let existing: Option<(i64, Option<i64>)> = tx
                    .query_row(
                        "SELECT updated_at, deleted_at FROM memories WHERE id = ?1",
                        params![row.id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok();
                let should_apply = match existing {
                    None => true,
                    Some((cur_upd, cur_del)) => {
                        let inc_upd = row.updated_at as i64;
                        inc_upd > cur_upd
                            || (inc_upd == cur_upd && row.deleted_at.is_some() && cur_del.is_none())
                    }
                };
                if should_apply {
                    tx.execute(
                        "INSERT INTO memories (id, topic, content, pinned, created_at, updated_at, deleted_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                         ON CONFLICT(id) DO UPDATE SET
                           topic = excluded.topic,
                           content = excluded.content,
                           pinned = excluded.pinned,
                           created_at = MIN(memories.created_at, excluded.created_at),
                           updated_at = excluded.updated_at,
                           deleted_at = excluded.deleted_at",
                        params![
                            row.id,
                            row.topic,
                            row.content,
                            i64::from(row.pinned),
                            row.created_at as i64,
                            row.updated_at as i64,
                            row.deleted_at.map(|v| v as i64),
                        ],
                    )?;
                    applied += 1;
                }
            }
            tx.commit()?;
            Ok(applied)
        })
    }

    /// 清空全部会话（`/api/reset` 之外的重置用）
    ///
    /// 只清会话：`meta` 里还有 provider 配置和访问凭据，不能跟着没了。
    pub fn wipe(&self) -> Result<()> {
        let mut g = self
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("db 锁坏了"))?;
        g.conn.execute_batch(
            "DELETE FROM sessions; DELETE FROM messages; DELETE FROM meta WHERE k = 'active';",
        )?;
        g.generation += 1;
        g.saved.clear();
        g.saved_active = None;
        Ok(())
    }
}

// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 增量落盘：只改了标题（重命名不动 updated_at）也得写进去；
    /// 删掉的会话要从库里清掉；清会话不能把 meta 里的配置一起清了。
    #[test]
    fn incremental_sync_catches_renames_deletes_and_keeps_settings() {
        let db = Db::in_memory().unwrap();
        db.set_meta("llm", "{}").unwrap();
        let mut st = store_with(2, 3);
        db.sync(&st).unwrap();

        let (a, b) = (st.sessions[0].id.clone(), st.sessions[1].id.clone());
        st.get_mut(&a).unwrap().title = "改过的名字".into();
        st.delete(&b);
        db.sync(&st).unwrap();

        let back = db.load().unwrap();
        assert_eq!(back.sessions.len(), 1);
        assert_eq!(back.sessions[0].title, "改过的名字");

        db.wipe().unwrap();
        assert!(db.load().unwrap().sessions.is_empty());
        assert_eq!(
            db.get_meta("llm").unwrap().as_deref(),
            Some("{}"),
            "provider 配置不该跟着会话一起清掉"
        );
    }

    fn msg_user(t: &str) -> ChatMessage {
        ChatMessage::user(t)
    }

    fn store_with(n_sessions: usize, msgs: usize) -> SessionStore {
        let mut st = SessionStore::default();
        for i in 0..n_sessions {
            let id = st.create();
            let s = st.sessions.iter_mut().find(|s| s.id == id).unwrap();
            s.title = format!("会话{i}");
            for j in 0..msgs {
                s.messages.push(msg_user(&format!("第{j}条")));
            }
        }
        st
    }

    #[test]
    fn round_trips_sessions_and_messages() {
        let db = Db::in_memory().unwrap();
        let st = store_with(2, 3);
        db.sync(&st).unwrap();

        let back = db.load().unwrap();
        assert_eq!(back.sessions.len(), 2);
        // 不再有「当前会话」：读回来的就是纯会话列表（见 `SessionStore` 的注释）
        let s0 = back.sessions.iter().find(|s| s.title == "会话0").unwrap();
        assert_eq!(db.load_messages(&s0.id).unwrap().len(), 3);
    }

    /// 消息不在内存里的会话只能改会话头：改名要落盘，消息一条都不能动
    /// （空的 `messages` 绝不能被当成「清空过」）。
    #[test]
    fn syncing_an_evicted_session_never_touches_its_messages() {
        let db = Db::in_memory().unwrap();
        let mut st = store_with(2, 3);
        db.sync(&st).unwrap();

        let id = st.sessions[0].id.clone();
        st.sessions[0].evict();
        assert!(db.is_synced(&st.sessions[0]), "放掉消息不算改动");
        st.sessions[0].title = "改名".into();
        st.sessions[0].rotate_provider_session();
        assert!(!db.is_synced(&st.sessions[0]));
        db.sync(&st).unwrap();

        assert_eq!(db.load_messages(&id).unwrap().len(), 3);
        let back = db.load().unwrap();
        assert_eq!(back.get(&id).unwrap().title, "改名");
    }

    #[test]
    fn clearing_a_session_does_not_resurrect_or_drop_messages() {
        let db = Db::in_memory().unwrap();
        let mut st = store_with(1, 3);
        db.sync(&st).unwrap();

        st.sessions[0].messages.clear();
        st.sessions[0].messages.push(msg_user("清空后第一条"));
        db.sync(&st).unwrap();

        let back = db.load().unwrap();
        // `load()` 只回会话头 + 摘要，**不预读任何一条会话的消息**（以前会把
        // 「活动会话」读进来；现在没有「活动会话」了 —— 谁被打开谁再按需读）。
        assert_eq!(
            back.sessions[0].message_count(),
            1,
            "摘要里的条数得是清空后的 1"
        );
        let msgs = db.load_messages(&back.sessions[0].id).unwrap();
        assert_eq!(msgs.len(), 1, "旧消息不该回来");
        match &msgs[0] {
            ChatMessage::User { text: t, .. } => assert_eq!(t, "清空后第一条"),
            _ => panic!("类型不对"),
        }
    }

    #[test]
    fn deleted_sessions_are_removed_from_disk_too() {
        let db = Db::in_memory().unwrap();
        let mut st = store_with(3, 1);
        db.sync(&st).unwrap();
        assert_eq!(db.load().unwrap().sessions.len(), 3);

        let victim = st.sessions[1].id.clone();
        st.delete(&victim);
        db.sync(&st).unwrap();

        let back = db.load().unwrap();
        assert_eq!(back.sessions.len(), 2);
        assert!(!back.sessions.iter().any(|s| s.id == victim));
    }

    #[test]
    fn schedule_crud_round_trip() {
        let db = Db::in_memory().unwrap();
        let row = ScheduleRow {
            id: "sch_test_1".into(),
            name: "早报".into(),
            prompt: "汇报今日日程".into(),
            kind: "daily".into(),
            spec: "09:00".into(),
            session_mode: "reuse".into(),
            session_id: Some("sid_1".into()),
            condition_cmd: Some("test -f /tmp/ready".into()),
            auto_delete: true,
            enabled: true,
            created_at: 1000,
            updated_at: 1000,
            next_run_ms: Some(2000),
            last_run_ms: None,
            last_status: None,
            last_error: None,
            run_count: 0,
        };
        db.put_schedule(&row).unwrap();
        assert_eq!(db.get_schedule("sch_test_1").unwrap(), Some(row.clone()));
        assert_eq!(db.schedules().unwrap(), vec![row]);
        assert!(db.delete_schedule("sch_test_1").unwrap());
        assert!(!db.delete_schedule("sch_test_1").unwrap());
        assert!(db.schedules().unwrap().is_empty());
    }

    #[test]
    fn schedule_condition_cmd_migrates_old_schema() {
        let dir = std::env::temp_dir().join(format!("agent-db-sch-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.db");

        {
            // 模拟老库：schedules 表没有 condition_cmd 和 auto_delete 列
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schedules (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    prompt TEXT NOT NULL,
                    kind TEXT NOT NULL,
                    spec TEXT NOT NULL,
                    session_mode TEXT NOT NULL,
                    session_id TEXT,
                    enabled INTEGER NOT NULL DEFAULT 1,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    next_run_ms INTEGER,
                    last_run_ms INTEGER,
                    last_status TEXT,
                    last_error TEXT,
                    run_count INTEGER NOT NULL DEFAULT 0
                );
                INSERT INTO schedules(id, name, prompt, kind, spec, session_mode, session_id, enabled, created_at, updated_at, run_count)
                VALUES('sch_old', '旧任务', '检查', 'interval', '5m', 'new', NULL, 1, 100, 100, 0);",
            )
            .unwrap();
        }

        let db = Db::open(&path).unwrap();
        let mut row = db.get_schedule("sch_old").unwrap().expect("应读出老任务");
        assert_eq!(row.condition_cmd, None);
        assert!(!row.auto_delete);

        row.condition_cmd = Some("exit 0".into());
        row.auto_delete = true;
        db.put_schedule(&row).unwrap();
        let back = db.get_schedule("sch_old").unwrap().unwrap();
        assert_eq!(back.condition_cmd.as_deref(), Some("exit 0"));
        assert!(back.auto_delete);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_unread_persists_and_migrates_old_schema() {
        let dir = std::env::temp_dir().join(format!("agent-db-unread-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.db");

        // 模拟老库：sessions 表没有 unread 列
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    provider_session TEXT NOT NULL,
                    workdir TEXT
                );
                CREATE TABLE messages (
                    session_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    payload TEXT NOT NULL,
                    PRIMARY KEY (session_id, seq)
                ) WITHOUT ROWID;
                INSERT INTO sessions(id, title, created_at, updated_at, provider_session, workdir)
                VALUES('old-1', '旧会话', 100, 200, 'ps-old', NULL);
                INSERT INTO messages(session_id, seq, payload)
                VALUES('old-1', 0, '{\"User\":\"hello\"}');",
            )
            .unwrap();
        }

        // 打开后自动补 unread 列，老会话默认已读
        let db = Db::open(&path).unwrap();
        let mut store = db.load().unwrap();
        assert_eq!(store.sessions.len(), 1);
        assert!(!store.sessions[0].unread);

        // 标未读落盘，再打开仍是未读
        store.sessions[0].unread = true;
        let plan = db.plan(&store).unwrap().expect("unread 变更应产生落盘计划");
        db.write(plan).unwrap();
        let store2 = Db::open(&path).unwrap().load().unwrap();
        assert!(store2.sessions[0].unread);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_sort_at_persists_and_migrates_from_created_at() {
        let dir = std::env::temp_dir().join(format!("agent-db-sort-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.db");

        // 模拟老库：sessions 表没有 sort_at 列
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                r#"CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    provider_session TEXT NOT NULL,
                    workdir TEXT,
                    unread INTEGER NOT NULL DEFAULT 0
                );
                CREATE TABLE messages (
                    session_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    payload TEXT NOT NULL,
                    PRIMARY KEY (session_id, seq)
                ) WITHOUT ROWID;
                INSERT INTO sessions(id, title, created_at, updated_at, provider_session, workdir, unread)
                VALUES('old-1', '旧会话', 12345, 99999, 'ps-old', NULL, 0);
                INSERT INTO messages(session_id, seq, payload)
                VALUES('old-1', 0, '{\"User\":\"hello\"}');"#,
            )
            .unwrap();
        }

        // 打开后自动补 sort_at 列，用 created_at 播种（老会话顺序不变）
        let db = Db::open(&path).unwrap();
        let mut store = db.load().unwrap();
        assert_eq!(store.sessions[0].sort_at, 12345);

        // 改 sort_at 并落盘，再打开应保留
        store.sessions[0].sort_at = 777;
        let plan = db
            .plan(&store)
            .unwrap()
            .expect("sort_at 变更应产生落盘计划");
        db.write(plan).unwrap();
        let back = Db::open(&path).unwrap().load().unwrap();
        assert_eq!(back.sessions[0].sort_at, 777);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn session_workdir_persists_and_migrates_old_schema() {
        let dir = std::env::temp_dir().join(format!("agent-db-wd-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.db");

        // 模拟老库：sessions 表没有 workdir 列
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY,
                    title TEXT NOT NULL,
                    created_at INTEGER NOT NULL,
                    updated_at INTEGER NOT NULL,
                    provider_session TEXT NOT NULL
                );
                CREATE TABLE messages (
                    session_id TEXT NOT NULL,
                    seq INTEGER NOT NULL,
                    payload TEXT NOT NULL,
                    PRIMARY KEY (session_id, seq)
                ) WITHOUT ROWID;
                INSERT INTO sessions(id, title, created_at, updated_at, provider_session)
                VALUES('old-1', '旧会话', 100, 200, 'ps-old');
                INSERT INTO messages(session_id, seq, payload)
                VALUES('old-1', 0, '{\"User\":\"hello\"}');",
            )
            .unwrap();
        }

        // 重新打开应自动补齐 workdir 列，老会话 workdir 为 None
        let db = Db::open(&path).unwrap();
        let mut store = db.load().unwrap();
        assert_eq!(store.sessions.len(), 1);
        assert_eq!(store.sessions[0].id, "old-1");
        assert_eq!(store.sessions[0].workdir, None);

        // 修改 workdir 并落盘，再重新打开应保留
        store.sessions[0].workdir = Some("/tmp/proj-a".into());
        let plan = db
            .plan(&store)
            .unwrap()
            .expect("workdir 变更应产生落盘计划");
        db.write(plan).unwrap();

        let db2 = Db::open(&path).unwrap();
        let store2 = db2.load().unwrap();
        assert_eq!(store2.sessions[0].workdir.as_deref(), Some("/tmp/proj-a"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
