/**
 * 「回合跑完了，停止键还在」—— 这条测试盯的是流的**身份**。
 *
 * 真实 bug（2026-11）：流身份和状态挤在同一个 `$state` 里（`{k:"live", run}`）。
 * `$state` 是**深代理** —— 存进去的对象读回来是新的 Proxy，`run === me` 永远为假，
 * 于是收尾时那句
 *
 *     if (view.run === me) view = { k: "idle" };
 *
 * 恒不成立：停止键永远亮着，`load` 的 `if (!busy)` 门也一直关着（轮询白转）。
 *
 * 现在身份活在 `Live` 的普通私有字段里，`kind` 那个 `$state` 只装字符串。
 * 这里同时钉两件事：
 *
 *   1. 深代理确实会把这个判断弄坏（反例：别把身份塞回 `$state`）
 *   2. `Live` 真的能一边收流一边被切走，切回来接着收完
 */

import { describe, expect, test } from "bun:test";
import { derived, get, proxy, set, state } from "svelte/internal/client";
import { Chat } from "../src/lib/chat.svelte.ts";
import type { Message } from "../src/lib/sse";

/** 复刻旧写法：`deep` 决定身份是不是塞在深代理里 */
function oneTurn(deep: boolean): boolean {
  type V = { k: "idle" | "live"; run?: { controller: AbortController } };
  const make = (v: V) => state(deep ? proxy(v) : v);
  const view = make({ k: "idle" });
  const running = derived(() => get(view).k === "live");

  const me = { controller: new AbortController() };
  set(view, { k: "live", run: me }, deep);

  const cur = get(view);
  if (cur.k === "live" && cur.run === me) set(view, { k: "idle" }, deep);

  return get(running);
}

// ---------------------------------------------------------------------------
// 假网络：一个由测试自己往里推帧的 SSE 流
// ---------------------------------------------------------------------------

type Pusher = {
  push: (o: unknown) => void;
  done: () => void;
  closed: () => boolean;
};

/** 装一个 fetch：`/api/chat` 给可控的流，别的接口给空 JSON */
function fakeFetch() {
  const pushers: Record<string, Pusher> = {};
  const encoder = new TextEncoder();
  let aborted = 0;

  globalThis.fetch = (async (input: RequestInfo | URL, init?: RequestInit) => {
    const url = String(input);
    if (!url.startsWith("/api/chat")) {
      // `/api/session` 之类：一个空会话（`load` 只在 `messages` 空时才发）
      return new Response(
        JSON.stringify({
          messages: [],
          from: 0,
          rev: "r1",
          busy: false,
          queued: [],
          session: "",
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }
    const sid = (JSON.parse(String(init?.body)) as { session: string }).session;
    let ctrl: ReadableStreamDefaultController<Uint8Array> | null = null;
    let isClosed = false;
    const body = new ReadableStream<Uint8Array>({
      start(c) {
        ctrl = c;
      },
      cancel() {
        isClosed = true;
        aborted++;
      },
    });
    // 真的 `fetch` 会在 signal abort 时把 body 掐掉（我们的假实现得自己接上，
    // 不然「淘汰」那条路测不出「流真的断了」）
    init?.signal?.addEventListener("abort", () => {
      if (isClosed) return;
      isClosed = true;
      aborted++;
      ctrl?.error(new DOMException("aborted", "AbortError"));
    });
    const send = (s: string) => {
      if (isClosed) return;
      ctrl?.enqueue(encoder.encode(`data: ${s}\n\n`));
    };
    pushers[sid] = {
      push: (o) => send(JSON.stringify(o)),
      done: () => {
        isClosed = true;
        ctrl?.close();
      },
      closed: () => isClosed,
    };
    return new Response(body, { status: 200 });
  }) as typeof fetch;

  return { pushers, aborted: () => aborted };
}

/** 让微任务 / 宏任务跑一轮（流是异步的） */
const settle = () => new Promise((r) => setTimeout(r, 0));

const start = (messageId = "m1") => ({ type: "start", messageId });

describe("流的身份", () => {
  test("深代理（$state）：run !== me，停止键收不掉（旧 bug 的样子）", () => {
    expect(oneTurn(true)).toBe(true);
  });

  test("普通字段：身份保得住，流收完就回到 idle", () => {
    expect(oneTurn(false)).toBe(false);
  });
});

describe("切走再切回，流不断", () => {
  test("切到别的会话：流不 abort，消息接着长；切回来还是 live，最后自己收尾", async () => {
    const net = fakeFetch();
    const chat = new Chat();

    chat.show("s1");
    void chat.send("你好", []);
    await settle();
    const p = net.pushers["s1"]!;
    p.push(start());
    p.push({ type: "text-start", id: "t1" });
    p.push({ type: "text-delta", id: "t1", delta: "你" });
    await settle();

    const s1 = chat.get("s1")!;
    expect(s1.kind).toBe("live");
    expect(s1.messages.at(-1)!.parts).toEqual([
      { type: "text", id: "t1", text: "你" },
    ]);
    // 收尾之后 `load()` 会用服务端那份（这里是空的）换掉数组，所以这里先抓住
    // 这条消息本身 —— 要验的是「它被收尾了」，不是「数组还在」
    const assistant = s1.messages.at(-1)!;

    // —— 切走 ——
    chat.show("s2");
    await settle();
    expect(net.aborted()).toBe(0); // **没有**断流：这是这次改造的全部意义
    expect(s1.kind).toBe("live");
    expect(chat.viewing).toBe("s2");
    expect(chat.get("s2")).toBeTruthy();

    // 切走期间模型继续说话（服务端本来就不看有没有人听）
    p.push({ type: "text-delta", id: "t1", delta: "好，世界" });
    await settle();
    expect(s1.messages.at(-1)!.parts).toEqual([
      { type: "text", id: "t1", text: "你好，世界" },
    ]);

    // —— 切回来 ——
    chat.show("s1");
    expect(chat.current).toBe(s1);
    expect(s1.kind).toBe("live"); // 逐字还在流，不是轮询出来的快照

    p.done();
    await settle();
    await settle();
    expect(s1.kind).toBe("idle");
    expect(s1.run).toBeNull();
    expect(assistant.done).toBe(true);
    chat.close();
  });

  test("正在看的会话永远不淘汰；超了上限丢最久没看的那条（并断它的流）", async () => {
    const net = fakeFetch();
    const chat = new Chat();

    chat.show("a");
    void chat.send("a", []);
    await settle();
    net.pushers["a"]!.push(start());
    net.pushers["a"]!.push({ type: "text-start", id: "t" });
    await settle();
    const a = chat.get("a")!;
    expect(a.kind).toBe("live");

    // 再看三条：a 是最久没看的（而且不是正在看的）
    chat.show("b");
    chat.show("c");
    chat.show("d");
    expect(chat.get("a")).toBeUndefined();
    expect(net.aborted()).toBe(1); // 断的是本地那条流，服务端照跑
    expect(chat.get("b")).toBeTruthy();
    expect(chat.get("c")).toBeTruthy();
    expect(chat.get("d")).toBeTruthy();
    chat.close();
  });

  test("切回一条不在热集合里的会话：按 remote 走轮询（兜底路径还在）", async () => {
    const net = fakeFetch();
    const chat = new Chat();
    chat.show("x");
    await settle();
    // 服务端说它在跑
    globalThis.fetch = (async () =>
      new Response(
        JSON.stringify({
          messages: [],
          from: 0,
          rev: "r2",
          busy: true,
          queued: [],
          session: "x",
        }),
        { status: 200 },
      )) as unknown as typeof fetch;
    await chat.get("x")!.load();
    expect(chat.get("x")!.kind).toBe("remote");
    expect(chat.get("x")!.running).toBe(true);
    chat.close();
    void net;
  });
});

describe("刷新后自动附着 + 发消息撞上：一条会话同时只能有一条流", () => {
  /**
   * 真实踩到（2026-12）：刷新页面时上一轮还在跑 → `load()` 看到 `busy` →
   * `maybeAttach()` 连上 `/api/session/stream`；紧接着用户发消息，`deliver()`
   * 又订阅 `/api/chat` —— 两边拿到的是**同一个回合的同一个广播**。以前两边
   * 各推一条助手消息、各写各的 delta，界面上同一个回合同时出现**两个流式气泡**。
   */
  test("附着的流先连上、deliver 后到：旧流被掐掉，只留一条助手消息", async () => {
    const encoder = new TextEncoder();
    type Ctrl = ReadableStreamDefaultController<Uint8Array>;
    const mk = () => {
      let ctrl: Ctrl | null = null;
      let closed = false;
      const body = new ReadableStream<Uint8Array>({
        start(c) {
          ctrl = c;
        },
        cancel() {
          closed = true;
        },
      });
      return {
        body,
        push(o: unknown) {
          if (!closed)
            ctrl?.enqueue(encoder.encode(`data: ${JSON.stringify(o)}\n\n`));
        },
        closed: () => closed,
        wire: (init?: RequestInit) => {
          init?.signal?.addEventListener("abort", () => {
            if (closed) return;
            closed = true;
            try {
              ctrl?.error(new DOMException("aborted", "AbortError"));
            } catch {
              /* 已经关了就算了 */
            }
          });
        },
      };
    };

    let attach = mk();
    let chatStream = mk();
    globalThis.fetch = (async (
      input: RequestInfo | URL,
      init?: RequestInit,
    ) => {
      const url = String(input);
      if (url.startsWith("/api/session/stream")) {
        attach.wire(init);
        // 迟到订阅的第一帧：本段助手消息在完整视图里的下标 + 重放
        attach.push({ type: "data-stream-base", data: { viewIndex: 1 } });
        attach.push({ type: "start", messageId: "am1" });
        return new Response(attach.body, {
          status: 200,
          headers: { "x-vercel-ai-ui-message-stream": "v1" },
        });
      }
      if (url.startsWith("/api/chat")) {
        chatStream.wire(init);
        chatStream.push({ type: "start", messageId: "m2" });
        return new Response(chatStream.body, { status: 200 });
      }
      // `/api/session`：服务端说这个回合还在跑 → 前端会去自动附着
      return new Response(
        JSON.stringify({
          messages: [],
          from: 0,
          rev: "r1",
          busy: true,
          queued: [],
          session: "s1",
        }),
        { status: 200, headers: { "content-type": "application/json" } },
      );
    }) as typeof fetch;

    const chat = new Chat();
    chat.show("s1");
    await settle();
    await settle();
    const s1 = chat.get("s1")!;
    // 附着已经连上、已经在往一条助手消息里写了
    expect(s1.kind).toBe("live");
    attach.push({ type: "text-start", id: "r1" });
    attach.push({ type: "text-delta", id: "r1", delta: "旧流" });
    await settle();
    expect(s1.messages.filter((m) => m.role === "assistant").length).toBe(1);

    // 用户发消息：`deliver` 的 `/api/chat` 后到
    void chat.send("你好", []);
    await settle();
    await settle();

    const assistants = s1.messages.filter((m) => m.role === "assistant");
    expect(assistants.length).toBe(1); // 半截气泡撤掉了，不是两条
    expect(attach.closed()).toBe(true); // 旧的那条流被掐了
    expect(chatStream.closed()).toBe(false);

    // 新流接着写：只写这一条
    chatStream.push({ type: "text-start", id: "t2" });
    chatStream.push({ type: "text-delta", id: "t2", delta: "新流" });
    await settle();
    expect(s1.messages.filter((m) => m.role === "assistant").length).toBe(1);
    expect(s1.messages.at(-1)!.parts).toEqual([
      { type: "text", id: "t2", text: "新流" },
    ]);
    chat.close();
  });
});

describe("两路并发：用量 / 排队不串会话", () => {
  /**
   * 以前用量和「排队交出去了」走的是 `lib/sse.ts` 里的**全局** sink
   *（`onUsage` / `onQueuedDelivered`）—— 没有 sid。两条会话同时跑的时候，
   * B 的 `data-usage` 会写到 A 的圆环上，A 的排队项会被挪进 B 的正文。
   * 现在由 `Live` 自己收（`consume` 的 `onChunk`），它知道自己是哪条。
   */
  test("A、B 交错到达：各自只涨自己的用量", async () => {
    const net = fakeFetch();
    const chat = new Chat();
    const usage = (n: number) => ({
      type: "data-usage",
      data: {
        input: n,
        uncached_input: n,
        cache_read: 0,
        cache_write: 0,
        output: n,
        reasoning: 0,
        total: n * 2,
        cache_hit_ratio: null,
        session: {
          input: n,
          uncached_input: n,
          cache_read: 0,
          cache_write: 0,
          output: n,
          reasoning: 0,
          calls: 1,
          cache_reported_input: 0,
          cache_hit_ratio: null,
        },
      },
    });

    chat.show("a");
    void chat.send("a", []);
    await settle();
    chat.show("b");
    void chat.send("b", []);
    await settle();

    net.pushers["a"]!.push(start());
    net.pushers["b"]!.push(start());
    // 交错：A 的、B 的、B 的、A 的
    net.pushers["a"]!.push(usage(10));
    net.pushers["b"]!.push(usage(99));
    net.pushers["b"]!.push(usage(98));
    net.pushers["a"]!.push(usage(11));
    await settle();

    expect(chat.get("a")!.usage!.last.input).toBe(11);
    expect(chat.get("b")!.usage!.last.input).toBe(98);
    chat.close();
  });

  test("A 的排队项被交付：挪进 A 的正文，B 的一根头发都不动", async () => {
    const net = fakeFetch();
    const chat = new Chat();

    // 两条会话各有一个「排队中」
    chat.queue.items = [
      { id: "q-a", sid: "a", parts: [{ type: "text", id: "u", text: "qa" }] },
      { id: "q-b", sid: "b", parts: [{ type: "text", id: "u", text: "qb" }] },
    ];
    chat.show("a");
    const b = chat.live("b"); // 让 B 也活在表里（下面要验它没被动过）
    void chat.send("x", []);
    await settle();
    net.pushers["a"]!.push(start());
    // 服务端说：A 的 q-a 交给模型了
    net.pushers["a"]!.push({
      type: "data-queued-delivered",
      data: { ids: ["q-a"] },
    });
    await settle();

    const a = chat.get("a")!;
    expect(a.messages.some((m) => m.id === "q-a")).toBe(true);
    expect(b.messages.some((m) => m.id === "q-b")).toBe(false);
    expect(chat.queue.items.map((q) => q.id)).toEqual(["q-b"]);
    chat.close();
  });
});

describe("新会话第一句：在途的 /api/session 不能冲掉正在流的助手气泡", () => {
  /**
   * 真实踩到（反复修了几次的那个「第一次说话不流式、第二次才正常」）：
   *
   * 新会话第一句的时序是这样：
   *
   *   1. `POST /api/sessions` 建出 id（`#adopt`）；
   *   2. `/api/chat` 发出去了，首帧还没到 / 还没进 `#runStream` → 本地 `kind` 还是
   *      `idle`（不是 `live`）；
   *   3. 服务端 `begin_turn` → WS 的 `turn_active` 立刻到 → `App` 的 effect
   *      `chat.syncAll()` → `Live.load()` 看见 `busy === false`，发 `/api/session`；
   *   4. `/api/chat` 首帧到了：`deliver` 里 `page.sent++`、推了用户气泡 + 一条
   *      正在写的助手气泡，`#runStream` 把 `kind` 置成 `live`；
   *   5. 第 3 步那份 `/api/session` 回来：`#stale` 认出来了（`sent` 变了）→ 丢掉，
   *      但它在 `finally` 里那个「合并掉了、回来再补一次」的重试**重新取的 sent**，
   *      于是不再是 stale；重试直接递归 `Pager.load`，**绕开了 `Live.load` 开头的
   *      `busy` 门**。
   *   6. 服务端那份此刻只有用户消息（助手那条还在流、没落库）→ `applyWindow`
   *      把整份 `messages` 换成 1 条 —— 正在写 delta 的助手气泡**从数组里没了**，
   *      后面的 delta 全写进一个不在数组里的对象 → 界面一动不动；
   *   7. 流收完 `finally` 里 `load()` 拿到服务端那份，正文**整段一次性**出现。
   *
   * 修法：`Pager.load` 多收一个 `blocked`（`Live` 传 `() => this.busy`），
   * **回包落地那一刻**再问一次 —— 正在收流时窗口归流所有，这份回包丢掉，
   * 流收尾时 `Live` 自己会再对一次账。
   */
  test("在途的 /api/session 在流式期间落地：丢掉，助手气泡继续写 delta", async () => {
    const encoder = new TextEncoder();
    let releaseSession: (() => void) | null = null;
    let sessionCalls = 0;

    type Ctrl = ReadableStreamDefaultController<Uint8Array>;
    let chatCtrl: Ctrl | null = null;
    let chatClosed = false;

    globalThis.fetch = (async (
      input: RequestInfo | URL,
      init?: RequestInit,
    ) => {
      const url = String(input);
      if (url.endsWith("/api/sessions") && init?.method === "POST") {
        return new Response(JSON.stringify({ id: "s-new" }), { status: 200 });
      }
      if (url.startsWith("/api/chat")) {
        const body = new ReadableStream<Uint8Array>({
          start(c) {
            chatCtrl = c;
          },
          cancel() {
            chatClosed = true;
          },
        });
        return new Response(body, { status: 200 });
      }
      if (url.startsWith("/api/session?")) {
        sessionCalls++;
        // 第一份：先挂着（模拟「发消息之前就出去了、回来得晚」）
        if (sessionCalls === 1) {
          await new Promise<void>((r) => (releaseSession = r));
        }
        // 服务端那份：只有用户消息（助手还在流、没落库）
        return new Response(
          JSON.stringify({
            session: "s-new",
            messages: [
              {
                id: "u0",
                role: "user",
                parts: [{ type: "text", id: "u", text: "第一句" }],
                done: true,
              },
            ],
            queued: [],
            rev: sessionCalls === 1 ? "s-new:0:1:1" : "s-new:0:1:2",
            busy: true,
            from: 0,
            hasMore: false,
          }),
          { status: 200 },
        );
      }
      return new Response("{}", { status: 200 });
    }) as typeof fetch;

    const chat = new Chat();
    chat.show("s-new");
    // 发消息之前就有一份 `/api/session` 在途挂着，同时第二次被 `#inflight` 合并并记下
    // `#inflightAgain`（模拟切前台 / 轮询 / WS 与发送撞上）。
    const live = chat.get("s-new")!;
    const inflight = live.load();
    await settle();
    void live.load();
    await settle();
    expect(sessionCalls).toBe(1);

    // 用户发消息：`/api/chat` 发出后等待首帧期间，再来的 `live.load()` 直接被 `#delivering` 挡住
    const sent = chat.send("第一句", []);
    await settle();
    void live.load();
    await settle();
    expect(sessionCalls).toBe(1);

    // `/api/chat` 首帧到了：用户气泡 + 助手气泡进数组，kind → live
    chatCtrl!.enqueue(encoder.encode(`data: ${JSON.stringify(start())}\n\n`));
    await settle();
    expect(live.kind).toBe("live");
    const assistant = live.messages.at(-1)!;
    expect(live.messages.length).toBe(2);

    chatCtrl!.enqueue(
      encoder.encode(
        `data: ${JSON.stringify({ type: "text-start", id: "t1" })}\n\n`,
      ),
    );
    chatCtrl!.enqueue(
      encoder.encode(
        `data: ${JSON.stringify({ type: "text-delta", id: "t1", delta: "前半" })}\n\n`,
      ),
    );
    await settle();
    expect(assistant.parts).toEqual([{ type: "text", id: "t1", text: "前半" }]);

    // 那份在途的 /api/session 现在回来（服务端只有用户消息）
    releaseSession!();
    await inflight;
    await settle();

    // 关键：助手气泡还在数组里、还是同一个对象，且没有重复用户消息
    expect(live.messages.length).toBe(2);
    expect(live.messages.at(-1)).toBe(assistant);
    expect(live.kind).toBe("live");

    // 后面的 delta 看得见（不是写进一个已经不在数组里的对象）
    chatCtrl!.enqueue(
      encoder.encode(
        `data: ${JSON.stringify({ type: "text-delta", id: "t1", delta: "后半" })}\n\n`,
      ),
    );
    await settle();
    expect(live.messages.at(-1)!.parts).toEqual([
      { type: "text", id: "t1", text: "前半后半" },
    ]);
    expect(assistant.parts).toEqual([
      { type: "text", id: "t1", text: "前半后半" },
    ]);

    // 收尾：流正常结束
    chatCtrl!.enqueue(
      encoder.encode(`data: ${JSON.stringify({ type: "finish" })}\n\n`),
    );
    chatCtrl!.enqueue(encoder.encode("data: [DONE]\n\n"));
    chatCtrl!.close();
    chatClosed = true;
    await settle();
    await settle();
    // 流收完自己落到 idle（收尾那次 load 会看到服务端 busy → remote，那是
    // 服务端说「还在跑」，不是这个测试要盯的；这里只认流本身收干净了）
    expect(live.run).toBeNull();
    expect(live.kind === "idle" || live.kind === "remote").toBe(true);
    chat.close();
    void sent;
  });

  test("Pager.load 的 blocked：回包落地时正在收流就不套窗口", async () => {
    const { Pager } = await import("../src/lib/pager.svelte.ts");
    const m = (id: string, role: "user" | "assistant"): Message => ({
      id,
      role,
      parts: [{ type: "text", id: "t", text: id }],
      done: true,
    });
    let reply: unknown = {};
    globalThis.fetch = (async () =>
      new Response(JSON.stringify(reply), { status: 200 })) as typeof fetch;
    const p = new Pager(
      () => "s1",
      () => true,
    );
    let blocked = false;

    reply = {
      messages: [m("u1", "user"), m("a1", "assistant")],
      from: 0,
      busy: false,
      rev: "r1",
    };
    await p.load(
      () => {},
      () => blocked,
    );
    expect(p.messages.length).toBe(2);
    const streamed = p.messages;

    // 「开始收流」之后落地的那份：整窗（服务端只有用户消息）不能盖上来
    blocked = true;
    reply = {
      messages: [m("u1", "user")],
      from: 0,
      busy: false,
      rev: "r2",
    };
    await p.load(
      () => {},
      () => blocked,
    );
    expect(p.messages).toBe(streamed);
    expect(p.messages.length).toBe(2);
  });
});
