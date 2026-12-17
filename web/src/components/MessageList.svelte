<script lang="ts">
  /**
   * 消息列表。对齐 Claude 的层级：
   *   用户 —— 右侧浅色气泡
   *   助手 —— 左侧无气泡，markdown 全宽
   *   思考 / 工具调用 —— 一行摘要，点开是底部面板
   *
   * 为什么用面板而不是就地展开：中间步骤（尤其 bash 输出）很长，就地展开
   * 会把正文挤没；而且正文是流式的，展开会让内容往下跳。面板是覆盖层，
   * 不参与正文布局。
   *
   * 每个思考、每次工具调用**各开各的面板**，面板里只有它自己。
   */
  import { tick, untrack } from "svelte";
  import {
    wantOlder as olderWanted,
    wantCollapse as collapseWanted,
    insertNow,
  } from "../lib/window";
  import Img from "./Img.svelte";
  import { cubicIn } from "svelte/easing";
  import { fade } from "svelte/transition";
  import type { Message, ToolPart } from "../lib/sse";
  import { sandboxPath } from "../lib/markdown";
  import {
    describeInput,
    describeResult,
    faceOf,
    failed,
  } from "../lib/toolview";
  import Icon from "./Icon.svelte";
  import { openViewer } from "../lib/viewer.svelte.ts";
  import Markdown from "./Markdown.svelte";
  import Sheet from "./Sheet.svelte";
  import ThoughtLine from "./ThoughtLine.svelte";
  import { partFull, type PartFull } from "../lib/partfull";

  let {
    messages,
    /**
     * 排队中（还没发出去）的用户消息。
     *
     * 走**和已经发出去的那条一模一样的气泡**（同一个 snippet、同一套尺寸/
     * 颜色/对齐），只多一圈虚线和一个 ×。`done: false` 就是这个意思 —— 正文
     * 里的用户消息永远是 `true`。
     */
    pending = [],
    /** 把排队的那条从队列里去掉（点那个 ×） */
    ondrop,
    /** 编辑已发出的用户消息并从此处分支出新会话 */
    onfork,
    /**
     * 「我自己刚发了一条」的次数（App 数）。变了就把视口带回尾部。
     *
     * 为什么不能盯 `messages` 自己：服务端往列表里加东西（排队那条被交给模型、
     * 轮询补历史）也会让 `messages` 变 —— 那都是**别人在动**，用户可能正往上翻着
     * 看，一拽就回到尾部。只有这一个回调代表用户自己的动作。
     */
    follow = 0,
    /** 当前会话 id：变了（切会话 / 第一次装载）就把视口落在尾部 */
    session = "",
    /** 服务端还有没有更早的（`App` 说）—— 手上这一段到顶了就自己叫 `onloadearlier` 去要 */
    hasolder = false,
    /** 往上翻到头（或这一窗还不到一屏）时去服务端要一窗更早的。返回 true = 真的拿到了 */
    onloadearlier,
    /** 滚动中先把下一窗拿到手（不动界面）—— 停稳那一刻直接插，不再等一个来回 */
    onprefetch,
    /** 回到底部了：视口之外的旧页可以丢掉了（内存封顶） */
    ontrim,
    /** 一窗多少条（和 `App` 发给服务端的 `tail` 同一个数） */
    step = 10,
  }: {
    messages: Message[];
    pending?: Message[];
    /** 把排队的那条从队列里去掉（点那个 ×） */
    ondrop?: (id: string) => void;
    onfork?: (msg: Message, msgIndex: number, text: string) => Promise<void> | void;
    follow?: number;
    session?: string;
    hasolder?: boolean;
    onloadearlier?: () => Promise<boolean>;
    onprefetch?: () => void;
    ontrim?: () => void;
    step?: number;
  } = $props();

  let scroller: HTMLDivElement | null = $state(null);

  /** 排队那条「虚线变实」的时长（ms）：× 的淡出用它；气泡颜色过渡的 `duration-200` 得是同一个数 */
  const BUBBLE_MS = 200;
  /**
   * 用户气泡的边框和底色。**边框两种状态都在**（发出去是透明的）—— 盒子尺寸
   * 一致，变的只有颜色，见 `userMessage` 上面那段注释。
   */
  const bubbleFrame = (queued: boolean) =>
    `border border-dashed transition-colors duration-200 ${queued ? "border-control bg-bubble/40" : "border-transparent bg-bubble"}`;

  /** 当前打开的面板。一次只有一个。 */
  /*
   * 思考面板存的是 `Part` 里那个 reasoning 的**形状**（不是副本）：流式时它还在
   * 长，面板里要跟着长。`id` / `truncated` / `chars` 是服务端截断时带回来的
   * （见 core 的 `PART_PREVIEW_CHARS`），点开时按 `id` 去 `/api/part` 取全文。
   */
  type ReasoningPart = {
    id: string;
    text: string;
    truncated?: boolean;
    chars?: number;
  };

  let sheet = $state<
    | { kind: "reasoning"; part: ReasoningPart }
    | { kind: "tool"; tool: ToolPart }
    | null
  >(null);

  /**
   * 工具行的展示信息（摘要 / 图标 / 面板标题）**全在 `lib/toolview.ts` 的
   * `faceOf` 里**。
   *
   * 以前这里有 `summarize` / `toolTitle` / `toolIcon` 三个 `switch (t.toolName)`
   * —— 加上 `toolview.ts` 里 `describeInput` 那个，同一个映射写了四遍：加一个
   * 工具要改四处，漏一处就是「摘要对了、图标还是时钟」。
   *
   * 这里只剩「拿参数」这一步（参数可能还在流，见 `summaryArgs`）。
   */
  const face = (t: ToolPart) => faceOf(t, summaryArgs(t));

  /** 折叠行的摘要从流式参数里最多看这么多字符（见 summaryArgs） */
  const SUMMARY_SCAN = 2048;

  /**
   * 折叠行用的参数。
   *
   * **只看开头那一段**：这一行只要命令 / 路径 / `content` 这种排在前面的短字段，
   * 而且每来一小段参数就会重算一次 —— 对整段 inputText 跑，模型用 edit 写一个
   * 30KB 的文件就是几千次 × 30KB。新建文件的那个 `content` 就在开头（path 只有
   * 几个字符），这一截里照样认得出。
   *
   * 除了只扫前 `SUMMARY_SCAN` 个字符，**每帧最多解析一次**：参数是一片一片流过来
   * 的，`face()` 在一次渲染里可能被要两次（摘要 + 图标），而 Svelte 每来一个 delta
   * 就重跑一次渲染 —— 一帧里能来十几片。做法和 `panelArgs` / `Markdown` 一样：
   * 变化先攒着，下一帧算一遍（`partialArgs` 的解析结果按 `toolCallId` 存着，
   * 同一份文本不会算两次）。
   */
  const summaryCache = new Map<
    string,
    { n: number; args: Record<string, unknown> }
  >();
  /** 这一帧里攒下的、参数还在流的工具（下一帧统一解析） */
  const summaryPending = new Map<string, ToolPart>();
  /** 只为了在 rAF 解析完之后让那几行重渲染一次 */
  let summaryVersion = $state(0);
  let summaryRaf = 0;

  function summaryArgs(t: ToolPart): Record<string, unknown> {
    // 参数已经完整了（`tool-input-available` 之后）：直接给它，不用缓存
    if (t.input !== undefined) return t.input as Record<string, unknown>;

    // 读一下版本号：rAF 里算完之后它会变，于是读它的那几行（工具行的摘要和图标）
    // 下一帧重跑一次渲染 —— 这**就是**「攒一帧」的实现（不读它就没有更新信号）。
    void summaryVersion;

    const hit = summaryCache.get(t.toolCallId);
    // 缓存和当前文本对得上：直接用
    if (hit && hit.n === t.inputText.length) return hit.args;

    // 对不上：排进这一帧的待算队列，统一在下一帧算（一帧里来多少片都只算一次）
    summaryPending.set(t.toolCallId, t);
    summaryRaf ||= requestAnimationFrame(() => {
      summaryRaf = 0;
      for (const p of summaryPending.values()) {
        if (p.input !== undefined) {
          summaryCache.delete(p.toolCallId);
          continue;
        }
        summaryCache.set(p.toolCallId, {
          n: p.inputText.length,
          args: partialArgs(p.inputText.slice(0, SUMMARY_SCAN)),
        });
      }
      summaryPending.clear();
      summaryVersion++;
    });

    // 第一次见到这个工具：别让那一行空着，当场算一遍（每个工具一辈子就这一次）
    if (hit) return hit.args;
    const args = partialArgs(t.inputText.slice(0, SUMMARY_SCAN));
    summaryCache.set(t.toolCallId, { n: t.inputText.length, args });
    return args;
  }

  $effect(() => () => cancelAnimationFrame(summaryRaf));

  /**
   * 从还没写完的参数 JSON 里抠出已经出现的字段。
   *
   * 工具参数是一片一片流过来的（`{"command":"apk add py`…），等完整
   * JSON 才显示的话，模型写长命令那几秒工具行是空的。字符串字段取到
   * 目前为止的内容，数字字段写完了才取。
   */
  function partialArgs(text: string): Record<string, unknown> {
    if (!text) return {};
    try {
      return JSON.parse(text);
    } catch {
      /* 没写完，下面逐个抠 */
    }
    const out: Record<string, unknown> = {};
    for (const m of text.matchAll(/"(\w+)"\s*:\s*"((?:[^"\\]|\\.)*)/g)) {
      // 末尾可能是半个转义（`\`），去掉再解
      const raw = m[2].replace(/\\(u[0-9a-fA-F]{0,3})?$/, "");
      try {
        out[m[1]] = JSON.parse(`"${raw}"`);
      } catch {
        out[m[1]] = raw;
      }
    }
    for (const m of text.matchAll(/"(\w+)"\s*:\s*(-?\d+)\s*[,}]/g))
      out[m[1]] = Number(m[2]);
    return out;
  }

  /** 参数还在流式时从半截 JSON 里抠（见 partialArgs） */
  const argsOf = (t: ToolPart) =>
    (t.input ?? partialArgs(t.inputText)) as Record<string, unknown>;

  /**
   * 面板里那份参数。面板要**完整**的参数（不能像折叠行那样只看开头），而参数还在
   * 流式时每来一小段就整段解析一遍 —— 模型用 edit 写一个 30KB 的文件就是几千次 ×
   * 30KB。和 Markdown 同一个办法：变化先攒着，一帧解析一次。打开面板那一下在
   * `openTool` 里同步算好，第一帧就对。
   */
  let panelArgs = $state<Record<string, unknown>>({});
  let argsRaf = 0;
  $effect(() => {
    const t = sheet?.kind === "tool" ? sheet.tool : null;
    if (!t) return;
    if (t.input !== undefined) {
      panelArgs = t.input as Record<string, unknown>;
      return;
    }
    void t.inputText;
    argsRaf ||= requestAnimationFrame(() => {
      argsRaf = 0;
      panelArgs = argsOf(t);
    });
  });
  $effect(() => () => cancelAnimationFrame(argsRaf));

  /**
   * 首屏那些 part 是**截断过**的（服务端把 reasoning / 正文截到 400 字、工具参数
   * 截到 200 字/字段，见 core 的 `PART_PREVIEW_CHARS` / `LONG_FIELD_CHARS`）。
   * 点开面板的这一刻才去取全文 —— 90% 的消息一辈子没人点开，那部分字节从来不用传。
   *
   * `full` 是「已经取到的完整内容」，key 是 part id（`r3` / 工具调用 id）。
   * **一个 part 一条请求**，服务端一次把 `text` / `output` / `input` 里被截过的
   * 字段都给回来 —— 输入输出都长的工具也只有一次往返。
   *
   * 取回来之前，面板里先显示截断的那份 + 一行「载入中」，不会白屏。
   *
   * **按会话分桶**（`full[session][id]`）：`r3` / `t3` 是 `ChatMessage` 的下标，
   * 每条会话都有。只按裸 id 存的话，在会话 A 点开过 `r3` 再切到 B 点开 `r3`，
   * 面板里显示的是 A 的那段思考（而且 `needFull` 看到「已经有了」连请求都不发）。
   * 这个组件切会话时**不重建**（`App` 只按 `messages` 空不空挂它），所以桶一定
   * 得自己清 —— 切会话那一刻把别的会话的桶丢掉（见下面那个 `$effect`）。
   */
  let fullBySession = $state<Record<string, Record<string, PartFull>>>({});
  /** 当前会话那一桶（读的地方都走它） */
  let full = $derived(fullBySession[session] ?? {});
  let loading = $state<string | null>(null);

  /** 面板要打开的 part 只要有字段被截过，就补一次全文 */
  async function needFull(
    id: string,
    hasHiddenOutput: number | undefined,
    inputTruncated: boolean | undefined,
  ) {
    if (
      (hasHiddenOutput === undefined && !inputTruncated) ||
      full[id] !== undefined
    )
      return;
    const sid = session;
    loading = id;
    const got = await partFull(id, sid);
    if (Object.keys(got).length)
      fullBySession = {
        ...fullBySession,
        [sid]: { ...(fullBySession[sid] ?? {}), [id]: got },
      };
    if (loading === id) loading = null;
  }

  /**
   * 切会话：**关掉面板、丢掉别的会话的全文桶**。
   *
   * 面板里存的是 part / tool 的**引用**（思考面板跟着流式长就是因为这个）——
   * 切走之后那个对象属于上一条会话，继续开着只会显示别人的内容。桶也一样：
   * 留着就是内存里常驻几条会话的工具输出。
   */
  // —— 复制 & 编辑分支 ——
  let copiedKey = $state<string | null>(null);
  let copyTimer: ReturnType<typeof setTimeout> | undefined;

  async function copyText(key: string, text: string) {
    if (!text) return;
    let ok = false;
    if (navigator.clipboard?.writeText) {
      try {
        await navigator.clipboard.writeText(text);
        ok = true;
      } catch {
        /* 非 HTTPS 局域网 / WebView 降级到 execCommand */
      }
    }
    if (!ok) {
      try {
        const ta = document.createElement("textarea");
        ta.value = text;
        ta.setAttribute("readonly", "");
        ta.style.position = "fixed";
        ta.style.opacity = "0";
        ta.style.pointerEvents = "none";
        document.body.appendChild(ta);
        ta.select();
        ok = document.execCommand("copy");
        document.body.removeChild(ta);
      } catch {
        ok = false;
      }
    }
    if (ok) {
      copiedKey = key;
      clearTimeout(copyTimer);
      copyTimer = setTimeout(() => {
        if (copiedKey === key) copiedKey = null;
      }, 1500);
    }
  }

  /** 助手消息里最后一段非空正文（供复制用） */
  function finalAssistantText(msg: Message): string {
    for (let i = msg.parts.length - 1; i >= 0; i--) {
      const p = msg.parts[i];
      if (p.type === "text" && p.text.trim()) return p.text.trim();
    }
    return "";
  }

  let editingId = $state<string | null>(null);
  let editText = $state("");
  let editError = $state("");
  let forking = $state(false);

  function startEdit(msg: Message, text: string) {
    editingId = msg.id;
    editText = text;
    editError = "";
  }

  function cancelEdit() {
    editingId = null;
    editText = "";
    editError = "";
    forking = false;
  }

  async function submitEdit(msg: Message, msgIndex: number) {
    const next = editText.trim();
    const hasAttachments = msg.parts.some(
      (p) => p.type === "image" || p.type === "file",
    );
    if (!next && !hasAttachments) return;
    if (!onfork || forking) return;
    forking = true;
    editError = "";
    try {
      await onfork(msg, msgIndex, next);
      cancelEdit();
    } catch (e) {
      editError = e instanceof Error ? e.message : "分支失败，请重试";
      forking = false;
    }
  }

  function focusEdit(node: HTMLTextAreaElement) {
    node.focus();
    node.setSelectionRange(node.value.length, node.value.length);
  }

  $effect(() => {
    void session;
    untrack(() => {
      sheet = null;
      fullBySession = {};
      loading = null;
      editingId = null;
      editText = "";
      editError = "";
      forking = false;
      // 摘要缓存也是按 id 存的，而且只在「参数还在流」的那几秒有用
      summaryCache.clear();
      summaryPending.clear();
    });
  });

  $effect(() => () => clearTimeout(copyTimer));

  /**
   * 打开工具面板。只认 `tool` 这个引用 —— 面板里要显示的结果 / 状态 / 失败判定
   * 全在它身上，不需要那条消息（以前还传了个 `msg` 留着，从没读过）。
   */
  function openTool(tool: ToolPart) {
    panelArgs = full[tool.toolCallId]?.input ?? argsOf(tool);
    sheet = { kind: "tool", tool };
    const sid = session;
    void needFull(tool.toolCallId, tool.chars, tool.inputTruncated).then(() => {
      // 取回来之后只更新「正开着的这个面板」，别去动别人的
      const got = fullBySession[sid]?.[tool.toolCallId]?.input;
      if (got && sheet?.kind === "tool" && sheet.tool === tool) panelArgs = got;
    });
  }

  function openReasoning(part: ReasoningPart) {
    sheet = { kind: "reasoning", part };
    void needFull(part.id, part.truncated ? 1 : undefined, undefined);
  }

  /**
   * 「离底部多近算贴着底」（px）。两处用同一个数：列表的贴底判定（`onscroll`）
   * 和工具输出里的跟尾（`followTail`）—— 同一个含义别写两个值。
   *
   * 不能太小：流式时内容刚长高一截、滚动事件还没派发，一算就超过阈值，会把
   * 「程序刚滚到底」误判成「用户往上翻了」，之后再也不会跟。
   * 消息底部增加了操作按钮栏（约 34–40px），适当放宽贴底阈值到 80px，
   * 避免视觉上已经在最底时因为按钮栏高度略超 48px 而漏掉贴底判定。
   */
  const NEAR_BOTTOM = 80;

  /**
   * 输出在长的时候跟到最底下，像终端一样。
   *
   * 只在"本来就在底部"时跟：用户往上翻着看前面的输出，就别把他拽回去。
   */
  function followTail(node: HTMLElement) {
    const sc = node.closest(".overflow-y-auto") as HTMLElement | null;
    if (!sc) return;
    const gap = () => sc.scrollHeight - sc.scrollTop - sc.clientHeight;
    let atBottom = gap() < NEAR_BOTTOM;
    const onScroll = () => (atBottom = gap() < NEAR_BOTTOM);
    const mo = new MutationObserver(() => {
      if (atBottom) sc.scrollTop = sc.scrollHeight;
    });
    sc.addEventListener("scroll", onScroll, { passive: true });
    mo.observe(node, { childList: true, characterData: true, subtree: true });
    return {
      destroy() {
        mo.disconnect();
        sc.removeEventListener("scroll", onScroll);
      },
    };
  }

  /** diff 按行染色 */
  const diffLine = (l: string) => {
    if (l.startsWith("+") && !l.startsWith("+++")) return "text-ok";
    if (l.startsWith("-") && !l.startsWith("---")) return "text-bad";
    if (l.startsWith("@@") || l.startsWith("+++") || l.startsWith("---"))
      return "text-faint";
    return "text-muted";
  };

  // —— 贴底 ——
  //
  // 监听 messages.length / parts.length 再滚到底有两个问题：
  //   1. 流式输出时文字在同一个 part 里变长，长度不变 → 不跟
  //   2. 用户往上翻着看，来一个新 part 就被硬拽回底部
  // 现在：在底部附近才算"贴着"；内容或容器尺寸一变（流式长高、键盘弹起、
  // 输入框长高），贴着就跟到底。用 ResizeObserver，不用每个 delta 都跑。
  let content: HTMLDivElement | null = $state(null);

  const toBottom = () => {
    if (!scroller) return;
    scroller.scrollTop = scroller.scrollHeight;
    // 同步 lastTop：否则内容曾缩高/收窗后，下一次异步 scroll 事件里
    // `el.scrollTop < lastTop - 1` 会把程序滚到底误判成用户往上翻而解除贴底。
    lastTop = scroller.scrollTop;
    // 观察层跟着刷一下（`gap` 是推导出来的）：不刷的话「回到最新」要等下一个
    // 滚动事件才收起来。
    measure();
  };

  /** 点「回到最新」：跟用户自己滚到底一个效果 */
  const jumpToLatest = () => {
    pinned = true;
    toBottom();
  };

  /**
   * 「回到最新」那个光圈按钮的收放：200ms、`cubicIn`（**先慢后快**）。
   *
   * 缓动用的是 `1-(1-t)³` 的镜像 `t³`：前 1/5 时间只走 0.8%、最后 1/5 走 48.8% ——
   * 圈先摆在那儿几乎不动，最后一下阖进那个点（跟面板/抽屉那条“松手回位”
   * 的曲线刚好反向）。想回到先快后慢：`cubicIn` 换 `cubicOut`。
   *
   * 为什么不用 `svelte/transition` 的 `scale`：它把整个按钮（连里头的箭头）
   * 一起缩，圈变小的时候箭头也在变小。这里要的是**圈变小、箭头大小不变** ——
   * 所以外层圈照常缩，里面的箭头**反着缩**（`1/t`）：
   *
   *   - 箭头是圈的子元素，它自己的 transform 在圈的局部坐标里；
   *   - 两条动画同一个 duration / easing，且在**同一批**里创建（Svelte 对同一批
   *     过渡按同样的时间点采样、连缓动值都一样），逐帧乘积恰好是 1 ——
   *     屏幕上箭头一直是 18px，不会一屏一帧地抖；
   *   - 圈上有 `overflow-hidden`，所以箭头最后是被**圈裁掉**的（像光圈阖上），
   *     而不是自己缩没；
   *   - **只有箭头淡出**（`opacity: t`），外圈不淡（默认就是 1）：不然收到最后一帧
   *     是箭头中心剩下一个雪亮的白点，比圈本身还显眼（实测就是这个问题）。
   *     外圈全程不透明也刚好让人看清“圈一直在阖”，最后它自己缩没了。
   *     两边都写就是平方（箭头会比圈暗得快），所以只能写一边 —— 写箭头这一边。
   *
   * `1/t` 封顶到 50：t 已经小到圈不足 1px 时，箭头再大也是被裁得什么都不剩，
   * 但没必要让浏览器去摆弄一个几万像素的元素。
   */
  const APERTURE_MS = 200;
  function aperture(
    node: HTMLElement,
    { inverse = false }: { inverse?: boolean } = {},
  ) {
    return {
      duration: APERTURE_MS,
      easing: cubicIn,
      css: (t: number) =>
        inverse
          ? `transform: scale(${1 / Math.max(t, 1 / 50)}); opacity: ${t}`
          : `transform: scale(${t})`,
    };
  }

  let lastTop = 0;

  // —— 窗口化 ——
  //
  // 两层窗口，别搞混：
  //
  //   1. **手里有多少** —— `messages`（`App` 管的）。首屏只和服务端要尾巴上那
  //      一窗（`tail`），往上翻到头再去要更早的一窗（`onloadearlier`）。
  //   2. **挂多少进 DOM** —— `limit`（这里管的）。长对话不能把几百条消息全挂
  //      进 DOM（节点数和内存都线性涨），所以只渲染最后 `limit` 条；往上翻先放
  //      手上还没挂的（`extra += step`），手上没有了才去服务端要。
  //
  // 三层结构，**只有一个地方动它**。以前是四个地方各写各的（`onscroll` /
  // `fillViewport` / 切会话 / `ResizeObserver`），彼此的约束靠注释维系 ——
  // 「收窗口」和「不够一屏就接着要」那次一收一要地打起来就是这么来的：
  //
  //   观察层（滚动 / 尺寸事件里，**只记事实**）  scrollTop / contentH / viewH / pinned / settled
  //   意图层（`$derived`，**纯计算**）            wantOlder（该往前要）/ wantCollapse（该收）
  //   落地层（**一个** `$effect`）                收窗口 → 预取 → 插入 + 补偿
  //
  // 于是 `ResizeObserver` 只**量**尺寸、切会话只管「回到尾部」—— 收窗口交给落地层
  // （换一条会话，`pinned` 一置真，`wantCollapse` 自己就成立了）。
  //
  // 这里的「条」是**消息**（用户/助手），不是工具调用：一个回合的思考、
  // 工具、正文都是同一条助手消息里的 parts。所以 10 条 = 5 个回合。
  //
  // `content-visibility: auto` 只省布局/绘制，**不省 DOM 节点** —— 封顶靠这个。
  /** 滚动停下来多久算「停住了」（没有 `scrollend` 的内核用它兜底） */
  const IDLE_MS = 150;

  // —— 观察层：只记事实，不做决定 ——
  let scrollTop = $state(0);
  let contentH = $state(0);
  let viewH = $state(0);
  /**
   * 贴底（跟着最新内容走）。**只有用户往上翻才取消** —— 理由见 `onscroll` 里那段。
   */
  let pinned = $state(true);
  /**
   * 这一轮滚动停稳了没有。动界面必须等它为真：插入要写 `scrollTop`，而程序化写
   * `scrollTop` 会把手机上手势正在进行的惯性滑动掐掉（见 `loadEarlier`）。
   */
  let settled = $state(true);
  /**
   * 量过尺寸没有。**没量过之前一个决定都不做**：`contentH` / `viewH` 初始都是 0，
   * 「这一窗还不够一屏」会白白成立一次 —— 实测那一拉是在首帧乱序的时机插进去的，
   * 接着就被落地层的「收窗口」收掉（换掉挂出来的那 10 条 → DOM 一抖 `scrollTop`
   * 被夹成 0），补偿再照着失真后的位置写，界面就停在顶部了。
   */
  let measured = $state(false);
  /**
   * 最后 `step` 条挂出来有多高（px）—— 收窗口的判据。
   *
   * 为什么不用 `contentH > viewH`（那个更直接）：它**会跟着 `extra` 变**，于是和
   * 「不够一屏就接着要」互相触发 —— 内容高度在视口附近时一收一要地空转（实测
   * 5 秒里落地层跑了 139 次、`extra` 在 0/10 之间来回跳）。换成「**收完之后**
   * 还装得满一屏吗」就不动了：这个量只跟最后那几条自己的高度有关。
   */
  let tailH = $state(0);
  let idleTimer: ReturnType<typeof setTimeout> | undefined;
  /**
   * `loadEarlier` 正在跑：别重入（滚动事件很密，落地层也会反复跑）。
   *
   * `$state`：它一落下，落地层得**再看一眼** —— 一窗插完还在离顶两屏以内（这一窗
   * 不高）就接着要下一窗。以前靠插入引起的滚动事件把 `settled` 拨一下顺带重跑，
   * 现在滑动中就插，没有那一下了。
   */
  let loadingEarlier = $state(false);
  /**
   * 浏览器有原生 scroll anchoring（Chromium / Android WebView / Firefox 都有）：
   * 往视口上方插内容时它自己补 `scrollTop`，我们一个字都不用写 —— 滑动中也能插。
   * 见 `lib/window.ts` 的 `insertNow`。
   */
  const ANCHORING =
    typeof CSS !== "undefined" && CSS.supports("overflow-anchor", "auto");

  // —— 意图层：全是纯推导 ——
  /** 离底部多远（px）。除了 `pinned` 还要它：决定要不要显「回到最新」 */
  let gap = $derived(contentH - scrollTop - viewH);
  /**
   * 往上翻多放出来的条数（`step` 的整数倍）。
   *
   * 整个窗口化只有这一个「要记住」的量：`limit = step + extra`。它只被写两处，
   * 而且都在落地层那条路上 —— 收（`extra = 0`）和 `loadEarlier` 放（`+= step`）。
   */
  let extra = $state(0);
  let limit = $derived(step + extra);
  let start = $derived(Math.max(0, messages.length - limit));
  /**
   * 挂出来的这一段 + 排队中的那几条（画在正文末尾）。合在一个数组里给**同一个**
   * each —— 理由见模板里那段注释（虚线变实要复用同一个节点）。
   */
  let shown = $derived([...messages.slice(start), ...pending]);
  /** 观察层的那几个数（策略函数的入参，见 `lib/window.ts`） */
  let facts = $derived({
    measured,
    hasOlder: hasolder,
    start,
    pinned,
    scrollTop,
    contentH,
    viewH,
    extra,
    loadingEarlier,
    tailH,
  });
  /** 该往前要了（手上还有没挂出来的，或服务端还有更早的，而且用户正看着顶那一带） */
  let wantOlder = $derived(olderWanted(facts));
  /** 该把往上的窗口收回去（贴底、收完还装得满一屏、没有正在跑的加载） */
  let wantCollapse = $derived(collapseWanted(facts));
  /** 现在插不会动到视口（停稳了，或者浏览器会替我们钉住） */
  let canInsert = $derived(
    insertNow({ settled, scrollTop, anchoring: ANCHORING }),
  );

  /**
   * 「回到最新」的显示门槛（px）。
   *
   * 比 `NEAR_BOTTOM`（80，判贴底）大一截：80 那块是「差不多就在底部」的
   * 缓冲区，一进去按钮就冒出来会显得毛躁。
   */
  const JUMP_GAP = 120;
  let showJump = $derived(!pinned && gap > JUMP_GAP);

  /**
   * 只有用户**往上**翻才取消贴底。
   *
   * 每次滚动都按「离底部多远」重算的话：程序刚把列表滚到底，滚动事件
   * 还没派发，内容又长了一截（流式时很常见），事件里一算离底部超过
   * 48px，就误判成用户往上翻了 —— 之后再也不跟，回复结束时停在半截。
   */
  function onscroll() {
    const el = scroller!;
    scrollTop = el.scrollTop;
    contentH = el.scrollHeight;
    viewH = el.clientHeight;
    if (gap < NEAR_BOTTOM) pinned = true;
    else if (el.scrollTop < lastTop - 1) pinned = false;
    lastTop = el.scrollTop;
    // 还在滚：贴在 0 上 / 没有 anchoring 时落地层只**预取**、等停稳再插（见 `insertNow`）
    settled = false;
    clearTimeout(idleTimer);
    idleTimer = setTimeout(() => {
      settled = true;
    }, IDLE_MS);
  }

  /** 量一次尺寸（挂载后、尺寸变化时）—— 只写观察层，不做决定 */
  function measure() {
    const el = scroller;
    if (!el) return;
    scrollTop = el.scrollTop;
    contentH = el.scrollHeight;
    viewH = el.clientHeight;
    tailH = tailHeight();
    measured = true;
  }

  /** 最后 `step` 条（含之间的间距）从第一条的顶到最后一条的底，有多少 px */
  function tailHeight(): number {
    const kids = content?.children;
    if (!kids || kids.length < step) return 0;
    const tail = [...kids].slice(-step);
    const first = tail[0].getBoundingClientRect().top;
    const last = tail[tail.length - 1].getBoundingClientRect().bottom;
    return last - first;
  }

  async function loadEarlier() {
    if (loadingEarlier || !scroller || !content) return;
    loadingEarlier = true;
    // 用户要看更早的了 —— 别再贴底：拉的时候内容一变高，`ResizeObserver` 看见
    // `pinned` 就可能把我们拽回尾部（白拉一窗，视口还跳一下）。

    // 锚定当前视口里**最上面那条消息**，补完看它**上面**多出来多少。
    //
    // 为什么不用「补进来多少高度就补多少 scrollTop」（以前就是那么干的）：
    // 那个写法默认「这期间容器高度只因为补窗变过」—— 锚点法不依赖任何前提，
    // 只认那一条消息自己的位置（只有**它上面**多出来的东西会移动它）。
    //
    // 量的是它在**内容里**的位置（离内容顶多远），不是在视口里的：现在滑动中也会插，
    // 而 `await` 那一路上用户还在滑 —— 视口位置的变化里混着用户自己滑的那段，拿它
    // 当「漂移」去补，就是把用户往回拽（还顺手掐掉惯性）。内容位置只有插入会改。
    const kids = [...content.children];
    const edge = scroller.getBoundingClientRect().top;
    const offsetOf = (el: Element) =>
      el.getBoundingClientRect().top - edge + scroller!.scrollTop;
    const anchor = kids.find((el) => el.getBoundingClientRect().bottom > edge);
    const before = anchor ? offsetOf(anchor) : 0;

    // 手上还有没挂出来的就先挂出来；到顶了才去服务端要一窗。
    //
    // **窗口先放大，再去要**（顺序不能反）：反过来的话，服务端那一窗插进数组时
    // 「挂出来的那一段」会整个换一批 —— 首屏窗口是 10 条，插完还是 10 条但内容
    // 错位（`start = messages.length - limit` 跟着挪），Svelte 于是把节点挪来挪去。
    // 实测那一抖会把 `scrollTop` 夹到 0，而参照消息的位置也跟着失真（量出 -4298），
    // 补偿照着它写就把视口送回了顶部。先放大窗口，插进来的新内容就只是**加在
    // 现有节点上面**，谁也不动。
    let grew = false;
    try {
      if (start > 0) {
        extra += step;
        grew = true;
      } else if (hasolder && onloadearlier) {
        extra += step;
        grew = (await onloadearlier()) || grew;
      }
    } finally {
      if (grew) {
        await tick();
        if (anchor) {
          // 浏览器自己的 **scroll anchoring** 一般已经把视口钉住了 —— 这时一个字也别写：
          // 程序化地改 `scrollTop` 会把手机上手势正在进行的惯性滑动**挡掉**，用户那边
          // 就是「滑到一半突然停了，而且停的不是刚才看的地方」。
          //
          // 它没兜住只有两种情况：内核没有 anchoring，或者插入那一刻贴在 0 上（anchoring
          // 在 0 不生效）。后者认得出来：钉住了的话 `scrollTop` 至少多了 `grown`，不可能
          // 还是 0。这两种才自己补，补的就是锚点上面多出来的那段。
          const grown = offsetOf(anchor) - before;
          if (grown > 1 && (!ANCHORING || scroller.scrollTop < 1))
            scroller.scrollTop += grown;
        }
        lastTop = scroller.scrollTop;
      }
      loadingEarlier = false;
    }
  }

  // —— 落地层：唯一动界面、唯一动 `extra` 的地方 ——
  //
  // 顺序要紧：**先收再要**（反过来会打架，见 `wantCollapse` 的注释）。
  $effect(() => {
    if (wantCollapse) {
      extra = 0;
      // 视口之外那堆旧页也一起收掉（`App` 那边的内存封顶）
      ontrim?.();
      return;
    }
    if (!wantOlder || loadingEarlier) return;
    // 插了会动到视口（贴在 0 上 / 没有 anchoring，得自己写 `scrollTop`，而那会把手机上
    // 正在进行的惯性滑动掐掉）：先只**预取**（不动界面），等停稳再插。
    if (!canInsert) {
      onprefetch?.();
      return;
    }
    void loadEarlier();
  });

  // 贴底就跟着内容长（流式、插入都不例外）；不贴底一动不动。
  // 尺寸变化也走这条 —— 视口一变高，贴底的人该跟着到底。
  //
  // `pinned` 只**读**（`untrack`）：它一变就 `toBottom()` 的话，用户自己往下滚到
  // 离底 48px 以内就会被一把拽到最底（实测就是那个「在底部几行往下滑会跳变到最底」）。
  // 原来只有尺寸变化才跟 —— 保持那个行为。
  $effect(() => {
    void contentH;
    void viewH;
    if (untrack(() => pinned && !loadingEarlier)) toBottom();
  });

  // `scrollend` 有就用它（惯性滑完立刻发，比 150ms 准）；老内核靠那个超时兜底。
  $effect(() => {
    const el = scroller;
    if (!el) return;
    const on = () => {
      clearTimeout(idleTimer);
      settled = true;
    };
    el.addEventListener("scrollend", on);
    return () => el.removeEventListener("scrollend", on);
  });

  // `ResizeObserver` 只**量**：尺寸一变就把观察层刷新一遍，决定交给落地层。
  $effect(() => {
    if (!scroller || !content) return;
    const ro = new ResizeObserver(() => measure());
    ro.observe(scroller);
    ro.observe(content);
    measure();
    return () => ro.disconnect();
  });

  // —— 为什么不给消息加 `content-visibility: auto` ——
  //
  // 给「已经说完的」消息加 `content-visibility: auto` + `contain-
  // intrinsic-size: auto 6rem` 能省离屏消息的布局/绘制，但**加上类的那一帧**
  // 会先把元素按 6rem 量一遍：回复很长时（它露在视口里的只是一小截），浏览器
  // 判定这条「对用户不重要」，整条被跳过、塌成 96px，滚动容器的 scrollHeight
  // 跟着缩，scrollTop 被夹到新上限 —— 视口就跳回这条消息的**开头**。
  // 高度下一帧会恢复，**夹掉的 scrollTop 不会**。数字：
  //
  //   加类前 scrollTop=12371 scrollHeight=12956
  //   加类后 scrollTop=1238  scrollHeight=1838   ← 跳回消息开头
  //
  // 而「说完话」正好就是 `msg.done` 翻 true、这条消息拿到类的那一刻，所以
  // 每次回复结束都跳一次。省下的那点绘制不值这个 bug —— DOM 本来就只挂
  // 最后 `step` 条（见下面的窗口化），封顶靠它，不靠 content-visibility。

  // 自己发了消息 / 切了会话 → 回到尾部。
  //
  // **只认这两件事**，不能盯 `messages` 的长度：排队那条被交给模型
  //（`data-queued-delivered` → App 里 `messages.push`）、轮询把服务端的新历史换上
  //（`loadMessages`）都会动这个数组，而那是服务端在动 —— 用户正往上翻着看的时候，
  // 一拽就回到尾部。实测：流式里往上翻着读，紧接着第二句被交给模型的那一刻，
  // 视口从 top=0 直接被写到最底（调用栈就落在下面这两行上）。
  $effect(() => {
    void follow;
    pinned = true;
    toBottom();
  });

  let lastSession = $state("");
  $effect(() => {
    if (session === lastSession) return;
    lastSession = session;
    pinned = true;
    // 切会话 → 挂出来的窗口收回来（否则新会话只显示尾巴那几条）。
    // **不能盯 `messages[0]`**：往上翻一窗也会换掉它（服务端那一窗插到前面），
    // 那时候把窗口收回去等于刚翻出来的又收起来了。
    // 这里不用自己收：`pinned` 一置真，落地层的 `wantCollapse` 就成立了。
    toBottom();
  });
</script>

<!-- 用户消息的气泡。**排队中那条也走这里** —— 同一个气泡、同一套尺寸、
     颜色、对齐，只多一圈虚线；× 挂在气泡**左边**（那个位置本来就是空的：
     用户消息贴右）。挂出去而不是挤进去，气泡的宽度就和发出去的一模一样。

     边框**两种状态都有**，发出去的那条只是透明（`bubbleFrame`）：以前只有排队
     那条带 1px 边，发出去边一去掉气泡就宽、高各少 2px（实测 66×46 → 64×44），
     贴底的列表里顶边往下一挪、文字贴着 84% 上限时还会重新折行 —— 看着就是
     「跳一下」。现在只有颜色变（虚线淡掉、底色变实），盒子一像素都不动。 -->
{#snippet userMessage(msg: Message, msgIndex: number)}
  {@const atts = msg.parts.filter(
    (p) => p.type === "image" || p.type === "file",
  )}
  {@const text = msg.parts
    .map((p) => (p.type === "text" ? p.text : ""))
    .join("")}
  {@const queued = !msg.done}
  {@const editing = editingId === msg.id}
  {@const copyKey = `u:${msg.id}`}
  <div
    class="flex flex-col items-end gap-1.5 self-end {editing
      ? 'w-full max-w-[92%] sm:max-w-[84%]'
      : 'max-w-[84%]'}"
  >
    {#if editing}
      <div
        class="flex w-full flex-col gap-2.5 rounded-card border border-control bg-surface p-3"
      >
        <textarea
          use:focusEdit
          bind:value={editText}
          rows={Math.min(8, Math.max(2, editText.split("\n").length))}
          disabled={forking}
          onkeydown={(e) => {
            if (e.key === "Escape") {
              e.preventDefault();
              cancelEdit();
            } else if ((e.metaKey || e.ctrlKey) && e.key === "Enter") {
              e.preventDefault();
              void submitEdit(msg, msgIndex);
            }
          }}
          placeholder="编辑消息，将从此处分支出一条新对话…"
          class="w-full resize-y bg-transparent text-base leading-6 text-fg outline-none placeholder:text-faint"
        ></textarea>
        {#if editError}
          <p class="text-meta text-bad">{editError}</p>
        {/if}
        <div class="flex items-center justify-between gap-2">
          <span class="text-meta text-faint">将新建分支会话</span>
          <div class="flex items-center gap-2">
            <button
              type="button"
              onclick={cancelEdit}
              disabled={forking}
              class="rounded-full px-3 py-1 text-meta text-muted hover:text-fg disabled:opacity-50"
            >
              取消
            </button>
            <button
              type="button"
              onclick={() => void submitEdit(msg, msgIndex)}
              disabled={forking || (!editText.trim() && atts.length === 0)}
              class="rounded-full bg-fg px-3.5 py-1 text-meta font-medium text-ink disabled:opacity-40"
            >
              {forking ? "分支中…" : "发送并分支"}
            </button>
          </div>
        </div>
      </div>
    {:else}
      {#if atts.length > 0}
        <div class="relative flex max-w-full flex-col items-end gap-2">
          {#if queued}{@render dropBtn(msg.id)}{/if}
          <div class="flex flex-wrap justify-end gap-2">
            {#each atts as a (a.id)}
              {#if a.type === "image"}
                <!-- 点开看大图：和回复里的图片同一个查看器（Viewer.svelte） -->
                <button
                  type="button"
                  onclick={() => openViewer(a.url, a.name, "image")}
                  aria-label="查看大图：{a.name}"
                  class="block max-w-full overflow-hidden rounded-card border border-hairline"
                >
                  <Img
                    src={a.url}
                    alt={a.name}
                    class="block max-h-48 max-w-full object-cover"
                  />
                </button>
              {:else}
                <span
                  class="flex items-center gap-1.5 rounded-card bg-bubble px-3 py-2 text-meta text-fg"
                >
                  <Icon name="file" size={16} class="shrink-0 text-muted" />
                  <span class="max-w-52 truncate">{a.name}</span>
                </span>
              {/if}
            {/each}
          </div>
          {#if text}
            <p
              class="max-w-full rounded-card px-3.5 py-2.5 text-base leading-6 whitespace-pre-wrap break-words
                     {bubbleFrame(queued)}"
            >
              {text}
            </p>
          {/if}
        </div>
      {:else}
        <p
          class="relative max-w-full rounded-card px-3.5 py-2.5 text-base leading-6 whitespace-pre-wrap break-words
                 {bubbleFrame(queued)}"
        >
          {text}
          {#if queued}{@render dropBtn(msg.id)}{/if}
        </p>
      {/if}
      {#if !queued}
        <div class="flex items-center gap-1 self-start pl-0.5 text-faint">
          {#if text}
            <button
              type="button"
              onclick={() => void copyText(copyKey, text)}
              aria-label={copiedKey === copyKey ? "已复制" : "复制消息"}
              title={copiedKey === copyKey ? "已复制" : "复制"}
              class="tap-y grid size-7 place-items-center rounded-full hover:bg-surface hover:text-fg"
            >
              <Icon
                name={copiedKey === copyKey ? "check" : "copy"}
                size={15}
              />
            </button>
          {/if}
          {#if onfork}
            <button
              type="button"
              onclick={() => startEdit(msg, text)}
              aria-label="编辑并分支"
              title="编辑并新建分支"
              class="tap-y grid size-7 place-items-center rounded-full hover:bg-surface hover:text-fg"
            >
              <Icon name="pencil" size={14} />
            </button>
          {/if}
        </div>
      {/if}
    {/if}
  </div>
{/snippet}

{#snippet dropBtn(id: string)}
  <!-- 发出去的那一刻淡出（和气泡的颜色过渡同一个时长），不是凭空消失 -->
  <button
    transition:fade={{ duration: BUBBLE_MS }}
    onclick={() => ondrop?.(id)}
    aria-label="从队列里去掉"
    title="从队列里去掉"
    class="absolute top-1/2 -left-7 grid size-5 -translate-y-1/2 place-items-center rounded-full
           bg-ink text-fg ring-1 ring-hairline"
  >
    <Icon name="close" size={11} />
  </button>
{/snippet}

<!-- 底部留白 = 输入区高度 + 一点余量：输入区是浮在上面的，
     不留够的话最后一条消息永远有半截压在卡片下面。 -->
<div
  bind:this={scroller}
  {onscroll}
  class="h-full overflow-y-auto overscroll-y-contain px-4 pt-[calc(var(--hdr)+var(--fade-top))] pb-[calc(var(--composer-h,0px)+1rem)]"
>
  <div bind:this={content} class="flex selectable flex-col gap-6">
    <!-- 排队中（还没发出去）的那几条**接在同一个 each 里**（`shown`），不另开一个：
       发出去时 App 用**同一个 id** 把它挪进 `messages`，同一个 key → Svelte 复用
       同一个节点，只是 `done` 翻了 —— 于是颜色能真的过渡（虚线淡掉、底色变实）。
       分两个 each 的话是旧节点销毁、新节点创建，什么过渡都谈不上。 -->
    {#each shown as msg, idx (msg.id)}
      {#if msg.role === "user"}
        {@render userMessage(msg, start + idx)}
      {:else}
        <div class="flex flex-col gap-2.5 text-base leading-relaxed">
          {#each msg.parts as part, i (i)}
            {#if part.type === "text"}
              <Markdown text={part.text} />
            {:else if part.type === "reasoning"}
              <!-- 一行：它此刻在想什么。点开面板看全文。
                   **纯空白的不画**：网关（opencode-go → deepseek-v4.1-flash）偶尔会为
                   「这步根本没想」（`reasoning_tokens` = 0）的步骤发一条只有空格的思考
                   占位，落库就成了 `reasoning: " "`（全库 245 条）。核心那边已经不再
                   收这种（`Delta::reasoning_text` 挡掉了），但**历史里的还在**，所以
                   这里再挡一道 —— 否则界面上一整行「思考」、点开是个空面板。
                   判据用 `trim()`：`ThoughtLine` 对空白文本也会兜底成「思考」。 -->
              {#if part.text.trim()}
                {@const live = !msg.done && i === msg.parts.length - 1}
                <button
                  onclick={() => openReasoning(part)}
                  class="flex w-full items-center gap-2 px-2.5 py-0.5 text-left"
                >
                  <Icon name="sparkle" size={16} class="shrink-0 text-faint" />
                  <ThoughtLine text={part.text} {live} />
                  <Icon
                    name="chevron"
                    size={15}
                    class="ml-auto shrink-0 text-faint"
                  />
                </button>
              {/if}
            {:else if part.type === "tool"}
              {@const tool = part}
              <!-- 失败的行整行染红（图标 + 摘要）：16px 的淡灰图标单独变红，
                 在一列工具行里扫不出来；面板里失败的标题和正文本来也是红的。
                 右边的 › 不跟着红 —— 它是“点得开”，跟成功失败无关。
                 判定走 toolview 的 `failed()`，和面板同一个函数。 -->
              {@const bad = failed(tool)}
              <button
                onclick={() => openTool(tool)}
                class="flex w-full items-center gap-2 px-2.5 py-0.5 text-left"
              >
                <Icon
                  name={face(tool).icon}
                  size={16}
                  class="shrink-0 {bad ? 'text-bad' : 'text-faint'}"
                />
                <span class="truncate text-sm {bad ? 'text-bad' : 'text-muted'}"
                  >{face(tool).summary(summaryArgs(tool))}</span
                >
                {#if tool.state !== "output" && !msg.done}
                  <span class="shrink-0 text-meta text-faint">运行中</span>
                {/if}
                <Icon
                  name="chevron"
                  size={15}
                  class="ml-auto shrink-0 text-faint"
                />
              </button>
            {:else if part.type === "error"}
              <p class="text-code text-bad">错误：{part.text}</p>
            {/if}
          {/each}
          <!-- 流里的 `data-warning`（输出被长度上限截断 / LLM 重试中）。
               放在 parts 之外：`parts` 的下标必须和服务端的 `view_parts_len`
               对齐（`keepParts` 靠它），见 `Message.warnings` 的注释。
               用量不显示（Claude 没有，看着啰嗦）；警告必须显示 ——
               否则「输出被截断」这种中途停下的提示是隐形的。 -->
          {#each msg.warnings ?? [] as w, i (i)}
            <p class="text-code text-warn">⚠️ {w}</p>
          {/each}
          {#if msg.retryWarning}
            <p class="text-code text-warn">⚠️ {msg.retryWarning}</p>
          {/if}
          {#if msg.done}
            {@const replyText = finalAssistantText(msg)}
            {#if replyText}
              {@const copyKey = `a:${msg.id}`}
              <div class="flex items-center gap-1 pt-0.5 text-faint">
                <button
                  type="button"
                  onclick={() => void copyText(copyKey, replyText)}
                  aria-label={copiedKey === copyKey ? "已复制" : "复制回复"}
                  title={copiedKey === copyKey ? "已复制" : "复制最后一段回复"}
                  class="tap-y grid size-7 place-items-center rounded-full hover:bg-surface hover:text-fg"
                >
                  <Icon
                    name={copiedKey === copyKey ? "check" : "copy"}
                    size={15}
                  />
                </button>
              </div>
            {/if}
          {/if}
        </div>
      {/if}
    {/each}
  </div>
</div>

<!-- 「回到最新」：往上翻着看历史时，输出还在往下长 —— 给一个一步回到尾部的
     入口（没有它就只能一路划回去，或者等下一轮把它顶走）。

     尺寸 / 圆角 / 图标字号跟输入卡片里那两个圆按钮**一模一样**
     （`size-9` + `rounded-full` + 18px 图标）—— 同一个 App 里同一类控件不该有两种大小。
     底色和边框则跟**输入卡片本身**一致（`bg-surface/92` + `border-control`）：
     它是浮在正文上的，底下有字经过时透出一点点才看得出是个浮层；
     但透太多就变成“糊了一层”的脏块（试过 /85：正文直接读过圆钮，像没盖住），
     92% 是刚刚好那档。
     （卡片里那两个圆按钮是 `bg-control`、没有边 —— 照抄它们就只能是个实心疙瘩。）
     只有图标没有文字（`aria-label` / `title` 顶上），就跟停止键一样。

     出现 / 消失走 `aperture`（见上面那段）：圈从**一个点**长出来、收回去也小到那个点
     再没，而里头的箭头**一直 18px** —— 圈阖到比箭头还小时把它裁掉。
     **外圈全程不透明，只有箭头淡出**：否则最后一帧是箭头中心一个雪亮的白点，
     比圈还显眼（实测）。
     200ms / `cubicIn`（先慢后快：前 1/5 时间只走 0.8%，最后 1/5 走 48.8%），
     圈先摆在那儿几乎不动，最后一下阖进那个点。
     缩放中心是元素自己的中心（`transform-origin` 默认 50% 50%），左右两边等速往中间收。
     圈要 `overflow-hidden` 才能把箭头裁掉；而它和箭头是两层，各管各的缩放。

     `absolute` 挂在 App 的 `main`（`absolute inset-0`）上，所以宽屏有侧边栏
     时它跟着**对话区**居中，不是整个窗口居中。底部避让用跟滚动容器 padding
     同一个值（`--composer-h`）—— 输入卡片的高度一变，两边一起动。 -->
{#if showJump}
  <button
    type="button"
    onclick={jumpToLatest}
    aria-label="回到最新"
    title="回到最新"
    class="absolute bottom-[calc(var(--composer-h,0px)+1.25rem)] left-1/2 z-10 size-9 -translate-x-1/2
           rounded-full text-fg"
  >
    <!-- 圈：底色 + 跟输入卡片同一条边。它是缩的那一层，也负责裁里面的箭头 -->
    <span
      transition:aperture
      class="grid size-9 place-items-center overflow-hidden rounded-full border border-control
             bg-surface/92"
    >
      <!-- 箭头：反着缩，屏幕上尺寸不变。包一层是为了让它居中、并且不参与圈那条
           transition；这层**就是 18px**（跟图标一样大）—— 36px 的话它的中心和
           圈的中心会差半个「边框 + grid 居中」的量（实测中心抖 1px）。 -->
      <span transition:aperture={{ inverse: true }} class="block size-[18px]">
        <Icon name="down" size={18} />
      </span>
    </span>
  </button>
{/if}

{#snippet fields(
  title: string,
  list: { key: string; text: string; block: boolean }[],
)}
  <div class="flex flex-col gap-1.5">
    <span class="text-meta text-faint">{title}</span>
    {#each list as f}
      {#if f.block}
        <div class="flex flex-col gap-1">
          <span class="font-mono text-meta text-muted">{f.key}</span>
          <pre
            class="rounded-xl bg-hairline-soft px-3 py-2.5 font-mono text-code leading-5 whitespace-pre-wrap break-all">{f.text}</pre>
        </div>
      {:else}
        <p class="font-mono text-code leading-5 break-all">
          <span class="text-muted">{f.key}</span>
          {f.text}
        </p>
      {/if}
    {/each}
  </div>
{/snippet}

{#if sheet}
  {#if sheet.kind === "reasoning"}
    {@const rp = sheet.part}
    <!-- 全文取回来了就用它；没有（还在取、或者服务端说没截断）就用手上这份。
         存的是 part 本身而不是文本副本：思考还在流式时打开，面板里也跟着长。 -->
    {@const rtext = full[rp.id]?.text ?? rp.text}
    <Sheet title="思考" onclose={() => (sheet = null)}>
      <div class="flex flex-col gap-2 text-ui leading-6 text-fg/90">
        {#if loading === rp.id}
          <p class="text-meta text-faint">载入全文…</p>
        {:else if rp.truncated && full[rp.id] === undefined}
          <!-- 取失败了（离线 / 服务端没这个 part）：明确说一声，别让人以为思考就这么短 -->
          <p class="text-meta text-warn">
            只显示了前 {rp.text.length} 字（原文 {rp.chars} 字），全文没取到
          </p>
        {/if}
        <Markdown text={rtext} />
      </div>
    </Sheet>
  {:else}
    <!-- 存成 const：sheet 是 $state，在 onclick 闭包里 TS 收窄不了 -->
    {@const t = sheet.tool}
    <!-- 全文取回来了就拿它替掉截断的那份，`describeResult` 的判定（failed / diff）
         也跟着用全文 —— 否则一个 400 字之后才有 `[exit 1]` 的命令会被判成成功 -->
    {@const toolFull = full[t.toolCallId]?.output}
    <!-- 首屏的 output 是**空串**（服务端只给了 `chars`，正文没传，见 core 的
         `OUTPUT_ON_WIRE`）。所以「有没有可取的结果」看 `chars`，不只看 output 在不在：
         没取到全文之前不渲染结果区，只显示「载入全文…」，别给一个空白的 `<pre>`。 -->
    {@const res =
      toolFull !== undefined
        ? describeResult(t, toolFull)
        : t.chars !== undefined
          ? null
          : describeResult(t)}
    {@const inp = describeInput(t, panelArgs)}
    <Sheet title={faceOf(t, panelArgs).title} onclose={() => (sheet = null)}>
      <div class="flex flex-col gap-4">
        {#if inp.primary}
          <pre
            class="rounded-xl bg-hairline-soft px-3 py-2.5 font-mono text-code leading-5 whitespace-pre-wrap break-all">{inp.primary}</pre>
        {/if}
        {#if inp.params.length}
          <!-- 主行之外的参数（bash 的 timeout、read 的 offset/limit、edit 新建时的全文 …） -->
          {@render fields("参数", inp.params)}
        {/if}

        {#if res}
          <!-- 结果：模型收到的原文，原样（退出码、截断、续读位置都在正文里） -->
          <div class="flex flex-col gap-2">
            <span class="text-meta {res.failed ? 'text-bad' : 'text-faint'}">
              {t.state === "output" ? "模型收到的结果" : "运行中…"}
            </span>
            {#if loading === t.toolCallId}
              <p class="text-meta text-faint">载入全文…</p>
            {:else if (t.chars !== undefined || t.inputTruncated) && full[t.toolCallId] === undefined}
              <!-- 取失败了（离线 / 服务端没这个 part）：明确说一声，别让人以为没有内容。
                   注意**不能说「只显示了前 N 字」**：首屏根本不传 output 正文
                   （见 core 的 `OUTPUT_ON_WIRE`），面板里此刻一个字都没显示。 -->
              <p class="text-meta text-warn">
                全文没取到（原文 {t.chars ?? 0} 字）
              </p>
            {/if}

            {#each res.images as img}
              <!-- 工具返回的图：展示原图（沙箱路由），模型看的是缩放后的那份 -->
              <Img
                src={sandboxPath(img)}
                alt="工具返回的图片"
                class="max-h-80 w-auto self-start rounded-xl bg-hairline-soft object-contain"
              />
            {/each}

            {#if res.diff}
              <div
                class="overflow-x-auto rounded-xl bg-hairline-soft px-3 py-2.5 font-mono text-code leading-5"
              >
                {#each res.text.split("\n") as line}
                  <p class="whitespace-pre {diffLine(line)}">{line || " "}</p>
                {/each}
              </div>
            {:else}
              <pre
                use:followTail
                class="font-mono text-code leading-5 whitespace-pre-wrap break-all {res.failed
                  ? 'text-bad'
                  : ''}">{res.text}</pre>
            {/if}
          </div>
        {:else if t.state === "streaming"}
          <p class="text-sm text-muted">执行中…</p>
        {/if}
      </div>
    </Sheet>
  {/if}
{/if}
