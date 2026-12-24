<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import Icon from "./Icon.svelte";
  import { focusRestore } from "../lib/focus";
  import { onBack } from "../lib/overlay";
  import { RfbClient, domKeyToKeysym, type RfbStatus } from "../lib/rfb";
  import { store } from "../lib/store.svelte";

  let { onclose }: { onclose: () => void } = $props();

  let canvas: HTMLCanvasElement | undefined = $state();
  let stage: HTMLDivElement | undefined = $state();
  let client: RfbClient | null = null;

  let status = $state<RfbStatus>("connecting");
  let detail = $state("");
  let stopping = $state(false);
  let disposed = false;
  let fbWidth = $state(0);
  let fbHeight = $state(0);
  let pointerMask = 0;

  let clipOpen = $state(false);
  let clipText = $state("");
  let clipNotice = $state("");

  $effect(() => onBack(onclose));

  function wsUrl(): string {
    const proto = location.protocol === "https:" ? "wss:" : "ws:";
    return `${proto}//${location.host}/api/desktop/ws`;
  }

  async function ensureStarted(): Promise<boolean> {
    if (store.virtualDesktop?.vnc) return true;
    status = "connecting";
    detail = "正在按需启动虚拟桌面…";
    try {
      const r = await fetch("/api/desktop/start", { method: "POST" });
      if (!r.ok) {
        status = "error";
        detail = `启动虚拟桌面失败（HTTP ${r.status}）`;
        return false;
      }
      const st = await r.json();
      if (disposed) return false;
      store.virtualDesktop = st;
      if (!st?.vnc) {
        status = "error";
        detail = st?.hint || "虚拟桌面未就绪（VNC 不可用）";
        return false;
      }
      return true;
    } catch (e) {
      if (!disposed) {
        status = "error";
        detail = `启动虚拟桌面失败：${e instanceof Error ? e.message : String(e)}`;
      }
      return false;
    }
  }

  async function connect() {
    if (!canvas) return;
    const ready = await ensureStarted();
    if (!ready || disposed || !canvas) return;
    if (!client) {
      client = new RfbClient(canvas, {
        onStatus(next, info) {
          status = next;
          detail = info ?? "";
        },
        onResize(w, h) {
          fbWidth = w;
          fbHeight = h;
        },
        onClipboard(text) {
          clipText = text;
          navigator.clipboard?.writeText(text).catch(() => {});
        },
      });
    }
    client.connect(wsUrl());
    stage?.focus();
  }

  async function stopDesktop() {
    if (stopping) return;
    stopping = true;
    client?.disconnect();
    try {
      const r = await fetch("/api/desktop/stop", { method: "POST" });
      if (r.ok) {
        store.virtualDesktop = await r.json();
      } else {
        await store.reloadHealth();
      }
    } catch {
      await store.reloadHealth();
    } finally {
      stopping = false;
      onclose();
    }
  }

  onMount(() => {
    void connect();
  });

  onDestroy(() => {
    disposed = true;
    client?.disconnect();
    client = null;
  });

  function mapCoords(
    clientX: number,
    clientY: number,
  ): [number, number] | null {
    if (!canvas || fbWidth === 0 || fbHeight === 0) return null;
    const rect = canvas.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) return null;
    const x = ((clientX - rect.left) / rect.width) * fbWidth;
    const y = ((clientY - rect.top) / rect.height) * fbHeight;
    return [x, y];
  }

  function buttonBit(button: number): number {
    if (button === 0) return 1; // left
    if (button === 1) return 2; // middle
    if (button === 2) return 4; // right
    return 0;
  }

  function onPointerDown(e: PointerEvent) {
    if (!canvas || !client) return;
    stage?.focus();
    canvas.setPointerCapture(e.pointerId);
    const coords = mapCoords(e.clientX, e.clientY);
    if (!coords) return;
    pointerMask |= buttonBit(e.button);
    client.sendPointer(coords[0], coords[1], pointerMask);
  }

  function onPointerMove(e: PointerEvent) {
    if (!client) return;
    const coords = mapCoords(e.clientX, e.clientY);
    if (!coords) return;
    client.sendPointer(coords[0], coords[1], pointerMask);
  }

  function onPointerUp(e: PointerEvent) {
    if (!canvas || !client) return;
    if (canvas.hasPointerCapture(e.pointerId)) {
      canvas.releasePointerCapture(e.pointerId);
    }
    const coords = mapCoords(e.clientX, e.clientY);
    pointerMask &= ~buttonBit(e.button);
    if (coords) client.sendPointer(coords[0], coords[1], pointerMask);
  }

  function onWheel(e: WheelEvent) {
    if (!client) return;
    e.preventDefault();
    const coords = mapCoords(e.clientX, e.clientY);
    if (!coords) return;
    const bit = e.deltaY < 0 ? 8 : e.deltaY > 0 ? 16 : 0;
    if (!bit) return;
    client.sendPointer(coords[0], coords[1], pointerMask | bit);
    client.sendPointer(coords[0], coords[1], pointerMask);
  }

  function onKeyDown(e: KeyboardEvent) {
    if (clipOpen) return;
    const ks = domKeyToKeysym(e);
    if (ks === null || !client) return;
    e.preventDefault();
    client.sendKey(ks, true);
  }

  function onKeyUp(e: KeyboardEvent) {
    if (clipOpen) return;
    const ks = domKeyToKeysym(e);
    if (ks === null || !client) return;
    e.preventDefault();
    client.sendKey(ks, false);
  }

  function sendCombo(keysyms: number[]) {
    if (!client) return;
    for (const ks of keysyms) client.sendKey(ks, true);
    for (let i = keysyms.length - 1; i >= 0; i--)
      client.sendKey(keysyms[i], false);
    stage?.focus();
  }

  function sendClipboardText() {
    if (!client) return;
    client.sendClipboard(clipText);
    clipNotice = "已同步到远程剪贴板";
    setTimeout(() => {
      clipNotice = "";
    }, 1800);
  }

  const statusLabel = $derived(
    status === "connected"
      ? "已连接"
      : status === "connecting"
        ? "连接中…"
        : status === "error"
          ? "连接异常"
          : "已断开",
  );
</script>

<section
  use:focusRestore
  class="fixed inset-0 z-[70] flex flex-col bg-ink text-white"
  aria-label="虚拟桌面"
>
  <header
    class="flex h-[var(--hdr)] shrink-0 items-center gap-2 border-b border-white/10 px-3 pt-[env(safe-area-inset-top)]"
  >
    <button
      class="flex h-10 w-10 items-center justify-center rounded-full text-white/90 hover:bg-white/10"
      onclick={onclose}
      aria-label="关闭虚拟桌面"
    >
      <Icon name="back" size={22} />
    </button>

    <div class="flex min-w-0 flex-1 items-center gap-2">
      <span class="truncate text-sm font-medium">
        虚拟桌面 {store.virtualDesktop?.display ?? ""}
      </span>
      <span
        class="inline-flex shrink-0 items-center gap-1.5 rounded-full bg-white/10 px-2 py-0.5 text-[11px] text-white/80"
      >
        <span
          class="h-1.5 w-1.5 rounded-full"
          class:bg-emerald-400={status === "connected"}
          class:bg-amber-400={status === "connecting"}
          class:bg-rose-400={status === "error" || status === "disconnected"}
        ></span>
        {statusLabel}
        {#if fbWidth > 0 && fbHeight > 0}
          <span class="text-white/50">· {fbWidth}×{fbHeight}</span>
        {/if}
      </span>
    </div>

    <div class="flex shrink-0 items-center gap-1">
      <button
        class="rounded-full bg-white/10 px-2.5 py-1.5 text-xs text-white/85 hover:bg-white/20"
        onclick={() => sendCombo([0xff1b])}
        title="发送 Esc"
      >
        Esc
      </button>
      <button
        class="hidden rounded-full bg-white/10 px-2.5 py-1.5 text-xs text-white/85 hover:bg-white/20 sm:inline-flex"
        onclick={() => sendCombo([0xffe3, 0xffe9, 0xffff])}
        title="发送 Ctrl+Alt+Del"
      >
        Ctrl+Alt+Del
      </button>
      <button
        class="rounded-full px-2.5 py-1.5 text-xs text-white/85 hover:bg-white/20 {clipOpen
          ? 'bg-white/25'
          : 'bg-white/10'}"
        onclick={() => (clipOpen = !clipOpen)}
        title="剪贴板同步"
      >
        剪贴板
      </button>
      <button
        class="rounded-full bg-white/10 px-2.5 py-1.5 text-xs text-white/85 hover:bg-white/20"
        onclick={() => void connect()}
        title="重新连接"
      >
        重连
      </button>
      {#if store.virtualDesktop?.active}
        <button
          class="rounded-full bg-red-500/20 px-2.5 py-1.5 text-xs text-red-200 hover:bg-red-500/35 disabled:opacity-50"
          onclick={() => void stopDesktop()}
          disabled={stopping}
          title="关闭虚拟桌面并释放 Xvnc / 窗口管理器进程"
        >
          {stopping ? "关闭中…" : "关闭桌面"}
        </button>
      {/if}
    </div>
  </header>

  {#if clipOpen}
    <div
      class="flex shrink-0 items-center gap-2 border-b border-white/10 bg-black/50 px-4 py-2"
    >
      <input
        type="text"
        bind:value={clipText}
        placeholder="输入要发送到远程桌面的文本（粘贴后按 Ctrl+V）"
        class="min-w-0 flex-1 rounded-lg border border-white/15 bg-white/10 px-3 py-1.5 text-xs text-white placeholder:text-white/40 focus:border-white/40 focus:outline-none"
        onkeydown={(e) => {
          if (e.key === "Enter") sendClipboardText();
        }}
      />
      <button
        class="shrink-0 rounded-lg bg-white px-3 py-1.5 text-xs font-medium text-ink hover:bg-white/90"
        onclick={sendClipboardText}
      >
        发送
      </button>
      {#if clipNotice}
        <span class="shrink-0 text-xs text-emerald-400">{clipNotice}</span>
      {/if}
    </div>
  {/if}

  <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions -->
  <div
    bind:this={stage}
    role="application"
    aria-label="远程桌面画布"
    tabindex="0"
    class="relative flex min-h-0 flex-1 items-center justify-center overflow-hidden bg-black focus:outline-none"
    onkeydown={onKeyDown}
    onkeyup={onKeyUp}
  >
    <canvas
      bind:this={canvas}
      class="max-h-full max-w-full cursor-default select-none object-contain touch-none"
      onpointerdown={onPointerDown}
      onpointermove={onPointerMove}
      onpointerup={onPointerUp}
      onpointercancel={onPointerUp}
      onwheel={onWheel}
      oncontextmenu={(e) => e.preventDefault()}
    ></canvas>

    {#if status !== "connected"}
      <div
        class="pointer-events-none absolute inset-0 flex flex-col items-center justify-center gap-3 bg-black/60 px-6 text-center"
      >
        <p class="max-w-md text-sm font-medium whitespace-pre-wrap text-white">
          {status === "connecting"
            ? detail || "正在连接虚拟桌面…"
            : detail || "虚拟桌面连接已断开"}
        </p>
        {#if status !== "connecting"}
          <button
            class="pointer-events-auto rounded-full bg-white px-4 py-1.5 text-xs font-medium text-ink hover:bg-white/90"
            onclick={() => void connect()}
          >
            重新连接
          </button>
        {/if}
      </div>
    {/if}
  </div>
</section>
