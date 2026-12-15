//! 单回合的 chunk 分发中心（按会话订阅 + 迟到重放）。
//!
//! 每个正在跑的回合（`state::Turn`）自带一个 `TurnStream`：
//!
//! - 发起 `POST /api/chat` 的那条连接从它订阅（`include_base = false`，保持纯 AI SDK 协议）；
//! - `continue_with_queued` 续跑的回合、刷新/切后台/换设备重连上来的客户端，通过
//!   `GET /api/session/stream?id=<sid>` 从它订阅（`include_base = true`，先拿到当前
//!   助手段在完整视图里的下标 + 本段已合并的快照，再无缝接上实时流）。
//!
//! 两个不变式：
//!
//! 1. **不丢不重**：`subscribe()` 在同一把锁里同时完成「订阅 live 广播 + 拍 replay 快照 +
//!    记水位 `snapshot_seq`」，发送端不会在两者之间插帧。
//! 2. **不卡主循环**：慢客户端只丢自己的广播窗口（`Lagged` 后断开，前端立刻重连拿新快照），
//!    绝不拖慢 agent loop 或其它正在看同一会话的客户端。

use std::sync::Mutex;

use serde_json::{json, Value};
use tokio::sync::broadcast;

use crate::sse;

/// 实时广播缓冲深度。一个块在 `push` 时已经按 delta 发出，1024 足够吸收瞬时突发；
/// 慢到超过这个深度的客户端会收到 `Lagged` 并自动重连拿合并后的快照。
const LIVE_CAPACITY: usize = 1024;

/// 内部控制帧类型名：只给 `/api/session/stream` 的重连客户端，告诉它本段助手消息
/// 对应完整视图里的哪个下标（避免和 `/api/session` 已经提交的步重复）。
pub const STREAM_BASE_TYPE: &str = "data-stream-base";

struct Inner {
    closed: bool,
    /// 当前助手段在完整视图里的下标（`session_view_count_before` 在本段 User 追加之后的值）。
    base_view_index: Option<usize>,
    /// 当前助手段（从最近一次 `start` 开始）的合并重放缓冲。
    replay: Vec<Value>,
    /// 下一条广播消息的单调序号（用于去重 snapshot 和 live 边界）。
    next_seq: u64,
    /// 实时广播发送端；`close()` 时 `take()` 掉，立刻唤醒所有订阅者。
    live_tx: Option<broadcast::Sender<(u64, Value)>>,
}

pub struct TurnStream {
    inner: Mutex<Inner>,
}

impl Default for TurnStream {
    fn default() -> Self {
        Self::new()
    }
}

/// 一次订阅拿到的「快照 + 实时流」句柄。
pub struct Subscription {
    pub base_view_index: Option<usize>,
    pub replay: Vec<Value>,
    pub snapshot_seq: u64,
    pub live: Option<broadcast::Receiver<(u64, Value)>>,
    pub include_base: bool,
}

impl TurnStream {
    pub fn new() -> Self {
        let (tx, _) = broadcast::channel(LIVE_CAPACITY);
        Self {
            inner: Mutex::new(Inner {
                closed: false,
                base_view_index: None,
                replay: Vec::new(),
                next_seq: 0,
                live_tx: Some(tx),
            }),
        }
    }

    /// 标记新一段助手消息的起点（本段 User 消息已经写进 `ChatSession` 之后调）。
    ///
    /// 清空上一段的 `replay`（上一段已经落进历史，迟到者会从 `/api/session` 拿到），
    /// 同时向已经连上、但还没拿到过 base 的重连订阅者广播一帧 `data-stream-base`。
    pub fn begin_segment(&self, view_index: usize) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        if g.closed {
            return;
        }
        g.base_view_index = Some(view_index);
        g.replay.clear();
        let seq = g.next_seq;
        g.next_seq += 1;
        if let Some(tx) = &g.live_tx {
            let _ = tx.send((
                seq,
                sse::data_part("stream-base", json!({ "viewIndex": view_index })),
            ));
        }
    }

    /// 推入一帧 chunk：同步更新合并重放缓冲，并广播给所有在线订阅者。
    pub fn push(&self, v: Value) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        if g.closed {
            return;
        }
        if v.get("type").and_then(Value::as_str) == Some("start") {
            g.replay.clear();
        }
        push_replay(&mut g.replay, v.clone());
        let seq = g.next_seq;
        g.next_seq += 1;
        if let Some(tx) = &g.live_tx {
            let _ = tx.send((seq, v));
        }
    }

    /// 关闭流：所有在线订阅者立刻收到结束信号并补 `[DONE]`。
    pub fn close(&self) {
        let Ok(mut g) = self.inner.lock() else {
            return;
        };
        g.closed = true;
        g.live_tx.take();
    }

    /// 订阅这条回合流。
    ///
    /// - `include_base = false`：`POST /api/chat` 用（纯 AI SDK 协议，不带 `data-stream-base`）。
    /// - `include_base = true`：`GET /api/session/stream` 用（先带 `data-stream-base` 对齐视图）。
    pub fn subscribe(&self, include_base: bool) -> Subscription {
        let Ok(g) = self.inner.lock() else {
            return Subscription {
                base_view_index: None,
                replay: Vec::new(),
                snapshot_seq: 0,
                live: None,
                include_base,
            };
        };
        let live = if g.closed {
            None
        } else {
            g.live_tx.as_ref().map(broadcast::Sender::subscribe)
        };
        Subscription {
            base_view_index: g.base_view_index,
            replay: g.replay.clone(),
            snapshot_seq: g.next_seq,
            live,
            include_base,
        }
    }
}

/// 把一帧并进重放缓冲，控制内存体积：
/// - 相邻同 id 的 `text-delta` / `reasoning-delta` / `tool-input-delta` 原地拼接；
/// - 同一个 `toolCallId` 的旧 `preliminary: true` 输出被新输出直接替换；
/// - `data-usage` 只保留最新一帧。
fn push_replay(replay: &mut Vec<Value>, v: Value) {
    let kind = v.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "text-delta" | "reasoning-delta" => {
            if let (Some(id), Some(delta)) = (
                v.get("id").and_then(Value::as_str),
                v.get("delta").and_then(Value::as_str),
            ) {
                if let Some(last) = replay.last_mut() {
                    if last.get("type").and_then(Value::as_str) == Some(kind)
                        && last.get("id").and_then(Value::as_str) == Some(id)
                    {
                        if let Some(prev) = last.get("delta").and_then(Value::as_str) {
                            let mut merged = String::with_capacity(prev.len() + delta.len());
                            merged.push_str(prev);
                            merged.push_str(delta);
                            last["delta"] = Value::String(merged);
                            return;
                        }
                    }
                }
            }
            replay.push(v);
        }
        "tool-input-delta" => {
            if let (Some(id), Some(delta)) = (
                v.get("toolCallId").and_then(Value::as_str),
                v.get("inputTextDelta").and_then(Value::as_str),
            ) {
                if let Some(last) = replay.last_mut() {
                    if last.get("type").and_then(Value::as_str) == Some("tool-input-delta")
                        && last.get("toolCallId").and_then(Value::as_str) == Some(id)
                    {
                        if let Some(prev) = last.get("inputTextDelta").and_then(Value::as_str) {
                            let mut merged = String::with_capacity(prev.len() + delta.len());
                            merged.push_str(prev);
                            merged.push_str(delta);
                            last["inputTextDelta"] = Value::String(merged);
                            return;
                        }
                    }
                }
            }
            replay.push(v);
        }
        "tool-output-available" => {
            if let Some(id) = v.get("toolCallId").and_then(Value::as_str) {
                replay.retain(|old| {
                    !(old.get("type").and_then(Value::as_str) == Some("tool-output-available")
                        && old.get("toolCallId").and_then(Value::as_str) == Some(id)
                        && old.get("preliminary").and_then(Value::as_bool) == Some(true))
                });
            }
            replay.push(v);
        }
        "data-usage" => {
            replay.retain(|old| old.get("type").and_then(Value::as_str) != Some("data-usage"));
            replay.push(v);
        }
        _ => replay.push(v),
    }
}

/// 这一帧是不是内部控制帧 `data-stream-base`。
pub fn is_stream_base(v: &Value) -> bool {
    v.get("type").and_then(Value::as_str) == Some(STREAM_BASE_TYPE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_coalesces_deltas_and_preliminary_outputs() {
        let stream = TurnStream::new();
        stream.begin_segment(3);
        stream.push(sse::start("m1"));
        stream.push(sse::text_start("t1"));
        stream.push(sse::text_delta("t1", "你"));
        stream.push(sse::text_delta("t1", "好"));
        stream.push(sse::text_delta("t1", "世界"));
        stream.push(sse::tool_output_preliminary("c1", json!("step 1")));
        stream.push(sse::tool_output_preliminary("c1", json!("step 2")));
        stream.push(sse::tool_output_available("c1", json!("final")));
        stream.push(sse::data_part("usage", json!({ "input": 10 })));
        stream.push(sse::data_part("usage", json!({ "input": 20 })));

        let sub = stream.subscribe(true);
        assert_eq!(sub.base_view_index, Some(3));
        // start + text-start + 1 merged text-delta + 1 final tool-output + 1 latest usage
        assert_eq!(sub.replay.len(), 5, "{:?}", sub.replay);
        assert_eq!(sub.replay[2]["delta"], "你好世界");
        assert_eq!(sub.replay[3]["output"], "final");
        assert!(sub.replay[3].get("preliminary").is_none());
        assert_eq!(sub.replay[4]["data"]["input"], 20);
    }

    #[tokio::test]
    async fn late_subscriber_gets_replay_then_live_without_gaps_or_dups() {
        let stream = TurnStream::new();
        stream.begin_segment(2);
        stream.push(sse::start("m1"));
        stream.push(sse::text_start("t1"));
        stream.push(sse::text_delta("t1", "前半"));

        let sub = stream.subscribe(true);
        assert_eq!(sub.base_view_index, Some(2));
        assert_eq!(sub.replay.len(), 3);

        stream.push(sse::text_delta("t1", "后半"));
        stream.push(sse::finish());
        stream.close();

        let mut rx = sub.live.expect("未关闭前订阅应有 live 通道");
        let mut live = Vec::new();
        while let Ok((seq, v)) = rx.recv().await {
            if seq >= sub.snapshot_seq {
                live.push(v);
            }
        }
        assert_eq!(live.len(), 2);
        assert_eq!(live[0]["delta"], "后半");
        assert_eq!(live[1]["type"], "finish");
    }

    #[test]
    fn begin_segment_resets_replay_for_next_delivered_segment() {
        let stream = TurnStream::new();
        stream.begin_segment(1);
        stream.push(sse::start("m1"));
        stream.push(sse::text_delta("t1", "第一段"));

        stream.push(sse::queued_delivered(&["q1".into()]));
        stream.begin_segment(3);
        stream.push(sse::start("m2"));
        stream.push(sse::text_delta("t2", "第二段"));

        let sub = stream.subscribe(true);
        assert_eq!(sub.base_view_index, Some(3));
        assert_eq!(sub.replay.len(), 2);
        assert_eq!(sub.replay[0]["messageId"], "m2");
        assert_eq!(sub.replay[1]["delta"], "第二段");
    }
}
