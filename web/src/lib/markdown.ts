/**
 * 极简 Markdown 解析：解析成结构化的块交给 Svelte 渲染，样式全在 Tailwind 里；
 * 只有裸 HTML 那一种块走 `{@html}`。
 *
 * 块级：段落、标题、分隔线、围栏代码块、表格、引用（可嵌套）、
 *       有序/无序/任务列表（可嵌套、可续行、项之间可空行）、裸 HTML 块
 * 行内：粗体、斜体、粗斜体、删除线、行内代码、链接、图片、裸链接、转义
 *
 * HTML 只有块级：行内 markdown 已经够用，而正文里的 `Array<T>`、`x<y>z` 这类
 * 尖括号一旦被当成标签就会吞内容。
 *
 * 几个刻意的行为：
 *   - **没闭合的围栏也当代码块收**。流式输出时经常只有前半截，这时候
 *     不该把 ``` 当普通文字闪一下。
 *   - 有序列表项之间空一行仍是同一个列表，编号接着数。LLM 很爱这样写，
 *     按严格 CommonMark 拆开的话每一项都是"1."。
 *   - `snake_case` 里的下划线不算斜体。
 *   - 链接只放行 http/https/mailto/preview，其余（javascript: 之类）当普通文字。
 *   - `preview:/root/x.html` 指向沙箱里的文件，渲染时改写成 `/sandbox/root/x.html`
 *     （漏写 `preview:` 的裸绝对路径 `/root/x.png` 也按它算，见 `safeHref`）
 *     （服务端按路径直接映射），图片同理。
 */

import { store } from "./store.svelte.ts";
import { isLoopbackHost } from "./host";

export type Span =
  | { t: "text"; v: string }
  | { t: "code"; v: string }
  | { t: "strong"; c: Span[] }
  | { t: "em"; c: Span[] }
  | { t: "del"; c: Span[] }
  | { t: "link"; href: string; c: Span[] }
  | { t: "img"; src: string; alt: string };

export type Align = "left" | "center" | "right" | null;

export type Item = { task: boolean | null; blocks: Block[] };

export type Block =
  | { t: "p"; spans: Span[] }
  | { t: "h"; level: number; spans: Span[] }
  | { t: "hr" }
  | { t: "code"; lang: string; v: string }
  | { t: "table"; align: Align[]; head: Span[][]; rows: Span[][][] }
  | { t: "quote"; blocks: Block[] }
  /** 裸 HTML 块：不解析 markdown */
  | { t: "html"; v: string }
  | {
      t: "list";
      ordered: boolean;
      start: number;
      tight: boolean;
      items: Item[];
    };

// ---------------------------------------------------------------------------
// 块级
// ---------------------------------------------------------------------------

const FENCE = /^ {0,3}(`{3,}|~{3,})\s*([^`\s]*)/;
const HEADING = /^ {0,3}(#{1,6})\s+(.*?)\s*#*\s*$/;
const HR = /^ {0,3}([-*_])(?:\s*\1){2,}\s*$/;
const QUOTE = /^ {0,3}>\s?/;
const ITEM = /^(\s*)([-*+]|(\d{1,9})[.)])(\s+|$)/;
const TABLE_DELIM = /^\s*\|?\s*:?-+:?\s*(\|\s*:?-+:?\s*)*\|?\s*$/;

const indentOf = (l: string) =>
  l.match(/^\s*/)![0].replace(/\t/g, "    ").length;
const blank = (l: string) => !l.trim();

// ---------------------------------------------------------------------------
// 裸 HTML
// ---------------------------------------------------------------------------

/** 行首的 HTML 开口：`<div>` / `</div>` / `<!…` 这类完整标签 */
const HTML_BLOCK = /^ {0,3}(?:<!|<\/?[a-zA-Z][\w:-]*(?:\s[^<>]*)?>)/;
/** 自己就是完整的，不算一层：HTML 的空元素 + SVG 里没子节点的那些（可以不写 `/`） */
const VOID =
  /^(?:area|base|br|col|embed|hr|img|input|link|meta|param|source|track|wbr|path|rect|circle|ellipse|line|polyline|polygon|stop|use|animate|set)$/i;
/** 一个标签：可选 `/` + 标签名 + 属性 + `>` */
const TAG = /<(\/?)([a-zA-Z][\w:-]*)([^<>]*)>/g;

/** 收一个 HTML 块：容器没闭合时空行不算完，按标签层数判闭合 */
function htmlBlock(
  lines: string[],
  i: number,
): { body: string[]; end: number } {
  const body: string[] = [];
  let depth = 0;
  /** 上一行末尾那段还没等到 `>` 的标签：属性多了会换行，一个 `<path` 能跨三行 */
  let rest = "";
  while (i < lines.length) {
    const s = rest + lines[i];
    let end = 0;
    for (const m of s.matchAll(TAG)) {
      end = m.index + m[0].length;
      if (m[3].trimEnd().endsWith("/") || VOID.test(m[2])) continue;
      depth += m[1] ? -1 : 1;
    }
    const lt = s.indexOf("<", end);
    rest = lt !== -1 && /[a-zA-Z/!]/.test(s[lt + 1] ?? "") ? s.slice(lt) : "";
    // 一直等不到 `>` 的 `<`（比如正文里一句 `x<b 没有右括号`）会让 `rest` 每行都
    // 变长一点，拼接就是 O(n²)：实测 8000 行要 560ms，而它跑在流式渲染的每一帧上。
    // 真标签没有这么长的，超了就当普通文字。
    if (rest.length > 2000) rest = "";
    body.push(lines[i]);
    i++;
    // 层数见底、标签也写完了，下一行又不是标签 —— 这块收完了
    if (!rest && depth <= 0 && !HTML_BLOCK.test(lines[i] ?? "")) break;
  }
  return { body, end: i };
}

/**
 * 整页 HTML → 片段：剥掉 `<style>`/`<script>`（全局作用域，容器关不住）和
 * `<html>`/`<head>`/`<body>`/`<!DOCTYPE>` 外壳（DOM 里放不进单层包裹）。
 */
function tidy(html: string): string {
  return html
    .replace(/<!doctype[^>]*>/gi, "")
    .replace(/<\/?(?:html|head|body)\b[^>]*>/gi, "")
    .replace(/<(style|script)\b[^>]*>[\s\S]*?<\/\1\s*>/gi, "")
    .replace(/<(?:style|script)\b[^>]*\/?>/gi, "")
    .trim();
}

function isTableStart(lines: string[], i: number): boolean {
  return (
    i + 1 < lines.length &&
    lines[i].includes("|") &&
    TABLE_DELIM.test(lines[i + 1]) &&
    lines[i + 1].includes("-")
  );
}

function isBlockStart(lines: string[], i: number): boolean {
  const l = lines[i];
  return (
    FENCE.test(l) ||
    HEADING.test(l) ||
    HR.test(l) ||
    QUOTE.test(l) ||
    ITEM.test(l) ||
    HTML_BLOCK.test(l) ||
    isTableStart(lines, i)
  );
}

/** 去掉至多 n 个前导空格 */
function dedent(l: string, n: number): string {
  let k = 0;
  while (k < n && k < l.length && l[k] === " ") k++;
  return l.slice(k);
}

/** 表格的一行 → 单元格。`\|` 是单元格里的竖线 */
function cells(row: string): string[] {
  let s = row.trim();
  if (s.startsWith("|")) s = s.slice(1);
  if (s.endsWith("|") && !s.endsWith("\\|")) s = s.slice(0, -1);
  const out: string[] = [];
  let cur = "";
  for (let i = 0; i < s.length; i++) {
    if (s[i] === "\\" && s[i + 1] === "|") {
      cur += "|";
      i++;
    } else if (s[i] === "|") {
      out.push(cur.trim());
      cur = "";
    } else cur += s[i];
  }
  out.push(cur.trim());
  return out;
}

/**
 * `dir`：这段文字**所在文件**的目录（`/root/notes/`，以 / 结尾）。只有查看器渲染
 * `.md` 文件时才给 —— 那种文件里的相对链接是相对它自己的，得先补成绝对路径
 * （见 `resolveRelative`）。消息里的 markdown 传空串。
 */
/**
 * 解析一整段 markdown。
 *
 * **每次都是整段重解析**，没有增量：流式时 `Markdown.svelte` 一帧调一次
 * （变化先攒着，见那里的 `$effect`）。实测成本（`bun test` 量的，同一台机器）：
 * 4 KB → 0.36 ms、20 KB → 1.2 ms、60 KB → 3.8 ms。也就是说一条 60 KB 的回复
 * 在流式期间会吃掉约 22% 的帧预算 —— 还能接受，而增量解析要做对「列表能跨空行
 * 延续」「引用能嵌套」「没闭合的围栏算到结尾」这几件事，切错一处就是排版错乱。
 * 真到了必须优化的那天再动；**别为了省 3 ms 引入一类渲染 bug**。
 *
 * 已经说完的消息（`done: true`）不受影响：`text` 不再变，`$derived` 不会重算。
 */
export function parse(src: string, dir = ""): Block[] {
  // 只在真有 `\r` 时才归一化：我们的正文绝大多数一个都没有，而 `replace` 每次
  // 都要拷一整段（60 KB 的回复就是白拷 60 KB）。
  const norm = src.includes("\r") ? src.replace(/\r\n?/g, "\n") : src;
  return blocks(norm.split("\n"), dir);
}

function blocks(lines: string[], dir: string): Block[] {
  const out: Block[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];

    if (blank(line)) {
      i++;
      continue;
    }

    // 围栏代码块。没闭合就收到结尾
    const fence = FENCE.exec(line);
    if (fence) {
      const mark = fence[1];
      const pad = indentOf(line);
      const body: string[] = [];
      i++;
      while (i < lines.length) {
        const l = lines[i];
        if (
          l.trim().startsWith(mark[0].repeat(mark.length)) &&
          !l.trim().slice(mark.length).trim()
        ) {
          i++;
          break;
        }
        body.push(dedent(l, pad));
        i++;
      }
      out.push({ t: "code", lang: fence[2], v: body.join("\n") });
      continue;
    }

    const h = HEADING.exec(line);
    if (h) {
      out.push({ t: "h", level: h[1].length, spans: inline(h[2], dir) });
      i++;
      continue;
    }

    // 分隔线要在列表之前判断：`* * *` 和 `- - -` 也能匹配列表
    if (HR.test(line)) {
      out.push({ t: "hr" });
      i++;
      continue;
    }

    // 裸 HTML 块（放在表格之前：`<table>` 那一行没有 `|`，不会互相抢）
    if (HTML_BLOCK.test(line)) {
      const r = htmlBlock(lines, i);
      const v = tidy(r.body.join("\n"));
      if (v) out.push({ t: "html", v });
      i = r.end;
      continue;
    }

    if (isTableStart(lines, i)) {
      const head = cells(line);
      const align: Align[] = cells(lines[i + 1]).map((c) => {
        const l = c.startsWith(":");
        const r = c.endsWith(":");
        return l && r ? "center" : r ? "right" : l ? "left" : null;
      });
      i += 2;
      const rows: Span[][][] = [];
      while (i < lines.length && !blank(lines[i]) && lines[i].includes("|")) {
        const c = cells(lines[i]);
        // 列数对齐表头：少的补空，多的丢掉
        rows.push(head.map((_, k) => inline(c[k] ?? "", dir)));
        i++;
      }
      out.push({
        t: "table",
        align,
        head: head.map((c) => inline(c, dir)),
        rows,
      });
      continue;
    }

    // 引用：连续的 > 行（中间可以有"懒"续行）收成一块，内部递归解析
    if (QUOTE.test(line)) {
      const inner: string[] = [];
      while (i < lines.length && !blank(lines[i])) {
        if (QUOTE.test(lines[i])) inner.push(lines[i].replace(QUOTE, ""));
        else if (isBlockStart(lines, i)) break;
        else inner.push(lines[i]);
        i++;
      }
      out.push({ t: "quote", blocks: blocks(inner, dir) });
      continue;
    }

    const m = ITEM.exec(line);
    if (m) {
      i = list(lines, i, out, dir);
      continue;
    }

    // 段落。走到这里说明当前行不是块起始，所以至少收一行，不会死循环。
    const para: string[] = [];
    while (
      i < lines.length &&
      !blank(lines[i]) &&
      (para.length === 0 || !isBlockStart(lines, i))
    ) {
      para.push(lines[i].trim());
      i++;
    }
    out.push({ t: "p", spans: inline(para.join("\n"), dir) });
  }

  return out;
}

/** 从第 i 行开始收一个列表，推进 out，返回下一个未消费的行号 */
function list(lines: string[], i: number, out: Block[], dir: string): number {
  const first = ITEM.exec(lines[i])!;
  const base = indentOf(lines[i]);
  const ordered = first[3] !== undefined;
  const start = ordered ? parseInt(first[3], 10) : 1;
  const items: Item[] = [];
  let tight = true;

  while (i < lines.length) {
    const m = ITEM.exec(lines[i]);
    if (!m || indentOf(lines[i]) !== base || (m[3] !== undefined) !== ordered)
      break;

    // 内容缩进：标记之后的位置。续行和子列表要缩进到至少这里（宽松一点：base+2）
    const content = Math.min(base + m[0].length, base + 4);
    const body: string[] = [lines[i].slice(m[0].length)];
    i++;

    let sawBlank = false;
    while (i < lines.length) {
      const l = lines[i];
      if (blank(l)) {
        sawBlank = true;
        body.push("");
        i++;
        continue;
      }
      const ind = indentOf(l);
      if (ind >= base + 2) {
        // 缩进的行属于这一项（续行或子块）
        body.push(dedent(l, content));
        sawBlank = false;
        i++;
        continue;
      }
      if (!sawBlank && ind <= base && !isBlockStart(lines, i)) {
        // 懒续行：紧跟着的、没缩进的普通文字
        body.push(l.trim());
        i++;
        continue;
      }
      break;
    }

    // 尾部空行：如果后面紧接着同级的下一项，这个列表是"松"的，但仍是同一个列表
    while (body.length && blank(body[body.length - 1])) body.pop();
    if (sawBlank) {
      const next = ITEM.exec(lines[i] ?? "");
      if (
        next &&
        indentOf(lines[i]) === base &&
        (next[3] !== undefined) === ordered
      )
        tight = false;
    }

    let task: boolean | null = null;
    const tm = /^\[([ xX])\]\s+/.exec(body[0]);
    if (tm) {
      task = tm[1] !== " ";
      body[0] = body[0].slice(tm[0].length);
    }
    if (body.some((b, k) => k > 0 && blank(b))) tight = false;
    items.push({ task, blocks: blocks(body, dir) });

    // 项之间的空行已经被上面的内层循环吃掉了，这里直接看下一行
  }

  out.push({ t: "list", ordered, start, tight, items });
  return i;
}

// ---------------------------------------------------------------------------
// 行内
// ---------------------------------------------------------------------------

const PUNCT = /[!-/:-@[-`{-~]/;
const WORD = /[\p{L}\p{N}]/u;
const URL_RE = /^https?:\/\/[^\s<>()（）「」，。；：！？、]+/;
/** 只放行这些协议。javascript: 等一律当文字 */
export function safeHref(href: string): string | null {
  const h = href.trim();
  // 这几个不是「打开一个地址」，是拿页面的权限执行/读东西 —— 一律不渲染成链接
  if (/^(javascript|data|file|content|blob|about):/i.test(h)) return null;
  // 裸的绝对路径（`![](/Users/x/shot.jpg)`）或家目录路径（`~/.agents/tmp/a.html`）
  // 就是沙箱里的文件：模型常漏写 `preview:`，尤其是桌面宿主模式下截图或临时文件
  // 不在 /workspace 里的时候 —— 不兜的话图片直接消失，只剩 alt。这个 App 里没有
  // 别的「站内相对路径」会出现在回复里。`//host/…` 是协议相对的网址，不算。
  if (/^\/(?!\/)/.test(h) || h === "~" || h.startsWith("~/"))
    return `preview:${h}`;
  // 容忍模型把尖括号套在 preview: 后面的路径上：`preview:</path/to/a.html>`
  const pm = /^preview:\s*<([^<>\r\n]+)>$/i.exec(h);
  if (pm) return `preview:${pm[1]}`;
  // 其余都放行：**用户点一个链接是明确的动作**，App 自定义 scheme
  // （`weixin://`、`androidamap://`、`tel:`…）就该交给系统去挑对应的 App。
  // 这条也是「模型把网址转述在回复里、用户自己点开」的前提 ——
  // 沙箱里没有浏览器，我们也不会替用户打开任何东西。
  return /^[a-z][a-z0-9+.-]*:/i.test(h) ? h : null;
}

const VIDEO_EXT = new Set(["mp4", "webm", "mov", "m4v", "ogv", "mkv"]);
const AUDIO_EXT = new Set([
  "mp3",
  "m4a",
  "aac",
  "wav",
  "ogg",
  "oga",
  "opus",
  "flac",
]);
const IMAGE_EXT = new Set([
  "png",
  "jpg",
  "jpeg",
  "gif",
  "webp",
  "svg",
  "bmp",
  "avif",
  "ico",
  "jfif",
  "tif",
  "tiff",
]);
/** 明确不是图片的文档/网页/源码扩展名（给外链 `![]()` 兜底用） */
const NON_IMAGE_EXT = new Set([
  "html",
  "htm",
  "xhtml",
  "shtml",
  "php",
  "asp",
  "aspx",
  "jsp",
  "md",
  "markdown",
  "mdown",
  "mkd",
  "txt",
  "pdf",
  "json",
  "jsonl",
  "xml",
  "csv",
  "tsv",
  "yaml",
  "yml",
  "toml",
  "log",
  "doc",
  "docx",
  "xls",
  "xlsx",
  "ppt",
  "pptx",
  "zip",
  "tar",
  "gz",
  "tgz",
  "7z",
  "rar",
  "js",
  "mjs",
  "cjs",
  "ts",
  "tsx",
  "jsx",
  "css",
  "scss",
  "less",
  "py",
  "rs",
  "go",
  "java",
  "kt",
  "c",
  "cpp",
  "h",
  "hpp",
  "sh",
  "bash",
  "zsh",
  "sql",
]);

/** 取路径最后一段的小写扩展名；没有扩展名或以 `/` 结尾返回空串 */
function pathExt(url: string): string {
  const clean = url.split(/[?#]/)[0];
  if (!clean || clean.endsWith("/")) return "";
  let path = clean;
  const http = /^https?:\/\/[^/]*(\/.*)?$/i.exec(clean);
  if (http) {
    path = http[1] ?? "";
  } else {
    path = clean.replace(/^preview:(?:\/\/+)?/i, "");
  }
  const base = path.split("/").pop() ?? "";
  const dot = base.lastIndexOf(".");
  if (dot <= 0 || dot === base.length - 1) return "";
  return base.slice(dot + 1).toLowerCase();
}

/** 按扩展名判断媒体类型（图片语法 `![]()` 也用来嵌音视频） */
export function mediaKind(url: string): "image" | "audio" | "video" {
  const ext = pathExt(url);
  if (VIDEO_EXT.has(ext)) return "video";
  if (AUDIO_EXT.has(ext)) return "audio";
  return "image";
}

/**
 * `![alt](href)` 能不能真的按媒体（图 / 音 / 视频）内嵌渲染。
 *
 * 模型经常把网页/文档也写成图片语法（`![游戏预览](preview:~/.../index.html)`、
 * `![诊断报告](preview:/tmp/out.html)`），硬塞进 `<img>` 必然触发 onerror、
 * 显示「图片不见了」。这种地址应该退回普通链接，点开走查看器 / 浏览器。
 *
 * - `preview:` 本地文件：只有明确是图 / 音 / 视频扩展名才内嵌（查看器自己也是按
 *   扩展名判图片的，没有扩展名或非媒体后缀的沙箱文件不可能是内嵌图片）。
 * - `http(s):` 外链：图 / 音 / 视频扩展名放行；明显是网页/文档的扩展名或目录/根域名
 *   退回链接；其余无扩展名路径（图床 API、CDN 缩放链接等）保留图片尝试。
 * - 其它协议（`weixin://`、`mailto:` 等）：不能当图片，退回链接。
 */
export function canEmbedMedia(href: string): boolean {
  const ext = pathExt(href);
  if (IMAGE_EXT.has(ext) || VIDEO_EXT.has(ext) || AUDIO_EXT.has(ext)) {
    return true;
  }
  if (/^preview:/i.test(href)) {
    return false;
  }
  if (/^https?:\/\//i.test(href)) {
    const clean = href.split(/[?#]/)[0];
    const m = /^https?:\/\/[^/]+(\/.*)?$/i.exec(clean);
    const p = m?.[1] ?? "";
    if (!p || p === "/" || p.endsWith("/")) return false;
    if (ext && NON_IMAGE_EXT.has(ext)) return false;
    return true;
  }
  return false;
}

function fallbackLinkLabel(rawHref: string): string {
  const clean = rawHref
    .trim()
    .replace(/^preview:(?:\/\/+)?/i, "")
    .replace(/^<|>$/g, "")
    .split(/[?#]/)[0];
  const seg = clean.split("/").filter(Boolean).pop();
  if (!seg) return rawHref.trim();
  try {
    return decodeURI(seg);
  } catch {
    return seg;
  }
}

/**
 * 沙箱里的绝对路径 → 服务端的 URL（`/sandbox/<钥匙>/…`，见 `store.sandboxKey`）。
 *
 * 在模板里调它会跟踪 `store.sandboxKey`：钥匙到了，链接自己会更新。
 */
export function sandboxPath(guestPath: string): string {
  return `/sandbox/${store.sandboxKey}${encodeURI(guestPath)}`;
}

/**
 * 沙箱网页要在**另一个源**上打开：`sandbox.localhost:<同一个端口>`。
 *
 * 和 App（`127.0.0.1`）同源的话，页面里的脚本能带着 App 的凭据调 `/api`；
 * 所以同源那份被服务端关进 opaque origin，localStorage 之类全不能用。换个源
 * 就两头都好：页面有自己正常的源（存储能用），又碰不到 App 的凭据。见 core
 * `http.rs` 的 `SANDBOX_HOST`。
 *
 * 只给**网页**用（查看器的 iframe）。图片 / 音视频 / 文本是 App 自己取的，
 * 留在同源（拉文本要读响应，跨源还得配 CORS）。
 */
export function sandboxPageUrl(url: string): string {
  if (!url.startsWith("/sandbox/")) return url;
  // 局域网里用手机浏览器开电脑上的核心（`just dev`）时，`sandbox.localhost`
  // 解析到的是**手机自己** —— 打不开。那就留在同源：服务端给同源的沙箱文件
  // 加了 CSP sandbox（opaque origin），照样碰不到 App 的凭据，只是页面用不了
  // localStorage 之类。
  if (!isLoopbackHost(location.hostname)) return url;
  const port = location.port ? `:${location.port}` : "";
  return `${location.protocol}//sandbox.localhost${port}${url}`;
}

/**
 * `preview:` → 服务端的 `/sandbox/<钥匙>/…` 路径。不是这种链接返回 null。
 *
 * 宽松接受几种写法：`preview:/root/a.html`、`preview:///root/a.html`、
 * `preview:~/.agents/a.html`、`preview://~/.agents/a.html`、
 * `preview:a.html`（相对路径按 /workspace 算，和沙箱里的 cwd 一致）。
 */
export function sandboxUrl(href: string): string | null {
  const m = /^preview:(.*)$/i.exec(href.trim());
  if (!m) return null;
  let rest = m[1].replace(/^\/\/+/, "/");
  if (/^~(?:$|[/?#])/.test(rest)) {
    rest = "/" + rest;
  } else if (!rest.startsWith("/")) {
    rest = "/workspace/" + rest;
  }
  const cut = rest.search(/[?#]/);
  const path = cut === -1 ? rest : rest.slice(0, cut);
  const tail = cut === -1 ? "" : rest.slice(cut);
  let decoded = path;
  try {
    decoded = decodeURI(path);
  } catch {
    /* 已经是编码好的或者有坏的 %，原样用 */
  }
  return sandboxPath(decoded) + tail;
}

/**
 * 相对地址 → 所在文件目录下的**沙箱绝对路径**（`/root/notes/a.md`）。
 *
 * 消息里的 `preview:` 链接是模型写的，本来就是绝对路径；而 md **文件**里的
 * `[docs/07](07-debugging.md)`、`![](images/a.png)` 是相对文件自己写的，得先补成
 * 绝对路径，`safeHref` 才会把它当沙箱文件、渲染成能点能看的链接。
 *
 * `dir` 是所在目录（以 `/` 结尾），为空时（消息、思考面板）原样返回。
 */
export function resolveRelative(href: string, dir: string): string {
  const h = href.trim();
  if (!dir || !h) return href;
  // 有协议的、协议相对的、已经是绝对路径的、纯锚点的：都不是「相对」
  if (
    /^[a-z][a-z0-9+.-]*:/i.test(h) ||
    h.startsWith("//") ||
    h.startsWith("/") ||
    h.startsWith("#")
  ) {
    return href;
  }
  const cut = h.search(/[?#]/);
  const path = cut === -1 ? h : h.slice(0, cut);
  const tail = cut === -1 ? "" : h.slice(cut);
  // `.` / `..` 就地折算，和浏览器解相对地址一个意思
  const out: string[] = [];
  for (const seg of (dir + path).split("/")) {
    if (!seg || seg === ".") continue;
    if (seg === "..") out.pop();
    else out.push(seg);
  }
  return `/${out.join("/")}${path.endsWith("/") ? "/" : ""}${tail}`;
}

/**
 * `/sandbox/<钥匙>/root/x.md` → `/root/x.md`（沙箱里的路径）。
 *
 * 查看器渲染 md 时要拿**文件所在目录**当基准去解相对链接，而它手上只有服务端 URL。
 * 不是沙箱地址（附件、外链）返回 null。钥匙不参与匹配，只看形状。
 */
export function sandboxGuestPath(url: string): string | null {
  const m = /^\/sandbox\/[^/?#]+(\/[^?#]*)/.exec(url.split(/[?#]/)[0]);
  if (!m) return null;
  try {
    return decodeURI(m[1]);
  } catch {
    return m[1];
  }
}

export function inline(src: string, dir = "", inLink = false): Span[] {
  const out: Span[] = [];
  let text = "";
  const flush = () => {
    if (text) out.push({ t: "text", v: text });
    text = "";
  };

  let i = 0;
  while (i < src.length) {
    const c = src[i];

    // 转义
    if (c === "\\" && i + 1 < src.length && PUNCT.test(src[i + 1])) {
      text += src[i + 1];
      i += 2;
      continue;
    }

    // 行内代码：n 个反引号开，n 个反引号关
    if (c === "`") {
      let n = 1;
      while (src[i + n] === "`") n++;
      const fence = "`".repeat(n);
      const end = src.indexOf(fence, i + n);
      if (end !== -1) {
        flush();
        let v = src.slice(i + n, end);
        if (v.length > 2 && v.startsWith(" ") && v.endsWith(" "))
          v = v.slice(1, -1);
        out.push({ t: "code", v });
        i = end + n;
        continue;
      }
      text += fence;
      i += n;
      continue;
    }

    // 强调 / 删除线
    if (c === "*" || c === "_" || c === "~") {
      const span = emphasis(src, i, dir, inLink);
      if (span) {
        flush();
        out.push(span.node);
        i = span.end;
        continue;
      }
    }

    // 图片 ![alt](src)：只认沙箱文件和 http(s)；指向网页/文档等非媒体地址时
    // 退回普通链接，避免 `![游戏](preview:.../index.html)` 硬进 <img> 显示「图片不见了」
    if (c === "!" && src[i + 1] === "[") {
      const l = link(src, i + 1);
      if (l) {
        const href = safeHref(resolveRelative(l.href, dir));
        flush();
        if (href && canEmbedMedia(href)) {
          out.push({ t: "img", src: href, alt: l.text });
        } else if (href) {
          const label = l.text.trim()
            ? inline(l.text, dir, true)
            : [{ t: "text" as const, v: fallbackLinkLabel(l.href) }];
          if (inLink) out.push(...label);
          else out.push({ t: "link", href, c: label });
        } else {
          text += l.text;
        }
        i = l.end;
        continue;
      }
    }

    // 链接 [text](url)
    if (c === "[") {
      const l = link(src, i);
      if (l) {
        flush();
        const href = safeHref(resolveRelative(l.href, dir));
        const c2 = inline(l.text, dir, inLink || !!href);
        if (href && !inLink) out.push({ t: "link", href, c: c2 });
        else out.push(...c2);
        i = l.end;
        continue;
      }
    }

    // 自动链接 <https://…>
    if (c === "<" && !inLink) {
      const m = /^<(https?:\/\/[^\s>]+)>/.exec(src.slice(i));
      if (m) {
        flush();
        out.push({ t: "link", href: m[1], c: [{ t: "text", v: m[1] }] });
        i += m[0].length;
        continue;
      }
    }

    // 裸链接：词首的 http(s)://，去掉结尾的标点
    if (
      !inLink &&
      (c === "h" || c === "H") &&
      (i === 0 || !WORD.test(src[i - 1]))
    ) {
      const m = URL_RE.exec(src.slice(i));
      if (m) {
        let url = m[0];
        while (/[.,:;!?'"*_~]$/.test(url)) url = url.slice(0, -1);
        flush();
        out.push({ t: "link", href: url, c: [{ t: "text", v: url }] });
        i += url.length;
        continue;
      }
    }

    text += c;
    i++;
  }
  flush();
  return out;
}

/**
 * 从 i 开始尝试匹配一段强调。失败返回 null（调用方把字符当普通文字）。
 *
 * 规则（CommonMark 的简化版，够 LLM 用）：
 *   - 开标记后面不能是空白，闭标记前面不能是空白
 *   - `_` 两侧是字母数字时不算（snake_case）
 *   - 内容递归解析，所以 `**粗体里的 *斜体***` 能嵌套
 */
function emphasis(
  src: string,
  i: number,
  dir: string,
  inLink = false,
): { node: Span; end: number } | null {
  const c = src[i];
  let n = 1;
  while (src[i + n] === c) n++;

  if (c === "~") {
    if (n !== 2) return null;
  } else if (n > 3) return null;

  const after = src[i + n];
  if (after === undefined || /\s/.test(after)) return null;
  if (c === "_" && i > 0 && WORD.test(src[i - 1])) return null;

  const mark = c.repeat(n);
  let from = i + n;
  for (;;) {
    const run = src.indexOf(mark, from);
    if (run === -1) return null;
    // 闭标记所在的整串。比 n 长时取**最后** n 个 —— 前面多出来的属于
    // 里层：`**粗体 *斜体***` 的 `***` = 里层的 `*` + 外层的 `**`
    let r = n;
    while (src[run + r] === c) r++;
    const end = run + r - n;
    const before = src[run - 1];
    const wordAfter = c === "_" && WORD.test(src[end + n] ?? "");
    if (
      end > i + n &&
      !/\s/.test(before) &&
      !wordAfter &&
      (c !== "~" || r === 2)
    ) {
      const inner = inline(src.slice(i + n, end), dir, inLink);
      const node: Span =
        c === "~"
          ? { t: "del", c: inner }
          : n === 3
            ? { t: "strong", c: [{ t: "em", c: inner }] }
            : n === 2
              ? { t: "strong", c: inner }
              : { t: "em", c: inner };
      return { node, end: end + n };
    }
    from = run + r;
  }
}

/** `[文字](地址)`，文字里允许嵌套方括号，地址里允许成对的圆括号或 `<...>` 包裹 */
function link(
  src: string,
  i: number,
): { text: string; href: string; end: number } | null {
  let depth = 0;
  let j = i;
  for (; j < src.length; j++) {
    if (src[j] === "\\") {
      j++;
      continue;
    }
    if (src[j] === "[") depth++;
    else if (src[j] === "]" && --depth === 0) break;
    else if (src[j] === "\n" && src[j - 1] === "\n") return null;
  }
  if (j >= src.length || src[j + 1] !== "(") return null;

  // CommonMark 尖括号地址：`[文字](<含空格或特殊字符的路径>)`
  if (src[j + 2] === "<") {
    const gt = src.indexOf(">", j + 3);
    if (gt === -1 || src[gt + 1] !== ")") return null;
    const raw = src.slice(j + 3, gt);
    if (/[\r\n<]/.test(raw)) return null;
    return { text: src.slice(i + 1, j), href: raw, end: gt + 2 };
  }

  let paren = 0;
  let k = j + 2;
  for (; k < src.length; k++) {
    const ch = src[k];
    if (ch === "(") paren++;
    else if (ch === ")") {
      if (paren === 0) break;
      paren--;
    } else if (/\s/.test(ch)) return null;
  }
  if (k >= src.length) return null;
  return { text: src.slice(i + 1, j), href: src.slice(j + 2, k), end: k + 1 };
}
