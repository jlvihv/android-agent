import { describe, expect, test } from "bun:test";
import { AgentStore } from "../src/lib/store.svelte";
import type { TurnStatus } from "../src/lib/types";

describe("AgentStore turn events", () => {
  test("inactive turn event does not flip turnActive to true", () => {
    const store = new AgentStore();
    expect(store.turnActive).toBe(false);

    store.handleEvent({
      type: "turn",
      status: { sid: "s1", active: false, phase: "idle" },
    });
    expect(store.turnActive).toBe(false);
  });

  test("per-session onTurn subscriber fires on completion even while another session stays active", () => {
    const store = new AgentStore();
    const received: TurnStatus[] = [];
    const unsub = store.onTurn((s) => received.push(s));

    store.handleEvent({
      type: "turn",
      status: { sid: "s1", active: true, phase: "thinking" },
    });
    store.handleEvent({
      type: "turn",
      status: { sid: "s2", active: true, phase: "tool" },
    });
    expect(store.turnActive).toBe(true);

    // s1 结束，即使 s2 仍在运行、turnActive 还是 true，onTurn 也必须收到 s1 的结束事件
    store.handleEvent({
      type: "turn",
      status: { sid: "s1", active: false, phase: "idle" },
    });
    expect(received).toEqual([
      { sid: "s1", active: true, phase: "thinking" },
      { sid: "s2", active: true, phase: "tool" },
      { sid: "s1", active: false, phase: "idle" },
    ]);

    unsub();
    store.handleEvent({
      type: "turn",
      status: { sid: "s2", active: false, phase: "idle" },
    });
    expect(received.length).toBe(3);
  });
});
