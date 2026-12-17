<script lang="ts">
  /**
   * 选择工作目录面板（桌面原生模式）。
   *
   * 复用 Sheet 面板与现有设计令牌（bg-surface / bg-ink / bg-control /
   * border-ink / text-ui / text-code / text-accent），支持手动输入路径
   * （含 `~`）、逐级浏览子目录、一键回到家目录、以及显示/隐藏点目录。
   */
  import { untrack } from "svelte";
  import Sheet from "./Sheet.svelte";
  import Icon from "./Icon.svelte";
  import { store } from "../lib/store.svelte.ts";

  interface DirEntry {
    name: string;
    path: string;
  }

  interface ListResponse {
    path: string;
    parent: string | null;
    home: string | null;
    dirs: DirEntry[];
    error?: string;
  }

  let {
    onclose,
    current,
    sessionId = "",
    onselect,
  }: {
    onclose: () => void;
    current?: string | null;
    sessionId?: string;
    onselect?: (path: string) => void;
  } = $props();

  const activeWorkdir = $derived(current ?? store.workdir);

  let sheet: ReturnType<typeof Sheet> | undefined = $state();
  let browsing = $state("");
  let draft = $state("");
  let parent = $state<string | null>(null);
  let home = $state<string | null>(store.workdirHome);
  let dirs = $state<DirEntry[]>([]);
  let showHidden = $state(false);
  let loading = $state(false);
  let saving = $state(false);
  let error = $state("");

  let reqSeq = 0;

  function formatDisplay(p: string): string {
    if (!p) return "";
    if (home && p === home) return "~";
    if (home && p.startsWith(home + "/")) return "~" + p.slice(home.length);
    return p;
  }

  async function browse(target?: string): Promise<void> {
    const seq = ++reqSeq;
    loading = true;
    error = "";
    try {
      const qs = new URLSearchParams();
      if (target) qs.set("path", target);
      if (showHidden) qs.set("hidden", "1");
      const r = await fetch(`/api/workdir/list?${qs.toString()}`);
      const data = (await r.json().catch(() => null)) as ListResponse | null;
      if (seq !== reqSeq) return;
      if (!r.ok || !data) {
        error = data?.error || `读取目录失败（HTTP ${r.status}）`;
        return;
      }
      browsing = data.path;
      draft = formatDisplay(data.path);
      parent = data.parent;
      if (data.home) home = data.home;
      dirs = data.dirs ?? [];
    } catch (e) {
      if (seq === reqSeq) {
        error = e instanceof Error ? e.message : "读取目录失败";
      }
    } finally {
      if (seq === reqSeq) loading = false;
    }
  }

  async function applyWorkdir(path: string): Promise<void> {
    const trimmed = path.trim();
    if (!trimmed || saving) return;
    saving = true;
    error = "";
    try {
      if (sessionId) {
        const r = await fetch("/api/workdir", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ path: trimmed, session: sessionId }),
        });
        const data = (await r.json().catch(() => null)) as {
          ok?: boolean;
          current?: string;
          home?: string | null;
          error?: string;
        } | null;
        if (!r.ok || !data?.current) {
          error = data?.error || `切换失败（HTTP ${r.status}）`;
          return;
        }
        onselect?.(data.current);
        sheet?.dismiss();
        return;
      }

      // 尚未落库的草稿会话：先通过目录列表接口校验并规范化路径，再暂存到当前草稿。
      const qs = new URLSearchParams({ path: trimmed });
      const r = await fetch(`/api/workdir/list?${qs.toString()}`);
      const data = (await r.json().catch(() => null)) as ListResponse | null;
      if (!r.ok || !data?.path) {
        error = data?.error || `切换失败（HTTP ${r.status}）`;
        return;
      }
      onselect?.(data.path);
      sheet?.dismiss();
    } catch (e) {
      error = e instanceof Error ? e.message : "切换失败";
    } finally {
      saving = false;
    }
  }

  function submitPath(e: SubmitEvent) {
    e.preventDefault();
    const target = draft.trim();
    if (!target) return;
    void browse(target);
  }

  function toggleHidden() {
    showHidden = !showHidden;
    void browse(browsing || activeWorkdir || undefined);
  }

  function goHome() {
    void browse(home || "~");
  }

  function confirmSelection() {
    const typed = draft.trim();
    const currentDisplay = formatDisplay(browsing);
    const target =
      typed && typed !== currentDisplay && typed !== browsing
        ? typed
        : browsing || typed;
    void applyWorkdir(target);
  }

  const isCurrentActive = $derived(
    Boolean(browsing && activeWorkdir && browsing === activeWorkdir),
  );

  $effect(() =>
    untrack(() => {
      void browse(activeWorkdir ?? undefined);
    }),
  );
</script>

<Sheet bind:this={sheet} title="选择工作目录" hug {onclose}>
  <!-- 路径输入与快捷操作 -->
  <div class="rounded-2xl bg-surface p-3.5">
    <form class="flex items-center gap-2" onsubmit={submitPath}>
      <input
        type="text"
        bind:value={draft}
        placeholder="输入目录路径，支持 ~"
        autocomplete="off"
        spellcheck="false"
        class="min-w-0 flex-1 rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg
               placeholder:text-faint"
      />
      <button
        type="submit"
        disabled={loading || !draft.trim()}
        class="shrink-0 rounded-xl bg-control px-3 py-2 text-code font-medium text-fg
               disabled:opacity-40"
      >
        前往
      </button>
    </form>

    <div class="mt-2.5 flex items-center justify-between gap-2">
      <div class="flex items-center gap-1.5">
        <button
          type="button"
          onclick={goHome}
          disabled={loading}
          class="rounded-full bg-control px-3 py-1 text-meta font-medium text-fg
                 disabled:opacity-40"
        >
          家目录 (~)
        </button>
        <button
          type="button"
          onclick={toggleHidden}
          disabled={loading}
          class="rounded-full px-3 py-1 text-meta font-medium disabled:opacity-40 {showHidden
            ? 'bg-active text-fg'
            : 'bg-control text-muted'}"
        >
          隐藏目录
        </button>
      </div>
      {#if isCurrentActive}
        <span class="shrink-0 text-meta text-accent">当前工作目录</span>
      {/if}
    </div>
  </div>

  {#if error}
    <p class="mt-2.5 px-1 text-code text-bad">{error}</p>
  {/if}

  <!-- 子目录列表 -->
  <div class="mt-3 overflow-hidden rounded-2xl bg-surface">
    <div class="max-h-[40dvh] overflow-y-auto overscroll-contain">
      {#if parent !== null}
        <button
          type="button"
          onclick={() => void browse(parent ?? "/")}
          class="flex w-full items-center gap-2.5 border-b-2 border-ink px-3.5 py-2.5 text-left"
        >
          <Icon name="back" size={14} class="shrink-0 text-faint" />
          <span class="min-w-0 flex-1 truncate font-mono text-ui text-muted"
            >..</span
          >
        </button>
      {/if}

      {#if loading && dirs.length === 0}
        <p class="px-3.5 py-6 text-center text-code text-faint">载入中…</p>
      {:else if dirs.length === 0}
        <p class="px-3.5 py-6 text-center text-code text-faint">没有子目录</p>
      {:else}
        {#each dirs as dir (dir.path)}
          {@const active = activeWorkdir === dir.path}
          <button
            type="button"
            onclick={() => void browse(dir.path)}
            class="flex w-full items-center gap-2.5 border-b-2 border-ink px-3.5 py-2.5 text-left
                   last:border-b-0"
          >
            <Icon
              name="folder"
              size={16}
              class={active ? "shrink-0 text-accent" : "shrink-0 text-muted"}
            />
            <span class="min-w-0 flex-1 truncate text-ui text-fg"
              >{dir.name}</span
            >
            {#if active}
              <Icon name="check" size={16} class="shrink-0 text-accent" />
            {/if}
            <Icon name="chevron" size={14} class="shrink-0 text-faint" />
          </button>
        {/each}
      {/if}
    </div>
  </div>

  <!-- 底部确认按钮 -->
  <div class="mt-3 flex items-center gap-2">
    <button
      type="button"
      onclick={confirmSelection}
      disabled={saving || (!browsing && !draft.trim())}
      class="flex-1 rounded-2xl bg-accent py-3 text-center text-ui font-medium text-ink
             disabled:opacity-40"
    >
      {saving ? "切换中…" : "设为工作目录"}
    </button>
  </div>
</Sheet>
