//! OpenAI **Responses API**（`POST {base}/responses`）。
//!
//! 这是我们**优先**使用的协议；不支持它的端点会自动退回 Chat Completions
//! （见 `llm.rs` 的 `ApiStyle`）。
//!
//! # 和 Chat Completions 的差别（我们关心到的部分）
//!
//! - 请求体是 `input: [...]` 一串**条目**，不是 `messages`。历史回放时：
//!   - user / system → `{"type":"message","role":…,"content":…}`
//!   - assistant 正文 → `{"type":"message","role":"assistant",
//!     "content":[{"type":"output_text","text":…}]}`
//!   - 工具调用 → `{"type":"function_call","call_id":…,"name":…,"arguments":…}`
//!   - 工具结果 → `{"type":"function_call_output","call_id":…,"output":…}`
//! - 工具表是**扁平**的：`{"type":"function","name":…,"parameters":…}`（不再
//!   像 Chat 那样套一层 `function`）。
//! - 图片是 `input_image`（`image_url` + `detail`），PDF 是 `input_file`
//!   （`file_data` + `filename`）。
//! - 流式是**一堆具名事件**（`response.output_text.delta` …），不是
//!   `choices[].delta`。
//!
//! 我们把这些事件**映射回 `openai::StreamChunk`** —— 这样 `agent.rs` 的
//! 流处理（思考/正文分块、工具参数按 index 累积、用量统计）一行都不用改，
//! 两条协议的差异全被关在这个文件里。

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::openai::{
    CompletionTokensDetails, Delta, FunctionChunk, PromptTokensDetails, StreamChoice, StreamChunk,
    ToolCallChunk, Usage,
};

// ---------------------------------------------------------------------------
// 请求
// ---------------------------------------------------------------------------

/// `POST {base}/responses` 的请求体。
#[derive(Debug, Clone, Serialize)]
pub struct ResponsesRequest {
    pub model: String,
    pub input: Vec<InputItem>,
    /// 共享的那一份，同 `openai::ChatRequest::tools`
    pub tools: std::sync::Arc<[Tool]>,
    pub stream: bool,
    /// 不落服务端状态：我们靠完整回放历史（也才可控 prompt 前缀）。
    pub store: bool,
    /// 要服务端在思考条目里带上加密的思考内容（`reasoning.encrypted_content`）。
    ///
    /// `store: false` 时服务端不留东西，回传思考条目只能靠它 —— 光有 id 的话
    /// OpenAI 会去找那个 id、找不到就 400。见 `agent::build_responses_input`。
    pub include: &'static [&'static str],
    /// 思考强度。Responses 里它是嵌套对象（Chat Completions 是顶层字符串）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<Reasoning>,
    /// Prompt Cache 路由键（按会话稳定，提高 OpenAI Responses 及兼容网关的前缀缓存命中率）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
}

/// `reasoning: { effort: "…" }`。目前只用 `effort`；`summary` 之类等真需要再说。
#[derive(Debug, Clone, Serialize)]
pub struct Reasoning {
    pub effort: String,
}

/// `input` 里的一条。用 `#[serde(untagged)]`：几种形状靠各自字段区分，
/// 我们只序列化（构造哪种发哪种），不做反序列化。
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum InputItem {
    Message(MessageItem),
    AssistantMessage(AssistantItem),
    FunctionCall(FunctionCallItem),
    FunctionCallOutput(FunctionCallOutputItem),
    /// 服务端给过的输出项，原样回传（目前只有思考条目，见 `StreamChunk::reasoning_item`）
    Raw(Value),
}

/// user / system / developer 消息。
#[derive(Debug, Clone, Serialize)]
pub struct MessageItem {
    #[serde(rename = "type")]
    pub kind: &'static str, // "message"
    pub role: String,
    pub content: MessageContent,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Parts(Vec<InputPart>),
}

/// assistant 的正文回放。内容块是 `output_text`。
#[derive(Debug, Clone, Serialize)]
pub struct AssistantItem {
    #[serde(rename = "type")]
    pub kind: &'static str, // "message"
    pub role: &'static str, // "assistant"
    pub content: Vec<OutputPart>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum OutputPart {
    #[serde(rename = "output_text")]
    Text { text: String },
}

/// 输入内容块。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type")]
pub enum InputPart {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image {
        /// 和缓存共享同一份（见 `imaging::cached_data_url`）
        image_url: std::sync::Arc<str>,
        detail: String,
    },
    #[serde(rename = "input_file")]
    File {
        file_data: std::sync::Arc<str>,
        filename: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionCallItem {
    #[serde(rename = "type")]
    pub kind: &'static str, // "function_call"
    pub call_id: String,
    pub name: String,
    /// 同 `openai::FunctionCall::arguments`：和历史里那份共享
    pub arguments: std::sync::Arc<str>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FunctionCallOutputItem {
    #[serde(rename = "type")]
    pub kind: &'static str, // "function_call_output"
    pub call_id: String,
    pub output: ToolOutput,
}

/// 工具结果。Responses 允许把图片**直接放在工具结果里**
/// （`output` 是内容块数组），比 Chat 那边靠一条额外的 user carrier 干净得多。
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum ToolOutput {
    Text(String),
    Parts(Vec<InputPart>),
}

/// 工具表：扁平的 `{"type":"function","name":…,"parameters":…}`。
#[derive(Debug, Clone, Serialize)]
pub struct Tool {
    #[serde(rename = "type")]
    pub kind: &'static str, // "function"
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

// ---------------------------------------------------------------------------
// 流式事件 → openai::StreamChunk
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum Event {
    #[serde(rename = "response.output_text.delta")]
    TextDelta { delta: String },
    #[serde(rename = "response.reasoning_summary_text.delta")]
    ReasoningSummaryDelta { delta: String },
    #[serde(rename = "response.reasoning_text.delta")]
    ReasoningDelta { delta: String },
    #[serde(rename = "response.output_item.added")]
    ItemAdded { output_index: u32, item: Item },
    #[serde(rename = "response.output_item.done")]
    ItemDone { output_index: u32, item: Item },
    #[serde(rename = "response.function_call_arguments.delta")]
    ArgsDelta { output_index: u32, delta: String },
    #[serde(rename = "response.function_call_arguments.done")]
    ArgsDone {
        output_index: u32,
        arguments: String,
    },
    #[serde(rename = "response.completed")]
    Completed { response: ResponsePayload },
    #[serde(rename = "response.incomplete")]
    Incomplete { response: ResponsePayload },
    #[serde(rename = "response.failed")]
    Failed { response: ResponsePayload },
    #[serde(rename = "error")]
    Error {
        message: String,
        #[serde(default)]
        code: Option<String>,
    },
    /// 其余事件（`response.created`、`response.in_progress`、各种 done…）忽略
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
struct Item {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    call_id: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsePayload {
    #[serde(default)]
    usage: Option<ResponsesUsage>,
    #[serde(default)]
    incomplete_details: Option<IncompleteDetails>,
    #[serde(default)]
    error: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct IncompleteDetails {
    #[serde(default)]
    reason: Option<String>,
}

/// 字段全是 `Option`：网关会把没有的数报成 `null`（不是省略）。写成 `u32` 的话
/// 一个 `null` 就让整条 `response.completed` 解析失败、被当成未知事件跳过 ——
/// 这一步的用量和 `incomplete`（截断）信号一起丢掉，而且没有任何报错。
#[derive(Debug, Deserialize)]
struct ResponsesUsage {
    #[serde(default)]
    input_tokens: Option<u32>,
    #[serde(default)]
    output_tokens: Option<u32>,
    #[serde(default)]
    total_tokens: Option<u32>,
    #[serde(default)]
    input_tokens_details: Option<InputTokensDetails>,
    #[serde(default)]
    output_tokens_details: Option<OutputTokensDetails>,
}

#[derive(Debug, Deserialize)]
struct InputTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct OutputTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u32>,
}

/// 事件 → `StreamChunk`。要跨事件记状态（某个工具调用是不是已经收过增量
/// 参数），所以是个 struct。
#[derive(Default)]
pub struct Mapper {
    /// 已经通过 `.delta` 收过参数的 `output_index` —— 对应的 `.done` 就别
    /// 再整体补一遍，否则参数会翻倍。
    saw_args_delta: HashSet<u32>,
    /// 这条流里出现过工具调用没有。`response.completed` 只说「这一轮结束了」，
    /// 不带「是正常说完还是要去调工具」——只能自己记着：见了 function_call
    /// 就报 `tool_calls`，否则报 `stop`，`usage` 表那列才有意义。
    saw_function_call: bool,
}

impl Mapper {
    /// 一条 SSE 的 `data:` 载荷 →（可选的）`StreamChunk`。
    /// 返回 `Err` 会把错误透传给前端；返回 `Ok(None)` 表示这条事件忽略。
    pub fn map(&mut self, data: &str) -> anyhow::Result<Option<StreamChunk>> {
        // 思考条目要**原样**留着（下一次请求放回 input），所以单独按 Value 解一遍。
        // 先用子串筛：绝大多数事件是正文增量，不值得每条都多解析一次。
        if data.contains("response.output_item.done") && data.contains("\"reasoning\"") {
            if let Some(item) = reasoning_item(data) {
                return Ok(Some(StreamChunk {
                    reasoning_item: Some(item),
                    ..StreamChunk::default()
                }));
            }
        }
        let event: Event = match serde_json::from_str(data) {
            Ok(e) => e,
            // 未知/不认识的形状：跳过比整条流崩掉好
            Err(e) => {
                tracing::debug!("responses: 跳过无法解析的事件（{e}）: {}", clip(data));
                return Ok(None);
            }
        };

        let one = |delta: Delta| {
            Some(StreamChunk {
                choices: vec![StreamChoice {
                    delta,
                    finish_reason: None,
                }],
                usage: None,
                error: None,
                reasoning_item: None,
            })
        };

        Ok(match event {
            Event::TextDelta { delta } => one(Delta {
                content: Some(delta),
                ..Delta::default()
            }),
            Event::ReasoningSummaryDelta { delta } | Event::ReasoningDelta { delta } => {
                one(Delta {
                    reasoning_content: Some(delta),
                    ..Delta::default()
                })
            }
            Event::ItemAdded { output_index, item } if item.kind == "function_call" => {
                self.saw_function_call = true;
                one(tool_delta(
                    output_index,
                    item.call_id,
                    item.name,
                    item.arguments,
                ))
            }
            Event::ArgsDelta {
                output_index,
                delta,
            } => {
                self.saw_function_call = true;
                self.saw_args_delta.insert(output_index);
                one(tool_delta(output_index, None, None, Some(delta)))
            }
            Event::ArgsDone {
                output_index,
                arguments,
            } => {
                self.saw_function_call = true;
                // `insert` 返回 false = 之前已经有过参数（delta 或这一次）。
                // 记下来，后面的 `output_item.done` 就不会把整段参数再拼一遍 ——
                // 只发 done、不发 delta 的实现，不记这一笔就会拼出 `{…}{…}` 这种坏 JSON。
                if self.saw_args_delta.insert(output_index) {
                    one(tool_delta(output_index, None, None, Some(arguments)))
                } else {
                    None
                }
            }
            Event::ItemDone { output_index, item } if item.kind == "function_call" => {
                self.saw_function_call = true;
                // 只有整段参数随 item 一起给的实现（没有 delta）才补
                if self.saw_args_delta.contains(&output_index) {
                    None
                } else {
                    one(tool_delta(
                        output_index,
                        item.call_id,
                        item.name,
                        item.arguments,
                    ))
                }
            }
            // 给一个 finish_reason：`pump_frames` 靠它认出「流是正常结束的」
            //（Responses 没有 `[DONE]`），没带用量的实现也不会被当成断流。
            // 终止原因：这轮出过工具调用就是 `tool_calls`，否则 `stop`
            //（Responses 的 `completed` 不区分这两者，看上面的 `saw_function_call`）。
            Event::Completed { response } => {
                let fr = if self.saw_function_call {
                    "tool_calls"
                } else {
                    "stop"
                };
                finish_chunk(response, Some(fr.to_string()))
            }
            Event::Incomplete { response } => {
                let reason = response
                    .incomplete_details
                    .as_ref()
                    .and_then(|d| d.reason.as_deref())
                    .unwrap_or("");
                // 输出被长度上限截断 → 复用 Chat 那边的 "length" 语义
                let fr = (reason == "max_output_tokens").then(|| "length".to_string());
                finish_chunk(response, fr)
            }
            Event::Failed { response } => Some(StreamChunk {
                choices: vec![],
                usage: None,
                error: Some(
                    response
                        .error
                        .unwrap_or_else(|| Value::String("response.failed".into())),
                ),
                reasoning_item: None,
            }),
            Event::Error { message, code } => Some(StreamChunk {
                choices: vec![],
                usage: None,
                error: Some(match code {
                    Some(c) => Value::String(format!("{c}: {message}")),
                    None => Value::String(message),
                }),
                reasoning_item: None,
            }),
            Event::Other => None,
            // 带 guard 的 ItemAdded/ItemDone 没匹配上（不是 function_call）
            _ => None,
        })
    }
}

/// `response.output_item.done` 里的思考条目（原样）。不是就 `None`。
fn reasoning_item(data: &str) -> Option<Value> {
    let mut v: Value = serde_json::from_str(data).ok()?;
    if v["type"] != "response.output_item.done" || v["item"]["type"] != "reasoning" {
        return None;
    }
    let item = v.get_mut("item")?.take();
    log_reasoning_shape(&item);
    Some(item)
}

/// 第一次收到思考条目时，把它的**形状**记进日志（字段名 + 长度，不记内容）：
/// 不同网关转换出来的样子不一样（有没有 id、正文在 summary 还是 content、
/// 带不带加密内容），回传出问题时靠它查。
fn log_reasoning_shape(item: &Value) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static ONCE: AtomicBool = AtomicBool::new(false);
    if ONCE.swap(true, Ordering::Relaxed) {
        return;
    }
    fn shape(v: &Value) -> String {
        match v {
            Value::Object(o) => {
                let fields: Vec<String> = o
                    .iter()
                    .map(|(k, v)| format!("{k}: {}", shape(v)))
                    .collect();
                format!("{{{}}}", fields.join(", "))
            }
            Value::Array(a) => match a.first() {
                Some(x) => format!("[{} 项, 如 {}]", a.len(), shape(x)),
                None => "[]".into(),
            },
            Value::String(s) if s.chars().count() <= 16 => format!("{s:?}"),
            Value::String(s) => format!("<{} 字符>", s.chars().count()),
            other => other.to_string(),
        }
    }
    tracing::info!("Responses 思考条目的形状: {}", shape(item));
}

fn tool_delta(
    index: u32,
    id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
) -> Delta {
    Delta {
        tool_calls: Some(vec![ToolCallChunk {
            index,
            id,
            function: Some(FunctionChunk { name, arguments }),
        }]),
        ..Delta::default()
    }
}

/// `response.completed` / `response.incomplete`：带用量，可能带终止原因。
fn finish_chunk(response: ResponsePayload, finish_reason: Option<String>) -> Option<StreamChunk> {
    let usage = response.usage.map(convert_usage);
    if usage.is_none() && finish_reason.is_none() {
        return None;
    }
    Some(StreamChunk {
        choices: vec![StreamChoice {
            delta: Delta::default(),
            finish_reason,
        }],
        usage,
        error: None,
        reasoning_item: None,
    })
}

/// Responses 的用量字段名和 Chat 不同，统一成我们内部的 `Usage`。
fn convert_usage(u: ResponsesUsage) -> Usage {
    Usage {
        prompt_tokens: u.input_tokens.unwrap_or(0),
        completion_tokens: u.output_tokens.unwrap_or(0),
        total_tokens: u.total_tokens.unwrap_or(0),
        // 没报就是 None（不是 0）—— 命中率那里「没报」和「报了 0%」是两回事。
        prompt_tokens_details: Some(PromptTokensDetails {
            cached_tokens: u.input_tokens_details.and_then(|d| d.cached_tokens),
        }),
        completion_tokens_details: Some(CompletionTokensDetails {
            reasoning_tokens: u.output_tokens_details.and_then(|d| d.reasoning_tokens),
        }),
        prompt_cache_hit_tokens: None,
        prompt_cache_miss_tokens: None,
        cache_creation_input_tokens: None,
    }
}

fn clip(s: &str) -> &str {
    let end = s.char_indices().nth(200).map_or(s.len(), |(i, _)| i);
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn function_call_deltas_accumulate_by_output_index() {
        let mut m = Mapper::default();
        let added = m
            .map(
                r#"{"type":"response.output_item.added","output_index":1,
                    "item":{"type":"function_call","call_id":"call_9","name":"bash","arguments":""}}"#,
            )
            .unwrap()
            .unwrap();
        let tc = &added.choices[0].delta.tool_calls.as_ref().unwrap()[0];
        assert_eq!(tc.index, 1);
        assert_eq!(tc.id.as_deref(), Some("call_9"));
        assert_eq!(tc.function.as_ref().unwrap().name.as_deref(), Some("bash"));

        let d = m
            .map(
                r#"{"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"command\""}"#,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            d.choices[0].delta.tool_calls.as_ref().unwrap()[0]
                .function
                .as_ref()
                .unwrap()
                .arguments
                .as_deref(),
            Some("{\"command\"")
        );

        // 已经收过 delta → `.done` 不能再来一遍（否则参数翻倍）
        assert!(m
            .map(r#"{"type":"response.function_call_arguments.done","output_index":1,"arguments":"{\"command\":\"ls\"}"}"#)
            .unwrap()
            .is_none());
    }

    #[test]
    fn error_events_surface_instead_of_silently_ending() {
        let mut m = Mapper::default();
        let c = m
            .map(r#"{"type":"error","code":"rate_limit_exceeded","message":"slow down"}"#)
            .unwrap()
            .unwrap();
        assert!(c.error.is_some());
    }
}
