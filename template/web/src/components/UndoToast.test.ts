import { flushSync, mount, unmount } from "svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { ToastStore } from "../lib/toast.svelte";
import ContextReader from "../test/ContextReader.svelte";
import ProviderHarness from "../test/ProviderHarness.svelte";

function createDeferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (reason?: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

async function flushMicrotasks() {
  await Promise.resolve();
  await Promise.resolve();
  flushSync();
}

describe("UndoToast", () => {
  let app: Record<string, unknown> | undefined;

  afterEach(() => {
    if (app) {
      unmount(app);
      app = undefined;
    }
    vi.useRealTimers();
  });

  function mountHarness() {
    const host = document.createElement("div");
    document.body.appendChild(host);
    let api!: ToastStore;

    app = mount(ProviderHarness, {
      target: host,
      props: {
        provider: "toast",
        onToast: (store: ToastStore) => {
          api = store;
        },
      },
    });
    flushSync();

    return { host, api };
  }

  function findButton(
    host: HTMLElement,
    textOrLabel: string,
  ): HTMLButtonElement | undefined {
    return Array.from(host.querySelectorAll("button")).find(
      (btn) =>
        btn.textContent?.trim() === textOrLabel ||
        btn.getAttribute("aria-label") === textOrLabel,
    );
  }

  it("keeps an empty polite live region mounted and auto-dismisses at 6500ms without calling undo", () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();

    const liveRegion = host.querySelector('[role="status"]');
    expect(liveRegion).not.toBeNull();
    expect(liveRegion?.textContent).toBe("");
    expect(host.querySelector(".toast")).toBeNull();

    api.showToast("Saved settings");
    flushSync();
    expect(liveRegion?.textContent).toBe("Saved settings");
    expect(host.querySelector(".toast")?.textContent).toContain("Saved settings");
    expect(findButton(host, "Undo")).toBeUndefined();

    const undo = vi.fn(async () => true);
    api.showToast("Archived item", undo);
    flushSync();
    expect(liveRegion?.textContent).toBe("Archived item");
    expect(findButton(host, "Undo")).toBeDefined();

    vi.advanceTimersByTime(6499);
    flushSync();
    expect(host.querySelector(".toast")).not.toBeNull();

    vi.advanceTimersByTime(1);
    flushSync();
    expect(host.querySelector(".toast")).toBeNull();
    expect(liveRegion?.textContent).toBe("");
    expect(undo).not.toHaveBeenCalled();
  });

  it("pauses auto-dismiss while focus or hover is inside the toast and resumes after both clear", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const undo = vi.fn(async () => true);

    api.showToast("Archived item", undo);
    flushSync();

    const toastCard = host.querySelector(".alert") as HTMLElement;
    const undoBtn = findButton(host, "Undo")!;
    const dismissBtn = findButton(host, "Dismiss notification")!;

    // Overlapping focus + hover keeps toast paused until both clear.
    undoBtn.focus();
    undoBtn.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    toastCard.dispatchEvent(new MouseEvent("mouseenter", { bubbles: false }));
    vi.advanceTimersByTime(20_000);
    flushSync();
    expect(findButton(host, "Undo")).toBeDefined();

    // Moving focus between buttons inside the toast stays paused.
    undoBtn.dispatchEvent(
      new FocusEvent("focusout", { bubbles: true, relatedTarget: dismissBtn }),
    );
    vi.advanceTimersByTime(20_000);
    flushSync();
    expect(findButton(host, "Undo")).toBeDefined();

    // Leaving focus while still hovered keeps toast paused.
    dismissBtn.dispatchEvent(
      new FocusEvent("focusout", { bubbles: true, relatedTarget: null }),
    );
    vi.advanceTimersByTime(20_000);
    flushSync();
    expect(findButton(host, "Undo")).toBeDefined();

    // Leaving hover now resumes the 6500ms timer.
    toastCard.dispatchEvent(new MouseEvent("mouseleave", { bubbles: false }));
    vi.advanceTimersByTime(6499);
    flushSync();
    expect(findButton(host, "Undo")).toBeDefined();

    vi.advanceTimersByTime(1);
    flushSync();
    expect(host.querySelector(".toast")).toBeNull();
    expect(undo).not.toHaveBeenCalled();

    // Replacing an undoable toast while Undo is focused unpauses when Undo unmounts.
    api.showToast("Archived item", undo);
    flushSync();
    const undoBtn2 = findButton(host, "Undo")!;
    undoBtn2.focus();
    undoBtn2.dispatchEvent(new FocusEvent("focusin", { bubbles: true }));
    api.showToast("Saved changes");
    await flushMicrotasks();

    vi.advanceTimersByTime(6500);
    flushSync();
    expect(host.querySelector(".toast")).toBeNull();
  });

  it("re-announces consecutive identical toast messages through the live region", () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const liveRegion = host.querySelector('[role="status"]');

    api.showToast("Deleted item");
    flushSync();
    expect(liveRegion?.textContent).toBe("Deleted item");

    api.showToast("Deleted item");
    flushSync();
    expect(liveRegion?.textContent).toBe("");

    vi.advanceTimersByTime(0);
    flushSync();
    expect(liveRegion?.textContent).toBe("Deleted item");
  });

  it("dismisses explicitly without invoking undo", () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const undo = vi.fn(async () => true);

    api.showToast("Deleted item", undo);
    flushSync();

    findButton(host, "Dismiss notification")!.click();
    flushSync();
    expect(host.querySelector(".toast")).toBeNull();

    vi.advanceTimersByTime(10_000);
    flushSync();
    expect(undo).not.toHaveBeenCalled();
  });

  it("replaces an active toast with a fresh timer and invokes only the replacement undo", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const firstUndo = vi.fn(async () => true);
    const secondUndo = vi.fn(async () => true);

    api.showToast("First action", firstUndo);
    flushSync();

    vi.advanceTimersByTime(5000);
    flushSync();

    api.showToast("Second action", secondUndo);
    flushSync();

    vi.advanceTimersByTime(2000);
    flushSync();
    expect(host.querySelector(".toast")?.textContent).toContain("Second action");

    findButton(host, "Undo")!.click();
    await flushMicrotasks();

    expect(firstUndo).not.toHaveBeenCalled();
    expect(secondUndo).toHaveBeenCalledTimes(1);
    expect(host.querySelector(".toast")).toBeNull();
  });

  it("dismisses immediately on Undo and prevents double-invocation before flush", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const deferred = createDeferred<boolean>();
    const undo = vi.fn(() => deferred.promise);

    api.showToast("Completed task", undo);
    flushSync();

    const undoBtn = findButton(host, "Undo")!;
    undoBtn.click();
    undoBtn.click();
    flushSync();

    expect(host.querySelector(".toast")).toBeNull();
    expect(undo).toHaveBeenCalledTimes(1);

    deferred.resolve(true);
    await flushMicrotasks();
    expect(host.querySelector('[role="alert"]')).toBeNull();
  });

  it("reports rejected and false undo outcomes without overwriting a newer toast", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const slowUndo = createDeferred<boolean>();

    api.showToast("Deleted first item", () => slowUndo.promise);
    flushSync();

    findButton(host, "Undo")!.click();
    flushSync();

    const newerUndo = vi.fn(async () => false);
    api.showToast("Deleted second item", newerUndo);
    flushSync();

    slowUndo.reject(new Error("Modified elsewhere (409)"));
    await flushMicrotasks();

    expect(host.querySelector('[role="alert"]')?.textContent).toContain(
      "Could not undo: Modified elsewhere (409)",
    );
    expect(host.querySelector('[role="status"]')?.textContent).toBe(
      "Deleted second item",
    );
    expect(findButton(host, "Undo")).toBeDefined();

    findButton(host, "Dismiss undo error")!.click();
    flushSync();
    expect(host.querySelector('[role="alert"]')).toBeNull();
    expect(findButton(host, "Undo")).toBeDefined();

    findButton(host, "Undo")!.click();
    await flushMicrotasks();

    expect(newerUndo).toHaveBeenCalledTimes(1);
    expect(host.querySelector('[role="alert"]')?.textContent).toContain(
      "Could not undo last action.",
    );
  });

  it("clears pending timers and ignores late undo failures after unmount", async () => {
    vi.useFakeTimers();
    const { host, api } = mountHarness();
    const deferred = createDeferred<boolean>();

    api.showToast("Pending action", () => deferred.promise);
    flushSync();
    expect(vi.getTimerCount()).toBe(1);

    findButton(host, "Undo")!.click();
    flushSync();

    api.showToast("Second pending action");
    flushSync();
    expect(vi.getTimerCount()).toBe(1);

    unmount(app!);
    app = undefined;
    expect(vi.getTimerCount()).toBe(0);

    deferred.reject(new Error("network failed after logout"));
    await flushMicrotasks();
    expect(host.querySelector('[role="alert"]')).toBeNull();
    expect(host.querySelector(".toast")).toBeNull();
  });

  it("throws when useToast is called outside ToastProvider", () => {
    const host = document.createElement("div");
    document.body.appendChild(host);

    expect(() => {
      app = mount(ContextReader, {
        target: host,
        props: { kind: "toast" },
      });
    }).toThrow();
  });
});
