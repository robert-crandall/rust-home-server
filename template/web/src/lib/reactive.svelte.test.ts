import { flushSync } from "svelte";
import { describe, expect, it } from "vitest";
import { createSignal } from "./reactive.svelte";

describe("createSignal ($state.raw adapter)", () => {
  it("supports direct writes, functional updaters, and tracks reads in effects", () => {
    const [count, setCount] = createSignal(0);
    const seen: number[] = [];

    const cleanup = $effect.root(() => {
      $effect(() => {
        seen.push(count());
      });
    });

    try {
      flushSync();
      expect(seen).toEqual([0]);

      setCount((prev) => prev + 1);
      flushSync();
      expect(count()).toBe(1);
      expect(seen).toEqual([0, 1]);

      setCount(5);
      flushSync();
      expect(count()).toBe(5);
      expect(seen).toEqual([0, 1, 5]);
    } finally {
      cleanup();
    }
  });

  it("keeps stored objects unproxied so structuredClone succeeds without DataCloneError", () => {
    const payload = { id: "t-1", nested: { tags: ["home"], count: 2 } };
    const [item, setItem] = createSignal(payload);
    setItem({ id: "t-2", nested: { tags: ["work"], count: 3 } });

    expect(structuredClone(item())).toEqual({
      id: "t-2",
      nested: { tags: ["work"], count: 3 },
    });
  });
});
