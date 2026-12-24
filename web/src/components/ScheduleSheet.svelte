<script lang="ts">
  /**
   * 定时任务管理面板。
   *
   * 复用 Sheet 面板与现有设计令牌（bg-surface / bg-ink / bg-control /
   * bg-active / bg-accent / border-ink / text-fg / text-muted / text-faint /
   * text-accent / text-bad / text-ui / text-code / text-meta）。
   *
   * 支持：
   * - 查看全部定时任务、启停开关、立即执行、编辑、删除
   * - 5 种触发方式：一次性 / 固定间隔 / 每天 / 每周 / 5 段 Cron
   * - 会话唤醒模式：唤醒已有会话（自动恢复历史并在空闲/忙碌时平滑接力）或每次新建会话
   */
  import { untrack } from "svelte";
  import Sheet from "./Sheet.svelte";
  import Icon from "./Icon.svelte";
  import type { Session } from "./Drawer.svelte";

  type ScheduleKind = "once" | "interval" | "daily" | "weekly" | "cron";
  type SessionMode = "reuse" | "new";

  interface ScheduleItem {
    id: string;
    name: string;
    prompt: string;
    kind: ScheduleKind;
    spec: string;
    session_mode: SessionMode;
    session_id: string | null;
    session_title: string | null;
    condition_cmd: string | null;
    auto_delete: boolean;
    enabled: boolean;
    running: boolean;
    created_at: number;
    updated_at: number;
    next_run_ms: number | null;
    last_run_ms: number | null;
    last_status: string | null;
    last_error: string | null;
    run_count: number;
  }

  let {
    onclose,
    sessions,
    currentSessionId = "",
    onopenSession,
  }: {
    onclose: () => void;
    sessions: Session[];
    currentSessionId?: string;
    onopenSession?: (id: string) => void;
  } = $props();

  let items = $state<ScheduleItem[]>([]);
  let loading = $state(false);
  let saving = $state(false);
  let busyId = $state<string | null>(null);
  let error = $state("");

  // 表单模式：null = 列表页；"new" = 新建；否则为正在编辑的任务 id
  let editing = $state<string | null>(null);
  let name = $state("");
  let prompt = $state("");
  let kind = $state<ScheduleKind>("daily");
  let onceLocal = $state("");
  let intervalSpec = $state("30m");
  let dailyTime = $state("09:00");
  let weeklyDays = $state<number[]>([1, 2, 3, 4, 5]);
  let weeklyTime = $state("09:00");
  let cronExpr = $state("0 9 * * 1-5");
  let conditionCmd = $state("");
  let autoDelete = $state(false);
  let sessionMode = $state<SessionMode>("reuse");
  let sessionId = $state("");
  let enabled = $state(true);

  const KIND_OPTIONS: { id: ScheduleKind; label: string }[] = [
    { id: "once", label: "一次性" },
    { id: "interval", label: "间隔" },
    { id: "daily", label: "每天" },
    { id: "weekly", label: "每周" },
    { id: "cron", label: "Cron" },
  ];

  const WEEKDAY_LABELS: { d: number; label: string }[] = [
    { d: 1, label: "一" },
    { d: 2, label: "二" },
    { d: 3, label: "三" },
    { d: 4, label: "四" },
    { d: 5, label: "五" },
    { d: 6, label: "六" },
    { d: 7, label: "日" },
  ];

  const INTERVAL_PRESETS = ["15m", "30m", "1h", "6h"];

  function pad2(n: number): string {
    return n < 10 ? `0${n}` : `${n}`;
  }

  function toDatetimeLocalValue(ms: number): string {
    const d = new Date(ms);
    return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}T${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  }

  function formatMs(ms: number | null): string {
    if (!ms) return "-";
    const d = new Date(ms);
    const now = new Date();
    const sameYear = d.getFullYear() === now.getFullYear();
    const date = sameYear
      ? `${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`
      : `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;
    return `${date} ${pad2(d.getHours())}:${pad2(d.getMinutes())}`;
  }

  function formatTrigger(it: ScheduleItem): string {
    switch (it.kind) {
      case "once": {
        const ms = Number(it.spec);
        return `一次性 · ${Number.isFinite(ms) ? formatMs(ms) : it.spec}`;
      }
      case "interval":
        return `每 ${it.spec}`;
      case "daily":
        return `每天 ${it.spec}`;
      case "weekly": {
        const [daysStr = "", timeStr = ""] = it.spec.split(/\s+/);
        const names = daysStr
          .split(",")
          .map((d) => WEEKDAY_LABELS.find((w) => w.d === Number(d))?.label)
          .filter(Boolean)
          .join("、");
        return `每周${names || daysStr} ${timeStr}`;
      }
      case "cron":
        return `Cron · ${it.spec}`;
      default:
        return `${it.kind}: ${it.spec}`;
    }
  }

  function statusLabel(s: string | null): string {
    switch (s) {
      case "ok":
        return "成功";
      case "running":
        return "运行中";
      case "queued":
        return "已排队";
      case "skipped":
        return "未触发";
      case "missed":
        return "已错过";
      case "error":
        return "失败";
      default:
        return s ?? "";
    }
  }

  async function load() {
    loading = true;
    error = "";
    try {
      const r = await fetch("/api/schedules");
      const data = (await r.json().catch(() => null)) as {
        schedules?: ScheduleItem[];
        error?: string;
      } | null;
      if (!r.ok || !data) {
        error = data?.error || `加载失败（HTTP ${r.status}）`;
        return;
      }
      items = data.schedules ?? [];
    } catch (e) {
      error = e instanceof Error ? e.message : "加载失败";
    } finally {
      loading = false;
    }
  }

  function defaultSessionForForm(): { mode: SessionMode; sid: string } {
    if (currentSessionId && sessions.some((s) => s.id === currentSessionId)) {
      return { mode: "reuse", sid: currentSessionId };
    }
    if (sessions.length > 0) {
      return { mode: "reuse", sid: sessions[0].id };
    }
    return { mode: "new", sid: "" };
  }

  function openCreate() {
    error = "";
    editing = "new";
    name = "";
    prompt = "";
    kind = "daily";
    onceLocal = toDatetimeLocalValue(Date.now() + 30 * 60 * 1000);
    intervalSpec = "30m";
    dailyTime = "09:00";
    weeklyDays = [1, 2, 3, 4, 5];
    weeklyTime = "09:00";
    cronExpr = "0 9 * * 1-5";
    conditionCmd = "";
    autoDelete = false;
    const def = defaultSessionForForm();
    sessionMode = def.mode;
    sessionId = def.sid;
    enabled = true;
  }

  function openEdit(it: ScheduleItem) {
    error = "";
    editing = it.id;
    name = it.name;
    prompt = it.prompt;
    kind = it.kind;
    onceLocal = toDatetimeLocalValue(Date.now() + 30 * 60 * 1000);
    intervalSpec = "30m";
    dailyTime = "09:00";
    weeklyDays = [1, 2, 3, 4, 5];
    weeklyTime = "09:00";
    cronExpr = "0 9 * * 1-5";
    conditionCmd = it.condition_cmd ?? "";
    autoDelete = it.auto_delete;

    if (it.kind === "once") {
      const ms = Number(it.spec);
      if (Number.isFinite(ms) && ms > 0) onceLocal = toDatetimeLocalValue(ms);
    } else if (it.kind === "interval") {
      intervalSpec = it.spec;
    } else if (it.kind === "daily") {
      dailyTime = it.spec;
    } else if (it.kind === "weekly") {
      const [dStr = "", tStr = "09:00"] = it.spec.split(/\s+/);
      const parsed = dStr
        .split(",")
        .map((v) => Number(v))
        .filter((v) => v >= 1 && v <= 7);
      weeklyDays = parsed.length ? parsed : [1, 2, 3, 4, 5];
      weeklyTime = tStr;
    } else if (it.kind === "cron") {
      cronExpr = it.spec;
    }

    sessionMode = it.session_mode;
    sessionId = it.session_id ?? defaultSessionForForm().sid;
    enabled = it.enabled;
  }

  function toggleWeekday(d: number) {
    if (weeklyDays.includes(d)) {
      if (weeklyDays.length > 1) {
        weeklyDays = weeklyDays.filter((v) => v !== d);
      }
    } else {
      weeklyDays = [...weeklyDays, d].sort((a, b) => a - b);
    }
  }

  function buildSpec(): string {
    switch (kind) {
      case "once":
        return onceLocal.replace("T", " ").trim();
      case "interval":
        return intervalSpec.trim();
      case "daily":
        return dailyTime.trim();
      case "weekly":
        return `${weeklyDays.join(",")} ${weeklyTime.trim()}`;
      case "cron":
        return cronExpr.trim();
    }
  }

  async function saveForm(e: SubmitEvent) {
    e.preventDefault();
    if (saving) return;
    error = "";
    const trimmedPrompt = prompt.trim();
    const trimmedName = name.trim() || trimmedPrompt.slice(0, 18);
    if (!trimmedName || !trimmedPrompt) {
      error = "请填写任务名称和执行内容";
      return;
    }
    if (sessionMode === "reuse" && !sessionId) {
      error = "请选择要唤醒的会话，或切换为「每次新建会话」";
      return;
    }
    saving = true;
    try {
      const payload = {
        name: trimmedName,
        prompt: trimmedPrompt,
        kind,
        spec: buildSpec(),
        session_mode: sessionMode,
        session_id: sessionMode === "reuse" ? sessionId : null,
        condition_cmd: conditionCmd.trim() || null,
        auto_delete: kind === "once" ? true : autoDelete,
        enabled,
      };
      const url =
        editing === "new"
          ? "/api/schedules"
          : `/api/schedules/${encodeURIComponent(editing ?? "")}`;
      const r = await fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload),
      });
      const data = (await r.json().catch(() => null)) as {
        ok?: boolean;
        error?: string;
      } | null;
      if (!r.ok || !data?.ok) {
        error = data?.error || `保存失败（HTTP ${r.status}）`;
        return;
      }
      editing = null;
      await load();
    } catch (e) {
      error = e instanceof Error ? e.message : "保存失败";
    } finally {
      saving = false;
    }
  }

  async function toggleItem(it: ScheduleItem) {
    if (busyId) return;
    busyId = it.id;
    error = "";
    try {
      const r = await fetch(
        `/api/schedules/${encodeURIComponent(it.id)}/toggle`,
        {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ enabled: !it.enabled }),
        },
      );
      const data = (await r.json().catch(() => null)) as {
        ok?: boolean;
        error?: string;
      } | null;
      if (!r.ok || !data?.ok) {
        error = data?.error || `切换失败（HTTP ${r.status}）`;
        return;
      }
      await load();
    } catch (e) {
      error = e instanceof Error ? e.message : "切换失败";
    } finally {
      busyId = null;
    }
  }

  async function runNow(it: ScheduleItem) {
    if (busyId) return;
    busyId = it.id;
    error = "";
    try {
      const r = await fetch(`/api/schedules/${encodeURIComponent(it.id)}/run`, {
        method: "POST",
      });
      const data = (await r.json().catch(() => null)) as {
        ok?: boolean;
        error?: string;
      } | null;
      if (!r.ok || !data?.ok) {
        error = data?.error || `触发失败（HTTP ${r.status}）`;
        return;
      }
      await load();
    } catch (e) {
      error = e instanceof Error ? e.message : "触发失败";
    } finally {
      busyId = null;
    }
  }

  async function removeItem(it: ScheduleItem) {
    if (busyId) return;
    busyId = it.id;
    error = "";
    try {
      const r = await fetch(`/api/schedules/${encodeURIComponent(it.id)}`, {
        method: "DELETE",
      });
      const data = (await r.json().catch(() => null)) as {
        ok?: boolean;
        error?: string;
      } | null;
      if (!r.ok || !data?.ok) {
        error = data?.error || `删除失败（HTTP ${r.status}）`;
        return;
      }
      await load();
    } catch (e) {
      error = e instanceof Error ? e.message : "删除失败";
    } finally {
      busyId = null;
    }
  }

  $effect(() =>
    untrack(() => {
      void load();
    }),
  );
</script>

<Sheet
  title={editing
    ? editing === "new"
      ? "新建定时任务"
      : "编辑定时任务"
    : "定时任务"}
  hug
  {onclose}
>
  {#if error}
    <p class="mb-2.5 px-1 text-code text-bad">{error}</p>
  {/if}

  {#if editing === null}
    <!-- 顶部操作栏 -->
    <div class="mb-3 flex items-center justify-between gap-2">
      <span class="px-1 text-code text-muted">
        {items.length
          ? `共 ${items.length} 个定时任务`
          : "按时间自动唤醒会话执行"}
      </span>
      <button
        type="button"
        onclick={openCreate}
        class="flex items-center gap-1.5 rounded-full bg-accent px-3.5 py-1.5 text-code font-medium text-ink"
      >
        <Icon name="plus" size={14} />
        <span>新建任务</span>
      </button>
    </div>

    <!-- 任务列表 -->
    <div class="max-h-[54dvh] space-y-2.5 overflow-y-auto overscroll-contain">
      {#if loading && items.length === 0}
        <p
          class="rounded-2xl bg-surface px-4 py-8 text-center text-code text-faint"
        >
          载入中…
        </p>
      {:else if items.length === 0}
        <div class="rounded-2xl bg-surface px-4 py-8 text-center">
          <p class="text-ui text-muted">还没有定时任务</p>
          <p class="mt-1 text-meta text-faint">
            可定时唤醒指定对话继续执行，或每次新建独立对话
          </p>
        </div>
      {:else}
        {#each items as it (it.id)}
          <div class="rounded-2xl bg-surface p-3.5">
            <div class="flex items-start justify-between gap-3">
              <div class="min-w-0 flex-1">
                <div class="flex items-center gap-2">
                  <span class="truncate text-ui font-medium text-fg"
                    >{it.name}</span
                  >
                  {#if it.running}
                    <span
                      class="size-2 shrink-0 animate-pulse rounded-full bg-warn"
                      title="运行中"
                    ></span>
                  {/if}
                </div>
                <div class="mt-1 flex flex-wrap items-center gap-1.5 text-meta">
                  <span class="rounded-full bg-control px-2 py-0.5 text-fg">
                    {formatTrigger(it)}
                  </span>
                  {#if it.condition_cmd}
                    <span
                      class="rounded-full bg-accent/15 px-2 py-0.5 text-accent"
                    >
                      事件唤醒
                    </span>
                  {/if}
                  {#if it.kind !== "once" && it.auto_delete}
                    <span
                      class="rounded-full bg-control px-2 py-0.5 text-muted"
                    >
                      唤醒即删
                    </span>
                  {/if}
                  {#if it.session_mode === "reuse"}
                    <button
                      type="button"
                      disabled={!it.session_id || !onopenSession}
                      onclick={() =>
                        it.session_id && onopenSession?.(it.session_id)}
                      class="max-w-full truncate rounded-full bg-ink px-2 py-0.5 text-muted
                             disabled:cursor-default"
                      title="点此跳转到绑定的会话"
                    >
                      唤醒：{it.session_title || it.session_id || "未绑定"}
                    </button>
                  {:else}
                    <span class="rounded-full bg-ink px-2 py-0.5 text-muted">
                      新建会话
                    </span>
                  {/if}
                </div>
              </div>

              <!-- 启停开关 -->
              <button
                type="button"
                role="switch"
                aria-checked={it.enabled}
                aria-label={it.enabled ? "停用定时任务" : "启用定时任务"}
                disabled={busyId === it.id}
                onclick={() => void toggleItem(it)}
                class="relative mt-0.5 h-6 w-11 shrink-0 rounded-full transition-colors
                       disabled:opacity-40 {it.enabled
                  ? 'bg-accent'
                  : 'bg-control'}"
              >
                <span
                  class="block size-4 rounded-full bg-ink transition-transform {it.enabled
                    ? 'translate-x-6'
                    : 'translate-x-1'}"
                ></span>
              </button>
            </div>

            <p class="mt-2 line-clamp-2 text-code text-muted">{it.prompt}</p>
            {#if it.condition_cmd}
              <p
                class="mt-1.5 truncate rounded-lg bg-ink px-2 py-1 font-mono text-meta text-faint"
                title={it.condition_cmd}
              >
                条件：{it.condition_cmd}
              </p>
            {/if}

            <div
              class="mt-2 flex flex-wrap items-center gap-x-3 gap-y-1 text-meta text-faint"
            >
              <span>下次：{formatMs(it.next_run_ms)}</span>
              {#if it.last_run_ms}
                <span>
                  上次：{formatMs(it.last_run_ms)}
                  {#if it.last_status}（{statusLabel(it.last_status)}）{/if}
                </span>
              {/if}
              <span>次数：{it.run_count}</span>
            </div>

            {#if it.last_error}
              <p class="mt-1.5 text-meta text-bad">{it.last_error}</p>
            {/if}

            <div
              class="mt-2.5 flex items-center gap-2 border-t border-ink pt-2.5"
            >
              <button
                type="button"
                disabled={busyId === it.id || it.running}
                onclick={() => void runNow(it)}
                class="rounded-xl bg-control px-3 py-1.5 text-meta font-medium text-fg
                       disabled:opacity-40"
              >
                立即执行
              </button>
              <button
                type="button"
                disabled={busyId === it.id}
                onclick={() => openEdit(it)}
                class="rounded-xl bg-control px-3 py-1.5 text-meta font-medium text-muted
                       disabled:opacity-40"
              >
                编辑
              </button>
              <button
                type="button"
                disabled={busyId === it.id}
                onclick={() => void removeItem(it)}
                class="ml-auto rounded-xl bg-control px-3 py-1.5 text-meta font-medium text-danger
                       disabled:opacity-40"
              >
                删除
              </button>
            </div>
          </div>
        {/each}
      {/if}
    </div>
  {:else}
    <!-- 新建 / 编辑表单 -->
    <form
      onsubmit={saveForm}
      class="max-h-[62dvh] space-y-3 overflow-y-auto overscroll-contain pr-0.5"
    >
      <div class="rounded-2xl bg-surface p-3.5">
        <label class="block text-meta text-muted" for="sch-name">任务名称</label
        >
        <input
          id="sch-name"
          type="text"
          bind:value={name}
          placeholder="例如：每日站会总结"
          class="mt-1.5 w-full rounded-xl bg-ink px-3 py-2 text-ui text-fg placeholder:text-faint"
        />

        <label class="mt-3 block text-meta text-muted" for="sch-prompt"
          >到点发给 Agent 的指令</label
        >
        <textarea
          id="sch-prompt"
          rows={3}
          bind:value={prompt}
          placeholder="例如：检查今天未完成的待办并给我简报"
          class="mt-1.5 w-full resize-none rounded-xl bg-ink px-3 py-2 text-ui text-fg placeholder:text-faint"
        ></textarea>
      </div>

      <!-- 触发规则 -->
      <div class="rounded-2xl bg-surface p-3.5">
        <span class="block text-meta text-muted">触发规则</span>
        <div class="mt-2 flex flex-wrap gap-1.5">
          {#each KIND_OPTIONS as opt (opt.id)}
            <button
              type="button"
              onclick={() => (kind = opt.id)}
              class="rounded-full px-3 py-1 text-meta font-medium {kind ===
              opt.id
                ? 'bg-active text-fg'
                : 'bg-control text-muted'}"
            >
              {opt.label}
            </button>
          {/each}
        </div>

        <div class="mt-3">
          {#if kind === "once"}
            <input
              type="datetime-local"
              bind:value={onceLocal}
              class="w-full rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg"
            />
          {:else if kind === "interval"}
            <input
              type="text"
              bind:value={intervalSpec}
              placeholder="例如 30m / 2h（最小 1m）"
              class="w-full rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg placeholder:text-faint"
            />
            <div class="mt-2 flex flex-wrap gap-1.5">
              {#each INTERVAL_PRESETS as p (p)}
                <button
                  type="button"
                  onclick={() => (intervalSpec = p)}
                  class="rounded-full px-2.5 py-1 text-meta {intervalSpec === p
                    ? 'bg-active text-fg'
                    : 'bg-control text-muted'}"
                >
                  每 {p}
                </button>
              {/each}
            </div>
          {:else if kind === "daily"}
            <input
              type="time"
              bind:value={dailyTime}
              class="w-full rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg"
            />
          {:else if kind === "weekly"}
            <div class="flex flex-wrap gap-1.5">
              {#each WEEKDAY_LABELS as w (w.d)}
                <button
                  type="button"
                  onclick={() => toggleWeekday(w.d)}
                  class="grid size-8 place-items-center rounded-full text-meta font-medium {weeklyDays.includes(
                    w.d,
                  )
                    ? 'bg-accent text-ink'
                    : 'bg-control text-muted'}"
                >
                  {w.label}
                </button>
              {/each}
            </div>
            <input
              type="time"
              bind:value={weeklyTime}
              class="mt-2.5 w-full rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg"
            />
          {:else}
            <input
              type="text"
              bind:value={cronExpr}
              placeholder="0 9 * * 1-5"
              spellcheck="false"
              class="w-full rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg placeholder:text-faint"
            />
            <p class="mt-1.5 text-meta text-faint">
              标准 5 段：分 时 日 月 周（本地时间，周日可用 0 或 7）
            </p>
          {/if}
        </div>
      </div>

      <!-- 事件唤醒条件脚本（可选） -->
      <div class="rounded-2xl bg-surface p-3.5">
        <label class="block text-meta text-muted" for="sch-cond">
          事件唤醒条件脚本（可选）
        </label>
        <textarea
          id="sch-cond"
          rows={2}
          bind:value={conditionCmd}
          spellcheck="false"
          placeholder="例如：test -f /tmp/done.flag 或 curl -sf http://localhost:8080/health"
          class="mt-1.5 w-full resize-none rounded-xl bg-ink px-3 py-2 font-mono text-code text-fg placeholder:text-faint"
        ></textarea>
        <p class="mt-1.5 text-meta text-faint">
          留空则到点直接唤醒；填写 Shell 脚本后，到点先执行脚本，仅退出码为 0
          时才唤醒 AI 并附带脚本输出，非 0 则静默跳过。
        </p>
        {#if kind === "once"}
          <p class="mt-2 text-meta text-faint">
            一次性任务在触发完成后会自动删除（失败或错过时保留以便重试）。
          </p>
        {:else}
          <label
            class="mt-2.5 flex cursor-pointer items-center gap-2 text-code text-fg"
          >
            <input
              type="checkbox"
              bind:checked={autoDelete}
              class="size-4 accent-accent"
            />
            <span>首次成功唤醒 AI 后自动删除（适合等待一次性事件）</span>
          </label>
        {/if}
      </div>

      <!-- 会话唤醒设置 -->
      <div class="rounded-2xl bg-surface p-3.5">
        <span class="block text-meta text-muted">执行会话</span>
        <div class="mt-2 flex gap-2">
          <button
            type="button"
            onclick={() => (sessionMode = "reuse")}
            class="flex-1 rounded-xl py-2 text-code font-medium {sessionMode ===
            'reuse'
              ? 'bg-active text-fg'
              : 'bg-control text-muted'}"
          >
            唤醒已有会话
          </button>
          <button
            type="button"
            onclick={() => (sessionMode = "new")}
            class="flex-1 rounded-xl py-2 text-code font-medium {sessionMode ===
            'new'
              ? 'bg-active text-fg'
              : 'bg-control text-muted'}"
          >
            每次新建会话
          </button>
        </div>

        {#if sessionMode === "reuse"}
          {#if sessions.length > 0}
            <select
              bind:value={sessionId}
              class="mt-2.5 w-full rounded-xl bg-ink px-3 py-2 text-ui text-fg"
            >
              {#each sessions as s (s.id)}
                <option value={s.id}>
                  {s.title}{s.id === currentSessionId ? "（当前）" : ""}
                </option>
              {/each}
            </select>
            <p class="mt-1.5 text-meta text-faint">
              到点会自动恢复该会话上下文并继续对话；若会话正忙则排队等待接力。
            </p>
          {:else}
            <p class="mt-2 text-meta text-faint">
              当前还没有已有会话，请先切换为「每次新建会话」。
            </p>
          {/if}
        {:else}
          <p class="mt-2 text-meta text-faint">
            每次触发会创建一个标题为「[定时] 任务名」的新会话。
          </p>
        {/if}
      </div>

      <!-- 底部按钮 -->
      <div class="flex items-center gap-2 pt-1">
        <button
          type="button"
          onclick={() => {
            editing = null;
            error = "";
          }}
          class="rounded-2xl bg-control px-4 py-3 text-ui font-medium text-fg"
        >
          取消
        </button>
        <button
          type="submit"
          disabled={saving}
          class="flex-1 rounded-2xl bg-accent py-3 text-center text-ui font-medium text-ink
                 disabled:opacity-40"
        >
          {saving ? "保存中…" : "保存"}
        </button>
      </div>
    </form>
  {/if}
</Sheet>
