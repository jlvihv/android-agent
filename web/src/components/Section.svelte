<script lang="ts">
  /**
   * 设置页那一排 section 的**骨头**：标题 + 圆角卡片 + 末尾一行补充说明 + 错误行。
   *
   * 以前 `NotifySection` / `McpSection` / `SkillsSection` / `SandboxSection` /
   * `PermissionsSection` / `StatusSection` 各自抄了一遍同样的
   * `<h2 class="px-1 pt-6 pb-2 text-meta text-muted">` +
   * `<div class="overflow-hidden rounded-2xl bg-surface">` +
   * `{#if err}<p class="px-1 pt-2 text-xs text-bad">` —— 六份，改 padding 要去六处，
   * 而且总有一两处漏掉（现在 `Settings.svelte` 里那几个的手写间距就和其他不一样）。
   *
   * **只管外壳**：里面怎么排（行、开关、按钮）各 section 自己写，那是它们真正不同的
   * 地方。`note` 是卡片下面那行灰字说明。
   */
  import type { Snippet } from "svelte";

  let {
    title,
    note,
    err,
    children,
  }: {
    /** 那一行小标题（`text-meta text-muted`） */
    title: string;
    /** 卡片下面那行补充说明（可选） */
    note?: Snippet;
    /** 出错了就显示一行红字（放在最下面） */
    err?: string;
    children: Snippet;
  } = $props();
</script>

<h2 class="px-1 pt-6 pb-2 text-meta text-muted">{title}</h2>
<div class="overflow-hidden rounded-2xl bg-surface">
  {@render children()}
</div>
{#if note}
  <p class="px-1 pt-2 text-meta leading-relaxed text-faint">
    {@render note()}
  </p>
{/if}
{#if err}<p class="px-1 pt-2 text-xs text-bad">{err}</p>{/if}
