//! 回合的实时状态：通知栏那一行的内容。
//!
//! 为什么要有它：手机撂在桌上时，人唯一看得见的就是通知栏那一行 —— 只说
//! 「正在处理」不够，得说做到哪一步了（在跑哪条命令 / 在想 / 在写什么）。这些
//! 东西在 agent loop 里全是现成的，只需同时送到通知栏和前端（WebView），
//! 不能只发一边。
//!
//! 形状照抄 OpenMinis（`SessionActivityTracker` + `AgentNotificationContent`）：
//! 那边有一个 tracker 对象当**唯一事实来源**，前台服务订阅它、就地把通知改一遍。
//! 我们的状态在 Rust 里，所以事实来源留在这边：agent loop 在值得看一眼的时刻推一
//! 份快照到**总线**上（`Event::Turn`，见 `state.rs`：前端走 `/api/ws`，手机壳
//! 走 `/api/turns/stream`），订阅者只管画。这样「什么算一个阶段」「细节取哪一行」这些
//! 判断都留在能写测试的地方（见文件末尾）。
//!
//! **频度是这里最要紧的一件事**：正文是逐块流过来的（一条长回复几千块），每块都过
//! 一遍 FFI + 刷一次通知是白费 —— 流式的更新按 [STREAM_INTERVAL] 攒着发，阶段切换
//! （开始想 / 开始跑工具 / 工具结束 / 回合结束）立刻发。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::state::AppState;
use crate::text;

/// 流式正文最快多久推一次。
///
/// 0.5s：一串汉字一秒钟变两次已经比人眼快了，而通知栏刷新是要钱的
/// （`NotificationManager.notify` 是一次 binder 往返）。
/// 阶段切换不受它限制 —— 那些是「有事发生了」，不是「内容又多了几个字」。
const STREAM_INTERVAL: Duration = Duration::from_millis(500);

/// 细节最多显示多少个字符。通知栏就一行，长了也是被系统截断 —— 但**过边界的东西
/// 必须是有界的**：没必要把一屏的正文推给壳。
const DETAIL_MAX: usize = 80;

/// 从正文里取「最后一行」时最多往回看多少字符。
///
/// 不扫全文：模型可能刚写完一个几千行的文件，而我们要的只是它此刻写在哪儿。
const TAIL_SCAN: usize = 2048;

/// 抠工具参数时最多看开头多少字符（和前端 `summarize` 的 `SUMMARY_SCAN` 同口径）。
///
/// 只看开头：这一行要的是命令 / 路径这种排在前面的短字段，而 `edit` 的参数里
/// 跟着一整份文件内容（几十 KB）。
const ARGS_SCAN: usize = 2048;

/// 一个回合此刻处在哪个阶段。序列化成小写名字（`thinking` …），这是**跨语言约定**：
/// 壳的 `Phase.of()` 按它解析、按它挑默认文案（见壳里的 `strings.xml`）。
///
/// 和 OpenMinis 的 `AgentPhase` 一一对应（COMPLETED/TOOL/THINKING/GENERATING/IDLE）——
/// 少一个 IDLE：我们这边没有「服务活着但什么都没跑」的状态（回合结束就停服务，
/// 见 `AgentForegroundService`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    /// 模型在输出思考，还没有可见正文
    Thinking,
    /// 可见正文正在流
    Streaming,
    /// 一个工具在跑
    Tool,
    /// 回合结束了（通知栏上停住的那一条）
    Done,
}

/// 推给壳的一份快照。字段刻意全是「原样的事实」，文案在壳那边（`strings.xml`）——
/// 通知栏的话术是界面的事，而这里的字段是 agent loop 的事实。
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Snapshot {
    /// 哪个会话（多会话同时跑时，壳要能分清谁是谁）
    pub sid: String,
    /// 会话标题（侧边栏那一行）。空串 = 还没起标题，壳用兜底文案
    pub title: String,
    pub phase: Phase,
    /// 正在跑的工具名（`bash` / `read` / `edit`），没有就是不带这个字段
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// 一行细节：`bash` 的命令、`read`/`edit` 的路径、流式正文的最后一行
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// 本回合开始的时刻（**wall clock 毫秒**）。
    ///
    /// 刻意不是 `elapsedRealtime`：通知的 `setWhen` 用的是 wall clock，混着用的话
    /// 计时器的原点落在「开机时刻」，一台开了五天的手机显示 `120:00:00`。
    pub started_at_ms: u64,
    /// 还在跑吗（`false` = 这一条是「已经完事」的状态）
    pub active: bool,
    /// 结束时刻，只有结束那一条才有
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// 结束时的结果：正常跑完 = true，出错 = false
    pub ok: bool,
    /// 结束是不是因为用户按了停止（壳据此说「已停止」而不是「出错了」）
    pub stopped: bool,
}

/// 一个回合的状态播报器。`run_turn` 建一个，agent loop 拿着它推。
///
/// 拿在手里的是 `Arc<AppState>` 而不是 `&Core`：推的时候只用到总线这一个字段。
pub struct Reporter {
    state: Arc<AppState>,
    sid: String,
    title: String,
    started_at_ms: u64,
    last: Mutex<Last>,
}

/// 上一次推的是什么。用来做两件事：同样的东西不重复推、流式内容按时间攒着推。
#[derive(Default)]
struct Last {
    /// 上一次真推出去的那份（完全相同就不推了）
    sent: Option<Snapshot>,
    /// 上一次真推出去的时刻
    at: Option<Instant>,
    /// 最后一段可见正文的预览，结束那一条拿它当「回复预览」。
    /// 每一步流完时记一次（见 [Reporter::step_text]），所以它一直是「模型最后说的话」。
    reply: Option<String>,
}

impl Last {
    fn phase(&self) -> Option<Phase> {
        self.sent.as_ref().map(|s| s.phase)
    }

    /// 同一个流式阶段里、离上一次推送还不到 [STREAM_INTERVAL]
    fn throttled(&self) -> bool {
        self.phase() == Some(Phase::Streaming)
            && self.at.is_some_and(|at| at.elapsed() < STREAM_INTERVAL)
    }
}

impl Reporter {
    /// `title` 是调用方在拿会话锁时顺手取的（这里不再回头查库）。
    pub fn new(state: Arc<AppState>, sid: &str, title: &str) -> Self {
        Self {
            state,
            sid: sid.to_string(),
            title: title.to_string(),
            started_at_ms: crate::agent::now_ms(),
            last: Mutex::new(Last::default()),
        }
    }

    /// 模型开始（重新）生成：一步开始了，或者一个工具刚跑完。
    ///
    /// 每个思考 delta 都会调到这里，所以阶段没变就直接返回（不拼快照）。
    pub fn thinking(&self) {
        // **一步之内**又吐了一段思考：已经开始出正文的话**不切回 Thinking**。
        // 有些 provider 会把 reasoning / content 交错着发，切来切去就是每个 chunk
        // 一次通知栏刷新（binder 往返）。真正的新一步走 `new_step`。
        if matches!(
            self.last_phase(),
            Some(Phase::Thinking) | Some(Phase::Streaming)
        ) {
            return;
        }
        self.send(self.running(Phase::Thinking, None, None), false);
    }

    /// 新的一步开始了（或一个工具刚跑完）：这时允许从 `Streaming` 切回 `Thinking`。
    pub fn new_step(&self) {
        if self.last_phase() == Some(Phase::Thinking) {
            return;
        }
        self.send(self.running(Phase::Thinking, None, None), false);
    }

    /// 可见正文又长了一截。`text` 是这**一步**到目前为止的全部可见正文。
    ///
    /// 只有跟上一次推出去的隔了 [STREAM_INTERVAL] 才真的推（也只有那时才算预览）——
    /// 中间那些块的效果是「下次推的时候更新」。
    pub fn streaming(&self, text: &str) {
        if self.last.lock().map_or(true, |l| l.throttled()) {
            return;
        }
        self.send(
            self.running(Phase::Streaming, None, reply_preview(text)),
            false,
        );
    }

    /// 一步流完了：记下这一步的正文预览，结束那一条要拿它当「回复预览」。
    ///
    /// 放在步尾而不是每块都记：节流会吞掉最后半秒的块，但这里拿的是整步的正文。
    pub fn step_text(&self, text: &str) {
        let Some(preview) = reply_preview(text) else {
            return;
        };
        if let Ok(mut last) = self.last.lock() {
            last.reply = Some(preview);
        }
    }

    /// 开始跑一个工具。`args` 可能**还没流完**（模型正在写参数）——
    /// 那就先显示工具名，参数抠到哪儿算哪儿。
    pub fn tool(&self, name: &str, args: &str) {
        let detail = tool_detail(name, args);
        self.send(
            self.running(Phase::Tool, Some(name.to_string()), detail),
            false,
        );
    }

    /// 工具跑完了，等下一步（回到 `thinking`）。不这么推的话，通知栏会一直停在
    /// 上一条命令上 —— 那期间模型正在想下一步，说的却是「正在跑 apk add」。
    pub fn tool_done(&self) {
        self.new_step();
    }

    /// 回合结束。`stopped` = 用户按了停止，`ok` = 没出错。
    ///
    /// 这一条是**最后一条**：壳收到它就去发「任务完成」那条通知。
    pub fn finish(&self, ok: bool, stopped: bool) {
        self.finish_with_error(ok, stopped, None);
    }

    /// 回合出错结束，带上简短错误摘要给通知栏显示（避免只看到「出错了 · 点开看结果」）。
    pub fn finish_error(&self, stopped: bool, err: &str) {
        self.finish_with_error(false, stopped, Some(err));
    }

    fn finish_with_error(&self, ok: bool, stopped: bool, err: Option<&str>) {
        let detail = if !ok && !stopped {
            err.map(one_line)
                .filter(|s| !s.is_empty())
                .or_else(|| self.last.lock().ok().and_then(|g| g.reply.clone()))
        } else {
            self.last.lock().ok().and_then(|g| g.reply.clone())
        };
        self.send(
            Snapshot {
                detail,
                active: false,
                finished_at_ms: Some(crate::agent::now_ms()),
                ok,
                stopped,
                ..self.running(Phase::Done, None, None)
            },
            // 结束那一条必须落地：它是壳发「任务完成」通知的依据
            true,
        );
    }

    fn last_phase(&self) -> Option<Phase> {
        self.last.lock().ok().and_then(|l| l.phase())
    }

    /// 还在跑的那几个阶段共用的形状（没有结束时刻，`ok` 无意义）。
    fn running(&self, phase: Phase, tool: Option<String>, detail: Option<String>) -> Snapshot {
        Snapshot {
            sid: self.sid.clone(),
            title: self.title.clone(),
            phase,
            tool,
            detail,
            started_at_ms: self.started_at_ms,
            active: true,
            finished_at_ms: None,
            ok: true,
            stopped: false,
        }
    }

    /// 真正推一份快照出去。返回有没有推（测试用）。
    ///
    /// `force` = 忽略节流（结束那一条必须落地）。节流只管「同一个流式阶段里的
    /// 重复推送」：阶段切换（想 → 写、工具 → 想）是「有事发生了」，再快也得让壳看到。
    fn send(&self, snap: Snapshot, force: bool) -> bool {
        {
            let Ok(mut last) = self.last.lock() else {
                return false;
            };
            if last.sent.as_ref() == Some(&snap) {
                return false;
            }
            if !force && snap.phase == Phase::Streaming && last.throttled() {
                return false;
            }
            last.sent = Some(snap.clone());
            last.at = Some(Instant::now());
        }
        self.state.push_turn_status(snap);
        true
    }
}

/// 从（可能还没写完的）工具参数 JSON 里抠一个字符串字段。
///
/// 为什么不等参数流完：模型写一条长命令要好几秒，那几秒里通知栏是空的。前端
/// `MessageList.summarize` 也是这个思路（`partialArgs`）—— 有区别的是它按正则取
/// **所有**字段，我们只要一个，所以这里手写扫描（Rust 侧不想为此引 regex）。
///
/// 没写完的字符串**返回已有的部分**（不是 None）：边写边显示正是要的效果。
/// 真拿不到（键还没出现）才是 None。
pub fn string_arg(args: &str, key: &str) -> Option<String> {
    let hay = &args[..head_end(args, ARGS_SCAN)];
    let needle = format!("\"{key}\"");
    let at = hay.find(&needle)? + needle.len();
    let rest = hay[at..].trim_start();
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;

    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(c) = chars.next() {
        match c {
            // 收尾引号：这是完整的值
            '"' => return Some(out),
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('u') => {
                    let hex: String = chars.by_ref().take(4).collect();
                    if hex.len() < 4 {
                        return Some(out);
                    }
                    match u32::from_str_radix(&hex, 16).ok().and_then(char::from_u32) {
                        Some(c) => out.push(c),
                        // 代理对（`\ud83d\ude00`）不拼了：半个人家也看不懂，
                        // 真出现就到此为止
                        None => return Some(out),
                    }
                }
                Some(other) => out.push(other),
                // 末尾是半个转义（`\`）—— 下一块才知道是什么，先不猜
                None => return Some(out),
            },
            c => out.push(c),
        }
    }
    // 参数还在流，字符串还没收尾
    Some(out)
}

/// 工具那一行的细节：`bash` 取命令行第一行，`read` / `write` / `edit` 取路径。
///
/// 这里是**原样的事实**（命令 / 路径），「读取 / 写入 / 编辑」这类动词在壳的
/// `strings.xml` 里 —— 通知栏的话术是界面的事。
pub fn tool_detail(name: &str, args: &str) -> Option<String> {
    let raw = match name {
        // 一份脚本可以好几行，而通知栏只有一行 —— 取第一行（和前端同一口径）
        "bash" => string_arg(args, "command")?,
        "read" | "write" | "edit" => string_arg(args, "path")?,
        _ => return None,
    };
    let line = one_line(&raw);
    (!line.is_empty()).then_some(line)
}

/// 回复预览：正文**尾部**最后一个非空行。
///
/// 取尾部而不是头部：正在写的时候最后一行才是「它此刻在做什么」。markdown 的记号
/// 在通知栏上是噪音（`## 结果` / `**加粗**`），去掉。
pub fn reply_preview(text: &str) -> Option<String> {
    let start = tail_start(text, TAIL_SCAN);
    let last = text[start..]
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())?;
    let clean = collapsed(last.trim_start_matches('#').trim())
        .replace(['*', '`', '_'], "")
        .trim()
        .to_string();
    (!clean.is_empty()).then(|| text::cap(&clean, DETAIL_MAX))
}

/// 第一行非空的内容，压成一行、别太长。
fn one_line(s: &str) -> String {
    let first = s
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    text::cap(&collapsed(first), DETAIL_MAX)
}

/// 连续空白压成一个空格（命令行里的缩进、正文里的换行都不该出现在一行里）。
fn collapsed(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut space = false;
    for c in s.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        if space && !out.is_empty() {
            out.push(' ');
        }
        space = false;
        out.push(c);
    }
    out
}

/// 「最多看头部 `max` 字节」的终点，落在合法字符边界上。
fn head_end(s: &str, max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    let mut i = max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// 「最多看尾部 `max` 字节」的起点，落在合法字符边界上。
fn tail_start(s: &str, max: usize) -> usize {
    if s.len() <= max {
        return 0;
    }
    let mut i = s.len() - max;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

#[cfg(test)]
mod tests {
    use super::*;

    fn phases(rx: &mut tokio::sync::broadcast::Receiver<crate::state::Event>) -> Vec<Phase> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let crate::state::Event::Turn { status } = ev {
                out.push(status.phase);
            }
        }
        out
    }

    /// 一步之内 reasoning / content 交错出现时，阶段不能在两者之间跳 ——
    /// 每跳一次就是一次通知栏刷新（binder 往返）。`thinking()` 是「又吐了一段
    /// 思考」，不切回 Thinking；`new_step()` 才允许。
    #[test]
    fn interleaved_reasoning_does_not_flap_the_phase() {
        let st = AppState::new();
        let mut rx = st.tx.subscribe();
        let r = Reporter::new(st, "s1", "标题");

        r.new_step(); // 新的一步：Thinking
        r.streaming("正文");
        // 同一步里的思考 delta：不该把阶段切回去
        r.thinking();
        r.streaming("正文更多");
        r.thinking();

        assert_eq!(phases(&mut rx), vec![Phase::Thinking, Phase::Streaming]);

        // 新的一步（工具跑完 / 下一轮）：允许切回 Thinking
        r.new_step();
        assert_eq!(phases(&mut rx), vec![Phase::Thinking]);
    }

    #[test]
    fn finish_error_sets_one_line_error_detail() {
        let st = AppState::new();
        let mut rx = st.tx.subscribe();
        let r = Reporter::new(st, "s2", "标题");

        r.step_text("之前的回复内容");
        r.finish_error(false, "  upstream 502 bad gateway  \nsecond line ignored");

        let mut done = None;
        while let Ok(ev) = rx.try_recv() {
            if let crate::state::Event::Turn { status } = ev {
                done = Some(status);
            }
        }
        let snap = done.expect("done snapshot");
        assert_eq!(snap.phase, Phase::Done);
        assert!(!snap.active);
        assert!(!snap.ok);
        assert!(!snap.stopped);
        assert_eq!(snap.detail.as_deref(), Some("upstream 502 bad gateway"));
    }
}
