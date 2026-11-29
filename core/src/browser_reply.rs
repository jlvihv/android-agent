//! 浏览器后端只回数据，**文字在这里排**。
//!
//! 两个后端（手机壳里的 WebView、电脑上的无头 Chrome）对同一个动作只回 JSON：
//! `text` / `url` / `title` / `tabs` / `opened` / `closed`…。要把它们变成模型读到的
//! 那几句话，有三件不同的事：
//!
//! - [`tab_reply`]：标签表上那几个动作（开 / 列 / 切 / 关）。以前两边各写一套，
//!   同一个动作模型在两种机器上看到两个样子。
//! - [`readable_reply`]：`get_readable` 取回的整页 HTML → 正文，超长就只给前面的
//!   整行、全文存进溢出目录（和 bash 输出溢出同一个地方）。
//! - [`rewrite_strings`]：结果里出现的沙箱 URL 改写回 `preview:`（端口每次启动可能
//!   不同、钥匙也不该进历史）。
//!
//! 加上 [`CancelBrowserOnDrop`]（动作没等到结果就叫停对面），这一整块都只跟
//! 「浏览器动作的结果怎么变成人话」有关，跟 `Core` 的生命周期、跟 HTTP 都无关 ——
//! 所以从 `lib.rs` 里搬出来了（那个文件已经装着 socket 调优、accept 循环、落盘定时器、
//! 工具预装）。

use std::fmt::Write as _;
use std::sync::Arc;

use crate::readable;
use crate::state;

/// `get_readable` 一次最多给多少字（和 `get_text` 一样 —— 浏览器动作的结果会进历史）
pub(crate) const READABLE_MAX_CHARS: usize = 12_000;

/// 截断时全文存到哪：`(宿主上的目录, 沙箱里看到的路径)` —— 和 bash 输出溢出同一个地方
/// （`LinuxSandbox::spill_dir`），文件名也是 `agent-out-` 开头，启动清扫一并收掉（见 `gc`）。
pub(crate) type SpillDir = (std::path::PathBuf, String);

/// `get_readable` 取回的整页 HTML → 正文（和 `agent readable` 一个样子，只多一个长度上限）。
///
/// 超过上限：只给前面的**整行**（和 `read` 一样，不从一行中间劈开），全文存进溢出目录，
/// 末尾写明在哪、用 `read` 从第几行接着读 —— 这里的行号就是那个文件的行号。
pub(crate) fn readable_reply(html: &str, spill: Option<&SpillDir>) -> Result<String, String> {
    let a = readable::extract(html).map_err(|_| {
        "页面里没有可读的文字（还没加载完？先 `agent browser wait_for_dom_stable` 再试）"
            .to_string()
    })?;
    let text = readable::render(&a);
    let total = text.chars().count();
    if total <= READABLE_MAX_CHARS {
        return Ok(text);
    }
    let (mut shown, mut lines, mut cut) = (0usize, 0usize, 0usize);
    for line in text.split_inclusive('\n') {
        let n = line.chars().count();
        if shown + n > READABLE_MAX_CHARS {
            break;
        }
        shown += n;
        lines += 1;
        cut += line.len();
    }
    if lines == 0 {
        // 第一行就超长（几乎不会有）：只能按字截
        cut = text
            .char_indices()
            .nth(READABLE_MAX_CHARS)
            .map_or(text.len(), |(i, _)| i);
        shown = READABLE_MAX_CHARS;
    }
    let head = text[..cut].trim_end();
    let all_lines = text.lines().count();
    let saved = spill.and_then(|(host, guest)| {
        let name = format!("agent-out-readable-{}.txt", uuid::Uuid::now_v7());
        std::fs::create_dir_all(host).ok()?;
        std::fs::write(host.join(&name), &text).ok()?;
        Some(format!("{}/{name}", guest.trim_end_matches('/')))
    });
    let next = match &saved {
        Some(p) if lines > 0 => format!("全文在 {p}，用 read {p} offset={} 继续。", lines + 1),
        Some(p) => format!("全文在 {p}，用 read 读。"),
        None => "全文没能存下来。".to_string(),
    };
    Ok(format!(
        "{head}\n\n[已截断：显示了前 {shown} 字（第 1-{lines} 行），全文 {total} 字、{all_lines} 行。{next}]"
    ))
}

/// 标签表上那几个动作（开 / 列 / 切 / 关）回的文字。
///
/// 两个后端（手机 WebView、电脑无头 Chrome）只回数据（`opened` / `list` / `closed`，
/// 外加每个动作都带的 `tab` / `tabs`、页面的 `url` / `title`），文字只在这里排 ——
/// 以前两边各写一套，同一个动作模型在两种机器上看到两个样子。
pub(crate) fn tab_reply(action: &str, v: &serde_json::Value) -> Option<String> {
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("");
    let n = |k: &str| v.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
    let page = |url: &str, title: &str| {
        if url.is_empty() || url == "about:blank" {
            "空白页".to_string()
        } else if title.trim().is_empty() {
            url.to_string()
        } else {
            format!("{} — {url}", title.trim())
        }
    };
    Some(match action {
        "new_tab" => format!(
            "已开标签 {}（共 {} 只）：{}",
            n("opened"),
            n("tabs"),
            if s("url").is_empty() {
                "空白页（接着用 navigate）".to_string()
            } else {
                page(s("url"), s("title"))
            }
        ),
        "list_tabs" => {
            let list = v.get("list")?.as_array()?;
            if list.is_empty() {
                return Some("还没有标签页（navigate 或 new_tab 会开一只）".into());
            }
            let mut out = format!("共 {} 只标签：", list.len());
            for t in list {
                let field = |k: &str| t.get(k).and_then(|x| x.as_str()).unwrap_or("");
                let _ = write!(
                    out,
                    "\n  [{}] {}{}",
                    t.get("id").and_then(serde_json::Value::as_i64).unwrap_or(0),
                    page(field("url"), field("title")),
                    if t.get("current").and_then(serde_json::Value::as_bool) == Some(true) {
                        "  ← 当前"
                    } else {
                        ""
                    }
                );
            }
            out
        }
        "switch_tab" => format!("已切到标签 {}：{}", n("tab"), page(s("url"), s("title"))),
        "close_tab" if n("tabs") == 0 => format!(
            "已关掉标签 {}，一只都不剩了（下一个动作会开一只新的）",
            n("closed")
        ),
        "close_tab" => format!(
            "已关掉标签 {}，还剩 {} 只，当前是标签 {}：{}",
            n("closed"),
            n("tabs"),
            n("tab"),
            page(s("url"), s("title"))
        ),
        _ => return None,
    })
}

/// 把一个 JSON 里所有字符串都过一遍 `f`。
pub(crate) fn rewrite_strings(v: &mut serde_json::Value, f: &dyn Fn(&str) -> String) {
    match v {
        serde_json::Value::String(s) => *s = f(s),
        serde_json::Value::Array(a) => a.iter_mut().for_each(|x| rewrite_strings(x, f)),
        serde_json::Value::Object(o) => o.values_mut().for_each(|x| rewrite_strings(x, f)),
        _ => {}
    }
}

/// 浏览器动作没等到结果就被放弃时，叫 Kotlin 那边也别跑了。
///
/// `__cancel` 在 Kotlin 侧不排队、只改一个计数（见 `BrowserController.execute`），
/// 所以在 drop 里同步调没问题。
pub(crate) struct CancelBrowserOnDrop(pub(crate) Option<Arc<dyn state::BrowserApi>>);

impl Drop for CancelBrowserOnDrop {
    fn drop(&mut self) {
        let Some(host) = self.0.take() else { return };
        // **不能**在这里直接 `host.execute(..)`：`BrowserApi::execute` 是阻塞的
        // 秒级接口，而这个 Drop 跑在 tokio worker 上（`Core::browser` 超时/
        // 取消时）。丢进阻塞池（或没有运行时的话一个裸线程）就好了 —— 这个调用
        // 本身不需要结果，它只是去叫停另一个阻塞调用。
        let send = move || {
            let _ = host.execute(r#"{"action":"__cancel"}"#);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(h) => drop(h.spawn_blocking(send)),
            Err(_) => {
                let _ = std::thread::Builder::new()
                    .name("agent-browser-cancel".into())
                    .spawn(send);
            }
        }
    }
}
